//! `/machines`: live dashboard for the multi-machine fleet — PC workers connected to the current server and
//! saved remote server profiles. Refreshes every two seconds while open; every row is clickable.

use opencode_local::servers::{self, ProfileKind};
use opencode_tui_ui::keymap::Slash;
use opencode_tui_ui::select::{self, Select, SelectOption, SelectProps};
use serde_json::Value;

use crate::dialogs::ro_tools::{call_json, open_select, toast};
use crate::prelude::*;

const TITLE: &str = "Workers & PCs";
const REFRESH: Duration = Duration::from_secs(2);

pub fn install(tui: &Rc<Tui>) {
    let command = TuiCommand::new("machines.open", bind!(tui, |tui, _, _| show(&tui)))
        .bind(Bind::Off)
        .title("Workers & PCs")
        .description("PCs running tools for a remote server · devices live in /devices")
        .group("System")
        .palette()
        .slash(Slash::new("machines").aliases(["workers", "fleet"]));
    tui.keymap.install(
        "machines",
        [KeymapLayer::global(vec![command]), KeymapLayer::global(Vec::new()).bindings(["machines.open"])],
    );
}

#[derive(Default)]
struct Snapshot {
    workers: Vec<Value>,
    profiles: Vec<servers::Profile>,
    active_profile: Option<String>,
    error: Option<String>,
    loaded: bool,
}

pub fn show(tui: &Tui) {
    let snapshot = Rc::new(RefCell::new(Snapshot::default()));
    load_profiles(tui, &snapshot);
    let handle: Rc<RefCell<Option<Select<String>>>> = Rc::default();
    let active = Rc::new(Cell::new(true));
    let in_flight = Rc::new(Cell::new(false));
    view(tui, snapshot.clone(), handle.clone(), active.clone(), in_flight.clone());
    fetch(tui, snapshot, handle, active, in_flight);
}

fn load_profiles(tui: &Tui, snapshot: &Rc<RefCell<Snapshot>>) {
    let Some(paths) = tui.paths() else { return };
    match servers::load(&paths) {
        Ok(store) => {
            let active = store
                .profiles
                .iter()
                .find(|profile| store.active.as_deref() == Some(profile.id.as_str()))
                .map(|profile| profile.name.clone());
            let mut snapshot = snapshot.borrow_mut();
            snapshot.profiles = store.profiles;
            snapshot.active_profile = active;
        }
        Err(error) => snapshot.borrow_mut().error = Some(error.to_string()),
    }
}

fn view(
    tui: &Tui,
    snapshot: Rc<RefCell<Snapshot>>,
    handle: Rc<RefCell<Option<Select<String>>>>,
    active: Rc<Cell<bool>>,
    in_flight: Rc<Cell<bool>>,
) {
    let weak = tui.weak();
    let options_snapshot = snapshot.clone();
    let options_active = active.clone();
    let options: select::Options<String> = Rc::new(move |_query: &str| {
        if !options_active.get() {
            return Vec::new();
        }
        rows(&options_snapshot.borrow())
    });
    tui.dialogs.replace(
        move |cx| {
            let weak = weak.clone();
            let snapshot = snapshot.clone();
            let handle = handle.clone();
            let active = active.clone();
            let in_flight = in_flight.clone();
            let mut props = SelectProps::dynamic(TITLE, options.clone());
            props.description = Some(
                "Workers connected to this server and saved remote profiles · click/Enter to act · auto-refresh every 2 s"
                    .into(),
            );
            props.skip_filter = true;
            props.preserve_selection = true;
            let select_snapshot = snapshot.clone();
            let select_handle = handle.clone();
            let select_active = active.clone();
            let select_inflight = in_flight.clone();
            props.on_select = Some(Rc::new(move |option: &SelectOption<String>| {
                let Some(tui) = weak.upgrade() else { return };
                match option.value.as_str() {
                    "refresh" => {
                        select_inflight.set(false);
                        fetch(
                            &tui,
                            select_snapshot.clone(),
                            select_handle.clone(),
                            select_active.clone(),
                            select_inflight.clone(),
                        );
                    }
                    "servers" => {
                        select_active.set(false);
                        tui.dialogs.clear();
                        let _ = tui.keymap.dispatch("server.manage", None);
                    }
                    "connect" => {
                        connect_help(&tui, &select_snapshot.borrow());
                    }
                    value if value.starts_with("worker:") => {
                        let id = value.trim_start_matches("worker:").to_owned();
                        worker_menu(&tui, &select_snapshot.borrow(), &id);
                    }
                    value if value.starts_with("server:") => {
                        let name = value.trim_start_matches("server:").to_owned();
                        server_menu(&tui, &select_snapshot.borrow(), &name);
                    }
                    _ => {}
                }
            }));
            let (view, select_handle) = select::select(cx, props);
            *handle.borrow_mut() = Some(select_handle);
            let active_close = active.clone();
            cx.on_close(Disposer::new(move || {
                active_close.set(false);
            }));
            view
        },
        None,
        DialogOptions::default().key("machines"),
    );
}

fn rows(snapshot: &Snapshot) -> Vec<SelectOption<String>> {
    let mut rows = Vec::new();
    let online = snapshot.workers.iter().filter(|worker| worker["online"] == Value::Bool(true)).count();
    let busy: u64 = snapshot.workers.iter().filter_map(|worker| worker["busy"].as_u64()).sum();
    let offline = snapshot.workers.len().saturating_sub(online);
    let active = snapshot.active_profile.as_deref().unwrap_or("local");
    let mut summary = if snapshot.loaded {
        SelectOption::new(
            format!(
                "◉ {online} online · {busy} call(s) in progress · {offline} offline · {} worker(s) · active profile: {active}",
                snapshot.workers.len()
            ),
            "__summary".to_owned(),
        )
    } else {
        SelectOption::new("◌ Checking workers and remote profiles…", "__summary".to_owned())
    };
    summary.category = Some("Summary".into());
    if let Some(error) = &snapshot.error {
        summary.description = Some(error.clone());
    } else if snapshot.loaded {
        summary.description = Some("Summary and rows refresh automatically every 2 seconds".into());
    }
    rows.push(summary);

    let mut refresh = SelectOption::new("↻ Refresh now", "refresh".to_owned()).category("Actions");
    refresh.description = Some("Query workers and profiles again without waiting for the next cycle".into());
    rows.push(refresh);
    let mut connect = SelectOption::new("＋ Connect a PC as a worker", "connect".to_owned()).category("Actions");
    connect.description = Some("Command ready to copy and run on the other machine".into());
    rows.push(connect);
    let mut servers_row =
        SelectOption::new("🌐 Manage remote servers", "servers".to_owned()).category("Actions");
    servers_row.description = Some("Open /servers: add, pair, edit or switch the active server".into());
    rows.push(servers_row);

    if snapshot.workers.is_empty() {
        let mut empty = SelectOption::new("○ No connected workers", "__empty".to_owned()).category("Workers");
        empty.disabled = true;
        empty.description = Some("Run the “Connect a PC” command on the other machine".into());
        rows.push(empty);
    }
    for worker in &snapshot.workers {
        let id = worker["workerID"].as_str().unwrap_or("worker");
        let label = worker["name"].as_str().filter(|name| !name.is_empty()).unwrap_or(id);
        let online = worker["online"] == Value::Bool(true);
        let busy = worker["busy"].as_u64().unwrap_or(0);
        let slots = worker["availableSlots"].as_u64().unwrap_or(0);
        let concurrency = worker["concurrency"].as_u64().unwrap_or(1).max(1);
        let (glyph, state) = if !online {
            ("○", "offline")
        } else if busy > 0 {
            ("●", "working")
        } else {
            ("◉", "ready")
        };
        let mut option = SelectOption::new(format!("{glyph} {label} · {state}"), format!("worker:{id}"));
        option.category = Some("Workers".into());
        option.search_text = Some(format!(
            "{} {} {}",
            label,
            id,
            worker["roots"]
                .as_array()
                .map(|roots| roots.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "))
                .unwrap_or_default()
        ));
        option.description = Some(format!(
            "{} · {}",
            worker["roots"]
                .as_array()
                .map(|roots| roots.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("  ·  "))
                .unwrap_or_default(),
            worker["tools"]
                .as_array()
                .map(|tools| tools.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
                .unwrap_or_default()
        ));
        option.footer = Some(if online {
            format!("{busy}/{concurrency} busy · {slots} free")
        } else {
            format!("seen {}", ago(worker["lastSeen"].as_f64().unwrap_or(0.0)))
        });
        let mut details = Vec::new();
        let platform = worker["platform"].as_str().unwrap_or("platform ?");
        let version = worker["version"].as_str().map(|version| format!(" · v{version}")).unwrap_or_default();
        details.push(format!("{platform}{version} · ID {id}"));
        let calls = worker["calls"].as_u64().unwrap_or(0);
        let failures = worker["failures"].as_u64().unwrap_or(0);
        let duration = worker["lastDurationMs"].as_f64().map(|ms| format!(" · last {ms:.0} ms")).unwrap_or_default();
        details.push(format!("{calls} call(s) · {failures} failure(s){duration}"));
        if let Some(error) = worker["lastError"].as_str() {
            details.push(format!("Last error: {error}"));
        }
        option.details = details;
        rows.push(option);
    }

    if snapshot.profiles.is_empty() {
        let mut row = SelectOption::new("○ Sin perfiles remotos guardados", "__no_servers".to_owned())
            .category("Remote servers");
        row.disabled = true;
        row.description = Some("Open /servers to add a VPS by SSH, URL or pairing".into());
        rows.push(row);
    }
    for profile in &snapshot.profiles {
        let active = snapshot.active_profile.as_deref() == Some(profile.name.as_str());
        let kind = match profile.kind {
            ProfileKind::Ssh => "SSH",
            ProfileKind::Direct => "URL",
            ProfileKind::SshDevice => "SSH device",
        };
        let mut option = SelectOption::new(
            format!("{} {} · {kind}", if active { "●" } else { "○" }, profile.name),
            format!("server:{}", profile.name),
        );
        option.category = Some("Remote servers".into());
        option.current = active;
        option.description = Some(match &profile.ssh {
            Some(ssh) => format!("{} · remote port {}", ssh.target(), profile.remote_port()),
            None => profile.url.clone(),
        });
        option.footer = Some(if active {
            "active profile".into()
        } else {
            profile.directory.clone().unwrap_or_else(|| "no default directory".into())
        });
        rows.push(option);
    }
    rows
}

fn ago(ms: f64) -> String {
    let now = opencode_util::time::now_ms() as f64;
    let seconds = ((now - ms).max(0.0) / 1000.0).round() as u64;
    if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 3600 {
        format!("{}m ago", seconds / 60)
    } else {
        format!("{}h ago", seconds / 3600)
    }
}

fn fetch(
    tui: &Tui,
    snapshot: Rc<RefCell<Snapshot>>,
    handle: Rc<RefCell<Option<Select<String>>>>,
    active: Rc<Cell<bool>>,
    in_flight: Rc<Cell<bool>>,
) {
    if !active.get() || in_flight.replace(true) {
        return;
    }
    let client = tui.data.client().clone();
    let weak = tui.weak();
    let request_snapshot = snapshot.clone();
    let request_handle = handle.clone();
    let request_active = active.clone();
    let request_inflight = in_flight.clone();
    tui.app.spawn(call_json(&client, "GET", "/api/experimental/worker".to_owned(), None), move |_, result| {
        request_inflight.set(false);
        let Some(tui) = weak.upgrade() else { return };
        if !request_active.get() {
            return;
        }
        {
            let mut snapshot = request_snapshot.borrow_mut();
            match result {
                Ok(value) => {
                    snapshot.workers = value["data"].as_array().cloned().unwrap_or_default();
                    snapshot.error = None;
                }
                Err(error) => snapshot.error = Some(format!("Could not read workers: {error}")),
            }
            snapshot.loaded = true;
        }
        load_profiles(&tui, &request_snapshot);
        if let Some(handle) = request_handle.borrow().as_ref() {
            handle.reload();
        }
        let weak_next = tui.weak();
        let snapshot_next = request_snapshot.clone();
        let handle_next = request_handle.clone();
        let active_next = request_active.clone();
        let inflight_next = request_inflight.clone();
        tui.app.set_timeout(REFRESH, move |_| {
            let Some(tui) = weak_next.upgrade() else { return };
            if active_next.get() {
                fetch(&tui, snapshot_next.clone(), handle_next.clone(), active_next.clone(), inflight_next.clone());
            }
        });
    });
}

fn worker_menu(tui: &Tui, snapshot: &Snapshot, id: &str) {
    let Some(worker) = snapshot.workers.iter().find(|worker| worker["workerID"].as_str() == Some(id)) else {
        return;
    };
    let label = worker["name"].as_str().filter(|name| !name.is_empty()).unwrap_or(id).to_owned();
    let details = worker
        .get("lastError")
        .and_then(Value::as_str)
        .map(|error| format!("Last error: {error}"))
        .unwrap_or_else(|| "No recent errors".into());
    let rows = vec![
        SelectOption::new("← Back to machines", "back".to_owned()).category("Worker"),
        SelectOption::new("📋 Copy worker ID", "copy".to_owned()).category("Worker"),
        SelectOption::new("✂ Disconnect worker", "remove".to_owned())
            .category("Worker")
            .description("Removes it from the registry; if it is still alive it re-registers on its next poll"),
    ];
    let id_owned = id.to_owned();
    let weak = tui.weak();
    open_select(tui, format!("Worker · {label}"), Some(details), rows, move |tui, option| {
        match option.value.as_str() {
            "back" => show(tui),
            "copy" => {
                if tui.app.copy_to_clipboard(&id_owned) {
                    toast(tui, Variant::Info, "ID copied");
                }
            }
            "remove" => {
                let client = tui.data.client().clone();
                let weak_done = weak.clone();
                let label_done = label.clone();
                tui.app.spawn(
                    call_json(&client, "DELETE", format!("/api/experimental/worker/{}", id_owned), None),
                    move |_, result| {
                        let Some(tui) = weak_done.upgrade() else { return };
                        match result {
                            Ok(_) => {
                                toast(&tui, Variant::Warning, format!("Worker {label_done} disconnected"));
                                show(&tui);
                            }
                            Err(error) => toast(&tui, Variant::Error, format!("Could not disconnect: {error}")),
                        }
                    },
                );
            }
            _ => {}
        }
    });
}

fn server_menu(tui: &Tui, snapshot: &Snapshot, name: &str) {
    let Some(profile) = snapshot.profiles.iter().find(|profile| profile.name == name) else {
        return;
    };
    let kind = match profile.kind {
        ProfileKind::Ssh => format!(
            "SSH · {} · remote port {}",
            profile.ssh.as_ref().map(|ssh| ssh.target()).unwrap_or_default(),
            profile.remote_port()
        ),
        ProfileKind::Direct => format!("URL · {}", profile.url),
        ProfileKind::SshDevice => format!(
            "SSH device · {} · nothing to install",
            profile
                .ssh
                .as_ref()
                .map(|ssh| match ssh.user.as_deref() {
                    Some(user) if !user.is_empty() => format!("{user}@{}", ssh.host),
                    _ => ssh.host.clone(),
                })
                .unwrap_or_default()
        ),
    };
    let detail = format!(
        "{kind}\nMode: {}\nDirectory: {}\nStorage: {}",
        if snapshot.active_profile.as_deref() == Some(profile.name.as_str()) { "active profile" } else { "saved" },
        profile.directory.as_deref().unwrap_or("(server default)"),
        profile.storage_key
    );
    let rows = vec![
        SelectOption::new("← Back to machines", "back".to_owned()).category("Server"),
        SelectOption::new("🌐 Open server manager", "servers".to_owned()).category("Server"),
        SelectOption::new("📋 Copy server URL", "copy".to_owned()).category("Server"),
        SelectOption::new("🔗 Worker command for this profile", "worker".to_owned())
            .category("Server")
            .description("Copy the command to run on another machine targeting this server"),
    ];
    let name_owned = name.to_owned();
    let url = profile.url.clone();
    open_select(tui, format!("Server · {name}"), Some(detail), rows, move |tui, option| {
        match option.value.as_str() {
            "back" => show(tui),
            "servers" => {
                tui.dialogs.clear();
                let _ = tui.keymap.dispatch("server.manage", None);
            }
            "copy" => {
                if tui.app.copy_to_clipboard(&url) {
                    toast(tui, Variant::Info, "URL copied");
                }
            }
            "worker" => copy_worker_command(tui, &name_owned),
            _ => {}
        }
    });
}

fn connect_help(tui: &Tui, snapshot: &Snapshot) {
    let mut rows = vec![SelectOption::new("← Back to machines", "back".to_owned()).category("Connect")];
    if snapshot.profiles.is_empty() {
        let mut row =
            SelectOption::new("First save a server in /servers", "servers".to_owned()).category("Connect");
        row.description = Some("Then come back here to copy the worker command targeting that profile".into());
        rows.push(row);
    }
    for profile in &snapshot.profiles {
        let mut row = SelectOption::new(
            format!("📋 Copy command for profile {}", profile.name),
            format!("profile:{}", profile.name),
        )
        .category("Connect");
        row.description =
            Some("Run `opencode worker` on the remote PC; replace the example paths with real ones".into());
        rows.push(row);
    }
    let current = snapshot.active_profile.clone().unwrap_or_else(|| tui.data.client().base_url().to_string());
    let mut direct = SelectOption::new("📋 Copy command for the current server", format!("profile:{current}"))
        .category("Connect");
    direct.description =
        Some(format!("Use {} as target (add OPENCODE_SERVER_PASSWORD if the server requires a password)", current));
    rows.push(direct);
    open_select(
        tui,
        "Connect a PC as a worker",
        Some(
            "1) Copy the command onto the PC that has the project.\n2) Adjust --root to the local folder and --remote-root to the folder the server uses.\n3) The worker registers itself and appears here in ~2 s.".into(),
        ),
        rows,
        move |tui, option| match option.value.as_str() {
            "back" => show(tui),
            "servers" => {
                tui.dialogs.clear();
                let _ = tui.keymap.dispatch("server.manage", None);
            }
            value => {
                if let Some(profile) = value.strip_prefix("profile:") {
                    copy_worker_command(tui, profile);
                }
            }
        },
    );
}

fn copy_worker_command(tui: &Tui, server: &str) {
    let command = format!(
        "opencode worker --server \"{server}\" --root \"C:\\path\\to\\project\" --remote-root \"/remote/path\" --concurrency 2"
    );
    if tui.app.copy_to_clipboard(&command) {
        toast(tui, Variant::Info, format!("Command copied for {server}"));
    } else {
        toast(tui, Variant::Warning, command);
    }
}
