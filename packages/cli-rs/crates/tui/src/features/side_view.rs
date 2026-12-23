//! Side View: several chats side by side (or stacked/grid) in one TUI.
//!
//! Each pane owns its own server connection, event stream and store when it targets a remote
//! profile; panes targeting the main connection or the local service share that client. The
//! layout adapts automatically: columns for 2–3 panes, a 2×2 grid for 4, and 3 columns for 5–6.
//! Panes can also be temporary: their session is deleted when the pane or TUI closes.

use std::sync::Arc;

use opencode_api::client::Client;
use opencode_api::events::{State as EventState, Status as EventStatus};
use opencode_api::generated::{
    AbsolutePath, FileListInput, LocationGetInput, LocationPublicRef, LocationQueryInput, SessionID,
    SessionListInput, SessionListInputOrder, SessionMessageAssistantContentItem, SessionMessageInfo,
    SessionPromptInput, SessionRemoveInput,
};
use opencode_api::transport::Reqwest;
use opencode_local::serial::Serial;
use opencode_local::servers;
use opencode_local::storage::Storage;
use opencode_service::connect::{self, Env, Options as ConnectOptions};
use opencode_store::{CreateSession, Data, Options as StoreOptions, Prompt, Unwoken};
use opencode_tui_ui::keymap::Slash;
use opentui::app::ProxyError;
use serde::{Deserialize, Serialize};

use crate::prelude::*;

pub const COMMAND: &str = "side.view";
pub const TEMP_COMMAND: &str = "side.temp";
const STORAGE_KEY: &str = "side-view";
const MAX_PANES: usize = 6;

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
    arrow: Text,
    meta: Text,
    root: View,
    scroll: ScrollBox,
    transcript: View,
}

#[derive(Clone)]
struct Overlay {
    root: View,
    title: Text,
    hints: Text,
    content: View,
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
    pub fn new(app: &App) -> Self {
        let _ = app;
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
        let title = Text::new(app, "Side View")
            .fg(theme.text.base)
            .bold()
            .truncate(true)
            .wrap(WrapMode::None)
            .shrink(0.0);
        let hints = Text::new(
            app,
            "alt+←/→ focus · alt+↑ chat · alt+↓ server · alt+n chat · alt+t temp · alt+w close · F6 exit",
        )
        .fg(theme.text.muted)
        .truncate(true)
        .wrap(WrapMode::None);
        let top = View::new(app)
            .row()
            .shrink(0.0)
            .height(1)
            .padding_x(1)
            .justify(Justify::SpaceBetween)
            .gap(2)
            .bg(theme.background.raised.base)
            .child(&title)
            .child(&hints);
        let content = View::new(app)
            .column()
            .grow(1.0)
            .basis(Length::Auto)
            .min_height(0)
            .gap(1)
            .padding(1);
        let root = View::new(app)
            .absolute()
            .z_index(1800)
            .position(Edge::Top, 0)
            .position(Edge::Right, 0)
            .position(Edge::Bottom, 0)
            .position(Edge::Left, 0)
            .width(Length::percent(100.0))
            .height(Length::percent(100.0))
            .bg(theme.background.base)
            .visible(false)
            .column()
            .child(&top)
            .child(&content);
        opencode_tui_ui::root::add(app, &root);
        *self.0.overlay.borrow_mut() = Some(Overlay { root, title, hints, content });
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
        let meta = Text::new(app, "◌ connecting…")
            .fg(theme.text.muted)
            .truncate(true)
            .wrap(WrapMode::None)
            .shrink(0.0);
        let transcript = View::new(app)
            .column()
            .shrink(0.0)
            .width(Length::percent(100.0))
            .gap(1)
            .padding_x(1);
        let scroll = ScrollBox::new(app)
            .axes(false, true)
            .scrollbars(false)
            .grow(1.0)
            .min_height(0);
        opencode_tui_ui::scroll::apply(&scroll, crate::dialogs::scroll_config(&tui.settings.info()));
        scroll.add(&transcript);
        let arrow = Text::new(app, "›").fg(theme.text.formfield.focused).shrink(0.0);
        let prompt = Textarea::new(app)
            .mouse_pointer(MousePointer::DEFAULT)
            .min_height(1)
            .max_height(4)
            .grow(1.0)
            .basis(Length::Auto)
            .min_width(0)
            .wrap(WrapMode::Word)
            .placeholder("Message… (enter send · shift+enter newline)")
            .colors(theme.text.base, Color::TRANSPARENT)
            .focused_colors(theme.text.base, Color::TRANSPARENT)
            .placeholder_color(theme.text.muted)
            .cursor_color(theme.text.formfield.focused);
        let input = View::new(app)
            .row()
            .shrink(0.0)
            .gap(1)
            .padding_edge(Edge::Top, 1)
            .padding_x(1)
            .child(&arrow)
            .child(&prompt);
        let root = View::new(app)
            .column()
            .grow(1.0)
            .basis(Length::Auto)
            .min_width(0)
            .min_height(0)
            .bg(theme.background.base)
            .border(BorderStyle::Rounded)
            .border_color(theme.border.base)
            .padding_x(1)
            .child(&meta)
            .child(&scroll)
            .child(&input);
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
        let directory = match target {
            Target::Main | Target::Local if target_label_is_local(tui, target) => tui
                .data
                .read(|state| state.default_location().directory.clone()),
            _ => String::new(),
        };
        let directory = if directory.is_empty() {
            crate::features::location::active(tui).directory
        } else {
            directory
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
            arrow,
            meta,
            root,
            scroll,
            transcript,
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
        if !tui.dialogs.is_open() && !tui.media.viewer_open()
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
        tui.frame.body().visible(false);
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
        tui.frame.body().visible(true);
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
        self.paint(tui);
        let panes = self.0.panes.borrow().clone();
        for pane in &panes {
            self.render_pane(tui, pane);
        }
    }

    fn paint(&self, tui: &Tui) {
        let theme = tui.page();
        let overlay = self.0.overlay.borrow().clone();
        let Some(overlay) = overlay else { return };
        overlay.root.bg(theme.background.base);
        overlay.title.fg(theme.text.base);
        overlay.hints.fg(theme.text.muted);
        overlay.content.bg(theme.background.base);
    }

    fn layout(&self, tui: &Rc<Tui>) {
        let Some(overlay) = self.0.overlay.borrow().as_ref().cloned() else { return };
        overlay.content.clear();
        let panes = self.0.panes.borrow().clone();
        let count = panes.len();
        let columns = match count {
            0 | 1 => 1,
            2 | 3 => count,
            4 => 2,
            _ => 3,
        };
        for chunk in panes.chunks(columns) {
            let row = View::new(&tui.app)
                .row()
                .grow(1.0)
                .basis(Length::Auto)
                .min_width(0)
                .min_height(0)
                .gap(1);
            for pane in chunk {
                row.add(&pane.root);
            }
            overlay.content.add(&row);
        }
        overlay.title.set_text(format!(
            "Side View · {count} chat{}",
            if count == 1 { "" } else { "s" }
        ));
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
        let active = self.0.open.get()
            && self
                .focused_pane()
                .is_some_and(|focused| focused.id == pane.id);
        let link = pane.link.borrow().clone();
        let session = pane.session.borrow().clone();
        let data = pane.data.borrow().clone();
        let label = pane.label.borrow().clone();
        let temporary = pane.temporary.get();
        let (title, meta, status_color) = match (&link, &session, &data) {
            (Link::Online, Some(session), Some(data)) => {
                let info = data.read(|state| state.session(session).cloned());
                let title = info
                    .as_ref()
                    .and_then(|info| {
                        info.title.clone().filter(|title| !title.is_empty()).or_else(|| {
                            Some(crate::dialogs::session_list::title(info))
                        })
                    })
                    .unwrap_or_else(|| session.0.clone());
                let messages = data.read(|state| state.messages(session).len());
                let model = info
                    .as_ref()
                    .and_then(|info| info.model.as_ref())
                    .map(|model| format!("{}/{}", model.provider_id.0, model.id));
                let agent = info.as_ref().and_then(|info| info.agent.as_ref()).map(|agent| agent.0.clone());
                let mut meta = vec!["● online".to_owned()];
                if temporary {
                    meta.insert(0, "TEMP".to_owned());
                }
                if let Some(agent) = agent {
                    meta.push(agent);
                }
                if let Some(model) = model {
                    meta.push(model);
                }
                meta.push(format!("{messages} msg"));
                (title, meta.join(" · "), theme.text.feedback.success.base)
            }
            (Link::Online, None, _) => (
                "no chat selected".to_owned(),
                "● online · alt+↑ choose or create a chat".to_owned(),
                theme.text.feedback.success.base,
            ),
            (Link::Connecting, _, _) => (
                session.as_ref().map(|id| id.0.clone()).unwrap_or_else(|| "connecting".into()),
                "◌ connecting…".to_owned(),
                theme.text.muted,
            ),
            (Link::Offline(error), _, _) => (
                "offline".to_owned(),
                format!("○ offline · {}", truncate(error, 48)),
                theme.text.feedback.error.base,
            ),
            (Link::Online, Some(_), None) => (
                "chat".to_owned(),
                "◌ loading chat…".to_owned(),
                theme.text.muted,
            ),
        };
        let title = format!(
            " {}{} · {} ",
            if temporary { "temp · " } else { "" },
            label,
            truncate(&title, 44)
        );
        pane.root
            .border_color(if active { theme.text.formfield.focused } else { theme.border.base })
            .title(title)
            .title_color(if active { theme.text.formfield.focused } else { theme.text.muted });
        pane.meta.set_text(meta).fg(status_color);
        pane.arrow.fg(if active { theme.text.formfield.focused } else { theme.text.muted });
        pane.prompt
            .colors(theme.text.base, Color::TRANSPARENT)
            .focused_colors(theme.text.base, Color::TRANSPARENT)
            .placeholder_color(theme.text.muted)
            .cursor_color(theme.text.formfield.focused);
        let placeholder = if session.is_some() {
            "Message… (enter send · shift+enter newline)"
        } else {
            "Pick a chat first (alt+↑)"
        };
        pane.prompt.placeholder(placeholder);
        pane.transcript.clear();
        let mut rows = Vec::new();
        if let (Some(session), Some(data)) = (&session, &data) {
            let messages: Vec<SessionMessageInfo> =
                data.read(|state| state.messages(session).iter().rev().take(24).cloned().collect());
            for message in messages.into_iter().rev() {
                rows.extend(message_rows(&message));
            }
        }
        if rows.is_empty() {
            let empty = match (&link, &session) {
                (Link::Online, Some(_)) => "No messages yet. Write below to start.",
                (Link::Online, None) => "No chat open. Press alt+↑ to choose or create one; alt+t starts a temporary chat.",
                (Link::Connecting, _) => "Connecting…",
                (Link::Offline(_), _) => "Server unavailable. Press alt+↓ to choose another server, or alt+↑ to retry.",
            };
            pane.transcript.add(
                &Text::new(&tui.app, empty)
                    .fg(theme.text.muted)
                    .wrap(WrapMode::Word),
            );
        } else {
            for (kind, text) in rows {
                let color = match kind {
                    RowKind::User => theme.text.base,
                    RowKind::Assistant => theme.text.base,
                    RowKind::Tool => theme.text.muted,
                    RowKind::Error => theme.text.feedback.error.base,
                    RowKind::Meta => theme.text.muted,
                };
                let mut widget = Text::new(&tui.app, text).fg(color).wrap(WrapMode::Word);
                if matches!(kind, RowKind::User) {
                    widget = widget.bold();
                }
                pane.transcript.add(&widget);
            }
        }
        pane.scroll.scroll_to_bottom();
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
            SelectOption::new("This machine (local)", Target::Local)
                .description("Local OpenCode service on this machine"),
            SelectOption::new("Main connection", Target::Main)
                .description("The server this TUI started with"),
        ];
        for profile in profiles {
            let description = match profile.kind {
                servers::ProfileKind::Ssh => profile
                    .ssh
                    .as_ref()
                    .map(|ssh| format!("SSH · {}", ssh.target()))
                    .unwrap_or_else(|| "SSH".into()),
                servers::ProfileKind::Direct => format!("URL · {}", profile.url),
            };
            options.push(SelectOption::new(profile.name.clone(), Target::Profile(profile.name)).description(description));
        }
        let weak_tui = tui.weak();
        let weak_side = Rc::downgrade(&self.0);
        let _ = current;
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
                let mut props = SelectProps::new("Server for pane", options.clone());
                props.description = Some("Choose which server this pane talks to".into());
                props.render_filter = false;
                props.on_select = Some(on_select.clone());
                select::select(cx, props).0
            },
            None,
            DialogOptions::new(DialogSize::Medium).key("side.server"),
        );
    }

    fn set_target(self: &SideView, tui: &Rc<Tui>, pane_id: u64, target: Target) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        let old_target = pane.target.borrow().clone();
        let old_label = pane.label.borrow().clone();
        if old_target == target && matches!(target, Target::Main) {
            return;
        }
        if old_label == target.label(tui) && old_target == target {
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
        let directory = pane.directory.borrow().clone();
        let weak = tui.weak();
        tui.app.spawn(
            async move {
                let input = SessionListInput {
                    limit: Some(50),
                    order: Some(SessionListInputOrder::Desc),
                    ..SessionListInput::default()
                };
                let mut sessions = client.session_list(&input).await.map(|output| output.data).unwrap_or_default();
                // If the server returned sessions from many directories, keep the most recent ones; no hard error.
                if sessions.is_empty() && !directory.is_empty() {
                    sessions = Vec::new();
                }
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

    fn chat_menu(self: &SideView, tui: &Rc<Tui>, pane_id: u64, sessions: Vec<opencode_api::generated::SessionInfo>) {
        let mut options = vec![
            SelectOption::new("New temporary chat", ChatChoice {
                id: None,
                temporary: true,
                directory: None,
                title: "New temporary chat".into(),
            })
            .description("Not kept after this pane or TUI closes"),
            SelectOption::new("New chat", ChatChoice {
                id: None,
                temporary: false,
                directory: None,
                title: "New chat".into(),
            })
            .description("Create a new saved session"),
        ];
        for session in sessions {
            let title = session
                .title
                .clone()
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| crate::dialogs::session_list::title(&session));
            options.push(SelectOption::new(title.clone(), ChatChoice {
                id: Some(session.id.clone()),
                temporary: false,
                directory: Some(session.location.directory.0.clone()),
                title,
            })
            .description(format!("{} · {}", session.id.0, session.location.directory.0)));
        }
        let weak_tui = tui.weak();
        let weak_side = Rc::downgrade(&self.0);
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
                props.description = Some("Choose a chat for this pane or start a new one".into());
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
        pane.session.replace(Some(id.clone()));
        pane.temporary.set(false);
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
        let pane_id = pane.id;
        tui.app.spawn(task, bind!(tui, |tui, _, result| {
            let Some(pane) = tui.side_view.pane_by_id(pane_id) else { return };
            match result {
                Ok(info) => {
                    pane.session.replace(Some(info.id.clone()));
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
    if main_profile.is_some() {
        Target::Local
    } else {
        Target::Local
    }
}

#[derive(Clone, Copy)]
enum RowKind {
    User,
    Assistant,
    Tool,
    Error,
    Meta,
}

fn message_rows(message: &SessionMessageInfo) -> Vec<(RowKind, String)> {
    let truncate_text = |text: &str, max: usize| -> String {
        if text.chars().count() <= max {
            text.trim().to_owned()
        } else {
            let mut cut: String = text.chars().take(max).collect();
            cut.push('…');
            cut.trim().to_owned()
        }
    };
    match message {
        SessionMessageInfo::User(user) => {
            let text = truncate_text(&user.text, 4000);
            if text.is_empty() {
                Vec::new()
            } else {
                vec![(RowKind::User, format!("› {text}"))]
            }
        }
        SessionMessageInfo::Synthetic(message) => {
            let text = truncate_text(&message.text, 2000);
            (!text.is_empty()).then(|| vec![(RowKind::Meta, text)]).unwrap_or_default()
        }
        SessionMessageInfo::System(message) => {
            let text = truncate_text(&message.text, 1000);
            (!text.is_empty()).then(|| vec![(RowKind::Meta, text)]).unwrap_or_default()
        }
        SessionMessageInfo::Assistant(message) => {
            let mut rows = Vec::new();
            for item in &message.content {
                match item {
                    SessionMessageAssistantContentItem::Text(text) => {
                        let text = truncate_text(&text.text, 6000);
                        if !text.is_empty() {
                            rows.push((RowKind::Assistant, text));
                        }
                    }
                    SessionMessageAssistantContentItem::Tool(tool) => {
                        let value = serde_json::to_value(tool).unwrap_or(Value::Null);
                        let status = value
                            .pointer("/state/status")
                            .and_then(Value::as_str)
                            .unwrap_or("running");
                        let glyph = match status {
                            "completed" => "✓",
                            "error" => "✗",
                            "streaming" | "running" => "◌",
                            _ => "·",
                        };
                        let summary = tool_summary(value.pointer("/state/input"));
                        let text = match summary {
                            Some(summary) => format!("  {glyph} {} · {summary}", tool.name),
                            None => format!("  {glyph} {}", tool.name),
                        };
                        rows.push((if status == "error" { RowKind::Error } else { RowKind::Tool }, text));
                    }
                    _ => {}
                }
            }
            if let Some(error) = &message.error
                && !error.message.is_empty()
            {
                rows.push((RowKind::Error, format!("! {}", truncate_text(&error.message, 1000))));
            }
            rows
        }
        _ => Vec::new(),
    }
}

fn tool_summary(input: Option<&Value>) -> Option<String> {
    let input = input?;
    let keys = [
        "command", "path", "filePath", "file", "pattern", "url", "query", "description", "prompt",
    ];
    let text = keys
        .iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str))
        .or_else(|| input.as_object()?.values().find_map(Value::as_str))?;
    let text = text.trim().replace('\n', " ");
    let text = truncate(&text, 64);
    (!text.is_empty()).then_some(text)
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
