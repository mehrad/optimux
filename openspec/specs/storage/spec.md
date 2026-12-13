# storage Specification

## Purpose

The local SQLite database: where it lives, how its versions move forward, and why an older omx will not open a newer one.

## Requirements

### Requirement: One local database with forward-only versions

omx SHALL keep its data in one SQLite database under its home folder (`~/.omx`, or `OMX_HOME`). On open, it applies any migrations not yet applied, in order, exactly once.

#### Scenario: A new database

- **WHEN** omx opens an empty database
- **THEN** every migration runs
- Test: `store::tests::migrates_an_empty_database`

#### Scenario: Reopening

- **WHEN** omx opens a database it already migrated
- **THEN** the data is kept and no migration runs again
- Test: `store::tests::reopening_keeps_data_and_does_not_rerun_migrations`

### Requirement: An older omx refuses a newer database

An omx that finds a database version newer than it knows SHALL refuse to open it instead of risking its data.

#### Scenario: Downgrading omx

- **WHEN** an older omx opens a database written by a newer one
- **THEN** it stops with an error and leaves the database unchanged
- Test: `store::tests::refuses_a_newer_schema`
