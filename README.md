# omx

**A terminal coding agent that sends each request to a cheap model or a strong one, tracks every token and what it costs, and asks before it runs commands or changes files.**

omx is a terminal-first Rust rewrite of [Optimux](https://github.com/optiware-ai/optimux), the self-hosted web workspace it is forked from. It runs as one program with no server: you run `omx` in a project folder and chat there.

> **Status:** early. The core works and is tested (routing, tools, escalation, memory, usage, GitHub sign-in), but the chat UI is a plain streaming line interface for now.

### How it works

- **Conductor:** a small model sorts each request into *simple* or *complex*. You can turn it off.
- **Simple:** a cheap model does most of the work.
- **Complex:** a strong model takes the hard tasks. It is also the yardstick for savings: what the same tokens would have cost on it.
- **Escalation:** when the Simple model gets stuck (it reaches its step limit or repeats the same tool call), the request moves to Complex. By default omx asks you before it switches. If a provider fails, omx falls back to the other model.
- **Agents:** at a terminal, each task runs as a background agent of its tier while you keep chatting. The Conductor answers conversation (greetings, "how is it going?") in the chat itself, and sends work to a Simple or a Complex agent. Each tier's agent has its own setup: Simple works directly, Complex plans first and runs the checks before it reports.
- **Tools:** the model can run shell commands, write and edit files, and save notes to memory. Each command and file change is shown first (file changes as a diff), and you answer `y`, `n`, or `n` with a reason the model is told.
- **Secrets stay out of model commands:** commands the model runs get an allow-listed environment, so API keys, `GH_TOKEN` and `GITHUB_TOKEN` never reach them, and saved keys are hidden in their output.

### Install

One line, with no Rust needed. It downloads the prebuilt `omx` for your Mac or Linux machine (Intel or ARM) from the latest GitHub Release, checks its SHA-256, puts it in `~/.local/bin` and starts it:

```sh
curl -fsSL https://raw.githubusercontent.com/mehrad/optimux/main/install.sh | sh
```

It always installs the latest release and says which version it is downloading. Run it again to upgrade: it says when it upgrades omx (`Upgrading omx 0.11.0 -> 0.12.0`), and just starts omx when it is up to date. Options, after `sh -s --`: `--version vX.Y.Z`, `--dir PATH` and `--no-start`.

To build from source instead (needs a recent stable Rust; the repository builds with the version in `rust-toolchain.toml`):

```sh
cargo install --git https://github.com/mehrad/optimux omx --locked
```

### Quick start

```sh
cd ~/code/my-project
omx               # chat in this project
```

The first run sets omx up by itself:

1. If you used Optimux, it copies its memory, models, routing and keys from `~/.optimux` once. It only reads from that folder.
2. Otherwise, if your environment has `OPENAI_API_KEY`, `GEMINI_API_KEY` or `DEEPSEEK_API_KEY`, omx uses that provider with no questions. Conductor and Simple get the provider's cheap models, and Complex gets its strongest.
3. A Claude key (`ANTHROPIC_API_KEY`) is never used on its own. If it is the only key, omx asks first and reminds you to check that using it from a third-party tool fits Anthropic's terms for your account.
4. If none of these apply, omx walks you through the router: for each role (Conductor, Simple, Complex) you pick a model from an arrow-key menu that shows its price. The first time you pick a provider, omx signs you in: it can open the provider's API-key page, you paste the key, and omx checks it with one free call. Each role can use a different provider and hold more than one model.

At a terminal this starts with omx's fish, drawn in color. With scripted input (a pipe), step 4 is one line-by-line question instead: the provider, then its key.

Run `omx init`, `/init models` or `/router setup` to configure the roles. Open `/router complex` to edit just Complex. Add models, change their order and choose **Ordered backups** or **Work together**. The Conductor uses ordered backups only. Set `OMX_NO_BROWSER=1` to never open a browser (omx doesn't over SSH either).

### Upgrading from ChatGPT subscription sign-in

OMX has removed the earlier ChatGPT subscription integration. If an existing role or team used it, run `omx init` and choose a replacement. Use an OpenAI API key for OpenAI models, or select another provider or local Ollama. API usage is billed separately from ChatGPT subscriptions. If a project's `.omx/config.toml` still names a retired `codex/…` model, update that assignment as well. Historical usage stays in the local database.

### Commands

| Command | What it does |
|---|---|
| `omx` | Chat in the project of the current folder (the git top-level folder, or the folder itself) |
| `omx init` | Change the provider, its key, or the three models (the first `omx` run sets them up) |
| `omx import [--from DIR] [--force]` | One-time copy from Optimux (`~/.optimux`) |
| `omx usage [--project]` | Calls, tokens and cost for today, the last 7 days, this month and all time, plus savings |
| `omx report [--project] [--days N] [--bench] [--json]` | Charts in the terminal: how requests were routed and escalated, cost per day against putting everything on the Complex model, cost by model, and routing benchmark runs |
| `omx bench [--model M]… [--suite FILE] [--repeat N] [--yes] [--json]` | Measure the Conductor: send labelled prompts and score its picks (see [Measuring routing](#measuring-routing)) |
| `omx memory show\|edit\|undo\|history\|export\|import` | Personal, professional and project memory, with every change versioned and undoable |
| `omx github status\|login\|logout` | The GitHub sign-in omx uses for git |

Commands inside the chat. At a terminal, typing `/` opens a menu of them that narrows as you type (↑↓ to pick, Tab to complete, Enter to run). A status bar under the input shows the mode, the router (the model the chat is on is lit), what the chat has cost, and every background agent in the order it started: `#6 search ◐ 3 calls → #7 answer · queued` (◐ running, ? waiting for you, ✓ done, ✗ failed, ■ stopped, · queued; `→` joins the stages of a chain). On a narrow terminal it shrinks to `#6◐ → #7·`; with colors off it uses `* ? v x - .` and `->`.

**Reaching an agent.** On an empty input, ↓ moves into the agents in the status bar. ← → picks one; Enter shows its log, `o` its latest command output, `s` stops it (y to confirm), `c` compares it with the next agent, `@` starts a message to it, and Esc or ↑ goes back to the input. Each key does what its command does.

| Command | What it does |
|---|---|
| `/agents` | The background agents of this chat: what each works on, its status, steps and cost |
| `/agent <n>` | Everything agent n did (commands, output, diffs) and its report |
| `/stop <n\|all>` | Stop a background agent, or all of them. Stopping a stage of a chain stops the stages after it |
| `@<n> <message>`, `/tell <n> <message>` | Send agent n a message. A running agent reads it before its next model call; a finished one starts again on it, with its earlier task and report |
| `/chain <stages\|name> <task>` | Agents one after another, each starting from the last one's report: `/chain search,answer how is X priced?`. Stages: `search`, `plan`, `answer`, `code`, `review` |
| `/pair [agent agent…] <task>` | Run one task on two (or more) named agents at once: the first makes the changes, the others only read and review |
| `/split [task]` | Split a task into independent parts, one background agent each (2 to 4). With no task, it splits the latest plan or task in the chat |
| `/mode teams on\|off` | Let the Conductor start a split, a pair or a chain on its own (on by default) |
| `/compare <n> <n>` | The reports of agents n and n, one after the other |
| `/simple [msg]`, `/complex [msg]` | Pin this chat to the cheap or the strong model |
| `ultrathink` in a message | Send that message to the Complex model, thinking as hard as it can |
| `/model <id>`, `/model auto` | Send every message to one model, or go back to routing |
| `/mode [supervised\|checkpointed\|auto]` | Show or change how much runs without asking (saved) |
| `/mode reads on\|off` | Let read-only commands (`ls`, `cat`, `head`, `grep`, `find`, `git status`…) go ahead without asking (on by default) |
| `/router` or `/route` | Show the effective Conductor, Simple and Complex models, including backups and teams |
| `/router conductor\|simple\|complex [model]` | Change one of them, from a menu or by id (saved for every chat; signs in to a new provider) |
| `/conductor [model\|off]` | The same as `/router conductor` |
| `/router setup` or `/init models` | Edit all three role assignments |
| `/new` | Start a new chat |
| `/cost` | What this chat and this project cost, and what routing saved |
| `/usage [project]` | Calls, tokens, cost and savings across all projects (or this one), like `omx usage` |
| `/rate [#agent] up\|down\|skip\|clear` | Save optional feedback for a finished answer locally |
| `/report [project\|bench\|quality]` | The charts of `omx report` for the last 30 days |
| `/bench [model…]` | Run the routing benchmark on the Conductor (or the models given), like `omx bench --yes` |
| `/memory` | Show the memory the model is given |
| `/help`, `/exit` | Show the commands, or leave (Ctrl-D also leaves) |

#### Background agents

When you send a task, the chat names the agent that took it (`Agent #2 (complex, claude-sonnet-5-5) works on it in the background`) and is ready for your next message at once. You can start more agents, or ask how one is going: the chat model sees every agent's task, status and report.

- **Panel:** the agents at work show above the input, one line each, with the last command or file they touched and how long they have run.
- **Steps:** each agent's plan and steps print as they happen, one short line each: `#1 ● Read README.md · 100 lines`, `#1 ● Find *.gd in scripts · 20 lines`, `#1 ✗ Run cargo test · exit 101`, `#1 ✎ edit src/a.rs (+3 −1)`.
- **Questions:** an agent that needs your OK waits for you. Its command or diff shows above the input, which becomes the answer row: `y` to allow, `a` to allow it and the rest of that agent's task (the hard limits still ask), `n` to refuse, or `n <why>` to refuse and tell it why. Esc puts the question aside, and Enter on an empty line brings it back. A question takes the input only when you aren't typing, and anything that isn't an answer is sent as a normal message, so a message typed just as a question appears never becomes an answer.
- **Inspect command output:** use `/agent <n> output` to open the latest captured output without filling the live chat with it.
- **Model-call limit:** the question shows the model, its allowance and the recorded cost. Press `m` for another allowance on the same model, `e` to switch if offered, or `s` to stop and keep existing edits. The choices stay visible while you type.
- **Automation:** the status line shows action approvals, model routing and the escalation policy. After repeated ordinary approvals or a per-agent `a` grant, OMX can suggest `/mode auto`. Tab fills the command, and submitting it changes the setting.
- **Reports:** when an agent finishes, its report prints in a frame under a line with its tier, outcome, steps, cost and time. Its Markdown is drawn: headings, bullets, code blocks, and tables with box lines.
- **Leaving:** if agents are still at work, Ctrl-D and `/exit` ask before stopping them.
- **Next prompt:** after each answer and each agent report, the Simple model reads the end of the chat and the reports and suggests a next message of at most 20 words. It shows in grey in the empty input; Tab or → fills it in for you to edit or send, and typing anything else ignores it. It is one short call per turn, counted as overhead like routing. Turn it off with `suggest = false` under `[settings]`.

With scripted input, or with `background_agents = false` under `[settings]`, every request runs in the chat, one at a time, as before.

#### OpenSpec

In an OpenSpec project, ask OMX to propose a feature, break down requirements, apply an active change, verify it or archive it. OMX can choose the workflow from the current request and announces what it selected. You can also use `/spec new <description>` or `/spec plan|apply|verify|archive [change]`. The agent refreshes the OpenSpec change before acting. Spec files and code changes use the normal approval policy.

#### Answer feedback

OMX can ask whether an answer solved your task. Reply with `/rate up`, `/rate down`, or `/rate skip`. For a background agent, include its number, for example `/rate #2 down incomplete`. Feedback stays in the local database. Use `/report quality` or `omx report --quality --project --json` to see counts by use case and model. The routing benchmark still scores the Conductor against labelled prompts. Set `feedback = false` under `[settings]` to turn off invitations.

Use `/report quality project` to see evidence for routing the current project. Recommendations require at least 20 sampled ratings for each model in the same task cohort over 90 days. With `adaptive_routing = true` under `[settings]`, OMX can act on clear recommendations when the available alternative has comparable or lower token prices. It announces a change before the task runs. Pins, manual choices and teams retain control of routing.

#### Measuring routing

`omx bench` sends each prompt of a labelled suite to the Conductor, the same call the chat makes, and scores what it picks: `chat`, `simple` or `complex`. Only the Conductor runs, so a run of the bundled suite (56 prompts) costs a few cents or less. It prints the estimate and asks before it starts; `--yes` skips the question.

- **Score:** the share it got right, and two kinds of wrong: *under-routed* (complex work sent to the cheap model, a quality risk) and *over-routed* (easy work sent to the strong one, money spent for nothing). Also: answers that weren't the JSON asked for, cost, and p50/p95 time.
- **Charts:** a confusion matrix (expected against picked), the share right by class, and the prompts it got wrong.
- **Compare:** `--model` more than once runs each model on the same suite and shows them side by side. `omx report --bench` shows every run's accuracy over time, by Conductor.
- **Your own suite:** `--suite FILE` takes a TOML file in the format of [`crates/omx-core/data/routing-bench.toml`](crates/omx-core/data/routing-bench.toml):

  ```toml
  name = "my suite"

  [[case]]
  id = "rename-everywhere"   # unique
  expect = "complex"         # chat | simple | complex
  prompt = "Rename the User type to Account everywhere"
  tags = ["refactor"]        # optional
  ```

Runs are kept in `omx.db` (`--no-save` doesn't keep one). Their calls show in `omx usage` under the role `bench`, and are left out of savings.

**Charts in answers.** Ask in the chat, e.g. "chart my cost per day this week" or "which model costs the most?". The model reads omx's numbers with its `omx_stats` tool, which only reads and never asks, and answers with a chart that omx draws in the terminal. Models also draw one on their own when numbers compare several things or change over time, in the chat and in agent reports. A chart is a fenced block the model writes:

````
```chart
{"type": "line", "unit": "$", "labels": ["12-09", "12-10", "12-11"],
 "series": [{"name": "spent", "values": [0.08, 0.04, 0.06]}, {"name": "all on Complex", "values": [0.7, 0.3, 0.5]}]}
```
````

`type` is `bar`, `line`, `stacked` or `sparkline`. A block that isn't valid JSON is shown as written.

`omx report` draws with Unicode and color at a terminal, without color under `NO_COLOR`, and in plain ASCII when piped. `--json` gives the numbers behind it.

### Configuration

Everything lives in `~/.omx` (set `OMX_HOME` to use another folder):

- `config.toml`: routing, settings and models (written by `omx init`)
- `secrets.env`: API keys and the GitHub token (mode 600)
- `omx.db`: SQLite with memory and its versions, usage, and one row per request

```toml
[routing]
conductor = "anthropic/claude-haiku-4-5"   # or "off"
simple    = "anthropic/claude-haiku-4-5"
complex   = "anthropic/claude-sonnet-5-5"

[settings]
autonomy = "supervised"        # supervised | checkpointed | autonomous
auto_read = true               # read-only commands go ahead without asking
max_steps_simple = 8
max_steps_complex = 25
confirm_auto_escalate = true   # ask before a stuck request moves to Complex
command_timeout = 120
background_agents = true       # at a terminal, tasks run as background agents
suggest = true                 # suggest a next message after each answer (Tab takes it)
auto_team = true               # the Conductor may split a task across agents, or start a pair or a chain (announced)
# pair = ["claude", "gpt"]     # every complex task runs on these named agents (about twice the cost; off by default)
team = "chain"                 # a configured team: "chain" (the first writes, then the others review its change) or "pair" (all at once)

# How each tier's agent works (all optional; omx has a default for each)
[agents.simple]
max_steps = 8
tools = ["execute_bash", "edit_file", "write_file"]   # leave out for all tools

[agents.complex]
plan_first = true              # write a short plan before changing anything
instructions = "Run cargo test before you report."   # replaces omx's default

# Named agents, for /pair: each has its own model (one of [models]) and
# otherwise works like the complex tier
[agents.claude]
model = "anthropic/claude-sonnet-5-5"

[agents.gpt]
model = "openai/gpt-5.5"        # any model id in [models]
max_steps = 15

# Chains of your own, for /chain research <task> (2 to 4 stages; tier is
# simple, complex or routed; agent is a named agent; tools is read_only or review)
[chains.research]
stages = [
  { title = "search", tier = "simple", tools = "read_only" },
  { title = "answer", tier = "complex" },
]

[models."anthropic/claude-sonnet-5-5"]
env_key = "ANTHROPIC_API_KEY"
input_cost_per_mtok = 3.0      # only needed for models the bundled price list doesn't know
output_cost_per_mtok = 15.0
```

**Autonomy levels:**

- `supervised` asks before every command and file change.
- `checkpointed` lets ordinary work in the project run, but still asks before commits and before rewriting a whole file.
- `autonomous` asks only at the hard limits.

At every level omx asks before anything that publishes, deletes, installs, uses the network, changes the system, or touches paths outside the project.

A project can have its own `.omx/config.toml`, which may set only `[routing]`, the step limits, `command_timeout`, and its tier agents' `max_steps`, `tools` and `plan_first` (not their `instructions`). It can't add named agents or set `pair`: which paid models run side by side is up to you.

**Model groups.** Startup lists each role with its primary model and backups, or a writer and read-only reviewers. While the Conductor is waiting for a model, the terminal shows its name and elapsed time. Ordered backups run only after a failure. OMX asks before starting a paid backup and stops automatic executor failover once the model has started work. A team sends the task to each selected provider, with their usual API charges or plan usage. Teams need an interactive terminal and background agents enabled.

To use two models together, open `/router complex`, select both models and choose **Work together**. The first model writes and the others review. They run as a chain: a reviewer starts when the change is made and gets its diff. Set `team = "pair"` under `[settings]` to run them at the same time instead. Use the same editor to change the order. A team member whose model is resting after errors moves to its tier's model, or is left out, and the chat says so; it is never started just to fail. `/mode teams off` disables teams chosen by the Conductor. A team you saved for a role still runs for that role.

**Pairs.** `/pair claude gpt <task>` starts agent #n on `claude` and #n+1 on `gpt`, without asking the Conductor. The first one makes the changes. The others are reviewers: they get only the shell, and only commands that read (`ls`, `cat`, `grep`, `git diff`…) inside the project run; anything else is refused without asking you. Each reports when it's done; `/compare n n+1` shows both reports. The panel and `/agents` show them as `complex·claude` and `complex·gpt`, and `/usage` splits the cost by model.

**Teams on their own.** When the Conductor routes a task, it may also say that a team would do it better. This uses the same routing call, so it costs nothing extra. The chat announces every team in color before it starts:
- **Split:** the task has independent parts in different files, e.g. "add tests for pricing.rs, router.rs and usage.rs", or "do that plan in parallel". One planner call on the Complex model breaks it into 2 to 4 parts, with no file in two parts. It reads the recent chat and the agents' reports, so "split the plan from #3" works. Each part runs as an agent of its own tier and is told its files and who does the rest.
- **Pair:** one risky complex change (security, data, concurrency). If a Complex team is configured, the task runs on that team. Otherwise the Complex agent makes the changes and a Simple agent reviews them, read-only.
- **Chain:** the work needs one stage before another. `search`: a Simple agent that only reads finds the files and facts, then the routed tier answers from its report. `review`: the change is made, then a Simple agent reviews it.

A request the Conductor marks as only reading (a question, a status check) always runs as one agent, even when its tier has a team. Agents can't start other agents; when a report claims it did, the chat says so under the report.

If the planner finds nothing to split, one agent does the task and the chat says why. `/mode teams off` (`auto_team = false`) disables automatic team suggestions. Configured teams and the `/split` and `/pair` commands remain available.

### Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
OMX_LIVE_TESTS=1 cargo test -p omx-core --test live_llm -- --nocapture --test-threads 1   # real providers, needs keys
```

The code is in two crates:

- `crates/omx-core`: the engine (`config`, `store`, `llm`, `pricing`, `usage`, `router`, `providers`, `memory`, `tools`, `agent`, `tiers`, `github`, `import`, `bench`, `report`)
- `crates/omx`: the command-line program

Model calls go through the [genai](https://crates.io/crates/genai) crate behind omx's own `Provider` trait (see [docs/rust-core/llm-spike.md](docs/rust-core/llm-spike.md)). Model prices come from LiteLLM's price list; `scripts/update-model-prices.py` refreshes the bundled copy.

### Credits and license

omx is a fork of [Optimux](https://github.com/optiware-ai/optimux). Its routing, tools, autonomy rules and prompts started as ports of Optimux's Python code. Like Optimux, omx is licensed under the [GNU AGPL v3](LICENSE).
