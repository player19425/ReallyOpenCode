//! Run orchestration, progress, cancellation, history and export for `/dubias`.
//!
//! A run tests one or more configured provider/model pairs over N rounds. Each round sends the
//! configured number of challenges (concurrently, bounded by `concurrency`), stores every raw
//! response, and scores the valid replies with the shared Dubias detector. Runs are asynchronous:
//! the HTTP handler returns immediately and the TUI polls `GET /api/experimental/dubias/runs/{id}`.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::dubias::data::{self, LoadedReference, ReferenceData};
use crate::dubias::request::RequestConfig;
use crate::dubias::stream;
use crate::dubias::{
    Analysis, Api, Challenge, DEFAULT_DATA_URLS, Decision, Error, Output, Sample, SampleState,
    analysis, generate_challenges_for, probe, tokenizer,
};
use crate::providers::Providers;
use crate::util::now_ms;

const MAX_MODELS_PER_RUN: usize = 40;
const MAX_ROUNDS: u32 = 20;
const HISTORY_LIMIT: usize = 40;
const RETRY_DELAY: Duration = Duration::from_secs(1);
const REFERENCE_TTL: f64 = 86_400.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiFormat {
    #[default]
    Auto,
    Chat,
    Responses,
    Anthropic,
    Gemini,
}

impl ApiFormat {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Some(Self::Auto),
            "chat" | "chat-completions" | "chatcompletion" | "cc" | "openai" => Some(Self::Chat),
            "responses" | "response" => Some(Self::Responses),
            "anthropic" | "messages" | "message" => Some(Self::Anthropic),
            "gemini" => Some(Self::Gemini),
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for ApiFormat {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).ok_or_else(|| {
            serde::de::Error::custom(
                "api must be auto, chat, responses, anthropic, or gemini",
            )
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelRef {
    #[serde(rename = "providerID", alias = "provider_id", alias = "provider")]
    pub provider_id: String,
    #[serde(rename = "modelID", alias = "model_id", alias = "model", alias = "id")]
    pub model_id: String,
}

impl ModelRef {
    pub fn label(&self) -> String {
        format!("{}/{}", self.provider_id, self.model_id)
    }
}

/// Request payload accepted by `POST /api/experimental/dubias/runs`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRequest {
    #[serde(default)]
    pub models: Vec<ModelRef>,
    #[serde(default = "default_rounds")]
    pub rounds: u32,
    #[serde(default = "default_count")]
    pub count: u32,
    /// `null` uses the official random sizes 292..=332; `Some(n)` asks for n integers (80..=355),
    /// e.g. 300.
    #[serde(default)]
    pub challenge_size: Option<u32>,
    #[serde(default)]
    pub api: ApiFormat,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub service_tier: Option<String>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(default)]
    pub strict: Option<bool>,
    #[serde(default)]
    pub retries: Option<u32>,
    #[serde(default)]
    pub concurrency: Option<u32>,
    #[serde(default)]
    pub timeout: Option<u64>,
    #[serde(default)]
    pub tokenizer_probe: bool,
    #[serde(default)]
    pub max_probes: Option<u32>,
}

fn default_rounds() -> u32 {
    1
}
fn default_count() -> u32 {
    3
}

impl Default for RunRequest {
    fn default() -> Self {
        Self {
            models: Vec::new(),
            rounds: 1,
            count: 3,
            challenge_size: Some(300),
            api: ApiFormat::Auto,
            effort: None,
            service_tier: None,
            stream: None,
            strict: None,
            retries: None,
            concurrency: None,
            timeout: None,
            tokenizer_probe: false,
            max_probes: None,
        }
    }
}

impl RunRequest {
    pub fn retries(&self) -> u32 {
        self.retries.unwrap_or(1).min(5)
    }
    pub fn concurrency(&self) -> usize {
        self.concurrency.unwrap_or(3).clamp(1, 3) as usize
    }
    pub fn timeout_secs(&self) -> u64 {
        self.timeout.unwrap_or(120).clamp(1, 600)
    }
    pub fn strict(&self) -> bool {
        self.strict.unwrap_or(false)
    }
    pub fn stream(&self) -> bool {
        self.stream.unwrap_or(true)
    }
    pub fn max_probes(&self) -> usize {
        self.max_probes.unwrap_or(tokenizer::MAXIMUM_PROBES as u32).clamp(4, tokenizer::MAXIMUM_PROBES as u32) as usize
    }
    pub fn validate(&self) -> Result<(), String> {
        if self.models.is_empty() {
            return Err("Select at least one model.".into());
        }
        if self.models.len() > MAX_MODELS_PER_RUN {
            return Err(format!(
                "At most {MAX_MODELS_PER_RUN} models can run in one Dubias run."
            ));
        }
        if !(1..=MAX_ROUNDS).contains(&self.rounds) {
            return Err(format!("rounds must be between 1 and {MAX_ROUNDS}."));
        }
        if !(1..=3).contains(&self.count) {
            return Err("count must be 1, 2, or 3 (samples per round).".into());
        }
        if let Some(size) = self.challenge_size
            && !(80..=355).contains(&size)
        {
            return Err("challengeSize must be between 80 and 355.".into());
        }
        if self.strict() && self.count != 3 {
            return Err("strict mode requires count 3.".into());
        }
        if self.retries.is_some_and(|retries| retries > 5) {
            return Err("retries must be between 0 and 5.".into());
        }
        if let Some(concurrency) = self.concurrency
            && !(1..=3).contains(&concurrency)
        {
            return Err("concurrency must be 1, 2, or 3.".into());
        }
        if let Some(tier) = self.service_tier.as_deref()
            && !["flex", "default", "fast", "ultrafast"].contains(&tier)
        {
            return Err("serviceTier must be flex, default, fast, or ultrafast.".into());
        }
        Ok(())
    }
}

/// Parse a `POST /runs` JSON body. Models may be `{providerID, modelID}` or `"provider/model"`
/// strings.
pub fn parse_run_request(value: &Value) -> Result<RunRequest, String> {
    let mut value = value.clone();
    if let Some(models) = value.get_mut("models").and_then(Value::as_array_mut) {
        for model in models.iter_mut() {
            if let Value::String(reference) = model {
                let (provider, id) = reference
                    .split_once('/')
                    .ok_or_else(|| format!("model `{reference}` must be provider/model"))?;
                *model = json!({"providerID": provider, "modelID": id});
            }
        }
    }
    serde_json::from_value::<RunRequest>(value).map_err(|error| format!("Invalid run request: {error}"))
}

/// A provider/model target resolved from OpenCode's provider config and credentials.
#[derive(Clone, Debug)]
pub struct ResolvedTarget {
    pub provider_id: String,
    pub model_id: String,
    pub label: String,
    pub provider_name: String,
    pub provider_icon: Option<String>,
    pub model_icon: Option<String>,
    pub base_url: String,
    pub api_key: String,
    pub api: Api,
    pub headers: Vec<(String, String)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceInfo {
    pub built_at: String,
    pub base_sha256: String,
    pub detector_sha256: String,
    pub source: String,
    pub models: usize,
    pub detector_bytes: usize,
}

impl ReferenceInfo {
    fn from_loaded(loaded: &LoadedReference) -> Self {
        Self {
            built_at: loaded.built_at.clone(),
            base_sha256: loaded.data.base_sha256.clone(),
            detector_sha256: loaded.detector_sha256.clone(),
            source: loaded.source.clone(),
            models: loaded.models.len(),
            detector_bytes: loaded.detector_bytes,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SampleAttempt {
    pub state: SampleState,
    pub error: Option<String>,
    pub response_model: Option<String>,
    pub first_byte_ms: Option<u64>,
    pub at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SampleRecord {
    pub index: usize,
    pub state: SampleState,
    pub text: String,
    pub raw_text: String,
    pub count: u64,
    pub expected_count: u64,
    pub first_byte_ms: Option<u64>,
    pub response_model: Option<String>,
    pub response_id: Option<String>,
    pub error: Option<String>,
    pub attempts: u32,
    pub previous_attempts: Vec<SampleAttempt>,
    pub received_at: i64,
}

impl SampleRecord {
    fn from_sample(index: usize, sample: Sample, attempts: u32, previous_attempts: Vec<SampleAttempt>) -> Self {
        Self {
            index,
            state: sample.state,
            text: sample.text,
            raw_text: sample.raw_text,
            count: sample.count,
            expected_count: sample.expected_count,
            first_byte_ms: sample.first_byte_ms,
            response_model: sample.response_model,
            response_id: sample.response_id,
            error: sample.error,
            attempts,
            previous_attempts,
            received_at: now_i64(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoundRun {
    pub index: usize,
    pub status: String,
    pub challenges: Vec<Challenge>,
    pub samples: Vec<SampleRecord>,
    pub analysis: Option<Analysis>,
    pub error: Option<String>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

impl RoundRun {
    fn pending(index: usize) -> Self {
        Self {
            index,
            status: "pending".into(),
            challenges: Vec::new(),
            samples: Vec::new(),
            analysis: None,
            error: None,
            started_at: None,
            finished_at: None,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSummary {
    pub rounds_scored: usize,
    pub winners: Vec<String>,
    pub winner_counts: BTreeMap<String, u32>,
    pub most_frequent: Option<String>,
    pub latest_prediction: Option<String>,
    pub latest_prediction_name: Option<String>,
    pub latest_family: Option<String>,
    pub latest_family_name: Option<String>,
    pub latest_probability: Option<f64>,
    pub latest_score: Option<f64>,
    pub latest_decision: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRun {
    pub provider_id: String,
    pub model_id: String,
    pub label: String,
    pub provider_name: String,
    pub provider_icon: Option<String>,
    pub model_icon: Option<String>,
    pub api: String,
    pub base_url: String,
    pub status: String,
    pub error: Option<String>,
    pub declared_model: String,
    pub declared_name: String,
    pub declared_in_reference_bank: bool,
    pub detected_model: Option<String>,
    pub detected_name: Option<String>,
    pub detected_family: Option<String>,
    pub detected_family_name: Option<String>,
    pub declared_vs_detected: String,
    pub warning: Option<String>,
    pub rounds: Vec<RoundRun>,
    pub tokenizer: Option<Value>,
    pub summary: ModelSummary,
}

/// One sample currently streaming, mirrored into `Progress` so polling clients can show the numbers live.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveSample {
    pub model_index: usize,
    pub round_index: usize,
    pub sample_index: usize,
    pub state: SampleState,
    pub count: u64,
    pub expected_count: u64,
    pub numbers: Vec<u32>,
    pub text: String,
    pub first_byte_ms: Option<u64>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub phase: String,
    pub total_samples: u32,
    pub completed_samples: u32,
    pub total_models: u32,
    pub completed_models: u32,
    pub current_model: Option<String>,
    pub current_round: Option<u32>,
    /// Live partial numbers of the samples currently streaming (updated on every streamed chunk).
    #[serde(default)]
    pub live_samples: Vec<LiveSample>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub id: String,
    pub status: String,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub error: Option<String>,
    pub request: RunRequest,
    pub reference: Option<ReferenceInfo>,
    pub models: Vec<ModelRun>,
    pub progress: Progress,
    pub warnings: Vec<String>,
}

impl Run {
    fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({"id": self.id, "status": self.status}))
    }
}

#[derive(Clone)]
struct Record {
    run: Arc<Mutex<Run>>,
    cancel: watch::Sender<bool>,
}

struct Inner {
    client: reqwest::Client,
    cache_dir: PathBuf,
    history_path: Option<PathBuf>,
    reference: tokio::sync::RwLock<Option<LoadedReference>>,
    reference_error: Mutex<Option<String>>,
    runs: Mutex<HashMap<String, Record>>,
    order: Mutex<Vec<String>>,
    fixed_reference: Option<Arc<LoadedReference>>,
}

/// The Dubias service shared through `AppState`.
#[derive(Clone)]
pub struct DubiasService {
    inner: Arc<Inner>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_i64() -> i64 {
    now_ms() as i64
}

fn http_client() -> reqwest::Client {
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn normalize_model_id(id: &str) -> String {
    let lower = id.trim().to_ascii_lowercase();
    let without_provider = lower.rsplit('/').next().unwrap_or(&lower);
    without_provider.split(':').next().unwrap_or(without_provider).to_string()
}

impl DubiasService {
    /// Creates the service with its own cache/history directory (under OpenCode's data dir,
    /// never inside the SQLite database or config files).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        let service = Self {
            inner: Arc::new(Inner {
                client: http_client(),
                cache_dir: dir.join("cache"),
                history_path: Some(dir.join("history.json")),
                reference: tokio::sync::RwLock::new(None),
                reference_error: Mutex::new(None),
                runs: Mutex::new(HashMap::new()),
                order: Mutex::new(Vec::new()),
                fixed_reference: None,
            }),
        };
        service.load_history();
        service
    }

    /// In-memory service for tests: no history file.
    pub fn in_memory(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            inner: Arc::new(Inner {
                client: http_client(),
                cache_dir: cache_dir.into(),
                history_path: None,
                reference: tokio::sync::RwLock::new(None),
                reference_error: Mutex::new(None),
                runs: Mutex::new(HashMap::new()),
                order: Mutex::new(Vec::new()),
                fixed_reference: None,
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_fixed_reference(mut self, loaded: LoadedReference) -> Self {
        let inner = Arc::get_mut(&mut self.inner).expect("unique inner before sharing");
        inner.fixed_reference = Some(Arc::new(loaded));
        self
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.inner.client
    }

    fn load_history(&self) {
        let Some(path) = self.inner.history_path.clone() else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            return;
        };
        let Ok(runs) = serde_json::from_str::<Vec<Run>>(&text) else {
            return;
        };
        let mut map = lock(&self.inner.runs);
        let mut order = lock(&self.inner.order);
        for mut run in runs {
            if run.status == "running" || run.status == "queued" {
                run.status = "failed".into();
                run.error = Some("The server restarted while this run was in progress.".into());
                run.finished_at = Some(now_i64());
            }
            // Interrupted runs have no live task; cancellation is a no-op for them.
            let (cancel, _) = watch::channel(true);
            map.insert(run.id.clone(), Record { run: Arc::new(Mutex::new(run.clone())), cancel });
            order.push(run.id.clone());
        }
    }

    fn persist_history(&self) {
        let Some(path) = self.inner.history_path.clone() else {
            return;
        };
        let order = lock(&self.inner.order).clone();
        let map = lock(&self.inner.runs);
        let runs: Vec<Run> = order
            .iter()
            .rev()
            .filter_map(|id| map.get(id))
            .map(|record| lock(&record.run).clone())
            .filter(|run| {
                !matches!(run.status.as_str(), "running" | "queued")
            })
            .take(HISTORY_LIMIT)
            .collect();
        drop(map);
        let Ok(text) = serde_json::to_string(&runs) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    fn sources() -> Vec<String> {
        if let Some(dir) = std::env::var_os("OPENCODE_DUBIAS_DATA_DIR").filter(|v| !v.is_empty()) {
            return vec![PathBuf::from(dir).to_string_lossy().into_owned()];
        }
        if let Some(raw) = std::env::var_os("OPENCODE_DUBIAS_SOURCES").filter(|v| !v.is_empty()) {
            let list: Vec<String> = raw
                .to_string_lossy()
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if !list.is_empty() {
                return list;
            }
        }
        DEFAULT_DATA_URLS.iter().map(|s| s.to_string()).collect()
    }

    pub(crate) async fn ensure_reference(&self, force: bool) -> Result<LoadedReference, Error> {
        if let Some(fixed) = &self.inner.fixed_reference {
            return Ok((**fixed).clone());
        }
        if !force {
            let cached = self.inner.reference.read().await.clone();
            if let Some(loaded) = cached {
                return Ok(loaded);
            }
        } else {
            *self.inner.reference.write().await = None;
        }
        let sources = Self::sources();
        let cache = self.inner.cache_dir.join("reference.bin");
        let result = data::load(&self.inner.client, &sources, &cache, if force { 0.0 } else { REFERENCE_TTL }).await;
        match result {
            Ok(loaded) => {
                *self.inner.reference_error.lock().unwrap_or_else(PoisonError::into_inner) = None;
                *self.inner.reference.write().await = Some(loaded.clone());
                Ok(loaded)
            }
            Err(error) => {
                *self.inner.reference_error.lock().unwrap_or_else(PoisonError::into_inner) = Some(error.to_string());
                Err(error)
            }
        }
    }

    pub async fn reference_info(&self) -> Value {
        let loaded = self.inner.reference.read().await.clone();
        let error = self
            .inner
            .reference_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match loaded {
            Some(loaded) => json!({
                "status": "ready",
                "info": ReferenceInfo::from_loaded(&loaded),
                "models": loaded.models,
            }),
            None => json!({
                "status": if error.is_some() { "error" } else { "not_loaded" },
                "error": error,
                "info": null,
                "note": "The official Dubias reference (shared_detector.bin) is downloaded and verified with SHA-256 on the first test or when you press refresh.",
            }),
        }
    }

    pub async fn refresh_reference(&self) -> Result<Value, String> {
        let loaded = self.ensure_reference(true).await.map_err(|error| error.to_string())?;
        Ok(json!({
            "status": "ready",
            "info": ReferenceInfo::from_loaded(&loaded),
            "models": loaded.models,
        }))
    }

    /// Catalog of available providers/models with provider/model icon glyphs when known, plus
    /// reference status and history summaries.
    pub async fn catalog(&self, providers: &Providers) -> Value {
        let provider_infos = providers.list_providers();
        let model_infos = providers.list_models();
        let mut out = Vec::new();
        for provider in &provider_infos {
            let Some(id) = provider.get("id").and_then(Value::as_str) else {
                continue;
            };
            let name = provider.get("name").and_then(Value::as_str).unwrap_or(id);
            let mut models = Vec::new();
            for model in &model_infos {
                if model.get("providerID").and_then(Value::as_str) != Some(id) {
                    continue;
                }
                let Some(model_id) = model.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let family = model.get("family").and_then(Value::as_str);
                let cost = model.get("cost").and_then(Value::as_array);
                let free = cost.is_some_and(|costs| {
                    !costs.is_empty()
                        && costs.iter().all(|cost| {
                            cost.get("input").and_then(Value::as_f64).unwrap_or(0.0) == 0.0
                                && cost.get("output").and_then(Value::as_f64).unwrap_or(0.0) == 0.0
                        })
                });
                models.push(json!({
                    "id": model_id,
                    "name": model.get("name").and_then(Value::as_str).unwrap_or(model_id),
                    "family": family,
                    "icon": model_icon(model_id, family),
                    "enabled": model.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                    "free": free,
                }));
            }
            models.sort_by(|a, b| {
                a["name"]
                    .as_str()
                    .unwrap_or("")
                    .to_lowercase()
                    .cmp(&b["name"].as_str().unwrap_or("").to_lowercase())
            });
            out.push(json!({
                "id": id,
                "name": name,
                "icon": provider_icon(id),
                "package": provider.get("package").and_then(Value::as_str),
                "models": models,
            }));
        }
        json!({
            "providers": out,
            "reference": self.reference_info().await,
            "formats": ["auto", "chat", "responses", "anthropic", "gemini"],
            "limits": {
                "rounds": [1, MAX_ROUNDS],
                "challengeSize": [80, 355],
                "count": [1, 3],
                "concurrency": [1, 3],
                "models": MAX_MODELS_PER_RUN,
            },
        })
    }

    /// Starts a run and returns its initial snapshot. `targets` are resolved provider credentials.
    pub fn start_run(&self, request: RunRequest, targets: Vec<ResolvedTarget>) -> Result<Value, String> {
        request.validate()?;
        if targets.len() != request.models.len() {
            return Err("resolved targets do not match the requested models".into());
        }
        let id = format!("dub_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let now = now_i64();
        let rounds = request.rounds as usize;
        let count = request.count;
        let models = targets
            .iter()
            .map(|target| ModelRun {
                provider_id: target.provider_id.clone(),
                model_id: target.model_id.clone(),
                label: target.label.clone(),
                provider_name: target.provider_name.clone(),
                provider_icon: target.provider_icon.clone(),
                model_icon: target.model_icon.clone(),
                api: target.api.as_str().into(),
                base_url: target.base_url.clone(),
                status: "pending".into(),
                error: None,
                declared_model: target.model_id.clone(),
                declared_name: target.model_id.clone(),
                declared_in_reference_bank: false,
                detected_model: None,
                detected_name: None,
                detected_family: None,
                detected_family_name: None,
                declared_vs_detected: "unknown".into(),
                warning: None,
                rounds: (0..rounds).map(RoundRun::pending).collect(),
                tokenizer: None,
                summary: ModelSummary::default(),
            })
            .collect();
        let run = Run {
            id: id.clone(),
            status: "queued".into(),
            created_at: now,
            started_at: None,
            finished_at: None,
            error: None,
            request: request.clone(),
            reference: self
                .inner
                .fixed_reference
                .as_ref()
                .map(|loaded| ReferenceInfo::from_loaded(loaded)),
            models,
            progress: Progress {
                phase: "queued".into(),
                total_samples: (targets.len() as u32) * request.rounds * count,
                completed_samples: 0,
                total_models: targets.len() as u32,
                completed_models: 0,
                current_model: None,
                current_round: None,
                live_samples: Vec::new(),
            },
            warnings: vec![
                "Dubias only compares against the models in its reference bank: confidence is a closed probability over that list and does not prove the real upstream identity. Use several rounds and other evidence.".into(),
            ],
        };
        let snapshot = run.to_value();
        let (cancel, rx) = watch::channel(false);
        let handle = Arc::new(Mutex::new(run));
        {
            let mut map = lock(&self.inner.runs);
            map.insert(
                id.clone(),
                Record {
                    run: Arc::clone(&handle),
                    cancel,
                },
            );
            lock(&self.inner.order).push(id.clone());
            // Keep memory bounded; oldest finished runs remain in history.json.
            let mut order = lock(&self.inner.order);
            while order.len() > HISTORY_LIMIT * 2 {
                let oldest = order.remove(0);
                if map.get(&oldest).is_some_and(|record| {
                    let run = lock(&record.run);
                    !matches!(run.status.as_str(), "running" | "queued")
                }) {
                    map.remove(&oldest);
                } else {
                    order.insert(0, oldest);
                    break;
                }
            }
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let service = self.clone();
            runtime.spawn(async move {
                service.execute(id, targets, rx).await;
            });
        } else {
            // Synchronous tests without a runtime cannot execute; mark failed clearly.
            let mut run = lock(&handle);
            run.status = "failed".into();
            run.error = Some("No async runtime available to execute the Dubias run.".into());
        }
        Ok(snapshot)
    }

    fn update_run(&self, id: &str, mutate: impl FnOnce(&mut Run)) {
        let Some(record) = lock(&self.inner.runs).get(id).cloned() else {
            return;
        };
        let mut run = lock(&record.run);
        mutate(&mut run);
    }

    /// Mirrors the partial state of one streaming sample into `progress.liveSamples`.
    fn update_live_sample(&self, id: &str, model_index: usize, round_index: usize, sample_index: usize, sample: &Sample) {
        let numbers = crate::dubias::parse_numbers(&sample.text);
        let mut text: String = sample.text.chars().take(600).collect();
        if sample.text.chars().count() > 600 {
            text.push('…');
        }
        self.update_run(id, |run| {
            let entry = LiveSample {
                model_index,
                round_index,
                sample_index,
                state: sample.state,
                count: sample.count,
                expected_count: sample.expected_count,
                numbers,
                text,
                first_byte_ms: sample.first_byte_ms,
                error: sample.error.clone(),
            };
            let live = &mut run.progress.live_samples;
            if let Some(slot) = live.iter_mut().find(|slot| {
                slot.model_index == model_index && slot.round_index == round_index && slot.sample_index == sample_index
            }) {
                *slot = entry;
            } else {
                live.push(entry);
                live.sort_by_key(|slot| (slot.model_index, slot.round_index, slot.sample_index));
            }
        });
    }

    async fn execute(&self, id: String, targets: Vec<ResolvedTarget>, cancel: watch::Receiver<bool>) {
        self.update_run(&id, |run| {
            run.status = "running".into();
            run.started_at = Some(now_i64());
            run.progress.phase = "loading_reference".into();
        });
        let loaded = match self.ensure_reference(false).await {
            Ok(loaded) => loaded,
            Err(error) => {
                let message = error.to_string();
                self.update_run(&id, |run| {
                    run.status = "failed".into();
                    run.error = Some(message.clone());
                    run.progress.phase = "failed".into();
                    run.finished_at = Some(now_i64());
                });
                self.persist_history();
                return;
            }
        };
        self.update_run(&id, |run| {
            run.reference = Some(ReferenceInfo::from_loaded(&loaded));
            run.progress.phase = "running".into();
        });
        let request = {
            let record = lock(&self.inner.runs).get(&id).cloned();
            record
                .map(|record| lock(&record.run).request.clone())
                .unwrap_or_default()
        };
        let reference_ids: Vec<String> = loaded
            .data
            .models
            .iter()
            .map(|model| model.id.to_ascii_lowercase())
            .collect();
        let mut any_scored = false;
        let mut any_failed = false;
        for (model_index, target) in targets.iter().enumerate() {
            if *cancel.borrow() {
                self.update_run(&id, |run| {
                    if let Some(model) = run.models.get_mut(model_index)
                        && model.status == "pending"
                    {
                        model.status = "cancelled".into();
                    }
                });
                continue;
            }
            let config = RequestConfig {
                base_url: target.base_url.clone(),
                api_key: target.api_key.clone(),
                model: target.model_id.clone(),
                api: target.api,
                effort: request.effort.clone().unwrap_or_default(),
                service_tier: request.service_tier.clone().unwrap_or_else(|| "default".into()),
                stream: request.stream(),
                strict: request.strict(),
                count: request.count as usize,
                parallel: request.concurrency().min(request.count as usize),
                timeout_ms: request.timeout_secs() * 1000,
                extra_headers: target.headers.clone(),
                opencode_session: None,
            };
            let declared_in_bank = reference_ids
                .contains(&normalize_model_id(&target.model_id));
            self.update_run(&id, |run| {
                if let Some(model) = run.models.get_mut(model_index) {
                    model.status = "running".into();
                    model.declared_in_reference_bank = declared_in_bank;
                }
                run.progress.current_model = Some(target.label.clone());
                run.progress.current_round = Some(1);
            });
            let mut model_scored = false;
            let mut model_error: Option<String> = None;
            for round_index in 0..request.rounds as usize {
                if *cancel.borrow() {
                    break;
                }
                self.update_run(&id, |run| {
                    run.progress.current_round = Some((round_index + 1) as u32);
                    run.progress
                        .live_samples
                        .retain(|slot| !(slot.model_index == model_index && slot.round_index == round_index));
                    if let Some(model) = run.models.get_mut(model_index)
                        && let Some(round) = model.rounds.get_mut(round_index)
                    {
                        round.status = "running".into();
                        round.started_at = Some(now_i64());
                    }
                });
                let challenges = match generate_challenges_for(request.count as usize, request.challenge_size) {
                    Ok(challenges) => challenges,
                    Err(error) => {
                        model_error = Some(error.to_string());
                        self.update_run(&id, |run| {
                            if let Some(model) = run.models.get_mut(model_index)
                                && let Some(round) = model.rounds.get_mut(round_index)
                            {
                                round.status = "failed".into();
                                round.error = Some(error.to_string());
                                round.finished_at = Some(now_i64());
                            }
                        });
                        break;
                    }
                };
                self.update_run(&id, |run| {
                    if let Some(model) = run.models.get_mut(model_index)
                        && let Some(round) = model.rounds.get_mut(round_index)
                    {
                        round.challenges = challenges.clone();
                    }
                });
                let mut samples: Vec<SampleRecord> = Vec::with_capacity(request.count as usize);
                let concurrency = request.concurrency();
                let indices: Vec<usize> = (0..request.count as usize).collect();
                let mut cancelled = false;
                for chunk in indices.chunks(concurrency) {
                    if *cancel.borrow() {
                        cancelled = true;
                        break;
                    }
                    let futures = chunk.iter().map(|&index| {
                        let client = self.inner.client.clone();
                        let config = config.clone();
                        let challenge = challenges[index].clone();
                        let mut rx = cancel.clone();
                        let retries = request.retries();
                        let service = self.clone();
                        let run_id = id.clone();
                        async move {
                            let mut previous = Vec::new();
                            let mut attempts = 0u32;
                            let sample = loop {
                                attempts += 1;
                                if *rx.borrow() {
                                    let mut sample = stream::failed_sample(&challenge, "Request cancelled.");
                                    sample.state = SampleState::Failed;
                                    break sample;
                                }
                                let sample = {
                                    let service = service.clone();
                                    let run_id = run_id.clone();
                                    stream::sample(&client, &config, &challenge, &mut rx, move |live| {
                                        service.update_live_sample(&run_id, model_index, round_index, index, live);
                                    })
                                    .await
                                };
                                let valid = matches!(
                                    sample.state,
                                    SampleState::Complete | SampleState::Truncated
                                );
                                if valid || attempts > retries || *rx.borrow() {
                                    break sample;
                                }
                                previous.push(SampleAttempt {
                                    state: sample.state,
                                    error: sample.error.clone(),
                                    response_model: sample.response_model.clone(),
                                    first_byte_ms: sample.first_byte_ms,
                                    at: now_i64(),
                                });
                                tokio::select! {
                                    _ = rx.changed() => break sample,
                                    _ = tokio::time::sleep(RETRY_DELAY) => {}
                                }
                            };
                            SampleRecord::from_sample(index, sample, attempts, previous)
                        }
                    });
                    let mut settled: Vec<SampleRecord> = join_all(futures).await;
                    settled.sort_by_key(|sample| sample.index);
                    let count = settled.len() as u32;
                    samples.extend(settled);
                    self.update_run(&id, |run| {
                        run.progress.completed_samples =
                            (run.progress.completed_samples + count).min(run.progress.total_samples);
                        run.progress
                            .live_samples
                            .retain(|slot| !(slot.model_index == model_index && slot.round_index == round_index));
                        if let Some(model) = run.models.get_mut(model_index)
                            && let Some(round) = model.rounds.get_mut(round_index)
                        {
                            let mut merged = samples.clone();
                            merged.sort_by_key(|sample| sample.index);
                            round.samples = merged;
                        }
                    });
                }
                if *cancel.borrow() {
                    cancelled = true;
                }
                let outputs: Vec<Output> = samples
                    .iter()
                    .filter(|sample| {
                        matches!(sample.state, SampleState::Complete | SampleState::Truncated)
                    })
                    .map(|sample| Output {
                        text: sample.text.clone(),
                        expected_count: sample.expected_count,
                    })
                    .collect();
                let mut round_error: Option<String> = None;
                let analysis = if outputs.is_empty() {
                    round_error = Some("No valid samples in this round.".into());
                    None
                } else {
                    match analysis::analyze_outputs(&outputs, &loaded.data, request.strict()) {
                        Ok(analysis) => Some(analysis),
                        Err(error) => {
                            round_error = Some(error.to_string());
                            None
                        }
                    }
                };
                if analysis.is_some() {
                    model_scored = true;
                    any_scored = true;
                }
                self.update_run(&id, |run| {
                    if let Some(model) = run.models.get_mut(model_index)
                        && let Some(round) = model.rounds.get_mut(round_index)
                    {
                        round.samples = samples.clone();
                        round.analysis = analysis.clone();
                        round.error = round_error.clone();
                        round.status = if cancelled {
                            "cancelled".into()
                        } else {
                            "completed".into()
                        };
                        round.finished_at = Some(now_i64());
                        model.summary = summarize(&model.rounds);
                    }
                });
                if cancelled {
                    break;
                }
            }
            if request.tokenizer_probe && !*cancel.borrow() {
                let options = probe::ProbeOptions {
                    max_probes: request.max_probes(),
                    concurrency: 4,
                    timeout_ms: (request.timeout_secs() * 1000).clamp(1_000, 90_000),
                };
                let probe_run = probe::run_probe(
                    &self.inner.client,
                    &config,
                    &options,
                    &cancel,
                    |_| {},
                )
                .await;
                let report = match tokenizer::bank() {
                    Ok(bank) => probe_run.report(bank, &target.model_id),
                    Err(error) => json!({"error": {"code": "bank", "message": error}}),
                };
                self.update_run(&id, |run| {
                    if let Some(model) = run.models.get_mut(model_index) {
                        model.tokenizer = Some(report.clone());
                    }
                });
            }
            let cancelled = *cancel.borrow();
            let (summary, detected) = {
                let record = lock(&self.inner.runs).get(&id).cloned();
                record
                    .map(|record| {
                        let run = lock(&record.run);
                        let model = &run.models[model_index];
                        (model.summary.clone(), evaluate_model(model, &loaded.data))
                    })
                    .unwrap_or((ModelSummary::default(), evaluate_model_placeholder()))
            };
            let status = if cancelled {
                "cancelled"
            } else if model_scored {
                "completed"
            } else {
                any_failed = true;
                if model_error.is_none() {
                    model_error = Some("No round produced a ranking. Check the errors above.".into());
                }
                "failed"
            };
            self.update_run(&id, |run| {
                if let Some(model) = run.models.get_mut(model_index) {
                    model.summary = summary;
                    model.detected_model = detected.0.clone();
                    model.detected_name = detected.1.clone();
                    model.detected_family = detected.2.clone();
                    model.detected_family_name = detected.3.clone();
                    model.declared_vs_detected = detected.4.clone();
                    model.warning = detected.5.clone();
                    model.status = status.into();
                    model.error = model_error.clone();
                }
                run.progress.completed_models += 1;
            });
        }
        let cancelled = *cancel.borrow();
        self.update_run(&id, |run| {
            run.status = if cancelled {
                "cancelled".into()
            } else if any_scored || !any_failed {
                "completed".into()
            } else {
                "failed".into()
            };
            if run.status == "failed" && run.error.is_none() {
                run.error = Some("All models failed to produce a ranking.".into());
            }
            run.progress.phase = run.status.clone();
            run.progress.live_samples.clear();
            run.finished_at = Some(now_i64());
        });
        self.persist_history();
    }

    pub fn get_run(&self, id: &str) -> Option<Value> {
        let record = lock(&self.inner.runs).get(id).cloned()?;
        let run = lock(&record.run);
        Some(run.to_value())
    }

    pub fn list_runs(&self) -> Vec<Value> {
        let order = lock(&self.inner.order).clone();
        let map = lock(&self.inner.runs);
        let mut runs: Vec<&Record> = Vec::new();
        for id in order.iter().rev() {
            if let Some(record) = map.get(id) {
                runs.push(record);
            }
            if runs.len() >= HISTORY_LIMIT {
                break;
            }
        }
        let runs: Vec<Value> = runs
            .into_iter()
            .map(|record| {
                let run = lock(&record.run);
                json!({
                    "id": run.id,
                    "status": run.status,
                    "createdAt": run.created_at,
                    "startedAt": run.started_at,
                    "finishedAt": run.finished_at,
                    "rounds": run.request.rounds,
                    "count": run.request.count,
                    "challengeSize": run.request.challenge_size,
                    "api": run.request.api,
                    "tokenizerProbe": run.request.tokenizer_probe,
                    "referenceBuiltAt": run.reference.as_ref().map(|r| r.built_at.clone()),
                    "models": run.models.iter().map(|model| json!({
                        "providerID": model.provider_id,
                        "modelID": model.model_id,
                        "label": model.label,
                        "status": model.status,
                        "detected": model.detected_model,
                        "declaredVsDetected": model.declared_vs_detected,
                        "latestProbability": model.summary.latest_probability,
                    })).collect::<Vec<_>>(),
                    "progress": run.progress,
                })
            })
            .collect();
        runs
    }

    pub fn cancel_run(&self, id: &str) -> Result<Value, String> {
        let record = lock(&self.inner.runs)
            .get(id)
            .cloned()
            .ok_or_else(|| format!("Dubias run not found: {id}"))?;
        let _ = record.cancel.send(true);
        let run = lock(&record.run);
        Ok(run.to_value())
    }

    pub fn export_json(&self, id: &str) -> Result<String, String> {
        let run = self.get_run(id).ok_or_else(|| format!("Dubias run not found: {id}"))?;
        serde_json::to_string_pretty(&run).map_err(|error| error.to_string())
    }

    pub fn export_csv(&self, id: &str) -> Result<String, String> {
        let Some(record) = lock(&self.inner.runs).get(id).cloned() else {
            return Err(format!("Dubias run not found: {id}"));
        };
        let run = lock(&record.run);
        let mut out = String::from(
            "run_id,status,model_provider,model_declared,api,round,decision,prediction,prediction_name,family,score,probability,winner,used_outputs,declared_vs_detected,error\n",
        );
        for model in &run.models {
            for round in &model.rounds {
                let winner = round
                    .analysis
                    .as_ref()
                    .map(|analysis| analysis.prediction.clone())
                    .unwrap_or_default();
                let (decision, prediction, prediction_name, family, score, probability, used) =
                    match &round.analysis {
                        Some(analysis) => (
                            format!("{:?}", analysis.decision).to_lowercase(),
                            analysis.prediction.clone(),
                            analysis.prediction_name.clone(),
                            analysis.family_prediction.clone(),
                            analysis.ranking_score.map(|v| format!("{v:.6}")).unwrap_or_default(),
                            analysis.probability.map(|v| format!("{v:.6}")).unwrap_or_default(),
                            analysis.used_outputs.to_string(),
                        ),
                        None => (
                            String::new(),
                            String::new(),
                            String::new(),
                            String::new(),
                            String::new(),
                            String::new(),
                            String::new(),
                        ),
                    };
                let row = [
                    run.id.clone(),
                    run.status.clone(),
                    model.provider_id.clone(),
                    model.model_id.clone(),
                    model.api.clone(),
                    (round.index + 1).to_string(),
                    decision,
                    prediction,
                    prediction_name,
                    family,
                    score,
                    probability,
                    winner,
                    used,
                    model.declared_vs_detected.clone(),
                    round.error.clone().unwrap_or_default(),
                ];
                out.push_str(
                    &row.iter()
                        .map(|field| csv_escape(field))
                        .collect::<Vec<_>>()
                        .join(","),
                );
                out.push('\n');
            }
        }
        Ok(out)
    }

    /// Scores saved outputs offline against the loaded reference (or downloads it first).
    pub async fn analyze_outputs(&self, outputs: Vec<Output>, strict: bool) -> Result<Analysis, String> {
        let loaded = self.ensure_reference(false).await.map_err(|e| e.to_string())?;
        analysis::analyze_outputs(&outputs, &loaded.data, strict).map_err(|e| e.to_string())
    }
}

fn summarize(rounds: &[RoundRun]) -> ModelSummary {
    let mut summary = ModelSummary::default();
    for round in rounds {
        let Some(analysis) = &round.analysis else {
            continue;
        };
        if !matches!(analysis.decision, Decision::Scored | Decision::Partial) {
            summary.latest_decision = Some(format!("{:?}", analysis.decision).to_lowercase());
            continue;
        }
        summary.rounds_scored += 1;
        if !analysis.prediction.is_empty() {
            summary.winners.push(analysis.prediction.clone());
            *summary
                .winner_counts
                .entry(analysis.prediction.clone())
                .or_insert(0) += 1;
        }
        summary.latest_prediction = Some(analysis.prediction.clone());
        summary.latest_prediction_name = Some(analysis.prediction_name.clone());
        summary.latest_family = Some(analysis.family_prediction.clone());
        summary.latest_family_name = Some(analysis.family_prediction_name.clone());
        summary.latest_probability = analysis.probability;
        summary.latest_score = analysis.ranking_score;
        summary.latest_decision = Some(format!("{:?}", analysis.decision).to_lowercase());
    }
    summary.most_frequent = summary
        .winner_counts
        .iter()
        .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
        .map(|(id, _)| id.clone());
    summary
}

/// Returns `(detected_model, detected_name, family, family_name, declared_vs_detected, warning)`.
fn evaluate_model(
    model: &ModelRun,
    reference: &ReferenceData,
) -> (Option<String>, Option<String>, Option<String>, Option<String>, String, Option<String>) {
    let Some(prediction) = model.summary.latest_prediction.clone() else {
        return (
            None,
            None,
            None,
            None,
            "unknown".into(),
            Some(
                "No detection: no round produced a valid ranking. Check the errors and raw responses."
                    .into(),
            ),
        );
    };
    let name = model
        .summary
        .latest_prediction_name
        .clone()
        .unwrap_or_else(|| prediction.clone());
    let family = model.summary.latest_family.clone();
    let family_name = model.summary.latest_family_name.clone();
    let declared = normalize_model_id(&model.model_id);
    let detected = normalize_model_id(&prediction);
    let (relation, warning) = if declared == detected {
        (
            "match".to_string(),
            None,
        )
    } else {
        let in_bank = reference
            .models
            .iter()
            .any(|entry| normalize_model_id(&entry.id) == declared);
        let reason = if in_bank {
            format!(
                "Declared model \"{}\" does not match detected \"{}\" (family {}). Dubias compares against its reference bank and may assign another model when the real one is not in the list.",
                model.model_id,
                name,
                family_name.as_deref().unwrap_or("desconocida")
            )
        } else {
            format!(
                "Declared model \"{}\" is not in the Dubias reference bank; the closest detected model is \"{}\" (family {}). This does not prove the upstream is that model.",
                model.model_id,
                name,
                family_name.as_deref().unwrap_or("desconocida")
            )
        };
        ("mismatch".to_string(), Some(reason))
    };
    (
        Some(prediction),
        Some(name),
        family,
        family_name,
        relation,
        warning,
    )
}

fn evaluate_model_placeholder() -> (Option<String>, Option<String>, Option<String>, Option<String>, String, Option<String>) {
    (None, None, None, None, "unknown".into(), None)
}

fn csv_escape(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

/// Built-in provider glyphs. The models.dev catalog OpenCode consumes does not ship logo images,
/// so the UI shows these glyphs when a provider/model family is recognized and nothing otherwise.
pub fn provider_icon(provider_id: &str) -> Option<&'static str> {
    let id = provider_id.to_ascii_lowercase();
    Some(match id.as_str() {
        "openai" => "✦",
        "anthropic" => "✳",
        "google" | "gemini" => "◆",
        "opencode" | "opencode-go" => "◈",
        "openrouter" => "⬢",
        "deepseek" => "❖",
        "xai" | "grok" => "✕",
        "mistral" => "▲",
        "groq" => "⚡",
        "cohere" => "≋",
        "together" | "togetherai" => "✚",
        "fireworks" => "✹",
        "cerebras" => "◉",
        "moonshot" | "kimi" => "☾",
        "zai" | "minimax" => "◐",
        id if id.contains("openai") => "✦",
        id if id.contains("anthropic") || id.contains("claude") => "✳",
        id if id.contains("google") || id.contains("gemini") => "◆",
        _ => return None,
    })
}

pub fn model_icon(model_id: &str, family: Option<&str>) -> Option<&'static str> {
    let lower = model_id.to_ascii_lowercase();
    let family = family.unwrap_or("").to_ascii_lowercase();
    let haystack = format!("{lower} {family}");
    Some(if haystack.contains("claude") {
        "✳"
    } else if haystack.contains("gpt") || haystack.contains("o1") || haystack.contains("o3") || haystack.contains("o4") {
        "✦"
    } else if haystack.contains("gemini") {
        "◆"
    } else if haystack.contains("deepseek") {
        "❖"
    } else if haystack.contains("qwen") {
        "◇"
    } else if haystack.contains("grok") {
        "✕"
    } else if haystack.contains("llama") {
        "▲"
    } else if haystack.contains("mistral") || haystack.contains("mixtral") {
        "▲"
    } else if haystack.contains("kimi") || haystack.contains("moonshot") {
        "☾"
    } else if haystack.contains("glm") {
        "◐"
    } else {
        return None;
    })
}

/// Convenience for the HTTP layer: resolves every requested model through `Providers`.
pub fn resolve_targets(
    providers: &Providers,
    models: &[ModelRef],
    format: ApiFormat,
) -> Result<Vec<ResolvedTarget>, String> {
    models
        .iter()
        .map(|model| {
            providers
                .dubias_target(&model.provider_id, &model.model_id, format)
                .map_err(|error| format!("{}/{}: {error}", model.provider_id, model.model_id))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dubias::data::LoadedReference;
    use crate::dubias::ranker::{
        FeatureBank, PositionalHead, Preprocessing, Ranker, References,
    };
    use futures_util::StreamExt;
    use axum::Router;
    use axum::body::Body;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::Response;
    use axum::routing::post;

    const EXPECTED: u64 = 300;

    /// Sequence with strong negative lag-1 autocorrelation and jumps > 20, like a model reply
    /// (passes the sequence-shape gate).
    fn model_like_numbers(count: usize, seed: usize) -> String {
        (0..count)
            .map(|i| {
                let k = i as u32;
                let v = if i % 2 == 0 {
                    230 + ((k * 37 + seed as u32 * 11) % 120)
                } else {
                    10 + ((k * 53 + seed as u32 * 17) % 120)
                };
                v.to_string()
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn synthetic_reference() -> LoadedReference {
        let models = vec![
            crate::dubias::data::Model {
                id: "model-a".into(),
                display_name: "Model A".into(),
                family: "fam-a".into(),
                family_name: "Family A".into(),
            },
            crate::dubias::data::Model {
                id: "model-b".into(),
                display_name: "Model B".into(),
                family: "fam-b".into(),
                family_name: "Family B".into(),
            },
        ];
        let meta = models
            .iter()
            .map(|m| crate::dubias::data::ModelMeta {
                id: m.id.clone(),
                display_name: m.display_name.clone(),
                family: m.family.clone(),
                family_name: m.family_name.clone(),
                response_count: 1,
            })
            .collect();
        let params = |sizes: &[usize]| -> Vec<Preprocessing> {
            sizes
                .iter()
                .map(|&size| Preprocessing {
                    mean: vec![0.0; size],
                    scale: vec![1.0; size],
                })
                .collect()
        };
        let rows = |n: usize, len: usize, value: f64| -> Vec<Vec<f64>> {
            (0..n).map(|_| vec![value; len]).collect()
        };
        let bank = |dim: usize| FeatureBank {
            feature_mean: vec![0.0; dim],
            feature_scale: vec![1.0; dim],
            nuisance_basis: Vec::new(),
            centroids: rows(2, dim, 0.01),
        };
        let ranker = Ranker {
            head_params: params(&[355, 74]),
            full_params: params(&[355, 74]),
            lda_weights: rows(2, 429, 0.001),
            lda_bias: vec![0.0, 0.0],
            references: vec![
                References::new(429, &rows(1, 429, 0.01)),
                References::new(429, &rows(1, 429, 0.02)),
            ],
            hellinger: bank(355),
            ordered: bank(74),
            environment_centroids: vec![rows(2, 74, 0.01)],
            blend_frequency: 0.5,
            blend_positional: 0.5,
            positional: PositionalHead {
                params: params(&[355, 74, 102, 220]),
                weights: rows(2, 751, 0.001),
                bias: vec![0.0, 0.0],
            },
        };
        let data = ReferenceData {
            built_at: "test-build".into(),
            models,
            base_sha256: "test-base".into(),
            ranker,
            rerank: None,
            transitions: false,
            calibration: None,
        };
        LoadedReference {
            built_at: data.built_at.clone(),
            detector_sha256: "test-detector".into(),
            source: "test".into(),
            models: meta,
            detector_bytes: 0,
            data: Arc::new(data),
        }
    }

    async fn mock_chat_server() -> (String, tokio::task::JoinHandle<()>) {
        async fn handler(headers: HeaderMap, body: String) -> Response {
            let _ = headers;
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let seed = value
                .get("messages")
                .and_then(|m| m.get(0))
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                .map(|text| text.len())
                .unwrap_or(0);
            let text = model_like_numbers(EXPECTED as usize, seed);
            let chunk = json!({
                "id": "chatcmpl-test",
                "model": "model-b",
                "choices": [{"index":0,"delta":{"content": text},"finish_reason":"stop"}]
            });
            let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from(sse))
                .unwrap()
        }
        let app = Router::new().route("/v1/chat/completions", post(handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/v1"), task)
    }

    fn target(base_url: &str) -> ResolvedTarget {
        ResolvedTarget {
            provider_id: "mock".into(),
            model_id: "declared-model".into(),
            label: "Mock · declared-model".into(),
            provider_name: "Mock".into(),
            provider_icon: provider_icon("openai").map(str::to_string),
            model_icon: model_icon("declared-model", None).map(str::to_string),
            base_url: base_url.into(),
            api_key: "sk-test-secret".into(),
            api: Api::ChatCompletions,
            headers: Vec::new(),
        }
    }

    async fn wait_finished(service: &DubiasService, id: &str) -> Run {
        for _ in 0..400 {
            let value = service.get_run(id).unwrap();
            let run: Run = serde_json::from_value(value).unwrap();
            if matches!(run.status.as_str(), "completed" | "failed" | "cancelled") {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("run did not finish");
    }

    #[tokio::test]
    async fn run_with_simulated_sse_produces_ranking_history_and_exports() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, server) = mock_chat_server().await;
        let service = DubiasService::in_memory(dir.path()).with_fixed_reference(synthetic_reference());
        let request = RunRequest {
            models: vec![ModelRef {
                provider_id: "mock".into(),
                model_id: "declared-model".into(),
            }],
            rounds: 2,
            count: 3,
            challenge_size: Some(EXPECTED as u32),
            api: ApiFormat::Chat,
            retries: Some(0),
            concurrency: Some(2),
            timeout: Some(10),
            ..RunRequest::default()
        };
        let started = service.start_run(request, vec![target(&base_url)]).unwrap();
        let id = started["id"].as_str().unwrap().to_string();
        let run = wait_finished(&service, &id).await;
        assert_eq!(run.status, "completed", "run error: {:?}", run.error);
        assert_eq!(run.models.len(), 1);
        let model = &run.models[0];
        assert_eq!(model.status, "completed", "model error: {:?}", model.error);
        assert_eq!(model.rounds.len(), 2);
        for round in &model.rounds {
            assert_eq!(round.status, "completed");
            assert_eq!(round.samples.len(), 3);
            let analysis = round.analysis.as_ref().expect("analysis");
            assert!(
                matches!(analysis.decision, Decision::Scored | Decision::Partial),
                "decision: {:?} evidence: {:?}",
                analysis.decision,
                analysis.evidence
            );
            assert!(matches!(analysis.prediction.as_str(), "model-a" | "model-b"));
            assert!(matches!(
                round.samples[0].state,
                SampleState::Complete | SampleState::Truncated
            ));
            assert!(round.samples[0].raw_text.contains(','));
            assert_eq!(round.samples[0].response_model.as_deref(), Some("model-b"));
        }
        assert_eq!(model.declared_vs_detected, "mismatch");
        assert!(model.warning.as_deref().unwrap_or("").contains("Declared"));
        assert!(!model.declared_in_reference_bank);
        assert_eq!(model.summary.rounds_scored, 2);
        assert_eq!(model.summary.winners.len(), 2);
        assert!(model.summary.latest_probability.is_none());

        let json = service.export_json(&id).unwrap();
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["id"], json!(id));
        assert!(parsed["models"][0]["rounds"][0]["samples"][0]["rawText"].is_string());

        let csv = service.export_csv(&id).unwrap();
        assert!(csv.starts_with("run_id,status,"));
        assert_eq!(csv.lines().count(), 3);
        assert!(csv.contains("declared-model"));
        assert!(!csv.contains("sk-test-secret"));

        let listed = service.list_runs();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], json!(id));
        server.abort();
    }

    #[tokio::test]
    async fn cancel_stops_a_streaming_run_and_keeps_partial_state() {
        async fn slow_handler() -> Response {
            let stream = futures_util::stream::once(async {
                Ok::<_, std::convert::Infallible>(bytes::Bytes::from_static(
                    b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"1, 2\"}}]}\n\n",
                ))
            })
            .chain(futures_util::stream::pending());
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .unwrap()
        }
        let app = Router::new().route("/v1/chat/completions", post(slow_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let dir = tempfile::tempdir().unwrap();
        let service = DubiasService::in_memory(dir.path()).with_fixed_reference(synthetic_reference());
        let request = RunRequest {
            models: vec![ModelRef {
                provider_id: "mock".into(),
                model_id: "declared-model".into(),
            }],
            rounds: 1,
            count: 1,
            challenge_size: Some(EXPECTED as u32),
            api: ApiFormat::Chat,
            retries: Some(0),
            timeout: Some(30),
            ..RunRequest::default()
        };
        let started = service
            .start_run(request, vec![target(&format!("http://{addr}/v1"))])
            .unwrap();
        let id = started["id"].as_str().unwrap().to_string();
        tokio::time::sleep(Duration::from_millis(150)).await;
        let live = service.get_run(&id).unwrap();
        assert!(
            live.pointer("/progress/liveSamples").and_then(Value::as_array).is_some_and(|samples| {
                samples.iter().any(|sample| {
                    sample["state"] == json!("streaming")
                        && sample["numbers"].as_array().is_some_and(|numbers| !numbers.is_empty())
                })
            }),
            "streaming progress should expose live numbers: {live}"
        );
        service.cancel_run(&id).unwrap();
        let run = wait_finished(&service, &id).await;
        assert_eq!(run.status, "cancelled");
        assert_eq!(run.models[0].status, "cancelled");
        assert!(run.models[0].rounds[0].samples.iter().any(|sample| {
            sample.state == SampleState::Failed
                && sample.error.as_deref().is_some_and(|e| e.contains("cancelled"))
        }));
        server.abort();
    }

    #[tokio::test]
    async fn request_validation_and_model_ref_parsing() {
        let request = parse_run_request(&json!({
            "models": ["openai/gpt-4o", {"providerID": "anthropic", "modelID": "claude"}],
            "rounds": 2,
            "challengeSize": 300,
            "api": "chat"
        }))
        .unwrap();
        assert_eq!(request.models.len(), 2);
        assert_eq!(request.models[0].provider_id, "openai");
        assert_eq!(request.models[1].model_id, "claude");
        assert_eq!(request.api, ApiFormat::Chat);
        assert!(request.validate().is_ok());

        let mut bad = request.clone();
        bad.strict = Some(true);
        bad.count = 2;
        assert!(bad.validate().is_err());
        bad.count = 3;
        bad.challenge_size = Some(400);
        assert!(bad.validate().is_err());
        bad.challenge_size = Some(300);
        bad.models.clear();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn csv_escape_quotes_fields() {
        assert_eq!(csv_escape("plain"), "plain");
        assert_eq!(csv_escape("a,b\"c"), "\"a,b\"\"c\"");
    }

    #[tokio::test]
    async fn missing_reference_gives_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        // Use a non-routable local port through the public loader to avoid real downloads.
        let error = data::load(&http_client(), &["http://127.0.0.1:9/".into()], &dir.path().join("cache.bin"), 0.0)
            .await
            .err()
            .expect("load must fail");
        assert!(error.to_string().contains("cannot download Dubias reference data"));
    }

    #[tokio::test]
    async fn offline_analyze_scores_saved_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let service = DubiasService::in_memory(dir.path()).with_fixed_reference(synthetic_reference());
        let outputs: Vec<Output> = (0..3)
            .map(|seed| Output {
                text: model_like_numbers(EXPECTED as usize, seed),
                expected_count: EXPECTED,
            })
            .collect();
        let analysis = service.analyze_outputs(outputs, false).await.unwrap();
        assert!(matches!(analysis.decision, Decision::Scored | Decision::Partial));
        assert!(analysis.evidence.label.to_lowercase().contains("ranking"));
    }

    #[tokio::test]
    async fn history_is_persisted_and_reloaded() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, server) = mock_chat_server().await;
        let request = RunRequest {
            models: vec![ModelRef {
                provider_id: "mock".into(),
                model_id: "declared-model".into(),
            }],
            rounds: 1,
            count: 3,
            challenge_size: Some(EXPECTED as u32),
            api: ApiFormat::Chat,
            retries: Some(0),
            concurrency: Some(3),
            timeout: Some(10),
            ..RunRequest::default()
        };
        let id = {
            let service =
                DubiasService::new(dir.path()).with_fixed_reference(synthetic_reference());
            let started = service.start_run(request, vec![target(&base_url)]).unwrap();
            let id = started["id"].as_str().unwrap().to_string();
            let run = wait_finished(&service, &id).await;
            assert_eq!(run.status, "completed");
            id
        };
        assert!(dir.path().join("history.json").exists());
        let reopened = DubiasService::new(dir.path());
        let listed = reopened.list_runs();
        assert!(listed.iter().any(|run| run["id"] == json!(id)));
        let loaded = reopened.get_run(&id).expect("history run");
        assert_eq!(loaded["status"], json!("completed"));
        assert!(loaded["models"][0]["rounds"][0]["analysis"].is_object());
        server.abort();
    }

    #[tokio::test]
    #[ignore = "downloads and verifies the official ~7.5 MB Dubias reference data"]
    async fn downloads_official_reference_with_checksum_and_caches_it() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("reference.bin");
        let sources: Vec<String> = DEFAULT_DATA_URLS.iter().map(|s| s.to_string()).collect();
        let loaded = data::load(&http_client(), &sources, &cache, 0.0)
            .await
            .expect("official reference download");
        assert!(loaded.models.len() > 10);
        assert_eq!(loaded.detector_sha256.len(), 64);
        assert!(!loaded.built_at.is_empty());
        assert!(cache.exists());
        // With a cache the loader does not need the network.
        let cached = data::load(
            &http_client(),
            &["http://127.0.0.1:9/".into()],
            &cache,
            86_400.0,
        )
        .await
        .expect("cached reference");
        assert_eq!(cached.detector_sha256, loaded.detector_sha256);
        assert_eq!(cached.built_at, loaded.built_at);
    }
}
