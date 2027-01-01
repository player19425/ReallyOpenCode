//! `sync config --push|--pull` for a remote server profile with SSH metadata.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use opencode_local::paths::Paths;
use opencode_local::servers::{self, Profile};
use opencode_local::storage::write_json_atomic;
use opencode_util::hash::sha256_hex;
use opencode_util::{bail, error};
use serde::{Deserialize, Serialize};

use super::Context;
use super::client::block_on;
use super::ssh;
use crate::args::{SyncArgs, SyncCommand, SyncConfigArgs};
use crate::output::print;

const JSON: &str = "opencode.json";
const JSONC: &str = "opencode.jsonc";
const REMOTE_DIR: &str = ".config/opencode";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    Push,
    Pull,
}

impl Direction {
    fn as_str(self) -> &'static str {
        match self {
            Direction::Push => "push",
            Direction::Pull => "pull",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastSync {
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub local_hash: String,
    #[serde(default)]
    pub remote_hash: String,
    #[serde(default)]
    pub synced_at: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub local_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub remote_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncPlan {
    pub local_hash: Option<String>,
    pub remote_hash: Option<String>,
    pub local_size: usize,
    pub remote_size: usize,
    pub local_changed: bool,
    pub remote_changed: bool,
    pub conflict: bool,
    pub in_sync: bool,
}

pub fn evaluate(
    direction: Direction,
    local: Option<&[u8]>,
    remote: Option<&[u8]>,
    last: Option<&LastSync>,
    force: bool,
) -> Result<SyncPlan, &'static str> {
    match direction {
        Direction::Push if local.is_none() => return Err("Local config file does not exist"),
        Direction::Pull if remote.is_none() => return Err("Remote config file does not exist"),
        _ => {}
    }
    let local_hash = local.map(sha256_hex);
    let remote_hash = remote.map(sha256_hex);
    let local_size = local.map_or(0, <[u8]>::len);
    let remote_size = remote.map_or(0, <[u8]>::len);
    let in_sync = local_hash.is_some() && local_hash == remote_hash;
    let local_changed = match last {
        Some(last) => local_hash.as_deref() != Some(last.local_hash.as_str()),
        None => local.is_some(),
    };
    let remote_changed = match last {
        Some(last) => remote_hash.as_deref() != Some(last.remote_hash.as_str()),
        None => remote.is_some() && remote_hash != local_hash,
    };
    let conflict = !force && !in_sync && local_changed && remote_changed;
    Ok(SyncPlan { local_hash, remote_hash, local_size, remote_size, local_changed, remote_changed, conflict, in_sync })
}

pub fn run(_context: &Context, args: &SyncArgs) -> error::Result<()> {
    let Some(SyncCommand::Config(args)) = &args.command else { return crate::help::print(&["sync"]) };
    block_on(config(args))?
}

async fn config(args: &SyncConfigArgs) -> error::Result<()> {
    if args.push == args.pull {
        bail!("Pass exactly one of --push or --pull");
    }
    let direction = if args.push { Direction::Push } else { Direction::Pull };
    let paths = Paths::from_env()?;
    let profile = resolve_profile(&paths, args.server.as_deref())?;
    let ssh_config = profile.ssh.as_ref().ok_or_else(|| {
        error::Error::msg(format!(
            "Server profile \"{}\" has no SSH configuration; sync config requires an SSH profile",
            profile.name
        ))
    })?;
    let local_json = paths.config.join(JSON);
    let local_jsonc = paths.config.join(JSONC);
    // Prefer `.jsonc` like the TypeScript config resolution (it wins over `.json`).
    let (local_path, filename, remote_bytes) = if local_jsonc.exists() {
        let remote = ssh::read_file(ssh_config, &remote_rel(JSONC)).await?;
        (local_jsonc, JSONC, remote)
    } else if local_json.exists() {
        let remote = ssh::read_file(ssh_config, &remote_rel(JSON)).await?;
        (local_json, JSON, remote)
    } else {
        let remote = ssh::read_file(ssh_config, &remote_rel(JSONC)).await?;
        if direction == Direction::Pull && remote.is_some() {
            (local_jsonc, JSONC, remote)
        } else {
            let json = ssh::read_file(ssh_config, &remote_rel(JSON)).await?;
            if direction == Direction::Pull && json.is_some() {
                (local_json, JSON, json)
            } else {
                (local_jsonc, JSONC, None)
            }
        }
    };
    let remote_path_rel = remote_rel(filename);
    let local_bytes = read_local(&local_path)?;
    let state_path = servers::sync_file(&paths, &profile);
    let last = load_last(&state_path);
    let plan = evaluate(direction, local_bytes.as_deref(), remote_bytes.as_deref(), last.as_ref(), args.force)
        .map_err(|message| {
            let target = match direction {
                Direction::Push => local_path.display().to_string(),
                Direction::Pull => format!("~/{remote_path_rel}"),
            };
            error::Error::msg(format!("{message}: {target}"))
        })?;
    let report = render_plan(direction, &profile, &local_path, &remote_path_rel, &plan, args.dry_run);
    if args.dry_run {
        print(&report)?;
        if plan.conflict {
            bail!(
                "Refusing to {}: both local and remote config changed since last sync. Pass --force to overwrite.",
                direction.as_str()
            );
        }
        if args.skills {
            eprintln!("Note: --skills syncs only the config file in this build.");
        }
        return Ok(());
    }
    if plan.conflict {
        bail!(
            "Refusing to {}: both local and remote config changed since last sync for profile \"{}\". Pass --force to overwrite.",
            direction.as_str(),
            profile.name
        );
    }
    if plan.in_sync {
        if last.as_ref().is_none_or(|last| {
            last.local_hash != plan.local_hash.clone().unwrap_or_default()
                || last.remote_hash != plan.remote_hash.clone().unwrap_or_default()
        }) {
            let hash = plan.local_hash.clone().unwrap_or_default();
            save_last(&state_path, &profile, &local_path, &remote_path_rel, &hash, &hash)?;
        }
        print(&format!("Config is already in sync for profile \"{}\".\n", profile.name))?;
        if args.skills {
            eprintln!("Note: --skills syncs only the config file in this build.");
        }
        return Ok(());
    }
    let suffix = timestamp();
    let mut backups = Vec::new();
    match direction {
        Direction::Push => {
            if let Some(backup) = backup_local(&local_path, &suffix)? {
                backups.push(format!("local {}", backup.display()));
            }
            if plan.remote_hash.is_some() && ssh::backup_file(ssh_config, &remote_path_rel, &suffix).await? {
                backups.push(format!("remote ~/{remote_path_rel}.bak.{suffix}"));
            }
            let mode = ssh::file_mode(ssh_config, &remote_path_rel).await;
            let bytes = local_bytes.clone().expect("push requires a local config");
            ssh::write_file(ssh_config, &remote_path_rel, bytes, mode.as_deref()).await?;
        }
        Direction::Pull => {
            if let Some(backup) = backup_local(&local_path, &suffix)? {
                backups.push(format!("local {}", backup.display()));
            }
            if plan.remote_hash.is_some() && ssh::backup_file(ssh_config, &remote_path_rel, &suffix).await? {
                backups.push(format!("remote ~/{remote_path_rel}.bak.{suffix}"));
            }
            let bytes = remote_bytes.clone().expect("pull requires a remote config");
            write_local_atomic(&local_path, &bytes)?;
        }
    }
    let hash = plan.local_hash.or(plan.remote_hash).unwrap_or_default();
    save_last(&state_path, &profile, &local_path, &remote_path_rel, &hash, &hash)?;
    print(&report)?;
    if backups.is_empty() {
        print("Backups: none (target did not exist)\n")?;
    } else {
        print(&format!("Backups: {}\n", backups.join(", ")))?;
    }
    print(&format!("Synced config ({}) for profile \"{}\".\n", direction.as_str(), profile.name))?;
    if args.skills {
        eprintln!("Note: --skills syncs only the config file in this build.");
    }
    Ok(())
}

fn resolve_profile(paths: &Paths, requested: Option<&str>) -> error::Result<Profile> {
    if let Some(value) = requested {
        if let Some(profile) = servers::get(paths, value)? {
            return Ok(profile);
        }
        if let Ok(parsed) = opencode_api::js::parse_url(value) {
            let key = servers::storage_key_for(parsed.as_str());
            if let Some(profile) = servers::list(paths)?.into_iter().find(|profile| profile.storage_key == key) {
                return Ok(profile);
            }
        }
        bail!("Server profile not found: {value}");
    }
    match servers::active(paths)? {
        Some(profile) => Ok(profile),
        None => bail!("No active server profile; pass --server <profile> or run `opencode server use <profile>`"),
    }
}

fn remote_rel(filename: &str) -> String {
    format!("{REMOTE_DIR}/{filename}")
}

fn read_local(path: &Path) -> error::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn load_last(path: &Path) -> Option<LastSync> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_last(
    path: &Path,
    profile: &Profile,
    local: &Path,
    remote_rel: &str,
    local_hash: &str,
    remote_hash: &str,
) -> error::Result<()> {
    let last = LastSync {
        profile: profile.name.clone(),
        local_hash: local_hash.to_owned(),
        remote_hash: remote_hash.to_owned(),
        synced_at: opencode_util::time::now_ms(),
        local_path: local.to_string_lossy().into_owned(),
        remote_path: format!("~/{remote_rel}"),
    };
    let value = serde_json::to_value(&last)?;
    write_json_atomic(path, &value)?;
    Ok(())
}

fn timestamp() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().to_string())
        .unwrap_or_else(|_| "0".to_owned())
}

fn backup_local(path: &Path, suffix: &str) -> error::Result<Option<PathBuf>> {
    if !path.exists() {
        return Ok(None);
    }
    let backup = PathBuf::from(format!("{}.bak.{suffix}", path.display()));
    match fs::copy(path, &backup) {
        Ok(_) => Ok(Some(backup)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn write_local_atomic(path: &Path, bytes: &[u8]) -> error::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = PathBuf::from(format!("{}.{}.{}.tmp", path.display(), std::process::id(), opencode_local::id::v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path).map(|meta| meta.permissions().mode() & 0o777).unwrap_or(0o644);
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
    }
    opencode_util::busy::replace(path, &temp, &options, bytes)?;
    Ok(())
}

fn render_plan(
    direction: Direction,
    profile: &Profile,
    local: &Path,
    remote_rel: &str,
    plan: &SyncPlan,
    dry_run: bool,
) -> String {
    let hash = |hash: &Option<String>| hash.as_deref().unwrap_or("(missing)").to_owned();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} ({}) profile \"{}\":",
        if dry_run { "Dry run" } else { "Sync" },
        direction.as_str(),
        profile.name
    );
    let _ = writeln!(
        out,
        "  local:  {} {} bytes sha256:{}{}",
        local.display(),
        plan.local_size,
        hash(&plan.local_hash),
        if plan.local_changed { " (changed)" } else { "" }
    );
    let _ = writeln!(
        out,
        "  remote: ~/{remote_rel} {} bytes sha256:{}{}",
        plan.remote_size,
        hash(&plan.remote_hash),
        if plan.remote_changed { " (changed)" } else { "" }
    );
    let state = if plan.conflict {
        "conflict (local and remote both changed)"
    } else if plan.in_sync {
        "already in sync"
    } else {
        match direction {
            Direction::Push => "would write remote",
            Direction::Pull => "would write local",
        }
    };
    let _ = writeln!(out, "  status: {state}");
    out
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

    fn last(local: &[u8], remote: &[u8]) -> LastSync {
        LastSync {
            profile: "prod".into(),
            local_hash: sha256_hex(local),
            remote_hash: sha256_hex(remote),
            synced_at: 1,
            local_path: String::new(),
            remote_path: String::new(),
        }
    }

    #[test]
    fn hashes_and_conflicts_follow_last_sync() {
        let a = b"local-v1";
        let b = b"remote-v1";
        let synced = last(a, a);
        // Nothing changed: in sync, no conflict.
        let plan = evaluate(Direction::Push, Some(a), Some(a), Some(&synced), false).unwrap();
        assert!(plan.in_sync && !plan.conflict);
        assert_eq!(plan.local_hash, plan.remote_hash);

        // Both changed since last sync: push refuses without --force, force allows.
        let moved_local = b"local-v2";
        let moved_remote = b"remote-v2";
        let plan = evaluate(Direction::Push, Some(moved_local), Some(moved_remote), Some(&synced), false).unwrap();
        assert!(plan.local_changed && plan.remote_changed && plan.conflict && !plan.in_sync);
        assert_eq!(plan.local_size, moved_local.len());
        assert_eq!(plan.remote_hash.as_deref(), Some(sha256_hex(moved_remote).as_str()));
        let forced = evaluate(Direction::Push, Some(moved_local), Some(moved_remote), Some(&synced), true).unwrap();
        assert!(!forced.conflict && forced.local_changed && forced.remote_changed);

        // Only local changed: push proceeds, no conflict; pull also not a conflict.
        let plan = evaluate(Direction::Push, Some(moved_local), Some(a), Some(&synced), false).unwrap();
        assert!(plan.local_changed && !plan.remote_changed && !plan.conflict);

        // First push to a different existing remote refuses without force.
        let plan = evaluate(Direction::Push, Some(a), Some(b), None, false).unwrap();
        assert!(plan.conflict);
        let plan = evaluate(Direction::Push, Some(a), Some(b), None, true).unwrap();
        assert!(!plan.conflict);

        // Missing sources are errors for their direction.
        assert!(evaluate(Direction::Push, None, Some(a), None, false).is_err());
        assert!(evaluate(Direction::Pull, Some(a), None, None, false).is_err());
        let plan = evaluate(Direction::Pull, None, Some(a), None, false).unwrap();
        assert!(!plan.conflict && !plan.in_sync && plan.local_changed == false);
        assert_eq!(plan.remote_size, a.len());
    }

    #[test]
    fn state_file_lives_under_sync_and_profile_resolves_by_name_or_url() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let paths = paths(dir.path());
        let profile = servers::upsert(
            &paths,
            Profile {
                id: String::new(),
                name: "prod".into(),
                url: "https://example.com".into(),
                kind: servers::ProfileKind::Ssh,
                ssh: Some(servers::SshConfig { host: "example.com".into(), ..servers::SshConfig::default() }),
                remote_port: Some(4096),
                local_port: None,
                directory: None,
                storage_key: String::new(),
                last_info: None,
            },
            None,
        )
        .unwrap();
        assert_eq!(servers::sync_file(&paths, &profile), paths.state.join("sync").join("prod.json"));
        assert_eq!(resolve_profile(&paths, Some("prod")).unwrap().id, profile.id);
        assert_eq!(resolve_profile(&paths, Some("https://example.com/")).unwrap().id, profile.id);
        assert!(resolve_profile(&paths, None).is_err());
        servers::set_active(&paths, Some("prod")).unwrap();
        assert_eq!(resolve_profile(&paths, None).unwrap().id, profile.id);
        assert!(resolve_profile(&paths, Some("missing")).is_err());
    }

    #[test]
    fn local_backup_and_atomic_write_preserve_content() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let file = dir.path().join("config").join("opencode.json");
        write_local_atomic(&file, b"one").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"one");
        let backup = backup_local(&file, "123").unwrap().unwrap();
        assert_eq!(fs::read(&backup).unwrap(), b"one");
        assert_eq!(fs::read(&file).unwrap(), b"one");
        write_local_atomic(&file, b"two").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"two");
        assert!(backup_local(&dir.path().join("missing"), "1").unwrap().is_none());
    }
}
