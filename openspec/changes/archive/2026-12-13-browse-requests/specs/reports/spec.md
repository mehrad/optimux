## ADDED Requirements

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
