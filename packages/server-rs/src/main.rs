//! `opencode-server`: the ReallyOpenCode native server binary.
//!
//! Usage: `opencode-server [serve] [--hostname 127.0.0.1] [--port 0] [--password P] [--stdio] [--service]`.

use std::path::PathBuf;
use std::process::ExitCode;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use opencode_server::api;
use opencode_server::service::{self, Registration, ServicePaths, ServiceRegistration};
use opencode_server::{AppState, ServerOptions};

async fn wait_any_shutdown(
    mut service_rx: Option<tokio::sync::watch::Receiver<bool>>,
    mut stdio_rx: Option<tokio::sync::watch::Receiver<bool>>,
    mut api_rx: Option<tokio::sync::watch::Receiver<bool>>,
) {
    let service = async {
        match service_rx.as_mut() {
            Some(rx) => loop {
                if *rx.borrow() {
                    break;
                }
                if rx.changed().await.is_err() {
                    break;
                }
            },
            None => std::future::pending::<()>().await,
        }
    };
    let stdio = async {
        match stdio_rx.as_mut() {
            Some(rx) => loop {
                if *rx.borrow() {
                    break;
                }
                if rx.changed().await.is_err() {
                    break;
                }
            },
            None => std::future::pending::<()>().await,
        }
    };
    let api = async {
        match api_rx.as_mut() {
            Some(rx) => loop {
                if *rx.borrow() {
                    break;
                }
                if rx.changed().await.is_err() {
                    break;
                }
            },
            None => std::future::pending::<()>().await,
        }
    };
    let terminate = async {
        #[cfg(unix)]
        {
            if let Ok(mut signal) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                signal.recv().await;
                return;
            }
        }
        std::future::pending::<()>().await
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = service => {}
        _ = stdio => {}
        _ = api => {}
        _ = terminate => {}
    }
}

struct Args {
    options: ServerOptions,
    service: bool,
    hostname_explicit: Option<String>,
    port_explicit: Option<u16>,
    password_explicit: Option<String>,
    directory_explicit: bool,
    help: bool,
    version: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut options = ServerOptions::default();
    if let Ok(password) = std::env::var("OPENCODE_PASSWORD") {
        if !password.is_empty() {
            options.password = Some(password);
        }
    }
    if let Ok(hostname) = std::env::var("HOSTNAME") {
        if !hostname.is_empty() {
            options.hostname = hostname;
        }
    }
    let ephemeral_env = std::env::var("OPENCODE_NATIVE_EPHEMERAL")
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
        .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"));
    let mut ephemeral_flag = false;
    let mut service = false;
    let mut hostname_explicit = None;
    let mut port_explicit = None;
    let mut password_explicit = None;
    let mut directory_explicit = false;
    let mut help = false;
    let mut version = false;
    let mut iter = std::env::args().skip(1).peekable();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "serve" => {}
            "--stdio" => options.stdio = true,
            "--service" => service = true,
            "--ephemeral" => ephemeral_flag = true,
            "--standalone" | "--print-logs" | "--reload" => {}
            "--cors" => {
                iter.next()
                    .ok_or_else(|| "Missing value for --cors".to_string())?;
                // Consume any extra values of a multi-value `--cors` list.
                while let Some(next) = iter.peek() {
                    if next.starts_with('-') {
                        break;
                    }
                    let _ = iter.next();
                }
            }
            "--help" | "-h" => help = true,
            "--version" | "-v" => version = true,
            "--hostname" | "--host" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "Missing value for --hostname".to_string())?;
                hostname_explicit = Some(value.clone());
                options.hostname = value;
            }
            "--port" | "-p" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "Missing value for --port".to_string())?;
                let port = value
                    .parse::<u16>()
                    .map_err(|_| format!("Invalid port: {value}"))?;
                port_explicit = Some(port);
                options.port = port;
            }
            "--password" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "Missing value for --password".to_string())?;
                password_explicit = Some(value.clone());
                options.password = Some(value);
            }
            "--directory" | "--cwd" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "Missing value for --directory".to_string())?;
                directory_explicit = true;
                options.directory = PathBuf::from(value);
            }
            "--database" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "Missing value for --database".to_string())?;
                options.database = Some(PathBuf::from(value));
            }
            "--log-level" => {
                let _ = iter.next();
            }
            other if other.starts_with("--port=") => {
                let value = &other["--port=".len()..];
                let port = value
                    .parse::<u16>()
                    .map_err(|_| format!("Invalid port: {value}"))?;
                port_explicit = Some(port);
                options.port = port;
            }
            other if other.starts_with("--hostname=") => {
                let value = other["--hostname=".len()..].to_string();
                hostname_explicit = Some(value.clone());
                options.hostname = value;
            }
            other if other.starts_with("--password=") => {
                let value = other["--password=".len()..].to_string();
                password_explicit = Some(value.clone());
                options.password = Some(value);
            }
            other if other.starts_with("--directory=") => {
                directory_explicit = true;
                options.directory = PathBuf::from(&other["--directory=".len()..]);
            }
            other if other.starts_with("--cwd=") => {
                directory_explicit = true;
                options.directory = PathBuf::from(&other["--cwd=".len()..]);
            }
            other if other.starts_with("--cors=") || other.starts_with("--log-level=") => {}
            other => return Err(format!("Unknown argument: {other}")),
        }
    }
    if service && options.stdio {
        return Err("`--service` and `--stdio` cannot be combined".to_string());
    }
    if service && ephemeral_flag {
        return Err(
            "`--service` and `--ephemeral` cannot be combined: an ephemeral server must close with its client (use --stdio or --standalone)"
                .to_string(),
        );
    }
    options.ephemeral = !service && (ephemeral_flag || ephemeral_env);
    Ok(Args {
        options,
        service,
        hostname_explicit,
        port_explicit,
        password_explicit,
        directory_explicit,
        help,
        version,
    })
}

/// Release version: `OPENCODE_VERSION` at build time when set, else the crate version.
const VERSION: &str = match option_env!("OPENCODE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

fn print_help() {
    println!(
        "opencode-server {}\n\nThe ReallyOpenCode native server (HTTP API + session runner).\n\n\
Usage:\n  opencode-server [serve] [options]\n\n\
Options:\n  --hostname <host>     Interface to bind (default 127.0.0.1)\n  --port <port>         Port to bind; 0 picks a free port (default 0)\n  --password <password> Basic-auth password for user \"opencode\" (or OPENCODE_PASSWORD)\n  --directory <path>    Working directory (default current directory)\n  --database <path>     SQLite database path (default under the data directory)\n  --ephemeral           Keep all sessions, messages, events and jobs in RAM; nothing is written to disk and it disappears on exit (or OPENCODE_NATIVE_EPHEMERAL=1)\n  --stdio               Print one ready line ({{\"url\": ...}}) and stop when stdin closes\n  --service             Run as the registered background service\n  --cors <origin...>    Accepted for CLI compatibility\n  -h, --help            Show this help\n  -v, --version         Print version",
        VERSION
    );
}

struct ServicePlan {
    paths: ServicePaths,
    registration_file: PathBuf,
    hostname: String,
    port: u16,
    password: String,
    version: String,
    remote_route: Option<String>,
}

fn prepare_service(args: &Args) -> ServicePlan {
    let paths = service::paths_from_env();
    let channel = service::channel_from_env();
    let config_file = service::service_config_file(&paths, &channel);
    let registration_file = service::registration_file(&paths, &channel);
    let config = service::read_service_config(&config_file);

    // A sandbox may deny $HOME; keep the cwd the service was launched from on failure.
    if let Err(error) = std::env::set_current_dir(&paths.home) {
        tracing::warn!(path = %paths.home.display(), %error, "failed to change service directory to home");
    }

    // The saved environment is applied before any runtime thread exists.
    for (key, value) in &config.env {
        if key == "XDG_STATE_HOME" {
            continue;
        }
        // SAFETY: this runs in synchronous `main`, before the tokio runtime or any other thread is created.
        unsafe {
            std::env::set_var(key, value);
        }
    }

    let password = match config.password.as_deref().filter(|value| !value.is_empty()) {
        Some(password) => password.to_string(),
        None => match args
            .password_explicit
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            Some(password) => password.to_string(),
            None => {
                let generated = service::generate_password();
                if let Err(error) = service::persist_service_password(&config_file, &generated) {
                    tracing::warn!(path = %config_file.display(), %error, "failed to persist service password");
                }
                generated
            }
        },
    };
    let hostname = args
        .hostname_explicit
        .clone()
        .or_else(|| config.hostname.clone().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let port = args
        .port_explicit
        .or(config.port)
        .unwrap_or_else(|| service::default_port(&channel, cfg!(windows)));
    let version = std::env::var("OPENCODE_VERSION")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| VERSION.to_string());
    ServicePlan {
        paths,
        registration_file,
        hostname,
        port,
        password,
        version,
        remote_route: config.remote_route.clone(),
    }
}

fn main() -> ExitCode {
    let mut args = match parse_args() {
        Ok(args) => args,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(2);
        }
    };
    if args.help {
        print_help();
        return ExitCode::SUCCESS;
    }
    if args.version {
        println!("opencode-server {}", VERSION);
        return ExitCode::SUCCESS;
    }

    let filter = std::env::var("OPENCODE_LOG_LEVEL").unwrap_or_else(|_| "info".to_string());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&filter)),
        )
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .try_init();

    let _ = rustls::crypto::ring::default_provider().install_default();

    if args.service && args.directory_explicit && args.options.directory.is_relative() {
        if let Ok(cwd) = std::env::current_dir() {
            args.options.directory = cwd.join(&args.options.directory);
        }
    }
    let service_plan = if args.service {
        Some(prepare_service(&args))
    } else {
        None
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: failed to start runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async_main(args, service_plan))
}

async fn async_main(args: Args, service_plan: Option<ServicePlan>) -> ExitCode {
    let mut options = args.options;
    if let Some(plan) = &service_plan {
        options.hostname = plan.hostname.clone();
        options.port = plan.port;
        options.password = Some(plan.password.clone());
        options.version = plan.version.clone();
        if !args.directory_explicit {
            options.directory = std::env::current_dir().unwrap_or_else(|_| plan.paths.home.clone());
        }
    }


    let listener = match TcpListener::bind((options.hostname.as_str(), options.port)).await {
        Ok(listener) => listener,
        Err(error) => {
            if error.kind() == std::io::ErrorKind::AddrInUse {
                eprintln!(
                    "error: managed service port {} on {} is already in use: {error}",
                    options.port, options.hostname
                );
            } else {
                eprintln!(
                    "error: failed to bind {}:{}: {error}",
                    options.hostname, options.port
                );
            }
            return ExitCode::FAILURE;
        }
    };
    let local_addr = match listener.local_addr() {
        Ok(addr) => addr,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    options.port = local_addr.port();

    let state = match AppState::new(options.clone()) {
        Ok(state) => state,
        Err(error) => {
            eprintln!("error: failed to initialize server: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let app = api::router(state.clone());

    if let Some(plan) = &service_plan
        && let Some(route) = plan.remote_route.clone().filter(|route| !route.is_empty())
    {
        let target = opencode_server::remote_tunnel::local_target(&options.hostname, options.port);
        let tunnel_state = state.clone();
        let data_dir = plan.paths.data.clone();
        tokio::spawn(async move {
            opencode_server::remote_tunnel::serve(tunnel_state, data_dir, route, target).await;
        });
    }

    let mut registration: Option<ServiceRegistration> = None;
    let mut shutdown_rx: Option<tokio::sync::watch::Receiver<bool>> = None;
    if let Some(plan) = &service_plan {
        let owned = Registration {
            id: Some(uuid::Uuid::new_v4().to_string()),
            version: Some(options.version.clone()),
            url: service::service_url(&options.hostname, options.port),
            pid: std::process::id(),
            password: Some(plan.password.clone()),
        };
        let service_registration = ServiceRegistration {
            file: plan.registration_file.clone(),
            owned,
        };
        if let Err(error) = service_registration.write() {
            eprintln!(
                "error: failed to write service registration {}: {error}",
                plan.registration_file.display()
            );
            return ExitCode::FAILURE;
        }
        let interval = service::registration_check_interval();
        let (tx, rx) = tokio::sync::watch::channel(false);
        let watcher_registration = service_registration.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                if !watcher_registration.is_ours() {
                    tracing::warn!(
                        registration = %watcher_registration.file.display(),
                        service_id = watcher_registration.owned.id.as_deref(),
                        "managed service registration replaced; shutting down"
                    );
                    let _ = tx.send(true);
                    break;
                }
            }
        });
        shutdown_rx = Some(rx);
        registration = Some(service_registration);
    }

    let mut stdio_rx: Option<tokio::sync::watch::Receiver<bool>> = None;
    if options.stdio {
        let url = format!("http://{}:{}", options.hostname, local_addr.port());
        println!("{}", serde_json::json!({ "url": url }));
        use std::io::Write;
        let _ = std::io::stdout().flush();
        // The stdin lease: end the server when the parent closes the pipe, through the same graceful
        // shutdown path so active runs are settled and claims released.
        let (tx, rx) = tokio::sync::watch::channel(false);
        stdio_rx = Some(rx);
        tokio::spawn(async move {
            let mut lines = BufReader::new(tokio::io::stdin()).lines();
            while let Ok(Some(_)) = lines.next_line().await {}
            let _ = tx.send(true);
        });
    }

    tracing::info!(port = local_addr.port(), directory = %options.directory.display(), "native server listening");

    let api_rx = state.shutdown_receiver();
    if let Err(error) = axum::serve(listener, app)
        .with_graceful_shutdown(wait_any_shutdown(shutdown_rx, stdio_rx, Some(api_rx)))
        .await
    {
        eprintln!("error: server stopped: {error}");
        state.sessions().shutdown_all().await;
        state.mcp().shutdown();
        if let Some(registration) = &registration {
            registration.remove_if_ours();
        }
        return ExitCode::FAILURE;
    }
    state.sessions().shutdown_all().await;
    state.mcp().shutdown();
    if let Some(registration) = &registration {
        if registration.remove_if_ours() {
            tracing::info!(
                registration = %registration.file.display(),
                "removed service registration"
            );
        }
    }
    ExitCode::SUCCESS
}
