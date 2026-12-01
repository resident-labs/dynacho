# dynacho

[Dyna](https://github.com/resident-labs/dyna), rebuilt as plugins for [Nacho](https://github.com/OlaHulleberg/nacho).

Dyna runs teams of agents: a tree of sessions that post to each other, each working in its own box on one of several machines, on pooled model accounts. Here, each of those pieces is a Nacho plugin. What's generic goes to Nacho itself, and only Dyna's own pieces live in this repo.

## Plugins

| Plugin | What it does | Status |
|---|---|---|
| `dyna.link` | Authenticated loopback HTTP bridge (`POST /link/call`) for box-to-kernel service forwarding with bearer tokens, per-service allowlists, and session identity stamping; a call may take up to 10 minutes and 32 MiB, so a box's model calls fit. | Implemented |
| `dyna.rooms` | The session tree and posts: who can message whom, waking and steering sessions on a post, replies owed, turn settlement, and the live context each session gets before a model request when it changes (contacts, holds, waiting, and when the turn started in UTC and owner time). Pure `dyna-room` rules crate, stateless `dyna-rooms-plugin`, and dual-target `wasm32-wasip2`/native `dyna-rooms-client`. Its Rooms view ends with a composer that posts to the active room as the owner, and, through the `dyna.sessions` slot, a sessions sidebar with a card per open session and a New session field. A session's page (view `dyna.session`) shows the owner's direct messages with that session and a composer that sends one. Each turn runs on the session's profile, or its room's default, through `dyna.profiles`; a session started without a profile takes its caller's (the room's default when the owner starts it), a start naming a profile that does not exist fails, the `session` tool's `set_profile` changes it through an ops request of kind `session.set_profile`, and `get_session` returns a session's record. In a box, `dyna-rooms-client` provides `service.dyna_profiles complete` by forwarding it over the link to the host's `link_complete`, so a box session's model calls run on the host with its profile. Once per host, a host's old `[plugins.rooms.model_config]` becomes a profile named `default` that every room without a default gets as its default, if it names a Claude or GPT model (route `accounts`) or a stock provider without a custom base URL (route `api_key`); open sessions whose profile does not exist are left without one, so they follow the room's default. | Implemented |
| `dyna.responsibilities` | Single source of truth for open session holds, progress timestamps, and parent hand-up transfers with veto hooks. Dual-target `wasm32-wasip2`/native `dyna-responsibilities-plugin`. | Implemented |
| `dyna.checkins` | Hold-agnostic stall detection, rate-limited session check-ins, and parent/owner escalation over `dyna.responsibilities` and `dyna.rooms`. Dual-target `wasm32-wasip2`/native `dyna-checkins-plugin`. | Implemented |
| `dyna.goals` | Room goals with two-level items, journals, `dyna.responsibilities` holds/progress, and parent hand-up/folding on session close. Dual-target `wasm32-wasip2`/native `dyna-goals-plugin`. | Implemented |
| `dyna.ops` | Approval queue, owner questions with `dyna.responsibilities` holds, `ask_owner` grants, and `execute_approved` callbacks. Dual-target `wasm32-wasip2`/native `dyna-ops-plugin`. | Implemented |
| `dyna.profiles` | Agent profiles: a name that decides which model a session runs on (provider, route `accounts` or `api_key`, model, thinking, ratings, cap), one `service.storage` key per profile, and each room's default profile. `resolve` gives rooms the turn's model config and its context window and vision; `complete` (and `link_complete` from a box) runs every model step on the session's own profile, through `dyna.model-pool`'s accounts or the host's `service.llm` with the provider's key added on the host, so no key enters a box. Gives sessions a `profile` tool whose edits are ops requests of kind `profiles.edit`, and contributes the `dyna_profiles` prompt section. Its `link_tool_defs` lets the `profile` tool reach box sessions, and rooms' migration calls its direct `create` and `set_room_default`. Native `dyna-profiles-plugin`; reads sessions through rooms' `get_session`. | Implemented |
| `dyna.ui` | Dyna's app frame. It draws the rail (Home, a tile per room, Settings) through the shell's `left_rail` slot, with a sessions panel beside it in room and session views that shows what plugins put in `dyna.sessions` and that the rail's toggle button or the shell's `toggle_sidebar` hides (the rail itself always shows), registers the Home view and draws it with a card per room plus whatever plugins add to `dyna.home`, and registers its own Settings view (`dyna.settings`, opened by the rail's gear) that lists the settings sections plugins register with the shell, opening on Accounts, plus Appearance, in place of Nacho's Settings with its model, runtime and workspace pages. It keeps the active room and session, the feed depth filter and the settings tab in `service.storage`, handles `ui.select_room`, `ui.select_home`, `ui.select_session`, `ui.set_depth_filter` and `ui.set_settings_tab` from `nacho.ui-registry`. A click on a session opens the `dyna.session` view and never Nacho's conversation. `dynacho-host` unloads Nacho's sidebar and workbench. Ops contributes `status_bar` and `composer_top` and rooms `header_extra` through `service.ui`, and each handles its own `ui_action`; `nacho.ui-registry` does not check callers yet, so any mounted plugin can drive those owner actions, acceptable while every loaded plugin is first-party. Dual-target `wasm32-wasip2`/native `dyna-ui-plugin`. | Implemented |
| `dyna.subscriptions` | Durable scheduled, digest, and event/feed-driven session wakes with single coalesced `service.timer` recovery and `where` filtering. Dual-target `wasm32-wasip2`/native `dyna-subscriptions-plugin`. | Implemented |
| `dyna.workflows` | Durable QuickJS-backed agent-coordinating scripts (`agent()`, `post()`, `serve()`; `run()`, `merge()` and nested `workflow()` are deferred until a workspace-bound exec primitive exists) with deterministic replay over `service.storage` and at-least-once delivery of service events and runs across hosts (leases expire if a holder dies), live reload, resume, pause/steer, and `dyna.responsibilities` holds. Pure `dyna-workflows-core` and native `dyna-workflows-plugin`. | Implemented |
| `dyna.model-pool` | Claude and ChatGPT plan accounts, several per vendor, with sign-in, safe token refresh, and quota-aware routing, and a Model usage card on Home that shows each account's quota windows, and accounts added under Settings > Accounts: Claude or ChatGPT shows the sign-in link, and pasting the address it ends on finishes it. Tokens never leave the plugin. The same page's API providers row opens Nacho's API-key and local-endpoint providers (OpenAI, Anthropic, OpenRouter, Ollama and the rest), where a key is checked with a short test request before it counts as connected. | Implemented |
| `dyna.compute-hosts` | Registry of the machines threads can run on, with atomic capacity reservations and TTL leases over `service.storage` (`service.compute_hosts`). Adds a Machines card to Home: each host's state, boxes and reserved CPU and memory. Dual-target `wasm32-wasip2`/native `dyna-compute-hosts`, with shared types in `dyna-compute-hosts-contracts`. | Implemented |
| `dyna.compute-host-ssh` | SSH and opt-in local provider of compute hosts (`service.compute_host.ssh`), inert until a host is added. Dual-target `wasm32-wasip2`/native `dyna-compute-host-ssh`. | Implemented |
| `dyna.runtime-podman` | Podman container boxes per thread over `service.compute_hosts`, dual-target `wasm32-wasip2`/native (`crates/dyna-runtime-podman`). | Implemented |
| `dyna.images` | Shared per-host container image definitions, content-addressed tagging, and CAS-leased Podman builds across compute hosts. Pure `dyna-images-core` crate and dual-target `wasm32-wasip2`/native `dyna-images-plugin`. | Implemented |
| `dyna.ci` | Ephemeral rootless Podman GitHub Actions runners (`dyna-small`..`dyna-xlarge`) across compute hosts with per-host HTTPS egress proxy, scale-set helper, and per-room image layers. | Implemented |
| `dyna.github` | GitHub PR and issue tracking (sessions get `pr`, `issue` and `github` tools; `pr open` goes through `dyna.ops`; `github api` sends any REST request through one gate that scopes it to the room's repositories and sends writes to `dyna.ops` as requests that climb the session tree; `pr` and `issue` also read, comment, edit, close and reopen, and `pr` reviews, merges and marks ready or draft, through the same gate), ETag/GraphQL polling within request budgets, `dyna.responsibilities` holds, and outside-wrapped notice delivery via `dyna.rooms`. Pure `dyna-github-core` crate and a native-only `dyna-github-plugin` (it stays native because `dyna.ops` calls it back while it waits on `op_submit`). | Implemented |
| `dyna.sharedfs` | One shared folder per room, mounted at `/box/shared` in every box on every host. | Implemented |
| `dyna.context` | Every session's base system prompt: Dyna's prompt adapted to dynacho, set as `agent.system_prompt`'s `base` in place of Nacho's, with the role (root, lead or worker) and the session's name, room and parent taken from `dyna.rooms`. It holds nothing that changes during a session: contacts, holds, waiting and the turn's start time come from rooms' live context before each model request. Sessions outside a room keep Nacho's base. Dual-target `wasm32-wasip2`/native `dyna-context-plugin`. | Implemented |
| `dyna.agents-md` | Loads standing global, room, and active-project `AGENTS.md` files into `agent.system_prompt`. Dual-target `wasm32-wasip2`/native `dyna-agents-md-plugin`. | Implemented |
| `dyna.prompt-diff` | Appends a hidden compact diff when plugin-contributed system prompt sections change after turn 1, instead of rewriting the prompt; baseline per thread in `service.storage`, at-most-once if a crash falls between the baseline write and the loop checkpoint. Dual-target `wasm32-wasip2`/native `dyna-prompt-diff-plugin`. | Implemented |
| `dyna.agy` | Gemini threads through Google's Antigravity CLI. | Planned |

A plugin adds a card to Dyna's Home by registering a slot provider for `dyna.home` on `service.ui.shell`; Home draws the cards below the room list, in priority order.

## Changes to Nacho

These go to Nacho upstream, not here.

Merged: `/turn/stream` scoped to its own session (#1), storage cache race fixes (#9), a cancel no longer lost to a status update (#11), prompt caching for Anthropic requests (#12), Stop reaching a thread's remote runtime (#19), a turn that ends early no longer breaking the session's next turn (#20), compacting a long conversation on request (#26) and automatically near the context window (#27), plugins registering slash commands (#25, #28), the compaction race fix and `/compact` command (#29, #30), and selecting a session as a shell action (#32, #33).

Open: a Back action in the UI shell that returns to the view the user came from, so a UI plugin's pages do not end on the conversation screen (#34, #35).

Landed by Ola in his own shape from our PRs and proposals: the pre-model hook and steering a running turn (#5), sending a message while a turn runs (#18), plugin-contributed system prompt sections (#15, #8), cache token usage (#22, #6) and stripping earlier images for a model without vision (#23).

Closed upstream and kept here instead: remote hosts (#3) and Podman boxes per thread (#13, #17) as `dyna.compute-hosts`, `dyna.compute-host-ssh` and `dyna.runtime-podman`; `prompt-diff` (#16). Atomic storage batches with compare-and-swap (#2, #21) were declined: plugins here take a lock around each read-decide-write instead. Per-plugin caller identity (#4) was closed: plugins here trust their callers. Model switches mid-session (#7), workspace snapshots from a runtime (#14) and the compaction proposal (#24) are closed too.

Numbers refer to [OlaHulleberg/nacho](https://github.com/OlaHulleberg/nacho) PRs and issues.

## Host

`crates/dynacho-host` builds the `dynacho-host` binary, which mounts `nacho-host-local`'s standard Nacho plugins, and 20 of the `dyna.*` plugins (`compute-hosts`, `compute-host-ssh`, `model-pool`, `responsibilities`, `link`, `profiles`, `sharedfs`, `runtime-podman`, `images`, `ci`, `rooms`, `ops`, `github`, `subscriptions`, `workflows`, `goals`, `checkins`, `agents-md`, `context`, `prompt-diff`) natively in topological order, unmounting in reverse order on `SIGTERM`/`SIGINT`.

`dyna.ui` is not compiled in: the host loads it from a `.wasm` in its plugins directory (`<data-dir>/plugins`, or `plugins_dir` under `[host]`) at boot, so a new build is swapped into a running host with `service.kernel_control load_plugin_file` and the same file serves the next boot. A host with no such file starts without that UI and says so.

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

`dynacho-host` refuses to bind a non-loopback address without a non-empty Bearer token (`--token` or `NACHO_API_TOKEN`). Model `provider`, `model`, optional `base_url`, and optional `api_key_env` (resolved from the named environment variable; inline `api_key` in TOML is rejected) come strictly from `host.toml` (`[plugins.rooms.model_config]`), with nothing hardcoded in the binary.

As an interim owner front door, `dynacho-host` mounts a small `dyna.owner` bridge plugin and exposes `POST /owner/service/{service}/{method}` behind the same Bearer token middleware as `nacho-host-local`, dispatching through `dyna.owner`'s kernel context. Once `dyna-owner-plugin` (`service.dyna_owner`) is built, this route will forward to `service.dyna_owner` instead.

## Building

The plugins build against the `main` branch of [resident-labs/nacho](https://github.com/resident-labs/nacho): Nacho's main plus the open upstream PR above.
