---
name: stuck-session
description: Use when a session is quiet, appears hung, or is not waking, to tell apart a pending op, a running job, a box issue, or a dead-end brief.
---

A quiet session is often waiting legitimately on an approval, a background job, or a sub-child.
Check state before intervening, preserve pushed work, and do not assume v2 inspection or restart
tools exist here.

## Distinguish legit waits from stalls

1. Call `session` with `{"action": "list"}` and check `state`, `busy`, `box_state`, and
   `pending_reason`.
   - `state: "open"` with `busy: false` does **not** prove a child woke or finished: it may have
     started with empty `goal`/`done_when`/`brief`, be waiting on its own job or child, or have
     ended its turn early.
2. Call `op` with `{"action": "list"}` (add `"all": true` to see expired or denied ops).
   - Pending ops across the room appear with their `decider` (you, another session, or `owner`).
     Decide ops waiting on you with `op` `decide`, mention another decider via `post`, or wait if
     `owner` must decide.
   - Pending questions in `op` `list` include only those waiting on **you**, not questions waiting
     on a lead below you.
3. For **your own** session only, check live context (`Waiting`, `Holds`) and call `job` `status`
   or `job` `output` to separate a healthy background command from a hung one (`job` `cancel` stops
   a hung own job and sends no wake).
4. For a child with no pending op, nudge it via `post` asking for its `job` `status` and current
   blocker. A non-empty `delivered_to` only means the post was recorded; it does **not** prove the
   session woke or is working (for example, if the room or session is paused or its box failed).

## Recover without losing work

- **Pending, failed, or lost box:** Do **not** immediately `session` `close`. Check whether work
  was already pushed to the session's branch, wait if placement is transient, or escalate to your
  parent or the owner when box recovery or unpausing is required.
- **Stalled model or provider:** Nudge via `post` (steers a `busy` session on its next model step),
  or switch profiles with `session` `set_profile`.
- **Last resort:** Close an unrecoverable descendant with `session` `close` only after preserving
  its branch/context. Closing is irreversible, cancels its jobs, and withdraws its pending ops.

## Capabilities missing in this runtime

Hand off to your parent or the owner when diagnosis needs something not exposed to sessions:
- No `transcript` or room feed-log tool to read another session's history.
- No cross-session `job` inspection; only the session itself can call `job` on its jobs.
- No `session` `restart`, `stop`, `refresh`, `pause`, or `unpause` action (unpausing is owner-only).
