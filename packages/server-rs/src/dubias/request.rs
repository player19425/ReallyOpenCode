//! Request validation, endpoint resolution and request bodies for Dubias detection and tokenizer
//! probes. Adapted from lmfpd `request.rs` (MIT), without a blocking HTTP agent.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::dubias::{Api, Error};

const SERVICE_TIERS: [&str; 4] = ["flex", "default", "fast", "ultrafast"];
const SPEED_BETA: &str = "fast-mode-2026-02-01";
const GEMINI_METHODS: [&str; 2] = [":generateContent", ":streamGenerateContent"];
static GEMINI_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.*/models/)([^/]+):(generateContent|streamGenerateContent)$").unwrap()
});
static GEMINI_MODEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]*$").unwrap());

/// The HTTP request built for one prompt.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Request {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

/// Everything needed to build a request for one provider/model. Constructed from OpenCode's
/// provider/credential resolution, not from CLI flags only.
#[derive(Debug, Clone)]
pub struct RequestConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub api: Api,
    pub effort: String,
    pub service_tier: String,
    pub stream: bool,
    pub strict: bool,
    pub count: usize,
    pub parallel: usize,
    pub timeout_ms: u64,
    /// Extra headers from the provider/model config (`headers`), applied after protocol defaults.
    pub extra_headers: Vec<(String, String)>,
    /// Optional `x-opencode-session` header for OpenCode's inference endpoint.
    pub opencode_session: Option<String>,
}

impl RequestConfig {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
        api: Api,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            api,
            effort: String::new(),
            service_tier: "default".into(),
            stream: true,
            strict: false,
            count: 3,
            parallel: 3,
            timeout_ms: 120_000,
            extra_headers: Vec::new(),
            opencode_session: None,
        }
    }

    pub fn validate(&self) -> Result<(), Error> {
        let (base_url, api_key, model) = (
            self.base_url.trim(),
            self.api_key.trim(),
            self.model.trim(),
        );
        if base_url.is_empty() || api_key.is_empty() || model.is_empty() {
            return Err(Error::new("base_url, api_key, and model are required."));
        }
        if !SERVICE_TIERS.contains(&self.service_tier.as_str()) {
            return Err(Error::new(
                "service_tier must be flex, default, fast, or ultrafast.",
            ));
        }
        if !(1..=3).contains(&self.count) {
            return Err(Error::new("count must be an integer from 1 to 3."));
        }
        if !(1..=3).contains(&self.parallel) {
            return Err(Error::new("parallel must be an integer from 1 to 3."));
        }
        if self.timeout_ms > 2_147_483_647 {
            return Err(Error::new("timeout is too large."));
        }
        if self.strict && self.count != 3 {
            return Err(Error::new("strict requires count 3."));
        }
        self.endpoint()?;
        Ok(())
    }

    pub fn endpoint(&self) -> Result<String, Error> {
        let mut url = url::Url::parse(self.base_url.trim())
            .map_err(|_| Error::new("Base URL must be a valid HTTP or HTTPS URL."))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || (self.api != Api::Gemini && url.query().is_some_and(|q| !q.is_empty()))
            || url.fragment().is_some_and(|f| !f.is_empty())
        {
            return Err(Error::new(
                "Base URL must use HTTP or HTTPS without credentials, a query, or a fragment.",
            ));
        }
        let suffix = match self.api {
            Api::Responses => "/responses",
            Api::Messages => "/messages",
            Api::ChatCompletions => "/chat/completions",
            Api::Gemini => return self.gemini_endpoint(url),
        };
        let path = url.path().trim_end_matches('/').to_string();
        let names_endpoint = ["/responses", "/messages", "/chat/completions"]
            .iter()
            .any(|s| path.ends_with(s));
        if GEMINI_METHODS.iter().any(|method| path.ends_with(method))
            || (names_endpoint && !path.ends_with(suffix))
        {
            return Err(Error::new("The endpoint in base_url does not match --api."));
        }
        if !path.ends_with(suffix) {
            let base = if path.is_empty() { "/v1" } else { &path };
            url.set_path(&format!("{base}{suffix}"));
        } else {
            url.set_path(&path);
        }
        Ok(url.into())
    }

    fn gemini_endpoint(&self, mut url: url::Url) -> Result<String, Error> {
        let model = self.model.strip_prefix("models/").unwrap_or(&self.model);
        if !GEMINI_MODEL.is_match(model) {
            return Err(Error::new(
                "Use a Gemini model ID, optionally prefixed with models/.",
            ));
        }
        let path = url.path().trim_end_matches('/');
        let full = GEMINI_URL.captures(path);
        if url.query().is_some_and(|query| {
            !query.is_empty()
                && !(query == "alt=sse"
                    && full.as_ref().is_some_and(|m| &m[3] == "streamGenerateContent"))
        }) {
            return Err(Error::new(
                "Gemini streaming endpoints only accept the query ?alt=sse.",
            ));
        }
        let models = if let Some(full) = full {
            if &full[2] != model {
                return Err(Error::new(
                    "The Gemini endpoint model does not match the configured model.",
                ));
            }
            full[1].to_owned()
        } else {
            let other_methods = ["/responses", "/messages", "/chat/completions"];
            if GEMINI_METHODS
                .iter()
                .chain(&other_methods)
                .any(|s| path.ends_with(s))
            {
                return Err(Error::new("The endpoint does not match the Gemini API."));
            }
            let base = if path.is_empty() { "/v1beta" } else { path };
            if base.ends_with("/models") {
                format!("{base}/")
            } else {
                format!("{base}/models/")
            }
        };
        let method = if self.stream {
            ":streamGenerateContent"
        } else {
            ":generateContent"
        };
        url.set_path(&format!("{models}{model}{method}"));
        url.set_query(self.stream.then_some("alt=sse"));
        Ok(url.into())
    }

    fn gemini_body(&self, prompt: &str, effort: &str) -> Result<Value, Error> {
        let mut body = json!({ "contents": [{ "role": "user", "parts": [{ "text": prompt }] }] });
        let effort = effort.trim().to_ascii_lowercase();
        let thinking = match effort.as_str() {
            "" | "default" => None,
            "minimal" | "low" | "medium" | "high" | "xhigh" => {
                Some(json!({ "thinkingLevel": effort.to_ascii_uppercase() }))
            }
            "none" => Some(json!({ "thinkingBudget": 0 })),
            _ => {
                let budget = effort
                    .parse::<i32>()
                    .ok()
                    .filter(|_| {
                        effort == "-1" || effort.bytes().all(|b| b.is_ascii_digit())
                    })
                    .ok_or_else(|| {
                        Error::new(
                            "Use a Gemini thinking level (minimal, low, medium, high, xhigh) or a numeric thinking budget.",
                        )
                    })?;
                Some(json!({ "thinkingBudget": budget }))
            }
        };
        if let Some(thinking) = thinking {
            body["generationConfig"] = json!({ "thinkingConfig": thinking });
        }
        match self.service_tier.as_str() {
            "flex" => body["service_tier"] = json!("flex"),
            "fast" => body["service_tier"] = json!("priority"),
            "ultrafast" => {
                return Err(Error::new(
                    "Gemini API service tiers are default, flex, and priority (fast).",
                ));
            }
            _ => {}
        }
        Ok(body)
    }

    /// Builds the request. `probe` is true for tokenizer probe requests: no reasoning effort, and
    /// Messages asks for 16 output tokens (the API requires a limit).
    pub fn request(&self, prompt: &str, probe: bool) -> Result<Request, Error> {
        let url = self.endpoint()?;
        let mut headers = BTreeMap::new();
        headers.insert("Content-Type".into(), "application/json".into());
        let accept = if self.stream {
            "text/event-stream"
        } else {
            "application/json"
        };
        headers.insert("Accept".into(), accept.into());
        let effort_value = if probe { "" } else { self.effort.as_str() };
        let tier = (self.service_tier != "default").then_some(self.service_tier.as_str());
        let effort = (!effort_value.is_empty() && effort_value != "default").then_some(effort_value);
        let messages = json!([{ "role": "user", "content": prompt }]);
        let mut body = Map::new();
        body.insert("model".into(), json!(self.model));
        match self.api {
            Api::Gemini => {
                headers.insert("x-goog-api-key".into(), self.api_key.clone());
                let body = self.gemini_body(prompt, effort_value)?;
                return Ok(self.finish_request(url, headers, body));
            }
            Api::Messages => {
                headers.insert("x-api-key".into(), self.api_key.clone());
                headers.insert("anthropic-version".into(), "2023-06-01".into());
                body.insert("messages".into(), messages);
                body.insert(
                    "max_tokens".into(),
                    json!(if probe { 16 } else { 8192 }),
                );
                body.insert("stream".into(), json!(self.stream));
                if !probe {
                    if self.effort == "none" {
                        body.insert("thinking".into(), json!({ "type": "disabled" }));
                    } else if let Some(effort) = effort {
                        body.insert("thinking".into(), json!({ "type": "adaptive" }));
                        body.insert("output_config".into(), json!({ "effort": effort }));
                    }
                }
                if let Some(tier) = tier {
                    headers.insert("anthropic-beta".into(), SPEED_BETA.into());
                    body.insert("speed".into(), json!(tier));
                }
            }
            Api::Responses => {
                headers.insert("Authorization".into(), format!("Bearer {}", self.api_key));
                body.insert("input".into(), messages);
                body.insert("stream".into(), json!(self.stream));
                body.insert("store".into(), json!(false));
                if let Some(effort) = effort {
                    body.insert("reasoning".into(), json!({ "effort": effort }));
                }
                if let Some(tier) = tier {
                    body.insert("service_tier".into(), json!(tier));
                }
            }
            Api::ChatCompletions => {
                headers.insert("Authorization".into(), format!("Bearer {}", self.api_key));
                body.insert("messages".into(), messages);
                body.insert("stream".into(), json!(self.stream));
                if let Some(effort) = effort {
                    body.insert("reasoning_effort".into(), json!(effort));
                }
                if let Some(tier) = tier {
                    body.insert("service_tier".into(), json!(tier));
                }
                if self.stream {
                    body.insert(
                        "stream_options".into(),
                        json!({ "include_usage": true }),
                    );
                }
            }
        }
        Ok(self.finish_request(url, headers, Value::Object(body)))
    }

    fn finish_request(
        &self,
        url: String,
        mut headers: BTreeMap<String, String>,
        body: Value,
    ) -> Request {
        for (name, value) in &self.extra_headers {
            headers.insert(name.clone(), value.clone());
        }
        if let Some(session) = &self.opencode_session {
            headers.insert("x-opencode-session".into(), session.clone());
        }
        Request {
            url,
            headers,
            body,
        }
    }
}

/// Builds the request for one prompt, or the config error.
pub fn build_request(config: &RequestConfig, prompt: &str) -> Result<Request, Error> {
    config.validate()?;
    config.request(prompt, false)
}

/// Builds a tokenizer probe request (see `request(..., probe)`).
pub fn build_probe_request(config: &RequestConfig, prompt: &str) -> Result<Request, Error> {
    config.validate()?;
    config.request(prompt, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(api: Api) -> RequestConfig {
        let mut config = RequestConfig::new("https://api.example.com/v1", "sk-test", "my-model", api);
        config.stream = false;
        config
    }

    #[test]
    fn endpoint_and_headers_per_api() {
        let chat = build_request(&config(Api::ChatCompletions), "hi").unwrap();
        assert_eq!(chat.url, "https://api.example.com/v1/chat/completions");
        assert_eq!(chat.headers.get("Authorization").unwrap(), "Bearer sk-test");
        assert_eq!(chat.body["messages"][0]["content"], "hi");
        assert_eq!(chat.body["stream"], false);

        let responses = build_request(&config(Api::Responses), "hi").unwrap();
        assert_eq!(responses.url, "https://api.example.com/v1/responses");
        assert_eq!(responses.body["input"][0]["content"], "hi");
        assert_eq!(responses.body["store"], false);

        let anthropic = build_request(&config(Api::Messages), "hi").unwrap();
        assert_eq!(anthropic.url, "https://api.example.com/v1/messages");
        assert_eq!(anthropic.headers.get("x-api-key").unwrap(), "sk-test");
        assert_eq!(anthropic.headers.get("anthropic-version").unwrap(), "2023-06-01");
        assert_eq!(anthropic.body["max_tokens"], 8192);
        assert_eq!(anthropic.body["stream"], false);
    }

    #[test]
    fn probe_request_limits_messages_and_drops_effort() {
        let mut messages = config(Api::Messages);
        messages.effort = "high".into();
        let probe = build_probe_request(&messages, "probe").unwrap();
        assert_eq!(probe.body["max_tokens"], 16);
        assert!(probe.body.get("thinking").is_none());
        assert!(probe.body.get("output_config").is_none());

        let mut chat = config(Api::ChatCompletions);
        chat.effort = "high".into();
        let probe = build_probe_request(&chat, "probe").unwrap();
        assert!(probe.body.get("reasoning_effort").is_none());
    }

    #[test]
    fn rejects_mismatched_endpoint() {
        let mut chat = config(Api::ChatCompletions);
        chat.base_url = "https://api.example.com/v1/responses".into();
        assert!(build_request(&chat, "hi").is_err());
    }

    #[test]
    fn extra_headers_override_defaults() {
        let mut chat = config(Api::ChatCompletions);
        chat.extra_headers = vec![("X-Custom".into(), "1".into())];
        let request = build_request(&chat, "hi").unwrap();
        assert_eq!(request.headers.get("X-Custom").unwrap(), "1");
    }
}
