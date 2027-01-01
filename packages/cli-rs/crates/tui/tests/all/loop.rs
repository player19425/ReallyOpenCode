//! Native `/loop`: parsing, cadence firing, user controls, persistence, and lifecycle events.

use crate::support::{self, Fake, Harness, Log, WAIT, deref_harness};

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use opencode_api::generated::{SessionID, V2Event};
use opencode_local::paths::Paths;
use opencode_tui::Deps;
use opencode_tui::features::loops::{Cadence, Phase, Status};
use serde_json::{Value, json};

const SESSION: &str = "ses_a";
const CHANNEL: &str = "looptest";

fn fake() -> Fake {
    Fake::new(|seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/api/session/ses_a/inbox") => (200, json!({ "data": [] })),
        ("GET", "/api/session/active") => (200, json!({ "data": {} })),
        ("POST", p) if p.ends_with("/command") => (204, Value::Null),
        _ => support::base(seen, support::DIRECTORY),
    })
}

struct Kit {
    harness: Harness,
    seen: Log,
    seq: Cell<u64>,
    _home: Option<opencode_util::temp::TempDir>,
    paths: Option<Paths>,
}

deref_harness!(Kit);

impl Kit {
    fn new() -> Self {
        Self::with_storage(false)
    }

    fn with_storage(storage: bool) -> Self {
        let home = opencode_util::temp::tempdir().unwrap();
        let paths = support::paths(home.path());
        let roots = storage.then(|| support::roots(paths.clone(), CHANNEL));
        let server = fake();
        let seen = server.log();
        let deps = Deps {
            config: support::config(support::still()),
            roots: roots.flatten(),
            route: support::session_route(SESSION),
            ..support::deps(Arc::new(server))
        };
        let harness = support::mount(120, 34, deps);
        let kit =
            Self { harness, seen, seq: Cell::new(0), _home: storage.then_some(home), paths: storage.then_some(paths) };
        kit.wait("session info", || kit.tui.data.read(|state| state.session(&SessionID(SESSION.into())).is_some()));
        kit
    }

    fn storage_file(&self) -> PathBuf {
        self.paths.as_ref().unwrap().state.join(CHANNEL).join("tui").join("loops.json")
    }

    fn storage(&self) -> Option<Value> {
        let path = self.storage_file();
        std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(&text).ok())
    }

    fn next_seq(&self) -> u64 {
        let seq = self.seq.get() + 1;
        self.seq.set(seq);
        seq
    }

    fn apply(&self, kind: &str, data: Value) {
        let seq = self.next_seq();
        self.tui.data.apply(vec![support::event(SESSION, kind, seq, data)]);
        self.app.advance(Duration::from_millis(1));
    }

    fn emit_connected(&self) {
        let event: V2Event = serde_json::from_value(json!({
            "id": "evt_connected_again", "created": 10_000, "type": "server.connected", "data": {}
        }))
        .unwrap();
        self.tui.data.apply(vec![event]);
        self.app.advance(Duration::from_millis(1));
    }

    fn submit(&self, text: &str) {
        self.app.type_text(text);
        self.app.press("return");
        let settled = self.app.wait_until(WAIT, || {
            let current = self.textarea().text();
            current.is_empty() || current.ends_with(' ') || self.tui.dialogs.is_open()
        });
        assert!(settled, "slash command did not settle:\n{}", self.app.text());
        if !self.textarea().text().is_empty() && !self.tui.dialogs.is_open() {
            self.app.press("return");
        }
        self.app.advance(Duration::from_millis(1));
    }

    fn prompts(&self) -> Vec<Value> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.method == "POST" && seen.path == "/api/session/ses_a/prompt")
            .map(|seen| seen.body.clone())
            .collect()
    }

    fn commands(&self) -> usize {
        self.seen.lock().unwrap().iter().filter(|seen| seen.method == "POST" && seen.path.ends_with("/command")).count()
    }

    fn wait_prompts(&self, count: usize) -> Vec<Value> {
        let found = self.app.wait_until(WAIT, || self.prompts().len() >= count);
        assert!(found, "expected {count} prompts, saw {:?}", self.prompts());
        self.app.advance(Duration::from_millis(1));
        self.prompts()
    }

    fn record(&self) -> Option<opencode_tui::features::loops::Record> {
        self.tui.loops.record(SESSION)
    }

    fn wait_record(&self, what: &str, check: impl Fn(&opencode_tui::features::loops::Record) -> bool) {
        let found = self.app.wait_until(WAIT, || self.record().is_some_and(|record| check(&record)));
        assert!(found, "{what}: {:?}\n{}", self.record(), self.app.text());
    }

    fn deliver(&self, id: &str) {
        self.apply("session.inbox.delivered", json!({ "sessionID": SESSION, "inboxID": id }));
    }

    fn succeeded(&self) {
        self.apply("session.execution.succeeded", json!({ "sessionID": SESSION }));
    }

    fn failed(&self, message: &str) {
        self.apply(
            "session.execution.failed",
            json!({ "sessionID": SESSION, "error": { "type": "unknown", "message": message } }),
        );
    }

    fn interrupted(&self, reason: &str) {
        self.apply("session.execution.interrupted", json!({ "sessionID": SESSION, "reason": reason }));
    }
}

fn prompt_id(body: &Value) -> String {
    body["id"].as_str().expect("client-minted message id").to_owned()
}

#[test]
fn slash_loop_starts_an_end_loop_with_visible_metadata_and_no_server_command() {
    let kit = Kit::new();
    kit.wait("catalog", || kit.tui.local.catalog_ready());
    kit.submit("/loop keep going");
    let prompts = kit.wait_prompts(1);
    let body = &prompts[0];
    assert_eq!(body["text"], json!("keep going"));
    assert_eq!(body["metadata"]["source"], json!("loop"));
    assert_eq!(body["metadata"]["iteration"], json!(1));
    assert!(body["metadata"]["loopID"].as_str().is_some());
    assert_eq!(body["delivery"], json!("steer"));
    assert!(body["id"].as_str().is_some_and(|id| id.starts_with("msg_")), "{body}");
    assert_eq!(kit.commands(), 0, "the loop must not be sent to session.command");
    let record = kit.record().expect("loop record");
    assert_eq!(record.status, Status::Active);
    assert_eq!(record.cadence, Cadence::End);
    assert_eq!(record.iteration, 0);
    assert_eq!(record.phase, Phase::AwaitingDelivery);
    assert_eq!(record.current_iteration_id.as_deref(), Some(prompt_id(body).as_str()));
    let screen = kit.wait_for("↻ loop");
    assert!(screen.contains("every turn") && screen.contains("working"), "{screen}");
}

#[test]
fn end_loop_fires_again_after_delivery_and_turn_end() {
    let kit = Kit::new();
    kit.wait("catalog", || kit.tui.local.catalog_ready());
    kit.submit("/loop again");
    let first = prompt_id(&kit.wait_prompts(1)[0]);
    kit.deliver(&first);
    kit.wait_record("delivered", |record| record.phase == Phase::AwaitingIdle);
    kit.succeeded();
    let prompts = kit.wait_prompts(2);
    let second = prompt_id(&prompts[1]);
    assert_ne!(first, second);
    assert_eq!(prompts[1]["metadata"]["iteration"], json!(2));
    kit.wait_record("iteration counted", |record| record.iteration == 1);
}

#[test]
fn turns_cadence_waits_for_n_completed_turns_between_fires() {
    let kit = Kit::new();
    kit.wait("catalog", || kit.tui.local.catalog_ready());
    kit.submit("/loop every 2 turns check");
    let first = prompt_id(&kit.wait_prompts(1)[0]);
    kit.deliver(&first);
    kit.succeeded();
    // The loop's own turn is one completed turn; every 2 turns waits for one more.
    kit.app.advance(Duration::from_millis(20));
    assert_eq!(kit.prompts().len(), 1, "{:?}", kit.prompts());
    kit.wait_record("one turn counted", |record| record.turns_since_fire == 1);
    kit.succeeded();
    let prompts = kit.wait_prompts(2);
    assert_eq!(prompts[1]["metadata"]["iteration"], json!(2));
    let record = kit.record().unwrap();
    assert_eq!(record.cadence, Cadence::Turns { every: 2 });
    assert_eq!(record.turns_since_fire, 0);
}

#[test]
fn once_waits_for_a_running_turn_then_fires_once_and_completes() {
    let kit = Kit::new();
    kit.wait("catalog", || kit.tui.local.catalog_ready());
    kit.apply("session.execution.started", json!({ "sessionID": SESSION }));
    assert_eq!(
        kit.tui.data.read(|state| state.status(&SessionID(SESSION.into()))),
        opencode_store::SessionStatus::Running
    );
    kit.submit("/loop once final");
    kit.app.advance(Duration::from_millis(20));
    assert!(kit.prompts().is_empty(), "once fired while the session was running");
    assert_eq!(kit.record().unwrap().due_now, true);
    kit.succeeded();
    let prompts = kit.wait_prompts(1);
    assert_eq!(prompts[0]["text"], json!("final"));
    kit.deliver(&prompt_id(&prompts[0]));
    kit.succeeded();
    kit.wait_record("completed", |record| record.status == Status::Completed);
    kit.app.advance(Duration::from_millis(20));
    assert_eq!(kit.prompts().len(), 1);
    let screen = kit.wait_for("· completed");
    assert!(screen.contains("↻ loop"), "{screen}");
}

#[test]
fn time_cadence_fires_immediately_and_then_at_the_interval_with_max() {
    let kit = Kit::new();
    let now = Rc::new(Cell::new(1_700_000_000_000_i64));
    let clock = now.clone();
    kit.tui.loops.set_clock(move || clock.get());
    kit.wait("catalog", || kit.tui.local.catalog_ready());
    kit.submit("/loop 5s tick --max 2");
    let first = prompt_id(&kit.wait_prompts(1)[0]);
    kit.wait_record("time armed", |record| {
        record.cadence == Cadence::Time { interval_ms: 5_000 } && record.max_iterations == Some(2)
    });
    kit.deliver(&first);
    kit.succeeded();
    kit.wait_record("next due scheduled", |record| {
        record.next_due_ms == Some(1_700_000_005_000) && record.phase == Phase::Idle
    });
    kit.app.advance(Duration::from_millis(20));
    assert_eq!(kit.prompts().len(), 1);
    now.set(1_700_000_005_000);
    kit.app.advance(Duration::from_secs(5));
    let prompts = kit.wait_prompts(2);
    let second = prompt_id(&prompts[1]);
    kit.deliver(&second);
    kit.succeeded();
    kit.wait_record("max reached", |record| record.status == Status::Completed);
    kit.app.advance(Duration::from_millis(20));
    assert_eq!(kit.prompts().len(), 2);
}

#[test]
fn pause_resume_run_now_and_stop_are_user_controls() {
    let kit = Kit::new();
    kit.wait("catalog", || kit.tui.local.catalog_ready());
    kit.submit("/loop ping");
    let first = prompt_id(&kit.wait_prompts(1)[0]);
    kit.submit("/loop pause");
    kit.wait_record("paused", |record| record.status == Status::Paused);
    kit.deliver(&first);
    kit.succeeded();
    kit.app.advance(Duration::from_millis(20));
    assert_eq!(kit.prompts().len(), 1, "a paused loop refired");
    kit.submit("/loop resume");
    let prompts = kit.wait_prompts(2);
    assert_eq!(prompts[1]["text"], json!("ping"));
    // Complete the next iteration, then run-now resets a due wait.
    let second = prompt_id(&prompts[1]);
    kit.deliver(&second);
    kit.succeeded();
    kit.wait_record("iteration 2", |record| record.iteration == 2);
    kit.submit("/loop run");
    kit.wait_prompts(3);
    kit.submit("/loop stop");
    let removed = kit.app.wait_until(WAIT, || kit.record().is_none());
    assert!(removed, "loop record survived /loop stop: {:?}", kit.record());
    kit.wait_gone("↻ loop");
    assert_eq!(kit.commands(), 0);
}

#[test]
fn the_dialog_shows_state_and_actions_and_pauses_from_its_list() {
    let kit = Kit::new();
    kit.wait("catalog", || kit.tui.local.catalog_ready());
    kit.submit("/loop every 3 turns check");
    kit.wait_prompts(1);
    kit.app.advance(Duration::from_millis(20));
    kit.tui.keymap.dispatch("session.loop", None);
    let screen = kit.wait_for("Pause loop");
    assert!(screen.contains("status: active"), "{screen}");
    assert!(screen.contains("cadence: every 3 turns"), "{screen}");
    assert!(screen.contains("iteration: 0"), "{screen}");
    assert!(screen.contains("awaiting delivery"), "{screen}");
    assert!(screen.contains("/loop <prompt>"), "{screen}");
    assert!(screen.contains("Stop loop") && screen.contains("Clear loop") && screen.contains("Run now"), "{screen}");
    kit.app.press("return");
    kit.wait_record("paused from dialog", |record| record.status == Status::Paused);
    let screen = kit.wait_for("Resume loop");
    assert!(screen.contains("status: paused"), "{screen}");
    kit.app.press("escape");
    kit.app.advance(Duration::from_millis(20));
    assert!(!kit.tui.dialogs.is_open());
}

#[test]
fn user_interrupt_pauses_but_shutdown_interrupt_keeps_the_loop_active() {
    let kit = Kit::new();
    kit.wait("catalog", || kit.tui.local.catalog_ready());
    kit.submit("/loop ping");
    let first = prompt_id(&kit.wait_prompts(1)[0]);
    kit.deliver(&first);
    kit.apply("session.execution.started", json!({ "sessionID": SESSION }));
    kit.interrupted("user");
    kit.wait_record("paused after interrupt", |record| {
        record.status == Status::Paused
            && record.reason.as_deref() == Some("paused after user interrupt")
            && record.phase == Phase::Idle
    });
    kit.wait_for("paused (user interrupt)");
    kit.app.advance(Duration::from_millis(20));
    assert_eq!(kit.prompts().len(), 1);
    // Resuming sends the next iteration.
    kit.submit("/loop resume");
    kit.wait_prompts(2);

    // A shutdown interruption must neither pause nor stop; reconnecting reconciles it.
    let kit = Kit::new();
    kit.wait("catalog", || kit.tui.local.catalog_ready());
    kit.submit("/loop ping");
    let first = prompt_id(&kit.wait_prompts(1)[0]);
    kit.deliver(&first);
    kit.apply("session.execution.started", json!({ "sessionID": SESSION }));
    kit.interrupted("shutdown");
    kit.app.advance(Duration::from_millis(20));
    let record = kit.record().unwrap();
    assert_eq!(record.status, Status::Active, "{record:?}");
    assert_eq!(kit.prompts().len(), 1);
    kit.emit_connected();
    kit.wait_prompts(2);
}

#[test]
fn execution_failure_keeps_the_loop_active_with_a_backoff_and_error() {
    let kit = Kit::new();
    let now = Rc::new(Cell::new(1_700_000_000_000_i64));
    let clock = now.clone();
    kit.tui.loops.set_clock(move || clock.get());
    kit.wait("catalog", || kit.tui.local.catalog_ready());
    kit.submit("/loop ping");
    let first = prompt_id(&kit.wait_prompts(1)[0]);
    kit.deliver(&first);
    kit.failed("boom");
    kit.wait_record("failure kept active", |record| {
        record.status == Status::Active
            && record.last_error.as_deref() == Some("boom")
            && record.iteration == 1
            && record.next_due_ms == Some(1_700_000_001_000)
    });
    kit.wait_for("boom");
    kit.app.advance(Duration::from_millis(20));
    assert_eq!(kit.prompts().len(), 1, "backoff fire immediately");
    now.set(1_700_000_001_000);
    kit.app.advance(Duration::from_secs(1));
    kit.wait_prompts(2);
    let record = kit.record().unwrap();
    assert_eq!(record.status, Status::Active);
}

#[test]
fn session_deleted_removes_the_loop_and_its_storage_record() {
    let kit = Kit::with_storage(true);
    kit.wait("catalog", || kit.tui.local.catalog_ready());
    kit.wait("storage loaded", || kit.tui.loops.loaded());
    kit.submit("/loop ping");
    kit.wait_prompts(1);
    let saved = kit.app.wait_until(WAIT, || {
        kit.storage().is_some_and(|value| value["sessions"][SESSION]["status"] == json!("active"))
    });
    assert!(saved, "loop was not persisted: {:?}", kit.storage());
    assert_eq!(kit.storage().unwrap()["sessions"][SESSION]["cadence"], json!("end"));
    kit.apply("session.deleted", json!({ "sessionID": SESSION }));
    let removed = kit.app.wait_until(WAIT, || kit.record().is_none());
    assert!(removed, "loop survived session.deleted");
    let persisted =
        kit.app.wait_until(WAIT, || kit.storage().is_some_and(|value| value["sessions"].get(SESSION).is_none()));
    assert!(persisted, "storage kept the deleted session's loop: {:?}", kit.storage());
}

#[test]
fn persisted_active_loop_resumes_after_reload_and_recovers_a_delivered_iteration() {
    let home = opencode_util::temp::tempdir().unwrap();
    let paths = support::paths(home.path());
    let storage_file = paths.state.join(CHANNEL).join("tui").join("loops.json");
    std::fs::create_dir_all(storage_file.parent().unwrap()).unwrap();
    let now = 1_700_000_000_000_i64;
    std::fs::write(
        &storage_file,
        json!({
            "sessions": {
                SESSION: {
                    "id": "loop_saved",
                    "session_id": SESSION,
                    "prompt": "resume me",
                    "cadence": { "time": { "interval_ms": 5_000 } },
                    "status": "active",
                    "iteration": 0,
                    "phase": "awaiting_idle",
                    "current_iteration_id": "msg_prev",
                    "due_now": false,
                    "next_due_ms": now + 5_000,
                    "created_at_ms": now - 60_000,
                    "updated_at_ms": now - 60_000,
                    "heartbeat_ms": 0,
                    "unknown_field": true
                }
            },
            "other": 1
        })
        .to_string(),
    )
    .unwrap();
    let server = fake();
    let seen = server.log();
    let deps = Deps {
        config: support::config(support::still()),
        roots: support::roots(paths, CHANNEL),
        route: support::session_route(SESSION),
        ..support::deps(Arc::new(server))
    };
    let harness = support::mount(120, 34, deps);
    let kit = Kit { harness, seen, seq: Cell::new(0), _home: Some(home), paths: None };
    let clock = Rc::new(Cell::new(now));
    let handle = clock.clone();
    kit.tui.loops.set_clock(move || handle.get());
    kit.wait("storage loaded", || kit.tui.loops.loaded());
    let found = kit
        .app
        .wait_until(WAIT, || kit.record().is_some_and(|record| record.iteration == 1 && record.phase == Phase::Idle));
    assert!(found, "{:?}\n{}", kit.record(), kit.app.text());
    // The time deadline is still in the future, so no prompt yet.
    kit.app.advance(Duration::from_millis(20));
    assert!(kit.prompts().is_empty(), "{:?}", kit.prompts());
    // Reconnect with the deadline past marks due_now and fires when idle.
    let due = kit.record().unwrap().next_due_ms.unwrap();
    clock.set(due + 1_000);
    kit.emit_connected();
    let prompts = kit.wait_prompts(1);
    assert_eq!(prompts[0]["text"], json!("resume me"));
    assert_eq!(prompts[0]["metadata"]["loopID"], json!("loop_saved"));
}

#[test]
fn agent_activity_cannot_pause_complete_or_stop_the_loop() {
    let kit = Kit::new();
    kit.wait("catalog", || kit.tui.local.catalog_ready());
    kit.submit("/loop ping");
    let first = prompt_id(&kit.wait_prompts(1)[0]);
    let before = kit.record().unwrap();
    kit.apply(
        "session.metadata.updated",
        json!({ "sessionID": SESSION, "metadata": { "note": "agent wants /loop stop" } }),
    );
    kit.apply("session.renamed", json!({ "sessionID": SESSION, "title": "Loop stopped" }));
    kit.app.advance(Duration::from_millis(20));
    let after = kit.record().unwrap();
    assert_eq!(after.status, before.status);
    assert_eq!(after.iteration, before.iteration);
    assert_eq!(after.current_iteration_id, before.current_iteration_id);
    assert_eq!(after.prompt, before.prompt);
    // The loop itself still progresses only from delivery and turn ends.
    kit.deliver(&first);
    kit.succeeded();
    kit.wait_prompts(2);
    assert_eq!(kit.record().unwrap().status, Status::Active);
}

#[test]
fn inline_errors_and_home_and_child_rejections_are_toasts() {
    let kit = Kit::new();
    kit.wait("catalog", || kit.tui.local.catalog_ready());
    kit.submit("/loop 5m");
    kit.wait_for("Prompt is required");
    kit.submit("/loop 5m ping --max 0");
    kit.wait_for("Iteration limit must be at least 1");
    kit.submit("/loop 5x ping");
    kit.wait_for("Invalid duration unit");
    assert_eq!(kit.prompts().len(), 0);
    kit.tui.navigate(opencode_tui::Route::Home);
    kit.app.advance(Duration::from_millis(20));
    kit.tui.keymap.dispatch("session.loop", Some("ping"));
    kit.wait_for("Open a session to use /loop");
    assert_eq!(kit.commands(), 0);
}
