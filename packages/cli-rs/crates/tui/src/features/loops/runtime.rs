//! Event handling, cadence reconciliation, and timers for loops.

use indexmap::IndexMap;
use opencode_api::generated::{
    SessionExecutionInterruptedDataReason, SessionID, SessionInboxDelivery, SessionMessageID, SessionPromptInput,
    V2Event,
};
use opencode_store::{Prompt, SessionStatus};

use super::model::{Phase, Record, Status};
use super::parse::Cadence;
use super::{HEARTBEAT_MS, Inner, REFRESH_MS, RUNNER_LEASE_MS, TimerSlot, backoff_ms};
use crate::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    /// Startup, storage load, reconnect, or explicit recovery: idle deliveries may finish.
    Force,
    /// A store change, user action, or terminal event.
    Change,
    /// The refresh tick: reclaim stale leases, deadlines, and countdown redraws.
    Tick,
    /// A due/backoff timer fired.
    Timer,
}

enum Terminal {
    Succeeded,
    Failed(String),
    Interrupted(SessionExecutionInterruptedDataReason),
}

impl Inner {
    pub(super) fn follow(&self, tui: &Tui, changes: &Changes) {
        let sessions: Vec<String> = self.records.borrow().keys().cloned().collect();
        if sessions.is_empty() {
            return;
        }
        if changes.all() {
            let weak = tui.weak();
            tui.app.defer(move |_| {
                if let Some(tui) = weak.upgrade() {
                    tui.loops.inner().reconcile_all(&tui, Mode::Force);
                }
            });
            return;
        }
        for session in sessions {
            let id = SessionID(session.clone());
            let became_available = changes.has(&id, Touched::INFO) && self.discovered.borrow_mut().remove(&session);
            if changes.has(&id, Touched::STATUS | Touched::PENDING | Touched::INFO) {
                // Follow signals arrive before the event subscribers that know why a turn ended
                // (failure, user interrupt, shutdown). Reconcile after the signals were handled.
                let mode = if became_available { Mode::Force } else { Mode::Change };
                let weak = tui.weak();
                tui.app.defer(move |_| {
                    if let Some(tui) = weak.upgrade() {
                        tui.loops.inner().reconcile_session(&tui, &session, mode);
                    }
                });
            }
        }
    }

    pub(super) fn event(&self, tui: &Tui, event: &V2Event) {
        match event {
            V2Event::ServerConnected(_) => {
                self.deferred.borrow_mut().clear();
                self.discovered.borrow_mut().clear();
                self.reconcile_all(tui, Mode::Force);
                self.ensure_refresh(tui);
            }
            V2Event::SessionDeleted(event) => {
                let session = event.data.session_id.0.clone();
                self.remove(tui, &session);
                self.deferred.borrow_mut().remove(&session);
                self.discovered.borrow_mut().remove(&session);
            }
            V2Event::SessionInboxEnqueued(event) => {
                let session = event.data.session_id.0.clone();
                if let Some(mut record) = self.record(&session)
                    && record.current_iteration_id.as_deref() == Some(event.data.inbox_id.as_str())
                    && record.status != Status::Completed
                    && record.status != Status::Stopped
                    && record.phase != Phase::AwaitingDelivery
                {
                    record.phase = Phase::AwaitingDelivery;
                    record.updated_at_ms = self.now();
                    self.put(tui, record, true);
                    self.cancel_session_timer(&session);
                }
            }
            V2Event::SessionInboxDelivered(event) => {
                let session = event.data.session_id.0.clone();
                if let Some(mut record) = self.record(&session)
                    && record.current_iteration_id.as_deref() == Some(event.data.inbox_id.as_str())
                    && record.phase == Phase::AwaitingDelivery
                {
                    let now = self.now();
                    record.phase = Phase::AwaitingIdle;
                    record.updated_at_ms = now;
                    record.heartbeat_ms = now;
                    self.put(tui, record, true);
                    self.cancel_session_timer(&session);
                }
            }
            V2Event::SessionInboxDeliveryChanged(_) => {}
            V2Event::SessionInboxCancelled(event) => {
                let session = event.data.session_id.0.clone();
                let Some(mut record) = self.record(&session) else { return };
                if record.current_iteration_id.as_deref() != Some(event.data.inbox_id.as_str()) {
                    return;
                }
                let now = self.now();
                record.current_iteration_id = None;
                record.phase = Phase::Idle;
                record.due_now = false;
                record.next_due_ms = None;
                record.last_outcome = Some("cancelled".into());
                record.updated_at_ms = now;
                record.heartbeat_ms = now;
                let loop_id = record.id.clone();
                if record.status == Status::Active {
                    record.status = Status::Paused;
                    record.reason = Some("paused after loop prompt was cancelled".into());
                    self.put(tui, record, true);
                    self.cancel_session_timer(&session);
                    self.toast(
                        tui,
                        Variant::Warning,
                        "Loop paused",
                        "Loop paused after its prompt was cancelled",
                        Some(&session),
                        Some(&loop_id),
                    );
                } else {
                    self.put(tui, record, true);
                }
                self.ensure_refresh(tui);
            }
            V2Event::SessionExecutionStarted(event) => {
                let session = event.data.session_id.0.clone();
                if self.deferred.borrow_mut().remove(&session) {
                    self.reconcile_session(tui, &session, Mode::Force);
                    return;
                }
                if let Some(mut record) = self.record(&session)
                    && record.phase == Phase::AwaitingDelivery
                    && record.status == Status::Active
                {
                    let iter_id = record.current_iteration_id.clone();
                    let pending = tui.data.read(|state| {
                        state.pending(&event.data.session_id).iter().any(|item| Some(item.id()) == iter_id.as_deref())
                    });
                    if !pending {
                        record.phase = Phase::AwaitingIdle;
                        record.updated_at_ms = self.now();
                        self.put(tui, record, true);
                    }
                }
            }
            V2Event::SessionExecutionSucceeded(event) => {
                let session = event.data.session_id.0.clone();
                self.terminal(tui, &session, Terminal::Succeeded);
            }
            V2Event::SessionExecutionFailed(event) => {
                let session = event.data.session_id.0.clone();
                let message = if event.data.error.message.is_empty() {
                    serde_json::to_string(&event.data.error).unwrap_or_else(|_| "unknown error".to_owned())
                } else {
                    event.data.error.message.clone()
                };
                self.terminal(tui, &session, Terminal::Failed(message));
            }
            V2Event::SessionExecutionInterrupted(event) => {
                let session = event.data.session_id.0.clone();
                self.terminal(tui, &session, Terminal::Interrupted(event.data.reason.clone()));
            }
            _ => {}
        }
    }

    pub(super) fn reconcile_all(&self, tui: &Tui, mode: Mode) {
        if !self.loaded.get() {
            return;
        }
        let sessions: Vec<String> = self.records.borrow().keys().cloned().collect();
        for session in sessions {
            self.reconcile_session(tui, &session, mode);
        }
        self.ensure_refresh(tui);
    }

    pub(super) fn reconcile_session(&self, tui: &Tui, session: &str, mode: Mode) {
        let now = self.now();
        let Some(scanned) = self.record(session) else {
            self.cancel_session_timer(session);
            self.ensure_refresh(tui);
            return;
        };
        if scanned.status != Status::Active {
            self.cancel_session_timer(session);
            self.ensure_refresh(tui);
            return;
        }
        let mut record = scanned;
        if record.runner_id != self.runner_id {
            if now.saturating_sub(record.heartbeat_ms) < RUNNER_LEASE_MS {
                self.ensure_refresh(tui);
                return;
            }
            record.runner_id = self.runner_id.clone();
            record.heartbeat_ms = now;
            record.updated_at_ms = now;
            self.put(tui, record.clone(), true);
        }
        if self.deferred.borrow().contains(session) && mode != Mode::Force {
            self.ensure_refresh(tui);
            return;
        }

        let sid = SessionID(session.to_owned());
        let iter_id = record.current_iteration_id.clone();
        let mut info = None;
        let mut status = SessionStatus::Idle;
        let mut pending_ids = Vec::new();
        let mut has_iter_in_transcript = false;
        let missing = tui.data.read(|state| {
            info = state.session(&sid).cloned();
            status = state.status(&sid);
            pending_ids = state.pending(&sid).iter().map(|item| item.id().to_owned()).collect();
            if let Some(id) = iter_id.as_deref() {
                has_iter_in_transcript = state.messages(&sid).iter().any(|message| message.id() == id);
            }
            state.is_missing(&sid)
        });
        let pending_has_iter =
            record.current_iteration_id.as_ref().is_some_and(|id| pending_ids.iter().any(|pending| pending == id));
        let available = info.as_ref().is_some_and(|info| info.parent_id.is_none()) && !missing;
        let mut finish = false;
        let mut dirty = false;
        match record.phase {
            Phase::AwaitingDelivery => {
                if record.current_iteration_id.is_none() {
                    record.phase = Phase::Idle;
                    record.updated_at_ms = now;
                    dirty = true;
                } else if !pending_has_iter {
                    if status == SessionStatus::Running || has_iter_in_transcript {
                        record.phase = Phase::AwaitingIdle;
                        record.updated_at_ms = now;
                        dirty = true;
                    } else if mode == Mode::Force && status == SessionStatus::Idle && available {
                        finish = true;
                    }
                }
            }
            Phase::AwaitingIdle => {
                if pending_has_iter {
                    record.phase = Phase::AwaitingDelivery;
                    record.updated_at_ms = now;
                    dirty = true;
                } else if status == SessionStatus::Idle && mode == Mode::Force && available {
                    finish = true;
                }
            }
            Phase::Idle => {}
        }
        if mode == Mode::Force && info.is_none() && !missing {
            self.discover(tui, session);
        }
        if mode == Mode::Force
            && record.status == Status::Active
            && record.phase == Phase::Idle
            && !record.due_now
            && record.next_due_ms.is_none()
        {
            let resume = match record.cadence {
                Cadence::Turns { every } => record.iteration == 0 || record.turns_since_fire >= every,
                _ => true,
            };
            if resume {
                record.due_now = true;
                if matches!(record.cadence, Cadence::Turns { .. }) {
                    record.turns_since_fire = 0;
                }
                record.updated_at_ms = now;
                dirty = true;
            }
        }
        let mut completed = false;
        let mut failed = false;
        if finish {
            record.iteration = record.iteration.saturating_add(1);
            record.last_outcome = Some("succeeded".into());
            record.last_error = None;
            failed = false;
            completed = self.after_iteration(&mut record, now, false);
            dirty = true;
            record.updated_at_ms = now;
        }
        if dirty {
            self.put(tui, record.clone(), true);
            if completed && !failed {
                self.toast(
                    tui,
                    Variant::Success,
                    "Loop completed",
                    "The loop finished its configured iterations",
                    Some(session),
                    None,
                );
            }
        }
        self.maybe_fire_or_schedule(tui, session, mode, now);
    }

    pub(super) fn maybe_fire_or_schedule(&self, tui: &Tui, session: &str, mode: Mode, now: i64) {
        let Some(mut record) = self.record(session) else {
            self.cancel_session_timer(session);
            self.ensure_refresh(tui);
            return;
        };
        if record.status != Status::Active || record.phase != Phase::Idle {
            self.cancel_session_timer(session);
            self.ensure_refresh(tui);
            return;
        }
        if record.runner_id != self.runner_id && now.saturating_sub(record.heartbeat_ms) < RUNNER_LEASE_MS {
            self.ensure_refresh(tui);
            return;
        }
        if self.deferred.borrow().contains(session) && mode != Mode::Force {
            self.cancel_session_timer(session);
            self.ensure_refresh(tui);
            return;
        }
        if !Self::online(tui) {
            self.cancel_session_timer(session);
            self.ensure_refresh(tui);
            return;
        }

        let sid = SessionID(session.to_owned());
        let (info, status, pending_empty, missing) = tui.data.read(|state| {
            (state.session(&sid).cloned(), state.status(&sid), state.pending(&sid).is_empty(), state.is_missing(&sid))
        });
        let available = info.as_ref().is_some_and(|info| info.parent_id.is_none()) && !missing;
        if !available {
            if mode == Mode::Force && info.is_none() && !missing {
                self.discover(tui, session);
            }
            self.cancel_session_timer(session);
            self.ensure_refresh(tui);
            return;
        }
        if status != SessionStatus::Idle || !pending_empty {
            let mut changed = false;
            if matches!(record.cadence, Cadence::Time { .. }) && record.next_due_ms.is_some_and(|due| due <= now) {
                record.due_now = true;
                record.next_due_ms = None;
                record.updated_at_ms = now;
                changed = true;
            }
            if changed {
                self.put(tui, record, true);
            }
            self.schedule_timer_for(tui, session);
            self.ensure_refresh(tui);
            return;
        }
        if !record.due_now {
            if matches!(record.cadence, Cadence::Time { .. }) && record.next_due_ms.is_some_and(|due| due <= now) {
                record.due_now = true;
                record.next_due_ms = None;
                record.updated_at_ms = now;
                self.put(tui, record.clone(), true);
            } else {
                self.schedule_timer_for(tui, session);
                self.ensure_refresh(tui);
                return;
            }
        }

        let now = self.now();
        let iteration_number = record.iteration.saturating_add(1);
        let iteration_id = SessionMessageID(opencode_api::id::message());
        record.current_iteration_id = Some(iteration_id.0.clone());
        record.phase = Phase::AwaitingDelivery;
        record.due_now = false;
        record.next_due_ms = None;
        if matches!(record.cadence, Cadence::Turns { .. }) {
            record.turns_since_fire = 0;
        }
        record.runner_id = self.runner_id.clone();
        record.heartbeat_ms = now;
        record.updated_at_ms = now;
        let loop_id = record.id.clone();
        let prompt_text = record.prompt.clone();
        self.put(tui, record, true);
        self.cancel_session_timer(session);

        let mut metadata = IndexMap::new();
        metadata.insert("source".to_owned(), json!("loop"));
        metadata.insert("loopID".to_owned(), json!(loop_id.clone()));
        metadata.insert("iteration".to_owned(), json!(iteration_number));
        let input = SessionPromptInput {
            session_id: sid.clone(),
            id: Some(Some(iteration_id.clone())),
            text: prompt_text,
            metadata: Some(metadata),
            delivery: Some(Some(SessionInboxDelivery::Steer)),
            ..SessionPromptInput::default()
        };
        let task = tui.data.prompt(Prompt { input, gate: None, prepare: None });
        let weak = tui.weak();
        let session = session.to_owned();
        let iteration_key = iteration_id.0.clone();
        tui.app.spawn(task, move |_, result| {
            let Some(tui) = weak.upgrade() else { return };
            if let Err(error) = result {
                tui.loops.inner().prompt_failed(&tui, &session, &iteration_key, &loop_id, &error.to_string());
            }
        });
        self.ensure_refresh(tui);
    }

    pub(super) fn prompt_failed(&self, tui: &Tui, session: &str, iteration_id: &str, loop_id: &str, error: &str) {
        let Some(mut record) = self.record(session) else { return };
        if record.id != loop_id || record.current_iteration_id.as_deref() != Some(iteration_id) {
            return;
        }
        let now = self.now();
        record.current_iteration_id = None;
        record.phase = Phase::Idle;
        record.last_outcome = Some("error".into());
        record.last_error = Some(error.to_owned());
        record.failure_count = record.failure_count.saturating_add(1);
        record.updated_at_ms = now;
        record.heartbeat_ms = now;
        if record.status == Status::Active {
            record.due_now = false;
            record.next_due_ms = Some(now.saturating_add(backoff_ms(record.failure_count)));
            record.turns_since_fire = 0;
        }
        let id = record.id.clone();
        self.put(tui, record, true);
        self.toast(
            tui,
            Variant::Error,
            "Loop error",
            format!("Failed to send loop prompt: {error}"),
            Some(session),
            Some(&id),
        );
        self.schedule_timer_for(tui, session);
        self.ensure_refresh(tui);
    }

    fn terminal(&self, tui: &Tui, session: &str, terminal: Terminal) {
        let now = self.now();
        let Some(mut record) = self.record(session) else { return };
        if record.status == Status::Stopped {
            return;
        }
        if record.status == Status::Active
            && record.runner_id != self.runner_id
            && now.saturating_sub(record.heartbeat_ms) < RUNNER_LEASE_MS
        {
            return;
        }
        if let Terminal::Interrupted(reason) = &terminal {
            if *reason == SessionExecutionInterruptedDataReason::User {
                if record.status == Status::Active {
                    record.status = Status::Paused;
                    record.reason = Some("paused after user interrupt".into());
                    record.last_outcome = Some("interrupted".into());
                    record.last_error = None;
                    record.phase = Phase::Idle;
                    record.current_iteration_id = None;
                    record.due_now = false;
                    record.next_due_ms = None;
                    record.updated_at_ms = now;
                    record.heartbeat_ms = now;
                    let id = record.id.clone();
                    self.put(tui, record, true);
                    self.cancel_session_timer(session);
                    self.toast(
                        tui,
                        Variant::Warning,
                        "Loop paused",
                        "Loop paused after user interrupt",
                        Some(session),
                        Some(&id),
                    );
                    self.ensure_refresh(tui);
                }
                return;
            }
            if *reason == SessionExecutionInterruptedDataReason::Shutdown {
                self.deferred.borrow_mut().insert(session.to_owned());
                record.last_outcome = Some("interrupted".into());
                record.updated_at_ms = now;
                self.put(tui, record, true);
                self.cancel_session_timer(session);
                return;
            }
        }
        self.deferred.borrow_mut().remove(session);
        let failed_message = match terminal {
            Terminal::Succeeded => None,
            Terminal::Failed(message) => Some(message),
            Terminal::Interrupted(_) => Some("Execution interrupted".into()),
        };
        let in_flight = record.phase == Phase::AwaitingIdle && record.current_iteration_id.is_some();
        if in_flight {
            if record.status == Status::Paused {
                record.current_iteration_id = None;
                record.phase = Phase::Idle;
                record.iteration = record.iteration.saturating_add(1);
                record.last_outcome = Some(if failed_message.is_some() { "failed".into() } else { "succeeded".into() });
                if let Some(message) = failed_message {
                    record.last_error = Some(message);
                } else {
                    record.last_error = None;
                }
                record.updated_at_ms = now;
                self.put(tui, record, true);
                return;
            }
            record.current_iteration_id = None;
            record.phase = Phase::Idle;
            record.iteration = record.iteration.saturating_add(1);
            record.updated_at_ms = now;
            record.heartbeat_ms = now;
            let failed = failed_message.is_some();
            if let Some(message) = &failed_message {
                record.last_error = Some(message.clone());
                record.last_outcome = Some("failed".into());
            } else {
                record.last_error = None;
                record.last_outcome = Some("succeeded".into());
            }
            let completed = self.after_iteration(&mut record, now, failed);
            let id = record.id.clone();
            self.put(tui, record, true);
            self.cancel_session_timer(session);
            if let Some(message) = failed_message {
                self.toast(tui, Variant::Error, "Loop iteration failed", message, Some(session), Some(&id));
            } else if completed {
                self.toast(
                    tui,
                    Variant::Success,
                    "Loop completed",
                    "The loop finished its configured iterations",
                    Some(session),
                    None,
                );
            }
            if !completed {
                self.reconcile_session(tui, session, Mode::Change);
                self.schedule_timer_for(tui, session);
            }
            self.ensure_refresh(tui);
            return;
        }

        if record.status != Status::Active {
            return;
        }
        if let Some(message) = failed_message {
            record.failure_count = record.failure_count.saturating_add(1);
            record.last_error = Some(message.clone());
            record.last_outcome = Some("failed".into());
            let backoff = backoff_ms(record.failure_count);
            match record.cadence.clone() {
                Cadence::End => {
                    if record.next_due_ms.is_none() {
                        record.due_now = false;
                        record.next_due_ms = Some(now.saturating_add(backoff));
                    }
                }
                Cadence::Turns { every } => {
                    record.turns_since_fire = record.turns_since_fire.saturating_add(1);
                    if record.due_now || record.turns_since_fire >= every {
                        record.turns_since_fire = 0;
                        record.due_now = false;
                        record.next_due_ms = Some(now.saturating_add(backoff));
                    }
                }
                Cadence::Once => {
                    if record.due_now {
                        record.due_now = false;
                        record.next_due_ms = Some(now.saturating_add(backoff));
                    }
                }
                Cadence::Time { interval_ms } => {
                    if record.due_now {
                        record.due_now = false;
                        record.next_due_ms = Some(now.saturating_add(interval_ms as i64).saturating_add(backoff));
                    } else if let Some(due) = record.next_due_ms {
                        let delayed = now.saturating_add(backoff);
                        if due < delayed {
                            record.next_due_ms = Some(delayed);
                        }
                    }
                }
            }
            record.updated_at_ms = now;
            self.put(tui, record, true);
            self.toast(tui, Variant::Error, "Loop execution failed", message, Some(session), None);
            self.schedule_timer_for(tui, session);
            self.ensure_refresh(tui);
            return;
        }

        let mut changed = false;
        match record.cadence.clone() {
            Cadence::End => {
                if record.next_due_ms.is_none() && !record.due_now {
                    record.due_now = true;
                    changed = true;
                }
            }
            Cadence::Turns { every } => {
                if !record.due_now && record.next_due_ms.is_none() {
                    record.turns_since_fire = record.turns_since_fire.saturating_add(1);
                    if record.turns_since_fire >= every {
                        record.turns_since_fire = 0;
                        record.due_now = true;
                    }
                    changed = true;
                }
            }
            Cadence::Once | Cadence::Time { .. } => {}
        }
        if changed {
            record.updated_at_ms = now;
            self.put(tui, record.clone(), true);
        }
        if record.due_now {
            self.reconcile_session(tui, session, Mode::Change);
        } else {
            self.schedule_timer_for(tui, session);
            self.ensure_refresh(tui);
        }
    }

    /// Applies cadence scheduling after an in-flight iteration ended. The caller already incremented `iteration`.
    /// Returns true when the loop completed.
    pub(super) fn after_iteration(&self, record: &mut Record, now: i64, failed: bool) -> bool {
        if failed {
            record.failure_count = record.failure_count.saturating_add(1);
        } else {
            record.failure_count = 0;
        }
        let backoff = if failed { backoff_ms(record.failure_count) } else { 0 };
        record.phase = Phase::Idle;
        record.current_iteration_id = None;
        record.updated_at_ms = now;
        record.heartbeat_ms = now;
        record.runner_id = self.runner_id.clone();
        let maxed = record.max_iterations.is_some_and(|max| record.iteration >= max);
        if maxed {
            record.status = Status::Completed;
            record.due_now = false;
            record.next_due_ms = None;
            return true;
        }
        match record.cadence.clone() {
            Cadence::End => {
                if failed {
                    record.due_now = false;
                    record.next_due_ms = Some(now.saturating_add(backoff));
                } else {
                    record.due_now = true;
                    record.next_due_ms = None;
                }
                false
            }
            Cadence::Turns { every } => {
                if failed {
                    record.turns_since_fire = 0;
                    record.due_now = false;
                    record.next_due_ms = Some(now.saturating_add(backoff));
                } else {
                    record.turns_since_fire = record.turns_since_fire.saturating_add(1);
                    if record.turns_since_fire >= every {
                        record.turns_since_fire = 0;
                        record.due_now = true;
                    } else {
                        record.due_now = false;
                    }
                    record.next_due_ms = None;
                }
                false
            }
            Cadence::Once => {
                record.status = Status::Completed;
                record.due_now = false;
                record.next_due_ms = None;
                true
            }
            Cadence::Time { interval_ms } => {
                record.due_now = false;
                record.next_due_ms = Some(now.saturating_add(interval_ms as i64).saturating_add(backoff));
                false
            }
        }
    }

    pub(super) fn schedule_timer_for(&self, tui: &Tui, session: &str) {
        let Some(record) = self.record(session) else {
            self.cancel_session_timer(session);
            return;
        };
        let delay_ms = match (record.status, record.phase, record.next_due_ms) {
            (Status::Active, Phase::Idle, Some(due)) => Some(due),
            _ => None,
        };
        let Some(due_ms) = delay_ms else {
            self.cancel_session_timer(session);
            return;
        };
        if let Some(slot) = self.timers.borrow().get(session)
            && slot.due_ms == due_ms
        {
            return;
        }
        self.cancel_session_timer(session);
        let now = self.now();
        let delay = if due_ms > now { (due_ms - now) as u64 } else { 1 };
        let generation = self.timer_gen.get() + 1;
        self.timer_gen.set(generation);
        let weak = tui.weak();
        let session_key = session.to_owned();
        let id = tui.app.set_timeout(Duration::from_millis(delay.max(1)), move |_| {
            let Some(tui) = weak.upgrade() else { return };
            tui.loops.inner().timer_fired(&tui, &session_key, generation);
        });
        self.timers.borrow_mut().insert(session.to_owned(), TimerSlot { id, generation, due_ms });
    }

    pub(super) fn cancel_session_timer(&self, session: &str) {
        if let Some(slot) = self.timers.borrow_mut().remove(session) {
            self.app.cancel_timer(slot.id);
        }
    }

    pub(super) fn timer_fired(&self, tui: &Tui, session: &str, generation: u64) {
        {
            let mut timers = self.timers.borrow_mut();
            match timers.get(session) {
                Some(slot) if slot.generation == generation => {
                    timers.remove(session);
                }
                _ => return,
            }
        }
        let Some(mut record) = self.record(session) else { return };
        if record.status != Status::Active || record.phase != Phase::Idle {
            return;
        }
        let now = self.now();
        if let Some(due) = record.next_due_ms {
            if now < due {
                self.schedule_timer_for(tui, session);
                return;
            }
        }
        record.due_now = true;
        record.next_due_ms = None;
        record.updated_at_ms = now;
        self.put(tui, record, true);
        self.reconcile_session(tui, session, Mode::Timer);
    }

    pub(super) fn ensure_refresh(&self, tui: &Tui) {
        let active = self.records.borrow().values().any(|record| record.status == Status::Active);
        if active {
            if self.refresh.borrow().is_some() {
                return;
            }
            let generation = self.refresh_gen.get() + 1;
            self.refresh_gen.set(generation);
            let weak = tui.weak();
            let id = tui.app.set_timeout(Duration::from_millis(REFRESH_MS), move |_| {
                let Some(tui) = weak.upgrade() else { return };
                tui.loops.inner().refresh_fired(&tui, generation);
            });
            *self.refresh.borrow_mut() = Some(TimerSlot { id, generation, due_ms: 0 });
            return;
        }
        if let Some(slot) = self.refresh.borrow_mut().take() {
            self.app.cancel_timer(slot.id);
        }
    }

    pub(super) fn refresh_fired(&self, tui: &Tui, generation: u64) {
        {
            let mut refresh = self.refresh.borrow_mut();
            match refresh.as_ref() {
                Some(slot) if slot.generation == generation => {
                    *refresh = None;
                }
                _ => return,
            }
        }
        let now = self.now();
        let sessions: Vec<String> = self.records.borrow().keys().cloned().collect();
        let mut heartbeats = Vec::new();
        for session in &sessions {
            let Some(mut record) = self.record(session) else { continue };
            if record.status != Status::Active {
                continue;
            }
            if record.runner_id == self.runner_id {
                if now.saturating_sub(record.heartbeat_ms) >= HEARTBEAT_MS {
                    record.heartbeat_ms = now;
                    if let Some(slot) = self.records.borrow_mut().get_mut(session) {
                        slot.heartbeat_ms = now;
                    }
                    heartbeats.push(record);
                }
            } else if now.saturating_sub(record.heartbeat_ms) >= RUNNER_LEASE_MS {
                record.runner_id = self.runner_id.clone();
                record.heartbeat_ms = now;
                record.updated_at_ms = now;
                self.put(tui, record, true);
                self.reconcile_session(tui, session, Mode::Force);
            }
        }
        for record in heartbeats {
            self.persist_record(&record);
        }
        for session in &sessions {
            if self.record(session).is_some_and(|record| record.status == Status::Active) {
                self.reconcile_session(tui, session, Mode::Tick);
            }
        }
        self.notify_view(tui);
        self.ensure_refresh(tui);
    }

    pub(super) fn discover(&self, tui: &Tui, session: &str) {
        if !Self::online(tui) {
            return;
        }
        if !self.discovered.borrow_mut().insert(session.to_owned()) {
            return;
        }
        let id = SessionID(session.to_owned());
        let task = tui.data.session_sync(&id, false);
        tui.app.spawn(task, |_, _| {});
    }
}
