//! `server add|list|use|remove|status|pair|disconnect` and `connect`: named remote server profiles.

use std::io::BufRead;
use std::sync::Arc;
use std::time::Duration;

use opencode_api::client::{Auth, Client};
use opencode_api::error::Error as ApiError;
use opencode_api::generated::{ServerConnectInput, ServerInfo};
use opencode_api::transport::Reqwest;
use opencode_local::paths::Paths;
use opencode_local::servers::{self, Profile, ProfileKind, Secret, SshConfig};
use opencode_service::tunnel;
use opencode_util::{bail, err, error};
use serde_json::Value;

use super::Context;
use super::client::block_on;
use super::pair::is_loopback;
use super::ssh;
use crate::args::{
    ServerAddArgs, ServerArgs, ServerCommand, ServerDisconnectArgs, ServerPairArgs, ServerRemoveArgs, ServerStatusArgs,
    ServerUseArgs,
};
use crate::output::print;

const VERIFY_TIMEOUT: Duration = Duration::from_secs(5);

pub fn run(_context: &Context, args: &ServerArgs) -> error::Result<()> {
    let Some(command) = &args.command else { return crate::help::print(&["server"]) };
    let paths = Paths::from_env()?;
    match command {
        ServerCommand::Add(args) => block_on(add(args, &paths))??,
        ServerCommand::Pair(args) => block_on(pair(args, &paths))??,
        ServerCommand::List => list(&paths)?,
        ServerCommand::Use(args) => use_profile(args, &paths)?,
        ServerCommand::Remove(args) => remove(args, &paths)?,
        ServerCommand::Status(args) => block_on(status(args, &paths))??,
        ServerCommand::Disconnect(args) => disconnect(args, &paths)?,
    }
    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ValidatedUrl {
    pub url: String,
    pub loopback: bool,
    pub warning: Option<String>,
}

pub(crate) fn validate_url(input: &str, insecure_http: bool) -> error::Result<ValidatedUrl> {
    let trimmed = input.trim();
    let parsed = opencode_api::js::parse_url(trimmed).map_err(|cause| err!("Invalid server URL: {cause}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("Server URL must use http:// or https://");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("Server URL must not include credentials");
    }
    if parsed.query().is_some_and(|query| !query.is_empty())
        || parsed.fragment().is_some_and(|fragment| !fragment.is_empty())
    {
        bail!("Server URL must not include query parameters or a fragment");
    }
    let host = parsed.host_str().unwrap_or_default();
    let loopback = is_loopback(host);
    if parsed.scheme() == "http" && !loopback && !insecure_http {
        bail!("Refusing plain HTTP to non-loopback host \"{host}\"; use https:// or pass --insecure-http to allow it");
    }
    let warning = (parsed.scheme() == "http" && !loopback)
        .then(|| format!("Warning: Using insecure HTTP to non-loopback host {host}."));
    let url = parsed.as_str().trim_end_matches('/').to_owned();
    Ok(ValidatedUrl { url, loopback, warning })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PairLink {
    pub base: Option<String>,
    pub code: String,
}

pub(crate) fn parse_pair_link(input: &str) -> error::Result<PairLink> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        bail!("Pairing link or code cannot be empty");
    }
    if !trimmed.contains("://") {
        if trimmed.chars().any(char::is_whitespace) || trimmed.contains('/') {
            bail!("Invalid pairing code: {trimmed}");
        }
        return Ok(PairLink { base: None, code: trimmed.to_owned() });
    }
    let url = opencode_api::js::parse_url(trimmed).map_err(|cause| err!("Invalid pairing link: {cause}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("Pairing link must use http:// or https://");
    }
    const MARKER: &str = "/auth/connect/";
    let Some(position) = url.path().find(MARKER) else {
        bail!("Pairing link must contain /auth/connect/<code>");
    };
    let code = url.path()[position + MARKER.len()..].trim_end_matches('/');
    if code.is_empty() || code.contains('/') {
        bail!("Invalid pairing code in link");
    }
    let prefix = &url.path()[..position];
    let base = format!("{}{}", url.origin().ascii_serialization(), prefix.trim_end_matches('/'));
    Ok(PairLink { base: Some(base), code: code.to_owned() })
}

/// Parses `user@host[:port]` or `host[:port]`.
pub(crate) fn parse_ssh_spec(spec: &str) -> error::Result<SshConfig> {
    let spec = spec.trim();
    if spec.is_empty() || spec.chars().any(char::is_whitespace) {
        bail!("Invalid --ssh value: {spec}");
    }
    let (user, host_port) = match spec.rsplit_once('@') {
        Some((user, host)) if !user.is_empty() && !host.is_empty() => (Some(user.to_owned()), host),
        Some(_) => bail!("Invalid --ssh value: {spec}"),
        None => (None, spec),
    };
    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        let Some((host, after)) = rest.split_once(']') else { bail!("Invalid --ssh value: {spec}") };
        let port = match after.strip_prefix(':') {
            Some(port) => Some(parse_port(port, spec)?),
            None if after.is_empty() => None,
            None => bail!("Invalid --ssh value: {spec}"),
        };
        (host.to_owned(), port)
    } else if let Some((host, port)) = host_port.split_once(':') {
        if host.is_empty() || port.is_empty() || port.contains(':') || !port.bytes().all(|b| b.is_ascii_digit()) {
            bail!("Invalid --ssh value: {spec}");
        }
        (host.to_owned(), Some(parse_port(port, spec)?))
    } else {
        (host_port.to_owned(), None)
    };
    if host.is_empty() {
        bail!("Invalid --ssh value: {spec}");
    }
    Ok(SshConfig { host, user, port, key: None })
}

fn parse_port(port: &str, spec: &str) -> error::Result<u16> {
    match port.parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => bail!("Invalid SSH port in --ssh value: {spec}"),
    }
}

fn summary(profile: &Profile, secret: Option<&Secret>) -> String {
    let auth = match secret {
        Some(secret) => match secret.kind {
            servers::AuthKind::Password => "password",
            servers::AuthKind::Token => "token",
        },
        None => "none",
    };
    let mut lines = vec![
        format!("Profile: {}", profile.name),
        format!("ID: {}", profile.id),
        format!("URL: {}", profile.url),
        format!(
            "Kind: {}",
            match profile.kind {
                ProfileKind::Direct => "direct",
                ProfileKind::Ssh => "ssh",
                ProfileKind::SshDevice => "ssh-device",
            }
        ),
        format!("Auth: {auth}"),
    ];
    if let Some(ssh) = &profile.ssh {
        let port = ssh.port.map(|port| format!(":{port}")).unwrap_or_default();
        lines.push(format!("SSH: {}{port}", ssh.target()));
        if let Some(key) = &ssh.key {
            lines.push(format!("SSH key: {key}"));
        }
        if profile.kind != ProfileKind::SshDevice {
            lines.push(format!("Remote port: {}", profile.remote_port()));
        } else {
            lines.push("Mode: persistent SSH device (nothing to install on the host)".into());
        }
    }
    if let Some(directory) = &profile.directory {
        lines.push(format!("Directory: {directory}"));
    }
    lines.join("\n") + "\n"
}

fn read_stdin_password() -> error::Result<String> {
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

fn environment_password() -> Option<String> {
    ["OPENCODE_SERVER_PASSWORD", "OPENCODE_PASSWORD"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

#[derive(Default)]
struct Imported {
    url: Option<String>,
    password: Option<String>,
    port: Option<u16>,
}

async fn import_remote_service(ssh_config: &SshConfig) -> Option<Imported> {
    let registration = match ssh::read_file(ssh_config, ".local/state/opencode/service.json").await {
        Ok(value) => value,
        Err(_) => return None,
    };
    let config = ssh::read_file(ssh_config, ".config/opencode/service.json").await.ok().flatten();
    let mut imported = Imported::default();
    if let Some(bytes) = registration
        && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
    {
        imported.url = value.get("url").and_then(Value::as_str).map(|url| opencode_service::probe::loopback_url(url));
        imported.password =
            value.get("password").and_then(Value::as_str).filter(|password| !password.is_empty()).map(str::to_owned);
        imported.port = imported.url.as_deref().and_then(url_port);
    }
    if let Some(bytes) = config
        && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
    {
        if imported.password.is_none() {
            imported.password = value
                .get("password")
                .and_then(Value::as_str)
                .filter(|password| !password.is_empty())
                .map(str::to_owned);
        }
        if imported.port.is_none() {
            imported.port = value.get("port").and_then(Value::as_u64).and_then(|port| u16::try_from(port).ok());
        }
        if imported.url.is_none() {
            if let Some(port) = imported.port {
                imported.url = Some(format!("http://127.0.0.1:{port}"));
            }
        }
    }
    Some(imported)
}

fn url_port(url: &str) -> Option<u16> {
    opencode_api::js::parse_url(url).ok().and_then(|url| url.port())
}

async fn add(args: &ServerAddArgs, paths: &Paths) -> error::Result<()> {
    if args.password_stdin && args.password.is_some() {
        bail!("Pass --password or --password-stdin, not both");
    }
    let mut ssh_config = match &args.ssh {
        Some(spec) => {
            let mut config = parse_ssh_spec(spec)?;
            if let Some(key) = &args.ssh_key {
                config.key = Some(key.clone());
            }
            Some(config)
        }
        None => {
            if args.ssh_key.is_some() {
                bail!("--ssh-key requires --ssh");
            }
            None
        }
    };
    if args.ssh_device {
        if args.password_stdin || args.password.is_some() {
            bail!("--ssh-device does not use a server password");
        }
        let Some(ssh) = ssh_config.clone() else {
            bail!("--ssh-device requires --ssh user@host[:port]");
        };
        let root = args
            .directory
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| servers::default_remote_root(&ssh));
        let probe = ssh::run(&ssh, "command -v python3 >/dev/null 2>&1 && pwd", None).await?;
        if !probe.status.success() {
            let detail = ssh::stderr_text(&probe);
            bail!(
                "Remote host {} is not reachable over SSH or has no python3{}",
                ssh.target(),
                if detail.is_empty() { String::new() } else { format!(": {detail}") }
            );
        }
        let profile = Profile {
            id: opencode_local::id::v4(),
            name: args.name.clone(),
            url: String::new(),
            kind: ProfileKind::SshDevice,
            ssh: Some(ssh),
            remote_port: None,
            local_port: None,
            directory: Some(root),
            storage_key: String::new(),
            last_info: None,
        };
        let saved = servers::upsert(paths, profile, None)?;
        print(&summary(&saved, None))?;
        return Ok(());
    }
    let mut password = if args.password_stdin {
        Some(read_stdin_password()?)
    } else {
        args.password.clone().or_else(environment_password)
    };
    let mut url = args.url.clone();
    let mut remote_port = args.remote_port;
    if let Some(ssh_config) = ssh_config.as_mut()
        && let Some(imported) = import_remote_service(ssh_config).await
    {
        if password.is_none() {
            password = imported.password;
        }
        if url.is_none() {
            url = imported.url;
        }
        if remote_port.is_none() {
            remote_port = imported.port;
        }
    }
    let Some(raw_url) = url else {
        bail!("Missing server URL: pass --url <url> (or --ssh to import it)");
    };
    let validated = validate_url(&raw_url, args.insecure_http)?;
    if let Some(warning) = &validated.warning {
        eprintln!("{warning}");
    }
    let kind = if ssh_config.is_some() { ProfileKind::Ssh } else { ProfileKind::Direct };
    let parsed_url =
        opencode_api::js::parse_url(&validated.url).map_err(|cause| err!("Invalid server URL: {cause}"))?;
    let port_from_url = parsed_url.port();
    let profile = Profile {
        id: opencode_local::id::v4(),
        name: args.name.clone(),
        url: validated.url.clone(),
        kind,
        ssh: ssh_config,
        remote_port: if kind == ProfileKind::Ssh {
            Some(remote_port.or(port_from_url).unwrap_or(4096))
        } else {
            remote_port.or(port_from_url)
        },
        local_port: None,
        directory: args.directory.clone(),
        storage_key: servers::storage_key_for(&validated.url),
        last_info: None,
    };
    let mut verify_url = profile.url.clone();
    if profile.kind == ProfileKind::Ssh {
        match tunnel::ensure_tunnel(paths, &profile) {
            Ok(state) => verify_url = ssh::local_url(&profile.url, state.local_port)?,
            Err(cause) => bail!("Could not start SSH tunnel for \"{}\": {cause}", profile.name),
        }
    }
    let info = match verify_server(&verify_url, password.as_deref()).await {
        Ok(info) => info,
        Err(cause) => {
            if profile.kind == ProfileKind::Ssh {
                let _ = tunnel::stop_tunnel(paths, &profile);
            }
            return Err(cause);
        }
    };
    let mut profile = profile;
    profile.last_info = serde_json::to_value(&info).ok();
    let secret = password.map(Secret::password);
    let saved = servers::upsert(paths, profile, secret.clone())?;
    print(&summary(&saved, secret.as_ref()))?;
    Ok(())
}

async fn pair(args: &ServerPairArgs, paths: &Paths) -> error::Result<()> {
    let link = parse_pair_link(&args.link_or_code)?;
    let base = args.url.clone().or(link.base).ok_or_else(|| {
        err!("Pairing a plain code needs --url <base>, for example --url https://opencode.example.com")
    })?;
    let validated = validate_url(&base, args.insecure_http)?;
    if let Some(warning) = &validated.warning {
        eprintln!("{warning}");
    }
    let token = fetch_pair_token(&validated.url, &link.code).await?;
    let info = verify_server(&validated.url, Some(&token)).await?;
    let name = match &args.name {
        Some(name) if !name.trim().is_empty() => name.clone(),
        Some(_) => bail!("Profile name cannot be empty"),
        None => default_pair_name(paths, &validated.url)?,
    };
    let profile = Profile {
        id: opencode_local::id::v4(),
        name,
        url: validated.url.clone(),
        kind: ProfileKind::Direct,
        ssh: None,
        remote_port: url_port(&validated.url),
        local_port: None,
        directory: None,
        storage_key: servers::storage_key_for(&validated.url),
        last_info: serde_json::to_value(&info).ok(),
    };
    let secret = Secret::token(token);
    let saved = servers::upsert(paths, profile, Some(secret.clone()))?;
    print(&summary(&saved, Some(&secret)))?;
    Ok(())
}

fn default_pair_name(paths: &Paths, url: &str) -> error::Result<String> {
    let parsed = opencode_api::js::parse_url(url).map_err(|cause| err!("Invalid server URL: {cause}"))?;
    let host = parsed.host_str().unwrap_or("server");
    let base = match parsed.port() {
        Some(port) if is_loopback(host) => format!("{host}-{port}"),
        _ => host.to_owned(),
    };
    let mut name = base.clone();
    let mut suffix = 2;
    loop {
        match servers::find_name(paths, &name)? {
            Some(existing) if existing.url != url => {
                name = format!("{base}-{suffix}");
                suffix += 1;
            }
            _ => return Ok(name),
        }
    }
}

async fn fetch_pair_token(base_url: &str, code: &str) -> error::Result<String> {
    let transport = Arc::new(Reqwest::default());
    let client = Client::with_transport(base_url, transport)
        .map_err(|cause| err!("Invalid server URL: {cause}"))?
        .header("accept", "application/json");
    let input = ServerConnectInput { code: code.to_owned() };
    match tokio::time::timeout(VERIFY_TIMEOUT, client.server_connect(&input)).await {
        Ok(Ok(session)) => {
            if session.token.is_empty() {
                bail!("Pairing response did not include a token");
            }
            Ok(session.token)
        }
        Ok(Err(error)) => Err(api_error(base_url, false, &error)),
        Err(_) => bail!("Could not reach server at {base_url}: The operation timed out."),
    }
}

async fn verify_server(url: &str, credential: Option<&str>) -> error::Result<ServerInfo> {
    let transport = Arc::new(Reqwest::default());
    let client = Client::with_transport(url, transport)
        .map_err(|cause| err!("Invalid server URL: {cause}"))?
        .header("accept", "application/json");
    let client = match credential.filter(|value| !value.is_empty()) {
        Some(password) => client.auth(Auth::password(password)),
        None => client,
    };
    match tokio::time::timeout(VERIFY_TIMEOUT, client.server_info()).await {
        Ok(Ok(info)) => Ok(info),
        Ok(Err(error)) => Err(api_error(url, credential.is_some_and(|value| !value.is_empty()), &error)),
        Err(_) => bail!("Could not reach server at {url}: The operation timed out."),
    }
}

fn api_error(url: &str, had_credential: bool, error: &ApiError) -> error::Error {
    if error.reason() == "UnauthorizedError" {
        return match had_credential {
            true => err!("Server at {url} rejected the password"),
            false => err!("Server at {url} requires a password; pass --password-stdin or set OPENCODE_SERVER_PASSWORD"),
        };
    }
    match error {
        ApiError::Transport(cause) => err!("Could not reach server at {url}: {cause}"),
        _ => err!("Server at {url} did not provide a compatible V2 health response: {error}"),
    }
}

fn list(paths: &Paths) -> error::Result<()> {
    let store = servers::load(paths)?;
    let secrets = servers::load_secrets(paths)?;
    if store.profiles.is_empty() {
        return print("No server profiles.\n");
    }
    let width = store.profiles.iter().map(|profile| profile.name.len()).max().unwrap_or(0);
    let mut out = String::new();
    for profile in &store.profiles {
        let marker = if store.active.as_deref() == Some(profile.id.as_str()) { "*" } else { " " };
        let kind = match profile.kind {
            ProfileKind::Direct => "direct",
            ProfileKind::Ssh => "ssh",
            ProfileKind::SshDevice => "ssh-device",
        };
        let auth = secrets
            .profiles
            .get(&profile.id)
            .map(|secret| match secret.kind {
                servers::AuthKind::Password => "password",
                servers::AuthKind::Token => "token",
            })
            .unwrap_or("none");
        let ssh = profile
            .ssh
            .as_ref()
            .map(|ssh| {
                let port = ssh.port.map(|port| format!(":{port}")).unwrap_or_default();
                format!("  via {}{port}", ssh.target())
            })
            .unwrap_or_default();
        out.push_str(&format!(
            "{marker} {name:width$}  {kind:<10}  {url}  [{auth}]{ssh}\n",
            name = profile.name,
            url = if profile.url.is_empty() { "(persistent SSH)" } else { profile.url.as_str() },
        ));
    }
    print(&out)
}

fn use_profile(args: &ServerUseArgs, paths: &Paths) -> error::Result<()> {
    if args.target == "local" {
        servers::set_active(paths, Some("local"))?;
        return print("Active server: local\n");
    }
    let profile =
        servers::get(paths, &args.target)?.ok_or_else(|| err!("Server profile not found: {}", args.target))?;
    servers::set_active(paths, Some(&profile.name))?;
    print(&format!("Active server: {}\n", profile.name))
}

fn remove(args: &ServerRemoveArgs, paths: &Paths) -> error::Result<()> {
    let removed = servers::remove(paths, &args.name)?;
    let Some(profile) = removed else {
        bail!("Server profile not found: {}", args.name);
    };
    if profile.kind == ProfileKind::Ssh {
        let _ = tunnel::stop_tunnel(paths, &profile);
    }
    print(&format!("Removed server profile \"{}\".\n", profile.name))
}

fn disconnect(args: &ServerDisconnectArgs, paths: &Paths) -> error::Result<()> {
    let profile = servers::get(paths, &args.name)?.ok_or_else(|| err!("Server profile not found: {}", args.name))?;
    if profile.kind == ProfileKind::SshDevice {
        return print(&format!(
            "Profile \"{}\" uses a short-lived persistent SSH session per client; nothing to disconnect here.\n",
            profile.name
        ));
    }
    let stopped = tunnel::stop_tunnel(paths, &profile).map_err(|cause| err!("Failed to stop tunnel: {cause}"))?;
    if stopped {
        print(&format!("Disconnected tunnel for \"{}\".\n", profile.name))
    } else {
        print(&format!("No tunnel was running for \"{}\".\n", profile.name))
    }
}

async fn status(args: &ServerStatusArgs, paths: &Paths) -> error::Result<()> {
    let profile = match &args.name {
        Some(name) => servers::get(paths, name)?.ok_or_else(|| err!("Server profile not found: {name}"))?,
        None => match servers::active(paths)? {
            Some(profile) => profile,
            None => return print("Active server: local\n"),
        },
    };
    let active = servers::active(paths)?.is_some_and(|active| active.id == profile.id);
    let secret = servers::secret(paths, &profile.id)?;
    let auth = match &secret {
        Some(secret) => match secret.kind {
            servers::AuthKind::Password => "password",
            servers::AuthKind::Token => "token",
        },
        None => "none",
    };
    let mut lines = vec![
        format!("Name: {}", profile.name),
        format!("ID: {}", profile.id),
        format!("URL: {}", profile.url),
        format!(
            "Kind: {}",
            match profile.kind {
                ProfileKind::Direct => "direct",
                ProfileKind::Ssh => "ssh",
                ProfileKind::SshDevice => "ssh-device",
            }
        ),
        format!("Active: {}", if active { "yes" } else { "no" }),
        format!("Auth: {auth}"),
    ];
    if let Some(ssh) = &profile.ssh {
        let port = ssh.port.map(|port| format!(":{port}")).unwrap_or_default();
        lines.push(format!("SSH: {}{port}", ssh.target()));
        if profile.kind == ProfileKind::SshDevice {
            if let Some(key) = &ssh.key {
                lines.push(format!("SSH key: {key}"));
            }
            match profile.directory.as_deref() {
                Some(directory) => lines.push(format!("Directory: {directory}")),
                None => lines.push(format!("Directory: {}", servers::default_remote_root(ssh))),
            }
            lines.push("Mode: persistent SSH device (no OpenCode server required)".into());
            match ssh::run(ssh, "command -v python3 >/dev/null 2>&1", None).await {
                Ok(output) if output.status.success() => {
                    lines.push("Server: reachable over SSH (python3 ready)".into())
                }
                Ok(output) => lines.push(format!(
                    "Server: unreachable ({})",
                    ssh::stderr_text(&output)
                )),
                Err(cause) => lines.push(format!("Server: unreachable ({cause})")),
            }
            return print(&(lines.join("\n") + "\n"));
        }
        lines.push(format!("Remote port: {}", profile.remote_port()));
        let tunnel_state = tunnel::load_state(paths, &profile);
        let running = tunnel::running_tunnel(paths, &profile);
        lines.push(match (&tunnel_state, &running) {
            (_, Some(state)) => format!("Tunnel: running (pid {}, local port {})", state.pid, state.local_port),
            (Some(state), None) => format!("Tunnel: stopped (stale pid {})", state.pid),
            (None, None) => "Tunnel: stopped".to_owned(),
        });
        let verify_url = running.as_ref().map(|state| ssh::local_url(&profile.url, state.local_port)).transpose()?;
        match (verify_url, secret.as_ref().and_then(Secret::value)) {
            (Some(url), credential) => match verify_server(&url, credential).await {
                Ok(info) => lines.push(format!("Server: reachable (version {}, pid {})", info.version, info.pid)),
                Err(cause) => lines.push(format!("Server: unreachable ({cause})")),
            },
            (None, _) => lines.push("Server: disconnected".to_owned()),
        }
    } else {
        match verify_server(&profile.url, secret.as_ref().and_then(Secret::value)).await {
            Ok(info) => lines.push(format!("Server: reachable (version {}, pid {})", info.version, info.pid)),
            Err(cause) => lines.push(format!("Server: unreachable ({cause})")),
        }
    }
    print(&(lines.join("\n") + "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_links_and_codes_parse() {
        let link = parse_pair_link("https://opencode.example.com/auth/connect/abc123").unwrap();
        assert_eq!(link.base.as_deref(), Some("https://opencode.example.com"));
        assert_eq!(link.code, "abc123");
        let prefixed = parse_pair_link("http://127.0.0.1:4096/base/auth/connect/CODE7/").unwrap();
        assert_eq!(prefixed.base.as_deref(), Some("http://127.0.0.1:4096/base"));
        assert_eq!(prefixed.code, "CODE7");
        let plain = parse_pair_link("CODE7").unwrap();
        assert_eq!(plain.base, None);
        assert_eq!(plain.code, "CODE7");
        for bad in ["", "https://example.com/other/CODE", "https://example.com/auth/connect/", "bad code", "a/b"] {
            assert!(parse_pair_link(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn urls_validate_and_loopback_http_is_allowed() {
        let local = validate_url("http://127.0.0.1:4096/", false).unwrap();
        assert_eq!(local.url, "http://127.0.0.1:4096");
        assert!(local.loopback && local.warning.is_none());
        assert!(validate_url("http://localhost:4096", false).unwrap().loopback);
        let refused = validate_url("http://example.com", false).unwrap_err().to_string();
        assert!(refused.contains("--insecure-http"), "{refused}");
        let allowed = validate_url("http://example.com/", true).unwrap();
        assert_eq!(allowed.url, "http://example.com");
        assert!(allowed.warning.is_some());
        assert!(validate_url("https://example.com/", false).unwrap().warning.is_none());
        assert!(validate_url("ftp://example.com", false).is_err());
        assert!(validate_url("https://user:pass@example.com", false).is_err());
        assert!(validate_url("https://example.com?x=1", false).is_err());
    }

    #[test]
    fn ssh_specs_parse_user_host_and_port() {
        assert_eq!(
            parse_ssh_spec("ubuntu@api.example.com:2222").unwrap(),
            SshConfig { host: "api.example.com".into(), user: Some("ubuntu".into()), port: Some(2222), key: None }
        );
        assert_eq!(
            parse_ssh_spec("api.example.com").unwrap(),
            SshConfig { host: "api.example.com".into(), user: None, port: None, key: None }
        );
        assert_eq!(
            parse_ssh_spec("ubuntu@[::1]:2200").unwrap(),
            SshConfig { host: "::1".into(), user: Some("ubuntu".into()), port: Some(2200), key: None }
        );
        for bad in ["", "user@", "@host", "host:0", "host:notaport", "has space"] {
            assert!(parse_ssh_spec(bad).is_err(), "{bad}");
        }
    }
}
