use std::{
    net::SocketAddr,
    ops::{Deref, DerefMut},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
    time::{Duration, Instant},
};

use alloy_primitives::{B256, U256};
use flux::{
    spine::{SpineProducer, SpineProducers},
    timing::Nanos,
};
use flux_profiler::timed;
use flux_utils::SharedVector;
use helix_common::{
    BuilderInfo, RelayConfig,
    alerts::{AlertManager, format_demotion_alert},
    beacon::MultiBeaconClient,
    chain_info::ChainInfo,
    http::client::{HttpClient, PendingResponse},
    is_local_dev,
    local_cache::LocalCache,
    metrics::{CACHE_SIZE, MERGE_SIM, SimulatorMetrics},
    spawn_tracked,
    utils::{alert_payload, alert_webhook_url, utcnow_ms},
};
use helix_database::handle::DbHandle;
use helix_operator::OperatorPubSub;
use helix_types::{BlsPublicKeyBytes, Demotion, HydrationCache, OperatorMessage, Slot};
use rustc_hash::FxHashMap;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::{
    SubmissionDataWithSpan,
    api::{FutureBidSubmissionResult, builder::error::BuilderApiError},
    auctioneer::{
        AuctioneerHandle, BlockMergeResponse, GloasBuilderIdentity,
        bid_adjustor::BidAdjustor,
        bid_sorter::BidSorter,
        block_merger::BlockMerger,
        builder_preferences::BuilderPreferencesStore,
        gloas_payload::EnvelopeReveal,
        seen_blocks::SeenBlocks,
        types::{
            GloasPayload, PayloadEntry, PendingPayload, QuarantinedPayload, ServedBidMeta,
            SlotData, SubmissionRef, SubmissionRefKind,
        },
    },
    simulator::{
        MergedSimulationResultInner, MergedValidationRequest, Simulators, ValidationResult,
    },
    spine::{HelixSpineProducers, messages::SubmissionResultWithRef},
};

// Context that is only valid for a given slot
// could also be in State::Sorting but keeping it here lets us avoid reallocating memory each slot
pub struct SlotContext {
    pub bid_slot: Slot,
    pub pending_payload: Option<PendingPayload>,
    pub bid_sorter: BidSorter,
    pub hydration_cache: HydrationCache,
    pub payloads: FxHashMap<B256, PayloadEntry>,
    pub gloas_payloads: PayloadStore<GloasPayload>,
    /// Keyed by signed `ExecutionPayloadBid` root, rotated with `gloas_payloads`.
    pub served_gloas_bids: PayloadStore<ServedBidMeta>,
    /// Awaiting simulation. Block hash in the key: adjustments may reuse the submission id.
    pub quarantined_payloads: FxHashMap<(Uuid, B256), QuarantinedPayload>,
    pub block_merger: BlockMerger,
}

/// Gloas payloads, kept one slot longer than the auction that made them.
///
/// The relay moves to the next bid slot shortly after a slot begins, but a Gloas
/// payload is revealed at the attestation deadline of its own slot, so it has to
/// outlive the auction it won. Anything older than the previous generation is dropped.
pub struct PayloadStore<T> {
    current: FxHashMap<B256, T>,
    previous: FxHashMap<B256, T>,
}

impl<T> PayloadStore<T> {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            current: FxHashMap::with_capacity_and_hasher(capacity, Default::default()),
            previous: FxHashMap::default(),
        }
    }

    pub fn insert(&mut self, block_hash: B256, entry: T) {
        self.current.insert(block_hash, entry);
    }

    /// The current auction's payloads only: a bid is served from this slot.
    pub fn get(&self, block_hash: &B256) -> Option<&T> {
        self.current.get(block_hash)
    }

    /// As [`Self::get`], falling back to the previous slot. The block naming our bid
    /// arrives after the relay has moved on, so the bid is usually one back.
    pub fn get_for_reveal(&self, block_hash: &B256) -> Option<&T> {
        self.current.get(block_hash).or_else(|| self.previous.get(block_hash))
    }

    pub fn is_empty(&self) -> bool {
        self.current.is_empty() && self.previous.is_empty()
    }

    /// Starts a new auction, returning the generation that is now too old to
    /// reveal so the caller can drop it off the event loop.
    #[must_use]
    fn rotate(&mut self, capacity: usize) -> FxHashMap<B256, T> {
        let just_finished = std::mem::replace(
            &mut self.current,
            FxHashMap::with_capacity_and_hasher(capacity, Default::default()),
        );
        std::mem::replace(&mut self.previous, just_finished)
    }
}

pub struct Context<B: BidAdjustor> {
    pub chain_info: ChainInfo,
    pub config: RelayConfig,
    pub cache: LocalCache,
    pub unknown_builder_info: BuilderInfo,
    pub db: DbHandle,
    pub slot_context: SlotContext,
    pub bid_adjustor: B,
    pub completed_dry_run: bool,
    pub decoded: Arc<SharedVector<SubmissionDataWithSpan>>,
    pub future_results: Arc<SharedVector<FutureBidSubmissionResult>>,
    pub auctioneer_handle: AuctioneerHandle,
    pub sims: Simulators,
    pub block_merging_enabled: Arc<AtomicBool>,
    pub failsafe_triggered: Arc<AtomicBool>,
    pub alert_manager: Arc<AlertManager>,
    pub operator_api: Option<Arc<OperatorPubSub>>,
    http: HttpClient,
    /// Resolved at startup: the webhook's DNS lookup blocks, so it must stay off the loop.
    alert_addr: Option<SocketAddr>,
    pending_alert: Option<PendingResponse>,
    pub builder_preferences: BuilderPreferencesStore,
    pub gloas_builder_identity: Arc<GloasBuilderIdentity>,
    pub beacon_client: Arc<MultiBeaconClient>,
    /// The beacon nodes' addresses, in `beacon_client` order, resolved once so that
    /// a reveal never blocks the event loop on DNS. `None` for one that did not resolve.
    pub beacon_addrs: Vec<Option<SocketAddr>>,
    pub reveals: Vec<EnvelopeReveal>,
    pub seen_blocks: SeenBlocks,
}

const EXPECTED_PAYLOADS_PER_SLOT: usize = 5000;

impl<B: BidAdjustor> Context<B> {
    // TODO: refactor to accept fewer parameters
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain_info: ChainInfo,
        config: RelayConfig,
        sims: Simulators,
        block_merging_enabled: Arc<AtomicBool>,
        failsafe_triggered: Arc<AtomicBool>,
        db: DbHandle,
        bid_sorter: BidSorter,
        cache: LocalCache,
        bid_adjustor: B,
        decoded: Arc<SharedVector<SubmissionDataWithSpan>>,
        future_results: Arc<SharedVector<FutureBidSubmissionResult>>,
        auctioneer_handle: AuctioneerHandle,
        alert_manager: Arc<AlertManager>,
        operator_api: Option<Arc<OperatorPubSub>>,
        gloas_builder_identity: Arc<GloasBuilderIdentity>,
        beacon_client: Arc<MultiBeaconClient>,
    ) -> Self {
        // Local dev builders have random keys, so none is ever in config.
        let local_dev = is_local_dev();
        let unknown_builder_info = BuilderInfo {
            collateral: if local_dev { U256::MAX } else { U256::ZERO },
            is_optimistic: local_dev,
            is_optimistic_for_regional_filtering: local_dev,
            builder_id: None,
            builder_ids: None,
            ..Default::default()
        };

        let block_merger = BlockMerger::new(0, cache.clone(), config.clone());

        let slot_context = SlotContext {
            bid_slot: Slot::new(0),
            pending_payload: None,
            bid_sorter,
            hydration_cache: HydrationCache::new(),
            payloads: FxHashMap::with_capacity_and_hasher(
                EXPECTED_PAYLOADS_PER_SLOT,
                Default::default(),
            ),
            gloas_payloads: PayloadStore::with_capacity(EXPECTED_PAYLOADS_PER_SLOT),
            served_gloas_bids: PayloadStore::with_capacity(64),
            quarantined_payloads: FxHashMap::with_capacity_and_hasher(
                EXPECTED_PAYLOADS_PER_SLOT,
                Default::default(),
            ),
            block_merger,
        };

        Self {
            chain_info,
            cache,
            unknown_builder_info,
            slot_context,
            db,
            config,
            bid_adjustor,
            completed_dry_run: false,
            decoded,
            future_results,
            auctioneer_handle,
            sims,
            block_merging_enabled,
            failsafe_triggered,
            alert_manager,
            operator_api,
            http: HttpClient::new().expect("http client"),
            alert_addr: alert_webhook_url().and_then(|url| {
                HttpClient::resolve(url)
                    .inspect_err(|err| error!(%err, "failed to resolve alert webhook"))
                    .ok()
            }),
            pending_alert: None,
            builder_preferences: BuilderPreferencesStore::default(),
            gloas_builder_identity,
            beacon_addrs: beacon_client
                .beacon_clients
                .iter()
                .map(|client| {
                    HttpClient::resolve(&client.config.url)
                        .inspect_err(|err| error!(%err, "failed to resolve beacon node"))
                        .ok()
                })
                .collect(),
            reveals: Vec::new(),
            beacon_client,
            seen_blocks: SeenBlocks::default(),
        }
    }

    pub fn builder_info(&self, builder: &BlsPublicKeyBytes) -> BuilderInfo {
        self.cache.get_builder_info(builder).unwrap_or_else(|| self.unknown_builder_info.clone())
    }

    /// 1. Check whether we should demote the builder, this is processed even if the result comes
    ///    after the slot has finished
    /// 2. Store simulation to DB
    pub fn handle_simulation_result(
        &mut self,
        result: ValidationResult,
        already_sent: bool,
        producers: &mut HelixSpineProducers,
    ) {
        let (_id, result) = result;

        let Some(result) = result else {
            return;
        };

        if let Some(bid) = &result.bid {
            let builder = bid.builder_pubkey;
            let block_hash = bid.block_hash;
            let is_adjusted = self.payloads.get(&block_hash).is_some_and(|b| b.is_adjusted());

            if let Err(err) = result.result.as_ref() {
                if err.is_demotable() {
                    if is_adjusted {
                        warn!(%builder, %block_hash, %err, "block simulation resulted in an error. Disabling adjustments...");

                        if !self.cache.adjustments_enabled.load(Ordering::Relaxed) {
                            warn!(%block_hash, "adjustments already disabled");
                        } else {
                            SimulatorMetrics::disable_adjustments();
                            self.cache.adjustments_enabled.store(false, Ordering::Relaxed);
                            self.db.disable_adjustments(
                                block_hash,
                                self.cache.adjustments_failsafe_trigger.clone(),
                                self.cache.adjustments_enabled.clone(),
                            );
                        }
                    } else {
                        let reason = err.to_string();
                        let bid_slot = bid.slot;
                        self.handle_builder_demotion(
                            bid_slot.into(),
                            builder,
                            block_hash,
                            bid.value,
                            reason,
                            true,
                        );
                    }
                }
            } else if is_adjusted {
                debug!(%builder, %block_hash, "adjusted block passed simulator validation!");
            }
        }

        if !already_sent && !result.optimistic_version.is_optimistic() {
            send_submission_result(
                producers,
                &self.future_results,
                result.submission_id,
                result.submission_ref,
                Err(BuilderApiError::SimOnNextSlot),
            );
        }
    }

    #[timed]
    pub fn on_new_slot(&mut self, bid_slot: Slot, producers: &mut HelixSpineProducers) {
        self.bid_slot = bid_slot;
        if let Some(pending) = self.pending_payload.take() {
            let _ = pending
                .res_tx
                .send(Err(crate::api::proposer::ProposerApiError::NoExecutionPayloadFound));
        }
        self.completed_dry_run = false;
        self.bid_sorter.process_slot(bid_slot.as_u64());

        // record cache sizes before clearing
        CACHE_SIZE.with_label_values(&["payloads"]).set(self.payloads.len() as f64);
        CACHE_SIZE
            .with_label_values(&["submission_versions"])
            .set(self.cache.submission_versions.len() as f64);
        CACHE_SIZE
            .with_label_values(&["hydration_builders"])
            .set(self.hydration_cache.builder_count() as f64);
        CACHE_SIZE
            .with_label_values(&["hydration_transactions"])
            .set(self.hydration_cache.tx_count() as f64);
        CACHE_SIZE
            .with_label_values(&["hydration_blobs"])
            .set(self.hydration_cache.blob_count() as f64);

        self.cache.submission_versions.clear();
        self.hydration_cache.clear();

        if let Some(drops) = self.sims.on_new_slot(bid_slot.as_u64()) {
            producers.produce(drops);
        }

        let merged_blocks = self.cache.get_merged_blocks();
        if !merged_blocks.is_empty() {
            self.db.save_merged_blocks(merged_blocks);
            self.cache.clear_merged_blocks();
        }

        self.block_merger.on_new_slot(bid_slot.as_u64());
        self.bid_adjustor.on_new_slot(bid_slot.as_u64());
        self.builder_preferences.on_new_slot(bid_slot.as_u64());
        self.auctioneer_handle.clear_inflight_payloads();
        self.decoded.clear();

        if !self.payloads.is_empty() ||
            !self.gloas_payloads.is_empty() ||
            !self.served_gloas_bids.is_empty() ||
            !self.quarantined_payloads.is_empty()
        {
            // here we need to deallocate a lot of data, taking more than 1s on busy slots
            // this is not a big issue since it 's only at the beginning of the slot, but it blocks
            // the full event loop, which is not ideal. An alternative would be to use a
            // buffer and overwrite the buffer slots, keeping only a block hash -> index
            // map, however that would require us to estimate a hard upper limit on
            // payloads received, or risk causing a missed slot

            let payloads_to_drop = std::mem::replace(
                &mut self.payloads,
                FxHashMap::with_capacity_and_hasher(EXPECTED_PAYLOADS_PER_SLOT, Default::default()),
            );
            let gloas_payloads_to_drop = self.gloas_payloads.rotate(EXPECTED_PAYLOADS_PER_SLOT);
            let served_gloas_bids_to_drop = self.served_gloas_bids.rotate(64);
            let quarantined_to_drop = std::mem::replace(
                &mut self.quarantined_payloads,
                FxHashMap::with_capacity_and_hasher(EXPECTED_PAYLOADS_PER_SLOT, Default::default()),
            );
            let dealloc_core = self.config.cores.dealloc;
            std::thread::spawn(move || {
                // Unpinned, this lands on whatever core the OS picks -- including a
                // tokio worker's, which every other hot thread here is pinned away from.
                if let Some(core) = dealloc_core {
                    helix_common::utils::pin_thread_to_core(core);
                }
                let to_drop = payloads_to_drop.len() +
                    gloas_payloads_to_drop.len() +
                    quarantined_to_drop.len();
                let start = Instant::now();
                drop(payloads_to_drop);
                drop(gloas_payloads_to_drop);
                drop(served_gloas_bids_to_drop);
                drop(quarantined_to_drop);
                info!("dropped {} payloads in {:?}", to_drop, start.elapsed())
            });
        }
    }

    pub fn on_merged_sim_result(&mut self, inner: &MergedSimulationResultInner) {
        let err = match &inner.result {
            Ok(()) => return MERGE_SIM.with_label_values(&["ok"]).inc(),
            Err(err) if !err.is_merge_builder_fault() => {
                return MERGE_SIM.with_label_values(&["failed_infra"]).inc();
            }
            Err(err) => err,
        };
        MERGE_SIM.with_label_values(&["failed_builder"]).inc();
        let block_hash = inner.block_hash;

        self.block_merging_enabled.store(false, Ordering::Relaxed);
        let endpoint = self
            .config
            .block_merging_config
            .tcp
            .as_ref()
            .map_or_else(|| "unknown".to_string(), |tcp| tcp.builder.addr.to_string());
        error!(
            %block_hash,
            %err,
            %endpoint,
            "merged block simulation failed, disabling block merging"
        );
        let message = format!(
            "CRITICAL: block merging disabled -- merged block simulation failed for block \
             {block_hash:#x} from merge builder {endpoint} ({err})"
        );
        let Some((webhook_url, content)) = alert_payload(&message) else { return };
        let Some(addr) = self.alert_addr else {
            error!("alert webhook address unresolved, dropping alert");
            return;
        };
        let body = serde_json::to_vec(&content).expect("string map serializes");
        self.pending_alert = self
            .http
            .post_to(webhook_url, addr, body.into())
            .map(|req| req.with_timeout(Duration::from_secs(10)))
            .inspect_err(|err| error!(%err, "failed to send alert"))
            .ok();
    }

    pub fn poll_alert(&mut self) {
        let Some(req) = self.pending_alert.as_mut() else { return };
        let Poll::Ready(res) = req.poll_bytes() else { return };
        match res {
            Ok((status, _)) if (200..300).contains(&status) => {}
            Ok((status, body)) => {
                error!(status, body = %String::from_utf8_lossy(&body), "alert rejected")
            }
            Err(err) => error!(%err, "failed to send alert"),
        }
        self.pending_alert = None;
    }

    pub fn handle_merge_response(&mut self, response: &BlockMergeResponse) -> bool {
        let block_hash = response.execution_payload.block_hash;
        if let Some(base) = self.gloas_payloads.get(&response.base_block_hash).cloned() {
            if base.bid_type.is_trustless() {
                warn!(%block_hash, "ignoring merged block derived from trustless gloas base");
                return false;
            }
            let max = self.builder_preferences.max_execution_payment(
                &base.submission.bid_trace().proposer_pubkey,
                self.bid_slot.as_u64(),
            );
            let Some(merged) = self.block_merger.prepare_merged_gloas_payload(response, &base, max)
            else {
                warn!(%block_hash, "failed to prepare merged gloas payload for storage");
                return false;
            };
            let merged =
                GloasPayload::new(merged, base.fee_recipient, base.receive_ns, base.bid_type);
            self.gloas_payloads.insert_verified(block_hash, merged);
            return true;
        }
        let Some(original_payload) = self.payloads.get(&response.base_block_hash) else {
            warn!(%block_hash, "could not fetch original payload for merged block");
            return false;
        };

        let Some(base_block_receive_ns) = original_payload.receive_ns() else {
            warn!(%block_hash, "original payload for merged block has no receive timestamp");
            return false;
        };
        let original_payload_and_blobs = original_payload.payload_and_blobs();
        let original_value = *original_payload.value();
        let builder_pubkey = *original_payload.bid_data_ref().builder_pubkey;

        //TODO: this function does a lot of work, should move that work away from the event loop
        let Some(payload) = self
            .block_merger
            .prepare_merged_payload_for_storage(
                response.clone(),
                original_payload_and_blobs,
                original_value,
                builder_pubkey,
                base_block_receive_ns,
            )
            .ok()
        else {
            warn!(%block_hash, "failed to prepare merged payload for storage");
            return false;
        };
        self.payloads.insert(block_hash, payload);
        true
    }
}

pub(crate) fn merged_validation_request(
    response: &BlockMergeResponse,
    slot_data: &SlotData,
) -> Option<MergedValidationRequest> {
    let parent_beacon_block_root = slot_data
        .attrs_for_submission(
            &response.execution_payload.parent_hash,
            &response.execution_payload.prev_randao,
        )?
        .parent_root();
    Some(MergedValidationRequest {
        submission_id: Uuid::new_v4(),
        base_block_hash: response.base_block_hash,
        slot: slot_data.bid_slot.as_u64(),
        parent_beacon_block_root,
        proposer_fee_recipient: slot_data
            .registration_data
            .entry
            .registration
            .message
            .fee_recipient,
        registered_gas_limit: slot_data.registration_data.entry.registration.message.gas_limit,
        apply_blacklist: slot_data.registration_data.entry.preferences.filtering.is_regional(),
        inclusion_list: slot_data.il.clone().unwrap_or_default(),
        receive_ns: Nanos::now().0,
    })
}

impl<B: BidAdjustor> Context<B> {
    #[allow(clippy::too_many_arguments)]
    pub fn handle_builder_demotion(
        &mut self,
        slot: Slot,
        builder_pubkey: BlsPublicKeyBytes,
        block_hash: B256,
        bid_value_wei: U256,
        reason: String,
        from_simulation: bool,
    ) {
        if self.cache.demote_builder(&builder_pubkey) {
            if from_simulation {
                warn!(%builder_pubkey, %block_hash, reason, "Block simulation resulted in an error. Demoting builder...");
                SimulatorMetrics::demotion_count();
            } else {
                warn!(%builder_pubkey, %block_hash, "builder demoted due to block validation failure");
            }

            let db = self.db.clone();
            let failsafe = self.failsafe_triggered.clone();
            let slot_u64 = slot.as_u64();
            let alert_manager = self.alert_manager.clone();
            let network = self.config.website.network_name.clone();
            let region = self.config.postgres.region_name.clone();
            let builder_id =
                self.cache.get_builder_info(&builder_pubkey).and_then(|i| i.builder_id);
            let collateral_id = builder_id.clone().unwrap_or_default();
            // Shared by the broadcast report and the stored row.
            let ts_ms = utcnow_ms();

            if let Some(operator_api) = self.operator_api.as_ref() &&
                let Err(e) = operator_api.try_send(OperatorMessage::Demotion(Demotion {
                    ts_ms,
                    slot: slot_u64,
                    collateral_id: collateral_id.clone().into_bytes(),
                    builder_pubkey,
                    block_hash,
                    bid_value_wei: bid_value_wei.saturating_to(),
                    reason_msg: reason.as_bytes().to_vec(),
                }))
            {
                tracing::error!(
                    ?e,
                    "failed to send operator demotion message for {:?}",
                    builder_pubkey
                );
            }

            let r = reason.clone();
            spawn_tracked!(async move {
                db.db_demote_builder(
                    ts_ms,
                    slot_u64,
                    builder_pubkey,
                    block_hash,
                    collateral_id,
                    bid_value_wei,
                    r,
                    failsafe,
                )
            });

            let builder_id = builder_id.unwrap_or_default();
            let token = self.alert_manager.generate_token(builder_pubkey);
            let message = format_demotion_alert(
                slot_u64,
                &network,
                &region,
                &builder_pubkey,
                &builder_id,
                &block_hash,
                &reason,
            );
            debug!(%message, "sending demotion alert");
            alert_manager.send_demotion(&message, &token, &builder_id);
        } else {
            warn!(%reason, %builder_pubkey, %block_hash, "builder already demoted, skipping demotion");
        }
    }
}

impl<B: BidAdjustor> Deref for Context<B> {
    type Target = SlotContext;

    fn deref(&self) -> &Self::Target {
        &self.slot_context
    }
}

impl<B: BidAdjustor> DerefMut for Context<B> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.slot_context
    }
}

pub fn send_submission_result<P>(
    producers: &mut P,
    future_results: &Arc<SharedVector<FutureBidSubmissionResult>>,
    submission_id: Uuid,
    sub_ref: SubmissionRef,
    result: Result<(), BuilderApiError>,
) where
    P: SpineProducers + AsRef<SpineProducer<SubmissionResultWithRef>>,
{
    let result = SubmissionResultWithRef::new(submission_id, sub_ref, result);
    match result.sub_ref.kind {
        SubmissionRefKind::Http => {
            let future_result_id = result.sub_ref.id;
            if let Some(future) = future_results.get(future_result_id) {
                future.set(result);
            } else {
                tracing::warn!(
                    future_result_id,
                    "submission result dropped: no future found (connection may have closed)"
                );
            }
        }
        SubmissionRefKind::Tcp => producers.produce(result),
        SubmissionRefKind::Internal => {}
    }
}

impl PayloadStore<GloasPayload> {
    /// Stores an optimistic (unverified) payload if absent. Returns `Err(entry)` when an
    /// unverified entry already occupies `block_hash` so the caller can quarantine `entry` until
    /// simulation confirms which payload is valid.
    pub fn insert_unverified(
        &mut self,
        block_hash: B256,
        entry: GloasPayload,
    ) -> Result<(), GloasPayload> {
        match self.current.get(&block_hash) {
            None => {
                self.current.insert(block_hash, entry);
                Ok(())
            }
            Some(existing) if !existing.verified => Err(entry),
            Some(_) => Ok(()),
        }
    }

    /// Stores a simulation-verified payload, replacing any unverified optimistic entry while
    /// preserving already-verified bytes on same-hash rebids.
    pub fn insert_verified(&mut self, block_hash: B256, mut entry: GloasPayload) {
        entry.verified = true;
        if !self.current.get(&block_hash).is_some_and(|e| e.verified) {
            self.current.insert(block_hash, entry);
        }
    }

    pub fn mark_verified(&mut self, block_hash: &B256) {
        if let Some(entry) = self.current.get_mut(block_hash) {
            entry.verified = true;
        }
    }
}

#[cfg(test)]
mod payload_store_tests {
    use super::*;

    /// The relay moves to the next bid slot moments after a slot starts, but the
    /// block naming our bid arrives part-way through that slot. Dropping the payload
    /// at the auction boundary would leave nothing to reveal.
    #[test]
    fn a_served_bid_is_revealable_after_the_auction_moves_on() {
        let hash = B256::repeat_byte(0x11);
        let mut store = PayloadStore::with_capacity(4);
        store.insert(hash, 1u32);

        let _stale = store.rotate(4);

        assert!(store.get(&hash).is_none(), "the new auction starts clean");
        assert!(store.get_for_reveal(&hash).is_some());
    }

    #[test]
    fn a_payload_is_dropped_after_two_auctions() {
        let hash = B256::repeat_byte(0x11);
        let mut store = PayloadStore::with_capacity(4);
        store.insert(hash, 1u32);

        let _ = store.rotate(4);
        let stale = store.rotate(4);

        assert!(store.get_for_reveal(&hash).is_none());
        assert!(stale.contains_key(&hash), "handed back to be dropped off-thread");
    }

    #[test]
    fn verified_gloas_payload_replaces_unverified_and_preserves_verified() {
        use std::sync::Arc;

        use alloy_primitives::{Address, U256};
        use helix_types::{
            BidTrace, ExecutionBlockHash, ExecutionPayloadGloas, GloasBidSubmission, GloasBidTrace,
            GloasBidType, SignedBidSubmissionGloas, TestRandomSeed,
        };

        let hash = B256::repeat_byte(0xaa);
        let make = |receive_ns: u64, value: u64| {
            let mut payload = ExecutionPayloadGloas::default();
            payload.block_hash = ExecutionBlockHash(hash);
            let mut trace = BidTrace::test_random();
            trace.block_hash = hash;
            trace.value = U256::from(value);
            let sub = SignedBidSubmissionGloas {
                message: GloasBidTrace { trace, parent_block_root: B256::ZERO },
                execution_payload: Arc::new(payload),
                blobs_bundle: Default::default(),
                execution_requests: Default::default(),
                signature: Default::default(),
            };
            GloasPayload::new(
                GloasBidSubmission::from_ssz_bytes(ssz::Encode::as_ssz_bytes(&sub).into()).unwrap(),
                Address::ZERO,
                receive_ns,
                GloasBidType::TrustlessFull,
            )
        };

        let mut store = PayloadStore::<GloasPayload>::with_capacity(4);
        assert!(store.insert_unverified(hash, make(1, 10)).is_ok());
        assert!(!store.get(&hash).unwrap().verified);

        // Second unverified entry on the same hash is returned for quarantine.
        assert!(store.insert_unverified(hash, make(2, 20)).is_err());
        assert_eq!(store.get(&hash).unwrap().receive_ns, 1);

        // Verified payload replaces the unverified entry.
        store.insert_verified(hash, make(3, 30));
        assert!(store.get(&hash).unwrap().verified);
        assert_eq!(store.get(&hash).unwrap().receive_ns, 3);

        // Subsequent verified or unverified rebids preserve the original verified payload bytes.
        assert!(store.insert_unverified(hash, make(4, 40)).is_ok());
        store.insert_verified(hash, make(5, 50));
        assert_eq!(store.get(&hash).unwrap().receive_ns, 3);
    }
}
