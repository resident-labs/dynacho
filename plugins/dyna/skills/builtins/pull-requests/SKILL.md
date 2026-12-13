---
name: pull-requests
description: Use when pushing a branch, opening a PR with github_create_pr, checking CI with github_read_pr, handling self-approval 422s, or merging in a room repository.
---

Room pull requests use `push` to publish commits and the room-gated `github_*` tools (`github_create_pr`, `github_read_pr`, `github_list_prs`, `github_comment_issue`, `github_merge_pr`) so branch ownership, `op` approval gates, and subscription wakes stay consistent. Check `AGENTS.md` for repository merge rules before merging or approving anything.

## Push and open a PR

Publish changes from your bound remote checkout with the `push` tool (`repo`, `branch`, optional `message`); the host exports your changes, checks whether the remote branch exists, and commits them through GitHub without placing credentials in the sandbox. Target either your session's base branch (`<session>`, or `dyna/<session-id>` if the session name is not a valid non-default branch name) or a topic branch `<session>-<topic>`. The current owner or an authorized ancestor can push a recorded branch directly when the bound checkout passes the tip and base checks; reusing a session name does not transfer recorded ownership.

If the push conflicts on a recorded same-room branch, its owner or an authorized ancestor can start a fresh session on it with `session` start and `branch` (plus `repo` if approval is required or the room has several repositories); a successful handoff transfers ownership. Otherwise use a new unused `<session>-<topic>` name.

On a pinned handoff, verify the clean checkout against the tree of the expected GitHub head before reapplying edits (`git status --porcelain`, `git rev-parse 'HEAD^{tree}'`). An archive may have a synthetic local HEAD on a session-named branch. Stop on a tree mismatch; do not reset or force-push. To publish, pass the handed-off remote `branch` explicitly to `push` and use the normal snapshot approval. Check the published `parent_sha` against the expected GitHub head and `tree_sha` against the intended result. A matching tree does not substitute for an exact-head approval.

Updating an existing PR only needs `push`; for a new PR on a handed-off branch, ask root to open it if the head matches a room session branch, otherwise use an eligible topic.

When a PR is wanted (that is repository policy in `AGENTS.md`), open it with `github_create_pr` (passing `owner`, `repo`, `title`, `head`, and optional `base`, `body`, `draft`):

```json
{
  "owner": "resident-labs",
  "repo": "dynacho",
  "base": "main",
  "head": "worker-1-fix-auth",
  "title": "fix(auth): refresh expired tokens before retry",
  "body": "Tokens expired mid-request caused 401 loops. Refresh before retry and cap retries at 1. Tested with cargo test auth.",
  "draft": false
}
```

- For non-root sessions, `head` must be your session's bound `<session>` branch or a `<session>-<topic>` branch that this session pushed. The room's open root may open a PR from `<session>` or `<session>-<topic>` (or `dyna/<session-id>`) for any session in the room tree, open or closed.
- **Where approvals show:** GitHub reads (`github_list_prs`, `github_read_pr`, `github_list_issues`, `github_read_issue`, `github_get_file`, `github_whoami`) run without asking. Writes (`push`, `github_create_pr`, `github_create_issue`, `github_comment_issue`) go through `op`: the room's root runs its own without asking, while other sessions receive a pending `op_id` receipt (`await tools.waitForRequest(op_id)` in `code_exec`) that climbs to the first open ancestor with authority (typically the room's root) to answer via `op decide allow|deny|forward`. If `push` returns `snapshot_required`, call it with the returned `retry_arguments` to request approval for that snapshot. When a gated GitHub write or `push` returns a pending request, re-call the tool with the same arguments after approval. Only a request that root forwards reaches the owner under **Details > Requests**.
- **Wakes:** When `github_create_pr` or `github_create_issue` succeeds, `dyna.subscriptions` automatically creates a session-scoped watch for that PR or issue and wakes you when it is updated (title, draft, head, head SHA, or labels), merged, or closed.

## Reading PR state

- `github_read_pr` (`owner`, `repo`, `number`) returns PR metadata: the current `head_sha`, `mergeable`, diff stats, and `check_runs`. It does not return reviews or comments.
- `github_list_prs` (`owner`, `repo`, optional `state`, `page`, `per_page`) lists open or closed PRs in a room repository.

## Reviews and merge policy

- **Comments:** Use `github_comment_issue` (`owner`, `repo`, `number`, `body`) to post comments on PRs or issues (subject to `op` approval for non-root sessions). Sessions act as the host's GitHub account, so do not attempt self-approval; record an agent review comment as required by `AGENTS.md`.
- **Merge gating:** `github_merge_pr` (`owner`, `repo`, `number`, optional `method`) is root-only via `op`; non-root callers are refused. Never merge a PR in a repository the owner does not own.
- **Unpinned merge limit:** `github_merge_pr` sends an immediate merge without a head-SHA pin or auto-merge. Do not use `github_merge_pr` when `AGENTS.md` requires auto-merge or a head-commit pin (`--match-head-commit`); follow the repository's documented merge path instead. Only use `github_merge_pr` when repo policy allows an unpinned merge on a verified, green, non-draft head.
