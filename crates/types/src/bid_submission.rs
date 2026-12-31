use std::{cmp::Ordering, sync::Arc};

use alloy_primitives::{Address, B256, U256};
use alloy_rpc_types::{
    beacon::{relay::SignedBidSubmissionV5, requests::ExecutionRequestsV4},
    engine::ExecutionPayloadV3,
};
use flux_profiler::timed;
use lh_types::{ForkName, SignedRoot, Slot};
use serde::{Deserialize, Serialize};
use ssz::{Decode, DecodeError};
use ssz_derive::{Decode, Encode};
use tracing::error;
use tree_hash_derive::TreeHash;

use crate::{
    BlobsBundle, BlobsError, BlockMergingData, Bloom, BlsPublicKeyBytes, BlsSignatureBytes,
    DehydratedBidSubmission, ExecutionPayload, ExecutionPayloadGloas, ExecutionRequestsGloas,
    ExtraData, GloasBidSubmission, PayloadAndBlobs, SszError, TestRandom,
    bid_adjustment_data::{BidAdjData, BidAdjustmentData, BidAdjustmentDataV1},
    error::SigError,
    fields::ExecutionRequests,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Encode, Decode, TreeHash)]
#[serde(deny_unknown_fields)]
pub struct BidTrace {
    /// The slot associated with the block.
    #[serde(with = "serde_utils::quoted_u64")]
    pub slot: u64,
    /// The parent hash of the block.
    pub parent_hash: B256,
    /// The hash of the block.
    pub block_hash: B256,
    /// The public key of the builder.
    pub builder_pubkey: BlsPublicKeyBytes,
    /// The public key of the proposer.
    pub proposer_pubkey: BlsPublicKeyBytes,
    /// The recipient of the proposer's fee.
    pub proposer_fee_recipient: Address,
    /// The gas limit associated with the block.
    #[serde(with = "serde_utils::quoted_u64")]
    pub gas_limit: u64,
    /// The gas used within the block.
    #[serde(with = "serde_utils::quoted_u64")]
    pub gas_used: u64,
    /// The value associated with the block.
    #[serde(with = "serde_utils::quoted_u256")]
    pub value: U256,
}

impl TestRandom for BidTrace {
    fn random_for_test(rng: &mut impl rand::RngCore) -> Self {
        Self {
            slot: u64::random_for_test(rng),
            parent_hash: B256::random_for_test(rng),
            block_hash: B256::random_for_test(rng),
            builder_pubkey: BlsPublicKeyBytes::random(),
            proposer_pubkey: BlsPublicKeyBytes::random(),
            proposer_fee_recipient: Address::random_for_test(rng),
            gas_limit: u64::random_for_test(rng),
            gas_used: u64::random_for_test(rng),
            value: U256::random_for_test(rng),
        }
    }
}

impl SignedRoot for BidTrace {}

impl BidTrace {
    pub fn slot(&self) -> Slot {
        Slot::from(self.slot)
    }

    pub fn eq_except_builder_and_value(&self, other: &BidTrace) -> bool {
        self.slot == other.slot &&
            self.parent_hash == other.parent_hash &&
            self.block_hash == other.block_hash &&
            self.proposer_pubkey == other.proposer_pubkey &&
            self.proposer_fee_recipient == other.proposer_fee_recipient &&
            self.gas_limit == other.gas_limit &&
            self.gas_used == other.gas_used
    }

    pub fn eq_except_builder(&self, other: &BidTrace) -> bool {
        self.eq_except_builder_and_value(other) && self.value == other.value
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum Submission {
    // received after sigverify
    Full(SignedBidSubmission),
    // need to validate do the validate_payload_ssz_lengths
    Dehydrated(DehydratedBidSubmission),
}

impl Submission {
    pub fn bid_slot(&self) -> u64 {
        self.bid_trace().slot
    }

    pub fn builder_pubkey(&self) -> &BlsPublicKeyBytes {
        &self.bid_trace().builder_pubkey
    }

    pub fn block_hash(&self) -> &B256 {
        &self.bid_trace().block_hash
    }

    pub fn withdrawal_root(&self) -> Option<B256> {
        match self {
            Submission::Full(s) => Some(s.withdrawals_root()),
            Submission::Dehydrated(s) => s.withdrawal_root(),
        }
    }

    pub fn parent_hash(&self) -> &B256 {
        &self.bid_trace().parent_hash
    }

    pub fn parent_block_root(&self) -> Option<B256> {
        match self {
            Submission::Full(SignedBidSubmission::Gloas(s)) => Some(s.message.parent_block_root),
            Submission::Dehydrated(DehydratedBidSubmission::Gloas(s)) => {
                Some(s.parent_block_root())
            }
            _ => None,
        }
    }

    pub fn slot(&self) -> Slot {
        Slot::from(self.bid_slot())
    }

    pub fn fork_name(&self) -> ForkName {
        match self {
            Submission::Full(s) => s.fork_name(),
            Submission::Dehydrated(s) => s.fork_name(),
        }
    }

    pub fn timestamp(&self) -> u64 {
        match self {
            Submission::Full(s) => s.timestamp(),
            Submission::Dehydrated(s) => s.timestamp(),
        }
    }

    pub fn prev_randao(&self) -> &B256 {
        match self {
            Submission::Full(s) => s.prev_randao(),
            Submission::Dehydrated(s) => s.prev_randao(),
        }
    }

    pub fn proposer_fee_recipient(&self) -> &Address {
        &self.bid_trace().proposer_fee_recipient
    }

    pub fn block_number(&self) -> u64 {
        match self {
            Submission::Full(s) => s.block_number(),
            Submission::Dehydrated(s) => s.block_number(),
        }
    }

    pub fn fee_recipient(&self) -> Address {
        match self {
            Submission::Full(s) => s.fee_recipient(),
            Submission::Dehydrated(s) => s.fee_recipient(),
        }
    }

    pub fn bid_trace(&self) -> &BidTrace {
        match self {
            Submission::Full(s) => s.bid_trace(),
            Submission::Dehydrated(s) => s.bid_trace(),
        }
    }

    pub fn validate(&self) -> Result<(), BlockValidationError> {
        match self {
            Submission::Full(s) => s.validate(),
            Submission::Dehydrated(s) => s.validate(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Encode)]
#[serde(deny_unknown_fields)]
pub struct SignedBidSubmissionFulu {
    pub message: BidTrace,
    pub execution_payload: Arc<ExecutionPayload>,
    pub blobs_bundle: Arc<BlobsBundle>,
    pub execution_requests: Arc<ExecutionRequests>,
    pub signature: BlsSignatureBytes,
}

impl TestRandom for SignedBidSubmissionFulu {
    fn random_for_test(rng: &mut impl rand::RngCore) -> Self {
        Self {
            message: BidTrace::random_for_test(rng),
            execution_payload: ExecutionPayload::random_for_test(rng).into(),
            blobs_bundle: BlobsBundle::random_for_test(rng).into(),
            execution_requests: ExecutionRequests::random_for_test(rng).into(),
            signature: BlsSignatureBytes::random(),
        }
    }
}

/// `ExecutionPayload`/`ExecutionRequests` ⇄ alloy engine V3 / requests V4.
/// Shared by the V5 submission conversion and the block-merging TCP protocol.
/// Returns `None` if `v3` carries more transactions or withdrawals than the spec allows —
/// e.g. a builder- or merge-peer-supplied payload that doesn't respect the spec limit.
pub fn payload_from_v3(v3: ExecutionPayloadV3) -> Option<ExecutionPayload> {
    use crate::fields::{Transaction, Withdrawal};
    let v2 = v3.payload_inner;
    let v1 = v2.payload_inner;
    let num_transactions = v1.transactions.len();
    let transactions =
        ssz_types::VariableList::new(v1.transactions.into_iter().map(Transaction).collect())
            .map_err(|_| error!(num_transactions, "transactions exceed spec limit"))
            .ok()?;
    let num_withdrawals = v2.withdrawals.len();
    let withdrawals = ssz_types::VariableList::new(
        v2.withdrawals
            .into_iter()
            .map(|w| Withdrawal {
                index: w.index,
                validator_index: w.validator_index,
                address: w.address,
                amount: w.amount,
            })
            .collect(),
    )
    .map_err(|_| error!(num_withdrawals, "withdrawals exceed spec limit"))
    .ok()?;
    Some(ExecutionPayload {
        parent_hash: v1.parent_hash,
        fee_recipient: v1.fee_recipient,
        state_root: v1.state_root,
        receipts_root: v1.receipts_root,
        logs_bloom: *v1.logs_bloom,
        prev_randao: v1.prev_randao,
        block_number: v1.block_number,
        gas_limit: v1.gas_limit,
        gas_used: v1.gas_used,
        timestamp: v1.timestamp,
        extra_data: ExtraData(v1.extra_data),
        base_fee_per_gas: v1.base_fee_per_gas,
        block_hash: v1.block_hash,
        transactions,
        withdrawals,
        blob_gas_used: v3.blob_gas_used,
        excess_blob_gas: v3.excess_blob_gas,
    })
}

pub fn payload_to_v3(ep: &ExecutionPayload) -> ExecutionPayloadV3 {
    use alloy_eips::eip4895::Withdrawal as AlloyWithdrawal;
    use alloy_rpc_types::engine::{ExecutionPayloadV1, ExecutionPayloadV2};
    ExecutionPayloadV3 {
        payload_inner: ExecutionPayloadV2 {
            payload_inner: ExecutionPayloadV1 {
                parent_hash: ep.parent_hash,
                fee_recipient: ep.fee_recipient,
                state_root: ep.state_root,
                receipts_root: ep.receipts_root,
                logs_bloom: alloy_primitives::Bloom(ep.logs_bloom),
                prev_randao: ep.prev_randao,
                block_number: ep.block_number,
                gas_limit: ep.gas_limit,
                gas_used: ep.gas_used,
                timestamp: ep.timestamp,
                extra_data: ep.extra_data.0.clone(),
                base_fee_per_gas: ep.base_fee_per_gas,
                block_hash: ep.block_hash,
                transactions: ep.transactions.iter().map(|t| t.0.clone()).collect(),
            },
            withdrawals: ep
                .withdrawals
                .iter()
                .map(|w| AlloyWithdrawal {
                    index: w.index,
                    validator_index: w.validator_index,
                    address: w.address,
                    amount: w.amount,
                })
                .collect(),
        },
        blob_gas_used: ep.blob_gas_used,
        excess_blob_gas: ep.excess_blob_gas,
    }
}

/// Returns `None` if `v4` carries more deposits, withdrawal requests, or consolidations than
/// the spec allows — e.g. a builder- or merge-peer-supplied payload that doesn't respect the
/// spec limit.
pub fn requests_from_v4(v4: ExecutionRequestsV4) -> Option<ExecutionRequests> {
    let num_deposits = v4.deposits.len();
    let deposits = ssz_types::VariableList::new(
        v4.deposits
            .into_iter()
            .map(|d| lh_types::DepositRequest {
                pubkey: lh_bls::PublicKeyBytes::deserialize(&d.pubkey[..]).expect("len=48"),
                withdrawal_credentials: d.withdrawal_credentials,
                amount: d.amount,
                signature: lh_bls::SignatureBytes::deserialize(&d.signature[..]).expect("len=96"),
                index: d.index,
            })
            .collect(),
    )
    .map_err(|_| error!(num_deposits, "deposits exceed spec limit"))
    .ok()?;
    let num_withdrawals = v4.withdrawals.len();
    let withdrawals = ssz_types::VariableList::new(
        v4.withdrawals
            .into_iter()
            .map(|w| lh_types::WithdrawalRequest {
                source_address: w.source_address,
                validator_pubkey: lh_bls::PublicKeyBytes::deserialize(&w.validator_pubkey[..])
                    .expect("len=48"),
                amount: w.amount,
            })
            .collect(),
    )
    .map_err(|_| error!(num_withdrawals, "withdrawal requests exceed spec limit"))
    .ok()?;
    let num_consolidations = v4.consolidations.len();
    let consolidations = ssz_types::VariableList::new(
        v4.consolidations
            .into_iter()
            .map(|c| lh_types::ConsolidationRequest {
                source_address: c.source_address,
                source_pubkey: lh_bls::PublicKeyBytes::deserialize(&c.source_pubkey[..])
                    .expect("len=48"),
                target_pubkey: lh_bls::PublicKeyBytes::deserialize(&c.target_pubkey[..])
                    .expect("len=48"),
            })
            .collect(),
    )
    .map_err(|_| error!(num_consolidations, "consolidations exceed spec limit"))
    .ok()?;
    Some(ExecutionRequests { deposits, withdrawals, consolidations })
}

pub fn requests_to_v4(er: &ExecutionRequests) -> ExecutionRequestsV4 {
    use alloy_eips::{
        eip6110::DepositRequest as AlloyDepositRequest,
        eip7002::WithdrawalRequest as AlloyWithdrawalRequest,
        eip7251::ConsolidationRequest as AlloyConsolidationRequest,
    };
    ExecutionRequestsV4 {
        deposits: er
            .deposits
            .iter()
            .map(|d| AlloyDepositRequest {
                pubkey: d.pubkey.serialize().into(),
                withdrawal_credentials: d.withdrawal_credentials,
                amount: d.amount,
                signature: d.signature.serialize().into(),
                index: d.index,
            })
            .collect(),
        withdrawals: er
            .withdrawals
            .iter()
            .map(|w| AlloyWithdrawalRequest {
                source_address: w.source_address,
                validator_pubkey: w.validator_pubkey.serialize().into(),
                amount: w.amount,
            })
            .collect(),
        consolidations: er
            .consolidations
            .iter()
            .map(|c| AlloyConsolidationRequest {
                source_address: c.source_address,
                source_pubkey: c.source_pubkey.serialize().into(),
                target_pubkey: c.target_pubkey.serialize().into(),
            })
            .collect(),
    }
}

impl TryFrom<SignedBidSubmissionV5> for SignedBidSubmissionFulu {
    /// Set (and logged) when `v` carries more of some list than the spec allows.
    type Error = ();

    fn try_from(v: SignedBidSubmissionV5) -> Result<SignedBidSubmissionFulu, Self::Error> {
        let m = v.message;
        let num_commitments = v.blobs_bundle.commitments.len();
        let commitments = ssz_types::VariableList::new(v.blobs_bundle.commitments)
            .map_err(|_| error!(num_commitments, "commitments exceed spec limit"))?;
        Ok(SignedBidSubmissionFulu {
            message: BidTrace {
                slot: m.slot,
                parent_hash: m.parent_hash,
                block_hash: m.block_hash,
                builder_pubkey: m.builder_pubkey,
                proposer_pubkey: m.proposer_pubkey,
                proposer_fee_recipient: m.proposer_fee_recipient,
                gas_limit: m.gas_limit,
                gas_used: m.gas_used,
                value: m.value,
            },
            execution_payload: Arc::new(payload_from_v3(v.execution_payload).ok_or(())?),
            blobs_bundle: Arc::new(BlobsBundle {
                commitments,
                proofs: v.blobs_bundle.proofs,
                blobs: v.blobs_bundle.blobs.into_iter().map(Arc::new).collect(),
            }),
            execution_requests: Arc::new(requests_from_v4(v.execution_requests).ok_or(())?),
            signature: v.signature,
        })
    }
}

impl From<SignedBidSubmissionFulu> for SignedBidSubmissionV5 {
    fn from(s: SignedBidSubmissionFulu) -> SignedBidSubmissionV5 {
        // alloy re-exports this as the same type but with a different struct name
        use alloy_rpc_types::{beacon::relay::BidTrace as AlloyBidTrace, engine::BlobsBundleV2};
        let bb = &*s.blobs_bundle;
        let m = s.message;
        SignedBidSubmissionV5 {
            message: AlloyBidTrace {
                slot: m.slot,
                parent_hash: m.parent_hash,
                block_hash: m.block_hash,
                builder_pubkey: m.builder_pubkey,
                proposer_pubkey: m.proposer_pubkey,
                proposer_fee_recipient: m.proposer_fee_recipient,
                gas_limit: m.gas_limit,
                gas_used: m.gas_used,
                value: m.value,
            },
            execution_payload: payload_to_v3(&s.execution_payload),
            blobs_bundle: BlobsBundleV2 {
                commitments: bb.commitments.iter().cloned().collect(),
                proofs: bb.proofs.clone(),
                blobs: bb.blobs.iter().map(|b| **b).collect(),
            },
            execution_requests: requests_to_v4(&s.execution_requests),
            signature: s.signature,
        }
    }
}

impl TryFrom<&SignedBidSubmissionGloas> for SignedBidSubmissionV5 {
    type Error = ssz_types::Error;

    fn try_from(s: &SignedBidSubmissionGloas) -> Result<Self, Self::Error> {
        use alloy_eips::eip4895::Withdrawal as AlloyWithdrawal;
        use alloy_rpc_types::{
            beacon::relay::BidTrace as AlloyBidTrace,
            engine::{BlobsBundleV2, ExecutionPayloadV1, ExecutionPayloadV2},
        };
        let ep = &s.execution_payload;
        let er = &s.execution_requests;
        let bb = &*s.blobs_bundle;
        let m = &s.message.trace;
        let requests = ExecutionRequests {
            deposits: ssz_types::VariableList::new(er.deposits.to_vec())?,
            withdrawals: ssz_types::VariableList::new(er.withdrawals.to_vec())?,
            consolidations: ssz_types::VariableList::new(er.consolidations.to_vec())?,
        };
        Ok(SignedBidSubmissionV5 {
            message: AlloyBidTrace {
                slot: m.slot,
                parent_hash: m.parent_hash,
                block_hash: m.block_hash,
                builder_pubkey: m.builder_pubkey,
                proposer_pubkey: m.proposer_pubkey,
                proposer_fee_recipient: m.proposer_fee_recipient,
                gas_limit: m.gas_limit,
                gas_used: m.gas_used,
                value: m.value,
            },
            execution_payload: ExecutionPayloadV3 {
                payload_inner: ExecutionPayloadV2 {
                    payload_inner: ExecutionPayloadV1 {
                        parent_hash: ep.parent_hash.0,
                        fee_recipient: ep.fee_recipient,
                        state_root: ep.state_root,
                        receipts_root: ep.receipts_root,
                        logs_bloom: alloy_primitives::Bloom::from_slice(&ep.logs_bloom),
                        prev_randao: ep.prev_randao,
                        block_number: ep.block_number,
                        gas_limit: ep.gas_limit,
                        gas_used: ep.gas_used,
                        timestamp: ep.timestamp,
                        extra_data: ep.extra_data.to_vec().into(),
                        base_fee_per_gas: ep.base_fee_per_gas,
                        block_hash: ep.block_hash.0,
                        transactions: ep.transactions.iter().map(|t| t.to_vec().into()).collect(),
                    },
                    withdrawals: ep
                        .withdrawals
                        .iter()
                        .map(|w| AlloyWithdrawal {
                            index: w.index,
                            validator_index: w.validator_index,
                            address: w.address,
                            amount: w.amount,
                        })
                        .collect(),
                },
                blob_gas_used: ep.blob_gas_used,
                excess_blob_gas: ep.excess_blob_gas,
            },
            blobs_bundle: BlobsBundleV2 {
                commitments: bb.commitments.iter().cloned().collect(),
                proofs: bb.proofs.clone(),
                blobs: bb.blobs.iter().map(|b| **b).collect(),
            },
            execution_requests: requests_to_v4(&requests),
            signature: s.signature,
        })
    }
}

impl<'de> Deserialize<'de> for SignedBidSubmissionFulu {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Raw {
            message: BidTrace,
            execution_payload: Arc<ExecutionPayload>,
            blobs_bundle: BlobsBundle,
            execution_requests: Arc<ExecutionRequests>,
            signature: BlsSignatureBytes,
        }

        let raw = Raw::deserialize(deserializer)?;
        Ok(Self {
            message: raw.message,
            execution_payload: raw.execution_payload,
            blobs_bundle: Arc::new(raw.blobs_bundle),
            execution_requests: raw.execution_requests,
            signature: raw.signature,
        })
    }
}

impl Decode for SignedBidSubmissionFulu {
    fn is_ssz_fixed_len() -> bool {
        false
    }

    fn from_ssz_bytes(bytes: &[u8]) -> Result<Self, DecodeError> {
        use ssz::SszDecoderBuilder;

        let mut builder = SszDecoderBuilder::new(bytes);
        builder.register_type::<BidTrace>()?;
        builder.register_anonymous_variable_length_item()?; // execution_payload
        builder.register_type::<BlobsBundle>()?; // blobs_bundle
        builder.register_anonymous_variable_length_item()?; // execution_requests
        builder.register_type::<BlsSignatureBytes>()?; // signature

        let mut decoder = builder.build()?;

        let message = decoder.decode_next::<BidTrace>()?;
        let execution_payload = decoder.decode_next::<Arc<ExecutionPayload>>()?;
        let blobs_bundle_v2 = decoder.decode_next::<BlobsBundle>()?;
        let execution_requests = decoder.decode_next::<Arc<ExecutionRequests>>()?;
        let signature = decoder.decode_next::<BlsSignatureBytes>()?;

        Ok(Self {
            message,
            execution_payload,
            blobs_bundle: Arc::new(blobs_bundle_v2),
            execution_requests,
            signature,
        })
    }
}

impl SignedBidSubmissionFulu {
    pub fn validate_payload_ssz_lengths(
        &self,
        max_blobs_per_block: usize,
    ) -> Result<(), BlockValidationError> {
        self.execution_payload.validate_ssz_lengths()?;
        self.blobs_bundle.validate_ssz_lengths(max_blobs_per_block)?;

        Ok(())
    }

    #[timed]
    pub fn verify_signature(&self, builder_domain: B256) -> Result<(), SigError> {
        crate::gloas::bls_verify(
            self.message.builder_pubkey.as_slice(),
            self.signature.as_slice(),
            self.message.signing_root(builder_domain),
        )
    }

    pub fn num_txs(&self) -> usize {
        self.execution_payload.transactions.len()
    }

    pub fn blobs_bundle(&self) -> Arc<BlobsBundle> {
        self.blobs_bundle.clone()
    }

    pub fn message(&self) -> &BidTrace {
        &self.message
    }

    pub fn message_mut(&mut self) -> &mut BidTrace {
        &mut self.message
    }

    pub fn execution_payload_ref(&self) -> &ExecutionPayload {
        &self.execution_payload
    }

    pub fn execution_payload_make_mut(&mut self) -> &mut ExecutionPayload {
        Arc::make_mut(&mut self.execution_payload)
    }

    pub fn execution_payload_mut(&mut self) -> &mut ExecutionPayload {
        self.execution_payload_make_mut()
    }

    pub fn payload_and_blobs(&self) -> PayloadAndBlobs {
        PayloadAndBlobs {
            execution_payload: self.execution_payload.clone(),
            blobs_bundle: self.blobs_bundle.clone(),
        }
    }

    pub fn execution_requests_ref(&self) -> &Arc<ExecutionRequests> {
        &self.execution_requests
    }
}

impl SignedBidSubmissionFulu {
    pub fn bid_trace(&self) -> &BidTrace {
        &self.message
    }

    pub fn signature(&self) -> &BlsSignatureBytes {
        &self.signature
    }

    pub fn set_signature(&mut self, signature: BlsSignatureBytes) {
        self.signature = signature;
    }

    pub fn slot(&self) -> Slot {
        self.message.slot()
    }

    pub fn parent_hash(&self) -> &B256 {
        &self.message.parent_hash
    }

    pub fn block_hash(&self) -> &B256 {
        &self.message.block_hash
    }

    pub fn builder_public_key(&self) -> &BlsPublicKeyBytes {
        &self.message.builder_pubkey
    }

    pub fn set_builder_public_key(&mut self, builder_pubkey: BlsPublicKeyBytes) {
        self.message.builder_pubkey = builder_pubkey;
    }

    pub fn proposer_public_key(&self) -> &BlsPublicKeyBytes {
        &self.message.proposer_pubkey
    }

    pub fn proposer_fee_recipient(&self) -> &Address {
        &self.message.proposer_fee_recipient
    }

    pub fn gas_limit(&self) -> u64 {
        self.message.gas_limit
    }

    pub fn gas_used(&self) -> u64 {
        self.message.gas_used
    }

    pub fn value(&self) -> &U256 {
        &self.message.value
    }

    pub fn fee_recipient(&self) -> Address {
        self.execution_payload.fee_recipient
    }

    pub fn state_root(&self) -> &B256 {
        &self.execution_payload.state_root
    }

    pub fn receipts_root(&self) -> &B256 {
        &self.execution_payload.receipts_root
    }

    pub fn logs_bloom(&self) -> &Bloom {
        &self.execution_payload.logs_bloom
    }

    pub fn prev_randao(&self) -> &B256 {
        &self.execution_payload.prev_randao
    }

    pub fn block_number(&self) -> u64 {
        self.execution_payload.block_number
    }

    pub fn timestamp(&self) -> u64 {
        self.execution_payload.timestamp
    }

    pub fn extra_data(&self) -> &ExtraData {
        &self.execution_payload.extra_data
    }

    pub fn base_fee_per_gas(&self) -> U256 {
        self.execution_payload.base_fee_per_gas
    }

    pub fn withdrawals_root(&self) -> B256 {
        self.execution_payload.withdrawals_root()
    }

    pub fn transactions_root(&self) -> B256 {
        self.execution_payload.transaction_root()
    }

    pub fn validate(&self) -> Result<(), super::BlockValidationError> {
        let bid_trace = self.bid_trace();
        let execution_payload = self.execution_payload_ref();

        if bid_trace.parent_hash != execution_payload.parent_hash {
            return Err(BlockValidationError::ParentHashMismatch {
                message: bid_trace.parent_hash,
                payload: execution_payload.parent_hash,
            });
        }

        if bid_trace.block_hash != execution_payload.block_hash {
            return Err(BlockValidationError::BlockHashMismatch {
                message: bid_trace.block_hash,
                payload: execution_payload.block_hash,
            });
        }

        if bid_trace.gas_limit != execution_payload.gas_limit {
            return Err(BlockValidationError::GasLimitMismatch {
                message: bid_trace.gas_limit,
                payload: execution_payload.gas_limit,
            });
        }

        if bid_trace.gas_used != execution_payload.gas_used {
            return Err(BlockValidationError::GasUsedMismatch {
                message: bid_trace.gas_used,
                payload: execution_payload.gas_used,
            });
        }

        if bid_trace.value == U256::ZERO {
            return Err(BlockValidationError::ZeroValueBlock);
        }

        Ok(())
    }

    pub fn fork_name(&self) -> ForkName {
        ForkName::Fulu
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Encode, Decode)]
pub struct SignedBidSubmissionWithAdjustments {
    pub message: BidTrace,
    pub execution_payload: Arc<ExecutionPayload>,
    pub blobs_bundle: Arc<BlobsBundle>,
    pub execution_requests: Arc<ExecutionRequests>,
    pub signature: BlsSignatureBytes,
    pub bid_adjustment_data: BidAdjustmentData,
}

impl SignedBidSubmissionWithAdjustments {
    pub fn split(self) -> (SignedBidSubmissionFulu, BidAdjustmentData) {
        (
            SignedBidSubmissionFulu {
                message: self.message,
                execution_payload: self.execution_payload,
                blobs_bundle: self.blobs_bundle,
                execution_requests: self.execution_requests,
                signature: self.signature,
            },
            self.bid_adjustment_data,
        )
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum SignedBidSubmission {
    Fulu(SignedBidSubmissionFulu),
    Gloas(GloasBidSubmission),
}

impl SignedBidSubmission {
    pub fn bid_trace(&self) -> &BidTrace {
        match self {
            Self::Fulu(s) => s.bid_trace(),
            Self::Gloas(s) => s.bid_trace(),
        }
    }

    pub fn block_hash(&self) -> &B256 {
        &self.bid_trace().block_hash
    }

    pub fn fork_name(&self) -> ForkName {
        match self {
            Self::Fulu(s) => s.fork_name(),
            Self::Gloas(_) => ForkName::Gloas,
        }
    }

    pub fn block_number(&self) -> u64 {
        match self {
            Self::Fulu(s) => s.block_number(),
            Self::Gloas(s) => s.block_number(),
        }
    }

    pub fn fee_recipient(&self) -> Address {
        match self {
            Self::Fulu(s) => s.fee_recipient(),
            Self::Gloas(s) => s.fee_recipient(),
        }
    }

    pub fn timestamp(&self) -> u64 {
        match self {
            Self::Fulu(s) => s.timestamp(),
            Self::Gloas(s) => s.timestamp(),
        }
    }

    pub fn prev_randao(&self) -> &B256 {
        match self {
            Self::Fulu(s) => s.prev_randao(),
            Self::Gloas(s) => s.prev_randao(),
        }
    }

    pub fn withdrawals_root(&self) -> B256 {
        match self {
            Self::Fulu(s) => s.withdrawals_root(),
            Self::Gloas(s) => s.withdrawals_root(),
        }
    }

    pub fn validate(&self) -> Result<(), BlockValidationError> {
        match self {
            Self::Fulu(s) => s.validate(),
            Self::Gloas(s) => s.validate(),
        }
    }

    pub fn verify_signature(&self, builder_domain: B256) -> Result<(), SigError> {
        match self {
            Self::Fulu(s) => s.verify_signature(builder_domain),
            Self::Gloas(s) => s.verify_signature(builder_domain),
        }
    }

    pub fn validate_lengths(&self, max_blobs_per_block: usize) -> Result<(), BlockValidationError> {
        match self {
            Self::Fulu(s) => s.validate_payload_ssz_lengths(max_blobs_per_block),
            Self::Gloas(s) => s.validate_lengths(max_blobs_per_block),
        }
    }

    pub fn num_txs(&self) -> usize {
        match self {
            Self::Fulu(s) => s.num_txs(),
            Self::Gloas(s) => s.num_txs(),
        }
    }
}

/// The fork's own submission encoding, with no union selector: the reader
/// knows the fork from elsewhere. A Gloas submission is still the bytes it
/// arrived as, so encoding it is a single copy.
impl ssz::Encode for SignedBidSubmission {
    fn is_ssz_fixed_len() -> bool {
        false
    }

    fn ssz_bytes_len(&self) -> usize {
        match self {
            Self::Fulu(s) => s.ssz_bytes_len(),
            Self::Gloas(s) => s.as_bytes().len(),
        }
    }

    fn ssz_append(&self, buf: &mut Vec<u8>) {
        match self {
            Self::Fulu(s) => s.ssz_append(buf),
            Self::Gloas(s) => buf.extend_from_slice(s.as_bytes()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Encode, Decode, TreeHash)]
pub struct GloasBidTrace {
    pub trace: BidTrace,
    pub parent_block_root: B256,
}

impl SignedRoot for GloasBidTrace {}

#[derive(Debug, Clone, Serialize, Deserialize, Encode, Decode)]
pub struct SignedBidSubmissionGloas {
    pub message: GloasBidTrace,
    pub execution_payload: Arc<ExecutionPayloadGloas>,
    pub blobs_bundle: Arc<BlobsBundle>,
    pub execution_requests: Arc<ExecutionRequestsGloas>,
    pub signature: BlsSignatureBytes,
}

/// Flat combination of [`SignedBidSubmissionWithAdjustments`] and merging data:
/// core fields ++ bid_adjustment_data ++ merging_data.
#[derive(Debug, Clone, Serialize, Deserialize, Encode, Decode)]
pub struct SignedBidSubmissionWithAdjustmentsAndMergingData {
    pub message: BidTrace,
    pub execution_payload: Arc<ExecutionPayload>,
    pub blobs_bundle: Arc<BlobsBundle>,
    pub execution_requests: Arc<ExecutionRequests>,
    pub signature: BlsSignatureBytes,
    pub bid_adjustment_data: BidAdjustmentData,
    pub merging_data: BlockMergingData,
}

impl SignedBidSubmissionWithAdjustmentsAndMergingData {
    pub fn split(self) -> (SignedBidSubmissionFulu, BidAdjustmentData, BlockMergingData) {
        (
            SignedBidSubmissionFulu {
                message: self.message,
                execution_payload: self.execution_payload,
                blobs_bundle: self.blobs_bundle,
                execution_requests: self.execution_requests,
                signature: self.signature,
            },
            self.bid_adjustment_data,
            self.merging_data,
        )
    }
}

impl TestRandom for SignedBidSubmissionWithAdjustmentsAndMergingData {
    fn random_for_test(rng: &mut impl rand::RngCore) -> Self {
        Self {
            message: BidTrace::random_for_test(rng),
            execution_payload: ExecutionPayload::random_for_test(rng).into(),
            blobs_bundle: BlobsBundle::with_capacity(0).into(),
            execution_requests: ExecutionRequests::random_for_test(rng).into(),
            signature: BlsSignatureBytes::random(),
            bid_adjustment_data: BidAdjustmentData::V1(BidAdjustmentDataV1::Original(
                BidAdjData::default(),
            )),
            merging_data: BlockMergingData::random_for_test(rng),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SubmissionVersion {
    on_receive_ns: u64,
    sequence: Option<u32>,
}

impl SubmissionVersion {
    pub fn new(on_receive_ns: u64, sequence: Option<u32>) -> Self {
        Self { on_receive_ns, sequence }
    }

    pub fn on_receive_ns(&self) -> u64 {
        self.on_receive_ns
    }
}

impl std::fmt::Debug for SubmissionVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(seq) = self.sequence {
            write!(f, "(recv_ns: {}, seq: {})", self.on_receive_ns, seq)
        } else {
            write!(f, "(recv_ns: {})", self.on_receive_ns)
        }
    }
}

impl Ord for SubmissionVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.sequence, other.sequence) {
            (Some(a), Some(b)) => a.cmp(&b),
            _ => self.on_receive_ns.cmp(&other.on_receive_ns),
        }
    }
}

impl PartialOrd for SubmissionVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, thiserror::Error, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum BlockValidationError {
    #[error("submission for wrong slot. expected: {expected}, got: {got}")]
    SubmissionForWrongSlot { expected: Slot, got: Slot },

    #[error("fee recipient mismatch. got: {got:?}, expected: {expected:?}")]
    FeeRecipientMismatch { got: Address, expected: Address },

    #[error("proposer public key mismatch. got: {got:?}, expected: {expected:?}")]
    ProposerPublicKeyMismatch { got: BlsPublicKeyBytes, expected: BlsPublicKeyBytes },

    #[error("slot mismatch. got: {got}, expected: {expected}")]
    SlotMismatch { got: u64, expected: u64 },

    #[error("block hash mismatch: message: {message:?}, payload: {payload:?}")]
    BlockHashMismatch { message: B256, payload: B256 },

    #[error("parent hash mismatch. message: {message:?}, payload: {payload:?}")]
    ParentHashMismatch { message: B256, payload: B256 },

    #[error("gas limit mismatch. message: {message:?}, payload: {payload:?}")]
    GasLimitMismatch { message: u64, payload: u64 },

    #[error("gas used mismatch. message: {message:?}, payload: {payload:?}")]
    GasUsedMismatch { message: u64, payload: u64 },

    #[error("withdrawls root mismatch. got: {got:?}, expected: {expected:?}")]
    WithdrawalsRootMismatch { got: B256, expected: B256 },

    #[error("transactions root mismatch. got: {got:?}, expected: {expected:?}")]
    TransactionsRootMismatch { got: B256, expected: B256 },

    #[error("incorrect prev_randao - got: {got:?}, expected: {expected:?}")]
    PrevRandaoMismatch { got: B256, expected: B256 },

    #[error("unknown parent hash: submission: {submission}, have: {have:?}")]
    UknnownParentHash { submission: B256, have: Vec<B256> },

    #[error("not {fork_name:?} payload")]
    InvalidPayloadType { fork_name: ForkName },

    #[error("incorrect timestamp. got: {got}, expected: {expected}")]
    IncorrectTimestamp { got: u64, expected: u64 },

    #[error("already processing newer payload for this builder")]
    AlreadyProcessingNewerPayload,

    #[error("out of sequence submission: seen: {seen:?}, this request: {this:?}")]
    OutOfSequence { seen: SubmissionVersion, this: SubmissionVersion },

    #[error("zero value block")]
    ZeroValueBlock,

    #[error("builder not in proposer's trusted list: {proposer_trusted_builders:?}")]
    BuilderNotInProposersTrustedList { proposer_trusted_builders: Vec<String> },

    #[error("cannot hydrate: missing transactions or blobs in cache")]
    CannotHydrate,

    #[error("execution payment {got} gwei above proposer's max {max}")]
    ExecutionPaymentAboveMax { got: u64, max: u64 },

    #[error("trustless bids are only supported on gloas slots (current fork: {fork_name:?})")]
    TrustlessBidUnsupportedOnFork { fork_name: ForkName },

    #[error("bid value {value} wei must be a whole number of gwei")]
    BidValueNotWholeGwei { value: U256 },

    #[error("trustless-full bids are not configured on this relay")]
    TrustlessFullNotConfigured,

    #[error("relay gloas identity is not active")]
    RelayStakeNotActive,

    #[error("bid value exceeds relay available stake ({bid_gwei} > {available_gwei} gwei)")]
    BidExceedsRelayAvailableStake { bid_gwei: u64, available_gwei: u64 },

    #[error("no gloas wallet mapped for builder")]
    NoMappedGloasWallet,

    #[error("mapped gloas wallet not active")]
    MappedGloasWalletNotActive,

    #[error("bid value exceeds spendable stake ({bid_gwei} > {available_gwei} gwei)")]
    BidExceedsSpendableStake { bid_gwei: u64, available_gwei: u64 },

    #[error("bid trace does not match the payload stored for block hash {block_hash:?}")]
    BidTraceMismatch { block_hash: B256 },

    #[error("ssz_error: {0:?}")]
    SszError(SszError),

    #[error(transparent)]
    BlobsError(BlobsError),
}

#[cfg(test)]
mod tests {
    use ssz::Encode;

    use super::*;
    use crate::test_utils::{test_encode_decode_json, test_encode_decode_ssz};

    #[test]
    // from the relay API spec, adding the blob and the proposer_pubkey field
    #[ignore = "known bug: stale fixture doesn't satisfy BlobsBundle's 256-proofs-per-blob validation, see gattaca-com/helix#485"]
    fn fulu_bid_submission() {
        let data_json = include_str!("testdata/signed-bid-submission-fulu.json");
        let s = test_encode_decode_json::<SignedBidSubmissionFulu>(data_json);
        assert_eq!(s.fork_name(), ForkName::Fulu);
    }

    #[test]
    #[ignore = "known bug: BlobsBundle::random_for_test under-generates proofs, see gattaca-com/helix#485"]
    fn fulu_bid_submission_ssz() {
        let data_ssz = SignedBidSubmissionFulu::random_for_test(&mut rand::rng()).as_ssz_bytes();
        let s = test_encode_decode_ssz::<SignedBidSubmissionFulu>(&data_ssz);
        assert_eq!(data_ssz, s.as_ssz_bytes().as_slice());
        assert_eq!(s.fork_name(), ForkName::Fulu);
    }

    #[test]
    fn with_adjustments_and_merging_data_ssz_round_trip() {
        let data_ssz =
            SignedBidSubmissionWithAdjustmentsAndMergingData::random_for_test(&mut rand::rng())
                .as_ssz_bytes();
        let s =
            test_encode_decode_ssz::<SignedBidSubmissionWithAdjustmentsAndMergingData>(&data_ssz);
        assert_eq!(data_ssz, s.as_ssz_bytes().as_slice());
    }

    #[test]
    // the combined type is a flat append: the variable-size heap ends with the
    // bid_adjustment_data bytes followed by the merging_data bytes
    fn with_adjustments_and_merging_data_flat_layout() {
        let combined =
            SignedBidSubmissionWithAdjustmentsAndMergingData::random_for_test(&mut rand::rng());
        let bytes = combined.as_ssz_bytes();

        let mut tail = combined.bid_adjustment_data.as_ssz_bytes();
        tail.extend(combined.merging_data.as_ssz_bytes());
        assert!(bytes.ends_with(&tail));
    }
}

#[cfg(test)]
mod gloas_submission_tests {
    use ssz::{Decode, Encode};
    use tree_hash::TreeHash;

    use super::*;
    use crate::{TestRandomSeed, Withdrawal, Withdrawals};

    fn decodable_gloas_submission() -> SignedBidSubmissionGloas {
        let mut execution_payload = ExecutionPayloadGloas::default();
        execution_payload.block_access_list = vec![7u8; 64].into();
        let mut execution_requests = ExecutionRequestsGloas::default();
        execution_requests.builder_deposits = vec![lh_types::BuilderDepositRequest {
            pubkey: lh_bls::PublicKeyBytes::empty(),
            withdrawal_credentials: B256::repeat_byte(0x11),
            amount: 32_000_000_000,
            signature: lh_bls::SignatureBytes::empty(),
        }]
        .into();
        execution_requests.builder_exits = vec![lh_types::BuilderExitRequest {
            source_address: alloy_primitives::Address::repeat_byte(0x22),
            pubkey: lh_bls::PublicKeyBytes::empty(),
        }]
        .into();
        SignedBidSubmissionGloas {
            message: GloasBidTrace {
                trace: BidTrace::test_random(),
                parent_block_root: B256::repeat_byte(0x33),
            },
            execution_payload: Arc::new(execution_payload),
            blobs_bundle: Default::default(),
            execution_requests: Arc::new(execution_requests),
            signature: BlsSignatureBytes::random(),
        }
    }

    #[test]
    fn a_gloas_submission_round_trips_through_ssz() {
        let submission = decodable_gloas_submission();

        let bytes = submission.as_ssz_bytes();
        let decoded = SignedBidSubmissionGloas::from_ssz_bytes(&bytes).unwrap();

        assert_eq!(decoded.message, submission.message);
        assert_eq!(decoded.execution_payload, submission.execution_payload);
        assert_eq!(decoded.execution_requests, submission.execution_requests);
        assert_eq!(bytes, decoded.as_ssz_bytes());
    }

    #[test]
    fn gloas_withdrawals_root_matches_lighthouse() {
        for count in [0, 1, 15, 16] {
            let mut submission = decodable_gloas_submission();
            let mut rng = rand::rng();
            let withdrawals: Vec<_> =
                (0..count).map(|_| Withdrawal::random_for_test(&mut rng)).collect();
            Arc::make_mut(&mut submission.execution_payload).withdrawals =
                withdrawals.clone().into();
            let decoded =
                GloasBidSubmission::from_ssz_bytes(submission.as_ssz_bytes().into()).unwrap();

            let expected = Withdrawals::new(withdrawals).unwrap().tree_hash_root();
            assert_eq!(decoded.withdrawals_root(), expected, "{count} withdrawals");
        }
    }

    #[test]
    fn the_gloas_shape_is_distinct_from_fulu() {
        assert!(
            SignedBidSubmissionFulu::from_ssz_bytes(&decodable_gloas_submission().as_ssz_bytes())
                .is_err(),
            "a Gloas submission must not decode as Fulu",
        );
        assert!(
            SignedBidSubmissionGloas::from_ssz_bytes(&{
                let mut fulu = SignedBidSubmissionFulu::test_random();
                fulu.blobs_bundle = Default::default();
                fulu.as_ssz_bytes()
            })
            .is_err(),
            "a Fulu submission must not decode as Gloas",
        );
    }
}
