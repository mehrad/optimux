# chat-controls Specification

## Purpose

How the chat tells the user what an agent is allowed to do: the model-call allowance and what happens when a task reaches it, and the separate action, routing and escalation policies, which change only when the user asks.

## Requirements

### Requirement: Explain model-call limits

OMX SHALL display the active model, model-call allowance, cumulative steps, recorded cost and available choices when a task pauses at its limit.

#### Scenario: Continue from a pause with no alternate model

- **WHEN** an agent uses its allowance and no alternate model is available
- **THEN** the prompt offers same-model continuation or stopping, and shows the size of the next allowance

### Requirement: Make automation visible and optional

OMX SHALL show action, routing and escalation policies separately. A suggested command requires explicit submission before changing saved settings.

#### Scenario: Accept the suggestion into the input

- **WHEN** the user accepts the autonomy suggestion with Tab
- **THEN** OMX fills the input with `/mode auto` and leaves the current action policy in effect
