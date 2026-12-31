use std::sync::Arc;

use axum::{Extension, Json, extract::Query, http::HeaderMap};
use helix_common::local_cache::LocalCache;
use helix_types::BlsPublicKeyBytes;
use rustc_hash::FxHashSet;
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

impl GloasBuilderIdentity {
    pub(crate) fn bid_caps_for_headers(
        &self,
        headers: &HeaderMap,
        slot: u64,
        relay_trustless_enabled: bool,
        local_cache: &LocalCache,
    ) -> Result<BidCapsResponse, BuilderApiError> {
        let token_header = headers.get(HEADER_API_KEY).or_else(|| headers.get(HEADER_API_TOKEN));
        let allowed: Option<FxHashSet<BlsPublicKeyBytes>> = match token_header {
            None => None,
            Some(value) => {
                let token = value.to_str().map_err(|_| BuilderApiError::InvalidApiToken)?;
                let builders =
                    local_cache.api_key_cache.get(token).ok_or(BuilderApiError::InvalidApiToken)?;
                Some(builders.iter().map(|b| b.pub_key).collect())
            }
        };

        Ok(self.bid_caps_snapshot(slot, relay_trustless_enabled, allowed.as_ref()))
    }
}

impl<A: Api> BuilderApi<A> {
    /// Returns live CL stake caps for trustless Gloas bids (`GET /ultrasound/v1/builder/bid_caps`
    /// and `GET /relay/v1/builder/bid_caps`).
    pub async fn get_bid_caps(
        Extension(api): Extension<Arc<BuilderApi<A>>>,
        Query(query): Query<BidCapsQuery>,
        headers: HeaderMap,
    ) -> Result<Json<BidCapsResponse>, BuilderApiError> {
        let slot =
            query.slot.unwrap_or_else(|| api.curr_slot_info.head_slot().as_u64().saturating_add(1));
        api.gloas_builder_identity
            .bid_caps_for_headers(
                &headers,
                slot,
                api.relay_config.gloas.relay_payment_wallet.is_some(),
                &api.local_cache,
            )
            .map(Json)
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        http::{HeaderValue, StatusCode},
        response::{IntoResponse, Response},
    };
    use helix_common::{BuilderConfig, BuilderInfo};
    use helix_types::{BlsKeypair, get_fixed_secret};

    use super::*;
    use crate::auctioneer::IdentityStanding;

    fn keypair(i: usize) -> BlsKeypair {
        let sk = get_fixed_secret(i);
        BlsKeypair::from_components(sk.public_key(), sk)
    }

    async fn read_json(resp: Response) -> (StatusCode, Vec<u8>) {
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, body.to_vec())
    }

    #[tokio::test]
    async fn bid_caps_filters_mapped_wallets_by_api_token_and_rejects_unknown_token() {
        let sub_a = BlsPublicKeyBytes::from([10u8; 48]);
        let sub_b = BlsPublicKeyBytes::from([11u8; 48]);
        let identity = GloasBuilderIdentity::with_mapped(keypair(0), vec![
            (sub_a, keypair(1)),
            (sub_b, keypair(2)),
        ]);
        identity.update_standings(445206, &[
            IdentityStanding {
                builder_index: Some(21),
                active: true,
                spendable_gwei: 581_437_039_407,
            },
            IdentityStanding {
                builder_index: Some(62),
                active: true,
                spendable_gwei: 16_141_800_000,
            },
            IdentityStanding {
                builder_index: Some(63),
                active: true,
                spendable_gwei: 9_000_000_000,
            },
        ]);

        let cache = LocalCache::new();
        cache.api_key_cache.insert("tok-a".to_string(), vec![BuilderConfig {
            pub_key: sub_a,
            builder_info: BuilderInfo::default(),
        }]);

        // Unauthenticated: returns relay cap only, empty mapped_wallets.
        let (status, body) = read_json(
            identity
                .bid_caps_for_headers(&HeaderMap::new(), 445208, true, &cache)
                .map(Json)
                .into_response(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let unauthed: BidCapsResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(unauthed.slot, 445208);
        assert_eq!(unauthed.state_slot, 445206);
        assert_eq!(unauthed.relay.builder_index, Some(21));
        assert_eq!(unauthed.relay.available_stake_gwei, 581_437_039_407);
        assert!(unauthed.mapped_wallets.is_empty());

        // Authenticated via X-Api-Token: returns only sub_a's mapped wallet.
        let mut headers = HeaderMap::new();
        headers.insert(HEADER_API_TOKEN, HeaderValue::from_static("tok-a"));
        let (status, body) = read_json(
            identity.bid_caps_for_headers(&headers, 445208, true, &cache).map(Json).into_response(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let authed: BidCapsResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(authed.mapped_wallets.len(), 1);
        assert_eq!(authed.mapped_wallets[0].builder_pubkey, sub_a);
        assert_eq!(authed.mapped_wallets[0].builder_index, Some(62));
        assert_eq!(authed.mapped_wallets[0].available_stake_gwei, 16_141_800_000);

        // Unknown token: 401 invalid api token.
        let mut bad_headers = HeaderMap::new();
        bad_headers.insert(HEADER_API_TOKEN, HeaderValue::from_static("wrong-token"));
        let (status, body) = read_json(
            identity
                .bid_caps_for_headers(&bad_headers, 445208, true, &cache)
                .map(Json)
                .into_response(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(String::from_utf8_lossy(&body), "invalid api token");
    }
}
