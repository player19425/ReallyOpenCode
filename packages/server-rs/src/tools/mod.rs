//! Built-in tool registry.
//!
//! Every tool is a `Tool` value registered by name. The runner advertises the effective registrations to the model
//! as `opencode_ai::ToolDefinition`s and executes returned calls with [`ToolContext`].

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use serde_json::{Value, json};

pub mod context;
pub mod fs;
pub mod image;
pub(crate) mod messaging;
pub mod patch;
pub mod search;
pub mod shell;
pub mod subagent;
pub mod todo;
pub mod web;

/// Maximum model-facing bytes for one tool result. Tools bound their output as they produce it.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct ToolOutput {
    /// Model-facing content. Always non-empty after normalization.
    pub content: String,
    /// Compact JSON metadata for the UI (never sent to the model).
    pub metadata: Option<Value>,
}

impl ToolOutput {
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            metadata: None,
        }
    }

    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = Some(metadata);
        self
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct ToolError {
    pub message: String,
}

impl ToolError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Everything a tool may know about one call. Supplied by the runner; tools never look up sessions themselves.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub session_id: String,
    pub agent: String,
    pub message_id: String,
    pub call_id: String,
    pub directory: PathBuf,
    /// Client environment uploaded for the session (used by tools that spawn processes, such as `bash`).
    pub environment: Vec<(String, String)>,
    /// Read-only snapshot of the invocation's session, model, context window, tools, and execution routes.
    pub snapshot: Option<Value>,
}

pub type ToolFuture<'a> = Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + 'a>>;

/// One locally executable tool.
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema of the tool input object.
    fn schema(&self) -> Value;
    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> ToolFuture<'a>;
}

pub type ToolMap = HashMap<String, Arc<dyn Tool>>;

#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: Arc<RwLock<HashMap<String, Arc<dyn Tool>>>>,
}

impl ToolRegistry {
    /// A fresh registry with every built-in tool registered.
    pub fn with_builtins() -> Self {
        let mut map: ToolMap = HashMap::new();
        context::register(&mut map);
        fs::register(&mut map);
        patch::register(&mut map);
        search::register(&mut map);
        shell::register(&mut map);
        todo::register(&mut map);
        web::register(&mut map);
        Self {
            tools: Arc::new(RwLock::new(map)),
        }
    }

    pub fn from_map(map: ToolMap) -> Self {
        Self {
            tools: Arc::new(RwLock::new(map)),
        }
    }

    pub fn register(&self, tool: Arc<dyn Tool>) {
        if let Ok(mut guard) = self.tools.write() {
            guard.insert(tool.name().to_string(), tool);
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        let read = self.tools.read().ok()?;
        read.get(name).cloned().or_else(|| {
            if name == "bash" {
                read.get("shell").cloned()
            } else if name == "shell" {
                read.get("bash").cloned()
            } else {
                None
            }
        })
    }

    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .tools
            .read()
            .map(|g| g.keys().cloned().collect())
            .unwrap_or_default();
        names.sort();
        names
    }

    /// Model-facing definitions, optionally filtered to the given allowed names (in registry order).
    pub fn definitions(&self, allowed: Option<&[String]>) -> Vec<opencode_ai::ToolDefinition> {
        let mut entries: Vec<Arc<dyn Tool>> = self
            .tools
            .read()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default();
        entries.sort_by(|a, b| a.name().cmp(b.name()));
        let mut seen = std::collections::HashSet::new();
        entries
            .into_iter()
            .filter(|tool| match allowed {
                Some(list) => list.iter().any(|name| name == tool.name()),
                None => true,
            })
            .filter(|tool| seen.insert(tool.name().to_string()))
            .map(|tool| {
                opencode_ai::ToolDefinition::new(
                    tool.name(),
                    tool.description(),
                    sanitize_schema(tool.schema()),
                )
            })
            .collect()
    }
}

/// Providers require `"type": "object"` on tool input schemas; make sure it is present.
pub fn sanitize_schema(mut schema: Value) -> Value {
    if schema.get("type").is_none() {
        if let Some(obj) = schema.as_object_mut() {
            obj.insert("type".into(), json!("object"));
        }
    }
    schema
}

/// Truncate a UTF-8 string to at most `max` bytes at a char boundary.
pub fn truncate_utf8(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n... ({} bytes truncated)",
        &text[..end],
        text.len() - end
    )
}

/// Join a path against a root directory unless it is already absolute.
pub fn resolve_path(root: &std::path::Path, path: &str) -> PathBuf {
    let p = PathBuf::from(path);
    if p.is_absolute() { p } else { root.join(p) }
}
