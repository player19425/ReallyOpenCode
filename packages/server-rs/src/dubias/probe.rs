//! Optional tokenizer probe: sends a baseline plus adaptively chosen short requests and reads the
//! input token counts from `usage` (see `shared/tokenizer-probe.ts` and `shared/tokenizer-usage.ts`).

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::watch;

use crate::dubias::request::RequestConfig;
use crate::dubias::stream::frame_end;
use crate::dubias::tokenizer::{
    self, ProbeStep, TokenizerObservation, TokenizerRun, MAXIMUM_PROBES,
};
use crate::dubias::Api;

const PROBE_TIMEOUT_MS: u64 = 90_000;

#[derive(Debug, Clone)]
pub struct ProbeOptions {
    pub max_probes: usize,
    pub concurrency: usize,
    pub timeout_ms: u64,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        Self {
            max_probes: MAXIMUM_PROBES,
            concurrency: 4,
            timeout_ms: PROBE_TIMEOUT_MS,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProbeUsage {
    pub input_tokens: u64,
    pub response_model: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ProbeError {
    pub code: &'static str,
    pub message: String,
    pub http_status: Option<u16>,
}

impl ProbeError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            http_status: None,
        }
    }
}

fn get<'a>(value: &'a Value, key: &str) -> &'a Value {
    value.get(key).unwrap_or(&Value::Null)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

fn count(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

/// Chat reports `prompt_tokens` (already including cached tokens). Responses reports `input_tokens`
/// the same way. Messages reports cache writes and reads outside `input_tokens`.
fn input_tokens(usage: &serde_json::Map<String, Value>, api: Api) -> Option<u64> {
    match api {
        Api::ChatCompletions => count(usage.get("prompt_tokens")),
        Api::Gemini => count(usage.get("promptTokenCount")),
        Api::Responses => count(usage.get("input_tokens")),
        Api::Messages => {
            let base = count(usage.get("input_tokens"))?;
            Some(
                base + count(usage.get("cache_creation_input_tokens")).unwrap_or(0)
                    + count(usage.get("cache_read_input_tokens")).unwrap_or(0),
            )
        }
    }
}

fn merge_usage(usage: &mut serde_json::Map<String, Value>, value: &Value) {
    if let Some(map) = value.as_object() {
        for (key, field) in map {
            if field.as_u64().is_some() {
                usage.insert(key.clone(), field.clone());
            }
        }
    }
}

fn upstream_error(data: &Value) -> Option<ProbeError> {
    let error = get(data, "error");
    let truthy = match error {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    };
    if truthy || get(data, "type") == "error" {
        let detail = [
            text(get(error, "message")),
            text(get(data, "message")),
            text(error),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or("The API stream sent an error event.");
        return Some(ProbeError::new("upstream_stream_error", detail));
    }
    None
}

fn gemini_finish(data: &Value) -> bool {
    data.get("candidates")
        .and_then(Value::as_array)
        .is_some_and(|candidates| {
            candidates
                .iter()
                .any(|candidate| candidate.get("finishReason").is_some())
        })
}

struct UsageReader {
    api: Api,
    usage: serde_json::Map<String, Value>,
    response_model: Option<String>,
    terminal: bool,
}

impl UsageReader {
    fn new(api: Api) -> Self {
        Self {
            api,
            usage: serde_json::Map::new(),
            response_model: None,
            terminal: false,
        }
    }

    fn accept(&mut self, data: &Value) -> Result<(), ProbeError> {
        let data = if data.is_object() {
            data.clone()
        } else {
            Value::Null
        };
        if let Some(error) = upstream_error(&data) {
            return Err(error);
        }
        let response = get(&data, "response");
        let message = get(&data, "message");
        if self.api == Api::Gemini {
            let model = text(get(&data, "modelVersion"));
            if !model.is_empty() {
                self.response_model = Some(model.into());
            }
            if let Some(usage) = data.get("usageMetadata") {
                merge_usage(&mut self.usage, usage);
            }
            self.terminal |= gemini_finish(&data);
            return Ok(());
        }
        if self.api == Api::Responses
            && (text(get(&data, "type")) == "response.failed"
                || text(get(response, "status")) == "failed")
        {
            let detail = text(get(get(response, "error"), "message"));
            return Err(ProbeError::new(
                "upstream_stream_error",
                if detail.is_empty() {
                    String::from("The API reported a failed response.")
                } else {
                    detail.to_string()
                },
            ));
        }
        let model = [text(get(&data, "model")), text(get(response, "model")), text(get(message, "model"))]
            .into_iter()
            .find(|m| !m.is_empty());
        if let Some(model) = model {
            self.response_model = Some(model.into());
        }
        match self.api {
            Api::Messages => {
                if text(get(&data, "type")) == "message_start" {
                    if let Some(usage) = message.get("usage") {
                        merge_usage(&mut self.usage, usage);
                    }
                } else if let Some(usage) = data.get("usage") {
                    merge_usage(&mut self.usage, usage);
                }
            }
            Api::Responses => {
                if let Some(usage) = data.get("usage").or_else(|| response.get("usage")) {
                    merge_usage(&mut self.usage, usage);
                }
            }
            _ => {
                if let Some(usage) = data.get("usage") {
                    merge_usage(&mut self.usage, usage);
                }
            }
        }
        let kind = text(get(&data, "type"));
        self.terminal |= kind == "message_stop"
            || kind == "response.completed"
            || kind == "response.incomplete";
        Ok(())
    }

    fn tokens(&self) -> Option<u64> {
        input_tokens(&self.usage, self.api)
    }

    fn result(self) -> Result<ProbeUsage, ProbeError> {
        let tokens = self
            .tokens()
            .ok_or_else(|| {
                ProbeError::new(
                    "no_usage",
                    "The API response has no input token count in usage. The tokenizer probe needs this count.",
                )
            })?;
        Ok(ProbeUsage {
            input_tokens: tokens,
            response_model: self.response_model,
        })
    }
}

async fn wait_cancelled(mut rx: watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    let _ = rx.changed().await;
}

fn http_error(status: u16, body: &str) -> ProbeError {
    let trimmed = body.trim();
    let detail = serde_json::from_str::<Value>(trimmed)
        .ok()
        .and_then(|data| {
            [
                text(get(get(&data, "error"), "message")),
                text(get(&data, "message")),
            ]
            .into_iter()
            .find(|s| !s.is_empty())
            .map(str::to_string)
        })
        .unwrap_or_else(|| trimmed.chars().take(300).collect());
    let mut error = ProbeError::new(
        if detail.contains("upstream_not_api") {
            "upstream_not_api"
        } else {
            "http"
        },
        format!("HTTP {status}{}", if detail.is_empty() { String::new() } else { format!(": {detail}") }),
    );
    error.http_status = Some(status);
    error
}

/// Sends one probe request and reads its usage. Cancellation and timeout are honored.
pub async fn read_usage(
    client: &reqwest::Client,
    config: &RequestConfig,
    prompt: &str,
    timeout_ms: u64,
    cancel: &watch::Receiver<bool>,
) -> Result<ProbeUsage, ProbeError> {
    if *cancel.borrow() {
        return Err(ProbeError::new("aborted", "The probe request was stopped."));
    }
    let request = config
        .request(prompt, true)
        .map_err(|e| ProbeError::new("request", e.to_string()))?;
    let timeout = Duration::from_millis(if timeout_ms == 0 { PROBE_TIMEOUT_MS } else { timeout_ms });
    let deadline = tokio::time::Instant::now() + timeout;
    let mut builder = client.post(&request.url);
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    let body = serde_json::to_vec(&request.body)
        .map_err(|e| ProbeError::new("request", format!("cannot encode probe request: {e}")))?;
    let cancel = cancel.clone();
    let send = builder.body(body).send();
    let response = tokio::select! {
        biased;
        _ = wait_cancelled(cancel.clone()) => return Err(ProbeError::new("aborted", "The probe request was stopped.")),
        result = tokio::time::timeout_at(deadline, send) => match result {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Err(ProbeError::new("network", error.to_string())),
            Err(_) => return Err(ProbeError::new("timeout", format!("The API did not answer within {} seconds.", timeout_ms as f64 / 1000.0))),
        },
    };
    let status = response.status();
    if !status.is_success() {
        let body = match tokio::time::timeout_at(deadline, response.bytes()).await {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(error)) => return Err(ProbeError::new("network", error.to_string())),
            Err(_) => return Err(ProbeError::new("timeout", "Timed out reading the error response.")),
        };
        return Err(http_error(status.as_u16(), &String::from_utf8_lossy(&body)));
    }
    let event_stream = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"));
    let mut reader = UsageReader::new(config.api);
    if !event_stream {
        let bytes = tokio::select! {
            biased;
            _ = wait_cancelled(cancel.clone()) => return Err(ProbeError::new("aborted", "The probe request was stopped.")),
            result = tokio::time::timeout_at(deadline, response.bytes()) => match result {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(error)) => return Err(ProbeError::new("network", error.to_string())),
                Err(_) => return Err(ProbeError::new("timeout", "Timed out reading the probe response.")),
            },
        };
        let data: Value = serde_json::from_slice(&bytes)
            .map_err(|_| ProbeError::new("bad_stream_json", "The API response is not valid JSON."))?;
        reader.accept(&data)?;
        return reader.result();
    }
    let mut stream = response.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        if reader.terminal && reader.tokens().is_some() {
            break;
        }
        let next = tokio::select! {
            biased;
            _ = wait_cancelled(cancel.clone()) => return Err(ProbeError::new("aborted", "The probe request was stopped.")),
            next = stream.next() => next,
        };
        let Some(chunk) = next else { break };
        let chunk = chunk.map_err(|e| {
            if *cancel.borrow() {
                ProbeError::new("aborted", "The probe request was stopped.")
            } else {
                ProbeError::new("network", e.to_string())
            }
        })?;
        buffer.extend_from_slice(&chunk);
        let mut start = 0;
        while reader.tokens().is_none() || !reader.terminal {
            let Some((at, length)) = frame_end(&buffer[start..]) else {
                break;
            };
            let frame = String::from_utf8_lossy(&buffer[start..start + at]).into_owned();
            start += at + length;
            let payload = frame
                .split("\r\n")
                .flat_map(|line| line.split(['\r', '\n']))
                .filter_map(|line| line.strip_prefix("data:"))
                .map(|line| line.strip_prefix(' ').unwrap_or(line))
                .collect::<Vec<_>>()
                .join("\n");
            if payload.trim() == "[DONE]" {
                reader.terminal = true;
            } else if !payload.is_empty() {
                let data: Value = serde_json::from_str(&payload)
                    .map_err(|_| ProbeError::new("bad_stream_json", "The API response is not valid JSON."))?;
                reader.accept(&data)?;
            }
            if reader.terminal && reader.tokens().is_some() {
                break;
            }
        }
        buffer.drain(..start);
    }
    if !(reader.terminal && reader.tokens().is_some()) && !buffer.is_empty() {
        let frame = String::from_utf8_lossy(&buffer).into_owned();
        let payload = frame
            .split("\r\n")
            .flat_map(|line| line.split(['\r', '\n']))
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|line| line.strip_prefix(' ').unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        if !payload.trim().is_empty() && payload.trim() != "[DONE]" {
            let data: Value = serde_json::from_str(&payload)
                .map_err(|_| ProbeError::new("bad_stream_json", "The API response is not valid JSON."))?;
            reader.accept(&data)?;
        }
    }
    reader.result()
}

struct AskOutcome {
    index: usize,
    result: Result<ProbeUsage, ProbeError>,
}

/// Runs the baseline and adaptive probes. Stops at the first failed request and returns the partial
/// run with `error` set; cancellation preserves everything collected so far.
pub async fn run_probe(
    client: &reqwest::Client,
    config: &RequestConfig,
    options: &ProbeOptions,
    cancel: &watch::Receiver<bool>,
    mut on_update: impl FnMut(&TokenizerRun) + Send,
) -> TokenizerRun {
    let bank = match tokenizer::bank() {
        Ok(bank) => bank,
        Err(error) => {
            return TokenizerRun {
                steps: Vec::new(),
                observations: Vec::new(),
                posterior: None,
                verdict: None,
                baseline_drift: false,
                error: Some(error),
                error_code: Some("bank".into()),
                http_status: None,
                cancelled: false,
            };
        }
    };
    let texts: HashMap<&str, &str> = bank
        .probes
        .iter()
        .map(|probe| (probe.id.as_str(), probe.text.as_str()))
        .collect();
    let maximum = options.max_probes.clamp(4, MAXIMUM_PROBES);
    let concurrency = options.concurrency.max(1);
    let mut run = TokenizerRun {
        steps: Vec::new(),
        observations: Vec::new(),
        posterior: None,
        verdict: None,
        baseline_drift: false,
        error: None,
        error_code: None,
        http_status: None,
        cancelled: false,
    };
    let mut asked: HashSet<String> = HashSet::new();

    async fn batch(
        client: &reqwest::Client,
        config: &RequestConfig,
        bank: &tokenizer::TokenizerBank,
        texts: &HashMap<&str, &str>,
        probes: Vec<Option<String>>,
        options: &ProbeOptions,
        cancel: &watch::Receiver<bool>,
        run: &mut TokenizerRun,
        asked: &mut HashSet<String>,
        on_update: &mut (dyn FnMut(&TokenizerRun) + Send),
    ) -> bool {
        let start = run.steps.len();
        for probe in &probes {
            if let Some(id) = probe {
                asked.insert(id.clone());
            }
            run.steps.push(ProbeStep {
                probe: probe.clone(),
                state: "requesting".into(),
                tokens: None,
                response_model: None,
                error: None,
                error_code: None,
                http_status: None,
            });
        }
        on_update(run);
        let futures = probes.iter().enumerate().map(|(i, probe)| {
            let client = client.clone();
            let config = config.clone();
            let cancel = cancel.clone();
            let text = match probe {
                None => String::new(),
                Some(id) => tokenizer::wrap_probe(
                    bank,
                    texts.get(id.as_str()).copied().unwrap_or(""),
                ),
            };
            async move {
                let result = read_usage(&client, &config, &text, options.timeout_ms, &cancel).await;
                AskOutcome {
                    index: start + i,
                    result,
                }
            }
        });
        let outcomes = futures_util::future::join_all(futures).await;
        for outcome in outcomes {
            match outcome.result {
                Ok(usage) => {
                    let step = &mut run.steps[outcome.index];
                    step.state = "done".into();
                    step.tokens = Some(usage.input_tokens);
                    step.response_model = usage.response_model.clone();
                    let probe = run.steps[outcome.index].probe.clone();
                    run.observations.push(TokenizerObservation {
                        probe,
                        tokens: usage.input_tokens,
                        response_model: usage.response_model,
                    });
                }
                Err(error) => {
                    let step = &mut run.steps[outcome.index];
                    step.state = "failed".into();
                    step.error = Some(error.message.clone());
                    step.error_code = Some(error.code.to_string());
                    step.http_status = error.http_status;
                    if run.error.is_none() {
                        run.error = Some(error.message);
                        run.error_code = Some(error.code.to_string());
                        run.http_status = error.http_status;
                        if error.code == "aborted" {
                            run.cancelled = true;
                        }
                    }
                }
            }
        }
        match tokenizer::tokenizer_posterior(&run.observations) {
            Ok(posterior) => run.posterior = posterior,
            Err(error) => {
                if run.error.is_none() {
                    run.error = Some(error);
                    run.error_code = Some("bank".into());
                }
            }
        }
        on_update(&*run);
        run.error.is_none()
    }

    let initial = match tokenizer::next_probes(None, &asked, (concurrency - 1).min(maximum)) {
        Ok(probes) => probes,
        Err(error) => {
            run.error = Some(error);
            run.error_code = Some("bank".into());
            on_update(&run);
            return run;
        }
    };
    let mut first_batch: Vec<Option<String>> = vec![None];
    first_batch.extend(initial.into_iter().map(Some));
    if batch(
        client,
        config,
        bank,
        &texts,
        first_batch,
        options,
        cancel,
        &mut run,
        &mut asked,
        &mut on_update,
    )
    .await
    {
        loop {
            let Some(posterior) = run.posterior.as_ref() else {
                break;
            };
            if tokenizer::probing_done(posterior, maximum) {
                break;
            }
            let remaining = maximum.saturating_sub(posterior.answered);
            if remaining == 0 {
                break;
            }
            let next = match tokenizer::next_probes(
                Some(posterior),
                &asked,
                concurrency.min(remaining),
            ) {
                Ok(next) => next,
                Err(error) => {
                    run.error = Some(error);
                    run.error_code = Some("bank".into());
                    break;
                }
            };
            if next.is_empty() {
                break;
            }
            let probes: Vec<Option<String>> = next.into_iter().map(Some).collect();
            if !batch(
                client,
                config,
                bank,
                &texts,
                probes,
                options,
                cancel,
                &mut run,
                &mut asked,
                &mut on_update,
            )
            .await
            {
                break;
            }
        }
        if run.error.is_none()
            && !batch(
                client,
                config,
                bank,
                &texts,
                vec![None],
                options,
                cancel,
                &mut run,
                &mut asked,
                &mut on_update,
            )
            .await
        {
        }
        let baselines: HashSet<u64> = run
            .observations
            .iter()
            .filter(|observation| observation.probe.is_none())
            .map(|observation| observation.tokens)
            .collect();
        run.baseline_drift = baselines.len() > 1;
    }
    if let Some(posterior) = run.posterior.as_ref()
        && posterior.answered > 0
    {
        match tokenizer::tokenizer_verdict(posterior, &config.model) {
            Ok(verdict) => run.verdict = Some(verdict),
            Err(error) => {
                if run.error.is_none() {
                    run.error = Some(error);
                    run.error_code = Some("bank".into());
                }
            }
        }
    }
    on_update(&run);
    run
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn input_tokens_follow_each_api() {
        let mut chat = serde_json::Map::new();
        chat.insert("prompt_tokens".into(), json!(42));
        assert_eq!(input_tokens(&chat, Api::ChatCompletions), Some(42));

        let mut messages = serde_json::Map::new();
        messages.insert("input_tokens".into(), json!(30));
        messages.insert("cache_creation_input_tokens".into(), json!(5));
        messages.insert("cache_read_input_tokens".into(), json!(7));
        assert_eq!(input_tokens(&messages, Api::Messages), Some(42));

        let mut responses = serde_json::Map::new();
        responses.insert("input_tokens".into(), json!(33));
        assert_eq!(input_tokens(&responses, Api::Responses), Some(33));

        let mut gemini = serde_json::Map::new();
        gemini.insert("promptTokenCount".into(), json!(18));
        assert_eq!(input_tokens(&gemini, Api::Gemini), Some(18));
    }

    #[test]
    fn usage_reader_merges_stream_events() {
        let mut reader = UsageReader::new(Api::Messages);
        reader
            .accept(&json!({
                "type":"message_start",
                "message":{"model":"claude-x","usage":{"input_tokens":12,"cache_read_input_tokens":3}}
            }))
            .unwrap();
        assert_eq!(reader.tokens(), Some(15));
        assert_eq!(reader.response_model.as_deref(), Some("claude-x"));
        reader
            .accept(&json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}))
            .unwrap();
        assert_eq!(reader.tokens(), Some(15));
        reader.accept(&json!({"type":"message_stop"})).unwrap();
        assert!(reader.terminal);
        assert_eq!(reader.result().unwrap().input_tokens, 15);
    }

    #[test]
    fn usage_reader_reports_missing_usage() {
        let mut reader = UsageReader::new(Api::ChatCompletions);
        reader.accept(&json!({"choices":[{"message":{"content":"OK"}}]})).unwrap();
        assert_eq!(reader.result().unwrap_err().code, "no_usage");
    }

    #[tokio::test]
    async fn probe_runs_against_simulated_usage_responses() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::StatusCode;
        use axum::response::Response;
        use axum::routing::post;

        let bank = tokenizer::bank().unwrap();
        let prefix = bank.wrapper.prefix.clone();
        let suffix = bank.wrapper.suffix.clone();
        let probes: Vec<(String, i64)> = bank
            .probes
            .iter()
            .map(|probe| {
                (
                    format!("{prefix}{}{suffix}", probe.text),
                    bank.classes[0]
                        .counts
                        .get(bank.probes.iter().position(|p| p.id == probe.id).unwrap_or(0))
                        .copied()
                        .unwrap_or(0),
                )
            })
            .collect();
        let baseline = format!("{prefix}{suffix}");
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |body: String| {
                let probes = probes.clone();
                let baseline = baseline.clone();
                async move {
                    let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let prompt = value["messages"][0]["content"].as_str().unwrap_or("");
                    let count = if prompt == baseline {
                        10u64
                    } else {
                        10 + probes
                            .iter()
                            .find(|(text, _)| text == prompt)
                            .map(|(_, count)| *count as u64)
                            .unwrap_or(0)
                    };
                    let frame = json!({
                        "id": "chatcmpl-probe",
                        "model": "model-a",
                        "choices": [{"index": 0, "message": {"content": "OK"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": count, "completion_tokens": 1}
                    });
                    let sse = format!("data: {frame}\n\ndata: [DONE]\n\n");
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(sse))
                        .unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let mut config = RequestConfig::new(
            format!("http://{addr}/v1"),
            "sk-test",
            "model-a",
            Api::ChatCompletions,
        );
        config.stream = true;
        let (_tx, rx) = watch::channel(false);
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::new();
        let options = ProbeOptions {
            max_probes: 8,
            concurrency: 2,
            timeout_ms: 5_000,
        };
        let run = run_probe(&client, &config, &options, &rx, |_| {}).await;
        assert!(run.error.is_none(), "probe error: {:?}", run.error);
        assert!(run.observations.len() >= 4);
        assert!(run.observations.iter().any(|obs| obs.probe.is_none()));
        assert!(run.posterior.is_some());
        let verdict = run.verdict.as_ref().expect("verdict");
        assert_eq!(verdict.kind, "exact");
        assert_eq!(verdict.top.id, bank.classes[0].id);
        assert!(run.steps.iter().all(|step| step.state == "done"));
        server.abort();
    }
}
