//! Deal conditions: a configurable commission deducted from the beneficiary's credit.

use crate::core::asset::Asset;
use crate::core::execution::ExecutionLogic;
use crate::core::kernel::touch::{conflict_touch_set, conflict_touch_set_with_state};
use crate::core::state::{State, TREASURY_ADDRESS};
use crate::core::transaction::Transaction;
use crate::modules::contacteconomy::{PURPOSE_CONTACT, PURPOSE_DEAL};
use crate::modules::escrow::rules::AddressBindings;
use crate::modules::escrow::types::EscrowStatus;
use crate::modules::escrow::{
    deal_fee_uplp, Condition, Escrow, DEAL_PEACEFUL_HOLD, MAX_FEE_BPS_TOTAL,
};
use std::collections::HashSet;

const AMOUNT: u128 = 2_500_000_000;
const PEACEFUL: u128 = 42_000_000;
const RESERVED: u128 = 84_000_000;
const PREMIUM: u128 = RESERVED - PEACEFUL;
const COMPANY: &str = "company";

fn fee(bps: u32, to: &str) -> Condition {
    Condition::Fee { bps, recipient: to.into() }
}

fn funded() -> (State, String, String, String) {
    let state = State::new();
    let creator = "creator".to_string();
    state.set_balance(&creator, 10_000_000_000);
    (state, creator, "beneficiary".into(), "node".into())
}

fn lock(
    state: &State,
    creator: &str,
    beneficiary: &str,
    node: &str,
    amount: u128,
    id: &str,
    conditions: Vec<Condition>,
) -> Result<(), crate::error::PlatariumError> {
    state.escrow_lock_with_conditions(
        &creator.to_string(),
        id,
        beneficiary,
        node,
        amount,
        &Asset::PLP,
        PURPOSE_DEAL,
        1_000,
        0,
        "lock",
        0,
        None,
        conditions,
    )?;
    state.deal_store_terms(id, b"plain terms").unwrap();
    Ok(())
}

fn bindings(payee: &str, node: &str, majority: &[&str]) -> AddressBindings {
    AddressBindings {
        sender: String::new(),
        receiver: payee.to_string(),
        node: node.to_string(),
        treasury: TREASURY_ADDRESS.to_string(),
        burn: "burn".into(),
        volunteer_majority: majority.iter().map(|k| (*k).to_string()).collect(),
        terms: Vec::new(),
    }
}

fn settle(
    state: &State,
    who: &str,
    id: &str,
    key: &str,
    payee: &str,
    node: &str,
    majority: &[&str],
    hash: &str,
) -> Result<(), crate::error::PlatariumError> {
    state.escrow_settle(
        &who.to_string(),
        id,
        AMOUNT,
        0,
        key,
        bindings(payee, node, majority),
        hash,
        None,
    )
}

fn bal(state: &State, who: &str) -> u128 {
    state.get_balance(&who.to_string())
}

/// Mutual accept, then pay after the hold.
fn pay_peaceful(state: &State, creator: &str, beneficiary: &str, node: &str, id: &str) {
    pay_peaceful_amount(state, creator, beneficiary, node, id, AMOUNT);
}

fn pay_peaceful_amount(
    state: &State,
    creator: &str,
    beneficiary: &str,
    node: &str,
    id: &str,
    amount: u128,
) {
    let go = |who: &str, hash: &str| {
        state
            .escrow_settle(
                &who.to_string(),
                id,
                amount,
                0,
                "accept",
                bindings(beneficiary, node, &[]),
                hash,
                None,
            )
            .unwrap();
    };
    go(creator, "c");
    state.set_logical_time(10);
    go(beneficiary, "b");
    state.set_logical_time(10 + DEAL_PEACEFUL_HOLD + 1);
    go(beneficiary, "pay");
}

#[test]
fn lock_stores_conditions_and_hash() {
    let (state, creator, beneficiary, node) = funded();
    lock(&state, &creator, &beneficiary, &node, AMOUNT, "c1", vec![fee(1_000, COMPANY)]).unwrap();
    let e = state.get_escrow("c1").unwrap();
    assert_eq!(e.conditions, vec![fee(1_000, COMPANY)]);
    assert_eq!(e.conditions_hash.len(), 64);
    assert_eq!(bal(&state, &creator), 10_000_000_000 - AMOUNT);
}

#[test]
fn deal_without_conditions_is_unchanged() {
    let (state, creator, beneficiary, node) = funded();
    lock(&state, &creator, &beneficiary, &node, AMOUNT, "plain", vec![]).unwrap();
    let e = state.get_escrow("plain").unwrap();
    assert!(e.conditions.is_empty());
    assert!(e.conditions_hash.is_empty());
    pay_peaceful(&state, &creator, &beneficiary, &node, "plain");
    assert_eq!(bal(&state, &beneficiary), AMOUNT - PEACEFUL);
    assert_eq!(bal(&state, COMPANY), 0);
}

#[test]
fn peaceful_accept_deducts_commission_from_the_beneficiary_only() {
    let (state, creator, beneficiary, node) = funded();
    lock(&state, &creator, &beneficiary, &node, AMOUNT, "acc", vec![fee(1_000, COMPANY)]).unwrap();
    pay_peaceful(&state, &creator, &beneficiary, &node, "acc");
    let gross = AMOUNT - PEACEFUL;
    let commission = gross / 10;
    assert_eq!(bal(&state, COMPANY), commission);
    assert_eq!(bal(&state, &beneficiary), gross - commission);
    assert_eq!(bal(&state, &node), PEACEFUL, "node fee is not touched by conditions");
    assert_eq!(state.get_escrow("acc").unwrap().status, EscrowStatus::Released);
    assert_eq!(
        bal(&state, COMPANY) + bal(&state, &beneficiary) + bal(&state, &node),
        AMOUNT,
        "nothing created or lost"
    );
}

#[test]
fn dispute_fulfilled_deducts_commission_after_the_reserved_fee() {
    let (state, creator, beneficiary, node) = funded();
    lock(&state, &creator, &beneficiary, &node, AMOUNT, "dis", vec![fee(1_000, COMPANY)]).unwrap();
    let keys = ["v1", "v2", "v3"];
    settle(&state, &beneficiary, "dis", "dispute-fulfilled", &beneficiary, &node, &keys, "open").unwrap();
    state.set_logical_time(DEAL_PEACEFUL_HOLD + 1);
    settle(&state, &creator, "dis", "dispute-fulfilled", &beneficiary, &node, &keys, "pay").unwrap();
    let gross = AMOUNT - RESERVED;
    assert_eq!(bal(&state, COMPANY), gross / 10);
    assert_eq!(bal(&state, &beneficiary), gross - gross / 10);
    assert_eq!(bal(&state, &node), PEACEFUL);
    let volunteers = bal(&state, "v1") + bal(&state, "v2") + bal(&state, "v3");
    assert_eq!(volunteers, PREMIUM);
    assert_eq!(
        bal(&state, COMPANY) + bal(&state, &beneficiary) + bal(&state, &node) + volunteers,
        AMOUNT
    );
}

#[test]
fn refund_to_the_creator_never_pays_a_commission() {
    let (state, creator, beneficiary, node) = funded();
    let before = bal(&state, &creator);
    lock(&state, &creator, &beneficiary, &node, AMOUNT, "nf", vec![fee(1_000, COMPANY)]).unwrap();
    let keys = ["m1", "m2", "m3"];
    settle(&state, &beneficiary, "nf", "dispute-not-fulfilled", &beneficiary, &node, &keys, "open").unwrap();
    state.set_logical_time(DEAL_PEACEFUL_HOLD + 1);
    settle(&state, &beneficiary, "nf", "dispute-not-fulfilled", &beneficiary, &node, &keys, "pay").unwrap();
    assert_eq!(bal(&state, COMPANY), 0);
    assert_eq!(bal(&state, &beneficiary), 0);
    assert_eq!(bal(&state, &creator), before - RESERVED);
    assert_eq!(state.get_escrow("nf").unwrap().status, EscrowStatus::Refunded);
}

#[test]
fn several_conditions_pay_each_recipient() {
    let (state, creator, beneficiary, node) = funded();
    let conditions = vec![fee(1_000, COMPANY), fee(250, "partner"), fee(100, "treasury")];
    lock(&state, &creator, &beneficiary, &node, AMOUNT, "multi", conditions).unwrap();
    pay_peaceful(&state, &creator, &beneficiary, &node, "multi");
    let gross = AMOUNT - PEACEFUL;
    assert_eq!(bal(&state, COMPANY), gross / 10);
    assert_eq!(bal(&state, "partner"), gross * 250 / 10_000);
    assert_eq!(bal(&state, TREASURY_ADDRESS), gross * 100 / 10_000);
    let fees = bal(&state, COMPANY) + bal(&state, "partner") + bal(&state, TREASURY_ADDRESS);
    assert_eq!(bal(&state, &beneficiary), gross - fees);
}

#[test]
fn recipient_can_be_the_node() {
    let (state, creator, beneficiary, node) = funded();
    lock(&state, &creator, &beneficiary, &node, AMOUNT, "rn", vec![fee(500, "node")]).unwrap();
    pay_peaceful(&state, &creator, &beneficiary, &node, "rn");
    let gross = AMOUNT - PEACEFUL;
    assert_eq!(bal(&state, &node), PEACEFUL + gross * 500 / 10_000);
}

#[test]
fn conservation_holds_across_amounts_and_rates() {
    for (i, amount) in [
        200_000_000u128,
        333_333_333,
        999_999_999,
        2_500_000_000,
        7_777_777_777,
    ]
    .into_iter()
    .enumerate()
    {
        for bps in [1u32, 7, 333, 1_000, MAX_FEE_BPS_TOTAL] {
            let (state, creator, beneficiary, node) = funded();
            state.set_balance(&creator, 100_000_000_000);
            let id = format!("p{i}-{bps}");
            lock(&state, &creator, &beneficiary, &node, amount, &id, vec![fee(bps, COMPANY)]).unwrap();
            let peaceful = deal_fee_uplp(amount, false);
            pay_peaceful_amount(&state, &creator, &beneficiary, &node, &id, amount);
            let total = bal(&state, COMPANY) + bal(&state, &beneficiary) + bal(&state, &node);
            assert_eq!(total, amount, "amount {amount} bps {bps}");
            assert_eq!(bal(&state, &node), peaceful);
            assert!(bal(&state, COMPANY) <= (amount - peaceful) * bps as u128 / 10_000);
        }
    }
}

#[test]
fn invalid_conditions_reject_the_lock_without_debit() {
    let (state, creator, beneficiary, node) = funded();
    let before = bal(&state, &creator);
    let cases: Vec<(&str, Vec<Condition>)> = vec![
        ("zero", vec![fee(0, COMPANY)]),
        ("too-high", vec![fee(MAX_FEE_BPS_TOTAL + 1, COMPANY)]),
        ("sum", vec![fee(2_000, "a"), fee(1_500, "b")]),
        ("empty-recipient", vec![fee(100, " ")]),
        ("to-beneficiary", vec![fee(100, "beneficiary")]),
        ("to-creator", vec![fee(100, "creator")]),
    ];
    for (id, conditions) in cases {
        assert!(
            lock(&state, &creator, &beneficiary, &node, AMOUNT, id, conditions).is_err(),
            "{id} must be rejected"
        );
        assert!(state.get_escrow(id).is_none(), "{id} must not be stored");
    }
    assert_eq!(bal(&state, &creator), before);
}

#[test]
fn conditions_are_deal_only() {
    let state = State::new();
    state.set_balance(&"c".to_string(), 1_000);
    let r = state.escrow_lock_with_conditions(
        &"c".to_string(),
        "contact-1",
        "ben",
        "node",
        100,
        &Asset::PLP,
        PURPOSE_CONTACT,
        0,
        0,
        "",
        0,
        None,
        vec![fee(100, COMPANY)],
    );
    assert!(r.is_err());
    assert_eq!(state.get_balance(&"c".to_string()), 1_000);
    assert!(state.get_escrow("contact-1").is_none());
}

#[test]
fn state_root_binds_the_conditions() {
    let build = |conditions: Vec<Condition>| {
        let (state, creator, beneficiary, node) = funded();
        lock(&state, &creator, &beneficiary, &node, AMOUNT, "root", conditions).unwrap();
        state.snapshot().compute_state_root()
    };
    let none = build(vec![]);
    let ten = build(vec![fee(1_000, COMPANY)]);
    let eleven = build(vec![fee(1_100, COMPANY)]);
    let other = build(vec![fee(1_000, "elsewhere")]);
    assert_ne!(none, ten);
    assert_ne!(ten, eleven);
    assert_ne!(ten, other);
    assert_eq!(ten, build(vec![fee(1_000, COMPANY)]));
}

#[test]
fn old_escrow_json_has_no_conditions_and_new_json_omits_empty_ones() {
    let raw = r#"{"escrow_id":"e","creator":"c","beneficiary":"b","amount":1,"asset":"PLP","purpose":"contact","status":"Locked","rules":{"outcomes":{}},"rules_hash":"","created_at":0,"expires_at":0,"lock_tx_hash":"","settle_tx_hash":""}"#;
    let e: Escrow = serde_json::from_str(raw).unwrap();
    assert!(e.conditions.is_empty());
    assert!(e.conditions_hash.is_empty());
    let out = serde_json::to_value(&e).unwrap();
    assert!(out.get("conditions").is_none());
    assert!(out.get("conditions_hash").is_none());

    let (state, creator, beneficiary, node) = funded();
    lock(&state, &creator, &beneficiary, &node, AMOUNT, "j", vec![fee(1_000, COMPANY)]).unwrap();
    let json = serde_json::to_value(state.get_escrow("j").unwrap()).unwrap();
    assert_eq!(json["conditions"][0]["kind"], "fee");
    assert_eq!(json["conditions"][0]["bps"], 1_000);
    let back: Escrow = serde_json::from_value(json).unwrap();
    assert_eq!(back.conditions, vec![fee(1_000, COMPANY)]);
}

fn lock_tx(creator: &str, beneficiary: &str, node: &str, id: &str, writes: &[String]) -> Transaction {
    let mut tx = Transaction::new(
        creator.into(),
        beneficiary.into(),
        Asset::PLP,
        AMOUNT,
        0,
        0,
        HashSet::new(),
        writes.iter().cloned().collect(),
        "sig".into(),
        "sig2".into(),
    )
    .unwrap();
    tx.tx_kind = Some("escrow_lock".into());
    tx.escrow_id = Some(id.into());
    tx.purpose = Some(PURPOSE_DEAL.into());
    tx.settle_payee = Some(beneficiary.into());
    tx.settle_node = Some(node.into());
    tx.expires_at = Some(1_000);
    tx.hash = tx.compute_hash().unwrap();
    tx
}

#[test]
fn lock_tx_carries_conditions_in_writes() {
    let (state, creator, beneficiary, node) = funded();
    let writes = vec![
        "terms:ship the goods".to_string(),
        fee(1_000, COMPANY).to_write_entry(),
    ];
    let tx = lock_tx(&creator, &beneficiary, &node, "tx-1", &writes);
    ExecutionLogic::apply_transaction_effects(&state, &tx).unwrap();
    let e = state.get_escrow("tx-1").unwrap();
    assert_eq!(e.conditions, vec![fee(1_000, COMPANY)]);
    pay_peaceful(&state, &creator, &beneficiary, &node, "tx-1");
    assert_eq!(bal(&state, COMPANY), (AMOUNT - PEACEFUL) / 10);
}

#[test]
fn malformed_condition_in_a_lock_tx_is_rejected_without_debit() {
    let (state, creator, beneficiary, node) = funded();
    let before = bal(&state, &creator);
    for (n, bad) in [
        "cond:not json",
        r#"cond:{"kind":"tax","bps":10}"#,
        r#"cond:{"kind":"fee","bps":100,"recipient":"x","sneaky":true}"#,
    ]
    .into_iter()
    .enumerate()
    {
        let tx = lock_tx(&creator, &beneficiary, &node, &format!("bad-{n}"), &[bad.to_string()]);
        assert!(ExecutionLogic::apply_transaction_effects(&state, &tx).is_err(), "{bad}");
        assert!(state.get_escrow(&format!("bad-{n}")).is_none());
    }
    assert_eq!(bal(&state, &creator), before);
}

#[test]
fn conditions_are_part_of_the_signed_hash() {
    let a = lock_tx("creator", "beneficiary", "node", "h", &[fee(1_000, COMPANY).to_write_entry()]);
    let b = lock_tx("creator", "beneficiary", "node", "h", &[fee(1_001, COMPANY).to_write_entry()]);
    let c = lock_tx("creator", "beneficiary", "node", "h", &[]);
    assert_ne!(a.hash, b.hash);
    assert_ne!(a.hash, c.hash);
    // Tampering after signing breaks the hash check.
    let mut tampered = a.clone();
    tampered.writes = [fee(0, COMPANY).to_write_entry()].into_iter().collect();
    assert!(!tampered.validate_hash().unwrap());
}

#[test]
fn recipients_conflict_in_the_scheduler() {
    let (state, creator, beneficiary, node) = funded();
    let writes = vec![fee(1_000, COMPANY).to_write_entry(), fee(100, "treasury").to_write_entry()];
    let tx = lock_tx(&creator, &beneficiary, &node, "t-1", &writes);
    let lock_set = conflict_touch_set(&tx);
    assert!(lock_set.contains(COMPANY));
    assert!(!lock_set.contains("burn"));
    ExecutionLogic::apply_transaction_effects(&state, &tx).unwrap();

    let mut settle_tx = lock_tx(&creator, "DummyTo", &node, "t-1", &[]);
    settle_tx.tx_kind = Some("escrow_settle".into());
    settle_tx.settle_payee = None;
    settle_tx.settle_node = None;
    settle_tx.settle_outcome_key = Some("accept".into());
    let set = conflict_touch_set_with_state(&settle_tx, Some(&state));
    assert!(set.contains(COMPANY), "settle must conflict with the commission recipient");
    assert!(set.contains(&beneficiary));
    assert!(!set.contains(TREASURY_ADDRESS), "role sinks stay commutative");
}

#[test]
fn settler_cannot_redirect_the_commission() {
    let (state, creator, beneficiary, node) = funded();
    lock(&state, &creator, &beneficiary, &node, AMOUNT, "red", vec![fee(1_000, COMPANY)]).unwrap();
    settle(&state, &creator, "red", "accept", &beneficiary, &node, &[], "c").unwrap();
    state.set_logical_time(10);
    settle(&state, &beneficiary, "red", "accept", &beneficiary, &node, &[], "b").unwrap();
    state.set_logical_time(10 + DEAL_PEACEFUL_HOLD + 1);
    // Bindings carry no recipient for conditions; a forged treasury binding changes nothing.
    let mut forged = bindings(&beneficiary, &node, &[]);
    forged.treasury = "attacker".into();
    state
        .escrow_settle(&beneficiary, "red", AMOUNT, 0, "accept", forged, "pay", None)
        .unwrap();
    assert_eq!(bal(&state, "attacker"), 0);
    assert_eq!(bal(&state, COMPANY), (AMOUNT - PEACEFUL) / 10);
}

#[test]
fn query_json_still_reports_deal_balances_with_conditions() {
    let (state, creator, beneficiary, node) = funded();
    lock(&state, &creator, &beneficiary, &node, AMOUNT, "q", vec![fee(1_000, COMPANY)]).unwrap();
    assert_eq!(state.deal_locked_uplp(&creator), AMOUNT);
    assert_eq!(state.deal_receivable_uplp(&beneficiary), AMOUNT);
}
