//! Deal purpose: marginal node fee, not a share of principal.

use sha2::{Digest, Sha256};

use super::rules::{EscrowRules, RuleShare};
use super::types::{RECEIVER_ROLE, SENDER_ROLE};

pub const PURPOSE_DEAL: &str = "deal";
pub const PANEL_INSTANCE_FIRST: u8 = 0x01;
pub const PANEL_GENERATION_FIRST: u8 = 0x01;
pub const PANEL_GENERATION_SECOND: u8 = 0x02;

/// SHA-256 of the exact bytes. Does not trim and does not normalize Unicode.
pub fn hash_deal_terms(terms: &[u8]) -> String {
    hex::encode(Sha256::digest(terms))
}

/// 1 PLP = 1_000_000 μPLP.
pub const MICRO_PLP_PER_PLP: u128 = 1_000_000;

struct Bracket {
    /// `None` consumes the remainder.
    width: Option<u128>,
    bps: u32,
}

/// First 1,000 PLP at 180 bps, next 9,000 at 160, next 90,000 at 140,
/// next 900,000 at 120, remainder at 100.
fn peaceful_brackets() -> &'static [Bracket] {
    const W1K: u128 = 1_000 * MICRO_PLP_PER_PLP;
    const W9K: u128 = 9_000 * MICRO_PLP_PER_PLP;
    const W90K: u128 = 90_000 * MICRO_PLP_PER_PLP;
    const W900K: u128 = 900_000 * MICRO_PLP_PER_PLP;
    &[
        Bracket { width: Some(W1K), bps: 180 },
        Bracket { width: Some(W9K), bps: 160 },
        Bracket { width: Some(W90K), bps: 140 },
        Bracket { width: Some(W900K), bps: 120 },
        Bracket { width: None, bps: 100 },
    ]
}

/// Integer marginal peaceful fee. Dispute fee is exactly twice that after rounding.
pub fn deal_fee_uplp(amount: u128, disputed: bool) -> u128 {
    if amount == 0 {
        return 0;
    }
    let mut left = amount;
    let mut fee = 0u128;
    for b in peaceful_brackets() {
        if left == 0 {
            break;
        }
        let slice = match b.width {
            Some(w) => left.min(w),
            None => left,
        };
        fee = fee.saturating_add(slice.saturating_mul(b.bps as u128) / 10_000);
        left -= slice;
    }
    if fee == 0 {
        fee = 1;
    }
    if disputed {
        fee.saturating_mul(2)
    } else {
        fee
    }
}

/// Mutual-confirm and first-instance verdict credits wait this many logical-time units.
pub const DEAL_PEACEFUL_HOLD: u64 = 86_400;

// --- Lifecycle clock -------------------------------------------------------------
//
// Every deadline below is in seconds of consensus block time ("logical time"; see
// `State::begin_block`). The clock is the timestamp of the block being executed, never
// the wall clock of the node, and it only moves forward.

/// Seconds per day.
pub const DEAL_DAY: u64 = 86_400;
/// One block may move the clock forward by at most this much. Block timestamps are
/// validated against wall time before they reach execution; this bound keeps a bad
/// producer from expiring every deal in a single block.
pub const DEAL_MAX_CLOCK_STEP: u64 = 7 * DEAL_DAY;
/// Idle deal (nobody confirmed, cancelled or complained) is refunded to the creator after
/// this many blocks unless an `expiry` condition says otherwise.
pub const DEAL_DEFAULT_TTL: u64 = 30 * DEAL_DAY;
/// Shortest and longest `expiry` a creator may ask for.
pub const DEAL_MIN_TTL: u64 = 2 * DEAL_DAY;
pub const DEAL_MAX_TTL: u64 = 365 * DEAL_DAY;
/// A complaint with no verdict is closed as `dispute-unresolved` (creator refund) after this.
pub const DEAL_DISPUTE_TTL: u64 = 7 * DEAL_DAY;
/// An appeal with no verdict falls back to the first-instance verdict after this.
pub const DEAL_APPEAL_TTL: u64 = 7 * DEAL_DAY;
/// Smallest deal. Keeps dust deals from filling state: 1 PLP.
pub const DEAL_MIN_AMOUNT_UPLP: u128 = MICRO_PLP_PER_PLP;
/// A seated panel has this long to vote before a party may call the panel silent
/// (`panel-no-result`) and, on the second panel, close the deal as unresolved.
pub const DEAL_VOTE_WINDOW: u64 = 3 * DEAL_DAY;

/// Open deals one creator may have at a time. A closed deal stays in state for good, so
/// this is what stops one wallet from filling it with deals that never close.
pub const DEAL_MAX_OPEN_PER_CREATOR: usize = 100;

// --- Volunteer roster ----------------------------------------------------------------

/// A volunteer is a wallet with a locked bond, recorded as an escrow with this purpose.
pub const PURPOSE_VOLUNTEER: &str = "volunteer";
/// Bond a volunteer locks to sit on panels: 100 PLP. Returned on `unbond` when the
/// volunteer is not seated on an open deal.
pub const VOLUNTEER_BOND_UPLP: u128 = 100 * MICRO_PLP_PER_PLP;
/// A silent panel member loses this much of the bond to the treasury: 10 PLP.
pub const VOLUNTEER_SLASH_UPLP: u128 = 10 * MICRO_PLP_PER_PLP;
/// A bond that has been cut below this no longer seats its owner: 50 PLP.
pub const VOLUNTEER_MIN_BOND_UPLP: u128 = 50 * MICRO_PLP_PER_PLP;
/// A bond counts for panels only after it has stood this long, so nobody can bond a crowd
/// of wallets right before a case and have them drawn.
pub const VOLUNTEER_MATURITY: u64 = 7 * DEAL_DAY;
/// Escrow id of a bond is `volunteer-bond:<address>:<suffix>`, so one address cannot
/// register another address's bond.
pub const VOLUNTEER_BOND_PREFIX: &str = "volunteer-bond:";

/// True when `escrow_id` is a bond id owned by `creator`.
pub fn volunteer_bond_id_ok(escrow_id: &str, creator: &str) -> bool {
    escrow_id
        .strip_prefix(VOLUNTEER_BOND_PREFIX)
        .and_then(|rest| rest.strip_prefix(creator))
        .and_then(|rest| rest.strip_prefix(':'))
        .map(|suffix| !suffix.is_empty())
        .unwrap_or(false)
}

/// Bond settlement marker: the only way out is back to the volunteer.
pub fn volunteer_rules() -> EscrowRules {
    let back = || {
        vec![RuleShare {
            address: SENDER_ROLE.into(),
            percentage: 100,
        }]
    };
    EscrowRules::new()
        .with_outcome("accept", back())
        .with_outcome("unbond", back())
}

/// Split `premium` among majority keys. Remainder μPLP goes one at a time in sort order.
pub fn split_volunteer_premium(premium: u128, keys: &[String]) -> Vec<(String, u128)> {
    let mut ks: Vec<String> = keys
        .iter()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .collect();
    ks.sort();
    ks.dedup();
    if ks.is_empty() || premium == 0 {
        return Vec::new();
    }
    let n = ks.len() as u128;
    let share = premium / n;
    let rem = premium % n;
    ks.into_iter()
        .enumerate()
        .map(|(i, k)| {
            let extra = if (i as u128) < rem { 1 } else { 0 };
            (k, share + extra)
        })
        .collect()
}

/// Settlement marker. Accept credits are applied from `peaceful_fee`, not these percents.
pub fn deal_rules() -> EscrowRules {
    EscrowRules::new()
        .with_outcome(
            "accept",
            vec![RuleShare {
                address: RECEIVER_ROLE.into(),
                percentage: 100,
            }],
        )
        .with_outcome(
            "timeout",
            vec![RuleShare {
                address: SENDER_ROLE.into(),
                percentage: 100,
            }],
        )
        .with_outcome(
            "cancel",
            vec![RuleShare {
                address: SENDER_ROLE.into(),
                percentage: 100,
            }],
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::contacteconomy::contact_default_rules;

    #[test]
    fn purpose_deal_is_not_contact() {
        assert_eq!(PURPOSE_DEAL, "deal");
        assert_ne!(PURPOSE_DEAL, crate::modules::contacteconomy::PURPOSE_CONTACT);
    }

    #[test]
    fn dispute_fee_is_twice_rounded_peaceful() {
        let amount = 2_500 * MICRO_PLP_PER_PLP;
        let peaceful = deal_fee_uplp(amount, false);
        assert_eq!(peaceful, 42 * MICRO_PLP_PER_PLP);
        assert_eq!(deal_fee_uplp(amount, true), peaceful * 2);
        assert_eq!(deal_fee_uplp(amount, true), 84 * MICRO_PLP_PER_PLP);
        let million = 1_000_000 * MICRO_PLP_PER_PLP;
        let just_over = million + MICRO_PLP_PER_PLP;
        let fee_m = deal_fee_uplp(million, false);
        let fee_over = deal_fee_uplp(just_over, false);
        assert_eq!(fee_over - fee_m, MICRO_PLP_PER_PLP * 100 / 10_000);
        let one_k = 1_000 * MICRO_PLP_PER_PLP;
        let ten_k = 10_000 * MICRO_PLP_PER_PLP;
        assert_eq!(deal_fee_uplp(one_k, false), 18 * MICRO_PLP_PER_PLP);
        assert_eq!(deal_fee_uplp(ten_k, false), 162 * MICRO_PLP_PER_PLP);
        assert_eq!(fee_m, 12_222 * MICRO_PLP_PER_PLP);
        assert!(deal_fee_uplp(ten_k, false) < deal_fee_uplp(one_k, false) * 10);
    }

    #[test]
    fn zero_amount_is_free() {
        assert_eq!(deal_fee_uplp(0, false), 0);
        assert_eq!(deal_fee_uplp(0, true), 0);
    }

    #[test]
    fn peaceful_and_dispute_fee_for_2500_plp() {
        let amount = 2_500_000_000u128;
        assert_eq!(deal_fee_uplp(amount, false), 42_000_000);
        assert_eq!(deal_fee_uplp(amount, true), 84_000_000);
    }

    #[test]
    fn one_micro_floors_to_one() {
        assert_eq!(deal_fee_uplp(1, false), 1);
        assert_eq!(deal_fee_uplp(1, true), 2);
    }

    #[test]
    fn bracket_does_not_reprice_the_whole_amount() {
        let at = 1_000 * MICRO_PLP_PER_PLP;
        let fee_at = deal_fee_uplp(at, false);
        let fee_next = deal_fee_uplp(at + 1, false);
        let step = 1u128 * 160 / 10_000;
        assert_eq!(fee_at, at * 180 / 10_000);
        assert_eq!(fee_next, fee_at + step);
        assert!(fee_next - fee_at <= step);
    }

    #[test]
    fn deal_rules_hash_differs_from_contact() {
        assert_ne!(deal_rules().hash_hex(), contact_default_rules().hash_hex());
    }

    #[test]
    fn bond_ids_belong_to_their_owner() {
        assert!(volunteer_bond_id_ok("volunteer-bond:Px1:a", "Px1"));
        assert!(!volunteer_bond_id_ok("volunteer-bond:Px1:", "Px1"));
        assert!(!volunteer_bond_id_ok("volunteer-bond:Px1:a", "Px2"));
        assert!(!volunteer_bond_id_ok("volunteer-bond:Px10:a", "Px1"));
        assert!(!volunteer_bond_id_ok("other:Px1:a", "Px1"));
        volunteer_rules().validate_outcome("unbond").unwrap();
        volunteer_rules().validate_outcome("accept").unwrap();
    }

    #[test]
    fn leftover_micro_goes_lexicographic() {
        let keys = vec!["c".into(), "a".into(), "b".into()];
        let parts = split_volunteer_premium(32, &keys);
        assert_eq!(
            parts,
            vec![
                ("a".into(), 11u128),
                ("b".into(), 11u128),
                ("c".into(), 10u128),
            ]
        );
        let five = vec!["e".into(), "d".into(), "c".into(), "b".into(), "a".into()];
        let parts5 = split_volunteer_premium(32, &five);
        assert_eq!(parts5.iter().map(|(_, n)| *n).sum::<u128>(), 32);
        assert_eq!(parts5[0], ("a".into(), 7));
        assert_eq!(parts5[4], ("e".into(), 6));
    }
}
