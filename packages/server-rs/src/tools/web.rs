//! Built-in `webfetch` tool: fetch an HTTP(S) URL and return readable text.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use url::Url;

use super::{
    MAX_OUTPUT_BYTES, Tool, ToolContext, ToolError, ToolFuture, ToolMap, ToolOutput, truncate_utf8,
};

const DEFAULT_TIMEOUT_SECS: u64 = 30;
const MAX_TIMEOUT_SECS: u64 = 120;
const MAX_BODY_BYTES: usize = 5 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;

static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();

struct WebFetchTool;

#[derive(Clone, Copy)]
enum OutputFormat {
    Text,
    Markdown,
    Html,
}

pub fn register(map: &mut ToolMap) {
    map.insert("webfetch".to_string(), Arc::new(WebFetchTool));
}

impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "webfetch"
    }

    fn description(&self) -> &str {
        "Fetch content from an HTTP or HTTPS URL. HTML is converted to readable text by default; use `format` to request markdown/text or raw html."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "The HTTP or HTTPS URL to fetch"
                },
                "format": {
                    "type": "string",
                    "enum": ["text", "markdown", "html"],
                    "description": "Output format (default: text). Text and markdown strip HTML markup."
                },
                "timeout": {
                    "type": "number",
                    "description": "Optional timeout in seconds (default 30, capped at 120)"
                }
            },
            "required": ["url"]
        })
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        let _ = ctx;
        Box::pin(async move {
            let raw_url = match input.get("url") {
                Some(Value::String(url)) => url.clone(),
                _ => return Err(ToolError::new("missing required string field `url`")),
            };
            let url = validate_url(&raw_url)?;
            let format = parse_format(&input)?;
            let timeout_secs = parse_timeout(&input, DEFAULT_TIMEOUT_SECS, MAX_TIMEOUT_SECS);
            let timeout = Duration::from_secs(timeout_secs);
            let client = http_client()?;

            let fetched = match tokio::time::timeout(timeout, fetch(client, url, timeout)).await {
                Ok(Ok(fetched)) => fetched,
                Ok(Err(error)) => return Err(error),
                Err(_) => {
                    return Err(ToolError::new(format!(
                        "request timed out after {timeout_secs}s"
                    )));
                }
            };

            let body_text = String::from_utf8_lossy(&fetched.body).into_owned();
            if !fetched.status.is_success() {
                let preview: String = body_text.trim().chars().take(400).collect();
                return Err(ToolError::new(format!(
                    "request failed with status {}: {}",
                    fetched.status.as_u16(),
                    preview
                )));
            }

            if let Some(content_type) = &fetched.content_type {
                if is_binary_content_type(content_type) {
                    return Err(ToolError::new(format!(
                        "unsupported content type: {content_type}"
                    )));
                }
                if let Some(charset) = declared_charset(content_type) {
                    if !is_utf8_charset(&charset) {
                        return Err(ToolError::new(format!("unsupported charset: {charset}")));
                    }
                }
            }

            let rendered = match format {
                OutputFormat::Html => body_text,
                OutputFormat::Text | OutputFormat::Markdown => strip_html(&body_text),
            };
            let bounded = truncate_utf8(&rendered, MAX_OUTPUT_BYTES);
            let content = if bounded.trim().is_empty() {
                "(no content)".to_string()
            } else {
                bounded
            };

            let mut metadata = serde_json::Map::new();
            metadata.insert("url".to_string(), json!(fetched.final_url));
            metadata.insert("status".to_string(), json!(fetched.status.as_u16()));
            if let Some(content_type) = &fetched.content_type {
                metadata.insert("contentType".to_string(), json!(content_type));
            }
            metadata.insert("bytes".to_string(), json!(fetched.body.len()));

            Ok(ToolOutput::text(content).with_metadata(Value::Object(metadata)))
        })
    }
}

struct Fetched {
    final_url: String,
    status: reqwest::StatusCode,
    content_type: Option<String>,
    body: Vec<u8>,
}

fn http_client() -> Result<&'static reqwest::Client, ToolError> {
    let slot = CLIENT.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(10))
            .user_agent("opencode/1.0")
            .build()
            .map_err(|error| error.to_string())
    });
    match slot {
        Ok(client) => Ok(client),
        Err(message) => Err(ToolError::new(format!(
            "failed to create HTTP client: {message}"
        ))),
    }
}

async fn fetch(
    client: &reqwest::Client,
    url: Url,
    timeout: Duration,
) -> Result<Fetched, ToolError> {
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "text/html, text/plain, */*")
        .timeout(timeout)
        .send()
        .await
        .map_err(|error| ToolError::new(format!("request failed: {error}")))?;

    let final_url = response.url().to_string();
    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string());

    let limit = if status.is_success() {
        MAX_BODY_BYTES
    } else {
        MAX_ERROR_BODY_BYTES
    };
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk
            .map_err(|error| ToolError::new(format!("failed to read response body: {error}")))?;
        let remaining = limit.saturating_sub(body.len());
        if chunk.len() > remaining {
            body.extend_from_slice(&chunk[..remaining]);
            break;
        }
        body.extend_from_slice(&chunk);
        if body.len() >= limit {
            break;
        }
    }

    Ok(Fetched {
        final_url,
        status,
        content_type,
        body,
    })
}

fn validate_url(raw: &str) -> Result<Url, ToolError> {
    let url =
        Url::parse(raw.trim()).map_err(|error| ToolError::new(format!("invalid url: {error}")))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(ToolError::new(format!(
            "unsupported URL scheme `{}`; only http and https are supported",
            url.scheme()
        )));
    }
    if url.host_str().is_none() {
        return Err(ToolError::new("url must include a host"));
    }
    Ok(url)
}

fn parse_format(input: &Value) -> Result<OutputFormat, ToolError> {
    match input.get("format") {
        None | Some(Value::Null) => Ok(OutputFormat::Text),
        Some(Value::String(value)) => match value.trim().to_ascii_lowercase().as_str() {
            "text" => Ok(OutputFormat::Text),
            "markdown" => Ok(OutputFormat::Markdown),
            "html" => Ok(OutputFormat::Html),
            other => Err(ToolError::new(format!(
                "unsupported format `{other}`; expected text, markdown, or html"
            ))),
        },
        Some(_) => Err(ToolError::new("field `format` must be a string")),
    }
}

fn parse_timeout(input: &Value, default_secs: u64, max_secs: u64) -> u64 {
    match input.get("timeout").and_then(Value::as_f64) {
        Some(value) if value.is_finite() => {
            let rounded = value.round().clamp(1.0, max_secs as f64);
            rounded as u64
        }
        _ => default_secs,
    }
}

fn is_binary_content_type(content_type: &str) -> bool {
    let mime = match content_type.split(';').next() {
        Some(mime) => mime.trim().to_ascii_lowercase(),
        None => String::new(),
    };
    mime.starts_with("image/")
        || mime.starts_with("audio/")
        || mime.starts_with("video/")
        || mime.starts_with("font/")
        || matches!(
            mime.as_str(),
            "application/pdf"
                | "application/octet-stream"
                | "application/zip"
                | "application/gzip"
                | "application/x-tar"
        )
}

fn declared_charset(content_type: &str) -> Option<String> {
    for part in content_type.split(';').skip(1) {
        let part = part.trim();
        let lower = part.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("charset=") {
            let cleaned = value.trim_matches('"').trim();
            if !cleaned.is_empty() {
                return Some(cleaned.to_string());
            }
        }
    }
    None
}

fn is_utf8_charset(charset: &str) -> bool {
    matches!(
        charset.to_ascii_lowercase().as_str(),
        "utf-8" | "utf8" | "us-ascii" | "ascii"
    )
}

/// Strip scripts, styles, comments and tags, decode common entities, and collapse whitespace into readable lines.
fn strip_html(html: &str) -> String {
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if bytes[i..].starts_with(b"<!--") {
                i += 4;
                match find_bytes(&bytes[i..], b"-->") {
                    Some(offset) => i += offset + 3,
                    None => break,
                }
                continue;
            }
            if let Some(end) = skip_raw_element(bytes, i) {
                out.push('\n');
                i = end;
                continue;
            }
            i += 1;
            if i < bytes.len() && (bytes[i] == b'!' || bytes[i] == b'?') {
                match find_byte(&bytes[i..], b'>') {
                    Some(offset) => i += offset + 1,
                    None => break,
                }
                continue;
            }
            if i < bytes.len() && bytes[i] == b'/' {
                i += 1;
            }
            let name_start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b':')
            {
                i += 1;
            }
            let name = &html[name_start..i];
            let mut quote = 0u8;
            while i < bytes.len() {
                let byte = bytes[i];
                if quote != 0 {
                    if byte == quote {
                        quote = 0;
                    }
                } else if byte == b'"' || byte == b'\'' {
                    quote = byte;
                } else if byte == b'>' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            if is_block_tag(name) {
                out.push('\n');
            }
            continue;
        }
        match html[i..].chars().next() {
            Some(ch) => {
                out.push(ch);
                i += ch.len_utf8();
            }
            None => break,
        }
    }
    let decoded = decode_entities(&out);
    normalize_text_lines(&decoded)
}

fn skip_raw_element(bytes: &[u8], start: usize) -> Option<usize> {
    let mut j = start + 1;
    if j >= bytes.len() || bytes[j] == b'/' {
        return None;
    }
    let name_start = j;
    while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
        j += 1;
    }
    let name = &bytes[name_start..j];
    if !(name.eq_ignore_ascii_case(b"script") || name.eq_ignore_ascii_case(b"style")) {
        return None;
    }
    if j < bytes.len() {
        let next = bytes[j];
        if !(next == b'>' || next == b'/' || next.is_ascii_whitespace()) {
            return None;
        }
    }
    let mut k = j;
    while k + 1 < bytes.len() {
        if bytes[k] == b'<' && bytes[k + 1] == b'/' {
            let after = k + 2;
            let name_end = after + name.len();
            if name_end <= bytes.len() && bytes_eq_ignore_ascii_case(&bytes[after..name_end], name)
            {
                let mut end = name_end;
                while end < bytes.len() && bytes[end] != b'>' {
                    end += 1;
                }
                if end < bytes.len() {
                    end += 1;
                }
                return Some(end);
            }
        }
        k += 1;
    }
    Some(bytes.len())
}

fn bytes_eq_ignore_ascii_case(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    haystack.iter().position(|&byte| byte == needle)
}

fn is_block_tag(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "br"
            | "dd"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "li"
            | "main"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "title"
            | "tr"
            | "ul"
    )
}

fn decode_entities(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            let rest = &text[i + 1..];
            let window_len = rest.len().min(10);
            if let Some(offset) = find_byte(&rest.as_bytes()[..window_len], b';') {
                if let Some(decoded) = decode_entity(&rest[..offset]) {
                    out.push_str(&decoded);
                    i += 1 + offset + 1;
                    continue;
                }
            }
        }
        match text[i..].chars().next() {
            Some(ch) => {
                out.push(ch);
                i += ch.len_utf8();
            }
            None => break,
        }
    }
    out
}

fn decode_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => return Some("&".to_string()),
        "lt" => return Some("<".to_string()),
        "gt" => return Some(">".to_string()),
        "quot" => return Some("\"".to_string()),
        "apos" | "#39" => return Some("'".to_string()),
        "nbsp" => return Some(" ".to_string()),
        _ => {}
    }
    let code = if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        u32::from_str_radix(hex, 16).ok()?
    } else if let Some(decimal) = entity.strip_prefix('#') {
        decimal.parse::<u32>().ok()?
    } else {
        return None;
    };
    char::from_u32(code).map(|ch| ch.to_string())
}

fn normalize_text_lines(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            let last_is_content = match lines.last() {
                Some(last) => !last.is_empty(),
                None => false,
            };
            if last_is_content {
                lines.push(String::new());
            }
        } else {
            lines.push(collapsed);
        }
    }
    while matches!(lines.last(), Some(last) if last.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_context() -> ToolContext {
        ToolContext {
            session_id: "session-test".to_string(),
            agent: "build".to_string(),
            message_id: "message-test".to_string(),
            call_id: "call-test".to_string(),
            directory: std::env::temp_dir(),
            environment: Vec::new(),
            snapshot: None,
        }
    }

    #[tokio::test]
    async fn rejects_unsupported_scheme() {
        let ctx = test_context();
        let result = WebFetchTool
            .execute(json!({ "url": "ftp://example.com/file" }), &ctx)
            .await;
        match result {
            Err(error) => assert!(error.message.contains("scheme"), "{}", error.message),
            Ok(_) => panic!("expected ftp URL to be rejected"),
        }
    }

    #[tokio::test]
    async fn rejects_invalid_url() {
        let ctx = test_context();
        let result = WebFetchTool
            .execute(json!({ "url": "not a valid url" }), &ctx)
            .await;
        assert!(result.is_err());
    }

    #[test]
    fn strips_html_to_readable_text() {
        let html = "<html><head><title>Hi</title><style>body{color:red}</style></head><body><script>alert(1)</script><h1>Hello &amp; welcome</h1><p>First&nbsp;line</p><p>Second</p></body></html>";
        let text = strip_html(html);
        assert!(text.contains("Hello & welcome"), "{}", text);
        assert!(text.contains("First line"), "{}", text);
        assert!(!text.contains("alert"), "{}", text);
        assert!(!text.contains("color:red"), "{}", text);
    }
}
