mod bid_adjustor;
mod bid_sorter;
mod block_merger;
mod builder_identity;
mod builder_preferences;
mod context;
mod get_execution_payload_bid;
mod get_header;
mod get_payload;
mod gloas_payload;
mod handle;
mod seen_blocks;
mod submit_block;
pub(crate) mod types;
mod validation;

use std::{
    cmp::Ordering,
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

use alloy_primitives::B256;
pub use builder_identity::GloasBuilderIdentity;
use flux::{spine::SpineProducers as _, tile::Tile, timing::Nanos};
use flux_profiler::timed;
use flux_utils::SharedVector;
pub use handle::{AuctioneerHandle, GetPayloadKind};
use helix_common::{
    ForkKey, PayloadAttributesUpdate, RelayConfig,
    alerts::AlertManager,
    api::builder_api::{BuilderGetValidatorsResponseEntry, InclusionListWithMetadata},
    beacon::MultiBeaconClient,
    chain_info::ChainInfo,
    local_cache::LocalCache,
    metrics::{
        Histogram, IntCounter, MERGE_SIM, STATE_TRANSITION_COUNT, STATE_TRANSITION_LATENCY,
        SUB_STEP_DECODED_LOOP, SUB_STEP_RECV_LOOP, WORKER_QUEUE_LEN, WORKER_UTIL,
    },
    record_submission_step_ns,
};
use helix_database::handle::DbHandle;
use helix_operator::OperatorPubSub;
use helix_types::Slot;
use rustc_hash::FxHashMap;
use tracing::{debug, error, info, trace, warn};
pub use types::{
    Event, GetHeaderResult, GetPayloadResultData, InternalBidSubmissionHeader, PayloadEntry, Reply,
    SeenBlock, SlotData, SubmissionData, SubmissionPayload,
};

use crate::{
    HelixSpine,
    api::{FutureBidSubmissionResult, builder::error::BuilderApiError, proposer::ProposerApiError},
    auctioneer::{context::merged_validation_request, types::PendingPayload},
    housekeeper::SlotUpdate,
    simulator::{SimDone, SimResult, Simulators, sim_finish_events},
    spine::{
        HelixSpineProducers,
        messages::{
            DecodedSubmission, MergedBlockMsg, SimUpdate, SlotMsg, SubmissionHandled,
            SubmissionOutcome,
        },
    },
};
pub use crate::{
    auctioneer::{
        bid_adjustor::{BidAdjustor, DefaultBidAdjustor},
        bid_sorter::{Bid, BidSorter},
        context::{Context, send_submission_result},
        types::{SubmissionRef, SubmissionRefKind},
    },
    simulator::{ValidationRequest, client::SimulatorClient, *},
};

pub struct Auctioneer<B: BidAdjustor> {
    ctx: Context<B>,
    state: State,
    tel: Telemetry,
    event_rx: crossbeam_channel::Receiver<Event>,
    slot_events: Arc<SharedVector<SlotUpdate>>,
    merged_blocks: Arc<SharedVector<BlockMergeResponse>>,
}

impl<B: BidAdjustor> Auctioneer<B> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain_info: ChainInfo,
        config: RelayConfig,
        db: DbHandle,
        bid_sorter: BidSorter,
        local_cache: LocalCache,
        bid_adjustor: B,
        event_rx: crossbeam_channel::Receiver<Event>,
        id: usize,
        future_results: Arc<SharedVector<FutureBidSubmissionResult>>,
        decoded: Arc<SharedVector<SubmissionData>>,
        auctioneer_handle: AuctioneerHandle,
        sims: Simulators,
        block_merging_enabled: Arc<AtomicBool>,
        failsafe_triggered: Arc<AtomicBool>,
        slot_events: Arc<SharedVector<SlotUpdate>>,
        merged_blocks: Arc<SharedVector<BlockMergeResponse>>,
        alert_manager: Arc<AlertManager>,
        operator_api: Option<Arc<OperatorPubSub>>,
        gloas_builder_identity: Arc<GloasBuilderIdentity>,
        beacon_client: Arc<MultiBeaconClient>,
    ) -> Self {
        let ctx = Context::new(
            chain_info,
            config,
            sims,
            block_merging_enabled,
            failsafe_triggered,
            db,
            bid_sorter,
            local_cache,
            bid_adjustor,
            decoded,
            future_results,
            auctioneer_handle,
            alert_manager,
            operator_api,
            gloas_builder_identity,
            beacon_client,
        );
        Self {
            ctx,
            state: State::default(),
            tel: Telemetry::new(format!("auctioneer_{id}")),
            event_rx,
            slot_events,
            merged_blocks,
        }
    }
}

impl<B: BidAdjustor> Tile<HelixSpine> for Auctioneer<B> {
    fn loop_body(&mut self, adapter: &mut flux::spine::SpineAdapter<HelixSpine>) {
        for event in self.event_rx.try_iter() {
            self.state.step(event, &mut self.ctx, &mut self.tel, &mut adapter.producers);
        }

        self.ctx.poll_alert();
        self.ctx.poll_reveals();

        let mut started = Vec::new();
        while let Some(done) = self.ctx.sims.next_done(&mut started) {
            emit_sim_outcome(&done, &mut adapter.producers);
            match done.result {
                SimResult::Validate(result) => {
                    self.state.step(
                        Event::SimResult(result),
                        &mut self.ctx,
                        &mut self.tel,
                        &mut adapter.producers,
                    );
                }
                SimResult::ValidateMerged((_, Some(inner))) => {
                    self.ctx.on_merged_sim_result(&inner);
                }
                SimResult::ValidateMerged((_, None)) => {}
            }
        }
        for s in started {
            adapter.producers.produce(SimUpdate::Started(s));
        }

        adapter.consume(|submission: DecodedSubmission, producers| {
            match self.ctx.decoded.get(submission.decoded_submission_id) {
                Some(submission_data) => {
                    let event = Event::Submission { submission_data };
                    self.state.step(event, &mut self.ctx, &mut self.tel, producers);
                }
                None => {
                    tracing::error!(?submission, "no submission found");
                }
            }
        });

        adapter.consume(|msg: MergedBlockMsg, producers| {
            let Some(response) = self.merged_blocks.get(msg.merged_block_response_id) else {
                tracing::error!(?msg, "merged block not found");
                return;
            };
            info!(%response.execution_payload.block_hash, "received merged block from tile");
            let event = Event::MergeResult((0, Ok(response)));
            self.state.step(event, &mut self.ctx, &mut self.tel, producers);
        });

        adapter.consume(|msg: SlotMsg, producers| {
            let Some(ev) = self.slot_events.get(msg.slot_update_id) else {
                tracing::error!(?msg, "slot event not found");
                return;
            };
            let event = Event::SlotData {
                bid_slot: ev.bid_slot,
                registration_data: ev.registration_data.clone(),
                payload_attributes: ev.payload_attributes.clone(),
                il: ev.il.clone(),
            };
            self.state.step(event, &mut self.ctx, &mut self.tel, producers);
        });

        self.tel.telemetry(&self.event_rx);
    }

    fn try_init(&mut self, _adapter: &mut flux::spine::SpineAdapter<HelixSpine>) -> bool {
        info!("starting");
        true
    }
}

fn emit_sim_outcome(done: &SimDone, producers: &mut HelixSpineProducers) {
    let (submission_id, txs, error, retried) = match &done.result {
        SimResult::Validate((_, Some(inner))) => {
            if inner.block_hash == B256::ZERO {
                return;
            }
            (inner.submission_id, &inner.txs, inner.result.as_ref().err(), inner.retried)
        }
        SimResult::ValidateMerged((_, Some(inner))) => {
            if inner.block_hash == B256::ZERO {
                return;
            }
            (inner.submission_id, &inner.txs, inner.result.as_ref().err(), false)
        }
        SimResult::Validate((_, None)) | SimResult::ValidateMerged((_, None)) => return,
    };
    let (tx_events, finished) = sim_finish_events(submission_id, txs, error, done.elapsed, retried);
    for tx in tx_events {
        producers.produce(SimUpdate::TxIncluded(tx));
    }
    producers.produce(SimUpdate::Finished(finished));
}

enum State {
    /// Two cases:
    /// - Next proposer is not registered
    /// - Waiting for housekeeper to send all slot data to start sorting
    Slot {
        bid_slot: Slot,
        registration_data: Option<BuilderGetValidatorsResponseEntry>,
        payload_attributes_map: FxHashMap<ForkKey, PayloadAttributesUpdate>,
        il: Option<InclusionListWithMetadata>,
    },

    /// Next proposer is registered and we are processing builder bids / serving headers
    Sorting(SlotData),

    /// Received get_payload, broadcasting block
    Broadcasting { slot_data: SlotData, block_hash: B256 },
}

impl Default for State {
    fn default() -> Self {
        Self::Slot {
            bid_slot: Slot::new(0),
            registration_data: None,
            payload_attributes_map: Default::default(),
            il: None,
        }
    }
}

impl State {
    fn step<B: BidAdjustor>(
        &mut self,
        event: Event,
        ctx: &mut Context<B>,
        tel: &mut Telemetry,
        producers: &mut HelixSpineProducers,
    ) {
        let start = Instant::now();
        let start_state = self.as_str();
        let event_tag = event.as_str();
        let prev_bid_slot = self.bid_slot();

        *tel.event_counts.entry(event_tag).or_insert(0) += 1;

        self._step(event, ctx, producers);

        let end_state = self.as_str();

        let new_bid_slot = self.bid_slot();
        if new_bid_slot > prev_bid_slot {
            tel.report_slot_stats(prev_bid_slot);
        }
        let step_dur = start.elapsed();
        tel.loop_worked += step_dur;

        let (count, latency) =
            tel.transitions.entry((start_state, event_tag, end_state)).or_insert_with(|| {
                let name = format!("{start_state}+{event_tag}->{end_state}");
                (
                    STATE_TRANSITION_COUNT.with_label_values(&[&name]),
                    STATE_TRANSITION_LATENCY.with_label_values(&[&name]),
                )
            });
        count.inc();
        latency.observe(step_dur.as_nanos() as f64 / 1000.);
    }

    #[timed]
    fn _step<B: BidAdjustor>(
        &mut self,
        event: Event,
        ctx: &mut Context<B>,
        producers: &mut HelixSpineProducers,
    ) {
        match (&self, event) {
            ///////////// LIFECYCLE EVENTS (ALWAYS VALID) /////////////

            // new slot data
            (
                State::Slot {
                    bid_slot: curr_slot,
                    registration_data: curr_reg,
                    payload_attributes_map,
                    il: curr_il,
                },
                Event::SlotData { bid_slot, registration_data, payload_attributes, il },
            ) => {
                let (reg, att_map, il) = match bid_slot.cmp(curr_slot) {
                    Ordering::Less => return,
                    Ordering::Equal => {
                        // more data for current slot, maybe we can start sorting
                        // assume we can't receive different data for the same slot
                        let registration_data = curr_reg.clone().or(registration_data);
                        let il = curr_il.clone().or(il);

                        (registration_data, payload_attributes_map.clone(), il)
                    }
                    Ordering::Greater => {
                        if *curr_slot > 0 && bid_slot != *curr_slot + 1 {
                            warn!(%curr_slot, %bid_slot, "gap in slot data received (slot)");
                        }

                        ctx.on_new_slot(bid_slot, producers);
                        (registration_data, FxHashMap::default(), il)
                    }
                };

                *self =
                    Self::process_slot_data(bid_slot, att_map, reg, payload_attributes, il, ctx);
            }

            // new slot, either IL or slot was delivered by another relay
            (
                State::Sorting(slot_data),
                Event::SlotData { bid_slot, registration_data, payload_attributes, il },
            ) => match bid_slot.cmp(&slot_data.bid_slot) {
                Ordering::Less => (),
                Ordering::Equal => {
                    // check fork
                    let new_forks: Vec<_> = payload_attributes
                        .into_iter()
                        .filter(|u| !slot_data.payload_attributes_map.contains_key(&u.fork()))
                        .collect();
                    if !new_forks.is_empty() {
                        // ugly clone but should be relatively rare
                        let mut slot_data = slot_data.clone();
                        for update in new_forks {
                            info!(bid_slot =% slot_data.bid_slot, received =? update.fork(), sorting =? slot_data.payload_attributes_map.keys(), "sorting for an additional fork");
                            slot_data.payload_attributes_map.insert(update.fork(), update);
                        }
                        *self = State::Sorting(slot_data);
                    } else if slot_data.il.is_none() && il.is_some() {
                        info!(
                            txs = il.as_ref().map(|i| i.txs.len()).unwrap_or_default(),
                            "received new inclusion list"
                        );

                        // ugly clone but should be relatively rare
                        let slot_data = SlotData { il, ..slot_data.clone() };
                        *self = State::Sorting(slot_data);
                    }
                }
                Ordering::Greater => {
                    if bid_slot != slot_data.bid_slot + 1 {
                        warn!(curr_slot =% slot_data.bid_slot, %bid_slot, "gap in slot data received (sort)");
                    }

                    ctx.on_new_slot(bid_slot, producers);
                    // another relay delivered the payload
                    *self = Self::process_slot_data(
                        bid_slot,
                        FxHashMap::default(),
                        registration_data,
                        payload_attributes,
                        il,
                        ctx,
                    );
                }
            },

            // new slot, maybe delivered by us
            (
                State::Broadcasting { slot_data, block_hash },
                Event::SlotData { bid_slot, registration_data, payload_attributes, il },
            ) => match bid_slot.cmp(&slot_data.bid_slot) {
                Ordering::Less | Ordering::Equal => (),
                Ordering::Greater => {
                    if bid_slot != slot_data.bid_slot + 1 {
                        warn!(curr_slot =% slot_data.bid_slot, %bid_slot, "gap in slot data received (broadcast)");
                    }

                    if payload_attributes.iter().all(|a| &a.parent_hash != block_hash) &&
                        !payload_attributes.is_empty()
                    {
                        warn!(
                            maybe_missed_slot =% slot_data.bid_slot,
                            broadcasting_hash =% block_hash,
                            "new slot while broadcasting different block, was the slot missed?");
                    }

                    ctx.on_new_slot(bid_slot, producers);
                    *self = Self::process_slot_data(
                        bid_slot,
                        FxHashMap::default(),
                        registration_data,
                        payload_attributes,
                        il,
                        ctx,
                    );
                }
            },

            // late sim result
            (State::Broadcasting { .. } | State::Slot { .. }, Event::SimResult(result)) => {
                ctx.handle_simulation_result(result, false, producers);
            }

            // late merge result
            (State::Broadcasting { .. } | State::Slot { .. }, Event::MergeResult(_)) => {}

            ///////////// VALID STATES / EVENTS /////////////

            // submission
            (State::Sorting(slot_data), Event::Submission { submission_data }) => {
                let loop_ns = Nanos::now();
                ctx.handle_submission(&submission_data, slot_data, loop_ns, producers);

                let trace = &submission_data.trace;
                record_submission_step_ns(&SUB_STEP_RECV_LOOP, trace.receive_ns.0, loop_ns.0);
                record_submission_step_ns(&SUB_STEP_DECODED_LOOP, trace.decoded_ns.0, loop_ns.0);

                if let Some(state) = Self::maybe_start_broacasting(ctx, slot_data) {
                    *self = state;
                }
            }

            // get_header
            (
                State::Sorting(slot_data),
                Event::GetHeader { params, res_tx, span, is_mev_boost },
            ) => {
                let _guard = span.enter();
                trace!("received in auctioneer");

                if slot_data.bid_slot != params.slot {
                    res_tx.send(Err(ProposerApiError::RequestWrongSlot {
                        request_slot: params.slot,
                        bid_slot: slot_data.bid_slot.into(),
                    }));
                } else if slot_data.fork_for_parent_hash(&params.parent_hash).is_none() {
                    // proposer is on a different fork
                    warn!(req =% params.parent_hash, have =? slot_data.payload_attributes_map.keys(), "get header for unknown parent hash");
                    res_tx.send(Err(ProposerApiError::NoBidPrepared));
                } else if slot_data.registration_data.entry.registration.message.pubkey !=
                    params.pubkey
                {
                    warn!(req =% params.pubkey, this =% slot_data.registration_data.entry.registration.message.pubkey, "get header for mismatched proposer");
                    res_tx.send(Err(ProposerApiError::NoBidPrepared));
                } else {
                    ctx.handle_get_header(params, slot_data, res_tx, producers, is_mev_boost)
                }

                trace!("finished processing");
                drop(_guard);
            }

            // get_execution_payload_bid (Gloas)
            (State::Sorting(slot_data), Event::GetExecutionPayloadBid { params, res_tx, span }) => {
                let _guard = span.enter();
                trace!("received in auctioneer");

                if slot_data.bid_slot != params.slot {
                    let _ = res_tx.send(Err(ProposerApiError::RequestWrongSlot {
                        request_slot: params.slot,
                        bid_slot: slot_data.bid_slot.into(),
                    }));
                } else {
                    ctx.handle_get_execution_payload_bid(params, slot_data, res_tx)
                }

                trace!("finished processing");
                drop(_guard);
            }

            // get_payload
            (
                State::Sorting(slot_data),
                Event::GetPayload { blinded, block_hash, trace, res_tx, span },
            ) => {
                let _guard = span.enter();
                trace!("received in auctioneer");

                if let Some(local) = ctx.payloads.get(&block_hash) {
                    if let Some(block_hash) = ctx.handle_get_payload(
                        local.payload_and_blobs(),
                        *blinded,
                        trace,
                        res_tx,
                        slot_data,
                        local.bid_data_ref().to_owned(),
                    ) {
                        info!(bid_slot =% slot_data.bid_slot, %block_hash, "broadcasting block");
                        *self = State::Broadcasting { slot_data: slot_data.clone(), block_hash }
                    }
                } else if ctx.pending_payload.is_none() {
                    // we may still receive the payload from builder / gossip later
                    info!(bid_slot =% slot_data.bid_slot, %block_hash, "received get_payload but don't have block, keep as pending");
                    ctx.pending_payload =
                        Some(PendingPayload { block_hash, blinded: *blinded, trace, res_tx });
                } else {
                    // keep only one pending per slot
                    let _ = res_tx.send(Err(ProposerApiError::GetPayloadAlreadyReceived));
                }

                trace!("finished processing");
                drop(_guard);
            }

            // sim result
            (State::Sorting(slot_data), Event::SimResult(mut result)) => {
                let already_sent = result.1.as_ref().is_some_and(|r| {
                    r.bid.as_ref().is_some_and(|b| b.slot == slot_data.bid_slot.as_u64())
                }) && ctx.sort_simulation_result(&mut result, producers);

                ctx.handle_simulation_result(result, already_sent, producers);
                if let Some(state) = Self::maybe_start_broacasting(ctx, slot_data) {
                    *self = state;
                }
            }

            // gossiped payload
            (State::Sorting(slot_data), Event::GossipPayload(payload)) => {
                ctx.handle_gossip_payload(payload, slot_data);
                if let Some(state) = Self::maybe_start_broacasting(ctx, slot_data) {
                    *self = state;
                }
            }

            (State::Sorting(slot_data), Event::MergeResult((_, result))) => match result {
                Ok(response) if ctx.handle_merge_response(&response) => {
                    match merged_validation_request(&response, slot_data) {
                        Some(req) => {
                            if let Some(started) = ctx.sims.dispatch_merged(req, response) {
                                producers.produce(SimUpdate::Started(started));
                            }
                        }
                        None => {
                            MERGE_SIM.with_label_values(&["skipped_slot_data"]).inc();
                            warn!(
                                parent_hash = %response.execution_payload.parent_hash,
                                "beacon parent root not yet known for this slot, skipping \
                                 merged block simulation"
                            );
                        }
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    error!(%err, bid_slot =% slot_data.bid_slot, "failed to merge block");
                }
            },

            ///////////// INVALID STATES / EVENTS /////////////

            // late submission
            (State::Broadcasting { slot_data, .. }, Event::Submission { submission_data, .. }) => {
                let loop_ns = Nanos::now();
                send_submission_result(
                    producers,
                    &ctx.future_results,
                    submission_data.submission_id,
                    submission_data.submission_ref,
                    Err(BuilderApiError::DeliveringPayload {
                        bid_slot: submission_data.bid_slot(),
                        delivering: slot_data.bid_slot.as_u64(),
                    }),
                );
                producers.produce(SubmissionHandled {
                    submission_id: submission_data.submission_id,
                    block_hash: *submission_data.block_hash(),
                    loop_ns,
                    finished_ns: Nanos::now(),
                    outcome: SubmissionOutcome::NotSorting,
                    ..Default::default()
                });
            }

            // late get_header
            (State::Broadcasting { .. }, Event::GetHeader { res_tx, .. }) => {
                res_tx.send(Err(ProposerApiError::DeliveringPayload));
            }

            // late get_execution_payload_bid
            (State::Broadcasting { .. }, Event::GetExecutionPayloadBid { res_tx, .. }) => {
                let _ = res_tx.send(Err(ProposerApiError::DeliveringPayload));
            }

            // duplicate get_payload, proposer equivocating?
            (
                State::Broadcasting { slot_data: slot_ctx, block_hash },
                Event::GetPayload { blinded, block_hash: new_block_hash, res_tx, .. },
            ) => {
                if slot_ctx.bid_slot == blinded.slot() && *block_hash == new_block_hash {
                    let _ = res_tx.send(Err(ProposerApiError::DeliveringPayload));
                } else {
                    warn!(
                        have =% block_hash,
                        received =% new_block_hash,
                        "received multiple get_payload requests"
                    );
                    let _ = res_tx.send(Err(ProposerApiError::GetPayloadAlreadyReceived));
                }
            }

            // gossiped payload, proposer equivocating?
            (State::Broadcasting { block_hash, slot_data }, Event::GossipPayload(payload)) => {
                if *block_hash == payload.execution_payload.execution_payload.block_hash &&
                    slot_data.bid_slot == payload.slot &&
                    slot_data.proposer_pubkey() == &payload.proposer_pub_key
                {
                    debug!("already broadcasting gossip payload");
                } else {
                    // ignore gossiped payload, get payload has already being served
                    info!(
                        broadcast.block_hash =% block_hash,
                        gossip.block_hash =% payload.execution_payload.execution_payload.block_hash,
                        slot =% slot_data.bid_slot,
                        "ignoring gossiped payload while broadcasting")
                }
            }

            // submission unregistered
            (State::Slot { bid_slot, .. }, Event::Submission { submission_data, .. }) => {
                let loop_ns = Nanos::now();
                if submission_data.bid_slot() == bid_slot.as_u64() {
                    // either not registered or waiting for full data from housekepper
                    send_submission_result(
                        producers,
                        &ctx.future_results,
                        submission_data.submission_id,
                        submission_data.submission_ref,
                        Err(BuilderApiError::ProposerDutyNotFound),
                    );
                } else {
                    send_submission_result(
                        producers,
                        &ctx.future_results,
                        submission_data.submission_id,
                        submission_data.submission_ref,
                        Err(BuilderApiError::BidValidation(
                            helix_types::BlockValidationError::SubmissionForWrongSlot {
                                expected: *bid_slot,
                                got: submission_data.bid_slot().into(),
                            },
                        )),
                    );
                }
                producers.produce(SubmissionHandled {
                    submission_id: submission_data.submission_id,
                    block_hash: *submission_data.block_hash(),
                    loop_ns,
                    finished_ns: Nanos::now(),
                    outcome: SubmissionOutcome::NotSorting,
                    ..Default::default()
                });
            }

            // get_header not sorting
            (State::Slot { bid_slot, .. }, Event::GetHeader { res_tx, params, .. }) => {
                if params.slot == bid_slot.as_u64() {
                    // either not registered or waiting for full data from housekepper
                    res_tx.send(Err(ProposerApiError::NoBidPrepared));
                } else {
                    res_tx.send(Err(ProposerApiError::RequestWrongSlot {
                        request_slot: params.slot,
                        bid_slot: bid_slot.as_u64(),
                    }));
                }
            }

            // get_execution_payload_bid not sorting
            (
                State::Slot { bid_slot, .. },
                Event::GetExecutionPayloadBid { res_tx, params, .. },
            ) => {
                if params.slot == bid_slot.as_u64() {
                    // either not registered or waiting for full data from housekepper
                    let _ = res_tx.send(Err(ProposerApiError::NoBidPrepared));
                } else {
                    let _ = res_tx.send(Err(ProposerApiError::RequestWrongSlot {
                        request_slot: params.slot,
                        bid_slot: bid_slot.as_u64(),
                    }));
                }
            }

            // get_payload unregistered
            (State::Slot { bid_slot, .. }, Event::GetPayload { res_tx, blinded, .. }) => {
                if bid_slot.saturating_sub(Slot::from(1u64)) == blinded.slot() {
                    let _ = res_tx.send(Err(ProposerApiError::RequestForPastSlot {
                        head_slot: blinded.slot(),
                        request_slot: blinded.slot(),
                    }));
                } else {
                    let _ = res_tx.send(Err(ProposerApiError::ProposerNotRegistered));
                }
            }

            // gossip payload unregistered
            (State::Slot { bid_slot, .. }, Event::GossipPayload(payload)) => {
                // avoid logging if just one slot late
                if bid_slot.as_u64() != payload.slot + 1 {
                    warn!(curr =% bid_slot, gossip_slot = payload.slot, "received early or late gossip payload");
                }
            }

            // Builder demotion event
            (
                State::Slot { .. } | State::Sorting(_) | State::Broadcasting { .. },
                Event::BuilderDemotion { slot, builder_pubkey, block_hash, bid_value_wei, reason },
            ) => {
                ctx.handle_builder_demotion(
                    slot,
                    builder_pubkey,
                    block_hash,
                    bid_value_wei,
                    reason,
                    false,
                );
            }

            // submit_builder_preferences (Gloas), valid regardless of state
            (
                State::Slot { .. } | State::Sorting(_) | State::Broadcasting { .. },
                Event::SubmitBuilderPreferences {
                    proposer_pubkey,
                    slot,
                    max_execution_payment,
                    res_tx,
                },
            ) => {
                let bid_slot = self.bid_slot();
                if slot < bid_slot {
                    let _ = res_tx.send(Err(ProposerApiError::RequestForPastSlot {
                        request_slot: slot.into(),
                        head_slot: bid_slot.into(),
                    }));
                } else {
                    ctx.builder_preferences.store(proposer_pubkey, slot, max_execution_payment);
                    let _ = res_tx.send(Ok(()));
                }
            }

            // Gloas block, valid regardless of state: it names a bid from an auction the
            // relay has usually already moved past.
            (
                State::Slot { .. } | State::Sorting(_) | State::Broadcasting { .. },
                Event::GloasBlock { slot, seen },
            ) => {
                ctx.handle_gloas_block(slot, seen);
            }

            (
                State::Slot { .. } | State::Sorting(_) | State::Broadcasting { .. },
                Event::AttestationDeadline { slot, head_root },
            ) => {
                ctx.handle_attestation_deadline(slot, head_root);
            }
        }
    }

    #[timed]
    fn process_slot_data<B: BidAdjustor>(
        bid_slot: Slot,
        mut payload_attributes_map: FxHashMap<ForkKey, PayloadAttributesUpdate>,
        registration_data: Option<BuilderGetValidatorsResponseEntry>,
        payload_attributes: Vec<PayloadAttributesUpdate>,
        il: Option<InclusionListWithMetadata>,
        ctx: &mut Context<B>,
    ) -> Self {
        for update in payload_attributes {
            payload_attributes_map.insert(update.fork(), update);
        }

        match (registration_data, payload_attributes_map.is_empty()) {
            (Some(registration_data), false) => {
                let current_fork = ctx.chain_info.fork_at_slot(bid_slot);

                info!(%bid_slot, attributes = payload_attributes_map.len(), "processed slot data, start sorting");

                let slot_data = SlotData {
                    bid_slot,
                    registration_data,
                    payload_attributes_map,
                    current_fork,
                    il,
                };

                State::Sorting(slot_data)
            }

            (Some(registration_data), true) => {
                info!(%bid_slot, registration = true, attributes = 0, il = il.is_some(), "processed slot data");
                State::Slot {
                    bid_slot,
                    registration_data: Some(registration_data),
                    payload_attributes_map,
                    il,
                }
            }

            (None, _) => {
                info!(%bid_slot, registration = false, attributes = payload_attributes_map.len(), il = il.is_some(), "processed slot data");
                State::Slot { bid_slot, registration_data: None, payload_attributes_map, il }
            }
        }
    }

    /// Check whether we received the payload we were waiting for the pending get_payload, this
    /// makes sense to be called only when we add a new payload ie. when receiving a new submission
    /// or from gossip
    fn maybe_start_broacasting<B: BidAdjustor>(
        ctx: &mut Context<B>,
        slot_data: &SlotData,
    ) -> Option<Self> {
        let block_hash = ctx.maybe_try_unblind(slot_data)?;
        info!(bid_slot =% slot_data.bid_slot, %block_hash, "broadcasting block");

        // Note that we may still fail to actually broacast the block after we change State, eg. if
        // the request came to late, or if we fail to broadcast the block
        Some(State::Broadcasting { slot_data: slot_data.clone(), block_hash })
    }
}

impl State {
    fn as_str(&self) -> &'static str {
        match &self {
            State::Slot { .. } => "Slot",
            State::Sorting(_) => "Sorting",
            State::Broadcasting { .. } => "Broadcasting",
        }
    }

    fn bid_slot(&self) -> u64 {
        match self {
            State::Slot { bid_slot, .. } => bid_slot.as_u64(),
            State::Sorting(slot_data) => slot_data.bid_slot.as_u64(),
            State::Broadcasting { slot_data, .. } => slot_data.bid_slot.as_u64(),
        }
    }
}

pub struct Telemetry {
    id: String,
    work: Duration,
    spin: Duration,
    next_record: Instant,
    loop_start: Instant,
    loop_worked: Duration,
    /// Count of every event handled this slot, keyed by `Event::as_str()`.
    /// Sums to the total number of events the state machine processed.
    event_counts: FxHashMap<&'static str, u32>,
    /// Per `(start state, event, end state)`, so a step does not format and
    /// look up its label.
    transitions: FxHashMap<(&'static str, &'static str, &'static str), (IntCounter, Histogram)>,
}

impl Telemetry {
    const REPORT_FREQ: Duration = Duration::from_millis(500);

    fn new(id: String) -> Self {
        Self {
            id,
            work: Default::default(),
            spin: Duration::default(),
            next_record: Instant::now() + Self::REPORT_FREQ,
            loop_start: Instant::now(),
            loop_worked: Duration::ZERO,
            event_counts: FxHashMap::default(),
            transitions: FxHashMap::default(),
        }
    }

    /// Logged on every slot transition; `bid_slot` is the slot that just
    /// ended.
    fn report_slot_stats(&mut self, bid_slot: u64) {
        if bid_slot == 0 {
            return;
        }
        let counts = std::mem::take(&mut self.event_counts);
        let total_events: u32 = counts.values().sum();
        info!(bid_slot, total_events, ?counts, "auctioneer slot stats");
    }

    fn telemetry<T>(&mut self, rx: &crossbeam_channel::Receiver<T>) {
        let now = Instant::now();
        let loop_elapsed = now.duration_since(self.loop_start);

        if loop_elapsed.is_zero() {
            return;
        }

        let worked = std::cmp::min(self.loop_worked, loop_elapsed);
        self.work += worked;
        self.spin += loop_elapsed - worked;

        self.loop_worked -= worked;
        self.loop_start = now;

        if self.next_record < now {
            self.next_record = now + Self::REPORT_FREQ;
            let spin = std::mem::take(&mut self.spin);
            let work = std::mem::take(&mut self.work);

            let total = spin + work;
            let util = if total.is_zero() { 0.0 } else { work.as_secs_f64() / total.as_secs_f64() };

            WORKER_UTIL.with_label_values(&[&self.id]).observe(util);
            WORKER_QUEUE_LEN.with_label_values(&["auctioneer"]).observe(rx.len() as f64);
        }
    }
}
