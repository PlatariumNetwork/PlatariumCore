//! Deal lifecycle: no deal may stay open forever, whoever goes silent and whenever.
//!
//! Every test advances the block clock with `begin_block`, the same call the kernel makes
//! at the start of each block, and asserts where the money ended up.

use crate::core::asset::Asset;
use crate::core::execution::ExecutionLogic;
use crate::core::kernel::{execute_ordered_batch, ExecuteOptions, OrderedBatch};
use crate::core::state::{State, TREASURY_ADDRESS};
use crate::core::transaction::Transaction;
use crate::modules::contacteconomy::{PURPOSE_CONTACT, PURPOSE_DEAL};
use crate::modules::escrow::rules::AddressBindings;
use crate::modules::escrow::types::EscrowStatus;
use crate::modules::escrow::{
    DEAL_MAX_CLOCK_STEP,
    Condition, Escrow, DEAL_APPEAL_TTL, DEAL_DEFAULT_TTL, DEAL_DISPUTE_TTL, DEAL_MAX_TTL,
    DEAL_MIN_AMOUNT_UPLP, DEAL_MIN_TTL, DEAL_PEACEFUL_HOLD,
};
use std::collections::HashSet;

const AMOUNT: u128 = 2_500_000_000;
const PEACEFUL: u128 = 42_000_000;
const RESERVED: u128 = 84_000_000;
const PREMIUM: u128 = RESERVED - PEACEFUL;
const START: u128 = 10_000_000_000;

fn funded() -> State {
    let state = State::new();
    state.set_balance(&"creator".to_string(), START);
    state
}

fn lock_with(state: &State, id: &str, amount: u128, conditions: Vec<Condition>) -> Result<(), crate::error::PlatariumError> {
    state.escrow_lock_with_conditions(
        &"creator".to_string(),
        id,
        "beneficiary",
        "node",
        amount,
        &Asset::PLP,
        PURPOSE_DEAL,
        0,
        0,
        "lock",
        0,
        None,
        conditions,
    )?;
    state.deal_store_terms(id, b"plain terms").unwrap();
    Ok(())
}

fn lock(state: &State, id: &str) {
    lock_with(state, id, AMOUNT, vec![]).unwrap();
}

fn bindings(majority: &[&str], terms: &[u8]) -> AddressBindings {
    AddressBindings {
        sender: String::new(),
        receiver: "beneficiary".into(),
        node: "node".into(),
        treasury: TREASURY_ADDRESS.into(),
        burn: "burn".into(),
        volunteer_majority: majority.iter().map(|k| (*k).to_string()).collect(),
        terms: terms.to_vec(),
    }
}

fn act(state: &State, who: &str, id: &str, key: &str) -> Result<(), crate::error::PlatariumError> {
    state.escrow_settle(
        &who.to_string(),
        id,
        AMOUNT,
        0,
        key,
        bindings(&["v1", "v2", "v3"], b"plain terms"),
        &format!("{id}-{key}-{who}"),
        None,
    )
}

/// Bond `n` volunteers so a deal locked by a transaction can seat a panel.
fn seat_roster(state: &State, n: u8) {
    use crate::modules::escrow::verdict::test_support::Volunteer;
    for i in 1..=n {
        let addr = Volunteer::new(i).address;
        state.set_balance(&addr, crate::modules::escrow::VOLUNTEER_BOND_UPLP);
        state
            .escrow_lock(
                &addr,
                &format!("volunteer-bond:{addr}:1"),
                &addr,
                "",
                crate::modules::escrow::VOLUNTEER_BOND_UPLP,
                &Asset::PLP,
                crate::modules::escrow::PURPOSE_VOLUNTEER,
                0,
                0,
                "bond",
                0,
                None,
            )
            .unwrap();
    }
}

fn bal(state: &State, who: &str) -> u128 {
    state.get_balance(&who.to_string())
}

fn escrow(state: &State, id: &str) -> Escrow {
    state.get_escrow(id).unwrap()
}

fn total(state: &State, who: &[&str]) -> u128 {
    who.iter().map(|w| bal(state, w)).sum()
}

/// Move the block clock to `t` in one block, the way a producer with a valid timestamp does.
fn at(state: &State, t: u64) -> Vec<String> {
    state.set_logical_time(t.saturating_sub(1).max(state.logical_time()));
    state.begin_block(t).unwrap()
}

const ALL: [&str; 7] = ["creator", "beneficiary", "node", "v1", "v2", "v3", "company"];

fn assert_closed(state: &State, id: &str, status: EscrowStatus) {
    let e = escrow(state, id);
    assert_eq!(e.status, status, "{id}");
    assert_eq!(e.phase, "Closed", "{id}");
    assert!(!e.settle_tx_hash.is_empty(), "{id}");
    assert!(e.closed_at > 0, "{id}");
}

#[test]
fn idle_deal_is_refunded_in_full_after_the_default_ttl() {
    let state = funded();
    state.set_logical_time(500);
    lock(&state, "idle");
    let e = escrow(&state, "idle");
    assert_eq!(e.created_at, 500);
    assert_eq!(e.lock_deadline, 500 + DEAL_DEFAULT_TTL);
    assert_eq!(bal(&state, "creator"), START - AMOUNT);

    assert!(at(&state, 500 + DEAL_DEFAULT_TTL).is_empty());
    assert_eq!(escrow(&state, "idle").status, EscrowStatus::Locked);

    let touched = at(&state, 500 + DEAL_DEFAULT_TTL + 1);
    assert!(touched.contains(&"creator".to_string()));
    assert_closed(&state, "idle", EscrowStatus::Expired);
    assert_eq!(bal(&state, "creator"), START);
    assert_eq!(bal(&state, "beneficiary") + bal(&state, "node"), 0);
    assert_eq!(state.deal_locked_uplp(&"creator".to_string()), 0);
}

#[test]
fn closing_is_final_and_idempotent() {
    let state = funded();
    lock(&state, "once");
    at(&state, DEAL_DEFAULT_TTL + 1);
    let after = bal(&state, "creator");
    assert!(at(&state, DEAL_DEFAULT_TTL + 2).is_empty());
    at(&state, DEAL_DEFAULT_TTL * 3);
    assert_eq!(bal(&state, "creator"), after);
    for who in ["creator", "beneficiary"] {
        for key in ["accept", "cancel", "complaint", "appeal"] {
            assert!(act(&state, who, "once", key).is_err(), "{who} {key} after expiry");
        }
    }
    assert_eq!(bal(&state, "creator"), after);
}

#[test]
fn one_confirmation_then_silence_is_refunded() {
    let state = funded();
    lock(&state, "half");
    act(&state, "creator", "half", "accept").unwrap();
    assert!(escrow(&state, "half").creator_confirmed);
    at(&state, DEAL_DEFAULT_TTL + 1);
    assert_closed(&state, "half", EscrowStatus::Expired);
    assert_eq!(bal(&state, "creator"), START);
}

#[test]
fn one_sided_cancel_then_silence_is_refunded() {
    let state = funded();
    lock(&state, "c1");
    act(&state, "beneficiary", "c1", "cancel").unwrap();
    at(&state, DEAL_DEFAULT_TTL + 1);
    assert_closed(&state, "c1", EscrowStatus::Expired);
    assert_eq!(bal(&state, "creator"), START);
}

#[test]
fn complaint_without_a_verdict_is_closed_and_refunded() {
    let state = funded();
    state.set_logical_time(100);
    lock(&state, "cmp");
    act(&state, "beneficiary", "cmp", "complaint").unwrap();
    let e = escrow(&state, "cmp");
    assert_eq!(e.phase, "InDispute");
    assert_eq!(e.stall_deadline, 100 + DEAL_DISPUTE_TTL);

    at(&state, 100 + DEAL_DISPUTE_TTL);
    assert_eq!(escrow(&state, "cmp").status, EscrowStatus::Locked);
    at(&state, 100 + DEAL_DISPUTE_TTL + 1);
    assert_closed(&state, "cmp", EscrowStatus::Refunded);
    assert_eq!(bal(&state, "creator"), START, "no party and no volunteer is paid");
    assert_eq!(bal(&state, "node"), 0);
}

#[test]
fn a_late_complaint_is_not_cut_short_by_the_lock_deadline() {
    let state = funded();
    lock(&state, "late");
    let near_end = DEAL_DEFAULT_TTL - 5;
    at(&state, near_end);
    act(&state, "beneficiary", "late", "complaint").unwrap();
    // Past the lock deadline but well inside the dispute window.
    at(&state, DEAL_DEFAULT_TTL + 10);
    assert_eq!(escrow(&state, "late").status, EscrowStatus::Locked);
    at(&state, near_end + DEAL_DISPUTE_TTL + 1);
    assert_closed(&state, "late", EscrowStatus::Refunded);
}

#[test]
fn a_frozen_dispute_cannot_outlive_its_window_even_with_more_confirmations() {
    let state = funded();
    lock(&state, "frozen");
    act(&state, "beneficiary", "frozen", "complaint").unwrap();
    act(&state, "creator", "frozen", "accept").unwrap();
    act(&state, "beneficiary", "frozen", "accept").unwrap();
    assert_eq!(escrow(&state, "frozen").phase, "InDispute");
    at(&state, DEAL_DISPUTE_TTL + 1);
    assert_closed(&state, "frozen", EscrowStatus::Refunded);
}

#[test]
fn mutual_confirmation_pays_by_itself_once_the_hold_passes() {
    let state = funded();
    lock(&state, "pay");
    state.set_logical_time(10);
    act(&state, "creator", "pay", "accept").unwrap();
    act(&state, "beneficiary", "pay", "accept").unwrap();
    assert_eq!(escrow(&state, "pay").pending_deadline, 10 + DEAL_PEACEFUL_HOLD);

    assert!(at(&state, 10 + DEAL_PEACEFUL_HOLD).is_empty());
    assert_eq!(bal(&state, "beneficiary"), 0);

    let touched = at(&state, 10 + DEAL_PEACEFUL_HOLD + 1);
    for who in ["beneficiary", "node", "creator"] {
        assert!(touched.contains(&who.to_string()), "{who} must be in the post-images");
    }
    assert_closed(&state, "pay", EscrowStatus::Released);
    assert_eq!(bal(&state, "beneficiary"), AMOUNT - PEACEFUL);
    assert_eq!(bal(&state, "node"), PEACEFUL);
    assert_eq!(total(&state, &ALL), START);
}

#[test]
fn mutual_cancel_refunds_by_itself() {
    let state = funded();
    lock(&state, "mc");
    state.set_logical_time(20);
    act(&state, "creator", "mc", "cancel").unwrap();
    act(&state, "beneficiary", "mc", "cancel").unwrap();
    at(&state, 20 + DEAL_PEACEFUL_HOLD + 1);
    assert_closed(&state, "mc", EscrowStatus::Refunded);
    assert_eq!(bal(&state, "creator"), START);
}

#[test]
fn first_verdict_with_no_appeal_pays_by_itself() {
    let state = funded();
    lock(&state, "v");
    state.set_logical_time(10);
    act(&state, "beneficiary", "v", "dispute-fulfilled").unwrap();
    at(&state, 10 + DEAL_PEACEFUL_HOLD + 1);
    assert_closed(&state, "v", EscrowStatus::Released);
    assert_eq!(bal(&state, "beneficiary"), AMOUNT - RESERVED);
    assert_eq!(bal(&state, "node"), PEACEFUL);
    assert_eq!(bal(&state, "v1") + bal(&state, "v2") + bal(&state, "v3"), PREMIUM);
    assert_eq!(total(&state, &ALL), START);
}

#[test]
fn an_appeal_with_no_verdict_falls_back_and_returns_the_appeal_fee() {
    let state = funded();
    lock(&state, "ap");
    state.set_logical_time(10);
    act(&state, "beneficiary", "ap", "dispute-fulfilled").unwrap();
    state.set_logical_time(20);
    let before_appeal = bal(&state, "creator");
    act(&state, "creator", "ap", "appeal").unwrap();
    let e = escrow(&state, "ap");
    assert_eq!(e.appellant, "creator");
    assert_eq!(e.stall_deadline, 20 + DEAL_APPEAL_TTL);
    assert_eq!(bal(&state, "creator"), before_appeal - PREMIUM);

    // The first-instance hold passes but an appeal on file blocks the pay-out.
    at(&state, 10 + DEAL_PEACEFUL_HOLD + 1);
    assert_eq!(escrow(&state, "ap").status, EscrowStatus::Locked);

    at(&state, 20 + DEAL_APPEAL_TTL + 1);
    assert_closed(&state, "ap", EscrowStatus::Released);
    assert_eq!(escrow(&state, "ap").appeal_held, 0);
    assert_eq!(bal(&state, "creator"), before_appeal, "appeal fee comes back");
    assert_eq!(bal(&state, "beneficiary"), AMOUNT - RESERVED);
    assert_eq!(total(&state, &ALL), START);
}

#[test]
fn every_open_phase_ends_and_no_value_is_created_or_lost() {
    let state = funded();
    let start = 100_000_000_000u128;
    state.set_balance(&"creator".to_string(), start);
    // idle, half-confirmed, half-cancelled, complaint, pending accept, pending cancel,
    // pending verdict, appealed.
    for id in ["a-idle", "b-half", "c-cancel1", "d-comp", "e-pend", "f-pcancel", "g-verdict", "h-appeal"] {
        lock(&state, id);
    }
    act(&state, "creator", "b-half", "accept").unwrap();
    act(&state, "creator", "c-cancel1", "cancel").unwrap();
    act(&state, "beneficiary", "d-comp", "complaint").unwrap();
    act(&state, "creator", "e-pend", "accept").unwrap();
    act(&state, "beneficiary", "e-pend", "accept").unwrap();
    act(&state, "creator", "f-pcancel", "cancel").unwrap();
    act(&state, "beneficiary", "f-pcancel", "cancel").unwrap();
    act(&state, "beneficiary", "g-verdict", "dispute-not-fulfilled").unwrap();
    act(&state, "beneficiary", "h-appeal", "dispute-fulfilled").unwrap();
    act(&state, "creator", "h-appeal", "appeal").unwrap();

    let locked = 8 * AMOUNT;
    assert_eq!(bal(&state, "creator"), start - locked - PREMIUM);

    at(&state, DEAL_DEFAULT_TTL * 2);
    for id in ["a-idle", "b-half", "c-cancel1", "d-comp", "e-pend", "f-pcancel", "g-verdict", "h-appeal"] {
        let e = escrow(&state, id);
        assert_ne!(e.status, EscrowStatus::Locked, "{id} is still open");
        assert_eq!(e.phase, "Closed", "{id}");
    }
    assert_eq!(state.deal_locked_uplp(&"creator".to_string()), 0);
    assert_eq!(total(&state, &ALL), start, "no value created or lost");
}

#[test]
fn expiry_condition_sets_a_shorter_or_longer_life() {
    let state = funded();
    lock_with(&state, "short", AMOUNT, vec![Condition::Expiry { seconds: DEAL_MIN_TTL }]).unwrap();
    lock_with(&state, "long", AMOUNT, vec![Condition::Expiry { seconds: DEAL_MAX_TTL }]).unwrap();
    lock(&state, "default");
    assert_eq!(escrow(&state, "short").lock_deadline, DEAL_MIN_TTL);
    assert_eq!(escrow(&state, "long").lock_deadline, DEAL_MAX_TTL);

    at(&state, DEAL_MIN_TTL + 1);
    assert_eq!(escrow(&state, "short").status, EscrowStatus::Expired);
    assert_eq!(escrow(&state, "default").status, EscrowStatus::Locked);
    assert_eq!(escrow(&state, "long").status, EscrowStatus::Locked);

    at(&state, DEAL_DEFAULT_TTL + 1);
    assert_eq!(escrow(&state, "default").status, EscrowStatus::Expired);
    assert_eq!(escrow(&state, "long").status, EscrowStatus::Locked);

    at(&state, DEAL_MAX_TTL + 1);
    assert_eq!(escrow(&state, "long").status, EscrowStatus::Expired);
    assert_eq!(bal(&state, "creator"), START);
}

#[test]
fn out_of_range_or_repeated_expiry_rejects_the_lock_without_debit() {
    let state = funded();
    let cases: Vec<(&str, Vec<Condition>)> = vec![
        ("too-short", vec![Condition::Expiry { seconds: DEAL_MIN_TTL - 1 }]),
        ("too-long", vec![Condition::Expiry { seconds: DEAL_MAX_TTL + 1 }]),
        ("zero", vec![Condition::Expiry { seconds: 0 }]),
        (
            "twice",
            vec![Condition::Expiry { seconds: DEAL_MIN_TTL }, Condition::Expiry { seconds: DEAL_MAX_TTL }],
        ),
    ];
    for (id, conditions) in cases {
        assert!(lock_with(&state, id, AMOUNT, conditions).is_err(), "{id}");
        assert!(state.get_escrow(id).is_none(), "{id}");
    }
    assert_eq!(bal(&state, "creator"), START);
}

#[test]
fn a_refund_never_pays_the_commission() {
    let state = funded();
    let fee = Condition::Fee { bps: 1_000, recipient: "company".into() };
    lock_with(&state, "fee", AMOUNT, vec![fee]).unwrap();
    at(&state, DEAL_DEFAULT_TTL + 1);
    assert_closed(&state, "fee", EscrowStatus::Expired);
    assert_eq!(bal(&state, "company"), 0);
    assert_eq!(bal(&state, "creator"), START);
}

#[test]
fn deals_from_before_deadlines_get_one_on_the_first_sweep() {
    let state = funded();
    lock(&state, "legacy");
    let mut e = escrow(&state, "legacy");
    e.lock_deadline = 0;
    e.created_at = 0;
    state.restore_escrow(e);

    at(&state, 1_000);
    assert_eq!(escrow(&state, "legacy").lock_deadline, 1_000 + DEAL_DEFAULT_TTL);
    assert_eq!(escrow(&state, "legacy").status, EscrowStatus::Locked);
    at(&state, 1_000 + DEAL_DEFAULT_TTL + 1);
    assert_closed(&state, "legacy", EscrowStatus::Expired);
}

#[test]
fn legacy_complaint_without_a_deadline_gets_one_too() {
    let state = funded();
    lock(&state, "legacy-cmp");
    act(&state, "beneficiary", "legacy-cmp", "complaint").unwrap();
    let mut e = escrow(&state, "legacy-cmp");
    e.stall_deadline = 0;
    e.lock_deadline = 0;
    state.restore_escrow(e);
    at(&state, 2_000);
    assert_eq!(escrow(&state, "legacy-cmp").stall_deadline, 2_000 + DEAL_DISPUTE_TTL);
    at(&state, 2_000 + DEAL_DISPUTE_TTL + 1);
    assert_closed(&state, "legacy-cmp", EscrowStatus::Refunded);
}

#[test]
fn dust_deals_are_refused_without_debit() {
    let state = funded();
    for amount in [1u128, 3, 100, DEAL_MIN_AMOUNT_UPLP - 1] {
        assert!(lock_with(&state, "dust", amount, vec![]).is_err(), "{amount}");
        assert!(state.get_escrow("dust").is_none());
    }
    assert_eq!(bal(&state, "creator"), START);
    lock_with(&state, "min", DEAL_MIN_AMOUNT_UPLP, vec![]).unwrap();
    assert_eq!(escrow(&state, "min").status, EscrowStatus::Locked);
}

#[test]
fn contact_escrows_are_not_touched_by_the_deal_sweep() {
    let state = funded();
    state
        .escrow_lock(
            &"creator".to_string(),
            "contact-1",
            "beneficiary",
            "node",
            1_000,
            &Asset::PLP,
            PURPOSE_CONTACT,
            0,
            0,
            "l",
            0,
            None,
        )
        .unwrap();
    at(&state, DEAL_DEFAULT_TTL * 10);
    assert_eq!(escrow(&state, "contact-1").status, EscrowStatus::Locked);
    assert_eq!(escrow(&state, "contact-1").lock_deadline, 0);
}

#[test]
fn clock_never_runs_backwards_and_timestamp_zero_is_inert() {
    let state = funded();
    lock(&state, "t");
    at(&state, DEAL_DEFAULT_TTL + 5);
    assert_eq!(state.logical_time(), DEAL_DEFAULT_TTL + 5);
    at(&state, 10);
    assert_eq!(state.logical_time(), DEAL_DEFAULT_TTL + 5);

    let fresh = funded();
    lock(&fresh, "z");
    assert!(fresh.begin_block(0).unwrap().is_empty());
    assert_eq!(fresh.logical_time(), 0);
    assert_eq!(escrow(&fresh, "z").status, EscrowStatus::Locked);
}

#[test]
fn closed_deals_stay_in_state_in_full_forever() {
    let state = funded();
    lock(&state, "old");
    at(&state, DEAL_DEFAULT_TTL + 1);
    let closed = escrow(&state, "old");
    assert_eq!(closed.status, EscrowStatus::Expired);
    assert!(!closed.terms.is_empty());
    let root = state.snapshot().compute_state_root();

    // Years of later blocks neither delete nor trim a closed deal.
    for year in 1..=5u64 {
        at(&state, closed.closed_at + year * 365 * 86_400);
    }
    assert_eq!(escrow(&state, "old"), closed);
    assert_eq!(state.snapshot().compute_state_root(), root);
}

fn tx(from: &str, to: &str, kind: &str, id: &str, writes: &[&str], nonce: u64) -> Transaction {
    let mut tx = Transaction::new(
        from.into(),
        to.into(),
        Asset::PLP,
        AMOUNT,
        0,
        nonce,
        HashSet::new(),
        writes.iter().map(|w| (*w).to_string()).collect(),
        "sig".into(),
        "sig2".into(),
    )
    .unwrap();
    tx.tx_kind = Some(kind.into());
    tx.escrow_id = Some(id.into());
    tx.purpose = Some(PURPOSE_DEAL.into());
    tx.settle_payee = Some("beneficiary".into());
    tx.settle_node = Some("node".into());
    tx.expires_at = Some(1_000);
    tx.hash = tx.compute_hash().unwrap();
    tx
}

fn settle_tx(from: &str, id: &str, key: &str, writes: &[&str], nonce: u64) -> Transaction {
    let mut t = tx(from, "creator", "escrow_settle", id, writes, nonce);
    t.settle_outcome_key = Some(key.into());
    t.hash = t.compute_hash().unwrap();
    t
}

#[test]
fn terms_are_bound_at_lock_and_a_complaint_must_repeat_them() {
    let state = funded();
    seat_roster(&state, 5);
    let lock = tx("creator", "beneficiary", "escrow_lock", "terms-1", &["terms:ship it by friday"], 0);
    ExecutionLogic::apply_transaction_effects(&state, &lock).unwrap();
    let e = escrow(&state, "terms-1");
    assert_eq!(e.terms_hash, crate::modules::escrow::hash_deal_terms(b"ship it by friday"));
    assert!(e.terms.is_empty(), "the text itself stays out of state");

    let wrong = settle_tx("beneficiary", "terms-1", "complaint", &["terms:something else"], 0);
    assert!(ExecutionLogic::apply_transaction_effects(&state, &wrong).is_err());
    let missing = settle_tx("beneficiary", "terms-1", "complaint", &[], 0);
    assert!(ExecutionLogic::apply_transaction_effects(&state, &missing).is_err());
    assert_eq!(escrow(&state, "terms-1").phase, "Locked");

    let right = settle_tx("beneficiary", "terms-1", "complaint", &["terms:ship it by friday"], 0);
    ExecutionLogic::apply_transaction_effects(&state, &right).unwrap();
    assert_eq!(escrow(&state, "terms-1").phase, "InDispute");

    // And it still ends.
    at(&state, DEAL_DISPUTE_TTL + 1);
    assert_closed(&state, "terms-1", EscrowStatus::Refunded);
}

#[test]
fn a_lock_without_terms_keeps_the_empty_hash_and_two_terms_are_refused() {
    let state = funded();
    seat_roster(&state, 5);
    let plain = tx("creator", "beneficiary", "escrow_lock", "no-terms", &["order:o1"], 0);
    ExecutionLogic::apply_transaction_effects(&state, &plain).unwrap();
    assert_eq!(
        escrow(&state, "no-terms").terms_hash,
        crate::modules::escrow::hash_deal_terms(b"")
    );
    let complaint = settle_tx("beneficiary", "no-terms", "complaint", &[], 0);
    ExecutionLogic::apply_transaction_effects(&state, &complaint).unwrap();

    let before = bal(&state, "creator");
    let two = tx("creator", "beneficiary", "escrow_lock", "two", &["terms:a", "terms:b"], 1);
    assert!(ExecutionLogic::apply_transaction_effects(&state, &two).is_err());
    assert!(state.get_escrow("two").is_none());
    assert_eq!(bal(&state, "creator"), before);
}

#[test]
fn the_kernel_closes_due_deals_at_block_start_and_reports_who_was_paid() {
    let state = funded();
    lock(&state, "k");
    let pre_root = state.snapshot().compute_state_root();

    let batch = OrderedBatch::new("b-due".into(), 7, vec![]).unwrap().with_timestamp(DEAL_DEFAULT_TTL + 1);
    let seq = execute_ordered_batch(&state, &batch, ExecuteOptions { parallel: false }).unwrap();
    let par = execute_ordered_batch(&state, &batch, ExecuteOptions { parallel: true }).unwrap();
    assert_eq!(seq.diff.post_state_root, par.diff.post_state_root);
    assert_ne!(seq.diff.post_state_root, pre_root);

    let creator = seq.diff.accounts.iter().find(|a| a.address == "creator").expect("creator post-image");
    assert_eq!(creator.plp_balance, START.to_string());
    let image = seq.diff.escrows_json.as_ref().unwrap();
    let parsed: Escrow = serde_json::from_str(&image[0]).unwrap();
    assert_eq!(parsed.status, EscrowStatus::Expired);

    // The input state is untouched: execution works on a copy.
    assert_eq!(escrow(&state, "k").status, EscrowStatus::Locked);
}

#[test]
fn a_batch_before_the_deadline_changes_nothing_and_timestamp_zero_never_sweeps() {
    let state = funded();
    lock(&state, "k2");
    let early = OrderedBatch::new("b-early".into(), 100, vec![]).unwrap().with_timestamp(100);
    let out = execute_ordered_batch(&state, &early, ExecuteOptions::default()).unwrap();
    assert!(out.diff.accounts.is_empty());
    let parsed: Escrow = serde_json::from_str(&out.diff.escrows_json.as_ref().unwrap()[0]).unwrap();
    assert_eq!(parsed.status, EscrowStatus::Locked);

    let legacy = OrderedBatch::new("b-zero".into(), 9, vec![]).unwrap();
    let out = execute_ordered_batch(&state, &legacy, ExecuteOptions::default()).unwrap();
    let parsed: Escrow = serde_json::from_str(&out.diff.escrows_json.as_ref().unwrap()[0]).unwrap();
    assert_eq!(parsed.lock_deadline, DEAL_DEFAULT_TTL, "timestamp 0 must not stamp deadlines");
}

#[test]
fn the_clock_survives_a_state_file_round_trip() {
    use crate::core::state_file::{load_state_file, save_state_file, state_begin_block_json};
    let dir = std::env::temp_dir().join(format!("deal-clock-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    let state = funded();
    lock(&state, "file");
    save_state_file(&path, &state).unwrap();

    state_begin_block_json(&path, DEAL_DEFAULT_TTL + 1).unwrap();
    let loaded = load_state_file(&path).unwrap();
    assert_eq!(loaded.logical_time(), DEAL_DEFAULT_TTL + 1);
    assert_eq!(loaded.get_escrow("file").unwrap().status, EscrowStatus::Expired);
    assert_eq!(loaded.get_balance(&"creator".to_string()), START);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn old_escrow_json_still_loads_and_new_fields_are_omitted_when_empty() {
    let raw = r#"{"escrow_id":"e","creator":"c","beneficiary":"b","amount":1,"asset":"PLP","purpose":"deal","status":"Locked","rules":{"outcomes":{}},"rules_hash":"","created_at":0,"expires_at":0,"lock_tx_hash":"","settle_tx_hash":""}"#;
    let e: Escrow = serde_json::from_str(raw).unwrap();
    assert_eq!((e.lock_deadline, e.stall_deadline, e.closed_at), (0, 0, 0));
    assert!(e.appellant.is_empty());
    let json = serde_json::to_value(&e).unwrap();
    for key in ["lock_deadline", "stall_deadline", "appellant", "closed_at"] {
        assert!(json.get(key).is_none(), "{key}");
    }
}

#[test]
fn one_block_cannot_move_the_clock_by_more_than_the_step_bound() {
    let state = funded();
    lock(&state, "step");
    // A producer claims a timestamp far in the future.
    state.set_logical_time(1_000);
    let touched = state.begin_block(u64::MAX / 2).unwrap();
    assert!(touched.is_empty(), "a 30-day deal must not expire off one wild timestamp");
    assert_eq!(state.logical_time(), 1_000 + DEAL_MAX_CLOCK_STEP);
    assert_eq!(escrow(&state, "step").status, EscrowStatus::Locked);

    // Genuine time passing catches up block by block.
    let mut blocks = 0;
    while escrow(&state, "step").status == EscrowStatus::Locked {
        state.begin_block(u64::MAX / 2).unwrap();
        blocks += 1;
        assert!(blocks < 20, "clock must keep advancing");
    }
    assert_eq!(escrow(&state, "step").status, EscrowStatus::Expired);
}
