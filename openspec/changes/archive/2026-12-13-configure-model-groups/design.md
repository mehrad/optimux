## Context

Personal routing has a primary model per role. Named agents already support concurrent work with one writer and read-only reviewers.

## Goals / Non-Goals

- Keep single-model configurations and explicit model overrides working.
- Share one editor between the setup wizard and chat commands.
- Reuse the background scheduler and paid-model approval prompts.
- Leave the benchmark on one classifier per sample.

## Decisions

- Store an ordered list of model IDs for backups or named profiles for teams. Keep the first model in the legacy primary slot.
- Consider backups in order after an unsuccessful response. Stop executor failover after a completed step or partial response.
- Drive progress updates while the route future is pending. Keep terminal output in the chat UI.
- Use the existing terminal controls while Ratatui is unavailable on the development runner.

## Risks / Trade-offs

- [Additional requests] → Teams require an explicit setup choice. Paid backups require approval.
- [Replaying tool work] → A grouped executor stops after a partial response or completed step followed by failure.
- [Extra providers receiving a task] → Team setup describes where the task is sent and offers explicit save or cancel.
