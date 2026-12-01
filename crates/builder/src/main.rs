use std::sync::Arc;

use clap::Parser;
use flux::{
    spine::{DCacheQueueParams, FluxSpine},
    tile::{TileConfig, attach_tile},
};
use helix_common::{tx_sink::TxSimSink, utils::install_default_crypto_provider};
use tracing::info;
use tracing_subscriber::EnvFilter;

mod building;
mod cli;
mod config;
mod convert;
mod merge;
mod metrics;
mod node;
mod server;
mod spine;
#[cfg(test)]
mod testing;
mod utils;
mod validation;

use building::BuildingKeys;
use cli::BuilderCli;
use config::{BuildingConfig, MergingConfig, Roles, SimulationConfig};
use merge::{EngineConfig, MergeEngine};
use server::MergingServerTile;
use spine::{BuilderSpine, BuilderSpineConfig, EngineCursor};
use validation::{BlockValidator, server as validation_server};

#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn main() -> eyre::Result<()> {
    install_default_crypto_provider();

    let cli = BuilderCli::parse();
    let _log_guard = init_tracing(&cli);

    let merging_config = cli.merging_config.as_deref().map(MergingConfig::load).transpose()?;
    let simulation_config = cli.sim_config.as_deref().map(SimulationConfig::load).transpose()?;
    let building_config = cli.build_config.as_deref().map(BuildingConfig::load).transpose()?;
    let roles = Roles::resolve(merging_config, simulation_config, building_config)?;

    // Fail fast on a missing/invalid RELAY_KEY, before the node boots.
    let relay_signer = roles.merging().map(|merging_config| {
        info!(listen_addr = %merging_config.listen_addr, "Loaded merging config");
        if merging_config.enable_flux_profiler {
            flux_profiler::enable_profiler("helix-builder");
        }
        EngineConfig::load_relay_signer()
    });

    // Same, for the building role's own two keys.
    let building_keys = match roles.building() {
        Some(building_config) => {
            let keys = BuildingKeys::load()?;
            info!(
                relay_url = %building_config.relay_url,
                builder_pubkey = %keys.pubkey(),
                payout_address = %keys.payout_address(),
                "Loaded building config; register the pubkey and fund the payout address",
            );
            Some(keys)
        }
        None => None,
    };

    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;

    let node = runtime.block_on(node::start(&cli.node))?;

    let metrics_port = match roles.merging() {
        Some(merging_config) => merging_config.metrics_port,
        None => roles.simulation().and_then(|simulation_config| simulation_config.metrics_port),
    };
    if let Some(port) = metrics_port {
        runtime.spawn(metrics::serve(port));
    }

    let disallow = std::sync::Arc::new(helix_common::FxDashSet::default());
    let blacklist_endpoint = roles
        .simulation()
        .map(|config| config.blacklist_endpoint.clone())
        .or_else(|| roles.merging().map(|config| config.blacklist_endpoint.clone()));
    if let Some(endpoint) = blacklist_endpoint {
        runtime.spawn(validation_server::refresh_blacklist(endpoint, disallow.clone()));
    }

    if let Some(simulation_config) = roles.simulation() {
        let validator = BlockValidator::new(
            node.store.clone(),
            node.head.clone(),
            simulation_config.validation_window,
            disallow.clone(),
            simulation_config.max_concurrent_validations,
            simulation_config.tx_reuse_sessions,
            simulation_config.clickhouse.as_ref().map(|clickhouse| {
                Arc::new(TxSimSink::new(
                    &format!("http://{}", clickhouse.addr),
                    &clickhouse.database,
                    &clickhouse.user,
                    runtime.handle(),
                ))
            }),
        );
        runtime.spawn(validation_server::run(
            validator,
            simulation_config.ssz_addr,
            simulation_config.max_concurrent_validations,
        ));
        info!(ssz_addr = %simulation_config.ssz_addr, "Simulation role active");
    }

    if let Some(building_config) = roles.building() {
        let keys = building_keys.expect("the building role loads its keys");
        let chain_id = node.store.get_chain_config().chain_id;

        // The builder domain must come from the network's own spec. A wrong
        // genesis fork version makes the relay drop every bid, silently.
        let signing = runtime.block_on(building::signing_context(&building_config.beacon_url))?;
        info!(
            chain = %signing.chain_info.name,
            builder_domain = %signing.chain_info.builder_domain,
            "Resolved the builder signing domain",
        );

        let (contexts, rx) = tokio::sync::mpsc::channel(4);
        runtime.spawn(building::watch_slots(building_config.clone(), contexts));
        runtime.spawn(building::build_blocks(
            building_config.clone(),
            node.store.clone(),
            node.blockchain.clone(),
            keys.payout,
            signing,
            chain_id,
            rx,
        ));
        info!("Building role active");
    }

    // `BuilderSpine::start` blocks until its tiles stop, so merging starts last.
    if let Some(merging_config) = roles.merging() {
        let relay_signer = relay_signer.expect("the merging role loads a relay signer");

        let engine_config = EngineConfig {
            relay_signer,
            max_blocks_per_slot: merging_config.max_blocks_per_slot,
            max_orders_per_slot: merging_config.max_orders_per_slot as usize,
            min_value_increase_wei: alloy_primitives::U256::from(
                merging_config.emission.min_value_increase_wei,
            ),
            max_builders: if merging_config.speculation.enabled {
                merging_config.speculation.max_streams
            } else {
                0
            },
            max_base_age: std::time::Duration::from_millis(
                merging_config.speculation.max_base_age_ms,
            ),
            warmup: true,
            blacklist: disallow,
            record: merging_config.record.clone(),
        };
        let cursor = Arc::new(EngineCursor::default());
        let engine = MergeEngine::new(engine_config, node.store.clone(), cursor.clone());

        // Flux sizes a dcache as next_pow2((depth + 1) * mtu); this mtu makes that exactly
        // `event_queue_bytes`. `EngineCursor` bounds what is in flight, not the mtu.
        let depth = merging_config.event_queue_capacity.next_power_of_two();
        let mut spine_config = BuilderSpineConfig::default();
        spine_config.to_engine = DCacheQueueParams {
            size: depth,
            mtu: (merging_config.event_queue_bytes / (depth + 1)) & !63,
        };
        spine_config.from_engine.mtu = merging_config.max_frame_bytes as usize;
        BuilderSpine::remove_all_files();
        let spine = BuilderSpine::new_with_config(None, spine_config);
        let server_tile_config = match merging_config.cores.server_tile {
            Some(core) => TileConfig::new(core, None),
            None => TileConfig::background(None, None),
        };
        let engine_tile_config = match merging_config.cores.merge_worker {
            Some(core) => TileConfig::new(core, None),
            None => TileConfig::background(None, None),
        }
        .with_stack_size(merge::STACK_SIZE);
        spine.start(None, None, |spine| {
            // The engine's consumer must exist before the server can publish.
            attach_tile(engine, spine, engine_tile_config);
            attach_tile(MergingServerTile::new(merging_config, cursor), spine, server_tile_config);
        });
    }

    runtime.block_on(async {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => info!("Received SIGINT, shutting down"),
            _ = sigterm.recv() => info!("Received SIGTERM, shutting down"),
            _ = node.cancel_token.cancelled() => info!("Node cancelled, shutting down"),
        }
        node.shutdown().await;
    });

    Ok(())
}

/// Returns the appender guard, which has to outlive the process's logging.
fn init_tracing(cli: &BuilderCli) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let filter =
        EnvFilter::builder().with_default_directive(cli.node.log_level.into()).from_env_lossy();

    let Some(dir) = cli.node.log_dir.as_ref() else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
        return None;
    };

    let appender = tracing_appender::rolling::Builder::new()
        .filename_prefix("helix_builder.log")
        .max_log_files(14)
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .build(dir)
        .expect("failed to create the log appender");
    let (writer, guard) = tracing_appender::non_blocking(appender);
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(writer).with_ansi(false).init();
    Some(guard)
}
