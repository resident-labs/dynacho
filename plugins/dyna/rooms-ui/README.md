# dyna.rooms-ui

Dyna's rooms screens (room feed, sessions sidebar, session page with transcript, DM composer, and Details panel), loaded as a hot-swappable WASM component.

## Details panel slot (`room_details`)

Plugins can contribute sections below `Holds` in the session Details panel by registering a normal slot provider with `service.ui.shell::register_slot_provider` for slot `"room_details"`:

```json
{
  "id": "my.plugin.section",
  "plugin_id": "my.plugin",
  "service": "service.my_plugin",
  "slot": "room_details",
  "priority": 10
}
```

On each Details panel render, `dyna.rooms-ui` queries `service.ui.shell::list_extensions`, filters `slot_providers` for `slot == "room_details"` sorted by `(priority, id)`, calls each provider's `render_ui` with `{ "slot": "room_details", "room_id": "...", "session_id": "..." }`, and appends each returned `UiSurface.root` below `Holds`.
