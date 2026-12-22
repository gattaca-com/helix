use std::{
    borrow::Cow,
    mem::{replace, take},
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_primitives::B256;
use crossbeam_channel::{Receiver, Sender, unbounded};
use flux::{spine::SpineAdapter, tile::Tile};
use flux_network::{
    Network, Token,
    http::{HttpNetwork, HttpPool, RequestId},
};
use helix_common::{
    GetPayloadTrace, Route, RouterConfig,
    api_provider::header_ip_addr,
    beacon::{BeaconClient, BeaconClientError, MultiBeaconClient, types::BroadcastValidation},
    decoder::{Encoding, HEADER_SSZ},
    http::client::HttpClient,
    metrics::GET_PAYLOAD_V1_RESPONSE_WITHHELD,
    spawn_tracked,
    utils::utcnow_ns,
};
use helix_types::{ForkName, GetPayloadResponse, PayloadBidData, Slot};
use http::{HeaderMap, StatusCode};
use rustc_hash::FxHashSet;
use ssz::Encode;
use tracing::{Instrument, Span, error, field::Empty, info, info_span, warn};
use url::Position;

use super::{
    CONSENSUS_VERSION_HEADER, ProposerApi, ProposerApiError,
    get_payload::{
        AUCTIONEER_RESPONSE_TIMEOUT, ProposerApiVersion, PublishOutcome, SlotProposer, SlotStart,
        SlotTiming, confirm_proposer_ip,
    },
};
use crate::{
    HelixSpine,
    api::{
        Api,
        router::count_request_timeout,
        server::{ApiServer, Inbound, Responder},
        service::API_REQUEST_TIMEOUT,
    },
    auctioneer::{
        DedupPayloadResult, GetPayloadResult, GetPayloadResultData, Reply, SignatureKey,
        verify_signed_blinded_block_signature,
    },
    gossip::BroadcastGetPayloadParams,
    spine::messages::{GetPayloadAnswered, ProposerRequestKind},
};

const JSON: (&str, &str) = ("content-type", "application/json");
const OCTET_STREAM: &str = "application/octet-stream";
const BEACON_CONSENSUS_VERSION_HEADER: &str = "eth-consensus-version";
const BEACON_CONNECTIONS: usize = 2;
const MAX_BLOCK_BYTES: usize = 64 * 1024 * 1024;
const PUBLISH_BLOCK_TIMEOUT: Duration = Duration::from_secs(4);
const BEACON_RECONNECT_INTERVAL: Duration = Duration::from_millis(200);
const RESENDS_AFTER_DISCONNECT: u8 = 1;
const MAX_FETCHED_PER_TURN: usize = 32;

struct Caller {
    responder: Responder,
    headers: HeaderMap,
    fork: ForkName,
    received: Instant,
    answered: GetPayloadAnswered,
    trace: GetPayloadTrace,
}

impl Caller {
    fn answer<A: Api>(
        self,
        server: &mut ApiServer,
        api: &ProposerApi<A>,
        version: ProposerApiVersion,
        slot: Slot,
        block_hash: B256,
        answer: &DedupPayloadResult,
    ) {
        let response = match answer {
            Ok(response) => response,
            Err((status, message)) => {
                api.report_payload_answered(self.answered, *status);
                api.db.save_failed_get_payload(
                    slot.into(),
                    block_hash,
                    message.clone(),
                    self.trace,
                );
                return server.respond_text(self.responder, status.as_u16(), message);
            }
        };

        confirm_proposer_ip(api, &self.headers);
        if version == ProposerApiVersion::V2 {
            api.report_payload_answered(self.answered, StatusCode::ACCEPTED);
            return server.respond(self.responder, 202, &[], &[]);
        }

        api.report_payload_answered(self.answered, StatusCode::OK);
        match Encoding::from_accept(&self.headers) {
            Encoding::Json => match serde_json::to_vec(response) {
                Ok(body) => server.respond(self.responder, 200, &[JSON], &body),
                Err(err) => server.respond_text(self.responder, 500, &err.to_string()),
            },
            Encoding::Ssz => {
                let fork = self.fork.to_string();
                let headers = [("content-type", HEADER_SSZ), (CONSENSUS_VERSION_HEADER, &fork)];
                server.respond(self.responder, 200, &headers, &response.data.as_ssz_bytes());
            }
        }
    }
}

struct Publishing {
    unanswered: Vec<(usize, RequestId)>,
    node_outcomes: Vec<Option<Result<u16, BeaconClientError>>>,
    response: GetPayloadResponse,
    bid: PayloadBidData,
    slot_timing: SlotTiming,
}

enum Stage {
    Fetching { deadline: Instant },
    AwaitingSlotStart { at: Instant, fetched: Box<GetPayloadResultData> },
    Publishing(Box<Publishing>),
    Propagating { until: Instant, withheld: Option<ProposerApiError>, response: GetPayloadResponse },
    Done,
}

struct Delivery {
    id: u64,
    version: ProposerApiVersion,
    signature: SignatureKey,
    slot: Slot,
    block_hash: B256,
    proposer: SlotProposer,
    user_agent: Option<String>,
    trace: GetPayloadTrace,
    callers: Vec<Caller>,
    answer: Option<DedupPayloadResult>,
    stage: Stage,
    span: Span,
}

impl Delivery {
    fn finish<A: Api>(
        &mut self,
        server: &mut ApiServer,
        api: &ProposerApi<A>,
        answer: DedupPayloadResult,
    ) {
        for caller in self.callers.drain(..) {
            caller.answer(server, api, self.version, self.slot, self.block_hash, &answer);
        }
        self.answer = Some(answer);
    }

    fn fail<A: Api>(
        &mut self,
        server: &mut ApiServer,
        api: &ProposerApi<A>,
        error: &ProposerApiError,
    ) {
        self.stage = Stage::Done;
        self.finish(server, api, Err((error.status_code(), error.to_string())));
    }
}

struct BeaconNode {
    http: HttpNetwork,
    pool: HttpPool,
    host: String,
    blocks_path: String,
}

impl BeaconNode {
    fn open(net: &mut Network, client: &BeaconClient) -> Option<Self> {
        let node = client.endpoint();
        let mut blocks = client
            .config
            .url
            .join("eth/v2/beacon/blocks")
            .inspect_err(|err| error!(%err, node, "invalid beacon node url"))
            .ok()?;
        blocks.query_pairs_mut().append_pair(
            "broadcast_validation",
            &BroadcastValidation::ConsensusAndEquivocation.to_string(),
        );
        let addr = HttpClient::resolve(&blocks)
            .inspect_err(|err| error!(%err, node, "failed to resolve beacon node"))
            .ok()?;
        let name = blocks.host_str()?;
        let host = match blocks.port() {
            Some(port) => format!("{name}:{port}"),
            None => name.to_owned(),
        };
        let mut http = HttpNetwork::default()
            .with_name("beacon_publish")
            .with_max_body_bytes(MAX_BLOCK_BYTES)
            .with_request_timeout(PUBLISH_BLOCK_TIMEOUT.into())
            .with_reconnect_interval(BEACON_RECONNECT_INTERVAL.into());
        let pool = match blocks.scheme() {
            "http" => http.pool(net, addr, BEACON_CONNECTIONS),
            "https" => http.pool_tls(net, addr, name, BEACON_CONNECTIONS),
            scheme => {
                error!(scheme, node, "unsupported beacon node url scheme");
                return None;
            }
        };
        Some(Self {
            http,
            pool,
            host,
            blocks_path: blocks[Position::BeforePath..Position::AfterQuery].to_owned(),
        })
    }

    fn send_block(&mut self, net: &mut Network, fork: &str, block: &[u8]) -> Option<RequestId> {
        let headers = [
            ("Host", self.host.as_str()),
            ("Content-Type", OCTET_STREAM),
            (BEACON_CONSENSUS_VERSION_HEADER, fork),
        ];
        self.http.send(
            net,
            self.pool,
            "POST",
            &self.blocks_path,
            &headers,
            block,
            RESENDS_AFTER_DISCONNECT,
        )
    }
}

struct PayloadDeliveries<A: Api> {
    api: Arc<ProposerApi<A>>,
    beacon_net: Network,
    beacon_nodes: Vec<BeaconNode>,
    deliveries: Vec<Delivery>,
    next_id: u64,
    fetched_tx: Sender<(u64, GetPayloadResult)>,
    fetched_rx: Receiver<(u64, GetPayloadResult)>,
}

impl<A: Api> PayloadDeliveries<A> {
    fn new(api: Arc<ProposerApi<A>>) -> Self {
        let mut beacon_net = Network::default();
        let beacon_nodes = api
            .multi_beacon_client
            .beacon_clients
            .iter()
            .filter_map(|client| BeaconNode::open(&mut beacon_net, client))
            .collect();
        let (fetched_tx, fetched_rx) = unbounded();
        Self {
            api,
            beacon_net,
            beacon_nodes,
            deliveries: Vec::new(),
            next_id: 0,
            fetched_tx,
            fetched_rx,
        }
    }

    fn drop_callers(&mut self, closed: &FxHashSet<Token>) {
        for delivery in &mut self.deliveries {
            delivery.callers.retain(|caller| !closed.contains(&caller.responder.token));
        }
    }

    fn on_request(
        &mut self,
        server: &mut ApiServer,
        request: Inbound,
        version: ProposerApiVersion,
    ) {
        let span = info_span!("get_payload", id = Empty, slot = Empty);
        let _entered = span.enter();

        let kind = match version {
            ProposerApiVersion::V1 => ProposerRequestKind::GetPayload,
            ProposerApiVersion::V2 => ProposerRequestKind::GetPayloadV2,
        };
        let trace = GetPayloadTrace {
            receive: request.received_ns,
            read_body: request.received_ns,
            start_handler: utcnow_ns(),
            ..Default::default()
        };
        let parsed = match self.api.parse_get_payload_request(
            kind,
            trace,
            &request.headers,
            &request.body,
        ) {
            Ok(parsed) => parsed,
            Err(error) => {
                let status = error.status_code().as_u16();
                return server.respond_text(request.responder, status, &error.to_string());
            }
        };

        let gossiper = self.api.gossiper.clone();
        let params = BroadcastGetPayloadParams {
            signed_blinded_beacon_block: parsed.signed_blinded_block.clone(),
            request_id: parsed.request_id,
        };
        spawn_tracked!(
            async move {
                info!("gossiping get payload");
                gossiper.broadcast_get_payload(params).await;
            }
            .in_current_span()
        );

        let caller = Caller {
            responder: request.responder,
            headers: request.headers,
            fork: parsed.fork,
            received: Instant::now(),
            answered: parsed.answered,
            trace: parsed.trace,
        };
        let slot = parsed.slot;
        let block_hash = parsed.block_hash;
        let signature = parsed.signed_blinded_block.signature().serialize();

        let checked =
            self.api.slot_proposer(slot, block_hash, parsed.trace.receive).and_then(|proposer| {
                let head_slot = proposer.head_slot;
                self.deliveries.retain(|delivery| {
                    !matches!(delivery.stage, Stage::Done) || delivery.slot > head_slot
                });
                let known = self
                    .deliveries
                    .iter()
                    .position(|known| known.version == version && known.signature == signature);
                if known.is_none() {
                    verify_signed_blinded_block_signature(
                        &self.api.chain_info,
                        &parsed.signed_blinded_block,
                        &proposer.key,
                    )?;
                }
                Ok((proposer, known))
            });
        let (proposer, known) = match checked {
            Ok(checked) => checked,
            Err(error) => {
                let failed = Err((error.status_code(), error.to_string()));
                return caller.answer(server, &self.api, version, slot, block_hash, &failed);
            }
        };

        if let Some(known) = known {
            info!("dedup get_payload, waiting for primary");
            let delivery = &mut self.deliveries[known];
            return match &delivery.answer {
                Some(answer) => caller.answer(server, &self.api, version, slot, block_hash, answer),
                None => delivery.callers.push(caller),
            };
        }

        let mut trace = parsed.trace;
        trace.signature_validated = utcnow_ns();
        self.next_id += 1;
        let reply = Reply::Tile { request: self.next_id, tx: self.fetched_tx.clone() };
        let sent = self.api.auctioneer_handle.get_payload_reply(
            block_hash,
            parsed.signed_blinded_block,
            trace,
            reply,
        );
        if sent.is_err() {
            error!("failed sending request to worker");
            let error = ProposerApiError::InternalServerError;
            let failed = Err((error.status_code(), error.to_string()));
            return caller.answer(server, &self.api, version, slot, block_hash, &failed);
        }

        self.deliveries.push(Delivery {
            id: self.next_id,
            version,
            signature,
            slot,
            block_hash,
            proposer,
            user_agent: parsed.user_agent,
            trace,
            callers: vec![caller],
            answer: None,
            stage: Stage::Fetching { deadline: Instant::now() + AUCTIONEER_RESPONSE_TIMEOUT },
            span: span.clone(),
        });
    }

    fn poll(&mut self, server: &mut ApiServer, now: Instant) -> bool {
        let fetched = self.take_fetched(server);
        let published = self.poll_beacon_nodes();
        let advanced = self.advance(server, now);
        fetched || published || advanced
    }

    fn take_fetched(&mut self, server: &mut ApiServer) -> bool {
        let mut worked = false;
        for _ in 0..MAX_FETCHED_PER_TURN {
            let Ok((id, result)) = self.fetched_rx.try_recv() else { break };
            worked = true;
            let Some(index) = self.deliveries.iter().position(|delivery| {
                delivery.id == id && matches!(delivery.stage, Stage::Fetching { .. })
            }) else {
                continue;
            };
            let delivery = &mut self.deliveries[index];
            let span = delivery.span.clone();
            let _entered = span.enter();

            let fetched = match result {
                Ok(fetched) => fetched,
                Err(error) => {
                    delivery.fail(server, &self.api, &error);
                    continue;
                }
            };
            delivery.trace = fetched.trace;
            info!("found payload for blinded signed block");
            delivery.trace.payload_fetched = utcnow_ns();

            let bid_slot = delivery.proposer.head_slot + 1;
            match self.api.slot_start(bid_slot, delivery.trace.receive) {
                Ok(SlotStart::Reached(slot_timing)) => {
                    self.publish(server, index, fetched, slot_timing)
                }
                Ok(SlotStart::Ahead(until_slot_start)) => {
                    delivery.stage = Stage::AwaitingSlotStart {
                        at: Instant::now() + until_slot_start,
                        fetched: Box::new(fetched),
                    };
                }
                Err(error) => {
                    warn!(error = %error, "get_payload was sent too late");
                    self.api.db.save_too_late_get_payload(
                        bid_slot.into(),
                        delivery.proposer.public_key,
                        delivery.block_hash,
                        delivery.trace.receive,
                        delivery.trace.payload_fetched,
                    );
                    delivery.fail(server, &self.api, &error);
                }
            }
        }
        worked
    }

    fn publish(
        &mut self,
        server: &mut ApiServer,
        index: usize,
        fetched: GetPayloadResultData,
        slot_timing: SlotTiming,
    ) {
        let delivery = &mut self.deliveries[index];
        delivery.trace.slot_start_awaited = utcnow_ns();

        let api = self.api.clone();
        let proposer_public_key = delivery.proposer.public_key;
        let gossip_slot = fetched.to_publish.signed_block.slot();
        let gossip_payload = fetched.to_proposer.data.clone();
        let gossip_bid = fetched.bid.clone();
        let fork = fetched.fork;
        spawn_tracked!(async move {
            api.gossip_payload(
                gossip_slot,
                &proposer_public_key,
                Cow::Owned(gossip_payload),
                fork,
                Cow::Owned(gossip_bid),
                true,
            )
            .await;
        });
        delivery.trace.gossiped = utcnow_ns();

        let block = fetched.to_publish.as_ssz_bytes();
        let fork = fork.to_string();
        let mut publishing = Publishing {
            unanswered: Vec::with_capacity(self.beacon_nodes.len()),
            node_outcomes: Vec::with_capacity(self.beacon_nodes.len()),
            response: fetched.to_proposer,
            bid: fetched.bid,
            slot_timing,
        };
        for (node_index, node) in self.beacon_nodes.iter_mut().enumerate() {
            match node.send_block(&mut self.beacon_net, &fork, &block) {
                Some(request) => {
                    publishing.unanswered.push((node_index, request));
                    publishing.node_outcomes.push(None);
                }
                None => publishing
                    .node_outcomes
                    .push(Some(Err(BeaconClientError::BeaconNodeUnavailable))),
            }
        }

        if let Some(merged_block) = self.api.local_cache.get_merged_block(&delivery.block_hash) {
            self.api.alert_manager.send_merged_block(&merged_block.to_alert_message());
            self.api.db.save_merged_txs(merged_block);
        }

        if delivery.version == ProposerApiVersion::V2 {
            info!(trace = ?delivery.trace, timestamp = utcnow_ns(), "delivering payload");
            delivery.finish(server, &self.api, Ok(publishing.response.clone()));
        }
        delivery.stage = Stage::Publishing(Box::new(publishing));
    }

    fn poll_beacon_nodes(&mut self) -> bool {
        let nodes = &mut self.beacon_nodes;
        let worked = self.beacon_net.poll_with(|event| {
            for node in nodes.iter_mut() {
                if node.http.on_event(&event) {
                    return;
                }
            }
        });

        let deliveries = &mut self.deliveries;
        for (node_index, node) in self.beacon_nodes.iter_mut().enumerate() {
            let pool = node.pool;
            node.http.drive(&mut self.beacon_net, |event| {
                let Some((request, outcome)) = event.outcome(pool) else { return };
                let node_outcome = match outcome {
                    Ok(response) => BeaconClient::block_outcome(response.status, response.body),
                    Err(reason) => {
                        error!(?reason, "beacon node did not answer the published block");
                        Err(BeaconClientError::BeaconNodeUnavailable)
                    }
                };
                for delivery in deliveries.iter_mut() {
                    let Stage::Publishing(publishing) = &mut delivery.stage else { continue };
                    let sent = (node_index, request);
                    let Some(answered) = publishing.unanswered.iter().position(|out| *out == sent)
                    else {
                        continue;
                    };
                    publishing.unanswered.swap_remove(answered);
                    publishing.node_outcomes[node_index] = Some(node_outcome);
                    return;
                }
            });
        }
        worked
    }

    fn advance(&mut self, server: &mut ApiServer, now: Instant) -> bool {
        let mut worked = false;
        for index in 0..self.deliveries.len() {
            let delivery = &mut self.deliveries[index];
            let span = delivery.span.clone();
            let _entered = span.enter();
            match &delivery.stage {
                Stage::Fetching { deadline } if now >= *deadline => {
                    error!("timed out waiting for payload response from auctioneer");
                    delivery.fail(server, &self.api, &ProposerApiError::InternalServerError);
                }
                Stage::AwaitingSlotStart { at, .. } if now >= *at => {
                    let Stage::AwaitingSlotStart { fetched, .. } =
                        replace(&mut delivery.stage, Stage::Done)
                    else {
                        continue;
                    };
                    self.publish(server, index, *fetched, SlotTiming::OnTime);
                }
                Stage::Publishing(publishing) if publishing.unanswered.is_empty() => {
                    self.on_published(server, index);
                }
                Stage::Propagating { until, .. } if now >= *until => {
                    let Stage::Propagating { withheld, response, .. } =
                        replace(&mut delivery.stage, Stage::Done)
                    else {
                        continue;
                    };
                    match withheld {
                        Some(error) => {
                            warn!(error = %error, "get_payload landed in the V1 response-safety buffer, withholding payload");
                            GET_PAYLOAD_V1_RESPONSE_WITHHELD.inc();
                            delivery.fail(server, &self.api, &error);
                        }
                        None => {
                            info!(trace = ?delivery.trace, timestamp = utcnow_ns(), "delivering payload");
                            delivery.finish(server, &self.api, Ok(response));
                        }
                    }
                }
                _ => continue,
            }
            worked = true;
        }

        for delivery in &mut self.deliveries {
            while let Some(waited_out) = delivery
                .callers
                .iter()
                .position(|caller| now.duration_since(caller.received) >= API_REQUEST_TIMEOUT)
            {
                let caller = delivery.callers.swap_remove(waited_out);
                let source_ip = header_ip_addr(&caller.headers).map(|ip| ip.to_string());
                let path = match delivery.version {
                    ProposerApiVersion::V1 => Route::GetPayload.path(),
                    ProposerApiVersion::V2 => Route::GetPayloadV2.path(),
                };
                count_request_timeout(source_ip.as_deref().unwrap_or("unknown"), &path);
                server.respond(caller.responder, 408, &[], &[]);
                worked = true;
            }
        }
        worked
    }

    fn on_published(&mut self, server: &mut ApiServer, index: usize) {
        let delivery = &mut self.deliveries[index];
        let Stage::Publishing(publishing) = replace(&mut delivery.stage, Stage::Done) else {
            return;
        };
        let Publishing { node_outcomes, response, bid, slot_timing, .. } = *publishing;

        let published = MultiBeaconClient::block_published(node_outcomes.into_iter().flatten());
        let outcome =
            self.api.on_block_published(published, delivery.slot, delivery.block_hash, &bid);

        let published_ns = utcnow_ns();
        delivery.trace.beacon_client_broadcast = published_ns;
        delivery.trace.broadcaster_block_broadcast = published_ns;
        delivery.trace.on_deliver_payload = published_ns;
        self.api.save_delivered_payload_info(
            delivery.slot.as_u64(),
            response.data.clone(),
            &bid,
            delivery.proposer.public_key,
            delivery.proposer.fee_recipient,
            &delivery.trace,
            delivery.user_agent.take(),
            delivery.proposer.filtering,
        );

        if delivery.version == ProposerApiVersion::V2 {
            return;
        }
        match outcome {
            PublishOutcome::Success => {
                info!(trace = ?delivery.trace, "payload published and saved!")
            }
            PublishOutcome::Transient => {
                warn!("beacon publish failed (transient), returning payload to proposer");
            }
            PublishOutcome::BlockInvalid => {
                error!("beacon rejected block as invalid, caching failure");
                return delivery.fail(server, &self.api, &ProposerApiError::InternalServerError);
            }
        }

        let propagation =
            Duration::from_millis(self.api.relay_config.target_get_payload_propagation_duration_ms);
        delivery.stage = Stage::Propagating {
            until: Instant::now() + propagation,
            withheld: match slot_timing {
                SlotTiming::WithinResponseBuffer(error) => Some(error),
                SlotTiming::OnTime => None,
            },
            response,
        };
    }
}

pub struct GetPayloadTile<A: Api> {
    server: ApiServer,
    requests: Vec<Inbound>,
    closed: Vec<Token>,
    closed_now: FxHashSet<Token>,
    deliveries: PayloadDeliveries<A>,
}

impl<A: Api> GetPayloadTile<A> {
    pub fn new(addrs: &[SocketAddr], config: &RouterConfig, api: Arc<ProposerApi<A>>) -> Self {
        let served = [(Route::GetPayload, "POST"), (Route::GetPayloadV2, "POST")];
        Self {
            server: ApiServer::new("get_payload", addrs, config, &served),
            requests: Vec::new(),
            closed: Vec::new(),
            closed_now: FxHashSet::default(),
            deliveries: PayloadDeliveries::new(api),
        }
    }
}

impl<A: Api> Tile<HelixSpine> for GetPayloadTile<A> {
    fn loop_body(&mut self, adapter: &mut SpineAdapter<HelixSpine>) {
        let mut requests = take(&mut self.requests);
        let mut worked = self.server.poll(&mut requests, &mut self.closed);
        for request in requests.drain(..) {
            let version = match request.route {
                Route::GetPayload => ProposerApiVersion::V1,
                Route::GetPayloadV2 => ProposerApiVersion::V2,
                route => unreachable!("{route:?} is not served by this tile"),
            };
            self.deliveries.on_request(&mut self.server, request, version);
        }
        self.requests = requests;

        if !self.closed.is_empty() {
            self.closed_now.extend(self.closed.drain(..));
            self.deliveries.drop_callers(&self.closed_now);
            self.closed_now.clear();
        }

        worked |= self.deliveries.poll(&mut self.server, Instant::now());
        if worked {
            adapter.mark_work();
        }
    }
}
