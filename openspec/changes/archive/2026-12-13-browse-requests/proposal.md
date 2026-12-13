## Why

`/report` lists the ten most expensive requests as text, but the user asked what
exactly the money on Opus paid for: every request on that model, what was asked,
and each model call inside it. Scrolling text can't show 100 requests and the
calls behind each one, or show which calls made a request expensive.

## What Changes

- `omx report --browse` and `/report browse` open a full-screen view (ratatui)
  of every request in the period. It opens on the model that cost the most.
- The left side lists requests by cost or by time, with the cost on the chosen
  model. The right side shows the chosen request: what was asked, how it ran,
  other requests in the same chat, its tokens, its cost split by kind of token,
  a sparkline of each call's cost, and a table of its calls.
- Keys: arrows or j/k to move, Tab between requests and calls, m to change
  the model, a for every model, s to change the sort, q or Esc to quit.
- The text report points to the browser.
- Ships as `[ FEAT ]`: a minor release.

Out of scope: editing or deleting usage, saving text for requests made before
0.23 (it was never stored), and a browser for benchmark runs.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `reports`: adds the request browser.

## Impact

- `crates/omx-core/src/report.rs`: `browse()` returns every request with its calls.
- `crates/omx/src/browse.rs` (new), `main.rs`, `chat.rs`, `report_cmd.rs`.
- New dependency: `ratatui` 0.30, sharing omx's crossterm 0.29.
