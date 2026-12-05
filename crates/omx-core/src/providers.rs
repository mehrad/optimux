//! Provider error classification, per-model cooldowns and the one retry
//! (ports `core/providers.py` and the retry in `main.call_model`).
//!
//! * quota: the account or plan limit is used up. Retrying soon is
//!   pointless; the model cools down until the provider's retry delay passes
//!   (30 min when it gives none).
//! * transient: overload, short rate limit, timeout, connection trouble.
//!   Retried once after 2 s if nothing has streamed yet; if that fails too, a
//!   60 s cooldown.
//! * fatal: everything else (bad request, auth, unknown model). No retry.
//!
//! Cooldowns live in memory: a restart clears them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use regex::Regex;

use crate::llm::{ChatRequest, Completion, LlmError, Provider, Sink};

pub const TRANSIENT_STATUS: &[u16] = &[408, 429, 500, 502, 503, 504, 529];
pub const QUOTA_MARKERS: &[&str] = &[
    "insufficient_quota",
    "exceeded your current quota",
    "resource_exhausted",
    "quota exceeded",
    "billing",
    "credit balance",
];
/// Markers of connection trouble in error text (no HTTP status).
const CONNECTION_MARKERS: &[&str] = &[
    "error sending request",
    "connection refused",
    "connection reset",
    "connection closed",
    "dns error",
    "broken pipe",
    "overloaded",
];
pub const DEFAULT_QUOTA_COOLDOWN: f64 = 30.0 * 60.0;
pub const TRANSIENT_COOLDOWN: f64 = 60.0;
/// A retry delay longer than this is treated as quota.
pub const LONG_RETRY_IS_QUOTA: f64 = 120.0;
pub const RETRY_DELAY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Quota,
    Transient,
    Fatal,
}

impl ErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorKind::Quota => "quota",
            ErrorKind::Transient => "transient",
            ErrorKind::Fatal => "fatal",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderError {
    pub kind: ErrorKind,
    /// One line for the user.
    pub summary: String,
    pub retry_after: Option<f64>,
    pub status: Option<u16>,
}

/// A call that didn't happen or failed, after retry and cooldown handling.
#[derive(Debug, Clone, PartialEq)]
pub enum CallFailure {
    /// The model is cooling down; no request was made.
    Unavailable { model: String, info: ProviderError },
    /// The provider failed.
    Failed {
        model: String,
        info: ProviderError,
        error: LlmError,
    },
}

impl CallFailure {
    pub fn info(&self) -> &ProviderError {
        match self {
            CallFailure::Unavailable { info, .. } | CallFailure::Failed { info, .. } => info,
        }
    }

    pub fn model(&self) -> &str {
        match self {
            CallFailure::Unavailable { model, .. } | CallFailure::Failed { model, .. } => model,
        }
    }

    /// Text or tool calls had already streamed when it failed.
    pub fn streamed(&self) -> bool {
        matches!(self, CallFailure::Failed { error, .. } if error.streamed)
    }
}

impl std::fmt::Display for CallFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.model(), self.info().summary)
    }
}

impl std::error::Error for CallFailure {}

// ------------------------------------------------------------------ parsing

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid regex")
}

/// Seconds from `Please retry in 6h7m10.7s` or `"retryDelay": "22030s"`.
pub fn parse_retry_after(text: &str) -> Option<f64> {
    static DELAY: OnceLock<Regex> = OnceLock::new();
    static RETRY_IN: OnceLock<Regex> = OnceLock::new();
    static PART: OnceLock<Regex> = OnceLock::new();
    let delay = DELAY.get_or_init(|| re(r#""?retryDelay"?\s*:\s*"(\d+(?:\.\d+)?)s""#));
    if let Some(c) = delay.captures(text) {
        return c[1].parse().ok();
    }
    let retry_in =
        RETRY_IN.get_or_init(|| re(r"(?i)retry in ((?:\d+h)?(?:\d+m)?(?:\d+(?:\.\d+)?s)?)"));
    let spec = retry_in.captures(text)?.get(1)?.as_str().to_string();
    let part = PART.get_or_init(|| re(r"(\d+(?:\.\d+)?)([hms])"));
    let mut total = 0.0;
    let mut any = false;
    for c in part.captures_iter(&spec) {
        let v: f64 = c[1].parse().ok()?;
        total += v * match &c[2] {
            "h" => 3600.0,
            "m" => 60.0,
            _ => 1.0,
        };
        any = true;
    }
    any.then_some(total)
}

pub fn human_duration(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s >= 3600 {
        let (h, m) = (s / 3600, (s / 60) % 60);
        if m > 0 {
            format!("~{h}h{m:02}m")
        } else {
            format!("~{h}h")
        }
    } else if s >= 60 {
        format!("~{}m", s / 60)
    } else {
        format!("~{s}s")
    }
}

/// The provider's own words from an error, when its body is JSON
/// (`"message": "..."`).
fn provider_message(text: &str) -> Option<String> {
    static MSG: OnceLock<Regex> = OnceLock::new();
    let r = MSG.get_or_init(|| re(r#""message":\s*"((?:[^"\\]|\\.){1,300})""#));
    r.captures(text)
        .map(|c| c[1].replace("\\\"", "\"").replace("\\n", " "))
}

pub fn classify(e: &LlmError) -> ProviderError {
    let text = &e.message;
    let lower = text.to_lowercase();
    let status = e.status;
    let retry_after = parse_retry_after(text).or_else(|| e.retry_after.map(|d| d.as_secs_f64()));

    let is_quota = QUOTA_MARKERS.iter().any(|m| lower.contains(m))
        || retry_after.is_some_and(|r| r > LONG_RETRY_IS_QUOTA);
    if is_quota {
        let mut detail = "quota exhausted".to_string();
        if lower.contains("free_tier") || lower.contains("free tier") {
            static LIMIT: OnceLock<Regex> = OnceLock::new();
            let limit = LIMIT.get_or_init(|| re(r"limit:\s*(\d+)")).captures(text);
            let per_day = lower.replace(['_', ' '], "").contains("perday");
            match limit {
                Some(l) if per_day => detail.push_str(&format!(" (free tier, {}/day)", &l[1])),
                _ => detail.push_str(" (free tier)"),
            }
        } else if lower.contains("insufficient_quota") {
            detail = "out of credit (insufficient_quota)".into();
        } else if lower.contains("credit balance") {
            detail = "out of credit (credit balance too low); add credits in the provider's billing settings".into();
        }
        if let Some(r) = retry_after.filter(|r| *r > 0.0) {
            detail.push_str(&format!(", resets in {}", human_duration(r)));
        }
        return ProviderError {
            kind: ErrorKind::Quota,
            summary: detail,
            retry_after,
            status: Some(status.unwrap_or(429)),
        };
    }

    let transient = e.timeout
        || status.is_some_and(|s| TRANSIENT_STATUS.contains(&s))
        || (status.is_none() && CONNECTION_MARKERS.iter().any(|m| lower.contains(m)));
    if transient {
        let mut label = match status {
            Some(429) => "rate limited",
            Some(503) | Some(529) => "overloaded",
            Some(408) => "timed out",
            _ => "unavailable",
        }
        .to_string();
        if e.timeout {
            label = "timed out".into();
        }
        if let Some(s) = status {
            label.push_str(&format!(" ({s})"));
        }
        return ProviderError {
            kind: ErrorKind::Transient,
            summary: label,
            retry_after,
            status,
        };
    }

    if status == Some(404) || lower.contains("not_found_error") || lower.contains("model not found")
    {
        return ProviderError {
            kind: ErrorKind::Fatal,
            summary: "model not found: check the model ID (it may be retired or misspelled)".into(),
            retry_after: None,
            status: Some(404),
        };
    }

    let mut line = match provider_message(text) {
        Some(m) => match status {
            Some(s) => format!("refused ({s}): {m}"),
            None => format!("refused: {m}"),
        },
        None => text.trim().lines().next().unwrap_or("error").to_string(),
    };
    if line.chars().count() > 200 {
        line = line.chars().take(200).collect::<String>() + "...";
    }
    ProviderError {
        kind: ErrorKind::Fatal,
        summary: line,
        retry_after: None,
        status,
    }
}

// ---------------------------------------------------------------- cooldowns

type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// Models that are paused after errors.
#[derive(Clone)]
pub struct Cooldowns {
    map: Arc<Mutex<HashMap<String, (f64, ProviderError)>>>,
    clock: Clock,
}

impl Default for Cooldowns {
    fn default() -> Self {
        Self::with_clock(Arc::new(crate::store::now))
    }
}

impl Cooldowns {
    pub fn new() -> Self {
        Self::default()
    }

    /// A custom clock (seconds), for tests.
    pub fn with_clock(clock: Clock) -> Self {
        Cooldowns {
            map: Arc::new(Mutex::new(HashMap::new())),
            clock,
        }
    }

    pub fn mark_unavailable(&self, model: &str, seconds: f64, info: ProviderError) {
        let until = (self.clock)() + seconds;
        self.map
            .lock()
            .unwrap()
            .insert(model.to_string(), (until, info));
    }

    /// Why a model is cooling down, with an up-to-date "resets in", or None.
    pub fn cooldown(&self, model: &str) -> Option<ProviderError> {
        let mut map = self.map.lock().unwrap();
        let (until, info) = map.get(model)?.clone();
        let remaining = until - (self.clock)();
        if remaining <= 0.0 {
            map.remove(model);
            return None;
        }
        let base = info
            .summary
            .split(", resets in")
            .next()
            .unwrap_or("")
            .to_string();
        Some(ProviderError {
            summary: format!("{base}, resets in {}", human_duration(remaining)),
            retry_after: Some(remaining),
            ..info
        })
    }

    pub fn is_available(&self, model: &str) -> bool {
        self.cooldown(model).is_none()
    }

    /// Classify an error and put the model in cooldown if it warrants one.
    pub fn record_failure(&self, model: &str, e: &LlmError) -> ProviderError {
        let info = classify(e);
        match info.kind {
            ErrorKind::Quota => self.mark_unavailable(
                model,
                info.retry_after
                    .filter(|r| *r > 0.0)
                    .unwrap_or(DEFAULT_QUOTA_COOLDOWN),
                info.clone(),
            ),
            ErrorKind::Transient => self.mark_unavailable(model, TRANSIENT_COOLDOWN, info.clone()),
            ErrorKind::Fatal => {}
        }
        info
    }

    /// End a model's cooldown; true if it had one.
    pub fn clear_model(&self, model: &str) -> bool {
        self.map.lock().unwrap().remove(model).is_some()
    }

    pub fn active(&self) -> Vec<(String, ProviderError)> {
        let models: Vec<String> = self.map.lock().unwrap().keys().cloned().collect();
        let mut out: Vec<_> = models
            .into_iter()
            .filter_map(|m| self.cooldown(&m).map(|i| (m, i)))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
}

/// Stream one completion with the cooldown check and the one retry. A model
/// in cooldown isn't called. A transient error is retried once after
/// `retry_delay`, only if nothing streamed yet (no duplicate text). Quota
/// errors aren't retried. A failure that remains puts the model in cooldown.
pub async fn call_with_retry(
    provider: &dyn Provider,
    cooldowns: &Cooldowns,
    req: &ChatRequest,
    sink: Sink<'_>,
    retry_delay: Duration,
) -> Result<Completion, CallFailure> {
    if let Some(info) = cooldowns.cooldown(&req.model) {
        return Err(CallFailure::Unavailable {
            model: req.model.clone(),
            info,
        });
    }
    let mut attempt = 1;
    loop {
        match provider.stream(req, sink).await {
            Ok(c) => return Ok(c),
            Err(e) => {
                let info = classify(&e);
                if attempt == 1 && info.kind == ErrorKind::Transient && !e.streamed {
                    attempt += 1;
                    tokio::time::sleep(retry_delay).await;
                    continue;
                }
                let info = cooldowns.record_failure(&req.model, &e);
                return Err(CallFailure::Failed {
                    model: req.model.clone(),
                    info,
                    error: e,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::mock::MockProvider;
    use crate::llm::{CallOptions, Message};

    /// Trimmed copy of a real Gemini free-tier error (test_providers.py).
    const GEMINI_QUOTA: &str = concat!(
        r#"vertex_ai_betaException - b'{"error": {"code": 429, "#,
        r#""message": "You exceeded your current quota, please check your plan and billing details. "#,
        r#"* Quota exceeded for metric: generativelanguage.googleapis.com/generate_content_free_tier_requests, "#,
        r#"limit: 20, model: gemini-3.6-flash\nPlease retry in 6h7m10.720244956s.", "status": "RESOURCE_EXHAUSTED", "#,
        r#""details": [{"quotaId": "GenerateRequestsPerDayPerProjectPerModel-FreeTier"}, "#,
        r#"{"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "22030s"}]}}'"#
    );

    fn rate_limit(msg: &str) -> LlmError {
        LlmError::new(msg).with_status(429)
    }

    #[test]
    fn gemini_free_tier_quota() {
        let info = classify(&rate_limit(GEMINI_QUOTA));
        assert_eq!(info.kind, ErrorKind::Quota);
        assert_eq!(info.retry_after, Some(22030.0));
        assert_eq!(
            info.summary,
            "quota exhausted (free tier, 20/day), resets in ~6h07m"
        );
        assert!(info.summary.len() < 80);
    }

    #[test]
    fn openai_insufficient_quota() {
        let info = classify(&rate_limit(
            "Error code: 429 - {'error': {'code': 'insufficient_quota'}}",
        ));
        assert!(info.kind == ErrorKind::Quota && info.summary.contains("out of credit"));
    }

    #[test]
    fn plain_rate_limit_and_overload_are_transient() {
        let info = classify(&rate_limit("Rate limit reached, please try again in 1.2s"));
        assert!(info.kind == ErrorKind::Transient && info.summary.starts_with("rate limited"));
        assert_eq!(
            classify(&LlmError::new("high demand").with_status(503)).kind,
            ErrorKind::Transient
        );
        let overloaded =
            classify(&LlmError::new(r#"{"type":"overloaded_error"}"#).with_status(529));
        assert_eq!(
            (overloaded.kind, overloaded.summary.as_str()),
            (ErrorKind::Transient, "overloaded (529)")
        );
        let t = classify(&LlmError::timed_out("no answer within 10s"));
        assert_eq!(
            (t.kind, t.summary.as_str()),
            (ErrorKind::Transient, "timed out")
        );
        let conn = classify(&LlmError::new(
            "error sending request for url (https://api.anthropic.com/v1/messages)",
        ));
        assert_eq!(conn.kind, ErrorKind::Transient);
    }

    #[test]
    fn long_retry_delay_counts_as_quota() {
        let info = classify(&rate_limit("Please retry in 10m0s"));
        assert!(info.kind == ErrorKind::Quota && info.retry_after == Some(600.0));
        // a Retry-After header too
        let mut e = rate_limit("slow down");
        e.retry_after = Some(Duration::from_secs(900));
        assert_eq!(classify(&e).kind, ErrorKind::Quota);
    }

    #[test]
    fn fatal_is_one_short_line() {
        let info = classify(&LlmError::new(format!(
            "bad request: {}\nsecond line",
            "x".repeat(500)
        )));
        assert!(
            info.kind == ErrorKind::Fatal
                && !info.summary.contains('\n')
                && info.summary.chars().count() <= 203
        );
    }

    #[test]
    fn parse_retry_after_cases() {
        assert_eq!(
            parse_retry_after(r#""retryDelay": "22030s""#),
            Some(22030.0)
        );
        assert_eq!(
            parse_retry_after("Please retry in 6h7m10.5s."),
            Some(6.0 * 3600.0 + 7.0 * 60.0 + 10.5)
        );
        assert_eq!(parse_retry_after("retry in 45s"), Some(45.0));
        assert_eq!(parse_retry_after("no hint here"), None);
    }

    #[test]
    fn anthropic_credit_balance_is_out_of_credit() {
        let e = LlmError::new(r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."}}"#).with_status(400);
        let info = classify(&e);
        assert_eq!(info.kind, ErrorKind::Quota);
        assert!(
            info.summary
                .starts_with("out of credit (credit balance too low)")
        );
    }

    #[test]
    fn model_not_found_is_one_clear_line() {
        let e = LlmError::new(r#"AnthropicException - {"type":"error","error":{"type":"not_found_error","message":"model: claude-3-5-sonnet-20240620"}}"#).with_status(404);
        let info = classify(&e);
        assert_eq!(info.kind, ErrorKind::Fatal);
        assert_eq!(
            info.summary,
            "model not found: check the model ID (it may be retired or misspelled)"
        );
    }

    #[test]
    fn a_provider_message_inside_json_becomes_the_summary() {
        let e = LlmError::new("GeminiException BadRequestError - {\n  \"error\": {\n    \"code\": 400,\n    \"message\": \"Thinking budget is not supported for this model.\",\n    \"status\": \"INVALID_ARGUMENT\"\n  }\n}").with_status(400);
        let info = classify(&e);
        assert_eq!(info.kind, ErrorKind::Fatal);
        assert_eq!(
            info.summary,
            "refused (400): Thinking budget is not supported for this model."
        );
    }

    fn clock(t: Arc<Mutex<f64>>) -> Cooldowns {
        Cooldowns::with_clock(Arc::new(move || *t.lock().unwrap()))
    }

    #[test]
    fn quota_cooldown_uses_retry_delay_and_counts_down() {
        let t = Arc::new(Mutex::new(1000.0));
        let c = clock(t.clone());
        c.record_failure("g", &rate_limit(GEMINI_QUOTA));
        assert!(!c.is_available("g"));
        *t.lock().unwrap() += 3.0 * 3600.0;
        assert!(
            c.cooldown("g")
                .unwrap()
                .summary
                .ends_with("resets in ~3h07m")
        );
        *t.lock().unwrap() = 1000.0 + 22031.0;
        assert!(c.is_available("g"));
    }

    #[test]
    fn transient_cools_down_briefly_and_fatal_not_at_all() {
        let t = Arc::new(Mutex::new(0.0));
        let c = clock(t.clone());
        c.record_failure("m", &LlmError::new("bad request").with_status(400));
        assert!(c.is_available("m"));
        c.record_failure("m", &LlmError::new("busy").with_status(503));
        assert!(!c.is_available("m"));
        assert_eq!(c.active().len(), 1);
        *t.lock().unwrap() = 61.0;
        assert!(c.is_available("m"));
        c.record_failure("q", &rate_limit("insufficient_quota"));
        *t.lock().unwrap() += DEFAULT_QUOTA_COOLDOWN - 10.0;
        assert!(!c.is_available("q"));
        assert!(c.clear_model("q") && c.is_available("q"));
    }

    fn req(model: &str) -> ChatRequest {
        ChatRequest {
            model: model.into(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            options: CallOptions::default(),
        }
    }

    #[tokio::test]
    async fn a_transient_error_is_retried_once() {
        let p = MockProvider::new();
        p.error("m", LlmError::new("busy").with_status(503))
            .text("m", "ok");
        let c = Cooldowns::new();
        let out = call_with_retry(&p, &c, &req("m"), &mut |_| {}, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(out.text, "ok");
        assert_eq!(p.calls_to("m"), 2);
        assert!(c.is_available("m"));
    }

    #[tokio::test]
    async fn twice_transient_fails_and_cools_down() {
        let p = MockProvider::new();
        p.error("m", LlmError::new("busy").with_status(503))
            .error("m", LlmError::new("busy").with_status(503));
        let c = Cooldowns::new();
        let err = call_with_retry(&p, &c, &req("m"), &mut |_| {}, Duration::ZERO)
            .await
            .unwrap_err();
        assert_eq!(err.info().kind, ErrorKind::Transient);
        assert!(!c.is_available("m"));
        // in cooldown: no request at all
        let err = call_with_retry(&p, &c, &req("m"), &mut |_| {}, Duration::ZERO)
            .await
            .unwrap_err();
        assert!(matches!(err, CallFailure::Unavailable { .. }));
        assert_eq!(p.calls_to("m"), 2);
    }

    #[tokio::test]
    async fn no_retry_after_streaming_or_for_quota() {
        let p = MockProvider::new();
        let mut streamed = LlmError::new("connection reset").with_status(502);
        streamed.streamed = true;
        p.error("a", streamed);
        p.error("b", rate_limit("insufficient_quota"));
        let c = Cooldowns::new();
        let e = call_with_retry(&p, &c, &req("a"), &mut |_| {}, Duration::ZERO)
            .await
            .unwrap_err();
        assert!(e.streamed());
        let e = call_with_retry(&p, &c, &req("b"), &mut |_| {}, Duration::ZERO)
            .await
            .unwrap_err();
        assert_eq!(e.info().kind, ErrorKind::Quota);
        assert_eq!((p.calls_to("a"), p.calls_to("b")), (1, 1));
    }
}
