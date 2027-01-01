//! Clickable Notifications panel (`/notifications`, palette): mode, focus rule, per-event toggles, sound,
//! volume and a Test button. Everything is a Select row, so the mouse and keyboard work identically.

use opencode_tui_ui::select::Choice;

use crate::prelude::*;

pub fn install(tui: &Rc<Tui>) {
    let commands = vec![
        TuiCommand::new("notifications.open", bind!(tui, |tui, _, _| show(&tui)))
            .bind(Bind::Off)
            .title("Notifications")
            .group("System")
            .palette()
            .slash("notifications"),
        TuiCommand::new("notifications.test", bind!(tui, |tui, _, _| {
            crate::features::attention::notify::test(&tui);
        }))
        .bind(Bind::Off)
        .title("Test notification")
        .group("System")
        .palette()
        .slash("notify-test"),
    ];
    match tui.keymap.layer(KeymapLayer::global(commands)) {
        Ok(disposer) => tui.layers.borrow_mut().push(disposer),
        Err(error) => log::error!("notifications keymap layer: {error}"),
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Row {
    Mode,
    When,
    Event(&'static str),
    Sound,
    Volume,
    Test,
}

#[derive(Clone, Debug, PartialEq)]
enum Pick {
    Mode(&'static str),
    When(&'static str),
    Volume(f64),
}

pub fn show(tui: &Tui) {
    let info = tui.settings.info();
    let settings = tui.ro.settings().notifications;
    let mode = settings.mode(&info);
    let when = settings.when().unwrap_or("blurred");
    let rows = vec![
        {
            let mut row = SelectOption::new("Notification mode", Row::Mode)
                .description("In-app toast, system notification, both or off")
                .footer(format!("‹ {mode} ›"));
            row.choice = Some(Choice { value: mode.to_owned(), open: false });
            row
        },
        {
            let mut row = SelectOption::new("Notify when", Row::When)
                .description("Only when the terminal is unfocused, or always")
                .footer(format!("‹ {} ›", if when == "always" { "always" } else { "unfocused" }));
            row.choice = Some(Choice { value: if when == "always" { "always" } else { "unfocused" }.into(), open: false });
            row
        },
        SelectOption::new("Test notification", Row::Test)
            .description("Send a test using the current mode and sound")
            .footer("enter"),
        toggle_row("Chat finished", Row::Event("chat_done"), settings.event_enabled("chat_done")),
        toggle_row(
            "Question / permission / form",
            Row::Event("permission"),
            settings.event_enabled("permission"),
        ),
        toggle_row("Error", Row::Event("error"), settings.event_enabled("error")),
        toggle_row("Background / subagent", Row::Event("background"), settings.event_enabled("background")),
        toggle_row("Sound", Row::Sound, settings.sound_enabled(&info)),
        {
            let volume = settings.volume(&info);
            let mut row = SelectOption::new("Sound volume", Row::Volume)
                .description("Volume for sound alerts")
                .footer(format!("‹ {}% ›", (volume * 100.0 + 0.5).floor()));
            row.choice = Some(Choice { value: format!("{}%", (volume * 100.0 + 0.5).floor()), open: false });
            row
        },
    ];
    let weak = tui.weak();
    tui.dialogs.replace(
        move |cx| {
            let mut props = SelectProps::new("Notifications", rows.clone());
            props.search_in_title = true;
            props.title_placeholder = Some("Search notification settings".to_owned());
            let select_weak = weak.clone();
            props.on_select = Some(Rc::new(move |option: &SelectOption<Row>| {
                let Some(tui) = select_weak.upgrade() else { return };
                act(&tui, option.value.clone());
            }));
            let cancel_weak = weak.clone();
            props.on_cancel = Some(Rc::new(move || {
                if let Some(tui) = cancel_weak.upgrade() {
                    tui.dialogs.clear();
                }
            }));
            // Always-visible clickable buttons in the footer.
            let footer = View::new(&cx.app).row().justify(Justify::End).gap(1);
            let test_run = {
                let weak = weak.clone();
                Rc::new(move || {
                    if let Some(tui) = weak.upgrade() {
                        act(&tui, Row::Test);
                    }
                }) as Rc<dyn Fn()>
            };
            let close_run = {
                let weak = weak.clone();
                Rc::new(move || {
                    if let Some(tui) = weak.upgrade() {
                        tui.dialogs.clear();
                    }
                }) as Rc<dyn Fn()>
            };
            footer.add(&clickable_button(cx, "Test", true, test_run));
            footer.add(&clickable_button(cx, "Close", false, close_run));
            props.footer = Some(footer.as_any());
            let (view, _) = select::select(cx, props);
            view
        },
        None,
        DialogOptions::new(DialogSize::Medium),
    );
}

fn clickable_button(cx: &opencode_tui_ui::dialog::DialogCx, label: &str, primary: bool, run: Rc<dyn Fn()>) -> View {
    let theme = &cx.theme;
    let bg = if primary { theme.background.action.primary.focused } else { theme.background.raised.high };
    let view = View::new(&cx.app)
        .padding_x(1)
        .bg(bg)
        .border(BorderStyle::Rounded)
        .border_color(theme.border.base)
        .child(&Text::new(&cx.app, label).fg(theme.text.base).bold());
    view.mouse_pointer(MousePointer::POINTER).on_mouse(move |_, event| {
        if matches!(event.kind, MouseEventKind::Up(MouseButton::Left)) {
            run();
        }
    });
    view
}

fn toggle_row(title: &'static str, row: Row, on: bool) -> SelectOption<Row> {
    let mut option = SelectOption::new(title, row)
        .description(if on { "On · click to turn off" } else { "Off · click to turn on" })
        .footer(if on { "‹ on ›" } else { "‹ off ›" });
    option.choice = Some(Choice { value: if on { "on" } else { "off" }.into(), open: false });
    option
}

fn act(tui: &Tui, row: Row) {
    match row {
        Row::Mode => pick(tui, "Notification mode", "Choose how to notify", vec![
            ("off", "Off"),
            ("toast", "In-app toast"),
            ("system", "System notification"),
            ("both", "Toast and system"),
        ]
        .into_iter()
        .map(|(value, label)| SelectOption::new(label, Pick::Mode(value)).footer(value).description(match value {
            "off" => "No notifications (sound stays independent)",
            "toast" => "Clickable in-app toast",
            "system" => "Windows Toast / notify-send (con fallback OSC)",
            _ => "In-app toast and system notification",
        }))
        .collect()),
        Row::When => pick(tui, "Notify when", "Focus rule", vec![
            SelectOption::new("Only when unfocused", Pick::When("blurred"))
                .description("Do not notify while the terminal is focused")
                .footer("blurred"),
            SelectOption::new("Always", Pick::When("always"))
                .description("Also notify while the terminal is focused")
                .footer("always"),
        ]),
        Row::Event(key) => {
            let current = tui.ro.settings().notifications.event_enabled(key);
            set(tui, &["notifications", "events", key], Value::Bool(!current));
        }
        Row::Sound => {
            let info = tui.settings.info();
            let current = tui.ro.settings().notifications.sound_enabled(&info);
            set(tui, &["notifications", "sound"], Value::Bool(!current));
        }
        Row::Volume => {
            let values: [f64; 5] = [0.0, 0.25, 0.5, 0.75, 1.0];
            pick(tui, "Sound volume", "Choose the volume", values.iter().map(|&value| {
                let label = format!("{}%", (value * 100.0 + 0.5).floor());
                SelectOption::new(label.clone(), Pick::Volume(value)).footer(label)
            }).collect())
        }
        Row::Test => {
            crate::features::attention::notify::test(tui);
        }
    }
}

fn pick(tui: &Tui, title: &str, description: &str, rows: Vec<SelectOption<Pick>>) {
    let weak = tui.weak();
    let title = title.to_owned();
    let description = description.to_owned();
    tui.dialogs.replace(
        move |cx| {
            let mut props = SelectProps::new(title.clone(), rows.clone());
            props.description = Some(description.clone());
            let select_weak = weak.clone();
            props.on_select = Some(Rc::new(move |option: &SelectOption<Pick>| {
                let Some(tui) = select_weak.upgrade() else { return };
                match option.value {
                    Pick::Mode(mode) => set(&tui, &["notifications", "mode"], Value::from(mode)),
                    Pick::When(when) => set(&tui, &["notifications", "when"], Value::from(when)),
                    Pick::Volume(volume) => set(&tui, &["notifications", "volume"], Value::from(volume)),
                }
            }));
            let cancel_weak = weak.clone();
            props.on_cancel = Some(Rc::new(move || {
                if let Some(tui) = cancel_weak.upgrade() {
                    show(&tui);
                }
            }));
            let (view, _) = select::select(cx, props);
            view
        },
        None,
        DialogOptions::new(DialogSize::Medium),
    );
}

fn set(tui: &Tui, path: &[&str], value: Value) {
    if let Err(error) = tui.ro.set(tui, path, value) {
        tui.toasts.error(format!("Could not save notification: {error}"));
    }
    show(tui);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_rows_show_their_state_and_are_clickable_rows() {
        let on = toggle_row("Sound", Row::Sound, true);
        assert_eq!(on.footer.as_deref(), Some("‹ on ›"));
        assert_eq!(on.choice.as_ref().map(|choice| choice.value.as_str()), Some("on"));
        let off = toggle_row("Sound", Row::Sound, false);
        assert_eq!(off.footer.as_deref(), Some("‹ off ›"));
        assert_eq!(off.choice.as_ref().map(|choice| choice.value.as_str()), Some("off"));
    }
}
