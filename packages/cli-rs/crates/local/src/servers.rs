//! Named remote server profiles. Secrets live in `<state>/servers-secret.json` (mode 0600 on Unix), never in
//! `<state>/servers.json`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths::Paths;

pub const VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProfileKind {
    #[default]
    Direct,
    Ssh,
    /// Remote device reached over one persistent SSH session; nothing needs to be installed on the remote host.
    #[serde(rename = "ssh-device")]
    SshDevice,
}

/// Default remote directory for an SSH target when a profile leaves its directory empty.
pub fn default_remote_root(ssh: &SshConfig) -> String {
    match ssh.user.as_deref() {
        Some("root") => "/root".to_owned(),
        Some(user) if !user.is_empty() => format!("/home/{user}"),
        _ => "~".to_owned(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshConfig {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

impl SshConfig {
    pub fn target(&self) -> String {
        match &self.user {
            Some(user) if !user.is_empty() => format!("{user}@{}", self.host),
            _ => self.host.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub kind: ProfileKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(default)]
    pub storage_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_info: Option<serde_json::Value>,
}

impl Profile {
    /// The port on the remote host that an SSH tunnel forwards to.
    pub fn remote_port(&self) -> u16 {
        self.remote_port
            .or_else(|| opencode_api_types::js::parse_url(&self.url).ok().and_then(|url| url.port()))
            .unwrap_or(4096)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthKind {
    #[default]
    Password,
    Token,
}

/// A stored credential. Its `Debug` redacts the value.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Secret {
    #[serde(default)]
    pub kind: AuthKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Secret")
            .field("kind", &self.kind)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Secret {
    pub fn password(value: impl Into<String>) -> Self {
        Self { kind: AuthKind::Password, password: Some(value.into()), token: None }
    }

    pub fn token(value: impl Into<String>) -> Self {
        Self { kind: AuthKind::Token, password: None, token: Some(value.into()) }
    }

    pub fn value(&self) -> Option<&str> {
        match self.kind {
            AuthKind::Password => self.password.as_deref(),
            AuthKind::Token => self.token.as_deref(),
        }
        .or(self.password.as_deref())
        .or(self.token.as_deref())
        .filter(|value| !value.is_empty())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Store {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    #[serde(default)]
    pub profiles: Vec<Profile>,
}

fn default_version() -> u32 {
    VERSION
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Secrets {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub profiles: BTreeMap<String, Secret>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Server profile not found: {0}")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub fn servers_file(paths: &Paths) -> PathBuf {
    paths.state.join("servers.json")
}

pub fn secrets_file(paths: &Paths) -> PathBuf {
    paths.state.join("servers-secret.json")
}

pub fn sync_file(paths: &Paths, profile: &Profile) -> PathBuf {
    paths.state.join("sync").join(format!("{}.json", file_stem(profile)))
}

/// A filesystem-safe stem for timer/tunnel/sync state keyed by a profile.
pub fn file_stem(profile: &Profile) -> String {
    let source = if profile.name.is_empty() { &profile.id } else { &profile.name };
    let mut stem: String = source
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' })
        .collect();
    while stem.starts_with('.') {
        stem.remove(0);
    }
    if stem.is_empty() { "profile".to_owned() } else { stem }
}

/// The same storage key as `ServiceConfig.storageKey`: sha256 of origin plus base path.
pub fn storage_key_for(url: &str) -> String {
    match opencode_api_types::js::parse_url(url) {
        Ok(parsed) => {
            let address = parsed.origin().ascii_serialization() + parsed.path().trim_end_matches('/');
            opencode_util::hash::sha256_hex(address.as_bytes())
        }
        Err(_) => opencode_util::hash::sha256_hex(url.trim_end_matches('/').as_bytes()),
    }
}

pub fn load(paths: &Paths) -> Result<Store, Error> {
    let file = servers_file(paths);
    let text = match crate::read_text(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Store { version: VERSION, active: None, profiles: Vec::new() });
        }
        Err(error) => return Err(error.into()),
    };
    let mut store: Store = serde_json::from_str(&text).map_err(|error| Error::Invalid(error.to_string()))?;
    if store.version == 0 {
        store.version = VERSION;
    }
    Ok(store)
}

pub fn load_secrets(paths: &Paths) -> Result<Secrets, Error> {
    let file = secrets_file(paths);
    let text = match crate::read_text(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Secrets { version: VERSION, profiles: BTreeMap::new() });
        }
        Err(error) => return Err(error.into()),
    };
    let mut secrets: Secrets = serde_json::from_str(&text).map_err(|error| Error::Invalid(error.to_string()))?;
    if secrets.version == 0 {
        secrets.version = VERSION;
    }
    Ok(secrets)
}

pub fn save(paths: &Paths, store: &Store) -> Result<(), Error> {
    let text = serde_json::to_string_pretty(store).map_err(|error| Error::Invalid(error.to_string()))? + "\n";
    write_atomic(&servers_file(paths), text.as_bytes(), false)?;
    Ok(())
}

pub fn save_secrets(paths: &Paths, secrets: &Secrets) -> Result<(), Error> {
    let text = serde_json::to_string_pretty(secrets).map_err(|error| Error::Invalid(error.to_string()))? + "\n";
    write_atomic(&secrets_file(paths), text.as_bytes(), true)?;
    Ok(())
}

pub fn list(paths: &Paths) -> Result<Vec<Profile>, Error> {
    Ok(load(paths)?.profiles)
}

pub fn find_name(paths: &Paths, name: &str) -> Result<Option<Profile>, Error> {
    Ok(load(paths)?.profiles.into_iter().find(|profile| profile.name == name))
}

pub fn find_id(paths: &Paths, id: &str) -> Result<Option<Profile>, Error> {
    Ok(load(paths)?.profiles.into_iter().find(|profile| profile.id == id))
}

/// Finds a profile by name, then id.
pub fn get(paths: &Paths, reference: &str) -> Result<Option<Profile>, Error> {
    let store = load(paths)?;
    Ok(store
        .profiles
        .iter()
        .find(|profile| profile.name == reference)
        .or_else(|| store.profiles.iter().find(|profile| profile.id == reference))
        .cloned())
}

pub fn secret(paths: &Paths, id: &str) -> Result<Option<Secret>, Error> {
    Ok(load_secrets(paths)?.profiles.get(id).cloned())
}

/// Inserts or replaces a profile (by id when set, else by name) and its secret when given.
pub fn upsert(paths: &Paths, mut profile: Profile, secret: Option<Secret>) -> Result<Profile, Error> {
    if profile.name.trim().is_empty() {
        return Err(Error::Invalid("Server profile name cannot be empty".into()));
    }
    if profile.storage_key.is_empty() {
        if profile.kind == ProfileKind::SshDevice && profile.url.is_empty() {
            let target = profile.ssh.as_ref().map(SshConfig::target).unwrap_or_default();
            let root = profile.directory.clone().unwrap_or_default();
            profile.storage_key = storage_key_for(&format!("ssh-device://{target}{root}"));
        } else {
            profile.storage_key = storage_key_for(&profile.url);
        }
    }
    let mut store = load(paths)?;
    store.version = VERSION;
    let by_id = if profile.id.is_empty() { None } else { store.profiles.iter().position(|item| item.id == profile.id) };
    let existing = by_id.or_else(|| store.profiles.iter().position(|item| item.name == profile.name));
    if let Some(index) = existing {
        if profile.id != store.profiles[index].id {
            profile.id = store.profiles[index].id.clone();
        }
        if store.profiles.iter().enumerate().any(|(i, item)| i != index && item.name == profile.name) {
            return Err(Error::Invalid(format!("Server profile name already in use: {}", profile.name)));
        }
        store.profiles[index] = profile.clone();
    } else {
        if profile.id.is_empty() {
            profile.id = crate::id::v4();
        }
        if store.profiles.iter().any(|item| item.name == profile.name) {
            return Err(Error::Invalid(format!("Server profile name already in use: {}", profile.name)));
        }
        store.profiles.push(profile.clone());
    }
    save(paths, &store)?;
    if let Some(secret) = secret {
        let mut secrets = load_secrets(paths)?;
        secrets.version = VERSION;
        secrets.profiles.insert(profile.id.clone(), secret);
        save_secrets(paths, &secrets)?;
    }
    Ok(profile)
}

pub fn remove(paths: &Paths, reference: &str) -> Result<Option<Profile>, Error> {
    let mut store = load(paths)?;
    let Some(index) = store.profiles.iter().position(|profile| profile.name == reference || profile.id == reference)
    else {
        return Ok(None);
    };
    let removed = store.profiles.remove(index);
    if store.active.as_deref() == Some(removed.id.as_str()) {
        store.active = None;
    }
    save(paths, &store)?;
    let mut secrets = load_secrets(paths)?;
    if secrets.profiles.remove(&removed.id).is_some() {
        save_secrets(paths, &secrets)?;
    }
    Ok(Some(removed))
}

/// The active remote profile. `active: "local"` and a missing active id mean none.
pub fn active(paths: &Paths) -> Result<Option<Profile>, Error> {
    let store = load(paths)?;
    let Some(active) = store.active else { return Ok(None) };
    if active == "local" {
        return Ok(None);
    }
    Ok(store.profiles.into_iter().find(|profile| profile.id == active || profile.name == active))
}

/// Sets the active profile; `None` or `Some("local")` clears it.
pub fn set_active(paths: &Paths, value: Option<&str>) -> Result<(), Error> {
    let mut store = load(paths)?;
    store.active = match value {
        None | Some("local") => None,
        Some(value) => {
            let found = store
                .profiles
                .iter()
                .find(|profile| profile.name == value || profile.id == value)
                .ok_or_else(|| Error::NotFound(value.to_owned()))?;
            Some(found.id.clone())
        }
    };
    save(paths, &store)
}

/// Resolves a profile name/id or an HTTP(S) URL. Returns `(url, credential, profile)`; a raw URL has an ephemeral
/// direct profile and no credential.
pub fn resolve_arg(paths: &Paths, value: &str) -> Result<Option<(String, Option<String>, Profile)>, Error> {
    if let Some(profile) = get(paths, value)? {
        let secret = secret(paths, &profile.id)?;
        let credential = secret.and_then(|secret| secret.value().map(str::to_owned));
        return Ok(Some((profile.url.clone(), credential, profile)));
    }
    let Ok(parsed) = opencode_api_types::js::parse_url(value) else { return Ok(None) };
    if !matches!(parsed.scheme(), "http" | "https") {
        return Ok(None);
    }
    let url = value.trim_end_matches('/').to_owned();
    let profile = Profile {
        id: String::new(),
        name: String::new(),
        url: url.clone(),
        kind: ProfileKind::Direct,
        ssh: None,
        remote_port: parsed.port(),
        local_port: None,
        directory: None,
        storage_key: storage_key_for(&url),
        last_info: None,
    };
    Ok(Some((url, None, profile)))
}

/// Whether a profile with this name or id exists, for CLI `--server` parsing. Never logs.
pub fn profile_exists_in_env(value: &str) -> bool {
    let Ok(paths) = Paths::from_env() else { return false };
    get(&paths, value).ok().flatten().is_some()
}

fn write_atomic(file: &Path, bytes: &[u8], private: bool) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    let temp = PathBuf::from(format!("{}.{}.{}.tmp", file.display(), std::process::id(), crate::id::v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if private {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    opencode_util::busy::replace(file, &temp, &options, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn paths(root: &Path) -> Paths {
        let state = root.join("state").into_os_string();
        let config = root.join("config").into_os_string();
        Paths::from_vars(|name| match name {
            "HOME" => Some(OsString::from(root)),
            "XDG_STATE_HOME" => Some(state.clone()),
            "XDG_CONFIG_HOME" => Some(config.clone()),
            _ => None,
        })
        .unwrap()
    }

    fn ssh_profile(name: &str) -> Profile {
        Profile {
            id: String::new(),
            name: name.into(),
            url: "http://127.0.0.1:4096".into(),
            kind: ProfileKind::Ssh,
            ssh: Some(SshConfig {
                host: "api.example.com".into(),
                user: Some("ubuntu".into()),
                port: Some(2222),
                key: Some("~/.ssh/id_ed25519".into()),
            }),
            remote_port: Some(4096),
            local_port: None,
            directory: Some("/srv/app".into()),
            storage_key: String::new(),
            last_info: None,
        }
    }

    #[test]
    fn crud_keeps_secrets_separate_and_private() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let paths = paths(dir.path());
        assert!(list(&paths).unwrap().is_empty());
        assert_eq!(load(&paths).unwrap(), Store { version: VERSION, active: None, profiles: Vec::new() });

        let saved = upsert(&paths, ssh_profile("prod"), Some(Secret::password("hunter2"))).unwrap();
        assert!(!saved.id.is_empty());
        assert_eq!(saved.storage_key, storage_key_for("http://127.0.0.1:4096"));
        assert!(find_name(&paths, "prod").unwrap().is_some());
        assert!(find_id(&paths, &saved.id).unwrap().is_some());
        assert_eq!(get(&paths, "prod").unwrap().unwrap().id, saved.id);

        let servers = fs::read_to_string(servers_file(&paths)).unwrap();
        assert!(!servers.contains("hunter2"), "{servers}");
        assert!(servers.contains("prod") && servers.contains("api.example.com"));
        let secret_text = fs::read_to_string(secrets_file(&paths)).unwrap();
        assert!(secret_text.contains("hunter2"));
        assert!(!format!("{:?}", Secret::password("hunter2")).contains("hunter2"));
        assert!(!format!("{:?}", saved).contains("hunter2"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(secrets_file(&paths)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Upsert by name keeps the id and replaces fields; a token secret replaces the password.
        let mut updated = ssh_profile("prod");
        updated.url = "https://example.com/base".into();
        updated.directory = Some("/other".into());
        let saved2 = upsert(&paths, updated, Some(Secret::token("tok"))).unwrap();
        assert_eq!(saved2.id, saved.id);
        assert_eq!(list(&paths).unwrap().len(), 1);
        assert_eq!(secret(&paths, &saved.id).unwrap().unwrap().value(), Some("tok"));
        assert_eq!(saved2.storage_key, storage_key_for("https://example.com/base"));

        // Upsert by name also merges an id that is not stored yet, keeping the existing id.
        let mut duplicate = ssh_profile("prod");
        duplicate.id = "another".into();
        duplicate.directory = Some("/third".into());
        let merged = upsert(&paths, duplicate, None).unwrap();
        assert_eq!(merged.id, saved.id);
        assert_eq!(merged.directory.as_deref(), Some("/third"));
        assert_eq!(list(&paths).unwrap().len(), 1);

        assert_eq!(set_active(&paths, Some("prod")).unwrap(), ());
        assert_eq!(active(&paths).unwrap().unwrap().id, saved.id);
        assert_eq!(load(&paths).unwrap().active.as_deref(), Some(saved.id.as_str()));
        set_active(&paths, Some("local")).unwrap();
        assert!(active(&paths).unwrap().is_none());
        assert_eq!(load(&paths).unwrap().active, None);
        assert!(matches!(set_active(&paths, Some("missing")), Err(Error::NotFound(_))));

        let removed = remove(&paths, "prod").unwrap().unwrap();
        assert_eq!(removed.id, saved.id);
        assert!(list(&paths).unwrap().is_empty());
        assert!(secret(&paths, &saved.id).unwrap().is_none());
        assert!(remove(&paths, "prod").unwrap().is_none());
    }

    #[test]
    fn resolve_arg_handles_profiles_and_raw_urls() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let paths = paths(dir.path());
        let saved = upsert(&paths, ssh_profile("prod"), Some(Secret::password("pw"))).unwrap();
        let (url, credential, profile) = resolve_arg(&paths, "prod").unwrap().unwrap();
        assert_eq!((url.as_str(), credential.as_deref()), ("http://127.0.0.1:4096", Some("pw")));
        assert_eq!(profile.id, saved.id);
        assert_eq!(profile.kind, ProfileKind::Ssh);

        let (url, credential, profile) = resolve_arg(&paths, &saved.id).unwrap().unwrap();
        assert_eq!(url, "http://127.0.0.1:4096");
        assert_eq!(credential.as_deref(), Some("pw"));
        assert_eq!(profile.name, "prod");

        let (url, credential, profile) = resolve_arg(&paths, "https://EXAMPLE.com:443/base/").unwrap().unwrap();
        assert_eq!(url, "https://EXAMPLE.com:443/base");
        assert!(credential.is_none());
        assert!(profile.id.is_empty() && profile.kind == ProfileKind::Direct);
        assert_eq!(profile.storage_key, storage_key_for("https://example.com/base"));

        assert!(resolve_arg(&paths, "missing").unwrap().is_none());
        assert!(resolve_arg(&paths, "ftp://example.com").unwrap().is_none());
    }

    #[test]
    fn active_clears_when_profile_is_removed_and_corrupt_store_is_reported() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let paths = paths(dir.path());
        let saved = upsert(&paths, ssh_profile("prod"), None).unwrap();
        set_active(&paths, Some("prod")).unwrap();
        remove(&paths, "prod").unwrap();
        assert_eq!(load(&paths).unwrap().active, None);
        assert!(secret(&paths, &saved.id).unwrap().is_none());
        fs::write(servers_file(&paths), "not json").unwrap();
        assert!(matches!(load(&paths), Err(Error::Invalid(_))));
    }

    #[test]
    fn file_stem_is_safe() {
        let mut profile = ssh_profile("my server/../x");
        assert_eq!(file_stem(&profile), "my-server-..-x");
        profile.name.clear();
        profile.id = "abc-123".into();
        assert_eq!(file_stem(&profile), "abc-123");
    }
}
