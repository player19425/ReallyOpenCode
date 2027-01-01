//! Pure compaction helpers: context estimation, message planning, and transcript flattening.
//!
//! These helpers operate on stored wire messages (`serde_json::Value`) and have no I/O so they can
//! be unit tested independently from the session runner.

use opencode_ai::Model;
use serde_json::Value;

/// Default number of recent messages kept verbatim beside a summary.
pub(crate) const DEFAULT_KEEP_RECENT: usize = 4;

/// Maximum characters rendered into a summary transcript.
const SUMMARY_MAX_CHARS: usize = 40_000;

/// Maximum characters kept for one tool result rendered into a summary transcript.
const TOOL_RESULT_MAX_CHARS: usize = 1_000;

/// Automatic compaction thresholds: trigger only when the history is clearly large.
const AUTO_MIN_MESSAGES: usize = 8;

/// Rough token estimate for a stored message list: a quarter of the JSON text plus per-message
/// overhead.
pub(crate) fn estimate_context_tokens(messages: &[Value]) -> usize {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            // Count Unicode scalar values without materializing the serialized JSON.
            self.0 += buf.iter().filter(|byte| (**byte & 0xC0) != 0x80).count();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut chars = 0usize;
    for message in messages {
        let mut counter = Counter(0);
        if serde_json::to_writer(&mut counter, message).is_ok() {
            chars += counter.0;
        } else {
            chars += message.to_string().chars().count();
        }
    }
    chars / 4 + messages.len() * 8
}

/// Result of splitting stored messages into older messages to summarize and a recent tail.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CompactionPlan {
    /// Older messages that the summary covers.
    pub(crate) summarize: Vec<Value>,
    /// Recent messages kept beside the summary.
    pub(crate) keep: Vec<Value>,
    /// Flattened transcript of `summarize`, or `None` when there is nothing older to summarize.
    pub(crate) summary: Option<String>,
}

/// Split `messages` into a summary tail and the most recent `keep_recent` messages.
pub(crate) fn plan_compaction(messages: &[Value], keep_recent: usize) -> CompactionPlan {
    let mut boundary = messages.len().saturating_sub(keep_recent);
    // Do not start the kept tail with an orphaned tool result: move the boundary back over it.
    while boundary > 0 && starts_with_tool_result(messages.get(boundary)) {
        boundary -= 1;
    }
    let summarize = messages[..boundary].to_vec();
    let keep = messages[boundary..].to_vec();
    let summary = if summarize.is_empty() {
        None
    } else {
        let text = flatten_messages_for_summary(&summarize);
        if text.trim().is_empty() {
            None
        } else {
            Some(text)
        }
    };
    CompactionPlan {
        summarize,
        keep,
        summary,
    }
}

/// Render user text, assistant text, and tool results compactly for a summarization prompt.
pub(crate) fn flatten_messages_for_summary(messages: &[Value]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for message in messages {
        let kind = message.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "user" | "synthetic" => {
                let text = message
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !text.is_empty() {
                    let label = if kind == "user" { "User" } else { "Context" };
                    parts.push(format!("{label}: {text}"));
                }
            }
            "assistant" => flatten_assistant(message, &mut parts),
            _ => {}
        }
    }
    truncate_chars(&parts.join("\n\n"), SUMMARY_MAX_CHARS)
}

/// Build the user prompt that asks the model for a structured conversation summary.
pub(crate) fn build_summary_prompt(transcript: &str) -> String {
    format!(
        "You summarize a coding-assistant conversation so another agent can continue the work.\n\
Preserve the user's goals and requirements, decisions made, files changed, current progress, and pending tasks.\n\
Return only a concise structured Markdown summary using these sections (write \"(none)\" when empty):\n\
## Objective\n## Requirements\n## Decisions\n## Work State\n## Next Move\n## Relevant Files\n## Important Context\n\
Preserve exact file paths, symbols, commands, error strings, and identifiers. Do not call tools. Do not continue the task. Do not mention the summary process.\n\n\
<conversation-transcript>\n{transcript}\n</conversation-transcript>"
    )
}

/// Whether automatic compaction should run before the next step.
///
/// Conservative on purpose: requires a known context limit, at least [`AUTO_MIN_MESSAGES`] stored
/// messages, and either a large estimated prompt or a large last measured input usage. `usage_share` is the fraction
/// of the model context (0.40–0.98) that triggers automatic compaction; the estimate threshold stays 5 points below it.
pub(crate) fn should_auto_compact_with(
    messages: &[Value],
    model: &Model,
    last_usage_input: Option<f64>,
    usage_share: f64,
) -> bool {
    if messages.len() < AUTO_MIN_MESSAGES {
        return false;
    }
    if messages.last().is_some_and(|message| {
        message.get("type").and_then(Value::as_str) == Some("compaction")
            && message.get("status").and_then(Value::as_str) == Some("completed")
    }) {
        return false;
    }
    let Some(limit) = model
        .limits()
        .and_then(|limits| limits.context)
        .filter(|limit| *limit > 0)
    else {
        return false;
    };
    let limit = limit as f64;
    let usage_share = usage_share.clamp(0.40, 0.98);
    let estimate_share = (usage_share - 0.05).max(0.10).min(usage_share);
    if last_usage_input
        .filter(|usage| usage.is_finite() && *usage > 0.0)
        .is_some_and(|usage| usage > limit * usage_share)
    {
        return true;
    }
    estimate_context_tokens(messages) as f64 > limit * estimate_share
}

fn starts_with_tool_result(message: Option<&Value>) -> bool {
    let Some(message) = message else {
        return false;
    };
    let kind = message
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| message.get("role").and_then(Value::as_str))
        .unwrap_or("");
    kind == "tool"
}

fn flatten_assistant(message: &Value, parts: &mut Vec<String>) {
    let Some(content) = message.get("content").and_then(Value::as_array) else {
        return;
    };
    let mut texts: Vec<&str> = Vec::new();
    for item in content {
        match item.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                {
                    texts.push(text.trim());
                }
            }
            Some("tool") => flatten_tool(item, parts),
            _ => {}
        }
    }
    if !texts.is_empty() {
        parts.push(format!("Assistant: {}", texts.join("\n")));
    }
}

fn flatten_tool(item: &Value, parts: &mut Vec<String>) {
    let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
    let Some(state) = item.get("state") else {
        return;
    };
    match state.get("status").and_then(Value::as_str) {
        Some("completed") => {
            let output = tool_result_text(state);
            if !output.is_empty() {
                parts.push(format!(
                    "Tool {name} result: {}",
                    truncate_chars(&output, TOOL_RESULT_MAX_CHARS)
                ));
            }
        }
        Some("error") => {
            let error = state
                .pointer("/error/message")
                .and_then(Value::as_str)
                .or_else(|| state.get("error").and_then(Value::as_str))
                .unwrap_or("Tool failed");
            parts.push(format!(
                "Tool {name} error: {}",
                truncate_chars(error.trim(), TOOL_RESULT_MAX_CHARS)
            ));
        }
        _ => {}
    }
}

fn tool_result_text(state: &Value) -> String {
    let Some(items) = state.get("content").and_then(Value::as_array) else {
        return String::new();
    };
    items
        .iter()
        .filter_map(|item| match item.get("type").and_then(Value::as_str) {
            Some("text") => item.get("text").and_then(Value::as_str),
            _ => None,
        })
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn truncate_chars(text: &str, max: usize) -> String {
    const SUFFIX: &str = "\n...[truncated]";
    let take = max.saturating_sub(SUFFIX.chars().count());
    let mut count = 0usize;
    let mut cut_at = None;
    let mut take_at = None;
    for (index, _) in text.char_indices() {
        if count == max {
            cut_at = Some(index);
            break;
        }
        if count == take {
            take_at = Some(index);
        }
        count += 1;
    }
    if cut_at.is_none() {
        return text.to_string();
    }
    let end = take_at.unwrap_or(text.len());
    let mut out = String::with_capacity(end + SUFFIX.len());
    out.push_str(&text[..end]);
    out.push_str(SUFFIX);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn conversation(count: usize) -> Vec<Value> {
        (0..count)
            .map(|index| {
                json!({
                    "id": format!("u{index}"),
                    "type": "user",
                    "text": format!("message {index}"),
                    "time": { "created": index as f64 },
                })
            })
            .collect()
    }

    #[test]
    fn estimate_scales_with_content_and_message_count() {
        let small = vec![json!({ "id": "u1", "type": "user", "text": "hi" })];
        let large = vec![json!({ "id": "u1", "type": "user", "text": "x".repeat(4000) })];
        assert!(estimate_context_tokens(&large) > estimate_context_tokens(&small));
        assert!(estimate_context_tokens(&small) >= 8);
        let empty: Vec<Value> = Vec::new();
        assert_eq!(estimate_context_tokens(&empty), 0);
    }

    #[test]
    fn plan_splits_older_and_recent_messages() {
        let messages = conversation(7);
        let plan = plan_compaction(&messages, DEFAULT_KEEP_RECENT);
        assert_eq!(plan.summarize.len(), 3);
        assert_eq!(plan.keep.len(), 4);
        assert_eq!(plan.keep[0]["id"], json!("u3"));
        assert_eq!(plan.keep[3]["id"], json!("u6"));
        let summary = plan.summary.expect("older transcript");
        assert!(summary.contains("User: message 0"));
        assert!(summary.contains("User: message 2"));
        assert!(!summary.contains("message 3"));
    }

    #[test]
    fn plan_with_nothing_older_has_no_summary() {
        let messages = conversation(2);
        let plan = plan_compaction(&messages, DEFAULT_KEEP_RECENT);
        assert!(plan.summarize.is_empty());
        assert_eq!(plan.keep.len(), 2);
        assert!(plan.summary.is_none());

        let zero = plan_compaction(&messages, 0);
        assert_eq!(zero.summarize.len(), 2);
        assert!(zero.keep.is_empty());
        assert!(zero.summary.is_some());
    }

    #[test]
    fn plan_never_orphans_a_tool_result() {
        let messages = vec![
            json!({ "id": "u1", "type": "user", "text": "one" }),
            json!({
                "id": "a1",
                "type": "assistant",
                "content": [{ "type": "text", "text": "calling" }]
            }),
            json!({ "id": "t1", "type": "tool", "text": "result" }),
            json!({ "id": "u2", "type": "user", "text": "two" }),
        ];
        // A keep of 2 would start at the tool result; move the boundary back to include its call.
        let plan = plan_compaction(&messages, 2);
        assert_eq!(plan.keep.len(), 3);
        assert_eq!(plan.keep[0]["id"], json!("a1"));
        assert_eq!(plan.summarize.len(), 1);
    }

    #[test]
    fn flatten_renders_user_assistant_and_tools_compactly() {
        let messages = vec![
            json!({ "id": "u1", "type": "user", "text": "fix the bug" }),
            json!({ "id": "s1", "type": "synthetic", "text": "background note" }),
            json!({
                "id": "a1",
                "type": "assistant",
                "content": [
                    { "type": "text", "text": "Looking at the file." },
                    { "type": "reasoning", "text": "hidden thoughts" },
                    { "type": "tool", "id": "call_1", "name": "read",
                      "state": { "status": "completed", "input": { "path": "a.rs" },
                                 "content": [{ "type": "text", "text": "fn main() {}" }] } },
                    { "type": "tool", "id": "call_2", "name": "bash",
                      "state": { "status": "error", "input": { "command": "false" },
                                 "error": { "message": "exit status 1" } } },
                    { "type": "tool", "id": "call_3", "name": "read",
                      "state": { "status": "running", "input": {} } }
                ]
            }),
            json!({ "id": "c1", "type": "compaction", "status": "completed", "summary": "old" }),
            json!({ "id": "x1", "type": "agent-switched", "agent": "plan" }),
        ];
        let text = flatten_messages_for_summary(&messages);
        assert!(text.contains("User: fix the bug"));
        assert!(text.contains("Context: background note"));
        assert!(text.contains("Assistant: Looking at the file."));
        assert!(text.contains("Tool read result: fn main() {}"));
        assert!(text.contains("Tool bash error: exit status 1"));
        assert!(!text.contains("hidden thoughts"));
        assert!(!text.contains("old"));
    }

    #[test]
    fn flatten_truncates_long_transcripts() {
        let messages = vec![json!({
            "id": "u1",
            "type": "user",
            "text": "x".repeat(SUMMARY_MAX_CHARS * 2)
        })];
        let text = flatten_messages_for_summary(&messages);
        assert!(text.chars().count() <= SUMMARY_MAX_CHARS);
        assert!(text.ends_with("\n...[truncated]"));
    }

    #[test]
    fn summary_prompt_includes_transcript() {
        let prompt = build_summary_prompt("User: hello");
        assert!(prompt.contains("User: hello"));
        assert!(prompt.contains("Do not call tools"));
    }
}
