---
name: stuck-session
description: Use when a session is quiet, appears hung, or is not waking, to tell apart a pending op, a running job, a box issue, or a dead-end brief.
---

A quiet session is often waiting on an approval, a background job, or a sub-child. This is a reference by symptom and by the signal that shows it; do not assume v2 inspection or restart tools exist here.

## Signals available

- `session` `{"action": "list"}` shows `state`, `busy`, `box_state` and `pending_reason`. `state: "open"` with `busy: false` does not show that a child woke or finished: it may have started with empty `goal`/`done_when`/`brief`, be waiting on its own job or child, or have ended its turn early.
- `op` `{"action": "list"}` (add `"all": true` for expired or denied ops) shows pending ops across the room with their `decider` (you, another session, or `owner`). Pending questions listed include only those waiting on you, not questions waiting on a lead below you.
- Your own live context (`Waiting`, `Holds`) and `job` `status` / `job` `output` show whether a background command of your own is healthy or hung; `job` `cancel` stops your own hung job; a wake follows only if something is waiting on that job. Only the session itself can call `job` on its jobs.
- A `post` to a child can ask for its `job` `status` and current blocker. A non-empty `delivered_to` only means the post was recorded; it does not show the session woke or is working (for example, if the room or session is paused or its box failed).

## By symptom

- **Waiting on an op:** the `decider` answers it with `op` `decide`; a decider that is another session can be mentioned via `post`; an `owner` decider has to be waited for.
- **Pending, failed, or lost box:** work already pushed to the session's branch is kept. Placement can be transient; box recovery or unpausing is for your parent or the owner.
- **Stalled model or provider:** a `post` steers a `busy` session on its next model step, and `session` `set_profile` switches profiles.
- **Unrecoverable descendant:** `session` `close` is irreversible, cancels its jobs, and withdraws its pending ops, so its branch and context are worth preserving first.

## Not available in this runtime

For these, diagnosis goes to your parent or the owner:
- No `transcript` or room feed-log tool to read another session's history (the public room feed is readable through `history`; private messages are not).
- No cross-session `job` inspection.
- No `session` `restart`, `stop`, `refresh`, `pause`, or `unpause` action (unpausing is owner-only).
