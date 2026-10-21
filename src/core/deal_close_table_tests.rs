use crate::core::asset::Asset;
use crate::core::state::State;
use crate::modules::contacteconomy::PURPOSE_DEAL;
use crate::modules::escrow::rules::AddressBindings;
use crate::modules::escrow::types::EscrowStatus;
use crate::modules::escrow::DEAL_PEACEFUL_HOLD;

const AMOUNT: u128 = 2_500_000_000;
const PREMIUM: u128 = 42_000_000;

fn funded() -> (State, String, String, String) {
    let state = State::new();
    let creator = "creator".to_string();
    let beneficiary = "beneficiary".to_string();
    let node = "node".to_string();
    state.set_balance(&creator, 10_000_000_000);
    (state, creator, beneficiary, node)
}

fn lock(state: &State, c: &String, b: &str, n: &str, id: &str) {
    state
        .escrow_lock(c, id, b, n, AMOUNT, &Asset::PLP, PURPOSE_DEAL, 0, 0, "lock", 0, None)
        .unwrap();
    state.deal_store_terms(id, b"plain terms").unwrap();
}

fn b(payee: &str, node: &str) -> AddressBindings {
    AddressBindings {
        sender: String::new(),
        receiver: payee.to_string(),
        node: node.to_string(),
        treasury: String::new(),
        burn: "burn".into(),
        volunteer_majority: Vec::new(),
        terms: b"plain terms".to_vec(),
    }
}

fn maj(payee: &str, node: &str, keys: &[&str]) -> AddressBindings {
    let mut x = b(payee, node);
    x.volunteer_majority = keys.iter().map(|k| (*k).to_string()).collect();
    x
}

fn accept_both(state: &State, c: &String, ben: &String, n: &str, id: &str) {
    state.escrow_settle(c, id, AMOUNT, 0, "accept", b(ben, n), "c", None).unwrap();
    state.escrow_settle(ben, id, AMOUNT, 0, "accept", b(ben, n), "d", None).unwrap();
}

#[test]
fn lock_rejects_repeated_keys() {
    let state = State::new();
    let a = "same".to_string();
    state.set_balance(&a, AMOUNT * 2);
    assert!(state
        .escrow_lock(&a, "x", "same", "node", AMOUNT, &Asset::PLP, PURPOSE_DEAL, 0, 0, "l", 0, None)
        .is_err());
}

#[test]
fn pending_verdict_records_without_pay() {
    let (state, c, ben, n) = funded();
    lock(&state, &c, &ben, &n, "pv");
    let before_n = state.get_balance(&n);
    state
        .escrow_settle(
            &c,
            "pv",
            AMOUNT,
            0,
            "dispute-fulfilled",
            maj(&ben, &n, &["v1", "v2", "v3"]),
            "rec",
            None,
        )
        .unwrap();
    let e = state.get_escrow("pv").unwrap();
    assert_eq!(e.phase, "PendingVerdict");
    assert_eq!(e.status, EscrowStatus::Locked);
    assert_eq!(state.get_balance(&n), before_n);
    assert!(state
        .escrow_settle(&c, "pv", AMOUNT, 0, "accept", b(&ben, &n), "later", None)
        .is_err());
}

#[test]
fn appeal_on_deadline_block_then_window_after() {
    let (state, c, ben, n) = funded();
    lock(&state, &c, &ben, &n, "dl");
    accept_both(&state, &c, &ben, &n, "dl");
    let deadline = state.get_escrow("dl").unwrap().pending_deadline;
    state.set_logical_time(deadline);
    state
        .escrow_settle(&c, "dl", AMOUNT, 0, "appeal", b(&ben, &n), "a", None)
        .unwrap();
    assert_eq!(state.get_escrow("dl").unwrap().phase, "InAppeal");
}

#[test]
fn unpaid_appeal_is_rejected() {
    let state = State::new();
    let c = "creator".to_string();
    let ben = "beneficiary".to_string();
    let n = "node".to_string();
    state.set_balance(&c, AMOUNT);
    lock(&state, &c, &ben, &n, "ua");
    accept_both(&state, &c, &ben, &n, "ua");
    assert_eq!(state.get_balance(&c), 0);
    assert!(state
        .escrow_settle(&c, "ua", AMOUNT, 0, "appeal", b(&ben, &n), "a", None)
        .is_err());
}

#[test]
fn unseated_appeal_cannot_close() {
    let (state, c, ben, n) = funded();
    state.set_balance(&c, 10_000_000_000 + PREMIUM);
    lock(&state, &c, &ben, &n, "us");
    accept_both(&state, &c, &ben, &n, "us");
    state
        .escrow_settle(&c, "us", AMOUNT, 0, "appeal", b(&ben, &n), "a", None)
        .unwrap();
    assert!(state
        .escrow_settle(
            &c,
            "us",
            AMOUNT,
            0,
            "appeal-fulfilled",
            maj(&ben, &n, &["a1", "a2", "a3"]),
            "pay",
            None,
        )
        .is_err());
}

#[test]
fn cancel_window_returns_principal() {
    let (state, c, ben, n) = funded();
    let before = state.get_balance(&c);
    lock(&state, &c, &ben, &n, "cw");
    state.escrow_settle(&c, "cw", AMOUNT, 0, "cancel", b(&ben, &n), "1", None).unwrap();
    state.escrow_settle(&ben, "cw", AMOUNT, 0, "cancel", b(&ben, &n), "2", None).unwrap();
    let deadline = state.get_escrow("cw").unwrap().pending_deadline;
    state.set_logical_time(deadline);
    state.apply_deal_windows().unwrap();
    assert_eq!(state.get_escrow("cw").unwrap().status, EscrowStatus::Locked);
    state.set_logical_time(deadline + 1);
    state.apply_deal_windows().unwrap();
    assert_eq!(state.get_balance(&c), before);
    assert_eq!(state.get_balance(&n), 0);
    assert_eq!(state.get_escrow("cw").unwrap().status, EscrowStatus::Refunded);
}

#[test]
fn unresolved_second_panel_returns_lock() {
    let (state, c, ben, n) = funded();
    let before = state.get_balance(&c);
    lock(&state, &c, &ben, &n, "ur");
    state
        .escrow_settle(&c, "ur", AMOUNT, 0, "panel-no-result", b(&ben, &n), "nr1", None)
        .unwrap();
    state
        .escrow_settle(
            &c,
            "ur",
            AMOUNT,
            0,
            "seat-second-panel",
            maj(&ben, &n, &["q1", "q2", "q3", "q4", "q5"]),
            "seat",
            None,
        )
        .unwrap();
    state
        .escrow_settle(&c, "ur", AMOUNT, 0, "panel-no-result", b(&ben, &n), "nr2", None)
        .unwrap();
    state
        .escrow_settle(&c, "ur", AMOUNT, 0, "dispute-unresolved", b(&ben, &n), "u", None)
        .unwrap();
    assert_eq!(state.get_balance(&c), before);
    assert_eq!(state.get_balance(&n), 0);
    assert_eq!(state.get_escrow("ur").unwrap().status, EscrowStatus::Refunded);
}

#[test]
fn appeal_close_table_accept_not_fulfilled() {
    let (state, c, ben, n) = funded();
    state.set_balance(&c, 10_000_000_000 + PREMIUM);
    let start = state.get_balance(&c);
    lock(&state, &c, &ben, &n, "ac");
    accept_both(&state, &c, &ben, &n, "ac");
    state
        .escrow_settle(&c, "ac", AMOUNT, 0, "appeal", b(&ben, &n), "a", None)
        .unwrap();
    let keys = ["n1", "n2", "n3", "n4", "n5"];
    state
        .escrow_settle(
            &c,
            "ac",
            AMOUNT,
            0,
            "appeal-not-fulfilled",
            maj(&ben, &n, &keys),
            "close",
            None,
        )
        .unwrap();
    assert_eq!(state.get_balance(&c), start - AMOUNT - PREMIUM + (AMOUNT - 42_000_000));
    assert_eq!(state.get_balance(&n), 42_000_000);
    let share = PREMIUM / 5;
    for k in keys {
        assert_eq!(state.get_balance(&k.to_string()), share);
    }
}

#[test]
fn appeal_agrees_with_first_verdict() {
    let (state, c, ben, n) = funded();
    state.set_balance(&c, 10_000_000_000 + PREMIUM);
    lock(&state, &c, &ben, &n, "ag");
    state
        .escrow_settle(
            &c,
            "ag",
            AMOUNT,
            0,
            "dispute-fulfilled",
            maj(&ben, &n, &["v1", "v2", "v3"]),
            "v",
            None,
        )
        .unwrap();
    state
        .escrow_settle(&c, "ag", AMOUNT, 0, "appeal", b(&ben, &n), "a", None)
        .unwrap();
    let keys = ["n1", "n2", "n3", "n4", "n5"];
    state
        .escrow_settle(
            &c,
            "ag",
            AMOUNT,
            0,
            "appeal-fulfilled",
            maj(&ben, &n, &keys),
            "close",
            None,
        )
        .unwrap();
    assert_eq!(state.get_balance(&n), 42_000_000);
    assert_eq!(state.get_balance(&ben), AMOUNT - 84_000_000);
    let first_share = PREMIUM / 3;
    assert_eq!(state.get_balance(&"v1".to_string()), first_share);
    let appeal_share = PREMIUM / 5;
    assert_eq!(state.get_balance(&"n1".to_string()), appeal_share);
}

#[test]
fn hold_is_height_not_seconds() {
    assert_eq!(DEAL_PEACEFUL_HOLD, 86_400);
}
