//! What a call costs (ports `usage.cost_for` and `config_manager.price_source`).
//!
//! Prices come from LiteLLM's `model_prices_and_context_window.json` (MIT),
//! trimmed by `scripts/update-model-prices.py` and built into omx, so no
//! network is needed. `data/model_prices_extra.json` prices models the
//! LiteLLM list doesn't have yet (from the maker's published prices); the
//! list wins once it has them. Custom prices in config.toml override it. Local models
//! (Ollama) cost 0. A price that can't be known is `None` (stored as NULL),
//! never 0, so totals can say how many calls they leave out.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::Deserialize;

use crate::config::Config;
use crate::llm::Usage;

const PRICE_LIST: &str = include_str!("../data/model_prices.json");
const EXTRA_PRICES: &str = include_str!("../data/model_prices_extra.json");

/// One model in the bundled list (USD per token).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ListedModel {
    #[serde(default)]
    pub litellm_provider: Option<String>,
    #[serde(default)]
    pub input_cost_per_token: Option<f64>,
    #[serde(default)]
    pub output_cost_per_token: Option<f64>,
    #[serde(default)]
    pub cache_read_input_token_cost: Option<f64>,
    #[serde(default)]
    pub cache_creation_input_token_cost: Option<f64>,
    #[serde(default)]
    pub max_input_tokens: Option<f64>,
    #[serde(default)]
    pub supports_reasoning: Option<bool>,
    #[serde(default)]
    pub supports_response_schema: Option<bool>,
}

fn list() -> &'static HashMap<String, ListedModel> {
    static LIST: OnceLock<HashMap<String, ListedModel>> = OnceLock::new();
    LIST.get_or_init(|| {
        let mut list: HashMap<String, ListedModel> =
            serde_json::from_str(PRICE_LIST).unwrap_or_else(|e| panic!("bundled price list: {e}"));
        let extra: HashMap<String, ListedModel> = serde_json::from_str(EXTRA_PRICES)
            .unwrap_or_else(|e| panic!("bundled extra prices: {e}"));
        for (model, prices) in extra {
            list.entry(model).or_insert(prices);
        }
        list
    })
}

/// The bundled entry for an omx model id: the id itself, then the name
/// without its provider prefix (LiteLLM keys Anthropic and OpenAI models
/// without one).
pub fn listed(model: &str) -> Option<&'static ListedModel> {
    let l = list();
    l.get(model).or_else(|| {
        let (_, bare) = model.split_once('/')?;
        l.get(bare)
    })
}

/// Prices in USD per token.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Prices {
    pub input: f64,
    pub output: f64,
    /// Cache reads; the input price when unknown.
    pub cached_input: f64,
    /// Cache writes; the input price when unknown.
    pub cache_write: f64,
}

/// Where a model's prices come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceSource {
    /// Set in config.toml.
    Custom,
    /// From the bundled LiteLLM list.
    Listed,
    /// Runs on this machine (Ollama): free.
    Local,
    /// Sent to its own server (`api_base`) without custom prices: the list's
    /// prices are the maker's, not that server's, so unknown.
    Proxy,
    /// Not in the list, or listed without a price.
    Unknown,
}

impl PriceSource {
    pub fn as_str(self) -> &'static str {
        match self {
            PriceSource::Custom => "custom",
            PriceSource::Listed => "litellm",
            PriceSource::Local => "local",
            PriceSource::Proxy => "proxy",
            PriceSource::Unknown => "unknown",
        }
    }
}

pub fn is_local(model: &str) -> bool {
    model.starts_with("ollama/") || model.starts_with("ollama_chat/")
}

/// Billing label for historical rows from the retired integration.
pub fn is_subscription(model: &str) -> bool {
    crate::config::is_retired_chatgpt_model(model)
}

/// The prices that apply to `model`, and where they come from.
pub fn prices_for(config: &Config, model: &str) -> (PriceSource, Option<Prices>) {
    if is_subscription(model) {
        return (PriceSource::Unknown, None);
    }
    let own = config.models.get(model);
    if let Some(m) = own
        && let (Some(i), Some(o)) = (m.input_cost_per_mtok, m.output_cost_per_mtok)
    {
        let input = i / 1e6;
        let cached = m
            .cached_input_cost_per_mtok
            .map(|c| c / 1e6)
            .unwrap_or(input);
        return (
            PriceSource::Custom,
            Some(Prices {
                input,
                output: o / 1e6,
                cached_input: cached,
                cache_write: input,
            }),
        );
    }
    if is_local(model) {
        let zero = Prices {
            input: 0.0,
            output: 0.0,
            cached_input: 0.0,
            cache_write: 0.0,
        };
        return (PriceSource::Local, Some(zero));
    }
    if own.is_some_and(|m| !m.api_base.is_empty()) {
        return (PriceSource::Proxy, None);
    }
    let Some(l) = listed(model) else {
        return (PriceSource::Unknown, None);
    };
    match (l.input_cost_per_token, l.output_cost_per_token) {
        // Listed at $0 for both: a free model, or one with no price known. LiteLLM
        // says the same for both, so treat it as unknown (cost_for keeps 0-token calls at 0).
        (Some(i), Some(o)) if i + o > 0.0 => (
            PriceSource::Listed,
            Some(Prices {
                input: i,
                output: o,
                cached_input: l.cache_read_input_token_cost.unwrap_or(i),
                cache_write: l.cache_creation_input_token_cost.unwrap_or(i),
            }),
        ),
        _ => (PriceSource::Unknown, None),
    }
}

/// Cost of tokens at given prices. `prompt_tokens` includes cache reads and
/// writes; each part is charged at its own rate.
pub fn cost_at(prices: &Prices, u: &Usage) -> f64 {
    cost_parts(prices, u).total()
}

/// A cost split by what it paid for, in USD.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize)]
pub struct CostParts {
    /// Input read fresh (not from the cache).
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    /// Output, thinking included.
    pub output: f64,
}

impl CostParts {
    pub fn total(&self) -> f64 {
        self.input + self.cache_read + self.cache_write + self.output
    }
    pub fn add(&mut self, o: &CostParts) {
        self.input += o.input;
        self.cache_read += o.cache_read;
        self.cache_write += o.cache_write;
        self.output += o.output;
    }
}

/// What each kind of token in `u` cost at `prices`.
pub fn cost_parts(prices: &Prices, u: &Usage) -> CostParts {
    let cached = u.cached_tokens.min(u.prompt_tokens);
    let written = u.cache_write_tokens.min(u.prompt_tokens - cached);
    let fresh = u.prompt_tokens - cached - written;
    CostParts {
        input: fresh as f64 * prices.input,
        cache_read: cached as f64 * prices.cached_input,
        cache_write: written as f64 * prices.cache_write,
        output: u.completion_tokens as f64 * prices.output,
    }
}

/// USD cost of one call, or None when no price is known for the model.
pub fn cost_for(config: &Config, model: &str, u: &Usage) -> Option<f64> {
    if is_subscription(model) {
        return None;
    }
    match prices_for(config, model) {
        (_, Some(p)) => Some(cost_at(&p, u)),
        (_, None) if u.prompt_tokens + u.completion_tokens == 0 => Some(0.0),
        _ => None,
    }
}

/// True/false from the list, None when the list doesn't know the model.
pub fn supports_reasoning(model: &str) -> Option<bool> {
    listed(model).and_then(|l| l.supports_reasoning)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModelConfig;

    fn usage(p: u64, c: u64, cached: u64) -> Usage {
        Usage {
            prompt_tokens: p,
            completion_tokens: c,
            cached_tokens: cached,
            ..Default::default()
        }
    }

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-12, "{a} != {b}");
    }

    #[test]
    fn bundled_list_loads_and_finds_prefixed_ids() {
        assert!(list().len() > 1000);
        let haiku = listed("anthropic/claude-haiku-4-5-20251001").expect("haiku is listed");
        assert_eq!(haiku.input_cost_per_token, Some(1e-6));
        assert!(listed("gemini/gemini-3.6-flash").is_some());
        assert!(listed("openai/gpt-5-mini").is_some());
        assert!(listed("nobody/unknown-model").is_none());
    }

    #[test]
    fn extra_prices_cover_models_litellm_lacks() {
        let c = Config::default();
        let m = "anthropic/claude-opus-5-5"; // 4.0 in, 0.2 read, 5.0 write, 20.0 out per million
        assert_eq!(prices_for(&c, m).0, PriceSource::Listed);
        let u = Usage {
            prompt_tokens: 3000,
            completion_tokens: 100,
            cached_tokens: 1000,
            cache_write_tokens: 1000,
            reasoning_tokens: 0,
        };
        approx(
            cost_for(&c, m, &u).unwrap(),
            (1000.0 * 4.0 + 1000.0 * 0.2 + 1000.0 * 5.0 + 100.0 * 20.0) / 1e6,
        );
        for m in [
            "anthropic/claude-sonnet-5-5",
            "anthropic/claude-haiku-5-5",
            "anthropic/claude-fable-5-2",
        ] {
            assert_eq!(prices_for(&c, m).0, PriceSource::Listed, "{m}");
        }
        // the LiteLLM list wins where it has the model
        assert_eq!(
            listed("anthropic/claude-opus-5")
                .unwrap()
                .input_cost_per_token,
            Some(5e-6)
        );
    }

    #[test]
    fn custom_prices_win_and_cached_defaults_to_input() {
        // test_savings.py's "cheap" model: input 0.1, cached 0.01, output 0.4 per million
        let mut c = Config::default();
        c.models.insert(
            "cheap".into(),
            ModelConfig {
                input_cost_per_mtok: Some(0.1),
                output_cost_per_mtok: Some(0.4),
                cached_input_cost_per_mtok: Some(0.01),
                ..Default::default()
            },
        );
        // 6000*0.1 + 4000*0.01 + 1000*0.4 = 1040 per million
        approx(
            cost_for(&c, "cheap", &usage(10_000, 1_000, 4_000)).unwrap(),
            0.00104,
        );
        c.models
            .get_mut("cheap")
            .unwrap()
            .cached_input_cost_per_mtok = None;
        approx(
            cost_for(&c, "cheap", &usage(10_000, 1_000, 4_000)).unwrap(),
            0.0014,
        );
        assert_eq!(prices_for(&c, "cheap").0, PriceSource::Custom);
    }

    #[test]
    fn listed_prices_with_cache_reads_and_writes() {
        let c = Config::default();
        let m = "anthropic/claude-haiku-4-5-20251001"; // 1.0 in, 0.1 read, 1.25 write, 5.0 out per million
        let u = Usage {
            prompt_tokens: 3000,
            completion_tokens: 100,
            cached_tokens: 1000,
            cache_write_tokens: 1000,
            reasoning_tokens: 0,
        };
        approx(
            cost_for(&c, m, &u).unwrap(),
            (1000.0 * 1.0 + 1000.0 * 0.1 + 1000.0 * 1.25 + 100.0 * 5.0) / 1e6,
        );
        assert_eq!(prices_for(&c, m).0, PriceSource::Listed);
    }

    #[test]
    fn local_free_proxy_and_unknown() {
        let mut c = Config::default();
        assert_eq!(
            cost_for(&c, "ollama/llama3", &usage(1000, 1000, 0)),
            Some(0.0)
        );
        assert_eq!(cost_for(&c, "nobody/unknown", &usage(1000, 10, 0)), None);
        assert_eq!(cost_for(&c, "nobody/unknown", &usage(0, 0, 0)), Some(0.0));
        c.models.insert(
            "anthropic/claude-haiku-4-5-20251001".into(),
            ModelConfig {
                api_base: "https://proxy.example.com/v1".into(),
                ..Default::default()
            },
        );
        assert_eq!(
            prices_for(&c, "anthropic/claude-haiku-4-5-20251001").0,
            PriceSource::Proxy
        );
        assert_eq!(
            cost_for(
                &c,
                "anthropic/claude-haiku-4-5-20251001",
                &usage(1000, 10, 0)
            ),
            None
        );
    }

    #[test]
    fn odd_usage_never_underflows() {
        let p = Prices {
            input: 1.0,
            output: 1.0,
            cached_input: 0.5,
            cache_write: 2.0,
        };
        let u = Usage {
            prompt_tokens: 10,
            completion_tokens: 0,
            cached_tokens: 50,
            cache_write_tokens: 50,
            reasoning_tokens: 0,
        };
        approx(cost_at(&p, &u), 5.0);
    }
}
