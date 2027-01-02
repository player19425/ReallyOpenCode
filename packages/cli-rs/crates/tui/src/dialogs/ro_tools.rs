//! ReallyOpenCode maintenance dialogs: `/convertback`, `/storage` and `/fakecontext`.

use opencode_api::client::{Body, Call};
use opencode_tui_ui::prompt::{PromptProps, prompt};
use opencode_tui_ui::select::{SelectOption, SelectProps, select};
use serde_json::{Value, json};

use crate::prelude::*;

use opencode_api::generated::V2Event;
use opencode_api::kinds::EventKinds;
use std::sync::{Mutex, OnceLock};

struct TeamViewState {
    sid: SessionID,
    chat_id: String,
    title: String,
    enabled: bool,
    muted: bool,
}

fn team_view_state() -> &'static Mutex<Option<TeamViewState>> {
    static STATE: OnceLock<Mutex<Option<TeamViewState>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(None))
}

fn refresh_team_chat_from_event(tui: &Tui, raw: &Value) {
    let Some(event_type) = raw.get("type").and_then(Value::as_str) else { return };
    if !matches!(event_type, "team.chat.message" | "team.chat.created" | "team.chat.updated") {
        return;
    }
    let state = {
        let guard = team_view_state().lock().unwrap_or_else(|poison| poison.into_inner());
        guard.as_ref().map(|state| {
            (state.sid.clone(), state.chat_id.clone(), state.title.clone(), state.enabled, state.muted)
        })
    };
    let Some((sid, chat_id, title, enabled, muted)) = state else { return };
    let key = format!("team-chat:{chat_id}");
    if tui.dialogs.key().as_deref() != Some(key.as_str()) {
        return;
    }
    if current_session(tui).map(|current| current.0) != Some(sid.0.clone()) {
        return;
    }
    team_chat_view(tui, sid, chat_id, title, enabled, muted);
}

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

static CLICK_SET: AtomicBool = AtomicBool::new(false);
static TEAM_VIEW_GEN: AtomicU64 = AtomicU64::new(0);
static CLICK_X: AtomicU32 = AtomicU32::new(0);
static CLICK_Y: AtomicU32 = AtomicU32::new(0);

/// Remembers where the transcript was clicked so the next inline editor opens over that row.
pub(crate) fn remember_click(x: u16, y: u16) {
    CLICK_X.store(u32::from(x), Ordering::Relaxed);
    CLICK_Y.store(u32::from(y), Ordering::Relaxed);
    CLICK_SET.store(true, Ordering::Relaxed);
}

fn take_click() -> Option<(u32, u32)> {
    if CLICK_SET.swap(false, Ordering::Relaxed) {
        Some((CLICK_X.load(Ordering::Relaxed), CLICK_Y.load(Ordering::Relaxed)))
    } else {
        None
    }
}

pub fn install(tui: &Rc<Tui>) {
    let commands = vec![
        TuiCommand::new("ro.tools", bind!(tui, |tui, _, _| tools(&tui)))
            .bind(Bind::Off).title("ReallyOpenCode tools").group("System").palette(),
        TuiCommand::new("ro.convertback", bind!(tui, |tui, _, _| convertback(&tui)))
            .bind(Bind::Off)
            .title("Convert chat back to OpenCode format")
            .group("Session")
            .palette()
            .slash("convertback"),
        TuiCommand::new("ro.storage", bind!(tui, |tui, _, _| storage(&tui)))
            .bind(Bind::Off)
            .title("Storage usage and cleanup")
            .group("System")
            .palette()
            .slash("storage"),
        TuiCommand::new("ro.fakecontext", bind!(tui, |tui, _, _| fakecontext(&tui)))
            .bind(Bind::Off)
            .title("Fake Context editor")
            .group("Session")
            .palette()
            .slash("fakecontext"),
        TuiCommand::new("ro.teamchat", bind!(tui, |tui, _, _| team_chat_command(&tui)))
            .bind(Bind::Off)
            .title("Team chat — global and branch chats")
            .group("Session")
            .palette()
            .slash("team"),
        TuiCommand::new("ro.prefill", bind!(tui, |tui, _, _| prefill_last(&tui)))
            .bind(Bind::Off)
            .title("Prefill — continue the last assistant reply from where it stopped")
            .group("Session")
            .palette()
            .slash("prefill"),
        TuiCommand::new("ro.dubias", bind!(tui, |tui, _, _| crate::dialogs::dubias::show(&tui)))
            .bind(Bind::Off)
            .title("Dubias — model fingerprint tester")
            .group("System")
            .palette()
            .slash("dubias"),
        TuiCommand::new("ro.jailbreaks", bind!(tui, |tui, _, _| crate::dialogs::jailbreaks::show(&tui)))
            .bind(Bind::Off)
            .title("Jailbreaks prompt library")
            .group("Models")
            .palette()
            .slash("jailbreaks"),
    ];
    tui.keymap.install("reallyopencode tools", [KeymapLayer::global(commands)]);
    // Real SSE refresh: the native server publishes team.chat.* as unknown V2 events; listen to their tags.
    let subscription = crate::features::events::subscribe(
        tui,
        EventKinds::named(["team.chat.message", "team.chat.created", "team.chat.updated"]),
        |tui, event| {
            if let V2Event::Unknown(raw) = event {
                refresh_team_chat_from_event(tui, raw);
            }
        },
    );
    std::mem::forget(subscription);
}

fn tools(tui: &Tui) {
    let choices = [
        ("Chats", "Settings", "opencode.settings"),
        ("Chats", "Side View", "side.view"),
        ("Chats", "Fake Context", "ro.fakecontext"),
        ("Chats", "Team chat", "ro.teamchat"),
        ("Chats", "Mega Swarm", "ro.mega_swarm"),
        ("Chats", "Kill all active subagents", "ro.killallsubagents"),
        ("Devices", "Devices & servers", "server.manage"),
        ("Devices", "Workers & PCs", "machines.open"),
        ("Models", "Models & subagents", "ro.model_roles"),
        ("Models", "Model menu — temperature & prompt", "ro.modelmenu"),
        ("Models", "Jailbreaks prompt library", "ro.jailbreaks"),
        ("Models", "Dubias", "ro.dubias"),
        ("Data", "Storage", "ro.storage"),
        ("Data", "Export to OpenCode", "ro.convertback"),
        ("Preferences", "Notifications", "notifications.open"),
        ("Preferences", "Create theme", "theme.editor.create"),
        ("Preferences", "Manage themes", "theme.editor.manage"),
    ];
    let rows = choices.into_iter().map(|(group, name, command)| {
        let mut row = SelectOption::new(name, command.to_string());
        row.footer = Some(group.into());
        row
    }).collect();
    open_select(tui, "ReallyOpenCode", None, rows, |tui, option| {
        tui.dialogs.clear();
        tui.keymap.dispatch(&option.value, None);
    });
}

pub(crate) fn call_json(client: &opencode_api::client::Client, method: &'static str, path: String, body: Option<Value>) -> impl std::future::Future<Output = Result<Value, String>> + Send + 'static {
    let client = client.clone();
    async move {
        let mut call = Call::new(method, path, 200, &[]);
        if let Some((path, query)) = call.path.clone().split_once('?') {
            call.path = path.to_owned();
            call.query = query.split('&').filter_map(|pair| pair.split_once('='))
                .map(|(k,v)| (k.to_owned(),v.to_owned())).collect();
        }
        call.body = body.map(Body::Json);
        client.reply(call).await.map_err(|error| error.to_string())
    }
}

fn bytes(n: f64) -> String {
    if n >= 1_073_741_824.0 {
        format!("{:.1} GB", n / 1_073_741_824.0)
    } else if n >= 1_048_576.0 {
        format!("{:.1} MB", n / 1_048_576.0)
    } else if n >= 1024.0 {
        format!("{:.1} KB", n / 1024.0)
    } else {
        format!("{n:.0} B")
    }
}

pub(crate) fn toast(tui: &Tui, variant: Variant, text: impl Into<String>) {
    tui.toasts
        .show(ToastOptions::new(variant, text.into()).duration(Duration::from_millis(4000)));
}

/// User message sent as a visible new turn when a provider refuses assistant prefill.
const PREFILL_FALLBACK: &str = "Continúa exactamente desde donde te quedaste";

fn prefill_on_save(tui: &Tui) -> bool {
    tui.ro.settings().prefill.fake_context_continue
}

fn toggle_prefill_after_save(tui: &Tui) {
    let next = !prefill_on_save(tui);
    match tui.ro.set(tui, &["prefill", "fake_context_continue"], json!(next)) {
        Ok(()) => toast(
            tui,
            Variant::Info,
            if next {
                "Prefill after Fake Context save: ON"
            } else {
                "Prefill after Fake Context save: OFF"
            },
        ),
        Err(error) => toast(tui, Variant::Error, format!("Failed to save prefill setting: {error}")),
    }
}

fn refresh_messages(tui: &Tui, sid: &SessionID) {
    let task = tui.data.message_reload(sid);
    crate::routes::session::form::quiet(tui, tui.data.session_sync(sid, true));
    tui.app.spawn(task, |_, _| {});
}

/// Assistant prefill from [message]: POST `/continue` keeps the same turn (no new user message). When the
/// provider cannot do assistant prefill, show the error and send the continuation prompt as a visible new turn.
pub(crate) fn prefill_continue(tui: &Tui, sid: &SessionID, message: &str) {
    let client = tui.data.client().clone();
    let weak = tui.weak();
    let sid = sid.clone();
    let message = message.to_owned();
    let req_sid = sid.clone();
    let req_message = message.clone();
    tui.app.spawn(
        async move {
            call_json(
                &client,
                "POST",
                format!("/api/session/{req_sid}/continue"),
                Some(json!({ "messageID": req_message })),
            )
            .await
        },
        move |_, result| {
            let Some(tui) = weak.upgrade() else { return };
            match result {
                Ok(_) => {
                    refresh_messages(&tui, &sid);
                    toast(&tui, Variant::Info, "Continuing with prefill…");
                }
                Err(error) => {
                    toast(&tui, Variant::Warning, format!("Prefill failed: {error} · sending continuation prompt as a new turn"));
                    let client = tui.data.client().clone();
                    let weak = tui.weak();
                    let sid = sid.clone();
                    let prompt_sid = sid.clone();
                    tui.app.spawn(
                        async move {
                            call_json(
                                &client,
                                "POST",
                                format!("/api/session/{prompt_sid}/prompt"),
                                Some(json!({ "text": PREFILL_FALLBACK })),
                            )
                            .await
                        },
                        move |_, result| {
                            let Some(tui) = weak.upgrade() else { return };
                            match result {
                                Ok(_) => {
                                    refresh_messages(&tui, &sid);
                                    toast(&tui, Variant::Info, "Sent continuation prompt");
                                }
                                Err(error) => {
                                    toast(&tui, Variant::Error, format!("Could not send continuation prompt: {error}"))
                                }
                            }
                        },
                    );
                }
            }
        },
    );
}

fn prefill_last(tui: &Tui) {
    let Some(session) = current_session(tui) else {
        toast(tui, Variant::Warning, "Open a chat to use /prefill");
        return;
    };
    let last = tui.data.read(|state| {
        state
            .messages(&session)
            .iter()
            .rev()
            .find_map(|message| match message {
                SessionMessageInfo::Assistant(assistant) => Some(assistant.id.0.clone()),
                _ => None,
            })
    });
    let Some(message) = last else {
        toast(tui, Variant::Warning, "No assistant reply to continue");
        return;
    };
    prefill_continue(tui, &session, &message);
}

fn open_keyed_select(
    tui: &Tui,
    key: String,
    title: impl Into<String>,
    description: Option<String>,
    rows: Vec<SelectOption<String>>,
    on_select: impl Fn(&Tui, SelectOption<String>) + 'static,
) {
    let weak = tui.weak();
    let title = title.into();
    let on_select: Rc<dyn Fn(&Tui, SelectOption<String>)> = Rc::new(on_select);
    tui.dialogs.replace(
        move |cx| {
            let mut props = SelectProps::new(title.clone(), rows.clone());
            props.description = description.clone();
            props.placeholder = Some("Search…".into());
            let (weak, on_select) = (weak.clone(), on_select.clone());
            props.on_select = Some(Rc::new(move |option| {
                if let Some(tui) = weak.upgrade() {
                    on_select(&tui, option.clone());
                }
            }));
            let (view, _) = select(cx, props);
            view
        },
        None,
        DialogOptions::new(DialogSize::Large).key(key),
    );
}

fn open_team_select(
    tui: &Tui,
    key: String,
    sid: SessionID,
    chats: Vec<Value>,
    current_chat: String,
    title: String,
    description: Option<String>,
    rows: Vec<SelectOption<String>>,
    on_select: impl Fn(&Tui, SelectOption<String>) + 'static,
) {
    let weak = tui.weak();
    let on_select: Rc<dyn Fn(&Tui, SelectOption<String>)> = Rc::new(on_select);
    let chats_template = chats;
    tui.dialogs.replace(
        move |cx| {
            let mut props = SelectProps::new(title.clone(), rows.clone());
            props.description = description.clone();
            props.placeholder = Some("Search…".into());
            let weak_select = weak.clone();
            let on_select = on_select.clone();
            props.on_select = Some(Rc::new(move |option| {
                if let Some(tui) = weak_select.upgrade() {
                    on_select(&tui, option.clone());
                }
            }));
            let (list_view, _) = select(cx, props);
            let chats = chats_template.clone();
            let options = chats
                .iter()
                .map(|chat| {
                    let name = chat["title"]
                        .as_str()
                        .filter(|title| !title.is_empty())
                        .or_else(|| chat["kind"].as_str())
                        .unwrap_or("chat");
                    opentui::widget::SelectOption::new(name, chat["id"].as_str().unwrap_or(""))
                })
                .collect::<Vec<_>>();
            let selected = chats
                .iter()
                .position(|chat| chat["id"].as_str() == Some(current_chat.as_str()))
                .unwrap_or(0);
            let tabs = opentui::widget::TabSelect::new(&cx.app)
                .options(options)
                .select(selected)
                .show_description(false)
                .tab_width(18);
            let weak_tab = weak.clone();
            let sid_tab = sid.clone();
            let chats_tab = chats_template.clone();
            tabs.on_change(move |_, index, _| {
                let Some(tui) = weak_tab.upgrade() else { return };
                let Some(chat) = chats_tab.get(index) else { return };
                let Some(id) = chat["id"].as_str() else { return };
                let title = chat["title"].as_str().unwrap_or("Chat").to_owned();
                team_chat_view(
                    &tui,
                    sid_tab.clone(),
                    id.to_owned(),
                    title,
                    chat["enabled"].as_bool().unwrap_or(true),
                    chat["muted"].as_bool().unwrap_or(false),
                );
            });
            View::new(&cx.app).column().child(&tabs).child(&list_view)
        },
        None,
        DialogOptions::new(DialogSize::Large).key(key),
    );
}

pub(crate) fn open_select(
    tui: &Tui,
    title: impl Into<String>,
    description: Option<String>,
    rows: Vec<SelectOption<String>>,
    on_select: impl Fn(&Tui, SelectOption<String>) + 'static,
) {
    let weak = tui.weak();
    let title = title.into();
    let on_select: Rc<dyn Fn(&Tui, SelectOption<String>)> = Rc::new(on_select);
    tui.dialogs.replace(
        move |cx| {
            let mut props = SelectProps::new(title.clone(), rows.clone());
            props.description = description.clone();
            props.placeholder = Some("Search…".into());
            let (weak, on_select) = (weak.clone(), on_select.clone());
            props.on_select = Some(Rc::new(move |option| {
                if let Some(tui) = weak.upgrade() {
                    on_select(&tui, option.clone());
                }
            }));
            let (view, _) = select(cx, props);
            view
        },
        None,
        DialogOptions::new(DialogSize::Large),
    );
}

// ---- /convertback ----------------------------------------------------------

fn convertback(tui: &Tui) {
    let client = tui.data.client().clone();
    tui.app.spawn(
        call_json(&client, "GET", "/api/experimental/storage?source=native".to_owned(), None),
        bind!(tui, |tui, _, result| match result {
            Ok(value) => convertback_list(&tui, value),
            Err(error) => toast(&tui, Variant::Error, format!("Could not read chats: {error}")),
        }),
    );
}

fn convertback_list(tui: &Tui, value: Value) {
    let rows: Vec<SelectOption<String>> = value["data"]["sessions"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|session| {
            let id = session.get("id")?.as_str()?.to_owned();
            let title = session.get("title").and_then(Value::as_str).unwrap_or("(untitled)");
            let mut option = SelectOption::new(title, id);
            option.footer = Some(format!("{} messages", session["messages"]));
            option.description = session["directory"].as_str().map(str::to_owned);
            Some(option)
        })
        .collect();
    open_select(tui, "Export to OpenCode", Some("Choose a native chat to create an independent transfer JSON on the server.".into()), rows, |tui, option| {
        let id = option.value;
        let client = tui.data.client().clone();
        let weak = tui.weak();
        tui.app.spawn(
            call_json(&client, "POST", format!("/api/experimental/session/{id}/convertback"), Some(json!({"format":"transfer", "overwrite": false, "dropNative": false}))),
            move |_, result| {
                let Some(tui) = weak.upgrade() else { return };
                tui.dialogs.clear();
                match result {
                    Ok(value) => {
                        let n = value.pointer("/data/messages").and_then(Value::as_u64).unwrap_or(0);
                        let Some(path) = value.pointer("/data/path").and_then(Value::as_str) else {
                            return toast(&tui, Variant::Error, "The server did not confirm the export path");
                        };
                        let mut row = SelectOption::new("Close", String::new());
                        row.details = vec![path.to_owned()];
                        open_select(&tui, format!("Exported {n} messages"), Some(format!("To import the copy: opencode2 session import \"{path}\"")), vec![row], |tui, _| tui.dialogs.clear());
                    }
                    Err(error) => toast(&tui, Variant::Error, format!("Convertback failed: {error}")),
                }
            },
        );
    });
}

// ---- /storage --------------------------------------------------------------

fn storage_title(row: &Value) -> String {
    row["title"].as_str().filter(|title| !title.is_empty()).unwrap_or("(untitled)").to_owned()
}

fn storage_age(now: f64, updated: f64) -> String {
    let days = ((now - updated).max(0.0) / 86_400_000.0) as u64;
    if days == 0 {
        "today".into()
    } else if days == 1 {
        "1 day ago".into()
    } else {
        format!("{days} days ago")
    }
}

fn storage_row_description(row: &Value, now: f64) -> String {
    format!(
        "{} messages · updated {}",
        row["messages"].as_u64().unwrap_or(0),
        storage_age(now, row["updated"].as_f64().unwrap_or(now))
    )
}

fn footprint(row:&Value)->u64 {
    ["messageBytes","partBytes","inboxBytes","eventBytes"].iter().filter_map(|k|row[*k].as_u64()).sum()
}

fn storage_info_row(title: &str, footer: String, description: String, details: Vec<String>) -> SelectOption<String> {
    let mut option = SelectOption::new(title.to_owned(), "info".to_owned());
    option.footer = Some(footer);
    option.description = Some(description);
    option.details = details;
    option
}

#[derive(Clone, Copy)]
enum NativeView {
    Recent,
    Largest,
    Archived,
}

fn storage(tui: &Tui) {
    let client = tui.data.client().clone();
    toast(tui, Variant::Info, "Loading storage…");
    tui.app.spawn(
        call_json(&client, "GET", "/api/experimental/storage".to_owned(), None),
        bind!(tui, |tui, _, result| match result {
            Ok(value) => storage_list(&tui, value),
            Err(error) => toast(&tui, Variant::Error, format!("Storage failed: {error}")),
        }),
    );
}

fn storage_list(tui: &Tui, value: Value) {
    let summary = &value["data"]["summary"];
    let native_bytes = summary["nativeBytes"].as_f64().unwrap_or(0.0);
    let native_total = summary["nativeSessions"].as_u64().unwrap_or(0);
    let native_archived = summary["nativeArchived"].as_u64().unwrap_or(0);
    let native_active = native_total.saturating_sub(native_archived);
    let legacy_ok = !summary["legacyError"].is_string() && summary["legacyAllowed"].as_bool().unwrap_or(true);
    let legacy_total = summary["legacySessions"].as_u64().unwrap_or(0);
    let legacy_summary = if legacy_ok {
        format!("{} · {} chats", bytes(summary["legacyBytes"].as_f64().unwrap_or(0.0)), legacy_total)
    } else {
        "unavailable".to_owned()
    };
    let description = format!(
        "Native database: {} · {} chats ({} archived)    OpenCode database (read-only): {}",
        bytes(native_bytes), native_total, native_archived, legacy_summary
    );
    let row = |title: &str, value: &str, category: &str, description: &str, footer: String| {
        let mut option = SelectOption::new(title.to_owned(), value.to_owned()).category(category);
        option.description = Some(description.to_owned());
        option.footer = Some(footer);
        option
    };
    let rows = vec![
        row(
            "Storage details",
            "overview",
            "Overview",
            "Database paths, sizes and chat counts for the native and OpenCode databases",
            "info".into(),
        ),
        row(
            "Browse native chats",
            "native-recent",
            "Native chats · ReallyOpenCode database",
            "Active native chats with message count, size and age; select a chat to archive it",
            format!("{native_active} active"),
        ),
        row(
            "Largest native chats",
            "native-size",
            "Native chats · ReallyOpenCode database",
            "Active native chats sorted by stored conversation size; select a chat to archive it",
            "by size".into(),
        ),
        row(
            "Archive inactive chats…",
            "native-inactive",
            "Native chats · ReallyOpenCode database",
            "Choose 7, 30, 60 or 90 days of inactivity and archive matching native chats",
            "7/30/60/90 days".into(),
        ),
        row(
            "Compress old chats…",
            "compress",
            "Native chats · ReallyOpenCode database",
            "Remove messages older than each old chat's newest completed compaction summary: keeps summaries and later messages, never deletes chats",
            "keeps summaries".into(),
        ),
        row(
            "Archived chats",
            "native-archived",
            "Native chats · ReallyOpenCode database",
            "Restore archived native chats; archiving hides chats without deleting messages",
            format!("{native_archived} archived"),
        ),
        row(
            "OpenCode chats (read-only)",
            "legacy",
            "OpenCode · original database (read-only)",
            "Browse chats in the original OpenCode database: inspect a chat, load its size, or replace its native copy",
            if legacy_ok { format!("{legacy_total} chats") } else { "unavailable".into() },
        ),
        row(
            "Export to OpenCode…",
            "export",
            "Transfer",
            "Create an independent transfer JSON with fresh IDs; never writes to the OpenCode database",
            "JSON".into(),
        ),
    ];
    let data = value.clone();
    open_select(tui, "Storage", Some(description), rows, move |tui, option| {
        match option.value.as_str() {
            "overview" => storage_overview(tui, &data),
            "native-recent" => storage_native(tui, &data, NativeView::Recent),
            "native-size" => storage_native(tui, &data, NativeView::Largest),
            "native-inactive" => storage_inactive_days(tui, &data),
            "compress" => storage_compress_days(tui, &data),
            "native-archived" => storage_native(tui, &data, NativeView::Archived),
            "legacy" => storage_legacy_list(tui, &data),
            "export" => convertback(tui),
            _ => {}
        }
    });
}

fn storage_overview(tui: &Tui, value: &Value) {
    let summary = &value["data"]["summary"];
    let native_path = summary["nativePath"].as_str().unwrap_or("unknown");
    let legacy_path = summary["legacyPath"].as_str().unwrap_or("unknown");
    let native_bytes = summary["nativeBytes"].as_f64().unwrap_or(0.0);
    let native_total = summary["nativeSessions"].as_u64().unwrap_or(0);
    let native_archived = summary["nativeArchived"].as_u64().unwrap_or(0);
    let native_messages = summary["nativeMessages"].as_u64().unwrap_or(0);
    let native_data = summary["nativeDataBytes"].as_f64().unwrap_or(0.0);
    let legacy_ok = !summary["legacyError"].is_string() && summary["legacyAllowed"].as_bool().unwrap_or(true);
    let legacy_bytes = summary["legacyBytes"].as_f64().unwrap_or(0.0);
    let legacy_sessions = summary["legacySessions"].as_u64().unwrap_or(0);
    let legacy_messages = summary["legacyMessages"].as_u64().unwrap_or(0);
    let native_desc = format!("{native_total} chats · {native_archived} archived · {native_messages} messages");
    let native_details = vec![
        format!("Path: {native_path}"),
        format!("DB files (SQLite + WAL + shm): {}", bytes(native_bytes)),
        format!("Conversation data: {}", bytes(native_data)),
        "Archiving hides chats; messages stay stored.".to_owned(),
    ];
    let legacy_desc = if legacy_ok {
        format!("{legacy_sessions} chats · {legacy_messages} messages")
    } else {
        summary["legacyError"].as_str().unwrap_or("not available").to_owned()
    };
    let legacy_footer = if legacy_ok { bytes(legacy_bytes) } else { "unavailable".into() };
    let legacy_details = vec![
        format!("Path: {legacy_path}"),
        "Read-only: never edited or deleted.".to_owned(),
        "Chat sizes load on demand.".to_owned(),
    ];
    let rows = vec![
        SelectOption::new("← Back to storage", "back".to_owned()).category("Storage"),
        storage_info_row("Native database", bytes(native_bytes), native_desc, native_details),
        storage_info_row("OpenCode database (read-only)", legacy_footer, legacy_desc, legacy_details),
        storage_info_row(
            "Notes",
            "info".into(),
            "Archiving never deletes messages or frees disk space.".into(),
            vec![
                "Transfer exports and backups are written on the server.".to_owned(),
                "OpenCode's database is never modified by ReallyOpenCode.".to_owned(),
            ],
        ),
    ];
    open_select(
        tui,
        "Storage details",
        Some("Read-only report of database files, paths and chat counts.".into()),
        rows,
        move |tui, option| {
            if option.value == "back" {
                storage(tui);
            }
        },
    );
}

fn storage_native(tui: &Tui, value: &Value, view: NativeView) {
    let now = opencode_util::time::now_ms() as f64;
    let archived = matches!(view, NativeView::Archived);
    let mut sessions: Vec<Value> = value["data"]["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["source"] == "native" && row["archived"].as_bool().unwrap_or(false) == archived)
        .cloned()
        .collect();
    if matches!(view, NativeView::Largest) {
        sessions.sort_by_key(|row| std::cmp::Reverse(footprint(row)));
    }
    let (title, description, empty) = match view {
        NativeView::Recent => (
            "Native chats",
            "Active chats in the ReallyOpenCode database. Select a chat to archive it. Sizes are stored conversation bytes (messages, events and inbox), excluding SQLite overhead.",
            "No active native chats.",
        ),
        NativeView::Largest => (
            "Largest native chats",
            "Active native chats sorted by stored conversation size. Select a chat to archive it. Archiving does not free disk space.",
            "No active native chats.",
        ),
        NativeView::Archived => (
            "Archived native chats",
            "Archived chats stay stored in the native database. Select one to restore it to the active chat list.",
            "No archived native chats.",
        ),
    };
    let mut rows = vec![SelectOption::new("← Back to storage", "back".to_owned()).category("Storage")];
    if sessions.is_empty() {
        let mut row = SelectOption::new(empty, "back".to_owned()).category("Native chats");
        row.disabled = true;
        rows.push(row);
    }
    for (index, row) in sessions.iter().enumerate() {
        let mut item = SelectOption::new(storage_title(row), index.to_string()).category("Native chats");
        item.footer = Some(bytes(footprint(row) as f64));
        item.description = Some(storage_row_description(row, now));
        item.details = vec![
            format!("ID: {}", row["id"].as_str().unwrap_or_default()),
            format!("Directory: {}", row["directory"].as_str().unwrap_or_default()),
            format!(
                "Messages: {} · Events: {} · Inbox: {}",
                bytes(row["messageBytes"].as_f64().unwrap_or_default()),
                bytes(row["eventBytes"].as_f64().unwrap_or_default()),
                bytes(row["inboxBytes"].as_f64().unwrap_or_default())
            ),
        ];
        rows.push(item);
    }
    open_select(tui, format!("{title} · {}", sessions.len()), Some(description.into()), rows, move |tui, option| {
        if option.value == "back" {
            return storage(tui);
        }
        let Ok(index) = option.value.parse::<usize>() else { return };
        let Some(row) = sessions.get(index) else { return };
        storage_confirm(tui, vec![json!([row["id"], row["updated"]])], archived, &storage_title(row));
    });
}

fn storage_inactive_days(tui: &Tui, value: &Value) {
    let now = opencode_util::time::now_ms() as f64;
    let count = |days: u32| {
        value["data"]["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| {
                row["source"] == "native"
                    && !row["archived"].as_bool().unwrap_or(false)
                    && row["updated"]
                        .as_f64()
                        .is_some_and(|ms| now - ms >= days as f64 * 86_400_000.0)
            })
            .count()
    };
    let default = tui.ro.settings().storage.archive_days;
    let mut thresholds = vec![7u32, 30, 60, 90];
    thresholds.sort_by_key(|days| if *days == default { 0 } else { 1 });
    let mut rows = vec![SelectOption::new("← Back to storage", "back".to_owned()).category("Storage")];
    for days in thresholds {
        let mut row = SelectOption::new(format!("Inactive for {days}+ days"), days.to_string()).category("Threshold");
        row.footer = Some(if days == default {
            format!("{} chat(s) · default", count(days))
        } else {
            format!("{} chat(s)", count(days))
        });
        row.description = Some(format!(
            "List active native chats last updated at least {days} days ago so they can be archived"
        ));
        rows.push(row);
    }
    let data = value.clone();
    open_select(
        tui,
        "Archive inactive chats",
        Some("Choose an inactivity threshold. Only non-archived native chats are affected; messages are kept and the OpenCode database is not touched.".into()),
        rows,
        move |tui, option| {
            if option.value == "back" {
                return storage(tui);
            }
            let Ok(days) = option.value.parse::<u32>() else { return };
            storage_inactive_list(tui, &data, days);
        },
    );
}

fn storage_inactive_list(tui: &Tui, value: &Value, days: u32) {
    let now = opencode_util::time::now_ms() as f64;
    let sessions: Vec<Value> = value["data"]["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| {
            row["source"] == "native"
                && !row["archived"].as_bool().unwrap_or(false)
                && row["updated"]
                    .as_f64()
                    .is_some_and(|ms| now - ms >= days as f64 * 86_400_000.0)
        })
        .cloned()
        .collect();
    let mut rows = vec![SelectOption::new("← Back to thresholds", "back".to_owned()).category("Storage")];
    if sessions.is_empty() {
        let mut row = SelectOption::new(format!("No native chats inactive for {days}+ days"), "back".to_owned())
            .category("Native chats");
        row.disabled = true;
        rows.push(row);
    } else {
        let mut bulk = SelectOption::new(
            format!("Archive all {} matching chats…", sessions.len()),
            "all".to_owned(),
        )
        .category("Bulk action");
        bulk.description = Some(format!(
            "Archive every active native chat inactive for {days}+ days. Messages are kept and can be restored."
        ));
        rows.push(bulk);
    }
    for (index, row) in sessions.iter().enumerate() {
        let mut item = SelectOption::new(storage_title(row), index.to_string()).category("Native chats");
        item.footer = Some(bytes(footprint(row) as f64));
        item.description = Some(storage_row_description(row, now));
        item.details = vec![
            format!("ID: {}", row["id"].as_str().unwrap_or_default()),
            format!("Directory: {}", row["directory"].as_str().unwrap_or_default()),
            format!("Inactive for {days}+ days"),
        ];
        rows.push(item);
    }
    let data = value.clone();
    open_select(
        tui,
        format!("Inactive ≥ {days} days · {}", sessions.len()),
        Some("Select a chat to archive it, or use the bulk action. Archiving hides chats without deleting messages.".into()),
        rows,
        move |tui, option| {
            if option.value == "back" {
                return storage_inactive_days(tui, &data);
            }
            let scope: Vec<Value> = if option.value == "all" {
                sessions.clone()
            } else {
                let Ok(index) = option.value.parse::<usize>() else { return };
                let Some(row) = sessions.get(index) else { return };
                vec![row.clone()]
            };
            let selected: Vec<Value> = scope.iter().map(|row| json!([row["id"], row["updated"]])).collect();
            let title = if scope.len() == 1 { storage_title(&scope[0]) } else { format!("{} chats", scope.len()) };
            storage_confirm(tui, selected, false, &title);
        },
    );
}

fn storage_compress_days(tui: &Tui, value: &Value) {
    let now = opencode_util::time::now_ms() as f64;
    let count = |days: u32| {
        value["data"]["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| {
                row["source"] == "native"
                    && row["updated"]
                        .as_f64()
                        .is_some_and(|ms| now - ms >= days as f64 * 86_400_000.0)
            })
            .count()
    };
    let default = tui.ro.settings().storage.archive_days;
    let mut thresholds = vec![7u32, 30, 60, 90];
    thresholds.sort_by_key(|days| if *days == default { 0 } else { 1 });
    let mut rows = vec![SelectOption::new("← Back to storage", "back".to_owned()).category("Storage")];
    for days in thresholds {
        let mut row = SelectOption::new(format!("Chats inactive for {days}+ days"), days.to_string())
            .category("Threshold");
        row.footer = Some(if days == default {
            format!("{} chat(s) · default", count(days))
        } else {
            format!("{} chat(s)", count(days))
        });
        row.description = Some(format!(
            "Compress chats last updated at least {days} days ago: keep each chat's newest completed compaction summary and later messages, remove only older messages. Chats without a compaction are untouched"
        ));
        rows.push(row);
    }
    open_select(
        tui,
        "Compress old chats",
        Some("Compressing removes old messages that a completed compaction summary already replaced. It never deletes chats or summaries, and never modifies OpenCode's database.".into()),
        rows,
        move |tui, option| {
            if option.value == "back" {
                return storage(tui);
            }
            let Ok(days) = option.value.parse::<u32>() else { return };
            let choices = vec![
                SelectOption::new("Cancel", "cancel".to_owned()),
                SelectOption::new(format!("Compress chats inactive for {days}+ days"), "compress".to_owned()),
            ];
            open_select(
                tui,
                "Compress old chats",
                Some(format!(
                    "Remove messages older than the newest completed compaction summary in every chat inactive for {days}+ days? Summaries and all later messages stay; chats without a completed compaction are not changed; top-level chats are never deleted. OpenCode's database is never touched."
                )),
                choices,
                move |tui, choice| {
                    if choice.value != "compress" {
                        return storage(tui);
                    }
                    let client = tui.data.client().clone();
                    let weak = tui.weak();
                    toast(tui, Variant::Info, "Compressing old chats…");
                    tui.app.spawn(
                        call_json(
                            &client,
                            "POST",
                            "/api/experimental/storage/compress".to_owned(),
                            Some(json!({ "days": days })),
                        ),
                        move |_, result| {
                            let Some(tui) = weak.upgrade() else { return };
                            match result {
                                Ok(value) => {
                                    let compressed = value
                                        .pointer("/data/compressed")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0);
                                    let removed = value
                                        .pointer("/data/removed")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0);
                                    toast(
                                        &tui,
                                        Variant::Info,
                                        format!("Compressed {compressed} chat(s); removed {removed} older message(s)"),
                                    );
                                    storage(&tui);
                                }
                                Err(error) => {
                                    toast(&tui, Variant::Error, format!("Compress failed: {error}"));
                                }
                            }
                        },
                    );
                },
            );
        },
    );
}

fn storage_legacy_list(tui: &Tui, value: &Value) {
    let now = opencode_util::time::now_ms() as f64;
    let summary = &value["data"]["summary"];
    let legacy_ok = !summary["legacyError"].is_string() && summary["legacyAllowed"].as_bool().unwrap_or(true);
    let sessions: Vec<Value> = value["data"]["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["source"] == "legacy")
        .cloned()
        .collect();
    let mut rows = vec![SelectOption::new("← Back to storage", "back".to_owned()).category("Storage")];
    if sessions.is_empty() {
        let mut row = SelectOption::new(
            if legacy_ok { "No OpenCode chats found" } else { "OpenCode database unavailable" },
            "back".to_owned(),
        )
        .category("OpenCode chats");
        row.disabled = true;
        row.description = Some(if legacy_ok {
            "The original OpenCode database is readable but contains no chats.".into()
        } else {
            format!(
                "{} ({})",
                summary["legacyPath"].as_str().unwrap_or("opencode.db"),
                summary["legacyError"].as_str().unwrap_or("not available")
            )
        });
        rows.push(row);
    }
    for (index, row) in sessions.iter().enumerate() {
        let mut item = SelectOption::new(storage_title(row), index.to_string()).category("OpenCode chats");
        item.footer = Some(format!("{} messages", row["messages"].as_u64().unwrap_or(0)));
        item.description = Some(format!(
            "{} · {}",
            row["directory"].as_str().unwrap_or_default(),
            storage_row_description(row, now)
        ));
        item.details = vec![format!("Session ID: {}", row["id"].as_str().unwrap_or_default())];
        rows.push(item);
    }
    let data = value.clone();
    open_select(
        tui,
        format!("OpenCode chats (read-only) · {}", sessions.len()),
        Some("Chats in the original OpenCode database. ReallyOpenCode only reads this database and never edits or deletes it. Select a chat to inspect it or replace its native copy.".into()),
        rows,
        move |tui, option| {
            if option.value == "back" {
                return storage(tui);
            }
            let Ok(index) = option.value.parse::<usize>() else { return };
            let Some(row) = sessions.get(index) else { return };
            storage_legacy_detail(tui, &data, row, None);
        },
    );
}

fn storage_legacy_detail(tui: &Tui, value: &Value, row: &Value, footprint_data: Option<Value>) {
    let now = opencode_util::time::now_ms() as f64;
    let title = storage_title(row);
    let id = row["id"].as_str().unwrap_or_default().to_owned();
    let messages = row["messages"].as_u64().unwrap_or(0);
    let directory = row["directory"].as_str().unwrap_or_default().to_owned();
    let updated = row["updated"].as_f64().unwrap_or(now);
    let mut rows = vec![
        SelectOption::new("← Back to OpenCode chats", "back".to_owned()).category("Storage"),
        {
            let mut row =
                SelectOption::new("Replace from OpenCode…", "replace".to_owned()).category("Actions");
            row.footer = Some("overwrite native copy".into());
            row.description = Some(
                "Copy this OpenCode chat into ReallyOpenCode's native database, replacing its native copy. The OpenCode database is never modified; the sync baseline resets so later OpenCode changes keep pulling."
                    .into(),
            );
            row
        },
    ];
    match footprint_data.as_ref() {
        Some(data) => {
            let message_bytes = data["messageBytes"].as_f64().unwrap_or(0.0);
            let part_bytes = data["partBytes"].as_f64().unwrap_or(0.0);
            rows.push(storage_info_row(
                "Message data",
                bytes(message_bytes),
                "Serialized message rows for this chat".into(),
                vec![],
            ));
            rows.push(storage_info_row(
                "Part data",
                bytes(part_bytes),
                "Serialized content parts (text, reasoning, tool calls)".into(),
                vec![],
            ));
            rows.push(storage_info_row(
                "Total footprint",
                bytes(message_bytes + part_bytes),
                "Exact bytes read from this chat's transcript on demand".into(),
                vec![],
            ));
        }
        None => {
            let mut load = SelectOption::new("Load message & part size…", "size".to_owned()).category("Footprint");
            load.footer = Some("on demand".into());
            load.description = Some(
                "Read this chat's transcript once to compute exact message and part bytes (never scans the whole database)"
                    .into(),
            );
            rows.push(load);
        }
    }
    rows.push(storage_info_row(
        "Chat",
        format!("{messages} messages"),
        title.clone(),
        vec![format!("Session ID: {id}"), format!("Directory: {directory}"), format!("Updated: {}", storage_age(now, updated))],
    ));
    rows.push(storage_info_row(
        "Storage",
        "read-only".into(),
        "This chat lives in the original OpenCode database. ReallyOpenCode does not edit or delete it.".into(),
        vec!["Replacing the native copy only writes to ReallyOpenCode's own database.".into()],
    ));
    let data = value.clone();
    let row = row.clone();
    open_select(
        tui,
        "OpenCode chat",
        Some(format!("{title} · {id}")),
        rows,
        move |tui, option| {
            match option.value.as_str() {
                "back" => storage_legacy_list(tui, &data),
                "size" => {
                    let client = tui.data.client().clone();
                    let weak = tui.weak();
                    let snapshot = data.clone();
                    let row = row.clone();
                    let id = row["id"].as_str().unwrap_or_default().to_owned();
                    toast(tui, Variant::Info, "Reading message & part size…");
                    tui.app.spawn(
                        call_json(&client, "GET", format!("/api/experimental/storage/legacy/{id}"), None),
                        move |_, result| {
                            let Some(tui) = weak.upgrade() else { return };
                            match result {
                                Ok(fetched) => {
                                    storage_legacy_detail(&tui, &snapshot, &row, Some(fetched["data"].clone()))
                                }
                                Err(error) => {
                                    toast(&tui, Variant::Error, format!("Could not read footprint: {error}"))
                                }
                            }
                        },
                    );
                }
                "replace" => {
                    let id = row["id"].as_str().unwrap_or_default().to_owned();
                    let title = storage_title(&row);
                    storage_sync_confirm(tui, id, title, messages);
                }
                _ => {}
            }
        },
    );
}

fn storage_sync_confirm(tui: &Tui, id: String, title: String, count: u64) {
    let options = vec![
        SelectOption::new("Cancel", "cancel".to_owned()),
        SelectOption::new("Replace native copy", "replace".to_owned()),
    ];
    open_select(
        tui,
        format!("Replace native copy · {}", title.chars().take(48).collect::<String>()),
        Some(format!(
            "Copy the current OpenCode version of \"{title}\" ({count} messages) into ReallyOpenCode? Only the native copy is overwritten; the original OpenCode database is never modified. The sync baseline resets so later OpenCode changes keep pulling. Reopen the chat after replacing."
        )),
        options,
        move |tui, choice| {
            if choice.value != "replace" {
                return storage(tui);
            }
            let client = tui.data.client().clone();
            let weak = tui.weak();
            let id = id.clone();
            tui.app.spawn(
                call_json(
                    &client,
                    "POST",
                    format!("/api/experimental/session/{id}/replace-from-legacy"),
                    Some(json!({})),
                ),
                move |_, result| {
                    let Some(tui) = weak.upgrade() else { return };
                    match result {
                        Ok(value) => {
                            let n = value.pointer("/data/messages").and_then(Value::as_u64).unwrap_or(0);
                            toast(&tui, Variant::Info, format!("Native copy replaced: {n} messages. Reopen the chat to see the changes."));
                            storage(&tui);
                        }
                        Err(error) => toast(&tui, Variant::Error, format!("Could not replace the native copy: {error}")),
                    }
                },
            );
        },
    );
}

fn storage_confirm(tui: &Tui, selected: Vec<Value>, restore: bool, title: &str) {
    let action = if restore { "restore" } else { "archive" };
    let verb = if restore { "Restore" } else { "Archive" };
    let past = if restore { "Restored" } else { "Archived" };
    let count = selected.len();
    let subject = if count == 1 {
        format!("\"{}\"", title.chars().take(48).collect::<String>())
    } else {
        format!("{count} chats")
    };
    let description = if restore {
        format!(
            "Restore {subject} to the active native chat list? Messages are unchanged and the OpenCode database is not touched."
        )
    } else {
        format!(
            "Archive {subject}? Archived chats are hidden from active native lists but all messages stay in the ReallyOpenCode database and can be restored later. This does not free disk space or modify OpenCode."
        )
    };
    let options = vec![
        SelectOption::new("Cancel", "cancel".to_owned()),
        SelectOption::new(format!("{verb} {}", if count == 1 { "chat" } else { "chats" }), action.to_owned()),
    ];
    open_select(
        tui,
        format!("{verb} {}", if count == 1 { "chat" } else { "chats" }),
        Some(description),
        options,
        move |tui, choice| {
            if choice.value != action {
                return storage(tui);
            }
            let client = tui.data.client().clone();
            let weak = tui.weak();
            tui.app.spawn(
                call_json(
                    &client,
                    "POST",
                    "/api/experimental/storage/archive".to_owned(),
                    Some(json!({ "selected": selected, "action": action })),
                ),
                move |_, result| {
                    let Some(tui) = weak.upgrade() else { return };
                    match result {
                        Ok(value) => {
                            let n = value["data"]["count"].as_u64().unwrap_or(0);
                            toast(&tui, Variant::Info, format!("{past} {n} chat(s)"));
                            storage(&tui);
                        }
                        Err(error) => toast(&tui, Variant::Error, format!("{verb} failed: {error}")),
                    }
                },
            );
        },
    );
}

// ---- /fakecontext ----------------------------------------------------------

fn current_session(tui: &Tui) -> Option<SessionID> {
    match &*tui.route() {
        Route::Session { id } => Some(id.clone()),
        _ => None,
    }
}

pub(crate) fn visual_active(tui: &Tui, session: &SessionID) -> bool {
    tui.fake_context.borrow().as_ref() == Some(session)
}

/// Turns Fake Context visual mode on or off for [sid] and refreshes the transcript.
fn set_visual(tui: &Tui, sid: &SessionID, enable: bool) {
    *tui.fake_context.borrow_mut() = enable.then(|| sid.clone());
    tui.dialogs.clear();
    let task = tui.data.message_reload(sid);
    crate::routes::session::form::quiet(tui, tui.data.session_sync(sid, true));
    let notice = if enable {
        "Visual mode enabled · click a message to edit · right-click for actions"
    } else {
        "Visual mode disabled"
    };
    tui.app.spawn(
        task,
        bind!(tui, |tui, _, result| {
            let (variant, text) = match result {
                Ok(()) => (Variant::Info, notice.to_owned()),
                Err(error) => (Variant::Warning, format!("{notice} · Reload failed: {error}")),
            };
            toast(&tui, variant, text);
        }),
    );
}

/// Right-click actions on a transcript row (available with or without visual mode).
pub(crate) fn context_menu(
    tui: &Tui,
    session: &SessionID,
    message: &str,
    part: Option<crate::routes::session::messages::list::Part>,
) {
    let sid = session.clone();
    let id = message.to_owned();
    let active = visual_active(tui, session);
    let prefill_row = if prefill_on_save(tui) {
        "✓ Prefill after Fake Context save"
    } else {
        "Prefill after Fake Context save"
    };
    let rows = vec![
        fake_row(if active { "✓ Fake Context visual mode" } else { "Fake Context visual mode" }, "toggle"),
        fake_row("Edit message", "edit"),
        fake_row("⏸ Pause & edit thinking (live)", "live"),
        fake_row("⟳ Continue with prefill from here", "continue"),
        fake_row(prefill_row, "prefill"),
        fake_row("Message options…", "menu"),
    ];
    let sid_for_toggle = sid.clone();
    open_select(tui, "Message actions", None, rows, move |tui, choice| {
        match choice.value.as_str() {
            "toggle" => set_visual(tui, &sid_for_toggle, !visual_active(tui, &sid_for_toggle)),
            "edit" => match part {
                Some(part) => edit_part_clicked(tui, &sid, &id, part),
                None => edit_message_clicked(tui, &sid, &id),
            },
            "live" => live_edit_clicked(tui, &sid, &id),
            "continue" => prefill_continue(tui, &sid, &id),
            "prefill" => toggle_prefill_after_save(tui),
            _ => edit_clicked(tui, &sid, &id),
        }
    });
}

fn fake_row(label: impl Into<String>, action: impl Into<String>) -> SelectOption<String> {
    SelectOption::new(label.into(), action.into())
}

struct InlineEditor {
    view: View,
    field: Textarea,
    handler: Option<opentui::app::HandlerId>,
    submit: Rc<dyn Fn(&Tui, &str, bool)>,
    cancel: Option<Rc<dyn Fn(&Tui)>>,
    closing: bool,
}

thread_local! {
    static INLINE_EDITOR: RefCell<Option<InlineEditor>> = const { RefCell::new(None) };
}

fn finish_inline_edit(tui: &Tui, save: bool, text: String, force_prefill: bool) {
    let state = INLINE_EDITOR.with(|cell| cell.borrow_mut().take());
    let Some(mut editor) = state else { return };
    if let Some(id) = editor.handler.take() {
        tui.app.remove_handler(id);
    }
    editor.view.detach();
    if let Some(textarea) = tui.textarea.borrow().clone() {
        tui.app.focus(&textarea);
    }
    tui.app.request_redraw();
    if save {
        (editor.submit)(tui, &text, force_prefill);
    } else if let Some(cancel) = editor.cancel {
        cancel(tui);
    }
}

fn inline_field(
    tui: &Tui,
    title: &str,
    initial: &str,
    allow_prefill: bool,
    submit: impl Fn(&Tui, &str, bool) + 'static,
) {
    let anchor = take_click();
    let Some((x, y)) = anchor else {
        fake_field(tui, title, initial, move |tui, text| submit(tui, text, false));
        return;
    };
    if INLINE_EDITOR.with(|cell| cell.borrow().is_some()) {
        finish_inline_edit(tui, false, String::new(), false);
    }
    let (width, height) = tui.app.size();
    let (x, y) = (x as u16, y as u16);
    let left = x.min(width.saturating_sub(28));
    let top = y.saturating_sub(1).min(height.saturating_sub(9));
    let box_width = 64u16.min(width.saturating_sub(left + 2).max(24));
    let app = &tui.app;
    let theme = tui.page();
    let title_text = Text::new(app, title).fg(theme.text.muted);
    let field = Textarea::new(app).height(6).wrap(WrapMode::Word);
    field.set_text(initial);
    field.colors(theme.text.base, Color::TRANSPARENT).focused_colors(theme.text.base, Color::TRANSPARENT).cursor_color(theme.text.base);
    let hint_label = if allow_prefill {
        "Ctrl+S save · Ctrl+P save & prefill · Esc cancel"
    } else {
        "Ctrl+S save · Esc cancel"
    };
    let hint = Text::new(app, hint_label).fg(theme.text.muted);
    let view = View::new(app)
        .absolute()
        .z_index(4000)
        .position(Edge::Top, top as u32)
        .position(Edge::Left, left as u32)
        .width(box_width as u32)
        .column()
        .bg(theme.background.raised.base)
        .border(BorderStyle::Single)
        .padding_x(1)
        .child(&title_text)
        .child(&field)
        .child(&hint);
    opencode_tui_ui::root::add(app, &view);
    tui.app.focus(&field);
    let weak = tui.weak();
    let handler = app.on_key_capture(move |cx, key| {
        let action = if key.matches("ctrl+s") {
            Some((true, false))
        } else if allow_prefill && key.matches("ctrl+p") {
            Some((true, true))
        } else if key.matches("escape") {
            Some((false, false))
        } else {
            None
        };
        let Some((save, force_prefill)) = action else { return };
        let text = INLINE_EDITOR.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(editor) = borrow.as_mut() else { return None };
            if editor.closing {
                return None;
            }
            editor.closing = true;
            Some(if save { editor.field.text() } else { String::new() })
        });
        let Some(text) = text else { return };
        cx.prevent_default();
        cx.stop_propagation();
        let weak = weak.clone();
        if let Some(tui) = weak.upgrade() {
            tui.app.set_timeout(Duration::from_millis(1), move |_| {
                if let Some(tui) = weak.upgrade() {
                    finish_inline_edit(&tui, save, text, force_prefill);
                }
            });
        }
    });
    INLINE_EDITOR.with(|cell| {
        *cell.borrow_mut() = Some(InlineEditor {
            view,
            field,
            handler: Some(handler),
            submit: Rc::new(submit),
            cancel: None,
            closing: false,
        });
    });
}

fn live_reasoning_target(data: &Value) -> (usize, String) {
    let mut ordinal = 0usize;
    if let Some(items) = data["content"].as_array() {
        for item in items {
            if item["type"] == "reasoning" {
                return (ordinal, item["text"].as_str().unwrap_or("").to_owned());
            }
            ordinal += 0;
        }
    }
    (0, String::new())
}

fn live_edit_thinking(tui: &Tui, sid: SessionID, id: String, initial: String, ordinal: usize) {
    let (sid, id) = (sid.clone(), id.clone());
    tui.app.spawn(
        call_json(tui.data.client(), "POST", format!("/api/session/{sid}/pause"), Some(json!({}))),
        bind!(tui, |tui, _, result| match result {
            Ok(_) => live_edit_field(&tui, "Pause & edit thinking", &initial, sid.clone(), id.clone(), ordinal),
            Err(error) => toast(&tui, Variant::Error, format!("Couldn’t pause: {error}")),
        }),
    );
}

fn live_edit_field(tui: &Tui, title: &str, initial: &str, sid: SessionID, id: String, ordinal: usize) {
    let (title, initial, weak, weak_cancel) = (title.to_owned(), initial.to_owned(), tui.weak(), tui.weak());
    let anchor = take_click();
    tui.dialogs.replace(
        move |cx| {
            let (weak, weak_cancel) = (weak.clone(), weak_cancel.clone());
            let (sid_confirm, id_confirm) = (sid.clone(), id.clone());
            let sid_edit = sid.clone();
            let sid_cancel = sid.clone();
            let (view, handle) = prompt(
                cx,
                PromptProps {
                    title: title.clone(),
                    value: Some(initial.clone()),
                    size: DialogSize::Large,
                    on_confirm: Some(Rc::new(move |text| {
                        if let Some(tui) = weak.upgrade() {
                            let (s, i) = (sid_confirm.clone(), id_confirm.clone());
                            let text = text.to_owned();
                            let client = tui.data.client().clone();
                            tui.app.spawn(
                                async move {
                                    let edit = call_json(
                                        &client,
                                        "POST",
                                        format!("/api/session/{s}/message/{i}/fake/live-edit"),
                                        Some(json!({"type": "reasoning", "ordinal": ordinal, "text": text})),
                                    )
                                    .await;
                                    let _ = call_json(&client, "POST", format!("/api/session/{s}/resume"), Some(json!({}))).await;
                                    edit
                                },
                                bind!(tui, |tui, _, result| match result {
                                    Ok(_) => toast(&tui, Variant::Info, "Live edit queued and stream resumed"),
                                    Err(error) => toast(&tui, Variant::Error, error),
                                }),
                            );
                        }
                    })),
                    on_cancel: Some(Rc::new(move || {
                        if let Some(tui) = weak_cancel.upgrade() {
                            let s = sid_cancel.clone();
                            tui.app.spawn(
                                call_json(tui.data.client(), "POST", format!("/api/session/{s}/resume"), Some(json!({}))),
                                bind!(tui, |_, _, _| {}),
                            );
                        }
                    })),
                    ..Default::default()
                },
            );
            handle.field().height(6).wrap(WrapMode::Word);
            let _ = &sid_edit;
            view
        },
        None,
        anchor.map_or_else(|| DialogOptions::new(DialogSize::Large), |(x, y)| DialogOptions::new(DialogSize::Large).at(x, y)),
    );
}

fn live_edit_clicked(tui: &Tui, sid: &SessionID, id: &str) {
    let sid = sid.clone();
    let id = id.to_owned();
    fetch_fake_message(tui, &sid, &id, |tui, msg| {
        let (ordinal, initial) = live_reasoning_target(&msg.data);
        live_edit_thinking(tui, msg.sid, msg.id, initial, ordinal);
    });
}

fn preview(text: &str) -> String {
    text.trim().lines().next().unwrap_or_default().chars().take(64).collect()
}

fn fakecontext(tui: &Tui) {
    let Some(session) = current_session(tui) else {
        toast(tui, Variant::Warning, "Open a chat to use /fakecontext");
        return;
    };
    let active = visual_active(tui, &session);
    let prefill_row = if prefill_on_save(tui) {
        "✓ Prefill after Fake Context save"
    } else {
        "Prefill after Fake Context save"
    };
    let rows = vec![
        fake_row(if active { "✓ Fake Context visual mode" } else { "Fake Context visual mode · click to edit" }, "toggle"),
        fake_row("Recent messages…", "list"),
        fake_row("+ Create message…", "new"),
        fake_row("+ Create fake subagent…", "child"),
        fake_row(prefill_row, "prefill"),
        fake_row("↶ Undo last change", "undo"),
        fake_row("Restore all original messages…", "reset"),
    ];
    open_select(
        tui,
        "Fake Context",
        Some("Changes are saved into the context the model receives.".into()),
        rows,
        move |tui, choice| {
            let sid = &session;
            match choice.value.as_str() {
                "toggle" => set_visual(tui, sid, !visual_active(tui, sid)),
                "prefill" => toggle_prefill_after_save(tui),
                "list" => recent(tui, sid, None),
                "new" => create_message(tui, sid.clone(), None),
                "child" => {
                    let sid = sid.clone();
                    fake_field(tui, "Subagent title", "", move |tui, title| {
                        let directory =
                            tui.data.read(|s| s.session(&sid).map(|info| info.location.directory.0.clone()));
                        let body = json!({"parentID":sid.0,"title":title,"metadata":{"fake":true},"location":{"directory":directory}});
                        save_fake(tui, &sid, "POST", "/api/session".into(), Some(body), "Subagent created");
                    });
                }
                "undo" => save_fake(
                    tui,
                    sid,
                    "POST",
                    format!("/api/session/{sid}/fake/undo"),
                    Some(json!({})),
                    "Change undone",
                ),
                "reset" => {
                    let sid = sid.clone();
                    fake_confirm(tui, "Restore all original messages?", move |tui| {
                        save_fake(
                            tui,
                            &sid,
                            "POST",
                            format!("/api/session/{sid}/fake/reset"),
                            Some(json!({})),
                            "Messages restored",
                        );
                    });
                }
                _ => {}
            }
        },
    );
}

fn recent(tui: &Tui, session: &SessionID, cursor: Option<&str>) {
    let mut call = Call::new("GET", format!("/api/session/{session}/message"), 200, &[]);
    call.query = vec![("order".into(), "desc".into()), ("limit".into(), "40".into())];
    if let Some(cursor) = cursor {
        call.query.push(("cursor".into(), cursor.to_owned()));
    }
    let client = tui.data.client().clone();
    let sid = session.clone();
    tui.app.spawn(
        async move { client.reply(call).await },
        bind!(tui, |tui, _, result| {
            if current_session(&tui).as_ref() != Some(&sid) {
                return;
            }
            let page = match result {
                Ok(page) => page,
                Err(error) => return toast(&tui, Variant::Error, error.to_string()),
            };
            let mut rows = Vec::new();
            for m in page["data"].as_array().into_iter().flatten() {
                let Some(id) = m["id"].as_str() else { continue };
                let kind = m["type"].as_str().unwrap_or("?");
                let title = m["text"]
                    .as_str()
                    .or_else(|| {
                        m["content"].as_array()?.iter().find_map(|p| p["text"].as_str().or_else(|| p["name"].as_str()))
                    })
                    .unwrap_or(id);
                let mark = if m["fake"] == true { " ✎" } else { "" };
                rows.push(fake_row(format!("[{kind}]{mark} {}", preview(title)), format!("msg:{id}")));
            }
            for (key, label) in [("next", "Older →"), ("previous", "← Newer")] {
                if let Some(cursor) = page["cursor"][key].as_str() {
                    rows.push(fake_row(label, format!("page:{cursor}")));
                }
            }
            rows.push(fake_row("Back", "back"));
            let sid = sid.clone();
            open_select(&tui, "Fake Context · newest first", None, rows, move |tui, choice| {
                if let Some(cursor) = choice.value.strip_prefix("page:") {
                    recent(tui, &sid, Some(cursor));
                } else if let Some(id) = choice.value.strip_prefix("msg:") {
                    edit_clicked(tui, &sid, id);
                } else {
                    fakecontext(tui);
                }
            });
        }),
    );
}

fn fake_confirm(tui: &Tui, title: &str, yes: impl Fn(&Tui) + 'static) {
    open_select(
        tui,
        title,
        None,
        vec![fake_row("Cancel", "no"), fake_row("Confirm", "yes")],
        move |tui, choice| {
            if choice.value == "yes" {
                yes(tui);
            } else {
                tui.dialogs.clear();
            }
        },
    );
}

fn fake_field(tui: &Tui, title: &str, initial: &str, submit: impl Fn(&Tui, &str) + 'static) {
    let (title, initial, weak, submit) = (title.to_owned(), initial.to_owned(), tui.weak(), Rc::new(submit));
    let anchor = take_click();
    tui.dialogs.replace(
        move |cx| {
            let (weak, submit) = (weak.clone(), submit.clone());
            let (view, handle) = prompt(
                cx,
                PromptProps {
                    title: title.clone(),
                    value: Some(initial.clone()),
                    size: DialogSize::Large,
                    on_confirm: Some(Rc::new(move |text| {
                        if let Some(tui) = weak.upgrade() {
                            submit(&tui, text);
                        }
                    })),
                    ..Default::default()
                },
            );
            handle.field().height(6).wrap(WrapMode::Word);
            view
        },
        None,
        anchor.map_or_else(|| DialogOptions::new(DialogSize::Large), |(x, y)| DialogOptions::new(DialogSize::Large).at(x, y)),
    );
}

fn save_fake(
    tui: &Tui,
    session: &SessionID,
    method: &'static str,
    path: String,
    body: Option<Value>,
    notice: &'static str,
) {
    save_fake_after(tui, session, method, path, body, notice, None);
}

fn save_fake_after(
    tui: &Tui,
    session: &SessionID,
    method: &'static str,
    path: String,
    body: Option<Value>,
    notice: &'static str,
    after: Option<Rc<dyn Fn(&Tui)>>,
) {
    let sid = session.clone();
    tui.dialogs.clear();
    tui.app.spawn(
        call_json(tui.data.client(), method, path, body),
        bind!(tui, |tui, _, result| {
            if let Err(error) = result {
                return toast(&tui, Variant::Error, error);
            }
            let task = tui.data.message_reload(&sid);
            crate::routes::session::form::quiet(&tui, tui.data.session_sync(&sid, true));
            tui.app.spawn(
                task,
                bind!(tui, |tui, _, refreshed| match refreshed {
                    Ok(()) => toast(&tui, Variant::Info, notice),
                    Err(error) => toast(&tui, Variant::Warning, format!("{notice} · Reload failed: {error}")),
                }),
            );
            if let Some(after) = &after {
                after(&tui);
            }
        }),
    );
}

fn fake_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn create_message(tui: &Tui, sid: SessionID, after: Option<String>) {
    let rows = vec![fake_row("User", "user"), fake_row("Assistant", "assistant")];
    open_select(tui, "Create message", None, rows, move |tui, choice| {
        let (sid, after) = (sid.clone(), after.clone());
        fake_field(tui, "Message text", "", move |tui, text| {
            let mut body = if choice.value == "assistant" {
                json!({"type":"assistant","content":[{"type":"text","text":text}]})
            } else {
                json!({"type":"user","text":text,"files":[],"agents":[]})
            };
            if let Some(id) = &after {
                body["after"] = json!(id);
            }
            save_fake(tui, &sid, "POST", format!("/api/session/{sid}/message"), Some(body), "Message created");
        });
    });
}

#[derive(Clone)]
struct FakeMessage {
    sid: SessionID,
    id: String,
    data: Value,
}

pub(crate) fn edit_clicked(tui: &Tui, session: &SessionID, message: &str) {
    fetch_fake_message(tui, session, message, |tui, msg| msg.menu(tui));
}

/// Left-click on a user bubble in visual mode: edit its text directly instead of opening the menu.
pub(crate) fn edit_message_clicked(tui: &Tui, session: &SessionID, message: &str) {
    fetch_fake_message(tui, session, message, |tui, msg| {
        if msg.data["text"].is_string() {
            msg.field_inline(tui, "Edit text", "/text".into());
        } else {
            msg.menu(tui);
        }
    });
}

/// Left-click on an assistant part in visual mode: open that part's editor straight away.
pub(crate) fn edit_part_clicked(tui: &Tui, session: &SessionID, message: &str, part: crate::routes::session::messages::list::Part) {
    fetch_fake_message(tui, session, message, move |tui, msg| match content_index(&msg.data, part) {
        Some(i) if matches!(part, crate::routes::session::messages::list::Part::Tool(_)) => msg.part(tui, i),
        Some(i) if msg.data["content"][i]["text"].is_string() => {
            let title = if matches!(part, crate::routes::session::messages::list::Part::Reasoning(_)) {
                "Edit reasoning"
            } else {
                "Edit text"
            };
            msg.field_inline(tui, title, format!("/content/{i}/text"));
        }
        Some(i) => msg.part(tui, i),
        None => msg.menu(tui),
    });
}

fn nth_kind(data: &Value, kind: &str, ordinal: usize) -> Option<usize> {
    data["content"]
        .as_array()?
        .iter()
        .enumerate()
        .filter(|(_, part)| part["type"] == kind)
        .nth(ordinal)
        .map(|(index, _)| index)
}

fn content_index(data: &Value, part: crate::routes::session::messages::list::Part) -> Option<usize> {
    use crate::routes::session::messages::list::Part;
    match part {
        Part::Tool(index) => data["content"].get(index).is_some().then_some(index),
        Part::Text(ordinal) => nth_kind(data, "text", ordinal),
        Part::Reasoning(ordinal) => nth_kind(data, "reasoning", ordinal),
    }
}

fn fetch_fake_message(tui: &Tui, session: &SessionID, message: &str, on_ready: impl Fn(&Tui, FakeMessage) + 'static) {
    let (sid, id) = (session.clone(), message.to_owned());
    let on_ready = Rc::new(on_ready);
    tui.app.spawn(
        call_json(tui.data.client(), "GET", format!("/api/session/{sid}/message/{id}"), None),
        bind!(tui, |tui, _, result| {
            if current_session(&tui).as_ref() != Some(&sid) {
                return;
            }
            match result {
                Ok(mut value) if value["data"].is_object() => {
                    let msg = FakeMessage { sid: sid.clone(), id: id.clone(), data: value["data"].take() };
                    on_ready(&tui, msg);
                }
                Ok(_) => toast(&tui, Variant::Error, "Message not available"),
                Err(error) => toast(&tui, Variant::Error, error),
            }
        }),
    );
}

impl FakeMessage {
    fn save(&self, tui: &Tui, data: Value) {
        self.save_with(tui, data, false);
    }

    fn save_with(&self, tui: &Tui, mut data: Value, force_prefill: bool) {
        let is_assistant = data["type"].as_str() == Some("assistant");
        let continue_after = is_assistant && (force_prefill || prefill_on_save(tui));
        let after = if continue_after {
            let sid = self.sid.clone();
            let id = self.id.clone();
            Some(Rc::new(move |tui: &Tui| prefill_continue(tui, &sid, &id)) as Rc<dyn Fn(&Tui)>)
        } else {
            None
        };
        data["__original"] = self.data.clone();
        save_fake_after(
            tui,
            &self.sid,
            "PATCH",
            format!("/api/session/{}/message/{}", self.sid, self.id),
            Some(data),
            "Message updated",
            after,
        );
    }

    fn menu(self, tui: &Tui) {
        let mut rows = Vec::new();
        if let Some(text) = self.data["text"].as_str() {
            rows.push(fake_row(format!("Text · {}", preview(text)), "text"));
        }
        if let Some(parts) = self.data["content"].as_array() {
            for (index, part) in parts.iter().enumerate() {
                let (label, field) = match part["type"].as_str() {
                    Some("text") => ("Text", "text"),
                    Some("reasoning") => ("Reasoning", "text"),
                    Some("tool") => ("Tool", "name"),
                    _ => continue,
                };
                rows.push(fake_row(
                    format!("{}. {label} · {}", index + 1, preview(part[field].as_str().unwrap_or_default())),
                    index.to_string(),
                ));
            }
            rows.push(fake_row("+ Add part…", "add"));
        }
        let prefill_row = if prefill_on_save(tui) {
            "✓ Prefill after Fake Context save"
        } else {
            "Prefill after Fake Context save"
        };
        rows.extend([
            fake_row("⏸ Pause & edit thinking (live)", "live"),
            fake_row("⟳ Continue with prefill from here", "continue"),
            fake_row(prefill_row, "prefill"),
            fake_row("Insert message after…", "insert"),
            fake_row("Delete message…", "delete"),
            fake_row("Edit advanced JSON", "json"),
            fake_row("Back", "back"),
        ]);
        open_select(tui, "Fake Context · edit message", Some(self.id.clone()), rows, move |tui, choice| {
            let msg = self.clone();
            match choice.value.as_str() {
                "text" => msg.field(tui, "Edit text", "/text".into()),
                "live" => {
                    let (ordinal, initial) = live_reasoning_target(&msg.data);
                    live_edit_thinking(tui, msg.sid.clone(), msg.id.clone(), initial, ordinal);
                }
                "continue" => prefill_continue(tui, &msg.sid, &msg.id),
                "prefill" => toggle_prefill_after_save(tui),
                "add" => msg.add(tui, self.data["content"].as_array().map_or(0, Vec::len)),
                "insert" => create_message(tui, msg.sid, Some(msg.id)),
                "delete" => fake_confirm(tui, "Delete this message?", move |tui| {
                    save_fake(
                        tui,
                        &msg.sid,
                        "DELETE",
                        format!("/api/session/{}/message/{}", msg.sid, msg.id),
                        None,
                        "Message deleted",
                    );
                }),
                "json" => fake_field(tui, "Message · advanced JSON", &msg.data.to_string(), move |tui, text| {
                    match serde_json::from_str::<Value>(text) {
                        Ok(data) if data.is_object() => msg.save(tui, data),
                        _ => toast(tui, Variant::Error, "Expected a JSON object"),
                    }
                }),
                "back" => fakecontext(tui),
                index => {
                    if let Ok(i) = index.parse() {
                        msg.part(tui, i);
                    }
                }
            }
        });
    }

    fn field(self, tui: &Tui, title: &str, path: String) {
        let Some(value) = self.data.pointer(&path) else { return };
        let initial = value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string());
        fake_field(tui, title, &initial, move |tui, text| {
            let mut data = self.data.clone();
            if !update_field(&mut data, &path, text) {
                return toast(tui, Variant::Error, "Invalid value for this field");
            }
            self.save(tui, data);
        });
    }

    fn field_inline(self, tui: &Tui, title: &str, path: String) {
        let Some(value) = self.data.pointer(&path) else { return };
        let initial = value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string());
        let allow_prefill = self.data["type"].as_str() == Some("assistant");
        inline_field(tui, title, &initial, allow_prefill, move |tui, text, force_prefill| {
            let mut data = self.data.clone();
            if !update_field(&mut data, &path, text) {
                return toast(tui, Variant::Error, "Invalid value for this field");
            }
            self.save_with(tui, data, force_prefill);
        });
    }

    fn part(self, tui: &Tui, i: usize) {
        let part = &self.data["content"][i];
        let mut rows = Vec::new();
        if part["type"] == "tool" {
            rows.push(fake_row("Tool name", "/name"));
            let state = &part["state"];
            if state["input"].is_object() {
                input_rows(&state["input"], "/state/input", "Input", &mut rows);
                rows.push(fake_row("+ Input parameter", "param"));
            } else if state["input"].is_string() {
                rows.push(fake_row("Input", "/state/input"));
            }
            if state["error"]["message"].is_string() {
                rows.push(fake_row("Error message", "/state/error/message"));
            }
            for (j, item) in state["content"].as_array().into_iter().flatten().enumerate() {
                if let Some(text) = item["text"].as_str() {
                    rows.push(fake_row(
                        format!("Output {} · {}", j + 1, preview(text)),
                        format!("/state/content/{j}/text"),
                    ));
                }
            }
            if state["status"] == "completed" || state["status"] == "error" {
                rows.push(fake_row("+ Text output", "output"));
            }
        } else {
            rows.push(fake_row(
                if part["type"] == "reasoning" { "Edit reasoning" } else { "Edit text" },
                "/text",
            ));
        }
        rows.extend([
            fake_row("Insert part after…", "add"),
            fake_row("Remove part…", "remove"),
            fake_row("Back", "back"),
        ]);
        open_select(tui, format!("Part {}", i + 1), None, rows, move |tui, choice| {
            let msg = self.clone();
            match choice.value.as_str() {
                "back" => msg.menu(tui),
                "add" => msg.add(tui, i + 1),
                "remove" => fake_confirm(tui, "Delete this part?", move |tui| {
                    let mut data = msg.data.clone();
                    if let Some(parts) = data["content"].as_array_mut() {
                        parts.remove(i);
                        msg.save(tui, data);
                    }
                }),
                "param" => fake_field(tui, "Parameter name", "", move |tui, key| {
                    let key = key.trim().to_owned();
                    if key.is_empty() || msg.data["content"][i]["state"]["input"].get(&key).is_some() {
                        return toast(tui, Variant::Warning, "Choose a new name");
                    }
                    let msg = msg.clone();
                    fake_field(tui, "Parameter value", "", move |tui, value| {
                        let mut data = msg.data.clone();
                        data["content"][i]["state"]["input"][&key] = json!(value);
                        msg.save(tui, data);
                    });
                }),
                "output" => fake_field(tui, "Text output", "", move |tui, text| {
                    let mut data = msg.data.clone();
                    let out = &mut data["content"][i]["state"]["content"];
                    if out.is_null() {
                        *out = json!([]);
                    }
                    if let Some(items) = out.as_array_mut() {
                        items.push(json!({"type":"text","text":text}));
                        msg.save(tui, data);
                    }
                }),
                path => msg.field(tui, &choice.title, format!("/content/{i}{path}")),
            }
        });
    }

    fn add(self, tui: &Tui, index: usize) {
        let rows =
            vec![fake_row("Text", "text"), fake_row("Reasoning", "reasoning"), fake_row("Tool", "tool")];
        open_select(tui, "Add part", None, rows, move |tui, choice| {
            let msg = self.clone();
            if choice.value == "tool" {
                fake_field(tui, "Tool name", "", move |tui, name| {
                    if name.trim().is_empty() {
                        return toast(tui, Variant::Warning, "Enter a name");
                    }
                    let (name, msg) = (name.to_owned(), msg.clone());
                    fake_field(tui, "Tool output", "", move |tui, text| {
                        let now = fake_now();
                        msg.insert(tui, index, json!({"type":"tool","name":name,"id":format!("call_fake_{now}"),"time":{"created":now,"completed":now},"state":{"status":"completed","input":{},"content":[{"type":"text","text":text}]}}));
                    });
                });
            } else {
                fake_field(tui, &choice.title, "", move |tui, text| {
                    msg.insert(tui, index, json!({"type":choice.value,"text":text}))
                });
            }
        });
    }

    fn insert(&self, tui: &Tui, index: usize, part: Value) {
        let mut data = self.data.clone();
        if let Some(parts) = data["content"].as_array_mut() {
            parts.insert(index, part);
            self.save(tui, data);
        }
    }
}

fn input_rows(input: &Value, path: &str, label: &str, rows: &mut Vec<SelectOption<String>>) {
    match input {
        Value::Object(map) => {
            for (key, value) in map {
                let escaped = key.replace('~', "~0").replace('/', "~1");
                input_rows(value, &format!("{path}/{escaped}"), &format!("{label} · {key}"), rows);
            }
        }
        Value::Array(items) => {
            for (i, value) in items.iter().enumerate() {
                input_rows(value, &format!("{path}/{i}"), &format!("{label}[{i}]"), rows);
            }
        }
        _ => rows.push(fake_row(format!("{label}: {}", preview(&input.to_string())), path)),
    }
}

fn update_field(data: &mut Value, path: &str, text: &str) -> bool {
    let Some(field) = data.pointer_mut(path) else { return false };
    *field = match field {
        Value::Bool(_) => match text.trim().parse::<bool>() {
            Ok(value) => json!(value),
            Err(_) => return false,
        },
        Value::Number(_) => match text.trim().parse::<serde_json::Number>() {
            Ok(value) => Value::Number(value),
            Err(_) => return false,
        },
        Value::String(_) | Value::Null => json!(text),
        _ => return false,
    };
    true
}

// ---- /team ----------------------------------------------------------------

fn team_chat_command(tui: &Tui) {
    let Some(session) = current_session(tui) else {
        toast(tui, Variant::Warning, "Open a chat to use /team");
        return;
    };
    team_chats(tui, session);
}

fn team_messages_text(rows: &[Value]) -> String {
    let mut out = String::new();
    for message in rows {
        let sender = message["senderID"].as_str().or_else(|| message["senderKind"].as_str()).unwrap_or("user");
        let text = message["text"].as_str().unwrap_or("");
        out.push_str(&format!("[{sender}] {text}\n"));
    }
    out
}

fn team_chats(tui: &Tui, sid: SessionID) {
    tui.app.spawn(
        call_json(tui.data.client(), "GET", format!("/api/reallycode/session/{sid}/team-chats"), None),
        bind!(tui, |tui, _, result| {
            if current_session(&tui).as_ref() != Some(&sid) {
                return;
            }
            let value = match result {
                Ok(value) => value,
                Err(error) => return toast(&tui, Variant::Error, error),
            };
            let chats = value["data"].as_array().cloned().unwrap_or_default();
            let mut rows = vec![fake_row("✉ Open Global chat", "global"), fake_row("+ New branch chat…", "new")];
            for chat in &chats {
                let id = chat["id"].as_str().unwrap_or_default().to_owned();
                if id.is_empty() {
                    continue;
                }
                let kind = chat["kind"].as_str().unwrap_or("branch");
                let title = chat["title"].as_str().filter(|title| !title.is_empty()).unwrap_or(kind);
                let check = if chat["enabled"].as_bool().unwrap_or(true) { "✓" } else { "✕" };
                let mute = if chat["muted"].as_bool().unwrap_or(false) { " · muted" } else { "" };
                let mut row = fake_row(format!("{check} {title}{mute}"), format!("chat:{id}"));
                row.description = chat["branchKey"].as_str().map(|key| format!("{kind} · {key}")).or_else(|| Some(kind.to_owned()));
                rows.push(row);
            }
            rows.push(fake_row("Close", "close"));
            let sid = sid.clone();
            open_select(&tui, "Team chat", Some("Global and branch chats · Space/Enter opens · Esc closes".into()), rows, move |tui, choice| {
                match choice.value.as_str() {
                    "close" => tui.dialogs.clear(),
                    "global" => {
                        let sid = sid.clone();
                        tui.app.spawn(
                            call_json(tui.data.client(), "GET", format!("/api/reallycode/session/{sid}/team-chats"), None),
                            bind!(tui, |tui, _, result| {
                                let value = match result {
                                    Ok(value) => value,
                                    Err(error) => return toast(&tui, Variant::Error, error),
                                };
                                let Some(chat) = value["data"].as_array().and_then(|chats| chats.iter().find(|chat| chat["kind"] == "global")).cloned() else {
                                    return toast(&tui, Variant::Error, "No global chat found");
                                };
                                let id = chat["id"].as_str().unwrap_or_default().to_owned();
                                let title = chat["title"].as_str().unwrap_or("Global").to_owned();
                                team_chat_view(&tui, sid.clone(), id, title, chat["enabled"].as_bool().unwrap_or(true), chat["muted"].as_bool().unwrap_or(false));
                            }),
                        );
                    }
                    "new" => {
                        let sid = sid.clone();
                        fake_field(tui, "Branch chat title", "", move |tui, title| {
                            let title = title.trim().to_owned();
                            if title.is_empty() {
                                return;
                            }
                            let body = json!({"kind":"branch","branchKey": title, "title": title});
                            let sid = sid.clone();
                            tui.app.spawn(
                                call_json(tui.data.client(), "POST", format!("/api/reallycode/session/{sid}/team-chats"), Some(body)),
                                bind!(tui, |tui, _, result| match result {
                                    Ok(_) => team_chats(&tui, sid.clone()),
                                    Err(error) => toast(&tui, Variant::Error, error),
                                }),
                            );
                        });
                    }
                    other => {
                        if let Some(id) = other.strip_prefix("chat:") {
                            let chat = chats.iter().find(|chat| chat["id"].as_str() == Some(id)).cloned().unwrap_or(Value::Null);
                            let title = chat["title"].as_str().unwrap_or("Chat").to_owned();
                            team_chat_view(
                                tui,
                                sid.clone(),
                                id.to_owned(),
                                title,
                                chat["enabled"].as_bool().unwrap_or(true),
                                chat["muted"].as_bool().unwrap_or(false),
                            );
                        }
                    }
                }
            });
        }),
    );
}

fn team_chat_view(tui: &Tui, sid: SessionID, chat_id: String, title: String, enabled: bool, muted: bool) {
    {
        let mut guard = team_view_state().lock().unwrap_or_else(|poison| poison.into_inner());
        *guard = Some(TeamViewState {
            sid: sid.clone(),
            chat_id: chat_id.clone(),
            title: title.clone(),
            enabled,
            muted,
        });
    }
    let view_sid = sid.clone();
    let view_chat = chat_id.clone();
    let view_title = title.clone();
    let generation = TEAM_VIEW_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    let client = tui.data.client().clone();
    let req_sid = sid.clone();
    let req_chat = chat_id.clone();
    tui.app.spawn(
        async move {
            let chats = call_json(&client, "GET", format!("/api/reallycode/session/{req_sid}/team-chats"), None).await;
            let messages = call_json(
                &client,
                "GET",
                format!("/api/reallycode/session/{req_sid}/team-chats/{req_chat}/messages?limit=100"),
                None,
            )
            .await;
            (chats, messages)
        },
        bind!(tui, |tui, _, pair| {
            if current_session(&tui).as_ref() != Some(&view_sid) {
                return;
            }
            let (chats_result, messages_result) = pair;
            let chats = chats_result
                .ok()
                .and_then(|value| value["data"].as_array().cloned())
                .unwrap_or_default();
            let value = match messages_result {
                Ok(value) => value,
                Err(error) => return toast(&tui, Variant::Error, error),
            };
            let messages = value["data"].as_array().cloned().unwrap_or_default();
            let mut rows = vec![
                fake_row("✉ Send message…", "send"),
                fake_row(if muted { "Unmute this chat" } else { "Mute this chat" }, "mute"),
                fake_row(if enabled { "Disable this chat" } else { "Enable this chat" }, "toggle"),
                fake_row("↻ Refresh", "refresh"),
                fake_row("← Back to chats", "back"),
            ];
            for message in &messages {
                let sender = message["senderID"].as_str().or_else(|| message["senderKind"].as_str()).unwrap_or("user");
                let text = message["text"].as_str().unwrap_or("");
                let mut row = fake_row(format!("{sender}: {}", preview(text)), "noop");
                row.description = Some(text.to_owned());
                rows.push(row);
            }
            let sid = view_sid.clone();
            let chat = view_chat.clone();
            let title = view_title.clone();
            let dialog_key = format!("team-chat:{chat}");
            let timer_key = dialog_key.clone();
            let timer_sid = sid.clone();
            let timer_chat = chat.clone();
            let timer_title = title.clone();
            let description = if messages.is_empty() { format!("{title} · no messages yet") } else { format!("{title} · {} message(s)", messages.len()) };
            let current_chat_id = chat.clone();
            open_team_select(&tui, dialog_key, sid.clone(), chats, current_chat_id, format!("Team chat · {title}"), Some(description), rows, move |tui, choice| match choice.value.as_str() {
                "send" => {
                    let (sid, chat, title) = (sid.clone(), chat.clone(), title.clone());
                    fake_field(tui, "Team chat message", "", move |tui, text| {
                        let text = text.trim().to_owned();
                        if text.is_empty() {
                            return;
                        }
                        let (sid, chat, title) = (sid.clone(), chat.clone(), title.clone());
                        tui.app.spawn(
                            call_json(tui.data.client(), "POST", format!("/api/reallycode/session/{sid}/team-chats/{chat}/messages"), Some(json!({"text": text, "senderKind": "user"}))),
                            bind!(tui, |tui, _, result| match result {
                                Ok(_) => team_chat_view(&tui, sid.clone(), chat.clone(), title.clone(), true, false),
                                Err(error) => toast(&tui, Variant::Error, error),
                            }),
                        );
                    });
                }
                "mute" | "toggle" => {
                    let (sid, chat, title) = (sid.clone(), chat.clone(), title.clone());
                    let body = if choice.value == "mute" { json!({"muted": !muted}) } else { json!({"enabled": !enabled}) };
                    tui.app.spawn(
                        call_json(tui.data.client(), "PATCH", format!("/api/reallycode/session/{sid}/team-chats/{chat}"), Some(body)),
                        bind!(tui, |tui, _, result| {
                            match result {
                                Ok(_) => team_chat_view(&tui, sid.clone(), chat.clone(), title.clone(), enabled, muted),
                                Err(error) => toast(&tui, Variant::Error, error),
                            }
                        }),
                    );
                }
                "refresh" => team_chat_view(tui, sid.clone(), chat.clone(), title.clone(), enabled, muted),
                "back" => team_chats(tui, sid.clone()),
                "noop" => {}
                _ => {}
            });
            // Lightweight live refresh (poll) while this channel stays open; cancels when the dialog changes.
            tui.app.set_timeout(Duration::from_millis(2500), bind!(tui, |tui, _| {
                if TEAM_VIEW_GEN.load(Ordering::Relaxed) == generation
                    && tui.dialogs.key().as_deref() == Some(timer_key.as_str())
                    && current_session(&tui).as_ref() == Some(&timer_sid)
                {
                    team_chat_view(&tui, timer_sid.clone(), timer_chat.clone(), timer_title.clone(), enabled, muted);
                }
            }));
        }),
    );
}

#[cfg(test)]
mod fake_context_tests {
    use super::*;

    #[test]
    fn editing_second_answer_preserves_thoughts_and_tool_payloads() {
        let mut data = json!({"content":[{"type":"reasoning","text":"A"},{"type":"text","text":"one"},{"type":"tool","state":{"content":[{"type":"file","uri":"x"}]}},{"type":"reasoning","text":"B"},{"type":"text","text":"two","native":{"x":42}}]});
        let mut expected = data.clone();
        expected["content"][4]["text"] = json!("new\nanswer");
        assert!(update_field(&mut data, "/content/4/text", "new\nanswer"));
        assert_eq!(data, expected);
    }

    #[test]
    fn live_edit_targets_first_reasoning_part() {
        let data = json!({"content": [{"type": "text", "text": "answer"}, {"type": "reasoning", "text": "thinking"}]});
        assert_eq!(live_reasoning_target(&data), (0, "thinking".to_owned()));
        assert_eq!(live_reasoning_target(&json!({"content": []})), (0, String::new()));
    }

    #[test]
    fn nested_tool_arguments_keep_their_types() {
        let mut data = json!({"state":{"input":{"a/b~":[false,3,"4"]}}});
        let mut rows = Vec::new();
        input_rows(&data["state"]["input"], "/state/input", "Input", &mut rows);
        assert!(update_field(&mut data, &rows[0].value, "true"));
        assert!(!update_field(&mut data, &rows[1].value, "abc"));
        assert!(update_field(&mut data, &rows[2].value, "42"));
        assert_eq!(data["state"]["input"]["a/b~"], json!([true, 3, "42"]));
    }
}
