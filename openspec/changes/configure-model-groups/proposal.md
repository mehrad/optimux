## Why

OMX shows one model per role. Setting up a writer and reviewer requires editing TOML, and a slow routing call leaves the terminal without progress.

## What Changes

- Edit model groups from startup setup and the chat router commands.
- Show primary models, backups and team responsibilities at startup.
- Run one classifier at a time. Simple and Complex can use backups or a writer with read-only reviewers.
- Show elapsed time and the current model while the Conductor waits for a reply.

## Capabilities

### New Capabilities

- `model-groups` for editing, displaying and using multiple models per role.
- `conductor-progress` for showing progress during interactive routing.

### Modified Capabilities

None.

## Impact

Personal configuration persists groups alongside existing role defaults and named agents. Project settings cannot add group members. Teams use the existing background agent scheduler and reviewers use its existing read-only tool policy.
