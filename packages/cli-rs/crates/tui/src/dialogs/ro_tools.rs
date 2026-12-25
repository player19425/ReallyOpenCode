//! ReallyOpenCode maintenance dialogs: `/convertback`, `/storage` and `/fakecontext`.

use opencode_api::client::{Body, Call};
use opencode_tui_ui::prompt::{PromptProps, prompt};
use opencode_tui_ui::select::{Select, SelectOption, SelectProps, select};
use serde_json::{Value, json};

use crate::prelude::*;

pub fn install(tui: &Rc<Tui>) {
    let commands = vec![
        TuiCommand::new("ro.convertback", bind!(tui, |tui, _, _| convertback(&tui)))
            .bind(Bind::Off)
            .title("Convert chat back to OpenCode format")
            .group("Session")
            .palette()
            .slash("convertback"),
        TuiCommand::new("ro.storage", bind!(tui, |tui, _, _| storage(&tui)))
            .bind(Bind::Off)
            .title("Storage usage and cleanup")
            .group("System")
            .palette()
            .slash("storage"),
        TuiCommand::new("ro.fakecontext", bind!(tui, |tui, _, _| fakecontext(&tui)))
            .bind(Bind::Off)
            .title("Fake Context editor")
            .group("Session")
            .palette()
            .slash("fakecontext"),
    ];
    tui.keymap.install("reallyopencode tools", [KeymapLayer::global(commands)]);
}

fn call_json(client: &opencode_api::client::Client, method: &'static str, path: String, body: Option<Value>) -> impl std::future::Future<Output = Result<Value, String>> + Send + 'static {
    let client = client.clone();
    async move {
        let mut call = Call::new(method, path, 200, &[]);
        call.body = body.map(Body::Json);
        client.reply(call).await.map_err(|error| error.to_string())
    }
}

fn bytes(n: f64) -> String {
    if n >= 1_073_741_824.0 {
        format!("{:.1} GB", n / 1_073_741_824.0)
    } else if n >= 1_048_576.0 {
        format!("{:.1} MB", n / 1_048_576.0)
    } else if n >= 1024.0 {
        format!("{:.1} KB", n / 1024.0)
    } else {
        format!("{n:.0} B")
    }
}

fn toast(tui: &Tui, variant: Variant, text: impl Into<String>) {
    tui.toasts
        .show(ToastOptions::new(variant, text.into()).duration(Duration::from_millis(4000)));
}

fn open_select(
    tui: &Tui,
    title: impl Into<String>,
    description: Option<String>,
    rows: Vec<SelectOption<String>>,
    on_select: impl Fn(&Tui, SelectOption<String>) + 'static,
) {
    let weak = tui.weak();
    let title = title.into();
    let on_select: Rc<dyn Fn(&Tui, SelectOption<String>)> = Rc::new(on_select);
    tui.dialogs.replace(
        move |cx| {
            let mut props = SelectProps::new(title.clone(), rows.clone());
            props.description = description.clone();
            props.search_in_title = true;
            let (weak, on_select) = (weak.clone(), on_select.clone());
            props.on_select = Some(Rc::new(move |option| {
                if let Some(tui) = weak.upgrade() {
                    on_select(&tui, option.clone());
                }
            }));
            let (view, _) = select(cx, props);
            view
        },
        None,
        DialogOptions::default(),
    );
}

// ---- /convertback ----------------------------------------------------------

fn convertback(tui: &Tui) {
    let client = tui.data.client().clone();
    tui.app.spawn(
        call_json(&client, "GET", "/api/session?limit=100&order=desc".to_owned(), None),
        bind!(tui, |tui, _, result| match result {
            Ok(value) => convertback_list(&tui, value),
            Err(error) => toast(&tui, Variant::Error, format!("No se pudieron leer las sesiones: {error}")),
        }),
    );
}

fn convertback_list(tui: &Tui, value: Value) {
    let rows: Vec<SelectOption<String>> = value["data"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|session| {
            let id = session.get("id")?.as_str()?.to_owned();
            let title = session.get("title").and_then(Value::as_str).unwrap_or("(sin título)");
            let source = if session.get("revert").is_some() { " · revert" } else { "" };
            let mut option = SelectOption::new(format!("{title}{source}"), id);
            option.description = Some(format!("{} · {}", session.get("id").and_then(Value::as_str).unwrap_or(""), session.pointer("/location/directory").and_then(Value::as_str).unwrap_or("")));
            Some(option)
        })
        .collect();
    open_select(tui, "Convertback — elegir chat", Some("Escribe la sesión en la base original de OpenCode (con backup). Si ya existe, se avisará.".into()), rows, |tui, option| {
        let id = option.value;
        let client = tui.data.client().clone();
        let weak = tui.weak();
        tui.app.spawn(
            call_json(&client, "POST", format!("/api/experimental/session/{id}/convertback"), Some(json!({"overwrite": false, "dropNative": true}))),
            move |_, result| {
                let Some(tui) = weak.upgrade() else { return };
                tui.dialogs.clear();
                match result {
                    Ok(value) => {
                        let n = value.pointer("/data/messages").and_then(Value::as_u64).unwrap_or(0);
                        let backup = value.pointer("/data/backup").and_then(Value::as_str).unwrap_or("");
                        toast(&tui, Variant::Info, format!("Convertida a OpenCode: {n} mensajes · backup: {backup}"));
                    }
                    Err(error) if error.to_lowercase().contains("conflict") => {
                        toast(&tui, Variant::Warning, "Esa sesión ya existe en OpenCode; no se ha sobrescrito.");
                    }
                    Err(error) => toast(&tui, Variant::Error, format!("Convertback falló: {error}")),
                }
            },
        );
    });
}

// ---- /storage --------------------------------------------------------------

fn storage(tui: &Tui) {
    let client = tui.data.client().clone();
    tui.app.spawn(
        call_json(&client, "GET", "/api/experimental/storage".to_owned(), None),
        bind!(tui, |tui, _, result| match result {
            Ok(value) => storage_list(&tui, value),
            Err(error) => toast(&tui, Variant::Error, format!("Storage falló: {error}")),
        }),
    );
}

fn storage_list(tui: &Tui, value: Value) {
    let legacy = value.pointer("/data/summary/legacyBytes").and_then(Value::as_f64).unwrap_or(0.0);
    let native = value.pointer("/data/summary/nativeBytes").and_then(Value::as_f64).unwrap_or(0.0);
    let sessions = value.pointer("/data/sessions").and_then(Value::as_array).cloned().unwrap_or_default();
    let rows: Vec<SelectOption<String>> = sessions
        .iter()
        .filter_map(|session| {
            let id = session.get("id")?.as_str()?.to_owned();
            let title = session.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or("(sin título)");
            let message_bytes = session.get("messageBytes").and_then(Value::as_f64).unwrap_or(0.0)
                + session.get("partBytes").and_then(Value::as_f64).unwrap_or(0.0);
            let total = message_bytes + session.get("nativeBytes").and_then(Value::as_f64).unwrap_or(0.0);
            let msgs = session.get("messages").and_then(Value::as_u64).unwrap_or(0);
            let source = session.get("source").and_then(Value::as_str).unwrap_or("legacy");
            let mut option = SelectOption::new(format!("{title} · {} · {msgs} msgs · {source}", bytes(total)), id);
            option.description = Some(session.get("id").and_then(Value::as_str).unwrap_or("").to_owned());
            Some(option)
        })
        .collect();
    open_select(
        tui,
        "Storage",
        Some(format!("OpenCode DB: {} · DB nativa: {} — borrado solo manual, con backup previo", bytes(legacy), bytes(native))),
        rows,
        |tui, option| storage_confirm(tui, option),
    );
}

fn storage_confirm(tui: &Tui, option: SelectOption<String>) {
    let id = option.value.clone();
    let title = option.title.clone();
    let source = if option.title.ends_with("both") {
        "both"
    } else if option.title.ends_with("native") {
        "native"
    } else {
        "legacy"
    };
    let mut scopes: Vec<SelectOption<String>> = Vec::new();
    if source == "native" || source == "both" {
        scopes.push(SelectOption::new("Borrar copia nativa (con backup)", "native".to_owned()));
    }
    if source == "legacy" || source == "both" {
        scopes.push(SelectOption::new("Borrar de la base original OpenCode (con backup)", "legacy".to_owned()));
    }
    if source == "both" {
        scopes.push(SelectOption::new("Borrar de ambas (con backup)", "both".to_owned()));
    }
    scopes.push(SelectOption::new("Cancelar", "cancel".to_owned()));
    open_select(tui, format!("¿Borrar {title}?"), Some("Esta acción es manual y guarda un backup JSON antes de borrar.".into()), scopes, move |tui, choice| {
        if choice.value == "cancel" {
            tui.dialogs.clear();
            return;
        }
        let id = id.clone();
        let scope = choice.value;
        let client = tui.data.client().clone();
        let weak = tui.weak();
        tui.app.spawn(
            call_json(&client, "POST", "/api/experimental/storage/delete".to_owned(), Some(json!({"ids": [id], "scope": scope}))),
            move |_, result| {
                let Some(tui) = weak.upgrade() else { return };
                tui.dialogs.clear();
                match result {
                    Ok(value) => {
                        let n = value.pointer("/data/nativeDeleted").and_then(Value::as_u64).unwrap_or(0)
                            + value.pointer("/data/legacyDeleted").and_then(Value::as_u64).unwrap_or(0);
                        toast(&tui, Variant::Info, format!("Borradas {n} sesiones (backup guardado)"));
                        storage(&tui);
                    }
                    Err(error) => toast(&tui, Variant::Error, format!("No se pudo borrar: {error}")),
                }
            },
        );
    });
}

// ---- /fakecontext ----------------------------------------------------------

fn current_session(tui: &Tui) -> Option<SessionID> {
    match &*tui.route() {
        Route::Session { id } => Some(id.clone()),
        _ => None,
    }
}

fn fakecontext(tui: &Tui) {
    let Some(id) = current_session(tui) else {
        toast(tui, Variant::Warning, "Abre un chat para usar /fakecontext");
        return;
    };
    let client = tui.data.client().clone();
    tui.app.spawn(
        call_json(&client, "GET", format!("/api/session/{}/message?order=asc&limit=200", id.0), None),
        bind!(tui, |tui, _, result| match result {
            Ok(value) => fakecontext_list(&tui, &id, value),
            Err(error) => toast(&tui, Variant::Error, format!("No se pudo leer el chat: {error}")),
        }),
    );
}

fn fakecontext_list(tui: &Tui, session: &SessionID, value: Value) {
    let mut rows = vec![
        SelectOption::new("+ Nuevo mensaje de usuario", "__new_user".to_owned()),
        SelectOption::new("+ Nuevo mensaje del asistente", "__new_assistant".to_owned()),
        SelectOption::new("+ Nuevo subagente falso", "__new_subagent".to_owned()),
        SelectOption::new("↺ Reset de todas las ediciones fake", "__reset".to_owned()),
    ];
    for message in value["data"].as_array().cloned().unwrap_or_default() {
        let Some(id) = message.get("id").and_then(Value::as_str).map(str::to_owned) else { continue };
        let kind = message.get("type").and_then(Value::as_str).unwrap_or("user");
        let preview = message
            .get("text")
            .and_then(Value::as_str)
            .or_else(|| message.pointer("/content/0/text").and_then(Value::as_str))
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(60)
            .collect::<String>();
        let fake = if message.get("fake").and_then(Value::as_bool) == Some(true) { " ✎fake" } else { "" };
        let mut option = SelectOption::new(format!("[{kind}]{fake} {preview}"), format!("msg:{id}"));
        option.description = Some(id);
        rows.push(option);
    }
    let session = session.clone();
    open_select(tui, "Fake Context", Some("Editar/crear/borrar mensajes: los cambios se guardan y los modelos los leen como contexto real.".into()), rows, move |tui, option| {
        fakecontext_action(tui, &session, option.value);
    });
}

fn fakecontext_action(tui: &Tui, session: &SessionID, choice: String) {
    if choice == "__reset" {
        let client = tui.data.client().clone();
        let weak = tui.weak();
        let session_id = session.0.clone();
        tui.app.spawn(
            call_json(&client, "POST", format!("/api/session/{session_id}/fake/reset"), Some(json!({}))),
            move |_, result| {
                let Some(tui) = weak.upgrade() else { return };
                tui.dialogs.clear();
                match result {
                    Ok(_) => { toast(&tui, Variant::Info, "Ediciones fake restauradas"); fakecontext(&tui); }
                    Err(error) => toast(&tui, Variant::Error, format!("Reset falló: {error}")),
                }
            },
        );
        return;
    }
    if choice.starts_with("__new_") {
        let kind = choice.trim_start_matches("__new_").to_owned();
        let session = session.clone();
        let weak = tui.weak();
        let clear = tui.dialogs.clone();
        tui.dialogs.replace(
            move |cx| {
                let (weak, session, kind, clear) = (weak.clone(), session.clone(), kind.clone(), clear.clone());
                let (view, _) = prompt(
                    cx,
                    PromptProps {
                        title: match kind.as_str() {
                            "user" => "Nuevo mensaje de usuario".into(),
                            "assistant" => "Nuevo mensaje del asistente".into(),
                            _ => "Título del subagente falso".into(),
                        },
                        placeholder: Some("texto o JSON".into()),
                        value: None,
                        on_confirm: Some(Rc::new(move |text: &str| {
                            let Some(tui) = weak.upgrade() else { return };
                            let session_id = session.0.clone();
                            let client = tui.data.client().clone();
                            let kind = kind.clone();
                            let text = text.to_owned();
                            tui.dialogs.clear();
                            if kind == "subagent" {
                                let directory = tui.data.read(|state| {
                                    state.session(&session).map(|info| info.location.directory.0.clone())
                                });
                                let weak2 = tui.weak();
                                tui.app.spawn(
                                    call_json(&client, "POST", "/api/session".to_owned(), Some(json!({
                                        "parentID": session_id,
                                        "title": text,
                                        "metadata": {"fake": true},
                                        "location": {"directory": directory}
                                    }))),
                                    move |_, result| {
                                        let Some(tui) = weak2.upgrade() else { return };
                                        match result {
                                            Ok(_) => { toast(&tui, Variant::Info, "Subagente falso creado"); fakecontext(&tui); }
                                            Err(error) => toast(&tui, Variant::Error, format!("No se pudo crear: {error}")),
                                        }
                                    },
                                );
                                return;
                            }
                            let body = if kind == "assistant" {
                                json!({"type": "assistant", "agent": "build", "content": [{"type": "text", "text": text}]})
                            } else {
                                json!({"type": "user", "text": text, "files": [], "agents": []})
                            };
                            let weak2 = tui.weak();
                            tui.app.spawn(
                                call_json(&client, "POST", format!("/api/session/{session_id}/message"), Some(body)),
                                move |_, result| {
                                    let Some(tui) = weak2.upgrade() else { return };
                                    match result {
                                        Ok(_) => { toast(&tui, Variant::Info, "Mensaje creado"); fakecontext(&tui); }
                                        Err(error) => toast(&tui, Variant::Error, format!("No se pudo crear: {error}")),
                                    }
                                },
                            );
                        })),
                        on_cancel: Some(Rc::new(move || clear.clear())),
                        ..PromptProps::default()
                    },
                );
                view
            },
            None,
            DialogOptions::default(),
        );
        return;
    }
    if let Some(message_id) = choice.strip_prefix("msg:") {
        let message_id = message_id.to_owned();
        let session = session.clone();
        let rows = vec![
            SelectOption::new("Editar (texto o JSON del mensaje)", "edit".to_owned()),
            SelectOption::new("Borrar mensaje", "delete".to_owned()),
            SelectOption::new("Volver", "back".to_owned()),
        ];
        open_select(tui, format!("Mensaje {message_id}"), None, rows, move |tui, option| {
            match option.value.as_str() {
                "back" => { fakecontext(tui); }
                "delete" => {
                    let client = tui.data.client().clone();
                    let weak = tui.weak();
                    let (sid, mid) = (session.0.clone(), message_id.clone());
                    tui.app.spawn(
                        call_json(&client, "DELETE", format!("/api/session/{sid}/message/{mid}"), None),
                        move |_, result| {
                            let Some(tui) = weak.upgrade() else { return };
                            tui.dialogs.clear();
                            match result {
                                Ok(_) => { toast(&tui, Variant::Info, "Mensaje borrado (se puede restaurar con reset)"); fakecontext(&tui); }
                                Err(error) => toast(&tui, Variant::Error, format!("No se pudo borrar: {error}")),
                            }
                        },
                    );
                }
                _ => {
                    let (sid, mid) = (session.0.clone(), message_id.clone());
                    let client = tui.data.client().clone();
                    let weak = tui.weak();
                    tui.app.spawn(
                        call_json(&client, "GET", format!("/api/session/{sid}/message/{mid}"), None),
                        move |_, result| {
                            let Some(tui) = weak.upgrade() else { return };
                            match result {
                                Ok(value) => edit_message(&tui, &sid, &mid, &value["data"]),
                                Err(error) => toast(&tui, Variant::Error, format!("No se pudo leer: {error}")),
                            }
                        },
                    );
                }
            }
        });
    }
}

fn edit_message(tui: &Tui, session_id: &str, message_id: &str, message: &Value) {
    let initial = serde_json::to_string(message).unwrap_or_default();
    let (session_id, message_id) = (session_id.to_owned(), message_id.to_owned());
    let weak = tui.weak();
    let clear = tui.dialogs.clone();
    tui.dialogs.replace(
        move |cx| {
            let (weak, session_id, message_id, initial, clear) = (weak.clone(), session_id.clone(), message_id.clone(), initial.clone(), clear.clone());
            let (view, _) = prompt(
                cx,
                PromptProps {
                    title: "Editar mensaje (JSON)".into(),
                    placeholder: Some("JSON del mensaje".into()),
                    value: Some(initial.clone()),
                    on_confirm: Some(Rc::new(move |value: &str| {
                        let Some(tui) = weak.upgrade() else { return };
                        let Ok(parsed) = serde_json::from_str::<Value>(value) else {
                            toast(&tui, Variant::Error, "JSON inválido");
                            return;
                        };
                        let client = tui.data.client().clone();
                        let weak2 = tui.weak();
                        let (sid, mid) = (session_id.clone(), message_id.clone());
                        tui.app.spawn(
                            call_json(&client, "PATCH", format!("/api/session/{sid}/message/{mid}"), Some(parsed)),
                            move |_, result| {
                                let Some(tui) = weak2.upgrade() else { return };
                                tui.dialogs.clear();
                                match result {
                                    Ok(_) => { toast(&tui, Variant::Info, "Mensaje actualizado"); fakecontext(&tui); }
                                    Err(error) => toast(&tui, Variant::Error, format!("No se pudo guardar: {error}")),
                                }
                            },
                        );
                    })),
                    on_cancel: Some(Rc::new(move || clear.clear())),
                    ..PromptProps::default()
                },
            );
            view
        },
        None,
        DialogOptions::default(),
    );
}
