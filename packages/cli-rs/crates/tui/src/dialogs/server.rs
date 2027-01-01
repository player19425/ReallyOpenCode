//! `/servers`: native remote-server profile management and seamless profile switching.
//!
//! The TUI owns a single client and store per process, so switching profiles persists the active profile, writes a
//! pending switch request under `<state>/tui-server-switch.json`, and quits; the CLI relaunches with the selected
//! profile. Adding, pairing and syncing run the CLI as a subprocess so secrets only travel over stdin.

use std::path::PathBuf;
use std::process::Stdio;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use opencode_api::client::{Auth, Client};
use opencode_api::transport::Reqwest;
use opencode_local::paths::Paths;
use opencode_local::servers::{self, Profile, ProfileKind, SshConfig};
use opencode_service::tunnel;
use opencode_tui_ui::dialog::{
    DIALOG_INSET, DialogCx, FooterAction, FooterProps, HeaderProps, footer, header, layout, layout_view,
};
use opencode_tui_ui::keymap::Slash;
use opencode_tui_ui::motion::Spinner;
use opencode_tui_ui::prompt::{PromptProps, prompt};
use opencode_tui_ui::select::{ActionRun, Detail, FooterHint, Group, Select, SelectAction, truncate};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use super::session_list::dialog_theme;
use crate::prelude::*;

pub const KEY: &str = "servers";
pub const SWITCH_FILE: &str = "tui-server-switch.json";
const WIZARD_KEY: &str = "server.wizard";
const SYNC_KEY: &str = "server.sync";
const MESSAGE_KEY: &str = "server.message";
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A profile switch requested by the TUI dialog for the CLI to apply by relaunching the TUI.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchRequest {
    /// The remote profile name, or `null` to switch back to this machine's local service.
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

pub fn switch_file(paths: &Paths) -> PathBuf {
    paths.state.join(SWITCH_FILE)
}

/// Writes the pending switch request atomically under the state directory.
pub fn write_switch_request(paths: &Paths, request: &SwitchRequest) -> Result<(), String> {
    let text = serde_json::to_string_pretty(request).map_err(|error| error.to_string())? + "\n";
    opencode_local::storage::write_text_atomic(&switch_file(paths), &text).map_err(|error| error.to_string())
}

/// Reads the pending switch request without removing it. `Ok(None)` when none exists.
pub fn read_switch_request(paths: &Paths) -> Result<Option<SwitchRequest>, String> {
    let text = match std::fs::read_to_string(switch_file(paths)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    serde_json::from_str(&text).map(Some).map_err(|error| error.to_string())
}

/// Removes and returns the pending switch request; an unreadable request is removed and ignored.
pub fn take_switch_request(paths: &Paths) -> Option<SwitchRequest> {
    let file = switch_file(paths);
    let request = read_switch_request(paths).ok().flatten();
    let _ = std::fs::remove_file(&file);
    request
}

pub fn install(tui: &Rc<Tui>) {
    let command = TuiCommand::new("server.manage", bind!(tui, |tui, _, _| show(&tui)))
        .bind(Bind::Off)
        .title("Devices & servers")
        .description("Switch between this PC and remote devices, or manage connections")
        .group("System")
        .palette()
        .slash(Slash::new("servers").aliases(["remote", "devices", "device"]));
    tui.keymap.install(
        "server-manage",
        [KeymapLayer::global(vec![command]), KeymapLayer::global(Vec::new()).bindings(["server.manage"])],
    );
}

pub fn show(tui: &Tui) {
    let servers = Rc::new(Servers {
        tui: tui.weak(),
        select: RefCell::new(None),
        state: RefCell::new(State::default()),
        active: Cell::new(true),
        refresh_scheduled: Cell::new(false),
    });
    servers.reload();
    servers.open();
    servers.schedule_refresh();
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RowValue {
    Local,
    Profile(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ProbeState {
    Checking,
    Online { version: String, latency_ms: u64 },
    Offline(String),
}

#[derive(Default)]
struct State {
    profiles: Vec<Profile>,
    /// Active profile name; `None` means this machine's local service.
    active: Option<String>,
    load_error: Option<String>,
    probes: HashMap<String, ProbeState>,
    probe_tokens: HashMap<String, u64>,
    next_token: u64,
    armed_remove: Option<String>,
}

struct Servers {
    tui: Weak<Tui>,
    select: RefCell<Option<Select<RowValue>>>,
    state: RefCell<State>,
    active: Cell<bool>,
    refresh_scheduled: Cell<bool>,
}

impl Servers {
    fn active_value(&self) -> RowValue {
        match &self.state.borrow().active {
            Some(name) => RowValue::Profile(name.clone()),
            None => RowValue::Local,
        }
    }

    fn open(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let owner = self.clone();
        let current = self.active_value();
        tui.dialogs.replace(
            move |cx| owner.view(cx, current.clone()),
            None,
            DialogOptions::new(DialogSize::Large).key(KEY),
        );
    }

    fn view(self: &Rc<Self>, cx: &Rc<DialogCx>, current: RowValue) -> View {
        let weak = Rc::downgrade(self);
        let options: select::Options<RowValue> = Rc::new(bind!(weak, |servers, _| servers.options()));
        let mut props = SelectProps::dynamic("Devices", options);
        props.description = Some("Switch this TUI between this PC and remote devices · a adds · p pairs · t tests".into());
        props.render_filter = false;
        props.preserve_selection = true;
        props.current = Some(current);
        props.on_select =
            Some(Rc::new(bind!(weak, |servers, option: &SelectOption<RowValue>| servers.choose(&option.value))));
        props.on_move = Some(Rc::new(bind!(weak, |servers, _option: &SelectOption<RowValue>| servers.moved())));
        props.actions = self.actions(&weak);
        props.footer_hints =
            vec![FooterHint { title: "switch".into(), label: "enter".into(), group: Some(Group::Primary) }];
        let (view, handle) = select::select(cx, props);
        *self.select.borrow_mut() = Some(handle);
        let weak_owner = weak.clone();
        cx.on_dismiss(move || {
            if let Some(servers) = weak_owner.upgrade() {
                servers.active.set(false);
                servers.select.borrow_mut().take();
            }
        });
        view
    }

    /// Refreshes profile reachability every 8 seconds while the hub is open, without flickering rows to
    /// `connecting…`; latency and version update in place.
    fn schedule_refresh(self: &Rc<Self>) {
        if !self.active.get() || self.refresh_scheduled.replace(true) {
            return;
        }
        let Some(tui) = self.tui.upgrade() else { return };
        let weak = Rc::downgrade(self);
        tui.app.set_timeout(Duration::from_secs(8), move |_| {
            let Some(servers) = weak.upgrade() else { return };
            servers.refresh_scheduled.set(false);
            if !servers.active.get() {
                return;
            }
            let Some(tui) = servers.tui.upgrade() else { return };
            if tui.dialogs.key().as_deref() != Some(KEY) {
                servers.active.set(false);
                return;
            }
            let Some(paths) = tui.paths() else { return };
            let profiles = servers.state.borrow().profiles.clone();
            for profile in profiles {
                // SSH device status is checked on open or with `t`; avoid opening a fresh SSH session just to poll.
                if profile.kind == ProfileKind::SshDevice {
                    continue;
                }
                servers.probe_profile(paths.clone(), profile, false);
            }
            servers.schedule_refresh();
        });
    }

    fn actions(&self, weak: &Weak<Self>) -> Vec<SelectAction<RowValue>> {
        let dialog_action = |command: &str, title: &str, key: &str, run: Rc<dyn Fn()>| {
            let command = command.to_owned();
            let title = title.to_owned();
            SelectAction {
                command: command.clone(),
                title: {
                    let title = title.clone();
                    Rc::new(move |_| title.clone())
                },
                bind: Some(key.to_owned()),
                run: ActionRun::Dialog(run),
                ..SelectAction::new(command, title, |_: &SelectOption<RowValue>| {})
            }
        };
        let add =
            dialog_action("dialog.server.add", "add", "a", Rc::new(bind!(weak.clone(), |servers| servers.open_add())));
        let pair = dialog_action(
            "dialog.server.pair",
            "pair",
            "p",
            Rc::new(bind!(weak.clone(), |servers| servers.open_pair())),
        );
        let test =
            dialog_action("dialog.server.test", "test", "t", Rc::new(bind!(weak.clone(), |servers| servers.test())));
        let local_or_none = |option: Option<&SelectOption<RowValue>>| {
            !matches!(option.map(|option| &option.value), Some(RowValue::Profile(_)))
        };
        let edit = SelectAction {
            command: "dialog.server.edit".into(),
            title: Rc::new(|_| "edit".into()),
            bind: Some("e".into()),
            disabled: Some(Rc::new(local_or_none)),
            ..SelectAction::new(
                "dialog.server.edit",
                "edit",
                bind!(weak.clone(), |servers, option: &SelectOption<RowValue>| { servers.edit_row(&option.value) }),
            )
        };
        let armed_weak = weak.clone();
        let remove = SelectAction {
            command: "dialog.server.remove".into(),
            title: Rc::new(move |option: Option<&SelectOption<RowValue>>| {
                let armed = armed_weak.upgrade().is_some_and(|servers| {
                    matches!(
                        (option.map(|option| &option.value), &servers.state.borrow().armed_remove),
                        (Some(RowValue::Profile(name)), Some(armed)) if name == armed
                    )
                });
                if armed { "confirm remove".into() } else { "remove".into() }
            }),
            bind: Some("d".into()),
            disabled: Some(Rc::new(local_or_none)),
            ..SelectAction::new(
                "dialog.server.remove",
                "remove",
                bind!(weak.clone(), |servers, option: &SelectOption<RowValue>| { servers.remove_row(&option.value) }),
            )
        };
        let sync = SelectAction {
            command: "dialog.server.sync".into(),
            title: Rc::new(|_| "sync config".into()),
            bind: Some("s".into()),
            ..SelectAction::new(
                "dialog.server.sync",
                "sync config",
                bind!(weak.clone(), |servers, option: &SelectOption<RowValue>| { servers.sync(&option.value) }),
            )
        };
        let disconnect = SelectAction {
            command: "dialog.server.disconnect".into(),
            title: Rc::new(|_| "disconnect tunnel".into()),
            bind: Some("x".into()),
            disabled: Some(Rc::new({
                let weak = weak.clone();
                move |option: Option<&SelectOption<RowValue>>| {
                    let Some(RowValue::Profile(name)) = option.map(|option| &option.value) else { return true };
                    weak.upgrade().is_none_or(|servers| {
                        servers
                            .state
                            .borrow()
                            .profiles
                            .iter()
                            .find(|profile| profile.name == *name)
                            .is_none_or(|profile| profile.kind != ProfileKind::Ssh)
                    })
                }
            })),
            ..SelectAction::new(
                "dialog.server.disconnect",
                "disconnect tunnel",
                bind!(weak.clone(), |servers, option: &SelectOption<RowValue>| { servers.disconnect(&option.value) }),
            )
        };
        vec![add, pair, edit, remove, test, sync, disconnect]
    }

    fn refresh(&self) {
        let select = self.select.borrow().clone();
        if let Some(select) = select {
            select.reload();
            select.refresh_footer();
        }
    }

    fn reload(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let Some(paths) = tui.paths() else {
            let mut state = self.state.borrow_mut();
            state.profiles.clear();
            state.active = None;
            state.probes.clear();
            state.probe_tokens.clear();
            state.armed_remove = None;
            state.load_error = Some("State directory is unavailable".into());
            drop(state);
            self.refresh();
            return;
        };
        let loaded = servers::load(&paths);
        let profiles = match loaded {
            Ok(store) => {
                let active = active_name(&store);
                let mut state = self.state.borrow_mut();
                state.profiles = store.profiles.clone();
                state.active = active;
                state.load_error = None;
                state.armed_remove = None;
                state.probes.clear();
                state.probe_tokens.clear();
                let names: Vec<String> = state.profiles.iter().map(|profile| profile.name.clone()).collect();
                for name in names {
                    state.probes.insert(name, ProbeState::Checking);
                }
                store.profiles
            }
            Err(error) => {
                let mut state = self.state.borrow_mut();
                state.profiles.clear();
                state.active = None;
                state.probes.clear();
                state.probe_tokens.clear();
                state.armed_remove = None;
                state.load_error = Some(error.to_string());
                Vec::new()
            }
        };
        for profile in profiles {
            self.probe_profile(paths.clone(), profile, true);
        }
        self.refresh();
    }

    fn test(self: &Rc<Self>) {
        self.reload();
    }

    fn probe_profile(self: &Rc<Self>, paths: Paths, profile: Profile, reset: bool) {
        let name = profile.name.clone();
        let token = {
            let mut state = self.state.borrow_mut();
            state.next_token = state.next_token.wrapping_add(1);
            let token = state.next_token;
            state.probe_tokens.insert(name.clone(), token);
            if reset || !state.probes.contains_key(&name) {
                state.probes.insert(name.clone(), ProbeState::Checking);
            }
            token
        };
        let Some(tui) = self.tui.upgrade() else { return };
        let weak = Rc::downgrade(self);
        tui.app.spawn(async move { probe_profile(paths, profile).await }, move |_, result| {
            let Some(servers) = weak.upgrade() else { return };
            {
                let state = servers.state.borrow();
                if state.probe_tokens.get(&name).copied() != Some(token) {
                    return;
                }
            }
            let Some(tui) = servers.tui.upgrade() else { return };
            if tui.dialogs.key().as_deref() != Some(KEY) {
                return;
            }
            servers.state.borrow_mut().probes.insert(name, result);
            servers.refresh();
        });
    }

    fn options(&self) -> Vec<SelectOption<RowValue>> {
        let Some(tui) = self.tui.upgrade() else { return Vec::new() };
        let theme = dialog_theme(&tui);
        let state = self.state.borrow();
        let local_active = state.active.is_none();
        let mut options = Vec::with_capacity(state.profiles.len() + 1);
        let mut local = SelectOption::new("This PC (local)", RowValue::Local)
            .description("Chats and tools run on this computer")
            .search_text("local this pc this machine background service");
        local.current = local_active;
        local.footer = Some(if local_active { "Active · this PC".into() } else { "this PC".into() });
        local.footer_color = Some(if local_active { theme.text.feedback.success.base } else { theme.text.muted });
        local.detail = Some(Detail::Text(local_detail(&state)));
        options.push(local);
        for profile in &state.profiles {
            let active = state.active.as_deref() == Some(profile.name.as_str());
            let probe = state.probes.get(&profile.name).cloned().unwrap_or(ProbeState::Checking);
            let armed = state.armed_remove.as_deref() == Some(profile.name.as_str());
            let mut option = SelectOption::new(profile.name.clone(), RowValue::Profile(profile.name.clone()));
            option.current = active;
            option.search_text = Some(format!(
                "{} {} {}",
                profile.name,
                profile_target(profile),
                profile.directory.as_deref().unwrap_or_default()
            ));
            option.description = Some(profile_description(profile));
            option.footer = Some(if armed { "confirm remove".into() } else { status_footer(active, &probe) });
            option.footer_color =
                Some(if armed { theme.text.feedback.error.base } else { probe_color(&theme, &probe) });
            option.detail = Some(Detail::Text(profile_detail(profile, active, &probe, armed)));
            if armed {
                option.title = format!("Press d again to remove {}", profile.name);
                option.description = Some("This removes the saved profile and its stored credential".into());
                option.bg = Some(theme.background.action.destructive.focused);
                option.fg = Some(theme.text.action.destructive.focused);
            }
            options.push(option);
        }
        options
    }

    fn moved(self: &Rc<Self>) {
        let cleared = self.state.borrow_mut().armed_remove.take().is_some();
        if !cleared {
            return;
        }
        let Some(tui) = self.tui.upgrade() else { return };
        let weak = Rc::downgrade(self);
        tui.app.defer(move |_| {
            if let Some(servers) = weak.upgrade() {
                servers.refresh();
            }
        });
    }

    fn choose(self: &Rc<Self>, value: &RowValue) {
        let Some(tui) = self.tui.upgrade() else { return };
        let Some(paths) = tui.paths() else {
            tui.toasts.error("State directory is unavailable");
            return;
        };
        let session = match &*tui.route() {
            Route::Session { id } => Some(id.0.clone()),
            _ => None,
        };
        let directory = Some(crate::features::location::active(&tui).directory).filter(|value| !value.is_empty());
        let request = match value {
            RowValue::Local => {
                if let Err(error) = servers::set_active(&paths, None) {
                    tui.toasts.error(format!("Failed to switch server: {error}"));
                    return;
                }
                SwitchRequest { profile: None, directory, session }
            }
            RowValue::Profile(name) => {
                let profile = match servers::get(&paths, name) {
                    Ok(Some(profile)) => profile,
                    Ok(None) => {
                        tui.toasts.error(format!("Server profile not found: {name}"));
                        self.reload();
                        return;
                    }
                    Err(error) => {
                        tui.toasts.error(format!("Failed to read server profiles: {error}"));
                        return;
                    }
                };
                if let Err(error) = servers::set_active(&paths, Some(&profile.name)) {
                    tui.toasts.error(format!("Failed to switch server: {error}"));
                    return;
                }
                let directory = profile.directory.clone().or(directory);
                SwitchRequest { profile: Some(profile.name), directory, session }
            }
        };
        if let Err(error) = write_switch_request(&paths, &request) {
            tui.toasts.error(format!("Failed to request a server switch: {error}"));
            return;
        }
        tui.app.quit();
    }

    fn remove_row(self: &Rc<Self>, value: &RowValue) {
        let Some(tui) = self.tui.upgrade() else { return };
        let RowValue::Profile(name) = value else { return };
        let Some(paths) = tui.paths() else {
            tui.toasts.error("State directory is unavailable");
            return;
        };
        let armed = self.state.borrow_mut().armed_remove.clone();
        if armed.as_deref() != Some(name.as_str()) {
            self.state.borrow_mut().armed_remove = Some(name.clone());
            self.refresh();
            return;
        }
        self.state.borrow_mut().armed_remove = None;
        let profile = match servers::get(&paths, name) {
            Ok(profile) => profile,
            Err(error) => {
                tui.toasts.error(format!("Failed to read server profiles: {error}"));
                self.refresh();
                return;
            }
        };
        match servers::remove(&paths, name) {
            Ok(Some(removed)) => {
                if let Some(profile) = &profile
                    && profile.kind == ProfileKind::Ssh
                {
                    let _ = tunnel::stop_tunnel(&paths, profile);
                }
                tui.toasts
                    .show(ToastOptions::new(Variant::Success, format!("Removed server profile \"{}\"", removed.name)));
                self.reload();
            }
            Ok(None) => {
                tui.toasts.error(format!("Server profile not found: {name}"));
                self.reload();
            }
            Err(error) => {
                tui.toasts.error(format!("Failed to remove server profile: {error}"));
                self.refresh();
            }
        }
    }

    fn edit_row(self: &Rc<Self>, value: &RowValue) {
        let Some(tui) = self.tui.upgrade() else { return };
        let RowValue::Profile(name) = value else { return };
        let Some(paths) = tui.paths() else {
            tui.toasts.error("State directory is unavailable");
            return;
        };
        let profile = match servers::get(&paths, name) {
            Ok(Some(profile)) => profile,
            Ok(None) => {
                tui.toasts.error(format!("Server profile not found: {name}"));
                self.reload();
                return;
            }
            Err(error) => {
                tui.toasts.error(format!("Failed to read server profiles: {error}"));
                return;
            }
        };
        open_edit(&tui, profile);
    }

    fn sync(self: &Rc<Self>, value: &RowValue) {
        let Some(tui) = self.tui.upgrade() else { return };
        let RowValue::Profile(name) = value else {
            tui.toasts.show(ToastOptions::new(
                Variant::Warning,
                "Sync config requires an SSH server profile; local has no SSH configuration".to_owned(),
            ));
            return;
        };
        let Some(paths) = tui.paths() else {
            tui.toasts.error("State directory is unavailable");
            return;
        };
        let profile = match servers::get(&paths, name) {
            Ok(Some(profile)) => profile,
            Ok(None) => {
                tui.toasts.error(format!("Server profile not found: {name}"));
                self.reload();
                return;
            }
            Err(error) => {
                tui.toasts.error(format!("Failed to read server profiles: {error}"));
                return;
            }
        };
        if profile.ssh.is_none() {
            tui.toasts.show(ToastOptions::new(
                Variant::Warning,
                format!(
                    "Server profile \"{}\" has no SSH configuration; sync config requires an SSH profile",
                    profile.name
                ),
            ));
            return;
        }
        show_sync_menu(&tui, profile);
    }

    fn disconnect(self: &Rc<Self>, value: &RowValue) {
        let Some(tui) = self.tui.upgrade() else { return };
        let RowValue::Profile(name) = value else { return };
        let Some(paths) = tui.paths() else {
            tui.toasts.error("State directory is unavailable");
            return;
        };
        let profile = match servers::get(&paths, name) {
            Ok(Some(profile)) => profile,
            Ok(None) => {
                tui.toasts.error(format!("Server profile not found: {name}"));
                self.reload();
                return;
            }
            Err(error) => {
                tui.toasts.error(format!("Failed to read server profiles: {error}"));
                return;
            }
        };
        if profile.kind != ProfileKind::Ssh {
            tui.toasts.show(ToastOptions::new(
                Variant::Warning,
                format!("Server profile \"{}\" has no SSH tunnel", profile.name),
            ));
            return;
        }
        let weak = Rc::downgrade(self);
        let toasts = tui.weak();
        let name_for_result = profile.name.clone();
        let paths_for_result = paths.clone();
        let profile_for_result = profile.clone();
        tui.app.spawn(
            async move {
                let paths = paths.clone();
                let profile = profile.clone();
                match tokio::task::spawn_blocking(move || tunnel::stop_tunnel(&paths, &profile)).await {
                    Ok(result) => result.map_err(|error| error.to_string()),
                    Err(error) => Err(error.to_string()),
                }
            },
            move |_, result| {
                let Some(tui) = toasts.upgrade() else { return };
                match result {
                    Ok(stopped) => {
                        let message = if stopped {
                            format!("Disconnected tunnel for \"{name_for_result}\"")
                        } else {
                            format!("No tunnel was running for \"{name_for_result}\"")
                        };
                        tui.toasts.show(ToastOptions::new(Variant::Success, message));
                        if let Some(servers) = weak.upgrade() {
                            servers.probe_profile(paths_for_result, profile_for_result, true);
                            servers.refresh();
                        }
                    }
                    Err(error) => tui.toasts.error(format!("Failed to stop tunnel: {error}")),
                }
            },
        );
    }

    fn open_add(self: &Rc<Self>) {
        let wizard = Rc::new(Wizard::new(self.tui.clone(), WizardData::default()));
        wizard.show_mode_select();
    }

    fn open_pair(self: &Rc<Self>) {
        let data = WizardData { mode: AddMode::Pair, ..WizardData::default() };
        let wizard = Rc::new(Wizard::new(self.tui.clone(), data));
        let step = steps_for(AddMode::Pair)[0];
        wizard.show_step(step);
    }
}

fn active_name(store: &servers::Store) -> Option<String> {
    let value = store.active.as_deref()?;
    if value == "local" {
        return None;
    }
    store
        .profiles
        .iter()
        .find(|profile| profile.id == value || profile.name == value)
        .map(|profile| profile.name.clone())
}

fn profile_target(profile: &Profile) -> String {
    match profile.kind {
        ProfileKind::Ssh | ProfileKind::SshDevice => {
            profile.ssh.as_ref().map(ssh_spec).filter(|spec| !spec.is_empty()).unwrap_or_else(|| profile.url.clone())
        }
        ProfileKind::Direct => profile.url.clone(),
    }
}

fn ssh_spec(ssh: &SshConfig) -> String {
    let host =
        if ssh.host.contains(':') && !ssh.host.starts_with('[') { format!("[{}]", ssh.host) } else { ssh.host.clone() };
    let mut spec = match &ssh.user {
        Some(user) if !user.is_empty() => format!("{user}@{host}"),
        _ => host,
    };
    if let Some(port) = ssh.port {
        spec.push_str(&format!(":{port}"));
    }
    spec
}

fn profile_description(profile: &Profile) -> String {
    let badge = match profile.kind {
        ProfileKind::Ssh => "SSH tunnel",
        ProfileKind::Direct => "URL",
        ProfileKind::SshDevice => "SSH device · nothing to install",
    };
    let mut text = format!("{badge} · {}", profile_target(profile));
    if let Some(directory) = profile.directory.as_deref().filter(|value| !value.is_empty()) {
        text.push_str(&format!(" · {directory}"));
    }
    text
}

fn status_footer(active: bool, probe: &ProbeState) -> String {
    let status = match probe {
        ProbeState::Checking => "connecting…".to_owned(),
        ProbeState::Online { version, latency_ms } => {
            format!("online {} · {version}", format_latency(*latency_ms))
        }
        ProbeState::Offline(error) => format!("offline: {}", truncate(error, 38)),
    };
    if active { format!("Active · {status}") } else { status }
}

fn probe_color(theme: &Theme, probe: &ProbeState) -> Color {
    match probe {
        ProbeState::Checking => theme.text.muted,
        ProbeState::Online { .. } => theme.text.feedback.success.base,
        ProbeState::Offline(_) => theme.text.feedback.error.base,
    }
}

fn format_latency(ms: u64) -> String {
    if ms < 1000 { format!("{ms} ms") } else { format!("{:.1} s", ms as f64 / 1000.0) }
}

fn last_known(profile: &Profile) -> Option<String> {
    let info = profile.last_info.as_ref()?.as_object()?;
    let version = info.get("version")?.as_str()?;
    let pid = info.get("pid").and_then(Value::as_u64);
    Some(match pid {
        Some(pid) => format!("version {version} (pid {pid})"),
        None => format!("version {version}"),
    })
}

fn profile_detail(profile: &Profile, active: bool, probe: &ProbeState, armed: bool) -> String {
    let mut lines = vec![
        format!("Name: {}", profile.name),
        format!(
            "Kind: {}",
            match profile.kind {
                ProfileKind::Ssh => "SSH tunnel to an OpenCode server",
                ProfileKind::Direct => "Direct URL",
                ProfileKind::SshDevice => "SSH device (persistent session, no agent required)",
            }
        ),
        format!("Target: {}", profile_target(profile)),
    ];
    if !profile.url.is_empty() {
        lines.push(format!("URL: {}", profile.url));
    }
    if let Some(directory) = profile.directory.as_deref().filter(|value| !value.is_empty()) {
        lines.push(format!("Directory: {directory}"));
    }
    if !profile.storage_key.is_empty() {
        lines.push(format!("Storage key: {}", profile.storage_key));
    }
    if profile.kind == ProfileKind::Ssh {
        lines.push(format!("Remote port: {}", profile.remote_port()));
    }
    let status = match probe {
        ProbeState::Checking => "connecting…".to_owned(),
        ProbeState::Online { version, latency_ms } => {
            format!("online, version {version} ({} round trip)", format_latency(*latency_ms))
        }
        ProbeState::Offline(error) => format!("offline: {error}"),
    };
    lines.push(format!("Status: {}{status}", if active { "active, " } else { "" }));
    if let Some(known) = last_known(profile) {
        lines.push(format!("Last known: {known}"));
    }
    match profile.kind {
        ProfileKind::Ssh => {
            lines.push("SSH tunnel: ensured when switching; press x to stop a running tunnel".to_owned())
        }
        ProfileKind::SshDevice => lines.push(
            "Uses one persistent SSH session with python3 on the host; tools run there with nothing installed. Enter switches to it."
                .to_owned(),
        ),
        ProfileKind::Direct => {}
    }
    if armed {
        lines.push("Press d again to remove this profile and its stored credential".to_owned());
    }
    lines.join("\n")
}

fn local_detail(state: &State) -> String {
    let mut lines = vec![
        "Chats and tools run on this computer.".to_owned(),
        "Enter switches to a selected device; the choice is saved as the active profile.".to_owned(),
    ];
    if let Some(error) = &state.load_error {
        lines.push(format!("Could not read saved server profiles: {error}"));
    } else if state.profiles.is_empty() {
        lines.push("No saved devices yet. Press a to add a server or an SSH device, or p to pair with a server.".to_owned());
    }
    lines.join("\n")
}

async fn probe_profile(paths: Paths, profile: Profile) -> ProbeState {
    let started = std::time::Instant::now();
    if profile.kind == ProfileKind::SshDevice {
        let Some(ssh) = profile.ssh.clone() else {
            return ProbeState::Offline("SSH device has no target".into());
        };
        let result = tokio::task::spawn_blocking(move || {
            let mut args = vec![
                "-T".to_owned(),
                "-o".to_owned(),
                "BatchMode=yes".to_owned(),
                "-o".to_owned(),
                "ConnectTimeout=5".to_owned(),
            ];
            if let Some(key) = ssh.key.as_ref().filter(|key| !key.is_empty()) {
                args.push("-i".to_owned());
                args.push(key.clone());
            }
            if let Some(port) = ssh.port {
                args.push("-p".to_owned());
                args.push(port.to_string());
            }
            args.push(ssh.target());
            args.push("true".to_owned());
            std::process::Command::new("ssh")
                .args(&args)
                .stdin(Stdio::null())
                .output()
        })
        .await;
        return match result {
            Ok(Ok(output)) if output.status.success() => ProbeState::Online {
                version: "SSH device".into(),
                latency_ms: started.elapsed().as_millis() as u64,
            },
            Ok(Ok(output)) => {
                let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                ProbeState::Offline(if detail.is_empty() { "SSH failed".into() } else { detail })
            }
            Ok(Err(error)) => ProbeState::Offline(format!("ssh failed: {error}")),
            Err(error) => ProbeState::Offline(format!("ssh failed: {error}")),
        };
    }
    let url = if profile.kind == ProfileKind::Ssh {
        let paths_tunnel = paths.clone();
        let profile_tunnel = profile.clone();
        let running = tokio::task::spawn_blocking(move || tunnel::running_tunnel(&paths_tunnel, &profile_tunnel))
            .await
            .ok()
            .flatten();
        let Some(state) = running else {
            return ProbeState::Offline("tunnel stopped".into());
        };
        match local_url(&profile.url, state.local_port) {
            Some(url) => url,
            None => return ProbeState::Offline("invalid server URL".into()),
        }
    } else {
        profile.url.clone()
    };
    let secret =
        servers::secret(&paths, &profile.id).ok().flatten().and_then(|secret| secret.value().map(str::to_owned));
    let mut client = match Client::with_transport(&url, Arc::new(Reqwest::default())) {
        Ok(client) => client,
        Err(error) => return ProbeState::Offline(probe_error(&error)),
    };
    if let Some(secret) = secret {
        client = client.auth(Auth::password(secret));
    }
    match tokio::time::timeout(PROBE_TIMEOUT, client.server_info()).await {
        Ok(Ok(info)) => ProbeState::Online { version: info.version, latency_ms: started.elapsed().as_millis() as u64 },
        Ok(Err(error)) => ProbeState::Offline(probe_error(&error)),
        Err(_) => ProbeState::Offline("timed out".into()),
    }
}

fn local_url(remote: &str, local_port: u16) -> Option<String> {
    let parsed = opencode_api::js::parse_url(remote).ok()?;
    let path = parsed.path().trim_end_matches('/');
    let query = parsed.query().filter(|query| !query.is_empty()).map(|query| format!("?{query}")).unwrap_or_default();
    Some(format!("{}://127.0.0.1:{local_port}{path}{query}", parsed.scheme()))
}

fn probe_error(error: &opencode_api::error::Error) -> String {
    let message = error.tui_message();
    if error.reason().contains("Unauthorized") || message.contains("Unauthorized") {
        return "authentication failed".into();
    }
    let line = message.lines().next().unwrap_or("unreachable").trim();
    let line = line.strip_prefix("Transport: ").unwrap_or(line);
    if line.is_empty() { "unreachable".into() } else { line.to_owned() }
}

// --- Add / edit / pair wizard ---

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum AddMode {
    #[default]
    Ssh,
    SshDevice,
    Url,
    Pair,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Name,
    Url,
    SshTarget,
    SshKey,
    Password,
    Directory,
    PairLink,
    PairName,
    PairUrl,
}

fn steps_for(mode: AddMode) -> &'static [Step] {
    match mode {
        AddMode::Ssh => &[Step::Name, Step::SshTarget, Step::Url, Step::SshKey, Step::Password, Step::Directory],
        AddMode::SshDevice => &[Step::Name, Step::SshTarget, Step::SshKey, Step::Directory],
        AddMode::Url => &[Step::Name, Step::Url, Step::Password, Step::Directory],
        AddMode::Pair => &[Step::PairLink, Step::PairName, Step::PairUrl],
    }
}

fn next_step(data: &WizardData, step: Step) -> Option<Step> {
    let steps = steps_for(data.mode);
    let index = steps.iter().position(|candidate| *candidate == step)?;
    steps.get(index + 1).copied()
}

fn step_title(step: Step) -> &'static str {
    match step {
        Step::Name => "Profile name",
        Step::Url => "Server URL",
        Step::SshTarget => "SSH target",
        Step::SshKey => "SSH key",
        Step::Password => "Password or token",
        Step::Directory => "Default directory",
        Step::PairLink => "Pairing link or code",
        Step::PairName => "Profile name",
        Step::PairUrl => "Base server URL",
    }
}

fn step_description(step: Step) -> &'static str {
    match step {
        Step::Name => "A name for this server profile, used with --server and /servers.",
        Step::Url => {
            "HTTP(S) URL of the OpenCode server. Plain HTTP is only accepted on localhost unless allowed next."
        }
        Step::SshTarget => {
            "SSH target as user@host or user@host:port. SSH tunnel connects to an OpenCode server on the host; SSH device keeps one persistent session and needs nothing installed there."
        }
        Step::SshKey => "Optional path to an SSH identity file. Leave empty to use your SSH defaults.",
        Step::Password => {
            "Optional server password or token. It is masked, passed over stdin, and never put in arguments."
        }
        Step::Directory => {
            "Default directory on the server/device (for example /home/ubuntu/project). Leave empty for the server default."
        }
        Step::PairLink => "Paste the one-time pairing link or verification code.",
        Step::PairName => "Optional profile name. Leave empty to name it from the server host.",
        Step::PairUrl => "Base server URL. Required for a plain pairing code; optional for a full link.",
    }
}

fn step_placeholder(step: Step) -> &'static str {
    match step {
        Step::Name => "prod",
        Step::Url => "https://opencode.example.com",
        Step::SshTarget => "ubuntu@api.example.com:2222",
        Step::SshKey => "~/.ssh/id_ed25519",
        Step::Password => "Leave empty if none",
        Step::Directory => "/srv/app",
        Step::PairLink => "https://server/auth/connect/code or code",
        Step::PairName => "prod",
        Step::PairUrl => "https://opencode.example.com",
    }
}

fn step_value(data: &WizardData, step: Step) -> Option<String> {
    let value = match step {
        Step::Name | Step::PairName => data.name.as_str(),
        Step::Url | Step::PairUrl => data.url.as_str(),
        Step::SshTarget => data.ssh.as_str(),
        Step::SshKey => data.ssh_key.as_str(),
        Step::Directory => data.directory.as_str(),
        Step::PairLink => data.pair_link.as_str(),
        Step::Password => "",
    };
    (!value.is_empty()).then(|| value.to_owned())
}

fn step_subtitle(data: &WizardData, step: Step) -> String {
    let steps = steps_for(data.mode);
    let index = steps.iter().position(|candidate| *candidate == step).unwrap_or(0) + 1;
    let action = if data.editing.is_some() { "Edit device" } else { "Add device" };
    let mode = match data.mode {
        AddMode::Ssh => "SSH tunnel",
        AddMode::SshDevice => "SSH device",
        AddMode::Url => "URL",
        AddMode::Pair => "Pairing",
    };
    format!("{action} ({mode}) · Step {index} of {}", steps.len())
}

#[derive(Clone, Debug)]
struct WizardData {
    editing: Option<String>,
    mode: AddMode,
    name: String,
    url: String,
    ssh: String,
    ssh_key: String,
    password: String,
    directory: String,
    pair_link: String,
    insecure: bool,
}

impl Default for WizardData {
    fn default() -> Self {
        Self {
            editing: None,
            mode: AddMode::Ssh,
            name: String::new(),
            url: String::new(),
            ssh: String::new(),
            ssh_key: String::new(),
            password: String::new(),
            directory: String::new(),
            pair_link: String::new(),
            insecure: false,
        }
    }
}

impl WizardData {
    fn spec(&self) -> Result<ServerAddSpec, String> {
        match self.mode {
            AddMode::Ssh => {
                if self.name.trim().is_empty() {
                    return Err("Profile name is required".into());
                }
                if self.ssh.trim().is_empty() {
                    return Err("SSH target is required".into());
                }
                Ok(ServerAddSpec::Ssh {
                    name: self.name.trim().to_owned(),
                    ssh: self.ssh.trim().to_owned(),
                    url: nonempty(&self.url),
                    ssh_key: nonempty(&self.ssh_key),
                    password: (!self.password.is_empty()).then(|| self.password.clone()),
                    directory: nonempty(&self.directory),
                    insecure_http: self.insecure,
                })
            }
            AddMode::SshDevice => {
                if self.name.trim().is_empty() {
                    return Err("Profile name is required".into());
                }
                if self.ssh.trim().is_empty() {
                    return Err("SSH target is required".into());
                }
                Ok(ServerAddSpec::SshDevice {
                    name: self.name.trim().to_owned(),
                    ssh: self.ssh.trim().to_owned(),
                    ssh_key: nonempty(&self.ssh_key),
                    directory: nonempty(&self.directory),
                })
            }
            AddMode::Url => {
                if self.name.trim().is_empty() {
                    return Err("Profile name is required".into());
                }
                validate_server_url(&self.url, true)?;
                Ok(ServerAddSpec::Url {
                    name: self.name.trim().to_owned(),
                    url: self.url.trim().trim_end_matches('/').to_owned(),
                    password: (!self.password.is_empty()).then(|| self.password.clone()),
                    directory: nonempty(&self.directory),
                    insecure_http: self.insecure,
                })
            }
            AddMode::Pair => {
                if self.pair_link.trim().is_empty() {
                    return Err("Pairing link or code is required".into());
                }
                validate_server_url(&self.url, false)?;
                Ok(ServerAddSpec::Pair {
                    link_or_code: self.pair_link.trim().to_owned(),
                    name: nonempty(&self.name),
                    url: nonempty(&self.url),
                    insecure_http: self.insecure,
                })
            }
        }
    }
}

struct Wizard {
    tui: Weak<Tui>,
    data: RefCell<WizardData>,
    error: RefCell<Option<Rc<dyn Fn(String)>>>,
    pending_error: RefCell<Option<String>>,
    attempt: Cell<u64>,
}

impl Wizard {
    fn new(tui: Weak<Tui>, data: WizardData) -> Self {
        Self {
            tui,
            data: RefCell::new(data),
            error: RefCell::default(),
            pending_error: RefCell::default(),
            attempt: Cell::new(0),
        }
    }

    fn defer(self: &Rc<Self>, run: impl FnOnce(&Rc<Self>) + 'static) {
        let Some(tui) = self.tui.upgrade() else { return };
        let weak = Rc::downgrade(self);
        tui.app.defer(move |_| {
            if let Some(wizard) = weak.upgrade() {
                run(&wizard);
            }
        });
    }

    fn set_error(&self, message: String) {
        let handler = self.error.borrow().clone();
        if let Some(handler) = handler {
            handler(message);
        }
    }

    fn back_to_hub(self: &Rc<Self>) {
        self.defer(|wizard| {
            if let Some(tui) = wizard.tui.upgrade() {
                show(&tui);
            }
        });
    }

    fn show_mode_select(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let wizard = self.clone();
        tui.dialogs.replace(
            move |cx| {
                let options = vec![
                    SelectOption::new("SSH device (nothing to install)", AddMode::SshDevice)
                        .description("Keep one persistent SSH session; tools run on the remote host over SSH"),
                    SelectOption::new("SSH tunnel (OpenCode server on the host)", AddMode::Ssh)
                        .description("Connect through SSH to an OpenCode server already running there"),
                    SelectOption::new("URL + password/token", AddMode::Url)
                        .description("Connect directly to an HTTP(S) server"),
                    SelectOption::new("Pairing link or code", AddMode::Pair)
                        .description("Pair with a server using a one-time link or code"),
                ];
                let mut props = SelectProps::new("Add device", options);
                props.description = Some("Choose how to connect to the device".into());
                props.render_filter = false;
                props.on_select = Some(Rc::new(bind!(wizard, |wizard, option: &SelectOption<AddMode>| {
                    wizard.data.borrow_mut().mode = option.value;
                    let step = steps_for(option.value)[0];
                    wizard.defer(move |wizard| wizard.show_step(step));
                })));
                props.on_cancel = Some(Rc::new(bind!(wizard, |wizard| wizard.back_to_hub())));
                select::select(cx, props).0
            },
            None,
            DialogOptions::new(DialogSize::Medium).key(WIZARD_KEY),
        );
    }

    fn show_step(self: &Rc<Self>, step: Step) {
        let Some(tui) = self.tui.upgrade() else { return };
        let wizard = self.clone();
        let mask = Rc::new(MaskInput::new());
        let mask_build = mask.clone();
        tui.dialogs.replace(
            move |cx| {
                let title = step_title(step).to_owned();
                let subtitle = step_subtitle(&wizard.data.borrow(), step);
                let description = step_description(step).to_owned();
                let placeholder = step_placeholder(step).to_owned();
                let value = step_value(&wizard.data.borrow(), step);
                let error_line = Text::new(&cx.app, "").fg(cx.theme.text.feedback.error.base).visible(false);
                let error_slot = View::new(&cx.app).gap(1).child(&error_line).visible(false);
                let body_description = View::new(&cx.app).gap(1);
                body_description.add(&Text::new(&cx.app, description).fg(cx.theme.text.muted).wrap(WrapMode::Word));
                body_description.add(&error_slot);
                let set_error: Rc<dyn Fn(String)> = {
                    let line = error_line.clone();
                    let slot = error_slot.clone();
                    let app = cx.app.clone();
                    Rc::new(move |message| {
                        line.set_text(message);
                        line.visible(true);
                        slot.visible(true);
                        app.request_redraw();
                    })
                };
                *wizard.error.borrow_mut() = Some(set_error.clone());
                if let Some(message) = wizard.pending_error.borrow_mut().take() {
                    set_error(message);
                }
                let confirm_wizard = wizard.clone();
                let confirm_mask = mask_build.clone();
                let on_confirm = Rc::new(move |input: &str| {
                    let value = if step == Step::Password {
                        confirm_mask.actual.borrow().clone()
                    } else {
                        input.trim().to_owned()
                    };
                    confirm_wizard.handle_input(step, value);
                });
                let description_view = {
                    let body = body_description.clone();
                    Rc::new(move |_: &DialogCx| body.as_any())
                };
                let cancel_wizard = wizard.clone();
                let (view, handle) = prompt(
                    cx,
                    PromptProps {
                        title,
                        subtitle: Some(subtitle),
                        description: Some(description_view),
                        placeholder: Some(placeholder),
                        value,
                        on_confirm: Some(on_confirm),
                        on_cancel: Some(Rc::new(move || cancel_wizard.back_to_hub())),
                        ..PromptProps::default()
                    },
                );
                if step == Step::Password {
                    let field = handle.field().clone();
                    *mask_build.field.borrow_mut() = Some(field.clone());
                    let weak = Rc::downgrade(&mask_build);
                    field.on_change(move |_cx, text| {
                        if let Some(mask) = weak.upgrade() {
                            mask.update(text);
                        }
                    });
                }
                let close_mask = mask_build.clone();
                let close_wizard = wizard.clone();
                cx.on_close(Disposer::new(move || {
                    close_wizard.error.borrow_mut().take();
                    close_mask.field.borrow_mut().take();
                }));
                view
            },
            None,
            DialogOptions::new(DialogSize::Medium).key(WIZARD_KEY),
        );
    }

    fn handle_input(self: &Rc<Self>, step: Step, value: String) {
        {
            let mut data = self.data.borrow_mut();
            match step {
                Step::Name | Step::PairName => {
                    if step == Step::Name && value.is_empty() {
                        drop(data);
                        self.set_error("Profile name is required".into());
                        return;
                    }
                    data.name = value;
                }
                Step::Url => {
                    let required = matches!(data.mode, AddMode::Url);
                    if let Err(error) = validate_server_url(&value, required) {
                        drop(data);
                        self.set_error(error);
                        return;
                    }
                    data.url = value.trim().trim_end_matches('/').to_owned();
                }
                Step::SshTarget => {
                    if value.is_empty() || value.chars().any(char::is_whitespace) {
                        drop(data);
                        self.set_error("Enter an SSH target like user@host or user@host:port".into());
                        return;
                    }
                    data.ssh = value;
                }
                Step::SshKey => data.ssh_key = value,
                Step::Password => data.password = value,
                Step::Directory => data.directory = value,
                Step::PairLink => {
                    if value.is_empty() {
                        drop(data);
                        self.set_error("Pairing link or code is required".into());
                        return;
                    }
                    data.pair_link = value;
                }
                Step::PairUrl => {
                    if let Err(error) = validate_server_url(&value, false) {
                        drop(data);
                        self.set_error(error);
                        return;
                    }
                    if !data.pair_link.contains("://") && value.is_empty() {
                        drop(data);
                        self.set_error("Pairing a plain code needs a base server URL".into());
                        return;
                    }
                    data.url = value.trim().trim_end_matches('/').to_owned();
                }
            }
        }
        let next = {
            let data = self.data.borrow();
            next_step(&data, step)
        };
        match next {
            Some(step) => self.defer(move |wizard| wizard.show_step(step)),
            None => self.defer(|wizard| wizard.proceed_or_confirm()),
        }
    }

    fn proceed_or_confirm(self: &Rc<Self>) {
        if self.data.borrow().mode == AddMode::SshDevice {
            self.submit();
            return;
        }
        let (candidate, insecure) = {
            let data = self.data.borrow();
            let candidate = match data.mode {
                AddMode::Url | AddMode::Ssh => data.url.clone(),
                AddMode::SshDevice => String::new(),
                AddMode::Pair => {
                    if data.pair_link.contains("://") {
                        data.pair_link.clone()
                    } else {
                        data.url.clone()
                    }
                }
            };
            (candidate, data.insecure)
        };
        if !insecure && let Some(host) = needs_insecure(&candidate) {
            self.show_insecure_confirm(host);
            return;
        }
        self.submit();
    }

    fn show_insecure_confirm(self: &Rc<Self>, host: String) {
        let Some(tui) = self.tui.upgrade() else { return };
        let wizard = self.clone();
        tui.dialogs.replace(
            move |cx| {
                let options = vec![
                    SelectOption::new("Cancel", false).description("Go back and change the URL"),
                    SelectOption::new(format!("Allow plain HTTP to {host}"), true)
                        .description("Credentials would travel unencrypted"),
                ];
                let mut props = SelectProps::new("Insecure HTTP connection", options);
                props.description =
                    Some(format!("{host} is not a loopback host; plain HTTP sends credentials unencrypted."));
                props.render_filter = false;
                props.on_select = Some(Rc::new(bind!(wizard, |wizard, option: &SelectOption<bool>| {
                    let back = {
                        let data = wizard.data.borrow();
                        match data.mode {
                            AddMode::Pair => Step::PairLink,
                            _ => Step::Url,
                        }
                    };
                    if option.value {
                        wizard.data.borrow_mut().insecure = true;
                        wizard.defer(|wizard| wizard.submit());
                    } else {
                        wizard.defer(move |wizard| wizard.show_step(back));
                    }
                })));
                props.on_cancel = Some(Rc::new(bind!(wizard, |wizard| {
                    let back = {
                        let data = wizard.data.borrow();
                        match data.mode {
                            AddMode::Pair => Step::PairLink,
                            _ => Step::Url,
                        }
                    };
                    wizard.defer(move |wizard| wizard.show_step(back));
                })));
                select::select(cx, props).0
            },
            None,
            DialogOptions::new(DialogSize::Medium).key(WIZARD_KEY),
        );
    }

    fn submit(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let Some(paths) = tui.paths() else {
            self.set_error("State directory is unavailable".into());
            return;
        };
        let (spec, data) = {
            let data = self.data.borrow();
            match data.spec() {
                Ok(spec) => (spec, data.clone()),
                Err(error) => {
                    drop(data);
                    self.set_error(error);
                    return;
                }
            }
        };
        let args = spec.argv();
        let stdin = spec.stdin();
        let step = *steps_for(data.mode).last().unwrap_or(&Step::Name);
        let (title, label) = if data.editing.is_some() {
            ("Updating server", "Saving server profile…".to_owned())
        } else if spec.is_pair() {
            ("Pairing server", "Pairing with server…".to_owned())
        } else {
            ("Adding server", "Saving server profile…".to_owned())
        };
        let active = Rc::new(Cell::new(true));
        let active_flag = active.clone();
        // Keep the wizard alive while the busy dialog is open.
        let owner = self.clone();
        tui.dialogs.replace(
            {
                let active = active.clone();
                move |cx| {
                    let flag = active.clone();
                    cx.on_dismiss(move || flag.set(false));
                    let _ = &owner;
                    busy_view(cx, title, &label)
                }
            },
            None,
            DialogOptions::new(DialogSize::Medium).key(WIZARD_KEY),
        );
        self.attempt.set(self.attempt.get().wrapping_add(1));
        let attempt = self.attempt.get();
        let wizard_keep = self.clone();
        let toasts = tui.weak();
        tui.app.spawn(async move { run_cli(args, stdin).await }, move |_, result| {
            let wizard = wizard_keep;
            if wizard.attempt.get() != attempt {
                return;
            }
            let Some(tui) = toasts.upgrade() else { return };
            match result {
                Ok(_) => {
                    if let Some(old) = data.editing.as_deref().filter(|old| *old != data.name.trim()) {
                        let was_active = servers::get(&paths, old).ok().flatten().is_some_and(|old_profile| {
                            servers::active(&paths).ok().flatten().is_some_and(|active| active.id == old_profile.id)
                        });
                        if let Ok(Some(old_profile)) = servers::get(&paths, old) {
                            if old_profile.kind == ProfileKind::Ssh {
                                let _ = tunnel::stop_tunnel(&paths, &old_profile);
                            }
                            let _ = servers::remove(&paths, old);
                            if was_active && !data.name.trim().is_empty() {
                                let _ = servers::set_active(&paths, Some(data.name.trim()));
                            }
                        }
                    }
                    wizard.data.borrow_mut().password.clear();
                    let message = if data.name.trim().is_empty() {
                        "Paired with server".to_owned()
                    } else if data.editing.is_some() {
                        format!("Updated server profile \"{}\"", data.name.trim())
                    } else {
                        format!("Added server profile \"{}\"", data.name.trim())
                    };
                    show(&tui);
                    tui.toasts.show(ToastOptions::new(Variant::Success, message));
                }
                Err(error) => {
                    let open = active_flag.get() && tui.dialogs.key().as_deref() == Some(WIZARD_KEY);
                    if !open {
                        tui.toasts.error(error);
                        return;
                    }
                    wizard.pending_error.replace(Some(error));
                    wizard.defer(move |wizard| wizard.show_step(step));
                }
            }
        });
    }
}

fn open_edit(tui: &Tui, profile: Profile) {
    let mut data = WizardData {
        editing: Some(profile.name.clone()),
        name: profile.name.clone(),
        url: profile.url.clone(),
        directory: profile.directory.clone().unwrap_or_default(),
        ..WizardData::default()
    };
    match (profile.kind, profile.ssh) {
        (ProfileKind::Ssh, Some(ssh)) => {
            data.mode = AddMode::Ssh;
            data.ssh = ssh_spec(&ssh);
            data.ssh_key = ssh.key.clone().unwrap_or_default();
        }
        (ProfileKind::SshDevice, Some(ssh)) => {
            data.mode = AddMode::SshDevice;
            data.ssh = ssh_spec(&ssh);
            data.ssh_key = ssh.key.clone().unwrap_or_default();
        }
        _ => data.mode = AddMode::Url,
    }
    let step = steps_for(data.mode)[0];
    let wizard = Rc::new(Wizard::new(tui.weak(), data));
    wizard.show_step(step);
}

struct MaskInput {
    actual: RefCell<String>,
    shown: RefCell<String>,
    field: RefCell<Option<Textarea>>,
}

impl MaskInput {
    fn new() -> Self {
        Self { actual: RefCell::new(String::new()), shown: RefCell::new(String::new()), field: RefCell::new(None) }
    }

    fn update(&self, text: &str) {
        let old = self.shown.borrow().clone();
        if old == text {
            return;
        }
        let old_chars: Vec<char> = old.chars().collect();
        let new_chars: Vec<char> = text.chars().collect();
        let min = old_chars.len().min(new_chars.len());
        let mut prefix = 0;
        while prefix < min && old_chars[prefix] == new_chars[prefix] {
            prefix += 1;
        }
        let mut suffix = 0;
        while suffix < min - prefix
            && old_chars[old_chars.len() - 1 - suffix] == new_chars[new_chars.len() - 1 - suffix]
        {
            suffix += 1;
        }
        let inserted: String = new_chars[prefix..new_chars.len() - suffix].iter().collect();
        let removed = old_chars.len() - prefix - suffix;
        let actual: Vec<char> = self.actual.borrow().chars().collect();
        let start = prefix.min(actual.len());
        let end = (start + removed).min(actual.len());
        let mut next = actual[..start].to_vec();
        next.extend(inserted.chars());
        if end <= actual.len() {
            next.extend_from_slice(&actual[end..]);
        }
        let masked: String = "•".repeat(next.len());
        *self.actual.borrow_mut() = next.into_iter().collect();
        *self.shown.borrow_mut() = masked.clone();
        if let Some(field) = self.field.borrow().clone() {
            field.set_text(&masked);
            field.set_cursor_offset(masked.len() as u32);
        }
    }
}

// --- Pure command/request builders (unit tested) ---

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ServerAddSpec {
    Ssh {
        name: String,
        ssh: String,
        url: Option<String>,
        ssh_key: Option<String>,
        password: Option<String>,
        directory: Option<String>,
        insecure_http: bool,
    },
    SshDevice {
        name: String,
        ssh: String,
        ssh_key: Option<String>,
        directory: Option<String>,
    },
    Url {
        name: String,
        url: String,
        password: Option<String>,
        directory: Option<String>,
        insecure_http: bool,
    },
    Pair {
        link_or_code: String,
        name: Option<String>,
        url: Option<String>,
        insecure_http: bool,
    },
}

impl ServerAddSpec {
    fn is_pair(&self) -> bool {
        matches!(self, Self::Pair { .. })
    }

    fn argv(&self) -> Vec<String> {
        match self {
            Self::Ssh { name, ssh, url, ssh_key, password, directory, insecure_http } => {
                let mut args = vec!["server".into(), "add".into(), name.clone(), "--ssh".into(), ssh.clone()];
                if let Some(url) = url.as_deref().filter(|value| !value.is_empty()) {
                    args.extend(["--url".into(), url.to_owned()]);
                }
                if let Some(key) = ssh_key.as_deref().filter(|value| !value.is_empty()) {
                    args.extend(["--ssh-key".into(), key.to_owned()]);
                }
                if password.as_deref().is_some_and(|value| !value.is_empty()) {
                    args.push("--password-stdin".into());
                }
                if let Some(directory) = directory.as_deref().filter(|value| !value.is_empty()) {
                    args.extend(["--directory".into(), directory.to_owned()]);
                }
                if *insecure_http {
                    args.push("--insecure-http".into());
                }
                args
            }
            Self::SshDevice { name, ssh, ssh_key, directory } => {
                let mut args = vec![
                    "server".into(),
                    "add".into(),
                    name.clone(),
                    "--ssh".into(),
                    ssh.clone(),
                    "--ssh-device".into(),
                ];
                if let Some(key) = ssh_key.as_deref().filter(|value| !value.is_empty()) {
                    args.extend(["--ssh-key".into(), key.to_owned()]);
                }
                if let Some(directory) = directory.as_deref().filter(|value| !value.is_empty()) {
                    args.extend(["--directory".into(), directory.to_owned()]);
                }
                args
            }
            Self::Url { name, url, password, directory, insecure_http } => {
                let mut args = vec!["server".into(), "add".into(), name.clone(), "--url".into(), url.clone()];
                if password.as_deref().is_some_and(|value| !value.is_empty()) {
                    args.push("--password-stdin".into());
                }
                if let Some(directory) = directory.as_deref().filter(|value| !value.is_empty()) {
                    args.extend(["--directory".into(), directory.to_owned()]);
                }
                if *insecure_http {
                    args.push("--insecure-http".into());
                }
                args
            }
            Self::Pair { link_or_code, name, url, insecure_http } => {
                let mut args = vec!["server".into(), "pair".into(), link_or_code.clone()];
                if let Some(name) = name.as_deref().filter(|value| !value.is_empty()) {
                    args.extend(["--name".into(), name.to_owned()]);
                }
                if let Some(url) = url.as_deref().filter(|value| !value.is_empty()) {
                    args.extend(["--url".into(), url.to_owned()]);
                }
                if *insecure_http {
                    args.push("--insecure-http".into());
                }
                args
            }
        }
    }

    fn stdin(&self) -> Option<String> {
        match self {
            Self::Ssh { password, .. } | Self::Url { password, .. } => {
                password.as_ref().filter(|value| !value.is_empty()).map(|password| format!("{password}\n"))
            }
            Self::SshDevice { .. } | Self::Pair { .. } => None,
        }
    }
}

fn nonempty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn validate_server_url(input: &str, required: bool) -> Result<(), String> {
    let text = input.trim();
    if text.is_empty() {
        return if required { Err("Server URL is required".into()) } else { Ok(()) };
    }
    let parsed = opencode_api::js::parse_url(text).map_err(|_| "Enter a valid http:// or https:// URL".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Server URL must use http:// or https://".into());
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("Server URL needs a host".into());
    }
    Ok(())
}

fn is_loopback_host(hostname: &str) -> bool {
    let normalized = hostname.strip_suffix('.').unwrap_or(hostname);
    matches!(normalized, "localhost" | "::1" | "[::1]")
        || normalized.ends_with(".localhost")
        || normalized.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

fn needs_insecure(input: &str) -> Option<String> {
    let text = input.trim();
    if text.is_empty() {
        return None;
    }
    let parsed = opencode_api::js::parse_url(text).ok()?;
    if parsed.scheme() != "http" {
        return None;
    }
    let host = parsed.host_str()?;
    (!is_loopback_host(host)).then(|| host.to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SyncDirection {
    Pull,
    Push,
}

impl SyncDirection {
    fn flag(self) -> &'static str {
        match self {
            Self::Pull => "pull",
            Self::Push => "push",
        }
    }

    fn present(self) -> &'static str {
        match self {
            Self::Pull => "Pull remote config to local",
            Self::Push => "Push local config to remote",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SyncChoice {
    direction: SyncDirection,
    dry_run: bool,
    force: bool,
}

impl SyncChoice {
    fn label(self) -> String {
        match (self.direction, self.dry_run, self.force) {
            (direction, true, _) => format!("Preview {}", direction.flag()),
            (direction, false, true) => format!("{} (force overwrite)", direction.flag()),
            (direction, false, false) => format!("{} config", direction.flag()),
        }
    }
}

fn sync_config_args(server: &str, direction: SyncDirection, dry_run: bool, force: bool) -> Vec<String> {
    let mut args = vec![
        "sync".to_owned(),
        "config".to_owned(),
        "--server".to_owned(),
        server.to_owned(),
        format!("--{}", direction.flag()),
    ];
    if dry_run {
        args.push("--dry-run".into());
    }
    if force {
        args.push("--force".into());
    }
    args
}

// --- Sync subprocess dialogs ---

fn show_sync_menu(tui: &Tui, profile: Profile) {
    let weak = tui.weak();
    tui.dialogs.replace(
        move |cx| {
            let options = vec![
                SelectOption::new(
                    "Preview pull",
                    SyncChoice { direction: SyncDirection::Pull, dry_run: true, force: false },
                )
                .description(SyncDirection::Pull.present()),
                SelectOption::new(
                    "Preview push",
                    SyncChoice { direction: SyncDirection::Push, dry_run: true, force: false },
                )
                .description(SyncDirection::Push.present()),
                SelectOption::new(
                    "Pull remote config",
                    SyncChoice { direction: SyncDirection::Pull, dry_run: false, force: false },
                )
                .description(SyncDirection::Pull.present()),
                SelectOption::new(
                    "Push local config",
                    SyncChoice { direction: SyncDirection::Push, dry_run: false, force: false },
                )
                .description(SyncDirection::Push.present()),
                SelectOption::new(
                    "Pull (force overwrite)",
                    SyncChoice { direction: SyncDirection::Pull, dry_run: false, force: true },
                )
                .description("Overwrite conflicts without asking"),
                SelectOption::new(
                    "Push (force overwrite)",
                    SyncChoice { direction: SyncDirection::Push, dry_run: false, force: true },
                )
                .description("Overwrite conflicts without asking"),
            ];
            let profile_name = profile.name.clone();
            let mut props = SelectProps::new(format!("Sync config · {profile_name}"), options);
            props.description = Some("Choose a config sync action. Nothing runs until you confirm.".into());
            props.render_filter = false;
            let weak_select = weak.clone();
            let profile_select = profile.clone();
            props.on_select = Some(Rc::new(move |option: &SelectOption<SyncChoice>| {
                let Some(tui) = weak_select.upgrade() else { return };
                let profile = profile_select.clone();
                if option.value.dry_run {
                    run_sync(&tui, profile, option.value);
                } else {
                    confirm_sync(&tui, profile, option.value);
                }
            }));
            let weak_cancel = weak.clone();
            props.on_cancel = Some(Rc::new(move || {
                if let Some(tui) = weak_cancel.upgrade() {
                    show(&tui);
                }
            }));
            select::select(cx, props).0
        },
        None,
        DialogOptions::new(DialogSize::Medium).key(SYNC_KEY),
    );
}

fn confirm_sync(tui: &Tui, profile: Profile, choice: SyncChoice) {
    let weak = tui.weak();
    tui.dialogs.replace(
        move |cx| {
            let options = vec![
                SelectOption::new(format!("Confirm {}", choice.label()), true)
                    .description("Writes backups before changing files"),
                SelectOption::new("Cancel", false).description("Return to the sync menu"),
            ];
            let profile_name = profile.name.clone();
            let mut props = SelectProps::new(format!("{} · {profile_name}", choice.direction.present()), options);
            props.description = Some(match (choice.direction, choice.force) {
                (SyncDirection::Pull, false) => {
                    "Pull the remote config over SSH and overwrite the local config? Backups are written first."
                        .to_owned()
                }
                (SyncDirection::Push, false) => {
                    "Push the local config over SSH and overwrite the remote config? Backups are written first."
                        .to_owned()
                }
                (SyncDirection::Pull, true) => {
                    "Force pull overwrites local changes even when both sides changed. Continue?".to_owned()
                }
                (SyncDirection::Push, true) => {
                    "Force push overwrites remote changes even when both sides changed. Continue?".to_owned()
                }
            });
            props.render_filter = false;
            let weak_select = weak.clone();
            let profile_select = profile.clone();
            let choice_select = choice;
            props.on_select = Some(Rc::new(move |option: &SelectOption<bool>| {
                let Some(tui) = weak_select.upgrade() else { return };
                if option.value {
                    run_sync(&tui, profile_select.clone(), choice_select);
                } else {
                    show_sync_menu(&tui, profile_select.clone());
                }
            }));
            let weak_cancel = weak.clone();
            let profile_cancel = profile.clone();
            props.on_cancel = Some(Rc::new(move || {
                if let Some(tui) = weak_cancel.upgrade() {
                    show_sync_menu(&tui, profile_cancel.clone());
                }
            }));
            select::select(cx, props).0
        },
        None,
        DialogOptions::new(DialogSize::Medium).key(SYNC_KEY),
    );
}

fn run_sync(tui: &Tui, profile: Profile, choice: SyncChoice) {
    let args = sync_config_args(&profile.name, choice.direction, choice.dry_run, choice.force);
    let title = format!("Sync config · {}", choice.label());
    let label = match (choice.direction, choice.dry_run, choice.force) {
        (direction, true, _) => format!("Previewing {} config…", direction.flag()),
        (direction, false, true) => format!("Force syncing {} config…", direction.flag()),
        (direction, false, false) => format!("Syncing {} config…", direction.flag()),
    };
    let active = Rc::new(Cell::new(true));
    let active_flag = active.clone();
    let weak = tui.weak();
    tui.dialogs.replace(
        {
            let active = active.clone();
            let title = title.clone();
            let label = label.clone();
            move |cx| {
                let flag = active.clone();
                cx.on_dismiss(move || flag.set(false));
                busy_view(cx, &title, &label)
            }
        },
        None,
        DialogOptions::new(DialogSize::Medium).key(SYNC_KEY),
    );
    let action = choice.label();
    tui.app.spawn(async move { run_cli(args, None).await }, move |_, result| {
        let Some(tui) = weak.upgrade() else { return };
        let open = active_flag.get() && tui.dialogs.key().as_deref() == Some(SYNC_KEY);
        match result {
            Ok(output) => {
                let text = output_text(&output);
                let text = if text.is_empty() { "Done.".to_owned() } else { text };
                if open {
                    show_output_dialog(&tui, title, text, false);
                } else {
                    tui.toasts.show(ToastOptions::new(Variant::Success, format!("Sync config: {action}")));
                }
            }
            Err(error) => {
                if open {
                    show_output_dialog(&tui, title, error, true);
                } else {
                    tui.toasts.error(format!("Sync config failed: {error}"));
                }
            }
        }
    });
}

fn show_output_dialog(tui: &Tui, title: String, output: String, error: bool) {
    let weak = tui.weak();
    tui.dialogs.replace(
        move |cx| {
            let back: Rc<dyn Fn()> = {
                let weak = weak.clone();
                Rc::new(move || {
                    if let Some(tui) = weak.upgrade() {
                        show(&tui);
                    }
                })
            };
            let header_view = header(
                cx,
                HeaderProps {
                    title: title.clone(),
                    description: Some("Sync config output".into()),
                    on_close: Some(back.clone()),
                    ..HeaderProps::default()
                },
            );
            let text = Text::new(&cx.app, output.clone())
                .fg(if error { cx.theme.text.feedback.error.base } else { cx.theme.text.base })
                .wrap(WrapMode::Word);
            let height = (u32::from(cx.app.size().1) / 2).clamp(6, 18);
            let scroll = cx.scroll_box().scrollbars(true).height(height);
            scroll.add(&text);
            cx.keep_scroll(&scroll);
            let back_key = back.clone();
            let back_escape = back.clone();
            cx.layer(KeymapLayer::new(vec![
                TuiCommand::inline("return", move |_, _| back_key()).title("Back to servers").group("Dialog"),
                TuiCommand::inline("escape", move |_, _| back_escape()).title("Back to servers").group("Dialog"),
            ]));
            let footer = footer(
                cx,
                FooterProps {
                    primary: vec![FooterAction {
                        title: "back".into(),
                        key: Some("enter".into()),
                        on_trigger: Some(back),
                        ..FooterAction::default()
                    }],
                    ..FooterProps::default()
                },
            );
            layout_view(cx, &header_view, &View::new(&cx.app).child(&scroll), Some(&footer), DIALOG_INSET, 1)
        },
        None,
        DialogOptions::new(DialogSize::Large).key(MESSAGE_KEY),
    );
}

fn busy_view(cx: &Rc<DialogCx>, title: &str, label: &str) -> View {
    let body = View::new(&cx.app)
        .row()
        .gap(1)
        .child(&Spinner::new(&cx.app).color(cx.theme.text.muted).shimmer(Some(cx.theme.text.base)).label(label));
    layout(cx, &header(cx, HeaderProps::new(title)), &body, None)
}

// --- Subprocess execution ---

struct CliOutput {
    stdout: String,
    stderr: String,
}

fn output_text(output: &CliOutput) -> String {
    let stdout = output.stdout.trim();
    let stderr = output.stderr.trim();
    match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.to_owned(),
        (true, false) => stderr.to_owned(),
        (false, false) => format!("{stdout}\n\n{stderr}"),
    }
}

async fn run_cli(args: Vec<String>, stdin: Option<String>) -> Result<CliOutput, String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("Could not find the opencode executable: {error}"))?;
    let mut command = tokio::process::Command::new(executable);
    command
        .args(&args)
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("OPENCODE_SERVER_PASSWORD")
        .env_remove("OPENCODE_PASSWORD");
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let mut child = command.spawn().map_err(|error| format!("Failed to run opencode: {error}"))?;
    if let Some(input) = stdin
        && let Some(mut pipe) = child.stdin.take()
    {
        pipe.write_all(input.as_bytes()).await.map_err(|error| format!("Failed to send input: {error}"))?;
        drop(pipe);
    }
    let output = child.wait_with_output().await.map_err(|error| format!("Failed waiting for opencode: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if output.status.success() {
        return Ok(CliOutput { stdout, stderr });
    }
    let code = output.status.code().map(|code| code.to_string()).unwrap_or_else(|| "signal".into());
    let details = match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => format!("Command failed (exit {code})"),
        (false, true) => stdout,
        (true, false) => stderr,
        (false, false) => format!("{stderr}\n{stdout}"),
    };
    Err(details)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn paths(root: &Path) -> Paths {
        let state = root.join("state").into_os_string();
        let config = root.join("config").into_os_string();
        Paths::from_vars(|name| match name {
            "HOME" => Some(std::ffi::OsString::from(root)),
            "XDG_STATE_HOME" => Some(state.clone()),
            "XDG_CONFIG_HOME" => Some(config.clone()),
            _ => None,
        })
        .unwrap()
    }

    #[test]
    fn switch_request_file_round_trips_and_is_removed_when_taken() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let paths = paths(dir.path());
        assert_eq!(read_switch_request(&paths).unwrap(), None);
        assert_eq!(take_switch_request(&paths), None);

        let remote = SwitchRequest {
            profile: Some("prod".into()),
            directory: Some("/srv/app".into()),
            session: Some("ses_1".into()),
        };
        write_switch_request(&paths, &remote).unwrap();
        assert_eq!(read_switch_request(&paths).unwrap(), Some(remote.clone()));
        let value: Value = serde_json::from_str(&std::fs::read_to_string(switch_file(&paths)).unwrap()).unwrap();
        assert_eq!(value["profile"], "prod");
        assert_eq!(value["directory"], "/srv/app");
        assert_eq!(take_switch_request(&paths), Some(remote));
        assert!(!switch_file(&paths).exists());

        let local = SwitchRequest { profile: None, directory: None, session: None };
        write_switch_request(&paths, &local).unwrap();
        let raw = std::fs::read_to_string(switch_file(&paths)).unwrap();
        assert!(raw.contains("\"profile\": null"), "{raw}");
        assert!(!raw.contains("directory"), "{raw}");
        assert_eq!(take_switch_request(&paths), Some(local));

        std::fs::create_dir_all(paths.state.clone()).unwrap();
        std::fs::write(switch_file(&paths), "not json").unwrap();
        assert!(read_switch_request(&paths).is_err());
        assert_eq!(take_switch_request(&paths), None);
        assert!(!switch_file(&paths).exists());
    }

    #[test]
    fn add_and_pair_args_keep_passwords_on_stdin_only() {
        let ssh = ServerAddSpec::Ssh {
            name: "prod".into(),
            ssh: "ubuntu@api.example.com:2222".into(),
            url: Some("http://127.0.0.1:4096".into()),
            ssh_key: Some("~/.ssh/id_ed25519".into()),
            password: Some("hunter2".into()),
            directory: Some("/srv/app".into()),
            insecure_http: true,
        };
        let argv = ssh.argv();
        assert_eq!(
            argv,
            [
                "server",
                "add",
                "prod",
                "--ssh",
                "ubuntu@api.example.com:2222",
                "--url",
                "http://127.0.0.1:4096",
                "--ssh-key",
                "~/.ssh/id_ed25519",
                "--password-stdin",
                "--directory",
                "/srv/app",
                "--insecure-http"
            ]
        );
        assert!(!argv.iter().any(|arg| arg.contains("hunter2")));
        assert_eq!(ssh.stdin().as_deref(), Some("hunter2\n"));

        let device = ServerAddSpec::SshDevice {
            name: "vps".into(),
            ssh: "ubuntu@3.94.149.102".into(),
            ssh_key: None,
            directory: Some("/home/ubuntu".into()),
        };
        assert_eq!(
            device.argv(),
            [
                "server",
                "add",
                "vps",
                "--ssh",
                "ubuntu@3.94.149.102",
                "--ssh-device",
                "--directory",
                "/home/ubuntu"
            ]
        );
        assert_eq!(device.stdin(), None);

        let direct = ServerAddSpec::Url {
            name: "work".into(),
            url: "https://work.example.com".into(),
            password: None,
            directory: None,
            insecure_http: false,
        };
        assert_eq!(direct.argv(), ["server", "add", "work", "--url", "https://work.example.com"]);
        assert_eq!(direct.stdin(), None);

        let pair = ServerAddSpec::Pair {
            link_or_code: "https://work.example.com/auth/connect/ABC".into(),
            name: Some("work".into()),
            url: None,
            insecure_http: false,
        };
        assert_eq!(pair.argv(), ["server", "pair", "https://work.example.com/auth/connect/ABC", "--name", "work"]);
        assert_eq!(pair.stdin(), None);
    }

    #[test]
    fn sync_config_args_cover_preview_confirm_and_force() {
        assert_eq!(
            sync_config_args("prod", SyncDirection::Pull, true, false),
            ["sync", "config", "--server", "prod", "--pull", "--dry-run"]
        );
        assert_eq!(
            sync_config_args("prod", SyncDirection::Push, false, false),
            ["sync", "config", "--server", "prod", "--push"]
        );
        assert_eq!(
            sync_config_args("prod", SyncDirection::Push, false, true),
            ["sync", "config", "--server", "prod", "--push", "--force"]
        );
    }

    #[test]
    fn insecure_http_confirmation_only_applies_to_remote_plain_http() {
        assert_eq!(needs_insecure("http://127.0.0.1:4096"), None);
        assert_eq!(needs_insecure("http://localhost:4096"), None);
        assert_eq!(needs_insecure("https://example.com"), None);
        assert_eq!(needs_insecure("http://example.com:4096"), Some("example.com".into()));
        assert_eq!(needs_insecure("not a url"), None);
        assert_eq!(validate_server_url("http://127.0.0.1:4096", true), Ok(()));
        assert!(validate_server_url("ftp://example.com", true).is_err());
        assert!(validate_server_url("", true).is_err());
        assert_eq!(validate_server_url("", false), Ok(()));
    }
}
