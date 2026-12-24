//! Read-only bridge to the TypeScript OpenCode database (`~/.local/share/opencode/opencode.db`).
//!
//! The native server keeps its own database under `native/opencode.db` and never writes the TypeScript database.
//! Reading it lets standalone mode (`--standalone`) keep showing existing OpenCode chats; when a legacy session is
//! prompted, its session row and full transcript are copied into the native database once so the conversation can
//! continue there. The TypeScript file is opened `SQLITE_OPEN_READ_ONLY` and is never modified.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::Result;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Map, Value, json};

use crate::store::SessionFilter;

const SESSION_COLUMNS: &str = "id, parent_id, project_id, title, directory, agent, model, metadata, permission, revert, cost, tokens_input, tokens_output, tokens_reasoning, tokens_cache_read, tokens_cache_write, time_created, time_updated, time_busy, time_idle, time_viewed, time_archived, idle_outcome";

pub struct LegacyDb {
    conn: Mutex<Connection>,
    path: PathBuf,
}

impl LegacyDb {
    /// Opens the TypeScript database read-only when it exists and has the v2 tables.
    pub fn open_default() -> Option<Self> {
        let path = crate::service::paths_from_env().data.join("opencode.db");
        Self::open(&path)
    }

    pub fn open(path: &Path) -> Option<Self> {
        if !path.is_file() {
            return None;
        }
        if same_path(path, &crate::state::default_db_path()) {
            return None;
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = match Connection::open_with_flags(path, flags) {
            Ok(conn) => conn,
            Err(error) => {
                tracing::warn!(path = %path.display(), error = %error, "legacy OpenCode database is unavailable");
                return None;
            }
        };
        let _ = conn.busy_timeout(std::time::Duration::from_millis(2000));
        let has_table: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='session_v2'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|count| count > 0)
            .unwrap_or(false);
        if !has_table {
            return None;
        }
        Some(Self {
            conn: Mutex::new(conn),
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One session by ID, converted to the native wire shape.
    pub fn get_session(&self, id: &str) -> Option<Value> {
        let conn = self.lock();
        let sql = format!("SELECT {SESSION_COLUMNS} FROM session_v2 WHERE id = ?1");
        conn.query_row(&sql, [id], row_to_session).optional().ok().flatten()
            .filter(|session| session.get("id").and_then(Value::as_str) != Some(""))
    }

    /// Legacy sessions matching a native list filter. Native project IDs differ from TypeScript ones, so a project
    /// filter without a directory matches sessions under the server's project directory instead.
    pub fn list_sessions(&self, filter: &SessionFilter, project_directory: &Path) -> Vec<Value> {
        let conn = self.lock();
        let mut sql = format!("SELECT {SESSION_COLUMNS} FROM session_v2");
        let mut clauses: Vec<String> = Vec::new();
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(parent) = &filter.parent_id {
            match parent {
                None => clauses.push("parent_id IS NULL".into()),
                Some(id) => {
                    clauses.push(format!("parent_id = ?{}", args.len() + 1));
                    args.push(rusqlite::types::Value::Text(id.clone()));
                }
            }
        }
        if let Some(archived) = filter.archived {
            clauses.push(if archived {
                "time_archived IS NOT NULL".into()
            } else {
                "time_archived IS NULL".into()
            });
        }
        if let Some(directory) = filter.directory.as_deref() {
            clauses.push(format!(
                "LOWER(RTRIM(REPLACE(directory, char(92), '/'), '/')) = LOWER(RTRIM(REPLACE(?{}, char(92), '/'), '/'))",
                args.len() + 1
            ));
            args.push(rusqlite::types::Value::Text(directory.to_owned()));
        } else if filter.project.is_some() {
            let base = normalize_path(&project_directory.to_string_lossy());
            clauses.push(format!(
                "LOWER(REPLACE(directory, char(92), '/')) LIKE LOWER(?{})",
                args.len() + 1
            ));
            args.push(rusqlite::types::Value::Text(format!("{base}%")));
        }
        if let Some(search) = filter.search.as_deref().filter(|s| !s.trim().is_empty()) {
            clauses.push(format!("LOWER(COALESCE(title, '')) LIKE ?{}", args.len() + 1));
            args.push(rusqlite::types::Value::Text(format!(
                "%{}%",
                search.trim().to_lowercase()
            )));
        }
        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        sql.push_str(if filter
            .order
            .as_deref()
            .is_some_and(|order| order.eq_ignore_ascii_case("asc"))
        {
            " ORDER BY time_updated ASC, id ASC"
        } else {
            " ORDER BY time_updated DESC, id DESC"
        });
        if let Some(limit) = filter.limit {
            sql.push_str(&format!(" LIMIT ?{}", args.len() + 1));
            args.push(rusqlite::types::Value::Integer(limit as i64));
        }
        let mut stmt = match conn.prepare(&sql) {
            Ok(stmt) => stmt,
            Err(error) => {
                tracing::warn!(error = %error, "legacy session list failed");
                return Vec::new();
            }
        };
        let rows = stmt.query_map(rusqlite::params_from_iter(args), row_to_session);
        match rows {
            Ok(rows) => rows.filter_map(Result::ok).collect(),
            Err(error) => {
                tracing::warn!(error = %error, "legacy session list failed");
                Vec::new()
            }
        }
    }

    /// The session's transcript converted to native message rows, oldest first.
    pub fn messages(&self, session_id: &str) -> Vec<Value> {
        let conn = self.lock();
        let mut parts: std::collections::HashMap<String, Vec<(i64, Value)>> =
            std::collections::HashMap::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT message_id, ordinal, data FROM session_part WHERE session_id = ?1 ORDER BY message_id ASC, ordinal ASC",
        ) {
            if let Ok(rows) = stmt.query_map([session_id], |row| {
                let message_id: String = row.get(0)?;
                let ordinal: i64 = row.get(1)?;
                let data: String = row.get(2)?;
                Ok((message_id, ordinal, data))
            }) {
                for (message_id, ordinal, data) in rows.flatten() {
                    if let Ok(value) = serde_json::from_str::<Value>(&data) {
                        parts.entry(message_id).or_default().push((ordinal, value));
                    }
                }
            }
        }
        let mut out = Vec::new();
        let mut stmt = match conn.prepare(
            "SELECT id, type, seq, data FROM session_message WHERE session_id = ?1 ORDER BY seq ASC, id ASC",
        ) {
            Ok(stmt) => stmt,
            Err(error) => {
                tracing::warn!(error = %error, "legacy message list failed");
                return Vec::new();
            }
        };
        let rows = match stmt.query_map([session_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        }) {
            Ok(rows) => rows,
            Err(_) => return Vec::new(),
        };
        for (id, kind, _seq, data) in rows.flatten() {
            let mut message = match serde_json::from_str::<Value>(&data) {
                Ok(Value::Object(map)) => map,
                Ok(_) => Map::new(),
                Err(_) => continue,
            };
            message.insert("id".into(), json!(id));
            message.insert("type".into(), json!(kind));
            if kind == "assistant" {
                if let Some(mut list) = parts.remove(&id) {
                    list.sort_by_key(|(ordinal, _)| *ordinal);
                    if !list.is_empty() {
                        message.insert(
                            "content".into(),
                            Value::Array(list.into_iter().map(|(_, value)| value).collect()),
                        );
                    }
                }
            }
            out.push(Value::Object(message));
        }
        out
    }

    pub fn message(&self, session_id: &str, message_id: &str) -> Option<Value> {
        self.messages(session_id)
            .into_iter()
            .find(|message| message.get("id").and_then(Value::as_str) == Some(message_id))
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |path: &Path| {
        std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase()
    };
    norm(a) == norm(b)
}

fn normalize_path(text: &str) -> String {
    text.replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
}

fn text(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<String>> {
    match row.get_ref(index)? {
        ValueRef::Null => Ok(None),
        ValueRef::Text(bytes) => Ok(Some(String::from_utf8_lossy(bytes).into_owned())),
        _ => Ok(None),
    }
}

fn number(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<f64>> {
    match row.get_ref(index)? {
        ValueRef::Null => Ok(None),
        ValueRef::Integer(value) => Ok(Some(value as f64)),
        ValueRef::Real(value) => Ok(Some(value)),
        ValueRef::Text(bytes) => {
            Ok(String::from_utf8_lossy(bytes).trim().parse::<f64>().ok())
        }
        _ => Ok(None),
    }
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let id = text(row, 0)?.unwrap_or_default();
    let mut session = Map::new();
    session.insert("id".into(), json!(id));
    if let Some(parent) = text(row, 1)? {
        session.insert("parentID".into(), json!(parent));
    }
    if let Some(project) = text(row, 2)? {
        session.insert("projectID".into(), json!(project));
    }
    if let Some(title) = text(row, 3)? {
        session.insert("title".into(), json!(title));
    }
    let directory = text(row, 4)?.unwrap_or_default();
    if let Some(agent) = text(row, 5)? {
        session.insert("agent".into(), json!(agent));
    }
    if let Some(model) = parse_json_column(text(row, 6)?)
        && model.get("providerID").is_some()
        && model.get("id").is_some()
    {
        session.insert("model".into(), model);
    }
    if let Some(metadata) = parse_json_column(text(row, 7)?)
        && metadata.is_object()
    {
        session.insert("metadata".into(), metadata);
    }
    if let Some(permissions) = parse_json_column(text(row, 8)?)
        && permissions.is_array()
    {
        session.insert("permissions".into(), permissions);
    }
    if let Some(revert) = parse_json_column(text(row, 9)?)
        && revert.get("messageID").and_then(Value::as_str).is_some()
    {
        session.insert("revert".into(), revert);
    }
    session.insert("cost".into(), json!(number(row, 10)?.unwrap_or(0.0)));
    session.insert(
        "tokens".into(),
        json!({
            "input": number(row, 11)?.unwrap_or(0.0),
            "output": number(row, 12)?.unwrap_or(0.0),
            "reasoning": number(row, 13)?.unwrap_or(0.0),
            "cache": {
                "read": number(row, 14)?.unwrap_or(0.0),
                "write": number(row, 15)?.unwrap_or(0.0),
            }
        }),
    );
    let mut time = Map::new();
    time.insert("created".into(), json!(number(row, 16)?.unwrap_or(0.0)));
    time.insert("updated".into(), json!(number(row, 17)?.unwrap_or(0.0)));
    for (index, key) in [(18, "busy"), (19, "idle"), (20, "viewed"), (21, "archived")] {
        if let Some(value) = number(row, index)? {
            time.insert(key.into(), json!(value));
        }
    }
    session.insert("time".into(), Value::Object(time));
    if let Some(outcome) = text(row, 22)?
        && matches!(outcome.as_str(), "succeeded" | "failed" | "interrupted")
    {
        session.insert("outcome".into(), json!(outcome));
    }
    session.insert("location".into(), json!({ "directory": directory }));
    Ok(Value::Object(session))
}

fn parse_json_column(value: Option<String>) -> Option<Value> {
    let text = value?;
    let parsed: Value = serde_json::from_str(&text).ok()?;
    if parsed.is_null() {
        None
    } else {
        Some(parsed)
    }
}

/// Copy a legacy session (session row + full transcript) into the native store once so it can be written to.
pub fn materialize(legacy: &LegacyDb, store: &crate::store::Store, id: &str) -> Result<bool> {
    if store.get_session(id)?.is_some() {
        return Ok(false);
    }
    let Some(session) = legacy.get_session(id) else {
        return Ok(false);
    };
    store.upsert_session(&session)?;
    let messages = legacy.messages(id);
    store.import_messages(id, &messages)?;
    Ok(true)
}
