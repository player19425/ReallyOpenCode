//! Native port of the `opencode-tui-usage` sidebar plugin.
//!
//! Built into `opencode-native` (no JS/Bun host): the same eight collapsible sections, persistent fold state,
//! inline/external JSONC configuration, collapsed-header summaries, subagent tree, cache TTL, pricing, tools,
//! skills, speed and subagent tooltips/context menu, computed natively from the TUI store.
//!
//! Performance: heavy statistics are computed at most once per `display.updateThrottleMs` while messages stream
//! in, and a render that changes nothing returns `Node::keep`. The unchanged intervals are ticked by one 250 ms
//! waker solely for cache-TTL seconds and deferred throttled updates.

pub mod config_io;
pub mod folds;
pub mod model;
pub mod view;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use opencode_api::generated::{
    ModelInfo, ModelRef, SessionInfo, SessionMessageInfo, SessionMessageSkill, TokenUsageInfo, V2Event,
};
use opencode_plugin::abi::interact::{Anchor, Button, Event, Handled, Overlay, PointerKind};
use opencode_plugin::abi::v2::{Node, Place, Surface, View};
use opencode_plugin::abi::{self, Action, Command, Placement, Route, Toast, Variant};
use opencode_plugin::slot;
use serde_json::{Value, json};

use self::config_io::{ConfigPaths, ConfigSource};
use self::folds::Folds;
use self::model::{
    AgentOutcome, CacheTtlState, ComputedUsage, PluginConfig, SessionSnapshot, StreamingNow, StreamingPhase,
    SubAgentSummary, UsageInput, active_reported_tokens, assistant_messages, bound_active_context, build_subagent_rows,
    compute_avg_token_speed, compute_usage, context_used_tokens, empty_session_snapshot, has_reported_usage,
    prompt_token_total, snapshot_from_session,
};
use super::{hidden, kept};

pub const ID: &str = config_io::PLUGIN_ID;
pub(super) const ENABLED: &str = "reallyopencode.usage.enabled";

pub fn plugin() -> abi::Plugin {
    abi::Plugin { id: ID, setup }
}

const ROOT: &str = "usage";
const TOOLTIP: &str = "usage.tooltip";
const MENU: &str = "usage.menu";
const MENU_WIDTH: u16 = 17;

fn now_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|duration| duration.as_millis() as f64).unwrap_or(0.0)
}

#[derive(Clone, Debug, Default)]
struct StepsState {
    baseline: Option<SessionInfo>,
    snapshot: SessionSnapshot,
    retired: bool,
}

#[derive(Clone)]
struct Live {
    session_id: String,
    selected_model: Option<ModelRef>,
    steps: StepsState,
    observed_skills: HashMap<String, SessionMessageInfo>,
    retry: i64,
    first_output_time: HashMap<String, f64>,
    ttft_ms: HashMap<String, f64>,
    started: HashMap<String, f64>,
    seen_steps: HashSet<String>,
    stream_started: f64,
    streamed_chars: usize,
    last_stream_publish: f64,
    streaming: StreamingNow,
}

impl Default for Live {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            selected_model: None,
            steps: StepsState::default(),
            observed_skills: HashMap::new(),
            retry: 0,
            first_output_time: HashMap::new(),
            ttft_ms: HashMap::new(),
            started: HashMap::new(),
            seen_steps: HashSet::new(),
            stream_started: 0.0,
            streamed_chars: 0,
            last_stream_publish: 0.0,
            streaming: StreamingNow::default(),
        }
    }
}

impl Live {
    fn switch(&mut self, session: &str) {
        if self.session_id == session {
            return;
        }
        let selected = None;
        *self = Self { session_id: session.to_owned(), selected_model: selected, ..Self::default() };
    }

    fn reset_streaming(&mut self, phase: StreamingPhase) {
        self.stream_started = 0.0;
        self.streamed_chars = 0;
        self.last_stream_publish = 0.0;
        self.streaming = StreamingNow::new(phase, 0.0);
    }
}

#[derive(Clone, Debug, PartialEq)]
enum OverlayState {
    None,
    Tooltip {
        kind: view::TooltipKind,
        title: String,
        agent: String,
        session_id: String,
        model: String,
        provider_id: String,
        variant: Option<String>,
        width: u16,
    },
    Menu {
        session_id: String,
    },
}

struct TickerState {
    deadline: Option<Instant>,
    stop: bool,
}

/// Deadline-driven waker: only wakes the host for an open cache-TTL second or a deferred throttled
/// update, and parks indefinitely otherwise (no 4 Hz idle wakeups).
#[derive(Clone)]
struct Ticker {
    inner: Arc<(Mutex<TickerState>, Condvar)>,
}

impl Ticker {
    fn new(waker: abi::Waker) -> Self {
        let inner = Arc::new((Mutex::new(TickerState { deadline: None, stop: false }), Condvar::new()));
        let thread_inner = inner.clone();
        let _ = std::thread::Builder::new().name("usage-ticker".into()).spawn(move || {
            let (lock, cv) = &*thread_inner;
            let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());
            loop {
                if state.stop {
                    break;
                }
                match state.deadline {
                    None => {
                        state = cv.wait(state).unwrap_or_else(|error| error.into_inner());
                    }
                    Some(deadline) => {
                        let now = Instant::now();
                        if now >= deadline {
                            state.deadline = None;
                            drop(state);
                            waker.wake();
                            state = lock.lock().unwrap_or_else(|error| error.into_inner());
                        } else {
                            let (guard, _) =
                                cv.wait_timeout(state, deadline - now).unwrap_or_else(|error| error.into_inner());
                            state = guard;
                        }
                    }
                }
            }
        });
        Self { inner }
    }

    fn schedule(&self, deadline: Option<Instant>) {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());
        let changed = match (state.deadline, deadline) {
            (None, None) => false,
            (Some(current), Some(next)) if next < current => {
                state.deadline = Some(next);
                true
            }
            (Some(_), None) => {
                state.deadline = None;
                true
            }
            (None, Some(next)) => {
                state.deadline = Some(next);
                true
            }
            _ => false,
        };
        if changed {
            cv.notify_all();
        }
    }

    fn stop(&self) {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());
        state.stop = true;
        state.deadline = None;
        cv.notify_all();
    }
}

struct Shared {
    config: PluginConfig,
    paths: Option<ConfigPaths>,
    config_stamp: String,
    external_config: bool,
    live: Live,
    agents_name: HashMap<String, String>,
    agents_system: HashMap<String, String>,
    agents_requested: bool,
    agents_pending: HashSet<u64>,
    root_session: String,
    root_location: Option<String>,
    overlay: OverlayState,
    dirty: bool,
    last_compute: Option<Instant>,
    last_stamp_check: Option<Instant>,
    ttl_active: bool,
    subs: HashMap<String, SubAgentSummary>,
    /// Last computed usage, reused for cache-TTL ticks and size/local-only redraws.
    cached_usage: Option<ComputedUsage>,
    /// Last cache-active assistant's `(completed ms, provider, model)` for the one-second TTL refresh.
    ttl_anchor: Option<(f64, String, String)>,
    /// Cached descendant summaries; root streaming deltas do not invalidate them.
    sub_agents_cache: Vec<SubAgentSummary>,
    sub_agents_root: String,
    /// Descendant session ids of the cached subagent list, to ignore unrelated tabs' events.
    sub_ids: HashSet<String>,
    /// Per-child derived metrics, reused unless that child's transcript changed.
    child_cache: HashMap<String, SubAgentSummary>,
    dirty_children: HashSet<String>,
    children_all_dirty: bool,
    subs_dirty: bool,
    last_folds: Folds,
    ticker: Option<Ticker>,
    pending_toast: Option<String>,
}

impl Shared {
    fn config(&self) -> PluginConfig {
        self.config.clone()
    }
}

fn load_config(
    options: Option<&Value>,
    paths: Option<ConfigPaths>,
) -> (PluginConfig, Option<ConfigPaths>, String, bool, Option<Value>, Option<String>) {
    let loaded = config_io::load_startup(options, paths);
    let inline = match &loaded.source {
        Some(ConfigSource::Inline(value)) => Some(value.clone()),
        _ => None,
    };
    let external = inline.is_none();
    let stamp = loaded.paths.as_ref().map(config_io::stamp).unwrap_or_default();
    let (config, error) = match &loaded.source {
        Some(ConfigSource::Inline(value)) => (
            model::resolve_inline_plugin_config(value).unwrap_or_else(|| model::normalize_plugin_config(&Value::Null)),
            None,
        ),
        Some(ConfigSource::File { text, .. }) => match model::parse_plugin_config(text) {
            Ok(config) => (config, loaded.error.clone()),
            Err(_) => (
                model::normalize_plugin_config(&Value::Null),
                Some("Config could not be parsed; fix it to apply your changes.".to_owned()),
            ),
        },
        None => (
            model::normalize_plugin_config(&Value::Null),
            loaded.error.map(|_| "Config could not be parsed; fix it to apply your changes.".to_owned()),
        ),
    };
    (config, loaded.paths, stamp, external, inline, error)
}

fn folds_map(folds: &Folds) -> HashMap<String, bool> {
    let mut map = HashMap::new();
    for key in folds::KEYS {
        map.insert(key.to_owned(), folds.get(key));
    }
    map
}

fn setup(setup: &mut abi::Setup) -> Result<(), String> {
    setup.storage_key(folds::STORAGE_KEY);

    let paths = config_io::config_paths();
    let options_value = setup.options().and_then(|text| serde_json::from_str::<Value>(text).ok());
    let (config, config_paths, stamp, external, _inline_options, error) = load_config(options_value.as_ref(), paths);
    let placement = match config.display.sidebar_position {
        model::SidebarPosition::Top => Placement::prepend(slot::SIDEBAR_CONTENT),
        model::SidebarPosition::Bottom => Placement::append(slot::SIDEBAR_CONTENT),
    };

    let ticker = setup.waker().map(Ticker::new);
    let shared = Rc::new(RefCell::new(Shared {
        config,
        paths: config_paths,
        config_stamp: stamp,
        external_config: external,
        live: Live::default(),
        agents_name: HashMap::new(),
        agents_system: HashMap::new(),
        agents_requested: false,
        agents_pending: HashSet::new(),
        root_session: String::new(),
        root_location: None,
        overlay: OverlayState::None,
        dirty: false,
        last_compute: None,
        last_stamp_check: None,
        ttl_active: false,
        subs: HashMap::new(),
        cached_usage: None,
        ttl_anchor: None,
        sub_agents_cache: Vec::new(),
        sub_agents_root: String::new(),
        sub_ids: HashSet::new(),
        child_cache: HashMap::new(),
        dirty_children: HashSet::new(),
        children_all_dirty: true,
        subs_dirty: true,
        last_folds: Folds::default(),
        ticker: ticker.clone(),
        pending_toast: error,
    }));

    // Commands: hidden clicks and subagent actions.
    setup.command(Command::new("usage.toggle"), {
        let shared = shared.clone();
        move |host, input| {
            let key = input.unwrap_or("panel");
            let folds = Folds::from_storage(host.storage_get(folds::STORAGE_KEY).as_ref());
            if let Some(next) = folds.toggled(key) {
                host.storage_merge(folds::STORAGE_KEY, serde_json::Map::from_iter([(key.to_owned(), json!(next))]));
            }
            let _ = &shared;
        }
    });
    setup.command(Command::new("usage.open"), {
        let shared = shared.clone();
        move |host, input| {
            if let Some(id) = input.filter(|id| !id.is_empty()) {
                let _ = &shared;
                host.navigate(Route::Session { id: id.to_owned() });
            }
        }
    });
    setup.command(Command::new("usage.copy"), {
        let shared = shared.clone();
        move |host, input| {
            if let Some(id) = input.filter(|id| !id.is_empty()) {
                let _ = &shared;
                host.copy(id, Some(Action::command("usage.copied")));
            }
        }
    });
    setup.command(Command::new("usage.copied"), {
        let shared = shared.clone();
        move |host, _| {
            let _ = &shared;
            host.toast(Toast::new(Variant::Info, "Session ID copied to clipboard"));
        }
    });
    setup.command(Command::new("usage.menu.open"), {
        let shared = shared.clone();
        move |host, _| {
            let menu = match shared.borrow().overlay.clone() {
                OverlayState::Menu { session_id } => Some(session_id),
                _ => None,
            };
            if let Some(session_id) = menu {
                host.close_overlay(MENU);
                shared.borrow_mut().overlay = OverlayState::None;
                host.navigate(Route::Session { id: session_id });
            }
        }
    });
    setup.command(Command::new("usage.menu.copy"), {
        let shared = shared.clone();
        move |host, _| {
            let menu = match shared.borrow().overlay.clone() {
                OverlayState::Menu { session_id } => Some(session_id),
                _ => None,
            };
            if let Some(session_id) = menu {
                host.close_overlay(MENU);
                shared.borrow_mut().overlay = OverlayState::None;
                host.copy(&session_id, Some(Action::command("usage.copied")));
            }
        }
    });

    // Wake the host only when a cache-TTL second or deferred throttled update is due.
    if let Some(ticker) = ticker {
        setup.on_dispose(move |_| ticker.stop());
    }

    // Toast pending configuration errors and backfill agent prompts for the System context bucket.
    setup.on_wake({
        let shared = shared.clone();
        move |host| {
            let mut state = shared.borrow_mut();
            if let Some(message) = state.pending_toast.take() {
                host.toast(Toast::new(Variant::Error, message).title("opencode-tui-usage"));
            }
            if !state.agents_requested && !state.root_session.is_empty() {
                if let Some(directory) = state.root_location.clone() {
                    state.agents_requested = true;
                    let mut fetch = abi::Fetch::default();
                    fetch.method = "GET".to_owned();
                    fetch.path = "/api/agent".to_owned();
                    fetch.query = vec![("location[directory]".to_owned(), directory)];
                    fetch.body = None;
                    fetch.bytes = false;
                    match host.try_fetch(fetch) {
                        Ok(id) => {
                            state.agents_pending.insert(id.0);
                        }
                        Err(_) => state.agents_requested = false,
                    }
                }
            }
        }
    });

    setup.on_reply({
        let shared = shared.clone();
        let waker = setup.waker();
        move |_host, id, reply| {
            let mut state = shared.borrow_mut();
            if !state.agents_pending.remove(&id.0) {
                return;
            }
            if let Ok(value) = reply {
                let list = value.get("data").and_then(Value::as_array).cloned().unwrap_or_default();
                for item in list {
                    let Some(agent_id) = item.get("id").and_then(Value::as_str) else { continue };
                    if let Some(name) = item.get("name").and_then(Value::as_str) {
                        state.agents_name.insert(agent_id.to_owned(), name.to_owned());
                    }
                    if let Some(system) = item.get("system").and_then(Value::as_str) {
                        state.agents_system.insert(agent_id.to_owned(), system.to_owned());
                    }
                }
                state.dirty = true;
                state.subs_dirty = true;
                drop(state);
                if let Some(waker) = &waker {
                    waker.wake();
                }
            }
        }
    });

    // Non-delta server events for live speed, retries, provisional first-turn steps, skills and model switching.
    setup.on_event(
        &[
            "session.model.selected",
            "session.execution.started",
            "session.execution.succeeded",
            "session.execution.failed",
            "session.execution.interrupted",
            "session.step.started",
            "session.step.streamed",
            "session.step.ended",
            "session.step.failed",
            "session.text.started",
            "session.reasoning.started",
            "session.tool.input.started",
            "session.skill.activated",
            "session.retry.scheduled",
        ],
        {
            let shared = shared.clone();
            move |host, event| {
                handle_event(&shared, host, event);
            }
        },
    );

    // Streaming deltas: throttled live speed.
    setup.on_deltas({
        let shared = shared.clone();
        move |_host, events| {
            let mut changed = false;
            let mut state = shared.borrow_mut();
            for event in events {
                match event {
                    V2Event::SessionTextDelta(event) => {
                        changed |= live_delta(
                            &mut state,
                            event.created,
                            &event.data.session_id.0,
                            event.data.delta.encode_utf16().count(),
                        );
                    }
                    V2Event::SessionReasoningDelta(event) => {
                        changed |= live_delta(
                            &mut state,
                            event.created,
                            &event.data.session_id.0,
                            event.data.delta.encode_utf16().count(),
                        );
                    }
                    _ => {}
                }
            }
            if changed {
                state.dirty = true;
            }
        }
    });

    // Main sidebar panel.
    let panel = Surface::new("usage", Place::Slot(placement), {
        let shared = shared.clone();
        move |cx: &mut View<'_>| render_panel(cx, &shared)
    })
    .mounts()
    .on({
        let shared = shared.clone();
        let waker = setup.waker();
        move |host, event| {
            handle_panel_event(host, event, &shared, waker.as_ref());
            Handled::Pass
        }
    });
    setup.surface(panel);

    // Tooltip overlay.
    let tooltip = Surface::new(TOOLTIP, Place::Overlay(TOOLTIP.to_owned()), {
        let shared = shared.clone();
        move |cx: &mut View<'_>| render_tooltip(cx, &shared)
    })
    .on({
        let shared = shared.clone();
        move |host, event| {
            if let Event::Closed { surface } = event {
                if surface == TOOLTIP {
                    let is_tooltip = matches!(shared.borrow().overlay, OverlayState::Tooltip { .. });
                    if is_tooltip {
                        shared.borrow_mut().overlay = OverlayState::None;
                    }
                }
            }
            let _ = host;
            Handled::Pass
        }
    });
    setup.surface(tooltip);

    // Agent context menu overlay.
    let menu = Surface::new(MENU, Place::Overlay(MENU.to_owned()), {
        let shared = shared.clone();
        move |cx: &mut View<'_>| render_menu(cx, &shared)
    })
    .on({
        let shared = shared.clone();
        move |host, event| handle_menu_event(host, event, &shared)
    });
    setup.surface(menu);

    Ok(())
}

/// Updates streaming speed for one delta; returns whether the displayed value should refresh.
fn live_delta(state: &mut Shared, created: f64, session_id: &str, characters: usize) -> bool {
    let live = &mut state.live;
    if live.session_id != session_id {
        return false;
    }
    live.streamed_chars += characters;
    if live.streamed_chars == 0 {
        return false;
    }
    if live.stream_started == 0.0 {
        live.stream_started = created;
    }
    let elapsed = created - live.stream_started;
    let speed = model::streaming_speed(live.streamed_chars, elapsed);
    if created - live.last_stream_publish < 250.0 {
        return false;
    }
    live.last_stream_publish = created;
    live.streaming =
        StreamingNow::new(if speed > 0.0 { StreamingPhase::Active } else { StreamingPhase::Warmup }, speed);
    true
}

fn handle_event(shared: &Rc<RefCell<Shared>>, host: &dyn abi::Host, event: &V2Event) {
    let mut state = shared.borrow_mut();
    let root = state.live.session_id.clone();
    let matches = |session_id: &str| session_id == root;
    match event {
        V2Event::SessionModelSelected(event) => {
            if matches(&event.data.session_id.0) {
                state.live.selected_model = Some(event.data.model.clone());
                state.dirty = true;
            }
        }
        V2Event::SessionExecutionStarted(event) => {
            if matches(&event.data.session_id.0) {
                state.live.reset_streaming(StreamingPhase::Warmup);
                state.dirty = true;
            }
        }
        V2Event::SessionExecutionSucceeded(event) => {
            if matches(&event.data.session_id.0) {
                state.live.reset_streaming(StreamingPhase::Idle);
                state.dirty = true;
            }
        }
        V2Event::SessionExecutionFailed(event) => {
            if matches(&event.data.session_id.0) {
                state.live.reset_streaming(StreamingPhase::Idle);
                state.dirty = true;
            }
        }
        V2Event::SessionExecutionInterrupted(event) => {
            if matches(&event.data.session_id.0) {
                state.live.reset_streaming(StreamingPhase::Idle);
                state.dirty = true;
            }
        }
        V2Event::SessionStepStarted(event) => {
            if matches(&event.data.session_id.0) {
                state.live.started.insert(event.data.assistant_message_id.0.clone(), event.created);
                state.live.reset_streaming(StreamingPhase::Warmup);
                state.dirty = true;
            }
        }
        V2Event::SessionStepStreamed(event) => {
            if matches(&event.data.session_id.0) {
                state.live.reset_streaming(StreamingPhase::Idle);
                state.dirty = true;
            }
        }
        V2Event::SessionStepEnded(event) => {
            if matches(&event.data.session_id.0) {
                state.live.reset_streaming(StreamingPhase::Idle);
                let id = event.data.assistant_message_id.0.clone();
                if state.live.seen_steps.insert(id) {
                    accumulate_step(
                        &mut state,
                        host,
                        &event.data.session_id.0,
                        event.data.cost,
                        Some(&event.data.tokens),
                    );
                }
                state.dirty = true;
            }
        }
        V2Event::SessionStepFailed(event) => {
            if matches(&event.data.session_id.0) {
                state.live.reset_streaming(StreamingPhase::Idle);
                let id = event.data.assistant_message_id.0.clone();
                if state.live.seen_steps.insert(id) {
                    accumulate_step(
                        &mut state,
                        host,
                        &event.data.session_id.0,
                        event.data.cost.unwrap_or(0.0),
                        event.data.tokens.as_ref(),
                    );
                }
                state.dirty = true;
            }
        }
        V2Event::SessionTextStarted(event) => {
            first_output(&mut state, event.created, &event.data.session_id.0, &event.data.assistant_message_id.0)
        }
        V2Event::SessionReasoningStarted(event) => {
            first_output(&mut state, event.created, &event.data.session_id.0, &event.data.assistant_message_id.0)
        }
        V2Event::SessionToolInputStarted(event) => {
            first_output(&mut state, event.created, &event.data.session_id.0, &event.data.assistant_message_id.0)
        }
        V2Event::SessionSkillActivated(event) => {
            if matches(&event.data.session_id.0) {
                let message = SessionMessageSkill {
                    id: opencode_api::generated::SessionMessageID(format!("msg_{}", event.id.0)),
                    metadata: event.metadata.clone(),
                    time: opencode_api::generated::SessionInboxUserTime { created: event.created },
                    r#type: opencode_api::generated::tag::Skill,
                    skill: event.data.id.clone(),
                    name: event.data.name.clone(),
                    text: event.data.text.clone(),
                };
                state.live.observed_skills.insert(message.id.0.clone(), SessionMessageInfo::Skill(message));
                state.dirty = true;
            }
        }
        V2Event::SessionRetryScheduled(event) => {
            if matches(&event.data.session_id.0) {
                state.live.retry = state.live.retry.max(event.data.attempt - 1);
                state.dirty = true;
            }
        }
        _ => {}
    }
}

fn first_output(state: &mut Shared, created: f64, session_id: &str, message_id: &str) {
    if state.live.session_id != session_id {
        return;
    }
    let Some(started) = state.live.started.get(message_id).copied() else { return };
    if state.live.first_output_time.contains_key(message_id) {
        return;
    }
    state.live.first_output_time.insert(message_id.to_owned(), created);
    if let Some(ttft) = model::live_ttft_ms(Some(started), created) {
        state.live.ttft_ms.insert(message_id.to_owned(), ttft);
    }
    if state.live.stream_started == 0.0 {
        state.live.stream_started = created;
    }
    state.dirty = true;
}

fn accumulate_step(
    state: &mut Shared,
    host: &dyn abi::Host,
    session_id: &str,
    cost: f64,
    tokens: Option<&TokenUsageInfo>,
) {
    if state.live.steps.retired {
        return;
    }
    let Some(session) = host.session(session_id) else { return };
    let cached = snapshot_from_session(&session.info);
    if has_reported_usage(&cached) {
        state.live.steps.retired = true;
        return;
    }
    let Some(tokens) = tokens else { return };
    let previous = if state.live.steps.baseline.as_ref() == Some(&session.info) {
        state.live.steps.snapshot.clone()
    } else {
        empty_session_snapshot()
    };
    let mut snapshot = previous;
    snapshot.cost += cost;
    snapshot.input += tokens.input;
    snapshot.output += tokens.output;
    snapshot.reasoning += tokens.reasoning;
    snapshot.cache_read += tokens.cache.read;
    snapshot.cache_write += tokens.cache.write;
    state.live.steps = StepsState { baseline: Some(session.info), snapshot, retired: false };
}

fn parse_agent_node(node: &str) -> Option<(&str, &str)> {
    let rest = node.strip_prefix("usage.agent.")?;
    let (id, suffix) = rest.rsplit_once('.')?;
    Some((id, suffix))
}

fn handle_panel_event(host: &dyn abi::Host, event: &Event, shared: &Rc<RefCell<Shared>>, waker: Option<&abi::Waker>) {
    match event {
        Event::Pointer(pointer) => {
            if pointer.node.starts_with("usage.model") {
                if pointer.kind == PointerKind::Up && pointer.button == Some(Button::Left) {
                    host.dispatch("model.list", None);
                }
                return;
            }
            if pointer.node.starts_with("usage.variant") {
                if pointer.kind == PointerKind::Up && pointer.button == Some(Button::Left) {
                    host.dispatch("variant.list", None);
                }
                return;
            }
            let Some((id, suffix)) = parse_agent_node(&pointer.node) else { return };
            match (pointer.kind, pointer.button) {
                (PointerKind::Up, Some(Button::Right)) => {
                    let state = shared.borrow();
                    let Some(child) = state.subs.get(id) else { return };
                    let _ = child;
                    let id = id.to_owned();
                    drop(state);
                    shared.borrow_mut().overlay = OverlayState::Menu { session_id: id };
                    let popup = shared.borrow().config.display.agent_popup_style;
                    let border =
                        matches!(popup, model::AgentPopupStyle::Border | model::AgentPopupStyle::ContrastBorder);
                    host.overlay(Overlay {
                        surface: MENU.to_owned(),
                        anchor: Anchor::Point { x: pointer.screen_x, y: pointer.screen_y.saturating_add(1) },
                        width: MENU_WIDTH,
                        height: if border { 4 } else { 2 },
                    });
                }
                (PointerKind::Up, Some(Button::Left)) if suffix == "title" || suffix == "model" => {
                    if shared.borrow().subs.contains_key(id) {
                        host.navigate(Route::Session { id: id.to_owned() });
                    }
                }
                (PointerKind::Up, Some(Button::Left)) if suffix == "id" => {
                    if shared.borrow().subs.contains_key(id) {
                        host.copy(id, Some(Action::command("usage.copied")));
                    }
                }
                _ => {}
            }
        }
        Event::Hover { node, inside } => {
            let Some((id, suffix)) = parse_agent_node(node) else { return };
            if suffix != "title" && suffix != "model" && suffix != "id" {
                return;
            }
            let mut changed = false;
            if *inside {
                let data = {
                    let state = shared.borrow();
                    let Some(child) = state.subs.get(id) else { return };
                    let kind = if suffix == "id" { view::TooltipKind::Id } else { view::TooltipKind::Title };
                    let title = model::child_title(child);
                    let agent = model::sub_agent_name(child);
                    let (width, height) = tooltip_size(
                        kind.clone(),
                        &title,
                        &agent,
                        &child.id,
                        &child.model,
                        &child.variant,
                        state.config.display.agent_popup_style,
                    );
                    let data = OverlayState::Tooltip {
                        kind,
                        title,
                        agent,
                        session_id: child.id.clone(),
                        model: child.model.clone(),
                        provider_id: child.provider_id.clone(),
                        variant: child.variant.clone(),
                        width,
                    };
                    (data, width, height)
                };
                let (data, width, height) = data;
                // Moving within the same row (title/model/id, repeated hover or a redraw) must not close and
                // reopen the overlay: that flickers and makes the host feel busy under the pointer.
                if shared.borrow().overlay != data {
                    shared.borrow_mut().overlay = data;
                    host.overlay(Overlay {
                        surface: TOOLTIP.to_owned(),
                        anchor: Anchor::Node { node: node.clone() },
                        width,
                        height,
                    });
                    changed = true;
                }
            } else {
                let tooltip = match shared.borrow().overlay.clone() {
                    OverlayState::Tooltip { session_id, kind, .. } => Some((session_id, kind)),
                    _ => None,
                };
                if let Some((session_id, kind)) = tooltip {
                    let same = session_id == id
                        && matches!(
                            (&kind, suffix),
                            (view::TooltipKind::Id, "id") | (view::TooltipKind::Title, "title" | "model")
                        );
                    if same {
                        shared.borrow_mut().overlay = OverlayState::None;
                        host.close_overlay(TOOLTIP);
                        changed = true;
                    }
                }
            }
            if changed && let Some(waker) = waker {
                waker.wake();
            }
        }
        Event::Closed { surface } => {
            if surface == MENU || surface == TOOLTIP {
                let matches = match (&shared.borrow().overlay, surface.as_str()) {
                    (OverlayState::Menu { .. }, MENU) | (OverlayState::Tooltip { .. }, TOOLTIP) => true,
                    _ => false,
                };
                if matches {
                    shared.borrow_mut().overlay = OverlayState::None;
                }
            }
        }
        _ => {}
    }
}

fn handle_menu_event(host: &dyn abi::Host, event: &Event, shared: &Rc<RefCell<Shared>>) -> Handled {
    match event {
        Event::Pointer(pointer) if pointer.kind == PointerKind::Up && pointer.button == Some(Button::Left) => {
            if pointer.node == "usage.menu.open" {
                let menu = match shared.borrow().overlay.clone() {
                    OverlayState::Menu { session_id } => Some(session_id),
                    _ => None,
                };
                if let Some(session_id) = menu {
                    host.close_overlay(MENU);
                    shared.borrow_mut().overlay = OverlayState::None;
                    host.navigate(Route::Session { id: session_id });
                }
                Handled::Consume
            } else if pointer.node == "usage.menu.copy" {
                let menu = match shared.borrow().overlay.clone() {
                    OverlayState::Menu { session_id } => Some(session_id),
                    _ => None,
                };
                if let Some(session_id) = menu {
                    host.close_overlay(MENU);
                    shared.borrow_mut().overlay = OverlayState::None;
                    host.copy(&session_id, Some(Action::command("usage.copied")));
                }
                Handled::Consume
            } else {
                Handled::Pass
            }
        }
        Event::Closed { surface } if surface == MENU => {
            let is_menu = matches!(shared.borrow().overlay, OverlayState::Menu { .. });
            if is_menu {
                shared.borrow_mut().overlay = OverlayState::None;
            }
            Handled::Pass
        }
        _ => Handled::Pass,
    }
}

fn tooltip_size(
    kind: view::TooltipKind,
    title: &str,
    agent: &str,
    session_id: &str,
    model: &str,
    variant: &Option<String>,
    style: model::AgentPopupStyle,
) -> (u16, u16) {
    let lines = match kind {
        view::TooltipKind::Id => vec!["Session ID:".to_owned(), session_id.to_owned()],
        view::TooltipKind::Title => vec![
            title.to_owned(),
            format!("Agent: {agent}"),
            format!("Session ID: {session_id}"),
            format!("Model: {model}{}", model::display_variant(variant.as_deref())),
        ],
    };
    let border = matches!(style, model::AgentPopupStyle::Border | model::AgentPopupStyle::ContrastBorder);
    let width =
        lines.iter().map(|line| model::visual_width(line)).max().unwrap_or(10).max(10) + if border { 2 } else { 2 };
    let height = lines.len() as i32 + if border { 2 } else { 0 };
    (width.clamp(10, 80) as u16, height.clamp(2, 12) as u16)
}

fn reload_external_config_if_changed(state: &mut Shared) -> bool {
    if !state.external_config {
        return false;
    }
    let Some(paths) = state.paths.as_ref() else { return false };
    let stamp = config_io::stamp(paths);
    if stamp == state.config_stamp {
        return false;
    }
    state.config_stamp = stamp;
    let loaded = config_io::load_external(paths);
    let mut changed = false;
    match loaded.source {
        Some(ConfigSource::File { text, .. }) => match model::parse_plugin_config(&text) {
            Ok(config) => {
                changed = config != state.config;
                state.config = config;
                state.pending_toast = None;
            }
            Err(_) => {
                state.pending_toast = Some("Config could not be parsed; fix it to apply your changes.".to_owned());
            }
        },
        Some(ConfigSource::Inline(value)) => {
            if let Some(config) = model::resolve_inline_plugin_config(&value) {
                changed = config != state.config;
                state.config = config;
            }
        }
        None => {
            // Missing external files retain the last valid configuration on reload, as the TS plugin does.
        }
    }
    changed
}

fn render_panel(cx: &mut View<'_>, shared: &Rc<RefCell<Shared>>) -> Node {
    if cx.read.setting(ENABLED) == Some(Value::Bool(false)) {
        let mut state = shared.borrow_mut();
        state.overlay = OverlayState::None;
        state.last_compute = None;
        state.dirty = true;
        state.subs_dirty = true;
        state.children_all_dirty = true;
        if let Some(ticker) = &state.ticker {
            ticker.schedule(None);
        }
        return hidden(ROOT);
    }
    let Some(session) = cx.input.slot.as_ref().and_then(|slot| slot.session_id.clone()).filter(|id| !id.is_empty())
    else {
        return hidden(ROOT);
    };
    let changed = &cx.input.changed;
    let full = cx.input.full;
    let now_instant = Instant::now();
    let mut cached_render = false;
    let mut ttl_only = false;
    let mut keep_agents_cached = true;
    let mut force_compute = false;
    let need_subs;
    {
        let mut state = shared.borrow_mut();
        let switched = state.live.session_id != session;
        if switched {
            state.live.switch(&session);
            state.dirty = true;
            state.last_compute = None;
            state.cached_usage = None;
            state.subs_dirty = true;
            state.children_all_dirty = true;
            state.child_cache.clear();
            state.dirty_children.clear();
        }
        let config_changed = if changed.woken {
            let due = state
                .last_stamp_check
                .map(|at| now_instant.duration_since(at) >= Duration::from_millis(750))
                .unwrap_or(true);
            if due {
                state.last_stamp_check = Some(now_instant);
                reload_external_config_if_changed(&mut state)
            } else {
                false
            }
        } else {
            false
        };
        if config_changed {
            state.dirty = true;
            state.subs_dirty = true;
            state.children_all_dirty = true;
        }
        if changed.all || full {
            state.dirty = true;
            state.subs_dirty = true;
            state.children_all_dirty = true;
        }
        // Streaming deltas update live speed through on_deltas and must not rebuild the panel tree; a completed
        // message edited in place (Fake Context) does refresh turn/token figures.
        let settled_edit = changed.messages.iter().any(|(id, message)| {
            if id != &session {
                return false;
            }
            let mut done = false;
            cx.read.message(&session, message, &mut |found| {
                done = match found {
                    Some(SessionMessageInfo::Assistant(assistant)) => assistant.time.completed.is_some(),
                    Some(_) => true,
                    None => false,
                };
            });
            done
        });
        if changed.list(&session) || changed.session(&session) || settled_edit {
            state.dirty = true;
            // The panel's first view can run before its session/model arrives; show that initial model at once
            // instead of waiting out the update throttle as if it were a streaming refresh.
            if changed.session(&session)
                && state.cached_usage.as_ref().is_some_and(|cached| cached.model_short.is_empty())
            {
                force_compute = true;
            }
        }
        if changed.local {
            // Fold toggles are a local storage change; when the fold set actually changed, cached fold-dependent
            // rows (tools/skills/agents) are stale, so recompute immediately instead of redrawing the cache.
            let folds_now = Folds::from_storage(cx.read.storage_get(folds::STORAGE_KEY).as_ref());
            if folds_now != state.last_folds {
                state.last_folds = folds_now;
                state.dirty = true;
                force_compute = true;
            }
        }
        // Only invalidate descendants when a changed session/message belongs to this family, not for activity in
        // unrelated tabs. `changed.size`/`changed.local` alone redraw from the cached computation.
        let mut family_changed = switched || config_changed || state.sub_agents_root != session;
        if family_changed {
            state.children_all_dirty = true;
        }
        if !changed.locations.is_empty() || (!state.sub_ids.is_empty() && changed.lists.iter().any(|id| id != &session))
        {
            state.children_all_dirty = true;
            family_changed = true;
        }
        for id in changed.sessions.iter() {
            if id != &session && state.sub_ids.contains(id) {
                state.dirty_children.insert(id.clone());
                family_changed = true;
            }
        }
        for (id, _) in changed.messages.iter() {
            if id != &session && state.sub_ids.contains(id) {
                state.dirty_children.insert(id.clone());
                family_changed = true;
            }
        }
        if family_changed {
            state.subs_dirty = true;
        }
        if full {
            force_compute = true;
        }
        need_subs = full || state.subs_dirty || switched || config_changed || state.sub_agents_root != session;
        if need_subs {
            state.dirty = true;
        }
        let throttle = state.config.display.update_throttle_ms.max(0.0) as u64;
        let elapsed =
            state.last_compute.map(|at| now_instant.duration_since(at).as_millis() as u64).unwrap_or(u64::MAX);
        if !full && !state.dirty && !switched && !config_changed {
            if state.ttl_active && elapsed >= 1000 && state.cached_usage.is_some() && !changed.local && !changed.size {
                ttl_only = true;
                state.last_compute = Some(now_instant);
            } else if (changed.size || changed.local) && state.cached_usage.is_some() && !need_subs {
                cached_render = true;
                keep_agents_cached = !changed.size;
            } else {
                let deadline = if state.ttl_active && state.cached_usage.is_some() {
                    state.last_compute.map(|at| at + Duration::from_secs(1))
                } else {
                    None
                };
                if let Some(ticker) = &state.ticker {
                    ticker.schedule(deadline);
                }
                return kept(ROOT);
            }
        }
        if !ttl_only && !cached_render {
            if state.dirty && elapsed < throttle && !changed.all && !full && !switched && !force_compute && throttle > 0
            {
                // Defer heavy recompute; the ticker wakes us when the window passes.
                let deadline = state.last_compute.map(|at| at + Duration::from_millis(throttle));
                if let Some(ticker) = &state.ticker {
                    ticker.schedule(deadline);
                }
                return kept(ROOT);
            }
            state.dirty = false;
            state.last_compute = Some(now_instant);
        }
    }

    if ttl_only || cached_render {
        let (usage, folds, config, cache_ttl) = {
            let mut state = shared.borrow_mut();
            let usage = state.cached_usage.take();
            let folds = Folds::from_storage(cx.read.storage_get(folds::STORAGE_KEY).as_ref());
            let config = state.config();
            let cache_ttl = state.ttl_anchor.as_ref().and_then(|(completed, provider, model)| {
                if !(config.cache_ttl.enabled && folds.panel && config.display.sections.cache) {
                    return None;
                }
                let elapsed = now_ms() - completed;
                let ttl_ms = model::get_ttl(provider, model, &config.cache_ttl);
                Some(CacheTtlState { elapsed_ms: elapsed, ttl_ms, status: model::ttl_status(elapsed, ttl_ms) })
            });
            (usage, folds, config, cache_ttl)
        };
        let Some(usage) = usage else {
            return if full { hidden(ROOT) } else { kept(ROOT) };
        };
        let width = panel_width(cx.input.width);
        let node = view::panel(&view::ViewInput {
            usage: &usage,
            folds: &folds,
            cache_ttl: cache_ttl.as_ref(),
            width,
            session_id: &session,
            ttl_only,
            keep_agents: ttl_only || keep_agents_cached,
        });
        let next = if cache_ttl.is_some() { Some(now_instant + Duration::from_secs(1)) } else { None };
        {
            let mut state = shared.borrow_mut();
            state.cached_usage = Some(usage);
            state.ttl_active = cache_ttl.is_some();
            state.last_folds = folds;
            if let Some(ticker) = &state.ticker {
                ticker.schedule(next);
            }
        }
        let _ = config;
        return node.with_id(ROOT);
    }

    let (config, _external, folds, prior_live) = {
        let state = shared.borrow();
        let folds = Folds::from_storage(cx.read.storage_get(folds::STORAGE_KEY).as_ref());
        (state.config(), state.external_config, folds, state.live.clone())
    };
    let folds_state = folds_map(&folds);
    let panel_open = folds.panel;

    let root_session = cx.read.session(&session);
    let root_info = root_session.as_ref().map(|session| session.info.clone());
    let root_location = root_info.as_ref().map(|info| root_info_location(info));
    {
        let mut state = shared.borrow_mut();
        state.root_session = session.clone();
        state.root_location = root_location.as_ref().map(|location| location.directory.clone());
    }
    let models_arc = cx.read.models(root_location.as_ref());
    let models: &[ModelInfo] = models_arc.as_deref().unwrap_or(&[]);

    // Subagents: reuse the cached summaries unless descendants changed. Root streaming deltas do not invalidate
    // them, which keeps a streaming parent with hundreds of subagents cheap.
    let cached_subs = {
        let state = shared.borrow();
        if !need_subs && state.sub_agents_root == session { Some(state.sub_agents_cache.clone()) } else { None }
    };
    let mut subs_rebuilt = false;
    let sub_agents: Vec<SubAgentSummary> = if let Some(cached) = cached_subs {
        cached
    } else {
        subs_rebuilt = true;
        let (mut old_cache, all_dirty, dirty_children) = {
            let mut state = shared.borrow_mut();
            (
                std::mem::take(&mut state.child_cache),
                state.children_all_dirty,
                std::mem::take(&mut state.dirty_children),
            )
        };
        let mut rows_sessions: Vec<SessionInfo> = Vec::new();
        let mut statuses: HashMap<String, abi::SessionStatus> = HashMap::new();
        let family = cx.read.family(&session);
        let loaded_sessions = cx.read.sessions();
        for member in &family.members {
            if member.id == session {
                continue;
            }
            let found = cx
                .read
                .session(&member.id)
                .or_else(|| loaded_sessions.iter().find(|item| item.info.id.0 == member.id).cloned());
            if let Some(found) = found {
                statuses.insert(member.id.clone(), found.status);
                rows_sessions.push(found.info);
            } else {
                statuses.insert(member.id.clone(), member.status);
            }
        }
        let tree_rows = build_subagent_rows(&rows_sessions, config.display.subagent_max_depth);
        let mut built: Vec<SubAgentSummary> = Vec::with_capacity(tree_rows.len());
        let mut new_cache: HashMap<String, SubAgentSummary> = HashMap::with_capacity(tree_rows.len());
        {
            let state = shared.borrow();
            for row in tree_rows {
                let child = &row.session;
                let id = child.id.0.clone();
                let snapshot = snapshot_from_session(child);
                let running = statuses.get(&id).is_some_and(|status| *status == abi::SessionStatus::Running);
                let agent_id = child.agent.as_ref().map(|agent| agent.0.clone());
                let agent_name = agent_id.as_ref().and_then(|agent| state.agents_name.get(agent).cloned());
                // Reuse the previous transcript-derived metrics unless this child's transcript changed. Session
                // metadata (title, status, cost, tokens, model) is refreshed cheaply from the snapshot.
                if let Some(mut cached) = (!all_dirty).then(|| old_cache.remove(&id)).flatten() {
                    if !dirty_children.contains(&id) {
                        cached.name_prefix = row.name_prefix;
                        cached.detail_prefix = row.detail_prefix;
                        cached.parent_id = child.parent_id.as_ref().map(|parent| parent.0.clone());
                        cached.title = child.title.clone();
                        cached.agent_id = agent_id;
                        cached.agent_name = agent_name;
                        cached.model = snapshot.model;
                        cached.provider_id = snapshot.provider_id;
                        cached.variant = snapshot.variant;
                        cached.running = running;
                        cached.cost = snapshot.cost;
                        cached.input = snapshot.input;
                        cached.output = snapshot.output;
                        cached.reasoning = snapshot.reasoning;
                        cached.cache_read = snapshot.cache_read;
                        cached.cache_write = snapshot.cache_write;
                        new_cache.insert(id, cached.clone());
                        built.push(cached);
                        continue;
                    }
                }
                let mut context_used = 0.0;
                let mut prompt_tokens = 0.0;
                let mut speed = 0.0;
                let mut live_outcome = None;
                cx.read.messages(&child.id.0, &mut |messages| {
                    let active = bound_active_context(messages, Some(child));
                    if let Some(tokens) = active_reported_tokens(active, None) {
                        context_used =
                            tokens.input + tokens.output + tokens.reasoning + tokens.cache.read + tokens.cache.write;
                        prompt_tokens = prompt_token_total(tokens);
                    }
                    let assistants = assistant_messages(active);
                    speed = compute_avg_token_speed(&assistants, None);
                    live_outcome = active.iter().rev().find_map(|message| match message {
                        SessionMessageInfo::Idle(idle) => AgentOutcome::from_session_outcome(&idle.outcome),
                        _ => None,
                    });
                });
                let outcome =
                    live_outcome.or_else(|| child.outcome.as_ref().and_then(AgentOutcome::from_session_outcome));
                let summary = SubAgentSummary {
                    name_prefix: row.name_prefix,
                    detail_prefix: row.detail_prefix,
                    id: id.clone(),
                    parent_id: child.parent_id.as_ref().map(|parent| parent.0.clone()),
                    title: child.title.clone(),
                    agent_id,
                    agent_name,
                    model: snapshot.model,
                    provider_id: snapshot.provider_id,
                    variant: snapshot.variant,
                    outcome,
                    running,
                    cost: snapshot.cost,
                    input: snapshot.input,
                    output: snapshot.output,
                    reasoning: snapshot.reasoning,
                    cache_read: snapshot.cache_read,
                    cache_write: snapshot.cache_write,
                    speed: Some(speed),
                    context_used: Some(context_used),
                    prompt_tokens: Some(prompt_tokens),
                };
                new_cache.insert(id, summary.clone());
                built.push(summary);
            }
        }
        {
            let mut state = shared.borrow_mut();
            state.child_cache = new_cache;
            state.children_all_dirty = false;
        }
        built
    };

    // Root active context, reported fill, main snapshot and all metrics.
    let mut computed: Option<ComputedUsage> = None;
    let mut cache_ttl: Option<CacheTtlState> = None;
    let mut ttl_anchor: Option<(f64, String, String)> = None;
    let mut context_len = 0usize;
    let live = prior_live;
    let root_agent = root_info.as_ref().and_then(|info| info.agent.as_ref()).map(|agent| agent.0.clone());
    let root_system_prompt =
        root_agent.as_ref().and_then(|agent| shared.borrow().agents_system.get(agent).cloned()).unwrap_or_default();
    cx.read.messages(&session, &mut |messages| {
        let merged;
        let source: &[SessionMessageInfo] = if live.observed_skills.is_empty() {
            messages
        } else {
            let cached: HashSet<(String, i64)> = messages
                .iter()
                .filter_map(|message| match message {
                    SessionMessageInfo::Skill(skill) => Some((skill.skill.0.clone(), skill.time.created as i64)),
                    _ => None,
                })
                .collect();
            let mut combined: Vec<SessionMessageInfo> = Vec::with_capacity(messages.len() + live.observed_skills.len());
            combined.extend_from_slice(messages);
            combined.extend(
                live.observed_skills
                    .values()
                    .filter(|message| match message {
                        SessionMessageInfo::Skill(skill) => {
                            !cached.contains(&(skill.skill.0.clone(), skill.time.created as i64))
                        }
                        _ => false,
                    })
                    .cloned(),
            );
            combined.sort_by(|a, b| {
                model::message_created(a).partial_cmp(&model::message_created(b)).unwrap_or(std::cmp::Ordering::Equal)
            });
            merged = combined;
            &merged
        };
        let active = bound_active_context(source, root_info.as_ref());
        context_len = active.len();
        let live_tokens = None;
        let context_used = context_used_tokens(active, live_tokens);
        let prompt_tokens = model::prompt_used_tokens(active, live_tokens);

        let cached = root_info.as_ref().map(snapshot_from_session);
        let has_reported = cached.as_ref().is_some_and(has_reported_usage);
        let mut main = if !has_reported
            && !live.steps.retired
            && live.steps.baseline.as_ref().is_some()
            && live.steps.baseline.as_ref() == root_info.as_ref()
        {
            live.steps.snapshot.clone()
        } else {
            cached.clone().unwrap_or_else(empty_session_snapshot)
        };
        if let Some(model) = &live.selected_model {
            main.model = model.id.clone();
            main.provider_id = model.provider_id.0.clone();
            main.variant = model.variant.clone();
        } else if let Some(cached) = &cached {
            if main.model.is_empty() {
                main.model = cached.model.clone();
            }
            if main.provider_id.is_empty() {
                main.provider_id = cached.provider_id.clone();
            }
            if main.variant.is_none() {
                main.variant = cached.variant.clone();
            }
        }
        let retry_count = model::retry_count_from_messages(active, live.retry);
        let input = UsageInput {
            turns: model::session_turns(messages, root_info.as_ref()),
            context: active,
            context_used,
            prompt_tokens,
            main: &main,
            sub_agents: &sub_agents,
            models,
            first_output_time: &live.first_output_time,
            ttft_ms: &live.ttft_ms,
            system_prompt_text: &root_system_prompt,
            config: &config,
            panel_open,
            sections: &config.display.sections,
            folds: &folds_state,
            streaming_now: &live.streaming,
            retry_count,
            agent_popup_style: config.display.agent_popup_style,
        };
        let usage = compute_usage(&input);
        if config.cache_ttl.enabled && panel_open && config.display.sections.cache {
            ttl_anchor = model::find_last_cache_activity_message(active).and_then(|message| {
                message
                    .time
                    .completed
                    .map(|completed| (completed, message.model.provider_id.0.clone(), message.model.id.clone()))
            });
            if usage.has_data || !active.is_empty() || usage.streaming_now.phase != StreamingPhase::Idle {
                cache_ttl = ttl_anchor.as_ref().and_then(|(completed, provider, model)| {
                    let elapsed = now_ms() - completed;
                    let ttl_ms = model::get_ttl(provider, model, &config.cache_ttl);
                    Some(CacheTtlState { elapsed_ms: elapsed, ttl_ms, status: model::ttl_status(elapsed, ttl_ms) })
                });
            }
        }
        computed = Some(usage);
    });
    let Some(usage) = computed else { return hidden(ROOT) };

    {
        let mut state = shared.borrow_mut();
        state.ttl_active =
            cache_ttl.is_some() && config.cache_ttl.enabled && panel_open && config.display.sections.cache;
        state.ttl_anchor = ttl_anchor;
        state.last_folds = folds;
        if subs_rebuilt {
            state.sub_agents_cache = sub_agents.clone();
            state.sub_agents_root = session.clone();
            state.sub_ids = sub_agents.iter().map(|sub| sub.id.clone()).collect();
            state.subs_dirty = false;
            state.subs = sub_agents.iter().map(|sub| (sub.id.clone(), sub.clone())).collect();
        }
        let next = if state.ttl_active { state.last_compute.map(|at| at + Duration::from_secs(1)) } else { None };
        if let Some(ticker) = &state.ticker {
            ticker.schedule(next);
        }
        let _ = context_len;
    }

    let width = panel_width(cx.input.width);
    let node = view::panel(&view::ViewInput {
        usage: &usage,
        folds: &folds,
        cache_ttl: cache_ttl.as_ref(),
        width,
        session_id: &session,
        ttl_only: false,
        keep_agents: !subs_rebuilt,
    });
    shared.borrow_mut().cached_usage = Some(usage);
    node.with_id(ROOT)
}

/// The sidebar panel's width. A slot surface laid out by its parent can report the whole terminal before its first
/// layout, which puts the Model summary far outside the narrow sidebar; the sidebar never exceeds its configured
/// maximum, so a wider value is the pre-layout fallback and uses the standard sidebar panel width instead.
fn panel_width(input: u16) -> u16 {
    if input == 0 || input > 72 {
        model::DEFAULT_PANEL_WIDTH as u16
    } else {
        input
    }
}

fn root_info_location(info: &SessionInfo) -> abi::LocationRef {
    abi::LocationRef { directory: info.location.directory.0.clone(), workspace: None }
}

fn render_tooltip(cx: &mut View<'_>, shared: &Rc<RefCell<Shared>>) -> Node {
    let state = shared.borrow();
    let OverlayState::Tooltip { kind, title, agent, session_id, model, provider_id, variant, width, .. } =
        &state.overlay
    else {
        return hidden(TOOLTIP);
    };
    let node = view::tooltip(&view::TooltipInput {
        kind: kind.clone(),
        title,
        agent,
        session_id,
        model,
        provider_id,
        variant: variant.as_deref(),
        popup_style: state.config.display.agent_popup_style,
        width: (*width).max(10),
    });
    let _ = &cx.input.width;
    node.with_id(TOOLTIP)
}

fn render_menu(cx: &mut View<'_>, shared: &Rc<RefCell<Shared>>) -> Node {
    let state = shared.borrow();
    if !matches!(state.overlay, OverlayState::Menu { .. }) {
        return hidden(MENU);
    }
    let width = if cx.input.width > 0 { cx.input.width } else { MENU_WIDTH };
    view::menu(state.config.display.agent_popup_style, width).with_id(MENU)
}
