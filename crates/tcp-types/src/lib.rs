pub mod merging;

use std::fmt::{self, Display};

use bytes::Bytes;
use flux_versioned_types::ByteStable;
use serde::{Deserialize, Serialize};
use strum::{AsRefStr, EnumString};
use type_hash_derive::TypeHash;

#[repr(u8)]
#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    EnumString,
    AsRefStr,
    Serialize,
    Deserialize,
    TypeHash,
    ByteStable,
    ssz_derive::Encode,
    ssz_derive::Decode,
)]
#[byte_stable(crate = "::flux_versioned_types::byte_stable")]
#[strum(serialize_all = "snake_case", ascii_case_insensitive)]
#[ssz(enum_behaviour = "tag")]
pub enum MergeType {
    #[default]
    None = 0,
    Mergeable = 1,
    AppendOnly = 2,
    // Merging paused: decode as if no merge_data is present on the wire.
    Pause = 3,
}

impl MergeType {
    pub fn is_some(&self) -> bool {
        matches!(self, Self::Mergeable | Self::AppendOnly)
    }
}

impl TryFrom<u8> for MergeType {
    type Error = ();

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::None),
            1 => Ok(Self::Mergeable),
            2 => Ok(Self::AppendOnly),
            3 => Ok(Self::Pause),
            _ => Err(()),
        }
    }
}

#[repr(u8)]
#[derive(
    Debug,
    Eq,
    PartialEq,
    Clone,
    Copy,
    Serialize,
    Deserialize,
    TypeHash,
    Hash,
    PartialOrd,
    Ord,
    Default,
    ByteStable,
    ssz_derive::Encode,
    ssz_derive::Decode,
)]
#[byte_stable(crate = "::flux_versioned_types::byte_stable")]
#[ssz(enum_behaviour = "tag")]
pub enum Compression {
    #[default]
    None = 0,
    Gzip = 1,
    Zstd = 2,
}

impl Compression {
    pub fn string(&self) -> String {
        match self {
            Compression::None => "none".into(),
            Compression::Gzip => "gzip".into(),
            Compression::Zstd => "zstd".into(),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Compression::None => "none",
            Compression::Gzip => "gzip",
            Compression::Zstd => "zstd",
        }
    }
}

impl std::fmt::Display for Compression {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", match self {
            Compression::None => "NONE",
            Compression::Gzip => "GZIP",
            Compression::Zstd => "ZSTD",
        })
    }
}

#[repr(u8)]
#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    TypeHash,
    ByteStable,
    ssz_derive::Encode,
    ssz_derive::Decode,
)]
#[byte_stable(crate = "::flux_versioned_types::byte_stable")]
#[ssz(enum_behaviour = "tag")]
pub enum GloasBidType {
    #[default]
    Trusted = 0,
    TrustlessFull = 1,
    TrustlessPartial = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BidTypeError {
    #[error("bid type not supported yet")]
    UnsupportedNative,
    #[error(
        "invalid x-bid-type header, expected one of: trusted, trustless-full, trustless-partial"
    )]
    Invalid,
}

impl GloasBidType {
    pub fn from_header_value(raw: &str) -> Result<Self, BidTypeError> {
        let value = raw.trim();
        if value.eq_ignore_ascii_case("trusted") {
            Ok(Self::Trusted)
        } else if value.eq_ignore_ascii_case("trustless-full") {
            Ok(Self::TrustlessFull)
        } else if value.eq_ignore_ascii_case("trustless-partial") {
            Ok(Self::TrustlessPartial)
        } else if value.eq_ignore_ascii_case("native") {
            Err(BidTypeError::UnsupportedNative)
        } else {
            Err(BidTypeError::Invalid)
        }
    }

    pub fn is_trustless(self) -> bool {
        matches!(self, Self::TrustlessFull | Self::TrustlessPartial)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trusted => "trusted",
            Self::TrustlessFull => "trustless-full",
            Self::TrustlessPartial => "trustless-partial",
        }
    }
}

impl Display for GloasBidType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// First message on a new TCP connection. SSZ-encoded.
/// Server validates the (api_key, builder_pubkey) pair against the key cache; on failure drops the
/// connection.
#[repr(C)]
#[derive(Debug, Clone, ssz_derive::Decode, ssz_derive::Encode)]
pub struct RegistrationMsg {
    pub api_key: [u8; 16], // UUID bytes
    pub builder_pubkey: alloy_rpc_types::beacon::BlsPublicKey,
}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("InvalidMergeType {0}")]
    InvalidMergeType(u8),
    #[error("InvalidBidType flags {0:#04x}")]
    InvalidBidType(u8),
    #[error("SubmissionTooShort")]
    SubmissionTooShort,
    #[error("DuplicateSequenceNumber {0}")]
    DuplicateSequenceNumber(u32),
}

#[derive(Debug, Clone)]
pub struct BidSubmission {
    pub header: BidSubmissionHeader,
    pub data: Bytes,
}

pub const BID_SUB_HEADER_SIZE: usize = 6;

/// Wire header for bid submission. Manually encoded as
/// `[4B BE seq_number][1B merge_type][1B flags]` (6 bytes total).
/// The sequence_number is used as a unique identifier of the submission on the client side per
/// slot. Unlike HTTP the api key is not sent, because it is validated on receipt of the
/// registration message.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BidSubmissionHeader {
    pub sequence_number: u32,
    pub merge_type: MergeType,
    pub flags: BidSubmissionFlags,
}

impl TryFrom<&[u8]> for BidSubmissionHeader {
    type Error = ParseError;

    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        if value.len() < BID_SUB_HEADER_SIZE {
            return Err(ParseError::SubmissionTooShort);
        }
        let sequence_number = u32::from_be_bytes(value[..4].try_into().unwrap());
        let merge_type =
            MergeType::try_from(value[4]).map_err(|_| ParseError::InvalidMergeType(value[4]))?;
        let flags = BidSubmissionFlags::from_bits_retain(value[5]);
        flags.bid_type()?;

        Ok(Self { sequence_number, merge_type, flags })
    }
}

impl BidSubmissionHeader {
    pub fn append_encoded(self, buffer: &mut Vec<u8>) {
        buffer.extend_from_slice(&self.sequence_number.to_be_bytes());
        buffer.push(self.merge_type as u8);
        buffer.push(self.flags.bits());
    }

    pub fn compression(&self) -> Compression {
        if self.flags.is_zstd_compressed() { Compression::Zstd } else { Compression::None }
    }
}

#[repr(transparent)]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize, TypeHash, ByteStable,
)]
#[byte_stable(crate = "::flux_versioned_types::byte_stable")]
pub struct BidSubmissionFlags(u8);

bitflags::bitflags! {
    impl BidSubmissionFlags : u8 {
        const IS_DEHYDRATED = 1 << 0;
        const WITH_ADJUSTMENTS = 1 << 1;
        const ZSTD_COMPRESSED = 1 << 2;
        const PESSIMISTIC = 1 << 3;
        const DEHYDRATED_V2 = 1 << 4;
        const MERGING_V2 = 1 << 5;
        const BID_TYPE_TRUSTLESS_FULL = 1 << 6;
        const BID_TYPE_TRUSTLESS_PARTIAL = 1 << 7;
    }
}

impl BidSubmissionFlags {
    pub fn is_dehydrated(&self) -> bool {
        self.contains(Self::IS_DEHYDRATED)
    }
    pub fn with_adjustments(&self) -> bool {
        self.contains(Self::WITH_ADJUSTMENTS)
    }
    pub fn is_zstd_compressed(&self) -> bool {
        self.contains(Self::ZSTD_COMPRESSED)
    }
    pub fn pessimistic(&self) -> bool {
        self.contains(Self::PESSIMISTIC)
    }
    pub fn dehydrated_v2(&self) -> bool {
        self.contains(Self::DEHYDRATED_V2)
    }

    pub fn merging_v2(&self) -> bool {
        self.contains(Self::MERGING_V2)
    }

    pub fn bid_type(&self) -> Result<GloasBidType, ParseError> {
        match (
            self.contains(Self::BID_TYPE_TRUSTLESS_FULL),
            self.contains(Self::BID_TYPE_TRUSTLESS_PARTIAL),
        ) {
            (false, false) => Ok(GloasBidType::Trusted),
            (true, false) => Ok(GloasBidType::TrustlessFull),
            (false, true) => Ok(GloasBidType::TrustlessPartial),
            (true, true) => Err(ParseError::InvalidBidType(self.bits())),
        }
    }

    pub fn set_bid_type(&mut self, bid_type: GloasBidType) {
        self.remove(Self::BID_TYPE_TRUSTLESS_FULL | Self::BID_TYPE_TRUSTLESS_PARTIAL);
        match bid_type {
            GloasBidType::Trusted => {}
            GloasBidType::TrustlessFull => self.insert(Self::BID_TYPE_TRUSTLESS_FULL),
            GloasBidType::TrustlessPartial => self.insert(Self::BID_TYPE_TRUSTLESS_PARTIAL),
        }
    }

    pub fn with_bid_type(mut self, bid_type: GloasBidType) -> Self {
        self.set_bid_type(bid_type);
        self
    }
}

#[repr(u8)]
#[derive(
    Default,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Deserialize,
    Serialize,
    Hash,
    TypeHash,
    ByteStable,
    ssz_derive::Encode,
    ssz_derive::Decode,
)]
#[byte_stable(crate = "::flux_versioned_types::byte_stable")]
#[ssz(enum_behaviour = "tag")]
pub enum Status {
    #[default]
    Okay = 0,
    InvalidRequest = 1,
    InternalError = 2,
    // client only
    ConnectionError = 255,
}

impl Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt::Debug::fmt(&self, f)
    }
}

impl Status {
    pub fn is_okay(&self) -> bool {
        *self == Status::Okay
    }
    pub fn is_err(&self) -> bool {
        !self.is_okay()
    }
}

/// SSZ-encoded server response sent back in a single frame.
#[repr(C)]
#[derive(Debug, Clone, ssz_derive::Encode, ssz_derive::Decode)]
pub struct BidSubmissionResponse {
    pub sequence_number: u32,
    pub request_id: [u8; 16], // UUID
    pub status: Status,
    pub error_msg: Vec<u8>,
}

impl Display for BidSubmissionResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let request_id = uuid::Uuid::from_bytes(self.request_id);
        let error_msg = std::str::from_utf8(&self.error_msg).unwrap_or("<invalid utf8>");
        write!(
            f,
            "BidSubmissionResponse {{ sequence_number: {}, request_id: \"{}\", status: {:?}, error_msg: \"{}\" }}",
            self.sequence_number, request_id, self.status, error_msg
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_bid_submission_header() {
        let base = BidSubmissionFlags::IS_DEHYDRATED |
            BidSubmissionFlags::WITH_ADJUSTMENTS |
            BidSubmissionFlags::ZSTD_COMPRESSED |
            BidSubmissionFlags::PESSIMISTIC |
            BidSubmissionFlags::DEHYDRATED_V2 |
            BidSubmissionFlags::MERGING_V2;
        for bid_type in
            [GloasBidType::Trusted, GloasBidType::TrustlessFull, GloasBidType::TrustlessPartial]
        {
            let header = BidSubmissionHeader {
                sequence_number: 1913,
                merge_type: MergeType::Mergeable,
                flags: base.with_bid_type(bid_type),
            };

            let mut buffer = Vec::new();
            header.append_encoded(&mut buffer);

            assert_eq!(buffer.len(), BID_SUB_HEADER_SIZE);

            let decoded =
                BidSubmissionHeader::try_from(buffer.as_slice()).expect("failed to decode header");

            assert_eq!(decoded, header);
            assert_eq!(decoded.flags.bid_type().unwrap(), bid_type);
        }
    }

    #[test]
    fn tcp_header_rejects_reserved_bid_type_bits() {
        let header = BidSubmissionHeader {
            sequence_number: 1,
            merge_type: MergeType::None,
            flags: BidSubmissionFlags::BID_TYPE_TRUSTLESS_FULL |
                BidSubmissionFlags::BID_TYPE_TRUSTLESS_PARTIAL,
        };
        let mut buffer = Vec::new();
        header.append_encoded(&mut buffer);

        assert!(matches!(
            BidSubmissionHeader::try_from(buffer.as_slice()),
            Err(ParseError::InvalidBidType(_))
        ));
    }

    #[test]
    fn gloas_bid_type_header_parsing() {
        assert_eq!(GloasBidType::from_header_value("trusted"), Ok(GloasBidType::Trusted));
        assert_eq!(
            GloasBidType::from_header_value("trustless-full"),
            Ok(GloasBidType::TrustlessFull)
        );
        assert_eq!(
            GloasBidType::from_header_value("trustless-partial"),
            Ok(GloasBidType::TrustlessPartial)
        );
        assert_eq!(GloasBidType::from_header_value("native"), Err(BidTypeError::UnsupportedNative));
        assert_eq!(GloasBidType::from_header_value("bogus"), Err(BidTypeError::Invalid));
        assert_eq!(GloasBidType::from_header_value(""), Err(BidTypeError::Invalid));
    }
}
