use std::hash::Hasher;

use alloy_primitives::{Address, B256, U256};
use alloy_rlp::Header;
use bytes::Bytes;
use lh_types::{ForkName, ForkVersionDecode};
use rustc_hash::FxHasher;
use serde::{Deserialize, Serialize};
use silver_ssz::ssz_view::{ExecutionPayloadView, MAX_PAYLOAD_SIZE};
use ssz::{Decode, DecodeError, Encode};
use ssz_derive::{Decode, Encode};

use super::{
    Cache, DehydratedBidSubmission, DehydratedBlobsFulu, DehydratedBlobsFuluV2, HydratedData,
    HydrationError, NEXT_FULL_ITEM, TX_KEY_SIZE, blob_cache_key, cache_new_blob, cache_withdrawals,
    refs_resolvable, tx_cache_key,
};
use crate::{
    BidTrace, BlockMergingData, BlockValidationError, BlsPublicKeyBytes, BlsSignatureBytes,
    ExecutionRequestsGloas, GloasBidSubmission, GloasBidTrace, SignedBidSubmission, Transaction,
    Withdrawals,
    fields::{BlockAccessListBytes, Bloom, ExtraData, Transactions},
    gloas::{
        SUBMISSION_FIXED, byte_list_layout_ok, payload_layout_ok, transaction_slices, u32_at,
        validate_gloas_payload, withdrawals_root_of_bytes,
    },
};

const TRANSACTIONS_OFFSET_AT: usize = 504;
const WITHDRAWALS_OFFSET_AT: usize = 508;
const BLOCK_ACCESS_LIST_OFFSET_AT: usize = 528;
const MAX_RLP_LIST_HEADER: usize = 9;
const MAX_BAL_REFS: usize = 1 << 17;
const MAX_BAL_BYTES: usize = MAX_PAYLOAD_SIZE;

#[derive(Debug, Clone, Deserialize)]
#[serde(from = "DehydratedBidSubmissionGloasV1")]
pub struct DehydratedBidSubmissionGloas(Parts);

#[derive(Debug, Clone, Decode)]
#[cfg_attr(test, derive(Encode))]
struct Parts {
    message: GloasBidTrace,
    execution_payload: Vec<u8>,
    blobs_bundle: DehydratedBlobsFuluV2,
    execution_requests: Vec<u8>,
    signature: BlsSignatureBytes,
    tx_refs: Vec<u64>,
    withdrawals_ref: u64,
}

#[derive(Decode)]
struct V1SszParts {
    message: GloasBidTrace,
    execution_payload: Vec<u8>,
    blobs_bundle: DehydratedBlobsFulu,
    execution_requests: Vec<u8>,
    signature: BlsSignatureBytes,
}

/// Dehydrated EIP-7928 block access list carried in place of
/// `execution_payload.block_access_list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Encode, Decode)]
#[serde(deny_unknown_fields)]
pub struct DehydratedBlockAccessList {
    /// Block order of the RLP `AccountChanges` items: [`bal_entry_key`] of a
    /// cached entry, or [`NEXT_FULL_ITEM`] (`0`) for the next entry in
    /// `new_items`.
    pub refs: Vec<u64>,
    /// Unseen raw RLP `AccountChanges` items, in block order.
    pub new_items: Vec<BlockAccessListBytes>,
}

/// Gloas `ExecutionPayload` with `block_access_list` replaced by
/// [`DehydratedBlockAccessList`]. Shares the exact 540-byte fixed layout of
/// consensus `ExecutionPayloadGloas`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Encode, Decode)]
#[serde(deny_unknown_fields)]
pub struct DehydratedExecutionPayloadGloas {
    pub parent_hash: B256,
    pub fee_recipient: Address,
    pub state_root: B256,
    pub receipts_root: B256,
    pub logs_bloom: Bloom,
    pub prev_randao: B256,
    #[serde(with = "serde_utils::quoted_u64")]
    pub block_number: u64,
    #[serde(with = "serde_utils::quoted_u64")]
    pub gas_limit: u64,
    #[serde(with = "serde_utils::quoted_u64")]
    pub gas_used: u64,
    #[serde(with = "serde_utils::quoted_u64")]
    pub timestamp: u64,
    pub extra_data: ExtraData,
    #[serde(with = "serde_utils::quoted_u256")]
    pub base_fee_per_gas: U256,
    pub block_hash: B256,
    pub transactions: Transactions,
    pub withdrawals: Withdrawals,
    #[serde(with = "serde_utils::quoted_u64")]
    pub blob_gas_used: u64,
    #[serde(with = "serde_utils::quoted_u64")]
    pub excess_blob_gas: u64,
    pub block_access_list: DehydratedBlockAccessList,
    #[serde(with = "serde_utils::quoted_u64")]
    pub slot_number: u64,
}

/// Access list entry cache key: FxHash of the entry's RLP bytes. Mirrored by
/// the builder for `DehydratedBlockAccessList.refs`.
pub fn bal_entry_key(entry: &[u8]) -> u64 {
    let mut hasher = FxHasher::default();
    hasher.write(entry);
    hasher.finish()
}

/// Zero-copy view over an SSZ-encoded [`DehydratedBlockAccessList`].
struct DehydratedBalView<'a>(&'a [u8]);

impl<'a> DehydratedBalView<'a> {
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        if bytes.len() < 8 {
            return None;
        }
        let refs_offset = u32_at(bytes, 0);
        let new_items_offset = u32_at(bytes, 4);
        if refs_offset != 8 ||
            new_items_offset < 8 ||
            new_items_offset > bytes.len() ||
            !(new_items_offset - 8).is_multiple_of(size_of::<u64>()) ||
            (new_items_offset - 8) / size_of::<u64>() > MAX_BAL_REFS ||
            !byte_list_layout_ok(&bytes[new_items_offset..], MAX_BAL_REFS, MAX_BAL_BYTES)
        {
            return None;
        }
        Some(Self(bytes))
    }

    fn new_items_offset(&self) -> usize {
        u32_at(self.0, 4)
    }

    fn refs(&self) -> impl ExactSizeIterator<Item = u64> + '_ {
        self.0[8..self.new_items_offset()]
            .chunks_exact(size_of::<u64>())
            .map(|chunk| u64::from_le_bytes(chunk.try_into().expect("8 bytes")))
    }

    fn new_items(&self) -> impl ExactSizeIterator<Item = &'a [u8]> {
        transaction_slices(&self.0[self.new_items_offset()..])
    }
}

fn assemble_payload(head: &[u8], tx_list: &[u8], withdrawals: &[u8], bal: &[u8]) -> Vec<u8> {
    let mut payload =
        Vec::with_capacity(head.len() + tx_list.len() + withdrawals.len() + bal.len());
    payload.extend_from_slice(head);
    let transactions_offset = payload.len() as u32;
    payload.extend_from_slice(tx_list);
    let withdrawals_offset = payload.len() as u32;
    payload.extend_from_slice(withdrawals);
    let block_access_list_offset = payload.len() as u32;
    payload.extend_from_slice(bal);
    for (at, offset) in [
        (TRANSACTIONS_OFFSET_AT, transactions_offset),
        (WITHDRAWALS_OFFSET_AT, withdrawals_offset),
        (BLOCK_ACCESS_LIST_OFFSET_AT, block_access_list_offset),
    ] {
        payload[at..at + 4].copy_from_slice(&offset.to_le_bytes());
    }
    payload
}

/// v1 wire shape (HTTP JSON/SSZ): a cached tx is its 8-byte key inline in
/// `transactions`, a cached blob its commitment, and `block_access_list` is a
/// [`DehydratedBlockAccessList`]; withdrawals are inline. Converted into
/// [`DehydratedBidSubmissionGloas`] on decode.
#[derive(Debug, Clone, Serialize, Deserialize, Encode, Decode)]
#[serde(deny_unknown_fields)]
pub struct DehydratedBidSubmissionGloasV1 {
    message: GloasBidTrace,
    execution_payload: DehydratedExecutionPayloadGloas,
    blobs_bundle: DehydratedBlobsFulu,
    execution_requests: ExecutionRequestsGloas,
    signature: BlsSignatureBytes,
}

impl ForkVersionDecode for DehydratedBidSubmissionGloasV1 {
    fn from_ssz_bytes_by_fork(bytes: &[u8], fork: ForkName) -> Result<Self, DecodeError> {
        match fork {
            ForkName::Gloas => Self::from_ssz_bytes(bytes),
            _ => Err(DecodeError::NoMatchingVariant),
        }
    }
}

impl ForkVersionDecode for DehydratedBidSubmissionGloas {
    fn from_ssz_bytes_by_fork(bytes: &[u8], fork: ForkName) -> Result<Self, DecodeError> {
        match fork {
            ForkName::Gloas => {
                let v1 = V1SszParts::from_ssz_bytes(bytes)?;
                if !payload_layout_ok(&v1.execution_payload) {
                    return Err(DecodeError::BytesInvalid("execution payload layout".to_string()));
                }
                let bal_offset =
                    ExecutionPayloadView::block_access_list_offset(&v1.execution_payload) as usize;
                if DehydratedBalView::parse(&v1.execution_payload[bal_offset..]).is_none() {
                    return Err(DecodeError::BytesInvalid(
                        "dehydrated block access list layout".to_string(),
                    ));
                }
                Ok(Self::from_v1_bytes(
                    v1.message,
                    &v1.execution_payload,
                    v1.blobs_bundle,
                    v1.execution_requests,
                    v1.signature,
                ))
            }
            _ => Err(DecodeError::NoMatchingVariant),
        }
    }
}

impl From<DehydratedBidSubmissionGloasV1> for DehydratedBidSubmissionGloas {
    fn from(v1: DehydratedBidSubmissionGloasV1) -> Self {
        let payload = v1.execution_payload.as_ssz_bytes();
        Self::from_v1_bytes(
            v1.message,
            &payload,
            v1.blobs_bundle,
            v1.execution_requests.as_ssz_bytes(),
            v1.signature,
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Encode, Decode)]
pub struct DehydratedBidSubmissionGloasV1WithMergingData {
    message: GloasBidTrace,
    execution_payload: DehydratedExecutionPayloadGloas,
    blobs_bundle: DehydratedBlobsFulu,
    execution_requests: ExecutionRequestsGloas,
    signature: BlsSignatureBytes,
    merging_data: BlockMergingData,
}

impl DehydratedBidSubmissionGloasV1WithMergingData {
    pub fn split(self) -> (DehydratedBidSubmission, BlockMergingData) {
        let v1 = DehydratedBidSubmissionGloasV1 {
            message: self.message,
            execution_payload: self.execution_payload,
            blobs_bundle: self.blobs_bundle,
            execution_requests: self.execution_requests,
            signature: self.signature,
        };
        (DehydratedBidSubmission::Gloas(v1.into()), self.merging_data)
    }
}

impl ForkVersionDecode for DehydratedBidSubmissionGloasV1WithMergingData {
    fn from_ssz_bytes_by_fork(bytes: &[u8], fork: ForkName) -> Result<Self, DecodeError> {
        match fork {
            ForkName::Gloas => Self::from_ssz_bytes(bytes),
            _ => Err(DecodeError::NoMatchingVariant),
        }
    }
}

impl Decode for DehydratedBidSubmissionGloas {
    fn is_ssz_fixed_len() -> bool {
        false
    }

    fn from_ssz_bytes(bytes: &[u8]) -> Result<Self, DecodeError> {
        let parts = Parts::from_ssz_bytes(bytes)?;
        if !payload_layout_ok(&parts.execution_payload) {
            return Err(DecodeError::BytesInvalid("execution payload layout".to_string()));
        }
        let bal_offset =
            ExecutionPayloadView::block_access_list_offset(&parts.execution_payload) as usize;
        if DehydratedBalView::parse(&parts.execution_payload[bal_offset..]).is_none() {
            return Err(DecodeError::BytesInvalid(
                "dehydrated block access list layout".to_string(),
            ));
        }
        Ok(Self(parts))
    }
}

impl DehydratedBidSubmissionGloas {
    fn from_v1_bytes(
        message: GloasBidTrace,
        payload: &[u8],
        blobs_bundle: DehydratedBlobsFulu,
        execution_requests: Vec<u8>,
        signature: BlsSignatureBytes,
    ) -> Self {
        let transactions_offset = ExecutionPayloadView::transactions_offset(payload) as usize;
        let withdrawals_offset = ExecutionPayloadView::withdrawals_offset(payload) as usize;
        let bal_offset = ExecutionPayloadView::block_access_list_offset(payload) as usize;
        let transactions = ExecutionPayloadView::transactions(payload);
        let table =
            4 * transaction_slices(transactions).filter(|tx| tx.len() != size_of::<u64>()).count();
        let txs = transaction_slices(transactions);
        let mut tx_refs = Vec::with_capacity(txs.len());
        let mut tx_list = Vec::with_capacity(table);
        let mut tx_body = Vec::new();
        for tx in txs {
            match <[u8; 8]>::try_from(tx) {
                Ok(key) => tx_refs.push(u64::from_le_bytes(key)),
                Err(_) => {
                    tx_refs.push(NEXT_FULL_ITEM);
                    tx_list.extend_from_slice(&((table + tx_body.len()) as u32).to_le_bytes());
                    tx_body.extend_from_slice(tx);
                }
            }
        }
        tx_list.extend_from_slice(&tx_body);
        Self(Parts {
            message,
            execution_payload: assemble_payload(
                &payload[..transactions_offset],
                &tx_list,
                &payload[withdrawals_offset..bal_offset],
                &payload[bal_offset..],
            ),
            blobs_bundle: DehydratedBlobsFuluV2 {
                refs: blobs_bundle.commitments.iter().map(blob_cache_key).collect(),
                new_items: blobs_bundle.new_items,
            },
            execution_requests,
            signature,
            tx_refs,
            withdrawals_ref: 0,
        })
    }

    fn payload(&self) -> &[u8] {
        &self.0.execution_payload
    }

    pub fn bid_trace(&self) -> &BidTrace {
        &self.0.message.trace
    }

    pub fn parent_block_root(&self) -> B256 {
        self.0.message.parent_block_root
    }

    pub fn fee_recipient(&self) -> Address {
        Address::from(*ExecutionPayloadView::fee_recipient(self.payload()))
    }

    pub fn timestamp(&self) -> u64 {
        ExecutionPayloadView::timestamp(self.payload())
    }

    pub fn block_number(&self) -> u64 {
        ExecutionPayloadView::block_number(self.payload())
    }

    pub fn prev_randao(&self) -> &B256 {
        <&B256>::from(ExecutionPayloadView::prev_randao(self.payload()))
    }

    pub fn num_txs(&self) -> usize {
        self.0.tx_refs.len()
    }

    pub fn withdrawals_ref(&self) -> u64 {
        self.0.withdrawals_ref
    }

    pub fn withdrawal_root(&self) -> Option<B256> {
        (self.0.withdrawals_ref == 0).then(|| withdrawals_root_of_bytes(self.withdrawals()))
    }

    pub fn validate(&self) -> Result<(), BlockValidationError> {
        validate_gloas_payload(self.bid_trace(), self.payload())
    }

    pub fn set_builder_pubkey_for_test(&mut self, pubkey: BlsPublicKeyBytes) {
        self.0.message.trace.builder_pubkey = pubkey;
    }

    fn withdrawals(&self) -> &[u8] {
        let payload = self.payload();
        &payload[ExecutionPayloadView::withdrawals_offset(payload) as usize..
            ExecutionPayloadView::block_access_list_offset(payload) as usize]
    }

    fn full_txs(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        transaction_slices(ExecutionPayloadView::transactions(self.payload()))
    }

    fn block_access_list(&self) -> DehydratedBalView<'_> {
        let payload = self.payload();
        DehydratedBalView(
            &payload[ExecutionPayloadView::block_access_list_offset(payload) as usize..],
        )
    }

    pub(super) fn can_hydrate(&self, cache: &Cache, max_blobs_per_block: usize) -> bool {
        if !refs_resolvable(
            &self.0.tx_refs,
            self.full_txs().map(|tx| tx.len()),
            &self.0.blobs_bundle,
            self.0.withdrawals_ref,
            cache,
            max_blobs_per_block,
        ) {
            return false;
        }
        let bal = self.block_access_list();
        if bal.refs().len() > MAX_BAL_REFS {
            return false;
        }
        let mut new_items = bal.new_items();
        let mut bal_bytes = 0usize;
        for r in bal.refs() {
            let entry_len = if r == NEXT_FULL_ITEM {
                let Some(entry) = new_items.next() else {
                    return false;
                };
                entry.len()
            } else {
                let Some(entry) = cache.bal_entries.get(&r) else {
                    return false;
                };
                entry.len()
            };
            let Some(next) = bal_bytes.checked_add(entry_len) else {
                return false;
            };
            if next > MAX_BAL_BYTES {
                return false;
            }
            bal_bytes = next;
        }
        true
    }

    pub(super) fn feed(&self, cache: &mut Cache) {
        for entry in self.block_access_list().new_items() {
            if entry.len() <= MAX_BAL_BYTES {
                let key = bal_entry_key(entry);
                if key != NEXT_FULL_ITEM {
                    cache.bal_entries.insert(key, entry.to_vec());
                }
            }
        }
        if self.0.withdrawals_ref == 0 &&
            let Ok(withdrawals) = Withdrawals::from_ssz_bytes(self.withdrawals())
        {
            cache_withdrawals(&mut cache.withdrawals, &withdrawals);
        }
        for tx in self.full_txs() {
            if tx.len() >= TX_KEY_SIZE {
                let tx = Transaction(Bytes::copy_from_slice(tx).into());
                cache.transactions.insert(tx_cache_key(&tx), tx);
            }
        }
        for item in &self.0.blobs_bundle.new_items {
            cache_new_blob(&mut cache.blobs_fulu, item.clone());
        }
    }

    pub(super) fn hydrate(
        self,
        cache: &mut Cache,
        max_blobs_per_block: usize,
    ) -> Result<HydratedData, HydrationError> {
        let Parts {
            message,
            execution_payload,
            blobs_bundle,
            execution_requests,
            signature,
            tx_refs,
            withdrawals_ref,
        } = self.0;
        let dehydrated = execution_payload.as_slice();
        let withdrawals_offset = ExecutionPayloadView::withdrawals_offset(dehydrated) as usize;
        let block_access_list_offset =
            ExecutionPayloadView::block_access_list_offset(dehydrated) as usize;
        let mut last_err = Ok(());

        let withdrawals = if withdrawals_ref != 0 {
            match cache.withdrawals.get(&withdrawals_ref) {
                Some((withdrawals, _)) => withdrawals.as_ssz_bytes(),
                None => {
                    last_err = Err(HydrationError::UnknownWithdrawals { key: withdrawals_ref });
                    Vec::new()
                }
            }
        } else {
            let inline = &dehydrated[withdrawals_offset..block_access_list_offset];
            if let Ok(withdrawals) = Withdrawals::from_ssz_bytes(inline) {
                cache_withdrawals(&mut cache.withdrawals, &withdrawals);
            }
            inline.to_vec()
        };

        let mut full = transaction_slices(ExecutionPayloadView::transactions(dehydrated));
        let table = 4 * tx_refs.len();
        let mut tx_list = Vec::with_capacity(table);
        let mut tx_body = Vec::new();
        let mut tx_cache_hits = 0;
        for (index, &tx_ref) in tx_refs.iter().enumerate() {
            let tx: &[u8] = if tx_ref == NEXT_FULL_ITEM {
                let Some(tx) = full.next() else {
                    last_err = Err(HydrationError::MissingFullTx { index });
                    continue;
                };
                if tx.len() < TX_KEY_SIZE {
                    last_err = Err(HydrationError::InvalidTxLength { length: tx.len(), index });
                } else {
                    let cached = Transaction(Bytes::copy_from_slice(tx).into());
                    cache.transactions.insert(tx_cache_key(&cached), cached);
                }
                tx
            } else if let Some(cached) = cache.transactions.get(&tx_ref) {
                tx_cache_hits += 1;
                cached
            } else {
                last_err = Err(HydrationError::UnknownTxHash { index, hash: tx_ref });
                continue;
            };
            tx_list.extend_from_slice(&((table + tx_body.len()) as u32).to_le_bytes());
            tx_body.extend_from_slice(tx);
        }
        tx_list.extend_from_slice(&tx_body);

        let bal = DehydratedBalView(&dehydrated[block_access_list_offset..]);
        let num_bal_refs = bal.refs().len();
        if num_bal_refs > MAX_BAL_REFS {
            return Err(HydrationError::TooManyBalEntries {
                entries: num_bal_refs,
                max: MAX_BAL_REFS,
            });
        }
        let mut new_bal_items = bal.new_items();
        cache.bal_buf.clear();
        cache.bal_buf.resize(MAX_RLP_LIST_HEADER, 0);
        let mut bal_bytes = 0usize;
        let mut bal_cache_hits = 0;
        for (index, bal_ref) in bal.refs().enumerate() {
            let entry: &[u8] = if bal_ref == NEXT_FULL_ITEM {
                let Some(entry) = new_bal_items.next() else {
                    last_err = Err(HydrationError::MissingFullBalEntry { index });
                    continue;
                };
                if entry.len() <= MAX_BAL_BYTES {
                    let key = bal_entry_key(entry);
                    if key != NEXT_FULL_ITEM {
                        cache.bal_entries.insert(key, entry.to_vec());
                    }
                }
                entry
            } else if let Some(cached) = cache.bal_entries.get(&bal_ref) {
                bal_cache_hits += 1;
                cached
            } else {
                last_err = Err(HydrationError::UnknownBalEntry { index, key: bal_ref });
                continue;
            };
            let Some(next) = bal_bytes.checked_add(entry.len()) else {
                return Err(HydrationError::BalTooLarge { bytes: usize::MAX, max: MAX_BAL_BYTES });
            };
            if next > MAX_BAL_BYTES {
                return Err(HydrationError::BalTooLarge { bytes: next, max: MAX_BAL_BYTES });
            }
            bal_bytes = next;
            cache.bal_buf.extend_from_slice(entry);
        }
        let bal_header =
            Header { list: true, payload_length: cache.bal_buf.len() - MAX_RLP_LIST_HEADER };
        let bal_start = MAX_RLP_LIST_HEADER - bal_header.length();
        bal_header.encode(&mut &mut cache.bal_buf[bal_start..MAX_RLP_LIST_HEADER]);
        let block_access_list = &cache.bal_buf[bal_start..];

        let mut new_keys = Vec::with_capacity(blobs_bundle.new_items.len());
        for (index, item) in blobs_bundle.new_items.into_iter().enumerate() {
            let proofs = item.proof.len();
            match cache_new_blob(&mut cache.blobs_fulu, item) {
                Some(key) => new_keys.push(key),
                None => last_err = Err(HydrationError::InvalidBlobProofs { index, proofs }),
            }
        }
        let num_blobs = blobs_bundle.refs.len();
        if num_blobs > max_blobs_per_block {
            last_err =
                Err(HydrationError::TooManyBlobs { blobs: num_blobs, max: max_blobs_per_block });
        }
        last_err?;

        let mut commitments = Vec::with_capacity(num_blobs * 48);
        let mut proofs = Vec::new();
        let mut blobs = Vec::new();
        let mut new_keys = new_keys.into_iter();
        let mut blob_cache_hits = 0;
        for (index, &blob_ref) in blobs_bundle.refs.iter().enumerate() {
            let key = if blob_ref == NEXT_FULL_ITEM {
                new_keys.next().ok_or(HydrationError::MissingNewBlob { index })?
            } else {
                blob_cache_hits += 1;
                blob_ref
            };
            let Some((commitment, cell_proofs, blob)) = cache.blobs_fulu.get(&key) else {
                return Err(HydrationError::UnknownBlobHashFulu { key, index });
            };
            commitments.extend_from_slice(commitment.as_slice());
            for proof in cell_proofs {
                proofs.extend_from_slice(proof.as_slice());
            }
            blobs.extend_from_slice(blob.as_slice());
        }
        let proofs_offset = 12 + commitments.len();
        let blobs_offset = proofs_offset + proofs.len();
        let mut bundle = Vec::with_capacity(blobs_offset + blobs.len());
        bundle.extend_from_slice(&12u32.to_le_bytes());
        bundle.extend_from_slice(&(proofs_offset as u32).to_le_bytes());
        bundle.extend_from_slice(&(blobs_offset as u32).to_le_bytes());
        bundle.extend_from_slice(&commitments);
        bundle.extend_from_slice(&proofs);
        bundle.extend_from_slice(&blobs);

        let payload = assemble_payload(
            &dehydrated[..ExecutionPayloadView::transactions_offset(dehydrated) as usize],
            &tx_list,
            &withdrawals,
            block_access_list,
        );

        let blobs_offset = SUBMISSION_FIXED + payload.len();
        let requests_offset = blobs_offset + bundle.len();
        let mut submission = Vec::with_capacity(requests_offset + execution_requests.len());
        message.ssz_append(&mut submission);
        submission.extend_from_slice(&(SUBMISSION_FIXED as u32).to_le_bytes());
        submission.extend_from_slice(&(blobs_offset as u32).to_le_bytes());
        submission.extend_from_slice(&(requests_offset as u32).to_le_bytes());
        submission.extend_from_slice(signature.as_slice());
        submission.extend_from_slice(&payload);
        submission.extend_from_slice(&bundle);
        submission.extend_from_slice(&execution_requests);
        let submission = GloasBidSubmission::from_ssz_bytes(Bytes::from(submission))
            .map_err(HydrationError::Hydrated)?;

        Ok(HydratedData {
            submission: SignedBidSubmission::Gloas(submission),
            tx_cache_hits,
            blob_cache_hits,
            bal_cache_hits,
            tx_root: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TestRandom, hydration::HydrationCache};

    fn rlp_item(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        Header { list: false, payload_length: payload.len() }.encode(&mut out);
        out.extend_from_slice(payload);
        out
    }

    fn rlp_list(items: &[&[u8]]) -> Vec<u8> {
        let body_len: usize = items.iter().map(|i| i.len()).sum();
        let mut out = Vec::with_capacity(body_len + 9);
        Header { list: true, payload_length: body_len }.encode(&mut out);
        for item in items {
            out.extend_from_slice(item);
        }
        out
    }

    fn sample_v1(bal: DehydratedBlockAccessList) -> DehydratedBidSubmissionGloasV1 {
        let mut rng = rand::rng();
        let mut trace = BidTrace::random_for_test(&mut rng);
        trace.slot = 4242;
        let (slot, parent_hash, block_hash, gas_limit, gas_used) =
            (trace.slot, trace.parent_hash, trace.block_hash, trace.gas_limit, trace.gas_used);
        DehydratedBidSubmissionGloasV1 {
            message: GloasBidTrace { trace, parent_block_root: B256::repeat_byte(0xaa) },
            execution_payload: DehydratedExecutionPayloadGloas {
                parent_hash,
                fee_recipient: Address::repeat_byte(2),
                state_root: B256::repeat_byte(3),
                receipts_root: B256::repeat_byte(4),
                logs_bloom: Bloom::default(),
                prev_randao: B256::repeat_byte(6),
                block_number: 7,
                gas_limit,
                gas_used,
                timestamp: 10,
                extra_data: ExtraData::default(),
                base_fee_per_gas: U256::from(12u64),
                block_hash,
                transactions: Transactions::default(),
                withdrawals: Withdrawals::default(),
                blob_gas_used: 0,
                excess_blob_gas: 0,
                block_access_list: bal,
                slot_number: slot,
            },
            blobs_bundle: DehydratedBlobsFulu { commitments: Vec::new(), new_items: Vec::new() },
            execution_requests: ExecutionRequestsGloas::default(),
            signature: BlsSignatureBytes::repeat_byte(9),
        }
    }

    #[test]
    fn gloas_v1_http_and_v2_tcp_bal_hydration_round_trip() {
        let e1 = rlp_item(b"account-1");
        let e2 = rlp_item(b"account-2");
        let e3 = rlp_item(b"account-3");

        let v1_first = sample_v1(DehydratedBlockAccessList {
            refs: vec![NEXT_FULL_ITEM, NEXT_FULL_ITEM],
            new_items: vec![
                BlockAccessListBytes(e1.clone().into()),
                BlockAccessListBytes(e2.clone().into()),
            ],
        });
        let pubkey = v1_first.message.trace.builder_pubkey;

        let json = serde_json::to_vec(&v1_first).expect("v1 json serialize");
        let from_json: DehydratedBidSubmissionGloas =
            serde_json::from_slice(&json).expect("v1 json deserialize");
        let ssz_bytes = v1_first.as_ssz_bytes();
        let decoded_v1 =
            DehydratedBidSubmissionGloas::from_ssz_bytes_by_fork(&ssz_bytes, ForkName::Gloas)
                .expect("v1 ssz decode");
        assert_eq!(from_json.0.execution_payload, decoded_v1.0.execution_payload);

        let sub1 = DehydratedBidSubmission::Gloas(decoded_v1);
        let mut cache = HydrationCache::new();
        assert!(cache.can_hydrate(&sub1, 9));
        let hydrated1 = cache.hydrate(sub1, 9).expect("first bid hydrates");
        assert_eq!(hydrated1.bal_cache_hits, 0);
        assert_eq!(hydrated1.tx_root, None);
        let SignedBidSubmission::Gloas(g1) = hydrated1.submission else { panic!("expected gloas") };
        assert_eq!(g1.block_access_list(), rlp_list(&[&e1, &e2]).as_slice());

        let mut v1_second = sample_v1(DehydratedBlockAccessList {
            refs: vec![bal_entry_key(&e1), NEXT_FULL_ITEM],
            new_items: vec![BlockAccessListBytes(e3.clone().into())],
        });
        v1_second.message.trace.builder_pubkey = pubkey;
        let v2_parts_for_wire: DehydratedBidSubmissionGloas = v1_second.into();

        let wire = v2_parts_for_wire.0.as_ssz_bytes();

        let decoded_v2 =
            DehydratedBidSubmissionGloas::from_ssz_bytes(&wire).expect("v2 ssz decode");
        let sub2 = DehydratedBidSubmission::Gloas(decoded_v2);
        assert!(cache.can_hydrate(&sub2, 9));
        let hydrated2 = cache.hydrate(sub2, 9).expect("second bid hydrates");
        assert_eq!(hydrated2.bal_cache_hits, 1);
        let SignedBidSubmission::Gloas(g2) = hydrated2.submission else { panic!("expected gloas") };
        assert_eq!(g2.block_access_list(), rlp_list(&[&e1, &e3]).as_slice());
    }

    #[test]
    fn malformed_dehydrated_bal_is_rejected_at_decode() {
        assert!(DehydratedBalView::parse(&[]).is_none());
        assert!(DehydratedBalView::parse(&[0; 7]).is_none());
        assert!(DehydratedBalView::parse(&[4, 0, 0, 0, 8, 0, 0, 0]).is_none());
        assert!(DehydratedBalView::parse(&[8, 0, 0, 0, 12, 0, 0, 0, 0, 0, 0, 0]).is_none());
        assert!(DehydratedBalView::parse(&[8, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0]).is_none());
        let empty = DehydratedBlockAccessList::default().as_ssz_bytes();
        let view = DehydratedBalView::parse(&empty).expect("empty BAL parses");
        assert_eq!(view.refs().len(), 0);
        assert_eq!(view.new_items().len(), 0);

        let too_many_refs =
            DehydratedBlockAccessList { refs: vec![1; MAX_BAL_REFS + 1], new_items: Vec::new() }
                .as_ssz_bytes();
        assert!(DehydratedBalView::parse(&too_many_refs).is_none());
    }

    #[test]
    fn oversized_bal_hydration_is_rejected() {
        let large_entry = rlp_item(&vec![0xab; 64 * 1024]);
        let seed = sample_v1(DehydratedBlockAccessList {
            refs: vec![NEXT_FULL_ITEM],
            new_items: vec![BlockAccessListBytes(large_entry.clone().into())],
        });
        let pubkey = seed.message.trace.builder_pubkey;
        let mut cache = HydrationCache::new();
        let seed_sub = DehydratedBidSubmission::Gloas(seed.into());
        assert!(cache.can_hydrate(&seed_sub, 9));
        cache.hydrate(seed_sub, 9).expect("seed entry caches");

        let repeat = MAX_BAL_BYTES / large_entry.len() + 1;
        let mut amplified = sample_v1(DehydratedBlockAccessList {
            refs: vec![bal_entry_key(&large_entry); repeat],
            new_items: Vec::new(),
        });
        amplified.message.trace.builder_pubkey = pubkey;
        let amp_sub = DehydratedBidSubmission::Gloas(amplified.into());
        assert!(!cache.can_hydrate(&amp_sub, 9));
        assert!(matches!(
            cache.hydrate(amp_sub, 9),
            Err(HydrationError::BalTooLarge { max, .. }) if max == MAX_BAL_BYTES
        ));

        let mut too_many = sample_v1(DehydratedBlockAccessList {
            refs: vec![bal_entry_key(&large_entry); MAX_BAL_REFS + 1],
            new_items: Vec::new(),
        });
        too_many.message.trace.builder_pubkey = pubkey;
        let too_many_sub = DehydratedBidSubmission::Gloas(too_many.into());
        assert!(!cache.can_hydrate(&too_many_sub, 9));
        assert!(matches!(
            cache.hydrate(too_many_sub, 9),
            Err(HydrationError::TooManyBalEntries { entries, max })
                if entries == MAX_BAL_REFS + 1 && max == MAX_BAL_REFS
        ));
    }
}
