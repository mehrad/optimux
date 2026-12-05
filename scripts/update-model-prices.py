#!/usr/bin/env python3
"""Refresh crates/omx-core/data/model_prices.json from LiteLLM's price list (MIT).

    python3 scripts/update-model-prices.py path/to/model_prices_and_context_window.json

The source is LiteLLM's model_prices_and_context_window.json (in the litellm
package, or https://github.com/BerriAI/litellm). Only the fields omx reads are
kept, so the copy built into omx stays small.
"""
import json
import sys

KEEP = (
    "litellm_provider", "mode",
    "input_cost_per_token", "output_cost_per_token",
    "cache_read_input_token_cost", "cache_creation_input_token_cost",
    "output_cost_per_reasoning_token",
    "max_input_tokens", "max_output_tokens",
    "supports_reasoning", "supports_response_schema", "supports_function_calling",
)

def main(src: str, dst: str = "crates/omx-core/data/model_prices.json") -> None:
    with open(src) as f:
        data = json.load(f)
    out = {}
    for model, info in sorted(data.items()):
        if model == "sample_spec" or not isinstance(info, dict):
            continue
        if info.get("mode") not in (None, "chat", "completion", "responses"):
            continue
        slim = {k: info[k] for k in KEEP if info.get(k) is not None}
        if "input_cost_per_token" in slim or "output_cost_per_token" in slim:
            out[model] = slim
    with open(dst, "w") as f:
        json.dump(out, f, separators=(",", ":"), sort_keys=True)
        f.write("\n")
    print(f"{len(out)} models -> {dst}")

if __name__ == "__main__":
    main(*sys.argv[1:])
