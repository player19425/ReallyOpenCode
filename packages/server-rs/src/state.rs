//! Shared application state: one cheap `Clone` handle over every service.

use std::path::PathBuf;
use std::sync::Arc;

use crate::commands::CommandsService;
use crate::config::ConfigService;
use crate::credential::CredentialService;
use crate::events::EventBus;
use crate::jobs::JobService;
use crate::mcp::McpManager;
use crate::pairing::PairingService;
use crate::permission::PermissionService;
use crate::providers::Providers;
use crate::session::SessionService;
use crate::skills::SkillsService;
use crate::store::Store;
use crate::tools::ToolRegistry;
use crate::worker::WorkerRegistry;
use serde_json::{Value, json};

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
    /// Keep every durable table in an in-memory SQLite database. Nothing reaches disk and closing the
    /// server discards all sessions, messages, events and jobs.
    pub ephemeral: bool,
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
            ephemeral: false,
            version: match option_env!("OPENCODE_VERSION") {
                Some(version) => version.to_string(),
                None => env!("CARGO_PKG_VERSION").to_string(),
            },
            stdio: false,
        }
    }
}

pub struct Inner {
    pub options: ServerOptions,
    pub db: Store,
    pub config: ConfigService,
    pub credentials: CredentialService,
    pub events: EventBus,
    pub providers: Providers,
    pub tools: ToolRegistry,
    pub permissions: PermissionService,
    pub sessions: SessionService,
    pub jobs: JobService,
    pub skills: SkillsService,
    pub commands: CommandsService,
    pub mcp: McpManager,
    pub pairing: PairingService,
    pub workers: WorkerRegistry,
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

        let db = if options.ephemeral {
            tracing::info!(
                "ephemeral in-memory storage enabled; sessions, messages and jobs disappear when this server exits"
            );
            Store::open_memory()?
        } else {
            let db_path = options
                .database
                .clone()
                .unwrap_or_else(|| default_db_path());
            if let Some(parent) = db_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            Store::open(&db_path)?
        };
        let config = ConfigService::load(&directory)?;
        let events = EventBus::new();
        let credentials = CredentialService::new(db.clone(), events.clone());
        let imported = credentials.migrate_legacy_auth_json();
        if imported > 0 {
            tracing::info!(
                imported,
                "imported legacy auth.json entries into the credential store"
            );
        }
        let providers = Providers::with_credentials(config.clone(), credentials.clone());
        let tools = ToolRegistry::with_builtins();
        let permissions = PermissionService::new(config.clone(), events.clone());
        let skills = SkillsService::load(&directory)?;
        let commands = CommandsService::load(&directory, &config)?;
        let mcp_location = json!({ "directory": directory.to_string_lossy() });
        let mcp = McpManager::start(
            config.clone(),
            tools.clone(),
            events.clone(),
            mcp_location,
        );
        let pairing = PairingService::new();
        let workers = WorkerRegistry::new();
        // Standalone servers using the default native database can read the TypeScript OpenCode database so existing
        // chats remain visible. Explicit databases and ephemeral/test stores never touch it.
        let legacy = if !options.ephemeral
            && options.database.is_none()
            && std::env::var_os("OPENCODE_NATIVE_DB")
                .filter(|value| !value.is_empty())
                .is_none()
        {
            crate::legacy::LegacyDb::open_default().map(Arc::new)
        } else {
            None
        };
        if let Some(legacy) = &legacy {
            tracing::info!(path = %legacy.path().display(), "reading existing OpenCode chats from the legacy database");
        }
        let sessions = SessionService::new(
            db.clone(),
            config.clone(),
            events.clone(),
            providers.clone(),
            tools.clone(),
            permissions.clone(),
        )
        .with_workers(workers.clone())
        .with_legacy(legacy);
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
        tools.register(Arc::new(crate::tools::image::GenerateImageTool::new(
            sessions.clone(),
            providers.clone(),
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
            credentials,
            events,
            providers,
            tools,
            permissions,
            sessions,
            jobs,
            skills,
            commands,
            mcp,
            pairing,
            workers,
            started: std::time::Instant::now(),
        };
        let inner = Arc::new(inner);
        spawn_config_watcher(
            Arc::downgrade(&inner),
            tokio::runtime::Handle::try_current().ok(),
        );
        Ok(Self { inner })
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
    pub fn credentials(&self) -> &CredentialService {
        &self.inner.credentials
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
    pub fn pairing(&self) -> &PairingService {
        &self.inner.pairing
    }
    pub fn workers(&self) -> &WorkerRegistry {
        &self.inner.workers
    }

    /// Location payload for location-scoped catalog events.
    pub fn event_location(&self) -> Value {
        location_payload(&self.inner)
    }

    /// Emits a location-scoped empty-data event (`provider.updated`, `model.updated`, ...).
    pub fn emit_location_event(&self, event_type: &str) {
        emit_location_event_inner(&self.inner, event_type);
    }

    /// Emits the integration/provider/model refresh burst after a credential mutation.
    pub fn emit_credential_catalogs(&self) {
        self.inner.providers.refresh();
        emit_location_event_inner(&self.inner, "integration.updated");
        emit_location_event_inner(&self.inner, "provider.updated");
        emit_location_event_inner(&self.inner, "model.updated");
    }

    /// Emits the config/agent/provider/model/integration refresh burst after a config change.
    pub fn emit_config_catalogs(&self) {
        self.inner.providers.refresh();
        emit_location_event_inner(&self.inner, "config.updated");
        emit_location_event_inner(&self.inner, "agent.updated");
        emit_location_event_inner(&self.inner, "provider.updated");
        emit_location_event_inner(&self.inner, "model.updated");
        emit_location_event_inner(&self.inner, "integration.updated");
    }

    /// Refreshes dependent services after config was manually reloaded/updated and emits events.
    pub fn refresh_after_config_change(&self) {
        self.inner.refresh_dependents();
        self.emit_config_catalogs();
    }

    /// Lazily reloads config when its source files changed, refreshing dependent services
    /// and emitting events. Returns true when the effective config changed.
    pub fn sync_config(&self) -> bool {
        if !self.inner.config.reload_if_changed() {
            return false;
        }
        self.inner.refresh_dependents();
        self.emit_config_catalogs();
        true
    }
}

impl Inner {
    fn refresh_dependents(&self) {
        self.providers.refresh();
        let _ = self.commands.reload(&self.options.directory, &self.config);
        let _ = self.skills.reload(&self.options.directory);
        if tokio::runtime::Handle::try_current().is_ok() {
            self.mcp.reload(&self.config, &self.tools);
        }
    }
}

fn location_payload(inner: &Inner) -> Value {
    json!({
        "directory": crate::util::clean_path(
            std::fs::canonicalize(&inner.options.directory)
                .unwrap_or_else(|_| inner.options.directory.clone())
        )
        .to_string_lossy()
    })
}

fn emit_location_event_inner(inner: &Inner, event_type: &str) {
    inner
        .events
        .emit_full(event_type, json!({}), Some(location_payload(inner)), None);
}

fn spawn_config_watcher(weak: std::sync::Weak<Inner>, runtime: Option<tokio::runtime::Handle>) {
    let _ = std::thread::Builder::new()
        .name("opencode-config-watch".to_string())
        .spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                if inner.config.reload_if_changed() {
                    if let Some(handle) = &runtime {
                        let _guard = handle.enter();
                        inner.refresh_dependents();
                    } else {
                        inner.providers.refresh();
                        let _ = inner
                            .commands
                            .reload(&inner.options.directory, &inner.config);
                        let _ = inner.skills.reload(&inner.options.directory);
                    }
                    emit_location_event_inner(&inner, "config.updated");
                    emit_location_event_inner(&inner, "agent.updated");
                    emit_location_event_inner(&inner, "provider.updated");
                    emit_location_event_inner(&inner, "model.updated");
                    emit_location_event_inner(&inner, "integration.updated");
                }
                drop(inner);
            }
        });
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
