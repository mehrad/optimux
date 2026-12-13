## Why

To answer "what did the $11 on Opus pay for", the report listed requests one by
one, and finding that $5.22 was one Subject_GAME chat with 4 agents running at
once took a manual database query. The 30-day cost line was mostly a flat line
at $0, `omx usage` tables had no sense of proportion, and `/cost` printed
"$-0.0000" for an empty chat.

## What Changes

- The report's spending chart is a bar per day with calls (per week past 14
  such days), each split by model, with calls and savings.
- A new "Where the money went" section: cost by project, then the 5 chats that
  cost the most, each with its time span, requests, how many ran at once, cost
  by model, the largest context, the longest request, and what requests that
  didn't finish well cost.
- `omx usage` tables by model, role and project get a share column with a bar.
- `/cost` uses the same money and token format, shows per-model bars for the
  project, and never prints a negative zero.
- Ships with the request browser as `[ FEAT ]`.

Out of scope: the routing, benchmark and quality sections.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `reports`: spending by day, project and chat; shares in usage; `/cost` format.

## Impact

`crates/omx-core/src/report.rs` (`ProjectSpend`, `ChatSpend`, `Day::cost_by_model`),
`crates/omx/src/report_cmd.rs`, `usage_cmd.rs`, `plot.rs` (`stacked_bars`), `chat.rs`.
