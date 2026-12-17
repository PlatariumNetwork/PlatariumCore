//! Canonical transaction format for the Platarium Network.
//!
//! **Multi-asset:** Amount is in minimal units of the chosen `asset` (PLP or token); the asset does not affect fee. Fee is always in μPLP (1 PLP = 1_000_000 μPLP). Transactions with non-μPLP fee or zero fee are rejected.
//!
//! **Determinism:** Hash is computed deterministically (e.g. set elements sorted before hashing); no randomness or system time. Same transaction data yields the same hash.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use crate::error::Result;
use crate::core::asset::Asset;
use crate::signature::{hash_message, verify_signature};
use thiserror::Error;
use crate::PlatariumError;

/// Minimum transaction fee in μPLP. Fee currency is fixed to μPLP and is not configurable.
pub const MIN_FEE_UPLP: u128 = 1;

/// Errors produced by transaction validation.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum TransactionValidationError {
    #[error("Invalid signature: {0}")]
    InvalidSignature(String),

    #[error("Invalid amount: amount must be greater than 0")]
    InvalidAmount,

    #[error("Invalid fee: fee must be in μPLP and at least {0}, got {1}")]
    InvalidFee(u128, u128),

    #[error("Hash mismatch: expected {0}, got {1}")]
    HashMismatch(String, String),

    #[error("Missing pub_main: sender public key is required")]
    MissingPubMain,

    #[error("Missing pub_derived: dual-signature public key is required")]
    MissingPubDerived,

    #[error("pub_derived must differ from pub_main")]
    DuplicatePubKeys,

    #[error("from address is not bound to pub_main")]
    FromPubkeyMismatch,
}

/// Strip optional `Px` / `px` / `PX` prefix and lowercase hex for address↔pubkey comparison.
pub fn address_pubkey_hex(addr_or_pubkey: &str) -> String {
    let t = addr_or_pubkey.trim();
    let hex = if t.len() >= 2 && t.as_bytes()[..2].eq_ignore_ascii_case(b"Px") {
        &t[2..]
    } else {
        t
    };
    hex.to_ascii_lowercase()
}

/// True when `from` (Px… or bare hex) matches `pub_main` hex.
pub fn pubkey_binds_to_from(from: &str, pub_main: &str) -> bool {
    let a = address_pubkey_hex(from);
    let b = address_pubkey_hex(pub_main);
    !a.is_empty() && a == b
}

/// Result type for transaction validation.
pub type ValidationResult = std::result::Result<(), TransactionValidationError>;

/// Canonical transaction structure (single source of truth for the network format).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Transaction {
    /// Transaction hash (computed from transaction data)
    pub hash: String,

    /// Sender address
    pub from: String,

    /// Receiver address
    pub to: String,

    /// Asset being transferred (PLP or Token). Does not affect fee.
    pub asset: Asset,

    /// Amount to transfer, in minimal units of `asset`.
    pub amount: u128,

    /// Fee, always in μPLP. Fee currency is fixed to μPLP and is not configurable.
    pub fee_uplp: u128,

    /// Nonce to prevent replay attacks
    pub nonce: u64,

    /// Set of addresses that this transaction reads from
    pub reads: HashSet<String>,

    /// Set of addresses that this transaction writes to
    pub writes: HashSet<String>,

    /// Main signature (from main private key)
    pub sig_main: String,

    /// Derived signature (from HKDF-derived key)
    pub sig_derived: String,

    /// Main public key hex (defaults to `from` when absent)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pub_main: Option<String>,

    /// HKDF-derived public key hex (required for dual-signature verification when present)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pub_derived: Option<String>,

    /// Optional tx kind: omit/`transfer` = normal transfer; `escrow_lock` / `escrow_settle` / …
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_kind: Option<String>,

    /// Escrow id (opaque). Also accepted as `request_id_hash` for legacy contact txs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id_hash: Option<String>,

    /// Alias for escrow id in newer payloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escrow_id: Option<String>,

    /// Application purpose (e.g. "contact").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,

    /// Escrow expiry (unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,

    /// Settle outcome: 0=accepted, 1=timeout, 2=rejected (legacy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle_outcome: Option<u8>,

    /// Settle outcome key for rules engine (`accept`, `timeout`, `reject`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle_outcome_key: Option<String>,

    /// Recipient payee on accepted settle (financial only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle_payee: Option<String>,

    /// Node operator wallet receiving messaging revenue share.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle_node: Option<String>,
}

impl Transaction {
    /// Constructs a new transaction and computes its hash.
    pub fn new(
        from: String,
        to: String,
        asset: Asset,
        amount: u128,
        fee_uplp: u128,
        nonce: u64,
        reads: HashSet<String>,
        writes: HashSet<String>,
        sig_main: String,
        sig_derived: String,
    ) -> Result<Self> {
        let mut tx = Self {
            hash: String::new(),
            from,
            to,
            asset,
            amount,
            fee_uplp,
            nonce,
            reads,
            writes,
            sig_main,
            sig_derived,
            pub_main: None,
            pub_derived: None,
            tx_kind: None,
            request_id_hash: None,
            escrow_id: None,
            purpose: None,
            expires_at: None,
            settle_outcome: None,
            settle_outcome_key: None,
            settle_payee: None,
            settle_node: None,
        };
        tx.hash = tx.compute_hash()?;
        Ok(tx)
    }

    fn hash_data(&self) -> (Vec<String>, Vec<String>) {
        let mut reads_vec: Vec<String> = self.reads.iter().cloned().collect();
        reads_vec.sort();
        let mut writes_vec: Vec<String> = self.writes.iter().cloned().collect();
        writes_vec.sort();
        (reads_vec, writes_vec)
    }

    /// True when a kind string is escrow-related (canonical, legacy, or unknown).
    /// Used to refuse transfer fallthrough for any escrow-like label (R2-C2).
    pub fn is_escrow_like_kind(kind: &str) -> bool {
        kind.to_ascii_lowercase().contains("escrow")
    }

    fn is_escrow_kind(&self) -> bool {
        match self.tx_kind.as_deref() {
            Some(k) if Self::is_escrow_like_kind(k) => true,
            _ => false,
        }
    }

    /// Canonical tx kind — maps legacy `contact_escrow_*` strings onto escrow handlers.
    pub fn effective_tx_kind(&self) -> Option<&str> {
        use crate::modules::escrow::types::{
            TX_KIND_ESCROW_CANCEL, TX_KIND_ESCROW_LOCK, TX_KIND_ESCROW_REFUND, TX_KIND_ESCROW_SETTLE,
        };
        match self.tx_kind.as_deref() {
            Some("contact_escrow_lock") => Some(TX_KIND_ESCROW_LOCK),
            Some("contact_escrow_settle") => Some(TX_KIND_ESCROW_SETTLE),
            Some("contact_escrow_refund") => Some(TX_KIND_ESCROW_REFUND),
            Some("contact_escrow_cancel") => Some(TX_KIND_ESCROW_CANCEL),
            Some(k) => Some(k),
            None => None,
        }
    }

    /// Lock-time conditions carried in `writes` as `cond:<json>` entries. Part of the
    /// signed payload because `writes` is hashed. Malformed entries are an error, never ignored.
    pub fn lock_conditions(
        &self,
    ) -> std::result::Result<Vec<crate::modules::escrow::conditions::Condition>, String> {
        crate::modules::escrow::conditions::parse_conditions(self.writes.iter())
            .map_err(|e| e.to_string())
    }

    /// Terms text carried in `writes` as one `terms:<text>` entry (signed with the tx).
    /// A lock binds its hash to the deal; a complaint or appeal must repeat the same text.
    /// More than one entry is ambiguous and rejected.
    pub fn deal_terms(&self) -> std::result::Result<Option<Vec<u8>>, String> {
        let mut found: Option<Vec<u8>> = None;
        for w in &self.writes {
            if let Some(text) = w.strip_prefix("terms:") {
                if found.is_some() {
                    return Err("more than one terms entry".into());
                }
                found = Some(text.as_bytes().to_vec());
            }
        }
        Ok(found)
    }

    /// Signed volunteer votes carried in `writes` (`vote:<stage>:<address>:<verdict>:<sig>`).
    /// They ride in the signed payload; nobody who carries the tx can add or change one.
    pub fn deal_votes(
        &self,
    ) -> std::result::Result<Vec<crate::modules::escrow::verdict::SignedVote>, String> {
        crate::modules::escrow::verdict::parse_votes(self.writes.iter()).map_err(|e| e.to_string())
    }

    /// Escrow id from `escrow_id` or legacy `request_id_hash`.
    pub fn escrow_id(&self) -> Option<&str> {
        self.escrow_id
            .as_deref()
            .or(self.request_id_hash.as_deref())
            .filter(|s| !s.is_empty())
    }

    /// Rules outcome key for settle.
    ///
    /// R2-M4: fail-closed — settle kinds must supply `settle_outcome_key` or a known
    /// `settle_outcome` code. Missing values no longer default to `"accept"`.
    pub fn settle_outcome_key(&self) -> std::result::Result<String, String> {
        if let Some(k) = self
            .settle_outcome_key
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            return Ok(k.to_string());
        }
        match self.settle_outcome {
            Some(0) => Ok("accept".into()),
            Some(1) => Ok("timeout".into()),
            Some(2) => Ok("reject".into()),
            Some(n) => Err(format!("unknown settle_outcome code: {n}")),
            None => Err(
                "settle requires explicit settle_outcome_key or settle_outcome".into(),
            ),
        }
    }
    
    /// Computes the transaction hash. Same transaction data -> same hash. No randomness or system time.
    pub fn compute_hash(&self) -> Result<String> {
        #[derive(Serialize)]
        struct TransactionHashData {
            from: String,
            to: String,
            asset: String,
            amount: u128,
            fee_uplp: u128,
            nonce: u64,
            reads: Vec<String>,
            writes: Vec<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            tx_kind: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            request_id_hash: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            escrow_id: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            purpose: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            expires_at: Option<u64>,
            #[serde(skip_serializing_if = "Option::is_none")]
            settle_outcome: Option<u8>,
            #[serde(skip_serializing_if = "Option::is_none")]
            settle_outcome_key: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            settle_payee: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            settle_node: Option<String>,
        }
        let (reads_vec, writes_vec) = self.hash_data();
        let hash_data = TransactionHashData {
            from: self.from.clone(),
            to: self.to.clone(),
            asset: self.asset.as_canonical(),
            amount: self.amount,
            fee_uplp: self.fee_uplp,
            nonce: self.nonce,
            reads: reads_vec,
            writes: writes_vec,
            tx_kind: self.tx_kind.clone(),
            request_id_hash: self.request_id_hash.clone(),
            escrow_id: self.escrow_id.clone(),
            purpose: self.purpose.clone(),
            expires_at: self.expires_at,
            settle_outcome: self.settle_outcome,
            settle_outcome_key: self.settle_outcome_key.clone(),
            settle_payee: self.settle_payee.clone(),
            settle_node: self.settle_node.clone(),
        };
        let hash_bytes = hash_message(&hash_data)?;
        Ok(hex::encode(hash_bytes))
    }
    
    /// Verifies both signatures (main and derived)
    pub fn verify_signatures(&self) -> Result<bool> {
        #[derive(Serialize)]
        struct TransactionHashData {
            from: String,
            to: String,
            asset: String,
            amount: u128,
            fee_uplp: u128,
            nonce: u64,
            reads: Vec<String>,
            writes: Vec<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            tx_kind: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            request_id_hash: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            escrow_id: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            purpose: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            expires_at: Option<u64>,
            #[serde(skip_serializing_if = "Option::is_none")]
            settle_outcome: Option<u8>,
            #[serde(skip_serializing_if = "Option::is_none")]
            settle_outcome_key: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            settle_payee: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            settle_node: Option<String>,
        }
        let (reads_vec, writes_vec) = self.hash_data();
        let message = TransactionHashData {
            from: self.from.clone(),
            to: self.to.clone(),
            asset: self.asset.as_canonical(),
            amount: self.amount,
            fee_uplp: self.fee_uplp,
            nonce: self.nonce,
            reads: reads_vec,
            writes: writes_vec,
            tx_kind: self.tx_kind.clone(),
            request_id_hash: self.request_id_hash.clone(),
            escrow_id: self.escrow_id.clone(),
            purpose: self.purpose.clone(),
            expires_at: self.expires_at,
            settle_outcome: self.settle_outcome,
            settle_outcome_key: self.settle_outcome_key.clone(),
            settle_payee: self.settle_payee.clone(),
            settle_node: self.settle_node.clone(),
        };
        let pub_main = self.pub_main.as_deref().ok_or_else(|| {
            PlatariumError::Validation("missing pub_main for signature verification".into())
        })?;
        let pub_derived = self.pub_derived.as_deref().ok_or_else(|| {
            PlatariumError::Validation("missing pub_derived for signature verification".into())
        })?;
        let main_verified = verify_signature(&message, &self.sig_main, pub_main)?;
        if !main_verified {
            return Ok(false);
        }
        let derived_verified = verify_signature(&message, &self.sig_derived, pub_derived)?;
        Ok(main_verified && derived_verified)
    }
    
    /// Validates the transaction hash matches computed hash
    pub fn validate_hash(&self) -> Result<bool> {
        Ok(self.hash == self.compute_hash()?)
    }

    /// Validates basic transaction properties (no state access).
    /// Amount > 0; fee in μPLP, fee >= MIN_FEE_UPLP (fee = 0 forbidden); signatures;
    /// `from` bound to `pub_main`; dual keys distinct; hash matches payload.
    /// Fee currency is fixed to μPLP and is not configurable.
    pub fn validate_basic(&self) -> ValidationResult {
        if self.amount == 0 {
            return Err(TransactionValidationError::InvalidAmount);
        }
        if self.fee_uplp < MIN_FEE_UPLP {
            return Err(TransactionValidationError::InvalidFee(
                MIN_FEE_UPLP,
                self.fee_uplp,
            ));
        }
        let pub_main = self
            .pub_main
            .as_deref()
            .ok_or(TransactionValidationError::MissingPubMain)?;
        let pub_derived = self
            .pub_derived
            .as_deref()
            .ok_or(TransactionValidationError::MissingPubDerived)?;
        if address_pubkey_hex(pub_main) == address_pubkey_hex(pub_derived) {
            return Err(TransactionValidationError::DuplicatePubKeys);
        }
        if !pubkey_binds_to_from(&self.from, pub_main) {
            return Err(TransactionValidationError::FromPubkeyMismatch);
        }
        match self.validate_hash() {
            Ok(true) => {}
            Ok(false) => {
                let expected = self.compute_hash().unwrap_or_default();
                return Err(TransactionValidationError::HashMismatch(
                    expected,
                    self.hash.clone(),
                ));
            }
            Err(e) => {
                return Err(TransactionValidationError::InvalidSignature(e.to_string()));
            }
        }
        match self.verify_signatures() {
            Ok(true) => {}
            Ok(false) => {
                return Err(TransactionValidationError::InvalidSignature(
                    "One or both signatures are invalid".to_string(),
                ));
            }
            Err(e) => {
                return Err(TransactionValidationError::InvalidSignature(
                    format!("Signature verification error: {}", e),
                ));
            }
        }
        Ok(())
    }

    /// Parse transaction from Gateway JSON. Asset may be string "PLP" or "Token:XXX".
    /// Amount and fee_uplp may be number or string (u64/u128).
    pub fn from_gateway_json(json_str: &str) -> std::result::Result<Self, PlatariumError> {
        let v: serde_json::Value = serde_json::from_str(json_str)
            .map_err(|e| PlatariumError::Signature(format!("invalid tx JSON: {}", e)))?;
        let hash = v["hash"].as_str().ok_or_else(|| PlatariumError::Signature("missing hash".into()))?.to_string();
        let from = v["from"].as_str().ok_or_else(|| PlatariumError::Signature("missing from".into()))?.to_string();
        let to = v["to"].as_str().ok_or_else(|| PlatariumError::Signature("missing to".into()))?.to_string();
        let asset_str = v["asset"].as_str().unwrap_or("PLP");
        let asset = if asset_str == "PLP" {
            Asset::PLP
        } else if asset_str.starts_with("Token:") {
            Asset::Token(asset_str["Token:".len()..].to_string())
        } else {
            Asset::Token(asset_str.to_string())
        };
        let amount = parse_u128_json(&v["amount"]).map_err(|e| {
            PlatariumError::Signature(format!(
                "invalid amount: {}. Amount must be integer μPLP (1 PLP = 1_000_000 μPLP). Example: 0.001 PLP → amount 1000. Convert before signing — Core will not rewrite a signed amount.",
                e
            ))
        })?;
        let fee_uplp = parse_u128_json(&v["fee_uplp"]).map_err(|e| {
            PlatariumError::Signature(format!(
                "invalid fee_uplp: {}. Fee must be integer μPLP (>= 1).",
                e
            ))
        })?;
        let nonce = v["nonce"].as_u64().ok_or_else(|| PlatariumError::Signature("missing or invalid nonce".into()))?;
        let reads: HashSet<String> = v["reads"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let writes: HashSet<String> = v["writes"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let sig_main = v["sig_main"].as_str().ok_or_else(|| PlatariumError::Signature("missing sig_main".into()))?.to_string();
        let sig_derived = v["sig_derived"].as_str().ok_or_else(|| PlatariumError::Signature("missing sig_derived".into()))?.to_string();
        let pub_main = v
            .get("pub_main")
            .and_then(|x| x.as_str())
            .map(String::from);
        let pub_derived = v
            .get("pub_derived")
            .and_then(|x| x.as_str())
            .map(String::from);
        let tx_kind = v
            .get("tx_kind")
            .and_then(|x| x.as_str())
            .map(String::from);
        let request_id_hash = v
            .get("request_id_hash")
            .or_else(|| v.get("escrowId"))
            .and_then(|x| x.as_str())
            .map(String::from);
        let escrow_id = v
            .get("escrow_id")
            .or_else(|| v.get("escrowId"))
            .and_then(|x| x.as_str())
            .map(String::from)
            .or_else(|| request_id_hash.clone());
        let purpose = v
            .get("purpose")
            .and_then(|x| x.as_str())
            .map(String::from);
        let expires_at = v.get("expires_at").and_then(|x| {
            x.as_u64().or_else(|| x.as_str().and_then(|s| s.parse().ok()))
        });
        let settle_outcome = v.get("settle_outcome").and_then(|x| {
            x.as_u64()
                .map(|n| n as u8)
                .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
        });
        let settle_outcome_key = v
            .get("settle_outcome_key")
            .and_then(|x| x.as_str())
            .map(String::from);
        let settle_payee = v
            .get("settle_payee")
            .and_then(|x| x.as_str())
            .map(String::from);
        let settle_node = v
            .get("settle_node")
            .and_then(|x| x.as_str())
            .map(String::from);
        Ok(Self {
            hash,
            from,
            to,
            asset,
            amount,
            fee_uplp,
            nonce,
            reads,
            writes,
            sig_main,
            sig_derived,
            pub_main,
            pub_derived,
            tx_kind,
            request_id_hash,
            escrow_id,
            purpose,
            expires_at,
            settle_outcome,
            settle_outcome_key,
            settle_payee,
            settle_node,
        })
    }

    /// Returns true when this transaction is a contact escrow lock or settle.
    pub fn is_contact_escrow(&self) -> bool {
        self.is_escrow_kind()
    }

    /// Alias for generic escrow detection.
    pub fn is_escrow(&self) -> bool {
        self.is_escrow_kind()
    }
}

fn parse_u128_json(v: &serde_json::Value) -> std::result::Result<u128, String> {
    if v.is_null() {
        return Err("missing value".into());
    }
    if let Some(n) = v.as_u64() {
        return Ok(n as u128);
    }
    // Whole numbers encoded as f64 (e.g. 100.0) — accept only exact integers.
    if let Some(f) = v.as_f64() {
        if f.fract() == 0.0 && f > 0.0 && f <= u64::MAX as f64 {
            return Ok(f as u64 as u128);
        }
        return Err(format!(
            "got decimal/float {f} (not allowed). Use integer μPLP; 0.001 PLP = 1000"
        ));
    }
    if let Some(s) = v.as_str() {
        let t = s.trim();
        if t.contains('.') || t.contains('e') || t.contains('E') {
            return Err(format!(
                "got decimal string {t:?} (not allowed). Use integer μPLP; 0.001 PLP = 1000"
            ));
        }
        return t
            .parse::<u128>()
            .map_err(|_| format!("cannot parse {t:?} as u128"));
    }
    Err(format!("unsupported JSON type for integer amount: {v}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::asset::Asset;

    #[test]
    fn test_transaction_creation() {
        let reads = HashSet::from(["addr1".to_string(), "addr2".to_string()]);
        let writes = HashSet::from(["addr3".to_string()]);
        let tx = Transaction::new(
            "sender_addr".to_string(),
            "receiver_addr".to_string(),
            Asset::PLP,
            100,
            1,
            0,
            reads,
            writes,
            "sig_main".to_string(),
            "sig_derived".to_string(),
        );
        assert!(tx.is_ok());
        let tx = tx.unwrap();
        assert!(!tx.hash.is_empty());
    }

    #[test]
    fn test_hash_computation() {
        let tx = Transaction::new(
            "sender".to_string(),
            "receiver".to_string(),
            Asset::PLP,
            100,
            1,
            0,
            HashSet::new(),
            HashSet::new(),
            "sig1".to_string(),
            "sig2".to_string(),
        )
        .unwrap();
        let hash1 = tx.compute_hash().unwrap();
        let hash2 = tx.compute_hash().unwrap();
        assert_eq!(hash1, hash2);
        assert_eq!(tx.hash, hash1);
    }

    #[test]
    fn test_hash_determinism() {
        let reads1 = HashSet::from(["a".to_string(), "b".to_string()]);
        let reads2 = HashSet::from(["b".to_string(), "a".to_string()]);
        let tx1 = Transaction::new(
            "sender".to_string(),
            "receiver".to_string(),
            Asset::PLP,
            100,
            1,
            0,
            reads1,
            HashSet::new(),
            "sig1".to_string(),
            "sig2".to_string(),
        )
        .unwrap();
        let tx2 = Transaction::new(
            "sender".to_string(),
            "receiver".to_string(),
            Asset::PLP,
            100,
            1,
            0,
            reads2,
            HashSet::new(),
            "sig1".to_string(),
            "sig2".to_string(),
        )
        .unwrap();
        assert_eq!(tx1.hash, tx2.hash);
    }

    #[test]
    fn test_validate_basic_valid() {
        let tx = Transaction::new(
            "sender".to_string(),
            "receiver".to_string(),
            Asset::PLP,
            100,
            1,
            0,
            HashSet::new(),
            HashSet::new(),
            "sig_main".to_string(),
            "sig_derived".to_string(),
        )
        .unwrap();
        let result = tx.validate_basic();
        assert!(result.is_err());
        if let Err(TransactionValidationError::MissingPubMain) = result {
        } else {
            panic!("Expected MissingPubMain error, got: {:?}", result);
        }
    }

    #[test]
    fn test_validate_basic_invalid_amount_zero() {
        let tx = Transaction::new(
            "sender".to_string(),
            "receiver".to_string(),
            Asset::PLP,
            0,
            1,
            0,
            HashSet::new(),
            HashSet::new(),
            "sig_main".to_string(),
            "sig_derived".to_string(),
        )
        .unwrap();
        let result = tx.validate_basic();
        assert!(result.is_err());
        if let Err(TransactionValidationError::InvalidAmount) = result {
        } else {
            panic!("Expected InvalidAmount error, got: {:?}", result);
        }
    }

    #[test]
    fn test_validate_basic_invalid_fee_too_low() {
        let tx = Transaction::new(
            "sender".to_string(),
            "receiver".to_string(),
            Asset::PLP,
            100,
            0,
            0,
            HashSet::new(),
            HashSet::new(),
            "sig_main".to_string(),
            "sig_derived".to_string(),
        )
        .unwrap();
        let result = tx.validate_basic();
        assert!(result.is_err());
        if let Err(TransactionValidationError::InvalidFee(_, _)) = result {
        } else {
            panic!("Expected InvalidFee error, got: {:?}", result);
        }
    }

    #[test]
    fn test_validate_basic_valid_fee_at_minimum() {
        let tx = Transaction::new(
            "sender".to_string(),
            "receiver".to_string(),
            Asset::PLP,
            100,
            MIN_FEE_UPLP,
            0,
            HashSet::new(),
            HashSet::new(),
            "sig_main".to_string(),
            "sig_derived".to_string(),
        )
        .unwrap();
        let result = tx.validate_basic();
        assert!(result.is_err());
        if let Err(TransactionValidationError::MissingPubMain) = result {
        } else {
            panic!("Expected MissingPubMain (fee validation should have passed), got: {:?}", result);
        }
    }

    #[test]
    fn test_pubkey_binds_to_from_px_prefix() {
        assert!(pubkey_binds_to_from(
            "Pxaabbcc",
            "aabbcc"
        ));
        assert!(pubkey_binds_to_from("aabbcc", "PxAaBbCc"));
        assert!(!pubkey_binds_to_from("Pxvictim", "attacker"));
    }

    #[test]
    fn test_validate_basic_rejects_from_pubkey_mismatch() {
        use crate::generate_mnemonic;
        use crate::signer::sign_with_both_keys;
        use crate::signature::normalize_signature_hex;
        use crate::KeyGenerator;
        use serde::Serialize;

        #[derive(Serialize)]
        struct TxHashData {
            from: String,
            to: String,
            asset: String,
            amount: u128,
            fee_uplp: u128,
            nonce: u64,
            reads: Vec<String>,
            writes: Vec<String>,
        }

        let (mnemonic, alpha) = generate_mnemonic().unwrap();
        let real_from = crate::signer::signing_address_from_mnemonic(&mnemonic, &alpha).unwrap();
        let victim = "Px000000000000000000000000000000000000000000000000000000000000000001";
        let to = "PxBob0000000000000000000000000000000000000000000000000000000000001";
        let message = TxHashData {
            from: victim.to_string(),
            to: to.to_string(),
            asset: Asset::PLP.as_canonical(),
            amount: 100,
            fee_uplp: 1,
            nonce: 0,
            reads: vec![],
            writes: vec![],
        };
        let sig = sign_with_both_keys(&message, &mnemonic, &alpha).unwrap();
        let tx = Transaction {
            hash: sig.hash.clone(),
            from: victim.to_string(),
            to: to.to_string(),
            asset: Asset::PLP,
            amount: 100,
            fee_uplp: 1,
            nonce: 0,
            reads: HashSet::new(),
            writes: HashSet::new(),
            sig_main: normalize_signature_hex(&sig.signatures[0].signature_compact),
            sig_derived: normalize_signature_hex(&sig.signatures[1].signature_compact),
            pub_main: Some(sig.signatures[0].pub_key.clone()),
            pub_derived: Some(sig.signatures[1].pub_key.clone()),
            tx_kind: None,
            request_id_hash: None,
            settle_outcome: None,
            settle_outcome_key: None,
            escrow_id: None,
            purpose: None,
            expires_at: None,
            settle_payee: None,
            settle_node: None,
        };
        assert_ne!(address_pubkey_hex(&real_from), address_pubkey_hex(victim));
        let err = tx.validate_basic().expect_err("must reject stolen from");
        assert_eq!(err, TransactionValidationError::FromPubkeyMismatch);
    }

    #[test]
    fn test_validate_basic_rejects_hash_mismatch() {
        use crate::generate_mnemonic;
        use crate::signer::sign_with_both_keys;
        use crate::signature::normalize_signature_hex;
        use crate::KeyGenerator;
        use serde::Serialize;

        #[derive(Serialize)]
        struct TxHashData {
            from: String,
            to: String,
            asset: String,
            amount: u128,
            fee_uplp: u128,
            nonce: u64,
            reads: Vec<String>,
            writes: Vec<String>,
        }

        let (mnemonic, alpha) = generate_mnemonic().unwrap();
        let from = crate::signer::signing_address_from_mnemonic(&mnemonic, &alpha).unwrap();
        let to = "PxBob0000000000000000000000000000000000000000000000000000000000001";
        let message = TxHashData {
            from: from.clone(),
            to: to.to_string(),
            asset: Asset::PLP.as_canonical(),
            amount: 100,
            fee_uplp: 1,
            nonce: 0,
            reads: vec![],
            writes: vec![],
        };
        let sig = sign_with_both_keys(&message, &mnemonic, &alpha).unwrap();
        let mut tx = Transaction {
            hash: sig.hash.clone(),
            from: from.clone(),
            to: to.to_string(),
            asset: Asset::PLP,
            amount: 100,
            fee_uplp: 1,
            nonce: 0,
            reads: HashSet::new(),
            writes: HashSet::new(),
            sig_main: normalize_signature_hex(&sig.signatures[0].signature_compact),
            sig_derived: normalize_signature_hex(&sig.signatures[1].signature_compact),
            pub_main: Some(sig.signatures[0].pub_key.clone()),
            pub_derived: Some(sig.signatures[1].pub_key.clone()),
            tx_kind: None,
            request_id_hash: None,
            settle_outcome: None,
            settle_outcome_key: None,
            escrow_id: None,
            purpose: None,
            expires_at: None,
            settle_payee: None,
            settle_node: None,
        };
        assert!(tx.validate_basic().is_ok());
        tx.hash = "deadbeef".into();
        assert!(matches!(
            tx.validate_basic(),
            Err(TransactionValidationError::HashMismatch(_, _))
        ));
    }

    #[test]
    fn test_validate_basic_rejects_duplicate_pubkeys() {
        let tx = Transaction {
            hash: "h".into(),
            from: "Pxaa".into(),
            to: "Pxbb".into(),
            asset: Asset::PLP,
            amount: 1,
            fee_uplp: 1,
            nonce: 0,
            reads: HashSet::new(),
            writes: HashSet::new(),
            sig_main: "00".into(),
            sig_derived: "11".into(),
            pub_main: Some("aa".into()),
            pub_derived: Some("aa".into()),
            tx_kind: None,
            request_id_hash: None,
            settle_outcome: None,
            settle_outcome_key: None,
            escrow_id: None,
            purpose: None,
            expires_at: None,
            settle_payee: None,
            settle_node: None,
        };
        assert_eq!(
            tx.validate_basic().unwrap_err(),
            TransactionValidationError::DuplicatePubKeys
        );
    }

    #[test]
    fn test_transaction_with_token_asset() {
        let tx = Transaction::new(
            "from".to_string(),
            "to".to_string(),
            Asset::Token("USDT".to_string()),
            1_000_000,
            1,
            0,
            HashSet::new(),
            HashSet::new(),
            "s1".to_string(),
            "s2".to_string(),
        )
        .unwrap();
        assert_eq!(tx.asset.as_canonical(), "Token:USDT");
        assert_eq!(tx.amount, 1_000_000);
        assert_eq!(tx.fee_uplp, 1);
    }

    #[test]
    fn test_escrow_lock_sign_verify_roundtrip() {
        use crate::core::core_rpc::dispatch_rpc;
        use crate::mnemonic::generate_mnemonic;
        use serde_json::json;

        let (mnemonic, alphanumeric) = generate_mnemonic().unwrap();
        let keys = dispatch_rpc(
            "generate_keys",
            &json!({
                "mnemonic": mnemonic,
                "alphanumeric": alphanumeric,
                "seed_index": 0,
            }),
        )
        .unwrap();
        let keys_v: serde_json::Value = serde_json::from_str(&keys).unwrap();
        let from = keys_v["publicKey"].as_str().unwrap().to_string();
        let to = "PxBobEscrowRoundtrip000000000000000000000000000000000000000001".to_string();
        let signed = dispatch_rpc(
            "sign_transaction",
            &json!({
                "from": from,
                "to": to,
                "asset": "PLP",
                "amount": 1000u64,
                "fee_uplp": 1u64,
                "nonce": 0u64,
                "reads": "[]",
                "writes": format!("[\"{}\",\"{}\"]", from, to),
                "mnemonic": mnemonic,
                "alphanumeric": alphanumeric,
                "tx_kind": "escrow_lock",
                "escrow_id": "eid-roundtrip-1",
                "purpose": "contact",
                "expires_at": 1893456000u64,
                "settle_payee": to,
            }),
        )
        .unwrap();
        let tx = Transaction::from_gateway_json(&signed).unwrap();
        assert_eq!(tx.tx_kind.as_deref(), Some("escrow_lock"));
        assert_eq!(tx.escrow_id.as_deref(), Some("eid-roundtrip-1"));
        assert!(tx.verify_signatures().unwrap());
        assert!(tx.validate_basic().is_ok());

        // Injecting escrow fields onto a plain transfer signature must fail (user-facing bug).
        let plain = dispatch_rpc(
            "sign_transaction",
            &json!({
                "from": from,
                "to": to,
                "asset": "PLP",
                "amount": 1000u64,
                "fee_uplp": 1u64,
                "nonce": 0u64,
                "reads": "[]",
                "writes": format!("[\"{}\",\"{}\"]", from, to),
                "mnemonic": mnemonic,
                "alphanumeric": alphanumeric,
            }),
        )
        .unwrap();
        let mut inj: serde_json::Value = serde_json::from_str(&plain).unwrap();
        inj["tx_kind"] = json!("escrow_lock");
        inj["escrow_id"] = json!("eid-roundtrip-1");
        inj["request_id_hash"] = json!("eid-roundtrip-1");
        inj["purpose"] = json!("contact");
        let bad = Transaction::from_gateway_json(&inj.to_string()).unwrap();
        assert!(!bad.verify_signatures().unwrap());
    }

    #[test]
    fn r2_c2_effective_tx_kind_maps_legacy_contact_escrow() {
        use crate::modules::escrow::types::{TX_KIND_ESCROW_LOCK, TX_KIND_ESCROW_SETTLE};

        let mut lock = Transaction::new(
            "from".into(),
            "to".into(),
            Asset::PLP,
            1,
            1,
            0,
            HashSet::new(),
            HashSet::new(),
            "s1".into(),
            "s2".into(),
        )
        .unwrap();
        lock.tx_kind = Some("contact_escrow_lock".into());
        assert!(lock.is_escrow());
        assert_eq!(lock.effective_tx_kind(), Some(TX_KIND_ESCROW_LOCK));

        let mut settle = lock.clone();
        settle.tx_kind = Some("contact_escrow_settle".into());
        assert_eq!(settle.effective_tx_kind(), Some(TX_KIND_ESCROW_SETTLE));

        assert!(Transaction::is_escrow_like_kind("contact_escrow_lock"));
        assert!(Transaction::is_escrow_like_kind("Escrow_Weird"));
        assert!(!Transaction::is_escrow_like_kind("transfer"));
    }
}
