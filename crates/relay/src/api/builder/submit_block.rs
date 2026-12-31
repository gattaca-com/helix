use std::{sync::Arc, time::Duration};

use axum::{
    Extension,
    response::{IntoResponse, Response},
};
use flux::timing::{IngestionTime, Nanos};
use flux_utils::ArrayStr;
use helix_common::{
    self, RequestTimings, SubmissionTrace, api_provider::ApiProvider,
    metrics::SUB_CLIENT_TO_SERVER_LATENCY, utils::extract_request_id,
};
use helix_types::{BidTypeError, BlsPublicKeyBytes, GloasBidType};
use http::{HeaderMap, StatusCode};
use tokio::time::timeout;
use tracing::trace;

use super::api::BuilderApi;
use crate::{
    api::{Api, FutureBidSubmissionResult, HEADER_BID_TYPE, builder::error::BuilderApiError},
    auctioneer::{InternalBidSubmissionHeader, SubmissionRef},
    spine::messages::NewBidSubmission,
};

const HEADER_SEND_TS: &str = "x-send-ts";

impl<A: Api> BuilderApi<A> {
    /// Implements this API: <https://flashbots.github.io/relay-specs/#/Builder/submitBlock>
    #[tracing::instrument(skip_all,
        fields(
        id = tracing::field::Empty,
        slot = tracing::field::Empty,
        builder_pubkey = tracing::field::Empty,
        builder_id = tracing::field::Empty,
        block_hash = tracing::field::Empty,
    ))]
    pub async fn submit_block(
        Extension(api): Extension<Arc<BuilderApi<A>>>,
        Extension(timings): Extension<RequestTimings>,
        headers: HeaderMap,
        body: bytes::Bytes,
    ) -> Response {
        let id = extract_request_id(&headers);

        tracing::Span::current().record("id", tracing::field::display(id));

        trace!("start handler");

        let mut trace = SubmissionTrace::init_from_timings(timings);
        trace.metadata = api
            .api_provider
            .get_metadata(&headers)
            .map(|s| ArrayStr::from_str_truncate(&s))
            .unwrap_or_default();

        observe_client_to_server_latency(&headers, trace.receive_ns.0);

        let bid_type = match headers.get(HEADER_BID_TYPE) {
            None => GloasBidType::Trusted,
            Some(val) => match val.to_str() {
                Ok(s) => match GloasBidType::from_header_value(s) {
                    Ok(bt) => bt,
                    Err(err) => return BuilderApiError::InvalidBidType(err).into_response(),
                },
                Err(_) => {
                    return BuilderApiError::InvalidBidType(BidTypeError::Invalid).into_response();
                }
            },
        };

        let header = InternalBidSubmissionHeader::from_http_headers(id, headers, bid_type);

        let future_result_id = api.future_results.push(FutureBidSubmissionResult::new());

        let new_bid = NewBidSubmission {
            payload_offset: 0,
            header,
            submission_ref: SubmissionRef::http(future_result_id),
            trace,
            expected_pubkey: BlsPublicKeyBytes::default(),
            has_expected_pubkey: false,
            ..Default::default()
        };

        if let Err(e) = api.producer.produce_with_ingestion(
            new_bid,
            Some((body.len(), |buf: &mut [u8]| buf.copy_from_slice(&body))),
            IngestionTime::now(),
        ) {
            tracing::error!("failed to write the request payload: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }

        let Some(future) = api.future_results.get(future_result_id) else {
            tracing::error!("failed to find future response in the shared vec");
            return BuilderApiError::InternalError.into_response();
        };

        if let Ok(result) =
            timeout(Duration::from_secs(3), FutureBidSubmissionResult::wait(future)).await
        {
            if result.tcp_status.is_okay() {
                StatusCode::OK.into_response()
            } else {
                if result.should_report {
                    tracing::error!(err = result.error_msg.as_str());
                }
                (result.http_status(), result.error_msg.to_string()).into_response()
            }
        } else {
            tracing::error!("timeout while waiting for bid submission processing response");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn observe_client_to_server_latency(headers: &HeaderMap, receive_ns: u64) {
    if let Some(send_ts) = headers.get(HEADER_SEND_TS) &&
        let Some(send_ts) = send_ts.to_str().ok().and_then(Nanos::from_rfc3339)
    {
        SUB_CLIENT_TO_SERVER_LATENCY
            .with_label_values(&["http"])
            .observe((receive_ns.saturating_sub(send_ts.0) / 1000) as f64);
    }
}
