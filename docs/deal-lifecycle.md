# Deal lifecycle: every deal ends

A deal (`purpose = "deal"` escrow) cannot stay open forever. Core closes it on its own
once a deadline passes, so silence from the parties never turns into permanent state.

## The clock

- The clock is the **consensus timestamp of the block being executed** (unix seconds).
  It is never the wall clock of the node, so every node reaches the same result.
- It is `State.logical_time`, carried through `clone_state` and the state file.
- It only moves forward, and by at most `DEAL_MAX_CLOCK_STEP` (7 days) per block, so a bad
  producer timestamp cannot expire every deal at once.
- Timestamp `0` carries no time: no deadline is stamped and nothing fires.
- The clock advances when a block runs. A chain with no blocks has no time passing, so a
  deal is closed by the first block after its deadline.

## What happens at the start of each block

`State::begin_block(timestamp)` moves the clock, then `apply_deal_windows` runs before the
block's own transactions. It walks deals in sorted id order and closes the due ones.
Balances it changes are added to the batch post-images, so the Rocks diff and the state
file see them.

| Phase / situation | Deadline | If nobody acts |
| --- | --- | --- |
| Locked, no outcome pending | `lock_deadline` = open time + `expiry` condition, default 30 days (2 days to 365 days) | `expire`: full refund to the creator, status `Expired` |
| Close or cancel requested | `pending_deadline` = request time + 1 day | The pending outcome is paid |
| Complaint, no verdict | `stall_deadline` = complaint time + 7 days | `dispute-unresolved`: full refund to the creator, status `Refunded` |
| Appeal, no appeal verdict | `stall_deadline` = appeal time + 7 days | First-instance verdict stands; the appeal fee goes back to the appellant |
| Closed | never | Stays in state in full, forever. `closed_at` records when it closed |

Deals created before this change carry no deadline. The first sweep that sees them stamps
one from the current clock, so they get a normal window instead of living forever.

## Rules that keep the state small

- Minimum amount: `DEAL_MIN_AMOUNT_UPLP` (1 PLP). A dust deal costs a state entry for nothing.
- Closed deals are history. They are never deleted or trimmed: parties, terms, panels,
  outcome and hashes stay in state for good.
- Terms are bound: a lock may carry one `terms:<bytes>` entry in `writes`; its hash is stored
  as `terms_hash`, and settlement must present the same bytes.

## Conditions

Written as `cond:<json>` entries in the signed `writes`:

- `{"kind":"fee","bps":1000,"recipient":"<address|treasury|burn>"}`
- `{"kind":"expiry","seconds":2592000}`

Unknown kinds or fields are rejected.

## Volunteer verdicts

Core, not a caller, decides who judges, who voted and who is paid.

**Roster.** A volunteer is a wallet with a locked escrow of purpose `volunteer`, id
`volunteer-bond:<address>:<suffix>`, locked at exactly `VOLUNTEER_BOND_UPLP` (100 PLP). One
live bond per address. A bond seats its owner only when

- it is live and still worth at least `VOLUNTEER_MIN_BOND_UPLP` (50 PLP) after any cuts, and
- it has stood for `VOLUNTEER_MATURITY` (7 days), so nobody can bond a crowd of wallets
  right before a case and get them drawn.

The owner takes the bond back with `unbond` (the tx names what is left in it), except
while seated on an open deal.

**Seating.** A panel is five volunteers. Core derives them from
`sha256(domain || sha256(escrow_id) || terms_hash || stage || seating tx hash || block entropy)`,
picking by `sha256(seed || seat)` over the sorted eligible roster. Block entropy is a hash of
the block timestamp and the ordered tx hashes of the block that carries the seating. The
sender signs before knowing either, so it cannot try tx hashes offline until a favourable
panel comes up. Excluded: creator, beneficiary, node and earlier panels. Complaint seats the
first panel, `seat-second-panel` the second, `appeal` the appeal panel. If a panel cannot be
seated the tx is rejected and nothing is charged.

**Casting.** Each seated volunteer sends their own `escrow_settle` with outcome key `cast`
and one `vote:<stage>:<address>:<fulfilled|not-fulfilled>:<signature>` entry in `writes`.
The signature is over `{domain:"platarium-deal-vote-v1", escrow_id, stage, terms_hash,
verdict}` (keys sorted). Core records it on the deal (`casts`) if the sender is on the panel
that is waiting, the stage matches, the window is open and they have not voted yet. A vote
is final. Votes are public once cast; there is no secret ballot.

**Deciding.** Three matching casts of five decide. A party's settle
(`dispute-fulfilled`, `dispute-not-fulfilled`, `appeal-*`) carries no votes: Core tallies
what is on the deal and pays only the volunteers who cast the winning verdict. A settle that
carries votes is refused.

**Windows.** A seated panel has `DEAL_VOTE_WINDOW` (3 days) to vote. `panel-no-result` is
accepted only after it, and only if the casts on the deal do not already make a verdict, so a
party cannot redraw a panel to escape a result. A second panel restarts the window.
`dispute-unresolved` follows a silent second panel. The 7-day complaint and appeal deadlines
are still enforced by the block-start sweep.

**Silence costs.** When a stage ends after its window (a verdict settled late,
`panel-no-result`, or the sweep closing a stalled dispute or appeal), every panel member with
no cast in that stage forfeits `VOLUNTEER_SLASH_UPLP` (10 PLP) of their bond to the treasury.
Volunteers who voted, including those on the losing side, are never cut. A case that closes
inside the window cuts nobody. After five cuts a bond is below the minimum and stops seating
its owner; the owner can unbond what is left.

Deals locked through a transaction use this path (`signed_verdicts`). Deals that existed
before, or were locked directly in state, keep the legacy flow.

Known limits: a roster of wallets that all stay bonded for a week still costs only the bond
each; the protection is capital and time, not identity. Casts are visible while voting is
open, so a late voter can follow the early ones.

## Rolling out

This changes execution and the state root for deals. All nodes must run the new Core and the
new Gateway together. A node that applies a block without the block timestamp will not run
the sweep and will diverge.

## Open deal cap

One creator can have at most `DEAL_MAX_OPEN_PER_CREATOR` (100) open deals. Closed deals do
not count, and they stay in state.
