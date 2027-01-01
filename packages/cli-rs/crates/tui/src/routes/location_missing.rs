//! Offer to move the session when the server cannot find its working directory.

use opencode_api::generated::{AbsolutePath, ProjectID, SessionMoveInput, WorktreeCreateInput};
use opencode_store::Data;

use crate::dialogs::worktrees::Selection;
use crate::prelude::*;

/// What a location-missing prompt reads and how it picks a new directory. The main route uses `tui.data` and the
/// worktrees dialog; a Side View pane passes its own store and a pane-scoped chooser.
pub struct Scope {
    pub data: Data,
    pub side_pane: Option<u64>,
    pub on_choose: Option<Rc<dyn Fn(&Tui, String)>>,
}

pub struct LocationMissing {
    tui: Weak<Tui>,
    session: SessionID,
    data: Data,
    side_pane: Option<u64>,
    on_choose: Option<Rc<dyn Fn(&Tui, String)>>,
    root: View,
    active: Cell<bool>,
    /// The missing directory the view names, while it shows.
    directory: RefCell<Option<String>>,
    layer: RefCell<Option<Disposer>>,
}

impl LocationMissing {
    pub fn new(tui: &Tui, session: &SessionID) -> Self {
        Self::scoped(
            tui,
            session,
            Scope { data: tui.data.clone(), side_pane: None, on_choose: None },
        )
    }

    pub fn scoped(tui: &Tui, session: &SessionID, scope: Scope) -> Self {
        let root = View::new(&tui.app).column().shrink(0.0).max_height(15).visible(false);
        Self {
            tui: tui.weak(),
            session: session.clone(),
            data: scope.data,
            side_pane: scope.side_pane,
            on_choose: scope.on_choose,
            root,
            active: Cell::new(false),
            directory: RefCell::default(),
            layer: RefCell::new(None),
        }
    }

    /// Draws the view in the page theme again; it holds no state of its own.
    pub fn restyle(&self, tui: &Tui) {
        if let Some(directory) = &*self.directory.borrow() {
            self.root.clear();
            self.root
                .add(&view(tui, &self.session, directory, self.on_choose.clone()));
        }
    }

    pub fn root(&self) -> &View {
        &self.root
    }

    pub fn active(&self) -> bool {
        self.active.get()
    }

    /// Shows the view while the location error names the session's directory (main route).
    pub fn sync(&self, tui: &Tui) {
        if self.side_pane.is_some() {
            return;
        }
        let here = |location: &opencode_store::Location| {
            self.data.read(|state| {
                state.session(&self.session).is_some_and(|info| info.location.directory.0 == location.directory)
            })
        };
        let missing = crate::features::location::error(tui).filter(here).map(|location| location.directory);
        self.apply(tui, missing);
    }

    /// Sets the missing directory for a scoped pane, as detected from its own server.
    pub fn set_missing(&self, tui: &Tui, missing: Option<String>) {
        self.apply(tui, missing);
    }

    fn apply(&self, tui: &Tui, missing: Option<String>) {
        if missing == *self.directory.borrow() && missing.is_some() == self.active.get() {
            return;
        }
        self.active.set(missing.is_some());
        self.directory.replace(missing.clone());
        self.root.clear();
        dispose(tui, self.layer.take());
        let Some(directory) = missing else {
            self.root.visible(false);
            tui.app.request_redraw();
            return;
        };
        self.root
            .add(&view(tui, &self.session, &directory, self.on_choose.clone()));
        self.root.visible(true);
        let session = self.session.clone();
        let on_choose = self.on_choose.clone();
        let dir = directory.clone();
        let mut layer = KeymapLayer::new(vec![
            TuiCommand::inline(
                "return",
                bind!(tui, |tui, _, _| match &on_choose {
                    Some(choose) => choose(&tui, dir.clone()),
                    None => choose_global(&tui, session.clone(), dir.clone()),
                }),
            )
            .title("Select option")
            .group("Session recovery"),
        ]);
        layer = match self.side_pane {
            Some(pane) => layer.enabled(Condition::when(bind!(tui, |tui| {
                tui.side_view.active() && tui.side_view.focused_pane_id() == Some(pane)
            }))),
            None => layer.enabled(Condition::when(bind!(tui, |tui| !tui.side_view.active()))),
        };
        match tui.keymap.layer(layer) {
            Ok(disposer) => *self.layer.borrow_mut() = Some(disposer),
            Err(error) => log::error!("location keymap layer: {error}"),
        }
        // The prompt hides; it must not keep the keys. A pane only blurs while it owns the input.
        let owns_input = match self.side_pane {
            Some(pane) => tui.side_view.active() && tui.side_view.focused_pane_id() == Some(pane),
            None => true,
        };
        if owns_input {
            tui.app.blur();
        }
        tui.app.request_redraw();
    }
}

impl Drop for LocationMissing {
    fn drop(&mut self) {
        if let Some(tui) = self.tui.upgrade() {
            dispose(&tui, self.layer.take());
        }
    }
}

/// Unregisters the `return` layer. A command may drop the view while the keymap runs it, so the layer goes
/// afterwards.
fn dispose(tui: &Tui, layer: Option<Disposer>) {
    if let Some(layer) = layer {
        tui.app.defer(move |_| drop(layer));
    }
}

fn view(tui: &Tui, session: &SessionID, directory: &str, on_choose: Option<Rc<dyn Fn(&Tui, String)>>) -> View {
    let app = &tui.app;
    let theme = tui.page();
    let home = opencode_local::paths::home();
    let shown = opencode_tui_ui::select::truncate_middle(&opencode_tui_ui::path::abbreviate_home(directory, &home), 72);
    let header = View::new(app)
        .row()
        .gap(1)
        .padding_edge(Edge::Left, 1)
        .shrink(0.0)
        .child(&Text::new(app, "△").fg(theme.text.feedback.warning.base))
        .child(&Text::new(app, "Session location unavailable").fg(theme.text.base));
    let body = View::new(app)
        .column()
        .padding_edge(Edge::Left, 1)
        .gap(1)
        .child(&Text::new(app, shown).fg(theme.text.muted))
        .child(&Text::new(app, "Choose another directory to continue this session.").fg(theme.text.base));
    let content = View::new(app)
        .column()
        .gap(1)
        .padding_edge(Edge::Left, 1)
        .padding_edge(Edge::Right, 3)
        .padding_y(1)
        .grow(1.0)
        .basis(Length::Auto)
        .child(&header)
        .child(&body);
    let action = View::new(app)
        .padding_x(1)
        .bg(theme.background.action.primary.focused)
        .child(&Text::new(app, "Choose directory").fg(theme.text.action.primary.focused));
    let actions = View::new(app).row().gap(1).shrink(0.0).child(&action);
    let hints = View::new(app).row().gap(2).shrink(0.0).child(
        &View::new(app)
            .row()
            .gap(1)
            .child(&Text::new(app, "enter").fg(theme.text.base))
            .child(&Text::new(app, "confirm").fg(theme.text.muted)),
    );
    let footer = super::session::permission::footer(app, &theme, app.size().0 < 80).child(&actions).child(&hints);
    let (session, directory) = (session.clone(), directory.to_owned());
    action.mouse_pointer(MousePointer::POINTER).on_click(bind!(tui, |tui, _, _| match &on_choose {
        Some(choose) => choose(&tui, directory.clone()),
        None => choose_global(&tui, session.clone(), directory.clone()),
    }));
    View::new(app)
        .column()
        .bg(theme.background.raised.base)
        .border(BorderStyle::Heavy)
        .border_sides(Sides::LEFT)
        .border_color(theme.background.action.primary.focused)
        .child(&content)
        .child(&footer)
}

/// `open`: the worktrees dialog for the session's project; the pick (a new worktree is created first) is
/// where the session moves.
fn choose_global(tui: &Tui, session: SessionID, directory: String) {
    let Some((project, subdirectory)) = tui.data.read(|state| {
        state
            .session(&session)
            .map(|info| (info.project_id.clone(), info.subpath.as_ref().is_some_and(|sub| !sub.0.is_empty())))
    }) else {
        return;
    };
    crate::dialogs::worktrees::show(
        tui,
        crate::dialogs::worktrees::Props {
            project_id: project.clone(),
            location: Some(opencode_store::Location::new(directory.clone())),
            current: Some(Selection::Directory { directory, subdirectory }),
            on_select: Rc::new(move |tui, selection| {
                tui.dialogs.clear();
                match selection {
                    Selection::Directory { directory, .. } => {
                        move_session_global(tui, session.clone(), directory)
                    }
                    Selection::New { name } => create(tui, session.clone(), project.clone(), name),
                }
            }),
            on_current_change: None,
        },
    );
}

fn create(tui: &Tui, session: SessionID, project: ProjectID, name: String) {
    let client = tui.data.client().clone();
    let input = WorktreeCreateInput { project_id: project, name: Some(name), ..WorktreeCreateInput::default() };
    tui.app.spawn(
        async move { client.worktree_create(&input).await },
        bind!(tui, |tui, _, result| {
            match result.map(|created| created.directory.0) {
                Ok(directory) if !directory.is_empty() => move_session_global(&tui, session, directory),
                result => tui.toasts.show(
                    ToastOptions::new(
                        Variant::Error,
                        result
                            .map_or_else(|error| error.tui_message(), |_| "No worktree directory returned".to_owned()),
                    )
                    .title("Creating workspace failed"),
                ),
            }
        }),
    );
}

fn move_session_global(tui: &Tui, session: SessionID, directory: String) {
    let client = tui.data.client().clone();
    let input = SessionMoveInput { session_id: session, directory: AbsolutePath(directory), delivery: None };
    tui.app.spawn(
        async move { client.session_move(&input).await },
        bind!(tui, |tui, _, result| if let Err(error) = result {
            tui.toasts.show(
                ToastOptions::new(Variant::Error, error.to_string())
                    .title("Failed to move session")
                    .duration(Duration::from_millis(5000)),
            );
        }),
    );
}
