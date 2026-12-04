# Context handoff policy

`select_history` expects the caller to supply only history after the last explicit context clear. `current_input_seq` is an exclusive upper bound: it excludes the current input and later events, but does not establish a lower boundary.

Use `handoff_budget` with the untouched new prompt, then pass the resulting byte budget to `select_history`. `Ok(None)` needs no handoff prefix. A selection can contain only coverage when no whole item fits; `render_history` keeps selected material separate from the new request.

The effective window, native occupancy, and work reserve are in tokens. Like T3 Code, the estimate charges one token per UTF-8 byte of the JSON-encoded current prompt, including its quotes and escapes, plus 8,192 estimated tokens per image or 4,096 per other attachment. It allows one history byte per remaining token. The separate configured handoff cap is converted at four bytes per token, up to 64,000 bytes. The smaller of those two byte allowances is the selector budget.
