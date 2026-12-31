use std::{ops::Deref, sync::Arc, time::Instant};

use alloy_primitives::{Address, B256, U256};
use flux::type_hash_derive::type_hash_lock;
use flux_utils::ArrayStr;
use flux_versioned_types::{versioned_enum, versioned_struct};
use helix_common::{
    ForkKey, GetPayloadTrace, PayloadAttributesUpdate, SubmissionTrace,
    api::{
        builder_api::{BuilderGetValidatorsResponseEntry, InclusionListWithMetadata},
        proposer_api::{GetExecutionPayloadBidParams, GetHeaderParams},
    },
    decoder::{Encoding, SubmissionDecoderParams, SubmissionType},
    metrics::BID_CREATION_LATENCY,
};
use helix_tcp_types::{BidSubmissionFlags, BidSubmissionHeader};
use helix_types::{
    BidAdjustmentData, BidTrace, BidTypeError, BlockMergingDataV2, BlockValidationError,
    BlsPublicKeyBytes, BuilderBid, Compression, ExecutionPayload, ForkName, GetPayloadResponse,
    GloasBidSubmission, GloasBidType, MergeType, PayloadAndBlobs, PayloadBidData,
    PayloadBidDataRef, SignedBidSubmissionFulu, SignedBlindedBeaconBlock, Slot, Submission,
    SubmissionVersion, VersionedSignedProposal, gloas::GloasBlock, mock_public_key_bytes,
};
use http::{
    HeaderMap, HeaderValue,
    header::{CONTENT_ENCODING, CONTENT_TYPE},
};
use rustc_hash::FxHashMap;
use tokio::sync::oneshot;
use tracing::debug;
use uuid::Uuid;

use crate::{
    SubmissionDataWithSpan,
    api::{
        HEADER_API_KEY, HEADER_API_TOKEN, HEADER_BID_TYPE, HEADER_HYDRATE, HEADER_IS_MERGEABLE,
        HEADER_MERGE_TYPE, HEADER_PESSIMISTIC, HEADER_SEQUENCE, HEADER_WITH_ADJUSTMENTS,
        proposer::ProposerApiError,
    },
    auctioneer::MergeResult,
    gossip::BroadcastPayloadParams,
    simulator::ValidationResult,
};

versioned_enum!(SubmissionRefKind =>
    #[derive(Default, Eq)]
    #[type_hash_lock(hash = 1422469567283149399)]
    SubmissionRefKindV1 {
        Http,
        Tcp,
        #[default]
        Internal,
    }
);

versioned_struct!(SubmissionRef =>
    #[derive(Default, Eq)]
    #[type_hash_lock(hash = 8988068418347201577)]
    SubmissionRefV1 {
        pub kind: SubmissionRefKind,
        pub _pad: [u8; 3],
        pub seq_num: u32,
        /// `future_result_id` for `Http`, connection token for `Tcp`.
        pub id: usize,
    }
);

impl SubmissionRef {
    pub fn http(future_result_id: usize) -> Self {
        Self { kind: SubmissionRefKind::Http, id: future_result_id, ..Default::default() }
    }

    pub fn tcp(token: usize, seq_num: u32) -> Self {
        Self { kind: SubmissionRefKind::Tcp, id: token, seq_num, ..Default::default() }
    }
}

/// Where the auctioneer sends its answer to a proposer request.
#[repr(u8)]
pub enum Reply<T> {
    /// A handler waiting on the async runtime.
    Task(oneshot::Sender<T>),
    /// A tile, which matches the answer to its request by `request`.
    Tile { request: u64, tx: crossbeam_channel::Sender<(u64, T)> },
}

impl<T> Reply<T> {
    /// A caller that has gone away is not an error: it stopped waiting.
    pub fn send(self, answer: T) {
        match self {
            Self::Task(tx) => {
                let _ = tx.send(answer);
            }
            Self::Tile { request, tx } => {
                let _ = tx.send((request, answer));
            }
        }
    }
}

pub type GetHeaderResult = Result<PayloadEntry, ProposerApiError>;
pub type GetPayloadResult = Result<GetPayloadResultData, ProposerApiError>;
pub type GetExecutionPayloadBidResult = Result<ServedGloasBid, ProposerApiError>;

pub struct ServedGloasBid {
    pub signed_bid: Vec<u8>,
    pub trace: BidTrace,
    pub block_number: u64,
    pub extra_data: Vec<u8>,
}
pub type SubmitBuilderPreferencesResult = Result<(), ProposerApiError>;

versioned_struct!(InternalBidSubmissionHeader =>
    #[derive(Default)]
    #[type_hash_lock(hash = 15636987773094025926)]
    InternalBidSubmissionHeaderV1 {
        pub submission_id: Uuid,
        pub sequence_number: u32,
        pub has_sequence_number: bool,
        pub merge_type: MergeType,
        pub flags: BidSubmissionFlags,
        pub encoding: Encoding,
        pub compression: Compression,
        _pad: [u8; 7],
        /// Empty when no API key was provided.
        pub api_key: ArrayStr<128>,
    }
);

impl InternalBidSubmissionHeader {
    pub fn from_http_headers(
        submission_id: Uuid,
        headers: http::header::HeaderMap,
    ) -> Result<Self, BidTypeError> {
        let bid_type = match headers.get(HEADER_BID_TYPE) {
            None => GloasBidType::Trusted,
            Some(val) => {
                GloasBidType::from_header_value(val.to_str().map_err(|_| BidTypeError::Invalid)?)?
            }
        };
        let mut flags = BidSubmissionFlags::default().with_bid_type(bid_type);
        if matches!(headers.get(HEADER_WITH_ADJUSTMENTS), Some(header) if header == HeaderValue::from_static("true"))
        {
            flags.set(BidSubmissionFlags::WITH_ADJUSTMENTS, true);
        }
        if headers.get(HEADER_HYDRATE).is_some() {
            flags.set(BidSubmissionFlags::IS_DEHYDRATED, true);
        }
        if matches!(headers.get(HEADER_PESSIMISTIC), Some(header) if header == HeaderValue::from_static("true"))
        {
            flags.set(BidSubmissionFlags::PESSIMISTIC, true);
        }

        let submission_type = SubmissionType::from_headers(&headers);
        if submission_type.is_some_and(|sub_type| sub_type == SubmissionType::Dehydrated) {
            flags.set(BidSubmissionFlags::IS_DEHYDRATED, true);
        }

        let sequence_number = headers
            .get(HEADER_SEQUENCE)
            .and_then(|seq| seq.to_str().ok())
            .and_then(|seq| seq.parse::<u32>().ok());
        let has_sequence_number = sequence_number.is_some();
        let sequence_number = sequence_number.unwrap_or(0);

        const GZIP_HEADER: HeaderValue = HeaderValue::from_static("gzip");
        const ZSTD_HEADER: HeaderValue = HeaderValue::from_static("zstd");

        let compression = match headers.get(CONTENT_ENCODING) {
            Some(header) if header == GZIP_HEADER => Compression::Gzip,
            Some(header) if header == ZSTD_HEADER => Compression::Zstd,
            _ => Compression::None,
        };

        const SSZ_HEADER: HeaderValue = HeaderValue::from_static("application/octet-stream");

        let encoding = match headers.get(CONTENT_TYPE) {
            Some(header) if header == SSZ_HEADER => Encoding::Ssz,
            _ => Encoding::Json,
        };

        let merge_type = Self::merge_type_from_headers(&headers, submission_type);

        let api_key = headers
            .get(HEADER_API_KEY)
            .or(headers.get(HEADER_API_TOKEN))
            .and_then(|key| key.to_str().map(ArrayStr::from_str_truncate).ok())
            .unwrap_or_default();

        Ok(Self {
            submission_id,
            sequence_number,
            has_sequence_number,
            merge_type,
            flags,
            encoding,
            compression,
            api_key,
            ..Default::default()
        })
    }

    fn merge_type_from_headers(
        header_map: &HeaderMap,
        sub_type: Option<SubmissionType>,
    ) -> MergeType {
        match header_map.get(HEADER_MERGE_TYPE) {
            None => {
                if sub_type.is_some_and(|sub_type| sub_type == SubmissionType::Merge) ||
                    matches!(header_map.get(HEADER_IS_MERGEABLE), Some(header) if header == HeaderValue::from_static("true"))
                {
                    MergeType::Mergeable
                } else {
                    MergeType::None
                }
            }
            Some(merge_type) => {
                merge_type.to_str().ok().and_then(|t| t.parse().ok()).unwrap_or_default()
            }
        }
    }

    pub fn from_tcp_header(submission_id: Uuid, header: BidSubmissionHeader) -> Self {
        Self {
            submission_id,
            sequence_number: header.sequence_number,
            has_sequence_number: true,
            merge_type: header.merge_type,
            flags: header.flags,
            encoding: Encoding::Ssz,
            compression: header.compression(),
            api_key: ArrayStr::default(),
            ..Default::default()
        }
    }

    pub fn to_bytes(self) -> SerialisedHeader {
        let mut buf = [0u8; Self::MAX_SERIALISED_LEN];
        buf[0..16].copy_from_slice(self.submission_id.as_bytes());
        buf[16] = self.has_sequence_number as u8;
        buf[17..21].copy_from_slice(&self.sequence_number.to_le_bytes());
        buf[21] = self.merge_type as u8;
        buf[22] = self.flags.bits();
        buf[23] = self.encoding as u8;
        buf[24] = self.compression as u8;
        let len = if !self.api_key.is_empty() {
            let b = self.api_key.as_str().as_bytes();
            buf[25] = b.len() as u8;
            buf[26..26 + b.len()].copy_from_slice(b);
            26 + b.len()
        } else {
            buf[25] = 0;
            26
        };
        SerialisedHeader { buf, len }
    }

    // 16 (submission_id) + 1 (seq flag) + 4 (seq value) + 1 (merge_type) + 1 (flags) + 1 (encoding)
    // + 1 (compression) + 1 (key len) + 128 (api_key bytes)
    pub const MAX_SERIALISED_LEN: usize = 154;
}

pub struct SerialisedHeader {
    buf: [u8; InternalBidSubmissionHeader::MAX_SERIALISED_LEN],
    len: usize,
}

impl SerialisedHeader {
    pub fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

pub struct GetPayloadResultData {
    pub to_proposer: GetPayloadResponse,
    pub to_publish: VersionedSignedProposal,
    pub trace: GetPayloadTrace,
    pub fork: ForkName,
    pub bid: PayloadBidData,
}

#[derive(Clone, Debug)]
pub struct SubmissionData {
    /// Ingress id from `InternalBidSubmissionHeader`. Joins sim telemetry to
    /// the stored submission.
    pub submission_id: Uuid,
    pub submission_ref: SubmissionRef,
    pub submission: Submission,
    pub merging_data: Option<BlockMergingDataV2>,
    pub bid_adjustment_data: Option<BidAdjustmentData>,
    pub version: SubmissionVersion,
    /// `None` for keyed withdrawals; validation takes the cached root.
    pub withdrawals_root: Option<B256>,
    pub trace: SubmissionTrace,
    pub decoder_params: SubmissionDecoderParams,
    pub is_pessimistic: bool,
    pub bid_type: GloasBidType,
}

impl Deref for SubmissionData {
    type Target = Submission;

    fn deref(&self) -> &Self::Target {
        &self.submission
    }
}

#[derive(Clone)]
pub struct GossipPayload {
    pub payload_and_blobs: PayloadAndBlobs,
    pub bid_data: PayloadBidData,
}

#[derive(Clone)]
pub struct SubmissionPayload {
    pub signed_bid_submission: SignedBidSubmissionFulu,
    pub withdrawals_root: B256,
    pub tx_root: Option<B256>,
    pub bid_adjustment_data: Option<BidAdjustmentData>,
    pub is_adjusted: bool,
    pub submission_version: SubmissionVersion,
    pub submission_trace: SubmissionTrace,
    pub parent_beacon_block_root: Option<B256>,
}

pub(crate) const WEI_PER_GWEI: u64 = 1_000_000_000;

pub fn execution_payment_gwei(value: U256) -> u64 {
    (value / U256::from(WEI_PER_GWEI)).saturating_to::<u64>()
}

/// Converts a wei bid value to gwei, requiring an exact whole-gwei amount fitting in `u64`.
pub fn exact_gwei(value: U256) -> Result<u64, BlockValidationError> {
    let (quotient, remainder) = value.div_rem(U256::from(WEI_PER_GWEI));
    if !remainder.is_zero() {
        return Err(BlockValidationError::BidValueNotWholeGwei { value });
    }
    u64::try_from(quotient).map_err(|_| BlockValidationError::BidValueNotWholeGwei { value })
}

/// The fields of a Gloas block the reveal decision and envelope need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeenBlock {
    pub block_root: B256,
    pub parent_root: B256,
    pub bid_builder_index: u64,
    pub bid_block_hash: B256,
    pub bid_root: B256,
}

impl SeenBlock {
    pub fn new(block: &GloasBlock<'_>, block_root: B256) -> Self {
        Self {
            block_root,
            parent_root: block.parent_root(),
            bid_builder_index: block.bid_builder_index(),
            bid_block_hash: block.bid_block_hash(),
            bid_root: block.bid_root(),
        }
    }
}

/// Winning bid metadata recorded when signing a Gloas bid, keyed by its `bid_root` so payload
/// reveal telemetry attributes rebids to the served builder key and value.
#[derive(Clone, Copy)]
pub struct ServedBidMeta {
    pub builder_pubkey: BlsPublicKeyBytes,
    pub value: U256,
}

#[derive(Clone)]
pub struct GloasPayload {
    pub submission: GloasBidSubmission,
    pub bid: Vec<u8>,
    pub bid_type: GloasBidType,
    /// Relay receive time of the submission, or of a merge's base.
    pub receive_ns: u64,
    pub fee_recipient: Address,
    /// True once simulation (or merging) has confirmed the payload bytes match `block_hash`.
    pub verified: bool,
}

impl GloasPayload {
    pub fn new(
        submission: GloasBidSubmission,
        fee_recipient: Address,
        receive_ns: u64,
        bid_type: GloasBidType,
    ) -> Self {
        // The proposer's, not the payload's: consensus pays any enshrined `value` to
        // `fee_recipient`, and for trusted bids the builder keeps coinbase and pays in-block.
        // `builder_index`, `value`, and `execution_payment` are stamped when signing.
        let bid = submission.unsigned_bid(fee_recipient, 0, 0);
        Self { submission, bid, bid_type, receive_ns, fee_recipient, verified: false }
    }

    /// See [`PayloadEntry::matches_bid_trace`]. Partial trustless rebids keep the same execution
    /// payload while changing the CL bid value (or funding submission key); beacon parent root
    /// must always match.
    pub fn matches_bid_trace(
        &self,
        bid_trace: &BidTrace,
        parent_block_root: B256,
        bid_type: GloasBidType,
    ) -> bool {
        if self.bid_type != bid_type ||
            self.submission.message.parent_block_root != parent_block_root
        {
            return false;
        }
        match bid_type {
            GloasBidType::TrustlessPartial => {
                self.submission.bid_trace().eq_except_builder_and_value(bid_trace)
            }
            GloasBidType::Trusted | GloasBidType::TrustlessFull => {
                self.submission.bid_trace().eq_except_builder(bid_trace)
            }
        }
    }
}

/// Payload whose block hash is unverified, stored only once it passes simulation.
#[allow(clippy::large_enum_variant)]
pub enum QuarantinedPayload {
    Fulu(PayloadEntry),
    Gloas(GloasPayload),
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
pub enum PayloadEntry {
    Submission(SubmissionPayload),
    Gossip(GossipPayload),
}

impl PayloadEntry {
    #[allow(clippy::too_many_arguments)]
    pub fn new_submission(
        signed_bid_submission: SignedBidSubmissionFulu,
        withdrawals_root: B256,
        tx_root: Option<B256>,
        bid_adjustment_data: Option<BidAdjustmentData>,
        submission_version: SubmissionVersion,
        submission_trace: SubmissionTrace,
        parent_beacon_block_root: Option<B256>,
    ) -> Self {
        Self::Submission(SubmissionPayload {
            signed_bid_submission,
            withdrawals_root,
            tx_root,
            bid_adjustment_data,
            is_adjusted: false,
            submission_version,
            submission_trace,
            parent_beacon_block_root,
        })
    }

    pub fn new_gossip(payload_and_blobs: PayloadAndBlobs, bid_data: PayloadBidData) -> Self {
        Self::Gossip(GossipPayload { payload_and_blobs, bid_data })
    }

    pub fn is_adjusted(&self) -> bool {
        matches!(self, Self::Submission(s) if s.is_adjusted)
    }

    pub fn is_adjustable(&self) -> bool {
        matches!(self, Self::Submission(s) if s.bid_adjustment_data.is_some())
    }

    /// Whether `bid_trace` may share this entry's block hash: only the builder key may differ.
    /// Gossiped and merged entries keep only the value.
    pub fn matches_bid_trace(&self, bid_trace: &BidTrace) -> bool {
        match self {
            Self::Submission(s) => s.signed_bid_submission.bid_trace().eq_except_builder(bid_trace),
            Self::Gossip(s) => s.bid_data.value == bid_trace.value,
        }
    }

    /// Relay receive time for a locally submitted payload. Gossiped payloads are retained for
    /// unblinding and do not carry submission timing information.
    pub fn receive_ns(&self) -> Option<u64> {
        match self {
            Self::Submission(s) => Some(s.submission_trace.receive_ns.0),
            Self::Gossip(_) => None,
        }
    }

    pub fn value(&self) -> &U256 {
        match &self {
            Self::Submission(s) => s.signed_bid_submission.value(),
            Self::Gossip(s) => &s.bid_data.value,
        }
    }

    pub fn payload_and_blobs(&self) -> PayloadAndBlobs {
        match &self {
            Self::Submission(s) => s.signed_bid_submission.payload_and_blobs(),
            Self::Gossip(s) => s.payload_and_blobs.clone(),
        }
    }

    pub fn parent_hash(&self) -> &B256 {
        match &self {
            Self::Submission(s) => &s.signed_bid_submission.execution_payload_ref().parent_hash,
            Self::Gossip(s) => &s.payload_and_blobs.execution_payload.parent_hash,
        }
    }

    pub fn bid_data_ref(&self) -> PayloadBidDataRef<'_> {
        match &self {
            Self::Submission(s) => PayloadBidDataRef {
                withdrawals_root: &s.withdrawals_root,
                tx_root: &s.tx_root,
                execution_requests: s.signed_bid_submission.execution_requests_ref(),
                value: s.signed_bid_submission.value(),
                builder_pubkey: s.signed_bid_submission.builder_public_key(),
            },
            Self::Gossip(s) => PayloadBidDataRef::from(&s.bid_data),
        }
    }

    pub fn execution_payload(&self) -> &ExecutionPayload {
        match self {
            Self::Submission(bid) => bid.signed_bid_submission.execution_payload_ref(),
            Self::Gossip(bid) => &bid.payload_and_blobs.execution_payload,
        }
    }

    pub fn execution_payload_make_mut(&mut self) -> &mut ExecutionPayload {
        match self {
            Self::Submission(bid) => bid.signed_bid_submission.execution_payload_make_mut(),
            Self::Gossip(bid) => Arc::make_mut(&mut bid.payload_and_blobs.execution_payload),
        }
    }

    pub fn block_hash(&self) -> &B256 {
        &self.execution_payload().block_hash
    }

    /// This may be slow because of the tx root
    pub fn into_builder_bid_slow(self) -> BuilderBid {
        let start = Instant::now();

        let (withdrawals_root, tx_root, execution_requests, commitments) = match &self {
            Self::Submission(s) => (
                Some(s.withdrawals_root),
                s.tx_root,
                s.signed_bid_submission.execution_requests_ref().clone(),
                s.signed_bid_submission.blobs_bundle().commitments.to_owned(),
            ),
            Self::Gossip(s) => (
                None,
                None,
                s.bid_data.execution_requests.clone(),
                s.payload_and_blobs.blobs_bundle.commitments.to_owned(),
            ),
        };

        let header = self.execution_payload().to_header(withdrawals_root, tx_root);

        let bid = BuilderBid {
            header,
            blob_kzg_commitments: commitments,
            value: *self.value(),
            execution_requests,
            pubkey: mock_public_key_bytes(),
        };

        BID_CREATION_LATENCY.observe(start.elapsed().as_micros() as f64);
        debug!("creating builder bid took {:?}", start.elapsed());

        bid
    }
}

#[derive(Clone)]
pub struct SlotData {
    /// Head slot + 1, builders are bidding to build this slot
    pub bid_slot: Slot,
    /// Data about the validator registration
    pub registration_data: BuilderGetValidatorsResponseEntry,
    /// Fork -> payload attributes for the incoming blocks
    pub payload_attributes_map: FxHashMap<ForkKey, PayloadAttributesUpdate>,
    /// Current fork
    pub current_fork: ForkName,
    /// Inclusion list
    pub il: Option<InclusionListWithMetadata>,
}

// cpu "intensive" stuff is:
// parsing headers, decode, hydration, sig verify, withdrawals and tx root, mergeable orders,
// get payload stuff, re-signing get header, encoding requests to JSON

pub struct PendingPayload {
    pub block_hash: B256,
    pub blinded: SignedBlindedBeaconBlock,
    pub trace: GetPayloadTrace,
    pub res_tx: oneshot::Sender<GetPayloadResult>,
}

impl SlotData {
    pub fn proposer_pubkey(&self) -> &BlsPublicKeyBytes {
        &self.registration_data.entry.registration.message.pubkey
    }

    pub fn fork_for_parent_hash(&self, parent_hash: &B256) -> Option<ForkKey> {
        self.payload_attributes_map.keys().find(|k| k.parent_hash == *parent_hash).copied()
    }

    pub fn attrs_for_submission(
        &self,
        parent_hash: &B256,
        prev_randao: &B256,
    ) -> Option<&PayloadAttributesUpdate> {
        let mut candidates =
            self.payload_attributes_map.values().filter(|a| a.parent_hash == *parent_hash);
        let first = candidates.next()?;
        if first.prev_randao == *prev_randao {
            return Some(first);
        }
        candidates.find(|a| a.prev_randao == *prev_randao).or(Some(first))
    }
}

#[allow(clippy::large_enum_variant)]
pub enum Event {
    // Assume this data is already validate, ie valid this bid_slot
    SlotData {
        /// Head slot + 1, builders are bidding to build this slot
        bid_slot: Slot,
        /// Data about the validator registration
        registration_data: Option<BuilderGetValidatorsResponseEntry>,
        /// Payload attributes for the incoming blocks (one per fork parent hash)
        payload_attributes: Vec<PayloadAttributesUpdate>,
        /// Inclusion list
        il: Option<InclusionListWithMetadata>,
    },
    Submission {
        submission_data: Arc<SubmissionDataWithSpan>,
    },
    /// Assume already some validation (so we don't have to wait here)
    /// timing games already done
    GetHeader {
        params: GetHeaderParams,
        res_tx: Reply<GetHeaderResult>,
        span: tracing::Span,
        is_mev_boost: bool,
    },
    /// Gloas (ePBS) analogue of `GetHeader`.
    GetExecutionPayloadBid {
        params: GetExecutionPayloadBidParams,
        /// The block hash, value, and builder pubkey of the bid a stream last sent. A top bid
        /// that still matches it is `BidUnchanged`, answered without signing a bid.
        last_sent: Option<(B256, U256, BlsPublicKeyBytes)>,
        res_tx: oneshot::Sender<GetExecutionPayloadBidResult>,
        span: tracing::Span,
    },
    /// Gloas (ePBS) `submitBuilderPreferences`: a proposer's per-builder `max_execution_payment`
    /// for a future slot, valid regardless of the current auctioneer state.
    SubmitBuilderPreferences {
        proposer_pubkey: BlsPublicKeyBytes,
        slot: u64,
        max_execution_payment: u64,
        res_tx: oneshot::Sender<SubmitBuilderPreferencesResult>,
    },
    /// A Gloas block signed by its slot's proposer, from the proposer API or our beacon
    /// node's head. Sent whichever builder it names, so equivocation is visible.
    GloasBlock {
        slot: Slot,
        seen: SeenBlock,
    },
    /// A Gloas slot's attestation deadline has passed; `head_root` is our beacon node's
    /// head at that point. Decides the slot's reveal.
    AttestationDeadline {
        slot: Slot,
        head_root: B256,
    },
    // Receive multiple of these potentially, assume some light validation
    GetPayload {
        block_hash: B256,
        blinded: Box<SignedBlindedBeaconBlock>,
        trace: GetPayloadTrace,
        res_tx: oneshot::Sender<GetPayloadResult>,
        span: tracing::Span,
    },
    GossipPayload(BroadcastPayloadParams),
    SimResult(ValidationResult),
    MergeResult(MergeResult),
    BuilderDemotion {
        slot: Slot,
        builder_pubkey: BlsPublicKeyBytes,
        block_hash: B256,
        /// Full offending bid value. Reserves against the builder's pool.
        bid_value_wei: U256,
        reason: String,
    },
}

impl Event {
    pub fn as_str(&self) -> &'static str {
        match &self {
            Event::SlotData { .. } => "SlotData",
            Event::Submission { .. } => "Submission",
            Event::GetHeader { .. } => "GetHeader",
            Event::GetExecutionPayloadBid { .. } => "GetExecutionPayloadBid",
            Event::SubmitBuilderPreferences { .. } => "SubmitBuilderPreferences",
            Event::GloasBlock { .. } => "GloasBlock",
            Event::AttestationDeadline { .. } => "AttestationDeadline",
            Event::GetPayload { .. } => "GetPayload",
            Event::GossipPayload(_) => "GossipPayload",
            Event::SimResult(_) => "SimResult",
            Event::MergeResult(_) => "MergeResult",
            Event::BuilderDemotion { .. } => "BuilderDemotion",
        }
    }
}

#[cfg(test)]
mod tests {
    use helix_types::TestRandomSeed;

    use super::*;

    fn attrs(parent_hash: B256, parent_root: B256, prev_randao: B256) -> PayloadAttributesUpdate {
        let mut update = PayloadAttributesUpdate { parent_hash, ..Default::default() };
        update.payload_attributes.parent_beacon_block_root = Some(parent_root);
        update.payload_attributes.prev_randao = prev_randao;
        update
    }

    #[test]
    fn a_submission_gets_the_fork_whose_prev_randao_it_matches() {
        let parent_hash = B256::repeat_byte(1);
        let forks = [
            attrs(parent_hash, B256::repeat_byte(2), B256::repeat_byte(3)),
            attrs(parent_hash, B256::repeat_byte(4), B256::repeat_byte(5)),
        ];
        let slot_data = SlotData {
            bid_slot: Default::default(),
            registration_data: Default::default(),
            payload_attributes_map: forks.iter().map(|a| (a.fork(), a.clone())).collect(),
            current_fork: ForkName::Gloas,
            il: None,
        };

        for fork in &forks {
            let got = slot_data.attrs_for_submission(&parent_hash, &fork.prev_randao).unwrap();
            assert_eq!(got.parent_root(), fork.parent_root());
        }
    }

    #[test]
    fn a_stored_payload_answers_only_to_its_own_bid_trace() {
        let submission = SignedBidSubmissionFulu::test_random();
        let stored = submission.message.clone();
        let entry = PayloadEntry::new_submission(
            submission,
            B256::ZERO,
            None,
            None,
            SubmissionVersion::new(0, None),
            SubmissionTrace::default(),
            None,
        );

        assert!(entry.matches_bid_trace(&stored), "a resubmission of the same block");
        let raised = BidTrace { value: stored.value ^ U256::from(1), ..stored.clone() };
        assert!(!entry.matches_bid_trace(&raised));
        let mut other_key = stored;
        other_key.builder_pubkey.0[0] ^= 1;
        assert!(entry.matches_bid_trace(&other_key), "the same block under another builder key");
    }
}
