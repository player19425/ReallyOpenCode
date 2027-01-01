//! Prompt footer for session activity, hints, and status.

use opencode_plugin::abi::interact::{Event, Handled};
use opencode_plugin::abi::v2::{MountId, Node, Place, Surface, SurfaceInput};
use opencode_plugin::abi::{self, Click, Layout, Placement, PromptInput, SlotInput, Span, Wrap};
use opencode_plugin::slot;
use opencode_tui_ui::locale::string_width;

use super::goal::{self, Goal, Goals};
use super::sidebar_context::{self, Last, Snapshot, money};
use super::{hidden, kept};

use crate::prelude::*;
use crate::subagents::Busy;

/// The footer's plugin ID; the host answers it reads it answers no other plugin.
pub(crate) const ID: &str = "opencode.prompt.footer";

pub fn plugin() -> abi::Plugin {
    abi::Plugin { id: ID, setup }
}

const ROOT: &str = "footer";

/// What the host answers with the surface a subagent's strip draws on, where the footer mounts on a child.
pub(crate) const STRIP_SURFACE: &str = "session.child_strip_surface";
/// What the host answers with whether Quiet's live line counts the background work above the prompt.
pub(crate) const QUIET: &str = "session.quiet";
/// What the host answers, `session.away.<id>`, with whether the reader scrolled the session's transcript up from Quiet's
/// live line, so the footer shows the pill in its place.
pub(crate) const AWAY: &str = "session.away.";
/// What the host answers, `session.quiet_status.<id>`, with Quiet's settled action label when running with no
/// background work, so the footer reserves width for the host-rendered pill while scrolled away.
pub(crate) const STATUS: &str = "session.quiet_status.";

fn setup(setup: &mut abi::Setup) -> Result<(), String> {
    let goals = Rc::new(Goals::default());
    goals.register(setup);
    let shown = goals.clone();
    // Each mount keeps its own footer: a child's strip and a root's prompt can show at once, and neither may take the
    // other's state.
    let mounts: Mounts = Rc::default();
    let ended = mounts.clone();
    let surface = Surface::new("footer", Place::Slot(Placement::append(slot::PROMPT_FOOTER)), move |cx| {
        let (read, surface) = (cx.read, cx.input);
        let mut mounts = mounts.borrow_mut();
        let footer = mounts.entry(cx.mount.clone()).or_default();
        let full = cx.input.full;
        footer.render(read, surface, full, &shown)
    })
    .mounts()
    .on(move |host, event| {
        if let Event::Mount { mount, mounted, slot } = event {
            if !mounted {
                ended.borrow_mut().remove(mount);
            }
            if let Some(SlotInput { session_id: Some(session), .. }) = slot {
                goals.mounted(host, session, *mounted);
            }
        }
        Handled::Pass
    });
    setup.surface(surface);
    Ok(())
}

/// Each mount's footer.
type Mounts = Rc<RefCell<HashMap<MountId, Footer>>>;

/// What the footer last read and showed. One footer renders at a time: a prompt mounts it again when its input
/// changes, and drops the last one right after.
#[derive(Default)]
struct Footer {
    input: Option<SlotInput>,
    last: Option<Last>,
    printed: sidebar_context::Model,
    width: u16,
    hints: bool,
    quiet: bool,
    /// The session is a subagent's, once its info is read.
    child: Option<bool>,
    /// What the host answers whether the reader scrolled Quiet's line away under, `session.away.<id>`.
    away: String,
    /// What the host answers Quiet's settled running label under, `session.quiet_status.<id>`.
    status_key: String,
    /// Shortcut labels cached across changes that do not alter the keymap.
    keys: Option<Keys>,
    shown: Option<Model>,
}

/// What the footer shows; it renders again only when this changes.
#[derive(Clone, Debug, PartialEq)]
struct Model {
    prompt: PromptInput,
    width: u16,
    scripts: usize,
    images: usize,
    videos: usize,
    subagents: usize,
    shells: usize,
    goal: Option<Rc<Goal>>,
    usage: sidebar_context::Model,
    keys: Keys,
    /// `prompt.hints`: whether the agent and command shortcuts show.
    hints: bool,
    /// Quiet's own prompt: reserve the pill's width while the host renders it with Living 3×3.
    quiet: bool,
    /// Quiet's live line counts the background work above the prompt, so the footer leaves out its pill.
    hidden: bool,
    /// Quiet's settled running label when scrolled away with no background work (width reservation only).
    status_label: Option<String>,
    /// The session pane owns the input; the hints read as disabled while a right pane has it.
    interactive: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Keys {
    agents: Option<String>,
    commands: Option<String>,
}

impl Footer {
    fn render(&mut self, read: &dyn abi::Read, surface: &SurfaceInput, full: bool, goals: &Goals) -> Node {
        const NONE: SlotInput = SlotInput { session_id: None, prompt: None, width: 0, height: 0 };
        let (input, changed) = (surface.slot.as_ref().unwrap_or(&NONE), &surface.changed);
        let same = |last: &SlotInput| last.session_id == input.session_id && last.prompt == input.prompt;
        let fresh = changed.all || !self.input.as_ref().is_some_and(same);
        if fresh {
            let input = SlotInput { width: 0, height: 0, ..input.clone() };
            *self = Footer { input: Some(input), width: read.info().size.0, ..Footer::default() };
        } else if changed.size {
            self.width = read.info().size.0;
        }
        if fresh || changed.local {
            self.hints = read.setting("prompt.hints").and_then(|value| value.as_bool()) != Some(false);
            self.quiet = read.setting(QUIET) == Some(serde_json::Value::Bool(true));
            self.keys =
                Some(Keys { agents: read.shortcut("agent.cycle"), commands: read.shortcut("command.palette.show") });
        } else if self.keys.is_none() {
            self.keys =
                Some(Keys { agents: read.shortcut("agent.cycle"), commands: read.shortcut("command.palette.show") });
        }
        // A session's parent never changes, so its info is read once it is there.
        if self.child.is_none() {
            let session = input.session_id.as_deref().and_then(|session| read.session(session));
            self.child = session.map(|session| session.info.parent_id.is_some());
        }
        let child = self.child.unwrap_or(false);
        // In Quiet (Low verbosity), root prompts and child strips host the pill natively so it can fade and hand off
        // with Quiet's live line; Medium and High have no live line and keep the inline pill below.
        let quiet = self.quiet;
        if let Some(session) = &input.session_id {
            let last = self.last.get_or_insert_with(|| Last::new(session));
            self.printed = last.update(read, changed, fresh);
        }
        let last = self.last.as_ref();
        let hidden = if quiet && let Some(session) = input.session_id.as_deref() {
            if self.away.is_empty() {
                self.away = format!("{AWAY}{session}");
            }
            read.setting(&self.away) != Some(serde_json::Value::Bool(true))
        } else {
            false
        };
        let model = Model {
            prompt: input.prompt.unwrap_or(PromptInput { shell: false, show_details: true }),
            width: self.width,
            scripts: last.map_or(0, |last| last.scripts),
            images: last.map_or(0, |last| last.images),
            videos: last.map_or(0, |last| last.videos),
            subagents: last.map_or(0, |last| last.running),
            shells: last.map_or(0, |last| last.shells),
            goal: input.session_id.as_deref().and_then(|session| goals.goal(session)),
            usage: self.printed,
            keys: self.keys.clone().unwrap_or_default(),
            // A read-only child's strip keeps only its numbers; its keys sit beside them.
            hints: self.hints && !child,
            quiet,
            // In Quiet the pill shows only while scrolled away (on both root prompts and child strips).
            hidden,
            status_label: if quiet
                && !hidden
                && last.is_none_or(|last| last.running + last.scripts + last.images + last.videos + last.shells == 0)
                && let Some(session) = input.session_id.as_deref()
            {
                if self.status_key.is_empty() {
                    self.status_key = format!("{STATUS}{session}");
                }
                read.setting(&self.status_key).and_then(|value| value.as_str().map(str::to_owned))
            } else {
                None
            },
            interactive: read.interactive(),
        };
        if !full && !fresh && self.shown.as_ref() == Some(&model) {
            return kept(ROOT);
        }
        let node = view(&model, input.session_id.as_deref().unwrap_or_default());
        self.shown = Some(model);
        node.with_id(ROOT)
    }
}

fn view(model: &Model, session: &str) -> Node {
    let text = |spans: Vec<Span>| Node::text(spans).wrap(Wrap::None).layout(Layout::default().shrink(false));
    let root =
        |shrink: bool, children| Node::row(children).gap(2).layout(Layout::default().shrink(shrink).min_width(0));
    if model.prompt.shell {
        let label = if model.width < 44 { "shell" } else { "exit shell mode" };
        let hint = Node::text([Span::new("esc ").fg("text.base"), Span::new(label).fg("text.muted")])
            .layout(Layout::default().shrink(false));
        return root(false, vec![hint]);
    }
    // One pill for the most pressing live work, which opens the session popup on its tab:
    // subagents (`⠋ 3 agents`, every one working below), else background jobs (scripts, images, videos, or `jobs` when
    // mixed), else shells. The popup's tabs count the rest.
    // In Quiet the live line above the prompt counts them instead, while the reader has it in view.
    let pill = (!model.hidden)
        .then(|| {
            Busy {
                agents: model.subagents,
                scripts: model.scripts,
                shells: model.shells,
                images: model.images,
                videos: model.videos,
            }
            .pill()
        })
        .flatten();
    // Two spaces part the items, as the row's own gap does.
    let separator = "  ";
    let available = room(model.width);
    let status = model.usage.and_then(|snapshot| status_span(snapshot, available));
    let commands = model.keys.commands.as_ref().filter(|_| model.hints);
    let shortcuts_text = commands.map_or_else(String::new, |key| format!("{key} commands"));
    let shortcut = match &status {
        None => model.hints && model.width >= 44,
        Some(span) => string_width(&span.text) + 2 + string_width(&shortcuts_text) <= available,
    };
    let details = model.prompt.show_details;
    let hint = |key: &str, label: &str| match model.interactive {
        true => text(vec![Span::new(format!("{key} ")).fg("text.base"), Span::new(label).fg("text.muted")]),
        false => {
            let span = Span { dim: true, ..Span::new(format!("{key} {label}")).fg("text.action.primary.disabled") };
            text(vec![span])
        }
    };
    let busy = model.goal.is_some() || pill.is_some() || model.status_label.is_some() || status.is_some();
    // The agents hint shows while nothing else does, and goes before the palette hint.
    let agents = model.keys.agents.as_ref();
    let mut children = Vec::new();
    let shrink = status.is_none();
    if busy {
        // Reserve context first, even while the interrupt hint suppresses shortcut details.
        if let Some(status) = status {
            children.push(text(vec![status]));
        }
        let mut items = Vec::new();
        // In Quiet (Low verbosity), the host (`prompt::editor` or `subagents::chrome`) renders the scrolled-away pill
        // natively right before this slot, so skip the inline node here.
        let inline_pill = pill.as_ref().filter(|_| !model.quiet);
        if let Some((label, tab)) = inline_pill {
            let label = text(vec![Span::new(label.clone())]).fg("text.muted").hover_fg("text.base");
            items.push(
                Node::row(vec![Node::spinner(""), label])
                    .layout(Layout::default().shrink(false))
                    .on_click(Click::command("session.child.first").input(*tab)),
            );
        }
        if let Some(goal) = &model.goal {
            if inline_pill.is_some() {
                items.push(text(vec![Span::new(separator).fg("text.muted")]));
            }
            items.push(goal::status(session, goal));
        }
        if !items.is_empty() {
            children.push(Node::row(items).layout(Layout::default().shrink(true).min_width(0)));
        }
    } else if let Some(key) = agents.filter(|_| details && shortcut) {
        children.push(hint(key, "agents").on_click(Click::command("agent.cycle")));
    }
    if let Some(key) = commands.filter(|_| details && shortcut) {
        children.push(hint(key, "commands").on_click(Click::command("command.palette.show")));
    }
    if children.is_empty() && model.quiet { hidden(ROOT) } else { root(busy && shrink, children) }
}

/// The cells the footer leaves the usage and shortcuts in a terminal `width` columns wide.
fn room(width: u16) -> usize {
    let width = (i64::from(width) - 8).max(0);
    (width - (width / 2).min(28)) as usize
}

/// Drop cost first, then compact to just the percentage when space is tight.
fn status_span(snapshot: Snapshot, available: usize) -> Option<Span> {
    let cost = (snapshot.cost.is_finite() && snapshot.cost > 0.0).then(|| money(snapshot.cost));
    let text = if let Some(usage) = snapshot.usage {
        let mut text = compact_ts(usage.tokens);
        if let Some(percent) = usage.percent {
            text = format!("{text} ({percent}%)");
            if string_width(&text) > available {
                text = format!("{percent}%");
            }
        }
        if let Some(cost) = cost
            && string_width(&text) + 3 + string_width(&cost) <= available
        {
            text.push_str(&format!(" · {cost}"));
        }
        text
    } else {
        cost?
    };
    Some(Span::new(text).fg("text.muted"))
}

/// Token count like OpenCode's `Locale.number`: `176.0K`, at 999950 `1.0M`, `980`.
fn compact_ts(tokens: f64) -> String {
    // 999950+ would round to "1000.0K".
    if tokens >= 999_950.0 {
        format!("{:.1}M", tokens / 1_000_000.0)
    } else if tokens >= 1_000.0 {
        format!("{:.1}K", tokens / 1_000.0)
    } else {
        format!("{tokens}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(tokens: f64, percent: Option<i64>) -> sidebar_context::Usage {
        sidebar_context::Usage { tokens, percent, window: None, cache_hit_percent: None, cold_start: false }
    }

    fn snapshot(usage: Option<sidebar_context::Usage>, cost: f64) -> Snapshot {
        Snapshot { usage, cost, subagent_cost: 0.0 }
    }

    #[test]
    fn the_usage_formats_like_opencode() {
        assert_eq!(compact_ts(980.0), "980");
        assert_eq!(compact_ts(176_000.0), "176.0K");
        assert_eq!(compact_ts(999_949.0), "999.9K");
        assert_eq!(compact_ts(999_950.0), "1.0M");
        assert_eq!(compact_ts(1_200_000.0), "1.2M");
        assert_eq!(compact_ts(1_000.0), "1.0K");
    }

    #[test]
    fn status_prioritizes_context_on_narrow_terminals() {
        let warm = snapshot(Some(usage(176_000.0, Some(17))), 3.11);
        let span = status_span(warm, room(100)).unwrap();
        assert_eq!(span.text, "176.0K (17%) · $3.11");
        assert_eq!(span.fg, Some("text.muted".into()));
        assert_eq!(status_span(warm, room(40)).unwrap().text, "176.0K (17%)");
        assert_eq!(status_span(warm, room(20)).unwrap().text, "17%");
        assert_eq!(status_span(snapshot(Some(usage(980.0, None)), 0.0), 3).unwrap().text, "980");
        assert!(status_span(snapshot(None, f64::NAN), 20).is_none());
    }

    #[test]
    fn a_footer_cost_uses_locale_currency() {
        for (cost, text) in [(3.11, "$3.11"), (1234.567, "$1,234.57"), (0.005, "$0.01"), (0.0, "")] {
            let shown = status_span(snapshot(None, cost), 20).map(|span| span.text).unwrap_or_default();
            assert_eq!(shown, text, "{cost}");
        }
    }

    #[test]
    fn activity_pill_prioritizes_and_names_background_jobs() {
        let cases = [
            ((0, 0, 0, 0, 0), None),
            ((0, 0, 0, 0, 1), Some(("1 shell", "shell"))),
            ((0, 0, 0, 0, 2), Some(("2 shells", "shell"))),
            ((0, 1, 0, 0, 2), Some(("1 script", "jobs"))),
            ((0, 2, 0, 0, 0), Some(("2 scripts", "jobs"))),
            ((0, 0, 1, 0, 1), Some(("1 image", "jobs"))),
            ((0, 0, 2, 0, 0), Some(("2 images", "jobs"))),
            ((0, 0, 0, 1, 1), Some(("1 video", "jobs"))),
            ((0, 0, 0, 3, 0), Some(("3 videos", "jobs"))),
            ((0, 1, 1, 0, 0), Some(("2 jobs", "jobs"))),
            ((0, 1, 0, 2, 0), Some(("3 jobs", "jobs"))),
            ((0, 0, 1, 2, 1), Some(("3 jobs", "jobs"))),
            ((0, 1, 1, 2, 1), Some(("4 jobs", "jobs"))),
            ((1, 0, 0, 0, 0), Some(("1 agent", "subagents"))),
            ((2, 1, 1, 1, 1), Some(("2 agents", "subagents"))),
        ];
        for ((sub, scr, img, vid, sh), want) in cases {
            let busy = Busy { agents: sub, scripts: scr, shells: sh, images: img, videos: vid };
            assert_eq!(busy.pill(), want.map(|(l, t)| (l.to_owned(), t)));
        }
    }
}
