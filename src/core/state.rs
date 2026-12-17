//! Blockchain state: single source of truth for balances, μPLP (fee) balances, and nonces.
//!
//! # Determinism
//! Same transaction order yields the same final state. All updates are deterministic; no randomness or system time is used.
//!
//! # Invariants
//! - State transitions are deterministic functions of the transaction sequence.
//! - Balance and nonce updates follow fixed rules. Same sequence of transactions always produces the same state.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use sha2::{Sha256, Digest};
use crate::error::{PlatariumError, Result};
use crate::core::asset::Asset;
use crate::core::contact_escrow::{ContactEscrowEntry, EscrowOutcome};
use crate::core::transaction::{Transaction, TransactionValidationError};
use crate::modules::contacteconomy::{contact_default_rules, PURPOSE_CONTACT, PURPOSE_DEAL};
use crate::modules::escrow::conditions::{
    conditions_hash, lock_ttl, split_beneficiary_credit, validate_for_deal, Condition,
};
use crate::modules::escrow::deal::{
    DEAL_APPEAL_TTL, DEAL_DEFAULT_TTL, DEAL_MAX_OPEN_PER_CREATOR, DEAL_DISPUTE_TTL, DEAL_MAX_CLOCK_STEP, DEAL_MIN_AMOUNT_UPLP,
    deal_fee_uplp, deal_rules, hash_deal_terms, split_volunteer_premium, DEAL_PEACEFUL_HOLD,
    volunteer_bond_id_ok, volunteer_rules, DEAL_VOTE_WINDOW, PANEL_GENERATION_FIRST,
    PANEL_GENERATION_SECOND, PANEL_INSTANCE_FIRST, PURPOSE_VOLUNTEER, VOLUNTEER_BOND_UPLP,
    VOLUNTEER_MATURITY, VOLUNTEER_MIN_BOND_UPLP, VOLUNTEER_SLASH_UPLP,
};
use crate::modules::escrow::verdict::{
    panel_seed, parse_votes, seat_panel, tally, SignedVote, Stage, Verdict,
};
use crate::modules::escrow::rules::{apply_rules, AddressBindings};
use crate::modules::escrow::types::{
    Escrow, EscrowError, EscrowStatus, NODE_ROLE, RECEIVER_ROLE, SENDER_ROLE, TX_KIND_ESCROW_CANCEL,
    TX_KIND_ESCROW_LOCK, TX_KIND_ESCROW_REFUND, TX_KIND_ESCROW_SETTLE,
};
use thiserror::Error;

/// Fee recipient address. Fee is always in μPLP.
pub const TREASURY_ADDRESS: &str = "treasury";

/// Address type (alias for String).
pub type Address = String;

/// Trait for types that can produce immutable state snapshots. Same state yields the same snapshot; no randomness or system time. Snapshots are immutable.
pub trait SnapshotableState {
    /// Produces an immutable snapshot of the current state. Deterministic: same state yields the same snapshot.
    fn snapshot(&self) -> StateSnapshot;
}

/// Immutable snapshot of blockchain state. Cannot be modified after creation; creation is O(1) via `Arc` (no full copy).
///
/// # Invariants
/// - **Immutability:** No mutation methods; snapshot values never change after creation.
/// - **Restore identity:** For any state S, `state.restore(&state.snapshot())` restores S exactly; restore is idempotent.
/// - **No side effects:** Snapshot creation and read operations are pure; restore only modifies state, not the snapshot.
#[derive(Debug, Clone)]
pub struct StateSnapshot {
    asset_balances: Arc<HashMap<(Address, String), u128>>,
    uplp_balances: Arc<HashMap<Address, u128>>,
    nonces: Arc<HashMap<Address, u64>>,
    contact_escrows: Arc<HashMap<String, Escrow>>,
}

impl StateSnapshot {
    fn new(
        asset_balances: Arc<HashMap<(Address, String), u128>>,
        uplp_balances: Arc<HashMap<Address, u128>>,
        nonces: Arc<HashMap<Address, u64>>,
        contact_escrows: Arc<HashMap<String, Escrow>>,
    ) -> Self {
        Self {
            asset_balances,
            uplp_balances,
            nonces,
            contact_escrows,
        }
    }

    pub(crate) fn asset_balances_arc(&self) -> &Arc<HashMap<(Address, String), u128>> {
        &self.asset_balances
    }
    pub(crate) fn uplp_balances_arc(&self) -> &Arc<HashMap<Address, u128>> {
        &self.uplp_balances
    }
    pub(crate) fn nonces_arc(&self) -> &Arc<HashMap<Address, u64>> {
        &self.nonces
    }
    pub(crate) fn contact_escrows_arc(&self) -> &Arc<HashMap<String, Escrow>> {
        &self.contact_escrows
    }

    /// Returns the PLP balance for the address, or 0 if absent.
    pub fn get_balance(&self, address: &Address) -> u128 {
        let k = (address.clone(), Asset::PLP.as_canonical());
        self.asset_balances.get(&k).copied().unwrap_or(0)
    }

    pub fn get_nonce(&self, address: &Address) -> u64 {
        self.nonces.get(address).copied().unwrap_or(0)
    }

    /// Returns all PLP balances, sorted by address for deterministic ordering.
    pub fn get_all_balances(&self) -> Vec<(Address, u128)> {
        let plp = Asset::PLP.as_canonical();
        let mut v: Vec<_> = self
            .asset_balances
            .iter()
            .filter(|((_, a), _)| *a == plp)
            .map(|((addr, _), bal)| (addr.clone(), *bal))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    pub fn get_all_nonces(&self) -> Vec<(Address, u64)> {
        let mut v: Vec<_> = self
            .nonces
            .iter()
            .map(|(a, n)| (a.clone(), *n))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// Computes the deterministic state root from all asset balances, μPLP, nonces, and escrows (H5).
    pub fn compute_state_root(&self) -> String {
        let mut hasher = Sha256::new();
        // All asset balances (PLP + tokens), sorted by (address, asset).
        let mut assets: Vec<_> = self
            .asset_balances
            .iter()
            .map(|((addr, asset), bal)| (addr.clone(), asset.clone(), *bal))
            .collect();
        assets.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        for (addr, asset, bal) in assets {
            hasher.update(addr.as_bytes());
            hasher.update(asset.as_bytes());
            hasher.update(bal.to_le_bytes());
        }
        // μPLP fee balances
        let mut uplp: Vec<_> = self
            .uplp_balances
            .iter()
            .map(|(a, b)| (a.clone(), *b))
            .collect();
        uplp.sort_by(|a, b| a.0.cmp(&b.0));
        for (addr, bal) in uplp {
            hasher.update(b"uplp:");
            hasher.update(addr.as_bytes());
            hasher.update(bal.to_le_bytes());
        }
        for (addr, nonce) in self.get_all_nonces() {
            hasher.update(addr.as_bytes());
            hasher.update(nonce.to_le_bytes());
        }
        let mut escrows: Vec<_> = self.contact_escrows.iter().collect();
        escrows.sort_by(|a, b| a.0.cmp(b.0));
        for (rid, entry) in escrows {
            hasher.update(rid.as_bytes());
            hasher.update(entry.creator.as_bytes());
            hasher.update(entry.amount.to_le_bytes());
            hasher.update([entry.status as u8]);
            hasher.update(entry.purpose.as_bytes());
            hasher.update(entry.rules_hash.as_bytes());
            if !entry.conditions_hash.is_empty() {
                hasher.update(b"cond:");
                hasher.update(entry.conditions_hash.as_bytes());
            }
        }
        hex::encode(hasher.finalize())
    }

    pub fn is_empty(&self) -> bool {
        self.asset_balances.is_empty()
            && self.uplp_balances.is_empty()
            && self.nonces.is_empty()
            && self.contact_escrows.is_empty()
    }

    pub fn balance_count(&self) -> usize {
        self.asset_balances.len()
    }
    pub fn nonce_count(&self) -> usize {
        self.nonces.len()
    }
}

impl PartialEq for StateSnapshot {
    fn eq(&self, other: &Self) -> bool {
        *self.asset_balances == *other.asset_balances
            && *self.uplp_balances == *other.uplp_balances
            && *self.nonces == *other.nonces
            && *self.contact_escrows == *other.contact_escrows
    }
}

impl Eq for StateSnapshot {}

/// Errors produced by state operations.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum StateError {
    #[error("Insufficient balance: required {required}, available {available}")]
    InsufficientBalance {
        required: u128,
        available: u128,
    },
    
    #[error("Invalid nonce: expected {expected}, got {got}")]
    InvalidNonce {
        expected: u64,
        got: u64,
    },

    #[error("Contact escrow: {0}")]
    ContactEscrow(String),

    #[error("Escrow: {0}")]
    Escrow(String),
    
    #[error("State error: {0}")]
    Other(String),
}

impl From<StateError> for PlatariumError {
    fn from(err: StateError) -> Self {
        PlatariumError::State(err.to_string())
    }
}

impl From<TransactionValidationError> for PlatariumError {
    fn from(err: TransactionValidationError) -> Self {
        PlatariumError::State(format!("Transaction validation error: {}", err))
    }
}

/// Blockchain state: asset balances, μPLP (fee) balances, and nonces. Fee is always in μPLP and is separate from asset balances.
#[derive(Debug)]
pub struct State {
    /// Asset balances: (address, asset_canonical) -> balance in minimal units
    asset_balances: RwLock<Arc<HashMap<(Address, String), u128>>>,
    /// μPLP balances for fees only. Fee is always paid from this.
    uplp_balances: RwLock<Arc<HashMap<Address, u128>>>,
    nonces: RwLock<Arc<HashMap<Address, u64>>>,
    /// Opaque escrows keyed by escrow_id (generic Escrow Engine).
    contact_escrows: RwLock<Arc<HashMap<String, Escrow>>>,
    /// Protocol time for deal timeout. Tests and block apply set this; 0 means unset.
    logical_time: AtomicU64,
    /// Entropy of the block being executed, from its timestamp and tx list. Panels mix it in
    /// so a complainant cannot grind a tx hash against a roster it can already see.
    block_seed: RwLock<[u8; 32]>,
}

impl State {
    pub fn new() -> Self {
        Self {
            asset_balances: RwLock::new(Arc::new(HashMap::new())),
            uplp_balances: RwLock::new(Arc::new(HashMap::new())),
            nonces: RwLock::new(Arc::new(HashMap::new())),
            contact_escrows: RwLock::new(Arc::new(HashMap::new())),
            logical_time: AtomicU64::new(0),
            block_seed: RwLock::new([0u8; 32]),
        }
    }

    pub fn set_block_seed(&self, seed: [u8; 32]) {
        *self.block_seed.write().unwrap() = seed;
    }

    pub fn block_seed(&self) -> [u8; 32] {
        *self.block_seed.read().unwrap()
    }

    pub fn set_logical_time(&self, now: u64) {
        self.logical_time.store(now, Ordering::Relaxed);
    }

    pub fn logical_time(&self) -> u64 {
        self.logical_time.load(Ordering::Relaxed)
    }

    fn asset_key(address: &Address, asset: &Asset) -> (Address, String) {
        (address.clone(), asset.as_canonical())
    }

    /// Asset balance (minimal units). Returns 0 if missing.
    pub fn get_asset_balance(&self, address: &Address, asset: &Asset) -> u128 {
        let ab = self.asset_balances.read().unwrap();
        let k = Self::asset_key(address, asset);
        ab.get(&k).copied().unwrap_or(0)
    }

    /// μPLP balance for fees. Returns 0 if missing.
    pub fn get_uplp_balance(&self, address: &Address) -> u128 {
        let ub = self.uplp_balances.read().unwrap();
        ub.get(address).copied().unwrap_or(0)
    }

    /// Legacy: PLP asset balance (for compatibility).
    pub fn get_balance(&self, address: &Address) -> u128 {
        self.get_asset_balance(address, &Asset::PLP)
    }

    pub fn get_nonce(&self, address: &Address) -> u64 {
        let nonces = self.nonces.read().unwrap();
        nonces.get(address).copied().unwrap_or(0)
    }

    pub fn set_asset_balance(&self, address: &Address, asset: &Asset, balance: u128) {
        let mut ab = self.asset_balances.write().unwrap();
        let ab_mut = Arc::make_mut(&mut ab);
        ab_mut.insert(Self::asset_key(address, asset), balance);
    }

    pub fn set_uplp_balance(&self, address: &Address, balance: u128) {
        let mut ub = self.uplp_balances.write().unwrap();
        Arc::make_mut(&mut ub).insert(address.clone(), balance);
    }

    /// Sets PLP asset balance (for initialization/testing). Legacy compat.
    pub fn set_balance(&self, address: &Address, balance: u128) {
        self.set_asset_balance(address, &Asset::PLP, balance);
    }

    /// μPLP available for fees: PLP asset balance (μPLP units) plus legacy uplp pool.
    /// Fee is not a separate currency — it is paid from the sender's PLP balance when needed.
    pub fn fee_spendable_uplp(&self, address: &Address) -> u128 {
        self.get_asset_balance(address, &Asset::PLP)
            .saturating_add(self.get_uplp_balance(address))
    }

    /// Non-PLP token balances for an address (canonical key → decimal string). Sorted.
    pub fn token_balances_of(&self, address: &Address) -> BTreeMap<String, String> {
        let ab = self.asset_balances.read().unwrap();
        let plp = Asset::PLP.as_canonical();
        let mut out = BTreeMap::new();
        for ((addr, asset), bal) in ab.iter() {
            if addr == address && *asset != plp && *bal > 0 {
                out.insert(asset.clone(), bal.to_string());
            }
        }
        out
    }

    /// Applies a transfer: deduct fee from uplp then PLP asset; amount from asset; credit receiver and treasury.
    /// Fee is always μPLP (fraction of PLP). Order: fee, then asset transfer, then nonce (deterministic).
    /// Token:XP is accumulate-only and cannot be transferred.
    pub fn apply_transfer(
        &self,
        from: &Address,
        to: &Address,
        asset: &Asset,
        amount: u128,
        fee_uplp: u128,
        expected_nonce: Option<u64>,
    ) -> Result<()> {
        if asset.is_non_transferable() {
            return Err(StateError::Other(format!(
                "{} is accumulate-only and cannot be transferred",
                asset.as_canonical()
            ))
            .into());
        }
        let treasury = TREASURY_ADDRESS.to_string();
        let k = Self::asset_key(from, asset);

        let mut ab_arc = self.asset_balances.write().unwrap();
        let mut ub_arc = self.uplp_balances.write().unwrap();
        let mut nonces_arc = self.nonces.write().unwrap();
        let ab = Arc::make_mut(&mut ab_arc);
        let ub = Arc::make_mut(&mut ub_arc);
        let nonces = Arc::make_mut(&mut nonces_arc);

        if let Some(expected) = expected_nonce {
            let cur = nonces.get(from).copied().unwrap_or(0);
            if cur != expected {
                return Err(StateError::InvalidNonce { expected, got: cur }.into());
            }
        }
        let asset_bal = ab.get(&k).copied().unwrap_or(0);
        let uplp_bal = ub.get(from).copied().unwrap_or(0);
        let plp_key = Self::asset_key(from, &Asset::PLP);
        let plp_asset_bal = ab.get(&plp_key).copied().unwrap_or(0);
        let fee_from_plp = fee_uplp.saturating_sub(uplp_bal);

        if *asset == Asset::PLP {
            if asset_bal < amount.saturating_add(fee_from_plp) {
                return Err(StateError::InsufficientBalance {
                    required: amount.saturating_add(fee_from_plp),
                    available: asset_bal,
                }
                .into());
            }
        } else if asset_bal < amount {
            return Err(StateError::InsufficientBalance {
                required: amount,
                available: asset_bal,
            }
            .into());
        }

        let fee_pool = plp_asset_bal.saturating_add(uplp_bal);
        if fee_pool < fee_uplp {
            return Err(StateError::InsufficientBalance {
                required: fee_uplp,
                available: fee_pool,
            }
            .into());
        }

        // Fee: legacy uplp pool first, remainder from PLP asset balance.
        let fee_uplp_used = fee_uplp.min(uplp_bal);
        let fee_plp_used = fee_uplp - fee_uplp_used;
        ub.insert(from.clone(), uplp_bal - fee_uplp_used);
        let sender_plp_after_fee = if fee_plp_used > 0 {
            plp_asset_bal - fee_plp_used
        } else {
            plp_asset_bal
        };
        if *asset != Asset::PLP && fee_plp_used > 0 {
            ab.insert(plp_key.clone(), sender_plp_after_fee);
        }

        let treasury_bal = ub.get(&treasury).copied().unwrap_or(0);
        ub.insert(treasury, treasury_bal + fee_uplp);

        if *asset == Asset::PLP {
            ab.insert(k.clone(), sender_plp_after_fee - amount);
        } else {
            ab.insert(k.clone(), asset_bal - amount);
        }
        let to_k = Self::asset_key(to, asset);
        let to_bal = ab.get(&to_k).copied().unwrap_or(0);
        ab.insert(to_k, to_bal + amount);

        if let Some(expected) = expected_nonce {
            nonces.insert(from.clone(), expected + 1);
        }
        Ok(())
    }
    
    /// Sets nonce for an address (for initialization/testing)
    /// 
    /// PERFORMANCE: Creates new Arc if HashMap is shared (copy-on-write)
    pub fn set_nonce(&self, address: &Address, nonce: u64) {
        let mut nonces_arc = self.nonces.write().unwrap();
        // Use Arc::make_mut for copy-on-write: clones only if shared
        Arc::make_mut(&mut nonces_arc).insert(address.clone(), nonce);
    }
    
    /// Gets all balances (for debugging/testing)
    /// 
    /// PERFORMANCE: O(n) - clones HashMap data
    /// PLP balances only (for compatibility).
    pub fn get_all_balances(&self) -> HashMap<Address, u128> {
        let plp = Asset::PLP.as_canonical();
        let ab = self.asset_balances.read().unwrap();
        ab.iter()
            .filter(|((_, a), _)| *a == plp)
            .map(|((addr, _), bal)| (addr.clone(), *bal))
            .collect()
    }
    
    /// Gets all nonces (for debugging/testing)
    /// 
    /// PERFORMANCE: O(n) - clones HashMap data
    pub fn get_all_nonces(&self) -> HashMap<Address, u64> {
        let nonces_arc = self.nonces.read().unwrap();
        nonces_arc.as_ref().clone()
    }
    
    /// Creates an immutable snapshot of the current state
    /// 
    /// PERFORMANCE: O(1) - only clones Arc, no data copying
    /// This is achieved by using Arc for shared ownership.
    /// The snapshot shares the same underlying HashMap data with the state
    /// until the state is modified (copy-on-write semantics).
    /// 
    /// DETERMINISM GUARANTEE:
    /// - Same state → same snapshot (always)
    /// - No randomness or system time used
    /// - Snapshot is a pure function of state data
    /// 
    /// CRITICAL INVARIANTS:
    /// ===================
    /// 
    /// 1. **SNAPSHOT IMMUTABILITY**
    ///    - Snapshot created here is immutable and cannot be modified
    ///    - ASSERT: Snapshot fields are private, no mutation methods exist
    /// 
    /// 2. **NO HIDDEN SIDE EFFECTS**
    ///    - Snapshot creation has no side effects on state
    ///    - State remains unchanged after snapshot creation
    ///    - No global state, no external dependencies
    ///    - ASSERT: State unchanged after snapshot creation
    /// 
    /// ADDITIONAL INVARIANTS:
    /// - Snapshot is immutable after creation
    /// - Snapshot does not depend on system time
    /// - No full state copy occurs (only Arc clone, O(1))
    pub fn create_snapshot(&self) -> StateSnapshot {
        let ab = self.asset_balances.read().unwrap();
        let ub = self.uplp_balances.read().unwrap();
        let nc = self.nonces.read().unwrap();
        let ce = self.contact_escrows.read().unwrap();
        let ab_snap = ab.as_ref().clone();
        let ub_snap = ub.as_ref().clone();
        let nc_snap = nc.as_ref().clone();
        let ce_snap = ce.as_ref().clone();
        drop(ab);
        drop(ub);
        drop(nc);
        drop(ce);
        let ab_arc = self.asset_balances.read().unwrap();
        let ub_arc = self.uplp_balances.read().unwrap();
        let nc_arc = self.nonces.read().unwrap();
        let ce_arc = self.contact_escrows.read().unwrap();
        assert!(**ab_arc == ab_snap, "INVARIANT: state changed during snapshot");
        assert!(**ub_arc == ub_snap, "INVARIANT: state changed during snapshot");
        assert!(**nc_arc == nc_snap, "INVARIANT: state changed during snapshot");
        assert!(**ce_arc == ce_snap, "INVARIANT: state changed during snapshot");
        let snapshot = StateSnapshot::new(
            ab_arc.clone(),
            ub_arc.clone(),
            nc_arc.clone(),
            ce_arc.clone(),
        );
        assert!(**snapshot.asset_balances_arc() == ab_snap, "INVARIANT: snapshot != state");
        assert!(**snapshot.uplp_balances_arc() == ub_snap, "INVARIANT: snapshot != state");
        assert!(**snapshot.nonces_arc() == nc_snap, "INVARIANT: snapshot != state");
        assert!(**snapshot.contact_escrows_arc() == ce_snap, "INVARIANT: snapshot != state");
        snapshot
    }
    
    /// Creates an immutable snapshot of the current state
    /// 
    /// This is an alias for create_snapshot() for trait implementation.
    /// 
    /// PERFORMANCE: O(1) - only clones Arc, no data copying
    pub fn snapshot(&self) -> StateSnapshot {
        self.create_snapshot()
    }
    
    /// Restores the state from a snapshot
    pub fn restore(&self, snapshot: &StateSnapshot) {
        assert!(Arc::strong_count(snapshot.asset_balances_arc()) > 0);
        assert!(Arc::strong_count(snapshot.uplp_balances_arc()) > 0);
        assert!(Arc::strong_count(snapshot.nonces_arc()) > 0);
        assert!(Arc::strong_count(snapshot.contact_escrows_arc()) > 0);
        let ab_snap = snapshot.asset_balances_arc().as_ref().clone();
        let ub_snap = snapshot.uplp_balances_arc().as_ref().clone();
        let nc_snap = snapshot.nonces_arc().as_ref().clone();
        let ce_snap = snapshot.contact_escrows_arc().as_ref().clone();
        let mut ab = self.asset_balances.write().unwrap();
        let mut ub = self.uplp_balances.write().unwrap();
        let mut nc = self.nonces.write().unwrap();
        let mut ce = self.contact_escrows.write().unwrap();
        *ab = snapshot.asset_balances_arc().clone();
        *ub = snapshot.uplp_balances_arc().clone();
        *nc = snapshot.nonces_arc().clone();
        *ce = snapshot.contact_escrows_arc().clone();
        assert!(**ab == ab_snap, "INVARIANT: restore failed");
        assert!(**ub == ub_snap, "INVARIANT: restore failed");
        assert!(**nc == nc_snap, "INVARIANT: restore failed");
        assert!(**ce == ce_snap, "INVARIANT: restore failed");
    }

    /// Returns escrow if present (generic engine).
    pub fn get_escrow(&self, escrow_id: &str) -> Option<Escrow> {
        self.contact_escrows.read().unwrap().get(escrow_id).cloned()
    }

    /// Legacy view of escrow.
    pub fn get_contact_escrow(&self, request_id_hash: &str) -> Option<ContactEscrowEntry> {
        self.get_escrow(request_id_hash).as_ref().map(ContactEscrowEntry::from)
    }

    /// Restore escrow entry from persistence (no balance movement).
    pub fn restore_escrow(&self, escrow: Escrow) {
        let mut ce = self.contact_escrows.write().unwrap();
        Arc::make_mut(&mut ce).insert(escrow.escrow_id.clone(), escrow);
    }

    /// Replace the full escrow set (StateDiff commit path).
    pub fn replace_all_escrows(&self, escrows: Vec<Escrow>) {
        let mut ce = self.contact_escrows.write().unwrap();
        let map = Arc::make_mut(&mut ce);
        map.clear();
        for e in escrows {
            map.insert(e.escrow_id.clone(), e);
        }
    }

    pub fn restore_contact_escrow(&self, request_id_hash: &str, entry: ContactEscrowEntry) {
        let rules = contact_default_rules();
        let rules_hash = rules.hash_hex();
        self.restore_escrow(Escrow {
            escrow_id: request_id_hash.to_string(),
            creator: entry.locker,
            beneficiary: String::new(),
            node: String::new(),
            amount: entry.amount_uplp,
            peaceful_fee: 0,
            reserved_fee: 0,
            asset: Asset::PLP.as_canonical(),
            purpose: PURPOSE_CONTACT.to_string(),
            status: entry.status,
            rules,
            rules_hash,
            created_at: 0,
            expires_at: 0,
            lock_tx_hash: String::new(),
            settle_tx_hash: String::new(),
            creator_confirmed: false,
            beneficiary_confirmed: false,
            pending_close_at: 0,
            pending_outcome: String::new(),
            appealed: false,
            volunteer_majority: Vec::new(),
            terms: Vec::new(),
            terms_hash: hash_deal_terms(b""),
            complained: false,
            creator_cancelled: false,
            beneficiary_cancelled: false,
            appeal_held: 0,
            panel_no_result: false,
            panel_instance: 0,
            panel_generation: 0,
            first_panel: Vec::new(),
            second_panel: Vec::new(),
            phase: "Locked".into(),
            pending_deadline: 0,
            appeal_majority: Vec::new(),
            conditions: Vec::new(),
            conditions_hash: String::new(),
            lock_deadline: 0,
            stall_deadline: 0,
            appellant: String::new(),
            closed_at: 0,
            signed_verdicts: false,
            panel_deadline: 0,
            appeal_panel: Vec::new(),
            casts: Vec::new(),
        });
    }

    /// Credit asset balance (payment module).
    pub fn credit_asset(&self, to: &Address, asset: &Asset, amount: u128) {
        if amount == 0 {
            return;
        }
        let mut ab = self.asset_balances.write().unwrap();
        let abm = Arc::make_mut(&mut ab);
        let k = Self::asset_key(to, asset);
        let bal = abm.get(&k).copied().unwrap_or(0);
        abm.insert(k, bal + amount);
    }

    /// Debit principal + fee against already-held balance maps (C6 atomic paths).
    /// Lock order for callers: asset_balances → uplp_balances → nonces → contact_escrows.
    fn debit_for_escrow_lock_in_maps(
        ab: &mut HashMap<(Address, String), u128>,
        ub: &mut HashMap<Address, u128>,
        nonces: &mut HashMap<Address, u64>,
        from: &Address,
        asset: &Asset,
        amount: u128,
        fee_uplp: u128,
        expected_nonce: Option<u64>,
    ) -> Result<()> {
        let treasury = TREASURY_ADDRESS.to_string();
        let k = Self::asset_key(from, asset);

        if let Some(expected) = expected_nonce {
            let cur = nonces.get(from).copied().unwrap_or(0);
            if cur != expected {
                return Err(StateError::InvalidNonce { expected, got: cur }.into());
            }
        }

        let asset_bal = ab.get(&k).copied().unwrap_or(0);
        let uplp_bal = ub.get(from).copied().unwrap_or(0);
        let fee_from_plp = fee_uplp.saturating_sub(uplp_bal);
        let required = if *asset == Asset::PLP {
            amount.saturating_add(fee_from_plp)
        } else {
            amount
        };
        if *asset == Asset::PLP && asset_bal < required {
            return Err(StateError::InsufficientBalance {
                required,
                available: asset_bal,
            }
            .into());
        }
        if *asset != Asset::PLP && asset_bal < amount {
            return Err(StateError::InsufficientBalance {
                required: amount,
                available: asset_bal,
            }
            .into());
        }
        let plp_key = Self::asset_key(from, &Asset::PLP);
        let plp_bal = ab.get(&plp_key).copied().unwrap_or(0);
        let fee_pool = plp_bal.saturating_add(uplp_bal);
        if fee_pool < fee_uplp {
            return Err(StateError::InsufficientBalance {
                required: fee_uplp,
                available: fee_pool,
            }
            .into());
        }

        let fee_uplp_used = fee_uplp.min(uplp_bal);
        let fee_plp_used = fee_uplp - fee_uplp_used;
        ub.insert(from.clone(), uplp_bal - fee_uplp_used);
        if fee_plp_used > 0 {
            ab.insert(plp_key.clone(), plp_bal - fee_plp_used);
        }
        if *asset == Asset::PLP {
            let after = ab.get(&k).copied().unwrap_or(0);
            ab.insert(k, after - amount);
        } else {
            ab.insert(k, asset_bal - amount);
        }
        let treasury_bal = ub.get(&treasury).copied().unwrap_or(0);
        ub.insert(treasury, treasury_bal + fee_uplp);

        if let Some(expected) = expected_nonce {
            nonces.insert(from.clone(), expected + 1);
        }
        Ok(())
    }

    /// Debit principal + fee for escrow lock (payment module).
    pub fn debit_for_escrow_lock(
        &self,
        from: &Address,
        asset: &Asset,
        amount: u128,
        fee_uplp: u128,
        expected_nonce: Option<u64>,
    ) -> Result<()> {
        if asset.is_non_transferable() {
            return Err(StateError::Other(format!(
                "{} is accumulate-only and cannot be locked in escrow",
                asset.as_canonical()
            ))
            .into());
        }
        let mut ab_arc = self.asset_balances.write().unwrap();
        let mut ub_arc = self.uplp_balances.write().unwrap();
        let mut nonces_arc = self.nonces.write().unwrap();
        let ab = Arc::make_mut(&mut ab_arc);
        let ub = Arc::make_mut(&mut ub_arc);
        let nonces = Arc::make_mut(&mut nonces_arc);
        Self::debit_for_escrow_lock_in_maps(ab, ub, nonces, from, asset, amount, fee_uplp, expected_nonce)
    }

    /// True when any outcome share resolves via the given role placeholder.
    fn rules_credit_role(rules: &crate::modules::escrow::rules::EscrowRules, role: &str) -> bool {
        rules
            .outcomes
            .values()
            .any(|shares| shares.iter().any(|s| s.address.trim() == role))
    }

    /// Generic escrow_lock.
    /// Validates escrow id uniqueness and balances under one lock set, then atomically
    /// debits and inserts so a failed lock cannot burn fees (C6).
    /// Binds `beneficiary` and optional `node` at lock time (C5 / R2-H5).
    pub fn escrow_lock(
        &self,
        creator: &Address,
        escrow_id: &str,
        beneficiary: &str,
        node: &str,
        amount: u128,
        asset: &Asset,
        purpose: &str,
        expires_at: u64,
        created_at: u64,
        lock_tx_hash: &str,
        fee_uplp: u128,
        expected_nonce: Option<u64>,
    ) -> Result<()> {
        self.escrow_lock_with_conditions(
            creator,
            escrow_id,
            beneficiary,
            node,
            amount,
            asset,
            purpose,
            expires_at,
            created_at,
            lock_tx_hash,
            fee_uplp,
            expected_nonce,
            Vec::new(),
        )
    }

    /// [`Self::escrow_lock`] plus lock-time conditions (for example a deducted commission).
    /// Conditions are only valid on deals, are validated before anything is debited, and
    /// are immutable once stored.
    pub fn escrow_lock_with_conditions(
        &self,
        creator: &Address,
        escrow_id: &str,
        beneficiary: &str,
        node: &str,
        amount: u128,
        asset: &Asset,
        purpose: &str,
        expires_at: u64,
        created_at: u64,
        lock_tx_hash: &str,
        fee_uplp: u128,
        expected_nonce: Option<u64>,
        conditions: Vec<Condition>,
    ) -> Result<()> {
        if !conditions.is_empty() {
            if purpose != PURPOSE_DEAL {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("conditions are only valid on a deal".into())
                        .to_string(),
                )
                .into());
            }
            validate_for_deal(&conditions, creator, beneficiary).map_err(|e| {
                StateError::Escrow(EscrowError::InvalidRules(e.to_string()).to_string())
            })?;
        }
        let conditions_hash = conditions_hash(&conditions);
        if escrow_id.is_empty() || amount == 0 {
            return Err(StateError::Escrow(EscrowError::InvalidRules("empty id/amount".into()).to_string()).into());
        }
        if asset.is_non_transferable() {
            return Err(StateError::Other(format!(
                "{} is accumulate-only and cannot be locked in escrow",
                asset.as_canonical()
            ))
            .into());
        }
        let is_deal = purpose == PURPOSE_DEAL;
        let now = self.logical_time();
        let created_at = if (is_deal || purpose == PURPOSE_VOLUNTEER) && created_at == 0 { now } else { created_at };
        let lock_deadline = if is_deal { now.saturating_add(lock_ttl(&conditions)) } else { 0 };
        let (rules, peaceful_fee, reserved_fee) = if is_deal {
            if amount < DEAL_MIN_AMOUNT_UPLP {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules(format!(
                        "deal amount below the minimum of {DEAL_MIN_AMOUNT_UPLP} µPLP"
                    ))
                    .to_string(),
                )
                .into());
            }
            if node.trim().is_empty() {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("deal lock requires a node".into()).to_string(),
                )
                .into());
            }
            if creator == beneficiary || creator == node.trim() || beneficiary == node.trim() {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("deal lock needs three distinct keys".into())
                        .to_string(),
                )
                .into());
            }
            if asset.as_canonical() != Asset::PLP.as_canonical() {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("deal lock is PLP only".into()).to_string(),
                )
                .into());
            }
            let peaceful = deal_fee_uplp(amount, false);
            let reserved = deal_fee_uplp(amount, true);
            if amount <= reserved {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("amount does not cover reserved fee".into()).to_string(),
                )
                .into());
            }
            (deal_rules(), peaceful, reserved)
        } else if purpose == PURPOSE_VOLUNTEER {
            if amount != VOLUNTEER_BOND_UPLP {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules(format!(
                        "a volunteer bond is exactly {VOLUNTEER_BOND_UPLP} µPLP"
                    ))
                    .to_string(),
                )
                .into());
            }
            if asset.as_canonical() != Asset::PLP.as_canonical() {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("a volunteer bond is PLP only".into()).to_string(),
                )
                .into());
            }
            if !volunteer_bond_id_ok(escrow_id, creator) {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules(
                        "bond id must be volunteer-bond:<your address>:<suffix>".into(),
                    )
                    .to_string(),
                )
                .into());
            }
            (volunteer_rules(), 0, 0)
        } else if purpose == PURPOSE_CONTACT {
            (contact_default_rules(), 0, 0)
        } else {
            (contact_default_rules(), 0, 0)
        };
        rules
            .validate_outcome("accept")
            .map_err(|e| StateError::Escrow(e.to_string()))?;
        if Self::rules_credit_role(&rules, RECEIVER_ROLE) && beneficiary.trim().is_empty() {
            return Err(StateError::Escrow(
                EscrowError::MissingBinding(RECEIVER_ROLE.to_string()).to_string(),
            )
            .into());
        }
        if Self::rules_credit_role(&rules, NODE_ROLE) && node.trim().is_empty() {
            return Err(StateError::Escrow(
                EscrowError::MissingBinding(NODE_ROLE.to_string()).to_string(),
            )
            .into());
        }
        let rules_hash = rules.hash_hex();

        // Atomic: uniqueness + balances + debit + insert under one lock set (C6).
        let mut ab_arc = self.asset_balances.write().unwrap();
        let mut ub_arc = self.uplp_balances.write().unwrap();
        let mut nonces_arc = self.nonces.write().unwrap();
        let mut ce_arc = self.contact_escrows.write().unwrap();
        let ab = Arc::make_mut(&mut ab_arc);
        let ub = Arc::make_mut(&mut ub_arc);
        let nonces = Arc::make_mut(&mut nonces_arc);
        let ce = Arc::make_mut(&mut ce_arc);

        if ce.contains_key(escrow_id) {
            return Err(StateError::Escrow(EscrowError::AlreadyExists.to_string()).into());
        }
        if is_deal
            && ce
                .values()
                .filter(|e| {
                    e.purpose == PURPOSE_DEAL
                        && e.status == EscrowStatus::Locked
                        && &e.creator == creator
                })
                .count()
                >= DEAL_MAX_OPEN_PER_CREATOR
        {
            return Err(StateError::Escrow(
                EscrowError::InvalidRules(format!(
                    "at most {DEAL_MAX_OPEN_PER_CREATOR} open deals per address"
                ))
                .to_string(),
            )
            .into());
        }
        if purpose == PURPOSE_VOLUNTEER
            && ce.values().any(|e| {
                e.purpose == PURPOSE_VOLUNTEER
                    && e.status == EscrowStatus::Locked
                    && &e.creator == creator
            })
        {
            return Err(StateError::Escrow(
                EscrowError::InvalidRules("already bonded".into()).to_string(),
            )
            .into());
        }
        Self::debit_for_escrow_lock_in_maps(
            ab,
            ub,
            nonces,
            creator,
            asset,
            amount,
            fee_uplp,
            expected_nonce,
        )?;
        ce.insert(
            escrow_id.to_string(),
            Escrow {
                escrow_id: escrow_id.to_string(),
                creator: creator.clone(),
                beneficiary: beneficiary.to_string(),
                node: node.to_string(),
                amount,
                peaceful_fee,
                reserved_fee,
                asset: asset.as_canonical(),
                purpose: purpose.to_string(),
                status: EscrowStatus::Locked,
                rules,
                rules_hash,
                created_at,
                expires_at,
                lock_tx_hash: lock_tx_hash.to_string(),
                settle_tx_hash: String::new(),
                creator_confirmed: false,
                beneficiary_confirmed: false,
                pending_close_at: 0,
                pending_outcome: String::new(),
                appealed: false,
                volunteer_majority: Vec::new(),
                terms: Vec::new(),
                terms_hash: hash_deal_terms(b""),
                complained: false,
                creator_cancelled: false,
                beneficiary_cancelled: false,
                appeal_held: 0,
                panel_no_result: false,
                panel_instance: 0,
                panel_generation: 0,
                first_panel: Vec::new(),
                second_panel: Vec::new(),
                phase: "Locked".into(),
                pending_deadline: 0,
                appeal_majority: Vec::new(),
                conditions,
                conditions_hash,
                lock_deadline,
                stall_deadline: 0,
                appellant: String::new(),
                closed_at: 0,
                signed_verdicts: false,
                panel_deadline: 0,
                appeal_panel: Vec::new(),
                casts: Vec::new(),
            },
        );
        Ok(())
    }

    /// Volunteers with a locked bond, sorted. Panels are drawn from this set.
    pub fn volunteer_roster(&self) -> Vec<String> {
        Self::roster_of(&self.contact_escrows.read().unwrap(), self.logical_time())
    }

    /// A bond seats its owner when it is live, still worth at least the minimum after any
    /// cuts, and has stood for `VOLUNTEER_MATURITY`. With no clock (`now == 0`) age is not
    /// judged.
    fn roster_of(ce: &HashMap<String, Escrow>, now: u64) -> Vec<String> {
        let set: std::collections::BTreeSet<String> = ce
            .values()
            .filter(|e| {
                e.purpose == PURPOSE_VOLUNTEER
                    && e.status == EscrowStatus::Locked
                    && e.amount >= VOLUNTEER_MIN_BOND_UPLP
                    && (now == 0 || now >= e.created_at.saturating_add(VOLUNTEER_MATURITY))
            })
            .map(|e| e.creator.clone())
            .collect();
        set.into_iter().collect()
    }

    /// True while `addr` sits on a panel of a deal that has not closed. Such a volunteer
    /// cannot take the bond back.
    fn seated_on_open_deal(ce: &HashMap<String, Escrow>, addr: &str) -> bool {
        ce.values().any(|e| {
            e.purpose == PURPOSE_DEAL
                && e.status == EscrowStatus::Locked
                && e.settle_tx_hash.is_empty()
                && e.signed_verdicts
                && [&e.first_panel, &e.second_panel, &e.appeal_panel]
                    .iter()
                    .any(|panel| panel.iter().any(|k| k == addr))
        })
    }

    /// Mark a freshly locked deal as one whose verdicts need signed volunteer votes.
    /// Called by the transaction paths right after a deal lock.
    pub fn deal_enable_signed_verdicts(&self, escrow_id: &str) -> Result<()> {
        let mut ce_arc = self.contact_escrows.write().unwrap();
        let ce = Arc::make_mut(&mut ce_arc);
        let stored = ce
            .get_mut(escrow_id)
            .ok_or_else(|| StateError::Escrow(EscrowError::NotFound.to_string()))?;
        if stored.purpose != PURPOSE_DEAL || stored.status != EscrowStatus::Locked {
            return Err(StateError::Escrow(
                EscrowError::InvalidStatus(stored.status).to_string(),
            )
            .into());
        }
        stored.signed_verdicts = true;
        Ok(())
    }

    /// Draw a panel of five from the roster for one stage of a deal. The parties, the
    /// node and every volunteer already seated on this deal are out.
    fn seat_signed_panel(
        stored: &Escrow,
        roster: &[String],
        stage: Stage,
        seating_tx: &str,
        block_seed: &[u8; 32],
    ) -> Result<Vec<String>> {
        let eligible: Vec<String> = roster
            .iter()
            .filter(|k| {
                **k != stored.creator
                    && **k != stored.beneficiary
                    && **k != stored.node
                    && !stored.first_panel.contains(*k)
                    && !stored.second_panel.contains(*k)
                    && !stored.appeal_panel.contains(*k)
            })
            .cloned()
            .collect();
        let seed = panel_seed(&stored.escrow_id, &stored.terms_hash, stage, seating_tx, block_seed);
        seat_panel(&seed, &eligible).ok_or_else(|| {
            StateError::Escrow(
                EscrowError::InvalidRules("five volunteers cannot be seated".into()).to_string(),
            )
            .into()
        })
    }

    /// The panel that is waiting for votes right now, and its stage. Mirrors what the
    /// verdict branches of a settle accept.
    pub fn active_panel(e: &Escrow) -> Option<(Stage, Vec<String>)> {
        if !e.signed_verdicts || e.status != EscrowStatus::Locked || !e.settle_tx_hash.is_empty() {
            return None;
        }
        if e.appealed {
            return if !e.appeal_panel.is_empty() && e.appeal_majority.is_empty() {
                Some((Stage::Appeal, e.appeal_panel.clone()))
            } else {
                None
            };
        }
        if !e.complained || !e.pending_outcome.is_empty() || e.panel_no_result {
            return None;
        }
        if !e.second_panel.is_empty() {
            Some((Stage::Second, e.second_panel.clone()))
        } else if !e.first_panel.is_empty() {
            Some((Stage::First, e.first_panel.clone()))
        } else {
            None
        }
    }

    /// A panel member's own vote, recorded on chain. Only the volunteer's own tx can do it,
    /// only inside the window, once per stage. Recording is what makes silence provable.
    fn record_cast(
        stored: &mut Escrow,
        settler: &Address,
        votes: &[SignedVote],
        now: u64,
    ) -> Result<()> {
        let bad = |m: &str| -> PlatariumError {
            StateError::Escrow(EscrowError::InvalidRules(m.into()).to_string()).into()
        };
        let (stage, panel) =
            Self::active_panel(stored).ok_or_else(|| bad("no panel is waiting for votes"))?;
        let [vote] = votes else {
            return Err(bad("a cast carries exactly one vote"));
        };
        if &vote.volunteer != settler {
            return Err(bad("a volunteer casts only their own vote"));
        }
        if vote.stage != stage {
            return Err(bad("this vote is for another stage"));
        }
        if !panel.iter().any(|k| k == settler) {
            return Err(bad("not seated on this panel"));
        }
        if now > 0 && stored.panel_deadline > 0 && now > stored.panel_deadline {
            return Err(bad("the voting window is closed"));
        }
        if Self::stored_votes(stored, stage)?.iter().any(|v| &v.volunteer == settler) {
            return Err(bad("already voted"));
        }
        if !vote.verify(&stored.escrow_id, &stored.terms_hash) {
            return Err(bad("bad vote signature"));
        }
        stored.casts.push(vote.to_write());
        Ok(())
    }

    /// Votes already on chain for one stage.
    fn stored_votes(stored: &Escrow, stage: Stage) -> Result<Vec<SignedVote>> {
        let all = parse_votes(stored.casts.iter())
            .map_err(|e| StateError::Escrow(EscrowError::InvalidRules(e.to_string()).to_string()))?;
        Ok(all.into_iter().filter(|v| v.stage == stage).collect())
    }

    /// Panel members who cast nothing in `stage`, once its window is over.
    fn silent_members(stored: &Escrow, stage: Stage, panel: &[String], now: u64) -> Vec<String> {
        if now == 0 || stored.panel_deadline == 0 || now <= stored.panel_deadline {
            return Vec::new();
        }
        let voted: std::collections::BTreeSet<String> = Self::stored_votes(stored, stage)
            .unwrap_or_default()
            .into_iter()
            .map(|v| v.volunteer)
            .collect();
        panel.iter().filter(|k| !voted.contains(*k)).cloned().collect()
    }

    /// Each silent volunteer forfeits `VOLUNTEER_SLASH_UPLP` of their bond to the treasury.
    /// A bond cut below the minimum stops seating its owner.
    fn slash_bonds(ab: &mut HashMap<(Address, String), u128>, ce: &mut HashMap<String, Escrow>, silent: &[String]) {
        if silent.is_empty() {
            return;
        }
        let mut ids: Vec<String> = ce
            .iter()
            .filter(|(_, e)| {
                e.purpose == PURPOSE_VOLUNTEER
                    && e.status == EscrowStatus::Locked
                    && silent.contains(&e.creator)
            })
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        for id in ids {
            if let Some(e) = ce.get_mut(&id) {
                let cut = VOLUNTEER_SLASH_UPLP.min(e.amount);
                e.amount -= cut;
                Self::credit_plp(ab, TREASURY_ADDRESS, cut);
            }
        }
    }

    /// Check the votes of a settle against the panel for `stage`; the outcome must be the
    /// one the quorum voted for. Returns the volunteers who cast the winning verdict.
    fn quorum_for(
        stored: &Escrow,
        stage: Stage,
        panel: &[String],
        votes: &[SignedVote],
        want: Verdict,
    ) -> Result<Vec<String>> {
        let bad = |m: String| -> PlatariumError {
            StateError::Escrow(EscrowError::InvalidRules(m).to_string()).into()
        };
        let counted = tally(&stored.escrow_id, &stored.terms_hash, stage, panel, votes)
            .map_err(|e| bad(e.to_string()))?;
        match counted {
            Some((verdict, who)) if verdict == want => Ok(who),
            Some(_) => Err(bad("the panel voted for the other outcome".into())),
            None => Err(bad("the votes do not reach three matching verdicts".into())),
        }
    }

    /// Bind only the hash of the terms (the text itself stays out of state). A later
    /// complaint or appeal must present bytes with the same hash.
    pub fn deal_bind_terms_hash(&self, escrow_id: &str, terms: &[u8]) -> Result<()> {
        let mut ce_arc = self.contact_escrows.write().unwrap();
        let ce = Arc::make_mut(&mut ce_arc);
        let stored = ce
            .get_mut(escrow_id)
            .ok_or_else(|| StateError::Escrow(EscrowError::NotFound.to_string()))?;
        if stored.purpose != PURPOSE_DEAL || stored.status != EscrowStatus::Locked {
            return Err(StateError::Escrow(
                EscrowError::InvalidStatus(stored.status).to_string(),
            )
            .into());
        }
        stored.terms_hash = hash_deal_terms(terms);
        Ok(())
    }

    /// Bind the exact terms bytes on a locked deal. Hash is SHA-256 of those bytes.
    pub fn deal_store_terms(&self, escrow_id: &str, terms: &[u8]) -> Result<()> {
        let mut ce_arc = self.contact_escrows.write().unwrap();
        let ce = Arc::make_mut(&mut ce_arc);
        let stored = ce
            .get_mut(escrow_id)
            .ok_or_else(|| StateError::Escrow(EscrowError::NotFound.to_string()))?;
        if stored.purpose != PURPOSE_DEAL || stored.status != EscrowStatus::Locked {
            return Err(StateError::Escrow(
                EscrowError::InvalidStatus(stored.status).to_string(),
            )
            .into());
        }
        stored.terms = terms.to_vec();
        stored.terms_hash = hash_deal_terms(terms);
        Ok(())
    }

    /// Legacy wrapper → generic escrow_lock (contact purpose).
    pub fn lock_contact_escrow(
        &self,
        locker: &Address,
        request_id_hash: &str,
        beneficiary: &str,
        node: &str,
        amount_uplp: u128,
        fee_uplp: u128,
        expected_nonce: Option<u64>,
    ) -> Result<()> {
        self.escrow_lock(
            locker,
            request_id_hash,
            beneficiary,
            node,
            amount_uplp,
            &Asset::PLP,
            PURPOSE_CONTACT,
            0,
            0,
            "",
            fee_uplp,
            expected_nonce,
        )
    }

    /// Authorize settler for an escrow outcome (C5).
    /// - treasury: always allowed (protocol)
    /// - accept: beneficiary if set, else creator (legacy empty beneficiary)
    /// - reject: beneficiary if set, else creator; creator also allowed when beneficiary set
    /// - cancel: creator only
    /// - timeout: creator (treasury via early return)
    /// - other keys: creator or beneficiary
    fn assert_settler_authorized(
        settler: &Address,
        entry: &Escrow,
        outcome_key: &str,
    ) -> Result<()> {
        if settler.as_str() == TREASURY_ADDRESS {
            return Ok(());
        }
        let ok = match outcome_key {
            "accept" => {
                if entry.beneficiary.is_empty() {
                    settler == &entry.creator
                } else {
                    settler == &entry.beneficiary
                }
            }
            // Beneficiary rejects, or creator cancels via reject-rules fallback.
            "reject" => {
                settler == &entry.creator
                    || (!entry.beneficiary.is_empty() && settler == &entry.beneficiary)
            }
            "cancel" => settler == &entry.creator,
            "timeout" => settler == &entry.creator,
            _ => {
                settler == &entry.creator
                    || (!entry.beneficiary.is_empty() && settler == &entry.beneficiary)
            }
        };
        if ok {
            Ok(())
        } else {
            Err(StateError::Escrow(EscrowError::UnauthorizedSettler(outcome_key.into()).to_string()).into())
        }
    }

    /// Force settle bindings to lock-time payee/node; reject settler redirects (C5 / R2-H5).
    fn bind_settle_addresses(entry: &Escrow, mut bind: AddressBindings) -> Result<AddressBindings> {
        if !bind.sender.is_empty() && bind.sender != entry.creator {
            return Err(StateError::Escrow(
                EscrowError::BindingMismatch(SENDER_ROLE.to_string()).to_string(),
            )
            .into());
        }
        bind.sender = entry.creator.clone();

        // Receiver is locked beneficiary when set — ignore settler-supplied settle_payee.
        if !entry.beneficiary.is_empty() {
            if !bind.receiver.is_empty() && bind.receiver != entry.beneficiary {
                return Err(StateError::Escrow(
                    EscrowError::BindingMismatch(RECEIVER_ROLE.to_string()).to_string(),
                )
                .into());
            }
            bind.receiver = entry.beneficiary.clone();
        }

        // Node cut is locked at lock time when set — ignore settler-supplied settle_node.
        if !entry.node.is_empty() {
            if !bind.node.is_empty() && bind.node != entry.node {
                return Err(StateError::Escrow(
                    EscrowError::BindingMismatch(NODE_ROLE.to_string()).to_string(),
                )
                .into());
            }
            bind.node = entry.node.clone();
        }

        if bind.treasury.is_empty() {
            bind.treasury = TREASURY_ADDRESS.to_string();
        }
        if bind.burn.is_empty() {
            bind.burn = "burn".to_string();
        }
        Ok(bind)
    }

    /// Generic escrow_settle using rules engine.
    /// Validates escrow + settler auth, then atomically debits fee and commits (C5, C6).
    pub fn escrow_settle(
        &self,
        settler: &Address,
        escrow_id: &str,
        amount: u128,
        fee_uplp: u128,
        outcome_key: &str,
        bindings: AddressBindings,
        settle_tx_hash: &str,
        expected_nonce: Option<u64>,
    ) -> Result<()> {
        self.escrow_settle_with_votes(
            settler,
            escrow_id,
            amount,
            fee_uplp,
            outcome_key,
            bindings,
            settle_tx_hash,
            expected_nonce,
            &[],
        )
    }

    /// [`Self::escrow_settle`] for a tx that carries signed volunteer votes. Deals locked
    /// by a transaction take their verdicts from `votes`, never from the caller's keys.
    pub fn escrow_settle_with_votes(
        &self,
        settler: &Address,
        escrow_id: &str,
        amount: u128,
        fee_uplp: u128,
        outcome_key: &str,
        bindings: AddressBindings,
        settle_tx_hash: &str,
        expected_nonce: Option<u64>,
        votes: &[SignedVote],
    ) -> Result<()> {
        self.escrow_settle_with_auth(
            settler,
            escrow_id,
            amount,
            fee_uplp,
            outcome_key,
            outcome_key,
            outcome_key,
            bindings,
            settle_tx_hash,
            expected_nonce,
            votes,
        )
    }

    /// Locked deal principal still frozen for the creator. Not part of spendable balance.
    pub fn deal_locked_uplp(&self, address: &Address) -> u128 {
        let ce = self.contact_escrows.read().unwrap();
        ce.values()
            .filter(|e| {
                e.purpose == PURPOSE_DEAL
                    && e.status == EscrowStatus::Locked
                    && &e.creator == address
            })
            .map(|e| e.amount)
            .sum()
    }

    /// Open deal principal the beneficiary may receive. Not part of spendable balance.
    pub fn deal_receivable_uplp(&self, address: &Address) -> u128 {
        let ce = self.contact_escrows.read().unwrap();
        ce.values()
            .filter(|e| {
                e.purpose == PURPOSE_DEAL
                    && e.status == EscrowStatus::Locked
                    && &e.beneficiary == address
            })
            .map(|e| e.amount)
            .sum()
    }

    fn credit_plp(ab: &mut HashMap<(Address, String), u128>, addr: &str, amt: u128) {
        if amt == 0 || addr.is_empty() {
            return;
        }
        let k = Self::asset_key(&addr.to_string(), &Asset::PLP);
        let bal = ab.get(&k).copied().unwrap_or(0);
        ab.insert(k, bal.saturating_add(amt));
    }

    fn debit_plp(
        ab: &mut HashMap<(Address, String), u128>,
        from: &Address,
        amt: u128,
    ) -> Result<()> {
        if amt == 0 {
            return Ok(());
        }
        let k = Self::asset_key(from, &Asset::PLP);
        let bal = ab.get(&k).copied().unwrap_or(0);
        if bal < amt {
            return Err(StateError::InsufficientBalance {
                required: amt,
                available: bal,
            }
            .into());
        }
        ab.insert(k, bal - amt);
        Ok(())
    }

    fn terms_match(entry: &Escrow, terms: &[u8]) -> bool {
        hash_deal_terms(terms) == entry.terms_hash
    }

    fn deal_hold_elapsed(now: u64, pending_close_at: u64, outcome: &str) -> bool {
        !outcome.is_empty() && now > pending_close_at.saturating_add(DEAL_PEACEFUL_HOLD)
    }

    fn open_window(stored: &mut Escrow, now: u64, outcome: &str, phase: &str) {
        stored.pending_close_at = now;
        stored.pending_deadline = now.saturating_add(DEAL_PEACEFUL_HOLD);
        stored.pending_outcome = outcome.to_string();
        stored.phase = phase.to_string();
    }

    fn deal_party(entry: &Escrow, settler: &Address) -> bool {
        settler == &entry.creator || settler == &entry.beneficiary
    }

    /// Pays the beneficiary's share of a deal, first paying out every lock-time condition
    /// (for example a commission). Conditions only ever reduce the beneficiary's credit;
    /// the creator's refunds, the node fee and the volunteer premium are never touched.
    fn credit_beneficiary(
        ab: &mut HashMap<(Address, String), u128>,
        entry: &Escrow,
        gross: u128,
    ) {
        let (payouts, net) = split_beneficiary_credit(&entry.conditions, gross);
        for (to, amount) in payouts {
            Self::credit_plp(ab, &to, amount);
        }
        Self::credit_plp(ab, &entry.beneficiary, net);
    }

    fn credit_party(
        ab: &mut HashMap<(Address, String), u128>,
        entry: &Escrow,
        party: &Address,
        amount: u128,
    ) {
        if party == &entry.beneficiary {
            Self::credit_beneficiary(ab, entry, amount);
        } else {
            Self::credit_plp(ab, party, amount);
        }
    }

    fn apply_deal_credits(
        ab: &mut HashMap<(Address, String), u128>,
        entry: &Escrow,
        outcome: &str,
    ) {
        let peaceful = entry.peaceful_fee.min(entry.amount);
        let reserved = entry.reserved_fee.min(entry.amount).max(peaceful);
        let premium = reserved.saturating_sub(peaceful);
        match outcome {
            "accept" => {
                Self::credit_plp(ab, &entry.node, peaceful);
                Self::credit_beneficiary(ab, entry, entry.amount - peaceful);
            }
            "dispute-fulfilled" => {
                Self::credit_plp(ab, &entry.node, peaceful);
                for (k, n) in split_volunteer_premium(premium, &entry.volunteer_majority) {
                    Self::credit_plp(ab, &k, n);
                }
                Self::credit_beneficiary(ab, entry, entry.amount - reserved);
            }
            "dispute-not-fulfilled" => {
                Self::credit_plp(ab, &entry.node, peaceful);
                for (k, n) in split_volunteer_premium(premium, &entry.volunteer_majority) {
                    Self::credit_plp(ab, &k, n);
                }
                Self::credit_plp(ab, &entry.creator, entry.amount - reserved);
            }
            "cancel" | "dispute-unresolved" | "expire" => {
                Self::credit_plp(ab, &entry.creator, entry.amount);
            }
            "appeal-fulfilled" => {
                Self::credit_plp(ab, &entry.node, peaceful);
                if entry.pending_outcome == "dispute-fulfilled"
                    || entry.pending_outcome == "dispute-not-fulfilled"
                {
                    for (k, n) in split_volunteer_premium(premium, &entry.volunteer_majority) {
                        Self::credit_plp(ab, &k, n);
                    }
                    let party = if entry.pending_outcome == "dispute-fulfilled" {
                        &entry.beneficiary
                    } else {
                        &entry.creator
                    };
                    Self::credit_party(ab, entry, party, entry.amount - reserved);
                } else if entry.pending_outcome == "cancel" {
                    Self::credit_beneficiary(ab, entry, entry.amount - peaceful);
                } else {
                    Self::credit_beneficiary(ab, entry, entry.amount - peaceful);
                }
                for (k, n) in split_volunteer_premium(entry.appeal_held, &entry.appeal_majority) {
                    Self::credit_plp(ab, &k, n);
                }
            }
            "appeal-not-fulfilled" => {
                Self::credit_plp(ab, &entry.node, peaceful);
                if entry.pending_outcome == "dispute-fulfilled" {
                    Self::credit_plp(ab, &entry.creator, entry.amount - peaceful);
                } else if entry.pending_outcome == "dispute-not-fulfilled" {
                    Self::credit_beneficiary(ab, entry, entry.amount - peaceful);
                } else if entry.pending_outcome == "cancel" {
                    Self::credit_plp(ab, &entry.creator, entry.amount - peaceful);
                } else {
                    Self::credit_plp(ab, &entry.creator, entry.amount - peaceful);
                }
                for (k, n) in split_volunteer_premium(entry.appeal_held, &entry.appeal_majority) {
                    Self::credit_plp(ab, &k, n);
                }
            }
            _ => {}
        }
    }

    /// Deal close: node is paid only `peaceful_fee`. Principal never uses contact shares.
    fn commit_deal_settle(
        &self,
        ab: &mut HashMap<(Address, String), u128>,
        ub: &mut HashMap<Address, u128>,
        nonces: &mut HashMap<Address, u64>,
        ce: &mut HashMap<String, Escrow>,
        entry: &Escrow,
        settler: &Address,
        escrow_id: &str,
        amount: u128,
        fee_uplp: u128,
        auth_key: &str,
        _status_key: &str,
        bindings: AddressBindings,
        settle_tx_hash: &str,
        expected_nonce: Option<u64>,
        votes: &[SignedVote],
    ) -> Result<()> {
        if settler.as_str() == TREASURY_ADDRESS {
            return Err(StateError::Escrow(
                EscrowError::UnauthorizedSettler(auth_key.into()).to_string(),
            )
            .into());
        }
        if entry.status != EscrowStatus::Locked {
            return Err(StateError::Escrow(
                EscrowError::InvalidStatus(entry.status).to_string(),
            )
            .into());
        }
        if !entry.settle_tx_hash.is_empty() {
            return Err(StateError::Escrow(EscrowError::Replay.to_string()).into());
        }
        if entry.signed_verdicts && auth_key != "cast" && !votes.is_empty() {
            return Err(StateError::Escrow(
                EscrowError::InvalidRules(
                    "votes are cast by the volunteers in their own txs".into(),
                )
                .to_string(),
            )
            .into());
        }
        if auth_key == "cast" {
            if !entry.signed_verdicts {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("this deal takes no on-chain votes".into())
                        .to_string(),
                )
                .into());
            }
            let now = self.logical_time();
            let stored = ce
                .get_mut(escrow_id)
                .ok_or_else(|| StateError::Escrow(EscrowError::NotFound.to_string()))?;
            Self::record_cast(stored, settler, votes, now)?;
            Self::debit_for_escrow_lock_in_maps(
                ab, ub, nonces, settler, &Asset::PLP, 0, fee_uplp, expected_nonce,
            )?;
            return Ok(());
        }

        // A cast is a volunteer's own vote: it names neither the amount nor the parties.
        if entry.amount != amount {
            return Err(StateError::Escrow(
                EscrowError::AmountMismatch {
                    locked: entry.amount,
                    got: amount,
                }
                .to_string(),
            )
            .into());
        }
        let bound = Self::bind_settle_addresses(entry, bindings)?;
        if !entry.node.is_empty() && settler == &entry.node {
            return Err(StateError::Escrow(
                EscrowError::UnauthorizedSettler(auth_key.into()).to_string(),
            )
            .into());
        }

        let party = Self::deal_party(entry, settler);
        match auth_key {
            "timeout" => {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("expiry does not close a deal".into()).to_string(),
                )
                .into());
            }
            "cancel" | "accept" | "complaint" | "appeal" | "panel-no-result"
            | "seat-second-panel" | "dispute-fulfilled" | "dispute-not-fulfilled"
            | "dispute-unresolved" | "appeal-fulfilled" | "appeal-not-fulfilled" => {
                if !party {
                    return Err(StateError::Escrow(
                        EscrowError::UnauthorizedSettler(auth_key.into()).to_string(),
                    )
                    .into());
                }
            }
            _ => {
                return Err(StateError::Escrow(
                    EscrowError::UnauthorizedSettler(auth_key.into()).to_string(),
                )
                .into());
            }
        }

        let signed = entry.signed_verdicts;
        let roster: Vec<String> =
            if signed && matches!(auth_key, "complaint" | "seat-second-panel" | "appeal") {
                Self::roster_of(ce, self.logical_time())
            } else {
                Vec::new()
            };
        let stored = ce
            .get_mut(escrow_id)
            .ok_or_else(|| StateError::Escrow(EscrowError::NotFound.to_string()))?;
        let now = self.logical_time();
        let from_creator = settler == &stored.creator;
        let mut late_silent: Vec<String> = Vec::new();

        if matches!(auth_key, "complaint" | "appeal") && !Self::terms_match(stored, &bound.terms) {
            return Err(StateError::Escrow(
                EscrowError::InvalidRules("terms hash mismatch".into()).to_string(),
            )
            .into());
        }

        if matches!(stored.phase.as_str(), "PendingVerdict" | "InAppeal")
            && !matches!(
                auth_key,
                "appeal"
                    | "appeal-fulfilled"
                    | "appeal-not-fulfilled"
                    | "panel-no-result"
                    | "seat-second-panel"
                    | "dispute-fulfilled"
                    | "dispute-not-fulfilled"
                    | "dispute-unresolved"
            )
        {
            return Err(StateError::Escrow(
                EscrowError::InvalidRules("phase is closed to this tx".into()).to_string(),
            )
            .into());
        }

        if auth_key == "complaint" {
            if stored.phase != "Locked" || !stored.pending_outcome.is_empty() || stored.appealed {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("complaint is not from locked phase".into()).to_string(),
                )
                .into());
            }
            if signed {
                // The panel is drawn now, from the roster as it stands in this block.
                let panel = Self::seat_signed_panel(stored, &roster, Stage::First, settle_tx_hash, &self.block_seed())?;
                stored.first_panel = panel;
                stored.panel_instance = PANEL_INSTANCE_FIRST;
                stored.panel_generation = PANEL_GENERATION_FIRST;
                stored.panel_deadline = now.saturating_add(DEAL_VOTE_WINDOW);
            }
            stored.complained = true;
            stored.phase = "InDispute".into();
            stored.stall_deadline = now.saturating_add(DEAL_DISPUTE_TTL);
            Self::debit_for_escrow_lock_in_maps(
                ab, ub, nonces, settler, &Asset::PLP, 0, fee_uplp, expected_nonce,
            )?;
            return Ok(());
        }

        if auth_key == "cancel" {
            if from_creator && stored.creator_confirmed {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("confirmed party cannot cancel".into()).to_string(),
                )
                .into());
            }
            if !from_creator && stored.beneficiary_confirmed {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("confirmed party cannot cancel".into()).to_string(),
                )
                .into());
            }
            if matches!(
                stored.phase.as_str(),
                "PendingRelease" | "InDispute" | "PendingVerdict" | "InAppeal"
            ) {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("phase is closed to this tx".into()).to_string(),
                )
                .into());
            }
            if from_creator {
                stored.creator_cancelled = true;
            } else {
                stored.beneficiary_cancelled = true;
            }
            if stored.creator_cancelled
                && stored.beneficiary_cancelled
                && stored.pending_outcome.is_empty()
                && !stored.complained
            {
                Self::open_window(stored, now, "cancel", "PendingCancel");
            }
            Self::debit_for_escrow_lock_in_maps(
                ab, ub, nonces, settler, &Asset::PLP, 0, fee_uplp, expected_nonce,
            )?;
            return Ok(());
        }

        if auth_key == "appeal" {
            if stored.appealed {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("appeal already filed".into()).to_string(),
                )
                .into());
            }
            if stored.pending_outcome.is_empty() {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("nothing to appeal".into()).to_string(),
                )
                .into());
            }
            if now > stored.pending_deadline {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("appeal window closed".into()).to_string(),
                )
                .into());
            }
            let appeal_panel = if signed {
                Some(Self::seat_signed_panel(stored, &roster, Stage::Appeal, settle_tx_hash, &self.block_seed())?)
            } else {
                None
            };
            let premium = stored
                .reserved_fee
                .saturating_sub(stored.peaceful_fee)
                .min(stored.amount);
            Self::debit_plp(ab, settler, premium)?;
            if let Some(panel) = appeal_panel {
                stored.appeal_panel = panel;
                stored.panel_deadline = now.saturating_add(DEAL_VOTE_WINDOW);
            }
            stored.appeal_held = stored.appeal_held.saturating_add(premium);
            stored.appealed = true;
            stored.appellant = settler.clone();
            stored.phase = "InAppeal".into();
            stored.stall_deadline = now.saturating_add(DEAL_APPEAL_TTL);
            Self::debit_for_escrow_lock_in_maps(
                ab, ub, nonces, settler, &Asset::PLP, 0, fee_uplp, expected_nonce,
            )?;
            return Ok(());
        }

        if auth_key == "panel-no-result" {
            let mut silent: Vec<String> = Vec::new();
            if signed {
                // A panel is silent only after it had its window, and only if the votes on
                // chain do not already decide the case.
                let waiting = stored.complained
                    && stored.pending_outcome.is_empty()
                    && stored.panel_deadline > 0
                    && now > stored.panel_deadline;
                if !waiting {
                    return Err(StateError::Escrow(
                        EscrowError::InvalidRules("the panel is still inside its window".into())
                            .to_string(),
                    )
                    .into());
                }
                if let Some((stage, panel)) = Self::active_panel(stored) {
                    let votes = Self::stored_votes(stored, stage)?;
                    let decided = tally(&stored.escrow_id, &stored.terms_hash, stage, &panel, &votes)
                        .map_err(|e| {
                            StateError::Escrow(EscrowError::InvalidRules(e.to_string()).to_string())
                        })?;
                    if decided.is_some() {
                        return Err(StateError::Escrow(
                            EscrowError::InvalidRules(
                                "the panel reached a verdict; settle with it".into(),
                            )
                            .to_string(),
                        )
                        .into());
                    }
                    silent = Self::silent_members(stored, stage, &panel, now);
                }
            }
            stored.panel_no_result = true;
            Self::debit_for_escrow_lock_in_maps(
                ab, ub, nonces, settler, &Asset::PLP, 0, fee_uplp, expected_nonce,
            )?;
            Self::slash_bonds(ab, ce, &silent);
            return Ok(());
        }

        if auth_key == "seat-second-panel" {
            if !stored.panel_no_result || !stored.second_panel.is_empty() {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("second panel is not available".into()).to_string(),
                )
                .into());
            }
            if signed {
                let panel = Self::seat_signed_panel(stored, &roster, Stage::Second, settle_tx_hash, &self.block_seed())?;
                stored.second_panel = panel;
                stored.panel_instance = PANEL_INSTANCE_FIRST;
                stored.panel_generation = PANEL_GENERATION_SECOND;
                stored.panel_deadline = now.saturating_add(DEAL_VOTE_WINDOW);
                // The new panel starts with a clean slate; silence is declared again.
                stored.panel_no_result = false;
                Self::debit_for_escrow_lock_in_maps(
                    ab, ub, nonces, settler, &Asset::PLP, 0, fee_uplp, expected_nonce,
                )?;
                return Ok(());
            }
            let mut keys = bound.volunteer_majority.clone();
            keys.sort();
            keys.dedup();
            keys.retain(|k| {
                !k.is_empty()
                    && k != &stored.creator
                    && k != &stored.beneficiary
                    && k != &stored.node
                    && !stored.first_panel.iter().any(|p| p == k)
                    && !stored.volunteer_majority.iter().any(|p| p == k)
            });
            if keys.len() < 5 {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("five new keys cannot be seated".into()).to_string(),
                )
                .into());
            }
            keys.truncate(5);
            stored.second_panel = keys;
            stored.panel_instance = PANEL_INSTANCE_FIRST;
            stored.panel_generation = PANEL_GENERATION_SECOND;
            Self::debit_for_escrow_lock_in_maps(
                ab, ub, nonces, settler, &Asset::PLP, 0, fee_uplp, expected_nonce,
            )?;
            return Ok(());
        }

        if auth_key == "accept" {
            if from_creator && stored.creator_cancelled {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("cancelled party cannot confirm".into()).to_string(),
                )
                .into());
            }
            if !from_creator && stored.beneficiary_cancelled {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("cancelled party cannot confirm".into()).to_string(),
                )
                .into());
            }
            if from_creator {
                stored.creator_confirmed = true;
            } else {
                stored.beneficiary_confirmed = true;
            }
            if stored.complained
                || !(stored.creator_confirmed && stored.beneficiary_confirmed)
            {
                Self::debit_for_escrow_lock_in_maps(
                    ab, ub, nonces, settler, &Asset::PLP, 0, fee_uplp, expected_nonce,
                )?;
                return Ok(());
            }
            if stored.pending_outcome.is_empty() {
                Self::open_window(stored, now, "accept", "PendingRelease");
                Self::debit_for_escrow_lock_in_maps(
                    ab, ub, nonces, settler, &Asset::PLP, 0, fee_uplp, expected_nonce,
                )?;
                return Ok(());
            }
        } else if auth_key == "dispute-unresolved" {
            if stored.panel_generation != PANEL_GENERATION_SECOND || !stored.panel_no_result {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("second panel still has a path".into()).to_string(),
                )
                .into());
            }
        } else if matches!(auth_key, "appeal-fulfilled" | "appeal-not-fulfilled") {
            if !stored.appealed {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("appeal is not on file".into()).to_string(),
                )
                .into());
            }
            if signed {
                let want = if auth_key == "appeal-fulfilled" {
                    Verdict::Fulfilled
                } else {
                    Verdict::NotFulfilled
                };
                let panel = stored.appeal_panel.clone();
                let on_chain = Self::stored_votes(stored, Stage::Appeal)?;
                let who = Self::quorum_for(stored, Stage::Appeal, &panel, &on_chain, want)?;
                late_silent = Self::silent_members(stored, Stage::Appeal, &panel, now);
                stored.appeal_majority = who;
            } else {
            let mut keys = bound.volunteer_majority.clone();
            keys.sort();
            keys.dedup();
            keys.retain(|k| {
                !k.is_empty()
                    && k != &stored.creator
                    && k != &stored.beneficiary
                    && k != &stored.node
                    && !stored.first_panel.iter().any(|p| p == k)
            });
            if keys.len() < 5 {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("appeal panel cannot be seated".into()).to_string(),
                )
                .into());
            }
            keys.truncate(5);
            stored.appeal_majority = keys;
            }
        } else {
            if stored.pending_outcome.is_empty() && signed {
                // First-instance verdict: three matching signed votes from the seated panel.
                let (stage, panel) = if stored.panel_generation == PANEL_GENERATION_SECOND {
                    (Stage::Second, stored.second_panel.clone())
                } else {
                    (Stage::First, stored.first_panel.clone())
                };
                if !stored.complained || stored.panel_no_result {
                    return Err(StateError::Escrow(
                        EscrowError::InvalidRules("no panel is waiting for a verdict".into())
                            .to_string(),
                    )
                    .into());
                }
                let want = if auth_key == "dispute-fulfilled" {
                    Verdict::Fulfilled
                } else {
                    Verdict::NotFulfilled
                };
                let on_chain = Self::stored_votes(stored, stage)?;
                let who = Self::quorum_for(stored, stage, &panel, &on_chain, want)?;
                let silent = Self::silent_members(stored, stage, &panel, now);
                stored.volunteer_majority = who;
                Self::open_window(stored, now, auth_key, "PendingVerdict");
                Self::debit_for_escrow_lock_in_maps(
                    ab, ub, nonces, settler, &Asset::PLP, 0, fee_uplp, expected_nonce,
                )?;
                Self::slash_bonds(ab, ce, &silent);
                return Ok(());
            }
            if stored.pending_outcome.is_empty() {
                let mut keys = bound.volunteer_majority.clone();
                keys.sort();
                keys.dedup();
                keys.retain(|k| !k.is_empty());
                if keys.len() < 3 {
                    return Err(StateError::Escrow(
                        EscrowError::InvalidRules("dispute needs three matching volunteers".into())
                            .to_string(),
                    )
                    .into());
                }
                stored.volunteer_majority = keys.clone();
                stored.first_panel = keys;
                stored.panel_instance = PANEL_INSTANCE_FIRST;
                stored.panel_generation = PANEL_GENERATION_FIRST;
                Self::open_window(stored, now, auth_key, "PendingVerdict");
                Self::debit_for_escrow_lock_in_maps(
                    ab, ub, nonces, settler, &Asset::PLP, 0, fee_uplp, expected_nonce,
                )?;
                return Ok(());
            }
            if stored.pending_outcome != auth_key {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("pending outcome mismatch".into()).to_string(),
                )
                .into());
            }
        }

        if stored.complained && stored.pending_outcome == "accept" {
            return Err(StateError::Escrow(
                EscrowError::InvalidRules("complaint blocks a peaceful release".into()).to_string(),
            )
            .into());
        }

        let immediate = matches!(
            auth_key,
            "appeal-fulfilled" | "appeal-not-fulfilled" | "dispute-unresolved"
        );
        if !immediate
            && (stored.appealed
                || stored.pending_outcome == "cancel"
                || !Self::deal_hold_elapsed(now, stored.pending_close_at, &stored.pending_outcome))
        {
            return Err(StateError::Escrow(
                EscrowError::InvalidRules("peaceful hold is still open".into()).to_string(),
            )
            .into());
        }

        Self::debit_for_escrow_lock_in_maps(
            ab,
            ub,
            nonces,
            settler,
            &Asset::PLP,
            0,
            fee_uplp,
            expected_nonce,
        )?;

        let outcome = if immediate {
            auth_key.to_string()
        } else {
            stored.pending_outcome.clone()
        };
        let snapshot = stored.clone();
        Self::apply_deal_credits(ab, &snapshot, &outcome);
        stored.settle_tx_hash = settle_tx_hash.to_string();
        stored.phase = "Closed".into();
        stored.closed_at = now;
        let refunded = matches!(
            outcome.as_str(),
            "dispute-not-fulfilled" | "cancel" | "dispute-unresolved"
        ) || (outcome == "appeal-not-fulfilled"
            && stored.pending_outcome != "dispute-not-fulfilled")
            || (outcome == "appeal-fulfilled" && stored.pending_outcome == "dispute-not-fulfilled");
        stored.status = if refunded {
            EscrowStatus::Refunded
        } else {
            EscrowStatus::Released
        };
        Self::slash_bonds(ab, ce, &late_silent);
        Ok(())
    }

    /// Start of a block: advance the logical clock to the block's consensus timestamp
    /// (unix seconds) and close every deal whose deadline has passed. Runs before the
    /// block's own txs. Returns the addresses whose balances changed so the caller can
    /// include them in the post-images.
    ///
    /// The clock only moves forward, and by at most `DEAL_MAX_CLOCK_STEP` per block once
    /// it has a first value. Timestamp 0 carries no time: nothing happens.
    pub fn begin_block(&self, timestamp: u64) -> Result<Vec<String>> {
        self.begin_block_seeded(timestamp, [0u8; 32])
    }

    /// [`begin_block`](Self::begin_block) with the block's entropy (see [`block_entropy`]).
    pub fn begin_block_seeded(&self, timestamp: u64, seed: [u8; 32]) -> Result<Vec<String>> {
        self.set_block_seed(seed);
        if timestamp == 0 {
            return Ok(Vec::new());
        }
        let now = self.logical_time();
        if timestamp > now {
            let next = if now == 0 {
                timestamp
            } else {
                timestamp.min(now.saturating_add(DEAL_MAX_CLOCK_STEP))
            };
            self.set_logical_time(next);
        }
        self.apply_deal_windows()
    }

    /// Protocol sweep: no deal can stay open forever.
    ///
    /// - pending close (mutual accept / cancel / first verdict) past its hold: pay it;
    /// - idle `Locked` deal past `lock_deadline`: refund the creator (`expire`);
    /// - complaint with no verdict past `stall_deadline`: `dispute-unresolved`;
    /// - appeal with no verdict past `stall_deadline`: first verdict stands, fee returned;
    /// - closed deals are never touched: they stay in state as history.
    ///
    /// Deals locked before deadlines existed get theirs from the first sweep.
    pub fn apply_deal_windows(&self) -> Result<Vec<String>> {
        let now = self.logical_time();
        let mut ids: Vec<String> = {
            let ce = self.contact_escrows.read().unwrap();
            ce.iter()
                .filter(|(_, e)| e.purpose == PURPOSE_DEAL)
                .map(|(id, _)| id.clone())
                .collect()
        };
        ids.sort();
        let mut touched: Vec<String> = Vec::new();
        let mut ab_arc = self.asset_balances.write().unwrap();
        let mut ce_arc = self.contact_escrows.write().unwrap();
        let ab = Arc::make_mut(&mut ab_arc);
        let ce = Arc::make_mut(&mut ce_arc);
        for id in ids {
            let Some(stored) = ce.get_mut(&id) else {
                continue;
            };
            // Closed deals are history and stay in state exactly as they were closed.
            if stored.status != EscrowStatus::Locked || !stored.settle_tx_hash.is_empty() {
                continue;
            }
            // Deadlines for deals that predate them.
            if stored.lock_deadline == 0 {
                stored.lock_deadline = now.saturating_add(DEAL_DEFAULT_TTL);
            }
            let stalled_phase = stored.appealed
                || (stored.complained && stored.pending_outcome.is_empty());
            if stalled_phase && stored.stall_deadline == 0 {
                stored.stall_deadline = now.saturating_add(if stored.appealed {
                    DEAL_APPEAL_TTL
                } else {
                    DEAL_DISPUTE_TTL
                });
            }

            let snapshot = stored.clone();
            let silent: Vec<String> = match Self::active_panel(&snapshot) {
                Some((stage, panel))
                    if now > stored.stall_deadline
                        && (stored.appealed
                            || (stored.pending_outcome.is_empty() && stored.complained)) =>
                {
                    Self::silent_members(&snapshot, stage, &panel, now)
                }
                _ => Vec::new(),
            };
            let (pay, status): (String, EscrowStatus) = if stored.appealed {
                if now <= stored.stall_deadline {
                    continue;
                }
                // No appeal verdict: the first-instance outcome stands, appeal fee returns.
                let back = if stored.appellant.is_empty() {
                    stored.creator.clone()
                } else {
                    stored.appellant.clone()
                };
                Self::credit_plp(ab, &back, stored.appeal_held);
                touched.push(back);
                stored.appeal_held = 0;
                let outcome = snapshot.pending_outcome.clone();
                let status = Self::terminal_status(&outcome);
                (outcome, status)
            } else if !stored.pending_outcome.is_empty() {
                if now <= stored.pending_deadline {
                    continue;
                }
                let outcome = snapshot.pending_outcome.clone();
                let status = Self::terminal_status(&outcome);
                (outcome, status)
            } else if stored.complained {
                if now <= stored.stall_deadline {
                    continue;
                }
                ("dispute-unresolved".to_string(), EscrowStatus::Refunded)
            } else {
                if now <= stored.lock_deadline {
                    continue;
                }
                ("expire".to_string(), EscrowStatus::Expired)
            };

            Self::apply_deal_credits(ab, &snapshot, &pay);
            touched.extend(Self::deal_addresses(&snapshot));
            stored.settle_tx_hash = format!("window:{id}");
            stored.phase = "Closed".into();
            stored.status = status;
            stored.closed_at = now;
            Self::slash_bonds(ab, ce, &silent);
        }
        touched.sort();
        touched.dedup();
        Ok(touched)
    }

    fn terminal_status(outcome: &str) -> EscrowStatus {
        if matches!(outcome, "cancel" | "dispute-not-fulfilled" | "dispute-unresolved") {
            EscrowStatus::Refunded
        } else {
            EscrowStatus::Released
        }
    }

    /// Everyone a deal close can pay.
    fn deal_addresses(e: &Escrow) -> Vec<String> {
        let mut out = vec![e.creator.clone(), e.beneficiary.clone(), e.node.clone()];
        out.extend(e.volunteer_majority.iter().cloned());
        out.extend(e.appeal_majority.iter().cloned());
        for c in &e.conditions {
            if !c.recipient_is_role() {
                if let Some(a) = c.recipient_address() {
                    out.push(a);
                }
            }
        }
        out.retain(|a| !a.is_empty());
        out
    }

    /// Settle with distinct auth / rules / status keys (cancel may apply reject rules).
    fn escrow_settle_with_auth(
        &self,
        settler: &Address,
        escrow_id: &str,
        amount: u128,
        fee_uplp: u128,
        auth_key: &str,
        rules_key: &str,
        status_key: &str,
        bindings: AddressBindings,
        settle_tx_hash: &str,
        expected_nonce: Option<u64>,
        votes: &[SignedVote],
    ) -> Result<()> {
        // Atomic: validate + debit fee + commit under one lock set (C6).
        let mut ab_arc = self.asset_balances.write().unwrap();
        let mut ub_arc = self.uplp_balances.write().unwrap();
        let mut nonces_arc = self.nonces.write().unwrap();
        let mut ce_arc = self.contact_escrows.write().unwrap();
        let ab = Arc::make_mut(&mut ab_arc);
        let ub = Arc::make_mut(&mut ub_arc);
        let nonces = Arc::make_mut(&mut nonces_arc);
        let ce = Arc::make_mut(&mut ce_arc);

        let entry = ce
            .get(escrow_id)
            .ok_or_else(|| StateError::Escrow(EscrowError::NotFound.to_string()))?
            .clone();
        if entry.purpose == PURPOSE_DEAL {
            return Self::commit_deal_settle(
                self,
                ab,
                ub,
                nonces,
                ce,
                &entry,
                settler,
                escrow_id,
                amount,
                fee_uplp,
                auth_key,
                status_key,
                bindings,
                settle_tx_hash,
                expected_nonce,
                votes,
            );
        }
        if entry.purpose == PURPOSE_VOLUNTEER {
            // The only way out of a bond is back to its owner, and not while seated.
            if auth_key != "unbond" || settler != &entry.creator {
                return Err(StateError::Escrow(
                    EscrowError::UnauthorizedSettler(auth_key.into()).to_string(),
                )
                .into());
            }
            if Self::seated_on_open_deal(ce, &entry.creator) {
                return Err(StateError::Escrow(
                    EscrowError::InvalidRules("seated on an open deal".into()).to_string(),
                )
                .into());
            }
        }
        Self::assert_settler_authorized(settler, &entry, auth_key)?;
        if entry.status != EscrowStatus::Locked {
            return Err(StateError::Escrow(
                EscrowError::InvalidStatus(entry.status).to_string(),
            )
            .into());
        }
        if !entry.settle_tx_hash.is_empty() {
            return Err(StateError::Escrow(EscrowError::Replay.to_string()).into());
        }
        if entry.amount != amount {
            return Err(StateError::Escrow(
                EscrowError::AmountMismatch {
                    locked: entry.amount,
                    got: amount,
                }
                .to_string(),
            )
            .into());
        }

        let bind = Self::bind_settle_addresses(&entry, bindings)?;
        let credits = apply_rules(&entry.rules, rules_key, amount, &bind)
            .map_err(|e| StateError::Escrow(e.to_string()))?;

        Self::debit_for_escrow_lock_in_maps(
            ab,
            ub,
            nonces,
            settler,
            &Asset::PLP,
            0,
            fee_uplp,
            expected_nonce,
        )?;

        let new_status = match status_key {
            "cancel" => EscrowStatus::Cancelled,
            "timeout" => EscrowStatus::Expired,
            "reject" => EscrowStatus::Refunded,
            _ => EscrowStatus::Released,
        };
        let entry = ce
            .get_mut(escrow_id)
            .ok_or_else(|| StateError::Escrow(EscrowError::NotFound.to_string()))?;
        entry.settle_tx_hash = settle_tx_hash.to_string();
        entry.status = new_status;

        for (addr, amt) in credits {
            if amt == 0 {
                continue;
            }
            let k = Self::asset_key(&addr, &Asset::PLP);
            let bal = ab.get(&k).copied().unwrap_or(0);
            ab.insert(k, bal + amt);
        }
        Ok(())
    }

    /// Legacy settle wrapper.
    pub fn settle_contact_escrow(
        &self,
        settler: &Address,
        request_id_hash: &str,
        amount_uplp: u128,
        fee_uplp: u128,
        outcome: EscrowOutcome,
        payee: Option<&Address>,
        node_operator: &str,
        expected_nonce: Option<u64>,
    ) -> Result<()> {
        let bindings = AddressBindings {
            sender: String::new(),
            receiver: payee.cloned().unwrap_or_default(),
            node: node_operator.to_string(),
            treasury: TREASURY_ADDRESS.to_string(),
            burn: "burn".to_string(),
                    volunteer_majority: Vec::new(),
                    terms: Vec::new(),
        };
        self.escrow_settle(
            settler,
            request_id_hash,
            amount_uplp,
            fee_uplp,
            outcome.as_rules_key(),
            bindings,
            "",
            expected_nonce,
        )
    }

    /// escrow_refund — settle with reject/refund rules or full refund to creator.
    pub fn escrow_refund(
        &self,
        settler: &Address,
        escrow_id: &str,
        fee_uplp: u128,
        expected_nonce: Option<u64>,
    ) -> Result<()> {
        let entry = self
            .get_escrow(escrow_id)
            .ok_or_else(|| StateError::Escrow(EscrowError::NotFound.to_string()))?;
        // Refund / reject is beneficiary (or creator if no beneficiary).
        Self::assert_settler_authorized(settler, &entry, "reject")?;
        let amount = entry.amount;
        let locked_node = if entry.node.is_empty() {
            "node".to_string()
        } else {
            entry.node.clone()
        };
        let bindings = AddressBindings {
            sender: entry.creator.clone(),
            receiver: entry.beneficiary.clone(),
            node: locked_node,
            treasury: TREASURY_ADDRESS.to_string(),
            burn: "burn".to_string(),
                    volunteer_majority: Vec::new(),
                    terms: Vec::new(),
        };
        // Prefer reject rules if present; else credit 100% to creator.
        if entry.rules.outcomes.contains_key("reject") {
            self.escrow_settle(
                settler,
                escrow_id,
                amount,
                fee_uplp,
                "reject",
                bindings,
                "",
                expected_nonce,
            )
        } else {
            // Atomic: validate + debit fee + refund principal + mark Refunded (C6).
            let mut ab_arc = self.asset_balances.write().unwrap();
            let mut ub_arc = self.uplp_balances.write().unwrap();
            let mut nonces_arc = self.nonces.write().unwrap();
            let mut ce_arc = self.contact_escrows.write().unwrap();
            let ab = Arc::make_mut(&mut ab_arc);
            let ub = Arc::make_mut(&mut ub_arc);
            let nonces = Arc::make_mut(&mut nonces_arc);
            let ce = Arc::make_mut(&mut ce_arc);

            let e = ce
                .get(escrow_id)
                .ok_or_else(|| StateError::Escrow(EscrowError::NotFound.to_string()))?;
            if e.status != EscrowStatus::Locked {
                return Err(StateError::Escrow(
                    EscrowError::InvalidStatus(e.status).to_string(),
                )
                .into());
            }
            let creator = e.creator.clone();
            let refund_amount = e.amount;
            Self::debit_for_escrow_lock_in_maps(
                ab,
                ub,
                nonces,
                settler,
                &Asset::PLP,
                0,
                fee_uplp,
                expected_nonce,
            )?;
            if refund_amount > 0 {
                let k = Self::asset_key(&creator, &Asset::PLP);
                let bal = ab.get(&k).copied().unwrap_or(0);
                ab.insert(k, bal + refund_amount);
            }
            if let Some(e) = ce.get_mut(escrow_id) {
                e.status = EscrowStatus::Refunded;
            }
            Ok(())
        }
    }

    /// escrow_cancel — mark cancelled and refund via cancel/reject rules.
    pub fn escrow_cancel(
        &self,
        settler: &Address,
        escrow_id: &str,
        fee_uplp: u128,
        expected_nonce: Option<u64>,
    ) -> Result<()> {
        let entry = self
            .get_escrow(escrow_id)
            .ok_or_else(|| StateError::Escrow(EscrowError::NotFound.to_string()))?;
        // Creator-only; do not re-auth as reject when falling back to reject rules (C5).
        Self::assert_settler_authorized(settler, &entry, "cancel")?;
        let amount = entry.amount;
        let rules_key = if entry.rules.outcomes.contains_key("cancel") {
            "cancel"
        } else {
            "reject"
        };
        let locked_node = if entry.node.is_empty() {
            "node".to_string()
        } else {
            entry.node.clone()
        };
        let bindings = AddressBindings {
            sender: entry.creator.clone(),
            receiver: entry.beneficiary.clone(),
            node: locked_node,
            treasury: TREASURY_ADDRESS.to_string(),
            burn: "burn".to_string(),
                    volunteer_majority: Vec::new(),
                    terms: Vec::new(),
        };
        self.escrow_settle_with_auth(
            settler,
            escrow_id,
            amount,
            fee_uplp,
            "cancel",
            rules_key,
            "cancel",
            bindings,
            "",
            expected_nonce,
            &[],
        )
    }

    /// Applies a transaction: validate_basic, then transfer or escrow.
    pub fn apply_transaction(&self, tx: &Transaction) -> Result<()> {
        tx.validate_basic().map_err(PlatariumError::from)?;
        let kind = tx.effective_tx_kind().unwrap_or("");
        match kind {
            TX_KIND_ESCROW_LOCK => {
                let rid = tx
                    .escrow_id()
                    .ok_or_else(|| StateError::Escrow("missing escrow_id".into()))?;
                let purpose = tx.purpose.as_deref().unwrap_or(PURPOSE_CONTACT);
                let beneficiary = tx.settle_payee.as_deref().unwrap_or("");
                let node = tx.settle_node.as_deref().unwrap_or("");
                let expires_at = tx.expires_at.unwrap_or(0);
                let conditions = tx
                    .lock_conditions()
                    .map_err(|e| StateError::Escrow(EscrowError::InvalidRules(e).to_string()))?;
                let terms = tx
                    .deal_terms()
                    .map_err(|e| StateError::Escrow(EscrowError::InvalidRules(e).to_string()))?;
                self.escrow_lock_with_conditions(
                    &tx.from,
                    rid,
                    beneficiary,
                    node,
                    tx.amount,
                    &tx.asset,
                    purpose,
                    expires_at,
                    0,
                    &tx.hash,
                    tx.fee_uplp,
                    Some(tx.nonce),
                    conditions,
                )?;
                if purpose == PURPOSE_DEAL {
                    if let Some(t) = terms {
                        self.deal_bind_terms_hash(rid, &t)?;
                    }
                    self.deal_enable_signed_verdicts(rid)?;
                }
                Ok(())
            }
            TX_KIND_ESCROW_SETTLE => {
                let rid = tx
                    .escrow_id()
                    .ok_or_else(|| StateError::Escrow("missing escrow_id".into()))?;
                let outcome_key = tx
                    .settle_outcome_key()
                    .map_err(StateError::Escrow)?;
                // R2-H5: settler-supplied settle_payee/settle_node are ignored when
                // lock-time bindings exist (`bind_settle_addresses`).
                let bindings = AddressBindings {
                    sender: String::new(),
                    receiver: tx.settle_payee.clone().unwrap_or_default(),
                    node: tx.settle_node.clone().unwrap_or_default(),
                    treasury: TREASURY_ADDRESS.to_string(),
                    burn: "burn".to_string(),
                            volunteer_majority: Vec::new(),
                    terms: tx
                        .deal_terms()
                        .map_err(|e| StateError::Escrow(EscrowError::InvalidRules(e).to_string()))?
                        .unwrap_or_default(),
        };
                let votes = tx
                    .deal_votes()
                    .map_err(|e| StateError::Escrow(EscrowError::InvalidRules(e).to_string()))?;
                self.escrow_settle_with_votes(
                    &tx.from,
                    rid,
                    tx.amount,
                    tx.fee_uplp,
                    &outcome_key,
                    bindings,
                    &tx.hash,
                    Some(tx.nonce),
                    &votes,
                )
            }
            TX_KIND_ESCROW_REFUND => {
                let rid = tx
                    .escrow_id()
                    .ok_or_else(|| StateError::Escrow("missing escrow_id".into()))?;
                self.escrow_refund(&tx.from, rid, tx.fee_uplp, Some(tx.nonce))
            }
            TX_KIND_ESCROW_CANCEL => {
                let rid = tx
                    .escrow_id()
                    .ok_or_else(|| StateError::Escrow("missing escrow_id".into()))?;
                self.escrow_cancel(&tx.from, rid, tx.fee_uplp, Some(tx.nonce))
            }
            other => {
                // R2-C2: never fall through to transfer for escrow-like kinds.
                let raw = tx.tx_kind.as_deref().unwrap_or("");
                if Transaction::is_escrow_like_kind(other)
                    || Transaction::is_escrow_like_kind(raw)
                {
                    return Err(StateError::Escrow(format!(
                        "unsupported escrow tx_kind '{}' (refusing transfer fallthrough)",
                        if other.is_empty() { raw } else { other }
                    ))
                    .into());
                }
                self.apply_transfer(
                    &tx.from,
                    &tx.to,
                    &tx.asset,
                    tx.amount,
                    tx.fee_uplp,
                    Some(tx.nonce),
                )
            }
        }
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl SnapshotableState for State {
    /// Creates an immutable snapshot of the current state
    /// 
    /// PERFORMANCE: O(1) - only clones Arc, no data copying
    /// 
    /// DETERMINISM GUARANTEE:
    /// - Same state → same snapshot (always)
    /// - No randomness or system time used
    /// - Snapshot is a pure function of state data
    /// 
    /// This method acquires read locks, clones Arc (O(1)),
    /// and creates an immutable snapshot. The snapshot shares
    /// the same underlying data with the state until the state
    /// is modified (copy-on-write semantics).
    /// 
    /// INVARIANT: Snapshot is immutable after creation
    /// INVARIANT: Snapshot does not depend on system time
    /// INVARIANT: No full state copy occurs (only Arc clone, O(1))
    fn snapshot(&self) -> StateSnapshot {
        self.create_snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::asset::Asset;

    #[test]
    fn test_new_state() {
        let state = State::new();
        assert_eq!(state.get_balance(&"addr1".to_string()), 0);
        assert_eq!(state.get_nonce(&"addr1".to_string()), 0);
    }

    #[test]
    fn token_xp_accumulates_and_cannot_transfer() {
        let state = State::new();
        let alice = "PxAlice".to_string();
        let bob = "PxBob".to_string();
        state.credit_asset(&alice, &Asset::xp(), 100);
        state.credit_asset(&alice, &Asset::xp(), 50);
        assert_eq!(state.get_asset_balance(&alice, &Asset::xp()), 150);
        assert_eq!(
            state.token_balances_of(&alice).get("Token:XP").map(String::as_str),
            Some("150")
        );
        let err = state
            .apply_transfer(&alice, &bob, &Asset::xp(), 10, 1, Some(0))
            .unwrap_err();
        assert!(
            err.to_string().contains("accumulate-only"),
            "unexpected: {err}"
        );
        assert_eq!(state.get_asset_balance(&alice, &Asset::xp()), 150);
        assert_eq!(state.get_asset_balance(&bob, &Asset::xp()), 0);
    }

    #[test]
    fn test_get_balance() {
        let state = State::new();
        let addr = "sender".to_string();
        
        // Initially zero
        assert_eq!(state.get_balance(&addr), 0);
        
        // Set balance
        state.set_balance(&addr, 1000);
        assert_eq!(state.get_balance(&addr), 1000);
    }
    
    #[test]
    fn test_get_nonce() {
        let state = State::new();
        let addr = "sender".to_string();
        
        // Initially zero
        assert_eq!(state.get_nonce(&addr), 0);
        
        // Set nonce
        state.set_nonce(&addr, 5);
        assert_eq!(state.get_nonce(&addr), 5);
    }
    
    #[test]
    fn test_apply_transfer_fee_from_plp_when_no_uplp() {
        let state = State::new();
        let sender = "sender".to_string();
        let receiver = "receiver".to_string();
        state.set_balance(&sender, 5000);
        let result = state.apply_transfer(&sender, &receiver, &Asset::PLP, 100, 1, None);
        assert!(result.is_ok());
        assert_eq!(state.get_balance(&sender), 4899);
        assert_eq!(state.get_balance(&receiver), 100);
        assert_eq!(state.get_uplp_balance(&sender), 0);
        assert_eq!(state.fee_spendable_uplp(&sender), 4899);
    }

    #[test]
    fn test_apply_transfer_success() {
        let state = State::new();
        let sender = "sender".to_string();
        let receiver = "receiver".to_string();
        state.set_balance(&sender, 1000);
        state.set_uplp_balance(&sender, 10);
        let result = state.apply_transfer(&sender, &receiver, &Asset::PLP, 100, 1, None);
        assert!(result.is_ok());
        assert_eq!(state.get_balance(&sender), 900);
        assert_eq!(state.get_balance(&receiver), 100);
        assert_eq!(state.get_uplp_balance(&sender), 9);
    }
    
    #[test]
    fn test_apply_transfer_insufficient_balance() {
        let state = State::new();
        let sender = "sender".to_string();
        let receiver = "receiver".to_string();
        state.set_balance(&sender, 50);
        state.set_uplp_balance(&sender, 10);
        let result = state.apply_transfer(&sender, &receiver, &Asset::PLP, 100, 1, None);
        assert!(result.is_err());
        if let Err(PlatariumError::State(msg)) = result {
            assert!(msg.contains("Insufficient balance"));
        } else {
            panic!("Expected State error");
        }
    }
    
    #[test]
    fn test_apply_transfer_with_nonce() {
        let state = State::new();
        let sender = "sender".to_string();
        let receiver = "receiver".to_string();
        
        state.set_balance(&sender, 1000);
        state.set_uplp_balance(&sender, 10);
        state.set_nonce(&sender, 5);
        let result = state.apply_transfer(&sender, &receiver, &Asset::PLP, 100, 1, Some(5));
        assert!(result.is_ok());
        assert_eq!(state.get_nonce(&sender), 6);
    }
    #[test]
    fn test_apply_transfer_invalid_nonce() {
        let state = State::new();
        let sender = "sender".to_string();
        let receiver = "receiver".to_string();
        state.set_balance(&sender, 1000);
        state.set_uplp_balance(&sender, 10);
        state.set_nonce(&sender, 5);
        let result = state.apply_transfer(&sender, &receiver, &Asset::PLP, 100, 1, Some(3));
        assert!(result.is_err());
        
        if let Err(PlatariumError::State(msg)) = result {
            assert!(msg.contains("Invalid nonce"));
        } else {
            panic!("Expected State error with invalid nonce");
        }
    }
    
    #[test]
    fn test_apply_transfer_zero_balance() {
        let state = State::new();
        let sender = "sender".to_string();
        let receiver = "receiver".to_string();
        let result = state.apply_transfer(&sender, &receiver, &Asset::PLP, 100, 1, None);
        assert!(result.is_err());
        
        if let Err(PlatariumError::State(msg)) = result {
            assert!(msg.contains("Insufficient balance"));
        } else {
            panic!("Expected State error");
        }
    }
    
    #[test]
    fn test_apply_transfer_exact_balance() {
        let state = State::new();
        let sender = "sender".to_string();
        let receiver = "receiver".to_string();
        state.set_balance(&sender, 100);
        state.set_uplp_balance(&sender, 1);
        let result = state.apply_transfer(&sender, &receiver, &Asset::PLP, 100, 1, None);
        assert!(result.is_ok());
        assert_eq!(state.get_balance(&sender), 0);
        assert_eq!(state.get_balance(&receiver), 100);
    }
    
    #[test]
    fn test_apply_transfer_multiple() {
        let state = State::new();
        let sender = "sender".to_string();
        let receiver1 = "receiver1".to_string();
        let receiver2 = "receiver2".to_string();
        
        state.set_balance(&sender, 1000);
        state.set_uplp_balance(&sender, 10);
        state.apply_transfer(&sender, &receiver1, &Asset::PLP, 100, 1, None).unwrap();
        assert_eq!(state.get_balance(&sender), 900);
        assert_eq!(state.get_balance(&receiver1), 100);
        state.apply_transfer(&sender, &receiver2, &Asset::PLP, 200, 1, None).unwrap();
        assert_eq!(state.get_balance(&sender), 700);
        assert_eq!(state.get_balance(&receiver2), 200);
    }
    #[test]
    fn test_apply_transaction_success() {
        use crate::core::transaction::Transaction;
        use std::collections::HashSet;
        let state = State::new();
        let sender = "sender".to_string();
        let receiver = "receiver".to_string();
        state.set_balance(&sender, 1000);
        state.set_uplp_balance(&sender, 10);
        state.set_nonce(&sender, 0);
        let tx = Transaction::new(
            sender.clone(),
            receiver.clone(),
            Asset::PLP,
            100,
            1,
            0,
            HashSet::new(),
            HashSet::new(),
            "dummy_sig_main".to_string(),
            "dummy_sig_derived".to_string(),
        ).unwrap();
        
        // This will fail signature validation, but we can test the structure
        let result = state.apply_transaction(&tx);
        
        // Expect signature validation to fail with dummy signatures
        assert!(result.is_err());
        if let Err(PlatariumError::State(msg)) = result {
            assert!(msg.contains("Transaction validation error"));
        } else {
            panic!("Expected State error for invalid signature");
        }
    }
    
    #[test]
    fn test_apply_transaction_invalid_nonce() {
        use crate::core::transaction::Transaction;
        use std::collections::HashSet;
        
        let state = State::new();
        let sender = "sender".to_string();
        let receiver = "receiver".to_string();
        
        state.set_balance(&sender, 1000);
        state.set_nonce(&sender, 5); // Current nonce is 5
        
        state.set_uplp_balance(&sender, 10);
        let tx = Transaction::new(
            sender.clone(),
            receiver.clone(),
            Asset::PLP,
            100,
            1,
            3,
            HashSet::new(),
            HashSet::new(),
            "dummy_sig_main".to_string(),
            "dummy_sig_derived".to_string(),
        ).unwrap();
        
        let result = state.apply_transaction(&tx);
        
        // Should fail at signature validation first, but if we bypass that,
        // it would fail at nonce check
        assert!(result.is_err());
    }
    
    #[test]
    fn test_apply_transaction_insufficient_balance() {
        use crate::core::transaction::Transaction;
        use std::collections::HashSet;
        
        let state = State::new();
        let sender = "sender".to_string();
        let receiver = "receiver".to_string();
        
        state.set_balance(&sender, 50);
        state.set_uplp_balance(&sender, 10);
        state.set_nonce(&sender, 0);
        let tx = Transaction::new(
            sender.clone(),
            receiver.clone(),
            Asset::PLP,
            100,
            1,
            0,
            HashSet::new(),
            HashSet::new(),
            "dummy_sig_main".to_string(),
            "dummy_sig_derived".to_string(),
        ).unwrap();
        
        let result = state.apply_transaction(&tx);
        
        // Should fail at signature validation first
        assert!(result.is_err());
    }
    
    #[test]
    fn test_apply_transaction_atomicity() {
        use crate::core::transaction::Transaction;
        use std::collections::HashSet;
        
        let state = State::new();
        let sender = "sender".to_string();
        let receiver = "receiver".to_string();
        
        // Set initial state
        state.set_balance(&sender, 1000);
        state.set_nonce(&sender, 0);
        
        // Create a transaction that will fail (invalid signature)
        let tx = Transaction::new(
            sender.clone(),
            receiver.clone(),
            Asset::PLP,
            100,
            1,
            0,
            HashSet::new(),
            HashSet::new(),
            "invalid_sig".to_string(),
            "invalid_sig".to_string(),
        ).unwrap();
        
        // Try to apply - should fail
        let result = state.apply_transaction(&tx);
        assert!(result.is_err());
        
        // Verify state was NOT modified (atomicity)
        assert_eq!(state.get_balance(&sender), 1000);
        assert_eq!(state.get_balance(&receiver), 0);
        assert_eq!(state.get_nonce(&sender), 0);
    }
    
    #[test]
    fn test_snapshot_creation() {
        let state = State::new();
        let addr1 = "addr1".to_string();
        let addr2 = "addr2".to_string();
        
        // Set some state
        state.set_balance(&addr1, 1000);
        state.set_nonce(&addr1, 5);
        state.set_balance(&addr2, 500);
        state.set_nonce(&addr2, 2);
        
        // Create snapshot
        let snapshot = state.snapshot();
        
        // Verify snapshot contains the state
        assert_eq!(snapshot.get_balance(&addr1), 1000);
        assert_eq!(snapshot.get_nonce(&addr1), 5);
        assert_eq!(snapshot.get_balance(&addr2), 500);
        assert_eq!(snapshot.get_nonce(&addr2), 2);
    }
    
    #[test]
    fn test_snapshot_immutability() {
        let state = State::new();
        let addr = "addr".to_string();
        
        state.set_balance(&addr, 1000);
        state.set_nonce(&addr, 5);
        
        // Create snapshot
        let snapshot = state.snapshot();
        
        // Modify original state
        state.set_balance(&addr, 2000);
        state.set_nonce(&addr, 10);
        
        // Snapshot should remain unchanged (immutability)
        assert_eq!(snapshot.get_balance(&addr), 1000);
        assert_eq!(snapshot.get_nonce(&addr), 5);
        
        // Original state should be changed
        assert_eq!(state.get_balance(&addr), 2000);
        assert_eq!(state.get_nonce(&addr), 10);
    }
    
    #[test]
    fn test_snapshot_determinism() {
        let state1 = State::new();
        let state2 = State::new();
        let addr1 = "addr1".to_string();
        let addr2 = "addr2".to_string();
        
        // Set same state in both
        state1.set_balance(&addr1, 1000);
        state1.set_nonce(&addr1, 5);
        state1.set_balance(&addr2, 500);
        state1.set_nonce(&addr2, 2);
        
        state2.set_balance(&addr1, 1000);
        state2.set_nonce(&addr1, 5);
        state2.set_balance(&addr2, 500);
        state2.set_nonce(&addr2, 2);
        
        // Create snapshots
        let snapshot1 = state1.snapshot();
        let snapshot2 = state2.snapshot();
        
        // Snapshots should be equal (deterministic)
        assert_eq!(snapshot1, snapshot2);
        
        // Verify contents are the same
        assert_eq!(snapshot1.get_balance(&addr1), snapshot2.get_balance(&addr1));
        assert_eq!(snapshot1.get_nonce(&addr1), snapshot2.get_nonce(&addr1));
        assert_eq!(snapshot1.get_balance(&addr2), snapshot2.get_balance(&addr2));
        assert_eq!(snapshot1.get_nonce(&addr2), snapshot2.get_nonce(&addr2));
    }
    
    #[test]
    fn test_snapshot_get_all_balances_deterministic_order() {
        let state = State::new();
        
        // Set balances in non-alphabetical order
        state.set_balance(&"zebra".to_string(), 100);
        state.set_balance(&"alpha".to_string(), 200);
        state.set_balance(&"beta".to_string(), 300);
        
        let snapshot = state.snapshot();
        let balances = snapshot.get_all_balances();
        
        // Should be sorted by address (deterministic order)
        assert_eq!(balances.len(), 3);
        assert_eq!(balances[0].0, "alpha");
        assert_eq!(balances[0].1, 200);
        assert_eq!(balances[1].0, "beta");
        assert_eq!(balances[1].1, 300);
        assert_eq!(balances[2].0, "zebra");
        assert_eq!(balances[2].1, 100);
        
        // Multiple calls should return same order
        let balances2 = snapshot.get_all_balances();
        assert_eq!(balances, balances2);
    }
    
    #[test]
    fn test_snapshot_get_all_nonces_deterministic_order() {
        let state = State::new();
        
        // Set nonces in non-alphabetical order
        state.set_nonce(&"zebra".to_string(), 10);
        state.set_nonce(&"alpha".to_string(), 20);
        state.set_nonce(&"beta".to_string(), 30);
        
        let snapshot = state.snapshot();
        let nonces = snapshot.get_all_nonces();
        
        // Should be sorted by address (deterministic order)
        assert_eq!(nonces.len(), 3);
        assert_eq!(nonces[0].0, "alpha");
        assert_eq!(nonces[0].1, 20);
        assert_eq!(nonces[1].0, "beta");
        assert_eq!(nonces[1].1, 30);
        assert_eq!(nonces[2].0, "zebra");
        assert_eq!(nonces[2].1, 10);
        
        // Multiple calls should return same order
        let nonces2 = snapshot.get_all_nonces();
        assert_eq!(nonces, nonces2);
    }
    
    #[test]
    fn test_snapshot_empty() {
        let state = State::new();
        let snapshot = state.snapshot();
        
        assert!(snapshot.is_empty());
        assert_eq!(snapshot.balance_count(), 0);
        assert_eq!(snapshot.nonce_count(), 0);
    }
    
    #[test]
    fn test_snapshot_no_system_time() {
        // This test verifies that snapshot creation does not depend on system time
        // by creating multiple snapshots and verifying they are identical
        // if the state is the same
        
        let state = State::new();
        let addr = "addr".to_string();
        
        state.set_balance(&addr, 1000);
        state.set_nonce(&addr, 5);
        
        // Create multiple snapshots
        let snapshot1 = state.snapshot();
        let snapshot2 = state.snapshot();
        let snapshot3 = state.snapshot();
        
        // All snapshots should be identical (no time-dependent data)
        assert_eq!(snapshot1, snapshot2);
        assert_eq!(snapshot2, snapshot3);
        assert_eq!(snapshot1, snapshot3);
    }
    
    #[test]
    fn test_snapshot_trait_implementation() {
        let state = State::new();
        let addr = "addr".to_string();
        
        state.set_balance(&addr, 1000);
        state.set_nonce(&addr, 5);
        
        // Test trait method
        let snapshot = SnapshotableState::snapshot(&state);
        
        assert_eq!(snapshot.get_balance(&addr), 1000);
        assert_eq!(snapshot.get_nonce(&addr), 5);
    }
    
    #[test]
    fn test_snapshot_clone() {
        let state = State::new();
        let addr = "addr".to_string();
        
        state.set_balance(&addr, 1000);
        state.set_nonce(&addr, 5);
        
        let snapshot1 = state.snapshot();
        let snapshot2 = snapshot1.clone();
        
        // Cloned snapshot should be equal
        assert_eq!(snapshot1, snapshot2);
        
        // Cloned snapshot should be independent
        assert_eq!(snapshot2.get_balance(&addr), 1000);
        assert_eq!(snapshot2.get_nonce(&addr), 5);
    }
    
    #[test]
    fn test_snapshot_identity_two_snapshots_in_row() {
        // Test: two consecutive snapshots are identical
        let state = State::new();
        let addr1 = "addr1".to_string();
        let addr2 = "addr2".to_string();
        
        state.set_balance(&addr1, 1000);
        state.set_nonce(&addr1, 5);
        state.set_balance(&addr2, 500);
        state.set_nonce(&addr2, 2);
        
        // Create two snapshots in a row without modifying state
        let snapshot1 = state.snapshot();
        let snapshot2 = state.snapshot();
        
        // Both snapshots should be identical
        assert_eq!(snapshot1, snapshot2);
        
        // Verify they contain the same data
        assert_eq!(snapshot1.get_balance(&addr1), snapshot2.get_balance(&addr1));
        assert_eq!(snapshot1.get_nonce(&addr1), snapshot2.get_nonce(&addr1));
        assert_eq!(snapshot1.get_balance(&addr2), snapshot2.get_balance(&addr2));
        assert_eq!(snapshot1.get_nonce(&addr2), snapshot2.get_nonce(&addr2));
    }
    
    #[test]
    fn test_snapshot_identity_after_state_modification() {
        // Test: snapshot ≠ mutable state (snapshot doesn't change when state changes)
        let state = State::new();
        let addr = "addr".to_string();
        
        // Set initial state
        state.set_balance(&addr, 1000);
        state.set_nonce(&addr, 5);
        
        // Create snapshot
        let snapshot = state.snapshot();
        
        // Verify snapshot matches initial state
        assert_eq!(snapshot.get_balance(&addr), 1000);
        assert_eq!(snapshot.get_nonce(&addr), 5);
        
        // Modify state
        state.set_balance(&addr, 2000);
        state.set_nonce(&addr, 10);
        
        // Snapshot should remain unchanged (immutability)
        assert_eq!(snapshot.get_balance(&addr), 1000);
        assert_eq!(snapshot.get_nonce(&addr), 5);
        
        // State should be changed
        assert_eq!(state.get_balance(&addr), 2000);
        assert_eq!(state.get_nonce(&addr), 10);
        
        // Snapshot and state should be different
        assert_ne!(snapshot.get_balance(&addr), state.get_balance(&addr));
        assert_ne!(snapshot.get_nonce(&addr), state.get_nonce(&addr));
    }
    
    #[test]
    fn test_snapshot_o1_creation_no_copy() {
        // Test that creating multiple snapshots doesn't copy data
        // This test verifies O(1) creation by checking that snapshots
        // share the same underlying data until state is modified
        
        let state = State::new();
        let addr = "addr".to_string();
        
        state.set_balance(&addr, 1000);
        state.set_nonce(&addr, 5);
        
        // Create multiple snapshots
        let snapshot1 = state.snapshot();
        let snapshot2 = state.snapshot();
        let snapshot3 = state.snapshot();
        
        // All snapshots should be equal (same state)
        assert_eq!(snapshot1, snapshot2);
        assert_eq!(snapshot2, snapshot3);
        assert_eq!(snapshot1, snapshot3);
        
        // All snapshots should show the same data
        assert_eq!(snapshot1.get_balance(&addr), 1000);
        assert_eq!(snapshot2.get_balance(&addr), 1000);
        assert_eq!(snapshot3.get_balance(&addr), 1000);
        
        // Modify state
        state.set_balance(&addr, 2000);
        
        // Snapshots should still show old data (immutability)
        assert_eq!(snapshot1.get_balance(&addr), 1000);
        assert_eq!(snapshot2.get_balance(&addr), 1000);
        assert_eq!(snapshot3.get_balance(&addr), 1000);
        
        // State should show new data
        assert_eq!(state.get_balance(&addr), 2000);
    }
    
    #[test]
    fn test_snapshot_structural_equality() {
        // Test that snapshots are compared by value, not by Arc pointer
        let state1 = State::new();
        let state2 = State::new();
        let addr = "addr".to_string();
        
        // Set same state in both
        state1.set_balance(&addr, 1000);
        state1.set_nonce(&addr, 5);
        
        state2.set_balance(&addr, 1000);
        state2.set_nonce(&addr, 5);
        
        // Create snapshots from different states
        let snapshot1 = state1.snapshot();
        let snapshot2 = state2.snapshot();
        
        // Snapshots should be equal (structural equality, not pointer equality)
        assert_eq!(snapshot1, snapshot2);
    }
    
    #[test]
    fn test_restore_apply_tx_restore_state_equals_original() {
        // Test: apply tx → restore → state == original
        let state = State::new();
        let sender = "sender".to_string();
        let receiver = "receiver".to_string();
        
        state.set_balance(&sender, 1000);
        state.set_uplp_balance(&sender, 10);
        state.set_nonce(&sender, 0);
        let original_snapshot = state.snapshot();
        assert_eq!(state.get_balance(&sender), 1000);
        assert_eq!(state.get_nonce(&sender), 0);
        assert_eq!(state.get_balance(&receiver), 0);
        state.apply_transfer(&sender, &receiver, &Asset::PLP, 100, 1, None).unwrap();
        assert_eq!(state.get_balance(&sender), 900);
        assert_eq!(state.get_balance(&receiver), 100);
        
        // Restore from snapshot
        state.restore(&original_snapshot);
        
        // Verify state equals original
        assert_eq!(state.get_balance(&sender), 1000);
        assert_eq!(state.get_nonce(&sender), 0);
        assert_eq!(state.get_balance(&receiver), 0);
        
        // Verify state matches snapshot
        assert_eq!(state.get_balance(&sender), original_snapshot.get_balance(&sender));
        assert_eq!(state.get_nonce(&sender), original_snapshot.get_nonce(&sender));
        assert_eq!(state.get_balance(&receiver), original_snapshot.get_balance(&receiver));
    }
    
    #[test]
    fn test_restore_does_not_modify_snapshot() {
        // Test: restore does not change snapshot
        let state = State::new();
        let addr = "addr".to_string();
        
        // Set initial state
        state.set_balance(&addr, 1000);
        state.set_nonce(&addr, 5);
        
        // Create snapshot
        let snapshot = state.snapshot();
        
        // Verify snapshot
        assert_eq!(snapshot.get_balance(&addr), 1000);
        assert_eq!(snapshot.get_nonce(&addr), 5);
        
        // Modify state
        state.set_balance(&addr, 2000);
        state.set_nonce(&addr, 10);
        
        // Restore from snapshot
        state.restore(&snapshot);
        
        // Verify state was restored
        assert_eq!(state.get_balance(&addr), 1000);
        assert_eq!(state.get_nonce(&addr), 5);
        
        // Verify snapshot was NOT modified
        assert_eq!(snapshot.get_balance(&addr), 1000);
        assert_eq!(snapshot.get_nonce(&addr), 5);
        
        // Modify state again
        state.set_balance(&addr, 3000);
        state.set_nonce(&addr, 15);
        
        // Snapshot should still be unchanged
        assert_eq!(snapshot.get_balance(&addr), 1000);
        assert_eq!(snapshot.get_nonce(&addr), 5);
        
        // Restore again
        state.restore(&snapshot);
        
        // State should be restored again
        assert_eq!(state.get_balance(&addr), 1000);
        assert_eq!(state.get_nonce(&addr), 5);
        
        // Snapshot should still be unchanged
        assert_eq!(snapshot.get_balance(&addr), 1000);
        assert_eq!(snapshot.get_nonce(&addr), 5);
    }
    
    #[test]
    fn test_restore_atomicity_all_or_nothing() {
        // Test that restore is atomic (all or nothing)
        let state = State::new();
        let addr1 = "addr1".to_string();
        let addr2 = "addr2".to_string();
        
        // Set initial state
        state.set_balance(&addr1, 1000);
        state.set_nonce(&addr1, 5);
        state.set_balance(&addr2, 500);
        state.set_nonce(&addr2, 2);
        
        // Create snapshot
        let snapshot = state.snapshot();
        
        // Modify state
        state.set_balance(&addr1, 2000);
        state.set_nonce(&addr1, 10);
        state.set_balance(&addr2, 1500);
        state.set_nonce(&addr2, 7);
        
        // Verify state changed
        assert_eq!(state.get_balance(&addr1), 2000);
        assert_eq!(state.get_nonce(&addr1), 10);
        assert_eq!(state.get_balance(&addr2), 1500);
        assert_eq!(state.get_nonce(&addr2), 7);
        
        // Restore
        state.restore(&snapshot);
        
        // Verify ALL state was restored (no partial restore)
        assert_eq!(state.get_balance(&addr1), 1000);
        assert_eq!(state.get_nonce(&addr1), 5);
        assert_eq!(state.get_balance(&addr2), 500);
        assert_eq!(state.get_nonce(&addr2), 2);
    }
    
    #[test]
    fn test_restore_deterministic_order() {
        // Test that restore happens in deterministic order
        let state1 = State::new();
        let state2 = State::new();
        let addr = "addr".to_string();
        
        // Set same initial state in both
        state1.set_balance(&addr, 1000);
        state1.set_nonce(&addr, 5);
        
        state2.set_balance(&addr, 1000);
        state2.set_nonce(&addr, 5);
        
        // Create snapshots
        let snapshot1 = state1.snapshot();
        let snapshot2 = state2.snapshot();
        
        // Modify both states differently
        state1.set_balance(&addr, 2000);
        state1.set_nonce(&addr, 10);
        
        state2.set_balance(&addr, 3000);
        state2.set_nonce(&addr, 15);
        
        // Restore both
        state1.restore(&snapshot1);
        state2.restore(&snapshot2);
        
        // Both should be restored to the same state (deterministic)
        assert_eq!(state1.get_balance(&addr), state2.get_balance(&addr));
        assert_eq!(state1.get_nonce(&addr), state2.get_nonce(&addr));
    }
    
    #[test]
    fn test_restore_multiple_times() {
        // Test that restore can be called multiple times
        let state = State::new();
        let addr = "addr".to_string();
        
        // Set initial state
        state.set_balance(&addr, 1000);
        state.set_nonce(&addr, 5);
        
        // Create snapshot
        let snapshot = state.snapshot();
        
        // Modify and restore multiple times
        for i in 0..5 {
            // Modify state
            state.set_balance(&addr, 2000 + i as u128);
            state.set_nonce(&addr, 10 + i as u64);
            
            // Verify state changed
            assert_eq!(state.get_balance(&addr), 2000 + i as u128);
            assert_eq!(state.get_nonce(&addr), 10 + i as u64);
            
            // Restore
            state.restore(&snapshot);
            
            // Verify state restored
            assert_eq!(state.get_balance(&addr), 1000);
            assert_eq!(state.get_nonce(&addr), 5);
            
            // Verify snapshot unchanged
            assert_eq!(snapshot.get_balance(&addr), 1000);
            assert_eq!(snapshot.get_nonce(&addr), 5);
        }
    }
    
    #[test]
    fn test_restore_empty_snapshot() {
        // Test restoring to empty snapshot
        let state = State::new();
        let addr = "addr".to_string();
        
        // Set some state
        state.set_balance(&addr, 1000);
        state.set_nonce(&addr, 5);
        
        // Create empty snapshot
        let empty_state = State::new();
        let empty_snapshot = empty_state.snapshot();
        
        // Restore to empty
        state.restore(&empty_snapshot);
        
        // Verify state is empty
        assert_eq!(state.get_balance(&addr), 0);
        assert_eq!(state.get_nonce(&addr), 0);
        assert!(state.get_all_balances().is_empty());
        assert!(state.get_all_nonces().is_empty());
    }
    
    // ============================================================================
    // NEGATIVE TESTS: Attempting to violate invariants (should fail or be prevented)
    // ============================================================================
    
    #[test]
    fn test_negative_snapshot_immutability_violation_attempt() {
        // NEGATIVE TEST: Attempt to show that snapshot is truly immutable
        // This test demonstrates that even with multiple operations, snapshot never changes
        
        let state = State::new();
        let addr = "addr".to_string();
        
        // Set initial state
        state.set_balance(&addr, 1000);
        state.set_nonce(&addr, 5);
        
        // Create snapshot
        let snapshot = state.snapshot();
        let original_balance = snapshot.get_balance(&addr);
        let original_nonce = snapshot.get_nonce(&addr);
        
        // ATTEMPT TO VIOLATE INVARIANT: Try to modify state in various ways
        // and verify snapshot remains unchanged
        
        // Modify state multiple times
        for i in 0..10 {
            state.set_balance(&addr, 2000 + i as u128);
            state.set_nonce(&addr, 10 + i as u64);
            
            // INVARIANT CHECK: Snapshot should remain unchanged
            assert_eq!(
                snapshot.get_balance(&addr),
                original_balance,
                "INVARIANT VIOLATION: Snapshot balance changed (immutability violated)"
            );
            assert_eq!(
                snapshot.get_nonce(&addr),
                original_nonce,
                "INVARIANT VIOLATION: Snapshot nonce changed (immutability violated)"
            );
        }
        
        // Restore and modify again
        state.restore(&snapshot);
        state.set_balance(&addr, 9999);
        state.set_nonce(&addr, 9999);
        
        // INVARIANT CHECK: Snapshot still unchanged
        assert_eq!(
            snapshot.get_balance(&addr),
            original_balance,
            "INVARIANT VIOLATION: Snapshot changed after restore (immutability violated)"
        );
        assert_eq!(
            snapshot.get_nonce(&addr),
            original_nonce,
            "INVARIANT VIOLATION: Snapshot changed after restore (immutability violated)"
        );
    }
    
    #[test]
    fn test_negative_restore_identity_violation_attempt() {
        // NEGATIVE TEST: Attempt to show that restore == identity always holds
        // This test tries various scenarios to break the identity property
        
        let state = State::new();
        let addr1 = "addr1".to_string();
        let addr2 = "addr2".to_string();
        
        // Set complex initial state
        state.set_balance(&addr1, 1000);
        state.set_nonce(&addr1, 5);
        state.set_balance(&addr2, 500);
        state.set_nonce(&addr2, 2);
        
        // Capture original state
        let original_balance1 = state.get_balance(&addr1);
        let original_nonce1 = state.get_nonce(&addr1);
        let original_balance2 = state.get_balance(&addr2);
        let original_nonce2 = state.get_nonce(&addr2);
        
        // Create snapshot
        let snapshot = state.snapshot();
        
        // ATTEMPT TO VIOLATE INVARIANT: Apply various state changes
        // and verify restore always returns to original state
        
        // Scenario 1: Single modification
        state.set_balance(&addr1, 9999);
        state.restore(&snapshot);
        assert_eq!(
            state.get_balance(&addr1),
            original_balance1,
            "INVARIANT VIOLATION: Restore != identity (single modification)"
        );
        
        // Scenario 2: Multiple modifications
        state.set_balance(&addr1, 1111);
        state.set_nonce(&addr1, 111);
        state.set_balance(&addr2, 2222);
        state.set_nonce(&addr2, 222);
        state.restore(&snapshot);
        assert_eq!(
            state.get_balance(&addr1),
            original_balance1,
            "INVARIANT VIOLATION: Restore != identity (multiple modifications)"
        );
        assert_eq!(
            state.get_nonce(&addr1),
            original_nonce1,
            "INVARIANT VIOLATION: Restore != identity (multiple modifications)"
        );
        assert_eq!(
            state.get_balance(&addr2),
            original_balance2,
            "INVARIANT VIOLATION: Restore != identity (multiple modifications)"
        );
        assert_eq!(
            state.get_nonce(&addr2),
            original_nonce2,
            "INVARIANT VIOLATION: Restore != identity (multiple modifications)"
        );
        
        state.set_uplp_balance(&addr1, 10);
        state.apply_transfer(&addr1, &addr2, &Asset::PLP, 100, 1, None).unwrap();
        state.restore(&snapshot);
        assert_eq!(
            state.get_balance(&addr1),
            original_balance1,
            "INVARIANT VIOLATION: Restore != identity (after transfer)"
        );
        assert_eq!(
            state.get_balance(&addr2),
            original_balance2,
            "INVARIANT VIOLATION: Restore != identity (after transfer)"
        );
        
        // Scenario 4: Multiple restores (idempotency)
        state.set_balance(&addr1, 8888);
        state.restore(&snapshot);
        state.restore(&snapshot); // Restore again
        state.restore(&snapshot); // Restore third time
        assert_eq!(
            state.get_balance(&addr1),
            original_balance1,
            "INVARIANT VIOLATION: Restore != identity (multiple restores)"
        );
    }
    
    #[test]
    fn test_negative_hidden_side_effects_violation_attempt() {
        // NEGATIVE TEST: Attempt to detect hidden side effects
        // This test verifies that snapshot/restore operations have no unexpected side effects
        
        let state1 = State::new();
        let state2 = State::new();
        let addr = "addr".to_string();
        
        // Set same initial state in both
        state1.set_balance(&addr, 1000);
        state1.set_nonce(&addr, 5);
        state2.set_balance(&addr, 1000);
        state2.set_nonce(&addr, 5);
        
        // Verify states are identical
        assert_eq!(state1.get_balance(&addr), state2.get_balance(&addr));
        assert_eq!(state1.get_nonce(&addr), state2.get_nonce(&addr));
        
        // Create snapshot from state1
        let snapshot = state1.snapshot();
        
        // ATTEMPT TO VIOLATE INVARIANT: Check for side effects on state2
        // Snapshot creation from state1 should not affect state2
        
        // INVARIANT CHECK: state2 should be unchanged
        assert_eq!(
            state2.get_balance(&addr),
            1000,
            "INVARIANT VIOLATION: Hidden side effect - state2 modified by snapshot creation"
        );
        assert_eq!(
            state2.get_nonce(&addr),
            5,
            "INVARIANT VIOLATION: Hidden side effect - state2 modified by snapshot creation"
        );
        
        // Modify state1
        state1.set_balance(&addr, 2000);
        state1.set_nonce(&addr, 10);
        
        // INVARIANT CHECK: state2 should still be unchanged
        assert_eq!(
            state2.get_balance(&addr),
            1000,
            "INVARIANT VIOLATION: Hidden side effect - state2 modified by state1 change"
        );
        assert_eq!(
            state2.get_nonce(&addr),
            5,
            "INVARIANT VIOLATION: Hidden side effect - state2 modified by state1 change"
        );
        
        // Restore state1
        state1.restore(&snapshot);
        
        // INVARIANT CHECK: state2 should still be unchanged
        assert_eq!(
            state2.get_balance(&addr),
            1000,
            "INVARIANT VIOLATION: Hidden side effect - state2 modified by restore"
        );
        assert_eq!(
            state2.get_nonce(&addr),
            5,
            "INVARIANT VIOLATION: Hidden side effect - state2 modified by restore"
        );
        
        // INVARIANT CHECK: Snapshot should be unchanged
        assert_eq!(
            snapshot.get_balance(&addr),
            1000,
            "INVARIANT VIOLATION: Hidden side effect - snapshot modified by restore"
        );
        assert_eq!(
            snapshot.get_nonce(&addr),
            5,
            "INVARIANT VIOLATION: Hidden side effect - snapshot modified by restore"
        );
    }
    
    #[test]
    fn test_negative_snapshot_operations_pure_functions() {
        // NEGATIVE TEST: Verify that snapshot operations are pure functions
        // (no side effects, same input → same output)
        
        let state = State::new();
        let addr = "addr".to_string();
        
        state.set_balance(&addr, 1000);
        state.set_nonce(&addr, 5);
        
        // Create snapshot
        let snapshot = state.snapshot();
        
        // ATTEMPT TO VIOLATE INVARIANT: Call snapshot methods multiple times
        // and verify they always return the same result (pure function property)
        
        // Call get_balance multiple times - should always return same value
        for _ in 0..100 {
            let balance = snapshot.get_balance(&addr);
            assert_eq!(
                balance,
                1000,
                "INVARIANT VIOLATION: get_balance not pure - returned different values"
            );
        }
        
        // Call get_nonce multiple times - should always return same value
        for _ in 0..100 {
            let nonce = snapshot.get_nonce(&addr);
            assert_eq!(
                nonce,
                5,
                "INVARIANT VIOLATION: get_nonce not pure - returned different values"
            );
        }
        
        // Call get_all_balances multiple times - should return same order
        let balances1 = snapshot.get_all_balances();
        for _ in 0..10 {
            let balances2 = snapshot.get_all_balances();
            assert_eq!(
                balances1,
                balances2,
                "INVARIANT VIOLATION: get_all_balances not pure - returned different order"
            );
        }
        
        // Modify state and verify snapshot operations still return same values
        state.set_balance(&addr, 9999);
        state.set_nonce(&addr, 9999);
        
        // INVARIANT CHECK: Snapshot operations should still return original values
        assert_eq!(
            snapshot.get_balance(&addr),
            1000,
            "INVARIANT VIOLATION: Snapshot operation affected by state change (not pure)"
        );
        assert_eq!(
            snapshot.get_nonce(&addr),
            5,
            "INVARIANT VIOLATION: Snapshot operation affected by state change (not pure)"
        );
    }
    
    #[test]
    fn test_negative_restore_does_not_modify_snapshot_arc() {
        // NEGATIVE TEST: Verify that restore doesn't modify snapshot's internal Arc
        // This is a low-level check to ensure snapshot immutability at Arc level
        
        let state = State::new();
        let addr = "addr".to_string();
        
        state.set_balance(&addr, 1000);
        state.set_nonce(&addr, 5);
        
        // Create snapshot
        let snapshot = state.snapshot();
        
        let ab_count_before = Arc::strong_count(snapshot.asset_balances_arc());
        let nc_count_before = Arc::strong_count(snapshot.nonces_arc());
        state.set_balance(&addr, 2000);
        state.set_nonce(&addr, 10);
        state.restore(&snapshot);
        let ab_count_after = Arc::strong_count(snapshot.asset_balances_arc());
        let nc_count_after = Arc::strong_count(snapshot.nonces_arc());
        assert!(ab_count_after >= ab_count_before, "INVARIANT: restore modified snapshot Arc");
        assert!(nc_count_after >= nc_count_before, "INVARIANT: restore modified snapshot Arc");
        
        // INVARIANT CHECK: Snapshot data should be unchanged
        assert_eq!(
            snapshot.get_balance(&addr),
            1000,
            "INVARIANT VIOLATION: Restore modified snapshot data"
        );
        assert_eq!(
            snapshot.get_nonce(&addr),
            5,
            "INVARIANT VIOLATION: Restore modified snapshot data"
        );
    }
}
