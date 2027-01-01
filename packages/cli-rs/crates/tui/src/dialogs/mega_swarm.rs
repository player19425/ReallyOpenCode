//! Mega Swarm controls: mouse-friendly toggle, one-click presets, and cyclic limit fields.
//!
//! Every row is clickable. Clicking a preset applies it; clicking a limit cycles through common values
//! (`5 → 16 → 64 → 256 → 1024 → unlimited`) without reducing any capacity when only toggling Mega Swarm.

use opencode_tui_ui::select::{Choice, Detail};

use crate::features::ro_settings::MegaSwarmSettings;
use crate::prelude::*;

const CHILD_VALUES: &[u32] = &[5, 16, 64, 256, 1024, 0];
const ACTIVE_VALUES: &[u32] = &[5, 16, 64, 256, 1024, 0];
const DEPTH_VALUES: &[u32] = &[1, 3, 5, 10, 64];

fn label(value: u32) -> String {
    if value == 0 { "unlimited".to_owned() } else { value.to_string() }
}

fn cycle(values: &[u32], current: u32) -> u32 {
    match values.iter().position(|value| *value == current) {
        Some(index) => values[(index + 1) % values.len()],
        None => values[0],
    }
}

fn set(tui: &Tui, path: &[&str], value: u32) {
    if let Err(error) = tui.ro.set(tui, path, json!(value)) {
        tui.toasts.error(format!("Failed to save Mega Swarm settings: {error}"));
    }
}

fn row(title: impl Into<String>, value: &str, current: impl Into<String>, description: impl Into<String>) -> SelectOption<String> {
    let mut option = SelectOption::new(title, value.to_owned()).category("Mega Swarm");
    option.choice = Some(Choice { value: current.into(), open: false });
    option.detail = Some(Detail::Text(description.into()));
    option.search_text = Some(format!("{value} {}", option.title));
    option
}

/// Opens the clickable Mega Swarm panel in place of any open dialog.
pub fn show(tui: &Tui) {
    let settings = tui.ro.settings().mega_swarm;
    let rows = vec![
        row(
            "Mega Swarm",
            "enabled",
            if settings.enabled { "on" } else { "off" },
            "Click to turn nested subagents on or off; enabling never lowers configured limits",
        ),
        row(
            "Preset: Small",
            "preset:small",
            "5 / 5 / 3",
            "5 children · 5 active · depth 3 — click to apply",
        ),
        row(
            "Preset: Medium",
            "preset:medium",
            "64 / 64 / 3",
            "64 children · 64 active · depth 3 — click to apply",
        ),
        row(
            "Preset: Large",
            "preset:large",
            "256 / 256 / 5",
            "256 children · 256 active · depth 5 — click to apply",
        ),
        row(
            "Preset: Unlimited",
            "preset:unlimited",
            "∞ / ∞ / 3",
            "No swarm cap on children or active subagents · depth 3 — click to apply",
        ),
        row(
            "Max subagents per session",
            "max_children",
            label(settings.max_children),
            "Click to cycle 5 → 16 → 64 → 256 → 1024 → unlimited",
        ),
        row(
            "Max active subagents",
            "max_active",
            label(settings.max_active),
            "Click to cycle 5 → 16 → 64 → 256 → 1024 → unlimited",
        ),
        row(
            "Max chain depth",
            "max_depth",
            label(settings.max_depth),
            "Click to cycle 1 → 3 → 5 → 10 → 64 (1 = root → child)",
        ),
        row(
            "Reset to defaults",
            "reset",
            "defaults",
            "64 children · 64 active · depth 3 (keeps the enabled state) — click to apply",
        ),
    ];
    crate::dialogs::ro_tools::open_select(
        tui,
        "Mega Swarm",
        Some("Click any control to change it. All changes save to reallyopencode.json; close with Esc.".into()),
        rows,
        |tui, option| {
            let current = tui.ro.settings().mega_swarm;
            let message = match option.value.as_str() {
                "enabled" => {
                    let next = !current.enabled;
                    if let Err(error) = tui.ro.set(tui, &["mega_swarm", "enabled"], json!(next)) {
                        let message = format!("Failed to save Mega Swarm settings: {error}");
                        tui.toasts.error(message.clone());
                        message
                    } else {
                        if next { "Mega Swarm enabled" } else { "Mega Swarm disabled" }.to_owned()
                    }
                }
                "preset:small" => apply(tui, 5, 5, 3, "Mega Swarm preset: Small"),
                "preset:medium" => apply(tui, 64, 64, 3, "Mega Swarm preset: Medium"),
                "preset:large" => apply(tui, 256, 256, 5, "Mega Swarm preset: Large"),
                "preset:unlimited" => apply(tui, 0, 0, 3, "Mega Swarm preset: Unlimited"),
                "max_children" => {
                    let next = cycle(CHILD_VALUES, current.max_children);
                    set(tui, &["mega_swarm", "max_children"], next);
                    format!("Max subagents: {}", label(next))
                }
                "max_active" => {
                    let next = cycle(ACTIVE_VALUES, current.max_active);
                    set(tui, &["mega_swarm", "max_active"], next);
                    format!("Max active: {}", label(next))
                }
                "max_depth" => {
                    let next = cycle(DEPTH_VALUES, current.max_depth);
                    set(tui, &["mega_swarm", "max_depth"], next);
                    format!("Max chain depth: {next}")
                }
                "reset" => {
                    let defaults = MegaSwarmSettings::default();
                    set(tui, &["mega_swarm", "max_children"], defaults.max_children);
                    set(tui, &["mega_swarm", "max_active"], defaults.max_active);
                    set(tui, &["mega_swarm", "max_depth"], defaults.max_depth);
                    "Mega Swarm reset to defaults".to_owned()
                }
                _ => return,
            };
            tui.toasts.show(ToastOptions::new(Variant::Info, message));
            show(tui);
        },
    );
}

fn apply(tui: &Tui, children: u32, active: u32, depth: u32, message: &str) -> String {
    set(tui, &["mega_swarm", "max_children"], children);
    set(tui, &["mega_swarm", "max_active"], active);
    set(tui, &["mega_swarm", "max_depth"], depth);
    message.to_owned()
}
