//! Background-service support: XDG paths, channel file names, service config, registration files and
//! the watcher interval, matching `packages/cli-rs/crates/local` and the TypeScript client.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The application directory name under each XDG root.
pub const APP: &str = "opencode";
/// The channel when `OPENCODE_CHANNEL` is unset.
pub const DEFAULT_CHANNEL: &str = "latest";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServicePaths {
    pub home: PathBuf,
    pub state: PathBuf,
    pub config: PathBuf,
    pub data: PathBuf,
}

/// Resolves the service directories from the environment like `opencode_local::paths::Paths`.
/// Empty XDG values count as unset; `OPENCODE_CONFIG_DIR` replaces only config;
/// `OPENCODE_TEST_HOME` overrides only the home directory.
pub fn paths_from_env() -> ServicePaths {
    let set = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let home = home_dir().unwrap_or_else(std::env::temp_dir);
    let root = |name: &str, fallback: &[&str]| {
        let base = set(name).unwrap_or_else(|| {
            fallback
                .iter()
                .fold(home.clone(), |path, part| path.join(part))
        });
        base.join(APP)
    };
    let data = root("XDG_DATA_HOME", &[".local", "share"]);
    let state = root("XDG_STATE_HOME", &[".local", "state"]);
    let config =
        set("OPENCODE_CONFIG_DIR").unwrap_or_else(|| root("XDG_CONFIG_HOME", &[".config"]));
    let effective_home = std::env::var_os("OPENCODE_TEST_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.clone());
    ServicePaths {
        home: effective_home,
        state,
        config,
        data,
    }
}

fn home_dir() -> Option<PathBuf> {
    let order: [&str; 2] = if cfg!(windows) {
        ["USERPROFILE", "HOME"]
    } else {
        ["HOME", "USERPROFILE"]
    };
    order
        .iter()
        .find_map(|name| std::env::var_os(name).filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

/// The channel selected by `OPENCODE_CHANNEL` (defaults to `latest`).
pub fn channel_from_env() -> String {
    std::env::var_os("OPENCODE_CHANNEL")
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| DEFAULT_CHANNEL.to_string())
}

fn shared_channel(channel: &str) -> bool {
    matches!(channel, "latest" | "dev" | "beta" | "next")
}

/// `service.json` for the shared channels, else `service-<channel>.json` with each UTF-16 unit
/// outside `[a-zA-Z0-9._-]` replaced by `-`.
pub fn filename(channel: &str) -> String {
    if shared_channel(channel) {
        return "service.json".to_string();
    }
    let safe: String = channel
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c.to_string()
            } else {
                "-".repeat(c.len_utf16())
            }
        })
        .collect();
    format!("service-{safe}.json")
}

pub fn registration_file(paths: &ServicePaths, channel: &str) -> PathBuf {
    paths.state.join(filename(channel))
}

pub fn service_config_file(paths: &ServicePaths, channel: &str) -> PathBuf {
    paths.config.join(filename(channel))
}

/// The service's default port. Windows moves ports at or above `0x8000` into the `0x7000` block,
/// keeping the low 12 bits.
pub fn default_port(channel: &str, windows: bool) -> u16 {
    let port = channel_port(channel);
    if windows && port >= 0x8000 {
        return 0x7000 | (port & 0xfff);
    }
    port
}

fn channel_port(channel: &str) -> u16 {
    if shared_channel(channel) {
        return 0xc0de;
    }
    if channel == "local" {
        return 0xc0df;
    }
    let prefix = u32::from_str_radix(&sha1_hex(channel.as_bytes())[..8], 16).expect("sha1 hex");
    (10_000 + prefix % 50_000) as u16
}

/// Formats a service URL, mapping wildcard binds to loopback and bracketing IPv6 hosts.
pub fn service_url(hostname: &str, port: u16) -> String {
    let host = match hostname {
        "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        other => other,
    };
    if host.contains(':') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    }
}

/// Generates a service password: 32 random bytes, base64url without padding.
pub fn generate_password() -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

/// The registration check interval: 5 s, or `OPENCODE_SERVICE_REGISTRATION_INTERVAL_MS` when
/// `OPENCODE_TEST_HOME` is set and the value is a positive finite number.
pub fn registration_check_interval() -> Duration {
    let testing = std::env::var_os("OPENCODE_TEST_HOME").is_some_and(|value| !value.is_empty());
    if testing {
        if let Ok(raw) = std::env::var("OPENCODE_SERVICE_REGISTRATION_INTERVAL_MS") {
            if let Ok(ms) = raw.parse::<f64>() {
                if ms.is_finite() && ms > 0.0 {
                    return Duration::from_secs_f64(ms / 1000.0);
                }
            }
        }
    }
    Duration::from_secs(5)
}

#[derive(Debug, Clone, Default)]
pub struct ServiceConfig {
    pub disabled: Option<bool>,
    pub hostname: Option<String>,
    pub port: Option<u16>,
    pub password: Option<String>,
    pub env: Vec<(String, String)>,
    /// The secret OpenTunnel route while remote access is on.
    pub remote_route: Option<String>,
}

/// Reads the per-channel service config. A missing file is defaults; an unreadable or invalid file
/// logs a warning and uses defaults instead of failing.
pub fn read_service_config(file: &Path) -> ServiceConfig {
    let text = match fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return ServiceConfig::default(),
        Err(error) => {
            tracing::warn!(path = %file.display(), %error, "failed to read service config; using defaults");
            return ServiceConfig::default();
        }
    };
    match parse_service_config(&text) {
        Ok(config) => config,
        Err(issue) => {
            tracing::warn!(path = %file.display(), issue = %issue, "invalid service config; using defaults");
            ServiceConfig::default()
        }
    }
}

fn parse_service_config(text: &str) -> Result<ServiceConfig, String> {
    // PowerShell's `Set-Content -Encoding utf8` and Notepad write a UTF-8 BOM; tolerate it like the TS JSON parser.
    let text = text.trim_start_matches('\u{feff}');
    let value: Value =
        serde_json::from_str(text).map_err(|_| "Expected a valid JSON string".to_string())?;
    let Value::Object(map) = value else {
        return Err("Expected object".to_string());
    };
    let mut config = ServiceConfig::default();
    if let Some(value) = map.get("disabled") {
        config.disabled = Some(value.as_bool().ok_or("Expected boolean at disabled")?);
    }
    if let Some(value) = map.get("hostname") {
        config.hostname = Some(
            value
                .as_str()
                .ok_or("Expected string at hostname")?
                .to_string(),
        );
    }
    if let Some(value) = map.get("port") {
        let port = value.as_f64().ok_or("Expected number at port")?;
        if port.fract() != 0.0 || !(1.0..=65535.0).contains(&port) {
            return Err("Invalid port".to_string());
        }
        config.port = Some(port as u16);
    }
    if let Some(value) = map.get("password") {
        config.password = Some(
            value
                .as_str()
                .ok_or("Expected string at password")?
                .to_string(),
        );
    }
    if let Some(value) = map.get("cors") {
        let array = value.as_array().ok_or("Expected array at cors")?;
        if array.iter().any(|item| !item.is_string()) {
            return Err("Expected string in cors".to_string());
        }
    }
    if let Some(value) = map.get("env") {
        let object = value.as_object().ok_or("Expected object at env")?;
        for (key, value) in object {
            let value = value
                .as_str()
                .ok_or_else(|| format!("Expected string at env[{key}]"))?;
            config.env.push((key.clone(), value.to_string()));
        }
    }
    if let Some(value) = map.get("remote") {
        match value {
            // A legacy `remote: true` has no route yet; remote access stays off until the client repairs it.
            Value::Bool(_) => {}
            Value::Object(object) => {
                if let Some(route) = object.get("route") {
                    config.remote_route = Some(
                        route
                            .as_str()
                            .ok_or("Expected string at remote.route")?
                            .to_string(),
                    );
                }
            }
            _ => return Err("Expected object at remote".to_string()),
        }
    }
    Ok(config)
}

/// Persists `password` into the service config JSON, preserving any other fields, mode 0600 on Unix.
pub fn persist_service_password(file: &Path, password: &str) -> io::Result<()> {
    let mut map = match fs::read_to_string(file) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        },
        Err(_) => serde_json::Map::new(),
    };
    map.insert("password".to_string(), Value::String(password.to_string()));
    let body = serde_json::to_string_pretty(&Value::Object(map))
        .expect("service config serializes")
        + "\n";
    write_atomic(file, &std::process::id().to_string(), &body)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Registration {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub url: String,
    pub pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

impl Registration {
    /// Parses registration text like the TypeScript decoder: `url` a string, `pid` a positive
    /// integer (`3.0` counts), optional fields absent or strings (`null` fails).
    pub fn parse(text: &str) -> Option<Self> {
        let value: serde_json::Map<String, Value> = serde_json::from_str(text).ok()?;
        let optional = |key: &str| match value.get(key) {
            None => Some(None),
            Some(Value::String(text)) => Some(Some(text.clone())),
            Some(_) => None,
        };
        let pid = value
            .get("pid")?
            .as_f64()
            .filter(|pid| pid.fract() == 0.0 && *pid > 0.0 && *pid <= f64::from(u32::MAX))?;
        Some(Self {
            id: optional("id")?,
            version: optional("version")?,
            url: value.get("url")?.as_str()?.to_string(),
            pid: pid as u32,
            password: optional("password")?,
        })
    }
}

/// Reads a registration file; missing, corrupt, or invalid files are `None`.
pub fn read_registration(file: &Path) -> Option<Registration> {
    Registration::parse(&fs::read_to_string(file).ok()?)
}

/// Atomically writes a registration file: temp `<file>.<id>.tmp`, compact JSON, mode 0600 on Unix,
/// rename with retries (20 x 10 ms on Windows).
pub fn write_registration(file: &Path, registration: &Registration) -> io::Result<()> {
    let body = serde_json::to_string(registration).map_err(io::Error::other)?;
    let id = registration.id.as_deref().unwrap_or("service");
    write_temp_and_rename(file, id, &body)
}

/// Compares two registrations including all fields.
pub fn registrations_match(a: &Registration, b: &Registration) -> bool {
    a.id == b.id
        && a.version == b.version
        && a.url == b.url
        && a.pid == b.pid
        && a.password == b.password
}

/// The registration this process owns, at `file`.
#[derive(Debug, Clone)]
pub struct ServiceRegistration {
    pub file: PathBuf,
    pub owned: Registration,
}

impl ServiceRegistration {
    /// Whether the file still holds exactly our registration.
    pub fn is_ours(&self) -> bool {
        read_registration(&self.file).is_some_and(|found| registrations_match(&found, &self.owned))
    }

    pub fn write(&self) -> io::Result<()> {
        write_registration(&self.file, &self.owned)
    }

    /// Removes the registration file if it is still ours. Returns whether a file was removed.
    pub fn remove_if_ours(&self) -> bool {
        if !self.is_ours() {
            return false;
        }
        match fs::remove_file(&self.file) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => {
                tracing::warn!(path = %self.file.display(), %error, "failed to remove service registration");
                false
            }
        }
    }
}

fn write_atomic(file: &Path, temp_id: &str, body: &str) -> io::Result<()> {
    write_temp_and_rename(file, temp_id, body)
}

fn write_temp_and_rename(file: &Path, temp_id: &str, body: &str) -> io::Result<()> {
    let dir = file
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let temp = PathBuf::from(format!("{}.{temp_id}.tmp", file.display()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut handle = options.open(&temp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));
    }
    handle.write_all(body.as_bytes())?;
    handle.sync_all().ok();
    drop(handle);
    rename_with_retries(&temp, file)
}

fn rename_with_retries(temp: &Path, target: &Path) -> io::Result<()> {
    let attempts = if cfg!(windows) { 20 } else { 1 };
    let mut last = None;
    for attempt in 0..attempts {
        match fs::rename(temp, target) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last = Some(error);
                if attempt + 1 < attempts {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    let _ = fs::remove_file(temp);
    Err(last.unwrap_or_else(|| io::Error::other("rename failed")))
}

fn sha1_hex(input: &[u8]) -> String {
    let digest = sha1(input);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha1(input: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    let bit_len = (input.len() as u64) * 8;
    let mut message = input.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in message.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (index, word) in w.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes([
                chunk[4 * index],
                chunk[4 * index + 1],
                chunk[4 * index + 2],
                chunk[4 * index + 3],
            ]);
        }
        for index in 16..80 {
            w[index] = (w[index - 3] ^ w[index - 8] ^ w[index - 14] ^ w[index - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (index, word) in w.iter().enumerate() {
            let (f, k) = match index {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdcu32),
                _ => (b ^ c ^ d, 0xca62c1d6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (index, word) in h.iter().enumerate() {
        out[4 * index..4 * index + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_known_vector() {
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
    }

    #[test]
    fn channel_filenames_and_default_ports() {
        assert_eq!(filename("latest"), "service.json");
        assert_eq!(filename("dev"), "service.json");
        assert_eq!(filename("local"), "service-local.json");
        assert_eq!(filename("a b/ü😀"), "service-a-b----.json");
        assert_eq!(default_port("latest", false), 0xc0de);
        assert_eq!(default_port("dev", true), 0x7000 | (0xc0de & 0xfff));
        assert_eq!(default_port("local", false), 0xc0df);
        assert_eq!(default_port("local", true), 0x7000 | (0xc0df & 0xfff));
        // A non-shared channel hashes with SHA-1 and stays in 10000..60000; Windows remaps >= 0x8000.
        let port = default_port("oc-x", false);
        assert!((10_000..60_000).contains(&port));
        let windows = if port >= 0x8000 {
            0x7000 | (port & 0xfff)
        } else {
            port
        };
        assert_eq!(default_port("oc-x", true), windows);
    }

    #[test]
    fn registration_parses_like_the_client() {
        let ok = Registration::parse(r#"{"url":"http://x","pid":3,"password":"hunter2"}"#).unwrap();
        assert_eq!(ok.password.as_deref(), Some("hunter2"));
        assert_eq!(ok.id, None);
        assert!(Registration::parse(r#"{"url":"http://x","pid":3,"id":null}"#).is_none());
        assert!(Registration::parse(r#"{"url":"http://x","pid":0}"#).is_none());
        assert!(Registration::parse(r#"{"url":"http://x","pid":3.5}"#).is_none());
        assert_eq!(
            Registration::parse(r#"{"url":"http://x","pid":3.0}"#)
                .unwrap()
                .pid,
            3
        );
    }

    #[test]
    fn config_round_trips_and_persists_password() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("opencode").join("service.json");
        assert_eq!(read_service_config(&file).port, None);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            r#"{"hostname":"0.0.0.0","port":4096,"env":{"A":"b"},"remote":true}"#,
        )
        .unwrap();
        let config = read_service_config(&file);
        assert_eq!(config.hostname.as_deref(), Some("0.0.0.0"));
        assert_eq!(config.port, Some(4096));
        assert_eq!(config.env, vec![("A".to_string(), "b".to_string())]);
        // The legacy boolean has no route; the object form carries the secret route.
        assert_eq!(config.remote_route, None);
        fs::write(&file, r#"{"port":4096,"remote":{"route":"r0ute"}}"#).unwrap();
        assert_eq!(read_service_config(&file).remote_route.as_deref(), Some("r0ute"));
        fs::write(
            &file,
            r#"{"hostname":"0.0.0.0","port":4096,"env":{"A":"b"}}"#,
        )
        .unwrap();
        persist_service_password(&file, "secret").unwrap();
        let saved: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved["password"], "secret");
        assert_eq!(saved["port"], 4096);
        assert_eq!(saved["env"]["A"], "b");
        assert_eq!(
            read_service_config(&file).password.as_deref(),
            Some("secret")
        );
        // Invalid config falls back to defaults.
        fs::write(&file, r#"{"port":"nope"}"#).unwrap();
        assert_eq!(read_service_config(&file).port, None);
    }

    #[test]
    fn registration_write_read_and_remove() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir
            .path()
            .join("state")
            .join("opencode")
            .join("service.json");
        let reg = Registration {
            id: Some("id-1".to_string()),
            version: Some("0.1.0".to_string()),
            url: "http://127.0.0.1:1234".to_string(),
            pid: 42,
            password: Some("secret".to_string()),
        };
        let owned = ServiceRegistration {
            file: file.clone(),
            owned: reg.clone(),
        };
        owned.write().unwrap();
        assert_eq!(read_registration(&file).unwrap(), reg);
        assert!(owned.is_ours());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // A different registration is not ours and is left alone on cleanup.
        let other = Registration {
            id: Some("id-2".to_string()),
            ..reg.clone()
        };
        write_registration(&file, &other).unwrap();
        assert!(!owned.is_ours());
        assert!(!owned.remove_if_ours());
        assert_eq!(read_registration(&file).unwrap(), other);
        // Our registration is removed on cleanup.
        owned.write().unwrap();
        assert!(owned.is_ours());
        assert!(owned.remove_if_ours());
        assert!(read_registration(&file).is_none());
    }
}
