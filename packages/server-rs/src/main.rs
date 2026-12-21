//! `opencode-server`: the ReallyOpenCode native server binary.
//!
//! Usage: `opencode-server [serve] [--hostname 127.0.0.1] [--port 0] [--password P] [--stdio]`.

use std::path::PathBuf;
use std::process::ExitCode;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use opencode_server::api;
use opencode_server::{AppState, ServerOptions};

struct Args {
    options: ServerOptions,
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
    let mut help = false;
    let mut version = false;
    let mut iter = std::env::args().skip(1).peekable();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "serve" => {}
            "--stdio" => options.stdio = true,
            "--standalone" | "--print-logs" | "--reload" => {}
            "--help" | "-h" => help = true,
            "--version" | "-v" => version = true,
            "--hostname" | "--host" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "Missing value for --hostname".to_string())?;
                options.hostname = value;
            }
            "--port" | "-p" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "Missing value for --port".to_string())?;
                options.port = value
                    .parse::<u16>()
                    .map_err(|_| format!("Invalid port: {value}"))?;
            }
            "--password" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "Missing value for --password".to_string())?;
                options.password = Some(value);
            }
            "--directory" | "--cwd" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "Missing value for --directory".to_string())?;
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
                options.port = value
                    .parse::<u16>()
                    .map_err(|_| format!("Invalid port: {value}"))?;
            }
            other if other.starts_with("--hostname=") => {
                options.hostname = other["--hostname=".len()..].to_string();
            }
            other if other.starts_with("--password=") => {
                options.password = Some(other["--password=".len()..].to_string());
            }
            other if other.starts_with("--directory=") => {
                options.directory = PathBuf::from(&other["--directory=".len()..]);
            }
            other => return Err(format!("Unknown argument: {other}")),
        }
    }
    Ok(Args {
        options,
        help,
        version,
    })
}

fn print_help() {
    println!(
        "opencode-server {}\n\nThe ReallyOpenCode native server (HTTP API + session runner).\n\n\
Usage:\n  opencode-server [serve] [options]\n\n\
Options:\n  --hostname <host>     Interface to bind (default 127.0.0.1)\n  --port <port>         Port to bind; 0 picks a free port (default 0)\n  --password <password> Basic-auth password for user \"opencode\" (or OPENCODE_PASSWORD)\n  --directory <path>    Working directory (default current directory)\n  --database <path>     SQLite database path (default under the data directory)\n  --stdio               Print one ready line ({{\"url\": ...}}) and stop when stdin closes\n  -h, --help            Show this help\n  -v, --version         Print version",
        env!("CARGO_PKG_VERSION")
    );
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = match parse_args() {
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
        println!("opencode-server {}", env!("CARGO_PKG_VERSION"));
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

    let mut options = args.options;
    let listener = match TcpListener::bind((options.hostname.as_str(), options.port)).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!(
                "error: failed to bind {}:{}: {error}",
                options.hostname, options.port
            );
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

    if options.stdio {
        let url = format!("http://{}:{}", options.hostname, local_addr.port());
        println!("{}", serde_json::json!({ "url": url }));
        use std::io::Write;
        let _ = std::io::stdout().flush();
        // The stdin lease: end the server when the parent closes the pipe.
        tokio::spawn(async move {
            let mut lines = BufReader::new(tokio::io::stdin()).lines();
            while let Ok(Some(_)) = lines.next_line().await {}
            std::process::exit(0);
        });
    }

    tracing::info!(port = local_addr.port(), directory = %options.directory.display(), "native server listening");

    if let Err(error) = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
    {
        eprintln!("error: server stopped: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
