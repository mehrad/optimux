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
