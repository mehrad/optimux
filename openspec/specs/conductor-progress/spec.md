# conductor-progress Specification

## Purpose

What the terminal shows while the Conductor decides where a request goes, so a slow classifier never looks like a frozen chat.

## Requirements

### Requirement: Visible pending routing status

An interactive terminal SHALL show animated routing status with elapsed time when the Conductor is waiting longer than the short display threshold.

#### Scenario: Slow response

- **WHEN** a classifier takes longer than the threshold
- **THEN** the terminal SHALL show progress while the classifier is still running
- **AND** clear the status when routing completes or fails

#### Scenario: Routing bypassed

- **WHEN** the Conductor is disabled, the route is pinned, or an explicit model or manual team is selected
- **THEN** the terminal SHALL skip the routing indicator
