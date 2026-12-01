# dyna-session-contracts

Shared wire contracts for the two session seams:

- `service.session_inbox`: `deliver`, `interrupt_pending`, `link_deliver`, `link_interrupt`
- `service.session_tree`: `get_node`, `list_nodes`

## `DeliverReq.immediate`

`immediate: bool` defaults to `false`. Callers set `immediate: true` only for deliveries that should bypass input batching (such as a session's own job end or a hook subscription wake). Feed wakes, cron/digest wakes, and engine notices leave `immediate: false`.

- `dyna.rooms` forwards `immediate` straight to `PostNoticeReq.immediate`.
- Stock `dyna.session-adapter` ignores `immediate` because it has no batching.
