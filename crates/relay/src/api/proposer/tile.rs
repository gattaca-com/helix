use std::{
    cmp::Reverse,
    collections::{BinaryHeap, VecDeque},
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_primitives::{B256, U256};
use crossbeam_channel::{Receiver, Sender};
use flux::{spine::SpineAdapter, tile::Tile, timing::Repeater};
use flux_network::Token;
use flux_utils::SharedVector;
use helix_common::{
    GetHeaderTrace, Route, RouterConfig,
    api::{builder_api::BuilderGetValidatorsResponseEntry, proposer_api::GetHeaderParams},
    decoder::{Encoding, HEADER_SSZ},
    utils::extract_request_id,
};
use helix_types::{ForkName, Slot};
use rustc_hash::{FxHashMap, FxHashSet};
use ssz::Encode;
use tracing::{debug, error, info, info_span, trace};

use super::{
    CONSENSUS_VERSION_HEADER, ProposerApi, ProposerApiError,
    get_header::{SignedBidCache, TimeoutGuard},
    header_stream::AdmittedStream,
};
use crate::{
    HelixSpine,
    api::{
        Api,
        router::count_request_timeout,
        server::{ApiServer, Inbound, Responder},
        service::API_REQUEST_TIMEOUT,
    },
    auctioneer::{GetHeaderResult, Reply},
    housekeeper::SlotUpdate,
    spine::messages::{ProposerRequestKind, SlotMsg},
};

const JSON: (&str, &str) = ("content-type", "application/json");
/// Answers written per turn. The rest wait a turn, so that a burst of answers does not
/// keep the tile from reading new requests and releasing held ones on time.
const MAX_ANSWERS_PER_TURN: usize = 32;
/// Requests released to the auctioneer, and requests timed out, per turn. Either is cheap, so
/// this is far above the answers: it only bounds a turn in which thousands fall due at once.
const MAX_DUE_PER_TURN: usize = 256;
/// Deadlines looked at per turn, those of requests already gone included.
const MAX_DEADLINES_PER_TURN: usize = 4096;
const LIMITER_PRUNE_INTERVAL_SECS: u64 = 60;

/// A `get_header` request between its arrival and its answer. Dropping it unanswered
/// reports the caller as having given up, through `guard`.
struct PendingHeader<A: Api> {
    id: u64,
    responder: Responder,
    params: GetHeaderParams,
    encoding: Encoding,
    peer: SocketAddr,
    ip_addr: Option<IpAddr>,
    is_mev_boost: bool,
    user_agent: Option<String>,
    trace: GetHeaderTrace,
    received: Instant,
    /// When to ask the auctioneer; `None` once asked.
    hold_until: Option<Instant>,
    guard: TimeoutGuard<A>,
    span: tracing::Span,
}

/// An open header stream. It asks the auctioneer for the best bid every `interval` from
/// `next_ask` until `end`, and sends each bid that differs from the one before.
struct HeaderStream {
    token: Token,
    params: GetHeaderParams,
    fork: ForkName,
    is_mev_boost: bool,
    user_agent: Option<String>,
    ip_addr: Option<IpAddr>,
    peer: SocketAddr,
    trace: GetHeaderTrace,
    next_ask: Instant,
    /// Whether the auctioneer's answer is awaited. The next ask waits for it, however
    /// late it comes.
    asked: bool,
    end: Instant,
    interval: Duration,
    last_sent: Option<(B256, U256)>,
    delivered: usize,
    span: tracing::Span,
}

#[derive(Debug, PartialEq)]
enum Due {
    Ask,
    End,
    Nothing,
}

impl HeaderStream {
    /// What the stream is due at `now`. An ask sets the time of the one after it.
    fn due(&mut self, now: Instant) -> Due {
        if now >= self.end {
            return Due::End;
        }
        if self.asked || now < self.next_ask {
            return Due::Nothing;
        }
        // An ask that comes late, held up by the answer before it, does not bring the
        // ones after it closer together.
        self.next_ask += self.interval;
        if self.next_ask <= now {
            self.next_ask = now + self.interval;
        }
        Due::Ask
    }

    /// Queues the next ask, unless the end, queued at admission, comes first.
    fn wake_for_next_ask(&self, id: u64, wakes: &mut BinaryHeap<Reverse<(Instant, u64)>>) {
        if self.next_ask < self.end {
            wakes.push(Reverse((self.next_ask, id)));
        }
    }
}

/// Serves the proposer API without the async runtime.
pub struct ProposerApiTile<A: Api> {
    server: ApiServer,
    requests: Vec<Inbound>,
    closed: Vec<Token>,
    api: Arc<ProposerApi<A>>,
    terminating: Arc<AtomicBool>,
    slot_events: Arc<SharedVector<SlotUpdate>>,
    /// The chain's head and the duty of the slot after it, as the housekeeper last
    /// announced them.
    head_slot: Slot,
    duty: Option<BuilderGetValidatorsResponseEntry>,
    headers: FxHashMap<u64, PendingHeader<A>>,
    /// When each request's hold ends, earliest first. An entry outlives a request dropped
    /// before it is due.
    holds: BinaryHeap<Reverse<(Instant, u64)>>,
    /// When each request times out, in arrival order, which is also the order they fall
    /// due in. An entry outlives a request answered or dropped before then.
    timeouts: VecDeque<(Instant, u64)>,
    streams: FxHashMap<u64, HeaderStream>,
    /// When to look at each stream next, earliest first: its end, queued at admission, and
    /// its next ask while no answer is awaited. An entry outlives a stream that left early.
    stream_wakes: BinaryHeap<Reverse<(Instant, u64)>>,
    /// The connections closed this turn, kept for its allocation.
    closed_now: FxHashSet<Token>,
    request_timeout: Duration,
    prune: Repeater,
    prune_due: bool,
    next_id: u64,
    bids_tx: Sender<(u64, GetHeaderResult)>,
    bids_rx: Receiver<(u64, GetHeaderResult)>,
    /// The auctioneer's answers to streams, apart from those to `get_header`.
    stream_bids_tx: Sender<(u64, GetHeaderResult)>,
    stream_bids_rx: Receiver<(u64, GetHeaderResult)>,
    signed: SignedBidCache,
}

impl<A: Api> ProposerApiTile<A> {
    pub fn new(
        addrs: &[SocketAddr],
        stream_addrs: &[SocketAddr],
        config: &RouterConfig,
        api: Arc<ProposerApi<A>>,
        terminating: Arc<AtomicBool>,
        slot_events: Arc<SharedVector<SlotUpdate>>,
    ) -> Self {
        let served =
            [(Route::Status, "GET"), (Route::GetHeader, "GET"), (Route::HeaderStream, "GET")];
        // Unbounded, but it never holds more than one answer per pending request.
        let (bids_tx, bids_rx) = crossbeam_channel::unbounded();
        let (stream_bids_tx, stream_bids_rx) = crossbeam_channel::unbounded();
        Self {
            server: ApiServer::new("proposer_api", addrs, stream_addrs, config, &served),
            requests: Vec::new(),
            closed: Vec::new(),
            api,
            terminating,
            slot_events,
            head_slot: Slot::default(),
            duty: None,
            headers: FxHashMap::default(),
            holds: BinaryHeap::new(),
            timeouts: VecDeque::new(),
            streams: FxHashMap::default(),
            stream_wakes: BinaryHeap::new(),
            closed_now: FxHashSet::default(),
            request_timeout: API_REQUEST_TIMEOUT,
            prune: Repeater::every(flux::timing::Duration::from_secs(LIMITER_PRUNE_INTERVAL_SECS)),
            prune_due: false,
            next_id: 0,
            bids_tx,
            bids_rx,
            stream_bids_tx,
            stream_bids_rx,
            signed: SignedBidCache::default(),
        }
    }

    fn respond_error(&mut self, responder: Responder, error: ProposerApiError) {
        let status = error.status_code().as_u16();
        // A 204 carries no body, and no content-type either.
        if status == 204 {
            self.server.respond(responder, status, &[], &[]);
        } else {
            self.server.respond_text(responder, status, &error.to_string());
        }
    }

    fn on_slot_msg(&mut self, msg: SlotMsg) {
        let Some(update) = self.slot_events.get(msg.slot_update_id) else { return };
        self.head_slot = update.bid_slot.as_u64().saturating_sub(1).into();
        self.duty.clone_from(&update.registration_data);
    }

    fn on_get_header(&mut self, request: Inbound) {
        let mut segments = request.params.split('/');
        let (Some(Ok(slot)), Some(Ok(parent_hash)), Some(Ok(pubkey))) = (
            segments.next().map(str::parse),
            segments.next().map(str::parse),
            segments.next().map(str::parse),
        ) else {
            self.server.respond_text(request.responder, 400, "Invalid URL");
            return;
        };
        let params = GetHeaderParams { slot, parent_hash, pubkey };
        let span = info_span!(
            "get_header",
            id = request.responder.request_id.to_str().unwrap_or_default(),
            slot = params.slot,
            parent_hash = ?params.parent_hash,
        );
        let _entered = span.enter();

        self.api.report_request(
            ProposerRequestKind::GetHeader,
            params.slot,
            params.pubkey,
            request.received_ns,
            extract_request_id(&request.headers),
            &request.headers,
        );

        let validated = match self.api.validate_header_request(
            self.head_slot,
            self.duty.as_ref(),
            &params,
            &request.headers,
            &self.terminating,
        ) {
            Ok(validated) => validated,
            Err(error) => return self.respond_error(request.responder, error),
        };

        let mut guard = self.api.timeout_guard(
            &params,
            &request.headers,
            validated.ip_addr,
            validated.sleep_time,
            validated.timeout_ms,
            validated.timeout_source,
            request.received_ns,
        );
        // With no hold there is no sleep to interrupt: a caller that hangs up before the
        // auctioneer is asked gave up on the fetch, as on `api_port`.
        guard.done_sleep = validated.sleep_time.is_none();
        if let Some(sleep_time) = validated.sleep_time {
            debug!(
                ?sleep_time,
                ms_into_slot = validated.ms_into_slot,
                slot = params.slot,
                pubkey = ?params.pubkey,
                "timing game sleep"
            );
        }

        let received = Instant::now();
        let hold_until = received + validated.sleep_time.unwrap_or_default();
        self.next_id += 1;
        let pending = PendingHeader {
            id: self.next_id,
            responder: request.responder,
            params,
            encoding: Encoding::from_accept(&request.headers),
            peer: request.peer,
            ip_addr: validated.ip_addr,
            is_mev_boost: validated.is_mev_boost,
            user_agent: validated.user_agent,
            trace: GetHeaderTrace {
                receive: request.received_ns,
                validation_complete: validated.validation_complete_ns,
                ..Default::default()
            },
            received,
            hold_until: Some(hold_until),
            guard,
            span: span.clone(),
        };
        self.holds.push(Reverse((hold_until, pending.id)));
        self.timeouts.push_back((received + self.request_timeout, pending.id));
        self.headers.insert(pending.id, pending);
    }

    fn on_header_stream(&mut self, request: Inbound) {
        let mut segments = request.params.split('/');
        let (Some(Ok(slot)), Some(Ok(parent_hash)), Some(Ok(pubkey))) = (
            segments.next().map(str::parse),
            segments.next().map(str::parse),
            segments.next().map(str::parse),
        ) else {
            self.server.respond_text(request.responder, 400, "Invalid URL");
            return;
        };
        let params = GetHeaderParams { slot, parent_hash, pubkey };
        let span = info_span!(
            "header_stream",
            id = request.responder.request_id.to_str().unwrap_or_default(),
            slot = params.slot,
            parent_hash = ?params.parent_hash,
        );
        let _entered = span.enter();

        let admitted = match self.api.admit_stream(
            self.head_slot,
            self.duty.as_ref(),
            &params,
            &request.headers,
            &self.terminating,
        ) {
            Ok(admitted) => admitted,
            Err(error) => return self.respond_error(request.responder, error),
        };
        let AdmittedStream { fork, is_mev_boost, user_agent, ip_addr, interval, .. } = admitted;

        let now = Instant::now();
        let token = request.responder.token;
        if !self.server.accept(request.responder) {
            debug!("header stream caller left before the upgrade");
            return;
        }

        let stream = HeaderStream {
            token,
            params,
            fork,
            is_mev_boost,
            user_agent,
            ip_addr,
            peer: request.peer,
            trace: GetHeaderTrace {
                receive: request.received_ns,
                validation_complete: admitted.validation_complete_ns,
                ..Default::default()
            },
            next_ask: now + admitted.start_in,
            asked: false,
            end: now + admitted.window,
            interval,
            last_sent: None,
            delivered: 0,
            span: span.clone(),
        };
        self.next_id += 1;
        // The end is queued once, here. An ask queues only the ask after it.
        self.stream_wakes.push(Reverse((stream.end, self.next_id)));
        if stream.next_ask < stream.end {
            self.stream_wakes.push(Reverse((stream.next_ask, self.next_id)));
        }
        self.streams.insert(self.next_id, stream);
    }

    /// Asks the auctioneer for the best bid of each stream that is due one, and closes
    /// the streams that have run their time. Returns whether any stream moved on.
    fn advance_streams(&mut self) -> bool {
        let now = Instant::now();
        let terminating = self.terminating.load(Ordering::Relaxed);
        let mut moved = 0;
        for _ in 0..MAX_DEADLINES_PER_TURN {
            let Some(&Reverse((at, id))) = self.stream_wakes.peek() else { break };
            if now < at || moved == MAX_DUE_PER_TURN {
                break;
            }
            self.stream_wakes.pop();
            let Some(stream) = self.streams.get_mut(&id) else { continue };
            let due = if terminating { Due::End } else { stream.due(now) };
            let _entered = stream.span.enter();
            match due {
                // Not expected: an ask is queued only once the one before it is answered.
                Due::Nothing => continue,
                Due::End => {
                    moved += 1;
                    info!(
                        delivered = stream.delivered,
                        hit_deadline = !terminating,
                        "header stream closed"
                    );
                    self.server.close(stream.token);
                    drop(_entered);
                    self.streams.remove(&id);
                    continue;
                }
                Due::Ask => moved += 1,
            }
            let reply = Reply::Tile { request: id, tx: self.stream_bids_tx.clone() };
            let handle = &self.api.auctioneer_handle;
            if handle.get_header_reply(stream.params, stream.is_mev_boost, reply).is_ok() {
                stream.asked = true;
            } else {
                error!("failed to send get_header to auctioneer");
                stream.wake_for_next_ask(id, &mut self.stream_wakes);
            }
        }
        moved > 0
    }

    /// Sends a stream the bid the auctioneer answered its ask with, unless it is the bid
    /// sent last.
    fn deliver_stream_bid(&mut self, id: u64, result: GetHeaderResult) {
        // Gone if it ended or its caller left meanwhile.
        let Some(stream) = self.streams.get_mut(&id) else { return };
        let _entered = stream.span.enter();
        stream.asked = false;
        stream.wake_for_next_ask(id, &mut self.stream_wakes);
        let bid = match result {
            Ok(bid) => bid,
            Err(error) => {
                trace!(%error, "no bid to stream");
                return;
            }
        };
        let sent = (*bid.block_hash(), *bid.value());
        if stream.last_sent.replace(sent) == Some(sent) {
            return;
        }

        let bid = self.api.frame_bid(
            bid,
            stream.params,
            stream.fork,
            stream.trace,
            stream.is_mev_boost,
            stream.ip_addr,
            Some(&mut self.signed),
        );
        // Too late, counting the signing: the end queued at admission closes the stream.
        if Instant::now() >= stream.end {
            return;
        }
        if self.server.send(stream.token, &bid.frame) {
            stream.delivered += 1;
            self.api.record_streamed(bid, stream.params, stream.user_agent.clone(), stream.peer);
        } else {
            debug!(delivered = stream.delivered, "failed to send bid, header stream closed");
            drop(_entered);
            self.streams.remove(&id);
        }
    }

    /// Asks the auctioneer for the requests whose hold has ended and answers 408 to
    /// those that waited too long. Returns whether any request moved on.
    fn advance_headers(&mut self) -> bool {
        let now = Instant::now();
        let released = self.release_held(now);
        let timed_out = self.time_out(now);
        released || timed_out
    }

    fn release_held(&mut self, now: Instant) -> bool {
        let mut released = 0;
        for _ in 0..MAX_DEADLINES_PER_TURN {
            let Some(&Reverse((at, id))) = self.holds.peek() else { break };
            if now < at || released == MAX_DUE_PER_TURN {
                break;
            }
            self.holds.pop();
            let Some(pending) = self.headers.get_mut(&id) else { continue };
            // Held past its timeout: left for `time_out`, which answers it 408.
            if now.duration_since(pending.received) >= self.request_timeout {
                continue;
            }

            released += 1;
            pending.hold_until = None;
            pending.guard.done_sleep = true;
            let reply = Reply::Tile { request: pending.id, tx: self.bids_tx.clone() };
            let handle = &self.api.auctioneer_handle;
            let sent = pending
                .span
                .in_scope(|| handle.get_header_reply(pending.params, pending.is_mev_boost, reply));
            if sent.is_err() {
                let Some(mut pending) = self.headers.remove(&id) else { continue };
                let _entered = pending.span.enter();
                error!("failed to send get_header to auctioneer");
                pending.guard.timed_out = None;
                self.respond_error(pending.responder, ProposerApiError::InternalServerError);
            }
        }
        released > 0
    }

    fn time_out(&mut self, now: Instant) -> bool {
        let mut timed_out = 0;
        for _ in 0..MAX_DEADLINES_PER_TURN {
            let Some(&(at, id)) = self.timeouts.front() else { break };
            if now < at || timed_out == MAX_DUE_PER_TURN {
                break;
            }
            let Some(pending) = self.headers.get(&id) else {
                self.timeouts.pop_front();
                continue;
            };
            // An answer that is already here must not lose to the timeout, and the ones
            // past this turn's budget are still queued. Only the timeouts wait for them.
            if pending.hold_until.is_none() && !self.bids_rx.is_empty() {
                break;
            }
            self.timeouts.pop_front();
            let Some(pending) = self.headers.remove(&id) else { continue };
            timed_out += 1;
            let source_ip = pending.ip_addr.map(|ip| ip.to_string());
            let path = Route::GetHeader.path();
            count_request_timeout(source_ip.as_deref().unwrap_or("unknown"), &path);
            self.server.respond(pending.responder, 408, &[], &[]);
        }
        timed_out > 0
    }

    /// Answers the requests the auctioneer has replied to.
    fn deliver_bids(&mut self) -> bool {
        let mut worked = false;
        for _ in 0..MAX_ANSWERS_PER_TURN {
            let Ok((id, result)) = self.bids_rx.try_recv() else { break };
            worked = true;
            // Gone if its caller disconnected or timed out meanwhile.
            let Some(mut pending) = self.headers.remove(&id) else { continue };
            let span = pending.span.clone();
            let _entered = span.enter();
            pending.guard.done_fetch = true;

            let bid = match result {
                Ok(bid) => bid,
                Err(error) => {
                    self.respond_error(pending.responder, error);
                    continue;
                }
            };
            let (signed_bid, fork) = self.api.serve_bid(
                bid,
                pending.params,
                pending.trace,
                pending.is_mev_boost,
                pending.user_agent,
                pending.ip_addr,
                pending.peer,
                Some(&mut self.signed),
            );
            match pending.encoding {
                Encoding::Json => match serde_json::to_vec(&signed_bid) {
                    Ok(body) => self.server.respond(pending.responder, 200, &[JSON], &body),
                    Err(error) => self.respond_error(pending.responder, error.into()),
                },
                Encoding::Ssz => {
                    let fork = fork.to_string();
                    let headers = [("content-type", HEADER_SSZ), (CONSENSUS_VERSION_HEADER, &fork)];
                    let body = signed_bid.data.as_ssz_bytes();
                    self.server.respond(pending.responder, 200, &headers, &body);
                }
            }
        }
        worked
    }
}

impl<A: Api> Tile<HelixSpine> for ProposerApiTile<A> {
    fn on_attach(&mut self, adapter: &mut SpineAdapter<HelixSpine>) {
        // Otherwise the tile starts listening at its first turn, and loses a slot
        // announced between the seed below and then.
        adapter.subscribe_broadcast::<SlotMsg>();
    }

    fn try_init(&mut self, _adapter: &mut SpineAdapter<HelixSpine>) -> bool {
        // What the housekeeper announced before this tile was attached.
        (self.head_slot, self.duty) = self.api.curr_slot_info.slot_info();
        true
    }

    fn loop_body(&mut self, adapter: &mut SpineAdapter<HelixSpine>) {
        adapter.consume(|msg: SlotMsg, _| self.on_slot_msg(msg));

        let mut requests = std::mem::take(&mut self.requests);
        let mut worked = self.server.poll(&mut requests, &mut self.closed);
        for request in requests.drain(..) {
            match request.route {
                Route::Status => {
                    let terminating = self.terminating.load(Ordering::Relaxed);
                    let status = if terminating { 503 } else { 200 };
                    self.server.respond(request.responder, status, &[], &[]);
                }
                Route::GetHeader => self.on_get_header(request),
                Route::HeaderStream => self.on_header_stream(request),
                route => unreachable!("{route:?} is not served by this tile"),
            }
        }
        self.requests = requests;
        // After the requests: one that arrived with its connection's close is pending
        // by now, and must be dropped as abandoned rather than served to nobody.
        if !self.closed.is_empty() {
            self.closed_now.extend(self.closed.drain(..));
            let closed = &self.closed_now;
            self.headers.retain(|_, pending| !closed.contains(&pending.responder.token));
            self.streams.retain(|_, stream| {
                let open = !closed.contains(&stream.token);
                if !open {
                    let _entered = stream.span.enter();
                    info!(
                        delivered = stream.delivered,
                        hit_deadline = false,
                        "header stream closed"
                    );
                }
                open
            });
            self.closed_now.clear();
        }

        // Answers first: one that is already here must not lose to the timeout sweep.
        worked |= self.deliver_bids();
        worked |= self.advance_headers();
        // After everything get_header is due, so a burst of stream answers cannot hold
        // an answer or a release up.
        for _ in 0..MAX_ANSWERS_PER_TURN {
            let Ok((id, result)) = self.stream_bids_rx.try_recv() else { break };
            worked = true;
            self.deliver_stream_bid(id, result);
        }
        worked |= self.advance_streams();
        if worked {
            adapter.mark_work();
        }

        // The sweep stops the tile for as long as it takes, so it waits for a moment
        // with nobody held.
        self.prune_due |= self.prune.fired();
        if self.prune_due && self.headers.is_empty() && self.streams.is_empty() {
            self.prune_due = false;
            self.server.prune_limiters();
        }
    }

    fn teardown(mut self, _adapter: &mut SpineAdapter<HelixSpine>) {
        // The callers still held are cut off by the shutdown: they did not give up, and
        // are not reported as if they had.
        for (_, pending) in self.headers.drain() {
            std::mem::forget(pending.guard);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(now: Instant, start_in_ms: u64, window_ms: u64) -> HeaderStream {
        HeaderStream {
            token: Token(0),
            params: GetHeaderParams {
                slot: 1,
                parent_hash: Default::default(),
                pubkey: Default::default(),
            },
            fork: ForkName::Fulu,
            is_mev_boost: true,
            user_agent: None,
            ip_addr: None,
            peer: "127.0.0.1:1".parse().unwrap(),
            trace: GetHeaderTrace::default(),
            next_ask: now + Duration::from_millis(start_in_ms),
            asked: false,
            end: now + Duration::from_millis(window_ms),
            interval: Duration::from_millis(5),
            last_sent: None,
            delivered: 0,
            span: tracing::Span::none(),
        }
    }

    #[test]
    fn a_stream_asks_every_interval_one_answer_at_a_time_until_its_end() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut stream = stream(t0, 100, 130);

        assert_eq!(stream.due(at(99)), Due::Nothing);
        assert_eq!(stream.due(at(100)), Due::Ask);
        assert_eq!(stream.due(at(104)), Due::Nothing);
        assert_eq!(stream.due(at(105)), Due::Ask);

        // No second ask while the answer to the first is awaited.
        stream.asked = true;
        assert_eq!(stream.due(at(117)), Due::Nothing);
        stream.asked = false;
        // The late ask goes out at once, and the next a whole interval after it.
        assert_eq!(stream.due(at(117)), Due::Ask);
        assert_eq!(stream.due(at(121)), Due::Nothing);
        assert_eq!(stream.due(at(122)), Due::Ask);

        stream.asked = true;
        assert_eq!(stream.due(at(130)), Due::End, "the end does not wait for an answer");
    }

    #[test]
    fn a_stream_with_no_time_left_ends_without_asking() {
        let t0 = Instant::now();
        assert_eq!(stream(t0, 0, 0).due(t0), Due::End);
    }
}
