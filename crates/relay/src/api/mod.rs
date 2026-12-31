#![allow(clippy::too_many_arguments)]

use std::sync::{Arc, atomic::AtomicBool};

use helix_common::{api_provider::ApiProvider, local_cache::LocalCache};
pub use helix_data_api::{
    BidsCache, BidsCacheV2, DataApi, DeliveredPayloadsCache, DeliveredPayloadsCacheV2,
};
use helix_database::postgres::postgres_db_service::PostgresDatabaseService;
pub use service::start_api_service;

pub use crate::auctioneer::{BidAdjustor, DefaultBidAdjustor};

pub mod admin_service;
pub mod blacklist;
pub mod builder;
pub mod extract;
pub mod middleware;
pub mod proposer;
pub mod router;
pub(crate) mod server;
pub mod service;

pub type FutureBidSubmissionResult = helix_common::api::builder_api::FutureBidSubmissionResult<
    crate::spine::messages::SubmissionResultWithRef,
>;

pub fn start_admin_service(
    auctioneer: Arc<LocalCache>,
    db: Arc<PostgresDatabaseService>,
    admin_token: String,
    block_merging_enabled: Arc<AtomicBool>,
) {
    tokio::spawn(admin_service::run_admin_service(
        auctioneer,
        db,
        admin_token,
        block_merging_enabled,
    ));
}

pub trait Api: Clone + Send + Sync + 'static {
    type ApiProvider: ApiProvider;
}

pub use helix_common::api::{HEADER_API_KEY, HEADER_BID_TYPE};

pub const HEADER_API_TOKEN: &str = "x-api-token";
pub const HEADER_SEQUENCE: &str = "x-sequence";
pub const HEADER_HYDRATE: &str = "x-hydrate";
pub const HEADER_IS_MERGEABLE: &str = "x-mergeable";
pub const HEADER_MERGE_TYPE: &str = "x-merge-type";
pub const HEADER_WITH_ADJUSTMENTS: &str = "x-with-adjustments";
pub const HEADER_PESSIMISTIC: &str = "x-pessimistic";
