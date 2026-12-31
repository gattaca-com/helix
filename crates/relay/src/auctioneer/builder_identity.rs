use std::sync::atomic::{AtomicU64, Ordering};

use alloy_primitives::B256;
use helix_common::{
    beacon::types::{BeaconBuilderEntry, BuilderPendingPayment, BuilderPendingWithdrawal},
    chain_info::ChainInfo,
};
use helix_types::{
    BlockValidationError, BlsKeypair, BlsPublicKeyBytes, Domain, GloasBidType, Slot, gloas,
};
use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::api::proposer::ProposerApiError;

const UNRESOLVED_BUILDER_INDEX: u64 = u64::MAX;

/// On-chain standing of one managed staked CL builder identity at a beacon state slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdentityStanding {
    pub builder_index: Option<u64>,
    pub active: bool,
    /// Gross spendable CL balance in gwei (`balance - MIN_DEPOSIT_AMOUNT - pending_payments -
    /// pending_withdrawals`) when active, or `0` when inactive.
    pub spendable_gwei: u64,
}

impl IdentityStanding {
    /// Derives per-identity CL standings from a single pinned beacon state snapshot.
    pub fn from_beacon_state(
        pubkeys: &[BlsPublicKeyBytes],
        builders: &[BeaconBuilderEntry],
        finalized_epoch: u64,
        payments: &[BuilderPendingPayment],
        withdrawals: &[BuilderPendingWithdrawal],
        min_deposit_amount: u64,
    ) -> Vec<Self> {
        let mut by_pubkey: FxHashMap<BlsPublicKeyBytes, &BeaconBuilderEntry> =
            FxHashMap::with_capacity_and_hasher(builders.len(), Default::default());
        for entry in builders {
            by_pubkey.insert(entry.builder.pubkey, entry);
        }

        let mut index_to_identity: FxHashMap<u64, usize> =
            FxHashMap::with_capacity_and_hasher(pubkeys.len(), Default::default());
        let mut resolved: Vec<Option<&BeaconBuilderEntry>> = Vec::with_capacity(pubkeys.len());
        for (idx, pk) in pubkeys.iter().enumerate() {
            let entry = by_pubkey.get(pk).copied();
            if let Some(entry) = entry {
                index_to_identity.insert(entry.index, idx);
            }
            resolved.push(entry);
        }

        let mut owed = vec![0u64; pubkeys.len()];
        for payment in payments {
            if let Some(&idx) = index_to_identity.get(&payment.withdrawal.builder_index) {
                owed[idx] = owed[idx].saturating_add(payment.withdrawal.amount);
            }
        }
        for withdrawal in withdrawals {
            if let Some(&idx) = index_to_identity.get(&withdrawal.builder_index) {
                owed[idx] = owed[idx].saturating_add(withdrawal.amount);
            }
        }

        resolved
            .into_iter()
            .enumerate()
            .map(|(idx, entry)| {
                let Some(entry) = entry else {
                    return Self::default();
                };
                let active = entry.builder.is_active(finalized_epoch);
                let spendable_gwei = if active {
                    entry
                        .builder
                        .balance
                        .saturating_sub(min_deposit_amount.saturating_add(owed[idx]))
                } else {
                    0
                };
                Self { builder_index: Some(entry.index), active, spendable_gwei }
            })
            .collect()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BidCapsResponse {
    pub slot: u64,
    pub state_slot: u64,
    pub relay: RelayStakeCap,
    pub mapped_wallets: Vec<MappedWalletStakeCap>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayStakeCap {
    pub builder_index: Option<u64>,
    pub pubkey: BlsPublicKeyBytes,
    pub available_stake_gwei: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MappedWalletStakeCap {
    pub builder_pubkey: BlsPublicKeyBytes,
    pub builder_index: Option<u64>,
    pub pubkey: BlsPublicKeyBytes,
    pub available_stake_gwei: u64,
}

struct ManagedIdentity {
    pubkey: BlsPublicKeyBytes,
    keypair: BlsKeypair,
}

struct MappedWallet {
    builder_pubkey: BlsPublicKeyBytes,
    identity_idx: usize,
}

struct GloasStakeState {
    state_slot: u64,
    /// Indexed by `identity_idx` (`0` = relay, `1..` = deduplicated mapped staked wallets).
    standings: Vec<IdentityStanding>,
    /// On-chain `builder_index` -> `identity_idx` across all managed identities.
    by_builder_index: FxHashMap<u64, usize>,
    /// In-flight trustless bid commitments indexed by `identity_idx`: `slot` -> max signed `value`
    /// (gwei).
    commitments: Vec<FxHashMap<u64, u64>>,
}

impl GloasStakeState {
    fn new(identity_count: usize) -> Self {
        Self {
            state_slot: 0,
            standings: vec![IdentityStanding::default(); identity_count],
            by_builder_index: FxHashMap::default(),
            commitments: vec![FxHashMap::default(); identity_count],
        }
    }

    fn available_stake_gwei(&self, identity_idx: usize, target_slot: u64) -> u64 {
        let standing = self.standings[identity_idx];
        if !standing.active {
            return 0;
        }
        // Only deduct commitments for slots newer than `state_slot` (older slots are already
        // reflected in beacon `builder_pending_payments`) and different from `target_slot`
        // (same-slot signing replaces rather than adds to the slot's exposure).
        let in_flight: u64 = self.commitments[identity_idx]
            .iter()
            .filter(|&(&slot, _)| slot > self.state_slot && slot != target_slot)
            .map(|(_, &val)| val)
            .fold(0u64, u64::saturating_add);
        standing.spendable_gwei.saturating_sub(in_flight)
    }

    fn rebuild_index_map(&mut self) {
        self.by_builder_index.clear();
        for (idx, standing) in self.standings.iter().enumerate() {
            if let Some(builder_index) = standing.builder_index {
                self.by_builder_index.insert(builder_index, idx);
            }
        }
    }
}

/// Manages Helix's own on-chain Gloas builder identity plus any configured mapped staked
/// builder wallets, their live CL standings, and in-flight trustless bid commitments.
pub struct GloasBuilderIdentity {
    builder_index: AtomicU64,
    pub keypair: BlsKeypair,
    /// `identities[0]` is always the relay's own keypair; `identities[1..]` are deduplicated
    /// mapped staked CL builder wallets.
    identities: Vec<ManagedIdentity>,
    mapped_wallets: Vec<MappedWallet>,
    by_submission_pubkey: FxHashMap<BlsPublicKeyBytes, usize>,
    state: RwLock<GloasStakeState>,
}

impl GloasBuilderIdentity {
    pub fn new(keypair: BlsKeypair) -> Self {
        Self::with_mapped(keypair, Vec::new())
    }

    pub fn with_mapped(keypair: BlsKeypair, mapped: Vec<(BlsPublicKeyBytes, BlsKeypair)>) -> Self {
        let relay_pubkey = BlsPublicKeyBytes::from(keypair.pk.serialize());
        let mut identities = Vec::with_capacity(1 + mapped.len());
        identities.push(ManagedIdentity { pubkey: relay_pubkey, keypair: keypair.clone() });

        let mut mapped_wallets = Vec::with_capacity(mapped.len());
        let mut by_submission_pubkey =
            FxHashMap::with_capacity_and_hasher(mapped.len(), Default::default());

        for (submission_pubkey, wallet_keypair) in mapped {
            let staked_pubkey = BlsPublicKeyBytes::from(wallet_keypair.pk.serialize());
            // Deduplicate mapped staked wallets that share the same on-chain keypair so their
            // CL balance and in-flight commitments are tracked as one pool.
            let identity_idx = if let Some(pos) =
                identities[1..].iter().position(|id| id.pubkey == staked_pubkey)
            {
                pos + 1
            } else {
                let idx = identities.len();
                identities.push(ManagedIdentity { pubkey: staked_pubkey, keypair: wallet_keypair });
                idx
            };
            mapped_wallets.push(MappedWallet { builder_pubkey: submission_pubkey, identity_idx });
            by_submission_pubkey.insert(submission_pubkey, identity_idx);
        }

        let state = RwLock::new(GloasStakeState::new(identities.len()));
        Self {
            builder_index: AtomicU64::new(UNRESOLVED_BUILDER_INDEX),
            keypair,
            identities,
            mapped_wallets,
            by_submission_pubkey,
            state,
        }
    }

    pub fn builder_index(&self) -> Option<u64> {
        let index = self.builder_index.load(Ordering::Relaxed);
        (index != UNRESOLVED_BUILDER_INDEX).then_some(index)
    }

    pub fn set_builder_index(&self, index: Option<u64>) {
        self.builder_index.store(index.unwrap_or(UNRESOLVED_BUILDER_INDEX), Ordering::Relaxed);
        let mut state = self.state.write();
        state.standings[0].builder_index = index;
        state.standings[0].active = index.is_some();
        state.rebuild_index_map();
    }

    /// Staked CL pubkeys in `identity_idx` order (`[0]` is the relay's own pubkey).
    pub fn all_staked_pubkeys(&self) -> Vec<BlsPublicKeyBytes> {
        self.identities.iter().map(|id| id.pubkey).collect()
    }

    /// Applies a consistent beacon-state standings snapshot. Ignores out-of-order older
    /// snapshots and prunes commitments for slots `<= state_slot`.
    pub fn update_standings(&self, state_slot: u64, standings: &[IdentityStanding]) {
        debug_assert_eq!(standings.len(), self.identities.len());
        if standings.len() != self.identities.len() {
            return;
        }
        let mut state = self.state.write();
        if state_slot < state.state_slot {
            return;
        }
        state.state_slot = state_slot;
        state.standings.copy_from_slice(standings);
        state.rebuild_index_map();
        for per_identity in &mut state.commitments {
            per_identity.retain(|&slot, _| slot > state_slot);
        }
        let relay_index = standings[0].active.then_some(standings[0].builder_index).flatten();
        self.builder_index
            .store(relay_index.unwrap_or(UNRESOLVED_BUILDER_INDEX), Ordering::Relaxed);
    }

    /// Checks whether a trustless bid of `bid_gwei` for `slot` is backed by an active CL
    /// identity with enough spendable stake net of in-flight bids for other slots.
    pub fn validate_trustless_stake(
        &self,
        bid_type: GloasBidType,
        builder_pubkey: &BlsPublicKeyBytes,
        slot: u64,
        bid_gwei: u64,
    ) -> Result<(), BlockValidationError> {
        let identity_idx = match bid_type {
            GloasBidType::Trusted => return Ok(()),
            GloasBidType::TrustlessFull => 0,
            GloasBidType::TrustlessPartial => *self
                .by_submission_pubkey
                .get(builder_pubkey)
                .ok_or(BlockValidationError::NoMappedGloasWallet)?,
        };

        let state = self.state.read();
        if !state.standings[identity_idx].active {
            return Err(if identity_idx == 0 {
                BlockValidationError::RelayStakeNotActive
            } else {
                BlockValidationError::MappedGloasWalletNotActive
            });
        }
        let available_gwei = state.available_stake_gwei(identity_idx, slot);
        if bid_gwei > available_gwei {
            return Err(if identity_idx == 0 {
                BlockValidationError::BidExceedsRelayAvailableStake { bid_gwei, available_gwei }
            } else {
                BlockValidationError::BidExceedsSpendableStake { bid_gwei, available_gwei }
            });
        }
        Ok(())
    }

    /// Signs under `DOMAIN_BEACON_BUILDER`, not `ChainInfo::builder_domain`, per
    /// <https://github.com/ethereum/consensus-specs/blob/master/specs/gloas/builder.md#constructing-the-signedexecutionpayloadenvelope>.
    fn sign_with(
        keypair: &BlsKeypair,
        object_root: B256,
        slot: u64,
        message: &[u8],
        chain_info: &ChainInfo,
    ) -> Vec<u8> {
        let domain = chain_info.domain_at(Domain::BeaconBuilder, Slot::new(slot));
        let signature = keypair.sk.sign(gloas::signing_root(object_root, domain));
        gloas::signed(message, &signature.serialize())
    }

    pub fn sign_envelope(&self, envelope: &[u8], slot: u64, chain_info: &ChainInfo) -> Vec<u8> {
        Self::sign_with(&self.keypair, gloas::envelope_root(envelope), slot, envelope, chain_info)
    }

    pub fn is_managed_builder_index(&self, builder_index: u64) -> bool {
        self.state.read().by_builder_index.contains_key(&builder_index)
    }

    pub fn sign_envelope_for_builder_index(
        &self,
        builder_index: u64,
        envelope: &[u8],
        slot: u64,
        chain_info: &ChainInfo,
    ) -> Option<Vec<u8>> {
        let identity_idx = *self.state.read().by_builder_index.get(&builder_index)?;
        Some(Self::sign_with(
            &self.identities[identity_idx].keypair,
            gloas::envelope_root(envelope),
            slot,
            envelope,
            chain_info,
        ))
    }

    pub fn sign_bid(
        &self,
        unsigned_bid: &[u8],
        chain_info: &ChainInfo,
    ) -> Result<Vec<u8>, ProposerApiError> {
        self.sign_bid_for(unsigned_bid, GloasBidType::Trusted, &BlsPublicKeyBytes::ZERO, chain_info)
    }

    /// Stamps `builder_index` and signs an `ExecutionPayloadBid` under the identity required by
    /// `bid_type`. For trustless bids, atomically re-checks available stake and records the
    /// in-flight commitment for `(identity, slot)` before signing.
    pub fn sign_bid_for(
        &self,
        unsigned_bid: &[u8],
        bid_type: GloasBidType,
        builder_pubkey: &BlsPublicKeyBytes,
        chain_info: &ChainInfo,
    ) -> Result<Vec<u8>, ProposerApiError> {
        let slot = gloas::bid_slot(unsigned_bid);
        let (identity_idx, builder_index) = match bid_type {
            GloasBidType::Trusted => {
                let builder_index = self.builder_index().ok_or(ProposerApiError::NoBidPrepared)?;
                (0, builder_index)
            }
            GloasBidType::TrustlessFull | GloasBidType::TrustlessPartial => {
                let identity_idx = match bid_type {
                    GloasBidType::TrustlessFull => 0,
                    GloasBidType::TrustlessPartial => *self
                        .by_submission_pubkey
                        .get(builder_pubkey)
                        .ok_or(ProposerApiError::NoBidPrepared)?,
                    GloasBidType::Trusted => unreachable!(),
                };
                let value_gwei = gloas::bid_value(unsigned_bid);
                let mut state = self.state.write();
                let standing = state.standings[identity_idx];
                let builder_index = standing
                    .active
                    .then_some(standing.builder_index)
                    .flatten()
                    .ok_or(ProposerApiError::NoBidPrepared)?;
                let available = state.available_stake_gwei(identity_idx, slot);
                if value_gwei > available {
                    warn!(
                        slot,
                        %bid_type,
                        builder_index,
                        value_gwei,
                        available_gwei = available,
                        "refusing to sign trustless bid exceeding current spendable stake"
                    );
                    return Err(ProposerApiError::NoBidPrepared);
                }
                let entry = state.commitments[identity_idx].entry(slot).or_insert(0);
                *entry = (*entry).max(value_gwei);
                (identity_idx, builder_index)
            }
        };

        let mut bid = unsigned_bid.to_vec();
        gloas::set_bid_builder_index(&mut bid, builder_index);
        Ok(Self::sign_with(
            &self.identities[identity_idx].keypair,
            gloas::bid_root(&bid),
            slot,
            &bid,
            chain_info,
        ))
    }

    pub fn bid_caps_snapshot(
        &self,
        slot: u64,
        relay_trustless_enabled: bool,
        allowed_submission_pubkeys: Option<&FxHashSet<BlsPublicKeyBytes>>,
    ) -> BidCapsResponse {
        let state = self.state.read();
        let relay_standing = state.standings[0];
        let relay_available =
            if relay_trustless_enabled { state.available_stake_gwei(0, slot) } else { 0 };
        let relay = RelayStakeCap {
            builder_index: relay_standing.builder_index,
            pubkey: self.identities[0].pubkey,
            available_stake_gwei: relay_available,
        };

        let mut mapped_wallets = Vec::new();
        if let Some(allowed) = allowed_submission_pubkeys {
            for wallet in &self.mapped_wallets {
                if allowed.contains(&wallet.builder_pubkey) {
                    let standing = state.standings[wallet.identity_idx];
                    mapped_wallets.push(MappedWalletStakeCap {
                        builder_pubkey: wallet.builder_pubkey,
                        builder_index: standing.builder_index,
                        pubkey: self.identities[wallet.identity_idx].pubkey,
                        available_stake_gwei: state.available_stake_gwei(wallet.identity_idx, slot),
                    });
                }
            }
        }

        BidCapsResponse { slot, state_slot: state.state_slot, relay, mapped_wallets }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy_primitives::Address;
    use helix_types::{
        BidTrace, ExecutionPayloadGloas, GloasBidSubmission, GloasBidTrace,
        SignedBidSubmissionGloas, TestRandomSeed, get_fixed_secret,
    };
    use ssz::Encode;

    use super::*;

    fn keypair(i: usize) -> BlsKeypair {
        let sk = get_fixed_secret(i);
        BlsKeypair::from_components(sk.public_key(), sk)
    }

    fn dummy_unsigned_bid(slot: u64, value_gwei: u64, exec_payment_gwei: u64) -> Vec<u8> {
        let mut bid = vec![0u8; 224];
        bid[128..148].copy_from_slice(Address::ZERO.as_slice());
        bid[164..172].copy_from_slice(&slot.to_le_bytes());
        bid[172..180].copy_from_slice(&value_gwei.to_le_bytes());
        bid[180..188].copy_from_slice(&exec_payment_gwei.to_le_bytes());
        bid[188..192].copy_from_slice(&224u32.to_le_bytes());
        bid
    }

    #[test]
    fn trustless_full_commitments_deduct_across_slots_and_prune_on_state_advance() {
        let chain_info = ChainInfo::default();
        let identity = GloasBuilderIdentity::new(keypair(0));
        identity.update_standings(100, &[IdentityStanding {
            builder_index: Some(21),
            active: true,
            spendable_gwei: 10_000_000_000,
        }]);

        assert!(
            identity
                .validate_trustless_stake(
                    GloasBidType::TrustlessFull,
                    &BlsPublicKeyBytes::ZERO,
                    101,
                    10_000_000_000,
                )
                .is_ok()
        );

        // Sign a 6 ETH trustless-full bid for slot 101.
        let bid_101 = dummy_unsigned_bid(101, 6_000_000_000, 0);
        let signed = identity
            .sign_bid_for(
                &bid_101,
                GloasBidType::TrustlessFull,
                &BlsPublicKeyBytes::ZERO,
                &chain_info,
            )
            .expect("sign slot 101");
        assert_eq!(signed.len(), 100 + bid_101.len());

        // Same slot (101) can replace up to the full 10 ETH; another slot (102) sees 4 ETH left.
        assert!(
            identity
                .validate_trustless_stake(
                    GloasBidType::TrustlessFull,
                    &BlsPublicKeyBytes::ZERO,
                    101,
                    10_000_000_000,
                )
                .is_ok()
        );
        assert!(
            identity
                .validate_trustless_stake(
                    GloasBidType::TrustlessFull,
                    &BlsPublicKeyBytes::ZERO,
                    102,
                    4_000_000_000,
                )
                .is_ok()
        );
        assert!(matches!(
            identity.validate_trustless_stake(
                GloasBidType::TrustlessFull,
                &BlsPublicKeyBytes::ZERO,
                102,
                4_000_000_001,
            ),
            Err(BlockValidationError::BidExceedsRelayAvailableStake {
                bid_gwei: 4_000_000_001,
                available_gwei: 4_000_000_000,
            })
        ));

        // Once beacon state reaches slot 101, slot 101's local commitment is pruned.
        identity.update_standings(101, &[IdentityStanding {
            builder_index: Some(21),
            active: true,
            spendable_gwei: 10_000_000_000,
        }]);
        assert!(
            identity
                .validate_trustless_stake(
                    GloasBidType::TrustlessFull,
                    &BlsPublicKeyBytes::ZERO,
                    102,
                    10_000_000_000,
                )
                .is_ok()
        );
    }

    #[test]
    fn shared_mapped_wallet_deduplicates_stake_and_signs_with_mapped_key() {
        let chain_info = ChainInfo::default();
        let sub_a = BlsPublicKeyBytes::from([10u8; 48]);
        let sub_b = BlsPublicKeyBytes::from([11u8; 48]);
        let unmapped = BlsPublicKeyBytes::from([12u8; 48]);
        let staked_kp = keypair(2);

        let identity = GloasBuilderIdentity::with_mapped(keypair(0), vec![
            (sub_a, staked_kp.clone()),
            (sub_b, staked_kp.clone()),
        ]);
        assert_eq!(identity.all_staked_pubkeys().len(), 2);

        identity.update_standings(200, &[
            IdentityStanding { builder_index: Some(21), active: true, spendable_gwei: 5_000 },
            IdentityStanding { builder_index: Some(62), active: true, spendable_gwei: 8_000 },
        ]);

        assert!(matches!(
            identity.validate_trustless_stake(GloasBidType::TrustlessPartial, &unmapped, 201, 1),
            Err(BlockValidationError::NoMappedGloasWallet)
        ));

        // Commit 5_000 on slot 201 via sub_a; sub_b shares the same staked identity so sees 3_000
        // available for slot 202.
        let bid_201 = dummy_unsigned_bid(201, 5_000, 0);
        let signed = identity
            .sign_bid_for(&bid_201, GloasBidType::TrustlessPartial, &sub_a, &chain_info)
            .expect("sign mapped bid");
        // Verify builder_index=62 was stamped and signature matches staked_kp.
        let signed_msg = &signed[100..];
        assert_eq!(u64::from_le_bytes(signed_msg[156..164].try_into().unwrap()), 62);
        let domain = chain_info.domain_at(Domain::BeaconBuilder, Slot::new(201));
        let root = gloas::signing_root(gloas::bid_root(signed_msg), domain);
        assert!(gloas::bls_verify(&staked_kp.pk.serialize(), &signed[4..100], root).is_ok());

        assert!(
            identity
                .validate_trustless_stake(GloasBidType::TrustlessPartial, &sub_b, 202, 3_000)
                .is_ok()
        );
        assert!(matches!(
            identity.validate_trustless_stake(GloasBidType::TrustlessPartial, &sub_b, 202, 3_001),
            Err(BlockValidationError::BidExceedsSpendableStake {
                bid_gwei: 3_001,
                available_gwei: 3_000,
            })
        ));

        // Reveal lookup recognizes both relay (21) and mapped (62) builder indices.
        assert!(identity.is_managed_builder_index(21));
        assert!(identity.is_managed_builder_index(62));
        assert!(!identity.is_managed_builder_index(99));

        // Envelope signing uses the mapped wallet key for builder_index 62.
        let sub = SignedBidSubmissionGloas {
            message: GloasBidTrace {
                trace: BidTrace::test_random(),
                parent_block_root: B256::ZERO,
            },
            execution_payload: Arc::new(ExecutionPayloadGloas::default()),
            blobs_bundle: Default::default(),
            execution_requests: Default::default(),
            signature: Default::default(),
        };
        let sub = GloasBidSubmission::from_ssz_bytes(sub.as_ssz_bytes().into()).unwrap();
        let envelope = sub.envelope(62, B256::repeat_byte(0x11), B256::repeat_byte(0x22));
        let signed_env = identity
            .sign_envelope_for_builder_index(62, &envelope, 201, &chain_info)
            .expect("sign mapped envelope");
        let env_root = gloas::signing_root(gloas::envelope_root(&envelope), domain);
        assert!(
            gloas::bls_verify(&staked_kp.pk.serialize(), &signed_env[4..100], env_root).is_ok()
        );

        // bid_caps filtering and relay_trustless_enabled masking.
        let unauthed = identity.bid_caps_snapshot(202, false, None);
        assert_eq!(unauthed.relay.available_stake_gwei, 0);
        assert!(unauthed.mapped_wallets.is_empty());

        let mut allowed = FxHashSet::default();
        allowed.insert(sub_b);
        let authed = identity.bid_caps_snapshot(202, true, Some(&allowed));
        assert_eq!(authed.relay.builder_index, Some(21));
        assert_eq!(authed.relay.available_stake_gwei, 5_000);
        assert_eq!(authed.mapped_wallets.len(), 1);
        assert_eq!(authed.mapped_wallets[0].builder_pubkey, sub_b);
        assert_eq!(authed.mapped_wallets[0].builder_index, Some(62));
        assert_eq!(authed.mapped_wallets[0].available_stake_gwei, 3_000);
    }

    #[test]
    fn stale_state_slot_update_is_ignored() {
        let identity = GloasBuilderIdentity::new(keypair(0));
        identity.update_standings(200, &[IdentityStanding {
            builder_index: Some(21),
            active: true,
            spendable_gwei: 9_000,
        }]);
        identity.update_standings(199, &[IdentityStanding {
            builder_index: Some(21),
            active: false,
            spendable_gwei: 0,
        }]);
        let caps = identity.bid_caps_snapshot(201, true, None);
        assert_eq!(caps.state_slot, 200);
        assert_eq!(caps.relay.available_stake_gwei, 9_000);
    }
}
