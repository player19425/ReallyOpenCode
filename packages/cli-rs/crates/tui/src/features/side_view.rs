//! Side View: several chats side by side (or stacked/grid) in one TUI.
//!
//! Each pane owns its own server connection, event stream and store when it targets a remote
//! profile; panes targeting the main connection or the local service share that client. The
//! layout adapts automatically: columns for 2–3 panes, a 2×2 grid for 4, and 3 columns for 5–6,
//! and can be cycled with `alt+s` (auto → columns → stacked). Panes can also be temporary: their
//! session is deleted when the pane or TUI closes.
//!
//! Panes reuse OpenCode's own visual language: a flat tab-like header, user prompts with the
//! agent-colored heavy left border and raised background, Markdown replies, inline tool rows, and
//! the composer with its `┃` spine and model/agent metadata.

use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use opencode_api::client::Client;
use opencode_api::events::{State as EventState, Status as EventStatus};
use opencode_api::generated::{
    AbsolutePath, FileListInput, LocationGetInput, LocationPublicRef, LocationQueryInput,
    PermissionReply, PermissionReplyInput, PermissionRequest, SessionID, SessionInfo,
    SessionInterruptInput, SessionListInput, SessionListInputOrder,
    SessionMessageAssistantContentItem, SessionMessageInfo, SessionPromptInput, SessionRemoveInput,
};
use opencode_api::transport::Reqwest;
use opencode_local::serial::Serial;
use opencode_local::servers;
use opencode_local::storage::Storage;
use opencode_service::connect::{self, Env, Options as ConnectOptions};
use opencode_store::location::{Catalog as StoreCatalog, Location};
use opencode_store::{CreateSession, Data, Options as StoreOptions, Prompt, SessionStatus, Unwoken};
use opencode_tui_ui::keymap::Slash;
use opencode_tui_ui::tool_info::call_summary;
use opentui::app::ProxyError;
use serde::{Deserialize, Serialize};

use crate::features::ro_settings::{SideViewSettings, TimestampMode};
use crate::prompt::editor::border_chars;

use crate::prelude::*;

pub const COMMAND: &str = "side.view";
pub const TEMP_COMMAND: &str = "side.temp";
const STORAGE_KEY: &str = "side-view";
const MAX_PANES: usize = 6;
/// Context ring filled by quarters, matching the prompt footer.
const RING: [char; 5] = ['○', '◔', '◑', '◕', '●'];
const NEAR_CONTEXT: i64 = 80;
const FULL_CONTEXT: i64 = 95;
/// Most subagent rows listed by the per-pane picker; the search narrows by title, agent or ID.
const MAX_AGENT_ROWS: usize = 600;
const PLACEHOLDERS: [&str; 3] = [
    "Fix a TODO in the codebase",
    "What is the tech stack of this project?",
    "Fix broken tests",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayoutMode {
    Auto,
    Columns,
    Stacked,
}

impl LayoutMode {
    fn next(self) -> Self {
        match self {
            Self::Auto => Self::Columns,
            Self::Columns => Self::Stacked,
            Self::Stacked => Self::Auto,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Columns => "columns",
            Self::Stacked => "stacked",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Target {
    #[default]
    Main,
    Local,
    Profile(String),
}

impl Target {
    fn label(&self, tui: &Tui) -> String {
        match self {
            Target::Main => tui
                .startup
                .args
                .server_profile
                .clone()
                .unwrap_or_else(|| "this machine".to_owned()),
            Target::Local => "local".to_owned(),
            Target::Profile(name) => name.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Link {
    Connecting,
    Online,
    Offline(String),
}

impl Link {
    fn from_state(state: &EventState) -> Self {
        match state.status {
            EventStatus::Connected => Link::Online,
            EventStatus::Connecting => Link::Connecting,
            EventStatus::Reconnecting => Link::Offline(
                state.error.clone().unwrap_or_else(|| "reconnecting".to_owned()),
            ),
        }
    }
}

#[derive(Clone)]
struct SideWake(u64);

#[derive(Clone)]
struct SideStatus {
    pane: u64,
    link: Link,
}

#[derive(Clone, PartialEq, Eq)]
struct ChatChoice {
    id: Option<SessionID>,
    temporary: bool,
    directory: Option<String>,
    title: String,
}

struct SidePane {
    id: u64,
    target: RefCell<Target>,
    label: RefCell<String>,
    link: RefCell<Link>,
    session: RefCell<Option<SessionID>>,
    temporary: Cell<bool>,
    directory: RefCell<String>,
    data: RefCell<Option<Data>>,
    connection: RefCell<Option<opencode_api::events::Connection>>,
    generation: Cell<u64>,
    dirty: Cell<bool>,
    prompt: Textarea,
    header: View,
    header_title: Text,
    header_status: Text,
    meta: Text,
    permission: View,
    permission_text: Text,
    composer_frame: View,
    composer_body: View,
    composer_edge: View,
    composer_bottom: View,
    footer_row: View,
    footer: Text,
    scroll: ScrollBox,
    transcript: View,
    root: View,
    /// Hash of what the transcript last drew; `None` forces a redraw (theme change, chat switch).
    rendered: RefCell<Option<u64>>,
}

#[derive(Clone)]
struct Overlay {
    root: View,
    content: View,
    hints: Text,
}

struct Inner {
    this: RefCell<Weak<Tui>>,
    open: Cell<bool>,
    loaded: Cell<bool>,
    panes: RefCell<Vec<Rc<SidePane>>>,
    focus: Cell<usize>,
    overlay: RefCell<Option<Overlay>>,
    storage: RefCell<Option<Storage>>,
    serial: Serial,
    next_id: Cell<u64>,
    layout_mode: Cell<LayoutMode>,
}

#[derive(Clone)]
pub struct SideView(Rc<Inner>);

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    panes: Vec<SavedPane>,
}

#[derive(Serialize, Deserialize)]
struct SavedPane {
    #[serde(default)]
    server: Target,
    #[serde(default)]
    session: Option<String>,
}

impl SideView {
    pub fn new(_app: &App) -> Self {
        Self(Rc::new(Inner {
            this: RefCell::default(),
            open: Cell::new(false),
            loaded: Cell::new(false),
            panes: RefCell::default(),
            focus: Cell::new(0),
            overlay: RefCell::default(),
            storage: RefCell::default(),
            serial: Serial::new("side-view"),
            next_id: Cell::new(1),
            layout_mode: Cell::new(LayoutMode::Auto),
        }))
    }

    pub fn active(&self) -> bool {
        self.0.open.get()
    }

    pub fn install(&self, tui: &Rc<Tui>) {
        *self.0.this.borrow_mut() = tui.weak();
        *self.0.storage.borrow_mut() = tui.storage();
        self.build_overlay(tui);

        let weak = tui.weak();
        let command = TuiCommand::new(COMMAND, move |input: Option<&str>, _: Option<&KeyEvent>| {
            let Some(tui) = weak.upgrade() else { return };
            match input.map(str::trim) {
                Some("close") => tui.side_view.close(&tui),
                Some("temp") | Some("temporary") => tui.side_view.new_temporary(&tui),
                Some("add") => tui.side_view.add_pane(&tui, false),
                Some("layout") => tui.side_view.cycle_layout(&tui),
                Some("subagents") | Some("agents") => tui.side_view.choose_subagent(&tui),
                _ => tui.side_view.open(&tui),
            }
        })
        .title("Side View")
        .description("Show several chats in one screen (columns, stacked or grid)")
        .group("Session")
        .bind(Bind::Key("f6".to_owned()))
        .palette()
        .slash(Slash::new("side"));

        let weak = tui.weak();
        let temp = TuiCommand::new(TEMP_COMMAND, move |_: Option<&str>, _: Option<&KeyEvent>| {
            if let Some(tui) = weak.upgrade() {
                tui.side_view.new_temporary(&tui);
            }
        })
        .title("New temporary chat")
        .description("Open Side View with a chat that is deleted when its pane or TUI closes")
        .group("Session")
        .bind(Bind::Off)
        .palette()
        .slash(Slash::new("temp"));

        match tui.keymap.layer(KeymapLayer::global(vec![command, temp])) {
            Ok(disposer) => self.keep_layer(disposer),
            Err(error) => log::error!("side view keymap layer: {error}"),
        }

        tui.app.on_message(bind!(tui, |tui, _, wake: &SideWake| {
            if let Some(pane) = tui.side_view.pane_by_id(wake.0) {
                let data = pane.data.borrow().clone();
                if let Some(data) = data {
                    data.drain();
                }
            }
        }));
        tui.app.on_message(bind!(tui, |tui, _, status: &SideStatus| {
            tui.side_view.status(&tui, status);
        }));
        let settings_listener = tui.ro.subscribe(bind!(tui, |tui, _: &Tui| tui.side_view.restyle(&tui)));
        tui.layers.borrow_mut().push(settings_listener);

        // Runs after route_keys in capture order; route_keys skips keys while Side View owns input.
        let weak = tui.weak();
        tui.app.on_key_capture(move |cx, key| {
            let Some(tui) = weak.upgrade() else { return };
            if !tui.side_view.active() {
                return;
            }
            if tui.dialogs.is_open() || tui.media.viewer_open() {
                return;
            }
            if key.matches("f6") {
                tui.side_view.toggle(&tui);
                cx.prevent_default();
                cx.stop_propagation();
                return;
            }
            tui.side_view.ensure_focus(&tui);
            if tui.side_view.permission_key(&tui, key) {
                cx.prevent_default();
                cx.stop_propagation();
                return;
            }
            let handled = if key.matches("alt+shift+left") {
                tui.side_view.move_pane(&tui, -1);
                true
            } else if key.matches("alt+shift+right") {
                tui.side_view.move_pane(&tui, 1);
                true
            } else if key.matches("alt+left") {
                tui.side_view.move_focus(&tui, -1);
                true
            } else if key.matches("alt+right") {
                tui.side_view.move_focus(&tui, 1);
                true
            } else if key.matches("alt+up") {
                tui.side_view.choose_chat(&tui);
                true
            } else if key.matches("alt+down") {
                tui.side_view.choose_server(&tui);
                true
            } else if key.matches("alt+n") {
                tui.side_view.add_pane(&tui, false);
                true
            } else if key.matches("alt+t") {
                tui.side_view.add_pane(&tui, true);
                true
            } else if key.matches("alt+w") {
                tui.side_view.close_pane(&tui);
                true
            } else if key.matches("alt+s") {
                tui.side_view.cycle_layout(&tui);
                true
            } else if key.matches("alt+g") {
                tui.side_view.choose_subagent(&tui);
                true
            } else if key.matches("escape") {
                tui.side_view.interrupt(&tui);
                true
            } else if matches!(key.code, KeyCode::Enter)
                && !key.modifiers.contains(Modifiers::SHIFT)
            {
                tui.side_view.submit(&tui);
                true
            } else {
                false
            };
            if handled {
                cx.prevent_default();
                cx.stop_propagation();
            }
        });
    }

    fn keep_layer(&self, disposer: Disposer) {
        // The layer lives in the keymap registry; keep the disposer alive with the Tui's layers.
        if let Some(tui) = self.0.this.borrow().upgrade() {
            tui.layers.borrow_mut().push(disposer);
        }
    }

    fn build_overlay(&self, tui: &Tui) {
        let app = &tui.app;
        let theme = tui.page();
        let content = View::new(app)
            .column()
            .grow(1.0)
            .basis(Length::Auto)
            .min_height(0)
            .gap(1)
            .padding_x(2)
            .padding_edge(Edge::Top, 1);
        let hints = Text::new(app, "")
            .fg(theme.text.muted)
            .truncate(true)
            .wrap(WrapMode::None)
            .shrink(0.0)
            .margin_edge(Edge::Left, 2);
        let root = View::new(app)
            .absolute()
            .z_index(120)
            .position(Edge::Top, 0)
            .position(Edge::Right, 0)
            .position(Edge::Bottom, 0)
            .position(Edge::Left, 0)
            .width(Length::percent(100.0))
            .height(Length::percent(100.0))
            .bg(theme.background.base)
            .visible(false)
            .column()
            .child(&content)
            .child(&hints);
        // Mounted in the main area so OpenCode's terminal tab strip stays visible above it.
        tui.frame.main().add(&root);
        *self.0.overlay.borrow_mut() = Some(Overlay { root, content, hints });
    }

    fn ensure_loaded(self: &SideView, tui: &Rc<Tui>) {
        if self.0.loaded.replace(true) {
            return;
        }
        let saved = self
            .0
            .storage
            .borrow()
            .as_ref()
            .and_then(|storage| storage.load(STORAGE_KEY, &json!({ "panes": [] })).ok())
            .and_then(|value| serde_json::from_value::<Saved>(value).ok())
            .unwrap_or_default();
        if !saved.panes.is_empty() {
            for saved in saved.panes.into_iter().take(MAX_PANES) {
                let session = saved.session.map(SessionID);
                self.create_and_connect(tui, saved.server, session, false);
            }
            return;
        }
        let main_session = match &*tui.route() {
            Route::Session { id } => Some(id.clone()),
            _ => None,
        };
        self.create_and_connect(tui, Target::Main, main_session, false);
        let peer = default_peer(tui);
        self.create_and_connect(tui, peer, None, false);
    }

    fn create_and_connect(
        self: &SideView,
        tui: &Rc<Tui>,
        target: Target,
        session: Option<SessionID>,
        temporary: bool,
    ) -> Rc<SidePane> {
        let pane = self.create_pane(tui, &target, session, temporary);
        self.0.panes.borrow_mut().push(pane.clone());
        let generation = pane.generation.get() + 1;
        pane.generation.set(generation);
        self.connect(tui, pane.clone(), target, generation);
        pane
    }

    fn create_pane(
        self: &SideView,
        tui: &Rc<Tui>,
        target: &Target,
        session: Option<SessionID>,
        temporary: bool,
    ) -> Rc<SidePane> {
        let app = &tui.app;
        let theme = tui.page();
        let id = self.0.next_id.get();
        self.0.next_id.set(id + 1);

        let header_title = Text::new(app, "")
            .truncate(true)
            .wrap(WrapMode::None)
            .grow(1.0)
            .min_width(0);
        let header_status = Text::new(app, "")
            .fg(theme.text.muted)
            .truncate(true)
            .wrap(WrapMode::None)
            .shrink(0.0);
        let header = View::new(app)
            .row()
            .shrink(0.0)
            .height(1)
            .padding_x(1)
            .gap(2)
            .justify(Justify::SpaceBetween)
            .child(&header_title)
            .child(&header_status);

        let transcript = View::new(app)
            .column()
            .shrink(0.0)
            .width(Length::percent(100.0))
            .gap(1)
            .padding_edge(Edge::Top, 1)
            .padding_edge(Edge::Bottom, 1);
        let scroll = ScrollBox::new(app)
            .axes(false, true)
            .scrollbars(false)
            .grow(1.0)
            .basis(Length::Auto)
            .min_height(0);
        opencode_tui_ui::scroll::apply(&scroll, crate::dialogs::scroll_config(&tui.settings.info()));
        scroll.add(&transcript);

        let permission_text = Text::new(app, "")
            .fg(theme.text.feedback.warning.base)
            .truncate(true)
            .wrap(WrapMode::None);
        let permission = View::new(app)
            .row()
            .shrink(0.0)
            .padding_x(1)
            .visible(false)
            .child(&permission_text);

        let composer_bg = theme.decrease(&theme.background.raised.base, 1);
        let prompt = Textarea::new(app)
            .mouse_pointer(MousePointer::DEFAULT)
            .min_height(1)
            .max_height(4)
            .grow(1.0)
            .basis(Length::Auto)
            .min_width(0)
            .wrap(WrapMode::Word)
            .placeholder("Ask anything…")
            .colors(theme.text.base, composer_bg)
            .focused_colors(theme.text.base, composer_bg)
            .placeholder_color(theme.text.muted)
            .cursor_color(theme.text.base);
        let meta = Text::new(app, "").truncate(true).wrap(WrapMode::None).shrink(0.0);
        let meta_row = View::new(app)
            .row()
            .shrink(0.0)
            .padding_edge(Edge::Top, 1)
            .child(&meta);
        let composer_body = View::new(app)
            .column()
            .grow(1.0)
            .basis(Length::Auto)
            .shrink(0.0)
            .padding_edge(Edge::Left, 2)
            .padding_edge(Edge::Right, 2)
            .padding_edge(Edge::Top, 1)
            .child(&prompt)
            .child(&meta_row);
        let composer_frame = View::new(app)
            .column()
            .shrink(0.0)
            .border_sides(Sides::LEFT)
            .border_chars(Some(border_chars('┃', '╹', ' ')))
            .border_color(theme.border.base)
            .child(&composer_body);
        let composer_edge = View::new(app)
            .height(1)
            .grow(1.0)
            .basis(Length::Auto)
            .border_sides(Sides::BOTTOM)
            .border_chars(Some(border_chars(' ', ' ', '▀')))
            .border_color(composer_bg);
        let composer_bottom = View::new(app)
            .row()
            .height(1)
            .shrink(0.0)
            .border_sides(Sides::LEFT)
            .border_chars(Some(border_chars('╹', ' ', ' ')))
            .border_color(theme.border.base)
            .child(&composer_edge);
        let composer = View::new(app)
            .column()
            .shrink(0.0)
            .child(&composer_frame)
            .child(&composer_bottom);
        let footer = Text::new(app, "")
            .fg(theme.text.muted)
            .truncate(true)
            .wrap(WrapMode::None)
            .grow(1.0)
            .min_width(0);
        let footer_row = View::new(app)
            .row()
            .shrink(0.0)
            .padding_edge(Edge::Left, 2)
            .padding_edge(Edge::Right, 2)
            .child(&footer);
        let footer_weak = tui.weak();
        footer_row.mouse_pointer(MousePointer::POINTER).on_mouse(move |_, event: &MouseEvent| {
            if !matches!(event.kind, MouseEventKind::Up(MouseButton::Left)) {
                return;
            }
            let Some(tui) = footer_weak.upgrade() else { return };
            if tui.dialogs.is_open() {
                return;
            }
            let weak = footer_weak.clone();
            tui.app.defer(move |_| {
                if let Some(tui) = weak.upgrade() {
                    tui.side_view.focus_by_id(&tui, id);
                    tui.side_view.choose_subagent(&tui);
                }
            });
        });

        let root = View::new(app)
            .column()
            .grow(1.0)
            .basis(Length::Auto)
            .min_width(0)
            .min_height(0)
            .bg(theme.background.base)
            .child(&header)
            .child(&scroll)
            .child(&permission)
            .child(&composer)
            .child(&footer_row);

        let weak = tui.weak();
        root.on_mouse(move |_, event: &MouseEvent| {
            if !matches!(event.kind, MouseEventKind::Down(MouseButton::Left)) {
                return;
            }
            let Some(tui) = weak.upgrade() else { return };
            if tui.dialogs.is_open() {
                return;
            }
            tui.side_view.focus_by_id(&tui, id);
        });
        let directory = if target_label_is_local(tui, target) {
            let active = crate::features::location::active(tui).directory;
            if active.is_empty() { tui.directory.clone() } else { active }
        } else {
            crate::features::location::active(tui).directory
        };
        Rc::new(SidePane {
            id,
            target: RefCell::new(target.clone()),
            label: RefCell::new(target.label(tui)),
            link: RefCell::new(Link::Connecting),
            session: RefCell::new(session),
            temporary: Cell::new(temporary),
            directory: RefCell::new(directory),
            data: RefCell::default(),
            connection: RefCell::default(),
            generation: Cell::new(0),
            dirty: Cell::new(false),
            prompt,
            header,
            header_title,
            header_status,
            meta,
            permission,
            permission_text,
            composer_frame,
            composer_body,
            composer_edge,
            composer_bottom,
            footer_row,
            footer,
            scroll,
            transcript,
            root,
            rendered: RefCell::default(),
        })
    }

    fn connect(
        self: &SideView,
        tui: &Rc<Tui>,
        pane: Rc<SidePane>,
        target: Target,
        generation: u64,
    ) {
        pane.link.replace(Link::Connecting);
        pane.data.borrow_mut().take();
        pane.connection.borrow_mut().take();
        pane.rendered.borrow_mut().take();
        self.render_pane(tui, &pane);
        let main_local = tui.startup.args.local;
        if matches!(target, Target::Main) || (matches!(target, Target::Local) && main_local) {
            let client = tui.data.client().clone();
            let directory = if matches!(target, Target::Main) {
                crate::features::location::current(tui)
                    .map(|location| location.directory)
                    .unwrap_or_else(|| tui.directory.clone())
            } else {
                tui.directory.clone()
            };
            self.attach(tui, &pane, client, directory);
            return;
        }
        let Some(paths) = tui.paths() else {
            pane.link.replace(Link::Offline("state directory unavailable".into()));
            self.render_pane(tui, &pane);
            return;
        };
        let weak = tui.weak();
        let pane_id = pane.id;
        let version = tui.startup.args.version.clone();
        let profile = match &target {
            Target::Profile(name) => Some(name.clone()),
            _ => None,
        };
        let cwd = tui.directory.clone();
        let local_only = profile.is_none();
        tui.app.spawn(
            async move {
                let env = Env::from_env();
                let transport: Arc<dyn opencode_api::transport::Transport> = Arc::new(Reqwest::default());
                let options = ConnectOptions {
                    server: profile.clone(),
                    standalone: false,
                    client_version: version,
                    standalone_fallback: false,
                    local_only,
                    replace: false,
                    on_start: None,
                };
                let connection = connect::resolve(transport.clone(), &paths, &env, &options)
                    .await
                    .map_err(|error| error.to_string())?;
                let client = opencode_service::follow::client(transport, &connection, &paths, &env)
                    .map_err(|error| error.to_string())?;
                let directory = match connection
                    .profile
                    .as_ref()
                    .and_then(|profile| profile.directory.clone())
                    .filter(|directory| !directory.is_empty())
                {
                    Some(directory) => directory,
                    None => {
                        let listed = client
                            .file_list(&FileListInput {
                                location: Some(LocationQueryInput {
                                    directory: Some(cwd.clone()),
                                }),
                                path: None,
                            })
                            .await;
                        match listed {
                            Ok(output) => output.location.directory.0,
                            Err(_) => client
                                .location_get(&LocationGetInput { location: None })
                                .await
                                .map_err(|error| error.to_string())?
                                .directory
                                .0,
                        }
                    }
                };
                Ok::<(Client, String), String>((client, directory))
            },
            move |_cx, result| {
                let Some(tui) = weak.upgrade() else { return };
                let Some(pane) = tui.side_view.pane_by_id(pane_id) else { return };
                if pane.generation.get() != generation {
                    return;
                }
                match result {
                    Ok((client, directory)) => tui.side_view.attach(&tui, &pane, client, directory),
                    Err(error) => {
                        pane.link.replace(Link::Offline(error));
                        tui.side_view.render_pane(&tui, &pane);
                    }
                }
            },
        );
    }

    fn attach(self: &SideView, tui: &Rc<Tui>, pane: &Rc<SidePane>, client: Client, directory: String) {
        let proxy = tui.app.proxy();
        let wake_id = pane.id;
        let data = Data::new(
            client,
            StoreOptions {
                directory: directory.clone(),
                omit_tool_file_data: true,
                ..StoreOptions::default()
            },
            tui.app.runtime(),
            move || match proxy.send(SideWake(wake_id)) {
                Ok(()) => Ok(()),
                Err(ProxyError::Full) => Err(Unwoken::Busy),
                Err(ProxyError::Closed) => Err(Unwoken::Gone),
            },
        );
        let weak = tui.weak();
        let on_change_id = pane.id;
        data.on_change(move || {
            if let Some(tui) = weak.upgrade() {
                tui.side_view.schedule_render(&tui, on_change_id);
            }
        });
        let (connection, _task) = opencode_store::connection::connect(&data, opencode_api::events::Options::default());
        let proxy = tui.app.proxy();
        let mut watch = connection.watch();
        let status_id = pane.id;
        tui.app.runtime().spawn(async move {
            loop {
                let state = watch.borrow_and_update().clone();
                let msg = SideStatus {
                    pane: status_id,
                    link: Link::from_state(&state),
                };
                loop {
                    match proxy.send(msg.clone()) {
                        Ok(()) => break,
                        Err(ProxyError::Full) => {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                        Err(ProxyError::Closed) => return,
                    }
                }
                if watch.changed().await.is_err() {
                    return;
                }
            }
        });
        *pane.directory.borrow_mut() = directory;
        *pane.data.borrow_mut() = Some(data.clone());
        *pane.connection.borrow_mut() = Some(connection);
        pane.rendered.borrow_mut().take();
        self.sync_pane(tui, pane);
        if pane.session.borrow().is_none() && pane.temporary.get() {
            self.new_chat(tui, pane, true);
            return;
        }
        self.render_pane(tui, pane);
    }

    fn sync_pane(self: &SideView, tui: &Rc<Tui>, pane: &Rc<SidePane>) {
        let (Some(data), Some(session)) = (pane.data.borrow().clone(), pane.session.borrow().clone()) else {
            return;
        };
        let directory = pane.directory.borrow().clone();
        let location = data
            .read(|state| {
                state
                    .session(&session)
                    .map(|info| Location::from(&info.location))
            })
            .unwrap_or_else(|| Location::new(directory));
        for read in [StoreCatalog::Agent, StoreCatalog::Model, StoreCatalog::Provider] {
            tui.app.spawn(data.catalog_sync(read, Some(&location)), |_, _| {});
        }
        tui.app.spawn(data.permission_sync(&location), |_, _| {});
        tui.app.spawn(data.session_sync(&session, true), |_, _| {});
        tui.app.spawn(data.message_sync(&session), |_, _| {});
        tui.app.spawn(data.pending_sync(&session), |_, _| {});
    }

    fn pane_by_id(&self, id: u64) -> Option<Rc<SidePane>> {
        self.0.panes.borrow().iter().find(|pane| pane.id == id).cloned()
    }

    fn focused_pane(&self) -> Option<Rc<SidePane>> {
        self.0.panes.borrow().get(self.0.focus.get()).cloned()
    }

    fn focus_index(&self, tui: &Rc<Tui>, index: usize) {
        let count = self.0.panes.borrow().len();
        if count == 0 {
            return;
        }
        let index = index.min(count - 1);
        self.0.focus.set(index);
        let panes = self.0.panes.borrow().clone();
        for pane in &panes {
            self.render_pane(tui, pane);
        }
        if !tui.dialogs.is_open()
            && !tui.media.viewer_open()
            && let Some(pane) = panes.get(index)
        {
            tui.app.focus(&pane.prompt);
        }
        tui.app.request_redraw();
    }

    fn focus_by_id(&self, tui: &Rc<Tui>, id: u64) {
        if let Some(index) = self.0.panes.borrow().iter().position(|pane| pane.id == id) {
            self.focus_index(tui, index);
        }
    }

    fn ensure_focus(&self, tui: &Rc<Tui>) {
        if tui.dialogs.is_open() || tui.media.viewer_open() {
            return;
        }
        let Some(pane) = self.focused_pane() else { return };
        if !tui.app.focused().is_some_and(|widget| widget.id() == pane.prompt.id()) {
            tui.app.focus(&pane.prompt);
        }
    }

    /// Keys that keep working while Side View is open: switching top session tabs like a browser.
    pub fn allows_app_key(&self, key: &KeyEvent) -> bool {
        key.modifiers.contains(Modifiers::CTRL)
            && matches!(
                key.code,
                KeyCode::Tab | KeyCode::Char('0'..='9')
            )
    }

    /// The top session tab strip selected `id`: show it in the focused pane, keeping Side View open.
    pub fn open_in_focus(&self, _tui: &Tui, id: &SessionID) {
        let Some(tui) = self.0.this.borrow().upgrade() else { return };
        self.open_in_focus_rc(&tui, id);
    }

    fn open_in_focus_rc(&self, tui: &Rc<Tui>, id: &SessionID) {
        let Some(pane) = self.focused_pane() else { return };
        let index = self.0.focus.get();
        if pane.temporary.get() {
            self.drop_temp_session(tui, &pane);
        }
        let directory = tui.data.read(|state| {
            state
                .session(id)
                .map(|info| info.location.directory.0.clone())
        });
        pane.session.replace(Some(id.clone()));
        pane.temporary.set(false);
        pane.rendered.borrow_mut().take();
        if let Some(directory) = directory {
            pane.directory.replace(directory);
        }
        if *pane.target.borrow() != Target::Main {
            pane.target.replace(Target::Main);
            pane.label.replace(Target::Main.label(tui));
            pane.data.borrow_mut().take();
            pane.connection.borrow_mut().take();
            let generation = pane.generation.get() + 1;
            pane.generation.set(generation);
            let client = tui.data.client().clone();
            let directory = pane.directory.borrow().clone();
            self.attach(tui, &pane, client, directory);
        } else {
            if pane.data.borrow().is_none() {
                let client = tui.data.client().clone();
                let directory = pane.directory.borrow().clone();
                self.attach(tui, &pane, client, directory);
            } else {
                self.sync_pane(tui, &pane);
                self.render_pane(tui, &pane);
            }
        }
        self.persist();
        self.focus_index(tui, index);
    }

    /// Open any session (including a subagent child) in one pane, keeping its server connection.
    pub fn open_session_by_id(&self, _tui: &Tui, pane_id: u64, id: SessionID) {
        let Some(tui) = self.0.this.borrow().upgrade() else { return };
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        self.drop_temp_session(&tui, &pane);
        pane.session.replace(Some(id.clone()));
        pane.temporary.set(false);
        pane.rendered.borrow_mut().take();
        if let Some(data) = pane.data.borrow().clone() {
            if let Some(directory) = data.read(|state| {
                state
                    .session(&id)
                    .map(|info| info.location.directory.0.clone())
            }) {
                pane.directory.replace(directory);
            }
            self.sync_pane(&tui, &pane);
        }
        self.render_pane(&tui, &pane);
        self.persist();
        if let Some(index) = self.0.panes.borrow().iter().position(|pane| pane.id == pane_id) {
            self.focus_index(&tui, index);
        }
    }

    /// Pick the current chat, its parent session or any subagent in its family to open (and talk to) in this pane.
    fn choose_subagent(self: &SideView, tui: &Rc<Tui>) {
        let Some(pane) = self.focused_pane() else { return };
        let pane_id = pane.id;
        let Some(data) = pane.data.borrow().clone() else {
            tui.toasts.show(ToastOptions::new(Variant::Info, "Still connecting to the server…"));
            return;
        };
        let Some(session) = pane.session.borrow().clone() else {
            tui.toasts.show(ToastOptions::new(Variant::Info, "Choose a chat first (alt+↑)"));
            return;
        };
        let rows: Vec<(SessionInfo, usize, bool)> = data.read(|state| {
            let root = SessionID(state.root(&session).to_owned());
            let family = crate::subagents::Family::read(state, &root);
            let mut out = Vec::new();
            let mut seen = std::collections::HashSet::new();
            let mut queue: VecDeque<(&str, usize)> = VecDeque::new();
            queue.push_back((root.as_str(), 0));
            while let Some((id, depth)) = queue.pop_front() {
                if !seen.insert(id) {
                    continue;
                }
                if out.len() >= MAX_AGENT_ROWS {
                    break;
                }
                if let Some(info) = state.session(id) {
                    let working = state.status(id) == SessionStatus::Running;
                    out.push((info.clone(), depth, working));
                }
                for child in family.children(id) {
                    queue.push_back((child.id.as_str(), depth + 1));
                }
            }
            out
        });
        if rows.is_empty() {
            tui.toasts.show(ToastOptions::new(Variant::Info, "No session loaded to list"));
            return;
        }
        let theme = tui.page();
        let mut options = Vec::with_capacity(rows.len());
        for (number, (info, depth, working)) in rows.into_iter().enumerate() {
            let title = crate::subagents::title(&info);
            let agent = crate::subagents::agent(&info);
            let status = if working {
                "working"
            } else if info.outcome.is_some_and(|outcome| {
                matches!(outcome, opencode_api::generated::SessionInfoOutcome::Failed)
            }) {
                "failed"
            } else if info.parent_id.is_some() {
                "done"
            } else {
                "session"
            };
            let indent = "  ".repeat(depth);
            let is_current = info.id == session;
            let marker = if is_current {
                "●"
            } else if working {
                "◌"
            } else if info.parent_id.is_some() {
                "↳"
            } else {
                " "
            };
            let footer = format!("{agent} · {status} · {}", truncate(info.id.as_str(), 14));
            let search = format!("{} {} {} {} {}", number + 1, title, agent, info.id.0, status);
            let mut option = SelectOption::new(
                format!("{marker} {:>2}. {indent}{title}", number + 1),
                info.id.clone(),
            );
            option.footer = Some(footer);
            option.search_text = Some(search);
            option.current = is_current;
            let gutter_color = if working { theme.accent().step(200) } else { theme.text.muted };
            option.gutter = Some(Rc::new(move |app: &App, _: Color| {
                Text::new(app, if is_current { "●" } else { " " })
                    .fg(gutter_color)
                    .as_any()
            }));
            options.push(option);
        }
        let weak_tui = tui.weak();
        let weak_side = Rc::downgrade(&self.0);
        let on_select: Rc<dyn Fn(&SelectOption<SessionID>)> = Rc::new(move |option: &SelectOption<SessionID>| {
            let Some(tui) = weak_tui.upgrade() else { return };
            tui.dialogs.clear();
            let id = option.value.clone();
            let weak_tui = weak_tui.clone();
            let weak_side = weak_side.clone();
            tui.app.defer(move |_| {
                if let (Some(tui), Some(inner)) = (weak_tui.upgrade(), weak_side.upgrade()) {
                    SideView(inner).open_session_by_id(&tui, pane_id, id.clone());
                }
            });
        });
        let current = Some(session);
        tui.dialogs.replace(
            move |cx| {
                let mut props = SelectProps::new("Subagents", options.clone());
                props.description =
                    Some("Pick a session or subagent to open in this pane; send a message to continue it".into());
                props.search_in_title = true;
                props.title_placeholder = Some("Search subagents or sessions".into());
                props.preserve_selection = true;
                props.focus_current = true;
                props.current = current.clone();
                props.on_select = Some(on_select.clone());
                select::select(cx, props).0
            },
            None,
            DialogOptions::new(DialogSize::Large).key("side.subagents"),
        );
    }

    /// The focused pane's session when it shares the main connection, so the top tab strip follows it.
    pub fn focused_main_session(&self) -> Option<SessionID> {
        if !self.0.open.get() {
            return None;
        }
        let pane = self.focused_pane()?;
        if *pane.target.borrow() != Target::Main {
            return None;
        }
        pane.session.borrow().clone()
    }

    fn move_focus(&self, tui: &Rc<Tui>, delta: isize) {
        let count = self.0.panes.borrow().len();
        if count == 0 {
            return;
        }
        let current = self.0.focus.get() as isize;
        let next = (current + delta).rem_euclid(count as isize) as usize;
        self.focus_index(tui, next);
    }

    fn move_pane(&self, tui: &Rc<Tui>, delta: isize) {
        let count = self.0.panes.borrow().len();
        if count < 2 {
            return;
        }
        let current = self.0.focus.get() as isize;
        let other = (current + delta).rem_euclid(count as isize) as usize;
        if current as usize != other {
            self.0.panes.borrow_mut().swap(current as usize, other);
            self.layout(tui);
            self.focus_index(tui, other);
            self.persist();
        }
    }

    fn open(self: &SideView, tui: &Rc<Tui>) {
        if self.0.open.get() {
            self.focus_index(tui, self.0.focus.get());
            return;
        }
        self.ensure_loaded(tui);
        self.0.open.set(true);
        if let Some(overlay) = self.0.overlay.borrow().as_ref() {
            overlay.root.visible(true);
        }
        self.layout(tui);
        self.paint(tui);
        let panes = self.0.panes.borrow().clone();
        for pane in &panes {
            self.render_pane(tui, pane);
        }
        self.focus_index(tui, self.0.focus.get());
        tui.app.request_redraw();
    }

    fn close(self: &SideView, tui: &Rc<Tui>) {
        if !self.0.open.replace(false) {
            return;
        }
        if let Some(overlay) = self.0.overlay.borrow().as_ref() {
            overlay.root.visible(false);
        }
        // Leaving Side View lands on the focused pane's chat, as closing a browser split keeps that tab.
        if let Some(id) = self.focused_main_session()
            && !matches!(&*tui.route(), Route::Session { id: current } if *current == id)
        {
            tui.navigate(Route::Session { id });
        }
        if let Some(textarea) = tui.textarea.borrow().clone() {
            tui.app.focus(&textarea);
        } else {
            crate::frame::focus_session(tui);
        }
        tui.app.request_redraw();
    }

    fn toggle(self: &SideView, tui: &Rc<Tui>) {
        if self.0.open.get() {
            self.close(tui);
        } else {
            self.open(tui);
        }
    }

    pub fn restyle(&self, tui: &Tui) {
        let panes = self.0.panes.borrow().clone();
        for pane in &panes {
            pane.rendered.borrow_mut().take();
            self.render_pane(tui, pane);
        }
        self.paint(tui);
    }

    fn paint(&self, tui: &Tui) {
        let theme = tui.page();
        let overlay = self.0.overlay.borrow().clone();
        let Some(overlay) = overlay else { return };
        overlay.root.bg(theme.background.base);
        overlay.content.bg(theme.background.base);
        overlay.hints.fg(theme.text.muted).set_text(self.hints(tui, &theme));
    }

    fn hints(&self, _tui: &Tui, _theme: &Theme) -> String {
        let mode = self.0.layout_mode.get().label();
        format!(
            "Side View · {mode} layout · alt+←/→ focus · alt+↑ chat · alt+↓ server · alt+g subagents · alt+n new · alt+t temp · alt+w close · alt+s layout · esc stop · F6 back"
        )
    }

    fn cycle_layout(&self, tui: &Rc<Tui>) {
        self.0.layout_mode.set(self.0.layout_mode.get().next());
        self.layout(tui);
        self.paint(tui);
        tui.app.request_redraw();
    }

    fn layout(&self, tui: &Rc<Tui>) {
        let Some(overlay) = self.0.overlay.borrow().as_ref().cloned() else { return };
        overlay.content.clear();
        let panes = self.0.panes.borrow().clone();
        let count = panes.len();
        let columns = match self.0.layout_mode.get() {
            LayoutMode::Auto => match count {
                0 | 1 => 1,
                2 | 3 => count,
                4 => 2,
                _ => 3,
            },
            LayoutMode::Columns => count.max(1),
            LayoutMode::Stacked => 1,
        };
        for chunk in panes.chunks(columns) {
            let row = View::new(&tui.app)
                .row()
                .grow(1.0)
                .basis(Length::Auto)
                .min_width(0)
                .min_height(0)
                .gap(2);
            for pane in chunk {
                row.add(&pane.root);
            }
            overlay.content.add(&row);
        }
        tui.app.request_redraw();
    }

    fn status(&self, tui: &Rc<Tui>, message: &SideStatus) {
        let Some(pane) = self.pane_by_id(message.pane) else { return };
        let became_online = pane.link.replace(message.link.clone()) != Link::Online
            && message.link == Link::Online;
        if became_online {
            self.sync_pane(tui, &pane);
        }
        self.render_pane(tui, &pane);
    }

    fn schedule_render(&self, tui: &Rc<Tui>, pane_id: u64) {
        if !self.0.open.get() {
            return;
        }
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        if pane.dirty.replace(true) {
            return;
        }
        let weak = tui.weak();
        tui.app.defer(move |_| {
            let Some(tui) = weak.upgrade() else { return };
            let Some(pane) = tui.side_view.pane_by_id(pane_id) else { return };
            pane.dirty.set(false);
            if tui.side_view.active() {
                tui.side_view.render_pane(&tui, &pane);
            }
        });
    }

    fn render_pane(&self, tui: &Tui, pane: &Rc<SidePane>) {
        let theme = tui.page();
        let index = self
            .0
            .panes
            .borrow()
            .iter()
            .position(|candidate| candidate.id == pane.id)
            .unwrap_or(0);
        let active = self.0.open.get()
            && self
                .focused_pane()
                .is_some_and(|focused| focused.id == pane.id);
        let link = pane.link.borrow().clone();
        let session = pane.session.borrow().clone();
        let data = pane.data.borrow().clone();
        let label = pane.label.borrow().clone();
        let temporary = pane.temporary.get();
        let ro: SideViewSettings = tui.ro.settings().side_view;
        let info: Option<SessionInfo> = match (&link, &session, &data) {
            (Link::Online, Some(session), Some(data)) => data.read(|state| state.session(session).cloned()),
            _ => None,
        };
        let running = match (&link, &session, &data) {
            (Link::Online, Some(session), Some(data)) => {
                data.read(|state| state.status(session) == SessionStatus::Running)
            }
            _ => false,
        };

        // --- Header: OpenCode-style flat tab strip item ---
        let header_bg = if active {
            theme.decrease(&theme.background.raised.base, 1)
        } else {
            theme.background.base
        };
        pane.header.bg(header_bg);
        let number = format!("{} ", index + 1);
        let title_text = match (&link, &session, &info) {
            (Link::Online, Some(_), Some(info)) => info
                .title
                .clone()
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| crate::dialogs::session_list::title(info)),
            (Link::Offline(_), _, _) => "Offline".to_owned(),
            (Link::Connecting, _, _) => "Connecting…".to_owned(),
            (Link::Online, Some(session), None) => session.0.clone(),
            (Link::Online, None, _) => "New chat".to_owned(),
        };
        let mut title_spans: Vec<Span> = vec![
            number.fg(if active {
                theme.accent().step(200)
            } else {
                theme.text.muted
            }),
            title_text.fg(if active {
                theme.text.base
            } else {
                theme.text.muted
            }),
        ];
        if active {
            title_spans = title_spans
                .into_iter()
                .map(|span| span.bold())
                .collect();
        }
        if temporary {
            title_spans.push(Span::raw(" "));
            title_spans.push(Span::styled(
                " temp ",
                Style::new()
                    .bg(theme.text.feedback.warning.base)
                    .fg(theme.background.base)
                    .bold(),
            ));
        }
        pane.header_title.set_text(title_spans);
        let (dot, dot_color) = match &link {
            Link::Online if running => ("◌", theme.accent().step(200)),
            Link::Online => ("●", theme.text.feedback.success.base),
            Link::Connecting => ("◌", theme.text.muted),
            Link::Offline(_) => ("○", theme.text.feedback.error.base),
        };
        let status_extra = match &link {
            Link::Online if running => "working".to_owned(),
            Link::Online => "online".to_owned(),
            Link::Connecting => "connecting".to_owned(),
            Link::Offline(error) => truncate(error, 28),
        };
        pane.header_status
            .set_text(format!("{dot} {} · {}", label, status_extra))
            .fg(dot_color);

        // --- Composer ---
        let composer_bg = theme.decrease(&theme.background.raised.base, 1);
        let agent_color = session
            .as_ref()
            .and_then(|session| data.as_ref().map(|data| (session, data)))
            .and_then(|(_session, data)| {
                let agent = info
                    .as_ref()
                    .and_then(|info| info.agent.as_ref().map(|agent| agent.0.clone()))
                    .unwrap_or_else(|| "build".to_owned());
                data.read(|state| {
                    let location = opencode_store::location::Location::from(&info.as_ref()?.location);
                    let catalog = crate::prompt::metadata::Catalog::read(state, &location)?;
                    catalog.color(&theme, &agent)
                })
            })
            .unwrap_or_else(|| theme.accent().step(200));
        let border = if active {
            agent_color
        } else {
            theme.border.base
        };
        pane.composer_frame.border_color(border);
        pane.composer_bottom.border_color(border);
        pane.composer_body.bg(composer_bg);
        pane.composer_edge.border_color(composer_bg);
        pane.prompt
            .colors(theme.text.base, composer_bg)
            .focused_colors(theme.text.base, composer_bg)
            .placeholder_color(theme.text.muted)
            .cursor_color(theme.text.base);
        let placeholder = match (&link, &session) {
            (Link::Online, Some(_)) => {
                let example = PLACEHOLDERS[(index + (pane.id as usize)) % PLACEHOLDERS.len()];
                format!("Ask anything… \"{example}\"")
            }
            (Link::Online, None) => "Choose a chat with alt+↑, or alt+t for a temporary one…".to_owned(),
            (Link::Connecting, _) => "Connecting…".to_owned(),
            (Link::Offline(_), _) => "Server offline…".to_owned(),
        };
        pane.prompt.placeholder(placeholder);

        // Metadata line inside the composer, as the real prompt shows it.
        let mut meta_spans: Vec<Span> = Vec::new();
        if let Some(info) = &info {
            let agent = info
                .agent
                .as_ref()
                .map(|agent| agent.0.clone())
                .unwrap_or_else(|| "build".to_owned());
            meta_spans.push(agent.fg(agent_color));
            if let Some(model) = &info.model {
                let (model_name, provider_name) = data
                    .as_ref()
                    .and_then(|data| {
                        data.read(|state| {
                            let location = opencode_store::location::Location::from(&info.location);
                            let catalog = crate::prompt::metadata::Catalog::read(state, &location)?;
                            Some(catalog.labels(Some(&crate::prompt::metadata::Choice {
                                provider_id: model.provider_id.0.clone(),
                                model_id: model.id.clone(),
                                variant: model.variant.clone(),
                            })))
                        })
                    })
                    .unwrap_or_else(|| (model.id.clone(), model.provider_id.0.clone()));
                meta_spans.push(" · ".fg(theme.text.muted));
                meta_spans.push(model_name.fg(theme.text.base));
                meta_spans.push(" ".fg(Color::TRANSPARENT));
                meta_spans.push(provider_name.fg(theme.text.muted));
                if let Some(variant) = &model.variant {
                    meta_spans.push(" · ".fg(theme.text.muted));
                    meta_spans.push(
                        variant
                            .clone()
                            .fg(theme.text.feedback.warning.base)
                            .bold(),
                    );
                }
            }
            if running {
                meta_spans.push("  ".fg(Color::TRANSPARENT));
                meta_spans.push("working…".fg(theme.accent().step(200)));
            }
        } else if session.is_none() && link == Link::Online {
            meta_spans.push("no chat selected".fg(theme.text.muted));
        }
        pane.meta.set_text(meta_spans);

        // --- Permission bar ---
        let request: Option<PermissionRequest> = match (&link, &session, &data) {
            (Link::Online, Some(session), Some(data)) => {
                data.read(|state| {
                    state
                        .permissions(session)
                        .first()
                        .map(|request| (*request).clone())
                })
            }
            _ => None,
        };
        match &request {
            Some(request) => {
                let resources = request.resources.join(" ");
                let label = if resources.is_empty() {
                    request.action.clone()
                } else {
                    format!("{} {}", request.action, truncate(&resources, 80))
                };
                pane.permission_text.set_text(format!(
                    "⚠ {label} · y allow once · a always · n reject"
                ));
                pane.permission.visible(true);
            }
            None => {
                pane.permission.visible(false);
            }
        }

        // --- Context / usage footer, like the main prompt footer ---
        let messages: Vec<SessionMessageInfo> = match (&link, &session, &data) {
            (Link::Online, Some(session), Some(data)) => {
                data.read(|state| state.messages(session).to_vec())
            }
            _ => Vec::new(),
        };
        pane.footer_row.visible(ro.context_indicator);
        if ro.context_indicator {
            let summary = match (&link, &session, &data) {
                (Link::Online, Some(session), Some(data)) => data.read(|state| {
                    let info = state.session(session)?;
                    let location = opencode_store::location::Location::from(&info.location);
                    let models = state.location(Some(&location)).and_then(|data| data.model.clone());
                    let boundary = info.revert.as_ref().map(|revert| revert.message_id.0.clone());
                    let messages = state.messages(session);
                    let (usage, _) = crate::plugins::sidebar_context::usage(
                        messages,
                        models.as_deref(),
                        boundary.as_deref(),
                    );
                    let cost = state.cost(session);
                    let agents = state.family(session).len().saturating_sub(1);
                    Some((usage, cost, agents))
                }),
                _ => None,
            };
            let mut spans: Vec<Span> = Vec::new();
            if let Some((usage, cost, agents)) = summary {
                if let Some(usage) = usage {
                    let percent = usage.percent.unwrap_or(0).clamp(0, 100);
                    let filled = ((percent as f64 / 25.0).round() as usize).min(RING.len() - 1);
                    let color = if percent >= FULL_CONTEXT {
                        theme.text.feedback.error.base
                    } else if percent >= NEAR_CONTEXT {
                        theme.text.feedback.warning.base
                    } else {
                        theme.text.muted
                    };
                    if usage.percent.is_some() {
                        spans.push(format!("{} {percent}%", RING[filled]).fg(color));
                        spans.push("  ".fg(Color::TRANSPARENT));
                    } else {
                        spans.push(format!("{} ", RING[0]).fg(theme.text.muted));
                    }
                    spans.push(
                        format!(
                            "{} tokens",
                            crate::plugins::sidebar_context::grouped(usage.tokens)
                        )
                        .fg(theme.text.muted),
                    );
                    if let Some(line) = crate::plugins::sidebar_context::cache_line(usage) {
                        spans.push("  ".fg(Color::TRANSPARENT));
                        spans.push(line.fg(theme.text.muted));
                    }
                }
                if cost.is_finite() && cost > 0.0 {
                    if !spans.is_empty() {
                        spans.push("  ".fg(Color::TRANSPARENT));
                    }
                    spans.push(crate::plugins::sidebar_context::money(cost).fg(theme.text.muted));
                }
                if agents > 0 {
                    if !spans.is_empty() {
                        spans.push("  ".fg(Color::TRANSPARENT));
                    }
                    spans.push(format!("{agents} agents").fg(theme.text.muted));
                }
            }
            pane.footer.set_text(spans);
        }

        // --- Transcript ---
        let timestamp_mode = ro.timestamp_mode();
        let mut hasher = DefaultHasher::new();
        session.as_ref().map(|id| id.0.as_str()).hash(&mut hasher);
        link_signature(&link).hash(&mut hasher);
        messages
            .iter()
            .map(|message| serde_json::to_string(message).unwrap_or_default())
            .collect::<Vec<_>>()
            .hash(&mut hasher);
        let signature = hasher.finish();
        if pane.rendered.borrow().as_ref() == Some(&signature) {
            return;
        }
        pane.rendered.replace(Some(signature));
        pane.transcript.clear();
        if messages.is_empty() {
            let (text, color) = match (&link, &session) {
                (Link::Offline(error), _) => (
                    format!("Server unavailable — {error}. Press alt+↓ to choose another server."),
                    theme.text.feedback.error.base,
                ),
                (Link::Connecting, _) => ("Connecting…".to_owned(), theme.text.muted),
                (Link::Online, None) => (
                    "No chat selected. Press alt+↑ to pick a saved chat, or alt+t to start a temporary one.".to_owned(),
                    theme.text.muted,
                ),
                (Link::Online, Some(_)) => (
                    "No messages yet. Write below to start the conversation.".to_owned(),
                    theme.text.muted,
                ),
            };
            pane.transcript.add(
                &View::new(&tui.app)
                    .padding_edge(Edge::Left, 3)
                    .child(&Text::new(&tui.app, text).fg(color).wrap(WrapMode::Word)),
            );
        } else {
            for message in &messages {
                render_message(tui, pane, &theme, message, agent_color, timestamp_mode);
            }
        }
        pane.scroll.scroll_to_bottom();
    }

    fn permission_key(&self, tui: &Rc<Tui>, key: &KeyEvent) -> bool {
        let Some(pane) = self.focused_pane() else { return false };
        let (Some(data), Some(session)) = (pane.data.borrow().clone(), pane.session.borrow().clone()) else {
            return false;
        };
        let request = data.read(|state| {
            state
                .permissions(&session)
                .first()
                .map(|request| (*request).clone())
        });
        let Some(request) = request else { return false };
        let decision = if key.matches("y") || matches!(key.code, KeyCode::Enter) {
            PermissionReply::Once
        } else if key.matches("a") {
            PermissionReply::Always
        } else if key.matches("n") || key.matches("escape") {
            PermissionReply::Reject
        } else {
            return false;
        };
        let input = PermissionReplyInput {
            session_id: session,
            request_id: request.id.clone(),
            decision,
            message: None,
        };
        tui.app.spawn(data.permission_reply(input), bind!(tui, |tui, _, result| {
            if let Err(error) = result {
                tui.toasts.error(error.to_string());
            }
        }));
        true
    }

    fn interrupt(&self, tui: &Rc<Tui>) {
        let Some(pane) = self.focused_pane() else { return };
        let (Some(data), Some(session)) = (pane.data.borrow().clone(), pane.session.borrow().clone()) else {
            return;
        };
        if data.read(|state| state.status(&session) != SessionStatus::Running) {
            return;
        }
        let client = data.client().clone();
        let input = SessionInterruptInput { session_id: session, resume: Some(true) };
        tui.app.spawn(
            async move {
                let _ = client.session_interrupt(&input).await;
                Ok::<_, String>(())
            },
            |_, _| {},
        );
    }

    fn submit(self: &SideView, tui: &Rc<Tui>) {
        let Some(pane) = self.focused_pane() else { return };
        let Some(data) = pane.data.borrow().clone() else {
            tui.toasts.show(ToastOptions::new(Variant::Info, "Still connecting to the server…"));
            return;
        };
        let Some(session) = pane.session.borrow().clone() else {
            self.choose_chat(tui);
            return;
        };
        let text = pane.prompt.text();
        if text.trim().is_empty() {
            return;
        }
        pane.prompt.set_text("");
        let input = SessionPromptInput { session_id: session, text, ..SessionPromptInput::default() };
        let task = data.prompt(Prompt { input, gate: None, prepare: None });
        tui.app.spawn(task, bind!(tui, |tui, _, result| {
            if let Err(error) = result {
                tui.toasts.error(format!("Failed to send: {error}"));
            }
        }));
    }

    fn choose_server(self: &SideView, tui: &Rc<Tui>) {
        let Some(pane) = self.focused_pane() else { return };
        let pane_id = pane.id;
        let current = pane.target.borrow().clone();
        let profiles = tui
            .paths()
            .and_then(|paths| servers::load(&paths).ok())
            .map(|store| store.profiles)
            .unwrap_or_default();
        let mut options = vec![
            SelectOption::new("This machine", Target::Local)
                .category("Local")
                .footer("local service"),
            SelectOption::new("Main connection", Target::Main)
                .category("Local")
                .footer(
                    tui.startup
                        .args
                        .server_profile
                        .clone()
                        .unwrap_or_else(|| "startup server".to_owned()),
                ),
        ];
        for profile in profiles {
            let description = match profile.kind {
                servers::ProfileKind::Ssh => profile
                    .ssh
                    .as_ref()
                    .map(|ssh| format!("ssh · {}", ssh.target()))
                    .unwrap_or_else(|| "ssh".into()),
                servers::ProfileKind::Direct => format!("url · {}", profile.url),
            };
            let mut option = SelectOption::new(profile.name.clone(), Target::Profile(profile.name))
                .category("Saved servers")
                .footer(description);
            option.current = option.value == current;
            options.push(option);
        }
        for option in &mut options {
            option.current = option.value == current;
        }
        let weak_tui = tui.weak();
        let weak_side = Rc::downgrade(&self.0);
        let on_select: Rc<dyn Fn(&SelectOption<Target>)> = Rc::new(move |option: &SelectOption<Target>| {
            let Some(tui) = weak_tui.upgrade() else { return };
            tui.dialogs.clear();
            let target = option.value.clone();
            let weak_tui = weak_tui.clone();
            let weak_side = weak_side.clone();
            tui.app.defer(move |_| {
                if let (Some(tui), Some(inner)) = (weak_tui.upgrade(), weak_side.upgrade()) {
                    SideView(inner).set_target(&tui, pane_id, target);
                }
            });
        });
        tui.dialogs.replace(
            move |cx| {
                let mut props = SelectProps::new("Servers", options.clone());
                props.description = Some("Choose which server this pane talks to".into());
                props.render_filter = false;
                props.preserve_selection = true;
                props.current = Some(current.clone());
                props.on_select = Some(on_select.clone());
                select::select(cx, props).0
            },
            None,
            DialogOptions::new(DialogSize::Large).key("side.server"),
        );
    }

    fn set_target(self: &SideView, tui: &Rc<Tui>, pane_id: u64, target: Target) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        let old_target = pane.target.borrow().clone();
        if old_target == target {
            self.focus_by_id(tui, pane_id);
            return;
        }
        self.drop_temp_session(tui, &pane);
        pane.target.replace(target.clone());
        pane.label.replace(target.label(tui));
        pane.session.borrow_mut().take();
        pane.temporary.set(false);
        let generation = pane.generation.get() + 1;
        pane.generation.set(generation);
        self.connect(tui, pane, target, generation);
        self.persist();
    }

    fn choose_chat(self: &SideView, tui: &Rc<Tui>) {
        let Some(pane) = self.focused_pane() else { return };
        let Some(data) = pane.data.borrow().clone() else {
            tui.toasts.show(ToastOptions::new(Variant::Info, "Still connecting to the server…"));
            return;
        };
        let client = data.client().clone();
        let pane_id = pane.id;
        let weak = tui.weak();
        tui.app.spawn(
            async move {
                let input = SessionListInput {
                    limit: Some(60),
                    order: Some(SessionListInputOrder::Desc),
                    parent_id: Some(None),
                    archived: Some(false),
                    ..SessionListInput::default()
                };
                let sessions = client
                    .session_list(&input)
                    .await
                    .map(|output| output.data)
                    .unwrap_or_default();
                Ok::<_, String>(sessions)
            },
            move |_cx, result| {
                let Some(tui) = weak.upgrade() else { return };
                if tui.side_view.pane_by_id(pane_id).is_none() {
                    return;
                }
                if let Err(error) = &result {
                    tui.toasts.error(format!("Failed to list chats: {error}"));
                }
                tui.side_view.chat_menu(&tui, pane_id, result.unwrap_or_default());
            },
        );
    }

    fn chat_menu(self: &SideView, tui: &Rc<Tui>, pane_id: u64, sessions: Vec<SessionInfo>) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        let current_session = pane.session.borrow().clone();
        let theme = tui.page();
        let today = crate::dialogs::session_list::date_string(crate::dialogs::session_list::now_ms());
        let mut options = vec![
            {
                let mut option = SelectOption::new(
                    "New saved chat",
                    ChatChoice {
                        id: None,
                        temporary: false,
                        directory: None,
                        title: "New saved chat".into(),
                    },
                )
                .category("New")
                .footer("kept in history");
                option.current = current_session.is_none() && !pane.temporary.get();
                option
            },
            {
                let mut option = SelectOption::new(
                    "New temporary chat",
                    ChatChoice {
                        id: None,
                        temporary: true,
                        directory: None,
                        title: "New temporary chat".into(),
                    },
                )
                .category("New")
                .footer("deleted when this pane or TUI closes");
                option.current = current_session.is_none() && pane.temporary.get();
                option
            },
        ];
        for session in sessions {
            let title = session
                .title
                .clone()
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| crate::dialogs::session_list::title(&session));
            let date = crate::dialogs::session_list::date_string(session.time.updated);
            let category = if date == today { "Today".to_owned() } else { date.clone() };
            let directory = session.location.directory.0.clone();
            let short_dir = short_directory(&directory);
            let mut option = SelectOption::new(
                title.clone(),
                ChatChoice {
                    id: Some(session.id.clone()),
                    temporary: false,
                    directory: Some(directory.clone()),
                    title,
                },
            )
            .category(category)
            .search_text(format!("{} {} {}", option_title(&session), session.id.0, directory));
            option.footer = Some(short_dir);
            let is_current = current_session.as_ref() == Some(&session.id);
            option.current = is_current;
            let color = if is_current {
                theme.accent().step(200)
            } else {
                theme.text.muted
            };
            option.gutter = Some(Rc::new(move |app: &App, _: Color| {
                Text::new(app, if is_current { "●" } else { " " })
                    .fg(color)
                    .as_any()
            }));
            options.push(option);
        }
        let weak_tui = tui.weak();
        let weak_side = Rc::downgrade(&self.0);
        let current_choice = current_session.map(|id| ChatChoice {
            id: Some(id),
            temporary: false,
            directory: None,
            title: String::new(),
        });
        let on_select: Rc<dyn Fn(&SelectOption<ChatChoice>)> = Rc::new(move |option: &SelectOption<ChatChoice>| {
            let Some(tui) = weak_tui.upgrade() else { return };
            tui.dialogs.clear();
            let choice = option.value.clone();
            let weak_tui = weak_tui.clone();
            let weak_side = weak_side.clone();
            tui.app.defer(move |_| {
                if let (Some(tui), Some(inner)) = (weak_tui.upgrade(), weak_side.upgrade()) {
                    SideView(inner).choose_chat_done(&tui, pane_id, choice);
                }
            });
        });
        tui.dialogs.replace(
            move |cx| {
                let mut props = SelectProps::new("Chats", options.clone());
                props.description = Some("Pick a chat for this pane or create a new one".into());
                props.search_in_title = true;
                props.title_placeholder = Some("Search chats".into());
                props.preserve_selection = true;
                props.focus_current = true;
                props.current = current_choice.clone();
                props.on_select = Some(on_select.clone());
                select::select(cx, props).0
            },
            None,
            DialogOptions::new(DialogSize::Large).key("side.chat"),
        );
    }

    fn choose_chat_done(self: &SideView, tui: &Rc<Tui>, pane_id: u64, choice: ChatChoice) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        let Some(id) = choice.id else {
            if pane.data.borrow().is_none() {
                tui.toasts.show(ToastOptions::new(Variant::Info, "Still connecting to the server…"));
                return;
            }
            self.new_chat(tui, &pane, choice.temporary);
            return;
        };
        self.drop_temp_session(tui, &pane);
        crate::tabs::open(tui, id.as_str());
        pane.session.replace(Some(id.clone()));
        pane.temporary.set(false);
        pane.rendered.borrow_mut().take();
        if let Some(directory) = choice.directory {
            pane.directory.replace(directory);
        }
        self.sync_pane(tui, &pane);
        self.render_pane(tui, &pane);
        self.persist();
        if let Some(index) = self.0.panes.borrow().iter().position(|pane| pane.id == pane_id) {
            self.focus_index(tui, index);
        }
        let _ = choice.title;
    }

    fn new_chat(self: &SideView, tui: &Rc<Tui>, pane: &Rc<SidePane>, temporary: bool) {
        let Some(data) = pane.data.borrow().clone() else { return };
        let directory = {
            let current = pane.directory.borrow().clone();
            if current.is_empty() { tui.directory.clone() } else { current }
        };
        self.drop_temp_session(tui, pane);
        let (id, task) = data.session_create(CreateSession {
            location: Some(LocationPublicRef { directory: AbsolutePath(directory) }),
            ..CreateSession::default()
        });
        pane.session.replace(Some(id.clone()));
        pane.temporary.set(temporary);
        pane.rendered.borrow_mut().take();
        let pane_id = pane.id;
        tui.app.spawn(task, bind!(tui, |tui, _, result| {
            let Some(pane) = tui.side_view.pane_by_id(pane_id) else { return };
            match result {
                Ok(info) => {
                    pane.session.replace(Some(info.id.clone()));
                    if !temporary {
                        crate::tabs::open(&tui, info.id.as_str());
                    }
                    pane.rendered.borrow_mut().take();
                    tui.side_view.sync_pane(&tui, &pane);
                    tui.side_view.render_pane(&tui, &pane);
                    tui.side_view.persist();
                }
                Err(error) => {
                    if pane.session.borrow().as_ref() == Some(&id) {
                        pane.session.borrow_mut().take();
                    }
                    tui.toasts.error(format!("Failed to create chat: {error}"));
                    tui.side_view.render_pane(&tui, &pane);
                }
            }
        }));
        self.render_pane(tui, pane);
        self.persist();
        if let Some(index) = self.0.panes.borrow().iter().position(|pane| pane.id == pane_id) {
            self.focus_index(tui, index);
        }
    }

    fn add_pane(self: &SideView, tui: &Rc<Tui>, temporary: bool) {
        if self.0.panes.borrow().len() >= MAX_PANES {
            tui.toasts.show(ToastOptions::new(
                Variant::Warning,
                format!("Side View supports at most {MAX_PANES} panes"),
            ));
            return;
        }
        let target = default_peer(tui);
        let pane = self.create_pane(tui, &target, None, temporary);
        self.0.panes.borrow_mut().push(pane.clone());
        let index = self.0.panes.borrow().len() - 1;
        let generation = pane.generation.get() + 1;
        pane.generation.set(generation);
        self.connect(tui, pane.clone(), target, generation);
        if temporary && pane.data.borrow().is_some() {
            self.new_chat(tui, &pane, true);
        }
        self.layout(tui);
        self.focus_index(tui, index);
        self.persist();
    }

    fn close_pane(self: &SideView, tui: &Rc<Tui>) {
        let index = self.0.focus.get();
        if self.0.panes.borrow().len() <= 1 {
            self.close(tui);
            return;
        }
        let Some(pane) = self.0.panes.borrow().get(index).cloned() else { return };
        self.drop_temp_session(tui, &pane);
        pane.data.borrow_mut().take();
        pane.connection.borrow_mut().take();
        self.0.panes.borrow_mut().remove(index);
        let next = index.min(self.0.panes.borrow().len().saturating_sub(1));
        self.0.focus.set(next);
        self.layout(tui);
        self.focus_index(tui, next);
        self.persist();
    }

    fn drop_temp_session(self: &SideView, tui: &Rc<Tui>, pane: &SidePane) {
        if !pane.temporary.replace(false) {
            return;
        }
        let Some(session) = pane.session.borrow().clone() else { return };
        let Some(data) = pane.data.borrow().clone() else { return };
        let client = data.client().clone();
        tui.app.spawn(
            async move {
                let _ = client
                    .session_remove(&SessionRemoveInput { session_id: session })
                    .await;
                Ok::<_, String>(())
            },
            |_, _| {},
        );
    }

    fn new_temporary(self: &SideView, tui: &Rc<Tui>) {
        self.open(tui);
        self.add_pane(tui, true);
    }

    fn persist(&self) {
        let Some(storage) = self.0.storage.borrow().clone() else { return };
        let panes: Vec<SavedPane> = self
            .0
            .panes
            .borrow()
            .iter()
            .filter(|pane| !pane.temporary.get())
            .map(|pane| SavedPane {
                server: pane.target.borrow().clone(),
                session: pane.session.borrow().as_ref().map(|id| id.0.clone()),
            })
            .collect();
        let value = serde_json::to_value(Saved { panes }).unwrap_or_else(|_| json!({ "panes": [] }));
        self.0.serial.run(move || {
            if let Err(error) = storage.update(STORAGE_KEY, &json!({ "panes": [] }), |root| {
                *root = value;
            }) {
                log::warn!("side view storage: {error}");
            }
        });
    }

    /// Deletes temporary chats when the TUI closes normally (close pane already deletes eagerly).
    pub fn shutdown(&self, tui: &Tui) {
        let mut clients = Vec::new();
        for pane in self.0.panes.borrow().iter() {
            if pane.temporary.get()
                && let (Some(session), Some(data)) = (pane.session.borrow().clone(), pane.data.borrow().clone())
            {
                clients.push((data.client().clone(), session));
            }
        }
        if clients.is_empty() {
            return;
        }
        let runtime = tui.app.runtime().clone();
        let _ = runtime.block_on(async move {
            let _ = tokio::time::timeout(Duration::from_secs(3), async move {
                for (client, session) in clients {
                    let _ = client
                        .session_remove(&SessionRemoveInput { session_id: session })
                        .await;
                }
            })
            .await;
        });
    }
}

fn option_title(session: &SessionInfo) -> String {
    session
        .title
        .clone()
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| crate::dialogs::session_list::title(session))
}

fn link_signature(link: &Link) -> String {
    match link {
        Link::Connecting => "connecting".into(),
        Link::Online => "online".into(),
        Link::Offline(error) => format!("offline:{error}"),
    }
}

fn format_timestamp(mode: TimestampMode, ms: f64) -> Option<String> {
    if ms <= 0.0 || mode == TimestampMode::Off {
        return None;
    }
    let date = opencode_util::time::Zone::Local.at(ms as i64)?;
    match mode {
        TimestampMode::Off => None,
        TimestampMode::Time => Some(format!("{:02}:{:02}", date.hour, date.minute)),
        TimestampMode::Full => Some(format!("{} {:02}:{:02}", date.date, date.hour, date.minute)),
    }
}

/// Finds a child session ID (`ses_…`) inside a tool state/output value.
fn find_session_id(value: &Value) -> Option<SessionID> {
    fn walk(value: &Value) -> Option<String> {
        match value {
            Value::String(text) => {
                let mut rest = text.as_str();
                while let Some(at) = rest.find("ses_") {
                    let candidate = &rest[at..];
                    let token: String = candidate
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                        .collect();
                    if token.len() > 4 {
                        return Some(token);
                    }
                    rest = &candidate[4..];
                }
                None
            }
            Value::Array(items) => items.iter().find_map(walk),
            Value::Object(map) => map.values().find_map(walk),
            _ => None,
        }
    }
    walk(value).map(SessionID)
}

fn render_message(
    tui: &Tui,
    pane: &Rc<SidePane>,
    theme: &Theme,
    message: &SessionMessageInfo,
    agent_color: Color,
    timestamp_mode: TimestampMode,
) {
    let app = &tui.app;
    match message {
        SessionMessageInfo::User(user) => {
            let text = user.text.trim();
            if text.is_empty() {
                return;
            }
            let raised = theme.background.raised.base;
            let body_text = Text::new(app, text).fg(theme.text.base).wrap(WrapMode::Word);
            let mut body = View::new(app)
                .column()
                .shrink(0.0)
                .padding_edge(Edge::Top, 1)
                .padding_edge(Edge::Bottom, 1)
                .padding_edge(Edge::Left, 2)
                .padding_edge(Edge::Right, 2)
                .bg(raised);
            if let Some(stamp) = format_timestamp(timestamp_mode, user.time.created) {
                body = body.child(&Text::new(app, stamp).fg(theme.text.muted).wrap(WrapMode::None));
            }
            body = body.child(&body_text);
            if let Some(files) = user.files.as_ref().filter(|files| !files.is_empty()) {
                let names: Vec<String> = files
                    .iter()
                    .map(|file| {
                        file.name
                            .clone()
                            .unwrap_or_else(|| "attachment".to_owned())
                    })
                    .collect();
                body = body.child(
                    &Text::new(app, format!("files · {}", names.join(", ")))
                        .fg(theme.text.muted)
                        .wrap(WrapMode::None)
                        .truncate(true),
                );
            }
            if let Some(skills) = user.skills.as_ref().filter(|skills| !skills.is_empty()) {
                let names: Vec<String> = skills
                    .iter()
                    .map(|skill| skill.name.as_str().to_owned())
                    .collect();
                body = body.child(
                    &Text::new(app, format!("skills · {}", names.join(", ")))
                        .fg(theme.text.muted)
                        .wrap(WrapMode::None)
                        .truncate(true),
                );
            }
            let row = View::new(app)
                .column()
                .shrink(0.0)
                .border(BorderStyle::Heavy)
                .border_sides(Sides::LEFT)
                .border_color(agent_color)
                .bg(raised)
                .child(&body);
            pane.transcript.add(&row);
        }
        SessionMessageInfo::Assistant(assistant) => {
            let streaming = assistant.time.completed.is_none();
            if !assistant.content.is_empty() || assistant.error.is_some() {
                if let Some(stamp) = format_timestamp(timestamp_mode, assistant.time.created) {
                    pane.transcript.add(
                        &View::new(app).padding_edge(Edge::Left, 3).child(
                            &Text::new(app, stamp).fg(theme.text.muted).wrap(WrapMode::None),
                        ),
                    );
                }
            }
            for item in &assistant.content {
                match item {
                    SessionMessageAssistantContentItem::Text(text) => {
                        let text = text.text.trim();
                        if text.is_empty() {
                            continue;
                        }
                        let markdown = crate::plugins::host::markdown(tui);
                        markdown.set_markdown(text);
                        markdown.streaming(streaming);
                        let body = View::new(app)
                            .padding_edge(Edge::Left, 3)
                            .shrink(0.0)
                            .child(&markdown);
                        pane.transcript.add(&body);
                    }
                    SessionMessageAssistantContentItem::Tool(tool) => {
                        let value = serde_json::to_value(tool).unwrap_or(Value::Null);
                        let status = value
                            .pointer("/state/status")
                            .and_then(Value::as_str)
                            .unwrap_or("running");
                        let (glyph, color) = match status {
                            "completed" => ("✓", theme.text.feedback.success.base),
                            "error" => ("✗", theme.text.feedback.error.base),
                            _ => ("◌", theme.accent().step(200)),
                        };
                        let summary = value
                            .pointer("/state/input")
                            .and_then(Value::as_object)
                            .map(|input| call_summary(&tool.name, input.iter()))
                            .filter(|summary| !summary.is_empty())
                            .unwrap_or_else(|| tool.name.clone());
                        let child_id = if tool.name == "subagent" || tool.name == "task" {
                            find_session_id(&value)
                                .filter(|id| pane.session.borrow().as_ref() != Some(id))
                        } else {
                            None
                        };
                        let mut row = View::new(app)
                            .row()
                            .shrink(0.0)
                            .padding_edge(Edge::Left, 3)
                            .gap(1)
                            .child(&Text::new(app, glyph).fg(color).shrink(0.0))
                            .child(
                                &Text::new(app, summary)
                                    .fg(if status == "error" {
                                        theme.text.feedback.error.base
                                    } else {
                                        theme.text.muted
                                    })
                                    .truncate(true)
                                    .wrap(WrapMode::None)
                                    .min_width(0)
                                    .grow(1.0),
                            );
                        if let Some(stamp) = format_timestamp(timestamp_mode, tool.time.created) {
                            row = row.child(
                                &Text::new(app, stamp)
                                    .fg(theme.text.muted)
                                    .shrink(0.0)
                                    .wrap(WrapMode::None),
                            );
                        }
                        if let Some(child_id) = child_id {
                            let weak = tui.weak();
                            let pane_id = pane.id;
                            row = row.mouse_pointer(MousePointer::POINTER);
                            row.on_mouse(move |_, event: &MouseEvent| {
                                if !matches!(event.kind, MouseEventKind::Up(MouseButton::Left)) {
                                    return;
                                }
                                let Some(tui) = weak.upgrade() else { return };
                                if tui.dialogs.is_open() {
                                    return;
                                }
                                let weak = weak.clone();
                                let id = child_id.clone();
                                tui.app.defer(move |_| {
                                    if let Some(tui) = weak.upgrade() {
                                        tui.side_view.open_session_by_id(&tui, pane_id, id.clone());
                                    }
                                });
                            });
                        }
                        pane.transcript.add(&row);
                    }
                    _ => {}
                }
            }
            if let Some(error) = &assistant.error
                && !error.message.is_empty()
            {
                pane.transcript.add(
                    &View::new(app).padding_edge(Edge::Left, 3).child(
                        &Text::new(app, format!("✗ {}", error.message))
                            .fg(theme.text.feedback.error.base)
                            .wrap(WrapMode::Word),
                    ),
                );
            }
        }
        SessionMessageInfo::Synthetic(message) => {
            let text = message.text.trim();
            if !text.is_empty() {
                let text = match format_timestamp(timestamp_mode, message.time.created) {
                    Some(stamp) => format!("{stamp}  {text}"),
                    None => text.to_owned(),
                };
                pane.transcript.add(
                    &View::new(app).padding_edge(Edge::Left, 3).child(
                        &Text::new(app, text)
                            .fg(theme.text.muted)
                            .wrap(WrapMode::Word),
                    ),
                );
            }
        }
        SessionMessageInfo::System(message) => {
            let text = message.text.trim();
            if !text.is_empty() {
                pane.transcript.add(
                    &View::new(app).padding_edge(Edge::Left, 3).child(
                        &Text::new(app, text)
                            .fg(theme.text.muted)
                            .wrap(WrapMode::Word),
                    ),
                );
            }
        }
        _ => {}
    }
}

fn short_directory(directory: &str) -> String {
    let trimmed = directory.trim_end_matches(['/', '\\']);
    let last = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    if last.is_empty() {
        truncate(directory, 28)
    } else {
        truncate(last, 28)
    }
}

fn target_label_is_local(tui: &Tui, target: &Target) -> bool {
    matches!(target, Target::Main) || (matches!(target, Target::Local) && tui.startup.args.local)
}

fn default_peer(tui: &Tui) -> Target {
    let main_profile = tui.startup.args.server_profile.clone();
    let names: Vec<String> = tui
        .paths()
        .and_then(|paths| servers::load(&paths).ok())
        .map(|store| store.profiles.into_iter().map(|profile| profile.name).collect())
        .unwrap_or_default();
    if let Some(name) = names.into_iter().find(|name| Some(name) != main_profile.as_ref()) {
        return Target::Profile(name);
    }
    // With no other saved profile, share the connection this TUI already has.
    Target::Main
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
