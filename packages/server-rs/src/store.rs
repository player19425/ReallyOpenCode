//! SQLite persistence layer: sessions, messages, inbox, durable events and a small KV store.
//!
//! Wire JSON values are stored verbatim as TEXT blobs next to the few index columns the
//! server queries on (directory, project, parent, archived, title, timestamps, ordering seq).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension, params_from_iter};
use serde_json::{Value, json};

use crate::util::{now_ms, str_field};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
  id TEXT PRIMARY KEY,
  directory TEXT,
  project_id TEXT,
  parent_id TEXT,
  archived INTEGER NOT NULL DEFAULT 0,
  title TEXT,
  created REAL NOT NULL,
  updated REAL NOT NULL,
  data TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS sessions_parent_idx ON sessions(parent_id);
CREATE INDEX IF NOT EXISTS sessions_updated_idx ON sessions(updated);
CREATE INDEX IF NOT EXISTS sessions_directory_updated_idx ON sessions(directory, updated DESC, id DESC);
CREATE INDEX IF NOT EXISTS sessions_project_updated_idx ON sessions(project_id, updated DESC, id DESC);
CREATE INDEX IF NOT EXISTS sessions_archived_updated_idx ON sessions(archived, updated DESC, id DESC);
CREATE INDEX IF NOT EXISTS sessions_parent_updated_idx ON sessions(parent_id, archived, updated DESC, id DESC);
CREATE TABLE IF NOT EXISTS messages (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  seq INTEGER NOT NULL,
  created REAL NOT NULL,
  data TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS messages_session_seq_idx ON messages(session_id, seq);
CREATE INDEX IF NOT EXISTS messages_session_created_idx ON messages(session_id, created);
CREATE TABLE IF NOT EXISTS inbox (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  seq INTEGER NOT NULL,
  created REAL NOT NULL,
  data TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS inbox_session_seq_idx ON inbox(session_id, seq);
CREATE TABLE IF NOT EXISTS session_events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  seq INTEGER NOT NULL,
  created REAL NOT NULL,
  data TEXT NOT NULL,
  UNIQUE(session_id, seq)
);
DROP INDEX IF EXISTS session_events_session_seq_idx;
CREATE TABLE IF NOT EXISTS kv (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS jobs (
  notification_id TEXT PRIMARY KEY,
  id TEXT NOT NULL,
  session_id TEXT NOT NULL,
  child_session_id TEXT,
  kind TEXT NOT NULL,
  status TEXT NOT NULL,
  created REAL NOT NULL,
  updated REAL NOT NULL,
  data TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS jobs_session_idx ON jobs(session_id);
CREATE INDEX IF NOT EXISTS jobs_child_session_idx ON jobs(child_session_id);
CREATE INDEX IF NOT EXISTS jobs_status_idx ON jobs(status);
CREATE INDEX IF NOT EXISTS jobs_kind_child_status_idx ON jobs(kind, child_session_id, status, created DESC);
CREATE TABLE IF NOT EXISTS execution_claims (
  session_id TEXT PRIMARY KEY,
  owner TEXT NOT NULL,
  pid INTEGER NOT NULL DEFAULT 0,
  started_at REAL NOT NULL,
  heartbeat_at REAL NOT NULL,
  start_seq INTEGER NOT NULL DEFAULT 0,
  attempts INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS credential (
  id TEXT PRIMARY KEY,
  integration_id TEXT,
  label TEXT NOT NULL,
  value TEXT NOT NULL,
  connector_id TEXT,
  method_id TEXT,
  active INTEGER NOT NULL DEFAULT 0,
  time_created REAL NOT NULL,
  time_updated REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS credential_integration_idx ON credential(integration_id);
CREATE TABLE IF NOT EXISTS team_chats (
  id TEXT PRIMARY KEY,
  root_session_id TEXT NOT NULL,
  parent_id TEXT,
  branch_key TEXT,
  kind TEXT NOT NULL,
  title TEXT,
  enabled INTEGER NOT NULL DEFAULT 1,
  muted INTEGER NOT NULL DEFAULT 0,
  created_at REAL NOT NULL,
  updated_at REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS team_chats_root_idx ON team_chats(root_session_id, created_at);
CREATE TABLE IF NOT EXISTS team_messages (
  id TEXT PRIMARY KEY,
  chat_id TEXT NOT NULL,
  sender_kind TEXT NOT NULL,
  sender_id TEXT,
  text TEXT NOT NULL,
  metadata TEXT,
  created_at REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS team_messages_chat_idx ON team_messages(chat_id, created_at);
CREATE TABLE IF NOT EXISTS team_chat_deliveries (
  message_id TEXT NOT NULL,
  session_id TEXT NOT NULL,
  delivered_at REAL NOT NULL,
  PRIMARY KEY(message_id, session_id)
);
"#;

/// One stored integration credential row.
#[derive(Debug, Clone)]
pub struct CredentialRow {
    pub id: String,
    pub integration_id: String,
    pub label: String,
    pub value: Value,
    pub active: bool,
    pub time_created: f64,
    pub time_updated: f64,
}

/// Outcome of removing a credential (used to publish `credential.switched`).
#[derive(Debug, Clone)]
pub struct RemovedCredential {
    pub integration_id: Option<String>,
    pub switched: bool,
    pub replacement_id: Option<String>,
}

/// SQL filters for [`Store::list_jobs_filtered`].
#[derive(Debug, Clone, Default)]
pub struct JobQuery {
    pub session_id: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub descendants: bool,
}

/// Filters for [`Store::list_sessions`].
#[derive(Debug, Clone, Default)]
pub struct SessionFilter {
    pub limit: Option<usize>,
    /// `"asc"` or `"desc"` on `updated` (default: desc = newest updated first).
    pub order: Option<String>,
    /// Case-insensitive substring match on the session title.
    pub search: Option<String>,
    /// `None` = no filter, `Some(None)` = roots only, `Some(Some(id))` = children of `id`.
    pub parent_id: Option<Option<String>>,
    pub archived: Option<bool>,
    pub directory: Option<String>,
    pub project: Option<String>,
}

/// Cheap `Clone` handle over one SQLite connection.
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

pub(crate) enum FakeEdit<'a> {
    Insert(Value, Option<&'a str>),
    Update(&'a str, Value),
    Delete(&'a str),
    Undo,
    Reset,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create database directory {}", parent.display()))?;
            }
        }
        let conn =
            Connection::open(path).with_context(|| format!("open database {}", path.display()))?;
        // Reject even an alternate path or hard link to an existing TS database
        // before any journal-mode change or native migration.
        let legacy: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name IN ('session_v2','session_message','session_part','session'))",
            [], |row| row.get(0),
        )?;
        anyhow::ensure!(!legacy, "refusing to use a TypeScript database as native storage");
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // WAL with NORMAL durability avoids an fsync per commit while remaining crash-safe for the database.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(Duration::from_millis(5000))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "cache_size", -65536)?;
        conn.pragma_update(None, "mmap_size", 268_435_456i64)?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.pragma_update(None, "journal_size_limit", 64 * 1024 * 1024)?;
        Self::init(conn)
    }

    /// A process-private database in RAM. Nothing is written to disk and closing the process discards it.
    pub fn open_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.busy_timeout(Duration::from_millis(5000))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.pragma_update(None, "cache_size", -65536)?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    // ---- team chat -------------------------------------------------------

    fn team_chat_row(&self, row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
        let id: String = row.get(0)?;
        let root: String = row.get(1)?;
        let parent: Option<String> = row.get(2)?;
        let branch: Option<String> = row.get(3)?;
        let kind: String = row.get(4)?;
        let title: Option<String> = row.get(5)?;
        let enabled: i64 = row.get(6)?;
        let muted: i64 = row.get(7)?;
        let created: f64 = row.get(8)?;
        let updated: f64 = row.get(9)?;
        Ok(json!({
            "id": id, "rootSessionID": root, "parentID": parent, "branchKey": branch,
            "kind": kind, "title": title, "enabled": enabled != 0, "muted": muted != 0,
            "createdAt": created, "updatedAt": updated,
        }))
    }

    const TEAM_CHAT_COLUMNS: &'static str =
        "id, root_session_id, parent_id, branch_key, kind, title, enabled, muted, created_at, updated_at";

    /// All chats for a root, creating the global channel on first use.
    pub fn team_chats(&self, root: &str) -> Result<Vec<Value>> {
        let now = now_ms();
        let conn = self.lock();
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM team_chats WHERE root_session_id=?1 AND kind='global')",
            [root],
            |row| row.get(0),
        )?;
        if !exists {
            let id = crate::util::new_id("tchat");
            conn.execute(
                "INSERT INTO team_chats(id, root_session_id, kind, title, created_at, updated_at) VALUES(?1, ?2, 'global', 'Global', ?3, ?3)",
                rusqlite::params![id, root, now],
            )?;
        }
        let sql = format!(
            "SELECT {} FROM team_chats WHERE root_session_id=?1 ORDER BY CASE kind WHEN 'global' THEN 0 ELSE 1 END, created_at, id",
            Self::TEAM_CHAT_COLUMNS
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([root], |row| self.team_chat_row(row))?;
        let mut chats = Vec::new();
        for row in rows {
            chats.push(row?);
        }
        Ok(chats)
    }

    pub fn team_chat_create(
        &self,
        root: &str,
        kind: &str,
        parent_id: Option<&str>,
        branch_key: Option<&str>,
        title: Option<&str>,
    ) -> Result<Value> {
        let now = now_ms();
        let id = crate::util::new_id("tchat");
        let conn = self.lock();
        conn.execute(
            "INSERT INTO team_chats(id, root_session_id, parent_id, branch_key, kind, title, created_at, updated_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            rusqlite::params![id, root, parent_id, branch_key, kind, title.unwrap_or(kind), now],
        )?;
        let sql = format!("SELECT {} FROM team_chats WHERE id=?1", Self::TEAM_CHAT_COLUMNS);
        let chat = conn.query_row(&sql, [&id], |row| self.team_chat_row(row))?;
        Ok(chat)
    }

    pub fn team_chat_get(&self, root: &str, chat_id: &str) -> Result<Option<Value>> {
        let conn = self.lock();
        let sql = format!(
            "SELECT {} FROM team_chats WHERE id=?1 AND root_session_id=?2",
            Self::TEAM_CHAT_COLUMNS
        );
        let chat = conn.query_row(&sql, rusqlite::params![chat_id, root], |row| self.team_chat_row(row)).optional()?;
        Ok(chat)
    }

    pub fn team_chat_update(
        &self,
        root: &str,
        chat_id: &str,
        enabled: Option<bool>,
        muted: Option<bool>,
    ) -> Result<Option<Value>> {
        let Some(chat) = self.team_chat_get(root, chat_id)? else { return Ok(None) };
        let enabled = enabled.unwrap_or_else(|| chat["enabled"].as_bool().unwrap_or(true));
        let muted = muted.unwrap_or_else(|| chat["muted"].as_bool().unwrap_or(false));
        let conn = self.lock();
        conn.execute(
            "UPDATE team_chats SET enabled=?1, muted=?2, updated_at=?3 WHERE id=?4 AND root_session_id=?5",
            rusqlite::params![i64::from(enabled), i64::from(muted), now_ms(), chat_id, root],
        )?;
        drop(conn);
        self.team_chat_get(root, chat_id)
    }

    pub fn team_chat_messages(&self, chat_id: &str, limit: usize) -> Result<Vec<Value>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, sender_kind, sender_id, text, metadata, created_at FROM team_messages WHERE chat_id=?1 ORDER BY created_at DESC, id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![chat_id, limit.max(1) as i64], |row| {
            let id: String = row.get(0)?;
            let kind: String = row.get(1)?;
            let sender: Option<String> = row.get(2)?;
            let text: String = row.get(3)?;
            let metadata: Option<String> = row.get(4)?;
            let created: f64 = row.get(5)?;
            Ok(json!({
                "id": id, "chatID": chat_id, "senderKind": kind, "senderID": sender,
                "text": text, "metadata": metadata.and_then(|raw| serde_json::from_str::<Value>(&raw).ok()),
                "createdAt": created,
            }))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out.reverse();
        Ok(out)
    }

    pub fn team_chat_add_message(        &self,
        chat_id: &str,
        sender_kind: &str,
        sender_id: Option<&str>,
        text: &str,
        metadata: Option<&Value>,
    ) -> Result<Value> {
        let now = now_ms();
        let id = crate::util::new_id("tmsg");
        let raw_metadata = metadata.map(Value::to_string);
        let conn = self.lock();
        conn.execute(
            "INSERT INTO team_messages(id, chat_id, sender_kind, sender_id, text, metadata, created_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![id, chat_id, sender_kind, sender_id, text, raw_metadata, now],
        )?;
        Ok(json!({
            "id": id, "chatID": chat_id, "senderKind": sender_kind, "senderID": sender_id,
            "text": text, "metadata": metadata, "createdAt": now,
        }))
    }

    /// Messages in the root's team chats not yet delivered to `session_id`, excluding its own sends.
    pub fn team_chat_pending(&self, root: &str, session_id: &str) -> Result<Vec<Value>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT m.id, m.chat_id, m.sender_kind, m.sender_id, m.text, m.created_at, c.title, c.kind
             FROM team_messages m JOIN team_chats c ON c.id = m.chat_id
             WHERE c.root_session_id = ?1
               AND (m.sender_id IS NULL OR m.sender_id != ?2)
               AND NOT EXISTS (SELECT 1 FROM team_chat_deliveries d WHERE d.message_id = m.id AND d.session_id = ?2)
             ORDER BY m.created_at ASC, m.id ASC LIMIT 200",
        )?;
        let rows = stmt.query_map(rusqlite::params![root, session_id], |row| {
            let id: String = row.get(0)?;
            let chat_id: String = row.get(1)?;
            let sender_kind: String = row.get(2)?;
            let sender_id: Option<String> = row.get(3)?;
            let text: String = row.get(4)?;
            let created: f64 = row.get(5)?;
            let title: Option<String> = row.get(6)?;
            let kind: String = row.get(7)?;
            Ok(json!({
                "id": id, "chatID": chat_id, "senderKind": sender_kind, "senderID": sender_id,
                "text": text, "createdAt": created, "chatTitle": title, "chatKind": kind,
            }))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn team_chat_mark_delivered(&self, message_id: &str, session_id: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT OR IGNORE INTO team_chat_deliveries(message_id, session_id, delivered_at) VALUES(?1, ?2, ?3)",
            rusqlite::params![message_id, session_id, now_ms()],
        )?;
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // ---- sessions --------------------------------------------------------

    pub fn upsert_session(&self, session: &Value) -> Result<()> {
        Self::upsert_session_in(&self.lock(), session)
    }

    fn upsert_session_in(conn: &Connection, session: &Value) -> Result<()> {
        let id = str_field(session, "id").ok_or_else(|| anyhow!("session.id is required"))?;
        let parent_id = str_field(session, "parentID").or_else(|| str_field(session, "parent_id"));
        let title = str_field(session, "title").unwrap_or("");
        let directory = session
            .pointer("/location/directory")
            .and_then(Value::as_str)
            .or_else(|| str_field(session, "directory"))
            .unwrap_or("");
        let project_id = str_field(session, "projectID")
            .or_else(|| str_field(session, "project"))
            .unwrap_or("");
        let created = session
            .pointer("/time/created")
            .and_then(Value::as_f64)
            .or_else(|| session.get("created").and_then(Value::as_f64))
            .unwrap_or(0.0);
        let updated = session
            .pointer("/time/updated")
            .and_then(Value::as_f64)
            .unwrap_or(created);
        let archived = archived_flag(session);
        let data = serde_json::to_string(session)?;

        conn.execute(
            "INSERT INTO sessions (id, directory, project_id, parent_id, archived, title, created, updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
               directory = excluded.directory,
               project_id = excluded.project_id,
               parent_id = excluded.parent_id,
               archived = excluded.archived,
               title = excluded.title,
               created = excluded.created,
               updated = excluded.updated,
               data = excluded.data",
            rusqlite::params![
                id, directory, project_id, parent_id, archived, title, created, updated, data
            ],
        )?;
        Ok(())
    }

    /// Updates only `time.updated` in place (no full session read/parse/rewrite).
    pub fn touch_session(&self, id: &str, now: f64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE sessions
                SET updated = ?1,
                    data = json_set(CASE WHEN json_valid(data) THEN data ELSE '{}' END, '$.time.updated', ?1)
              WHERE id = ?2",
            rusqlite::params![now, id],
        )?;
        Ok(())
    }

    pub fn get_session(&self, id: &str) -> Result<Option<Value>> {
        let data: Option<String> = {
            let conn = self.lock();
            conn.query_row("SELECT data FROM sessions WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()?
        };
        match data {
            Some(text) => Ok(Some(parse_json(&text)?)),
            None => Ok(None),
        }
    }

    pub fn list_sessions(&self, filter: SessionFilter) -> Result<Vec<Value>> {
        let mut sql = String::from("SELECT data FROM sessions");
        let mut clauses: Vec<String> = Vec::new();
        let mut args: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(parent) = filter.parent_id {
            match parent {
                None => clauses.push("parent_id IS NULL".to_string()),
                Some(id) => {
                    clauses.push(format!("parent_id = ?{}", args.len() + 1));
                    args.push(rusqlite::types::Value::Text(id));
                }
            }
        }
        if let Some(archived) = filter.archived {
            clauses.push(format!("archived = ?{}", args.len() + 1));
            args.push(rusqlite::types::Value::Integer(if archived {
                1
            } else {
                0
            }));
        }
        if let Some(directory) = filter.directory {
            clauses.push(format!("directory = ?{}", args.len() + 1));
            args.push(rusqlite::types::Value::Text(directory));
        }
        if let Some(project) = filter.project {
            clauses.push(format!("project_id = ?{}", args.len() + 1));
            args.push(rusqlite::types::Value::Text(project));
        }
        if let Some(search) = filter.search {
            if !search.is_empty() {
                clauses.push(format!(
                    "LOWER(COALESCE(title, '')) LIKE ?{} ESCAPE '\\'",
                    args.len() + 1
                ));
                args.push(rusqlite::types::Value::Text(format!(
                    "%{}%",
                    escape_like(&search).to_lowercase()
                )));
            }
        }

        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        let asc = filter
            .order
            .as_deref()
            .map(|o| o.eq_ignore_ascii_case("asc"))
            .unwrap_or(false);
        if asc {
            sql.push_str(" ORDER BY updated ASC, id ASC");
        } else {
            sql.push_str(" ORDER BY updated DESC, id DESC");
        }
        if let Some(limit) = filter.limit {
            sql.push_str(&format!(" LIMIT ?{}", args.len() + 1));
            args.push(rusqlite::types::Value::Integer(limit as i64));
        }

        let rows: Vec<String> = {
            let conn = self.lock();
            let mut stmt = conn.prepare(&sql)?;
            stmt.query_map(params_from_iter(args), |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?
        };
        rows.iter().map(|text| parse_json(text)).collect()
    }

    /// Every descendant of `root` (excluding `root`), deepest first, in one recursive query.
    pub fn descendant_ids(&self, root: &str) -> Result<Vec<String>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "WITH RECURSIVE tree(id, depth) AS (
                 SELECT id, 0 FROM sessions WHERE id = ?1
                 UNION ALL
                 SELECT s.id, tree.depth + 1 FROM sessions s JOIN tree ON s.parent_id = tree.id
             )
             SELECT id FROM tree WHERE id != ?1 ORDER BY depth DESC, id ASC",
        )?;
        let ids = stmt
            .query_map([root], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(ids)
    }

    pub fn delete_session(&self, id: &str) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM sessions WHERE id = ?1", [id])?;
        tx.execute("DELETE FROM messages WHERE session_id = ?1", [id])?;
        tx.execute("DELETE FROM inbox WHERE session_id = ?1", [id])?;
        tx.execute("DELETE FROM session_events WHERE session_id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    // ---- messages --------------------------------------------------------

    /// One inverse per edit, never a snapshot of the transcript. The expected post-image
    /// protects legitimate writes (including reuse of a deleted ID) during undo/reset.
    pub(crate) fn fake_edit(
        &self,
        id: &str,
        edit: FakeEdit<'_>,
        prepare: impl FnOnce(Value, &Value, Option<&Value>) -> crate::error::ApiResult<Value>,
    ) -> crate::error::ApiResult<(Value, Vec<Value>)> {
        use crate::error::ApiError;
        use serde_json::json;

        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let raw: String = tx
            .query_row("SELECT data FROM sessions WHERE id=?1", [id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| ApiError::session_not_found(id))?;
        let session = parse_json(&raw)?;
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM execution_claims WHERE session_id=?1)",
            [id],
            |r| r.get::<_, bool>(0),
        )? || (session["time"]["busy"].is_number() && session["outcome"].is_null())
        {
            return Err(ApiError::conflict("Session is active"));
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS fake_undo (
            session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
            seq INTEGER NOT NULL, message_id TEXT NOT NULL, position INTEGER NOT NULL,
            original TEXT, expected TEXT, PRIMARY KEY(session_id, seq))",
        )?;
        let current = |mid: &str| -> crate::error::ApiResult<Option<(i64, Value)>> {
            let row: Option<(String, i64, String)> = tx
                .query_row(
                    "SELECT session_id,seq,data FROM messages WHERE id=?1",
                    [mid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            match row {
                Some((owner, _, _)) if owner != id => {
                    Err(ApiError::conflict("Message ID already in use"))
                }
                Some((_, pos, data)) => Ok(Some((pos, parse_json(&data)?))),
                None => Ok(None),
            }
        };
        let mut events = Vec::new();
        let mut apply = |mid: &str,
                         pos: i64,
                         before: Option<&Value>,
                         after: Option<&Value>|
         -> crate::error::ApiResult<()> {
            let mut data = json!({"sessionID": id, "messageID": mid});
            let kind = if let Some(message) = after {
                if message["id"] != mid {
                    return Err(ApiError::conflict("Inconsistent message ID"));
                }
                if before.is_some() {
                    tx.execute(
                        "UPDATE messages SET data=?3,created=?4 WHERE session_id=?1 AND id=?2",
                        rusqlite::params![id, mid, message.to_string(), item_time(message)],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE messages SET seq=seq+1 WHERE session_id=?1 AND seq>=?2",
                        rusqlite::params![id, pos],
                    )?;
                    tx.execute("INSERT INTO messages(session_id,id,seq,created,data) VALUES(?1,?2,?3,?4,?5)",
                        rusqlite::params![id, mid, pos, item_time(message), message.to_string()])?;
                }
                data["message"] = message.clone();
                "message.updated"
            } else {
                tx.execute(
                    "DELETE FROM messages WHERE session_id=?1 AND id=?2",
                    [id, mid],
                )?;
                tx.execute(
                    "UPDATE messages SET seq=seq-1 WHERE session_id=?1 AND seq>?2",
                    rusqlite::params![id, pos],
                )?;
                "message.deleted"
            };
            events.push(Self::append_event_in(&tx, id, kind, data, 1)?);
            Ok(())
        };
        let mut result = Value::Null;
        if matches!(edit, FakeEdit::Undo | FakeEdit::Reset) {
            let reset = matches!(edit, FakeEdit::Reset);
            loop {
                let last: Option<(i64, String, i64, Option<String>, Option<String>)> = tx
                    .query_row(
                        "SELECT seq,message_id,position,original,expected FROM fake_undo
                     WHERE session_id=?1 ORDER BY seq DESC LIMIT 1",
                        [id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .optional()?;
                let Some((seq, mid, pos, original, expected)) = last else {
                    break;
                };
                let row = current(&mid)?;
                let expected = expected.as_deref().map(parse_json).transpose()?;
                if row.as_ref().map(|(_, m)| m) != expected.as_ref() {
                    return Err(ApiError::conflict(
                        "Message changed since Fake Context edit",
                    ));
                }
                let original = original.as_deref().map(parse_json).transpose()?;
                apply(
                    &mid,
                    row.map_or(pos, |r| r.0),
                    expected.as_ref(),
                    original.as_ref(),
                )?;
                tx.execute(
                    "DELETE FROM fake_undo WHERE session_id=?1 AND seq=?2",
                    rusqlite::params![id, seq],
                )?;
                if !reset {
                    break;
                }
            }
            if reset {
                // Compatibility with the pre-journal, reset-only format.
                let raw: String = tx
                    .query_row("SELECT value FROM kv WHERE key='fake_originals'", [], |r| {
                        r.get(0)
                    })
                    .optional()?
                    .unwrap_or_else(|| "{}".into());
                let mut all = parse_json(&raw)?;
                if let Some(legacy) = all.as_object_mut().and_then(|map| map.remove(id)) {
                    let entries: serde_json::Map<String, Value> =
                        serde_json::from_value(legacy).map_err(anyhow::Error::from)?;
                    let mut entries: Vec<_> = entries.into_iter().collect();
                    entries.sort_by_key(|(_, m)| m["__fakeSeq"].as_i64().unwrap_or(0));
                    for (mid, mut original) in entries {
                        let row = current(&mid)?;
                        if row.as_ref().is_some_and(|(_, m)| m["fake"] != true) {
                            return Err(ApiError::conflict("Legacy message changed"));
                        }
                        if row.is_none() && original.is_null() {
                            continue;
                        }
                        let pos = original
                            .as_object_mut()
                            .and_then(|m| m.remove("__fakeSeq"))
                            .and_then(|v| v.as_i64())
                            .or_else(|| row.as_ref().map(|r| r.0))
                            .unwrap_or(next_seq(&tx, "messages", id)?);
                        apply(
                            &mid,
                            pos,
                            row.as_ref().map(|r| &r.1),
                            (!original.is_null()).then_some(&original),
                        )?;
                    }
                }
                tx.execute("INSERT INTO kv(key,value) VALUES('fake_originals',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [all.to_string()])?;
            }
        } else {
            let (mid, pos, before, after) = match edit {
                FakeEdit::Insert(message, after) => {
                    let message = prepare(message, &session, None)?;
                    let mid = message["id"].as_str().unwrap().to_owned();
                    if current(&mid)?.is_some() {
                        return Err(ApiError::conflict("Message ID already in use"));
                    }
                    let pos = match after {
                        Some(anchor) => {
                            message_seq(&tx, id, anchor)?
                                .ok_or_else(|| ApiError::message_not_found(anchor))?
                                + 1
                        }
                        None => next_seq(&tx, "messages", id)?,
                    };
                    (mid, pos, None, Some(message))
                }
                FakeEdit::Update(mid, _) | FakeEdit::Delete(mid) => {
                    let (pos, original) =
                        current(mid)?.ok_or_else(|| ApiError::message_not_found(mid))?;
                    let after = match edit {
                        FakeEdit::Update(_, message) => {
                            Some(prepare(message, &session, Some(&original))?)
                        }
                        _ => None,
                    };
                    (mid.to_owned(), pos, Some(original), after)
                }
                _ => unreachable!(),
            };
            let seq = next_seq(&tx, "fake_undo", id)?;
            tx.execute("INSERT INTO fake_undo(session_id,seq,message_id,position,original,expected) VALUES(?1,?2,?3,?4,?5,?6)",
                rusqlite::params![id, seq, mid, pos, before.as_ref().map(Value::to_string), after.as_ref().map(Value::to_string)])?;
            apply(&mid, pos, before.as_ref(), after.as_ref())?;
            result = after.unwrap_or(Value::Null);
        }
        if !events.is_empty() {
            tx.execute("UPDATE sessions SET updated=?1,data=json_set(data,'$.time.updated',?1) WHERE id=?2",
                rusqlite::params![now_ms(), id])?;
        }
        tx.commit()?;
        Ok((result, events))
    }

    pub fn insert_message(&self, session_id: &str, message: &Value) -> Result<()> {
        let id = str_field(message, "id").ok_or_else(|| anyhow!("message.id is required"))?;
        let created = item_time(message);
        let data = serde_json::to_string(message)?;

        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let seq = next_seq(&tx, "messages", session_id)?;
        tx.execute(
            "INSERT INTO messages (id, session_id, seq, created, data) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![id, session_id, seq, created, data],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn update_message(&self, session_id: &str, message: &Value) -> Result<()> {
        let id = str_field(message, "id").ok_or_else(|| anyhow!("message.id is required"))?;
        let created = item_time(message);
        let data = serde_json::to_string(message)?;

        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let updated = tx.execute(
            "UPDATE messages SET data = ?1 WHERE id = ?2",
            rusqlite::params![data, id],
        )?;
        if updated == 0 {
            let seq = next_seq(&tx, "messages", session_id)?;
            tx.execute(
                "INSERT INTO messages (id, session_id, seq, created, data) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![id, session_id, seq, created, data],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_message(&self, session_id: &str, message_id: &str) -> Result<Option<Value>> {
        let conn = self.lock();
        let data: Option<String> = conn
            .query_row(
                "SELECT data FROM messages WHERE session_id = ?1 AND id = ?2",
                rusqlite::params![session_id, message_id],
                |row| row.get(0),
            )
            .optional()?;
        match data {
            Some(text) => Ok(Some(parse_json(&text)?)),
            None => Ok(None),
        }
    }

    pub fn list_messages(&self, session_id: &str) -> Result<Vec<Value>> {
        let rows: Vec<String> = {
            let conn = self.lock();
            let mut stmt = conn.prepare(
                "SELECT data FROM messages WHERE session_id = ?1 ORDER BY seq ASC, id ASC",
            )?;
            stmt.query_map([session_id], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?
        };
        rows.iter().map(|text| parse_json(text)).collect()
    }

    /// Every message of a session with its native ordering `seq` attached, used by convertback to
    /// preserve ordering instead of renumbering messages sequentially.
    pub fn list_messages_with_seq(&self, session_id: &str) -> Result<Vec<Value>> {
        let rows: Vec<(i64, String)> = {
            let conn = self.lock();
            let mut stmt = conn.prepare(
                "SELECT seq, data FROM messages WHERE session_id = ?1 ORDER BY seq ASC, id ASC",
            )?;
            stmt.query_map([session_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut out = Vec::with_capacity(rows.len());
        for (seq, text) in rows {
            let mut message = parse_json(&text)?;
            if let Some(object) = message.as_object_mut() {
                object.insert("seq".to_string(), serde_json::json!(seq));
            }
            out.push(message);
        }
        Ok(out)
    }

    /// Reads one transcript page straight from SQLite so large sessions never decode their whole history to answer
    /// a head read (`limit` / `order` / `type` filters match the HTTP message list).
    pub fn list_messages_page(
        &self,
        session_id: &str,
        limit: Option<usize>,
        order_desc: bool,
        type_filter: Option<&str>,
    ) -> Result<Vec<Value>> {
        let rows: Vec<String> = {
            let conn = self.lock();
            let mut sql = String::from("SELECT data FROM messages WHERE session_id = ?1");
            let mut args: Vec<rusqlite::types::Value> =
                vec![rusqlite::types::Value::Text(session_id.to_owned())];
            sql.push_str(if order_desc {
                " ORDER BY seq DESC, id DESC"
            } else {
                " ORDER BY seq ASC, id ASC"
            });
            if type_filter.is_none()
                && let Some(limit) = limit
            {
                args.push(rusqlite::types::Value::Integer(limit as i64));
                sql.push_str(&format!(" LIMIT ?{}", args.len()));
            }
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| row.get(0));
            rows?.collect::<rusqlite::Result<Vec<String>>>()?
        };
        let mut messages = rows
            .iter()
            .map(|text| parse_json(text))
            .collect::<Result<Vec<Value>>>()?;
        if let Some(kind) = type_filter.filter(|kind| !kind.is_empty()) {
            messages.retain(|message| message.get("type").and_then(Value::as_str) == Some(kind));
        }
        if let Some(limit) = limit {
            messages.truncate(limit);
        }
        Ok(messages)
    }

    /// Reads a page relative to an optional cursor message. `order_desc` lists newest first; `after` selects the
    /// messages after the pivot in that order (older for desc, newer for asc), `!after` the ones before it.
    pub fn list_messages_cursor(
        &self,
        session_id: &str,
        order_desc: bool,
        pivot: Option<(&str, bool)>,
        limit: usize,
        type_filter: Option<&str>,
    ) -> Result<Vec<Value>> {
        let conn = self.lock();
        let mut sql = String::from("SELECT data FROM messages WHERE session_id = ?1");
        let mut args: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Text(session_id.to_owned())];
        if let Some((pivot_id, after)) = pivot {
            let Some(seq) = message_seq(&conn, session_id, pivot_id)? else {
                return Ok(Vec::new());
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
            sql.push_str(&format!(
                " AND json_extract(data, '$.type') = ?{}",
                args.len()
            ));
        }
        sql.push_str(if order_desc {
            " ORDER BY seq DESC, id DESC"
        } else {
            " ORDER BY seq ASC, id ASC"
        });
        args.push(rusqlite::types::Value::Integer(limit as i64));
        sql.push_str(&format!(" LIMIT ?{}", args.len()));
        let mut stmt = conn.prepare(&sql)?;
        let rows: Vec<String> = stmt
            .query_map(rusqlite::params_from_iter(args), |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        rows.iter().map(|text| parse_json(text)).collect()
    }

    /// Whether any message lies after (or before) `pivot_id` in the given order, matching the type filter.
    pub fn has_messages_relative(
        &self,
        session_id: &str,
        order_desc: bool,
        after: bool,
        pivot_id: &str,
        type_filter: Option<&str>,
    ) -> Result<bool> {
        let conn = self.lock();
        let Some(seq) = message_seq(&conn, session_id, pivot_id)? else {
            return Ok(false);
        };
        let less = if order_desc { after } else { !after };
        let mut sql = format!(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id = ?1 AND seq {} ?2",
            if less { "<" } else { ">" }
        );
        let mut args: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Text(session_id.to_owned()),
            rusqlite::types::Value::Integer(seq),
        ];
        if let Some(kind) = type_filter.filter(|kind| !kind.is_empty()) {
            args.push(rusqlite::types::Value::Text(kind.to_owned()));
            sql.push_str(&format!(
                " AND json_extract(data, '$.type') = ?{}",
                args.len()
            ));
        }
        sql.push(')');
        let exists: i64 = conn.query_row(&sql, rusqlite::params_from_iter(args), |row| row.get(0))?;
        Ok(exists != 0)
    }

    /// Compare and replace under one SQLite write lock. A count or timestamp cannot
    /// detect an in-place edit, so only refresh an exact copy of our last import.
    pub(crate) fn apply_legacy_copy(
        &self, id: &str, mut session: Value, messages: &[Value], expected: Option<&Value>,
    ) -> Result<bool> {
        let key = crate::legacy::baseline_key(id);
        let incoming = legacy_digest(session.clone(), messages)?;
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<String> = tx.query_row(
            "SELECT data FROM sessions WHERE id=?1", [id], |row| row.get(0),
        ).optional()?;
        if let Some(data) = current {
            let Some(expected) = expected else { return Ok(false) };
            let prior: Option<String> = tx.query_row(
                "SELECT value FROM kv WHERE key=?1", [&key], |row| row.get(0),
            ).optional()?;
            let Some(prior) = prior else { return Ok(false) };
            let baseline: String = serde_json::from_str(&prior)?;
            // Another process may have pulled a newer snapshot between the two transactions.
            if expected.as_str() != Some(&baseline) || incoming == baseline { return Ok(false); }
            let native: Value = serde_json::from_str(&data)?;
            if let Some(viewed) = native.pointer("/time/viewed").and_then(Value::as_f64)
                && viewed > session.pointer("/time/viewed").and_then(Value::as_f64).unwrap_or(0.0)
            {
                session["time"]["viewed"] = Value::from(viewed);
            }
            let mut stmt = tx.prepare("SELECT data FROM messages WHERE session_id=?1 ORDER BY seq")?;
            let rows = stmt.query_map([id], |row| row.get::<_, String>(0))?;
            let existing = rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect::<Result<Vec<Value>>>()?;
            if legacy_digest(native, &existing)? != baseline { return Ok(false); }
            tx.execute("DELETE FROM messages WHERE session_id=?1", [id])?;
        } else if expected.is_some() {
            return Ok(false);
        } else {
            let orphan: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE session_id=?1)", [id], |r| r.get(0))?;
            anyhow::ensure!(!orphan, "native messages exist without their session");
        }
        Self::write_legacy_copy(&tx, id, &session, messages, &key, &incoming)?;
        tx.commit()?;
        Ok(true)
    }

    /// Explicitly replace a native copy with the current OpenCode (legacy) version, even when the native copy had
    /// diverged. The original OpenCode database is only read by the caller; only the native copy is rewritten here.
    pub(crate) fn replace_from_legacy(&self, id: &str, mut session: Value, messages: &[Value]) -> Result<bool> {
        let key = crate::legacy::baseline_key(id);
        let incoming = legacy_digest(session.clone(), messages)?;
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let busy: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM execution_claims WHERE session_id=?1)
                OR EXISTS(SELECT 1 FROM inbox WHERE session_id=?1)
                OR EXISTS(SELECT 1 FROM jobs WHERE (session_id=?1 OR child_session_id=?1) AND status='running')",
            [id],
            |row| row.get(0),
        )?;
        anyhow::ensure!(!busy, "Finish or stop the session's running work before replacing it");
        let current: Option<String> = tx.query_row(
            "SELECT data FROM sessions WHERE id=?1", [id], |row| row.get(0),
        ).optional()?;
        if let Some(data) = current {
            let native: Value = serde_json::from_str(&data)?;
            if let Some(viewed) = native.pointer("/time/viewed").and_then(Value::as_f64)
                && viewed > session.pointer("/time/viewed").and_then(Value::as_f64).unwrap_or(0.0)
            {
                session["time"]["viewed"] = Value::from(viewed);
            }
            tx.execute("DELETE FROM messages WHERE session_id=?1", [id])?;
        } else {
            let orphan: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE session_id=?1)", [id], |r| r.get(0))?;
            anyhow::ensure!(!orphan, "native messages exist without their session");
        }
        // Replacing the transcript invalidates native-only overlays and pending state.
        tx.execute("DELETE FROM inbox WHERE session_id=?1", [id])?;
        tx.execute("DELETE FROM session_events WHERE session_id=?1", [id])?;
        let _ = tx.execute("DELETE FROM fake_undo WHERE session_id=?1", [id]);
        let _ = tx.execute("DELETE FROM revert_history WHERE session_id=?1", [id]);
        Self::write_legacy_copy(&tx, id, &session, messages, &key, &incoming)?;
        tx.commit()?;
        Ok(true)
    }

    fn write_legacy_copy(
        tx: &rusqlite::Transaction<'_>,
        id: &str,
        session: &Value,
        messages: &[Value],
        key: &str,
        incoming: &str,
    ) -> Result<()> {
        Self::upsert_session_in(tx, session)?;
        for (index, message) in messages.iter().enumerate() {
            let mid = str_field(message, "id").ok_or_else(|| anyhow!("missing legacy message id"))?;
            // Plain INSERT: a collision with another chat must roll back the entire import.
            tx.execute(
                "INSERT INTO messages (id,session_id,seq,created,data) VALUES (?1,?2,?3,?4,?5)",
                rusqlite::params![
                    mid,
                    id,
                    index as i64 + 1,
                    item_time(message),
                    serde_json::to_string(message)?
                ],
            )?;
        }
        tx.execute(
            "INSERT INTO kv(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            rusqlite::params![key, serde_json::to_string(incoming)?],
        )?;
        Ok(())
    }

    pub fn delete_messages(&self, session_id: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute("DELETE FROM messages WHERE session_id = ?1", [session_id])?;
        Ok(())
    }

    /// Deletes a session and every descendant session in its subagent tree, returning the removed ids.
    pub fn delete_session_tree(&self, id: &str) -> Result<Vec<String>> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "WITH RECURSIVE tree(id) AS (
                    SELECT id FROM sessions WHERE id = ?1
                    UNION
                    SELECT s.id FROM sessions s JOIN tree t ON s.parent_id = t.id
                 ) SELECT id FROM tree",
            )?;
            let rows = stmt.query_map([id], |row| row.get::<_, String>(0))?;
            rows.filter_map(Result::ok).collect()
        };
        for session_id in &ids {
            tx.execute("DELETE FROM messages WHERE session_id = ?1", [session_id])?;
            tx.execute("DELETE FROM inbox WHERE session_id = ?1", [session_id])?;
            tx.execute("DELETE FROM session_events WHERE session_id = ?1", [session_id])?;
            tx.execute("DELETE FROM sessions WHERE id = ?1", [session_id])?;
        }
        tx.commit()?;
        Ok(ids)
    }

    pub fn delete_message(&self, session_id: &str, id: &str) -> Result<bool> {
        let conn = self.lock();
        let removed = conn.execute(
            "DELETE FROM messages WHERE session_id = ?1 AND id = ?2",
            rusqlite::params![session_id, id],
        )?;
        Ok(removed > 0)
    }

    /// Deletes the messages at or after `seq` (a revert boundary), returning how many rows went.
    pub fn delete_messages_from(&self, session_id: &str, seq: i64) -> Result<usize> {
        let conn = self.lock();
        let removed = conn.execute(
            "DELETE FROM messages WHERE session_id = ?1 AND seq >= ?2",
            rusqlite::params![session_id, seq],
        )?;
        Ok(removed)
    }

    /// Deletes the messages strictly before `seq` (history older than a compaction boundary), returning how many
    /// rows went. Fake-context undo rows for removed messages go too so the editor cannot resurrect them.
    pub fn delete_messages_before(&self, session_id: &str, seq: i64) -> Result<usize> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let removed = tx.execute(
            "DELETE FROM messages WHERE session_id = ?1 AND seq < ?2",
            rusqlite::params![session_id, seq],
        )?;
        if removed > 0 {
            let _ = tx.execute(
                "DELETE FROM fake_undo WHERE session_id = ?1 AND message_id NOT IN (SELECT id FROM messages WHERE session_id = ?1)",
                [session_id],
            );
            let _ = tx.execute("DELETE FROM revert_history WHERE session_id = ?1", [session_id]);
        }
        tx.commit()?;
        Ok(removed)
    }

    pub fn message_count(&self, session_id: &str) -> Result<usize> {
        let conn = self.lock();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
            [session_id],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    /// Newest completed compaction with a non-empty summary, as `(id, seq)`.
    pub fn last_completed_compaction(&self, session_id: &str) -> Result<Option<(String, i64)>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                "SELECT id, seq FROM messages
                  WHERE session_id = ?1
                    AND json_extract(data, '$.type') = 'compaction'
                    AND json_extract(data, '$.status') = 'completed'
                    AND length(trim(COALESCE(json_extract(data, '$.summary'), ''))) > 0
                  ORDER BY seq DESC, id DESC LIMIT 1",
                [session_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?)
    }

    /// Live native database file size plus WAL/SHM sidecars for `/storage`.
    pub fn optimize(&self) -> Result<()> {
        let conn = self.lock();
        let _ = conn.execute_batch("PRAGMA optimize;");
        Ok(())
    }

    pub fn message_seq(&self, session_id: &str, id: &str) -> Result<Option<i64>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                "SELECT seq FROM messages WHERE session_id = ?1 AND id = ?2",
                rusqlite::params![session_id, id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Inserts a message directly after `after` (or at the end), shifting later sequence numbers.
    pub fn insert_message_after(
        &self,
        session_id: &str,
        message: &Value,
        after: Option<&str>,
    ) -> Result<()> {
        let id = str_field(message, "id").ok_or_else(|| anyhow!("message.id is required"))?;
        let created = item_time(message);
        let data = serde_json::to_string(message)?;
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let seq = match after {
            Some(after_id) => {
                let after_seq: Option<i64> = tx
                    .query_row(
                        "SELECT seq FROM messages WHERE session_id = ?1 AND id = ?2",
                        rusqlite::params![session_id, after_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                match after_seq {
                    Some(after_seq) => {
                        // Shift strictly later rows right by one and insert at `after_seq + 1`, so the
                        // new message ends up AFTER `after` instead of replacing/overlapping its slot.
                        tx.execute(
                            "UPDATE messages SET seq = -(seq + 1) WHERE session_id = ?1 AND seq > ?2",
                            rusqlite::params![session_id, after_seq],
                        )?;
                        tx.execute(
                            "UPDATE messages SET seq = -seq WHERE session_id = ?1 AND seq < 0",
                            [session_id],
                        )?;
                        after_seq + 1
                    }
                    None => next_seq(&tx, "messages", session_id)?,
                }
            }
            None => next_seq(&tx, "messages", session_id)?,
        };
        tx.execute(
            "INSERT INTO messages (id, session_id, seq, created, data) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET session_id = excluded.session_id, seq = excluded.seq,
               created = excluded.created, data = excluded.data",
            rusqlite::params![id, session_id, seq, created, data],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Re-inserts a removed message at its original sequence (restoring a fake-context deletion or revert).
    pub fn insert_message_at_seq(&self, session_id: &str, message: &Value, seq: i64) -> Result<()> {
        let id = str_field(message, "id").ok_or_else(|| anyhow!("message.id is required"))?;
        let created = item_time(message);
        let data = serde_json::to_string(message)?;
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let occupied: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id = ?1 AND seq = ?2)",
            rusqlite::params![session_id, seq],
            |row| row.get::<_, i64>(0),
        )? != 0;
        if occupied {
            tx.execute(
                "UPDATE messages SET seq = -(seq + 1) WHERE session_id = ?1 AND seq >= ?2",
                rusqlite::params![session_id, seq],
            )?;
            tx.execute(
                "UPDATE messages SET seq = -seq WHERE session_id = ?1 AND seq < 0",
                [session_id],
            )?;
        }
        tx.execute(
            "INSERT INTO messages (id, session_id, seq, created, data) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET session_id = excluded.session_id, seq = excluded.seq,
               created = excluded.created, data = excluded.data",
            rusqlite::params![id, session_id, seq, created, data],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Updates an inbox item in place (delivery mode changes), returning whether it existed.
    pub fn update_inbox(&self, session_id: &str, item: &Value) -> Result<bool> {
        let id = str_field(item, "id").ok_or_else(|| anyhow!("inbox item id is required"))?;
        let data = serde_json::to_string(item)?;
        let conn = self.lock();
        let updated = conn.execute(
            "UPDATE inbox SET data = ?1 WHERE session_id = ?2 AND id = ?3",
            rusqlite::params![data, session_id, id],
        )?;
        Ok(updated > 0)
    }

    /// Keep one checkpoint per commit, including the original ordering. A failed
    /// backup, changed boundary, or competing run rolls back the whole operation.
    pub(crate) fn commit_revert(&self, id: &str, boundary: &str) -> Result<(usize, Value)> {
        use serde_json::json;
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let seq = message_seq(&tx, id, boundary)?.ok_or_else(|| anyhow!("Missing revert boundary"))?;
        let now = now_ms();
        let changed = tx.execute(
            "UPDATE sessions SET updated=?3, data=json_set(json_remove(data,'$.revert'),'$.time.updated',?3)
             WHERE id=?1 AND json_extract(data,'$.revert.messageID')=?2
               AND NOT EXISTS (SELECT 1 FROM execution_claims WHERE session_id=?1)
               AND NOT EXISTS (SELECT 1 FROM inbox WHERE session_id=?1)",
            rusqlite::params![id,boundary,now],
        )?;
        if changed != 1 { return Err(anyhow!("The session changed or has pending work")); }
        tx.execute_batch("CREATE TABLE IF NOT EXISTS revert_history (
            checkpoint TEXT NOT NULL, session_id TEXT NOT NULL, seq INTEGER NOT NULL,
            message_id TEXT NOT NULL, created REAL NOT NULL, data TEXT NOT NULL,
            PRIMARY KEY(checkpoint,message_id))")?;
        let checkpoint = crate::util::new_id("rev");
        let args = rusqlite::params![id,seq,checkpoint];
        let saved = tx.execute("INSERT INTO revert_history SELECT ?3,session_id,seq,id,created,data FROM messages WHERE session_id=?1 AND seq>=?2", args)?;
        let removed = tx.execute("DELETE FROM messages WHERE session_id=?1 AND seq>=?2",rusqlite::params![id,seq])?;
        if saved != removed || removed == 0 { return Err(anyhow!("Incomplete revert snapshot")); }
        let event = Self::append_event_in(&tx,id,"session.revert.committed",json!({"sessionID":id,"to":boundary}),1)?;
        tx.commit()?;
        Ok((removed,event))
    }

    /// A consistent transfer snapshot. Assign fresh IDs so importing a divergent copy
    /// cannot replace an OpenCode session or any of its messages.
    pub fn transfer_snapshot(&self, id: &str) -> Result<Value> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let raw: String = tx.query_row("SELECT data FROM sessions WHERE id=?1", [id], |r| r.get(0))?;
        let mut info = parse_json(&raw)?;
        let busy: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM execution_claims WHERE session_id=?1 UNION ALL SELECT 1 FROM inbox WHERE session_id=?1)", [id], |r| r.get(0))?;
        if busy || !info["revert"].is_null() { return Err(anyhow!("Finish the turn, queue and pending revert before exporting")); }
        let mut messages = Vec::new();
        let mut id_map: HashMap<String, String> = HashMap::new();
        {
            let mut stmt = tx.prepare("SELECT data FROM messages WHERE session_id=?1 ORDER BY seq,id")?;
            for row in stmt.query_map([id], |r| r.get::<_, String>(0))? {
                let mut m = parse_json(&row?)?;
                if !crate::api::extra::is_settled(&m) { return Err(anyhow!("Unfinished message: {}", m["id"])); }
                let old_id = m.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
                let new_id = crate::util::new_id("msg");
                if !old_id.is_empty() {
                    id_map.insert(old_id, new_id.clone());
                }
                let fields = m.as_object_mut().ok_or_else(|| anyhow!("Invalid message"))?;
                fields.remove("fake");
                fields.insert("id".into(), new_id.into());
                messages.push(m);
            }
        }
        // Compaction summaries reference the first kept message through `metadata.keepID`; imported messages get
        // fresh IDs, so rewrite that (and any other exact message-ID reference) to the new ID or drop a dangling key.
        for m in &mut messages {
            let is_compaction = m.get("type").and_then(Value::as_str) == Some("compaction");
            if is_compaction
                && let Some(meta) = m.get_mut("metadata").and_then(Value::as_object_mut)
            {
                if meta
                    .get("keepID")
                    .is_some_and(|value| value.as_str().is_some_and(|id| !id_map.contains_key(id)))
                {
                    meta.remove("keepID");
                }
                // Child sessions and background jobs are not part of a session transfer.
                meta.remove("subagents");
                meta.remove("background");
            }
            remap_message_refs(m, &id_map);
        }
        tx.commit()?;
        let fields = info.as_object_mut().ok_or_else(|| anyhow!("Invalid session"))?;
        fields.remove("parentID");
        // A fork points at another session and message boundary that are not part of this transport; keeping it
        // would make the imported copy look attached to a session whose IDs do not exist.
        fields.remove("fork");
        fields.insert("id".into(),crate::util::new_id("ses").into());
        if let Some(Value::String(dir)) = info.pointer_mut("/location/directory") {
            *dir = dir.replace('\\', "/");
        }
        Ok(serde_json::json!({"info":info,"messages":messages}))
    }

    /// Manual archive is reversible; reject the whole preview if any row has changed.
    pub fn archive_selection(&self, selected: &[(String, f64)], restore: bool) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let now = now_ms();
        for (id, revision) in selected {
            let changed = tx.execute(
                "UPDATE sessions SET archived=1-archived, data=CASE WHEN archived=1 THEN json_remove(data,'$.time.archived') ELSE json_set(data,'$.time.archived',?3) END
                 WHERE id=?1 AND updated=?2 AND archived=?4
                 AND NOT EXISTS(SELECT 1 FROM execution_claims WHERE session_id=?1)
                 AND NOT EXISTS(SELECT 1 FROM inbox WHERE session_id=?1)
                 AND NOT EXISTS(SELECT 1 FROM jobs WHERE (session_id=?1 OR child_session_id=?1) AND status='running')",
                rusqlite::params![id, revision, now, restore],
            )?;
            if changed != 1 { return Err(anyhow!("Session changed or busy: {id}. Refresh the selection.")); }
        }
        tx.commit()?;
        Ok(())
    }

    /// All sessions with their message/event footprint in this store, for `/storage`.
    pub fn storage_rows(&self) -> Result<Vec<Value>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT s.id, s.title, s.directory, s.updated,
                    COALESCE((SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id), 0),
                    COALESCE((SELECT SUM(LENGTH(CAST(m.data AS BLOB))) FROM messages m WHERE m.session_id = s.id), 0),
                    COALESCE((SELECT SUM(LENGTH(CAST(e.data AS BLOB))) FROM session_events e WHERE e.session_id = s.id), 0),
                    s.archived, COALESCE((SELECT SUM(LENGTH(CAST(i.data AS BLOB))) FROM inbox i WHERE i.session_id=s.id),0)
             FROM sessions s ORDER BY s.updated DESC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let updated: f64 = row.get(3)?;
                Ok(serde_json::json!({
                    "id": row.get::<_, String>(0)?,
                    "title": row.get::<_, Option<String>>(1)?,
                    "directory": row.get::<_, Option<String>>(2)?,
                    "updated": updated,
                    "messages": row.get::<_, i64>(4)?,
                    "messageBytes": row.get::<_, i64>(5)?,
                    "eventBytes": row.get::<_, i64>(6)?,
                    "archived": row.get::<_, bool>(7)?,
                    "inboxBytes": row.get::<_, i64>(8)?,
                    "source": "native",
                }))
            })?
            .collect::<rusqlite::Result<Vec<Value>>>()?;
        Ok(rows)
    }

    // ---- inbox -----------------------------------------------------------

    pub fn insert_inbox(&self, session_id: &str, item: &Value) -> Result<()> {
        let id = str_field(item, "id").ok_or_else(|| anyhow!("inbox item id is required"))?;
        let created = item_time(item);
        let data = serde_json::to_string(item)?;

        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let seq = next_seq(&tx, "inbox", session_id)?;
        tx.execute(
            "INSERT INTO inbox (id, session_id, seq, created, data) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![id, session_id, seq, created, data],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_inbox(&self, session_id: &str) -> Result<Vec<Value>> {
        let rows: Vec<String> = {
            let conn = self.lock();
            let mut stmt = conn
                .prepare("SELECT data FROM inbox WHERE session_id = ?1 ORDER BY seq ASC, id ASC")?;
            stmt.query_map([session_id], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?
        };
        rows.iter().map(|text| parse_json(text)).collect()
    }

    pub fn remove_inbox(&self, session_id: &str, id: &str) -> Result<bool> {
        let conn = self.lock();
        let removed = conn.execute(
            "DELETE FROM inbox WHERE session_id = ?1 AND id = ?2",
            rusqlite::params![session_id, id],
        )?;
        Ok(removed > 0)
    }

    // ---- durable session events -----------------------------------------

    /// Appends a durable event whose sequence is allocated inside the same transaction, returning the finished
    /// event so callers publish exactly what was stored. Avoids scanning/parsing the whole event log per event.
    pub fn append_durable_event(
        &self,
        session_id: &str,
        event_type: &str,
        data: Value,
        version: i64,
    ) -> Result<Value> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let event = Self::append_event_in(&tx, session_id, event_type, data, version)?;
        tx.commit()?;
        Ok(event)
    }

    fn append_event_in(
        tx: &Connection,
        session_id: &str,
        event_type: &str,
        data: Value,
        version: i64,
    ) -> Result<Value> {
        let seq = next_seq(tx, "session_events", session_id)?;
        let directory: Option<String> = tx
            .query_row(
                "SELECT directory FROM sessions WHERE id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()?;
        let location = directory
            .filter(|dir| !dir.is_empty())
            .map(|dir| serde_json::json!({ "directory": dir }));
        let durable =
            serde_json::json!({ "aggregateID": session_id, "seq": seq, "version": version });
        let event = crate::events::EventBus::make_event(event_type, data, location, Some(durable));
        let created = item_time(&event);
        let text = serde_json::to_string(&event)?;
        tx.execute(
            "INSERT INTO session_events (session_id, seq, created, data) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![session_id, seq, created, text],
        )?;
        Ok(event)
    }

    pub fn last_event_seq(&self, session_id: &str) -> Result<i64> {
        let conn = self.lock();
        Ok(conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM session_events WHERE session_id = ?1",
            [session_id],
            |row| row.get(0),
        )?)
    }

    pub fn session_directory(&self, id: &str) -> Result<Option<String>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                "SELECT directory FROM sessions WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn append_event(&self, session_id: &str, event: &Value) -> Result<i64> {
        let created = item_time(event);
        let data = serde_json::to_string(event)?;

        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let seq = next_seq(&tx, "session_events", session_id)?;
        tx.execute(
            "INSERT INTO session_events (session_id, seq, created, data) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![session_id, seq, created, data],
        )?;
        tx.commit()?;
        Ok(seq)
    }

    pub fn list_events(&self, session_id: &str, after: i64) -> Result<Vec<(i64, Value)>> {
        let rows: Vec<(i64, String)> = {
            let conn = self.lock();
            let mut stmt = conn.prepare(
                "SELECT seq, data FROM session_events WHERE session_id = ?1 AND seq > ?2 ORDER BY seq ASC",
            )?;
            stmt.query_map(rusqlite::params![session_id, after], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<Vec<(i64, String)>>>()?
        };
        rows.into_iter()
            .map(|(seq, text)| Ok((seq, parse_json(&text)?)))
            .collect()
    }

    // ---- key/value -------------------------------------------------------

    pub fn kv_get(&self, key: &str) -> Result<Option<Value>> {
        let value: Option<String> = {
            let conn = self.lock();
            conn.query_row("SELECT value FROM kv WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?
        };
        match value {
            Some(text) => Ok(Some(parse_json(&text)?)),
            None => Ok(None),
        }
    }

    pub fn kv_delete(&self, key: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute("DELETE FROM kv WHERE key=?1", [key])?;
        Ok(())
    }

    pub fn kv_set(&self, key: &str, value: &Value) -> Result<()> {
        let text = serde_json::to_string(value)?;
        let conn = self.lock();
        conn.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![key, text],
        )?;
        Ok(())
    }

    // ---- jobs ------------------------------------------------------------

    pub fn put_job(&self, job: &Value) -> Result<()> {
        let notification_id = str_field(job, "notificationID")
            .or_else(|| str_field(job, "id"))
            .ok_or_else(|| anyhow!("job.notificationID is required"))?;
        let id = str_field(job, "id").unwrap_or(notification_id);
        let session_id =
            str_field(job, "sessionID").ok_or_else(|| anyhow!("job.sessionID is required"))?;
        let child_session_id = str_field(job, "childSessionID");
        let kind = str_field(job, "kind").unwrap_or("");
        let status = str_field(job, "status").unwrap_or("");
        let created = job
            .pointer("/time/created")
            .and_then(Value::as_f64)
            .or_else(|| job.get("created").and_then(Value::as_f64))
            .unwrap_or_else(now_ms);
        let updated = job
            .pointer("/time/updated")
            .and_then(Value::as_f64)
            .or_else(|| job.get("updated").and_then(Value::as_f64))
            .unwrap_or(created);
        let data = serde_json::to_string(job)?;

        let conn = self.lock();
        conn.execute(
            "INSERT INTO jobs (notification_id, id, session_id, child_session_id, kind, status, created, updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(notification_id) DO UPDATE SET
               id = excluded.id,
               session_id = excluded.session_id,
               child_session_id = excluded.child_session_id,
               kind = excluded.kind,
               status = excluded.status,
               created = excluded.created,
               updated = excluded.updated,
               data = excluded.data",
            rusqlite::params![
                notification_id,
                id,
                session_id,
                child_session_id,
                kind,
                status,
                created,
                updated,
                data
            ],
        )?;
        Ok(())
    }

    /// The latest running subagent job for `child_id`, without scanning every job.
    pub fn running_job_for_child(&self, child_id: &str) -> Result<Option<Value>> {
        let data: Option<String> = {
            let conn = self.lock();
            conn.query_row(
                "SELECT data FROM jobs
                  WHERE kind = 'subagent' AND COALESCE(child_session_id, id) = ?1 AND status = 'running'
                  ORDER BY created DESC, notification_id DESC LIMIT 1",
                [child_id],
                |row| row.get(0),
            )
            .optional()?
        };
        match data {
            Some(text) => Ok(Some(parse_json(&text)?)),
            None => Ok(None),
        }
    }

    /// A job by id or notification id, preferring a running row when several periods exist.
    pub fn get_job_by_id_or_notification(&self, id: &str) -> Result<Option<Value>> {
        let data: Option<String> = {
            let conn = self.lock();
            conn.query_row(
                "SELECT data FROM jobs
                  WHERE notification_id = ?1 OR id = ?1
                  ORDER BY CASE WHEN status = 'running' THEN 0 ELSE 1 END, created DESC, notification_id DESC
                  LIMIT 1",
                [id],
                |row| row.get(0),
            )
            .optional()?
        };
        match data {
            Some(text) => Ok(Some(parse_json(&text)?)),
            None => Ok(None),
        }
    }

    pub fn get_job(&self, notification_id: &str) -> Result<Option<Value>> {
        let data: Option<String> = {
            let conn = self.lock();
            conn.query_row(
                "SELECT data FROM jobs WHERE notification_id = ?1",
                [notification_id],
                |row| row.get(0),
            )
            .optional()?
        };
        match data {
            Some(text) => Ok(Some(parse_json(&text)?)),
            None => Ok(None),
        }
    }

    pub fn list_jobs(&self) -> Result<Vec<Value>> {
        let rows: Vec<String> = {
            let conn = self.lock();
            let mut stmt = conn.prepare(
                "SELECT data FROM jobs ORDER BY created ASC, updated ASC, notification_id ASC",
            )?;
            stmt.query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?
        };
        rows.iter().map(|text| parse_json(text)).collect()
    }

    /// Lists jobs with the filters applied in SQL instead of decoding and discarding every row.
    pub fn list_jobs_filtered(&self, filter: &JobQuery) -> Result<Vec<Value>> {
        let mut sql = String::from("SELECT j.data FROM jobs j WHERE 1 = 1");
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(kind) = filter.kind.as_deref().filter(|kind| !kind.is_empty()) {
            args.push(rusqlite::types::Value::Text(kind.to_owned()));
            sql.push_str(&format!(" AND j.kind = ?{}", args.len()));
        }
        if let Some(status) = filter.status.as_deref().filter(|status| !status.is_empty()) {
            args.push(rusqlite::types::Value::Text(status.to_owned()));
            sql.push_str(&format!(" AND j.status = ?{}", args.len()));
        }
        if let Some(session_id) = filter.session_id.as_deref().filter(|id| !id.is_empty()) {
            if filter.descendants {
                args.push(rusqlite::types::Value::Text(session_id.to_owned()));
                let root = args.len();
                args.push(rusqlite::types::Value::Text(session_id.to_owned()));
                let owner_nested = args.len();
                args.push(rusqlite::types::Value::Text(session_id.to_owned()));
                let child_nested = args.len();
                sql.push_str(&format!(
                    " AND (j.session_id = ?{root} OR j.child_session_id = ?{root}
                       OR j.session_id IN (
                            WITH RECURSIVE tree(id) AS (
                              SELECT id FROM sessions WHERE id = ?{owner_nested}
                              UNION
                              SELECT s.id FROM sessions s JOIN tree t ON s.parent_id = t.id
                            ) SELECT id FROM tree)
                       OR j.child_session_id IN (
                            WITH RECURSIVE tree(id) AS (
                              SELECT id FROM sessions WHERE id = ?{child_nested}
                              UNION
                              SELECT s.id FROM sessions s JOIN tree t ON s.parent_id = t.id
                            ) SELECT id FROM tree))"
                ));
            } else {
                args.push(rusqlite::types::Value::Text(session_id.to_owned()));
                sql.push_str(&format!(" AND j.session_id = ?{}", args.len()));
            }
        }
        sql.push_str(" ORDER BY j.created ASC, j.updated ASC, j.notification_id ASC");
        let rows: Vec<String> = {
            let conn = self.lock();
            let mut stmt = conn.prepare(&sql)?;
            stmt.query_map(rusqlite::params_from_iter(args), |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?
        };
        rows.iter().map(|text| parse_json(text)).collect()
    }

    /// Keeps at most `keep_settled` finished job rows, dropping the oldest ones so the table cannot grow without
    /// bound. Running jobs are never pruned. Returns how many rows were removed.
    pub fn prune_settled_jobs(&self, keep_settled: usize) -> Result<usize> {
        let conn = self.lock();
        let removed = conn.execute(
            "DELETE FROM jobs
              WHERE status <> 'running'
                AND notification_id NOT IN (
                  SELECT notification_id FROM jobs
                   WHERE status <> 'running'
                   ORDER BY updated DESC, created DESC, notification_id DESC
                   LIMIT ?1
                )",
            rusqlite::params![keep_settled as i64],
        )?;
        Ok(removed)
    }

    pub fn delete_job(&self, notification_id: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM jobs WHERE notification_id = ?1",
            [notification_id],
        )?;
        Ok(())
    }

    // ---- execution claims ------------------------------------------------

    pub fn put_claim(
        &self,
        session_id: &str,
        owner: &str,
        pid: u32,
        now: f64,
        start_seq: i64,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO execution_claims (session_id, owner, pid, started_at, heartbeat_at, start_seq, attempts)
             VALUES (?1, ?2, ?3, ?4, ?4, ?5, 0)
             ON CONFLICT(session_id) DO UPDATE SET
               owner = excluded.owner,
               pid = excluded.pid,
               heartbeat_at = excluded.heartbeat_at,
               start_seq = excluded.start_seq",
            rusqlite::params![session_id, owner, pid as i64, now, start_seq],
        )?;
        Ok(())
    }

    pub fn get_claim(&self, session_id: &str) -> Result<Option<Value>> {
        let row: Option<(String, i64, f64, f64, i64, i64)> = {
            let conn = self.lock();
            conn.query_row(
                "SELECT owner, pid, started_at, heartbeat_at, start_seq, attempts
                   FROM execution_claims WHERE session_id = ?1",
                [session_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()?
        };
        Ok(row.map(
            |(owner, pid, started_at, heartbeat_at, start_seq, attempts)| {
                claim_json(
                    session_id,
                    &owner,
                    pid,
                    started_at,
                    heartbeat_at,
                    start_seq,
                    attempts,
                )
            },
        ))
    }

    pub fn list_claims(&self) -> Result<Vec<Value>> {
        let rows: Vec<(String, String, i64, f64, f64, i64, i64)> = {
            let conn = self.lock();
            let mut stmt = conn.prepare(
                "SELECT session_id, owner, pid, started_at, heartbeat_at, start_seq, attempts
                   FROM execution_claims ORDER BY started_at ASC, session_id ASC",
            )?;
            stmt.query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(rows
            .into_iter()
            .map(
                |(session_id, owner, pid, started_at, heartbeat_at, start_seq, attempts)| {
                    claim_json(
                        &session_id,
                        &owner,
                        pid,
                        started_at,
                        heartbeat_at,
                        start_seq,
                        attempts,
                    )
                },
            )
            .collect())
    }

    pub fn update_claim_attempts(&self, session_id: &str, attempts: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE execution_claims SET attempts = ?1 WHERE session_id = ?2",
            rusqlite::params![attempts, session_id],
        )?;
        Ok(())
    }

    /// Recreates a claim carrying the attempts already spent, used when a restarted execution resumes. The runner's
    /// next `put_claim` keeps `attempts`, so the restart cap survives further restarts.
    pub fn seed_claim_attempts(
        &self,
        session_id: &str,
        owner: &str,
        pid: u32,
        now: f64,
        start_seq: i64,
        attempts: i64,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO execution_claims (session_id, owner, pid, started_at, heartbeat_at, start_seq, attempts)
             VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6)
             ON CONFLICT(session_id) DO UPDATE SET
               owner = excluded.owner,
               pid = excluded.pid,
               heartbeat_at = excluded.heartbeat_at,
               start_seq = excluded.start_seq,
               attempts = excluded.attempts",
            rusqlite::params![session_id, owner, pid as i64, now, start_seq, attempts],
        )?;
        Ok(())
    }

    pub fn heartbeat_claim(&self, session_id: &str, now: f64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE execution_claims SET heartbeat_at = ?1 WHERE session_id = ?2",
            rusqlite::params![now, session_id],
        )?;
        Ok(())
    }

    pub fn release_claim(&self, session_id: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM execution_claims WHERE session_id = ?1",
            [session_id],
        )?;
        Ok(())
    }

    pub fn clear_stale_claims(&self, owner: &str) -> Result<Vec<Value>> {
        let rows: Vec<(String, String, i64, f64, f64, i64, i64)> = {
            let mut conn = self.lock();
            let tx = conn.transaction()?;
            let rows = {
                let mut stmt = tx.prepare(
                    "SELECT session_id, owner, pid, started_at, heartbeat_at, start_seq, attempts
                       FROM execution_claims WHERE owner <> ?1
                      ORDER BY started_at ASC, session_id ASC",
                )?;
                stmt.query_map([owner], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
            };
            tx.execute("DELETE FROM execution_claims WHERE owner <> ?1", [owner])?;
            tx.commit()?;
            rows
        };
        Ok(rows
            .into_iter()
            .map(
                |(session_id, owner, pid, started_at, heartbeat_at, start_seq, attempts)| {
                    claim_json(
                        &session_id,
                        &owner,
                        pid,
                        started_at,
                        heartbeat_at,
                        start_seq,
                        attempts,
                    )
                },
            )
            .collect())
    }

    // ---- credentials -----------------------------------------------------

    pub fn credential_count(&self) -> Result<i64> {
        let conn = self.lock();
        Ok(conn.query_row("SELECT COUNT(*) FROM credential", [], |row| row.get(0))?)
    }

    pub fn list_credentials(&self) -> Result<Vec<CredentialRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, integration_id, label, value, active, time_created, time_updated
               FROM credential
              ORDER BY active ASC, time_created ASC, id ASC",
        )?;
        let rows = stmt.query_map([], credential_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            let (id, integration_id, label, value, active, time_created, time_updated) = row?;
            let Some(integration_id) = integration_id.filter(|id| !id.is_empty()) else {
                continue;
            };
            out.push(CredentialRow {
                id,
                integration_id,
                label,
                value: parse_json(&value)?,
                active,
                time_created,
                time_updated,
            });
        }
        Ok(out)
    }

    pub fn get_credential(&self, id: &str) -> Result<Option<CredentialRow>> {
        let conn = self.lock();
        let row = conn
            .query_row(
                "SELECT id, integration_id, label, value, active, time_created, time_updated
                   FROM credential WHERE id = ?1",
                [id],
                credential_from_row,
            )
            .optional()?;
        let Some((id, integration_id, label, value, active, time_created, time_updated)) = row
        else {
            return Ok(None);
        };
        let Some(integration_id) = integration_id.filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        Ok(Some(CredentialRow {
            id,
            integration_id,
            label,
            value: parse_json(&value)?,
            active,
            time_created,
            time_updated,
        }))
    }

    /// Creates a credential, applying the active-selection semantics in one transaction.
    pub fn create_credential(
        &self,
        id: &str,
        integration_id: &str,
        label: &str,
        value: &Value,
        activate: Option<bool>,
    ) -> Result<CredentialRow> {
        let now = now_ms();
        let value_text = serde_json::to_string(value)?;
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let current: Option<(String, bool)> = tx
            .query_row(
                "SELECT id, active FROM credential
                  WHERE integration_id = ?1
                  ORDER BY active DESC, time_created DESC, id DESC LIMIT 1",
                [integration_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0)),
            )
            .optional()?;
        let activate = activate != Some(false) || current.is_none();
        if activate {
            tx.execute(
                "UPDATE credential SET active = 0 WHERE integration_id = ?1",
                [integration_id],
            )?;
        } else if let Some((current_id, current_active)) = current {
            if !current_active {
                tx.execute(
                    "UPDATE credential SET active = 1 WHERE id = ?1",
                    [&current_id],
                )?;
            }
        }
        tx.execute(
            "INSERT INTO credential
                (id, integration_id, label, value, connector_id, method_id, active, time_created, time_updated)
             VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5, ?6, ?6)",
            rusqlite::params![
                id,
                integration_id,
                label,
                value_text,
                if activate { 1i64 } else { 0i64 },
                now
            ],
        )?;
        tx.commit()?;
        Ok(CredentialRow {
            id: id.to_string(),
            integration_id: integration_id.to_string(),
            label: label.to_string(),
            value: value.clone(),
            active: activate,
            time_created: now,
            time_updated: now,
        })
    }

    pub fn update_credential_label(&self, id: &str, label: &str) -> Result<bool> {
        let conn = self.lock();
        let updated = conn.execute(
            "UPDATE credential SET label = ?1, time_updated = ?2 WHERE id = ?3 AND label <> ?1",
            rusqlite::params![label, now_ms(), id],
        )?;
        Ok(updated > 0)
    }

    /// Activates a credential. Returns `Some((integrationID, changed))` when it exists.
    pub fn activate_credential(&self, id: &str) -> Result<Option<(String, bool)>> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let row: Option<(Option<String>,)> = tx
            .query_row(
                "SELECT integration_id FROM credential WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?,)),
            )
            .optional()?;
        let Some((Some(integration_id),)) = row else {
            tx.commit()?;
            return Ok(None);
        };
        if integration_id.is_empty() {
            tx.commit()?;
            return Ok(None);
        }
        let current: Option<(String,)> = tx
            .query_row(
                "SELECT id FROM credential
                  WHERE integration_id = ?1
                  ORDER BY active DESC, time_created DESC, id DESC LIMIT 1",
                [&integration_id],
                |row| Ok((row.get(0)?,)),
            )
            .optional()?;
        let changed = current.as_ref().map(|(current,)| current.as_str()) != Some(id)
            || tx.query_row("SELECT active FROM credential WHERE id = ?1", [id], |row| {
                row.get::<_, i64>(0)
            })? == 0;
        if changed {
            tx.execute(
                "UPDATE credential SET active = 0 WHERE integration_id = ?1",
                [&integration_id],
            )?;
            tx.execute(
                "UPDATE credential SET active = 1, time_updated = ?1 WHERE id = ?2",
                rusqlite::params![now_ms(), id],
            )?;
        }
        tx.commit()?;
        Ok(Some((integration_id, changed)))
    }

    /// Deletes a credential, promoting the newest remaining credential for its integration
    /// when the removed one was active.
    pub fn remove_credential(&self, id: &str) -> Result<Option<RemovedCredential>> {
        let now = now_ms();
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let row: Option<(Option<String>,)> = tx
            .query_row(
                "SELECT integration_id FROM credential WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?,)),
            )
            .optional()?;
        let Some((integration_id,)) = row else {
            tx.commit()?;
            return Ok(None);
        };
        let active: Option<(String,)> =
            match integration_id.as_deref().filter(|value| !value.is_empty()) {
                Some(integration_id) => tx
                    .query_row(
                        "SELECT id FROM credential
                      WHERE integration_id = ?1
                      ORDER BY active DESC, time_created DESC, id DESC LIMIT 1",
                        [integration_id],
                        |row| Ok((row.get(0)?,)),
                    )
                    .optional()?,
                None => None,
            };
        tx.execute("DELETE FROM credential WHERE id = ?1", [id])?;
        let integration_id = integration_id.filter(|value| !value.is_empty());
        let was_active =
            integration_id.is_some() && active.as_ref().is_some_and(|(active_id,)| active_id == id);
        if !was_active {
            tx.commit()?;
            return Ok(Some(RemovedCredential {
                integration_id,
                switched: false,
                replacement_id: None,
            }));
        }
        let integration_id = integration_id.expect("active credential has an integration");
        let replacement: Option<(String,)> = tx
            .query_row(
                "SELECT id FROM credential
                  WHERE integration_id = ?1
                  ORDER BY time_created DESC, id DESC LIMIT 1",
                [&integration_id],
                |row| Ok((row.get(0)?,)),
            )
            .optional()?;
        if let Some((replacement_id,)) = &replacement {
            tx.execute(
                "UPDATE credential SET active = 0 WHERE integration_id = ?1",
                [&integration_id],
            )?;
            tx.execute(
                "UPDATE credential SET active = 1, time_updated = ?1 WHERE id = ?2",
                rusqlite::params![now, replacement_id],
            )?;
        }
        tx.commit()?;
        Ok(Some(RemovedCredential {
            integration_id: Some(integration_id),
            switched: true,
            replacement_id: replacement.map(|(id,)| id),
        }))
    }

    // ---- message sequence helpers ---------------------------------------

    pub fn last_message_seq(&self, session_id: &str) -> Result<i64> {
        let conn = self.lock();
        Ok(conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM messages WHERE session_id = ?1",
            [session_id],
            |row| row.get(0),
        )?)
    }

    pub fn last_assistant_message_after(
        &self,
        session_id: &str,
        after_seq: i64,
    ) -> Result<Option<Value>> {
        let data: Option<String> = {
            let conn = self.lock();
            conn.query_row(
                "SELECT data FROM messages
                  WHERE session_id = ?1 AND seq > ?2
                    AND CASE WHEN json_valid(data) THEN
                          COALESCE(json_extract(data, '$.type'), json_extract(data, '$.role'))
                        END = 'assistant'
                  ORDER BY seq DESC, id DESC LIMIT 1",
                rusqlite::params![session_id, after_seq],
                |row| row.get(0),
            )
            .optional()?
        };
        match data {
            Some(text) => Ok(Some(parse_json(&text)?)),
            None => Ok(None),
        }
    }
}

fn claim_json(
    session_id: &str,
    owner: &str,
    pid: i64,
    started_at: f64,
    heartbeat_at: f64,
    start_seq: i64,
    attempts: i64,
) -> Value {
    serde_json::json!({
        "sessionID": session_id,
        "owner": owner,
        "pid": pid,
        "startedAt": started_at,
        "heartbeatAt": heartbeat_at,
        "startSeq": start_seq,
        "attempts": attempts,
    })
}

fn credential_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(String, Option<String>, String, String, bool, f64, f64)> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get::<_, Option<i64>>(4)?.unwrap_or(0) != 0,
        row.get(5)?,
        row.get(6)?,
    ))
}

fn message_seq(conn: &Connection, session_id: &str, message_id: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT seq FROM messages WHERE session_id = ?1 AND id = ?2",
            rusqlite::params![session_id, message_id],
            |row| row.get(0),
        )
        .optional()?)
}

fn parse_json(text: &str) -> Result<Value> {
    serde_json::from_str(text).context("parse stored JSON")
}

fn next_seq(conn: &Connection, table: &str, session_id: &str) -> Result<i64> {
    let sql = format!("SELECT COALESCE(MAX(seq), 0) + 1 FROM {table} WHERE session_id = ?1");
    Ok(conn.query_row(&sql, [session_id], |row| row.get(0))?)
}

fn item_time(value: &Value) -> f64 {
    value
        .pointer("/time/created")
        .and_then(Value::as_f64)
        .or_else(|| value.get("created").and_then(Value::as_f64))
        .unwrap_or_else(now_ms)
}

pub(crate) fn archived_flag(value: &Value) -> i64 {
    let raw = value
        .pointer("/time/archived")
        .or_else(|| value.get("archived"));
    match raw {
        Some(Value::Bool(true)) => 1,
        Some(Value::Number(n)) => {
            if n.as_f64().unwrap_or(0.0) != 0.0 {
                1
            } else {
                0
            }
        }
        _ => 0,
    }
}

fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Baseline fingerprint for a legacy session snapshot; a local read receipt (`time.viewed`) is not a divergence.
fn legacy_digest(mut session: Value, messages: &[Value]) -> Result<String> {
    use sha2::{Digest, Sha256};
    if let Some(time) = session.get_mut("time").and_then(Value::as_object_mut) {
        time.remove("viewed");
    }
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&(session, messages))?)))
}

/// Rewrite string values that are exactly a message ID from the snapshot's old-to-new ID map.
fn remap_message_refs(value: &mut Value, ids: &HashMap<String, String>) {
    match value {
        Value::Object(map) => {
            for item in map.values_mut() {
                remap_message_refs(item, ids);
            }
        }
        Value::Array(items) => {
            for item in items {
                remap_message_refs(item, ids);
            }
        }
        Value::String(text) => {
            if let Some(replacement) = ids.get(text.as_str()) {
                *text = replacement.clone();
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn session(id: &str, updated: f64) -> Value {
        json!({
            "id": id,
            "title": format!("Title {id}"),
            "time": { "created": updated - 10.0, "updated": updated },
            "location": { "directory": "/work" },
            "projectID": "proj_1"
        })
    }

    #[test]
    fn archive_is_atomic_and_export_never_consumes_the_original() {
        let db = Store::open_memory().unwrap();
        for id in ["ses_a", "ses_b"] {
            db.upsert_session(&session(id, 50.)).unwrap();
        }
        let message = json!({"id":"msg_one","type":"user","text":"hello","time":{"created":40}});
        db.insert_message("ses_a", &message).unwrap();
        let mut batch = [("ses_a".into(),50.),("ses_b".into(),49.)];
        assert!(db.archive_selection(&batch,false).is_err());
        assert_eq!(db.get_session("ses_a").unwrap().unwrap(),session("ses_a",50.));
        batch[1].1 = 50.;
        db.archive_selection(&batch,false).unwrap();
        assert!(db.storage_rows().unwrap().iter().all(|r| r["archived"]==true));
        db.archive_selection(&batch,true).unwrap();
        let copy = db.transfer_snapshot("ses_a").unwrap();
        assert_ne!(copy["info"]["id"],"ses_a");
        assert_ne!(copy["messages"][0]["id"],"msg_one");
        assert_eq!(copy["messages"][0]["text"],"hello");
        assert_eq!(db.list_messages("ses_a").unwrap(),vec![message]);
        assert_eq!(db.get_session("ses_a").unwrap().unwrap(),session("ses_a",50.));
        db.insert_inbox("ses_b",&json!({"id":"msg_pending"})).unwrap();
        assert!(db.transfer_snapshot("ses_b").is_err());
        assert!(db.archive_selection(&batch,false).is_err());
        assert!(db.storage_rows().unwrap().iter().all(|r| r["archived"]==false));
    }

    #[test]
    fn transfer_snapshot_remaps_compaction_keep_ids_and_clears_fork() {
        let db = Store::open_memory().unwrap();
        let mut info = session("ses_c", 100.0);
        info["fork"] = json!({"sessionID": "ses_old", "boundary": {"type": "before", "messageID": "msg_old"}});
        db.upsert_session(&info).unwrap();
        db.insert_message("ses_c", &json!({"id":"msg_kept","type":"user","text":"keep","time":{"created":1}}))
            .unwrap();
        db.insert_message(
            "ses_c",
            &json!({
                "id": "msg_follow", "type": "user", "text": "after keep", "time": {"created": 2}
            }),
        )
        .unwrap();
        db.insert_message(
            "ses_c",
            &json!({
                "id": "msg_compact",
                "type": "compaction",
                "status": "completed",
                "reason": "manual",
                "summary": "summary",
                "metadata": {"keepID": "msg_kept", "subagents": ["ses_child"]},
                "time": {"created": 3}
            }),
        )
        .unwrap();
        let copy = db.transfer_snapshot("ses_c").unwrap();
        let kept = &copy["messages"][0]["id"];
        let compaction = &copy["messages"][2];
        assert_ne!(kept, "msg_kept");
        assert_eq!(compaction["metadata"]["keepID"], *kept);
        assert!(copy["info"].get("fork").is_none(), "{}", copy["info"]);
        // A keepID that pointed outside the snapshot is dropped instead of dangling in the destination.
        db.insert_message(
            "ses_c",
            &json!({
                "id": "msg_compact2",
                "type": "compaction",
                "status": "completed",
                "summary": "summary",
                "metadata": {"keepID": "msg_outside"},
                "time": {"created": 4}
            }),
        )
        .unwrap();
        let copy = db.transfer_snapshot("ses_c").unwrap();
        assert!(copy["messages"][3]["metadata"].get("keepID").is_none());
    }

    #[test]
    fn replace_from_legacy_overwrites_divergent_copy_and_resets_baseline() {
        let db = Store::open_memory().unwrap();
        db.upsert_session(&session("ses_sync", 10.0)).unwrap();
        db.insert_message("ses_sync", &json!({"id":"msg_old","type":"user","text":"native branch","time":{"created":1}}))
            .unwrap();
        let fresh_session = json!({
            "id": "ses_sync",
            "title": "Current OpenCode version",
            "time": {"created": 5.0, "updated": 20.0},
            "location": {"directory": "/work"},
            "projectID": "proj_1"
        });
        let fresh_messages = vec![
            json!({"id":"msg_legacy_1","type":"user","text":"first","time":{"created":2}}),
            json!({"id":"msg_legacy_2","type":"user","text":"second","time":{"created":3}}),
        ];
        db.replace_from_legacy("ses_sync", fresh_session.clone(), &fresh_messages).unwrap();
        let listed = db.list_messages("ses_sync").unwrap();
        assert_eq!(listed, fresh_messages);
        let baseline = db.kv_get(&crate::legacy::baseline_key("ses_sync")).unwrap().unwrap();
        let mut newer_session = fresh_session.clone();
        newer_session["title"] = json!("Even newer OpenCode version");
        let newer_messages = vec![
            fresh_messages[0].clone(),
            fresh_messages[1].clone(),
            json!({"id":"msg_legacy_3","type":"user","text":"third","time":{"created":4}}),
        ];
        // The replaced copy is no longer divergent: the normal pull sync accepts the next OpenCode update.
        assert!(db
            .apply_legacy_copy("ses_sync", newer_session, &newer_messages, Some(&baseline))
            .unwrap());
        assert_eq!(db.list_messages("ses_sync").unwrap(), newer_messages);

        // Pending native work blocks replacement instead of losing it.
        db.insert_inbox("ses_sync", &json!({"id":"msg_pending"})).unwrap();
        assert!(db.replace_from_legacy("ses_sync", fresh_session, &fresh_messages).is_err());
    }

    #[test]
    fn open_memory_and_file() {
        let mem = Store::open_memory().unwrap();
        let s = session("ses_mem", 1.0);
        mem.upsert_session(&s).unwrap();
        assert_eq!(mem.get_session("ses_mem").unwrap(), Some(s.clone()));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("opencode.db");
        let file = Store::open(&path).unwrap();
        file.upsert_session(&s).unwrap();
        assert!(path.exists());
        drop(file);
        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.get_session("ses_mem").unwrap(), Some(s));
    }

    #[test]
    fn descendants_and_job_lookups_use_single_indexed_queries() {
        let store = Store::open_memory().unwrap();
        let now = 1.0;
        for (id, parent) in [
            ("ses_root", None),
            ("ses_a", Some("ses_root")),
            ("ses_b", Some("ses_a")),
            ("ses_other", None),
        ] {
            let mut session = session(id, now);
            if let Some(parent) = parent {
                session["parentID"] = json!(parent);
            }
            store.upsert_session(&session).unwrap();
        }
        let mut descendants = store.descendant_ids("ses_root").unwrap();
        descendants.sort();
        assert_eq!(descendants, ["ses_a", "ses_b"]);
        for (notification, child, status, created) in [
            ("msg_run", "ses_a", "completed", 1.0),
            ("msg_next", "ses_a", "running", 2.0),
        ] {
            store
                .put_job(&json!({
                    "id": child,
                    "sessionID": "ses_root",
                    "childSessionID": child,
                    "kind": "subagent",
                    "status": status,
                    "notificationID": notification,
                    "time": { "created": created, "updated": created }
                }))
                .unwrap();
        }
        assert_eq!(
            store.running_job_for_child("ses_a").unwrap().unwrap()["notificationID"],
            json!("msg_next")
        );
        assert_eq!(
            store
                .get_job_by_id_or_notification("msg_run")
                .unwrap()
                .unwrap()["status"],
            json!("completed")
        );
        assert_eq!(
            store.get_job_by_id_or_notification("ses_a").unwrap().unwrap()["notificationID"],
            json!("msg_next")
        );
    }

    #[test]
    fn session_crud_and_filters() {
        let store = Store::open_memory().unwrap();
        let mut a = session("ses_a", 100.0);
        a["location"]["directory"] = json!("/alpha");
        a["projectID"] = json!("p_alpha");
        a["title"] = json!("Fix Login Bug");
        let mut b = session("ses_b", 200.0);
        b["location"]["directory"] = json!("/beta");
        b["projectID"] = json!("p_beta");
        b["time"]["archived"] = json!(300.0);
        let mut child = session("ses_child", 150.0);
        child["parentID"] = json!("ses_a");
        let bare = json!({ "id": "ses_bare" });

        store.upsert_session(&a).unwrap();
        store.upsert_session(&b).unwrap();
        store.upsert_session(&child).unwrap();
        store.upsert_session(&bare).unwrap();
        assert!(store.upsert_session(&json!({ "title": "no id" })).is_err());

        assert_eq!(store.get_session("ses_a").unwrap(), Some(a.clone()));
        assert_eq!(store.get_session("missing").unwrap(), None);

        let default = store.list_sessions(SessionFilter::default()).unwrap();
        assert_eq!(
            default
                .iter()
                .map(|s| s["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["ses_b", "ses_child", "ses_a", "ses_bare"]
        );
        let asc = store
            .list_sessions(SessionFilter {
                order: Some("asc".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(asc.first().unwrap()["id"], json!("ses_bare"));

        let roots = store
            .list_sessions(SessionFilter {
                parent_id: Some(None),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(roots.len(), 3);
        let children = store
            .list_sessions(SessionFilter {
                parent_id: Some(Some("ses_a".to_string())),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(children, vec![child]);

        let archived = store
            .list_sessions(SessionFilter {
                archived: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(archived, vec![b.clone()]);
        let active = store
            .list_sessions(SessionFilter {
                archived: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(active.len(), 3);

        let by_dir = store
            .list_sessions(SessionFilter {
                directory: Some("/alpha".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(by_dir, vec![a.clone()]);
        let by_project = store
            .list_sessions(SessionFilter {
                project: Some("p_beta".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(by_project, vec![b]);

        let found = store
            .list_sessions(SessionFilter {
                search: Some("login".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(found, vec![a.clone()]);
        let literal = store
            .list_sessions(SessionFilter {
                search: Some("%".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert!(literal.is_empty());

        let limited = store
            .list_sessions(SessionFilter {
                limit: Some(2),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(limited.len(), 2);

        let mut updated = a.clone();
        updated["title"] = json!("Renamed");
        store.upsert_session(&updated).unwrap();
        assert_eq!(store.get_session("ses_a").unwrap(), Some(updated));
        assert_eq!(
            store
                .list_sessions(SessionFilter {
                    search: Some("RENAMED".to_string()),
                    ..Default::default()
                })
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn delete_session_removes_related_rows() {
        let store = Store::open_memory().unwrap();
        store.upsert_session(&session("ses_x", 1.0)).unwrap();
        store.upsert_session(&session("ses_y", 2.0)).unwrap();
        store
            .insert_message("ses_x", &json!({ "id": "msg_1", "role": "user" }))
            .unwrap();
        store
            .insert_inbox("ses_x", &json!({ "id": "inb_1" }))
            .unwrap();
        store
            .append_event("ses_x", &json!({ "type": "one" }))
            .unwrap();
        store
            .insert_message("ses_y", &json!({ "id": "msg_2" }))
            .unwrap();

        store.delete_session("ses_x").unwrap();
        assert_eq!(store.get_session("ses_x").unwrap(), None);
        assert!(store.list_messages("ses_x").unwrap().is_empty());
        assert!(store.list_inbox("ses_x").unwrap().is_empty());
        assert!(store.list_events("ses_x", 0).unwrap().is_empty());
        assert_eq!(store.list_messages("ses_y").unwrap().len(), 1);
        assert!(store.get_session("ses_y").unwrap().is_some());
    }

    #[test]
    fn message_ordering_update_and_delete() {
        let store = Store::open_memory().unwrap();
        let first = json!({ "id": "msg_a", "time": { "created": 1.0 }, "text": "one" });
        let second = json!({ "id": "msg_b", "time": { "created": 2.0 }, "text": "two" });
        store.insert_message("ses_1", &first).unwrap();
        store.insert_message("ses_1", &second).unwrap();
        store
            .insert_message("ses_2", &json!({ "id": "msg_other" }))
            .unwrap();

        let list = store.list_messages("ses_1").unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["id"], json!("msg_a"));
        assert_eq!(list[1]["id"], json!("msg_b"));
        assert_eq!(store.list_messages("ses_2").unwrap().len(), 1);

        let edited = json!({ "id": "msg_a", "time": { "created": 1.0 }, "text": "edited" });
        store.update_message("ses_1", &edited).unwrap();
        let list = store.list_messages("ses_1").unwrap();
        assert_eq!(list[0], edited);
        assert_eq!(list[1]["id"], json!("msg_b"));
        assert_eq!(
            store.get_message("ses_1", "msg_a").unwrap(),
            Some(edited.clone())
        );
        assert_eq!(store.get_message("ses_1", "msg_other").unwrap(), None);

        let inserted_by_update = json!({ "id": "msg_c", "text": "three" });
        store.update_message("ses_1", &inserted_by_update).unwrap();
        let list = store.list_messages("ses_1").unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[2]["id"], json!("msg_c"));

        store.delete_messages("ses_1").unwrap();
        assert!(store.list_messages("ses_1").unwrap().is_empty());
        assert_eq!(store.list_messages("ses_2").unwrap().len(), 1);

        assert!(store.insert_message("ses_1", &json!({})).is_err());
    }

    #[test]
    fn inbox_insert_list_remove() {
        let store = Store::open_memory().unwrap();
        let one = json!({ "id": "inb_1", "type": "user", "text": "hi" });
        let two = json!({ "id": "inb_2", "type": "control" });
        let other = json!({ "id": "inb_3" });
        store.insert_inbox("ses_1", &one).unwrap();
        store.insert_inbox("ses_1", &two).unwrap();
        store.insert_inbox("ses_2", &other).unwrap();

        let list = store.list_inbox("ses_1").unwrap();
        assert_eq!(list, vec![one.clone(), two.clone()]);
        assert_eq!(store.list_inbox("ses_2").unwrap(), vec![other]);

        assert!(store.remove_inbox("ses_1", "inb_1").unwrap());
        assert!(!store.remove_inbox("ses_1", "inb_1").unwrap());
        assert!(!store.remove_inbox("ses_2", "inb_1").unwrap());
        assert_eq!(store.list_inbox("ses_1").unwrap(), vec![two]);
    }

    #[test]
    fn events_per_session_seq_and_after() {
        let store = Store::open_memory().unwrap();
        let e1 = json!({ "type": "created" });
        let e2 = json!({ "type": "updated" });
        let e3 = json!({ "type": "other" });

        assert_eq!(store.append_event("ses_1", &e1).unwrap(), 1);
        assert_eq!(store.append_event("ses_1", &e2).unwrap(), 2);
        assert_eq!(store.append_event("ses_2", &e3).unwrap(), 1);
        assert_eq!(store.append_event("ses_1", &e3).unwrap(), 3);

        let all = store.list_events("ses_1", 0).unwrap();
        assert_eq!(all, vec![(1, e1.clone()), (2, e2.clone()), (3, e3)]);
        let after = store.list_events("ses_1", 1).unwrap();
        assert_eq!(after, vec![(2, e2), (3, all[2].1.clone())]);
        let none = store.list_events("ses_1", 99).unwrap();
        assert!(none.is_empty());
        assert_eq!(
            store.list_events("ses_2", 0).unwrap(),
            vec![(1, all[2].1.clone())]
        );
    }

    #[test]
    fn kv_roundtrip() {
        let store = Store::open_memory().unwrap();
        assert_eq!(store.kv_get("missing").unwrap(), None);
        store.kv_set("flag", &json!(true)).unwrap();
        store.kv_set("obj", &json!({ "a": [1, 2, 3] })).unwrap();
        store.kv_set("flag", &json!("updated")).unwrap();
        assert_eq!(store.kv_get("flag").unwrap(), Some(json!("updated")));
        assert_eq!(
            store.kv_get("obj").unwrap(),
            Some(json!({ "a": [1, 2, 3] }))
        );
    }

    #[test]
    fn jobs_crud_persistence_and_ordering() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.db");
        let store = Store::open(&path).unwrap();

        let first = json!({
            "notificationID": "job_n1",
            "id": "job_1",
            "sessionID": "ses_owner",
            "childSessionID": "ses_child",
            "kind": "subagent",
            "status": "running",
            "time": { "created": 10.0, "updated": 20.0 },
            "payload": { "n": 1 }
        });
        let second = json!({
            "id": "job_2",
            "sessionID": "ses_owner",
            "kind": "background",
            "status": "completed",
            "time": { "created": 5.0, "updated": 30.0 }
        });

        store.put_job(&first).unwrap();
        store.put_job(&second).unwrap();
        assert!(store.put_job(&json!({ "id": "job_x" })).is_err());

        let jobs = store.list_jobs().unwrap();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0]["id"], json!("job_2"));
        assert_eq!(jobs[1], first);
        assert_eq!(store.get_job("job_n1").unwrap(), Some(first.clone()));
        // Falls back to `id` when notificationID is absent.
        assert_eq!(store.get_job("job_2").unwrap(), Some(second.clone()));
        assert_eq!(store.get_job("missing").unwrap(), None);

        let updated = json!({
            "notificationID": "job_n1",
            "id": "job_1",
            "sessionID": "ses_owner",
            "childSessionID": "ses_other_child",
            "kind": "subagent",
            "status": "completed",
            "time": { "created": 10.0, "updated": 40.0 },
            "payload": { "n": 2 }
        });
        store.put_job(&updated).unwrap();
        assert_eq!(store.get_job("job_n1").unwrap(), Some(updated.clone()));
        assert_eq!(store.list_jobs().unwrap().len(), 2);

        drop(store);
        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.get_job("job_n1").unwrap(), Some(updated));
        assert_eq!(reopened.get_job("job_2").unwrap(), Some(second.clone()));

        reopened.delete_job("job_n1").unwrap();
        assert_eq!(reopened.get_job("job_n1").unwrap(), None);
        assert_eq!(reopened.list_jobs().unwrap(), vec![second]);
        reopened.delete_job("job_n1").unwrap();
    }

    #[test]
    fn execution_claims_upsert_attempts_heartbeat_release() {
        let store = Store::open_memory().unwrap();
        assert_eq!(store.get_claim("ses_1").unwrap(), None);
        assert!(store.list_claims().unwrap().is_empty());

        store.put_claim("ses_1", "owner_a", 100, 1000.0, 3).unwrap();
        let claim = store.get_claim("ses_1").unwrap().unwrap();
        assert_eq!(
            claim,
            json!({
                "sessionID": "ses_1",
                "owner": "owner_a",
                "pid": 100,
                "startedAt": 1000.0,
                "heartbeatAt": 1000.0,
                "startSeq": 3,
                "attempts": 0
            })
        );

        // Re-claim by another owner updates owner/pid/heartbeat/start_seq but keeps started_at and attempts.
        store.update_claim_attempts("ses_1", 2).unwrap();
        store.put_claim("ses_1", "owner_b", 200, 1500.0, 7).unwrap();
        let claim = store.get_claim("ses_1").unwrap().unwrap();
        assert_eq!(claim["owner"], json!("owner_b"));
        assert_eq!(claim["pid"], json!(200));
        assert_eq!(claim["startedAt"], json!(1000.0));
        assert_eq!(claim["heartbeatAt"], json!(1500.0));
        assert_eq!(claim["startSeq"], json!(7));
        assert_eq!(claim["attempts"], json!(2));

        store.heartbeat_claim("ses_1", 2000.0).unwrap();
        assert_eq!(
            store.get_claim("ses_1").unwrap().unwrap()["heartbeatAt"],
            json!(2000.0)
        );

        store.put_claim("ses_2", "owner_a", 300, 1100.0, 0).unwrap();
        store.put_claim("ses_3", "owner_c", 400, 1200.0, 1).unwrap();
        let claims = store.list_claims().unwrap();
        assert_eq!(claims.len(), 3);
        assert_eq!(claims[0]["sessionID"], json!("ses_1"));
        assert_eq!(claims[1]["sessionID"], json!("ses_2"));
        assert_eq!(claims[2]["sessionID"], json!("ses_3"));

        let stale = store.clear_stale_claims("owner_a").unwrap();
        assert_eq!(stale.len(), 2);
        assert_eq!(stale[0]["sessionID"], json!("ses_1"));
        assert_eq!(stale[0]["owner"], json!("owner_b"));
        assert_eq!(stale[1]["sessionID"], json!("ses_3"));
        assert_eq!(store.get_claim("ses_1").unwrap(), None);
        assert!(store.get_claim("ses_2").unwrap().is_some());
        assert_eq!(store.get_claim("ses_3").unwrap(), None);

        store.release_claim("ses_2").unwrap();
        assert_eq!(store.get_claim("ses_2").unwrap(), None);
        store.release_claim("ses_2").unwrap();
        assert!(store.list_claims().unwrap().is_empty());
    }

    #[test]
    fn message_seq_and_last_assistant_after() {
        let store = Store::open_memory().unwrap();
        assert_eq!(store.last_message_seq("ses_m").unwrap(), 0);
        assert_eq!(
            store.last_assistant_message_after("ses_m", 0).unwrap(),
            None
        );

        let u1 = json!({ "id": "msg_u1", "type": "user", "time": { "created": 1.0 } });
        let a1 = json!({ "id": "msg_a1", "type": "assistant", "time": { "created": 2.0 } });
        let u2 = json!({ "id": "msg_u2", "type": "user", "time": { "created": 3.0 } });
        let a2 = json!({ "id": "msg_a2", "type": "assistant", "time": { "created": 4.0 } });
        store.insert_message("ses_m", &u1).unwrap();
        store.insert_message("ses_m", &a1).unwrap();
        store.insert_message("ses_m", &u2).unwrap();
        store.insert_message("ses_m", &a2).unwrap();
        store
            .insert_message("ses_other", &json!({ "id": "msg_o", "type": "assistant" }))
            .unwrap();

        assert_eq!(store.last_message_seq("ses_m").unwrap(), 4);
        assert_eq!(store.last_message_seq("ses_other").unwrap(), 1);
        assert_eq!(store.last_message_seq("missing").unwrap(), 0);

        assert_eq!(
            store.last_assistant_message_after("ses_m", 0).unwrap(),
            Some(a2.clone())
        );
        assert_eq!(
            store.last_assistant_message_after("ses_m", 2).unwrap(),
            Some(a2.clone())
        );
        assert_eq!(
            store.last_assistant_message_after("ses_m", 4).unwrap(),
            None
        );
        assert_eq!(
            store.last_assistant_message_after("ses_m", 1).unwrap(),
            Some(a2)
        );
        // Only user messages after the assistant: none.
        store
            .insert_message(
                "ses_m",
                &json!({ "id": "msg_u3", "type": "user", "time": { "created": 5.0 } }),
            )
            .unwrap();
        assert_eq!(
            store.last_assistant_message_after("ses_m", 4).unwrap(),
            None
        );
        assert_eq!(
            store.last_assistant_message_after("ses_other", 0).unwrap(),
            Some(json!({ "id": "msg_o", "type": "assistant" }))
        );
    }

    #[test]
    fn message_pages_respect_limit_order_and_type() {
        let store = Store::open_memory().unwrap();
        for i in 1..=6 {
            let kind = if i % 2 == 0 { "assistant" } else { "user" };
            store
                .insert_message(
                    "ses_page",
                    &json!({
                        "id": format!("msg_{i}"),
                        "type": kind,
                        "time": { "created": i as f64 },
                    }),
                )
                .unwrap();
        }
        let newest = store
            .list_messages_page("ses_page", Some(3), true, None)
            .unwrap();
        let ids: Vec<&str> = newest.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, ["msg_6", "msg_5", "msg_4"]);

        let oldest = store
            .list_messages_page("ses_page", Some(2), false, None)
            .unwrap();
        let ids: Vec<&str> = oldest.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, ["msg_1", "msg_2"]);

        let filtered = store
            .list_messages_page("ses_page", Some(2), true, Some("assistant"))
            .unwrap();
        let ids: Vec<&str> = filtered.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, ["msg_6", "msg_4"]);

        // Cursor pages move relative to a pivot message in the requested order.
        let head = store
            .list_messages_cursor("ses_page", true, None, 2, None)
            .unwrap();
        let ids: Vec<&str> = head.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, ["msg_6", "msg_5"]);
        let older = store
            .list_messages_cursor("ses_page", true, Some(("msg_5", true)), 2, None)
            .unwrap();
        let ids: Vec<&str> = older.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, ["msg_4", "msg_3"]);
        let newer = store
            .list_messages_cursor("ses_page", true, Some(("msg_5", false)), 5, None)
            .unwrap();
        let ids: Vec<&str> = newer.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, ["msg_6"]);
        let asc = store
            .list_messages_cursor("ses_page", false, Some(("msg_4", false)), 5, None)
            .unwrap();
        let ids: Vec<&str> = asc.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, ["msg_1", "msg_2", "msg_3"]);
        let filtered_cursor = store
            .list_messages_cursor("ses_page", true, Some(("msg_4", true)), 5, Some("assistant"))
            .unwrap();
        let ids: Vec<&str> = filtered_cursor
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        assert_eq!(ids, ["msg_2"]);

        assert!(
            store
                .has_messages_relative("ses_page", true, true, "msg_3", None)
                .unwrap()
        );
        assert!(
            !store
                .has_messages_relative("ses_page", true, true, "msg_1", None)
                .unwrap()
        );
        assert!(
            !store
                .has_messages_relative("ses_page", true, false, "msg_6", None)
                .unwrap()
        );
        assert!(
            store
                .has_messages_relative("ses_page", false, false, "msg_4", None)
                .unwrap()
        );
        assert!(
            !store
                .has_messages_relative("ses_page", false, false, "msg_1", None)
                .unwrap()
        );
    }
}
