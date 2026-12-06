# dyna.rooms-ui

Dyna's rooms screens (room feed, sessions sidebar, session page with transcript, DM composer, and Details panel), loaded as a hot-swappable WASM component.

## Details panel hook

Plugins can contribute sections below `Holds` in the session Details panel by registering a provider on `service.dyna_rooms_ui`:

- `register_details_provider`: `{ id, plugin_id, service, method, priority? }` — persists the provider under `details_provider:<id>` in `service.storage` so it survives WASM hot-swaps.
- `unregister_details_provider`: `{ plugin_id }` — removes all details providers owned by `plugin_id`.

On mount, `dyna.rooms-ui` emits `dyna.rooms_ui.ready` so native plugins mounted earlier can register lazily. On each Details panel render, `dyna.rooms-ui` calls each registered `(service, method)` in `(priority, id)` order with `{ "room_id": "...", "session_id": "..." }` and appends each returned `UiNode` below `Holds`, skipping unavailable or failing providers.
