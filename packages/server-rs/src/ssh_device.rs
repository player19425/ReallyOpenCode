//! Native SSH device: keeps one long-lived SSH session open to a remote machine and executes tools there.
//!
//! The remote host only needs `ssh`, `python3` and standard tools — no ReallyOpenCode server or worker is installed.
//! Requests and replies are newline-delimited JSON over the persistent session; the connection is reopened lazily
//! only if it drops.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};

use crate::tools::ToolOutput;

const SCRIPT: &str = include_str!("ssh_device.py");
pub const SSH_TOOLS: &[&str] = &["read", "write", "edit", "list", "glob", "grep", "shell", "bash"];
const DEFAULT_TIMEOUT_MS: u64 = 120_000;

/// Whether a tool executes on the SSH device instead of on this machine.
pub fn handles_tool(name: &str) -> bool {
    SSH_TOOLS.contains(&name)
}

#[derive(Clone, Debug)]
pub struct SshConfig {
    pub target: String,
    pub port: Option<u16>,
    pub key: Option<String>,
    pub root: String,
    pub name: String,
}

impl SshConfig {
    /// Reads the device selected by the CLI before it starts this private server.
    pub fn from_env() -> Option<Self> {
        let target = std::env::var("OPENCODE_SSH_TARGET")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())?;
        let port = std::env::var("OPENCODE_SSH_PORT")
            .ok()
            .and_then(|value| value.trim().parse::<u16>().ok());
        let key = std::env::var("OPENCODE_SSH_KEY")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let root = std::env::var("OPENCODE_SSH_ROOT")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| default_root(&target));
        let name = std::env::var("OPENCODE_SSH_NAME")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| target.clone());
        Some(Self {
            target,
            port,
            key,
            root,
            name,
        })
    }
}

/// Default remote directory for an SSH target, used when the profile does not set one.
pub fn default_root(target: &str) -> String {
    let user = target.split('@').next().filter(|_| target.contains('@')).unwrap_or("");
    match user {
        "root" => "/root".to_owned(),
        user if !user.is_empty() => format!("/home/{user}"),
        _ => "~".to_owned(),
    }
}

pub struct SshExecutor {
    config: SshConfig,
    session: Mutex<Option<Session>>,
    next_id: Mutex<u64>,
}

struct Session {
    child: Child,
    stdin: ChildStdin,
    pending: Arc<Mutex<Option<Sender<String>>>>,
    stderr: Arc<Mutex<String>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Session {
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn call(&mut self, line: &str, timeout: Duration) -> Result<Value, String> {
        let (tx, rx) = mpsc::channel();
        *self.pending.lock().unwrap_or_else(|error| error.into_inner()) = Some(tx);
        if let Err(error) = writeln!(self.stdin, "{line}").and_then(|_| self.stdin.flush()) {
            self.pending.lock().unwrap_or_else(|error| error.into_inner()).take();
            return Err(format!("SSH device write failed: {error}"));
        }
        let reply = match rx.recv_timeout(timeout) {
            Ok(reply) => reply,
            Err(_) => {
                self.pending.lock().unwrap_or_else(|error| error.into_inner()).take();
                let _ = self.child.kill();
                let _ = self.child.wait();
                return Err(format!(
                    "SSH device did not answer within {}s",
                    timeout.as_secs().max(1)
                ));
            }
        };
        if reply == "\u{0}eof" || reply.is_empty() {
            let stderr = self.stderr.lock().unwrap_or_else(|error| error.into_inner()).clone();
            let detail = if stderr.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", stderr.trim())
            };
            return Err(format!(
                "SSH device connection closed while running a tool{detail}"
            ));
        }
        serde_json::from_str(&reply).map_err(|error| format!("Invalid SSH device response: {error}"))
    }
}

impl SshExecutor {
    pub fn new(config: SshConfig) -> Self {
        Self {
            config,
            session: Mutex::new(None),
            next_id: Mutex::new(1),
        }
    }

    pub fn from_env() -> Option<Self> {
        SshConfig::from_env().map(Self::new)
    }

    pub fn config(&self) -> &SshConfig {
        &self.config
    }

    pub fn label(&self) -> String {
        match self.config.port {
            Some(port) => format!("{}:{}", self.config.target, port),
            None => self.config.target.clone(),
        }
    }

    fn spawn(&self) -> Result<Session, String> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(SCRIPT.as_bytes());
        // The helper source is sent as the first stdin line instead of a command-line argument: Windows has a command
        // line length limit, argv is visible to other processes, and only the SSH stream carries the code.
        let remote_command = "python3 -u -c \"import sys,base64;exec(base64.b64decode(sys.stdin.buffer.readline()))\"";
        let mut command = Command::new("ssh");
        command
            .arg("-T")
            .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"])
            .args(["-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3"])
            .args(["-o", "LogLevel=ERROR"]);
        if let Some(key) = self.config.key.as_deref().filter(|key| !key.is_empty()) {
            command.args(["-i", &expand_home(key)]);
        }
        if let Some(port) = self.config.port {
            command.args(["-p", &port.to_string()]);
        }
        command
            .arg(&self.config.target)
            .arg(remote_command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::util::hide_console_std(&mut command);
        let mut child = command.spawn().map_err(|error| {
            format!(
                "Failed to start ssh for {}: {error}",
                self.config.target
            )
        })?;
        let mut stdin = child.stdin.take().ok_or_else(|| "SSH stdin unavailable".to_string())?;
        if let Err(error) = writeln!(stdin, "{encoded}").and_then(|_| stdin.flush()) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("SSH device helper upload failed: {error}"));
        }
        let stdout = child.stdout.take().ok_or_else(|| "SSH stdout unavailable".to_string())?;
        let stderr_pipe = child.stderr.take().ok_or_else(|| "SSH stderr unavailable".to_string())?;
        let pending: Arc<Mutex<Option<Sender<String>>>> = Arc::new(Mutex::new(None));
        let stderr = Arc::new(Mutex::new(String::new()));
        {
            let pending = pending.clone();
            thread::spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    let sender = pending
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .take();
                    if let Some(sender) = sender {
                        let _ = sender.send(line);
                    }
                }
                let sender = pending
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take();
                if let Some(sender) = sender {
                    let _ = sender.send("\u{0}eof".to_owned());
                }
            });
        }
        {
            let stderr = stderr.clone();
            thread::spawn(move || {
                let reader = BufReader::new(stderr_pipe);
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    let mut guard = stderr.lock().unwrap_or_else(|error| error.into_inner());
                    if guard.len() > 4000 {
                        guard.clear();
                    }
                    if !guard.is_empty() {
                        guard.push('\n');
                    }
                    guard.push_str(line.trim_end());
                }
            });
        }
        Ok(Session {
            child,
            stdin,
            pending,
            stderr,
        })
    }

    fn call_blocking(
        &self,
        op: &str,
        input: &Value,
        directory: &str,
        timeout: Duration,
    ) -> Result<Value, String> {
        let mut guard = self
            .session
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let stale = guard.as_mut().is_some_and(|session| !session.alive());
        if stale {
            *guard = None;
        }
        if guard.is_none() {
            *guard = Some(self.spawn()?);
        }
        let id = {
            let mut next = self.next_id.lock().unwrap_or_else(|error| error.into_inner());
            let id = *next;
            *next += 1;
            id
        };
        let request = json!({
            "id": id,
            "op": op,
            "input": input,
            "directory": directory,
        });
        let line = serde_json::to_string(&request).map_err(|error| error.to_string())?;
        let result = guard
            .as_mut()
            .ok_or_else(|| "SSH device is not connected".to_string())?
            .call(&line, timeout);
        if result.is_err() {
            *guard = None;
        }
        let response = result?;
        if response.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(response)
        } else {
            Err(response
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("SSH device tool failed")
                .to_owned())
        }
    }

    pub async fn execute(
        self: &Arc<Self>,
        name: &str,
        input: Value,
        directory: &Path,
        timeout_ms: u64,
    ) -> Result<ToolOutput, String> {
        let this = self.clone();
        let op = name.to_owned();
        let directory = directory.to_string_lossy().into_owned();
        let timeout = Duration::from_millis(timeout_ms.clamp(1000, 610_000));
        let response = tokio::task::spawn_blocking(move || {
            this.call_blocking(&op, &input, &directory, timeout)
        })
        .await
        .map_err(|error| format!("SSH device task failed: {error}"))??;
        let content = response
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("(no output)")
            .to_owned();
        let metadata = response.get("metadata").cloned().filter(|value| value.is_object());
        Ok(ToolOutput {
            content: if content.is_empty() {
                "(no output)".to_owned()
            } else {
                content
            },
            metadata,
        })
    }

    /// Run an internal helper operation (for example remote MCP transport ops) over the persistent SSH session.
    pub async fn remote_op(
        self: &Arc<Self>,
        op: &str,
        input: Value,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        let this = self.clone();
        let op = op.to_owned();
        let directory = self.config.root.clone();
        let timeout = Duration::from_millis(timeout_ms.clamp(1000, 610_000));
        tokio::task::spawn_blocking(move || this.call_blocking(&op, &input, &directory, timeout))
            .await
            .map_err(|error| format!("SSH device task failed: {error}"))?
    }

    fn call_sync(&self, op: &str, input: &Value, root: &str) -> Result<Value, String> {
        self.call_blocking(op, input, root, Duration::from_secs(120))
    }

    pub fn list_entries(&self, path: &str) -> Result<Vec<(String, String)>, String> {
        let response = self.call_sync("_list", &json!({ "path": path }), path)?;
        let entries = response
            .pointer("/data/entries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(entries
            .into_iter()
            .filter_map(|entry| {
                Some((
                    entry.get("name")?.as_str()?.to_owned(),
                    entry
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("file")
                        .to_owned(),
                ))
            })
            .collect())
    }

    pub fn find_entries(
        &self,
        root: &str,
        query: &str,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, String)>, String> {
        let response = self.call_sync(
            "_find",
            &json!({ "root": root, "query": query, "kind": kind, "limit": limit }),
            root,
        )?;
        let entries = response
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(entries
            .into_iter()
            .filter_map(|entry| {
                Some((
                    entry.get("path")?.as_str()?.to_owned(),
                    entry
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("file")
                        .to_owned(),
                ))
            })
            .collect())
    }

    pub fn read_file_bytes(&self, path: &str, root: &str) -> Result<Vec<u8>, String> {
        let response = self.call_sync("_read_file", &json!({ "path": path }), root)?;
        let encoded = response
            .pointer("/data/base64")
            .and_then(Value::as_str)
            .unwrap_or_default();
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|error| format!("Invalid SSH file payload: {error}"))
    }

    pub fn write_file_bytes(&self, path: &str, root: &str, bytes: &[u8]) -> Result<String, String> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let response = self.call_sync(
            "_write_file",
            &json!({ "path": path, "content_base64": encoded }),
            root,
        )?;
        Ok(response
            .pointer("/data/path")
            .and_then(Value::as_str)
            .unwrap_or(path)
            .to_owned())
    }
}

fn expand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        let home = std::env::var("HOME")
            .ok()
            .or_else(|| std::env::var("USERPROFILE").ok())
            .unwrap_or_default();
        if !home.is_empty() {
            return PathBuf::from(home).join(rest).to_string_lossy().into_owned();
        }
    }
    path.to_owned()
}

/// Timeout for a tool call on an SSH device.
pub fn tool_timeout_ms(tool: &str, input: &Value) -> u64 {
    if matches!(tool, "shell" | "bash") {
        let requested = input
            .get("timeout")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .map(|value| value.round() as u64)
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(1000, 600_000);
        requested.saturating_add(15_000)
    } else {
        DEFAULT_TIMEOUT_MS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_root_follows_target_user() {
        assert_eq!(default_root("ubuntu@3.94.149.102"), "/home/ubuntu");
        assert_eq!(default_root("root@example.com"), "/root");
        assert_eq!(default_root("example.com"), "~");
    }

    #[test]
    fn tool_routing_lists_supported_tools() {
        for name in ["read", "write", "edit", "list", "glob", "grep", "shell", "bash"] {
            assert!(handles_tool(name), "{name}");
        }
        assert!(!handles_tool("patch"));
        assert!(!handles_tool("context"));
    }
}
