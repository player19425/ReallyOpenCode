//! Fork a session in full or before a selected prompt.

use opencode_api::generated::{
    SessionForkInput, SessionMessageCompaction, SessionMessageGetInput, SessionMessageID, SessionMessageInfo,
};
use opencode_tui_ui::dialog::{DIALOG_LIST_INSET, layout_with};
use opencode_tui_ui::motion::Spinner;
use serde_json::json;

use crate::dialogs::ro_tools::call_json;
use crate::dialogs::timeline::{time, with_prompts};
use crate::prelude::*;

pub type OnMove = Rc<dyn Fn(&Tui, Option<String>)>;

/// Sentinel value for the "keep only from last compaction" fork option.
const TRIM_MARK: &str = "__opencode_fork_trim__";

/// `DialogFork`. With `message`, it forks before that prompt at once, as the message actions do.
pub fn show(tui: &Tui, session: SessionID, message: Option<String>, on_move: OnMove) {
    if let Some(message) = message {
        fork(tui, session, Some(message), false);
        return;
    }
    let weak = tui.weak();
    with_prompts(tui, &session.clone(), move |tui, mut prompts| {
        let boundary = tui.data.read(|state| {
            state.session(&session)?.revert.as_ref().map(|r| r.message_id.0.clone())
        });
        if let Some(id) = boundary && let Some(i) = prompts.iter().position(|(mid, ..)| *mid == id) {
            prompts.truncate(i);
        }
        let pick = |message: Option<String>| {
            let session = session.clone();
            bind!(tui, |tui, _: &opencode_tui_ui::dialog::Dialogs| {
                if message.as_deref() == Some(TRIM_MARK) {
                    fork(&tui, session.clone(), None, true)
                } else {
                    fork(&tui, session.clone(), message.clone(), false)
                }
            })
        };
        let has_compaction = tui.data.read(|state| {
            state.messages(&session).iter().any(|message| {
                matches!(
                    message,
                    SessionMessageInfo::Compaction(SessionMessageCompaction::Completed(done))
                        if !done.summary.trim().is_empty()
                )
            })
        });
        let mut options: Vec<_> = vec![SelectOption::new("Full session", None).on_select(pick(None))];
        if has_compaction {
            options.push(
                SelectOption::new("Full session · keep only from last compaction", Some(TRIM_MARK.to_owned()))
                    .description("Fork the whole chat, then remove messages older than its newest completed compaction summary")
                    .footer("compressed")
                    .on_select(pick(Some(TRIM_MARK.to_owned()))),
            );
        }
        options.extend(prompts.into_iter().rev().map(|(id, title, created)| {
            SelectOption::new(title, Some(id.clone())).footer(time(created)).on_select(pick(Some(id)))
        }));
        tui.dialogs.replace(
            move |cx| {
                let mut props = SelectProps::new("Fork session", options.clone());
                let on_move = on_move.clone();

                props.current = Some(None);
                props.on_move = Some(Rc::new(bind!(weak, |tui, option: &SelectOption<Option<String>>| on_move(
                    &tui,
                    option.value.clone()
                ))));
                select::select(cx, props).0
            },
            None,
            large(),
        );
    });
}

/// Open the fork with the selected prompt ready to edit. A prompt older than the loaded messages comes from the server
/// first; when it can't, the fork fails as one the server refused does. With `trimmed`, the new fork then removes
/// messages older than its newest completed compaction summary.
fn fork(tui: &Tui, session: SessionID, message: Option<String>, trimmed: bool) {
    pending(tui);
    let loaded =
        message.as_deref().and_then(|message| tui.data.read(|state| state.message(&session, message).cloned()));
    let get = message
        .clone()
        .filter(|_| loaded.is_none())
        .map(|message| SessionMessageGetInput { session_id: session.clone(), message_id: SessionMessageID(message) });
    let client = tui.data.client().clone();
    let input = SessionForkInput { session_id: session, before: message.map(SessionMessageID) };
    tui.app.spawn(
        async move {
            let fetched = match get {
                Some(get) => Some(client.session_message_get(&get).await?),
                None => None,
            };
            let info = client.session_fork(&input).await?;
            let trim = if trimmed {
                Some(
                    call_json(
                        &client,
                        "POST",
                        format!("/api/session/{}/trim", info.id.0),
                        Some(json!({})),
                    )
                    .await,
                )
            } else {
                None
            };
            Ok::<_, opencode_api::error::Error>((info, fetched, trim))
        },
        bind!(tui, |tui, _, result| {
            tui.dialogs.clear();
            let (info, fetched, trim) = match result {
                Ok(value) => value,
                Err(error) => {
                    tui.toasts.show(
                        ToastOptions::new(Variant::Error, error.to_string()).duration(Duration::from_millis(5000)),
                    );
                    return;
                }
            };
            let prompt = loaded.or(fetched).as_ref().and_then(|message| prompt(&tui, message));
            let id = info.id.clone();
            tui.data.remember(info);
            tui.navigate(Route::Session { id: id.clone() });
            // After the composer mounts: a prompt with `media:` refs reaches it only once their bytes are read back.
            if let Some(prompt) = prompt {
                crate::routes::session::actions::append_prompt(&tui, &id, prompt, false);
            }
            match trim {
                Some(Ok(value)) => {
                    let removed = value.pointer("/data/removed").and_then(Value::as_u64).unwrap_or(0);
                    let text = if removed > 0 {
                        format!("Forked session · removed {removed} older message(s)")
                    } else {
                        "Forked session (no completed compaction to trim)".to_owned()
                    };
                    tui.toasts.show(
                        ToastOptions::new(Variant::Success, text).duration(Duration::from_millis(4000)),
                    );
                }
                Some(Err(error)) => {
                    tui.toasts.show(
                        ToastOptions::new(
                            Variant::Warning,
                            format!("Forked session, but could not trim history: {error}"),
                        )
                        .duration(Duration::from_millis(5000)),
                    );
                }
                None => {
                    tui.toasts.show(
                        ToastOptions::new(Variant::Success, "Forked session")
                            .duration(Duration::from_millis(4000)),
                    );
                }
            }
        }),
    );
}

/// The text of `message`, a user message, as the composer restores it.
fn prompt(tui: &Tui, message: &SessionMessageInfo) -> Option<Value> {
    let SessionMessageInfo::User(user) = message else { return None };
    let projected = crate::routes::session::actions::projected(
        &user.text,
        user.files.as_deref(),
        user.agents.as_deref(),
        user.skills.as_deref(),
    );
    Some(crate::routes::session::actions::restored(&tui.app, projected))
}

/// The pending view: the header and a spinner, at the list inset.
fn pending(tui: &Tui) {
    tui.dialogs.replace(
        move |cx| {
            let spinner = Spinner::new(&cx.app).color(cx.theme.text.muted).label("Forking session…");
            layout_with(cx, &header(cx, HeaderProps::new("Fork session")), &spinner, None, DIALOG_LIST_INSET, 1)
        },
        None,
        large(),
    );
}

fn large() -> DialogOptions {
    DialogOptions::new(DialogSize::Large)
}
