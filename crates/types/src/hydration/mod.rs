use std::{hash::Hasher, sync::Arc};

use alloy_primitives::{Address, B256, U256};
use flux_profiler::timed;
use lh_types::{EthSpec, ForkName, ForkVersionDecode, MainnetEthSpec, Withdrawal};
use rustc_hash::{FxHashMap, FxHasher};
use serde::{Deserialize, Serialize};
use silver_crypto_simd::kzg::CELLS_PER_EXT_BLOB;
use ssz::{Decode, DecodeError};
use ssz_derive::{Decode, Encode};
use tracing::trace;

mod gloas;

pub use gloas::{
    DehydratedBidSubmissionGloas, DehydratedBidSubmissionGloasV1,
    DehydratedBidSubmissionGloasV1WithMergingData, DehydratedBlockAccessList,
    DehydratedExecutionPayloadGloas, bal_entry_key,
};

use crate::{
    BidTrace, Blob, BlobsBundle, BlockMergingData, BlockValidationError, BlsPublicKeyBytes,
    BlsSignatureBytes, ExecutionPayload, SignedBidSubmission, SignedBidSubmissionFulu, TestRandom,
    bid_adjustment_data::{BidAdjData, BidAdjustmentData, BidAdjustmentDataV1},
    fields::{ExecutionRequests, KzgCommitment, KzgProof, Transaction, Transactions, Withdrawals},
    withdrawals_root,
};

/// A bid submission where transactions and blobs may be replaced by hashes instead of payload
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum DehydratedBidSubmission {
    Fulu(DehydratedBidSubmissionFulu),
    #[serde(skip)]
    Gloas(DehydratedBidSubmissionGloas),
}

impl ForkVersionDecode for DehydratedBidSubmission {
    fn from_ssz_bytes_by_fork(bytes: &[u8], fork: ForkName) -> Result<Self, DecodeError> {
        match fork {
            ForkName::Base |
            ForkName::Altair |
            ForkName::Bellatrix |
            ForkName::Capella |
            ForkName::Deneb |
            ForkName::Electra |
            ForkName::Heze |
            ForkName::Gloas => Err(DecodeError::NoMatchingVariant),
            ForkName::Fulu => DehydratedBidSubmissionFuluV1::from_ssz_bytes(bytes)
                .map(|v1| DehydratedBidSubmission::Fulu(v1.into())),
        }
    }
}

pub struct HydratedData {
    pub submission: SignedBidSubmission,
    pub tx_cache_hits: usize,
    pub blob_cache_hits: usize,
    pub bal_cache_hits: usize,
    pub tx_root: Option<B256>,
}

impl DehydratedBidSubmission {
    pub fn slot(&self) -> u64 {
        self.bid_trace().slot
    }

    pub fn block_hash(&self) -> &B256 {
        &self.bid_trace().block_hash
    }

    pub fn builder_pubkey(&self) -> &BlsPublicKeyBytes {
        &self.bid_trace().builder_pubkey
    }

    pub fn fee_recipient(&self) -> Address {
        match self {
            DehydratedBidSubmission::Fulu(s) => s.execution_payload.fee_recipient,
            DehydratedBidSubmission::Gloas(s) => s.fee_recipient(),
        }
    }

    pub fn num_txs(&self) -> usize {
        match self {
            DehydratedBidSubmission::Fulu(s) => s.tx_refs.len(),
            DehydratedBidSubmission::Gloas(s) => s.num_txs(),
        }
    }

    /// `None` when the withdrawals are keyed: they are not on the wire and the
    /// hydration cache holds their root.
    pub fn withdrawal_root(&self) -> Option<B256> {
        match self {
            DehydratedBidSubmission::Fulu(s) => {
                (s.withdrawals_ref == 0).then(|| s.execution_payload.withdrawals_root())
            }
            DehydratedBidSubmission::Gloas(s) => s.withdrawal_root(),
        }
    }

    pub fn parent_hash(&self) -> &B256 {
        &self.bid_trace().parent_hash
    }

    pub fn fork_name(&self) -> lh_types::ForkName {
        match self {
            DehydratedBidSubmission::Fulu(_) => lh_types::ForkName::Fulu,
            DehydratedBidSubmission::Gloas(_) => lh_types::ForkName::Gloas,
        }
    }

    pub fn timestamp(&self) -> u64 {
        match self {
            DehydratedBidSubmission::Fulu(s) => s.execution_payload.timestamp,
            DehydratedBidSubmission::Gloas(s) => s.timestamp(),
        }
    }

    pub fn prev_randao(&self) -> &B256 {
        match self {
            DehydratedBidSubmission::Fulu(s) => &s.execution_payload.prev_randao,
            DehydratedBidSubmission::Gloas(s) => s.prev_randao(),
        }
    }

    pub fn proposer_fee_recipient(&self) -> &Address {
        &self.bid_trace().proposer_fee_recipient
    }

    pub fn block_number(&self) -> u64 {
        match self {
            DehydratedBidSubmission::Fulu(s) => s.execution_payload.block_number,
            DehydratedBidSubmission::Gloas(s) => s.block_number(),
        }
    }

    pub fn bid_trace(&self) -> &BidTrace {
        match self {
            DehydratedBidSubmission::Fulu(s) => &s.message,
            DehydratedBidSubmission::Gloas(s) => s.bid_trace(),
        }
    }

    pub fn validate(&self) -> Result<(), BlockValidationError> {
        match self {
            DehydratedBidSubmission::Fulu(s) => {
                let msg = &s.message;
                let ep = &s.execution_payload;
                if msg.parent_hash != ep.parent_hash {
                    return Err(BlockValidationError::ParentHashMismatch {
                        message: msg.parent_hash,
                        payload: ep.parent_hash,
                    });
                }
                if msg.block_hash != ep.block_hash {
                    return Err(BlockValidationError::BlockHashMismatch {
                        message: msg.block_hash,
                        payload: ep.block_hash,
                    });
                }
                if msg.gas_limit != ep.gas_limit {
                    return Err(BlockValidationError::GasLimitMismatch {
                        message: msg.gas_limit,
                        payload: ep.gas_limit,
                    });
                }
                if msg.gas_used != ep.gas_used {
                    return Err(BlockValidationError::GasUsedMismatch {
                        message: msg.gas_used,
                        payload: ep.gas_used,
                    });
                }
                if msg.value == U256::ZERO {
                    return Err(BlockValidationError::ZeroValueBlock);
                }
                Ok(())
            }
            DehydratedBidSubmission::Gloas(s) => s.validate(),
        }
    }
}

/// v1 wire shape (HTTP JSON/SSZ and unflagged TCP): a cached tx is its 8-byte
/// key inline in `transactions`, a cached blob its commitment. Converted into
/// [`DehydratedBidSubmissionFulu`] on decode.
#[derive(Debug, Clone, Serialize, Deserialize, Encode, Decode)]
#[serde(deny_unknown_fields)]
pub struct DehydratedBidSubmissionFuluV1 {
    message: BidTrace,
    execution_payload: ExecutionPayload,
    blobs_bundle: DehydratedBlobsFulu,
    execution_requests: Arc<ExecutionRequests>,
    signature: BlsSignatureBytes,
    tx_root: Option<B256>,
}

/// The relay's dehydrated submission and the v2 TCP wire shape. `transactions`
/// and `blobs_bundle.new_items` hold only what the relay has not seen;
/// `tx_refs` and `blobs_bundle.refs` give block order as 8-byte cache keys,
/// [`NEXT_FULL_ITEM`] meaning the next full entry. Field order is mirrored by
/// the builder's encoder.
#[derive(Debug, Clone, Deserialize, Encode, Decode)]
#[serde(from = "DehydratedBidSubmissionFuluV1")]
pub struct DehydratedBidSubmissionFulu {
    message: BidTrace,
    execution_payload: ExecutionPayload,
    blobs_bundle: DehydratedBlobsFuluV2,
    execution_requests: Arc<ExecutionRequests>,
    signature: BlsSignatureBytes,
    tx_root: Option<B256>,
    tx_refs: Vec<u64>,
    /// Key of the slot's withdrawals if the relay has them, else 0 and
    /// `execution_payload.withdrawals` is inline.
    withdrawals_ref: u64,
}

#[derive(Debug, Clone, Encode, Decode)]
pub struct DehydratedBlobsFuluV2 {
    refs: Vec<u64>,
    new_items: Vec<BlobItemFulu>,
}

/// Ref value for "the next full transaction / new blob".
pub const NEXT_FULL_ITEM: u64 = 0;

impl From<DehydratedBidSubmissionFuluV1> for DehydratedBidSubmissionFulu {
    /// One pass over the tx list: keys become refs, full txs move to the
    /// front. Blob refs are the commitment hashes; a v1 new blob is looked up
    /// by hash too, so `0` never appears.
    fn from(mut v1: DehydratedBidSubmissionFuluV1) -> Self {
        let txs: Vec<Transaction> = std::mem::take(&mut v1.execution_payload.transactions).into();
        let n_full = txs.iter().filter(|tx| tx.len() != std::mem::size_of::<u64>()).count();
        let mut tx_refs = Vec::with_capacity(txs.len());
        let mut full = Vec::with_capacity(n_full);
        for tx in txs {
            if tx.len() == std::mem::size_of::<u64>() {
                tx_refs.push(u64::from_le_bytes(tx.as_ref().try_into().unwrap()));
            } else {
                tx_refs.push(NEXT_FULL_ITEM);
                full.push(tx);
            }
        }
        let mut execution_payload = v1.execution_payload;
        execution_payload.transactions =
            Transactions::new(full).expect("no longer than the v1 list");
        Self {
            message: v1.message,
            execution_payload,
            blobs_bundle: DehydratedBlobsFuluV2 {
                refs: v1.blobs_bundle.commitments.iter().map(blob_cache_key).collect(),
                new_items: v1.blobs_bundle.new_items,
            },
            execution_requests: v1.execution_requests,
            signature: v1.signature,
            tx_root: v1.tx_root,
            tx_refs,
            withdrawals_ref: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Encode, Decode)]
pub struct DehydratedBidSubmissionFuluWithAdjustments {
    message: BidTrace,
    execution_payload: ExecutionPayload,
    blobs_bundle: DehydratedBlobsFulu,
    execution_requests: Arc<ExecutionRequests>,
    signature: BlsSignatureBytes,
    tx_root: Option<B256>,
    bid_adjustment_data: BidAdjustmentData,
}

impl DehydratedBidSubmissionFuluWithAdjustments {
    pub fn split(self) -> (DehydratedBidSubmission, BidAdjustmentData) {
        (
            DehydratedBidSubmission::Fulu(
                DehydratedBidSubmissionFuluV1 {
                    message: self.message,
                    execution_payload: self.execution_payload,
                    blobs_bundle: self.blobs_bundle,
                    execution_requests: self.execution_requests,
                    signature: self.signature,
                    tx_root: self.tx_root,
                }
                .into(),
            ),
            self.bid_adjustment_data,
        )
    }
}

impl ForkVersionDecode for DehydratedBidSubmissionFuluWithAdjustments {
    fn from_ssz_bytes_by_fork(bytes: &[u8], fork: ForkName) -> Result<Self, DecodeError> {
        match fork {
            ForkName::Base |
            ForkName::Altair |
            ForkName::Bellatrix |
            ForkName::Capella |
            ForkName::Deneb |
            ForkName::Heze |
            ForkName::Electra => Err(DecodeError::NoMatchingVariant),
            ForkName::Fulu | ForkName::Gloas => {
                DehydratedBidSubmissionFuluWithAdjustments::from_ssz_bytes(bytes)
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Encode, Decode)]
pub struct DehydratedBidSubmissionFuluWithMergingData {
    message: BidTrace,
    execution_payload: ExecutionPayload,
    blobs_bundle: DehydratedBlobsFulu,
    execution_requests: Arc<ExecutionRequests>,
    signature: BlsSignatureBytes,
    tx_root: Option<B256>,
    merging_data: BlockMergingData,
}

impl DehydratedBidSubmissionFuluWithMergingData {
    pub fn split(self) -> (DehydratedBidSubmission, BlockMergingData) {
        (
            DehydratedBidSubmission::Fulu(
                DehydratedBidSubmissionFuluV1 {
                    message: self.message,
                    execution_payload: self.execution_payload,
                    blobs_bundle: self.blobs_bundle,
                    execution_requests: self.execution_requests,
                    signature: self.signature,
                    tx_root: self.tx_root,
                }
                .into(),
            ),
            self.merging_data,
        )
    }
}

impl ForkVersionDecode for DehydratedBidSubmissionFuluWithMergingData {
    fn from_ssz_bytes_by_fork(bytes: &[u8], fork: ForkName) -> Result<Self, DecodeError> {
        match fork {
            ForkName::Base |
            ForkName::Altair |
            ForkName::Bellatrix |
            ForkName::Capella |
            ForkName::Deneb |
            ForkName::Heze |
            ForkName::Electra => Err(DecodeError::NoMatchingVariant),
            ForkName::Fulu | ForkName::Gloas => {
                DehydratedBidSubmissionFuluWithMergingData::from_ssz_bytes(bytes)
            }
        }
    }
}

impl TestRandom for DehydratedBidSubmissionFuluWithMergingData {
    fn random_for_test(rng: &mut impl rand::RngCore) -> Self {
        Self {
            message: BidTrace::random_for_test(rng),
            execution_payload: ExecutionPayload::random_for_test(rng),
            blobs_bundle: DehydratedBlobsFulu { commitments: vec![], new_items: vec![] },
            execution_requests: Arc::new(ExecutionRequests::random_for_test(rng)),
            signature: BlsSignatureBytes::random(),
            tx_root: None,
            merging_data: BlockMergingData::random_for_test(rng),
        }
    }
}

/// v2 TCP bodies: `[submission][adjustments?][merging?]`, the trailers present
/// per the header flags. Generic so no shape needs a struct per combination.
#[derive(Debug, Clone, Decode)]
pub struct WithAdjustments<S: ssz::Decode, A: ssz::Decode> {
    pub submission: S,
    pub adjustments: A,
}

#[derive(Debug, Clone, Decode)]
pub struct WithMergingData<S: ssz::Decode, M: ssz::Decode> {
    pub submission: S,
    pub merging_data: M,
}

#[derive(Debug, Clone, Decode)]
pub struct WithAdjustmentsAndMergingData<S: ssz::Decode, A: ssz::Decode, M: ssz::Decode> {
    pub submission: S,
    pub adjustments: A,
    pub merging_data: M,
}

impl TestRandom for DehydratedBidSubmissionFuluV1 {
    fn random_for_test(rng: &mut impl rand::RngCore) -> Self {
        Self {
            message: BidTrace::random_for_test(rng),
            execution_payload: ExecutionPayload::random_for_test(rng),
            blobs_bundle: DehydratedBlobsFulu { commitments: vec![], new_items: vec![] },
            execution_requests: Arc::new(ExecutionRequests::random_for_test(rng)),
            signature: BlsSignatureBytes::random(),
            tx_root: None,
        }
    }
}

/// Flat combination of [`DehydratedBidSubmissionFuluWithAdjustments`] and merging data:
/// core fields ++ bid_adjustment_data ++ merging_data.
#[derive(Debug, Clone, Serialize, Deserialize, Encode, Decode)]
pub struct DehydratedBidSubmissionFuluWithAdjustmentsAndMergingData {
    message: BidTrace,
    execution_payload: ExecutionPayload,
    blobs_bundle: DehydratedBlobsFulu,
    execution_requests: Arc<ExecutionRequests>,
    signature: BlsSignatureBytes,
    tx_root: Option<B256>,
    bid_adjustment_data: BidAdjustmentData,
    merging_data: BlockMergingData,
}

impl DehydratedBidSubmissionFuluWithAdjustmentsAndMergingData {
    pub fn split(self) -> (DehydratedBidSubmission, BidAdjustmentData, BlockMergingData) {
        (
            DehydratedBidSubmission::Fulu(
                DehydratedBidSubmissionFuluV1 {
                    message: self.message,
                    execution_payload: self.execution_payload,
                    blobs_bundle: self.blobs_bundle,
                    execution_requests: self.execution_requests,
                    signature: self.signature,
                    tx_root: self.tx_root,
                }
                .into(),
            ),
            self.bid_adjustment_data,
            self.merging_data,
        )
    }
}

impl ForkVersionDecode for DehydratedBidSubmissionFuluWithAdjustmentsAndMergingData {
    fn from_ssz_bytes_by_fork(bytes: &[u8], fork: ForkName) -> Result<Self, DecodeError> {
        match fork {
            ForkName::Base |
            ForkName::Altair |
            ForkName::Bellatrix |
            ForkName::Capella |
            ForkName::Deneb |
            ForkName::Gloas |
            ForkName::Heze |
            ForkName::Electra => Err(DecodeError::NoMatchingVariant),
            ForkName::Fulu => {
                DehydratedBidSubmissionFuluWithAdjustmentsAndMergingData::from_ssz_bytes(bytes)
            }
        }
    }
}

impl TestRandom for DehydratedBidSubmissionFuluWithAdjustmentsAndMergingData {
    fn random_for_test(rng: &mut impl rand::RngCore) -> Self {
        Self {
            message: BidTrace::random_for_test(rng),
            execution_payload: ExecutionPayload::random_for_test(rng),
            blobs_bundle: DehydratedBlobsFulu { commitments: vec![], new_items: vec![] },
            execution_requests: Arc::new(ExecutionRequests::random_for_test(rng)),
            signature: BlsSignatureBytes::random(),
            tx_root: None,
            bid_adjustment_data: BidAdjustmentData::V1(BidAdjustmentDataV1::Original(
                BidAdjData::default(),
            )),
            merging_data: BlockMergingData::random_for_test(rng),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Encode, Decode)]
struct DehydratedBlobsFulu {
    commitments: Vec<KzgCommitment>,
    new_items: Vec<BlobItemFulu>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Encode, Decode)]
struct BlobItemFulu {
    proof: Vec<KzgProof>,
    commitment: KzgCommitment,
    blob: Blob,
}

/// Max size of the rlp encoded tx sig (v 1 byte, s,r 32 bytes each with a leading
/// rlp length prefix)
const TX_KEY_SIZE: usize = 67;

type CachedBlob = (KzgCommitment, Vec<KzgProof>, Blob);
/// The slot's withdrawals with their tree hash root, checked pre-hydration.
type CachedWithdrawals = (Withdrawals, B256);

/// Withdrawals cache key: FxHash over each withdrawal's fields. Mirrored by
/// the builder for v2 `withdrawals_ref`.
pub fn withdrawals_key(withdrawals: &[Withdrawal]) -> u64 {
    let mut hasher = FxHasher::default();
    for w in withdrawals {
        hasher.write_u64(w.index);
        hasher.write_u64(w.validator_index);
        hasher.write(w.address.as_slice());
        hasher.write_u64(w.amount);
    }
    hasher.finish()
}

/// Blob cache key: FxHash of the 48-byte commitment. Mirrored by the builder
/// for v2 `blob_refs`.
pub fn blob_cache_key(commitment: &KzgCommitment) -> u64 {
    let mut hasher = FxHasher::default();
    hasher.write(commitment.as_slice());
    hasher.finish()
}

fn refs_resolvable(
    tx_refs: &[u64],
    full_tx_lens: impl ExactSizeIterator<Item = usize>,
    blobs_bundle: &DehydratedBlobsFuluV2,
    withdrawals_ref: u64,
    cache: &Cache,
    max_blobs_per_block: usize,
) -> bool {
    let new_items = &blobs_bundle.new_items;
    // v1 conversion keys new blobs by hash rather than `0`, so a ref may
    // point at an item in `new_items` that is not cached yet. Hydrating
    // caches new items first, so they win over a cached entry's proofs.
    let is_new = |r: u64| new_items.iter().any(|b| blob_cache_key(&b.commitment) == r);
    let has_all_cells = |proofs: &[KzgProof]| proofs.len() == CELLS_PER_EXT_BLOB;
    let next_full_refs = |refs: &[u64]| refs.iter().filter(|&&r| r == NEXT_FULL_ITEM).count();
    let n_full = full_tx_lens.len();

    tx_refs.len() <= <MainnetEthSpec as EthSpec>::max_transactions_per_payload() &&
        blobs_bundle.refs.len() <= max_blobs_per_block &&
        (withdrawals_ref == 0 || cache.withdrawals.contains_key(&withdrawals_ref)) &&
        full_tx_lens.into_iter().all(|len| len >= TX_KEY_SIZE) &&
        next_full_refs(tx_refs) <= n_full &&
        tx_refs.iter().all(|&r| r == NEXT_FULL_ITEM || cache.transactions.contains_key(&r)) &&
        new_items.iter().all(|b| has_all_cells(&b.proof)) &&
        next_full_refs(&blobs_bundle.refs) <= new_items.len() &&
        blobs_bundle.refs.iter().all(|&r| {
            r == NEXT_FULL_ITEM ||
                is_new(r) ||
                cache.blobs_fulu.get(&r).is_some_and(|(_, proofs, _)| has_all_cells(proofs))
        })
}

fn cache_new_blob(blobs: &mut FxHashMap<u64, CachedBlob>, item: BlobItemFulu) -> Option<u64> {
    if item.proof.len() != CELLS_PER_EXT_BLOB {
        return None;
    }
    let key = blob_cache_key(&item.commitment);
    blobs.insert(key, (item.commitment, item.proof, item.blob));
    Some(key)
}

fn cache_withdrawals(withdrawals: &mut FxHashMap<u64, CachedWithdrawals>, w: &Withdrawals) {
    if w.is_empty() {
        return;
    }
    withdrawals.entry(withdrawals_key(w)).or_insert_with(|| (w.clone(), withdrawals_root(w)));
}

impl DehydratedBidSubmissionFulu {
    #[timed]
    fn can_hydrate_inner(&self, cache: &Cache, max_blobs_per_block: usize) -> bool {
        self.execution_payload.validate_ssz_lengths().is_ok() &&
            refs_resolvable(
                &self.tx_refs,
                self.execution_payload.transactions.iter().map(|tx| tx.len()),
                &self.blobs_bundle,
                self.withdrawals_ref,
                cache,
                max_blobs_per_block,
            )
    }

    #[timed]
    fn hydrate_inner(
        mut self,
        cache: &mut Cache,
        max_blobs_per_block: usize,
    ) -> Result<HydratedData, HydrationError> {
        let Cache { transactions: txs, blobs_fulu: blobs, withdrawals, .. } = cache;
        // avoid short-circuiting the loop to maximize cache population
        let mut last_err = Ok(());
        let mut tx_cache_hits = 0;

        if self.withdrawals_ref != 0 {
            match withdrawals.get(&self.withdrawals_ref) {
                Some((w, _)) => self.execution_payload.withdrawals = w.clone(),
                None => {
                    last_err = Err(HydrationError::UnknownWithdrawals { key: self.withdrawals_ref })
                }
            }
        } else {
            cache_withdrawals(withdrawals, &self.execution_payload.withdrawals);
        }

        let full: Vec<Transaction> =
            std::mem::take(&mut self.execution_payload.transactions).into();
        let mut full = full.into_iter();
        let mut hydrated = Vec::with_capacity(self.tx_refs.len());
        for (index, &tx_ref) in self.tx_refs.iter().enumerate() {
            if tx_ref == NEXT_FULL_ITEM {
                let Some(tx) = full.next() else {
                    last_err = Err(HydrationError::MissingFullTx { index });
                    continue;
                };
                if tx.len() < TX_KEY_SIZE {
                    last_err = Err(HydrationError::InvalidTxLength { length: tx.len(), index });
                } else {
                    let hash = tx_cache_key(&tx);
                    txs.insert(hash, tx.clone());
                    trace!("Inserted tx into cache: index {}, hash {}", index, hash);
                }
                hydrated.push(tx);
            } else if let Some(cached_tx) = txs.get(&tx_ref) {
                tx_cache_hits += 1;
                hydrated.push(cached_tx.clone());
            } else {
                last_err = Err(HydrationError::UnknownTxHash { index, hash: tx_ref });
            }
        }
        self.execution_payload.transactions =
            Transactions::new(hydrated).map_err(|_| HydrationError::TooManyTxs)?;

        // hydrate blobs

        let mut blob_cache_hits: usize = 0;
        let new_blobs = self.blobs_bundle.new_items.len();
        let mut new_keys = Vec::with_capacity(new_blobs);
        for (index, blob_item) in self.blobs_bundle.new_items.into_iter().enumerate() {
            let proofs = blob_item.proof.len();
            match cache_new_blob(blobs, blob_item) {
                Some(key) => new_keys.push(key),
                None => last_err = Err(HydrationError::InvalidBlobProofs { index, proofs }),
            }
        }

        let num_blobs = self.blobs_bundle.refs.len();
        if num_blobs > max_blobs_per_block {
            last_err =
                Err(HydrationError::TooManyBlobs { blobs: num_blobs, max: max_blobs_per_block });
        }

        last_err?;

        let mut sidecar = BlobsBundle::with_capacity(num_blobs);
        let mut new_keys = new_keys.into_iter();
        for (index, &blob_ref) in self.blobs_bundle.refs.iter().enumerate() {
            let key = if blob_ref == NEXT_FULL_ITEM {
                new_keys.next().ok_or(HydrationError::MissingNewBlob { index })?
            } else {
                blob_ref
            };
            let Some((commitment, proofs, blob)) = blobs.get(&key) else {
                return Err(HydrationError::UnknownBlobHashFulu { key, index });
            };

            // safe because we checked the length above
            sidecar.commitments.push(*commitment).unwrap();
            for proof in proofs {
                sidecar.proofs.push(*proof);
            }
            sidecar.blobs.push(blob.clone());
            blob_cache_hits += 1;
        }

        blob_cache_hits = blob_cache_hits.saturating_sub(new_blobs);

        let submission = SignedBidSubmission::Fulu(SignedBidSubmissionFulu {
            message: self.message,
            execution_payload: Arc::new(self.execution_payload),
            blobs_bundle: Arc::new(sidecar),
            execution_requests: self.execution_requests,
            signature: self.signature,
        });

        Ok(HydratedData {
            submission,
            tx_cache_hits,
            blob_cache_hits,
            bal_cache_hits: 0,
            tx_root: self.tx_root,
        })
    }

    /// Inserts this submission's full transactions and new blobs into the
    /// cache without building the hydrated payload, so later dehydrated
    /// submissions can resolve their references even when this one is
    /// otherwise dropped.
    fn feed_inner(&self, cache: &mut Cache) {
        if self.withdrawals_ref == 0 {
            cache_withdrawals(&mut cache.withdrawals, &self.execution_payload.withdrawals);
        }
        for tx in &self.execution_payload.transactions {
            if tx.len() >= TX_KEY_SIZE {
                cache.transactions.insert(tx_cache_key(tx), tx.clone());
            }
        }
        for blob_item in &self.blobs_bundle.new_items {
            cache_new_blob(&mut cache.blobs_fulu, blob_item.clone());
        }
    }
}

struct Cache {
    transactions: FxHashMap<u64, Transaction>,
    blobs_fulu: FxHashMap<u64, CachedBlob>,
    withdrawals: FxHashMap<u64, CachedWithdrawals>,
    /// Gloas block access list entries, keyed by [`bal_entry_key`].
    bal_entries: FxHashMap<u64, Vec<u8>>,
    bal_buf: Vec<u8>,
}

impl Cache {
    fn empty() -> Self {
        Self {
            transactions: FxHashMap::default(),
            blobs_fulu: FxHashMap::default(),
            withdrawals: FxHashMap::default(),
            bal_entries: FxHashMap::default(),
            bal_buf: Vec::new(),
        }
    }

    fn new() -> Self {
        Self {
            transactions: FxHashMap::with_capacity_and_hasher(10_000, Default::default()),
            blobs_fulu: FxHashMap::with_capacity_and_hasher(1_000, Default::default()),
            withdrawals: FxHashMap::with_capacity_and_hasher(4, Default::default()),
            bal_entries: FxHashMap::with_capacity_and_hasher(4_000, Default::default()),
            bal_buf: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.transactions.clear();
        self.blobs_fulu.clear();
        self.withdrawals.clear();
        self.bal_entries.clear();
        self.bal_buf.clear();
    }
}

impl Default for Cache {
    fn default() -> Self {
        Self::new()
    }
}

/// One cache per builder pubkey
pub struct HydrationCache {
    caches: FxHashMap<BlsPublicKeyBytes, Cache>,
}

impl HydrationCache {
    pub fn new() -> Self {
        Self { caches: FxHashMap::with_capacity_and_hasher(200, Default::default()) }
    }

    pub fn can_hydrate(
        &self,
        submission: &DehydratedBidSubmission,
        max_blobs_per_block: usize,
    ) -> bool {
        let empty;
        let cache = match self.caches.get(submission.builder_pubkey()) {
            Some(cache) => cache,
            None => {
                empty = Cache::empty();
                &empty
            }
        };
        match submission {
            DehydratedBidSubmission::Fulu(s) => s.can_hydrate_inner(cache, max_blobs_per_block),
            DehydratedBidSubmission::Gloas(s) => s.can_hydrate(cache, max_blobs_per_block),
        }
    }

    /// Root of the cached withdrawals a keyed submission refers to; `None`
    /// when the list is inline (the decoder computed it) or unknown.
    pub fn cached_withdrawals_root(&self, submission: &DehydratedBidSubmission) -> Option<B256> {
        let withdrawals_ref = match submission {
            DehydratedBidSubmission::Fulu(s) => s.withdrawals_ref,
            DehydratedBidSubmission::Gloas(s) => s.withdrawals_ref(),
        };
        if withdrawals_ref == 0 {
            return None;
        }
        self.caches
            .get(submission.builder_pubkey())?
            .withdrawals
            .get(&withdrawals_ref)
            .map(|(_, root)| *root)
    }

    #[timed]
    pub fn hydrate(
        &mut self,
        submission: DehydratedBidSubmission,
        max_blobs_per_block: usize,
    ) -> Result<HydratedData, HydrationError> {
        let cache = self.caches.entry(*submission.builder_pubkey()).or_default();
        match submission {
            DehydratedBidSubmission::Fulu(s) => s.hydrate_inner(cache, max_blobs_per_block),
            DehydratedBidSubmission::Gloas(s) => s.hydrate(cache, max_blobs_per_block),
        }
    }

    /// Inserts the submission's full transactions and new blobs into the
    /// builder's cache without building the hydrated payload.
    pub fn feed(&mut self, submission: &DehydratedBidSubmission) {
        let cache = self.caches.entry(*submission.builder_pubkey()).or_default();
        match submission {
            DehydratedBidSubmission::Fulu(s) => s.feed_inner(cache),
            DehydratedBidSubmission::Gloas(s) => s.feed(cache),
        }
    }

    pub fn clear(&mut self) {
        for c in self.caches.values_mut() {
            c.clear();
        }
    }

    pub fn builder_count(&self) -> usize {
        self.caches.len()
    }

    pub fn tx_count(&self) -> usize {
        self.caches.values().map(|c| c.transactions.len()).sum()
    }

    pub fn blob_count(&self) -> usize {
        self.caches.values().map(|c| c.blobs_fulu.len()).sum()
    }
}

impl Default for HydrationCache {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, thiserror::Error, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum HydrationError {
    #[error("unknown tx: index {index}, hash {hash}")]
    UnknownTxHash { index: usize, hash: u64 },

    #[error("invalid tx bytes: length {length}, index {index}")]
    InvalidTxLength { length: usize, index: usize },

    #[error("unknown blob: key {key}, index {index}")]
    UnknownBlobHashFulu { key: u64, index: usize },

    #[error("too many blobs: blobs {blobs}, max {max}")]
    TooManyBlobs { blobs: usize, max: usize },

    #[error("tx ref {index} expects a full tx but none remain")]
    MissingFullTx { index: usize },

    #[error("blob ref {index} expects a new blob but none remain")]
    MissingNewBlob { index: usize },

    #[error("too many txs")]
    TooManyTxs,

    #[error("unknown withdrawals: key {key}")]
    UnknownWithdrawals { key: u64 },

    #[error("new blob {index} has {proofs} proofs, expected {CELLS_PER_EXT_BLOB}")]
    InvalidBlobProofs { index: usize, proofs: usize },

    #[error("unknown block access list entry: index {index}, key {key}")]
    UnknownBalEntry { index: usize, key: u64 },

    #[error("block access list ref {index} expects a full entry but none remain")]
    MissingFullBalEntry { index: usize },

    #[error("too many block access list entries: entries {entries}, max {max}")]
    TooManyBalEntries { entries: usize, max: usize },

    #[error("hydrated block access list too large: bytes {bytes}, max {max}")]
    BalTooLarge { bytes: usize, max: usize },

    #[error("hydrated submission does not decode: {0:?}")]
    Hydrated(DecodeError),
}

/// Test helpers. These live here because `DehydratedBidSubmissionFulu`'s fields are
/// private to this module, and the relay's tile tests need control over which
/// transactions a submission carries in full and which it carries by reference.
/// A transaction long enough to be keyed, rather than read as a hash reference.
pub fn full_tx_for_test(fill: u8) -> Transaction {
    Transaction(vec![fill; TX_KEY_SIZE + 5].into())
}

/// The cache key a full transaction is stored under.
pub fn tx_cache_key(tx: &Transaction) -> u64 {
    let mut hasher = FxHasher::default();
    hasher.write(&tx[tx.len() - TX_KEY_SIZE..]);
    hasher.finish()
}

/// The 8-byte stand-in a builder sends once the relay has seen the full transaction.
pub fn tx_hash_ref_for_test(key: u64) -> Transaction {
    Transaction(key.to_le_bytes().to_vec().into())
}

impl DehydratedBidSubmission {
    /// Overrides the builder, so a test can make two submissions share one.
    pub fn set_builder_pubkey_for_test(&mut self, pubkey: BlsPublicKeyBytes) {
        match self {
            DehydratedBidSubmission::Fulu(s) => s.message.builder_pubkey = pubkey,
            DehydratedBidSubmission::Gloas(s) => s.set_builder_pubkey_for_test(pubkey),
        }
    }
}

/// A dehydrated submission whose payload holds exactly `txs` and no blobs.
pub fn dehydrated_submission_with_txs_for_test(txs: Vec<Transaction>) -> DehydratedBidSubmission {
    let mut v1 = DehydratedBidSubmissionFuluV1::random_for_test(&mut rand::rng());
    v1.execution_payload.transactions = Transactions::new(txs).expect("tx list within limits");
    DehydratedBidSubmission::Fulu(v1.into())
}

#[cfg(test)]
mod tests {
    use ssz::Encode;

    use super::*;

    #[test]
    fn dehydrated_with_merging_data_ssz_round_trip() {
        let submission =
            DehydratedBidSubmissionFuluWithMergingData::random_for_test(&mut rand::rng());

        let bytes = submission.as_ssz_bytes();
        let decoded = DehydratedBidSubmissionFuluWithMergingData::from_ssz_bytes(&bytes)
            .expect("SSZ decode should succeed");

        assert_eq!(submission.merging_data, decoded.merging_data);
        assert_eq!(submission.message, decoded.message);
    }

    #[test]
    fn dehydrated_with_merging_data_split_preserves_merge_orders() {
        let submission =
            DehydratedBidSubmissionFuluWithMergingData::random_for_test(&mut rand::rng());
        let expected_merging_data = submission.merging_data.clone();

        let (dehydrated, split_merging_data) = submission.split();

        assert_eq!(split_merging_data, expected_merging_data);
        assert!(matches!(dehydrated, DehydratedBidSubmission::Fulu(_)));
    }

    #[test]
    fn dehydrated_with_merging_data_decodes_under_gloas_fork() {
        let submission =
            DehydratedBidSubmissionFuluWithMergingData::random_for_test(&mut rand::rng());
        let bytes = submission.as_ssz_bytes();

        let decoded = DehydratedBidSubmissionFuluWithMergingData::from_ssz_bytes_by_fork(
            &bytes,
            ForkName::Gloas,
        )
        .expect("Gloas should decode via the same shape as Fulu");

        assert_eq!(decoded.message, submission.message);
        assert_eq!(decoded.merging_data, submission.merging_data);
    }

    /// The block-merging tile hydrates without `can_hydrate`, and every reader slices a cached
    /// blob's proofs as one full cell set, so a short list must never reach the cache.
    #[test]
    fn a_new_blob_without_a_full_cell_set_is_refused_and_not_cached() {
        let mut v1 = DehydratedBidSubmissionFuluV1::random_for_test(&mut rand::rng());
        v1.execution_payload.transactions = Transactions::new(vec![]).unwrap();
        let commitment = KzgCommitment::repeat_byte(5);
        v1.blobs_bundle = DehydratedBlobsFulu {
            commitments: vec![commitment],
            new_items: vec![BlobItemFulu {
                proof: vec![KzgProof::repeat_byte(6); CELLS_PER_EXT_BLOB - 1],
                commitment,
                blob: Blob::default(),
            }],
        };
        let pubkey = v1.message.builder_pubkey;
        let submission = DehydratedBidSubmission::Fulu(v1.into());

        let mut fed = HydrationCache::new();
        fed.feed(&submission);
        let mut hydrated = HydrationCache::new();
        let result = hydrated.hydrate(submission, 9);

        assert!(matches!(
            result,
            Err(HydrationError::InvalidBlobProofs { index: 0, proofs }) if proofs == CELLS_PER_EXT_BLOB - 1
        ));
        assert!(fed.caches[&pubkey].blobs_fulu.is_empty());
        assert!(hydrated.caches[&pubkey].blobs_fulu.is_empty());
    }

    /// Rejected submissions only feed the cache, so feeding must leave it
    /// as hydrating would for whatever later submissions reference.
    #[test]
    fn feed_caches_what_hydrate_caches() {
        let mut v1 = DehydratedBidSubmissionFuluV1::random_for_test(&mut rand::rng());
        v1.execution_payload.transactions =
            Transactions::new(vec![full_tx_for_test(1), full_tx_for_test(2)]).unwrap();
        v1.execution_payload.withdrawals = Withdrawals::new(vec![Withdrawal {
            index: 1,
            validator_index: 2,
            address: Address::repeat_byte(3),
            amount: 4,
        }])
        .unwrap();
        let commitment = KzgCommitment::repeat_byte(5);
        v1.blobs_bundle = DehydratedBlobsFulu {
            commitments: vec![commitment],
            new_items: vec![BlobItemFulu {
                proof: vec![KzgProof::repeat_byte(6); CELLS_PER_EXT_BLOB],
                commitment,
                blob: Blob::default(),
            }],
        };
        let pubkey = v1.message.builder_pubkey;
        let submission = DehydratedBidSubmission::Fulu(v1.into());

        let mut fed = HydrationCache::new();
        fed.feed(&submission);
        let mut hydrated = HydrationCache::new();
        hydrated.hydrate(submission, 9).expect("self-contained submission hydrates");

        let (fed, hydrated) = (&fed.caches[&pubkey], &hydrated.caches[&pubkey]);
        assert_eq!(fed.transactions.len(), 2);
        assert_eq!(fed.blobs_fulu.len(), 1);
        assert_eq!(fed.withdrawals.len(), 1);
        assert_eq!(fed.transactions, hydrated.transactions);
        assert_eq!(fed.blobs_fulu, hydrated.blobs_fulu);
        assert_eq!(fed.withdrawals, hydrated.withdrawals);
    }
}
