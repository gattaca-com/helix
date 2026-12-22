use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use flux::{
    spine::FluxSpine,
    tile::{TileConfig, TileName, attach_tile},
};
use flux_utils::SharedVector;
use helix_common::{
    RelayConfig,
    alerts::AlertManager,
    api_provider::DefaultApiProvider,
    beacon::{create_beacon_client, load_chain_info},
    expect_env_var, load_config, load_keypair,
    local_cache::LocalCache,
    metrics::start_metrics_server,
    signing::RelaySigningContext,
    task::{block_on, init_runtime},
    utils::{init_panic_hook, init_tracing_log, install_default_crypto_provider, utcnow_ns},
};
use helix_operator::spawn_operator_connection;
use helix_relay::{
    Api, Auctioneer, AuctioneerHandle, BidSorter, BidSubmissionTcpListener, BlockMergeResponse,
    BlockMergingTile, BroadcastPayloadParams, DbHandle, DecoderTile, DefaultBidAdjustor,
    FutureBidSubmissionResult, GetPayloadTile, GloasBuilderIdentity, GossipToken, GossipedMessage,
    GrpcGossiperClientManager, HelixSpine, HelixSpineConfig, HousekeeperTile, Lane,
    NewTcpBidSubmission, ProposerApi, ProposerApiTile, RegWorkerHandle, RegistrationTile,
    RelayConfigExt, RelayNetworkManager, Simulators, SlotUpdate, SubmissionDataWithSpan,
    TopBidTile, UdpTopBidTile, spawn_tokio_monitoring, spine_epoch_path, start_admin_service,
    start_api_service, start_db_service,
};
use helix_types::BlsKeypair;
use tikv_jemallocator::Jemalloc;
use tokio::signal::unix::{SignalKind, signal};
use tracing::{error, info};

#[global_allocator]
static GLOBAL: Jemalloc = Jemalloc;

const ADMIN_TOKEN_ENV_VAR: &str = "ADMIN_TOKEN";

const MAX_SUBMISSIONS_PER_SLOT: usize = 10_000;

#[derive(Clone)]
struct ApiProd;

impl Api for ApiProd {
    type ApiProvider = DefaultApiProvider;
}

/// Marks this relay generation after the queues exist. The standalone data
/// gatherer exits when the marker changes: a relay restart wipes the queues
/// it has mapped, and polling the marker is the only cross-process signal.
fn write_spine_epoch() {
    let path = spine_epoch_path();
    if let Err(e) = std::fs::write(&path, utcnow_ns().to_string()) {
        tracing::warn!(?path, %e, "could not write spine epoch");
    }
}

fn main() {
    install_default_crypto_provider();

    let config: RelayConfigExt = load_config();
    let RelayConfigExt { config, spine_config } = config;

    init_runtime(&config);

    let keypair = load_keypair();

    let instance_id = config
        .instance_id
        .clone()
        .unwrap_or_else(|| format!("RelayUnknown_{}", config.postgres.region_name));

    let _guard = block_on(init_tracing_log(
        &config.logging,
        &config.postgres.region_name,
        instance_id.clone(),
    ));

    init_panic_hook(
        instance_id.clone(),
        config.alert_webhook_url.clone(),
        config.logging.dir_path(),
    );

    block_on(start_metrics_server(&config));
    match block_on(run(instance_id, config, spine_config, keypair)) {
        Ok(_) => info!("relay exited"),
        Err(err) => {
            error!(%err, "relay exited with error");
            panic!("relay exited with error: {err}");
        }
    }
}

async fn run(
    instance_id: String,
    config: RelayConfig,
    spine_config: Option<HelixSpineConfig>,
    keypair: BlsKeypair,
) -> eyre::Result<()> {
    let beacon_client = create_beacon_client(&config);
    let chain_info = Arc::new(load_chain_info(&beacon_client).await);

    info!(
        instance_id,
        region = config.postgres.region_name,
        network =% chain_info.name,
        pubkey =% keypair.pk,
        "starting relay"
    );

    config.block_merging_config.validate()?;
    config.validate_request_auth_data()?;

    let known_validators_loaded = Arc::new(AtomicBool::default());
    let local_cache = Arc::new(LocalCache::new());
    if config.block_merging_config.serve_merged_headers {
        local_cache.enable_merged_headers();
    } else {
        local_cache.disable_merged_headers();
    }

    let (db_request_sender, db_request_receiver) = crossbeam_channel::bounded(10_000);
    let (db_batch_request_sender, db_batch_request_receiver) = crossbeam_channel::bounded(10_000);
    let db = start_db_service(
        &config,
        known_validators_loaded.clone(),
        db_request_receiver,
        db_batch_request_receiver,
        local_cache.clone(),
    )
    .await?;
    let db_handle = DbHandle::new(db_request_sender, db_batch_request_sender);
    let relay_signing_context = Arc::new(RelaySigningContext::new(keypair, chain_info.clone()));
    let gloas_builder_identity =
        Arc::new(GloasBuilderIdentity::new(relay_signing_context.keypair.clone()));

    let relay_network_api =
        RelayNetworkManager::new(config.relay_network.clone(), relay_signing_context.clone());

    config.router_config.validate_bid_sorter()?;

    let (reg_worker_tx, reg_worker_rx) = crossbeam_channel::bounded(100_000);

    let (event_tx, event_rx) = crossbeam_channel::bounded(10_000);

    let slot_events = Arc::new(SharedVector::<SlotUpdate>::with_capacity(64));
    let auctioneer_handle = AuctioneerHandle::new(event_tx.clone());

    let (housekeeper_tile, current_slot_info) = HousekeeperTile::new(
        db_handle.clone(),
        beacon_client.clone(),
        local_cache.clone(),
        &config,
        chain_info.clone(),
        slot_events.clone(),
        relay_network_api.clone(),
        gloas_builder_identity.clone(),
        auctioneer_handle.clone(),
    );

    let terminating = Arc::new(AtomicBool::default());
    let termination_grace_period = Duration::from_millis(config.router_config.shutdown_delay_ms);

    spawn_tokio_monitoring();

    HelixSpine::remove_all_files();

    if config.enable_flux_profiler {
        flux_profiler::enable_profiler("helix");
    }

    let spine = if let Some(spine_config) = spine_config {
        HelixSpine::new_with_config(None, spine_config)
    } else {
        HelixSpine::new(None)
    };
    write_spine_epoch();

    let alert_manager = Arc::new(AlertManager::from_relay_config(&config));
    let failsafe_triggered = Arc::new(AtomicBool::new(false));
    let block_merging_enabled = Arc::new(AtomicBool::new(config.block_merging_config.is_enabled));
    let (gossip_sender, gossip_receiver) = tokio::sync::mpsc::channel(10_000);

    let gossiper = Arc::new(
        GrpcGossiperClientManager::new(
            config.relays.iter().map(|cfg| cfg.url.clone()).collect(),
            GossipToken::from_env(),
        )
        .await
        .expect("failed to initialise gRPC gossiper"),
    );

    let operator_api = config.operator_config.as_ref().map(|operator_config| {
        let gossip = gossip_sender.clone();
        spawn_operator_connection(
            operator_config.clone(),
            known_validators_loaded.clone(),
            local_cache.clone(),
            db_handle.clone(),
            db.clone(),
            failsafe_triggered.clone(),
            alert_manager.clone(),
            move |payload| {
                if let Err(e) = gossip.try_send(GossipedMessage::Payload(
                    BroadcastPayloadParams {
                        execution_payload: payload.execution_payload,
                        slot: payload.slot,
                        proposer_pub_key: payload.proposer_pub_key,
                        bid_data: payload.bid_data,
                    }
                    .into(),
                )) {
                    tracing::warn!(?e, "failed to pass operator api payload to auctioneer");
                }
            },
        )
    });

    spine.start(None, Some(termination_grace_period), |spine| {
        start_admin_service(
            local_cache.clone(),
            db.clone(),
            expect_env_var(ADMIN_TOKEN_ENV_VAR),
            block_merging_enabled.clone(),
        );

        let registrations_handle = RegWorkerHandle::new(reg_worker_tx);

        let (web_socket_send, web_socket_recv) = crossbeam_channel::bounded(1024);

        let future_results = Arc::new(SharedVector::<FutureBidSubmissionResult>::with_capacity(
            MAX_SUBMISSIONS_PER_SLOT,
        ));
        let decoded = Arc::new(SharedVector::<SubmissionDataWithSpan>::with_capacity(
            MAX_SUBMISSIONS_PER_SLOT,
        ));

        let bid_producer =
            spine.spine.standalone_dcache_producer_for(TileName::from_str_truncate("Api"));
        let header_served =
            spine.spine.standalone_producer_for(TileName::from_str_truncate("ProposerApi"));
        let header_timed_out =
            spine.spine.standalone_producer_for(TileName::from_str_truncate("ProposerApi"));
        let proposer_request =
            spine.spine.standalone_producer_for(TileName::from_str_truncate("ProposerApi"));
        let payload_answered =
            spine.spine.standalone_producer_for(TileName::from_str_truncate("ProposerApi"));
        let registrations_answered =
            spine.spine.standalone_producer_for(TileName::from_str_truncate("ProposerApi"));
        let proposer_registered =
            spine.spine.standalone_producer_for(TileName::from_str_truncate("ProposerApi"));

        let api_provider = Arc::new(DefaultApiProvider {});
        let proposer_api = Arc::new(ProposerApi::<ApiProd>::new(
            local_cache.clone(),
            db_handle.clone(),
            gossiper,
            api_provider.clone(),
            relay_signing_context.clone(),
            beacon_client.clone(),
            chain_info.clone(),
            Arc::new(config.validator_preferences.clone()),
            config.clone(),
            current_slot_info.clone(),
            auctioneer_handle.clone(),
            registrations_handle,
            alert_manager.clone(),
            operator_api.clone(),
            header_served,
            header_timed_out,
            proposer_request,
            payload_answered,
            registrations_answered,
            proposer_registered,
        ));

        start_api_service::<ApiProd>(
            config.clone(),
            db.clone(),
            local_cache.clone(),
            current_slot_info,
            proposer_api.clone(),
            api_provider,
            known_validators_loaded,
            terminating.clone(),
            relay_network_api.api(),
            db_handle.clone(),
            auctioneer_handle.clone(),
            bid_producer,
            future_results.clone(),
            web_socket_send,
            alert_manager.clone(),
            operator_api.clone(),
            gossip_sender,
            gossip_receiver,
        );

        if let Some(port) = config.get_payload_tile_port {
            let tile = GetPayloadTile::new(
                &config.bind_addrs(port),
                &config.router_config,
                proposer_api.clone(),
            );
            let core = config
                .cores
                .get_payload
                .expect("cores.get_payload must be set when get_payload_tile_port is set");
            attach_tile(tile, spine, config.cores.tile(core));
        }

        if let Some(port) = config.api_tile_port {
            let tile = ProposerApiTile::new(
                &config.bind_addrs(port),
                &config.router_config,
                proposer_api,
                terminating.clone(),
                slot_events.clone(),
            );
            // Every get_header on this port waits on this one loop, so it gets a core.
            let core = config
                .cores
                .proposer_api
                .expect("cores.proposer_api must be set when api_tile_port is set");
            attach_tile(tile, spine, config.cores.tile(core));
        }

        if config.is_registration_instance {
            for core in config.cores.reg_workers.clone() {
                let tile = RegistrationTile::new(
                    core,
                    chain_info.as_ref().clone(),
                    reg_worker_rx.clone(),
                    slot_events.clone(),
                );
                attach_tile(tile, spine, config.cores.tile(core));
            }
        }

        attach_tile(housekeeper_tile, spine, match config.cores.housekeeper {
            Some(core) => config.cores.tile(core),
            None => TileConfig::background(None, Some(flux::timing::Duration::from_millis(20))),
        });

        if config.is_submission_instance {
            let tcp_lane = &config.cores.decoder_tcp_only;
            let shared_lane = Lane::for_shared_core(!tcp_lane.is_empty());
            let decoders = config.cores.decoder.iter().map(|c| (*c, shared_lane));
            for (core, lane) in decoders.chain(tcp_lane.iter().map(|c| (*c, Lane::TcpOnly))) {
                let decoder_tile = DecoderTile::new(
                    local_cache.as_ref().clone(),
                    chain_info.as_ref().clone(),
                    config.clone(),
                    future_results.clone(),
                    decoded.clone(),
                    slot_events.clone(),
                    core,
                    lane,
                );
                attach_tile(decoder_tile, spine, config.cores.tile(core));
            }

            let sock_addrs = config.bind_addrs(config.tcp_port);
            let block_submission_tcp_listener = BidSubmissionTcpListener::new(
                &sock_addrs,
                local_cache.api_key_cache.clone(),
                config.tcp_max_connections,
                spine.spine.dcache_ptr_for::<NewTcpBidSubmission>(),
                slot_events.clone(),
            );
            attach_tile(
                block_submission_tcp_listener,
                spine,
                config.cores.tile(config.cores.tcp_bid_submissions_tile),
            );

            attach_tile(
                TopBidTile::new(web_socket_recv),
                spine,
                config.cores.tile(config.cores.top_bid),
            );

            if config.udp_top_bid_enabled {
                attach_tile(
                    UdpTopBidTile::new(
                        &sock_addrs,
                        local_cache.api_key_cache.clone(),
                        config.udp_top_bid_max_connections_per_key,
                    ),
                    spine,
                    config.cores.tile(
                        config
                            .cores
                            .udp_top_bid
                            .expect("cores.udp_top_bid must be set when udp_top_bid_enabled"),
                    ),
                );
            }

            let merged_blocks = Arc::new(SharedVector::<BlockMergeResponse>::with_capacity(1024));

            let (sims, simulator_tile) = Simulators::new(config.simulators.clone());
            attach_tile(simulator_tile, spine, match config.cores.simulator {
                Some(core) => config.cores.tile(core),
                None => {
                    TileConfig::background(None, Some(flux::timing::Duration::from_micros(100)))
                }
            });

            if config.block_merging_config.is_enabled &&
                let Some(merging_tcp) = config.block_merging_config.tcp.clone()
            {
                let merging_tile = BlockMergingTile::new(
                    merging_tcp,
                    instance_id,
                    decoded.clone(),
                    slot_events.clone(),
                    merged_blocks.clone(),
                    chain_info.as_ref().clone(),
                    block_merging_enabled.clone(),
                );
                attach_tile(merging_tile, spine, config.cores.tile(config.cores.block_merging));
            }

            let auctioneer_core = config.cores.auctioneer;
            let auctioneer_tile = config.cores.tile(auctioneer_core);
            let auctioneer = Auctioneer::new(
                chain_info.as_ref().clone(),
                config,
                db_handle.clone(),
                BidSorter::new(),
                local_cache.as_ref().clone(),
                DefaultBidAdjustor {},
                event_rx,
                auctioneer_core,
                future_results,
                decoded,
                auctioneer_handle,
                sims,
                block_merging_enabled.clone(),
                failsafe_triggered,
                slot_events,
                merged_blocks,
                alert_manager.clone(),
                operator_api.clone(),
                gloas_builder_identity,
                beacon_client,
            );
            attach_tile(auctioneer, spine, auctioneer_tile);
        }
    });

    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = sigint.recv() => {}
        _ = sigterm.recv() => {}
    }

    terminating.store(true, Ordering::Relaxed);

    if !termination_grace_period.is_zero() {
        tracing::info!("Pausing for {}ms before exit", termination_grace_period.as_millis());

        tokio::time::sleep(termination_grace_period).await;
    }

    Ok(())
}
