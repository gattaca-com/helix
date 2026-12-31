use std::str::FromStr;

use alloy_primitives::Address;
use helix_types::GloasBidType;
use http::HeaderMap;

pub mod builder_api;
pub mod data_api;
pub mod proposer_api;

/// Controls how execution-layer payment is verified by the block simulator.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PaymentCheck {
    /// Trusted / pre-Gloas bid: verify payment to `message.proposer_fee_recipient`.
    #[default]
    Proposer,
    /// `trustless-full`: verify payment to the relay's configured payment wallet.
    Recipient(Address),
    /// `trustless-partial`: no in-payload payment; skip payment verification.
    Skip,
}

impl PaymentCheck {
    pub fn bid_type(self) -> GloasBidType {
        match self {
            Self::Proposer => GloasBidType::Trusted,
            Self::Recipient(_) => GloasBidType::TrustlessFull,
            Self::Skip => GloasBidType::TrustlessPartial,
        }
    }

    pub fn from_headers(headers: &HeaderMap) -> Result<Self, &'static str> {
        let skip = match headers.get(HEADER_SIM_SKIP_PAYMENT).map(|v| v.to_str()) {
            None | Some(Ok("false")) => false,
            Some(Ok("true")) => true,
            _ => return Err("invalid x-skip-payment header"),
        };
        let recipient = headers
            .get(HEADER_SIM_PAYMENT_RECIPIENT)
            .map(|v| {
                v.to_str()
                    .ok()
                    .and_then(|s| Address::from_str(s).ok())
                    .ok_or("invalid x-payment-recipient header")
            })
            .transpose()?;
        match (skip, recipient) {
            (true, Some(_)) => Err("conflicting payment validation headers"),
            (true, None) => Ok(Self::Skip),
            (false, Some(addr)) => Ok(Self::Recipient(addr)),
            (false, None) => Ok(Self::Proposer),
        }
    }
}

pub const PATH_BUILDER_API: &str = "/relay/v1/builder";
pub const PATH_BUILDER_API_V2: &str = "/relay/v2/builder";
pub const PATH_ULTRASOUND_BUILDER_API: &str = "/ultrasound/v1/builder";
pub const PATH_GET_VALIDATORS: &str = "/validators";
pub const PATH_SUBMIT_BLOCK: &str = "/blocks";
pub const PATH_SUBMIT_HEADER: &str = "/headers";
pub const PATH_GET_TOP_BID: &str = "/top_bid";
pub const PATH_GET_INCLUSION_LIST: &str = "/inclusion_list/{slot}/{parent_hash}/{pub_key}";
pub const PATH_BID_CAPS: &str = "/bid_caps";
pub const PATH_DATA_ADJUSTMENTS: &str = "/adjustments";
pub const PATH_MERGED_BLOCKS: &str = "/merged_blocks";
pub const PATH_MERGED_TXS: &str = "/merged_txs";

/// Auth token, a uuid. Registered by the proposer, then required to open a
/// header stream for it.
pub const HEADER_API_KEY: &str = "x-api-key";
/// How long the client gives us to answer, from `HEADER_START_TIME_UNIX_MS`
pub const HEADER_TIMEOUT_MS: &str = "x-timeout-ms";
/// Proxy chain, the last hop is the client as seen by our load balancer
pub const HEADER_FORWARDED_FOR: &str = "x-forwarded-for";
/// When the client started the request, unix millis
pub const HEADER_START_TIME_UNIX_MS: &str = "date-milliseconds";
/// Standard padded base64 of the ssz `SignedBuilderRequestAuth`, for a request with no body
pub const HEADER_REQUEST_AUTH: &str = "x-request-auth";
/// Gloas bid type selector (`trusted`, `trustless-full`, `trustless-partial`).
pub const HEADER_BID_TYPE: &str = "x-bid-type";
/// Internal relay -> SSZ simulator override for the EL payment recipient (`trustless-full`).
pub const HEADER_SIM_PAYMENT_RECIPIENT: &str = "x-payment-recipient";
/// Internal relay -> SSZ simulator flag to skip EL payment verification (`trustless-partial`).
pub const HEADER_SIM_SKIP_PAYMENT: &str = "x-skip-payment";

pub const PATH_PROPOSER_API: &str = "/eth/v1/builder";
pub const PATH_PROPOSER_API_V2: &str = "/eth/v2/builder";

pub const PATH_STATUS: &str = "/status";
pub const PATH_REGISTER_VALIDATORS: &str = "/validators";
pub const PATH_GET_HEADER: &str = "/header/{slot}/{parent_hash}/{pubkey}";
pub const PATH_HEADER_STREAM: &str = "/header_stream/{slot}/{parent_hash}/{pubkey}";
pub const PATH_GET_PAYLOAD: &str = "/blinded_blocks";

// Gloas (ePBS) builder-API additions, per
// https://github.com/ethereum/builder-specs/blob/main/specs/gloas/builder.md.
pub const PATH_GET_EXECUTION_PAYLOAD_BID: &str =
    "/execution_payload_bid/{slot}/{parent_hash}/{parent_root}/{proposer_pubkey}";
pub const PATH_EXECUTION_PAYLOAD_BID_STREAM: &str =
    "/execution_payload_bid_stream/{slot}/{parent_hash}/{parent_root}/{proposer_pubkey}";
pub const PATH_SUBMIT_BUILDER_PREFERENCES: &str = "/builder_preferences/{proposer_pubkey}";
pub const PATH_SUBMIT_SIGNED_BEACON_BLOCK: &str = "/beacon_blocks";
/// Marks a delegated request auth: its data is an accepted value, this marker, the delegate
/// pubkey and the proposer's signature
pub const REQUEST_AUTH_DELEGATE: &str = "?delegate=";

pub const PATH_DATA_API: &str = "/relay/v1/data";
pub const PATH_DATA_API_V2: &str = "/relay/v2/data";

pub const PATH_PROPOSER_PAYLOAD_DELIVERED: &str = "/bidtraces/proposer_payload_delivered";
pub const PATH_PROPOSER_HEADER_DELIVERED: &str = "/bidtraces/proposer_header_delivered";
pub const PATH_BUILDER_BIDS_RECEIVED: &str = "/bidtraces/builder_blocks_received";
pub const PATH_VALIDATOR_REGISTRATION: &str = "/validator_registration";

pub const PATH_RELAY_NETWORK: &str = "/relay/v1/network";

pub const PATH_PROMOTE_BUILDER: &str = "/promote";

pub const PATH_BLACKLIST: &str = "/blacklist";
