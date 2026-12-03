---
name: stuck-session
description: Use when a session is quiet, appears hung, is not waking, or you need to tell apart a pending op or question, a running background job, and a stalled or failed session.
---

A quiet session is usually waiting on an approval, a background job, or a child, not broken. Check
its live tree state and pending requests first, then nudge or recover it using only the tools
available in this runtime.

## Inspect current state

Run these read-only checks before taking action:

1. Call `session` with `action: "list"` to read `state`, `box_state`, `pending_reason`, `profile`,
   and `busy` (`true` means a turn is actively running; `false` means idle) for every session in
   the room.
2. Call `op` with `action: "list"` to inspect pending operations across the room (`actor`, `kind`,
   `state`, `decider`, `summary`, `expires_at_ms`) and pending questions waiting on you. Pass
   `"all": true` to include finished, denied, withdrawn, or expired operations.
3. If diagnosing **your own** session, call `job` with `action: "status"` to list your background
   jobs, their running time, and output tail. Check your live context (`Waiting` and `Holds`) too.

## Diagnose by symptom

| What you see | Likely cause | What to do |
| --- | --- | --- |
| Pending `op_...` in `op` `list` for the session | Blocked on approval | If `decider` is you (or you are root for a delegated op), call `op` `decide`. If another session, mention that decider via `post` with the `op_id`. If `owner`, wait. |
| Pending `q_...` in `op` `list` | Waiting on your answer | Call `op` `answer` (`id`, `text`) or pass it up with `op` `decide` (`id`, `decision: "forward"`). |
| Own session has running job in `job` `status` | Background command still running | Call `job` `output` (`id`) to check progress. End your turn if healthy; call `job` `cancel` (`id`) if hung (sends no wake). |
| Child has `busy: false`, no pending op, started with empty `goal`/`done_when`/`brief` | Never woke on start | Send the full brief with `post` mentioning the child. |
| Child has `busy: false`, no pending op, was briefed | Waiting on its own job, waiting on a sub-child, or ended its turn without handing off | Mention the child via `post` asking for its `job` `status` and next step. |
| Child has `busy: true` for a long time | Long model step, tool call, or stalling provider | Mention it via `post` (delivers as a steer on its next model step), or switch its profile with `session` `set_profile`. |
| `box_state` is `failed`, `lost`, or lasting `pending` (`pending_reason` set) | Box unavailable; posts cannot be delivered | Close the session (if you manage it) and start a replacement, or report to your parent. |

## Unblock or recover

- **Decide a pending op:** `op` `{"action": "decide", "id": "op_...", "decision": "allow"}`
  (`"allow"`, `"deny"`, or `"forward"`; optional `"reason"`, and `"grant": true` with `"allow"` to
  grant the requester that kind until its session closes). Verify with `op` `{"action": "get", "id": "op_..."}`.
- **Withdraw your own obsolete op or question:** `op` `{"action": "withdraw", "id": "op_..."}`
  (works only for the session that submitted it; cannot be undone).
- **Nudge or steer a session:** `post` with `mentions: ["<name>"]` and a concrete instruction.
  Check `delivered_to` in the response. You may only mention your parent, siblings, or descendants.
- **Switch a failing profile:** `session` `{"action": "set_profile", "session": "<name>", "profile": "<profile>"}`.
  Requires `session.set_profile` authority (root runs immediately); applies on the next model step.
  Verify with `session` `list`; undo by setting the previous profile.
- **Close an unrecoverable descendant:** `session` `{"action": "close", "session": "<name>"}`
  (ancestors only; never root). Closing a `busy` session or one with holds requires `session.close`
  approval unless you hold authority. Closing cancels its jobs, withdraws its pending ops and
  questions, and hands responsibilities to its parent; it is irreversible.

## Runtime limits

Do not look for or invent tools that do not exist here:

- **No cross-session job access:** `job` only reads and cancels jobs belonging to the calling
  session. Ask a child via `post` to check its own `job` `status`.
- **No transcript or feed-log reader:** There is no tool to read another session's conversation
  history, tool calls, or past feed posts.
- **No restart, stop, or unpause action:** `session` only supports `start`, `close`, `move`,
  `list`, and `set_profile`. Unpausing a paused room or session is owner-only.
- **Question visibility:** `op` `list` returns pending questions waiting on *you*, not questions
  waiting on a lead below you (though `op` `get` reads any `q_...` ID you already have).
