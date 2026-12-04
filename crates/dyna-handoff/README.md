# Context handoff policy

`select_history` expects the caller to supply only history after the last explicit context clear. `current_input_seq` is an exclusive upper bound: it excludes the current input and later events, but does not establish a lower boundary.

Use `handoff_budget` with the untouched new prompt, then pass the resulting byte budget to `select_history`. `Ok(None)` needs no handoff prefix. A selection can contain only coverage when no whole item fits; `render_history` keeps selected material separate from the new request.
