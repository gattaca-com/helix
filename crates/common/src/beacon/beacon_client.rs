use std::{net::SocketAddr, sync::Arc, task::Poll, time::Duration};

use ::ssz::Encode;
use alloy_primitives::B256;
use helix_types::{ForkName, LhConfig, VersionedSignedProposal, spec_from_config};
use http::{Request, header::CONTENT_TYPE};
use http_body_util::Full;
use hyper::body::Bytes;
use serde::{Deserialize, Serialize};
use tracing::warn;
use url::Position;

use crate::{
    BeaconClientConfig,
    beacon::{
        error::{ApiError, BeaconClientError},
        types::{BeaconResponse, BroadcastValidation, SyncStatus},
    },
    chain_info::ChainInfo,
    http::client::{HttpClient, PendingResponse},
};

const CONSENSUS_VERSION_HEADER: &str = "eth-consensus-version";
// Always "false": helix always has blobs cached from the builder's own submission.
const BLOB_DATA_INCLUDED_HEADER: &str = "eth-blob-data-included";
const PUBLISH_BLOCK_TIMEOUT: Duration = Duration::from_secs(4);
const GET_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub struct BeaconClient {
    pub http: HttpClient,
    pub config: BeaconClientConfig,
}

impl BeaconClient {
    pub fn new(config: BeaconClientConfig) -> Self {
        let client = HttpClient::new().unwrap();
        Self { http: client, config }
    }

    pub fn endpoint(&self) -> &str {
        self.config.url.as_str()
    }

    pub async fn sync_status(&self) -> Result<SyncStatus, BeaconClientError> {
        let response: BeaconResponse<SyncStatus> = self.get("eth/v1/node/syncing").await?;
        Ok(response.data)
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<T, BeaconClientError> {
        let target = self.config.url.join(path)?;
        let mut pending = self.http.get(&target)?.with_timeout(GET_TIMEOUT);
        loop {
            match pending.poll_json::<T>() {
                Poll::Pending => {}
                Poll::Ready(r) => return r.map_err(Into::into),
            }
            tokio::task::yield_now().await;
        }
    }

    /// Publishes the signed beacon block SSZ-encoded.
    /// <https://ethereum.github.io/beacon-APIs/#/ValidatorRequiredApi/publishBlockV2>
    pub async fn publish_block(
        &self,
        block: Arc<VersionedSignedProposal>,
        broadcast_validation: Option<BroadcastValidation>,
        fork: ForkName,
    ) -> Result<u16, BeaconClientError> {
        let mut target = self.config.url.join("eth/v2/beacon/blocks")?;
        if let Some(validation) = broadcast_validation {
            target.query_pairs_mut().append_pair("broadcast_validation", &validation.to_string());
        }
        let body_bytes = Bytes::from(block.as_ssz_bytes());
        let req = Request::builder()
            .method("POST")
            .uri(&target[Position::BeforePath..Position::AfterQuery])
            .header("host", target.host_str().unwrap_or_default())
            .header(CONSENSUS_VERSION_HEADER, fork.to_string())
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(Full::new(body_bytes))?;
        let mut pending = self.http.send(&target, req)?.with_timeout(PUBLISH_BLOCK_TIMEOUT);

        let (status, body) = loop {
            match pending.poll_bytes() {
                Poll::Pending => {}
                Poll::Ready(Ok(r)) => break r,
                Poll::Ready(Err(e)) => return Err(e.into()),
            }
            tokio::task::yield_now().await;
        };

        Self::block_outcome(status, &body)
    }

    pub fn block_outcome(status: u16, body: &[u8]) -> Result<u16, BeaconClientError> {
        match status {
            200 => Ok(200),
            202 => {
                let body_str = String::from_utf8_lossy(body);
                warn!("Block accepted but not processed: {body_str}");
                if body_str.contains("duplicate block") {
                    return Ok(200);
                }
                if body_str.contains("ExecutionPayloadError(RejectedByExecutionEngine") &&
                    (body_str.contains("block hash mismatch") ||
                        body_str.contains("validation_error"))
                {
                    return Err(BeaconClientError::BlockValidationFailed(body_str.to_string()));
                }
                Ok(202)
            }
            _ => {
                let api_err: ApiError = serde_json::from_slice(body)?;
                Err(BeaconClientError::Api(api_err))
            }
        }
    }

    /// Publishes a Gloas `SignedBeaconBlock` SSZ-encoded. Post-Gloas the block carries no
    /// blob sidecars, so the body is the bare block rather than `SignedBlockContents`.
    /// Sending it here gives our own node the block root before the reveal needs it.
    pub async fn publish_gloas_block(&self, block: Bytes) -> Result<u16, BeaconClientError> {
        let target = self.config.url.join("eth/v2/beacon/blocks")?;
        let req = Request::builder()
            .method("POST")
            .uri(&target[Position::BeforePath..Position::AfterQuery])
            .header("host", target.host_str().unwrap_or_default())
            .header(CONSENSUS_VERSION_HEADER, ForkName::Gloas.to_string())
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(Full::new(block))?;
        let (status, body) = self.send(&target, req).await?;
        match status {
            200 | 202 => Ok(status),
            _ => Err(BeaconClientError::Api(serde_json::from_slice(&body)?)),
        }
    }

    /// Starts publishing a signed execution payload envelope SSZ-encoded, so a connected
    /// beacon node broadcasts it to the `execution_payload` gossip topic on helix's behalf.
    /// The caller polls the response and reads it with [`Self::envelope_outcome`]. `addr` is
    /// this node's address, resolved beforehand so that no DNS lookup blocks the caller.
    /// <https://github.com/ethereum/beacon-APIs/blob/master/apis/beacon/execution_payload/envelope_post.yaml>
    pub fn send_execution_payload_envelope(
        &self,
        addr: SocketAddr,
        envelope: Bytes,
        fork: ForkName,
    ) -> Result<PendingResponse, BeaconClientError> {
        let mut target = self.config.url.join("eth/v1/beacon/execution_payload_envelopes")?;
        // Fail closed on an equivocating proposer: the node refuses to broadcast a
        // payload for a block it has seen a competing version of.
        target.query_pairs_mut().append_pair(
            "broadcast_validation",
            &BroadcastValidation::ConsensusAndEquivocation.to_string(),
        );
        let req = Request::builder()
            .method("POST")
            .uri(&target[Position::BeforePath..Position::AfterQuery])
            .header("host", target.host_str().unwrap_or_default())
            .header(CONSENSUS_VERSION_HEADER, fork.to_string())
            .header(BLOB_DATA_INCLUDED_HEADER, "true")
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(Full::new(envelope))?;
        Ok(self.http.send_to(&target, addr, req)?.with_timeout(PUBLISH_BLOCK_TIMEOUT))
    }

    pub fn envelope_outcome(status: u16, body: &[u8]) -> Result<u16, BeaconClientError> {
        match status {
            200 => Ok(200),
            202 => {
                warn!("Envelope broadcast but not integrated: {}", String::from_utf8_lossy(body));
                Ok(202)
            }
            _ => Err(BeaconClientError::Api(serde_json::from_slice(body)?)),
        }
    }

    async fn send(
        &self,
        target: &reqwest::Url,
        req: Request<Full<Bytes>>,
    ) -> Result<(u16, Bytes), BeaconClientError> {
        let mut pending = self.http.send(target, req)?.with_timeout(PUBLISH_BLOCK_TIMEOUT);
        loop {
            match pending.poll_bytes() {
                Poll::Pending => {}
                Poll::Ready(r) => return r.map_err(Into::into),
            }
            tokio::task::yield_now().await;
        }
    }

    pub async fn get_chain_info(&self) -> Result<ChainInfo, BeaconClientError> {
        let spec: BeaconResponse<LhConfig> = self.get("eth/v1/config/spec").await?;
        let spec = spec_from_config(spec.data);

        #[derive(Debug, Serialize, Deserialize)]
        struct GenesisData {
            #[serde(with = "serde_utils::quoted_u64")]
            genesis_time: u64,
            genesis_validators_root: B256,
        }

        let genesis: BeaconResponse<GenesisData> = self.get("eth/v1/beacon/genesis").await?;
        let chain_info =
            ChainInfo::new(spec, genesis.data.genesis_validators_root, genesis.data.genesis_time);

        Ok(chain_info)
    }
}

#[cfg(test)]
mod tests {
    use httpmock::{Method::POST, MockServer};
    use reqwest::Url;

    use super::*;

    fn test_client(url: Url) -> BeaconClient {
        crate::utils::install_default_crypto_provider();
        BeaconClient::new(BeaconClientConfig { url })
    }

    fn empty_envelope() -> Bytes {
        Bytes::from_static(&[0u8; 12])
    }

    fn publish_envelope(client: &BeaconClient) -> Result<u16, BeaconClientError> {
        let addr = HttpClient::resolve(&client.config.url).unwrap();
        let mut pending = client
            .send_execution_payload_envelope(addr, empty_envelope(), ForkName::Gloas)
            .unwrap();
        loop {
            if let Poll::Ready(res) = pending.poll_bytes() {
                let (status, body) = res?;
                return BeaconClient::envelope_outcome(status, &body);
            }
            std::thread::yield_now();
        }
    }

    #[test]
    fn publish_execution_payload_envelope_sends_ssz_with_fork_and_blob_headers() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/eth/v1/beacon/execution_payload_envelopes")
                .header("eth-consensus-version", "gloas")
                .header("eth-blob-data-included", "true")
                .header("content-type", "application/octet-stream");
            then.status(200);
        });

        let client = test_client(Url::parse(&server.url("/")).unwrap());
        let result = publish_envelope(&client);

        mock.assert();
        assert_eq!(result.unwrap(), 200);
    }

    /// `HttpClient` writes the request as built. Lodestar and Teku answer an absolute target with
    /// no `Host` header with a 400 that is not JSON, which fails the payload reveal
    #[test]
    fn publish_execution_payload_envelope_sends_the_path_and_a_host_header() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
            thread,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let head = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
                head.push(byte[0]);
            }
            let mut body = vec![0u8; empty_envelope().len()];
            stream.read_exact(&mut body).unwrap();
            stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").unwrap();
            String::from_utf8(head).unwrap().to_lowercase()
        });

        publish_envelope(&test_client(url)).unwrap();

        let head = head.join().unwrap();
        let request_line = head.lines().next().unwrap();
        assert_eq!(
            request_line,
            "post /eth/v1/beacon/execution_payload_envelopes?broadcast_validation=consensus_and_equivocation http/1.1"
        );
        assert!(head.contains("\r\nhost: 127.0.0.1\r\n"), "{head}");
    }

    #[test]
    fn publish_execution_payload_envelope_asks_for_equivocation_validation() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/eth/v1/beacon/execution_payload_envelopes")
                .query_param("broadcast_validation", "consensus_and_equivocation");
            then.status(200);
        });

        let client = test_client(Url::parse(&server.url("/")).unwrap());
        publish_envelope(&client).unwrap();

        mock.assert();
    }

    #[test]
    fn publish_execution_payload_envelope_202_is_ok() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/eth/v1/beacon/execution_payload_envelopes");
            then.status(202).body("envelope failed integration but was broadcast");
        });

        let client = test_client(Url::parse(&server.url("/")).unwrap());
        let result = publish_envelope(&client);

        assert_eq!(result.unwrap(), 202);
    }

    #[test]
    fn publish_execution_payload_envelope_error_response_parses_api_error() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/eth/v1/beacon/execution_payload_envelopes");
            then.status(400).json_body(serde_json::json!({
                "code": 400,
                "message": "Invalid signed execution payload envelope"
            }));
        });

        let client = test_client(Url::parse(&server.url("/")).unwrap());
        let result = publish_envelope(&client);

        match result {
            Err(BeaconClientError::Api(ApiError::ErrorMessage { code: 400, .. })) => {}
            other => panic!("expected a 400 ApiError, got {other:?}"),
        }
    }
}
