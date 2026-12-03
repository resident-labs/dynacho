---
name: session-briefing
description: Use when starting a child session, handing off a pushed branch or commit, requesting an independent review, switching a session's profile, or closing finished sessions in the room tree.
---

Sessions form a tree under root, and each child only knows its brief, `AGENTS.md`, and its tools.
Start a child for an independent stream of work, hand off concrete commits via `post`, and send
every change to someone other than its author for review.

## Check the current tree

Call `session` with `action: "list"` before starting or closing sessions. It returns every session
in the room with `id`, `name`, `parent`, `profile`, `state`, `depth`, and `busy`. Check your live
context (`Contacts` and `Holds`) for your direct children and active holds, and `dyna_profiles`
for available profiles.

## Start and brief a child

Any open session below the depth limit shown in its prompt may start a child. Pick a profile from
`dyna_profiles` and call `session`:

```json
{
  "action": "start",
  "name": "auth-implementer",
  "profile": "neon",
  "goal": "Implement token refresh in owner/repo.",
  "done_when": "Changes committed and pushed to branch auth-implementer; diff checked.",
  "brief": "Repo: owner/repo, base: main (abc1234). Scope: src/auth.rs only. Do not touch tests or open a PR. Hand off branch and SHA to @auth-reviewer."
}
```

- `name` must be unique among open sessions in the room; `profile` is required and must exist.
- `parent` defaults to you and must be you or a descendant; you cannot place a child outside your
  subtree.
- Set at least one of `goal`, `done_when`, or `brief`. If all three are empty, the session starts
  idle and will not wake until someone mentions it in `post`.
- If the room requires approval, `session` returns `approval_pending: <op_id>` and waits for an
  ancestor with authority (or root) to decide it with `op`.
- Verify the child started and woke by calling `session` with `action: "list"` (`state: "open"`).

## Hand off a branch or commit

Push your branch first. Your own branches must be named `<your-session-name>` or start with
`<your-session-name>-`. Send the handoff with `post`:

```json
{
  "text": "Ready for review on owner/repo: branch auth-implementer at commit 1a2b3c4 (base main). Checked unit logic by read; no build run.",
  "mentions": ["auth-reviewer"]
}
```

- **Messaging scope:** You may only mention your parent, siblings (sessions under your parent), or
  your own descendants. Mentioning a session in another subtree fails with `chain_refusal`; ask
  your parent to pass it on instead. Root may mention any session under it; a post with no
  mentions goes to the room feed for the owner.
- **Check delivery:** Inspect `delivered_to` in the `post` result. An empty `delivered_to` means
  no session was woken.

## Request an independent review

Never have the author review their own work. Mention an existing reviewer in your subtree with
`post`, or start a fresh child with `session` `action: "start"` on a high-taste profile.

- Give the reviewer the repo (`owner/repo`), branch or commit SHA, base ref, changed files, and
  what to verify. Do not include the author's summary or conclusion.
- Ask the reviewer to refute the change, check whole modified files (not only the diff), and
  separate blocking bugs from nonblocking notes.
- Triage findings before sending fixes back to the author session via `post`.

## Switch a session's profile

You may change your own profile or a descendant's with `session` `action: "set_profile"`:

```json
{ "action": "set_profile", "session": "auth-implementer", "profile": "sonnet" }
```

- Every `set_profile` call (including your own) is a `session.set_profile` request that climbs the
  tree to a session with authority; root's own runs immediately.
- The new profile takes effect on the target session's next model step.
- Verify with `session` `action: "list"` (`session.profile`). Undo by calling `set_profile` again
  with the previous profile name.

## Move or close finished sessions

Only an ancestor (strictly above the target in the tree) may `move` or `close` a session. Root
cannot be moved or closed.

| Action | Call | Check | Undo |
| --- | --- | --- | --- |
| Move under a new parent | `session` `{"action": "move", "session": "<name>", "new_parent": "<parent>"}` | `session` `list` shows new `parent` | Call `move` with the old `new_parent` |
| Close finished session | `session` `{"action": "close", "session": "<name>"}` | `session` `list` shows `state: "closed"` | Irreversible; start a new session if needed |

- `close` closes the target and all its descendants bottom-up, cancels their running jobs,
  withdraws their pending ops and questions, and transfers held responsibilities to the parent.
- Closing a session that is `busy` or holds active responsibilities requires `session.close`
  approval unless you hold authority (root always does). If a session appears wedged instead of
  finished, read the `stuck-session` skill before closing it.
