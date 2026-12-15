use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Instant,
};

use ethrex_common::{
    Address, H256,
    types::{AccountInfo, AccountUpdate, Block, Receipt, TxKind, requests::Requests},
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::db::{CachingDatabase, Database, gen_db::TxReads};
use helix_common::simulator::TxDetail;
use rustc_hash::FxHashMap;

use crate::{
    convert::{aaddr, au256, b256},
    merge::{
        effects::{EffectCache, OwnReceipt},
        state::{BlockState, EngineVm, KeyTable},
    },
    metrics,
    validation::error::ValidationError,
};

pub type Executed = (Vec<Receipt>, Vec<Requests>, u64, Vec<TxDetail>, Vec<AccountUpdate>);

pub struct Sessions {
    slots: Box<[Mutex<Option<Session>>]>,
}

pub struct Session {
    key: (Address, H256),
    last_used: Instant,
    keys: KeyTable,
    state: BlockState,
    effects: EffectCache,
    vm: EngineVm,
    reads: TxReads,
    tx_ids: FxHashMap<H256, u32>,
    own: Vec<OwnReceipt>,
}

impl Sessions {
    pub fn new(count: usize) -> Sessions {
        Sessions { slots: (0..count).map(|_| Mutex::new(None)).collect() }
    }

    pub fn checkout(
        &self,
        coinbase: Address,
        parent: H256,
        db: &Arc<CachingDatabase>,
    ) -> Option<MutexGuard<'_, Option<Session>>> {
        let key = (coinbase, parent);
        let mut pick: Option<MutexGuard<'_, Option<Session>>> = None;
        for slot in &self.slots {
            let Ok(guard) = slot.try_lock() else { continue };
            if guard.as_ref().is_some_and(|s| s.key == key) {
                pick = Some(guard);
                break;
            }
            let older = |g: &Option<Session>| g.as_ref().map(|s| s.last_used);
            if pick.as_ref().is_none_or(|p| older(&guard) < older(p)) {
                pick = Some(guard);
            }
        }
        let mut guard = pick?;
        let db: Arc<dyn Database> = db.clone();
        match guard.as_mut() {
            Some(session) if session.key == key => {}
            Some(session) => {
                session.keys.reset(db);
                session.effects.clear();
                session.tx_ids.clear();
                session.key = key;
            }
            None => {
                *guard = Some(Session {
                    key,
                    last_used: Instant::now(),
                    keys: KeyTable::new(db),
                    state: BlockState::default(),
                    effects: EffectCache::default(),
                    vm: EngineVm::default(),
                    reads: TxReads::default(),
                    tx_ids: FxHashMap::default(),
                    own: Vec::new(),
                })
            }
        }
        if let Some(session) = guard.as_mut() {
            session.last_used = Instant::now();
        }
        Some(guard)
    }
}

impl Session {
    pub fn execute(&mut self, block: &Block) -> Result<Executed, ValidationError> {
        let execution = |e: &dyn ToString| ValidationError::Execution(e.to_string());
        let header = &block.header;
        let (keys, state, vm) = (&mut self.keys, &mut self.state, &mut self.vm);
        self.effects.reset_for(header);
        state.reset();
        let coinbase = keys.intern_account(header.coinbase).map_err(|e| execution(&e))?;

        let t = Instant::now();
        let (ran, _) = vm.run(keys, state, false, |evm| evm.apply_system_calls(header));
        ran.map_err(|e| execution(&e))?;
        state.absorb_run(keys, &vm.evm.db).map_err(|e| execution(&e))?;
        state.clear_undo();
        let t = metrics::sim_lap("system_calls", t);
        let transactions = block
            .body
            .get_transactions_with_sender(&NativeCrypto)
            .map_err(|e| ValidationError::Execution(format!("could not recover senders: {e}")))?;
        let t = metrics::sim_lap("sender_recovery", t);

        let mut receipts = Vec::with_capacity(transactions.len());
        let mut tx_details = Vec::with_capacity(transactions.len());
        let (mut gas_used, mut hits) = (0, 0);
        for (tx, sender) in transactions {
            if tx.gas_limit() > header.gas_limit.saturating_sub(gas_used) {
                return Err(ValidationError::Execution(format!(
                    "gas allowance exceeded: used {gas_used} + tx limit {} > block limit {}",
                    tx.gas_limit(),
                    header.gas_limit
                )));
            }
            let hash = tx.hash(&NativeCrypto);
            let next = self.tx_ids.len() as u32;
            let id = *self.tx_ids.entry(hash).or_insert(next);
            let before = state.account(keys, coinbase).balance;
            let at = state.checkpoint();

            let replayed = self.effects.find_replayable(id, keys, state, coinbase).and_then(|ix| {
                let gas = self.effects.replay(ix, keys, state, coinbase);
                if gas.is_none() {
                    state.undo_to(at);
                }
                Some((ix, gas?))
            });
            let receipt = match replayed {
                Some((ix, gas)) => {
                    hits += 1;
                    gas_used += gas.spent;
                    let mut receipt = self.effects.receipt(ix).0.clone();
                    receipt.cumulative_gas_used = gas_used;
                    receipt
                }
                None => {
                    let reads = &mut self.reads;
                    reads.accounts.clear();
                    reads.slots.clear();
                    reads.balances.clear();
                    reads.floors.clear();
                    reads.coinbase_address = false;
                    let (ran, _) = vm.run(keys, state, false, |evm| {
                        evm.db.tx_reads = Some(std::mem::take(reads));
                        let ran = evm.execute_tx(tx, header, &mut gas_used, sender);
                        *reads = evm.db.tx_reads.take().unwrap_or_default();
                        ran
                    });
                    let (receipt, report) = ran.map_err(|e| execution(&e))?;
                    state.absorb_run(keys, &vm.evm.db).map_err(|e| execution(&e))?;
                    let gas = crate::merge::effects::Gas {
                        spent: report.gas_spent,
                        regular: report.gas_used.saturating_sub(report.state_gas_used),
                        state: report.state_gas_used,
                    };
                    let own = &mut self.own;
                    own.clear();
                    let ix = self.effects.record(
                        id, gas, keys, state, at, reads, coinbase, before, receipt, None, own,
                    );
                    match own.pop() {
                        Some((receipt, _, _)) => receipt,
                        None => self.effects.receipt(ix).0.clone(),
                    }
                }
            };
            state.clear_undo();
            receipts.push(receipt);

            let after = state.account(keys, coinbase).balance;
            tx_details.push(TxDetail {
                hash: b256(hash),
                sender: aaddr(sender),
                nonce: tx.nonce(),
                to: match tx.to() {
                    TxKind::Call(to) => Some(aaddr(to)),
                    TxKind::Create => None,
                },
                builder_payment: au256(after.saturating_sub(before)),
                builder_spend: au256(before.saturating_sub(after)),
            });
        }
        metrics::sim_tx_reuse(hits, receipts.len() - hits);
        let t = metrics::sim_lap("txs", t);

        let (ran, _) = vm.run(keys, state, false, |evm| {
            let requests = evm.extract_requests(&receipts, header)?;
            if let Some(withdrawals) = &block.body.withdrawals {
                evm.process_withdrawals(withdrawals)?;
            }
            Ok::<_, ethrex_vm::EvmError>(requests)
        });
        let requests = ran.map_err(|e| execution(&e))?;
        state.absorb_run(keys, &vm.evm.db).map_err(|e| execution(&e))?;
        state.clear_undo();
        metrics::sim_lap("requests_withdrawals", t);

        Ok((receipts, requests, gas_used, tx_details, self.account_updates()))
    }

    fn account_updates(&self) -> Vec<AccountUpdate> {
        let (keys, state) = (&self.keys, &self.state);
        let mut updates = Vec::new();
        let mut by_address = FxHashMap::default();
        for (id, now) in state.changed_accounts(keys) {
            let (address, parent) = keys.parent_account(id);
            by_address.insert(address, updates.len());
            updates.push(AccountUpdate {
                address,
                removed: now.is_empty() && !parent.is_empty(),
                info: Some(AccountInfo {
                    code_hash: now.code_hash,
                    balance: now.balance,
                    nonce: now.nonce,
                }),
                code: (now.code_hash != parent.code_hash)
                    .then(|| keys.deployed_code(now.code_hash).cloned())
                    .flatten(),
                ..Default::default()
            });
        }
        for (id, value) in state.changed_slots(keys) {
            let (address, key, _) = keys.parent_slot(id);
            let ix = *by_address.entry(address).or_insert_with(|| {
                updates.push(AccountUpdate { address, ..Default::default() });
                updates.len() - 1
            });
            updates[ix].added_storage.insert(key, value);
        }
        updates
    }
}
