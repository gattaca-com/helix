use std::{
    env,
    fs::File,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
};

use alloy_primitives::Address;
use clap::Parser;
use eyre::ensure;
use flux::{tile::TileConfig, timing::Duration};
use helix_types::{BlsKeypair, BlsPublicKey, BlsPublicKeyBytes, BlsSecretKey, Operator};
use reqwest::Url;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use teloxide::types::ChatId;
use tracing::error;

use crate::{BuilderInfo, ValidatorPreferences, api::*};

static mut LOCAL_DEV: bool = false;

pub fn is_local_dev() -> bool {
    unsafe { LOCAL_DEV }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct RelayConfig {
    pub instance_id: Option<String>,
    #[serde(default)]
    pub website: WebsiteConfig,
    pub postgres: PostgresConfig,
    pub simulators: Vec<SimulatorConfig>,
    #[serde(default)]
    pub beacon_clients: Vec<BeaconClientConfig>,
    #[serde(default)]
    pub relays: Vec<RelayGossipConfig>,
    #[serde(default)]
    pub relay_network: RelayNetworkConfig,
    #[serde(default)]
    pub builders: Vec<BuilderConfig>,
    #[serde(default)]
    pub logging: LoggingConfig,
    #[serde(default)]
    pub validator_preferences: ValidatorPreferences,
    #[serde(default)]
    pub router_config: RouterConfig,
    #[serde(default = "default_duration")]
    pub target_get_payload_propagation_duration_ms: u64,
    /// Requests this close to the V1 getPayload cutoff are published but not returned.
    #[serde(default = "default_get_payload_v1_response_buffer_ms")]
    pub get_payload_v1_response_buffer_ms: u64,
    /// Configuration for block merging parameters.
    #[serde(default)]
    pub block_merging_config: BlockMergingConfig,
    /// Configuration for the websocket header stream.
    #[serde(default)]
    pub header_stream: HeaderStreamConfig,
    pub primev_config: Option<PrimevConfig>,
    #[serde(alias = "discord_webhook_url")]
    pub alert_webhook_url: Option<Url>,
    pub alerts_config: Option<AlertsConfig>,
    pub inclusion_list: Option<InclusionListConfig>,
    pub is_submission_instance: bool,
    pub is_registration_instance: bool,
    #[serde(default)]
    is_local_dev: bool,
    /// Cores configuration, recommended to be set for production use
    pub cores: CoresConfig,
    #[serde(default = "default_bool::<true>")]
    pub gossip_payload_on_header: bool,
    /// Maximum per-IP `get_header` frequency that still permits sharing the payload with
    /// operator peers.
    #[serde(default = "default_ip_frequency_threshold")]
    pub ip_frequency_threshold: f64,
    #[serde(default = "default_u16::<4040>")]
    pub api_port: u16,
    #[serde(default = "default_u16::<4041>")]
    pub tcp_port: u16,
    /// Port for the routes served from a Flux tile rather than the async runtime. They
    /// stay on `api_port` too; unset, the tile does not start.
    #[serde(default)]
    pub api_tile_port: Option<u16>,
    #[serde(default = "default_bind_ips")]
    pub bind_ips: Vec<IpAddr>,
    #[serde(default = "default_usize::<512>")]
    pub tcp_max_connections: usize,
    /// Serve the top-bid feed over UDP as well, on `tcp_port`.
    #[serde(default)]
    pub udp_top_bid_enabled: bool,
    /// Max UDP top-bid sessions per API key. Further registrations from that key are dropped.
    #[serde(default = "default_usize::<5>")]
    pub udp_top_bid_max_connections_per_key: usize,
    /// Directory for local cache snapshots (bincode). Enables fast startup.
    pub snapshot_dir: Option<PathBuf>,
    #[serde(default)]
    pub data_gather: DataGatherConfig,
    #[serde(default)]
    pub enable_flux_profiler: bool,
    #[serde(default)]
    pub operator_config: Option<OperatorConfig>,
    pub blacklist_provider: Option<Url>,
    /// Accepted Gloas `auth.message.data` values, normally our hostnames; empty disables the
    /// check and refuses delegated auths.
    #[serde(default)]
    pub request_auth_data: Vec<String>,
    /// Gloas (ePBS) trustless bidding settings (relay payment wallet, mapped builder wallets).
    #[serde(default)]
    pub gloas: GloasConfig,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct GloasConfig {
    /// Execution-layer wallet address paid by builders for `trustless-full` bids.
    /// Unset disables `trustless-full` submissions.
    #[serde(default)]
    pub relay_payment_wallet: Option<Address>,
    /// Staked CL builder wallets mapped from submission pubkeys for `trustless-partial` bids.
    /// Secret keys are loaded from env vars or files, never stored inline in YAML.
    #[serde(default)]
    pub mapped_builders: Vec<GloasMappedBuilderConfig>,
    /// Interval between beacon-node polls of CL builder standings in milliseconds.
    #[serde(default = "default_u64::<4000>")]
    pub stake_poll_interval_ms: u64,
}

impl Default for GloasConfig {
    fn default() -> Self {
        Self {
            relay_payment_wallet: None,
            mapped_builders: Vec::new(),
            stake_poll_interval_ms: 4000,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct GloasMappedBuilderConfig {
    /// Builder pubkey carried in `BidTrace.builder_pubkey` on submissions.
    pub builder_pubkey: BlsPublicKeyBytes,
    /// Name of the environment variable containing the hex-encoded 32-byte BLS secret key
    /// for the mapped staked CL builder identity.
    #[serde(default)]
    pub secret_key_env: Option<String>,
    /// Path to a file containing the hex-encoded 32-byte BLS secret key for the mapped
    /// staked CL builder identity.
    #[serde(default)]
    pub secret_key_path: Option<PathBuf>,
}

impl GloasMappedBuilderConfig {
    pub fn load_keypair(&self) -> eyre::Result<BlsKeypair> {
        let raw = match (&self.secret_key_env, &self.secret_key_path) {
            (Some(var), None) => env::var(var).map_err(|err| {
                eyre::eyre!(
                    "gloas mapped builder {}: env var {var} missing: {err}",
                    self.builder_pubkey
                )
            })?,
            (None, Some(path)) => std::fs::read_to_string(path).map_err(|err| {
                eyre::eyre!(
                    "gloas mapped builder {}: failed reading key file {}: {err}",
                    self.builder_pubkey,
                    path.display()
                )
            })?,
            (Some(_), Some(_)) => {
                eyre::bail!(
                    "gloas mapped builder {}: set only one of secret_key_env or secret_key_path",
                    self.builder_pubkey
                );
            }
            (None, None) => {
                eyre::bail!(
                    "gloas mapped builder {}: set secret_key_env or secret_key_path",
                    self.builder_pubkey
                );
            }
        };
        parse_bls_keypair(&raw).map_err(|err| {
            eyre::eyre!(
                "gloas mapped builder {}: invalid BLS secret key: {err}",
                self.builder_pubkey
            )
        })
    }
}

impl GloasConfig {
    /// Loads and validates all mapped staked CL builder keypairs, ensuring each submission
    /// pubkey is unique and no mapped wallet reuses the relay's own staked CL key.
    pub fn load_mapped_keypairs(
        &self,
        relay_pubkey: &BlsPublicKeyBytes,
    ) -> eyre::Result<Vec<(BlsPublicKeyBytes, BlsKeypair)>> {
        let mut seen_submission_keys =
            FxHashSet::with_capacity_and_hasher(self.mapped_builders.len(), Default::default());
        let mut out = Vec::with_capacity(self.mapped_builders.len());
        for entry in &self.mapped_builders {
            ensure!(
                seen_submission_keys.insert(entry.builder_pubkey),
                "duplicate gloas mapped builder_pubkey: {}",
                entry.builder_pubkey
            );
            let keypair = entry.load_keypair()?;
            let staked_pubkey = BlsPublicKeyBytes::from(keypair.pk.serialize());
            ensure!(
                &staked_pubkey != relay_pubkey,
                "gloas mapped builder {} must not reuse the relay's own signing key",
                entry.builder_pubkey
            );
            out.push((entry.builder_pubkey, keypair));
        }
        Ok(out)
    }
}

fn parse_bls_keypair(raw: &str) -> eyre::Result<BlsKeypair> {
    let trimmed = raw.trim();
    let hex_str =
        trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")).unwrap_or(trimmed);
    let bytes = alloy_primitives::hex::decode(hex_str)?;
    let signing_key = BlsSecretKey::deserialize(&bytes)
        .map_err(|err| eyre::eyre!("failed to deserialize BLS secret key: {err:?}"))?;
    let public_key = signing_key.public_key();
    Ok(BlsKeypair::from_components(public_key, signing_key))
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct DataGatherConfig {
    #[serde(default)]
    pub addresses: Vec<SocketAddr>,
    #[serde(default)]
    pub persist_dir: Option<PathBuf>,
    #[serde(default)]
    pub clickhouse: Option<ClickhouseConfig>,
    #[serde(default)]
    pub s3: Option<S3Config>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ClickhouseConfig {
    /// Native `host:port` of the HTTP interface; the client speaks plaintext.
    pub addr: SocketAddr,
    pub database: String,
    pub user: String,
}

impl RelayConfig {
    /// Data containing [`REQUEST_AUTH_DELEGATE`] is read as a delegated auth, so an accepted value
    /// containing it could never match a plain one.
    pub fn validate_request_auth_data(&self) -> eyre::Result<()> {
        ensure!(
            !self.request_auth_data.iter().any(|data| data.contains(REQUEST_AUTH_DELEGATE)),
            "request_auth_data entries must not contain '{REQUEST_AUTH_DELEGATE}'"
        );
        Ok(())
    }

    pub fn bind_addrs(&self, port: u16) -> Vec<SocketAddr> {
        assert!(!self.bind_ips.is_empty(), "bind_ips is empty");
        assert!(
            self.bind_ips.len() == 1 || self.bind_ips.iter().all(|ip| !ip.is_unspecified()),
            "bind_ips: 0.0.0.0 cannot be combined with specific IPs: {:?}",
            self.bind_ips
        );
        self.bind_ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect()
    }

    pub fn empty_for_test() -> Self {
        Self {
            instance_id: Default::default(),
            website: Default::default(),
            postgres: Default::default(),
            simulators: Default::default(),
            beacon_clients: Default::default(),
            relays: Default::default(),
            relay_network: Default::default(),
            builders: Default::default(),
            logging: Default::default(),
            validator_preferences: Default::default(),
            router_config: Default::default(),
            target_get_payload_propagation_duration_ms: Default::default(),
            get_payload_v1_response_buffer_ms: Default::default(),
            block_merging_config: Default::default(),
            header_stream: Default::default(),
            primev_config: Default::default(),
            alert_webhook_url: Default::default(),
            alerts_config: Default::default(),
            inclusion_list: Default::default(),
            is_submission_instance: Default::default(),
            is_registration_instance: Default::default(),
            is_local_dev: Default::default(),
            cores: CoresConfig {
                auctioneer: 1,
                dealloc: None,
                tokio: vec![],
                reg_workers: vec![],
                tcp_bid_submissions_tile: 2,
                decoder: vec![4],
                decoder_tcp_only: vec![],
                top_bid: 1,
                udp_top_bid: Some(1),
                data_gatherer: 3,
                block_merging: 0,
                housekeeper: None,
                simulator: None,
                proposer_api: None,
                busy_spin: true,
            },
            gossip_payload_on_header: false,
            ip_frequency_threshold: default_ip_frequency_threshold(),
            api_port: 4040,
            tcp_port: 4041,
            api_tile_port: None,
            bind_ips: default_bind_ips(),
            tcp_max_connections: 512,
            udp_top_bid_enabled: false,
            udp_top_bid_max_connections_per_key: 5,
            snapshot_dir: None,
            data_gather: Default::default(),
            enable_flux_profiler: false,
            operator_config: None,
            blacklist_provider: None,
            request_auth_data: Vec::new(),
            gloas: GloasConfig::default(),
        }
    }
}

impl AsRef<RelayConfig> for RelayConfig {
    fn as_ref(&self) -> &RelayConfig {
        self
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct WebsiteConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub listen_address: String,
    #[serde(default)]
    pub show_config_details: bool,
    #[serde(default)]
    pub network_name: String,
    #[serde(default)]
    pub relay_url: String,
    #[serde(default)]
    pub relay_pubkey: String,
    #[serde(default)]
    pub link_beaconchain: String,
    #[serde(default)]
    pub link_etherscan: String,
    #[serde(default)]
    pub link_data_api: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct CoresConfig {
    pub auctioneer: usize,
    #[serde(default)]
    pub dealloc: Option<usize>,
    pub tokio: Vec<usize>,
    /// Registrations
    pub reg_workers: Vec<usize>,
    pub tcp_bid_submissions_tile: usize,
    /// Decode HTTP submissions, and TCP ones too when `decoder_tcp_only` is empty
    pub decoder: Vec<usize>,
    /// Decode TCP submissions only. When set, `decoder` cores take no TCP submissions
    #[serde(default)]
    pub decoder_tcp_only: Vec<usize>,
    #[serde(default)]
    pub top_bid: usize,
    /// Required when `udp_top_bid_enabled`
    #[serde(default)]
    pub udp_top_bid: Option<usize>,
    #[serde(default)]
    pub data_gatherer: usize,
    #[serde(default)]
    pub block_merging: usize,
    pub housekeeper: Option<usize>,
    /// Core for the tile exchanging requests with the simulators. Unset, it runs unpinned
    /// and sleeps between turns.
    #[serde(default)]
    pub simulator: Option<usize>,
    /// Core for the tile serving the proposer API on `api_tile_port`; required with it.
    #[serde(default)]
    pub proposer_api: Option<usize>,
    #[serde(default = "default_bool::<true>")]
    pub busy_spin: bool,
}

impl CoresConfig {
    pub fn tile(&self, core: usize) -> TileConfig {
        if self.busy_spin {
            TileConfig::new(core, None)
        } else {
            TileConfig::background(None, Some(Duration::from_millis(1)))
        }
    }
}

impl Default for WebsiteConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: 8080,
            listen_address: "0.0.0.0".to_string(),
            show_config_details: false,
            network_name: String::new(),
            relay_url: String::new(),
            relay_pubkey: String::new(),
            link_beaconchain: String::new(),
            link_etherscan: String::new(),
            link_data_api: String::new(),
        }
    }
}

pub fn load_config<R: AsRef<RelayConfig> + DeserializeOwned>() -> R {
    let start_config = StartConfig::parse();

    let file = File::open(&start_config.config)
        .unwrap_or_else(|_| panic!("unable to find config file: '{}'", start_config.config));

    let config: R = serde_yaml::from_reader(file).expect("failed to parse config file");

    unsafe {
        LOCAL_DEV = config.as_ref().is_local_dev;
    }

    config
}

pub fn expect_env_var(env_var: &str) -> String {
    env::var(env_var).unwrap_or_else(|_| panic!("{env_var} should be set"))
}

pub fn load_keypair() -> BlsKeypair {
    let signing_key_str = expect_env_var("RELAY_KEY");
    parse_bls_keypair(&signing_key_str).expect("invalid RELAY_KEY")
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct PostgresConfig {
    pub hostname: String,
    #[serde(default = "default_u16::<5432>")]
    pub port: u16,
    pub db_name: String,
    pub user: String,
    pub region: i16,
    pub region_name: String,
    /// Overrides deadpool's default pool size (`physical_cpu_count * 4`) for both the
    /// normal and high-priority pools. Without this, pool size scales with the host's
    /// core count, which can let a single instance consume a large share of Postgres's
    /// `max_connections` on beefier machines.
    #[serde(default)]
    pub pool_size: Option<usize>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct BlockMergingConfig {
    /// Flag to enable this feature.
    #[serde(default = "default_bool::<false>")]
    pub is_enabled: bool,
    /// Maximum amount by which a merged bid's base may predate the latest bid from the same
    /// builder before the merged bid is considered stale.
    #[serde(default = "default_u64::<50>")]
    pub max_merged_bid_age_ms: u64,
    /// Per-`builder_id` override of `max_merged_bid_age_ms`. A builder whose id is absent,
    /// or that has no `builder_id`, uses the global value.
    #[serde(default)]
    pub max_merged_bid_age_ms_by_builder: FxHashMap<String, u64>,
    /// Testing-only: marks every decoded submission as mergeable, without builders having to
    /// submit real merge data themselves.
    #[serde(default = "default_bool::<false>")]
    pub mark_all_txs_mergeable: bool,
    /// Whether `get_header` serves merged blocks to the proposer. Only sets the startup value
    /// of `LocalCache`'s live toggle (see `enable_merged_headers`/`disable_merged_headers`) —
    /// a production safety valve that can be flipped via the admin API if merging misbehaves,
    /// without affecting builder submissions or the merging process itself.
    #[serde(default = "default_bool::<true>")]
    pub serve_merged_headers: bool,
    /// Builder pubkeys that get merged headers served in `get_header` even when
    /// `serve_merged_headers` is disabled globally. Lets specific builders opt in to merged
    /// headers ahead of a broader rollout, without flipping the safety valve for everyone.
    #[serde(default)]
    pub serve_merged_headers_allowlist: FxHashSet<BlsPublicKeyBytes>,
    /// Builder pubkeys whose merge data is dropped at decode time. Keeps a builder that submits
    /// bad merge data out of the merge order pool, without stopping its normal submissions.
    #[serde(default)]
    pub merge_data_denylist: FxHashSet<BlsPublicKeyBytes>,
    /// Builder-side merging over TCP. Tile is only spawned if set.
    #[serde(default)]
    pub tcp: Option<BlockMergingTcpConfig>,
}

impl BlockMergingConfig {
    /// `mark_all_txs_mergeable` is a testing-only override that fabricates merge eligibility,
    /// so it must never be combined with actually serving merged headers to proposers.
    pub fn validate(&self) -> eyre::Result<()> {
        ensure!(
            !self.mark_all_txs_mergeable || !self.serve_merged_headers,
            "serve_merged_headers must be false when mark_all_txs_mergeable is enabled"
        );
        Ok(())
    }

    /// Staleness bound for a merge whose base block came from `builder_id`.
    pub fn max_merged_bid_age_ms_for(&self, builder_id: Option<&str>) -> u64 {
        builder_id
            .and_then(|id| self.max_merged_bid_age_ms_by_builder.get(id).copied())
            .unwrap_or(self.max_merged_bid_age_ms)
    }

    pub fn is_merge_data_denied(&self, builder_pubkey: &BlsPublicKeyBytes) -> bool {
        self.merge_data_denylist.contains(builder_pubkey)
    }

    pub fn is_builder_collateralized(&self, builder_coinbase: Address) -> bool {
        self.tcp.as_ref().is_some_and(|tcp| {
            tcp.builder_collaterals.iter().any(|c| c.builder_coinbase == builder_coinbase)
        })
    }

    /// Auto-opts collateralized builders into append-only merging, only while merged headers
    /// are not served.
    pub fn treat_as_append_only(&self, builder_coinbase: Address) -> bool {
        !self.serve_merged_headers && self.is_builder_collateralized(builder_coinbase)
    }
}

/// Mirrors `RelayConfigV1` fields; kept local so helix-common does not depend
/// on helix-tcp-types.
#[derive(Serialize, Deserialize, Clone)]
pub struct BlockMergingTcpConfig {
    /// The single merging builder this relay dials.
    pub builder: MergingBuilderEndpoint,
    pub relay_fee_recipient: Address,
    pub multisend_contract: Address,
    pub relay_bps: u64,
    pub merged_builder_bps: u64,
    pub winning_builder_bps: u64,
    #[serde(default = "default_u64::<140_000>")]
    pub distribution_gas_limit: u64,
    pub builder_collaterals: Vec<MergingBuilderCollateral>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct MergingBuilderEndpoint {
    pub addr: std::net::SocketAddr,
    /// UUID api key, validated by the builder on registration.
    pub api_key: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct MergingBuilderCollateral {
    pub builder_coinbase: Address,
    pub collateral_safe: Address,
}

pub const fn default_u16<const U: u16>() -> u16 {
    U
}

pub const fn default_bool<const B: bool>() -> bool {
    B
}

pub const fn default_usize<const U: usize>() -> usize {
    U
}

pub const fn default_u64<const D: u64>() -> u64 {
    D
}

const DEFAULT_IP_FREQUENCY_THRESHOLD: f64 = 0.2;

const fn default_ip_frequency_threshold() -> f64 {
    DEFAULT_IP_FREQUENCY_THRESHOLD
}

fn default_bind_ips() -> Vec<IpAddr> {
    vec![IpAddr::V4(Ipv4Addr::UNSPECIFIED)]
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AlertsConfig {
    pub telegram_bot_token: String,
    #[serde(default)]
    pub merged_blocks_chat_ids: Vec<ChatId>,
    /// Shared demotion channel, receives all demotions.
    #[serde(default)]
    pub demotion_chat_id: Option<ChatId>,
    /// Extra demotion channel per builder, keyed by builder_id.
    #[serde(default)]
    pub builder_demotion_chat_ids: FxHashMap<String, ChatId>,
    pub relay_url: String,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct SimulatorConfig {
    pub url: String,
    #[serde(default = "default_namespace")]
    pub namespace: String,
    /// roughly number of cores on simulator
    #[serde(default = "default_usize::<32>")]
    pub max_concurrent_tasks: usize,
    /// If set, use the SSZ binary endpoint at this URL instead of JSON-RPC
    pub ssz_url: Option<String>,
}

fn default_namespace() -> String {
    "flashbots".to_string()
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BeaconClientConfig {
    pub url: Url,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct RelayGossipConfig {
    pub url: String,
}

#[derive(Default, Serialize, Deserialize, Clone)]
pub struct RelayNetworkConfig {
    /// Whether functionality is enabled or not
    #[serde(default = "default_bool::<false>")]
    pub is_enabled: bool,
    /// Information on known peers
    #[serde(default)]
    pub peers: Vec<RelayNetworkPeerConfig>,
    /// Duration until the first cutoff point on the slot (t_1),
    /// when we compute an inclusion list based on the ones
    /// broadcasted by our peers and broadcast it to them.
    /// Should be lower than [`Self::cutoff_2_ms`]
    ///
    /// See the network's IL module documentation for more details.
    #[serde(default = "default_u64::<2000>")]
    pub cutoff_1_ms: u64,
    /// Duration until the second cutoff point in the slot (t_2),
    /// when we compute the final inclusion list for the slot.
    /// Should be higher than [`Self::cutoff_1_ms`]
    ///
    /// See the network's IL module documentation for more details.
    #[serde(default = "default_u64::<4000>")]
    pub cutoff_2_ms: u64,
}

impl RelayNetworkConfig {
    /// Validates config is sane
    pub fn validate(&self) {
        let mut peer_pubkeys =
            FxHashSet::with_capacity_and_hasher(self.peers.len(), Default::default());
        for peer in &self.peers {
            peer.validate();
            let pubkey = peer.pubkey;
            assert!(!peer_pubkeys.contains(&pubkey), "duplicate peer pubkey found: {pubkey}");
            peer_pubkeys.insert(pubkey);
        }
        assert!(self.cutoff_1_ms < self.cutoff_2_ms, "cutoff_1_ms must be less than cutoff_2_ms");
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct RelayNetworkPeerConfig {
    /// The URL of the peer.
    /// A valid URL is of the form 'ws://<peer-url>'
    pub url: Option<Url>,
    /// The BLS public key of the peer, to verify its identity.
    pub pubkey: BlsPublicKeyBytes,
}

impl RelayNetworkPeerConfig {
    fn validate(&self) {
        // Verify serialized public key is valid
        let _deserialized_pubkey = BlsPublicKey::deserialize(self.pubkey.as_ref())
            .inspect_err(
                |e| error!(err=?e, pubkey=%self.pubkey, "failed to deserialize peer pubkey"),
            )
            .expect("pubkey should be valid");

        if let Some(url) = &self.url {
            let has_ws_scheme = ["ws", "wss"].contains(&url.scheme());
            let has_port = url.port().is_some();
            assert!(
                has_ws_scheme || has_port,
                "peer URL must have ws/wss scheme or a specific port"
            );
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct BuilderConfig {
    pub pub_key: BlsPublicKeyBytes,
    pub builder_info: BuilderInfo,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct PrimevConfig {
    pub builder_url: String,
    pub builder_contract: String,
    pub validator_url: String,
    pub validator_contract: String,
}

#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(tag = "type")]
pub enum LoggingConfig {
    #[default]
    Console,
    File {
        dir_path: PathBuf,
        file_name: String,
        /// OpenTelemetry server URL
        otlp_server: Option<Url>,
    },
}

// FIXME
impl LoggingConfig {
    pub fn dir_path(&self) -> Option<PathBuf> {
        match self {
            LoggingConfig::Console => None,
            LoggingConfig::File { dir_path, .. } => Some(dir_path.clone()),
        }
    }
}

#[derive(Parser, Debug, Clone, Default, Serialize, Deserialize)]
#[clap(name = "basic")]
pub struct StartConfig {
    #[clap(long, default_value = "config.yml")]
    pub config: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RouterConfig {
    #[serde(default)]
    pub enabled_routes: Vec<RouteInfo>,
    /// On receipt of a shutdown signal, milliseconds to wait after shutting down health endpoint
    /// and before terminating.
    #[serde(default = "default_u64::<12_000>")]
    pub shutdown_delay_ms: u64,
}

impl RouterConfig {
    // Function to resolve condensed variants and replace them with real routes
    pub fn resolve_condensed_routes(&mut self) {
        if self.enabled_routes.is_empty() {
            // If no routes are enabled, enable all real routes
            self.extend([Route::BuilderApi, Route::ProposerApi, Route::DataApi]);
        } else if self.contains(Route::All) {
            // If All is present, replace it with all real routes
            self.remove(&Route::All);
            self.extend([Route::BuilderApi, Route::ProposerApi, Route::DataApi]);
        }

        // Replace BuilderApi, ProposerApi, DataApi with their real routes
        self.replace_condensed_with_real(Route::BuilderApi, &[
            Route::GetValidators,
            Route::SubmitBlock,
            Route::GetTopBid,
            Route::GetTopBidV2,
            Route::GetInclusionList,
            Route::PromoteBuilder,
            Route::BidCaps,
            Route::UltrasoundBidCaps,
        ]);

        self.replace_condensed_with_real(Route::ProposerApi, &[
            Route::Status,
            Route::RegisterValidators,
            Route::GetHeader,
            Route::HeaderStream,
            Route::GetPayload,
            Route::GetPayloadV2,
            Route::GetExecutionPayloadBid,
            Route::ExecutionPayloadBidStream,
            Route::SubmitBuilderPreferences,
            Route::SubmitSignedBeaconBlock,
        ]);

        self.replace_condensed_with_real(Route::DataApi, &[
            Route::ProposerPayloadDelivered,
            Route::ProposerHeaderDelivered,
            Route::BuilderBidsReceived,
            Route::ValidatorRegistration,
            Route::DataAdjustments,
            Route::MergedBlocks,
            Route::MergedTxs,
        ]);
    }

    pub fn enable_relay_network(&mut self) {
        self.extend([Route::RelayNetwork]);
    }

    fn contains(&self, route: Route) -> bool {
        self.enabled_routes.iter().map(|x| x.route).collect::<FxHashSet<_>>().contains(&route)
    }

    fn remove(&mut self, route: &Route) {
        self.enabled_routes.retain(|x| x.route != *route);
    }

    fn extend(&mut self, routes: impl IntoIterator<Item = Route>) {
        for route in routes {
            if !self.contains(route) {
                self.enabled_routes.push(RouteInfo { route, rate_limit: None });
            }
        }
    }

    fn replace_condensed_with_real(&mut self, special_variant: Route, real_routes: &[Route]) {
        if self.contains(special_variant) {
            self.remove(&special_variant);
            self.extend(real_routes.iter().cloned());
        }
    }

    /// Validate routes, returns true if the bid sorter should be started
    pub fn validate_bid_sorter(&self) -> eyre::Result<bool> {
        let routes = self.enabled_routes.iter().map(|r| r.route).collect::<Vec<_>>();

        if routes.contains(&Route::All) {
            return Ok(true);
        }

        let is_get_header_instance = routes.contains(&Route::ProposerApi) ||
            routes.contains(&Route::GetHeader) ||
            routes.contains(&Route::HeaderStream) ||
            routes.contains(&Route::GetExecutionPayloadBid) ||
            routes.contains(&Route::ExecutionPayloadBidStream);
        let is_submission_instance =
            routes.contains(&Route::BuilderApi) || routes.contains(&Route::SubmitBlock);

        if is_get_header_instance {
            ensure!(
                is_submission_instance,
                "relay is serving headers so should have submissions enabled"
            );
            ensure!(
                routes.contains(&Route::BuilderApi) || routes.contains(&Route::GetTopBid),
                "routes should have get_top_bid enabled"
            );

            Ok(true)
        } else if is_submission_instance {
            ensure!(
                is_get_header_instance,
                "relay is receiving blocks so should have get_header enabled"
            );
            ensure!(
                routes.contains(&Route::BuilderApi) || routes.contains(&Route::GetTopBid),
                "routes should have get_top_bid enabled"
            );

            Ok(true)
        } else {
            Ok(false)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteInfo {
    pub route: Route,
    pub rate_limit: Option<RateLimitInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimitInfo {
    // Interval after which one element of the quota is replenished in milliseconds
    pub replenish_ms: u64,
    // The quota size that defines how many requests can occur before being rate limited and
    // clients have to wait until the elements of the quota are replenished
    pub burst_size: u32,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum Route {
    All,
    BuilderApi,
    ProposerApi,
    DataApi,
    GetValidators,
    SubmitBlock,
    GetTopBid,
    GetTopBidV2,
    Status,
    RegisterValidators,
    GetHeader,
    HeaderStream,
    GetPayload,
    GetPayloadV2,
    ProposerPayloadDelivered,
    ProposerPayloadDeliveredV2,
    ProposerHeaderDelivered,
    BuilderBidsReceived,
    BuilderBidsReceivedV2,
    ValidatorRegistration,
    GetInclusionList,
    RelayNetwork,
    DataAdjustments,
    MergedBlocks,
    MergedTxs,
    PromoteBuilder,
    Blacklist,
    GetExecutionPayloadBid,
    ExecutionPayloadBidStream,
    SubmitBuilderPreferences,
    SubmitSignedBeaconBlock,
    BidCaps,
    UltrasoundBidCaps,
}

impl Route {
    pub fn path(&self) -> String {
        match self {
            Route::GetValidators => format!("{PATH_BUILDER_API}{PATH_GET_VALIDATORS}"),
            Route::SubmitBlock => format!("{PATH_BUILDER_API}{PATH_SUBMIT_BLOCK}"),
            Route::GetTopBid => format!("{PATH_BUILDER_API}{PATH_GET_TOP_BID}"),
            Route::GetTopBidV2 => format!("{PATH_BUILDER_API_V2}{PATH_GET_TOP_BID}"),
            Route::PromoteBuilder => format!("{PATH_BUILDER_API_V2}{PATH_PROMOTE_BUILDER}"),
            Route::GetInclusionList => format!("{PATH_BUILDER_API}{PATH_GET_INCLUSION_LIST}"),
            Route::BidCaps => format!("{PATH_BUILDER_API}{PATH_BID_CAPS}"),
            Route::UltrasoundBidCaps => format!("{PATH_ULTRASOUND_BUILDER_API}{PATH_BID_CAPS}"),
            Route::Status => format!("{PATH_PROPOSER_API}{PATH_STATUS}"),
            Route::RegisterValidators => format!("{PATH_PROPOSER_API}{PATH_REGISTER_VALIDATORS}"),
            Route::GetHeader => format!("{PATH_PROPOSER_API}{PATH_GET_HEADER}"),
            Route::HeaderStream => format!("{PATH_PROPOSER_API}{PATH_HEADER_STREAM}"),
            Route::GetPayload => format!("{PATH_PROPOSER_API}{PATH_GET_PAYLOAD}"),
            Route::GetPayloadV2 => format!("{PATH_PROPOSER_API_V2}{PATH_GET_PAYLOAD}"),
            Route::GetExecutionPayloadBid => {
                format!("{PATH_PROPOSER_API}{PATH_GET_EXECUTION_PAYLOAD_BID}")
            }
            Route::ExecutionPayloadBidStream => {
                format!("{PATH_PROPOSER_API}{PATH_EXECUTION_PAYLOAD_BID_STREAM}")
            }
            Route::SubmitBuilderPreferences => {
                format!("{PATH_PROPOSER_API}{PATH_SUBMIT_BUILDER_PREFERENCES}")
            }
            Route::SubmitSignedBeaconBlock => {
                format!("{PATH_PROPOSER_API}{PATH_SUBMIT_SIGNED_BEACON_BLOCK}")
            }
            Route::ProposerPayloadDelivered => {
                format!("{PATH_DATA_API}{PATH_PROPOSER_PAYLOAD_DELIVERED}")
            }
            Route::ProposerPayloadDeliveredV2 => {
                format!("{PATH_DATA_API_V2}{PATH_PROPOSER_PAYLOAD_DELIVERED}")
            }
            Route::ProposerHeaderDelivered => {
                format!("{PATH_DATA_API}{PATH_PROPOSER_HEADER_DELIVERED}")
            }
            Route::BuilderBidsReceived => format!("{PATH_DATA_API}{PATH_BUILDER_BIDS_RECEIVED}"),
            Route::BuilderBidsReceivedV2 => {
                format!("{PATH_DATA_API_V2}{PATH_BUILDER_BIDS_RECEIVED}")
            }
            Route::ValidatorRegistration => format!("{PATH_DATA_API}{PATH_VALIDATOR_REGISTRATION}"),
            Route::DataAdjustments => format!("{PATH_DATA_API}{PATH_DATA_ADJUSTMENTS}"),
            Route::MergedBlocks => format!("{PATH_DATA_API}{PATH_MERGED_BLOCKS}"),
            Route::MergedTxs => format!("{PATH_DATA_API}{PATH_MERGED_TXS}"),
            Route::All => panic!("All is not a real route"),
            Route::BuilderApi => panic!("BuilderApi is not a real route"),
            Route::ProposerApi => panic!("ProposerApi is not a real route"),
            Route::DataApi => panic!("DataApi is not a real route"),
            Route::RelayNetwork => PATH_RELAY_NETWORK.to_string(),
            Route::Blacklist => PATH_BLACKLIST.to_string(),
        }
    }
}

fn default_duration() -> u64 {
    1000
}

fn default_get_payload_v1_response_buffer_ms() -> u64 {
    800
}

#[derive(Serialize, Deserialize, Clone)]
pub struct S3Config {
    pub bucket: String,
    pub region: String,
    /// `host:port` of the endpoint, resolved once at startup.
    pub endpoint: String,
    #[serde(default = "default_bool::<true>")]
    pub tls: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct InclusionListConfig {
    pub node_url: Url,
    pub relay_address: Address,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub enum OperatorP2pMode {
    #[default]
    On,
    Off,
}

/// Phases of the shared optimistic spec. Each phase is a superset of the one before.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PromotionMode {
    /// Record pool state and publish it. `builder_info` stays the authority for admission.
    #[default]
    Observe,
    /// Pool state gates admission: derived status, and collateral net of reservations. Gross
    /// backing is this operator group's contribution only.
    Follow,
    /// As `Follow`, and gross backing sums one contribution per operator group.
    Share,
}

impl PromotionMode {
    /// True once pool state, rather than `builder_info`, decides optimistic admission.
    pub fn applies(&self) -> bool {
        matches!(self, Self::Follow | Self::Share)
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct OperatorConfig {
    pub quic_port: u16,
    pub operators: Vec<Operator>,
    #[serde(default)]
    pub mode: OperatorP2pMode,
    /// Operator group or company.
    #[serde(default)]
    pub operator_group: Option<String>,
    #[serde(default)]
    pub promotion_mode: PromotionMode,
    #[serde(default)]
    pub dropped_pool_ids: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HeaderStreamConfig {
    /// How long to stream for, ending at the client's `X-Timeout-Ms` deadline.
    #[serde(default = "default_u64::<300>")]
    pub stream_for_ms: u64,
    /// Interval between bid updates.
    #[serde(default = "default_u64::<5>")]
    pub interval_ms: u64,
    pub admit_all: bool,
}

impl Default for HeaderStreamConfig {
    fn default() -> Self {
        Self { stream_for_ms: 300, interval_ms: 5, admit_all: false }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Absent from config, the override map is empty and every builder keeps the global bound.
    #[test]
    fn max_merged_bid_age_falls_back_to_the_global_bound() {
        let mut config = BlockMergingConfig { max_merged_bid_age_ms: 250, ..Default::default() };
        config.max_merged_bid_age_ms_by_builder.insert("slow-builder".to_owned(), 600);

        assert_eq!(config.max_merged_bid_age_ms_for(Some("slow-builder")), 600);
        assert_eq!(config.max_merged_bid_age_ms_for(Some("other")), 250);
        assert_eq!(config.max_merged_bid_age_ms_for(None), 250);
    }

    #[test]
    fn request_auth_data_cannot_contain_the_delegation_marker() {
        let mut config = RelayConfig::empty_for_test();
        for (data, valid) in [
            (&["relay.example.com"][..], true),
            (&["relay.example.com", "relay.example.com?delegate=x"], false),
        ] {
            config.request_auth_data = data.iter().map(|d| d.to_string()).collect();
            assert_eq!(config.validate_request_auth_data().is_ok(), valid, "{data:?}");
        }
    }

    #[test]
    fn test_ip_frequency_threshold_config_default_and_override() {
        let threshold_key = serde_yaml::Value::String("ip_frequency_threshold".to_owned());
        let mut value = serde_yaml::to_value(RelayConfig::empty_for_test()).unwrap();
        value.as_mapping_mut().unwrap().remove(&threshold_key);

        let default_config: RelayConfig = serde_yaml::from_value(value.clone()).unwrap();
        assert_eq!(default_config.ip_frequency_threshold, DEFAULT_IP_FREQUENCY_THRESHOLD);

        value.as_mapping_mut().unwrap().insert(threshold_key, serde_yaml::to_value(0.5).unwrap());
        let overridden_config: RelayConfig = serde_yaml::from_value(value).unwrap();
        assert_eq!(overridden_config.ip_frequency_threshold, 0.5);
    }

    fn create_router_config(routes: Vec<Route>) -> RouterConfig {
        RouterConfig {
            enabled_routes: routes
                .into_iter()
                .map(|route| RouteInfo { route, rate_limit: None })
                .collect(),
            shutdown_delay_ms: 12_000,
        }
    }

    #[test]
    fn test_validate_bid_sorter_empty_routes() {
        let config = create_router_config(vec![]);

        let result = config.validate_bid_sorter();
        assert!(result.is_ok());
        assert!(!result.unwrap());
    }

    #[test]
    fn test_validate_bid_sorter_all_route() {
        let config = create_router_config(vec![Route::All]);

        let result = config.validate_bid_sorter();
        assert!(result.is_ok());
        assert!(result.unwrap());
    }

    #[test]
    fn test_validate_bid_sorter_valid_get_header_instance() {
        let config =
            create_router_config(vec![Route::GetHeader, Route::SubmitBlock, Route::GetTopBid]);

        let result = config.validate_bid_sorter();
        assert!(result.is_ok());
        assert!(result.unwrap());
    }

    #[test]
    fn test_validate_bid_sorter_valid_proposer_api_instance() {
        let config = create_router_config(vec![Route::ProposerApi, Route::BuilderApi]);

        let result = config.validate_bid_sorter();
        assert!(result.is_ok());
        assert!(result.unwrap());
    }

    #[test]
    fn test_validate_bid_sorter_get_header_without_submission() {
        let config = create_router_config(vec![Route::GetHeader, Route::GetTopBid]);

        let result = config.validate_bid_sorter();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("relay is serving headers so should have submissions enabled")
        );
    }

    #[test]
    fn test_validate_bid_sorter_submission_without_get_header() {
        let config = create_router_config(vec![Route::SubmitBlock, Route::GetTopBid]);

        let result = config.validate_bid_sorter();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("relay is receiving blocks so should have get_header enabled")
        );
    }

    #[test]
    fn test_validate_bid_sorter_get_header_without_top_bid() {
        let config = create_router_config(vec![Route::GetHeader, Route::SubmitBlock]);

        let result = config.validate_bid_sorter();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("routes should have get_top_bid enabled"));
    }

    #[test]
    fn test_validate_bid_sorter_submission_without_top_bid() {
        let config = create_router_config(vec![Route::SubmitBlock, Route::GetHeader]);

        let result = config.validate_bid_sorter();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("routes should have get_top_bid enabled"));
    }

    #[test]
    fn test_validate_bid_sorter_data_api_only() {
        let config = create_router_config(vec![Route::DataApi, Route::ProposerPayloadDelivered]);

        let result = config.validate_bid_sorter();
        assert!(result.is_ok());
        assert!(!result.unwrap());
    }

    #[test]
    fn test_is_builder_collateralized() {
        let coinbase = Address::repeat_byte(1);
        let other = Address::repeat_byte(2);

        let no_tcp_config = BlockMergingConfig::default();
        assert!(!no_tcp_config.is_builder_collateralized(coinbase));

        let config = BlockMergingConfig {
            tcp: Some(BlockMergingTcpConfig {
                builder: MergingBuilderEndpoint {
                    addr: "127.0.0.1:1234".parse().unwrap(),
                    api_key: String::new(),
                },
                relay_fee_recipient: Address::ZERO,
                multisend_contract: Address::ZERO,
                relay_bps: 0,
                merged_builder_bps: 0,
                winning_builder_bps: 0,
                distribution_gas_limit: 140_000,
                builder_collaterals: vec![MergingBuilderCollateral {
                    builder_coinbase: coinbase,
                    collateral_safe: Address::ZERO,
                }],
            }),
            ..Default::default()
        };

        assert!(config.is_builder_collateralized(coinbase));
        assert!(!config.is_builder_collateralized(other));
    }

    #[test]
    fn test_treat_as_append_only_only_when_merged_headers_are_not_served() {
        let coinbase = Address::repeat_byte(1);
        let other = Address::repeat_byte(2);

        let mut config = BlockMergingConfig {
            tcp: Some(BlockMergingTcpConfig {
                builder: MergingBuilderEndpoint {
                    addr: "127.0.0.1:1234".parse().unwrap(),
                    api_key: String::new(),
                },
                relay_fee_recipient: Address::ZERO,
                multisend_contract: Address::ZERO,
                relay_bps: 0,
                merged_builder_bps: 0,
                winning_builder_bps: 0,
                distribution_gas_limit: 140_000,
                builder_collaterals: vec![MergingBuilderCollateral {
                    builder_coinbase: coinbase,
                    collateral_safe: Address::ZERO,
                }],
            }),
            serve_merged_headers: false,
            ..Default::default()
        };

        assert!(config.treat_as_append_only(coinbase));
        assert!(!config.treat_as_append_only(other));

        config.serve_merged_headers = true;
        assert!(!config.treat_as_append_only(coinbase));
        assert!(!config.treat_as_append_only(other));
    }

    /// A config the relay cannot parse crash-loops it on start, so the exact YAML
    /// shape the deployed file uses has to be pinned here.
    #[test]
    fn the_file_logging_shape_parses() {
        let yaml = "
type: File
dir_path: /app/logs
file_name: titan_relay.log
otlp_server: null
";
        let parsed: LoggingConfig = serde_yaml::from_str(yaml).expect("deployed shape must parse");

        match parsed {
            LoggingConfig::File { dir_path, file_name, otlp_server } => {
                assert_eq!(dir_path, PathBuf::from("/app/logs"));
                assert_eq!(file_name, "titan_relay.log");
                assert!(otlp_server.is_none());
            }
            LoggingConfig::Console => panic!("parsed as Console"),
        }
    }
}
