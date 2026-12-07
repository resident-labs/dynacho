---
name: pull-requests
description: Use when opening or reworking a PR, checking CI on the current head, handling a 422 self-approval refusal, or deciding whether to merge via pr in a room repository.
---

Room pull requests use `pr` so branch ownership, tracking wakes, and `op` approval gates stay
consistent. Check `AGENTS.md` for repository merge rules before merging or approving anything.

## Open or track the PR

Publish changes from your bound remote checkout with the `push` tool (`repo`, `branch`, optional
`message`); the host exports your changes, checks whether the remote branch exists, and commits
them through GitHub without placing credentials in the sandbox. Target either your session's base
branch (`<session>`, or `dyna/<session-id>` if the session name is not a valid non-default branch
name) or a topic branch `<session>-<topic>`. A topic branch can only be continued by the session
that created it; to push to an existing topic created elsewhere, pick a new `<session>-<topic>`
name. Then open and auto-track the PR with `pr` (never `github` `api`, which refuses PR creation):

```json
{
  "action": "open",
  "repo": "owner/repo",
  "base": "main",
  "head": "worker-1",
  "title": "fix(auth): refresh expired tokens before retry",
  "body": "Tokens expired mid-request caused 401 loops. Refresh before retry and cap retries at 1. Tested with cargo test auth.",
  "draft": false
}
```

Pass `repo` explicitly for `open`, `track`, `untrack`, and `status`. Use `pr` `track` for a PR
opened elsewhere (such as an upstream PR whose head repo is in your room).

## After reworking the PR

Compare the PR title and body with the current diff against the base branch. Use `pr` `edit` to
update anything stale before requesting another review or merging.

## Verify checks on the current head

1. Call `pr` `status` (or `pr` `list`) and check that `head` matches the exact commit SHA you
   expect. `pr` `status` reflects the last poll, not an immediate push.
2. When you need live per-check results on a specific SHA, call `github` `api` with `GET` on
   `/repos/owner/repo/commits/<sha>/check-runs` (responses cut at 100 KB; follow `next` if paged).
3. Do not rely on `pr` `read` for CI or reviews; it returns PR metadata only.

## Record reviews and respect merge policy

- **Self-approval 422:** Sessions act as the owner's GitHub account, so `pr` `review` with
  `approve` fails with HTTP 422 on any PR a session opened. Do not retry `approve`; record an
  agent review with `pr` `comment` (or `pr` `review` with `comment`) as required by `AGENTS.md`.
- **Merge gating:** Never merge a PR in a repository the owner does not own.
- **Unpinned merge limit:** `pr` `merge` sends an immediate merge without a head-SHA pin or
  auto-merge. Do not use `pr` `merge` when `AGENTS.md` requires auto-merge or a head-commit pin
  (`--match-head-commit`); follow the repository's documented merge path instead. Only use `pr`
  `merge` when repo policy allows an unpinned merge on a verified, green, non-draft head.
