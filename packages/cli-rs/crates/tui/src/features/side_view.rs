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
//!
//! The focused pane's composer is driven by OpenCode's real keymap: the managed textarea layer
//! supplies `input.*` (Enter submits, Shift/Ctrl/Alt+Enter newlines, editing, undo), slash commands
//! dispatch through `tui.keymap` or `session.command`, real permission prompts are mounted with a
//! scoped store/composer, and reasoning blocks expand like the transcript's. The pane transcript,
//! sidebar, queued list, loop dock and home view are still pane-owned rather than `Session`/`Home`
//! instances, because those views read the single global `Tui.data`/prompt/frame.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use opencode_api::client::Client;
use opencode_api::events::{State as EventState, Status as EventStatus};
use opencode_api::generated::{
    AbsolutePath, CommandInfo, ExperimentalMediaGetInput, ExperimentalSessionWaitInput, FileFindInput,
    FileSystemEntryType, FileListInput, LocationGetInput, LocationPublicRef, LocationQueryInput, MediaHash,
    PromptAgentAttachment, PromptInputFileAttachment, PromptInputSkillAttachment, PromptMention,
    SessionCommandInput, SessionID, SessionInboxCancelInput, SessionInboxDelivery, SessionInboxInfo, SessionInfo,
    SessionInterruptInput, SessionListInput, SessionListInputOrder, SessionMessageAssistant,
    SessionMessageAssistantContentItem, SessionMessageAssistantReasoning, SessionMessageCompaction,
    SessionMessageInfo, SessionMessageShellStatus, SessionMessageUser, SessionMoveInput, SessionPromptInput,
    SessionRemoveInput, SessionRevertClearInput, SessionRevertStageInput, SessionShellInput, SessionUpdateInput,
};
use opencode_api::transport::Reqwest;
use opencode_local::serial::Serial;
use opencode_local::servers;
use opencode_local::storage::Storage;
use opencode_plugin::{Host, SlotInput, slot};
use opencode_service::connect::{self, Env, Options as ConnectOptions};
use opencode_store::location::{Catalog as StoreCatalog, Location};
use opencode_store::{CreateSession, Data, Dirty, Options as StoreOptions, Prompt, SessionStatus, Unwoken};
use opencode_tui_ui::keymap::Slash;
use opencode_tui_ui::prompt::{PromptProps as UiPromptProps, prompt as ui_prompt};
use opencode_tui_ui::tool_info::{call_summary, parse_todos};
use opentui::app::ProxyError;
use opentui::input::Keymap;
use serde::{Deserialize, Serialize};

use crate::features::ro_settings::{SideViewSettings, TimestampMode};
use crate::plugins::host::{changed_for, scoped_host};
use crate::prompt::editor::border_chars;
use crate::prompt::history as prompt_history;
use crate::routes::location_missing::LocationMissing;
use crate::routes::session::form::SessionForms;
use crate::routes::session::loop_dock::LoopDock;
use crate::routes::session::messages::reasoning as real_reasoning;
use crate::routes::session::permission::Permission as SessionPermission;
use crate::routes::session::queued::{PaneTarget, Queued};

use crate::prelude::*;

pub const COMMAND: &str = "side.view";
pub const TEMP_COMMAND: &str = "side.temp";
const STORAGE_KEY: &str = "side-view";
const MAX_PANES: usize = 6;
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

#[derive(Clone)]
enum SlashAction {
    Command { id: String, arguments: bool },
    Server { name: String },
    Mention { insert: String },
    FileMention { insert: String, uri: String, name: String, path: String },
    Directory { path: String },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuMode {
    Slash,
    Mention,
    Directory,
}

#[derive(Clone)]
struct SlashItem {
    name: String,
    display: String,
    description: String,
    action: SlashAction,
}

#[derive(Clone, Copy)]
enum MenuCommand {
    Move(isize),
    Accept,
    Hide,
}

struct SlashMenu {
    root: View,
    body: View,
    items: RefCell<Vec<SlashItem>>,
    selected: Cell<usize>,
    open: Cell<bool>,
    mode: Cell<MenuMode>,
    request: Cell<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SidebarPlace {
    Hidden,
    Docked,
    Overlay,
}

struct PaneSidebar {
    docked: View,
    panel: View,
    overlay: View,
    title: Text,
    content: View,
    footer: View,
    slots: RefCell<Vec<opencode_plugin::SlotMount>>,
    place: Cell<SidebarPlace>,
    placed: Cell<SidebarPlace>,
    open: Cell<bool>,
    built_for: RefCell<Option<(Option<SessionID>, u64, u64)>>,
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
    data_serial: Cell<u64>,
    connection: RefCell<Option<opencode_api::events::Connection>>,
    generation: Cell<u64>,
    dirty: Cell<bool>,
    store_dirty: RefCell<Dirty>,
    prompt: Textarea,
    composer: Rc<RefCell<Option<Textarea>>>,
    header: View,
    header_title: Text,
    header_status: Text,
    meta: Text,
    find_host: View,
    find_input: Textarea,
    find_open: Cell<bool>,
    find_query: RefCell<String>,
    permission_host: View,
    permission: RefCell<Option<SessionPermission>>,
    permission_for: RefCell<Option<(SessionID, u64)>>,
    location_host: View,
    location_missing: RefCell<Option<LocationMissing>>,
    location_checked: RefCell<Option<(SessionID, String, u64, u64)>>,
    menu: SlashMenu,
    host: RefCell<Option<(Option<SessionID>, u64, u64, Rc<dyn Host>)>>,
    queued_host: View,
    queued: RefCell<Option<Queued>>,
    loop_host: View,
    loops: RefCell<Option<LoopDock>>,
    forms_host: View,
    forms: RefCell<Option<SessionForms>>,
    components_for: RefCell<Option<(Option<SessionID>, u64, u64)>>,
    composer_top_host: View,
    composer_top_slot: RefCell<Option<opencode_plugin::SlotMount>>,
    footer_slot_host: View,
    footer_slot: RefCell<Option<opencode_plugin::SlotMount>>,
    sidebar: PaneSidebar,
    shell_mode: Rc<Cell<bool>>,
    history: prompt_history::Cursor,
    draft_for: RefCell<Option<SessionID>>,
    attachments: RefCell<Vec<PromptInputFileAttachment>>,
    file_mentions: RefCell<HashMap<String, (String, String)>>,
    restored_undo: RefCell<Option<String>>,
    attachment_host: View,
    forms_active: Cell<bool>,
    permission_active_prev: Cell<bool>,
    layers: RefCell<Vec<Disposer>>,
    toggles: Rc<RefCell<HashSet<String>>>,
    toggles_rev: Cell<u64>,
    interrupt_armed: Cell<u32>,
    interrupt_timer: Cell<Option<TimerId>>,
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
    /// Per-pane drafts, keyed by session, kept apart from the main prompt's drafts.
    drafts: RefCell<HashMap<SessionID, (String, u32)>>,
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
            drafts: RefCell::default(),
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
                _ => tui.side_view.toggle(&tui),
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
        self.install_pane_keys(tui);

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
    }

    /// Side View's own pane-management chords and interrupt key, in the real keymap. Prompt editing, submit, slash
    /// completion, permissions and the rest come from OpenCode's normal layers.
    fn install_pane_keys(self: &SideView, tui: &Rc<Tui>) {
        let open = Condition::when(bind!(tui.weak(), |tui| tui.side_view.active()
            && !tui.dialogs.is_open()
            && !tui.media.viewer_open()));
        let weak = tui.weak();
        let command = |id: &str, key: &str, run: fn(&SideView, &Rc<Tui>)| {
            let weak = weak.clone();
            TuiCommand::new(id.to_owned(), move |_: Option<&str>, _: Option<&KeyEvent>| {
                if let Some(tui) = weak.upgrade() {
                    run(&tui.side_view, &tui);
                }
            })
            .title(id)
            .group("Side View")
            .bind(Bind::Key(key.to_owned()))
        };
        let mut commands = vec![
            command("side.pane.focus_prev", "alt+left", |side, tui| side.move_focus(tui, -1)),
            command("side.pane.focus_next", "alt+right", |side, tui| side.move_focus(tui, 1)),
            command("side.pane.move_prev", "alt+shift+left", |side, tui| side.move_pane(tui, -1)),
            command("side.pane.move_next", "alt+shift+right", |side, tui| side.move_pane(tui, 1)),
            command("side.pane.chat", "alt+up", |side, tui| side.choose_chat(tui)),
            command("side.pane.server", "alt+down", |side, tui| side.choose_server(tui)),
            command("side.pane.add", "alt+n", |side, tui| side.add_pane(tui, false)),
            command("side.pane.temp", "alt+t", |side, tui| side.add_pane(tui, true)),
            command("side.pane.close", "alt+w", |side, tui| side.close_pane(tui)),
            command("side.pane.layout", "alt+s", |side, tui| side.cycle_layout(tui)),
            command("side.pane.subagents", "alt+g", |side, tui| side.choose_subagent(tui)),
        ];
        // Escape interrupts the focused pane (double press, like the real composer). It is only enabled when no
        // permission dock, completion list, dialog or media viewer owns the key.
        let weak = tui.weak();
        let escape = TuiCommand::new("side.pane.interrupt", move |_: Option<&str>, _: Option<&KeyEvent>| {
            if let Some(tui) = weak.upgrade() {
                tui.side_view.escape(&tui);
            }
        })
        .title("Interrupt Side View pane")
        .group("Side View")
        .bind(Bind::Key("escape".to_owned()))
        .enabled(Condition::when(bind!(tui.weak(), |tui| {
            tui.side_view.active()
                && !tui.dialogs.is_open()
                && !tui.media.viewer_open()
                && !tui.side_view.focused_menu_open()
                && !tui.side_view.focused_permission_active()
        })));
        commands.push(escape);
        match tui.keymap.layer(KeymapLayer::new(commands).priority(2).enabled(open)) {
            Ok(disposer) => self.keep_layer(disposer),
            Err(error) => log::error!("side view pane keymap layer: {error}"),
        }
        // Palette entries (also reachable with ctrl+p / the clickable palette) for every pane action that also has
        // clickable affordances in the pane header, footer, empty state and context menu.
        let active = Condition::when(bind!(tui.weak(), |tui| tui.side_view.active()));
        let weak = tui.weak();
        let palette = |id: &str, title: &str, action: &'static str| {
            let weak = weak.clone();
            TuiCommand::new(id.to_owned(), move |_: Option<&str>, _: Option<&KeyEvent>| {
                if let Some(tui) = weak.upgrade()
                    && let Some(pane) = tui.side_view.focused_pane()
                {
                    tui.side_view.pane_action(&tui, pane.id, action);
                }
            })
            .title(title)
            .group("Side View")
            .bind(Bind::Off)
            .palette()
            .enabled(active.clone())
        };
        let palette_commands = vec![
            palette("side.pane.menu", "Side View: session actions", "menu"),
            palette("side.pane.find", "Side View: find in session", "find"),
            palette("side.pane.sidebar", "Side View: toggle sidebar", "sidebar"),
            palette("side.pane.sidebar_float", "Side View: float sidebar (overlay)", "sidebar_overlay"),
            palette("side.pane.new", "Side View: new saved chat", "new"),
            palette("side.pane.temp", "Side View: new temporary chat", "temp"),
            palette("side.pane.chats", "Side View: choose chat", "chat"),
            palette("side.pane.subagents", "Side View: subagents and sessions", "subagents"),
            palette("side.pane.server", "Side View: choose server", "server"),
            palette("side.pane.copy", "Side View: copy last reply", "messages.copy"),
            palette("side.pane.compact", "Side View: compact session", "session.compact"),
            palette("side.pane.undo", "Side View: undo last prompt", "session.undo"),
            palette("side.pane.redo", "Side View: redo", "session.redo"),
            palette("side.pane.rename", "Side View: rename session", "rename"),
            palette("side.pane.add", "Side View: add pane", "add"),
            palette("side.pane.close", "Side View: close pane", "close"),
            palette("side.pane.layout", "Side View: cycle layout", "layout"),
        ];
        match tui.keymap.layer(KeymapLayer::global(palette_commands).enabled(active)) {
            Ok(disposer) => self.keep_layer(disposer),
            Err(error) => log::error!("side view palette layer: {error}"),
        }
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
        let header_button = |glyph: &str, action: &'static str| {
            let weak = tui.weak();
            let text = Text::new(app, glyph).fg(theme.text.muted).shrink(0.0).wrap(WrapMode::None);
            text.mouse_pointer(MousePointer::POINTER).on_click(move |_, _| {
                if let Some(tui) = weak.upgrade() {
                    tui.side_view.pane_action(&tui, id, action);
                }
            });
            text
        };
        let subagents_button = header_button("⇄", "subagents");
        let find_button = header_button("⌕", "find");
        let sidebar_button = header_button("☰", "sidebar");
        let menu_button = header_button("⋯", "menu");
        let header = View::new(app)
            .row()
            .shrink(0.0)
            .height(1)
            .padding_x(1)
            .gap(2)
            .justify(Justify::SpaceBetween)
            .child(&header_title)
            .child(
                &View::new(app)
                    .row()
                    .gap(1)
                    .shrink(0.0)
                    .child(&subagents_button)
                    .child(&find_button)
                    .child(&sidebar_button)
                    .child(&menu_button)
                    .child(&header_status),
            );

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

        let find_label = Text::new(app, "Find").fg(theme.text.muted).wrap(WrapMode::None).shrink(0.0);
        let find_input = Textarea::new(app)
            .set_keymap(Keymap::new())
            .mouse_pointer(MousePointer::DEFAULT)
            .min_height(1)
            .max_height(1)
            .grow(1.0)
            .basis(Length::Auto)
            .min_width(0)
            .wrap(WrapMode::None)
            .placeholder("Filter transcript…")
            .colors(theme.text.base, theme.background.base)
            .focused_colors(theme.text.base, theme.background.base)
            .placeholder_color(theme.text.muted)
            .cursor_color(theme.text.base);
        let find_change_weak = tui.weak();
        find_input.on_change(move |_, text| {
            if let Some(tui) = find_change_weak.upgrade() {
                tui.side_view.find_changed(&tui, id, text);
            }
        });
        let find_submit_weak = tui.weak();
        find_input.on_submit(move |_, _| {
            if let Some(tui) = find_submit_weak.upgrade() {
                tui.side_view.close_find(&tui, id);
            }
        });
        let find_host = View::new(app)
            .row()
            .shrink(0.0)
            .height(1)
            .padding_x(1)
            .gap(1)
            .visible(false)
            .child(&find_label)
            .child(&find_input);

        // Real permission dock (scoped to this pane's store/composer), forms, queued dock, loop dock, composer-top
        // slots, prompt footer slots and sidebar.
        let permission_host = View::new(app).column().shrink(0.0);
        let location_host = View::new(app).column().shrink(0.0);
        let queued_host = View::new(app).column().shrink(0.0);
        let loop_host = View::new(app).column().shrink(0.0);
        let forms_host = View::new(app).column().shrink(0.0);
        let composer_top_host = View::new(app).column().shrink(0.0);
        let footer_slot_host = View::new(app).column().shrink(0.0);

        let sidebar_title = Text::new(app, "")
            .bold()
            .truncate(true)
            .wrap(WrapMode::None)
            .grow(1.0)
            .min_width(0);
        let sidebar_close = Text::new(app, "✕").fg(theme.text.muted).shrink(0.0).wrap(WrapMode::None);
        let sidebar_close_weak = tui.weak();
        sidebar_close.mouse_pointer(MousePointer::POINTER).on_click(move |_, _| {
            if let Some(tui) = sidebar_close_weak.upgrade() {
                tui.side_view.pane_action(&tui, id, "sidebar_close");
            }
        });
        let sidebar_content = View::new(app).column().shrink(0.0).gap(1).padding_edge(Edge::Right, 1);
        let sidebar_scroll = ScrollBox::new(app).axes(false, true).scrollbars(false).grow(1.0).min_height(0);
        opencode_tui_ui::scroll::apply(&sidebar_scroll, crate::dialogs::scroll_config(&tui.settings.info()));
        sidebar_scroll.add(&sidebar_content);
        let sidebar_footer = View::new(app).column().shrink(0.0).gap(1).padding_edge(Edge::Top, 1);
        let sidebar_panel = View::new(app)
            .column()
            .height(Length::percent(100.0))
            .width(38)
            .min_width(0)
            .min_height(0)
            .shrink(0.0)
            .basis(Length::Auto)
            .padding_x(2)
            .padding_edge(Edge::Top, 1)
            .bg(theme.background.raised.base)
            .border_sides(Sides::LEFT)
            .border_color(theme.border.base)
            .child(
                &View::new(app)
                    .row()
                    .gap(1)
                    .shrink(0.0)
                    .padding_edge(Edge::Right, 2)
                    .padding_edge(Edge::Bottom, 1)
                    .child(&sidebar_title)
                    .child(&sidebar_close),
            )
            .child(&sidebar_scroll)
            .child(&sidebar_footer);
        let sidebar_docked = View::new(app)
            .column()
            .shrink(0.0)
            .width(38)
            .min_width(0)
            .min_height(0)
            .visible(false);
        let sidebar_overlay = View::new(app)
            .absolute()
            .z_index(30)
            .position(Edge::Top, 0)
            .position(Edge::Right, 0)
            .position(Edge::Bottom, 0)
            .position(Edge::Left, 0)
            .width(Length::percent(100.0))
            .height(Length::percent(100.0))
            .row()
            .justify(Justify::End)
            .bg(Color::rgba(0, 0, 0, 70))
            .visible(false);
        let overlay_weak = tui.weak();
        sidebar_overlay.on_mouse(move |_, event: &MouseEvent| {
            if !matches!(event.kind, MouseEventKind::Up(MouseButton::Left)) {
                return;
            }
            let Some(tui) = overlay_weak.upgrade() else { return };
            let Some(pane) = tui.side_view.pane_by_id(id) else { return };
            if f64::from(event.x) >= pane.sidebar.panel.rect().screen_x {
                return;
            }
            tui.side_view.pane_action(&tui, id, "sidebar_close");
        });

        let menu_body = View::new(app).column().shrink(0.0);
        let menu_root = View::new(app)
            .column()
            .shrink(0.0)
            .visible(false)
            .border_sides(Sides::LEFT)
            .border_chars(Some(border_chars('┃', '╹', ' ')))
            .border_color(theme.border.base)
            .padding_x(1)
            .child(&menu_body);

        let composer_bg = theme.decrease(&theme.background.raised.base, 1);
        let prompt = Textarea::new(app)
            .mouse_pointer(MousePointer::DEFAULT)
            .set_keymap(Keymap::new())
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
        let submit_weak = tui.weak();
        prompt.on_submit(move |_, _| {
            if let Some(tui) = submit_weak.upgrade() {
                tui.side_view.submit_pane(&tui, id, SessionInboxDelivery::Steer);
            }
        });
        let change_weak = tui.weak();
        prompt.on_change(move |_, text| {
            if let Some(tui) = change_weak.upgrade() {
                tui.side_view.text_changed(&tui, id, text);
            }
        });
        let attachment_host = View::new(app).row().shrink(0.0).gap(1).padding_edge(Edge::Top, 1);
        let meta = Text::new(app, "").truncate(true).wrap(WrapMode::None).grow(1.0).min_width(0);
        let send_button = Text::new(app, "↑ send").fg(theme.accent().step(200)).shrink(0.0).wrap(WrapMode::None);
        let send_weak = tui.weak();
        send_button.mouse_pointer(MousePointer::POINTER).on_click(move |_, _| {
            if let Some(tui) = send_weak.upgrade() {
                tui.side_view.submit_pane(&tui, id, SessionInboxDelivery::Steer);
            }
        });
        let meta_menu = Text::new(app, "⋯").fg(theme.text.muted).shrink(0.0).wrap(WrapMode::None);
        let meta_menu_weak = tui.weak();
        meta_menu.mouse_pointer(MousePointer::POINTER).on_click(move |_, _| {
            if let Some(tui) = meta_menu_weak.upgrade() {
                tui.side_view.pane_action(&tui, id, "menu");
            }
        });
        let meta_row = View::new(app)
            .row()
            .gap(1)
            .shrink(0.0)
            .padding_edge(Edge::Top, 1)
            .child(&meta)
            .child(&send_button)
            .child(&meta_menu);
        let composer_body = View::new(app)
            .column()
            .grow(1.0)
            .basis(Length::Auto)
            .shrink(0.0)
            .padding_edge(Edge::Left, 2)
            .padding_edge(Edge::Right, 2)
            .padding_edge(Edge::Top, 1)
            .child(&prompt)
            .child(&attachment_host)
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

        let body = View::new(app)
            .column()
            .grow(1.0)
            .basis(Length::Auto)
            .min_width(0)
            .min_height(0)
            .bg(theme.background.base)
            .padding_edge(Edge::Left, 1)
            .padding_edge(Edge::Right, 1)
            .child(&header)
            .child(&find_host)
            .child(&scroll)
            .child(&queued_host)
            .child(&loop_host)
            .child(&forms_host)
            .child(&location_host)
            .child(&permission_host)
            .child(&menu_root)
            .child(&composer_top_host)
            .child(&composer)
            .child(&footer_slot_host)
            .child(&footer_row);
        let root = View::new(app)
            .row()
            .grow(1.0)
            .basis(Length::Auto)
            .min_width(0)
            .min_height(0)
            .bg(theme.background.base)
            .child(&body)
            .child(&sidebar_docked)
            .child(&sidebar_overlay);

        let weak = tui.weak();
        body.on_mouse(move |_, event: &MouseEvent| {
            let Some(tui) = weak.upgrade() else { return };
            if tui.dialogs.is_open() {
                return;
            }
            match event.kind {
                MouseEventKind::Down(MouseButton::Left) => tui.side_view.focus_by_id(&tui, id),
                MouseEventKind::Down(MouseButton::Right) => {
                    tui.side_view.focus_by_id(&tui, id);
                    tui.side_view.open_pane_menu(&tui, id);
                }
                _ => {}
            }
        });
        let directory = if target_label_is_local(tui, target) {
            let active = crate::features::location::active(tui).directory;
            if active.is_empty() { tui.directory.clone() } else { active }
        } else {
            crate::features::location::active(tui).directory
        };
        let pane = Rc::new(SidePane {
            id,
            target: RefCell::new(target.clone()),
            label: RefCell::new(target.label(tui)),
            link: RefCell::new(Link::Connecting),
            session: RefCell::new(session),
            temporary: Cell::new(temporary),
            directory: RefCell::new(directory),
            data: RefCell::default(),
            data_serial: Cell::new(0),
            connection: RefCell::default(),
            generation: Cell::new(0),
            dirty: Cell::new(false),
            store_dirty: RefCell::default(),
            composer: Rc::new(RefCell::new(Some(prompt.clone()))),
            prompt,
            header,
            header_title,
            header_status,
            meta,
            find_host,
            find_input,
            find_open: Cell::new(false),
            find_query: RefCell::default(),
            permission_host,
            permission: RefCell::default(),
            permission_for: RefCell::default(),
            location_host,
            location_missing: RefCell::default(),
            location_checked: RefCell::default(),
            menu: SlashMenu {
                root: menu_root,
                body: menu_body,
                items: RefCell::default(),
                selected: Cell::new(0),
                open: Cell::new(false),
                mode: Cell::new(MenuMode::Slash),
                request: Cell::new(0),
            },
            host: RefCell::default(),
            queued_host,
            queued: RefCell::default(),
            loop_host,
            loops: RefCell::default(),
            forms_host,
            forms: RefCell::default(),
            components_for: RefCell::default(),
            composer_top_host,
            composer_top_slot: RefCell::default(),
            footer_slot_host,
            footer_slot: RefCell::default(),
            sidebar: PaneSidebar {
                docked: sidebar_docked,
                panel: sidebar_panel,
                overlay: sidebar_overlay,
                title: sidebar_title,
                content: sidebar_content,
                footer: sidebar_footer,
                slots: RefCell::default(),
                place: Cell::new(SidebarPlace::Hidden),
                placed: Cell::new(SidebarPlace::Hidden),
                open: Cell::new(false),
                built_for: RefCell::default(),
            },
            shell_mode: Rc::new(Cell::new(false)),
            history: prompt_history::Cursor::default(),
            draft_for: RefCell::default(),
            attachments: RefCell::default(),
            file_mentions: RefCell::default(),
            restored_undo: RefCell::default(),
            attachment_host,
            forms_active: Cell::new(false),
            permission_active_prev: Cell::new(false),
            layers: RefCell::default(),
            toggles: Rc::new(RefCell::new(HashSet::new())),
            toggles_rev: Cell::new(0),
            interrupt_armed: Cell::new(0),
            interrupt_timer: Cell::new(None),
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
        });
        // The managed textarea key layer edits this pane's composer while it has focus, using OpenCode's real
        // `input.*` bindings (Enter submits, Shift/Ctrl/Alt+Enter insert a newline, word moves, selection, undo…).
        tui.extra_textareas.borrow_mut().push(pane.prompt.clone());
        tui.extra_textareas.borrow_mut().push(pane.find_input.clone());
        self.install_pane_prompt_keys(tui, &pane);
        self.install_find_keys(tui, &pane);
        pane
    }

    fn install_find_keys(self: &SideView, tui: &Tui, pane: &Rc<SidePane>) {
        let target = pane.find_input.id();
        let pane_id = pane.id;
        let find_open = Condition::when(bind!(tui.weak(), |tui| {
            tui.side_view.pane_by_id(pane_id).is_some_and(|pane| pane.find_open.get())
        }));
        let close_weak = tui.weak();
        let close = TuiCommand::inline("escape", move |_: Option<&str>, _: Option<&KeyEvent>| {
            if let Some(tui) = close_weak.upgrade() {
                tui.side_view.close_find(&tui, pane_id);
            }
            true
        })
        .title("Close find")
        .group("Side View");
        let layer = KeymapLayer::new(vec![close]).target(target).priority(6).enabled(find_open);
        let mut layers = pane.layers.borrow_mut();
        match tui.keymap.layer(layer) {
            Ok(disposer) => layers.push(disposer),
            Err(error) => log::error!("side view find keymap layer: {error}"),
        }
    }

    fn install_pane_prompt_keys(self: &SideView, tui: &Tui, pane: &Rc<SidePane>) {
        let target = pane.prompt.id();
        let pane_id = pane.id;
        let active = Condition::when(bind!(tui.weak(), |tui| {
            tui.side_view.active() && tui.side_view.focused_pane_id() == Some(pane_id)
        }));
        let menu_open = Condition::when(bind!(tui.weak(), |tui| {
            tui.side_view.menu_visible(pane_id)
        }));
        let menu_run = |action: MenuCommand| {
            let weak = tui.weak();
            move |_: Option<&str>, _: Option<&KeyEvent>| {
                if let Some(tui) = weak.upgrade() {
                    tui.side_view.menu_command(&tui, pane_id, action);
                }
                true
            }
        };
        let menu_layer = KeymapLayer::new(vec![
            TuiCommand::inline("up", menu_run(MenuCommand::Move(-1)))
                .title("Previous command")
                .group("Side View"),
            TuiCommand::inline("ctrl+p", menu_run(MenuCommand::Move(-1)))
                .title("Previous command")
                .group("Side View"),
            TuiCommand::inline("down", menu_run(MenuCommand::Move(1)))
                .title("Next command")
                .group("Side View"),
            TuiCommand::inline("ctrl+n", menu_run(MenuCommand::Move(1)))
                .title("Next command")
                .group("Side View"),
            TuiCommand::inline("return", menu_run(MenuCommand::Accept))
                .title("Run command")
                .group("Side View"),
            TuiCommand::inline("tab", menu_run(MenuCommand::Accept))
                .title("Complete command")
                .group("Side View"),
            TuiCommand::inline("escape", menu_run(MenuCommand::Hide))
                .title("Hide commands")
                .group("Side View"),
        ])
        .target(target)
        .priority(10)
        .enabled(menu_open);
        let queue_weak = tui.weak();
        let queue = TuiCommand::inline("<leader>return", move |_: Option<&str>, _: Option<&KeyEvent>| {
            if let Some(tui) = queue_weak.upgrade() {
                tui.side_view.submit_pane(&tui, pane_id, SessionInboxDelivery::Queue);
            }
            true
        })
        .title("Queue prompt")
        .group("Side View")
        .enabled(active.clone());
        let clear_weak = tui.weak();
        let clear = TuiCommand::inline("ctrl+c", move |_: Option<&str>, _: Option<&KeyEvent>| {
            if let Some(tui) = clear_weak.upgrade() {
                tui.side_view.clear_pane_text(&tui, pane_id);
            }
            true
        })
        .title("Clear prompt")
        .group("Side View")
        .enabled(Condition::when(bind!(tui.weak(), |tui| {
            tui.side_view.active()
                && tui.side_view.focused_pane_id() == Some(pane_id)
                && tui.side_view.pane_by_id(pane_id).is_some_and(|pane| !pane.prompt.text().is_empty())
        })));
        let prompt_layer = KeymapLayer::new(vec![queue, clear]).target(target).priority(2).enabled(active.clone());

        let history = |direction: i64| {
            let weak = tui.weak();
            move |_: Option<&str>, _: Option<&KeyEvent>| {
                weak.upgrade().is_some_and(|tui| tui.side_view.history_step(&tui, pane_id, direction))
            }
        };
        let history_layer = KeymapLayer::new(vec![
            TuiCommand::inline("up", history(-1)).title("Previous prompt history").group("Side View"),
            TuiCommand::inline("down", history(1)).title("Next prompt history").group("Side View"),
        ])
        .target(target)
        .priority(2)
        .enabled(active.clone());

        let set_shell = |shell: bool| {
            let weak = tui.weak();
            move |_: Option<&str>, _: Option<&KeyEvent>| {
                if let Some(tui) = weak.upgrade() {
                    tui.side_view.set_shell_mode(&tui, pane_id, shell);
                }
                true
            }
        };
        let shell_on = Condition::when(bind!(tui.weak(), |tui| {
            tui.side_view.active()
                && tui.side_view.focused_pane_id() == Some(pane_id)
                && !tui.side_view.pane_by_id(pane_id).is_some_and(|pane| pane.shell_mode.get())
                && tui.side_view.pane_by_id(pane_id).is_some_and(|pane| pane.prompt.text().is_empty())
        }));
        let shell = Condition::when(bind!(tui.weak(), |tui| {
            tui.side_view.active()
                && tui.side_view.focused_pane_id() == Some(pane_id)
                && tui.side_view.pane_by_id(pane_id).is_some_and(|pane| pane.shell_mode.get())
        }));
        let shell_empty = Condition::when(bind!(tui.weak(), |tui| {
            tui.side_view.active()
                && tui.side_view.focused_pane_id() == Some(pane_id)
                && tui.side_view.pane_by_id(pane_id)
                    .is_some_and(|pane| pane.shell_mode.get() && pane.prompt.text().is_empty())
        }));
        let shell_start = Condition::when(bind!(tui.weak(), |tui| {
            tui.side_view.active()
                && tui.side_view.focused_pane_id() == Some(pane_id)
                && tui.side_view
                    .pane_by_id(pane_id)
                    .is_some_and(|pane| pane.shell_mode.get() && pane.prompt.cursor_offset() == 0)
        }));
        let shell_layer = KeymapLayer::new(vec![
            TuiCommand::inline("!", set_shell(true))
                .title("Shell mode")
                .group("Side View")
                .enabled(shell_on),
            TuiCommand::inline("escape", set_shell(false))
                .title("Exit shell mode")
                .group("Side View")
                .enabled(shell.clone()),
            TuiCommand::inline("ctrl+c", set_shell(false))
                .title("Exit shell mode")
                .group("Side View")
                .enabled(shell_empty),
            TuiCommand::inline("backspace", set_shell(false))
                .title("Exit shell mode")
                .group("Side View")
                .enabled(shell_start),
        ])
        .target(target)
        .priority(3)
        .enabled(active.clone());

        let sidebar_weak = tui.weak();
        let sidebar = TuiCommand::inline("<leader>b", move |_: Option<&str>, _: Option<&KeyEvent>| {
            if let Some(tui) = sidebar_weak.upgrade() {
                tui.side_view.toggle_pane_sidebar(&tui, pane_id);
            }
            true
        })
        .title("Toggle sidebar")
        .group("Side View")
        .enabled(active.clone());
        let paste_weak = tui.weak();
        let paste = TuiCommand::inline("ctrl+v", move |_: Option<&str>, _: Option<&KeyEvent>| {
            if let Some(tui) = paste_weak.upgrade() {
                tui.side_view.paste_clipboard(&tui, pane_id);
            }
            true
        })
        .title("Paste")
        .group("Side View")
        .enabled(active.clone());
        let find_weak = tui.weak();
        let find = TuiCommand::inline("<leader>f", move |_: Option<&str>, _: Option<&KeyEvent>| {
            if let Some(tui) = find_weak.upgrade() {
                tui.side_view.open_find(&tui, pane_id);
            }
            true
        })
        .title("Find in session")
        .group("Side View")
        .enabled(active.clone());
        let copy_weak = tui.weak();
        let copy = TuiCommand::inline("<leader>y", move |_: Option<&str>, _: Option<&KeyEvent>| {
            if let Some(tui) = copy_weak.upgrade()
                && let Some(pane) = tui.side_view.pane_by_id(pane_id)
                && let (Some(data), Some(session)) =
                    (pane.data.borrow().clone(), pane.session.borrow().clone())
            {
                tui.side_view.run_pane_action(&tui, &pane, &data, &session, "messages.copy", None);
            }
            true
        })
        .title("Copy last message")
        .group("Side View")
        .enabled(active.clone());
        let mut extras = vec![sidebar, paste, find, copy];
        if let Some(key) = tui.keymap.shortcut("prompt.stash") {
            let weak = tui.weak();
            extras.push(
                TuiCommand::inline(key, move |_: Option<&str>, _: Option<&KeyEvent>| {
                    if let Some(tui) = weak.upgrade() {
                        tui.side_view.stash_push(&tui, pane_id);
                    }
                    true
                })
                .title("Stash prompt")
                .group("Side View")
                .enabled(active.clone()),
            );
        }
        if let Some(key) = tui.keymap.shortcut("prompt.stash.pop") {
            let weak = tui.weak();
            extras.push(
                TuiCommand::inline(key, move |_: Option<&str>, _: Option<&KeyEvent>| {
                    if let Some(tui) = weak.upgrade() {
                        tui.side_view.stash_pop(&tui, pane_id);
                    }
                    true
                })
                .title("Pop stashed prompt")
                .group("Side View")
                .enabled(active.clone()),
            );
        }
        let extras_layer = KeymapLayer::new(extras).target(target).priority(3).enabled(active);

        let mut layers = pane.layers.borrow_mut();
        for layer in [menu_layer, prompt_layer, history_layer, shell_layer, extras_layer] {
            match tui.keymap.layer(layer) {
                Ok(disposer) => layers.push(disposer),
                Err(error) => log::error!("side view prompt keymap layer: {error}"),
            }
        }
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
        pane.data_serial.set(pane.data_serial.get() + 1);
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
        for read in [
            StoreCatalog::Agent,
            StoreCatalog::Model,
            StoreCatalog::Provider,
            StoreCatalog::Command,
            StoreCatalog::Skill,
        ] {
            tui.app.spawn(data.catalog_sync(read, Some(&location)), |_, _| {});
        }
        tui.app.spawn(data.permission_sync(&location), |_, _| {});
        tui.app.spawn(data.form_sync(&location), |_, _| {});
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

    /// The focused pane's id, for scoped key conditions (permission prompts, Side View chords).
    pub(crate) fn focused_pane_id(&self) -> Option<u64> {
        self.focused_pane().map(|pane| pane.id)
    }

    fn menu_visible(&self, pane_id: u64) -> bool {
        self.pane_by_id(pane_id)
            .is_some_and(|pane| pane.menu.open.get() && !pane.menu.items.borrow().is_empty())
    }

    fn focused_menu_open(&self) -> bool {
        self.focused_pane().is_some_and(|pane| pane.menu.open.get())
    }

    fn focused_permission_active(&self) -> bool {
        self.focused_pane().is_some_and(|pane| pane.permission.borrow().as_ref().is_some_and(|p| p.active()))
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
            self.sync_pane_changes(tui, pane);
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
            if let Ok(permission) = pane.permission.try_borrow()
                && let Some(permission) = permission.as_ref()
            {
                permission.restyle(tui);
            }
            if let Ok(queued) = pane.queued.try_borrow()
                && let Some(queued) = queued.as_ref()
            {
                queued.restyle(tui);
            }
            if let Ok(loops) = pane.loops.try_borrow()
                && let Some(loops) = loops.as_ref()
            {
                loops.restyle(tui);
            }
            if let Ok(forms) = pane.forms.try_borrow()
                && let Some(forms) = forms.as_ref()
            {
                forms.restyle();
            }
            if let Ok(location) = pane.location_missing.try_borrow()
                && let Some(location) = location.as_ref()
            {
                location.restyle(tui);
            }
            if let Some(host) = pane.host.borrow().as_ref().map(|entry| entry.3.clone()) {
                let mut remount = false;
                if let Ok(slot) = pane.composer_top_slot.try_borrow()
                    && let Some(slot) = slot.as_ref()
                {
                    remount |= !slot.restyle(host.as_ref());
                }
                if let Ok(slot) = pane.footer_slot.try_borrow()
                    && let Some(slot) = slot.as_ref()
                {
                    remount |= !slot.restyle(host.as_ref());
                }
                if let Ok(slots) = pane.sidebar.slots.try_borrow() {
                    for slot in slots.iter() {
                        remount |= !slot.restyle(host.as_ref());
                    }
                }
                if remount {
                    *pane.components_for.borrow_mut() = None;
                    *pane.sidebar.built_for.borrow_mut() = None;
                }
            }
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

    fn hints(&self, tui: &Tui, _theme: &Theme) -> String {
        let mode = self.0.layout_mode.get().label();
        let width = usize::from(tui.app.size().0);
        if width >= 132 {
            format!(
                "Side View · {mode} · alt+←/→ focus · alt+↑ chat · alt+n new · alt+s layout · alt+g agents · F6 back"
            )
        } else {
            format!("Side View · {mode} · alt+←/→ focus · alt+n/t/w/s · F6 back")
        }
    }

    fn cycle_layout(&self, tui: &Rc<Tui>) {
        self.0.layout_mode.set(self.0.layout_mode.get().next());
        self.layout(tui);
        self.paint(tui);
        tui.app.request_redraw();
    }

    fn layout(&self, tui: &Rc<Tui>) {
        let Some(overlay) = self.0.overlay.borrow().as_ref().cloned() else { return };
        let theme = tui.page();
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
        let rows: Vec<&[Rc<SidePane>]> = panes.chunks(columns.max(1)).collect();
        for (row_index, chunk) in rows.iter().enumerate() {
            if row_index > 0 {
                // A clear horizontal rule separates stacked rows like the vertical rule separates columns.
                overlay.content.add(
                    &View::new(&tui.app)
                        .height(1)
                        .shrink(0.0)
                        .width(Length::percent(100.0))
                        .bg(theme.border.base),
                );
            }
            let row = View::new(&tui.app)
                .row()
                .grow(1.0)
                .basis(Length::Auto)
                .min_width(0)
                .min_height(0)
                .gap(0);
            for (index, pane) in chunk.iter().enumerate() {
                if index > 0 {
                    // One quiet 1-cell rule between panes: each pane reads as its own OpenCode window.
                    row.add(
                        &View::new(&tui.app)
                            .width(1)
                            .height(Length::percent(100.0))
                            .shrink(0.0)
                            .bg(theme.border.base),
                    );
                }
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
        self.sync_pane_changes(tui, &pane);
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
            tui.side_view.sync_pane_changes(&tui, &pane);
            if tui.side_view.active() {
                tui.side_view.render_pane(&tui, &pane);
            }
        });
    }

    /// Feed the pane's own store deltas to its scoped real components before drawing.
    fn sync_pane_changes(&self, tui: &Tui, pane: &Rc<SidePane>) {
        let mut dirty = std::mem::take(&mut *pane.store_dirty.borrow_mut());
        if let Some(data) = pane.data.borrow().clone() {
            data.take_changes(&mut dirty);
            let changes = Changes::new(&dirty, &data);
            let permission = pane.permission.borrow().as_ref().map(|permission| permission.active());
            if let Ok(permission) = pane.permission.try_borrow()
                && let Some(permission) = permission.as_ref()
            {
                permission.sync(tui, &changes);
            }
            self.ensure_pane_components(tui, pane);
            if let Some(session) = pane.session.borrow().clone()
                && let Some(directory) = data.read(|state| {
                    state.session(&session).map(|info| info.location.directory.0.clone())
                })
            {
                let key = (session.clone(), directory.clone(), pane.generation.get(), pane.data_serial.get());
                if *pane.location_checked.borrow() != Some(key.clone()) {
                    *pane.location_checked.borrow_mut() = Some(key.clone());
                    let client = data.client().clone();
                    let weak = tui.weak();
                    let pane_id = pane.id;
                    tui.app.spawn(
                        async move {
                            let input = LocationGetInput {
                                location: Some(LocationQueryInput { directory: Some(directory.clone()) }),
                            };
                            match client.location_get(&input).await {
                                Ok(_) => Some(None),
                                Err(error)
                                    if error.declared().and_then(|declared| declared.tag.as_deref())
                                        == Some("LocationNotFoundError") =>
                                {
                                    Some(Some(directory))
                                }
                                Err(_) => None,
                            }
                        },
                        move |_, result| {
                            let Some(tui) = weak.upgrade() else { return };
                            let Some(pane) = tui.side_view.pane_by_id(pane_id) else { return };
                            if pane.location_checked.borrow().as_ref() != Some(&key) {
                                return;
                            }
                            let Some(missing) = result else { return };
                            let was_active =
                                pane.location_missing.borrow().as_ref().is_some_and(|view| view.active());
                            if let Ok(view) = pane.location_missing.try_borrow()
                                && let Some(view) = view.as_ref()
                            {
                                view.set_missing(&tui, missing);
                            }
                            let now_active =
                                pane.location_missing.borrow().as_ref().is_some_and(|view| view.active());
                            if was_active
                                && !now_active
                                && tui.side_view.active()
                                && tui.side_view.focused_pane_id() == Some(pane_id)
                                && !tui.dialogs.is_open()
                            {
                                tui.app.focus(&pane.prompt);
                            }
                            tui.side_view.render_pane(&tui, &pane);
                        },
                    );
                }
            }
            let permission_active = permission.unwrap_or(false)
                || pane.permission.borrow().as_ref().is_some_and(|permission| permission.active());
            if let Ok(forms) = pane.forms.try_borrow()
                && let Some(forms) = forms.as_ref()
            {
                forms.sync(tui, &changes, permission_active);
            }
            let forms_active = pane.forms.borrow().as_ref().is_some_and(|forms| forms.active());
            let blocked = permission_active || forms_active;
            if let Ok(queued) = pane.queued.try_borrow()
                && let Some(queued) = queued.as_ref()
            {
                queued.sync(tui, &changes, blocked);
            }
            if let Ok(loops) = pane.loops.try_borrow()
                && let Some(loops) = loops.as_ref()
            {
                loops.sync(tui, &changes, blocked);
            }
            if let Some(host) = pane.host.borrow().as_ref().map(|entry| entry.3.clone()) {
                changed_for(tui, &data, &changes, |changed| {
                    if let Ok(slot) = pane.composer_top_slot.try_borrow()
                        && let Some(slot) = slot.as_ref()
                    {
                        slot.sync(host.as_ref(), changed);
                    }
                    if let Ok(slot) = pane.footer_slot.try_borrow()
                        && let Some(slot) = slot.as_ref()
                    {
                        slot.sync(host.as_ref(), changed);
                    }
                    if let Ok(slots) = pane.sidebar.slots.try_borrow() {
                        for slot in slots.iter() {
                            slot.sync(host.as_ref(), changed);
                        }
                    }
                });
            }
            let previous_forms = pane.forms_active.replace(forms_active);
            let previous_permission = pane.permission_active_prev.replace(permission_active);
            let focused = self.0.open.get() && self.0.focus.get() == self
                .0
                .panes
                .borrow()
                .iter()
                .position(|candidate| candidate.id == pane.id)
                .unwrap_or(usize::MAX);
            if (previous_forms && !forms_active || previous_permission && !permission_active)
                && focused
                && !tui.dialogs.is_open()
            {
                tui.app.focus(&pane.prompt);
            }
        }
        *pane.store_dirty.borrow_mut() = dirty;
    }

    /// Mount or refresh this pane's real permission prompt, scoped to its store, session and composer.
    fn ensure_permission(&self, tui: &Tui, pane: &Rc<SidePane>) {
        let session = pane.session.borrow().clone();
        let data = pane.data.borrow().clone();
        let key = session.clone().map(|session| (session, pane.generation.get()));
        if pane.permission.borrow().is_some() && *pane.permission_for.borrow() == key && data.is_some() {
            return;
        }
        pane.permission.borrow_mut().take();
        pane.permission_host.clear();
        *pane.permission_for.borrow_mut() = None;
        let (Some(data), Some(session)) = (data, session) else { return };
        let pane_id = pane.id;
        let scope = crate::routes::session::permission::Scope {
            data: data.clone(),
            composer: pane.composer.clone(),
            side_pane: Some(pane_id),
            on_view: Some(Rc::new(move |tui: &Tui, id: SessionID| {
                tui.side_view.open_session_by_id(tui, pane_id, id);
            })),
        };
        let permission = SessionPermission::scoped(tui, &session, scope);
        pane.permission_host.add(permission.root());
        permission.sync(tui, &Changes::everything(&data));
        *pane.permission_for.borrow_mut() = Some((session, pane.generation.get()));
        *pane.permission.borrow_mut() = Some(permission);
    }

    /// Rebuild the pane's real scoped components when its store/session changes: loop dock, queued dock, forms and
    /// the scoped plugin slots (`session.composer.top`, `prompt.footer`).
    fn ensure_pane_components(&self, tui: &Tui, pane: &Rc<SidePane>) {
        let session = pane.session.borrow().clone();
        let data = pane.data.borrow().clone();
        let key = (session.clone(), pane.generation.get(), pane.data_serial.get());
        if pane.components_for.borrow().as_ref() == Some(&key) && data.is_some() {
            return;
        }
        pane.queued.borrow_mut().take();
        pane.loops.borrow_mut().take();
        pane.forms.borrow_mut().take();
        pane.location_missing.borrow_mut().take();
        pane.location_checked.borrow_mut().take();
        pane.composer_top_slot.borrow_mut().take();
        pane.footer_slot.borrow_mut().take();
        pane.sidebar.slots.borrow_mut().clear();
        pane.sidebar.content.clear();
        pane.sidebar.footer.clear();
        pane.queued_host.clear();
        pane.loop_host.clear();
        pane.forms_host.clear();
        pane.location_host.clear();
        pane.composer_top_host.clear();
        pane.footer_slot_host.clear();
        *pane.host.borrow_mut() = None;
        *pane.components_for.borrow_mut() = None;
        *pane.sidebar.built_for.borrow_mut() = None;
        let Some(data) = data else { return };
        let Some(tui_rc) = tui.weak().upgrade() else { return };
        let host = scoped_host(&tui_rc, data.clone(), session.clone(), pane.composer.clone(), Some(pane.id));
        if let Some(session) = &session {
            let loops = LoopDock::new(tui, session);
            pane.loop_host.add(loops.root());
            *pane.loops.borrow_mut() = Some(loops);
            let pane_id = pane.id;
            let shell = pane.shell_mode.clone();
            let target = PaneTarget {
                restore: Rc::new(move |tui: &Tui, value: Value| {
                    let Some(pane) = tui.side_view.pane_by_id(pane_id) else { return };
                    let text = value["text"].as_str().unwrap_or_default();
                    set_pane_text(tui, &pane, text);
                    tui.side_view.update_menu(tui, &pane, text);
                    tui.side_view.render_pane(tui, &pane);
                }),
                focus: Rc::new(move |tui: &Tui| {
                    if let Some(pane) = tui.side_view.pane_by_id(pane_id)
                        && tui.side_view.active()
                        && tui.side_view.focused_pane_id() == Some(pane_id)
                        && !tui.dialogs.is_open()
                    {
                        tui.app.focus(&pane.prompt);
                    }
                }),
                shell_mode: Rc::new(move || shell.get()),
            };
            let queued = Queued::scoped(tui, session, data.clone(), pane.id, target);
            pane.queued_host.add(queued.root());
            *pane.queued.borrow_mut() = Some(queued);
            let forms = SessionForms::scoped(tui, session, data.clone(), Some(pane.id));
            pane.forms_host.add(forms.root());
            forms.sync(tui, &Changes::everything(&data), false);
            *pane.forms.borrow_mut() = Some(forms);
            let on_choose = Rc::new(move |tui: &Tui, _directory: String| {
                let Some(tui) = tui.weak().upgrade() else { return };
                tui.side_view.pane_action(&tui, pane_id, "cd_dialog");
            });
            let location = LocationMissing::scoped(
                tui,
                session,
                crate::routes::location_missing::Scope {
                    data: data.clone(),
                    side_pane: Some(pane_id),
                    on_choose: Some(on_choose),
                },
            );
            pane.location_host.add(location.root());
            *pane.location_missing.borrow_mut() = Some(location);
        }
        let composer_input =
            SlotInput { session_id: session.as_ref().map(|session| session.0.clone()), ..SlotInput::default() };
        let composer_slot = tui.plugins.mount(host.as_ref(), slot::SESSION_COMPOSER_TOP, &composer_input);
        pane.composer_top_host.add(&composer_slot);
        *pane.composer_top_slot.borrow_mut() = Some(composer_slot);
        let footer_input = SlotInput {
            session_id: session.as_ref().map(|session| session.0.clone()),
            prompt: Some(slot::PromptFooter { shell: pane.shell_mode.get(), show_details: true }),
            ..SlotInput::default()
        };
        let footer_slot = tui.plugins.mount(host.as_ref(), slot::PROMPT_FOOTER, &footer_input);
        pane.footer_slot_host.add(&footer_slot);
        let all = opencode_plugin::abi::Changed { all: true, ..Default::default() };
        if let Some(slot) = pane.composer_top_slot.borrow().as_ref() {
            slot.sync(host.as_ref(), Some(&all));
        }
        footer_slot.sync(host.as_ref(), Some(&all));
        *pane.footer_slot.borrow_mut() = Some(footer_slot);
        *pane.host.borrow_mut() = Some((session, pane.generation.get(), pane.data_serial.get(), host));
        *pane.components_for.borrow_mut() = Some(key);
    }

    /// Mount the real sidebar plugin sections (`sidebar.content` and `sidebar.footer`) for this pane.
    fn ensure_sidebar_slots(&self, tui: &Tui, pane: &Rc<SidePane>) {
        let key = (pane.session.borrow().clone(), pane.generation.get(), pane.data_serial.get());
        if pane.sidebar.built_for.borrow().as_ref() == Some(&key) && !pane.sidebar.slots.borrow().is_empty() {
            return;
        }
        let Some(host) = pane.host.borrow().as_ref().map(|entry| entry.3.clone()) else { return };
        pane.sidebar.slots.borrow_mut().clear();
        pane.sidebar.content.clear();
        pane.sidebar.footer.clear();
        let input = SlotInput {
            session_id: pane.session.borrow().as_ref().map(|session| session.0.clone()),
            ..SlotInput::default()
        };
        let content = tui.plugins.mount(host.as_ref(), slot::SIDEBAR_CONTENT, &input);
        pane.sidebar.content.add(&content);
        let footer = tui.plugins.mount(host.as_ref(), slot::SIDEBAR_FOOTER, &input);
        pane.sidebar.footer.add(&footer);
        let all = opencode_plugin::abi::Changed { all: true, ..Default::default() };
        content.sync(host.as_ref(), Some(&all));
        footer.sync(host.as_ref(), Some(&all));
        *pane.sidebar.slots.borrow_mut() = vec![content, footer];
        *pane.sidebar.built_for.borrow_mut() = Some(key);
        tui.app.request_redraw();
    }

    fn toggle_pane_sidebar(&self, tui: &Rc<Tui>, pane_id: u64) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        let next = if pane.sidebar.place.get() == SidebarPlace::Hidden {
            SidebarPlace::Docked
        } else {
            SidebarPlace::Hidden
        };
        self.set_pane_sidebar(tui, pane_id, next);
    }

    fn set_pane_sidebar(&self, tui: &Rc<Tui>, pane_id: u64, place: SidebarPlace) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        pane.sidebar.place.set(place);
        pane.sidebar.open.set(place != SidebarPlace::Hidden);
        if place != SidebarPlace::Hidden {
            self.ensure_sidebar_slots(tui, &pane);
        }
        self.layout_pane_sidebar(tui, &pane);
        self.render_pane(tui, &pane);
        tui.app.request_redraw();
    }

    fn layout_pane_sidebar(&self, tui: &Tui, pane: &Rc<SidePane>) {
        let place = pane.sidebar.place.get();
        pane.sidebar.open.set(place != SidebarPlace::Hidden);
        if pane.sidebar.placed.get() != place {
            pane.sidebar.panel.detach();
            match place {
                SidebarPlace::Docked => {
                    pane.sidebar.docked.add(&pane.sidebar.panel);
                }
                SidebarPlace::Overlay => {
                    pane.sidebar.overlay.add(&pane.sidebar.panel);
                }
                SidebarPlace::Hidden => {}
            }
            pane.sidebar.placed.set(place);
        }
        pane.sidebar.docked.visible(place == SidebarPlace::Docked);
        pane.sidebar.overlay.visible(place == SidebarPlace::Overlay);
        tui.app.request_redraw();
    }

    /// The pane's clickable action hub: header buttons, context menu, footer/empty-state chips and palette entries
    /// all funnel here.
    fn pane_action(&self, tui: &Rc<Tui>, pane_id: u64, action: &str) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        self.focus_by_id(tui, pane_id);
        match action {
            "menu" => self.open_pane_menu(tui, pane_id),
            "subagents" => self.choose_subagent(tui),
            "find" => self.open_find(tui, pane_id),
            "find_close" => self.close_find(tui, pane_id),
            "sidebar" => self.toggle_pane_sidebar(tui, pane_id),
            "sidebar_dock" => {
                let current = pane.sidebar.place.get();
                let next = if current == SidebarPlace::Docked {
                    SidebarPlace::Hidden
                } else {
                    SidebarPlace::Docked
                };
                self.set_pane_sidebar(tui, pane_id, next);
            }
            "sidebar_overlay" => {
                let current = pane.sidebar.place.get();
                let next = if current == SidebarPlace::Overlay {
                    SidebarPlace::Hidden
                } else {
                    SidebarPlace::Overlay
                };
                self.set_pane_sidebar(tui, pane_id, next);
            }
            "sidebar_close" => self.set_pane_sidebar(tui, pane_id, SidebarPlace::Hidden),
            "chat" => self.choose_chat(tui),
            "server" => self.choose_server(tui),
            "new" => {
                if pane.data.borrow().is_none() {
                    tui.toasts.show(ToastOptions::new(Variant::Info, "Still connecting to the server…"));
                } else {
                    self.new_chat(tui, &pane, false);
                }
            }
            "temp" => {
                if pane.data.borrow().is_none() {
                    tui.toasts.show(ToastOptions::new(Variant::Info, "Still connecting to the server…"));
                } else {
                    self.new_chat(tui, &pane, true);
                }
            }
            "add" => self.add_pane(tui, false),
            "add_temp" => self.add_pane(tui, true),
            "close" => self.close_pane(tui),
            "close_view" => self.close(tui),
            "layout" => self.cycle_layout(tui),
            "paste" => self.paste_clipboard(tui, pane_id),
            "clear" => self.clear_pane_text(tui, pane_id),
            "stop" => self.stop_pane(tui, pane_id),
            "stash_push" => self.stash_push(tui, pane_id),
            "stash_pop" => self.stash_pop(tui, pane_id),
            "rename" => self.rename_pane(tui, pane_id),
            "cd_dialog" => self.cd_pane_dialog(tui, pane_id),
            "palette" => {
                tui.keymap.dispatch("command.palette.show", None);
            }
            "models" => {
                tui.keymap.dispatch("model.list", None);
            }
            "agents" => {
                tui.keymap.dispatch("agent.list", None);
            }
            "settings" => {
                tui.keymap.dispatch("opencode.settings", None);
            }
            "help" => {
                tui.keymap.dispatch("help.show", None);
            }
            other => {
                if let (Some(data), Some(session)) =
                    (pane.data.borrow().clone(), pane.session.borrow().clone())
                {
                    self.run_pane_action(tui, &pane, &data, &session, other, None);
                }
            }
        }
    }

    fn stop_pane(&self, tui: &Rc<Tui>, pane_id: u64) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        let (Some(data), Some(session)) = (pane.data.borrow().clone(), pane.session.borrow().clone()) else {
            return;
        };
        if data.read(|state| state.status(&session)) != SessionStatus::Running {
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
        self.render_pane(tui, &pane);
    }

    fn rename_pane(&self, tui: &Rc<Tui>, pane_id: u64) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        let (Some(data), Some(session)) = (pane.data.borrow().clone(), pane.session.borrow().clone()) else {
            return;
        };
        let title = data.read(|state| state.session(&session).and_then(|info| info.title.clone()));
        let weak = tui.weak();
        let clear = tui.dialogs.clone();
        tui.dialogs.replace(
            move |cx| {
                let (weak, clear, data, session) = (weak.clone(), clear.clone(), data.clone(), session.clone());
                let (view, _) = ui_prompt(
                    cx,
                    UiPromptProps {
                        title: "Rename session".into(),
                        placeholder: Some("Session title".into()),
                        value: title.clone(),
                        on_confirm: Some(Rc::new(move |value: &str| {
                            let title = value.trim().to_owned();
                            if title.is_empty() {
                                return;
                            }
                            let Some(tui) = weak.upgrade() else { return };
                            let client = data.client().clone();
                            let input = SessionUpdateInput {
                                session_id: session.clone(),
                                title: Some(title),
                                ..SessionUpdateInput::default()
                            };
                            let target = session.clone();
                            let data = data.clone();
                            let weak = tui.weak();
                            tui.app.spawn(
                                async move {
                                    client.session_update(&input).await.map(|_| ()).map_err(|error| error.to_string())
                                },
                                move |_, result| {
                                    let Some(tui) = weak.upgrade() else { return };
                                    match result {
                                        Ok(()) => {
                                            tui.app.spawn(data.session_sync(&target, true), |_, _| {});
                                            tui.dialogs.clear();
                                        }
                                        Err(error) => tui.toasts.show(
                                            ToastOptions::new(Variant::Error, format!("Failed to rename session: {error}"))
                                                .duration(Duration::from_millis(5000)),
                                        ),
                                    }
                                },
                            );
                        })),
                        on_cancel: Some(Rc::new(move || clear.clear())),
                        ..UiPromptProps::default()
                    },
                );
                view
            },
            None,
            DialogOptions::default(),
        );
    }

    fn cd_pane_dialog(&self, tui: &Rc<Tui>, pane_id: u64) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        let value = pane.directory.borrow().clone();
        let weak = tui.weak();
        let clear = tui.dialogs.clone();
        tui.dialogs.replace(
            move |cx| {
                let (weak, clear) = (weak.clone(), clear.clone());
                let (view, _) = ui_prompt(
                    cx,
                    UiPromptProps {
                        title: "Change directory".into(),
                        placeholder: Some("/path/to/directory or ~/dir".into()),
                        value: Some(value.clone()),
                        on_confirm: Some(Rc::new(move |value: &str| {
                            let directory = value.trim().to_owned();
                            if directory.is_empty() {
                                return;
                            }
                            let Some(tui) = weak.upgrade() else { return };
                            tui.dialogs.clear();
                            let weak = tui.weak();
                            tui.app.defer(move |_| {
                                if let Some(tui) = weak.upgrade()
                                    && let Some(pane) = tui.side_view.pane_by_id(pane_id)
                                    && let (Some(data), Some(session)) =
                                        (pane.data.borrow().clone(), pane.session.borrow().clone())
                                {
                                    tui.side_view.run_pane_action(
                                        &tui,
                                        &pane,
                                        &data,
                                        &session,
                                        "session.cd",
                                        Some(&directory),
                                    );
                                }
                            });
                        })),
                        on_cancel: Some(Rc::new(move || clear.clear())),
                        ..UiPromptProps::default()
                    },
                );
                view
            },
            None,
            DialogOptions::default(),
        );
    }

    /// The pane's clickable context menu (header `⋯`, right-click, or palette). Every entry is also available as a
    /// clickable button/chip or palette command.
    fn open_pane_menu(&self, tui: &Rc<Tui>, pane_id: u64) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        let session = pane.session.borrow().clone();
        let data_ready = pane.data.borrow().is_some();
        let sidebar_place = pane.sidebar.place.get();
        let mut options = vec![
            SelectOption::new("＋  New saved chat", "new".to_owned())
                .category("Chat")
                .footer("kept in history"),
            SelectOption::new("＋  New temporary chat", "temp".to_owned())
                .category("Chat")
                .footer("deleted when pane closes"),
            SelectOption::new("⇄  Chats…", "chat".to_owned())
                .category("Chat")
                .footer("choose a saved chat"),
            SelectOption::new("⇄  Subagents…", "subagents".to_owned())
                .category("Chat")
                .footer("sessions and children"),
            SelectOption::new("⌕  Find in session", "find".to_owned())
                .category("Session")
                .footer("filter transcript"),
            SelectOption::new(
                if sidebar_place == SidebarPlace::Docked {
                    "☰  Hide sidebar"
                } else {
                    "☰  Dock sidebar"
                },
                if sidebar_place == SidebarPlace::Docked { "sidebar_close" } else { "sidebar_dock" }.to_owned(),
            )
            .category("Session")
            .footer("docked beside the transcript"),
            SelectOption::new(
                if sidebar_place == SidebarPlace::Overlay {
                    "◫  Close floating sidebar"
                } else {
                    "◫  Float sidebar (overlay)"
                },
                if sidebar_place == SidebarPlace::Overlay { "sidebar_close" } else { "sidebar_overlay" }.to_owned(),
            )
            .category("Session")
            .footer("floating over the transcript"),
            SelectOption::new("◫  Change directory…", "cd_dialog".to_owned())
                .category("Session")
                .footer("move this session"),
            SelectOption::new("✎  Rename session…", "rename".to_owned()).category("Session"),
            SelectOption::new("▤  Compact session", "session.compact".to_owned()).category("Session"),
            SelectOption::new("↶  Undo last prompt", "session.undo".to_owned()).category("Session"),
            SelectOption::new("↷  Redo", "session.redo".to_owned()).category("Session"),
            SelectOption::new("■  Stop session", "stop".to_owned()).category("Session"),
            SelectOption::new("⧉  Copy last reply", "messages.copy".to_owned()).category("Copy"),
            SelectOption::new("⧉  Copy transcript", "session.copy".to_owned()).category("Copy"),
            SelectOption::new("#  Copy session ID", "session.copy.id".to_owned()).category("Copy"),
            SelectOption::new("⌨  Paste from clipboard", "paste".to_owned()).category("Prompt"),
            SelectOption::new("⌫  Clear prompt", "clear".to_owned()).category("Prompt"),
            SelectOption::new("⇧  Stash prompt", "stash_push".to_owned()).category("Prompt"),
            SelectOption::new("⇩  Pop stashed prompt", "stash_pop".to_owned()).category("Prompt"),
            SelectOption::new("⌘  Command palette…", "palette".to_owned()).category("App"),
            SelectOption::new("◇  Switch model…", "models".to_owned()).category("App"),
            SelectOption::new("◇  Switch agent…", "agents".to_owned()).category("App"),
            SelectOption::new("⚙  Settings…", "settings".to_owned()).category("App"),
            SelectOption::new("?  Help", "help".to_owned()).category("App"),
            SelectOption::new("＋  Add pane", "add".to_owned()).category("Layout"),
            SelectOption::new("＋  Add temporary pane", "add_temp".to_owned()).category("Layout"),
            SelectOption::new("◫  Cycle layout", "layout".to_owned()).category("Layout"),
            SelectOption::new("◇  Choose server…", "server".to_owned()).category("Layout"),
            SelectOption::new("✕  Close pane", "close".to_owned()).category("Layout"),
            SelectOption::new("✕  Close Side View", "close_view".to_owned()).category("Layout"),
        ];
        if session.is_none() || !data_ready {
            for option in &mut options {
                if matches!(
                    option.value.as_str(),
                    "session.compact"
                        | "session.undo"
                        | "session.redo"
                        | "messages.copy"
                        | "session.copy"
                        | "session.copy.id"
                ) {
                    option.disabled = true;
                }
            }
        }
        let weak_tui = tui.weak();
        let weak_side = Rc::downgrade(&self.0);
        let on_select: Rc<dyn Fn(&SelectOption<String>)> = Rc::new(move |option: &SelectOption<String>| {
            let Some(tui) = weak_tui.upgrade() else { return };
            tui.dialogs.clear();
            let action = option.value.clone();
            let weak_tui = weak_tui.clone();
            let weak_side = weak_side.clone();
            tui.app.defer(move |_| {
                if let (Some(tui), Some(inner)) = (weak_tui.upgrade(), weak_side.upgrade()) {
                    SideView(inner).pane_action(&tui, pane_id, &action);
                }
            });
        });
        tui.dialogs.replace(
            move |cx| {
                let mut props = SelectProps::new("Session actions", options.clone());
                props.description = Some("Actions for this Side View pane".into());
                props.placeholder = Some("Search actions".into());
                props.preserve_selection = true;
                props.on_select = Some(on_select.clone());
                select::select(cx, props).0
            },
            None,
            DialogOptions::new(DialogSize::Large).key("side.pane.menu"),
        );
    }

    fn menu_accept_index(&self, tui: &Rc<Tui>, pane_id: u64, index: usize) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        pane.menu.selected.set(index);
        self.menu_command(tui, pane_id, MenuCommand::Accept);
    }

    fn set_shell_mode(&self, tui: &Rc<Tui>, pane_id: u64, shell: bool) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        pane.shell_mode.set(shell);
        pane.history.reset();
        self.save_draft(&pane);
        if let Ok(slot) = pane.footer_slot.try_borrow()
            && let Some(slot) = slot.as_ref()
        {
            slot.set_input(&SlotInput {
                session_id: pane.session.borrow().as_ref().map(|session| session.0.clone()),
                prompt: Some(slot::PromptFooter { shell, show_details: true }),
                ..SlotInput::default()
            });
        }
        self.render_pane(tui, &pane);
        tui.app.request_redraw();
    }

    fn history_step(&self, tui: &Rc<Tui>, pane_id: u64, direction: i64) -> bool {
        let Some(pane) = self.pane_by_id(pane_id) else { return false };
        let text = pane.prompt.text();
        if direction < 0 && pane.prompt.cursor_offset() != 0 {
            if pane.prompt.cursor().0 == 0 {
                pane.prompt.set_cursor_offset(0);
                return true;
            }
            return false;
        }
        let snapshot = pane_snapshot(&pane);
        let Some(item) = tui.prompt.history.step(&pane.history, direction, &text, || snapshot) else {
            return false;
        };
        let text = item["text"].as_str().unwrap_or_default().to_owned();
        set_pane_text(tui, &pane, &text);
        if direction < 0 {
            pane.prompt.set_cursor_offset(0);
        } else {
            let end = opencode_tui_ui::prompt_input::end(&pane.prompt);
            pane.prompt.set_cursor_offset(end);
        }
        self.clear_menu(&pane);
        self.update_menu(tui, &pane, &text);
        self.save_draft(&pane);
        self.render_pane(tui, &pane);
        true
    }

    fn stash_push(&self, tui: &Rc<Tui>, pane_id: u64) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        let prompt = pane_snapshot(&pane);
        if prompt["text"].as_str().is_none_or(|text| text.trim().is_empty()) {
            return;
        }
        let weak = tui.weak();
        tui.prompt.stash.push(tui, prompt, move |result| {
            let Some(tui) = weak.upgrade() else { return };
            match result {
                Ok(()) => {
                    if let Some(pane) = tui.side_view.pane_by_id(pane_id) {
                        set_pane_text(&tui, &pane, "");
                        tui.side_view.clear_menu(&pane);
                        tui.side_view.save_draft(&pane);
                        tui.side_view.render_pane(&tui, &pane);
                    }
                }
                Err(error) => tui.toasts.error(error),
            }
        });
    }

    fn render_attachments(&self, tui: &Tui, pane: &Rc<SidePane>, theme: &Theme) {
        let attachments = pane.attachments.borrow().clone();
        pane.attachment_host.visible(!attachments.is_empty());
        pane.attachment_host.clear();
        let pane_id = pane.id;
        let weak = tui.weak();
        for (index, attachment) in attachments.iter().enumerate() {
            let label = attachment
                .name
                .clone()
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| {
                    if attachment.uri.starts_with("data:image/") { "image".to_owned() } else { "file".to_owned() }
                });
            let chip = View::new(&tui.app).row().gap(1).shrink(0.0).padding_x(1).bg(theme.background.raised.base);
            chip.add(&Text::new(&tui.app, format!("📎 {label}")).fg(theme.text.base).shrink(0.0));
            let remove = Text::new(&tui.app, "×").fg(theme.text.muted).shrink(0.0);
            let click_weak = weak.clone();
            remove.mouse_pointer(MousePointer::POINTER).on_click(move |_, _| {
                if let Some(tui) = click_weak.upgrade() {
                    let inner_weak = click_weak.clone();
                    tui.app.defer(move |_| {
                        if let Some(tui) = inner_weak.upgrade()
                            && let Some(pane) = tui.side_view.pane_by_id(pane_id)
                        {
                            let mut attachments = pane.attachments.borrow_mut();
                            if index < attachments.len() {
                                attachments.remove(index);
                            }
                            drop(attachments);
                            tui.side_view.render_pane(&tui, &pane);
                        }
                    });
                }
            });
            chip.add(&remove);
            pane.attachment_host.add(&chip);
        }
    }

    fn open_find(&self, tui: &Rc<Tui>, pane_id: u64) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        pane.find_open.set(true);
        pane.find_host.visible(true);
        tui.app.focus(&pane.find_input);
        self.render_pane(tui, &pane);
        tui.app.request_redraw();
    }

    fn close_find(&self, tui: &Rc<Tui>, pane_id: u64) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        pane.find_open.set(false);
        pane.find_query.borrow_mut().clear();
        pane.find_input.set_text("");
        pane.find_host.visible(false);
        if self.0.open.get() && self.focused_pane_id() == Some(pane_id) && !tui.dialogs.is_open() {
            tui.app.focus(&pane.prompt);
        }
        self.render_pane(tui, &pane);
        tui.app.request_redraw();
    }

    fn find_changed(&self, tui: &Rc<Tui>, pane_id: u64, text: &str) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        pane.find_query.replace(text.to_owned());
        self.render_pane(tui, &pane);
    }

    fn paste_clipboard(&self, tui: &Rc<Tui>, pane_id: u64) {
        let weak = tui.weak();
        tui.app.read_clipboard_as(&["image/png", "text/plain"], move |_, outcome| {
            let Some(tui) = weak.upgrade() else { return };
            let Some(pane) = tui.side_view.pane_by_id(pane_id) else { return };
            match outcome {
                opentui::native::ClipboardOutcome::Read { mime_type, data } if mime_type.starts_with("text/") => {
                    let text = String::from_utf8_lossy(&data);
                    let text = text.replace("\r\n", "\n").replace('\r', "\n");
                    drop(pane.prompt.insert(&text));
                    let current = pane.prompt.text();
                    tui.side_view.update_menu(&tui, &pane, &current);
                    tui.side_view.save_draft(&pane);
                    tui.side_view.render_pane(&tui, &pane);
                }
                opentui::native::ClipboardOutcome::Read { mime_type, data } => {
                    use base64::Engine;
                    let encoded = base64::engine::general_purpose::STANDARD.encode(&data);
                    pane.attachments.borrow_mut().push(PromptInputFileAttachment {
                        uri: format!("data:{mime_type};base64,{encoded}"),
                        source: None,
                        name: Some("clipboard".to_owned()),
                        description: None,
                        mention: None,
                    });
                    tui.side_view.render_pane(&tui, &pane);
                }
                opentui::native::ClipboardOutcome::Empty => {}
                opentui::native::ClipboardOutcome::Unsupported
                | opentui::native::ClipboardOutcome::Failed { .. }
                | opentui::native::ClipboardOutcome::TimedOut
                | opentui::native::ClipboardOutcome::LimitExceeded => {
                    toasts_warn(&tui, "Failed to read the clipboard");
                }
                _ => {}
            }
        });
    }

    fn stash_pop(&self, tui: &Rc<Tui>, pane_id: u64) {
        let weak = tui.weak();
        tui.prompt.stash.pop(&tui.app, move |result| {
            let Some(tui) = weak.upgrade() else { return };
            match result {
                Ok(Some(entry)) => {
                    if let Some(pane) = tui.side_view.pane_by_id(pane_id) {
                        let text = entry["prompt"]["text"].as_str().unwrap_or_default().to_owned();
                        set_pane_text(&tui, &pane, &text);
                        tui.side_view.update_menu(&tui, &pane, &text);
                        tui.side_view.save_draft(&pane);
                        tui.side_view.render_pane(&tui, &pane);
                    }
                }
                Ok(None) => {}
                Err(error) => tui.toasts.error(error),
            }
        });
    }

    fn render_menu(&self, tui: &Tui, pane: &Rc<SidePane>, theme: &Theme) {
        let items = pane.menu.items.borrow().clone();
        let open = pane.menu.open.get() && !items.is_empty();
        pane.menu.root.visible(open);
        if !open {
            return;
        }
        pane.menu.body.clear();
        let selected = pane.menu.selected.get().min(items.len().saturating_sub(1));
        let pane_id = pane.id;
        let menu_weak = tui.weak();
        for (index, item) in items.iter().enumerate() {
            let focused = index == selected;
            let row = View::new(&tui.app).row().gap(2).padding_x(1).shrink(0.0);
            if focused {
                row.bg(theme.background.action.primary.focused);
            }
            let click_weak = menu_weak.clone();
            row.mouse_pointer(MousePointer::POINTER).on_click(move |_, _| {
                if let Some(tui) = click_weak.upgrade() {
                    let inner_weak = click_weak.clone();
                    tui.app.defer(move |_| {
                        if let Some(tui) = inner_weak.upgrade() {
                            tui.side_view.menu_accept_index(&tui, pane_id, index);
                        }
                    });
                }
            });
            let (name_color, desc_color) = if focused {
                (theme.text.action.primary.focused, theme.text.action.primary.focused)
            } else {
                (theme.text.base, theme.text.muted)
            };
            row.add(&Text::new(&tui.app, item.display.clone()).fg(name_color).shrink(0.0));
            if !item.description.is_empty() {
                row.add(
                    &Text::new(&tui.app, item.description.clone())
                        .fg(desc_color)
                        .truncate(true)
                        .wrap(WrapMode::None)
                        .min_width(0),
                );
            }
            pane.menu.body.add(&row);
        }
    }

    fn render_pane(&self, tui: &Tui, pane: &Rc<SidePane>) {
        let theme = tui.page();
        self.ensure_pane_components(tui, pane);
        self.ensure_permission(tui, pane);
        if pane.sidebar.place.get() != SidebarPlace::Hidden {
            self.ensure_sidebar_slots(tui, pane);
        }
        self.layout_pane_sidebar(tui, pane);
        if self.sync_draft(pane) {
            let text = pane.prompt.text();
            self.update_menu(tui, pane, &text);
        }
        self.render_menu(tui, pane, &theme);
        let location_active = pane
            .location_missing
            .borrow()
            .as_ref()
            .is_some_and(|view| view.active());
        pane.composer_frame.visible(!location_active);
        pane.composer_bottom.visible(!location_active);
        pane.composer_top_host.visible(!location_active);
        pane.footer_slot_host.visible(!location_active);
        if location_active {
            pane.menu.root.visible(false);
        }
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

        // --- Header: flat OpenCode-style pane tab, with a clear active marker and minimal status ---
        let header_bg = if active {
            theme.background.raised.base
        } else {
            theme.background.base
        };
        pane.header.bg(header_bg);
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
        pane.sidebar.title.set_text(title_text.clone()).fg(theme.text.base);
        let accent = if active { theme.accent().step(200) } else { theme.text.muted };
        let mut title_spans: Vec<Span> = vec![
            format!("{} {}  ", if active { "▌" } else { " " }, index + 1).fg(accent),
            title_text.fg(if active {
                theme.text.base
            } else {
                theme.text.muted
            }),
        ];
        if active {
            title_spans = title_spans.into_iter().map(|span| span.bold()).collect();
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
            Link::Online if running => "working",
            Link::Online => "ready",
            Link::Connecting => "connecting",
            Link::Offline(_) => "offline",
        };
        pane.header_status
            .set_text(format!("{dot} {status_extra}"))
            .fg(dot_color);
        let _ = &label;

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
        let placeholder = if pane.shell_mode.get() {
            "Run a command… \"ls -la\"".to_owned()
        } else {
            match (&link, &session) {
                (Link::Online, Some(_)) => {
                    let example = PLACEHOLDERS[(index + (pane.id as usize)) % PLACEHOLDERS.len()];
                    format!("Ask anything… \"{example}\"")
                }
                (Link::Online, None) => "Choose a chat with alt+↑, or alt+t for a temporary one…".to_owned(),
                (Link::Connecting, _) => "Connecting…".to_owned(),
                (Link::Offline(_), _) => "Server offline…".to_owned(),
            }
        };
        pane.prompt.placeholder(placeholder);

        // Metadata line inside the composer, as the real prompt shows it.
        let mut meta_spans: Vec<Span> = Vec::new();
        if pane.shell_mode.get() {
            meta_spans.push("Shell".fg(theme.text.base));
        } else if let Some(info) = &info {
            let agent = info
                .agent
                .as_ref()
                .map(|agent| agent.0.clone())
                .unwrap_or_else(|| "build".to_owned());
            meta_spans.push(opencode_tui_ui::tool_info::titlecase(&agent).fg(agent_color));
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
                meta_spans.push("  ".fg(Color::TRANSPARENT));
                let armed = pane.interrupt_armed.get() > 0;
                if armed {
                    meta_spans.push("esc".fg(theme.text.feedback.warning.base));
                    meta_spans.push(" again to interrupt".fg(theme.text.feedback.warning.base));
                } else {
                    meta_spans.push("esc ".fg(theme.text.base));
                    meta_spans.push("interrupt".fg(theme.text.muted));
                }
            }
        } else if session.is_none() && link == Link::Online {
            meta_spans.push("no chat selected".fg(theme.text.muted));
        }
        pane.meta.set_text(meta_spans);
        self.render_attachments(tui, pane, &theme);
        if location_active {
            pane.attachment_host.visible(false);
        }

        // --- Context / usage footer, like the main prompt footer ---
        let messages: Vec<SessionMessageInfo> = match (&link, &session, &data) {
            (Link::Online, Some(session), Some(data)) => {
                data.read(|state| state.messages(session).to_vec())
            }
            _ => Vec::new(),
        };
        let has_prompt_footer = pane
            .footer_slot
            .borrow()
            .as_ref()
            .is_some_and(|slot| !slot.is_empty());
        pane.footer_row.visible(ro.context_indicator && !has_prompt_footer && !location_active);
        if ro.context_indicator && !has_prompt_footer && !location_active {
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
                    let color = if percent >= FULL_CONTEXT {
                        theme.text.feedback.error.base
                    } else if percent >= NEAR_CONTEXT {
                        theme.text.feedback.warning.base
                    } else {
                        theme.text.muted
                    };
                    let compact = compact_context(usage.tokens);
                    let text = match usage.percent {
                        Some(_) => format!("{compact} ({percent}%)"),
                        None => compact,
                    };
                    spans.push(text.fg(color));
                }
                if cost.is_finite() && cost > 0.0 {
                    if !spans.is_empty() {
                        spans.push(" · ".fg(theme.text.muted));
                    }
                    spans.push(crate::plugins::sidebar_context::money(cost).fg(theme.text.muted));
                }
                if agents > 0 {
                    if !spans.is_empty() {
                        spans.push(" · ".fg(theme.text.muted));
                    }
                    spans.push(format!("{agents} agent{}", if agents == 1 { "" } else { "s" }).fg(theme.text.muted));
                }
            }
            pane.footer.set_text(spans);
        }

        // --- Transcript ---
        let timestamp_mode = ro.timestamp_mode();
        let find_query = if pane.find_open.get() {
            pane.find_query.borrow().trim().to_lowercase()
        } else {
            String::new()
        };
        let visible: Vec<&SessionMessageInfo> = if find_query.is_empty() {
            messages.iter().collect()
        } else {
            messages
                .iter()
                .filter(|message| {
                    serde_json::to_string(message)
                        .unwrap_or_default()
                        .to_lowercase()
                        .contains(&find_query)
                })
                .collect()
        };
        let mut hasher = DefaultHasher::new();
        session.as_ref().map(|id| id.0.as_str()).hash(&mut hasher);
        link_signature(&link).hash(&mut hasher);
        pane.toggles_rev.get().hash(&mut hasher);
        info.as_ref()
            .and_then(|info| info.revert.as_ref().map(|revert| revert.message_id.0.clone()))
            .hash(&mut hasher);
        find_query.hash(&mut hasher);
        visible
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
        if info.as_ref().is_some_and(|info| info.revert.is_some()) {
            let redo = Text::new(&tui.app, "↶ Reverted · click to redo")
                .fg(theme.text.feedback.warning.base)
                .shrink(0.0);
            let weak = tui.weak();
            let pane_id = pane.id;
            redo.mouse_pointer(MousePointer::POINTER).on_click(move |_, _| {
                if let Some(tui) = weak.upgrade() {
                    let inner_weak = weak.clone();
                    tui.app.defer(move |_| {
                        if let Some(tui) = inner_weak.upgrade() {
                            tui.side_view.pane_action(&tui, pane_id, "session.redo");
                        }
                    });
                }
            });
            pane.transcript.add(
                &View::new(&tui.app)
                    .padding_edge(Edge::Left, 3)
                    .padding_edge(Edge::Bottom, 1)
                    .shrink(0.0)
                    .child(&redo),
            );
        }
        if visible.is_empty() {
            let (text, color) = if !messages.is_empty() && !find_query.is_empty() {
                (format!("No messages match \"{}\".", pane.find_query.borrow().trim()), theme.text.muted)
            } else {
                match (&link, &session) {
                    (Link::Offline(error), _) => (
                        format!("Server unavailable — {error}"),
                        theme.text.feedback.error.base,
                    ),
                    (Link::Connecting, _) => ("Connecting…".to_owned(), theme.text.muted),
                    (Link::Online, None) => (
                        "No chat open. Choose a saved chat or start a temporary one.".to_owned(),
                        theme.text.muted,
                    ),
                    (Link::Online, Some(_)) => (
                        "No messages yet — write below to start.".to_owned(),
                        theme.text.muted,
                    ),
                }
            };
            pane.transcript.add(
                &View::new(&tui.app)
                    .padding_edge(Edge::Left, 3)
                    .child(&Text::new(&tui.app, text).fg(color).wrap(WrapMode::Word)),
            );
            let chip_weak = tui.weak();
            let pane_id = pane.id;
            let chip = |label: &str, action: &'static str| {
                let weak = chip_weak.clone();
                let label = Text::new(&tui.app, label).fg(theme.accent().step(500)).shrink(0.0);
                label.mouse_pointer(MousePointer::POINTER).on_click(move |_, _| {
                    if let Some(tui) = weak.upgrade() {
                        let inner_weak = weak.clone();
                        tui.app.defer(move |_| {
                            if let Some(tui) = inner_weak.upgrade() {
                                tui.side_view.pane_action(&tui, pane_id, action);
                            }
                        });
                    }
                });
                label
            };
            let chips = View::new(&tui.app).row().gap(2).padding_edge(Edge::Left, 3).shrink(0.0);
            let mut any = false;
            match (&link, &session) {
                (Link::Offline(_), _) => {
                    chips.add(&chip("Choose server", "server"));
                    any = true;
                }
                (Link::Online, None) => {
                    chips.add(&chip("Choose chat", "chat"));
                    chips.add(&chip("New temporary chat", "temp"));
                    any = true;
                }
                (Link::Online, Some(_)) if !find_query.is_empty() => {
                    chips.add(&chip("Clear find", "find_close"));
                    any = true;
                }
                (Link::Online, Some(_)) => {
                    chips.add(&chip("Find in session", "find"));
                    chips.add(&chip("Session actions", "menu"));
                    any = true;
                }
                _ => {}
            }
            if any {
                pane.transcript.add(&chips);
            }
        } else {
            let hide_thinking = tui
                .config()
                .info
                .session
                .as_ref()
                .and_then(|session| session.thinking)
                .is_none_or(|thinking| thinking == opencode_local::cli_config::Visibility::Hide);
            for message in visible {
                let context = MessageContext {
                    hide_thinking,
                    timestamp_mode,
                    agent_color,
                    find_query: find_query.clone(),
                };
                render_message(tui, pane, &theme, message, &context);
            }
        }
        pane.scroll.scroll_to_bottom();
    }

    fn save_draft(&self, pane: &SidePane) {
        let Some(session) = pane.session.borrow().clone() else { return };
        let text = pane.prompt.text();
        if text.is_empty() {
            self.0.drafts.borrow_mut().remove(&session);
        } else {
            self.0.drafts.borrow_mut().insert(session, (text, pane.prompt.cursor_offset()));
        }
    }

    fn sync_draft(&self, pane: &SidePane) -> bool {
        let current = pane.session.borrow().clone();
        let previous = pane.draft_for.borrow().clone();
        if previous == current {
            return false;
        }
        if let Some(previous) = previous {
            let text = pane.prompt.text();
            if text.is_empty() {
                self.0.drafts.borrow_mut().remove(&previous);
            } else {
                self.0.drafts.borrow_mut().insert(previous, (text, pane.prompt.cursor_offset()));
            }
        }
        *pane.draft_for.borrow_mut() = current.clone();
        pane.history.reset();
        pane.shell_mode.set(false);
        pane.interrupt_armed.set(0);
        pane.attachments.borrow_mut().clear();
        pane.file_mentions.borrow_mut().clear();
        pane.restored_undo.borrow_mut().take();
        if let Some(session) = current {
            let draft = self.0.drafts.borrow().get(&session).cloned();
            if let Some((text, cursor)) = draft {
                pane.prompt.set_text(&text);
                let end = opencode_tui_ui::prompt_input::end(&pane.prompt);
                pane.prompt.set_cursor_offset(cursor.min(end));
            } else {
                pane.prompt.set_text("");
            }
        } else {
            pane.prompt.set_text("");
        }
        true
    }

    fn clear_pane_text(&self, tui: &Rc<Tui>, pane_id: u64) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        set_pane_text(tui, &pane, "");
        pane.restored_undo.borrow_mut().take();
        self.clear_menu(&pane);
        self.save_draft(&pane);
        self.render_pane(tui, &pane);
    }

    fn text_changed(&self, tui: &Rc<Tui>, pane_id: u64, text: &str) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        pane.restored_undo.borrow_mut().take();
        self.save_draft(&pane);
        self.update_menu(tui, &pane, text);
        self.render_pane(tui, &pane);
    }

    fn update_menu(&self, tui: &Tui, pane: &Rc<SidePane>, text: &str) {
        let request = pane.menu.request.get() + 1;
        pane.menu.request.set(request);
        let Some((mode, _start, query)) = completion_context(text) else {
            pane.menu.items.borrow_mut().clear();
            pane.menu.selected.set(0);
            pane.menu.open.set(false);
            return;
        };
        pane.menu.mode.set(mode);
        let items = match mode {
            MenuMode::Slash => slash_items(tui, pane, text),
            MenuMode::Mention => mention_items(tui, pane, &query),
            MenuMode::Directory => directory_items(tui, pane, &query),
        };
        let count = items.len();
        pane.menu.items.replace(items);
        pane.menu.selected.set(pane.menu.selected.get().min(count.saturating_sub(1)));
        pane.menu.open.set(count > 0);
        if mode == MenuMode::Slash || query.is_empty() && mode == MenuMode::Directory {
            return;
        }
        // File/directory completion runs off the UI thread against the pane's own client.
        let Some(data) = pane.data.borrow().clone() else { return };
        let directory = pane_location_query(pane);
        let client = data.client().clone();
        let query_for_find = query.clone();
        let request_query = query;
        let request_mode = mode;
        let weak = tui.weak();
        let pane_id = pane.id;
        let kind = (mode == MenuMode::Directory).then_some(FileSystemEntryType::Directory);
        tui.app.spawn(
            async move {
                let input = FileFindInput {
                    location: directory,
                    query: query_for_find,
                    r#type: kind,
                    limit: Some(12),
                };
                client.file_find(&input).await.map(|output| output.data).map_err(|error| error.to_string())
            },
            move |_, result| {
                let Some(tui) = weak.upgrade() else { return };
                let Some(pane) = tui.side_view.pane_by_id(pane_id) else { return };
                if pane.menu.request.get() != request {
                    return;
                }
                let current = pane.prompt.text();
                let Some((mode, _start, query)) = completion_context(&current) else { return };
                if mode != request_mode || query != request_query {
                    return;
                }
                let Ok(entries) = result else { return };
                let base = pane.directory.borrow().clone();
                let mut items = pane.menu.items.borrow_mut();
                for entry in entries {
                    match request_mode {
                        MenuMode::Mention => {
                            if entry.r#type == FileSystemEntryType::Directory {
                                continue;
                            }
                            let path = entry.path.0;
                            let display = format!("@{path}");
                            if items.iter().any(|item| item.display == display) {
                                continue;
                            }
                            let server_path = resolve_path(&base, &path);
                            let uri = crate::prompt::autocomplete::reference::server_file_url(&server_path);
                            items.push(SlashItem {
                                name: path.clone(),
                                display,
                                description: "file".to_owned(),
                                action: SlashAction::FileMention {
                                    insert: format!("@{path} "),
                                    uri,
                                    name: path.clone(),
                                    path,
                                },
                            });
                        }
                        MenuMode::Directory => {
                            if entry.r#type != FileSystemEntryType::Directory {
                                continue;
                            }
                            let path = resolve_path(&base, &entry.path.0);
                            if items.iter().any(|item| item.name == path) {
                                continue;
                            }
                            items.push(SlashItem {
                                name: path.clone(),
                                display: path.clone(),
                                description: "directory".to_owned(),
                                action: SlashAction::Directory { path },
                            });
                        }
                        MenuMode::Slash => {}
                    }
                }
                items.truncate(8);
                if !items.is_empty() {
                    pane.menu.open.set(true);
                }
                drop(items);
                tui.side_view.render_pane(&tui, &pane);
            },
        );
    }

    fn clear_menu(&self, pane: &SidePane) {
        pane.menu.open.set(false);
        pane.menu.items.borrow_mut().clear();
        pane.menu.selected.set(0);
        pane.menu.request.set(pane.menu.request.get() + 1);
    }

    fn menu_command(&self, tui: &Rc<Tui>, pane_id: u64, action: MenuCommand) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        match action {
            MenuCommand::Move(delta) => {
                let count = pane.menu.items.borrow().len();
                if count == 0 {
                    return;
                }
                let current = pane.menu.selected.get() as isize;
                pane.menu.selected.set((current + delta).rem_euclid(count as isize) as usize);
            }
            MenuCommand::Hide => {
                pane.menu.open.set(false);
            }
            MenuCommand::Accept => {
                let item = pane.menu.items.borrow().get(pane.menu.selected.get()).cloned();
                let Some(item) = item else {
                    pane.menu.open.set(false);
                    return;
                };
                let mode = pane.menu.mode.get();
                let text = pane.prompt.text();
                self.clear_menu(&pane);
                match item.action {
                    SlashAction::Command { id, arguments } => {
                        if arguments {
                            let text = format!("/{} ", item.name);
                            set_pane_text(tui, &pane, &text);
                        } else {
                            set_pane_text(tui, &pane, "");
                            let mut handled = false;
                            if let (Some(data), Some(session)) =
                                (pane.data.borrow().clone(), pane.session.borrow().clone())
                            {
                                handled = self.run_pane_action(tui, &pane, &data, &session, &id, None);
                            }
                            if !handled {
                                if self.requires_session_context(&id) {
                                    let name = id.rsplit('.').next().unwrap_or(&id);
                                    toasts_warn(tui, &format!("/{name} is not available in another session's Side View pane"));
                                } else {
                                    let session = pane.session.borrow().clone();
                                    tui.prompt.after_interrupts(tui, session.as_ref(), move |tui| {
                                        tui.keymap.dispatch(&id, None);
                                    });
                                }
                            }
                        }
                    }
                    SlashAction::Server { name } => {
                        let text = format!("/{name} ");
                        set_pane_text(tui, &pane, &text);
                    }
                    SlashAction::Mention { insert } => {
                        let updated = match mode {
                            MenuMode::Mention => match mention_start(&text) {
                                Some(at) => format!("{}{}", &text[..at], insert),
                                None => text.clone(),
                            },
                            _ => text.clone(),
                        };
                        set_pane_text(tui, &pane, &updated);
                        let rest = pane.prompt.text();
                        self.update_menu(tui, &pane, &rest);
                    }
                    SlashAction::FileMention { insert, uri, name, path } => {
                        let updated = match mode {
                            MenuMode::Mention => match mention_start(&text) {
                                Some(at) => format!("{}{}", &text[..at], insert),
                                None => text.clone(),
                            },
                            _ => text.clone(),
                        };
                        pane.file_mentions.borrow_mut().insert(path, (uri, name));
                        set_pane_text(tui, &pane, &updated);
                        let rest = pane.prompt.text();
                        self.update_menu(tui, &pane, &rest);
                    }
                    SlashAction::Directory { path } => {
                        let updated = match mode {
                            MenuMode::Directory => format!("/cd {path}"),
                            _ => text.clone(),
                        };
                        set_pane_text(tui, &pane, &updated);
                        self.save_draft(&pane);
                        self.render_pane(tui, &pane);
                        return;
                    }
                }
                self.save_draft(&pane);
            }
        }
        self.render_pane(tui, &pane);
    }

    /// Escape: arm the focused pane's interrupt, and send it on the second press (`esc … esc` like the real prompt).
    fn escape(&self, tui: &Rc<Tui>) {
        let Some(pane) = self.focused_pane() else { return };
        self.interrupt_pane(tui, &pane);
    }

    fn interrupt_pane(&self, tui: &Rc<Tui>, pane: &Rc<SidePane>) {
        let running = match (pane.data.borrow().clone(), pane.session.borrow().clone()) {
            (Some(data), Some(session)) => data.read(|state| state.status(&session) == SessionStatus::Running),
            _ => false,
        };
        if !running {
            return;
        }
        pane.interrupt_armed.set(pane.interrupt_armed.get() + 1);
        if let Some(timer) = pane.interrupt_timer.take() {
            tui.app.cancel_timer(timer);
        }
        let weak = tui.weak();
        let pane_id = pane.id;
        pane.interrupt_timer.set(Some(tui.app.set_timeout(Duration::from_secs(5), move |_| {
            if let Some(tui) = weak.upgrade()
                && let Some(pane) = tui.side_view.pane_by_id(pane_id)
            {
                pane.interrupt_armed.set(0);
                tui.side_view.render_pane(&tui, &pane);
            }
        })));
        if pane.interrupt_armed.get() >= 2 {
            pane.interrupt_armed.set(0);
            if let Some(timer) = pane.interrupt_timer.take() {
                tui.app.cancel_timer(timer);
            }
            let (Some(data), Some(session)) = (pane.data.borrow().clone(), pane.session.borrow().clone()) else {
                return;
            };
            let client = data.client().clone();
            let input = SessionInterruptInput { session_id: session, resume: Some(true) };
            let weak = tui.weak();
            let pane_id = pane.id;
            tui.app.spawn(
                async move {
                    if let Err(error) = client.session_interrupt(&input).await {
                        log::warn!("side view interrupt failed: {error}");
                    }
                    Ok::<_, String>(())
                },
                move |_, _| {
                    if let Some(tui) = weak.upgrade()
                        && let Some(pane) = tui.side_view.pane_by_id(pane_id)
                    {
                        tui.side_view.render_pane(&tui, &pane);
                    }
                },
            );
        }
        self.render_pane(tui, pane);
    }

    /// Submit the focused pane's prompt through the real command/inbox pipeline: slash commands dispatch the keymap
    /// command, server commands go through `session.command`, and plain prompts are admitted by the pane's store.
    fn submit_pane(self: &SideView, tui: &Rc<Tui>, pane_id: u64, delivery: SessionInboxDelivery) -> bool {
        let Some(pane) = self.pane_by_id(pane_id) else { return false };
        let Some(data) = pane.data.borrow().clone() else {
            tui.toasts.show(ToastOptions::new(Variant::Info, "Still connecting to the server…"));
            return false;
        };
        let Some(session) = pane.session.borrow().clone() else {
            self.choose_chat(tui);
            return false;
        };
        let text = pane.prompt.text();
        let trimmed = text.trim();
        if trimmed.is_empty() && pane.attachments.borrow().is_empty() {
            return false;
        }
        let queue = delivery == SessionInboxDelivery::Queue;
        if matches!(trimmed, "exit" | "quit" | ":q") {
            if queue {
                toasts_warn(tui, "This prompt cannot be queued");
                return false;
            }
            set_pane_text(tui, &pane, "");
            self.clear_menu(&pane);
            self.save_draft(&pane);
            self.render_pane(tui, &pane);
            tui.keymap.dispatch("app.exit", None);
            return true;
        }
        if pane.shell_mode.get() {
            if queue {
                toasts_warn(tui, "This prompt cannot be queued");
                return false;
            }
            self.append_history(tui, &data, &pane);
            set_pane_text(tui, &pane, "");
            self.clear_menu(&pane);
            self.save_draft(&pane);
            self.set_shell_mode(tui, pane_id, false);
            let client = data.client().clone();
            let input = SessionShellInput { session_id: session, id: None, command: text.clone() };
            let weak = tui.weak();
            tui.app.spawn(
                async move { client.session_shell(&input).await.map(|_| ()).map_err(|error| error.to_string()) },
                move |_, result| {
                    if let Err(error) = result
                        && let Some(tui) = weak.upgrade()
                    {
                        tui.toasts.error(format!("Failed to run shell command: {error}"));
                    }
                },
            );
            return true;
        }
        if let Some((name, arguments)) = slash_head(trimmed) {
            if queue {
                toasts_warn(tui, "This prompt cannot be queued");
                return false;
            }
            let commands = tui.keymap.commands();
            // Argument commands: pane-scoped session actions run against this pane's store; other commands
            // dispatch through the real keymap with their raw argument text.
            if let Some(command) = commands.iter().find(|command| {
                command.slash.as_ref().is_some_and(|slash| {
                    slash.arguments && (slash.name == name || slash.aliases.iter().any(|alias| alias == &name))
                })
            }) {
                let id = command.id.clone();
                set_pane_text(tui, &pane, "");
                self.clear_menu(&pane);
                self.save_draft(&pane);
                self.render_pane(tui, &pane);
                if self.run_pane_action(tui, &pane, &data, &session, &id, Some(&arguments)) {
                    return true;
                }
                if self.requires_session_context(&id) {
                    let name = id.rsplit('.').next().unwrap_or(&id);
                    toasts_warn(tui, &format!("/{name} is not available in another session's Side View pane"));
                    return true;
                }
                tui.prompt.after_interrupts(tui, Some(&session), move |tui| {
                    tui.keymap.dispatch(&id, Some(&arguments));
                });
                return true;
            }
            // A zero-argument slash command typed out and submitted without picking it from the list.
            if let Some(command) = commands.iter().find(|command| {
                command.slash.as_ref().is_some_and(|slash| {
                    !slash.arguments
                        && arguments.is_empty()
                        && (slash.name == name || slash.aliases.iter().any(|alias| alias == &name))
                })
            }) {
                let id = command.id.clone();
                set_pane_text(tui, &pane, "");
                self.clear_menu(&pane);
                self.save_draft(&pane);
                self.render_pane(tui, &pane);
                if self.run_pane_action(tui, &pane, &data, &session, &id, None) {
                    return true;
                }
                if self.requires_session_context(&id) {
                    let name = id.rsplit('.').next().unwrap_or(&id);
                    toasts_warn(tui, &format!("/{name} is not available in another session's Side View pane"));
                    return true;
                }
                tui.prompt.after_interrupts(tui, Some(&session), move |tui| {
                    tui.keymap.dispatch(&id, None);
                });
                return true;
            }
            // Server-side commands (`command` catalog of the pane's location), with or without arguments.
            let server = server_commands(&data, &pane, &session)
                .into_iter()
                .find(|command| command.name == name);
            if let Some(command) = server {
                let name = command.name.clone();
                let (mention_files, agents, skills) = pane_mentions(&data, &pane, &session, &arguments);
                let mut files = pane.attachments.borrow().clone();
                for file in mention_files {
                    if !files.iter().any(|existing| existing.uri == file.uri) {
                        files.push(file);
                    }
                }
                self.append_history(tui, &data, &pane);
                set_pane_text(tui, &pane, "");
                self.clear_menu(&pane);
                pane.attachments.borrow_mut().clear();
                pane.file_mentions.borrow_mut().clear();
                pane.restored_undo.borrow_mut().take();
                self.save_draft(&pane);
                self.render_pane(tui, &pane);
                let client = data.client().clone();
                let input = SessionCommandInput {
                    session_id: session,
                    name,
                    text: arguments,
                    files: (!files.is_empty()).then_some(files),
                    agents: (!agents.is_empty()).then_some(agents),
                    skills: (!skills.is_empty()).then_some(skills),
                    delivery: Some(Some(delivery)),
                };
                let weak = tui.weak();
                tui.app.spawn(
                    async move { client.session_command(&input).await.map(|_| ()).map_err(|error| error.to_string()) },
                    move |_, result| {
                        if let Err(error) = result
                            && let Some(tui) = weak.upgrade()
                        {
                            tui.toasts.error(format!("Failed to run command: {error}"));
                        }
                    },
                );
                return true;
            }
            toasts_warn(tui, &format!("Unknown command /{name}"));
            return true;
        }
        self.append_history(tui, &data, &pane);
        let (mention_files, agents, skills) = pane_mentions(&data, &pane, &session, &text);
        let mut files = pane.attachments.borrow().clone();
        for file in mention_files {
            if !files.iter().any(|existing| existing.uri == file.uri) {
                files.push(file);
            }
        }
        set_pane_text(tui, &pane, "");
        self.clear_menu(&pane);
        pane.attachments.borrow_mut().clear();
        pane.file_mentions.borrow_mut().clear();
        pane.restored_undo.borrow_mut().take();
        self.save_draft(&pane);
        self.render_pane(tui, &pane);
        let input = SessionPromptInput {
            session_id: session,
            text: text.clone(),
            files: (!files.is_empty()).then_some(files),
            agents: (!agents.is_empty()).then_some(agents),
            skills: (!skills.is_empty()).then_some(skills),
            delivery: Some(Some(delivery)),
            ..SessionPromptInput::default()
        };
        let task = data.prompt(Prompt { input, gate: None, prepare: None });
        let weak = tui.weak();
        tui.app.spawn(task, move |_, result| {
            if let Err(error) = result
                && let Some(tui) = weak.upgrade()
            {
                tui.toasts.error(format!("Failed to send: {error}"));
            }
        });
        true
    }

    fn requires_session_context(&self, id: &str) -> bool {
        id.starts_with("session.")
            || id.starts_with("messages.")
            || matches!(id, "prompt.editor" | "prompt.skills" | "prompt.stash" | "prompt.stash.pop" | "prompt.stash.list")
    }

    /// Restores the prompt taken back by `/undo`, including its files (reading `media:` refs back to data URIs) and
    /// mention attachments; the pane's own store/client are used.
    fn restore_undo_prompt(&self, tui: &Rc<Tui>, pane: &Rc<SidePane>, user: SessionMessageUser) {
        let Some(data) = pane.data.borrow().clone() else { return };
        let prompt = crate::routes::session::actions::projected(
            &user.text,
            user.files.as_deref(),
            user.agents.as_deref(),
            user.skills.as_deref(),
        );
        let files = prompt["files"].as_array().cloned().unwrap_or_default();
        let refs: Vec<(usize, String, String)> = files
            .iter()
            .enumerate()
            .filter_map(|(index, file)| {
                let uri = file["uri"].as_str()?;
                let hash = crate::routes::session::messages::images::media_hash(uri)?.to_owned();
                let mime = file["mime"].as_str().unwrap_or("application/octet-stream").to_owned();
                Some((index, hash, mime))
            })
            .collect();
        if refs.is_empty() {
            self.apply_undo_prompt(tui, pane, prompt);
            return;
        }
        let client = data.client().clone();
        let weak = tui.weak();
        let pane_id = pane.id;
        tui.app.spawn(
            async move {
                let mut out = Vec::new();
                for (index, hash, mime) in refs {
                    let bytes = client
                        .experimental_media_get(&ExperimentalMediaGetInput { hash: MediaHash(hash) })
                        .await;
                    match bytes {
                        Ok(bytes) => {
                            use base64::Engine;
                            let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
                            out.push((index, Some(format!("data:{mime};base64,{encoded}"))));
                        }
                        Err(_) => out.push((index, None)),
                    }
                }
                Ok::<_, String>(out)
            },
            move |_, result| {
                let Some(tui) = weak.upgrade() else { return };
                let Some(pane) = tui.side_view.pane_by_id(pane_id) else { return };
                let mut prompt = prompt.clone();
                if let Ok(replacements) = result
                    && let Some(files) = prompt["files"].as_array_mut()
                {
                    let missing = replacements.iter().filter(|(_, replacement)| replacement.is_none()).count();
                    for (index, replacement) in replacements.into_iter().rev() {
                        match replacement {
                            Some(uri) => {
                                if let Some(file) = files.get_mut(index) {
                                    file["uri"] = Value::String(uri);
                                }
                            }
                            None => {
                                if index < files.len() {
                                    files.remove(index);
                                }
                            }
                        }
                    }
                    if missing > 0 {
                        toasts_warn(
                            &tui,
                            "An image in this message is no longer stored, so it can't be restored",
                        );
                    }
                }
                tui.side_view.apply_undo_prompt(&tui, &pane, prompt);
            },
        );
    }

    fn apply_undo_prompt(&self, tui: &Rc<Tui>, pane: &Rc<SidePane>, prompt: Value) {
        let text = prompt["text"].as_str().unwrap_or_default().to_owned();
        let existing = pane.prompt.text();
        let combined = if existing.is_empty() { text } else { format!("{existing}\n{text}") };
        set_pane_text(tui, pane, &combined);
        let files: Vec<PromptInputFileAttachment> = prompt["files"]
            .as_array()
            .map(|files| {
                files
                    .iter()
                    .filter_map(|file| {
                        let uri = file["uri"].as_str()?.to_owned();
                        let mention = file
                            .get("mention")
                            .cloned()
                            .and_then(|mention| serde_json::from_value::<PromptMention>(mention).ok());
                        Some(PromptInputFileAttachment {
                            uri,
                            source: None,
                            name: file["name"].as_str().map(str::to_owned),
                            description: file["description"].as_str().map(str::to_owned),
                            mention,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        {
            let mut attachments = pane.attachments.borrow_mut();
            for file in files {
                if !attachments.iter().any(|existing| existing.uri == file.uri) {
                    attachments.push(file);
                }
            }
        }
        pane.restored_undo.replace(Some(combined.clone()));
        self.update_menu(tui, pane, &combined);
        self.save_draft(pane);
        self.render_pane(tui, pane);
        if self.0.open.get() && self.focused_pane_id() == Some(pane.id) && !tui.dialogs.is_open() {
            tui.app.focus(&pane.prompt);
        }
    }

    fn append_history(&self, tui: &Tui, data: &Data, pane: &SidePane) {
        let server = data.client().base_url().to_string();
        tui.prompt.history.append(&tui.app, pane_snapshot(pane), server);
    }

    /// Pane-scoped session actions (`/cd`, `/compact`, `/undo`, `/redo`, `/rename`, `/copy`, `/copyid`, `/transcript`).
    /// Returns whether the command was handled; unsupported session-scoped commands warn instead of acting on the
    /// main route's session.
    fn run_pane_action(
        &self,
        tui: &Rc<Tui>,
        pane: &Rc<SidePane>,
        data: &Data,
        session: &SessionID,
        id: &str,
        input: Option<&str>,
    ) -> bool {
        let text_input = input.unwrap_or_default().trim();
        match id {
            "session.cd" => {
                if text_input.is_empty() {
                    tui.toasts.show(ToastOptions::new(Variant::Error, "Directory is required"));
                    return true;
                }
                let home = opencode_local::paths::home();
                let expanded = match text_input {
                    "~" => home.clone(),
                    _ => match text_input.strip_prefix("~/") {
                        Some(rest) => format!("{home}/{rest}"),
                        None => text_input.to_owned(),
                    },
                };
                let base = pane.directory.borrow().clone();
                let directory = crate::prompt::autocomplete::parse::resolve(
                    opencode_tui_ui::path::Flavor::NATIVE,
                    &base,
                    &expanded,
                );
                let client = data.client().clone();
                let input = SessionMoveInput {
                    session_id: session.clone(),
                    directory: AbsolutePath(directory.clone()),
                    delivery: None,
                };
                let weak = tui.weak();
                let data = data.clone();
                let session = session.clone();
                let pane_id = pane.id;
                tui.app.spawn(
                    async move { client.session_move(&input).await.map_err(|error| error.to_string()) },
                    move |_, result| match result {
                        Ok(()) => {
                            if let Some(tui) = weak.upgrade() {
                                if let Some(pane) = tui.side_view.pane_by_id(pane_id) {
                                    pane.directory.replace(directory.clone());
                                    tui.side_view.sync_pane(&tui, &pane);
                                    tui.side_view.render_pane(&tui, &pane);
                                }
                                tui.app.spawn(data.session_sync(&session, true), |_, _| {});
                            }
                        }
                        Err(error) => {
                            if let Some(tui) = weak.upgrade() {
                                tui.toasts
                                    .show(ToastOptions::new(Variant::Error, error).title("Failed to change directory"));
                            }
                        }
                    },
                );
                true
            }
            "session.compact" => {
                let model = data.read(|state| state.session(session).and_then(|info| info.model.clone()));
                tui.request(data.compact(session, model), |_, _| {});
                true
            }
            "session.undo" => {
                enum Source {
                    Pending,
                    Delivered,
                }
                let found = data.read(|state| {
                    let pending = state.pending(session);
                    state.messages(session).iter().rev().find_map(|message| match message {
                        SessionMessageInfo::User(user) if !user.text.trim().is_empty() => {
                            let queued = pending.iter().any(|item| {
                                matches!(item, SessionInboxInfo::User(queued) if queued.id == user.id)
                            });
                            Some((
                                user.id.clone(),
                                user.clone(),
                                if queued { Source::Pending } else { Source::Delivered },
                            ))
                        }
                        _ => None,
                    })
                });
                let Some((id, user, source)) = found else {
                    tui.toasts.show(
                        ToastOptions::new(Variant::Error, "Nothing to undo").duration(Duration::from_millis(3000)),
                    );
                    return true;
                };
                let client = data.client().clone();
                let target = session.clone();
                let session = session.clone();
                let weak = tui.weak();
                let pane_id = pane.id;
                let data = data.clone();
                tui.app.spawn(
                    async move {
                        match source {
                            Source::Pending => client
                                .session_inbox_cancel(&SessionInboxCancelInput { session_id: session.clone(), inbox_id: id })
                                .await
                                .map_err(|error| error.to_string()),
                            Source::Delivered => {
                                client
                                    .session_interrupt(&SessionInterruptInput { session_id: session.clone(), resume: None })
                                    .await
                                    .map_err(|error| error.to_string())?;
                                client
                                    .experimental_session_wait(&ExperimentalSessionWaitInput { session_id: session.clone() })
                                    .await
                                    .map_err(|error| error.to_string())?;
                                client
                                    .session_revert_stage(&SessionRevertStageInput {
                                        session_id: session.clone(),
                                        message_id: id,
                                        files: None,
                                    })
                                    .await
                                    .map(|_| ())
                                    .map_err(|error| error.to_string())
                            }
                        }
                    },
                    move |_, result| {
                        let Some(tui) = weak.upgrade() else { return };
                        if let Err(error) = result {
                            tui.toasts.error(error);
                            return;
                        }
                        if let Some(pane) = tui.side_view.pane_by_id(pane_id) {
                            tui.side_view.restore_undo_prompt(&tui, &pane, user.clone());
                        }
                        tui.app.spawn(data.session_sync(&target, true), |_, _| {});
                        tui.app.spawn(data.message_sync(&target), |_, _| {});
                        tui.app.spawn(data.pending_sync(&target), |_, _| {});
                    },
                );
                true
            }
            "session.redo" => {
                let client = data.client().clone();
                let input = SessionRevertClearInput { session_id: session.clone() };
                let weak = tui.weak();
                let data = data.clone();
                let target = session.clone();
                let pane_id = pane.id;
                let restored = pane.restored_undo.borrow().clone();
                tui.app.spawn(
                    async move { client.session_revert_clear(&input).await.map_err(|error| error.to_string()) },
                    move |_, result| {
                        let Some(tui) = weak.upgrade() else { return };
                        match result {
                            Ok(()) => {
                                if let Some(pane) = tui.side_view.pane_by_id(pane_id) {
                                    if let Some(restored) = &restored
                                        && pane.prompt.text() == *restored
                                    {
                                        set_pane_text(&tui, &pane, "");
                                        pane.attachments.borrow_mut().clear();
                                        pane.file_mentions.borrow_mut().clear();
                                        tui.side_view.update_menu(&tui, &pane, "");
                                        tui.side_view.save_draft(&pane);
                                        tui.side_view.render_pane(&tui, &pane);
                                    }
                                    pane.restored_undo.borrow_mut().take();
                                }
                                tui.app.spawn(data.session_sync(&target, true), |_, _| {});
                                tui.app.spawn(data.message_sync(&target), |_, _| {});
                                tui.app.spawn(data.pending_sync(&target), |_, _| {});
                            }
                            Err(error) => tui.toasts.error(error),
                        }
                    },
                );
                true
            }
            "session.rename" => {
                if text_input.is_empty() {
                    toasts_warn(tui, "Type a new title after /rename");
                    return true;
                }
                let client = data.client().clone();
                let input = SessionUpdateInput {
                    session_id: session.clone(),
                    title: Some(text_input.to_owned()),
                    ..SessionUpdateInput::default()
                };
                let weak = tui.weak();
                let data = data.clone();
                let target = session.clone();
                tui.app.spawn(
                    async move { client.session_update(&input).await.map(|_| ()).map_err(|error| error.to_string()) },
                    move |_, result| {
                        let Some(tui) = weak.upgrade() else { return };
                        match result {
                            Ok(()) => {
                                tui.app.spawn(data.session_sync(&target, true), |_, _| {});
                            }
                            Err(error) => tui.toasts.error(error),
                        }
                    },
                );
                true
            }
            "messages.copy" => {
                let text = data.read(|state| {
                    state.messages(session).iter().rev().find_map(|message| match message {
                        SessionMessageInfo::Assistant(assistant) => {
                            let text: String = assistant
                                .content
                                .iter()
                                .filter_map(|item| match item {
                                    SessionMessageAssistantContentItem::Text(text) => Some(text.text.as_str()),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            (!text.trim().is_empty()).then(|| text.trim().to_owned())
                        }
                        _ => None,
                    })
                });
                match text {
                    Some(text) if tui.app.copy_to_clipboard(&text) => {
                        tui.toasts.show(ToastOptions::new(Variant::Success, "Message copied to clipboard!"))
                    }
                    Some(_) => toasts_warn(tui, "Failed to copy to clipboard"),
                    None => toasts_warn(tui, "No assistant messages found"),
                }
                true
            }
            "session.copy.id" => {
                if tui.app.copy_to_clipboard(session.as_str()) {
                    tui.toasts.show(ToastOptions::new(Variant::Success, "Session ID copied to clipboard!"));
                } else {
                    toasts_warn(tui, "Failed to copy session ID");
                }
                true
            }
            "session.copy" => {
                let text = data.read(|state| {
                    state
                        .messages(session)
                        .iter()
                        .filter_map(|message| match message {
                            SessionMessageInfo::User(user) => Some(format!("## User\n\n{}", user.text)),
                            SessionMessageInfo::Assistant(assistant) => {
                                let text: String = assistant
                                    .content
                                    .iter()
                                    .filter_map(|item| match item {
                                        SessionMessageAssistantContentItem::Text(text) => Some(text.text.as_str()),
                                        _ => None,
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                (!text.trim().is_empty()).then(|| format!("## Assistant\n\n{text}"))
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n")
                });
                if text.trim().is_empty() {
                    toasts_warn(tui, "No transcript to copy");
                } else if tui.app.copy_to_clipboard(&text) {
                    tui.toasts.show(ToastOptions::new(Variant::Success, "Session transcript copied to clipboard!"));
                } else {
                    toasts_warn(tui, "Failed to copy session transcript");
                }
                true
            }
            "session.find" => {
                self.open_find(tui, pane.id);
                true
            }
            "session.timeline" | "session.fork" | "session.export" | "session.media.view" | "session.parent" => {
                toasts_warn(tui, &format!("/{} is not available in a Side View pane yet", id));
                true
            }
            _ => false,
        }
    }

    fn toggle_reasoning(&self, tui: &Rc<Tui>, pane_id: u64, key: String) {
        let Some(pane) = self.pane_by_id(pane_id) else { return };
        {
            let mut toggles = pane.toggles.borrow_mut();
            if !toggles.remove(&key) {
                toggles.insert(key);
            }
        }
        pane.toggles_rev.set(pane.toggles_rev.get() + 1);
        self.render_pane(tui, &pane);
        tui.app.request_redraw();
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
                    .map(|ssh| format!("ssh tunnel · {}", ssh.target()))
                    .unwrap_or_else(|| "ssh tunnel".into()),
                servers::ProfileKind::SshDevice => profile
                    .ssh
                    .as_ref()
                    .map(|ssh| format!("ssh device · {}", ssh.target()))
                    .unwrap_or_else(|| "ssh device".into()),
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
        self.save_draft(&pane);
        pane.permission.borrow_mut().take();
        pane.permission_host.clear();
        pane.queued.borrow_mut().take();
        pane.loops.borrow_mut().take();
        pane.forms.borrow_mut().take();
        pane.location_missing.borrow_mut().take();
        pane.location_checked.borrow_mut().take();
        pane.composer_top_slot.borrow_mut().take();
        pane.footer_slot.borrow_mut().take();
        pane.sidebar.slots.borrow_mut().clear();
        pane.sidebar.content.clear();
        pane.sidebar.footer.clear();
        pane.queued_host.clear();
        pane.loop_host.clear();
        pane.forms_host.clear();
        pane.location_host.clear();
        pane.composer_top_host.clear();
        pane.footer_slot_host.clear();
        *pane.host.borrow_mut() = None;
        if let Some(timer) = pane.interrupt_timer.take() {
            tui.app.cancel_timer(timer);
        }
        let textarea_id = pane.prompt.id();
        let find_id = pane.find_input.id();
        tui.extra_textareas
            .borrow_mut()
            .retain(|textarea| textarea.id() != textarea_id && textarea.id() != find_id);
        let layers = std::mem::take(&mut *pane.layers.borrow_mut());
        tui.app.defer(move |_| drop(layers));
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
    crate::features::ro_settings::timestamp(mode, ms)
}

/// Compact context tokens, like OpenCode's footer: `980`, `4.2K`, `176.0K`, `1.2M`.
fn compact_context(tokens: f64) -> String {
    if tokens >= 999_950.0 {
        format!("{:.1}M", tokens / 1_000_000.0)
    } else if tokens >= 1_000.0 {
        format!("{:.1}K", tokens / 1_000.0)
    } else {
        format!("{tokens:.0}")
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

struct MessageContext {
    hide_thinking: bool,
    timestamp_mode: TimestampMode,
    agent_color: Color,
    find_query: String,
}

/// Text with case-insensitive find matches highlighted inline (the transcript filter highlights what it shows).
fn highlighted_text(app: &App, theme: &Theme, text: &str, query: &str, fg: Color) -> Text {
    let text = text.trim();
    let widget = Text::new(app, "").wrap(WrapMode::Word);
    let query = query.trim();
    if query.is_empty() {
        widget.set_text(vec![Span::styled(text.to_owned(), Style::new().fg(fg))]);
        return widget;
    }
    let lower = text.to_lowercase();
    if lower.len() != text.len() {
        widget.set_text(vec![Span::styled(text.to_owned(), Style::new().fg(fg))]);
        return widget;
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut cursor = 0usize;
    while let Some(relative) = lower[cursor..].find(query) {
        let start = cursor + relative;
        let end = start + query.len();
        if start > cursor {
            spans.push(Span::styled(text[cursor..start].to_owned(), Style::new().fg(fg)));
        }
        spans.push(Span::styled(
            text[start..end].to_owned(),
            Style::new()
                .fg(theme.background.base)
                .bg(theme.text.feedback.warning.base)
                .bold(),
        ));
        cursor = end;
        if query.is_empty() {
            break;
        }
    }
    if cursor < text.len() {
        spans.push(Span::styled(text[cursor..].to_owned(), Style::new().fg(fg)));
    }
    widget.set_text(spans);
    widget
}

fn render_message(
    tui: &Tui,
    pane: &Rc<SidePane>,
    theme: &Theme,
    message: &SessionMessageInfo,
    context: &MessageContext,
) {
    let app = &tui.app;
    let agent_color = context.agent_color;
    let timestamp_mode = context.timestamp_mode;
    match message {
        SessionMessageInfo::User(user) => {
            let text = user.text.trim();
            if text.is_empty() {
                return;
            }
            let raised = theme.background.raised.base;
            let body_text = highlighted_text(app, theme, text, &context.find_query, theme.text.base);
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
            if let Some(agents) = user.agents.as_ref().filter(|agents| !agents.is_empty()) {
                let names: Vec<String> = agents
                    .iter()
                    .map(|agent| agent.name.as_str().to_owned())
                    .collect();
                body = body.child(
                    &Text::new(app, format!("agents · {}", names.join(", ")))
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
            for (part_index, item) in assistant.content.iter().enumerate() {
                match item {
                    SessionMessageAssistantContentItem::Text(text) => {
                        let text = text.text.trim();
                        if text.is_empty() {
                            continue;
                        }
                        let body = if context.find_query.is_empty() {
                            let markdown = crate::plugins::host::markdown(tui);
                            markdown.set_markdown(text);
                            markdown.streaming(streaming);
                            View::new(app).padding_edge(Edge::Left, 3).shrink(0.0).child(&markdown)
                        } else {
                            let highlighted =
                                highlighted_text(app, theme, text, &context.find_query, theme.text.base);
                            View::new(app).padding_edge(Edge::Left, 3).shrink(0.0).child(&highlighted)
                        };
                        pane.transcript.add(&body);
                    }
                    SessionMessageAssistantContentItem::Reasoning(reasoning) => {
                        render_reasoning(
                            tui,
                            pane,
                            theme,
                            assistant,
                            reasoning,
                            part_index,
                            timestamp_mode,
                            context.hide_thinking,
                            streaming,
                            &context.find_query,
                        );
                    }
                    SessionMessageAssistantContentItem::Tool(tool) => {
                        // Todos render as the real checklist when the list is available in the tool input.
                        let todo_input = serde_json::to_value(tool)
                            .ok()
                            .and_then(|value| value.pointer("/state/input").cloned())
                            .unwrap_or(Value::Null);
                        let todo_items = if matches!(tool.name.as_str(), "todo" | "todowrite") {
                            parse_todos(&todo_input)
                        } else {
                            Vec::new()
                        };
                        if !todo_items.is_empty() && tool.state.tag() == "completed" {
                            let list = View::new(app).column().shrink(0.0).padding_edge(Edge::Left, 3).gap(0);
                            list.add(
                                &View::new(app).padding_edge(Edge::Left, 1).child(
                                    &Text::new(app, "# Todos").fg(theme.text.muted).wrap(WrapMode::None),
                                ),
                            );
                            for todo in &todo_items {
                                let item = crate::routes::session::tools::todo::item(app, theme, todo);
                                list.add(&View::new(app).padding_edge(Edge::Left, 2).child(&item));
                            }
                            pane.transcript.add(&list);
                            continue;
                        }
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
        SessionMessageInfo::Shell(shell) => {
            let glyph = match shell.status {
                SessionMessageShellStatus::Running => "◌",
                SessionMessageShellStatus::Exited | SessionMessageShellStatus::Timeout => "✓",
                SessionMessageShellStatus::Killed => "✗",
                _ => "•",
            };
            let color = match shell.status {
                SessionMessageShellStatus::Running => theme.accent().step(200),
                SessionMessageShellStatus::Killed => theme.text.feedback.error.base,
                _ => theme.text.muted,
            };
            let mut lines = vec![format!("{glyph} $ {}", shell.command)];
            if let Some(output) = &shell.output
                && !output.output.trim().is_empty()
            {
                let tail: String = output.output.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
                lines.push(tail);
            }
            let text = lines.join("\n");
            pane.transcript.add(
                &View::new(app).padding_edge(Edge::Left, 3).child(
                    &Text::new(app, text)
                        .fg(color)
                        .wrap(WrapMode::Word),
                ),
            );
        }
        SessionMessageInfo::Skill(skill) => {
            let text = format!("⚡ skill · {}", skill.name.as_str());
            pane.transcript.add(
                &View::new(app).padding_edge(Edge::Left, 3).child(
                    &Text::new(app, text)
                        .fg(theme.text.muted)
                        .wrap(WrapMode::Word),
                ),
            );
        }
        SessionMessageInfo::Compaction(compaction) => {
            let (label, summary) = match compaction {
                SessionMessageCompaction::Running(running) => ("Compacting…", running.summary.as_str()),
                SessionMessageCompaction::Completed(completed) => ("Compacted", completed.summary.as_str()),
                SessionMessageCompaction::Failed(failed) => ("Compaction failed", failed.error.message.as_str()),
                SessionMessageCompaction::Unknown(_) => ("Compaction", ""),
            };
            let summary = truncate(summary.trim(), 160);
            let text = if summary.is_empty() {
                label.to_owned()
            } else {
                format!("{label} · {summary}")
            };
            pane.transcript.add(
                &View::new(app).padding_edge(Edge::Left, 3).child(
                    &Text::new(app, text)
                        .fg(theme.text.muted)
                        .wrap(WrapMode::Word),
                ),
            );
        }
        SessionMessageInfo::AgentSwitched(switched) => {
            pane.transcript.add(
                &View::new(app).padding_edge(Edge::Left, 3).child(
                    &Text::new(app, format!("Agent · {}", switched.agent.0))
                        .fg(theme.text.muted)
                        .wrap(WrapMode::None),
                ),
            );
        }
        SessionMessageInfo::ModelSwitched(switched) => {
            let model = format!("{}/{}", switched.model.provider_id.0, switched.model.id);
            pane.transcript.add(
                &View::new(app).padding_edge(Edge::Left, 3).child(
                    &Text::new(app, format!("Model · {}", model))
                        .fg(theme.text.muted)
                        .wrap(WrapMode::None),
                ),
            );
        }
        SessionMessageInfo::LocationSwitched(switched) => {
            pane.transcript.add(
                &View::new(app).padding_edge(Edge::Left, 3).child(
                    &Text::new(app, format!("Directory · {}", switched.location.directory.0))
                        .fg(theme.text.muted)
                        .wrap(WrapMode::None),
                ),
            );
        }
        SessionMessageInfo::Idle(idle) => {
            if let Some(error) = &idle.error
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
        _ => {}
    }
}

/// Expandable reasoning block matching the real transcript's "Thought"/"Thinking" header and body.
fn render_reasoning(
    tui: &Tui,
    pane: &Rc<SidePane>,
    theme: &Theme,
    message: &SessionMessageAssistant,
    part: &SessionMessageAssistantReasoning,
    index: usize,
    timestamp_mode: TimestampMode,
    hide_thinking: bool,
    streaming: bool,
    find_query: &str,
) {
    let app = &tui.app;
    let content = real_reasoning::shown(part);
    if content.trim().is_empty() {
        return;
    }
    let key = format!("reasoning {} {}", message.id, index);
    let matches_find = !find_query.is_empty() && content.to_lowercase().contains(find_query);
    let expanded = !hide_thinking || matches_find || pane.toggles.borrow().contains(&key);
    let time = part.time.as_ref();
    let done = time.and_then(|time| time.completed).is_some() || message.time.completed.is_some();
    let end = time.and_then(|time| time.completed).or(message.time.completed);
    let start = time.map_or(message.time.created, |time| time.created);
    let duration = done.then(|| {
        opencode_tui_ui::locale::duration((end.unwrap_or(0.0) - start).max(0.0))
    });
    let warning = theme.text.feedback.warning.base;
    let dim = warning.with_alpha(153);
    let fg = match (hide_thinking, done) {
        (false, _) => dim,
        (true, false) => theme.text.base,
        (true, true) if expanded => warning,
        (true, true) => dim,
    };
    let border = theme.decrease(&theme.background.base, 1);
    let summary = if hide_thinking && !expanded {
        real_reasoning::summary(&content)
    } else {
        None
    };
    let header_row = View::new(app).row().gap(1).shrink(0.0);
    if hide_thinking {
        header_row.add(
            &Text::new(app, if expanded { "-" } else { "+" })
                .width(1)
                .shrink(0.0)
                .fg(fg),
        );
    }
    let mut label = if done { "Thought" } else { "Thinking" }.to_owned();
    if let Some(summary) = &summary {
        label.push_str(": ");
        label.push_str(summary);
        if let Some(duration) = &duration {
            label.push_str(" · ");
            label.push_str(duration);
        }
    } else if let Some(duration) = &duration {
        label.push_str(if hide_thinking && expanded { " · " } else { ": " });
        label.push_str(duration);
    }
    header_row.add(&Text::new(app, label).fg(fg).wrap(WrapMode::None).truncate(true));
    if hide_thinking {
        let border_header = View::new(app)
            .border(BorderStyle::Heavy)
            .border_sides(if expanded { Sides::LEFT } else { Sides::NONE })
            .border_color(border)
            .child(&header_row);
        let weak = tui.weak();
        let pane_id = pane.id;
        let toggle_key = key.clone();
        border_header.mouse_pointer(MousePointer::POINTER).on_click(move |_, _| {
            if let Some(tui) = weak.upgrade() {
                let key = toggle_key.clone();
                let inner_weak = weak.clone();
                tui.app.defer(move |_| {
                    if let Some(tui) = inner_weak.upgrade() {
                        tui.side_view.toggle_reasoning(&tui, pane_id, key.clone());
                    }
                });
            }
        });
        let _ = timestamp_mode;
        pane.transcript.add(
            &View::new(app)
                .column()
                .padding_edge(Edge::Left, 3)
                .shrink(0.0)
                .child(&border_header),
        );
    }
    if expanded {
        let body = View::new(app)
            .margin_edge(Edge::Top, 1)
            .border(BorderStyle::Heavy)
            .border_sides(Sides::LEFT)
            .border_color(border)
            .padding_edge(Edge::Left, if hide_thinking { 1 } else { 3 })
            .shrink(0.0);
        if find_query.is_empty() {
            let markdown = crate::plugins::host::markdown(tui);
            markdown.set_markdown(content.as_ref());
            markdown.streaming(streaming && !done);
            body.add(&markdown);
        } else {
            body.add(&highlighted_text(app, theme, content.as_ref(), find_query, theme.text.muted));
        }
        pane.transcript.add(
            &View::new(app)
                .column()
                .padding_edge(Edge::Left, 3)
                .shrink(0.0)
                .child(&body),
        );
    }
}

fn toasts_warn(tui: &Tui, message: &str) {
    tui.toasts.show(ToastOptions::new(Variant::Warning, message.to_owned()));
}

fn set_pane_text(_tui: &Tui, pane: &SidePane, text: &str) {
    pane.prompt.set_text(text);
    let end = opencode_tui_ui::prompt_input::end(&pane.prompt);
    pane.prompt.set_cursor_offset(end);
}

fn pane_snapshot(pane: &SidePane) -> Value {
    json!({
        "text": pane.prompt.text(),
        "mode": if pane.shell_mode.get() { "shell" } else { "normal" },
        "files": [],
        "agents": [],
        "skills": [],
        "pasted": [],
    })
}

fn slash_head(text: &str) -> Option<(String, String)> {
    let rest = text.strip_prefix('/')?;
    match rest.find(char::is_whitespace) {
        None => Some((rest.to_owned(), String::new())),
        Some(end) => {
            let separator = rest[end..].chars().next().map_or(1, char::len_utf8);
            Some((rest[..end].to_owned(), rest[end + separator..].to_owned()))
        }
    }
}

fn server_commands(data: &Data, pane: &SidePane, session: &SessionID) -> Vec<CommandInfo> {
    let location = data
        .read(|state| state.session(session).map(|info| Location::from(&info.location)))
        .unwrap_or_else(|| Location::new(pane.directory.borrow().clone()));
    data.read(|state| {
        state
            .location(Some(&location))
            .and_then(|data| data.command.clone())
            .map(|commands| commands.to_vec())
            .unwrap_or_default()
    })
}

fn mention_start(text: &str) -> Option<usize> {
    let at = text.rfind('@')?;
    let after = &text[at + 1..];
    if after.contains(char::is_whitespace) {
        return None;
    }
    if at > 0
        && text[..at]
            .chars()
            .last()
            .is_some_and(|previous| previous.is_alphanumeric() || previous == '_')
    {
        return None;
    }
    Some(at)
}

fn completion_context(text: &str) -> Option<(MenuMode, usize, String)> {
    if let Some(rest) = text.strip_prefix("/cd ")
        && !rest.contains(char::is_whitespace)
    {
        return Some((MenuMode::Directory, 4, rest.to_owned()));
    }
    if let Some(at) = mention_start(text)
        && !text.starts_with("/cd ")
    {
        return Some((MenuMode::Mention, at, text[at + 1..].to_owned()));
    }
    if let Some(rest) = text.strip_prefix('/')
        && !rest.contains(char::is_whitespace)
    {
        return Some((MenuMode::Slash, 0, rest.to_owned()));
    }
    None
}

fn resolve_path(base: &str, path: &str) -> String {
    if path.starts_with('/') || path.starts_with('~') {
        path.to_owned()
    } else {
        format!("{}/{}", base.trim_end_matches('/'), path)
    }
}

fn pane_location_query(pane: &SidePane) -> Option<LocationQueryInput> {
    let directory = pane
        .data
        .borrow()
        .as_ref()
        .and_then(|data| {
            let session = pane.session.borrow().clone()?;
            data.read(|state| state.session(&session).map(|info| info.location.directory.0.clone()))
        })
        .unwrap_or_else(|| pane.directory.borrow().clone());
    Some(LocationQueryInput { directory: Some(directory) })
}

fn mention_items(tui: &Tui, pane: &SidePane, query: &str) -> Vec<SlashItem> {
    let _ = tui;
    let query = query.to_lowercase();
    let Some(data) = pane.data.borrow().clone() else { return Vec::new() };
    let Some(session) = pane.session.borrow().clone() else { return Vec::new() };
    let location = data
        .read(|state| state.session(&session).map(|info| Location::from(&info.location)))
        .unwrap_or_else(|| Location::new(pane.directory.borrow().clone()));
    let (agents, skills, references) = data.read(|state| {
        let Some(catalog) = state.location(Some(&location)) else {
            return (Vec::new(), Vec::new(), Vec::new());
        };
        (
            catalog.agent.as_deref().unwrap_or_default().to_vec(),
            catalog.skill.as_deref().unwrap_or_default().to_vec(),
            catalog.reference.as_deref().unwrap_or_default().to_vec(),
        )
    });
    let mut ranked: Vec<(u8, usize, SlashItem)> = Vec::new();
    for agent in agents {
        if agent.hidden {
            continue;
        }
        let name = agent.id.0.clone();
        let Some(score) = slash_score(&name, &[], &query) else { continue };
        ranked.push((
            score,
            ranked.len(),
            SlashItem {
                display: format!("@{name}"),
                description: "agent".to_owned(),
                action: SlashAction::Mention { insert: format!("@{name} ") },
                name,
            },
        ));
    }
    for skill in skills {
        let name = skill.id.0.clone();
        let Some(score) = slash_score(&name, &[], &query) else { continue };
        ranked.push((
            score,
            ranked.len(),
            SlashItem {
                display: format!("@{name}"),
                description: skill.description.clone().unwrap_or_else(|| "skill".to_owned()),
                action: SlashAction::Mention { insert: format!("@{name} ") },
                name,
            },
        ));
    }
    for reference in references {
        if reference.hidden == Some(true) {
            continue;
        }
        let name = reference.name.clone();
        let Some(score) = slash_score(&name, &[], &query) else { continue };
        ranked.push((
            score,
            ranked.len(),
            SlashItem {
                display: format!("@{name}"),
                description: reference.description.clone().unwrap_or_else(|| "reference".to_owned()),
                action: SlashAction::Mention { insert: format!("@{name} ") },
                name,
            },
        ));
    }
    ranked.sort_by_key(|(score, order, item)| (*score, *order, item.display.clone()));
    ranked.into_iter().take(8).map(|(_, _, item)| item).collect()
}

fn directory_items(tui: &Tui, pane: &SidePane, query: &str) -> Vec<SlashItem> {
    let query = query.to_lowercase();
    let project = pane.data.borrow().as_ref().and_then(|data| {
        let session = pane.session.borrow().clone()?;
        data.read(|state| state.session(&session).map(|info| info.project_id.0.clone()))
    });
    let mut items: Vec<SlashItem> = Vec::new();
    if let Some(project) = project {
        for directory in tui.prompt.complete.recents(&project) {
            if !query.is_empty() && !directory.to_lowercase().contains(&query) {
                continue;
            }
            items.push(SlashItem {
                name: directory.clone(),
                display: directory.clone(),
                description: "recent".to_owned(),
                action: SlashAction::Directory { path: directory },
            });
            if items.len() >= 8 {
                break;
            }
        }
    }
    items
}

fn pane_mentions(
    data: &Data,
    pane: &SidePane,
    session: &SessionID,
    text: &str,
) -> (Vec<PromptInputFileAttachment>, Vec<PromptAgentAttachment>, Vec<PromptInputSkillAttachment>) {
    let location = data
        .read(|state| state.session(session).map(|info| Location::from(&info.location)))
        .unwrap_or_else(|| Location::new(pane.directory.borrow().clone()));
    let (agents, skills) = data.read(|state| {
        let Some(catalog) = state.location(Some(&location)) else {
            return (Vec::new(), Vec::new());
        };
        (
            catalog.agent.as_deref().unwrap_or_default().to_vec(),
            catalog.skill.as_deref().unwrap_or_default().to_vec(),
        )
    });
    let mut out_files = Vec::new();
    let mut out_agents = Vec::new();
    let mut out_skills = Vec::new();
    let file_mentions = pane.file_mentions.borrow();
    let mut rest = text;
    let mut base = 0usize;
    while let Some(at) = rest.find('@') {
        let abs = base + at;
        let raw: String = rest[at + 1..]
            .chars()
            .take_while(|character| {
                !character.is_whitespace() && !matches!(character, ',' | ')' | '(' | ';' | ':')
            })
            .collect();
        let token = raw.trim_end_matches('.').to_owned();
        if token.is_empty() {
            base += at + 1 + raw.len();
            rest = &rest[at + 1 + raw.len()..];
            continue;
        }
        let mention = PromptMention {
            start: abs as f64,
            end: (abs + 1 + token.len()) as f64,
            text: format!("@{token}"),
        };
        // A file mention selected from completion carries its real `file://` attachment; plain typo-looking
        // mentions are resolved only against the pane's agents and skills catalogs.
        if let Some((uri, name)) = file_mentions.get(&token) {
            out_files.push(PromptInputFileAttachment {
                uri: uri.clone(),
                source: None,
                name: Some(name.clone()),
                description: None,
                mention: Some(mention),
            });
        } else if let Some(agent) = agents.iter().find(|agent| agent.id.0 == token) {
            out_agents.push(PromptAgentAttachment {
                name: agent.id.0.clone(),
                mention: Some(mention),
            });
        } else if let Some(skill) = skills.iter().find(|skill| skill.id.0 == token || skill.name.as_str() == token) {
            out_skills.push(PromptInputSkillAttachment { id: skill.id.clone(), mention: Some(mention) });
        }
        base += at + 1 + raw.len();
        rest = &rest[at + 1 + raw.len()..];
    }
    (out_files, out_agents, out_skills)
}

fn slash_score(name: &str, aliases: &[String], query: &str) -> Option<u8> {
    let name = name.to_lowercase();
    if name == query {
        return Some(0);
    }
    if name.starts_with(query) {
        return Some(1);
    }
    if aliases.iter().any(|alias| alias.to_lowercase().starts_with(query)) {
        return Some(2);
    }
    if query.is_empty()
        || name.contains(query)
        || aliases.iter().any(|alias| alias.to_lowercase().contains(query))
    {
        return Some(3);
    }
    None
}

fn slash_items(tui: &Tui, pane: &SidePane, text: &str) -> Vec<SlashItem> {
    let Some(rest) = text.strip_prefix('/') else { return Vec::new() };
    if rest.contains(char::is_whitespace) {
        return Vec::new();
    }
    let query = rest.to_lowercase();
    let mut ranked: Vec<(u8, usize, SlashItem)> = Vec::new();
    for command in tui.keymap.commands() {
        if !command.enabled {
            continue;
        }
        let Some(slash) = command.slash else { continue };
        let Some(score) = slash_score(&slash.name, &slash.aliases, &query) else { continue };
        let description = command.description.or(command.title).unwrap_or_default();
        ranked.push((
            score,
            ranked.len(),
            SlashItem {
                name: slash.name.clone(),
                display: format!("/{}", slash.name),
                description,
                action: SlashAction::Command { id: command.id, arguments: slash.arguments },
            },
        ));
    }
    // Server commands (`command` catalog) share the list, as in the real composer's completion.
    if let (Some(data), Some(session)) = (pane.data.borrow().clone(), pane.session.borrow().clone()) {
        for command in server_commands(&data, pane, &session) {
            let Some(score) = slash_score(&command.name, &[], &query) else { continue };
            ranked.push((
                score,
                ranked.len(),
                SlashItem {
                    name: command.name.clone(),
                    display: format!("/{}", command.name),
                    description: command.description.unwrap_or_default(),
                    action: SlashAction::Server { name: command.name },
                },
            ));
        }
    }
    ranked.sort_by_key(|(score, order, item)| (*score, *order, item.display.clone()));
    ranked.into_iter().take(8).map(|(_, _, item)| item).collect()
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
