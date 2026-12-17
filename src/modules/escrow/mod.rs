//! Generic Escrow Engine — reusable financial primitive for Platarium.
//!
//! Applications (contact messaging, P2P deals, ads) set `purpose` and rules.
//! No social-graph semantics live here.

pub mod conditions;
pub mod deal;
pub mod rules;
pub mod types;
pub mod verdict;

#[cfg(test)]
mod engine_tests;

pub use conditions::{
    conditions_hash, lock_ttl, parse_conditions, split_beneficiary_credit, validate_conditions,
    validate_for_deal, Condition, ConditionError, CONDITION_PREFIX, MAX_CONDITIONS,
    MAX_FEE_BPS_TOTAL,
};
pub use deal::{
    DEAL_APPEAL_TTL, DEAL_DEFAULT_TTL, DEAL_DISPUTE_TTL, DEAL_MAX_TTL, DEAL_MIN_AMOUNT_UPLP,
    DEAL_MAX_OPEN_PER_CREATOR, DEAL_MIN_TTL, DEAL_MAX_CLOCK_STEP, DEAL_VOTE_WINDOW, PURPOSE_VOLUNTEER, VOLUNTEER_BOND_PREFIX,
    VOLUNTEER_BOND_UPLP, VOLUNTEER_MATURITY, VOLUNTEER_MIN_BOND_UPLP, VOLUNTEER_SLASH_UPLP,
    volunteer_bond_id_ok, volunteer_rules,
    deal_fee_uplp, deal_rules, hash_deal_terms, split_volunteer_premium, DEAL_PEACEFUL_HOLD,
    PANEL_GENERATION_FIRST, PANEL_GENERATION_SECOND, PANEL_INSTANCE_FIRST, PURPOSE_DEAL,
};
pub use rules::{apply_rules, resolve_share_address, AddressBindings, EscrowRules, RuleShare, RulesError};
pub use types::{
    Escrow, EscrowError, EscrowStatus, TX_KIND_ESCROW_CANCEL, TX_KIND_ESCROW_LOCK,
    TX_KIND_ESCROW_REFUND, TX_KIND_ESCROW_SETTLE, TREASURY_ROLE, NODE_ROLE, RECEIVER_ROLE,
    SENDER_ROLE, BURN_ROLE,
};
