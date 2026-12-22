//! Model token usage, priced per model, so a session's total can hold both
//! the sandbox it ran in and the model calls it made.
//!
//! A [`TokenUsage`] is one model call, as reported by an OpenTelemetry
//! GenAI span (`gen_ai.usage.*`). Like intervals, token records are raw
//! measurements; cost is derived through the `tokens` list of a
//! [`crate::PriceModel`]:
//!
//! ```json
//! "tokens": [
//!   { "model": "example-large-*", "input_per_mtok": 3.0, "output_per_mtok": 15.0,
//!     "cache_read_per_mtok": 0.3, "cache_write_per_mtok": 3.75 },
//!   { "model": "*", "provider": "example-ai", "input_per_mtok": 1.0, "output_per_mtok": 5.0 }
//! ]
//! ```
//!
//! Per the GenAI semantic conventions, `input_tokens` includes cache reads
//! and cache writes, so the plain input price applies to what is left after
//! subtracting them.

use serde::{Deserialize, Serialize};

use crate::Identity;

/// Token usage of one model call.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Unique per call (OTLP: `<trace_id>/<span_id>`); duplicates are
    /// dropped on ingest.
    pub id: String,
    /// When the call ended, Unix epoch milliseconds.
    pub end_ms: u64,
    /// Who the call belongs to. `session` is the join key to sandbox
    /// intervals.
    pub identity: Identity,
    /// `gen_ai.provider.name` (or the older `gen_ai.system`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// `gen_ai.response.model`, else `gen_ai.request.model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// All input tokens, cached ones included.
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Input tokens served from the provider's cache (part of `input_tokens`).
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// Input tokens written to the provider's cache (part of `input_tokens`).
    #[serde(default)]
    pub cache_write_tokens: u64,
}

impl TokenUsage {
    /// Input tokens billed at the plain input price.
    pub fn uncached_input_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_sub(self.cache_read_tokens)
            .saturating_sub(self.cache_write_tokens)
    }
}

/// Prices for one model (or a family of models), per million tokens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenPrice {
    /// Model name. A trailing `*` matches any suffix; `*` alone matches
    /// every model.
    pub model: String,
    /// When set, only calls from this provider match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
    /// Price of a cache read. Defaults to the input price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_per_mtok: Option<f64>,
    /// Price of a cache write. Defaults to the input price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_per_mtok: Option<f64>,
}

impl TokenPrice {
    pub fn matches(&self, u: &TokenUsage) -> bool {
        if let Some(p) = &self.provider {
            if u.provider.as_deref() != Some(p.as_str()) {
                return false;
            }
        }
        let model = u.model.as_deref().unwrap_or("");
        match self.model.strip_suffix('*') {
            Some(prefix) => model.starts_with(prefix),
            None => model == self.model,
        }
    }

    pub fn price(&self, u: &TokenUsage) -> TokenCost {
        let per = |tokens: u64, price: f64| tokens as f64 / 1e6 * price;
        TokenCost {
            id: u.id.clone(),
            identity: u.identity.clone(),
            input: per(u.uncached_input_tokens(), self.input_per_mtok),
            output: per(u.output_tokens, self.output_per_mtok),
            cache_read: per(
                u.cache_read_tokens,
                self.cache_read_per_mtok.unwrap_or(self.input_per_mtok),
            ),
            cache_write: per(
                u.cache_write_tokens,
                self.cache_write_per_mtok.unwrap_or(self.input_per_mtok),
            ),
            priced: true,
        }
    }

    pub fn validate(&self) -> Vec<String> {
        let prices = [
            Some(self.input_per_mtok),
            Some(self.output_per_mtok),
            self.cache_read_per_mtok,
            self.cache_write_per_mtok,
        ];
        if prices.iter().flatten().any(|p| !p.is_finite() || *p < 0.0) {
            vec![format!(
                "token price for {:?} has an invalid price",
                self.model
            )]
        } else {
            vec![]
        }
    }
}

/// Cost of one model call. Derived, never stored.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenCost {
    pub id: String,
    pub identity: Identity,
    /// Uncached input tokens.
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    /// False when no token price matched the call's model: it is counted
    /// but costs nothing.
    pub priced: bool,
}

impl TokenCost {
    pub fn total(&self) -> f64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    /// A zero cost for a call no price matched.
    pub fn unpriced(u: &TokenUsage) -> Self {
        TokenCost {
            id: u.id.clone(),
            identity: u.identity.clone(),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(model: &str) -> TokenUsage {
        TokenUsage {
            id: "t/s".into(),
            model: Some(model.into()),
            provider: Some("acme-ai".into()),
            input_tokens: 1_000_000,
            output_tokens: 200_000,
            cache_read_tokens: 600_000,
            cache_write_tokens: 100_000,
            ..Default::default()
        }
    }

    fn price(model: &str) -> TokenPrice {
        TokenPrice {
            model: model.into(),
            provider: None,
            input_per_mtok: 3.0,
            output_per_mtok: 15.0,
            cache_read_per_mtok: Some(0.3),
            cache_write_per_mtok: None,
        }
    }

    #[test]
    fn cached_input_is_priced_apart_from_plain_input() {
        let c = price("m").price(&usage("m"));
        assert!((c.input - 0.9).abs() < 1e-9); // 300k uncached * $3/M
        assert!((c.output - 3.0).abs() < 1e-9);
        assert!((c.cache_read - 0.18).abs() < 1e-9);
        assert!((c.cache_write - 0.3).abs() < 1e-9); // falls back to input price
        assert!((c.total() - 4.38).abs() < 1e-9);
    }

    #[test]
    fn model_patterns_and_provider() {
        assert!(price("big-*").matches(&usage("big-2026-01")));
        assert!(!price("big-*").matches(&usage("small")));
        assert!(price("*").matches(&usage("anything")));
        let mut p = price("*");
        p.provider = Some("other".into());
        assert!(!p.matches(&usage("anything")));
    }

    #[test]
    fn cache_counts_above_input_do_not_go_negative() {
        let mut u = usage("m");
        u.input_tokens = 10;
        assert_eq!(u.uncached_input_tokens(), 0);
    }
}
