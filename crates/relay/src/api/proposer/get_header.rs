use std::{
    borrow::Cow,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_primitives::{B256, U256};
use axum::{
    Extension,
    extract::{ConnectInfo, Path},
    http::HeaderMap,
    response::IntoResponse,
};
use flux::{
    spine::StandaloneProducer,
    timing::{IngestionTime, Nanos},
    utils::ArrayStr,
};
use helix_common::{
    GET_HEADER_REQUEST_CUTOFF_MS, GetHeaderTrace, RequestTimings,
    api::{builder_api::BuilderGetValidatorsResponseEntry, proposer_api::GetHeaderParams},
    api_provider::{ApiProvider, TimingResult, header_ip_addr},
    chain_info::ChainInfo,
    decoder::{Encoding, HEADER_SSZ},
    metrics::{BID_SIGNING_LATENCY, HEADER_TIMEOUT_FETCH, HEADER_TIMEOUT_SLEEP},
    signing::RelaySigningContext,
    spawn_tracked,
    utils::{extract_request_id, utcnow_ms, utcnow_ns},
};
use helix_types::{BuilderBid, ForkName, GetHeaderResponse, SignedBuilderBid, Slot};
use http::{
    HeaderValue,
    header::{CONTENT_TYPE, USER_AGENT},
};
use ssz::Encode;
use tracing::{Instrument, debug, error, info, trace, warn};

use super::ProposerApi;
use crate::{
    api::{
        Api,
        proposer::{CONSENSUS_VERSION_HEADER, error::ProposerApiError},
        router::Terminating,
    },
    auctioneer::PayloadEntry,
    spine::messages::{GetHeaderServed, GetHeaderTimedOut, ProposerRequestKind},
};

pub(super) struct ValidatedHeaderRequest {
    pub ms_into_slot: u64,
    pub validation_complete_ns: u64,
    pub user_agent: Option<String>,
    pub is_mev_boost: bool,
    pub sleep_time: Option<Duration>,
    pub timeout_ms: Option<u64>,
    pub timeout_source: &'static str,
    pub ip_addr: Option<IpAddr>,
}

impl<A: Api> ProposerApi<A> {
    /// `head_slot` and `duty` are the chain's head and the duty of the slot after it, as
    /// the housekeeper last announced them. `gloas_bid` is set for a request answered with a
    /// Gloas `ExecutionPayloadBid`. Without it, a Gloas slot has no bid to serve.
    pub(super) fn validate_header_request(
        &self,
        head_slot: Slot,
        duty: Option<&BuilderGetValidatorsResponseEntry>,
        params: &GetHeaderParams,
        headers: &HeaderMap,
        terminating: &AtomicBool,
        gloas_bid: bool,
    ) -> Result<ValidatedHeaderRequest, ProposerApiError> {
        if terminating.load(Ordering::Relaxed) || self.local_cache.kill_switch_enabled() {
            return Err(ProposerApiError::ServiceUnavailableError);
        }

        let bid_slot = head_slot.as_u64() + 1;

        if params.slot != bid_slot {
            debug!("request for past slot");
            return Err(ProposerApiError::RequestWrongSlot { request_slot: params.slot, bid_slot });
        }

        if !gloas_bid && self.chain_info.fork_at_slot(bid_slot.into()).gloas_enabled() {
            return Err(ProposerApiError::NoBidPrepared);
        }

        // Only return a bid if there is a proposer connected to this slot.
        let Some(duty) = duty else {
            debug!("proposer duty not found");
            return Err(ProposerApiError::ProposerNotRegistered);
        };

        let ms_into_slot = validate_bid_request_time(&self.chain_info, params)?;
        let validation_complete_ns = utcnow_ns();

        trace!(ms_into_slot, "completed validation");

        let user_agent = self.api_provider.get_metadata(headers);
        let ip_addr = header_ip_addr(headers);

        let TimingResult { is_mev_boost, sleep_time, timeout_ms, timeout_source } = self
            .api_provider
            .get_timing(params, headers, &duty.entry.preferences, ms_into_slot)
            .map_err(ProposerApiError::InvalidGetHeader)?;

        Ok(ValidatedHeaderRequest {
            ms_into_slot,
            validation_complete_ns,
            user_agent,
            is_mev_boost,
            sleep_time,
            timeout_ms,
            timeout_source,
            ip_addr,
        })
    }

    pub(super) fn timeout_guard(
        &self,
        params: &GetHeaderParams,
        headers: &HeaderMap,
        ip_addr: Option<IpAddr>,
        sleep_time: Option<Duration>,
        timeout_ms: Option<u64>,
        timeout_source: &'static str,
        receive_ns: u64,
    ) -> TimeoutGuard<A> {
        let mut timing_guard =
            TimeoutGuard::<A>::new(ip_addr.map(|ip| (ip, self.api_provider.clone())));
        timing_guard.timed_out = Some((
            GetHeaderTimedOut {
                slot: params.slot,
                planned_hold_ms: sleep_time.map_or(0, |hold| hold.as_millis() as u64),
                deadline_ms: timeout_ms.unwrap_or(0),
                deadline_source: ArrayStr::from_str_truncate(timeout_source),
                proposer_pubkey: params.pubkey,
                proposer_ip: GetHeaderServed::ip_octets(ip_addr),
                user_agent: headers
                    .get(USER_AGENT)
                    .and_then(|agent| agent.to_str().ok())
                    .map(ArrayStr::from_str_truncate)
                    .unwrap_or_default(),
                ..Default::default()
            },
            Nanos(receive_ns),
            self.header_timed_out.clone(),
        ));
        timing_guard
    }

    /// Records the bid as served and signs it for the proposer.
    pub(super) fn serve_bid(
        self: &Arc<Self>,
        bid: PayloadEntry,
        params: GetHeaderParams,
        mut trace: GetHeaderTrace,
        is_mev_boost: bool,
        user_agent: Option<String>,
        ip_addr: Option<IpAddr>,
        peer: SocketAddr,
        signed: Option<&mut SignedBidCache>,
        gossiped: Option<&mut LastGossipedPayload>,
    ) -> (GetHeaderResponse, ForkName) {
        let now_ns = utcnow_ns();
        trace.best_bid_fetched = now_ns;
        debug!(trace = ?trace, "best bid fetched");

        let bid_block_hash = *bid.block_hash();
        let value = *bid.value();
        let ep = bid.execution_payload();
        let builder_pubkey = *bid.bid_data_ref().builder_pubkey;
        let proposer_fee_recipient = ep.fee_recipient;
        let block_number = ep.block_number;
        let extra_data = ep.extra_data.to_vec();

        let served = GetHeaderServed {
            slot: params.slot,
            receive_ns: trace.receive,
            best_bid_fetched_ns: trace.best_bid_fetched,
            block_hash: bid_block_hash,
            value,
            builder_pubkey,
            proposer_ip: GetHeaderServed::ip_octets(ip_addr),
            is_mev_boost,
            streamed: false,
            proposer_pubkey: params.pubkey,
            _pad: [0; 6],
        };
        self.api_provider.on_header_served(served, peer, &self.header_served);

        self.db.save_get_header_call(
            params,
            bid_block_hash,
            value,
            trace,
            is_mev_boost,
            user_agent,
            builder_pubkey,
            proposer_fee_recipient,
            block_number,
            extra_data,
        );

        let fork = self.chain_info.fork_at_slot(params.slot.into());
        let payload_and_blobs = bid.payload_and_blobs();
        let bid_data = bid.bid_data_ref().to_owned();
        let key = bid.receive_ns().map(|received| (bid_block_hash, value, received));
        let signed_bid = match signed {
            Some(cache) => cache.get_or_sign(key, || {
                resign_builder_bid(bid.into_builder_bid_slow(), &self.signing_context, fork)
            }),
            None => resign_builder_bid(bid.into_builder_bid_slow(), &self.signing_context, fork),
        };

        if self.relay_config.gossip_payload_on_header && is_mev_boost {
            let ip_gate =
                ip_addr.map(|ip| self.ip_tracker.increment(params.slot, &ip)).unwrap_or_default();
            let operator_share = ip_gate < self.relay_config.ip_frequency_threshold;
            if gossiped.is_none_or(|last| last.record_unless_sent(bid_block_hash, operator_share)) {
                let proposer_api = self.clone();
                spawn_tracked!(
                    async move {
                        info!("gossiping payload");
                        proposer_api
                            .gossip_payload(
                                params.slot.into(),
                                &params.pubkey,
                                Cow::Owned(payload_and_blobs),
                                fork,
                                Cow::Owned(bid_data),
                                operator_share,
                            )
                            .await;
                    }
                    .in_current_span()
                );
            }
        }

        info!(block_hash =% bid_block_hash, ?value, "delivering bid");

        (signed_bid, fork)
    }

    /// Retrieves the best bid header for the specified slot, parent hash, and public key.
    ///
    /// This function accepts a slot number, parent hash and public_key.
    /// 1. Validates that the request's slot is not older than the head slot.
    /// 2. Validates the request timestamp to ensure it's not too late.
    /// 3. Fetches the best bid for the given parameters from the auctioneer.
    ///
    /// The function returns a JSON response containing the best bid if found.
    ///
    /// Implements this API: <https://ethereum.github.io/builder-specs/#/Builder/getHeader>
    #[tracing::instrument(skip_all, err(level = tracing::Level::TRACE), fields(id =% extract_request_id(&headers), slot = params.slot, parent_hash =? params.parent_hash))]
    pub async fn get_header(
        Extension(proposer_api): Extension<Arc<ProposerApi<A>>>,
        Extension(timings): Extension<RequestTimings>,
        Extension(Terminating(terminating)): Extension<Terminating>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        headers: HeaderMap,
        Path(params): Path<GetHeaderParams>,
    ) -> Result<impl IntoResponse, ProposerApiError> {
        trace!("starting call");

        proposer_api.report_request(
            ProposerRequestKind::GetHeader,
            params.slot,
            params.pubkey,
            timings.on_receive_ns,
            extract_request_id(&headers),
            &headers,
        );

        let ValidatedHeaderRequest {
            ms_into_slot,
            validation_complete_ns,
            user_agent,
            is_mev_boost,
            sleep_time,
            timeout_ms,
            timeout_source,
            ip_addr,
            ..
        } = {
            let (head_slot, duty) = proposer_api.curr_slot_info.slot_info();
            let duty = duty.as_ref();
            proposer_api.validate_header_request(
                head_slot,
                duty,
                &params,
                &headers,
                &terminating,
                false,
            )?
        };

        let trace = GetHeaderTrace {
            receive: timings.on_receive_ns,
            validation_complete: validation_complete_ns,
            ..Default::default()
        };

        let mut timing_guard = proposer_api.timeout_guard(
            &params,
            &headers,
            ip_addr,
            sleep_time,
            timeout_ms,
            timeout_source,
            timings.on_receive_ns,
        );

        if let Some(sleep_time) = sleep_time {
            debug!(
                ?sleep_time,
                ms_into_slot,
                slot = params.slot,
                pubkey = ?params.pubkey,
                "timing game sleep");

            tokio::time::sleep(sleep_time).await;
            timing_guard.done_sleep = true;
        } else {
            timing_guard.done_sleep = true;
        };

        trace!("done sleep");

        let Ok(rx) = proposer_api.auctioneer_handle.get_header(params, is_mev_boost) else {
            error!("failed to send get_header to auctioneer");
            timing_guard.timed_out = None;
            return Err(ProposerApiError::InternalServerError);
        };

        let bid = match rx.await {
            Ok(res) => res.inspect_err(|_| timing_guard.done_fetch = true)?,
            Err(err) => {
                warn!(%err, "failed to get header from auctioneer");
                timing_guard.timed_out = None;
                return Err(ProposerApiError::InternalServerError);
            }
        };

        // Signed per request here: requests run in parallel and share no state.
        let (signed_bid, fork) = proposer_api.serve_bid(
            bid,
            params,
            trace,
            is_mev_boost,
            user_agent,
            ip_addr,
            peer,
            None,
            None,
        );

        timing_guard.done_fetch = true;

        let response_encoding = Encoding::from_accept(&headers);

        match response_encoding {
            Encoding::Json => Ok(axum::Json(serde_json::to_value(signed_bid)?).into_response()),
            Encoding::Ssz => {
                let mut response = signed_bid.data.as_ssz_bytes().into_response();

                let headers = response.headers_mut();
                headers.insert(CONTENT_TYPE, HeaderValue::from_str(HEADER_SSZ).unwrap());
                headers.insert(
                    CONSENSUS_VERSION_HEADER,
                    HeaderValue::from_str(&fork.to_string()).unwrap(),
                );

                Ok(response)
            }
        }
    }
}

/// What tells one stored bid from another: its block hash, its value and when its
/// submission arrived. A builder can send a block hash again with a different body, which
/// replaces the stored bid; the arrival time tells the two apart.
type SignedBidKey = (B256, U256, u64);

/// The bid signed last. Callers released together are mostly served the same bid, and
/// building its header and signing it is most of what an answer costs.
#[derive(Default)]
pub(super) struct SignedBidCache(Option<(SignedBidKey, GetHeaderResponse)>);

impl SignedBidCache {
    /// `key` is `None` for a gossiped or merged bid: a merge can be replaced under its
    /// block hash and nothing tells the two apart, so those are signed every time.
    fn get_or_sign(
        &mut self,
        key: Option<SignedBidKey>,
        sign: impl FnOnce() -> GetHeaderResponse,
    ) -> GetHeaderResponse {
        let Some(key) = key else { return sign() };
        match &self.0 {
            Some((of, signed)) if *of == key => signed.clone(),
            _ => {
                let signed = sign();
                self.0 = Some((key, signed.clone()));
                signed
            }
        }
    }
}

#[derive(Default)]
pub(super) struct LastGossipedPayload {
    block_hash: Option<B256>,
    shared_with_operators: bool,
}

impl LastGossipedPayload {
    fn record_unless_sent(&mut self, block_hash: B256, share_with_operators: bool) -> bool {
        let sent = self.block_hash == Some(block_hash) &&
            (self.shared_with_operators || !share_with_operators);
        if !sent {
            self.block_hash = Some(block_hash);
            self.shared_with_operators = share_with_operators;
        }
        !sent
    }
}

pub(super) struct TimeoutGuard<A: Api> {
    pub(super) done_sleep: bool,
    pub(super) done_fetch: bool,
    started: Instant,
    reporter: Option<(IpAddr, Arc<A::ApiProvider>)>,
    pub(super) timed_out:
        Option<(GetHeaderTimedOut, Nanos, Arc<StandaloneProducer<GetHeaderTimedOut>>)>,
}

impl<A: Api> TimeoutGuard<A> {
    /// Never derive or use `Default` here: a `..Default::default()` base outlives the update
    /// expression and fires `Drop`, reporting a bogus abandon for every request.
    fn new(reporter: Option<(IpAddr, Arc<A::ApiProvider>)>) -> Self {
        Self {
            done_sleep: false,
            done_fetch: false,
            started: Instant::now(),
            reporter,
            timed_out: None,
        }
    }
}

impl<A: Api> Drop for TimeoutGuard<A> {
    fn drop(&mut self) {
        let elapsed_ms = self.started.elapsed().as_millis() as u64;
        if !self.done_sleep {
            HEADER_TIMEOUT_SLEEP.inc();
            warn!("didn't complete sleep");
            if let Some((ip, provider)) = &self.reporter {
                provider.on_request_abandoned(*ip, elapsed_ms);
            }
        } else if !self.done_fetch {
            HEADER_TIMEOUT_FETCH.inc();
            warn!("didn't complete fetch")
        } else {
            if let Some((ip, provider)) = &self.reporter {
                provider.on_request_completed(*ip, elapsed_ms);
            }
            return;
        }
        if let Some((mut timed_out, received, producer)) = self.timed_out.take() {
            timed_out.hold_completed = self.done_sleep;
            let received = IngestionTime::from_real_at(received, IngestionTime::now());
            producer.produce_with_ingestion(timed_out, received);
        }
    }
}

/// Validates that the bid request is not sent too late within the current slot.
///
/// - Only allows requests for the current slot until a certain cutoff time.
///
/// Returns how many ms we are into the slot if ok.
fn validate_bid_request_time(
    chain_info: &ChainInfo,
    bid_request: &GetHeaderParams,
) -> Result<u64, ProposerApiError> {
    let curr_timestamp_ms = utcnow_ms() as i64;
    let slot_start_timestamp =
        chain_info.genesis_time_in_secs + (bid_request.slot * chain_info.seconds_per_slot());
    let ms_into_slot = curr_timestamp_ms.saturating_sub((slot_start_timestamp * 1000) as i64);

    if ms_into_slot > GET_HEADER_REQUEST_CUTOFF_MS {
        return Err(ProposerApiError::GetHeaderRequestTooLate {
            ms_into_slot: ms_into_slot as u64,
            cutoff: GET_HEADER_REQUEST_CUTOFF_MS as u64,
        });
    }

    Ok(ms_into_slot.max(0) as u64)
}

/// Signs the builder bid with the relay key. This is necessary because the relay is the "builder"
/// from the proposer point of view
pub fn resign_builder_bid(
    mut message: BuilderBid,
    signing_ctx: &RelaySigningContext,
    fork: ForkName,
) -> GetHeaderResponse {
    let start = Instant::now();

    message.pubkey = *signing_ctx.pubkey();
    let sig = signing_ctx
        .sign(message.signing_root(signing_ctx.chain_info.builder_domain))
        .serialize()
        .into();

    let bid = GetHeaderResponse {
        version: fork,
        metadata: Default::default(),
        data: SignedBuilderBid { message, signature: sig },
    };

    BID_SIGNING_LATENCY.observe(start.elapsed().as_micros() as f64);
    debug!("signing builder bid took {:?}", start.elapsed());

    bid
}

#[cfg(test)]
mod tests {
    use helix_common::api_provider::DefaultApiProvider;
    use helix_types::{BlsKeypair, BlsSignature, SigningData, TestRandomSeed};
    use tree_hash::TreeHash;

    use super::*;
    use crate::api::Api;

    #[derive(Clone)]
    struct TestApi;

    impl Api for TestApi {
        type ApiProvider = DefaultApiProvider;
    }

    #[test]
    fn relay_signs_the_served_bid_under_the_builder_domain() {
        let signing = RelaySigningContext::new(BlsKeypair::random(), Default::default());
        let signed = resign_builder_bid(BuilderBid::test_random(), &signing, ForkName::Fulu).data;

        assert_eq!(signed.message.pubkey, *signing.pubkey());
        let domain = signing.chain_info.builder_domain;
        let object_root = signed.message.tree_hash_root();
        let root = SigningData { object_root, domain }.tree_hash_root();
        let signature = BlsSignature::deserialize(signed.signature.as_slice()).unwrap();
        assert!(signature.verify(&signing.keypair.pk, root));
    }

    #[test]
    fn a_bid_is_signed_again_when_its_hash_value_or_submission_changes() {
        let mut cache = SignedBidCache::default();
        let mut signings = 0;
        let mut serve = |hash: B256, value: u64, received: Option<u64>| {
            cache.get_or_sign(received.map(|at| (hash, U256::from(value), at)), || {
                signings += 1;
                let mut bid = BuilderBid::test_random();
                bid.value = U256::from(value);
                GetHeaderResponse {
                    version: ForkName::Fulu,
                    metadata: Default::default(),
                    data: SignedBuilderBid { message: bid, signature: Default::default() },
                }
            })
        };
        let (a, b) = (B256::repeat_byte(1), B256::repeat_byte(2));

        let first = serve(a, 7, Some(1));
        assert_eq!(serve(a, 7, Some(1)).data, first.data, "the same bid is served as signed");
        // The same block hash and value sent again: a body that may differ.
        assert_ne!(serve(a, 7, Some(2)).data, first.data);
        assert_eq!(serve(a, 8, Some(2)).data.message.value, U256::from(8));
        assert_eq!(serve(b, 8, Some(2)).data.message.value, U256::from(8));
        // No arrival time, nothing to tell a replacement by: signed every time.
        serve(b, 8, None);
        serve(b, 8, None);
        assert_eq!(serve(b, 8, Some(2)).data.message.value, U256::from(8), "and still cached");
        assert_eq!(signings, 6);
    }

    #[test]
    fn the_guard_only_reports_an_abandon_when_the_sleep_was_cut_short() {
        let before = HEADER_TIMEOUT_SLEEP.get();

        let mut completed = TimeoutGuard::<TestApi>::new(None);
        completed.done_sleep = true;
        completed.done_fetch = true;
        drop(completed);
        assert_eq!(HEADER_TIMEOUT_SLEEP.get(), before, "a completed request reported an abandon");

        drop(TimeoutGuard::<TestApi>::new(None));
        assert_eq!(
            HEADER_TIMEOUT_SLEEP.get(),
            before + 1,
            "a request dropped mid-sleep did not report an abandon"
        );
    }
}
