//! `/dubias`: Dubias model fingerprint tester (model picker, options, progress, results, exports).

use opencode_api::client::{Call, Client};
use opencode_tui_ui::prompt::{PromptProps, prompt};
use opencode_tui_ui::select::{self, Select, SelectOption, SelectProps};

use crate::dialogs::ro_tools::{call_json, open_select, toast};
use crate::prelude::*;

const DEFAULT_CHALLENGE_SIZE: u32 = 300;

pub fn show(tui: &Tui) {
    load_root(tui);
}

#[derive(Clone)]
struct Config {
    selected: Vec<(String, String)>,
    rounds: u32,
    count: u32,
    challenge_size: Option<u32>,
    api: String,
    tokenizer_probe: bool,
    concurrency: u32,
    retries: u32,
    strict: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            selected: Vec::new(),
            rounds: 1,
            count: 3,
            challenge_size: Some(DEFAULT_CHALLENGE_SIZE),
            api: "auto".into(),
            tokenizer_probe: false,
            concurrency: 3,
            retries: 1,
            strict: false,
        }
    }
}

impl Config {
    fn size_label(&self) -> String {
        match self.challenge_size {
            Some(size) => format!("{size} integers (1..355)"),
            None => "Official random (292–332)".into(),
        }
    }
    fn body(&self) -> Value {
        json!({
            "models": self.selected.iter().map(|(provider, model)| json!({
                "providerID": provider,
                "modelID": model,
            })).collect::<Vec<_>>(),
            "rounds": self.rounds,
            "count": self.count,
            "challengeSize": self.challenge_size,
            "api": self.api,
            "stream": true,
            "strict": self.strict,
            "retries": self.retries,
            "concurrency": self.concurrency,
            "timeout": 180,
            "tokenizerProbe": self.tokenizer_probe,
            "maxProbes": 20,
        })
    }
}

fn icon(prefix: Option<&str>) -> String {
    prefix.map(|value| format!("{value} ")).unwrap_or_default()
}

fn providers(catalog: &Value) -> &[Value] {
    catalog["providers"]
        .as_array()
        .map_or(&[], Vec::as_slice)
}

fn provider_models(provider: &Value) -> Vec<(String, String, bool)> {
    provider["models"]
        .as_array()
        .map(|models| {
            models
                .iter()
                .filter_map(|model| {
                    let id = model["id"].as_str()?.to_owned();
                    let name = model["name"].as_str().unwrap_or(&id).to_owned();
                    let enabled = model["enabled"].as_bool().unwrap_or(true);
                    enabled.then_some((id, name, model["free"].as_bool().unwrap_or(false)))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn reference_line(catalog: &Value) -> String {
    let reference = &catalog["reference"];
    match reference["status"].as_str() {
        Some("ready") => format!(
            "ready · {} · {} models · {}",
            reference["info"]["builtAt"].as_str().unwrap_or("?"),
            reference["info"]["models"].as_u64().unwrap_or(0),
            reference["info"]["source"].as_str().unwrap_or("?"),
        ),
        Some("error") => format!(
            "error: {}",
            reference["error"].as_str().unwrap_or("download failed")
        ),
        _ => "not downloaded (downloaded and verified with SHA-256 when the test starts)".into(),
    }
}

fn load_root(tui: &Tui) {
    let client = tui.data.client().clone();
    let weak = tui.weak();
    tui.app.spawn(
        async move {
            let catalog = call_json(
                &client,
                "GET",
                "/api/experimental/dubias/catalog".to_owned(),
                None,
            )
            .await;
            let runs = call_json(
                &client,
                "GET",
                "/api/experimental/dubias/runs".to_owned(),
                None,
            )
            .await;
            (catalog, runs)
        },
        move |_, result| {
            let Some(tui) = weak.upgrade() else { return };
            match result {
                (Ok(catalog), runs) => {
                    let catalog = catalog["data"].clone();
                    let runs = runs
                        .ok()
                        .and_then(|value| value["data"].as_array().cloned())
                        .unwrap_or_default();
                    menu(&tui, catalog, runs);
                }
                (Err(error), _) => toast(&tui, Variant::Error, format!("Dubias: {error}")),
            }
        },
    );
}

fn menu(tui: &Tui, catalog: Value, runs: Vec<Value>) {
    let reference = reference_line(&catalog);
    let mut fresh = SelectOption::new("▶ New Dubias test", "new".to_owned())
        .description("Step 1: choose models · Step 2: configure the test · Step 3: watch live numbers");
    fresh.category = Some("Start".into());
    let mut history = SelectOption::new(format!("📜 History ({})", runs.len()), "history".to_owned())
        .description("View previous results saved on this server");
    history.category = Some("Explore".into());
    let mut refresh = SelectOption::new(format!("📚 Dubias reference: {reference}"), "refresh".to_owned())
        .description("Refresh the official fingerprint bank (download verified with SHA-256)");
    refresh.category = Some("Data".into());
    let mut info = SelectOption::new("ℹ️ How it works", "__info".to_owned())
        .description("Asks each model for integers 1..355 and compares the pattern against the reference bank. Confidence is a probability inside that bank; use several rounds for more evidence.");
    info.category = Some("Data".into());
    let rows = vec![fresh, history, refresh, info];
    let catalog_for_click = catalog.clone();
    let runs_for_click = runs.clone();
    open_select(
        tui,
        "Dubias — model tester",
        Some(format!("Numeric model fingerprint · reference: {reference}")),
        rows,
        move |tui, option| match option.value.as_str() {
            "new" => model_picker(tui, catalog_for_click.clone(), Config::default()),
            "history" => history_list(tui, catalog_for_click.clone(), runs_for_click.clone()),
            "refresh" => refresh_reference(tui),
            _ => { let _ = &catalog_for_click; }
        },
    );
}

fn refresh_reference(tui: &Tui) {
    let client = tui.data.client().clone();
    let weak = tui.weak();
    tui.app.spawn(
        call_json(
            &client,
            "POST",
            "/api/experimental/dubias/reference/refresh".to_owned(),
            Some(json!({})),
        ),
        move |_, result| {
            let Some(tui) = weak.upgrade() else { return };
            match result {
                Ok(value) => {
                    let info = &value["data"]["info"];
                    toast(
                        &tui,
                        Variant::Info,
                        format!(
                            "Dubias reference ready: {} · {} models · sha256 {}",
                            info["builtAt"].as_str().unwrap_or("?"),
                            info["models"].as_u64().unwrap_or(0),
                            info["detectorSha256"].as_str().unwrap_or("?"),
                        ),
                    );
                    load_root(&tui);
                }
                Err(error) => toast(&tui, Variant::Error, format!("Dubias reference: {error}")),
            }
        },
    );
}

fn history_list(tui: &Tui, catalog: Value, runs: Vec<Value>) {
    if runs.is_empty() {
        toast(tui, Variant::Warning, "No Dubias tests in history");
        menu(tui, catalog, runs);
        return;
    }
    let rows: Vec<SelectOption<String>> = runs
        .iter()
        .filter_map(|run| {
            let id = run["id"].as_str()?.to_owned();
            let status = run["status"].as_str().unwrap_or("?");
            let glyph = match status {
                "completed" => "✅",
                "failed" => "❌",
                "cancelled" => "⏹",
                _ => "⏳",
            };
            let models: Vec<String> = run["models"]
                .as_array()
                .map(|models| {
                    models
                        .iter()
                        .filter_map(|model| {
                            let label = model["label"].as_str()?;
                            let detected = model["detected"].as_str().unwrap_or("?");
                            Some(format!("{label} → {detected}"))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let title = format!(
                "{glyph} {id} · {} round(s) × {} · {status}",
                run["rounds"].as_u64().unwrap_or(1),
                run["count"].as_u64().unwrap_or(3),
            );
            let mut option = SelectOption::new(title, id);
            option.description = Some(if models.is_empty() {
                "No models".into()
            } else {
                models.join(" · ")
            });
            Some(option)
        })
        .collect();
    let catalog_for_click = catalog.clone();
    open_select(
        tui,
        "Dubias — history",
        Some("Select a test to view its results and raw responses".into()),
        rows,
        move |tui, option| load_result(tui, catalog_for_click.clone(), option.value, None),
    );
}

fn load_result(tui: &Tui, catalog: Value, id: String, fallback: Option<Value>) {
    if let Some(run) = fallback {
        show_results(tui, catalog, run);
        return;
    }
    let client = tui.data.client().clone();
    let weak = tui.weak();
    tui.app.spawn(
        call_json(
            &client,
            "GET",
            format!("/api/experimental/dubias/runs/{id}"),
            None,
        ),
        move |_, result| {
            let Some(tui) = weak.upgrade() else { return };
            match result {
                Ok(value) => show_results(&tui, catalog, value["data"].clone()),
                Err(error) => toast(&tui, Variant::Error, format!("Could not read the test: {error}")),
            }
        },
    );
}

// ---- Model picker ----------------------------------------------------------

fn model_picker(tui: &Tui, catalog: Value, config: Config) {
    let selected = config.selected.clone();
    let is_selected = |provider: &str, model: &str| {
        selected
            .iter()
            .any(|(p, m)| p == provider && m == model)
    };
    let mut rows: Vec<SelectOption<String>> = Vec::new();
    if !selected.is_empty() {
        let mut option = SelectOption::new(
            format!("✅ Continue with {} selected model(s)", selected.len()),
            "__continue".to_owned(),
        );
        option.description = Some("Configure rounds, challenge size, API format, concurrency…".into());
        rows.push(option);
    }
    for provider in providers(&catalog) {
        let provider_id = provider["id"].as_str().unwrap_or("");
        let provider_name = provider["name"].as_str().unwrap_or(provider_id);
        let models = provider_models(provider);
        if models.is_empty() {
            continue;
        }
        let all_selected = models
            .iter()
            .all(|(model_id, _, _)| is_selected(provider_id, model_id));
        let prefix = if all_selected { "✓ " } else { "" };
        let mut option = SelectOption::new(
            format!(
                "{prefix}{}All models from {provider_name} ({})",
                icon(provider["icon"].as_str()),
                models.len()
            ),
            format!("provider:{provider_id}"),
        )
        .category(format!("Provider · {provider_name}"));
        option.description = Some(format!(
            "Select or clear all models from {provider_name} in one click"
        ));
        rows.push(option);
        for (model_id, name, free) in models {
            let chosen = is_selected(provider_id, &model_id);
            let prefix = if chosen { "✓ " } else { "○ " };
            let icon_value = provider["models"]
                .as_array()
                .and_then(|list| list.iter().find(|m| m["id"].as_str() == Some(&model_id)))
                .and_then(|m| m["icon"].as_str());
            let mut option = SelectOption::new(
                format!("{prefix}{}{name}", icon(icon_value.or(provider["icon"].as_str()))),
                format!("model:{provider_id}/{model_id}"),
            )
            .category(provider_name.to_owned());
            if free {
                option.footer = Some("free".into());
            }
            option.description = Some(format!("{provider_id}/{model_id}"));
            rows.push(option);
        }
    }
    let catalog_for_click = catalog.clone();
    let config_for_click = config.clone();
    let title = if selected.is_empty() {
        "Dubias — choose models".to_owned()
    } else {
        format!("Dubias — choose models ({} selected)", selected.len())
    };
    open_select(
        tui,
        title,
        Some("Step 1 of 3 · Click a model or provider to select ○ / clear ✓; then press “Continue”.".into()),
        rows,
        move |tui, option| {
            let mut next = config_for_click.clone();
            let value = option.value.as_str();
            if value == "__continue" {
                if next.selected.is_empty() {
                    toast(tui, Variant::Warning, "Select at least one model");
                } else {
                    config_menu(tui, catalog_for_click.clone(), next);
                }
                return;
            }
            if let Some(provider_id) = value.strip_prefix("provider:") {
                let Some(provider) = providers(&catalog_for_click)
                    .iter()
                    .find(|p| p["id"].as_str() == Some(provider_id))
                else {
                    return;
                };
                let models = provider_models(provider);
                let all_selected = models
                    .iter()
                    .all(|(model_id, _, _)| next.selected.iter().any(|(p, m)| p == provider_id && m == model_id));
                if all_selected {
                    next.selected
                        .retain(|(p, _)| p.as_str() != provider_id);
                } else {
                    for (model_id, _, _) in models {
                        if !next
                            .selected
                            .iter()
                            .any(|(p, m)| p == provider_id && m == &model_id)
                        {
                            next.selected.push((provider_id.to_owned(), model_id));
                        }
                    }
                }
                model_picker(tui, catalog_for_click.clone(), next);
                return;
            }
            if let Some(reference) = value.strip_prefix("model:") {
                let Some((provider, model)) = reference.split_once('/') else {
                    return;
                };
                if let Some(index) = next
                    .selected
                    .iter()
                    .position(|(p, m)| p == provider && m == model)
                {
                    next.selected.remove(index);
                } else {
                    next.selected.push((provider.to_owned(), model.to_owned()));
                }
                model_picker(tui, catalog_for_click.clone(), next);
            }
        },
    );
}

// ---- Config menu -----------------------------------------------------------

fn config_menu(tui: &Tui, catalog: Value, config: Config) {
    let mut rows = vec![
        SelectOption::new("▶ Start test", "start".to_owned())
            .description("Run the rounds against the selected models and show progress"),
        SelectOption::new(format!("Rounds: {}", config.rounds), "rounds".to_owned())
            .footer("change")
            .description("Sequential rounds; multiple rounds compare winners and confidence"),
        SelectOption::new(
            format!("Challenge size: {}", config.size_label()),
            "size".to_owned(),
        )
        .footer("change")
        .description("Integers requested from 1 to 355 (300 by default or official random 292–332)"),
        SelectOption::new(format!("API format: {}", config.api), "api".to_owned())
            .footer("change")
            .description("auto uses the provider protocol; also chat, responses, anthropic or gemini"),
        SelectOption::new(
            format!(
                "Tokenizer probe: {}",
                if config.tokenizer_probe { "enabled" } else { "disabled" }
            ),
            "tokenizer".to_owned(),
        )
        .footer("toggle")
        .description("Optional: ~12 extra usage requests; does not change the ranking"),
        SelectOption::new(
            format!("Concurrency: {}", config.concurrency),
            "concurrency".to_owned(),
        )
        .footer("change")
        .description("Concurrent requests per round (1–3)"),
        SelectOption::new(
            format!("Samples per round: {}", config.count),
            "count".to_owned(),
        )
        .footer("change")
        .description("1–3 responses per round; calibrated confidence requires 3"),
        SelectOption::new(format!("Retries: {}", config.retries), "retries".to_owned())
            .footer("change")
            .description("Extra attempts per invalid sample (0–3)"),
        SelectOption::new(
            format!(
                "Strict mode: {}",
                if config.strict { "yes (3 complete)" } else { "no (truncate when counting)" }
            ),
            "strict".to_owned(),
        )
        .footer("toggle")
        .description("Strict mode requires 3 complete responses without truncation"),
        SelectOption::new(
            format!("Selected models: {}", config.selected.len()),
            "models".to_owned(),
        )
        .description("Back to model/provider selection"),
        SelectOption::new("← Back to menu", "back".to_owned()),
    ];
    rows[0].category = Some("Test".into());
    let catalog_for_click = catalog.clone();
    let config_for_click = config.clone();
    let description = Some(format!(
        "Step 2 of 3 · {} model(s) · {} round(s) × {} sample(s) · {}\nEach click changes one setting; press ▶ to start and watch live numbers.",
        config.selected.len(),
        config.rounds,
        config.count,
        config.size_label(),
    ));
    open_select(
        tui,
        "Dubias — configuration",
        description,
        rows,
        move |tui, option| {
            let mut next = config_for_click.clone();
            let catalog = catalog_for_click.clone();
            match option.value.as_str() {
                "start" => start_run(tui, catalog, next),
                "models" => model_picker(tui, catalog, next),
                "back" => load_root(tui),
                "rounds" => {
                    let base = next.clone();
                    choose_value(
                        tui,
                        catalog.clone(),
                        "Rounds",
                        &["1", "2", "3", "5", "10", "20"],
                        &next.rounds.to_string(),
                        move |tui, value, catalog| {
                            let mut cfg = base.clone();
                            if let Ok(rounds) = value.parse::<u32>() {
                                cfg.rounds = rounds.clamp(1, 20);
                            }
                            config_menu(tui, catalog, cfg);
                        },
                    );
                }
                "size" => choose_size(tui, catalog, next),
                "api" => {
                    let base = next.clone();
                    choose_value(
                        tui,
                        catalog.clone(),
                        "API format",
                        &["auto", "chat", "responses", "anthropic", "gemini"],
                        &next.api,
                        move |tui, value, catalog| {
                            let mut cfg = base.clone();
                            cfg.api = value.to_owned();
                            config_menu(tui, catalog, cfg);
                        },
                    );
                }
                "tokenizer" => {
                    next.tokenizer_probe = !next.tokenizer_probe;
                    config_menu(tui, catalog, next);
                }
                "concurrency" => {
                    let base = next.clone();
                    choose_value(
                        tui,
                        catalog.clone(),
                        "Concurrency",
                        &["1", "2", "3"],
                        &next.concurrency.to_string(),
                        move |tui, value, catalog| {
                            let mut cfg = base.clone();
                            if let Ok(concurrency) = value.parse::<u32>() {
                                cfg.concurrency = concurrency.clamp(1, 3);
                            }
                            config_menu(tui, catalog, cfg);
                        },
                    );
                }
                "count" => {
                    let base = next.clone();
                    choose_value(
                        tui,
                        catalog.clone(),
                        "Samples per round",
                        &["1", "2", "3"],
                        &next.count.to_string(),
                        move |tui, value, catalog| {
                            let mut cfg = base.clone();
                            if let Ok(count) = value.parse::<u32>() {
                                cfg.count = count.clamp(1, 3);
                                if cfg.strict && cfg.count != 3 {
                                    cfg.strict = false;
                                }
                            }
                            config_menu(tui, catalog, cfg);
                        },
                    );
                }
                "retries" => {
                    let base = next.clone();
                    choose_value(
                        tui,
                        catalog.clone(),
                        "Retries",
                        &["0", "1", "2", "3"],
                        &next.retries.to_string(),
                        move |tui, value, catalog| {
                            let mut cfg = base.clone();
                            if let Ok(retries) = value.parse::<u32>() {
                                cfg.retries = retries.clamp(0, 3);
                            }
                            config_menu(tui, catalog, cfg);
                        },
                    );
                }
                "strict" => {
                    next.strict = !next.strict;
                    if next.strict {
                        next.count = 3;
                    }
                    config_menu(tui, catalog, next);
                }
                _ => {}
            }
        },
    );
}

fn choose_value(
    tui: &Tui,
    catalog: Value,
    title: &'static str,
    values: &'static [&'static str],
    current: &str,
    on_pick: impl Fn(&Tui, &str, Value) + 'static,
) {
    let rows: Vec<SelectOption<String>> = values
        .iter()
        .map(|value| {
            let mark = if *value == current { "✓ " } else { "  " };
            SelectOption::new(format!("{mark}{value}"), (*value).to_owned())
        })
        .collect();
    let weak = tui.weak();
    let on_pick = Rc::new(on_pick);
    let catalog = catalog.clone();
    tui.dialogs.replace(
        move |cx| {
            let mut props = SelectProps::new(title, rows.clone());
            props.placeholder = Some("Search…".into());
            let (weak, on_pick, catalog) = (weak.clone(), on_pick.clone(), catalog.clone());
            props.on_select = Some(Rc::new(move |option: &SelectOption<String>| {
                if let Some(tui) = weak.upgrade() {
                    on_pick(&tui, &option.value, catalog.clone());
                }
            }));
            let (view, _) = select::select(cx, props);
            view
        },
        None,
        DialogOptions::default(),
    );
}

fn choose_size(tui: &Tui, catalog: Value, config: Config) {
    let rows = vec![
        SelectOption::new("300 integers (default)", "300".to_owned()),
        SelectOption::new("Official random (292–332)", "official".to_owned()),
        SelectOption::new("Custom (80–355)…", "custom".to_owned()),
    ];
    let config_for_click = config.clone();
    let catalog_for_click = catalog.clone();
    open_select(
        tui,
        "Challenge size",
        Some("The challenge asks for N integers from 1 to 355. The Dubias bank was sampled with 292–332; 300 is a reasonable fixed value.".into()),
        rows,
        move |tui, option| match option.value.as_str() {
            "300" => {
                let mut cfg = config_for_click.clone();
                cfg.challenge_size = Some(300);
                config_menu(tui, catalog_for_click.clone(), cfg);
            }
            "official" => {
                let mut cfg = config_for_click.clone();
                cfg.challenge_size = None;
                config_menu(tui, catalog_for_click.clone(), cfg);
            }
            "custom" => {
                let catalog = catalog_for_click.clone();
                let base = config_for_click.clone();
                let catalog_cancel = catalog_for_click.clone();
                let base_cancel = config_for_click.clone();
                open_prompt(
                    tui,
                    "Custom size (80–355)",
                    "Number of integers requested",
                    Some("300".into()),
                    move |tui, text| {
                        let Ok(size) = text.trim().parse::<u32>() else {
                            toast(tui, Variant::Error, "Enter an integer (80–355)");
                            config_menu(tui, catalog.clone(), base.clone());
                            return;
                        };
                        if !(80..=355).contains(&size) {
                            toast(tui, Variant::Error, "Size must be between 80 and 355");
                            config_menu(tui, catalog.clone(), base.clone());
                            return;
                        }
                        let mut cfg = base.clone();
                        cfg.challenge_size = Some(size);
                        config_menu(tui, catalog.clone(), cfg);
                    },
                    move |tui| {
                        config_menu(tui, catalog_cancel.clone(), base_cancel.clone());
                    },
                );
            }
            _ => {}
        },
    );
}

fn start_run(tui: &Tui, catalog: Value, config: Config) {
    if config.selected.is_empty() {
        toast(tui, Variant::Warning, "Select at least one model");
        model_picker(tui, catalog, config);
        return;
    }
    let client = tui.data.client().clone();
    let weak = tui.weak();
    let catalog_for_run = catalog.clone();
    tui.app.spawn(
        call_json(
            &client,
            "POST",
            "/api/experimental/dubias/runs".to_owned(),
            Some(config.body()),
        ),
        move |_, result| {
            let Some(tui) = weak.upgrade() else { return };
            match result {
                Ok(value) => {
                    let run = value["data"].clone();
                    let Some(id) = run["id"].as_str().map(str::to_owned) else {
                        toast(&tui, Variant::Error, "The server did not return the test id");
                        return;
                    };
                    progress(&tui, catalog_for_run.clone(), id, run);
                }
                Err(error) => toast(&tui, Variant::Error, format!("Could not start: {error}")),
            }
        },
    );
}

// ---- Progress --------------------------------------------------------------

fn progress(tui: &Tui, catalog: Value, id: String, initial: Value) {
    let state: Rc<RefCell<Value>> = Rc::new(RefCell::new(initial));
    let handle_slot: Rc<RefCell<Option<Select<String>>>> = Rc::default();
    let active = Rc::new(Cell::new(true));
    let weak = tui.weak();
    let state_outer = state.clone();
    let active_outer = active.clone();
    let handle_outer = handle_slot.clone();
    let catalog_outer = catalog.clone();
    let id_outer = id.clone();
    tui.dialogs.replace(
        move |cx| {
            let state_for_options = state_outer.clone();
            let active_for_options = active_outer.clone();
            let options: select::Options<String> = Rc::new(move |_query: &str| {
                if !active_for_options.get() {
                    return Vec::new();
                }
                progress_rows(&state_for_options.borrow())
            });
            let mut props = SelectProps::dynamic("Dubias — progress", options);
            props.description = Some("Step 3 of 3 · Live numbers (updates ~4 times/s). You can cancel at any time.".into());
            props.skip_filter = true;
            let weak = weak.clone();
            let catalog = catalog_outer.clone();
            let id = id_outer.clone();
            let state = state_outer.clone();
            let handle_slot = handle_outer.clone();
            let active = active_outer.clone();
            let active_for_select = active.clone();
            props.on_select = Some(Rc::new(move |option: &SelectOption<String>| {
                let Some(tui) = weak.upgrade() else { return };
                match option.value.as_str() {
                    "cancel" => {
                        let client = tui.data.client().clone();
                        let weak2 = tui.weak();
                        let id = id.clone();
                        tui.app.spawn(
                            call_json(
                                &client,
                                "POST",
                                format!("/api/experimental/dubias/runs/{id}/cancel"),
                                Some(json!({})),
                            ),
                            move |_, result| {
                                let Some(tui) = weak2.upgrade() else { return };
                                match result {
                                    Ok(_) => toast(&tui, Variant::Warning, "Cancelling test…"),
                                    Err(error) => toast(&tui, Variant::Error, format!("Cancel failed: {error}")),
                                }
                            },
                        );
                    }
                    "results" => {
                        active_for_select.set(false);
                        show_results(&tui, catalog.clone(), state.borrow().clone());
                    }
                    value if value.starts_with("export:") => {
                        let format = if value.ends_with("csv") { "csv" } else { "json" };
                        save_export(&tui, id.clone(), format);
                    }
                    "new" => {
                        active_for_select.set(false);
                        model_picker(&tui, catalog.clone(), Config::default());
                    }
                    "back" => {
                        active_for_select.set(false);
                        load_root(&tui);
                    }
                    _ => {}
                }
            }));
            let (view, select_handle) = select::select(cx, props);
            *handle_slot.borrow_mut() = Some(select_handle);
            let active_close = active.clone();
            cx.on_close(Disposer::new(move || {
                active_close.set(false);
            }));
            view
        },
        None,
        DialogOptions::default(),
    );
    schedule_poll(tui, catalog, id, state, handle_slot, active);
}

fn schedule_poll(
    tui: &Tui,
    catalog: Value,
    id: String,
    state: Rc<RefCell<Value>>,
    handle: Rc<RefCell<Option<Select<String>>>>,
    active: Rc<Cell<bool>>,
) {
    let weak = tui.weak();
    let catalog = catalog.clone();
    let id = id.clone();
    let state = state.clone();
    let handle = handle.clone();
    let active = active.clone();
    tui.app.set_timeout(Duration::from_millis(250), move |_| {
        let Some(tui) = weak.upgrade() else { return };
        if !active.get() {
            return;
        }
        poll_once(&tui, catalog.clone(), id.clone(), state.clone(), handle.clone(), active.clone());
    });
}

fn poll_once(
    tui: &Tui,
    catalog: Value,
    id: String,
    state: Rc<RefCell<Value>>,
    handle: Rc<RefCell<Option<Select<String>>>>,
    active: Rc<Cell<bool>>,
) {
    let client = tui.data.client().clone();
    let weak = tui.weak();
    let catalog = catalog.clone();
    let id_for_request = id.clone();
    tui.app.spawn(
        call_json(
            &client,
            "GET",
            format!("/api/experimental/dubias/runs/{id_for_request}"),
            None,
        ),
        move |_, result| {
            let Some(tui) = weak.upgrade() else { return };
            if !active.get() {
                return;
            }
            match result {
                Ok(value) => {
                    let run = value["data"].clone();
                    *state.borrow_mut() = run.clone();
                    if let Some(handle) = handle.borrow().as_ref() {
                        handle.reload();
                    }
                    let status = run["status"].as_str().unwrap_or("");
                    if status == "running" || status == "queued" {
                        schedule_poll(&tui, catalog, id, state, handle, active);
                    } else if status == "failed" {
                        toast(
                            &tui,
                            Variant::Error,
                            format!("Test failed: {}", run["error"].as_str().unwrap_or("unknown error")),
                        );
                    }
                }
                Err(error) => {
                    toast(&tui, Variant::Error, format!("Progress: {error}"));
                }
            }
        },
    );
}

fn progress_bar(percent: u32, width: usize) -> String {
    let width = width.max(8);
    let filled = ((percent.min(100) as usize * width) + 50) / 100;
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

/// Formats a compact live stream of numbers (most recent ones when the sample is already long), split in short lines.
fn live_number_lines(numbers: &[u32], per_line: usize, max_lines: usize) -> Vec<String> {
    if numbers.is_empty() {
        return Vec::new();
    }
    let take = per_line * max_lines;
    let start = numbers.len().saturating_sub(take);
    let shown = &numbers[start..];
    let mut lines: Vec<String> = shown
        .chunks(per_line)
        .map(|chunk| chunk.iter().map(u32::to_string).collect::<Vec<_>>().join(" · "))
        .collect();
    if start > 0 && !lines.is_empty() {
        lines[0] = format!("… {}", lines.remove(0));
        if max_lines > 1 && lines.len() >= max_lines {
            lines.truncate(max_lines);
        } else {
            lines.insert(0, format!("… ({start} earlier numbers)"));
            lines.truncate(max_lines);
        }
    }
    lines
}

fn progress_rows(run: &Value) -> Vec<SelectOption<String>> {
    let status = run["status"].as_str().unwrap_or("queued");
    let running = matches!(status, "queued" | "running");
    let mut rows = Vec::new();
    let mut action = |label: &str, value: &str, description: &str| {
        let mut option = SelectOption::new(label.to_owned(), value.to_owned());
        option.category = Some("Actions".into());
        option.description = Some(description.to_owned());
        rows.push(option);
    };
    if running {
        action(
            "⏹ Cancel test",
            "cancel",
            "Stops in-flight requests and keeps received responses",
        );
    } else {
        action(
            "📊 View results",
            "results",
            "Ranking, confidence, declared vs detected warning and raw responses",
        );
        action("📤 Export JSON", "export:json", "Download the complete test as JSON");
        action("📤 Export CSV", "export:csv", "Download the results table as CSV");
    }
    action("🔄 New test", "new", "Choose models and settings again");
    action("🏠 Main menu", "back", "Back to Dubias home");

    let progress = &run["progress"];
    let phase = progress["phase"].as_str().unwrap_or(status);
    let completed_samples = progress["completedSamples"].as_u64().unwrap_or(0);
    let total_samples = progress["totalSamples"].as_u64().unwrap_or(0).max(if running { 1 } else { 0 });
    let completed_models = progress["completedModels"].as_u64().unwrap_or(0);
    let total_models = progress["totalModels"].as_u64().unwrap_or(0);
    let percent = if total_samples > 0 {
        ((completed_samples.min(total_samples) * 100) / total_samples) as u32
    } else if matches!(status, "completed") {
        100
    } else {
        0
    };
    let mut summary = SelectOption::new(
        format!(
            "{} {}% · {completed_samples}/{total_samples} samples · {completed_models}/{total_models} models",
            if running { "⏳" } else if status == "completed" { "✅" } else { "⏹" },
            percent
        ),
        "__summary".to_owned(),
    );
    summary.category = Some("Summary".into());
    summary.description = Some(format!(
        "Status: {phase} · {}",
        progress_bar(percent, 28)
    ));
    rows.push(summary);
    if let Some(current) = progress["currentModel"].as_str() {
        let mut row = SelectOption::new(
            format!(
                "Now: {current} · round {}",
                progress["currentRound"].as_u64().unwrap_or(0)
            ),
            "__current".to_owned(),
        );
        row.category = Some("Summary".into());
        rows.push(row);
    }
    if let Some(error) = run["error"].as_str() {
        let mut row = SelectOption::new(format!("Error: {error}"), "__error".to_owned());
        row.category = Some("Summary".into());
        rows.push(row);
    }
    let live = progress["liveSamples"].as_array().cloned().unwrap_or_default();
    let models = run["models"].as_array().cloned().unwrap_or_default();
    for sample in &live {
        let model_index = sample["modelIndex"].as_u64().unwrap_or(0) as usize;
        let round_index = sample["roundIndex"].as_u64().unwrap_or(0) as usize;
        let sample_index = sample["sampleIndex"].as_u64().unwrap_or(0) as usize;
        let state = sample["state"].as_str().unwrap_or("waiting");
        let count = sample["count"].as_u64().unwrap_or(0);
        let expected = sample["expectedCount"].as_u64().unwrap_or(0);
        let numbers: Vec<u32> = sample["numbers"]
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_u64).map(|value| value as u32).collect())
            .unwrap_or_default();
        let glyph = match state {
            "streaming" => "●",
            "failed" | "error" => "✗",
            "complete" | "truncated" => "✓",
            _ => "○",
        };
        let label = models
            .get(model_index)
            .and_then(|model| model["label"].as_str())
            .unwrap_or("model");
        let mut option = SelectOption::new(
            format!(
                "{glyph} Sample {} · {count}/{expected} numbers · {}",
                sample_index + 1,
                match state {
                    "streaming" => "live",
                    "waiting" => "waiting…",
                    "complete" => "complete",
                    "truncated" => "truncated",
                    "failed" | "error" => "error",
                    other => other,
                }
            ),
            "__live".to_owned(),
        );
        option.category = Some("Live numbers".into());
        option.footer = Some(format!("round {}", round_index + 1));
        let mut details = vec![format!("{label} · sample {}", sample_index + 1)];
        let lines = live_number_lines(&numbers, 12, 3);
        if lines.is_empty() {
            if state == "waiting" {
                details.push("Waiting for the model's first number…".into());
            } else if let Some(error) = sample["error"].as_str() {
                details.push(format!("Error: {error}"));
            } else if let Some(text) = sample["text"].as_str().filter(|text| !text.trim().is_empty()) {
                details.push(format!("Received text: {}", text.trim()));
            }
        } else {
            details.extend(lines);
        }
        option.details = details;
        rows.push(option);
    }
    if running && live.is_empty() {
        let mut row = SelectOption::new("○ Preparing the next sample…", "__live_wait".to_owned());
        row.category = Some("Live numbers".into());
        row.description = Some("Numbers will appear here as soon as the model starts responding".into());
        rows.push(row);
    }
    for (index, model) in models.iter().enumerate() {
        let model_status = model["status"].as_str().unwrap_or("pending");
        let (glyph, text) = match model_status {
            "completed" => ("✅", "completed"),
            "failed" => ("❌", "failed"),
            "cancelled" => ("⏹", "cancelled"),
            "running" => ("⏳", "running"),
            "paused" => ("⏸", "paused"),
            _ => ("○", "pending"),
        };
        let label = model["label"].as_str().unwrap_or("model");
        let mut option = SelectOption::new(
            format!("{glyph} {label} — {text}"),
            format!("model:{index}"),
        );
        option.category = Some("Models".into());
        let mut details = Vec::new();
        if let Some(rounds) = model["rounds"].as_array() {
            for round in rounds {
                let r_status = round["status"].as_str().unwrap_or("pending");
                let r_index = round["index"].as_u64().unwrap_or(0) + 1;
                let samples = round["samples"].as_array().map_or(0, Vec::len);
                let decision = round["analysis"]["decision"].as_str().unwrap_or("-");
                let prediction = round["analysis"]["prediction_name"]
                    .as_str()
                    .or_else(|| round["error"].as_str())
                    .unwrap_or("");
                details.push(format!(
                    "Round {r_index}: {r_status} · {samples} sample(s) · {decision} {prediction}"
                ));
            }
        }
        if let Some(error) = model["error"].as_str() {
            details.push(format!("Error: {error}"));
        }
        option.details = details;
        rows.push(option);
    }
    rows
}

// ---- Results ---------------------------------------------------------------

fn show_results(tui: &Tui, catalog: Value, run: Value) {
    let mut rows: Vec<SelectOption<String>> = Vec::new();
    let models = run["models"].as_array().cloned().unwrap_or_default();
    for (index, model) in models.iter().enumerate() {
        let label = model["label"].as_str().unwrap_or("model");
        let detected = model["detectedName"]
            .as_str()
            .or_else(|| model["detectedModel"].as_str())
            .unwrap_or("no detection");
        let relation = model["declaredVsDetected"].as_str().unwrap_or("unknown");
        let (marker, relation_label) = match relation {
            "match" => ("✅", "matches"),
            "mismatch" => ("⚠️", "does not match"),
            _ => ("❓", "not compared"),
        };
        let mut option = SelectOption::new(
            format!("{marker} {label} → {detected} ({relation})"),
            format!("model:{index}"),
        );
        option.description = Some(format!(
            "Declared: {} · Detected: {detected} · {}",
            model["declaredModel"].as_str().unwrap_or("?"),
            relation_label
        ));
        let probability = model["summary"]["latestProbability"].as_f64();
        option.footer = Some(match probability {
            Some(probability) => format!("confidence {:.1}%", probability * 100.0),
            None => model["status"].as_str().unwrap_or("—").to_owned(),
        });
        option.category = Some("Models".into());
        rows.push(option);
    }
    if rows.is_empty() {
        let row = SelectOption::new("No models in this test", "__none".to_owned());
        rows.push(row);
    }
    for (title, value) in [
        ("📤 Export JSON", "export:json"),
        ("📤 Export CSV", "export:csv"),
        ("📜 History", "history"),
        ("🔄 New test", "new"),
        ("🏠 Main menu", "back"),
    ] {
        let mut option = SelectOption::new(title, value.to_owned());
        option.category = Some("Actions".into());
        rows.push(option);
    }
    let description = Some(format!(
        "Choose a model to view the ranking, rounds and raw responses. {} model(s) · {} round(s).",
        models.len(),
        run["request"]["rounds"].as_u64().unwrap_or(1),
    ));
    let catalog_for_click = catalog.clone();
    let run_for_click = run.clone();
    let id = run["id"].as_str().unwrap_or("").to_owned();
    open_select(
        tui,
        format!("Dubias — results ({id})"),
        description,
        rows,
        move |tui, option| {
            let value = option.value.as_str();
            if let Some(index) = value.strip_prefix("model:") {
                if let Ok(index) = index.parse::<usize>() {
                    show_model_result(tui, catalog_for_click.clone(), run_for_click.clone(), index);
                }
            } else if value.starts_with("export:") {
                let format = if value.ends_with("csv") { "csv" } else { "json" };
                save_export(tui, id.clone(), format);
            } else if value == "new" {
                model_picker(tui, catalog_for_click.clone(), Config::default());
            } else if value == "back" {
                load_root(tui);
            } else if value == "history" {
                let client = tui.data.client().clone();
                let weak = tui.weak();
                let catalog = catalog_for_click.clone();
                tui.app.spawn(
                    call_json(
                        &client,
                        "GET",
                        "/api/experimental/dubias/runs".to_owned(),
                        None,
                    ),
                    move |_, result| {
                        let Some(tui) = weak.upgrade() else { return };
                        let runs = result
                            .ok()
                            .and_then(|value| value["data"].as_array().cloned())
                            .unwrap_or_default();
                        history_list(&tui, catalog.clone(), runs);
                    },
                );
            }
        },
    );
}

fn round_decision(round: &Value) -> String {
    let decision = round["analysis"]["decision"].as_str();
    let prediction = round["analysis"]["prediction_name"].as_str();
    match (decision, prediction) {
        (Some(decision), Some(prediction)) => format!("{decision} · {prediction}"),
        (Some(decision), None) => decision.to_owned(),
        _ => round["error"].as_str().unwrap_or("no analysis").to_owned(),
    }
}

fn show_model_result(tui: &Tui, catalog: Value, run: Value, index: usize) {
    let Some(model) = run["models"].get(index) else {
        return;
    };
    let label = model["label"].as_str().unwrap_or("model").to_owned();
    let relation = model["declaredVsDetected"].as_str().unwrap_or("unknown").to_owned();
    let warning = model["warning"].as_str().unwrap_or("").to_owned();
    let summary = &model["summary"];
    let mut description = format!(
        "Declared: {} · Detected: {} ({relation})",
        model["declaredModel"].as_str().unwrap_or("?"),
        model["detectedName"].as_str().unwrap_or("no detection"),
    );
    if let Some(probability) = summary["latestProbability"].as_f64() {
        description.push_str(&format!(" · confidence {:.1}%", probability * 100.0));
    } else if let Some(score) = summary["latestScore"].as_f64() {
        description.push_str(&format!(" · score {score:.3}"));
    }
    if let Some(decision) = summary["latestDecision"].as_str() {
        description.push_str(&format!(" · {decision}"));
    }
    if !warning.is_empty() {
        description.push_str(&format!(" · ⚠️ {warning}"));
    }
    let mut rows: Vec<SelectOption<String>> = Vec::new();
    let rounds = model["rounds"].as_array().cloned().unwrap_or_default();
    if let Some(analysis) = rounds
        .iter()
        .rev()
        .find_map(|round| round["analysis"].as_object().map(|_| round["analysis"].clone()))
    {
        if let Some(results) = analysis["results"].as_array() {
            for (rank, result) in results.iter().take(10).enumerate() {
                let name = result["display_name"].as_str().unwrap_or("?");
                let family_name = result["family_name"].as_str().unwrap_or("");
                let mut option = SelectOption::new(
                    format!("#{} {name} ({family_name})", rank + 1),
                    format!("candidate:{rank}"),
                );
                let score = result["score"].as_f64().unwrap_or(0.0);
                let probability = result["probability"].as_f64();
                option.footer = Some(match probability {
                    Some(probability) => format!("score {score:.3} · {:.1}%", probability * 100.0),
                    None => format!("score {score:.3}"),
                });
                option.description = Some(format!("model: {}", result["model"].as_str().unwrap_or("?")));
                option.category = Some("Ranking (latest scored round)".into());
                    rows.push(option);
            }
        }
    }
    for round in &rounds {
        let round_index = round["index"].as_u64().unwrap_or(0);
        let status = round["status"].as_str().unwrap_or("?");
        let used = round["analysis"]["used_outputs"].as_u64().unwrap_or(0);
        let mut option = SelectOption::new(
            format!(
                "Round {} — {status} · {}",
                round_index + 1,
                round_decision(round)
            ),
            format!("round:{round_index}"),
        );
        let samples = round["samples"].as_array().map_or(0, Vec::len);
        option.footer = Some(format!("{used}/3 valid · {samples} sample(s)"));
        option.category = Some("Rounds".into());
        rows.push(option);
    }
    if let Some(tokenizer) = model.get("tokenizer").filter(|value| !value.is_null()) {
        let verdict = &tokenizer["verdict"];
        let kind = verdict["kind"].as_str().unwrap_or("?");
        let confidence = verdict["confidence"].as_f64().unwrap_or(0.0);
        let claim = verdict["claim"]["status"].as_str().unwrap_or("no claim");
        let mut option = SelectOption::new(
            format!(
                "Tokenizer probe: {kind} · {:.1}% · claim {claim}",
                confidence * 100.0
            ),
            "tokenizer".to_owned(),
        );
        option.description = Some(
            "Separate result from the ranking (does not change candidates or confidence)".into(),
        );
        option.category = Some("Tokenizer".into());
        rows.push(option);
    }
    for (title, value) in [
        ("📤 Export JSON", "export:json"),
        ("📤 Export CSV", "export:csv"),
        ("← Back to results", "back"),
        ("🏠 Main menu", "menu"),
    ] {
        let mut option = SelectOption::new(title, value.to_owned());
        option.category = Some("Actions".into());
        rows.push(option);
    }
    let catalog_for_click = catalog.clone();
    let run_for_click = run.clone();
    let id = run["id"].as_str().unwrap_or("").to_owned();
    open_select(
        tui,
        format!("Dubias — {label}"),
        Some(description),
        rows,
        move |tui, option| {
            let value = option.value.as_str();
            if let Some(round_index) = value.strip_prefix("round:") {
                if let Ok(round_index) = round_index.parse::<usize>() {
                    show_round(
                        tui,
                        catalog_for_click.clone(),
                        run_for_click.clone(),
                        index,
                        round_index,
                    );
                }
            } else if value == "tokenizer" {
                let report = run_for_click["models"][index]["tokenizer"].to_string();
                let title = format!("Tokenizer probe — {label}");
                let catalog_back = catalog_for_click.clone();
                let run_back = run_for_click.clone();
                text_viewer(
                    tui,
                    title,
                    Some("JSON report · click the Back row to return".into()),
                    &report,
                    move |tui| show_model_result(tui, catalog_back.clone(), run_back.clone(), index),
                );
            } else if value.starts_with("export:") {
                let format = if value.ends_with("csv") { "csv" } else { "json" };
                save_export(tui, id.clone(), format);
            } else if value == "back" {
                show_results(tui, catalog_for_click.clone(), run_for_click.clone());
            } else if value == "menu" {
                load_root(tui);
            }
        },
    );
}

fn show_round(
    tui: &Tui,
    catalog: Value,
    run: Value,
    model_index: usize,
    round_index: usize,
) {
    let Some(round) = run["models"][model_index]["rounds"].get(round_index) else {
        return;
    };
    let label = run["models"][model_index]["label"].as_str().unwrap_or("model").to_owned();
    let mut description = format!(
        "Round {} · {} · used {}/3",
        round_index + 1,
        round_decision(round),
        round["analysis"]["used_outputs"].as_u64().unwrap_or(0),
    );
    if let Some(sequence) = round["analysis"]["sequence"].as_object() {
        description.push_str(&format!(
            " · autocorr {:.3} · steps≤20 {:.1}%",
            sequence.get("autocorrelation").and_then(Value::as_f64).unwrap_or(0.0),
            sequence.get("small_step_share").and_then(Value::as_f64).unwrap_or(0.0) * 100.0,
        ));
    }
    if let Some(error) = round["error"].as_str() {
        description.push_str(&format!(" · error: {error}"));
    }
    let mut rows: Vec<SelectOption<String>> = Vec::new();
    if let Some(samples) = round["samples"].as_array() {
        for sample in samples {
            let sample_index = sample["index"].as_u64().unwrap_or(0);
            let state = sample["state"].as_str().unwrap_or("?");
            let count = sample["count"].as_u64().unwrap_or(0);
            let expected = sample["expectedCount"].as_u64().unwrap_or(0);
            let attempts = sample["attempts"].as_u64().unwrap_or(1);
            let mut option = SelectOption::new(
                format!(
                    "Sample {} — {state} · {count}/{expected} numbers · {attempts} attempt(s)",
                    sample_index + 1
                ),
                format!("raw:{sample_index}"),
            );
            option.description = Some(
                sample["error"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!(
                            "response model: {} · first byte: {} ms",
                            sample["responseModel"].as_str().unwrap_or("?"),
                            sample["firstByteMs"].as_u64().unwrap_or(0)
                        )
                    }),
            );
            option.category = Some("Raw responses".into());
            rows.push(option);
        }
    }
    if let Some(challenges) = round["challenges"].as_array() {
        for (challenge_index, challenge) in challenges.iter().enumerate() {
            let mut option = SelectOption::new(
                format!(
                    "Challenge {} — asks for {} integers",
                    challenge_index + 1,
                    challenge["expected_count"].as_u64().unwrap_or(0)
                ),
                format!("prompt:{challenge_index}"),
            );
            option.category = Some("Challenges".into());
            rows.push(option);
        }
    }
    if !round["analysis"].is_null() {
        let mut option = SelectOption::new("View JSON analysis", "analysis".to_owned());
        option.category = Some("Data".into());
        rows.push(option);
    }
    let mut back = SelectOption::new("← Back to model", "back".to_owned());
    back.category = Some("Actions".into());
    rows.push(back);

    let catalog_for_click = catalog.clone();
    let run_for_click = run.clone();
    let title = format!("Dubias — {label} · round {}", round_index + 1);
    open_select(
        tui,
        title,
        Some(description),
        rows,
        move |tui, option| {
            let value = option.value.as_str();
            if let Some(sample_index) = value.strip_prefix("raw:") {
                if let Ok(sample_index) = sample_index.parse::<usize>() {
                    let sample = &run_for_click["models"][model_index]["rounds"][round_index]["samples"]
                        [sample_index];
                    let raw = sample["rawText"].as_str().unwrap_or("(empty)").to_owned();
                    let state = sample["state"].as_str().unwrap_or("?");
                    let count = sample["count"].as_u64().unwrap_or(0);
                    let expected = sample["expectedCount"].as_u64().unwrap_or(0);
                    let attempts = sample["attempts"].as_u64().unwrap_or(1);
                    let error = sample["error"].as_str();
                    let mut description = format!(
                        "Status: {state} · {count}/{expected} numbers · {attempts} attempt(s) · click the Back row to return"
                    );
                    if let Some(error) = error {
                        description.push_str(&format!(" · error: {error}"));
                    }
                    let catalog_back = catalog_for_click.clone();
                    let run_back = run_for_click.clone();
                    text_viewer(
                        tui,
                        format!(
                            "Raw response — {label} · round {} · sample {}",
                            round_index + 1,
                            sample_index + 1
                        ),
                        Some(description),
                        &raw,
                        move |tui| show_round(tui, catalog_back.clone(), run_back.clone(), model_index, round_index),
                    );
                }
            } else if let Some(challenge_index) = value.strip_prefix("prompt:") {
                if let Ok(challenge_index) = challenge_index.parse::<usize>() {
                    let prompt_text = run_for_click["models"][model_index]["rounds"][round_index]
                        ["challenges"][challenge_index]["prompt"]
                        .as_str()
                        .unwrap_or("(empty)")
                        .to_owned();
                    let catalog_back = catalog_for_click.clone();
                    let run_back = run_for_click.clone();
                    text_viewer(
                        tui,
                        format!("Challenge {} — sent prompt", challenge_index + 1),
                        Some("Challenge prompt · click the Back row to return".into()),
                        &prompt_text,
                        move |tui| show_round(tui, catalog_back.clone(), run_back.clone(), model_index, round_index),
                    );
                }
            } else if value == "analysis" {
                let analysis = run_for_click["models"][model_index]["rounds"][round_index]
                    ["analysis"]
                    .to_string();
                let catalog_back = catalog_for_click.clone();
                let run_back = run_for_click.clone();
                text_viewer(
                    tui,
                    "Round analysis (JSON)".into(),
                    Some("Ranking, confidence and evidence · click the Back row to return".into()),
                    &analysis,
                    move |tui| show_round(tui, catalog_back.clone(), run_back.clone(), model_index, round_index),
                );
            } else if value == "back" {
                show_model_result(tui, catalog_for_click.clone(), run_for_click.clone(), model_index);
            } else {
                show_round(
                    tui,
                    catalog_for_click.clone(),
                    run_for_click.clone(),
                    model_index,
                    round_index,
                );
            }
        },
    );
}

// ---- Helpers ---------------------------------------------------------------

/// Wraps `text` into display lines (by chars, preferring spaces) for the clickable text viewer.
fn wrap_lines(text: &str, width: usize) -> Vec<String> {
    let width = width.max(20);
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let mut current = String::new();
        let mut current_len = 0usize;
        for word in paragraph.split_whitespace() {
            let word_len = word.chars().count();
            if current_len > 0 && current_len + 1 + word_len > width {
                lines.push(std::mem::take(&mut current));
                current_len = 0;
            }
            if !current.is_empty() {
                current.push(' ');
                current_len += 1;
            }
            if word_len > width {
                let mut chunk = String::new();
                for ch in word.chars() {
                    chunk.push(ch);
                    if chunk.chars().count() >= width {
                        lines.push(std::mem::take(&mut chunk));
                    }
                }
                current.push_str(&chunk);
                current_len += chunk.chars().count();
            } else {
                current.push_str(word);
                current_len += word_len;
            }
        }
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// A read-only, fully clickable viewer: each line is a row and «← Volver» returns. Used for raw
/// responses, prompts, analysis JSON and tokenizer reports.
fn text_viewer(
    tui: &Tui,
    title: String,
    description: Option<String>,
    text: &str,
    on_back: impl Fn(&Tui) + 'static,
) {
    let lines = wrap_lines(text, 64);
    let mut rows: Vec<SelectOption<String>> = vec![SelectOption::new("← Back", "back".to_owned())];
    rows[0].category = Some("Actions".into());
    for line in &lines {
        let mut option = SelectOption::new(if line.is_empty() { " ".to_owned() } else { line.clone() }, "text".to_owned());
        option.category = Some("Content".into());
        rows.push(option);
    }
    let mut back = SelectOption::new("← Back", "back".to_owned());
    back.category = Some("Actions".into());
    rows.push(back);
    let weak = tui.weak();
    let on_back = Rc::new(on_back);
    tui.dialogs.replace(
        move |cx| {
            let mut props = SelectProps::new(title.clone(), rows.clone());
            props.description = description.clone();
            props.placeholder = Some("Search…".into());
            let (weak, on_back) = (weak.clone(), on_back.clone());
            props.on_select = Some(Rc::new(move |option: &SelectOption<String>| {
                if option.value == "back"
                    && let Some(tui) = weak.upgrade()
                {
                    on_back(&tui);
                }
            }));
            let (view, _) = select::select(cx, props);
            view
        },
        None,
        DialogOptions::default(),
    );
}

fn open_prompt(
    tui: &Tui,
    title: &str,
    placeholder: &str,
    value: Option<String>,
    on_confirm: impl Fn(&Tui, &str) + 'static,
    on_cancel: impl Fn(&Tui) + 'static,
) {
    let weak = tui.weak();
    let title = title.to_owned();
    let placeholder = placeholder.to_owned();
    let on_confirm = Rc::new(on_confirm);
    let on_cancel = Rc::new(on_cancel);
    tui.dialogs.replace(
        move |cx| {
            let (weak, title, placeholder, value, on_confirm, on_cancel) = (
                weak.clone(),
                title.clone(),
                placeholder.clone(),
                value.clone(),
                on_confirm.clone(),
                on_cancel.clone(),
            );
            let weak_confirm = weak.clone();
            let weak_cancel = weak;
            let confirm = Rc::new(move |text: &str| {
                if let Some(tui) = weak_confirm.upgrade() {
                    on_confirm(&tui, text);
                }
            });
            let cancel = Rc::new(move || {
                if let Some(tui) = weak_cancel.upgrade() {
                    on_cancel(&tui);
                }
            });
            let (view, _) = prompt(
                cx,
                PromptProps {
                    title,
                    placeholder: Some(placeholder),
                    value,
                    on_confirm: Some(confirm),
                    on_cancel: Some(cancel),
                    ..PromptProps::default()
                },
            );
            view
        },
        None,
        DialogOptions::default(),
    );
}

fn save_export(tui: &Tui, id: String, format: &'static str) {
    let weak = tui.weak();
    let client: Client = tui.data.client().clone();
    tui.app.spawn(
        async move {
            let mut call = Call::new(
                "GET",
                format!("/api/experimental/dubias/runs/{id}/export"),
                200,
                &[],
            );
            call.query("format", format).map_err(|error| error.to_string())?;
            let bytes = client
                .reply_bytes(call)
                .await
                .map_err(|error| error.to_string())?;
            let dir = std::env::current_dir().map_err(|error| error.to_string())?;
            let path = dir.join(format!("dubias-{id}.{format}"));
            std::fs::write(&path, &bytes).map_err(|error| error.to_string())?;
            Ok::<String, String>(path.display().to_string())
        },
        move |_, result| {
            let Some(tui) = weak.upgrade() else { return };
            match result {
                Ok(path) => toast(&tui, Variant::Info, format!("Exported: {path}")),
                Err(error) => toast(&tui, Variant::Error, format!("Export failed: {error}")),
            }
        },
    );
}
