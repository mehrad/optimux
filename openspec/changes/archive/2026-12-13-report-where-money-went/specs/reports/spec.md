## ADDED Requirements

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
