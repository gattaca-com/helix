use std::{
    sync::Arc,
    task::Poll,
    time::{Duration, Instant},
};

use helix_common::{
    beacon::{
        MultiBeaconClient,
        beacon_client::BeaconClient,
        types::{
            BeaconBuilderEntry, BeaconHeaderData, BeaconResponse, BuilderPendingPayment,
            BuilderPendingWithdrawal, FinalityCheckpoints,
        },
    },
    chain_info::ChainInfo,
    http::client::{HttpClient, PendingResponse},
};
use helix_types::{ForkName, Slot};
use serde::{Serialize, de::DeserializeOwned};
use tracing::{info, warn};

use crate::auctioneer::{GloasBuilderIdentity, IdentityStanding};

const STAKE_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const STAKE_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const MIN_POLL_INTERVAL: Duration = Duration::from_millis(250);

enum RequestSlot<T> {
    Pending(Box<PendingResponse>),
    Done(T),
}

impl<T: Serialize + DeserializeOwned> RequestSlot<T> {
    fn poll(&mut self) -> Result<bool, String> {
        let Self::Pending(req) = self else {
            return Ok(true);
        };
        match req.poll_json::<BeaconResponse<T>>() {
            Poll::Pending => Ok(false),
            Poll::Ready(Ok(resp)) => {
                *self = Self::Done(resp.data);
                Ok(true)
            }
            Poll::Ready(Err(err)) => Err(err.to_string()),
        }
    }

    fn into_done(self) -> Option<T> {
        match self {
            Self::Done(v) => Some(v),
            Self::Pending(_) => None,
        }
    }
}

struct StatePoll {
    state_slot: u64,
    builders: RequestSlot<Vec<BeaconBuilderEntry>>,
    finality: RequestSlot<FinalityCheckpoints>,
    payments: RequestSlot<Vec<BuilderPendingPayment>>,
    withdrawals: RequestSlot<Vec<BuilderPendingWithdrawal>>,
}

enum PollPhase {
    Header { client: Arc<BeaconClient>, req: Box<PendingResponse> },
    State(Box<StatePoll>),
}

/// Non-blocking beacon-API poller for Gloas CL builder standings (relay + mapped wallets).
///
/// Each poll pins all state reads to a single `state_root` obtained from `headers/head` so
/// builder balances, finality, pending payments, and pending withdrawals come from one
/// consistent beacon state.
pub(crate) struct GloasStakePoller {
    poll_interval: Duration,
    next_poll: Instant,
    beacon_offset: usize,
    phase: Option<PollPhase>,
    last_relay_status: Option<(Option<u64>, bool)>,
}

impl GloasStakePoller {
    pub fn new(poll_interval: Duration) -> Self {
        Self {
            poll_interval: poll_interval.max(MIN_POLL_INTERVAL),
            next_poll: Instant::now(),
            beacon_offset: 0,
            phase: None,
            last_relay_status: None,
        }
    }

    /// Schedules an immediate refresh on the next poll cycle when idle (e.g. on a new slot).
    pub fn trigger_soon(&mut self) {
        if self.phase.is_none() {
            self.next_poll = Instant::now();
        }
    }

    pub fn poll(
        &mut self,
        http_client: &HttpClient,
        beacon_client: &MultiBeaconClient,
        chain_info: &ChainInfo,
        head_slot: Slot,
        identity: &GloasBuilderIdentity,
    ) {
        if beacon_client.beacon_clients.is_empty() {
            return;
        }
        if chain_info.fork_at_slot(head_slot) != ForkName::Gloas &&
            chain_info.fork_at_slot(head_slot + 1) != ForkName::Gloas
        {
            return;
        }

        if let Some(phase) = self.phase.take() {
            match phase {
                PollPhase::Header { client, mut req } => {
                    match req.poll_json::<BeaconResponse<BeaconHeaderData>>() {
                        Poll::Pending => {
                            self.phase = Some(PollPhase::Header { client, req });
                        }
                        Poll::Ready(Ok(resp)) => {
                            let state_slot = resp.data.header.message.slot;
                            let state_root = resp.data.header.message.state_root;
                            let pubkeys: Vec<String> = identity
                                .all_staked_pubkeys()
                                .into_iter()
                                .map(|pk| pk.to_string())
                                .collect();
                            let body = serde_json::json!({ "ids": pubkeys }).to_string();
                            let started = (|| {
                                let builders_url = client
                                    .config
                                    .url
                                    .join(&format!("eth/v1/beacon/states/{state_root}/builders"))
                                    .map_err(|e| e.to_string())?;
                                let finality_url = client
                                    .config
                                    .url
                                    .join(&format!(
                                        "eth/v1/beacon/states/{state_root}/finality_checkpoints"
                                    ))
                                    .map_err(|e| e.to_string())?;
                                let payments_url = client
                                    .config
                                    .url
                                    .join(&format!(
                                        "eth/v1/beacon/states/{state_root}/builder_pending_payments"
                                    ))
                                    .map_err(|e| e.to_string())?;
                                let withdrawals_url = client
                                    .config
                                    .url
                                    .join(&format!(
                                        "eth/v1/beacon/states/{state_root}/builder_pending_withdrawals"
                                    ))
                                    .map_err(|e| e.to_string())?;

                                let builders = http_client
                                    .post(&builders_url, body.into())
                                    .map_err(|e| e.to_string())?
                                    .with_timeout(STAKE_REQUEST_TIMEOUT);
                                let finality = http_client
                                    .get(&finality_url)
                                    .map_err(|e| e.to_string())?
                                    .with_timeout(STAKE_REQUEST_TIMEOUT);
                                let payments = http_client
                                    .get(&payments_url)
                                    .map_err(|e| e.to_string())?
                                    .with_timeout(STAKE_REQUEST_TIMEOUT);
                                let withdrawals = http_client
                                    .get(&withdrawals_url)
                                    .map_err(|e| e.to_string())?
                                    .with_timeout(STAKE_REQUEST_TIMEOUT);
                                Ok::<_, String>(PollPhase::State(Box::new(StatePoll {
                                    state_slot,
                                    builders: RequestSlot::Pending(Box::new(builders)),
                                    finality: RequestSlot::Pending(Box::new(finality)),
                                    payments: RequestSlot::Pending(Box::new(payments)),
                                    withdrawals: RequestSlot::Pending(Box::new(withdrawals)),
                                })))
                            })();

                            match started {
                                Ok(next) => self.phase = Some(next),
                                Err(err) => {
                                    warn!(%err, "failed to start Gloas stake state queries");
                                    self.on_failure(beacon_client.beacon_clients.len());
                                }
                            }
                        }
                        Poll::Ready(Err(err)) => {
                            warn!(%err, "failed to fetch beacon head header for Gloas stake poll");
                            self.on_failure(beacon_client.beacon_clients.len());
                        }
                    }
                }
                PollPhase::State(mut state) => {
                    let state_slot = state.state_slot;
                    let result = (|| {
                        let b_done = state.builders.poll()?;
                        let f_done = state.finality.poll()?;
                        let p_done = state.payments.poll()?;
                        let w_done = state.withdrawals.poll()?;
                        Ok::<bool, String>(b_done && f_done && p_done && w_done)
                    })();

                    match result {
                        Ok(false) => {
                            self.phase = Some(PollPhase::State(state));
                        }
                        Ok(true) => {
                            let builders = state.builders.into_done().expect("builders done");
                            let finality = state.finality.into_done().expect("finality done");
                            let payments = state.payments.into_done().expect("payments done");
                            let withdrawals =
                                state.withdrawals.into_done().expect("withdrawals done");
                            let pubkeys = identity.all_staked_pubkeys();
                            let standings = IdentityStanding::from_beacon_state(
                                &pubkeys,
                                &builders,
                                finality.finalized.epoch,
                                &payments,
                                &withdrawals,
                                chain_info.spec.min_deposit_amount,
                            );
                            identity.update_standings(state_slot, &standings);

                            let relay_status = (standings[0].builder_index, standings[0].active);
                            if self.last_relay_status != Some(relay_status) {
                                match relay_status {
                                    (Some(builder_index), active) => info!(
                                        builder_index,
                                        active,
                                        spendable_gwei = standings[0].spendable_gwei,
                                        state_slot,
                                        "updated relay Gloas builder standing"
                                    ),
                                    (None, _) => {
                                        warn!(
                                            state_slot,
                                            "relay key is not in the Gloas builder registry"
                                        )
                                    }
                                }
                                self.last_relay_status = Some(relay_status);
                            }

                            self.beacon_offset = 0;
                            self.next_poll = Instant::now() +
                                if standings[0].active {
                                    self.poll_interval
                                } else {
                                    STAKE_RETRY_INTERVAL
                                };
                        }
                        Err(err) => {
                            warn!(%err, state_slot, "failed to poll Gloas CL stake state");
                            self.on_failure(beacon_client.beacon_clients.len());
                        }
                    }
                }
            }
            return;
        }

        if Instant::now() < self.next_poll {
            return;
        }

        let len = beacon_client.beacon_clients.len();
        let Some(client) =
            beacon_client.beacon_clients_by_last_response().nth(self.beacon_offset % len)
        else {
            return;
        };
        match client
            .config
            .url
            .join("eth/v1/beacon/headers/head")
            .map_err(|e| e.to_string())
            .and_then(|url| http_client.get(&url).map_err(|e| e.to_string()))
        {
            Ok(req) => {
                self.phase = Some(PollPhase::Header {
                    client: client.clone(),
                    req: Box::new(req.with_timeout(STAKE_REQUEST_TIMEOUT)),
                });
            }
            Err(err) => {
                warn!(%err, "failed to start Gloas head header request");
                self.on_failure(len);
            }
        }
    }

    fn on_failure(&mut self, num_beacons: usize) {
        self.beacon_offset = (self.beacon_offset + 1) % num_beacons.max(1);
        self.next_poll = Instant::now() + STAKE_RETRY_INTERVAL;
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::B256;
    use helix_common::{
        BeaconClientConfig,
        beacon::{beacon_client::BeaconClient, types::BeaconBuilder},
        utils::install_default_crypto_provider,
    };
    use helix_types::{BlsKeypair, BlsPublicKeyBytes, get_fixed_pubkey_bytes};
    use httpmock::{
        Method::{GET, POST},
        MockServer,
    };

    use super::*;

    #[test]
    fn compute_standings_applies_active_reserve_payments_and_withdrawals() {
        let pk_relay = get_fixed_pubkey_bytes(0);
        let pk_mapped = get_fixed_pubkey_bytes(1);
        let pk_inactive = get_fixed_pubkey_bytes(2);
        let pk_missing = get_fixed_pubkey_bytes(3);

        let builders = vec![
            BeaconBuilderEntry {
                index: 21,
                builder: BeaconBuilder {
                    pubkey: pk_relay,
                    version: 0,
                    balance: 10_000_000_000,
                    deposit_epoch: 5,
                    withdrawable_epoch: u64::MAX,
                },
            },
            BeaconBuilderEntry {
                index: 62,
                builder: BeaconBuilder {
                    pubkey: pk_mapped,
                    version: 0,
                    balance: 4_000_000_000,
                    deposit_epoch: 9,
                    withdrawable_epoch: u64::MAX,
                },
            },
            BeaconBuilderEntry {
                index: 99,
                builder: BeaconBuilder {
                    pubkey: pk_inactive,
                    version: 0,
                    balance: 50_000_000_000,
                    // Not yet finalized (deposit_epoch == finalized_epoch).
                    deposit_epoch: 10,
                    withdrawable_epoch: u64::MAX,
                },
            },
        ];

        let payments = vec![
            BuilderPendingPayment {
                withdrawal: BuilderPendingWithdrawal { amount: 2_000_000_000, builder_index: 21 },
            },
            BuilderPendingPayment {
                withdrawal: BuilderPendingWithdrawal { amount: 500_000_000, builder_index: 62 },
            },
            // Unrelated builder index should be ignored.
            BuilderPendingPayment {
                withdrawal: BuilderPendingWithdrawal { amount: 999_000_000, builder_index: 777 },
            },
        ];
        let withdrawals =
            vec![BuilderPendingWithdrawal { amount: 1_500_000_000, builder_index: 21 }];

        let standings = IdentityStanding::from_beacon_state(
            &[pk_relay, pk_mapped, pk_inactive, pk_missing],
            &builders,
            10,
            &payments,
            &withdrawals,
            1_000_000_000,
        );

        assert_eq!(standings, vec![
            IdentityStanding {
                builder_index: Some(21),
                active: true,
                // 10 - 1 (reserve) - 2 (payment) - 1.5 (withdrawal) = 5.5 ETH
                spendable_gwei: 5_500_000_000,
            },
            IdentityStanding {
                builder_index: Some(62),
                active: true,
                // 4 - 1 (reserve) - 0.5 (payment) = 2.5 ETH
                spendable_gwei: 2_500_000_000,
            },
            IdentityStanding { builder_index: Some(99), active: false, spendable_gwei: 0 },
            IdentityStanding { builder_index: None, active: false, spendable_gwei: 0 },
        ]);
    }

    #[test]
    fn poller_fetches_pinned_state_root_and_updates_identity() {
        install_default_crypto_provider();
        let server = MockServer::start();
        let relay_kp = BlsKeypair::random();
        let relay_pk = BlsPublicKeyBytes::from(relay_kp.pk.serialize());
        let state_root = B256::repeat_byte(0xab);

        server.mock(|when, then| {
            when.method(GET).path("/eth/v1/beacon/headers/head");
            then.status(200).json_body(serde_json::json!({
                "data": {
                    "header": {
                        "message": {
                            "slot": "445206",
                            "state_root": format!("{state_root:#x}")
                        }
                    }
                }
            }));
        });
        server.mock(|when, then| {
            when.method(POST).path(format!("/eth/v1/beacon/states/{state_root:#x}/builders"));
            then.status(200).json_body(serde_json::json!({
                "data": [{
                    "index": "21",
                    "status": "active",
                    "builder": {
                        "pubkey": relay_pk.to_string(),
                        "version": "0",
                        "balance": "12000000000",
                        "deposit_epoch": "1",
                        "withdrawable_epoch": "18446744073709551615"
                    }
                }]
            }));
        });
        server.mock(|when, then| {
            when.method(GET)
                .path(format!("/eth/v1/beacon/states/{state_root:#x}/finality_checkpoints"));
            then.status(200).json_body(serde_json::json!({
                "data": { "finalized": { "epoch": "100" } }
            }));
        });
        server.mock(|when, then| {
            when.method(GET)
                .path(format!("/eth/v1/beacon/states/{state_root:#x}/builder_pending_payments"));
            then.status(200).json_body(serde_json::json!({
                "data": [{ "withdrawal": { "amount": "1500000000", "builder_index": "21" } }]
            }));
        });
        server.mock(|when, then| {
            when.method(GET)
                .path(format!("/eth/v1/beacon/states/{state_root:#x}/builder_pending_withdrawals"));
            then.status(200).json_body(serde_json::json!({
                "data": [{ "amount": "500000000", "builder_index": "21" }]
            }));
        });

        let url = server.url("/").parse().unwrap();
        let beacon_client =
            MultiBeaconClient::new(vec![Arc::new(BeaconClient::new(BeaconClientConfig { url }))]);
        let http_client = HttpClient::new().unwrap();
        let mut chain_info = ChainInfo::default();
        chain_info.spec.gloas_fork_epoch = Some(helix_types::Epoch::new(0));
        let identity = GloasBuilderIdentity::new(relay_kp);
        let mut poller = GloasStakePoller::new(Duration::from_secs(4));

        let deadline = Instant::now() + Duration::from_secs(3);
        while identity.builder_index().is_none() {
            assert!(Instant::now() < deadline, "timed out waiting for GloasStakePoller");
            poller.poll(&http_client, &beacon_client, &chain_info, Slot::new(445206), &identity);
            std::thread::sleep(Duration::from_millis(5));
        }

        let caps = identity.bid_caps_snapshot(445207, true, None);
        assert_eq!(caps.state_slot, 445206);
        assert_eq!(caps.relay.builder_index, Some(21));
        // 12 - 1 (min_deposit_amount) - 1.5 - 0.5 = 9 ETH
        assert_eq!(caps.relay.available_stake_gwei, 9_000_000_000);
    }
}
