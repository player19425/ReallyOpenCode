//! `/machines`: the live multi-machine dashboard (workers + saved remote profiles).

use crate::support::{self, Fake, Harness, WAIT};

use std::sync::Arc;

use opencode_local::paths::Paths;
use opencode_local::servers::{self, Profile, ProfileKind};
use opencode_tui::{Args, Deps, Route};
use serde_json::json;

fn fake() -> Fake {
    Fake::new(|seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/api/session") => (200, json!({ "data": [], "cursor": {} })),
        ("GET", "/api/experimental/worker") => (
            200,
            json!({ "data": [{
                "workerID": "w1",
                "name": "Desk",
                "online": true,
                "roots": ["/srv/app"],
                "tools": ["read", "write", "bash"],
                "lastSeen": 4102444800000u64,
                "busy": 1,
                "availableSlots": 1,
                "concurrency": 2,
                "calls": 3,
                "failures": 0,
                "lastDurationMs": 42.0,
                "version": "0.3.1",
                "platform": "windows/x86_64",
                "connectedAt": 4102444790000u64
            }] }),
        ),
        ("DELETE", "/api/experimental/worker/w1") => (200, json!({ "ok": true })),
        _ => support::base(seen, support::DIRECTORY),
    })
}

struct Kit {
    harness: Harness,
    log: support::Log,
    paths: Paths,
    _home: opencode_util::temp::TempDir,
}

impl std::ops::Deref for Kit {
    type Target = Harness;
    fn deref(&self) -> &Harness {
        &self.harness
    }
}

impl Kit {
    fn new() -> Self {
        let home = opencode_util::temp::tempdir().unwrap();
        let paths = support::home_paths(home.path());
        let fake = fake();
        let log = fake.log();
        let deps = Deps {
            directory: support::DIRECTORY.into(),
            config: support::config(support::decode(r#"{ "theme": { "name": "opencode", "mode": "dark" } }"#)),
            roots: support::roots(paths.clone(), "test"),
            route: Route::Home,
            ..support::deps(Arc::new(fake))
        };
        let harness = support::mount_on(support::dark_app(120, 42), deps, Args::default());
        let kit = Self { harness, log, paths, _home: home };
        kit.wait_for("Model M");
        kit
    }

    fn run(&self, command: &str) {
        self.tui.keymap.dispatch(command, None);
        self.app.advance(std::time::Duration::from_millis(1));
    }

    fn worker_requests(&self) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.method == "GET" && request.path == "/api/experimental/worker")
            .count()
    }

    fn clicked(&self, text: &str) {
        let (x, y) = self.find(text);
        self.app.click(x, y);
    }
}

fn direct(name: &str, url: &str) -> Profile {
    Profile {
        id: String::new(),
        name: name.into(),
        url: url.into(),
        kind: ProfileKind::Direct,
        ssh: None,
        remote_port: None,
        local_port: None,
        directory: Some("/srv/app".into()),
        storage_key: String::new(),
        last_info: None,
    }
}

#[test]
fn machines_command_is_discoverable_from_palette_and_slash() {
    let kit = Kit::new();
    let command = kit
        .tui
        .keymap
        .commands()
        .into_iter()
        .find(|command| command.id == "machines.open")
        .expect("machines.open is registered");
    assert_eq!(command.title.as_deref(), Some("Workers & PCs"));
    let slash = command.slash.as_ref().expect("a slash command");
    assert_eq!(slash.name, "machines");
    let mut aliases = slash.aliases.clone();
    aliases.sort();
    assert_eq!(aliases, ["fleet", "workers"]);
}

#[test]
fn machines_dialog_shows_live_workers_and_remote_profiles() {
    let kit = Kit::new();
    servers::upsert(&kit.paths, direct("vps", "https://example.com"), None).unwrap();
    kit.run("machines.open");
    kit.wait_for("Desk");
    let screen = kit.app.text();
    assert!(screen.contains("Desk · working"), "{screen}");
    assert!(screen.contains("/srv/app"), "{screen}");
    assert!(screen.contains("1/2 busy · 1 free"), "{screen}");
    assert!(screen.contains("vps · URL"), "{screen}");
    assert!(screen.contains("online"), "{screen}");
    // Selecting the worker row reveals its detail lines (platform/version, counters).
    for _ in 0..4 {
        kit.app.press("down");
    }
    let screen = kit.wait_for("windows/x86_64 · v0.3.1");
    assert!(screen.contains("3 call(s) · 0 failure(s) · last 42 ms"), "{screen}");

    // Manual refresh hits the server again; rows stay clickable.
    let before = kit.worker_requests();
    assert!(before >= 1);
    kit.clicked("↻ Refresh now");
    assert!(kit.app.wait_until(WAIT, || kit.worker_requests() > before), "{}", kit.app.text());
}

#[test]
fn clicking_a_worker_opens_actions_and_disconnect_removes_it() {
    let kit = Kit::new();
    kit.run("machines.open");
    kit.wait_for("Desk · working");
    kit.clicked("Desk · working");
    kit.wait_for("Disconnect worker");
    assert!(kit.app.text().contains("Worker · Desk"), "{}", kit.app.text());
    kit.clicked("Disconnect worker");
    assert!(
        kit.app.wait_until(WAIT, || kit
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.method == "DELETE" && request.path == "/api/experimental/worker/w1")),
        "{}",
        kit.app.text()
    );
    kit.wait_for("disconnected");
}

#[test]
fn connect_help_offers_a_worker_command_per_saved_profile() {
    let kit = Kit::new();
    servers::upsert(&kit.paths, direct("vps", "https://example.com"), None).unwrap();
    kit.run("machines.open");
    kit.wait_for("Desk");
    kit.clicked("＋ Connect a PC as a worker");
    kit.wait_for("Connect a PC as a worker");
    assert!(kit.app.text().contains("profile vps"), "{}", kit.app.text());
}
