//! `context`: lets the agent inspect its own invocation context.

use std::sync::Arc;

use serde_json::{Value, json};

use super::{Tool, ToolContext, ToolError, ToolFuture, ToolMap, ToolOutput};

pub fn register(map: &mut ToolMap) {
    map.insert("context".to_string(), Arc::new(ContextTool));
}

struct ContextTool;

impl Tool for ContextTool {
    fn name(&self) -> &str {
        "context"
    }

    fn description(&self) -> &str {
        "Read the current agent context: session identity, active model and limits, estimated context usage, available tools, and where tool calls execute (server or PC worker)."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "include": {
                    "type": "array",
                    "items": {
                        "type": "string",
                        "enum": ["session", "model", "context", "tools", "execution"],
                    },
                    "description": "Optional sections to return. Omit for all sections.",
                },
            },
            "additionalProperties": false,
        })
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            let snapshot = ctx
                .snapshot
                .clone()
                .ok_or_else(|| ToolError::new("Session context is unavailable for this tool call"))?;
            let sections: Vec<&str> = input
                .get("include")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let out = if sections.is_empty() {
                snapshot
            } else {
                let mut selected = serde_json::Map::new();
                for section in sections {
                    if let Some(value) = snapshot.get(section) {
                        selected.insert(section.to_string(), value.clone());
                    }
                }
                Value::Object(selected)
            };
            let text = serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string());
            Ok(ToolOutput::text(text))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn context() -> ToolContext {
        ToolContext {
            session_id: "ses_ctx".into(),
            agent: "build".into(),
            message_id: "msg_1".into(),
            call_id: "call_1".into(),
            directory: PathBuf::from("/work"),
            environment: Vec::new(),
            snapshot: Some(json!({
                "session": { "id": "ses_ctx" },
                "context": { "estimatedTokens": 1200, "limit": 200000 },
                "execution": { "default": "server" },
            })),
        }
    }

    #[tokio::test]
    async fn returns_the_snapshot_and_honors_include() {
        let tool = ContextTool;
        let all = tool.execute(json!({}), &context()).await.unwrap().content;
        assert!(all.contains("\"estimatedTokens\": 1200"));
        let selected = tool
            .execute(json!({ "include": ["context"] }), &context())
            .await
            .unwrap()
            .content;
        assert!(selected.contains("estimatedTokens"));
        assert!(!selected.contains("ses_ctx"));
    }

    #[tokio::test]
    async fn reports_when_no_snapshot_was_supplied() {
        let mut ctx = context();
        ctx.snapshot = None;
        let error = ContextTool.execute(json!({}), &ctx).await.unwrap_err();
        assert!(error.message.contains("unavailable"));
    }
}
