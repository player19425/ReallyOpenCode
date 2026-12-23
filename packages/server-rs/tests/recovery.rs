//! Restart recovery and interrupt-cascade tests: start states from a real SQLite file and verify
//! that killed/restarted sessions and their descendants are settled and interruptible.

use opencode_server::session::CreateSessionInput;
use opencode_server::{AppState, ServerOptions};
use serde_json::{Value, json};

fn options(dir: &std::path::Path, db: &std::path::Path) -> ServerOptions {
    ServerOptions {
        directory: dir.to_path_buf(),
        hostname: "127.0.0.1".to_string(),
        port: 0,
        password: None,
        database: Some(db.to_path_buf()),
        ephemeral: false,
        version: "test".to_string(),
        stdio: false,
    }
}

fn open_message(id: &str) -> Value {
    json!({
        "id": id,
        "type": "assistant",
        "agent": "build",
        "model": { "providerID": "p", "id": "m" },
        "time": { "created": 2 },
        "content": [{
            "type": "tool",
            "id": "call_1",
            "name": "read",
            "state": { "status": "running", "input": { "path": "a" } },
            "time": { "created": 2, "ran": 2 }
        }]
    })
}

#[tokio::test]
async fn startup_settles_interrupted_sessions_and_releases_claims() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("recovery.db");
    let opts = options(dir.path(), &db);
    let state = AppState::new(opts.clone()).expect("state");
    let session = state
        .sessions()
        .create(CreateSessionInput {
            id: Some("ses_recover".into()),
            title: Some("Recovered".into()),
            ..Default::default()
        })
        .await
        .expect("session");
    assert_eq!(session["id"], "ses_recover");
    let mut stale = state
        .db()
        .get_session("ses_recover")
        .unwrap()
        .expect("stored");
    stale["time"]["busy"] = json!(10.0);
    stale["time"]["updated"] = json!(10.0);
    if let Some(obj) = stale.as_object_mut() {
        obj.remove("outcome");
    }
    state.db().upsert_session(&stale).unwrap();
    state
        .db()
        .insert_message("ses_recover", &open_message("msg_open"))
        .unwrap();
    state
        .db()
        .insert_message(
            "ses_recover",
            &json!({
                "id": "msg_shell",
                "type": "shell",
                "shellID": "sh_1",
                "command": "sleep 99",
                "status": "running",
                "time": { "created": 3 }
            }),
        )
        .unwrap();
    state
        .db()
        .put_claim("ses_recover", "dead-server", 1234, 10.0, 1)
        .unwrap();
    drop(state);

    let restarted = AppState::new(opts).expect("restarted state");
    let session = restarted
        .db()
        .get_session("ses_recover")
        .unwrap()
        .expect("session after restart");
    assert_eq!(session["outcome"], "interrupted");
    assert!(session["time"]["idle"].is_number());
    assert!(restarted.db().get_claim("ses_recover").unwrap().is_none());

    let message = restarted
        .db()
        .get_message("ses_recover", "msg_open")
        .unwrap()
        .expect("open message");
    assert_eq!(message["finish"], "error");
    assert!(message["time"]["completed"].is_number());
    assert_eq!(message["content"][0]["state"]["status"], "error");
    let shell = restarted
        .db()
        .get_message("ses_recover", "msg_shell")
        .unwrap()
        .expect("shell message");
    assert_eq!(shell["status"], "error");
    assert!(shell["time"]["completed"].is_number());

    let events = restarted.db().list_events("ses_recover", 0).unwrap();
    assert!(events.iter().any(|(_, event)| {
        event["type"] == "session.execution.interrupted" && event["data"]["reason"] == "restart"
    }));
}

#[tokio::test]
async fn interrupt_cleans_stale_session_and_descendants() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("interrupt.db");
    let state = AppState::new(options(dir.path(), &db)).expect("state");
    state
        .sessions()
        .create(CreateSessionInput {
            id: Some("ses_parent".into()),
            title: Some("Parent".into()),
            ..Default::default()
        })
        .await
        .expect("parent");
    state
        .sessions()
        .create(CreateSessionInput {
            id: Some("ses_child".into()),
            parent_id: Some("ses_parent".into()),
            title: Some("Child".into()),
            ..Default::default()
        })
        .await
        .expect("child");

    for (id, message_id) in [("ses_parent", "msg_parent"), ("ses_child", "msg_child")] {
        let mut session = state.db().get_session(id).unwrap().expect("session");
        if let Some(obj) = session.as_object_mut() {
            obj.remove("outcome");
        }
        session["time"]["busy"] = json!(20.0);
        state.db().upsert_session(&session).unwrap();
        state
            .db()
            .insert_message(id, &open_message(message_id))
            .unwrap();
        state
            .db()
            .put_claim(id, "dead-server", 9999, 20.0, 1)
            .unwrap();
    }

    // Even though no runner handle exists for these sessions, interrupt settles the whole tree.
    let interrupted = state
        .sessions()
        .stop_tree("ses_parent", "user")
        .await
        .expect("stop tree");
    assert!(interrupted);
    for (id, message_id) in [("ses_parent", "msg_parent"), ("ses_child", "msg_child")] {
        let session = state.db().get_session(id).unwrap().expect("session");
        assert_eq!(session["outcome"], "interrupted", "{id}");
        assert!(state.db().get_claim(id).unwrap().is_none(), "{id}");
        let message = state
            .db()
            .get_message(id, message_id)
            .unwrap()
            .expect("message");
        assert_eq!(message["finish"], "error", "{id}");
        assert!(events_have_reason(&state, id, "user"), "{id}");
    }

    // Interrupting an already clean session reports false and emits no new terminal event.
    let before = state.db().last_event_seq("ses_parent").unwrap();
    let again = state
        .sessions()
        .stop_tree("ses_parent", "user")
        .await
        .expect("second stop");
    assert!(!again);
    assert_eq!(state.db().last_event_seq("ses_parent").unwrap(), before);
}

fn events_have_reason(state: &AppState, session: &str, reason: &str) -> bool {
    state
        .db()
        .list_events(session, 0)
        .unwrap_or_default()
        .iter()
        .any(|(_, event)| {
            event["type"] == "session.execution.interrupted" && event["data"]["reason"] == reason
        })
}
