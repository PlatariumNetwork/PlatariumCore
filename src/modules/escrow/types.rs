//! Escrow types and status machine.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::conditions::Condition;
use super::rules::EscrowRules;

pub const TX_KIND_ESCROW_LOCK: &str = "escrow_lock";
pub const TX_KIND_ESCROW_SETTLE: &str = "escrow_settle";
pub const TX_KIND_ESCROW_REFUND: &str = "escrow_refund";
pub const TX_KIND_ESCROW_CANCEL: &str = "escrow_cancel";

/// Role placeholders resolved at settle time via address bindings.
pub const SENDER_ROLE: &str = "sender";
pub const RECEIVER_ROLE: &str = "receiver";
pub const NODE_ROLE: &str = "node";
pub const TREASURY_ROLE: &str = "treasury";
pub const BURN_ROLE: &str = "burn";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum EscrowStatus {
    Created = 0,
    Locked = 1,
    Released = 2,
    Refunded = 3,
    Expired = 4,
    Cancelled = 5,
}

impl EscrowStatus {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Created),
            1 => Some(Self::Locked),
            2 => Some(Self::Released),
            3 => Some(Self::Refunded),
            4 => Some(Self::Expired),
            5 => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Released | Self::Refunded | Self::Expired | Self::Cancelled
        )
    }
}

/// Universal escrow record (financial only — no social graph).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Escrow {
    pub escrow_id: String,
    pub creator: String,
    pub beneficiary: String,
    /// Node operator bound at lock time (C5 / R2-H5). Empty ⇒ legacy unset.
    #[serde(default)]
    pub node: String,
    pub amount: u128,
    /// Peaceful node fee captured at lock. 0 on contact and on older records.
    #[serde(default)]
    pub peaceful_fee: u128,
    /// Dispute fee reserved at lock. 0 on contact and on older records.
    #[serde(default)]
    pub reserved_fee: u128,
    /// Asset canonical string (e.g. "PLP").
    pub asset: String,
    /// Application purpose tag, e.g. "contact".
    pub purpose: String,
    pub status: EscrowStatus,
    pub rules: EscrowRules,
    /// Deterministic hash of rules (hex).
    pub rules_hash: String,
    /// Logical creation time (seconds); set by lock tx / protocol, not wall clock in Core tests.
    pub created_at: u64,
    pub expires_at: u64,
    pub lock_tx_hash: String,
    pub settle_tx_hash: String,
    /// Creator recorded that the conditions are fulfilled.
    #[serde(default)]
    pub creator_confirmed: bool,
    /// Beneficiary recorded that the conditions are fulfilled.
    #[serde(default)]
    pub beneficiary_confirmed: bool,
    /// Logical time when both parties confirmed or a first-instance verdict was recorded. 0 = none.
    #[serde(default)]
    pub pending_close_at: u64,
    /// `accept`, `dispute-fulfilled`, or `dispute-not-fulfilled`.
    #[serde(default)]
    pub pending_outcome: String,
    /// An appeal is on file; credits stay blocked.
    #[serde(default)]
    pub appealed: bool,
    /// Volunteer keys that revealed the standing first-instance word, lexicographic at pay time.
    #[serde(default)]
    pub volunteer_majority: Vec<String>,
    /// Exact terms bytes stored at lock. Hash does not trim or normalize.
    #[serde(default)]
    pub terms: Vec<u8>,
    /// SHA-256 of `terms`, lowercase hex.
    #[serde(default)]
    pub terms_hash: String,
    #[serde(default)]
    pub complained: bool,
    #[serde(default)]
    pub creator_cancelled: bool,
    #[serde(default)]
    pub beneficiary_cancelled: bool,
    /// Appeal fee taken from spendable, not from the lock.
    #[serde(default)]
    pub appeal_held: u128,
    /// First-instance panel with no word of three. Principal stays locked.
    #[serde(default)]
    pub panel_no_result: bool,
    /// 0x01 on both first and second first-instance panels.
    #[serde(default)]
    pub panel_instance: u8,
    /// 0x01 first panel, 0x02 redraw.
    #[serde(default)]
    pub panel_generation: u8,
    #[serde(default)]
    pub first_panel: Vec<String>,
    #[serde(default)]
    pub second_panel: Vec<String>,
    /// Locked, PendingRelease, PendingCancel, InDispute, PendingVerdict, InAppeal.
    #[serde(default)]
    pub phase: String,
    /// Block time at which the pending close or verdict window ends (opening time plus the hold).
    #[serde(default)]
    pub pending_deadline: u64,
    #[serde(default)]
    pub appeal_majority: Vec<String>,
    /// Extra terms bound at lock (for example a deducted commission). Empty on older deals.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
    /// SHA-256 of `conditions`; empty when there are none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub conditions_hash: String,
    /// Block time (unix seconds) after which an idle deal (phase `Locked`, no outcome pending) is refunded.
    /// 0 on deals locked before lifecycle deadlines; the first sweep gives them one.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub lock_deadline: u64,
    /// Block time (unix seconds) after which a complaint or appeal with no verdict is closed by Core.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub stall_deadline: u64,
    /// Who filed the appeal and holds `appeal_held`; refunded if the appeal gets no verdict.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub appellant: String,
    /// Block time at which the deal reached a terminal state. 0 while open.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub closed_at: u64,
    /// Verdicts need signed volunteer votes and an on-chain panel. Set on every deal that
    /// is locked by a transaction; deals that predate it keep the old party-supplied keys.
    #[serde(default, skip_serializing_if = "is_false")]
    pub signed_verdicts: bool,
    /// Block time until which the seated panel may vote. 0 = no panel seated.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub panel_deadline: u64,
    /// Five volunteers seated for an appeal (signed-verdict deals).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub appeal_panel: Vec<String>,
    /// Votes volunteers cast on chain, as `vote:<stage>:<address>:<verdict>:<signature>`.
    /// A panel member with no entry for a stage was silent in it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub casts: Vec<String>,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum EscrowError {
    #[error("escrow already exists")]
    AlreadyExists,
    #[error("escrow not found")]
    NotFound,
    #[error("invalid escrow status: {0:?}")]
    InvalidStatus(EscrowStatus),
    #[error("amount mismatch: locked {locked}, got {got}")]
    AmountMismatch { locked: u128, got: u128 },
    #[error("escrow expired")]
    Expired,
    #[error("invalid rules: {0}")]
    InvalidRules(String),
    #[error("missing address binding for role {0}")]
    MissingBinding(String),
    #[error("creator mismatch")]
    CreatorMismatch,
    #[error("replay: settle_tx already set")]
    Replay,
    #[error("unauthorized settler for outcome {0}")]
    UnauthorizedSettler(String),
    #[error("settle binding mismatch for role {0}")]
    BindingMismatch(String),
}
