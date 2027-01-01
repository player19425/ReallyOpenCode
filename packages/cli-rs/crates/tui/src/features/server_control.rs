//! ReallyOpenCode-only process controls: `/stopserver` and `/killallsubagents`.
//!
//! `/stopserver` asks the connected native server to shut down gracefully (active runs, subagents, MCP/LSP children and
//! the server process itself) and then closes the TUI. `/killallsubagents` stops running subagent jobs and their child
//! sessions, either under the current chat or in every chat; top-level chats are never stopped.

use opencode_api::client::Client;
use opencode_tui_ui::keymap::Slash;
use opencode_tui_ui::select::SelectOption;
use serde_json::{Value, json};

use crate::prelude::*;

pub fn install(tui: &Rc<Tui>) {
    let commands = vec![
        TuiCommand::new(
            "ro.stopserver",
            bind!(tui, |tui, _: Option<&str>, _: Option<&KeyEvent>| stop_server(&tui)),
        )
        .bind(Bind::Off)
        .title("Stop server and exit")
        .description("Stop the whole connected server (active runs, subagents, MCP) and close ReallyOpenCode")
        .group("System")
        .palette()
        .slash(Slash {
            aliases: vec!["stop-server".into(), "killserver".into()],
            ..Slash::new("stopserver")
        }),
        TuiCommand::new(
            "ro.killallsubagents",
            bind!(tui, |tui, _: Option<&str>, _: Option<&KeyEvent>| kill_all_subagents(&tui)),
        )
        .bind(Bind::Off)
        .title("Kill all active subagents")
        .description("Stop every running subagent in this chat or in all chats (top-level chats stay open)")
        .group("Session")
        .palette()
        .slash(Slash {
            aliases: vec!["killsubagents".into(), "stopagents".into()],
            ..Slash::new("killallsubagents")
        }),
    ];
    tui.keymap.install(
        "reallyopencode process controls",
        [KeymapLayer::global(commands)],
    );
}

fn current_session(tui: &Tui) -> Option<SessionID> {
    if tui.side_view.active()
        && let Some(session) = tui.side_view.focused_main_session()
    {
        return Some(session);
    }
    match &*tui.route() {
        Route::Session { id } => Some(id.clone()),
        _ => None,
    }
}

fn stop_server(tui: &Tui) {
    if !tui.ro.settings().chat.confirm_stop_server {
        perform_stop(tui);
        return;
    }
    let rows = vec![
        SelectOption::new("Cancel", "cancel".to_owned()).description("Keep the server and this chat open"),
        SelectOption::new("Stop server and exit", "stop".to_owned()).description(
            "Stops active runs, subagents, MCP/LSP processes and the server itself, then closes ReallyOpenCode. Nothing is deleted.",
        ),
    ];
    crate::dialogs::ro_tools::open_select(
        tui,
        "Stop server",
        Some("This stops the whole connected server, not only the interface. The OpenCode app and its database are not touched.".into()),
        rows,
        |tui, choice| {
            if choice.value == "stop" {
                perform_stop(tui);
            } else {
                tui.dialogs.clear();
            }
        },
    );
}

fn perform_stop(tui: &Tui) {
    let client = tui.data.client().clone();
    let weak = tui.weak();
    crate::dialogs::ro_tools::toast(tui, Variant::Info, "Stopping server…");
    tui.app.spawn(
        crate::dialogs::ro_tools::call_json(
            &client,
            "POST",
            "/api/experimental/server/stop".to_owned(),
            Some(json!({})),
        ),
        move |_, result| {
            let Some(tui) = weak.upgrade() else { return };
            match result {
                Ok(_) => {
                    crate::dialogs::ro_tools::toast(&tui, Variant::Success, "Server stopped");
                    tui.app.quit();
                }
                Err(error) => crate::dialogs::ro_tools::toast(
                    &tui,
                    Variant::Error,
                    format!("Server did not stop: {error}"),
                ),
            }
        },
    );
}

fn kill_all_subagents(tui: &Tui) {
    let current = current_session(tui);
    match tui.ro.settings().subagents.kill_scope() {
        "session" => {
            let Some(id) = current else {
                crate::dialogs::ro_tools::toast(tui, Variant::Warning, "Open a chat to kill this chat's subagents");
                return;
            };
            run_kill(tui, Some(id), false);
        }
        "all" => run_kill(tui, None, true),
        _ => show_kill_scope(tui, current),
    }
}

fn show_kill_scope(tui: &Tui, current: Option<SessionID>) {
    let mut rows = Vec::new();
    if let Some(id) = &current {
        let title = tui
            .data
            .read(|state| state.session(id).and_then(|info| info.title.clone()))
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| id.0.clone());
        rows.push(
            SelectOption::new("This chat's active subagents", "session".to_owned())
                .description("Stops running subagents and nested subagents started by the open chat; the chat itself keeps running")
                .footer(title.chars().take(40).collect::<String>()),
        );
    }
    rows.push(
        SelectOption::new("All active subagents in every chat", "all".to_owned())
            .description("Stops every running subagent job and child session on the connected server; top-level chats stay open"),
    );
    crate::dialogs::ro_tools::open_select(
        tui,
        "Kill all active subagents",
        Some("Cancels running subagent jobs and stops their child sessions. Chats, history and messages are kept.".into()),
        rows,
        move |tui, choice| {
            if choice.value == "all" {
                run_kill(tui, None, true);
            } else if let Some(id) = current.clone() {
                run_kill(tui, Some(id), false);
            }
        },
    );
}

fn run_kill(tui: &Tui, session: Option<SessionID>, all: bool) {
    let client: Client = tui.data.client().clone();
    let body = if all {
        json!({ "all": true })
    } else {
        match &session {
            Some(id) => json!({ "all": false, "sessionID": id.0 }),
            None => {
                crate::dialogs::ro_tools::toast(tui, Variant::Warning, "Open a chat first");
                return;
            }
        }
    };
    let weak = tui.weak();
    tui.app.spawn(
        crate::dialogs::ro_tools::call_json(
            &client,
            "POST",
            "/api/experimental/killallsubagents".to_owned(),
            Some(body),
        ),
        move |_, result| {
            let Some(tui) = weak.upgrade() else { return };
            match result {
                Ok(value) => {
                    let stopped = value.pointer("/data/stopped").and_then(Value::as_u64).unwrap_or(0);
                    let jobs = value
                        .pointer("/data/cancelledJobs")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if stopped == 0 {
                        crate::dialogs::ro_tools::toast(&tui, Variant::Info, "No active subagents to stop");
                    } else {
                        let plural = if stopped == 1 { "subagent" } else { "subagents" };
                        let detail = if jobs > 0 { format!(" ({jobs} job{})", if jobs == 1 { "" } else { "s" }) } else { String::new() };
                        crate::dialogs::ro_tools::toast(
                            &tui,
                            Variant::Success,
                            format!("Stopped {stopped} active {plural}{detail}"),
                        );
                    }
                    if let Some(id) = &session {
                        crate::routes::session::form::quiet(&tui, tui.data.session_sync(id, true));
                    }
                }
                Err(error) => crate::dialogs::ro_tools::toast(
                    &tui,
                    Variant::Error,
                    format!("Could not stop subagents: {error}"),
                ),
            }
        },
    );
}
