use alloy_primitives::{B256, U256};
use helix_common::{ForkKey, api::proposer_api::GetExecutionPayloadBidParams};
use helix_types::{BidTrace, BlsPublicKeyBytes, GloasBidType};
use tokio::sync::oneshot;
use tracing::warn;

use crate::{
    api::proposer::ProposerApiError,
    auctioneer::{
        bid_adjustor::BidAdjustor,
        context::Context,
        types::{GetExecutionPayloadBidResult, ServedBidMeta, ServedGloasBid, SlotData},
        validation::check_gloas_trusted_cap,
    },
};

impl<B: BidAdjustor> Context<B> {
    pub(super) fn handle_get_execution_payload_bid(
        &mut self,
        params: GetExecutionPayloadBidParams,
        last_sent: Option<(B256, U256, BlsPublicKeyBytes)>,
        slot_data: &SlotData,
        res_tx: oneshot::Sender<GetExecutionPayloadBidResult>,
    ) {
        let result = check_execution_payload_bid_liveness(&params, slot_data).and_then(|fork| {
            let top = *self.bid_sorter.top_bid(&fork).ok_or(ProposerApiError::NoBidPrepared)?;
            let entry =
                self.gloas_payloads.get(&top.block_hash).ok_or(ProposerApiError::NoBidPrepared)?;
            let max_trusted = self
                .builder_preferences
                .max_execution_payment(slot_data.proposer_pubkey(), slot_data.bid_slot.as_u64());
            let merged = (!top.bid_type.is_trustless())
                .then(|| self.block_merger.gloas_header(entry, fork.parent_root))
                .flatten()
                .and_then(|block_hash| self.gloas_payloads.get(&block_hash))
                .filter(|m| {
                    m.submission.message.parent_block_root == fork.parent_root &&
                        check_gloas_trusted_cap(m.submission.bid_trace().value, max_trusted)
                            .is_ok()
                });
            let (served, bid_type, builder_pubkey, value) = match merged {
                Some(m) => {
                    let t = m.submission.bid_trace();
                    (m, GloasBidType::Trusted, t.builder_pubkey, t.value)
                }
                None => (entry, top.bid_type, top.builder_pubkey, top.value),
            };
            if served.submission.message.parent_block_root != fork.parent_root {
                return Err(ProposerApiError::NoBidPrepared);
            }
            if bid_type == GloasBidType::Trusted {
                check_gloas_trusted_cap(value, max_trusted)
                    .map_err(|_| ProposerApiError::NoBidPrepared)?;
            }
            let block_hash = served.submission.bid_trace().block_hash;
            if last_sent == Some((block_hash, value, builder_pubkey)) {
                return Err(ProposerApiError::BidUnchanged);
            }
            let (signed_bid, bid_root) = self.gloas_builder_identity.sign_bid_for(
                &served.bid,
                bid_type,
                &builder_pubkey,
                value,
                &self.chain_info,
            )?;
            let trace = BidTrace { builder_pubkey, value, ..served.submission.bid_trace().clone() };
            let block_number = served.submission.block_number();
            let extra_data = served.submission.extra_data().to_vec();
            self.served_gloas_bids.insert(bid_root, ServedBidMeta { builder_pubkey, value });
            Ok(ServedGloasBid { signed_bid, trace, block_number, extra_data })
        });
        let _ = res_tx.send(result);
    }
}

/// Checks the request against the live auction, returning the fork it asks for.
pub(super) fn check_execution_payload_bid_liveness(
    params: &GetExecutionPayloadBidParams,
    slot_data: &SlotData,
) -> Result<ForkKey, ProposerApiError> {
    if params.slot != slot_data.bid_slot.as_u64() {
        return Err(ProposerApiError::BidRequestSlotMismatch {
            expected: slot_data.bid_slot.as_u64(),
            actual: params.slot,
        });
    }

    let expected_proposer = *slot_data.proposer_pubkey();
    if params.proposer_pubkey != expected_proposer {
        return Err(ProposerApiError::UnexpectedProposerPubkey {
            expected: expected_proposer,
            actual: params.proposer_pubkey,
        });
    }

    let fork = ForkKey { parent_hash: params.parent_hash, parent_root: params.parent_root };
    if !slot_data.payload_attributes_map.contains_key(&fork) {
        warn!(
            req =? fork,
            have =? slot_data.payload_attributes_map.keys(),
            "get execution payload bid for unknown fork"
        );
        return Err(ProposerApiError::NoBidPrepared);
    }

    Ok(fork)
}

#[cfg(test)]
mod tests {
    use alloy_primitives::B256;
    use helix_common::{
        PayloadAttributesUpdate,
        beacon::types::{BeaconBuilder, BuilderStatus, BuilderSummary},
        chain_info::ChainInfo,
    };
    use helix_types::{
        BlsKeypair, BlsPublicKeyBytes, Domain, ForkName, GloasBidType, SignedRoot, Slot,
        TestRandomSeed,
    };

    use super::*;
    use crate::auctioneer::{GloasBuilderIdentity, types::GloasPayload};

    const BID_SLOT: u64 = 1;

    fn slot_data(attrs: Vec<PayloadAttributesUpdate>) -> SlotData {
        SlotData {
            bid_slot: Slot::new(BID_SLOT),
            registration_data: Default::default(),
            current_fork: ForkName::Gloas,
            payload_attributes_map: attrs.into_iter().map(|a| (a.fork(), a)).collect(),
            il: Default::default(),
        }
    }

    fn live_slot_data(parent_hash: B256, parent_root: B256) -> SlotData {
        slot_data(vec![attrs_update(parent_hash, Some(parent_root))])
    }

    fn attrs_update(
        parent_hash: B256,
        parent_beacon_block_root: Option<B256>,
    ) -> PayloadAttributesUpdate {
        let mut update = PayloadAttributesUpdate {
            slot: Default::default(),
            parent_hash,
            withdrawals_root: Default::default(),
            payload_attributes: Default::default(),
        };
        update.payload_attributes.parent_beacon_block_root = parent_beacon_block_root;
        update
    }

    fn params(parent_hash: B256, parent_root: B256) -> GetExecutionPayloadBidParams {
        GetExecutionPayloadBidParams {
            slot: 1,
            parent_hash,
            parent_root,
            proposer_pubkey: Default::default(),
        }
    }

    #[test]
    fn unknown_parent_hash_is_no_bid() {
        let parent_hash = B256::repeat_byte(0x11);
        let parent_root = B256::repeat_byte(0x22);
        let data = slot_data(vec![]);

        let result = check_execution_payload_bid_liveness(&params(parent_hash, parent_root), &data);

        assert!(matches!(result, Err(ProposerApiError::NoBidPrepared)));
    }

    #[test]
    fn parent_root_mismatch_is_no_bid() {
        let parent_hash = B256::repeat_byte(0x11);
        let live_root = B256::repeat_byte(0x22);
        let requested_root = B256::repeat_byte(0x33);
        let data = slot_data(vec![attrs_update(parent_hash, Some(live_root))]);

        let result =
            check_execution_payload_bid_liveness(&params(parent_hash, requested_root), &data);

        assert!(matches!(result, Err(ProposerApiError::NoBidPrepared)));
    }

    #[test]
    fn missing_parent_beacon_block_root_is_no_bid() {
        let parent_hash = B256::repeat_byte(0x11);
        let requested_root = B256::repeat_byte(0x33);
        let data = slot_data(vec![attrs_update(parent_hash, None)]);

        let result =
            check_execution_payload_bid_liveness(&params(parent_hash, requested_root), &data);

        assert!(matches!(result, Err(ProposerApiError::NoBidPrepared)));
    }

    #[test]
    fn matching_parent_passes_liveness_check() {
        let parent_hash = B256::repeat_byte(0x11);
        let parent_root = B256::repeat_byte(0x22);
        let data = slot_data(vec![attrs_update(parent_hash, Some(parent_root))]);

        let result = check_execution_payload_bid_liveness(&params(parent_hash, parent_root), &data);

        assert!(result.is_ok());
    }

    #[test]
    fn each_parent_root_on_a_shared_parent_hash_passes_liveness_check() {
        let parent_hash = B256::repeat_byte(0x11);
        let missed_root = B256::repeat_byte(0x22);
        let empty_root = B256::repeat_byte(0x33);
        let data = slot_data(vec![
            attrs_update(parent_hash, Some(missed_root)),
            attrs_update(parent_hash, Some(empty_root)),
        ]);

        for root in [missed_root, empty_root] {
            let result = check_execution_payload_bid_liveness(&params(parent_hash, root), &data);
            assert!(result.is_ok());
        }
    }

    fn summary(kp: &BlsKeypair, index: u64, balance: u64) -> BuilderSummary {
        BuilderSummary {
            index,
            status: BuilderStatus::Active,
            builder: BeaconBuilder {
                pubkey: BlsPublicKeyBytes::from(kp.pk.serialize()),
                version: 0,
                balance,
            },
        }
    }

    fn gloas_payload(
        block_hash: B256,
        parent_hash: B256,
        parent_root: B256,
        value: u64,
        fee_recipient: alloy_primitives::Address,
        bid_type: GloasBidType,
    ) -> GloasPayload {
        use std::sync::Arc;

        use helix_types::{
            BidTrace, ExecutionBlockHash, ExecutionPayloadGloas, GloasBidTrace,
            SignedBidSubmissionGloas,
        };

        let mut payload = ExecutionPayloadGloas::default();
        payload.block_hash = ExecutionBlockHash(block_hash);
        payload.parent_hash = ExecutionBlockHash(parent_hash);
        payload.slot_number = Slot::new(BID_SLOT);
        let mut trace = BidTrace::test_random();
        trace.block_hash = block_hash;
        trace.value = U256::from(value);
        let submission = SignedBidSubmissionGloas {
            message: GloasBidTrace { trace, parent_block_root: parent_root },
            execution_payload: Arc::new(payload),
            blobs_bundle: Default::default(),
            execution_requests: Default::default(),
            signature: Default::default(),
        };
        GloasPayload::new(
            helix_types::GloasBidSubmission::from_ssz_bytes(
                ssz::Encode::as_ssz_bytes(&submission).into(),
            )
            .unwrap(),
            fee_recipient,
            0,
            bid_type,
        )
    }

    #[test]
    fn signing_modes_and_partial_rebids_patch_value_and_signer() {
        helix_common::utils::install_default_crypto_provider();
        let chain_info = ChainInfo::default();
        let fee_recipient = alloy_primitives::Address::repeat_byte(0x44);
        let (relay_kp, mapped_a_kp, mapped_b_kp) =
            (BlsKeypair::random(), BlsKeypair::random(), BlsKeypair::random());
        let (sub_a, sub_b) =
            (BlsPublicKeyBytes::from([1u8; 48]), BlsPublicKeyBytes::from([2u8; 48]));
        let identity = GloasBuilderIdentity::with_mapped(relay_kp.clone(), vec![
            (sub_a, mapped_a_kp.clone()),
            (sub_b, mapped_b_kp.clone()),
        ]);
        let parent_root = B256::repeat_byte(0x22);
        identity.update_standings(
            0,
            parent_root,
            B256::repeat_byte(0x33),
            &[
                summary(&relay_kp, 21, 500),
                summary(&mapped_a_kp, 62, 500),
                summary(&mapped_b_kp, 63, 500),
            ],
            &[],
            &[],
            100,
        );

        let entry = gloas_payload(
            B256::repeat_byte(0x99),
            B256::repeat_byte(0x11),
            parent_root,
            42_000_000_000,
            fee_recipient,
            GloasBidType::TrustlessPartial,
        );

        // Partial rebids allow changing value and funding key on the same block_hash, but must
        // keep the same beacon parent_block_root.
        let mut raised = entry.submission.bid_trace().clone();
        raised.builder_pubkey = sub_b;
        raised.value = U256::from(90_000_000_000u64);
        assert!(entry.matches_bid_trace(&raised, parent_root, GloasBidType::TrustlessPartial));
        assert!(!entry.matches_bid_trace(
            &raised,
            B256::repeat_byte(0xff),
            GloasBidType::TrustlessPartial
        ));
        assert!(!entry.matches_bid_trace(&raised, parent_root, GloasBidType::Trusted));

        for (bid_type, sub_pk, value_wei, exp_idx, exp_val, exp_exec, exp_signer) in [
            (GloasBidType::Trusted, sub_a, 42_000_000_000u64, 21, 0, 42, &relay_kp.pk),
            (GloasBidType::TrustlessFull, sub_a, 42_000_000_000, 21, 42, 0, &relay_kp.pk),
            (GloasBidType::TrustlessPartial, sub_a, 75_000_000_000, 62, 75, 0, &mapped_a_kp.pk),
            // Same payload bytes, lowered or raised under a different mapped key:
            (GloasBidType::TrustlessPartial, sub_b, 90_000_000_000, 63, 90, 0, &mapped_b_kp.pk),
            (GloasBidType::TrustlessPartial, sub_a, 1_000_000_000, 62, 1, 0, &mapped_a_kp.pk),
        ] {
            let (signed_bytes, bid_root) = identity
                .sign_bid_for(&entry.bid, bid_type, &sub_pk, U256::from(value_wei), &chain_info)
                .unwrap();
            let signed = <helix_types::SignedExecutionPayloadBid as ssz::Decode>::from_ssz_bytes(
                &signed_bytes,
            )
            .unwrap();
            assert_eq!(bid_root, tree_hash::TreeHash::tree_hash_root(&signed.message));
            assert_eq!(signed.message.builder_index, exp_idx);
            assert_eq!(signed.message.value, exp_val);
            assert_eq!(signed.message.execution_payment, exp_exec);
            assert_eq!(signed.message.fee_recipient, fee_recipient);
            let domain = chain_info.domain_at(Domain::BeaconBuilder, signed.message.slot);
            assert!(signed.signature.verify(exp_signer, signed.message.signing_root(domain)));
        }
    }

    #[test]
    fn refuses_a_bid_request_for_another_slot() {
        let parent_hash = B256::repeat_byte(0x11);
        let parent_root = B256::repeat_byte(0x22);
        let data = live_slot_data(parent_hash, parent_root);
        let mut params = params(parent_hash, parent_root);
        params.slot = BID_SLOT + 1;

        let result = check_execution_payload_bid_liveness(&params, &data);

        assert!(
            matches!(
                result,
                Err(ProposerApiError::BidRequestSlotMismatch { expected, actual })
                    if expected == BID_SLOT && actual == BID_SLOT + 1
            ),
            "the relay must not sign a bid for a slot it is not bidding for",
        );
    }

    #[test]
    fn refuses_a_bid_request_from_another_proposer() {
        let parent_hash = B256::repeat_byte(0x11);
        let parent_root = B256::repeat_byte(0x22);
        let data = live_slot_data(parent_hash, parent_root);
        let mut params = params(parent_hash, parent_root);
        params.proposer_pubkey = BlsPublicKeyBytes::from([7u8; 48]);

        let result = check_execution_payload_bid_liveness(&params, &data);

        assert!(
            matches!(result, Err(ProposerApiError::UnexpectedProposerPubkey { .. })),
            "a valid request auth proves the key, not the right to this slot",
        );
    }

    #[test]
    fn accepts_the_slots_own_proposer() {
        let parent_hash = B256::repeat_byte(0x11);
        let parent_root = B256::repeat_byte(0x22);
        let data = live_slot_data(parent_hash, parent_root);

        let result = check_execution_payload_bid_liveness(&params(parent_hash, parent_root), &data);

        assert!(result.is_ok(), "the expected slot and proposer must pass");
    }
}
