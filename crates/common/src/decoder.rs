use std::{
    fmt,
    io::Read,
    sync::LazyLock,
    time::{Duration, Instant},
};

use axum::response::{IntoResponse, Response};
use flate2::read::GzDecoder;
use flux_profiler::timed;
use flux_versioned_types::ByteStable;
use helix_telemetry::{PayloadCompression, PayloadEncoding};
use helix_types::{
    BidAdjustmentData, BlockMergingData, BlockMergingDataV2, BlsPublicKeyBytes, Compression,
    DehydratedBidSubmission, DehydratedBidSubmissionFulu, DehydratedBidSubmissionFuluV1,
    DehydratedBidSubmissionFuluWithAdjustments,
    DehydratedBidSubmissionFuluWithAdjustmentsAndMergingData,
    DehydratedBidSubmissionFuluWithMergingData, ForkName, ForkVersionDecode, GloasBidSubmission,
    MergeType, SignedBidSubmission, SignedBidSubmissionFulu, SignedBidSubmissionGloas,
    SignedBidSubmissionWithAdjustments, SignedBidSubmissionWithAdjustmentsAndMergingData,
    SignedBidSubmissionWithMergingData, Submission, WithAdjustments, WithAdjustmentsAndMergingData,
    WithMergingData,
};
use http::{
    HeaderMap, HeaderValue, StatusCode,
    header::{ACCEPT, CONTENT_TYPE},
};
use prometheus::{Histogram, IntCounter};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, DeserializeOwned, DeserializeSeed, IgnoredAny, MapAccess, Visitor},
};
use ssz::Decode;
use ssz_derive::{Decode, Encode};
use strum::{AsRefStr, EnumString};
use tracing::error;
use type_hash_derive::TypeHash;
use zstd::{
    bulk::Decompressor as BulkZstdDecompressor,
    zstd_safe::{CONTENTSIZE_ERROR, CONTENTSIZE_UNKNOWN, get_frame_content_size},
};

use crate::{
    api::builder_api::MAX_PAYLOAD_LENGTH,
    chain_info::ChainInfo,
    metrics::{
        BID_DECODING_LATENCY, BID_DECOMPRESS_SIZEHINT_REL_ERROR, DECOMPRESSION_LATENCY,
        SUBMISSION_BY_COMPRESSION, SUBMISSION_BY_ENCODING, SUBMISSION_COMPRESSED_BYTES,
        SUBMISSION_DECOMPRESSED_BYTES,
    },
};

/// What one submission decodes into: the submission itself plus the sidecars
/// only some forks and headers carry.
pub type DecodedParts = (Submission, Option<BlockMergingDataV2>, Option<BidAdjustmentData>);

#[derive(Debug, thiserror::Error)]
pub enum DecoderError {
    #[error("json decode error: {0}")]
    JsonDecodeError(#[from] serde_json::Error),

    #[error("ssz decode error: {0:?}")]
    SszDecode(ssz::DecodeError),

    #[error("IO error: {0}")]
    IOError(#[from] std::io::Error),

    #[error("failed to decode payload")]
    PayloadDecode,

    #[error("v2 shapes are SSZ over TCP; merging v2 requires Mergeable")]
    V2Unsupported,

    #[error("unsupported combination: {0}")]
    UnsupportedCombination(&'static str),
}

impl IntoResponse for DecoderError {
    fn into_response(self) -> Response {
        (&self).into_response()
    }
}

impl IntoResponse for &DecoderError {
    fn into_response(self) -> Response {
        (self.http_status(), self.to_string()).into_response()
    }
}

impl From<ssz::DecodeError> for DecoderError {
    fn from(e: ssz::DecodeError) -> Self {
        DecoderError::SszDecode(e)
    }
}

impl DecoderError {
    pub fn http_status(&self) -> StatusCode {
        match self {
            DecoderError::JsonDecodeError(_) |
            DecoderError::SszDecode(_) |
            DecoderError::IOError(_) |
            DecoderError::PayloadDecode |
            DecoderError::V2Unsupported |
            DecoderError::UnsupportedCombination(_) => StatusCode::BAD_REQUEST,
        }
    }
}

pub const HEADER_SUBMISSION_TYPE: &str = "x-submission-type";

#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumString, AsRefStr)]
#[strum(serialize_all = "snake_case", ascii_case_insensitive)]
pub enum SubmissionType {
    Default,
    Merge,
    Dehydrated,
}

impl SubmissionType {
    pub fn from_headers(header_map: &HeaderMap) -> Option<Self> {
        let submission_type = header_map.get(HEADER_SUBMISSION_TYPE)?.to_str().ok()?;
        submission_type.parse().ok()
    }
}

#[repr(u8)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TypeHash, ByteStable,
)]
pub enum Encoding {
    #[default]
    Json = 0,
    Ssz = 1,
}

pub const HEADER_SSZ: &str = "application/octet-stream";
const HEADER_ACCEPT_SSZ: &str = "application/octet-stream;q=1.0,application/json;q=0.9";

impl ssz::Encode for Encoding {
    fn is_ssz_fixed_len() -> bool {
        true
    }
    fn ssz_fixed_len() -> usize {
        1
    }
    fn ssz_bytes_len(&self) -> usize {
        1
    }
    fn ssz_append(&self, buf: &mut Vec<u8>) {
        buf.push(*self as u8);
    }
}

impl ssz::Decode for Encoding {
    fn is_ssz_fixed_len() -> bool {
        true
    }
    fn ssz_fixed_len() -> usize {
        1
    }
    fn from_ssz_bytes(bytes: &[u8]) -> Result<Self, ssz::DecodeError> {
        match bytes {
            [0] => Ok(Encoding::Json),
            [1] => Ok(Encoding::Ssz),
            _ => Err(ssz::DecodeError::BytesInvalid(format!("invalid Encoding byte: {bytes:?}"))),
        }
    }
}

impl Encoding {
    pub fn from_content_type(headers: &HeaderMap) -> Self {
        match headers.get(CONTENT_TYPE) {
            Some(header) if header == HeaderValue::from_static(HEADER_SSZ) => Encoding::Ssz,
            _ => Encoding::Json,
        }
    }

    pub fn from_accept(headers: &HeaderMap) -> Self {
        match headers.get(ACCEPT) {
            Some(header)
                if header == HeaderValue::from_static(HEADER_SSZ) ||
                    header == HeaderValue::from_static(HEADER_ACCEPT_SSZ) =>
            {
                Encoding::Ssz
            }
            _ => Encoding::Json,
        }
    }
}

#[derive(Debug, Clone, Encode, Decode)]
pub struct SubmissionDecoderParams {
    pub compression: Compression,
    pub encoding: Encoding,
    pub merge_type: MergeType,
    pub is_dehydrated: bool,
    pub dehydrated_v2: bool,
    pub merging_v2: bool,
    pub with_mergeable_data: bool,
    pub with_adjustments: bool,
    pub mark_all_txs_mergeable: bool,
    pub fork_name: ForkName,
}

impl SubmissionDecoderParams {
    pub fn payload_compression(&self) -> PayloadCompression {
        match self.compression {
            Compression::None => PayloadCompression::None,
            Compression::Gzip => PayloadCompression::Gzip,
            Compression::Zstd => PayloadCompression::Zstd,
        }
    }

    pub fn payload_encoding(&self) -> PayloadEncoding {
        match self.encoding {
            Encoding::Json => PayloadEncoding::Json,
            Encoding::Ssz => PayloadEncoding::Ssz,
        }
    }
}

impl SubmissionDecoderParams {
    /// Uncompressed SSZ bytes of the fork's plain submission shape, with no
    /// sidecars. This is what the relay re-encodes for an SSZ simulator.
    pub fn plain(fork_name: ForkName) -> Self {
        Self {
            compression: Compression::None,
            encoding: Encoding::Ssz,
            merge_type: MergeType::None,
            is_dehydrated: false,
            with_mergeable_data: false,
            with_adjustments: false,
            mark_all_txs_mergeable: false,
            dehydrated_v2: false,
            merging_v2: false,
            fork_name,
        }
    }
}

#[derive(Debug)]
pub struct SubmissionDecoder {
    compression: Compression,
    encoding: Encoding,
    merge_type: MergeType,
    is_dehydrated: bool,
    dehydrated_v2: bool,
    merging_v2: bool,
    with_mergeable_data: bool,
    with_adjustments: bool,
    mark_all_txs_mergeable: bool,
    fork_name: ForkName,

    bytes_before_decompress: usize,
    bytes_after_decompress: usize,
    estimated_decompress: usize,

    decompress_latency: Duration,
    decode_latency: Duration,
}

impl SubmissionDecoder {
    pub fn new(params: &SubmissionDecoderParams) -> Self {
        Self {
            compression: params.compression,
            encoding: params.encoding,
            merge_type: params.merge_type,
            is_dehydrated: params.is_dehydrated,
            dehydrated_v2: params.dehydrated_v2,
            merging_v2: params.merging_v2,
            with_mergeable_data: params.with_mergeable_data,
            with_adjustments: params.with_adjustments,
            mark_all_txs_mergeable: params.mark_all_txs_mergeable,
            fork_name: params.fork_name,
            bytes_before_decompress: 0,
            bytes_after_decompress: 0,
            estimated_decompress: 0,
            decompress_latency: Default::default(),
            decode_latency: Default::default(),
        }
    }

    #[timed]
    pub fn decompress(
        &mut self,
        payload: &[u8],
        buf: &mut Vec<u8>,
    ) -> Option<Result<(), DecoderError>> {
        let start = Instant::now();
        self.bytes_before_decompress = payload.len();

        match self.compression {
            Compression::None => return None,
            Compression::Gzip => {
                let cap = gzip_size_hint(payload).unwrap_or(payload.len() * 2);
                self.estimated_decompress = cap;
                buf.clear();
                buf.reserve(cap);
                let mut decoder = GzDecoder::new(payload).take(MAX_PAYLOAD_LENGTH as u64);
                if let Err(e) = decoder.read_to_end(buf) {
                    return Some(Err(e.into()));
                }
            }
            Compression::Zstd => {
                self.estimated_decompress = zstd_size_hint(payload).unwrap_or(payload.len() * 2);
                buf.clear();
                // Bulk decompression writes every frame straight into the spare capacity and
                // fails rather than grow the buffer, so the capacity bounds the output. The
                // content-size header can't size it: it is optional and covers only the first
                // frame.
                buf.reserve(MAX_PAYLOAD_LENGTH);
                let decompressed = BulkZstdDecompressor::new()
                    .and_then(|mut d| d.decompress_to_buffer(payload, buf));
                if let Err(e) = decompressed {
                    return Some(Err(e.into()));
                }
                // A caller's buffer can have more capacity than the limit.
                if buf.len() > MAX_PAYLOAD_LENGTH {
                    let e =
                        std::io::Error::other("decompressed payload exceeds MAX_PAYLOAD_LENGTH");
                    return Some(Err(e.into()));
                }
            }
        }

        self.bytes_after_decompress = buf.len();
        self.decompress_latency = start.elapsed();

        Some(Ok(()))
    }

    #[timed]
    pub fn decode(
        &mut self,
        payload: &[u8],
        buf: &mut Vec<u8>,
    ) -> Result<DecodedParts, DecoderError> {
        let body: &[u8] = match self.decompress(payload, buf) {
            None => payload,
            Some(Ok(())) => buf,
            Some(Err(e)) => return Err(e),
        };
        self.decode_body(body)
    }

    #[timed]
    pub fn decode_at(
        &mut self,
        payload: &[u8],
        buf: &mut Vec<u8>,
        chain_info: &ChainInfo,
    ) -> Result<DecodedParts, DecoderError> {
        let body: &[u8] = match self.decompress(payload, buf) {
            None => payload,
            Some(Ok(())) => buf,
            Some(Err(e)) => return Err(e),
        };
        // A body without a readable slot is malformed for every fork; it
        // keeps the configured fork and `decode_body` reports why.
        if let Some(slot) = self.submission_slot(body) {
            self.fork_name = chain_info.fork_at_slot(slot.into());
        }
        self.decode_body(body)
    }

    pub fn fork_name(&self) -> ForkName {
        self.fork_name
    }

    /// Zero when the payload was not compressed.
    pub fn bytes_after_decompress(&self) -> usize {
        self.bytes_after_decompress
    }

    pub fn decompress_latency(&self) -> Duration {
        self.decompress_latency
    }

    /// What the decoder reserved before decompressing: the payload's declared size, or a
    /// guess when it declared none.
    pub fn estimated_decompress(&self) -> usize {
        self.estimated_decompress
    }

    pub fn peek_slot_and_builder(&self, payload: &[u8]) -> Option<(u64, BlsPublicKeyBytes)> {
        if !matches!(self.encoding, Encoding::Ssz) || self.compression != Compression::None {
            return None;
        }
        let start = self.ssz_trace_offset(payload)?;
        let trace = payload.get(start..start + 120)?;
        Some((u64::from_le_bytes(trace[..8].try_into().ok()?), trace[72..].try_into().ok()?))
    }

    fn submission_slot(&self, body: &[u8]) -> Option<u64> {
        match self.encoding {
            Encoding::Ssz => {
                let start = self.ssz_trace_offset(body)?;
                Some(u64::from_le_bytes(body.get(start..start + 8)?.try_into().ok()?))
            }
            Encoding::Json => {
                let mut slot = None;
                // The scan ends in an error as soon as it has the slot, so the
                // error says nothing about the rest of the body.
                let _ = JsonSlot(&mut slot)
                    .deserialize(&mut serde_json::Deserializer::from_slice(body));
                slot
            }
        }
    }

    /// Where the bid trace starts in an uncompressed SSZ body of the shape
    /// `decode_body` picks. Flat shapes open with the trace; wrappers open
    /// with the offset of their inner submission.
    fn ssz_trace_offset(&self, body: &[u8]) -> Option<usize> {
        let offset_at =
            |at: usize| Some(u32::from_le_bytes(body.get(at..at + 4)?.try_into().ok()?) as usize);
        let wrapped = if self.dehydrated_v2 || self.merging_v2 {
            self.merge_type == MergeType::Mergeable || self.with_adjustments
        } else if self.is_dehydrated || !self.with_mergeable_data || self.with_adjustments {
            false
        } else if self.merge_type == MergeType::AppendOnly {
            // Append-only bodies may leave out the merging data. A wrapper's
            // first offset is its 8-byte fixed part and its second cannot be
            // smaller; a plain body opens with the slot, whose upper half is 0.
            offset_at(0)? == 8 && offset_at(4)? >= 8
        } else {
            true
        };
        if wrapped { offset_at(0) } else { Some(0) }
    }

    fn decode_body(&mut self, body: &[u8]) -> Result<DecodedParts, DecoderError> {
        if self.dehydrated_v2 || self.merging_v2 {
            self.decode_v2(body)
        } else if self.is_dehydrated {
            self.decode_dehydrated(body)
        } else if self.with_mergeable_data {
            self.decode_merge(body)
        } else {
            self.decode_default(body)
        }
    }

    /// TCP v2 body: `[submission][adjustments?][merging?]`, trailers per the
    /// header flags. `dehydrated_v2` selects the v2 submission shape,
    /// `merging_v2` the v2 merging shape; each pairs with the other's v1.
    #[timed]
    fn decode_v2(&mut self, body: &[u8]) -> Result<DecodedParts, DecoderError> {
        let mergeable = self.merge_type == MergeType::Mergeable;
        if !matches!(self.encoding, Encoding::Ssz) ||
            self.fork_name != ForkName::Fulu ||
            (self.merging_v2 && !mergeable)
        {
            return Err(DecoderError::V2Unsupported);
        }

        let (submission, adjustments, merging) = match (self.dehydrated_v2, self.is_dehydrated) {
            (true, _) => {
                let (s, a, m) = self.v2_parts::<DehydratedBidSubmissionFulu>(body)?;
                (Submission::Dehydrated(DehydratedBidSubmission::Fulu(s)), a, m)
            }
            (false, true) => {
                let (s, a, m) = self.v2_parts::<DehydratedBidSubmissionFuluV1>(body)?;
                (Submission::Dehydrated(DehydratedBidSubmission::Fulu(s.into())), a, m)
            }
            (false, false) => {
                let (s, a, m) = self.v2_parts::<SignedBidSubmissionFulu>(body)?;
                (Submission::Full(SignedBidSubmission::Fulu(s)), a, m)
            }
        };

        let merging_data = match self.merge_type {
            MergeType::Mergeable => merging,
            MergeType::AppendOnly => {
                Some(BlockMergingDataV2::append_only(submission.fee_recipient()))
            }
            MergeType::None if self.mark_all_txs_mergeable => {
                let num_txs = match &submission {
                    Submission::Dehydrated(d) => d.num_txs(),
                    Submission::Full(s) => s.num_txs(),
                };
                Some(BlockMergingDataV2::allow_all(submission.fee_recipient(), num_txs))
            }
            MergeType::None | MergeType::Pause => None,
        };
        Ok((submission, merging_data, adjustments))
    }

    fn v2_parts<S: Decode>(
        &self,
        body: &[u8],
    ) -> Result<(S, Option<BidAdjustmentData>, Option<BlockMergingDataV2>), DecoderError> {
        if self.merging_v2 {
            self.v2_body::<S, BlockMergingDataV2>(body)
        } else {
            let (s, a, m) = self.v2_body::<S, BlockMergingData>(body)?;
            Ok((s, a, m.map(Into::into)))
        }
    }

    fn v2_body<S: Decode, M: Decode>(
        &self,
        body: &[u8],
    ) -> Result<(S, Option<BidAdjustmentData>, Option<M>), DecoderError> {
        let mergeable = self.merge_type == MergeType::Mergeable;
        Ok(match (self.with_adjustments, mergeable) {
            (false, false) => (S::from_ssz_bytes(body)?, None, None),
            (true, false) => {
                let p: WithAdjustments<S, BidAdjustmentData> = Decode::from_ssz_bytes(body)?;
                (p.submission, Some(p.adjustments), None)
            }
            (false, true) => {
                let p: WithMergingData<S, M> = Decode::from_ssz_bytes(body)?;
                (p.submission, None, Some(p.merging_data))
            }
            (true, true) => {
                let p: WithAdjustmentsAndMergingData<S, BidAdjustmentData, M> =
                    Decode::from_ssz_bytes(body)?;
                (p.submission, Some(p.adjustments), Some(p.merging_data))
            }
        })
    }

    #[timed]
    fn decode_dehydrated(&mut self, body: &[u8]) -> Result<DecodedParts, DecoderError> {
        // Every shape below is Fulu's, which has no block access list. Decoding
        // a Gloas submission into one would drop it and simulate a block the
        // builder never committed to.
        if self.fork_name == ForkName::Gloas {
            return Err(DecoderError::UnsupportedCombination("dehydrated Gloas"));
        }
        if self.merge_type == MergeType::Mergeable {
            if self.with_adjustments {
                let sub: DehydratedBidSubmissionFuluWithAdjustmentsAndMergingData =
                    self.decode_by_fork(body, self.fork_name)?;
                let (submission, adjustment_data, merging_data) = sub.split();

                return Ok((
                    Submission::Dehydrated(submission),
                    Some(merging_data.into()),
                    Some(adjustment_data),
                ));
            }

            let sub_with_merging: DehydratedBidSubmissionFuluWithMergingData =
                self.decode_by_fork(body, self.fork_name)?;
            let (submission, merging_data) = sub_with_merging.split();

            return Ok((Submission::Dehydrated(submission), Some(merging_data.into()), None));
        }

        let (submission, bid_adjustment) = if self.with_adjustments {
            let sub_with_adjustment: DehydratedBidSubmissionFuluWithAdjustments =
                self.decode_by_fork(body, self.fork_name)?;
            let (sub, adjustment_data) = sub_with_adjustment.split();

            (sub, Some(adjustment_data))
        } else {
            let submission: DehydratedBidSubmission = self.decode_by_fork(body, self.fork_name)?;

            (submission, None)
        };

        let merging_data = match self.merge_type {
            MergeType::Mergeable => unreachable!("handled above"),
            MergeType::AppendOnly => {
                Some(BlockMergingDataV2::append_only(submission.fee_recipient()))
            }
            MergeType::None => {
                if self.mark_all_txs_mergeable {
                    Some(BlockMergingDataV2::allow_all(
                        submission.fee_recipient(),
                        submission.num_txs(),
                    ))
                } else {
                    None
                }
            }
            MergeType::Pause => None,
        };

        Ok((Submission::Dehydrated(submission), merging_data, bid_adjustment))
    }

    #[timed]
    fn decode_merge(&mut self, body: &[u8]) -> Result<DecodedParts, DecoderError> {
        // Gloas merging data comes with the merge builder's own step; until then
        // these Fulu shapes would drop the block access list.
        if self.fork_name == ForkName::Gloas {
            return Err(DecoderError::UnsupportedCombination("Gloas with merging data"));
        }
        let decoded = if self.with_adjustments {
            self._decode::<SignedBidSubmissionWithAdjustmentsAndMergingData>(body).map(|sub| {
                let (submission, adjustment_data, merging_data) = sub.split();
                (submission, merging_data, Some(adjustment_data))
            })
        } else {
            self._decode::<SignedBidSubmissionWithMergingData>(body)
                .map(|sub| (sub.submission, sub.merging_data, None))
        };
        let (submission, merging_data, bid_adjustment) = match decoded {
            Ok(decoded) => decoded,
            // AppendOnly bodies may omit the merging trailer; the plain path
            // derives the append-only data from the fee recipient.
            Err(_) if self.merge_type == MergeType::AppendOnly => return self.decode_default(body),
            Err(e) => return Err(e),
        };

        let merging_data = match self.merge_type {
            MergeType::Mergeable => Some(merging_data),
            //Handle append-only by creating empty mergeable orders
            //this allows builder to switch between append-only and mergeable without changing
            // submission alternatively we could reject or ignore append-only here if the
            // submission is mergeable?
            MergeType::AppendOnly => Some(BlockMergingData {
                allow_appending: merging_data.allow_appending,
                builder_address: merging_data.builder_address,
                merge_orders: vec![],
            }),
            MergeType::None => Some(merging_data),
            MergeType::Pause => None,
        };
        Ok((
            Submission::Full(SignedBidSubmission::Fulu(submission)),
            merging_data.map(Into::into),
            bid_adjustment,
        ))
    }

    #[timed]
    fn decode_default(&mut self, body: &[u8]) -> Result<DecodedParts, DecoderError> {
        if self.fork_name == ForkName::Gloas {
            // Refused rather than decoded into the wrong shape. Adjustments
            // are a BuilderNet feature and Gloas does not need them yet.
            if self.with_adjustments {
                return Err(DecoderError::UnsupportedCombination("Gloas with bid adjustments"));
            }
            let start = Instant::now();
            let bytes = match self.encoding {
                Encoding::Ssz => bytes::Bytes::copy_from_slice(body),
                Encoding::Json => ssz::Encode::as_ssz_bytes(&serde_json::from_slice::<
                    SignedBidSubmissionGloas,
                >(body)?)
                .into(),
            };
            let submission =
                GloasBidSubmission::from_ssz_bytes(bytes).map_err(DecoderError::SszDecode)?;
            self.decode_latency = start.elapsed().saturating_sub(self.decompress_latency);
            self.record_metrics();
            let merging_data = (self.merge_type == MergeType::None && self.mark_all_txs_mergeable)
                .then(|| {
                    BlockMergingDataV2::allow_all(submission.fee_recipient(), submission.num_txs())
                });
            return Ok((
                Submission::Full(SignedBidSubmission::Gloas(submission)),
                merging_data,
                None,
            ));
        }
        let (submission, bid_adjustment) = if self.with_adjustments {
            let sub_with_adjustment: SignedBidSubmissionWithAdjustments = self._decode(body)?;
            let (sub, adjustment_data) = sub_with_adjustment.split();

            (sub, Some(adjustment_data))
        } else {
            let submission: SignedBidSubmissionFulu = self._decode(body)?;

            (submission, None)
        };

        let merging_data = match self.merge_type {
            MergeType::Mergeable => {
                //Should this return an error instead?
                error!("mergeable dehydrated submissions are not supported");
                None
            }
            MergeType::AppendOnly => {
                Some(BlockMergingDataV2::append_only(submission.fee_recipient()))
            }
            MergeType::None => {
                if self.mark_all_txs_mergeable {
                    Some(BlockMergingDataV2::allow_all(
                        submission.fee_recipient(),
                        submission.num_txs(),
                    ))
                } else {
                    None
                }
            }
            MergeType::Pause => None,
        };
        Ok((Submission::Full(SignedBidSubmission::Fulu(submission)), merging_data, bid_adjustment))
    }

    // TODO: pass a buffer pool to avoid allocations
    fn _decode<T: Decode + DeserializeOwned>(&mut self, body: &[u8]) -> Result<T, DecoderError> {
        let start = Instant::now();
        let payload: T = match self.encoding {
            Encoding::Ssz => T::from_ssz_bytes(body).map_err(DecoderError::SszDecode)?,
            Encoding::Json => serde_json::from_slice(body)?,
        };

        self.decode_latency = start.elapsed();
        self.record_metrics();

        Ok(payload)
    }

    #[timed]
    pub fn decode_by_fork<T: ForkVersionDecode + DeserializeOwned>(
        &mut self,
        body: &[u8],
        fork: ForkName,
    ) -> Result<T, DecoderError> {
        let start = Instant::now();
        let payload: T = match self.encoding {
            Encoding::Ssz => {
                T::from_ssz_bytes_by_fork(body, fork).map_err(DecoderError::SszDecode)?
            }
            Encoding::Json => serde_json::from_slice(body)?,
        };

        self.decode_latency = start.elapsed();
        self.record_metrics();

        Ok(payload)
    }

    fn record_metrics(&self) {
        let m = &*DECODE_METRICS;
        let compressed = match self.compression {
            Compression::None => None,
            Compression::Gzip => Some(0),
            Compression::Zstd => Some(1),
        };
        match compressed {
            None => m.uncompressed.inc(),
            Some(c) => {
                m.by_compression[c].inc();
                m.compressed_bytes[c].inc_by(self.bytes_before_decompress as u64);
                m.decompressed_bytes[c].inc_by(self.bytes_after_decompress as u64);
                m.decompression_latency[c].observe(self.decompress_latency.as_micros() as f64);

                if self.estimated_decompress > 0 {
                    let actual = self.bytes_after_decompress as f64;
                    let estimate = self.estimated_decompress as f64;
                    let error = (actual - estimate).abs() / actual.max(1.0);
                    m.sizehint_rel_error[c].observe(error)
                }
            }
        }

        let e = match self.encoding {
            Encoding::Json => 0,
            Encoding::Ssz => 1,
        };
        m.by_encoding[e].inc();
        m.decoding_latency[e].observe(self.decode_latency.as_micros() as f64);
    }
}

/// Each label's handles, so a decode skips the vecs' label hash and lock. The
/// compressed metrics are indexed gzip, zstd.
struct DecodeMetrics {
    uncompressed: IntCounter,
    by_compression: [IntCounter; 2],
    compressed_bytes: [IntCounter; 2],
    decompressed_bytes: [IntCounter; 2],
    decompression_latency: [Histogram; 2],
    sizehint_rel_error: [Histogram; 2],
    by_encoding: [IntCounter; 2],
    decoding_latency: [Histogram; 2],
}

static DECODE_METRICS: LazyLock<DecodeMetrics> = LazyLock::new(|| {
    const COMPRESSED: [&str; 2] = [Compression::Gzip.as_str(), Compression::Zstd.as_str()];
    const ENCODING: [&str; 2] = ["json", "ssz"];
    DecodeMetrics {
        uncompressed: SUBMISSION_BY_COMPRESSION.with_label_values(&[Compression::None.as_str()]),
        by_compression: COMPRESSED.map(|l| SUBMISSION_BY_COMPRESSION.with_label_values(&[l])),
        compressed_bytes: COMPRESSED.map(|l| SUBMISSION_COMPRESSED_BYTES.with_label_values(&[l])),
        decompressed_bytes: COMPRESSED
            .map(|l| SUBMISSION_DECOMPRESSED_BYTES.with_label_values(&[l])),
        decompression_latency: COMPRESSED.map(|l| DECOMPRESSION_LATENCY.with_label_values(&[l])),
        sizehint_rel_error: COMPRESSED
            .map(|l| BID_DECOMPRESS_SIZEHINT_REL_ERROR.with_label_values(&[l])),
        by_encoding: ENCODING.map(|l| SUBMISSION_BY_ENCODING.with_label_values(&[l])),
        decoding_latency: ENCODING.map(|l| BID_DECODING_LATENCY.with_label_values(&[l])),
    }
});

/// Reads the bid slot of a JSON submission and stops there, so the payload
/// and blobs after the bid trace are never scanned. Descends through
/// `submission` (merging wrapper), `message` and `trace` (Gloas) to `slot`.
struct JsonSlot<'a>(&'a mut Option<u64>);

impl<'de> DeserializeSeed<'de> for JsonSlot<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for JsonSlot<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a bid submission")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        #[derive(Deserialize)]
        struct Slot(#[serde(with = "serde_utils::quoted_u64")] u64);

        while let Some(key) = map.next_key::<&str>()? {
            match key {
                "submission" | "message" | "trace" => map.next_value_seed(JsonSlot(self.0))?,
                "slot" => {
                    *self.0 = Some(map.next_value::<Slot>()?.0);
                    // Unwinds the parser without reading the rest of the body.
                    return Err(de::Error::custom("slot found"));
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(())
    }
}

fn zstd_size_hint(buf: &[u8]) -> Option<usize> {
    match get_frame_content_size(buf) {
        Ok(Some(size)) if size != CONTENTSIZE_ERROR && size != CONTENTSIZE_UNKNOWN => {
            Some((size as usize).min(MAX_PAYLOAD_LENGTH))
        }

        Ok(_) | Err(_) => None,
    }
}

fn gzip_size_hint(buf: &[u8]) -> Option<usize> {
    if buf.len() >= 4 {
        let isize = u32::from_le_bytes(buf[buf.len() - 4..].try_into().ok()?);
        Some((isize as usize).min(MAX_PAYLOAD_LENGTH))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use helix_types::{
        BidAdjData, BidAdjustmentDataV1, BlobsBundle, BundleOrder, DehydratedBidSubmissionFuluV1,
        DehydratedBidSubmissionFuluWithAdjustmentsAndMergingData,
        DehydratedBidSubmissionFuluWithMergingData, GloasBidTrace, MergeType, Order,
        SignedBidSubmissionGloas, SignedBidSubmissionWithAdjustmentsAndMergingData, TestRandom,
        TestRandomSeed,
    };
    use ssz::Encode;

    use super::*;

    #[test]
    fn test_submission_type_serialization() {
        assert_eq!(SubmissionType::Default.as_ref(), "default");
        assert_eq!(SubmissionType::Merge.as_ref(), "merge");
        assert_eq!(SubmissionType::Dehydrated.as_ref(), "dehydrated");
    }

    #[test]
    fn test_submission_type_deserialization() {
        assert_eq!("default".parse::<SubmissionType>().unwrap(), SubmissionType::Default);
        assert_eq!("merge".parse::<SubmissionType>().unwrap(), SubmissionType::Merge);
        assert_eq!("dehydrated".parse::<SubmissionType>().unwrap(), SubmissionType::Dehydrated);

        //Case shouldn't matter
        assert_eq!("Default".parse::<SubmissionType>().unwrap(), SubmissionType::Default);
        assert_eq!("Merge".parse::<SubmissionType>().unwrap(), SubmissionType::Merge);
        assert_eq!("Dehydrated".parse::<SubmissionType>().unwrap(), SubmissionType::Dehydrated);

        // Test that invalid values fail
        assert!("invalid".parse::<SubmissionType>().is_err());
        assert!("MergeAppendOnly".parse::<SubmissionType>().is_err()); // CamelCase should fail
    }

    #[test]
    fn test_merge_type_serialization() {
        assert_eq!(MergeType::Mergeable.as_ref(), "mergeable");
        assert_eq!(MergeType::AppendOnly.as_ref(), "append_only");
    }

    fn gloas_submission() -> SignedBidSubmissionGloas {
        SignedBidSubmissionGloas {
            message: GloasBidTrace {
                trace: helix_types::BidTrace::test_random(),
                parent_block_root: Default::default(),
            },
            execution_payload: Default::default(),
            blobs_bundle: Default::default(),
            execution_requests: Default::default(),
            signature: helix_types::BlsSignatureBytes::random(),
        }
    }

    fn gloas_body() -> Vec<u8> {
        gloas_submission().as_ssz_bytes()
    }

    /// Fulu from genesis, Gloas from epoch 5 (slot 160). The fixture bid is
    /// for slot 130, so it decodes only if `decode_at` reads its slot: any
    /// other bytes read as a slot land past 160 and pick Gloas.
    fn gloas_from_epoch_5() -> ChainInfo {
        let mut spec = helix_types::ChainSpec::mainnet();
        spec.fulu_fork_epoch = Some(helix_types::Epoch::new(0));
        spec.gloas_fork_epoch = Some(helix_types::Epoch::new(5));
        ChainInfo::new(spec, Default::default(), 0)
    }

    fn fixture() -> SignedBidSubmissionFulu {
        let mut json: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../types/src/testdata/signed-bid-submission-fulu-2.json"
        ))
        .expect("the fixture is JSON");
        // A 128 KiB blob overflows the test thread's stack in a debug build.
        json["blobs_bundle"] = serde_json::json!({ "commitments": [], "proofs": [], "blobs": [] });
        serde_json::from_value(json).expect("the fixture is a Fulu submission")
    }

    #[derive(Serialize, Encode)]
    struct V2WithMergingData {
        submission: SignedBidSubmissionFulu,
        merging_data: BlockMergingDataV2,
    }

    #[derive(Serialize, Encode)]
    struct V2WithAdjustmentsAndMergingData {
        submission: SignedBidSubmissionFulu,
        adjustments: BidAdjustmentData,
        merging_data: BlockMergingDataV2,
    }

    fn encode<T: Encode + Serialize>(encoding: Encoding, body: &T) -> Vec<u8> {
        match encoding {
            Encoding::Json => serde_json::to_vec(body).expect("serialize"),
            Encoding::Ssz => body.as_ssz_bytes(),
        }
    }

    /// The fixture in every body shape that carries a full Fulu submission,
    /// with the flags the bid decoder tile sets for it.
    fn fixture_shapes(encoding: Encoding) -> Vec<(&'static str, SubmissionDecoderParams, Vec<u8>)> {
        let params = |merge_type: MergeType, with_adjustments: bool, merging_v2: bool| {
            SubmissionDecoderParams {
                encoding,
                merge_type,
                with_mergeable_data: merge_type.is_some(),
                with_adjustments,
                merging_v2,
                ..SubmissionDecoderParams::plain(ForkName::Fulu)
            }
        };
        let submission = fixture();
        let adjustments =
            BidAdjustmentData::V1(BidAdjustmentDataV1::Original(BidAdjData::default()));
        let merging_data = BlockMergingData {
            allow_appending: true,
            builder_address: submission.fee_recipient(),
            merge_orders: vec![],
        };
        let with_adjustments = SignedBidSubmissionWithAdjustments {
            message: submission.message.clone(),
            execution_payload: submission.execution_payload.clone(),
            blobs_bundle: submission.blobs_bundle.clone(),
            execution_requests: submission.execution_requests.clone(),
            signature: submission.signature,
            bid_adjustment_data: adjustments.clone(),
        };
        let with_adjustments_and_merging = SignedBidSubmissionWithAdjustmentsAndMergingData {
            message: submission.message.clone(),
            execution_payload: submission.execution_payload.clone(),
            blobs_bundle: submission.blobs_bundle.clone(),
            execution_requests: submission.execution_requests.clone(),
            signature: submission.signature,
            bid_adjustment_data: adjustments.clone(),
            merging_data: merging_data.clone(),
        };
        let with_merging = SignedBidSubmissionWithMergingData {
            submission: submission.clone(),
            merging_data: merging_data.clone(),
        };

        let mut shapes = vec![
            ("plain", params(MergeType::None, false, false), encode(encoding, &submission)),
            (
                "with adjustments",
                params(MergeType::None, true, false),
                encode(encoding, &with_adjustments),
            ),
            (
                "mergeable",
                params(MergeType::Mergeable, false, false),
                encode(encoding, &with_merging),
            ),
            (
                "mergeable with adjustments",
                params(MergeType::Mergeable, true, false),
                encode(encoding, &with_adjustments_and_merging),
            ),
            (
                "append-only",
                params(MergeType::AppendOnly, false, false),
                encode(encoding, &with_merging),
            ),
            (
                "append-only without merging data",
                params(MergeType::AppendOnly, false, false),
                encode(encoding, &submission),
            ),
        ];
        if encoding == Encoding::Ssz {
            let merging_data = BlockMergingDataV2::from(merging_data);
            shapes.push((
                "v2 mergeable",
                params(MergeType::Mergeable, false, true),
                encode(encoding, &V2WithMergingData {
                    submission: submission.clone(),
                    merging_data: merging_data.clone(),
                }),
            ));
            shapes.push((
                "v2 mergeable with adjustments",
                params(MergeType::Mergeable, true, true),
                encode(encoding, &V2WithAdjustmentsAndMergingData {
                    submission,
                    adjustments,
                    merging_data,
                }),
            ));
        }
        shapes
    }

    #[test]
    fn decode_at_reads_the_slot_of_every_wire_shape() {
        let chain_info = gloas_from_epoch_5();
        let mut failures = Vec::new();
        for encoding in [Encoding::Json, Encoding::Ssz] {
            for (shape, params, body) in fixture_shapes(encoding) {
                let mut decoder = SubmissionDecoder::new(&params);
                let decoded = decoder.decode_at(&body, &mut Vec::new(), &chain_info);
                if let Err(e) = decoded {
                    failures.push(format!("{encoding:?} {shape} ({:?}): {e}", decoder.fork_name()));
                } else if decoder.fork_name() != ForkName::Fulu {
                    failures.push(format!("{encoding:?} {shape}: {:?}", decoder.fork_name()));
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn decode_at_leaves_a_body_without_a_slot_to_the_decode() {
        let chain_info = gloas_from_epoch_5();
        for (encoding, body) in
            [(Encoding::Json, &br#"{"message":{}}"#[..]), (Encoding::Ssz, &[0; 4])]
        {
            let params = SubmissionDecoderParams {
                encoding,
                ..SubmissionDecoderParams::plain(ForkName::Fulu)
            };
            let err = SubmissionDecoder::new(&params)
                .decode_at(body, &mut Vec::new(), &chain_info)
                .expect_err("the body is malformed");

            assert!(
                matches!(
                    (encoding, &err),
                    (Encoding::Json, DecoderError::JsonDecodeError(_)) |
                        (Encoding::Ssz, DecoderError::SszDecode(_))
                ),
                "{encoding:?}: {err}",
            );
        }
    }

    #[test]
    fn decode_at_picks_gloas_for_a_gloas_slot() {
        let chain_info = gloas_from_epoch_5();
        let mut submission = gloas_submission();
        submission.message.trace.slot = 160;
        for encoding in [Encoding::Json, Encoding::Ssz] {
            let params = SubmissionDecoderParams {
                encoding,
                ..SubmissionDecoderParams::plain(ForkName::Fulu)
            };
            let mut decoder = SubmissionDecoder::new(&params);
            let (decoded, _, _) = decoder
                .decode_at(&encode(encoding, &submission), &mut Vec::new(), &chain_info)
                .unwrap_or_else(|e| panic!("{encoding:?}: {e}"));

            assert_eq!(decoder.fork_name(), ForkName::Gloas, "{encoding:?}");
            assert!(matches!(decoded, Submission::Full(SignedBidSubmission::Gloas(_))));
        }
    }

    #[test]
    fn the_json_slot_is_read_from_every_message_shape() {
        let mut params = SubmissionDecoderParams::plain(ForkName::Fulu);
        params.encoding = Encoding::Json;
        let decoder = SubmissionDecoder::new(&params);

        let fulu = br#"{"message":{"slot":"7","value":"1"},"execution_payload":{"transactions":["0x00"]}}"#;
        let gloas = br#"{"message":{"trace":{"slot":"9"},"parent_block_root":"0x00"}}"#;
        let merging = br#"{"submission":{"message":{"value":"1","slot":"11"}},"merging_data":{}}"#;
        // Nothing after the slot is read, so a body cut off there still has one.
        let truncated = br#"{"message":{"slot":"13","value":"#;

        assert_eq!(decoder.submission_slot(fulu), Some(7));
        assert_eq!(decoder.submission_slot(gloas), Some(9));
        assert_eq!(decoder.submission_slot(merging), Some(11));
        assert_eq!(decoder.submission_slot(truncated), Some(13));
        assert_eq!(decoder.submission_slot(br#"{"message":{}}"#), None);
    }

    #[test]
    fn the_decoder_selects_the_gloas_shape_by_fork() {
        let params = SubmissionDecoderParams::plain(ForkName::Gloas);
        let mut buf = Vec::new();
        let (submission, _, _) = SubmissionDecoder::new(&params)
            .decode(&gloas_body(), &mut buf)
            .expect("a Gloas submission must decode");

        assert!(matches!(submission, Submission::Full(SignedBidSubmission::Gloas(_))));
    }

    #[test]
    fn the_decoder_keeps_the_fulu_shape_for_fulu() {
        let mut submission = SignedBidSubmissionFulu::test_random();
        submission.blobs_bundle = Default::default();
        let body = submission.as_ssz_bytes();

        let params = SubmissionDecoderParams::plain(ForkName::Fulu);
        let mut buf = Vec::new();
        let (submission, _, _) = SubmissionDecoder::new(&params)
            .decode(&body, &mut buf)
            .expect("the Fulu shape must be unchanged");

        assert!(matches!(submission, Submission::Full(_)));
    }

    #[test]
    fn gloas_with_adjustments_is_refused() {
        let body = gloas_body();

        let mut params = SubmissionDecoderParams::plain(ForkName::Gloas);
        params.with_adjustments = true;
        let mut buf = Vec::new();
        let err = SubmissionDecoder::new(&params)
            .decode(&body, &mut buf)
            .expect_err("the combination has no wire shape");

        assert!(
            matches!(err, DecoderError::UnsupportedCombination(_)),
            "refused explicitly, not decoded into the wrong shape: {err}",
        );
    }

    /// Both wire shapes below are Fulu's, with no room for a block access list.
    #[test]
    fn gloas_with_the_other_submission_types_is_refused() {
        let body = gloas_body();

        for adjust in [
            |params: &mut SubmissionDecoderParams| params.is_dehydrated = true,
            |params: &mut SubmissionDecoderParams| params.with_mergeable_data = true,
        ] {
            let mut params = SubmissionDecoderParams::plain(ForkName::Gloas);
            adjust(&mut params);
            let mut buf = Vec::new();
            let err = SubmissionDecoder::new(&params)
                .decode(&body, &mut buf)
                .expect_err("the combination has no wire shape");

            assert!(
                matches!(err, DecoderError::UnsupportedCombination(_)),
                "refused explicitly, not decoded into a shape that drops the list: {err}",
            );
        }
    }

    #[test]
    fn test_merge_type_deserialization() {
        assert_eq!("mergeable".parse::<MergeType>().unwrap(), MergeType::Mergeable);
        assert_eq!("append_only".parse::<MergeType>().unwrap(), MergeType::AppendOnly);

        //Case shouldn't matter
        assert_eq!("Mergeable".parse::<MergeType>().unwrap(), MergeType::Mergeable);
        assert_eq!("Append_Only".parse::<MergeType>().unwrap(), MergeType::AppendOnly);

        // Test that invalid values fail
        assert!("invalid".parse::<MergeType>().is_err());
        assert!("AppendOnly".parse::<MergeType>().is_err()); // CamelCase should fail
    }

    #[test]
    fn decode_dehydrated_mergeable_carries_real_merge_orders() {
        // `random_for_test` may produce an empty `merge_orders` (it's randomly sized); retry
        // until we get a non-empty one, since that's specifically what this test is proving
        // survives the decode (previously it was always dropped/forced-empty for dehydrated
        // submissions).
        let (body, expected_merging_data) = (0..100)
            .find_map(|_| {
                let submission =
                    DehydratedBidSubmissionFuluWithMergingData::random_for_test(&mut rand::rng());
                let (_, merging_data) = submission.clone().split();
                if merging_data.merge_orders.is_empty() {
                    return None;
                }
                Some((submission.as_ssz_bytes(), merging_data))
            })
            .expect("should produce a submission with non-empty merge_orders within 100 tries");

        let params = SubmissionDecoderParams {
            compression: Compression::None,
            encoding: Encoding::Ssz,
            merge_type: MergeType::Mergeable,
            is_dehydrated: true,
            dehydrated_v2: false,
            merging_v2: false,
            with_mergeable_data: false,
            with_adjustments: false,
            mark_all_txs_mergeable: false,
            fork_name: ForkName::Fulu,
        };
        let mut decoder = SubmissionDecoder::new(&params);
        let mut buf = Vec::new();
        let (decoded_submission, merging_data, bid_adjustment_data) =
            decoder.decode(&body, &mut buf).expect("decode should succeed");

        assert!(matches!(decoded_submission, Submission::Dehydrated(_)));
        assert!(bid_adjustment_data.is_none());
        assert_eq!(
            merging_data.expect("mergeable submission should carry merging data"),
            expected_merging_data.into()
        );
    }

    #[test]
    fn decode_default_pause_never_carries_merge_data() {
        let mut submission = SignedBidSubmissionFulu::random_for_test(&mut rand::rng());
        // Random blobs bundles don't satisfy the Fulu cell-proof count on decode; irrelevant
        // to what this test is proving, so keep it empty to avoid unrelated flakiness.
        submission.blobs_bundle = BlobsBundle::default().into();
        let body = submission.as_ssz_bytes();

        let params = SubmissionDecoderParams {
            compression: Compression::None,
            encoding: Encoding::Ssz,
            merge_type: MergeType::Pause,
            is_dehydrated: false,
            dehydrated_v2: false,
            merging_v2: false,
            with_mergeable_data: false,
            with_adjustments: false,
            // Even with this testing override on, Pause must still suppress merge data.
            mark_all_txs_mergeable: true,
            fork_name: ForkName::Fulu,
        };
        let mut decoder = SubmissionDecoder::new(&params);
        let mut buf = Vec::new();
        let (decoded_submission, merging_data, bid_adjustment_data) =
            decoder.decode(&body, &mut buf).expect("decode should succeed");

        assert!(matches!(decoded_submission, Submission::Full(_)));
        assert!(bid_adjustment_data.is_none());
        assert!(merging_data.is_none());
    }

    #[test]
    fn decode_dehydrated_pause_never_carries_merge_data() {
        let body = DehydratedBidSubmissionFuluV1::random_for_test(&mut rand::rng()).as_ssz_bytes();

        let params = SubmissionDecoderParams {
            compression: Compression::None,
            encoding: Encoding::Ssz,
            merge_type: MergeType::Pause,
            is_dehydrated: true,
            dehydrated_v2: false,
            merging_v2: false,
            with_mergeable_data: false,
            with_adjustments: false,
            // Even with this testing override on, Pause must still suppress merge data.
            mark_all_txs_mergeable: true,
            fork_name: ForkName::Fulu,
        };
        let mut decoder = SubmissionDecoder::new(&params);
        let mut buf = Vec::new();
        let (decoded_submission, merging_data, bid_adjustment_data) =
            decoder.decode(&body, &mut buf).expect("decode should succeed");

        assert!(matches!(decoded_submission, Submission::Dehydrated(_)));
        assert!(bid_adjustment_data.is_none());
        assert!(merging_data.is_none());
    }

    #[test]
    fn decode_default_with_adjustments_carries_adjustment_data() {
        let mut submission = SignedBidSubmissionFulu::random_for_test(&mut rand::rng());
        submission.blobs_bundle = BlobsBundle::default().into();
        let SignedBidSubmissionFulu {
            message,
            execution_payload,
            blobs_bundle,
            execution_requests,
            signature,
        } = submission;
        let bid_adjustment_data =
            BidAdjustmentData::V1(BidAdjustmentDataV1::Original(BidAdjData::default()));
        let with_adjustments = SignedBidSubmissionWithAdjustments {
            message,
            execution_payload,
            blobs_bundle,
            execution_requests,
            signature,
            bid_adjustment_data: bid_adjustment_data.clone(),
        };
        let body = with_adjustments.as_ssz_bytes();

        let params = SubmissionDecoderParams {
            compression: Compression::None,
            encoding: Encoding::Ssz,
            merge_type: MergeType::None,
            is_dehydrated: false,
            dehydrated_v2: false,
            merging_v2: false,
            with_mergeable_data: false,
            with_adjustments: true,
            mark_all_txs_mergeable: false,
            fork_name: ForkName::Fulu,
        };
        let mut decoder = SubmissionDecoder::new(&params);
        let mut buf = Vec::new();
        let (decoded_submission, merging_data, bid_adjustment) =
            decoder.decode(&body, &mut buf).expect("decode should succeed");

        assert!(matches!(decoded_submission, Submission::Full(_)));
        assert!(merging_data.is_none());
        assert_eq!(bid_adjustment.expect("adjustments should be carried"), bid_adjustment_data);
    }

    #[test]
    fn decode_merge_mergeable_carries_merging_data() {
        let mut submission = SignedBidSubmissionFulu::random_for_test(&mut rand::rng());
        submission.blobs_bundle = BlobsBundle::default().into();
        let merging_data = BlockMergingData::random_for_test(&mut rand::rng());
        let with_merging =
            SignedBidSubmissionWithMergingData { submission, merging_data: merging_data.clone() };
        let body = with_merging.as_ssz_bytes();

        let params = SubmissionDecoderParams {
            compression: Compression::None,
            encoding: Encoding::Ssz,
            merge_type: MergeType::Mergeable,
            is_dehydrated: false,
            dehydrated_v2: false,
            merging_v2: false,
            with_mergeable_data: true,
            with_adjustments: false,
            mark_all_txs_mergeable: false,
            fork_name: ForkName::Fulu,
        };
        let mut decoder = SubmissionDecoder::new(&params);
        let mut buf = Vec::new();
        let (decoded_submission, decoded_merging_data, bid_adjustment) =
            decoder.decode(&body, &mut buf).expect("decode should succeed");

        assert!(matches!(decoded_submission, Submission::Full(_)));
        assert!(bid_adjustment.is_none());
        assert_eq!(
            decoded_merging_data.expect("mergeable submission should carry merging data"),
            merging_data.into()
        );
    }

    #[test]
    fn decode_merge_preserves_plain_bundle_order() {
        // Regression: `BundleOrder` briefly carried a stray `latest_only` field (added in one
        // commit, never removed, despite `Order::BundleV2`'s doc comment saying it was kept off
        // `BundleOrder` on purpose). That grew its SSZ fixed portion from 12 to 13 bytes, so
        // every builder — which only ever encodes the original 3-field, 12-byte shape — got its
        // entire merge submission rejected with `OffsetIntoFixedPortion(12)` the moment it
        // included so much as one plain (non-V2) bundle order.
        let mut submission = SignedBidSubmissionFulu::random_for_test(&mut rand::rng());
        submission.blobs_bundle = BlobsBundle::default().into();
        let merging_data = BlockMergingData {
            allow_appending: true,
            builder_address: submission.fee_recipient(),
            merge_orders: vec![Order::Bundle(BundleOrder {
                txs: vec![0, 1].into(),
                reverting_txs: vec![0].into(),
                dropping_txs: vec![].into(),
            })],
        };
        let with_merging =
            SignedBidSubmissionWithMergingData { submission, merging_data: merging_data.clone() };
        let body = with_merging.as_ssz_bytes();

        let params = SubmissionDecoderParams {
            compression: Compression::None,
            encoding: Encoding::Ssz,
            merge_type: MergeType::Mergeable,
            is_dehydrated: false,
            dehydrated_v2: false,
            merging_v2: false,
            with_mergeable_data: true,
            with_adjustments: false,
            mark_all_txs_mergeable: false,
            fork_name: ForkName::Fulu,
        };
        let mut decoder = SubmissionDecoder::new(&params);
        let mut buf = Vec::new();
        let (decoded_submission, decoded_merging_data, _) =
            decoder.decode(&body, &mut buf).expect("decode should succeed");

        assert!(matches!(decoded_submission, Submission::Full(_)));
        assert_eq!(
            decoded_merging_data.expect("mergeable submission should carry merging data"),
            merging_data.into()
        );
    }

    #[test]
    fn decode_merge_append_only_accepts_a_body_without_merging_data() {
        let mut submission = SignedBidSubmissionFulu::random_for_test(&mut rand::rng());
        submission.blobs_bundle = BlobsBundle::default().into();
        let fee_recipient = submission.fee_recipient();
        let body = submission.as_ssz_bytes();

        let params = SubmissionDecoderParams {
            compression: Compression::None,
            encoding: Encoding::Ssz,
            merge_type: MergeType::AppendOnly,
            is_dehydrated: false,
            dehydrated_v2: false,
            merging_v2: false,
            with_mergeable_data: true,
            with_adjustments: false,
            mark_all_txs_mergeable: false,
            fork_name: ForkName::Fulu,
        };
        let mut decoder = SubmissionDecoder::new(&params);
        let mut buf = Vec::new();
        let (decoded_submission, merging_data, _) =
            decoder.decode(&body, &mut buf).expect("decode should succeed");

        assert!(matches!(decoded_submission, Submission::Full(_)));
        assert_eq!(merging_data, Some(BlockMergingDataV2::append_only(fee_recipient)));
    }

    #[test]
    fn decode_merge_append_only_clears_merge_orders() {
        // Retry until a non-empty `merge_orders` shows up, since that's what proves AppendOnly
        // actively clears them rather than happening to pass through an already-empty vec.
        let (body, expected_allow_appending, expected_builder_address) = (0..100)
            .find_map(|_| {
                let mut submission = SignedBidSubmissionFulu::random_for_test(&mut rand::rng());
                submission.blobs_bundle = BlobsBundle::default().into();
                let merging_data = BlockMergingData::random_for_test(&mut rand::rng());
                if merging_data.merge_orders.is_empty() {
                    return None;
                }
                let allow_appending = merging_data.allow_appending;
                let builder_address = merging_data.builder_address;
                let with_merging = SignedBidSubmissionWithMergingData { submission, merging_data };
                Some((with_merging.as_ssz_bytes(), allow_appending, builder_address))
            })
            .expect("should produce a submission with non-empty merge_orders within 100 tries");

        let params = SubmissionDecoderParams {
            compression: Compression::None,
            encoding: Encoding::Ssz,
            merge_type: MergeType::AppendOnly,
            is_dehydrated: false,
            dehydrated_v2: false,
            merging_v2: false,
            with_mergeable_data: true,
            with_adjustments: false,
            mark_all_txs_mergeable: false,
            fork_name: ForkName::Fulu,
        };
        let mut decoder = SubmissionDecoder::new(&params);
        let mut buf = Vec::new();
        let (decoded_submission, merging_data, _) =
            decoder.decode(&body, &mut buf).expect("decode should succeed");

        assert!(matches!(decoded_submission, Submission::Full(_)));
        let merging_data = merging_data.expect("append-only should still carry merging data");
        assert!(merging_data.orders.is_empty());
        assert_eq!(merging_data.allow_appending, expected_allow_appending);
        assert_eq!(merging_data.builder_address, expected_builder_address);
    }

    #[test]
    fn decode_dehydrated_with_adjustments_carries_adjustment_data() {
        // `DehydratedBidSubmissionFuluWithAdjustments` has no `TestRandom` impl and its fields
        // are private, so build one by swapping `merging_data` for `bid_adjustment_data` on a
        // JSON encoding of a random `..WithMergingData` (same field set otherwise).
        let with_merging =
            DehydratedBidSubmissionFuluWithMergingData::random_for_test(&mut rand::rng());
        let mut value = serde_json::to_value(&with_merging).expect("serialize");
        let obj = value.as_object_mut().expect("object");
        obj.remove("merging_data");
        let bid_adjustment_data =
            BidAdjustmentData::V1(BidAdjustmentDataV1::Original(BidAdjData::default()));
        obj.insert(
            "bid_adjustment_data".to_string(),
            serde_json::to_value(&bid_adjustment_data).expect("serialize adjustment data"),
        );
        let with_adjustments: DehydratedBidSubmissionFuluWithAdjustments =
            serde_json::from_value(value).expect("reconstruct with adjustments");
        let body = with_adjustments.as_ssz_bytes();

        let params = SubmissionDecoderParams {
            compression: Compression::None,
            encoding: Encoding::Ssz,
            merge_type: MergeType::None,
            is_dehydrated: true,
            dehydrated_v2: false,
            merging_v2: false,
            with_mergeable_data: false,
            with_adjustments: true,
            mark_all_txs_mergeable: false,
            fork_name: ForkName::Fulu,
        };
        let mut decoder = SubmissionDecoder::new(&params);
        let mut buf = Vec::new();
        let (decoded_submission, merging_data, bid_adjustment) =
            decoder.decode(&body, &mut buf).expect("decode should succeed");

        assert!(matches!(decoded_submission, Submission::Dehydrated(_)));
        assert!(merging_data.is_none());
        assert_eq!(bid_adjustment.expect("adjustments should be carried"), bid_adjustment_data);
    }

    #[test]
    fn decode_default_json_round_trip() {
        let mut submission = SignedBidSubmissionFulu::random_for_test(&mut rand::rng());
        submission.blobs_bundle = BlobsBundle::default().into();
        let body = serde_json::to_vec(&submission).expect("serialize");

        let params = SubmissionDecoderParams {
            compression: Compression::None,
            encoding: Encoding::Json,
            merge_type: MergeType::None,
            is_dehydrated: false,
            dehydrated_v2: false,
            merging_v2: false,
            with_mergeable_data: false,
            with_adjustments: false,
            mark_all_txs_mergeable: false,
            fork_name: ForkName::Fulu,
        };
        let mut decoder = SubmissionDecoder::new(&params);
        let mut buf = Vec::new();
        let (decoded_submission, merging_data, bid_adjustment) =
            decoder.decode(&body, &mut buf).expect("decode should succeed");

        assert!(matches!(decoded_submission, Submission::Full(_)));
        assert!(merging_data.is_none());
        assert!(bid_adjustment.is_none());
    }

    #[test]
    fn decode_dehydrated_json_round_trip() {
        let v1 = DehydratedBidSubmissionFuluV1::random_for_test(&mut rand::rng());
        let body = serde_json::to_vec(&v1).expect("serialize");

        let params = SubmissionDecoderParams {
            compression: Compression::None,
            encoding: Encoding::Json,
            merge_type: MergeType::None,
            is_dehydrated: true,
            dehydrated_v2: false,
            merging_v2: false,
            with_mergeable_data: false,
            with_adjustments: false,
            mark_all_txs_mergeable: false,
            fork_name: ForkName::Fulu,
        };
        let mut decoder = SubmissionDecoder::new(&params);
        let mut buf = Vec::new();
        let (decoded_submission, merging_data, bid_adjustment) =
            decoder.decode(&body, &mut buf).expect("decode should succeed");

        assert!(matches!(decoded_submission, Submission::Dehydrated(_)));
        assert!(merging_data.is_none());
        assert!(bid_adjustment.is_none());
    }

    #[test]
    fn decode_dehydrated_mergeable_with_adjustments_carries_both() {
        let submission = DehydratedBidSubmissionFuluWithAdjustmentsAndMergingData::random_for_test(
            &mut rand::rng(),
        );
        let body = submission.as_ssz_bytes();
        let (_, expected_adjustment_data, expected_merging_data) = submission.split();

        let params = SubmissionDecoderParams {
            compression: Compression::None,
            encoding: Encoding::Ssz,
            merge_type: MergeType::Mergeable,
            is_dehydrated: true,
            dehydrated_v2: false,
            merging_v2: false,
            with_mergeable_data: false,
            with_adjustments: true,
            mark_all_txs_mergeable: false,
            fork_name: ForkName::Fulu,
        };
        let mut decoder = SubmissionDecoder::new(&params);
        let mut buf = Vec::new();
        let (decoded_submission, merging_data, bid_adjustment_data) =
            decoder.decode(&body, &mut buf).expect("decode should succeed");

        assert!(matches!(decoded_submission, Submission::Dehydrated(_)));
        assert_eq!(
            merging_data.expect("combined submission should carry merging data"),
            expected_merging_data.into()
        );
        assert_eq!(
            bid_adjustment_data.expect("combined submission should carry adjustment data"),
            expected_adjustment_data
        );
    }

    #[test]
    fn decode_merge_mergeable_with_adjustments_carries_both() {
        let submission =
            SignedBidSubmissionWithAdjustmentsAndMergingData::random_for_test(&mut rand::rng());
        let body = submission.as_ssz_bytes();
        let expected_block_hash = submission.message.block_hash;
        let (_, expected_adjustment_data, expected_merging_data) = submission.split();

        let params = SubmissionDecoderParams {
            compression: Compression::None,
            encoding: Encoding::Ssz,
            merge_type: MergeType::Mergeable,
            is_dehydrated: false,
            dehydrated_v2: false,
            merging_v2: false,
            with_mergeable_data: true,
            with_adjustments: true,
            mark_all_txs_mergeable: false,
            fork_name: ForkName::Fulu,
        };
        let mut decoder = SubmissionDecoder::new(&params);
        let mut buf = Vec::new();
        let (decoded_submission, merging_data, bid_adjustment_data) =
            decoder.decode(&body, &mut buf).expect("decode should succeed");

        match decoded_submission {
            Submission::Full(s) => assert_eq!(s.block_hash(), &expected_block_hash),
            Submission::Dehydrated(_) => panic!("expected full submission"),
        }
        assert_eq!(
            merging_data.expect("combined submission should carry merging data"),
            expected_merging_data.into()
        );
        assert_eq!(
            bid_adjustment_data.expect("combined submission should carry adjustment data"),
            expected_adjustment_data
        );
    }

    #[test]
    fn decode_merge_append_only_with_adjustments_carries_adjustments_and_clears_orders() {
        // Retry until a non-empty `merge_orders` shows up, since that's what proves AppendOnly
        // actively clears them on the adjustments path too.
        let (body, expected_adjustment_data, expected_allow_appending, expected_builder_address) =
            (0..100)
                .find_map(|_| {
                    let submission =
                        SignedBidSubmissionWithAdjustmentsAndMergingData::random_for_test(
                            &mut rand::rng(),
                        );
                    if submission.merging_data.merge_orders.is_empty() {
                        return None;
                    }
                    let body = submission.as_ssz_bytes();
                    let (_, adjustment_data, merging_data) = submission.split();
                    Some((
                        body,
                        adjustment_data,
                        merging_data.allow_appending,
                        merging_data.builder_address,
                    ))
                })
                .expect("should produce a submission with non-empty merge_orders within 100 tries");

        let params = SubmissionDecoderParams {
            compression: Compression::None,
            encoding: Encoding::Ssz,
            merge_type: MergeType::AppendOnly,
            is_dehydrated: false,
            dehydrated_v2: false,
            merging_v2: false,
            with_mergeable_data: true,
            with_adjustments: true,
            mark_all_txs_mergeable: false,
            fork_name: ForkName::Fulu,
        };
        let mut decoder = SubmissionDecoder::new(&params);
        let mut buf = Vec::new();
        let (decoded_submission, merging_data, bid_adjustment_data) =
            decoder.decode(&body, &mut buf).expect("decode should succeed");

        assert!(matches!(decoded_submission, Submission::Full(_)));
        let merging_data = merging_data.expect("append-only should still carry merging data");
        assert!(merging_data.orders.is_empty());
        assert_eq!(merging_data.allow_appending, expected_allow_appending);
        assert_eq!(merging_data.builder_address, expected_builder_address);
        assert_eq!(
            bid_adjustment_data.expect("adjustments should be carried"),
            expected_adjustment_data
        );
    }

    #[test]
    fn a_zstd_submission_split_across_frames_decodes() {
        let mut submission = SignedBidSubmissionFulu::test_random();
        submission.blobs_bundle = Default::default();
        let body = submission.as_ssz_bytes();
        let (head, tail) = body.split_at(body.len() / 2);
        // The second frame comes from the streaming encoder, which writes no content-size
        // header.
        let mut payload = zstd::bulk::compress(head, 3).unwrap();
        payload.extend(zstd::stream::encode_all(tail, 3).unwrap());

        let mut params = SubmissionDecoderParams::plain(ForkName::Fulu);
        params.compression = Compression::Zstd;
        let mut buf = Vec::new();
        let (decoded, _, _) = SubmissionDecoder::new(&params)
            .decode(&payload, &mut buf)
            .expect("a multi-frame zstd submission must decode");

        assert_eq!(buf, body);
        assert!(matches!(decoded, Submission::Full(SignedBidSubmission::Fulu(_))));
    }

    #[test]
    fn zstd_output_beyond_max_payload_length_is_rejected() {
        let mut params = SubmissionDecoderParams::plain(ForkName::Fulu);
        params.compression = Compression::Zstd;
        let mut decoder = SubmissionDecoder::new(&params);
        let bomb = zstd::stream::encode_all(&vec![0u8; MAX_PAYLOAD_LENGTH + 1][..], 1).unwrap();
        let at_limit = zstd::stream::encode_all(&vec![0u8; MAX_PAYLOAD_LENGTH][..], 1).unwrap();

        let mut buf = Vec::new();
        assert!(matches!(decoder.decompress(&at_limit, &mut buf), Some(Ok(()))));
        assert_eq!(buf.len(), MAX_PAYLOAD_LENGTH);
        assert!(matches!(decoder.decompress(&bomb, &mut buf), Some(Err(DecoderError::IOError(_)))));

        let mut oversized = Vec::with_capacity(2 * MAX_PAYLOAD_LENGTH);
        assert!(matches!(
            decoder.decompress(&bomb, &mut oversized),
            Some(Err(DecoderError::IOError(_)))
        ));
    }
}
