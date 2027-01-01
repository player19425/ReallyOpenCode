//! Desktop notifications and sounds obey separate focus rules and settings.
//!
//! Settings live in two places, with `reallyopencode.notifications` (the editor's panel) taking precedence and
//! OpenCode's `attention.notifications` / `attention.sound` / `attention.volume` kept as the compatible fallback.

use std::cell::{Cell, RefCell};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use opencode_local::cli_config::{AttentionSoundName, Info};
use opencode_tui_ui::toast::ToastOptions;
use regex::Regex;

use super::focus::{self, Focus, Skip, When};
use crate::app::Tui;
use crate::features::ro_settings::NotificationsSettings;

const DEFAULT_TITLE: &str = "OpenCode";
const TITLE_LIMIT: usize = 80;
const MESSAGE_LIMIT: usize = 240;
/// Two emitters can report the same completion (the tab status watcher and the built-in notifications plugin);
/// the second identical event within this window is dropped.
const DEDUP_WINDOW: Duration = Duration::from_millis(2000);

#[derive(Default)]
pub struct Attention {
    pub(super) focus: Cell<Focus>,
    pub(super) program: RefCell<super::program_status::Sent>,
    pub sound: super::sound::Player,
    /// Last delivered notification: its dedup key and when it went out.
    dedup: RefCell<Option<(Instant, String)>>,
}

impl Attention {
    pub fn focus(&self) -> Focus {
        self.focus.get()
    }

    fn seen(&self, key: &str, now: Instant) -> bool {
        self.dedup.borrow().as_ref().is_some_and(|(at, previous)| {
            previous == key && now.saturating_duration_since(*at) < DEDUP_WINDOW
        })
    }

    fn remember(&self, key: &str, now: Instant) {
        *self.dedup.borrow_mut() = Some((now, key.to_owned()));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    Toast,
    System,
    Both,
}

impl Mode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "toast" => Some(Self::Toast),
            "system" => Some(Self::System),
            "both" => Some(Self::Both),
            _ => None,
        }
    }

    fn toast(self) -> bool {
        matches!(self, Self::Toast | Self::Both)
    }

    fn system(self) -> bool {
        matches!(self, Self::System | Self::Both)
    }
}

/// The kind of attention event, used for per-event toggles and dedup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventKind {
    /// A chat turn finished.
    ChatDone,
    /// A question, permission request or form is waiting.
    Permission,
    /// A turn failed.
    Error,
    /// Background work or a subagent finished.
    Background,
}

impl EventKind {
    pub fn key(self) -> &'static str {
        match self {
            Self::ChatDone => "chat_done",
            Self::Permission => "permission",
            Self::Error => "error",
            Self::Background => "background",
        }
    }
}

/// Extra context of a request: which session it belongs to (for a clickable toast) and what kind of event it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventContext {
    pub session: Option<String>,
    pub kind: Option<EventKind>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub title: Option<String>,
    pub message: String,
    pub notification: Option<When>,
    pub sound: Option<Sound>,
}

impl Request {
    pub fn new(message: impl Into<String>) -> Self {
        Self { title: None, message: message.into(), notification: None, sound: None }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Sound {
    pub name: AttentionSoundName,
    pub when: When,
    pub volume: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub ok: bool,
    /// A system/desktop notification was sent (through the OS or the terminal's OSC fallback).
    pub notification: bool,
    /// An in-app toast was shown.
    pub toast: bool,
    pub sound: bool,
    pub skipped: Option<Skip>,
}

pub fn install(tui: &Tui) {
    focus::install(tui);
}

thread_local! {
    /// Context attached to the next `Host::attention` call. The built-in notifications plugin runs in-process on
    /// the UI thread, so it hands the session and event kind across without changing the plugin ABI.
    static PENDING: RefCell<Option<EventContext>> = const { RefCell::new(None) };
}

/// Runs `run` with `context` visible to [`take_context`]. Restores any outer context afterwards.
pub(crate) fn with_context<T>(context: EventContext, run: impl FnOnce() -> T) -> T {
    let previous = PENDING.with(|slot| slot.replace(Some(context)));
    let result = run();
    PENDING.with(|slot| *slot.borrow_mut() = previous);
    result
}

/// Takes the context set by [`with_context`] for the current attention request.
pub(crate) fn take_context() -> EventContext {
    PENDING.with(|slot| slot.borrow_mut().take()).unwrap_or_default()
}

/// Sends `request` respecting the user's notification mode, event toggles, focus rule and dedup.
pub fn notify(tui: &Tui, request: &Request) -> Outcome {
    notify_context(tui, request, &EventContext::default())
}

/// [`notify`] with a session (for the toast's click action) and an event kind (for per-event toggles/dedup).
pub fn notify_context(tui: &Tui, request: &Request, context: &EventContext) -> Outcome {
    notify_inner(tui, request, context, false, tui.attention.focus())
}

fn notify_inner(tui: &Tui, request: &Request, context: &EventContext, force: bool, focus: Focus) -> Outcome {
    let info = tui.settings.info();
    let settings = tui.ro.settings().notifications;
    let plan = plan(&info, &settings, focus, tui.app.is_quitting(), request, context);
    if let Some(skip) = plan.skip {
        return skipped(skip);
    }
    let key = dedup_key(request, context);
    if !force && tui.attention.seen(&key, Instant::now()) {
        return skipped(Skip::Duplicate);
    }
    let outcome = execute(
        &plan,
        |title, message| show_toast(tui, context, title, message),
        |title, message| {
            // In a headless harness never launch a desktop process; the terminal's own notification is a no-op too.
            let native = !tui.app.is_headless() && super::system::send(title, message);
            native || tui.app.notify(message, Some(title))
        },
        |name, volume| {
            let overrides =
                info.attention.as_ref().and_then(|attention| attention.sounds.clone()).unwrap_or_default();
            tui.attention.sound.play(tui.app.session().context(), name, &overrides, volume)
        },
    );
    if outcome.ok {
        tui.attention.remember(&key, Instant::now());
    }
    outcome
}

/// Sends a test through the configured mode and sound, ignoring focus, event toggles and dedup.
pub fn test(tui: &Tui) -> Outcome {
    let request = Request {
        title: Some(DEFAULT_TITLE.to_owned()),
        message: "Test notification".to_owned(),
        notification: Some(When::Always),
        sound: Some(Sound { name: AttentionSoundName::Done, when: When::Always, volume: None }),
    };
    let context = EventContext { session: None, kind: None };
    // Treat the terminal as unfocused so both "blurred" and "always" rules deliver the test.
    let outcome = notify_inner(tui, &request, &context, true, Focus::Blurred);
    if !outcome.ok {
        tui.toasts.show(
            ToastOptions::new(
                crate::prelude::Variant::Info,
                "Notifications are off: choose a mode (toast/system/both) or enable sound.",
            )
            .title("Test notification")
            .duration(Duration::from_millis(5000)),
        );
    }
    outcome
}

fn show_toast(tui: &Tui, context: &EventContext, title: &str, message: &str) -> bool {
    let variant = match context.kind {
        Some(EventKind::Error) => crate::prelude::Variant::Error,
        Some(EventKind::Permission) => crate::prelude::Variant::Warning,
        _ => crate::prelude::Variant::Info,
    };
    let mut options = ToastOptions::new(variant, message.to_owned())
        .title(title.to_owned())
        .duration(Duration::from_millis(6000));
    if let Some(session) = context.session.clone() {
        let route = crate::routes::Route::Session { id: crate::prelude::SessionID(session) };
        options = options.action("Open", crate::prelude::bind!(tui, |tui| {
            tui.dialogs.clear();
            tui.navigate(route.clone());
        }));
    }
    tui.toasts.show(options);
    true
}

fn dedup_key(request: &Request, context: &EventContext) -> String {
    match (&context.session, context.kind) {
        (Some(session), Some(kind)) => format!("{session}|{}", kind.key()),
        (None, Some(kind)) => {
            format!("{}|{}|{}", kind.key(), request.title.as_deref().unwrap_or(""), request.message)
        }
        _ => format!("{}|{}", request.title.as_deref().unwrap_or(""), request.message),
    }
}

/// What a request would deliver, before any side effect.
struct Plan {
    skip: Option<Skip>,
    title: String,
    message: String,
    toast: bool,
    system: bool,
    sound: Option<(AttentionSoundName, f32)>,
}

fn plan(
    info: &Info,
    settings: &NotificationsSettings,
    focus: Focus,
    destroyed: bool,
    request: &Request,
    context: &EventContext,
) -> Plan {
    let mode = Mode::parse(settings.mode(info)).unwrap_or(Mode::Off);
    let sounds = settings.sound_enabled(info);
    let empty = |skip| Plan {
        skip: Some(skip),
        title: String::new(),
        message: String::new(),
        toast: false,
        system: false,
        sound: None,
    };
    if mode == Mode::Off && !sounds {
        return empty(Skip::AttentionDisabled);
    }
    if destroyed {
        return empty(Skip::RendererDestroyed);
    }
    if let Some(kind) = context.kind
        && !settings.event_enabled(kind.key())
    {
        return empty(Skip::EventDisabled);
    }
    let message = normalize_text(Some(&request.message), "", MESSAGE_LIMIT);
    if message.is_empty() {
        return empty(Skip::EmptyMessage);
    }
    let title = normalize_text(request.title.as_deref(), DEFAULT_TITLE, TITLE_LIMIT);

    // Explicitly configured `reallyopencode.notifications.mode` applies to every enabled event their default
    // focus rule; legacy `attention.notifications` keeps the requesting plugin's own rule (subagents sound-only).
    let explicit = settings.mode.as_deref().is_some_and(|value| Mode::parse(value).is_some());
    let when = match settings.when() {
        Some("always") => Some(When::Always),
        Some("blurred") => Some(When::Blurred),
        _ => {
            if explicit {
                Some(request.notification.unwrap_or(When::Blurred))
            } else {
                request.notification
            }
        }
    };
    let wants_notify = mode != Mode::Off && when.is_some();
    let notification_skip = if wants_notify { when.and_then(|when| focus::skip(when, focus)) } else { None };
    let notify_allowed = wants_notify && notification_skip.is_none();
    let toast = notify_allowed && mode.toast();
    let system = notify_allowed && mode.system();

    let requested_sound = request.sound.as_ref().filter(|_| sounds);
    let sound_when = match settings.when() {
        Some("always") => Some(When::Always),
        Some("blurred") => Some(When::Blurred),
        _ => requested_sound.map(|sound| sound.when),
    };
    let sound_skip = requested_sound.and_then(|_| sound_when.and_then(|when| focus::skip(when, focus)));
    let volume = settings.volume(info);
    let sound = requested_sound.filter(|_| sound_skip.is_none()).map(|sound| {
        (sound.name, super::sound::clamp_volume(sound.volume.unwrap_or(volume)))
    });

    if !toast && !system && sound.is_none() {
        let skip = if wants_notify && notification_skip.is_some() {
            notification_skip
        } else if requested_sound.is_some() && sound_skip.is_some() {
            sound_skip
        } else {
            None
        };
        return Plan { skip, title, message, toast: false, system: false, sound: None };
    }
    Plan { skip: None, title, message, toast, system, sound }
}

fn execute(
    plan: &Plan,
    show_toast: impl FnOnce(&str, &str) -> bool,
    trigger_system: impl FnOnce(&str, &str) -> bool,
    play: impl FnOnce(AttentionSoundName, f32) -> bool,
) -> Outcome {
    if let Some(skip) = plan.skip {
        return skipped(skip);
    }
    let toast = plan.toast && show_toast(&plan.title, &plan.message);
    let system = plan.system && trigger_system(&plan.title, &plan.message);
    let sound = plan.sound.is_some_and(|(name, volume)| play(name, volume));
    Outcome { ok: toast || system || sound, notification: system, toast, sound, skipped: None }
}

fn skipped(reason: Skip) -> Outcome {
    Outcome { skipped: Some(reason), ..Outcome::default() }
}

/// `normalizeText`: escape sequences and control characters removed, line breaks as one space, trimmed, at most
/// `limit` characters, else `fallback`.
fn normalize_text(input: Option<&str>, fallback: &str, limit: usize) -> String {
    static ANSI: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"\x1b\][^\x07\x1b\x{9c}]*(?:\x07|\x1b\\|\x{9c})",
            r"|[\x1b\x{9b}][\[\]()#;?]*(?:\d{1,4}(?:[;:]\d{0,4})*)?[\dA-PR-TZcf-nq-uy=><~]",
        ))
        .unwrap()
    });
    static BREAKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]*[\r\n]+[ \t]*").unwrap());
    static CONTROLS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\x00-\x09\x0b\x0c\x0e-\x1f\x7f-\x{9f}]").unwrap());
    let text = ANSI.replace_all(input.unwrap_or_default(), "");
    let text = BREAKS.replace_all(&text, " ");
    let text = CONTROLS.replace_all(&text, "");
    let text = text.trim();
    let text = if text.is_empty() { fallback } else { text };
    text.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(notifications: bool, sound: bool) -> Info {
        Info {
            attention: Some(opencode_local::cli_config::Attention {
                notifications: Some(notifications),
                sound: Some(sound),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn modern(mode: &str, when: &str, sound: bool) -> NotificationsSettings {
        NotificationsSettings {
            mode: Some(mode.to_owned()),
            when: Some(when.to_owned()),
            sound: Some(sound),
            ..Default::default()
        }
    }

    fn request(notification: Option<When>, sound: Option<When>) -> Request {
        Request {
            title: Some("Demo session".to_owned()),
            message: "Session done".to_owned(),
            notification,
            sound: sound.map(|when| Sound { name: AttentionSoundName::Done, when, volume: None }),
        }
    }

    fn run(info: &Info, settings: &NotificationsSettings, focus: Focus, request: &Request) -> (Outcome, bool, bool) {
        let plan = plan(info, settings, focus, false, request, &EventContext::default());
        let (mut toast, mut system) = (false, false);
        let outcome = execute(
            &plan,
            |_, _| {
                toast = true;
                true
            },
            |_, _| {
                system = true;
                true
            },
            |_, _| true,
        );
        (outcome, toast, system)
    }

    #[test]
    fn legacy_attention_notifications_and_sound_keep_working() {
        let legacy = NotificationsSettings::default();
        let on = info(true, true);
        assert_eq!(
            run(&on, &legacy, Focus::Focused, &request(None, None)).0,
            Outcome::default(),
            "notification: false and sound: false send nothing and skip nothing"
        );
        assert_eq!(
            run(&on, &legacy, Focus::Blurred, &request(None, Some(When::Focused))).0,
            skipped(Skip::Blurred),
            "the sound's rule reports when no notification was asked for"
        );
        let (outcome, toast, system) = run(&on, &legacy, Focus::Focused, &request(Some(When::Focused), None));
        assert!(outcome.notification && toast && system, "legacy notifications true delivers both when allowed");
        assert!(run(&on, &legacy, Focus::Unknown, &request(Some(When::Always), None)).0.notification);
        let mut empty = request(Some(When::Always), None);
        empty.message = " \x1b[31m\n ".to_owned();
        assert_eq!(run(&on, &legacy, Focus::Focused, &empty).0, skipped(Skip::EmptyMessage));
        let plan = plan(&on, &legacy, Focus::Blurred, true, &request(Some(When::Always), None), &EventContext::default());
        assert_eq!(plan.skip, Some(Skip::RendererDestroyed));
        let off = info(false, false);
        assert_eq!(
            run(&off, &legacy, Focus::Blurred, &request(Some(When::Blurred), None)).0,
            skipped(Skip::AttentionDisabled)
        );
    }

    #[test]
    fn explicit_modes_choose_toast_system_both_or_off() {
        let off = info(false, false);
        let req = request(Some(When::Always), None);
        for (mode, want_toast, want_system) in
            [("off", false, false), ("toast", true, false), ("system", false, true), ("both", true, true)]
        {
            let settings = modern(mode, "always", false);
            let (outcome, toast, system) = run(&off, &settings, Focus::Focused, &req);
            assert_eq!((toast, system), (want_toast, want_system), "mode {mode}");
            assert_eq!(outcome.toast, want_toast, "mode {mode}");
            assert_eq!(outcome.notification, want_system, "mode {mode}");
        }
        // An explicit mode notifies for subagent/background requests too (legacy leaves notify None).
        let mut background = request(None, None);
        background.message = "Subagent done".to_owned();
        let settings = modern("toast", "blurred", false);
        assert!(!run(&off, &settings, Focus::Focused, &background).0.toast);
        assert!(run(&off, &settings, Focus::Blurred, &background).0.toast);
    }

    #[test]
    fn focus_rule_is_blurred_or_always() {
        let off = info(false, false);
        let req = request(Some(When::Always), None);
        let blurred = modern("toast", "blurred", false);
        assert_eq!(run(&off, &blurred, Focus::Focused, &req).0, skipped(Skip::Focused));
        assert!(run(&off, &blurred, Focus::Blurred, &req).0.toast);
        let always = modern("toast", "always", false);
        assert!(run(&off, &always, Focus::Focused, &req).0.toast);
        assert!(run(&off, &always, Focus::Unknown, &req).0.toast);
    }

    #[test]
    fn event_toggles_disable_only_their_event() {
        let off = info(false, false);
        let mut settings = modern("toast", "always", false);
        settings.events.chat_done = Some(false);
        let context = EventContext { session: Some("ses_1".into()), kind: Some(EventKind::ChatDone) };
        let req = request(Some(When::Always), None);
        let planned = plan(&off, &settings, Focus::Focused, false, &req, &context);
        assert_eq!(planned.skip, Some(Skip::EventDisabled));
        let allowed = EventContext { kind: Some(EventKind::Error), ..context.clone() };
        assert_ne!(plan(&off, &settings, Focus::Focused, false, &req, &allowed).skip, Some(Skip::EventDisabled));
        settings.events.background = Some(false);
        let done = EventContext { session: Some("ses_1".into()), kind: Some(EventKind::Background) };
        assert_eq!(plan(&off, &settings, Focus::Focused, false, &req, &done).skip, Some(Skip::EventDisabled));
        settings.events.permission = Some(false);
        let permission = EventContext { session: Some("ses_1".into()), kind: Some(EventKind::Permission) };
        assert_eq!(plan(&off, &settings, Focus::Focused, false, &req, &permission).skip, Some(Skip::EventDisabled));
    }

    #[test]
    fn sounded_and_modern_sounds_follow_volume() {
        let on = info(false, true);
        let sound = |name, when, volume| Request {
            sound: Some(Sound { name, when, volume }),
            ..request(Some(When::Blurred), None)
        };
        let legacy = NotificationsSettings::default();
        let play = |request: &Request, focus: Focus| {
            let planned = plan(&on, &legacy, focus, false, request, &EventContext::default());
            planned.sound
        };
        let table = [
            (sound(AttentionSoundName::Permission, When::Always, None), Some((AttentionSoundName::Permission, 0.4))),
            (sound(AttentionSoundName::Error, When::Always, Some(0.9)), Some((AttentionSoundName::Error, 0.9))),
            (sound(AttentionSoundName::Question, When::Always, Some(7.0)), Some((AttentionSoundName::Question, 1.0))),
            (sound(AttentionSoundName::Default, When::Always, Some(-1.0)), Some((AttentionSoundName::Default, 0.0))),
            (sound(AttentionSoundName::SubagentDone, When::Blurred, None), None),
        ];
        for (request, played) in table {
            assert_eq!(play(&request, Focus::Focused), played, "{:?}", request.sound);
        }
        let blurred = plan(
            &on,
            &legacy,
            Focus::Focused,
            false,
            &sound(AttentionSoundName::Done, When::Blurred, None),
            &EventContext::default(),
        );
        assert_eq!(blurred.skip, Some(Skip::Focused), "the sound's rule held it back");
        let mut volume = info(false, true);
        volume.attention.as_mut().unwrap().volume = Some(opencode_local::cli_config::Bounded(0.7));
        let planned = plan(
            &volume,
            &legacy,
            Focus::Focused,
            false,
            &sound(AttentionSoundName::Done, When::Always, None),
            &EventContext::default(),
        );
        assert_eq!(planned.sound, Some((AttentionSoundName::Done, 0.7)), "attention.volume");
        let settings = modern("off", "always", true);
        let request = sound(AttentionSoundName::Done, When::Always, None);
        let planned = plan(&info(false, false), &settings, Focus::Focused, false, &request, &EventContext::default());
        assert_eq!(planned.sound, Some((AttentionSoundName::Done, 0.4)), "reallyopencode sound with mode off");
    }

    #[test]
    fn duplicate_deliveries_are_suppressed_for_the_window() {
        let attention = Attention::default();
        let start = Instant::now();
        assert!(!attention.seen("ses_1|chat_done", start));
        attention.remember("ses_1|chat_done", start);
        assert!(attention.seen("ses_1|chat_done", start + Duration::from_millis(500)));
        assert!(!attention.seen("ses_1|error", start + Duration::from_millis(500)));
        assert!(!attention.seen("ses_1|chat_done", start + DEDUP_WINDOW + Duration::from_millis(1)));

        let same_message = request(Some(When::Always), None);
        let context = EventContext { session: Some("ses_1".into()), kind: Some(EventKind::ChatDone) };
        assert_eq!(dedup_key(&same_message, &context), "ses_1|chat_done");
        let no_context = EventContext::default();
        assert_eq!(dedup_key(&same_message, &no_context), "Demo session|Session done");
    }

    #[test]
    fn text_is_one_clean_line_within_the_limit() {
        let table = [
            ("\x1b[1mBold\x1b[0m text", "", 240, "Bold text"),
            ("one  \r\n\t two\nthree", "", 240, "one two three"),
            ("bell\x07 and\x7f\u{85} c1", "", 240, "bell and c1"),
            ("\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\", "", 240, "link"),
            ("   ", "OpenCode", 80, "OpenCode"),
            ("ééééé", "", 3, "ééé"),
        ];
        for (input, fallback, limit, expected) in table {
            assert_eq!(normalize_text(Some(input), fallback, limit), expected, "{input:?}");
        }
        assert_eq!(normalize_text(None, "OpenCode", 80), "OpenCode");
    }
}
