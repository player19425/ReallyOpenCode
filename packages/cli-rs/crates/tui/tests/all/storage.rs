//! `/storage` opens a detailed English storage dialog; legacy footprints load on demand.

use crate::support::{self, DIRECTORY, Fake, Harness, Log, deref_harness};

use std::sync::Arc;

use opencode_tui::{Deps, Route};
use serde_json::json;

struct Storage {
    harness: Harness,
    seen: Log,
}

deref_harness!(Storage);

fn storage_payload() -> serde_json::Value {
    json!({
        "data": {
            "summary": {
                "nativeBytes": 2048u64, "nativePath": "/data/native/opencode.db",
                "nativeSessions": 1, "nativeArchived": 0, "nativeMessages": 2, "nativeDataBytes": 150,
                "legacyBytes": 8_836_046_848u64, "legacyError": null, "legacyPath": "/data/opencode.db",
                "legacySessions": 1, "legacyMessages": 4108, "legacyAllowed": true,
            },
            "sessions": [
                {
                    "id": "ses_legacy", "title": "Licencia de opencode", "directory": DIRECTORY,
                    "updated": 1, "messages": 4108, "source": "legacy",
                },
                {
                    "id": "ses_native", "title": "Native chat", "directory": DIRECTORY,
                    "updated": 1, "messages": 2, "archived": false, "source": "native",
                    "messageBytes": 100, "partBytes": 50, "inboxBytes": 0, "eventBytes": 0,
                },
            ],
        },
    })
}

fn open() -> Storage {
    let fake = Fake::new(|seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/api/experimental/storage") => (200, storage_payload()),
        ("GET", path) if path.starts_with("/api/experimental/storage/legacy/") => (
            200,
            json!({ "data": { "id": "ses_legacy", "messages": 4108, "messageBytes": 4096, "partBytes": 2048 } }),
        ),
        ("POST", path) if path.ends_with("/replace-from-legacy") => (
            200,
            json!({ "data": { "id": "ses_legacy", "messages": 4108, "title": "Licencia de opencode" } }),
        ),
        _ => support::base(seen, DIRECTORY),
    });
    let seen = fake.log();
    let deps = Deps {
        config: support::config(support::decode(r#"{ "animations": false }"#)),
        route: Route::Home,
        ..support::deps(Arc::new(fake))
    };
    let harness = support::mount(140, 50, deps);
    harness.wait_for("Model M");
    Storage { harness, seen }
}

fn click(h: &Storage, text: &str) {
    let (x, y) = h.find(text);
    h.app.click(x, y);
    h.app.advance(std::time::Duration::from_millis(2));
}

fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn storage_slash_opens_detailed_storage_and_lists_legacy_chats() {
    let h = open();
    h.app.type_text("/storage");
    h.app.press("return");
    let screen = h.wait_for("Native database:");
    for row in [
        "Storage details",
        "Browse native chats",
        "Largest native chats",
        "Archive inactive chats…",
        "Archived chats",
        "OpenCode chats (read-only)",
        "Export to OpenCode…",
    ] {
        assert!(screen.contains(row), "{row:?} missing:\n{screen}");
    }
    assert!(screen.contains("1 chats (0 archived)"), "{screen}");
    let requested = h
        .seen
        .lock()
        .unwrap()
        .iter()
        .any(|seen| seen.method == "GET" && seen.path == "/api/experimental/storage");
    assert!(requested, "the storage endpoint was not read");

    // Overview reports paths, sizes and counts for both databases.
    click(&h, "Storage details");
    let details = flat(&h.wait_for("Storage details"));
    assert!(details.contains("Native database"), "{details}");
    assert!(details.contains("OpenCode database (read-only)"), "{details}");
    assert!(details.contains("/data/native/opencode.db"), "{details}");
    assert!(details.contains("/data/opencode.db"), "{details}");
    click(&h, "← Back to storage");
    h.wait_for("Browse native chats");

    // OpenCode chats are read-only and detailed; selecting one shows actions and loads size on demand.
    click(&h, "OpenCode chats (read-only)");
    let list = h.wait_for("Licencia de opencode");
    assert!(list.contains("4108 messages"), "{list}");
    click(&h, "Licencia de opencode");
    let detail = h.wait_for("Replace from OpenCode…");
    assert!(detail.contains("Load message & part size…"), "{detail}");
    assert!(detail.contains("read-only"), "{detail}");
    click(&h, "Load message & part size…");
    let loaded = h.wait_for("Total footprint");
    assert!(loaded.contains("Message data") && loaded.contains("Part data"), "{loaded}");
    let footprint = h
        .seen
        .lock()
        .unwrap()
        .iter()
        .any(|seen| seen.method == "GET" && seen.path == "/api/experimental/storage/legacy/ses_legacy");
    assert!(footprint, "the per-chat footprint endpoint was not read");

    // Replacing the native copy asks for confirmation first.
    click(&h, "Replace from OpenCode…");
    let confirm = flat(&h.wait_for("Only the native copy is overwritten"));
    assert!(confirm.contains("Replace native copy"), "{confirm}");
    assert!(confirm.contains("Cancel"), "{confirm}");
}

#[test]
fn native_chat_archive_confirmation_is_clear_and_explains_that_messages_are_kept() {
    let h = open();
    h.tui.keymap.dispatch("ro.storage", None);
    h.wait_for("Browse native chats");
    click(&h, "Browse native chats");
    let list = h.wait_for("Native chats · 1");
    assert!(list.contains("Native chat"), "{list}");
    assert!(list.contains("150 B"), "{list}");
    click(&h, "2 messages · updated");
    let confirm = flat(&h.wait_for("Archive \"Native chat\"?"));
    assert!(confirm.contains("messages stay in the ReallyOpenCode database"), "{confirm}");
    assert!(confirm.contains("does not free disk space"), "{confirm}");
    assert!(confirm.contains("OpenCode"), "{confirm}");
}
