//! Built-in `todowrite` tool: validate and format a session todo list.

use std::sync::Arc;

use serde_json::{Map, Value, json};

use super::{
    MAX_OUTPUT_BYTES, Tool, ToolContext, ToolError, ToolFuture, ToolMap, ToolOutput, truncate_utf8,
};

const DESCRIPTION: &str = "\
Create and update a todo list for the current session. The user sees it as your working plan.

Use it proactively when a task has 3 or more distinct steps, or when the user gives several tasks or asks for a todo list. Skip it for a single simple task or a purely conversational request. When in doubt, use it.

- Send the full list on every call; it replaces the previous one.
- Mark items `in_progress` when you start them and `completed` as soon as they're actually done.
- Only call it when the list changes.";

pub fn register(map: &mut ToolMap) {
    map.insert("todowrite".to_string(), Arc::new(TodoWriteTool));
}

struct TodoWriteTool;

impl Tool for TodoWriteTool {
    fn name(&self) -> &str {
        "todowrite"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "description": "The updated todo list",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {
                                "type": "string",
                                "description": "Optional stable identifier for the task"
                            },
                            "content": {
                                "type": "string",
                                "description": "Brief description of the task"
                            },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "completed", "cancelled"],
                                "description": "Current status of the task: pending, in_progress, completed, cancelled"
                            },
                            "priority": {
                                "type": "string",
                                "enum": ["high", "medium", "low"],
                                "description": "Optional task priority: high, medium, low"
                            }
                        },
                        "required": ["content", "status"]
                    }
                }
            },
            "required": ["todos"]
        })
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        let _ = ctx;
        Box::pin(async move { run_todo(&input) })
    }
}

fn run_todo(input: &Value) -> Result<ToolOutput, ToolError> {
    let raw_todos = match input.get("todos") {
        Some(Value::Array(items)) => items,
        Some(_) => return Err(ToolError::new("Argument \"todos\" must be an array")),
        None => return Err(ToolError::new("Missing required argument: todos")),
    };
    if raw_todos.is_empty() {
        return Err(ToolError::new("Argument \"todos\" must not be empty"));
    }

    let total = raw_todos.len();
    let mut completed = 0usize;
    let mut normalized: Vec<Value> = Vec::with_capacity(total);
    let mut lines: Vec<String> = Vec::with_capacity(total);

    for (index, item) in raw_todos.iter().enumerate() {
        let Some(object) = item.as_object() else {
            return Err(ToolError::new(format!(
                "Invalid todo at index {index}: expected an object"
            )));
        };
        let content = match object.get("content") {
            Some(Value::String(value)) if !value.trim().is_empty() => value.clone(),
            Some(Value::String(_)) => {
                return Err(ToolError::new(format!(
                    "Invalid todo at index {index}: content must not be empty"
                )));
            }
            Some(_) => {
                return Err(ToolError::new(format!(
                    "Invalid todo at index {index}: content must be a string"
                )));
            }
            None => {
                return Err(ToolError::new(format!(
                    "Invalid todo at index {index}: missing required field \"content\""
                )));
            }
        };
        let status_raw = match object.get("status") {
            Some(Value::String(value)) => value.as_str(),
            Some(_) => {
                return Err(ToolError::new(format!(
                    "Invalid todo at index {index}: status must be a string"
                )));
            }
            None => {
                return Err(ToolError::new(format!(
                    "Invalid todo at index {index}: missing required field \"status\""
                )));
            }
        };
        let status = match status_raw {
            "pending" => "pending",
            "in_progress" | "in-progress" => "in_progress",
            "completed" => "completed",
            "cancelled" => "cancelled",
            other => {
                return Err(ToolError::new(format!(
                    "Invalid todo at index {index}: unknown status \"{other}\". Expected one of: pending, in_progress, completed, cancelled"
                )));
            }
        };
        let priority = match object.get("priority") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) => match value.as_str() {
                "high" => Some("high"),
                "medium" => Some("medium"),
                "low" => Some("low"),
                other => {
                    return Err(ToolError::new(format!(
                        "Invalid todo at index {index}: unknown priority \"{other}\". Expected one of: high, medium, low"
                    )));
                }
            },
            Some(_) => {
                return Err(ToolError::new(format!(
                    "Invalid todo at index {index}: priority must be a string"
                )));
            }
        };
        let id = match object.get("id") {
            None | Some(Value::Null) => index.to_string(),
            Some(Value::String(value)) if !value.trim().is_empty() => value.clone(),
            Some(Value::String(_)) => {
                return Err(ToolError::new(format!(
                    "Invalid todo at index {index}: id must not be empty"
                )));
            }
            Some(_) => {
                return Err(ToolError::new(format!(
                    "Invalid todo at index {index}: id must be a string"
                )));
            }
        };

        if status == "completed" {
            completed += 1;
        }
        let marker = match status {
            "pending" => "[ ]",
            "in_progress" => "[~]",
            "completed" => "[x]",
            _ => "[-]",
        };
        let line = match priority {
            Some(priority) => format!("[{priority}] {marker} {content}"),
            None => format!("{marker} {content}"),
        };
        lines.push(line);

        let mut entry = Map::new();
        entry.insert("id".to_string(), Value::String(id));
        entry.insert("content".to_string(), Value::String(content));
        entry.insert("status".to_string(), Value::String(status.to_string()));
        if let Some(priority) = priority {
            entry.insert("priority".to_string(), Value::String(priority.to_string()));
        }
        normalized.push(Value::Object(entry));
    }

    let mut text = format!("Todos ({completed}/{total}):");
    for line in lines {
        text.push('\n');
        text.push_str(&line);
    }
    let content = truncate_utf8(&text, MAX_OUTPUT_BYTES);
    Ok(ToolOutput::text(content).with_metadata(json!({ "todos": Value::Array(normalized) })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> ToolContext {
        ToolContext {
            session_id: "ses_test".to_string(),
            agent: "test".to_string(),
            message_id: "msg_test".to_string(),
            call_id: "call_test".to_string(),
            directory: std::path::PathBuf::from("."),
            environment: Vec::new(),
            snapshot: None,
        }
    }

    fn registry() -> ToolMap {
        let mut map = ToolMap::new();
        register(&mut map);
        map
    }

    fn tool(map: &ToolMap) -> Arc<dyn Tool> {
        map.get("todowrite").expect("tool registered").clone()
    }

    #[tokio::test]
    async fn todowrite_formats_and_normalizes() {
        let map = registry();
        let ctx = context();
        let output = tool(&map)
            .execute(
                json!({
                    "todos": [
                        { "content": "first", "status": "pending", "priority": "low" },
                        { "id": "custom", "content": "second", "status": "in-progress", "priority": "high" },
                        { "content": "third", "status": "completed" },
                        { "content": "fourth", "status": "cancelled", "priority": "medium" }
                    ]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            output.content,
            "Todos (1/4):\n[low] [ ] first\n[high] [~] second\n[x] third\n[medium] [-] fourth"
        );
        let metadata = output.metadata.unwrap();
        let todos = metadata["todos"].as_array().unwrap();
        assert_eq!(todos.len(), 4);
        assert_eq!(todos[0]["id"], "0");
        assert_eq!(todos[0]["content"], "first");
        assert_eq!(todos[0]["status"], "pending");
        assert_eq!(todos[0]["priority"], "low");
        assert_eq!(todos[1]["id"], "custom");
        assert_eq!(todos[1]["status"], "in_progress");
        assert_eq!(todos[2]["id"], "2");
        assert_eq!(todos[2]["status"], "completed");
        assert!(todos[2].get("priority").is_none());
        assert_eq!(todos[3]["status"], "cancelled");
    }

    #[tokio::test]
    async fn todowrite_rejects_invalid_input() {
        let map = registry();
        let ctx = context();

        assert!(tool(&map).execute(json!({}), &ctx).await.is_err());
        assert!(
            tool(&map)
                .execute(json!({"todos": "nope"}), &ctx)
                .await
                .is_err()
        );
        assert!(
            tool(&map)
                .execute(json!({"todos": []}), &ctx)
                .await
                .is_err()
        );
        assert!(
            tool(&map)
                .execute(
                    json!({"todos": [{"content": "  ", "status": "pending"}]}),
                    &ctx
                )
                .await
                .is_err()
        );
        assert!(
            tool(&map)
                .execute(
                    json!({"todos": [{"content": "x", "status": "bogus"}]}),
                    &ctx
                )
                .await
                .is_err()
        );
        assert!(
            tool(&map)
                .execute(
                    json!({"todos": [{"content": "x", "status": "pending", "priority": "urgent"}]}),
                    &ctx
                )
                .await
                .is_err()
        );
        assert!(
            tool(&map)
                .execute(json!({"todos": [{"content": "x"}]}), &ctx)
                .await
                .is_err()
        );
        assert!(
            tool(&map)
                .execute(json!({"todos": ["not an object"]}), &ctx)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn todowrite_preserves_order_and_bounds_output() {
        let map = registry();
        let ctx = context();
        let long = "x".repeat(MAX_OUTPUT_BYTES + 100);
        let output = tool(&map)
            .execute(
                json!({
                    "todos": [
                        { "content": "z-last", "status": "pending" },
                        { "content": "a-first", "status": "completed" }
                    ]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            output
                .content
                .starts_with("Todos (1/2):\n[ ] z-last\n[x] a-first")
        );
        let metadata = output.metadata.unwrap();
        assert_eq!(metadata["todos"][0]["content"], "z-last");
        assert_eq!(metadata["todos"][1]["content"], "a-first");

        let bounded = tool(&map)
            .execute(
                json!({"todos": [{"content": long, "status": "pending"}]}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(bounded.content.contains("bytes truncated"));
        assert!(bounded.content.len() < MAX_OUTPUT_BYTES + 200);
    }
}
