//! `/modelmenu`: per-model and global request overrides (temperature, top_p, max tokens, custom system prompt).
//! Saved to `reallyopencode.model_menu` in `reallyopencode.json`; the native server reads it live.

use opencode_tui_ui::prompt::{PromptProps, prompt};
use serde_json::{Value, json};

use crate::features::ro_settings::{ModelMenuEntry, ModelMenuSettings, position_label};
use crate::prelude::*;

use super::ro_tools::{open_select, toast};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    Global,
    Model(String),
}

impl Target {
    fn model(&self) -> Option<&str> {
        match self {
            Self::Global => None,
            Self::Model(key) => Some(key.as_str()),
        }
    }

    fn title(&self) -> String {
        match self {
            Self::Global => "Global defaults (all models)".to_owned(),
            Self::Model(key) => format!("Model · {key}"),
        }
    }
}

#[derive(Clone, Copy)]
enum NumberField {
    Temperature,
    TopP,
    MaxTokens,
}

impl NumberField {
    fn key(self) -> &'static str {
        match self {
            Self::Temperature => "temperature",
            Self::TopP => "top_p",
            Self::MaxTokens => "max_tokens",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Temperature => "Temperature",
            Self::TopP => "Top P",
            Self::MaxTokens => "Max output tokens",
        }
    }

    fn help(self) -> &'static str {
        match self {
            Self::Temperature => "Sampling temperature from 0 to 2 (0 = focused, 2 = varied). Empty uses the model default (or the global value for a model entry).",
            Self::TopP => "Nucleus sampling from 0 to 1. Empty uses the model default (or the global value for a model entry).",
            Self::MaxTokens => "Maximum output tokens for one reply (1–10000000). Empty uses the model/server default.",
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            Self::Temperature => "e.g. 0.7  (empty = default)",
            Self::TopP => "e.g. 0.95  (empty = default)",
            Self::MaxTokens => "e.g. 8192  (empty = default)",
        }
    }

    fn current(self, entry: &ModelMenuEntry) -> String {
        match self {
            Self::Temperature => entry.temperature.map(format_number).unwrap_or_default(),
            Self::TopP => entry.top_p.map(format_number).unwrap_or_default(),
            Self::MaxTokens => entry.max_tokens.map(|value| value.to_string()).unwrap_or_default(),
        }
    }

    fn display(self, entry: &ModelMenuEntry, global: &ModelMenuEntry, target: &Target) -> String {
        let value = self.current(entry);
        if !value.is_empty() {
            return value;
        }
        if matches!(target, Target::Model(_)) {
            let inherited = self.current(global);
            if !inherited.is_empty() {
                return format!("inherit global {inherited}");
            }
        }
        "default".to_owned()
    }

    fn save_value(self, text: &str) -> Result<Value, String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(Value::Null);
        }
        match self {
            Self::Temperature | Self::TopP => {
                let value: f64 = text.parse().map_err(|_| "Enter a number, for example 0.7".to_owned())?;
                if !value.is_finite() {
                    return Err("Enter a finite number".to_owned());
                }
                let (min, max) = if matches!(self, Self::Temperature) { (0.0, 2.0) } else { (0.0, 1.0) };
                if value < min || value > max {
                    return Err(format!("Value must be between {min} and {max}"));
                }
                Ok(json!(value))
            }
            Self::MaxTokens => {
                let value: u64 = text.parse().map_err(|_| "Enter a whole number, for example 8192".to_owned())?;
                if !(1..=10_000_000).contains(&value) {
                    return Err("Value must be between 1 and 10000000".to_owned());
                }
                Ok(json!(value))
            }
        }
    }
}

fn format_number(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        let text = format!("{value:.3}");
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

fn entry(tui: &Tui, target: &Target) -> ModelMenuEntry {
    tui.ro
        .settings()
        .model_menu
        .entry(target.model())
}

fn save_field(tui: &Tui, target: &Target, field: &str, value: Value) -> Result<(), String> {
    match target {
        Target::Global => tui.ro.set(tui, &["model_menu", "global", field], value),
        Target::Model(key) => tui.ro.set(tui, &["model_menu", "models", key.as_str(), field], value),
    }
}

fn prompt_preview(entry: &ModelMenuEntry) -> String {
    let Some(text) = entry.system_prompt.as_deref().map(str::trim).filter(|text| !text.is_empty()) else {
        return "(none)".to_owned();
    };
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("").trim();
    let mut preview: String = first.chars().take(42).collect();
    if first.chars().count() > 42 || lines.next().is_some() {
        preview.push('…');
    }
    format!("“{preview}”")
}

pub fn show(tui: &Tui) {
    let settings = tui.ro.settings().model_menu;
    let mut rows = vec![{
        let mut option = SelectOption::new(
            format!("Global defaults · {}", settings.global.summary()),
            "global".to_owned(),
        )
        .category("All models");
        option.description =
            Some("Temperature, top_p, max tokens and system prompt applied to every model unless a model overrides them.".into());
        option
    }];
    for (key, value) in &settings.models {
        let mut option = SelectOption::new(
            format!("Model · {key} · {}", value.summary()),
            format!("model:{key}"),
        )
        .category("Per-model overrides");
        option.description = Some(format!(
            "Overrides the fields set here (others inherit global defaults). Prompt: {}",
            prompt_preview(value)
        ));
        rows.push(option);
    }
    let mut add = SelectOption::new("＋ Add model override…", "add".to_owned()).category("Actions");
    add.description = Some("Pick a provider/model and customize its temperature, top_p, max tokens or system prompt.".into());
    rows.push(add);
    if !settings.models.is_empty() {
        let mut reset = SelectOption::new("↺ Reset all per-model overrides", "reset".to_owned()).category("Actions");
        reset.description = Some("Remove every per-model entry; global defaults stay.".into());
        rows.push(reset);
    }
    let description = Some(
        "Per-model request settings saved to reallyopencode.json · Temperature, Top P, max tokens and custom system prompt (before / middle / after / replace OpenCode's prompt) · Click a row to edit · Esc closes"
            .to_owned(),
    );
    open_select(tui, "Model menu — temperature & system prompt", description, rows, |tui, option| {
        match option.value.as_str() {
            "global" => show_editor(tui, Target::Global),
            "add" => pick_model(tui),
            "reset" => {
                match tui.ro.set(tui, &["model_menu", "models"], json!({})) {
                    Ok(()) => toast(tui, Variant::Info, "Per-model overrides reset"),
                    Err(error) => toast(tui, Variant::Error, format!("Could not save: {error}")),
                }
                show(tui);
            }
            value => {
                if let Some(key) = value.strip_prefix("model:") {
                    show_editor(tui, Target::Model(key.to_owned()));
                }
            }
        }
    });
}

fn pick_model(tui: &Tui) {
    let provider_names: HashMap<String, String> = tui.local.providers(|providers| {
        providers.iter().map(|provider| (provider.id.0.clone(), provider.name.clone())).collect()
    });
    let models = tui.local.models(|models| {
        models
            .iter()
            .map(|model| {
                let provider_id = model.provider_id.0.clone();
                let provider_name = provider_names.get(&provider_id).cloned().unwrap_or_else(|| provider_id.clone());
                let reference = format!("{provider_id}/{}", model.id);
                let label = if model.name.trim().is_empty() { model.id.clone() } else { model.name.clone() };
                (provider_name, reference, model.id.clone(), label)
            })
            .collect::<Vec<_>>()
    });
    let mut rows = vec![SelectOption::new("← Back", String::new()).category("Navigation")];
    for (provider_name, reference, model_id, label) in models {
        let mut option = SelectOption::new(label, reference.clone()).category(provider_name);
        option.description = Some(model_id);
        rows.push(option);
    }
    if rows.len() == 1 {
        toast(tui, Variant::Warning, "No models available yet; open /models first");
        show(tui);
        return;
    }
    open_select(
        tui,
        "Choose model for /modelmenu",
        Some("Search by model or provider. Customize this model's temperature and system prompt.".into()),
        rows,
        |tui, option| {
            if option.value.is_empty() {
                show(tui);
            } else {
                show_editor(tui, Target::Model(option.value));
            }
        },
    );
}

fn show_editor(tui: &Tui, target: Target) {
    let settings: ModelMenuSettings = tui.ro.settings().model_menu;
    let current = settings.entry(target.model());
    let global = settings.global.clone();
    let mut rows = Vec::new();
    for field in [NumberField::Temperature, NumberField::TopP, NumberField::MaxTokens] {
        let mut option = SelectOption::new(
            format!("{} · {}", field.title(), field.display(&current, &global, &target)),
            field.key().to_owned(),
        )
        .category("Request parameters");
        option.description = Some(field.help().into());
        rows.push(option);
    }
    let mut prompt_row = SelectOption::new(
        format!("System prompt · {}", prompt_preview(&current)),
        "prompt".to_owned(),
    )
    .category("System prompt");
    prompt_row.description = Some(
        "Custom system prompt for this scope. Click to edit multiline (Ctrl+S saves, Esc goes back, empty clears)."
            .into(),
    );
    rows.push(prompt_row);
    let position = current.position();
    let mut position_row = SelectOption::new(
        format!("System prompt placement · {}", position_label(position)),
        "position".to_owned(),
    )
    .category("System prompt");
    position_row.description = Some(
        "Where the custom prompt goes: after OpenCode's prompt (default), middle (between OpenCode's prompt and the agent instructions), before OpenCode's prompt, or replace OpenCode's prompt entirely."
            .into(),
    );
    rows.push(position_row);
    let mut reset = SelectOption::new("↺ Reset this scope", "reset".to_owned()).category("Actions");
    reset.description = Some(match &target {
        Target::Global => "Clear global temperature, top_p, max tokens and system prompt.".into(),
        Target::Model(_) => "Remove this model's override so it inherits the global defaults/model defaults.".into(),
    });
    rows.push(reset);
    rows.push(SelectOption::new("← Back to model menu", "back".to_owned()).category("Navigation"));

    let description = match &target {
        Target::Global => "Applies to all models unless overridden by a per-model entry. Empty fields use model/server defaults.".to_owned(),
        Target::Model(_) => format!(
            "Fields left empty inherit global defaults (currently: {}) or the model/server defaults.",
            global.summary()
        ),
    };
    let title = format!("Model menu · {}", target.title());
    open_select(tui, title, Some(description), rows, move |tui, option| {
        match option.value.as_str() {
            "temperature" => edit_number(tui, target.clone(), NumberField::Temperature),
            "top_p" => edit_number(tui, target.clone(), NumberField::TopP),
            "max_tokens" => edit_number(tui, target.clone(), NumberField::MaxTokens),
            "prompt" => edit_prompt(tui, target.clone()),
            "position" => choose_position(tui, target.clone()),
            "reset" => {
                reset_scope(tui, &target);
                show_editor(tui, target.clone());
            }
            "back" => show(tui),
            _ => {}
        }
    });
}

fn edit_number(tui: &Tui, target: Target, field: NumberField) {
    let current = entry(tui, &target);
    let value = field.current(&current);
    let weak = tui.weak();
    let target_for_cancel = target.clone();
    let target_for_confirm = target.clone();
    tui.dialogs.replace(
        move |cx| {
            let title = format!("{} · {}", target.title(), field.title());
            let (weak_confirm, weak_cancel, target_for_confirm, target_for_cancel) = (
                weak.clone(),
                weak.clone(),
                target_for_confirm.clone(),
                target_for_cancel.clone(),
            );
            let (view, _) = prompt(
                cx,
                PromptProps {
                    title,
                    subtitle: Some(field.help().into()),
                    placeholder: Some(field.placeholder().into()),
                    value: Some(value.clone()),
                    on_confirm: Some(Rc::new(move |text: &str| {
                        let Some(tui) = weak_confirm.upgrade() else { return };
                        match field.save_value(text) {
                            Ok(saved) => {
                                match save_field(&tui, &target_for_confirm, field.key(), saved) {
                                    Ok(()) => toast(
                                        &tui,
                                        Variant::Info,
                                        format!("{} saved", field.title()),
                                    ),
                                    Err(error) => toast(&tui, Variant::Error, format!("Could not save: {error}")),
                                }
                                show_editor(&tui, target_for_confirm.clone());
                            }
                            Err(message) => {
                                toast(&tui, Variant::Error, message);
                                edit_number(&tui, target_for_confirm.clone(), field);
                            }
                        }
                    })),
                    on_cancel: Some(Rc::new(move || {
                        if let Some(tui) = weak_cancel.upgrade() {
                            show_editor(&tui, target_for_cancel.clone());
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

fn edit_prompt(tui: &Tui, target: Target) {
    let value = entry(tui, &target).system_prompt.unwrap_or_default();
    let weak = tui.weak();
    let target_for_cancel = target.clone();
    let target_for_confirm = target.clone();
    tui.dialogs.replace(
        move |cx| {
            let title = format!("{} · System prompt", target.title());
            let (weak_confirm, weak_cancel, target_for_confirm, target_for_cancel) = (
                weak.clone(),
                weak.clone(),
                target_for_confirm.clone(),
                target_for_cancel.clone(),
            );
            let (view, _) = prompt(
                cx,
                PromptProps {
                    title,
                    subtitle: Some("Ctrl+S saves · Esc goes back · Empty clears the custom prompt".into()),
                    placeholder: Some("You are… / Always answer with… / Extra instructions…".into()),
                    value: Some(value.clone()),
                    lines: 9,
                    on_confirm: Some(Rc::new(move |text: &str| {
                        let Some(tui) = weak_confirm.upgrade() else { return };
                        let trimmed = text.trim();
                        let saved = if trimmed.is_empty() { Value::Null } else { json!(trimmed) };
                        match save_field(&tui, &target_for_confirm, "system_prompt", saved) {
                            Ok(()) => toast(&tui, Variant::Info, "System prompt saved"),
                            Err(error) => toast(&tui, Variant::Error, format!("Could not save: {error}")),
                        }
                        show_editor(&tui, target_for_confirm.clone());
                    })),
                    on_cancel: Some(Rc::new(move || {
                        if let Some(tui) = weak_cancel.upgrade() {
                            show_editor(&tui, target_for_cancel.clone());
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

fn choose_position(tui: &Tui, target: Target) {
    let current = entry(tui, &target).position();
    let choices = [
        ("after", "After OpenCode prompt", "Append the custom prompt after OpenCode's prompt and agent instructions (default)."),
        ("middle", "Middle (between OpenCode and agent instructions)", "Insert the custom prompt between OpenCode's base prompt and the agent's instructions."),
        ("before", "Before OpenCode prompt", "Prepend the custom prompt before OpenCode's prompt and agent instructions."),
        ("replace", "Replace OpenCode prompt", "Use only the custom prompt, replacing OpenCode's prompt and agent instructions for this scope."),
    ];
    let rows = choices
        .into_iter()
        .map(|(value, label, description)| {
            let title = if value == current { format!("✓ {label}") } else { label.to_owned() };
            let mut option = SelectOption::new(title, value.to_owned()).category("Placement");
            option.description = Some(description.into());
            option
        })
        .collect();
    open_select(
        tui,
        format!("System prompt placement · {}", target.title()),
        Some("Choose where the custom system prompt is inserted. Custom prompts apply global first, then the model-specific one.".into()),
        rows,
        move |tui, option| {
            match save_field(tui, &target, "system_position", json!(option.value)) {
                Ok(()) => toast(tui, Variant::Info, format!("Placement: {}", position_label(&option.value))),
                Err(error) => toast(tui, Variant::Error, format!("Could not save: {error}")),
            }
            show_editor(tui, target.clone());
        },
    );
}

fn reset_scope(tui: &Tui, target: &Target) {
    let result = match target {
        Target::Global => tui.ro.set(tui, &["model_menu", "global"], json!({})),
        Target::Model(key) => {
            let mut models = tui.ro.settings().model_menu.models;
            models.remove(key);
            let value = serde_json::to_value(models).unwrap_or_else(|_| json!({}));
            tui.ro.set(tui, &["model_menu", "models"], value)
        }
    };
    match result {
        Ok(()) => toast(tui, Variant::Info, "Model menu settings reset"),
        Err(error) => toast(tui, Variant::Error, format!("Could not save: {error}")),
    }
}
