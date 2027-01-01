//! `/model-roles`: assign a chat model, a subagent model, a subagent policy and per-agent overrides.
//!
//! Values live in `reallyopencode.json` under `models`:
//! `{ "chat": "provider/model", "subagent": "provider/model", "subagent_policy": "auto",
//!    "subagent_overrides": { "explore": "provider/model" } }`.

use opencode_api::generated::AgentInfoMode;
use opencode_tui_ui::select::Choice;

use crate::dialogs::ro_tools::{open_select, toast};
use crate::prelude::*;

const POLICIES: &[&str] = &["auto", "inherit", "fixed"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelTarget {
    Chat,
    Subagent,
    Agent(String),
}

impl ModelTarget {
    fn path(&self) -> Vec<&str> {
        match self {
            Self::Chat => vec!["models", "chat"],
            Self::Subagent => vec!["models", "subagent"],
            Self::Agent(id) => vec!["models", "subagent_overrides", id.as_str()],
        }
    }

    fn title(&self) -> String {
        match self {
            Self::Chat => "Chat model".to_owned(),
            Self::Subagent => "Subagent model".to_owned(),
            Self::Agent(id) => format!("Subagent · {id}"),
        }
    }

    fn empty_label(&self) -> &'static str {
        match self {
            Self::Chat => "Default (server model)",
            Self::Subagent | Self::Agent(_) => "Inherit / default",
        }
    }
}

pub fn policy_label(policy: &str) -> &'static str {
    match policy.trim().to_ascii_lowercase().as_str() {
        "inherit" => "inherit (same as chat)",
        "fixed" => "fixed (configured subagent model)",
        _ => "auto (main agent may choose)",
    }
}

pub fn show(tui: &Tui) {
    let settings = tui.ro.settings().models;
    let agents = subagent_agents(tui);
    let chat = model_label(&settings.chat, "Default (server model)");
    let subagent = model_label(&settings.subagent, "Inherit / default");
    let mut rows = vec![
        row(
            format!("Chat model · {chat}"),
            "chat",
            chat.clone(),
            "Model for new top-level chats. Empty uses the server/default model; existing chats keep their model.",
        ),
        row(
            format!("Subagent model · {subagent}"),
            "subagent",
            subagent.clone(),
            "Default model for subagents. Used by auto/fixed policies; empty inherits the parent or agent config.",
        ),
        row(
            format!("Subagent policy · {}", policy_label(settings.policy())),
            "policy",
            policy_label(settings.policy()),
            "Click to cycle: auto (agent can pass model) → inherit (always same as chat) → fixed (always Subagent model).",
        ),
    ];
    for agent in &agents {
        let current = model_label(&settings.override_for(agent), "Inherit / policy default");
        rows.push(row(
            format!("Subagent · {agent} · {current}"),
            format!("agent:{agent}"),
            current.clone(),
            format!("Model override only for the {agent} subagent. Click to choose a model or clear it."),
        ));
    }
    let mut reset = SelectOption::new("↺ Reset all model assignments", "reset".to_owned()).category("Models");
    reset.description =
        Some("Return chat and subagent models to defaults, policy to auto and clear per-agent overrides".into());
    rows.push(reset);
    let description = Some(format!(
        "Chat: {chat} · Subagent: {subagent} · Policy: {}\nChanges save to reallyopencode.json · click any row to edit · Esc closes",
        policy_label(settings.policy())
    ));
    open_select(tui, "Models & subagents", description, rows, |tui, option| {
        match option.value.as_str() {
            "chat" => pick(tui, ModelTarget::Chat, back_to_panel()),
            "subagent" => pick(tui, ModelTarget::Subagent, back_to_panel()),
            "policy" => {
                let settings = tui.ro.settings().models;
                let current = settings.policy().to_owned();
                let index = POLICIES.iter().position(|policy| *policy == current).unwrap_or(0);
                let next = POLICIES[(index + 1) % POLICIES.len()];
                if let Err(error) = tui.ro.set(tui, &["models", "subagent_policy"], json!(next)) {
                    toast(tui, Variant::Error, format!("Could not save: {error}"));
                } else {
                    toast(tui, Variant::Info, format!("Subagent policy: {}", policy_label(next)));
                }
                show(tui);
            }
            "reset" => {
                let result = [
                    tui.ro.set(tui, &["models", "chat"], json!("")),
                    tui.ro.set(tui, &["models", "subagent"], json!("")),
                    tui.ro.set(tui, &["models", "subagent_policy"], json!("auto")),
                    tui.ro.set(tui, &["models", "subagent_overrides"], json!({})),
                ]
                .into_iter()
                .collect::<Result<Vec<_>, _>>();
                match result {
                    Ok(_) => toast(tui, Variant::Info, "Model assignments reset"),
                    Err(error) => toast(tui, Variant::Error, format!("Could not save: {error}")),
                }
                show(tui);
            }
            value => {
                if let Some(agent) = value.strip_prefix("agent:") {
                    pick(tui, ModelTarget::Agent(agent.to_owned()), back_to_panel());
                }
            }
        }
    });
}

fn row(
    title: impl Into<String>,
    value: impl Into<String>,
    current: impl Into<String>,
    description: impl Into<String>,
) -> SelectOption<String> {
    let mut option = SelectOption::new(title, value.into()).category("Models");
    option.choice = Some(Choice { value: current.into(), open: true });
    option.description = Some(description.into());
    option
}

fn model_label(value: &str, empty: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() { empty.to_owned() } else { trimmed.to_owned() }
}

fn back_to_panel() -> Option<Rc<dyn Fn(&Tui)>> {
    Some(Rc::new(|tui: &Tui| show(tui)))
}

/// Subagent agents known by the current catalog, with built-ins as a fallback for empty headless catalogs.
pub fn subagent_agents(tui: &Tui) -> Vec<String> {
    let mut agents: Vec<String> = tui
        .local
        .agents()
        .into_iter()
        .filter(|agent| matches!(agent.mode, AgentInfoMode::Subagent))
        .map(|agent| agent.id.0)
        .filter(|id| !id.trim().is_empty())
        .collect();
    for fallback in ["general", "explore"] {
        if !agents.iter().any(|agent| agent == fallback) {
            agents.push(fallback.to_owned());
        }
    }
    agents.sort();
    agents.dedup();
    agents
}

pub fn pick(tui: &Tui, target: ModelTarget, back: Option<Rc<dyn Fn(&Tui)>>) {
    let current = match &target {
        ModelTarget::Chat => tui.ro.settings().models.chat,
        ModelTarget::Subagent => tui.ro.settings().models.subagent,
        ModelTarget::Agent(agent) => tui.ro.settings().models.override_for(agent),
    };
    let provider_names: HashMap<String, String> = tui.local.providers(|providers| {
        providers
            .iter()
            .map(|provider| (provider.id.0.clone(), provider.name.clone()))
            .collect()
    });
    let mut rows = vec![SelectOption::new(
        format!("↺ {}", target.empty_label()),
        String::new(),
    )
    .category("Default")
    .description("Clear this assignment")];
    let models = tui.local.models(|models| {
        models
            .iter()
            .map(|model| {
                let provider_id = model.provider_id.0.clone();
                let provider_name =
                    provider_names.get(&provider_id).cloned().unwrap_or_else(|| provider_id.clone());
                let reference = format!("{provider_id}/{}", model.id);
                let label = if model.name.trim().is_empty() { model.id.clone() } else { model.name.clone() };
                (provider_name, reference, model.id.clone(), label)
            })
            .collect::<Vec<_>>()
    });
    for (provider_name, reference, model_id, label) in models {
        let mut option = SelectOption::new(label, reference.clone()).category(provider_name);
        option.description = Some(format!(
            "{}{}",
            model_id,
            if reference == current { " · selected" } else { "" }
        ));
        rows.push(option);
    }
    let path: Vec<String> = target.path().into_iter().map(str::to_owned).collect();
    let title = format!("{} — choose model", target.title());
    let back_for_select = back.clone();
    open_select(
        tui,
        title,
        Some("Search by model or provider; the first row clears the assignment.".into()),
        rows,
        move |tui, option| {
            let path: Vec<&str> = path.iter().map(String::as_str).collect();
            if let Err(error) = tui.ro.set(tui, &path, json!(option.value)) {
                toast(tui, Variant::Error, format!("Could not save: {error}"));
            } else {
                toast(
                    tui,
                    Variant::Info,
                    if option.value.is_empty() {
                        "Model reset".to_owned()
                    } else {
                        format!("Model: {}", option.value)
                    },
                );
            }
            if let Some(back) = &back_for_select {
                back(tui);
            }
        },
    );
}
