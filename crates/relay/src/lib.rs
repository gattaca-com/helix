mod api;
mod auctioneer;
mod bid_decoder;
mod block_merging;
mod gossip;
mod housekeeper;
mod network;
mod registration;
mod simulator;
mod spine;
mod tcp_bid_recv;
mod udp_top_bid;

use std::time::Duration;

use helix_common::metrics::{
    TOKIO_ALIVE_TASKS, TOKIO_GLOBAL_QUEUE_DEPTH, TOKIO_SCHEDULING_DRIFT, TOKIO_WORKER_BUSY_DURATION,
};
pub use helix_database::{
    DbRequest, PendingBlockSubmissionValue, PostgresDatabaseService, handle::DbHandle,
    start_db_service,
};
use tokio::time::Instant;

// Gated re-exports for the relay benches; not part of the normal public API.
#[cfg(feature = "bench-internals")]
pub use crate::{
    api::proposer::get_header::resign_builder_bid,
    auctioneer::types::GloasPayload,
    block_merging::{OrderTxs, find_unbundled_txs},
};
pub use crate::{
    api::{
        Api, BidAdjustor, DefaultBidAdjustor, FutureBidSubmissionResult,
        builder::TopBidTile,
        proposer::{GetPayloadTile, ProposerApi, ProposerApiTile},
        start_admin_service, start_api_service,
    },
    auctioneer::{
        Auctioneer, AuctioneerHandle, BidSorter, Context, Event, GloasBuilderIdentity,
        InternalBidSubmissionHeader, PayloadEntry, SimulatorClient, SlotData, SubmissionPayload,
        SubmissionRef, SubmissionRefKind, ValidationRequest,
    },
    bid_decoder::{DecoderTile, Lane, SubmissionDataWithSpan},
    block_merging::BlockMergingTile,
    gossip::{BroadcastPayloadParams, GossipToken, GossipedMessage, GrpcGossiperClientManager},
    housekeeper::{HousekeeperTile, SlotUpdate},
    network::RelayNetworkManager,
    registration::{RegWorkerHandle, RegistrationTile},
    simulator::{BlockMergeResponse, SimDone, SimPriority, SimResult, Simulators},
    spine::{
        HelixSpine, HelixSpineConfig, RelayConfigExt,
        messages::{
            NewBidSubmission, NewTcpBidSubmission, SimFinished, SimStarted, SimTxIncluded,
            SimUpdate, SlotMsg,
        },
        read_spine_epoch, spine_epoch_path,
    },
    tcp_bid_recv::{
        BidSubmissionFlags, BidSubmissionHeader, BidSubmissionResponse, BidSubmissionTcpListener,
        RegistrationMsg,
    },
    udp_top_bid::UdpTopBidTile,
};

pub fn spawn_tokio_monitoring() {
    tokio::spawn(async move {
        let metrics = tokio::runtime::Handle::current().metrics();
        let mut prev_busy_us = vec![0; metrics.num_workers()];
        let sleeping_duration = Duration::from_secs(1);
        loop {
            let prev = Instant::now();
            tokio::time::sleep(sleeping_duration).await;
            let slept_time = prev.elapsed();

            let scheduling_drift = slept_time.saturating_sub(sleeping_duration).as_millis();
            TOKIO_SCHEDULING_DRIFT.set(scheduling_drift as f64);

            let metrics = tokio::runtime::Handle::current().metrics();

            TOKIO_ALIVE_TASKS.set(metrics.num_alive_tasks() as f64);
            TOKIO_GLOBAL_QUEUE_DEPTH.set(metrics.global_queue_depth() as f64);

            for (w, prev) in prev_busy_us.iter_mut().enumerate() {
                let busy = metrics.worker_total_busy_duration(w).as_micros();
                TOKIO_WORKER_BUSY_DURATION
                    .with_label_values(&[&w.to_string()])
                    .set((busy - *prev) as f64);

                *prev = busy;
            }
        }
    });
}
