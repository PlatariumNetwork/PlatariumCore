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

Core, not a caller, decides who judges and who is paid.

**Roster.** A volunteer is a wallet with a locked escrow of purpose `volunteer`, id
`volunteer-bond:<address>:<suffix>`, exactly `VOLUNTEER_BOND_UPLP` (100 PLP). One live bond
per address. The creator can unbond (`unbond`), except while seated on an open deal.

**Seating.** A panel is five volunteers. Core derives them from
`sha256(domain || sha256(escrow_id) || terms_hash || stage || seating tx hash)`, picking
by `sha256(seed || seat)` over the sorted eligible roster. Excluded: creator, beneficiary,
node and earlier panels. Complaint seats the first panel, `seat-second-panel` the second,
`appeal` the appeal panel. If a panel cannot be seated the tx is rejected and nothing is charged.

**Votes.** Each volunteer signs with their own key
`{domain:"platarium-deal-vote-v1", escrow_id, stage, terms_hash, verdict}` (keys sorted).
Votes travel in the settle tx's signed `writes` as `vote:<stage>:<address>:<verdict>:<sig>`.
Three matching of five decide. Only the winners are paid; `volunteer_majority` and
`appeal_majority` are written by Core. An outsider, wrong stage, bad signature, duplicate or
malformed vote fails the whole tx.

**Windows.** A seated panel has `DEAL_VOTE_WINDOW` (3 days) to vote. `panel-no-result` is
accepted only after it. A second panel restarts the window. `dispute-unresolved` is accepted
only after the second panel was silent. The 7-day complaint stall and the appeal fallback
are still enforced by the block-start sweep.

Deals locked through a transaction use this path (`signed_verdicts`). Deals that existed
before, or were locked directly in state, keep the legacy flow.

Not done: no slashing of volunteers who do not vote. Sybil resistance is the bond price only.
The seating seed includes the seating tx hash, so a complaint sender can retry with a
different tx hash to shop for a panel at the cost of fees.

## Rolling out

This changes execution and the state root for deals. All nodes must run the new Core and the
new Gateway together. A node that applies a block without the block timestamp will not run
the sweep and will diverge.

## Not covered yet

- Slashing for volunteers who stay silent.
- A cap on open deals per address.
