## Why

omx shipped most of its behavior before it used OpenSpec, so `openspec/specs` only
covers the last few changes. The contracts that have broken or confused users before
(routing, costs, reports, approvals, the database version, releases) are written
down nowhere except in tests and handoff notes. This change records them as they
are today, so later changes have something to modify.

## What Changes

- Add baseline specs for behavior omx already has. No code changes.
- Ships as `[ DOCS ]`, which makes no release.

Out of scope: new behavior, and capabilities already specified (chat-controls,
conductor-progress, model-groups, task-feedback).

## Capabilities

### New Capabilities

- `routing`: how the Conductor picks Simple or Complex, and what happens when it can't.
- `usage-pricing`: recording every model call with its cost and the savings estimate.
- `reports`: what `/report` and `/usage` show, in a terminal and when piped.
- `approvals`: what each autonomy level lets through, and the limits that always ask.
- `storage`: the local database and its forward-only versions.
- `release`: how merged commits turn into versions.

## Impact

Documentation only: `openspec/specs`.
