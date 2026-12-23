//! SSH helpers shared by remote profile commands and config sync.

use std::process::Stdio;
use std::time::Duration;

use opencode_local::servers::SshConfig;
use opencode_util::{bail, err, error};
use tokio::io::AsyncWriteExt;

pub const CONNECT_TIMEOUT: u64 = 8;
const SSH_TIMEOUT: Duration = Duration::from_secs(30);

/// OpenSSH arguments up to and including the target, before the remote command.
pub fn base_args(ssh: &SshConfig, connect_timeout: u64) -> Vec<String> {
    let mut args = Vec::new();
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
        format!("ConnectTimeout={connect_timeout}"),
        ssh.target(),
    ]);
    args
}

/// POSIX single-quote escaping.
pub fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// A remote path under `$HOME`, shell-safe as an expression (not wrapped in quotes as a whole).
pub fn home_path(relative: &str) -> String {
    format!("\"$HOME\"/{}", quote(relative))
}

pub fn stderr_text(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_owned()
}

pub async fn run(ssh: &SshConfig, command: &str, input: Option<Vec<u8>>) -> error::Result<std::process::Output> {
    let mut process = tokio::process::Command::new("ssh");
    process.args(base_args(ssh, CONNECT_TIMEOUT)).arg(command);
    process.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
    process.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = process.spawn().map_err(|cause| err!("Failed to run ssh: {cause}"))?;
    let future = async {
        if let Some(bytes) = input {
            let Some(mut stdin) = child.stdin.take() else { unreachable!("stdin is piped") };
            stdin.write_all(&bytes).await?;
            drop(stdin);
        }
        child.wait_with_output().await
    };
    match tokio::time::timeout(SSH_TIMEOUT, future).await {
        Ok(output) => Ok(output?),
        Err(_) => bail!("ssh timed out after {}s", SSH_TIMEOUT.as_secs()),
    }
}

/// Reads a remote file over SSH. `Ok(None)` when the file does not exist.
pub async fn read_file(ssh: &SshConfig, relative: &str) -> error::Result<Option<Vec<u8>>> {
    let path = home_path(relative);
    let output = run(ssh, &format!("if [ -f {path} ]; then cat {path}; else exit 44; fi"), None).await?;
    if output.status.code() == Some(44) {
        return Ok(None);
    }
    if !output.status.success() {
        bail!("ssh read failed: {}", stderr_text(&output));
    }
    Ok(Some(output.stdout))
}

/// Writes a remote file atomically: mode 0600 temp, optional mode restore, then rename.
pub async fn write_file(ssh: &SshConfig, relative: &str, bytes: Vec<u8>, mode: Option<&str>) -> error::Result<()> {
    let path = home_path(relative);
    let temp = home_path(&format!("{relative}.tmp.{}", std::process::id()));
    let mode = mode.filter(|mode| !mode.is_empty() && mode.bytes().all(|byte| (b'0'..=b'7').contains(&byte)));
    let mut command = format!("umask 077; tmp={temp}; cat > \"$tmp\" && ");
    if let Some(mode) = mode {
        command.push_str(&format!("chmod {} \"$tmp\" && ", quote(mode)));
    }
    command.push_str(&format!("mv \"$tmp\" {path}"));
    let output = run(ssh, &command, Some(bytes)).await?;
    if !output.status.success() {
        bail!("ssh write failed: {}", stderr_text(&output));
    }
    Ok(())
}

/// The octal mode of a remote file, best effort.
pub async fn file_mode(ssh: &SshConfig, relative: &str) -> Option<String> {
    let path = home_path(relative);
    let command =
        format!("if [ -f {path} ]; then (stat -c %a {path} 2>/dev/null || stat -f %Lp {path} 2>/dev/null); fi");
    let output = run(ssh, &command, None).await.ok()?;
    if !output.status.success() {
        return None;
    }
    let mode = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!mode.is_empty() && mode.bytes().all(|byte| (b'0'..=b'7').contains(&byte))).then_some(mode)
}

/// Copies a remote file to `<path>.bak.<suffix>` when it exists.
pub async fn backup_file(ssh: &SshConfig, relative: &str, suffix: &str) -> error::Result<bool> {
    let path = home_path(relative);
    let backup = home_path(&format!("{relative}.bak.{suffix}"));
    let command = format!("if [ -e {path} ]; then cp -p {path} {backup} && echo 1; else echo 0; fi");
    let output = run(ssh, &command, None).await?;
    if !output.status.success() {
        bail!("ssh backup failed: {}", stderr_text(&output));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim() == "1")
}

/// Rewrites a remote URL to `127.0.0.1:<local_port>`, keeping scheme and base path.
pub fn local_url(remote: &str, local_port: u16) -> error::Result<String> {
    let parsed = opencode_api::js::parse_url(remote).map_err(|cause| err!("{remote}: {cause}"))?;
    let path = parsed.path().trim_end_matches('/');
    let query = parsed.query().filter(|query| !query.is_empty()).map(|query| format!("?{query}")).unwrap_or_default();
    Ok(format!("{}://127.0.0.1:{local_port}{path}{query}", parsed.scheme()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_args_quote_and_forward_options() {
        let ssh = SshConfig {
            host: "api.example.com".into(),
            user: Some("ubuntu".into()),
            port: Some(2222),
            key: Some("/keys/id".into()),
        };
        assert_eq!(
            base_args(&ssh, 8),
            ["-i", "/keys/id", "-p", "2222", "-o", "BatchMode=yes", "-o", "ConnectTimeout=8", "ubuntu@api.example.com",]
        );
        assert_eq!(quote("a'b"), "'a'\\''b'");
        assert_eq!(home_path(".config/opencode/opencode.json"), "\"$HOME\"/'.config/opencode/opencode.json'");
        assert_eq!(local_url("http://127.0.0.1:4096/base/", 5000).unwrap(), "http://127.0.0.1:5000/base");
        assert_eq!(local_url("https://example.com", 5000).unwrap(), "https://127.0.0.1:5000");
    }
}
