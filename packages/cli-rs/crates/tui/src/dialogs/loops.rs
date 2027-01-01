//! Native `/loop` status and control dialog.

use crate::features::loops::{DIALOG_KEY, Status};
use crate::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Pause,
    Resume,
    RunNow,
    Stop,
    Clear,
    Close,
}

struct State {
    tui: Weak<Tui>,
    session: SessionID,
    opened_with_record: bool,
    refreshing: Cell<bool>,
}

pub fn show(tui: &Tui, session: SessionID) {
    let opened_with_record = tui.loops.record(session.as_str()).is_some();
    let state = Rc::new(State { tui: tui.weak(), session, opened_with_record, refreshing: Cell::new(false) });
    state.open();
}

impl State {
    fn open(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        let weak_state = Rc::downgrade(self);
        let listener = tui.loops.subscribe(move || {
            if let Some(state) = weak_state.upgrade() {
                state.changed();
            }
        });
        let listener = Rc::new(RefCell::new(Some(listener)));
        let state = self.clone();
        tui.dialogs.replace(
            move |cx| {
                let Some(tui) = state.tui.upgrade() else { return View::new(&cx.app) };
                let record = tui.loops.record(state.session.as_str());
                let now = tui.loops.now();
                let mut description = Vec::new();
                if let Some(record) = &record {
                    description.push(record.dialog_summary(now));
                    description.push("Start a new loop with /loop <prompt> to replace this one.".to_owned());
                } else {
                    description.push("No loop is set for this session.".to_owned());
                    description.push("Create one with /loop <prompt> or /loop 5m <prompt>.".to_owned());
                    description.push("Cadences: end (default), every N turns, once, or a duration like 5m.".to_owned());
                }
                let options = options(&record);
                let state_for_select = state.clone();
                let mut props = SelectProps::new("Loop", options);
                props.render_filter = false;
                props.description = Some(description.join("\n"));
                props.footer_hints = vec![opencode_tui_ui::select::FooterHint {
                    title: "actions".to_owned(),
                    label: "enter".to_owned(),
                    group: Some(opencode_tui_ui::select::Group::Primary),
                }];
                props.on_select = Some(Rc::new(bind!(state_for_select, |state, option: &SelectOption<Action>| {
                    state.act(option.value);
                })));
                let (view, _) = select::select(cx, props);
                let cleanup = listener.clone();
                cx.on_close(opentui::keymap::Disposer::new(move || {
                    cleanup.borrow_mut().take();
                }));
                view
            },
            None,
            DialogOptions::new(DialogSize::Large).key(DIALOG_KEY),
        );
    }

    fn changed(self: &Rc<Self>) {
        let Some(tui) = self.tui.upgrade() else { return };
        if tui.dialogs.key().as_deref() != Some(DIALOG_KEY) {
            return;
        }
        if self.refreshing.replace(true) {
            return;
        }
        tui.app.defer(bind!(self, |state, _| {
            state.refreshing.set(false);
            let Some(tui) = state.tui.upgrade() else { return };
            if tui.dialogs.key().as_deref() != Some(DIALOG_KEY) {
                return;
            }
            if state.opened_with_record && tui.loops.record(state.session.as_str()).is_none() {
                tui.dialogs.clear();
                return;
            }
            state.open();
        }));
    }

    fn act(&self, action: Action) {
        let Some(tui) = self.tui.upgrade() else { return };
        match action {
            Action::Pause => {
                tui.loops.pause(&tui, self.session.as_str());
            }
            Action::Resume => {
                tui.loops.resume(&tui, self.session.as_str());
            }
            Action::RunNow => {
                tui.loops.run_now(&tui, self.session.as_str());
            }
            Action::Stop | Action::Clear => {
                tui.loops.stop(&tui, self.session.as_str());
            }
            Action::Close => tui.dialogs.clear(),
        }
    }
}

fn options(record: &Option<crate::features::loops::Record>) -> Vec<SelectOption<Action>> {
    let Some(record) = record else {
        return vec![SelectOption::new("Close", Action::Close)];
    };
    let mut options = Vec::new();
    match record.status {
        Status::Active => {
            options.push(SelectOption::new("Pause loop", Action::Pause).description("Stop automatic iterations"));
            options.push(
                SelectOption::new("Run now", Action::RunNow)
                    .description("Send the next iteration now if idle; resets a time deadline"),
            );
        }
        Status::Paused => {
            options.push(
                SelectOption::new("Resume loop", Action::Resume).description("Continue on the configured cadence"),
            );
        }
        Status::Completed | Status::Stopped => {}
    }
    options
        .push(SelectOption::new("Stop loop", Action::Stop).description("Stop and remove this loop from the session"));
    options.push(SelectOption::new("Clear loop", Action::Clear).description("Remove this loop record"));
    options
}
