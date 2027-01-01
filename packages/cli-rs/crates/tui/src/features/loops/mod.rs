//! User-owned `/loop`: repeatedly injects a prompt into one session on a cadence.
//!
//! A loop never has a model-facing tool or server API. Only user commands, the loop dialog, or its
//! lifecycle events change it. Records live in per-server TUI storage (`loops`).

mod model;
mod parse;
mod runtime;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use opencode_api::events::Status as ConnectionStatus;
use opencode_api::generated::EventKind;
use opencode_local::serial::Serial;
use opencode_local::storage::Storage;
use opencode_tui_ui::keymap::Slash;
use opentui::app::TimerId;

use crate::prelude::*;

pub use model::{Phase, Record, Status, format_countdown};
pub use parse::{Cadence, Parsed, format_duration, parse, parse_duration};
use runtime::Mode;

/// The storage key, passed through `Storage::per_server`.
pub const STORAGE_KEY: &str = "loops";
/// The native dialog's key.
pub const DIALOG_KEY: &str = "loops";
/// The command id of `/loop` (not the slash name).
pub const COMMAND: &str = "session.loop";
/// A record owned by another live TUI is left alone while its heartbeat is younger than this.
pub(super) const RUNNER_LEASE_MS: i64 = 20_000;
/// How often an active loop's owner refreshes its heartbeat.
pub(super) const HEARTBEAT_MS: i64 = 5_000;
/// The countdown/dock refresh interval while any loop is active.
pub(super) const REFRESH_MS: u64 = 1_000;
pub(super) const BACKOFF_BASE_MS: i64 = 1_000;
pub(super) const BACKOFF_MAX_SHIFT: u32 = 4;

#[derive(Clone, Copy)]
pub(super) struct TimerSlot {
    pub(super) id: TimerId,
    pub(super) generation: u64,
    pub(super) due_ms: i64,
}

pub(super) struct Inner {
    pub(super) app: App,
    pub(super) this: RefCell<Weak<Tui>>,
    pub(super) records: RefCell<BTreeMap<String, Record>>,
    pub(super) loaded: Cell<bool>,
    pub(super) storage: RefCell<Option<Storage>>,
    pub(super) storage_key: RefCell<Option<String>>,
    pub(super) serial: Serial,
    pub(super) runner_id: String,
    pub(super) timers: RefCell<HashMap<String, TimerSlot>>,
    pub(super) timer_gen: Cell<u64>,
    pub(super) refresh: RefCell<Option<TimerSlot>>,
    pub(super) refresh_gen: Cell<u64>,
    pub(super) listeners: RefCell<Vec<(u64, Rc<dyn Fn()>)>>,
    pub(super) next_listener: Cell<u64>,
    pub(super) clock: RefCell<Option<Rc<dyn Fn() -> i64>>>,
    pub(super) deferred: RefCell<HashSet<String>>,
    pub(super) discovered: RefCell<HashSet<String>>,
    pub(super) disposers: RefCell<Vec<Disposer>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let app = self.app.clone();
        for (_, slot) in self.timers.borrow_mut().drain() {
            app.cancel_timer(slot.id);
        }
        if let Some(slot) = self.refresh.borrow_mut().take() {
            app.cancel_timer(slot.id);
        }
        let disposers = std::mem::take(&mut *self.disposers.borrow_mut());
        drop(disposers);
    }
}

/// The loop engine, owned by [`Tui`].
#[derive(Clone)]
pub struct Loops(Rc<Inner>);

impl Loops {
    pub fn new(app: &App) -> Self {
        Self(Rc::new(Inner {
            app: app.clone(),
            this: RefCell::new(Weak::new()),
            records: RefCell::default(),
            loaded: Cell::new(false),
            storage: RefCell::default(),
            storage_key: RefCell::default(),
            serial: Serial::new("loops"),
            runner_id: format!("runner_{}", opencode_api::id::ascending()),
            timers: RefCell::default(),
            timer_gen: Cell::new(0),
            refresh: RefCell::default(),
            refresh_gen: Cell::new(0),
            listeners: RefCell::default(),
            next_listener: Cell::new(0),
            clock: RefCell::default(),
            deferred: RefCell::default(),
            discovered: RefCell::default(),
            disposers: RefCell::default(),
        }))
    }

    pub fn install(&self, tui: &Rc<Tui>) {
        *self.0.this.borrow_mut() = tui.weak();
        if let Some(storage) = tui.storage() {
            let key = storage.per_server(STORAGE_KEY);
            *self.0.storage.borrow_mut() = Some(storage.clone());
            *self.0.storage_key.borrow_mut() = Some(key.clone());
            let weak = tui.weak();
            let loops = Rc::downgrade(&self.0);
            let initial = json!({ "sessions": {} });
            tui.app.spawn(
                async move {
                    tokio::task::spawn_blocking(move || storage.load(&key, &initial).ok())
                        .await
                        .ok()
                        .flatten()
                },
                move |_, value| {
                    let (Some(tui), Some(loops)) = (weak.upgrade(), loops.upgrade()) else { return };
                    loops.merge_loaded(&tui, value);
                },
            );
        } else {
            self.0.loaded.set(true);
        }

        let kinds = [
            EventKind::ServerConnected,
            EventKind::SessionDeleted,
            EventKind::SessionInboxEnqueued,
            EventKind::SessionInboxDelivered,
            EventKind::SessionInboxCancelled,
            EventKind::SessionInboxDeliveryChanged,
            EventKind::SessionExecutionStarted,
            EventKind::SessionExecutionSucceeded,
            EventKind::SessionExecutionFailed,
            EventKind::SessionExecutionInterrupted,
        ];
        let events = Rc::downgrade(&self.0);
        let subscribed = crate::features::events::subscribe(tui, kinds, move |tui, event| {
            if let Some(inner) = events.upgrade() {
                inner.event(tui, event);
            }
        });
        let inner = self.0.clone();
        let follow = tui.follow(&inner, |inner, tui, changes| {
            inner.follow(tui, changes);
        });
        self.0.disposers.borrow_mut().push(subscribed);
        self.0.disposers.borrow_mut().push(follow);

        let weak = Rc::downgrade(&self.0);
        let command = TuiCommand::new(COMMAND, move |input: Option<&str>, _: Option<&KeyEvent>| {
            let Some(inner) = weak.upgrade() else { return };
            let tui = { inner.this.borrow().upgrade() };
            if let Some(tui) = tui {
                Loops(inner).command(&tui, input);
            }
        })
        .title("Loop prompt")
        .description("Repeatedly send a prompt to this session on a cadence")
        .group("Session")
        .bind(Bind::Off)
        .palette()
        .slash(Slash::new("loop").arguments());
        match tui.keymap.layer(KeymapLayer::global(vec![command])) {
            Ok(disposer) => self.0.disposers.borrow_mut().push(disposer),
            Err(error) => log::error!("loop keymap layer: {error}"),
        }
    }

    pub fn record(&self, session: &str) -> Option<Record> {
        self.0.records.borrow().get(session).cloned()
    }

    pub fn loaded(&self) -> bool {
        self.0.loaded.get()
    }

    pub fn now(&self) -> i64 {
        self.0.now()
    }

    /// Test hook: replaces the engine's wall clock (epoch milliseconds).
    #[doc(hidden)]
    pub fn set_clock(&self, clock: impl Fn() -> i64 + 'static) {
        *self.0.clock.borrow_mut() = Some(Rc::new(clock));
    }

    /// Test hook: clears the injected clock.
    #[doc(hidden)]
    pub fn clear_clock(&self) {
        *self.0.clock.borrow_mut() = None;
    }

    pub fn subscribe(&self, listener: impl Fn() + 'static) -> Disposer {
        let id = self.0.next_listener.get();
        self.0.next_listener.set(id + 1);
        self.0.listeners.borrow_mut().push((id, Rc::new(listener)));
        let weak = Rc::downgrade(&self.0);
        Disposer::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.listeners.borrow_mut().retain(|(other, _)| *other != id);
            }
        })
    }

    pub fn arm(&self, tui: &Tui, session: &SessionID, cadence: Cadence, prompt: String, max_iterations: Option<u32>) {
        self.0.arm(tui, session, cadence, prompt, max_iterations);
    }

    pub fn pause(&self, tui: &Tui, session: &str) -> bool {
        self.0.pause(tui, session)
    }

    pub fn resume(&self, tui: &Tui, session: &str) -> bool {
        self.0.resume(tui, session)
    }

    pub fn stop(&self, tui: &Tui, session: &str) -> bool {
        self.0.stop(tui, session, None)
    }

    pub fn run_now(&self, tui: &Tui, session: &str) -> bool {
        self.0.run_now(tui, session)
    }

    pub fn command(&self, tui: &Tui, input: Option<&str>) {
        self.0.command(tui, input);
    }

    pub(super) fn inner(&self) -> Rc<Inner> {
        self.0.clone()
    }
}

impl Inner {
    pub(super) fn now(&self) -> i64 {
        match &*self.clock.borrow() {
            Some(clock) => clock(),
            None => opencode_util::time::now_ms(),
        }
    }

    pub(super) fn record(&self, session: &str) -> Option<Record> {
        self.records.borrow().get(session).cloned()
    }

    pub(super) fn command(&self, tui: &Tui, input: Option<&str>) {
        let Route::Session { id } = &*tui.route() else {
            toast(tui, Variant::Warning, "Loop", "Open a session to use /loop", None, None);
            return;
        };
        let session = id.clone();
        let child = tui.data.read(|state| state.session(&session).is_some_and(|info| info.parent_id.is_some()));
        if child {
            toast(tui, Variant::Warning, "Loop", "Loops are not available in subagent sessions", None, None);
            return;
        }
        let parsed = match parse(input.unwrap_or_default()) {
            Ok(parsed) => parsed,
            Err(error) => {
                toast(tui, Variant::Error, "Invalid loop", error, None, None);
                return;
            }
        };
        match parsed {
            Parsed::Status => crate::dialogs::loops::show(tui, session),
            Parsed::Pause => {
                self.pause(tui, session.as_str());
            }
            Parsed::Resume => {
                self.resume(tui, session.as_str());
            }
            Parsed::Stop => {
                self.stop(tui, session.as_str(), None);
            }
            Parsed::RunNow => {
                self.run_now(tui, session.as_str());
            }
            Parsed::Start { cadence, prompt, max_iterations } => {
                if let Err(error) = validate_session(tui, &session) {
                    toast(tui, Variant::Warning, "Loop", error, None, None);
                    return;
                }
                self.arm(tui, &session, cadence, prompt, max_iterations);
            }
        }
    }

    pub(super) fn arm(
        &self,
        tui: &Tui,
        session: &SessionID,
        cadence: Cadence,
        prompt: String,
        max_iterations: Option<u32>,
    ) {
        let now = self.now();
        let replacing = self.record(session.as_str()).filter(|old| old.status != Status::Stopped).is_some();
        self.cancel_session_timer(session.as_str());
        let record = Record {
            id: format!("loop_{}", opencode_api::id::ascending()),
            session_id: session.0.clone(),
            prompt,
            cadence,
            status: Status::Active,
            iteration: 0,
            max_iterations,
            current_iteration_id: None,
            phase: Phase::Idle,
            next_due_ms: None,
            due_now: true,
            turns_since_fire: 0,
            last_outcome: None,
            last_error: None,
            reason: None,
            failure_count: 0,
            created_at_ms: now,
            updated_at_ms: now,
            runner_id: self.runner_id.clone(),
            heartbeat_ms: now,
        };
        self.deferred.borrow_mut().remove(session.as_str());
        self.discovered.borrow_mut().remove(session.as_str());
        let label = record.cadence_label();
        let max = record.max_iterations;
        let loop_id = record.id.clone();
        self.put(tui, record, true);
        let title = if replacing { "Loop replaced" } else { "Loop started" };
        let message = match max {
            Some(max) => format!("{label} · max {max} iterations"),
            None => label,
        };
        toast(tui, Variant::Info, title, message, Some(session.as_str().to_owned()), Some(loop_id));
        self.reconcile_session(tui, session.as_str(), Mode::Change);
    }

    pub(super) fn pause(&self, tui: &Tui, session: &str) -> bool {
        let Some(mut record) = self.record(session) else {
            toast(tui, Variant::Info, "Loop", "No loop is active for this session", None, None);
            return false;
        };
        if record.status != Status::Active {
            toast(tui, Variant::Info, "Loop", "Loop is not running", None, None);
            return false;
        }
        let now = self.now();
        record.status = Status::Paused;
        record.reason = Some("paused by user".into());
        record.next_due_ms = None;
        record.due_now = false;
        record.updated_at_ms = now;
        record.heartbeat_ms = now;
        record.runner_id = self.runner_id.clone();
        let loop_id = record.id.clone();
        self.put(tui, record, true);
        self.cancel_session_timer(session);
        toast(
            tui,
            Variant::Warning,
            "Loop paused",
            "Use /loop resume to continue",
            Some(session.to_owned()),
            Some(loop_id),
        );
        self.ensure_refresh(tui);
        true
    }

    pub(super) fn resume(&self, tui: &Tui, session: &str) -> bool {
        let Some(mut record) = self.record(session) else {
            toast(tui, Variant::Info, "Loop", "No loop is active for this session", None, None);
            return false;
        };
        match record.status {
            Status::Active => {
                toast(tui, Variant::Info, "Loop", "Loop is already active", None, None);
                return false;
            }
            Status::Completed => {
                toast(tui, Variant::Info, "Loop", "Loop is already completed; clear it or start a new one", None, None);
                return false;
            }
            Status::Stopped => {
                toast(tui, Variant::Info, "Loop", "This loop was stopped", None, None);
                return false;
            }
            Status::Paused => {}
        }
        let now = self.now();
        record.status = Status::Active;
        record.reason = None;
        record.updated_at_ms = now;
        record.heartbeat_ms = now;
        record.runner_id = self.runner_id.clone();
        match record.phase {
            Phase::Idle => match record.cadence {
                Cadence::Time { .. } => {
                    if record.next_due_ms.is_some_and(|due| due > now) {
                        record.due_now = false;
                    } else {
                        record.due_now = true;
                        record.next_due_ms = None;
                    }
                }
                _ => {
                    record.due_now = true;
                    record.next_due_ms = None;
                    if matches!(record.cadence, Cadence::Turns { .. }) {
                        record.turns_since_fire = 0;
                    }
                }
            },
            Phase::AwaitingDelivery | Phase::AwaitingIdle => {}
        }
        let loop_id = record.id.clone();
        self.put(tui, record, true);
        toast(
            tui,
            Variant::Info,
            "Loop resumed",
            "The loop will continue on its cadence",
            Some(session.to_owned()),
            Some(loop_id),
        );
        self.reconcile_session(tui, session, Mode::Change);
        self.schedule_timer_for(tui, session);
        self.ensure_refresh(tui);
        true
    }

    pub(super) fn stop(&self, tui: &Tui, session: &str, expected_id: Option<&str>) -> bool {
        let Some(record) = self.record(session) else {
            if expected_id.is_none() {
                toast(tui, Variant::Info, "Loop", "No loop is active for this session", None, None);
            }
            return false;
        };
        if expected_id.is_some_and(|id| id != record.id) {
            return false;
        }
        self.remove(tui, session);
        toast(tui, Variant::Info, "Loop stopped", "The loop was removed from this session", None, None);
        true
    }

    pub(super) fn run_now(&self, tui: &Tui, session: &str) -> bool {
        let Some(mut record) = self.record(session) else {
            toast(tui, Variant::Info, "Loop", "No loop is active for this session", None, None);
            return false;
        };
        match record.status {
            Status::Active => {}
            Status::Paused => {
                toast(tui, Variant::Info, "Loop", "Loop is paused. Use /loop resume first", None, None);
                return false;
            }
            Status::Completed => {
                toast(tui, Variant::Info, "Loop", "Loop is already completed", None, None);
                return false;
            }
            Status::Stopped => return false,
        }
        if record.phase != Phase::Idle {
            toast(tui, Variant::Info, "Loop", "A loop iteration is already in progress", None, None);
            return false;
        }
        let now = self.now();
        record.due_now = true;
        record.next_due_ms = None;
        record.turns_since_fire = 0;
        record.updated_at_ms = now;
        record.heartbeat_ms = now;
        record.runner_id = self.runner_id.clone();
        let loop_id = record.id.clone();
        self.put(tui, record, true);
        self.reconcile_session(tui, session, Mode::Change);
        let waiting = self
            .record(session)
            .is_some_and(|record| record.status == Status::Active && record.phase == Phase::Idle && record.due_now);
        if waiting {
            toast(
                tui,
                Variant::Info,
                "Loop",
                "The loop will run when the session is idle",
                Some(session.to_owned()),
                Some(loop_id),
            );
        }
        true
    }

    pub(super) fn merge_loaded(&self, tui: &Tui, value: Option<Value>) {
        if let Some(value) = value
            && let Some(sessions) = value.get("sessions").and_then(Value::as_object)
        {
            for (session, raw) in sessions {
                let Some(record) = Record::from_value(session, raw) else { continue };
                if record.status == Status::Stopped {
                    continue;
                }
                let mut records = self.records.borrow_mut();
                let keep_local =
                    records.get(&record.session_id).is_some_and(|local| local.updated_at_ms >= record.updated_at_ms);
                if !keep_local {
                    records.insert(record.session_id.clone(), record);
                }
            }
        }
        self.loaded.set(true);
        self.reconcile_all(tui, Mode::Force);
        self.ensure_refresh(tui);
        self.changed(tui);
    }

    pub(super) fn put(&self, tui: &Tui, record: Record, persist: bool) -> bool {
        let changed = {
            let mut records = self.records.borrow_mut();
            match records.get(&record.session_id) {
                Some(old) if *old == record => false,
                _ => {
                    records.insert(record.session_id.clone(), record.clone());
                    true
                }
            }
        };
        if changed {
            if persist {
                self.persist_record(&record);
            }
            self.changed(tui);
        }
        self.ensure_refresh(tui);
        changed
    }

    pub(super) fn remove(&self, tui: &Tui, session: &str) -> Option<Record> {
        let old = self.records.borrow_mut().remove(session);
        if old.is_some() {
            self.cancel_session_timer(session);
            self.persist_remove(session);
            self.changed(tui);
        }
        self.ensure_refresh(tui);
        old
    }

    pub(super) fn changed(&self, tui: &Tui) {
        self.notify_view(tui);
    }

    pub(super) fn notify_view(&self, tui: &Tui) {
        let listeners: Vec<_> = self.listeners.borrow().iter().map(|(_, listener)| listener.clone()).collect();
        for listener in listeners {
            listener();
        }
        tui.sync_view();
        tui.app.request_redraw();
    }

    fn persist_record(&self, record: &Record) {
        let (Some(storage), Some(key)) = (self.storage.borrow().clone(), self.storage_key.borrow().clone()) else {
            return;
        };
        let session = record.session_id.clone();
        let value = record.to_value();
        self.serial.run(move || {
            let initial = json!({ "sessions": {} });
            if let Err(error) = storage.update(&key, &initial, |root| {
                if !root.is_object() {
                    *root = json!({ "sessions": {} });
                }
                let object = root.as_object_mut().expect("root is an object");
                let sessions = object.entry("sessions").or_insert_with(|| json!({}));
                if !sessions.is_object() {
                    *sessions = json!({});
                }
                sessions.as_object_mut().expect("sessions is an object").insert(session.clone(), value.clone());
            }) {
                log::warn!("loop storage: {error}");
            }
        });
    }

    fn persist_remove(&self, session: &str) {
        let (Some(storage), Some(key)) = (self.storage.borrow().clone(), self.storage_key.borrow().clone()) else {
            return;
        };
        let session = session.to_owned();
        self.serial.run(move || {
            let initial = json!({ "sessions": {} });
            if let Err(error) = storage.update(&key, &initial, |root| {
                if let Some(sessions) = root.get_mut("sessions").and_then(Value::as_object_mut) {
                    sessions.remove(&session);
                }
            }) {
                log::warn!("loop storage: {error}");
            }
        });
    }

    pub(super) fn online(tui: &Tui) -> bool {
        tui.connection_watch().is_none_or(|watch| watch.borrow().status == ConnectionStatus::Connected)
    }

    pub(super) fn toast(
        &self,
        tui: &Tui,
        variant: Variant,
        title: &str,
        message: impl Into<String>,
        session: Option<&str>,
        loop_id: Option<&str>,
    ) {
        toast(tui, variant, title, message, session.map(str::to_owned), loop_id.map(str::to_owned));
    }
}

fn toast(
    tui: &Tui,
    variant: Variant,
    title: &str,
    message: impl Into<String>,
    session: Option<String>,
    loop_id: Option<String>,
) {
    let options = ToastOptions::new(variant, message).title(title);
    let options = match (session, loop_id) {
        (Some(session), Some(loop_id)) => {
            let weak = tui.weak();
            options.action("Stop", move || {
                if let Some(tui) = weak.upgrade() {
                    tui.loops.0.stop(&tui, &session, Some(&loop_id));
                }
            })
        }
        _ => options,
    };
    tui.toasts.show(options);
}

fn validate_session(tui: &Tui, session: &SessionID) -> Result<(), String> {
    let Some(info) = tui.data.read(|state| state.session(session).cloned()) else {
        return Err("Session is not loaded yet".into());
    };
    if info.parent_id.is_some() {
        return Err("Loops are not available in subagent sessions".into());
    }
    let local = &tui.local;
    let has_agent = local.agent().is_some() || info.agent.is_some();
    if !has_agent {
        return Err("Select an agent before starting a loop".into());
    }
    let has_model = local.selection().is_some() || info.model.is_some();
    if !has_model {
        return Err("Connect an integration before starting a loop".into());
    }
    Ok(())
}

/// Text for the loop dock and dialog, kept here so dock and dialog agree.
pub fn dock_text(record: &Record, now: i64) -> String {
    format!("↻ loop · {}", record.dock_detail(now))
}

pub(super) fn backoff_ms(failure_count: u32) -> i64 {
    let shift = failure_count.saturating_sub(1).min(BACKOFF_MAX_SHIFT);
    BACKOFF_BASE_MS.saturating_mul(1_i64 << shift)
}
