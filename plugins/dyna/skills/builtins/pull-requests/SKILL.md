---
name: pull-requests
description: Use when opening, tracking, checking CI on, reviewing, editing, or merging a pull request in a room repository, or when a GitHub write waits for op approval or fails with 422.
---

Pull requests in a room go through the `pr` tool, which enforces branch ownership, tracks CI and
review updates, and routes writes through `op` authority. Never open a PR with `github` `api`, and
always check `AGENTS.md` for repository-specific merge rules before merging.

## Open a pull request

Push your commits to a branch named `<your-session-name>` or `<your-session-name>-<topic>` on a
repository registered to your room, then call `pr`:

```json
{
  "action": "open",
  "repo": "owner/repo",
  "base": "main",
  "head": "worker-1-fix",
  "title": "fix(auth): refresh expired tokens before retry",
  "body": "Problem, fix, and one line on testing.",
  "draft": false
}
```

- `head` defaults to your session name and must not collide with another session's longer name.
- Always pass `repo` (`owner/name`) for `open`, `track`, `untrack`, and `status`. For `read`,
  `comment`, `review`, `edit`, `merge`, `close`, and `reopen`, omitting `repo` works only when the
  room has exactly one registered repository.
- `pr` `open` runs immediately without approval wait and automatically tracks the PR for your
  session so you wake on CI, review, and merge changes.
- Verify with the returned `number` and `url`, or call `pr` `action: "list"`.
- To toggle draft state later, call `pr` with `action: "ready"` or `action: "draft"` (`repo`,
  `number`). Both require `github.edit` authority (`.foreign` if you do not own the PR) and return
  `{"unchanged": true}` if already in that state.

## Track or untrack an existing PR

Use `pr` `action: "track"` (`repo`, `number`) to follow a PR you did not open with `pr` `open`,
such as an upstream PR whose head repo is in your room.

- Either the base or head repository must be registered to your room; otherwise tracking is
  forbidden.
- Fails with `conflict` if another session already tracks that PR.
- Undo with `pr` `action: "untrack"` (`repo`, `number`). Only the tracking session, an ancestor,
  or the owner may untrack it.

## Check state and CI on the current head

| Goal | Tool call | What it returns |
| --- | --- | --- |
| Room's tracked PRs | `pr` `{"action": "list"}` (add `"all": true` for closed/merged) | Tracked PR summaries (`state`, `draft`, `head`, `ci`, `review`, `merge`) |
| One tracked PR | `pr` `{"action": "status", "repo": "owner/repo", "number": 42}` | Last-polled `pr` summary plus `session_id`, `head_repo`, `head_branch` |
| Live PR metadata | `pr` `{"action": "read", "repo": "owner/repo", "number": 42}` | Live GitHub PR JSON wrapped as `<outside>` text (no reviews or checks) |
| Per-check details | `github` `{"action": "api", "method": "GET", "path": "/repos/owner/repo/commits/<sha>/check-runs"}` | Individual check runs on `<sha>` (cut at 100 KB; follow `next` if paged) |

Always verify that `head` matches the commit SHA you expect before reporting CI green or merging.
`pr` `status` reflects the last poll, so if you just pushed, wait for the wake or inspect live
checks with `github` `api`.

## Comment, review, or edit

Every GitHub write is gated by `op` authority (`github.comment`, `github.review-changes`,
`github.approve`, `github.edit`, `github.close`, `github.merge`, plus `.foreign` when the PR is
not tracked by you or a descendant). Root runs writes immediately; other sessions without a grant
receive `{"op_id": "...", "state": "pending"}` and wake once an ancestor or root decides it.

- **Comment:** `pr` `{"action": "comment", "repo": "owner/repo", "number": 42, "body": "..."}`.
- **Review:** `pr` `{"action": "review", "repo": "owner/repo", "number": 42, "event": "comment", "body": "..."}`
  (`event` is `"comment"`, `"approve"`, or `"request_changes"`; `body` is required for `comment`
  and `request_changes`).
- **Self-approval limit:** Sessions act as the owner's GitHub account. GitHub refuses `approve` on
  any PR authored by the same account (HTTP 422 `"Can not approve your own pull request"`). Do not
  retry `approve` on a session-opened PR; post the review with `pr` `comment` or `review`
  (`event: "comment"`) as specified in `AGENTS.md`.
- **Edit:** `pr` `{"action": "edit", "repo": "owner/repo", "number": 42, ...}` with `title`,
  `body`, `labels`, or `assignees` (`labels` and `assignees` replace the full list).

## Merge or close

Never merge a PR on a repository the owner does not own. Before merging an owner-owned repo, verify
`AGENTS.md` policy is met on the current head: independent review recorded, `ci` is `success`,
`merge` is `clean`, and `draft` is `false`.

```json
{
  "action": "merge",
  "repo": "owner/repo",
  "number": 42,
  "method": "merge"
}
```

- `method` is `"merge"`, `"squash"`, or `"rebase"` (optional `commit_title`, `commit_message`).
- Requires `github.merge` (or `github.merge.foreign`). Without authority, the call queues an `op`
  request; end your turn or continue independent work until woken.
- Verify with `pr` `action: "status"` (`state: "merged"`) or `pr` `action: "read"`.
- A merge cannot be undone through `pr`. A `pr` `close` can be undone with `pr` `action: "reopen"`.
