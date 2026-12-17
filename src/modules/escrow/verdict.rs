//! Volunteer verdicts a node can check without trusting anyone.
//!
//! - **Roster**: a volunteer is a wallet with a locked bond (`purpose = "volunteer"`).
//! - **Panel**: five volunteers drawn from the roster by a hash Core recomputes, so no
//!   party can pick its own judges.
//! - **Votes**: each volunteer signs one verdict with their own key. The carrier of the
//!   settle tx can attach votes but cannot forge or change them.
//!
//! A vote travels in the signed `writes` of the settle tx as
//! `vote:<stage>:<volunteer address>:<fulfilled|not-fulfilled>:<signature hex>`.

use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use thiserror::Error;

use crate::core::transaction::address_pubkey_hex;
use crate::signature::verify_signature;

pub const VOTE_DOMAIN: &str = "platarium-deal-vote-v1";
pub const PANEL_DOMAIN: &str = "platarium-deal-panel-v1";
pub const VOTE_PREFIX: &str = "vote:";
/// Volunteers on one panel.
pub const PANEL_SIZE: usize = 5;
/// Matching votes needed for a verdict.
pub const VOTE_QUORUM: usize = 3;

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum VerdictError {
    #[error("malformed vote entry: {0}")]
    Malformed(String),
    #[error("duplicate vote from {0}")]
    Duplicate(String),
    #[error("vote is for stage {got}, this verdict needs {want}")]
    WrongStage { got: &'static str, want: &'static str },
    #[error("{0} is not on the panel")]
    NotOnPanel(String),
    #[error("bad signature from {0}")]
    BadSignature(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Verdict {
    Fulfilled,
    NotFulfilled,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Fulfilled => "fulfilled",
            Verdict::NotFulfilled => "not-fulfilled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "fulfilled" => Some(Verdict::Fulfilled),
            "not-fulfilled" => Some(Verdict::NotFulfilled),
            _ => None,
        }
    }
}

/// Which panel a vote belongs to. A vote for one stage is useless in another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    First,
    Second,
    Appeal,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::First => "first",
            Stage::Second => "second",
            Stage::Appeal => "appeal",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "first" => Some(Stage::First),
            "second" => Some(Stage::Second),
            "appeal" => Some(Stage::Appeal),
            _ => None,
        }
    }

    fn seed_byte(self) -> u8 {
        match self {
            Stage::First => 0x01,
            Stage::Second => 0x02,
            Stage::Appeal => 0x03,
        }
    }
}

/// What a volunteer signs. Field names are in alphabetical order on purpose: the
/// signature check hashes the JSON text, and a generic JSON object (what the Gateway
/// and wallets build) serializes with sorted keys, so both sides produce the same text.
#[derive(Serialize)]
struct VoteMessage<'a> {
    domain: &'a str,
    escrow_id: &'a str,
    stage: &'a str,
    terms_hash: &'a str,
    verdict: &'a str,
}

/// One volunteer's verdict, as carried in a settle tx.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedVote {
    pub stage: Stage,
    pub volunteer: String,
    pub verdict: Verdict,
    pub signature: String,
}

impl SignedVote {
    /// The `writes` entry that carries this vote.
    pub fn to_write(&self) -> String {
        format!(
            "{VOTE_PREFIX}{}:{}:{}:{}",
            self.stage.as_str(),
            self.volunteer,
            self.verdict.as_str(),
            self.signature
        )
    }

    /// Check the signature against the volunteer's own key (the address is the key).
    pub fn verify(&self, escrow_id: &str, terms_hash: &str) -> bool {
        let message = VoteMessage {
            domain: VOTE_DOMAIN,
            escrow_id,
            stage: self.stage.as_str(),
            terms_hash,
            verdict: self.verdict.as_str(),
        };
        let key = address_pubkey_hex(&self.volunteer);
        verify_signature(&message, &self.signature, &key).unwrap_or(false)
    }
}

/// Read every `vote:` entry out of a tx's `writes`. The input is a hash set, so the
/// result is sorted by volunteer to keep it order-independent. Any malformed entry or
/// a second vote from one address fails the whole tx.
pub fn parse_votes<'a>(
    writes: impl IntoIterator<Item = &'a String>,
) -> Result<Vec<SignedVote>, VerdictError> {
    let mut votes: Vec<SignedVote> = Vec::new();
    for w in writes {
        let Some(rest) = w.strip_prefix(VOTE_PREFIX) else {
            continue;
        };
        let parts: Vec<&str> = rest.split(':').collect();
        if parts.len() != 4 {
            return Err(VerdictError::Malformed(w.clone()));
        }
        let stage = Stage::parse(parts[0]).ok_or_else(|| VerdictError::Malformed(w.clone()))?;
        let verdict = Verdict::parse(parts[2]).ok_or_else(|| VerdictError::Malformed(w.clone()))?;
        let volunteer = parts[1].trim();
        let signature = parts[3].trim();
        if volunteer.is_empty() || signature.is_empty() {
            return Err(VerdictError::Malformed(w.clone()));
        }
        votes.push(SignedVote {
            stage,
            volunteer: volunteer.to_string(),
            verdict,
            signature: signature.to_string(),
        });
    }
    votes.sort_by(|a, b| a.volunteer.cmp(&b.volunteer));
    for pair in votes.windows(2) {
        if pair[0].volunteer == pair[1].volunteer {
            return Err(VerdictError::Duplicate(pair[0].volunteer.clone()));
        }
    }
    Ok(votes)
}

/// Verify every vote and count them. Returns the winning verdict and the volunteers who
/// cast it (sorted), or `None` when no verdict reached [`VOTE_QUORUM`].
///
/// Strict on purpose: a vote from outside the panel, for another stage, or with a bad
/// signature makes the whole set invalid instead of being skipped.
pub fn tally(
    escrow_id: &str,
    terms_hash: &str,
    stage: Stage,
    panel: &[String],
    votes: &[SignedVote],
) -> Result<Option<(Verdict, Vec<String>)>, VerdictError> {
    let members: BTreeSet<&str> = panel.iter().map(String::as_str).collect();
    let mut fulfilled: Vec<String> = Vec::new();
    let mut not_fulfilled: Vec<String> = Vec::new();
    for v in votes {
        if v.stage != stage {
            return Err(VerdictError::WrongStage {
                got: v.stage.as_str(),
                want: stage.as_str(),
            });
        }
        if !members.contains(v.volunteer.as_str()) {
            return Err(VerdictError::NotOnPanel(v.volunteer.clone()));
        }
        if !v.verify(escrow_id, terms_hash) {
            return Err(VerdictError::BadSignature(v.volunteer.clone()));
        }
        match v.verdict {
            Verdict::Fulfilled => fulfilled.push(v.volunteer.clone()),
            Verdict::NotFulfilled => not_fulfilled.push(v.volunteer.clone()),
        }
    }
    fulfilled.sort();
    not_fulfilled.sort();
    if fulfilled.len() >= VOTE_QUORUM {
        Ok(Some((Verdict::Fulfilled, fulfilled)))
    } else if not_fulfilled.len() >= VOTE_QUORUM {
        Ok(Some((Verdict::NotFulfilled, not_fulfilled)))
    } else {
        Ok(None)
    }
}

/// Entropy of one block: its timestamp and the ordered list of its tx hashes. Nobody who
/// signs a tx knows the other txs of the block that will carry it, nor its exact time, so a
/// seating that mixes this in cannot be ground offline by picking a favourable tx hash.
pub fn block_entropy<'a>(timestamp: u64, tx_hashes: impl IntoIterator<Item = &'a str>) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"platarium-block-entropy-v1");
    h.update(timestamp.to_be_bytes());
    for t in tx_hashes {
        h.update((t.len() as u32).to_be_bytes());
        h.update(t.as_bytes());
    }
    h.finalize().into()
}

/// Deterministic seed for one seating: no input is chosen by a party after the fact.
pub fn panel_seed(
    escrow_id: &str,
    terms_hash: &str,
    stage: Stage,
    seating_tx: &str,
    block_seed: &[u8; 32],
) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(PANEL_DOMAIN.as_bytes());
    h.update(Sha256::digest(escrow_id.as_bytes()));
    h.update(terms_hash.as_bytes());
    h.update([stage.seed_byte()]);
    h.update(seating_tx.as_bytes());
    h.update(block_seed);
    h.finalize().into()
}

/// Draw [`PANEL_SIZE`] volunteers from `eligible` (already stripped of the parties, the
/// node and earlier panels). `None` when fewer than five remain. Sorted result.
pub fn seat_panel(seed: &[u8; 32], eligible: &[String]) -> Option<Vec<String>> {
    let mut remaining: Vec<String> = eligible
        .iter()
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if remaining.len() < PANEL_SIZE {
        return None;
    }
    let mut picked = Vec::with_capacity(PANEL_SIZE);
    for seat in 0..PANEL_SIZE as u64 {
        let mut h = Sha256::new();
        h.update(seed);
        h.update(seat.to_be_bytes());
        let digest = h.finalize();
        let mut head = [0u8; 8];
        head.copy_from_slice(&digest[..8]);
        let idx = (u64::from_be_bytes(head) % remaining.len() as u64) as usize;
        picked.push(remaining.remove(idx));
    }
    picked.sort();
    Some(picked)
}

/// Real keys for tests: an address is `Px` + the compressed public key.
#[cfg(test)]
pub mod test_support {
    use super::*;
    use crate::signature::sign_message;
    use secp256k1::{PublicKey, Secp256k1, SecretKey};

    /// A volunteer with a real key. The address is `Px` + the compressed public key.
    pub struct Volunteer {
        pub address: String,
        secret: SecretKey,
    }

    impl Volunteer {
        pub fn new(n: u8) -> Self {
            let mut bytes = [0u8; 32];
            bytes[31] = n.max(1);
            bytes[0] = 7;
            let secret = SecretKey::from_slice(&bytes).unwrap();
            let public = PublicKey::from_secret_key(&Secp256k1::new(), &secret);
            Self {
                address: format!("Px{}", hex::encode(public.serialize())),
                secret,
            }
        }

        pub fn vote(
            &self,
            escrow_id: &str,
            terms_hash: &str,
            stage: Stage,
            verdict: Verdict,
        ) -> SignedVote {
            let message = VoteMessage {
                domain: VOTE_DOMAIN,
                escrow_id,
                stage: stage.as_str(),
                terms_hash,
                verdict: verdict.as_str(),
            };
            let sig = sign_message(&self.secret, &message).unwrap();
            SignedVote {
                stage,
                volunteer: self.address.clone(),
                verdict,
                signature: sig.signature_compact,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::Volunteer;
    use super::*;

    fn panel_of(vs: &[Volunteer]) -> Vec<String> {
        vs.iter().map(|v| v.address.clone()).collect()
    }

    #[test]
    fn a_real_signature_verifies_and_survives_the_write_round_trip() {
        let v = Volunteer::new(1);
        let vote = v.vote("deal-1", "abc", Stage::First, Verdict::Fulfilled);
        assert!(vote.verify("deal-1", "abc"));
        let parsed = parse_votes(&[vote.to_write()]).unwrap();
        assert_eq!(parsed, vec![vote]);
    }

    #[test]
    fn a_vote_does_not_verify_for_another_deal_terms_stage_or_verdict() {
        let v = Volunteer::new(2);
        let vote = v.vote("deal-1", "abc", Stage::First, Verdict::Fulfilled);
        assert!(!vote.verify("deal-2", "abc"));
        assert!(!vote.verify("deal-1", "different-terms"));
        let mut moved = vote.clone();
        moved.stage = Stage::Appeal;
        assert!(!moved.verify("deal-1", "abc"));
        let mut flipped = vote.clone();
        flipped.verdict = Verdict::NotFulfilled;
        assert!(!flipped.verify("deal-1", "abc"));
    }

    #[test]
    fn someone_elses_key_cannot_sign_for_a_volunteer() {
        let real = Volunteer::new(3);
        let forger = Volunteer::new(4);
        let mut vote = forger.vote("deal-1", "abc", Stage::First, Verdict::Fulfilled);
        vote.volunteer = real.address.clone();
        assert!(!vote.verify("deal-1", "abc"));
    }

    #[test]
    fn the_message_text_matches_a_plain_json_object_with_sorted_keys() {
        // The Gateway and wallets build the message as a JSON object; Core hashes the text.
        let message = VoteMessage {
            domain: VOTE_DOMAIN,
            escrow_id: "e",
            stage: "first",
            terms_hash: "t",
            verdict: "fulfilled",
        };
        let from_struct = serde_json::to_string(&message).unwrap();
        let object = serde_json::json!({
            "verdict": "fulfilled", "terms_hash": "t", "stage": "first",
            "escrow_id": "e", "domain": VOTE_DOMAIN,
        });
        assert_eq!(from_struct, serde_json::to_string(&object).unwrap());
    }

    #[test]
    fn malformed_and_duplicate_entries_fail_the_whole_set() {
        let v = Volunteer::new(5);
        let ok = v.vote("e", "t", Stage::First, Verdict::Fulfilled).to_write();
        assert!(parse_votes(&["vote:first:Px1:fulfilled".to_string()]).is_err());
        assert!(parse_votes(&["vote:nope:Px1:fulfilled:aa".to_string()]).is_err());
        assert!(parse_votes(&["vote:first:Px1:maybe:aa".to_string()]).is_err());
        assert!(parse_votes(&[ok.clone(), ok.replace("fulfilled", "not-fulfilled")]).is_err());
        // Non-vote writes are ignored.
        assert_eq!(parse_votes(&["cond:{}".to_string(), "terms:x".to_string()]).unwrap().len(), 0);
    }

    #[test]
    fn parse_is_independent_of_input_order() {
        let vs: Vec<Volunteer> = (1..=4).map(Volunteer::new).collect();
        let mut writes: Vec<String> = vs
            .iter()
            .map(|v| v.vote("e", "t", Stage::First, Verdict::Fulfilled).to_write())
            .collect();
        let a = parse_votes(&writes).unwrap();
        writes.reverse();
        assert_eq!(a, parse_votes(&writes).unwrap());
    }

    #[test]
    fn three_matching_votes_make_a_verdict_and_two_do_not() {
        let vs: Vec<Volunteer> = (1..=5).map(Volunteer::new).collect();
        let panel = panel_of(&vs);
        let cast = |idx: &[usize], verdict| -> Vec<SignedVote> {
            idx.iter().map(|&i| vs[i].vote("e", "t", Stage::First, verdict)).collect()
        };
        let three = cast(&[0, 1, 2], Verdict::NotFulfilled);
        let (verdict, who) = tally("e", "t", Stage::First, &panel, &three).unwrap().unwrap();
        assert_eq!(verdict, Verdict::NotFulfilled);
        assert_eq!(who.len(), 3);

        let two = cast(&[0, 1], Verdict::Fulfilled);
        assert_eq!(tally("e", "t", Stage::First, &panel, &two).unwrap(), None);

        let mut split = cast(&[0, 1], Verdict::Fulfilled);
        split.extend(cast(&[2, 3], Verdict::NotFulfilled));
        assert_eq!(tally("e", "t", Stage::First, &panel, &split).unwrap(), None);

        let mut five = cast(&[0, 1, 2], Verdict::Fulfilled);
        five.extend(cast(&[3, 4], Verdict::NotFulfilled));
        let (verdict, who) = tally("e", "t", Stage::First, &panel, &five).unwrap().unwrap();
        assert_eq!(verdict, Verdict::Fulfilled);
        assert_eq!(who.len(), 3, "only the winning side is paid");
    }

    #[test]
    fn an_outsider_a_wrong_stage_or_a_bad_signature_invalidates_the_set() {
        let vs: Vec<Volunteer> = (1..=6).map(Volunteer::new).collect();
        let panel = panel_of(&vs[..5]);
        let mut votes: Vec<SignedVote> = (0..3)
            .map(|i| vs[i].vote("e", "t", Stage::First, Verdict::Fulfilled))
            .collect();
        assert!(tally("e", "t", Stage::First, &panel, &votes).unwrap().is_some());

        let mut with_outsider = votes.clone();
        with_outsider.push(vs[5].vote("e", "t", Stage::First, Verdict::Fulfilled));
        assert_eq!(
            tally("e", "t", Stage::First, &panel, &with_outsider),
            Err(VerdictError::NotOnPanel(vs[5].address.clone()))
        );

        assert!(matches!(
            tally("e", "t", Stage::Appeal, &panel, &votes),
            Err(VerdictError::WrongStage { .. })
        ));

        votes[0].verdict = Verdict::NotFulfilled; // signature no longer matches
        assert!(matches!(
            tally("e", "t", Stage::First, &panel, &votes),
            Err(VerdictError::BadSignature(_))
        ));
    }

    #[test]
    fn seating_is_deterministic_and_needs_five() {
        let roster: Vec<String> = (0..12).map(|i| format!("Px{i:02}")).collect();
        let seed = panel_seed("e", "t", Stage::First, "tx1", &[0u8; 32]);
        let a = seat_panel(&seed, &roster).unwrap();
        let mut shuffled = roster.clone();
        shuffled.reverse();
        assert_eq!(a, seat_panel(&seed, &shuffled).unwrap(), "input order does not matter");
        assert_eq!(a.len(), PANEL_SIZE);
        assert_eq!(a.iter().collect::<BTreeSet<_>>().len(), PANEL_SIZE);
        assert!(a.iter().all(|k| roster.contains(k)));

        assert_ne!(a, seat_panel(&panel_seed("e", "t", Stage::Appeal, "tx1", &[0u8; 32]), &roster).unwrap());
        let other_block = block_entropy(7, ["a", "b"]);
        assert_ne!(
            a,
            seat_panel(&panel_seed("e", "t", Stage::First, "tx1", &other_block), &roster).unwrap(),
            "a different block draws a different panel"
        );
        assert_eq!(block_entropy(7, ["a", "b"]), other_block);
        assert_ne!(block_entropy(7, ["a", "b"]), block_entropy(8, ["a", "b"]));
        assert_ne!(block_entropy(7, ["a", "b"]), block_entropy(7, ["b", "a"]));
        assert_ne!(a, seat_panel(&panel_seed("e2", "t", Stage::First, "tx1", &[0u8; 32]), &roster).unwrap());
        assert!(seat_panel(&seed, &roster[..4]).is_none());
        // Duplicates do not pad a short roster.
        let padded = vec!["a".to_string(), "a".to_string(), "b".into(), "c".into(), "d".into()];
        assert!(seat_panel(&seed, &padded).is_none());
    }

    /// A vote signed by the wallet extension (JavaScript) must verify here. The fixture was
    /// produced by `PlatariumWalletExtension/scripts/test-vote.mjs`.
    #[test]
    fn a_vote_signed_by_the_wallet_verifies_in_core() {
        let vote = SignedVote {
            stage: Stage::First,
            volunteer: "Px03653d80153e8bc20d9f648e0ce65a978858693747108442a74e54dbdb46811a49".into(),
            verdict: Verdict::Fulfilled,
            signature: "99abcf89cbb58c29dd275ae6659f484d0286e9aa20905a9321618530eb7e3ebb1b368d8921a853a3a9dccd1727718478a5ad1f0d5322d7a2710b5ce3e5938026".into(),
        };
        let terms_hash = "ab".repeat(32);
        assert!(vote.verify("deal-1", &terms_hash));
        assert!(!vote.verify("deal-2", &terms_hash));
        let flipped = SignedVote { verdict: Verdict::NotFulfilled, ..vote.clone() };
        assert!(!flipped.verify("deal-1", &terms_hash));
        assert_eq!(
            vote.to_write(),
            format!("vote:first:{}:fulfilled:{}", vote.volunteer, vote.signature)
        );
    }
}
