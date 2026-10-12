use std::{net::SocketAddr, sync::Arc};

use flux::{
    tile::Tile,
    timing::{Duration, Instant, Nanos},
};
use flux_network::{Event, Network, TcpGroupConfig, Token};
use flux_utils::{DCachePtr, SharedVector};
use helix_common::{
    BuilderConfig, FxDashMap, SubmissionTrace,
    api::builder_api::MAX_PAYLOAD_LENGTH,
    is_local_dev,
    metrics::{Histogram, SUB_CLIENT_TO_SERVER_LATENCY},
    utils::utcnow_ns,
};
use helix_tcp_types::BID_SUB_HEADER_SIZE;
use helix_types::BlsPublicKeyBytes;
use rustc_hash::FxHashMap;
use ssz::{Decode, Encode};
use tracing::info;
use uuid::Uuid;

use crate::{
    HelixSpine,
    auctioneer::{InternalBidSubmissionHeader, SubmissionRef, SubmissionRefKind},
    housekeeper::SlotUpdate,
    spine::messages::{NewBidSubmission, NewTcpBidSubmission, SlotMsg, SubmissionResultWithRef},
};

pub mod types;

pub use helix_tcp_types::{
    BidSubmissionFlags, BidSubmissionHeader, BidSubmissionResponse, RegistrationMsg,
};

pub use crate::tcp_bid_recv::types::{
    BidSubmissionError, response_from_bid_submission_error, response_from_submission_result,
};

type SubmissionError = (Token, Option<u32>, Option<Uuid>, BidSubmissionError);

/// flux reserves a frame's dcache slot as soon as its length header arrives, before
/// registration is checked, so this bounds what any peer can claim. It is the HTTP body limit,
/// which also caps decompression. Not the queue MTU (6 MiB): an uncompressed block at the
/// 10 MiB consensus payload limit plus its blobs exceeds that.
const MAX_FRAME_SIZE: usize = BID_SUB_HEADER_SIZE + MAX_PAYLOAD_LENGTH;

/// Clients send the registration as their first frame on connect, so a peer still
/// unregistered after this is dropped.
const REGISTRATION_TIMEOUT_MS: u64 = 1_000;

/// `submissions_received + header_parse_errors == messages_from_registered`, and
/// `registration_ok + registration_invalid == registration_attempts`.
#[derive(Default)]
struct Stats {
    accepted: u32,
    reconnected: u32,
    disconnected: u32,
    registration_ok: u32,
    registration_invalid: u32,
    /// Unregistered peers dropped on timeout or evicted by a newer one.
    registration_timeouts: u32,
    submissions_received: u32,
    header_parse_errors: u32,
    results_sent: u32,
}

pub struct BidSubmissionTcpListener {
    listener: Network,

    api_key_cache: Arc<FxDashMap<String, Vec<BuilderConfig>>>,

    to_disconnect: Vec<Token>,
    registered: FxHashMap<Token, BlsPublicKeyBytes>,
    /// Accepted but not yet registered, oldest first, with their accept time. A new peer
    /// past `max_pending` evicts the oldest.
    pending: Vec<(Token, Instant)>,
    max_pending: usize,
    registration_timeout: Duration,
    submission_errors: Vec<SubmissionError>,
    send_buf: Vec<u8>,

    slot_events: Arc<SharedVector<SlotUpdate>>,
    bid_slot: u64,
    stats: Stats,
    client_to_server_latency: Histogram,
}

impl BidSubmissionTcpListener {
    pub fn new(
        listener_addrs: &[SocketAddr],
        api_key_cache: Arc<FxDashMap<String, Vec<BuilderConfig>>>,
        max_connections: usize,
        dcache_ptr: DCachePtr,
        slot_events: Arc<SharedVector<SlotUpdate>>,
    ) -> Self {
        // TODO: enable telemetry once the per-connection shm queue leak is fixed
        // Telemetry creates 4 shm queues per accepted connection keyed by peer
        // addr incl. ephemeral port; never freed, so reconnect churn leaks
        // /dev/shm until the fix lands in flux.
        let mut listener = Network::default().with_dcache(dcache_ptr);
        let group = listener.add_group(TcpGroupConfig {
            socket_buf_size: Some(64 * 1024 * 1024), // 64MB
            max_frame_size: MAX_FRAME_SIZE,
            ..Default::default()
        });
        // One socket per address in the same Network: connection tokens stay unique, so
        // submission results still reach the right connection.
        for addr in listener_addrs {
            listener
                .listen(group, *addr)
                .unwrap_or_else(|e| panic!("failed to initialise the TCP listener on {addr}: {e}"));
        }

        Self {
            listener,
            api_key_cache,
            to_disconnect: Vec::with_capacity(max_connections),
            registered: FxHashMap::with_capacity_and_hasher(max_connections, Default::default()),
            pending: Vec::with_capacity(max_connections),
            max_pending: max_connections.max(1),
            registration_timeout: Duration::from_millis(REGISTRATION_TIMEOUT_MS),
            submission_errors: Vec::with_capacity(max_connections),
            send_buf: Vec::new(),
            slot_events,
            bid_slot: 0,
            stats: Stats::default(),
            client_to_server_latency: SUB_CLIENT_TO_SERVER_LATENCY.with_label_values(&["tcp"]),
        }
    }

    fn on_slot_msg(&mut self, msg: SlotMsg) {
        let Some(ev) = self.slot_events.get(msg.slot_update_id) else { return };
        let bid_slot = ev.bid_slot.as_u64();
        if bid_slot <= self.bid_slot {
            return;
        }
        self.report_slot_stats();
        self.bid_slot = bid_slot;
    }

    fn report_slot_stats(&mut self) {
        if self.bid_slot == 0 {
            return;
        }
        let stats = std::mem::take(&mut self.stats);
        info!(
            bid_slot = self.bid_slot,
            accepted = stats.accepted,
            reconnected = stats.reconnected,
            disconnected = stats.disconnected,
            registration_attempts = stats.registration_ok + stats.registration_invalid,
            registration_ok = stats.registration_ok,
            registration_invalid = stats.registration_invalid,
            registration_timeouts = stats.registration_timeouts,
            messages_from_registered = stats.submissions_received + stats.header_parse_errors,
            submissions_received = stats.submissions_received,
            header_parse_errors = stats.header_parse_errors,
            results_sent = stats.results_sent,
            "tcp bid recv slot stats"
        );
    }
}

impl Tile<HelixSpine> for BidSubmissionTcpListener {
    fn loop_body(&mut self, adapter: &mut flux::spine::SpineAdapter<HelixSpine>) {
        adapter.consume(|msg: SlotMsg, _| self.on_slot_msg(msg));

        self.listener.poll_with_produce(&mut adapter.producers, |event| match event {
            Event::Accepted { token: stream, peer_addr, .. } => {
                tracing::trace!("connected to new peer {:?} with token {:?}", peer_addr, stream);
                self.stats.accepted += 1;
                if self.pending.len() >= self.max_pending {
                    let (oldest, _) = self.pending.remove(0);
                    self.stats.registration_timeouts += 1;
                    self.to_disconnect.push(oldest);
                }
                self.pending.push((stream, Instant::now()));
                None
            }
            Event::Connected { token, .. } => {
                tracing::trace!("reconnected to peer with token {:?}", token);
                self.stats.reconnected += 1;
                None
            }
            Event::Disconnected { token, .. } => {
                tracing::trace!("disconnected from peer with token {:?}", token);
                if self.registered.remove(&token).is_none() &&
                    let Some(i) = self.pending.iter().position(|(t, _)| *t == token)
                {
                    self.pending.remove(i);
                }
                self.stats.disconnected += 1;
                None
            }
            Event::Message { token, payload, send_ts, .. } => {
                if let Some(expected_pubkey) = self.registered.get(&token) {
                    let header = match BidSubmissionHeader::try_from(payload) {
                        Ok(header) => header,
                        Err(e) => {
                            tracing::error!("{e} failed to parse the bid submission header");
                            self.stats.header_parse_errors += 1;
                            self.submission_errors.push((
                                token,
                                None,
                                None,
                                BidSubmissionError::Parse(e),
                            ));
                            return None;
                        }
                    };
                    self.stats.submissions_received += 1;

                    let id = Uuid::new_v4();

                    let submission_ref = SubmissionRef::tcp(token.0, header.sequence_number);

                    let now = utcnow_ns();
                    self.client_to_server_latency
                        .observe((now.saturating_sub(send_ts.0) / 1000) as f64);

                    let trace = SubmissionTrace {
                        receive_ns: Nanos(now),
                        read_body_ns: Nanos(now),
                        ..Default::default()
                    };

                    Some(NewTcpBidSubmission {
                        inner: NewBidSubmission {
                            payload_offset: BID_SUB_HEADER_SIZE,
                            header: InternalBidSubmissionHeader::from_tcp_header(id, header),
                            submission_ref,
                            trace,
                            expected_pubkey: *expected_pubkey,
                            has_expected_pubkey: true,
                            ..Default::default()
                        },
                    })
                } else {
                    if let Some(i) = self.pending.iter().position(|(t, _)| *t == token) {
                        self.pending.remove(i);
                    }
                    match RegistrationMsg::from_ssz_bytes(payload) {
                        Ok(msg) => {
                            let api_key = Uuid::from_bytes(msg.api_key).to_string();
                            if self.api_key_cache.get(&api_key).is_some_and(|b| {
                                b.iter().any(|b| {
                                    b.pub_key == msg.builder_pubkey &&
                                        b.builder_info.tcp_submissions
                                })
                            }) || (is_local_dev() && self.api_key_cache.contains_key(&api_key))
                            {
                                self.registered.insert(token, msg.builder_pubkey);
                                self.stats.registration_ok += 1;
                            } else {
                                // The key may be a builder's real one sent with the wrong
                                // pubkey, so only a prefix is logged.
                                tracing::error!(
                                    api_key_prefix = &api_key[..8],
                                    builder_pubkey = %msg.builder_pubkey,
                                    "unknown api key and pubkey pair, disconnecting peer"
                                );
                                self.stats.registration_invalid += 1;
                                self.to_disconnect.push(token);
                            }
                        }
                        Err(e) => {
                            tracing::error!(err=?e, "invalid registration message");
                            self.stats.registration_invalid += 1;
                            self.to_disconnect.push(token);
                        }
                    }
                    None
                }
            }
        });

        while let Some(&(token, accepted_at)) = self.pending.first() &&
            accepted_at.elapsed() > self.registration_timeout
        {
            self.pending.remove(0);
            self.stats.registration_timeouts += 1;
            self.to_disconnect.push(token);
        }

        for token in self.to_disconnect.drain(..) {
            self.listener.disconnect(token);
            self.registered.remove(&token);
        }

        for (token, seq_num, request_id, err) in self.submission_errors.drain(..) {
            self.send_buf.clear();
            response_from_bid_submission_error(seq_num, request_id, &err)
                .ssz_append(&mut self.send_buf);
            self.listener.send_with(token, |buffer| buffer.extend_from_slice(&self.send_buf));
        }

        adapter.consume(|r: SubmissionResultWithRef, _producers| {
            if r.sub_ref.kind != SubmissionRefKind::Tcp {
                return;
            }
            let (id, token, seq_num) = (r.submission_id, r.sub_ref.id, r.sub_ref.seq_num);
            let response =
                response_from_submission_result(seq_num, id, r.tcp_status, r.error_msg.as_str());
            tracing::debug!("submission result: {}", response);
            self.stats.results_sent += 1;
            self.send_buf.clear();
            response.ssz_append(&mut self.send_buf);
            self.listener
                .send_with(Token(token), |buffer| buffer.extend_from_slice(&self.send_buf));
        });
    }
}
