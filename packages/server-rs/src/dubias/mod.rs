//! Dubias-compatible model fingerprint detection.
//!
//! This module integrates the Dubias protocol (<https://github.com/Ikaleio/dubias>) with OpenCode's
//! configured providers. The scoring core (`features`, `numeric`, `ranker`, `rerank`, `codec`,
//! `challenge`, `analysis`, `templates.json`) and the tokenizer probe model are ported from the
//! MIT-licensed `lmfpd` Rust SDK; see `LICENSE.lmfpd`. Requests, streaming, cancellation, data
//! download/checksum, run history and the HTTP/TUI integration are native to this server.

pub mod analysis;
pub mod challenge;
pub mod codec;
pub mod data;
pub mod engine;
pub mod error;
pub mod features;
pub mod numeric;
pub mod probe;
pub mod ranker;
pub mod rerank;
pub mod request;
pub mod stream;
pub mod tokenizer;

use serde::{Deserialize, Serialize};

pub use challenge::{generate_challenges, generate_challenges_for};
pub use data::DEFAULT_DATA_URLS;
pub use error::Error;
pub use features::parse_numbers;

/// One model reply and the number count its challenge asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    pub text: String,
    pub expected_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Challenge {
    pub id: String,
    pub expected_count: u64,
    pub prompt: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Api {
    #[default]
    Responses,
    ChatCompletions,
    Messages,
    Gemini,
}

impl Api {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Responses => "responses",
            Self::ChatCompletions => "chat",
            Self::Messages => "anthropic",
            Self::Gemini => "gemini",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Scored,
    Partial,
    Unscorable,
    NotModel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbabilityStatus {
    Unavailable,
    ReferenceCalibrated,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalysisResult {
    pub model: String,
    pub display_name: String,
    pub family: String,
    pub family_name: String,
    pub score: f64,
    pub probability: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Calibration {
    pub method: String,
    pub run: String,
    pub tau: f64,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub index: usize,
    pub parsed_numbers: usize,
    pub minimum_numbers: u64,
    pub accepted: bool,
    pub raw_out_of_range_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sequence {
    pub autocorrelation: f64,
    pub small_step_share: f64,
    pub model_like: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelVersion {
    pub base_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub insufficient: bool,
    pub label: String,
    pub reason: String,
    pub threshold: Option<f64>,
    pub method: String,
}

/// The scoring result, same JSON shape as the lmfpd SDKs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Analysis {
    pub decision: Decision,
    pub prediction: String,
    pub prediction_name: String,
    pub family_prediction: String,
    pub family_prediction_name: String,
    pub results: Vec<AnalysisResult>,
    pub ranking_score: Option<f64>,
    pub probability: Option<f64>,
    pub probability_status: ProbabilityStatus,
    pub probability_scope: Option<String>,
    pub calibration: Option<Calibration>,
    pub used_outputs: usize,
    pub diagnostics: Vec<Diagnostic>,
    pub sequence: Option<Sequence>,
    pub method: String,
    pub model_version: ModelVersion,
    pub evidence: Evidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleState {
    Queued,
    Waiting,
    Streaming,
    Complete,
    Truncated,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    pub state: SampleState,
    /// The numbers used for scoring; capped at `expected_count` when the reply had more.
    pub text: String,
    pub raw_text: String,
    pub count: u64,
    pub expected_count: u64,
    pub first_byte_ms: Option<u64>,
    pub response_model: Option<String>,
    pub response_id: Option<String>,
    pub error: Option<String>,
}
