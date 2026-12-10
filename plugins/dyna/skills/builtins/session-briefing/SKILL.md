---
name: session-briefing
description: Use when delegating work to a child session, or handing off a pushed branch or commit in the room tree.
---

Sessions form a tree under root, and a new child sees only its brief, `AGENTS.md`, and its tools.

## Starting a child or reusing a session

`session` with `{"action": "list"}` shows the open sessions. A post that mentions an open session in your subtree sends it new work; `session` `start` creates a new child:

```json
{
  "action": "start",
  "name": "auth-implementer",
  "profile": "neon",
  "goal": "Refresh expired tokens in owner/repo before retrying requests.",
  "done_when": "Changes pushed to branch auth-implementer.",
  "brief": "Repo: owner/repo, base: main (a1b2c3d). Scope: src/auth.rs only; no build or PR. Return branch and SHA."
}
```

- A child started with `goal`, `done_when` and `brief` all empty is idle and does not wake until it is mentioned in `post`.
- A brief can carry the repo, base ref/SHA, file scope, what is out of scope, the artifact or branch target, and the report length.

## Handing off

A branch is named `<your-session-name>` or `<your-session-name>-<topic>`. A post mentions the next holder with `owner/repo`, branch and commit SHA. You can only mention your parent, siblings, or descendants; anything outside your subtree goes through your parent.

## Closing

`session` `close` applies to descendants in your subtree. It needs no approval when the closed sessions have no active work (not `busy`, no active responsibilities) and the room does not require approval. In an approval-required room, or when a closed descendant is busy or holds active responsibilities, it waits for approval unless you hold authority. The `stuck-session` skill covers a child that looks stuck.
