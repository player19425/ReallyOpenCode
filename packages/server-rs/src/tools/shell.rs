//! Built-in `shell` tool (also registered under the internal alias `bash`): run a shell command in
//! the session directory.

use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use super::{
    MAX_OUTPUT_BYTES, Tool, ToolContext, ToolError, ToolFuture, ToolMap, ToolOutput, resolve_path,
    truncate_utf8,
};

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;

struct ShellTool;

pub fn register(map: &mut ToolMap) {
    let tool: Arc<dyn Tool> = Arc::new(ShellTool);
    map.insert("shell".to_string(), tool.clone());
    // Internal alias kept for callers/config that still use `bash`.
    map.insert("bash".to_string(), tool);
}

impl Tool for ShellTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Execute a shell command and return its combined stdout and stderr. Commands run in the session working directory unless `workdir` is provided. The current session ID is available in the OPENCODE_SESSION_ID environment variable."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command string to execute"
                },
                "timeout": {
                    "type": "number",
                    "description": "Optional timeout in milliseconds (default 120000, capped at 600000)"
                },
                "workdir": {
                    "type": "string",
                    "description": "Working directory to execute the command in. Defaults to the session working directory."
                },
                "description": {
                    "type": "string",
                    "description": "Short description of what this command does"
                },
                "background": {
                    "type": "boolean",
                    "description": "Start the command in the background and return immediately (default: false)"
                }
            },
            "required": ["command"]
        })
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            let command = match input.get("command") {
                Some(Value::String(command)) if !command.trim().is_empty() => command.clone(),
                Some(Value::String(_)) => {
                    return Err(ToolError::new("field `command` must not be empty"));
                }
                _ => return Err(ToolError::new("missing required string field `command`")),
            };
            let timeout_ms = parse_timeout(&input, DEFAULT_TIMEOUT_MS, MAX_TIMEOUT_MS);
            let workdir = optional_string(&input, "workdir")?;
            let background = input
                .get("background")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let cwd = match workdir {
                Some(path) => resolve_path(&ctx.directory, &path),
                None => ctx.directory.clone(),
            };

            let configured = ctx
                .environment
                .iter()
                .find(|(name, _)| name == "OPENCODE_SHELL")
                .map(|(_, value)| value.as_str());
            let mut cmd = build_command(&command, configured);
            configure_shell_env(&mut cmd, &ctx.environment, &ctx.session_id, &ctx.agent);
            cmd.current_dir(&cwd).stdin(Stdio::null());

            if background {
                cmd.stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(false);
                let child = cmd.spawn().map_err(|error| {
                    ToolError::new(format!(
                        "failed to execute command in {}: {error}",
                        cwd.display()
                    ))
                })?;
                let pid = child.id();
                let metadata = json!({
                    "exitCode": Value::Null,
                    "timedOut": false,
                    "background": true,
                    "pid": pid,
                    "workdir": cwd.to_string_lossy(),
                    "command": command,
                    "shell": configured_shell_name(configured),
                    "truncated": false,
                });
                let content = match pid {
                    Some(pid) => format!("Command started in background (pid: {pid})"),
                    None => "Command started in background".to_string(),
                };
                return Ok(ToolOutput::text(content).with_metadata(metadata));
            }

            cmd.stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

            let mut child = cmd.spawn().map_err(|error| {
                ToolError::new(format!(
                    "failed to execute command in {}: {error}",
                    cwd.display()
                ))
            })?;
            let pid = child.id();
            let mut tree_guard = KillTreeGuard::new(pid);

            let stdout_sink = Arc::new(Mutex::new(Vec::new()));
            let stderr_sink = Arc::new(Mutex::new(Vec::new()));
            let mut stdout_task =
                tokio::spawn(drain_pipe(child.stdout.take(), Arc::clone(&stdout_sink)));
            let mut stderr_task =
                tokio::spawn(drain_pipe(child.stderr.take(), Arc::clone(&stderr_sink)));

            let mut timed_out = false;
            let status = match tokio::time::timeout(
                Duration::from_millis(timeout_ms),
                child.wait(),
            )
            .await
            {
                Ok(Ok(status)) => Some(status),
                Ok(Err(error)) => {
                    stdout_task.abort();
                    stderr_task.abort();
                    return Err(ToolError::new(format!(
                        "failed to wait for command: {error}"
                    )));
                }
                Err(_) => {
                    timed_out = true;
                    kill_process_tree(&mut child).await;
                    tree_guard.disarm();
                    None
                }
            };
            if !timed_out {
                tree_guard.disarm();
            }

            let reader_wait = if timed_out {
                Duration::from_millis(500)
            } else {
                Duration::from_secs(2)
            };
            let _ = tokio::time::timeout(reader_wait, async {
                let _ = (&mut stdout_task).await;
                let _ = (&mut stderr_task).await;
            })
            .await;
            if !stdout_task.is_finished() {
                stdout_task.abort();
            }
            if !stderr_task.is_finished() {
                stderr_task.abort();
            }

            let stdout_bytes = match stdout_sink.lock() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            };
            let stderr_bytes = match stderr_sink.lock() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            };

            let exit_code = match &status {
                Some(status) => match status.code() {
                    Some(code) => code,
                    None => -1,
                },
                None => -1,
            };

            let stdout = String::from_utf8_lossy(&stdout_bytes);
            let stderr = String::from_utf8_lossy(&stderr_bytes);
            let stdout = stdout.trim_end();
            let stderr = stderr.trim_end();
            let combined = match (stdout.is_empty(), stderr.is_empty()) {
                (true, true) => String::new(),
                (false, true) => stdout.to_string(),
                (true, false) => stderr.to_string(),
                (false, false) => format!("{stdout}\n\n[stderr]\n{stderr}"),
            };

            let truncated = combined.len() > MAX_OUTPUT_BYTES;
            let full_output_path = if truncated {
                save_full_output(&combined)
            } else {
                None
            };
            let bounded = truncate_head_tail(&combined, MAX_OUTPUT_BYTES);
            let mut content = if bounded.is_empty() {
                "(no output)".to_string()
            } else {
                bounded
            };
            if timed_out {
                content.push_str(&format!("\n\n[command timed out after {timeout_ms}ms]"));
            } else if exit_code != 0 {
                content.push_str(&format!("\n\n[exit code: {exit_code}]"));
            }

            let mut metadata = json!({
                "exitCode": exit_code,
                "timedOut": timed_out,
                "workdir": cwd.to_string_lossy(),
                "command": command,
                "shell": configured_shell_name(configured),
                "background": false,
                "pid": pid,
                "truncated": truncated,
            });
            if let Some(path) = &full_output_path {
                metadata["fullOutputPath"] = json!(path);
            }
            Ok(ToolOutput::text(content).with_metadata(metadata))
        })
    }
}

fn configured_shell_name(configured: Option<&str>) -> String {
    shell_command("", configured).0
}

fn save_full_output(text: &str) -> Option<String> {
    let path = std::env::temp_dir().join(format!(
        "opencode-shell-{}-{}.log",
        std::process::id(),
        crate::util::now_ms() as u64
    ));
    match std::fs::write(&path, text) {
        Ok(()) => Some(path.to_string_lossy().into_owned()),
        Err(_) => None,
    }
}

/// Replace the child environment with the uploaded session environment plus the standard agent
/// variables. A few essential OS variables are preserved so shells can start.
pub fn configure_shell_env(
    cmd: &mut Command,
    environment: &[(String, String)],
    session_id: &str,
    agent: &str,
) {
    cmd.env_clear();
    #[cfg(windows)]
    for name in [
        "SystemRoot",
        "windir",
        "SystemDrive",
        "ComSpec",
        "PATH",
        "PATHEXT",
        "TEMP",
        "TMP",
    ] {
        if let Ok(value) = std::env::var(name) {
            cmd.env(name, value);
        }
    }
    #[cfg(not(windows))]
    for name in ["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL"] {
        if let Ok(value) = std::env::var(name) {
            cmd.env(name, value);
        }
    }
    for (name, value) in environment {
        cmd.env(name, value);
    }
    #[cfg(windows)]
    {
        // An uploaded Unix/limited environment must not break bare Windows commands: restore a sane PATHEXT and
        // ComSpec even when the overlay supplied `.CPL`-only or empty values.
        let pick = |name: &str| {
            environment
                .iter()
                .rev()
                .find(|(key, value)| key.eq_ignore_ascii_case(name) && !value.trim().is_empty())
                .map(|(_, value)| value.clone())
                .or_else(|| std::env::var(name).ok().filter(|value| !value.trim().is_empty()))
        };
        let mut pathext = pick("PATHEXT").unwrap_or_default();
        let upper = pathext.to_ascii_uppercase();
        for ext in [".COM", ".EXE", ".BAT", ".CMD"] {
            if !upper.split(';').any(|part| part.trim() == ext) {
                if !pathext.is_empty() && !pathext.ends_with(';') {
                    pathext.push(';');
                }
                pathext.push_str(ext);
            }
        }
        cmd.env("PATHEXT", pathext);
        cmd.env("ComSpec", pick("ComSpec").unwrap_or_else(|| "cmd.exe".to_owned()));
    }
    cmd.env("OPENCODE_SESSION_ID", session_id)
        .env("AGENT", agent)
        .env("AI_AGENT", agent)
        .env("OPENCODE", "1");
}

/// Best-effort synchronous tree kill used when a shell future is cancelled/dropped.
struct KillTreeGuard {
    pid: Option<u32>,
    armed: bool,
}

impl KillTreeGuard {
    fn new(pid: Option<u32>) -> Self {
        Self { pid, armed: pid.is_some() }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for KillTreeGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(pid) = self.pid {
            kill_pid_tree_sync(pid);
        }
    }
}

fn kill_pid_tree_sync(pid: u32) {
    #[cfg(windows)]
    {
        let mut command = std::process::Command::new("taskkill");
        crate::util::hide_console_std(&mut command);
        let _ = command
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let mut command = std::process::Command::new("kill");
        let _ = command
            .args(["-TERM", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Kill the process and any descendants. On Windows uses `taskkill /T /F`; elsewhere relies on
/// killing the child process (and best-effort `kill` on its process group when available).
pub async fn kill_process_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        #[cfg(windows)]
        {
            let mut command = tokio::process::Command::new("taskkill");
            crate::util::hide_console(&mut command);
            let _ = command
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        #[cfg(not(windows))]
        {
            let _ = pid;
        }
    }
    let _ = child.kill().await;
}

/// The shell program and args for `command`, matching OpenCode: `shell` config / `OPENCODE_SHELL` selects it;
/// Windows defaults to PowerShell (full scripts work, not only cmd builtins), other platforms to `sh`.
pub fn shell_command(command: &str, configured: Option<&str>) -> (String, Vec<String>) {
    let configured = configured
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let selected = configured
        .clone()
        .or_else(|| {
            #[cfg(windows)]
            {
                Some("powershell.exe".to_owned())
            }
            #[cfg(not(windows))]
            {
                std::env::var("SHELL").ok()
            }
        })
        .unwrap_or_else(|| "sh".to_owned());
    let base = std::path::Path::new(&selected)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(selected.as_str())
        .to_ascii_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    match base {
        "cmd" => (selected, vec!["/C".to_owned(), command.to_owned()]),
        "powershell" | "pwsh" => {
            // Windows PowerShell 5.1 writes redirected output in the OEM code page and flattens native exit codes.
            // Force UTF-8 and propagate `$LASTEXITCODE` so non-zero native failures are visible to the tool.
            let script = format!(
                "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; & {{\n{command}\n}}; exit $LASTEXITCODE"
            );
            (
                selected,
                vec![
                    "-NoLogo".to_owned(),
                    "-NoProfile".to_owned(),
                    "-NonInteractive".to_owned(),
                    "-Command".to_owned(),
                    script,
                ],
            )
        }
        "zsh" => (
            selected,
            vec!["+o".to_owned(), "nomatch".to_owned(), "-c".to_owned(), command.to_owned()],
        ),
        _ => (selected, vec!["-c".to_owned(), command.to_owned()]),
    }
}

fn build_command(command: &str, configured: Option<&str>) -> Command {
    let (program, args) = shell_command(command, configured);
    let base = std::path::Path::new(&program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program.as_str())
        .to_ascii_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    #[cfg(windows)]
    if base == "cmd" && args.len() == 2 && args[0] == "/C" {
        // `std` escapes embedded quotes (\"...\") for cmd.exe, which cmd does not understand; raw_arg keeps the
        // command intact, matching `cmd /d /s /c "<command>"`.
        let mut cmd = Command::new(program);
        cmd.args(["/d", "/s", "/c"]);
        cmd.raw_arg(format!("\"{}\"", args[1]));
        crate::util::hide_console(&mut cmd);
        return cmd;
    }
    let _ = base;
    let mut cmd = Command::new(program);
    cmd.args(args);
    crate::util::hide_console(&mut cmd);
    cmd
}

async fn drain_pipe<R>(pipe: Option<R>, sink: Arc<Mutex<Vec<u8>>>)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let mut pipe = match pipe {
        Some(pipe) => pipe,
        None => return,
    };
    let mut buffer = [0u8; 8192];
    loop {
        match pipe.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => match sink.lock() {
                Ok(mut guard) => guard.extend_from_slice(&buffer[..read]),
                Err(poisoned) => poisoned.into_inner().extend_from_slice(&buffer[..read]),
            },
            Err(_) => break,
        }
    }
}

fn parse_timeout(input: &Value, default_ms: u64, max_ms: u64) -> u64 {
    let raw = match input.get("timeout") {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    match raw {
        Some(value) if value.is_finite() && value > 0.0 => {
            let rounded = value.round().clamp(1.0, max_ms as f64);
            rounded as u64
        }
        _ => default_ms,
    }
}

fn optional_string(input: &Value, field: &str) -> Result<Option<String>, ToolError> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ToolError::new(format!("field `{field}` must be a string"))),
    }
}

/// Keep roughly the first and last halves of an oversized output, with a marker in the middle.
fn truncate_head_tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let marker = format!("\n... ({} bytes omitted) ...\n", text.len());
    let budget = max.saturating_sub(marker.len());
    let head_budget = budget / 2;
    let tail_budget = budget.saturating_sub(head_budget);

    let mut head_end = head_budget.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len().saturating_sub(tail_budget);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    if tail_start < head_end {
        return truncate_utf8(text, max);
    }
    format!("{}{}{}", &text[..head_end], marker, &text[tail_start..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_context() -> ToolContext {
        ToolContext {
            session_id: "session-test".to_string(),
            agent: "build".to_string(),
            message_id: "message-test".to_string(),
            call_id: "call-test".to_string(),
            directory: std::env::temp_dir(),
            environment: Vec::new(),
            snapshot: None,
        }
    }

    #[tokio::test]
    async fn echoes_output_and_reports_success() {
        let ctx = test_context();
        let output = ShellTool
            .execute(json!({ "command": "echo hello" }), &ctx)
            .await
            .expect("echo should succeed");
        assert!(
            output.content.contains("hello"),
            "content: {}",
            output.content
        );
        let metadata = output.metadata.expect("metadata");
        assert_eq!(metadata.get("exitCode").and_then(Value::as_i64), Some(0));
        assert_eq!(
            metadata.get("timedOut").and_then(Value::as_bool),
            Some(false)
        );
    }

    #[tokio::test]
    async fn reports_nonzero_exit_code() {
        let ctx = test_context();
        let output = ShellTool
            .execute(json!({ "command": "exit 3" }), &ctx)
            .await
            .expect("exit command should still return output");
        assert!(
            output.content.contains("[exit code: 3]"),
            "content: {}",
            output.content
        );
        let metadata = output.metadata.expect("metadata");
        assert_eq!(metadata.get("exitCode").and_then(Value::as_i64), Some(3));
        assert_eq!(
            metadata.get("timedOut").and_then(Value::as_bool),
            Some(false)
        );
    }

    #[tokio::test]
    async fn uses_uploaded_session_environment_and_session_id() {
        let mut ctx = test_context();
        ctx.environment = vec![(
            "OPENCODE_TOOL_ENV".to_string(),
            "tool-env-value".to_string(),
        )];
        #[cfg(windows)]
        let command = "Write-Output \"$env:OPENCODE_TOOL_ENV $env:OPENCODE_SESSION_ID\"";
        #[cfg(not(windows))]
        let command = "printf '%s %s' \"$OPENCODE_TOOL_ENV\" \"$OPENCODE_SESSION_ID\"";
        let output = ShellTool
            .execute(json!({ "command": command }), &ctx)
            .await
            .expect("echo should succeed");
        assert!(output.content.contains("tool-env-value"), "content: {}", output.content);
        assert!(output.content.contains("session-test"), "content: {}", output.content);
    }

    #[tokio::test]
    async fn kills_command_after_timeout() {
        let ctx = test_context();
        let command = if cfg!(windows) {
            "Start-Sleep -Seconds 8"
        } else {
            "sleep 8"
        };
        let output = ShellTool
            .execute(json!({ "command": command, "timeout": 1000 }), &ctx)
            .await
            .expect("timeout should return output");
        assert!(
            output.content.contains("timed out"),
            "content: {}",
            output.content
        );
        let metadata = output.metadata.expect("metadata");
        assert_eq!(
            metadata.get("timedOut").and_then(Value::as_bool),
            Some(true)
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn powershell_propagates_native_exit_code_and_cmd_quotes_commands() {
        let mut ctx = test_context();
        let output = ShellTool
            .execute(json!({ "command": "cmd /c exit 7" }), &ctx)
            .await
            .expect("native failure returns output");
        let metadata = output.metadata.expect("metadata");
        assert_eq!(metadata.get("exitCode").and_then(Value::as_i64), Some(7), "content: {}", output.content);

        ctx.environment = vec![("OPENCODE_SHELL".into(), "cmd".into())];
        let output = ShellTool
            .execute(json!({ "command": "echo \"quoted value\" && exit /b 4" }), &ctx)
            .await
            .expect("cmd returns output");
        assert!(output.content.contains("quoted value"), "content: {}", output.content);
        let metadata = output.metadata.expect("metadata");
        assert_eq!(metadata.get("exitCode").and_then(Value::as_i64), Some(4));
    }

    #[test]
    fn truncates_head_and_tail() {
        let text = "a".repeat(200);
        let truncated = truncate_head_tail(&text, 100);
        assert!(truncated.len() <= 100);
        assert!(truncated.contains("bytes omitted"));
        assert!(truncated.starts_with('a'));
        assert!(truncated.ends_with('a'));
    }
}
