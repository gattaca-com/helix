use std::{sync::Arc, time::Duration};

use flux::{spine::StandaloneProducer, timing::IngestionTime, utils::ArrayStr};
use helix_common::{metrics::GossipMetrics, spawn_tracked};
use parking_lot::RwLock;
use prost::Message;
use tokio::{
    sync::mpsc::{self},
    time::sleep,
};
use tonic::{Request, Response, Status, codec::CompressionEncoding, transport::Channel};
use tracing::{error, warn};
use uuid::Uuid;

use crate::{
    gossip::{
        auth::{GOSSIP_TOKEN_ENV_VAR, GossipToken},
        error::GossipError,
        grpc::{
            self,
            gossip_service_client::GossipServiceClient,
            gossip_service_server::{GossipService, GossipServiceServer},
        },
        types::{BroadcastGetPayloadParams, BroadcastPayloadParams, GossipedMessage},
    },
    spine::messages::{PayloadGossipSent, PayloadUpdate},
};

const PAYLOAD_ID: &str = "payload";
const GET_PAYLOAD_ID: &str = "get_payload";

#[derive(Clone)]
pub struct GrpcGossiperClient {
    endpoint: String,
    token: GossipToken,
    client: Arc<RwLock<Option<GossipServiceClient<Channel>>>>,
}

impl GrpcGossiperClient {
    pub fn new(endpoint: String, token: GossipToken) -> Self {
        Self { endpoint, token, client: Arc::new(RwLock::new(None)) }
    }

    pub async fn connect(&self) {
        let endpoint = self.endpoint.clone();
        let client = self.client.clone();
        spawn_tracked!(async move {
            let mut attempt = 1;
            let base_delay = Duration::from_secs(1);
            let max_delay = Duration::from_secs(60);

            loop {
                match GossipServiceClient::connect(endpoint.clone()).await {
                    Ok(c) => {
                        let mut client_with_lock = client.write();
                        *client_with_lock = Some(
                            c.accept_compressed(CompressionEncoding::Gzip)
                                .send_compressed(CompressionEncoding::Gzip),
                        );
                        break;
                    }
                    Err(err) => {
                        error!(%err, "failed to connect to {}", endpoint);
                        let delay = std::cmp::min(base_delay * 2_u32.pow(attempt - 1), max_delay);
                        sleep(delay).await;

                        attempt += 1;
                    }
                }
            }
        });
    }

    fn client(&self) -> Option<GossipServiceClient<Channel>> {
        let client_guard = self.client.read();
        client_guard.clone()
    }

    pub async fn broadcast_payload(
        &self,
        request: grpc::BroadcastPayloadParams,
    ) -> Result<(), GossipError> {
        let _timer = GossipMetrics::out_timer(PAYLOAD_ID);
        let size = request.encoded_len();
        GossipMetrics::out_size(PAYLOAD_ID, size);

        let mut request = Request::new(request);
        self.token.attach(&mut request);

        if let Some(mut client) = self.client() {
            let result =
                tokio::time::timeout(Duration::from_secs(5), client.broadcast_payload(request))
                    .await;
            match result {
                Ok(Ok(_)) => {
                    GossipMetrics::out_count(PAYLOAD_ID, true);
                    Ok(())
                }
                Ok(Err(err)) => {
                    error!(%err, "Client call failed.");
                    GossipMetrics::out_count(PAYLOAD_ID, false);
                    Err(GossipError::BroadcastError(err.into()))
                }
                Err(_) => {
                    error!("Client call timed out.");
                    GossipMetrics::out_count(PAYLOAD_ID, false);
                    Err(GossipError::TimeoutError)
                }
            }
        } else {
            GossipMetrics::out_count(PAYLOAD_ID, false);
            Err(GossipError::ClientNotConnected)
        }
    }

    pub async fn broadcast_get_payload(
        &self,
        request: grpc::BroadcastGetPayloadParams,
    ) -> Result<(), GossipError> {
        let _timer = GossipMetrics::out_timer(GET_PAYLOAD_ID);
        let size = request.encoded_len();
        GossipMetrics::out_size(GET_PAYLOAD_ID, size);

        let mut request = Request::new(request);
        self.token.attach(&mut request);

        if let Some(mut client) = self.client() {
            let result =
                tokio::time::timeout(Duration::from_secs(5), client.broadcast_get_payload(request))
                    .await;
            match result {
                Ok(Ok(_)) => {
                    GossipMetrics::out_count(GET_PAYLOAD_ID, true);
                    Ok(())
                }
                Ok(Err(err)) => {
                    error!(%err, "Client call failed.");
                    GossipMetrics::out_count(GET_PAYLOAD_ID, false);
                    Err(GossipError::BroadcastError(err.into()))
                }
                Err(_) => {
                    error!("Client call timed out.");
                    GossipMetrics::out_count(GET_PAYLOAD_ID, false);
                    Err(GossipError::TimeoutError)
                }
            }
        } else {
            GossipMetrics::out_count(GET_PAYLOAD_ID, false);
            Err(GossipError::ClientNotConnected)
        }
    }
}

/// `GrpcGossiperClientManager` manages multiple gRPC connections used for gossiping new bids
/// across multiple geo-distributed relays.
#[derive(Clone)]
pub struct GrpcGossiperClientManager {
    clients: Vec<GrpcGossiperClient>,
    token: Option<GossipToken>,
}

impl GrpcGossiperClientManager {
    /// Panics if `endpoints` is non-empty and no token is given.
    pub async fn new(
        endpoints: Vec<String>,
        token: Option<GossipToken>,
    ) -> Result<Self, tonic::transport::Error> {
        let mut clients = Vec::with_capacity(endpoints.len());
        for endpoint in endpoints {
            let token = token.clone().unwrap_or_else(|| {
                panic!("{GOSSIP_TOKEN_ENV_VAR} should be set when gossip relays are configured")
            });
            let client = GrpcGossiperClient::new(endpoint, token);
            client.connect().await;
            clients.push(client);
        }
        Ok(Self { clients, token })
    }

    /// Starts the gRPC server to listen for gossip requests on the 50051 port. Without a
    /// token no peer can authenticate, so the server is not started.
    /// Will panic if the server can't be started.
    pub async fn start_server(&self, gossip_sender: mpsc::Sender<GossipedMessage>) {
        let Some(token) = self.token.clone() else {
            warn!("{GOSSIP_TOKEN_ENV_VAR} is not set, not starting gossip server");
            return;
        };
        let service = GrpcGossiperService { gossip_sender, token };

        let addr = "0.0.0.0:50051".parse().unwrap();
        spawn_tracked!(async move {
            let srv = GossipServiceServer::new(service)
                .accept_compressed(CompressionEncoding::Gzip)
                .send_compressed(CompressionEncoding::Gzip);
            tonic::transport::Server::builder()
                .add_service(srv)
                .serve(addr)
                .await
                .expect("failed to start gossiper service");
        });
    }
}

impl GrpcGossiperClientManager {
    /// Broadcast a payload. This payload will always be saved to the receiving relay's Autcioneer.
    /// This is because, the local relay has saved the payload's header and may have served it for
    /// get_header. Only validated Payloads are gossiped.
    pub async fn broadcast_payload(
        &self,
        request: grpc::BroadcastPayloadParams,
        gossip_id: Uuid,
        updates: &Arc<StandaloneProducer<PayloadUpdate>>,
    ) {
        for client in self.clients.iter() {
            let client = client.clone();
            let request = request.clone();
            let updates = updates.clone();
            spawn_tracked!(async move {
                let sent = client.broadcast_payload(request).await;
                updates.produce_with_ingestion(
                    PayloadUpdate::GossipSent(PayloadGossipSent {
                        gossip_id,
                        peer: ArrayStr::from_str_truncate(&client.endpoint),
                        is_success: sent.is_ok(),
                        ..Default::default()
                    }),
                    IngestionTime::now(),
                );
                if let Err(err) = sent {
                    error!(%err, "failed to broadcast payload");
                }
            });
        }
    }

    /// Broadcast a request for a payload. If the receiving relay has the payload, it will be able
    /// to broadcast the block to the network. This is fallback mechanism for when the relay that
    /// get_header was called on does not have the payload yet.
    pub async fn broadcast_get_payload(&self, request: BroadcastGetPayloadParams) {
        let request = request.to_proto();

        for client in self.clients.iter() {
            let client = client.clone();
            let request = request.clone();
            spawn_tracked!(async move {
                if let Err(err) = client.broadcast_get_payload(request).await {
                    error!( %err, "failed to broadcast get payload");
                }
            });
        }
    }
}

/// `GrpcGossiperService` listens to incoming requests from the other geo-distributed instances
/// and processes them.
pub struct GrpcGossiperService {
    gossip_sender: mpsc::Sender<GossipedMessage>,
    token: GossipToken,
}

#[tonic::async_trait]
impl GossipService for GrpcGossiperService {
    async fn broadcast_payload(
        &self,
        request: Request<grpc::BroadcastPayloadParams>,
    ) -> Result<Response<()>, Status> {
        self.token.verify(&request)?;
        GossipMetrics::in_count(PAYLOAD_ID);
        let inner = request.into_inner();
        let size = inner.encoded_len();
        GossipMetrics::in_size(PAYLOAD_ID, size);

        let request = match BroadcastPayloadParams::from_proto(inner) {
            Ok(request) => request,
            Err(err) => {
                error!(%err, "failed to decode payload");
                return Ok(Response::new(()));
            }
        };
        if let Err(err) = self.gossip_sender.send(GossipedMessage::Payload(Box::new(request))).await
        {
            error!(%err, "failed to send payload to builder");
        }

        Ok(Response::new(()))
    }

    async fn broadcast_get_payload(
        &self,
        request: Request<grpc::BroadcastGetPayloadParams>,
    ) -> Result<Response<()>, Status> {
        self.token.verify(&request)?;
        GossipMetrics::in_count(GET_PAYLOAD_ID);
        let inner = request.into_inner();
        let size = inner.encoded_len();
        GossipMetrics::in_size(GET_PAYLOAD_ID, size);

        let request = match BroadcastGetPayloadParams::from_proto(inner) {
            Ok(request) => request,
            Err(err) => {
                error!(%err, "failed to decode get payload");
                return Ok(Response::new(()));
            }
        };
        if let Err(err) =
            self.gossip_sender.send(GossipedMessage::GetPayload(Box::new(request))).await
        {
            error!(%err, "failed to send get payload to builder");
        }
        Ok(Response::new(()))
    }
}
