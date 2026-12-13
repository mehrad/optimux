# routing Specification

## Purpose

How each request reaches a model: the Conductor's choice of Simple or Complex, what happens when it fails or is off, escalation, and ultrathink.

## Requirements

### Requirement: The Conductor picks a tier for each request

omx SHALL send each new request to the Conductor model, which picks Simple or Complex. The request then runs on that tier's model.

#### Scenario: The Conductor answers

- **WHEN** the Conductor returns a valid decision
- **THEN** the request runs on the tier it named
- Test: `router::tests::answers_route_and_bad_answers_are_named`

#### Scenario: The Conductor is off

- **WHEN** the Conductor is set to off
- **THEN** omx makes no routing call and uses Simple
- Test: `router::tests::conductor_off_and_not_configured`

#### Scenario: Routing was never set up

- **WHEN** no routing is configured
- **THEN** omx stops with a message saying routing isn't configured
- Test: `router::tests::conductor_off_and_not_configured`

### Requirement: A failing Conductor never blocks the chat

When the Conductor fails or times out, omx SHALL fall back to Simple, say why, and pause that Conductor for a while instead of calling it again on every request.

#### Scenario: The Conductor times out

- **WHEN** the routing call times out
- **THEN** the request runs on Simple with a note that the call failed
- **AND** the next request skips the paused Conductor without calling it
- Test: `router::tests::errors_and_timeouts_fall_back_to_simple_and_cool_down`

### Requirement: Stuck Simple work escalates to Complex

When the Simple model gets stuck, omx SHALL move the task to Complex. When escalation needs confirmation, a declined escalation keeps the chat on Simple.

#### Scenario: Escalation finishes the task

- **WHEN** the Simple model gets stuck and escalation is allowed
- **THEN** the Complex model continues and finishes the task
- Test: `escalation::a_stuck_simple_model_escalates_to_complex_and_finishes`

#### Scenario: The user declines escalation

- **WHEN** omx asks before escalating and the user says no
- **THEN** the chat stays on Simple
- Test: `escalation::declining_the_escalation_keeps_the_chat_on_simple`

#### Scenario: Complex has a provider error

- **WHEN** the Complex provider fails
- **THEN** omx falls back to Simple for that request only
- Test: `escalation::a_provider_error_falls_back_from_complex_to_simple_and_is_not_sticky`

### Requirement: ultrathink goes straight to Complex

A message containing the word `ultrathink` SHALL skip the Conductor and run on Complex, with more thinking when the model supports it.

#### Scenario: ultrathink in a message

- **WHEN** the user's message contains the word ultrathink
- **THEN** no routing call is made and the request runs on Complex
- Test: `escalation::ultrathink_goes_to_complex_without_the_conductor_and_thinks_hard`
