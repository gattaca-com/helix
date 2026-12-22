use std::{str::FromStr, sync::Arc, time::Duration};

use alloy_primitives::{Address, B256};
use axum::{Extension, http::HeaderMap, response::IntoResponse};
use flux::timing::IngestionTime;
use helix_common::{
    Filtering, GetPayloadTrace, RequestTimings,
    api::HEADER_API_KEY,
    api_provider::{ApiProvider, header_ip_addr, header_uuid},
    beacon::{error::BeaconClientError, types::BroadcastValidation},
    chain_info::ChainInfo,
    decoder::{Encoding, HEADER_SSZ},
    metrics::{BEACON_BLOCK_PUBLISH_FAILURES, GET_PAYLOAD_V1_RESPONSE_WITHHELD},
    spawn_tracked,
    utils::{extract_request_id, utcnow_ms, utcnow_ns},
};
use helix_database::types::SavePayloadParams;
use helix_types::{
    BlsPublicKeyBytes, ExecPayload, ForkName, G1Point, GetPayloadResponse, OperatorMessage,
    Payload, PayloadAndBlobs, PayloadBidData, SignedBlindedBeaconBlock,
    SignedBlindedBeaconBlockFulu, Slot, SlotClockTrait,
};
use http::{HeaderValue, StatusCode, header::CONTENT_TYPE};
use ssz::{Decode, Encode};
use tokio::time::{sleep, timeout};
use tracing::{Instrument, error, info, warn};
use uuid::Uuid;

use super::ProposerApi;
use crate::{
    Event,
    api::{
        Api,
        proposer::{CONSENSUS_VERSION_HEADER, error::ProposerApiError},
    },
    auctioneer::{GetPayloadKind, GetPayloadResultData},
    gossip::{BroadcastGetPayloadParams, BroadcastPayloadParams},
    spine::messages::{
        GetHeaderServed, GetPayloadAnswered, PayloadFetched, PayloadGossipCause,
        PayloadGossipQueued, PayloadGossipStarted, PayloadPublishFinished, PayloadPublishOutcome,
        PayloadPublishStarted, PayloadUpdate, ProposerRequestKind,
    },
};

const GET_PAYLOAD_REQUEST_CUTOFF_MS: i64 = 4000;
pub(super) const AUCTIONEER_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Copy, Clone)]
pub(super) enum PublishOutcome {
    Success,
    /// Network/timeout failure — block is valid, proposer can still broadcast.
    Transient,
    /// Beacon explicitly rejected the block (equivocation, invalid state transition).
    BlockInvalid,
}

#[derive(Copy, Clone, Eq, PartialEq, Hash)]
pub enum ProposerApiVersion {
    V1,
    V2,
}

pub(super) struct ParsedGetPayload {
    pub signed_blinded_block: SignedBlindedBeaconBlock,
    pub fork: ForkName,
    pub block_hash: B256,
    pub slot: Slot,
    pub trace: GetPayloadTrace,
    pub user_agent: Option<String>,
    pub request_id: Uuid,
    /// The telemetry record of the answer, less the answer itself.
    pub answered: GetPayloadAnswered,
}

impl<A: Api> ProposerApi<A> {
    pub(super) fn parse_get_payload_request(
        &self,
        kind: ProposerRequestKind,
        mut trace: GetPayloadTrace,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<ParsedGetPayload, ProposerApiError> {
        let request_id = extract_request_id(headers);
        tracing::Span::current().record("id", request_id.to_string());

        let user_agent = self.api_provider.get_metadata(headers);

        let fork: ForkName = match fork_name_from_header(headers) {
            Ok(Some(fork)) => fork,
            err => {
                let curr = self.chain_info.current_fork_name();
                warn!(?err, "missing {CONSENSUS_VERSION_HEADER} header! using {curr:?}");
                curr
            }
        };

        let encoding = Encoding::from_content_type(headers);

        // TODO: move decoding to worker
        let decoded: Result<SignedBlindedBeaconBlock, ProposerApiError> = match (fork, encoding) {
            (ForkName::Fulu, Encoding::Json) => {
                serde_json::from_slice::<SignedBlindedBeaconBlockFulu>(body)
                    .inspect_err(|err| warn!(%err, "failed to deserialize signed block"))
                    .map(Into::into)
                    .map_err(Into::into)
            }
            (ForkName::Fulu, Encoding::Ssz) => SignedBlindedBeaconBlockFulu::from_ssz_bytes(body)
                .inspect_err(|err| warn!(?err, "failed to deserialize signed block"))
                .map(Into::into)
                .map_err(Into::into),
            (_, _) => Err(ProposerApiError::InvalidFork),
        };
        trace.decode = utcnow_ns();

        // A request that does not decode is still reported, with slot 0.
        let slot = decoded.as_ref().map_or(0, |block| block.slot().as_u64());
        let proposer_pubkey = self.local_cache.proposer_pubkey(slot.into()).unwrap_or_default();
        self.report_request(kind, slot, proposer_pubkey, trace.receive, request_id, headers);
        let signed_blinded_block = decoded?;

        tracing::Span::current().record("slot", signed_blinded_block.slot().as_u64());

        let block_hash = signed_blinded_block
            .message()
            .body()
            .execution_payload()
            .map_err(|_| ProposerApiError::InvalidFork)?
            .block_hash()
            .0;

        let slot = signed_blinded_block.message().slot();

        let answered = GetPayloadAnswered {
            slot: slot.as_u64(),
            receive_ns: trace.receive,
            proposer_index: signed_blinded_block.message().proposer_index(),
            block_hash,
            proposer_pubkey,
            proposer_ip: GetHeaderServed::ip_octets(header_ip_addr(headers)),
            request_id,
            kind,
            ..Default::default()
        };

        Ok(ParsedGetPayload {
            signed_blinded_block,
            fork,
            block_hash,
            slot,
            trace,
            user_agent,
            request_id,
            answered,
        })
    }

    /// Retrieves the execution payload for a given blinded beacon block.
    ///
    /// This function accepts a `SignedBlindedBeaconBlock` as input and performs several steps:
    /// 1. Validates the proposer index and verifies the block's signature.
    /// 2. Retrieves the corresponding execution payload from the auctioneer.
    /// 3. Validates the payload and publishes it to the multi-beacon client.
    /// 4. Optionally broadcasts the payload to `broadcasters`
    /// 5. Stores the delivered payload information to database.
    /// 6. Returns the unblinded payload to proposer.
    ///
    /// Implements this API: <https://ethereum.github.io/builder-specs/#/Builder/submitBlindedBlock>
    #[tracing::instrument(skip_all, fields(id, slot), err)]
    pub async fn get_payload(
        Extension(proposer_api): Extension<Arc<ProposerApi<A>>>,
        Extension(timings): Extension<RequestTimings>,
        headers: HeaderMap,
        body: bytes::Bytes,
    ) -> Result<impl IntoResponse, ProposerApiError> {
        let ParsedGetPayload {
            signed_blinded_block,
            block_hash,
            fork,
            slot,
            mut trace,
            user_agent,
            request_id,
            answered,
        } = proposer_api.parse_get_payload_request(
            ProposerRequestKind::GetPayload,
            GetPayloadTrace::init_from_timings(timings),
            &headers,
            &body,
        )?;

        let gossiper = proposer_api.gossiper.clone();
        let params = BroadcastGetPayloadParams {
            signed_blinded_beacon_block: signed_blinded_block.clone(),
            request_id,
        };

        spawn_tracked!(
            async move {
                info!("gossiping get payload");
                gossiper.broadcast_get_payload(params).await;
            }
            .in_current_span()
        );

        let response_encoding = Encoding::from_accept(&headers);
        let result = proposer_api
            ._get_payload(
                signed_blinded_block,
                &mut trace,
                user_agent,
                ProposerApiVersion::V1,
                request_id,
            )
            .await;
        proposer_api.report_payload_answered(
            answered,
            result.as_ref().map_or_else(ProposerApiError::status_code, |_| StatusCode::OK),
        );
        match result {
            Ok(get_payload_response) => {
                confirm_proposer_ip(&proposer_api, &headers);
                match response_encoding {
                    Encoding::Json => Ok(axum::Json(get_payload_response).into_response()),
                    Encoding::Ssz => {
                        let mut response = get_payload_response.data.as_ssz_bytes().into_response();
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
            Err(err) => {
                proposer_api.db.save_failed_get_payload(
                    slot.into(),
                    block_hash,
                    err.to_string(),
                    trace,
                );
                Err(err)
            }
        }
    }

    /// Retrieves the execution payload for a given blinded beacon block.
    ///
    /// This function accepts a `SignedBlindedBeaconBlock` as input and performs several steps:
    /// 1. Validates the proposer index and verifies the block's signature.
    /// 2. Retrieves the corresponding execution payload from the auctioneer.
    /// 3. Validates the payload and publishes it to the multi-beacon client.
    /// 4. Optionally broadcasts the payload to `broadcasters`
    /// 5. Stores the delivered payload information to database.
    /// 6. Returns the unblinded payload to proposer.
    ///
    /// Implements this API: <https://ethereum.github.io/builder-specs/#/Builder/submitBlindedBlockV2>
    #[tracing::instrument(skip_all, fields(id, slot), err)]
    pub async fn get_payload_v2(
        Extension(proposer_api): Extension<Arc<ProposerApi<A>>>,
        Extension(timings): Extension<RequestTimings>,
        headers: HeaderMap,
        body: bytes::Bytes,
    ) -> Result<StatusCode, ProposerApiError> {
        let ParsedGetPayload {
            signed_blinded_block,
            block_hash,
            slot,
            mut trace,
            user_agent,
            request_id,
            answered,
            ..
        } = proposer_api.parse_get_payload_request(
            ProposerRequestKind::GetPayloadV2,
            GetPayloadTrace::init_from_timings(timings),
            &headers,
            &body,
        )?;

        proposer_api
            .gossiper
            .broadcast_get_payload(BroadcastGetPayloadParams {
                signed_blinded_beacon_block: signed_blinded_block.clone(),
                request_id,
            })
            .await;

        let result = proposer_api
            ._get_payload(
                signed_blinded_block,
                &mut trace,
                user_agent,
                ProposerApiVersion::V2,
                request_id,
            )
            .await;
        proposer_api.report_payload_answered(
            answered,
            result.as_ref().map_or_else(ProposerApiError::status_code, |_| StatusCode::ACCEPTED),
        );
        match result {
            Ok(_) => {
                confirm_proposer_ip(&proposer_api, &headers);
                Ok(StatusCode::ACCEPTED)
            }
            Err(err) => {
                proposer_api.db.save_failed_get_payload(
                    slot.into(),
                    block_hash,
                    err.to_string(),
                    trace,
                );
                Err(err)
            }
        }
    }

    pub(super) fn report_payload_answered(
        &self,
        mut answered: GetPayloadAnswered,
        status: StatusCode,
    ) {
        answered.answered_ns = utcnow_ns();
        answered.status = status.as_u16();
        self.payload_answered.produce_with_ingestion(answered, IngestionTime::now());
    }

    pub(super) fn slot_proposer(
        &self,
        slot: Slot,
        block_hash: B256,
        request_ns: u64,
    ) -> Result<SlotProposer, ProposerApiError> {
        let (head_slot, slot_duty) = self.curr_slot_info.slot_info();
        let Some(slot_duty) = slot_duty else {
            warn!("no slot proposer duty");
            return Err(ProposerApiError::ProposerNotRegistered);
        };

        let public_key = slot_duty.entry.registration.message.pubkey;
        let fee_recipient = slot_duty.entry.registration.message.fee_recipient;
        let filtering = slot_duty.entry.preferences.filtering;

        info!(%head_slot, request_ts = request_ns, %block_hash);

        if slot <= head_slot {
            warn!("request for past slot");
            return Err(ProposerApiError::RequestForPastSlot { request_slot: slot, head_slot });
        }

        let key = self.local_cache.proposer_key(slot, &public_key)?;
        Ok(SlotProposer { head_slot, public_key, fee_recipient, filtering, key })
    }

    pub(super) fn on_block_published(
        &self,
        published: Result<(), BeaconClientError>,
        slot: Slot,
        block_hash: B256,
        bid: &PayloadBidData,
        request_id: Uuid,
    ) -> PublishOutcome {
        let outcome = match &published {
            Ok(()) => PayloadPublishOutcome::Published,
            Err(err) if err.is_block_content_error() => PayloadPublishOutcome::Rejected,
            Err(_) => PayloadPublishOutcome::Unconfirmed,
        };
        self.report_payload_update(PayloadUpdate::PublishFinished(PayloadPublishFinished {
            request_id,
            outcome,
            ..Default::default()
        }));
        let Err(err) = published else { return PublishOutcome::Success };
        error!(%err, "error publishing block");
        BEACON_BLOCK_PUBLISH_FAILURES.inc();
        if !err.is_block_content_error() {
            return PublishOutcome::Transient;
        }
        let builder_pubkey = bid.builder_pubkey;
        let reason = format!("block validation failed: {err}");
        let _ = self.auctioneer_handle.send_event(Event::BuilderDemotion {
            slot,
            builder_pubkey,
            block_hash,
            bid_value_wei: bid.value,
            reason,
        });
        warn!(%builder_pubkey, %block_hash, slot = %slot, "builder demoted due to block validation failure");
        PublishOutcome::BlockInvalid
    }

    pub async fn _get_payload(
        self: &Arc<Self>,
        signed_blinded_block: SignedBlindedBeaconBlock,
        trace: &mut GetPayloadTrace,
        user_agent: Option<String>,
        api_version: ProposerApiVersion,
        request_id: Uuid,
    ) -> Result<GetPayloadResponse, ProposerApiError> {
        let block_hash = signed_blinded_block
            .message()
            .body()
            .execution_payload()
            .map_err(|_| ProposerApiError::InvalidFork)?
            .block_hash()
            .0;

        let slot = signed_blinded_block.message().slot();
        let proposer = self.slot_proposer(slot, block_hash, trace.receive)?;
        let head_slot = proposer.head_slot;
        let proposer_public_key = proposer.public_key;
        let proposer_fee_recipient = proposer.fee_recipient;
        let filtering = proposer.filtering;
        let proposer_key = proposer.key;
        let payload_kind = self
            .auctioneer_handle
            .get_payload(&self.chain_info, api_version, &proposer_key, signed_blinded_block, *trace)
            .map_err(|_| {
                error!("failed sending request to worker");
                ProposerApiError::InternalServerError
            })?;

        // Dedup path: another caller is already processing this signature.
        let (rx, dedup_tx) = match payload_kind {
            GetPayloadKind::Dedup(fut) => {
                info!("dedup get_payload, waiting for primary");
                let result = fut.await.unwrap_or_else(|_| {
                    let message = "primary get_payload ended without a result".to_string();
                    Arc::new(Err((StatusCode::INTERNAL_SERVER_ERROR, message)))
                });
                return Arc::try_unwrap(result).unwrap_or_else(|arc| (*arc).clone()).map_err(
                    |(status, message)| ProposerApiError::PrimaryRequestFailed { status, message },
                );
            }
            GetPayloadKind::Primary { rx, dedup_tx } => (rx, dedup_tx),
        };

        // Primary path: process the payload and notify dedup waiters.
        let result = match timeout(AUCTIONEER_RESPONSE_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(err)) => {
                error!(%err, "failed to receive payload response from auctioneer");
                let err = ProposerApiError::InternalServerError;
                let _ = dedup_tx.send(Arc::new(Err((err.status_code(), err.to_string()))));
                return Err(err);
            }
            Err(_elapsed) => {
                error!("timed out waiting for payload response from auctioneer");
                let err = ProposerApiError::InternalServerError;
                let _ = dedup_tx.send(Arc::new(Err((err.status_code(), err.to_string()))));
                return Err(err);
            }
        };

        let GetPayloadResultData { to_proposer, to_publish, trace: new_trace, fork, bid } =
            match result {
                Ok(data) => data,
                Err(err) => {
                    let _ = dedup_tx.send(Arc::new(Err((err.status_code(), err.to_string()))));
                    return Err(err);
                }
            };

        *trace = new_trace;
        info!("found payload for blinded signed block");
        trace.payload_fetched = utcnow_ns();
        self.report_payload_update(PayloadUpdate::Fetched(PayloadFetched {
            request_id,
            slot: slot.as_u64(),
            block_hash,
        }));

        // Handle early/late requests
        let slot_timing =
            match self.await_and_validate_slot_start_time(head_slot + 1, trace.receive).await {
                Ok(slot_timing) => slot_timing,
                Err(err) => {
                    warn!(error = %err, "get_payload was sent too late");

                    self.db.save_too_late_get_payload(
                        (head_slot + 1).into(),
                        proposer_public_key,
                        block_hash,
                        trace.receive,
                        trace.payload_fetched,
                    );

                    let _ = dedup_tx.send(Arc::new(Err((err.status_code(), err.to_string()))));
                    return Err(err);
                }
            };

        trace.slot_start_awaited = utcnow_ns();

        // Spawned before the publish task: tokio runs a worker's most recently spawned task
        // next, so the publish starts on this worker as soon as this task yields, and the gossip
        // goes to the run queue where an idle worker can take it.
        self.spawn_payload_gossip(
            PayloadGossipCause::GetPayload,
            to_publish.signed_block.slot(),
            proposer_public_key,
            to_proposer.data.clone(),
            fork,
            bid.clone(),
            true,
        );

        trace.gossiped = utcnow_ns();

        let self_clone = self.clone();
        let mut trace_clone = *trace;
        let payload_clone = to_proposer.data.clone();

        let handle = spawn_tracked!(async move {
            self_clone.report_payload_update(PayloadUpdate::PublishStarted(
                PayloadPublishStarted { request_id },
            ));
            let published = self_clone
                .multi_beacon_client
                .publish_block(
                    Arc::new(to_publish),
                    Some(BroadcastValidation::ConsensusAndEquivocation),
                    fork,
                )
                .await;
            let publish_outcome =
                self_clone.on_block_published(published, slot, block_hash, &bid, request_id);

            trace_clone.beacon_client_broadcast = utcnow_ns();

            trace_clone.broadcaster_block_broadcast = utcnow_ns();

            // While we wait for the block to propagate, we also store the payload information
            trace_clone.on_deliver_payload = utcnow_ns();
            self_clone.save_delivered_payload_info(
                slot.as_u64(),
                payload_clone,
                &bid,
                proposer_public_key,
                proposer_fee_recipient,
                &trace_clone,
                user_agent,
                filtering,
            );

            (trace_clone, publish_outcome)
        });

        if let Some(merged_block) = self.local_cache.get_merged_block(&block_hash) {
            self.alert_manager.send_merged_block(&merged_block.to_alert_message());
            self.db.save_merged_txs(merged_block);
        }

        if matches!(api_version, ProposerApiVersion::V1) {
            let Ok((new_trace, publish_outcome)) = handle.await else {
                let err = ProposerApiError::InternalServerError;
                let _ = dedup_tx.send(Arc::new(Err((err.status_code(), err.to_string()))));
                return Err(err);
            };
            *trace = new_trace;

            match publish_outcome {
                PublishOutcome::Success => info!(?trace, "payload published and saved!"),
                PublishOutcome::Transient => {
                    warn!("beacon publish failed (transient), returning payload to proposer");
                }
                PublishOutcome::BlockInvalid => {
                    error!("beacon rejected block as invalid, caching failure");
                    let err = ProposerApiError::InternalServerError;
                    let _ = dedup_tx.send(Arc::new(Err((err.status_code(), err.to_string()))));
                    return Err(err);
                }
            }

            // Calculate the remaining time needed to reach the target propagation duration.
            // Conditionally pause the execution until we hit
            // `TARGET_GET_PAYLOAD_PROPAGATION_DURATION_MS` to allow the block to
            // propagate through the network.
            let elapsed_since_propagate_start_ms =
                (utcnow_ns().saturating_sub(trace.beacon_client_broadcast)) / 1_000_000;
            let remaining_sleep_ms = self
                .relay_config
                .target_get_payload_propagation_duration_ms
                .saturating_sub(elapsed_since_propagate_start_ms);
            if remaining_sleep_ms > 0 {
                sleep(Duration::from_millis(remaining_sleep_ms)).await;
            }

            if let SlotTiming::WithinResponseBuffer(err) = slot_timing {
                warn!(error = %err, "get_payload landed in the V1 response-safety buffer, withholding payload");
                GET_PAYLOAD_V1_RESPONSE_WITHHELD.inc();
                let _ = dedup_tx.send(Arc::new(Err((err.status_code(), err.to_string()))));
                return Err(err);
            }
        }

        // Notify dedup waiters with the successful response.
        let _ = dedup_tx.send(Arc::new(Ok(to_proposer.clone())));

        // Return response
        info!(?trace, timestamp = utcnow_ns(), "delivering payload");
        Ok(to_proposer)
    }

    async fn await_and_validate_slot_start_time(
        &self,
        slot: Slot,
        request_time_ns: u64,
    ) -> Result<SlotTiming, ProposerApiError> {
        match self.slot_start(slot, request_time_ns)? {
            SlotStart::Ahead(until_slot_start) => {
                sleep(until_slot_start).await;
                Ok(SlotTiming::OnTime)
            }
            SlotStart::Reached(slot_timing) => Ok(slot_timing),
        }
    }

    pub(super) fn slot_start(
        &self,
        slot: Slot,
        request_time_ns: u64,
    ) -> Result<SlotStart, ProposerApiError> {
        let Some((since_slot_start, until_slot_start)) =
            calculate_slot_time_info(&self.chain_info, slot, request_time_ns)
        else {
            error!(
                request_time_ns,
                %slot,
                "slot time info not found"
            );
            return Err(ProposerApiError::SlotTooNew);
        };

        if let Some(until_slot_start) = until_slot_start {
            info!("waiting until slot start t=0: {} ms", until_slot_start.as_millis());
            return Ok(SlotStart::Ahead(until_slot_start));
        }

        let Some(since_slot_start) = since_slot_start else {
            return Ok(SlotStart::Reached(SlotTiming::OnTime));
        };

        evaluate_response_buffer(
            since_slot_start.as_millis() as u64,
            GET_PAYLOAD_REQUEST_CUTOFF_MS as u64,
            self.relay_config.get_payload_v1_response_buffer_ms,
        )
        .map(SlotStart::Reached)
    }

    pub(super) fn save_delivered_payload_info(
        &self,
        slot: u64,
        payload: PayloadAndBlobs,
        bid: &PayloadBidData,
        proposer_public_key: BlsPublicKeyBytes,
        proposer_fee_recipient: Address,
        trace: &GetPayloadTrace,
        user_agent: Option<String>,
        filtering: Filtering,
    ) {
        let trace = *trace;
        let params = SavePayloadParams {
            slot,
            builder_pub_key: bid.builder_pubkey,
            proposer_pub_key: proposer_public_key,
            value: bid.value,
            proposer_fee_recipient,
            payload,
            latency_trace: trace,
            user_agent,
            filtering,
        };

        self.db.save_delivered_payload(params);
    }

    pub(super) fn report_payload_update(&self, update: PayloadUpdate) {
        self.payload_updates.produce_with_ingestion(update, IngestionTime::now());
    }

    pub(super) fn spawn_payload_gossip(
        self: &Arc<Self>,
        cause: PayloadGossipCause,
        bid_slot: Slot,
        proposer_public_key: BlsPublicKeyBytes,
        execution_payload: PayloadAndBlobs,
        fork_name: ForkName,
        bid: PayloadBidData,
        operator_share: bool,
    ) {
        let gossip_id = Uuid::new_v4();
        self.report_payload_update(PayloadUpdate::GossipQueued(PayloadGossipQueued {
            gossip_id,
            slot: bid_slot.as_u64(),
            block_hash: execution_payload.execution_payload.block_hash,
            cause,
            ..Default::default()
        }));

        let api = self.clone();
        spawn_tracked!(async move {
            info!("gossiping payload");
            api.report_payload_update(PayloadUpdate::GossipStarted(PayloadGossipStarted {
                gossip_id,
            }));
            let params = BroadcastPayloadParams::to_proto(
                &execution_payload,
                bid_slot.as_u64(),
                &proposer_public_key,
                fork_name,
                &bid,
            );
            api.gossiper.broadcast_payload(params, gossip_id, &api.payload_updates).await;

            if let Some(operator_pubsub) = api.operator_api.as_ref() &&
                operator_share &&
                let Err(e) = operator_pubsub
                    .send(OperatorMessage::Payload(Payload {
                        ts_ms: utcnow_ms(),
                        slot: bid_slot.as_u64(),
                        execution_payload,
                        proposer_pub_key: proposer_public_key,
                        bid_data: bid,
                    }))
                    .await
            {
                warn!(?e, "failed to send payload on operator api");
            };
        });
    }
}

pub(super) enum SlotTiming {
    OnTime,
    WithinResponseBuffer(ProposerApiError),
}

pub(super) enum SlotStart {
    Ahead(Duration),
    Reached(SlotTiming),
}

pub(super) struct SlotProposer {
    pub head_slot: Slot,
    pub public_key: BlsPublicKeyBytes,
    pub fee_recipient: Address,
    pub filtering: Filtering,
    pub key: G1Point,
}

fn evaluate_response_buffer(
    since_slot_start_ms: u64,
    cutoff_ms: u64,
    buffer_ms: u64,
) -> Result<SlotTiming, ProposerApiError> {
    let too_late = || ProposerApiError::GetPayloadRequestTooLate {
        cutoff: cutoff_ms,
        request_time: since_slot_start_ms,
    };

    if since_slot_start_ms > cutoff_ms {
        return Err(too_late());
    }
    if since_slot_start_ms > cutoff_ms.saturating_sub(buffer_ms) {
        return Ok(SlotTiming::WithinResponseBuffer(too_late()));
    }
    Ok(SlotTiming::OnTime)
}

/// Calculates the time information for a given slot.
fn calculate_slot_time_info(
    chain_info: &ChainInfo,
    slot: Slot,
    request_time_ns: u64,
) -> Option<(Option<Duration>, Option<Duration>)> {
    let until_slot_start = chain_info.clock.duration_to_slot(slot); // None if we're past slot time

    let slot_start = chain_info.clock.start_of(slot)?;
    let since_slot_start = Duration::from_nanos(request_time_ns).checked_sub(slot_start); // None if we're before slot time

    Some((since_slot_start, until_slot_start))
}

pub(super) fn fork_name_from_header(headers: &HeaderMap) -> Result<Option<ForkName>, String> {
    headers
        .get(CONSENSUS_VERSION_HEADER)
        .map(|fork_name| fork_name.to_str().map_err(|e| e.to_string()).and_then(ForkName::from_str))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CUTOFF: u64 = GET_PAYLOAD_REQUEST_CUTOFF_MS as u64;
    const BUFFER: u64 = 800;

    #[test]
    fn safely_inside_window_returns_payload() {
        assert!(matches!(evaluate_response_buffer(0, CUTOFF, BUFFER), Ok(SlotTiming::OnTime)));
        assert!(matches!(
            evaluate_response_buffer(CUTOFF - BUFFER - 1, CUTOFF, BUFFER),
            Ok(SlotTiming::OnTime)
        ));
    }

    #[test]
    fn buffer_boundary_withholds_payload() {
        // just inside the buffer
        assert!(matches!(
            evaluate_response_buffer(CUTOFF - BUFFER + 1, CUTOFF, BUFFER),
            Ok(SlotTiming::WithinResponseBuffer(ProposerApiError::GetPayloadRequestTooLate { .. }))
        ));
        // exactly at the outer cutoff — still withheld, not outright rejected
        assert!(matches!(
            evaluate_response_buffer(CUTOFF, CUTOFF, BUFFER),
            Ok(SlotTiming::WithinResponseBuffer(ProposerApiError::GetPayloadRequestTooLate { .. }))
        ));
    }

    #[test]
    fn past_cutoff_is_rejected_outright() {
        assert!(matches!(
            evaluate_response_buffer(CUTOFF + 1, CUTOFF, BUFFER),
            Err(ProposerApiError::GetPayloadRequestTooLate { .. })
        ));
    }

    #[test]
    fn zero_buffer_is_a_no_op() {
        assert!(matches!(evaluate_response_buffer(CUTOFF, CUTOFF, 0), Ok(SlotTiming::OnTime)));
        assert!(matches!(
            evaluate_response_buffer(CUTOFF + 1, CUTOFF, 0),
            Err(ProposerApiError::GetPayloadRequestTooLate { .. })
        ));
    }
}

/// A delivered payload proves the caller signed the blinded block, so its ip is the proposer's.
pub(super) fn confirm_proposer_ip<A: Api>(proposer_api: &ProposerApi<A>, headers: &HeaderMap) {
    if let Some(ip) = header_ip_addr(headers) {
        proposer_api.api_provider.on_proposer_confirmed(ip, header_uuid(headers, HEADER_API_KEY));
    }
}
