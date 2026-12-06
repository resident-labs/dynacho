# dyna-session-contracts

Shared wire contracts for the two session seams:

- `service.session_inbox`: `deliver`, `interrupt_pending`, `link_deliver`, `link_interrupt`
- `service.session_tree`: `get_node`, `list_nodes`, `session_runtime_kind`

## Boxed tool exclusions

A boxed launch uses the session's current ACP policy, read at job insertion. `dyna.jobs` queries `service.session_tree::session_runtime_kind` before inserting a boxed job: only `native` skips `dyna.jobs.boxed_tool_exclusions`, while `acp` and `unmanaged` require an explicit `bound` reply matching `session_id` and fail closed with `acp_policy_unavailable` otherwise.

## `DeliverReq.immediate`

`immediate: bool` defaults to `false`. Callers set `immediate: true` only for deliveries that should bypass input batching (such as a session's own job end or a hook subscription wake). Feed wakes, cron/digest wakes, and engine notices leave `immediate: false`.

- `dyna.rooms` forwards `immediate` straight to `PostNoticeReq.immediate`.
- Stock `dyna.session-adapter` ignores `immediate` because it has no batching.
