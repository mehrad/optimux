# agent-teams Specification

## Purpose

How a request becomes a team of agents (split, pair or chain), in what order its agents run, and which models may join it.

## Requirements

### Requirement: Chains run their stages in order

A chain SHALL number all its stages when it starts, start each stage only after the stage before it reports, and give each stage the original task plus the previous stage's report. A `review` stage SHALL also get the diff of the files the writer changed. A failed or stopped stage SHALL stop the chain, mark the later stages stopped and say which stage failed. Every stage SHALL be recorded as its own task with its own cost.

#### Scenario: Search then answer

- **WHEN** the user types `/chain search,answer how is Opus priced?`
- **THEN** #6 search runs with read-only tools, and #7 answer starts only after #6 reports, with #6's report in its context
- Test: `agents::tests::chain_starts_the_next_stage_on_a_report`

#### Scenario: Review sees the real change

- **WHEN** a `code → review` chain's code stage changes `src/a.rs`
- **THEN** the review stage starts after it and its context holds the diff of `src/a.rs`
- Test: `agents::tests::review_stage_gets_the_diff`

#### Scenario: A stage fails

- **WHEN** the first stage of a two-stage chain fails
- **THEN** the second stage is marked stopped without running, and omx prints `Chain stopped at #6 search: <reason>`
- Test: `agents::tests::failed_stage_stops_the_chain`

### Requirement: The Conductor may pick a chain

The Conductor's routing answer MAY name a chain (built-in `search` or `review`, or a `[chains.<name>]` from the config) in the same call that picks the tier. An unknown or missing chain name SHALL fall back to a solo agent. A configured tier team SHALL run as the `review` chain unless `[settings]` says `team = "pair"`.

#### Scenario: Unknown chain name

- **WHEN** the Conductor answers `"team": "chain", "chain": "nope"`
- **THEN** the request runs as one agent and no error is shown
- Test: `team::tests::unknown_chain_falls_back_to_solo` and `chat::tests::the_team_plan_follows_the_request_and_the_settings`

#### Scenario: Configured team becomes a chain

- **WHEN** the simple tier has a team of the named agents `claude` and `qwen`, and `[settings]` has no `team = "pair"`
- **THEN** a simple task starts `#n claude code → #n+1 qwen review`, with review queued
- Test: `team::tests::configured_team_runs_as_review_chain` and `chat::tests::the_team_plan_follows_the_request_and_the_settings`

#### Scenario: A named chain from the config

- **WHEN** `config.toml` defines `[chains.research]` with stages `search` (simple, read_only) and `answer` (complex)
- **THEN** `/chain research <task>` runs those two stages with those tiers and tools
- Test: `config::tests::chains_parse_from_config`

### Requirement: Teams only include models that can answer

Before announcing a team, omx SHALL check each member's model against the provider cooldowns. A cooling named agent SHALL move to its tier when the tier's model or one of its backups can answer, and be left out otherwise, with one line naming the model and the wait. A tier stage none of whose models can answer SHALL be left out. A team left with one member SHALL run solo.

#### Scenario: The reviewer is resting

- **WHEN** a team's reviewer model `ollama/qwen3:4b-instruct` is in cooldown for 59s and no model of the tier can answer either
- **THEN** omx prints `· qwen3:4b-instruct is resting (~59s), so the review stage is skipped.`, runs the writer alone, and never announces the reviewer
- Test: `chat::tests::cooling_member_is_left_out_of_the_team`

#### Scenario: The reviewer moves to its tier

- **WHEN** the reviewer's model is in cooldown but the tier's model can answer
- **THEN** omx prints `· qwen3:4b-instruct is resting (~59s), so the review stage runs on the simple tier.` and the chain keeps both stages
- Test: `chat::tests::cooling_member_is_left_out_of_the_team`

### Requirement: Read-only requests run solo

When the Conductor marks a request read-only, omx SHALL run it as one agent even when the tier has a configured team.

#### Scenario: A status question

- **WHEN** the user asks "check if the agents finished and show me the changes" and the Conductor marks it read-only
- **THEN** one agent answers and no team is announced
- Test: `chat::tests::read_only_request_runs_solo`
