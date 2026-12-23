//! SQLite persistence layer: sessions, messages, inbox, durable events and a small KV store.
//!
//! Wire JSON values are stored verbatim as TEXT blobs next to the few index columns the
//! server queries on (directory, project, parent, archived, title, timestamps, ordering seq).

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension, params_from_iter};
use serde_json::Value;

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
"#;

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

    pub fn open_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.busy_timeout(Duration::from_millis(5000))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // ---- sessions --------------------------------------------------------

    pub fn upsert_session(&self, session: &Value) -> Result<()> {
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

        let conn = self.lock();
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

    pub fn delete_messages(&self, session_id: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute("DELETE FROM messages WHERE session_id = ?1", [session_id])?;
        Ok(())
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
        let seq = next_seq(&tx, "session_events", session_id)?;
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
        tx.commit()?;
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

fn archived_flag(value: &Value) -> i64 {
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
}
