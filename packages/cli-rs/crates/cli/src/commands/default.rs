use std::sync::Arc;

use opencode_api::client::Client;
use opencode_api::generated::{FileListInput, LocationGetInput, LocationQueryInput, SessionID};
use opencode_api::transport::Reqwest;
use opencode_local::channel::{self, Channels};
use opencode_local::cli_config::{CliConfig, Resolved};
use opencode_local::paths::{self, Paths};
use opencode_local::registration;
use opencode_service::connect::{self, Env, Options, Source};
use opencode_tui::plugins::host::External;
use opencode_tui::{Args, Deps, Launch, Route, app::Roots};
use opencode_util::{err, error};

use super::Context;
use crate::args::RootArgs;
use crate::help;
use crate::output::Exit;

pub fn run(context: &Context, args: &RootArgs) -> error::Result<()> {
    // TS changes directory only for an explicit one.
    let directory = match &args.directory {
        // `opencode login` reads as a mistyped command more often than a directory, so answer with help, not ENOENT.
        Some(directory) if !std::path::Path::new(directory).is_dir() => return not_a_directory(directory),
        Some(directory) => paths::enter(std::path::Path::new(directory))?,
        None => paths::current_dir()?,
    };
    let paths = Paths::from_env()?;
    crate::panic::install();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("opencode-tui")
        .build()?;
    let transport = Arc::new(Reqwest::default());
    let env = Env::from_env();
    if args.ephemeral {
        if context.server.server.is_some() {
            return Err(err!(
                "--ephemeral runs a private local server and cannot be combined with --server"
            ));
        }
        if !env.native_server() {
            return Err(err!(
                "--ephemeral requires the native server (opencode-server); set OPENCODE_SERVER_BIN or keep opencode-server beside opencode.exe"
            ));
        }
        // SAFETY: this TUI process has not issued any concurrent work yet; the standalone server inherits it.
        #[allow(unsafe_code)]
        unsafe {
            std::env::set_var("OPENCODE_NATIVE_EPHEMERAL", "1");
        }
    }
    // The fork's client keeps its native server to itself by default: a private `--stdio` server has no
    // registration file or fixed port, so the original TypeScript client/server can run beside it without
    // either side replacing the other (and a TypeScript restart cannot take the fork's chat down). Pass
    // `OPENCODE_NATIVE_SERVICE=1` for the old shared background-service behaviour.
    // Always private by default, even when the original TypeScript service is registered: the fork must never
    // connect to or replace the user's OpenCode service (doing so restarted their OpenCode session).
    let native_private = env.native_server()
        && context.server.server.is_none()
        && std::env::var_os("OPENCODE_NATIVE_SERVICE").is_none_or(|value| value.is_empty());
    let standalone = context.server.standalone || args.ephemeral || native_private;
    let connection = runtime.block_on(connect::resolve(
        transport.clone(),
        &paths,
        &env,
        &Options {
            server: context.server.server.clone(),
            standalone,
            client_version: crate::help::VERSION.to_owned(),
            standalone_fallback: false,
            local_only: false,
            replace: true,
            on_start: Some(|reason| match reason {
                connect::Reason::Missing => {
                    log::info!("background service starting reason=missing");
                    eprintln!("Starting background server...");
                }
                connect::Reason::VersionMismatch { previous } => {
                    log::info!(
                        "background service starting reason=version-mismatch previousVersion={}",
                        previous.as_deref().unwrap_or_default()
                    );
                    eprintln!("Restarting background server (version mismatch)...");
                }
            }),
        },
    ))?;
    // A managed service's client follows the service when it restarts on a new port or password.
    let client = opencode_service::follow::client(transport, &connection, &paths, &env)?;
    // A `--session` ID the server does not know becomes the ID of the session the first prompt creates.
    let session = match &args.session {
        Some(id) => {
            let id = SessionID(id.clone());
            let found = runtime
                .block_on(opencode_store::target::find_session(&client, &id))
                .map_err(|error| err!(error.error_message()))?;
            Some((id, found.is_some()))
        }
        None => None,
    };
    let info = CliConfig::new(&paths).get().unwrap_or_else(|error| {
        log::warn!("failed to read cli.json: {error}");
        Default::default()
    });
    let config = Resolved::new(info, |name| std::env::var(name).ok());
    // As TS `run` does, after the session lookup and the config read. A native SSH device opens directly at its
    // remote root instead of probing the local working directory.
    let ssh_root = connection
        .profile
        .as_ref()
        .filter(|profile| profile.kind == opencode_local::servers::ProfileKind::SshDevice)
        .and_then(|profile| profile.directory.clone())
        .filter(|root| !root.trim().is_empty());
    let location = match ssh_root {
        Some(root) => root,
        None => runtime.block_on(server_directory(&client, &directory.to_string_lossy()))?,
    };
    let route = match &session {
        Some((id, true)) => Route::Session { id: id.clone() },
        _ => std::env::var("OPENCODE_ROUTE")
            .ok()
            .and_then(|value| opencode_tui::features::startup::env_route(&value))
            .unwrap_or(Route::Home),
    };
    // Managed and standalone servers run here; an explicit `--server` or active remote profile may be elsewhere.
    let local = !matches!(connection.source, Source::Server);
    let channels = Channels::from_env();
    let storage_key = connection.profile.as_ref().map(|profile| profile.storage_key.clone()).or_else(|| {
        context.server.server.as_deref().and_then(|server| storage_key(&paths.state, &channels.storage, server))
    });
    let server_executable = connection.executable();
    let server_mode = match &connection.source {
        Source::Standalone(_) => {
            if connection
                .profile
                .as_ref()
                .is_some_and(|profile| profile.kind == opencode_local::servers::ProfileKind::SshDevice)
            {
                "ssh-device"
            } else {
                "standalone"
            }
        }
        Source::Service { .. } => "service",
        Source::Server => {
            if connection.profile.is_some() {
                "remote"
            } else {
                "server"
            }
        }
    };
    let server_kind = if connection.runtime.as_deref() == Some("rust") {
        "rust".to_owned()
    } else if let Some(stem) = server_executable
        .as_deref()
        .and_then(|path| path.file_stem())
        .and_then(|stem| stem.to_str())
    {
        if stem.eq_ignore_ascii_case("opencode-server") {
            "rust".to_owned()
        } else if stem.eq_ignore_ascii_case("opencode") || stem.eq_ignore_ascii_case("opencode-native") {
            "typescript".to_owned()
        } else {
            connection.runtime.clone().unwrap_or_else(|| "unknown".to_owned())
        }
    } else if connection.profile.is_some() {
        "remote".to_owned()
    } else if connection.version == crate::help::VERSION {
        "rust".to_owned()
    } else if connection.version.starts_with("2.") {
        "typescript".to_owned()
    } else {
        connection.runtime.clone().unwrap_or_else(|| "unknown".to_owned())
    };
    let tui_args = Args {
        version: crate::help::VERSION.to_owned(),
        prompt: args.prompt.clone(),
        new_session_id: session.as_ref().and_then(|(id, found)| (!found).then(|| id.clone())),
        session: session.as_ref().and_then(|(id, found)| found.then(|| id.clone())),
        local,
        standalone,
        cwd: directory.to_str().map(str::to_owned),
        managed: matches!(connection.source, Source::Service { .. }),
        server_executable,
        auto: args.permissions.auto(),
        environment: local.then(opencode_store::environment::session_environment),
        no_plugins: args.no_plugins,
        flags: std::env::var("OPENCODE_FLAGS").ok(),
        skip_initial_loading: std::env::var_os("OPENCODE_FAST_BOOT").is_some_and(|value| !value.is_empty()),
        storage_key,
        server_profile: connection.profile.as_ref().map(|profile| profile.name.clone()),
        server_kind: Some(server_kind),
        server_version: (!connection.version.is_empty()).then(|| connection.version.clone()),
        server_mode: Some(server_mode.to_owned()),
        ..Args::default()
    };
    let plugins = External { config_dir: paths.config.clone(), cwd: directory.clone() };
    let switch_paths = paths.clone();
    // The TUI's tasks run on this runtime: `App::runtime` uses the multi-threaded runtime it starts in.
    let _guard = runtime.enter();
    opencode_tui::run(Launch {
        deps: Deps {
            client,
            directory: location,
            config,
            roots: Some(Roots { paths, storage_channel: channels.storage }),
            route,
            // The TUI skips it when `--session` names a session, known or new.
            continue_: args.continue_,
            events: true,
            builtins: vec![opencode_mermaid::plugin().into(), opencode_latex::plugin().into()],
        },
        args: tui_args,
        keep: Box::new(connection),
        plugins: Some(plugins),
        resume_token: context.resume_token.clone(),
    })?;
    // The TUI quits after requesting a profile switch; the terminal is restored now, so relaunch with the same
    // arguments and the selected server.
    if let Some(request) = opencode_tui::dialogs::server::take_switch_request(&switch_paths) {
        apply_switch(&switch_paths, &request)?;
        if std::env::var_os("OPENCODE_NO_RELAUNCH").is_some_and(|value| !value.is_empty()) {
            return Ok(());
        }
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command.args(relaunch_args(&context.args, &request));
        if let Some(directory) =
            request.directory.as_deref().filter(|directory| std::path::Path::new(directory).is_dir())
        {
            command.current_dir(directory);
        }
        let status = command.status()?;
        if !status.success() {
            let code = status.code().unwrap_or(1).clamp(1, 255) as u8;
            return Err(Exit(code).into());
        }
    }
    Ok(())
}

/// Applies the selected profile before relaunching; `profile: None` selects the local service.
fn apply_switch(paths: &Paths, request: &opencode_tui::dialogs::server::SwitchRequest) -> error::Result<()> {
    match &request.profile {
        Some(name) => opencode_local::servers::set_active(paths, Some(name))
            .map_err(|error| err!("Failed to activate server profile \"{name}\": {error}"))?,
        None => opencode_local::servers::set_active(paths, None)
            .map_err(|error| err!("Failed to activate the local server: {error}"))?,
    }
    Ok(())
}

/// The original TUI arguments with any `--server`/`--server=...` (and `--session` when the switch requests one)
/// replaced, and `--standalone` dropped for a remote profile. Secrets never appear here.
pub(crate) fn relaunch_args(args: &[String], request: &opencode_tui::dialogs::server::SwitchRequest) -> Vec<String> {
    let remote = request.profile.is_some();
    let mut out = Vec::with_capacity(args.len() + 4);
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--server" || arg.starts_with("--server=") {
            index +=
                if arg == "--server" && args.get(index + 1).is_some_and(|next| !next.starts_with('-')) { 2 } else { 1 };
            continue;
        }
        if remote && arg == "--standalone" {
            index += 1;
            continue;
        }
        if request.session.is_some() && (arg == "--session" || arg == "-s" || arg.starts_with("--session=")) {
            index += if (arg == "--session" || arg == "-s")
                && args.get(index + 1).is_some_and(|next| !next.starts_with('-'))
            {
                2
            } else {
                1
            };
            continue;
        }
        out.push(args[index].clone());
        index += 1;
    }
    if let Some(profile) = &request.profile {
        out.push("--server".into());
        out.push(profile.clone());
    }
    if let Some(session) = &request.session {
        out.push("--session".into());
        out.push(session.clone());
    }
    out
}

/// TS fails with `CliError.ShowHelp`: the root help on stdout, the error on stderr, and exit 1.
fn not_a_directory(directory: &str) -> error::Result<()> {
    help::show(&[&crate::args::ROOT])?;
    let errors = [format!("No directory or command named \"{directory}\"")];
    eprint!("{}", help::error_output(&errors, help::colors(), help::stderr_colors()));
    Err(Exit(1).into())
}

/// `ServiceConfig.storageKey`: the key that stores an explicit server's tabs apart, by its origin and base path. The
/// registered service (`dev:live` too) has none, so it shares the managed TUI's layout.
fn storage_key(state: &std::path::Path, channel: &str, server: &str) -> Option<String> {
    let url = opencode_api::js::parse_url(server).ok()?;
    let address = url.origin().ascii_serialization() + url.path().trim_end_matches('/');
    let registered = registration::read(&state.join(channel::filename(channel)));
    if registered.is_some_and(|registered| registered.url.trim_end_matches('/') == address) {
        return None;
    }
    Some(opencode_util::hash::sha256_hex(address.as_bytes()))
}

/// A remote server may not see the client's working directory; fall back to the server's directory.
async fn server_directory(client: &Client, directory: &str) -> error::Result<String> {
    let location = Some(LocationQueryInput { directory: Some(directory.to_owned()) });
    if let Ok(listed) = client.file_list(&FileListInput { location, path: None }).await {
        return Ok(listed.location.directory.0);
    }
    let info =
        client.location_get(&LocationGetInput { location: None }).await.map_err(|error| err!(error.error_message()))?;
    Ok(info.directory.0)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use opencode_api::client::Client;
    use opencode_api::memory::{Memory, Route};
    use serde_json::json;

    fn directory(routes: Vec<Route>) -> String {
        let client = Client::with_transport("http://opencode.local", Arc::new(Memory::new(routes))).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(super::server_directory(&client, "/project/")).unwrap()
    }

    // An explicit server keeps its own layout, by origin and base path, unless it is the registered service.
    #[test]
    fn storage_key_separates_explicit_servers_but_not_the_service() {
        let state = opencode_util::temp::tempdir().unwrap();
        let local = "http://127.0.0.1:49374";
        std::fs::write(state.path().join("service.json"), json!({ "url": local, "pid": 1 }).to_string()).unwrap();
        let key = |server: &str| super::storage_key(state.path(), "dev", server);
        assert_eq!(key(&format!("{local}/")), None);
        let first = key("https://EXAMPLE.com:443/first/");
        // `Hash.sha256(url.origin + pathname)` as TypeScript names the file.
        assert_eq!(first, Some(opencode_util::hash::sha256_hex(b"https://example.com/first")));
        assert_eq!(key("https://example.com/first"), first);
        assert_ne!(key("https://example.com/second"), first);
        assert!(key("http://127.0.0.1:5000").is_some());
    }

    #[test]
    fn relaunch_args_replace_server_and_session_and_keep_other_flags() {
        use opencode_tui::dialogs::server::SwitchRequest;
        let strings = |items: &[&str]| items.iter().map(|item| (*item).to_owned()).collect::<Vec<_>>();
        let remote = SwitchRequest { profile: Some("prod".into()), directory: None, session: None };
        assert_eq!(
            super::relaunch_args(&strings(&["--server", "old", "--auto", "/project"]), &remote),
            strings(&["--auto", "/project", "--server", "prod"])
        );
        assert_eq!(
            super::relaunch_args(&strings(&["--server=old", "--no-plugins"]), &remote),
            strings(&["--no-plugins", "--server", "prod"])
        );
        assert_eq!(
            super::relaunch_args(&strings(&["--standalone", "--server=old", "--log-level", "debug"]), &remote),
            strings(&["--log-level", "debug", "--server", "prod"])
        );

        let local =
            SwitchRequest { profile: None, directory: Some("/srv/app".into()), session: Some("ses_new".into()) };
        assert_eq!(
            super::relaunch_args(
                &strings(&["--server", "old", "--session", "ses_old", "--standalone", "-p", "hello"]),
                &local
            ),
            strings(&["--standalone", "-p", "hello", "--session", "ses_new"])
        );
        assert_eq!(
            super::relaunch_args(&strings(&["--server=old", "--session=ses_old"]), &local),
            strings(&["--session", "ses_new"])
        );
    }

    #[test]
    fn the_server_names_the_directory_or_its_own() {
        let location =
            json!({ "directory": "/remote", "project": { "id": "p", "directory": "/remote", "canonical": "/remote" } });
        let listed = json!({ "location": { "directory": "/project" }, "data": [] });
        let both =
            vec![Route::json("GET", "/api/fs/list", 200, &listed), Route::json("GET", "/api/location", 200, &location)];
        assert_eq!(directory(both), "/project");
        assert_eq!(directory(vec![Route::json("GET", "/api/location", 200, &location)]), "/remote");
    }
}
