use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use alloy_primitives::{B256, U256};
use helix_common::{
    BuilderConfig,
    beacon::types::{
        BuilderPendingPayment, BuilderPendingWithdrawal, BuilderStatus, BuilderSummary,
    },
    chain_info::ChainInfo,
};
use helix_types::{
    BlockValidationError, BlsKeypair, BlsPublicKeyBytes, Domain, GloasBidType, Slot, gloas,
};
use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::{
    api::proposer::ProposerApiError,
    auctioneer::types::{exact_gwei, execution_payment_gwei},
};

const UNRESOLVED_BUILDER_INDEX: u64 = u64::MAX;

/// Maximum age of a beacon-state stake snapshot before trustless bids are refused and reported
/// caps drop to zero. Reveals continue using the last known `builder_index`.
pub const STAKE_TTL: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BidCapsResponse {
    pub slot: u64,
    pub state_slot: u64,
    pub relay: StakeCap,
    pub mapped_wallets: Vec<StakeCap>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StakeCap {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builder_pubkey: Option<BlsPublicKeyBytes>,
    pub builder_index: Option<u64>,
    pub pubkey: BlsPublicKeyBytes,
    pub available_stake_gwei: u64,
}

struct Wallet {
    pubkey: BlsPublicKeyBytes,
    keypair: BlsKeypair,
}

#[derive(Clone, Default)]
struct WalletState {
    /// Most recently observed on-chain `builder_index` for this wallet. Never cleared once known
    /// so pending payload reveals can still sign if the wallet later exits or is absent.
    reveal_builder_index: Option<u64>,
    builder_index: Option<u64>,
    /// Gross spendable CL balance in gwei (`balance - MIN_DEPOSIT_AMOUNT - pending_payments -
    /// pending_withdrawals`) when active with version 0 and meeting reserve; `None` when
    /// inactive, under-reserve, or unknown.
    spendable_gwei: Option<u64>,
    /// In-flight trustless bid commitments: `slot` -> max signed `value` (gwei).
    commitments: FxHashMap<u64, u64>,
}

struct StakeState {
    state_slot: u64,
    block_root: B256,
    state_root: B256,
    updated_at: Option<Instant>,
    /// Indexed by wallet index (`0` = relay, `1..` = deduplicated mapped staked wallets).
    wallets: Vec<WalletState>,
}

impl StakeState {
    fn new(wallet_count: usize) -> Self {
        Self {
            state_slot: 0,
            block_root: B256::ZERO,
            state_root: B256::ZERO,
            updated_at: None,
            wallets: vec![WalletState::default(); wallet_count],
        }
    }

    fn available_stake_gwei(
        &self,
        wallet_idx: usize,
        target_slot: u64,
        now: Instant,
    ) -> Option<u64> {
        let updated_at = self.updated_at?;
        if now.saturating_duration_since(updated_at) > STAKE_TTL {
            return None;
        }
        let wallet = &self.wallets[wallet_idx];
        let spendable = wallet.spendable_gwei?;
        // Only deduct commitments for slots newer than `state_slot` (older slots are already
        // reflected in beacon `builder_pending_payments`) and different from `target_slot`
        // (same-slot signing replaces rather than adds to the slot's exposure).
        let in_flight: u64 = wallet
            .commitments
            .iter()
            .filter(|&(&slot, _)| slot > self.state_slot && slot != target_slot)
            .map(|(_, &val)| val)
            .fold(0u64, u64::saturating_add);
        Some(spendable.saturating_sub(in_flight))
    }
}

/// Manages Helix's own on-chain Gloas builder identity plus any configured mapped staked
/// builder wallets, their live CL standings, and in-flight trustless bid commitments.
pub struct GloasBuilderIdentity {
    /// `wallets[0]` is always the relay's own keypair; `wallets[1..]` are deduplicated mapped
    /// staked CL builder wallets.
    wallets: Vec<Wallet>,
    by_submission: FxHashMap<BlsPublicKeyBytes, usize>,
    relay_builder_index: AtomicU64,
    state: RwLock<StakeState>,
}

impl GloasBuilderIdentity {
    pub fn new(keypair: BlsKeypair) -> Self {
        Self::with_mapped(keypair, Vec::new())
    }

    pub fn with_mapped(keypair: BlsKeypair, mapped: Vec<(BlsPublicKeyBytes, BlsKeypair)>) -> Self {
        let relay_pubkey = BlsPublicKeyBytes::from(keypair.pk.serialize());
        let mut wallets = Vec::with_capacity(1 + mapped.len());
        wallets.push(Wallet { pubkey: relay_pubkey, keypair });

        let mut by_submission =
            FxHashMap::with_capacity_and_hasher(mapped.len(), Default::default());
        for (submission_pubkey, wallet_keypair) in mapped {
            let staked_pubkey = BlsPublicKeyBytes::from(wallet_keypair.pk.serialize());
            let wallet_idx = match wallets[1..].iter().position(|w| w.pubkey == staked_pubkey) {
                Some(pos) => pos + 1,
                None => {
                    let idx = wallets.len();
                    wallets.push(Wallet { pubkey: staked_pubkey, keypair: wallet_keypair });
                    idx
                }
            };
            by_submission.insert(submission_pubkey, wallet_idx);
        }

        let state = RwLock::new(StakeState::new(wallets.len()));
        Self {
            wallets,
            by_submission,
            relay_builder_index: AtomicU64::new(UNRESOLVED_BUILDER_INDEX),
            state,
        }
    }

    pub fn keypair(&self) -> &BlsKeypair {
        &self.wallets[0].keypair
    }

    pub fn builder_index(&self) -> Option<u64> {
        let index = self.relay_builder_index.load(Ordering::Relaxed);
        (index != UNRESOLVED_BUILDER_INDEX).then_some(index)
    }

    /// Staked CL pubkeys in wallet order (`[0]` is the relay's own pubkey).
    pub fn all_staked_pubkeys(&self) -> Vec<BlsPublicKeyBytes> {
        self.wallets.iter().map(|w| w.pubkey).collect()
    }

    /// Handles a partial beacon response (builders available, pending payments/withdrawals
    /// unavailable): records the relay's reveal index and clears trusted signing if the relay is
    /// absent, inactive, or below `min_deposit_amount`, without ever enabling signing eligibility
    /// or modifying mapped wallets. Enabling signing requires a complete snapshot via
    /// [`Self::update_standings`].
    pub fn apply_partial_relay_builders(
        &self,
        builders: &[BuilderSummary],
        min_deposit_amount: u64,
    ) {
        let entry = builders.iter().find(|b| b.builder.pubkey == self.wallets[0].pubkey);
        if let Some(entry) = entry {
            let mut state = self.state.write();
            state.wallets[0].reveal_builder_index = Some(entry.index);
        }
        let still_eligible = entry.is_some_and(|e| {
            e.status == BuilderStatus::Active &&
                e.builder.version == 0 &&
                e.builder.balance >= min_deposit_amount
        });
        if !still_eligible {
            self.relay_builder_index.store(UNRESOLVED_BUILDER_INDEX, Ordering::Relaxed);
        }
    }

    /// Applies a consistent pinned beacon-state snapshot. Ignores out-of-order older snapshots and
    /// repeated reads of the same `(state_slot, block_root, state_root)` so a stalled beacon
    /// cannot extend `STAKE_TTL`. Prunes commitments for slots `<= state_slot`, and returns the
    /// relay's `(builder_index, spendable_gwei)`.
    #[allow(clippy::too_many_arguments)]
    pub fn update_standings(
        &self,
        state_slot: u64,
        block_root: B256,
        state_root: B256,
        builders: &[BuilderSummary],
        payments: &[BuilderPendingPayment],
        withdrawals: &[BuilderPendingWithdrawal],
        min_deposit_amount: u64,
    ) -> (Option<u64>, Option<u64>) {
        self.update_standings_at(
            state_slot,
            block_root,
            state_root,
            builders,
            payments,
            withdrawals,
            min_deposit_amount,
            Instant::now(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn update_standings_at(
        &self,
        state_slot: u64,
        block_root: B256,
        state_root: B256,
        builders: &[BuilderSummary],
        payments: &[BuilderPendingPayment],
        withdrawals: &[BuilderPendingWithdrawal],
        min_deposit_amount: u64,
        now: Instant,
    ) -> (Option<u64>, Option<u64>) {
        let mut state = self.state.write();
        if state.updated_at.is_some() &&
            (state_slot < state.state_slot ||
                (state_slot == state.state_slot &&
                    block_root == state.block_root &&
                    state_root == state.state_root))
        {
            let relay = &state.wallets[0];
            return (relay.builder_index, relay.spendable_gwei);
        }

        for (wallet, ws) in self.wallets.iter().zip(&mut state.wallets) {
            ws.commitments.retain(|&slot, _| slot > state_slot);
            let Some(entry) = builders.iter().find(|b| b.builder.pubkey == wallet.pubkey) else {
                ws.builder_index = None;
                ws.spendable_gwei = None;
                continue;
            };
            ws.reveal_builder_index = Some(entry.index);
            ws.builder_index = Some(entry.index);
            ws.spendable_gwei = (entry.status == BuilderStatus::Active &&
                entry.builder.version == 0)
                .then(|| entry.builder.balance.checked_sub(min_deposit_amount))
                .flatten();
        }

        for obligation in payments.iter().map(|p| &p.withdrawal).chain(withdrawals.iter()) {
            if let Some(ws) =
                state.wallets.iter_mut().find(|w| w.builder_index == Some(obligation.builder_index))
            {
                ws.spendable_gwei =
                    ws.spendable_gwei.and_then(|s| s.checked_sub(obligation.amount));
            }
        }

        state.state_slot = state_slot;
        state.block_root = block_root;
        state.state_root = state_root;
        state.updated_at = Some(now);

        let relay = &state.wallets[0];
        let relay_index = relay.spendable_gwei.and(relay.builder_index);
        self.relay_builder_index
            .store(relay_index.unwrap_or(UNRESOLVED_BUILDER_INDEX), Ordering::Relaxed);
        (relay.builder_index, relay.spendable_gwei)
    }

    fn wallet_index(
        &self,
        bid_type: GloasBidType,
        builder_pubkey: &BlsPublicKeyBytes,
    ) -> Option<usize> {
        match bid_type {
            GloasBidType::Trusted | GloasBidType::TrustlessFull => Some(0),
            GloasBidType::TrustlessPartial => self.by_submission.get(builder_pubkey).copied(),
        }
    }

    /// Checks whether a trustless bid of `bid_gwei` for `slot` is backed by a fresh, active CL
    /// identity with enough spendable stake net of in-flight bids for other slots.
    pub fn validate_trustless_stake(
        &self,
        bid_type: GloasBidType,
        builder_pubkey: &BlsPublicKeyBytes,
        slot: u64,
        bid_gwei: u64,
    ) -> Result<(), BlockValidationError> {
        self.validate_trustless_stake_at(bid_type, builder_pubkey, slot, bid_gwei, Instant::now())
    }

    fn validate_trustless_stake_at(
        &self,
        bid_type: GloasBidType,
        builder_pubkey: &BlsPublicKeyBytes,
        slot: u64,
        bid_gwei: u64,
        now: Instant,
    ) -> Result<(), BlockValidationError> {
        if !bid_type.is_trustless() {
            return Ok(());
        }
        let wallet_idx = self
            .wallet_index(bid_type, builder_pubkey)
            .ok_or(BlockValidationError::NoMappedGloasWallet)?;
        let state = self.state.read();
        let available_gwei =
            state.available_stake_gwei(wallet_idx, slot, now).ok_or(if wallet_idx == 0 {
                BlockValidationError::RelayStakeNotActive
            } else {
                BlockValidationError::MappedGloasWalletNotActive
            })?;
        if bid_gwei > available_gwei {
            return Err(if wallet_idx == 0 {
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

    pub fn is_managed_builder_index(&self, builder_index: u64) -> bool {
        self.state.read().wallets.iter().any(|w| w.reveal_builder_index == Some(builder_index))
    }

    pub fn sign_envelope_for_builder_index(
        &self,
        builder_index: u64,
        envelope: &[u8],
        slot: u64,
        chain_info: &ChainInfo,
    ) -> Option<Vec<u8>> {
        let idx = self
            .state
            .read()
            .wallets
            .iter()
            .position(|w| w.reveal_builder_index == Some(builder_index))?;
        Some(Self::sign_with(
            &self.wallets[idx].keypair,
            gloas::envelope_root(envelope),
            slot,
            envelope,
            chain_info,
        ))
    }

    /// Stamps `builder_index`, `value`, and `execution_payment` and signs an `ExecutionPayloadBid`
    /// under the identity required by `bid_type`, returning `(signed_bid, bid_root)`. For
    /// trustless bids, atomically verifies that the bid builds on the snapshot's head block root,
    /// re-checks fresh available stake, and records the in-flight commitment for `(wallet, slot)`
    /// before signing.
    pub fn sign_bid_for(
        &self,
        unsigned_bid: &[u8],
        bid_type: GloasBidType,
        builder_pubkey: &BlsPublicKeyBytes,
        value_wei: U256,
        chain_info: &ChainInfo,
    ) -> Result<(Vec<u8>, B256), ProposerApiError> {
        self.sign_bid_for_at(
            unsigned_bid,
            bid_type,
            builder_pubkey,
            value_wei,
            chain_info,
            Instant::now(),
        )
    }

    fn sign_bid_for_at(
        &self,
        unsigned_bid: &[u8],
        bid_type: GloasBidType,
        builder_pubkey: &BlsPublicKeyBytes,
        value_wei: U256,
        chain_info: &ChainInfo,
        now: Instant,
    ) -> Result<(Vec<u8>, B256), ProposerApiError> {
        let slot = gloas::bid_slot(unsigned_bid);
        let (wallet_idx, builder_index, value, execution_payment) = match bid_type {
            GloasBidType::Trusted => {
                let builder_index = self.builder_index().ok_or(ProposerApiError::NoBidPrepared)?;
                (0, builder_index, 0, execution_payment_gwei(value_wei))
            }
            GloasBidType::TrustlessFull | GloasBidType::TrustlessPartial => {
                let wallet_idx = self
                    .wallet_index(bid_type, builder_pubkey)
                    .ok_or(ProposerApiError::NoBidPrepared)?;
                let value_gwei =
                    exact_gwei(value_wei).map_err(|_| ProposerApiError::NoBidPrepared)?;
                let parent_block_root = gloas::bid_parent_block_root(unsigned_bid);
                let mut state = self.state.write();
                if state.block_root != parent_block_root {
                    warn!(
                        slot,
                        %bid_type,
                        bid_parent_root = %parent_block_root,
                        snapshot_block_root = %state.block_root,
                        state_slot = state.state_slot,
                        "refusing to sign trustless bid whose parent root mismatches stake snapshot"
                    );
                    return Err(ProposerApiError::NoBidPrepared);
                }
                let builder_index = state.wallets[wallet_idx]
                    .builder_index
                    .ok_or(ProposerApiError::NoBidPrepared)?;
                let available = state
                    .available_stake_gwei(wallet_idx, slot, now)
                    .ok_or(ProposerApiError::NoBidPrepared)?;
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
                let entry = state.wallets[wallet_idx].commitments.entry(slot).or_insert(0);
                *entry = (*entry).max(value_gwei);
                (wallet_idx, builder_index, value_gwei, 0)
            }
        };

        let mut bid = unsigned_bid.to_vec();
        gloas::set_bid_fields(&mut bid, builder_index, value, execution_payment);
        let bid_root = gloas::bid_root(&bid);
        let signed =
            Self::sign_with(&self.wallets[wallet_idx].keypair, bid_root, slot, &bid, chain_info);
        Ok((signed, bid_root))
    }

    pub fn bid_caps(
        &self,
        slot: u64,
        relay_trustless_enabled: bool,
        authorized: Option<&[BuilderConfig]>,
    ) -> BidCapsResponse {
        self.bid_caps_at(slot, relay_trustless_enabled, authorized, Instant::now())
    }

    fn bid_caps_at(
        &self,
        slot: u64,
        relay_trustless_enabled: bool,
        authorized: Option<&[BuilderConfig]>,
        now: Instant,
    ) -> BidCapsResponse {
        let state = self.state.read();
        let relay = StakeCap {
            builder_pubkey: None,
            builder_index: state.wallets[0].builder_index,
            pubkey: self.wallets[0].pubkey,
            available_stake_gwei: if relay_trustless_enabled {
                state.available_stake_gwei(0, slot, now).unwrap_or(0)
            } else {
                0
            },
        };
        let mapped_wallets = authorized
            .into_iter()
            .flatten()
            .filter_map(|cfg| {
                let &idx = self.by_submission.get(&cfg.pub_key)?;
                Some(StakeCap {
                    builder_pubkey: Some(cfg.pub_key),
                    builder_index: state.wallets[idx].builder_index,
                    pubkey: self.wallets[idx].pubkey,
                    available_stake_gwei: state.available_stake_gwei(idx, slot, now).unwrap_or(0),
                })
            })
            .collect();

        BidCapsResponse { slot, state_slot: state.state_slot, relay, mapped_wallets }
    }
}

#[cfg(test)]
mod tests {
    use helix_common::{BuilderInfo, beacon::types::BeaconBuilder};
    use helix_types::{
        BidTrace, ExecutionPayloadGloas, GloasBidSubmission, GloasBidTrace,
        SignedBidSubmissionGloas, TestRandomSeed, get_fixed_secret,
    };
    use ssz::Encode;

    use super::*;

    const GWEI: u64 = 1_000_000_000;

    fn keypair(i: usize) -> BlsKeypair {
        let sk = get_fixed_secret(i);
        BlsKeypair::from_components(sk.public_key(), sk)
    }

    fn summary(kp: &BlsKeypair, index: u64, status: BuilderStatus, balance: u64) -> BuilderSummary {
        BuilderSummary {
            index,
            status,
            builder: BeaconBuilder {
                pubkey: BlsPublicKeyBytes::from(kp.pk.serialize()),
                version: 0,
                balance,
            },
        }
    }

    fn unsigned_bid_on(slot: u64, parent_block_root: B256) -> Vec<u8> {
        let mut payload = ExecutionPayloadGloas::default();
        payload.slot_number = Slot::new(slot);
        let sub = SignedBidSubmissionGloas {
            message: GloasBidTrace { trace: BidTrace::test_random(), parent_block_root },
            execution_payload: std::sync::Arc::new(payload),
            blobs_bundle: Default::default(),
            execution_requests: Default::default(),
            signature: Default::default(),
        };
        GloasBidSubmission::from_ssz_bytes(sub.as_ssz_bytes().into()).unwrap().unsigned_bid(
            alloy_primitives::Address::ZERO,
            0,
            0,
        )
    }

    #[test]
    fn standings_commitments_pruning_parent_check_and_stalled_expiry() {
        let chain_info = ChainInfo::default();
        let relay_kp = keypair(0);
        let identity = GloasBuilderIdentity::new(relay_kp.clone());
        let t0 = Instant::now();
        let (b100, s100) = (B256::repeat_byte(0x10), B256::repeat_byte(0xa0));
        let (b101, s101) = (B256::repeat_byte(0x11), B256::repeat_byte(0xa1));
        let (b101_reorg, s101_reorg) = (B256::repeat_byte(0x12), B256::repeat_byte(0xa2));

        let builders = [summary(&relay_kp, 21, BuilderStatus::Active, 13 * GWEI)];
        let payments = [BuilderPendingPayment {
            withdrawal: BuilderPendingWithdrawal { amount: 2 * GWEI, builder_index: 21 },
        }];
        let withdrawals = [BuilderPendingWithdrawal { amount: GWEI, builder_index: 21 }];
        // 13 - 1 (min_deposit) - 2 (payment) - 1 (withdrawal) = 9 ETH.
        identity.update_standings_at(100, b100, s100, &builders, &payments, &withdrawals, GWEI, t0);

        // Bid with mismatched parent_block_root is refused before signing.
        assert!(
            identity
                .sign_bid_for_at(
                    &unsigned_bid_on(101, b101),
                    GloasBidType::TrustlessFull,
                    &BlsPublicKeyBytes::ZERO,
                    U256::from(GWEI) * U256::from(GWEI),
                    &chain_info,
                    t0,
                )
                .is_err()
        );

        let bid_101 = unsigned_bid_on(101, b100);
        identity
            .sign_bid_for_at(
                &bid_101,
                GloasBidType::TrustlessFull,
                &BlsPublicKeyBytes::ZERO,
                U256::from(6 * GWEI) * U256::from(GWEI),
                &chain_info,
                t0,
            )
            .expect("sign 6 ETH for slot 101");

        // Same slot (101) can use full 9 ETH; next slot (102) sees 3 ETH left.
        assert!(
            identity
                .validate_trustless_stake_at(
                    GloasBidType::TrustlessFull,
                    &BlsPublicKeyBytes::ZERO,
                    101,
                    9 * GWEI,
                    t0
                )
                .is_ok()
        );
        assert!(
            identity
                .validate_trustless_stake_at(
                    GloasBidType::TrustlessFull,
                    &BlsPublicKeyBytes::ZERO,
                    102,
                    3 * GWEI,
                    t0
                )
                .is_ok()
        );
        assert!(matches!(
            identity.validate_trustless_stake_at(GloasBidType::TrustlessFull, &BlsPublicKeyBytes::ZERO, 102, 3 * GWEI + 1, t0),
            Err(BlockValidationError::BidExceedsRelayAvailableStake { available_gwei, .. }) if available_gwei == 3 * GWEI
        ));

        // Older state_slot update is ignored; advancing to 101 prunes slot 101's commitment.
        identity.update_standings_at(99, B256::repeat_byte(0x09), s100, &[], &[], &[], GWEI, t0);
        assert_eq!(identity.bid_caps_at(102, true, None, t0).state_slot, 100);
        identity.update_standings_at(101, b101, s101, &builders, &payments, &withdrawals, GWEI, t0);
        assert_eq!(identity.bid_caps_at(102, true, None, t0).relay.available_stake_gwei, 9 * GWEI);

        // Repeated reads of the same (state_slot, block_root, state_root) must NOT extend TTL.
        let half_ttl = t0 + STAKE_TTL / 2;
        identity.update_standings_at(
            101,
            b101,
            s101,
            &builders,
            &payments,
            &withdrawals,
            GWEI,
            half_ttl,
        );
        let expired = t0 + STAKE_TTL + Duration::from_secs(1);
        assert_eq!(identity.bid_caps_at(102, true, None, expired).relay.available_stake_gwei, 0);
        assert!(matches!(
            identity.validate_trustless_stake_at(
                GloasBidType::TrustlessFull,
                &BlsPublicKeyBytes::ZERO,
                102,
                1,
                expired
            ),
            Err(BlockValidationError::RelayStakeNotActive)
        ));
        assert!(
            identity
                .sign_bid_for_at(
                    &unsigned_bid_on(102, b101),
                    GloasBidType::TrustlessFull,
                    &BlsPublicKeyBytes::ZERO,
                    U256::from(GWEI) * U256::from(GWEI),
                    &chain_info,
                    expired
                )
                .is_err()
        );
        assert!(identity.is_managed_builder_index(21));

        // Same-slot reorg with a new (block_root, state_root) refreshes TTL and parent check.
        identity.update_standings_at(
            101,
            b101_reorg,
            s101_reorg,
            &builders,
            &payments,
            &withdrawals,
            GWEI,
            expired,
        );
        assert_eq!(
            identity.bid_caps_at(102, true, None, expired).relay.available_stake_gwei,
            9 * GWEI
        );
        assert!(
            identity
                .sign_bid_for_at(
                    &unsigned_bid_on(102, b101_reorg),
                    GloasBidType::TrustlessFull,
                    &BlsPublicKeyBytes::ZERO,
                    U256::from(GWEI) * U256::from(GWEI),
                    &chain_info,
                    expired,
                )
                .is_ok()
        );
    }

    #[test]
    fn under_reserve_and_partial_inactive_block_signing_but_keep_reveal() {
        let (relay_kp, mapped_kp) = (keypair(0), keypair(2));
        let sub = BlsPublicKeyBytes::from([10u8; 48]);
        let identity =
            GloasBuilderIdentity::with_mapped(relay_kp.clone(), vec![(sub, mapped_kp.clone())]);
        let t0 = Instant::now();

        // Exact reserve (balance == min_deposit + payment) -> Some(0), trusted signing allowed.
        let builders = [
            summary(&relay_kp, 21, BuilderStatus::Active, 3 * GWEI),
            summary(&mapped_kp, 62, BuilderStatus::Active, 5 * GWEI),
        ];
        let payments = [BuilderPendingPayment {
            withdrawal: BuilderPendingWithdrawal { amount: 2 * GWEI, builder_index: 21 },
        }];
        identity.update_standings_at(
            10,
            B256::repeat_byte(0x01),
            B256::repeat_byte(0x02),
            &builders,
            &payments,
            &[],
            GWEI,
            t0,
        );
        assert_eq!(identity.builder_index(), Some(21));

        // 1 gwei below reserve -> None, trusted signing blocked while reveal stays managed.
        let under = [BuilderPendingPayment {
            withdrawal: BuilderPendingWithdrawal { amount: 2 * GWEI + 1, builder_index: 21 },
        }];
        identity.update_standings_at(
            11,
            B256::repeat_byte(0x03),
            B256::repeat_byte(0x04),
            &builders,
            &under,
            &[],
            GWEI,
            t0,
        );
        assert_eq!(identity.builder_index(), None);
        assert!(identity.is_managed_builder_index(21));

        // Partial beacon response cannot restore trusted signing after a reserve failure and does
        // not disturb mapped wallets.
        identity.apply_partial_relay_builders(&builders, GWEI);
        assert_eq!(identity.builder_index(), None);
        assert_eq!(identity.bid_caps_at(12, true, None, t0).relay.available_stake_gwei, 0);
        assert!(
            identity
                .validate_trustless_stake_at(GloasBidType::TrustlessPartial, &sub, 12, 4 * GWEI, t0)
                .is_ok()
        );

        // Complete snapshot covering reserve restores trusted signing; an inactive partial response
        // clears trusted signing immediately while keeping reveal identity and mapped wallets.
        identity.update_standings_at(
            12,
            B256::repeat_byte(0x05),
            B256::repeat_byte(0x06),
            &builders,
            &payments,
            &[],
            GWEI,
            t0,
        );
        assert_eq!(identity.builder_index(), Some(21));

        let inactive_relay = [
            summary(&relay_kp, 21, BuilderStatus::Exited, 3 * GWEI),
            summary(&mapped_kp, 99, BuilderStatus::Active, 5 * GWEI),
        ];
        identity.apply_partial_relay_builders(&inactive_relay, GWEI);
        assert_eq!(identity.builder_index(), None);
        assert!(identity.is_managed_builder_index(21));
        // Mapped wallet's index was not mixed by the partial response.
        assert!(identity.is_managed_builder_index(62));
        assert!(!identity.is_managed_builder_index(99));
    }

    #[test]
    fn shared_mapped_wallet_deduplicates_stake_and_filters_caps() {
        let chain_info = ChainInfo::default();
        let (relay_kp, mapped_kp) = (keypair(0), keypair(2));
        let (sub_a, sub_b, unmapped) = (
            BlsPublicKeyBytes::from([10u8; 48]),
            BlsPublicKeyBytes::from([11u8; 48]),
            BlsPublicKeyBytes::from([12u8; 48]),
        );
        let identity = GloasBuilderIdentity::with_mapped(relay_kp.clone(), vec![
            (sub_a, mapped_kp.clone()),
            (sub_b, mapped_kp.clone()),
        ]);
        assert_eq!(identity.all_staked_pubkeys().len(), 2);

        let head_root = B256::repeat_byte(0x20);
        identity.update_standings(
            200,
            head_root,
            B256::repeat_byte(0x21),
            &[
                summary(&relay_kp, 21, BuilderStatus::Active, 6_000),
                summary(&mapped_kp, 62, BuilderStatus::Active, 9_000),
            ],
            &[],
            &[],
            1_000,
        );

        assert!(matches!(
            identity.validate_trustless_stake(GloasBidType::TrustlessPartial, &unmapped, 201, 1),
            Err(BlockValidationError::NoMappedGloasWallet)
        ));

        let (signed, bid_root) = identity
            .sign_bid_for(
                &unsigned_bid_on(201, head_root),
                GloasBidType::TrustlessPartial,
                &sub_a,
                U256::from(5_000u64) * U256::from(GWEI),
                &chain_info,
            )
            .expect("sign mapped bid");
        assert_eq!(bid_root, gloas::bid_root(&signed[100..]));
        assert_eq!(u64::from_le_bytes(signed[100 + 156..100 + 164].try_into().unwrap()), 62);
        let domain = chain_info.domain_at(Domain::BeaconBuilder, Slot::new(201));
        assert!(
            gloas::bls_verify(
                &mapped_kp.pk.serialize(),
                &signed[4..100],
                gloas::signing_root(bid_root, domain),
            )
            .is_ok()
        );

        // sub_b shares mapped_kp's 8_000 spendable stake -> 3_000 remaining for slot 202.
        assert!(
            identity
                .validate_trustless_stake(GloasBidType::TrustlessPartial, &sub_b, 202, 3_000)
                .is_ok()
        );
        assert!(matches!(
            identity.validate_trustless_stake(GloasBidType::TrustlessPartial, &sub_b, 202, 3_001),
            Err(BlockValidationError::BidExceedsSpendableStake { available_gwei: 3_000, .. })
        ));
        assert!(identity.is_managed_builder_index(21) && identity.is_managed_builder_index(62));

        let auth = [BuilderConfig { pub_key: sub_b, builder_info: BuilderInfo::default() }];
        let caps = identity.bid_caps(202, true, Some(&auth));
        assert_eq!(caps.relay.available_stake_gwei, 5_000);
        assert_eq!(caps.mapped_wallets.len(), 1);
        assert_eq!(caps.mapped_wallets[0].builder_pubkey, Some(sub_b));
        assert_eq!(caps.mapped_wallets[0].available_stake_gwei, 3_000);
        assert_eq!(identity.bid_caps(202, false, None).relay.available_stake_gwei, 0);
    }
}
