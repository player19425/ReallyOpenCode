//! Shared application state: one cheap `Clone` handle over every service.

use std::path::PathBuf;
use std::sync::Arc;

use crate::commands::CommandsService;
use crate::config::ConfigService;
use crate::events::EventBus;
use crate::jobs::JobService;
use crate::mcp::McpManager;
use crate::permission::PermissionService;
use crate::providers::Providers;
use crate::session::SessionService;
use crate::skills::SkillsService;
use crate::store::Store;
use crate::tools::ToolRegistry;

/// Options resolved from the command line and environment.
#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// Working directory of the server (the default location for sessions).
    pub directory: PathBuf,
    pub hostname: String,
    pub port: u16,
    /// Basic-auth password (`opencode:<password>`). `None` disables auth.
    pub password: Option<String>,
    /// SQLite database path; `None` uses the default under the state directory.
    pub database: Option<PathBuf>,
    pub version: String,
    /// Emit the `--stdio` registration line and exit when stdin closes.
    pub stdio: bool,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            directory: crate::util::cwd(),
            hostname: "127.0.0.1".to_string(),
            port: 0,
            password: None,
            database: None,
            version: env!("CARGO_PKG_VERSION").to_string(),
            stdio: false,
        }
    }
}

pub struct Inner {
    pub options: ServerOptions,
    pub db: Store,
    pub config: ConfigService,
    pub events: EventBus,
    pub providers: Providers,
    pub tools: ToolRegistry,
    pub permissions: PermissionService,
    pub sessions: SessionService,
    pub jobs: JobService,
    pub skills: SkillsService,
    pub commands: CommandsService,
    pub mcp: McpManager,
    pub started: std::time::Instant,
}

#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

impl AppState {
    pub fn new(options: ServerOptions) -> anyhow::Result<Self> {
        let directory = crate::util::clean_path(
            std::fs::canonicalize(&options.directory).unwrap_or_else(|_| options.directory.clone()),
        );
        let mut options = options;
        options.directory = directory.clone();

        let db_path = options
            .database
            .clone()
            .unwrap_or_else(|| default_db_path());
        if let Some(parent) = db_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let db = Store::open(&db_path)?;
        let config = ConfigService::load(&directory)?;
        let events = EventBus::new();
        let providers = Providers::new(config.clone());
        let tools = ToolRegistry::with_builtins();
        let permissions = PermissionService::new(config.clone(), events.clone());
        let skills = SkillsService::load(&directory)?;
        let commands = CommandsService::load(&directory, &config)?;
        let mcp = McpManager::start(config.clone(), tools.clone());
        let sessions = SessionService::new(
            db.clone(),
            config.clone(),
            events.clone(),
            providers.clone(),
            tools.clone(),
            permissions.clone(),
        );
        let jobs = JobService::new(db.clone(), events.clone());
        tools.register(Arc::new(crate::tools::subagent::SubagentTool::new(
            "subagent",
            sessions.clone(),
            jobs.clone(),
        )));
        tools.register(Arc::new(crate::tools::subagent::SubagentTool::new(
            "task",
            sessions.clone(),
            jobs.clone(),
        )));
        let recovered = sessions.recover_on_startup();
        if recovered > 0 {
            tracing::info!(
                recovered,
                "settled interrupted sessions left by a previous process"
            );
        }
        let recovered_jobs = jobs.recover_on_startup(&sessions);
        if recovered_jobs > 0 {
            tracing::info!(
                recovered_jobs,
                "reconciled background jobs left by a previous process"
            );
        }
        let inner = Inner {
            options,
            db,
            config,
            events,
            providers,
            tools,
            permissions,
            sessions,
            jobs,
            skills,
            commands,
            mcp,
            started: std::time::Instant::now(),
        };
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    pub fn options(&self) -> &ServerOptions {
        &self.inner.options
    }
    pub fn db(&self) -> &Store {
        &self.inner.db
    }
    pub fn config(&self) -> &ConfigService {
        &self.inner.config
    }
    pub fn events(&self) -> &EventBus {
        &self.inner.events
    }
    pub fn providers(&self) -> &Providers {
        &self.inner.providers
    }
    pub fn tools(&self) -> &ToolRegistry {
        &self.inner.tools
    }
    pub fn permissions(&self) -> &PermissionService {
        &self.inner.permissions
    }
    pub fn sessions(&self) -> &SessionService {
        &self.inner.sessions
    }
    pub fn jobs(&self) -> &JobService {
        &self.inner.jobs
    }
    pub fn skills(&self) -> &SkillsService {
        &self.inner.skills
    }
    pub fn commands(&self) -> &CommandsService {
        &self.inner.commands
    }
    pub fn mcp(&self) -> &McpManager {
        &self.inner.mcp
    }
}

/// Default database location. Uses the real OpenCode data directory (`$XDG_DATA_HOME/opencode`, else
/// `~/.local/share/opencode`, the same layout as the TypeScript CLI on every platform), but keeps the native server's
/// document schema in its own file under `native/` so the TypeScript database (`opencode.db`) and its chats are never
/// modified. `OPENCODE_NATIVE_DB` overrides the file (or `:memory:`); `OPENCODE_DB` is deliberately ignored because it
/// names the TypeScript database.
pub fn default_db_path() -> PathBuf {
    if let Some(path) = std::env::var_os("OPENCODE_NATIVE_DB").filter(|value| !value.is_empty()) {
        return PathBuf::from(path);
    }
    crate::service::paths_from_env()
        .data
        .join("native")
        .join("opencode.db")
}
