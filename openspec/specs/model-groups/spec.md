# model-groups Specification

## Purpose

Backup models and teams for each routing role: how they are configured and shown, the order the Conductor tries classifiers in, and how a team runs one writer with read-only reviewers without a project adding paid models.

## Requirements

### Requirement: Interactive model group setup

The setup wizard and chat router commands SHALL edit the ordered models for each role. The startup summary SHALL show the active models and their responsibilities.

#### Scenario: Save a Complex team

- **WHEN** the user selects Ollama and Anthropic for Complex work, chooses Work together, and saves
- **THEN** OMX SHALL show the writer and read-only reviewer at startup and in the router summary

#### Scenario: Cancel a change

- **WHEN** the user cancels editing a model group
- **THEN** OMX SHALL keep the previously saved routing

### Requirement: Ordered and parallel execution

The Conductor SHALL try classifiers in order and stop at the first valid route. Simple and Complex teams SHALL run one writer and concurrent read-only reviewers. A project SHALL NOT be able to add or enable paid models in a group.

#### Scenario: Try a backup classifier

- **WHEN** the primary classifier fails and a permitted backup provides a valid decision
- **THEN** OMX SHALL use that decision and skip remaining backups

#### Scenario: Request a paid backup

- **WHEN** a configured paid backup is eligible
- **THEN** OMX SHALL ask before calling it and SHALL skip the call if declined

#### Scenario: Use a Simple team

- **WHEN** an eligible request routes to a saved Simple team
- **THEN** OMX SHALL dispatch the writer and reviewers with Simple defaults and enforce read-only tools on the reviewers
