//! Local port forwards over SSH for remote server profiles.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use opencode_local::paths::Paths;
use opencode_local::servers::{self, Profile, SshConfig};
use serde::{Deserialize, Serialize};

const WAIT: Duration = Duration::from_secs(8);
const POLL: Duration = Duration::from_millis(100);
const LOG_TAIL: usize = 2048;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Server profile \"{0}\" has no SSH configuration")]
    NotSsh(String),
    #[error("Failed to start ssh tunnel: {0}")]
    Spawn(String),
    #[error("Local port {0} is already in use")]
    PortBusy(u16),
    #[error("SSH tunnel exited before opening 127.0.0.1:{port}{log}")]
    Exited { port: u16, log: String },
    #[error("SSH tunnel did not open 127.0.0.1:{port} within {seconds}s{log}")]
    Timeout { port: u16, seconds: u64, log: String },
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelState {
    pub pid: u32,
    pub local_port: u16,
    pub remote_port: u16,
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

impl TunnelState {
    fn matches(&self, ssh: &SshConfig, remote_port: u16) -> bool {
        self.remote_port == remote_port
            && self.host == ssh.host
            && self.user == ssh.user
            && self.ssh_port == ssh.port
            && self.key == ssh.key
    }
}

/// The ssh arguments for a local forward from `local_port` to `remote_port` on the remote loopback.
pub fn tunnel_args(profile: &Profile, local_port: u16, remote_port: u16) -> Result<Vec<String>, Error> {
    let ssh = profile.ssh.as_ref().ok_or_else(|| Error::NotSsh(profile.name.clone()))?;
    let mut args = vec!["-N".to_owned(), "-L".to_owned(), format!("127.0.0.1:{local_port}:127.0.0.1:{remote_port}")];
    if let Some(key) = ssh.key.as_ref().filter(|key| !key.is_empty()) {
        args.push("-i".to_owned());
        args.push(key.clone());
    }
    if let Some(port) = ssh.port {
        args.push("-p".to_owned());
        args.push(port.to_string());
    }
    args.extend([
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        "ExitOnForwardFailure=yes".to_owned(),
        "-o".to_owned(),
        "ServerAliveInterval=15".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=3".to_owned(),
        ssh.target(),
    ]);
    Ok(args)
}

pub fn state_file(paths: &Paths, profile: &Profile) -> PathBuf {
    paths.state.join("tunnels").join(format!("{}.json", servers::file_stem(profile)))
}

pub fn log_file(paths: &Paths, profile: &Profile) -> PathBuf {
    paths.state.join("tunnels").join(format!("{}.log", servers::file_stem(profile)))
}

pub fn load_state(paths: &Paths, profile: &Profile) -> Option<TunnelState> {
    let text = fs::read_to_string(state_file(paths, profile)).ok()?;
    serde_json::from_str(&text).ok()
}

/// The running tunnel state for `profile`, if its process is alive and its local port accepts connections.
pub fn running_tunnel(paths: &Paths, profile: &Profile) -> Option<TunnelState> {
    let state = load_state(paths, profile)?;
    (crate::stop::running(state.pid) && port_accepts(state.local_port)).then_some(state)
}

/// Ensures an SSH local forward for `profile` is running, starting a detached ssh when needed.
pub fn ensure_tunnel(paths: &Paths, profile: &Profile) -> Result<TunnelState, Error> {
    let ssh = profile.ssh.as_ref().ok_or_else(|| Error::NotSsh(profile.name.clone()))?;
    let remote_port = profile.remote_port();
    if let Some(state) = load_state(paths, profile) {
        if state.matches(ssh, remote_port)
            && crate::stop::running(state.pid)
            && port_accepts(state.local_port)
            && looks_like_ssh(state.pid, &state)
        {
            return Ok(state);
        }
        terminate(&state);
        let _ = fs::remove_file(state_file(paths, profile));
    }
    let local_port = match profile.local_port {
        Some(port) => {
            if TcpListener::bind(("127.0.0.1", port)).is_err() {
                return Err(Error::PortBusy(port));
            }
            port
        }
        None => free_local_port()?,
    };
    let args = tunnel_args(profile, local_port, remote_port)?;
    let log = log_file(paths, profile);
    if let Some(dir) = log.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut log_handle = OpenOptions::new().create(true).truncate(true).write(true).open(&log)?;
    let _ = writeln!(log_handle, "ssh {}", args.join(" "));
    log_handle.flush()?;
    let stderr = log_handle.try_clone()?;
    let mut command = Command::new("ssh");
    command.args(&args).stdin(Stdio::null()).stdout(Stdio::from(log_handle)).stderr(Stdio::from(stderr));
    #[cfg(unix)]
    #[allow(unsafe_code)]
    // SAFETY: `setsid` is async-signal-safe and the only call between fork and exec.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, crate::spawn::own_session);
    }
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0000_0008 | 0x0000_0200 | 0x0800_0000);
    let mut child = command.spawn().map_err(|error| Error::Spawn(format!("ssh: {error}")))?;
    let pid = child.id();
    let deadline = Instant::now() + WAIT;
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            let _ = fs::remove_file(state_file(paths, profile));
            return Err(Error::Exited { port: local_port, log: log_tail(&log) });
        }
        if port_accepts(local_port) {
            let state = TunnelState {
                pid,
                local_port,
                remote_port,
                host: ssh.host.clone(),
                user: ssh.user.clone(),
                ssh_port: ssh.port,
                key: ssh.key.clone(),
            };
            let file = state_file(paths, profile);
            let value = serde_json::to_value(&state).map_err(io::Error::other)?;
            if let Err(error) = opencode_local::storage::write_json_atomic(&file, &value) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error.into());
            }
            return Ok(state);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::Timeout { port: local_port, seconds: WAIT.as_secs(), log: log_tail(&log) });
        }
        std::thread::sleep(POLL);
    }
}

/// Stops the tunnel recorded for `profile`, if it is still our ssh process. Returns whether one was running.
pub fn stop_tunnel(paths: &Paths, profile: &Profile) -> Result<bool, Error> {
    let file = state_file(paths, profile);
    let Some(state) = load_state(paths, profile) else {
        let _ = fs::remove_file(file);
        return Ok(false);
    };
    let stopped = terminate(&state);
    let _ = fs::remove_file(file);
    Ok(stopped)
}

fn terminate(state: &TunnelState) -> bool {
    if !crate::stop::running(state.pid) {
        return false;
    }
    if !looks_like_ssh(state.pid, state) {
        return false;
    }
    crate::stop::signal(state.pid, crate::stop::Signal::Term);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !crate::stop::running(state.pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    crate::stop::signal(state.pid, crate::stop::Signal::Kill);
    for _ in 0..20 {
        if !crate::stop::running(state.pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

// Only kill a PID that still looks like the ssh process we started, so a recycled PID is left alone.
fn looks_like_ssh(pid: u32, state: &TunnelState) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) else { return false };
        let args: Vec<String> = cmdline
            .split(|byte| *byte == 0)
            .filter(|arg| !arg.is_empty())
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect();
        let program = args.first().map(|arg| arg.rsplit('/').next().unwrap_or("")).unwrap_or_default();
        let forward = format!("127.0.0.1:{}:127.0.0.1:{}", state.local_port, state.remote_port);
        program.starts_with("ssh") && args.iter().any(|arg| arg == &forward)
    }
    #[cfg(windows)]
    {
        let _ = state;
        opencode_util::win::process_image(pid)
            .ok()
            .and_then(|image| image.file_name().map(|name| name.to_string_lossy().to_ascii_lowercase()))
            .is_some_and(|name| name.starts_with("ssh"))
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let _ = state;
        true
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = state;
        false
    }
}

fn log_tail(path: &Path) -> String {
    let Ok(bytes) = fs::read(path) else { return String::new() };
    let start = bytes.len().saturating_sub(LOG_TAIL);
    let text = String::from_utf8_lossy(&bytes[start..]);
    let text = text.trim();
    if text.is_empty() { String::new() } else { format!("\n{text}\n(log: {})", path.display()) }
}

fn free_local_port() -> io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

fn port_accepts(port: u16) -> bool {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&address, Duration::from_millis(150)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use opencode_local::servers::ProfileKind;

    fn profile() -> Profile {
        Profile {
            id: "id".into(),
            name: "prod".into(),
            url: "http://127.0.0.1:4096".into(),
            kind: ProfileKind::Ssh,
            ssh: Some(SshConfig {
                host: "api.example.com".into(),
                user: Some("ubuntu".into()),
                port: Some(2222),
                key: Some("/home/u/.ssh/id_ed25519".into()),
            }),
            remote_port: Some(4096),
            local_port: None,
            directory: None,
            storage_key: "k".into(),
            last_info: None,
        }
    }

    #[test]
    fn tunnel_args_forward_loopback_and_keep_alive() {
        let args = tunnel_args(&profile(), 54321, 4096).unwrap();
        assert_eq!(
            args,
            [
                "-N",
                "-L",
                "127.0.0.1:54321:127.0.0.1:4096",
                "-i",
                "/home/u/.ssh/id_ed25519",
                "-p",
                "2222",
                "-o",
                "BatchMode=yes",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "ubuntu@api.example.com",
            ]
        );
        let mut minimal = profile();
        minimal.ssh = Some(SshConfig { host: "host".into(), ..SshConfig::default() });
        assert_eq!(
            tunnel_args(&minimal, 1000, 2000).unwrap(),
            [
                "-N",
                "-L",
                "127.0.0.1:1000:127.0.0.1:2000",
                "-o",
                "BatchMode=yes",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "host",
            ]
        );
        let mut direct = profile();
        direct.ssh = None;
        assert!(matches!(tunnel_args(&direct, 1, 2), Err(Error::NotSsh(_))));
    }

    #[test]
    fn remote_port_comes_from_profile_or_url() {
        let mut value = profile();
        value.remote_port = None;
        assert_eq!(value.remote_port(), 4096);
        value.url = "https://example.com".into();
        assert_eq!(value.remote_port(), 4096);
        value.url = "https://example.com:8443".into();
        assert_eq!(value.remote_port(), 8443);
    }

    #[test]
    fn stop_tunnel_never_kills_an_unrelated_pid() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let paths = Paths::from_vars(|name| match name {
            "HOME" => Some(dir.path().as_os_str().to_owned()),
            _ => None,
        })
        .unwrap();
        let value = profile();
        let state = TunnelState {
            pid: std::process::id(),
            local_port: 1,
            remote_port: 4096,
            host: "h".into(),
            user: None,
            ssh_port: None,
            key: None,
        };
        let file = state_file(&paths, &value);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, serde_json::to_string(&state).unwrap()).unwrap();
        assert!(!stop_tunnel(&paths, &value).unwrap());
        assert!(!file.exists());
        assert!(crate::stop::running(std::process::id()));
    }
}
