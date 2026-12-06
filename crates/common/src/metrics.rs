// prometheus's register_* macros expand to std HashMap label maps
#![allow(clippy::disallowed_types)]

use std::{net::SocketAddr, time::Duration};

use axum::{
    body::Body,
    http::{StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
    routing::get,
};
use eyre::bail;
use lazy_static::lazy_static;
use prometheus::{
    Encoder, Gauge, GaugeVec, HistogramTimer, HistogramVec, IntCounterVec, IntGauge, Opts,
    Registry, TextEncoder, exponential_buckets, linear_buckets, register_gauge_vec_with_registry,
    register_gauge_with_registry, register_histogram_vec_with_registry,
    register_histogram_with_registry, register_int_counter_vec_with_registry,
    register_int_counter_with_registry, register_int_gauge_with_registry,
};
pub use prometheus::{Histogram, IntCounter};
use tokio::net::TcpListener;
use tracing::{error, info};

use crate::RelayConfig;

pub async fn start_metrics_server(config: &RelayConfig) {
    let port =
        std::env::var("METRICS_PORT").map(|s| s.parse().expect("invalid port")).unwrap_or(9500);
    tokio::spawn(MetricsProvider::new(port).run());

    let opts = Opts::new("info", "Relay info")
        .const_label("version", env!("CARGO_PKG_VERSION"))
        .const_label("commit", env!("GIT_HASH"))
        .const_label("branch", env!("GIT_BRANCH"))
        .const_label("built_at", env!("BUILT_AT"))
        .const_label("region", config.postgres.region_name.to_string());

    let info = IntGauge::with_opts(opts).unwrap();
    info.set(1);

    RELAY_METRICS_REGISTRY.register(Box::new(info)).unwrap();
}

pub struct MetricsProvider {
    port: u16,
}

impl MetricsProvider {
    pub fn new(port: u16) -> Self {
        MetricsProvider { port }
    }

    pub async fn run(self) -> eyre::Result<()> {
        info!("starting metrics server on port {}", self.port);

        let router = axum::Router::new()
            .route("/metrics", get(handle_metrics))
            .route("/status", get(|| async { StatusCode::OK }));
        let address = SocketAddr::from(([0, 0, 0, 0], self.port));
        let listener = TcpListener::bind(&address).await?;

        axum::serve(listener, router).await?;

        bail!("metrics server stopped");
    }
}

async fn handle_metrics() -> Response {
    match prepare_metrics() {
        Ok(response) => response,
        Err(err) => {
            error!(?err, "failed to prepare metrics");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn prepare_metrics() -> Result<Response, MetricsError> {
    let metrics = RELAY_METRICS_REGISTRY.gather();
    let encoder = TextEncoder::new();
    let s = encoder.encode_to_string(&metrics)?;

    Response::builder()
        .status(200)
        .header(CONTENT_TYPE, encoder.format_type())
        .body(Body::from(s))
        .map_err(MetricsError::FailedBody)
}

#[derive(Debug, thiserror::Error)]
enum MetricsError {
    #[error("failed encoding metrics {0}")]
    FailedEncoding(#[from] prometheus::Error),

    #[error("failed encoding body {0}")]
    FailedBody(#[from] axum::http::Error),
}

lazy_static! {
    pub static ref RELAY_METRICS_REGISTRY: Registry =
        Registry::new_custom(Some("helix".to_string()), None).unwrap();

    //////////////// API ////////////////

    /// Count for status codes by endpoint
    static ref REQUEST_STATUS: IntCounterVec =
        register_int_counter_vec_with_registry!(
        "request_status_total",
        "Count of status codes",
        &["endpoint", "http_status_code"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    /// Client side timeouts by endpoint
    static ref REQUEST_TIMEOUT: IntCounterVec =
        register_int_counter_vec_with_registry!(
        "request_timeout_total",
        "Count of timeouts",
        &["endpoint"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    /// Duration of request in seconds
    static ref REQUEST_LATENCY: HistogramVec = register_histogram_vec_with_registry!(
        "request_latency_secs",
        "Latency of requests",
        &["endpoint"],
        vec![0.0005, 0.001, 0.0025, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 50.0],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();


     /// Time spent while reading body in seconds
     static ref REQUEST_READ_BODY_LATENCY: HistogramVec = register_histogram_vec_with_registry!(
        "request_body_latency_secs",
        "Time spent reading body in seconds",
        &["endpoint", "step"],
        vec![0.00005, 0.0001, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 50.0],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    /// Pending requests
    static ref REQUEST_PENDING: GaugeVec = register_gauge_vec_with_registry!(
        "request_pending",
        "Pending requests",
        &["endpoint"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    /// Request size in bytes
    static ref REQUEST_SIZE: HistogramVec = register_histogram_vec_with_registry!(
        "request_size_bytes",
        "Size of requests in bytes",
        &["endpoint"],
        exponential_buckets(1000.0, 4.0, 12).unwrap(),
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    //////////////// REGISTRATION ////////////////
    pub static ref REGISTRATIONS_TO_CHECK_COUNT: IntCounter = register_int_counter_with_registry!(
        "registrations_to_check_count",
        "Count of registrations to check",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref REGISTRATIONS_UNKNOWN: IntCounter = register_int_counter_with_registry!(
        "registrations_unknown_count",
        "Count of unknown registrations",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();


    pub static ref REGISTRATIONS_SKIPPED: IntCounter = register_int_counter_with_registry!(
        "registrations_skipped_count",
        "Count of registrations skipped",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref REGISTRATIONS_INVALID: IntCounter = register_int_counter_with_registry!(
        "registrations_invalid_count",
        "Count of invalid registrations",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref DUTIES_FETCH: IntCounterVec = register_int_counter_vec_with_registry!(
        "duties_fetch_total",
        "Count of proposer duties fetches by outcome",
        &["status"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref DUTIES_AGE_SECONDS: Gauge = register_gauge_with_registry!(
        "duties_age_seconds",
        "Seconds since the last successful proposer duties fetch",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref DUTIES_LOOKAHEAD_SLOTS: Gauge = register_gauge_with_registry!(
        "duties_lookahead_slots",
        "Slots between the head and the last duty the relay knows about",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    //////////////// SIMULATOR ////////////////
    static ref SIMULATOR_COUNTS: IntCounterVec = register_int_counter_vec_with_registry!(
        "simulator_count_total",
        "Count of sim requests",
        &["is_optimistic"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    static ref SIMULATOR_STATUS: IntCounterVec = register_int_counter_vec_with_registry!(
        "simulator_status_total",
        "Count of sim statuses",
        &["is_success"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    static ref SIMULATOR_BUILDER_OUTCOME: IntCounterVec = register_int_counter_vec_with_registry!(
        "simulator_builder_outcome_total",
        "Simulation outcomes per builder and dispatch class",
        &["builder", "tier", "outcome"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref SUBMISSION_REJECTS: IntCounterVec = register_int_counter_vec_with_registry!(
        "submission_rejects_total",
        "Submissions rejected before simulation, per builder, stage and reason",
        &["builder", "stage", "reason"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    static ref SIMULATOR_LATENCY: HistogramVec = register_histogram_vec_with_registry!(
        "sim_latency_secs",
        "Latency of simulations",
        &["simulator"],
        vec![0.0005, 0.001, 0.0025, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 50.0],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    static ref SIM_MANAGER_COUNT: IntCounterVec = register_int_counter_vec_with_registry!(
        "sim_manager_count",
        "Sim manager counts",
        &["label"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    /// Shared collateral pool state, in ETH. `kind` is gross, reserved, available, reports,
    /// members or optimistic. Phase 1 of the v4 optimistic spec records these without applying
    /// them to admission.
    static ref COLLATERAL_POOL: GaugeVec = register_gauge_vec_with_registry!(
        "collateral_pool",
        "Shared collateral pool state",
        &["collateral_id", "kind"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    static ref SIM_MANAGER_GAUGE: GaugeVec = register_gauge_vec_with_registry!(
        "sim_manager_gauge",
        "Sim manager gauges",
        &["label"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();


    static ref BUILDER_DEMOTION_COUNT: IntCounter = register_int_counter_with_registry!(
        "builder_demotion_count_total",
        "Count of builder demotions",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    static ref ADJUSTMENTS_DISABLED_COUNT: IntCounter = register_int_counter_with_registry!(
        "adjustments_disabled_count_total",
        "Count of adjustments disablments",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    static ref SIMULATOR_SYNC: GaugeVec = register_gauge_vec_with_registry!(
        "simulator_synced",
        "Sync status of simulators",
        &["simulator"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    static ref SIMULATOR_LIMIT: GaugeVec = register_gauge_vec_with_registry!(
        "simulator_limit",
        "Adaptive concurrency limit per simulator",
        &["simulator"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    static ref SIMULATOR_SLOT_LATENCY: GaugeVec = register_gauge_vec_with_registry!(
        "simulator_slot_latency_secs",
        "Mean simulation latency per simulator over the last slot",
        &["simulator"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    static ref SIMULATOR_HEALTH: GaugeVec = register_gauge_vec_with_registry!(
        "simulator_health",
        "Simulator health: 0 ok, 1 probe, 2 breaker open, 3 unsynced",
        &["simulator"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    ////////////////// BEACON //////////////////

    static ref BEACON_SYNC: GaugeVec = register_gauge_vec_with_registry!(
        "beacon_synced",
        "Sync status of beacon nodes",
        &["beacon"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    //////////////// GOSSIP ////////////////

    /// Received gossip messages coutn
     static ref IN_GOSSIP_COUNTS: IntCounterVec = register_int_counter_vec_with_registry!(
        "in_gossip_count_total",
        "Count of received gossip messages",
        &["endpoint"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();


    /// Received gossip size in bytes
    static ref IN_GOSSIP_SIZE: IntCounterVec = register_int_counter_vec_with_registry!(
        "in_gossip_size_bytes",
        "Size of receivedgossip messages",
        &["endpoint"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    /// Sent gossip messages count
    static ref OUT_GOSSIP_COUNTS: IntCounterVec = register_int_counter_vec_with_registry!(
        "out_gossip_count_total",
        "Count of sent gossip messages",
        &["endpoint", "is_success"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    /// Sent gossip latency
    static ref OUT_GOSSIP_LATENCY: HistogramVec = register_histogram_vec_with_registry!(
        "out_gossip_latency_secs",
        "Latency of sent gossip messages",
        &["endpoint"],
        vec![0.0005, 0.001, 0.0025, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 50.0],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    /// Sent gossip size in bytes
    static ref OUT_GOSSIP_SIZE: HistogramVec = register_histogram_vec_with_registry!(
        "out_gossip_size",
        "Size of sent gossip messages in bytes",
        &["endpoint"],
        exponential_buckets(1000.0, 4.0, 12).unwrap(),
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    //////////////// DB ////////////////
    static ref DB_COUNTS: IntCounterVec = register_int_counter_vec_with_registry!(
        "db_count_total",
        "Count of db operations",
        &["endpoint", "is_success"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    static ref DB_LATENCY: HistogramVec = register_histogram_vec_with_registry!(
        "db_latency_secs",
        "Latency of db operations",
        &["endpoint"],
        vec![0.0005, 0.001, 0.0025, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 50.0],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref TASK_COUNT: GaugeVec = register_gauge_vec_with_registry!(
        "tokio_tasks",
        "Count of spawned tasks",
        &["origin",],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref CACHE_SIZE: GaugeVec = register_gauge_vec_with_registry!(
        "cache_size",
        "Number of entries in cache",
        &["cache"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref TOP_BID_CONNECTIONS: Gauge = register_gauge_with_registry!(
        "top_bid_connections",
        "Count of top bid connections",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref TOP_BID_UPDATE_COUNT: IntCounter = register_int_counter_with_registry!(
        "top_bid_update_count",
        "Count of top bid updates",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref BID_SORTER_PROCESS_LATENCY_US: Histogram = register_histogram_with_registry!(
        "bid_sorter_process_latency_us",
        "Latency of bid sorter process in us",
        vec![1., 5., 10., 25., 50., 100., 500., 1_000., 5_000., 10_000., 50_000., 100_000., 1_000_000.],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();


    //////////////// CACHE ////////////////

    static ref DELIEVERED_PAYLOADS_CACHE_HIT: IntCounter = register_int_counter_with_registry!(
        "delivered_payloads_cache_hit",
        "Count of delivered payloads cache hits",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    static ref BIDS_CACHE_HIT: IntCounter = register_int_counter_with_registry!(
        "bids_cache_hit",
        "Count of bids cache hits",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref BID_CREATION_LATENCY: Histogram = register_histogram_with_registry!(
        "bid_creation_latency_us",
        "Latency of creating the builder bid in us",
        vec![1., 5., 10., 15., 25., 50., 100., 250., 500., 1_000., 5_000., 10_000., 100_000.],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref BID_SIGNING_LATENCY: Histogram = register_histogram_with_registry!(
        "bid_signing_latency_us",
        "Latency of re-singing the get header bid in us",
        vec![1., 5., 10., 15., 25., 50., 100., 250., 500., 1_000., 5_000., 10_000., 100_000.],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();


    /// Submission trace metrics
    pub static ref SUB_TRACE_LATENCY: HistogramVec = register_histogram_vec_with_registry!(
        "submission_trace_latency_us",
        "Latency of submission trace for each step",
        &["step"],
        vec![1., 5., 10., 15., 25., 50., 100., 250., 500., 1_000., 1_500., 2_000., 2_500., 3_000., 4_000., 5_000., 10_000., 25_000., 50_000., 100_000., 500_000., 1_000_000., 5_000_000., 10_000_000., 50_000_000., 100_000_000.,],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref SUB_STEP_START_HANDLER: Histogram = SUB_TRACE_LATENCY.with_label_values(&["start_handler"]);
    pub static ref SUB_STEP_RECV_WORKER: Histogram = SUB_TRACE_LATENCY.with_label_values(&["recv_worker"]);
    pub static ref SUB_STEP_RECV_DECODED: Histogram = SUB_TRACE_LATENCY.with_label_values(&["recv_decoded"]);
    pub static ref SUB_STEP_SIGNATURE: Histogram = SUB_TRACE_LATENCY.with_label_values(&["signature"]);
    pub static ref SUB_STEP_RECV_LOOP: Histogram = SUB_TRACE_LATENCY.with_label_values(&["recv_loop"]);
    pub static ref SUB_STEP_DECODED_LOOP: Histogram = SUB_TRACE_LATENCY.with_label_values(&["decoded_loop"]);
    pub static ref SUB_STEP_VALIDATED: Histogram = SUB_TRACE_LATENCY.with_label_values(&["validated"]);
    pub static ref SUB_STEP_HYDRATION: Histogram = SUB_TRACE_LATENCY.with_label_values(&["hydration"]);
    pub static ref SUB_STEP_RECV_TOP_BID: Histogram = SUB_TRACE_LATENCY.with_label_values(&["recv_top_bid"]);
    pub static ref SUB_STEP_READ_BODY_TOP_BID: Histogram = SUB_TRACE_LATENCY.with_label_values(&["read_body_top_bid"]);
    pub static ref SUB_STEP_DECODE_TOP_BID: Histogram = SUB_TRACE_LATENCY.with_label_values(&["decode_top_bid"]);
    pub static ref SUB_STEP_RECV_TOP_BID_SLOW: Histogram = SUB_TRACE_LATENCY.with_label_values(&["recv_top_bid_slow"]);
    pub static ref SUB_STEP_READ_BODY_TOP_BID_SLOW: Histogram = SUB_TRACE_LATENCY.with_label_values(&["read_body_top_bid_slow"]);
    pub static ref SUB_STEP_DECODE_TOP_BID_SLOW: Histogram = SUB_TRACE_LATENCY.with_label_values(&["decode_top_bid_slow"]);
    pub static ref SUB_STEP_SIMULATION: Histogram = SUB_TRACE_LATENCY.with_label_values(&["simulation"]);
    pub static ref SUB_STEP_MERGE_SIMULATION: Histogram = SUB_TRACE_LATENCY.with_label_values(&["merge_simulation"]);

    pub static ref SUB_CLIENT_TO_SERVER_LATENCY: HistogramVec = register_histogram_vec_with_registry!(
        "submission_client_to_server_latency_us",
        "Latency of submission requests getting from client to server",
        &["protocol"],
        vec![1., 5., 10., 15., 25., 50., 100., 250., 500., 1_000., 5_000., 10_000., 25_000., 50_000., 100_000., 500_000., 1_000_000., 5_000_000., 10_000_000., 50_000_000., 100_000_000.,],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    /// Submission trace metrics
    pub static ref GET_PAYLOAD_TRACE_LATENCY: HistogramVec = register_histogram_vec_with_registry!(
        "get_payload_trace_latency_us",
        "Latency of get payload trace for each step",
        &["step"],
        vec![1., 5., 10., 25., 50., 100., 250., 500., 1_000., 2_500., 5_000., 10_000., 25_000., 50_000., 100_000., 250_000., 500_000., 750_000., 1_000_000., 1_500_000., 2_000_000., 3_000_000., 5_000_000., 10_000_000.,],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref MERGE_TRACE_LATENCY: HistogramVec = register_histogram_vec_with_registry!(
        "block_merge_trace_latency_us",
        "Latency of block merge trace for each step",
        &["step"],
        vec![1., 5., 10., 15., 25., 50., 100., 250., 500., 1_000., 5_000., 10_000., 25_000., 50_000., 100_000., 500_000., 1_000_000., 5_000_000., 10_000_000., 50_000_000., 100_000_000.,],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    /// Why a merged block was or was not served at get_header. `stale` against
    /// `served` says whether `max_merged_bid_age_ms` is the binding constraint.
    pub static ref MERGED_BID_DECISION: IntCounterVec = register_int_counter_vec_with_registry!(
        "block_merge_decision_total",
        "get_header outcomes for the merged bid",
        &["outcome"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    /// How much earlier the merged bid's base block was received than the latest bid from the
    /// same builder, measured against `max_merged_bid_age_ms`.
    pub static ref MERGED_BID_AGE: HistogramVec = register_histogram_vec_with_registry!(
        "block_merge_bid_age_ms",
        "Receive-time lag of the merged bid's base behind the latest same-builder bid",
        &["outcome"],
        vec![1., 5., 10., 25., 50., 75., 100., 150., 200., 250., 300., 400., 600., 1_000., 2_000.],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    /// How far the merged bid was ahead of, or behind, the original bid. The
    /// `behind` distribution is the ratchet we failed to beat.
    pub static ref MERGED_BID_MARGIN: HistogramVec = register_histogram_vec_with_registry!(
        "block_merge_bid_margin_gwei",
        "Merged bid value minus original bid value, by direction",
        &["direction"],
        vec![0., 1e3, 1e4, 1e5, 1e6, 5e6, 1e7, 5e7, 1e8, 5e8, 1e9, 5e9, 1e10, 5e10, 1e11],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref MERGE_FORWARD: IntCounterVec = register_int_counter_vec_with_registry!(
        "block_merge_forward_total",
        "Base block forwarding attempts to the merge builder, by outcome",
        &["outcome"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref MERGE_ORDERS_FORWARDED: IntCounterVec = register_int_counter_vec_with_registry!(
        "block_merge_orders_total",
        "Merge orders declared to the merge builder, by outcome",
        &["outcome"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref MERGE_TXS_SENT: IntCounterVec = register_int_counter_vec_with_registry!(
        "block_merge_txs_sent_total",
        "Transactions sent to the merge builder, whole bytes against hash references",
        &["kind"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref MERGE_REJECT: IntCounterVec = register_int_counter_vec_with_registry!(
        "block_merge_reject_total",
        "RejectV1 frames received from the merge builder, by code",
        &["code"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref MERGE_RECEIVED: IntCounterVec = register_int_counter_vec_with_registry!(
        "block_merge_received_total",
        "Merged blocks received from the merge builder, by outcome",
        &["outcome"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref MERGE_ROUND_TRIP: HistogramVec = register_histogram_vec_with_registry!(
        "block_merge_round_trip_ms",
        "Relay clock time from forwarding a base block to a merged block for it",
        &["stage"],
        vec![10., 25., 50., 75., 100., 150., 200., 250., 300., 400., 600., 800., 1_200., 2_000., 4_000.],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref MERGE_PIPE: HistogramVec = register_histogram_vec_with_registry!(
        "block_merge_pipe_us",
        "Relay-side merge pipe stages, from a base submission fully read to its merged block stored for get_header",
        &["stage"],
        vec![50., 100., 200., 300., 500., 750., 1_000., 1_500., 2_000., 3_000., 5_000., 7_500., 10_000., 15_000., 20_000., 30_000., 50_000., 75_000., 100_000., 200_000., 500_000., 1_000_000.],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref MERGE_BUILDER_LATENCY: HistogramVec = register_histogram_vec_with_registry!(
        "block_merge_builder_latency_ms",
        "Builder-reported time inside the merge builder, by stage",
        &["stage"],
        vec![1., 5., 10., 25., 50., 75., 100., 150., 200., 250., 300., 400., 600., 1_000., 2_000.],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref MERGE_SIM: IntCounterVec = register_int_counter_vec_with_registry!(
        "block_merge_sim_total",
        "Merged block simulation results, by outcome",
        &["outcome"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref MERGE_STORE: IntCounterVec = register_int_counter_vec_with_registry!(
        "block_merge_store_total",
        "Merged payloads offered for storage, by outcome",
        &["outcome"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref MERGE_STORE_DELTA: Histogram = register_histogram_with_registry!(
        "block_merge_store_delta_gwei",
        "Merged proposer value minus the original bid value at storage time",
        vec![0., 1e3, 1e4, 1e5, 1e6, 5e6, 1e7, 5e7, 1e8, 5e8, 1e9, 5e9, 1e10, 5e10, 1e11],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref MERGE_SLOT_APPENDABLE: Histogram = register_histogram_with_registry!(
        "block_merge_slot_appendable",
        "Distinct appendable base blocks forwarded in a slot",
        vec![0., 1., 2., 5., 10., 25., 50., 100., 250., 500., 1_000., 2_500.],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref MERGE_ENABLED: IntGauge = register_int_gauge_with_registry!(
        "block_merge_enabled",
        "Whether block merging is administratively enabled",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref MERGE_CONNECTED: IntGauge = register_int_gauge_with_registry!(
        "block_merge_connected",
        "Whether the merge builder connection has completed its handshake",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    //////////////// GET PAYLOAD ////////////////
    pub static ref BEACON_BLOCK_PUBLISH_FAILURES: IntCounter = register_int_counter_with_registry!(
        "beacon_block_publish_failures_total",
        "Count of failures when publishing a block to beacon clients",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();
    pub static ref GET_PAYLOAD_V1_RESPONSE_WITHHELD: IntCounter = register_int_counter_with_registry!(
        "get_payload_v1_response_withheld_total",
        "Count of V1 getPayload responses withheld due to the response-safety buffer",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    //////////////// GET HEADER ////////////////
    pub static ref HEADER_TIMEOUT_FETCH: IntCounter = register_int_counter_with_registry!(
        "header_timeout_fetch",
        "Count of timeouts in header fetch",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref HEADER_TIMEOUT_SLEEP: IntCounter = register_int_counter_with_registry!(
        "header_timeout_sleep",
        "Count of timeouts in header fetch",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    //////////////// DECODING BLOCKS ////////////////

    pub static ref SUBMISSION_BY_COMPRESSION: IntCounterVec = register_int_counter_vec_with_registry!(
        "bid_submission_compression_count",
        "Count of bids by compression",
        &["compression"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref SUBMISSION_BY_ENCODING: IntCounterVec = register_int_counter_vec_with_registry!(
        "bid_submission_encoding_count",
        "Count of bids by encoding",
        &["encoding"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref SUBMISSION_COMPRESSED_BYTES: IntCounterVec = register_int_counter_vec_with_registry!(
        "bid_submission_compressed_bytes_total",
        "Compressed bytes by compression",
        &["compression"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref SUBMISSION_DECOMPRESSED_BYTES: IntCounterVec = register_int_counter_vec_with_registry!(
        "bid_submission_decompressed_bytes_total",
        "Decompressed bytes by compression",
        &["compression"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref DECOMPRESSION_LATENCY: HistogramVec = register_histogram_vec_with_registry!(
        "bid_decompression_latency_us",
        "Latency of decompressing bid submissions in us",
        &["compression"],
        vec![1., 5., 10., 15., 25., 50., 100., 250., 500., 1_000., 2_000., 3_000., 5_000., 10_000., 25_000., 50_000., 100_000., 500_000., 1_000_000., 5_000_000., 10_000_000., 50_000_000., 100_000_000.,],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref BID_DECODING_LATENCY: HistogramVec = register_histogram_vec_with_registry!(
        "bid_decoding_latency_us",
        "Latency of decoding block payloads in us",
        &["encoding"],
        vec![1., 5., 10., 15., 25., 50., 100., 250., 500., 1_000., 2_000., 3_000., 5_000., 10_000., 25_000., 50_000., 100_000., 500_000., 1_000_000., 5_000_000., 10_000_000., 50_000_000., 100_000_000.,],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref BID_DECOMPRESS_SIZEHINT_REL_ERROR: HistogramVec = register_histogram_vec_with_registry!(
        "bid_sizehint_rel_error",
        "abs(actual-estimate)/max(1, actual)",
        &["compression"],
        vec![0.005, 0.01, 0.02, 0.05, 0.10, 0.20, 0.33, 0.50, 1.0, 2.0, 5.0],
        &RELAY_METRICS_REGISTRY
    ).unwrap();

    //////////////// AUCTIONEER ////////////////
    pub static ref HYDRATION_CACHE_HITS: IntCounterVec = register_int_counter_vec_with_registry!(
        "hydration_cache_hits",
        "Count of hydration cache hits",
        &["order_type"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref HYDRATION_TX_CACHE_HITS: IntCounter =
        HYDRATION_CACHE_HITS.with_label_values(&["transaction"]);

    pub static ref HYDRATION_BLOB_CACHE_HITS: IntCounter =
        HYDRATION_CACHE_HITS.with_label_values(&["blob"]);

    pub static ref STATE_TRANSITION_LATENCY: HistogramVec = register_histogram_vec_with_registry!(
        "state_transition_latency_us",
        "Latency of state transition in us",
        &["start_event_end"],
        vec![0.5, 1., 5., 10., 15., 25., 50., 100., 250., 500., 1_000., 5_000., 10_000., 25_000., 50_000., 100_000., 500_000., 1_000_000., 5_000_000., 10_000_000., 50_000_000., 100_000_000.,],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref STATE_TRANSITION_COUNT: IntCounterVec = register_int_counter_vec_with_registry!(
        "state_transition_count",
        "Count of state transition events",
        &["start_event_end"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();


    //////////////// WORKER ////////////////

    pub static ref WORKER_UTIL: HistogramVec = register_histogram_vec_with_registry!(
        "worker_utilization",
        "Worker utilization",
        &["worker"],
        linear_buckets(0.0, 0.05, 20).unwrap(),
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref WORKER_TASK_COUNT: IntCounterVec = register_int_counter_vec_with_registry!(
        "worker_task_count",
        "Count of tasks processed",
        &["task", "worker"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref WORKER_TASK_LATENCY_US: HistogramVec = register_histogram_vec_with_registry!(
        "worker_latency_us",
        "Latency of task processed in us",
        &["task", "worker"],
        vec![0.5, 1., 5., 10., 15., 25., 50., 100., 250., 500., 1_000., 5_000., 10_000., 25_000., 50_000., 100_000., 500_000., 1_000_000., 5_000_000., 10_000_000., 50_000_000., 100_000_000.,],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();


    pub static ref WORKER_QUEUE_LEN: HistogramVec = register_histogram_vec_with_registry!(
        "worker_queue_len",
        "Length of worker queue",
        &["type"],
        vec![0., 1., 5., 10., 15., 25., 50., 100., 500., 1_000., 2_500.0,  5_000., 7_500., 10_000., 25_000., 50_000., 100_000.,],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref BID_ADJUSTMENT_LATENCY: HistogramVec = register_histogram_vec_with_registry!(
        "bid_adjustment_latency_us",
        "Latency of adjusting bids in us",
        &["strategy"],
        vec![1., 5., 10., 15., 25., 50., 100., 250., 500., 1_000., 5_000., 10_000., 25_000., 50_000., 100_000., 500_000., 1_000_000., 5_000_000., 10_000_000., 50_000_000., 100_000_000.,],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref BID_ADJUSTMENT_CALCULATION_LATENCY: HistogramVec = register_histogram_vec_with_registry!(
        "bid_adjustment_calculation_latency_us",
        "Latency of calculating adjustment value in us",
        &["strategy"],
        vec![1., 5., 10., 15., 25., 50., 100., 250., 500., 1_000., 5_000., 10_000., 25_000., 50_000., 100_000., 500_000., 1_000_000., 5_000_000., 10_000_000., 50_000_000., 100_000_000.,],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref BID_ADJUSTMENT_APPLICATION_LATENCY: Histogram = register_histogram_with_registry!(
        "bid_adjustment_application_latency_us",
        "Latency of applying bid adjustments in us",
        vec![1., 5., 10., 15., 25., 50., 100., 250., 500., 1_000., 5_000., 10_000., 25_000., 50_000., 100_000., 500_000., 1_000_000., 5_000_000., 10_000_000., 50_000_000., 100_000_000.,],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref BID_ADJUSTMENT_APPLICATION_LATENCY_V2: HistogramVec = register_histogram_vec_with_registry!(
        "bid_adjustment_application_latency_v2_us",
        "Latency of applying bid adjustments in us",
        &["type"],
        vec![1., 5., 10., 15., 25., 50., 100., 250., 500., 1_000., 5_000., 10_000., 25_000., 50_000., 100_000., 500_000., 1_000_000., 5_000_000., 10_000_000., 50_000_000., 100_000_000.,],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref TOKIO_SCHEDULING_DRIFT: Gauge = register_gauge_with_registry!(
        "tokio_scheduling_drift_ms",
        "Tokio scheduling drift in ms",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref TOKIO_WORKER_BUSY_DURATION: GaugeVec = register_gauge_vec_with_registry!(
        "tokio_worker_busy_duration_us",
        "Duration of tokio worker being busy in us",
        &["id"],
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();

    pub static ref TOKIO_ALIVE_TASKS: Gauge = register_gauge_with_registry!(
        "tokio_alive_tasks",
        "Count of alive tokio tasks",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();
    pub static ref TOKIO_GLOBAL_QUEUE_DEPTH: Gauge = register_gauge_with_registry!(
        "tokio_global_queue_depth",
        "Count of tasks in global queue",
        &RELAY_METRICS_REGISTRY
    )
    .unwrap();
}

pub struct ApiMetrics {
    endpoint: String,
    // records latency on drop
    _timer: HistogramTimer,
    has_completed: bool,
}

impl ApiMetrics {
    pub fn new(endpoint: String) -> Self {
        REQUEST_PENDING.with_label_values(&[endpoint.as_str()]).inc();
        let _timer = REQUEST_LATENCY.with_label_values(&[endpoint.as_str()]).start_timer();
        Self { endpoint, _timer, has_completed: false }
    }

    pub fn record(
        &mut self,
        status_code: &str,
        size: usize,
        read_latency: Duration,
        wait_latency: Duration,
        gap_latency: Duration,
    ) {
        REQUEST_STATUS.with_label_values(&[self.endpoint.as_str(), status_code]).inc();
        REQUEST_SIZE.with_label_values(&[self.endpoint.as_str()]).observe(size as f64);
        REQUEST_READ_BODY_LATENCY
            .with_label_values(&[self.endpoint.as_str(), "read"])
            .observe(read_latency.as_secs_f64());
        REQUEST_READ_BODY_LATENCY
            .with_label_values(&[self.endpoint.as_str(), "wait"])
            .observe(wait_latency.as_secs_f64());
        REQUEST_READ_BODY_LATENCY
            .with_label_values(&[self.endpoint.as_str(), "gap"])
            .observe(gap_latency.as_secs_f64());

        self.has_completed = true;
    }
}

impl Drop for ApiMetrics {
    fn drop(&mut self) {
        // decrease pending even when client cancels
        REQUEST_PENDING.with_label_values(&[self.endpoint.as_str()]).dec();
        if !self.has_completed {
            REQUEST_TIMEOUT.with_label_values(&[self.endpoint.as_str()]).inc();
        }
    }
}

pub struct GossipMetrics;

impl GossipMetrics {
    pub fn in_count(endpoint: &str) {
        IN_GOSSIP_COUNTS.with_label_values(&[endpoint]).inc();
    }

    pub fn in_size(endpoint: &str, size: usize) {
        IN_GOSSIP_SIZE.with_label_values(&[endpoint]).inc_by(size as u64);
    }

    pub fn out_count(endpoint: &str, is_success: bool) {
        OUT_GOSSIP_COUNTS.with_label_values(&[endpoint, is_success.to_string().as_str()]).inc();
    }

    /// Records on drop
    pub fn out_timer(endpoint: &str) -> HistogramTimer {
        OUT_GOSSIP_LATENCY.with_label_values(&[endpoint]).start_timer()
    }

    pub fn out_size(endpoint: &str, size: usize) {
        OUT_GOSSIP_SIZE.with_label_values(&[endpoint]).observe(size as f64);
    }
}

pub struct DbMetrics;

impl DbMetrics {
    pub fn count(endpoint: &str, is_success: bool) {
        DB_COUNTS.with_label_values(&[endpoint, is_success.to_string().as_str()]).inc();
    }

    pub fn latency(endpoint: &str) -> HistogramTimer {
        DB_LATENCY.with_label_values(&[endpoint]).start_timer()
    }
}

pub struct DbMetricRecord<'a> {
    endpoint: &'a str,
    has_recorded: bool,
    _timer: HistogramTimer,
}

impl<'a> DbMetricRecord<'a> {
    pub fn new(endpoint: &'a str) -> Self {
        let timer = DbMetrics::latency(endpoint);
        DbMetricRecord { has_recorded: false, _timer: timer, endpoint }
    }

    pub fn record_success(&mut self) {
        self.has_recorded = true;
        DbMetrics::count(self.endpoint, true);
    }

    pub fn record_failure(&mut self) {
        self.has_recorded = true;
        DbMetrics::count(self.endpoint, false);
    }
}

impl Drop for DbMetricRecord<'_> {
    fn drop(&mut self) {
        if !self.has_recorded {
            self.record_failure();
        }
    }
}

pub struct TopBidMetrics;

impl TopBidMetrics {
    pub fn connection() -> Self {
        TOP_BID_CONNECTIONS.inc();
        Self {}
    }

    pub fn top_bid_update_count() {
        TOP_BID_UPDATE_COUNT.inc();
    }
}

impl Drop for TopBidMetrics {
    fn drop(&mut self) {
        TOP_BID_CONNECTIONS.dec();
    }
}

pub struct OperatorMetrics;

impl OperatorMetrics {
    pub fn collateral_pool(collateral_id: &str, kind: &str, value: f64) {
        COLLATERAL_POOL.with_label_values(&[collateral_id, kind]).set(value);
    }
}

pub struct SimulatorMetrics;

impl SimulatorMetrics {
    pub fn sim_count(is_optimistic: bool) {
        SIMULATOR_COUNTS.with_label_values(&[is_optimistic.to_string().as_str()]).inc();
    }

    pub fn sim_status(is_success: bool) {
        SIMULATOR_STATUS.with_label_values(&[is_success.to_string().as_str()]).inc();
    }

    pub fn sim_builder_outcome(builder: &str, tier: &str, outcome: &str) {
        SIMULATOR_BUILDER_OUTCOME.with_label_values(&[builder, tier, outcome]).inc();
    }

    pub fn timer(simulator: &str) -> HistogramTimer {
        SIMULATOR_LATENCY.with_label_values(&[simulator]).start_timer()
    }

    pub fn demotion_count() {
        BUILDER_DEMOTION_COUNT.inc();
    }

    pub fn disable_adjustments() {
        ADJUSTMENTS_DISABLED_COUNT.inc();
    }

    pub fn simulator_sync(simulator: &str, is_synced: bool) {
        SIMULATOR_SYNC.with_label_values(&[simulator]).set(is_synced as i64 as f64);
    }

    pub fn simulator_limit(simulator: &str, limit: usize) {
        SIMULATOR_LIMIT.with_label_values(&[simulator]).set(limit as f64);
    }

    pub fn simulator_slot_latency(simulator: &str, avg: Option<Duration>) {
        SIMULATOR_SLOT_LATENCY
            .with_label_values(&[simulator])
            .set(avg.map(|d| d.as_secs_f64()).unwrap_or(0.0));
    }

    pub fn simulator_health(simulator: &str, health: usize) {
        SIMULATOR_HEALTH.with_label_values(&[simulator]).set(health as f64);
    }

    pub fn sim_mananger_count(label: &str, count: usize) {
        SIM_MANAGER_COUNT.with_label_values(&[label]).inc_by(count as u64);
    }

    pub fn sim_manager_gauge(label: &str, val: usize) {
        SIM_MANAGER_GAUGE.with_label_values(&[label]).set(val as f64);
    }
}

pub struct BeaconMetrics;

impl BeaconMetrics {
    pub fn beacon_sync(beacon: &str, is_synced: bool) {
        BEACON_SYNC.with_label_values(&[beacon]).set(is_synced as i64 as f64);
    }
}

pub fn delivered_payloads_cache_hit() {
    DELIEVERED_PAYLOADS_CACHE_HIT.inc();
}

pub fn bids_cache_hit() {
    BIDS_CACHE_HIT.inc();
}
