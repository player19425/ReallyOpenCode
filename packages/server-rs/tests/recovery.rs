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
    // Disable automatic continuation here so this test covers the settle-only path.
    std::fs::write(
        dir.path().join("reallyopencode.json"),
        r#"{"resume_on_restart": false}"#,
    )
    .unwrap();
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

#[tokio::test]
async fn restart_resumes_with_continuation_only_below_attempt_cap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("resume.db");
    std::fs::write(
        dir.path().join("reallyopencode.json"),
        r#"{"resume_on_restart": true, "max_restart_resumes": 2}"#,
    )
    .unwrap();
    let opts = options(dir.path(), &db);
    let state = AppState::new(opts.clone()).expect("state");
    for (id, attempts) in [("ses_below_cap", 1), ("ses_at_cap", 2)] {
        state
            .sessions()
            .create(CreateSessionInput {
                id: Some(id.into()),
                title: Some(id.into()),
                model: Some(json!({ "providerID": "missing", "id": "missing" })),
                ..Default::default()
            })
            .await
            .expect("session");
        let mut stale = state.db().get_session(id).unwrap().expect("stored");
        if let Some(obj) = stale.as_object_mut() {
            obj.remove("outcome");
        }
        stale["time"]["busy"] = json!(10.0);
        state.db().upsert_session(&stale).unwrap();
        state
            .db()
            .put_claim(id, "dead-server", 1234, 10.0, 1)
            .unwrap();
        state.db().update_claim_attempts(id, attempts).unwrap();
    }
    drop(state);

    let restarted = AppState::new(opts).expect("restarted");
    // The session with attempts left gets a continuation prompt; the other stays interrupted.
    let has_continuation = |id: &str| {
        restarted
            .db()
            .list_inbox(id)
            .unwrap()
            .into_iter()
            .chain(restarted.db().list_messages(id).unwrap())
            .any(|item| {
                item.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| item.pointer("/payload/text").and_then(Value::as_str))
                    .is_some_and(|text| text.contains("interrupted by a server restart"))
            })
    };
    assert!(has_continuation("ses_below_cap"), "continuation prompt should be injected");
    let at_cap = has_continuation("ses_at_cap");
    assert!(!at_cap, "capped session must not be resumed");
    let settled = restarted
        .db()
        .get_session("ses_at_cap")
        .unwrap()
        .expect("session");
    assert_eq!(settled["outcome"], "interrupted");
}

#[tokio::test]
async fn interrupt_is_single_session_and_resume_redelivers_parked_inbox() {
    use opencode_server::session::PromptRequest;

    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("interrupt-single.db");
    let state = AppState::new(options(dir.path(), &db_path)).expect("state");
    for (id, parent) in [
        ("ses_parent", None),
        ("ses_child", Some("ses_parent")),
        ("ses_grand", Some("ses_child")),
    ] {
        state
            .sessions()
            .create(CreateSessionInput {
                id: Some(id.into()),
                parent_id: parent.map(str::to_string),
                title: Some(id.into()),
                model: Some(json!({ "providerID": "missing", "id": "missing" })),
                ..Default::default()
            })
            .await
            .expect("session");
        let mut session = state.db().get_session(id).unwrap().expect("stored");
        if let Some(obj) = session.as_object_mut() {
            obj.remove("outcome");
        }
        session["time"]["busy"] = json!(20.0);
        state.db().upsert_session(&session).unwrap();
        state
            .db()
            .put_claim(id, "dead-server", 9999, 20.0, 1)
            .unwrap();
    }

    // A single-session interrupt must leave both descendants untouched (no HTTP cascade).
    let interrupted = state
        .sessions()
        .interrupt_session("ses_parent", Some(false))
        .await
        .expect("interrupt parent");
    assert!(interrupted);
    assert_eq!(
        state.db().get_session("ses_parent").unwrap().unwrap()["outcome"],
        "interrupted"
    );
    for descendant in ["ses_child", "ses_grand"] {
        let session = state.db().get_session(descendant).unwrap().unwrap();
        assert!(
            session.get("outcome").is_none_or(Value::is_null),
            "{descendant} was cascaded"
        );
        assert!(
            state.db().get_claim(descendant).unwrap().is_some(),
            "{descendant} claim was released"
        );
    }

    // Park an inbox item without waking the child, then interrupt with resume=true: the item survives and is
    // delivered once the turn settles.
    state
        .sessions()
        .prompt(
            "ses_child",
            PromptRequest {
                id: Some("msg_parked".into()),
                text: "keep going".into(),
                resume: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("parked prompt");
    assert_eq!(state.db().list_inbox("ses_child").unwrap().len(), 1);
    state
        .sessions()
        .interrupt_session("ses_child", Some(true))
        .await
        .expect("interrupt child with resume");
    assert!(
        state.db().list_inbox("ses_child").unwrap().is_empty(),
        "parked prompt should be delivered, not dropped"
    );
    let delivered = state
        .db()
        .get_message("ses_child", "msg_parked")
        .unwrap()
        .expect("parked prompt delivered as a message");
    assert_eq!(delivered["text"], json!("keep going"));
    // The grandchild was still not cascaded by the child's interrupt.
    assert!(state.db().get_claim("ses_grand").unwrap().is_some());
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
