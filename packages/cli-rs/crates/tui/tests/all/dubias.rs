//! `/dubias` from the command palette: the whole flow is clickable (model picker, toggles,
//! start, results and raw responses).

use crate::support::{self, Fake, wait_for};

use std::sync::Arc;
use std::time::Duration;

use opencode_tui::{Deps, Route, Tui};
use opentui::testing::TestApp;
use serde_json::{Value, json};

fn catalog() -> Value {
    json!({
        "data": {
            "providers": [{
                "id": "openai",
                "name": "OpenAI",
                "icon": "✦",
                "package": "openai",
                "models": [
                    {"id": "gpt-4o", "name": "GPT-4o", "family": "gpt", "icon": "✦", "enabled": true, "free": false},
                    {"id": "gpt-4o-mini", "name": "GPT-4o mini", "family": "gpt", "icon": "✦", "enabled": true, "free": true}
                ]
            }],
            "reference": {
                "status": "ready",
                "info": {"builtAt": "test-build", "baseSha256": "base", "detectorSha256": "det", "source": "test", "models": 2, "detectorBytes": 1},
                "models": []
            },
            "formats": ["auto", "chat", "responses", "anthropic", "gemini"],
            "limits": {"rounds": [1, 20], "challengeSize": [80, 355], "count": [1, 3], "concurrency": [1, 3], "models": 40}
        }
    })
}

fn run(completed: bool) -> Value {
    let analysis = json!({
        "decision": "scored",
        "prediction": "model-a",
        "prediction_name": "Model A",
        "family_prediction": "fam-a",
        "family_prediction_name": "Family A",
        "results": [
            {"model": "model-a", "display_name": "Model A", "family": "fam-a", "family_name": "Family A", "score": 1.2, "probability": 0.8},
            {"model": "model-b", "display_name": "Model B", "family": "fam-b", "family_name": "Family B", "score": 0.1, "probability": 0.2}
        ],
        "ranking_score": 1.2,
        "probability": 0.8,
        "probability_status": "reference_calibrated",
        "probability_scope": "reference-closed-set",
        "calibration": null,
        "used_outputs": 3,
        "diagnostics": [],
        "sequence": {"autocorrelation": -0.5, "small_step_share": 0.01, "model_like": true},
        "method": "shared-detector-v2",
        "model_version": {"base_sha256": "base"},
        "evidence": {"insufficient": true, "label": "Calibrated ranking", "reason": "test", "threshold": null, "method": "reference-calibrated-ranking"}
    });
    let sample = json!({
        "index": 0, "state": "complete", "text": "1, 2, 3", "rawText": "1, 2, 3, 4",
        "count": 300, "expectedCount": 300, "firstByteMs": 5,
        "responseModel": "model-a", "responseId": "r1", "error": null,
        "attempts": 1, "previousAttempts": [], "receivedAt": 1
    });
    let round = json!({
        "index": 0,
        "status": if completed { "completed" } else { "pending" },
        "challenges": [{"id": "probe-1", "expected_count": 300, "prompt": "asks for 300 integers from 1 to 355"}],
        "samples": if completed { json!([sample]) } else { json!([]) },
        "analysis": if completed { analysis } else { Value::Null },
        "error": null, "startedAt": 1, "finishedAt": 2
    });
    json!({
        "id": "dub_test",
        "status": if completed { "completed" } else { "queued" },
        "createdAt": 1,
        "startedAt": if completed { Some(1) } else { None },
        "finishedAt": if completed { Some(2) } else { None },
        "error": null,
        "request": {"models": [{"providerID": "openai", "modelID": "gpt-4o"}], "rounds": 1, "count": 3, "challengeSize": 300, "api": "auto", "retries": 1, "concurrency": 3, "timeout": 180, "tokenizerProbe": false, "maxProbes": 20, "strict": false},
        "reference": {"builtAt": "test-build", "baseSha256": "base", "detectorSha256": "det", "source": "test", "models": 2, "detectorBytes": 1},
        "models": [{
            "providerID": "openai", "modelID": "gpt-4o", "label": "OpenAI · gpt-4o",
            "providerName": "OpenAI", "providerIcon": "✦", "modelIcon": "✦",
            "api": "responses", "baseUrl": "https://api.openai.com/v1",
            "status": if completed { "completed" } else { "pending" },
            "error": null,
            "declaredModel": "gpt-4o", "declaredName": "gpt-4o", "declaredInReferenceBank": false,
            "detectedModel": if completed { Some("model-a") } else { None },
            "detectedName": if completed { Some("Model A") } else { None },
            "detectedFamily": if completed { Some("fam-a") } else { None },
            "detectedFamilyName": if completed { Some("Family A") } else { None },
            "declaredVsDetected": if completed { "mismatch" } else { "unknown" },
            "warning": if completed { Some("Declared model \"gpt-4o\" does not match detected \"Model A\".") } else { None },
            "rounds": [round],
            "tokenizer": null,
            "summary": if completed { json!({
                "roundsScored": 1, "winners": ["model-a"], "winnerCounts": {"model-a": 1},
                "mostFrequent": "model-a", "latestPrediction": "model-a",
                "latestPredictionName": "Model A", "latestFamily": "fam-a",
                "latestFamilyName": "Family A", "latestProbability": 0.8,
                "latestScore": 1.2, "latestDecision": "scored"
            }) } else { json!({}) }
        }],
        "progress": {
            "phase": if completed { "completed" } else { "queued" },
            "totalSamples": 3, "completedSamples": if completed { 3 } else { 0 },
            "totalModels": 1, "completedModels": if completed { 1 } else { 0 },
            "currentModel": if completed { Some("OpenAI · gpt-4o") } else { None },
            "currentRound": if completed { Some(1) } else { None }
        },
        "warnings": ["Dubias only compares against the models in its reference bank."]
    })
}

fn find(app: &TestApp, needle: &str) -> (u16, u16) {
    let screen = wait_for(app, needle);
    screen
        .lines()
        .enumerate()
        .find_map(|(y, line)| {
            let at = line.find(needle)?;
            Some((line[..at].chars().count() as u16, y as u16))
        })
        .unwrap_or_else(|| panic!("no line with {needle:?}:\n{screen}"))
}

fn click(app: &TestApp, needle: &str) {
    let (x, y) = find(app, needle);
    app.click(x, y);
}

fn mount(app: &TestApp) -> (std::rc::Rc<Tui>, support::Log) {
    let fake = Fake::new(|seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/api/experimental/dubias/catalog") => (200, catalog()),
        ("GET", "/api/experimental/dubias/runs") => (200, json!({ "data": [] })),
        ("POST", "/api/experimental/dubias/runs") => (200, json!({ "data": run(false) })),
        ("GET", "/api/experimental/dubias/runs/dub_test") => (200, json!({ "data": run(true) })),
        _ => support::base(seen, support::DIRECTORY),
    });
    let log = fake.log();
    let deps = Deps {
        config: support::config(support::still()),
        events: false,
        route: Route::Home,
        ..support::deps(Arc::new(fake))
    };
    let tui = opencode_tui::mount(app, deps);
    (tui, log)
}

#[test]
fn dubias_flows_entirely_by_click_from_the_palette_command() {
    let app = TestApp::new(140, 40);
    let (tui, log) = mount(&app);
    // Command registered in the palette and as /dubias.
    tui.keymap.dispatch("ro.dubias", None);
    wait_for(&app, "New Dubias test");

    click(&app, "New Dubias test");
    wait_for(&app, "choose models");
    click(&app, "GPT-4o");
    wait_for(&app, "Continue with 1 selected model");
    click(&app, "Continue with 1 selected model");
    wait_for(&app, "Start test");

    // Clickable toggle.
    click(&app, "Tokenizer probe: disabled");
    wait_for(&app, "Tokenizer probe: enabled");
    click(&app, "Tokenizer probe: enabled");
    wait_for(&app, "Tokenizer probe: disabled");

    click(&app, "Start test");
    wait_for(&app, "Dubias — progress");
    // The progress row is visible (disabled rows would be filtered out by Select).
    assert!(app.text().contains("Cancel test"), "{}", app.text());
    let body = log
        .lock()
        .unwrap()
        .iter()
        .find(|seen| seen.method == "POST" && seen.path == "/api/experimental/dubias/runs")
        .map(|seen| seen.body.clone())
        .expect("POST /runs");
    assert_eq!(body["models"][0]["providerID"], json!("openai"));
    assert_eq!(body["models"][0]["modelID"], json!("gpt-4o"));
    assert_eq!(body["challengeSize"], json!(300));
    assert_eq!(body["api"], json!("auto"));

    // TestApp timers only fire when the clock advances.
    app.advance(Duration::from_millis(800));
    wait_for(&app, "View results");
    click(&app, "View results");
    wait_for(&app, "results (dub_test)");

    // Click a model result, then a round, then a raw response.
    click(&app, "gpt-4o → Model A");
    wait_for(&app, "Round 1");
    assert!(app.text().contains("mismatch") || app.text().contains("Declared: gpt-4o"));
    click(&app, "Round 1");
    wait_for(&app, "Sample 1");
    click(&app, "Sample 1");
    wait_for(&app, "Raw response —");
    wait_for(&app, "1, 2, 3, 4");
    // The read-only viewer is clickable too: «← Volver» returns to the round.
    click(&app, "← Back");
    wait_for(&app, "Sample 1");
}

#[test]
fn dubias_cancel_is_clickable_and_provider_all_toggle_selects_every_model() {
    let app = TestApp::new(140, 40);
    let fake = Fake::new(|seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/api/experimental/dubias/catalog") => (200, catalog()),
        ("GET", "/api/experimental/dubias/runs") => (200, json!({ "data": [] })),
        ("POST", "/api/experimental/dubias/runs") => (200, json!({ "data": run(false) })),
        ("POST", "/api/experimental/dubias/runs/dub_test/cancel") => (200, json!({ "data": run(false) })),
        ("GET", "/api/experimental/dubias/runs/dub_test") => (200, json!({ "data": run(false) })),
        _ => support::base(seen, support::DIRECTORY),
    });
    let log = fake.log();
    let deps = Deps {
        config: support::config(support::still()),
        events: false,
        route: Route::Home,
        ..support::deps(Arc::new(fake))
    };
    let tui = opencode_tui::mount(&app, deps);
    tui.keymap.dispatch("ro.dubias", None);
    wait_for(&app, "New Dubias test");
    click(&app, "New Dubias test");
    wait_for(&app, "choose models");
    click(&app, "All models from OpenAI");
    wait_for(&app, "Continue with 2 selected model(s)");
    click(&app, "Continue with 2 selected model(s)");
    wait_for(&app, "Start test");
    click(&app, "Start test");
    wait_for(&app, "Cancel test");
    click(&app, "Cancel test");
    wait_for(&app, "Cancelling test");
    assert!(log.lock().unwrap().iter().any(|seen| {
        seen.method == "POST" && seen.path == "/api/experimental/dubias/runs/dub_test/cancel"
    }));
}

#[test]
fn dubias_menu_exposes_history_and_reference_refresh_by_click() {
    let app = TestApp::new(140, 40);
    let fake = Fake::new(|seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/api/experimental/dubias/catalog") => (200, catalog()),
        ("GET", "/api/experimental/dubias/runs") => (200, json!({ "data": [{
            "id": "dub_old",
            "status": "completed",
            "createdAt": 1,
            "rounds": 2,
            "count": 3,
            "models": [{"providerID": "openai", "modelID": "gpt-4o", "label": "OpenAI · gpt-4o", "status": "completed", "detected": "model-a", "declaredVsDetected": "mismatch"}]
        }] })),
        ("GET", "/api/experimental/dubias/runs/dub_old") => (200, json!({ "data": {
            "id": "dub_old", "status": "completed", "createdAt": 1,
            "request": {"rounds": 2, "count": 3}, "reference": null, "progress": {},
            "warnings": [], "models": []
        } })),
        ("POST", "/api/experimental/dubias/reference/refresh") => (200, json!({ "data": {
            "status": "ready",
            "info": {"builtAt": "new-build", "baseSha256": "b", "detectorSha256": "d", "source": "s", "models": 2, "detectorBytes": 1}
        } })),
        _ => support::base(seen, support::DIRECTORY),
    });
    let deps = Deps {
        config: support::config(support::still()),
        events: false,
        route: Route::Home,
        ..support::deps(Arc::new(fake))
    };
    let _tui = opencode_tui::mount(&app, deps);
    _tui.keymap.dispatch("ro.dubias", None);
    wait_for(&app, "History (1)");
    click(&app, "History (1)");
    wait_for(&app, "Dubias — history");
    click(&app, "dub_old");
    wait_for(&app, "results (dub_old)");
    click(&app, "Main menu");
    wait_for(&app, "Dubias reference:");
    click(&app, "Dubias reference:");
    wait_for(&app, "Dubias reference ready");
    let _ = Duration::from_millis(1);
}
