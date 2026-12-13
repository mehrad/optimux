# approvals Specification

## Purpose

What agents may do without asking at each autonomy level, the limits that always ask, and keeping secrets away from models.

## Requirements

### Requirement: Autonomy levels decide what asks first

omx SHALL support three autonomy levels:

- **Supervised** (the default): every command and file change waits for the user.
- **Checkpointed**: file changes and ordinary project commands go ahead; git history changes and whole-file rewrites ask.
- **Autonomous**: commits and rewrites go ahead too.

#### Scenario: Deciding a command

- **WHEN** an agent wants to run a command at a given level
- **THEN** omx asks or allows it according to that level
- Test: `autonomy::tests::decide_commands`, `autonomy::tests::decide_files_rewrites_and_outside_paths`

#### Scenario: A declined command

- **WHEN** the user declines a command
- **THEN** it does not run
- Test: `cli::a_declined_command_is_not_run`

### Requirement: Hard limits always ask

At every level, omx SHALL ask before anything that publishes, deletes or discards files, installs or removes software, uses the network, changes the system, cannot be classified, or reaches outside the project.

#### Scenario: Outside the project

- **WHEN** a command changes a path outside the project, even after a `cd`
- **THEN** omx asks, and says that it always asks for this
- Test: `autonomy::tests::outside_scope_follows_cd_and_skips_heredocs`

#### Scenario: Allowing the rest of a task

- **WHEN** the user allows the rest of a task
- **THEN** later hard-limit actions in that task still ask
- Test: `agents::tests::answering_a_allows_the_rest_of_the_task_but_not_the_hard_limits`

### Requirement: Secrets never reach the model

API keys and tokens SHALL be masked in anything sent to a model, including command output.

#### Scenario: A command prints a key

- **WHEN** a command's output contains a saved key or token
- **THEN** the model sees it masked
- Test: `cli::model_commands_never_see_tokens_or_keys`, `security::tests::mask_exact_values_only`
