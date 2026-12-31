use std::{
    sync::Arc,
    task::Poll,
    time::{Duration, Instant},
};

use alloy_primitives::B256;
use bytes::Bytes;
use helix_common::{
    beacon::{
        MultiBeaconClient,
        beacon_client::BeaconClient,
        types::{
            BeaconHeaderData, BeaconResponse, BuilderPendingPayment, BuilderPendingWithdrawal,
            BuilderSummary,
        },
    },
    chain_info::ChainInfo,
    http::{
        client::{HttpClient, PendingResponse},
        error::HttpClientError,
    },
};
use helix_types::{ForkName, Slot};
use serde::{Serialize, de::DeserializeOwned};
use tracing::{info, warn};

use crate::auctioneer::GloasBuilderIdentity;

const STAKE_POLL_INTERVAL: Duration = Duration::from_secs(4);
const STAKE_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const STAKE_RETRY_INTERVAL: Duration = Duration::from_secs(1);

type HeadSnapshot = (u64, B256, B256);

#[allow(clippy::large_enum_variant)]
enum PendingField<T> {
    Pending(PendingResponse),
    Done(Result<T, HttpClientError>),
}

impl<T: Serialize + DeserializeOwned> PendingField<T> {
    fn poll(&mut self) -> bool {
        if let Self::Pending(req) = self &&
            let Poll::Ready(res) = req.poll_json::<BeaconResponse<T>>()
        {
            *self = Self::Done(res.map(|r| r.data));
        }
        matches!(self, Self::Done(_))
    }

    fn into_result(self) -> Result<T, HttpClientError> {
        match self {
            Self::Done(res) => res,
            Self::Pending(_) => unreachable!("checked done before consuming"),
        }
    }
}

struct StatePoll {
    head: HeadSnapshot,
    builders: PendingField<Vec<BuilderSummary>>,
    payments: PendingField<Vec<BuilderPendingPayment>>,
    withdrawals: PendingField<Vec<BuilderPendingWithdrawal>>,
}

enum PollPhase {
    Header { client: Arc<BeaconClient>, req: Box<PendingResponse> },
    State(Box<StatePoll>),
}

/// Non-blocking beacon-API poller for Gloas CL builder standings (relay + mapped wallets).
///
/// Each poll pins `builders`, `builder_pending_payments`, and `builder_pending_withdrawals` to
/// one `state_root` (from head SSE events, with `headers/head` fallback for startup/recovery).
pub(crate) struct GloasStakePoller {
    builders_body: Bytes,
    next_poll: Instant,
    beacon_offset: usize,
    sticky_beacon: Option<usize>,
    pending_head: Option<HeadSnapshot>,
    latest_head: Option<HeadSnapshot>,
    phase: Option<PollPhase>,
    last_relay_status: Option<(Option<u64>, bool)>,
}

impl GloasStakePoller {
    pub fn new(identity: &GloasBuilderIdentity) -> Self {
        let pubkeys: Vec<String> =
            identity.all_staked_pubkeys().into_iter().map(|pk| pk.to_string()).collect();
        let builders_body =
            Bytes::from(serde_json::json!({ "ids": pubkeys }).to_string().into_bytes());
        Self {
            builders_body,
            next_poll: Instant::now(),
            beacon_offset: 0,
            sticky_beacon: None,
            pending_head: None,
            latest_head: None,
            phase: None,
            last_relay_status: None,
        }
    }

    fn is_superseded(&self, head: HeadSnapshot) -> bool {
        let Some((latest_slot, latest_block, latest_state)) = self.latest_head else {
            return false;
        };
        head.0 < latest_slot ||
            (head.0 == latest_slot && (head.1 != latest_block || head.2 != latest_state))
    }

    /// Triggers a direct state-root poll from a beacon head SSE event, dropping any superseded
    /// in-flight poll (older slot or same-slot reorg to a different block/state root).
    ///
    /// Once pinned to a working beacon, head events from other nodes are ignored so a faster
    /// node without pending-builder endpoints does not trigger 404s before the pinned node
    /// imports the block.
    pub fn on_head_event(
        &mut self,
        beacon_idx: usize,
        slot: u64,
        block_root: B256,
        state_root: B256,
    ) {
        if self.sticky_beacon.is_some_and(|sticky| sticky != beacon_idx) {
            return;
        }
        let head = (slot, block_root, state_root);
        if self.latest_head.is_some_and(|(latest_slot, _, _)| slot < latest_slot) ||
            self.latest_head == Some(head)
        {
            return;
        }
        self.latest_head = Some(head);
        self.pending_head = Some(head);
        if matches!(&self.phase, Some(PollPhase::State(state)) if state.head != head) {
            self.phase = None;
        }
        self.next_poll = Instant::now();
    }

    pub fn poll(
        &mut self,
        http_client: &HttpClient,
        beacon_client: &MultiBeaconClient,
        chain_info: &ChainInfo,
        head_slot: Slot,
        identity: &GloasBuilderIdentity,
    ) {
        let num_beacons = beacon_client.beacon_clients.len();
        if num_beacons == 0 {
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
                        Poll::Pending => self.phase = Some(PollPhase::Header { client, req }),
                        Poll::Ready(Ok(resp)) => {
                            let msg = resp.data.header.message;
                            let head = (msg.slot, resp.data.root, msg.state_root);
                            if self.is_superseded(head) {
                                warn!(
                                    state_slot = msg.slot,
                                    "ignoring superseded beacon head header for Gloas stake poll"
                                );
                                self.on_failure(num_beacons);
                            } else {
                                self.latest_head = Some(head);
                                self.start_state_poll(http_client, &client, head, num_beacons);
                            }
                        }
                        Poll::Ready(Err(err)) => {
                            warn!(%err, "failed to fetch beacon head header for Gloas stake poll");
                            self.on_failure(num_beacons);
                        }
                    }
                }
                PollPhase::State(mut state) => {
                    if !(state.builders.poll() & state.payments.poll() & state.withdrawals.poll()) {
                        self.phase = Some(PollPhase::State(state));
                        return;
                    }
                    let StatePoll { head, builders, payments, withdrawals } = *state;
                    if self.is_superseded(head) {
                        self.next_poll = Instant::now();
                        return;
                    }
                    let (state_slot, block_root, state_root) = head;
                    match (
                        builders.into_result(),
                        payments.into_result(),
                        withdrawals.into_result(),
                    ) {
                        (Ok(builders), Ok(payments), Ok(withdrawals)) => {
                            let (builder_index, spendable_gwei) = identity.update_standings(
                                state_slot,
                                block_root,
                                state_root,
                                &builders,
                                &payments,
                                &withdrawals,
                                chain_info.spec.min_deposit_amount,
                            );
                            let active = spendable_gwei.is_some();
                            let status = (builder_index, active);
                            if self.last_relay_status != Some(status) {
                                info!(
                                    ?builder_index,
                                    active,
                                    ?spendable_gwei,
                                    state_slot,
                                    "updated relay Gloas builder standing"
                                );
                                self.last_relay_status = Some(status);
                            }
                            // Keep `beacon_offset` sticky on the working client so nodes
                            // lacking pending-builder endpoints do not cause flapping.
                            self.sticky_beacon = Some(self.beacon_offset % num_beacons);
                            self.next_poll = Instant::now() +
                                if active { STAKE_POLL_INTERVAL } else { STAKE_RETRY_INTERVAL };
                        }
                        (Ok(builders), payments, withdrawals) => {
                            // Without pending payments/withdrawals we can record reveal
                            // identity and disable signing on inactive/under-min balance,
                            // but enabling signing requires a complete snapshot.
                            identity.apply_partial_relay_builders(
                                &builders,
                                chain_info.spec.min_deposit_amount,
                            );
                            let err = payments.err().or_else(|| withdrawals.err());
                            warn!(?err, state_slot, "failed to fetch Gloas pending builder state");
                            self.on_failure(num_beacons);
                        }
                        (Err(err), _, _) => {
                            warn!(%err, state_slot, "failed to poll Gloas CL stake state");
                            self.on_failure(num_beacons);
                        }
                    }
                }
            }
            return;
        }

        if Instant::now() < self.next_poll {
            return;
        }

        let client = &beacon_client.beacon_clients[self.beacon_offset % num_beacons];
        if let Some(head) = self.pending_head.take() {
            self.start_state_poll(http_client, client, head, num_beacons);
            return;
        }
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
                self.on_failure(num_beacons);
            }
        }
    }

    fn start_state_poll(
        &mut self,
        http_client: &HttpClient,
        client: &BeaconClient,
        head: HeadSnapshot,
        num_beacons: usize,
    ) {
        let (state_slot, _, state_root) = head;
        let prefix = format!("eth/v1/beacon/states/{state_root}");
        let started = (|| {
            let url = |suffix: &str| {
                client.config.url.join(&format!("{prefix}/{suffix}")).map_err(|e| e.to_string())
            };
            let builders = http_client
                .post(&url("builders")?, self.builders_body.clone())
                .map_err(|e| e.to_string())?
                .with_timeout(STAKE_REQUEST_TIMEOUT);
            let payments = http_client
                .get(&url("builder_pending_payments")?)
                .map_err(|e| e.to_string())?
                .with_timeout(STAKE_REQUEST_TIMEOUT);
            let withdrawals = http_client
                .get(&url("builder_pending_withdrawals")?)
                .map_err(|e| e.to_string())?
                .with_timeout(STAKE_REQUEST_TIMEOUT);
            Ok::<_, String>(PollPhase::State(Box::new(StatePoll {
                head,
                builders: PendingField::Pending(builders),
                payments: PendingField::Pending(payments),
                withdrawals: PendingField::Pending(withdrawals),
            })))
        })();
        match started {
            Ok(phase) => self.phase = Some(phase),
            Err(err) => {
                warn!(%err, state_slot, "failed to start Gloas stake state queries");
                self.on_failure(num_beacons);
            }
        }
    }

    fn on_failure(&mut self, num_beacons: usize) {
        self.sticky_beacon = None;
        self.beacon_offset = (self.beacon_offset + 1) % num_beacons.max(1);
        self.next_poll = Instant::now() + STAKE_RETRY_INTERVAL;
    }
}

#[cfg(test)]
mod tests {
    use helix_common::{
        BeaconClientConfig, beacon::beacon_client::BeaconClient,
        utils::install_default_crypto_provider,
    };
    use helix_types::{BlsKeypair, BlsPublicKeyBytes};
    use httpmock::{
        Method::{GET, POST},
        MockServer,
    };

    use super::*;

    #[test]
    fn poller_falls_back_to_working_beacon_and_stays_sticky() {
        install_default_crypto_provider();
        let silver = MockServer::start();
        let lighthouse = MockServer::start();
        let relay_kp = BlsKeypair::random();
        let relay_pk = BlsPublicKeyBytes::from(relay_kp.pk.serialize());
        let block_root = B256::repeat_byte(0xcd);
        let state_root = B256::repeat_byte(0xab);

        let builders_body = serde_json::json!({
            "data": [{
                "index": "62",
                "status": "active",
                "builder": {
                    "pubkey": relay_pk.to_string(),
                    "version": "0",
                    "balance": "12000000000"
                }
            }]
        });

        // First beacon lacks pending-builder endpoints (404), like Silver on Hoodi.
        silver.mock(|when, then| {
            when.method(POST).path(format!("/eth/v1/beacon/states/{state_root:#x}/builders"));
            then.status(200).json_body(builders_body.clone());
        });
        silver.mock(|when, then| {
            when.method(GET)
                .path(format!("/eth/v1/beacon/states/{state_root:#x}/builder_pending_payments"));
            then.status(404);
        });
        silver.mock(|when, then| {
            when.method(GET)
                .path(format!("/eth/v1/beacon/states/{state_root:#x}/builder_pending_withdrawals"));
            then.status(404);
        });

        // Second beacon serves all three endpoints.
        lighthouse.mock(|when, then| {
            when.method(GET).path("/eth/v1/beacon/headers/head");
            then.status(200).json_body(serde_json::json!({
                "data": {
                    "root": format!("{block_root:#x}"),
                    "header": { "message": { "slot": "445206", "state_root": format!("{state_root:#x}") } }
                }
            }));
        });
        lighthouse.mock(|when, then| {
            when.method(POST).path(format!("/eth/v1/beacon/states/{state_root:#x}/builders"));
            then.status(200).json_body(builders_body);
        });
        lighthouse.mock(|when, then| {
            when.method(GET)
                .path(format!("/eth/v1/beacon/states/{state_root:#x}/builder_pending_payments"));
            then.status(200).json_body(serde_json::json!({
                "data": [{ "withdrawal": { "amount": "1500000000", "builder_index": "62" } }]
            }));
        });
        lighthouse.mock(|when, then| {
            when.method(GET)
                .path(format!("/eth/v1/beacon/states/{state_root:#x}/builder_pending_withdrawals"));
            then.status(200).json_body(serde_json::json!({
                "data": [{ "amount": "500000000", "builder_index": "62" }]
            }));
        });

        let beacon_client = MultiBeaconClient::new(vec![
            Arc::new(BeaconClient::new(BeaconClientConfig {
                url: silver.url("/").parse().unwrap(),
            })),
            Arc::new(BeaconClient::new(BeaconClientConfig {
                url: lighthouse.url("/").parse().unwrap(),
            })),
        ]);
        let http_client = HttpClient::new().unwrap();
        let mut chain_info = ChainInfo::default();
        chain_info.spec.gloas_fork_epoch = Some(helix_types::Epoch::new(0));
        let identity = GloasBuilderIdentity::new(relay_kp);
        let mut poller = GloasStakePoller::new(&identity);
        poller.on_head_event(0, 445206, block_root, state_root);

        let deadline = Instant::now() + Duration::from_secs(4);
        while identity.bid_caps(445207, true, None).relay.available_stake_gwei == 0 {
            assert!(Instant::now() < deadline, "timed out waiting for GloasStakePoller");
            poller.poll(&http_client, &beacon_client, &chain_info, Slot::new(445206), &identity);
            std::thread::sleep(Duration::from_millis(5));
        }

        let caps = identity.bid_caps(445207, true, None);
        assert_eq!(caps.state_slot, 445206);
        assert_eq!(caps.relay.builder_index, Some(62));
        // 12 - 1 (min_deposit_amount) - 1.5 - 0.5 = 9 ETH.
        assert_eq!(caps.relay.available_stake_gwei, 9_000_000_000);
        // Offset remains pinned to the working beacon (index 1).
        assert_eq!(poller.beacon_offset, 1);
        assert_eq!(poller.sticky_beacon, Some(1));

        // An earlier head SSE from the non-sticky beacon (Silver, index 0) must not trigger
        // a premature query against Lighthouse before Lighthouse imports the block.
        let next_block = B256::repeat_byte(0xce);
        let next_state = B256::repeat_byte(0xac);
        poller.on_head_event(0, 445207, next_block, next_state);
        assert_eq!(poller.pending_head, None);
        poller.on_head_event(1, 445207, next_block, next_state);
        assert_eq!(poller.pending_head, Some((445207, next_block, next_state)));
    }
}
