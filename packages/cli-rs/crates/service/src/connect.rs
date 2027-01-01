//! Resolves an explicit server, standalone process, or shared service. Only the client's own channel is eligible for
//! version replacement.

use opencode_api::error::Error as ApiError;
use opencode_api::transport::Transport;
use opencode_local::channel::Channels;
use opencode_local::paths::Paths;
use opencode_local::registration;
use opencode_local::servers::{self, Profile, ProfileKind};
use opencode_local::service_config::{self, ServiceConfig};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::discover;
use crate::ensure;
use crate::probe::Endpoint;
use crate::standalone;
use crate::ts_command::TsCommand;

pub use crate::ensure::Reason;

pub const SERVER_TIMEOUT: Duration = Duration::from_secs(5);
/// The service channel used by the native server when `OPENCODE_CHANNEL` is unset, so its background service
/// coexists with an already-running TypeScript OpenCode service instead of sharing its registration and port.
pub const NATIVE_CHANNEL: &str = "reallyopencode";

/// What the command line asked for.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub server: Option<String>,
    pub standalone: bool,
    /// This client's version, for the mismatch warning.
    pub client_version: String,
    /// Use a standalone server instead of starting the service when none runs (`autostart: false`,
    /// which `run` uses so a one-off run leaves no service behind).
    pub standalone_fallback: bool,
    /// Ignore the active remote profile and resolve this machine's local service instead.
    pub local_only: bool,
    /// Restart a service older than the resolved TypeScript binary, in the client's own channel. Otherwise accept any
    /// version.
    pub replace: bool,
    /// Runs once before the service is started or restarted, for "Starting background server..." and "Restarting
    /// background server (version mismatch)...".
    pub on_start: Option<fn(&ensure::Reason)>,
}

/// The environment `resolve` reads.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Env {
    /// Falls back to `OPENCODE_SERVER_PASSWORD` when `OPENCODE_PASSWORD` is unset.
    pub password: Option<String>,
    /// `OPENCODE_CHANNEL`.
    pub channel: Option<String>,
    /// `OPENCODE_PRINT_LOGS=1`, which `--print-logs` sets.
    pub print_logs: bool,
    /// `OPENCODE_SERVER_BIN`, the native server binary that serves.
    pub server_bin: Option<String>,
    /// `OPENCODE_TS_BIN`, the TypeScript binary that serves when no native server is available.
    pub ts_bin: Option<String>,
}

impl std::fmt::Debug for Env {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Env")
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("channel", &self.channel)
            .field("print_logs", &self.print_logs)
            .field("server_bin", &self.server_bin)
            .field("ts_bin", &self.ts_bin)
            .finish()
    }
}

impl Env {
    pub fn from_env() -> Self {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Self {
        // Effect's `Config.Redacted` takes an empty value as set, so an empty password is sent.
        Self {
            password: var("OPENCODE_PASSWORD").or_else(|| var("OPENCODE_SERVER_PASSWORD")),
            channel: var("OPENCODE_CHANNEL").filter(|channel| !channel.is_empty()),
            print_logs: var("OPENCODE_PRINT_LOGS").as_deref() == Some("1"),
            server_bin: var(TsCommand::SERVER_VAR),
            ts_bin: var(TsCommand::VAR),
        }
    }

    fn ts(&self) -> TsCommand {
        self.ts_with(
            |name| std::env::var_os(name),
            cfg!(windows),
            opencode_util::bundle::server_bin(),
            opencode_util::bundle::server(),
        )
    }

    /// Whether standalone servers resolve to the native `opencode-server`, which understands `--ephemeral`.
    pub fn native_server(&self) -> bool {
        self.ts().is_native_server()
    }

    /// `server_bin` stands in for `OPENCODE_SERVER_BIN`, and `ts_bin` for `OPENCODE_TS_BIN`; `PATH` and `PATHEXT`
    /// come from `var`; `bundled_server` and `bundled_ts` are the binaries beside this executable.
    fn ts_with(
        &self,
        var: impl Fn(&str) -> Option<std::ffi::OsString>,
        windows: bool,
        bundled_server: Option<PathBuf>,
        bundled_ts: Option<PathBuf>,
    ) -> TsCommand {
        TsCommand::resolve_server(
            |name| match name {
                TsCommand::SERVER_VAR => self.server_bin.clone().map(Into::into),
                TsCommand::VAR => self.ts_bin.clone().map(Into::into),
                _ => var(name),
            },
            windows,
            bundled_server,
            bundled_ts,
        )
    }
}

/// A server the client can use.
#[derive(Clone, Debug, PartialEq)]
pub struct Connection {
    pub endpoint: Endpoint,
    /// The version the server reported.
    pub version: String,
    /// The server implementation reported by `/api/info`: `rust` for `opencode-server`; `None` for the
    /// TypeScript server, which does not report one.
    pub runtime: Option<String>,
    pub source: Source,
    /// A warning already printed for an explicit server. A discovered service's version mismatch is only logged.
    pub warning: Option<String>,
    /// The server profile this connection used, when it came from one.
    pub profile: Option<Profile>,
}

/// Where the server came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// `--server`.
    Server,
    /// A registered background service, found or started, and the process it answered from.
    Service { channel: String, file: PathBuf, pid: u32 },
    /// A private server for this client; dropping the last handle stops it.
    Standalone(Arc<standalone::Server>),
}

impl Connection {
    /// The executable the server's process runs, for a service or a standalone server, which run on this machine; not
    /// for `--server`, which may be on another. `None` where the platform does not tell
    /// ([`discover::process_executable`]).
    pub fn executable(&self) -> Option<PathBuf> {
        match &self.source {
            Source::Server => None,
            Source::Service { pid, .. } => discover::process_executable(*pid),
            Source::Standalone(server) => discover::process_executable(server.pid),
        }
    }
}

/// A connection failure, with the TypeScript client's text.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct Error {
    pub message: String,
    /// Set for tagged upstream errors such as `ServiceConfig.InvalidError` so the CLI prints their tag.
    pub tag: Option<&'static str>,
}

impl Error {
    fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), tag: None }
    }

    fn config(error: service_config::Error) -> Self {
        match &error {
            service_config::Error::InvalidConfig { .. } => {
                Self { message: error.to_string(), tag: Some(service_config::INVALID_ERROR_TAG) }
            }
            _ => Self::new(format!("Failed to read the service config: {error}")),
        }
    }
}

/// Finds the server to use: `--server`, else standalone, else a registered service.
pub async fn resolve(
    transport: Arc<dyn Transport>,
    paths: &Paths,
    env: &Env,
    options: &Options,
) -> Result<Connection, Error> {
    if options.server.is_some() && options.standalone {
        return Err(Error::new("--server and --standalone cannot be combined"));
    }
    if options.standalone {
        return start_standalone(transport, env).await;
    }
    if let Some(url) = &options.server {
        if let Some(connection) = profile_connection(transport.clone(), paths, env, options, url).await? {
            return Ok(connection);
        }
        let endpoint = Endpoint::new(url, env.password.clone());
        let (version, runtime) = server_version(transport, &endpoint).await?;
        let warning = mismatch(env, &endpoint, &version, options);
        if let Some(warning) = &warning {
            eprintln!("{warning}");
        }
        return Ok(Connection { endpoint, version, runtime, source: Source::Server, warning, profile: None });
    }
    if !options.local_only
        && let Some(connection) = active_profile_connection(transport.clone(), paths, env, options).await?
    {
        return Ok(connection);
    }
    let channels = Channels::from_vars(|name| match name {
        "OPENCODE_CHANNEL" => env.channel.clone().map(Into::into),
        _ => None,
    });
    let config = ServiceConfig::new(paths, &channels.channel).read().map_err(Error::config)?;
    if config.disabled == Some(true) {
        if options.local_only {
            return Err(Error::new(
                "The local background service is disabled; enable it or choose a remote server",
            ));
        }
        return start_standalone(transport, env).await;
    }
    let own = registration::Files::new(paths, &channels.channel).file;
    let found = match discover::discover_with(
        transport.as_ref(),
        paths,
        env.channel.as_deref(),
        &discover::Owner::new(env.ts()),
    )
    .await
    {
        Ok(found) => found,
        Err(_) if options.standalone_fallback => return start_standalone(transport, env).await,
        Err(missing) => {
            ensure_missing(transport.clone(), paths, env, &config, own.clone(), options.on_start, missing).await?
        }
    };
    // TS's `local` build registers in channel `local`, so it never restarts the shared service. This client's channel
    // defaults to `latest`, and no TS binary there reports `local`: a `local` build restarts only in channel `local`.
    let local = options.client_version == "local" && channels.channel != "local";
    let server_command = env.ts();
    let native_server = server_command.is_native_server();
    // A version mismatch is not permission to replace another runtime's service.
    let foreign_service = native_server
        && found.service.runtime.as_deref() != Some("rust")
        && !discover::runs(&server_command, found.service.registration.pid);
    if foreign_service {
        if options.local_only {
            return Err(Error::new("Another OpenCode runtime owns this service. Choose a separate native channel."));
        }
        return start_standalone(transport, env).await;
    }
    let found = {
        let newer = match options.replace && !local && found.file == own {
            true => newer_binary(env, &found).await,
            false => None,
        };
        match newer {
            Some(version) => {
                run_ensure(transport, paths, env, &config, found.file, Some(version), options.on_start).await?
            }
            None => found,
        }
    };
    log::info!(
        "service connected channel={} file={} url={}",
        found.channel,
        found.file.display(),
        found.service.endpoint.url
    );
    let version = found.service.version.clone().unwrap_or_default();
    if let Some(warning) = mismatch(env, &found.service.endpoint, &version, options) {
        log::warn!("{warning}");
    }
    let pid = found.service.registration.pid;
    let runtime = found.service.runtime.clone();
    Ok(Connection {
        endpoint: found.service.endpoint,
        version,
        runtime,
        source: Source::Service { channel: found.channel, file: found.file, pid },
        warning: None,
        profile: None,
    })
}

// A profile name/id, or an active profile, replaces the ordinary service path. A raw URL falls back to the
// existing explicit `--server` path.
async fn profile_connection(
    transport: Arc<dyn Transport>,
    paths: &Paths,
    env: &Env,
    options: &Options,
    value: &str,
) -> Result<Option<Connection>, Error> {
    let resolved = servers::resolve_arg(paths, value).map_err(profile_error)?;
    let Some((url, credential, profile)) = resolved.filter(|(_, _, profile)| !profile.id.is_empty()) else {
        return Ok(None);
    };
    connect_profile(transport, paths, env, options, url, credential, profile).await.map(Some)
}

async fn active_profile_connection(
    transport: Arc<dyn Transport>,
    paths: &Paths,
    env: &Env,
    options: &Options,
) -> Result<Option<Connection>, Error> {
    let Some(profile) = servers::active(paths).map_err(profile_error)? else { return Ok(None) };
    let secret = servers::secret(paths, &profile.id).map_err(profile_error)?;
    let credential = secret.and_then(|secret| secret.value().map(str::to_owned));
    connect_profile(transport, paths, env, options, profile.url.clone(), credential, profile).await.map(Some)
}

async fn connect_profile(
    transport: Arc<dyn Transport>,
    paths: &Paths,
    env: &Env,
    options: &Options,
    remote_url: String,
    credential: Option<String>,
    profile: Profile,
) -> Result<Connection, Error> {
    if profile.kind == ProfileKind::SshDevice {
        // Native SSH device: the remote host needs only ssh + python3. Start a private local server that routes
        // file/search/shell tools over one persistent SSH session.
        let ssh = profile
            .ssh
            .as_ref()
            .ok_or_else(|| Error::new(format!("SSH device \"{}\" has no SSH configuration", profile.name)))?;
        let root = profile
            .directory
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| servers::default_remote_root(ssh));
        let mut vars: Vec<(&str, String)> = vec![
            ("OPENCODE_SSH_TARGET", ssh.target()),
            ("OPENCODE_SSH_ROOT", root),
            ("OPENCODE_SSH_NAME", profile.name.clone()),
        ];
        if let Some(port) = ssh.port {
            vars.push(("OPENCODE_SSH_PORT", port.to_string()));
        }
        if let Some(key) = ssh.key.as_ref().filter(|key| !key.is_empty()) {
            vars.push(("OPENCODE_SSH_KEY", key.clone()));
        }
        // Serialize environment injection and server spawn so concurrent panes opening different SSH devices cannot
        // read each other's target variables.
        static SSH_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _guard = SSH_ENV_LOCK.lock().await;
        // SAFETY: set immediately before spawning the child that inherits these variables, then removed below.
        #[allow(unsafe_code)]
        for (name, value) in &vars {
            unsafe {
                std::env::set_var(name, value);
            }
        }
        let result = start_standalone(transport, env).await;
        #[allow(unsafe_code)]
        for (name, _) in &vars {
            unsafe {
                std::env::remove_var(name);
            }
        }
        let mut connection = result?;
        connection.profile = Some(profile);
        return Ok(connection);
    }
    let url = if profile.kind == ProfileKind::Ssh {
        let tunnel = crate::tunnel::ensure_tunnel(paths, &profile)
            .map_err(|error| Error::new(format!("SSH tunnel for \"{}\" failed: {error}", profile.name)))?;
        local_url(&remote_url, tunnel.local_port)?
    } else {
        remote_url
    };
    let endpoint = Endpoint::new(url, credential.or_else(|| env.password.clone()));
    let (version, runtime) = server_version(transport, &endpoint).await?;
    let warning = mismatch(env, &endpoint, &version, options);
    if let Some(warning) = &warning {
        eprintln!("{warning}");
    }
    Ok(Connection { endpoint, version, runtime, source: Source::Server, warning, profile: Some(profile) })
}

fn local_url(remote: &str, local_port: u16) -> Result<String, Error> {
    let parsed = opencode_api::js::parse_url(remote).map_err(|error| Error::new(format!("{remote}: {error}")))?;
    let path = parsed.path().trim_end_matches('/');
    let query = parsed.query().filter(|query| !query.is_empty()).map(|query| format!("?{query}")).unwrap_or_default();
    Ok(format!("{}://127.0.0.1:{local_port}{path}{query}", parsed.scheme()))
}

fn profile_error(error: servers::Error) -> Error {
    Error::new(format!("Failed to read server profiles: {error}"))
}

/// Rediscovers the registered service after disconnecting, starting one quietly if necessary.
pub async fn reconnect(transport: Arc<dyn Transport>, paths: &Paths, env: &Env) -> Result<discover::Found, Error> {
    let mut effective = env.clone();
    let native = effective.ts().is_native_server();
    if native && effective.channel.is_none() {
        effective.channel = Some(NATIVE_CHANNEL.to_string());
    }
    let found = discover::discover_with(
        transport.as_ref(),
        paths,
        effective.channel.as_deref(),
        &discover::Owner::new(effective.ts()),
    )
    .await;
    let native_found = |found: &discover::Found| {
        !native
            || found.service.runtime.as_deref() == Some("rust")
            || discover::runs(&effective.ts(), found.service.registration.pid)
    };
    match found {
        Ok(found) if native_found(&found) => Ok(found),
        found => {
            // Another runtime owns the shared registration (or nothing answered): start/find the native service
            // on its own channel instead of reusing or stopping the TypeScript OpenCode service.
            let missing = match found {
                Err(missing) => missing,
                Ok(_) => discover::Missing { reason: None, pending: None },
            };
            let channel = Channels::from_vars(|name| match name {
                "OPENCODE_CHANNEL" => effective.channel.clone().map(Into::into),
                _ => None,
            })
            .channel;
            let config = ServiceConfig::new(paths, &channel).read().map_err(Error::config)?;
            let file = registration::Files::new(paths, &channel).file;
            ensure_missing(transport, paths, &effective, &config, file, None, missing).await
        }
    }
}

// Never start a second service beside one that is starting or unresponsive.
async fn ensure_missing(
    transport: Arc<dyn Transport>,
    paths: &Paths,
    env: &Env,
    config: &service_config::Info,
    file: PathBuf,
    on_start: Option<fn(&ensure::Reason)>,
    missing: discover::Missing,
) -> Result<discover::Found, Error> {
    if missing.pending.is_none()
        && let Some(reason) = missing.reason
    {
        return Err(Error::new(reason));
    }
    run_ensure(transport, paths, env, config, missing.pending.unwrap_or(file), None, on_start).await
}

// The version of the resolved binary when the service is older than it, and so is restarted on it. The client's own
// version says nothing here: a release ships a published server under that server's version. A service of the same
// version is the user's own install, and a newer one may have moved the database past what this binary knows, so both
// are used as they are, as is any service when either version is unknown.
async fn newer_binary(env: &Env, found: &discover::Found) -> Option<String> {
    let ts = env.ts();
    let running = found.service.version.as_deref()?;
    if discover::runs(&ts, found.service.registration.pid) {
        return None;
    }
    let binary = discover::binary_version(&ts).await?;
    if discover::older(running, &binary) {
        return Some(binary);
    }
    log::info!("background service version={running} is not older than {binary} of {:?}; not restarted", ts.program);
    None
}

// `ensure` on `file` with the service config's environment, requiring `version` of the service registered there.
async fn run_ensure(
    transport: Arc<dyn Transport>,
    paths: &Paths,
    env: &Env,
    config: &service_config::Info,
    file: PathBuf,
    version: Option<String>,
    on_start: Option<fn(&ensure::Reason)>,
) -> Result<discover::Found, Error> {
    let mut ensure_options = ensure::Options::new(file, paths.state.clone(), &env.ts());
    ensure_options.env = service_config::process_env(config.env.as_ref()).unwrap_or_default().into_iter().collect();
    if env.ts().is_native_server()
        && let Some(channel) = &env.channel
    {
        ensure_options
            .env
            .push(("OPENCODE_CHANNEL".to_string(), channel.clone()));
    }
    ensure_options.version = version;
    let ensured = ensure::ensure(transport, &ensure_options, &mut |reason| {
        if let Some(on_start) = on_start {
            on_start(&reason);
        }
    })
    .await
    .map_err(|error| Error::new(error.0))?;
    Ok(discover::Found { channel: discover::channel_of(&ensured.file), service: ensured.service, file: ensured.file })
}

// A release knows the server it ships with, and warns of an older one. Any other build has the server's own version.
fn mismatch(env: &Env, endpoint: &Endpoint, version: &str, options: &Options) -> Option<String> {
    if let Some(shipped) = discover::shipped_version(&env.ts()) {
        return discover::older(version, &shipped).then(|| {
            format!(
                "Warning: Server at {} has version {version}; this client comes with {shipped}. Continuing anyway.",
                endpoint.url
            )
        });
    }
    (version != options.client_version).then(|| {
        format!(
            "Warning: Server at {} has version {version}; this client is {}. Continuing anyway.",
            endpoint.url, options.client_version
        )
    })
}

async fn server_version(
    transport: Arc<dyn Transport>,
    endpoint: &Endpoint,
) -> Result<(String, Option<String>), Error> {
    let client = endpoint.client(transport).map_err(|error| connect_error(endpoint, &error))?;
    match tokio::time::timeout(SERVER_TIMEOUT, client.server_info()).await {
        Ok(Ok(info)) => Ok((info.version, info.runtime)),
        Ok(Err(error)) => Err(connect_error(endpoint, &error)),
        // The abort signal of the TypeScript client fails the fetch as a transport error.
        Err(_) => Err(Error::new(format!("Could not reach server at {}: The operation timed out.", endpoint.url))),
    }
}

fn connect_error(endpoint: &Endpoint, error: &ApiError) -> Error {
    let url = &endpoint.url;
    if error.reason() == "UnauthorizedError" {
        return Error::new(match endpoint.auth {
            None => format!("Server at {url} requires a password; set OPENCODE_PASSWORD"),
            Some(_) => format!("Server at {url} rejected the password"),
        });
    }
    if let ApiError::Transport(cause) = error {
        return Error::new(format!("Could not reach server at {url}: {cause}"));
    }
    Error::new(format!("Server at {url} did not provide a compatible V2 health response: {error}"))
}

async fn start_standalone(transport: Arc<dyn Transport>, env: &Env) -> Result<Connection, Error> {
    let command = env.ts();
    let directory = std::env::current_dir()
        .map_err(|error| Error::new(format!("Failed to read the working directory: {error}")))?;
    let server = standalone::start(&command.standalone(), &directory, env.print_logs)
        .await
        .map_err(|error| Error::new(error.0))?;
    let (version, runtime) = match server_version(transport, &server.endpoint).await {
        Ok((version, runtime)) => (version, runtime),
        Err(_) => (String::new(), command.is_native_server().then(|| "rust".to_owned())),
    };
    Ok(Connection {
        endpoint: server.endpoint.clone(),
        version,
        runtime,
        source: Source::Standalone(Arc::new(server)),
        warning: None,
        profile: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Reply, Server};
    use std::ffi::OsString;
    use std::path::Path;

    fn paths(root: &Path) -> Paths {
        let state = root.join("state").into_os_string();
        let config = root.join("config").into_os_string();
        let paths = Paths::from_vars(|name| match name {
            "HOME" => Some(OsString::from(root)),
            "XDG_STATE_HOME" => Some(state.clone()),
            "XDG_CONFIG_HOME" => Some(config.clone()),
            _ => None,
        })
        .unwrap();
        std::fs::create_dir_all(&paths.state).unwrap();
        std::fs::create_dir_all(&paths.config).unwrap();
        paths
    }

    fn options(server: Option<&str>) -> Options {
        Options {
            server: server.map(str::to_owned),
            standalone: false,
            client_version: "1.0.0".to_owned(),
            standalone_fallback: false,
            local_only: false,
            replace: false,
            on_start: None,
        }
    }

    const URL: &str = "http://127.0.0.1:4096";
    const INFO: &str = "http://127.0.0.1:4096/api/info";
    const HEALTH: &str = r#"{"version":"2.0.0","pid":9,"urls":[],"paths":{"tmp":"/tmp"}}"#;

    fn health(pid: u32) -> &'static str {
        format!(r#"{{"version":"2.0.0","pid":{pid},"urls":[],"paths":{{"tmp":"/tmp"}}}}"#).leak()
    }

    async fn run(server: Server, env: Env, options: Options) -> (Result<Connection, Error>, Arc<Server>) {
        let dir = opencode_util::temp::tempdir().unwrap();
        let paths = paths(dir.path());
        let server = Arc::new(server);
        let result = resolve(server.clone(), &paths, &env, &options).await;
        (result, server)
    }

    fn message(result: Result<Connection, Error>) -> String {
        result.unwrap_err().message
    }

    #[tokio::test]
    async fn server_flag_connects_with_the_password_and_warns_on_a_mismatch() {
        let env = Env::from_vars(|name| (name == "OPENCODE_SERVER_PASSWORD").then(|| "pw".to_owned()));
        let replacing = Options { replace: true, ..options(Some(URL)) };
        let (result, server) = run(Server::default().reply(INFO, Reply::json(200, HEALTH)), env, replacing).await;
        let connection = result.unwrap();
        assert_eq!(connection.version, "2.0.0");
        assert_eq!(connection.source, Source::Server);
        assert_eq!(
            connection.warning.as_deref(),
            Some(
                "Warning: Server at http://127.0.0.1:4096 has version 2.0.0; this client is 1.0.0. Continuing anyway."
            )
        );
        assert_eq!(
            server.requests()[0].1.as_deref(),
            Some(format!("Basic {}", opencode_api::client::Auth::password("pw").token()).as_str())
        );
        assert!(!format!("{connection:?}").contains("pw"));
    }

    #[tokio::test]
    async fn server_flag_errors_use_the_typescript_texts() {
        let unauthorized =
            || Server::default().reply(INFO, Reply::json(401, r#"{"_tag":"UnauthorizedError","message":"no"}"#));
        let (result, _) = run(unauthorized(), Env::default(), options(Some(URL))).await;
        assert_eq!(message(result), "Server at http://127.0.0.1:4096 requires a password; set OPENCODE_PASSWORD");
        let env = Env::from_vars(|name| (name == "OPENCODE_PASSWORD").then(|| "pw".to_owned()));
        let (result, _) = run(unauthorized(), env, options(Some(URL))).await;
        assert_eq!(message(result), "Server at http://127.0.0.1:4096 rejected the password");
        let (result, _) = run(Server::default(), Env::default(), options(Some(URL))).await;
        assert_eq!(message(result), "Could not reach server at http://127.0.0.1:4096: connection refused");
        let (result, _) =
            run(Server::default().reply(INFO, Reply::json(200, "{}")), Env::default(), options(Some(URL))).await;
        assert!(
            message(result)
                .starts_with("Server at http://127.0.0.1:4096 did not provide a compatible V2 health response: ")
        );
        let both = Options { standalone: true, ..options(Some(URL)) };
        let (result, _) = run(Server::default(), Env::default(), both).await;
        assert_eq!(message(result), "--server and --standalone cannot be combined");
    }

    // Expected (js-host-runtime): a service's executable is its process's, as Linux tells it; `--server` has none.
    #[test]
    fn a_services_executable_is_its_processs() {
        let connection = |source| Connection {
            endpoint: Endpoint::new(URL, None),
            version: String::new(),
            runtime: None,
            source,
            warning: None,
            profile: None,
        };
        assert_eq!(connection(Source::Server).executable(), None);
        let service = Source::Service { channel: "oc-x".to_owned(), file: PathBuf::new(), pid: std::process::id() };
        let found = connection(service).executable();
        if cfg!(target_os = "linux") {
            assert_eq!(found, Some(std::env::current_exe().unwrap()));
        }
    }

    #[tokio::test]
    async fn a_registered_service_is_used_without_flags() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let paths = paths(dir.path());
        let pid = std::process::id();
        std::fs::write(
            paths.state.join("service-oc-x.json"),
            format!(r#"{{"url":"http://127.0.0.1:4096","pid":{pid},"version":"2.0.0","password":"p"}}"#),
        )
        .unwrap();
        let server: Arc<dyn Transport> = Arc::new(Server::default().reply(INFO, Reply::json(200, health(pid))));
        let connection = resolve(server.clone(), &paths, &Env::default(), &options(None)).await.unwrap();
        assert_eq!(connection.version, "2.0.0");
        assert_eq!(
            connection.source,
            Source::Service { channel: "oc-x".to_owned(), file: paths.state.join("service-oc-x.json"), pid }
        );
        assert_eq!(connection.warning, None);
        let endpoint = Endpoint::new(URL, None);
        assert!(mismatch(&Env::default(), &endpoint, "2.0.0", &options(None)).is_some());
        let same = Options { client_version: "2.0.0".to_owned(), ..options(None) };
        assert_eq!(mismatch(&Env::default(), &endpoint, "2.0.0", &same), None);

        // A release's server has its own version: only an older one is worth a warning.
        std::fs::write(dir.path().join("opencode.version"), "2.4.5\n").unwrap();
        let release =
            Env { ts_bin: Some(dir.path().join("opencode").to_string_lossy().into_owned()), ..Env::default() };
        for (version, warns) in [("2.4.4", true), ("2.4.5", false), ("2.5.0", false), ("0.0.0-dev-1413", false)] {
            assert_eq!(mismatch(&release, &endpoint, version, &options(None)).is_some(), warns, "{version}");
        }
    }

    // Never the real `opencode`: the child would inherit this process's real state directories.
    fn missing_ts() -> Env {
        Env { ts_bin: Some("/nonexistent/opencode-ts".to_owned()), ..Env::default() }
    }

    #[tokio::test]
    async fn no_service_starts_the_typescript_one() {
        let (result, _) = run(Server::default(), missing_ts(), options(None)).await;
        let text = message(result);
        assert!(text.starts_with("Failed to start server: /nonexistent/opencode-ts: "), "{text}");
        assert!(text.contains("OPENCODE_TS_BIN"), "{text}");
    }

    // The Windows runner after `npm install -g`: its prefix holds the sh shim `opencode` and `opencode.cmd`, which
    // runs the package's `.exe`. Without `OPENCODE_TS_BIN` the service and standalone server start that `.exe`, or
    // the `.cmd` when it names none.
    #[test]
    fn without_the_variable_windows_finds_the_npm_shim_on_path() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let prefix = dir.path();
        // The shim's `\` separators become the host's: what `cmd.exe` runs, not a `/` path.
        let exe = prefix.join(["node_modules", "@opencode", "cli", "bin", "opencode.exe"].iter().collect::<PathBuf>());
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "MZ").unwrap();
        std::fs::write(
            prefix.join("opencode"),
            "#!/bin/sh\nexec \"$basedir/node_modules/@opencode/cli/bin/opencode.exe\" \"$@\"\n",
        )
        .unwrap();
        std::fs::write(prefix.join("opencode.cmd"), "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\"%dp0%\\node_modules\\@opencode\\cli\\bin\\opencode.exe\"   %*\r\n").unwrap();
        let path = format!("C:\\Windows\\system32;{}", prefix.display());
        let var = |name: &str| match name {
            "PATH" => Some(path.clone().into()),
            "PATHEXT" => Some(".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC;.CPL".into()),
            _ => None,
        };
        let ts = |env: &Env| env.ts_with(var, true, None, None).program;
        assert_eq!(ts(&Env::default()), exe.as_os_str());
        std::fs::remove_file(&exe).unwrap();
        assert_eq!(ts(&Env::default()), prefix.join("opencode.cmd").as_os_str());
        assert_eq!(ts(&missing_ts()), "/nonexistent/opencode-ts");
        assert_eq!(Env::default().ts_with(var, false, None, None).program, "opencode");
        // Expected (the bundled layout): the binary beside the client wins over the shim on `PATH`, not over the variable.
        let bundled = || Some(PathBuf::from("C:\\oc\\opencode.exe"));
        assert_eq!(Env::default().ts_with(var, true, None, bundled()).program, "C:\\oc\\opencode.exe");
        assert_eq!(missing_ts().ts_with(var, true, None, bundled()).program, "/nonexistent/opencode-ts");
    }

    #[test]
    fn the_native_server_is_preferred_over_the_typescript_binary() {
        let var = |name: &str| (name == "PATH").then(|| OsString::from("/usr/bin"));
        let bundled_server = || Some(PathBuf::from("/lib/opencode-server"));
        let bundled_ts = || Some(PathBuf::from("/lib/opencode"));
        let env = Env {
            server_bin: Some("/opt/opencode-server".to_owned()),
            ts_bin: Some("/opt/opencode-ts".to_owned()),
            ..Env::default()
        };
        let server = env.ts_with(var, false, bundled_server(), bundled_ts());
        assert_eq!(server.program, "/opt/opencode-server");
        assert_eq!(server.service(), ["/opt/opencode-server", "serve", "--service"]);
        assert_eq!(server.standalone(), ["/opt/opencode-server", "serve", "--stdio", "--port", "0"]);

        let bundled = Env { ts_bin: Some("/opt/opencode-ts".to_owned()), ..Env::default() };
        let server = bundled.ts_with(var, false, bundled_server(), bundled_ts());
        assert_eq!(server.program, "/lib/opencode-server");
        assert_eq!(server.service(), ["/lib/opencode-server", "serve", "--service"]);
        assert_eq!(server.standalone(), ["/lib/opencode-server", "serve", "--stdio", "--port", "0"]);

        let ts = Env { ts_bin: Some("/opt/opencode-ts".to_owned()), ..Env::default() };
        assert_eq!(ts.ts_with(var, false, None, bundled_ts()).program, "/opt/opencode-ts");
    }

    #[tokio::test]
    async fn the_native_server_runs_the_service_and_standalone() {
        let env = Env { server_bin: Some("/nonexistent/opencode-server".to_owned()), ..missing_ts() };
        let (result, _) = run(Server::default(), env.clone(), options(None)).await;
        let text = message(result);
        assert!(text.starts_with("Failed to start server: /nonexistent/opencode-server: "), "{text}");
        assert!(text.contains("OPENCODE_TS_BIN"), "{text}");
        let standalone = Options { standalone: true, ..options(None) };
        let (result, _) = run(Server::default(), env, standalone).await;
        let text = message(result);
        assert!(text.starts_with("Failed to start standalone server: /nonexistent/opencode-server: "), "{text}");
    }

    const OTHER: &str = "http://127.0.0.1:4097/api/info";

    // A registration of another channel whose service answers `replies` in order. The TS binary is
    // missing, so starting a service fails with "Failed to start server".
    async fn other_channel(replies: Vec<Reply>) -> Result<Connection, Error> {
        registered(std::process::id(), replies).await.0
    }

    // `other_channel` for the process `pid`; also whether the registration is still there afterwards.
    async fn registered(pid: u32, replies: Vec<Reply>) -> (Result<Connection, Error>, bool) {
        let dir = opencode_util::temp::tempdir().unwrap();
        let paths = paths(dir.path());
        let file = paths.state.join("service-oc-x.json");
        std::fs::write(&file, format!(r#"{{"url":"http://127.0.0.1:4097","pid":{pid},"password":"p"}}"#)).unwrap();
        let server: Arc<dyn Transport> = Arc::new(Server::default().replies(OTHER, replies));
        (resolve(server, &paths, &missing_ts(), &options(None)).await, file.exists())
    }

    #[tokio::test]
    async fn a_starting_service_of_another_channel_is_waited_for() {
        let starting = Reply::json(503, health(std::process::id()));
        let connection = other_channel(vec![starting.clone(), starting, Reply::json(200, health(std::process::id()))])
            .await
            .unwrap();
        assert_eq!(connection.endpoint.url, "http://127.0.0.1:4097");
        assert!(matches!(connection.source, Source::Service { channel, .. } if channel == "oc-x"));
    }

    #[tokio::test]
    async fn a_failed_or_incompatible_service_of_another_channel_is_reported() {
        assert_eq!(
            message(other_channel(vec![Reply::json(500, health(std::process::id()))]).await),
            "Background service failed to start"
        );
        assert!(
            message(other_channel(vec![Reply::json(404, "")]).await)
                .starts_with("Background service uses an incompatible health protocol.")
        );
    }

    // Paused time: each probe times out at once. The registered process is this one, so it runs.
    #[tokio::test(start_paused = true)]
    async fn an_unresponsive_service_of_another_channel_is_reported() {
        let pid = std::process::id();
        let (result, kept) = registered(pid, vec![Reply::Hang]).await;
        assert_eq!(
            message(result),
            format!(
                "Background service at http://127.0.0.1:4097 (pid {pid}) is not responding. Stop it with `opencode service stop`, or pass --server."
            )
        );
        assert!(kept);
    }

    // A killed service leaves its registration. On Windows a closed localhost port is refused only after about 2 s,
    // so its probes time out as a hung service's do. Its pid no longer runs, so the registration is stale: as TS does,
    // it is removed and a service started.
    #[tokio::test(start_paused = true)]
    async fn an_unresponsive_registration_whose_process_is_gone_is_replaced() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        let (result, kept) = registered(child.id(), vec![Reply::Hang]).await;
        let text = message(result);
        assert!(text.starts_with("Failed to start server: /nonexistent/opencode-ts: "), "{text}");
        assert!(!kept);
    }

    #[tokio::test]
    async fn an_active_profile_or_explicit_profile_name_connects_with_its_secret() {
        use opencode_local::servers::{self, Profile, ProfileKind, Secret};

        let dir = opencode_util::temp::tempdir().unwrap();
        let paths = paths(dir.path());
        let profile = Profile {
            id: String::new(),
            name: "prod".into(),
            url: "https://example.com".into(),
            kind: ProfileKind::Direct,
            ssh: None,
            remote_port: None,
            local_port: None,
            directory: None,
            storage_key: String::new(),
            last_info: None,
        };
        let saved = servers::upsert(&paths, profile, Some(Secret::token("tok"))).unwrap();
        let info_url = "https://example.com/api/info";
        let token = opencode_api::client::Auth::password("tok").token();
        let server = Arc::new(Server::default().reply(info_url, Reply::json(200, HEALTH)));
        let transport: Arc<dyn Transport> = server.clone();
        // Active profile applies when no --server is given.
        servers::set_active(&paths, Some("prod")).unwrap();
        let options = |server: Option<&str>| Options {
            server: server.map(str::to_owned),
            client_version: "2.0.0".into(),
            ..options(server)
        };
        let connection = resolve(transport.clone(), &paths, &Env::default(), &options(None)).await.unwrap();
        assert_eq!(connection.endpoint.url, "https://example.com");
        assert_eq!(connection.profile.as_ref().unwrap().id, saved.id);
        assert_eq!(server.requests()[0].1.as_deref(), Some(format!("Basic {token}").as_str()));
        // An explicit profile name works too, and `server use local` clears the active profile.
        let explicit = resolve(transport.clone(), &paths, &Env::default(), &options(Some("prod"))).await.unwrap();
        assert_eq!(explicit.profile.unwrap().name, "prod");
        servers::set_active(&paths, Some("local")).unwrap();
        let error = resolve(transport, &paths, &missing_ts(), &options(None)).await.unwrap_err();
        assert!(error.message.starts_with("Failed to start server:"), "{}", error.message);
    }

    #[tokio::test]
    async fn standalone_runs_the_typescript_binary() {
        let standalone = Options { standalone: true, ..options(None) };
        let (result, _) = run(Server::default(), missing_ts(), standalone).await;
        assert!(message(result).starts_with("Failed to start standalone server: /nonexistent/opencode-ts: "));
        let fallback = Options { standalone_fallback: true, ..options(None) };
        let (result, _) = run(Server::default(), missing_ts(), fallback).await;
        assert!(message(result).starts_with("Failed to start standalone server: "));
    }

    #[tokio::test]
    async fn invalid_service_config_fails_resolve_while_server_and_standalone_ignore_it() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let paths = paths(dir.path());
        let file = paths.config.join("service.json");
        let raw = r#"{"port":"4096"}"#;
        std::fs::write(&file, raw).unwrap();

        let server: Arc<dyn Transport> = Arc::new(Server::default().reply(INFO, Reply::json(200, HEALTH)));
        let err = resolve(server.clone(), &paths, &missing_ts(), &options(None)).await.unwrap_err();
        assert_eq!(err.tag, Some(service_config::INVALID_ERROR_TAG));
        assert!(err.message.contains(&format!("Invalid service config at {}", file.display())), "{}", err.message);
        assert!(err.message.contains(r#"["port"]"#), "{}", err.message);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), raw);

        // `--server` and `--standalone` do not read `service.json`.
        resolve(server.clone(), &paths, &missing_ts(), &options(Some(URL))).await.unwrap();
        let standalone = Options { standalone: true, ..options(None) };
        let err = resolve(server, &paths, &missing_ts(), &standalone).await.unwrap_err();
        assert_eq!(err.tag, None);
        assert!(err.message.starts_with("Failed to start standalone server: "), "{}", err.message);
    }
}
