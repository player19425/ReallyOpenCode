//! Preview themes while browsing; persist the choice only on Enter.

use opencode_tui_ui::select::{Select, select};

use crate::dialogs::settings::{set_path, update};
use crate::prelude::*;

/// Internal row values; never valid theme names.
const CREATE: &str = "\0create-custom-theme";
const MANAGE: &str = "\0manage-custom-themes";
const IMPORT: &str = "\0import-custom-theme";

pub fn install(tui: &Rc<Tui>) {
    let command = TuiCommand::new("theme.switch", bind!(tui, |tui, _, _| show(&tui, None)))
        .bind(Bind::Off)
        .title("Switch theme")
        .group("System")
        .palette()
        .slash("themes");
    let commands = vec![
        TuiCommand::new("theme.editor.create", bind!(tui, |tui, _, _| super::theme_editor::create(&tui)))
            .bind(Bind::Off)
            .title("Create custom theme")
            .group("System")
            .palette()
            .slash("theme-create"),
        TuiCommand::new("theme.editor.manage", bind!(tui, |tui, _, _| super::theme_editor::manage(&tui)))
            .bind(Bind::Off)
            .title("Manage custom themes")
            .group("System")
            .palette()
            .slash("theme-manage"),
        TuiCommand::new("theme.editor.import", bind!(tui, |tui, _, _| super::theme_editor::import(&tui)))
            .bind(Bind::Off)
            .title("Import custom theme")
            .group("System")
            .palette()
            .slash("theme-import"),
    ];
    tui.keymap.install(
        "theme list",
        [
            KeymapLayer::global(std::iter::once(command).chain(commands).collect()),
            KeymapLayer::default().bindings(["theme.switch"]),
        ],
    );
}

/// `DialogThemeList`, in place of any open dialog. `on_close` returns to the caller (Settings) on Escape and
/// after a pick, instead of closing every dialog.
pub fn show(tui: &Tui, on_close: Option<Rc<dyn Fn()>>) {
    let list = Rc::new(List {
        tui: tui.weak(),
        initial: tui.theme.borrow().selected().to_owned(),
        on_close,
        confirmed: Cell::new(false),
        select: RefCell::new(None),
    });
    list.open();
}

struct List {
    tui: Weak<Tui>,
    /// The theme the dialog opened with, restored unless a theme is picked.
    initial: String,
    on_close: Option<Rc<dyn Fn()>>,
    confirmed: Cell<bool>,
    select: RefCell<Option<Select<String>>>,
}

impl List {
    fn open(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let list = self.clone();
        // The theme names in `localeCompare` base order, after the custom-theme entries.
        let mut names = tui.theme.borrow().names();
        names.sort_by_key(|name| name.to_lowercase());
        let mut rows = vec![
            SelectOption::new("Create custom theme", CREATE.to_owned())
                .description("Wizard: name, base, mode and tokens with live preview"),
            SelectOption::new("Manage custom themes…", MANAGE.to_owned())
                .description("Edit, duplicate, export or delete your themes"),
            SelectOption::new("Import theme…", IMPORT.to_owned())
                .description("Load a theme .json file into the themes folder"),
        ];
        rows.extend(names.into_iter().map(|name| SelectOption::new(name.clone(), name)));
        tui.dialogs.replace(
            move |cx| {
                let mut props = SelectProps::new("Themes", rows.clone());
                props.search_in_title = true;
                props.title_placeholder = Some("Search themes".to_owned());
                props.current = Some(list.initial.clone());
                // Open on the custom-theme entry so it is visible without scrolling; the current theme keeps its
                // marker.
                props.focus_target = Some(CREATE.to_owned());
                props.on_move = Some(Rc::new({
                    let list = Rc::downgrade(&list);
                    bind!(list, |list, option| list.preview(&option.value))
                }));
                props.on_select = Some(Rc::new({
                    let list = Rc::downgrade(&list);
                    bind!(list, |list, option| list.pick(&option.value))
                }));
                props.on_filter = Some(Rc::new({
                    let list = Rc::downgrade(&list);
                    bind!(list, |list, query| list.filtered(query))
                }));
                props.on_cancel = list.on_close.clone();
                let (view, handle) = select(cx, props);
                *list.select.borrow_mut() = Some(handle);
                // The dialog owns the list; its callbacks hold weak references.
                let owner = list.clone();
                cx.on_dismiss(move || owner.closed());
                view
            },
            None,
            DialogOptions::default(),
        );
    }

    /// `themes.set(name)` without the write.
    fn preview(&self, name: &str) {
        let Some(tui) = self.tui.upgrade() else { return };
        if name.starts_with('\0') || tui.theme.borrow().selected() == name {
            return;
        }
        tui.theme.borrow_mut().config_name(name);
        tui.theme_changed();
    }

    /// `onFilter`: the first match, or the opening theme once the filter is empty.
    fn filtered(self: &Rc<Self>, query: &str) {
        if query.is_empty() {
            let initial = self.initial.clone();
            self.preview(&initial);
            return;
        }
        // The select filters the rows after it reports the query.
        let Some(tui) = self.tui.upgrade() else { return };
        let list = self.clone();
        tui.app.defer(move |_| {
            let first = list.select.borrow().as_ref().and_then(|select| select.filtered().into_iter().next());
            if let Some(first) = first {
                list.preview(&first.value);
            }
        });
    }

    fn pick(self: &Rc<Self>, name: &str) {
        let Some(tui) = self.tui.upgrade() else { return };
        self.confirmed.set(true);
        match name {
            CREATE => {
                super::theme_editor::create(&tui);
                return;
            }
            MANAGE => {
                super::theme_editor::manage(&tui);
                return;
            }
            IMPORT => {
                super::theme_editor::import(&tui);
                return;
            }
            _ => {}
        }
        if tui.theme.borrow().selected() != name {
            tui.theme.borrow_mut().config_name(name);
            tui.theme_changed();
        }
        let name = Value::from(name);
        update(&tui, move |draft| set_path(draft, &["theme", "name"], name));
        match &self.on_close {
            Some(on_close) => on_close(),
            None => tui.dialogs.clear(),
        }
    }

    /// Restore the opening theme on cancel.
    fn closed(&self) {
        if self.confirmed.get() {
            return;
        }
        let Some(tui) = self.tui.upgrade() else { return };
        if tui.theme.borrow().selected() == self.initial {
            return;
        }
        tui.theme.borrow_mut().config_name(&self.initial);
        tui.theme_changed();
    }
}
