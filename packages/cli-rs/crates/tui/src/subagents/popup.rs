//! The session popup over the dimmed transcript, drawn as a `Select`. `Subagents`, `Shell`,
//! `Scripts` (renamed `Jobs` while an image or video job runs, shown while the session runs any) and `Terminals`
//! (while the server offers them) share one dialog, which replaces the old bottom drawer.
//!
//! `Subagents` shows the whole family as one indented tree, 2 cells a level, its tab counting the agents at work. Each
//! row keeps its own clock or state; a branch folded with `space` counts the agents working in it (`21 agents`).
//! Keys: `↑`/`↓` move, `Enter` opens any row, `←`/`→` and `Tab`/`Shift+Tab` switch tabs on every tab, `space` folds
//! and unfolds a branch, typing filters across every level, `ctrl+f` lists failed rows and `ctrl+a` every row (each
//! again goes back to active rows), `ctrl+d` twice stops the row and everything below it, `esc` clears a filter and
//! then closes. Shells kill and jobs cancel on `ctrl+d`; `Enter` shows a shell's output or a terminal.
//!
//! At most [`CAP`] rows mount, whatever the family's size. Spinners and clocks tick only while the popup shows a
//! running row; closing it ends every timer, handler and store follow it started.

use std::collections::HashSet;

use opencode_api::generated::{
    ExperimentalJobCancelInput, JobInfo, JobProgress, LocationQueryInput, SessionInboxDelivery,
    SessionInterruptInput, SessionMessageAssistantContentItem, SessionMessageAssistantToolState,
    SessionMessageShellStatus, SessionPromptInput, SessionUpdateInput, ShellRemoveInput,
};
use opencode_tui_ui::dialog::{DIALOG_INSET, DIALOG_LIST_INSET, DialogCx};
use opencode_tui_ui::locale::{string_width, truncate_width};
use opencode_tui_ui::motion::{
    ActivityColors, ActivitySprites, ActivityState, ActivityTick, SPINNER_FRAMES_LOW, SPINNER_INTERVAL,
    resolve_spinner_ink,
};
use opentui::widget::Input;
use opencode_tui_ui::prompt::{PromptProps, prompt};

use super::tree::{Key, Row, Show, Tone, Tree};
use super::{Glyph, cut};
use crate::prelude::*;

/// The most rows the popup paints.
const CAP: usize = 20;
/// The rows the list keeps room for, so one row or the empty state does not sit crammed between the header and the
/// footer. A terminal under 20 rows gives the room up first.
const MIN_ROWS: usize = 6;
/// How long `ctrl+d` stays armed.
const ARM: Duration = Duration::from_secs(3);
/// The dialog's key: while it is open, `Tab` and `Shift+Tab` are the popup's, not the session tabs'.
pub(crate) const KEY: &str = "sessions";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tab {
    Subagents,
    Shell,
    Jobs,
    Terminals,
}

/// Persisted popup state for one family root: tab, view, filter and folded branches survive closing and reopening
/// the popup (and swaps between sessions), while staying scoped to this TUI instance.
#[derive(Clone, Debug, Default)]
pub(crate) struct Persisted {
    pub tab: Option<Tab>,
    pub show: Option<Show>,
    pub filter: Option<String>,
    pub folded: HashSet<Key>,
    pub selected: Option<Key>,
    pub offset: usize,
}

impl Tab {
    fn label(self, mixed_jobs: bool) -> &'static str {
        match self {
            Tab::Subagents => "Subagents",
            Tab::Shell => "Shell",
            Tab::Jobs if mixed_jobs => "Jobs",
            Tab::Jobs => "Scripts",
            Tab::Terminals => "Terminals",
        }
    }

    fn named(name: &str) -> Option<Self> {
        match name {
            "subagents" => Some(Tab::Subagents),
            "shell" => Some(Tab::Shell),
            "jobs" => Some(Tab::Jobs),
            "terminals" => Some(Tab::Terminals),
            _ => None,
        }
    }
}

/// What opens the popup for one session view: `session.child.first` (`↓` opens `Subagents`; the footer's counts name
/// their tab) and the terminal picker (`terminal.select`, `<leader>down`).
pub struct Launcher(Rc<Launch>);

struct Launch {
    tui: Weak<Tui>,
    session: SessionID,
    open: RefCell<Weak<Popup>>,
    layers: RefCell<Vec<Disposer>>,
}

impl Launcher {
    pub fn new(tui: &Tui, session: &SessionID) -> Self {
        let launch = Rc::new(Launch {
            tui: tui.weak(),
            session: session.clone(),
            open: RefCell::default(),
            layers: RefCell::default(),
        });
        let toggle = TuiCommand::new(
            "session.child.first",
            bind!(launch, |launch, tab: Option<&str>, _: Option<&KeyEvent>| {
                let Some(tui) = launch.tui.upgrade() else { return };
                launch.toggle(&tui, tab.and_then(Tab::named));
            }),
        )
        .title("Toggle subagent picker")
        .group("Session")
        .bind(Bind::Off)
        .palette();
        // `↓` opens the popup from the transcript or the prompt; another editor (a rejection reason, a form, find) keeps
        // its arrow.
        let free = Condition::when(bind!(tui.weak(), |tui| {
            tui.app.focused().is_none_or(|focused| {
                tui.textarea.borrow().as_ref().is_some_and(|textarea| textarea.id() == focused.id())
            })
        }));
        let layers =
            [KeymapLayer::global(vec![toggle]), KeymapLayer::default().bindings(["session.child.first"]).enabled(free)];
        for layer in layers {
            match tui.keymap.layer(layer) {
                Ok(disposer) => launch.layers.borrow_mut().push(disposer),
                Err(error) => log::error!("session popup keymap layer: {error}"),
            }
        }
        tui.terminals.set_picker(Some(Rc::new(bind!(launch, |launch, tui| launch.show(tui, Some(Tab::Terminals))))));
        tui.terminals.set_listener(Some(Rc::new(bind!(launch, |launch, tui| {
            if let Some(popup) = launch.open.borrow().upgrade() {
                popup.rebuild(tui);
                popup.draw();
            }
        }))));
        Self(launch)
    }
}

impl Drop for Launcher {
    fn drop(&mut self) {
        let Some(tui) = self.0.tui.upgrade() else { return };
        tui.terminals.set_picker(None);
        tui.terminals.set_listener(None);
        // A popup this view opened goes with it, so a closed or switched session leaves none over the next screen.
        if self.0.open.borrow().upgrade().is_some() && tui.dialogs.key().as_deref() == Some(KEY) {
            tui.dialogs.clear();
        }
        // A command may drop the view while the keymap runs it (a row navigates), so the layers go afterwards.
        let layers = std::mem::take(&mut *self.0.layers.borrow_mut());
        tui.app.defer(move |_| drop(layers));
    }
}

impl Launch {
    /// A named tab opens the popup on it, or switches the open popup to it; no tab toggles the popup.
    fn toggle(self: &Rc<Self>, tui: &Tui, tab: Option<Tab>) {
        let open = self.open.borrow().upgrade().filter(|_| tui.dialogs.key().as_deref() == Some(KEY));
        match (open, tab) {
            (Some(popup), Some(tab)) => popup.switch_to(tab),
            (Some(_), None) => tui.dialogs.clear(),
            (None, tab) => self.show(tui, tab),
        }
    }

    fn show(self: &Rc<Self>, tui: &Tui, tab: Option<Tab>) {
        *self.open.borrow_mut() = Popup::open(tui, &self.session, tab);
    }
}

#[derive(Default)]
struct State {
    tab: Option<Tab>,
    tabs: Vec<Tab>,
    rows: Vec<Row>,
    selected: Option<Key>,
    offset: usize,
    folded: HashSet<Key>,
    /// `Some` while the filter input shows.
    filter: Option<String>,
    armed: Option<Key>,
    show: Show,
    /// The family's failed sessions.
    failed: usize,
    /// The agents working in the family, which the `Subagents` tab counts.
    agents: usize,
    /// True when the session's listed jobs include an image or video job, renaming `Scripts` to `Jobs`.
    mixed_jobs: bool,
}

impl State {
    fn tab(&self) -> Tab {
        self.tab.unwrap_or(Tab::Subagents)
    }

    fn selected_index(&self) -> Option<usize> {
        let key = self.selected.as_ref()?;
        self.rows.iter().position(|row| row.key.as_ref() == Some(key))
    }

    fn selected_row(&self) -> Option<&Row> {
        self.selected_index().map(|index| &self.rows[index])
    }
}

pub struct Popup {
    tui: Weak<Tui>,
    /// Itself, for the store follow, which hands over a plain reference.
    this: Weak<Popup>,
    session: SessionID,
    /// The family root this popup persists its state under.
    family_root: String,
    state: RefCell<State>,
    view: RefCell<Option<Widgets>>,
    discovered: RefCell<HashSet<SessionID>>,
    /// The spinner frame, and the timer that advances it while a running row shows.
    frame: Cell<usize>,
    timer: Cell<Option<TimerId>>,
    /// Disarms `ctrl+d` after [`ARM`].
    disarm: Cell<Option<TimerId>>,
    /// Coalesces bursts of store changes (hundreds of running subagents) into one rebuild.
    rebuild_timer: Cell<Option<TimerId>>,
    rebuild_pending: Cell<bool>,
    /// Shared Kitty 3×3 atlas claim and ticker subscription while rendering running popup rows.
    sprites_claimed: Cell<bool>,
    kitty_tick: RefCell<Option<ActivityTick>>,
}

struct Widgets {
    cx: Rc<DialogCx>,
    tab_bar: View,
    messaging: Text,
    send: Text,
    tab_labels: RefCell<Vec<(Tab, Text)>>,
    /// The open tab, the agents count, and whether `Jobs` is mixed that the labels last said.
    tabs_said: Cell<Option<(Tab, usize, bool)>>,
    /// The rows and the empty state.
    body: View,
    slots: Vec<Slot>,
    empty: View,
    empty_text: Text,
    filter_row: View,
    input: Input,
    /// The footer band, refilled only when what it says changes (not on each spinner frame).
    footer: View,
    footer_key: RefCell<String>,
}

/// A row as `Select` draws one: a 1-cell gutter for the `┃` selection bar, then the row edge to edge.
struct Slot {
    view: View,
    bar: Text,
    inner: View,
    left: Text,
    right: Text,
}

impl Popup {
    fn open(tui: &Tui, session: &SessionID, tab: Option<Tab>) -> Weak<Popup> {
        let family_root = tui.data.read(|state| state.root(session).to_owned());
        let persisted = tui.subagent_popup.borrow().get(&family_root).cloned().unwrap_or_default();
        // Each popup opens on what works or asks, or on every row, newest first, once nothing does; a restored
        // state keeps the user's chosen tab, view, filter and folded branches.
        let default_show = if tui.data.read(|state| super::tree::active(state, session)) == 0 {
            Show::All
        } else {
            Show::Active
        };
        let state = State {
            tab: Some(tab.or(persisted.tab).unwrap_or(Tab::Subagents)),
            selected: persisted.selected.or_else(|| Some(Key::Session(session.clone()))),
            offset: persisted.offset,
            show: persisted.show.unwrap_or(default_show),
            filter: persisted.filter.clone(),
            folded: persisted.folded,
            ..State::default()
        };
        let popup = Rc::new_cyclic(|this| Popup {
            tui: tui.weak(),
            this: this.clone(),
            session: session.clone(),
            family_root,
            state: RefCell::new(state),
            view: RefCell::default(),
            discovered: RefCell::default(),
            frame: Cell::new(0),
            timer: Cell::new(None),
            disarm: Cell::new(None),
            rebuild_timer: Cell::new(None),
            rebuild_pending: Cell::new(false),
            sprites_claimed: Cell::new(false),
            kitty_tick: RefCell::default(),
        });
        popup.rebuild(tui);
        let follow = tui.follow(&popup, |popup, tui, changes| {
            if let Some(popup) = popup.this.upgrade() {
                popup.sync(tui, changes);
            }
        });
        let weak = popup.this.clone();
        let config = tui.settings.subscribe(move |_| {
            if let Some(popup) = weak.upgrade() {
                popup.draw();
            }
        });
        let (built, kept) = (popup.clone(), popup.clone());
        tui.dialogs.replace(
            move |cx: &Rc<DialogCx>| built.build(cx),
            Some(Box::new(move || {
                drop(follow);
                drop(config);
                kept.view.take();
                let old = kept.kitty_tick.borrow_mut().take();
                drop(old);
                if let Some(tui) = kept.tui.upgrade() {
                    kept.save(&tui);
                    kept.release_sprites(&tui);
                    for timer in [kept.timer.take(), kept.disarm.take(), kept.rebuild_timer.take()]
                        .into_iter()
                        .flatten()
                    {
                        tui.app.cancel_timer(timer);
                    }
                }
            })),
            DialogOptions::new(DialogSize::Large).key(KEY),
        );
        tui.dialogs.set_centered(true);
        Rc::downgrade(&popup)
    }

    /// Writes the current tab, view, filter and folded branches to the TUI's per-family popup store.
    fn save(&self, tui: &Tui) {
        let state = self.state.borrow();
        let snapshot = Persisted {
            tab: state.tab,
            show: Some(state.show),
            filter: state.filter.clone(),
            folded: state.folded.clone(),
            selected: state.selected.clone(),
            offset: state.offset,
        };
        drop(state);
        tui.subagent_popup.borrow_mut().insert(self.family_root.clone(), snapshot);
    }

    /// Follows the store while the popup is open: a status, a job, an ask or a new member of this family rebuilds the
    /// rows; other families' changes do not.
    fn sync(self: &Rc<Self>, tui: &Tui, changes: &Changes) {
        let bits = Touched::INFO | Touched::STATUS | Touched::PERMISSIONS | Touched::FORMS | Touched::JOBS;
        let tab = self.state.borrow().tab();
        let family = changes.all()
            || (changes.any(bits)
                && tui.data.read(|state| {
                    let root = state.root(&self.session);
                    changes.sessions_with(state, bits).any(|id| state.root(id) == root)
                }))
            || (tab == Tab::Shell
                && (changes.any_location()
                    || changes.any(
                        Touched::CONTENT | Touched::SHAPE | Touched::INFO | Touched::JOBS | Touched::STATUS,
                    )))
            || (tab == Tab::Jobs
                && changes.has(&self.session, Touched::CONTENT | Touched::SHAPE)
                && self.state.borrow().rows.iter().any(|row| row.kind == Some("Script")));
        if family {
            self.schedule_sync(tui);
        }
    }

    /// One rebuild per short window: with hundreds or thousands of running subagents, each store event would otherwise
    /// rebuild the whole tree and freeze the spinner and hover. Small families coalesce through the next event turn
    /// (immediate, no clock dependency in tests); large families throttle with a timer.
    fn schedule_sync(self: &Rc<Self>, tui: &Tui) {
        self.rebuild_pending.set(true);
        let large = self.state.borrow().rows.len() > 200;
        if large {
            if self.rebuild_timer.get().is_some() {
                return;
            }
            let timer = tui.app.set_timeout(
                Duration::from_millis(150),
                bind!(self, |popup, _| {
                    popup.rebuild_timer.set(None);
                    if !popup.rebuild_pending.replace(false) {
                        return;
                    }
                    let Some(tui) = popup.tui.upgrade() else { return };
                    popup.rebuild(&tui);
                    popup.draw();
                }),
            );
            self.rebuild_timer.set(Some(timer));
            return;
        }
        if let Some(timer) = self.rebuild_timer.take() {
            tui.app.cancel_timer(timer);
        }
        tui.app.defer(bind!(self, |popup, _| {
            if !popup.rebuild_pending.replace(false) {
                return;
            }
            let Some(tui) = popup.tui.upgrade() else { return };
            popup.rebuild(&tui);
            popup.draw();
        }));
    }

    /// Lays out as `Select` does: the header, filter, list text and footer labels share the list inset; rows run
    /// edge to edge behind a 1-cell bar gutter; one blank row above the header, after it and before the footer band.
    fn build(self: &Rc<Self>, cx: &Rc<DialogCx>) -> View {
        let app = &cx.app;
        let theme = &cx.theme;
        let tab_bar = View::new(app).row().gap(2).shrink(0.0);
        let esc = Text::new(app, "esc").fg(theme.text.muted).shrink(0.0).mouse_pointer(MousePointer::POINTER);
        esc.on_mouse(bind!(self, |popup, _, event: &MouseEvent| {
            if matches!(event.kind, MouseEventKind::Up(_)) {
                popup.later(Popup::close);
            }
        }));
        let header = View::new(app).row().justify(Justify::SpaceBetween).gap(2).child(&tab_bar).child(&esc);
        let input = Input::new(app)
            .mouse_pointer(MousePointer::DEFAULT)
            .grow(1.0)
            .basis(Length::Auto)
            .placeholder("Filter by title or agent, ! or failed")
            .placeholder_color(theme.text.muted)
            .colors(theme.text.formfield.focused, Color::TRANSPARENT)
            .focused_colors(theme.text.formfield.base, theme.background.formfield.focused)
            .cursor_color(theme.text.base);
        input.on_change(bind!(self, |popup, _, value: &str| {
            {
                let mut state = popup.state.borrow_mut();
                state.filter = Some(value.to_owned());
                state.offset = 0;
            }
            if let Some(tui) = popup.tui.upgrade() {
                popup.rebuild(&tui);
                popup.save(&tui);
            }
            popup.draw();
        }));
        let filter_row = View::new(app).padding_edge(Edge::Top, 1).visible(false).child(&input);
        // A filter kept through a rebuild in a new theme shows again with its text and focus.
        if let Some(filter) = self.state.borrow().filter.clone() {
            input.set_value(&filter);
            filter_row.visible(true);
            cx.focus(&input);
        }
        cx.editor(bind!(self, |popup| popup.clear_filter()));
        // Rows reserve a gutter, so the header lines up with the list's inset rather than the layout's.
        let messaging = Text::new(app, "").fg(theme.text.muted).mouse_pointer(MousePointer::POINTER);
        messaging.on_mouse(bind!(self, |popup, _, event: &MouseEvent| {
            if matches!(event.kind, MouseEventKind::Up(MouseButton::Left)) {
                popup.later(Popup::toggle_messaging);
            }
        }));
        let send = Text::new(app, "✉ Message").fg(theme.text.base).mouse_pointer(MousePointer::POINTER);
        send.on_mouse(bind!(self, |popup, _, event: &MouseEvent| {
            if matches!(event.kind, MouseEventKind::Up(MouseButton::Left)) {
                popup.later(Popup::compose);
            }
        }));
        let head = View::new(app).padding_x(DIALOG_LIST_INSET - DIALOG_INSET).child(&header)
            .child(&View::new(app).row().gap(2).child(&messaging).child(&send)).child(&filter_row);
        let empty_text = Text::new(app, "").fg(theme.text.muted);
        let empty = View::new(app).padding_x(DIALOG_LIST_INSET).visible(false).child(&empty_text);
        let body = View::new(app)
            .column()
            .shrink(0.0)
            .margin_edge(Edge::Left, -(DIALOG_INSET as i32))
            .margin_edge(Edge::Right, -(DIALOG_INSET as i32))
            .child(&empty);
        let slots: Vec<Slot> = (0..CAP)
            .map(|index| {
                // Titles are cut at their end before they are set; the row clips, never in the middle.
                let left = Text::new(app, "").wrap(WrapMode::None).min_width(0);
                let right = Text::new(app, "").wrap(WrapMode::None).shrink(0.0);
                let bar = Text::new(app, " ").width(1).shrink(0.0).fg(theme.text.formfield.focused);
                let inner = View::new(app)
                    .row()
                    .grow(1.0)
                    .basis(Length::Auto)
                    .gap(2)
                    .padding_edge(Edge::Right, DIALOG_LIST_INSET)
                    .child(&View::new(app).row().grow(1.0).min_width(0).overflow(Overflow::Hidden).child(&left))
                    .child(&right);
                let view = View::new(app).row().visible(false).child(&bar).child(&inner);
                view.mouse_pointer(MousePointer::POINTER);
                let target = view.clone();
                view.on_mouse(bind!(self, |popup, _, event: &MouseEvent| match event.kind {
                    MouseEventKind::Moved => popup.hover(index),
                    MouseEventKind::Up(MouseButton::Left) => popup.left_click(index, &target, event),
                    MouseEventKind::Down(MouseButton::Right) => popup.context_menu(index),
                    MouseEventKind::Up(_) => popup.click(index),
                    MouseEventKind::ScrollUp => popup.wheel(-3),
                    MouseEventKind::ScrollDown => popup.wheel(3),
                    _ => {}
                }));
                body.add(&view);
                Slot { view, bar, inner, left, right }
            })
            .collect();
        // Wheel scrolling over rows is handled by each slot (events bubble to ancestors, so a body handler would
        // double-step them). The body itself keeps the pointer default.
        let footer = View::new(app);
        let root = opencode_tui_ui::dialog::layout_view(cx, &head, &body, Some(&footer), DIALOG_INSET, 1);
        self.register(cx);
        *self.view.borrow_mut() = Some(Widgets {
            cx: cx.clone(),
            tab_bar,
            messaging,
            send,
            tab_labels: RefCell::default(),
            tabs_said: Cell::new(None),
            body,
            slots,
            empty,
            empty_text,
            filter_row,
            input,
            footer,
            footer_key: RefCell::default(),
        });
        self.draw();
        root
    }

    fn register(self: &Rc<Self>, cx: &Rc<DialogCx>) {
        let run = |action: fn(&Rc<Popup>)| bind!(self, |popup, _: Option<&str>, _: Option<&KeyEvent>| action(&popup));
        let when = |check: fn(&State) -> bool| {
            let weak = Rc::downgrade(self);
            Condition::when(move || weak.upgrade().is_some_and(|popup| check(&popup.state.borrow())))
        };
        let command = |key: &str, title: &str, action: fn(&Rc<Popup>)| {
            TuiCommand::inline(key, run(action)).title(title).group("Popup")
        };
        cx.layer(
            KeymapLayer::new(vec![
                command("up,ctrl+p", "Previous row", |popup| popup.step(-1)),
                command("down,ctrl+n", "Next row", |popup| popup.step(1)),
                command("pageup", "Page up", |popup| popup.step(-10)),
                command("pagedown", "Page down", |popup| popup.step(10)),
                command("return", "Open", Popup::enter),
                command("tab", "Next tab", |popup| popup.switch(1)),
                command("shift+tab", "Previous tab", |popup| popup.switch(-1)),
                command("ctrl+c", "Copy session ID", Popup::copy_selected),
                command("ctrl+d", "Stop", Popup::stop),
                command("alt+m", "Message subagent", Popup::compose),
                command("alt+p", "Pause or resume subagent", Popup::pause_resume_action),
                command("escape", "Close", Popup::escape),
            ])
            .priority(1),
        );
        // A focused filter keeps its arrows, its space and its `/`.
        cx.layer(
            KeymapLayer::new(vec![
                command("left", "Previous tab", |popup| popup.switch(-1)),
                command("right", "Next tab", |popup| popup.switch(1)),
                command("/", "Filter subagents", |popup| popup.start_filter(None)),
            ])
            .priority(1)
            .enabled(when(|state| state.filter.is_none())),
        );
        cx.layer(
            KeymapLayer::new(vec![command("space", "Fold or unfold", Popup::fold)])
                .priority(1)
                .enabled(when(|state| state.filter.is_none() && state.tab() == Tab::Subagents)),
        );
        cx.layer(
            KeymapLayer::new(vec![
                command("ctrl+f", "Failed subagents", |popup| popup.toggle_show(Show::Failed)),
                command("ctrl+a", "All subagents", |popup| popup.toggle_show(Show::All)),
            ])
            .priority(1)
            .enabled(when(|state| state.tab() == Tab::Subagents)),
        );
        // Typing on the Subagents tab filters: a printable key no command took opens the filter with it.
        // `text` is a press that types: not a release (a modifier lifted before its key), not with ctrl or alt.
        let typed = cx.app.on_key(bind!(self, |popup, _, key: &KeyEvent| {
            let Some(character) = key.text() else { return };
            let browsing = {
                let state = popup.state.borrow();
                state.tab() == Tab::Subagents && state.filter.is_none()
            };
            if browsing && !character.is_whitespace() {
                popup.start_filter(Some(character));
            }
        }));
        // Rows and column widths follow the terminal's size.
        let resized = cx.app.on_resize(bind!(self, |popup, _, _, _| popup.draw()));
        let app = cx.app.clone();
        cx.on_close(Disposer::new(move || {
            app.remove_handler(typed);
            app.remove_handler(resized);
        }));
    }

    /// Reads the open tab's rows. `Subagents` lists the children of working sessions once each, so grandchildren show
    /// before their parent was opened (metadata only, a bounded number per popup).
    fn rebuild(self: &Rc<Self>, tui: &Tui) {
        let names = super::names(tui);
        let session = &self.session;
        let (tabs, rows, failed, working, agents, mixed_jobs, members) = {
            let state = self.state.borrow();
            tui.data.read(|store| {
                let root = SessionID(store.root(session).to_owned());
                // One Family per rebuild: the counts and the tree share it instead of re-reading jobs for each.
                let family = super::Family::read(store, &root);
                let agents = family.agents_below(store, root.as_str());
                let members: Vec<SessionID> = family
                    .subtree(root.as_str())
                    .into_iter()
                    .map(|id| SessionID(id.to_owned()))
                    .collect();
                let listed = listed_jobs(store, session);
                let mixed_jobs = listed.iter().any(|job| !matches!(job, JobInfo::Codemode(_)));
                let mut tabs = vec![Tab::Subagents, Tab::Shell];
                tabs.extend((!listed.is_empty()).then_some(Tab::Jobs));
                tabs.extend(tui.terminals.available().then_some(Tab::Terminals));
                let tab = shown(state.tab(), &tabs);
                let (rows, failed, working) = match tab {
                    Tab::Subagents => {
                        let tree = Tree {
                            folded: &state.folded,
                            show: state.show,
                            filter: state.filter.as_deref(),
                            names: &names,
                        };
                        let built = super::tree::build_with(store, session, &tree, &family);
                        (built.rows, built.failed, built.working)
                    }
                    Tab::Shell => (shell_rows(store, session), state.failed, Vec::new()),
                    Tab::Jobs => (job_rows(store, session, &listed), state.failed, Vec::new()),
                    Tab::Terminals => (terminal_rows(tui, session), state.failed, Vec::new()),
                };
                (tabs, rows, failed, working, agents, mixed_jobs, members)
            })
        };
        // Full discovery, with no per-popup cap: read every known member once (children of working and settled
        // sessions alike, including children placed only by running jobs) so dozens/hundreds of nodes appear and
        // count correctly. Each session is requested once; the set resets on reconnect.
        let leaves = rows.iter().filter(|row| row.fold.is_none()).filter_map(|row| match &row.key {
            Some(Key::Session(id)) => Some(id.clone()),
            _ => None,
        });
        let root_id = SessionID(tui.data.read(|state| state.root(session).to_owned()));
        let undiscovered: Vec<SessionID> = std::iter::once(root_id)
            .chain(working)
            .chain(members)
            .chain(leaves)
            .filter(|id| !self.discovered.borrow().contains(id))
            .collect();
        super::discover(tui, undiscovered, &self.discovered);
        let mut state = self.state.borrow_mut();
        let previous = state.selected_index();
        let terminals =
            |rows: &[Row]| rows.iter().filter(|row| matches!(row.key, Some(Key::Terminal(Some(_))))).count();
        // The first terminals listed take the selection from `+ New terminal`, which was all there was.
        let listed = terminals(&state.rows) == 0
            && terminals(&rows) > 0
            && state.selected == Some(Key::Terminal(None))
            && state.tab() == Tab::Terminals;
        let next_tab = shown(state.tab(), &tabs);
        let switched = next_tab != state.tab();
        state.tab = Some(next_tab);
        state.tabs = tabs;
        state.rows = rows;
        state.failed = failed;
        state.agents = agents;
        state.mixed_jobs = mixed_jobs;
        if listed || switched {
            state.selected = None;
        }
        if switched {
            state.offset = 0;
        }
        // A row that went leaves the selection at its place; else the current item, else the first.
        if state.selected_index().is_none() {
            let last = state.rows.len().saturating_sub(1);
            let kept = previous.filter(|_| !listed && !switched).and_then(|index| state.rows.get(index.min(last)));
            let current = kept.or_else(|| state.rows.iter().find(|row| row.current)).or(state.rows.first());
            state.selected = current.and_then(|row| row.key.clone());
        }
        // An armed row that went, or has nothing left to stop, disarms.
        let disarm = state
            .armed
            .as_ref()
            .is_some_and(|armed| !state.rows.iter().any(|row| row.key.as_ref() == Some(armed) && row.stoppable()));
        if disarm {
            state.armed = None;
            if let Some(timer) = self.disarm.take() {
                tui.app.cancel_timer(timer);
            }
        }
    }

    fn cap(&self) -> usize {
        self.tui.upgrade().map_or(CAP, |tui| CAP.min((usize::from(tui.app.size().1) / 2).max(6)))
    }

    /// Runs `action` after the current event: it may close the dialog or refill the footer that fired it.
    fn later(self: &Rc<Self>, action: fn(&Rc<Popup>)) {
        let Some(tui) = self.tui.upgrade() else { return };
        tui.app.defer(bind!(self, |popup, _| action(&popup)));
    }

    fn close(self: &Rc<Self>) {
        if let Some(tui) = self.tui.upgrade() {
            tui.dialogs.clear();
        }
    }

    fn step(self: &Rc<Self>, by: isize) {
        {
            let mut state = self.state.borrow_mut();
            if state.rows.is_empty() {
                return;
            }
            let len = state.rows.len() as isize;
            let current = state.selected_index().map_or(0, |index| index as isize);
            let next = if by.abs() == 1 { (current + by).rem_euclid(len) } else { (current + by).clamp(0, len - 1) };
            state.selected = state.rows[next as usize].key.clone();
            state.armed = None;
        }
        self.draw();
    }

    /// Mouse wheel: move the selection by rows, clamped to the list (does not wrap like a single key step).
    fn wheel(self: &Rc<Self>, by: isize) {
        self.step(by);
    }

    fn switch(self: &Rc<Self>, by: isize) {
        let next = {
            let state = self.state.borrow();
            let index = state.tabs.iter().position(|tab| *tab == state.tab()).unwrap_or(0) as isize;
            state.tabs[(index + by).rem_euclid(state.tabs.len().max(1) as isize) as usize]
        };
        self.switch_to(next);
    }

    fn switch_to(self: &Rc<Self>, tab: Tab) {
        let Some(tui) = self.tui.upgrade() else { return };
        {
            let mut state = self.state.borrow_mut();
            state.tab = Some(tab);
            state.selected = None;
            state.offset = 0;
            state.armed = None;
        }
        self.clear_filter();
        self.rebuild(&tui);
        self.save(&tui);
        self.draw();
    }

    fn enter(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let Some(row) = self.state.borrow().selected_row().cloned() else { return };
        match row.key {
            // The viewed session is on screen already: the popup only closes.
            Some(Key::Session(id)) if id == self.session => self.later(Popup::close),
            Some(Key::Session(id)) => tui.app.defer(bind!(tui, |tui, _| {
                tui.dialogs.clear();
                tui.navigate(Route::Session { id: id.clone() });
            })),
            Some(Key::Shell(id)) => {
                let shell = tui.data.read(|state| {
                    state.session_shells(&self.session).into_iter().find(|shell| shell.info.id.0 == id).cloned()
                });
                if let Some(shell) = shell {
                    crate::dialogs::shell_output::show(&tui, shell.info, shell.location);
                }
            }
            Some(Key::Terminal(terminal)) => {
                let session = self.session.clone();
                tui.dialogs.clear();
                match terminal {
                    Some(id) => crate::terminal::select(&tui, &session.0, Some(&id), true),
                    None => crate::terminal::create(&tui, &session, true, |_, _| {}),
                }
            }
            Some(Key::Job(_)) | None => {}
        }
    }

    /// `space`: folds an open branch and unfolds a folded one; on a leaf, lists its children once, which nobody may
    /// have read yet.
    fn fold(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let mut state = self.state.borrow_mut();
        let Some(row) = state.selected_row().cloned() else { return };
        let Some(key) = row.key else { return };
        match row.fold {
            Some(true) => {
                state.folded.insert(key);
            }
            Some(false) => {
                state.folded.remove(&key);
            }
            None => {
                drop(state);
                if let Key::Session(id) = key {
                    super::discover(&tui, [id], &self.discovered);
                }
                return;
            }
        }
        drop(state);
        self.rebuild(&tui);
        self.save(&tui);
        self.draw();
    }

    /// `ctrl+f` and `ctrl+a`: to failed or every row, and the same key again back to active rows. A filter clears.
    fn toggle_show(self: &Rc<Self>, show: Show) {
        let Some(tui) = self.tui.upgrade() else { return };
        self.clear_filter();
        {
            let mut state = self.state.borrow_mut();
            state.show = if state.show == show { Show::Active } else { show };
            state.offset = 0;
        }
        self.rebuild(&tui);
        self.save(&tui);
        self.draw();
    }

    /// Shows the filter input, with the key that opened it.
    fn start_filter(self: &Rc<Self>, typed: Option<char>) {
        if self.state.borrow().tab() != Tab::Subagents {
            return;
        }
        let text = typed.map(String::from).unwrap_or_default();
        self.state.borrow_mut().filter = Some(text.clone());
        if let Some(view) = &*self.view.borrow() {
            view.filter_row.visible(true);
            view.input.set_value(&text);
            view.input.focus();
        }
        if let Some(tui) = self.tui.upgrade() {
            self.rebuild(&tui);
            self.save(&tui);
        }
        self.draw();
    }

    /// Hides the filter; true when one showed (`esc` and `ctrl+c` clear it before they close).
    fn clear_filter(self: &Rc<Self>) -> bool {
        if self.state.borrow_mut().filter.take().is_none() {
            return false;
        }
        if let Some(view) = &*self.view.borrow() {
            view.filter_row.visible(false);
            view.input.set_value("");
        }
        if let Some(tui) = self.tui.upgrade() {
            tui.app.blur();
            self.rebuild(&tui);
            self.save(&tui);
        }
        self.draw();
        true
    }

    fn escape(self: &Rc<Self>) {
        if !self.clear_filter() {
            self.later(Popup::close);
        }
    }

    /// Subagents arm on the first `ctrl+d` and stop on the second; shells are killed and jobs cancelled at once.
    fn stop(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let Some(row) = self.state.borrow().selected_row().cloned() else { return };
        match &row.key {
            Some(Key::Shell(id)) => return kill(&tui, &self.session, id),
            Some(Key::Job(id)) => {
                let cancel = tui.data.job_cancel(id);
                tui.app.runtime().spawn(async move {
                    if let Err(error) = cancel.await {
                        log::warn!("failed to cancel the job: {error}");
                    }
                });
                return;
            }
            Some(Key::Session(_)) if row.stoppable() => {}
            _ => return,
        }
        if let Some(timer) = self.disarm.take() {
            tui.app.cancel_timer(timer);
        }
        if self.state.borrow().armed != row.key {
            self.state.borrow_mut().armed = row.key.clone();
            let timer = tui.app.set_timeout(
                ARM,
                bind!(self, |popup, _| {
                    popup.disarm.set(None);
                    popup.state.borrow_mut().armed = None;
                    popup.draw();
                }),
            );
            self.disarm.set(Some(timer));
            return self.draw();
        }
        self.state.borrow_mut().armed = None;
        let Some(Key::Session(id)) = &row.key else { return };
        let plan = super::stop_tree(&tui, id);
        let extra = if plan.below > 0 { format!(" + {} below", plan.below) } else { String::new() };
        let title = cut(&row.title, 40);
        tui.toasts.show(ToastOptions::new(Variant::Info, format!("Stopping {title}{extra}")));
        if plan.pending() {
            let failed = title.clone();
            tui.app.spawn(
                plan.run(&tui),
                bind!(tui, |tui, _, report: super::StopReport| {
                    if report.failed > 0 {
                        log::warn!("failed to stop {failed}: {} operation(s) failed", report.failed);
                        tui.toasts.show(
                            ToastOptions::new(
                                Variant::Error,
                                format!("Failed to stop {failed}: {} operation(s) failed", report.failed),
                            )
                            .duration(Duration::from_millis(5000)),
                        );
                    }
                }),
            );
        }
        self.draw();
    }

    fn hover(self: &Rc<Self>, slot: usize) {
        let changed = {
            let mut state = self.state.borrow_mut();
            let key = state.rows.get(state.offset + slot).and_then(|row| row.key.clone());
            let moved = key.is_some() && state.selected != key;
            if moved {
                state.selected = key;
                state.armed = None;
            }
            moved
        };
        if changed {
            // Keep the hovered row visible without letting a pending rebuild snatch selection away.
            self.draw();
        }
    }

    /// A left click on the branch/glyph area of a foldable row folds/unfolds it; anywhere else opens the row.
    fn left_click(self: &Rc<Self>, slot: usize, view: &View, event: &MouseEvent) {
        let row = {
            let state = self.state.borrow();
            state.rows.get(state.offset + slot).cloned()
        };
        let Some(row) = row else { return };
        if row.fold.is_some() {
            let rect = view.rect();
            let local_x = (f64::from(event.x) - rect.screen_x).max(0.0) as usize;
            // Bar (1) + list inset + branch connector + glyph/space (2): the clickable fold affordance.
            let fold_zone = 1 + DIALOG_LIST_INSET as usize + super::width(&row.branch()) + 2;
            if local_x < fold_zone {
                {
                    let mut state = self.state.borrow_mut();
                    state.selected = row.key.clone();
                    state.armed = None;
                }
                self.fold();
                return;
            }
        }
        self.click(slot);
    }

    /// Right-click / context menu for a row: open, fold, stop branch, copy ID/title, or filter by its agent.
    fn context_menu(self: &Rc<Self>, slot: usize) {
        let Some(tui) = self.tui.upgrade() else { return };
        let (row, root) = {
            let mut state = self.state.borrow_mut();
            let Some(row) = state.rows.get(state.offset + slot).cloned() else { return };
            state.selected = row.key.clone();
            state.armed = None;
            (row, self.family_root.clone())
        };
        let weak = tui.weak();
        let session_key = row.key.clone();
        let title = row.title.clone();
        let agent = row.agent.clone();
        let fold = row.fold;
        let stoppable = row.stoppable();
        let working = row.working;
        let paused = row.paused;
        let below = row.below;
        let mut options: Vec<SelectOption<String>> = Vec::new();
        if let Some(Key::Session(id)) = session_key.clone() {
            let open_weak = weak.clone();
            let target = id.clone();
            options.push(
                SelectOption::new("Open session", "open".to_owned())
                    .description(format!("Open {}", cut(&title, 48)))
                    .on_select(move |dialogs| {
                        dialogs.clear();
                        let Some(tui) = open_weak.upgrade() else { return };
                        let target = target.clone();
                        tui.app.defer(bind!(tui, |tui, _| {
                            if matches!(&*tui.route(), Route::Session { id } if id == &target) {
                                return;
                            }
                            tui.navigate(Route::Session { id: target.clone() });
                        }));
                    }),
            );
            if id.as_str() != root {
                let msg_weak = weak.clone();
                let msg_target = id.clone();
                let msg_title = title.clone();
                options.push(
                    SelectOption::new("✉ Message subagent…", "message".to_owned())
                        .description("Send an individual message; wakes the subagent if it is idle")
                        .on_select(move |dialogs| {
                            dialogs.clear();
                            let Some(tui) = msg_weak.upgrade() else { return };
                            compose_message(&tui, msg_target.clone(), msg_title.clone());
                        }),
                );
                if paused {
                    let resume_weak = weak.clone();
                    let resume_target = id.clone();
                    let resume_title = title.clone();
                    options.push(
                        SelectOption::new("▶ Resume subagent", "resume".to_owned())
                            .description("Clear the pause and continue where it stopped")
                            .on_select(move |dialogs| {
                                dialogs.clear();
                                let Some(tui) = resume_weak.upgrade() else { return };
                                resume_subagent(&tui, &resume_target, &resume_title);
                                reopen_popup(&tui);
                            }),
                    );
                } else if working {
                    let pause_weak = weak.clone();
                    let pause_target = id.clone();
                    let pause_title = title.clone();
                    options.push(
                        SelectOption::new("⏸ Pause subagent", "pause".to_owned())
                            .description("Stop this subagent and keep it paused so it can be resumed")
                            .on_select(move |dialogs| {
                                dialogs.clear();
                                let Some(tui) = pause_weak.upgrade() else { return };
                                pause_subagent(&tui, &pause_target, &pause_title);
                                reopen_popup(&tui);
                            }),
                    );
                }
            }
        }
        if fold.is_some() {
            let fold_weak = weak.clone();
            let key = session_key.clone().expect("foldable session row");
            let root = root.clone();
            let label = if fold == Some(true) { "Fold branch" } else { "Unfold branch" };
            options.push(
                SelectOption::new(label, "fold".to_owned())
                    .description("Toggle this branch in the subagent tree")
                    .on_select(move |dialogs| {
                        dialogs.clear();
                        let Some(tui) = fold_weak.upgrade() else { return };
                        {
                            let mut map = tui.subagent_popup.borrow_mut();
                            let entry = map.entry(root.clone()).or_default();
                            if !entry.folded.remove(&key) {
                                entry.folded.insert(key.clone());
                            }
                        }
                        reopen_popup(&tui);
                    }),
            );
        }
        if stoppable {
            let stop_weak = weak.clone();
            let target = match &session_key {
                Some(Key::Session(id)) => id.clone(),
                _ => self.session.clone(),
            };
            let label = if below > 0 {
                format!("Stop branch (+ {below} below)")
            } else {
                "Stop subagent".to_owned()
            };
            let stop_title = title.clone();
            options.push(
                SelectOption::new(label, "stop".to_owned())
                    .description("Cancel this row and everything working below it")
                    .on_select(move |dialogs| {
                        dialogs.clear();
                        let Some(tui) = stop_weak.upgrade() else { return };
                        stop_branch(&tui, &target, &stop_title, below);
                        reopen_popup(&tui);
                    }),
            );
        }
        if let Some(Key::Session(id)) = session_key.clone() {
            let copy_weak = weak.clone();
            let text = id.0.clone();
            options.push(
                SelectOption::new("Copy session ID", "copy-id".to_owned())
                    .description(text.clone())
                    .on_select(move |dialogs| {
                        dialogs.clear();
                        let Some(tui) = copy_weak.upgrade() else { return };
                        if crate::features::selection::put(&tui.app, &text) {
                            tui.toasts.show(ToastOptions::new(Variant::Info, "Session ID copied to clipboard"));
                        } else {
                            tui.toasts.error("Failed to copy to clipboard");
                        }
                        reopen_popup(&tui);
                    }),
            );
        }
        {
            let copy_weak = weak.clone();
            let text = title.clone();
            options.push(
                SelectOption::new("Copy title", "copy-title".to_owned())
                    .description(text.clone())
                    .on_select(move |dialogs| {
                        dialogs.clear();
                        let Some(tui) = copy_weak.upgrade() else { return };
                        if crate::features::selection::put(&tui.app, &text) {
                            tui.toasts.show(ToastOptions::new(Variant::Info, "Title copied to clipboard"));
                        } else {
                            tui.toasts.error("Failed to copy to clipboard");
                        }
                        reopen_popup(&tui);
                    }),
            );
        }
        if let Some(agent) = agent.filter(|agent| !agent.is_empty()) {
            let filter_weak = weak.clone();
            let root = self.family_root.clone();
            let value = agent.clone();
            options.push(
                SelectOption::new(format!("Filter by agent: {agent}"), "filter-agent".to_owned())
                    .description("Show only rows for this agent in the Subagents tree")
                    .on_select(move |dialogs| {
                        dialogs.clear();
                        let Some(tui) = filter_weak.upgrade() else { return };
                        {
                            let mut map = tui.subagent_popup.borrow_mut();
                            let entry = map.entry(root.clone()).or_default();
                            entry.tab = Some(Tab::Subagents);
                            entry.filter = Some(value.clone());
                        }
                        reopen_popup(&tui);
                    }),
            );
        }
        let cancel_weak = weak.clone();
        options.push(
            SelectOption::new("Cancel", "cancel".to_owned())
                .description("Close the menu and return to the subagent list")
                .on_select(move |dialogs| {
                    dialogs.clear();
                    if let Some(tui) = cancel_weak.upgrade() {
                        reopen_popup(&tui);
                    }
                }),
        );
        tui.dialogs.replace(
            move |cx| {
                let mut props = SelectProps::new("Subagent actions", options.clone());
                props.search_in_title = true;
                props.title_placeholder = Some("Subagent actions".to_owned());
                let (view, _) = select::select(cx, props);
                view
            },
            None,
            DialogOptions::default(),
        );
    }

    fn toggle_messaging(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let enabled = !tui.ro.settings().agent_messaging;
        if let Err(error) = tui.ro.set(&tui, &["agent_messaging"], json!(enabled)) {
            tui.toasts.error(error);
        }
        self.draw();
    }

    fn compose(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let Some(row) = self.state.borrow().selected_row().cloned() else { return };
        let Some(Key::Session(id)) = row.key else { return };
        if id.as_str() == self.family_root {
            return;
        }
        compose_message(&tui, id, row.title.clone());
    }

    /// Footer/context-menu click: sends a real individual prompt to the selected subagent (wakes it if idle).
    fn message_action(self: &Rc<Self>) {
        self.compose();
    }

    /// Pause the selected working subagent, or resume it by sending a continuation prompt.
    fn pause_resume_action(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let Some(row) = self.state.borrow().selected_row().cloned() else { return };
        let Some(Key::Session(id)) = row.key.clone() else { return };
        if id.as_str() == self.family_root {
            return;
        }
        if row.paused {
            resume_subagent(&tui, &id, &row.title);
        } else if row.working || row.stoppable() {
            pause_subagent(&tui, &id, &row.title);
        }
    }

    fn copy_selected(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let Some(row) = self.state.borrow().selected_row().cloned() else { return };
        let text = match &row.key {
            Some(Key::Session(id)) => id.0.clone(),
            _ => row.title.clone(),
        };
        if crate::features::selection::put(&tui.app, &text) {
            tui.toasts.show(ToastOptions::new(Variant::Info, "Copied to clipboard"));
        } else {
            tui.toasts.error("Failed to copy to clipboard");
        }
    }

    fn clear_filter_action(self: &Rc<Self>) {
        self.clear_filter();
    }

    fn open_filter(self: &Rc<Self>) {
        self.start_filter(None);
    }

    /// The footer's stop button: acts on the selected row immediately (context-menu stop is one click, no arming).
    fn stop_branch_action(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let Some(row) = self.state.borrow().selected_row().cloned() else { return };
        match &row.key {
            Some(Key::Session(id)) => stop_branch(&tui, id, &row.title, row.below),
            Some(Key::Shell(id)) => kill(&tui, &self.session, id),
            Some(Key::Job(id)) => {
                let cancel = tui.data.job_cancel(id);
                tui.app.runtime().spawn(async move {
                    if let Err(error) = cancel.await {
                        log::warn!("failed to cancel the job: {error}");
                    }
                });
                return;
            }
            _ => return,
        }
        self.draw();
    }

    /// The footer's actions button: opens the context menu for the selected row.
    fn menu_action(self: &Rc<Self>) {
        let Some(index) = self.state.borrow().selected_index() else { return };
        let Some(offset) = Some(self.state.borrow().offset) else { return };
        let Some(slot) = index.checked_sub(offset).filter(|slot| *slot < self.cap()) else { return };
        self.context_menu(slot);
    }

    /// A click opens the row; the footer's `space` item folds it.
    fn click(self: &Rc<Self>, slot: usize) {
        {
            let mut state = self.state.borrow_mut();
            let Some(key) = state.rows.get(state.offset + slot).map(|row| row.key.clone()) else { return };
            state.selected = key;
        }
        self.later(Popup::enter);
    }

    fn draw(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let view = self.view.borrow();
        let Some(view) = view.as_ref() else { return };
        let theme = &view.cx.theme;
        let cap = self.cap();
        let animations = opencode_tui_ui::motion::enabled(tui.config().info.animations);
        // The low frames sit on the text's line, where the usual ones float above it.
        let frames = SPINNER_FRAMES_LOW;
        // Held still, `⋯` as the footer's pill and the child strip show.
        let spinner = if animations { frames[self.frame.get() % frames.len()] } else { "⋯" };
        let now = super::now();
        let mut state = self.state.borrow_mut();
        let selected = state.selected_index();
        if let Some(selected) = selected {
            if selected < state.offset {
                state.offset = selected;
            } else if selected >= state.offset + cap {
                state.offset = selected + 1 - cap;
            }
        }
        state.offset = state.offset.min(state.rows.len().saturating_sub(cap));
        let tab = state.tab();
        self.draw_tabs(view, theme, &state.tabs, tab, state.agents, state.mixed_jobs);
        let enabled = tui.ro.value(&["agent_messaging"]) == Some(json!(true));
        view.messaging.visible(tab == Tab::Subagents);
        view.messaging.set_text(if enabled { "Messaging: on" } else { "Messaging: off" });
        // Direct user-to-subagent messages work regardless of the optional sibling `agent_message` tool toggle.
        view.send.visible(tab == Tab::Subagents
            && matches!(&state.selected, Some(Key::Session(id)) if id.as_str() != self.family_root));
        // The dialog's width; the footer band's text inside its padding; a row's text past the bar and its padding.
        let dialog = DialogSize::Large.width().min(u32::from(tui.app.size().0).saturating_sub(2)) as usize;
        let band = dialog.saturating_sub(2 * DIALOG_INSET as usize);
        let inner = dialog.saturating_sub(2 * DIALOG_LIST_INSET as usize);
        let message = match (query(&state), tab, state.show) {
            (Some(query), Tab::Subagents, _) => format!("Nothing matches “{query}”"),
            (_, Tab::Subagents, Show::Active) => "Nothing is working or asking".to_owned(),
            (_, Tab::Subagents, Show::Failed) => "No failed subagents".to_owned(),
            (_, Tab::Subagents, Show::All) => "No subagents in this family yet".to_owned(),
            (_, Tab::Shell, _) => "No shell commands".to_owned(),
            (_, Tab::Jobs | Tab::Terminals, _) => "Nothing running".to_owned(),
        };
        view.empty_text.set_text(message);
        view.empty.visible(state.rows.is_empty());
        view.body.min_height(usize::from(tui.app.size().1).saturating_sub(14).min(MIN_ROWS).min(cap) as u32);
        let status_of = |row: &Row, armed: bool| match (row.clock, armed) {
            (_, true) => "ctrl+d again to stop".to_owned(),
            (Some(start), _) => super::clock((now - start) / 1000.0),
            (None, _) => row.badge.clone(),
        };
        let badge_len = |cost: Option<&str>, status: &str| match (cost, string_width(status)) {
            (Some(cost), 0) => string_width(cost),
            (Some(cost), status_w) => string_width(cost) + string_width(" · ") + status_w,
            (None, status_w) => status_w,
        };
        // Badges (including optional spend) share one width where models show beside them, so models line up.
        let shown = state.rows.iter().skip(state.offset).take(cap);
        let badge_width = if inner >= 76 {
            shown.map(|row| badge_len(row.cost.as_deref(), &status_of(row, false))).max().unwrap_or(0)
        } else {
            0
        };
        let has_working = state.rows.iter().skip(state.offset).take(cap).any(|row| row.glyph == Some(Glyph::Working));
        let popup_state = if tab == Tab::Subagents { ActivityState::Thinking } else { ActivityState::Running };
        let target = if has_working { crate::frame::ring::activity_placeholders(&tui).0 } else { None };
        let kitty: Option<(Rc<ActivitySprites>, f64, Color, Color, opencode_tui_ui::motion::KittyTarget)> =
            if let Some(target) = target {
                self.acquire_sprites(&tui);
                let sprites = tui.frame.activity.clone();
                let bg = crate::routes::session::quiet::page_background(&tui, theme);
                let (neutral, _, _) = ActivityColors::new(theme, bg).palette();
                let ready = sprites.pump_colored(popup_state, neutral, bg, Some(target), animations);
                let phase = if animations { sprites.phase(popup_state, tui.app.now()) } else { 0.0 };
                ready.then_some((sprites, phase, neutral, bg, target))
            } else {
                self.release_sprites(&tui);
                None
            };
        let using_kitty = kitty.is_some();
        let (mut live, mut clocks, mut fell_back) = (false, false, false);
        for (slot_index, slot) in view.slots.iter().enumerate() {
            let index = state.offset + slot_index;
            let Some(row) = state.rows.get(index).filter(|_| slot_index < cap) else {
                slot.view.visible(false);
                continue;
            };
            let focused = Some(index) == selected;
            let armed = row.key.is_some() && state.armed == row.key;
            let (background, foreground) = if focused {
                (theme.background.action.primary.focused, theme.text.action.primary.focused)
            } else {
                (Color::TRANSPARENT, theme.text.base)
            };
            let dim = if focused { theme.text.action.secondary.focused } else { theme.text.muted };
            let job_dim = if focused { foreground } else { theme.text.muted };
            live |= row.glyph == Some(Glyph::Working);
            clocks |= row.clock.is_some();
            // Right: the model, muted, where the row is wide; then optional job progress, optional spend, and the live
            // status/clock badge.
            let cost = (!armed).then_some(row.cost.as_deref()).flatten();
            let status = status_of(row, armed);
            let shown_w = badge_len(cost, &status);
            let pad = badge_width.saturating_sub(shown_w);
            let total_badge_w = pad + shown_w;
            let badge_color = match (armed, row.tone) {
                (true, _) => theme.text.feedback.error.base,
                _ if focused => foreground,
                (_, Tone::Warning) => theme.text.feedback.warning.base,
                (_, Tone::Error) => theme.text.feedback.error.base,
                (_, Tone::Muted) => theme.text.muted,
            };
            let kind =
                (tab == Tab::Jobs && state.mixed_jobs).then_some(row.kind).flatten().map(|kind| format!("{kind:<6} "));
            // Exact reserved indent: the branch connector width (2 per ancestor + 3-cell ├─/└─ ), then glyph and kind.
            let branch = row.branch();
            let branch_width = super::width(&branch);
            let prefix = branch_width
                + if row.glyph.is_some() { 2 } else { 0 }
                + kind.as_ref().map_or(0, |kind| string_width(kind));
            let parent =
                row.parent.as_ref().map(|parent| format!("  in {}", truncate_width(parent, 24))).unwrap_or_default();
            let room = |right: usize| inner.saturating_sub(right + 2 + prefix + string_width(&parent));
            let measure = |text: &str| cell_width(text, &tui.app);
            let progress = row.progress.as_deref().and_then(|text| fit_progress(text, room(total_badge_w), &measure));
            let progress_width = progress.as_ref().map_or(0, |text| measure(text) + 1);
            // The model shows wherever the title keeps its room beside it: all of a short one, 24 cells of a long one.
            let title = string_width(&row.title).clamp(1, 24);
            let model = row
                .model
                .as_ref()
                .filter(|model| room(total_badge_w + progress_width + string_width(model) + 2) >= title);
            let right_width = total_badge_w + progress_width + model.map_or(0, |model| string_width(model) + 2);
            let mut right = Vec::new();
            if let Some(model) = model {
                right.push(Span::styled(format!("{model}  "), Style::new().fg(dim)));
            }
            if let Some(progress) = progress {
                right.push(Span::styled(format!("{progress} "), Style::new().fg(job_dim)));
            }
            if pad > 0 {
                right.push(Span::raw(" ".repeat(pad)));
            }
            if let Some(cost) = cost {
                let cost_color = if focused { foreground } else { theme.text.muted };
                let text = if status.is_empty() { cost.to_owned() } else { format!("{cost} · ") };
                right.push(Span::styled(text, Style::new().fg(cost_color)));
            }
            if !status.is_empty() {
                right.push(Span::styled(status, Style::new().fg(badge_color)));
            }
            slot.right.set_text(right);
            // Left: the current item's `▪` in the padding, as `Select` marks it; then the title first, cut at its end.
            let mut spans = Vec::new();
            if row.current {
                let marker = if focused { foreground } else { theme.text.formfield.selected };
                spans.push(Span::styled("▪ ", Style::new().fg(marker)));
            }
            if !branch.is_empty() {
                spans.push(Span::styled(branch, Style::new().fg(theme.text.muted)));
            }
            if let Some(glyph) = row.glyph {
                let placeholder = if glyph == Glyph::Working
                    && let Some((sprites, phase, neutral, bg, target)) = &kitty
                {
                    let row_bg =
                        if focused { crate::routes::session::quiet::resolve_background(&tui, background) } else { *bg };
                    let ink = resolve_spinner_ink(if focused { foreground } else { glyph.color(theme) }, *neutral);
                    if ink != *neutral || row_bg != *bg {
                        let _ = sprites.pump_colored(popup_state, ink, row_bg, Some(*target), animations);
                    }
                    sprites.steady_placeholder(popup_state, *phase, ink, row_bg, 1.0)
                } else {
                    None
                };
                if let Some((cell, fg)) = placeholder {
                    spans.push(Span::styled(cell, Style::new().fg(fg)));
                    spans.push(Span::raw(" "));
                } else {
                    if glyph == Glyph::Working {
                        fell_back = true;
                    }
                    let symbol = if glyph == Glyph::Working { spinner } else { glyph.symbol() };
                    spans.push(Span::styled(
                        format!("{symbol} "),
                        Style::new().fg(if focused { foreground } else { glyph.color(theme) }),
                    ));
                }
            }
            if let Some(kind) = kind {
                spans.push(Span::styled(kind, Style::new().fg(job_dim)));
            }
            let title_room = room(right_width);
            if tab == Tab::Jobs {
                let title_width = measure(&row.title);
                match row.detail.as_deref().filter(|_| title_width < title_room) {
                    Some(detail) => {
                        spans.push(Span::styled(row.title.clone(), Style::new().fg(foreground)));
                        let gap = usize::from(title_width > 0);
                        if let Some(rest) = title_room.checked_sub(title_width + gap).filter(|&rest| rest >= 1) {
                            let shown = fit_text(detail, rest, &measure);
                            if shown != "…" || detail == "…" {
                                let text = if gap > 0 { format!(" {shown}") } else { shown };
                                spans.push(Span::styled(text, Style::new().fg(job_dim)));
                            }
                        }
                    }
                    None => spans
                        .push(Span::styled(fit_text(&row.title, title_room, &measure), Style::new().fg(foreground))),
                }
            } else {
                // Session rows show the agent (`General`/`Explore`) muted after the title, reserving its exact
                // width before cutting the title so the badge keeps the row's right edge.
                let agent = row.agent.as_deref().filter(|agent| !agent.is_empty());
                let suffix = agent.map(|agent| format!(" · {agent}")).unwrap_or_default();
                let suffix_width = measure(&suffix);
                let title_limit = if !suffix.is_empty() && title_room > suffix_width + 4 {
                    title_room - suffix_width
                } else {
                    title_room.max(8)
                };
                let title = truncate_width(&row.title, title_limit.max(1));
                let title_width = measure(&title);
                spans.push(Span::styled(title, Style::new().fg(foreground)));
                if !suffix.is_empty() && title_width + suffix_width <= title_room.max(title_width) {
                    spans.push(Span::styled(suffix, Style::new().fg(dim)));
                }
            }
            if !parent.is_empty() {
                spans.push(Span::styled(parent, Style::new().fg(dim)));
            }
            slot.left.set_text(spans);
            slot.bar.set_text(if focused { "┃" } else { " " });
            slot.inner
                .padding_edge(Edge::Left, if row.current { DIALOG_LIST_INSET - 3 } else { DIALOG_LIST_INSET - 1 });
            slot.inner.bg(background);
            slot.view.visible(true);
        }
        let footer = footer_parts(&state, tab, band);
        drop(state);
        self.draw_footer(view, theme, footer);
        tui.app.request_redraw();
        // When using Kitty 3×3 with animations on, share ActivitySprites's single 30 fps ticker (which also keeps
        // elapsed clocks current); otherwise run the 80 ms Braille or 1 s clock timer.
        if animations && live && using_kitty && !fell_back {
            if let Some(timer) = self.timer.take() {
                tui.app.cancel_timer(timer);
            }
            if self.kitty_tick.borrow().is_none() {
                let sprites = &tui.frame.activity;
                let weak = self.this.clone();
                *self.kitty_tick.borrow_mut() = Some(sprites.subscribe(move |_| {
                    let Some(popup) = weak.upgrade() else { return false };
                    if !opencode_tui_ui::motion::running() {
                        let old = popup.kitty_tick.borrow_mut().take();
                        drop(old);
                        return false;
                    }
                    popup.draw();
                    true
                }));
            }
        } else {
            let old = self.kitty_tick.borrow_mut().take();
            drop(old);
            let tick = if animations { live || clocks } else { clocks };
            match (tick, self.timer.get()) {
                (false, Some(timer)) => {
                    self.timer.set(None);
                    tui.app.cancel_timer(timer);
                }
                (true, None) => {
                    let interval = if animations { SPINNER_INTERVAL } else { Duration::from_secs(1) };
                    let timer = tui.app.set_timeout(
                        interval,
                        bind!(self, |popup, _| {
                            popup.timer.set(None);
                            popup.frame.set(popup.frame.get().wrapping_add(1));
                            popup.draw();
                        }),
                    );
                    self.timer.set(Some(timer));
                }
                _ => {}
            }
        }
    }

    fn acquire_sprites(&self, tui: &Tui) {
        if !self.sprites_claimed.replace(true) {
            tui.frame.activity.acquire();
            crate::frame::ring::watch_placeholders(tui);
        }
    }

    fn release_sprites(&self, tui: &Tui) {
        if !self.sprites_claimed.replace(false) {
            return;
        }
        let sprites = &tui.frame.activity;
        if sprites.release() {
            crate::frame::ring::forget_placeholders(tui);
        } else if sprites.has_pending_deletes() {
            crate::routes::session::quiet::retry_flush(tui.app.clone(), sprites.clone(), tui.weak(), 40);
        }
    }

    /// The tab labels, built again only when the tabs change, and lit for the open one; `Subagents` counts the
    /// agents at work, muted. They never wrap.
    fn draw_tabs(
        self: &Rc<Self>,
        view: &Widgets,
        theme: &Theme,
        tabs: &[Tab],
        open: Tab,
        agents: usize,
        mixed_jobs: bool,
    ) {
        let same = view.tab_labels.borrow().iter().map(|(tab, _)| *tab).eq(tabs.iter().copied());
        if same && view.tabs_said.get() == Some((open, agents, mixed_jobs)) {
            return;
        }
        view.tabs_said.set(Some((open, agents, mixed_jobs)));
        if !same {
            view.tab_bar.clear();
            let labels: Vec<(Tab, Text)> = tabs
                .iter()
                .map(|&tab| {
                    let label = Text::new(&view.cx.app, tab.label(mixed_jobs))
                        .wrap(WrapMode::None)
                        .shrink(0.0)
                        .mouse_pointer(MousePointer::POINTER);
                    let weak = Rc::downgrade(self);
                    label.on_mouse(move |_, event: &MouseEvent| {
                        if !matches!(event.kind, MouseEventKind::Up(_)) {
                            return;
                        }
                        let Some(popup) = weak.upgrade() else { return };
                        let Some(tui) = popup.tui.upgrade() else { return };
                        tui.app.defer(move |_| popup.switch_to(tab));
                    });
                    view.tab_bar.add(&label);
                    (tab, label)
                })
                .collect();
            *view.tab_labels.borrow_mut() = labels;
        }
        for (tab, label) in view.tab_labels.borrow().iter() {
            let name = match *tab == open {
                true => Style::new().fg(theme.text.base).bold(),
                false => Style::new().fg(theme.text.muted),
            };
            let mut spans = vec![Span::styled(tab.label(mixed_jobs), name)];
            if *tab == Tab::Subagents && agents > 0 {
                spans.push(Span::styled(format!(" {agents}"), Style::new().fg(theme.text.muted)));
            }
            label.set_text(spans);
        }
    }

    /// The raised band `dialog::footer` draws, flush with the bottom, in OpenCode's `key label` grammar: the
    /// Subagents views on the left, lit while they show; on the right the few actions the selected row has. It is built
    /// again only when it says something new, and not at all with nothing to say.
    fn draw_footer(self: &Rc<Self>, view: &Widgets, theme: &Theme, parts: FooterParts) {
        let said = parts.said();
        if *view.footer_key.borrow() == said {
            return;
        }
        *view.footer_key.borrow_mut() = said;
        let app = &view.cx.app;
        let item = |item: Item| {
            let label = match item.lit {
                true => {
                    Style::new().fg(theme.text.action.primary.selected).bg(theme.background.action.primary.selected)
                }
                false => Style::new().fg(theme.text.muted),
            };
            let spans = vec![
                Span::styled(format!("{} ", item.key), Style::new().fg(theme.text.base)),
                Span::styled(item.label, label),
            ];
            let text = Text::new(app, spans).wrap(WrapMode::None).shrink(0.0).mouse_pointer(MousePointer::POINTER);
            let (weak, run) = (Rc::downgrade(self), item.run);
            text.on_mouse(move |_, event: &MouseEvent| {
                if let (MouseEventKind::Up(_), Some(popup)) = (event.kind, weak.upgrade()) {
                    popup.later(run);
                }
            });
            text
        };
        let group = || View::new(app).row().gap(2).shrink(0.0);
        let (left, right) = (group(), group());
        if let Some(position) = parts.position {
            left.add(&Text::new(app, position).fg(theme.text.muted).wrap(WrapMode::None));
        }
        if let Some(matches) = parts.matches {
            left.add(&Text::new(app, matches).fg(theme.text.muted).wrap(WrapMode::None));
        }
        for each in parts.left {
            left.add(&item(each));
        }
        match parts.armed {
            Some(armed) => {
                right.add(&Text::new(app, armed).fg(theme.text.feedback.error.base).wrap(WrapMode::None));
            }
            None => parts.right.into_iter().for_each(|each| drop(right.add(&item(each)))),
        }
        view.footer.clear();
        if left.children().is_empty() && right.children().is_empty() {
            return;
        }
        view.footer.add(
            &View::new(app)
                .row()
                .justify(Justify::SpaceBetween)
                .gap(2)
                .shrink(0.0)
                .margin_edge(Edge::Left, -(DIALOG_INSET as i32))
                .margin_edge(Edge::Right, -(DIALOG_INSET as i32))
                .margin_edge(Edge::Bottom, -1)
                .padding_x(DIALOG_LIST_INSET)
                .padding_y(1)
                .bg(theme.background.raised.high)
                .child(&left)
                .child(&right),
        );
    }
}

/// Reopens the session popup after a context-menu action, restoring the persisted tab/filter/folds.
fn reopen_popup(tui: &Tui) {
    tui.app.defer(bind!(tui, |tui, _| {
        let _ = tui.keymap.dispatch("session.child.first", None);
    }));
}

/// Opens a prompt and delivers the text as a real individual message to subagent `id`. Unlike the optional
/// sibling-to-sibling mailbox, this goes through the session prompt endpoint, so an idle subagent wakes and answers.
fn compose_message(tui: &Tui, id: SessionID, title: String) {
    let weak = tui.weak();
    let clear = tui.dialogs.clone();
    let id_for_title = id.clone();
    let label = cut(&id_for_title.0, 24);
    let title_text = cut(&title, 40);
    tui.dialogs.replace(
        move |cx| {
            let (weak_cancel, clear, weak_confirm, id) =
                (weak.clone(), clear.clone(), weak.clone(), id.clone());
            let sent_to = title_text.clone();
            let prompt_title = format!("Message to {title_text}");
            prompt(
                cx,
                PromptProps {
                    title: prompt_title,
                    placeholder: Some(format!("Individual message to {label} · Enter sends")),
                    on_cancel: Some(Rc::new(move || {
                        if let Some(tui) = weak_cancel.upgrade() {
                            clear.clear();
                            reopen_popup(&tui);
                        }
                    })),
                    on_confirm: Some(Rc::new(move |value: &str| {
                        let Some(tui) = weak_confirm.upgrade() else { return };
                        let text = value.trim();
                        if text.is_empty() {
                            tui.toasts.error("Type a message");
                            return;
                        }
                        let client = tui.data.client().clone();
                        let input = SessionPromptInput {
                            session_id: id.clone(),
                            text: text.to_owned(),
                            delivery: Some(Some(SessionInboxDelivery::Steer)),
                            ..Default::default()
                        };
                        tui.dialogs.clear();
                        let sent_to = sent_to.clone();
                        let weak_done = weak_confirm.clone();
                        tui.app.spawn(
                            async move { client.session_prompt(&input).await.map(|_| ()).map_err(|error| error.to_string()) },
                            move |_, result| {
                                let Some(tui) = weak_done.upgrade() else { return };
                                match result {
                                    Ok(()) => {
                                        tui.toasts.show(ToastOptions::new(
                                            Variant::Info,
                                            format!("Message sent to {sent_to}"),
                                        ));
                                        reopen_popup(&tui);
                                    }
                                    Err(error) => tui.toasts.error(format!("Message failed: {error}")),
                                }
                            },
                        );
                    })),
                    ..PromptProps::default()
                },
            )
            .0
        },
        None,
        DialogOptions::default(),
    );
}

fn paused_input(tui: &Tui, id: &SessionID, paused: bool) -> SessionUpdateInput {
    let mut metadata = tui
        .data
        .read(|state| state.session(id).and_then(|info| info.metadata.clone()).unwrap_or_default());
    let mut settings = metadata
        .get("reallyopencode")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if paused {
        settings.insert("paused".into(), json!(true));
    } else {
        settings.remove("paused");
    }
    if settings.is_empty() {
        metadata.shift_remove("reallyopencode");
    } else {
        metadata.insert("reallyopencode".into(), Value::Object(settings));
    }
    SessionUpdateInput {
        session_id: id.clone(),
        metadata: Some(metadata),
        ..Default::default()
    }
}

/// Stops one subagent (and its own running job, quietly) and marks it paused in session metadata.
fn pause_subagent(tui: &Tui, id: &SessionID, title: &str) {
    let update = paused_input(tui, id, true);
    let jobs: Vec<String> = tui.data.read(|state| {
        let root = SessionID(state.root(id).to_owned());
        state
            .jobs(&root)
            .into_iter()
            .filter_map(|job| match job {
                JobInfo::Subagent(job) if job.child_session_id == *id => Some(job.id.clone()),
                _ => None,
            })
            .collect()
    });
    let label = cut(title, 40);
    let client = tui.data.client().clone();
    let target = id.clone();
    let id_sync = id.clone();
    let weak = tui.weak();
    tui.app.spawn(
        async move {
            client.session_update(&update).await.map_err(|error| error.to_string())?;
            for job in jobs {
                let input = ExperimentalJobCancelInput { id: job, quiet: Some(true) };
                let _ = client.experimental_job_cancel(&input).await;
            }
            let _ = client
                .session_interrupt(&SessionInterruptInput { session_id: target, resume: Some(false) })
                .await;
            Ok::<_, String>(())
        },
        move |_, result| {
            let Some(tui) = weak.upgrade() else { return };
            match result {
                Ok(()) => {
                    tui.toasts.show(ToastOptions::new(Variant::Warning, format!("Paused {label}")));
                    let sync = tui.data.session_sync(&id_sync, true);
                    tui.app.spawn(sync, |_, _| {});
                }
                Err(error) => tui.toasts.error(format!("Pause failed: {error}")),
            }
        },
    );
}

/// Clears the paused flag and sends a continuation message so the subagent resumes where it stopped.
fn resume_subagent(tui: &Tui, id: &SessionID, title: &str) {
    let update = paused_input(tui, id, false);
    let label = cut(title, 40);
    let client = tui.data.client().clone();
    let id_sync = id.clone();
    let weak = tui.weak();
    let prompt_input = SessionPromptInput {
        session_id: id.clone(),
        text: "Continue the task where you stopped (paused by the user).".into(),
        delivery: Some(Some(SessionInboxDelivery::Steer)),
        ..Default::default()
    };
    tui.app.spawn(
        async move {
            client.session_update(&update).await.map_err(|error| error.to_string())?;
            client.session_prompt(&prompt_input).await.map_err(|error| error.to_string())?;
            Ok::<_, String>(())
        },
        move |_, result| {
            let Some(tui) = weak.upgrade() else { return };
            match result {
                Ok(()) => {
                    tui.toasts.show(ToastOptions::new(Variant::Info, format!("Resumed {label}")));
                    let sync = tui.data.session_sync(&id_sync, true);
                    tui.app.spawn(sync, |_, _| {});
                }
                Err(error) => tui.toasts.error(format!("Resume failed: {error}")),
            }
        },
    );
}

/// Stops a branch from the context menu: same ordered, non-quiet cascade as the `ctrl+d` footer button.
fn stop_branch(tui: &Tui, id: &SessionID, title: &str, below: usize) {
    let plan = super::stop_tree(tui, id);
    let extra = if below > 0 { format!(" + {below} below") } else { String::new() };
    let label = cut(title, 40);
    tui.toasts.show(ToastOptions::new(Variant::Info, format!("Stopping {label}{extra}")));
    if plan.pending() {
        let failed = label.clone();
        tui.app.spawn(
            plan.run(tui),
            bind!(tui, |tui, _, report: super::StopReport| {
                if report.failed > 0 {
                    log::warn!("failed to stop {failed}: {} operation(s) failed", report.failed);
                    tui.toasts.show(
                        ToastOptions::new(
                            Variant::Error,
                            format!("Failed to stop {failed}: {} operation(s) failed", report.failed),
                        )
                        .duration(Duration::from_millis(5000)),
                    );
                }
            }),
        );
    }
}

/// `tab` while it shows, else the first.
fn shown(tab: Tab, tabs: &[Tab]) -> Tab {
    if tabs.contains(&tab) { tab } else { Tab::Subagents }
}

/// The filter's query, trimmed; `None` while it is empty, as the tree reads it.
fn query(state: &State) -> Option<&str> {
    state.filter.as_deref().map(str::trim).filter(|query| !query.is_empty())
}

/// One footer item: its key, bright, then its label, muted, or lit while its view shows; a click runs it.
struct Item {
    key: &'static str,
    label: &'static str,
    lit: bool,
    run: fn(&Rc<Popup>),
}

struct FooterParts {
    /// `selected/total` counter for the visible list.
    position: Option<String>,
    /// `N matches` while a filter shows.
    matches: Option<String>,
    left: Vec<Item>,
    right: Vec<Item>,
    /// The armed stop, in the error color, in place of the right side.
    armed: Option<String>,
}

impl FooterParts {
    /// What the band says, to build it again only when that changes.
    fn said(&self) -> String {
        let items = |items: &[Item]| -> Vec<String> {
            items.iter().map(|item| format!("{} {} {}", item.key, item.label, item.lit)).collect()
        };
        format!(
            "{:?}|{:?}|{:?}|{:?}|{:?}",
            self.position, self.matches, items(&self.left), items(&self.right), self.armed
        )
    }
}

/// What the footer says: `selected/total`, `ctrl+f failed  ctrl+a all` on Subagents, and the selected row's
/// `space fold` (or `space expand`) and `ctrl+d stop`.
fn footer_parts(state: &State, tab: Tab, width: usize) -> FooterParts {
    let row = state.selected_row();
    let position = (!state.rows.is_empty())
        .then(|| format!("{}/{}", state.selected_index().map_or(1, |index| index + 1), state.rows.len()));
    let filtering = tab == Tab::Subagents && query(state).is_some();
    let matches =
        filtering.then(|| format!("{} match{}", state.rows.len(), if state.rows.len() == 1 { "" } else { "es" }));
    let item = |key, label, run| Item { key, label, lit: false, run };
    let mut left = Vec::new();
    if tab == Tab::Subagents {
        if !filtering {
            // The original shortcut labels stay clickable; extra chips add direct Active/filter clicks.
            if state.failed > 0 || state.show == Show::Failed {
                let run: fn(&Rc<Popup>) = |popup| popup.toggle_show(Show::Failed);
                left.push(Item { lit: state.show == Show::Failed, ..item("ctrl+f", "failed", run) });
            }
            let run: fn(&Rc<Popup>) = |popup| popup.toggle_show(Show::All);
            left.push(Item { lit: state.show == Show::All, ..item("ctrl+a", "all", run) });
            left.push(Item { lit: state.show == Show::Active, ..item("●", "active", |popup| popup.toggle_show(Show::Active)) });
            left.push(item("⌕", "filter", Popup::open_filter));
        } else {
            left.push(Item { key: "esc", label: "clear filter", lit: false, run: Popup::clear_filter_action });
        }
    }
    let armed = row.filter(|row| row.key.is_some() && state.armed == row.key).map(|row| {
        let below = if row.below > 0 { format!(" + {} below", row.below) } else { String::new() };
        format!("ctrl+d again to stop{below}")
    });
    let right = match (tab, row) {
        (Tab::Subagents, Some(row)) => {
            let mut actions = Vec::new();
            if let Some(fold) = row.fold {
                let (key, label) = if fold { ("space", "fold") } else { ("space", "expand") };
                let fold_item = Item { key, label, lit: false, run: Popup::fold };
                if width >= 70 {
                    actions.push(fold_item);
                }
            }
            if row.stoppable() {
                let stop = Item { key: "ctrl+d", label: "stop", lit: false, run: Popup::stop_branch_action };
                actions.push(stop);
            }
            if matches!(row.key, Some(Key::Session(_))) && width >= 72 {
                actions.push(Item { key: "✉", label: "message", lit: false, run: Popup::message_action });
                if row.paused {
                    actions.push(Item { key: "▶", label: "resume", lit: false, run: Popup::pause_resume_action });
                } else if row.working {
                    actions.push(Item { key: "⏸", label: "pause", lit: false, run: Popup::pause_resume_action });
                }
            }
            if width >= 90 {
                actions.push(Item { key: "ctrl+c", label: "copy", lit: false, run: Popup::copy_selected });
            }
            if width >= 80 {
                actions.push(Item { key: "☰", label: "actions", lit: false, run: Popup::menu_action });
            }
            actions
        }
        (Tab::Shell, Some(_)) => vec![item("ctrl+d", "kill", Popup::stop)],
        (Tab::Jobs, Some(_)) => vec![item("ctrl+d", "cancel", Popup::stop)],
        _ => Vec::new(),
    };
    FooterParts { position, matches, left, right, armed }
}

/// The session's running shells, newest last.
fn shell_rows(state: &opencode_store::State, session: &SessionID) -> Vec<Row> {
    state
        .session_shells(session)
        .into_iter()
        .filter(|shell| shell.info.status == SessionMessageShellStatus::Running)
        .map(|shell| Row {
            key: Some(Key::Shell(shell.info.id.0.clone())),
            glyph: Some(Glyph::Working),
            title: shell.info.command.split('\n').next().unwrap_or_default().to_owned(),
            clock: Some(shell.info.time.started),
            ..Row::default()
        })
        .collect()
}

fn kill(tui: &Tui, session: &SessionID, id: &str) {
    let shell =
        tui.data.read(|state| state.session_shells(session).into_iter().find(|shell| shell.info.id.0 == id).cloned());
    let Some(shell) = shell else { return };
    let client = tui.data.client().clone();
    tui.app.runtime().spawn(async move {
        let input = ShellRemoveInput {
            id: shell.info.id,
            location: Some(LocationQueryInput { directory: Some(shell.location.directory) }),
        };
        if let Err(error) = client.shell_remove(&input).await {
            log::warn!("failed to kill the shell command: {error}");
        }
    });
}

/// The running scripts and image/video jobs the session itself owns (TS `listedJobs`).
fn listed_jobs(state: &opencode_store::State, session: &SessionID) -> Vec<JobInfo> {
    state.jobs(session).into_iter().filter(|job| crate::plugins::host::is_listed_job(job, session)).cloned().collect()
}

/// A job's row (TS `jobLabel` / `jobProgress`): scripts use the first line of their code (else title), while
/// images and videos show the output file's basename, with the model inline for images.
fn job_rows(state: &opencode_store::State, session: &SessionID, jobs: &[JobInfo]) -> Vec<Row> {
    let messages = state.messages(session);
    jobs.iter()
        .map(|job| {
            let (kind, title, detail) = match job {
                JobInfo::Codemode(_) => ("Script", single_line(script_label(messages, job)), None),
                JobInfo::Image(image) => {
                    let model = single_line(&image.model);
                    let detail = model.trim();
                    ("Image", single_line(basename(&image.path)), (!detail.is_empty()).then(|| detail.to_owned()))
                }
                JobInfo::Video(video) => ("Video", single_line(basename(&video.path)), None),
                _ => unreachable!("listed_jobs only retains codemode, image, and video jobs"),
            };
            Row {
                key: Some(Key::Job(job.id().to_owned())),
                glyph: Some(Glyph::Working),
                kind: Some(kind),
                title,
                detail,
                progress: job_progress(job.progress()),
                clock: Some(job.time_started()),
                ..Row::default()
            }
        })
        .collect()
}

fn script_label<'a>(messages: &'a [SessionMessageInfo], job: &'a JobInfo) -> &'a str {
    let code = messages
        .iter()
        .flat_map(|message| match message {
            SessionMessageInfo::Assistant(message) => message.content.as_slice(),
            _ => &[],
        })
        .filter_map(|part| {
            let SessionMessageAssistantContentItem::Tool(tool) = part else { return None };
            let SessionMessageAssistantToolState::Completed(done) = &tool.state else { return None };
            let owner = done.metadata.as_ref().and_then(|metadata| metadata.get("jobID")).and_then(Value::as_str);
            (tool.name == "execute" && owner == Some(job.id())).then(|| done.input.get("code")?.as_str()).flatten()
        })
        .next_back();
    code.and_then(|code| code.split('\n').map(str::trim).find(|line| !line.is_empty()))
        .or(job.title())
        .unwrap_or("Script")
}

/// The path's final segment across `/` and `\\` separators, else the whole path (TS `jobLabel`).
fn basename(path: &str) -> &str {
    match path.rsplit(['/', '\\']).next() {
        Some(name) if !name.is_empty() => name,
        _ => path,
    }
}

/// A job's progress as its row shows it: percentage when `progress` is set, else `message` or `phase` (TS `jobProgress`).
fn job_progress(progress: Option<&JobProgress>) -> Option<String> {
    let progress = progress?;
    if let Some(value) = progress.progress.filter(|value| !value.is_nan()) {
        let share = match progress.total {
            Some(total) if total.is_finite() && total != 0.0 => value / total,
            _ => value,
        };
        return Some(format!("{}%", (share.clamp(0.0, 1.0) * 100.0).round() as u8));
    }
    progress
        .message
        .as_deref()
        .or(progress.phase.as_deref())
        .map(|text| single_line(text).trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn cell_width(text: &str, app: &App) -> usize {
    if text.is_ascii() {
        return text.len();
    }
    app.session().context().text_width(text, app.width_method()).unwrap_or_else(|_| string_width(text) as u32) as usize
}

/// Truncates `text` to `limit` cells under `measure`, stepping back past ZWJ sequences when `Wcwidth` widens them.
fn fit_text(text: &str, limit: usize, measure: &impl Fn(&str) -> usize) -> String {
    if limit == 0 {
        return String::new();
    }
    if measure(text) <= limit {
        return text.to_owned();
    }
    if limit == 1 {
        return "…".to_owned();
    }
    let out = truncate_width(text, limit);
    if measure(&out) <= limit {
        return out;
    }
    let mut trimmed = out.strip_suffix('…').unwrap_or(&out).to_owned();
    loop {
        while trimmed.ends_with('‍') {
            trimmed.pop();
        }
        if trimmed.is_empty() {
            return "…".to_owned();
        }
        let mut candidate = trimmed.clone();
        candidate.push('…');
        if measure(&candidate) <= limit {
            return candidate;
        }
        trimmed.pop();
    }
}

/// Fits a job's progress string ahead of its elapsed badge while reserving at least 12 cells for the title.
fn fit_progress(text: &str, avail: usize, measure: &impl Fn(&str) -> usize) -> Option<String> {
    let limit = avail.saturating_sub(13).min(28);
    if measure(text) <= limit {
        return Some(text.to_owned());
    }
    if limit < 4 {
        return None;
    }
    let shown = fit_text(text, limit, measure);
    (shown != "…").then_some(shown)
}

fn single_line(text: &str) -> String {
    text.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).collect()
}

/// The session's terminals, the shown one marked, then `+ New terminal`.
fn terminal_rows(tui: &Tui, session: &SessionID) -> Vec<Row> {
    let shown = crate::frame::terminal_shown(tui).then(|| tui.terminals.selected(&session.0)).flatten();
    tui.terminals
        .list(&session.0)
        .into_iter()
        .map(|terminal| Row {
            current: Some(&terminal.id.0) == shown.as_ref(),
            title: terminal.foreground_process.clone().unwrap_or_else(|| terminal.title.clone()),
            key: Some(Key::Terminal(Some(terminal.id.0))),
            ..Row::default()
        })
        .chain([Row { key: Some(Key::Terminal(None)), title: "+ New terminal".to_owned(), ..Row::default() }])
        .collect()
}

impl Drop for Popup {
    fn drop(&mut self) {
        let old = self.kitty_tick.borrow_mut().take();
        drop(old);
        if let Some(tui) = self.tui.upgrade() {
            self.release_sprites(&tui);
            for timer in [self.timer.take(), self.disarm.take()].into_iter().flatten() {
                tui.app.cancel_timer(timer);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popup_title_truncation_keeps_zwj_emoji_intact() {
        let title = format!("{}👩‍💻test", "a".repeat(21));
        for budget in 8..=30 {
            let trimmed = truncate_width(&title, budget);
            assert!(string_width(&trimmed) <= budget, "budget {budget}: {trimmed:?}");
            assert!(!trimmed.contains("\u{200d}…"), "broken ZWJ at budget {budget}: {trimmed:?}");
            assert!(!trimmed.contains("👩…"), "split woman before ZWJ at budget {budget}: {trimmed:?}");
        }
        assert_eq!(truncate_width(&title, 23), format!("{}…", "a".repeat(21)));
        assert_eq!(truncate_width(&title, 24), format!("{}👩‍💻…", "a".repeat(21)));
    }

    #[test]
    fn basename_handles_posix_windows_trailing_and_utf8_paths() {
        for (input, want) in [
            ("/work/out/hero", "hero"),
            (r"C:\work\out\clip.mp4", "clip.mp4"),
            ("clip.mp4", "clip.mp4"),
            ("/work/out/", "/work/out/"),
            ("/", "/"),
            ("", ""),
            ("/work/海报.png", "海报.png"),
        ] {
            assert_eq!(basename(input), want, "{input:?}");
        }
    }

    #[test]
    fn job_progress_formats_share_clamps_and_falls_back_to_message_or_phase() {
        assert_eq!(job_progress(None), None);
        assert_eq!(job_progress(Some(&JobProgress::default())), None);
        let p = |progress, total, message: Option<&str>, phase: Option<&str>| JobProgress {
            progress,
            total,
            message: message.map(str::to_owned),
            phase: phase.map(str::to_owned),
            ..JobProgress::default()
        };
        assert_eq!(job_progress(Some(&p(Some(0.42), None, Some("Rendering"), None))).as_deref(), Some("42%"));
        assert_eq!(job_progress(Some(&p(Some(0.0), Some(0.0), None, None))).as_deref(), Some("0%"));
        assert_eq!(job_progress(Some(&p(Some(3.0), Some(12.0), None, None))).as_deref(), Some("25%"));
        assert_eq!(job_progress(Some(&p(Some(7.0), Some(5.0), None, None))).as_deref(), Some("100%"));
        assert_eq!(job_progress(Some(&p(Some(-0.2), None, None, None))).as_deref(), Some("0%"));
        assert_eq!(job_progress(Some(&p(Some(f64::NAN), None, None, Some("queue")))).as_deref(), Some("queue"));
        assert_eq!(
            job_progress(Some(&p(None, None, Some("Queued\nnext"), Some("render")))).as_deref(),
            Some("Queued next")
        );
        assert_eq!(job_progress(Some(&p(None, None, Some(""), Some("render")))), None);
        assert_eq!(job_progress(Some(&p(None, None, Some("   "), Some("render")))), None);
        assert_eq!(job_progress(Some(&p(None, None, None, Some("finalizing")))).as_deref(), Some("finalizing"));
    }

    #[test]
    fn fit_progress_respects_title_budget_and_caps_long_messages() {
        assert_eq!(fit_progress("5%", 14, &string_width), None);
        assert_eq!(fit_progress("5%", 15, &string_width).as_deref(), Some("5%"));
        assert_eq!(fit_progress("42%", 15, &string_width), None);
        assert_eq!(fit_progress("42%", 16, &string_width).as_deref(), Some("42%"));
        assert_eq!(fit_progress("100%", 16, &string_width), None);
        assert_eq!(fit_progress("100%", 17, &string_width).as_deref(), Some("100%"));
        let long = "Rendering frame 12 of 480 with denoising";
        let shown = fit_progress(long, 60, &string_width).unwrap();
        assert_eq!(string_width(&shown), 28);
        assert!(shown.ends_with('…'));
        // Under Wcwidth, a ZWJ family emoji widens to 8 cells; fit_text must not overflow or leave a trailing ZWJ.
        let wcwidth =
            |text: &str| text.chars().map(|ch| unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0)).sum::<usize>();
        let cut = fit_text("👨‍👩‍👧‍👦", 5, &wcwidth);
        assert!(wcwidth(&cut) <= 5, "{cut:?}");
        assert!(cut.ends_with('…') && !cut.trim_end_matches('…').ends_with('‍'), "{cut:?}");
    }

    #[test]
    fn single_line_replaces_control_chars_without_splitting_emoji() {
        assert_eq!(single_line("a\nb\rc\td"), "a b c d");
        assert_eq!(single_line("clip_👨‍👩‍👧‍👦.mp4"), "clip_👨‍👩‍👧‍👦.mp4");
    }

    #[test]
    fn tab_name_and_label_follow_mixed_jobs() {
        assert_eq!(Tab::named("jobs"), Some(Tab::Jobs));
        assert_eq!(Tab::named("scripts"), None);
        assert_eq!(Tab::Jobs.label(false), "Scripts");
        assert_eq!(Tab::Jobs.label(true), "Jobs");
    }
}
