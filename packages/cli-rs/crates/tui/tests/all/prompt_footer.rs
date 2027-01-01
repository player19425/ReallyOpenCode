//! Goal footer updates across pending reads and mount changes.

use crate::support::{self, DIRECTORY, Harness};

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use opencode_api::memory::{Memory, Route as MemoryRoute};
use opencode_api::transport::{BoxFuture, Request, Response, Transport};
use opencode_tui::Deps;
use opentui::prelude::MousePointer;
use serde_json::{Value, json};

const GET: &str = "/api/rpc/opencode.goal/get";

/// The in-memory server, which holds each goal read until [`Gated::release`], and counts the reads asked for.
#[derive(Clone)]
struct Gated {
    memory: Memory,
    gate: Arc<tokio::sync::Semaphore>,
    reads: Arc<AtomicUsize>,
}

impl Gated {
    fn new(open: bool) -> Self {
        let gate = Arc::new(tokio::sync::Semaphore::new(if open { 1000 } else { 0 }));
        Self { memory: Memory::new(routes()), gate, reads: Arc::default() }
    }

    fn release(&self) {
        self.gate.add_permits(1);
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    fn sent(&self, path: &str) -> Vec<opencode_api::memory::Logged> {
        self.memory.requests().into_iter().filter(|logged| logged.path == path).collect()
    }

    fn paused(&self) {
        self.memory.emit(&json!({
            "id": "evt_goal", "created": 3, "type": "rpc.opencode.goal.changed",
            "location": { "directory": DIRECTORY },
            "data": { "sessionID": "ses_a", "goal": goal("paused", Some("Paused by the user")) },
        }));
    }
}

impl Transport for Gated {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, String>> {
        let held = request.url.path() == GET;
        Box::pin(async move {
            if held {
                self.reads.fetch_add(1, Ordering::SeqCst);
                self.gate.acquire().await.map_err(|error| error.to_string())?.forget();
            }
            self.memory.send(request).await
        })
    }
}

fn goal(status: &str, reason: Option<&str>) -> Value {
    json!({ "objective": "Ship the sidebar", "status": status, "reason": reason })
}

fn routes() -> Vec<MemoryRoute> {
    let list = |data: Value| support::list(DIRECTORY, data);
    let session = support::catalog_session();
    let mut routes = vec![
        MemoryRoute::json("GET", "/api/location", 200, &support::location(DIRECTORY)),
        MemoryRoute::json("GET", "/api/vcs", 200, &list(json!({ "branch": { "current": "main", "default": "main" } }))),
        MemoryRoute::json("GET", "/api/agent", 200, &list(json!([support::agent("build", "primary", false)]))),
        MemoryRoute::json("GET", "/api/model", 200, &list(json!([support::model("p", "m", "Model M")]))),
        MemoryRoute::json("GET", "/api/session", 200, &json!({ "data": [session], "cursor": {} })),
        MemoryRoute::json("POST", GET, 200, &json!({ "output": goal("active", None) })),
        MemoryRoute::body("POST", "/api/session/ses_a/command", 204, None, Vec::new()),
    ];
    routes.extend(support::session_routes(&session));
    routes
}

/// Session `ses_a`, `width` columns wide, over `server`. With `events`, the event stream's `server.connected` reads
/// the goal again, at a time the test does not control.
fn mount(server: &Gated, width: u16, events: bool) -> Harness {
    let config = json!({ "animations": false, "plugins": [] });
    let deps = Deps {
        config: support::config(support::decode(&config.to_string())),
        events,
        ..support::deps(Arc::new(server.clone()))
    };
    let h = support::mount(width, 30, deps);
    h.wait_for("Fix the parser");
    h
}

#[test]
fn a_change_event_before_the_first_read_returns_wins() {
    let server = Gated::new(false);
    let h = mount(&server, 100, true);
    // The event stream's `server.connected` may read it again. It comes on the stream before the change, so that
    // read is older too.
    h.wait("the goal read to go out", || server.reads() >= 1);
    server.paused();
    h.wait_for("◎ goal paused");
    (0..2).for_each(|_| server.release());
    h.wait("the reads to be answered", || server.memory.in_flight() == 0 && server.sent(GET).len() == server.reads());
    h.app.wait_until(std::time::Duration::from_millis(100), || false);
    h.app.render();
    assert!(h.app.text().contains("◎ goal paused"), "the stale reply showed the active goal:\n{}", h.app.text());
}

#[test]
fn a_remount_while_the_read_is_pending_keeps_the_read() {
    let server = Gated::new(false);
    let h = mount(&server, 100, false);
    // Without the event stream, the mount's read is the only one.
    h.wait("the goal read to go out", || server.reads() == 1);
    let reads = server.reads();
    h.app.type_text("!");
    h.wait_for("esc exit shell mode");
    h.app.press("escape");
    h.wait_gone("exit shell mode");
    server.gate.add_permits(reads);
    h.wait_for("◎ goal");
    assert_eq!(server.reads(), reads);
}

#[test]
fn the_busy_footer_shrinks_on_a_narrow_terminal() {
    let server = Gated::new(true);
    let h = mount(&server, 40, true);
    let screen = h.wait_for("◎ goal");
    let row = screen.lines().find(|line| line.contains("◎ goal")).unwrap();
    assert!(row.trim_end().chars().count() <= 40, "{screen}");
}

/// A session with 176.0K context tokens at 17% and a $3.11 cost.
fn mount_usage(config: Value) -> Harness {
    let session = support::merge(support::catalog_session(), json!({ "cost": 3.11 }));
    let model = support::merge(
        support::model("p", "m", "Model M"),
        json!({ "limit": { "context": 1_035_000, "output": 100 } }),
    );
    let messages = vec![
        json!({
            "id": "msg_2", "type": "assistant", "agent": "build",
            "model": { "providerID": "p", "id": "m" },
            "time": { "created": 2, "completed": 3 }, "finish": "stop",
            "tokens": { "input": 176_000, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
            "content": [{ "type": "text", "text": "Done" }],
        }),
        support::user("msg_1", 1, "Hello"),
    ];
    let list = |data: Value| support::list(DIRECTORY, data);
    let paths = ["/api/provider", "/api/command", "/api/skill", "/api/reference", "/api/form"];
    let mut routes = vec![
        MemoryRoute::json("GET", "/api/location", 200, &support::location(DIRECTORY)),
        MemoryRoute::json("GET", "/api/vcs", 200, &list(json!({ "branch": { "current": "main", "default": "main" } }))),
        MemoryRoute::json("GET", "/api/agent", 200, &list(json!([support::agent("build", "primary", false)]))),
        MemoryRoute::json("GET", "/api/model", 200, &list(json!([model]))),
        MemoryRoute::json("GET", "/api/session", 200, &json!({ "data": [session], "cursor": {} })),
        MemoryRoute::json("POST", GET, 200, &json!({ "output": goal("active", None) })),
        MemoryRoute::body("POST", "/api/session/ses_a/command", 204, None, Vec::new()),
        MemoryRoute::json("GET", "/api/session/ses_a/message", 200, &json!({ "data": messages, "cursor": {} })),
    ];
    for path in paths {
        routes.push(MemoryRoute::json("GET", path, 200, &list(json!([]))));
    }
    routes.extend(support::session_routes(&session).into_iter().filter(|route| !route.path.ends_with("/message")));
    let deps = Deps {
        config: support::config(support::decode(&config.to_string())),
        events: false,
        ..support::deps(Arc::new(Memory::new(routes)))
    };
    let h = support::mount(100, 30, deps);
    h.wait_for("Fix the parser");
    h
}

#[test]
fn usage_panel_toggles_independently_of_footer_context() {
    let h = mount_usage(json!({ "animations": false, "plugins": [], "session": { "footer_usage": false } }));
    h.wait_for("176.0K (17%) · $3.11");
    h.app.resize(160, 60);
    let screen = h.wait_for("Turns:");
    assert_eq!(screen.matches("Turns:").count(), 1, "{screen}");
    let toggle = |enabled| {
        opencode_tui::dialogs::settings::show(&h.tui, Some("reallyopencode.usage.enabled"));
        h.wait_for("Usage panel");
        h.app.press("return");
        assert_eq!(h.tui.ro.value(&["usage", "enabled"]), Some(json!(enabled)));
        h.app.press("escape");
    };
    toggle(false);
    h.wait_gone("▼ Usage");
    let screen = h.wait_for("176.0K (17%) · $3.11");
    assert!(!screen.contains("Turns:"), "{screen}");
    toggle(true);
    h.wait_for("Turns:");
    h.app.resize(40, 30);
    h.wait_for("176.0K (17%)");
}

#[test]
fn an_idle_session_footer_shows_directory_branch_and_opens_it() {
    let h = mount(&Gated::new(false), 80, false);
    h.wait_for("commands");
    let (x, y) = h.find("/project:main");
    h.app.click(x, y);
    let dialog = h.wait_for("Working directory");
    assert!(dialog.contains("Copy path"), "{dialog}");
    h.app.press("escape");
    h.wait_gone("Working directory");
}

// The interrupt hint replaces the location; the two shortcut labels remain interactive.
#[test]
fn a_running_session_footer_has_no_directory_to_click() {
    let h = mount(&Gated::new(false), 80, false);
    h.wait_for("/project:main");
    let (directory, row) = h.find("/project:main");
    let started = support::event("ses_a", "session.execution.started", 1, json!({ "sessionID": "ses_a" }));
    h.tui.data.apply(Some(started));
    h.wait_gone("/project:main");
    h.app.click(directory, row);
    assert!(!h.tui.dialogs.is_open());
    assert_eq!(h.app.mouse_pointer(), MousePointer::DEFAULT);
    for label in ["agents", "commands"] {
        let (x, y) = h.find(label);
        h.app.click(x, y);
        assert_eq!(h.app.mouse_pointer(), MousePointer::POINTER, "{label}");
    }
    h.wait_for("Search commands");
}
