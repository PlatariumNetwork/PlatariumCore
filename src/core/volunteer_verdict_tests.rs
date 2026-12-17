//! Volunteer verdicts end to end, through the same transaction path the network uses.
//!
//! Real keys sign real votes. The tests try to cheat in every way a party could: invent
//! judges, reuse votes, swap panels, and stall. Money must end up where the signed
//! votes say, and nowhere else.

use crate::core::asset::Asset;
use crate::core::execution::ExecutionLogic;
use crate::core::state::State;
use crate::core::transaction::Transaction;
use crate::error::PlatariumError;
use crate::modules::contacteconomy::PURPOSE_DEAL;
use crate::modules::escrow::rules::AddressBindings;
use crate::modules::escrow::types::EscrowStatus;
use crate::modules::escrow::verdict::test_support::Volunteer;
use crate::modules::escrow::verdict::{SignedVote, Stage, Verdict};
use crate::modules::escrow::{
    Escrow, DEAL_DISPUTE_TTL, DEAL_PEACEFUL_HOLD, DEAL_VOTE_WINDOW, PURPOSE_VOLUNTEER,
    VOLUNTEER_BOND_UPLP, VOLUNTEER_MATURITY, VOLUNTEER_MIN_BOND_UPLP, VOLUNTEER_SLASH_UPLP,
};
use std::collections::HashSet;

const AMOUNT: u128 = 2_500_000_000;
const PEACEFUL: u128 = 42_000_000;
const RESERVED: u128 = 84_000_000;
const PREMIUM: u128 = RESERVED - PEACEFUL;
const START: u128 = 10_000_000_000;
const TERMS: &str = "ship it by friday";
const T0: u64 = 1_000_000;
const DAY: u64 = 86_400;

type Res = Result<(), PlatariumError>;

fn at(state: &State, t: u64) {
    state.set_logical_time(t.saturating_sub(1).max(state.logical_time()));
    state.begin_block(t).unwrap();
}

fn bal(state: &State, who: &str) -> u128 {
    state.get_balance(&who.to_string())
}

fn escrow(state: &State, id: &str) -> Escrow {
    state.get_escrow(id).unwrap()
}

fn vols(n: u8) -> Vec<Volunteer> {
    (1..=n).map(Volunteer::new).collect()
}

fn find<'a>(vs: &'a [Volunteer], address: &str) -> &'a Volunteer {
    vs.iter().find(|v| v.address == address).expect("panel member is a known volunteer")
}

/// Bond every volunteer: a real locked escrow per wallet, the same way a bond tx does.
fn bond_all(state: &State, vs: &[Volunteer]) {
    for v in vs {
        state.set_balance(&v.address, VOLUNTEER_BOND_UPLP);
        bond(state, &v.address, 1).unwrap();
    }
}

fn bond(state: &State, addr: &str, suffix: u32) -> Res {
    state.escrow_lock(
        &addr.to_string(),
        &format!("volunteer-bond:{addr}:{suffix}"),
        addr,
        "",
        VOLUNTEER_BOND_UPLP,
        &Asset::PLP,
        PURPOSE_VOLUNTEER,
        0,
        0,
        "bond",
        0,
        None,
    )
}

fn unbond(state: &State, addr: &str, suffix: u32) -> Res {
    let id = format!("volunteer-bond:{addr}:{suffix}");
    let b = AddressBindings {
        sender: String::new(),
        receiver: addr.to_string(),
        node: String::new(),
        treasury: "treasury".into(),
        burn: "burn".into(),
        volunteer_majority: Vec::new(),
        terms: Vec::new(),
    };
    // A bond may have been cut by slashing, so the tx names what is left in it.
    let left = state.get_escrow(&id).map(|e| e.amount).unwrap_or(VOLUNTEER_BOND_UPLP);
    state.escrow_settle(&addr.to_string(), &id, left, 0, "unbond", b, "unbond", None)
}

fn tx(from: &str, kind: &str, id: &str, key: Option<&str>, writes: Vec<String>, state: &State) -> Transaction {
    let mut t = Transaction::new(
        from.into(),
        "creator".into(),
        Asset::PLP,
        AMOUNT,
        0,
        state.get_nonce(&from.to_string()),
        HashSet::new(),
        writes.into_iter().collect(),
        "sig".into(),
        "sig2".into(),
    )
    .unwrap();
    t.tx_kind = Some(kind.into());
    t.escrow_id = Some(id.into());
    t.purpose = Some(PURPOSE_DEAL.into());
    t.settle_payee = Some("beneficiary".into());
    t.settle_node = Some("node".into());
    t.settle_outcome_key = key.map(str::to_string);
    t.hash = t.compute_hash().unwrap();
    t
}

fn terms_write() -> Vec<String> {
    vec![format!("terms:{TERMS}")]
}

fn lock_deal(state: &State, id: &str) {
    let t = tx("creator", "escrow_lock", id, None, terms_write(), state);
    ExecutionLogic::apply_transaction_effects(state, &t).unwrap();
}

/// One volunteer casts their vote on chain, in their own tx.
/// A volunteer knows the terms and nothing else about the deal, so a cast names no amount
/// (1 μPLP only because a tx cannot carry zero) and no parties.
fn cast(state: &State, voter: &str, id: &str, write: &str) -> Res {
    let mut t = tx(voter, "escrow_settle", id, Some("cast"), vec![write.to_string()], state);
    t.amount = 1;
    t.to = voter.to_string();
    t.settle_payee = None;
    t.settle_node = None;
    t.hash = t.compute_hash().unwrap();
    ExecutionLogic::apply_transaction_effects(state, &t)
}

/// A settle as a party sends it. Votes in `writes` are first cast by their own volunteers,
/// the way they would be on the network; the first cast that Core refuses ends the call.
fn settle(state: &State, from: &str, id: &str, key: &str, writes: Vec<String>) -> Res {
    let (vote_writes, mut writes): (Vec<String>, Vec<String>) =
        writes.into_iter().partition(|w| w.starts_with("vote:"));
    for w in &vote_writes {
        let voter = w.split(':').nth(2).unwrap().to_string();
        cast(state, &voter, id, w)?;
    }
    writes.extend(terms_write());
    let t = tx(from, "escrow_settle", id, Some(key), writes, state);
    ExecutionLogic::apply_transaction_effects(state, &t)
}

fn votes(
    state: &State,
    vs: &[Volunteer],
    id: &str,
    stage: Stage,
    cast: &[(&str, Verdict)],
) -> Vec<String> {
    let terms_hash = escrow(state, id).terms_hash;
    cast.iter()
        .map(|(addr, verdict)| find(vs, addr).vote(id, &terms_hash, stage, *verdict).to_write())
        .collect()
}

fn panel(state: &State, id: &str, stage: Stage) -> Vec<String> {
    let e = escrow(state, id);
    match stage {
        Stage::First => e.first_panel,
        Stage::Second => e.second_panel,
        Stage::Appeal => e.appeal_panel,
    }
}

fn five_cast(panel: &[String], winners: usize, verdict: Verdict) -> Vec<(String, Verdict)> {
    let other = if verdict == Verdict::Fulfilled { Verdict::NotFulfilled } else { Verdict::Fulfilled };
    panel
        .iter()
        .enumerate()
        .map(|(i, a)| (a.clone(), if i < winners { verdict } else { other }))
        .collect()
}

fn cast_refs(cast: &[(String, Verdict)]) -> Vec<(&str, Verdict)> {
    cast.iter().map(|(a, v)| (a.as_str(), *v)).collect()
}

/// A deal with a roster behind it, locked and complained about at `T0`.
fn disputed(n_volunteers: u8) -> (State, Vec<Volunteer>) {
    let state = State::new();
    state.set_balance(&"creator".to_string(), START + PREMIUM * 2);
    let vs = vols(n_volunteers);
    bond_all(&state, &vs);
    at(&state, T0);
    lock_deal(&state, "d1");
    settle(&state, "beneficiary", "d1", "complaint", vec![]).unwrap();
    (state, vs)
}

// --- Roster ---------------------------------------------------------------------------

#[test]
fn a_bond_is_exact_unique_and_owned_by_the_sender() {
    let state = State::new();
    let v = Volunteer::new(1);
    state.set_balance(&v.address, VOLUNTEER_BOND_UPLP * 3);

    let lock = |id: &str, amount: u128| {
        state.escrow_lock(
            &v.address, id, &v.address, "", amount, &Asset::PLP, PURPOSE_VOLUNTEER, 0, 0, "b", 0, None,
        )
    };
    assert!(lock(&format!("volunteer-bond:{}:1", v.address), VOLUNTEER_BOND_UPLP - 1).is_err());
    assert!(lock("volunteer-bond:someone-else:1", VOLUNTEER_BOND_UPLP).is_err());
    assert!(lock("not-a-bond", VOLUNTEER_BOND_UPLP).is_err());
    assert!(state.volunteer_roster().is_empty());

    lock(&format!("volunteer-bond:{}:1", v.address), VOLUNTEER_BOND_UPLP).unwrap();
    assert_eq!(state.volunteer_roster(), vec![v.address.clone()]);
    assert_eq!(bal(&state, &v.address), VOLUNTEER_BOND_UPLP * 2);
    assert!(
        lock(&format!("volunteer-bond:{}:2", v.address), VOLUNTEER_BOND_UPLP).is_err(),
        "one live bond per wallet"
    );
}

#[test]
fn unbond_returns_the_bond_to_its_owner_only_and_leaves_the_roster() {
    let state = State::new();
    let (a, b) = (Volunteer::new(1), Volunteer::new(2));
    for v in [&a, &b] {
        state.set_balance(&v.address, VOLUNTEER_BOND_UPLP);
        bond(&state, &v.address, 1).unwrap();
    }
    assert_eq!(bal(&state, &a.address), 0);

    // b cannot pull a's bond out.
    let steal = AddressBindings {
        receiver: a.address.clone(),
        burn: "burn".into(),
        treasury: "treasury".into(),
        ..Default::default()
    };
    assert!(state
        .escrow_settle(
            &b.address,
            &format!("volunteer-bond:{}:1", a.address),
            VOLUNTEER_BOND_UPLP,
            0,
            "unbond",
            steal,
            "steal",
            None,
        )
        .is_err());
    assert_eq!(state.volunteer_roster().len(), 2);

    unbond(&state, &a.address, 1).unwrap();
    assert_eq!(bal(&state, &a.address), VOLUNTEER_BOND_UPLP);
    assert_eq!(state.volunteer_roster(), vec![b.address.clone()]);

    // Out and back in with a fresh id.
    bond(&state, &a.address, 2).unwrap();
    assert_eq!(state.volunteer_roster().len(), 2);
}

// --- Seating --------------------------------------------------------------------------

#[test]
fn a_complaint_needs_five_eligible_volunteers_and_changes_nothing_without_them() {
    let state = State::new();
    state.set_balance(&"creator".to_string(), START);
    bond_all(&state, &vols(4));
    at(&state, T0);
    lock_deal(&state, "d1");
    assert!(settle(&state, "beneficiary", "d1", "complaint", vec![]).is_err());
    let e = escrow(&state, "d1");
    assert_eq!((e.phase.as_str(), e.complained), ("Locked", false));
    assert!(e.first_panel.is_empty());
}

#[test]
fn the_panel_never_includes_the_parties_or_the_node() {
    let state = State::new();
    state.set_balance(&"creator".to_string(), START);
    // The parties and the node are also bonded volunteers, plus exactly five others.
    for who in ["creator", "beneficiary", "node"] {
        state.set_balance(&who.to_string(), VOLUNTEER_BOND_UPLP);
        bond(&state, who, 1).unwrap();
    }
    let others = vols(5);
    bond_all(&state, &others);
    state.set_balance(&"creator".to_string(), START);
    at(&state, T0);
    lock_deal(&state, "d1");
    settle(&state, "beneficiary", "d1", "complaint", vec![]).unwrap();

    let first = panel(&state, "d1", Stage::First);
    assert_eq!(first.len(), 5);
    for banned in ["creator", "beneficiary", "node"] {
        assert!(!first.iter().any(|k| k == banned), "{banned} must not judge their own deal");
    }
    for v in &others {
        assert!(first.contains(&v.address));
    }
}

#[test]
fn the_same_deal_and_roster_always_seat_the_same_panel() {
    let (a, _) = disputed(9);
    let (b, _) = disputed(9);
    assert_eq!(panel(&a, "d1", Stage::First), panel(&b, "d1", Stage::First));
    assert_eq!(a.snapshot().compute_state_root(), b.snapshot().compute_state_root());
}

// --- First verdict ---------------------------------------------------------------------

#[test]
fn three_signed_votes_decide_and_only_the_winning_side_is_paid() {
    let (state, vs) = disputed(8);
    let p = panel(&state, "d1", Stage::First);
    let cast = five_cast(&p, 3, Verdict::Fulfilled);
    let writes = votes(&state, &vs, "d1", Stage::First, &cast_refs(&cast));

    at(&state, T0 + 100);
    // Either party can carry the verdict. The beneficiary wins here, the creator carries it.
    settle(&state, "creator", "d1", "dispute-fulfilled", writes).unwrap();
    let e = escrow(&state, "d1");
    assert_eq!(e.phase, "PendingVerdict");
    assert_eq!(e.status, EscrowStatus::Locked);
    let winners: Vec<String> = p[..3].to_vec();
    let mut expected = winners.clone();
    expected.sort();
    assert_eq!(e.volunteer_majority, expected);

    // Nothing is paid until the appeal hold runs out.
    assert_eq!(bal(&state, "beneficiary"), 0);
    at(&state, T0 + 100 + DEAL_PEACEFUL_HOLD + 1);

    let e = escrow(&state, "d1");
    assert_eq!(e.status, EscrowStatus::Released);
    assert_eq!(bal(&state, "node"), PEACEFUL);
    assert_eq!(bal(&state, "beneficiary"), AMOUNT - RESERVED);
    for w in &winners {
        assert_eq!(bal(&state, w), VOLUNTEER_BOND_UPLP * 0 + PREMIUM / 3, "winner {w}");
    }
    for loser in &p[3..] {
        assert_eq!(bal(&state, loser), 0, "the losing side earns nothing");
    }
    let paid: u128 = bal(&state, "node")
        + bal(&state, "beneficiary")
        + p.iter().map(|a| bal(&state, a)).sum::<u128>();
    assert_eq!(paid, AMOUNT, "every μPLP of the lock is accounted for");
}

#[test]
fn the_not_fulfilled_verdict_refunds_the_creator_less_the_dispute_fee() {
    let (state, vs) = disputed(6);
    let p = panel(&state, "d1", Stage::First);
    let cast = five_cast(&p, 4, Verdict::NotFulfilled);
    let writes = votes(&state, &vs, "d1", Stage::First, &cast_refs(&cast));
    at(&state, T0 + 50);
    settle(&state, "beneficiary", "d1", "dispute-not-fulfilled", writes).unwrap();
    at(&state, T0 + 50 + DEAL_PEACEFUL_HOLD + 1);
    assert_eq!(escrow(&state, "d1").status, EscrowStatus::Refunded);
    assert_eq!(bal(&state, "creator"), START + PREMIUM * 2 - AMOUNT + (AMOUNT - RESERVED));
    assert_eq!(bal(&state, "beneficiary"), 0);
    assert_eq!(bal(&state, "node"), PEACEFUL);
}

#[test]
fn a_party_cannot_invent_judges() {
    let (state, vs) = disputed(8);
    let p = panel(&state, "d1", Stage::First);

    // Keys the party controls, signed correctly, but never seated.
    let sybils: Vec<Volunteer> = (11..=20).map(Volunteer::new).collect();
    let terms_hash = escrow(&state, "d1").terms_hash;
    let fake: Vec<String> = sybils[..3]
        .iter()
        .map(|v| v.vote("d1", &terms_hash, Stage::First, Verdict::Fulfilled).to_write())
        .collect();
    assert!(settle(&state, "beneficiary", "d1", "dispute-fulfilled", fake).is_err());

    // Party-supplied keys on the old path carry no weight on a signed deal.
    let named = AddressBindings {
        sender: String::new(),
        receiver: "beneficiary".into(),
        node: "node".into(),
        treasury: "treasury".into(),
        burn: "burn".into(),
        volunteer_majority: sybils.iter().take(3).map(|v| v.address.clone()).collect(),
        terms: TERMS.as_bytes().to_vec(),
    };
    assert!(state
        .escrow_settle(&"beneficiary".to_string(), "d1", AMOUNT, 0, "dispute-fulfilled", named, "x", None)
        .is_err());

    // One real vote plus two sybils is still an outsider in the set.
    let mut mixed = votes(&state, &vs, "d1", Stage::First, &[(&p[0], Verdict::Fulfilled)]);
    mixed.extend(sybils[..2].iter().map(|v| v.vote("d1", &terms_hash, Stage::First, Verdict::Fulfilled).to_write()));
    assert!(settle(&state, "beneficiary", "d1", "dispute-fulfilled", mixed).is_err());
    assert_eq!(escrow(&state, "d1").phase, "InDispute");
}

#[test]
fn two_votes_a_split_panel_and_the_wrong_outcome_do_not_decide() {
    let (state, vs) = disputed(8);
    let p = panel(&state, "d1", Stage::First);

    let two = votes(&state, &vs, "d1", Stage::First, &[(&p[0], Verdict::Fulfilled), (&p[1], Verdict::Fulfilled)]);
    assert!(settle(&state, "creator", "d1", "dispute-fulfilled", two).is_err());

    let split = votes(
        &state,
        &vs,
        "d1",
        Stage::First,
        &[
            (&p[0], Verdict::Fulfilled),
            (&p[1], Verdict::Fulfilled),
            (&p[2], Verdict::NotFulfilled),
            (&p[3], Verdict::NotFulfilled),
        ],
    );
    assert!(settle(&state, "creator", "d1", "dispute-fulfilled", split.clone()).is_err());
    assert!(settle(&state, "creator", "d1", "dispute-not-fulfilled", split).is_err());

    // The panel voted fulfilled; asking Core to record not-fulfilled is refused.
    let cast = five_cast(&p, 3, Verdict::Fulfilled);
    let three = votes(&state, &vs, "d1", Stage::First, &cast_refs(&cast));
    assert!(settle(&state, "creator", "d1", "dispute-not-fulfilled", three).is_err());
    assert_eq!(escrow(&state, "d1").phase, "InDispute");
}

#[test]
fn a_vote_cannot_be_moved_to_another_deal_stage_or_verdict() {
    let (state, vs) = disputed(8);
    let p = panel(&state, "d1", Stage::First);
    let terms_hash = escrow(&state, "d1").terms_hash;

    // A vote signed for a different deal.
    let elsewhere: Vec<String> = p[..3]
        .iter()
        .map(|a| find(&vs, a).vote("another-deal", &terms_hash, Stage::First, Verdict::Fulfilled).to_write())
        .collect();
    assert!(settle(&state, "creator", "d1", "dispute-fulfilled", elsewhere).is_err());

    // Votes signed for the appeal stage do not count in the first instance.
    let appeal_stage: Vec<String> = p[..3]
        .iter()
        .map(|a| find(&vs, a).vote("d1", &terms_hash, Stage::Appeal, Verdict::Fulfilled).to_write())
        .collect();
    assert!(settle(&state, "creator", "d1", "dispute-fulfilled", appeal_stage).is_err());

    // Flipping a signed vote's verdict breaks the signature.
    let honest: SignedVote = find(&vs, &p[0]).vote("d1", &terms_hash, Stage::First, Verdict::NotFulfilled);
    let mut flipped = vec![honest.to_write().replace(":not-fulfilled:", ":fulfilled:")];
    for a in &p[1..3] {
        flipped.push(find(&vs, a).vote("d1", &terms_hash, Stage::First, Verdict::Fulfilled).to_write());
    }
    assert!(settle(&state, "creator", "d1", "dispute-fulfilled", flipped).is_err());

    // Garbage in the vote entries fails the tx instead of being skipped.
    assert!(settle(&state, "creator", "d1", "dispute-fulfilled", vec!["vote:first:oops".into()]).is_err());
}

#[test]
fn a_verdict_cannot_be_recorded_before_any_complaint() {
    let state = State::new();
    state.set_balance(&"creator".to_string(), START);
    let vs = vols(8);
    bond_all(&state, &vs);
    at(&state, T0);
    lock_deal(&state, "d1");
    let terms_hash = escrow(&state, "d1").terms_hash;
    let early: Vec<String> = vs[..3]
        .iter()
        .map(|v| v.vote("d1", &terms_hash, Stage::First, Verdict::Fulfilled).to_write())
        .collect();
    assert!(settle(&state, "creator", "d1", "dispute-fulfilled", early).is_err());
    assert_eq!(escrow(&state, "d1").phase, "Locked");
}

// --- Silent panels ---------------------------------------------------------------------

#[test]
fn a_panel_is_silent_only_after_its_window_and_a_redraw_excludes_the_first_panel() {
    let (state, vs) = disputed(12);
    let first = panel(&state, "d1", Stage::First);

    assert!(settle(&state, "creator", "d1", "panel-no-result", vec![]).is_err(), "window still open");
    at(&state, T0 + DEAL_VOTE_WINDOW);
    assert!(settle(&state, "creator", "d1", "panel-no-result", vec![]).is_err(), "deadline itself is inside");
    at(&state, T0 + DEAL_VOTE_WINDOW + 1);
    settle(&state, "creator", "d1", "panel-no-result", vec![]).unwrap();

    // A silent first panel can no longer decide, even with valid votes.
    let cast = five_cast(&first, 3, Verdict::Fulfilled);
    let late = votes(&state, &vs, "d1", Stage::First, &cast_refs(&cast));
    assert!(settle(&state, "creator", "d1", "dispute-fulfilled", late).is_err());

    settle(&state, "creator", "d1", "seat-second-panel", vec![]).unwrap();
    let second = panel(&state, "d1", Stage::Second);
    assert_eq!(second.len(), 5);
    assert!(second.iter().all(|k| !first.contains(k)), "the redraw shares nobody with the first panel");
    assert!(!escrow(&state, "d1").panel_no_result, "the new panel starts fresh");

    // Second-panel votes decide; first-panel votes do not.
    let cast2 = five_cast(&second, 3, Verdict::NotFulfilled);
    let good = votes(&state, &vs, "d1", Stage::Second, &cast_refs(&cast2));
    let stale = votes(&state, &vs, "d1", Stage::First, &cast_refs(&cast));
    assert!(settle(&state, "creator", "d1", "dispute-not-fulfilled", stale).is_err());
    settle(&state, "creator", "d1", "dispute-not-fulfilled", good).unwrap();
    assert_eq!(escrow(&state, "d1").pending_outcome, "dispute-not-fulfilled");
}

#[test]
fn a_redraw_needs_five_fresh_volunteers() {
    let (state, _vs) = disputed(8); // 5 seated, only 3 left
    at(&state, T0 + DEAL_VOTE_WINDOW + 1);
    settle(&state, "creator", "d1", "panel-no-result", vec![]).unwrap();
    assert!(settle(&state, "creator", "d1", "seat-second-panel", vec![]).is_err());
    assert!(escrow(&state, "d1").second_panel.is_empty());
}

#[test]
fn two_silent_panels_end_in_a_full_refund_to_the_creator() {
    let (state, _vs) = disputed(12);
    let t1 = T0 + DEAL_VOTE_WINDOW + 1;
    at(&state, t1);
    settle(&state, "creator", "d1", "panel-no-result", vec![]).unwrap();
    settle(&state, "creator", "d1", "seat-second-panel", vec![]).unwrap();

    // Declaring the second panel silent is refused until its own window has passed.
    assert!(settle(&state, "creator", "d1", "panel-no-result", vec![]).is_err());
    assert!(settle(&state, "creator", "d1", "dispute-unresolved", vec![]).is_err());
    let t2 = t1 + DEAL_VOTE_WINDOW + 1;
    assert!(t2 < T0 + DEAL_DISPUTE_TTL, "the redraw fits before the complaint deadline");
    at(&state, t2);
    settle(&state, "creator", "d1", "panel-no-result", vec![]).unwrap();
    settle(&state, "creator", "d1", "dispute-unresolved", vec![]).unwrap();

    let e = escrow(&state, "d1");
    assert_eq!(e.status, EscrowStatus::Refunded);
    assert_eq!(bal(&state, "creator"), START + PREMIUM * 2, "no fee is kept for a silent panel");
    assert_eq!(bal(&state, "node"), 0);
}

#[test]
fn a_panel_that_never_answers_cannot_trap_the_deal() {
    let (state, _vs) = disputed(8);
    at(&state, T0 + DEAL_DISPUTE_TTL + 1);
    assert_eq!(escrow(&state, "d1").status, EscrowStatus::Refunded);
    assert_eq!(bal(&state, "creator"), START + PREMIUM * 2);
}

// --- Appeal ----------------------------------------------------------------------------

#[test]
fn an_appeal_seats_fresh_judges_and_the_appeal_panel_can_overturn() {
    let (state, vs) = disputed(14);
    let first = panel(&state, "d1", Stage::First);
    let cast = five_cast(&first, 3, Verdict::Fulfilled);
    at(&state, T0 + 100);
    settle(&state, "creator", "d1", "dispute-fulfilled", votes(&state, &vs, "d1", Stage::First, &cast_refs(&cast)))
        .unwrap();

    // The creator lost and appeals, paying the appeal fee out of spendable PLP.
    let before_appeal = bal(&state, "creator");
    at(&state, T0 + 200);
    settle(&state, "creator", "d1", "appeal", vec![]).unwrap();
    assert_eq!(bal(&state, "creator"), before_appeal - PREMIUM);
    let appeal = panel(&state, "d1", Stage::Appeal);
    assert_eq!(appeal.len(), 5);
    assert!(appeal.iter().all(|k| !first.contains(k)), "appeal judges are new");

    // First-panel votes do nothing at the appeal stage; appeal votes overturn.
    let stale = votes(&state, &vs, "d1", Stage::First, &cast_refs(&five_cast(&first, 3, Verdict::NotFulfilled)));
    assert!(settle(&state, "creator", "d1", "appeal-not-fulfilled", stale).is_err());
    let acast = five_cast(&appeal, 4, Verdict::NotFulfilled);
    let awrites = votes(&state, &vs, "d1", Stage::Appeal, &cast_refs(&acast));
    settle(&state, "creator", "d1", "appeal-not-fulfilled", awrites).unwrap();

    let e = escrow(&state, "d1");
    assert_eq!(e.status, EscrowStatus::Refunded);
    assert_eq!(bal(&state, "node"), PEACEFUL);
    assert_eq!(bal(&state, "creator"), before_appeal - PREMIUM + (AMOUNT - PEACEFUL));
    assert_eq!(bal(&state, "beneficiary"), 0);
    for a in &appeal[..4] {
        assert_eq!(bal(&state, a), PREMIUM / 4, "appeal winners split the appeal fee");
    }
    assert_eq!(bal(&state, &appeal[4]), 0);
    for k in &first {
        assert_eq!(bal(&state, k), 0, "an overturned panel is not paid");
    }
}

#[test]
fn an_appeal_that_cannot_seat_five_new_judges_is_refused_and_costs_nothing() {
    let (state, vs) = disputed(8); // 5 first-panel + 3 spare
    let first = panel(&state, "d1", Stage::First);
    let cast = five_cast(&first, 3, Verdict::Fulfilled);
    at(&state, T0 + 100);
    settle(&state, "creator", "d1", "dispute-fulfilled", votes(&state, &vs, "d1", Stage::First, &cast_refs(&cast)))
        .unwrap();
    let before = bal(&state, "creator");
    assert!(settle(&state, "creator", "d1", "appeal", vec![]).is_err());
    assert_eq!(bal(&state, "creator"), before);
    assert!(!escrow(&state, "d1").appealed);
}

#[test]
fn a_silent_appeal_panel_falls_back_to_the_first_verdict_and_returns_the_fee() {
    let (state, vs) = disputed(14);
    let first = panel(&state, "d1", Stage::First);
    let cast = five_cast(&first, 3, Verdict::Fulfilled);
    at(&state, T0 + 100);
    settle(&state, "creator", "d1", "dispute-fulfilled", votes(&state, &vs, "d1", Stage::First, &cast_refs(&cast)))
        .unwrap();
    let before = bal(&state, "creator");
    at(&state, T0 + 200);
    settle(&state, "creator", "d1", "appeal", vec![]).unwrap();
    at(&state, T0 + 200 + DEAL_DISPUTE_TTL + 1);
    let e = escrow(&state, "d1");
    assert_eq!(e.status, EscrowStatus::Released);
    assert_eq!(bal(&state, "creator"), before, "the appeal fee came back");
    assert_eq!(bal(&state, "beneficiary"), AMOUNT - RESERVED);
}

// --- Bonds and open deals --------------------------------------------------------------

#[test]
fn a_seated_volunteer_cannot_unbond_until_the_deal_closes() {
    let (state, vs) = disputed(8);
    let first = panel(&state, "d1", Stage::First);
    let seated = first[0].clone();
    let spare = vs.iter().map(|v| v.address.clone()).find(|a| !first.contains(a)).unwrap();

    assert!(unbond(&state, &seated, 1).is_err(), "seated on an open deal");
    unbond(&state, &spare, 1).unwrap();

    at(&state, T0 + DEAL_DISPUTE_TTL + 1); // the deal closes on its own
    unbond(&state, &seated, 1).unwrap();
    assert_eq!(
        bal(&state, &seated),
        VOLUNTEER_BOND_UPLP - VOLUNTEER_SLASH_UPLP,
        "the panel never voted, so the seated volunteer got back a bond cut by one slash"
    );
}

// --- Compatibility ---------------------------------------------------------------------

#[test]
fn deals_that_predate_signed_verdicts_keep_the_old_path() {
    // Locked straight into state (not by a tx): no flag, party-supplied keys still work.
    let state = State::new();
    state.set_balance(&"creator".to_string(), START + PREMIUM);
    state
        .escrow_lock(
            &"creator".to_string(), "legacy", "beneficiary", "node", AMOUNT, &Asset::PLP,
            PURPOSE_DEAL, 0, 0, "lock", 0, None,
        )
        .unwrap();
    assert!(!escrow(&state, "legacy").signed_verdicts);
    let keys = AddressBindings {
        receiver: "beneficiary".into(),
        node: "node".into(),
        treasury: "treasury".into(),
        burn: "burn".into(),
        volunteer_majority: vec!["k1".into(), "k2".into(), "k3".into()],
        ..Default::default()
    };
    state
        .escrow_settle(&"creator".to_string(), "legacy", AMOUNT, 0, "dispute-fulfilled", keys, "v", None)
        .unwrap();
    assert_eq!(escrow(&state, "legacy").phase, "PendingVerdict");
}

#[test]
fn every_deal_locked_by_a_transaction_needs_signed_verdicts() {
    let state = State::new();
    state.set_balance(&"creator".to_string(), START);
    lock_deal(&state, "d1");
    assert!(escrow(&state, "d1").signed_verdicts);
}

#[test]
fn the_new_fields_stay_out_of_older_records() {
    let state = State::new();
    state.set_balance(&"creator".to_string(), START);
    state
        .escrow_lock(
            &"creator".to_string(), "plain", "beneficiary", "node", AMOUNT, &Asset::PLP,
            PURPOSE_DEAL, 0, 0, "lock", 0, None,
        )
        .unwrap();
    let json = serde_json::to_string(&escrow(&state, "plain")).unwrap();
    for key in ["signed_verdicts", "panel_deadline", "appeal_panel", "casts"] {
        assert!(!json.contains(key), "{key} must not change the encoding of older deals");
    }
}

// --- Casting votes on chain -------------------------------------------------------------

fn cast_vote(state: &State, vs: &[Volunteer], id: &str, who: &str, stage: Stage, verdict: Verdict) -> Res {
    let terms_hash = escrow(state, id).terms_hash;
    let w = find(vs, who).vote(id, &terms_hash, stage, verdict).to_write();
    cast(state, who, id, &w)
}

#[test]
fn only_a_seated_volunteer_can_cast_their_own_vote_once_inside_the_window() {
    let (state, vs) = disputed(8);
    let p = panel(&state, "d1", Stage::First);
    let outsider = vs.iter().map(|v| v.address.clone()).find(|a| !p.contains(a)).unwrap();
    let terms_hash = escrow(&state, "d1").terms_hash;

    // Not seated.
    assert!(cast_vote(&state, &vs, "d1", &outsider, Stage::First, Verdict::Fulfilled).is_err());
    // Wrong stage.
    assert!(cast_vote(&state, &vs, "d1", &p[0], Stage::Second, Verdict::Fulfilled).is_err());
    // A vote signed by one volunteer, sent by another.
    let theirs = find(&vs, &p[1]).vote("d1", &terms_hash, Stage::First, Verdict::Fulfilled).to_write();
    assert!(cast(&state, &p[0], "d1", &theirs).is_err());
    // A party cannot cast for anyone, nor a vote signed for another deal.
    assert!(cast(&state, "creator", "d1", &theirs).is_err());
    let other_deal = find(&vs, &p[0]).vote("d2", &terms_hash, Stage::First, Verdict::Fulfilled).to_write();
    assert!(cast(&state, &p[0], "d1", &other_deal).is_err(), "signature covers the deal id");
    // Two votes in one tx, or none.
    let a = find(&vs, &p[0]).vote("d1", &terms_hash, Stage::First, Verdict::Fulfilled).to_write();
    let b = find(&vs, &p[0]).vote("d1", &terms_hash, Stage::First, Verdict::NotFulfilled).to_write();
    let t = tx(&p[0], "escrow_settle", "d1", Some("cast"), vec![a.clone(), b], &state);
    assert!(ExecutionLogic::apply_transaction_effects(&state, &t).is_err());
    let t = tx(&p[0], "escrow_settle", "d1", Some("cast"), vec![], &state);
    assert!(ExecutionLogic::apply_transaction_effects(&state, &t).is_err());
    assert!(escrow(&state, "d1").casts.is_empty(), "nothing was recorded by the refused casts");

    cast_vote(&state, &vs, "d1", &p[0], Stage::First, Verdict::Fulfilled).unwrap();
    assert_eq!(escrow(&state, "d1").casts.len(), 1);
    assert!(
        cast_vote(&state, &vs, "d1", &p[0], Stage::First, Verdict::NotFulfilled).is_err(),
        "a vote cannot be changed"
    );

    // The deadline itself is inside the window; one second later it is closed.
    at(&state, T0 + DEAL_VOTE_WINDOW);
    cast_vote(&state, &vs, "d1", &p[1], Stage::First, Verdict::Fulfilled).unwrap();
    at(&state, T0 + DEAL_VOTE_WINDOW + 1);
    assert!(cast_vote(&state, &vs, "d1", &p[2], Stage::First, Verdict::Fulfilled).is_err());
}

#[test]
fn a_settle_cannot_carry_votes_of_its_own() {
    let (state, vs) = disputed(8);
    let p = panel(&state, "d1", Stage::First);
    let terms_hash = escrow(&state, "d1").terms_hash;
    for who in &p[..3] {
        cast_vote(&state, &vs, "d1", who, Stage::First, Verdict::Fulfilled).unwrap();
    }
    let extra = find(&vs, &p[3]).vote("d1", &terms_hash, Stage::First, Verdict::Fulfilled).to_write();
    // The party's tx goes in with an extra vote attached: refused. Without it, it decides.
    let mut t = tx("creator", "escrow_settle", "d1", Some("dispute-fulfilled"), vec![extra], &state);
    t.writes.extend(terms_write());
    assert!(ExecutionLogic::apply_transaction_effects(&state, &t).is_err());
    settle(&state, "creator", "d1", "dispute-fulfilled", vec![]).unwrap();
    assert_eq!(escrow(&state, "d1").phase, "PendingVerdict");
}

// --- Silence costs something -------------------------------------------------------------

fn treasury(state: &State) -> u128 {
    bal(state, "treasury")
}

#[test]
fn volunteers_who_stay_silent_through_the_window_lose_part_of_their_bond() {
    let (state, vs) = disputed(8);
    let p = panel(&state, "d1", Stage::First);
    // Three vote, one votes the other way, one stays silent. The dissenter is not punished.
    for who in &p[..3] {
        cast_vote(&state, &vs, "d1", who, Stage::First, Verdict::Fulfilled).unwrap();
    }
    cast_vote(&state, &vs, "d1", &p[3], Stage::First, Verdict::NotFulfilled).unwrap();
    let bond_of = |a: &str| escrow(&state, &format!("volunteer-bond:{a}:1")).amount;

    at(&state, T0 + DEAL_VOTE_WINDOW + 10);
    settle(&state, "creator", "d1", "dispute-fulfilled", vec![]).unwrap();
    for who in &p[..4] {
        assert_eq!(bond_of(who), VOLUNTEER_BOND_UPLP, "{who} spoke and keeps the whole bond");
    }
    assert_eq!(bond_of(&p[4]), VOLUNTEER_BOND_UPLP - VOLUNTEER_SLASH_UPLP);
    assert_eq!(treasury(&state), VOLUNTEER_SLASH_UPLP);
}

#[test]
fn nothing_is_cut_when_the_case_closes_inside_the_window() {
    let (state, vs) = disputed(8);
    let p = panel(&state, "d1", Stage::First);
    for who in &p[..3] {
        cast_vote(&state, &vs, "d1", who, Stage::First, Verdict::Fulfilled).unwrap();
    }
    at(&state, T0 + 100);
    settle(&state, "creator", "d1", "dispute-fulfilled", vec![]).unwrap();
    assert_eq!(treasury(&state), 0, "the other two were still free to vote");
    for who in &p {
        assert_eq!(escrow(&state, &format!("volunteer-bond:{who}:1")).amount, VOLUNTEER_BOND_UPLP);
    }
}

#[test]
fn a_silent_panel_cannot_be_declared_while_a_verdict_is_on_chain() {
    let (state, vs) = disputed(8);
    let p = panel(&state, "d1", Stage::First);
    for who in &p[..3] {
        cast_vote(&state, &vs, "d1", who, Stage::First, Verdict::NotFulfilled).unwrap();
    }
    at(&state, T0 + DEAL_VOTE_WINDOW + 1);
    // A party who dislikes the result cannot redraw the panel to escape it.
    assert!(settle(&state, "creator", "d1", "panel-no-result", vec![]).is_err());
    assert!(!escrow(&state, "d1").panel_no_result);
    assert_eq!(treasury(&state), 0);
    // The result stands and either side can carry it.
    settle(&state, "beneficiary", "d1", "dispute-not-fulfilled", vec![]).unwrap();
}

#[test]
fn a_panel_that_fell_short_is_declared_silent_and_only_the_absent_pay() {
    let (state, vs) = disputed(12);
    let p = panel(&state, "d1", Stage::First);
    // Two matching votes are not a verdict.
    cast_vote(&state, &vs, "d1", &p[0], Stage::First, Verdict::Fulfilled).unwrap();
    cast_vote(&state, &vs, "d1", &p[1], Stage::First, Verdict::Fulfilled).unwrap();
    at(&state, T0 + DEAL_VOTE_WINDOW + 1);
    settle(&state, "creator", "d1", "panel-no-result", vec![]).unwrap();

    assert_eq!(treasury(&state), VOLUNTEER_SLASH_UPLP * 3);
    for who in &p[..2] {
        assert_eq!(escrow(&state, &format!("volunteer-bond:{who}:1")).amount, VOLUNTEER_BOND_UPLP);
    }
    for who in &p[2..] {
        assert_eq!(
            escrow(&state, &format!("volunteer-bond:{who}:1")).amount,
            VOLUNTEER_BOND_UPLP - VOLUNTEER_SLASH_UPLP
        );
    }
}

#[test]
fn a_stalled_dispute_closed_by_the_protocol_also_cuts_the_silent_panel() {
    let (state, vs) = disputed(8);
    let p = panel(&state, "d1", Stage::First);
    cast_vote(&state, &vs, "d1", &p[0], Stage::First, Verdict::Fulfilled).unwrap();
    at(&state, T0 + DEAL_DISPUTE_TTL + 1);
    assert_eq!(escrow(&state, "d1").status, EscrowStatus::Refunded);
    assert_eq!(treasury(&state), VOLUNTEER_SLASH_UPLP * 4);
    assert_eq!(escrow(&state, &format!("volunteer-bond:{}:1", p[0])).amount, VOLUNTEER_BOND_UPLP);
}

#[test]
fn a_bond_cut_below_the_minimum_stops_seating_its_owner() {
    let state = State::new();
    state.set_balance(&"creator".to_string(), START * 20);
    let vs = vols(5);
    bond_all(&state, &vs);
    let mut t = T0;
    let rounds = ((VOLUNTEER_BOND_UPLP - VOLUNTEER_MIN_BOND_UPLP) / VOLUNTEER_SLASH_UPLP) as usize + 1;
    for i in 0..rounds {
        let id = format!("d{i}");
        at(&state, t);
        assert_eq!(state.volunteer_roster().len(), 5, "round {i}: still seated");
        lock_deal(&state, &id);
        settle(&state, "beneficiary", &id, "complaint", vec![]).unwrap();
        t += DEAL_VOTE_WINDOW + 1;
        at(&state, t);
        settle(&state, "creator", &id, "panel-no-result", vec![]).unwrap();
        t += DAY;
        // Close the deal so its panel is free again.
        at(&state, t + DEAL_DISPUTE_TTL);
        t += DEAL_DISPUTE_TTL;
    }
    let left = escrow(&state, &format!("volunteer-bond:{}:1", vs[0].address)).amount;
    assert!(left < VOLUNTEER_MIN_BOND_UPLP);
    assert!(state.volunteer_roster().is_empty(), "five cuts too many: nobody is seated");
    // The owner can still take what is left and start over.
    unbond(&state, &vs[0].address, 1).unwrap();
    assert_eq!(bal(&state, &vs[0].address), left);
}

// --- Sybils and grinding --------------------------------------------------------------------

#[test]
fn a_bond_seats_its_owner_only_after_it_has_matured() {
    let state = State::new();
    state.set_balance(&"creator".to_string(), START);
    let vs = vols(5);
    at(&state, T0);
    for v in &vs {
        state.set_balance(&v.address, VOLUNTEER_BOND_UPLP);
        bond(&state, &v.address, 1).unwrap();
    }
    lock_deal(&state, "d1");
    assert!(state.volunteer_roster().is_empty(), "bonded a moment ago");
    assert!(settle(&state, "beneficiary", "d1", "complaint", vec![]).is_err());

    at(&state, T0 + VOLUNTEER_MATURITY - 1);
    assert!(state.volunteer_roster().is_empty());
    at(&state, T0 + VOLUNTEER_MATURITY);
    assert_eq!(state.volunteer_roster().len(), 5);
    settle(&state, "beneficiary", "d1", "complaint", vec![]).unwrap();
}

#[test]
fn the_block_a_complaint_lands_in_changes_the_panel() {
    let draw = |seed: [u8; 32]| {
        let state = State::new();
        state.set_balance(&"creator".to_string(), START);
        bond_all(&state, &vols(30));
        at(&state, T0);
        state.set_block_seed(seed);
        lock_deal(&state, "d1");
        settle(&state, "beneficiary", "d1", "complaint", vec![]).unwrap();
        panel(&state, "d1", Stage::First)
    };
    let a = draw([1u8; 32]);
    assert_eq!(a, draw([1u8; 32]), "same block, same panel on every node");
    let differs = (2u8..12).any(|n| draw([n; 32]) != a);
    assert!(differs, "a different block must be able to draw different judges");
}

#[test]
fn the_block_entropy_survives_a_state_file_round_trip() {
    use crate::core::state_file::{load_state_file, save_state_file, state_begin_block_seeded_json};
    let dir = std::env::temp_dir().join(format!("plat-seed-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    save_state_file(&path, &State::new()).unwrap();
    state_begin_block_seeded_json(&path, 5_000, [7u8; 32]).unwrap();
    let loaded = load_state_file(&path).unwrap();
    assert_eq!(loaded.block_seed(), [7u8; 32]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn one_wallet_cannot_hold_more_than_the_cap_of_open_deals() {
    use crate::modules::escrow::DEAL_MAX_OPEN_PER_CREATOR;
    let state = State::new();
    state.set_balance(&"creator".to_string(), START * (DEAL_MAX_OPEN_PER_CREATOR as u128 + 5));
    at(&state, T0);
    for i in 0..DEAL_MAX_OPEN_PER_CREATOR {
        lock_deal(&state, &format!("c{i}"));
    }
    let t = tx("creator", "escrow_lock", "one-too-many", None, terms_write(), &state);
    assert!(ExecutionLogic::apply_transaction_effects(&state, &t).is_err());
    // Another wallet is unaffected, and a closed deal frees a slot.
    state.set_balance(&"other".to_string(), START);
    let t = tx("other", "escrow_lock", "theirs", None, terms_write(), &state);
    ExecutionLogic::apply_transaction_effects(&state, &t).unwrap();
    at(&state, T0 + crate::modules::escrow::DEAL_DEFAULT_TTL + 1);
    lock_deal(&state, "after-expiry");
}
