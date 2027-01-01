//! Custom theme wizard: name, base, mode, semantic token categories, color picker with hex/palette, live preview,
//! validation with the theme decoder, save to `<config>/opencode/themes/<slug>.json`, apply, duplicate, export,
//! import and delete. Only files under the user's themes directory are ever edited or removed.

use std::path::{Path, PathBuf};

use opencode_local::storage::write_text_atomic;
use opencode_tui_ui::confirm::{ConfirmProps, confirm};
use opencode_tui_ui::dialog::{DIALOG_INSET, FocusId};
use opencode_tui_ui::prompt::{PromptProps, prompt};
use opencode_tui_ui::select::Choice;
use opencode_tui_ui::theme::{self, ThemeMode};
use serde_json::{Map, Value};

use super::settings::{set_path, update};
use crate::prelude::*;

pub const SCHEMA_URL: &str = "https://opencode.ai/theme.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenDef {
    pub category: &'static str,
    pub label: &'static str,
    /// TypeScript token path, also the V2 document path inside `dark`/`light`.
    pub path: &'static str,
}

pub const TOKENS: &[TokenDef] = &[
    TokenDef { category: "Background & text", label: "Base background", path: "background.base" },
    TokenDef { category: "Background & text", label: "Elevated background", path: "background.raised.base" },
    TokenDef { category: "Background & text", label: "High elevated background", path: "background.raised.high" },
    TokenDef { category: "Background & text", label: "Base text", path: "text.base" },
    TokenDef { category: "Background & text", label: "Muted text", path: "text.muted" },
    TokenDef { category: "Background & text", label: "Border", path: "border.base" },
    TokenDef { category: "Background & text", label: "Scrollbar", path: "scrollbar.base" },
    TokenDef { category: "Actions", label: "Primary action text", path: "text.action.primary.base" },
    TokenDef { category: "Actions", label: "Primary action background", path: "background.action.primary.base" },
    TokenDef { category: "Actions", label: "Secondary action text", path: "text.action.secondary.base" },
    TokenDef { category: "Feedback", label: "Error", path: "text.feedback.error.base" },
    TokenDef { category: "Feedback", label: "Warning", path: "text.feedback.warning.base" },
    TokenDef { category: "Feedback", label: "Success", path: "text.feedback.success.base" },
    TokenDef { category: "Feedback", label: "Info", path: "text.feedback.info.base" },
    TokenDef { category: "Diffs", label: "Diff added (text)", path: "diff.text.added" },
    TokenDef { category: "Diffs", label: "Diff removed (text)", path: "diff.text.removed" },
    TokenDef { category: "Diffs", label: "Diff added (background)", path: "diff.background.added" },
    TokenDef { category: "Diffs", label: "Diff removed (background)", path: "diff.background.removed" },
    TokenDef { category: "Syntax", label: "Comentario", path: "syntax.comment" },
    TokenDef { category: "Syntax", label: "Keyword", path: "syntax.keyword" },
    TokenDef { category: "Syntax", label: "Function", path: "syntax.function" },
    TokenDef { category: "Syntax", label: "Variable", path: "syntax.variable" },
    TokenDef { category: "Syntax", label: "String", path: "syntax.string" },
    TokenDef { category: "Syntax", label: "Number", path: "syntax.number" },
    TokenDef { category: "Syntax", label: "Type", path: "syntax.type" },
    TokenDef { category: "Syntax", label: "Operator", path: "syntax.operator" },
    TokenDef { category: "Syntax", label: "Punctuation", path: "syntax.punctuation" },
    TokenDef { category: "Markdown", label: "Text", path: "markdown.text" },
    TokenDef { category: "Markdown", label: "Heading", path: "markdown.heading" },
    TokenDef { category: "Markdown", label: "Link", path: "markdown.link" },
    TokenDef { category: "Markdown", label: "Link text", path: "markdown.linkText" },
    TokenDef { category: "Markdown", label: "Code", path: "markdown.code" },
    TokenDef { category: "Markdown", label: "Block quote", path: "markdown.blockQuote" },
    TokenDef { category: "Markdown", label: "Emphasis", path: "markdown.emphasis" },
    TokenDef { category: "Markdown", label: "Strong", path: "markdown.strong" },
    TokenDef { category: "Markdown", label: "Horizontal rule", path: "markdown.horizontalRule" },
    TokenDef { category: "Markdown", label: "List item", path: "markdown.listItem" },
    TokenDef { category: "Markdown", label: "List enumeration", path: "markdown.listEnumeration" },
    TokenDef { category: "Markdown", label: "Image", path: "markdown.image" },
    TokenDef { category: "Markdown", label: "Image text", path: "markdown.imageText" },
    TokenDef { category: "Markdown", label: "Code block", path: "markdown.codeBlock" },
];

pub const CATEGORIES: &[&str] = &["Background & text", "Actions", "Feedback", "Diffs", "Syntax", "Markdown"];

pub const PALETTE: &[(&str, &str)] = &[
    ("Black", "#000000"),
    ("Dark gray", "#1a1a1a"),
    ("Gray", "#808080"),
    ("Light gray", "#c0c0c0"),
    ("White", "#ffffff"),
    ("Red", "#e53935"),
    ("Orange", "#fb8c00"),
    ("Yellow", "#fdd835"),
    ("Green", "#43a047"),
    ("Teal", "#00acc1"),
    ("Blue", "#1e88e5"),
    ("Indigo", "#5e35b1"),
    ("Purple", "#8e24aa"),
    ("Pink", "#d81b60"),
    ("Brown", "#6d4c41"),
    ("Mint", "#4fd6be"),
    ("Coral", "#ff6b6b"),
    ("Sky", "#87ceeb"),
];

/// Filename slug for a theme name. Empty -> `custom-theme`.
pub fn slug(name: &str) -> String {
    let slug = super::worktree_name::slugify(name);
    if slug.is_empty() { "custom-theme".to_owned() } else { slug }
}

fn mode_key(mode: ThemeMode) -> &'static str {
    if mode == ThemeMode::Light { "light" } else { "dark" }
}

fn other_mode(mode: ThemeMode) -> ThemeMode {
    if mode == ThemeMode::Light { ThemeMode::Dark } else { ThemeMode::Light }
}

#[derive(Clone, Debug)]
pub struct ThemeDraft {
    pub name: String,
    pub base: String,
    pub mode: ThemeMode,
    pub document: Value,
    /// A new theme defines only its chosen mode; an edit keeps the modes the file already had.
    pub exclusive: bool,
}

impl ThemeDraft {
    /// Duplicates `base_document` into a new theme defining only `mode` (copying the other mode's definition when
    /// the base does not support `mode`, so the result is always a valid single-mode V2 document).
    pub fn from_base(name: &str, base: &str, base_document: &Value, mode: ThemeMode) -> Result<Self, String> {
        let normalized = theme::normalize_theme(base_document)?;
        let definition = normalized
            .get(mode_key(mode))
            .or_else(|| normalized.get(mode_key(other_mode(mode))))
            .cloned()
            .ok_or_else(|| "The base theme does not define any mode".to_owned())?;
        let mut map = Map::new();
        map.insert("$schema".into(), Value::from(SCHEMA_URL));
        if let Some(base_layer) = normalized.get("base") {
            map.insert("base".into(), base_layer.clone());
        }
        map.insert(mode_key(mode).into(), definition);
        Ok(Self {
            name: name.to_owned(),
            base: base.to_owned(),
            mode,
            document: Value::Object(map),
            exclusive: true,
        })
    }

    /// Opens an existing user theme for editing, keeping all of its modes. Chooses `preferred` when defined.
    pub fn from_existing(name: &str, document: &Value, preferred: ThemeMode) -> Result<Self, String> {
        let normalized = theme::normalize_theme(document)?;
        let has = |mode: ThemeMode| normalized.get(mode_key(mode)).is_some();
        let mode = if has(preferred) {
            preferred
        } else if has(ThemeMode::Dark) {
            ThemeMode::Dark
        } else if has(ThemeMode::Light) {
            ThemeMode::Light
        } else {
            return Err("The theme does not define any mode".to_owned());
        };
        Ok(Self {
            name: name.to_owned(),
            base: "custom".to_owned(),
            mode,
            document: normalized,
            exclusive: false,
        })
    }

    /// Switches the mode being edited. A new theme moves its single definition; an existing one clones the current
    /// definition into the missing mode while keeping the other.
    pub fn set_mode(&mut self, mode: ThemeMode) {
        if self.mode == mode {
            return;
        }
        let from = mode_key(self.mode);
        let to = mode_key(mode);
        let Some(document) = self.document.as_object_mut() else { return };
        if document.get(to).is_some() {
            self.mode = mode;
            return;
        }
        let Some(current) = document.get(from).cloned() else { return };
        if self.exclusive {
            document.remove(from);
        }
        document.insert(to.to_owned(), current);
        self.mode = mode;
    }

    /// The resolved document in the edited mode when `token` cannot be read as a literal hex value.
    pub fn token_value(&self, path: &str) -> String {
        if let Some(Value::String(text)) = self.document.get(mode_key(self.mode)).and_then(|mode| get_path(mode, path)) {
            if theme::is_hex_color(text) {
                return text.to_ascii_lowercase();
            }
        }
        if let Ok((resolved, _)) = theme::resolve_theme_document(&self.document, self.mode) {
            if let Some(color) = resolved.get(path) {
                return theme::color_hex(*color);
            }
        }
        "#000000".to_owned()
    }

    /// Writes `hex` at `path` inside the edited mode. Rejects anything the theme decoder would not accept.
    pub fn set_token(&mut self, path: &str, hex: &str) -> Result<(), String> {
        let hex = hex.trim().to_ascii_lowercase();
        if !theme::is_hex_color(&hex) {
            return Err(format!("Invalid color: {hex} (use #rrggbb)"));
        }
        let Some(document) = self.document.as_object_mut() else { return Err("Invalid document".to_owned()) };
        let Some(mode) = document.get_mut(mode_key(self.mode)).and_then(Value::as_object_mut) else {
            return Err("The theme mode is not an object".to_owned());
        };
        set_nested(mode, path, Value::String(hex));
        Ok(())
    }

    /// Runs the theme decoder and resolver over the draft, returning the normalized document to save/apply.
    pub fn validated(&self) -> Result<Value, String> {
        theme::normalize_theme(&self.document)
    }

    pub fn to_json(&self) -> Result<String, String> {
        let document = self.validated()?;
        Ok(serde_json::to_string_pretty(&document).map_err(|error| error.to_string())? + "\n")
    }
}

fn get_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(value, |node, key| node.get(key))
}

fn set_nested(node: &mut Map<String, Value>, path: &str, value: Value) {
    let mut parts = path.split('.').peekable();
    let mut current = node;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            current.insert(part.to_owned(), value);
            return;
        }
        let child = current.entry(part.to_owned()).or_insert_with(|| Value::Object(Map::new()));
        if !child.is_object() {
            *child = Value::Object(Map::new());
        }
        current = child.as_object_mut().expect("an object");
    }
}

/// `<config>/opencode/themes`.
pub fn themes_dir(tui: &Tui) -> Option<PathBuf> {
    tui.paths().map(|paths| paths.config.join("themes"))
}

/// User theme files in `themes_dir`, sorted by slug. Missing directory -> empty.
pub fn list_user_themes(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file() || kind.is_symlink()))
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                let name = path.file_stem()?.to_string_lossy().into_owned();
                (!name.starts_with('.')).then_some(name)
            } else {
                None
            }
        })
        .collect();
    names.sort();
    names
}

fn user_path(dir: &Path, slug: &str) -> Result<PathBuf, String> {
    if slug.is_empty() || slug.contains(['/', '\\', '.']) || slug == ".." {
        return Err(format!("Invalid theme name: {slug}"));
    }
    Ok(dir.join(format!("{slug}.json")))
}

/// Reads `<themes>/<slug>.json`.
pub fn read_user_theme(dir: &Path, slug: &str) -> Result<Value, String> {
    let path = user_path(dir, slug)?;
    let text = std::fs::read_to_string(&path).map_err(|error| format!("Could not read {}: {error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| format!("Invalid JSON in {}: {error}", path.display()))
}

fn write_json(path: &Path, document: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let text = serde_json::to_string_pretty(document).map_err(|error| error.to_string())? + "\n";
    write_text_atomic(path, &text).map_err(|error| error.to_string())
}

/// Validates and writes a user theme, returning its path.
pub fn save_user_theme(dir: &Path, draft: &ThemeDraft) -> Result<PathBuf, String> {
    let slug = slug(&draft.name);
    let path = user_path(dir, &slug)?;
    let document = draft.validated()?;
    write_json(&path, &document)?;
    Ok(path)
}

/// Writes an already validated document to `dir/<slug>.json` (used by import/duplicate).
pub fn save_user_document(dir: &Path, slug: &str, document: &Value) -> Result<PathBuf, String> {
    let validated = theme::normalize_theme(document)?;
    let path = user_path(dir, slug)?;
    write_json(&path, &validated)?;
    Ok(path)
}

/// Deletes only a file under the user's themes directory.
pub fn delete_user_theme(dir: &Path, slug: &str) -> Result<(), String> {
    let path = user_path(dir, slug)?;
    if !path.is_file() {
        return Err(format!("Custom theme \"{slug}\" does not exist"));
    }
    std::fs::remove_file(&path).map_err(|error| format!("Could not delete {}: {error}", path.display()))
}

/// Exports a draft as a standalone OpenCode-compatible V2 JSON file.
pub fn export_theme(path: &Path, draft: &ThemeDraft) -> Result<(), String> {
    let document = draft.validated()?;
    write_json(path, &document)
}

/// Reads and validates a theme `.json` file, saving it under the user's themes directory with the file's slug.
/// Returns the slug and normalized document.
pub fn import_theme(dir: &Path, source: &Path) -> Result<(String, Value), String> {
    let text = std::fs::read_to_string(source).map_err(|error| format!("Could not read {}: {error}", source.display()))?;
    let value: Value = serde_json::from_str(&text).map_err(|error| format!("Invalid JSON: {error}"))?;
    let normalized = theme::normalize_theme(&value)?;
    let stem = source.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
    let slug = slug(&stem);
    save_user_document(dir, &slug, &normalized)?;
    Ok((slug, normalized))
}

// ---- UI --------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum RowAction {
    Name,
    Base,
    Mode,
    Category(usize),
    Preview,
    Save,
    Duplicate,
    Export,
    Delete,
    Cancel,
    Token(usize),
    Hex,
    Color(&'static str),
    Back,
}

struct EditorState {
    draft: RefCell<ThemeDraft>,
    original_slug: RefCell<Option<String>>,
    original_doc: RefCell<Option<Value>>,
    initial_theme: String,
    preview_name: RefCell<String>,
}

impl EditorState {
    fn new(tui: &Tui, draft: ThemeDraft, original_slug: Option<String>, original_doc: Option<Value>) -> Rc<Self> {
        let slug = slug(&draft.name);
        Rc::new(Self {
            draft: RefCell::new(draft),
            original_slug: RefCell::new(original_slug),
            original_doc: RefCell::new(original_doc),
            initial_theme: tui.theme.borrow().selected().to_owned(),
            preview_name: RefCell::new(slug),
        })
    }
}

/// Starts the wizard from the currently shown theme.
pub fn create(tui: &Tui) {
    let default_name = "my-theme".to_owned();
    let weak = tui.weak();
    tui.dialogs.replace(
        move |cx| {
            let weak = weak.clone();
            let (view, _) = prompt(
                cx,
                PromptProps {
                    title: "Create custom theme".into(),
                    subtitle: Some("Name of the new theme".into()),
                    placeholder: Some("Theme name".into()),
                    value: Some(default_name.clone()),
                    on_confirm: Some(Rc::new(move |value: &str| {
                        let Some(tui) = weak.upgrade() else { return };
                        let name = value.trim();
                        let name = if name.is_empty() { "my-theme" } else { name };
                        new_from_current(&tui, name);
                    })),
                    ..PromptProps::default()
                },
            );
            view
        },
        None,
        DialogOptions::default(),
    );
}

fn new_from_current(tui: &Tui, name: &str) {
    let base = tui.theme.borrow().selected().to_owned();
    let mode = tui.theme.borrow().mode();
    let document = tui.theme.borrow().document(&base).or_else(|_| tui.theme.borrow().document("opencode"));
    let Ok(document) = document else {
        tui.toasts.error("Could not read the current theme");
        return;
    };
    match ThemeDraft::from_base(name, &base, &document, mode) {
        Ok(draft) => {
            let state = EditorState::new(tui, draft, None, None);
            let _ = apply_preview(tui, &state);
            render_editor(tui, state);
        }
        Err(error) => tui.toasts.error(format!("Could not create theme: {error}")),
    }
}

/// Lists the user's custom themes so one can be edited (and from there duplicated, exported or deleted).
pub fn manage(tui: &Tui) {
    let dir = themes_dir(tui);
    let names = dir.as_deref().map(list_user_themes).unwrap_or_default();
    let weak = tui.weak();
    tui.dialogs.replace(
        move |cx| {
            let mut rows: Vec<SelectOption<RowAction>> = names
                .iter()
                .map(|name| {
                    SelectOption::new(name.clone(), RowAction::Token(usize::MAX))
                        .description("Custom theme · edit, duplicate, export or delete")
                })
                .collect();
            rows.push(SelectOption::new("Back to /themes", RowAction::Back));
            let select_weak = weak.clone();
            let mut props = SelectProps::new("Custom themes", rows);
            props.search_in_title = true;
            props.title_placeholder = Some("Search custom themes".to_owned());
            props.on_select = Some(Rc::new(move |option: &SelectOption<RowAction>| {
                let Some(tui) = select_weak.upgrade() else { return };
                match option.value {
                    RowAction::Back => super::theme_list::show(&tui, None),
                    _ => edit_existing(&tui, &option.title),
                }
            }));
            let cancel_weak = weak.clone();
            props.on_cancel = Some(Rc::new(move || {
                if let Some(tui) = cancel_weak.upgrade() {
                    super::theme_list::show(&tui, None);
                }
            }));
            let (view, _) = select::select(cx, props);
            view
        },
        None,
        DialogOptions::new(DialogSize::Medium),
    );
}

fn edit_existing(tui: &Tui, name: &str) {
    let Some(dir) = themes_dir(tui) else {
        tui.toasts.error("No configuration folder for themes");
        return;
    };
    let document = match read_user_theme(&dir, name) {
        Ok(document) => document,
        Err(error) => {
            tui.toasts.error(error);
            return;
        }
    };
    let preferred = tui.theme.borrow().mode();
    match ThemeDraft::from_existing(name, &document, preferred) {
        Ok(draft) => {
            let state = EditorState::new(tui, draft, Some(name.to_owned()), Some(document));
            let _ = apply_preview(tui, &state);
            render_editor(tui, state);
        }
        Err(error) => tui.toasts.error(format!("Invalid theme: {error}")),
    }
}

/// Imports a `.json` theme file into the user's themes directory and applies it.
pub fn import(tui: &Tui) {
    let weak = tui.weak();
    tui.dialogs.replace(
        move |cx| {
            let weak = weak.clone();
            let (view, _) = prompt(
                cx,
                PromptProps {
                    title: "Import theme".into(),
                    subtitle: Some("Path of the .json file to import".into()),
                    placeholder: Some("path/to/theme.json".into()),
                    on_confirm: Some(Rc::new(move |value: &str| {
                        let Some(tui) = weak.upgrade() else { return };
                        import_path(&tui, value.trim());
                    })),
                    ..PromptProps::default()
                },
            );
            view
        },
        None,
        DialogOptions::default(),
    );
}

fn import_path(tui: &Tui, source: &str) {
    let Some(dir) = themes_dir(tui) else {
        tui.toasts.error("No configuration folder for themes");
        return;
    };
    match import_theme(&dir, Path::new(source)) {
        Ok((slug, document)) => {
            tui.theme.borrow_mut().add_custom(&slug, document);
            tui.theme.borrow_mut().config_name(&slug);
            tui.theme_changed();
            let slug_for_save = slug.clone();
            update(tui, move |draft| set_path(draft, &["theme", "name"], Value::from(slug_for_save)));
            crate::app::discover_themes(tui, |_| {});
            tui.toasts.show(ToastOptions::new(Variant::Success, format!("Theme imported: {slug}")));
            super::theme_list::show(tui, None);
        }
        Err(error) => tui.toasts.error(format!("Could not import theme: {error}")),
    }
}

fn apply_preview(tui: &Tui, state: &Rc<EditorState>) -> Result<(), String> {
    let draft = state.draft.borrow().clone();
    let document = draft.validated()?;
    let slug = slug(&draft.name);
    {
        let mut theme = tui.theme.borrow_mut();
        theme.add_custom(&slug, document);
        theme.config_name(&slug);
    }
    *state.preview_name.borrow_mut() = slug;
    tui.theme_changed();
    Ok(())
}

fn restore_on_cancel(tui: &Tui, state: &Rc<EditorState>) {
    let preview = state.preview_name.borrow().clone();
    let original_slug = state.original_slug.borrow().clone();
    let original_doc = state.original_doc.borrow().clone();
    {
        let mut theme = tui.theme.borrow_mut();
        if original_slug.as_deref() == Some(preview.as_str()) {
            match original_doc {
                Some(document) => theme.add_custom(&preview, document),
                None => theme.remove_custom(&preview),
            }
        } else {
            theme.remove_custom(&preview);
        }
        theme.config_name(&state.initial_theme);
    }
    tui.theme_changed();
}

fn render_editor(tui: &Tui, state: Rc<EditorState>) {
    let weak = tui.weak();
    tui.dialogs.replace(
        move |cx| {
            let rows = editor_rows(&state);
            let mut props = SelectProps::new("Custom theme", rows);
            props.search_in_title = true;
            props.title_placeholder = Some("Search theme settings".to_owned());
            props.description = Some(format!(
                "{} · mode {} · {}",
                state.draft.borrow().name,
                if state.draft.borrow().mode == ThemeMode::Light { "light" } else { "dark" },
                state.draft.borrow().base
            ));
            let select_weak = weak.clone();
            let select_state = state.clone();
            props.on_select = Some(Rc::new(move |option: &SelectOption<RowAction>| {
                let Some(tui) = select_weak.upgrade() else { return };
                editor_select(&tui, &select_state, option.value.clone());
            }));
            let cancel_weak = weak.clone();
            let cancel_state = state.clone();
            props.on_cancel = Some(Rc::new(move || {
                if let Some(tui) = cancel_weak.upgrade() {
                    restore_on_cancel(&tui, &cancel_state);
                    tui.dialogs.clear();
                }
            }));
            // Always-visible clickable buttons in the footer: preview, export, duplicate, delete, save, cancel.
            let footer = View::new(&cx.app).row().justify(Justify::End).gap(1);
            let preview_run = {
                let (weak, state) = (weak.clone(), state.clone());
                Rc::new(move || {
                    if let Some(tui) = weak.upgrade() {
                        open_preview(&tui, &state);
                    }
                }) as Rc<dyn Fn()>
            };
            footer.add(&editor_button(cx, "Preview", false, preview_run));
            let export_run = {
                let (weak, state) = (weak.clone(), state.clone());
                Rc::new(move || {
                    if let Some(tui) = weak.upgrade() {
                        prompt_export(&tui, &state);
                    }
                }) as Rc<dyn Fn()>
            };
            footer.add(&editor_button(cx, "Export", false, export_run));
            let duplicate_run = {
                let (weak, state) = (weak.clone(), state.clone());
                Rc::new(move || {
                    if let Some(tui) = weak.upgrade() {
                        prompt_duplicate(&tui, &state);
                    }
                }) as Rc<dyn Fn()>
            };
            footer.add(&editor_button(cx, "Duplicate", false, duplicate_run));
            if state.original_slug.borrow().is_some() {
                let delete_run = {
                    let (weak, state) = (weak.clone(), state.clone());
                    Rc::new(move || {
                        if let Some(tui) = weak.upgrade() {
                            confirm_delete(&tui, &state);
                        }
                    }) as Rc<dyn Fn()>
                };
                footer.add(&editor_button(cx, "Delete", false, delete_run));
            }
            let save_run = {
                let (weak, state) = (weak.clone(), state.clone());
                Rc::new(move || {
                    if let Some(tui) = weak.upgrade() {
                        save_and_apply(&tui, &state);
                    }
                }) as Rc<dyn Fn()>
            };
            footer.add(&editor_button(cx, "Save", true, save_run));
            let cancel_run = {
                let (weak, state) = (weak.clone(), state.clone());
                Rc::new(move || {
                    if let Some(tui) = weak.upgrade() {
                        restore_on_cancel(&tui, &state);
                        tui.dialogs.clear();
                    }
                }) as Rc<dyn Fn()>
            };
            footer.add(&editor_button(cx, "Cancel", false, cancel_run));
            props.footer = Some(footer.as_any());
            let (view, _) = select::select(cx, props);
            view
        },
        None,
        DialogOptions::new(DialogSize::Large),
    );
}

fn editor_button(cx: &opencode_tui_ui::dialog::DialogCx, label: &str, primary: bool, run: Rc<dyn Fn()>) -> View {
    let theme = &cx.theme;
    let bg = if primary { theme.background.action.primary.focused } else { theme.background.raised.high };
    let view = View::new(&cx.app)
        .padding_x(1)
        .bg(bg)
        .border(BorderStyle::Rounded)
        .border_color(theme.border.base)
        .child(&Text::new(&cx.app, label).fg(theme.text.base).bold());
    view.mouse_pointer(MousePointer::POINTER).on_mouse(move |_, event| {
        if matches!(event.kind, MouseEventKind::Up(MouseButton::Left)) {
            run();
        }
    });
    view
}

fn editor_rows(state: &Rc<EditorState>) -> Vec<SelectOption<RowAction>> {
    let draft = state.draft.borrow();
    let mut rows = Vec::new();
    rows.push(
        SelectOption::new("Name", RowAction::Name)
            .category("General")
            .description("Theme name; saved as <slug>.json in the themes folder")
            .footer(format!("{}", draft.name)),
    );
    let mut base = SelectOption::new("Base theme", RowAction::Base)
        .category("General")
        .description("Theme to copy tokens and palette from")
        .footer(draft.base.clone());
    base.choice = Some(Choice { value: "change".to_owned(), open: true });
    rows.push(base);
    let mut mode = SelectOption::new("Mode", RowAction::Mode)
        .category("General")
        .description("Dark or light mode edited by the wizard")
        .footer(if draft.mode == ThemeMode::Light { "light" } else { "dark" }.to_owned());
    mode.choice = Some(Choice {
        value: if draft.mode == ThemeMode::Light { "light" } else { "dark" }.to_owned(),
        open: false,
    });
    rows.push(mode);
    for (index, category) in CATEGORIES.iter().enumerate() {
        let count = TOKENS.iter().filter(|token| token.category == *category).count();
        let mut row = SelectOption::new(*category, RowAction::Category(index))
            .category("Semantic tokens")
            .description(format!("Edit {count} color tokens in this category"));
        row.choice = Some(Choice { value: format!("{count} tokens"), open: true });
        rows.push(row);
    }
    rows.push(
        SelectOption::new("Live preview", RowAction::Preview)
            .category("Preview")
            .description("Chat, prompt, tabs, sidebar, toast and dialog with the current theme"),
    );
    rows.push(
        SelectOption::new("Save and apply", RowAction::Save)
            .category("Actions")
            .description("Validate with the theme decoder, save to the themes folder and apply"),
    );
    rows.push(
        SelectOption::new("Duplicate as…", RowAction::Duplicate)
            .category("Actions")
            .description("Save a copy under another name"),
    );
    rows.push(
        SelectOption::new("Export…", RowAction::Export)
            .category("Actions")
            .description("Write the theme as an OpenCode-compatible .json file"),
    );
    if state.original_slug.borrow().is_some() {
        rows.push(
            SelectOption::new("Delete theme", RowAction::Delete)
                .category("Actions")
                .description("Delete this file from the user's themes folder"),
        );
    }
    rows.push(
        SelectOption::new("Cancel", RowAction::Cancel)
            .category("Actions")
            .description("Discard changes and restore the previous theme"),
    );
    rows
}

fn editor_select(tui: &Tui, state: &Rc<EditorState>, action: RowAction) {
    match action {
        RowAction::Name => prompt_name(tui, state),
        RowAction::Base => pick_base(tui, state),
        RowAction::Mode => {
            let next = {
                let mut draft = state.draft.borrow_mut();
                let next = if draft.mode == ThemeMode::Light { ThemeMode::Dark } else { ThemeMode::Light };
                draft.set_mode(next);
                next
            };
            let _ = next;
            if let Err(error) = apply_preview(tui, state) {
                tui.toasts.error(error);
            }
            render_editor(tui, state.clone());
        }
        RowAction::Category(index) => open_token_list(tui, state, index),
        RowAction::Preview => open_preview(tui, state),
        RowAction::Save => save_and_apply(tui, state),
        RowAction::Duplicate => prompt_duplicate(tui, state),
        RowAction::Export => prompt_export(tui, state),
        RowAction::Delete => confirm_delete(tui, state),
        RowAction::Cancel => {
            restore_on_cancel(tui, state);
            tui.dialogs.clear();
        }
        _ => {}
    }
}

fn prompt_name(tui: &Tui, state: &Rc<EditorState>) {
    let current = state.draft.borrow().name.clone();
    let weak = tui.weak();
    let state = state.clone();
    tui.dialogs.replace(
        move |cx| {
            let confirm_weak = weak.clone();
            let confirm_state = state.clone();
            let cancel_weak = weak.clone();
            let cancel_state = state.clone();
            let (view, _) = prompt(
                cx,
                PromptProps {
                    title: "Theme name".into(),
                    placeholder: Some("Theme name".into()),
                    value: Some(current.clone()),
                    on_confirm: Some(Rc::new(move |value: &str| {
                        let Some(tui) = confirm_weak.upgrade() else { return };
                        let name = value.trim();
                        if name.is_empty() {
                            tui.toasts.error("The name cannot be empty");
                            return;
                        }
                        confirm_state.draft.borrow_mut().name = name.to_owned();
                        if let Err(error) = apply_preview(&tui, &confirm_state) {
                            tui.toasts.error(error);
                        }
                        render_editor(&tui, confirm_state.clone());
                    })),
                    on_cancel: Some(Rc::new(move || {
                        if let Some(tui) = cancel_weak.upgrade() {
                            render_editor(&tui, cancel_state.clone());
                        }
                    })),
                    ..PromptProps::default()
                },
            );
            view
        },
        None,
        DialogOptions::default(),
    );
}

fn pick_base(tui: &Tui, state: &Rc<EditorState>) {
    let preview = state.preview_name.borrow().clone();
    let mut names: Vec<String> =
        tui.theme.borrow().names().into_iter().filter(|name| *name != preview).collect();
    names.sort_by_key(|name| name.to_lowercase());
    let weak = tui.weak();
    let state = state.clone();
    tui.dialogs.replace(
        move |cx| {
            let rows: Vec<SelectOption<String>> =
                names.iter().map(|name| SelectOption::new(name.clone(), name.clone())).collect();
            let select_weak = weak.clone();
            let select_state = state.clone();
            let mut props = SelectProps::new("Base theme", rows);
            props.search_in_title = true;
            props.title_placeholder = Some("Choose base theme".to_owned());
            props.on_select = Some(Rc::new(move |option: &SelectOption<String>| {
                let Some(tui) = select_weak.upgrade() else { return };
                let base_name = option.value.clone();
                let document = match tui.theme.borrow().document(&base_name) {
                    Ok(document) => document,
                    Err(error) => {
                        tui.toasts.error(error);
                        return;
                    }
                };
                let draft = select_state.draft.borrow().clone();
                let mode = draft.mode;
                match ThemeDraft::from_base(&draft.name, &base_name, &document, mode) {
                    Ok(next) => {
                        *select_state.draft.borrow_mut() = next;
                        if let Err(error) = apply_preview(&tui, &select_state) {
                            tui.toasts.error(error);
                        }
                        render_editor(&tui, select_state.clone());
                    }
                    Err(error) => tui.toasts.error(format!("Invalid base theme: {error}")),
                }
            }));
            let cancel_weak = weak.clone();
            let cancel_state = state.clone();
            props.on_cancel = Some(Rc::new(move || {
                if let Some(tui) = cancel_weak.upgrade() {
                    render_editor(&tui, cancel_state.clone());
                }
            }));
            let (view, _) = select::select(cx, props);
            view
        },
        None,
        DialogOptions::new(DialogSize::Medium),
    );
}

fn open_token_list(tui: &Tui, state: &Rc<EditorState>, category_index: usize) {
    let Some(category) = CATEGORIES.get(category_index).copied() else { return };
    let draft = state.draft.borrow().clone();
    let rows: Vec<SelectOption<RowAction>> = TOKENS
        .iter()
        .enumerate()
        .filter(|(_, token)| token.category == category)
        .map(|(index, token)| {
            let mut row = SelectOption::new(token.label, RowAction::Token(index))
                .description(token.path)
                .footer(draft.token_value(token.path));
            row.choice = Some(Choice { value: draft.token_value(token.path), open: true });
            row
        })
        .collect();
    let weak = tui.weak();
    let state = state.clone();
    tui.dialogs.replace(
        move |cx| {
            let mut props = SelectProps::new(format!("Tokens · {category}"), rows.clone());
            props.search_in_title = true;
            props.title_placeholder = Some("Search token".to_owned());
            let select_weak = weak.clone();
            let select_state = state.clone();
            props.on_select = Some(Rc::new(move |option: &SelectOption<RowAction>| {
                let Some(tui) = select_weak.upgrade() else { return };
                if let RowAction::Token(index) = option.value {
                    open_color_picker(&tui, &select_state, index);
                }
            }));
            let cancel_weak = weak.clone();
            let cancel_state = state.clone();
            props.on_cancel = Some(Rc::new(move || {
                if let Some(tui) = cancel_weak.upgrade() {
                    render_editor(&tui, cancel_state.clone());
                }
            }));
            let (view, _) = select::select(cx, props);
            view
        },
        None,
        DialogOptions::new(DialogSize::Medium),
    );
}

fn open_color_picker(tui: &Tui, state: &Rc<EditorState>, token_index: usize) {
    let Some(token) = TOKENS.get(token_index) else { return };
    let current = state.draft.borrow().token_value(token.path);
    let mut rows = vec![SelectOption::new("✎ Enter hex…", RowAction::Hex)
        .description(format!("Any #rrggbb color (current: {current})"))
        .footer(current.clone())];
    rows.extend(PALETTE.iter().map(|(name, hex)| {
        let swatch = opencode_tui_ui::theme::from_hex(hex);
        let mut row = SelectOption::new(format!("■ {name}"), RowAction::Color(hex)).footer(*hex);
        row.title_spans = Some(vec![
            ("■ ".to_owned(), Some(swatch)),
            ((*name).to_owned(), None),
            (format!("  {hex}"), Some(swatch)),
        ]);
        row
    }));
    let weak = tui.weak();
    let state = state.clone();
    tui.dialogs.replace(
        move |cx| {
            let mut props = SelectProps::new(format!("Color · {}", token.label), rows.clone());
            props.search_in_title = true;
            props.title_placeholder = Some("Search color or hex".to_owned());
            let select_weak = weak.clone();
            let select_state = state.clone();
            let token = *token;
            props.on_select = Some(Rc::new(move |option: &SelectOption<RowAction>| {
                let Some(tui) = select_weak.upgrade() else { return };
                match option.value {
                    RowAction::Hex => prompt_hex(&tui, &select_state, token),
                    RowAction::Color(hex) => {
                        set_token_and_preview(&tui, &select_state, token, hex);
                    }
                    _ => {}
                }
            }));
            let cancel_weak = weak.clone();
            let cancel_state = state.clone();
            props.on_cancel = Some(Rc::new(move || {
                if let Some(tui) = cancel_weak.upgrade() {
                    render_editor(&tui, cancel_state.clone());
                }
            }));
            let (view, _) = select::select(cx, props);
            view
        },
        None,
        DialogOptions::new(DialogSize::Medium),
    );
}

fn prompt_hex(tui: &Tui, state: &Rc<EditorState>, token: TokenDef) {
    let current = state.draft.borrow().token_value(token.path);
    let weak = tui.weak();
    let state = state.clone();
    tui.dialogs.replace(
        move |cx| {
            let confirm_weak = weak.clone();
            let confirm_state = state.clone();
            let cancel_weak = weak.clone();
            let cancel_state = state.clone();
            let (view, _) = prompt(
                cx,
                PromptProps {
                    title: format!("Color hex · {}", token.label),
                    subtitle: Some("Format #rrggbb, #rgb or #rrggbbaa".into()),
                    placeholder: Some("#rrggbb".into()),
                    value: Some(current.clone()),
                    on_confirm: Some(Rc::new(move |value: &str| {
                        let Some(tui) = confirm_weak.upgrade() else { return };
                        set_token_and_preview(&tui, &confirm_state, token, value);
                    })),
                    on_cancel: Some(Rc::new(move || {
                        if let Some(tui) = cancel_weak.upgrade() {
                            let index = TOKENS.iter().position(|item| *item == token).unwrap_or(0);
                            open_color_picker(&tui, &cancel_state, index);
                        }
                    })),
                    ..PromptProps::default()
                },
            );
            view
        },
        None,
        DialogOptions::default(),
    );
}

fn set_token_and_preview(tui: &Tui, state: &Rc<EditorState>, token: TokenDef, hex: &str) {
    if let Err(error) = state.draft.borrow_mut().set_token(token.path, hex) {
        tui.toasts.error(error);
        return;
    }
    if let Err(error) = apply_preview(tui, state) {
        tui.toasts.error(format!("Invalid theme: {error}"));
    }
    render_editor(tui, state.clone());
}

fn prompt_duplicate(tui: &Tui, state: &Rc<EditorState>) {
    let current = format!("{}-copy", state.draft.borrow().name);
    let weak = tui.weak();
    let state = state.clone();
    tui.dialogs.replace(
        move |cx| {
            let confirm_weak = weak.clone();
            let confirm_state = state.clone();
            let cancel_weak = weak.clone();
            let cancel_state = state.clone();
            let (view, _) = prompt(
                cx,
                PromptProps {
                    title: "Duplicate theme".into(),
                    subtitle: Some("Copy name".into()),
                    placeholder: Some("Copy name".into()),
                    value: Some(current.clone()),
                    on_confirm: Some(Rc::new(move |value: &str| {
                        let Some(tui) = confirm_weak.upgrade() else { return };
                        duplicate_theme(&tui, &confirm_state, value.trim());
                    })),
                    on_cancel: Some(Rc::new(move || {
                        if let Some(tui) = cancel_weak.upgrade() {
                            render_editor(&tui, cancel_state.clone());
                        }
                    })),
                    ..PromptProps::default()
                },
            );
            view
        },
        None,
        DialogOptions::default(),
    );
}

fn duplicate_theme(tui: &Tui, state: &Rc<EditorState>, new_name: &str) {
    let Some(dir) = themes_dir(tui) else {
        tui.toasts.error("No configuration folder for themes");
        return;
    };
    let name = if new_name.is_empty() { "my-theme-copy" } else { new_name };
    let mut draft = state.draft.borrow().clone();
    draft.name = name.to_owned();
    let document = match draft.validated() {
        Ok(document) => document,
        Err(error) => {
            tui.toasts.error(format!("Invalid theme: {error}"));
            return;
        }
    };
    let slug = slug(name);
    if let Err(error) = save_user_document(&dir, &slug, &document) {
        tui.toasts.error(format!("Could not save copy: {error}"));
        return;
    }
    let previous_preview = state.preview_name.borrow().clone();
    let previous_original = state.original_slug.borrow().clone();
    {
        let mut theme = tui.theme.borrow_mut();
        if previous_preview != slug && previous_original.as_deref() != Some(previous_preview.as_str()) {
            theme.remove_custom(&previous_preview);
        }
        theme.add_custom(&slug, document.clone());
        theme.config_name(&slug);
    }
    tui.theme_changed();
    let slug_for_save = slug.clone();
    update(tui, move |draft| set_path(draft, &["theme", "name"], Value::from(slug_for_save)));
    crate::app::discover_themes(tui, |_| {});
    tui.toasts.show(ToastOptions::new(Variant::Success, format!("Theme duplicated: {slug}")));
    let next = EditorState::new(tui, draft, Some(slug.clone()), Some(document));
    *next.preview_name.borrow_mut() = slug;
    render_editor(tui, next);
}

fn prompt_export(tui: &Tui, state: &Rc<EditorState>) {
    let slug = slug(&state.draft.borrow().name);
    let default = std::env::current_dir()
        .map(|dir| dir.join(format!("{slug}.json")).display().to_string())
        .unwrap_or_else(|_| format!("{slug}.json"));
    let weak = tui.weak();
    let state = state.clone();
    tui.dialogs.replace(
        move |cx| {
            let confirm_weak = weak.clone();
            let confirm_state = state.clone();
            let cancel_weak = weak.clone();
            let cancel_state = state.clone();
            let (view, _) = prompt(
                cx,
                PromptProps {
                    title: "Export theme".into(),
                    subtitle: Some("File to write the .json to".into()),
                    placeholder: Some("path/theme.json".into()),
                    value: Some(default.clone()),
                    on_confirm: Some(Rc::new(move |value: &str| {
                        let Some(tui) = confirm_weak.upgrade() else { return };
                        let path = PathBuf::from(value.trim());
                        if value.trim().is_empty() {
                            tui.toasts.error("Enter a file path");
                            return;
                        }
                        match export_theme(&path, &confirm_state.draft.borrow()) {
                            Ok(()) => {
                                tui.toasts.show(ToastOptions::new(
                                    Variant::Success,
                                    format!("Theme exported to {}", path.display()),
                                ));
                                render_editor(&tui, confirm_state.clone());
                            }
                            Err(error) => tui.toasts.error(format!("Could not export: {error}")),
                        }
                    })),
                    on_cancel: Some(Rc::new(move || {
                        if let Some(tui) = cancel_weak.upgrade() {
                            render_editor(&tui, cancel_state.clone());
                        }
                    })),
                    ..PromptProps::default()
                },
            );
            view
        },
        None,
        DialogOptions::default(),
    );
}

fn confirm_delete(tui: &Tui, state: &Rc<EditorState>) {
    let Some(slug) = state.original_slug.borrow().clone() else { return };
    let weak = tui.weak();
    let state = state.clone();
    tui.dialogs.replace(
        move |cx| {
            let confirm_weak = weak.clone();
            let confirm_state = state.clone();
            let cancel_weak = weak.clone();
            let cancel_state = state.clone();
            let confirm_slug = slug.clone();
            let view = confirm(
                cx,
                ConfirmProps {
                    title: "Delete custom theme".into(),
                    message: format!("Delete custom theme \"{slug}\"? This action cannot be undone."),
                    confirm_label: Some("delete".into()),
                    cancel_label: Some("cancel".into()),
                    cancel_first: true,
                    on_confirm: Some(Rc::new(move || {
                        let Some(tui) = confirm_weak.upgrade() else { return };
                        delete_current(&tui, &confirm_state, &confirm_slug);
                    })),
                    on_cancel: Some(Rc::new(move || {
                        if let Some(tui) = cancel_weak.upgrade() {
                            render_editor(&tui, cancel_state.clone());
                        }
                    })),
                    ..Default::default()
                },
            );
            view
        },
        None,
        DialogOptions::default(),
    );
}

fn delete_current(tui: &Tui, state: &Rc<EditorState>, slug: &str) {
    let Some(dir) = themes_dir(tui) else {
        tui.toasts.error("No configuration folder for themes");
        return;
    };
    if let Err(error) = delete_user_theme(&dir, slug) {
        tui.toasts.error(error);
        return;
    }
    let preview = state.preview_name.borrow().clone();
    let restore = if state.initial_theme == slug { "opencode".to_owned() } else { state.initial_theme.clone() };
    {
        let mut theme = tui.theme.borrow_mut();
        if preview != slug {
            theme.remove_custom(&preview);
        }
        theme.remove_custom(slug);
        theme.config_name(&restore);
    }
    tui.theme_changed();
    let initial = restore.clone();
    update(tui, move |draft| set_path(draft, &["theme", "name"], Value::from(initial)));
    crate::app::discover_themes(tui, |_| {});
    tui.toasts.show(ToastOptions::new(Variant::Success, format!("Theme deleted: {slug}")));
    tui.dialogs.clear();
}

fn save_and_apply(tui: &Tui, state: &Rc<EditorState>) {
    let Some(dir) = themes_dir(tui) else {
        tui.toasts.error("No configuration folder for themes");
        return;
    };
    let draft = state.draft.borrow().clone();
    let document = match draft.validated() {
        Ok(document) => document,
        Err(error) => {
            tui.toasts.error(format!("Invalid theme: {error}"));
            return;
        }
    };
    let slug = slug(&draft.name);
    if let Err(error) = save_user_document(&dir, &slug, &document) {
        tui.toasts.error(format!("Could not save theme: {error}"));
        return;
    }
    let old = state.original_slug.borrow().clone();
    if let Some(old) = old.as_deref().filter(|old| *old != slug) {
        let _ = delete_user_theme(&dir, old);
        tui.theme.borrow_mut().remove_custom(old);
    }
    let previous_preview = state.preview_name.borrow().clone();
    {
        let mut theme = tui.theme.borrow_mut();
        if previous_preview != slug && old.as_deref() != Some(previous_preview.as_str()) {
            theme.remove_custom(&previous_preview);
        }
        theme.add_custom(&slug, document.clone());
        theme.config_name(&slug);
    }
    tui.theme_changed();
    let slug_for_save = slug.clone();
    update(tui, move |draft| set_path(draft, &["theme", "name"], Value::from(slug_for_save)));
    crate::app::discover_themes(tui, |_| {});
    *state.preview_name.borrow_mut() = slug.clone();
    *state.original_slug.borrow_mut() = Some(slug.clone());
    *state.original_doc.borrow_mut() = Some(document);
    tui.toasts.show(ToastOptions::new(Variant::Success, format!("Theme saved and applied: {slug}")));
    tui.dialogs.clear();
}

fn open_preview(tui: &Tui, state: &Rc<EditorState>) {
    let weak = tui.weak();
    let state = state.clone();
    tui.dialogs.replace(
        move |cx| {
            let theme = &cx.theme;
            let app = &cx.app;
            let body = View::new(app).gap(1);
            // Compact one-line previews so every sample stays visible without scrolling (flex would otherwise
            // shrink the text lines inside bordered boxes to zero height).
            let line = |title: &'static str, text: &str, bg, fg| -> View {
                View::new(app)
                    .row()
                    .gap(1)
                    .padding_x(1)
                    .bg(bg)
                    .child(&Text::new(app, format!("{title}:")).fg(theme.text.muted).shrink(0.0))
                    .child(&Text::new(app, text.to_owned()).fg(fg))
            };
            let chat = View::new(app).padding_x(1).bg(theme.background.base);
            chat.add(&Text::new(app, "Chat: Assistant: this is how the reply looks").fg(theme.text.base));
            body.add(&chat);
            let code = View::new(app).padding_x(1).bg(theme.background.raised.base);
            code.add(&Text::new(app, "fn main() { println!(\"hello\"); }").fg(theme.syntax.keyword));
            body.add(&code);
            body.add(&line(
                "Prompt",
                "Type a message…",
                theme.background.formfield.base,
                theme.text.action.primary.base,
            ));
            let tabs = View::new(app).row().gap(1);
            tabs.add(&Text::new(app, "Tabs:").fg(theme.text.muted).shrink(0.0));
            tabs.add(
                &View::new(app)
                    .padding_x(1)
                    .bg(theme.background.action.primary.focused)
                    .child(&Text::new(app, "active session").fg(theme.text.action.primary.focused)),
            );
            tabs.add(
                &View::new(app)
                    .padding_x(1)
                    .bg(theme.background.raised.base)
                    .child(&Text::new(app, "another session").fg(theme.text.muted)),
            );
            body.add(&tabs);
            body.add(&line(
                "Sidebar",
                "files · context",
                theme.background.raised.high,
                theme.text.base,
            ));
            body.add(&line(
                "Toast",
                "Session finished",
                theme.background.raised.high,
                theme.text.feedback.info.base,
            ));
            body.add(&line(
                "Dialog",
                "Confirm · Cancel",
                theme.background.raised.base,
                theme.text.base,
            ));
            // Clickable buttons: back to the editor, save and apply, or cancel the preview.
            let button = |label: &str, bg: Color, run: Rc<dyn Fn()>| -> View {
                let view = View::new(app)
                    .padding_x(1)
                    .bg(bg)
                    .border(BorderStyle::Rounded)
                    .border_color(theme.border.base)
                    .child(&Text::new(app, label).fg(theme.text.base).bold());
                view.mouse_pointer(MousePointer::POINTER).on_mouse(move |_, event| {
                    if matches!(event.kind, MouseEventKind::Up(MouseButton::Left)) {
                        run();
                    }
                });
                view
            };
            let back_run = {
                let (weak, state) = (weak.clone(), state.clone());
                Rc::new(move || {
                    if let Some(tui) = weak.upgrade() {
                        render_editor(&tui, state.clone());
                    }
                }) as Rc<dyn Fn()>
            };
            let save_run = {
                let (weak, state) = (weak.clone(), state.clone());
                Rc::new(move || {
                    if let Some(tui) = weak.upgrade() {
                        save_and_apply(&tui, &state);
                    }
                }) as Rc<dyn Fn()>
            };
            let cancel_run = {
                let (weak, state) = (weak.clone(), state.clone());
                Rc::new(move || {
                    if let Some(tui) = weak.upgrade() {
                        restore_on_cancel(&tui, &state);
                        tui.dialogs.clear();
                    }
                }) as Rc<dyn Fn()>
            };
            let buttons = View::new(app).row().gap(1);
            buttons.add(&button("← Back to editor", theme.background.raised.high, back_run));
            buttons.add(&button(
                "Save and apply",
                theme.background.action.primary.focused,
                save_run,
            ));
            buttons.add(&button("Cancel", theme.background.raised.base, cancel_run));
            body.add(&buttons);
            let head = header(cx, HeaderProps::new("Theme preview"));
            let view = opencode_tui_ui::dialog::layout_view(cx, &head, &body, None, DIALOG_INSET, 1);
            let (escape_weak, escape_state) = (weak.clone(), state.clone());
            cx.layer(KeymapLayer::<FocusId> {
                priority: 1,
                commands: vec![TuiCommand::inline(
                    "escape",
                    move |_, _| {
                        if let Some(tui) = escape_weak.upgrade() {
                            render_editor(&tui, escape_state.clone());
                        }
                    },
                )
                .title("Back to editor")
                .group("Dialog")],
                ..KeymapLayer::default()
            });
            view
        },
        None,
        DialogOptions::new(DialogSize::Large),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_doc() -> Value {
        let state = opencode_tui_ui::theme::ThemeState::new(opencode_tui_ui::theme::ThemeStateOptions {
            name: None,
            mode: None,
            terminal: None,
            fallback: ThemeMode::Dark,
            palette: None,
        });
        state.document("opencode").unwrap()
    }

    #[test]
    fn a_new_theme_is_valid_and_saves_under_its_slug() {
        let root = opencode_util::temp::tempdir().unwrap();
        let mut draft =
            ThemeDraft::from_base("Mi Tema Personalizado", "opencode", &base_doc(), ThemeMode::Dark).unwrap();
        draft.set_token("background.base", "#102030").unwrap();
        let doc = draft.validated().unwrap();
        assert!(doc.get("dark").is_some());
        assert!(doc.get("light").is_none(), "a new theme keeps only the chosen mode");
        let dir = root.path().join("themes");
        let path = save_user_theme(&dir, &draft).unwrap();
        assert_eq!(path, dir.join("mi-tema-personalizado.json"));
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["dark"]["background"]["base"], "#102030");
        assert!(theme::normalize_theme(&saved).is_ok());
        let loaded = ThemeDraft::from_existing("mi-tema-personalizado", &saved, ThemeMode::Dark).unwrap();
        assert_eq!(loaded.token_value("background.base"), "#102030");
    }

    #[test]
    fn token_edits_override_only_the_edited_mode_and_validate() {
        let mut draft = ThemeDraft::from_base("Editable", "opencode", &base_doc(), ThemeMode::Dark).unwrap();
        draft.set_token("background.base", "#102030").unwrap();
        draft.set_token("syntax.keyword", "#ABCDEF").unwrap();
        assert_eq!(draft.token_value("background.base"), "#102030");
        assert_eq!(draft.token_value("syntax.keyword"), "#abcdef");
        let doc = draft.validated().unwrap();
        assert_eq!(doc["dark"]["background"]["base"], "#102030");
        assert_eq!(doc["dark"]["syntax"]["keyword"], "#abcdef");
        assert!(draft.set_token("background.base", "nope").is_err());
        assert!(draft.set_token("background.base", "#12345").is_err());
    }

    #[test]
    fn light_mode_is_supported_and_switching_mode_keeps_a_valid_document() {
        let mut draft = ThemeDraft::from_base("Claro", "opencode", &base_doc(), ThemeMode::Light).unwrap();
        assert!(draft.document.get("light").is_some());
        assert!(draft.document.get("dark").is_none());
        draft.set_token("text.base", "#111111").unwrap();
        draft.set_mode(ThemeMode::Dark);
        assert!(draft.document.get("dark").is_some());
        assert!(draft.document.get("light").is_none(), "a new theme moves its single mode");
        assert!(draft.validated().is_ok());
    }

    #[test]
    fn existing_user_themes_can_be_listed_read_edited_and_deleted_but_not_outside() {
        let root = opencode_util::temp::tempdir().unwrap();
        let dir = root.path().join("themes");
        let draft = ThemeDraft::from_base("Mine", "opencode", &base_doc(), ThemeMode::Dark).unwrap();
        save_user_theme(&dir, &draft).unwrap();
        std::fs::write(root.path().join("outside.json"), "{}").unwrap();
        assert_eq!(list_user_themes(&dir), ["mine"]);
        let loaded = read_user_theme(&dir, "mine").unwrap();
        let edited = ThemeDraft::from_existing("mine", &loaded, ThemeMode::Dark).unwrap();
        assert_eq!(edited.token_value("background.base"), draft.token_value("background.base"));
        assert!(edited.validated().is_ok());
        assert!(delete_user_theme(&dir, "../outside").is_err());
        assert!(read_user_theme(&dir, "../outside").is_err());
        assert!(root.path().join("outside.json").is_file());
        assert!(delete_user_theme(&dir, "missing").is_err());
        delete_user_theme(&dir, "mine").unwrap();
        assert!(!dir.join("mine.json").exists());
        assert!(list_user_themes(&dir).is_empty());
    }

    #[test]
    fn export_and_import_round_trip_a_theme_file() {
        let root = opencode_util::temp::tempdir().unwrap();
        let dir = root.path().join("themes");
        let mut draft = ThemeDraft::from_base("Viajero", "opencode", &base_doc(), ThemeMode::Dark).unwrap();
        draft.set_token("text.base", "#eeeeee").unwrap();
        let exported = root.path().join("export/viajero.json");
        export_theme(&exported, &draft).unwrap();
        let (slug, document) = import_theme(&dir, &exported).unwrap();
        assert_eq!(slug, "viajero");
        assert_eq!(document["dark"]["text"]["base"], "#eeeeee");
        assert_eq!(read_user_theme(&dir, &slug).unwrap()["dark"]["text"]["base"], "#eeeeee");
        assert!(list_user_themes(&dir).contains(&slug));
    }

    #[test]
    fn invalid_documents_are_rejected_by_the_theme_decoder() {
        let bad = serde_json::json!({ "base": {}, "dark": { "hue": {} } });
        assert!(theme::normalize_theme(&bad).is_err());
        let draft = ThemeDraft { name: "roto".into(), base: "opencode".into(), mode: ThemeMode::Dark, document: bad, exclusive: true };
        assert!(draft.validated().is_err());
    }
}
