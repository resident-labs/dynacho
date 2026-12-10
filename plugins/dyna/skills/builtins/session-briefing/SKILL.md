---
name: session-briefing
description: Use when delegating work to a child session, or handing off a pushed branch or commit in the room tree.
---

Sessions form a tree under root, and a new child sees only its brief, `AGENTS.md`, and its tools.

## Choose an existing session or start one

If an open session in your subtree already owns
that area, send the new task to it with `post` instead of starting a duplicate.

Otherwise start a child:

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

- Always populate at least one of `goal`, `done_when`, or `brief`; leaving all three empty creates
  an idle session that will not wake until mentioned in `post`.
- Include the repo, base ref/SHA, file scope, out-of-scope items, artifact or branch target, and
  report length so the child does not re-explore or overshoot.

## Hand off

Push to a branch named `<your-session-name>` or `<your-session-name>-<topic>`, then mention the next holder with `post`, naming `owner/repo`, branch and commit SHA. You can only mention your parent, siblings, or descendants; route anything outside your subtree through your parent.

## Clean up

Close descendants whose job has ended with `session` `close`; closing a `busy` session or one holding active responsibilities waits for
approval unless you hold authority. If a child looks stuck instead of done, read `stuck-session`.
