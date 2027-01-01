//! Settings writes run on a worker because the config lock blocks. File changes refresh the live configuration.

use std::cell::Ref;
use std::collections::VecDeque;

use opencode_api::js::number_to_string;
use opencode_local::cli_config::{CliConfig, Info, Permissions, Resolved, merge};
use opencode_local::serial::Serial;
use opencode_local::watch::Watch;
use opencode_tui_ui::select::{Choice, Detail, select};
use opencode_tui_ui::theme::ModeSetting;
use serde_json::Map;

use super::scroll_config;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Lit {
    Bool(bool),
    Str(&'static str),
    Num(f64),
}

impl Lit {
    pub fn value(self) -> Value {
        match self {
            Self::Bool(flag) => Value::Bool(flag),
            Self::Str(text) => Value::String(text.to_owned()),
            Self::Num(number) => number_value(number),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Range {
    pub step: f64,
    pub min: f64,
    pub max: f64,
    pub format: fn(f64) -> String,
}

#[derive(Clone, Copy, Debug)]
pub struct Setting {
    pub title: &'static str,
    pub category: &'static str,
    pub path: &'static [&'static str],
    /// Shown below the list while the row is selected.
    pub description: &'static str,
    pub default: Lit,
    pub values: &'static [Lit],
    pub labels: &'static [&'static str],
    pub range: Option<Range>,
    pub keywords: &'static [&'static str],
    /// The default under the `rich_media` flag, when it differs.
    pub rich_media_default: Option<Lit>,
}

impl Setting {
    pub fn id(&self) -> String {
        self.path.join(".")
    }

    fn is_theme(&self) -> bool {
        self.path == ["theme", "name"]
    }

    fn is_test(&self) -> bool {
        self.path == ["reallyopencode", "notifications", "test"]
    }

    fn is_mega_swarm_panel(&self) -> bool {
        self.path == ["reallyopencode", "mega_swarm", "panel"]
    }

    fn is_model_panel(&self) -> bool {
        self.path == ["reallyopencode", "models", "panel"]
    }

    fn model_target(&self) -> Option<super::model_roles::ModelTarget> {
        match self.path {
            ["reallyopencode", "models", "chat"] => Some(super::model_roles::ModelTarget::Chat),
            ["reallyopencode", "models", "subagent"] => Some(super::model_roles::ModelTarget::Subagent),
            _ => None,
        }
    }
}

const OFF_ON: &[Lit] = &[Lit::Bool(false), Lit::Bool(true)];
const OFF_ON_LABELS: &[&str] = &["off", "on"];

#[allow(clippy::too_many_arguments)]
const fn choice(
    title: &'static str,
    category: &'static str,
    path: &'static [&'static str],
    description: &'static str,
    default: Lit,
    values: &'static [Lit],
    labels: &'static [&'static str],
    keywords: &'static [&'static str],
) -> Setting {
    Setting {
        title,
        category,
        path,
        description,
        default,
        values,
        labels,
        range: None,
        keywords,
        rich_media_default: None,
    }
}

const fn rich_media_default(setting: Setting, default: Lit) -> Setting {
    Setting { rich_media_default: Some(default), ..setting }
}

const fn toggle(
    title: &'static str,
    category: &'static str,
    path: &'static [&'static str],
    description: &'static str,
    default: bool,
    keywords: &'static [&'static str],
) -> Setting {
    choice(title, category, path, description, Lit::Bool(default), OFF_ON, OFF_ON_LABELS, keywords)
}

const fn number(
    title: &'static str,
    category: &'static str,
    path: &'static [&'static str],
    description: &'static str,
    default: f64,
    range: Range,
    keywords: &'static [&'static str],
) -> Setting {
    Setting {
        title,
        category,
        path,
        description,
        default: Lit::Num(default),
        values: &[],
        labels: &[],
        range: Some(range),
        keywords,
        rich_media_default: None,
    }
}

use Lit::Str as S;

use crate::prelude::*;

/// Settings in display order.
pub const SETTINGS: &[Setting] = &[
    choice(
        "Theme",
        "Appearance",
        &["theme", "name"],
        "Color theme used across the interface",
        S("opencode"),
        &[],
        &[],
        &["color scheme", "colors"],
    ),
    choice(
        "Color mode",
        "Appearance",
        &["theme", "mode"],
        "Dark or light variant, or follow the system",
        S("system"),
        &[S("system"), S("dark"), S("light")],
        &[],
        &["dark mode", "light mode", "system theme"],
    ),
    toggle(
        "Animations",
        "Appearance",
        &["animations"],
        "Whether spinners and transitions animate",
        false,
        &["motion", "effects"],
    ),
    choice(
        "Sidebar",
        "Session",
        &["session", "sidebar"],
        "Whether the sidebar shows when there is room",
        S("auto"),
        &[S("hide"), S("auto")],
        &[],
        &["side panel"],
    ),
    toggle(
        "Scrollbar",
        "Session",
        &["session", "scrollbar"],
        "Whether a scrollbar is shown next to the chat",
        false,
        &["scroll bar"],
    ),
    choice(
        "Scroll on send",
        "Session",
        &["session", "submit_scroll"],
        "Whether sending a prompt jumps to the latest message",
        S("bottom"),
        &[S("bottom"), S("keep")],
        &["jump to latest", "keep position"],
        &["submit", "scroll position", "jump to latest", "follow"],
    ),
    choice(
        "Thinking",
        "Session",
        &["session", "thinking"],
        "Whether model thinking is shown in the chat",
        S("hide"),
        &[S("hide"), S("show")],
        &[],
        &["reasoning", "chain of thought"],
    ),
    choice(
        "Markdown",
        "Session",
        &["session", "markdown"],
        "Whether chat markdown is rendered or shown as source",
        S("rendered"),
        &[S("source"), S("rendered")],
        &[],
        &["syntax", "concealment", "rendering"],
    ),
    choice(
        "Tool grouping",
        "Session",
        &["session", "grouping"],
        "Whether consecutive reads and searches are grouped",
        S("auto"),
        &[S("none"), S("auto")],
        &[],
        &["transcript", "messages", "reads", "searches"],
    ),
    choice(
        "Verbosity",
        "Session",
        &["session", "verbosity"],
        "How much tool activity is shown in the chat",
        S("low"),
        &[S("low"), S("medium"), S("high")],
        &[],
        &["detail", "activity", "summary", "transcript"],
    ),
    rich_media_default(
        toggle(
            "Transcript images",
            "Session",
            &["session", "image_preview"],
            "Whether images are shown in the chat",
            false,
            &["attachments", "images", "tool output"],
        ),
        Lit::Bool(true),
    ),
    toggle(
        "TPS",
        "Session",
        &["session", "tps"],
        "Whether tokens per second are shown for responses",
        true,
        &["tokens per second", "throughput"],
    ),
    toggle(
        "Usage panel",
        "Session",
        &["reallyopencode", "usage", "enabled"],
        "Show the entire Usage panel in the session sidebar",
        true,
        &["context", "usage", "tokens", "turns", "sidebar"],
    ),
    choice(
        "New session location",
        "Session",
        &["session", "new_location"],
        "Directory new sessions start in",
        S("launch"),
        &[S("launch"), S("inherit")],
        &["launch directory", "active session"],
        &["directory", "cwd", "inherit"],
    ),
    choice(
        "Permissions",
        "Session",
        &["session", "permissions"],
        "Whether permission requests ask you or auto accept",
        S("prompt"),
        &[S("prompt"), S("autoaccept")],
        &["prompt", "auto accept"],
        &["approve", "accept", "permission requests"],
    ),
    choice(
        "Mode",
        "Tabs",
        &["tabs", "mode"],
        "Whether sessions open in tabs",
        S("auto"),
        &[S("off"), S("on"), S("auto")],
        &[],
        &[],
    ),
    choice(
        "Scope",
        "Tabs",
        &["tabs", "scope"],
        "Whether tabs are per directory or shared everywhere",
        S("cwd"),
        &[S("cwd"), S("global")],
        &["current directory", "global"],
        &[],
    ),
    choice(
        "Layout",
        "Tabs",
        &["tabs", "layout"],
        "Whether tabs run along the top or down the side",
        S("horizontal"),
        &[S("horizontal"), S("vertical")],
        &[],
        &["sidebar", "orientation", "left"],
    ),
    choice(
        "Indicators",
        "Tabs",
        &["tabs", "indicators"],
        "Whether tabs show status icons or always numbers",
        S("status"),
        &[S("status"), S("numbers")],
        &["status icons", "always show numbers"],
        &["tab numbers", "number mode", "status icons"],
    ),
    choice(
        "Layout",
        "Diffs",
        &["diffs", "view"],
        "Whether diffs are side by side or in one column",
        S("auto"),
        &[S("auto"), S("split"), S("unified")],
        &[],
        &["diff layout", "split diff", "unified diff"],
    ),
    choice(
        "Wrapping",
        "Diffs",
        &["diffs", "wrap"],
        "Whether long lines in diffs wrap",
        S("word"),
        &[S("none"), S("word")],
        &[],
        &["diff wrap", "word wrap", "line wrap"],
    ),
    toggle(
        "File tree",
        "Diffs",
        &["diffs", "tree"],
        "Whether a file tree is shown next to diffs",
        true,
        &["diff files"],
    ),
    toggle(
        "Single patch",
        "Diffs",
        &["diffs", "single"],
        "Whether diffs show one file at a time",
        false,
        &["one file", "selected file"],
    ),
    number(
        "Scroll speed",
        "Input",
        &["scroll", "speed"],
        "How far each scroll step moves",
        3.0,
        Range { step: 0.25, min: 0.25, max: 10.0, format: |value| format!("{value:.2}") },
        &["scrolling"],
    ),
    toggle(
        "Acceleration",
        "Input",
        &["scroll", "acceleration"],
        "Whether scrolling speeds up the faster you scroll",
        false,
        &["scroll acceleration"],
    ),
    toggle("Mouse", "Input", &["mouse"], "Whether the interface responds to the mouse", true, &["mouse capture"]),
    toggle(
        "Editor context",
        "Input",
        &["prompt", "editor"],
        "Whether your editor's selection is added to prompts",
        true,
        &["file context", "prompt context", "editor selection"],
    ),
    choice(
        "Large pastes",
        "Input",
        &["prompt", "paste"],
        "Whether large pastes are summarized or shown in full",
        S("compact"),
        &[S("compact"), S("full")],
        &[],
        &["paste summary", "clipboard", "pasted content"],
    ),
    rich_media_default(
        toggle(
            "Image previews",
            "Input",
            &["prompt", "image_preview"],
            "Whether attached images are previewed in the prompt",
            false,
            &["attachments", "clipboard", "images", "prompt"],
        ),
        Lit::Bool(true),
    ),
    toggle(
        "Shortcut hints",
        "Input",
        &["prompt", "hints"],
        "Whether agent and command shortcuts are shown under the prompt",
        true,
        &["footer hints", "keybind hints", "tab agents", "ctrl+p commands", "prompt"],
    ),
    number(
        "Leader timeout",
        "Input",
        &["leader", "timeout"],
        "How long the leader key waits for the next key",
        2000.0,
        Range { step: 250.0, min: 250.0, max: 10000.0, format: |value| format!("{} ms", number_to_string(value)) },
        &["leader key", "shortcut timeout"],
    ),
    toggle(
        "Notifications",
        "Alerts",
        &["attention", "notifications"],
        "Whether to notify when a session needs attention",
        false,
        &["system notifications", "desktop notifications", "alerts"],
    ),
    toggle(
        "Sounds",
        "Alerts",
        &["attention", "sound"],
        "Whether a sound plays when a session needs attention",
        false,
        &["audio", "sound effects", "alerts"],
    ),
    number(
        "Volume",
        "Alerts",
        &["attention", "volume"],
        "Volume of alert sounds",
        0.4,
        Range {
            step: 0.1,
            min: 0.0,
            max: 1.0,
            // `Math.round` rounds halves up.
            format: |value| format!("{}%", (value * 100.0 + 0.5).floor()),
        },
        &["sound volume", "audio volume"],
    ),
    toggle(
        "Release highlights",
        "Alerts",
        &["highlights"],
        "Whether release highlights are shown after an update",
        true,
        &["what's new", "changelog", "release notes"],
    ),
    toggle(
        "Window title",
        "Terminal",
        &["terminal", "title"],
        "Whether the window title shows the current session",
        true,
        &["terminal title", "tab title"],
    ),
    choice(
        "Copy behavior",
        "Terminal",
        &["terminal", "copy"],
        "Whether selecting text copies it",
        if cfg!(windows) {
            S("manual")
        } else if cfg!(target_os = "linux") {
            S("both")
        } else {
            S("select")
        },
        &[S("manual"), S("select"), S("primary"), S("both")],
        &[],
        &["selection", "clipboard", "primary selection", "middle click"],
    ),
    choice(
        "Spinner",
        "Terminal",
        &["terminal", "spinner"],
        "Spinner style: graphic 3×3 where supported, or braille",
        S("auto"),
        &[S("auto"), S("braille")],
        &[],
        &["braille", "indicator", "kitty", "graphics", "dots"],
    ),
    toggle(
        "Developer tools",
        "Debug",
        &["debug", "devtools"],
        "Whether the developer tools bar is shown",
        false,
        &["debug bar", "developer tools"],
    ),
    // ReallyOpenCode-only settings, stored in the separate `reallyopencode.json` file.
    choice(
        "Timestamps",
        "Session",
        &["reallyopencode", "side_view", "timestamps"],
        "Show timestamps on messages and tool calls in the main chat and Side View, with seconds; rows older than 24 hours add the exact date",
        S("time"),
        &[S("off"), S("time"), S("12h")],
        &["off", "24h HH:MM:SS", "12h hh:MM:SS AM/PM"],
        &["time", "date", "clock", "timestamps", "side view", "messages", "24h", "12h"],
    ),
    toggle(
        "Context indicator",
        "Side View",
        &["reallyopencode", "side_view", "context_indicator"],
        "Show the context ring, percent, tokens and cost under each Side View pane",
        true,
        &["context", "usage", "ring", "tokens", "cost", "side view"],
    ),
    choice(
        "Chat model",
        "Models",
        &["reallyopencode", "models", "chat"],
        "Model for new top-level chats (empty = server default). Click to choose a model; existing chats keep their model",
        S(""),
        &[],
        &[],
        &["model", "chat", "main", "default", "llm", "provider"],
    ),
    choice(
        "Subagent model",
        "Models",
        &["reallyopencode", "models", "subagent"],
        "Default model for subagents under auto/fixed policies (empty = inherit parent or agent config). Click to choose",
        S(""),
        &[],
        &[],
        &["model", "subagent", "agents", "delegate", "worker", "llm"],
    ),
    choice(
        "Subagent model policy",
        "Models",
        &["reallyopencode", "models", "subagent_policy"],
        "auto: main agent may choose a model per subagent call; inherit: always same as chat; fixed: always Subagent model",
        S("auto"),
        &[S("auto"), S("inherit"), S("fixed")],
        &["auto (agent chooses)", "inherit (same as chat)", "fixed (subagent model)"],
        &["model", "subagent", "policy", "inherit", "fixed", "auto", "choose"],
    ),
    choice(
        "All model roles…",
        "Models",
        &["reallyopencode", "models", "panel"],
        "Clickable panel: chat model, subagent model, policy and per-agent overrides (explore, general, custom subagents)",
        S("open"),
        &[],
        &[],
        &["model", "models", "roles", "subagent", "explore", "general", "override", "assign"],
    ),
    toggle(
        "Mega Swarm",
        "Mega Swarm",
        &["reallyopencode", "mega_swarm", "enabled"],
        "Let subagents invoke nested subagents (root → child → grandchild → …) within the limits below; enabling never lowers configured limits",
        false,
        &["swarm", "nested", "subagents", "agents", "delegate"],
    ),
    number(
        "Max subagents per session",
        "Mega Swarm",
        &["reallyopencode", "mega_swarm", "max_children"],
        "Total child subagents one session may create under Mega Swarm (0 = unlimited, up to 1024)",
        64.0,
        Range {
            step: 1.0,
            min: 0.0,
            max: 1024.0,
            format: |value| match value.round() as i64 {
                0 => "unlimited".to_owned(),
                count => format!("{count}"),
            },
        },
        &["children", "limit", "total", "per session", "spawn", "unlimited"],
    ),
    number(
        "Max active subagents",
        "Mega Swarm",
        &["reallyopencode", "mega_swarm", "max_active"],
        "Child subagents one session may run at the same time under Mega Swarm (0 = unlimited, up to 1024)",
        64.0,
        Range {
            step: 1.0,
            min: 0.0,
            max: 1024.0,
            format: |value| match value.round() as i64 {
                0 => "unlimited".to_owned(),
                count => format!("{count}"),
            },
        },
        &["concurrent", "running", "limit", "at once", "per session", "unlimited"],
    ),
    number(
        "Max chain depth",
        "Mega Swarm",
        &["reallyopencode", "mega_swarm", "max_depth"],
        "Maximum subagent chain: 1 = root → child, 3 = root → child → grandchild → great-grandchild (up to 64)",
        3.0,
        Range { step: 1.0, min: 1.0, max: 64.0, format: |value| format!("{}", value.round() as i64) },
        &["depth", "chain", "nested", "levels", "hierarchy"],
    ),
    choice(
        "Mega Swarm controls…",
        "Mega Swarm",
        &["reallyopencode", "mega_swarm", "panel"],
        "Clickable presets, on/off toggle and cyclic limits for nested subagents",
        S("open"),
        &[],
        &[],
        &["swarm", "preset", "controls", "click", "limits", "unlimited"],
    ),
    choice(
        "Notification mode",
        "Notifications",
        &["reallyopencode", "notifications", "mode"],
        "How attention events notify you: in-app toast, desktop/system notification, both, or off",
        S("off"),
        &[S("off"), S("toast"), S("system"), S("both")],
        &[],
        &["toast", "system", "desktop", "both", "off", "alerts", "notify"],
    ),
    choice(
        "Notify when",
        "Notifications",
        &["reallyopencode", "notifications", "when"],
        "Only when the terminal does not have focus, or always",
        S("blurred"),
        &[S("blurred"), S("always")],
        &["blurred", "unfocused", "always", "focus", "background"],
        &["focus", "unfocused", "always", "blurred"],
    ),
    toggle(
        "Notify on chat done",
        "Notifications",
        &["reallyopencode", "notifications", "events", "chat_done"],
        "Notify when a chat turn or execution finishes",
        true,
        &["done", "finished", "complete", "chat"],
    ),
    toggle(
        "Notify on question/permission/form",
        "Notifications",
        &["reallyopencode", "notifications", "events", "permission"],
        "Notify when a question, permission request or form needs your answer",
        true,
        &["question", "permission", "form", "input", "approval"],
    ),
    toggle(
        "Notify on error",
        "Notifications",
        &["reallyopencode", "notifications", "events", "error"],
        "Notify when a turn fails with an error",
        true,
        &["error", "failed", "failure"],
    ),
    toggle(
        "Notify on background/subagent",
        "Notifications",
        &["reallyopencode", "notifications", "events", "background"],
        "Notify when background work or a subagent finishes",
        true,
        &["background", "subagent", "agent", "swarm"],
    ),
    toggle(
        "Notification sound",
        "Notifications",
        &["reallyopencode", "notifications", "sound"],
        "Play an optional sound when attention events happen",
        false,
        &["sound", "audio", "chime", "alert"],
    ),
    number(
        "Notification volume",
        "Notifications",
        &["reallyopencode", "notifications", "volume"],
        "Volume of notification sounds",
        0.4,
        Range {
            step: 0.1,
            min: 0.0,
            max: 1.0,
            format: |value| format!("{}%", (value * 100.0 + 0.5).floor()),
        },
        &["volume", "sound volume", "audio"],
    ),
    choice(
        "Test notification",
        "Notifications",
        &["reallyopencode", "notifications", "test"],
        "Send a test using the current mode and sound",
        S("enter"),
        &[],
        &[],
        &["test", "try", "preview", "notification"],
    ),
    toggle(
        "Auto-compact",
        "Compaction",
        &["reallyopencode", "compaction", "auto"],
        "Automatically summarize the chat before a turn when the context is nearly full",
        true,
        &["compact", "summary", "context", "auto", "compress"],
    ),
    number(
        "Auto-compact threshold",
        "Compaction",
        &["reallyopencode", "compaction", "threshold"],
        "Percent of the model context in use that triggers automatic compaction",
        80.0,
        Range {
            step: 5.0,
            min: 40.0,
            max: 95.0,
            format: |value| format!("{}%", value.round() as i64),
        },
        &["compact", "threshold", "context", "percent", "limit", "auto"],
    ),
    number(
        "Messages kept beside summary",
        "Compaction",
        &["reallyopencode", "compaction", "keep_recent"],
        "Recent messages kept verbatim beside the summary when planning a compaction",
        4.0,
        Range { step: 1.0, min: 0.0, max: 50.0, format: |value| format!("{}", value.round() as i64) },
        &["compact", "recent", "messages", "summary", "keep"],
    ),
    toggle(
        "Delete history after compact",
        "Compaction",
        &["reallyopencode", "compaction", "trim_after"],
        "After a compaction completes, delete the messages its summary replaces (the summary and later messages stay). Same as /compact → Compact and delete older history",
        false,
        &["compact", "trim", "delete", "history", "compress", "summary"],
    ),
    choice(
        "Kill-all subagents scope",
        "Subagents",
        &["reallyopencode", "subagents", "kill_scope"],
        "/killallsubagents: ask each time, stop only this chat's active subagents, or stop active subagents in every chat",
        S("ask"),
        &[S("ask"), S("session"), S("all")],
        &["Ask each time", "This chat only", "Every chat"],
        &["subagents", "kill", "stop", "agents", "scope", "all"],
    ),
    choice(
        "SSH device MCP mode",
        "MCP",
        &["reallyopencode", "mcp", "ssh_mode"],
        "On an SSH device: This PC keeps MCP servers on your computer (recommended; calls run where they are installed). SSH device runs the same MCP servers on the device over the persistent SSH session — outbound only, no public ports or exposed endpoints",
        S("local"),
        &[S("local"), S("remote")],
        &["This PC (local)", "SSH device (remote, secure tunnel)"],
        &["mcp", "ssh", "device", "remote", "local", "server", "transfer", "install"],
    ),
    choice(
        "Default archive window",
        "Storage",
        &["reallyopencode", "storage", "archive_days"],
        "Default inactivity period selected by /storage when archiving or compressing old chats",
        S("30"),
        &[S("7"), S("30"), S("60"), S("90")],
        &["7 days", "30 days", "60 days", "90 days"],
        &["storage", "archive", "compress", "old", "days", "inactive"],
    ),
    toggle(
        "Case-sensitive search",
        "Input",
        &["reallyopencode", "search", "case_sensitive"],
        "Whether /search and Find in session match uppercase and lowercase letters exactly",
        false,
        &["search", "find", "case", "sensitive", "match"],
    ),
    toggle(
        "Confirm /stopserver",
        "System",
        &["reallyopencode", "chat", "confirm_stop_server"],
        "Ask before /stopserver stops the entire server (active runs, subagents, MCP) and closes ReallyOpenCode",
        true,
        &["stop", "server", "exit", "confirm", "shutdown"],
    ),
    toggle(
        "Retry failed requests",
        "Retry",
        &["reallyopencode", "retry", "enabled"],
        "Automatically retry provider rate limits, transient server errors, dropped streams and timeouts with exponential backoff",
        true,
        &["retry", "backoff", "rate limit", "429", "timeout", "network"],
    ),
    number(
        "Max retries",
        "Retry",
        &["reallyopencode", "retry", "max_retries"],
        "Maximum automatic retries per model request (0 disables retries)",
        10.0,
        Range { step: 1.0, min: 0.0, max: 50.0, format: |value| format!("{}", value.round() as i64) },
        &["retry", "attempts", "limit", "max"],
    ),
    number(
        "Initial retry delay",
        "Retry",
        &["reallyopencode", "retry", "base_delay_ms"],
        "Delay before the first retry; doubles on each following retry up to the maximum delay",
        2000.0,
        Range {
            step: 250.0,
            min: 0.0,
            max: 60000.0,
            format: |value| format!("{} ms", number_to_string(value)),
        },
        &["retry", "delay", "backoff", "base", "ms"],
    ),
    number(
        "Max retry delay",
        "Retry",
        &["reallyopencode", "retry", "max_delay_ms"],
        "Upper bound for automatic retry backoff",
        10000.0,
        Range {
            step: 500.0,
            min: 500.0,
            max: 120000.0,
            format: |value| format!("{} ms", number_to_string(value)),
        },
        &["retry", "delay", "backoff", "max", "ms"],
    ),
    number(
        "Timeout retries",
        "Retry",
        &["reallyopencode", "retry", "timeout_retries"],
        "How many timed-out requests may be retried automatically",
        3.0,
        Range { step: 1.0, min: 0.0, max: 20.0, format: |value| format!("{}", value.round() as i64) },
        &["retry", "timeout", "timed out", "attempts"],
    ),
];

type Listener = Rc<dyn Fn(&Tui)>;

/// Completion callbacks in write order.
type Done = Box<dyn FnOnce(&Tui)>;

pub struct Live {
    resolved: RefCell<Resolved>,
    auto: bool,
    config: Option<CliConfig>,
    /// Runs writes and reloads one at a time, in order, off the UI thread.
    serial: Option<Serial>,
    done: RefCell<VecDeque<Done>>,
    watch: RefCell<Option<Watch>>,
    listeners: Rc<RefCell<Vec<(u64, Listener)>>>,
    next_listener: Cell<u64>,
    layers: RefCell<Vec<Disposer>>,
}

/// A write or reload that finished on the serial worker.
#[derive(Clone)]
enum Loaded {
    Written(Result<Info, String>),
    Reloaded(Info),
}

impl Live {
    /// `config` is `None` without real roots: changes then stay in memory.
    pub fn new(mut resolved: Resolved, auto: bool, config: Option<CliConfig>) -> Self {
        if auto {
            resolved.permissions = Permissions::Autoaccept;
        }
        Self {
            resolved: RefCell::new(resolved),
            auto,
            serial: config.as_ref().map(|_| Serial::new("cli-config")),
            config,
            done: RefCell::default(),
            watch: RefCell::default(),
            listeners: Rc::default(),
            next_listener: Cell::new(0),
            layers: RefCell::default(),
        }
    }

    /// Borrow the current configuration briefly; a change replaces it.
    pub fn config(&self) -> Ref<'_, Resolved> {
        self.resolved.borrow()
    }

    pub fn info(&self) -> Info {
        self.resolved.borrow().info.clone()
    }

    pub fn experiment(&self, name: &str) -> bool {
        self.resolved.borrow().info.experiment(name)
    }

    /// Calls `listener` after each config change, for the life of the TUI.
    pub fn on_change(&self, listener: impl Fn(&Tui) + 'static) {
        self.subscribe(listener).forget();
    }

    /// Calls `listener` after each config change, until the disposer is dropped.
    pub fn subscribe(&self, listener: impl Fn(&Tui) + 'static) -> Disposer {
        let id = self.next_listener.get();
        self.next_listener.set(id + 1);
        self.listeners.borrow_mut().push((id, Rc::new(listener)));
        let listeners = Rc::downgrade(&self.listeners);
        Disposer::new(bind!(listeners, |listeners| listeners.borrow_mut().retain(|(other, _)| *other != id)))
    }

    #[doc(hidden)]
    pub fn listener_count(&self) -> usize {
        self.listeners.borrow().len()
    }

    #[doc(hidden)]
    pub fn pending_writes(&self) -> usize {
        self.done.borrow().len()
    }

    fn resolve(&self, info: Info) -> Resolved {
        let mut resolved = self.resolved.borrow().with_info(info);
        if self.auto {
            resolved.permissions = Permissions::Autoaccept;
        }
        resolved
    }
}

/// `config.update(draft => ...)` by JSON path, then [`apply`]. Writes queue behind each other off the UI thread,
/// so none is dropped. A failed write shows an error toast.
pub fn update(tui: &Tui, change: impl FnOnce(&mut Value) + Send + 'static) {
    write(tui, change, |_| {});
}

/// [`update`], then `done` once the write landed or failed.
pub(super) fn write(tui: &Tui, change: impl FnOnce(&mut Value) + Send + 'static, done: impl FnOnce(&Tui) + 'static) {
    let live = &tui.settings;
    let (Some(config), Some(serial)) = (live.config.clone(), live.serial.as_ref()) else {
        let mut value = live.info().to_value();
        change(&mut value);
        apply(tui, merge(&[Some(value)]));
        done(tui);
        return;
    };
    live.done.borrow_mut().push_back(Box::new(done));
    let proxy = tui.app.proxy();
    serial.run(move || {
        let result = config.update_value(change).map_err(|error| error.to_string());
        deliver(&proxy, Loaded::Written(result));
    });
}

/// Sends `loaded` to the UI from the serial worker, waiting while its queue is full (a suspended terminal), so each
/// write's `done` runs, in order. Gives up once the app has ended.
fn deliver(proxy: &opentui::app::AppProxy, loaded: Loaded) {
    let mut wait = std::time::Duration::from_millis(1);
    while let Err(opentui::app::ProxyError::Full) = proxy.send(loaded.clone()) {
        std::thread::sleep(wait);
        wait = (wait * 2).min(std::time::Duration::from_millis(50));
    }
}

pub fn set_path(root: &mut Value, path: &[&str], value: Value) {
    let Some((last, parents)) = path.split_last() else { return };
    let parent = parents.iter().fold(root, |node, key| {
        if !node.is_object() {
            *node = Value::Object(Map::new());
        }
        let map = node.as_object_mut().expect("an object");
        let child = map.entry((*key).to_owned()).or_insert_with(|| Value::Object(Map::new()));
        if !child.is_object() {
            *child = Value::Object(Map::new());
        }
        child
    });
    if let Some(map) = parent.as_object_mut() {
        map.insert((*last).to_owned(), value);
    }
}

fn apply(tui: &Tui, info: Info) {
    let next = tui.settings.resolve(info);
    if *tui.settings.config() == next {
        return;
    }
    let before = tui.settings.resolved.replace(next);
    let info = tui.settings.info();
    let theme = |info: &Info| info.theme.clone().unwrap_or_default();
    let (old, new) = (theme(&before.info), theme(&info));
    let mut changed = false;
    {
        let mut state = tui.theme.borrow_mut();
        if new.name != old.name {
            state.config_name(new.name.as_deref().unwrap_or("opencode"));
            changed = true;
        }
        if new.mode != old.mode
            && let Some(setting) = ModeSetting::parse(new.mode.map_or("system", |mode| mode.as_str()))
        {
            state.config_mode(setting);
            changed = true;
        }
    }
    if changed {
        tui.theme_changed();
    }
    opencode_tui_ui::motion::set_running(&tui.app, opencode_tui_ui::motion::enabled(info.animations));
    crate::frame::ring::sync_spinner(tui, &before.info);
    tui.dialogs.set_scroll(scroll_config(&info));
    let leader = tui.settings.config().leader_timeout;
    tui.keymap.set_leader_timeout(leader);
    let keybinds = tui.settings.config().keybinds();
    if keybinds != before.keybinds() {
        tui.keymap.set_keybinds(opencode_tui_ui::keymap::Keybinds::resolve(&keybinds, !cfg!(windows)).unwrap_or_else(
            |error| {
                log::warn!("invalid keybinds config: {error}");
                opencode_tui_ui::keymap::Keybinds::defaults()
            },
        ));
    }
    crate::tabs::route_changed(tui);
    crate::frame::refresh(tui);
    let listeners: Vec<Listener> =
        tui.settings.listeners.borrow().iter().map(|(_, listener)| listener.clone()).collect();
    for listener in listeners {
        listener(tui);
    }
    tui.app.request_redraw();
}

pub fn value(tui: &Tui, setting: &Setting) -> Value {
    // The theme state resolves aliases and missing themes, so it names what is actually shown.
    if setting.is_theme() {
        return Value::from(tui.theme.borrow().selected());
    }
    if crate::features::ro_settings::is_ro(setting.path) {
        let relative = crate::features::ro_settings::ro_path(setting.path);
        if relative.first() == Some(&"notifications")
            && let Some(value) =
                tui.ro.settings().notifications.effective_value(&tui.settings.info(), relative.get(1..).unwrap_or(&[]))
        {
            return value;
        }
        if let Some(value) = tui.ro.value(relative) {
            return value;
        }
        return setting.rich_media_default.filter(|_| tui.rich_media()).unwrap_or(setting.default).value();
    }
    let config = tui.settings.info().to_value();
    let current =
        setting.path.iter().try_fold(&config, |node, key| node.get(*key)).filter(|value| !value.is_null()).cloned();
    match current {
        Some(value) => value,
        None => setting.rich_media_default.filter(|_| tui.rich_media()).unwrap_or(setting.default).value(),
    }
}

/// The values Left and Right cycle through: the theme names in `localeCompare` base order for the theme.
fn values(tui: &Tui, setting: &Setting) -> Option<Vec<Value>> {
    if setting.is_theme() {
        let mut names = tui.theme.borrow().names();
        names.sort_by_key(|name| name.to_lowercase());
        return Some(names.into_iter().map(Value::from).collect());
    }
    (!setting.values.is_empty()).then(|| setting.values.iter().map(|lit| lit.value()).collect())
}

pub fn display(tui: &Tui, setting: &Setting) -> String {
    let current = value(tui, setting);
    if let Some(range) = setting.range {
        return (range.format)(current.as_f64().unwrap_or(f64::NAN));
    }
    if let Some(target) = setting.model_target()
        && current.as_str().is_some_and(|value| value.trim().is_empty())
    {
        return match target {
            super::model_roles::ModelTarget::Chat => "Default (server model)".to_owned(),
            _ => "Inherit / default".to_owned(),
        };
    }
    setting
        .values
        .iter()
        .position(|lit| lit.value() == current)
        .and_then(|index| setting.labels.get(index))
        .map_or_else(|| js_string(&current), |label| (*label).to_owned())
}

/// Step the selected value and save it. Ignore additional steps until the write completes.
fn change(tui: &Tui, saving: &Rc<Cell<bool>>, index: usize, direction: i32) {
    if saving.get() {
        return;
    }
    let Some(setting) = SETTINGS.get(index) else { return };
    if setting.is_test() {
        return;
    }
    let current = value(tui, setting);
    let next = match (values(tui, setting), setting.range) {
        (Some(choices), _) if !choices.is_empty() => {
            let len = choices.len() as i64;
            let at = choices.iter().position(|choice| *choice == current).map_or(-1, |at| at as i64);
            choices[(at + i64::from(direction) + len).rem_euclid(len) as usize].clone()
        }
        (_, Some(range)) => {
            let number = current.as_f64().unwrap_or(f64::NAN) + f64::from(direction) * range.step;
            number_value(range.min.max(number).min(range.max))
        }
        _ => return,
    };
    if next == current || matches!((next.as_f64(), current.as_f64()), (Some(a), Some(b)) if a == b) {
        return;
    }
    if crate::features::ro_settings::is_ro(setting.path) {
        let relative = crate::features::ro_settings::ro_path(setting.path);
        if let Err(error) = tui.ro.set(tui, relative, next) {
            tui.toasts.error(format!("Failed to save settings: {error}"));
        }
        return;
    }
    let path = setting.path;
    saving.set(true);
    let saving = saving.clone();
    write(tui, move |draft| set_path(draft, path, next), move |_| saving.set(false));
}

fn options(tui: &Tui) -> Vec<SelectOption<usize>> {
    SETTINGS
        .iter()
        .enumerate()
        .map(|(index, setting)| {
            let mut option = SelectOption::new(setting.title, index).category(setting.category);
            option.choice = Some(Choice {
                value: display(tui, setting),
                open: setting.is_theme() || setting.model_target().is_some(),
            });
            option.detail = Some(Detail::Text(setting.description.to_owned()));
            if !setting.keywords.is_empty() {
                option.search_text = Some(setting.keywords.join(" "));
            }
            option
        })
        .collect()
}

/// Settings commands shown while filtering the palette.
pub fn palette_options(tui: &Tui) -> Vec<SelectOption<String>> {
    SETTINGS
        .iter()
        .map(|setting| {
            let id = setting.id();
            let open = id.clone();
            let panel = setting.is_mega_swarm_panel();
            let models_panel = setting.is_model_panel();
            let model_target = setting.model_target();
            let mut option = SelectOption::new(setting.title, format!("setting:{id}"))
                .category(setting.category)
                .on_select(bind!(tui, |tui, _| {
                    if panel {
                        super::mega_swarm::show(&tui);
                    } else if models_panel {
                        super::model_roles::show(&tui);
                    } else if let Some(target) = model_target.clone() {
                        let back_id = open.clone();
                        super::model_roles::pick(
                            &tui,
                            target,
                            Some(Rc::new(move |tui: &Tui| show(tui, Some(&back_id)))),
                        );
                    } else {
                        show(&tui, Some(&open));
                    }
                }));
            if !setting.keywords.is_empty() {
                option.search_text = Some(setting.keywords.join(" "));
            }
            option.search_footer = Some(format!("Settings · {}", setting.category));
            option
        })
        .collect()
}

/// `DialogConfig`, opened on the setting with id `current` (the first one otherwise), in place of any open
/// dialog.
pub fn show(tui: &Tui, current: Option<&str>) {
    let current = current.and_then(|id| SETTINGS.iter().position(|setting| setting.id() == id)).unwrap_or(0);
    let weak = tui.weak();
    // Outside the build: a build in a new theme, as a theme step makes, keeps ignoring steps until the write ends.
    let saving = Rc::new(Cell::new(false));
    tui.dialogs.replace(
        bind!(weak, |tui, cx| {
            let selected = Rc::new(Cell::new(current));
            let step = |direction: i32| {
                let (weak, selected, saving) = (weak.clone(), selected.clone(), saving.clone());
                bind!(weak, |tui, _: Option<&str>, _: Option<&opentui::prelude::KeyEvent>| change(&tui, &saving, selected.get(), direction))
            };
            let mut props = SelectProps::new("Settings", options(&tui));
            props.search_in_title = true;
            props.title_placeholder = Some("Search settings".to_owned());
            // The opening setting is focused without the current-item marker; changing a value keeps the
            // selection where it is.
            props.focus_target = Some(current);
            props.preserve_selection = true;
            props.filter_threshold = 0.7;
            props.on_move = Some(Rc::new({
                let selected = selected.clone();
                move |option| selected.set(option.value)
            }));
            props.on_select = Some(Rc::new({
                let (weak, saving) = (weak.clone(), saving.clone());
                bind!(weak, |tui, option| {
                    if SETTINGS[option.value].is_theme() {
                        let back: Rc<dyn Fn()> = Rc::new(bind!(weak, |tui| show(&tui, Some("theme.name"))));
                        super::theme_list::show(&tui, Some(back));
                        return;
                    }
                    if SETTINGS[option.value].is_test() {
                        crate::features::attention::notify::test(&tui);
                        return;
                    }
                    if SETTINGS[option.value].is_mega_swarm_panel() {
                        super::mega_swarm::show(&tui);
                        return;
                    }
                    if SETTINGS[option.value].is_model_panel() {
                        super::model_roles::show(&tui);
                        return;
                    }
                    if let Some(target) = SETTINGS[option.value].model_target() {
                        let back_id = SETTINGS[option.value].id();
                        super::model_roles::pick(
                            &tui,
                            target,
                            Some(Rc::new(move |tui: &Tui| show(tui, Some(&back_id)))),
                        );
                        return;
                    }
                    change(&tui, &saving, option.value, 1);
                })
            }));
            props.bindings = vec![
                TuiCommand::inline("left", step(-1)).title("Previous value").group("Settings"),
                TuiCommand::inline("right", step(1)).title("Next value").group("Settings"),
            ];
            let (view, handle) = select(cx, props);
            selected.set(handle.selected().map_or(current, |option| option.value));
            refresh_on_change(&tui, Rc::downgrade(cx), move |tui| handle.set_options(options(tui)));
            view
        }, else opentui::prelude::View::new(&cx.app)),
        None,
        DialogOptions::default(),
    );
}

/// Calls `refresh` after each config change while the dialog of `cx` is open.
pub(crate) fn refresh_on_change(
    tui: &Tui,
    cx: Weak<opencode_tui_ui::dialog::DialogCx>,
    refresh: impl Fn(&Tui) + 'static,
) {
    if let Some(cx) = cx.upgrade() {
        let refresh: Rc<dyn Fn(&Tui)> = Rc::new(refresh);
        let first = refresh.clone();
        cx.on_close(tui.settings.subscribe(move |tui| first(tui)));
        let second = refresh;
        cx.on_close(tui.ro.subscribe(move |tui| second(tui)));
    }
}

pub fn install(tui: &Rc<Tui>) {
    let command = |id: &str, title: &str, slash: &str, run: fn(&Tui)| {
        TuiCommand::new(id, bind!(tui, |tui, _, _| run(&tui)))
            .bind(Bind::Off)
            .title(title)
            .group("System")
            .palette()
            .slash(slash)
    };
    let layer = KeymapLayer::global(vec![
        command("opencode.settings", "Open settings", "settings", |tui| show(tui, None))
            .suggested(opentui::keymap::Condition::Always),
        command("opencode.debug", "View debug info", "debug", super::debug::show),
        TuiCommand::new(
            "ro.mega_swarm",
            bind!(tui, |tui, _: Option<&str>, _: Option<&KeyEvent>| super::mega_swarm::show(&tui)),
        )
        .bind(Bind::Off)
        .title("Mega Swarm controls")
        .group("System")
        .palette()
        .slash("swarm"),
        TuiCommand::new(
            "ro.model_roles",
            bind!(tui, |tui, _: Option<&str>, _: Option<&KeyEvent>| super::model_roles::show(&tui)),
        )
        .bind(Bind::Off)
        .title("Models & subagents")
        .group("System")
        .palette()
        .slash("model-roles"),
        TuiCommand::new(
            "ro.modelmenu",
            bind!(tui, |tui, _: Option<&str>, _: Option<&KeyEvent>| super::model_menu::show(&tui)),
        )
        .bind(Bind::Off)
        .title("Model menu — temperature & system prompt")
        .group("Models")
        .palette()
        .slash("modelmenu"),
    ]);
    match tui.keymap.layer(layer) {
        Ok(disposer) => tui.settings.layers.borrow_mut().push(disposer),
        Err(error) => log::error!("settings keymap layer: {error}"),
    }
    crate::dialogs::notifications::install(tui);
    install_reload(tui);
}

/// Applies what the serial worker finished, and reloads `cli.json` after its directory changed, as
/// `ConfigProvider`'s watch does. A reload runs on the same worker as the writes, so it never lands out of order.
fn install_reload(tui: &Rc<Tui>) {
    tui.app.on_message(bind!(tui, |tui, _, loaded: &Loaded| {
        match loaded {
            Loaded::Written(result) => {
                match result {
                    Ok(info) => apply(&tui, info.clone()),
                    Err(error) => tui.toasts.error(error.clone()),
                }
                let done = tui.settings.done.borrow_mut().pop_front();
                if let Some(done) = done {
                    done(&tui);
                }
            }
            Loaded::Reloaded(info) => apply(&tui, info.clone()),
        }
    }));
    let live = &tui.settings;
    let (Some(config), Some(serial)) = (live.config.clone(), live.serial.clone()) else { return };
    let proxy = tui.app.proxy();
    let watch = config.clone().watch(move || {
        let (config, proxy) = (config.clone(), proxy.clone());
        serial.run(move || {
            if let Ok(info) = config.reload() {
                deliver(&proxy, Loaded::Reloaded(info));
            }
        });
    });
    *live.watch.borrow_mut() = watch;
}

/// A JSON number as JS writes it: whole numbers without a fraction.
fn number_value(number: f64) -> Value {
    if number.fract() == 0.0 && number.abs() < 9.0e15 {
        return Value::from(number as i64);
    }
    serde_json::Number::from_f64(number).map_or(Value::Null, Value::Number)
}

/// `String(value)` for the values settings hold.
fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "undefined".to_owned(),
        Value::Number(number) => number.as_f64().map_or_else(|| number.to_string(), number_to_string),
        other => other.to_string(),
    }
}
