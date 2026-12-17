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
| Closed | `closed_at` + 30 days | Terms bytes and panels are dropped; the ledger fields stay |

Deals created before this change carry no deadline. The first sweep that sees them stamps
one from the current clock, so they get a normal window instead of living forever.

## Rules that keep the state small

- Minimum amount: `DEAL_MIN_AMOUNT_UPLP` (1 PLP). A dust deal costs a state entry for nothing.
- Retention compaction: closed deals shed `terms` and the verdict panels after
  `DEAL_RETENTION`.
- Terms are bound: a lock may carry one `terms:<bytes>` entry in `writes`; its hash is stored
  as `terms_hash`, and settlement must present the same bytes.

## Conditions

Written as `cond:<json>` entries in the signed `writes`:

- `{"kind":"fee","bps":1000,"recipient":"<address|treasury|burn>"}`
- `{"kind":"expiry","seconds":2592000}`

Unknown kinds or fields are rejected.

## Rolling out

This changes execution and the state root for deals. All nodes must run the new Core and the
new Gateway together. A node that applies a block without the block timestamp will not run
the sweep and will diverge.

## Not covered yet

- Verdict transport: how volunteers sign and submit verdicts. A complaint that gets no
  verdict now ends in a refund after 7 days instead of freezing, but real verdicts still
  need their own signature design.
- A cap on open deals per address.
- Deleting closed escrows outright (today they are compacted, not removed).
