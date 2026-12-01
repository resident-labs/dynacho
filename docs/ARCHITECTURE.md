# Dynacho Architecture & Layout

Dynacho rebuilds [Dyna](https://github.com/resident-labs/dyna) as plugins for [Nacho](https://github.com/OlaHulleberg/nacho), following Nacho's core-vs-plugins separation.

## Workspace Layout

```text
dynacho/
├── Cargo.toml                  # Workspace root (all 43 Rust crates in [workspace] members)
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
│   ├── dyna-compute-hosts-contracts/
│   ├── dyna-room/
│   ├── dyna-session-contracts/
│   └── dyna-ui-nodes/
└── plugins/                    # Grouped by domain; plugins outside dyna/ stay Dyna-independent
    ├── dyna/                   # dyna.rooms core + Dyna coordination & UI plugins
    │   ├── checkins/
    │   ├── context/
    │   ├── github/
    │   │   └── core/           # Pure GitHub logic (single-owner sub-crate)
    │   ├── goals/
    │   ├── jobs/
    │   ├── ops/
    │   ├── profiles/
    │   ├── responsibilities/
    │   ├── rooms-ui/
    │   ├── session-inbox/
    │   ├── session-tree/
    │   ├── subscriptions/
    │   ├── ui/
    │   └── workflows/
    │       └── core/           # Pure workflow replay logic (single-owner sub-crate)
    ├── files/
    │   ├── file-store-sharedfs/
    │   ├── office-preview/
    │   └── sharedfs/
    │       └── sharefs/        # Go FUSE/rclone helper binary (dynacho-sharefs)
    ├── machines/
    │   ├── ci/
    │   │   ├── core/           # Pure CI logic (single-owner sub-crate)
    │   │   ├── egress/         # Per-host HTTPS egress proxy binary
    │   │   └── scaleset/       # Go scale-set helper binary (dyna-ci-scaleset)
    │   ├── compute-host-ssh/
    │   ├── compute-hosts/
    │   ├── images/
    │   │   └── core/           # Pure image build logic (single-owner sub-crate)
    │   └── runtime-podman/
    ├── prompts/
    │   ├── agents-md/
    │   └── prompt-diff/
    ├── providers/
    │   ├── accounts/
    │   ├── acp-providers/      # Package dyna-acp-providers (plugin ID dyna.acp-agent)
    │   └── proxy-providers/    # Package dyna-proxy-providers (plugin ID dyna.model-pool)
    ├── remote/
    │   ├── connect/
    │   │   └── relay/          # Connect relay (TypeScript Cloudflare Worker + DO)
    │   ├── link/
    │   └── link-client/        # Dual-target wasm plugin shipped into boxes
    └── ui/
        └── home/
```

### Layout Rules
- **`crates/`** holds only `dynacho-host` and shared libraries/contracts imported by multiple plugins. Never add feature or plugin crates under `crates/`.
- **`plugins/<domain>/<name>/`** groups plugins by domain. `plugins/dyna/` holds Dyna's rooms and coordination plugins; plugins outside `plugins/dyna/` may not require or call services provided inside `plugins/dyna/` (enforced by `plugin_boundaries`).
- **Single-owner helpers** (`core/` logic crates, per-host daemons, Go helpers, Cloudflare Workers) nest inside the plugin directory that owns them, matching Nacho's `plugins/runtime-cloudflare/worker/` and `plugins/plugin-repos/publisher/`.
- **Workspace membership:** All Rust crates stay in root `[workspace] members` so `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, shared `Cargo.lock`, and `[lints] workspace = true` run in one pass.

## Host Boot & Plugin Loading

`crates/dynacho-host` builds the `dynacho-host` binary. At boot it mounts `nacho-host-local`'s standard Nacho plugins, `nacho-media-viewer`, and 26 `dyna.*` plugins natively in topological order (`compute-hosts`, `compute-host-ssh`, `accounts`, `proxy-providers`, `responsibilities`, `link`, `profiles`, `runtime-podman`, `sharedfs`, `file-store-sharedfs`, `office-preview`, `acp-providers`, `images`, `ci`, `connect`, `rooms`, `jobs`, `ops`, `github`, `subscriptions`, `workflows`, `goals`, `checkins`, `agents-md`, `context`, `prompt-diff`) plus the internal owner bridge, unmounting in reverse order on `SIGTERM`/`SIGINT`. (`session-tree` and `session-inbox` are stock-Nacho adapters compiled in the workspace; `dyna.rooms` provides those services natively in `dynacho-host`.)

`dyna.home`, `dyna.ui`, and `dyna.rooms-ui` are loaded as `.wasm` components from `<data-dir>/plugins` (or `plugins_dir` under `[host]`), so UI builds can be hot-swapped live via `service.kernel_control load_plugin_file` and persist across restarts. A host without those `.wasm` files boots without that UI and logs a warning.

After boot, `dynacho-host` unloads Nacho's `orchestration`, `swarm`, and `plugin-devtools` plugins, as well as Nacho's `ui-sidebar` and `ui-workbench`. Agents coordinate through rooms' `session` tool instead.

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

### Box Plugin Shipping
Each session box runs stock `nacho-host-local`. On wake, `dyna.runtime-podman` disables `orchestration`, `swarm`, and `plugin-devtools` in the box and ships `dyna_link_client.wasm` and `dyna_jobs.wasm` from beside the native `dynacho-host` binary into `/box/state/plugins/` whenever the box is fresh or the file's SHA-256 changed.

### Guardrails
`crates/dynacho-host/tests/guardrails.rs` enforces Nacho's hygiene rules across both `crates/` and `plugins/` on every `cargo test --workspace`:
- Every Rust crate inherits `[lints] workspace = true` and `clippy.toml` limits.
- Zero comments (`//` or `/*`) in `.rs` files.
- Source files capped at 1,000 lines (with shrinking baseline in `crates/dynacho-host/tests/baselines/file_size.txt`).
- No inline `#[cfg(test)] mod { ... }` blocks and no `allow(clippy::...)` outside tests.
