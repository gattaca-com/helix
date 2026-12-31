use std::sync::Arc;

use axum::{Extension, Json, extract::Query, http::HeaderMap};
use helix_common::local_cache::LocalCache;
use serde::Deserialize;

use crate::{
    api::{
        Api, HEADER_API_KEY, HEADER_API_TOKEN,
        builder::{api::BuilderApi, error::BuilderApiError},
    },
    auctioneer::{BidCapsResponse, GloasBuilderIdentity},
};

#[derive(Debug, Deserialize)]
pub struct BidCapsQuery {
    pub slot: Option<u64>,
}

fn bid_caps_response(
    identity: &GloasBuilderIdentity,
    local_cache: &LocalCache,
    headers: &HeaderMap,
    slot: u64,
    relay_trustless_enabled: bool,
) -> Result<BidCapsResponse, BuilderApiError> {
    let authorized = match headers.get(HEADER_API_KEY).or_else(|| headers.get(HEADER_API_TOKEN)) {
        None => None,
        Some(value) => {
            let token = value.to_str().map_err(|_| BuilderApiError::InvalidApiToken)?;
            let builders =
                local_cache.api_key_cache.get(token).ok_or(BuilderApiError::InvalidApiToken)?;
            Some(builders)
        }
    };
    Ok(identity.bid_caps(slot, relay_trustless_enabled, authorized.as_deref().map(Vec::as_slice)))
}

impl<A: Api> BuilderApi<A> {
    /// Returns live CL stake caps for trustless Gloas bids (`GET /ultrasound/v1/builder/bid_caps`).
    pub async fn get_bid_caps(
        Extension(api): Extension<Arc<BuilderApi<A>>>,
        Query(query): Query<BidCapsQuery>,
        headers: HeaderMap,
    ) -> Result<Json<BidCapsResponse>, BuilderApiError> {
        let slot =
            query.slot.unwrap_or_else(|| api.curr_slot_info.head_slot().as_u64().saturating_add(1));
        bid_caps_response(
            &api.gloas_builder_identity,
            &api.local_cache,
            &headers,
            slot,
            api.relay_config.gloas.relay_payment_wallet.is_some(),
        )
        .map(Json)
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        http::{HeaderValue, StatusCode},
        response::IntoResponse,
    };
    use helix_common::{
        BuilderConfig, BuilderInfo,
        beacon::types::{BeaconBuilder, BuilderStatus, BuilderSummary},
    };
    use helix_types::{BlsKeypair, BlsPublicKeyBytes, get_fixed_secret};

    use super::*;

    fn keypair(i: usize) -> BlsKeypair {
        let sk = get_fixed_secret(i);
        BlsKeypair::from_components(sk.public_key(), sk)
    }

    #[tokio::test]
    async fn bid_caps_auth_cases() {
        let (relay_kp, mapped_kp) = (keypair(0), keypair(1));
        let sub_a = BlsPublicKeyBytes::from([10u8; 48]);
        let identity = GloasBuilderIdentity::with_mapped(relay_kp.clone(), vec![
            (sub_a, mapped_kp.clone()),
            (BlsPublicKeyBytes::from([11u8; 48]), keypair(2)),
        ]);
        identity.update_standings(
            445206,
            alloy_primitives::B256::ZERO,
            alloy_primitives::B256::ZERO,
            &[
                BuilderSummary {
                    index: 21,
                    status: BuilderStatus::Active,
                    builder: BeaconBuilder {
                        pubkey: BlsPublicKeyBytes::from(relay_kp.pk.serialize()),
                        version: 0,
                        balance: 582_437_039_407,
                    },
                },
                BuilderSummary {
                    index: 62,
                    status: BuilderStatus::Active,
                    builder: BeaconBuilder {
                        pubkey: BlsPublicKeyBytes::from(mapped_kp.pk.serialize()),
                        version: 0,
                        balance: 17_141_800_000,
                    },
                },
            ],
            &[],
            &[],
            1_000_000_000,
        );

        let cache = LocalCache::new();
        cache.api_key_cache.insert("tok-a".to_string(), vec![BuilderConfig {
            pub_key: sub_a,
            builder_info: BuilderInfo::default(),
        }]);

        for (token, expected_status, expected_mapped) in [
            (None, StatusCode::OK, 0),
            (Some("tok-a"), StatusCode::OK, 1),
            (Some("wrong"), StatusCode::UNAUTHORIZED, 0),
        ] {
            let mut headers = HeaderMap::new();
            if let Some(tok) = token {
                headers.insert(HEADER_API_TOKEN, HeaderValue::from_str(tok).unwrap());
            }
            let resp = bid_caps_response(&identity, &cache, &headers, 445208, true)
                .map(Json)
                .into_response();
            assert_eq!(resp.status(), expected_status);
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            if expected_status == StatusCode::OK {
                let parsed: BidCapsResponse = serde_json::from_slice(&body).unwrap();
                assert_eq!(parsed.relay.available_stake_gwei, 581_437_039_407);
                assert_eq!(parsed.mapped_wallets.len(), expected_mapped);
            }
        }
    }
}
