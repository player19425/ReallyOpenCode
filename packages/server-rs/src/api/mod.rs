//! HTTP API: router, auth middleware, SSE event feed and handlers.

pub mod auth;
pub mod dubias;
pub mod event;
pub mod extra;
pub mod handlers;

use axum::Router;
use axum::middleware;
use axum::routing::{delete, get, patch, post, put};
use tower_http::compression::CompressionLayer;
use tower_http::cors::CorsLayer;

use crate::state::AppState;

/// Build the complete API router. Every route is wrapped with optional Basic authentication and permissive CORS.
pub fn router(state: AppState) -> Router {
    let protected = Router::new()
        // Server & location
        .route("/api/info", get(handlers::server_info))
        .route("/api/pair", post(handlers::server_pair))
        .route("/api/event", get(event::subscribe))
        .route("/api/location", get(handlers::location_get))
        .route("/api/location/reload", post(handlers::location_reload))
        // Agents, models, providers
        .route("/api/agent", get(handlers::agent_list))
        .route("/api/agent/{agentID}", get(handlers::agent_get))
        .route("/api/model", get(handlers::model_list))
        .route("/api/model/default", get(handlers::model_default))
        .route("/api/provider", get(handlers::provider_list))
        .route("/api/provider/{providerID}", get(handlers::provider_get))
        // Config and listings
        .route("/api/config", get(handlers::config_get))
        .route("/api/config/shell", get(handlers::config_shells))
        .route("/api/experimental/config", patch(handlers::config_update))
        .route("/api/experimental/agent-message", post(handlers::agent_message))
        .route("/api/command", get(handlers::command_list))
        .route("/api/skill", get(handlers::skill_list))
        .route("/api/plugin", get(handlers::plugin_list))
        .route("/api/plugin/gui", get(handlers::plugin_gui))
        .route("/api/plugin/check", post(handlers::plugin_check))
        .route("/api/plugin/update", post(handlers::plugin_update))
        .route("/api/integration", get(handlers::integration_list))
        .route(
            "/api/integration/{integrationID}",
            get(handlers::integration_get),
        )
        .route(
            "/api/integration/{integrationID}/connect/key",
            post(handlers::integration_connect_key),
        )
        .route(
            "/api/credential",
            get(handlers::credential_list).post(handlers::credential_create),
        )
        .route(
            "/api/credential/{credentialID}",
            patch(handlers::credential_update).delete(handlers::credential_remove),
        )
        .route(
            "/api/credential/{credentialID}/activate",
            post(handlers::credential_activate),
        )
        .route("/api/mcp", get(handlers::mcp_list))
        .route("/api/mcp/resource", get(handlers::mcp_resources))
        .route("/api/form", get(handlers::form_list))
        .route("/api/reference", get(handlers::reference_list))
        .route("/api/experimental/flag", get(handlers::flag_list))
        .route("/api/usage", get(handlers::usage_get))
        .route(
            "/api/experimental/usage/limits",
            get(handlers::usage_limits),
        )
        .route("/api/websearch/provider", get(handlers::websearch_provider))
        .route("/api/debug/location", get(handlers::debug_location))
        .route(
            "/api/experimental/client-mcp",
            get(handlers::experimental_client_mcp),
        )
        .route(
            "/api/experimental/client-mcp/token",
            post(handlers::experimental_client_mcp_token),
        )
        // Permissions & projects
        .route(
            "/api/permission/request",
            get(handlers::permission_requests),
        )
        .route(
            "/api/permission/saved",
            get(handlers::permission_saved_list),
        )
        .route(
            "/api/permission/saved/{id}",
            patch(handlers::permission_saved_update).delete(handlers::permission_saved_remove),
        )
        .route("/api/project", get(handlers::project_list))
        .route("/api/project/{projectID}", patch(handlers::project_update))
        // Sessions
        .route(
            "/api/session",
            get(handlers::session_list).post(handlers::session_create),
        )
        .route("/api/session/active", get(handlers::session_active))
        .route(
            "/api/session/{sessionID}",
            get(handlers::session_get)
                .patch(handlers::session_update)
                .delete(handlers::session_remove),
        )
        .route(
            "/api/session/{sessionID}/fork",
            post(handlers::session_fork),
        )
        .route(
            "/api/session/{sessionID}/agent",
            post(handlers::session_switch_agent),
        )
        .route(
            "/api/session/{sessionID}/model",
            post(handlers::session_switch_model),
        )
        .route(
            "/api/session/{sessionID}/environment",
            put(handlers::session_environment),
        )
        .route(
            "/api/session/{sessionID}/prompt",
            post(handlers::session_prompt),
        )
        .route(
            "/api/session/{sessionID}/synthetic",
            post(handlers::session_synthetic),
        )
        .route(
            "/api/session/{sessionID}/compact",
            post(handlers::session_compact),
        )
        .route(
            "/api/session/{sessionID}/trim",
            post(handlers::session_trim),
        )
        .route(
            "/api/experimental/server/stop",
            post(handlers::server_stop),
        )
        .route(
            "/api/experimental/killallsubagents",
            post(handlers::kill_all_subagents),
        )
        .route(
            "/api/experimental/storage/compress",
            post(handlers::storage_compress),
        )
        .route(
            "/api/session/{sessionID}/shell",
            post(handlers::session_shell),
        )
        .route(
            "/api/session/{sessionID}/command",
            post(handlers::session_command),
        )
        .route(
            "/api/session/{sessionID}/interrupt",
            post(handlers::session_interrupt),
        )
        .route(
            "/api/session/{sessionID}/background",
            post(handlers::session_background),
        )
        .route(
            "/api/session/{sessionID}/view",
            post(handlers::session_view),
        )
        .route(
            "/api/session/{sessionID}/move",
            post(handlers::session_no_content),
        )
        .route(
            "/api/session/{sessionID}/revert/stage",
            post(handlers::session_revert_stage),
        )
        .route(
            "/api/session/{sessionID}/revert",
            delete(handlers::session_revert_clear),
        )
        .route(
            "/api/session/{sessionID}/revert/commit",
            post(handlers::session_revert_commit),
        )
        .route(
            "/api/session/{sessionID}/fake/undo",
            post(handlers::session_fake_undo),
        )
        .route(
            "/api/session/{sessionID}/fake/reset",
            post(handlers::session_fake_reset),
        )
        .route("/api/experimental/worker", get(handlers::worker_list))
        .route("/api/experimental/worker/{workerID}", delete(handlers::worker_remove))
        .route("/api/experimental/worker/poll", post(handlers::worker_poll))
        .route(
            "/api/experimental/worker/result",
            post(handlers::worker_result),
        )
        .route("/api/experimental/job", get(handlers::job_list))
        .route(
            "/api/experimental/job/{id}/cancel",
            post(handlers::job_cancel),
        )
        .route(
            "/api/experimental/session/{sessionID}/wait",
            post(handlers::session_wait),
        )
        .route(
            "/api/experimental/session/{sessionID}/log",
            get(extra::session_log),
        )
        .route(
            "/api/experimental/session/{sessionID}/export",
            get(extra::session_export),
        )
        .route(
            "/api/experimental/session/import",
            post(extra::session_import),
        )
        .route("/api/experimental/session/stats", get(extra::session_stats))
        // Dubias model fingerprint detection
        .route("/api/experimental/dubias/catalog", get(dubias::catalog))
        .route(
            "/api/experimental/dubias/runs",
            get(dubias::runs_list).post(dubias::runs_create),
        )
        .route("/api/experimental/dubias/runs/{id}", get(dubias::run_get))
        .route(
            "/api/experimental/dubias/runs/{id}/cancel",
            post(dubias::run_cancel),
        )
        .route(
            "/api/experimental/dubias/runs/{id}/export",
            get(dubias::run_export),
        )
        .route("/api/experimental/dubias/reference", get(dubias::reference_get))
        .route(
            "/api/experimental/dubias/reference/refresh",
            post(dubias::reference_refresh),
        )
        .route("/api/experimental/dubias/analyze", post(dubias::analyze))
        .route("/api/experimental/storage", get(handlers::storage_report))
        .route("/api/experimental/storage/archive", post(handlers::storage_delete))
        .route(
            "/api/experimental/storage/legacy/{sessionID}",
            get(handlers::storage_legacy_footprint),
        )
        .route(
            "/api/experimental/session/{sessionID}/convertback",
            post(handlers::session_convertback),
        )
        .route(
            "/api/experimental/session/{sessionID}/replace-from-legacy",
            post(handlers::session_replace_from_legacy),
        )
        .route("/api/experimental/generate/image", post(extra::generate_image))
        .route(
            "/api/experimental/migration/v1",
            get(extra::migration_v1_status),
        )
        .route(
            "/api/experimental/skill/{skillID}/file/{*path}",
            get(handlers::skill_file),
        )
        .route(
            "/api/session/{sessionID}/message",
            get(handlers::session_messages).post(handlers::session_message_insert),
        )
        .route(
            "/api/session/{sessionID}/message/{messageID}",
            get(handlers::session_message)
                .patch(handlers::session_message_update)
                .delete(handlers::session_message_delete),
        )
        .route(
            "/api/session/{sessionID}/continue",
            post(handlers::session_continue),
        )
        .route(
            "/api/session/{sessionID}/message/{messageID}/fake/live-edit",
            post(handlers::session_live_edit),
        )
        .route("/api/session/{sessionID}/pause", post(handlers::session_pause))
        .route("/api/session/{sessionID}/resume", post(handlers::session_resume))
        .route("/api/reallycode/info", get(handlers::reallycode_info))
        .route(
            "/api/reallycode/model-menu",
            get(handlers::reallycode_model_menu_get).put(handlers::reallycode_model_menu_put),
        )
        .route(
            "/api/reallycode/mega-swarm",
            get(handlers::reallycode_mega_swarm_get).put(handlers::reallycode_mega_swarm_put),
        )
        .route(
            "/api/reallycode/session/{sessionID}/team-chats",
            get(handlers::team_chat_list).post(handlers::team_chat_create),
        )
        .route(
            "/api/reallycode/session/{sessionID}/team-chats/{chatID}",
            patch(handlers::team_chat_update),
        )
        .route(
            "/api/reallycode/session/{sessionID}/team-chats/{chatID}/messages",
            get(handlers::team_chat_messages).post(handlers::team_chat_send),
        )
        .route(
            "/api/session/{sessionID}/context",
            get(handlers::session_context),
        )
        .route("/api/session/{sessionID}/diff", get(handlers::session_diff))
        .route(
            "/api/session/{sessionID}/inbox",
            get(handlers::session_inbox),
        )
        .route(
            "/api/session/{sessionID}/inbox/{inboxID}",
            delete(handlers::session_inbox_cancel).patch(handlers::session_inbox_update),
        )
        .route(
            "/api/session/{sessionID}/permission",
            get(handlers::session_permission_list).post(handlers::session_permission_create),
        )
        .route(
            "/api/session/{sessionID}/permission/{requestID}",
            get(handlers::session_permission_get),
        )
        .route(
            "/api/session/{sessionID}/permission/{requestID}/reply",
            post(handlers::session_permission_reply),
        )
        .route(
            "/api/session/{sessionID}/form",
            get(handlers::session_form_list),
        )
        .route(
            "/api/session/{sessionID}/form/{formID}",
            get(handlers::session_form_not_found).delete(handlers::session_form_cancel),
        )
        .route(
            "/api/session/{sessionID}/form/{formID}/reply",
            post(handlers::session_form_reply),
        )
        .route(
            "/api/experimental/media/{hash}",
            get(handlers::experimental_media_get),
        )
        // Filesystem
        .route("/api/fs/list", get(handlers::fs_list))
        .route("/api/fs/find", get(handlers::fs_find))
        .route("/api/fs/read/{*path}", get(handlers::fs_read))
        .route("/api/experimental/fs/write", post(handlers::fs_write))
        // VCS
        .route("/api/vcs", get(handlers::vcs_get))
        .route("/api/vcs/base", get(handlers::vcs_base))
        .route("/api/vcs/status", get(handlers::vcs_status))
        .route("/api/vcs/branch", get(handlers::vcs_branch))
        .route("/api/vcs/diff", get(handlers::vcs_diff))
        .route("/api/vcs/init", post(handlers::vcs_init))
        // Worktrees & shells
        .route(
            "/api/worktree",
            get(handlers::worktree_list)
                .post(handlers::worktree_create)
                .delete(handlers::worktree_remove),
        )
        .route("/api/worktree/refresh", post(handlers::worktree_refresh))
        .route(
            "/api/shell",
            get(handlers::shell_list).post(handlers::shell_create),
        )
        .route(
            "/api/shell/{id}",
            get(handlers::shell_get).delete(handlers::shell_remove),
        )
        .route("/api/shell/{id}/output", get(handlers::shell_get))
        // Experimental generation
        .route(
            "/api/experimental/generate/text",
            post(handlers::experimental_generate_text),
        )
        .route(
            "/api/experimental/fs/watch",
            post(handlers::session_no_content).delete(handlers::session_no_content),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ));
    let public = Router::new().route(
        "/auth/connect/{code}",
        get(handlers::server_connect).post(handlers::server_connect),
    );
    protected
        .merge(public)
        .layer(CorsLayer::permissive())
        .layer(CompressionLayer::new())
        .fallback(handlers::not_found)
        .with_state(state)
}
