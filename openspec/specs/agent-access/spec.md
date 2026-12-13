# agent-access Specification

## Purpose

How the user sees the chat's background agents in the status bar, in order, reaches any of them from the keyboard, and sends them messages while they work.

## Requirements

### Requirement: The status bar shows every agent in order

An interactive chat SHALL show one chip per background agent of the chat in the status bar, in start order, with its number, its role or stage, and its state. Agents of a chain SHALL be joined with `→`, other agents with `·`. The strip SHALL never be dropped: when the terminal is narrow, hints go first, then the chips shrink to number and mark.

#### Scenario: A chain with one stage running

- **WHEN** a `search → answer` chain is at work and its search stage has made 3 calls
- **THEN** the status bar shows `#6 search ◐ 3 calls → #7 answer · queued`
- Test: `agents::tests::strip_shows_a_chain_in_order`

#### Scenario: Narrow terminal

- **WHEN** the terminal is 60 columns wide and three agents exist
- **THEN** the chips shrink to `#6◐ #7? #8✓` and the routing and mode items stay visible
- Test: `editor::tests::a_piece_takes_its_shorter_forms_before_others_go`; also checked in a pseudo-terminal at 60 and 160 columns.

#### Scenario: Colors off

- **WHEN** output is piped or colors are off
- **THEN** the strip uses ASCII marks (`*` running, `?` waiting, `v` done, `x` failed, `-` stopped, `.` queued), `->` between stages and `|` between other agents
- Test: `agents::tests::strip_is_ascii_without_colors`; also checked in a pseudo-terminal with `NO_COLOR=1`.

### Requirement: Agents are reachable from the keyboard

When the input is empty, history browsing is not in use, and the chat has at least one agent, ↓ SHALL move focus to the agent strip. In the strip, ←/→ SHALL pick an agent, Enter SHALL show its log, `o` its output, `s` SHALL stop it after one confirmation, `c` SHALL compare it with the next agent, `@` SHALL fill the input with `@<n> `, and Esc or ↑ SHALL return to the input. Each action SHALL behave as its slash command does.

#### Scenario: Open an agent's log

- **WHEN** the user presses ↓, → and Enter with agents #6 and #7 in the strip
- **THEN** omx prints what `/agent 7` prints and focus returns to the input
- Test: `editor::tests::strip_keys_pick_and_open_an_agent`

#### Scenario: Tab and history keep working

- **WHEN** the input is empty and a suggested next message is shown
- **THEN** Tab takes the suggestion, ↑ browses history, and only ↓ enters the strip
- Test: `editor::tests::strip_does_not_take_tab_or_history`

#### Scenario: Stopping asks once

- **WHEN** the user presses `s` on a running agent
- **THEN** omx asks `Stop #6? y/n` and stops it only on `y`
- Test: `editor::tests::strip_stop_asks_first`

### Requirement: The user can message an agent

`@<n> <text>` and `/tell <n> <text>` SHALL deliver the text to agent n. A running agent SHALL receive it before its next model call, never during a call or a command, and a queued stage when it starts. Unread messages SHALL show on the agent's chip. A stopped or failed agent SHALL refuse the message and suggest sending it as a new request.

#### Scenario: Message a running agent

- **WHEN** the user types `@6 also update the tests` while #6 runs a command
- **THEN** #6's chip shows `✉1` until it reads it, and #6's next model call includes the message (added to the last tool result, or as a user turn)
- Test: `crates/omx-core/tests/background.rs::inbox_is_read_before_the_next_call` and `agents::tests::a_message_shows_on_the_chip_until_it_is_read`

#### Scenario: Message a failed agent

- **WHEN** the user types `@7 try again` and #7 failed
- **THEN** omx says #7 failed and suggests sending the text as a new request
- Test: `agents::tests::message_to_a_failed_agent_is_refused`

### Requirement: A finished agent goes on with a message

A message to a finished agent SHALL start it again as a new task under the same number, on the same tier and model, with its earlier task and report in its instructions.

#### Scenario: Message a finished agent

- **WHEN** the user types `@6 now run the tests` after #6 reported
- **THEN** #6 starts again with the same tier and model and its earlier report in its instructions, and `/agent 6` shows both tasks
- Test: `agents::tests::message_continues_a_finished_agent`

### Requirement: Reports don't pretend to start agents

Agents' instructions SHALL say that a model can't start agents or run work in the background. A report that claims to have started or dispatched an agent, when no agent started after it, SHALL be marked with one line under the report.

#### Scenario: A pretend hand-off

- **WHEN** #6 reports "I'll dispatch a background agent to implement the steps" and no agent starts
- **THEN** a yellow line under the report reads `#6 says it started an agent, but none was started`
- Test: `agents::tests::pretend_hand_off_is_marked`

#### Scenario: An honest report

- **WHEN** a report says "agent #5 wrote the guide; I didn't change any code"
- **THEN** no line is added
- Test: `agents::tests::honest_report_is_not_marked`
