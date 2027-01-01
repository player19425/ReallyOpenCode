//! Small shared helpers: IDs, timestamps, JSON helpers.

use std::time::{SystemTime, UNIX_EPOCH};

/// Milliseconds since the Unix epoch as `f64`, the wire format for every `created`/`updated` field.
pub fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

/// A prefixed, sortable-enough unique ID: `<prefix>_<hex>`.
pub fn new_id(prefix: &str) -> String {
    let id = uuid::Uuid::new_v4();
    let mut bytes = *id.as_bytes();
    // Keep the full 128 bits but encode lowercase hex without dashes.
    let mut out = String::with_capacity(prefix.len() + 1 + 32);
    out.push_str(prefix);
    out.push('_');
    for b in bytes.iter_mut() {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

/// Unique ID built from a short base62-ish random suffix (used for tokens and pairing codes).
pub fn random_token(len: usize) -> String {
    use rand::Rng;
    use rand::distributions::Alphanumeric;
    rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(len)
        .map(char::from)
        .collect()
}

/// Current working directory as an absolute path.
pub fn cwd() -> std::path::PathBuf {
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
}

/// Remove the Windows verbatim (`\\?\`) prefix that `std::fs::canonicalize` adds, so paths look like the
/// TypeScript server's (`C:\...` instead of `\\?\C:\...`).
pub fn clean_path(path: std::path::PathBuf) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            if rest.as_bytes().get(1) == Some(&b':') {
                return std::path::PathBuf::from(rest);
            }
        }
    }
    path
}

/// Hide the console window a Windows child process would otherwise open (MCP servers, shells, git helpers).
#[cfg(windows)]
pub fn hide_console(command: &mut tokio::process::Command) {
    use std::os::windows::process::CommandExt;
    command.as_std_mut().creation_flags(0x0800_0000);
}

#[cfg(not(windows))]
pub fn hide_console(_command: &mut tokio::process::Command) {}

#[cfg(windows)]
pub fn hide_console_std(command: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    command.creation_flags(0x0800_0000);
}

#[cfg(not(windows))]
pub fn hide_console_std(_command: &mut std::process::Command) {}

/// Return a JSON value's string field if it is a string.
pub fn str_field<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(|v| v.as_str())
}

/// Like JavaScript's `JSON.stringify`, write whole finite numbers as integer JSON tokens instead of `123.0`.
/// Clients such as the OpenCode mobile app decode timestamps and IDs into integer types and reject a fractional
/// token even when its value is integral; TypeScript emits integers for the same values.
pub fn normalize_json_numbers(value: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Number(number) => {
            if let Some(float) = number.as_f64()
                && float.is_finite()
                && float.fract() == 0.0
                && float.abs() <= 9_007_199_254_740_991.0
            {
                Value::Number(serde_json::Number::from(float as i64))
            } else {
                Value::Number(number)
            }
        }
        Value::Array(items) => {
            Value::Array(items.into_iter().map(normalize_json_numbers).collect())
        }
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, normalize_json_numbers(value)))
                .collect(),
        ),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_numbers_serialize_as_integers_like_javascript() {
        let value = serde_json::json!({
            "time": { "updated": 1_798_744_032_343.0, "idle": 0.0 },
            "temperature": 0.35,
            "count": 3.0,
            "items": [1.0, 2.5]
        });
        let normalized = normalize_json_numbers(value);
        assert_eq!(normalized["time"]["updated"].to_string(), "1798744032343");
        assert_eq!(normalized["time"]["idle"].to_string(), "0");
        assert_eq!(normalized["temperature"].to_string(), "0.35");
        assert_eq!(normalized["count"].to_string(), "3");
        assert_eq!(normalized["items"][0].to_string(), "1");
        assert_eq!(normalized["items"][1].to_string(), "2.5");
    }
}
