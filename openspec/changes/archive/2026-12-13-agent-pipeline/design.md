## Context

Background agents live in `Hub` (`crates/omx/src/agents.rs`). It draws a panel of up to
5 running agents above the input and feeds `/agents`, `/agent <n>`, `/compare` and
`/stop`. The status bar (`status_bar` and `LiveChat::status` in `crates/omx/src/chat.rs`)
only counts running agents. Teams (`crates/omx-core/src/team.rs`) are `Solo`, `Split`
(planned parts at the same time) and `Pair` (writer and read-only reviewer at the same
time); a tier's configured team (`config.team(tier)`) turns any task into a pair. Agents
run as tokio tasks (`background::spawn`) and talk to the hub over a channel.

## Goals / Non-Goals

**Goals:** see every agent of the chat and its state at a glance, in order; reach any of
them with a few keys; say something to an agent that is already working; run team members
one after another when one needs the other's work; never start a member that can't answer.

**Non-Goals:** agents starting agents, persistence between runs, ratatui (see the proposal).

## Decisions

### The strip is part of the status bar, not a second panel

The panel above the input stays as it is (detail for agents at work, now with queued
stages). The strip replaces the `N agents working` item and shows every agent of this
chat, not only active ones; it shows the newest six (`+3 earlier` at the left), keeping
a picked agent in view. It is never dropped. A status piece may now carry shorter forms
(joined by `editor::SHORTER`); when the bar is too wide, hints (number 3 and up) go
first, then a piece takes its next shorter form, then other pieces go. The strip's
forms are `#6 write ◐ 3 calls`, then `#6 write ◐`, then `#6◐`. When colors are off it
uses ASCII marks (`v` done, `*` running, `?` waiting, `x` failed, `-` stopped, `.`
queued), `->` for chains and `|` between other agents.

*Alternative:* a separate row under the panel. Rejected: it costs a line on every turn,
and the status bar already has width-aware dropping.

### ↓ on an empty input enters the strip

Tab already takes the suggested next message and Up/Down browse history. ↓ only enters
the strip when the input is empty and the user is not browsing history (↓ at the newest
entry does nothing today), and only when the chat has at least one agent. In the strip,
the input line shows the chosen agent's one-line summary and the keys
(`Enter log · o output · s stop · c compare · @ message · Esc back`). Keys are read by
`editor::State`; the actions go through the same code as the slash commands, so
behavior is the same either way.

`s` asks once (`Stop #6? y/n`), since stopping loses the agent's work in progress.

### Messages go into an inbox read between model calls

Each running agent gets an inbox (`mpsc::UnboundedSender<String>` in `AgentEnv`). The
agent loop drains it before each model call and adds each message as a user turn marked
`[message from the user while you work]`. A message never interrupts a call or a command.
A message to a queued stage is added to its instructions. A message to a finished
agent starts a new task under the same number, tier and model, with its earlier task and
report in its instructions (its full conversation stays in its spawned task, which has
ended), so `/agent 6` shows both. A message to a stopped or failed agent
says so and suggests sending the text as a new request.

### A chain is a list of stages run by the hub

`Team::Chain(Vec<Stage>)`, where a `Stage` has a title, a tier or named agent, a tool set
(`read_only` or the tier's own) and an instruction template. Built-in chains:

| name | stages |
|---|---|
| `search` | `search` (Simple, read-only: find files, read, grep; report facts and paths) → `answer` (the routed tier) |
| `review` | `code` (the routed tier) → `review` (the tier's reviewer, read-only, gets the diff) |

All stages get numbers up front, so the strip shows queued stages (`· queued`). When a stage
reports, the hub starts the next with the original task plus the report (clipped to
`REPORT_CHARS`) and, for `review`, the `git diff` of the files the writer changed. A
failed or stopped stage stops the chain: later stages are marked stopped and one line
says `Chain stopped at #6 code: <reason>`.

`[chains.<name>]` in `config.toml` defines more chains:

```toml
[chains.research]
stages = [
  { title = "search", tier = "simple", tools = "read_only" },
  { title = "answer", tier = "complex" },
]
```

The Conductor's routing answer gains `"team": "chain"` with a chain name (one of the
built-in or configured names) and a `read_only` flag. There is no extra call; a missing or
unknown name falls back to solo.

The configured pair (`config.team(tier)`) becomes the `review` chain: the first profile
writes and the rest review in turn after it. This is the only behavior change for
existing configs, and it is the point of the change.

### Team assembly checks cooldowns first

Before the team announcement, each member's model is checked against `Cooldowns`. A
cooling member is replaced by the tier's next backup that isn't cooling; with none left
it is dropped with `· qwen3:4b-instruct is resting (~59s), so #7 review is skipped`. A
chain whose required stage has no model left runs solo.

### Pretend hand-offs are caught by the hub, not trusted to the model

The agents' instructions (`Hub::agent_work`) say: "You can't start other agents or run
work in the background. Do the work yourself, or say what is left." When a report
contains a hand-off claim (patterns such as `dispatch(ed)? .* agent`,
`start(ed)? .* (background )?agent`, `agent .* will`) and no agent started after it, the
hub adds a yellow line under the report. The check is a heuristic and only marks;
it never hides the report.

## Risks / Trade-offs

- [Chains are slower than pairs: the review waits for the writer] → this is the intent;
  `team = "pair"` in config keeps the parallel pair for anyone who
  wants it.
- [The hand-off check may flag an honest report] → it only adds a line and names the
  reason; the wording patterns are covered by tests with both kinds of report.
- [↓ in the strip may surprise users browsing history] → the strip only takes ↓ when
  the input is empty and not browsing; the input hint says `↓ agents` when that applies.
- [Messages arrive late on long commands] → the strip shows `✉1` on the chip until the
  agent reads it. A message that comes as the model finishes is still read: the turn
  goes on for one more call.
