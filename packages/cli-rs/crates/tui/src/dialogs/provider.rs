//! Provider management: connected providers and integrations, account actions, and custom OpenAI-compatible providers.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use opencode_api::generated::{
    ConnectionCredentialInfo, ConnectionInfo, CredentialID, IntegrationID, IntegrationInfo, ProviderInfo,
    ProviderInfoActivation,
};
use opencode_api::transport::http_client;
use opencode_local::jsonc::{self, Segment};
use opencode_store::Catalog;
use opencode_tui_ui::dialog::{DIALOG_INSET, DIALOG_LIST_INSET, DialogCx, HeaderProps, header, layout_view};
use opencode_tui_ui::keymap::Slash;
use opencode_tui_ui::motion::Spinner;
use opencode_tui_ui::prompt::{Prompt, PromptProps, prompt};

use crate::local::Local;
use crate::prelude::*;

const PACKAGE: &str = "@opencode/ai/providers/openai-compatible";
const RETRIES: u32 = 6;
const RETRY_DELAY: Duration = Duration::from_millis(120);

pub fn install(tui: &Rc<Tui>) {
    let local = tui.local.clone();
    let command = TuiCommand::new("provider.manage", bind!(local, |local, _, _| show(&local)))
        .bind(Bind::Off)
        .title("Manage providers")
        .group("Integration")
        .palette()
        .slash(Slash::new("providers").aliases(["provider"]));
    tui.keymap.install(
        "providers",
        [KeymapLayer::global(vec![command]), KeymapLayer::global(Vec::new()).bindings(["provider.manage"])],
    );
}

pub fn show(local: &Rc<Local>) {
    open_hub(local, None);
}

fn open_hub(local: &Rc<Local>, focus: Option<HubRow>) {
    local.load_integrations();
    local.dialogs.replace(
        bind!(local, |local, cx| build_hub(cx, &local, focus.clone()), else View::new(&cx.app)),
        None,
        DialogOptions::new(DialogSize::Large).key("provider.manage"),
    );
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HubRow {
    Add,
    AddCustom,
    Provider(String),
    Integration(String),
}

fn build_hub(cx: &Rc<DialogCx>, local: &Rc<Local>, focus: Option<HubRow>) -> View {
    let theme = cx.theme.clone();
    let options: select::Options<HubRow> = {
        let render_theme = theme.clone();
        Rc::new(bind!(local, |local, _| hub_options(&local, &render_theme)))
    };
    let mut props = SelectProps::dynamic("Providers", options.clone());
    props.description = Some("Manage connected providers, accounts, and custom endpoints".into());
    props.placeholder = Some("Search providers".into());
    props.preserve_selection = true;
    props.focus_target = focus;
    props.on_select =
        Some(Rc::new(bind!(local, |local, option: &SelectOption<HubRow>| choose_row(&local, &option.value))));
    props.empty_view = Some(Rc::new({
        let app = cx.app.clone();
        let muted = theme.text.muted;
        move || {
            View::new(&app)
                .padding_x(DIALOG_LIST_INSET)
                .child(&Text::new(&app, "No providers configured").fg(muted))
                .as_any()
        }
    }));
    props.no_match_view = Some(Rc::new({
        let app = cx.app.clone();
        let muted = theme.text.muted;
        move || {
            View::new(&app)
                .padding_x(DIALOG_LIST_INSET)
                .child(&Text::new(&app, "No providers found").fg(muted))
                .as_any()
        }
    }));
    let (view, handle) = select::select(cx, props);
    cx.on_close(local.subscribe({
        let theme = theme.clone();
        let weak = Rc::downgrade(local);
        move || {
            let Some(local) = weak.upgrade() else { return };
            handle.set_options(hub_options(&local, &theme));
        }
    }));
    view
}

fn choose_row(local: &Rc<Local>, row: &HubRow) {
    match row {
        HubRow::Add => {
            crate::dialogs::integration::show(local, Some(crate::dialogs::integration::show_models()));
        }
        HubRow::AddCustom => wizard_add(local),
        HubRow::Provider(id) => open_detail(local, DetailTarget::Provider(id.clone())),
        HubRow::Integration(id) => open_detail(local, DetailTarget::Integration(id.clone())),
    }
}

fn hub_options(local: &Local, theme: &opencode_tui_ui::theme::Theme) -> Vec<SelectOption<HubRow>> {
    let custom_entries = load_custom_entries(local);
    let providers = local.providers(<[_]>::to_vec);
    let integrations = local.integrations().map(|list| list.to_vec()).unwrap_or_default();

    let model_counts = local.models(|models| {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for model in models {
            if matches!(model.status, opencode_api::generated::ModelInfoStatus::Deprecated) {
                continue;
            }
            *counts.entry(model.provider_id.0.clone()).or_default() += 1;
        }
        counts
    });
    let current_provider = local.current().map(|model| model.provider_id);
    let recent_providers: HashSet<String> = local.recent().into_iter().map(|model| model.provider_id).collect();

    let mut connected: Vec<SelectOption<HubRow>> = Vec::new();
    let mut custom_rows: Vec<SelectOption<HubRow>> = Vec::new();
    let mut configured: Vec<SelectOption<HubRow>> = Vec::new();
    let mut represented_integrations: HashSet<String> = HashSet::new();
    let mut represented_providers: HashSet<String> = HashSet::new();

    let integration_of = |provider: &ProviderInfo| -> Option<IntegrationInfo> {
        provider
            .integration_id
            .as_ref()
            .and_then(|id| integrations.iter().find(|integration| integration.id == *id))
            .or_else(|| integrations.iter().find(|integration| integration.id.0 == provider.id.0))
            .cloned()
    };

    for entry in &custom_entries {
        represented_providers.insert(entry.id.clone());
        let provider = providers.iter().find(|provider| provider.id.0 == entry.id).cloned();
        let integration = provider
            .as_ref()
            .and_then(integration_of)
            .or_else(|| integrations.iter().find(|integration| integration.id.0 == entry.id).cloned());
        if let Some(integration) = &integration {
            represented_integrations.insert(integration.id.0.clone());
        }
        let count = model_counts.get(&entry.id).copied().filter(|count| *count > 0).unwrap_or(entry.models.len());
        let (status, warning, active) = connection_status(integration.as_ref(), Some(entry), provider.is_some());
        let indicator = indicator(current_provider.as_deref(), &recent_providers, Some(&entry.id), &[entry.id.clone()]);
        let mut footer = Vec::new();
        if !status.is_empty() {
            footer.push(status);
        }
        footer.push(model_count(count));
        if let Some(indicator) = indicator {
            footer.push(indicator.to_owned());
        }
        footer.push("Custom".to_owned());
        let mut option = SelectOption::new(entry.name.clone(), HubRow::Provider(entry.id.clone()))
            .category("Custom providers")
            .description(format!("{} · {}", entry.id, entry.base_url))
            .search_text(format!("{} {} {} custom preset provider", entry.id, entry.name, entry.base_url))
            .footer(footer.join(" · "));
        if warning {
            option.footer_color = Some(theme.text.feedback.warning.base);
        }
        if active {
            let success = theme.text.feedback.success.base;
            option.gutter =
                Some(Rc::new(move |app: &App, _| Text::new(app, "✓").fg(success).as_any()) as select::Gutter);
        }
        custom_rows.push(option);
    }

    for provider in &providers {
        if represented_providers.contains(&provider.id.0) {
            continue;
        }
        let integration = integration_of(provider);
        if let Some(integration) = &integration {
            represented_integrations.insert(integration.id.0.clone());
        }
        represented_providers.insert(provider.id.0.clone());
        let connected_row = integration.as_ref().is_some_and(|integration| !integration.connections.is_empty());
        let (status, warning, active) = connection_status(integration.as_ref(), None, true);
        let count = model_counts.get(&provider.id.0).copied().unwrap_or(0);
        let indicator =
            indicator(current_provider.as_deref(), &recent_providers, Some(&provider.id.0), &[provider.id.0.clone()]);
        let mut footer = Vec::new();
        if !status.is_empty() {
            footer.push(status);
        }
        footer.push(model_count(count));
        if let Some(indicator) = indicator {
            footer.push(indicator.to_owned());
        }
        let description = if integration.is_some() {
            format!("{} · Integration", provider.id.0)
        } else {
            format!("{} · Built-in", provider.id.0)
        };
        let mut option = SelectOption::new(provider.name.clone(), HubRow::Provider(provider.id.0.clone()))
            .category(if connected_row { "Connected" } else { "Configured" })
            .description(description)
            .search_text(format!("{} {} provider", provider.id.0, provider.name))
            .footer(footer.join(" · "));
        if warning {
            option.footer_color = Some(theme.text.feedback.warning.base);
        }
        if active && (connected_row || provider.activation != ProviderInfoActivation::Disabled) {
            let success = theme.text.feedback.success.base;
            option.gutter =
                Some(Rc::new(move |app: &App, _| Text::new(app, "✓").fg(success).as_any()) as select::Gutter);
        }
        if connected_row {
            connected.push(option);
        } else {
            configured.push(option);
        }
    }

    for integration in &integrations {
        if represented_integrations.contains(&integration.id.0) || integration.connections.is_empty() {
            continue;
        }
        let provider_ids: Vec<String> = providers
            .iter()
            .filter(|provider| {
                provider.integration_id.as_ref().is_some_and(|id| id.0 == integration.id.0)
                    || provider.id.0 == integration.id.0
            })
            .map(|provider| provider.id.0.clone())
            .collect();
        let count = provider_ids.iter().map(|id| model_counts.get(id).copied().unwrap_or(0)).sum::<usize>();
        let count = if count > 0 {
            count
        } else {
            local.models(|models| {
                models
                    .iter()
                    .filter(|model| model.provider_id.0 == integration.id.0)
                    .filter(|model| !matches!(model.status, opencode_api::generated::ModelInfoStatus::Deprecated))
                    .count()
            })
        };
        let (status, warning, active) = connection_status(Some(integration), None, !provider_ids.is_empty());
        let indicator = indicator(
            current_provider.as_deref(),
            &recent_providers,
            provider_ids.first().map(String::as_str),
            &provider_ids,
        );
        let mut footer = Vec::new();
        if !status.is_empty() {
            footer.push(status);
        }
        footer.push(model_count(count));
        if let Some(indicator) = indicator {
            footer.push(indicator.to_owned());
        }
        let mut option = SelectOption::new(integration.name.clone(), HubRow::Integration(integration.id.0.clone()))
            .category("Connected")
            .description(format!("{} · Integration", integration.id.0))
            .search_text(format!("{} {} integration account", integration.id.0, integration.name))
            .footer(footer.join(" · "));
        if warning {
            option.footer_color = Some(theme.text.feedback.warning.base);
        }
        if active {
            let success = theme.text.feedback.success.base;
            option.gutter =
                Some(Rc::new(move |app: &App, _| Text::new(app, "✓").fg(success).as_any()) as select::Gutter);
        }
        connected.push(option);
    }

    connected.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    custom_rows.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    configured.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));

    let add = SelectOption::new("Add provider…", HubRow::Add)
        .category("Actions")
        .description("Connect an OAuth or API-key integration")
        .search_text("add provider connect integration oauth api key login");
    let add_custom = SelectOption::new("Add custom provider…", HubRow::AddCustom)
        .category("Actions")
        .description("OpenAI-compatible, OpenRouter, Ollama, and local servers")
        .search_text("add custom provider openai compatible openrouter ollama lm studio vllm litellm endpoint");

    connected.into_iter().chain(custom_rows).chain(configured).chain([add, add_custom]).collect()
}

fn model_count(count: usize) -> String {
    if count == 1 { "1 model".to_owned() } else { format!("{count} models") }
}

fn indicator(
    current: Option<&str>,
    recent: &HashSet<String>,
    primary: Option<&str>,
    ids: &[String],
) -> Option<&'static str> {
    if primary.is_some_and(|id| Some(id) == current) || ids.iter().any(|id| Some(id.as_str()) == current) {
        return Some("current");
    }
    if ids.iter().any(|id| recent.contains(id)) {
        return Some("recent");
    }
    None
}

fn connection_status(
    integration: Option<&IntegrationInfo>,
    custom: Option<&CustomEntry>,
    has_provider: bool,
) -> (String, bool, bool) {
    if let Some(integration) = integration {
        let credentials: Vec<&ConnectionCredentialInfo> = integration
            .connections
            .iter()
            .filter_map(|connection| match connection {
                ConnectionInfo::Credential(credential) => Some(credential),
                _ => None,
            })
            .collect();
        let signed_out = credentials.iter().any(|credential| credential.status.is_some())
            || integration.experimental.as_ref().is_some_and(|item| item.status.is_some())
            || integration.connections.iter().any(|connection| match connection {
                ConnectionInfo::Env(env) => env.status.is_some(),
                ConnectionInfo::Unknown(value) => value.get("status").is_some_and(|status| !status.is_null()),
                _ => false,
            });
        if signed_out {
            return ("Sign in required".into(), true, false);
        }
        if let Some(first) = credentials.first() {
            let mut label = first.label.clone();
            if credentials.len() > 1 {
                label.push_str(&format!(" +{}", credentials.len() - 1));
            }
            return (label, false, true);
        }
        if let Some(ConnectionInfo::Env(env)) = integration.connections.first() {
            return (format!("${}", env.name), false, true);
        }
    }
    if let Some(custom) = custom {
        if custom.has_api_key {
            return ("API key in config".into(), false, true);
        }
        return ("No API key".into(), false, false);
    }
    if integration.is_some() {
        return ("Not connected".into(), false, false);
    }
    if has_provider {
        return ("Configured".into(), false, true);
    }
    (String::new(), false, false)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigMap {
    Providers,
    Legacy,
}

impl ConfigMap {
    fn key(self) -> &'static str {
        match self {
            Self::Providers => "providers",
            Self::Legacy => "provider",
        }
    }
}

#[derive(Clone, Debug)]
struct CustomEntry {
    id: String,
    map: ConfigMap,
    name: String,
    base_url: String,
    models: Vec<String>,
    has_api_key: bool,
    api_key: Option<String>,
}

fn load_custom_entries(local: &Local) -> Vec<CustomEntry> {
    let Ok(dir) = local.config_dir() else { return Vec::new() };
    let file = config_file_path(&dir);
    let Ok(text) = fs::read_to_string(file) else { return Vec::new() };
    let Some(root) = jsonc::parse(&text) else { return Vec::new() };
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    if let Some(providers) = root.get("providers").and_then(Value::as_object) {
        for (id, value) in providers {
            if !value.is_object() {
                continue;
            }
            seen.insert(id.clone());
            entries.push(custom_entry(id, ConfigMap::Providers, value));
        }
    }
    if let Some(providers) = root.get("provider").and_then(Value::as_object) {
        for (id, value) in providers {
            if !value.is_object() || seen.contains(id) {
                continue;
            }
            entries.push(custom_entry(id, ConfigMap::Legacy, value));
        }
    }
    entries.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
    entries
}

fn custom_entry(id: &str, map: ConfigMap, value: &Value) -> CustomEntry {
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(id)
        .to_owned();
    let models = value
        .get("models")
        .and_then(Value::as_object)
        .map(|models| models.keys().cloned().collect())
        .unwrap_or_default();
    let api_key = ["settings", "options"]
        .iter()
        .filter_map(|key| value.get(*key))
        .chain(std::iter::once(value))
        .find_map(|container| {
            ["apiKey", "api_key", "key"].iter().find_map(|key| {
                container.get(*key).and_then(Value::as_str).map(str::trim).filter(|key| !key.is_empty()).map(str::to_owned)
            })
        })
        .or_else(|| {
            value
                .get("env")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .find_map(|name| std::env::var(name).ok().filter(|key| !key.trim().is_empty()))
        });
    let has_api_key = api_key.is_some();
    CustomEntry { id: id.to_owned(), map, name, base_url: base_url_of(value), models, has_api_key, api_key }
}

fn base_url_of(value: &Value) -> String {
    ["settings", "options"]
        .iter()
        .filter_map(|key| value.get(*key))
        .chain(std::iter::once(value))
        .find_map(|container| {
            ["baseURL", "baseUrl", "base_url"]
                .iter()
                .find_map(|key| container.get(*key).and_then(Value::as_str))
                .filter(|url| !url.trim().is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

fn config_file_path(dir: &Path) -> PathBuf {
    let jsonc = dir.join("opencode.jsonc");
    let json = dir.join("opencode.json");
    if jsonc.is_file() {
        return jsonc;
    }
    if json.is_file() {
        return json;
    }
    jsonc
}

fn read_config(local: &Local) -> Result<(PathBuf, String), String> {
    let dir = local.config_dir()?;
    let file = config_file_path(&dir);
    match fs::read_to_string(&file) {
        Ok(text) => {
            if jsonc::parse(&text).is_none() {
                return Err(format!("{} is not valid JSON. Fix it before saving providers.", file.display()));
            }
            Ok((file, text))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((file, "{}".to_owned())),
        Err(error) => Err(format!("Could not read {}: {error}", file.display())),
    }
}

fn write_config(file: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("Could not create {}: {error}", parent.display()))?;
    }
    let body = if text.ends_with('\n') { text.to_owned() } else { format!("{text}\n") };
    let name =
        file.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| "opencode.jsonc".into());
    let temp = file.with_file_name(format!("{name}.tmp"));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    opencode_util::busy::replace(file, &temp, &options, body.as_bytes())
        .map_err(|error| format!("Could not write {}: {error}", file.display()))
}

fn modify_json(text: &str, path: &[Segment], value: Option<&Value>) -> Result<String, String> {
    jsonc::modify(text, path, value).map_err(|error| format!("Could not update config: {error}"))
}

fn key_segment(key: &str) -> Segment {
    Segment::Key(key.to_owned())
}

#[derive(Clone, Debug)]
enum DetailTarget {
    Provider(String),
    Integration(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DetailAction {
    Accounts,
    ChooseModel,
    RefreshModels,
    AddModel,
    Edit,
    RemoveKey,
    RemoveCredential,
    Delete,
}

struct DetailState {
    local: Rc<Local>,
    provider_id: String,
    model_filter: String,
    integration_id: Option<IntegrationID>,
    select: RefCell<Option<select::Select<DetailAction>>>,
    armed: RefCell<Option<DetailAction>>,
    theme: RefCell<Option<Theme>>,
}

fn open_detail(local: &Rc<Local>, target: DetailTarget) {
    let (provider_id, model_filter, integration_id) = match target {
        DetailTarget::Provider(id) => {
            let provider = local.provider(&id);
            let integration = provider
                .as_ref()
                .and_then(|provider| provider.integration_id.clone())
                .or_else(|| local.integration(&id).map(|integration| integration.id));
            let model_filter = integration.as_ref().map_or_else(|| id.clone(), |id| id.0.clone());
            (id, model_filter, integration)
        }
        DetailTarget::Integration(id) => {
            let integration_id = IntegrationID(id.clone());
            let provider_id = local.providers(|providers| {
                providers
                    .iter()
                    .find(|provider| {
                        provider.integration_id.as_ref().is_some_and(|item| item.0 == id) || provider.id.0 == id
                    })
                    .map(|provider| provider.id.0.clone())
            });
            (provider_id.unwrap_or_else(|| id.clone()), id, Some(integration_id))
        }
    };
    let state = Rc::new(DetailState {
        local: local.clone(),
        provider_id,
        model_filter,
        integration_id,
        select: RefCell::default(),
        armed: RefCell::default(),
        theme: RefCell::new(None),
    });
    open_detail_dialog(state);
}

fn open_detail_dialog(state: Rc<DetailState>) {
    let local = state.local.clone();
    let dialogs = local.dialogs.clone();
    dialogs.replace(
        move |cx| build_detail(cx, state.clone()),
        None,
        DialogOptions::new(DialogSize::Large).key("provider.detail"),
    );
}

fn build_detail(cx: &Rc<DialogCx>, state: Rc<DetailState>) -> View {
    let local = state.local.clone();
    let theme = cx.theme.clone();
    *state.theme.borrow_mut() = Some(theme.clone());
    {
        let mut guard = state.select.borrow_mut();
        *guard = None;
    }
    let provider_name = local
        .provider(&state.provider_id)
        .map(|provider| provider.name)
        .or_else(|| state.integration_id.as_ref().and_then(|id| local.integration(&id.0)).map(|item| item.name))
        .unwrap_or_else(|| state.provider_id.clone());
    let entry = load_custom_entries(&local).into_iter().find(|entry| entry.id == state.provider_id);
    let detail_description = entry
        .as_ref()
        .map(|entry| format!("Custom provider · {} · {}", entry.id, entry.base_url))
        .unwrap_or_else(|| {
            if let Some(id) = &state.integration_id {
                format!("Integration · {}", id.0)
            } else {
                format!("Provider · {}", state.provider_id)
            }
        });
    let state_for_options = state.clone();
    let theme_for_options = theme.clone();
    let options: select::Options<DetailAction> =
        Rc::new(move |_| detail_options(&state_for_options, &theme_for_options));
    let mut props = SelectProps::dynamic(provider_name, options.clone());
    props.description = Some(detail_description);
    props.preserve_selection = true;
    props.on_move = Some(Rc::new(bind!(state, |state, _: &SelectOption<DetailAction>| {
        if state.armed.borrow_mut().take().is_some() {
            state.refresh();
        }
    })));
    props.on_select = Some(Rc::new(bind!(state, |state, option: &SelectOption<DetailAction>| {
        let action = option.value.clone();
        state.choose(action);
    })));
    let (view, handle) = select::select(cx, props);
    *state.select.borrow_mut() = Some(handle);
    cx.on_close(local.subscribe(bind!(state, |state| state.refresh())));
    let owner = state.clone();
    cx.on_close(Disposer::new(move || {
        owner.select.borrow_mut().take();
    }));
    view
}

fn detail_options(state: &DetailState, theme: &Theme) -> Vec<SelectOption<DetailAction>> {
    let local = &state.local;
    let entry = load_custom_entries(local).into_iter().find(|entry| entry.id == state.provider_id);
    let integration = state
        .integration_id
        .as_ref()
        .and_then(|id| local.integration(&id.0))
        .or_else(|| local.integration(&state.provider_id));
    let credentials = integration_credentials(integration.as_ref());
    let has_key = entry.as_ref().is_some_and(|entry| entry.has_api_key) || !credentials.is_empty();
    let is_custom = entry.is_some();
    let armed = state.armed.borrow().clone();
    let destructive = |option: &mut SelectOption<DetailAction>, confirming: bool| {
        if confirming {
            option.bg = Some(theme.background.action.destructive.focused);
            option.fg = Some(theme.text.action.destructive.focused);
        }
    };

    let mut options = Vec::new();
    if let Some(integration) = &integration {
        let title = if integration.connections.is_empty() { "Add account" } else { "Manage accounts" };
        options.push(
            SelectOption::new(title, DetailAction::Accounts)
                .description("Sign in, switch, rename, or remove accounts")
                .category("Accounts"),
        );
    }
    if local.provider(&state.provider_id).is_some()
        || local.models(|models| models.iter().any(|model| model.provider_id.0 == state.model_filter))
    {
        options.push(
            SelectOption::new("Choose model", DetailAction::ChooseModel)
                .description("Pick a model from this provider")
                .category("Provider"),
        );
    }
    if is_custom {
        let base = entry.as_ref().map(|entry| entry.base_url.clone()).unwrap_or_default();
        if !base.is_empty() {
            options.push(
                SelectOption::new("Refresh models from API", DetailAction::RefreshModels)
                    .description("Fetch the provider's model list from /models and update the config")
                    .category("Provider")
                    .search_text("refresh models fetch api catalog sync"),
            );
        }
        options.push(
            SelectOption::new("Add model manually…", DetailAction::AddModel)
                .description("Type one or more model IDs to add to this provider")
                .category("Provider")
                .search_text("add model manual custom id"),
        );
        options.push(
            SelectOption::new("Edit provider…", DetailAction::Edit)
                .description("Change name, base URL, models, or replace the API key")
                .category("Provider"),
        );
        if has_key {
            let confirming = armed.as_ref() == Some(&DetailAction::RemoveKey);
            let title =
                if confirming { "Press enter again to remove API key".to_owned() } else { "Remove API key".to_owned() };
            let mut option = SelectOption::new(title, DetailAction::RemoveKey)
                .description("Delete the saved key from credentials and config")
                .category("Provider");
            destructive(&mut option, confirming);
            options.push(option);
        }
        let confirming = armed.as_ref() == Some(&DetailAction::Delete);
        let name = entry.as_ref().map_or(state.provider_id.as_str(), |entry| entry.name.as_str());
        let title =
            if confirming { format!("Press enter again to delete {name}") } else { "Delete provider…".to_owned() };
        let mut option = SelectOption::new(title, DetailAction::Delete)
            .description("Remove this provider from your configuration")
            .category("Danger");
        destructive(&mut option, confirming);
        options.push(option);
    } else if !credentials.is_empty() {
        let confirming = armed.as_ref() == Some(&DetailAction::RemoveCredential);
        let label = credentials[0].label.clone();
        let title =
            if confirming { format!("Press enter again to remove {label}") } else { "Remove credential".to_owned() };
        let mut option = SelectOption::new(title, DetailAction::RemoveCredential)
            .description(format!("Sign out {label}"))
            .category("Danger");
        destructive(&mut option, confirming);
        options.push(option);
    }
    options
}

impl DetailState {
    fn refresh(self: &Rc<Self>) {
        let handle = self.select.borrow().clone();
        if let Some(handle) = handle
            && let Some(theme) = self.theme.borrow().clone()
        {
            let options = detail_options(self, &theme);
            handle.set_options(options);
            handle.refresh_footer();
        }
    }

    fn choose(self: &Rc<Self>, action: DetailAction) {
        if matches!(action, DetailAction::Delete | DetailAction::RemoveKey | DetailAction::RemoveCredential) {
            if self.armed.borrow().as_ref() != Some(&action) {
                *self.armed.borrow_mut() = Some(action);
                self.refresh();
                return;
            }
            *self.armed.borrow_mut() = None;
        }
        match action {
            DetailAction::Accounts => {
                let Some(integration) = self.integration_id.clone() else { return };
                let local = self.local.clone();
                let back: crate::dialogs::integration::OnConnected = Rc::new(bind!(local, |local, _, _| show(&local)));
                crate::dialogs::integration::manage_accounts(&self.local, &integration, Some(back));
            }
            DetailAction::ChooseModel => {
                crate::dialogs::model::show(&self.local, Some(self.model_filter.clone()));
            }
            DetailAction::RefreshModels => self.refresh_models(),
            DetailAction::AddModel => self.add_model(),
            DetailAction::Edit => wizard_edit(&self.local, &self.provider_id),
            DetailAction::RemoveKey => self.remove_key(),
            DetailAction::RemoveCredential => self.remove_credential(),
            DetailAction::Delete => self.delete(),
        }
    }

    fn integration(&self) -> Option<IntegrationInfo> {
        self.integration_id
            .as_ref()
            .and_then(|id| self.local.integration(&id.0))
            .or_else(|| self.local.integration(&self.provider_id))
    }

    fn refresh_models(self: &Rc<Self>) {
        let Some(entry) = load_custom_entries(&self.local).into_iter().find(|entry| entry.id == self.provider_id)
        else {
            self.local.toasts.error(format!("Provider {} is not defined in your config", self.provider_id));
            return;
        };
        if entry.base_url.trim().is_empty() {
            self.local.toasts.error("This provider has no base URL configured");
            return;
        }
        let local = self.local.clone();
        let (id, source, base, key) =
            (entry.id.clone(), entry.map, entry.base_url.clone(), entry.api_key.clone());
        local.toasts.show(ToastOptions::new(Variant::Info, format!("Fetching models from {base}…")));
        let weak = Rc::downgrade(&local);
        local.app.spawn(
            async move { fetch_provider_models(&base, key.as_deref()).await },
            move |_, result| {
                let Some(local) = weak.upgrade() else { return };
                match result {
                    Ok(models) => match save_provider_models(&local, &id, source, &models) {
                        Ok(count) => {
                            after_models_saved(local.clone(), id.clone(), format!("Updated {count} models for {id}"));
                        }
                        Err(error) => local.toasts.error(error),
                    },
                    Err(error) => local.toasts.error(format!("Model refresh failed: {error}")),
                }
            },
        );
    }

    fn add_model(self: &Rc<Self>) {
        let Some(entry) = load_custom_entries(&self.local).into_iter().find(|entry| entry.id == self.provider_id)
        else {
            self.local.toasts.error(format!("Provider {} is not defined in your config", self.provider_id));
            return;
        };
        let local = self.local.clone();
        let id = entry.id.clone();
        let source = entry.map;
        let handler: Rc<dyn Fn(&str, Rc<dyn Fn(String)>)> = Rc::new(move |input, set_error| {
            match parse_models(input) {
                Ok(models) => match add_provider_models(&local, &id, source, &models) {
                    Ok(()) => {
                        let message = if models.len() == 1 {
                            format!("Added model {} to {id}", models[0])
                        } else {
                            format!("Added {} models to {id}", models.len())
                        };
                        let local_done = local.clone();
                        let id_done = id.clone();
                        refresh_catalogs_then(&local_done, move |local| {
                            local.toasts.show(ToastOptions::new(Variant::Success, message.clone()));
                            open_detail(&local, DetailTarget::Provider(id_done.clone()));
                        });
                    }
                    Err(error) => set_error(error),
                },
                Err(error) => set_error(error),
            }
        });
        prompt_step(
            &self.local,
            "Add model",
            format!("Add model · {}", self.provider_id),
            Some("Enter one or more model IDs, comma separated. They are added to the provider's models.".into()),
            Some("4/glm-5.3-flash, auto".into()),
            None,
            handler,
        );
    }

    fn remove_key(self: &Rc<Self>) {
        let local = self.local.clone();
        let id = self.provider_id.clone();
        let credentials: Vec<CredentialID> =
            integration_credentials(self.integration().as_ref()).into_iter().map(|credential| credential.id).collect();
        let generation = local.provider_generation.get() + 1;
        local.provider_generation.set(generation);
        if let Err(error) = remove_config_api_key(&local, &id) {
            local.toasts.error(error);
            self.refresh();
            return;
        }
        let success = "Removed API key".to_owned();
        let local_cb = local.clone();
        crate::dialogs::integration::remove_credentials(&local, credentials, move |result| {
            after_removal(&local_cb, generation, success, result);
        });
    }

    fn remove_credential(self: &Rc<Self>) {
        let Some(integration) = self.integration() else { return };
        let Some(first) = integration_credentials(Some(&integration)).into_iter().next() else { return };
        let local = self.local.clone();
        let generation = local.provider_generation.get() + 1;
        local.provider_generation.set(generation);
        let local_cb = local.clone();
        crate::dialogs::integration::remove_credentials(&local, vec![first.id], move |result| {
            after_removal(&local_cb, generation, "Removed credential".to_owned(), result);
        });
    }

    fn delete(self: &Rc<Self>) {
        let local = self.local.clone();
        let id = self.provider_id.clone();
        let name = load_custom_entries(&local)
            .into_iter()
            .find(|entry| entry.id == id)
            .map_or_else(|| id.clone(), |entry| entry.name);
        let credentials: Vec<CredentialID> =
            integration_credentials(self.integration().as_ref()).into_iter().map(|credential| credential.id).collect();
        let generation = local.provider_generation.get() + 1;
        local.provider_generation.set(generation);
        match remove_custom_config(&local, &id) {
            Ok(true) => {}
            Ok(false) => {
                local.toasts.error(format!("Provider {id} was not found in the config"));
                self.refresh();
                return;
            }
            Err(error) => {
                local.toasts.error(error);
                self.refresh();
                return;
            }
        }
        let local_cb = local.clone();
        crate::dialogs::integration::remove_credentials(&local, credentials, move |result| {
            after_removal(&local_cb, generation, format!("Removed provider {name}"), result);
        });
    }
}

fn integration_credentials(integration: Option<&IntegrationInfo>) -> Vec<ConnectionCredentialInfo> {
    integration
        .into_iter()
        .flat_map(|integration| integration.connections.iter())
        .filter_map(|connection| match connection {
            ConnectionInfo::Credential(credential) => Some(credential.clone()),
            _ => None,
        })
        .collect()
}

fn after_removal(local: &Rc<Local>, generation: u64, message: String, result: Result<(), String>) {
    if local.provider_generation.get() != generation {
        return;
    }
    let failed = if let Err(error) = result {
        log::warn!("provider credential removal: {error}");
        local.toasts.error(error);
        true
    } else {
        false
    };
    refresh_catalogs_then(local, move |local| {
        if local.provider_generation.get() != generation {
            return;
        }
        local.dialogs.clear();
        if !failed {
            local.toasts.show(ToastOptions::new(Variant::Success, message.clone()));
        }
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Preset {
    OpenAiCompatible,
    Apixx,
    OpenRouter,
    Ollama,
    LmStudio,
    Vllm,
    LiteLlm,
}

const PRESETS: [Preset; 7] = [
    Preset::OpenAiCompatible,
    Preset::Apixx,
    Preset::OpenRouter,
    Preset::Ollama,
    Preset::LmStudio,
    Preset::Vllm,
    Preset::LiteLlm,
];

impl Preset {
    fn label(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "OpenAI-compatible",
            Self::Apixx => "ApiX",
            Self::OpenRouter => "OpenRouter",
            Self::Ollama => "Ollama",
            Self::LmStudio => "LM Studio",
            Self::Vllm => "vLLM",
            Self::LiteLlm => "LiteLLM",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "Any endpoint that speaks the OpenAI Chat Completions API",
            Self::Apixx => "ApiX multi-provider gateway (OpenAI Chat and Anthropic Messages)",
            Self::OpenRouter => "OpenRouter's unified model gateway",
            Self::Ollama => "Models served by a local Ollama instance",
            Self::LmStudio => "Models loaded in LM Studio's local server",
            Self::Vllm => "A vLLM OpenAI-compatible server",
            Self::LiteLlm => "A LiteLLM proxy",
        }
    }

    fn base_url(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "",
            Self::Apixx => "https://apixx.playersito.cat/v1",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
            Self::Ollama => "http://localhost:11434/v1",
            Self::LmStudio => "http://localhost:1234/v1",
            Self::Vllm => "http://localhost:8000/v1",
            Self::LiteLlm => "http://localhost:4000/v1",
        }
    }

    fn models_placeholder(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "gpt-4o-mini, gpt-4.1",
            Self::Apixx => "4/glm-5.3-flash, auto",
            Self::OpenRouter => "anthropic/claude-sonnet-4, openai/gpt-4o",
            Self::Ollama => "llama3.2:latest, qwen2.5-coder:latest",
            Self::LmStudio => "llama-3.2-3b-instruct",
            Self::Vllm => "meta-llama/Llama-3.1-8B-Instruct",
            Self::LiteLlm => "gpt-4o-mini",
        }
    }

    fn local(self) -> bool {
        matches!(self, Self::Ollama | Self::LmStudio | Self::Vllm | Self::LiteLlm)
    }
}

#[derive(Clone, Debug)]
enum WizardMode {
    Add,
    Edit { source: ConfigMap, existing_key: bool },
}

struct WizardState {
    mode: WizardMode,
    preset: Preset,
    id_touched: bool,
    name: String,
    id: String,
    base_url: String,
    models_text: String,
    key: String,
}

fn wizard_add(local: &Rc<Local>) {
    let state = Rc::new(RefCell::new(WizardState {
        mode: WizardMode::Add,
        preset: Preset::OpenAiCompatible,
        id_touched: false,
        name: String::new(),
        id: String::new(),
        base_url: String::new(),
        models_text: String::new(),
        key: String::new(),
    }));
    show_preset(local, state);
}

fn wizard_edit(local: &Rc<Local>, id: &str) {
    let entry = load_custom_entries(local).into_iter().find(|entry| entry.id == id && entry.map != ConfigMap::Legacy);
    let entry = entry.or_else(|| load_custom_entries(local).into_iter().find(|entry| entry.id == id));
    let Some(entry) = entry else {
        local.toasts.error(format!("Provider {id} is not defined in your config"));
        return;
    };
    let integration = local.integration(&entry.id).or_else(|| {
        local.provider(&entry.id).and_then(|provider| provider.integration_id).and_then(|id| local.integration(&id.0))
    });
    let existing_key = entry.has_api_key || !integration_credentials(integration.as_ref()).is_empty();
    let state = Rc::new(RefCell::new(WizardState {
        mode: WizardMode::Edit { source: entry.map, existing_key },
        preset: Preset::OpenAiCompatible,
        id_touched: true,
        name: entry.name.clone(),
        id: entry.id.clone(),
        base_url: entry.base_url.clone(),
        models_text: entry.models.join(", "),
        key: String::new(),
    }));
    show_name(local, state);
}

fn show_preset(local: &Rc<Local>, state: Rc<RefCell<WizardState>>) {
    let local_build = local.clone();
    let state_build = state.clone();
    local.dialogs.replace(
        move |cx| {
            let options: Vec<SelectOption<usize>> = PRESETS
                .iter()
                .enumerate()
                .map(|(index, preset)| {
                    let mut option =
                        SelectOption::new(preset.label(), index).category("Presets").description(preset.description());
                    let base = preset.base_url();
                    option.footer = Some(if base.is_empty() { "Custom URL".into() } else { base.to_owned() });
                    option.search_text = Some(format!("{} {}", preset.label(), preset.base_url()));
                    option
                })
                .collect();
            let mut props = SelectProps::new("Add custom provider", options);
            props.description = Some("Choose a preset, then enter its endpoint and models".into());
            let (local, state) = (local_build.clone(), state_build.clone());
            props.on_select = Some(Rc::new(move |option: &SelectOption<usize>| {
                let preset = PRESETS[option.value];
                {
                    let mut draft = state.borrow_mut();
                    draft.preset = preset;
                    draft.name = preset.label().to_owned();
                    draft.id = slugify(&draft.name);
                    draft.id_touched = false;
                    draft.base_url = preset.base_url().to_owned();
                    draft.models_text.clear();
                }
                show_name(&local, state.clone());
            }));
            select::select(cx, props).0
        },
        None,
        DialogOptions::new(DialogSize::Medium).key("provider.wizard.preset"),
    );
}

fn show_name(local: &Rc<Local>, state: Rc<RefCell<WizardState>>) {
    let (initial, subtitle) = {
        let draft = state.borrow();
        let edit = matches!(draft.mode, WizardMode::Edit { .. });
        let subtitle =
            if edit { format!("Edit provider · Step 1 of 4") } else { format!("Add custom provider · Step 1 of 5") };
        (draft.name.clone(), subtitle)
    };
    let local_step = local.clone();
    let state_step = state.clone();
    let handler: Rc<dyn Fn(&str, Rc<dyn Fn(String)>)> = Rc::new(move |input, set_error| {
        let name = input.trim().to_owned();
        if name.is_empty() {
            set_error("Enter a display name".into());
            return;
        }
        {
            let mut draft = state_step.borrow_mut();
            draft.name = name.clone();
            if matches!(draft.mode, WizardMode::Add) && !draft.id_touched {
                draft.id = slugify(&name);
            }
        }
        if matches!(state_step.borrow().mode, WizardMode::Add) {
            show_id(&local_step, state_step.clone());
        } else {
            show_base_url(&local_step, state_step.clone());
        }
    });
    prompt_step(
        local,
        "Provider name",
        subtitle,
        Some("Shown in the model picker and provider list.".into()),
        Some("My provider".into()),
        Some(initial),
        handler,
    );
}

fn show_id(local: &Rc<Local>, state: Rc<RefCell<WizardState>>) {
    let initial = state.borrow().id.clone();
    let local_step = local.clone();
    let state_step = state.clone();
    let handler: Rc<dyn Fn(&str, Rc<dyn Fn(String)>)> = Rc::new(move |input, set_error| {
        let id = input.trim().to_owned();
        if let Err(error) = validate_id(&local_step, &id) {
            set_error(error);
            return;
        }
        {
            let mut draft = state_step.borrow_mut();
            draft.id = id;
            draft.id_touched = true;
        }
        show_base_url(&local_step, state_step.clone());
    });
    prompt_step(
        local,
        "Provider id",
        "Add custom provider · Step 2 of 5".into(),
        Some("Lowercase letters, numbers, hyphens, and underscores. Used in model references.".into()),
        Some("my-provider".into()),
        Some(initial),
        handler,
    );
}

fn show_base_url(local: &Rc<Local>, state: Rc<RefCell<WizardState>>) {
    let (initial, subtitle) = {
        let draft = state.borrow();
        let edit = matches!(draft.mode, WizardMode::Edit { .. });
        let subtitle = if edit {
            "Edit provider · Step 2 of 4".to_owned()
        } else {
            "Add custom provider · Step 3 of 5".to_owned()
        };
        (draft.base_url.clone(), subtitle)
    };
    let local_step = local.clone();
    let state_step = state.clone();
    let handler: Rc<dyn Fn(&str, Rc<dyn Fn(String)>)> =
        Rc::new(move |input, set_error| match validate_base_url(input) {
            Ok(url) => {
                state_step.borrow_mut().base_url = url;
                show_key(&local_step, state_step.clone());
            }
            Err(error) => set_error(error),
        });
    prompt_step(
        local,
        "Base URL",
        subtitle,
        Some(
            "OpenAI-compatible API endpoint. Use HTTPS for remote endpoints; HTTP is for localhost and local networks."
                .into(),
        ),
        Some("https://api.example.com/v1".into()),
        Some(initial),
        handler,
    );
}

struct KeyInput {
    actual: RefCell<String>,
    shown: RefCell<String>,
    field: RefCell<Option<Textarea>>,
}

impl KeyInput {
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

fn show_key(local: &Rc<Local>, state: Rc<RefCell<WizardState>>) {
    let (subtitle, existing_key, preset) = {
        let draft = state.borrow();
        match &draft.mode {
            WizardMode::Add => ("Add custom provider · Step 4 of 5".to_owned(), false, draft.preset),
            WizardMode::Edit { existing_key, .. } => {
                ("Edit provider · Step 3 of 4".to_owned(), *existing_key, draft.preset)
            }
        }
    };
    let description = if existing_key {
        "A key is already saved. Leave this empty to keep it, or enter a new key to replace it.".to_owned()
    } else if preset.local() {
        "Optional for local endpoints. The key is masked and never shown again.".to_owned()
    } else {
        "Optional. The key is masked, stored as a credential when possible, and never shown again.".to_owned()
    };
    let placeholder = if existing_key { "Leave empty to keep current key" } else { "sk-… (optional)" };
    let mask = Rc::new(KeyInput::new());
    let local_step = local.clone();
    let state_step = state.clone();
    let mask_confirm = mask.clone();
    let handler: Rc<dyn Fn(&str, Rc<dyn Fn(String)>)> = Rc::new(move |_input, _set_error| {
        let key = mask_confirm.actual.borrow().trim().to_owned();
        state_step.borrow_mut().key = key;
        show_models(&local_step, state_step.clone());
    });
    let mask_build = mask.clone();
    let dialogs = local.dialogs.clone();
    dialogs.replace(
        move |cx| {
            let (view, handle) = prompt_step_view(
                cx,
                "API key",
                subtitle.clone(),
                Some(description.clone()),
                Some(placeholder.into()),
                None,
                handler.clone(),
            );
            let field = handle.field().clone();
            *mask_build.field.borrow_mut() = Some(field.clone());
            let weak = Rc::downgrade(&mask_build);
            field.on_change(move |_cx, text| {
                if let Some(mask) = weak.upgrade() {
                    mask.update(text);
                }
            });
            let mask_close = mask_build.clone();
            cx.on_close(Disposer::new(move || {
                mask_close.field.borrow_mut().take();
            }));
            view
        },
        None,
        DialogOptions::new(DialogSize::Medium).key("provider.wizard.key"),
    );
}

fn show_models(local: &Rc<Local>, state: Rc<RefCell<WizardState>>) {
    let (initial, subtitle, placeholder, step) = {
        let draft = state.borrow();
        match &draft.mode {
            WizardMode::Add => (
                draft.models_text.clone(),
                "Add custom provider · Step 5 of 5".to_owned(),
                draft.preset.models_placeholder().to_owned(),
                5,
            ),
            WizardMode::Edit { .. } => (
                draft.models_text.clone(),
                "Edit provider · Step 4 of 4".to_owned(),
                "gpt-4o-mini, llama3.2:latest".to_owned(),
                4,
            ),
        }
    };
    let _ = step;
    let local_step = local.clone();
    let state_step = state.clone();
    let handler: Rc<dyn Fn(&str, Rc<dyn Fn(String)>)> = Rc::new(move |input, set_error| match parse_models(input) {
        Ok(models) => {
            {
                let mut draft = state_step.borrow_mut();
                draft.models_text = models.join(", ");
            }
            finish_wizard(&local_step, state_step.clone(), set_error);
        }
        Err(error) => set_error(error),
    });
    prompt_step(
        local,
        "Models",
        subtitle,
        Some("Enter comma- or newline-separated model IDs. Each becomes a model named after its ID.".into()),
        Some(placeholder),
        Some(initial),
        handler,
    );
}

fn prompt_step(
    local: &Rc<Local>,
    title: &str,
    subtitle: String,
    description: Option<String>,
    placeholder: Option<String>,
    value: Option<String>,
    handler: Rc<dyn Fn(&str, Rc<dyn Fn(String)>)>,
) {
    let (title, placeholder) = (title.to_owned(), placeholder);
    let dialogs = local.dialogs.clone();
    dialogs.replace(
        move |cx| {
            prompt_step_view(
                cx,
                &title,
                subtitle.clone(),
                description.clone(),
                placeholder.clone(),
                value.clone(),
                handler.clone(),
            )
            .0
        },
        None,
        DialogOptions::new(DialogSize::Medium).key("provider.wizard.step"),
    );
}

fn prompt_step_view(
    cx: &Rc<DialogCx>,
    title: &str,
    subtitle: String,
    description: Option<String>,
    placeholder: Option<String>,
    value: Option<String>,
    handler: Rc<dyn Fn(&str, Rc<dyn Fn(String)>)>,
) -> (View, Prompt) {
    let error_line = Text::new(&cx.app, "").fg(cx.theme.text.feedback.error.base).visible(false);
    let error_slot = View::new(&cx.app).gap(1).child(&error_line).visible(false);
    let body_description = View::new(&cx.app).gap(1);
    if let Some(description) = &description {
        body_description.add(&Text::new(&cx.app, description.clone()).fg(cx.theme.text.muted));
    }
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
    let on_confirm = Rc::new(move |input: &str| handler(input, set_error.clone()));
    let description_view = Rc::new(move |_: &DialogCx| body_description.as_any());
    prompt(
        cx,
        PromptProps {
            title: title.to_owned(),
            subtitle: Some(subtitle),
            description: Some(description_view),
            placeholder: Some(placeholder.unwrap_or_else(|| "Enter text".into())),
            value,
            on_confirm: Some(on_confirm),
            ..PromptProps::default()
        },
    )
}

fn slugify(name: &str) -> String {
    let mut slug = String::new();
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() { "provider".into() } else { slug }
}

fn validate_id(local: &Local, id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("Provider id is required".into());
    }
    if !id.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_') {
        return Err("Use lowercase letters, numbers, hyphens, and underscores only".into());
    }
    if load_custom_entries(local).iter().any(|entry| entry.id == id) {
        return Err(format!("A provider with id \"{id}\" already exists"));
    }
    Ok(())
}

fn validate_base_url(input: &str) -> Result<String, String> {
    let text = input.trim();
    if text.is_empty() {
        return Err("Base URL is required".into());
    }
    let parsed = url::Url::parse(text).map_err(|_| "Enter a valid http:// or https:// URL".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Base URL must start with http:// or https://".into());
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("Base URL needs a host".into());
    }
    Ok(text.to_owned())
}

fn parse_models(input: &str) -> Result<Vec<String>, String> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for part in input.split([',', '\n', '\r']) {
        let id = part.trim();
        if id.is_empty() {
            continue;
        }
        if id.chars().any(char::is_whitespace) {
            return Err(format!("Model ID \"{id}\" cannot contain spaces"));
        }
        if id.chars().any(char::is_control) {
            return Err("Model IDs cannot contain control characters".into());
        }
        if seen.insert(id.to_owned()) {
            models.push(id.to_owned());
        }
    }
    if models.is_empty() {
        return Err("Enter at least one model ID".into());
    }
    Ok(models)
}

#[derive(Clone, Debug)]
struct Pending {
    id: String,
    name: String,
    key: Option<String>,
    edit: bool,
    generation: u64,
}

fn finish_wizard(local: &Rc<Local>, state: Rc<RefCell<WizardState>>, set_error: Rc<dyn Fn(String)>) {
    let (id, name, key, edit, base_url, models, mode) = {
        let draft = state.borrow();
        (
            draft.id.clone(),
            draft.name.clone(),
            draft.key.trim().to_owned(),
            matches!(draft.mode, WizardMode::Edit { .. }),
            draft.base_url.clone(),
            parse_models(&draft.models_text).unwrap_or_default(),
            draft.mode.clone(),
        )
    };
    let result = match mode {
        WizardMode::Add => add_provider_config(local, &id, &name, &base_url, &models),
        WizardMode::Edit { source, .. } => update_provider_config(local, source, &id, &name, &base_url, &models),
    };
    if let Err(error) = result {
        set_error(error);
        return;
    }
    state.borrow_mut().key.clear();
    let generation = local.provider_generation.get() + 1;
    local.provider_generation.set(generation);
    let pending = Pending { id, name, key: (!key.is_empty()).then_some(key), edit, generation };
    start_pending(local, pending);
}

fn add_provider_config(
    local: &Rc<Local>,
    id: &str,
    name: &str,
    base_url: &str,
    models: &[String],
) -> Result<(), String> {
    if let Err(error) = validate_id(local, id) {
        return Err(error);
    }
    let definition = provider_definition(name, base_url, models);
    let (file, text) = read_config(local)?;
    let path = [key_segment("providers"), key_segment(id)];
    let updated = modify_json(&text, &path, Some(&definition))?;
    if jsonc::parse(&updated).is_none() {
        return Err("Could not update config: the result is not valid JSON".into());
    }
    write_config(&file, &updated)
}

fn provider_definition(name: &str, base_url: &str, models: &[String]) -> Value {
    let mut map = serde_json::Map::new();
    for id in models {
        map.insert(id.clone(), json!({ "name": id }));
    }
    json!({
        "name": name,
        "package": PACKAGE,
        "settings": { "baseURL": base_url },
        "models": Value::Object(map),
    })
}

fn update_provider_config(
    local: &Rc<Local>,
    source: ConfigMap,
    id: &str,
    name: &str,
    base_url: &str,
    models: &[String],
) -> Result<(), String> {
    let (file, text) = read_config(local)?;
    let root = jsonc::parse(&text).ok_or_else(|| format!("{} is not valid JSON", file.display()))?;
    let existing = root
        .get(source.key())
        .and_then(Value::as_object)
        .and_then(|map| map.get(id))
        .cloned()
        .ok_or_else(|| format!("Provider {id} is no longer defined in your config"))?;
    let updated = merge_provider_entry(source, existing, name, base_url, models);
    let path = [key_segment(source.key()), key_segment(id)];
    let modified = modify_json(&text, &path, Some(&updated))?;
    write_config(&file, &modified)
}

fn merge_provider_entry(source: ConfigMap, existing: Value, name: &str, base_url: &str, models: &[String]) -> Value {
    let mut object = existing.as_object().cloned().unwrap_or_default();
    object.insert("name".into(), Value::String(name.to_owned()));
    if source == ConfigMap::Providers && !object.contains_key("package") {
        object.insert("package".into(), Value::String(PACKAGE.to_owned()));
    }
    if source == ConfigMap::Providers {
        let settings = object.entry("settings").or_insert_with(|| json!({}));
        if !settings.is_object() {
            *settings = json!({});
        }
        if let Some(settings) = settings.as_object_mut() {
            settings.insert("baseURL".into(), Value::String(base_url.to_owned()));
        }
    } else {
        let has_options = object.get("options").is_some_and(Value::is_object);
        let has_settings = object.get("settings").is_some_and(Value::is_object);
        if has_options {
            if let Some(options) = object.get_mut("options").and_then(Value::as_object_mut) {
                options.insert("baseURL".into(), Value::String(base_url.to_owned()));
            }
        } else if has_settings {
            if let Some(settings) = object.get_mut("settings").and_then(Value::as_object_mut) {
                settings.insert("baseURL".into(), Value::String(base_url.to_owned()));
            }
        } else {
            for key in ["baseURL", "baseUrl", "base_url"] {
                if object.contains_key(key) {
                    object.insert(key.into(), Value::String(base_url.to_owned()));
                    break;
                }
            }
            if !object.contains_key("baseURL") && !object.contains_key("baseUrl") && !object.contains_key("base_url") {
                object.insert("options".into(), json!({ "baseURL": base_url }));
            }
        }
    }
    let old_models = object.get("models").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut next_models = serde_json::Map::new();
    for id in models {
        let mut model = old_models.get(id).and_then(Value::as_object).cloned().unwrap_or_default();
        if model.get("name").and_then(Value::as_str).is_none_or(str::is_empty) {
            model.insert("name".into(), Value::String(id.clone()));
        }
        next_models.insert(id.clone(), Value::Object(model));
    }
    object.insert("models".into(), Value::Object(next_models));
    Value::Object(object)
}

/// Fetches the provider's model catalog: OpenAI-compatible `/v1/models`, plus ApiX's richer
/// `/apix/models/info` when the endpoint is ApiX. Returns `(id, model config)` pairs.
async fn fetch_provider_models(base_url: &str, key: Option<&str>) -> Result<Vec<(String, Value)>, String> {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err("The provider has no base URL".into());
    }
    let models_url = if base.ends_with("/v1") {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    };
    let mut by_id: HashMap<String, Value> = HashMap::new();
    let mut last_error = String::new();
    match fetch_json(&models_url, key).await {
        Ok(value) => {
            for (id, config) in parse_models_json(&value) {
                by_id.insert(id, config);
            }
        }
        Err(error) => last_error = error,
    }
    if let Some(info_url) = apix_models_info_url(base) {
        match fetch_json(&info_url, key).await {
            Ok(value) => {
                for (id, config) in parse_models_json(&value) {
                    // ApiX's info catalog carries context, prices, modalities and tool support.
                    let merged = merge_model_config(by_id.remove(&id).unwrap_or_else(|| json!({})), &config);
                    by_id.insert(id, merged);
                }
            }
            Err(error) if by_id.is_empty() => last_error = error,
            Err(_) => {}
        }
    }
    if by_id.is_empty() {
        return Err(if last_error.is_empty() { "The provider returned no models".to_owned() } else { last_error });
    }
    let mut models: Vec<(String, Value)> = by_id.into_iter().collect();
    models.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(models)
}

async fn fetch_json(url: &str, key: Option<&str>) -> Result<Value, String> {
    let mut request = http_client().get(url).header("accept", "application/json");
    if let Some(key) = key.map(str::trim).filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = tokio::time::timeout(Duration::from_secs(30), opencode_api::transport::fetch(request))
        .await
        .map_err(|_| "request timed out".to_owned())?
        .map_err(|error| error.to_string())?;
    let status = response.status();
    let text = response.text().await.map_err(|error| error.to_string())?;
    if !status.is_success() {
        let detail: String = text.chars().take(180).collect();
        return Err(format!("HTTP {} {detail}", status.as_u16()));
    }
    serde_json::from_str::<Value>(&text).map_err(|error| format!("Invalid JSON: {error}"))
}

fn apix_models_info_url(base: &str) -> Option<String> {
    let url = url::Url::parse(base).ok()?;
    let host = url.host_str()?;
    if !host.to_ascii_lowercase().contains("apixx.playersito.cat") {
        return None;
    }
    Some(format!("{}://{}/apix/models/info", url.scheme(), host))
}

fn parse_models_json(value: &Value) -> Vec<(String, Value)> {
    // Map form: { "models": { "id": {...} } }.
    if let Value::Object(map) = value
        && let Some(Value::Object(models)) = map.get("models")
        && !models.is_empty()
        && models
            .values()
            .all(|entry| entry.is_object() && entry.get("id").is_none())
    {
        return models
            .iter()
            .map(|(id, entry)| (id.clone(), catalog_model_config(id, entry)))
            .collect();
    }
    let entries: Vec<&Value> = match value {
        Value::Array(items) => items.iter().collect(),
        Value::Object(map) => match map.get("data").or_else(|| map.get("models")) {
            Some(Value::Array(items)) => items.iter().collect(),
            _ => vec![value],
        },
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for entry in entries {
        let (id, config) = match entry {
            Value::String(id) => (id.clone(), json!({ "name": id })),
            Value::Object(map) => {
                let Some(id) = map
                    .get("id")
                    .or_else(|| map.get("model"))
                    .or_else(|| map.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                else {
                    continue;
                };
                (id.to_owned(), catalog_model_config(id, entry))
            }
            _ => continue,
        };
        out.push((id, config));
    }
    out
}

fn catalog_model_config(id: &str, entry: &Value) -> Value {
    let mut model = serde_json::Map::new();
    model.insert("name".into(), json!(entry.get("name").and_then(Value::as_str).unwrap_or(id)));
    let number = |value: Option<&Value>| value.and_then(Value::as_f64);
    let context = number(entry.get("context"))
        .or_else(|| number(entry.get("context_length")))
        .or_else(|| number(entry.pointer("/limit/context")))
        .or_else(|| number(entry.pointer("/top_provider/context_length")));
    let output = number(entry.get("max_output_tokens"))
        .or_else(|| number(entry.get("max_completion_tokens")))
        .or_else(|| number(entry.pointer("/limit/output")))
        .or_else(|| number(entry.pointer("/top_provider/max_completion_tokens")));
    if context.is_some() || output.is_some() {
        let mut limit = serde_json::Map::new();
        if let Some(context) = context {
            limit.insert("context".into(), json!(context));
            limit.insert("input".into(), json!(context));
        }
        if let Some(output) = output {
            limit.insert("output".into(), json!(output));
        }
        model.insert("limit".into(), Value::Object(limit));
    }
    if let Some(reasoning) = entry
        .get("reasoning")
        .and_then(Value::as_bool)
        .or_else(|| entry.pointer("/capabilities/reasoning").and_then(Value::as_bool))
    {
        model.insert("reasoning".into(), json!(reasoning));
    }
    if let Some(tools) = entry
        .get("supports_tools")
        .and_then(Value::as_bool)
        .or_else(|| entry.pointer("/capabilities/tools").and_then(Value::as_bool))
    {
        model.insert("tool_call".into(), json!(tools));
    }
    let modality = |key: &str| -> Option<Vec<String>> {
        entry
            .get(key)
            .or_else(|| entry.pointer(&format!("/modalities/{key}")))
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .filter(|items: &Vec<String>| !items.is_empty())
    };
    if let (Some(input), Some(output)) = (
        modality("input_modalities").or_else(|| modality("input")),
        modality("output_modalities").or_else(|| modality("output")),
    ) {
        model.insert("modalities".into(), json!({ "input": input, "output": output }));
    }
    let price_in = number(entry.get("input_price_per_mtok"))
        .or_else(|| number(entry.pointer("/pricing/prompt")))
        .or_else(|| number(entry.pointer("/cost/input")));
    let price_out = number(entry.get("output_price_per_mtok"))
        .or_else(|| number(entry.pointer("/pricing/completion")))
        .or_else(|| number(entry.pointer("/cost/output")));
    if price_in.is_some() || price_out.is_some() {
        model.insert(
            "cost".into(),
            json!({ "input": price_in.unwrap_or(0.0), "output": price_out.unwrap_or(0.0), "cache_read": 0.0, "cache_write": 0.0 }),
        );
    }
    if model.get("reasoning").and_then(Value::as_bool) == Some(true) && entry.get("variants").is_none() {
        // ApiX reasoning models accept reasoning_effort low / medium / high.
        model.insert(
            "variants".into(),
            json!({
                "default": { "thinking": "default" },
                "low": { "thinking": "low" },
                "medium": { "thinking": "medium" },
                "high": { "thinking": "high" },
            }),
        );
    }
    if let Some(variants) = entry.get("variants").filter(|value| value.is_object()) {
        model.insert("variants".into(), variants.clone());
    }
    Value::Object(model)
}

fn merge_model_config(mut old: Value, fetched: &Value) -> Value {
    let (Some(target), Some(source)) = (old.as_object_mut(), fetched.as_object()) else {
        return fetched.clone();
    };
    for (key, value) in source {
        if value.is_null() && target.contains_key(key) {
            continue;
        }
        // Keep hand-written reasoning variants when the catalog only offers defaults.
        if key == "variants"
            && target
                .get("variants")
                .and_then(Value::as_object)
                .is_some_and(|variants| !variants.is_empty())
        {
            continue;
        }
        target.insert(key.clone(), value.clone());
    }
    old
}

fn selected_provider_object<'a>(
    root: &'a Value,
    id: &str,
    source: ConfigMap,
) -> Option<&'a serde_json::Map<String, Value>> {
    root.get(source.key())
        .and_then(Value::as_object)
        .and_then(|providers| providers.get(id))
        .and_then(Value::as_object)
}

fn save_provider_models(
    local: &Rc<Local>,
    id: &str,
    source: ConfigMap,
    fetched: &[(String, Value)],
) -> Result<usize, String> {
    let (file, text) = read_config(local)?;
    let root = jsonc::parse(&text).ok_or_else(|| format!("{} is not valid JSON", file.display()))?;
    let existing = selected_provider_object(&root, id, source)
        .cloned()
        .ok_or_else(|| format!("Provider {id} is no longer defined in your config"))?;
    let old_models = existing.get("models").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut next_models = serde_json::Map::new();
    for (model_id, fetched_config) in fetched {
        let old = old_models.get(model_id).cloned().unwrap_or_else(|| json!({}));
        let mut merged = merge_model_config(old, fetched_config);
        if merged.get("variants").is_none()
            && let Some(old_variants) = old_models.get(model_id).and_then(|old| old.get("variants"))
        {
            if let Some(object) = merged.as_object_mut() {
                object.insert("variants".into(), old_variants.clone());
            }
        }
        next_models.insert(model_id.clone(), merged);
    }
    let mut updated = existing;
    updated.insert("models".into(), Value::Object(next_models));
    let path = [key_segment(source.key()), key_segment(id)];
    let modified = modify_json(&text, &path, Some(&Value::Object(updated)))?;
    write_config(&file, &modified)?;
    Ok(fetched.len())
}

fn add_provider_models(
    local: &Rc<Local>,
    id: &str,
    source: ConfigMap,
    models: &[String],
) -> Result<(), String> {
    let (file, text) = read_config(local)?;
    let root = jsonc::parse(&text).ok_or_else(|| format!("{} is not valid JSON", file.display()))?;
    let existing = selected_provider_object(&root, id, source)
        .cloned()
        .ok_or_else(|| format!("Provider {id} is no longer defined in your config"))?;
    let mut old_models = existing.get("models").and_then(Value::as_object).cloned().unwrap_or_default();
    for model_id in models {
        old_models
            .entry(model_id.clone())
            .or_insert_with(|| json!({ "name": model_id }));
    }
    let mut updated = existing;
    updated.insert("models".into(), Value::Object(old_models));
    let path = [key_segment(source.key()), key_segment(id)];
    let modified = modify_json(&text, &path, Some(&Value::Object(updated)))?;
    write_config(&file, &modified)
}

fn after_models_saved(local: Rc<Local>, id: String, message: String) {
    let weak = Rc::downgrade(&local);
    let client = local.client.clone();
    local.app.spawn(
        async move {
            let _ = client.location_reload().await;
        },
        move |_, _| {
            let Some(local) = weak.upgrade() else { return };
            let id = id.clone();
            let message = message.clone();
            refresh_catalogs_then(&local, move |local| {
                local.toasts.show(ToastOptions::new(Variant::Success, message.clone()));
                open_detail(local, DetailTarget::Provider(id.clone()));
            });
        },
    );
}

fn start_pending(local: &Rc<Local>, pending: Pending) {
    show_saving(local, &pending);
    let client = local.client.clone();
    let weak = Rc::downgrade(local);
    local.app.spawn(
        async move {
            let _ = client.location_reload().await;
        },
        move |_, _| {
            if let Some(local) = weak.upgrade() {
                refresh_and_wait(local, pending, 0);
            }
        },
    );
}

fn show_saving(local: &Rc<Local>, pending: &Pending) {
    let title = if pending.edit { "Updating provider" } else { "Adding provider" };
    let description = format!("{} · Applying configuration…", pending.name);
    local.dialogs.replace(
        move |cx| {
            cx.dialogs.set_fit(true);
            let body = View::new(&cx.app)
                .row()
                .gap(1)
                .child(&Spinner::new(&cx.app).color(cx.theme.text.muted).label("Applying configuration…"));
            let head = header(
                cx,
                HeaderProps { title: title.into(), description: Some(description.clone()), ..HeaderProps::default() },
            );
            layout_view(cx, &head, &body, None, DIALOG_INSET, 1)
        },
        None,
        DialogOptions::new(DialogSize::Medium).key("provider.save"),
    );
}

fn refresh_catalogs_then(local: &Rc<Local>, done: impl FnOnce(&Rc<Local>) + 'static) {
    let reload = futures_util::future::try_join4(
        local.reload(Catalog::Integration),
        local.reload(Catalog::Model),
        local.reload(Catalog::Provider),
        local.reload(Catalog::Config),
    );
    let weak = Rc::downgrade(local);
    local.app.spawn(reload, move |_, result| {
        if let Err(error) = result {
            log::warn!("provider catalog: {error}");
        }
        if let Some(local) = weak.upgrade() {
            done(&local);
        }
    });
}

fn refresh_and_wait(local: Rc<Local>, pending: Pending, attempt: u32) {
    let next = pending.clone();
    refresh_catalogs_then(&local, move |local| {
        if local.provider_generation.get() != next.generation {
            return;
        }
        let has_integration = local.integration(&next.id).is_some();
        let has_provider = local.provider(&next.id).is_some();
        let wait = next.key.is_some() || !next.edit;
        if !wait || has_integration || has_provider || attempt >= RETRIES {
            finish_pending(local, next.clone(), has_integration);
            return;
        }
        let weak = Rc::downgrade(local);
        let later = next.clone();
        local.app.spawn(
            async {
                tokio::time::sleep(RETRY_DELAY).await;
            },
            move |_, _| {
                if let Some(local) = weak.upgrade() {
                    refresh_and_wait(local, later.clone(), attempt + 1);
                }
            },
        );
    });
}

fn finish_pending(local: &Rc<Local>, pending: Pending, has_integration: bool) {
    if local.provider_generation.get() != pending.generation {
        return;
    }
    let Some(key) = pending.key.clone() else {
        complete_success(local, &pending);
        return;
    };
    if has_integration {
        let local_key = local.clone();
        let pending_key = pending.clone();
        let key_for_fallback = key.clone();
        crate::dialogs::integration::connect_key(local, IntegrationID(pending.id.clone()), key, move |result| {
            if local_key.provider_generation.get() != pending_key.generation {
                return;
            }
            match result {
                Ok(()) => {
                    if let Err(error) = remove_config_api_key(&local_key, &pending_key.id) {
                        log::warn!("provider config key cleanup: {error}");
                    }
                    let pending_done = pending_key.clone();
                    refresh_catalogs_then(&local_key, move |local| {
                        if local.provider_generation.get() == pending_done.generation {
                            complete_success(local, &pending_done);
                        }
                    });
                }
                Err(error) => {
                    log::warn!("provider key connect: {error}");
                    fallback_key(&local_key, pending_key, key_for_fallback);
                }
            }
        });
        return;
    }
    fallback_key(local, pending, key);
}

fn fallback_key(local: &Rc<Local>, pending: Pending, key: String) {
    if let Err(error) = write_config_api_key(local, &pending.id, &key) {
        if local.provider_generation.get() == pending.generation {
            if local.dialogs.key().as_deref() == Some("provider.save") {
                local.dialogs.clear();
            }
            local.toasts.show(ToastOptions::new(
                Variant::Error,
                format!("Could not save the API key for {}: {error}", pending.name),
            ));
        }
        return;
    }
    let client = local.client.clone();
    let weak = Rc::downgrade(local);
    local.app.spawn(
        async move {
            let _ = client.location_reload().await;
        },
        move |_, _| {
            if let Some(local) = weak.upgrade() {
                if local.provider_generation.get() != pending.generation {
                    return;
                }
                let done = pending.clone();
                refresh_catalogs_then(&local, move |local| {
                    if local.provider_generation.get() == done.generation {
                        complete_success(local, &done);
                    }
                });
            }
        },
    );
}

fn complete_success(local: &Rc<Local>, pending: &Pending) {
    if local.provider_generation.get() != pending.generation {
        return;
    }
    if local.dialogs.key().as_deref() == Some("provider.save") {
        local.dialogs.clear();
    }
    let message = if pending.edit {
        format!("Updated provider {}", pending.name)
    } else {
        format!("Added provider {}", pending.name)
    };
    let mut toast = ToastOptions::new(Variant::Success, message);
    if !pending.edit {
        let weak = Rc::downgrade(local);
        let id = pending.id.clone();
        toast = toast.action("Open model picker", move || {
            if let Some(local) = weak.upgrade() {
                crate::dialogs::model::show(&local, Some(id.clone()));
            }
        });
    }
    local.toasts.show(toast);
}

fn has_path(root: &Value, path: &[&str]) -> bool {
    path.iter().try_fold(root, |value, key| value.get(*key)).is_some()
}

fn remove_config_api_key(local: &Local, id: &str) -> Result<bool, String> {
    let dir = local.config_dir()?;
    let file = config_file_path(&dir);
    let Ok(text) = fs::read_to_string(&file) else { return Ok(false) };
    if jsonc::parse(&text).is_none() {
        return Ok(false);
    }
    let paths: [Vec<Segment>; 6] = [
        vec![key_segment("providers"), key_segment(id), key_segment("settings"), key_segment("apiKey")],
        vec![key_segment("provider"), key_segment(id), key_segment("options"), key_segment("apiKey")],
        vec![key_segment("provider"), key_segment(id), key_segment("settings"), key_segment("apiKey")],
        vec![key_segment("provider"), key_segment(id), key_segment("apiKey")],
        vec![key_segment("providers"), key_segment(id), key_segment("settings"), key_segment("api_key")],
        vec![key_segment("providers"), key_segment(id), key_segment("settings"), key_segment("key")],
    ];
    let mut updated = text;
    let mut changed = false;
    for path in paths {
        let Some(root) = jsonc::parse(&updated) else { break };
        let keys: Vec<&str> = path
            .iter()
            .filter_map(|segment| match segment {
                Segment::Key(key) => Some(key.as_str()),
                Segment::Index(_) => None,
            })
            .collect();
        if keys.len() == path.len() && has_path(&root, &keys) {
            updated = modify_json(&updated, &path, None)?;
            changed = true;
        }
    }
    if changed {
        write_config(&file, &updated)?;
    }
    Ok(changed)
}

fn write_config_api_key(local: &Local, id: &str, key: &str) -> Result<(), String> {
    let (file, text) = read_config(local)?;
    let root = jsonc::parse(&text).ok_or_else(|| format!("{} is not valid JSON", file.display()))?;
    let canonical = root.get("providers").and_then(Value::as_object).is_some_and(|map| map.contains_key(id));
    let legacy = !canonical && root.get("provider").and_then(Value::as_object).is_some_and(|map| map.contains_key(id));
    let path = if legacy {
        vec![key_segment("provider"), key_segment(id), key_segment("options"), key_segment("apiKey")]
    } else {
        vec![key_segment("providers"), key_segment(id), key_segment("settings"), key_segment("apiKey")]
    };
    let updated = modify_json(&text, &path, Some(&Value::String(key.to_owned())))?;
    write_config(&file, &updated)
}

#[cfg(test)]
mod catalog_tests {
    use super::*;

    #[test]
    fn parses_openai_model_list_and_apix_model_info() {
        let openai = json!({
            "object": "list",
            "data": [
                { "id": "auto", "object": "model" },
                { "id": "4/glm-5.3-flash", "object": "model", "context_length": 1000000 }
            ]
        });
        let parsed = parse_models_json(&openai);
        assert_eq!(parsed.len(), 2);
        let glm = parsed.iter().find(|(id, _)| id == "4/glm-5.3-flash").unwrap();
        assert_eq!(glm.1["limit"]["context"], 1_000_000.0);

        let apix_entry = json!({
            "id": "2/kimi-k3",
            "provider": "2",
            "context": 200000,
            "max_output_tokens": 65536,
            "input_modalities": ["text", "image"],
            "output_modalities": ["text"],
            "supports_tools": true,
            "input_price_per_mtok": 0.15,
            "output_price_per_mtok": 0.5,
            "protocols": { "openai_chat": "native" }
        });
        let config = catalog_model_config("2/kimi-k3", &apix_entry);
        assert_eq!(config["limit"]["context"], 200000.0);
        assert_eq!(config["limit"]["output"], 65536.0);
        assert_eq!(config["tool_call"], true);
        assert_eq!(config["modalities"]["input"][1], "image");
        assert_eq!(config["cost"]["input"], 0.15);
        assert_eq!(config["name"], "2/kimi-k3");
        // Reasoning models get the documented ApiX effort levels.
        let reasoner = catalog_model_config("2/r", &json!({ "id": "2/r", "reasoning": true }));
        for variant in ["default", "low", "medium", "high"] {
            assert!(reasoner["variants"].get(variant).is_some(), "{variant}");
        }
        // The model-info URL maps both the documented host and its mirrors.
        assert_eq!(
            apix_models_info_url("https://apixx.playersito.cat/v1").as_deref(),
            Some("https://apixx.playersito.cat/apix/models/info")
        );
        assert_eq!(
            apix_models_info_url("https://vipp.apixx.playersito.cat/v1").as_deref(),
            Some("https://vipp.apixx.playersito.cat/apix/models/info")
        );
        assert_eq!(apix_models_info_url("https://api.example.com/v1"), None);
    }

    #[test]
    fn fetch_merge_keeps_hand_written_variants_and_metadata_is_refreshed() {
        let old = json!({
            "name": "Custom name",
            "reasoning": true,
            "variants": { "max": { "thinking": "max" } },
            "limit": { "context": 1000 }
        });
        let fresh = json!({
            "name": "2/r",
            "reasoning": true,
            "limit": { "context": 200000, "output": 32000 },
            "variants": { "low": { "thinking": "low" } }
        });
        let merged = merge_model_config(old, &fresh);
        assert_eq!(merged["limit"]["context"], 200000.0);
        assert_eq!(merged["variants"]["max"]["thinking"], "max");
        assert!(merged["variants"].get("low").is_none());
    }
}

fn remove_custom_config(local: &Local, id: &str) -> Result<bool, String> {
    let dir = local.config_dir()?;
    let file = config_file_path(&dir);
    let text = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("Could not read {}: {error}", file.display())),
    };
    let root = jsonc::parse(&text).ok_or_else(|| format!("{} is not valid JSON", file.display()))?;
    let mut updated = text;
    let mut changed = false;
    if root.get("providers").and_then(Value::as_object).is_some_and(|map| map.contains_key(id)) {
        updated = modify_json(&updated, &[key_segment("providers"), key_segment(id)], None)?;
        changed = true;
    }
    let root = jsonc::parse(&updated).ok_or_else(|| "Could not parse updated config".to_owned())?;
    if root.get("provider").and_then(Value::as_object).is_some_and(|map| map.contains_key(id)) {
        updated = modify_json(&updated, &[key_segment("provider"), key_segment(id)], None)?;
        changed = true;
    }
    if changed {
        write_config(&file, &updated)?;
    }
    Ok(changed)
}
