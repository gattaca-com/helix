use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy_primitives::{Address, B256, U256};
use axum::{
    Extension,
    extract::{
        ConnectInfo, Path,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::IntoResponse,
};
use helix_common::{
    GET_HEADER_REQUEST_CUTOFF_MS, GetHeaderTrace, RequestTimings,
    api::{
        HEADER_START_TIME_UNIX_MS, builder_api::BuilderGetValidatorsResponseEntry,
        proposer_api::GetHeaderParams,
    },
    api_provider::{ApiProvider, header_u64},
    utils::{extract_request_id, utcnow_ms, utcnow_ns},
};
use helix_types::{ForkName, SignedBuilderBid, Slot};
use http::HeaderMap;
use ssz::Encode;
use tokio::time::{Instant, MissedTickBehavior};
use tracing::{Instrument, debug, error, info, trace, warn};

use super::{
    ProposerApi,
    error::ProposerApiError,
    get_header::{SignedBidCache, ValidatedHeaderRequest, resign_builder_bid},
};
use crate::{
    api::{Api, router::Terminating},
    auctioneer::PayloadEntry,
    spine::messages::GetHeaderServed,
};

/// Frame layout: `[kind: u8][fork: u8][ssz SignedBuilderBid]`.
const FRAME_HEADER_LEN: usize = 2;
const FRAME_KIND_BID: u8 = 1;

impl<A: Api> ProposerApi<A> {
    #[tracing::instrument(skip_all, err(level = tracing::Level::TRACE), fields(id =% extract_request_id(&headers), slot = params.slot, parent_hash =? params.parent_hash))]
    pub async fn header_stream(
        Extension(proposer_api): Extension<Arc<ProposerApi<A>>>,
        Extension(timings): Extension<RequestTimings>,
        Extension(Terminating(terminating)): Extension<Terminating>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        headers: HeaderMap,
        Path(params): Path<GetHeaderParams>,
        ws: WebSocketUpgrade,
    ) -> Result<impl IntoResponse, ProposerApiError> {
        trace!("starting call");

        let (head_slot, duty) = proposer_api.curr_slot_info.slot_info();
        let admitted =
            proposer_api.admit_stream(head_slot, duty.as_ref(), &params, &headers, &terminating)?;

        let trace = GetHeaderTrace {
            receive: timings.on_receive_ns,
            validation_complete: admitted.validation_complete_ns,
            ..Default::default()
        };
        let now = Instant::now();
        let AdmittedStream { fork, is_mev_boost, user_agent, ip_addr, interval, .. } = admitted;
        let (start, end) = (now + admitted.start_in, now + admitted.window);

        let stream = HeaderStream {
            api: proposer_api,
            terminating,
            params,
            fork,
            is_mev_boost,
            user_agent,
            ip_addr,
            peer,
            trace,
            start,
            end,
            interval,
        };

        Ok(ws
            .on_failed_upgrade(|error| warn!(%error, "header stream upgrade failed"))
            .on_upgrade(move |socket| stream.run(socket).in_current_span()))
    }
}

/// A header stream that passed validation: who it is for and when it runs.
pub(super) struct AdmittedStream {
    pub fork: ForkName,
    pub is_mev_boost: bool,
    pub user_agent: Option<String>,
    pub ip_addr: Option<IpAddr>,
    pub validation_complete_ns: u64,
    /// From now until the first bid is asked for.
    pub start_in: Duration,
    /// From now until the stream ends.
    pub window: Duration,
    /// Between one bid being asked for and the next.
    pub interval: Duration,
}

impl<A: Api> ProposerApi<A> {
    /// `head_slot` and `duty` are the chain's head and the duty of the slot after it, as
    /// the housekeeper last announced them.
    pub(super) fn admit_stream(
        &self,
        head_slot: Slot,
        duty: Option<&BuilderGetValidatorsResponseEntry>,
        params: &GetHeaderParams,
        headers: &HeaderMap,
        terminating: &AtomicBool,
    ) -> Result<AdmittedStream, ProposerApiError> {
        let config = &self.relay_config.header_stream;

        let ValidatedHeaderRequest {
            ms_into_slot,
            validation_complete_ns,
            user_agent,
            is_mev_boost,
            timeout_ms,
            ip_addr,
            ..
        } = self.validate_header_request(head_slot, duty, params, headers, terminating)?;
        // Validation refuses a slot without a duty.
        let Some(duty) = duty else { return Err(ProposerApiError::ProposerNotRegistered) };

        self.api_provider
            .admit_header_stream(params, headers, &duty.entry.preferences, config)
            .map_err(|reason| {
                warn!(slot = params.slot, proposer = %params.pubkey, reason, "refusing header stream");
                ProposerApiError::StreamNotAdmitted
            })?;

        let Some(timeout_ms) = timeout_ms else {
            return Err(ProposerApiError::InvalidGetHeader("missing or invalid x-timeout-ms"));
        };

        let handshake_ms = header_u64(headers, HEADER_START_TIME_UNIX_MS)
            .map(|start_time_ms| utcnow_ms().saturating_sub(start_time_ms))
            .unwrap_or(0);

        let window = stream_window(timeout_ms, handshake_ms, ms_into_slot);
        let start_in = window.saturating_sub(Duration::from_millis(config.stream_for_ms));
        let fork = self.chain_info.fork_at_slot(params.slot.into());

        info!(
            ms_into_slot,
            is_mev_boost,
            timeout_ms,
            handshake_ms,
            ?fork,
            start_in_ms = start_in.as_millis(),
            window_ms = (window - start_in).as_millis(),
            "accepting header stream"
        );

        Ok(AdmittedStream {
            fork,
            is_mev_boost,
            user_agent,
            ip_addr,
            validation_complete_ns,
            start_in,
            window,
            interval: Duration::from_millis(config.interval_ms),
        })
    }

    /// Signs the bid and frames it for the proposer. Record it with [`Self::record_streamed`]
    /// once the frame is on its way.
    pub(super) fn frame_bid(
        &self,
        bid: PayloadEntry,
        params: GetHeaderParams,
        fork: ForkName,
        mut trace: GetHeaderTrace,
        is_mev_boost: bool,
        ip_addr: Option<IpAddr>,
        signed: Option<&mut SignedBidCache>,
    ) -> StreamedBid {
        trace.best_bid_fetched = utcnow_ns();

        let block_hash = *bid.block_hash();
        let value = *bid.value();
        let ep = bid.execution_payload();
        let proposer_fee_recipient = ep.fee_recipient;
        let block_number = ep.block_number;
        let extra_data = ep.extra_data.to_vec();
        let builder_pubkey = *bid.bid_data_ref().builder_pubkey;

        let key = bid.receive_ns().map(|received| (block_hash, value, received));
        let sign = || resign_builder_bid(bid.into_builder_bid_slow(), &self.signing_context, fork);
        let signed_bid = match signed {
            Some(cache) => cache.get_or_sign(key, sign),
            None => sign(),
        };

        StreamedBid {
            frame: build_frame(fork, &signed_bid.data),
            served: GetHeaderServed {
                slot: params.slot,
                receive_ns: trace.receive,
                best_bid_fetched_ns: trace.best_bid_fetched,
                block_hash,
                value,
                builder_pubkey,
                proposer_ip: GetHeaderServed::ip_octets(ip_addr),
                is_mev_boost,
                streamed: true,
                proposer_pubkey: params.pubkey,
                _pad: [0; 6],
            },
            trace,
            proposer_fee_recipient,
            block_number,
            extra_data,
        }
    }

    /// Records a bid as served to the stream it was framed for.
    pub(super) fn record_streamed(
        &self,
        bid: StreamedBid,
        params: GetHeaderParams,
        user_agent: Option<String>,
        peer: SocketAddr,
    ) {
        let served = bid.served;
        info!(block_hash = %served.block_hash, value = ?served.value, "streamed bid");
        self.api_provider.on_header_served(served, peer, &self.header_served);

        // TODO: we might want to save these separately with less data?
        self.db.save_get_header_call(
            params,
            served.block_hash,
            served.value,
            bid.trace,
            served.is_mev_boost,
            user_agent,
            served.builder_pubkey,
            bid.proposer_fee_recipient,
            bid.block_number,
            bid.extra_data,
        );
    }
}

/// A bid framed for one stream, with what recording it as served needs.
pub(super) struct StreamedBid {
    pub(super) frame: Vec<u8>,
    served: GetHeaderServed,
    trace: GetHeaderTrace,
    proposer_fee_recipient: Address,
    block_number: u64,
    extra_data: Vec<u8>,
}

/// Per-connection state, moved into the task that owns the upgraded socket.
struct HeaderStream<A: Api> {
    api: Arc<ProposerApi<A>>,
    terminating: Arc<AtomicBool>,
    params: GetHeaderParams,
    fork: ForkName,
    is_mev_boost: bool,
    user_agent: Option<String>,
    ip_addr: Option<IpAddr>,
    peer: SocketAddr,
    trace: GetHeaderTrace,
    start: Instant,
    end: Instant,
    interval: Duration,
}

enum SendResult {
    Bid,
    Skipped,
    Closed,
}

impl<A: Api> HeaderStream<A> {
    async fn run(self, socket: WebSocket) {
        let mut delivered = 0;
        let hit_deadline =
            tokio::time::timeout_at(self.end, self.stream_bids(socket, &mut delivered))
                .await
                .is_err();

        info!(delivered, hit_deadline, "header stream closed");
    }

    async fn stream_bids(&self, mut socket: WebSocket, delivered: &mut usize) {
        let mut ticker = tokio::time::interval_at(self.start, self.interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let mut last_sent = None;

        loop {
            ticker.tick().await;

            match self.send_bid(&mut socket, &mut last_sent).await {
                SendResult::Bid => *delivered += 1,
                SendResult::Skipped => {}
                SendResult::Closed => return,
            }
        }
    }

    async fn send_bid(
        &self,
        socket: &mut WebSocket,
        last_sent: &mut Option<(B256, U256)>,
    ) -> SendResult {
        if self.terminating.load(Ordering::Relaxed) {
            debug!("terminating, closing stream");
            return SendResult::Closed;
        }

        // TODO: time these
        let Ok(rx) = self.api.auctioneer_handle.get_header(self.params, self.is_mev_boost) else {
            error!("failed to send get_header to auctioneer");
            return SendResult::Skipped;
        };

        let bid = match rx.await {
            Ok(Ok(bid)) => bid,
            Ok(Err(err)) => {
                trace!(%err, "no bid to stream");
                return SendResult::Skipped;
            }
            Err(err) => {
                warn!(%err, "failed to get header from auctioneer");
                return SendResult::Skipped;
            }
        };

        let block_hash = *bid.block_hash();
        let value = *bid.value();
        if last_sent.replace((block_hash, value)) == Some((block_hash, value)) {
            return SendResult::Skipped;
        }

        let mut bid = self.api.frame_bid(
            bid,
            self.params,
            self.fork,
            self.trace,
            self.is_mev_boost,
            self.ip_addr,
            None,
        );
        let frame = std::mem::take(&mut bid.frame);
        if let Err(err) = socket.send(Message::binary(frame)).await {
            debug!(%err, "failed to send bid");
            return SendResult::Closed;
        }
        self.api.record_streamed(bid, self.params, self.user_agent.clone(), self.peer);

        SendResult::Bid
    }
}

pub(super) fn stream_window(timeout_ms: u64, handshake_ms: u64, ms_into_slot: u64) -> Duration {
    Duration::from_millis(
        timeout_ms
            .saturating_sub(handshake_ms)
            .min((GET_HEADER_REQUEST_CUTOFF_MS as u64).saturating_sub(ms_into_slot)),
    )
}

fn build_frame(fork: ForkName, bid: &SignedBuilderBid) -> Vec<u8> {
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + bid.ssz_bytes_len());
    frame.push(FRAME_KIND_BID);
    frame.push(fork_byte(fork));
    bid.ssz_append(&mut frame);
    frame
}

fn fork_byte(fork: ForkName) -> u8 {
    match fork {
        ForkName::Base => 0,
        ForkName::Altair => 1,
        ForkName::Bellatrix => 2,
        ForkName::Capella => 3,
        ForkName::Deneb => 4,
        ForkName::Electra => 5,
        ForkName::Fulu => 6,
        ForkName::Gloas => 7,
        ForkName::Heze => 8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CUTOFF: u64 = GET_HEADER_REQUEST_CUTOFF_MS as u64;

    #[test]
    fn test_stream_window() {
        // Instant handshake: the client's full budget
        assert_eq!(stream_window(950, 0, 0), Duration::from_millis(950));

        // The handshake is charged to the budget, so we stop when the client does
        assert_eq!(stream_window(950, 120, 0), Duration::from_millis(830));

        // Our own cutoff wins when the request comes late in the slot
        assert_eq!(stream_window(950, 0, CUTOFF - 200), Duration::from_millis(200));

        // Handshake longer than the budget, or a clock skewed that way: no window,
        // rather than an underflow
        assert_eq!(stream_window(950, 950, 0), Duration::ZERO);
        assert_eq!(stream_window(950, u64::MAX, 0), Duration::ZERO);

        // Past the cutoff entirely
        assert_eq!(stream_window(950, 0, CUTOFF + 1), Duration::ZERO);
    }
}
