# dynacho

[Dyna](https://github.com/resident-labs/dyna), rebuilt as plugins for [Nacho](https://github.com/OlaHulleberg/nacho).

Dyna runs teams of agents: a tree of sessions that post to each other, each working in its own box on one of several machines, on pooled model accounts. Here, each of those pieces is a Nacho plugin grouped by domain under `plugins/<domain>/<name>/` (`plugins/dyna/` for Dyna's own rooms and coordination plugins; `machines/`, `files/`, `providers/`, `remote/`, `prompts/`, `ui/` for plugins any Nacho app can mount), while `crates/` holds only `dynacho-host` and shared cross-plugin libraries/contracts. What's generic goes to Nacho itself, and only Dyna's own pieces live in this repo.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the workspace layout, host boot order, and guardrails, and [docs/PLUGINS.md](docs/PLUGINS.md) for every plugin's services, methods, and topics.

## Plugins

| Plugin | Path | What it does | Needs | Status |
|---|---|---|---|---|
| `dyna.rooms` | `plugins/dyna` | Session tree and posts: routing, waking and steering sessions, owed replies, turn settlement, live context, profile-backed turns, and `service.session_inbox` / `service.session_tree`. Uses pure `crates/dyna-room`. | `service.storage`, `service.session`. Calls `service.file_store` lazily when present. | Implemented |
| `dyna.ui` | `plugins/dyna/ui` | Dyna's app frame (rail, New room modal, Settings view, active selection, paused-room notice slot provider), loaded as a hot-swappable WASM component. | `service.storage` | Implemented |
| `dyna.rooms-ui` | `plugins/dyna/rooms-ui` | Dyna's rooms screens (room feed, sessions sidebar, session page with transcript/DM composer/Details panel, and `ROOMS` Home card), loaded as a hot-swappable WASM component. | `service.storage`, `service.dyna_rooms`, `service.ui.shell` | Implemented |
| `dyna.ops` | `plugins/dyna/ops` | Approval queue (`grant: true` on `op decide`), session questions that climb the session tree (each session above may answer or forward; only what root forwards reaches the owner), and `execute_approved` callbacks. | `service.storage`. Calls `service.session_tree` and `service.session_inbox` lazily (mounts before rooms). | Implemented |
| `dyna.profiles` | `plugins/dyna/profiles` | Named agent profiles (provider, model, thinking, ratings, cap), host-side model completion, `profile` tool gated via `dyna.ops`, and Settings > Profiles UI. | `service.storage`. Calls `service.session_tree` lazily (mounts before rooms). | Implemented |
| `dyna.context` | `plugins/dyna/context` | Dyna's base system prompt for room sessions and `owner_clock` UTC offset service. | `service.storage`, `service.session_tree`, `service.tools` | Implemented |
| `dyna.github` | `plugins/dyna/github` | GitHub PR/issue tracking, ETag/GraphQL polling, `pr`/`issue`/`github` tools gated through `dyna.ops`, and pure `plugins/dyna/github/core`. | `service.storage`, `service.http`, `service.timer`, `service.github`, `service.tools`, `service.dyna_responsibilities`, `service.session_tree`, `service.session_inbox` | Implemented |
| `dyna.workflows` | `plugins/dyna/workflows` | Durable QuickJS-backed agent-coordinating scripts with deterministic replay (`plugins/dyna/workflows/core`), live reload, pause/steer, and holds. | `service.storage`, `service.dyna_rooms`, `service.session_inbox`, `service.dyna_responsibilities`, `service.dyna_subscriptions`, `service.dyna_link` | Implemented |
| `dyna.session-adapter` | `plugins/dyna/session-adapter` | Stock-Nacho adapter providing `service.session_tree` (`get_node`, `list_nodes`) and `service.session_inbox` (`deliver`, `interrupt_pending`) over `service.session`, `service.runtimes`, and `service.providers` for running Dyna primitives without rooms. | `service.storage`, `service.runtimes`, `service.providers`, `service.session` | Implemented |
| `dyna.responsibilities` | `plugins/dyna/responsibilities` | Single source of truth for open session holds, progress timestamps, parent hand-up transfers with veto hooks, and hold-agnostic stall check-ins/escalations. | `service.storage`. Calls `service.timer`, `service.session_tree`, `service.session_inbox`, and `service.runtimes` lazily when present for stall check-ins. | Implemented |
| `dyna.goals` | `plugins/dyna/goals` | Room goals with two-level items, journals, `dyna.responsibilities` holds/progress, and parent hand-up/folding on session close. | `service.storage`, `service.session_tree` | Implemented |
| `dyna.subscriptions` | `plugins/dyna/subscriptions` | Durable scheduled, digest, and event/feed-driven session wakes with coalesced `service.timer` recovery and `where` filtering. | `service.storage`, `service.timer`, `service.session_inbox`, `service.session_tree` | Implemented |
| `dyna.jobs` | `plugins/dyna/jobs` | Session shell tool over `service.session_inbox` (`deliver`/`interrupt_pending`, `link_deliver`/`link_interrupt`): 30 s foreground wait then background job with wake on exit, early backgrounding on pending interrupt, named compute host runs (`host` argument, `host.exec.<host>` ops gate, `link_host_job`/`link_host_manage`), replacing Nacho's built-in `run_command`. | `service.storage`, `service.timer`, `service.tools`, `service.shell_local`, `service.projects`, `service.session_inbox` | Implemented |
| `dyna.compute-hosts` | `plugins/machines/hosts` | SSH and opt-in local compute hosts with atomic capacity reservations, remote exec, leased SSH forwarding, and Home Machines card (`crates/dyna-compute-hosts-contracts`). | `service.storage`, `service.shell_local`, `service.timer`. Registers with `service.ui.shell` when present. | Implemented |
| `dyna.runtime-boat` | `plugins/machines/runtime-boat` | Standalone boat.dev persistent Ubuntu VM sandbox runtime implementing the sandbox target seam with idle auto-stop and zero credentials in the VM. | `service.storage`, `service.runtimes`, `service.http`, `service.timer` | Implemented |
| `dyna.runtime-podman` | `plugins/machines/runtime-podman` | Podman container boxes per thread over `service.compute_hosts`, shipping box WASM plugins from beside `dynacho-host` at wake. | `service.storage`, `service.runtimes`, `service.http`, `service.compute_hosts`, `service.shell_local`, `service.fs_local`, `service.projects`, `service.session`, `service.timer`. Calls `service.file_store` lazily when present. | Implemented |
| `dyna.sandbox-router` | `plugins/machines/sandbox-router` | Standalone sandbox scheduler routing sessions across ready sandbox runtimes by priority, capacity, and monthly budget with per-session pinning. | `service.storage`, `service.runtimes`, `service.timer`, `service.tools` | Implemented |
| `dyna.images` | `plugins/machines/images` | Shared per-host container image definitions, content-addressed tagging, and leased Podman builds (`plugins/machines/images/core`). | `service.storage`, `service.compute_hosts`, `service.timer` | Implemented |
| `dyna.ci` | `plugins/machines/ci` | Ephemeral rootless Podman GitHub Actions runners (`dyna-small`..`dyna-xlarge`) with `plugins/machines/ci/core`, `plugins/machines/ci/egress`, and Go helper `plugins/machines/ci/scaleset`. | `service.storage`, `service.compute_hosts`, `service.github`, `service.http`, `service.timer`, `service.dyna_images` | Implemented |
| `dyna.sharedfs` | `plugins/files/sharedfs` | One shared folder per room mounted at `/box/shared` across hosts, backed by Go helper `plugins/files/sharedfs/sharefs`. | `service.storage`, `service.compute_hosts`, `service.shell_local`. Registers with `service.runtime.podman` as a box customizer when present. | Implemented |
| `dyna.file-store-sharedfs` | `plugins/files/file-store-sharedfs` | `service.file_store` implementation backed by `plugins/files/sharedfs` with zero-copy `/box/shared` imports, Podman private-path staging, and host confinement. | `service.storage` | Implemented |
| `dyna.office-preview` | `plugins/files/office-preview` | Registers the sandboxed `/dyna/office.html` previewer (`pptxviewjs`, `docx-preview`, `xlsx`) for `.pptx`, `.docx`, and `.xlsx`. | Registers with `service.media_viewer` when present. | Implemented |
| `dyna.accounts` | `plugins/providers/accounts` | Accounts host plugin: provider registry, account metadata/state/preferences/affinity/limits, unified quota router & switching (`dyna.accounts.switch`), Settings > Accounts UI, and Home `MODEL USAGE` card. | `service.storage`, `service.ui.shell` | Implemented |
| `dyna.model-pool` | `plugins/providers/proxy-providers` | Claude, ChatGPT, and OpenCode Go vendor contributor: secret grants, OAuth/API-key sign-in, token refresh, HTTP completions, and usage polling registered with `dyna.accounts`. | `service.storage`, `service.dyna_accounts` | Implemented |
| `dyna.acp-agent` | `plugins/providers/acp-providers` | Shared agent CLI runtime (`RuntimeTarget` `agent-cli`) driving external agent CLIs (Antigravity, Mistral Vibe, Claude Code) with loopback sandbox MCP bridges over `sandbox-contracts` and `agent_cli.mcp_servers` hook, registered with `dyna.accounts`. | `service.storage`, `service.runtimes`, `service.session`, `service.tools`, `service.dyna_accounts`. Calls `service.file_store` lazily when present. | Implemented |
| `dyna.connect` | `plugins/remote/connect` | Machine-side Connect plugin (`dyna.connect`) with Ed25519 relay auth, `cloudflared` tunnel supervision, DPoP browser sessions, and nested Connect relay (`plugins/remote/connect/relay`). | `service.storage`, `service.timer` | Implemented |
| `dyna.link` | `plugins/remote/link` | Authenticated loopback HTTP bridge (`POST /link/call`) for box-to-kernel service forwarding with bearer tokens, per-service allowlists, and session identity stamping; forwards host tools (`link_tool_defs`), `agent.system_prompt`, and `agent.pre_model`. | `service.storage` | Implemented |
| `dyna.link-client` | `plugins/remote/link-client` | Dual-target WASM plugin shipped into each box at wake to forward host tools, `service.dyna_profiles complete`, `agent.system_prompt`, and `agent.pre_model` over `dyna.link`. | `service.http` | Implemented |
| `dyna.agents-md` | `plugins/prompts/agents-md` | Loads standing global, room, and active-project `AGENTS.md` files into `agent.system_prompt`. | `service.storage`, `service.fs_local`, `service.projects` | Implemented |
| `dyna.prompt-diff` | `plugins/prompts/prompt-diff` | Appends hidden compact diffs when the system prompt changes after turn 1 instead of rewriting the prompt. | `service.storage` | Implemented |
| `dyna.home` | `plugins/ui/home` | Standalone Home host view (`home` / `dyna_home_main`), notice slot (`home_notices`), empty state, and `home_cards` slot, loaded as a hot-swappable WASM component. | `service.ui.shell` | Implemented |

A plugin adds a card to Home by registering a slot provider for `home_cards` on `service.ui.shell`; `dyna.home` renders cards in priority order (Rooms at 0, Machines at 10, Model Usage at 20).

Plugins build their UI nodes with `dyna-ui-nodes`, a library of pure `UiNode` builders (rows, text, buttons, settings groups) that each plugin links statically; it holds no state, calls no service and names no plugin, so plugins stay independent and hot-swappable.

## Changes to Nacho

These go to Nacho upstream, not here.

Merged: `/turn/stream` scoped to its own session (#1), storage cache race fixes (#9), a cancel no longer lost to a status update (#11), prompt caching for Anthropic requests (#12), Stop reaching a thread's remote runtime (#19), a turn that ends early no longer breaking the session's next turn (#20), compacting a long conversation on request (#26) and automatically near the context window (#27), plugins registering slash commands (#25, #28), the compaction race fix and `/compact` command (#29, #30), selecting a session as a shell action (#32, #33), a Back action in the UI shell that returns to the view the user came from (#34, #35), a turn stopped while the model is replying ending as stopped (#36), plugins replacing a built-in tool (#38, #40), virtual-list row heights, scrollbar sizing, send-to-bottom and UI update delivery fixes (#41, #42, #43, #44), a wasm plugin emitting an event to itself during a call no longer deadlocking (#45), a failing system prompt interceptor failing the turn instead of running on the bare prompt (#37, #57), OpenCode Go requests carrying the `x-opencode-session` header (#47, #48), provider HTTP errors carrying their status in the fault code (#49, #50), `/clear` starting a new conversation in the same session (#51, #52), `service.runtimes` forwarding `steer` to the thread's runtime (#53, #54), single-use host WebSocket auth tickets (#55), the `nacho-web` browser renderer (#46, #56) with modal clamp (#63), inner drawer (#64), composer suggestions (#65), hover/click-through under overlays (#66) and narrow-viewport row wrapping (#68), `service.session.get_session` (#67), text input inset (#58), full-window overlays (#59), Secondary select trigger width (#60), composer suggestions with `service.commands list` (#61), generic `service.file_store`, `/files` routes, and `file-store-local` (#70), turn attachments and composer `attachment_scope` (#71), the `ui-shell` `overlay` slot (#72), and `nacho-web` single-line trailing row actions and icon fallback (#62).

Open: none.

Landed by Ola in his own shape from our PRs and proposals: the pre-model hook and steering a running turn (#5), sending a message while a turn runs (#18), plugin-contributed system prompt sections (#15, #8), cache token usage (#22, #6) and stripping earlier images for a model without vision (#23).

Closed upstream and kept here instead: remote hosts (#3) and Podman boxes per thread (#13, #17) as `dyna.compute-hosts` and `dyna.runtime-podman`; `prompt-diff` (#16). Atomic storage batches with compare-and-swap (#2, #21) were declined: plugins here take a lock around each read-decide-write instead. Per-plugin caller identity (#4) was closed: plugins here trust their callers. Model switches mid-session (#7), workspace snapshots from a runtime (#14) and the compaction proposal (#24) are closed too.

Numbers refer to [OlaHulleberg/nacho](https://github.com/OlaHulleberg/nacho) PRs and issues.

## Host

`crates/dynacho-host` builds the `dynacho-host` binary, which mounts `nacho-host-local`'s standard Nacho plugins, `nacho-media-viewer`, and 24 `dyna.*` plugins (`hosts`, `accounts`, `proxy-providers`, `responsibilities`, `link`, `profiles`, `runtime-podman`, `sharedfs`, `file-store-sharedfs`, `office-preview`, `acp-providers`, `images`, `ci`, `connect`, `rooms`, `jobs`, `ops`, `github`, `subscriptions`, `workflows`, `goals`, `agents-md`, `context`, `prompt-diff`) natively in topological order, unmounting in reverse order on `SIGTERM`/`SIGINT`.

`dyna.home`, `dyna.ui` and `dyna.rooms-ui` are not compiled in: the host loads each from a `.wasm` in its plugins directory (`<data-dir>/plugins`, or `plugins_dir` under `[host]`) at boot, so a new build is swapped into a running host with `service.kernel_control load_plugin_file` and the same file serves the next boot. A host without one of these files starts without that UI and says so. As a wasm plugin `dyna.ui` subscribes only to topics that other plugins emit: the kernel delivers an event to its subscribers inline while the wasm runtime holds the plugin's one lock, so a plugin that subscribes to a topic it emits, or makes another plugin emit, during its own mount or a call hangs the host at boot. A room's pause reaches it on rooms' `dyna.room.paused`.

It unloads Nacho's `orchestration` and `swarm` plugins after boot: agents delegate and coordinate through rooms' `session` tool, and Nacho's thread and swarm tools would only report wrong states for sessions that live in rooms. It also unloads `plugin-devtools`, whose 18 tools are for customizing Nacho itself and only mislead a Dyna session. A box runs Nacho's own `nacho-host-local` with the standard set, so before a box's first turn `dyna.runtime-podman` disables the same list there, on every wake, since a restarted box host starts with the full set again.

```bash
dynacho-host serve \
  --host 127.0.0.1 \
  --port 7420 \
  --data-dir /var/lib/dynacho \
  --config /etc/dynacho/host.toml \
  --token "$NACHO_API_TOKEN" \
  [--safe-mode]
```

`dynacho-host` refuses to bind a non-loopback address without a non-empty Bearer token (`--token` or `NACHO_API_TOKEN`).

As an interim owner front door, `dynacho-host` mounts a small `dyna.owner` bridge plugin and exposes `POST /owner/service/{service}/{method}` behind the same Bearer token middleware as `nacho-host-local`, dispatching through `dyna.owner`'s kernel context. Once `dyna-owner-plugin` (`service.dyna_owner`) is built, this route will forward to `service.dyna_owner` instead.

## Building

The plugins build against the `main` branch of [resident-labs/nacho](https://github.com/resident-labs/nacho): Nacho's main plus any fork-only or in-flight PR branches.
