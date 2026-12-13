## 1. Teams in order

- [ ] 1.1 Add `Team::Chain`, `Stage` and the built-in `search` and `review` chains to `crates/omx-core/src/team.rs`, with `[chains.<name>]` parsing in `config.rs`.
- [ ] 1.2 Let the Conductor's routing answer carry `chain` with a name and a `read_only` flag (`router.rs`, prompt), falling back to solo when unknown.
- [ ] 1.3 Run chains in the hub: number all stages up front, start each on the previous report, pass the writer's diff to `review`, stop the chain on a failed or stopped stage.
- [ ] 1.4 Turn the configured tier team into the `review` chain; keep the parallel pair behind `team = "pair"`.
- [ ] 1.5 Add `/chain <stages|name> <task>` and list chains in `/help` and the models' command list.

## 2. Team assembly

- [ ] 2.1 Check each member against `Cooldowns` before the announcement; swap to the next backup or drop with one line.
- [ ] 2.2 Run read-only requests solo even when the tier has a team.

## 3. Agent strip and keyboard

- [ ] 3.1 Add `Hub::strip` (chips in start order, chains joined by `→`, shrink levels, ASCII marks) and put it in the status bar in place of the agent count.
- [ ] 3.2 Add strip focus to `editor::State`: ↓ from an empty input, ←/→, Enter, `o`, `s` (with confirm), `c`, `@`, Esc and ↑.
- [ ] 3.3 Route the strip's actions through the same functions as `/agent`, `/stop` and `/compare`.

## 4. Messages to agents

- [ ] 4.1 Add an inbox to `AgentEnv` and drain it before each model call in the agent loop.
- [ ] 4.2 Parse `@<n> <text>` and `/tell <n> <text>`; continue a finished agent on its session under the same number; refuse stopped or failed agents with a hint.
- [ ] 4.3 Show unread messages in the strip (`✉ 1`).

## 5. Honest reports

- [ ] 5.1 Tell agents they can't start agents (`Hub::agent_work`).
- [ ] 5.2 Mark reports that claim a hand-off when no agent started after them.

## 6. Checks

- [ ] 6.1 Pseudo-terminal checks with `OMX_NO_BROWSER=1`: the strip at 60 and 160 columns with a running chain, the strip keys, `@n` to a running agent, and a piped run with colors off (ASCII marks).
- [ ] 6.2 Update the docs and the `/help` text.
- [ ] 6.3 Run `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`.
