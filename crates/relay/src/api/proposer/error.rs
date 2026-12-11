use axum::{
    self,
    response::{IntoResponse, Response},
};
use helix_common::{beacon::BeaconClientError, local_cache::AuctioneerError};
use helix_database::error::DatabaseError;
use helix_types::{BlsPublicKeyBytes, SigError, Slot, SszError};
use hyper::StatusCode;
use ssz::DecodeError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProposerApiError {
    #[error("hyper error: {0}")]
    HyperError(#[from] hyper::Error),

    #[error("axum error: {0}")]
    AxumError(#[from] axum::Error),

    #[error("ToStrError: {0}")]
    ToStrError(#[from] hyper::header::ToStrError),

    #[error("no bid prepared for request")]
    NoBidPrepared,

    #[error("not the expected proposer index. expected {expected}, got {actual}")]
    UnexpectedProposerIndex { expected: u64, actual: u64 },

    #[error("bid requested for slot {actual}, the relay is bidding for {expected}")]
    BidRequestSlotMismatch { expected: u64, actual: u64 },

    #[error("bid requested by {actual}, the proposer for the slot is {expected}")]
    UnexpectedProposerPubkey { expected: BlsPublicKeyBytes, actual: BlsPublicKeyBytes },

    #[error("no validators could be registered")]
    NoValidatorsCouldBeRegistered,

    #[error("data for an unexpected fork was provided")]
    InvalidFork,

    #[error("serde decode error: {0}")]
    SerdeDecodeError(#[from] serde_json::Error),

    #[error("invalid api key")]
    InvalidApiKey,

    #[error("stream not admitted")]
    StreamNotAdmitted,

    #[error("proposer not registered")]
    ProposerNotRegistered,

    #[error("timestamp too early. {timestamp} < {min_timestamp}")]
    TimestampTooEarly { timestamp: u64, min_timestamp: u64 },

    #[error("timestamp too far in the future. {timestamp} > {max_timestamp}")]
    TimestampTooFarInTheFuture { timestamp: u64, max_timestamp: u64 },

    #[error("request for wrong slot. request slot: {request_slot}, bid slot: {bid_slot}")]
    RequestWrongSlot { request_slot: u64, bid_slot: u64 },

    #[error("slot is too new")]
    SlotTooNew,

    #[error("getHeader sent too late. ms into slot: {ms_into_slot}, cutoff: {cutoff}")]
    GetHeaderRequestTooLate { ms_into_slot: u64, cutoff: u64 },

    #[error("sent too late into slot. cutoff: {cutoff}, request time into slot: {request_time}")]
    GetPayloadRequestTooLate { cutoff: u64, request_time: u64 },

    #[error("no execution payload for this request")]
    NoExecutionPayloadFound,

    #[error("beacon-block and payload header mismatch")]
    BlindedBlockAndPayloadHeaderMismatch,

    #[error("unsupported beacon chain version")]
    UnsupportedBeaconChainVersion,

    #[error("beacon client error: {0}")]
    BeaconClientError(#[from] BeaconClientError),

    #[error("database error: {0}")]
    DatabaseError(#[from] DatabaseError),

    #[error("auctioneer error: {0}")]
    AuctioneerError(#[from] AuctioneerError),

    #[error("empty request")]
    EmptyRequest,

    #[error("internal server error")]
    InternalServerError,

    /// A duplicate get_payload answered with its primary request's error.
    #[error("{message}")]
    PrimaryRequestFailed { status: StatusCode, message: String },

    #[error("service unavailable")]
    ServiceUnavailableError,

    #[error("number of blinded blobs does not match blobs bundle length")]
    BlindedBlobsBundleLengthMismatch,

    #[error("internal slot: {internal_slot} does not match slot duty slot: {slot_duty_slot}")]
    InternalSlotMismatchesWithSlotDuty { internal_slot: Slot, slot_duty_slot: Slot },

    #[error(
        "internal slot: {internal_slot} does not match blinded block slot: {blinded_block_slot}"
    )]
    InvalidBlindedBlockSlot { internal_slot: Slot, blinded_block_slot: Slot },

    #[error("blob kzg commitments mismatch in blinded block and payload")]
    BlobKzgCommitmentsMismatch,

    #[error("execution requests mismatch in blinded block and bid")]
    ExecutionRequestsMismatch,

    #[error("ssz error: {0:?}")]
    SszError(SszError),

    #[error(transparent)]
    SigError(#[from] SigError),

    #[error("already delivering payload")]
    DeliveringPayload,

    #[error("duplicate payload request")]
    GetPayloadAlreadyReceived,

    #[error("request for past slot. request slot: {request_slot}, head slot: {head_slot}")]
    RequestForPastSlot { request_slot: Slot, head_slot: Slot },

    #[error("{0}")]
    InvalidGetHeader(&'static str),

    #[error("SszDecodeError {0:?}")]
    SszDecodeError(DecodeError),

    // Gloas (ePBS) builder-API additions, per
    // https://github.com/ethereum/builder-specs/blob/main/specs/gloas/builder.md.
    #[error("invalid SignedBuilderRequestAuth: signature verification failed")]
    InvalidRequestAuthSignature,

    #[error(
        "invalid SignedBuilderRequestAuth: auth.message.slot ({auth_slot}) does not match the request slot ({request_slot})"
    )]
    RequestAuthSlotMismatch { auth_slot: u64, request_slot: u64 },

    #[error("invalid request: Date-Milliseconds and X-Timeout-Ms headers are required")]
    MissingTimingHeaders,
    #[error(
        "invalid SignedBuilderRequestAuth: auth.message.data does not match the value agreed with this builder"
    )]
    RequestAuthDataMismatch,

    #[error("the block is not signed by its slot's scheduled proposer")]
    InvalidProposerSignature,

    // Delegated request auth, an extension to builder-specs
    #[error("invalid SignedBuilderRequestAuth: {0}")]
    InvalidDelegatedRequestAuth(&'static str),

    #[error("invalid SignedBuilderRequestAuth: delegate signature verification failed")]
    InvalidDelegatedRequestAuthSignature,

    // Gloas execution payload bid stream
    #[error("invalid SignedBuilderRequestAuth: X-Request-Auth header {0}")]
    InvalidRequestAuthHeader(&'static str),

    #[error("bid unchanged")]
    BidUnchanged,
}

impl ProposerApiError {
    /// Whether a failure to process a *gossiped* payload deserves an error log. The gossip
    /// path races the relay that served the request, so these outcomes are expected.
    pub fn should_report_gossiped(&self) -> bool {
        !matches!(
            self,
            Self::RequestForPastSlot { .. } |
                Self::NoExecutionPayloadFound |
                Self::ProposerNotRegistered |
                Self::GetPayloadRequestTooLate { .. } |
                Self::GetPayloadAlreadyReceived |
                Self::DeliveringPayload
        )
    }
}

impl From<DecodeError> for ProposerApiError {
    fn from(value: DecodeError) -> Self {
        Self::SszDecodeError(value)
    }
}

impl ProposerApiError {
    pub fn status_code(&self) -> StatusCode {
        match self {
            ProposerApiError::NoBidPrepared |
            ProposerApiError::GetHeaderRequestTooLate { .. } |
            ProposerApiError::BidUnchanged => StatusCode::NO_CONTENT,

            ProposerApiError::HyperError(_) |
            ProposerApiError::AxumError(_) |
            ProposerApiError::ToStrError(_) |
            ProposerApiError::UnexpectedProposerIndex { .. } |
            ProposerApiError::BidRequestSlotMismatch { .. } |
            ProposerApiError::UnexpectedProposerPubkey { .. } |
            ProposerApiError::NoValidatorsCouldBeRegistered |
            ProposerApiError::InvalidFork |
            ProposerApiError::SerdeDecodeError(_) |
            ProposerApiError::ProposerNotRegistered |
            ProposerApiError::TimestampTooEarly { .. } |
            ProposerApiError::TimestampTooFarInTheFuture { .. } |
            ProposerApiError::RequestWrongSlot { .. } |
            ProposerApiError::SlotTooNew |
            ProposerApiError::GetPayloadRequestTooLate { .. } |
            ProposerApiError::BlindedBlockAndPayloadHeaderMismatch |
            ProposerApiError::UnsupportedBeaconChainVersion |
            ProposerApiError::BeaconClientError(_) |
            ProposerApiError::DatabaseError(_) |
            ProposerApiError::AuctioneerError(_) |
            ProposerApiError::EmptyRequest |
            ProposerApiError::BlindedBlobsBundleLengthMismatch |
            ProposerApiError::InternalSlotMismatchesWithSlotDuty { .. } |
            ProposerApiError::InvalidBlindedBlockSlot { .. } |
            ProposerApiError::BlobKzgCommitmentsMismatch |
            ProposerApiError::ExecutionRequestsMismatch |
            ProposerApiError::SszError(_) |
            ProposerApiError::SszDecodeError(_) |
            ProposerApiError::SigError(_) |
            ProposerApiError::DeliveringPayload |
            ProposerApiError::GetPayloadAlreadyReceived |
            ProposerApiError::RequestForPastSlot { .. } |
            ProposerApiError::RequestAuthSlotMismatch { .. } |
            ProposerApiError::MissingTimingHeaders |
            ProposerApiError::RequestAuthDataMismatch |
            ProposerApiError::InvalidDelegatedRequestAuth(_) |
            ProposerApiError::InvalidRequestAuthHeader(_) |
            ProposerApiError::InvalidProposerSignature => StatusCode::BAD_REQUEST,

            // All authentication failures, kept indistinguishable by status
            ProposerApiError::InvalidApiKey |
            ProposerApiError::StreamNotAdmitted |
            ProposerApiError::InvalidRequestAuthSignature |
            ProposerApiError::InvalidDelegatedRequestAuthSignature => StatusCode::UNAUTHORIZED,

            ProposerApiError::InternalServerError | ProposerApiError::NoExecutionPayloadFound => {
                StatusCode::INTERNAL_SERVER_ERROR
            }

            ProposerApiError::ServiceUnavailableError => StatusCode::SERVICE_UNAVAILABLE,

            ProposerApiError::PrimaryRequestFailed { status, .. } => *status,

            ProposerApiError::InvalidGetHeader(_) => StatusCode::UNAUTHORIZED,
        }
    }
}

impl IntoResponse for ProposerApiError {
    fn into_response(self) -> Response {
        let code = self.status_code();

        // A 204 carries no body, and no content-type either. Attaching the message
        // leaves the response malformed, and clients then report it as whatever
        // their stack makes of it.
        if code == StatusCode::NO_CONTENT {
            return code.into_response();
        }

        (code, self.to_string()).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A gossiped payload that another relay already served must not log as an error.
    #[test]
    fn gossiped_payload_races_are_not_reported() {
        assert!(!ProposerApiError::NoExecutionPayloadFound.should_report_gossiped());
        assert!(
            !ProposerApiError::RequestForPastSlot {
                request_slot: Slot::new(1),
                head_slot: Slot::new(2)
            }
            .should_report_gossiped()
        );
        assert!(ProposerApiError::InternalServerError.should_report_gossiped());
    }
}

#[cfg(test)]
mod response_shape_tests {
    use axum::body::to_bytes;

    use super::*;

    /// RFC 9110: a 204 carries no body, and therefore no content-type. Sending one
    /// leaves the response malformed, and what a client reports it as is then
    /// anyone's guess.
    #[tokio::test]
    async fn no_bid_is_an_empty_204() {
        let response = ProposerApiError::NoBidPrepared.into_response();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response.headers().get(http::header::CONTENT_TYPE),
            None,
            "a 204 must not declare a content type",
        );
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty(), "a 204 must not carry a body, got: {body:?}");
    }

    /// Errors that do carry an explanation keep it.
    #[tokio::test]
    async fn an_error_status_keeps_its_message() {
        let response = ProposerApiError::InvalidFork.into_response();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(!body.is_empty());
    }
}
