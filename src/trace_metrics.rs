use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricScope {
    LatestModelReport,
    ModelStep,
    Turn,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModelMetric {
    TokenUsage {
        scope: MetricScope,
        #[serde(flatten)]
        counts: TokenCounts,
    },
    FirstToken {
        scope: MetricScope,
        elapsed_ms: u64,
    },
    ContextWindow {
        used_tokens: u64,
        capacity_tokens: u64,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct TokenCounts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_write_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    total_tokens: Option<u64>,
}

impl ModelMetric {
    pub(crate) fn codex_usage(info: &Value) -> Option<Self> {
        let counts =
            serde_json::from_value::<TokenCounts>(info["last_token_usage"].clone()).ok()?;
        Self::usage(MetricScope::LatestModelReport, counts)
    }

    pub(crate) fn opencode_step(tokens: &Value) -> Option<Self> {
        Self::usage(
            MetricScope::ModelStep,
            TokenCounts {
                input_tokens: tokens["input"].as_u64(),
                output_tokens: tokens["output"].as_u64(),
                cached_input_tokens: tokens["cache"]["read"].as_u64(),
                cache_write_input_tokens: tokens["cache"]["write"].as_u64(),
                reasoning_output_tokens: tokens["reasoning"].as_u64(),
                total_tokens: tokens["total"].as_u64(),
            },
        )
    }

    fn usage(scope: MetricScope, counts: TokenCounts) -> Option<Self> {
        (counts != TokenCounts::default()).then_some(Self::TokenUsage { scope, counts })
    }
}
