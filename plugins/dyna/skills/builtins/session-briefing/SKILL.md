---
name: session-briefing
description: Use when delegating work to a child session, handing off a pushed branch or commit, or requesting an independent review in the room tree.
---

Sessions form a tree under root, and a new child sees only its brief, `AGENTS.md`, and its tools.
Reuse standing sessions when one already holds the job, and verify every handoff and review against
the same pushed commit.

## Choose an existing session or start one

Call `session` with `{"action": "list"}` first. If an open session in your subtree already owns
that area, send the new task to it with `post` instead of starting a duplicate.

Start a fresh child only for a new stream of work or an independent review:

```json
{
  "action": "start",
  "name": "auth-implementer",
  "profile": "neon",
  "goal": "Refresh expired tokens in owner/repo before retrying requests.",
  "done_when": "Changes pushed to branch auth-implementer; diff checked against main.",
  "brief": "Repo: owner/repo, base: main (a1b2c3d). Scope: src/auth.rs only; no build or PR. Hand off branch and SHA to auth-reviewer. Return branch, SHA, and checks in under 8 lines."
}
```

- Always populate at least one of `goal`, `done_when`, or `brief`; leaving all three empty creates
  an idle session that will not wake until mentioned in `post`.
- Include the repo, base ref/SHA, file scope, out-of-scope items, artifact or branch target, and
  report length so the child does not re-explore or overshoot.

## Hand off and review on the same head

1. Push to a branch named `<your-session-name>` or `<your-session-name>-<topic>`.
2. Mention the next holder with `post`, naming `owner/repo`, branch, commit SHA, and what was or
   was not checked. You can only mention your parent, siblings, or descendants; route anything
   outside your subtree through your parent.
3. Send every change to a reviewer other than its author (an existing reviewer or a fresh child on
   a high-taste profile). Pass the repo, branch/base, commit SHA, and changed files, not the
   author's summary or conclusion.
4. Before accepting or merging, verify that the review and any CI or test results refer to the
   same head SHA. Triage findings before sending fixes back to the author session via `post`.

## Clean up

Leave standing team sessions open for reuse. Close one-off descendants with `session` `close` once
their result is verified; closing a `busy` session or one holding active responsibilities waits for
approval unless you hold authority. If a child looks stuck instead of done, read `stuck-session`.
