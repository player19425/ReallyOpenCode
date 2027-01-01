//! Read-only TypeScript storage reporting and JSON backups.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

pub fn legacy_path() -> PathBuf {
    crate::service::paths_from_env().data.join("opencode.db")
}

fn backups_dir() -> PathBuf {
    crate::service::paths_from_env().data.join("backups")
}

/// Writes a JSON backup, returning an error (rather than silently succeeding) when it cannot be persisted.
pub fn backup(name: &str, data: &Value) -> Result<String, String> {
    backup_at(&backups_dir(), name, data)
}

fn backup_at(dir: &Path, name: &str, data: &Value) -> Result<String, String> {
    if Path::new(name).file_name() != Some(name.as_ref()) || !name.ends_with(".json") {
        return Err("invalid JSON backup name".into());
    }
    fs::create_dir_all(dir)
        .map_err(|e| format!("cannot create backup directory {}: {e}", dir.display()))?;
    let path = dir.join(name);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&path).map_err(|e| format!("cannot create backup {}: {e}", path.display()))?;
    let mut writer = std::io::BufWriter::new(file);
    let result = serde_json::to_writer(&mut writer, data).map_err(std::io::Error::other)
        .and_then(|_| writer.flush()).and_then(|_| writer.get_ref().sync_all());
    if let Err(error) = result {
        drop(writer);
        let _ = fs::remove_file(&path);
        return Err(format!("cannot write backup {}: {error}", path.display()));
    }
    Ok(path.to_string_lossy().into_owned())
}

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
    // Counts only: the covering `(session_id, seq)` index answers them quickly even on multi-GB databases.
    // Summing message/part content for every session scanned the whole file and made `/storage` hang for minutes,
    // so those byte sizes are computed on demand by `legacy_session_footprint`.
    let mut stmt = conn
        .prepare(
            "SELECT s.id, s.title, s.directory, s.time_updated,
                    (SELECT COUNT(*) FROM session_message m WHERE m.session_id = s.id)
             FROM session_v2 s ORDER BY s.time_updated DESC",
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
                "source": "legacy",
            }))
        })
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<_>>()
        .map_err(|e| e.to_string())?;
    Ok(json!({ "bytes": total, "sessions": rows }))
}

/// Byte footprint for one legacy session. Reading every transcript's content is only done when the user selects
/// that chat, never while listing `/storage`.
pub fn legacy_session_footprint(id: &str) -> Result<Value, String> {
    let conn = Connection::open_with_flags(
        &legacy_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT (SELECT COUNT(*) FROM session_message m WHERE m.session_id = s.id),
                    (SELECT COALESCE(SUM(LENGTH(CAST(m.data AS BLOB))), 0) FROM session_message m
                     WHERE m.session_id = s.id),
                    (SELECT COALESCE(SUM(LENGTH(CAST(p.data AS BLOB))), 0) FROM session_message m
                     JOIN session_part p ON p.message_id = m.id WHERE m.session_id = s.id)
             FROM session_v2 s WHERE s.id = ?1",
        )
        .map_err(|e| e.to_string())?;
    let row = stmt
        .query_row([id], |row| {
            Ok(json!({
                "id": id,
                "messages": row.get::<_, i64>(0)?,
                "messageBytes": row.get::<_, i64>(1)?,
                "partBytes": row.get::<_, i64>(2)?,
            }))
        })
        .optional()
        .map_err(|e| e.to_string())?;
    row.ok_or_else(|| format!("OpenCode session not found: {id}"))
}
