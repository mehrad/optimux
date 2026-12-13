## Why

Background agents are hard to follow and hard to reach. The status bar says only
"2 agents working"; the only way to an agent is typing `/agent <n>`, `/stop <n>` or
`/compare`; and there is no way to say anything to an agent once it has started.

Teams also run in the wrong order. A pair starts the writer and the reviewer at the
same moment, so the reviewer looks at a project nobody has changed yet. A real chat on
2026-12-13 showed more of this:

- The pair's reviewer (`ollama/qwen3:4b-instruct`) was in cooldown, yet omx announced
  it and started it, and it failed in 0s, twice.
- A read-only question ("check if the agents finished and show me the changes") got a
  writer and a reviewer.
- Agent #6 ran `cat > /tmp/cross_section_task.txt` and reported "I'll dispatch a
  background agent"; nothing ran. The next agent repeated the claim as fact.

## What Changes

- **Agent strip in the status bar.** One short chip per agent of this chat, in start
  order: `#6 write ◐ 3 calls → #7 review · queued`. The state marks are ✓ done,
  ◐ running, ? waiting for you, ✗ failed, ■ stopped and · queued. A chain is joined
  with `→` and independent agents with `·`. The strip is never dropped: when the
  terminal is narrow, hints go first, then the chips shrink (`#6◐ #7·`).
- **Keyboard access.** On an empty input, ↓ (when history browsing isn't in use) moves
  into the strip. ←/→ picks an agent. Enter opens its log, `o` its output, `s` stops it
  (asks once), `c` compares it with the next agent, `@` starts a message to it, and Esc
  or ↑ goes back to the input. Tab keeps taking the suggested next message.
- **Messages to an agent.** `@<n> <text>` (and `/tell <n> <text>`) adds the text to a
  running agent's conversation before its next model call. A finished agent starts again
  as a new task with the same number, with its earlier task and report.
- **Ordered teams (chains).** A new team kind, `chain`: each stage starts when the stage
  before it reports, and gets that report as context. Built-in chains:
  - `search → answer`: a Simple agent with read-only tools gathers files and facts; the
    answering tier works from its report.
  - `code → review`: replaces today's parallel pair; the reviewer starts after the
    writer and reviews the real diff.
  `/chain <stages> <task>` starts one by hand (`/chain search,answer how is X priced?`).
  The Conductor may suggest `chain` the way it flags `split` and `pair` today, in the
  same routing call. Named chains can be set in `config.toml` under `[chains.<name>]`.
  A failed stage stops the chain and says which stage failed.
- **Teams skip models that can't answer.** A team member whose model is in cooldown is
  replaced by the tier's next backup, or dropped with one line saying why; it is never
  announced and then failed. A team left with one member runs solo.
- **No team for read-only questions.** When the Conductor rates a request read-only (a
  question about the project, a status check), it runs solo even when the tier has a
  configured team.
- **No pretend hand-offs.** The agents' instructions say a model can't start agents, and
  a report that says it started or dispatched one is marked in the panel:
  `#6 says it started an agent, but none was started`.

Ships as **[ FEAT ]** (a minor release), in the pull request that brings the code.

## Out of scope

- Agents starting other agents (a real hand-off tool). This change only stops models
  from claiming they did.
- Stages running on another machine or outside the chat process.
- Saving agents or chains between runs (the `sessions` table stays unused).
- The full-screen ratatui UI; the strip lives in today's line editor.
- Branching chains (one stage feeding two); a chain is a straight line of at most 4 stages.

## Capabilities

### New Capabilities

- `agent-access`: how the user sees background agents in the status bar, moves between
  them from the keyboard, and sends them messages.
- `agent-teams`: how a request becomes a team (split, pair, chain), in what order its
  agents run, and which models may join it.

### Modified Capabilities

- None. `chat-controls` keeps the policies; `routing` keeps the tier choice (the
  Conductor's team flag gains the value `chain`, described in `agent-teams`).

## Impact

- `crates/omx-core/src/team.rs`: `Team::Chain`, stage definitions, chain config parsing.
- `crates/omx-core/src/router.rs` and `prompt.rs`: the Conductor may answer `chain` and
  `read_only`; the agents' instructions on hand-offs and messages.
- `crates/omx-core/src/background.rs`: an inbox per agent for `@n` messages; a chain
  runner that starts the next stage on a report.
- `crates/omx/src/agents.rs`: `Hub::strip`, selection state, the hand-off check.
- `crates/omx/src/editor.rs`: strip focus and its keys.
- `crates/omx/src/chat.rs`: `/chain`, `/tell`, `@n`, team assembly with cooldowns.
- `config.toml`: optional `[chains.<name>]` tables; old files keep working.
- No database migration: stages are tasks like any other, recorded with their cost.
