use std::time::{Duration, Instant};

use alloy_primitives::{Address, B256, U256};
use flux::timing::Nanos;
use flux_profiler::timed;
use helix_common::{
    RelayConfig,
    local_cache::LocalCache,
    metrics::{
        MERGE_STORE, MERGE_STORE_DELTA, MERGE_TRACE_LATENCY, MERGED_BID_AGE, MERGED_BID_DECISION,
        MERGED_BID_MARGIN,
    },
    utils::utcnow_ns,
};
use helix_types::{
    BidTrace, BlsPublicKeyBytes, GloasBidSubmission, GloasBidTrace, MergedBlock, PayloadAndBlobs,
    PayloadBidData, Transactions,
};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use tracing::{debug, error, info, trace, warn};

use crate::{
    auctioneer::{
        BlockMergeResponse,
        types::{GloasPayload, PayloadEntry},
        validation::check_gloas_trusted_cap,
    },
    block_merging::{merged_gloas_submission, observe_pipe},
};

type BlockHash = B256;

#[derive(Debug, thiserror::Error)]
pub enum PayloadMergingError {
    #[error(
        "merged payload value is lower or equal to original bid. original: {original}, merged: {merged}"
    )]
    MergedPayloadNotValuable { original: U256, merged: U256 },
}

/// Stores merged blocks so they can be served via `get_header`/`get_payload`. Everything
/// needed to *build* a merged block (mergeable orders, blob sidecars, base-block tracking)
/// now lives in `BlockMergingTile`, which forwards submissions to the merge builder directly
/// and re-attaches blob sidecars from its own cache before handing a `BlockMergeResponse`
/// back here.
pub struct BlockMerger {
    curr_bid_slot: u64,
    config: RelayConfig,
    local_cache: LocalCache,
    best_merged_blocks: FxHashMap<Address, BestMergedBlock>,
    best_merged_gloas: FxHashMap<(Address, B256), BestMergedGloas>,
    /// Base block hashes for which `get_header` found that the merged bid only differed
    /// from the original in the payment tx (and lost out on value because of it). Checked
    /// again in `prepare_merged_payload_for_storage` so we can log when the same original
    /// block gets reprocessed.
    flagged_payment_tx_only_blocks: FxHashSet<BlockHash>,
}

impl BlockMerger {
    pub fn new(curr_bid_slot: u64, local_cache: LocalCache, config: RelayConfig) -> Self {
        Self {
            curr_bid_slot,
            config,
            local_cache,
            best_merged_blocks: FxHashMap::with_capacity_and_hasher(16, Default::default()),
            best_merged_gloas: FxHashMap::with_capacity_and_hasher(16, Default::default()),
            flagged_payment_tx_only_blocks: FxHashSet::with_capacity_and_hasher(16, FxBuildHasher),
        }
    }
}

impl BlockMerger {
    pub fn on_new_slot(&mut self, bid_slot: u64) {
        info!(old_slot = %self.curr_bid_slot, new_slot = %bid_slot, "resetting block merger slot");
        self.curr_bid_slot = bid_slot;
        self.best_merged_blocks.clear();
        self.best_merged_gloas.clear();
        self.flagged_payment_tx_only_blocks.clear();
    }

    #[timed]
    pub fn get_header(
        &mut self,
        original_bid: &PayloadEntry,
        is_mev_boost: bool,
    ) -> Option<PayloadEntry> {
        trace!("fetching merged header");
        let start_time = Instant::now();
        let coinbase = original_bid.execution_payload().fee_recipient;
        let Some(entry) = self.best_merged_blocks.get(&coinbase) else {
            MERGED_BID_DECISION.with_label_values(&["no_block_for_builder"]).inc();
            return None;
        };

        if is_mev_boost {
            self.local_cache
                .set_merged_block_top_bid(entry.bid.block_hash(), *original_bid.value());
        }

        let Some(original_bid_receive_ns) = original_bid.receive_ns() else {
            MERGED_BID_DECISION.with_label_values(&["missing_receive_time"]).inc();
            warn!(
                block_hash = %original_bid.block_hash(),
                "top bid has no receive timestamp, not serving merged header"
            );
            return None;
        };

        if !merged_bid_higher(
            (*entry.bid.value(), *entry.bid.block_hash()),
            (*original_bid.value(), *original_bid.block_hash()),
            entry.base_block_receive_ns,
            original_bid_receive_ns,
            entry.max_merged_bid_age_ms,
        ) {
            trace!("merged bid not higher");
            let original_block_hash = *original_bid.block_hash();
            if log_if_only_payment_tx_changed(
                original_block_hash,
                *entry.bid.block_hash(),
                entry.bid.bid_data_ref().builder_pubkey,
                &original_bid.execution_payload().transactions,
                &entry.bid.execution_payload().transactions,
            ) {
                self.flagged_payment_tx_only_blocks.insert(original_block_hash);
                MERGED_BID_DECISION.with_label_values(&["payment_tx_only"]).inc();
            }
            return None;
        }

        if entry.bid.parent_hash() != original_bid.parent_hash() {
            MERGED_BID_DECISION.with_label_values(&["parent_mismatch"]).inc();
            trace!("merged bid parent hash does not match original bid parent hash");
            return None;
        }
        MERGED_BID_DECISION.with_label_values(&["served"]).inc();

        record_step("get_header", start_time.elapsed());
        trace!("fetched merged header");

        if is_mev_boost {
            let now_ns = utcnow_ns();

            // Also look up the overall best merged block across all builders, so we can track
            // how often the best available merge is passed up because it doesn't match the
            // requesting builder's coinbase. No need to re-run the value/staleness/parent checks
            // above for this one — we just need its block hash.
            let overall_best_hash = self.overall_best_merged_block_hash();
            let is_top_builder = overall_best_hash == Some(*entry.bid.block_hash());

            self.local_cache.set_merged_block_header_served(
                entry.bid.block_hash(),
                now_ns,
                is_top_builder,
            );

            if let Some(overall_best_hash) = overall_best_hash &&
                overall_best_hash != *entry.bid.block_hash()
            {
                self.local_cache.set_merged_block_header_served(&overall_best_hash, now_ns, false);
            }
        }

        let builder_pubkey = entry.bid.bid_data_ref().builder_pubkey;
        if !self.serving_enabled(builder_pubkey) {
            info!(%builder_pubkey, "merged header serving disabled, not returning merged header");

            let state_root = entry.bid.execution_payload().state_root;
            if state_root == B256::ZERO {
                warn!(
                    %state_root,
                    "merged header has zero state root, this is likely a bug in the merge builder"
                );
            }
            return None;
        }

        let state_root = entry.bid.execution_payload().state_root;
        if state_root == B256::ZERO {
            error!(
                %state_root,
                "merged header has zero state root, this is an invalid payload and should not be returned to the proposer. This is likely a bug in the merge builder."
            );
            return None;
        }

        Some(entry.bid.clone())
    }

    fn serving_enabled(&self, builder_pubkey: &BlsPublicKeyBytes) -> bool {
        let allowlist = &self.config.block_merging_config.serve_merged_headers_allowlist;
        allowlist.contains(builder_pubkey) || self.local_cache.merged_headers_enabled()
    }

    /// The merged block to serve in place of the sorter's `original` Gloas bid, if any.
    pub fn gloas_header(&self, original: &GloasPayload, parent_root: B256) -> Option<B256> {
        let trace = original.submission.bid_trace();
        let Some(entry) =
            self.best_merged_gloas.get(&(original.submission.fee_recipient(), parent_root))
        else {
            MERGED_BID_DECISION.with_label_values(&["no_block_for_builder"]).inc();
            return None;
        };
        if !merged_bid_higher(
            (entry.value, entry.block_hash),
            (trace.value, trace.block_hash),
            entry.base_block_receive_ns,
            original.receive_ns,
            entry.max_merged_bid_age_ms,
        ) {
            return None;
        }
        if entry.parent_hash != trace.parent_hash {
            MERGED_BID_DECISION.with_label_values(&["parent_mismatch"]).inc();
            return None;
        }
        if !self.serving_enabled(&entry.builder_pubkey) {
            return None;
        }
        MERGED_BID_DECISION.with_label_values(&["served"]).inc();
        Some(entry.block_hash)
    }

    /// The merged block as a Gloas submission in the base's name, recorded and remembered
    /// as the base coinbase's best merge.
    pub fn prepare_merged_gloas_payload(
        &mut self,
        response: &BlockMergeResponse,
        base: &GloasPayload,
        max_execution_payment: Option<u64>,
    ) -> Option<GloasBidSubmission> {
        let trace = base.submission.bid_trace();
        if response.proposer_value <= trace.value {
            MERGE_STORE.with_label_values(&["not_valuable"]).inc();
            return None;
        }
        if check_gloas_trusted_cap(response.proposer_value, max_execution_payment).is_err() {
            MERGE_STORE.with_label_values(&["above_max"]).inc();
            return None;
        }
        let payload = &response.execution_payload;
        let message = GloasBidTrace {
            trace: BidTrace {
                slot: trace.slot,
                parent_hash: payload.parent_hash,
                block_hash: payload.block_hash,
                builder_pubkey: trace.builder_pubkey,
                proposer_pubkey: trace.proposer_pubkey,
                proposer_fee_recipient: trace.proposer_fee_recipient,
                gas_limit: payload.gas_limit,
                gas_used: payload.gas_used,
                value: response.proposer_value,
            },
            parent_block_root: base.submission.message.parent_block_root,
        };
        let merged = merged_gloas_submission(response, message)?;
        self.record_merged_block(response, trace.value, Original {
            tx_count: base.submission.num_txs(),
            blob_count: base.submission.num_blobs(),
            gas_used: trace.gas_used,
        });
        self.best_merged_gloas.insert(
            (base.submission.fee_recipient(), base.submission.message.parent_block_root),
            BestMergedGloas {
                base_block_receive_ns: base.receive_ns,
                max_merged_bid_age_ms: self.max_merged_bid_age_ms(&trace.builder_pubkey),
                block_hash: payload.block_hash,
                parent_hash: payload.parent_hash,
                value: response.proposer_value,
                builder_pubkey: trace.builder_pubkey,
            },
        );
        MERGE_STORE.with_label_values(&["stored"]).inc();
        MERGE_STORE_DELTA.observe(gwei(response.proposer_value.saturating_sub(trace.value)));
        Some(merged)
    }

    fn max_merged_bid_age_ms(&self, builder_pubkey: &BlsPublicKeyBytes) -> u64 {
        // Only `builder_id` is read here; it keys the per-builder staleness override.
        let builder_id =
            self.local_cache.get_builder_info(builder_pubkey).and_then(|i| i.builder_id);
        self.config.block_merging_config.max_merged_bid_age_ms_for(builder_id.as_deref())
    }

    fn record_merged_block(
        &self,
        response: &BlockMergeResponse,
        original_value: U256,
        original: Original,
    ) {
        let mut trace = response.trace.clone();
        trace.finalize_time_ns = utcnow_ns();
        let total_merged_value = response
            .builder_inclusions
            .values()
            .fold(U256::ZERO, |acc, inclusion| acc + inclusion.contribution);
        self.local_cache.save_merged_block(MergedBlock {
            slot: self.curr_bid_slot,
            block_number: response.execution_payload.block_number,
            original_block_hash: response.base_block_hash,
            block_hash: response.execution_payload.block_hash,
            original_value,
            proposer_value: response.proposer_value,
            total_merged_value,
            base_builder_revenue: response.base_builder_revenue,
            relay_revenue: response.relay_revenue,
            original_tx_count: original.tx_count,
            merged_tx_count: response.execution_payload.transactions.len(),
            original_blob_count: original.blob_count,
            merged_blob_count: response.blobs_bundle.blobs.len(),
            original_gas_used: original.gas_used,
            merged_gas_used: response.execution_payload.gas_used,
            builder_inclusions: response.builder_inclusions.clone(),
            trace,
            unmerged_txs: response.unmerged_txs.clone(),
            tx_builders: response.tx_builders.clone(),
        });
    }

    #[timed]
    pub fn prepare_merged_payload_for_storage(
        &mut self,
        response: BlockMergeResponse,
        original_payload: PayloadAndBlobs,
        original_value: U256,
        builder_pubkey: BlsPublicKeyBytes,
        base_block_receive_ns: u64,
    ) -> Result<PayloadEntry, PayloadMergingError> {
        debug!(?response.builder_inclusions, %response.proposer_value, "preparing merged payload for storage");
        let start_time = Instant::now();

        if response.proposer_value <= original_value {
            warn!(
                original = %original_value,
                merged = %response.proposer_value,
                "merged payload value is not higher than original bid"
            );
            MERGE_STORE.with_label_values(&["not_valuable"]).inc();
            return Err(PayloadMergingError::MergedPayloadNotValuable {
                original: original_value,
                merged: response.proposer_value,
            });
        }

        let original_block_hash = original_payload.execution_payload.block_hash;
        if self.flagged_payment_tx_only_blocks.remove(&original_block_hash) {
            info!(
                %original_block_hash,
                %builder_pubkey,
                "original payload previously flagged for a payment-tx-only merge is being merged again"
            );
        }

        let (base_read_ns, accept_ns) = (response.base_read_ns, response.accept_ns);
        let block_hash = response.execution_payload.block_hash;
        let response_value = response.proposer_value;

        self.record_merged_block(&response, original_value, Original {
            tx_count: original_payload.execution_payload.transactions.len(),
            blob_count: original_payload.blobs_bundle.blobs.len(),
            gas_used: original_payload.execution_payload.gas_used,
        });

        trace!(%block_hash, "stored merged block in local cache");

        let withdrawals_root = response.execution_payload.withdrawals_root();

        let payload_and_blobs = PayloadAndBlobs {
            execution_payload: response.execution_payload,
            blobs_bundle: response.blobs_bundle,
        };

        let bid_data = PayloadBidData {
            withdrawals_root,
            execution_requests: response.execution_requests,
            value: response.proposer_value,
            tx_root: None,
            builder_pubkey,
        };

        trace!(%block_hash, %response.proposer_value, "merged payload ready for storage");

        let new_bid = PayloadEntry::new_gossip(payload_and_blobs, bid_data);

        // Store locally to serve header requests, keyed by the beneficiary/coinbase
        // address of the base block the merge was built from, so that a merge for one
        // builder's block can never be served in place of another builder's original bid.
        let coinbase = original_payload.execution_payload.fee_recipient;
        let max_merged_bid_age_ms = self.max_merged_bid_age_ms(&builder_pubkey);
        self.best_merged_blocks.insert(coinbase, BestMergedBlock {
            base_block_receive_ns,
            max_merged_bid_age_ms,
            bid: new_bid.clone(),
        });

        MERGE_STORE.with_label_values(&["stored"]).inc();
        let stored_ns = Nanos::now().0;
        observe_pipe("accept_to_store", accept_ns, stored_ns);
        observe_pipe("read_to_first_store", base_read_ns, stored_ns);
        MERGE_STORE_DELTA.observe(gwei(response_value.saturating_sub(original_value)));

        record_step("prepare_merged_payload_for_storage", start_time.elapsed());

        // Return the payload entry to be stored for get payload calls
        Ok(new_bid)
    }

    /// Block hash of the highest-value merged block across all builders, regardless of
    /// coinbase. `best_merged_blocks` only holds one entry per coinbase (the latest merge
    /// submitted for it, not necessarily the best-ever), so the overall best can change as
    /// entries are overwritten — it has to be computed fresh rather than tracked
    /// incrementally. The map is bounded by the number of distinct builders merging in a
    /// slot, so scanning it here is cheap.
    fn overall_best_merged_block_hash(&self) -> Option<B256> {
        self.best_merged_blocks.values().max_by_key(|b| *b.bid.value()).map(|b| *b.bid.block_hash())
    }
}

struct BestMergedBlock {
    /// Relay-side receive time, kept on the same clock as the top bid used at `get_header`.
    base_block_receive_ns: u64,
    /// Resolved for the base block's `builder_id` when the merge was stored, so `get_header`
    /// does not repeat the lookup per request.
    max_merged_bid_age_ms: u64,
    bid: PayloadEntry,
}

/// `BestMergedBlock` for a Gloas base; the payload itself sits in the auctioneer's store.
struct BestMergedGloas {
    base_block_receive_ns: u64,
    max_merged_bid_age_ms: u64,
    block_hash: B256,
    parent_hash: B256,
    value: U256,
    builder_pubkey: BlsPublicKeyBytes,
}

/// What the merged block's record keeps of the base it improved on.
struct Original {
    tx_count: usize,
    blob_count: usize,
    gas_used: u64,
}

/// Checks whether the merged block kept the original builder's tx ordering completely
/// unchanged except for the payment tx (the last tx in the original block), with any
/// additional orders appended after it. When that's the case, this is logged since it
/// indicates the merge only affected the payment tx rather than tx ordering/content.
/// Returns whether the condition was detected (and thus logged).
fn log_if_only_payment_tx_changed(
    base_block_hash: B256,
    merged_block_hash: B256,
    builder_pubkey: &BlsPublicKeyBytes,
    original_txs: &Transactions,
    merged_txs: &Transactions,
) -> bool {
    let Some(payment_tx_index) = original_txs.len().checked_sub(1) else {
        return false;
    };

    if merged_txs.len() <= payment_tx_index {
        return false;
    }

    let prefix_unchanged = original_txs[..payment_tx_index] == merged_txs[..payment_tx_index];
    let payment_tx_changed = original_txs[payment_tx_index] != merged_txs[payment_tx_index];

    if !(prefix_unchanged && payment_tx_changed) {
        return false;
    }

    info!(
        %base_block_hash,
        %merged_block_hash,
        %builder_pubkey,
        prefix_tx_count = payment_tx_index,
        appended_tx_count = merged_txs.len() - original_txs.len(),
        original_payment_tx = %original_txs[payment_tx_index].0,
        merged_payment_tx = %merged_txs[payment_tx_index].0,
        "merge kept original builder tx ordering unchanged except for the payment tx"
    );
    true
}

/// Wei as gwei, saturating rather than panicking on an absurd value.
fn gwei(v: U256) -> f64 {
    let wei: f64 = if v > U256::from(u128::MAX) { u128::MAX as f64 } else { v.to::<u128>() as f64 };
    wei / 1e9
}

/// Bids are `(value, block hash)`.
fn merged_bid_higher(
    merged_bid: (U256, B256),
    original_bid: (U256, B256),
    base_block_receive_ns: u64,
    original_bid_receive_ns: u64,
    max_merged_bid_age_ms: u64,
) -> bool {
    // Comparing both ages at the same instant reduces to the difference between their receive
    // times. Saturation treats a base newer than the current bid as having no lag.
    let base_lag_ms = original_bid_receive_ns.saturating_sub(base_block_receive_ns) / 1_000_000;
    // Recorded for every decision, so the margin distribution shows both the
    // edge we win by and the ratchet we lose to.
    let (direction, margin) = if merged_bid.0 > original_bid.0 {
        ("ahead", merged_bid.0 - original_bid.0)
    } else {
        ("behind", original_bid.0 - merged_bid.0)
    };
    MERGED_BID_MARGIN.with_label_values(&[direction]).observe(gwei(margin));

    // If the current best bid has equal or higher value, we use that
    if merged_bid.0 <= original_bid.0 {
        MERGED_BID_DECISION.with_label_values(&["not_higher"]).inc();
        MERGED_BID_AGE.with_label_values(&["not_higher"]).observe(base_lag_ms as f64);
        debug!(
            "merged bid {:?} with value {:?} is not higher than regular bid, using regular bid, value = {:?}, block_hash = {:?}",
            merged_bid.1, merged_bid.0, original_bid.0, original_bid.1
        );
        return false;
    }
    // If the merge base is too far behind the current bid from this builder, use the current bid.
    if base_lag_ms > max_merged_bid_age_ms {
        MERGED_BID_DECISION.with_label_values(&["stale"]).inc();
        MERGED_BID_AGE.with_label_values(&["stale"]).observe(base_lag_ms as f64);
        debug!(
            "merged bid {:?} with value {:?} is based on a block {} ms older than the regular bid, using regular bid with value {:?}, block hash {:?}",
            merged_bid.1, merged_bid.0, base_lag_ms, original_bid.0, original_bid.1
        );
        return false;
    }

    MERGED_BID_AGE.with_label_values(&["higher"]).observe(base_lag_ms as f64);
    debug!("using merged bid, value = {:?}, block_hash = {:?}", merged_bid.0, merged_bid.1);
    true
}

pub fn record_step(label: &str, duration: Duration) {
    let value = duration.as_nanos() as f64 / 1000.0;
    MERGE_TRACE_LATENCY.with_label_values(&[label]).observe(value);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use helix_types::{BlobsBundle, ExecutionPayload, ExecutionRequests, TestRandom};
    use rand::{SeedableRng, rngs::SmallRng};

    use super::*;

    fn bid(value: u64) -> PayloadEntry {
        let mut rng = SmallRng::seed_from_u64(value);
        PayloadEntry::new_gossip(
            PayloadAndBlobs {
                execution_payload: Arc::new(ExecutionPayload::random_for_test(&mut rng)),
                blobs_bundle: Arc::new(BlobsBundle::default()),
            },
            PayloadBidData {
                withdrawals_root: B256::ZERO,
                tx_root: None,
                execution_requests: Arc::new(ExecutionRequests::default()),
                value: U256::from(value),
                builder_pubkey: BlsPublicKeyBytes::default(),
            },
        )
    }

    #[test]
    fn merged_bid_staleness_is_relative_to_latest_bid_receive_time() {
        let merged_bid = bid(2);
        let original_bid = bid(1);
        let base_receive_ns = 1_000_000_000;

        let merged_bid = (*merged_bid.value(), *merged_bid.block_hash());
        let original_bid = (*original_bid.value(), *original_bid.block_hash());

        assert!(merged_bid_higher(
            merged_bid,
            original_bid,
            base_receive_ns,
            base_receive_ns + 250_000_000,
            250,
        ));
        assert!(!merged_bid_higher(
            merged_bid,
            original_bid,
            base_receive_ns,
            base_receive_ns + 251_000_000,
            250,
        ));
    }
}
