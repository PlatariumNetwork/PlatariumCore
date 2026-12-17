//! Persistent JSON state file for gateway CLI integration.
//!
//! Atomic write via temp file + rename. Same transaction sequence yields the same file contents.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::core::asset::Asset;
use crate::core::execution::{ExecutionContext, ExecutionLogic};
use crate::core::state::{State, TREASURY_ADDRESS};
use crate::core::transaction::Transaction;
use crate::error::{PlatariumError, Result};

pub const STATE_FILE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateFileData {
    pub version: u32,
    /// (address, asset_canonical, balance as decimal string)
    pub asset_balances: Vec<(String, String, String)>,
    pub uplp_balances: Vec<(String, String)>,
    pub nonces: Vec<(String, u64)>,
    /// Opaque contact escrows: (request_id_hash, locker, amount_uplp string, status u8)
    #[serde(default)]
    pub contact_escrows: Vec<(String, String, String, u8)>,
    /// Full generic escrow records (JSON objects).
    #[serde(default)]
    pub escrows_json: Vec<String>,
    /// Consensus timestamp of the last block that started on this state (deal deadlines).
    #[serde(default)]
    pub logical_time: u64,
    /// Entropy of the block that last started on this state (hex). Panels mix it in.
    #[serde(default)]
    pub block_seed: String,
}

impl StateFileData {
    pub fn empty() -> Self {
        Self {
            version: STATE_FILE_VERSION,
            asset_balances: Vec::new(),
            uplp_balances: Vec::new(),
            nonces: Vec::new(),
            contact_escrows: Vec::new(),
            escrows_json: Vec::new(),
            logical_time: 0,
            block_seed: String::new(),
        }
    }

    pub fn from_state(state: &State) -> Self {
        let snap = state.create_snapshot();
        let mut asset_balances: Vec<(String, String, String)> = snap
            .asset_balances_arc()
            .iter()
            .map(|((addr, asset), bal)| (addr.clone(), asset.clone(), bal.to_string()))
            .collect();
        asset_balances.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));

        let mut uplp_balances: Vec<(String, String)> = snap
            .uplp_balances_arc()
            .iter()
            .map(|(addr, bal)| (addr.clone(), bal.to_string()))
            .collect();
        uplp_balances.sort_by(|a, b| a.0.cmp(&b.0));

        let mut nonces: Vec<(String, u64)> = snap
            .nonces_arc()
            .iter()
            .map(|(addr, n)| (addr.clone(), *n))
            .collect();
        nonces.sort_by(|a, b| a.0.cmp(&b.0));

        let mut escrows: Vec<_> = snap.contact_escrows_arc().values().cloned().collect();
        escrows.sort_by(|a, b| a.escrow_id.cmp(&b.escrow_id));
        let escrows_json: Vec<String> = escrows
            .iter()
            .map(|e| {
                serde_json::to_string(e).expect("Escrow must serialize for state file")
            })
            .collect();
        let contact_escrows: Vec<(String, String, String, u8)> = escrows
            .iter()
            .map(|e| {
                (
                    e.escrow_id.clone(),
                    e.creator.clone(),
                    e.amount.to_string(),
                    e.status as u8,
                )
            })
            .collect();

        Self {
            version: STATE_FILE_VERSION,
            asset_balances,
            uplp_balances,
            nonces,
            contact_escrows,
            escrows_json,
            logical_time: state.logical_time(),
            block_seed: hex::encode(state.block_seed()),
        }
    }

    pub fn into_state(self) -> Result<State> {
        if self.version != STATE_FILE_VERSION {
            return Err(PlatariumError::State(format!(
                "unsupported state file version {}",
                self.version
            )));
        }
        let state = State::new();
        state.set_logical_time(self.logical_time);
        if let Ok(bytes) = hex::decode(&self.block_seed) {
            if let Ok(seed) = <[u8; 32]>::try_from(bytes.as_slice()) {
                state.set_block_seed(seed);
            }
        }
        for (addr, asset, bal_str) in self.asset_balances {
            let bal: u128 = bal_str
                .parse()
                .map_err(|e| PlatariumError::State(format!("invalid balance for {}: {}", addr, e)))?;
            let asset_enum = if asset == Asset::PLP.as_canonical() {
                Asset::PLP
            } else if asset.starts_with("Token:") {
                Asset::Token(asset["Token:".len()..].to_string())
            } else {
                Asset::Token(asset)
            };
            state.set_asset_balance(&addr, &asset_enum, bal);
        }
        for (addr, bal_str) in self.uplp_balances {
            let bal: u128 = bal_str.parse().map_err(|e| {
                PlatariumError::State(format!("invalid uplp balance for {}: {}", addr, e))
            })?;
            state.set_uplp_balance(&addr, bal);
        }
        for (addr, nonce) in self.nonces {
            state.set_nonce(&addr, nonce);
        }
        if !self.escrows_json.is_empty() {
            for js in self.escrows_json {
                let e: crate::modules::escrow::Escrow = serde_json::from_str(&js).map_err(|e| {
                    PlatariumError::State(format!("invalid escrow json: {}", e))
                })?;
                state.restore_escrow(e);
            }
        } else {
            for (rid, locker, amt_str, status_u8) in self.contact_escrows {
                let amount_uplp: u128 = amt_str.parse().map_err(|e| {
                    PlatariumError::State(format!("invalid escrow amount for {}: {}", rid, e))
                })?;
                let status = crate::modules::escrow::EscrowStatus::from_u8(status_u8)
                    .unwrap_or(crate::modules::escrow::EscrowStatus::Locked);
                state.restore_contact_escrow(
                    &rid,
                    crate::core::contact_escrow::ContactEscrowEntry {
                        locker,
                        amount_uplp,
                        status,
                    },
                );
            }
        }
        Ok(state)
    }
}

pub fn init_state_file(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            PlatariumError::State(format!("create state dir {}: {}", parent.display(), e))
        })?;
    }
    let state = State::new();
    save_state_file(path, &state)
}

pub fn load_state_file(path: &Path) -> Result<State> {
    let data = fs::read_to_string(path).map_err(|e| {
        PlatariumError::State(format!("read state file {}: {}", path.display(), e))
    })?;
    let file: StateFileData = serde_json::from_str(&data).map_err(|e| {
        PlatariumError::State(format!("parse state file {}: {}", path.display(), e))
    })?;
    file.into_state()
}

pub fn save_state_file(path: &Path, state: &State) -> Result<()> {
    let file = StateFileData::from_state(state);
    let json = serde_json::to_string_pretty(&file).map_err(|e| {
        PlatariumError::State(format!("serialize state file: {}", e))
    })?;
    atomic_write(path, json.as_bytes())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            PlatariumError::State(format!("create state dir {}: {}", parent.display(), e))
        })?;
    }
    let tmp = temp_path(path);
    fs::write(&tmp, bytes).map_err(|e| {
        PlatariumError::State(format!("write temp state {}: {}", tmp.display(), e))
    })?;
    fs::rename(&tmp, path).map_err(|e| {
        PlatariumError::State(format!(
            "rename state {} -> {}: {}",
            tmp.display(),
            path.display(),
            e
        ))
    })?;
    Ok(())
}

fn temp_path(path: &Path) -> PathBuf {
    let mut tmp = path.to_path_buf();
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("state.json");
    tmp.set_file_name(format!("{}.tmp", name));
    tmp
}

pub fn with_state_file<F>(path: &Path, f: F) -> Result<()>
where
    F: FnOnce(&State) -> Result<()>,
{
    let state = if path.exists() {
        load_state_file(path)?
    } else {
        State::new()
    };
    f(&state)?;
    save_state_file(path, &state)
}

pub fn with_state_file_mut<F, T>(path: &Path, f: F) -> Result<T>
where
    F: FnOnce(&State) -> Result<T>,
{
    let state = if path.exists() {
        load_state_file(path)?
    } else {
        State::new()
    };
    let out = f(&state)?;
    save_state_file(path, &state)?;
    Ok(out)
}

pub fn state_query_json(path: &Path, address: &str, asset: &str) -> Result<String> {
    let state = load_state_file(path)?;
    let asset_enum = parse_asset(asset)?;
    let balance = if asset_enum == Asset::PLP {
        state.get_balance(&address.to_string())
    } else {
        state.get_asset_balance(&address.to_string(), &asset_enum)
    };
    let uplp = state.get_uplp_balance(&address.to_string());
    let nonce = state.get_nonce(&address.to_string());
    let fee_spendable = state.fee_spendable_uplp(&address.to_string());
    let tokens = state.token_balances_of(&address.to_string());
    let xp = tokens
        .get(&Asset::xp().as_canonical())
        .cloned()
        .unwrap_or_else(|| "0".to_string());
    let out = serde_json::json!({
        "address": address,
        "asset": asset_enum.as_canonical(),
        "balance": balance.to_string(),
        "uplp_balance": uplp.to_string(),
        "fee_spendable_uplp": fee_spendable.to_string(),
        "nonce": nonce,
        "tokens": tokens,
        "xp": xp,
        "locked_uplp": state.deal_locked_uplp(&address.to_string()).to_string(),
        "receivable_uplp": state.deal_receivable_uplp(&address.to_string()).to_string(),
    });
    Ok(serde_json::to_string(&out).map_err(|e| PlatariumError::State(e.to_string()))?)
}

pub fn state_validate_tx_json(path: &Path, tx_json: &str) -> Result<String> {
    let state = load_state_file(path)?;
    let tx = Transaction::from_gateway_json(tx_json)?;
    match ExecutionLogic::validate_transaction(&tx)
        .and_then(|_| ExecutionLogic::check_transaction_applicability(&state, &tx))
    {
        Ok(()) => Ok(r#"{"valid":true}"#.to_string()),
        Err(e) => Ok(format!(
            r#"{{"valid":false,"error":{}}}"#,
            serde_json::to_string(&e.to_string())
                .map_err(|je| PlatariumError::State(je.to_string()))?
        )),
    }
}

/// Start a block on the state file: advance the clock and close due deals.
pub fn state_begin_block_json(path: &Path, timestamp: u64) -> Result<String> {
    state_begin_block_seeded_json(path, timestamp, [0u8; 32])
}

/// Like [`state_begin_block_json`], with the block's entropy.
pub fn state_begin_block_seeded_json(path: &Path, timestamp: u64, seed: [u8; 32]) -> Result<String> {
    with_state_file_mut(path, |state| {
        let touched = state.begin_block_seeded(timestamp, seed)?;
        let root = state.create_snapshot().compute_state_root();
        Ok(serde_json::json!({
            "ok": true,
            "timestamp": timestamp,
            "closed_touched": touched,
            "state_root": root,
        }))
    })
    .map(|v| serde_json::to_string(&v).unwrap())
}

pub fn state_apply_tx_json(path: &Path, tx_json: &str) -> Result<String> {
    with_state_file_mut(path, |state| {
        let tx = Transaction::from_gateway_json(tx_json)?;
        ExecutionLogic::execute_transaction(state, &tx, ExecutionContext::Production)?;
        let root = state.create_snapshot().compute_state_root();
        Ok(serde_json::json!({
            "ok": true,
            "hash": tx.hash,
            "state_root": root,
        }))
    })
    .map(|v| serde_json::to_string(&v).unwrap())
}

pub fn state_credit_json(path: &Path, address: &str, plp: u128, uplp: u128, testnet: bool) -> Result<String> {
    // C4: server-side gate — client `--testnet` alone is not enough.
    if !crate::core::rpc_security::server_testnet_enabled() {
        return Err(PlatariumError::State(
            "state-credit denied: set PLATARIUM_CORE_TESTNET=1 (or PLATARIUM_TESTNET=1) on the Core process"
                .into(),
        ));
    }
    if !testnet {
        return Err(PlatariumError::State(
            "state-credit requires --testnet flag".into(),
        ));
    }
    with_state_file_mut(path, |state| {
        let addr = address.to_string();
        if plp > 0 {
            let current = state.get_balance(&addr);
            state.set_balance(&addr, current.saturating_add(plp));
        }
        if uplp > 0 {
            let current = state.get_uplp_balance(&addr);
            state.set_uplp_balance(&addr, current.saturating_add(uplp));
        }
        let root = state.create_snapshot().compute_state_root();
        Ok(serde_json::json!({
            "ok": true,
            "state_root": root,
            "treasury": TREASURY_ADDRESS,
        }))
    })
    .map(|v| serde_json::to_string(&v).unwrap())
}

/// Credit an accumulate-only token (Token:XP). Same testnet gates as `state_credit`.
/// Cannot be used to mint transferable tokens or PLP.
pub fn state_credit_token_json(
    path: &Path,
    address: &str,
    asset: &str,
    amount: u128,
    testnet: bool,
) -> Result<String> {
    if !crate::core::rpc_security::server_testnet_enabled() {
        return Err(PlatariumError::State(
            "state-credit-token denied: set PLATARIUM_CORE_TESTNET=1 (or PLATARIUM_TESTNET=1) on the Core process"
                .into(),
        ));
    }
    if !testnet {
        return Err(PlatariumError::State(
            "state-credit-token requires --testnet flag".into(),
        ));
    }
    if amount == 0 {
        return Err(PlatariumError::State("state-credit-token amount must be > 0".into()));
    }
    let asset_enum = parse_asset(asset)?;
    if !asset_enum.is_non_transferable() {
        return Err(PlatariumError::State(format!(
            "state-credit-token only mints accumulate-only assets (Token:XP), not {}",
            asset_enum.as_canonical()
        )));
    }
    with_state_file_mut(path, |state| {
        let addr = address.to_string();
        state.credit_asset(&addr, &asset_enum, amount);
        let balance = state.get_asset_balance(&addr, &asset_enum);
        let root = state.create_snapshot().compute_state_root();
        Ok(serde_json::json!({
            "ok": true,
            "state_root": root,
            "address": address,
            "asset": asset_enum.as_canonical(),
            "balance": balance.to_string(),
        }))
    })
    .map(|v| serde_json::to_string(&v).unwrap())
}

pub fn state_root_json(path: &Path) -> Result<String> {
    let state = load_state_file(path)?;
    let root = state.create_snapshot().compute_state_root();
    Ok(serde_json::to_string(&serde_json::json!({ "state_root": root }))
        .map_err(|e| PlatariumError::State(e.to_string()))?)
}

fn parse_asset(asset: &str) -> Result<Asset> {
    if asset == "PLP" || asset.is_empty() {
        Ok(Asset::PLP)
    } else if asset.starts_with("Token:") {
        Ok(Asset::Token(asset["Token:".len()..].to_string()))
    } else {
        Ok(Asset::Token(asset.to_string()))
    }
}
