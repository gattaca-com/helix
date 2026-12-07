use std::sync::atomic::Ordering;

use alloy_primitives::{B256, U256};
use flux::{spine::SpineProducers, timing::Nanos};
use flux_profiler::timed;
use flux_utils::ArrayStr;
use helix_common::{
    self, BuilderInfo, SubmissionTrace,
    bid_submission::OptimisticVersion,
    metrics::{
        BID_ADJUSTMENT_LATENCY, HYDRATION_BLOB_CACHE_HITS, HYDRATION_TX_CACHE_HITS,
        SUB_STEP_HYDRATION, SUB_STEP_VALIDATED, SUBMISSION_REJECTS,
    },
    record_submission_step,
};
use helix_types::{SignedBidSubmission, Submission};
use tracing::error;

use crate::{
    api::builder::error::BuilderApiError,
    auctioneer::{
        bid_adjustor::BidAdjustor,
        bid_sorter::Bid,
        context::{Context, send_submission_result},
        types::{GloasPayload, PayloadEntry, QuarantinedPayload, SlotData, SubmissionData},
    },
    simulator::{SimPriority, ValidationRequest, ValidationResult},
    spine::{
        HelixSpineProducers,
        messages::{
            BidUpdate, RejectStage, SimUpdate, SubmissionHandled, SubmissionOutcome,
            SubmissionRejected,
        },
    },
};

impl<B: BidAdjustor> Context<B> {
    #[timed]
    pub(super) fn handle_submission(
        &mut self,
        submission_data: &SubmissionData,
        slot_data: &SlotData,
        loop_ns: Nanos,
        producers: &mut HelixSpineProducers,
    ) {
        let mut handled = SubmissionHandled {
            submission_id: submission_data.submission_id,
            block_hash: *submission_data.block_hash(),
            loop_ns,
            ..Default::default()
        };
        // Taken out of `self` because handling borrows `self` mutably; put back on every
        // exit, which is why handling is a separate function with early returns.
        let mut builder_info = std::mem::take(&mut self.builder_info_buf);
        if !self
            .cache
            .get_builder_info_into(submission_data.submission.builder_pubkey(), &mut builder_info)
        {
            builder_info.clone_from(&self.unknown_builder_info);
        }
        self.handle_submission_inner(
            submission_data,
            &builder_info,
            slot_data,
            &mut handled,
            producers,
        );
        self.builder_info_buf = builder_info;
        handled.finished_ns = Nanos::now();
        producers.produce(handled);
    }

    fn handle_submission_inner(
        &mut self,
        submission_data: &SubmissionData,
        builder_info: &BuilderInfo,
        slot_data: &SlotData,
        handled: &mut SubmissionHandled,
        producers: &mut HelixSpineProducers,
    ) {
        let submission_ref = submission_data.submission_ref;
        let submission_id = submission_data.submission_id;

        let start_val = Nanos::now();
        let payload_attributes =
            match self.validate_submission(submission_data, builder_info, slot_data) {
                Ok(v) => v,
                Err(e) => {
                    handled.outcome = SubmissionOutcome::ValidationFailed;
                    SUBMISSION_REJECTS
                        .with_label_values(&[
                            submission_data.submission.builder_pubkey().to_string().as_str(),
                            "validation",
                            (&e).into(),
                        ])
                        .inc();
                    producers.produce(SubmissionRejected {
                        submission_id,
                        builder_pubkey: *submission_data.submission.builder_pubkey(),
                        reason: ArrayStr::from_str_truncate((&e).into()),
                        stage: RejectStage::Validation,
                        ..Default::default()
                    });
                    // The auctioneer's hydration cache must still learn this submission's
                    // txs, blobs and withdrawals, otherwise subsequent submissions
                    // referencing them fail.
                    if let Submission::Dehydrated(d) = &submission_data.submission {
                        self.hydration_cache.feed(d);
                    }
                    send_submission_result(
                        producers,
                        &self.future_results,
                        submission_id,
                        submission_ref,
                        Err(BuilderApiError::BidValidation(e)),
                    );
                    return;
                }
            };
        handled.validated_ns = Nanos::now();
        let validated = handled.validated_ns.saturating_sub(start_val);

        let version = submission_data.version;
        let is_pessimistic = submission_data.is_pessimistic;
        let bid_adjustment_data = submission_data.bid_adjustment_data.clone();
        let mut trace = submission_data.trace;
        let bid = Bid::from_submission_data(submission_data, payload_attributes.parent_root());

        // Block hashes leak and only the simulator checks them. Known builders may claim an
        // unclaimed or own-builder_id hash; everything else is quarantined until simulated.
        let stored_builder = match &submission_data.submission {
            Submission::Full(SignedBidSubmission::Gloas(_)) => self
                .gloas_payloads
                .get_for_reveal(&bid.block_hash)
                .map(|stored| stored.submission.bid_trace().builder_pubkey),
            _ => self
                .payloads
                .get(&bid.block_hash)
                .map(|stored| *stored.bid_data_ref().builder_pubkey),
        };
        let is_trusted_claim = builder_info.builder_id.is_some() &&
            stored_builder.is_none_or(|stored| {
                stored == bid.builder_pubkey ||
                    self.cache
                        .get_builder_info(&stored)
                        .is_some_and(|s| s.builder_id == builder_info.builder_id)
            });

        // Sorted before hydrating so the top bid update does not wait on the
        // payload: `validate_submission` already checked it can be hydrated.
        let (optimistic_version, is_top_bid) = if self.sims.accept_optimistic() &&
            !self.failsafe_triggered.load(Ordering::Relaxed) &&
            is_trusted_claim &&
            self.should_process_optimistically(
                is_pessimistic,
                bid.value,
                builder_info,
                slot_data,
            ) {
            let is_top_bid = self.bid_sorter.sort(bid, &mut trace, true, producers);
            (OptimisticVersion::V1, is_top_bid)
        } else {
            let beats_top_bid = self
                .bid_sorter
                .top_bid_value(&payload_attributes.fork())
                .is_none_or(|top| bid.value > top);
            (OptimisticVersion::NotOptimistic, beats_top_bid)
        };
        let is_optimistic = optimistic_version.is_optimistic();
        handled.sorted_ns = Nanos::now();
        handled.is_optimistic = is_optimistic;
        handled.is_top_bid = is_top_bid;
        handled.is_trusted_claim = is_trusted_claim;

        let (submission, maybe_tx_root) =
            match self.hydrate(submission_data.submission.clone(), handled) {
                Ok(v) => v,
                Err(e) => {
                    handled.outcome = SubmissionOutcome::HydrationFailed;
                    // An optimistic bid is already sorted and stays there without a
                    // payload, so `get_header` serves nothing for its fork while it
                    // is the top bid.
                    error!(
                        ?e,
                        id = %submission_id,
                        block_hash = %bid.block_hash,
                        builder_pubkey = %bid.builder_pubkey,
                        is_optimistic,
                        "CRITICAL: hydration failed after pre-check passed"
                    );
                    SUBMISSION_REJECTS
                        .with_label_values(&[
                            submission_data.submission.builder_pubkey().to_string().as_str(),
                            "hydration",
                            e.category(),
                        ])
                        .inc();
                    producers.produce(SubmissionRejected {
                        submission_id,
                        builder_pubkey: *submission_data.submission.builder_pubkey(),
                        reason: ArrayStr::from_str_truncate(e.category()),
                        stage: RejectStage::Hydration,
                        ..Default::default()
                    });
                    send_submission_result(
                        producers,
                        &self.future_results,
                        submission_id,
                        submission_ref,
                        Err(BuilderApiError::InternalError),
                    );
                    record_submission_step(&SUB_STEP_VALIDATED, validated);
                    return;
                }
            };

        if is_optimistic {
            send_submission_result(
                producers,
                &self.future_results,
                submission_id,
                submission_ref,
                Ok(()),
            );
            handled.responded_ns = Nanos::now();
        }
        record_submission_step(&SUB_STEP_VALIDATED, validated);

        let req = ValidationRequest {
            priority: sim_priority(is_top_bid, is_optimistic),
            submission_id,
            is_top_bid,
            is_optimistic,
            apply_blacklist: slot_data.registration_data.entry.preferences.filtering.is_regional(),
            registered_gas_limit: slot_data.registration_data.entry.registration.message.gas_limit,
            parent_beacon_block_root: payload_attributes.parent_root(),
            inclusion_list: slot_data.il.clone().unwrap_or_default(),
            submission: submission.clone(),
            tx_root: maybe_tx_root,
            version,
            trace,
            receive_ns: trace.receive_ns.0,
            submission_ref,
        };

        self.send_to_sim(req, false, producers);

        match submission {
            SignedBidSubmission::Fulu(submission) => {
                let entry = PayloadEntry::new_submission(
                    submission,
                    payload_attributes.withdrawals_root,
                    maybe_tx_root,
                    bid_adjustment_data,
                    version,
                    trace,
                    payload_attributes.parent_beacon_block_root,
                );

                self.try_adjustments_dry_run(&entry, slot_data, producers);
                if is_trusted_claim {
                    self.store_data(entry, is_optimistic, submission_id, producers);
                } else {
                    self.record_entry(&entry, is_optimistic, submission_id, producers);
                    self.quarantined_payloads.insert(
                        (submission_id, *entry.block_hash()),
                        QuarantinedPayload::Fulu(entry),
                    );
                }
            }
            SignedBidSubmission::Gloas(submission) => {
                let fee_recipient =
                    slot_data.registration_data.entry.registration.message.fee_recipient;
                let entry = GloasPayload::new(submission, fee_recipient, trace.receive_ns.0);
                self.record_submission(
                    SignedBidSubmission::Gloas(entry.submission.clone()),
                    trace,
                    is_optimistic,
                    false,
                    submission_id,
                    producers,
                );
                let block_hash = entry.submission.bid_trace().block_hash;
                if is_trusted_claim {
                    self.gloas_payloads.insert(block_hash, entry);
                } else {
                    self.quarantined_payloads
                        .insert((submission_id, block_hash), QuarantinedPayload::Gloas(entry));
                }
            }
        }
    }

    #[timed]
    fn try_adjustments_dry_run(
        &mut self,
        entry: &PayloadEntry,
        slot_data: &SlotData,
        producers: &mut HelixSpineProducers,
    ) {
        if !self.completed_dry_run &&
            entry.is_adjustable() &&
            self.cache.adjustments_enabled.load(Ordering::Relaxed)
        {
            let start = Nanos::now();
            if let Some((adjusted_block, sim_request, _, strategy)) =
                self.bid_adjustor.try_apply_adjustments(entry, slot_data, true)
            {
                self.completed_dry_run = true;

                BID_ADJUSTMENT_LATENCY
                    .with_label_values(&[strategy])
                    .observe(start.elapsed().as_micros());

                let submission_id = sim_request.submission_id;
                self.store_data(
                    adjusted_block,
                    sim_request.is_optimistic,
                    submission_id,
                    producers,
                );
                self.send_to_sim(sim_request, true, producers);
            }
        }
    }

    #[timed]
    pub(super) fn sort_simulation_result(
        &mut self,
        result: &mut ValidationResult,
        producers: &mut HelixSpineProducers,
    ) -> bool {
        let Some(result) = &mut result.1 else {
            return false;
        };
        let quarantined = result.bid.as_ref().and_then(|bid| {
            self.quarantined_payloads.remove(&(result.submission_id, bid.block_hash))
        });

        let need_send_result = !result.optimistic_version.is_optimistic();
        match &mut result.result {
            Err(err) if err.is_demotable() => {
                if let Some(bid) = &result.bid {
                    self.bid_sorter.demote(bid.builder_pubkey, producers);
                }
                if need_send_result {
                    send_submission_result(
                        producers,
                        &self.future_results,
                        result.submission_id,
                        result.submission_ref,
                        Err(BuilderApiError::BlockSimulation(err.clone())),
                    );
                }
            }

            Err(_) => {
                // Non-demotable error — validity unknown, do not sort or update the top bid.
                if need_send_result {
                    send_submission_result(
                        producers,
                        &self.future_results,
                        result.submission_id,
                        result.submission_ref,
                        Err(BuilderApiError::InternalError),
                    );
                }
            }

            Ok(trace) => {
                let bid = result.bid.as_mut().expect("bid always Some on Ok path");
                let block_hash = bid.block_hash;
                // Block hash verified: release from quarantine.
                match quarantined {
                    Some(QuarantinedPayload::Fulu(entry)) => {
                        self.payloads.insert(block_hash, entry);
                    }
                    Some(QuarantinedPayload::Gloas(entry)) => {
                        self.gloas_payloads.insert(block_hash, entry);
                    }
                    None => {}
                }
                self.bid_sorter.sort(*bid, trace, false, producers);

                if need_send_result {
                    producers
                        .produce(BidUpdate { submission_id: result.submission_id, block_hash });
                    self.db.update_block_submission_live_ts(bid.slot, block_hash, Nanos::now().0);
                    send_submission_result(
                        producers,
                        &self.future_results,
                        result.submission_id,
                        result.submission_ref,
                        Ok(()),
                    );
                }
            }
        }

        need_send_result
    }

    pub fn store_data(
        &mut self,
        entry: PayloadEntry,
        is_optimistic: bool,
        submission_id: uuid::Uuid,
        producers: &mut HelixSpineProducers,
    ) {
        self.record_entry(&entry, is_optimistic, submission_id, producers);
        self.payloads.insert(*entry.block_hash(), entry);
    }

    fn record_entry(
        &mut self,
        entry: &PayloadEntry,
        is_optimistic: bool,
        submission_id: uuid::Uuid,
        producers: &mut HelixSpineProducers,
    ) {
        if let PayloadEntry::Submission(s) = entry {
            self.record_submission(
                SignedBidSubmission::Fulu(s.signed_bid_submission.clone()),
                s.submission_trace,
                is_optimistic,
                entry.is_adjusted(),
                submission_id,
                producers,
            );
        }
    }

    fn record_submission(
        &mut self,
        submission: SignedBidSubmission,
        trace: SubmissionTrace,
        is_optimistic: bool,
        is_adjusted: bool,
        submission_id: uuid::Uuid,
        producers: &mut HelixSpineProducers,
    ) {
        let opt_version =
            if is_optimistic { OptimisticVersion::V1 } else { OptimisticVersion::NotOptimistic };
        // For optimistic submissions the bid is live as soon as it is stored.
        // For non-optimistic, live_ts is updated when the simulation result arrives.
        let live_ts = if is_optimistic {
            producers.produce(BidUpdate { submission_id, block_hash: *submission.block_hash() });
            Some(Nanos::now().0)
        } else {
            None
        };
        self.db.store_block_submission(submission, trace, opt_version, is_adjusted, live_ts);
    }

    pub fn send_to_sim(
        &mut self,
        req: ValidationRequest,
        fast_track: bool,
        producers: &mut HelixSpineProducers,
    ) {
        if let Some(started) = self.sims.dispatch(req, fast_track) {
            producers.produce(SimUpdate::Started(started));
        }
    }

    fn should_process_optimistically(
        &self,
        is_pessimistic: bool,
        value: U256,
        builder_info: &BuilderInfo,
        slot_data: &SlotData,
    ) -> bool {
        !is_pessimistic &&
            !slot_data.registration_data.entry.preferences.disable_optimistic &&
            builder_info.is_optimistic &&
            value <= builder_info.collateral &&
            (!slot_data.registration_data.entry.preferences.filtering.is_regional() ||
                builder_info.can_process_regional_slot_optimistically())
    }

    #[timed]
    fn hydrate(
        &mut self,
        submission: Submission,
        handled: &mut SubmissionHandled,
    ) -> Result<(SignedBidSubmission, Option<B256>), BuilderApiError> {
        match submission {
            Submission::Full(full) => Ok((full, None)),
            Submission::Dehydrated(dehydrated) => {
                let start = Nanos::now();
                let max_blobs_per_block = self.chain_info.max_blobs_per_block();

                let hydrated = self.hydration_cache.hydrate(dehydrated, max_blobs_per_block)?;

                handled.hydrated_ns = Nanos::now();
                handled.tx_cache_hits = hydrated.tx_cache_hits as u32;
                handled.blob_cache_hits = hydrated.blob_cache_hits as u32;
                record_submission_step(
                    &SUB_STEP_HYDRATION,
                    handled.hydrated_ns.saturating_sub(start),
                );

                HYDRATION_TX_CACHE_HITS.inc_by(hydrated.tx_cache_hits as u64);
                HYDRATION_BLOB_CACHE_HITS.inc_by(hydrated.blob_cache_hits as u64);

                hydrated.submission.validate_payload_ssz_lengths(max_blobs_per_block)?;

                Ok((SignedBidSubmission::Fulu(hydrated.submission), hydrated.tx_root))
            }
        }
    }
}

/// A bid that would be served now outranks everything. Below that a live optimistic bid,
/// which can be served without a simulation, outranks a bid that cannot win at all.
fn sim_priority(is_top_bid: bool, is_optimistic: bool) -> SimPriority {
    if is_top_bid {
        SimPriority::Top
    } else if is_optimistic {
        SimPriority::Sample
    } else {
        SimPriority::Low
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bid_that_would_be_served_outranks_every_other_class() {
        assert_eq!(sim_priority(true, true), SimPriority::Top);
        assert_eq!(sim_priority(true, false), SimPriority::Top);
        assert!(SimPriority::Top > SimPriority::Sample);
        assert!(SimPriority::Sample > SimPriority::Low);
        assert!(SimPriority::Low > SimPriority::PreviousSlot);
    }

    #[test]
    fn a_live_optimistic_bid_outranks_one_that_cannot_win() {
        assert_eq!(sim_priority(false, true), SimPriority::Sample);
        assert_eq!(sim_priority(false, false), SimPriority::Low);
    }
}
