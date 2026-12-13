# usage-pricing Specification

## Purpose

Recording every model call with its tokens and cost, keeping unknown prices visible instead of free, and estimating what routing saved.

## Requirements

### Requirement: Every model call is recorded with its cost

omx SHALL store each model call with its role, model, token counts (input, cached input, cache writes, output) and cost.

#### Scenario: A priced call

- **WHEN** a call to a model with a known price finishes
- **THEN** its tokens and its cost are stored
- Test: `usage::tests::cache_writes_are_stored`

#### Scenario: Prices come from the bundled list, the extra list or the user

- **WHEN** a model has a custom price, an extra-list price or a bundled price
- **THEN** the custom price wins, then the extra list, then the bundled list
- Test: `pricing::tests::custom_prices_win_and_cached_defaults_to_input`, `pricing::tests::extra_prices_cover_models_litellm_lacks`

### Requirement: Unknown prices are never shown as free

A call to a model with no known price SHALL be stored without a cost and shown as unpriced. Local models are free. When a price becomes known, past unpriced calls are priced the next time omx opens.

#### Scenario: A model with no price

- **WHEN** a call is made to a model that no price list knows
- **THEN** its cost is stored as unknown, not zero
- Test: `pricing::tests::local_free_proxy_and_unknown`

#### Scenario: A price is added later

- **WHEN** omx opens and a price is now known for earlier unpriced calls
- **THEN** those calls and their tasks are priced
- Test: `usage::tests::reprice_prices_past_calls_once_a_price_is_known`

### Requirement: Savings compare with running everything on Complex

omx SHALL estimate savings as the cost of each call priced at the Complex model, minus what was spent. Calls with no comparable price add nothing to the estimate.

#### Scenario: Savings by hand

- **WHEN** calls were made on Simple and Complex
- **THEN** savings equal the Complex-priced reference minus the actual cost
- Test: `usage::tests::savings_by_hand`

#### Scenario: No priced reference

- **WHEN** the Complex model has no price
- **THEN** the savings estimate is empty rather than the Conductor's cost alone
- Test: `usage::tests::an_unpriced_reference_measures_nothing_not_the_conductor_alone`
