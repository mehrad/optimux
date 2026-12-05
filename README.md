# omx

**A terminal coding agent that sends each request to a cheap model or a strong one, tracks every token and what it costs, and asks before it runs commands or changes files.**

omx is a terminal-first Rust rewrite of [Optimux](https://github.com/optiware-ai/optimux), the self-hosted web workspace it is forked from. It runs as one program with no server: you run `omx` in a project folder and chat there.

> **Status:** early. The core works and is tested (routing, tools, escalation, memory, usage, GitHub sign-in), but the chat UI is a plain streaming line interface for now.

### How it works

- **Conductor:** a small model sorts each request into *simple* or *complex*. You can turn it off.
- **Simple:** a cheap model does most of the work.
- **Complex:** a strong model takes the hard tasks. It is also the yardstick for savings: what the same tokens would have cost on it.
- **Escalation:** when the Simple model gets stuck (it reaches its step limit or repeats the same tool call), the request moves to Complex. By default omx asks you before it switches. If a provider fails, omx falls back to the other model.
- **Tools:** the model can run shell commands, write and edit files, and save notes to memory. Each command and file change is shown first (file changes as a diff), and you answer `y`, `n`, or with a reason the model is told.
- **Secrets stay out of model commands:** commands the model runs get an allow-listed environment, so API keys, `GH_TOKEN` and `GITHUB_TOKEN` never reach them, and saved keys are hidden in their output.

### Install

You need Rust and git. The repository pins the Rust version in `rust-toolchain.toml`, so rustup installs it for you.

```sh
git clone https://github.com/mehrad/optimux.git
cd optimux
cargo install --path crates/omx --locked
```

### Quick start

```sh
omx init          # pick a provider, paste its key, choose the Conductor, Simple and Complex models
cd ~/code/my-project
omx               # chat in this project
```

If you used Optimux before, `omx import` copies its memory, models, routing and keys from `~/.optimux` once. It only reads from that folder.

### Commands

| Command | What it does |
|---|---|
| `omx` | Chat in the project of the current folder (the git top-level folder, or the folder itself) |
| `omx init` | Choose a provider, its key, and the three models |
| `omx import [--from DIR] [--force]` | One-time copy from Optimux (`~/.optimux`) |
| `omx usage [--project]` | Calls, tokens and cost for today, the last 7 days, this month and all time, plus savings |
| `omx memory show\|edit\|undo\|history\|export\|import` | Personal, professional and project memory, with every change versioned and undoable |
| `omx github status\|login\|logout` | The GitHub sign-in omx uses for git |

Commands inside the chat:

| Command | What it does |
|---|---|
| `/simple [msg]`, `/complex [msg]` | Pin this chat to the cheap or the strong model |
| `/model <id>`, `/model auto` | Send every message to one model, or go back to routing |
| `/new` | Start a new chat |
| `/cost` | What this chat and this project cost, and what routing saved |
| `/memory` | Show the memory the model is given |
| `/help`, `/exit` | Show the commands, or leave (Ctrl-D also leaves) |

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
max_steps_simple = 8
max_steps_complex = 25
confirm_auto_escalate = true   # ask before a stuck request moves to Complex
command_timeout = 120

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

A project can have its own `.omx/config.toml`, which may set only `[routing]`, the step limits and `command_timeout`.

### Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
OMX_LIVE_TESTS=1 cargo test -p omx-core --test live_llm -- --nocapture --test-threads 1   # real providers, needs keys
```

The code is in two crates:

- `crates/omx-core`: the engine (`config`, `store`, `llm`, `pricing`, `usage`, `router`, `providers`, `memory`, `tools`, `agent`, `tiers`, `github`, `import`)
- `crates/omx`: the command-line program

Model calls go through the [genai](https://crates.io/crates/genai) crate behind omx's own `Provider` trait (see [docs/rust-core/llm-spike.md](docs/rust-core/llm-spike.md)). Model prices come from LiteLLM's price list; `scripts/update-model-prices.py` refreshes the bundled copy.

### Credits and license

omx is a fork of [Optimux](https://github.com/optiware-ai/optimux). Its routing, tools, autonomy rules and prompts started as ports of Optimux's Python code. Like Optimux, omx is licensed under the [GNU AGPL v3](LICENSE).
