//! Side View panes drive OpenCode's real prompt/command pipeline, permissions and reasoning.

use crate::support;

use std::sync::Arc;

use bytes::Bytes;
use futures_util::StreamExt;
use opencode_api::transport::{BoxFuture, Request, Response, Transport};
use opencode_tui::Deps;
use opentui::prelude::*;
use serde_json::{Value, json};
use unicode_width::UnicodeWidthStr;

const MESSAGE: &str = "/api/session/ses_a/message";
const INBOX: &str = "/api/session/ses_a/inbox";

/// The prompt fixture's routes, plus the pane's own `/api/event` stream so its store comes online.
struct Fixture {
    inner: Arc<support::Fake>,
}

impl Transport for Fixture {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, String>> {
        if request.url.path() == "/api/event" {
            let connected = Bytes::from_static(
                b"data: {\"id\":\"evt_connected\",\"type\":\"server.connected\",\"data\":{}}\n\n",
            );
            let body = futures_util::stream::iter([Ok(connected)])
                .chain(futures_util::stream::pending::<Result<Bytes, String>>());
            return Box::pin(async move {
                Ok(Response {
                    status: 200,
                    headers: vec![("content-type".into(), "text/event-stream".into())],
                    body: Box::pin(body),
                })
            });
        }
        self.inner.send(request)
    }
}

struct Support {
    log: support::Log,
}

impl Support {
    fn requests(&self, method: &str, path: &str) -> Vec<Value> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.method == method && seen.path == path)
            .map(|seen| seen.body.clone())
            .collect()
    }
}

struct SideHarness {
    support: Support,
    app: opentui::testing::TestApp,
    tui: std::rc::Rc<opencode_tui::Tui>,
}

fn fixture(messages: Value, command: bool, permission: Option<Value>) -> (Support, Arc<dyn Transport>) {
    let inner = Arc::new(support::Fake::new(move |seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", MESSAGE) => (200, messages.clone()),
        ("GET", INBOX) => (200, json!({ "data": [] })),
        ("GET", "/api/permission/request") => (
            200,
            support::list(support::DIRECTORY, json!(permission.clone().into_iter().collect::<Vec<_>>())),
        ),
        ("GET", "/api/session/ses_a/permission") => (
            200,
            json!({ "data": permission.clone().into_iter().collect::<Vec<_>>() }),
        ),
        ("POST", path) if path.ends_with("/reply") => (204, Value::Null),
        ("GET", "/api/command") if command => {
            (200, support::list(support::DIRECTORY, json!([{ "name": "review" }])))
        }
        ("GET", "/api/fs/find") => (
            200,
            support::list(
                support::DIRECTORY,
                json!([{ "path": "src/lib.rs", "type": "file" }, { "path": "src", "type": "directory" }]),
            ),
        ),
        ("POST", path) if path.ends_with("/command") => (204, Value::Null),
        ("POST", path) if path.ends_with("/shell") => (204, Value::Null),
        ("POST", path) if path.ends_with("/interrupt") => (200, json!({ "interrupted": true })),
        _ => support::base(seen, support::DIRECTORY),
    }));
    let log = inner.log();
    let transport: Arc<dyn Transport> = Arc::new(Fixture { inner });
    (Support { log }, transport)
}

fn mount(messages: Value, command: bool) -> SideHarness {
    let (support, transport) = fixture(messages, command, None);
    let deps = Deps {
        config: support::config(support::decode(r#"{ "animations": false }"#)),
        route: support::session_route("ses_a"),
        events: false,
        ..support::deps(transport)
    };
    let harness = support::mount(150, 30, deps);
    let harness = SideHarness { support, app: harness.app, tui: harness.tui };
    harness.wait("catalog", || {
        harness.tui.local.catalog_ready() && !harness.tui.local.agents().is_empty()
    });
    harness
}

impl SideHarness {
    fn wait(&self, what: &str, check: impl Fn() -> bool) {
        let found = self.app.wait_until(support::WAIT, || {
            self.app.render();
            check()
        });
        assert!(found, "{what} never happened:\n{}", self.app.text());
    }

    fn wait_for(&self, text: &str) -> String {
        self.wait(text, || self.app.text().contains(text));
        self.app.text()
    }

    fn find(&self, needle: &str) -> (u16, u16) {
        let screen = self.app.text();
        for (y, line) in screen.lines().enumerate() {
            if let Some(byte) = line.find(needle) {
                // `str::find` reports bytes; the terminal needs display columns (wide glyphs such as ⇄ ⌕ ☰ ⋯).
                let x = line[..byte].width() as u16;
                return (x, y as u16);
            }
        }
        panic!("{needle:?} is not on screen:\n{screen}");
    }

    fn open(&self) {
        self.app.press("f6");
        self.app.render();
        assert!(self.tui.side_view.active(), "F6 opens Side View:\n{}", self.app.text());
        let screen = self.wait_for("Fix the parser");
        assert!(screen.contains("Build · Model M p"), "{screen}");
        assert!(screen.contains("alt+g agents · F6 back"), "{screen}");
    }
}

#[test]
fn side_view_pane_edits_and_submits_through_the_real_prompt_pipeline() {
    let h = mount(json!({ "data": [], "cursor": {} }), false);
    h.open();
    h.app.type_text("hello from side view");
    h.app.press("shift+return");
    h.app.type_text("second line");
    h.app.press("return");

    let found = h
        .app
        .wait_until(support::WAIT, || !h.support.requests("POST", "/api/session/ses_a/prompt").is_empty());
    assert!(found, "no prompt was sent:\n{}", h.app.text());
    let prompts = h.support.requests("POST", "/api/session/ses_a/prompt");
    assert_eq!(prompts[0]["text"], "hello from side view\nsecond line");
    assert_eq!(prompts[0]["delivery"], "steer");
}

#[test]
fn side_view_slash_lists_real_commands_and_never_sends_a_raw_slash() {
    let h = mount(json!({ "data": [], "cursor": {} }), true);
    h.open();

    h.app.type_text("/");
    let screen = h.wait_for("/compact");
    assert!(screen.contains("/rename"), "{screen}");

    // Escape closes the completion list without clearing the typed slash.
    h.app.press("escape");
    h.app.type_text("definitely_unknown");
    h.app.press("return");
    h.wait_for("Unknown command /definitely_unknown");
    assert!(h.support.requests("POST", "/api/session/ses_a/prompt").is_empty());

    // Clear with the real `prompt.clear` key, then submit a server command from the location catalog.
    h.app.press("ctrl+c");
    h.app.type_text("/review");
    h.app.render();
    h.app.press("return");
    h.app.render();
    h.app.press("return");
    let found = h
        .app
        .wait_until(support::WAIT, || !h.support.requests("POST", "/api/session/ses_a/command").is_empty());
    assert!(found, "no command was sent:\n{}", h.app.text());
    let commands = h.support.requests("POST", "/api/session/ses_a/command");
    assert_eq!(commands[0]["name"], "review");
    assert!(h.support.requests("POST", "/api/session/ses_a/prompt").is_empty());
}

#[test]
fn side_view_renders_expandable_reasoning() {
    let messages = json!({
        "data": [
            {
                "id": "msg_2", "type": "assistant", "agent": "build",
                "model": { "providerID": "p", "id": "m" },
                "time": { "created": 1500, "completed": 4000 }, "finish": "stop",
                "content": [
                    { "type": "reasoning", "text": "**Reading the parser**\n\nThe loop stops early.",
                      "time": { "created": 1500, "completed": 3000 } },
                    { "type": "text", "text": "The parser drops the last token." },
                ],
            },
            { "id": "msg_1", "type": "user", "text": "Why does the parser fail?", "time": { "created": 1000 } },
        ],
        "cursor": {},
    });
    let h = mount(messages, false);
    h.open();
    let screen = h.wait_for("+ Thought: Reading the parser");
    assert!(!screen.contains("The loop stops early."), "{screen}");

    let (x, y) = h.find("+ Thought: Reading the parser");
    h.app.click(x, y);
    let expanded = h.wait_for("The loop stops early.");
    assert!(expanded.contains("- Thought · 1.5s"), "{expanded}");
}

#[test]
fn side_view_clickable_menu_opens_find_and_filters_transcript() {
    let messages = json!({
        "data": [
            {
                "id": "msg_2", "type": "assistant", "agent": "build",
                "model": { "providerID": "p", "id": "m" },
                "time": { "created": 2000, "completed": 3000 }, "finish": "stop",
                "content": [{ "type": "text", "text": "Beta needle reply" }],
            },
            { "id": "msg_1", "type": "user", "text": "Alpha question", "time": { "created": 1000 } },
        ],
        "cursor": {},
    });
    let h = mount(messages, false);
    h.open();

    let (x, y) = h.find("⋯");
    h.app.click(x, y);
    h.wait_for("Session actions");
    let (x, y) = h.find("Find in session");
    h.app.click(x, y);
    h.wait_for("Filter transcript");
    h.app.type_text("needle");
    let filtered = h.wait_for("Beta needle reply");
    assert!(!filtered.contains("Alpha question"), "{filtered}");
    h.app.press("escape");
    h.wait_for("Alpha question");
}

#[test]
fn side_view_sidebar_button_opens_real_sidebar_plugins() {
    let h = mount(json!({ "data": [], "cursor": {} }), false);
    h.open();
    let (x, y) = h.find("☰");
    h.app.click(x, y);
    h.wait_for("Getting started");
}

#[test]
fn side_view_mention_completion_sends_agent_attachment() {
    let h = mount(json!({ "data": [], "cursor": {} }), false);
    h.open();
    h.app.type_text("@bu");
    h.wait_for("@build");
    h.app.press("return");
    h.app.type_text("hello");
    h.app.press("return");
    let found = h
        .app
        .wait_until(support::WAIT, || !h.support.requests("POST", "/api/session/ses_a/prompt").is_empty());
    assert!(found, "no prompt was sent:\n{}", h.app.text());
    let prompts = h.support.requests("POST", "/api/session/ses_a/prompt");
    assert_eq!(prompts[0]["text"], "@build hello");
    assert_eq!(prompts[0]["agents"][0]["name"], "build");
    assert_eq!(prompts[0]["agents"][0]["mention"]["text"], "@build");
}

#[test]
fn side_view_sidebar_overlay_opens_and_scrim_closes() {
    let h = mount(json!({ "data": [], "cursor": {} }), false);
    h.open();
    let (x, y) = h.find("⋯");
    h.app.click(x, y);
    h.wait_for("Session actions");
    h.app.type_text("float");
    h.wait_for("Float sidebar");
    let (x, y) = h.find("Float sidebar");
    h.app.click(x, y);
    h.wait_for("Getting started");
    // A click over the dark scrim outside the floating panel closes it.
    h.app.click(10, 10);
    let closed = h.app.wait_until(support::WAIT, || {
        h.app.render();
        !h.app.text().contains("Getting started")
    });
    assert!(closed, "floating sidebar stayed:\n{}", h.app.text());
}

#[test]
fn side_view_file_mention_attaches_real_file() {
    let h = mount(json!({ "data": [], "cursor": {} }), false);
    h.open();
    h.app.type_text("@lib");
    h.wait_for("@src/lib.rs");
    h.app.press("return");
    h.app.type_text("check this");
    h.app.press("return");
    let found = h
        .app
        .wait_until(support::WAIT, || !h.support.requests("POST", "/api/session/ses_a/prompt").is_empty());
    assert!(found, "no prompt was sent:\n{}", h.app.text());
    let prompts = h.support.requests("POST", "/api/session/ses_a/prompt");
    assert_eq!(prompts[0]["text"], "@src/lib.rs check this");
    assert_eq!(prompts[0]["files"][0]["name"], "src/lib.rs");
    let uri = prompts[0]["files"][0]["uri"].as_str().unwrap_or_default();
    assert!(uri.starts_with("file://") && uri.ends_with("/project/src/lib.rs"), "{uri}");
    assert_eq!(prompts[0]["files"][0]["mention"]["text"], "@src/lib.rs");
}

#[test]
fn side_view_shell_mode_uses_session_shell() {
    let h = mount(json!({ "data": [], "cursor": {} }), false);
    h.open();
    h.app.press("!");
    h.app.type_text("ls -la");
    h.app.press("return");
    let found = h
        .app
        .wait_until(support::WAIT, || !h.support.requests("POST", "/api/session/ses_a/shell").is_empty());
    assert!(found, "no shell command was sent:\n{}", h.app.text());
    let shells = h.support.requests("POST", "/api/session/ses_a/shell");
    assert_eq!(shells[0]["command"], "ls -la");
}

#[test]
fn side_view_permission_dock_keeps_composer_focus_and_replies() {
    let permission = json!({
        "id": "per_1", "sessionID": "ses_a", "action": "shell",
        "resources": ["rm -rf /tmp/x"], "save": ["rm -rf /tmp/x"],
    });
    let (support, transport) = fixture(json!({ "data": [], "cursor": {} }), false, Some(permission));
    let deps = Deps {
        config: support::config(support::decode(r#"{ "animations": false }"#)),
        route: support::session_route("ses_a"),
        events: false,
        ..support::deps(transport)
    };
    let harness = support::mount(150, 30, deps);
    let h = SideHarness { support, app: harness.app, tui: harness.tui };
    h.wait("catalog", || h.tui.local.catalog_ready() && !h.tui.local.agents().is_empty());
    h.open();

    let screen = h.wait_for("Permission required");
    assert!(screen.contains("Allow once"), "{screen}");
    // The dock does not steal the composer: typing still lands in the pane's prompt.
    h.app.type_text("still typing");
    h.app.render();
    assert!(h.app.text().contains("still typing"), "{}", h.app.text());

    // `alt+p` focuses the permission prompt (real layer), then Enter accepts the highlighted choice.
    h.app.press("alt+p");
    h.app.press("return");
    let found = h
        .app
        .wait_until(support::WAIT, || !h.support.requests("POST", "/api/session/ses_a/permission/per_1/reply").is_empty());
    assert!(found, "no permission reply:\n{}", h.app.text());
    let replies = h.support.requests("POST", "/api/session/ses_a/permission/per_1/reply");
    assert_eq!(replies[0]["decision"], "once");
}
