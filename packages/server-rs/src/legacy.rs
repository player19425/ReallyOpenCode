//! Read-only bridge to the TypeScript OpenCode database (`~/.local/share/opencode/opencode.db`).
//!
//! The native server keeps its own database under `native/opencode.db` and never writes the TypeScript database.
//! Reading it lets standalone mode (`--standalone`) keep showing existing OpenCode chats; when a legacy session is
//! prompted, its session row and full transcript are copied into the native database once so the conversation can
//! continue there. The TypeScript file is opened `SQLITE_OPEN_READ_ONLY` and is never modified.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::Result;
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

    pub(crate) fn version(&self) -> Result<i64> {
        Ok(self
            .lock()
            .query_row("PRAGMA data_version", [], |row| row.get(0))?)
    }

    /// Cheap change detector for one session using indexed columns only. `PRAGMA data_version` changes when any
    /// session writes to the shared legacy database; reading and hashing a large transcript on every unrelated
    /// write made session reads wait seconds, so the sync path compares this stamp first.
    pub(crate) fn session_stamp(&self, id: &str) -> Result<String> {
        let conn = self.lock();
        let row = conn
            .query_row(
                "SELECT COALESCE(CAST(time_updated AS TEXT), ''), COALESCE(title, ''), COALESCE(CAST(time_archived AS TEXT), '')
                 FROM session_v2 WHERE id = ?1",
                [id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((updated, title, archived)) = row else {
            return Ok("missing".into());
        };
        let messages = conn.query_row(
            "SELECT COUNT(*), COALESCE(MAX(seq), 0), COALESCE(MAX(time_created), 0),
                    COALESCE(SUM(LENGTH(CAST(data AS BLOB))), 0)
             FROM session_message WHERE session_id = ?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )?;
        let parts = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(data AS BLOB))), 0)
             FROM session_part WHERE session_id = ?1",
            [id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?;
        Ok(format!(
            "{updated}|{title}|{archived}|{}|{}|{}|{}|{}|{}",
            messages.0, messages.1, messages.2, messages.3, parts.0, parts.1
        ))
    }

    pub(crate) fn copy_into(
        &self,
        store: &crate::store::Store,
        id: &str,
        expected: Option<&Value>,
    ) -> Result<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let sql = format!("SELECT {SESSION_COLUMNS} FROM session_v2 WHERE id = ?1");
        let Some(session) = tx.query_row(&sql, [id], row_to_session).optional()? else {
            return Ok(false);
        };
        anyhow::ensure!(
            !id.trim().is_empty() && session["id"] == id,
            "invalid legacy session id"
        );
        let messages = read_transcript(&tx, id)?;
        tx.commit()?;
        store.apply_legacy_copy(id, session, &messages, expected)
    }

    /// One session by ID, converted to the native wire shape.
    pub fn get_session(&self, id: &str) -> Option<Value> {
        let conn = self.lock();
        let sql = format!("SELECT {SESSION_COLUMNS} FROM session_v2 WHERE id = ?1");
        conn.query_row(&sql, [id], row_to_session)
            .optional()
            .inspect_err(|error| tracing::warn!(%error, session = %id, "legacy session read failed"))
            .ok()
            .flatten()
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
            clauses.push(format!(
                "LOWER(COALESCE(title, '')) LIKE ?{}",
                args.len() + 1
            ));
            args.push(rusqlite::types::Value::Text(format!(
                "%{}%",
                search.trim().to_lowercase()
            )));
        }
        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        sql.push_str(
            if filter
                .order
                .as_deref()
                .is_some_and(|order| order.eq_ignore_ascii_case("asc"))
            {
                " ORDER BY time_updated ASC, id ASC"
            } else {
                " ORDER BY time_updated DESC, id DESC"
            },
        );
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
            Ok(rows) => rows
                .filter_map(|row| {
                    row.inspect_err(|error| {
                        tracing::warn!(%error, "invalid legacy session row");
                    })
                    .ok()
                })
                .collect(),
            Err(error) => {
                tracing::warn!(error = %error, "legacy session list failed");
                Vec::new()
            }
        }
    }

    /// The session's transcript converted to native message rows, oldest first.
    pub fn messages(&self, session_id: &str) -> Result<Vec<Value>> {
        read_transcript(&self.lock(), session_id)
    }

    /// One transcript page, matching the native message list's `limit`, `order` and `type` filters.
    pub fn messages_page(
        &self,
        session_id: &str,
        limit: Option<usize>,
        order_desc: bool,
        type_filter: Option<&str>,
    ) -> Vec<Value> {
        self.read_messages(session_id, limit, order_desc, type_filter, None)
    }

    fn read_messages(
        &self,
        session_id: &str,
        limit: Option<usize>,
        order_desc: bool,
        type_filter: Option<&str>,
        message_id: Option<&str>,
    ) -> Vec<Value> {
        let conn = self.lock();
        let mut sql =
            String::from("SELECT id, type, data, seq FROM session_message WHERE session_id = ?1");
        let mut args: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Text(session_id.to_owned())];
        if let Some(message_id) = message_id {
            args.push(rusqlite::types::Value::Text(message_id.to_owned()));
            sql.push_str(&format!(" AND id = ?{}", args.len()));
        }
        if let Some(kind) = type_filter.filter(|kind| !kind.is_empty()) {
            args.push(rusqlite::types::Value::Text(kind.to_owned()));
            sql.push_str(&format!(" AND type = ?{}", args.len()));
        }
        sql.push_str(if order_desc {
            " ORDER BY seq DESC, id DESC"
        } else {
            " ORDER BY seq ASC, id ASC"
        });
        if let Some(limit) = limit {
            args.push(rusqlite::types::Value::Integer(limit as i64));
            sql.push_str(&format!(" LIMIT ?{}", args.len()));
        }
        read_page(&conn, &sql, args)
    }

    /// One page relative to an optional cursor message (`after` in the requested order, meaning older for desc and
    /// newer for asc), matching the native message list's `limit`, `order` and `type` filters.
    pub fn messages_cursor(
        &self,
        session_id: &str,
        order_desc: bool,
        pivot: Option<(&str, bool)>,
        limit: usize,
        type_filter: Option<&str>,
    ) -> Vec<Value> {
        let conn = self.lock();
        let mut sql =
            String::from("SELECT id, type, data, seq FROM session_message WHERE session_id = ?1");
        let mut args: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Text(session_id.to_owned())];
        if let Some((pivot_id, after)) = pivot {
            let Some(seq) = message_seq(&conn, session_id, pivot_id) else {
                return Vec::new();
            };
            let less = if order_desc { after } else { !after };
            args.push(rusqlite::types::Value::Integer(seq));
            sql.push_str(&format!(
                " AND seq {} ?{}",
                if less { "<" } else { ">" },
                args.len()
            ));
        }
        if let Some(kind) = type_filter.filter(|kind| !kind.is_empty()) {
            args.push(rusqlite::types::Value::Text(kind.to_owned()));
            sql.push_str(&format!(" AND type = ?{}", args.len()));
        }
        sql.push_str(if order_desc {
            " ORDER BY seq DESC, id DESC"
        } else {
            " ORDER BY seq ASC, id ASC"
        });
        args.push(rusqlite::types::Value::Integer(limit as i64));
        sql.push_str(&format!(" LIMIT ?{}", args.len()));
        read_page(&conn, &sql, args)
    }

    /// Whether any message lies after (or before) `pivot_id` in the given order, matching the type filter.
    pub fn has_messages_relative(
        &self,
        session_id: &str,
        order_desc: bool,
        after: bool,
        pivot_id: &str,
        type_filter: Option<&str>,
    ) -> bool {
        let conn = self.lock();
        let Some(seq) = message_seq(&conn, session_id, pivot_id) else {
            return false;
        };
        let less = if order_desc { after } else { !after };
        let mut sql = format!(
            "SELECT EXISTS(SELECT 1 FROM session_message WHERE session_id = ?1 AND seq {} ?2",
            if less { "<" } else { ">" }
        );
        let mut args: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Text(session_id.to_owned()),
            rusqlite::types::Value::Integer(seq),
        ];
        if let Some(kind) = type_filter.filter(|kind| !kind.is_empty()) {
            args.push(rusqlite::types::Value::Text(kind.to_owned()));
            sql.push_str(&format!(" AND type = ?{}", args.len()));
        }
        sql.push(')');
        conn.query_row(&sql, rusqlite::params_from_iter(args), |row| {
            row.get::<_, i64>(0)
        })
        .map(|value| value != 0)
        .unwrap_or(false)
    }

    pub fn message(&self, session_id: &str, message_id: &str) -> Option<Value> {
        self.read_messages(session_id, None, false, None, Some(message_id))
            .into_iter()
            .next()
    }
}

fn message_seq(conn: &Connection, session_id: &str, message_id: &str) -> Option<i64> {
    conn.query_row(
        "SELECT seq FROM session_message WHERE session_id = ?1 AND id = ?2",
        rusqlite::params![session_id, message_id],
        |row| row.get(0),
    )
    .optional()
    .ok()
    .flatten()
}

fn read_page(conn: &Connection, sql: &str, args: Vec<rusqlite::types::Value>) -> Vec<Value> {
    read_rows(conn, sql, rusqlite::params_from_iter(args)).unwrap_or_else(|error| {
        tracing::warn!(%error, "invalid legacy message page");
        Vec::new()
    })
}

fn read_transcript(conn: &Connection, id: &str) -> Result<Vec<Value>> {
    read_rows(
        conn,
        "SELECT id, type, data, seq FROM session_message WHERE session_id=?1 ORDER BY seq, id",
        [id],
    )
}

fn read_rows(conn: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<Value>> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query(args)?;
    let mut raw: Vec<(String, String, String)> = Vec::new();
    let mut assistant_ids: Vec<String> = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let kind: String = row.get(1)?;
        row.get::<_, i64>(3)?;
        anyhow::ensure!(
            !id.trim().is_empty() && !kind.trim().is_empty(),
            "invalid legacy message"
        );
        if kind == "assistant" {
            assistant_ids.push(id.clone());
        }
        raw.push((id, kind, row.get::<_, String>(2)?));
    }
    drop(rows);
    drop(stmt);
    // One query per batch of message IDs instead of one query per message; a large chat used to make the
    // copy/sync path wait seconds on thousands of tiny part lookups.
    let mut parts: HashMap<String, Vec<Value>> = HashMap::new();
    for chunk in assistant_ids.chunks(400) {
        let placeholders = (1..=chunk.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(",");
        let query = format!(
            "SELECT message_id, data FROM session_part WHERE message_id IN ({placeholders}) ORDER BY message_id, ordinal"
        );
        let mut part_stmt = conn.prepare(&query)?;
        let mut records = part_stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(part) = records.next()? {
            let message_id: String = part.get(0)?;
            let data: String = part.get(1)?;
            parts
                .entry(message_id)
                .or_default()
                .push(Value::Object(serde_json::from_str(&data)?));
        }
    }
    let mut out = Vec::with_capacity(raw.len());
    for (id, kind, data) in raw {
        let mut message: Map<String, Value> = serde_json::from_str(&data)?;
        message.insert("id".into(), json!(id));
        message.insert("type".into(), json!(kind));
        if kind == "assistant"
            && let Some(content) = parts.remove(&id)
            && !content.is_empty()
        {
            message.insert("content".into(), Value::Array(content));
        }
        out.push(Value::Object(message));
    }
    Ok(out)
}

pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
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
    text.replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

fn text(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<String>> {
    row.get(index)
}

fn number(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<f64>> {
    row.get(index)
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
    if let Some(model) = parse_json_column(text(row, 6)?)?
        && model.get("providerID").is_some()
        && model.get("id").is_some()
    {
        session.insert("model".into(), model);
    }
    if let Some(metadata) = parse_json_column(text(row, 7)?)?
        && metadata.is_object()
    {
        session.insert("metadata".into(), metadata);
    }
    if let Some(permissions) = parse_json_column(text(row, 8)?)?
        && permissions.is_array()
    {
        session.insert("permissions".into(), permissions);
    }
    if let Some(revert) = parse_json_column(text(row, 9)?)?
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

fn parse_json_column(value: Option<String>) -> rusqlite::Result<Option<Value>> {
    value
        .map(|text| {
            serde_json::from_str(&text).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()
}

pub(crate) fn baseline_key(id: &str) -> String {
    format!("legacy_copy:{id}")
}

pub(crate) fn stamp_key(id: &str) -> String {
    format!("legacy_stamp:{id}")
}

pub fn materialize(legacy: &LegacyDb, store: &crate::store::Store, id: &str) -> Result<bool> {
    legacy.copy_into(store, id, None)
}
