# task-feedback Specification

## Purpose

Ratings the user gives to answers, kept in the local database and reported by model, use case and role, apart from the synthetic routing benchmark.

## Requirements

### Requirement: Store task ratings locally

OMX SHALL persist an optional rating for each completed answer in its local database.

#### Scenario: Change a submitted rating

- **WHEN** the user rates the same task twice
- **THEN** the report counts only the latest vote

### Requirement: Report quality by use case

OMX SHALL show counts grouped by model, use case and role separately from the synthetic routing score.

#### Scenario: Ignore a skipped vote in the share

- **WHEN** a group has three positive ratings, one negative rating and two skips
- **THEN** the group shows 75% helpful from four ratings
