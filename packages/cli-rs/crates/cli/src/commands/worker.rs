//! `opencode worker`: connect outbound to a server and execute tool calls locally on this PC.

use std::path::PathBuf;

use opencode_util::{err, error};

use super::Context;
use super::client::block_on;
use crate::args::WorkerArgs;
use crate::worker::{self, DEFAULT_POLL_WAIT_MS, WorkerOptions};

const ONCE_DEFAULT_WAIT_MS: u64 = 1_000;

pub fn run(_context: &Context, args: &WorkerArgs) -> error::Result<()> {
    block_on(run_async(args))?
}

async fn run_async(args: &WorkerArgs) -> error::Result<()> {
    let server = args
        .server
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| err!("Missing --server <profile-or-url>"))?;
    let root = args
        .root
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| err!("Missing --root <local directory>"))?;
    let remote_root = args
        .remote_root
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| err!("Missing --remote-root <server directory>"))?;
    let name = args.name.clone().filter(|value| !value.trim().is_empty()).unwrap_or_else(|| {
        format!(
            "{} worker",
            std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "pc".into())
        )
    });
    let wait_ms =
        args.wait_ms.map(u64::from).unwrap_or(if args.once { ONCE_DEFAULT_WAIT_MS } else { DEFAULT_POLL_WAIT_MS });
    let concurrency = args.concurrency.unwrap_or(if args.once { 1 } else { 2 }).clamp(1, 16);
    let local_root = PathBuf::from(root);
    let worker_id = worker::stable_worker_id(server, &local_root, remote_root);
    let options = WorkerOptions {
        server: server.to_string(),
        local_root,
        remote_root: remote_root.to_string(),
        name,
        password: args.password.clone(),
        once: args.once,
        wait_ms,
        concurrency,
        worker_id,
    };
    worker::run_worker(options).await
}
