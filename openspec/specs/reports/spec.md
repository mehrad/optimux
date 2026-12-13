# reports Specification

## Purpose

What omx report, /report, omx usage and /usage show, so the user can see where the money went, in a terminal or piped.

## Requirements

### Requirement: The report shows where the money went

`omx report` and `/report` SHALL show spending by model, with each model's cost split into uncached input, cache reads, cache writes and output. They SHALL also list the most expensive requests (10 by default, changed with `--top N` or `/report N`), each with its time, project, tier, model, calls, duration, cost and the request text when it was saved.

#### Scenario: Ranking requests

- **WHEN** usage spans several requests
- **THEN** the requests are ranked by cost and each one shows its own calls, steps, duration and request text
- **AND** the cost split for each model adds up to that model's cost
- Test: `report::tests::spending_ranks_requests_and_splits_cost`

#### Scenario: Nothing recorded yet

- **WHEN** there are no requests or model calls in the period
- **THEN** the report says so and points to `omx bench`
- Test: `cli::report_with_nothing_yet`

### Requirement: Usage reads at a glance

`omx usage` and `/usage` SHALL show tables of totals, this month by model and by role, and by project. Each table is sorted by cost, and token counts are short (8.4k, 1.0M).

#### Scenario: No calls

- **WHEN** nothing has been recorded
- **THEN** usage says there are no model calls yet
- Test: `cli::usage_with_no_calls`

#### Scenario: Short token counts

- **WHEN** a token count is shown
- **THEN** it uses k, M or B with at most one decimal
- Test: `usage_cmd::tests::tokens_read_at_a_glance`

### Requirement: Reports work in a terminal and when piped

Report output SHALL use color and Unicode charts in a terminal, and plain ASCII when piped. Table columns stay aligned in both.

#### Scenario: Colored table cells

- **WHEN** a table has colored cells
- **THEN** the columns line up as if there were no color codes
- Test: `plot::tests::table_aligns_columns_and_ignores_color`

#### Scenario: Piped output

- **WHEN** the report is piped
- **THEN** charts are drawn in ASCII
- Test: `plot::tests::line_chart_plain`, `cli::bench_scores_the_conductor_and_report_draws_it`

### Requirement: Requests can be browsed one by one

`omx report --browse` and `/report browse` SHALL open a full-screen view of every request in the period, starting on the model that cost the most. Each request SHALL show what was asked (or that it wasn't saved), how it ran, its tokens, its cost split by kind of token, and each of its model calls in order with that call's tokens, cost and time. The view SHALL filter by model and sort by cost or time. With no terminal it SHALL refuse and point to `--top N`.

#### Scenario: Every request with its calls

- **WHEN** the period has requests with model calls
- **THEN** the browser gets every request, the costliest first, with each request's calls oldest first
- Test: `report::tests::browse_lists_every_request_with_its_calls_in_order`

#### Scenario: Opening on the costliest model

- **WHEN** the browser opens
- **THEN** it shows the requests that used the model that cost the most, what was asked and each call's cost
- Test: `browse::tests::opens_on_the_costliest_model_and_its_requests`

#### Scenario: Changing model and sort

- **WHEN** the user presses m, a or s
- **THEN** the list shows the next model's requests, every request, or the newest first
- Test: `browse::tests::m_cycles_models_and_a_shows_them_all`, `browse::tests::s_sorts_by_newest_and_moving_stays_in_range`

#### Scenario: No terminal

- **WHEN** `omx report --browse` runs with its output piped
- **THEN** it fails and points to `omx report --top N`
- Test: `cli::report_browse_needs_a_terminal`

#### Scenario: In a real terminal

- **WHEN** `omx report --browse` runs in a terminal and the user presses keys and then q
- **THEN** the screen redraws for each key and the terminal is restored on quit
- Checked by: a pty run on macOS (170×46) with m, s, Tab, j and q

### Requirement: The report shows where the money went by day, project and chat

`omx report` SHALL draw a bar for each day with calls (each week once there are more than 14 such days), split by the 3 costliest models and the rest. It SHALL show cost by project, and the 5 chats that cost the most with their time span, requests, the most requests running at once, cost by model, largest context, longest request, and the cost of requests that didn't finish well.

#### Scenario: Grouping a chat

- **WHEN** several requests of one chat overlap in time and one of them fails
- **THEN** the chat counts its requests and calls, how many ran at once, and what the failed one cost
- Test: `report::tests::chats_group_requests_and_count_agents_at_once`

#### Scenario: Days by model

- **WHEN** some days in the period have no calls
- **THEN** only the days with calls get a bar, split by model
- Test: `report_cmd::tests::days_chart_shows_busy_days_split_by_model`, `plot::tests::stacked_bars_split_each_row_and_scale_to_the_largest`

#### Scenario: The costliest chats

- **WHEN** the report is drawn
- **THEN** it names each project's share and each expensive chat's agents at once, context, longest request and failed cost
- Test: `report_cmd::tests::where_section_names_projects_and_expensive_chats`

### Requirement: Money never shows as negative zero

Every amount omx prints SHALL show an empty or zero total as `$0.00`.

#### Scenario: An empty chat

- **WHEN** `/cost` runs in a chat with no calls
- **THEN** it says `$0.00 over 0 calls, 0 tokens`
- Test: `usage_cmd::tests::money_never_shows_minus_zero`
