use std::{borrow::Borrow, cell::RefCell, sync::Arc};

use alloy_primitives::B256;
use flux::{
    spine::{DCacheRead, SpineDCacheConsumer, SpineProducers},
    tile::Tile,
    timing::{InternalMessage, Nanos},
};
use flux_profiler::timed;
use flux_utils::{ArrayStr, SharedVector};
use helix_common::{
    RelayConfig, SubmissionTrace,
    api::builder_api::MAX_PAYLOAD_LENGTH,
    chain_info::ChainInfo,
    decoder::{Encoding, SubmissionDecoder, SubmissionDecoderParams},
    local_cache::LocalCache,
    metrics::{
        SUB_STEP_RECV_DECODED, SUB_STEP_RECV_WORKER, SUB_STEP_SIGNATURE, SUBMISSION_REJECTS,
    },
    record_submission_step, record_submission_step_ns,
    utils::utcnow_ns,
};
use helix_types::{
    BidAdjustmentData, BlockMergingDataV2, BlockValidationError, BlsPublicKeyBytes, Compression,
    MergeType, SignedBidSubmission, Slot, Submission, SubmissionVersion,
};
use rustc_hash::FxHashMap;
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
    HelixSpine,
    api::{FutureBidSubmissionResult, builder::error::BuilderApiError},
    auctioneer::{
        InternalBidSubmissionHeader, SubmissionData, SubmissionRef, send_submission_result,
    },
    housekeeper::SlotUpdate,
    spine::{
        HelixSpineProducers,
        messages::{
            DecodedSubmission, NewBidSubmission, NewTcpBidSubmission, PayloadCompression,
            PayloadEncoding, RejectStage, SlotMsg, SubmissionRejected,
        },
    },
};

/// Per-slot decode outcomes. `decoded_ok + decode_errors.values().sum() ==`
/// total submissions the decoder saw this slot.
#[derive(Default)]
struct DecodeStats {
    decoded_ok: u32,
    decode_errors: FxHashMap<&'static str, u32>,
}

pub struct DecoderTile {
    chain_info: ChainInfo,
    cache: LocalCache,
    config: RelayConfig,
    decoded: Arc<SharedVector<SubmissionData>>,
    future_results: Arc<SharedVector<FutureBidSubmissionResult>>,
    buffer: RefCell<Vec<u8>>,
    core: usize,
    slot_events: Arc<SharedVector<SlotUpdate>>,
    bid_slot: u64,
    stats: RefCell<DecodeStats>,
    lane: Lane,
}

#[derive(Clone, Copy)]
pub enum Lane {
    All,
    HttpOnly,
    TcpOnly,
}

impl Lane {
    /// Workers share both lanes only when there are no TCP-only workers.
    pub fn for_shared_core(has_tcp_only_workers: bool) -> Self {
        if has_tcp_only_workers { Self::HttpOnly } else { Self::All }
    }
}

/// What one decode took, carried from the read to the publish.
#[derive(Clone, Copy, Default)]
struct DecodeCost {
    start_ns: u64,
    payload_bytes: u32,
    decompressed_bytes: u32,
    decompress_ns: Nanos,
    size_hint_bytes: u32,
    sigverify_ns: Nanos,
}

impl Borrow<NewBidSubmission> for NewTcpBidSubmission {
    fn borrow(&self) -> &NewBidSubmission {
        &self.inner
    }
}

impl Tile<HelixSpine> for DecoderTile {
    fn loop_body(&mut self, adapter: &mut flux::spine::SpineAdapter<HelixSpine>) {
        adapter.consume(|msg: SlotMsg, _| self.on_slot_msg(msg));

        match self.lane {
            Lane::All => {
                self.consume::<NewTcpBidSubmission>(adapter);
                self.consume::<NewBidSubmission>(adapter);
            }
            Lane::HttpOnly => self.consume::<NewBidSubmission>(adapter),
            Lane::TcpOnly => self.consume::<NewTcpBidSubmission>(adapter),
        }
    }

    fn try_init(&mut self, adapter: &mut flux::spine::SpineAdapter<HelixSpine>) -> bool {
        match self.lane {
            Lane::All => {
                adapter.set_collaborative_group_dcache::<NewTcpBidSubmission>("decoder_tcp_only");
                adapter.set_collaborative_group_dcache::<NewBidSubmission>("decoder");
            }
            Lane::HttpOnly => adapter.set_collaborative_group_dcache::<NewBidSubmission>("decoder"),
            Lane::TcpOnly => {
                adapter.set_collaborative_group_dcache::<NewTcpBidSubmission>("decoder_tcp_only")
            }
        }
        true
    }

    fn name(&self) -> flux::tile::TileName {
        let mut name = flux_utils::short_typename::<Self>();
        name.push_str_truncate(self.core.to_string().as_str());
        name
    }
}

impl DecoderTile {
    fn consume<T>(&mut self, adapter: &mut flux::spine::SpineAdapter<HelixSpine>)
    where
        T: Borrow<NewBidSubmission> + Copy + 'static,
        <HelixSpine as flux::spine::FluxSpine>::Consumers: AsMut<SpineDCacheConsumer<T>>,
    {
        adapter.consume_with_dcache_collaborative_internal_message(
            |msg: &InternalMessage<T>, dcache_payload, _| {
                let new_bid: &NewBidSubmission = (**msg).borrow();
                let payload = &dcache_payload[new_bid.payload_offset..];
                let mut cost = DecodeCost {
                    start_ns: utcnow_ns(),
                    payload_bytes: payload.len() as u32,
                    ..Default::default()
                };
                let result = DecoderTile::handle_block_submission(
                    &self.cache,
                    &self.chain_info,
                    &self.config,
                    &new_bid.submission_ref,
                    &new_bid.header,
                    payload,
                    &mut self.buffer.borrow_mut(),
                    new_bid.trace,
                    new_bid.expected_pubkey(),
                    self.bid_slot,
                    &mut cost,
                );
                (result, cost)
            },
            |res, producers| match res {
                DCacheRead::Ok((msg, (result, cost))) => {
                    let new_bid: &NewBidSubmission = (*msg).borrow();
                    self.record_decode_result(
                        &result,
                        new_bid.header.submission_id,
                        new_bid.expected_pubkey(),
                        producers,
                    );
                    Self::handle_result(
                        &self.decoded,
                        &self.future_results,
                        result,
                        cost,
                        new_bid.header.submission_id,
                        new_bid.submission_ref,
                        producers,
                    );
                }
                DCacheRead::NoRef(msg) | DCacheRead::Lost(msg) => {
                    let new_bid: &NewBidSubmission = (*msg).borrow();
                    warn!(id = %new_bid.header.submission_id, "bid submission payload lost");
                    self.record_decode_result(
                        &Err(BuilderApiError::InternalError),
                        new_bid.header.submission_id,
                        new_bid.expected_pubkey(),
                        producers,
                    );
                    send_submission_result(
                        producers,
                        &self.future_results,
                        new_bid.header.submission_id,
                        new_bid.submission_ref,
                        Err(BuilderApiError::InternalError),
                    );
                }
                DCacheRead::SpedPast => {}
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cache: LocalCache,
        chain_info: ChainInfo,
        config: RelayConfig,
        future_results: Arc<SharedVector<FutureBidSubmissionResult>>,
        decoded: Arc<SharedVector<SubmissionData>>,
        slot_events: Arc<SharedVector<SlotUpdate>>,
        core: usize,
        lane: Lane,
    ) -> Self {
        Self {
            chain_info,
            cache,
            config,
            decoded,
            future_results,
            buffer: RefCell::new(Vec::with_capacity(MAX_PAYLOAD_LENGTH)),
            core,
            slot_events,
            bid_slot: 0,
            lane,
            stats: RefCell::new(DecodeStats::default()),
        }
    }

    fn on_slot_msg(&mut self, msg: SlotMsg) {
        let Some(ev) = self.slot_events.get(msg.slot_update_id) else { return };
        let bid_slot = ev.bid_slot.as_u64();
        if bid_slot <= self.bid_slot {
            return;
        }
        self.report_slot_stats();
        self.bid_slot = bid_slot;
    }

    fn report_slot_stats(&self) {
        if self.bid_slot == 0 {
            return;
        }
        let stats = std::mem::take(&mut *self.stats.borrow_mut());
        let decode_errors: u32 = stats.decode_errors.values().sum();
        let errors_by_category = stats.decode_errors;
        let merge_data_denylist = &self.config.block_merging_config.merge_data_denylist;
        info!(
            bid_slot = self.bid_slot,
            submissions_seen = stats.decoded_ok + decode_errors,
            decoded_ok = stats.decoded_ok,
            decode_errors,
            ?errors_by_category,
            merge_data_denied_builders = merge_data_denylist.len(),
            "bid decoder slot stats"
        );
    }

    fn record_decode_result(
        &self,
        result: &Result<SubmissionData, BuilderApiError>,
        submission_id: Uuid,
        expected_pubkey: Option<&BlsPublicKeyBytes>,
        producers: &mut HelixSpineProducers,
    ) {
        let mut stats = self.stats.borrow_mut();
        match result {
            Ok(_) => stats.decoded_ok += 1,
            Err(e) => {
                *stats.decode_errors.entry(e.category()).or_insert(0) += 1;
                SUBMISSION_REJECTS
                    .with_label_values(&[
                        expected_pubkey.map_or("unknown".to_string(), |k| k.to_string()).as_str(),
                        "decode",
                        e.category(),
                    ])
                    .inc();
                producers.produce(SubmissionRejected {
                    submission_id,
                    builder_pubkey: expected_pubkey.copied().unwrap_or_default(),
                    reason: ArrayStr::from_str_truncate(e.category()),
                    stage: RejectStage::Decode,
                    ..Default::default()
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[timed]
    fn handle_block_submission(
        cache: &LocalCache,
        chain_info: &ChainInfo,
        config: &RelayConfig,
        submission_ref: &SubmissionRef,
        header: &InternalBidSubmissionHeader,
        payload: &[u8],
        buffer: &mut Vec<u8>,
        mut trace: SubmissionTrace,
        expected_pubkey: Option<&BlsPublicKeyBytes>,
        bid_slot: u64,
        cost: &mut DecodeCost,
    ) -> Result<SubmissionData, BuilderApiError> {
        record_submission_step_ns(&SUB_STEP_RECV_WORKER, trace.receive_ns.0, cost.start_ns);
        let (
            submission,
            withdrawals_root,
            version,
            merging_data,
            bid_adjustment_data,
            decoder_params,
        ) = Self::try_handle_block_submission(
            cache,
            chain_info,
            config,
            header,
            expected_pubkey,
            payload,
            buffer,
            &mut trace,
            bid_slot,
            cost,
        )?;

        let merge_data_denied =
            config.block_merging_config.is_merge_data_denied(submission.builder_pubkey());

        // Carried through raw (index-based, unexpanded) for `BlockMergingTile`, which
        // resolves tx bytes and caches blob sidecars itself when forwarding to the merge
        // builder — no need to do that work here on the submission hot path.
        let merging_data = if config.block_merging_config.is_enabled &&
            header.merge_type != MergeType::Pause &&
            !merge_data_denied
        {
            // Dry run only: unannotated collateralized submissions count as append-only.
            merging_data.or_else(|| {
                config
                    .block_merging_config
                    .treat_as_append_only(submission.fee_recipient())
                    .then(|| BlockMergingDataV2::append_only(submission.fee_recipient()))
            })
        } else {
            None
        };

        let submission_data = SubmissionData {
            submission_id: header.submission_id,
            submission_ref: *submission_ref,
            submission,
            version,
            merging_data,
            bid_adjustment_data,
            withdrawals_root,
            trace,
            decoder_params,
            is_pessimistic: header.flags.pessimistic(),
        };

        Ok(submission_data)
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    #[timed]
    fn try_handle_block_submission(
        cache: &LocalCache,
        chain_info: &ChainInfo,
        config: &RelayConfig,
        header: &InternalBidSubmissionHeader,
        expected_pubkey: Option<&BlsPublicKeyBytes>,
        payload: &[u8],
        buffer: &mut Vec<u8>,
        trace: &mut SubmissionTrace,
        bid_slot: u64,
        cost: &mut DecodeCost,
    ) -> Result<
        (
            Submission,
            Option<B256>,
            SubmissionVersion,
            Option<BlockMergingDataV2>,
            Option<BidAdjustmentData>,
            SubmissionDecoderParams,
        ),
        BuilderApiError,
    > {
        let with_mergeable_data = header.merge_type.is_some();
        let with_adjustments = header.flags.with_adjustments();
        let is_dehydrated = header.flags.is_dehydrated();
        let dehydrated_v2 = header.flags.dehydrated_v2();
        let merging_v2 = header.flags.merging_v2();

        let mut decoder_params = SubmissionDecoderParams {
            compression: header.compression,
            encoding: header.encoding,
            is_dehydrated,
            dehydrated_v2,
            merging_v2,
            merge_type: header.merge_type,
            with_mergeable_data,
            with_adjustments,
            mark_all_txs_mergeable: config.block_merging_config.mark_all_txs_mergeable,
            fork_name: chain_info.current_fork_name(),
        };

        let sequence_number = header.has_sequence_number.then_some(header.sequence_number);
        let version = SubmissionVersion::new(trace.receive_ns.0, sequence_number);
        let mut decoder = SubmissionDecoder::new(&decoder_params);
        if let Some((slot, builder)) = decoder.peek_slot_and_builder(payload) {
            if slot < bid_slot {
                return Err(BlockValidationError::SubmissionForWrongSlot {
                    expected: Slot::new(bid_slot),
                    got: Slot::new(slot),
                }
                .into());
            }
            if expected_pubkey.is_none() && !is_dehydrated {
                cache.check_submission_version(&builder, slot, version)?;
            }
        }
        if let Some(builder) = expected_pubkey &&
            !is_dehydrated
        {
            cache.check_submission_version(builder, bid_slot, version)?;
        }

        let decoded = decoder.decode_at(payload, buffer, chain_info);
        cost.decompressed_bytes = decoder.bytes_after_decompress() as u32;
        cost.decompress_ns = Nanos(decoder.decompress_latency().as_nanos() as u64);
        cost.size_hint_bytes = decoder.estimated_decompress() as u32;
        let (submission, merging_data, bid_adjustment_data) = decoded?;
        decoder_params.fork_name = decoder.fork_name();

        trace.decoded_ns = Nanos::now();
        record_submission_step_ns(&SUB_STEP_RECV_DECODED, trace.receive_ns.0, trace.decoded_ns.0);

        let builder_pubkey = *submission.builder_pubkey();
        let skip_sigverify = if let Some(expected_pubkey) = expected_pubkey {
            if builder_pubkey != *expected_pubkey {
                return Err(BuilderApiError::InvalidBuilderPubkey(*expected_pubkey, builder_pubkey));
            }

            true
        } else {
            !header.api_key.is_empty() && cache.can_skip_sigverify(&header.api_key, &builder_pubkey)
        };

        match submission {
            Submission::Full(ref signed_bid_submission) => {
                cost.sigverify_ns =
                    verify_and_validate(signed_bid_submission, skip_sigverify, chain_info)?;
            }
            Submission::Dehydrated { .. } => {
                if !skip_sigverify {
                    return Err(BuilderApiError::UntrustedBuilderOnDehydratedPayload);
                }
            }
        }

        let withdrawals_root = submission.withdrawal_root();

        Ok((
            submission,
            withdrawals_root,
            version,
            merging_data,
            bid_adjustment_data,
            decoder_params,
        ))
    }

    fn handle_result(
        decoded: &SharedVector<SubmissionData>,
        future_results: &Arc<SharedVector<FutureBidSubmissionResult>>,
        result: Result<SubmissionData, BuilderApiError>,
        cost: DecodeCost,
        submission_id: Uuid,
        submission_ref: SubmissionRef,
        producers: &mut HelixSpineProducers,
    ) {
        match result {
            Ok(submission) => {
                let decoded_msg = DecodedSubmission {
                    decoded_submission_id: 0,
                    submission_id: submission.submission_id,
                    block_hash: *submission.block_hash(),
                    builder_pubkey: *submission.builder_pubkey(),
                    slot: submission.bid_slot(),
                    is_dehydrated: submission.decoder_params.is_dehydrated,
                    receive_ns: submission.trace.receive_ns,
                    read_body_ns: submission.trace.read_body_ns,
                    decode_start_ns: Nanos(cost.start_ns),
                    payload_bytes: cost.payload_bytes,
                    client_send_ns: submission.trace.client_send_ns,
                    decompressed_bytes: cost.decompressed_bytes,
                    decompress_ns: cost.decompress_ns,
                    size_hint_bytes: cost.size_hint_bytes,
                    sigverify_ns: cost.sigverify_ns,
                    compression: match submission.decoder_params.compression {
                        Compression::None => PayloadCompression::None,
                        Compression::Gzip => PayloadCompression::Gzip,
                        Compression::Zstd => PayloadCompression::Zstd,
                    },
                    encoding: match submission.decoder_params.encoding {
                        Encoding::Json => PayloadEncoding::Json,
                        Encoding::Ssz => PayloadEncoding::Ssz,
                    },
                    ..Default::default()
                };
                let decoded_submission_id = decoded.push(submission);
                let decode_ns = utcnow_ns().saturating_sub(cost.start_ns) as u32;
                producers.produce(DecodedSubmission {
                    decoded_submission_id,
                    decode_ns,
                    ..decoded_msg
                });
            }
            Err(e) => {
                send_submission_result(
                    producers,
                    future_results,
                    submission_id,
                    submission_ref,
                    Err(e),
                );
            }
        }
    }
}

#[timed]
/// Returns how long the signature took to verify, zero when skipped.
fn verify_and_validate(
    submission: &SignedBidSubmission,
    skip_sigverify: bool,
    chain_info: &ChainInfo,
) -> Result<Nanos, BuilderApiError> {
    let mut sigverify_ns = Nanos(0);
    if !skip_sigverify {
        let start_sig = Nanos::now();
        submission.verify_signature(chain_info.builder_domain)?;
        let elapsed = start_sig.elapsed();
        record_submission_step(&SUB_STEP_SIGNATURE, elapsed);
        sigverify_ns = elapsed;
    }
    submission.validate_lengths(chain_info.max_blobs_per_block())?;
    Ok(sigverify_ns)
}
