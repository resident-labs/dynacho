# Dynacho Plugins Reference

Complete catalog of plugins under `plugins/<domain>/<name>/`, read from each plugin's manifest and service dispatcher.

| Directory | Plugin ID | Mode | Provided Service(s) | Service Methods | Topics (sub / emit / intercept) |
|---|---|---|---|---|---|
| `plugins/dyna` | `dyna.rooms` | native | `service.dyna_rooms`, `service.session_inbox`, `service.session_tree` | `create_room`, `update_room`, `get_room`, `list_rooms`, `list_repos`, `register_repo`, `set_repo_pr_events`, `unregister_repo`, `list_sessions`, `get_session`, `get_session_room`, `get_handoff_markers`, `get_input_provenance`, `clear_context`, `read_feed`, `read_feed_tail`, `owner_post`, `owner_dm`, `owner_pending`, `owner_dm_notice`, `owner_start_session`, `owner_close_session`, `owner_move_session`, `owner_set_paused`, `owner_set_profile`, `start_session`, `close_session`, `steer_session`, `set_session_paused`, `post_notice`, `interrupt_pending`, `invoke_tool`, `link_interrupt`, `link_wake`, `run_command`; `service.session_inbox`: `deliver`, `interrupt_pending`, `link_deliver`, `link_interrupt`; `service.session_tree`: `get_node`, `list_nodes` | `dyna.accounts.switch`, `dyna.ops.classify`, `dyna.profiles.lookup`, `dyna.responsibilities.request`, `dyna.jobs.wait`, `dyna.tools.acp_admission`, `dyna.tools.boxed_call`, `dyna.session.closed`, `session.step`, `session.turn_settled`, `dyna.rooms.tick`, `dyna.room.paused`, `dyna.room.repos_updated`, `agent.pre_model`, `agent.system_prompt`, `ui.updated` |
| `plugins/dyna/context` | `dyna.context` | wasm + native | `service.dyna_context` | `owner_clock`, `set_config` | `agent.system_prompt` |
| `plugins/dyna/goals` | `dyna.goals` | wasm + native | `service.dyna_goals` | `set`, `item`, `done`, `journal`, `list` | `responsibilities.transferred` |
| `plugins/dyna/jobs` | `dyna.jobs` | wasm + native | `service.dyna_jobs` | `invoke_tool` | `dyna.jobs.poll`, `dyna.jobs.wait` (native), `dyna.tools.declarations` (native), `dyna.tools.codemode_admission` (native), `dyna.session.closed`, `agent.cancel_requested` (native) |
| `plugins/dyna/machine-tools` | `dyna.machine-tools` | native | `service.dyna_machine_tools` | `set_room_eligibility`, `list_room_eligibility`, `invoke_tool` | `dyna.ops.classify`, `ui.updated` |
| `plugins/dyna/ops` | `dyna.ops` | wasm + native | `service.dyna_ops` | `op_submit`, `op_decide`, `op_withdraw`, `op_list`, `op_get`, `op_expire`, `question_ask`, `question_answer`, `question_list`, `link_op`, `link_question`, `invoke_tool`, `link_tool`, `link_tool_defs`, `render_ui`, `ui_action` | `dyna.tools.boxed_request_status`, `tools.pre_invoke`, `dyna.ops.classify`, `responsibilities.transferred`, `dyna.session.closed`, `dyna.ops.tick`, `dyna.op.decided`, `dyna.op.ran`, `dyna.question.answered`, `dyna.question.withdrawn`, `ui.updated` |
| `plugins/dyna/profiles` | `dyna.profiles` | native | `service.dyna_profiles` | `create`, `get`, `list`, `resolve`, `rollout_codemode_only`, `stage_api_turn`, `verify_staged_turn`, `complete`, `link_complete`, `invoke_tool`, `render_ui`, `ui_action` | `agent.pre_turn`, `agent.system_prompt`, `dyna.ops.classify`, `dyna.profiles.lookup`, `dyna.tools.declarations`, `dyna.tools.codemode_admission`, `ui.updated` |
| `plugins/dyna/responsibilities` | `dyna.responsibilities` | wasm + native | `service.dyna_responsibilities` | `hold`, `progress`, `release`, `transfer`, `holder_of`, `list`, `checkin_tick`, `checkin_status` | `dyna.responsibilities.request`, `responsibilities.transfer`, `responsibilities.transferred`, `dyna.checkins.tick` |
| `plugins/dyna/rooms-ui` | `dyna.rooms-ui` | wasm + native | `service.dyna_rooms_ui` | `render_ui`, `ui_action` | `ui.updated` |
| `plugins/dyna/session-adapter` | `dyna.session-adapter` | native | `service.session_tree`, `service.session_inbox` | `get_node`, `list_nodes`, `deliver`, `interrupt_pending` | — |
| `plugins/dyna/skills` | `dyna.skills` | native | `service.dyna_skills` | `invoke_tool`, `owner_save_global`, `owner_remove_global` | `agent.system_prompt` |
| `plugins/dyna/subscriptions` | `dyna.subscriptions` | wasm + native | `service.dyna_subscriptions` | `add`, `update`, `remove`, `list`, `set_enabled`, `fire`, `state`, `tick`, `ingest_feed`, `deliver_event`, `poll_github` | `dyna.subscriptions.tick`, `dyna.subscriptions.github_poll`, `dyna.subscription.fired`, `dyna.session.closed`, `dyna.room.repos_updated` |
| `plugins/dyna/ui` | `dyna.ui` | wasm + native | `service.dyna_ui` | `get_selection`, `render_ui`, `ui_action` | `dyna.room.paused`, `ui.updated` |
| `plugins/dyna/workflows` | `dyna.workflows` | native | `service.dyna_workflows` | `run`, `list`, `status`, `pause`, `unpause`, `steer`, `reload`, `step`, `deliver_post`, `on_subscription_event`, `on_subscription_lifecycle`, `settings_get`, `settings_set` | `session.step`, `session.turn_settled`, `dyna.session.closed`, `responsibilities.transferred`, `dyna.workflows.tick` |
| `plugins/files/office-preview` | `dyna.office-preview` | native | — | — (registers `/dyna/office.html` on `service.media_viewer` at mount) | — |
| `plugins/machines/machines` | `dyna.machines` | native | `service.machines` | `enroll`, `list`, `get`, `set_state`, `remove`, `probe`, `exec_shell`, `render_ui`, `ui_action` | `machines.updated`, `ui.updated` |
| `plugins/machines/runtime-boat` | `dyna.runtime-boat` | wasm + native | `service.runtime.boat` | `configure`, `disconnect`, `sleep_all`, `ui_action`, `sandbox_ensure`, `sandbox_list_tools`, `sandbox_invoke_tool`, `sandbox_capacity`, `compute_status`, `sleep_compute`, `pull_changes`, `remote_git_status`, `remote_git_diff`, `clear` | `runtime_boat.sweep`, `ui.updated` |
| `plugins/machines/runtime-incus` | `dyna.runtime-incus` | wasm + native | `service.runtime.incus` | `configure`, `disconnect`, `sleep_all`, `refresh_inventory`, `refresh_cluster`, `create_snapshot`, `render_ui`, `ui_action`, `sandbox_ensure`, `sandbox_list_tools`, `sandbox_invoke_tool`, `sandbox_capacity`, `compute_status`, `sleep_compute`, `pull_changes`, `remote_git_status`, `remote_git_diff`, `clear` | `runtime_incus.sweep`, `ui.updated` |
| `plugins/prompts/agents-md` | `dyna.agents-md` | wasm + native | — | — | `agent.system_prompt` |
| `plugins/prompts/prompt-diff` | `dyna.prompt-diff` | wasm + native | `service.dyna_prompt_diff` | `status` | `agent.system_prompt`, `agent.pre_model` |
| `plugins/providers/accounts` | `dyna.accounts` | native | `service.dyna_accounts` | `register_provider`, `unregister_plugin`, `list_account_providers`, `acquire_account`, `report_outcome`, `publish_reading`, `clear_session_affinity`, `set_soft_pin`, `clear_soft_pin`, `routing_snapshot`, `start_availability`, `set_account_state`, `upsert_account`, `list_accounts`, `import_accounts`, `account_remove`, `account_set_preferred`, `account_clear_limit`, `list_models`, `render_ui`, `ui_action` | `dyna.accounts.switch`, `dyna.session.closed`, `kernel.plugin.deactivated`, `ui.updated` |
| `plugins/providers/acp-providers` | `dyna.acp-agent` | native | `service.dyna_acp_agent` | `run_external_turn`, `cancel_external_turn`, `resume`, `steer`, `cancel_turn`, `turn_status`, `clear`, `session_binding`, `reset_account_conversation`, `check_narrow_ready`, `list_models`, `signin_start`, `signin_finish`, `signin_cancel`, `signin_pending`, `account_delete_credentials` | `agent.pre_turn`, `dyna.model_usage.refresh_requested`, `dyna.tools.declarations`, `dyna.tools.acp_admission`, `ui.updated` |
| `plugins/providers/model-usage` | `dyna.model-usage` | wasm + native | `service.dyna_model_usage` | `add_source`, `update_source`, `remove_source`, `list_sources`, `get_snapshot`, `report_snapshot`, `refresh`, `get_settings`, `set_settings`, `invoke_tool`, `render_ui`, `ui_action` | `dyna.model_usage.poll`, `dyna.model_usage.refresh_requested`, `ui.updated` |
| `plugins/providers/provider-pool` | `dyna.provider-pool` | native | `service.dyna_provider_pool` | `clear_session` | `agent.pre_turn`, `agent.done`, `dyna.session.closed` |
| `plugins/providers/proxy-providers` | `dyna.model-pool` | native | `service.dyna_model_pool` | `complete`, `add_key`, `oauth_start`, `oauth_callback`, `oauth_cancel`, `oauth_status`, `signin_start`, `signin_finish`, `signin_cancel`, `signin_pending`, `account_delete_credentials`, `list_models` | `agent.delta`, `ui.updated` |
| `plugins/remote/connect` | `dyna.connect` | native | `service.connect` | `status`, `start_link`, `cancel_link`, `unlink`, `get_routes`, `refresh_routes`, `set_settings`, `list_devices`, `approve_device`, `revoke_device`, `list_sessions`, `revoke_session`, `render_ui`, `ui_action` | `dyna.connect.sweep`, `connect.routes_updated` |
| `plugins/ui/home` | `dyna.home` | wasm + native | `service.dyna_home` | `render_ui` | — |
| `plugins/ui/marketplace` | `dyna.marketplace` | native | `service.dyna_marketplace` | `refresh` | — |

Incus `sandbox_invoke_tool` checks readiness before file operations even when the cached instance is awake: `/files` can otherwise succeed against a stopped container’s offline root, where guest mounts are absent.

### Rooms timer budget

Rooms reserves one of its 64 `service.timer` slots for the minute housekeeping tick, even while that one-shot is firing. Up to 63 sessions can have individual input-batch timers. Additional sessions keep their pending deliveries; the minute reconciliation revisits them without another post.

### `dyna.subscriptions` GitHub delivery semantics

GitHub PR and issue wakes are **best-effort**: each poll advances the repo snapshot first and makes a single bounded delivery attempt to currently authorized recipients. There is no replay of missed changes across crashes or delivery failures, no ordering guarantee across failures, and no exactly-once workflow execution guarantee. Buffered digest flushes and waiting counts always check live room repository authorization and drop entries whose repository was removed or whose subscription target changed.

### `service.dyna_accounts` `list_models`

An empty list means the provider has no model choices to offer. Antigravity does not start the CLI for this request or guess its model IDs. In Settings > Profiles, enter a model ID manually or keep the saved one; the CLI checks it when a turn starts.

### Job process-group probes

Keep `plugins/dyna/jobs/src/shell.rs`'s probe using a shell builtin `kill` without `--`: BusyBox ash rejects the delimiter, and external procps 4.0.2 misparses a bare negative group.

### `service.dyna_rooms` `owner_dm_notice`

`owner_dm_notice` takes the same room and session IDs as `owner_pending`. It returns the most recent blank-reply engine notice for that owner DM, or `null`. Settling a later non-waiting reply to the same DM replaces or clears the status. The notice is private and is not part of the model transcript.

### `service.dyna_rooms` `read_feed_tail`

`ReadFeedTailReq` accepts `room_id`, `limit` (default `0`, maximum `2000`; larger limits fail with `invalid_args` before scanning), and `feed_only` (default `false`). Returns the true last raw sequence `head_seq` (including hidden entries) and up to `limit` matching entries in ascending sequence order (`limit: 0` returns `head_seq` with an empty list), using any stored `feed_head` only as a read hint without repair writes.

### `service.session_inbox` `deliver`

`DeliverReq` accepts an explicit `immediate: bool` (default `false`): `dyna.rooms` forwards it to `PostNoticeReq.immediate` so callers can bypass the 60 s input-batching window for own job ends and hook subscription wakes while feed wakes, cron wakes, and engine notices batch; stock `dyna.session-adapter` ignores `immediate` because it has no batching.

Native jobs report results with `job_completion: { id, status }` (`finished` or `cancelled`) and `wake: true`. Rooms durably accept each completion by writing its full payload under `completion/<session>/<run_id>`, then drain it best-effort (and on startup/tick recovery) with at-least-once consumption: appending the feed entry, waking non-paused sessions or invoking a handler's `deliver_post` callback (which returns `delivered`, `declined`, or `unavailable`), and deleting `completion/<session>/<run_id>` only after delivery succeeds or is declined (overlapping drains or crash recovery may deliver duplicates, never lose a completion). Results for closed sessions and cancelled completions for handler sessions are discarded. The stock session adapter uses the existing text and dedupe key for natural completions; ordinary inbox deliveries keep `inbox_dedupe:<scope>:<id>`.

Boxed Jobs track their own pending background count (`background/<session>/<run_id>` without `terminal/<run_id>`), which Rooms queries lazily via `service.dyna_jobs::has_pending_background` at wait, settle, and stranded-reply recovery sites without creating a Rooms waiter row. For legacy non-boxed background jobs only, the optional synchronous `dyna.jobs.wait` hook (`session_id`, `id`, `label`, `transition`, and a `waiting` response flag) registers a Rooms job hold on `background` and checks it on `cancelled`; closing clears job waits instead of transferring them to a parent.

### `service.session` job activity

Native Jobs requires `service.session` and uses `append_event` to record display-only `activity` events with payload `{ "text": "…" }` in the owning session. It records the job ID when the first handoff to the background commits. Completion is shown by the notice when one is sent, not by a separate activity row. It never includes the command, description, output, or paths. Activity is best effort and not replayed; it does not replace or trigger inbox delivery or wakes. The standalone WASM guest does not publish these events.

### `dyna.tools.declarations`

Native profile completions and the ACP CLI's MCP `tools/list` emit this hook with `{session_id, tools}` using the session-visible tool list they already have. For a bound Linux sandbox, Jobs changes only its registered `code_exec` declaration to require `language` to be `js` or `sh`, even without the boxed bridge. Local sessions and callers that bypass the hook keep the optional declaration; invocation still accepts omitted languages and existing aliases. Jobs returns `boxed_tool` naming its enriched direct tool only when boxed declarations are available; narrow CLI turns require that positive contribution before prompt delivery. Jobs adds discovery guidance and short plugin-authored summaries to its own `code_exec` description when boxed tool transport is configured. This is a declaration hook; it does not change what the registry authorizes or run for the boxed script's own discovery requests.

### `dyna.tools.codemode_admission`

Profiles emits this hook once for an opted-in native room turn when workspace preparation confirmed a Linux box. Jobs contributes its direct tool only when the boxed bridge is configured. Without that contribution, the turn keeps its ordinary tool list. A parked resume keeps the admitted list; account continuations re-admit with the current profile on a fresh conversation. The full catalogue still supplies the script's discovery guidance, but the model only sees the admitted tool. A response containing any other tool call is rejected before any of its calls reach the loop. Compaction uses the same pinned account with no tools.

### `dyna.tools.acp_admission`

ACP asks for the effective CLI tool selection before delivery with `{session_id, loop_turn_id, route_provider, route_model, account_id, selection: {state: "unresolved"}}`. Rooms correlates the route and optional account with its pending admission for the current active room turn. It answers `selection: {state: "admitted", direct_tool}` (`null` means ordinary), or `{state: "unmanaged"}` for a session with no Rooms state. A missing answer is not an unmanaged answer. Rooms selects the direct tool on Start through `dyna.tools.codemode_admission`, only for a request resolved from a capable ACP profile with a prepared Linux box. For any runtime-backed provider advertising `CliCodemodeOnly`, when narrow mode is selected Rooms also calls `check_narrow_ready { provider_id }` on the target `AccountProvider.service` before destructive handoff (`clear` / `reset_account_conversation`): a service error refuses the turn before handoff, and void success carries no payload Rooms acts on. Before recording prompt delivery, ACP checks that the runtime still reports a ready box with a real instance ID for a narrow selection. It refuses rather than falling back at dispatch. Changing the effective selection reopens the conversation on the admitted account.

### Boxed tool grants

`service.dyna_acp_agent` provides a non-secret `boxed_tools_available` check. The kernel-internal `boxed_tool_exclusions` method takes `{session_id}` and returns the session's registered CLI exclusion patterns as an array (empty if no CLI is registered). Jobs saves this snapshot in the boxed script's launch record before it can move to the background. `issue_boxed_run` uses only the supplied `excluded_tools` list: Jobs combines that snapshot with the fixed `code_exec` and `run_command` exclusions. An unissued legacy launch without a snapshot fails rather than reading the current CLI or assuming an empty policy. These policy, issue, and `revoke_boxed_run` methods are not exposed through HTTP.

A grant binds the digest of a credential generated inside the box to its session, job ID and deadline. `POST /mcp/boxed/{sid}/{run_id}` on the box listener verifies the presented credential before listing or invoking tools for that session; Rooms rejects turn-ending posts through the `dyna.tools.boxed_call` policy hook. The endpoint uses only the hook's denial and never lets it rewrite the authenticated invocation. Successful dispatch returns the typed `InvokeToolRes`, including `ok: false` for tool errors, and endpoint or service failures use JSON-RPC errors with `data.code`. The box listener does not accept CLI credentials or expose grant controls. Jobs revokes the grant when a job ends, is cancelled or is lost, and on session close; the issuer enforces a hard expiry even if a revoke is missed. If a session moves while a script is still running, its tool calls follow the session's current workspace just as direct calls do.

### `dyna.tools.boxed_request_status`

A boxed script can await the receipt from an ordinary gated tool call with `tools.waitForRequest(id)`. Each status read uses the run’s current grant and the authenticated session ID. Ops only returns outcomes of requests originally made by that session. Reads never submit, decide or repeat the action, and direct calls and non-waiting scripts keep the normal notifications.

### `tools.pre_invoke` and `dyna.ops.classify`

`dyna.ops` intercepts `tools.pre_invoke` for active room sessions and emits `dyna.ops.classify` so policy interceptors (`dyna.machine-tools` for `hostexec`, `dyna.rooms` for GitHub write tools, `push`, and `session`, and `dyna.profiles` for `profile`) can leave a call alone, refuse it before dispatch, or return a gate spec without the tool itself depending on `service.dyna_ops`. Gated calls without standing authority halt with a `requested` receipt until approved; approving marks the op `Approved` with `approval_mode` set to `once` (authorizes one matching retry) or `grant` (persists the standing grant before updating the op and never authorizes dispatch on its own once standing authority is absent), and the tool runs directly and returns its output to the caller. Disabling `dyna.ops` while leaving `dyna.machine-tools` mounted is unsupported.

A classifier may complete a no-op with its normal tool result, without dispatch. A gate may also provide a response for an unmet approval precondition: Ops returns it to callers without standing authority before requesting or consuming approval. For `push`, this response includes the exact `retry_arguments`. The subsequent approval binds those arguments and the classified snapshot; push checks `expected_snapshot` against the prepared publication before writing.

### `service.dyna_profiles` `stage_api_turn`

`resolve` and `dyna.profiles.lookup` include `api_binding` for API profiles only: the concrete provider ID, model, optional reasoning effort and codemode-only setting (default `true` on supported providers when creating new profiles; turns fail closed when no supported Linux session box is available), without credentials. Rooms uses this binding for admission, then calls `stage_api_turn` once for each serialized API turn start with `{ session_id, turn_id, binding, account_id }`. The account ID is the one already admitted for that binding. Pass the returned `model_config` unchanged to the loop. Its opaque model alias stays valid through parked resumes until the next API turn is staged for that session. A staged completion requires the admitted account and, when it streams, the matching session ID. A non-streaming summary can use the same pinned alias. Neither falls back to the live profile.

### `service.dyna_profiles` `rollout_codemode_only`

`POST /owner/service/service.dyna_profiles/rollout_codemode_only` is an explicit owner-API rollout over all stored profiles — there is no silent migration at boot or on read. It returns `{ profiles: [{ name, provider, status, reason? }] }` sorted by name, where `status` is one of `switched`, `already_on`, `unsupported`, or `malformed`. Supported profiles (`runtime_id` absent with non-empty `service`, or CLI runtime advertising `CliCodemodeOnly`) are switched by writing the independent `profile_codemode:<name>` key after verifying `profile:<name>` still exists and reading back the write; unsupported and malformed entries are reported without modifying them or aborting the rest of the inventory. Re-running after a partial failure or after completion is safe and idempotent (previously switched profiles report `already_on` with zero writes). Changes take effect on each session's next admitted turn; parked in-flight turns keep their frozen admission.

### `account_delete_credentials` provider callback

Accounts sends `{provider_id, account_id}` from the stored account to its registered provider service on removal. The ACP service requires a supported provider and a single account directory name. It removes only that provider's credential directory and usage source, if any. The proxy provider service continues to key credentials by account ID.

### `service.dyna_accounts` `start_availability`

Before claiming queued input on a managed profile, Rooms asks whether account admission has a usable route. Unmanaged profiles skip this probe. The probe uses the same pin, conversation owner, exclusions and switch permissions as admission, but does not acquire an account or apply a switch. A `wait` response may include `retry_at_ms`, the earliest known reset on a route admission could use. A wait without a date means no route is currently usable and no reset is known; for example, the pinned account may need attention in Settings. A failed lookup is not evidence of a quota wait: the normal turn path handles it.

Rooms keeps the input pending and shows the wait in the session. The reset time is for display only. The existing Rooms tick checks waiting sessions on startup and then normally once a minute, even when a reset is unknown or far in the future. Clearing a limit with **Try again** in **Settings > Accounts**, changing the preferred account, or connecting a usable account takes effect at the next successful check. New input prompts an immediate check. Pausing the room retains waits; closing a session or changing its assigned profile clears its wait.

### `dyna.accounts.switch`

For a switch caused by a reported loop outcome, Accounts forwards the optional `loop_turn_id` from `report_outcome`. Rooms only uses the event if it matches the current admitted Rooms turn and its failed loop checkpoint, including the provider and account. Pre-admission switches use the `acquire_account` result directly; notifications without a loop turn ID do not authorize recovery in Rooms.

CLI providers declaring `quota_handoff` can publish the correlated event on a confirmed quota refusal with an eligible alternate. The event is evidence for Rooms, not an in-turn account change. `acquire_account` can carry the previous CLI owner and an exact requested account as `previous_account_id` and `requested_account_id`. Accounts honors the owner's existing session pin, preserves restricted owners, and never reports a restriction as a switch. A direct CLI call cannot replace a verified native owner without a native reset.

### `session.turn_settled`

Rooms emits a settlement with `outcome` (`completed`, `failed`, or `stopped`) after committing it. A `failed` settlement carries `continuation_committed: true` only when Rooms has already queued a continuation for the same session. Workflows waits for that continuation without consuming a schema attempt. A `stopped` settlement ends the worker step as stopped and rejects `agent()`; it sends no worker reply. These events are not replayed after a crash.

### Official catalog

`service.dyna_marketplace.refresh {}` fetches the official index with Nacho's pinned key and returns the verified `plugins` and `bundles` as display metadata. No custom source, credential, or artifact URLs are accepted. The service does not fetch on mount, register agent tools, or provide plugin and repository controls.

### Managed skills

`skill` shows procedures for the invoking session, not files in its workspace. Three built-ins (`pull-requests`, `session-briefing`, `stuck-session`) ship with the plugin. A room root can save or remove its room's procedures. A same-name room skill overrides a global one, even if the room skill is hidden from children. Built-in names cannot be replaced or removed.

A save supplies `name`, `skill_md` and an optional `companions` object mapping relative names to text. `SKILL.md` starts and ends its frontmatter with `---` lines. The YAML header requires `name` and `description`, and accepts `dyna-audience: root` (default `all`). Other metadata does not appear in the prompt. The procedure follows the closing delimiter. Names are up to 64 lowercase ASCII letters and digits joined by single hyphens. Descriptions, including quoted or folded YAML strings, must resolve to one line of 1–299 Unicode characters, without control characters or angle brackets. Companion paths are up to 160 ASCII letters, digits, periods, underscores, hyphens and `/` separators, with no empty, `.` or `..` components. New skills are refused when the scope already has 32; concurrent saves may exceed that soft limit. Per skill: up to 16 companions, 64 KiB of text per file and 128 KiB total.

To publish for all rooms, use the host owner API: POST the save fields to `/owner/service/service.dyna_skills/owner_save_global`; POST `{"name":"…"}` to `/owner/service/service.dyna_skills/owner_remove_global`. These are trusted host service methods, not `skill` actions. Raw kernel service calls do not identify their caller. Never give agents raw service access in place of the session tool bridge.

The prompt hook looks up the active session, then lists only header keys in the global and room namespaces. It includes sorted names and descriptions, not paths or bodies. If either header list fails, the prompt continues without a skills section. `read` checks the audience on the winning header and fetches only the pack at its audience-specific key. An interrupted change from public to root-only leaves the old public header pointing to the previous public body, never the new restricted one. Reads return text plus relative companion names; the host does not open supplied paths. Changes are visible on the next prompt probe; a body-only edit changes the next `read`, not the prompt. The plugin does not scan local or remote project trees.

### GitHub polling in `dyna.subscriptions`

When `service.dyna_rooms` and `service.github` are present, `dyna.subscriptions` polls authorized room repositories (from `service.dyna_rooms.list_repos`, intersected with `pr_events: true` and enabled `pr.*`/`issue.*` subscriptions) on a 60 s timer (`dyna.subscriptions.github_poll`) or on demand via `poll_github`. Supported events are `pr.opened`, `pr.updated`, `pr.merged`, `pr.closed`, `issue.opened`, `issue.updated`, and `issue.closed`. External GitHub titles are wrapped with `<outside>` before entering notices or digests. Each unique repository is fetched once per pass using paginated `list_prs`/`list_issues` (`per_page: 100`, capped at 20 pages, with separate rotating point-read cursors for truncated PR and issue scans); its stored snapshot advances first, and live room repo / subscription eligibility is re-checked before best-effort delivery.
