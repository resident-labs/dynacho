# Dynacho Architecture & Layout

Dynacho rebuilds [Dyna](https://github.com/resident-labs/dyna) as plugins for [Nacho](https://github.com/OlaHulleberg/nacho), following Nacho's core-vs-plugins separation.

## Workspace Layout

```text
dynacho/
├── Cargo.toml                  # Workspace root (Rust crates in [workspace] members)
├── clippy.toml                 # Nacho-strict clippy limits, enforced by guardrails
├── wasm-plugins.txt            # Crates built by scripts/build-wasm-plugins.sh
├── docs/
│   ├── ARCHITECTURE.md         # This document
│   └── PLUGINS.md              # Plugin catalog: services, methods, topics
├── scripts/
│   └── build-wasm-plugins.sh   # Builds wasm32-wasip2 components listed in wasm-plugins.txt
├── crates/                     # Host binary + shared cross-plugin libraries/contracts ONLY
│   ├── dynacho-host/           # Native host binary mounting Nacho + Dyna plugins
│   ├── dyna-accounts-contracts/
│   ├── dyna-machines-contracts/
│   ├── dyna-room/
│   ├── dyna-session-contracts/
│   ├── dyna-ui-nodes/
│   └── sandbox-codemode/
└── plugins/                    # Grouped by domain; plugins outside dyna/ stay Dyna-independent
    ├── dyna/                   # dyna.rooms core + Dyna coordination & UI plugins
    │   ├── context/
    │   ├── goals/
    │   ├── jobs/
    │   ├── machine-tools/
    │   ├── ops/
    │   ├── profiles/
    │   ├── responsibilities/
    │   ├── rooms-ui/
    │   ├── session-adapter/
    │   ├── skills/
    │   ├── subscriptions/
    │   ├── ui/
    │   └── workflows/
    │       └── core/           # Pure workflow replay logic (single-owner sub-crate)
    ├── files/
    │   └── office-preview/
    ├── machines/
    │   ├── machines/
    │   ├── runtime-boat/
    │   └── runtime-incus/
    ├── prompts/
    │   ├── agents-md/
    │   └── prompt-diff/
    ├── providers/
    │   ├── accounts/
    │   ├── acp-providers/      # Package dyna-acp-providers (plugin ID dyna.acp-agent)
    │   ├── model-usage/        # Package dyna-model-usage (plugin ID dyna.model-usage)
    │   ├── provider-pool/      # Package dyna-provider-pool (plugin ID dyna.provider-pool)
    │   └── proxy-providers/    # Package dyna-proxy-providers (plugin ID dyna.model-pool)
    ├── remote/
    │   └── connect/
    │       └── relay/          # Connect relay (TypeScript Cloudflare Worker + DO)
    └── ui/
        └── home/
```

### Layout Rules
- **`crates/`** holds only `dynacho-host` and shared libraries/contracts imported by multiple plugins. Never add feature or plugin crates under `crates/`.
- **`plugins/<domain>/<name>/`** groups plugins by domain. `plugins/dyna/` holds Dyna's rooms and coordination plugins; plugins outside `plugins/dyna/` may not require or call services provided inside `plugins/dyna/` (enforced by `plugin_boundaries`).
- **Single-owner helpers** (`core/` logic crates, per-host daemons, Go helpers, Cloudflare Workers) nest inside the plugin directory that owns them, matching Nacho's `plugins/runtime-cloudflare/worker/` and `plugins/plugin-repos/publisher/`.
- **Workspace membership:** All Rust crates stay in root `[workspace] members` so `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, shared `Cargo.lock`, and `[lints] workspace = true` run in one pass.

## Host Boot & Plugin Loading

`crates/dynacho-host` builds the `dynacho-host` binary. It starts the standard Nacho kernel (keeping the upstream `nacho.github` service mounted while hiding its model-facing tools via `service.tools.hide_plugin_tools`) and unloads the stock plugins listed below. It then loads local WASM plugins unless safe mode is enabled, and mounts the native stack: Dyna core services, runtimes and attachments (including `nacho-file-store-local` and `nacho-media-viewer`), Connect, room coordination, prompt hooks, and the internal owner bridge. At shutdown it unloads the plugins it added in reverse order. The standalone `dyna.session-adapter` is not mounted; `dyna.rooms` provides `service.session_tree` and `service.session_inbox`.

`dyna.home`, `dyna.ui`, and `dyna.rooms-ui` are loaded as `.wasm` components from `<data-dir>/plugins` (or `plugins_dir` under `[host]`), so UI builds can be hot-swapped live via `service.kernel_control load_plugin_file` and persist across restarts. A host without those `.wasm` files boots without that UI and logs a warning.

Before loading Dyna plugins, `dynacho-host` unloads `nacho.compute.local`, `nacho.orchestration`, `nacho.swarm`, `nacho.plugin-devtools`, `nacho.ui.sidebar`, `nacho.ui.conversation`, and `nacho.ui.workbench`. `nacho.compute.registry` stays mounted so sessions route compute through `service.compute` and fail closed without a remote compute provider. Agents coordinate through rooms' `session` tool, and there is no stock conversation fallback.

The same boot step unloads `nacho.providers` and all eight stock provider adapters (Anthropic, DeepSeek, OpenAI, OpenRouter, Gemini, Ollama, Alibaba Token Plan, and OpenCode Go), along with `nacho.plugin-repos` and `nacho.host.browser-auth`. Local WASM loading is separate from the stock plugin repository.

`dyna.model-pool` sends OpenCode Go completion requests directly and serves its model list from a static catalog. Neither operation uses the stock provider registry or adapter. The stock Models page stays unmounted; users configure model accounts and profiles in Dyna's Settings > Accounts and Settings > Profiles.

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

### Connect browser listener

The separate Connect listener serves the Connect sign-in page and assets, relay and browser-session endpoints, web assets, and the Office preview page. Its authenticated browser routes allow UI reads and actions (`GET /ui`, `POST /ui/action`), attachment uploads and reads (`POST /files`, `GET /files/{id}`), and ticket issuance (`POST /auth/ws-ticket`). It does not expose the main host API or generic owner service calls.

`GET /ws` consumes a short-lived, single-use ticket. The socket sends only `ui.updated` and `connect.routes_updated` refresh signals, without forwarding the original event payloads. It does not dispatch client messages as RPC calls.

### Guardrails
`crates/dynacho-host/tests/guardrails.rs` enforces Nacho's hygiene rules across both `crates/` and `plugins/` on every `cargo test --workspace`:
- Every Rust crate inherits `[lints] workspace = true` and `clippy.toml` limits.
- Zero comments (`//` or `/*`) in `.rs` files.
- Source files capped at 1,000 lines (with shrinking baseline in `crates/dynacho-host/tests/baselines/file_size.txt`).
- No inline `#[cfg(test)] mod { ... }` blocks and no `allow(clippy::...)` outside tests.
