//! One live Dubias sample over async reqwest: SSE or JSON, completion checks, cancellation and
//! truncation. Request handling mirrors lmfpd `sample.rs` (MIT); transport, timers and cancellation
//! use tokio so the server never blocks and runs can be interrupted while streaming.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use regex::Regex;
use serde_json::Value;
use tokio::sync::watch;

use crate::dubias::analysis::join;
use crate::dubias::features::{minimum_numbers, parse_numbers};
use crate::dubias::request::RequestConfig;
use crate::dubias::{Api, Challenge, Error, Sample, SampleState};

const NULL: Value = Value::Null;
const FINISHED: [&str; 3] = ["stop", "end_turn", "completed"];
const REFUSED: &str = "The model refused the request.";
const MAX_ERROR_UNITS: usize = 500;

static ANSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("valid regex"));

fn get<'a>(value: &'a Value, key: &str) -> &'a Value {
    value.get(key).unwrap_or(&NULL)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

/// JavaScript truthiness.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// The output text of Responses `output` items.
fn response_text<'a>(output: impl IntoIterator<Item = &'a Value>) -> String {
    output
        .into_iter()
        .filter(|item| get(item, "type") == "message")
        .flat_map(|item| items(get(item, "content")))
        .filter(|part| get(part, "type") == "output_text")
        .map(|part| text(get(part, "text")))
        .collect()
}

fn upstream_error(data: &Value) -> Result<(), String> {
    let error = get(data, "error");
    if truthy(error) || get(data, "type") == "error" {
        let detail = [text(get(error, "message")), text(get(data, "message")), text(error)]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or("Request failed.");
        return Err(format!("Upstream error: {detail}"));
    }
    Ok(())
}

/// Removes the API key and terminal control sequences, and caps the length at 500 UTF-16 units.
pub(crate) fn clean_error(message: &str, key: &str) -> String {
    let message = if key.is_empty() {
        message.to_string()
    } else {
        message.replace(key, "[REDACTED]")
    };
    let mut units = 0;
    ANSI.replace_all(&message, "")
        .chars()
        .map(|c| {
            if matches!(c, '\x00'..='\x1f' | '\x7f'..='\u{9f}') {
                ' '
            } else {
                c
            }
        })
        .take_while(|c| {
            units += c.len_utf16();
            units <= MAX_ERROR_UNITS
        })
        .collect()
}

/// Position and length of the first SSE frame delimiter.
pub(crate) fn frame_end(buffer: &[u8]) -> Option<(usize, usize)> {
    (0..buffer.len()).find_map(|i| {
        let rest = &buffer[i..];
        if rest.starts_with(b"\r\n\r\n") {
            Some((i, 4))
        } else if rest.starts_with(b"\n\n") || rest.starts_with(b"\r\r") {
            Some((i, 2))
        } else {
            None
        }
    })
}

/// Parses and accumulates one sample. Pure: no I/O, so tests feed simulated SSE frames or JSON.
pub(crate) struct Accumulator {
    api: Api,
    strict: bool,
    sample: Sample,
    raw: String,
    finish: String,
    terminal: bool,
    truncated: bool,
    started: Instant,
}

impl Accumulator {
    pub(crate) fn new(api: Api, expected_count: u64, strict: bool) -> Self {
        Self {
            api,
            strict,
            sample: Sample {
                state: SampleState::Waiting,
                text: String::new(),
                raw_text: String::new(),
                count: 0,
                expected_count,
                first_byte_ms: None,
                response_model: None,
                response_id: None,
                error: None,
            },
            raw: String::new(),
            finish: String::new(),
            terminal: false,
            truncated: false,
            started: Instant::now(),
        }
    }

    pub(crate) fn first_byte(&mut self) {
        if self.sample.first_byte_ms.is_none() {
            self.sample.first_byte_ms = Some(self.started.elapsed().as_millis() as u64);
            self.sample.state = SampleState::Streaming;
        }
    }

    pub(crate) fn accept_text(&mut self, text: String, last: bool) {
        let expected = self.sample.expected_count;
        // A trailing digit can belong to an unfinished SSE token (for example, 3 -> 355).
        let numbers = parse_numbers(if last {
            &text
        } else {
            text.trim_end_matches(|c: char| c.is_ascii_digit())
        });
        self.sample.count = numbers.len() as u64;
        if !self.strict && self.sample.count >= expected {
            self.sample.text = join(&numbers[..expected as usize]);
            self.sample.count = expected;
            self.truncated = !last || numbers.len() as u64 > expected;
        } else {
            self.sample.text = text.clone();
        }
        self.sample.raw_text = text;
    }

    fn append_text(&mut self, part: &str) {
        self.raw.push_str(part);
        if !self.truncated {
            self.accept_text(self.raw.clone(), false);
        }
    }

    fn metadata(&mut self, data: &Value) {
        let (model_field, id_field) = if self.api == Api::Gemini {
            ("modelVersion", "responseId")
        } else {
            ("model", "id")
        };
        if let Some(model) = data.get(model_field).and_then(Value::as_str) {
            self.sample.response_model = Some(model.into());
        }
        if let Some(id) = data.get(id_field).and_then(Value::as_str) {
            self.sample.response_id = Some(id.into());
        }
    }

    fn gemini_text(&mut self, data: &Value) -> String {
        let candidates = items(get(data, "candidates"));
        let candidate = candidates
            .iter()
            .find(|c| get(c, "index").as_f64() == Some(0.0))
            .or_else(|| candidates.iter().find(|c| c.get("index").is_none()))
            .unwrap_or(&NULL);
        let blocked = text(get(get(data, "promptFeedback"), "blockReason"));
        let reason = if !blocked.is_empty() && blocked != "BLOCK_REASON_UNSPECIFIED" {
            "content_filter"
        } else {
            match text(get(candidate, "finishReason")) {
                "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII"
                | "MODEL_ARMOR" | "IMAGE_SAFETY" | "IMAGE_PROHIBITED_CONTENT"
                | "IMAGE_RECITATION" => "content_filter",
                "STOP" => "stop",
                "MAX_TOKENS" => "length",
                "FINISH_REASON_UNSPECIFIED" => "",
                reason => reason,
            }
        };
        if !reason.is_empty() {
            self.finish = reason.into();
            self.terminal = true;
        }
        items(get(get(candidate, "content"), "parts"))
            .iter()
            .filter(|part| get(part, "thought").as_bool() != Some(true))
            .map(|part| text(get(part, "text")))
            .collect()
    }

    fn check_refusal(&self) -> Result<(), String> {
        if self.finish == "refusal" || self.finish == "content_filter" {
            Err(REFUSED.into())
        } else {
            Ok(())
        }
    }

    fn finished(&self) -> bool {
        self.terminal && FINISHED.contains(&self.finish.as_str())
    }

    fn incomplete(&self) -> String {
        let finish = if self.finish.is_empty() {
            "missing finish status"
        } else {
            &self.finish
        };
        format!("The response did not complete ({finish}).")
    }

    /// Feeds one SSE frame (without the trailing blank line).
    pub(crate) fn event(&mut self, frame: &str) -> Result<(), String> {
        let payload = frame
            .split("\r\n")
            .flat_map(|line| line.split(['\r', '\n']))
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|line| line.strip_prefix(' ').unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        if payload.is_empty() {
            return Ok(());
        }
        if payload.trim() == "[DONE]" {
            self.terminal = true;
            return Ok(());
        }
        let data: Value = serde_json::from_str(&payload)
            .map_err(|_| "The SSE response contains invalid JSON.".to_string())?;
        let data = if data.is_object() { data } else { Value::Null };
        upstream_error(&data)?;
        self.metadata(&data);
        let kind = text(get(&data, "type"));
        match self.api {
            Api::ChatCompletions => {
                let choices = items(get(&data, "choices"));
                let choice = choices
                    .iter()
                    .find(|c| get(c, "index").as_f64() == Some(0.0))
                    .or(choices.first())
                    .unwrap_or(&NULL);
                let delta = get(choice, "delta");
                if truthy(get(delta, "refusal")) {
                    return Err(REFUSED.into());
                }
                if truthy(get(choice, "finish_reason")) {
                    self.finish = text(get(choice, "finish_reason")).into();
                }
                if let Some(content) = get(delta, "content").as_str() {
                    self.append_text(content);
                }
            }
            Api::Messages => {
                if kind == "message_start" {
                    self.metadata(get(&data, "message"));
                }
                if kind == "content_block_start"
                    && get(get(&data, "content_block"), "type") == "text"
                {
                    self.append_text(text(get(get(&data, "content_block"), "text")));
                }
                let delta = get(&data, "delta");
                if kind == "content_block_delta" && get(delta, "type") == "text_delta" {
                    self.append_text(text(get(delta, "text")));
                }
                if kind == "message_delta" {
                    let stop = text(get(delta, "stop_reason"));
                    if !stop.is_empty() {
                        self.finish = stop.into();
                    }
                }
                if kind == "message_stop" {
                    self.terminal = true;
                }
            }
            Api::Gemini => {
                let content = self.gemini_text(&data);
                if !content.is_empty() && self.finish != "content_filter" {
                    self.append_text(&content);
                }
            }
            Api::Responses => {
                let response = get(&data, "response");
                if kind == "response.created" || kind == "response.in_progress" {
                    self.metadata(response);
                }
                if kind == "response.output_text.delta" {
                    self.append_text(text(get(&data, "delta")));
                }
                if kind == "response.output_text.done" && self.sample.raw_text.is_empty() {
                    self.accept_text(text(get(&data, "text")).into(), true);
                }
                if kind == "response.output_item.done" && self.sample.raw_text.is_empty() {
                    self.accept_text(response_text([get(&data, "item")]), true);
                }
                if kind == "response.refusal.delta" {
                    return Err(REFUSED.into());
                }
                if kind == "response.completed" {
                    self.metadata(response);
                    self.terminal = true;
                    let status = text(get(response, "status"));
                    self.finish = if status.is_empty() {
                        "completed".into()
                    } else {
                        status.into()
                    };
                    let full = response_text(items(get(response, "output")));
                    if !full.is_empty() && !self.truncated {
                        self.accept_text(full, true);
                    }
                }
                if kind == "response.failed" || kind == "response.incomplete" {
                    let detail = [
                        text(get(get(response, "error"), "message")),
                        text(get(get(response, "incomplete_details"), "reason")),
                        kind,
                    ]
                    .into_iter()
                    .find(|s| !s.is_empty())
                    .unwrap_or("");
                    return Err(format!("Responses request did not complete: {detail}."));
                }
            }
        }
        self.check_refusal()
    }

    pub(crate) fn reading(&self) -> bool {
        !self.terminal && !self.truncated
    }

    /// Feeds a complete non-streaming JSON response.
    pub(crate) fn read_json(&mut self, body: &[u8]) -> Result<(), String> {
        let data: Value = serde_json::from_slice(body)
            .map_err(|_| "The server did not return valid JSON or SSE.".to_string())?;
        self.first_byte();
        let data = if data.is_object() { data } else { Value::Null };
        upstream_error(&data)?;
        self.metadata(&data);
        let text = match self.api {
            Api::Responses => {
                self.finish = text(get(&data, "status")).into();
                self.terminal = self.finish == "completed";
                response_text(items(get(&data, "output")))
            }
            Api::Messages => {
                self.finish = text(get(&data, "stop_reason")).into();
                self.terminal = true;
                items(get(&data, "content"))
                    .iter()
                    .filter(|part| get(part, "type") == "text")
                    .map(|part| text(get(part, "text")))
                    .collect()
            }
            Api::Gemini => self.gemini_text(&data),
            Api::ChatCompletions => {
                let choice = items(get(&data, "choices")).first().unwrap_or(&NULL);
                let message = get(choice, "message");
                if truthy(get(message, "refusal")) {
                    return Err(REFUSED.into());
                }
                self.finish = text(get(choice, "finish_reason")).into();
                self.terminal = true;
                text(get(message, "content")).into()
            }
        };
        self.check_refusal()?;
        if !self.finished() {
            return Err(self.incomplete());
        }
        self.accept_text(text, true);
        Ok(())
    }

    /// Feeds an SSE stream chunk; returns true while more body is needed.
    pub(crate) fn feed_chunk(&mut self, chunk: &[u8], buffer: &mut Vec<u8>) -> Result<(), String> {
        buffer.extend_from_slice(chunk);
        let mut start = 0;
        while self.reading() {
            let Some((at, length)) = frame_end(&buffer[start..]) else {
                break;
            };
            self.event(&String::from_utf8_lossy(&buffer[start..start + at]))?;
            start += at + length;
        }
        buffer.drain(..start);
        Ok(())
    }

    /// Feeds the end of an SSE stream.
    pub(crate) fn end_stream(&mut self, buffer: &[u8]) -> Result<(), String> {
        let rest = String::from_utf8_lossy(buffer);
        if !rest.trim().is_empty() {
            self.event(&rest)?;
        }
        Ok(())
    }

    /// Finalizes after the transport finished: returns the final state or an error.
    pub(crate) fn settle(&mut self) -> Result<SampleState, String> {
        if !self.truncated && !self.finished() {
            return Err(self.incomplete());
        }
        if !self.truncated {
            self.accept_text(self.sample.raw_text.clone(), true);
        }
        let minimum = minimum_numbers(self.sample.expected_count);
        if self.sample.count < minimum {
            return Err(format!(
                "Too few valid numbers: {}; need at least {minimum}.",
                self.sample.count
            ));
        }
        Ok(if self.truncated {
            SampleState::Truncated
        } else {
            SampleState::Complete
        })
    }

    pub(crate) fn finish(mut self, result: Result<SampleState, String>, key: &str) -> Sample {
        match result {
            Ok(state) => {
                self.sample.state = state;
                self.sample.error = None;
            }
            Err(message) => {
                self.sample.state = SampleState::Failed;
                self.sample.error = Some(clean_error(&message, key));
            }
        }
        self.sample
    }

    pub(crate) fn sample(&self) -> &Sample {
        &self.sample
    }

    #[cfg(test)]
    pub(crate) fn truncated(&self) -> bool {
        self.truncated
    }
}

#[derive(Debug)]
enum Failure {
    Timeout,
    Cancelled,
    Message(String),
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        Self::Message(message.into())
    }
}

fn cancelled(rx: &watch::Receiver<bool>) -> bool {
    *rx.borrow()
}

/// Sends one challenge and streams it with reqwest. `cancel` flips to true to abort; the partial
/// text received so far stays in the returned sample with a clear "cancelled" error.
pub async fn sample(
    client: &reqwest::Client,
    config: &RequestConfig,
    challenge: &Challenge,
    cancel: &mut watch::Receiver<bool>,
    mut on_update: impl FnMut(&Sample) + Send,
) -> Sample {
    let strict = config.strict;
    let api = config.api;
    let key = config.api_key.clone();
    let request = match config.request(&challenge.prompt, false) {
        Ok(request) => request,
        Err(error) => {
            let acc = Accumulator::new(api, challenge.expected_count, strict);
            let sample = acc.finish(Err(error.to_string()), &key);
            on_update(&sample);
            return sample;
        }
    };
    let mut acc = Accumulator::new(api, challenge.expected_count, strict);
    on_update(acc.sample());
    let timeout = Duration::from_millis(config.timeout_ms);
    let deadline = (!timeout.is_zero()).then(|| tokio::time::Instant::now() + timeout);
    let mut builder = client.post(&request.url);
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    let body = match serde_json::to_vec(&request.body) {
        Ok(body) => body,
        Err(error) => {
            let sample = acc.finish(Err(format!("cannot encode request: {error}")), &key);
            on_update(&sample);
            return sample;
        }
    };
    let mut result: Result<SampleState, Failure> = async {
        let send = builder.body(body).send();
        let response = match deadline {
            Some(deadline) => tokio::select! {
                biased;
                _ = cancel.changed() => return Err(Failure::Cancelled),
                result = tokio::time::timeout_at(deadline, send) => match result {
                    Ok(result) => result.map_err(|e| Failure::Message(e.to_string()))?,
                    Err(_) => return Err(Failure::Timeout),
                },
            },
            None => tokio::select! {
                biased;
                _ = cancel.changed() => return Err(Failure::Cancelled),
                result = send => result.map_err(|e| Failure::Message(e.to_string()))?,
            },
        };
        if cancelled(cancel) {
            return Err(Failure::Cancelled);
        }
        let status = response.status();
        if !status.is_success() {
            let body = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, response.bytes())
                    .await
                    .map_err(|_| Failure::Timeout)?
                    .map_err(|e| Failure::Message(e.to_string()))?,
                None => response
                    .bytes()
                    .await
                    .map_err(|e| Failure::Message(e.to_string()))?,
            };
            let body = String::from_utf8_lossy(&body);
            let detail = match serde_json::from_str::<Value>(&body) {
                Ok(data) => [
                    text(get(get(&data, "error"), "message")),
                    text(get(&data, "message")),
                ]
                .into_iter()
                .find(|s| !s.is_empty())
                .map_or_else(|| body.to_string(), str::to_string),
                Err(_) => body.to_string(),
            };
            let detail = if detail.is_empty() {
                status.canonical_reason().unwrap_or("").to_string()
            } else {
                detail
            };
            return Err(Failure::Message(format!(
                "HTTP {}: {detail}",
                status.as_u16()
            )));
        }
        let event_stream = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"));
        if !event_stream {
            let bytes = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, response.bytes())
                    .await
                    .map_err(|_| Failure::Timeout)?
                    .map_err(|e| Failure::Message(e.to_string()))?,
                None => response
                    .bytes()
                    .await
                    .map_err(|e| Failure::Message(e.to_string()))?,
            };
            acc.read_json(&bytes)?;
            return acc.settle().map_err(Failure::Message);
        }
        let mut stream = response.bytes_stream();
        let mut buffer: Vec<u8> = Vec::new();
        let mut first = true;
        let mut deadline_sleep = deadline.map(|deadline| Box::pin(tokio::time::sleep_until(deadline)));
        loop {
            if !acc.reading() {
                break;
            }
            let next = if let Some(sleep) = deadline_sleep.as_mut() {
                if first {
                    tokio::select! {
                        biased;
                        _ = cancel.changed() => return Err(Failure::Cancelled),
                        _ = sleep.as_mut() => return Err(Failure::Timeout),
                        next = stream.next() => next,
                    }
                } else {
                    tokio::select! {
                        biased;
                        _ = cancel.changed() => return Err(Failure::Cancelled),
                        next = stream.next() => next,
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    _ = cancel.changed() => return Err(Failure::Cancelled),
                    next = stream.next() => next,
                }
            };
            let Some(chunk) = next else { break };
            let chunk = chunk.map_err(|e| {
                if cancelled(cancel) {
                    Failure::Cancelled
                } else {
                    Failure::Message(e.to_string())
                }
            })?;
            if !chunk.is_empty() && first {
                first = false;
                deadline_sleep = None;
                acc.first_byte();
                on_update(acc.sample());
            }
            acc.feed_chunk(&chunk, &mut buffer)?;
            on_update(acc.sample());
        }
        if cancelled(cancel) {
            return Err(Failure::Cancelled);
        }
        acc.end_stream(&buffer)?;
        acc.settle().map_err(Failure::Message)
    }
    .await;
    if cancelled(cancel) && !matches!(result, Err(Failure::Cancelled)) {
        result = Err(Failure::Cancelled);
    }
    let final_sample = match result {
        Ok(state) => acc.finish(Ok(state), &key),
        Err(Failure::Timeout) => {
            let waiting = if config.stream {
                "the first SSE byte"
            } else {
                "the JSON response"
            };
            let seconds = config.timeout_ms as f64 / 1000.0;
            acc.finish(
                Err(format!("Timed out after {seconds}s waiting for {waiting}.")),
                &key,
            )
        }
        Err(Failure::Cancelled) => {
            // Preserve what arrived so far; the engine records the cancellation.
            let mut sample = acc.finish(Err("Request cancelled.".into()), &key);
            sample.state = SampleState::Failed;
            sample.error = Some("Request cancelled.".into());
            sample
        }
        Err(Failure::Message(message)) => acc.finish(Err(message), &key),
    };
    on_update(&final_sample);
    final_sample
}

/// Convenience used by tests and offline callers: builds a request config error as a failed sample.
pub fn failed_sample(challenge: &Challenge, message: &str) -> Sample {
    Sample {
        state: SampleState::Failed,
        text: String::new(),
        raw_text: String::new(),
        count: 0,
        expected_count: challenge.expected_count,
        first_byte_ms: None,
        response_model: None,
        response_id: None,
        error: Some(message.to_string()),
    }
}

pub fn error_for(challenge: &Challenge, error: Error) -> Sample {
    failed_sample(challenge, &error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn numbers(start: u32, count: u32) -> String {
        (0..count)
            .map(|i| (start + i * 7).rem_euclid(355) + 1)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn chat_chunk(content: &str, finish: Option<&str>) -> String {
        let mut choice = json!({"index":0,"delta":{"content":content}});
        if let Some(finish) = finish {
            choice["finish_reason"] = json!(finish);
        }
        format!(
            "data: {}\n\n",
            json!({"id":"chatcmpl-1","model":"gpt-test","choices":[choice]})
        )
    }

    #[test]
    fn chat_sse_accumulates_and_truncates_to_expected_count() {
        let mut acc = Accumulator::new(Api::ChatCompletions, 100, false);
        let text = numbers(1, 120);
        // Split the content across frames as a stream would.
        let (a, b) = text.split_at(text.len() / 2);
        acc.event(chat_chunk(a, None).trim_end()).unwrap();
        acc.event(chat_chunk(b, Some("stop")).trim_end()).unwrap();
        let state = acc.settle().unwrap();
        assert_eq!(state, SampleState::Truncated);
        assert_eq!(acc.sample().count, 100);
        assert_eq!(acc.sample().response_model.as_deref(), Some("gpt-test"));
        assert_eq!(parse_numbers(&acc.sample().text).len(), 100);
    }

    #[test]
    fn strict_mode_keeps_extra_numbers_but_scores_first_expected() {
        let mut acc = Accumulator::new(Api::ChatCompletions, 100, true);
        let text = numbers(1, 120);
        acc.event(chat_chunk(&text, Some("stop")).trim_end()).unwrap();
        acc.event("data: [DONE]").unwrap();
        let state = acc.settle().unwrap();
        assert_eq!(state, SampleState::Complete);
        assert_eq!(acc.sample().count, 120);
        assert!(!acc.truncated());
    }

    #[test]
    fn responses_json_is_parsed_and_checked() {
        let mut acc = Accumulator::new(Api::Responses, 100, false);
        let text = numbers(3, 110);
        let body = serde_json::to_vec(&json!({
            "id": "resp_1",
            "model": "gpt-test",
            "status": "completed",
            "output": [{"type":"message","content":[{"type":"output_text","text":text}]}]
        }))
        .unwrap();
        acc.read_json(&body).unwrap();
        assert!(matches!(acc.settle(), Ok(SampleState::Complete | SampleState::Truncated)));
        assert_eq!(acc.sample().response_id.as_deref(), Some("resp_1"));
        assert!(acc.sample().count >= 100);
    }

    #[test]
    fn anthropic_sse_is_parsed() {
        let mut acc = Accumulator::new(Api::Messages, 100, false);
        let text = numbers(5, 105);
        let frames = [
            json!({"type":"message_start","message":{"id":"msg_1","model":"claude-test"}}),
            json!({"type":"content_block_start","content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","delta":{"type":"text_delta","text":text}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            json!({"type":"message_stop"}),
        ];
        for frame in frames {
            acc.event(&format!("data: {frame}")).unwrap();
        }
        assert_eq!(acc.settle().unwrap(), SampleState::Truncated);
        assert_eq!(acc.sample().response_model.as_deref(), Some("claude-test"));
    }

    #[test]
    fn refusal_and_too_few_numbers_fail() {
        let mut acc = Accumulator::new(Api::ChatCompletions, 100, false);
        let frame = format!(
            "data: {}",
            json!({"choices":[{"index":0,"delta":{"content":"1, 2, 3"},"finish_reason":"stop"}]})
        );
        acc.event(&frame).unwrap();
        acc.event("data: [DONE]").unwrap();
        let error = acc.settle().unwrap_err();
        assert!(error.contains("Too few valid numbers"));
    }

    #[test]
    fn redacts_api_key_from_errors() {
        let cleaned = clean_error("bad key sk-secret-123\nfrom upstream", "sk-secret-123");
        assert!(!cleaned.contains("sk-secret-123"));
        assert!(cleaned.contains("[REDACTED]"));
    }
}
