use opencode_service::delegate;
use opencode_service::ts_command::TsCommand;
use opencode_util::error;

use super::Context;
use crate::args::ServeArgs;

pub fn run(_context: &Context, _args: &ServeArgs) -> error::Result<()> {
    // The server binary replaces this process, so this process's queued records go first.
    crate::telemetry::flush();
    Err(delegate::exec(&TsCommand::server_from_env(), std::env::args_os().skip(1)).into())
}
