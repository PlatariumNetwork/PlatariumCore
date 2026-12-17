//! Deal conditions: extra terms bound to an escrow at lock time.
//!
//! A condition is signed by the payer inside the lock tx (as a `cond:<json>` entry in
//! `writes`, the same lane that already carries `terms:`), stored on the escrow, and
//! hashed into the state root. Nothing about a fee is hard-coded in the engine: the
//! engine only evaluates whatever conditions the lock carried.
//!
//! Supported kinds:
//! - `fee`: a commission deducted from what the beneficiary would receive and paid to
//!   `recipient`. Refunds to the creator never carry a fee.
//! - `expiry`: how many seconds of block time the deal may sit untouched before Core refunds the
//!   creator. Without it the protocol default applies; every deal has an end.
//!
//! Unknown kinds are rejected (fail closed). A signed condition is never silently dropped.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::core::state::TREASURY_ADDRESS;

/// Prefix of a `writes` entry that carries one condition as JSON.
pub const CONDITION_PREFIX: &str = "cond:";
/// Most conditions one deal can carry.
pub const MAX_CONDITIONS: usize = 8;
/// Ceiling for the sum of all fee conditions, in basis points (30%).
pub const MAX_FEE_BPS_TOTAL: u32 = 3_000;
const BPS_DENOM: u128 = 10_000;
use super::deal::{DEAL_DEFAULT_TTL, DEAL_MAX_TTL, DEAL_MIN_TTL};
const TREASURY_ROLE: &str = "treasury";
const BURN_ROLE: &str = "burn";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Condition {
    /// Commission in basis points of the beneficiary's credit, paid to `recipient`.
    /// `recipient` is an address, or the role `treasury` / `burn`.
    Fee { bps: u32, recipient: String },
    /// Seconds an idle deal lives before the creator is refunded.
    Expiry { seconds: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConditionError {
    Malformed(String),
    TooMany,
    BadBps(u32),
    FeeTotalTooHigh(u32),
    EmptyRecipient,
    RecipientIsParty(String),
    BadExpiry(u64),
    DuplicateExpiry,
}

impl std::fmt::Display for ConditionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(m) => write!(f, "malformed condition: {m}"),
            Self::TooMany => write!(f, "too many conditions (max {MAX_CONDITIONS})"),
            Self::BadBps(b) => write!(f, "fee bps {b} out of range 1..={MAX_FEE_BPS_TOTAL}"),
            Self::FeeTotalTooHigh(b) => {
                write!(f, "fee total {b} bps exceeds {MAX_FEE_BPS_TOTAL}")
            }
            Self::EmptyRecipient => write!(f, "fee recipient is empty"),
            Self::RecipientIsParty(a) => write!(f, "fee recipient {a} is a party to the deal"),
            Self::BadExpiry(b) => {
                write!(f, "expiry {b} s out of range {DEAL_MIN_TTL}..={DEAL_MAX_TTL}")
            }
            Self::DuplicateExpiry => write!(f, "only one expiry condition is allowed"),
        }
    }
}

impl Condition {
    /// Where the money goes, with roles resolved. `None` for conditions that pay nobody.
    pub fn recipient_address(&self) -> Option<String> {
        match self {
            Self::Fee { recipient, .. } => Some(match recipient.trim() {
                TREASURY_ROLE => TREASURY_ADDRESS.to_string(),
                BURN_ROLE => BURN_ROLE.to_string(),
                other => other.to_string(),
            }),
            Self::Expiry { .. } => None,
        }
    }

    /// True when the recipient is a role sink (treasury / burn), not a user address.
    pub fn recipient_is_role(&self) -> bool {
        match self {
            Self::Fee { recipient, .. } => {
                matches!(recipient.trim(), TREASURY_ROLE | BURN_ROLE)
            }
            Self::Expiry { .. } => false,
        }
    }

    /// Canonical JSON used in a `cond:` entry.
    pub fn to_write_entry(&self) -> String {
        format!(
            "{CONDITION_PREFIX}{}",
            serde_json::to_string(self).expect("condition serializes")
        )
    }
}

/// Parse every `cond:` entry out of a tx `writes` set. Order is canonical (sorted by
/// the raw entry) so two nodes read the same list from the same tx.
pub fn parse_conditions<'a, I>(writes: I) -> Result<Vec<Condition>, ConditionError>
where
    I: IntoIterator<Item = &'a String>,
{
    let mut raw: Vec<&String> = writes
        .into_iter()
        .filter(|w| w.starts_with(CONDITION_PREFIX))
        .collect();
    raw.sort();
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let json = &entry[CONDITION_PREFIX.len()..];
        let c: Condition = serde_json::from_str(json)
            .map_err(|e| ConditionError::Malformed(e.to_string()))?;
        out.push(c);
    }
    Ok(out)
}

/// Structural checks that do not need deal context.
pub fn validate_conditions(conditions: &[Condition]) -> Result<(), ConditionError> {
    if conditions.len() > MAX_CONDITIONS {
        return Err(ConditionError::TooMany);
    }
    let mut total: u32 = 0;
    let mut expiries = 0;
    for c in conditions {
        match c {
            Condition::Expiry { seconds } => {
                if *seconds < DEAL_MIN_TTL || *seconds > DEAL_MAX_TTL {
                    return Err(ConditionError::BadExpiry(*seconds));
                }
                expiries += 1;
                if expiries > 1 {
                    return Err(ConditionError::DuplicateExpiry);
                }
            }
            Condition::Fee { bps, recipient } => {
                if *bps == 0 || *bps > MAX_FEE_BPS_TOTAL {
                    return Err(ConditionError::BadBps(*bps));
                }
                if recipient.trim().is_empty() {
                    return Err(ConditionError::EmptyRecipient);
                }
                total = total.saturating_add(*bps);
            }
        }
    }
    if total > MAX_FEE_BPS_TOTAL {
        return Err(ConditionError::FeeTotalTooHigh(total));
    }
    Ok(())
}

/// Checks that need the deal parties: a fee cannot be paid back to the payer or payee.
pub fn validate_for_deal(
    conditions: &[Condition],
    creator: &str,
    beneficiary: &str,
) -> Result<(), ConditionError> {
    validate_conditions(conditions)?;
    for c in conditions {
        if let Some(to) = c.recipient_address() {
            if to == creator || to == beneficiary {
                return Err(ConditionError::RecipientIsParty(to));
            }
        }
    }
    Ok(())
}

/// Seconds an idle deal may live: the `expiry` condition, or the protocol default.
pub fn lock_ttl(conditions: &[Condition]) -> u64 {
    conditions
        .iter()
        .find_map(|c| match c {
            Condition::Expiry { seconds } => Some(*seconds),
            _ => None,
        })
        .unwrap_or(DEAL_DEFAULT_TTL)
}

/// Hex SHA-256 of the canonical condition list. Empty list ⇒ empty string, so deals
/// without conditions keep their old state hash.
pub fn conditions_hash(conditions: &[Condition]) -> String {
    if conditions.is_empty() {
        return String::new();
    }
    let bytes = serde_json::to_vec(conditions).expect("conditions serialize");
    hex::encode(Sha256::digest(bytes))
}

/// `gross * bps / 10_000`, rounded down, without overflowing `u128`.
pub fn bps_of(gross: u128, bps: u32) -> u128 {
    let bps = bps as u128;
    (gross / BPS_DENOM) * bps + (gross % BPS_DENOM) * bps / BPS_DENOM
}

/// Splits what a beneficiary would receive into condition payouts and the net rest.
/// Payouts always sum to at most `gross`; `net + sum(payouts) == gross`.
pub fn split_beneficiary_credit(conditions: &[Condition], gross: u128) -> (Vec<(String, u128)>, u128) {
    let mut payouts: Vec<(String, u128)> = Vec::new();
    let mut taken: u128 = 0;
    for c in conditions {
        match c {
            Condition::Fee { bps, .. } => {
                let amount = bps_of(gross, *bps).min(gross - taken);
                if amount > 0 {
                    if let Some(to) = c.recipient_address() {
                        payouts.push((to, amount));
                        taken += amount;
                    }
                }
            }
            Condition::Expiry { .. } => {}
        }
    }
    (payouts, gross - taken)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fee(bps: u32, to: &str) -> Condition {
        Condition::Fee { bps, recipient: to.into() }
    }

    #[test]
    fn bps_of_rounds_down_and_never_overflows() {
        assert_eq!(bps_of(1_000, 1_000), 100);
        assert_eq!(bps_of(999, 1_000), 99);
        assert_eq!(bps_of(1, 1_000), 0);
        assert_eq!(bps_of(0, 3_000), 0);
        let huge = u128::MAX;
        assert!(bps_of(huge, 3_000) <= huge / 10_000 * 3_000 + 3_000);
        assert!(bps_of(huge, 3_000) < huge);
    }

    #[test]
    fn write_entry_roundtrips() {
        let c = fee(1_000, "PxCompany");
        let entry = c.to_write_entry();
        assert!(entry.starts_with("cond:{"));
        let parsed = parse_conditions([&entry, &"terms:hello".to_string()]).unwrap();
        assert_eq!(parsed, vec![c]);
    }

    #[test]
    fn write_entry_matches_the_ads_literal() {
        // Same literal is asserted in platarium-ads/tests/deal-conditions.test.ts.
        assert_eq!(
            fee(1_000, "PxCompanyWallet").to_write_entry(),
            r#"cond:{"kind":"fee","bps":1000,"recipient":"PxCompanyWallet"}"#
        );
    }

    #[test]
    fn parse_is_order_independent() {
        let a = fee(500, "PxA").to_write_entry();
        let b = fee(700, "PxB").to_write_entry();
        let one = parse_conditions([&a, &b]).unwrap();
        let two = parse_conditions([&b, &a]).unwrap();
        assert_eq!(one, two);
        assert_eq!(conditions_hash(&one), conditions_hash(&two));
    }

    #[test]
    fn parse_ignores_other_writes_and_rejects_garbage() {
        let none = parse_conditions([&"terms:x".to_string(), &"PxAddr".to_string()]).unwrap();
        assert!(none.is_empty());
        assert!(matches!(
            parse_conditions([&"cond:not json".to_string()]),
            Err(ConditionError::Malformed(_))
        ));
        // Unknown kind and unknown fields fail closed.
        assert!(parse_conditions([&r#"cond:{"kind":"tax","bps":1}"#.to_string()]).is_err());
        assert!(parse_conditions([
            &r#"cond:{"kind":"fee","bps":100,"recipient":"x","extra":1}"#.to_string()
        ])
        .is_err());
        // Negative / fractional bps never parse.
        assert!(parse_conditions([
            &r#"cond:{"kind":"fee","bps":-5,"recipient":"x"}"#.to_string()
        ])
        .is_err());
    }

    #[test]
    fn validation_limits() {
        assert!(validate_conditions(&[]).is_ok());
        assert!(validate_conditions(&[fee(1_000, "PxC")]).is_ok());
        assert_eq!(validate_conditions(&[fee(0, "PxC")]), Err(ConditionError::BadBps(0)));
        assert_eq!(
            validate_conditions(&[fee(3_001, "PxC")]),
            Err(ConditionError::BadBps(3_001))
        );
        assert_eq!(
            validate_conditions(&[fee(2_000, "PxC"), fee(1_500, "PxD")]),
            Err(ConditionError::FeeTotalTooHigh(3_500))
        );
        assert_eq!(
            validate_conditions(&[fee(100, "  ")]),
            Err(ConditionError::EmptyRecipient)
        );
        let many: Vec<Condition> = (0..9).map(|i| fee(10, &format!("Px{i}"))).collect();
        assert_eq!(validate_conditions(&many), Err(ConditionError::TooMany));
    }

    #[test]
    fn recipient_cannot_be_a_party() {
        let c = [fee(100, "payee")];
        assert!(validate_for_deal(&c, "payer", "payee").is_err());
        let c = [fee(100, "payer")];
        assert!(validate_for_deal(&c, "payer", "payee").is_err());
        let c = [fee(100, "company")];
        assert!(validate_for_deal(&c, "payer", "payee").is_ok());
    }

    #[test]
    fn roles_resolve() {
        assert_eq!(fee(100, "treasury").recipient_address().as_deref(), Some(TREASURY_ADDRESS));
        assert_eq!(fee(100, "burn").recipient_address().as_deref(), Some("burn"));
        assert!(fee(100, "treasury").recipient_is_role());
        assert!(!fee(100, "PxC").recipient_is_role());
        assert_eq!(fee(100, "PxC").recipient_address().as_deref(), Some("PxC"));
        assert_eq!(Condition::Expiry { seconds: DEAL_MIN_TTL }.recipient_address(), None);
    }

    #[test]
    fn hash_is_empty_without_conditions_and_changes_with_content() {
        assert_eq!(conditions_hash(&[]), "");
        let a = conditions_hash(&[fee(1_000, "PxC")]);
        let b = conditions_hash(&[fee(1_001, "PxC")]);
        let c = conditions_hash(&[fee(1_000, "PxD")]);
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_eq!(a, conditions_hash(&[fee(1_000, "PxC")]));
    }

    #[test]
    fn split_conserves_value() {
        let cs = [fee(1_000, "PxC"), fee(250, "PxD")];
        for gross in [0u128, 1, 9, 10, 99, 1_000, 2_458_000_000, u64::MAX as u128] {
            let (payouts, net) = split_beneficiary_credit(&cs, gross);
            let paid: u128 = payouts.iter().map(|(_, a)| *a).sum();
            assert_eq!(paid + net, gross, "gross {gross}");
        }
        let (payouts, net) = split_beneficiary_credit(&cs, 1_000_000);
        assert_eq!(payouts, vec![("PxC".to_string(), 100_000), ("PxD".to_string(), 25_000)]);
        assert_eq!(net, 875_000);
    }

    #[test]
    fn expiry_is_bounded_and_single() {
        let ok = Condition::Expiry { seconds: DEAL_DEFAULT_TTL };
        assert!(validate_conditions(&[ok.clone()]).is_ok());
        assert_eq!(
            validate_conditions(&[Condition::Expiry { seconds: DEAL_MIN_TTL - 1 }]),
            Err(ConditionError::BadExpiry(DEAL_MIN_TTL - 1))
        );
        assert_eq!(
            validate_conditions(&[Condition::Expiry { seconds: DEAL_MAX_TTL + 1 }]),
            Err(ConditionError::BadExpiry(DEAL_MAX_TTL + 1))
        );
        assert_eq!(
            validate_conditions(&[ok.clone(), Condition::Expiry { seconds: DEAL_MIN_TTL }]),
            Err(ConditionError::DuplicateExpiry)
        );
        assert_eq!(lock_ttl(&[]), DEAL_DEFAULT_TTL);
        assert_eq!(lock_ttl(&[Condition::Expiry { seconds: DEAL_MIN_TTL }]), DEAL_MIN_TTL);
        assert_eq!(lock_ttl(&[fee(100, "PxC")]), DEAL_DEFAULT_TTL);
    }

    #[test]
    fn expiry_does_not_touch_the_fee_split() {
        let cs = [Condition::Expiry { seconds: DEAL_MIN_TTL }, fee(1_000, "PxC")];
        let (payouts, net) = split_beneficiary_credit(&cs, 1_000);
        assert_eq!(payouts, vec![("PxC".to_string(), 100)]);
        assert_eq!(net, 900);
    }

    #[test]
    fn split_without_conditions_is_identity() {
        let (payouts, net) = split_beneficiary_credit(&[], 777);
        assert!(payouts.is_empty());
        assert_eq!(net, 777);
    }

    #[test]
    fn dust_amounts_pay_no_fee() {
        let (payouts, net) = split_beneficiary_credit(&[fee(100, "PxC")], 99);
        assert!(payouts.is_empty());
        assert_eq!(net, 99);
    }
}
