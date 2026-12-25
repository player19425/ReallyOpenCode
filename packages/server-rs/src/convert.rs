//! Conversion back to the original OpenCode database and storage maintenance.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

fn legacy_path() -> PathBuf {
    crate::service::paths_from_env().data.join("opencode.db")
}

fn backups_dir() -> PathBuf {
    let dir = crate::service::paths_from_env().data.join("backups");
    let _ = fs::create_dir_all(&dir);
    dir
}

fn timestamp_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn as_json(value: Option<&Value>) -> Option<String> {
    value.filter(|v| !v.is_null()).map(|v| v.to_string())
}

pub fn backup(name: &str, data: &Value) -> String {
    let path = backups_dir().join(name);
    let _ = fs::write(&path, serde_json::to_vec_pretty(data).unwrap_or_default());
    path.to_string_lossy().into_owned()
}

/// Converts a native session and its messages back into the original OpenCode database.
pub fn convertback(session: &Value, messages: &[Value], overwrite: bool) -> Result<Value, String> {
    let path = legacy_path();
    if !path.exists() {
        return Err("OpenCode database not found".to_string());
    }
    let id = session
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "session.id missing".to_string())?
        .to_string();
    let mut conn = Connection::open(&path).map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(10)).ok();
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM session_v2 WHERE id = ?1)",
            [&id],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|e| e.to_string())?
        != 0;
    if exists && !overwrite {
        return Err("EXISTS: session already exists in OpenCode".to_string());
    }
    let directory = session
        .pointer("/location/directory")
        .or_else(|| session.get("directory"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let project_id = session
        .get("projectID")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            conn.query_row(
                "SELECT project_id FROM session_v2 WHERE directory = ?1 LIMIT 1",
                [&directory],
                |row| row.get::<_, String>(0),
            )
            .ok()
        })
        .unwrap_or_else(|| "global".to_string());
    let now = timestamp_ms();
    let time = |key: &str| -> Option<i64> {
        session
            .pointer(&format!("/time/{key}"))
            .and_then(Value::as_f64)
            .map(|v| v as i64)
    };
    let tokens = session.get("tokens").cloned().unwrap_or(Value::Null);
    let token = |key: &str| -> f64 {
        tokens.get(key).and_then(Value::as_f64).unwrap_or(0.0)
    };
    let cache = tokens.get("cache").cloned().unwrap_or(Value::Null);
    let slug = session
        .get("slug")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("chat-{}", &id[id.len().saturating_sub(6)..]));
    let model = as_json(session.get("model"));
    let metadata = as_json(session.get("metadata"));
    let permission = as_json(session.get("permissions"));
    let revert = as_json(session.get("revert"));
    let backup_path = backup(
        &format!("convertback-{id}-{now}.json"),
        &json!({ "session": session, "messages": messages }),
    );
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM session_part WHERE session_id = ?1", [&id])
        .map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM session_message WHERE session_id = ?1", [&id])
        .map_err(|e| e.to_string())?;
    tx.execute(
        "INSERT OR REPLACE INTO session_v2 (
            id, project_id, parent_id, slug, directory, path, title, version, share_url,
            metadata, cost, tokens_input, tokens_output, tokens_reasoning, tokens_cache_read, tokens_cache_write,
            revert, permission, agent, model, time_created, time_updated, time_compacting, time_archived,
            time_suspended, resume_attempts, time_idle, time_viewed, idle_outcome, time_busy
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                  ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, NULL, 0, ?24, ?25, ?26, ?27)",
        params![
            id,
            project_id,
            session.get("parentID").and_then(Value::as_str),
            slug,
            directory,
            session.get("path").and_then(Value::as_str).unwrap_or(""),
            session.get("title").and_then(Value::as_str),
            session.get("version").and_then(Value::as_str).unwrap_or("2.5.1"),
            metadata,
            session.get("cost").and_then(Value::as_f64).unwrap_or(0.0),
            token("input") as i64,
            token("output") as i64,
            token("reasoning") as i64,
            cache.get("read").and_then(Value::as_f64).unwrap_or(0.0) as i64,
            cache.get("write").and_then(Value::as_f64).unwrap_or(0.0) as i64,
            revert,
            permission,
            session.get("agent").and_then(Value::as_str),
            model,
            time("created").unwrap_or(now),
            time("updated").unwrap_or(now),
            time("compacting"),
            time("archived"),
            time("idle"),
            time("viewed"),
            session.get("outcome").and_then(Value::as_str),
            time("busy"),
        ],
    )
    .map_err(|e| e.to_string())?;
    for (index, message) in messages.iter().enumerate() {
        let message_id = message
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "message.id missing".to_string())?
            .to_string();
        let kind = message
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .to_string();
        let created = message
            .pointer("/time/created")
            .and_then(Value::as_f64)
            .map(|v| v as i64)
            .unwrap_or(now);
        let updated = message
            .pointer("/time/completed")
            .or_else(|| message.pointer("/time/updated"))
            .and_then(Value::as_f64)
            .map(|v| v as i64)
            .unwrap_or(created);
        let mut data = message.clone();
        if let Some(object) = data.as_object_mut() {
            object.remove("id");
            object.remove("type");
            object.remove("fake");
            if kind == "assistant" {
                object.remove("content");
                object.insert("content".into(), json!([]));
            }
        }
        let parts: Vec<Value> = if kind == "assistant" {
            message
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        tx.execute(
            "INSERT OR REPLACE INTO session_message (id, session_id, type, seq, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                message_id,
                id,
                kind,
                (index as i64) + 1,
                created,
                updated,
                data.to_string()
            ],
        )
        .map_err(|e| e.to_string())?;
        for (ordinal, part) in parts.iter().enumerate() {
            let part_type = part.get("type").and_then(Value::as_str).unwrap_or("text");
            let call_id = if part_type == "tool" {
                part.get("id").and_then(Value::as_str)
            } else {
                None
            };
            let pc = part
                .pointer("/time/created")
                .and_then(Value::as_f64)
                .map(|v| v as i64)
                .unwrap_or(created);
            let pu = part
                .pointer("/time/completed")
                .and_then(Value::as_f64)
                .map(|v| v as i64)
                .unwrap_or(pc);
            tx.execute(
                "INSERT OR REPLACE INTO session_part
                    (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    message_id,
                    id,
                    ordinal as i64,
                    part_type,
                    call_id,
                    pc,
                    pu,
                    part.to_string()
                ],
            )
            .map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(json!({ "sessionID": id, "messages": messages.len(), "backup": backup_path }))
}

/// Legacy OpenCode storage: DB/WAL sizes and the biggest recent sessions with their message footprint.
pub fn legacy_storage() -> Result<Value, String> {
    let path = legacy_path();
    let mut total = 0u64;
    for suffix in ["", "-wal", "-shm"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        if let Ok(meta) = fs::metadata(PathBuf::from(p)) {
            total += meta.len();
        }
    }
    let conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT s.id, s.title, s.directory, s.time_updated,
                    (SELECT COUNT(*) FROM session_message m WHERE m.session_id = s.id),
                    (SELECT COALESCE(SUM(LENGTH(CAST(m.data AS BLOB))), 0) FROM session_message m WHERE m.session_id = s.id),
                    (SELECT COALESCE(SUM(LENGTH(CAST(p.data AS BLOB))), 0) FROM session_part p WHERE p.session_id = s.id)
             FROM session_v2 s ORDER BY s.time_updated DESC LIMIT 500",
        )
        .map_err(|e| e.to_string())?;
    let rows: Vec<Value> = stmt
        .query_map([], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "title": row.get::<_, Option<String>>(1)?,
                "directory": row.get::<_, Option<String>>(2)?,
                "updated": row.get::<_, Option<i64>>(3)?,
                "messages": row.get::<_, i64>(4)?,
                "messageBytes": row.get::<_, i64>(5)?,
                "partBytes": row.get::<_, i64>(6)?,
                "source": "legacy",
            }))
        })
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .collect();
    Ok(json!({ "bytes": total, "sessions": rows }))
}

/// Deletes sessions from the original OpenCode DB (manual `/storage` action), backing them up first.
pub fn legacy_delete(ids: &[String]) -> Result<Value, String> {
    if ids.is_empty() {
        return Ok(json!({ "deleted": 0 }));
    }
    let path = legacy_path();
    let mut conn = Connection::open(&path).map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(10)).ok();
    let mut backup_data = Vec::new();
    for id in ids {
        let session: Option<String> = conn
            .query_row(
                "SELECT json_object('id', id, 'title', title, 'directory', directory) FROM session_v2 WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .ok();
        if let Some(session) = session {
            backup_data.push(json!({ "id": id, "session": session }));
        }
    }
    let backup_path = backup(
        &format!("storage-legacy-{}.json", timestamp_ms()),
        &Value::Array(backup_data),
    );
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let mut deleted = 0;
    for id in ids {
        tx.execute("DELETE FROM session_part WHERE session_id = ?1", [id])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM session_message WHERE session_id = ?1", [id])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM session_inbox WHERE session_id = ?1", [id])
            .map_err(|e| e.to_string())?;
        let n = tx
            .execute("DELETE FROM session_v2 WHERE id = ?1", [id])
            .map_err(|e| e.to_string())?;
        deleted += n;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(json!({ "deleted": deleted, "backup": backup_path }))
}
