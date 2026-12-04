# dynacho

[Dyna](https://github.com/resident-labs/dyna), rebuilt as plugins for [Nacho](https://github.com/OlaHulleberg/nacho).

Dyna runs teams of agents: a tree of sessions that post to each other, each working in its own box on one of several machines, on pooled model accounts. Here, each of those pieces is a Nacho plugin grouped by domain under `plugins/<domain>/<name>/` (`plugins/dyna/` for Dyna's own rooms and coordination plugins; `machines/`, `files/`, `providers/`, `remote/`, `prompts/`, `ui/` for plugins any Nacho app can mount), while `crates/` holds only `dynacho-host` and shared cross-plugin libraries/contracts. What's generic goes to Nacho itself, and only Dyna's own pieces live in this repo.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the workspace layout, host boot order, and guardrails, and [docs/PLUGINS.md](docs/PLUGINS.md) for every plugin's services, methods, and topics.

## Plugins

| Plugin | Path | What it does | Needs | Status |
|---|---|---|---|---|
| `dyna.rooms` | `plugins/dyna` | Session tree and posts: routing, waking and steering sessions, owed replies, turn settlement, live context, profile-backed turns, and `service.session_inbox` / `service.session_tree`. Uses pure `crates/dyna-room`. | `service.storage`, `service.session`. Calls `service.commands`, `service.dyna_accounts`, `service.dyna_profiles`, the outgoing provider’s registered CLI service, `service.file_store`, `service.fs_local`, `service.loop`, `service.projects`, `service.runtimes`, `service.timer`, and `service.tools` lazily when present. | Implemented |
| `dyna.ui` | `plugins/dyna/ui` | Dyna's app frame (rail, New room modal, Settings view including Runtimes, read-only Plugins/Marketplace view, active selection, paused-room notice slot provider), loaded as a hot-swappable WASM component. | `service.storage`, `service.runtimes`, `service.ui.shell`. Calls `service.ui`, `service.kernel_control`, `service.dyna_marketplace`, `service.dyna_rooms`, `service.dyna_profiles`, and `service.dyna_github` lazily when present. | Implemented |
| `dyna.rooms-ui` | `plugins/dyna/rooms-ui` | Dyna's rooms screens (room feed, sessions sidebar, session page with transcript/DM composer/Details panel, and `ROOMS` Home card), loaded as a hot-swappable WASM component. | `service.storage`, `service.dyna_rooms`, `service.ui.shell`. Calls `service.commands`, `service.dyna_context`, `service.dyna_github`, `service.dyna_ops`, `service.dyna_profiles`, `service.loop`, `service.runtimes`, `service.session`, and `service.ui` lazily when present. | Implemented |
| `dyna.ops` | `plugins/dyna/ops` | Approval queue (`grant: true` on `op decide`), session questions that climb the session tree (each session above may answer or forward; only what root forwards reaches the owner), and `execute_approved` callbacks. | `service.storage`. Calls `service.session_tree`, `service.session_inbox`, `service.dyna_responsibilities`, `service.timer`, `service.tools`, and `service.ui.shell` lazily when present. | Implemented |
| `dyna.profiles` | `plugins/dyna/profiles` | Named agent profiles (provider, model, thinking, ratings, cap, optional context budget), host-side model completion, `profile` tool gated via `dyna.ops`, and Settings > Profiles UI. | `service.storage`, `service.dyna_accounts`. Calls `service.session_tree`, `service.model_catalog`, `service.tools`, `service.ui.shell`, and the registered API completion service lazily when present. | Implemented |
| `dyna.context` | `plugins/dyna/context` | Dyna's base system prompt for room sessions and `owner_clock` UTC offset service. | `service.storage`, `service.session_tree`, `service.tools` | Implemented |
| `dyna.skills` | `plugins/dyna/skills` | Lists matching procedures in the session prompt; serves their text and companions on demand with the `skill` tool. Room roots manage room skills. | `service.storage`, `service.session_tree`, `service.tools` | Implemented |
| `dyna.github` | `plugins/dyna/github` | GitHub PR/issue tracking, ETag/GraphQL polling, `pr`/`issue`/`github` tools gated through `dyna.ops`, scoped git push auth and workspace repo checkout, and pure `plugins/dyna/github/core`. | `service.storage`, `service.http`, `service.timer`, `service.github`, `service.tools`, `service.dyna_responsibilities`, `service.dyna_ops`, `service.session_tree`, `service.session_inbox`. Calls `service.runtimes` lazily when present. | Implemented |
| `dyna.workflows` | `plugins/dyna/workflows` | Durable QuickJS-backed agent-coordinating scripts with deterministic replay (`plugins/dyna/workflows/core`), live reload, pause/steer, and holds. | `service.storage`, `service.dyna_rooms`, `service.session_inbox`, `service.dyna_responsibilities`, `service.dyna_subscriptions` | Implemented |
| `dyna.session-adapter` | `plugins/dyna/session-adapter` | Adapter for stock Nacho deployments running Dyna primitives without rooms; not mounted by `dynacho-host`. Provides `service.session_tree` (`get_node`, `list_nodes`) and `service.session_inbox` (`deliver`, `interrupt_pending`). | `service.storage`, `service.runtimes`, `service.providers`, `service.session` | Implemented |
| `dyna.responsibilities` | `plugins/dyna/responsibilities` | Single source of truth for open session holds, progress timestamps, parent hand-up transfers with veto hooks, and hold-agnostic stall check-ins/escalations. | `service.storage`. Calls `service.timer`, `service.session_tree`, `service.session_inbox`, and `service.runtimes` lazily when present for stall check-ins. | Implemented |
| `dyna.goals` | `plugins/dyna/goals` | Room goals with two-level items, journals, `dyna.responsibilities` holds/progress, and parent hand-up/folding on session close. | `service.storage`, `service.session_tree`. Calls `service.dyna_responsibilities` lazily when present. | Implemented |
| `dyna.subscriptions` | `plugins/dyna/subscriptions` | Durable scheduled, digest, and event/feed-driven session wakes with coalesced `service.timer` recovery and `where` filtering. | `service.storage`, `service.timer`, `service.session_inbox`, `service.session_tree` | Implemented |
| `dyna.jobs` | `plugins/dyna/jobs` | Manages `run_command` in local projects and shell or `code_exec` in Linux sandboxes: 30 s foreground wait, early handoff on an interrupt, and a wake on background completion. Native Jobs records background and terminal activity in the owning session's timeline. Rooms keep reply destinations until a session reads the result, including cancellation. Chat Stop cancels foreground work without a wake. Local code execution keeps the host's bounded interpreter. | `service.storage`, `service.timer`, `service.tools`, `service.shell_local`, `service.projects`, `service.session_inbox`, `service.session_tree`, `service.codemode`, `service.runtimes` (native), `service.session` (native), and the selected sandbox runtime (remote only) | Implemented |
| `dyna.runtime-boat` | `plugins/machines/runtime-boat` | Standalone boat.dev persistent Ubuntu VM sandbox runtime implementing the sandbox target seam with idle auto-stop and zero credentials in the VM. | `service.storage`, `service.runtimes`, `service.http`, `service.timer` | Implemented |
| `dyna.runtime-incus` | `plugins/machines/runtime-incus` | Standalone Incus REST API sandbox runtime for OCI containers and virtual machines with CoW snapshot clones, idle auto-stop, and a Home cluster stats card over `service.http`. | `service.storage`, `service.runtimes`, `service.http`, `service.timer`, `service.ui.shell` | Implemented |
| `dyna.sandbox-router` | `plugins/machines/sandbox-router` | Standalone sandbox scheduler routing sessions across ready sandbox runtimes by priority, capacity, and monthly budget with per-session pinning. | `service.storage`, `service.runtimes`, `service.timer`, `service.tools` | Implemented |
| `dyna.office-preview` | `plugins/files/office-preview` | Registers the sandboxed `/dyna/office.html` previewer (`pptxviewjs`, `docx-preview`, `xlsx`) for `.pptx`, `.docx`, and `.xlsx`. | Registers with `service.media_viewer` when present. | Implemented |
| `dyna.accounts` | `plugins/providers/accounts` | Accounts host plugin: provider registry, account metadata/state/preferences/affinity/limits, unified quota router & switching (`dyna.accounts.switch`), and Settings > Accounts UI. | `service.storage`, `service.ui.shell` | Implemented |
| `dyna.provider-pool` | `plugins/providers/provider-pool` | Selects accounts for unpinned turns and reports outcomes to Accounts. Providers can opt out of automatic switching and keep the account saved in the session checkpoint. | `service.dyna_accounts`, `service.session`. | Implemented |
| `dyna.model-usage` | `plugins/providers/model-usage` | Standalone optional model usage-window polling plugin (Codex, Claude, OpenCode Go, OpenCode Workspace, Grok, Cursor, CLIProxyAPI, Mistral Vibe, HTTP quota) matching `pingdotgg/t3code` polling intervals, exposing the `model_usage` agent tool, Settings > Usage UI, and the Home `MODEL USAGE` card. | `service.storage`, `service.http`, `service.timer`, `service.ui.shell`. Calls `service.tools` lazily when present. | Implemented |
| `dyna.model-pool` | `plugins/providers/proxy-providers` | ChatGPT (Codex) and OpenCode Go vendor contributor: secret grants, OAuth/API-key sign-in, token refresh, and HTTP completions registered with `dyna.accounts`. Sends OpenCode Go completion requests directly and supplies a static model list without Nacho's provider registry or adapter. | `service.storage`, `service.dyna_accounts`. Calls `service.dyna_model_usage` lazily for usage tracking. | Implemented |
| `dyna.acp-agent` | `plugins/providers/acp-providers` | Drives external agent CLIs (Antigravity, Mistral Vibe, Claude Code) through durable-loop's external turn entry point with an embedded private loopback MCP tool bridge backed by `service.tools` (plus the `agent_cli.mcp_servers` hook), registered with `dyna.accounts`. | `service.storage`, `service.runtimes`, `service.session`, `service.tools`, `service.dyna_accounts`. Calls `service.file_store` and `service.dyna_model_usage` lazily when present. | Implemented |
| `dyna.connect` | `plugins/remote/connect` | Machine-side Connect plugin with Ed25519 relay auth, `cloudflared` tunnel supervision, and DPoP browser sessions. The host's separate [Connect listener](docs/ARCHITECTURE.md#connect-browser-listener) serves an explicit route list and a refresh-only WebSocket, not the main host API. The relay lives in `plugins/remote/connect/relay`. | `service.storage`, `service.timer`. Calls `service.ui.shell` lazily when present. | Implemented |
| `dyna.agents-md` | `plugins/prompts/agents-md` | Loads standing global, room, and active-project `AGENTS.md` files into `agent.system_prompt`. | `service.storage`, `service.fs_local`, `service.projects` | Implemented |
| `dyna.prompt-diff` | `plugins/prompts/prompt-diff` | Appends hidden compact diffs when the system prompt changes after turn 1 instead of rewriting the prompt. | `service.storage` | Implemented |
| `dyna.home` | `plugins/ui/home` | Standalone Home host view (`home` / `dyna_home_main`), notice slot (`home_notices`), empty state, and `home_cards` slot, loaded as a hot-swappable WASM component. | `service.ui.shell` | Implemented |
| `dyna.marketplace` | `plugins/ui/marketplace` | Reads Nacho's official signed catalog on request. No install, update, removal, sign-in, or repository settings. | `service.http` | Implemented |

A plugin adds a card to Home by registering a slot provider for `home_cards` on `service.ui.shell`; `dyna.home` renders cards in priority order (Rooms at 0, Machines at 10, Model Usage at 20).

Plugins build their UI nodes with `dyna-ui-nodes`, a library of pure `UiNode` builders (rows, text, buttons, settings groups) that each plugin links statically; it holds no state, calls no service and names no plugin, so plugins stay independent and hot-swappable.

## Changes to Nacho

These go to Nacho upstream, not here.

Merged: `/turn/stream` scoped to its own session (#1), storage cache race fixes (#9), a cancel no longer lost to a status update (#11), prompt caching for Anthropic requests (#12), Stop reaching a thread's remote runtime (#19), a turn that ends early no longer breaking the session's next turn (#20), compacting a long conversation on request (#26) and automatically near the context window (#27), plugins registering slash commands (#25, #28), the compaction race fix and `/compact` command (#29, #30), selecting a session as a shell action (#32, #33), a Back action in the UI shell that returns to the view the user came from (#34, #35), a turn stopped while the model is replying ending as stopped (#36), plugins replacing a built-in tool (#38, #40), virtual-list row heights, scrollbar sizing, send-to-bottom and UI update delivery fixes (#41, #42, #43, #44), a wasm plugin emitting an event to itself during a call no longer deadlocking (#45), a failing system prompt interceptor failing the turn instead of running on the bare prompt (#37, #57), OpenCode Go requests carrying the `x-opencode-session` header (#47, #48), provider HTTP errors carrying their status in the fault code (#49, #50), `/clear` starting a new conversation in the same session (#51, #52), `service.runtimes` forwarding `steer` to the thread's runtime (#53, #54), single-use host WebSocket auth tickets (#55), the `nacho-web` browser renderer (#46, #56) with modal clamp (#63), inner drawer (#64), composer suggestions (#65), hover/click-through under overlays (#66) and narrow-viewport row wrapping (#68), `service.session.get_session` (#67), text input inset (#58), full-window overlays (#59), Secondary select trigger width (#60), composer suggestions with `service.commands list` (#61), generic `service.file_store`, `/files` routes, and `file-store-local` (#70), turn attachments and composer `attachment_scope` (#71), the `ui-shell` `overlay` slot (#72), `nacho-web` single-line trailing row actions and icon fallback (#62), headless Cloudflare OAuth sign-in (#73), a longer shell timeout for cold Cloudflare Worker deploys (#74), a request-time Stop notification for foreground tools (#80, #81), hidden hook messages expiring at compaction (#82, #83), Stop preventing a tool from starting after lookup (#85, #86), optional provider account IDs and structured provider errors (#76), the durable-loop `agent.pre_turn` hook for selecting an account before prompt composition (#77), local shell Stop signaling only the intended process group (OlaHulleberg/nacho#87, OlaHulleberg/nacho#88), read-only access to the official signed plugin catalog ([issue #89](https://github.com/OlaHulleberg/nacho/issues/89), [PR #90](https://github.com/OlaHulleberg/nacho/pull/90)), native provider error codes preserved in `agent.done` ([issue #92](https://github.com/OlaHulleberg/nacho/issues/92), [PR #93](https://github.com/OlaHulleberg/nacho/pull/93)), and `/clear` starting over after an interrupted turn ([issue #91](https://github.com/OlaHulleberg/nacho/issues/91), [PR #94](https://github.com/OlaHulleberg/nacho/pull/94)).

Open PR: [a shared sandbox runtime contract](https://github.com/OlaHulleberg/nacho/pull/75).

Open issues: [two-column card grids don't collapse at phone widths](https://github.com/OlaHulleberg/nacho/issues/78) and [resuming an interrupted model step can duplicate pre-model input](https://github.com/OlaHulleberg/nacho/issues/79).

Landed by Ola in his own shape from our PRs and proposals: the pre-model hook and steering a running turn (#5), sending a message while a turn runs (#18), plugin-contributed system prompt sections (#15, #8), cache token usage (#22, #6) and stripping earlier images for a model without vision (#23).

Closed upstream and kept here instead: remote hosts (#3) and Podman boxes per thread (#13, #17) as `dyna.compute-hosts` and `dyna.runtime-podman`; `prompt-diff` (#16). Atomic storage batches with compare-and-swap (#2, #21) were declined: plugins here take a lock around each read-decide-write instead. Per-plugin caller identity (#4) was closed: plugins here trust their callers. Model switches mid-session (#7), workspace snapshots from a runtime (#14) and the compaction proposal (#24) are closed too.

Numbers refer to [OlaHulleberg/nacho](https://github.com/OlaHulleberg/nacho) PRs and issues.

## Host

`crates/dynacho-host` builds the `dynacho-host` binary, which starts the standard Nacho kernel, then unloads the stock plugins Dynacho replaces before loading local WASM or mounting its native stack. The native stack includes `nacho-file-store-local`, `nacho-media-viewer`, and Dyna plugins from the [plugins table](#plugins). At shutdown the host unloads the plugins it added in reverse order.

`dyna.home`, `dyna.ui` and `dyna.rooms-ui` are not compiled in: the host loads each from a `.wasm` in its plugins directory (`<data-dir>/plugins`, or `plugins_dir` under `[host]`) at boot, so a new build is swapped into a running host with `service.kernel_control load_plugin_file` and the same file serves the next boot. A host without one of these files starts without that UI and says so. As a wasm plugin `dyna.ui` subscribes only to topics that other plugins emit: the kernel delivers an event to its subscribers inline while the wasm runtime holds the plugin's one lock, so a plugin that subscribes to a topic it emits, or makes another plugin emit, during its own mount or a call hangs the host at boot. A room's pause reaches it on rooms' `dyna.room.paused`.

Dynacho uses its rooms UI and `session` tool rather than Nacho's stock conversation, sidebar, workbench, orchestration, and swarm plugins. There is no stock conversation fallback. Dynacho also unloads the stock plugin repositories, browser-auth plugin, and plugin-devtools. Local WASM loading does not require the stock plugin repository.

Configure model accounts and profiles in Dyna's Settings > Accounts and Settings > Profiles; the stock Models page stays unmounted. Dynacho unloads Nacho's provider registry and all eight stock provider adapters, including OpenCode Go. `dyna.model-pool` handles OpenCode Go completions and model listing directly.

```bash
dynacho-host serve \
  --host 127.0.0.1 \
  --port 7420 \
  --data-dir /var/lib/dynacho \
  --config /etc/dynacho/host.toml \
  --token "$NACHO_API_TOKEN" \
  [--safe-mode]
```

`dynacho-host` refuses to bind its main API listener to a non-loopback address without a non-empty Bearer token (`--token` or `NACHO_API_TOKEN`).

For repository access from session boxes, configure `[host]` in `host.toml` (both settings are optional, independent, and have no CLI flags):

```toml
[host]
git_bind = "100.64.0.1:7432"
git_base_url = "http://100.64.0.1:7432"
```

- `git_bind`: `<ip>:<port>` socket address where `dynacho-host` binds its plain-HTTP Git listener.
- `git_base_url`: `http://` or `https://` origin (not a path prefix; `https://` requires TLS termination in front of the listener) passed to `dyna.github` for session remotes, required when preparing a sandbox for a room with repositories (`git_proxy_unconfigured` if unset or invalid).

`dyna.github` checks the session token, the repository, and the push policy, and the host listener then proxies the authorized request to GitHub; session boxes receive a session credential, never the owner's GitHub credential. On a multi-member Incus cluster, every member's boxes must be able to reach that address; a bridge address local to the host is not enough. Use an address on a private network reachable from all members' boxes and restrict listener access to that network.

As an interim owner front door, `dynacho-host` mounts a small `dyna.owner` bridge plugin and exposes `POST /owner/service/{service}/{method}` behind the same Bearer token middleware as `nacho-host-local`, dispatching through `dyna.owner`'s kernel context. Once `dyna-owner-plugin` (`service.dyna_owner`) is built, this route will forward to `service.dyna_owner` instead.

## Building

The plugins build against the `main` branch of [resident-labs/nacho](https://github.com/resident-labs/nacho): Nacho's main plus any fork-only or in-flight PR branches.
