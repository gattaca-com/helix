use std::{
    sync::{Arc, LazyLock, Mutex, atomic::AtomicBool},
    time::Duration,
};

use axum::{
    Extension, Router,
    error_handling::HandleErrorLayer,
    extract::DefaultBodyLimit,
    http::StatusCode,
    middleware,
    routing::{any, get, post},
};
use helix_common::{Route, RouterConfig, utils::extract_request_id};
use hyper::{
    HeaderMap, Uri,
    header::{CONTENT_LENGTH, HeaderName},
};
use rustc_hash::FxHashMap;
use tower::{BoxError, ServiceBuilder, timeout::TimeoutLayer};
use tower_governor::{
    GovernorLayer, governor::GovernorConfigBuilder, key_extractor::SmartIpKeyExtractor,
};
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tracing::{debug, info, warn};

use crate::{
    api::{
        Api, BidsCache, BidsCacheV2, DataApi, DeliveredPayloadsCache, DeliveredPayloadsCacheV2,
        blacklist::{BlacklistCache, get_blacklist},
        builder::api::BuilderApi,
        middleware::body_limit_middleware,
        proposer::{self, ProposerApi},
        service::API_REQUEST_TIMEOUT,
    },
    network::api::RelayNetworkApi,
};

/// Source address and route.
type TimeoutKey = (Box<str>, Box<str>);
type TimeoutCounts = FxHashMap<TimeoutKey, u64>;

/// Request timeouts, counted per source address and route instead of logged one by one:
/// a single slow submitter used to be 250k warnings a day.
static REQUEST_TIMEOUTS: LazyLock<Mutex<TimeoutCounts>> =
    LazyLock::new(|| Mutex::new(TimeoutCounts::default()));

/// Caps the map so an unknown set of source addresses cannot grow it without bound.
const MAX_TIMEOUT_KEYS: usize = 1024;

const TIMEOUT_REPORT_SECS: u64 = 60;

fn record_timeout(counts: &mut TimeoutCounts, source_ip: &str, uri: &str) {
    let key = (Box::from(source_ip), Box::from(uri));
    if counts.len() >= MAX_TIMEOUT_KEYS && !counts.contains_key(&key) {
        *counts.entry((Box::from("other"), Box::from(uri))).or_default() += 1;
        return;
    }
    *counts.entry(key).or_default() += 1;
}

pub(crate) fn count_request_timeout(source_ip: &str, uri: &str) {
    let mut counts = REQUEST_TIMEOUTS.lock().unwrap_or_else(|e| e.into_inner());
    record_timeout(&mut counts, source_ip, uri);
}

/// Total, and the worst sources first as `<ip> <uri>=<count>`.
fn timeout_report(counts: TimeoutCounts) -> (u64, Vec<String>) {
    let total: u64 = counts.values().sum();
    let mut by_source: Vec<(TimeoutKey, u64)> = counts.into_iter().collect();
    by_source.sort_unstable_by_key(|((ip, uri), count)| {
        (std::cmp::Reverse(*count), ip.clone(), uri.clone())
    });
    let by_source =
        by_source.iter().take(10).map(|((ip, uri), count)| format!("{ip} {uri}={count}")).collect();
    (total, by_source)
}

/// Logs one line for the whole window, then starts the next one.
fn report_request_timeouts() {
    let counts = {
        let mut counts = REQUEST_TIMEOUTS.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *counts)
    };
    if counts.is_empty() {
        return;
    }

    let (total, by_source) = timeout_report(counts);
    warn!(total, window_secs = TIMEOUT_REPORT_SECS, ?by_source, "requests timed out");
}

#[derive(Clone)]
pub struct Terminating(pub Arc<AtomicBool>);
#[derive(Clone)]
pub struct KnownValidatorsLoaded(pub Arc<AtomicBool>);

/// The relay sits behind a load balancer, so the socket peer is the balancer;
/// this header carries the actual caller.
const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");

pub fn build_router<A: Api>(
    router_config: &mut RouterConfig,
    builder_api: Arc<BuilderApi<A>>,
    proposer_api: Arc<ProposerApi<A>>,
    data_api: Arc<DataApi<A::ApiProvider>>,
    relay_network_api: RelayNetworkApi,
    bids_cache: BidsCache,
    bids_cache_v2: BidsCacheV2,
    delivered_payloads_cache: DeliveredPayloadsCache,
    delivered_payloads_cache_v2: DeliveredPayloadsCacheV2,
    blacklist_cache: Arc<BlacklistCache>,
    known_validators_loaded: Arc<AtomicBool>,
    terminating: Arc<AtomicBool>,
) -> Router {
    router_config.resolve_condensed_routes();

    // Enable RelayNetwork route if RelayNetwork is enabled in config
    if relay_network_api.is_enabled() {
        router_config.enable_relay_network();
    }

    let mut router = Router::new();
    let mut limiters = Vec::new();

    for route_info in router_config.enabled_routes.iter() {
        let method = match route_info.route {
            Route::GetValidators => get(BuilderApi::<A>::get_validators),
            Route::SubmitBlock => post(BuilderApi::<A>::submit_block),
            Route::GetTopBid => get(BuilderApi::<A>::get_top_bid),
            Route::GetTopBidV2 => get(BuilderApi::<A>::get_top_bid_v2),
            Route::PromoteBuilder => get(BuilderApi::<A>::promote_builder),
            Route::BidCaps | Route::UltrasoundBidCaps => get(BuilderApi::<A>::get_bid_caps),
            Route::Status => get(proposer::status),
            Route::RegisterValidators => post(ProposerApi::<A>::register_validators),
            Route::GetHeader => get(ProposerApi::<A>::get_header),
            Route::HeaderStream => get(ProposerApi::<A>::header_stream),
            Route::GetPayload => post(ProposerApi::<A>::get_payload),
            Route::GetPayloadV2 => post(ProposerApi::<A>::get_payload_v2),
            Route::GetExecutionPayloadBid => post(ProposerApi::<A>::get_execution_payload_bid),
            Route::ExecutionPayloadBidStream => get(ProposerApi::<A>::execution_payload_bid_stream),
            Route::SubmitBuilderPreferences => post(ProposerApi::<A>::submit_builder_preferences),
            Route::SubmitSignedBeaconBlock => post(ProposerApi::<A>::submit_signed_beacon_block),
            Route::ProposerPayloadDelivered => {
                get(DataApi::<A::ApiProvider>::proposer_payload_delivered)
            }
            Route::ProposerPayloadDeliveredV2 => {
                get(DataApi::<A::ApiProvider>::proposer_payload_delivered_v2)
            }
            Route::ProposerHeaderDelivered => {
                get(DataApi::<A::ApiProvider>::proposer_header_delivered)
            }
            Route::BuilderBidsReceived => get(DataApi::<A::ApiProvider>::builder_bids_received),
            Route::BuilderBidsReceivedV2 => {
                get(DataApi::<A::ApiProvider>::builder_bids_received_v2)
            }
            Route::ValidatorRegistration => get(DataApi::<A::ApiProvider>::validator_registration),
            Route::GetInclusionList => get(BuilderApi::<A>::get_inclusion_list),
            Route::DataAdjustments => get(DataApi::<A::ApiProvider>::data_adjustments),
            Route::MergedBlocks => get(DataApi::<A::ApiProvider>::merged_blocks),
            Route::MergedTxs => get(DataApi::<A::ApiProvider>::merged_txs),
            Route::RelayNetwork => any(RelayNetworkApi::connect),
            Route::Blacklist => get(get_blacklist),
            Route::All | Route::BuilderApi | Route::ProposerApi | Route::DataApi => {
                panic!(
                    "Route not implemented: {:?}, please add handling if there are new routes or resolve condensed routes before!",
                    route_info.route
                );
            }
        };

        let maybe_limited = if let Some(rate_limit) = route_info.rate_limit.as_ref() {
            let config = Arc::new(
                GovernorConfigBuilder::default()
                    .per_millisecond(rate_limit.replenish_ms)
                    .burst_size(rate_limit.burst_size)
                    .key_extractor(SmartIpKeyExtractor)
                    .finish()
                    .unwrap(),
            );

            let governor_limiter = config.limiter().clone();
            limiters.push((governor_limiter, route_info.route.path()));

            method.layer(GovernorLayer { config })
        } else {
            method
        };

        router = router.route(&route_info.route.path(), maybe_limited);
    }

    // periodically prune rate limits and report request timeouts
    std::thread::spawn(move || {
        let interval = Duration::from_secs(TIMEOUT_REPORT_SECS);
        loop {
            std::thread::sleep(interval);
            for (limiter, route) in limiters.iter() {
                info!(size = limiters.len(), %route, "pruning rate limits");
                limiter.retain_recent();
            }
            report_request_timeouts();
        }
    });

    // middleware
    router = router.layer(
        ServiceBuilder::new()
            .layer(DefaultBodyLimit::disable())
            .layer(middleware::from_fn(body_limit_middleware)) // body size
            .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid)) // request ids
            .layer(PropagateRequestIdLayer::x_request_id()) // propagate request id
            .layer(HandleErrorLayer::new(|uri: Uri, headers: HeaderMap, e: BoxError| async move {
                let request_id = extract_request_id(&headers);
                // The builder pubkey isn't knowable here: it lives in the signed body,
                // which the bid decoder tile parses, and a timeout means the body was
                // never read. Body size and source address are what identify the
                // caller at this layer. Not the API key -- it's a credential.
                let header =
                    |name| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("unknown");
                let source_ip = header(X_FORWARDED_FOR);
                count_request_timeout(source_ip, uri.path());
                debug!(
                    uri = %uri.path(),
                    %request_id,
                    content_length = header(CONTENT_LENGTH),
                    source_ip,
                    "request timed out {:?}",
                    e
                );
                StatusCode::REQUEST_TIMEOUT
            })) // timeout
            .layer(TimeoutLayer::new(API_REQUEST_TIMEOUT)),
    );

    // extensions
    router = router
        .layer(Extension(builder_api))
        .layer(Extension(proposer_api))
        .layer(Extension(data_api))
        .layer(Extension(relay_network_api))
        .layer(Extension(bids_cache))
        .layer(Extension(bids_cache_v2))
        .layer(Extension(delivered_payloads_cache))
        .layer(Extension(delivered_payloads_cache_v2))
        .layer(Extension(blacklist_cache))
        .layer(Extension(KnownValidatorsLoaded(known_validators_loaded)))
        .layer(Extension(Terminating(terminating)));

    router
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Timeouts must aggregate per source and route, worst first.
    #[test]
    fn timeouts_aggregate_per_source() {
        let mut counts = TimeoutCounts::default();
        record_timeout(&mut counts, "1.1.1.1", "/blocks");
        record_timeout(&mut counts, "1.1.1.1", "/blocks");
        record_timeout(&mut counts, "2.2.2.2", "/blocks");

        let (total, by_source) = timeout_report(counts);

        assert_eq!(total, 3);
        assert_eq!(by_source, vec!["1.1.1.1 /blocks=2", "2.2.2.2 /blocks=1"]);
    }

    /// An unknown set of source addresses must not grow the map without bound.
    #[test]
    fn timeouts_from_unknown_sources_are_capped() {
        let mut counts = TimeoutCounts::default();
        for i in 0..MAX_TIMEOUT_KEYS + 10 {
            record_timeout(&mut counts, &format!("10.0.0.{i}"), "/blocks");
        }

        assert_eq!(counts.len(), MAX_TIMEOUT_KEYS + 1);
        assert_eq!(counts.get(&(Box::from("other"), Box::from("/blocks"))), Some(&10));
    }
}
