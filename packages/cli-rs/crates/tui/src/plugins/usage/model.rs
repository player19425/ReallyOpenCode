//! Pure calculation, formatting, and configuration logic for the native usage plugin.
//!
//! This mirrors the TypeScript `opencode-tui-usage` plugin: the same math, formatting,
//! defaults, and English strings. Rendering, reactivity, timers, and file watching live
//! outside this module.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use opencode_api::generated::{
    AgentInfo, ModelCost, ModelInfo, ModelInfoLimit, SessionInfo, SessionInfoOutcome, SessionMessageAssistant,
    SessionMessageAssistantContentItem, SessionMessageAssistantToolState, SessionMessageCompaction, SessionMessageInfo,
    TokenUsageInfo, ToolContent,
};
use opencode_api::js::{is_whitespace, locale_compare, number_to_string, parse_number};
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;

// ---------------------------------------------------------------------------
// Strings
// ---------------------------------------------------------------------------

/// English/USD labels for the OpenCode sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiStrings {
    pub title: &'static str,
    pub no_data: &'static str,

    // Section 1 - Cache
    pub sec_cache: &'static str,
    pub hit: &'static str,
    pub hit_folded: &'static str,
    pub total_hit: &'static str,
    pub ttft: &'static str,
    pub sec_ttl: &'static str,

    // Section 2 - Context
    pub sec_context: &'static str,
    pub fill: &'static str,
    pub turns: &'static str,
    pub compacted: &'static str,
    pub ctx_system: &'static str,
    pub ctx_user: &'static str,
    pub ctx_assistant: &'static str,
    pub ctx_tool_call: &'static str,
    pub ctx_tool_result: &'static str,
    pub ctx_shell: &'static str,
    pub ctx_reasoning: &'static str,
    pub ctx_checkpoint: &'static str,
    pub ctx_other: &'static str,

    // Section 3 - Session Usage
    pub sec_usage: &'static str,
    pub read: &'static str,
    pub write: &'static str,
    pub miss: &'static str,
    pub out: &'static str,
    pub reasoning: &'static str,
    pub cost: &'static str,
    pub last_turn_cost: &'static str,
    pub saved: &'static str,

    // Section 4 - Model
    pub sec_model: &'static str,
    pub model: &'static str,
    pub provider: &'static str,
    pub rate: &'static str,
    pub tier_suffix: &'static str,

    // Section 5 - Tools
    pub sec_tools: &'static str,
    pub call_folded: &'static str,
    pub calls_folded: &'static str,

    // Section 6 - Skills
    pub sec_skills: &'static str,

    // Section 7 - Speed
    pub sec_speed: &'static str,
    pub now: &'static str,
    pub last_call: &'static str,
    pub avg: &'static str,
    pub trend: &'static str,
    pub streaming_idle: &'static str,

    // Section 8 - Subagents
    pub sec_agents: &'static str,

    // Units
    pub tok: &'static str,
}

pub const STRINGS: UiStrings = UiStrings {
    title: "Usage",
    no_data: "Waiting for usage data...",

    sec_cache: "Cache",
    hit: "Hit",
    hit_folded: "hit",
    total_hit: "Total Hit:",
    ttft: "TTFT:",
    sec_ttl: "TTL:",

    sec_context: "Context",
    fill: "Fill:",
    turns: "Turns:",
    compacted: "Compacted",
    ctx_system: "System",
    ctx_user: "User",
    ctx_assistant: "Assistant",
    ctx_tool_call: "Tool calls",
    ctx_tool_result: "Tool out",
    ctx_shell: "Shell",
    ctx_reasoning: "Reasoning",
    ctx_checkpoint: "Checkpoint",
    ctx_other: "Other",

    sec_usage: "Root session",
    read: "↻ Cached input:",
    write: "+ Cache writes:",
    miss: "↑ Input:",
    out: "↓ Output:",
    reasoning: "∑ Reasoning:",
    cost: "Cost:",
    last_turn_cost: "Last prompt:",
    saved: "Saved (est.):",

    sec_model: "Model",
    model: "Model:",
    provider: "Provider:",
    rate: "Rate:",
    tier_suffix: " >200K",

    sec_tools: "Tools",
    call_folded: "call",
    calls_folded: "calls",

    sec_skills: "Skills",

    sec_speed: "Speed",
    now: "Now:",
    last_call: "Last:",
    avg: "Avg:",
    trend: "Trend:",
    streaming_idle: "·",

    sec_agents: "Subagents",

    tok: "tok",
};

pub fn get_ui_strings() -> &'static UiStrings {
    &STRINGS
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SectionKey {
    Cache,
    Context,
    Usage,
    Model,
    Tools,
    Skills,
    Speed,
    Agents,
}

pub const SECTION_KEYS: [SectionKey; 8] = [
    SectionKey::Cache,
    SectionKey::Context,
    SectionKey::Usage,
    SectionKey::Model,
    SectionKey::Tools,
    SectionKey::Skills,
    SectionKey::Speed,
    SectionKey::Agents,
];

impl SectionKey {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cache => "cache",
            Self::Context => "context",
            Self::Usage => "usage",
            Self::Model => "model",
            Self::Tools => "tools",
            Self::Skills => "skills",
            Self::Speed => "speed",
            Self::Agents => "agents",
        }
    }
}

/// Section visibility (existence). Distinct from fold state in plugin storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SectionVisibility {
    pub cache: bool,
    pub context: bool,
    pub usage: bool,
    pub model: bool,
    pub tools: bool,
    pub skills: bool,
    pub speed: bool,
    pub agents: bool,
}

pub const DEFAULT_SECTIONS: SectionVisibility = SectionVisibility {
    cache: true,
    context: true,
    usage: true,
    model: true,
    tools: true,
    skills: true,
    speed: true,
    agents: true,
};

impl Default for SectionVisibility {
    fn default() -> Self {
        DEFAULT_SECTIONS
    }
}

impl SectionVisibility {
    pub fn get(&self, key: SectionKey) -> bool {
        match key {
            SectionKey::Cache => self.cache,
            SectionKey::Context => self.context,
            SectionKey::Usage => self.usage,
            SectionKey::Model => self.model,
            SectionKey::Tools => self.tools,
            SectionKey::Skills => self.skills,
            SectionKey::Speed => self.speed,
            SectionKey::Agents => self.agents,
        }
    }

    pub fn set(&mut self, key: SectionKey, value: bool) {
        match key {
            SectionKey::Cache => self.cache = value,
            SectionKey::Context => self.context = value,
            SectionKey::Usage => self.usage = value,
            SectionKey::Model => self.model = value,
            SectionKey::Tools => self.tools = value,
            SectionKey::Skills => self.skills = value,
            SectionKey::Speed => self.speed = value,
            SectionKey::Agents => self.agents = value,
        }
    }
}

/// Per-sub-agent detail columns shown in the Subagents panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentDetailConfig {
    /// Show per-sub-agent token speed (tok/s). Default true.
    pub speed: bool,
    /// Show the abbreviated child Session ID when space permits. Default true.
    pub session_id: bool,
}

pub const DEFAULT_AGENT_DETAIL: AgentDetailConfig = AgentDetailConfig { speed: true, session_id: true };

impl Default for AgentDetailConfig {
    fn default() -> Self {
        DEFAULT_AGENT_DETAIL
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentPopupStyle {
    Plain,
    Contrast,
    Border,
    ContrastBorder,
}

impl AgentPopupStyle {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "plain" => Some(Self::Plain),
            "contrast" => Some(Self::Contrast),
            "border" => Some(Self::Border),
            "contrast-border" => Some(Self::ContrastBorder),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Contrast => "contrast",
            Self::Border => "border",
            Self::ContrastBorder => "contrast-border",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarPosition {
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextBreakdownConfig {
    pub enable: bool,
    pub show_size: bool,
    pub show_percent: bool,
}

impl Default for ContextBreakdownConfig {
    fn default() -> Self {
        Self { enable: true, show_size: true, show_percent: true }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayConfig {
    /// Outer panel border. Default true.
    pub panel_border: bool,
    /// Position relative to OpenCode's built-in sidebar sections. Default top.
    pub sidebar_position: SidebarPosition,
    /// Context role breakdown visibility and columns.
    pub context_breakdown: ContextBreakdownConfig,
    /// Per-section visibility (existence).
    pub sections: SectionVisibility,
    /// Per-sub-agent detail columns shown in the Subagents panel.
    pub agent_detail: AgentDetailConfig,
    /// Appearance of Subagents tooltips and the context menu.
    pub agent_popup_style: AgentPopupStyle,
    /// Maximum sub-agent indentation depth. Default five; None means unlimited; zero gives a flat list.
    pub subagent_max_depth: Option<i64>,
    /// Minimum milliseconds between heavy stat recomputes. Zero disables throttling. Default 250.
    pub update_throttle_ms: f64,
}

pub const DEFAULT_DISPLAY: DisplayConfig = DisplayConfig {
    panel_border: true,
    sidebar_position: SidebarPosition::Top,
    context_breakdown: ContextBreakdownConfig { enable: true, show_size: true, show_percent: true },
    sections: DEFAULT_SECTIONS,
    agent_detail: DEFAULT_AGENT_DETAIL,
    agent_popup_style: AgentPopupStyle::ContrastBorder,
    subagent_max_depth: Some(DEFAULT_SUBAGENT_MAX_DEPTH),
    update_throttle_ms: 250.0,
};

impl Default for DisplayConfig {
    fn default() -> Self {
        DEFAULT_DISPLAY
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CacheTTLConfig {
    pub enabled: bool,
    /// TTL per provider (or provider:model). Values like "5m", "1h", "30s".
    pub providers: HashMap<String, String>,
}

impl Default for CacheTTLConfig {
    fn default() -> Self {
        Self { enabled: true, providers: HashMap::new() }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PluginConfig {
    /// Estimate tokens instead of measuring bytes. Default true.
    pub estimate_tokens: bool,
    /// Resolved Context mode, including the deprecated Context-only preference.
    pub context_estimate_tokens: bool,
    pub cost: CostDisplayConfig,
    pub display: DisplayConfig,
    pub cache_ttl: CacheTTLConfig,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            estimate_tokens: true,
            context_estimate_tokens: true,
            cost: DEFAULT_COST_DISPLAY,
            display: DEFAULT_DISPLAY,
            cache_ttl: CacheTTLConfig::default(),
        }
    }
}

pub fn normalize_sections(raw: &Value) -> SectionVisibility {
    let mut sections = DEFAULT_SECTIONS;
    let Some(object) = raw.as_object() else {
        return sections;
    };
    for key in SECTION_KEYS {
        if let Some(value) = object.get(key.as_str()).and_then(Value::as_bool) {
            sections.set(key, value);
        }
    }
    sections
}

pub fn normalize_display_config(raw: &Value) -> DisplayConfig {
    let mut display = DEFAULT_DISPLAY;
    let Some(object) = raw.as_object() else {
        return display;
    };
    if let Some(value) = object.get("panelBorder").and_then(Value::as_bool) {
        display.panel_border = value;
    }
    if let Some(value) = object.get("sidebarPosition").and_then(Value::as_str) {
        match value {
            "top" => display.sidebar_position = SidebarPosition::Top,
            "bottom" => display.sidebar_position = SidebarPosition::Bottom,
            _ => {}
        }
    }
    if let Some(style) = object.get("agentPopupStyle").and_then(Value::as_str).and_then(AgentPopupStyle::parse) {
        display.agent_popup_style = style;
    }
    if let Some(value) = object.get("contextBreakdownEstimate").and_then(Value::as_bool) {
        display.context_breakdown.enable = value;
    }
    if let Some(breakdown) = object.get("contextBreakdown").and_then(Value::as_object) {
        if let Some(value) = breakdown.get("enable").and_then(Value::as_bool) {
            display.context_breakdown.enable = value;
        }
        if let Some(value) = breakdown.get("showSize").and_then(Value::as_bool) {
            display.context_breakdown.show_size = value;
        }
        if let Some(value) = breakdown.get("showPercent").and_then(Value::as_bool) {
            display.context_breakdown.show_percent = value;
        }
    }
    display.sections = normalize_sections(object.get("sections").unwrap_or(&Value::Null));
    if let Some(value) = object.get("subagentMaxDepth") {
        if value.is_null() {
            display.subagent_max_depth = None;
        } else if let Some(number) = value.as_f64() {
            if is_safe_integer(number) {
                display.subagent_max_depth = if number < 0.0 { None } else { Some(number as i64) };
            }
        }
    }
    if let Some(number) = object.get("updateThrottleMs").and_then(Value::as_f64) {
        if number.is_finite() {
            display.update_throttle_ms = js_round(number).max(0.0);
        }
    }
    if let Some(detail) = object.get("agentDetail").and_then(Value::as_object) {
        if let Some(value) = detail.get("speed").and_then(Value::as_bool) {
            display.agent_detail.speed = value;
        }
        if let Some(value) = detail.get("sessionID").and_then(Value::as_bool) {
            display.agent_detail.session_id = value;
        }
    }
    display
}

pub fn normalize_cache_ttl_config(raw: &Value) -> CacheTTLConfig {
    let mut config = CacheTTLConfig::default();
    let Some(object) = raw.as_object() else {
        return config;
    };
    if let Some(value) = object.get("enabled").and_then(Value::as_bool) {
        config.enabled = value;
    }
    if let Some(providers) = object.get("providers").and_then(Value::as_object) {
        for (key, value) in providers {
            if let Some(text) = value.as_str() {
                config.providers.insert(key.clone(), text.to_owned());
            }
        }
    }
    config
}

const TIME_UNITS: [(&str, f64); 12] = [
    ("s", 1000.0),
    ("sec", 1000.0),
    ("second", 1000.0),
    ("seconds", 1000.0),
    ("m", 60_000.0),
    ("min", 60_000.0),
    ("minute", 60_000.0),
    ("minutes", 60_000.0),
    ("h", 3_600_000.0),
    ("hr", 3_600_000.0),
    ("hour", 3_600_000.0),
    ("hours", 3_600_000.0),
];

pub fn parse_duration(raw: &str) -> Option<f64> {
    let text = raw.trim_matches(is_whitespace);
    if let Some((value, unit)) = parse_duration_pattern(text) {
        let multiplier = TIME_UNITS.iter().find(|(name, _)| *name == unit).map(|(_, multiplier)| *multiplier);
        if let Some(multiplier) = multiplier {
            if value.is_finite() && value > 0.0 {
                return Some((value * multiplier).floor());
            }
        }
        return None;
    }
    // Unitless value: interpreted as seconds.
    let number = parse_number(text)?;
    if number.is_finite() && number > 0.0 { Some(number.floor() * 1000.0) } else { None }
}

fn parse_duration_pattern(text: &str) -> Option<(f64, String)> {
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < chars.len() && chars[index].is_ascii_digit() {
        index += 1;
    }
    if index == 0 {
        return None;
    }
    if index < chars.len() && chars[index] == '.' {
        index += 1;
        let fraction = index;
        while index < chars.len() && chars[index].is_ascii_digit() {
            index += 1;
        }
        if index == fraction {
            return None;
        }
    }
    let value: String = chars[..index].iter().copied().collect();
    while index < chars.len() && is_whitespace(chars[index]) {
        index += 1;
    }
    let unit_start = index;
    while index < chars.len() && chars[index].is_ascii_alphabetic() {
        index += 1;
    }
    if index == unit_start || index != chars.len() {
        return None;
    }
    let unit: String = chars[unit_start..].iter().copied().collect::<String>().to_ascii_lowercase();
    let value = value.parse::<f64>().ok()?;
    Some((value, unit))
}

pub fn normalize_plugin_config(raw: &Value) -> PluginConfig {
    let object = raw.as_object();
    let display_object = object.and_then(|object| object.get("display")).and_then(Value::as_object);
    let explicit_estimate = object.and_then(|object| object.get("estimateTokens")).and_then(Value::as_bool);
    let legacy_estimate =
        display_object.and_then(|display| display.get("contextBreakdownTokens")).and_then(Value::as_bool);
    let null = Value::Null;
    let cost_raw = object.and_then(|object| object.get("cost")).unwrap_or(&null);
    let display_raw = object.and_then(|object| object.get("display")).unwrap_or(&null);
    let cache_raw = object.and_then(|object| object.get("cacheTTL")).unwrap_or(&null);
    PluginConfig {
        estimate_tokens: explicit_estimate.unwrap_or(true),
        context_estimate_tokens: explicit_estimate.or(legacy_estimate).unwrap_or(true),
        cost: normalize_cost_display(cost_raw),
        display: normalize_display_config(display_raw),
        cache_ttl: normalize_cache_ttl_config(cache_raw),
    }
}

/// Normalize OpenCode's per-plugin options when they select inline configuration.
/// Empty, non-object, and array values return None so callers retain the file configuration path.
pub fn resolve_inline_plugin_config(options: &Value) -> Option<PluginConfig> {
    let object = options.as_object()?;
    if object.is_empty() {
        return None;
    }
    Some(normalize_plugin_config(options))
}

pub fn parse_plugin_config(text: &str) -> Result<PluginConfig, String> {
    let value = opencode_local::jsonc::parse(text)
        .ok_or_else(|| "Could not parse plugin configuration: invalid JSONC".to_owned())?;
    Ok(normalize_plugin_config(&value))
}

// ---------------------------------------------------------------------------
// Formatting primitives
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CostDisplayConfig {
    /// Decimal places for cost amounts. Default 2.
    pub decimals: u32,
    /// Smallest amount rendered as a number; below this shows `<$min`. Default 0.01.
    pub min_display: f64,
}

pub const DEFAULT_COST_DISPLAY: CostDisplayConfig = CostDisplayConfig { decimals: 2, min_display: 0.01 };

impl Default for CostDisplayConfig {
    fn default() -> Self {
        DEFAULT_COST_DISPLAY
    }
}

pub fn normalize_cost_display(raw: &Value) -> CostDisplayConfig {
    let mut config = DEFAULT_COST_DISPLAY;
    let Some(object) = raw.as_object() else {
        return config;
    };
    if let Some(number) = object.get("decimals").and_then(Value::as_f64) {
        if number >= 0.0 && number.is_finite() {
            config.decimals = number.floor().min(100.0) as u32;
        }
    }
    if let Some(number) = object.get("minDisplay").and_then(Value::as_f64) {
        if number > 0.0 && number.is_finite() {
            config.min_display = number;
        }
    }
    config
}

pub(crate) fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

fn is_safe_integer(value: f64) -> bool {
    value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0
}

/// JavaScript `Number.prototype.toFixed(decimals)`.
fn to_fixed(value: f64, decimals: u32) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    if value.abs() >= 1e21 {
        return number_to_string(value);
    }
    let negative = value < 0.0;
    let magnitude = value.abs();
    let sign = if negative { "-" } else { "" };
    let digits_after = decimals as usize;
    if magnitude == 0.0 {
        if digits_after == 0 {
            return "0".to_owned();
        }
        return format!("0.{}", "0".repeat(digits_after));
    }
    // Only `digits_after + 1` fractional digits matter for the half-up decision; a small guard suffix
    // separates the true binary value from a decimal tie without formatting the 800-digit expansion on
    // every call. The wide path remains as a fallback for values that land exactly on the boundary.
    let guard = 6usize;
    let mut precision = digits_after + guard;
    let (mut bytes, keep) = loop {
        let exact = format!("{:.*}", precision, magnitude);
        let (int_part, frac_part) = exact.split_once('.').unwrap_or((exact.as_str(), ""));
        if digits_after + 2 > frac_part.len() && precision < 900 {
            precision += 16;
            continue;
        }
        let keep = int_part.len() + digits_after;
        let mut bytes: Vec<u8> = Vec::with_capacity(int_part.len() + frac_part.len() + 2);
        bytes.extend_from_slice(int_part.as_bytes());
        bytes.extend_from_slice(frac_part.as_bytes());
        // A discarded digit 5 followed only by zeros may be a decimal tie rounded up by the guard precision;
        // fall back to the exact wide expansion so values like 1.005 round down as JavaScript's toFixed does.
        let ambiguous = precision < 800
            && keep < bytes.len()
            && bytes[keep] == b'5'
            && bytes[keep + 1..].iter().all(|byte| *byte == b'0');
        if ambiguous {
            precision = 800;
            continue;
        }
        break (bytes, keep);
    };
    let mut carry = false;
    if keep < bytes.len() && bytes[keep] >= b'5' {
        carry = true;
        let mut index = keep;
        while carry && index > 0 {
            index -= 1;
            if bytes[index] == b'9' {
                bytes[index] = b'0';
            } else {
                bytes[index] += 1;
                carry = false;
            }
        }
    }
    if carry {
        bytes.insert(0, b'1');
    }
    let total = if carry { keep + 1 } else { keep };
    bytes.truncate(total);
    let text = String::from_utf8(bytes).unwrap_or_default();
    let int_length = total - digits_after;
    let (integer, fraction) = text.split_at(int_length);
    if digits_after == 0 { format!("{sign}{integer}") } else { format!("{sign}{integer}.{fraction}") }
}

/// Formats API-reported USD cost: `<$min` below the floor, and an empty string for zero
/// unless `show_zero` asks for a zero amount at the configured precision.
pub fn format_cost(amount: f64, show_zero: bool, config: &CostDisplayConfig) -> String {
    if amount == 0.0 && show_zero {
        return format!("${}", to_fixed(amount, config.decimals));
    }
    if !(amount > 0.0) {
        return String::new();
    }
    if amount < config.min_display {
        return format!("<${}", number_to_string(config.min_display));
    }
    format!("${}", to_fixed(amount, config.decimals))
}

/// Formats a derived USD cost estimate.
pub fn format_estimated_cost(amount: f64, config: &CostDisplayConfig) -> String {
    let value = format_cost(amount, false, config);
    if value.is_empty() { String::new() } else { format!("~{value}") }
}

/// Per-million USD rate formatter, e.g. `$3.00`.
pub fn format_rate(per_million: f64, _config: &CostDisplayConfig) -> String {
    format!("${}", to_fixed(per_million, 2))
}

pub fn format_token_count(n: f64) -> String {
    let rounded = js_round(n);
    if !rounded.is_finite() {
        return number_to_string(rounded);
    }
    if rounded == 0.0 {
        return "0".to_owned();
    }
    let negative = rounded < 0.0;
    let digits = format!("{:.0}", rounded.abs());
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    if negative { format!("-{out}") } else { out }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextParts {
    pub value: String,
    pub suffix: String,
}

impl TextParts {
    pub fn full(&self) -> String {
        format!("{}{}", self.value, self.suffix)
    }
}

pub fn format_token_count_compact_parts(n: f64) -> TextParts {
    if n >= 1_000_000.0 {
        let value = to_fixed(n / 1_000_000.0, 1);
        let value = value.strip_suffix(".0").unwrap_or(&value).to_owned();
        return TextParts { value, suffix: "M".to_owned() };
    }
    if n >= 1_000.0 {
        let value = to_fixed(n / 1_000.0, 1);
        let value = value.strip_suffix(".0").unwrap_or(&value).to_owned();
        return TextParts { value, suffix: "K".to_owned() };
    }
    TextParts { value: number_to_string(js_round(n)), suffix: String::new() }
}

pub fn format_token_count_compact(n: f64) -> String {
    format_token_count_compact_parts(n).full()
}

/// deltaPercent: change in hit % points. (0 -> "-").
pub fn format_trend_label(delta_percent: f64) -> String {
    let t = delta_percent;
    let arrow = if t > 0.0 {
        "↑"
    } else if t < 0.0 {
        "↓"
    } else {
        "-"
    };
    if t != 0.0 { format!("{arrow}{}%", to_fixed(t.abs(), 1)) } else { arrow.to_owned() }
}

/// One decimal place, e.g. 98.8%
pub fn format_percent_one_decimal(percent_0_to_100: f64) -> String {
    let floored = (percent_0_to_100 * 10.0).floor() / 10.0;
    format!("{}%", to_fixed(floored, 1))
}

pub fn format_ratio_as_percent(ratio_0_to_1: f64) -> String {
    format_percent_one_decimal(ratio_0_to_1 * 100.0)
}

/// Block chars only - wrap with `[` `]` in UI.
pub fn format_hit_bar(ratio: f64, width: usize) -> String {
    let raw = js_round(ratio * width as f64);
    if raw.is_nan() {
        return String::new();
    }
    let filled = raw.min(width as f64).max(0.0) as usize;
    let empty = width.saturating_sub(filled);
    format!("{}{}", "█".repeat(filled), "░".repeat(empty))
}

pub const DEFAULT_HIT_BAR_WIDTH: usize = 16;

pub fn format_hit_bar_default_width(ratio: f64) -> String {
    format_hit_bar(ratio, DEFAULT_HIT_BAR_WIDTH)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextUnit {
    Bytes,
    Tokens,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextSize {
    pub value: f64,
    pub unit: TextUnit,
}

/// Keep size suffixes separate so the TUI can style them and still measure the text.
pub fn format_text_size(size: Option<TextSize>, qualifier: &str) -> TextParts {
    let Some(size) = size else {
        return TextParts { value: "—".to_owned(), suffix: String::new() };
    };
    if size.unit == TextUnit::Tokens {
        let parts = format_token_count_compact_parts(size.value);
        return TextParts { value: format!("~{}", parts.value), suffix: parts.suffix };
    }
    let (value, unit) = format_byte_size_parts(size.value, qualifier == "≥");
    TextParts { value: format!("{qualifier}{value}"), suffix: format!(" {unit}") }
}

fn format_byte_size_parts(bytes: f64, lower_bound: bool) -> (String, &'static str) {
    if bytes < 1024.0 {
        return (number_to_string(bytes), "B");
    }
    let kib = bytes / 1024.0;
    let scale = if kib < 10.0 { 10.0 } else { 1.0 };
    let rounding = if lower_bound { f64::floor } else { js_round };
    (number_to_string(rounding(kib * scale) / scale), "KiB")
}

pub fn format_elapsed(ms: f64) -> String {
    if ms <= 0.0 {
        return "0s".to_owned();
    }
    let total_seconds = (ms / 1000.0).floor();
    let hours = (total_seconds / 3600.0).floor();
    let minutes = ((total_seconds % 3600.0) / 60.0).floor();
    let seconds = total_seconds % 60.0;
    if hours > 0.0 {
        format!("{}h {}m", number_to_string(hours), number_to_string(minutes))
    } else if minutes > 0.0 {
        format!("{}m {}s", number_to_string(minutes), number_to_string(seconds))
    } else {
        format!("{}s", number_to_string(seconds))
    }
}

pub fn format_model_limits(limit: &ModelInfoLimit) -> String {
    let mut out = format!("↔{}", format_token_count_compact_parts(limit.context as f64).full());
    if let Some(input) = limit.input.filter(|input| *input != 0) {
        out.push_str(&format!(" ↑{}", format_token_count_compact_parts(input as f64).full()));
    }
    out.push_str(&format!(" ↓{}", format_token_count_compact_parts(limit.output as f64).full()));
    out
}

// ---------------------------------------------------------------------------
// Layout and display primitives
// ---------------------------------------------------------------------------

/// OpenCode V2 session sidebar width.
pub const OPENCODE_SIDEBAR_WIDTH: i64 = 42;
pub const OPENCODE_SIDEBAR_PADDING: i64 = 2;
pub const OPENCODE_SIDEBAR_SLOT_INSET: i64 = 1;
pub const DEFAULT_PANEL_WIDTH: i64 =
    OPENCODE_SIDEBAR_WIDTH - 2 * OPENCODE_SIDEBAR_PADDING - OPENCODE_SIDEBAR_SLOT_INSET;
pub const PANEL_BORDER_WIDTH: i64 = 1;
pub const PANEL_HORIZONTAL_PADDING: i64 = 1;
pub const PANEL_GUTTER: i64 = 2 * (PANEL_BORDER_WIDTH + PANEL_HORIZONTAL_PADDING);
pub const HEADER_PREFIX: i64 = 2;

pub const HIT_LABEL_GAP: i64 = 1;
pub const HIT_BAR_BRACKETS: i64 = 2;
pub const HIT_BAR_GAP: i64 = 1;
pub const HIT_PCT_FIXED_WIDTH: i64 = 5;

pub fn char_columns(c: char) -> i64 {
    let code = c as u32;
    if code < 0x20 {
        return 0;
    }
    if code < 0x7f {
        return 1;
    }
    if code < 0xa0 {
        return 0;
    }
    if (0x1100..=0x115f).contains(&code)
        || (0x2e80..=0xa4cf).contains(&code)
        || (0xac00..=0xd7a3).contains(&code)
        || (0xf900..=0xfaff).contains(&code)
        || (0xfe10..=0xfe6f).contains(&code)
        || (0xff01..=0xff60).contains(&code)
        || (0xffe0..=0xffe6).contains(&code)
        || (0x1f300..=0x1f64f).contains(&code)
        || (0x20000..=0x3fffd).contains(&code)
    {
        return 2;
    }
    1
}

pub fn visual_width(s: &str) -> i64 {
    s.chars().map(char_columns).sum()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    Start,
    End,
}

pub fn fit_visual_label(
    s: &str,
    max_cols: i64,
    keep: Keep,
    min_retained_graphemes: usize,
    measure: &dyn Fn(&str) -> i64,
) -> Option<String> {
    if s.is_empty() || measure(s) <= max_cols {
        return Some(s.to_owned());
    }
    let ellipsis = "…";
    let budget = max_cols - measure(ellipsis);
    if budget < 0 {
        return None;
    }
    if budget == 0 && min_retained_graphemes == 0 {
        return Some(ellipsis.to_owned());
    }
    let boundaries: Vec<usize> = s.grapheme_indices(true).map(|(index, _)| index).collect();
    let retained = |count: usize| -> &str { retained_slice(s, &boundaries, count, keep) };
    if min_retained_graphemes >= boundaries.len() || measure(retained(min_retained_graphemes)) > budget {
        return None;
    }
    let mut left = min_retained_graphemes;
    let mut right = boundaries.len();
    while left + 1 < right {
        let middle = (left + right) / 2;
        if measure(retained(middle)) <= budget {
            left = middle;
        } else {
            right = middle;
        }
    }
    let text = retained(left);
    match keep {
        Keep::Start => Some(format!("{text}{ellipsis}")),
        Keep::End => Some(format!("{ellipsis}{text}")),
    }
}

fn retained_slice<'a>(s: &'a str, boundaries: &[usize], count: usize, keep: Keep) -> &'a str {
    match keep {
        Keep::Start => {
            let end = if count >= boundaries.len() { s.len() } else { boundaries[count] };
            &s[..end]
        }
        Keep::End => {
            if count == 0 {
                return "";
            }
            if count == boundaries.len() {
                return s;
            }
            if count > boundaries.len() {
                return "";
            }
            &s[boundaries[boundaries.len() - count]..]
        }
    }
}

pub fn fit_visual_label_visual(s: &str, max_cols: i64, keep: Keep, min_retained_graphemes: usize) -> Option<String> {
    if s.is_empty() || visual_width(s) <= max_cols {
        return Some(s.to_owned());
    }
    let ellipsis = "…";
    let budget = max_cols - visual_width(ellipsis);
    if budget < 0 {
        return None;
    }
    if budget == 0 && min_retained_graphemes == 0 {
        return Some(ellipsis.to_owned());
    }
    // One prefix-width table avoids allocating and rescanning a probe string per binary-search step.
    let mut boundaries = Vec::new();
    let mut widths = Vec::new();
    let mut total = 0i64;
    for (index, grapheme) in s.grapheme_indices(true) {
        boundaries.push(index);
        widths.push(total);
        total += visual_width(grapheme);
    }
    let count = boundaries.len();
    let retained_width = |retained: usize| -> i64 {
        match keep {
            Keep::Start => {
                if retained >= count {
                    total
                } else {
                    widths[retained]
                }
            }
            Keep::End => {
                if retained >= count {
                    total
                } else if retained == 0 {
                    0
                } else {
                    total - widths[count - retained]
                }
            }
        }
    };
    if min_retained_graphemes >= count || retained_width(min_retained_graphemes) > budget {
        return None;
    }
    let mut left = min_retained_graphemes;
    let mut right = count;
    while left + 1 < right {
        let middle = (left + right) / 2;
        if retained_width(middle) <= budget {
            left = middle;
        } else {
            right = middle;
        }
    }
    let text = retained_slice(s, &boundaries, left, keep);
    match keep {
        Keep::Start => Some(format!("{text}{ellipsis}")),
        Keep::End => Some(format!("{ellipsis}{text}")),
    }
}

pub fn truncate_visual(s: &str, max_cols: i64) -> String {
    fit_visual_label_visual(s, max_cols, Keep::Start, 0).unwrap_or_else(|| "…".to_owned())
}

pub fn fit_row_label(label: &str, value: &str, row_width: i64) -> String {
    truncate_visual(label, (row_width - visual_width(value) - 1).max(1))
}

pub fn column_width(values: &[String]) -> i64 {
    values.iter().map(|value| visual_width(value)).max().unwrap_or(0)
}

pub fn column_padding(value: &str, width: i64) -> String {
    " ".repeat((width - visual_width(value)).max(0) as usize)
}

pub fn detail_name_column(name: &str, row_width: i64, count_width: i64, size_width: i64) -> String {
    let width = (row_width - count_width - size_width - 2).max(1);
    let label = truncate_visual(name, width);
    let padding = column_padding(&label, width);
    format!("{label} {padding}")
}

pub fn compute_hit_bar_width(hit_label: &str, row_width: i64, trend_text: &str, show_trend: bool) -> i64 {
    let trend_space = if show_trend { HIT_LABEL_GAP + visual_width(trend_text) } else { 0 };
    let overhead =
        visual_width(hit_label) + HIT_LABEL_GAP + HIT_BAR_BRACKETS + HIT_BAR_GAP + HIT_PCT_FIXED_WIDTH + trend_space;
    (row_width - overhead).max(3)
}

pub fn metric_row_gap(label: &str, value: &str, row_width: i64) -> String {
    " ".repeat((row_width - visual_width(label) - visual_width(value)).max(1) as usize)
}

pub fn justify_row(label: &str, value: &str, row_width: i64) -> String {
    format!("{}{}{}", label, metric_row_gap(label, value, row_width), value)
}

pub fn sep_after_prefix(prefix: &str, row_width: i64) -> String {
    let rest = (row_width - visual_width(prefix)).max(1);
    "─".repeat(rest as usize)
}

pub fn separator_line(width: i64) -> String {
    "─".repeat(width.max(0) as usize)
}

pub fn pad_before_title_summary(panel_width: i64, gutter: i64, title_width: i64, summary_width: i64) -> usize {
    (panel_width - gutter - HEADER_PREFIX - title_width - summary_width).max(1) as usize
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayValue {
    pub value: String,
    pub suffix: String,
    pub trailing_padding: String,
}

impl DisplayValue {
    pub fn text(&self) -> String {
        format!("{}{}{}", self.value, self.suffix, self.trailing_padding)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteKey {
    Primary,
    Text,
    Muted,
    Success,
    Warning,
    Error,
    Running,
    Border,
}

impl PaletteKey {
    pub fn token(self) -> &'static str {
        match self {
            Self::Primary => "text.base",
            Self::Text => "text.base",
            Self::Muted => "text.muted",
            Self::Success => "text.feedback.success.base",
            Self::Warning => "text.feedback.warning.base",
            Self::Error => "text.feedback.error.base",
            Self::Running => "text.feedback.success.base",
            Self::Border => "border.base",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ink {
    Token(PaletteKey),
    Hex(String),
}

impl Ink {
    pub fn token(key: PaletteKey) -> Self {
        Self::Token(key)
    }

    pub fn hex(value: impl Into<String>) -> Self {
        Self::Hex(value.into())
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Token(key) => key.token(),
            Self::Hex(value) => value,
        }
    }

    pub fn palette_key(&self) -> Option<PaletteKey> {
        match self {
            Self::Token(key) => Some(*key),
            Self::Hex(_) => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SummaryPart {
    Text { text: String, color: Ink },
    Spinner { color: Ink },
}

impl SummaryPart {
    pub fn text(text: impl Into<String>, color: Ink) -> Self {
        Self::Text { text: text.into(), color }
    }

    pub fn spinner(color: Ink) -> Self {
        Self::Spinner { color }
    }

    pub fn plain_text(&self) -> String {
        match self {
            Self::Text { text, .. } => text.clone(),
            Self::Spinner { .. } => "⠋".to_owned(),
        }
    }

    pub fn color(&self) -> &Ink {
        match self {
            Self::Text { color, .. } | Self::Spinner { color } => color,
        }
    }
}

pub const SPINNER_PLACEHOLDER: &str = "⠋";

/// Plain text with the same terminal width as the rendered summary.
pub fn summary_text(summary: &[SummaryPart]) -> String {
    summary
        .iter()
        .map(|part| match part {
            SummaryPart::Text { text, .. } => text.as_str(),
            SummaryPart::Spinner { .. } => SPINNER_PLACEHOLDER,
        })
        .collect()
}

pub fn summary_width(summary: &[SummaryPart]) -> i64 {
    visual_width(&summary_text(summary))
}

/// Joins the present groups with a ` · ` separator.
pub fn join_summary(groups: Vec<Option<Vec<SummaryPart>>>, separator: Ink) -> Vec<SummaryPart> {
    let present: Vec<Vec<SummaryPart>> =
        groups.into_iter().filter_map(|group| group.filter(|parts| !parts.is_empty())).collect();
    let mut out = Vec::new();
    for (index, group) in present.into_iter().enumerate() {
        if index > 0 {
            out.push(SummaryPart::text(" · ", separator.clone()));
        }
        out.extend(group);
    }
    out
}

fn join_muted(groups: Vec<Option<Vec<SummaryPart>>>) -> Vec<SummaryPart> {
    join_summary(groups, Ink::token(PaletteKey::Muted))
}

// ---------------------------------------------------------------------------
// Model formatting
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelFamilyId {
    Claude,
    DeepSeek,
    OpenAi,
    Gemini,
    Qwen,
    Glm,
    Kimi,
    Minimax,
    Grok,
    Mimo,
    Meta,
    Mistral,
}

impl ModelFamilyId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::DeepSeek => "deepseek",
            Self::OpenAi => "openai",
            Self::Gemini => "gemini",
            Self::Qwen => "qwen",
            Self::Glm => "glm",
            Self::Kimi => "kimi",
            Self::Minimax => "minimax",
            Self::Grok => "grok",
            Self::Mimo => "mimo",
            Self::Meta => "meta",
            Self::Mistral => "mistral",
        }
    }

    pub fn brand_hex(self) -> &'static str {
        match self {
            Self::Claude => "#D4A574",
            Self::DeepSeek => "#4D6BFE",
            Self::OpenAi => "#10A37F",
            Self::Gemini => "#5B8DEF",
            Self::Qwen => "#6157E5",
            Self::Glm => "#2F67F6",
            Self::Kimi => "#5B8FF9",
            Self::Minimax => "#FF6B35",
            Self::Grok => "#A8ADB8",
            Self::Mimo => "#7C6FE8",
            Self::Meta => "#0668E1",
            Self::Mistral => "#FF8200",
        }
    }
}

const UNKNOWN_BRAND_HEX: [&str; 4] = ["#8B9DAF", "#9CAF8B", "#A89BBF", "#B0A080"];
pub const MIN_RETAINED_MODEL_GRAPHEMES: usize = 5;

pub fn short_model_name(model_id: &str) -> String {
    model_id.rsplit('/').next().unwrap_or(model_id).to_owned()
}

fn strip_date_tail(name: &str, require_20: bool) -> String {
    if let Some((head, tail)) = name.rsplit_once('-') {
        let bytes = tail.as_bytes();
        let all_digits = !bytes.is_empty() && bytes.iter().all(|byte| byte.is_ascii_digit());
        if all_digits {
            if require_20 {
                if bytes.len() >= 8 && tail.starts_with("20") {
                    return head.to_owned();
                }
            } else if bytes.len() == 8 {
                return head.to_owned();
            }
        }
    }
    name.to_owned()
}

pub fn strip_model_date_suffix(name: &str) -> String {
    strip_date_tail(&strip_date_tail(name, true), false)
}

pub fn display_model_name(model_id: &str) -> String {
    let name = short_model_name(model_id);
    if name.is_empty() {
        return String::new();
    }
    strip_model_date_suffix(&name)
}

pub fn display_variant(variant: Option<&str>) -> String {
    match variant {
        Some(value) if !value.is_empty() && value != "default" => format!(" #{value}"),
        _ => String::new(),
    }
}

pub fn fit_model_name(
    name: &str,
    columns: i64,
    min_retained_graphemes: usize,
    measure: &dyn Fn(&str) -> i64,
) -> Option<String> {
    fit_visual_label(name, columns, Keep::End, min_retained_graphemes, measure)
}

pub fn fit_model_name_visual(name: &str, columns: i64, min_retained_graphemes: usize) -> Option<String> {
    fit_model_name(name, columns, min_retained_graphemes, &|text| visual_width(text))
}

fn family_contains_word(name: &str, words: &[&str]) -> bool {
    name.split('-').any(|part| words.contains(&part))
}

fn openai_o_series(name: &str) -> bool {
    for prefix in ["o1", "o3"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            if rest.is_empty() || rest.starts_with('-') {
                return true;
            }
        }
    }
    false
}

pub fn model_family_id(model_id: &str, provider_id: &str) -> Option<ModelFamilyId> {
    let name = short_model_name(model_id);
    if name.is_empty() {
        return None;
    }
    let name = name.to_lowercase();
    let provider = provider_id.to_lowercase();
    if provider == "anthropic"
        || name.starts_with("claude-")
        || family_contains_word(&name, &["sonnet", "opus", "haiku"])
    {
        return Some(ModelFamilyId::Claude);
    }
    if provider == "deepseek" || name.starts_with("deepseek-") {
        return Some(ModelFamilyId::DeepSeek);
    }
    if provider == "openai" || name.starts_with("gpt-") || openai_o_series(&name) || name.starts_with("chatgpt-") {
        return Some(ModelFamilyId::OpenAi);
    }
    if provider == "google" || name.starts_with("gemini-") {
        return Some(ModelFamilyId::Gemini);
    }
    if provider == "qwen" || provider == "alibaba" || name.starts_with("qwen") {
        return Some(ModelFamilyId::Qwen);
    }
    if provider == "zhipu" || provider == "zhipuai" || name.starts_with("glm-") || name.contains("chatglm") {
        return Some(ModelFamilyId::Glm);
    }
    if provider == "moonshot" || name.starts_with("kimi-") {
        return Some(ModelFamilyId::Kimi);
    }
    if provider == "minimax" || name.starts_with("minimax") {
        return Some(ModelFamilyId::Minimax);
    }
    if provider == "x-ai" || provider == "xai" || name.starts_with("grok-") {
        return Some(ModelFamilyId::Grok);
    }
    if provider == "mimo" || name.starts_with("mimo-") {
        return Some(ModelFamilyId::Mimo);
    }
    if provider == "meta" || name.starts_with("llama-") || name.contains("meta-llama") {
        return Some(ModelFamilyId::Meta);
    }
    if provider == "mistral" || name.starts_with("mistral-") || name.starts_with("codestral-") {
        return Some(ModelFamilyId::Mistral);
    }
    None
}

fn stable_hash(s: &str) -> u32 {
    let mut hash: i32 = 5381;
    for unit in s.encode_utf16() {
        hash = hash.wrapping_mul(33) ^ i32::from(unit);
    }
    hash as u32
}

fn saturation(channels: [f64; 3]) -> f64 {
    let max = channels.iter().fold(0.0_f64, |a, b| a.max(*b)) / 255.0;
    let min = channels.iter().fold(255.0_f64, |a, b| a.min(*b)) / 255.0;
    if max == min { 0.0 } else { (max - min) / if max + min <= 1.0 { max + min } else { 2.0 - max - min } }
}

/// Tone a vendor brand hex for the panel without changing OpenCode semantic colors.
pub fn tone_brand_hex(hex: &str, fallback: &str) -> String {
    let bytes = hex.as_bytes();
    if bytes.len() != 7 || bytes[0] != b'#' || !bytes[1..].iter().all(|byte| byte.is_ascii_hexdigit()) {
        return fallback.to_owned();
    }
    let parse = |start: usize| -> Option<f64> {
        let pair = hex.get(start..start + 2)?;
        u8::from_str_radix(pair, 16).ok().map(f64::from)
    };
    let Some(r) = parse(1) else { return fallback.to_owned() };
    let Some(g) = parse(3) else { return fallback.to_owned() };
    let Some(b) = parse(5) else { return fallback.to_owned() };
    let channels = [r, g, b];
    if saturation(channels) <= 0.28 {
        return hex.to_owned();
    }
    let luma = r * 0.299 + g * 0.587 + b * 0.114;
    let mut lo = 0.0;
    let mut hi = 1.0;
    for _ in 0..12 {
        let amount = (lo + hi) / 2.0;
        let toned = channels.map(|channel| js_round(channel + (luma - channel) * amount));
        if saturation(toned) > 0.28 {
            lo = amount;
        } else {
            hi = amount;
        }
    }
    let mut out = String::from("#");
    for channel in channels {
        let value = js_round(channel + (luma - channel) * hi) as i64;
        out.push_str(&format!("{value:02x}"));
    }
    out
}

pub fn model_row_color(model_id: &str, provider_id: &str) -> String {
    let fallback = "#777777";
    if let Some(family) = model_family_id(model_id, provider_id) {
        return tone_brand_hex(family.brand_hex(), fallback);
    }
    let name = short_model_name(model_id);
    let first_part = name.split('-').next().unwrap_or("");
    let key = if !provider_id.is_empty() {
        provider_id.to_owned()
    } else if !first_part.is_empty() {
        first_part.to_owned()
    } else {
        name
    };
    let index = (stable_hash(&key) as usize) % UNKNOWN_BRAND_HEX.len();
    tone_brand_hex(UNKNOWN_BRAND_HEX[index], fallback)
}

pub fn session_id_tail(id: &str, tail_len: usize) -> String {
    if id.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = id.chars().collect();
    if chars.len() <= tail_len {
        return id.to_owned();
    }
    let start = chars.len() - tail_len;
    format!("…{}", chars[start..].iter().copied().collect::<String>())
}

// ---------------------------------------------------------------------------
// Domain types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Default)]
pub struct SessionSnapshot {
    pub model: String,
    pub provider_id: String,
    pub variant: Option<String>,
    pub input: f64,
    pub output: f64,
    pub reasoning: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub cost: f64,
}

pub fn empty_session_snapshot() -> SessionSnapshot {
    SessionSnapshot::default()
}

pub fn snapshot_from_session(session: &SessionInfo) -> SessionSnapshot {
    SessionSnapshot {
        model: session.model.as_ref().map_or_else(String::new, |model| model.id.clone()),
        provider_id: session.model.as_ref().map_or_else(String::new, |model| model.provider_id.0.clone()),
        variant: session.model.as_ref().and_then(|model| model.variant.clone()),
        input: session.tokens.input,
        output: session.tokens.output,
        reasoning: session.tokens.reasoning,
        cache_read: session.tokens.cache.read,
        cache_write: session.tokens.cache.write,
        cost: session.cost,
    }
}

pub fn main_session_has_stats(main: &SessionSnapshot) -> bool {
    main.cost > 0.0
        || main.input > 0.0
        || main.output > 0.0
        || main.reasoning > 0.0
        || main.cache_read > 0.0
        || main.cache_write > 0.0
}

pub fn has_reported_usage(snapshot: &SessionSnapshot) -> bool {
    let truthy = |value: f64| value != 0.0 && !value.is_nan();
    truthy(snapshot.cost)
        || truthy(snapshot.input)
        || truthy(snapshot.output)
        || truthy(snapshot.reasoning)
        || truthy(snapshot.cache_read)
        || truthy(snapshot.cache_write)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentOutcome {
    Succeeded,
    Failed,
    Interrupted,
}

impl AgentOutcome {
    pub fn from_session_outcome(outcome: &SessionInfoOutcome) -> Option<Self> {
        match outcome {
            SessionInfoOutcome::Succeeded => Some(Self::Succeeded),
            SessionInfoOutcome::Failed => Some(Self::Failed),
            SessionInfoOutcome::Interrupted => Some(Self::Interrupted),
            SessionInfoOutcome::Unknown(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentStatusRole {
    Running,
    Success,
    Error,
    Warning,
    Muted,
}

impl AgentStatusRole {
    pub fn palette(self) -> PaletteKey {
        match self {
            Self::Running => PaletteKey::Running,
            Self::Success => PaletteKey::Success,
            Self::Error => PaletteKey::Error,
            Self::Warning => PaletteKey::Warning,
            Self::Muted => PaletteKey::Muted,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentStatus {
    pub glyph: &'static str,
    pub role: AgentStatusRole,
}

pub fn agent_status(running: bool, outcome: Option<AgentOutcome>) -> AgentStatus {
    if running {
        return AgentStatus { glyph: "●", role: AgentStatusRole::Running };
    }
    match outcome {
        Some(AgentOutcome::Succeeded) => AgentStatus { glyph: "✓", role: AgentStatusRole::Success },
        Some(AgentOutcome::Failed) => AgentStatus { glyph: "×", role: AgentStatusRole::Error },
        Some(AgentOutcome::Interrupted) => AgentStatus { glyph: "■", role: AgentStatusRole::Warning },
        None => AgentStatus { glyph: "○", role: AgentStatusRole::Muted },
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct SubAgentSummary {
    pub name_prefix: String,
    pub detail_prefix: String,
    pub id: String,
    pub parent_id: Option<String>,
    pub title: Option<String>,
    pub agent_id: Option<String>,
    pub agent_name: Option<String>,
    pub model: String,
    pub provider_id: String,
    pub variant: Option<String>,
    pub outcome: Option<AgentOutcome>,
    pub running: bool,
    pub cost: f64,
    pub input: f64,
    pub output: f64,
    pub reasoning: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub speed: Option<f64>,
    pub context_used: Option<f64>,
    pub prompt_tokens: Option<f64>,
}

pub fn aggregate_sub_agents(subs: &[SubAgentSummary]) -> SessionSnapshot {
    let mut total = empty_session_snapshot();
    for sub in subs {
        total.input += sub.input;
        total.output += sub.output;
        total.reasoning += sub.reasoning;
        total.cache_read += sub.cache_read;
        total.cache_write += sub.cache_write;
        total.cost += sub.cost;
    }
    total
}

pub fn cache_hit_ratio(cache_read: f64, input: f64) -> f64 {
    let total = cache_read + input;
    if total > 0.0 { cache_read / total } else { 0.0 }
}

pub fn per_message_hit_percent(message: &SessionMessageAssistant) -> Option<f64> {
    let tokens = message.tokens.as_ref()?;
    let total = tokens.cache.read + tokens.input;
    if total > 0.0 { Some((tokens.cache.read / total) * 100.0) } else { None }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct HitTrend {
    pub hit_percent: f64,
    pub trend_percent: f64,
    pub has_trend: bool,
}

pub fn compute_per_call_hit_trend(messages: &[&SessionMessageAssistant]) -> HitTrend {
    let mut last: Option<f64> = None;
    let mut previous: Option<f64> = None;
    for message in messages.iter().rev() {
        if previous.is_some() {
            break;
        }
        let Some(rate) = per_message_hit_percent(message) else {
            continue;
        };
        if last.is_none() {
            last = Some(rate);
        } else {
            previous = Some(rate);
            break;
        }
    }
    let hit_percent = last.unwrap_or(0.0);
    let trend_percent = match (previous, last) {
        (Some(previous), Some(last)) => last - previous,
        _ => 0.0,
    };
    HitTrend { hit_percent, trend_percent, has_trend: previous.is_some() }
}

// ---------------------------------------------------------------------------
// Pricing
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct PricingInfo {
    pub input_rate: f64,
    pub output_rate: f64,
    pub cache_read_rate: f64,
    pub cache_write_rate: f64,
    pub saved: f64,
    pub tier_active: bool,
    pub next_threshold: Option<f64>,
}

pub const EMPTY_PRICING: PricingInfo = PricingInfo {
    input_rate: 0.0,
    output_rate: 0.0,
    cache_read_rate: 0.0,
    cache_write_rate: 0.0,
    saved: 0.0,
    tier_active: false,
    next_threshold: None,
};

pub fn lookup_model<'a>(
    models: &'a [ModelInfo],
    provider_id: Option<&str>,
    model_id: Option<&str>,
) -> Option<&'a ModelInfo> {
    let provider_id = provider_id?;
    let model_id = model_id?;
    models
        .iter()
        .find(|model| model.provider_id.as_str() == provider_id && (model.id == model_id || model.model_id == model_id))
}

#[derive(Clone, Copy, Debug)]
pub struct SelectedTier<'a> {
    pub rates: Option<&'a ModelCost>,
    pub tier_active: bool,
    pub next_threshold: Option<f64>,
}

/// Selects the OpenCode price tier for one request prompt.
pub fn select_tier(costs: &[ModelCost], prompt_tokens: f64) -> SelectedTier<'_> {
    let mut sorted: Vec<&ModelCost> = costs.iter().collect();
    sorted.sort_by_key(|cost| cost.tier.as_ref().map_or(0, |tier| tier.size));
    let mut rates = sorted.iter().find(|cost| cost.tier.is_none()).copied().or_else(|| sorted.first().copied());
    let mut tier_active = rates.and_then(|cost| cost.tier.as_ref()).is_some();
    let mut next_threshold = None;
    for cost in sorted {
        let Some(threshold) = cost.tier.as_ref().map(|tier| tier.size as f64) else {
            continue;
        };
        if prompt_tokens > threshold {
            rates = Some(cost);
            tier_active = true;
        } else if next_threshold.is_none() {
            next_threshold = Some(threshold);
        }
    }
    SelectedTier { rates, tier_active, next_threshold }
}

pub fn compute_pricing(
    models: &[ModelInfo],
    provider_id: Option<&str>,
    model_id: Option<&str>,
    cache_read: f64,
    prompt_tokens: f64,
) -> PricingInfo {
    let Some(model) = lookup_model(models, provider_id, model_id) else {
        return EMPTY_PRICING;
    };
    let selected = select_tier(&model.cost, prompt_tokens);
    let Some(rates) = selected.rates else {
        return EMPTY_PRICING;
    };
    let raw_saved = cache_read * (rates.input - rates.cache.read) / 1_000_000.0;
    let saved = if raw_saved.is_nan() { f64::NAN } else { raw_saved.max(0.0) };
    PricingInfo {
        input_rate: rates.input,
        output_rate: rates.output,
        cache_read_rate: rates.cache.read,
        cache_write_rate: rates.cache.write,
        saved,
        tier_active: selected.tier_active,
        next_threshold: selected.next_threshold,
    }
}

pub fn compute_subs_saved(subs: &[SubAgentSummary], models: &[ModelInfo]) -> f64 {
    subs.iter()
        .map(|sub| {
            compute_pricing(
                models,
                Some(&sub.provider_id),
                Some(&sub.model),
                sub.cache_read,
                sub.prompt_tokens.unwrap_or(0.0),
            )
            .saved
        })
        .sum()
}

// ---------------------------------------------------------------------------
// Context fill and context estimation
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct ContextFill {
    pub used: f64,
    pub limit: f64,
    pub pct: f64,
}

fn before_revert<'a>(messages: &'a [SessionMessageInfo], session: Option<&SessionInfo>) -> &'a [SessionMessageInfo] {
    let boundary = session.and_then(|session| session.revert.as_ref()).map(|revert| revert.message_id.0.as_str());
    let mut active = messages;
    if let Some(boundary) = boundary.filter(|boundary| !boundary.is_empty()) {
        if let Some(index) = messages.iter().position(|message| message.id() == boundary) {
            active = &messages[..index];
        }
    }
    active
}

/// Count the entire loaded transcript, including steps before compaction. A step with
/// tools contributes its calls instead of another turn for the enclosing assistant.
pub fn session_turns(messages: &[SessionMessageInfo], session: Option<&SessionInfo>) -> usize {
    let mut calls = HashSet::new();
    let mut turns = 0;
    for message in before_revert(messages, session) {
        let SessionMessageInfo::Assistant(step) = message else { continue };
        calls.clear();
        for item in &step.content {
            if let SessionMessageAssistantContentItem::Tool(tool) = item {
                calls.insert(tool.id.as_str());
            }
        }
        turns += calls.len().max(1);
    }
    turns
}

pub fn bound_active_context<'a>(
    messages: &'a [SessionMessageInfo],
    session: Option<&SessionInfo>,
) -> &'a [SessionMessageInfo] {
    let active = before_revert(messages, session);
    let compaction = active
        .iter()
        .rposition(|message| matches!(message, SessionMessageInfo::Compaction(SessionMessageCompaction::Completed(_))));
    if let Some(index) = compaction {
        return &active[index..];
    }
    active
}

pub fn assistant_messages(messages: &[SessionMessageInfo]) -> Vec<&SessionMessageAssistant> {
    messages
        .iter()
        .filter_map(|message| match message {
            SessionMessageInfo::Assistant(assistant) => Some(assistant),
            _ => None,
        })
        .collect()
}

fn has_prompt_tokens(tokens: &TokenUsageInfo) -> bool {
    tokens.input > 0.0 || tokens.cache.read > 0.0 || tokens.cache.write > 0.0
}

fn token_block_total(tokens: &TokenUsageInfo) -> f64 {
    tokens.input + tokens.output + tokens.reasoning + tokens.cache.read + tokens.cache.write
}

/// Returns the token quantity OpenCode uses to select a request price tier.
pub fn prompt_token_total(tokens: &TokenUsageInfo) -> f64 {
    tokens.input + tokens.cache.read + tokens.cache.write
}

/// Select the last active reported request once; consumers choose the quantity they need.
pub fn active_reported_tokens<'a>(
    messages: &'a [SessionMessageInfo],
    live_tokens: Option<&'a TokenUsageInfo>,
) -> Option<&'a TokenUsageInfo> {
    if let Some(tokens) = live_tokens {
        if has_prompt_tokens(tokens) {
            return Some(tokens);
        }
    }
    for message in messages.iter().rev() {
        let SessionMessageInfo::Assistant(assistant) = message else {
            continue;
        };
        if let Some(tokens) = assistant.tokens.as_ref() {
            if has_prompt_tokens(tokens) {
                return Some(tokens);
            }
        }
    }
    None
}

pub fn context_used_tokens(messages: &[SessionMessageInfo], live_tokens: Option<&TokenUsageInfo>) -> f64 {
    active_reported_tokens(messages, live_tokens).map_or(0.0, token_block_total)
}

/// Returns the active request prompt tokens without completion or reasoning tokens.
pub fn prompt_used_tokens(messages: &[SessionMessageInfo], live_tokens: Option<&TokenUsageInfo>) -> f64 {
    active_reported_tokens(messages, live_tokens).map_or(0.0, prompt_token_total)
}

pub fn context_used_for_session(
    session: &SessionInfo,
    contexts: &HashMap<String, Vec<SessionMessageInfo>>,
    live_tokens: Option<&TokenUsageInfo>,
) -> f64 {
    let messages: &[SessionMessageInfo] = contexts.get(session.id.as_str()).map_or(&[], |messages| messages.as_slice());
    context_used_tokens(bound_active_context(messages, Some(session)), live_tokens)
}

pub fn prompt_used_for_session(
    session: &SessionInfo,
    contexts: &HashMap<String, Vec<SessionMessageInfo>>,
    live_tokens: Option<&TokenUsageInfo>,
) -> f64 {
    let messages: &[SessionMessageInfo] = contexts.get(session.id.as_str()).map_or(&[], |messages| messages.as_slice());
    prompt_used_tokens(bound_active_context(messages, Some(session)), live_tokens)
}

pub fn lookup_context_limit(models: &[ModelInfo], provider_id: Option<&str>, model_id: Option<&str>) -> f64 {
    lookup_model(models, provider_id, model_id).map_or(0.0, |model| model.limit.context as f64)
}

pub fn compute_context_fill(
    messages: &[SessionMessageInfo],
    models: &[ModelInfo],
    provider_id: Option<&str>,
    model_id: Option<&str>,
) -> ContextFill {
    let used = context_used_tokens(messages, None);
    let limit = lookup_context_limit(models, provider_id, model_id);
    ContextFill { used, limit, pct: if limit > 0.0 { used / limit * 100.0 } else { 0.0 } }
}

// ---------------------------------------------------------------------------
// Compaction
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompactionReason {
    Auto,
    Manual,
    Other(String),
}

impl CompactionReason {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::Other(value) => value,
        }
    }

    pub fn from_generated(reason: &opencode_api::generated::SessionMessageCompactionRunningReason) -> Self {
        match reason {
            opencode_api::generated::SessionMessageCompactionRunningReason::Auto => Self::Auto,
            opencode_api::generated::SessionMessageCompactionRunningReason::Manual => Self::Manual,
            opencode_api::generated::SessionMessageCompactionRunningReason::Unknown(value) => {
                Self::Other(value.clone())
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompactionStatus {
    Running,
    Completed,
    Failed,
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct CompactionInfo {
    pub compacted: bool,
    pub auto: bool,
    pub status: Option<CompactionStatus>,
    pub reason: Option<CompactionReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactionPresentation {
    pub label: &'static str,
    pub role: PaletteKey,
    pub spinning: bool,
}

pub fn detect_compaction(messages: &[SessionMessageInfo]) -> CompactionInfo {
    let Some(compaction) = messages.iter().rev().find_map(|message| match message {
        SessionMessageInfo::Compaction(compaction) => Some(compaction),
        _ => None,
    }) else {
        return CompactionInfo::default();
    };
    match compaction {
        SessionMessageCompaction::Running(value) => {
            let reason = CompactionReason::from_generated(&value.reason);
            CompactionInfo {
                compacted: true,
                auto: reason == CompactionReason::Auto,
                status: Some(CompactionStatus::Running),
                reason: Some(reason),
            }
        }
        SessionMessageCompaction::Completed(value) => {
            let reason = CompactionReason::from_generated(&value.reason);
            CompactionInfo {
                compacted: true,
                auto: reason == CompactionReason::Auto,
                status: Some(CompactionStatus::Completed),
                reason: Some(reason),
            }
        }
        SessionMessageCompaction::Failed(value) => {
            let reason = CompactionReason::from_generated(&value.reason);
            CompactionInfo {
                compacted: true,
                auto: reason == CompactionReason::Auto,
                status: Some(CompactionStatus::Failed),
                reason: Some(reason),
            }
        }
        SessionMessageCompaction::Unknown(value) => CompactionInfo {
            compacted: true,
            auto: false,
            status: value.get("status").and_then(Value::as_str).map(|status| match status {
                "running" => CompactionStatus::Running,
                "completed" => CompactionStatus::Completed,
                "failed" => CompactionStatus::Failed,
                other => CompactionStatus::Other(other.to_owned()),
            }),
            reason: value.get("reason").and_then(Value::as_str).map(|reason| match reason {
                "auto" => CompactionReason::Auto,
                "manual" => CompactionReason::Manual,
                other => CompactionReason::Other(other.to_owned()),
            }),
        },
    }
}

pub fn compaction_presentation(compaction: &CompactionInfo) -> CompactionPresentation {
    if compaction.status == Some(CompactionStatus::Running) {
        return CompactionPresentation { label: "Compacting...", role: PaletteKey::Warning, spinning: true };
    }
    if compaction.status == Some(CompactionStatus::Failed) {
        return CompactionPresentation { label: "Compaction failed", role: PaletteKey::Error, spinning: false };
    }
    CompactionPresentation { label: "Compacted", role: PaletteKey::Success, spinning: false }
}

// ---------------------------------------------------------------------------
// Subagent tree
// ---------------------------------------------------------------------------

pub const DEFAULT_SUBAGENT_MAX_DEPTH: i64 = 5;

#[derive(Clone, Debug, PartialEq)]
pub struct SubagentTreeRow {
    pub session: SessionInfo,
    pub name_prefix: String,
    pub detail_prefix: String,
}

/// Orders a complete descendant family by creation time, independent of API page and sync order.
pub fn creation_order(sessions: &[SessionInfo]) -> Vec<SessionInfo> {
    let mut ordered = sessions.to_vec();
    ordered.sort_by(|a, b| {
        b.time.created.partial_cmp(&a.time.created).unwrap_or(Ordering::Equal).then_with(|| b.id.0.cmp(&a.id.0))
    });
    ordered
}

pub fn build_subagent_rows_default(sessions: &[SessionInfo]) -> Vec<SubagentTreeRow> {
    build_subagent_rows(sessions, Some(DEFAULT_SUBAGENT_MAX_DEPTH))
}

fn creation_cmp(a: &SessionInfo, b: &SessionInfo) -> Ordering {
    b.time.created.partial_cmp(&a.time.created).unwrap_or(Ordering::Equal).then_with(|| b.id.0.cmp(&a.id.0))
}

/// Orders an acyclic descendant family and supplies two-column tree guides for both row lines.
pub fn build_subagent_rows(sessions: &[SessionInfo], max_depth: Option<i64>) -> Vec<SubagentTreeRow> {
    let ordered = creation_order(sessions);
    let ids: HashSet<String> = ordered.iter().map(|session| session.id.0.clone()).collect();
    let mut children: HashMap<String, Vec<usize>> = HashMap::new();
    let mut roots: Vec<usize> = Vec::new();
    for (index, session) in ordered.iter().enumerate() {
        let known_parent =
            session.parent_id.as_ref().filter(|parent| ids.contains(&parent.0)).map(|parent| parent.0.clone());
        if let Some(parent) = known_parent {
            children.entry(parent).or_default().push(index);
        } else {
            roots.push(index);
        }
    }

    fn flatten(group: &[usize], ordered: &[SessionInfo], children: &HashMap<String, Vec<usize>>) -> Vec<usize> {
        let mut pending = group.to_vec();
        let mut result = Vec::new();
        while let Some(index) = pending.pop() {
            result.push(index);
            if let Some(nested) = children.get(&ordered[index].id.0) {
                pending.extend(nested.iter().copied());
            }
        }
        result.sort_by(|a, b| creation_cmp(&ordered[*a], &ordered[*b]));
        result
    }

    fn walk(
        group: &[usize],
        depth: i64,
        guides: &[String],
        max_depth: Option<i64>,
        ordered: &[SessionInfo],
        children: &HashMap<String, Vec<usize>>,
        rows: &mut Vec<SubagentTreeRow>,
    ) {
        let capped = max_depth.is_some_and(|limit| depth == limit);
        let visible = if capped { flatten(group, ordered, children) } else { group.to_vec() };
        let ancestors = guides.concat();
        for (index, session_index) in visible.iter().enumerate() {
            let last = index + 1 == visible.len();
            let session = &ordered[*session_index];
            let nested = if capped { Vec::new() } else { children.get(&session.id.0).cloned().unwrap_or_default() };
            let sibling_guide = if depth == 0 {
                ""
            } else if last {
                "  "
            } else {
                "│ "
            };
            rows.push(SubagentTreeRow {
                session: session.clone(),
                name_prefix: if depth == 0 {
                    String::new()
                } else {
                    format!("{ancestors}{}", if last { "└ " } else { "├ " })
                },
                detail_prefix: format!("{ancestors}{sibling_guide}{}", if nested.is_empty() { "  " } else { "│ " }),
            });
            if !nested.is_empty() {
                if depth == 0 {
                    walk(&nested, depth + 1, &[], max_depth, ordered, children, rows);
                } else {
                    let mut next_guides = guides.to_vec();
                    next_guides.push(sibling_guide.to_owned());
                    walk(&nested, depth + 1, &next_guides, max_depth, ordered, children, rows);
                }
            }
        }
    }

    let mut rows = Vec::new();
    walk(&roots, 0, &[], max_depth, &ordered, &children, &mut rows);
    rows
}

// ---------------------------------------------------------------------------
// Cache TTL
// ---------------------------------------------------------------------------

pub const DEFAULT_TTL_MS: f64 = 5.0 * 60.0 * 1000.0;

pub fn built_in_ttl(provider_id: &str) -> Option<f64> {
    const SECOND: f64 = 1000.0;
    const MINUTE: f64 = 60.0 * SECOND;
    const HOUR: f64 = 60.0 * MINUTE;
    match provider_id {
        "anthropic" => Some(5.0 * MINUTE),
        "openai" => Some(5.0 * MINUTE),
        "deepseek" => Some(2.0 * HOUR),
        "google" => Some(1.0 * HOUR),
        "xai" => Some(5.0 * MINUTE),
        "minimax" => Some(5.0 * MINUTE),
        "xiaomi" => Some(5.0 * MINUTE),
        "qwen" => Some(5.0 * MINUTE),
        "moonshot" => Some(5.0 * MINUTE),
        _ => None,
    }
}

/// Most recent completed assistant turn that read or wrote cache.
pub fn find_last_cache_activity<'a>(messages: &[&'a SessionMessageAssistant]) -> Option<&'a SessionMessageAssistant> {
    for message in messages.iter().rev() {
        if message.time.completed.is_some() {
            let read = message.tokens.as_ref().map_or(0.0, |tokens| tokens.cache.read);
            let write = message.tokens.as_ref().map_or(0.0, |tokens| tokens.cache.write);
            if read > 0.0 || write > 0.0 {
                return Some(message);
            }
        }
    }
    None
}

pub fn find_last_cache_activity_message(messages: &[SessionMessageInfo]) -> Option<&SessionMessageAssistant> {
    for message in messages.iter().rev() {
        let SessionMessageInfo::Assistant(assistant) = message else {
            continue;
        };
        if assistant.time.completed.is_some() {
            let read = assistant.tokens.as_ref().map_or(0.0, |tokens| tokens.cache.read);
            let write = assistant.tokens.as_ref().map_or(0.0, |tokens| tokens.cache.write);
            if read > 0.0 || write > 0.0 {
                return Some(assistant);
            }
        }
    }
    None
}

/// Resolve TTL (ms) for a provider/model: config `provider:model` -> config `provider` -> built-in -> default.
pub fn get_ttl(provider_id: &str, model_id: &str, config: &CacheTTLConfig) -> f64 {
    let specific_key = format!("{provider_id}:{model_id}");
    if let Some(value) = config.providers.get(&specific_key) {
        if let Some(parsed) = parse_duration(value) {
            return parsed;
        }
    }
    if let Some(value) = config.providers.get(provider_id) {
        if let Some(parsed) = parse_duration(value) {
            return parsed;
        }
    }
    if let Some(built_in) = built_in_ttl(provider_id) {
        return built_in;
    }
    DEFAULT_TTL_MS
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtlLevel {
    Fresh,
    Aging,
    Stale,
}

impl TtlLevel {
    pub fn palette(self) -> PaletteKey {
        match self {
            Self::Fresh => PaletteKey::Success,
            Self::Aging => PaletteKey::Warning,
            Self::Stale => PaletteKey::Error,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TtlStatus {
    pub icon: &'static str,
    pub level: TtlLevel,
}

/// Color rule: fresh `elapsed < ttl`, aging `ttl <= elapsed < 2*ttl`, stale `>= 2*ttl`.
pub fn ttl_status(elapsed_ms: f64, ttl_ms: f64) -> TtlStatus {
    if elapsed_ms < ttl_ms {
        return TtlStatus { icon: "●", level: TtlLevel::Fresh };
    }
    if elapsed_ms < ttl_ms * 2.0 {
        return TtlStatus { icon: "◐", level: TtlLevel::Aging };
    }
    TtlStatus { icon: "○", level: TtlLevel::Stale }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CacheTtlState {
    pub elapsed_ms: f64,
    pub ttl_ms: f64,
    pub status: TtlStatus,
}

pub fn cache_ttl_state(
    messages: &[SessionMessageInfo],
    config: &CacheTTLConfig,
    provider_id: &str,
    model_id: &str,
    now_ms: f64,
) -> Option<CacheTtlState> {
    let message = find_last_cache_activity_message(messages)?;
    let completed = message.time.completed?;
    let elapsed_ms = now_ms - completed;
    let ttl_ms = get_ttl(provider_id, model_id, config);
    Some(CacheTtlState { elapsed_ms, ttl_ms, status: ttl_status(elapsed_ms, ttl_ms) })
}

/// Cache TTL state resolved from the last cache-active assistant message's own provider and model.
pub fn cache_ttl_state_for_messages(
    messages: &[SessionMessageInfo],
    config: &CacheTTLConfig,
    now_ms: f64,
) -> Option<CacheTtlState> {
    let message = find_last_cache_activity_message(messages)?;
    let completed = message.time.completed?;
    let elapsed_ms = now_ms - completed;
    let ttl_ms = get_ttl(message.model.provider_id.as_str(), &message.model.id, config);
    Some(CacheTtlState { elapsed_ms, ttl_ms, status: ttl_status(elapsed_ms, ttl_ms) })
}

pub fn format_cache_ttl(state: &CacheTtlState) -> String {
    format!("{} {}", state.status.icon, format_elapsed(state.elapsed_ms))
}

pub fn ttl_color_role(level: TtlLevel) -> PaletteKey {
    level.palette()
}

// ---------------------------------------------------------------------------
// Speed and timing
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct MessageTiming {
    pub created: f64,
    pub streamed_at: Option<f64>,
    pub completed_at: Option<f64>,
    pub provider_duration_ms: Option<f64>,
    pub full_duration_ms: Option<f64>,
    pub duration_ms: Option<f64>,
    pub is_complete: bool,
}

pub fn timing_from_assistant_message(message: &SessionMessageAssistant) -> MessageTiming {
    let created = message.time.created;
    let streamed = message.time.streamed;
    let completed = message.time.completed;
    MessageTiming {
        created,
        streamed_at: streamed,
        completed_at: completed,
        provider_duration_ms: streamed.map(|streamed| streamed - created),
        full_duration_ms: completed.map(|completed| completed - created),
        duration_ms: completed.map(|completed| completed - created),
        is_complete: completed.is_some(),
    }
}

pub fn generation_duration_ms(timing: &MessageTiming, first_output_time: Option<f64>) -> Option<f64> {
    let streamed_at = timing.streamed_at?;
    let start = match first_output_time {
        Some(first) if first > timing.created => first,
        _ => timing.created,
    };
    Some((streamed_at - start).max(0.0))
}

pub fn live_ttft_ms(step_started: Option<f64>, first_output: f64) -> Option<f64> {
    let step_started = step_started?;
    if first_output >= step_started { Some(first_output - step_started) } else { None }
}

pub fn is_first_output_event(event_type: &str) -> bool {
    matches!(event_type, "session.text.started" | "session.reasoning.started" | "session.tool.input.started")
}

pub fn compute_token_speed(output: f64, reasoning: f64, duration_ms: f64) -> f64 {
    if duration_ms < 500.0 {
        return 0.0;
    }
    ((output + reasoning) / duration_ms) * 1000.0
}

pub fn compute_avg_token_speed(
    messages: &[&SessionMessageAssistant],
    first_part_time: Option<&HashMap<String, f64>>,
) -> f64 {
    let mut total_tokens = 0.0;
    let mut total_ms = 0.0;
    for message in messages {
        let timing = timing_from_assistant_message(message);
        if !timing.is_complete {
            continue;
        }
        let output = message.tokens.as_ref().map_or(0.0, |tokens| tokens.output);
        let reasoning = message.tokens.as_ref().map_or(0.0, |tokens| tokens.reasoning);
        if output + reasoning == 0.0 {
            continue;
        }
        let first_time = first_part_time.and_then(|times| times.get(message.id.as_str()).copied());
        let Some(duration) = generation_duration_ms(&timing, first_time) else {
            continue;
        };
        if duration < 500.0 {
            continue;
        }
        total_tokens += output + reasoning;
        total_ms += duration;
    }
    if total_ms > 0.0 { (total_tokens / total_ms) * 1000.0 } else { 0.0 }
}

pub fn format_token_speed(tps: f64) -> TextParts {
    let value = if tps < 1.0 { "<1".to_owned() } else { number_to_string(js_round(tps)) };
    TextParts { value, suffix: " tok/s".to_owned() }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamingPhase {
    Idle,
    Warmup,
    Active,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StreamingNow {
    pub phase: StreamingPhase,
    pub speed: f64,
}

impl Default for StreamingNow {
    fn default() -> Self {
        Self { phase: StreamingPhase::Idle, speed: 0.0 }
    }
}

impl StreamingNow {
    pub fn new(phase: StreamingPhase, speed: f64) -> Self {
        Self { phase, speed }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamingTone {
    Live,
    Idle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamingNowDisplay {
    pub value: String,
    pub suffix: String,
    pub tone: StreamingTone,
}

pub fn format_streaming_now_display(phase: StreamingPhase, speed: f64, idle_label: &str) -> StreamingNowDisplay {
    if phase == StreamingPhase::Active && speed > 0.0 {
        let parts = format_token_speed(speed);
        return StreamingNowDisplay {
            value: format!("~{}", parts.value),
            suffix: parts.suffix,
            tone: StreamingTone::Live,
        };
    }
    StreamingNowDisplay { value: idle_label.to_owned(), suffix: String::new(), tone: StreamingTone::Idle }
}

const SPARK_BLOCKS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];

/// Format a series of speed values as a sparkline string.
pub fn format_sparkline(values: &[f64], width: usize) -> String {
    if values.is_empty() {
        return String::new();
    }
    let recent: &[f64] = if width == 0 || width >= values.len() { values } else { &values[values.len() - width..] };
    let mut min = recent[0];
    let mut max = recent[0];
    for value in recent {
        if *value < min {
            min = *value;
        }
        if *value > max {
            max = *value;
        }
    }
    let range = max - min;
    recent
        .iter()
        .map(|value| {
            if range == 0.0 {
                return SPARK_BLOCKS[3];
            }
            let normalized = (*value - min) / range;
            let index = ((normalized * SPARK_BLOCKS.len() as f64).floor() as i64).clamp(0, 7) as usize;
            SPARK_BLOCKS[index]
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct SpeedRecord {
    pub duration_ms: Option<f64>,
    pub output: Option<f64>,
}

/// Collect speed values from completed assistant message durations and tokens.
pub fn collect_speed_values(records: &[SpeedRecord], max_points: usize) -> Vec<f64> {
    let mut speeds = Vec::new();
    for record in records.iter().rev() {
        if speeds.len() >= max_points {
            break;
        }
        let Some(duration) = record.duration_ms.filter(|value| *value != 0.0 && !value.is_nan()) else {
            continue;
        };
        let Some(output) = record.output.filter(|value| *value != 0.0 && !value.is_nan()) else {
            continue;
        };
        if duration < 500.0 {
            continue;
        }
        let speed = (output / duration) * 1000.0;
        if speed > 0.0 {
            speeds.push(speed);
        }
    }
    speeds.reverse();
    speeds
}

/// Live streaming speed estimate while a response streams.
pub fn streaming_speed(streamed_characters: usize, elapsed_ms: f64) -> f64 {
    if elapsed_ms < 500.0 {
        return 0.0;
    }
    js_round(streamed_characters as f64 / 4.0).max(1.0) / (elapsed_ms / 1000.0)
}

// ---------------------------------------------------------------------------
// Root and family pure derivation helpers
// ---------------------------------------------------------------------------

pub fn message_created(message: &SessionMessageInfo) -> f64 {
    match message {
        SessionMessageInfo::AgentSwitched(value) => value.time.created,
        SessionMessageInfo::ModelSwitched(value) => value.time.created,
        SessionMessageInfo::LocationSwitched(value) => value.time.created,
        SessionMessageInfo::User(value) => value.time.created,
        SessionMessageInfo::Synthetic(value) => value.time.created,
        SessionMessageInfo::System(value) => value.time.created,
        SessionMessageInfo::Skill(value) => value.time.created,
        SessionMessageInfo::Shell(value) => value.time.created,
        SessionMessageInfo::Assistant(value) => value.time.created,
        SessionMessageInfo::Compaction(compaction) => match compaction {
            SessionMessageCompaction::Running(value) => value.time.created,
            SessionMessageCompaction::Completed(value) => value.time.created,
            SessionMessageCompaction::Failed(value) => value.time.created,
            SessionMessageCompaction::Unknown(value) => {
                value.get("time").and_then(|time| time.get("created")).and_then(Value::as_f64).unwrap_or(0.0)
            }
        },
        SessionMessageInfo::Idle(value) => value.time.created,
        SessionMessageInfo::Unknown(value) => {
            value.get("time").and_then(|time| time.get("created")).and_then(Value::as_f64).unwrap_or(0.0)
        }
    }
}

pub fn system_prompt_from_agents(agents: &[AgentInfo], session: Option<&SessionInfo>) -> String {
    let Some(agent_id) = session.and_then(|session| session.agent.as_ref()) else {
        return String::new();
    };
    agents.iter().find(|agent| &agent.id == agent_id).and_then(|agent| agent.system.clone()).unwrap_or_default()
}

pub fn derive_active_context(
    cached: &[SessionMessageInfo],
    observed: &[SessionMessageInfo],
    session: Option<&SessionInfo>,
) -> Vec<SessionMessageInfo> {
    let skill_key = |message: &SessionMessageInfo| -> Option<String> {
        match message {
            SessionMessageInfo::Skill(skill) => {
                Some(format!("{}\0{}", skill.skill.0, number_to_string(skill.time.created)))
            }
            _ => None,
        }
    };
    let cached_skills: HashSet<String> = cached.iter().filter_map(skill_key).collect();
    let mut combined = cached.to_vec();
    for message in observed {
        if let Some(key) = skill_key(message) {
            if !cached_skills.contains(&key) {
                combined.push(message.clone());
            }
        }
    }
    combined.sort_by(|a, b| message_created(a).partial_cmp(&message_created(b)).unwrap_or(Ordering::Equal));
    bound_active_context(&combined, session).to_vec()
}

pub fn retry_count_from_messages(messages: &[SessionMessageInfo], retry: i64) -> i64 {
    for message in messages.iter().rev() {
        if let SessionMessageInfo::Assistant(assistant) = message {
            let attempt = assistant.retry.as_ref().map_or(1, |retry| retry.attempt);
            return retry.max(attempt - 1);
        }
    }
    retry
}

pub fn fold_open(folds: &FoldState, key: &str, initial: bool) -> bool {
    folds.get(key).copied().unwrap_or(initial)
}

// ---------------------------------------------------------------------------
// Token estimation and text measurement
// ---------------------------------------------------------------------------

/// Character-based BPE token approximation.
pub fn estimate_tokens(text: &str) -> f64 {
    if text.is_empty() {
        return 0.0;
    }
    let mut ascii = 0usize;
    let mut cjk = 0usize;
    for c in text.chars() {
        let code = c as u32;
        if (0x4e00..=0x9fff).contains(&code)
            || (0x3040..=0x30ff).contains(&code)
            || (0xac00..=0xd7a3).contains(&code)
            || (0x1100..=0x11ff).contains(&code)
            || (0x2e80..=0x2eff).contains(&code)
        {
            cjk += 1;
        } else {
            ascii += 1;
        }
    }
    let trimmed = text.trim_start_matches(is_whitespace);
    let stripped_fence = strip_code_fence(trimmed);
    let json_like =
        (stripped_fence.starts_with('{') || stripped_fence.starts_with('[')) && has_json_property_colon(text);
    let code_like = !json_like && is_code_like(text);
    let ascii_per_token = if json_like || code_like { 3.5 } else { 4.0 };
    let estimate = (ascii as f64 / ascii_per_token + cjk as f64).ceil();
    estimate.max(1.0)
}

fn strip_code_fence(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("```") else {
        return text;
    };
    let mut index = 0;
    for (offset, c) in rest.char_indices() {
        if c.is_ascii_alphanumeric() || c == '_' {
            index = offset + c.len_utf8();
        } else {
            index = offset;
            break;
        }
    }
    rest[index..].trim_start_matches(is_whitespace)
}

fn has_json_property_colon(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '"' {
            index += 1;
            continue;
        }
        let start = index + 1;
        let mut end = start;
        while end < chars.len() && chars[end] != '"' {
            end += 1;
        }
        if end < chars.len() && end > start {
            let mut colon = end + 1;
            while colon < chars.len() && is_whitespace(chars[colon]) {
                colon += 1;
            }
            if colon < chars.len() && chars[colon] == ':' {
                return true;
            }
        }
        index = end + 1;
    }
    false
}

fn is_code_like(text: &str) -> bool {
    if text.contains("```") {
        return true;
    }
    const PREFIXES: [&str; 15] = [
        "import ",
        "export ",
        "function ",
        "const ",
        "let ",
        "var ",
        "class ",
        "interface ",
        "type ",
        "def ",
        "fn ",
        "pub ",
        "use ",
        "mod ",
        "package ",
    ];
    text.split('\n').any(|line| PREFIXES.iter().any(|prefix| line.starts_with(prefix)))
}

fn measure_text(text: &str, unit: TextUnit) -> f64 {
    match unit {
        TextUnit::Bytes => text.len() as f64,
        TextUnit::Tokens => estimate_tokens(text),
    }
}

fn is_base64_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/'
}

fn base64_size(length: usize, padding: usize) -> Option<f64> {
    if length < padding {
        return None;
    }
    let symbols = length - padding;
    if symbols == 0 || symbols % 4 == 1 || (padding > 0 && length % 4 != 0) {
        return None;
    }
    Some((symbols * 3 / 4) as f64)
}

fn base64_payload_bytes(uri: &str, start: usize) -> Option<f64> {
    let bytes = uri.as_bytes();
    if start > bytes.len() {
        return None;
    }
    let payload = &bytes[start..];
    let mut end = payload.len();
    let mut padding = 0usize;
    while end > 0 && payload[end - 1] == b'=' && padding < 3 {
        end -= 1;
        padding += 1;
    }
    if padding <= 2 && payload[..end].iter().all(|byte| is_base64_byte(*byte)) {
        return base64_size(payload.len(), padding);
    }
    let mut length = 0usize;
    let mut padding = 0usize;
    let mut index = start;
    while index < bytes.len() {
        let mut symbol = bytes[index];
        if symbol == b'%' {
            let high = *bytes.get(index + 1)?;
            let low = *bytes.get(index + 2)?;
            let hex = [high, low];
            if !hex.iter().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            let value = u8::from_str_radix(&uri[index + 1..index + 3], 16).ok()?;
            symbol = value;
            index += 3;
        } else {
            index += 1;
        }
        if matches!(symbol, b' ' | b'\t' | b'\n' | 0x0c | b'\r') {
            continue;
        }
        if symbol == b'=' {
            padding += 1;
            if padding > 2 {
                return None;
            }
        } else if padding > 0 || !is_base64_byte(symbol) {
            return None;
        }
        length += 1;
    }
    base64_size(length, padding)
}

fn attachment_bytes(uri: &str) -> Option<f64> {
    let bytes = uri.as_bytes();
    if bytes.len() < 5 || !bytes[..5].eq_ignore_ascii_case(b"data:") {
        return None;
    }
    let fragment = uri.find('#').unwrap_or(uri.len());
    let data = &uri[..fragment];
    let comma = data.find(',')?;
    if comma + 1 >= data.len() {
        return None;
    }
    if data[..comma].to_ascii_lowercase().ends_with(";base64") {
        return base64_payload_bytes(data, comma + 1);
    }
    let payload = &data[comma + 1..];
    let payload_bytes = payload.as_bytes();
    let mut total = payload.len() as f64;
    let mut index = 0;
    while index < payload_bytes.len() {
        if payload_bytes[index] == b'%' {
            let Some(high) = payload_bytes.get(index + 1) else {
                return None;
            };
            let Some(low) = payload_bytes.get(index + 2) else {
                return None;
            };
            if !high.is_ascii_hexdigit() || !low.is_ascii_hexdigit() {
                return None;
            }
            total -= 2.0;
            index += 3;
        } else {
            index += 1;
        }
    }
    Some(total)
}

fn tool_content(state: &SessionMessageAssistantToolState) -> Option<&[ToolContent]> {
    match state {
        SessionMessageAssistantToolState::Completed(completed) => Some(&completed.content),
        SessionMessageAssistantToolState::Error(error) => error.content.as_deref(),
        _ => None,
    }
}

fn tool_input_text(state: &SessionMessageAssistantToolState) -> Option<String> {
    match state {
        SessionMessageAssistantToolState::Streaming(_) => None,
        SessionMessageAssistantToolState::Running(running) => serde_json::to_string(&running.input).ok(),
        SessionMessageAssistantToolState::Completed(completed) => serde_json::to_string(&completed.input).ok(),
        SessionMessageAssistantToolState::Error(error) => serde_json::to_string(&error.input).ok(),
        SessionMessageAssistantToolState::Unknown(_) => None,
    }
}

fn tool_input_size(state: &SessionMessageAssistantToolState, unit: TextUnit) -> f64 {
    tool_input_text(state).map_or(0.0, |text| measure_text(&text, unit))
}

fn tool_result_size(state: &SessionMessageAssistantToolState, unit: TextUnit) -> Option<f64> {
    let content = tool_content(state)?;
    let mut size: Option<f64> = None;
    for item in content {
        if let ToolContent::Text(text) = item {
            let measured = measure_text(&text.text, unit);
            size = Some(size.unwrap_or(0.0) + measured);
        }
    }
    size
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct AttachmentSizes {
    pub count: i64,
    pub known: i64,
    pub bytes: f64,
}

fn tool_attachments(state: &SessionMessageAssistantToolState) -> AttachmentSizes {
    let mut sizes = AttachmentSizes::default();
    let Some(content) = tool_content(state) else {
        return sizes;
    };
    for item in content {
        let ToolContent::File(file) = item else {
            continue;
        };
        sizes.count += 1;
        if let Some(bytes) = attachment_bytes(&file.uri) {
            sizes.known += 1;
            sizes.bytes += bytes;
        }
    }
    sizes
}

// ---------------------------------------------------------------------------
// Role buckets and context breakdown
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RoleKey {
    System,
    User,
    Assistant,
    ToolCall,
    ToolResult,
    Shell,
    Reasoning,
    Checkpoint,
    Other,
}

pub const ROLE_ORDER: [RoleKey; 9] = [
    RoleKey::System,
    RoleKey::User,
    RoleKey::Assistant,
    RoleKey::ToolCall,
    RoleKey::ToolResult,
    RoleKey::Shell,
    RoleKey::Reasoning,
    RoleKey::Checkpoint,
    RoleKey::Other,
];

impl RoleKey {
    pub fn label(self) -> &'static str {
        match self {
            Self::System => STRINGS.ctx_system,
            Self::User => STRINGS.ctx_user,
            Self::Assistant => STRINGS.ctx_assistant,
            Self::ToolCall => STRINGS.ctx_tool_call,
            Self::ToolResult => STRINGS.ctx_tool_result,
            Self::Shell => STRINGS.ctx_shell,
            Self::Reasoning => STRINGS.ctx_reasoning,
            Self::Checkpoint => STRINGS.ctx_checkpoint,
            Self::Other => STRINGS.ctx_other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct RoleBuckets {
    pub system: f64,
    pub user: f64,
    pub assistant: f64,
    pub tool_call: f64,
    pub tool_result: f64,
    pub shell: f64,
    pub reasoning: f64,
    pub checkpoint: f64,
    pub other: f64,
}

pub const EMPTY_ROLE_BUCKETS: RoleBuckets = RoleBuckets {
    system: 0.0,
    user: 0.0,
    assistant: 0.0,
    tool_call: 0.0,
    tool_result: 0.0,
    shell: 0.0,
    reasoning: 0.0,
    checkpoint: 0.0,
    other: 0.0,
};

impl RoleBuckets {
    pub fn get(&self, key: RoleKey) -> f64 {
        match key {
            RoleKey::System => self.system,
            RoleKey::User => self.user,
            RoleKey::Assistant => self.assistant,
            RoleKey::ToolCall => self.tool_call,
            RoleKey::ToolResult => self.tool_result,
            RoleKey::Shell => self.shell,
            RoleKey::Reasoning => self.reasoning,
            RoleKey::Checkpoint => self.checkpoint,
            RoleKey::Other => self.other,
        }
    }

    pub fn set(&mut self, key: RoleKey, value: f64) {
        match key {
            RoleKey::System => self.system = value,
            RoleKey::User => self.user = value,
            RoleKey::Assistant => self.assistant = value,
            RoleKey::ToolCall => self.tool_call = value,
            RoleKey::ToolResult => self.tool_result = value,
            RoleKey::Shell => self.shell = value,
            RoleKey::Reasoning => self.reasoning = value,
            RoleKey::Checkpoint => self.checkpoint = value,
            RoleKey::Other => self.other = value,
        }
    }

    pub fn add(&mut self, key: RoleKey, value: f64) {
        let current = self.get(key);
        self.set(key, current + value);
    }

    pub fn sum(&self) -> f64 {
        ROLE_ORDER.iter().map(|key| self.get(*key)).sum()
    }
}

fn measure_message_into(message: &SessionMessageInfo, unit: TextUnit, result: &mut RoleBuckets) {
    match message {
        SessionMessageInfo::System(value) => result.system += measure_text(&value.text, unit),
        SessionMessageInfo::Skill(value) => result.system += measure_text(&value.text, unit),
        SessionMessageInfo::User(value) => result.user += measure_text(&value.text, unit),
        SessionMessageInfo::Synthetic(value) => result.user += measure_text(&value.text, unit),
        SessionMessageInfo::Shell(value) => {
            result.shell += measure_text(&value.command, unit);
            if let Some(output) = value.output.as_ref() {
                result.shell += measure_text(&output.output, unit);
            }
        }
        SessionMessageInfo::Compaction(compaction) => match compaction {
            SessionMessageCompaction::Running(value) => result.checkpoint += measure_text(&value.summary, unit),
            SessionMessageCompaction::Completed(value) => result.checkpoint += measure_text(&value.summary, unit),
            SessionMessageCompaction::Failed(_) => {}
            SessionMessageCompaction::Unknown(value) => {
                if let Some(summary) = value.get("summary").and_then(Value::as_str) {
                    result.checkpoint += measure_text(summary, unit);
                }
            }
        },
        SessionMessageInfo::Assistant(message) => {
            let streamed = message.time.streamed.is_some() || message.time.completed.is_some();
            for item in &message.content {
                match item {
                    SessionMessageAssistantContentItem::Text(text) if streamed => {
                        result.assistant += measure_text(&text.text, unit);
                    }
                    SessionMessageAssistantContentItem::Reasoning(reasoning) if streamed => {
                        result.reasoning += measure_text(&reasoning.text, unit);
                    }
                    SessionMessageAssistantContentItem::Tool(tool) => {
                        result.tool_call += tool_input_size(&tool.state, unit);
                        result.tool_result += tool_result_size(&tool.state, unit).unwrap_or(0.0);
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

pub fn compute_role_buckets(messages: &[SessionMessageInfo], system_prompt_text: &str, unit: TextUnit) -> RoleBuckets {
    let mut sizes = EMPTY_ROLE_BUCKETS;
    sizes.system = measure_text(system_prompt_text, unit);
    for message in messages {
        measure_message_into(message, unit, &mut sizes);
    }
    sizes
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoleBreakdown {
    pub sizes: RoleBuckets,
    pub percentages: RoleBuckets,
    pub unit: TextUnit,
    pub has_fill: bool,
    pub approximate_share: bool,
}

pub fn role_breakdown(loaded: RoleBuckets, fill_tokens: f64, unit: TextUnit) -> RoleBreakdown {
    let loaded_size = loaded.sum();
    let fill = fill_tokens * if unit == TextUnit::Bytes { 4.0 } else { 1.0 };
    let has_fill = fill.is_finite() && fill > 0.0;
    let other = if has_fill { (fill - loaded_size).max(0.0) } else { 0.0 };
    let mut sizes = loaded;
    sizes.other = other;
    let total = loaded_size + other;
    let percentages = if total > 0.0 {
        let mut percentages = EMPTY_ROLE_BUCKETS;
        for key in ROLE_ORDER {
            percentages.set(key, sizes.get(key) / total * 100.0);
        }
        percentages
    } else {
        EMPTY_ROLE_BUCKETS
    };
    RoleBreakdown { sizes, percentages, unit, has_fill, approximate_share: unit == TextUnit::Tokens || other > 0.0 }
}

// ---------------------------------------------------------------------------
// Tools usage
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct ToolUsage {
    pub tool: String,
    pub count: i64,
    pub running: i64,
    pub failed: i64,
    pub size: Option<TextSize>,
    pub attachments: AttachmentSizes,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolAttachmentParts {
    pub count: String,
    pub size: TextParts,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolUsageParts {
    pub calls: String,
    pub running: String,
    pub failed: String,
    pub size: TextParts,
    pub attachments: Option<ToolAttachmentParts>,
}

pub fn format_tool_usage_parts(tool: &ToolUsage) -> ToolUsageParts {
    let attachments = tool.attachments;
    let partial = attachments.known < attachments.count;
    let attachment_size = if attachments.count > 0 {
        let total = if attachments.known > 0 {
            Some(TextSize { value: attachments.bytes, unit: TextUnit::Bytes })
        } else {
            None
        };
        Some(ToolAttachmentParts {
            count: format!("×{}", attachments.count),
            size: format_text_size(total, if partial { "≥" } else { "" }),
        })
    } else {
        None
    };
    ToolUsageParts {
        calls: format!("×{}", tool.count),
        running: if tool.running > 0 { format!("×{}", tool.running) } else { String::new() },
        failed: if tool.failed > 0 { format!("×{}", tool.failed) } else { String::new() },
        size: format_text_size(tool.size, ""),
        attachments: attachment_size,
    }
}

pub fn count_tool_usage(messages: &[SessionMessageInfo], unit: Option<TextUnit>) -> Vec<ToolUsage> {
    let mut tools: Vec<ToolUsage> = Vec::new();
    for message in messages {
        let SessionMessageInfo::Assistant(assistant) = message else {
            continue;
        };
        for item in &assistant.content {
            let SessionMessageAssistantContentItem::Tool(part) = item else {
                continue;
            };
            let index = match tools.iter().position(|tool| tool.tool == part.name) {
                Some(index) => index,
                None => {
                    tools.push(ToolUsage {
                        tool: part.name.clone(),
                        count: 0,
                        running: 0,
                        failed: 0,
                        size: None,
                        attachments: AttachmentSizes::default(),
                    });
                    tools.len() - 1
                }
            };
            let tool = &mut tools[index];
            tool.count += 1;
            match &part.state {
                SessionMessageAssistantToolState::Streaming(_) | SessionMessageAssistantToolState::Running(_) => {
                    tool.running += 1;
                }
                SessionMessageAssistantToolState::Error(_) => tool.failed += 1,
                _ => {}
            }
            if let Some(unit) = unit {
                let total = tool.size.map_or(0.0, |size| size.value)
                    + tool_input_size(&part.state, unit)
                    + tool_result_size(&part.state, unit).unwrap_or(0.0);
                tool.size = Some(TextSize { unit, value: total });
                let attachments = tool_attachments(&part.state);
                tool.attachments.count += attachments.count;
                tool.attachments.known += attachments.known;
                tool.attachments.bytes += attachments.bytes;
            }
        }
    }
    tools.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| locale_compare(&a.tool, &b.tool)));
    tools
}

// ---------------------------------------------------------------------------
// Skills usage
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct SkillUsage {
    pub id: String,
    pub name: String,
    pub count: i64,
    pub size: Option<TextSize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SkillUsageParts {
    pub multiplier: String,
    pub size: TextParts,
}

pub fn format_skill_usage_parts(skill: &SkillUsage) -> SkillUsageParts {
    SkillUsageParts { multiplier: format!("×{}", skill.count), size: format_text_size(skill.size, "") }
}

struct SkillLoad {
    id: String,
    name: String,
    size: Option<TextSize>,
}

pub fn compute_skill_usage(messages: &[SessionMessageInfo], unit: Option<TextUnit>) -> Vec<SkillUsage> {
    let mut loads: Vec<SkillLoad> = Vec::new();
    for message in messages {
        match message {
            SessionMessageInfo::User(user) => {
                let mut seen: HashSet<String> = HashSet::new();
                if let Some(skills) = &user.skills {
                    for skill in skills {
                        let id = skill.id.0.clone();
                        if !seen.insert(id.clone()) {
                            continue;
                        }
                        let size = unit.and_then(|unit| {
                            skill.text.as_ref().map(|text| TextSize { unit, value: measure_text(text, unit) })
                        });
                        loads.push(SkillLoad { id, name: skill.name.0.clone(), size });
                    }
                }
            }
            SessionMessageInfo::Skill(skill) => {
                let size = unit.map(|unit| TextSize { unit, value: measure_text(&skill.text, unit) });
                loads.push(SkillLoad { id: skill.skill.0.clone(), name: skill.name.0.clone(), size });
            }
            SessionMessageInfo::Assistant(assistant) => {
                for item in &assistant.content {
                    let SessionMessageAssistantContentItem::Tool(part) = item else {
                        continue;
                    };
                    let SessionMessageAssistantToolState::Completed(completed) = &part.state else {
                        continue;
                    };
                    if part.name != "skill" {
                        continue;
                    }
                    let Some(id) = completed.input.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    if id.is_empty() {
                        continue;
                    }
                    let name = completed
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| id.to_owned());
                    let size =
                        unit.and_then(|unit| tool_result_size(&part.state, unit).map(|value| TextSize { unit, value }));
                    loads.push(SkillLoad { id: id.to_owned(), name, size });
                }
            }
            _ => {}
        }
    }
    let mut skills: Vec<SkillUsage> = Vec::new();
    for load in loads {
        if let Some(current) = skills.iter_mut().find(|skill| skill.id == load.id) {
            current.count += 1;
            if let Some(size) = load.size {
                if current.size.is_none_or(|existing| size.value > existing.value) {
                    current.size = Some(size);
                }
            }
        } else {
            skills.push(SkillUsage { id: load.id, name: load.name, count: 1, size: load.size });
        }
    }
    skills.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| locale_compare(&a.name, &b.name)));
    skills
}

// ---------------------------------------------------------------------------
// View rows and header summaries
// ---------------------------------------------------------------------------

pub type FoldState = HashMap<String, bool>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenField {
    Input,
    CachedInput,
    CacheWrite,
    Output,
    Reasoning,
}

impl TokenField {
    pub fn label(self) -> &'static str {
        match self {
            Self::Input => STRINGS.miss,
            Self::CachedInput => STRINGS.read,
            Self::CacheWrite => STRINGS.write,
            Self::Output => STRINGS.out,
            Self::Reasoning => STRINGS.reasoning,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TokenDetailRow {
    pub field: TokenField,
    pub label: &'static str,
    pub value: String,
    pub suffix: &'static str,
}

impl TokenDetailRow {
    pub fn text(&self) -> String {
        format!("{}{}", self.value, self.suffix)
    }
}

pub fn token_detail_rows(snapshot: &SessionSnapshot) -> Vec<TokenDetailRow> {
    let row = |field: TokenField, value: f64| TokenDetailRow {
        field,
        label: field.label(),
        value: format_token_count(value),
        suffix: " tok",
    };
    let mut rows = vec![row(TokenField::Input, snapshot.input)];
    if snapshot.cache_read > 0.0 {
        rows.push(row(TokenField::CachedInput, snapshot.cache_read));
    }
    if snapshot.cache_write > 0.0 {
        rows.push(row(TokenField::CacheWrite, snapshot.cache_write));
    }
    rows.push(row(TokenField::Output, snapshot.output));
    if snapshot.reasoning > 0.0 {
        rows.push(row(TokenField::Reasoning, snapshot.reasoning));
    }
    rows
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContextRow {
    pub key: RoleKey,
    pub label: &'static str,
    /// Raw share column text (for example `~12.3%`), without alignment padding.
    pub share: String,
    /// Raw size number text (without suffix).
    pub size: String,
    /// Size suffix (`K`, ` KiB`, ...).
    pub suffix: String,
    /// Aligned numeric value combining share and right-aligned size.
    pub value: String,
    /// Padding after the suffix to align byte-unit columns.
    pub trailing_padding: String,
}

impl ContextRow {
    pub fn display_value(&self) -> DisplayValue {
        DisplayValue {
            value: self.value.clone(),
            suffix: self.suffix.clone(),
            trailing_padding: self.trailing_padding.clone(),
        }
    }
}

pub fn build_context_rows(breakdown: &RoleBreakdown, show_size: bool, show_percent: bool) -> Vec<ContextRow> {
    struct RawRow {
        key: RoleKey,
        label: &'static str,
        share: String,
        size: String,
        suffix: String,
    }
    let mut raw: Vec<RawRow> = Vec::new();
    for key in ROLE_ORDER {
        if key != RoleKey::Other && !(breakdown.sizes.get(key) > 0.0) {
            continue;
        }
        let label = key.label();
        if key == RoleKey::Other && !breakdown.has_fill {
            raw.push(RawRow {
                key,
                label,
                share: if show_size { String::new() } else { "—".to_owned() },
                size: if show_size { "—".to_owned() } else { String::new() },
                suffix: String::new(),
            });
            continue;
        }
        let share = if show_percent {
            format!(
                "{}{}",
                if breakdown.approximate_share || key == RoleKey::Other { "~" } else { "" },
                format_percent_one_decimal(breakdown.percentages.get(key))
            )
        } else {
            String::new()
        };
        if !show_size {
            raw.push(RawRow { key, label, share, size: String::new(), suffix: String::new() });
            continue;
        }
        let parts = format_text_size(
            Some(TextSize { unit: breakdown.unit, value: breakdown.sizes.get(key) }),
            if key == RoleKey::Other { "~" } else { "" },
        );
        raw.push(RawRow { key, label, share, size: parts.value, suffix: parts.suffix });
    }
    let share_width = column_width(&raw.iter().map(|row| row.share.clone()).collect::<Vec<_>>());
    let size_columns: Vec<String> =
        raw.iter()
            .map(|row| {
                if breakdown.unit == TextUnit::Tokens {
                    format!("{}{}", row.size, row.suffix)
                } else {
                    row.size.clone()
                }
            })
            .collect();
    let size_width = column_width(&size_columns);
    let suffix_width = if breakdown.unit == TextUnit::Bytes {
        column_width(&raw.iter().map(|row| row.suffix.clone()).collect::<Vec<_>>())
    } else {
        0
    };
    raw.into_iter()
        .zip(size_columns)
        .map(|(row, size_column)| {
            let share_part = if share_width > 0 {
                format!("{}{}", column_padding(&row.share, share_width), row.share)
            } else {
                String::new()
            };
            let gap_part = if share_width > 0 && size_width > 0 { "  " } else { "" };
            let size_padding = column_padding(&size_column, size_width);
            let value = format!("{share_part}{gap_part}{size_padding}{}", row.size);
            let trailing_padding = column_padding(&row.suffix, suffix_width);
            ContextRow {
                key: row.key,
                label: row.label,
                share: row.share,
                size: row.size,
                suffix: row.suffix,
                value,
                trailing_padding,
            }
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct RateRow {
    pub field: TokenField,
    pub label: &'static str,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NextTierRow {
    pub label: &'static str,
    pub threshold: f64,
    pub value: TextParts,
}

impl NextTierRow {
    pub fn text(&self) -> String {
        self.value.full()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelDisplay {
    pub name: String,
    pub family: Option<String>,
    pub limit: ModelInfoLimit,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolRow {
    pub label: String,
    pub calls: String,
    pub running: String,
    pub failed: String,
    pub counters: String,
    pub size: TextParts,
    pub size_text: String,
    pub is_attachment: bool,
}

impl ToolRow {
    pub fn detail_name_column(&self, row_width: i64, counter_width: i64, size_width: i64) -> String {
        detail_name_column(&self.label, row_width, counter_width, size_width)
    }
}

pub fn build_tool_rows(tools: &[ToolUsage]) -> (Vec<ToolRow>, i64, i64) {
    let mut rows: Vec<ToolRow> = Vec::new();
    for tool in tools {
        let parts = format_tool_usage_parts(tool);
        let counters = [
            if parts.running.is_empty() { String::new() } else { format!("⠋{}", parts.running) },
            parts.failed.clone(),
            parts.calls.clone(),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
        rows.push(ToolRow {
            label: tool.tool.clone(),
            calls: parts.calls.clone(),
            running: parts.running,
            failed: parts.failed,
            counters,
            size_text: parts.size.full(),
            size: parts.size,
            is_attachment: false,
        });
        if let Some(attachments) = parts.attachments {
            let counters = attachments.count.clone();
            rows.push(ToolRow {
                label: "└─ attachments".to_owned(),
                calls: attachments.count,
                running: String::new(),
                failed: String::new(),
                counters,
                size_text: attachments.size.full(),
                size: attachments.size,
                is_attachment: true,
            });
        }
    }
    let counter_width = column_width(&rows.iter().map(|row| row.counters.clone()).collect::<Vec<_>>());
    let size_width = column_width(&rows.iter().map(|row| row.size_text.clone()).collect::<Vec<_>>());
    (rows, counter_width, size_width)
}

#[derive(Clone, Debug, PartialEq)]
pub struct SkillRow {
    pub id: String,
    pub name: String,
    pub multiplier: String,
    pub size: TextParts,
    pub size_text: String,
}

impl SkillRow {
    pub fn detail_name_column(&self, row_width: i64, multiplier_width: i64, size_width: i64) -> String {
        detail_name_column(&self.name, row_width, multiplier_width, size_width)
    }
}

pub fn build_skill_rows(skills: &[SkillUsage]) -> (Vec<SkillRow>, i64, i64) {
    let rows: Vec<SkillRow> = skills
        .iter()
        .map(|skill| {
            let parts = format_skill_usage_parts(skill);
            SkillRow {
                id: skill.id.clone(),
                name: skill.name.clone(),
                multiplier: parts.multiplier,
                size_text: parts.size.full(),
                size: parts.size,
            }
        })
        .collect();
    let multiplier_width = column_width(&rows.iter().map(|row| row.multiplier.clone()).collect::<Vec<_>>());
    let size_width = column_width(&rows.iter().map(|row| row.size_text.clone()).collect::<Vec<_>>());
    (rows, multiplier_width, size_width)
}

pub const STATUS_PREFIX_COLUMNS: i64 = 2;
pub const TITLE_TOKEN_GAP: i64 = 1;
pub const MIN_RETAINED_LABEL_GRAPHEMES: usize = 5;

fn collapse_whitespace_js(text: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for c in text.chars() {
        if is_whitespace(c) {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
        }
    }
    out
}

pub fn sub_agent_name(sub: &SubAgentSummary) -> String {
    if let Some(name) = sub.agent_name.as_deref().filter(|name| !name.is_empty()) {
        return name.to_owned();
    }
    if let Some(id) = sub.agent_id.as_deref().filter(|id| !id.is_empty()) {
        return id.to_owned();
    }
    "Sub-agent".to_owned()
}

pub fn child_title(sub: &SubAgentSummary) -> String {
    if let Some(title) = sub.title.as_deref() {
        let collapsed = collapse_whitespace_js(title);
        if !collapsed.is_empty() {
            return collapsed;
        }
    }
    sub_agent_name(sub)
}

#[derive(Clone, Debug, PartialEq)]
pub struct SubAgentDetails {
    pub speed: Option<TextParts>,
    pub cost: String,
}

pub fn format_sub_agent_details(
    sub: &SubAgentSummary,
    show_speed: bool,
    cost_config: &CostDisplayConfig,
) -> SubAgentDetails {
    let speed = if show_speed { sub.speed.filter(|speed| *speed > 0.0).map(format_token_speed) } else { None };
    let cost = if sub.cost > 0.0 { format_cost(sub.cost, false, cost_config) } else { String::new() };
    SubAgentDetails { speed, cost }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SubAgentFittedDetails {
    pub model: String,
    pub id: String,
    pub speed: Option<TextParts>,
    pub cost: String,
}

pub fn fit_sub_agent_details(
    width: i64,
    base_model: &str,
    variant: &str,
    session_id: &str,
    details: &SubAgentDetails,
    measure: &dyn Fn(&str) -> i64,
) -> SubAgentFittedDetails {
    let cost_width = if details.cost.is_empty() { 0 } else { measure(&details.cost) + 1 };
    let model_with_cost = if cost_width > 0 {
        fit_model_name(base_model, width - cost_width, MIN_RETAINED_MODEL_GRAPHEMES, measure)
    } else {
        None
    };
    let cost = if model_with_cost.is_none() { String::new() } else { details.cost.clone() };
    let mut remaining = (width - if cost.is_empty() { 0 } else { cost_width }).max(0);
    let full_model = format!("{base_model}{variant}");
    let model = if measure(&full_model) <= remaining {
        full_model
    } else {
        model_with_cost.or_else(|| fit_model_name(base_model, remaining, 0, measure)).unwrap_or_default()
    };
    remaining -= measure(&model);
    let id_width = if session_id.is_empty() { 0 } else { measure(session_id) + 1 };
    let id = if remaining >= id_width { session_id.to_owned() } else { String::new() };
    if !id.is_empty() {
        remaining -= id_width;
    }
    let speed = match &details.speed {
        Some(speed) if remaining > measure(&speed.full()) => Some(speed.clone()),
        _ => None,
    };
    SubAgentFittedDetails { model, id, speed, cost }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentTitleFit {
    pub label: String,
    pub show_tokens: bool,
}

pub fn fit_agent_title(title: &str, columns: i64, token_columns: i64, measure: &dyn Fn(&str) -> i64) -> AgentTitleFit {
    let label_with_tokens = fit_visual_label(
        title,
        columns - token_columns - TITLE_TOKEN_GAP,
        Keep::Start,
        MIN_RETAINED_LABEL_GRAPHEMES,
        measure,
    );
    match label_with_tokens {
        Some(label) => AgentTitleFit { label, show_tokens: true },
        None => AgentTitleFit {
            label: fit_visual_label(title, columns, Keep::Start, 0, measure).unwrap_or_default(),
            show_tokens: false,
        },
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SubAgentRowView {
    pub summary: SubAgentSummary,
    pub status: AgentStatus,
    pub title: String,
    pub agent_name: String,
    pub tokens: TextParts,
    pub tokens_text: String,
    pub title_fit: AgentTitleFit,
    pub detail_fit: SubAgentFittedDetails,
    pub model_color: String,
}

pub fn sub_agent_row_view(
    sub: &SubAgentSummary,
    display: &DisplayConfig,
    cost_config: &CostDisplayConfig,
    gauge: i64,
) -> SubAgentRowView {
    let title = child_title(sub);
    let agent_name = sub_agent_name(sub);
    let tokens = format_token_count_compact_parts(sub.context_used.unwrap_or(0.0));
    let tokens_text = tokens.full();
    let label_columns = gauge - STATUS_PREFIX_COLUMNS - visual_width(&sub.name_prefix);
    let title_fit = fit_agent_title(&title, label_columns, visual_width(&tokens_text), &|text| visual_width(text));
    let base_model = {
        let name = display_model_name(&sub.model);
        if name.is_empty() { "Unknown model".to_owned() } else { name }
    };
    let variant = display_variant(sub.variant.as_deref());
    let session_id = if display.agent_detail.session_id { session_id_tail(&sub.id, 5) } else { String::new() };
    let details = format_sub_agent_details(sub, display.agent_detail.speed, cost_config);
    let width = gauge - visual_width(&sub.detail_prefix);
    let detail_fit =
        fit_sub_agent_details(width, &base_model, &variant, &session_id, &details, &|text| visual_width(text));
    let model_color = model_row_color(&sub.model, &sub.provider_id);
    SubAgentRowView {
        summary: sub.clone(),
        status: agent_status(sub.running, sub.outcome),
        title,
        agent_name,
        tokens,
        tokens_text,
        title_fit,
        detail_fit,
        model_color,
    }
}

pub fn context_summary(fill: &ContextFill, color: Ink) -> Option<Vec<SummaryPart>> {
    if !(fill.used > 0.0) {
        return None;
    }
    let tokens = format_token_count_compact_parts(fill.used);
    let text = if fill.limit > 0.0 {
        format!("{} ({})", tokens.full(), format_percent_one_decimal(fill.pct))
    } else {
        tokens.full()
    };
    Some(vec![SummaryPart::text(text, color)])
}

pub fn cost_summary(amount: f64, config: &CostDisplayConfig, show_zero: bool, color: Ink) -> Option<Vec<SummaryPart>> {
    let text = format_cost(amount, show_zero, config);
    if text.is_empty() { None } else { Some(vec![SummaryPart::text(text, color)]) }
}

/// Prefixes a spinner and the running count while any work is in progress.
pub fn activity_summary(running: i64, rest: Option<Vec<SummaryPart>>, text: Ink, muted: Ink) -> Vec<SummaryPart> {
    let activity = if running > 0 {
        Some(vec![
            SummaryPart::Spinner { color: text.clone() },
            SummaryPart::text(number_to_string(running as f64), text),
        ])
    } else {
        None
    };
    join_summary(vec![activity, rest], muted)
}

/// Total of the known sizes; `≥` marks a byte total that misses some items.
pub fn text_size_summary(items: &[Option<TextSize>], color: Ink) -> Vec<SummaryPart> {
    let sizes: Vec<TextSize> = items.iter().filter_map(|size| *size).collect();
    let total =
        sizes.first().map(|first| TextSize { unit: first.unit, value: sizes.iter().map(|size| size.value).sum() });
    let qualifier = if sizes.len() < items.len() { "≥" } else { "" };
    let parts = format_text_size(total, qualifier);
    vec![SummaryPart::text(parts.full(), color)]
}

/// Model name cut from the start to fit, followed by a non-default variant that always stays.
pub fn model_summary(
    model: &str,
    variant: Option<&str>,
    columns: usize,
    model_color: Ink,
    variant_color: Ink,
    measure: &dyn Fn(&str) -> i64,
) -> Option<Vec<SummaryPart>> {
    if model.is_empty() {
        return None;
    }
    let suffix = display_variant(variant);
    let name = fit_model_name(model, columns as i64 - measure(&suffix), 0, measure).unwrap_or_default();
    let mut parts = vec![SummaryPart::text(name, model_color)];
    if !suffix.is_empty() {
        parts.push(SummaryPart::text(suffix, variant_color));
    }
    Some(parts)
}

pub fn speed_summary(
    now: &StreamingNow,
    last_speed: f64,
    last_label: &str,
    live_color: Ink,
    muted: Ink,
) -> Option<Vec<SummaryPart>> {
    let display = format_streaming_now_display(now.phase, now.speed, "");
    if display.tone == StreamingTone::Live {
        return Some(vec![SummaryPart::text(format!("{}{}", display.value, display.suffix), live_color)]);
    }
    if last_speed > 0.0 {
        return Some(vec![SummaryPart::text(
            format!("{} {}", last_label, format_token_speed(last_speed).full()),
            muted,
        )]);
    }
    None
}

/// Lifetime cost, or lifetime tokens when the session has usage without a reported cost.
pub fn session_summary(
    snapshot: &SessionSnapshot,
    config: &CostDisplayConfig,
    success: Ink,
    muted: Ink,
    unit: &str,
) -> Option<Vec<SummaryPart>> {
    if let Some(cost) = cost_summary(snapshot.cost, config, false, success) {
        return Some(cost);
    }
    let tokens = snapshot.input + snapshot.output + snapshot.reasoning + snapshot.cache_read + snapshot.cache_write;
    if !(tokens > 0.0) {
        return None;
    }
    let parts = format_token_count_compact_parts(tokens);
    Some(vec![SummaryPart::text(format!("{}{} {}", parts.value, parts.suffix, unit), muted)])
}

/// Time since the last cache activity, in the TTL status color.
pub fn ttl_summary(state: Option<&CacheTtlState>) -> Option<Vec<SummaryPart>> {
    state.map(|state| vec![SummaryPart::text(format_cache_ttl(state), Ink::token(state.status.level.palette()))])
}

// ---------------------------------------------------------------------------
// Usage computation
// ---------------------------------------------------------------------------

pub struct UsageInput<'a> {
    pub turns: usize,
    pub context: &'a [SessionMessageInfo],
    pub context_used: f64,
    pub prompt_tokens: f64,
    pub main: &'a SessionSnapshot,
    pub sub_agents: &'a [SubAgentSummary],
    pub models: &'a [ModelInfo],
    pub first_output_time: &'a HashMap<String, f64>,
    pub ttft_ms: &'a HashMap<String, f64>,
    pub system_prompt_text: &'a str,
    pub config: &'a PluginConfig,
    pub panel_open: bool,
    pub sections: &'a SectionVisibility,
    pub folds: &'a FoldState,
    pub streaming_now: &'a StreamingNow,
    pub retry_count: i64,
    pub agent_popup_style: AgentPopupStyle,
}

#[derive(Clone, Debug)]
pub struct ComputedUsage {
    pub config: PluginConfig,
    pub sections: SectionVisibility,
    pub agent_popup_style: AgentPopupStyle,
    pub gauge: i64,

    // Root session and subagents
    pub main: SessionSnapshot,
    pub subs: Vec<SubAgentSummary>,
    pub main_has_stats: bool,
    pub has_data: bool,

    // Cache
    pub per_call: HitTrend,
    pub hit_label: &'static str,
    pub hit_percent: f64,
    pub trend_percent: f64,
    pub has_trend: bool,
    pub pct_label: String,
    pub trend_label: String,
    pub bar: String,
    pub hit_color_role: PaletteKey,
    pub trend_color_role: PaletteKey,
    pub collapsed_hit_summary: String,
    pub session_pct: String,

    // Context
    pub context_fill: ContextFill,
    pub context_fill_used: TextParts,
    pub context_fill_limit: TextParts,
    pub context_fill_pct_label: String,
    pub context_fill_text: String,
    pub turns: usize,
    pub compaction: CompactionInfo,
    pub compaction_presentation: CompactionPresentation,
    pub compaction_reason: Option<String>,
    pub context_breakdown: Option<RoleBreakdown>,
    pub context_rows: Vec<ContextRow>,

    // Session usage and pricing
    pub pricing: PricingInfo,
    pub last_turn_cost: f64,
    pub last_turn_cost_display: String,
    pub saved_display: String,
    pub main_cost_display: String,
    pub session_token_rows: Vec<TokenDetailRow>,

    // Model
    pub model_short: String,
    pub provider_name: String,
    pub model_info: Option<ModelDisplay>,
    pub model_display_name: Option<String>,
    pub provider_display: String,
    pub model_row_color: String,
    pub model_family: Option<ModelFamilyId>,
    pub model_variant_suffix: String,
    pub model_limits: Option<String>,
    pub model_limits_text: Option<String>,
    pub pricing_tier_label: String,
    pub pricing_rows: Vec<RateRow>,
    pub next_tier: Option<NextTierRow>,

    // Tools
    pub tools: Vec<ToolUsage>,
    pub tool_rows: Vec<ToolRow>,
    pub tool_counter_width: i64,
    pub tool_size_width: i64,
    pub tools_header_suffix: Option<String>,
    pub tools_summary_calls: i64,
    pub tools_summary_running: i64,

    // Skills
    pub skills: Vec<SkillUsage>,
    pub skill_rows: Vec<SkillRow>,
    pub skill_multiplier_width: i64,
    pub skill_size_width: i64,
    pub skills_header_suffix: Option<String>,

    // Speed
    pub last_speed: f64,
    pub avg_speed: f64,
    pub last_speed_display: TextParts,
    pub avg_speed_display: TextParts,
    pub sparkline: String,
    pub last_ttft: Option<f64>,
    pub last_ttft_label: String,
    pub now_display: StreamingNowDisplay,
    pub retry_count: i64,
    pub streaming_now: StreamingNow,

    // Subagents
    pub total_sub_cost: f64,
    pub subs_saved: f64,
    pub subs_saved_display: String,
    pub sub_cost_display: String,
    pub sub_total: SessionSnapshot,
    pub sub_token_rows: Vec<TokenDetailRow>,
    pub sub_rows: Vec<SubAgentRowView>,
    pub subs_header_suffix: Option<String>,
}

pub fn compute_usage(input: &UsageInput<'_>) -> ComputedUsage {
    let config = input.config.clone();
    let cost_config = config.cost;
    let sections = *input.sections;
    let display = config.display;
    let styles = &display;
    let detail_unit = if config.estimate_tokens { TextUnit::Tokens } else { TextUnit::Bytes };
    let context_unit = if input.panel_open
        && sections.context
        && fold_open(input.folds, "context", true)
        && styles.context_breakdown.enable
        && (styles.context_breakdown.show_size || styles.context_breakdown.show_percent)
    {
        Some(if config.context_estimate_tokens { TextUnit::Tokens } else { TextUnit::Bytes })
    } else {
        None
    };
    let tools_unit = if input.panel_open && sections.tools && fold_open(input.folds, "tools", false) {
        Some(detail_unit)
    } else {
        None
    };
    let skills_unit = if input.panel_open && sections.skills { Some(detail_unit) } else { None };

    let gutter = if styles.panel_border { PANEL_GUTTER } else { 0 };
    let section_inset = if styles.panel_border { 0 } else { HEADER_PREFIX };
    let gauge = DEFAULT_PANEL_WIDTH - gutter - 2 * section_inset;

    let main = input.main.clone();
    let subs = input.sub_agents.to_vec();
    let assistants = assistant_messages(input.context);

    let main_has_stats = main_session_has_stats(&main);
    let has_data = main_has_stats || !subs.is_empty() || (sections.context && input.turns > 0);

    // Cache
    let per_call = compute_per_call_hit_trend(&assistants);
    let hit_label = STRINGS.hit;
    let hit_percent = per_call.hit_percent;
    let trend_percent = per_call.trend_percent;
    let has_trend = per_call.has_trend;
    let pct_label = format_percent_one_decimal(hit_percent);
    let trend_label = if has_trend { format_trend_label(trend_percent) } else { String::new() };
    let hit_color_role = if hit_percent >= 85.0 {
        PaletteKey::Success
    } else if hit_percent >= 70.0 {
        PaletteKey::Warning
    } else {
        PaletteKey::Muted
    };
    let trend_color_role = if trend_percent.abs() < 0.05 {
        PaletteKey::Text
    } else if trend_percent > 0.0 {
        PaletteKey::Success
    } else {
        PaletteKey::Error
    };
    let bar_width = compute_hit_bar_width(hit_label, gauge, &trend_label, has_trend);
    let bar = format_hit_bar(hit_percent / 100.0, bar_width.max(0) as usize);
    let collapsed_hit_summary = format!("{} {}", format_percent_one_decimal(hit_percent), STRINGS.hit_folded);
    let session_pct = format_ratio_as_percent(cache_hit_ratio(main.cache_read, main.input));

    // Context
    let context_limit = lookup_context_limit(input.models, Some(&main.provider_id), Some(&main.model));
    let context_fill = ContextFill {
        used: input.context_used,
        limit: context_limit,
        pct: if context_limit > 0.0 { input.context_used / context_limit * 100.0 } else { 0.0 },
    };
    let context_fill_used = format_token_count_compact_parts(context_fill.used);
    let context_fill_limit = format_token_count_compact_parts(context_fill.limit);
    let context_fill_pct_label = format_percent_one_decimal(context_fill.pct);
    let context_fill_text =
        format!("{} / {} ({})", context_fill_used.full(), context_fill_limit.full(), context_fill_pct_label);
    let compaction = detect_compaction(input.context);
    let compaction_presentation = compaction_presentation(&compaction);
    let compaction_reason = compaction.reason.as_ref().map(|reason| reason.as_str().to_owned());
    let context_breakdown = context_unit.map(|unit| {
        let loaded = compute_role_buckets(input.context, input.system_prompt_text, unit);
        role_breakdown(loaded, input.context_used, unit)
    });
    let context_rows = match &context_breakdown {
        Some(breakdown) => {
            build_context_rows(breakdown, styles.context_breakdown.show_size, styles.context_breakdown.show_percent)
        }
        None => Vec::new(),
    };

    // Session usage and pricing
    let pricing =
        compute_pricing(input.models, Some(&main.provider_id), Some(&main.model), main.cache_read, input.prompt_tokens);
    let last_turn_cost = assistants
        .iter()
        .rev()
        .find(|message| message.time.completed.is_some())
        .and_then(|message| message.cost)
        .unwrap_or(0.0);
    let last_turn_cost_display = format_cost(last_turn_cost, false, &cost_config);
    let saved_display = format_estimated_cost(pricing.saved, &cost_config);
    let main_cost_display = format_cost(main.cost, false, &cost_config);
    let session_token_rows = token_detail_rows(&main);

    // Model
    let model_short = short_model_name(&main.model);
    let provider_name = main.provider_id.clone();
    let model_lookup = lookup_model(input.models, Some(&main.provider_id), Some(&main.model));
    let model_info = model_lookup.map(|model| ModelDisplay {
        name: model.name.clone(),
        family: model.family.clone(),
        limit: model.limit.clone(),
    });
    let model_display_name = model_info.as_ref().filter(|info| info.name != model_short).map(|info| info.name.clone());
    let provider_display =
        match model_info.as_ref().and_then(|info| info.family.as_deref()).filter(|family| !family.is_empty()) {
            Some(family) => format!("{provider_name} · {family}"),
            None => provider_name.clone(),
        };
    let model_row_color = model_row_color(&model_short, &provider_name);
    let model_family = model_family_id(&model_short, &provider_name);
    let model_variant_suffix =
        format!("#{}", main.variant.as_deref().filter(|variant| !variant.is_empty()).unwrap_or("default"));
    let model_limits_text = model_info.as_ref().map(|info| format_model_limits(&info.limit));
    let pricing_tier_label =
        if pricing.tier_active { format!("{}{}", STRINGS.rate, STRINGS.tier_suffix) } else { STRINGS.rate.to_owned() };
    let mut pricing_rows = Vec::new();
    if pricing.input_rate > 0.0 {
        let rate = |field: TokenField, amount: f64| RateRow {
            field,
            label: field.label(),
            value: format!("{}/M", format_rate(amount, &cost_config)),
        };
        pricing_rows.push(rate(TokenField::Input, pricing.input_rate));
        pricing_rows.push(rate(TokenField::CachedInput, pricing.cache_read_rate));
        pricing_rows.push(rate(TokenField::CacheWrite, pricing.cache_write_rate));
        pricing_rows.push(rate(TokenField::Output, pricing.output_rate));
    }
    let next_tier = if pricing.input_rate > 0.0 {
        pricing.next_threshold.map(|threshold| NextTierRow {
            label: "Next tier:",
            threshold,
            value: TextParts { value: format_token_count_compact(threshold), suffix: format!(" {}", STRINGS.tok) },
        })
    } else {
        None
    };

    // Tools: rows are only rendered while the Tools section is open and expanded.
    let tools = count_tool_usage(input.context, tools_unit);
    let (tool_rows, tool_counter_width, tool_size_width) =
        if tools_unit.is_some() { build_tool_rows(&tools) } else { (Vec::new(), 0, 0) };
    let tools_header_suffix = if tools.is_empty() { None } else { Some(format!(" ({})", tools.len())) };
    let tools_summary_calls = tools.iter().map(|tool| tool.count).sum();
    let tools_summary_running = tools.iter().map(|tool| tool.running).sum();

    // Skills: sizes are still needed for the collapsed summary even while the section is folded.
    let skills = compute_skill_usage(input.context, skills_unit);
    let (skill_rows, skill_multiplier_width, skill_size_width) =
        if skills_unit.is_some() && fold_open(input.folds, "skills", false) {
            build_skill_rows(&skills)
        } else {
            (Vec::new(), 0, 0)
        };
    let skills_header_suffix = if skills.is_empty() { None } else { Some(format!(" ({})", skills.len())) };

    // Speed
    let last_speed = {
        let mut found = 0.0;
        for message in assistants.iter().rev() {
            let timing = timing_from_assistant_message(message);
            let first_output = input.first_output_time.get(message.id.as_str()).copied();
            let Some(duration) = generation_duration_ms(&timing, first_output) else {
                continue;
            };
            let output = message.tokens.as_ref().map_or(0.0, |tokens| tokens.output);
            let reasoning = message.tokens.as_ref().map_or(0.0, |tokens| tokens.reasoning);
            let speed = compute_token_speed(output, reasoning, duration);
            if speed > 0.0 {
                found = speed;
                break;
            }
        }
        found
    };
    let avg_speed = compute_avg_token_speed(&assistants, Some(input.first_output_time));
    let mut records: Vec<SpeedRecord> = Vec::new();
    for message in assistants.iter().rev() {
        if records.len() >= 7 {
            break;
        }
        let timing = timing_from_assistant_message(message);
        let first_output = input.first_output_time.get(message.id.as_str()).copied();
        let Some(duration) = generation_duration_ms(&timing, first_output) else {
            continue;
        };
        let output = message.tokens.as_ref().map_or(0.0, |tokens| tokens.output)
            + message.tokens.as_ref().map_or(0.0, |tokens| tokens.reasoning);
        if duration < 500.0 || output <= 0.0 {
            continue;
        }
        records.push(SpeedRecord { duration_ms: Some(duration), output: Some(output) });
    }
    records.reverse();
    let speed_values = collect_speed_values(&records, 7);
    let sparkline = format_sparkline(&speed_values, 7);
    let last_speed_display = format_token_speed(last_speed);
    let avg_speed_display = format_token_speed(avg_speed);
    let last_ttft = assistants.iter().rev().find_map(|message| input.ttft_ms.get(message.id.as_str()).copied());
    let last_ttft_label = match last_ttft {
        None => "-".to_owned(),
        Some(ttft) if ttft < 1000.0 => format!("{}ms", number_to_string(ttft)),
        Some(ttft) => format!("{}s", to_fixed(ttft / 1000.0, 1)),
    };
    let now_display =
        format_streaming_now_display(input.streaming_now.phase, input.streaming_now.speed, STRINGS.streaming_idle);

    // Subagents
    let total_sub_cost: f64 = subs.iter().map(|sub| sub.cost).sum();
    let subs_saved = compute_subs_saved(&subs, input.models);
    let subs_saved_display = format_estimated_cost(subs_saved, &cost_config);
    let sub_cost_display = format_cost(total_sub_cost, false, &cost_config);
    let sub_total = aggregate_sub_agents(&subs);
    let sub_token_rows = token_detail_rows(&sub_total);
    let sub_rows = if input.panel_open && sections.agents && fold_open(input.folds, "agents", true) {
        subs.iter().map(|sub| sub_agent_row_view(sub, styles, &cost_config, gauge)).collect()
    } else {
        Vec::new()
    };
    let subs_header_suffix = if subs.is_empty() { None } else { Some(format!(" ({})", subs.len())) };

    ComputedUsage {
        config,
        sections,
        agent_popup_style: input.agent_popup_style,
        gauge,
        main,
        subs,
        main_has_stats,
        has_data,
        per_call,
        hit_label,
        hit_percent,
        trend_percent,
        has_trend,
        pct_label,
        trend_label,
        bar,
        hit_color_role,
        trend_color_role,
        collapsed_hit_summary,
        session_pct,
        context_fill,
        context_fill_used,
        context_fill_limit,
        context_fill_pct_label,
        context_fill_text,
        turns: input.turns,
        compaction,
        compaction_presentation,
        compaction_reason,
        context_breakdown,
        context_rows,
        pricing,
        last_turn_cost,
        last_turn_cost_display,
        saved_display,
        main_cost_display,
        session_token_rows,
        model_short,
        provider_name,
        model_info,
        model_display_name,
        provider_display,
        model_row_color,
        model_family,
        model_variant_suffix,
        model_limits: model_limits_text.clone(),
        model_limits_text,
        pricing_tier_label,
        pricing_rows,
        next_tier,
        tools,
        tool_rows,
        tool_counter_width,
        tool_size_width,
        tools_header_suffix,
        tools_summary_calls,
        tools_summary_running,
        skills,
        skill_rows,
        skill_multiplier_width,
        skill_size_width,
        skills_header_suffix,
        last_speed,
        avg_speed,
        last_speed_display,
        avg_speed_display,
        sparkline,
        last_ttft,
        last_ttft_label,
        now_display,
        retry_count: input.retry_count,
        streaming_now: *input.streaming_now,
        total_sub_cost,
        subs_saved,
        subs_saved_display,
        sub_cost_display,
        sub_total,
        sub_token_rows,
        sub_rows,
        subs_header_suffix,
    }
}

impl ComputedUsage {
    pub fn bar_for_gauge(&self, gauge: i64) -> String {
        let width = compute_hit_bar_width(self.hit_label, gauge, &self.trend_label, self.has_trend);
        format_hit_bar(self.hit_percent / 100.0, width.max(0) as usize)
    }

    pub fn hit_bar_width_for(&self, gauge: i64) -> i64 {
        compute_hit_bar_width(self.hit_label, gauge, &self.trend_label, self.has_trend)
    }

    pub fn sub_rows_at(&self, gauge: i64) -> Vec<SubAgentRowView> {
        self.subs.iter().map(|sub| sub_agent_row_view(sub, &self.config.display, &self.config.cost, gauge)).collect()
    }

    /// Collapsed-header summary for the Usage panel title.
    pub fn summary_usage(&self, _columns: usize) -> Vec<SummaryPart> {
        join_muted(vec![
            context_summary(&self.context_fill, Ink::token(PaletteKey::Text)),
            cost_summary(
                self.main.cost + self.total_sub_cost,
                &self.config.cost,
                false,
                Ink::token(PaletteKey::Success),
            ),
        ])
    }

    pub fn summary_cache(&self, _columns: usize, cache_ttl: Option<&CacheTtlState>) -> Vec<SummaryPart> {
        join_muted(vec![
            if self.main_has_stats {
                Some(vec![SummaryPart::text(self.collapsed_hit_summary.clone(), Ink::token(self.hit_color_role))])
            } else {
                None
            },
            ttl_summary(cache_ttl),
        ])
    }

    fn missing_summary(summary: Option<Vec<SummaryPart>>) -> Vec<SummaryPart> {
        summary.unwrap_or_else(|| vec![SummaryPart::text("—", Ink::token(PaletteKey::Muted))])
    }

    pub fn summary_session(&self, _columns: usize) -> Vec<SummaryPart> {
        Self::missing_summary(session_summary(
            &self.main,
            &self.config.cost,
            Ink::token(PaletteKey::Success),
            Ink::token(PaletteKey::Muted),
            STRINGS.tok,
        ))
    }

    pub fn summary_context(&self, _columns: usize) -> Vec<SummaryPart> {
        Self::missing_summary(context_summary(&self.context_fill, Ink::token(PaletteKey::Text)))
    }

    pub fn summary_tools(&self, _columns: usize) -> Vec<SummaryPart> {
        let label = if self.tools_summary_calls == 1 { STRINGS.call_folded } else { STRINGS.calls_folded };
        let rest =
            vec![SummaryPart::text(format!("{} {}", self.tools_summary_calls, label), Ink::token(PaletteKey::Muted))];
        activity_summary(
            self.tools_summary_running,
            Some(rest),
            Ink::token(PaletteKey::Text),
            Ink::token(PaletteKey::Muted),
        )
    }

    pub fn summary_skills(&self, _columns: usize) -> Vec<SummaryPart> {
        let items: Vec<Option<TextSize>> = self.skills.iter().map(|skill| skill.size).collect();
        text_size_summary(&items, Ink::token(PaletteKey::Muted))
    }

    pub fn summary_speed(&self, _columns: usize) -> Vec<SummaryPart> {
        Self::missing_summary(speed_summary(
            &self.streaming_now,
            self.last_speed,
            STRINGS.last_call,
            Ink::token(PaletteKey::Success),
            Ink::token(PaletteKey::Muted),
        ))
    }

    pub fn summary_model(&self, columns: usize) -> Vec<SummaryPart> {
        model_summary(
            &self.model_short,
            self.main.variant.as_deref(),
            columns,
            Ink::hex(self.model_row_color.clone()),
            Ink::token(PaletteKey::Text),
            &|text| visual_width(text),
        )
        .unwrap_or_default()
    }

    pub fn summary_agents(&self, _columns: usize) -> Vec<SummaryPart> {
        let running = self.subs.iter().filter(|sub| sub.running).count() as i64;
        let rest = cost_summary(self.total_sub_cost, &self.config.cost, true, Ink::token(PaletteKey::Success));
        activity_summary(running, rest, Ink::token(PaletteKey::Text), Ink::token(PaletteKey::Muted))
    }

    /// Metrics rows for the Session Usage section (token rows with the extra cost rows).
    pub fn session_usage_rows(&self) -> Vec<TokenDetailRow> {
        self.session_token_rows.clone()
    }

    /// Metrics rows for the Subagents rollup.
    pub fn subagent_usage_rows(&self) -> Vec<TokenDetailRow> {
        self.sub_token_rows.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parts(value: &str, suffix: &str) -> TextParts {
        TextParts { value: value.to_owned(), suffix: suffix.to_owned() }
    }

    fn session(id: &str, parent: Option<&str>, created: f64) -> SessionInfo {
        serde_json::from_value(json!({
            "id": id,
            "parentID": parent,
            "projectID": "project",
            "cost": 0,
            "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
            "time": { "created": created, "updated": created },
            "location": { "directory": "/repo" }
        }))
        .unwrap()
    }

    fn model(value: Value) -> ModelInfo {
        serde_json::from_value(value).unwrap()
    }

    fn message(value: Value) -> SessionMessageInfo {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn cost_formatters_match_javascript() {
        let cfg = DEFAULT_COST_DISPLAY;
        assert_eq!(format_cost(0.0, false, &cfg), "");
        assert_eq!(format_cost(0.0, true, &cfg), "$0.00");
        assert_eq!(format_cost(-1.0, false, &cfg), "");
        assert_eq!(format_cost(0.0001, false, &cfg), "<$0.01");
        assert_eq!(format_cost(0.009, false, &cfg), "<$0.01");
        assert_eq!(format_cost(0.01, false, &cfg), "$0.01");
        assert_eq!(format_cost(0.016, false, &cfg), "$0.02");
        assert_eq!(format_cost(1.5, false, &cfg), "$1.50");
        let cfg4 = CostDisplayConfig { decimals: 4, min_display: 0.0001 };
        assert_eq!(format_cost(0.123, false, &cfg4), "$0.1230");
        assert_eq!(format_cost(0.00001, false, &cfg4), "<$0.0001");
        assert_eq!(format_cost(0.0001, false, &cfg4), "$0.0001");
        assert_eq!(format_estimated_cost(0.0123, &cfg), "~$0.01");
        assert_eq!(format_estimated_cost(0.0, &cfg), "");
        assert_eq!(format_rate(3.0, &cfg), "$3.00");
        assert_eq!(format_rate(0.0, &cfg), "$0.00");
        assert_eq!(format_rate(15.5, &cfg), "$15.50");
        assert_eq!(format_cost(0.0, true, &CostDisplayConfig { decimals: 3, min_display: 0.01 }), "$0.000");
        assert_eq!(format_cost(0.125, false, &cfg), "$0.13");
        assert_eq!(format_cost(1.005, false, &cfg), "$1.00");
    }

    #[test]
    fn normalize_cost_display_clamps_and_defaults() {
        assert_eq!(normalize_cost_display(&Value::Null), DEFAULT_COST_DISPLAY);
        assert_eq!(normalize_cost_display(&json!("bad")), DEFAULT_COST_DISPLAY);
        assert_eq!(normalize_cost_display(&json!(42)), DEFAULT_COST_DISPLAY);
        assert_eq!(normalize_cost_display(&json!({})), DEFAULT_COST_DISPLAY);
        let value = normalize_cost_display(&json!({ "decimals": 4, "minDisplay": 0.0001 }));
        assert_eq!(value.decimals, 4);
        assert_eq!(value.min_display, 0.0001);
        assert_eq!(normalize_cost_display(&json!({ "decimals": 3.9 })).decimals, 3);
        assert_eq!(normalize_cost_display(&json!({ "decimals": -1 })).decimals, 2);
        assert_eq!(normalize_cost_display(&json!({ "minDisplay": 0 })).min_display, 0.01);
        assert_eq!(normalize_cost_display(&json!({ "decimals": "4" })).decimals, 2);
        assert_eq!(normalize_cost_display(&json!({ "decimals": 200 })).decimals, 100);
    }

    #[test]
    fn token_and_percent_formatters() {
        assert_eq!(format_token_count(0.0), "0");
        assert_eq!(format_token_count(999.0), "999");
        assert_eq!(format_token_count(1000.0), "1,000");
        assert_eq!(format_token_count(1_000_000.0), "1,000,000");
        assert_eq!(format_token_count_compact_parts(1000.0), parts("1", "K"));
        assert_eq!(format_token_count_compact_parts(1500.0), parts("1.5", "K"));
        assert_eq!(format_token_count_compact_parts(999_999.0), parts("1000", "K"));
        assert_eq!(format_token_count_compact_parts(1_500_000.0), parts("1.5", "M"));
        assert_eq!(format_token_count_compact(999.0), "999");
        assert_eq!(format_percent_one_decimal(98.86), "98.8%");
        assert_eq!(format_percent_one_decimal(0.0), "0.0%");
        assert_eq!(format_percent_one_decimal(100.0), "100.0%");
        assert_eq!(format_percent_one_decimal(99.99), "99.9%");
        assert_eq!(format_ratio_as_percent(0.5), "50.0%");
        assert_eq!(format_ratio_as_percent(0.9886), "98.8%");
        assert_eq!(format_trend_label(0.0), "-");
        assert_eq!(format_trend_label(5.0), "↑5.0%");
        assert_eq!(format_trend_label(-5.0), "↓5.0%");
        assert_eq!(format_trend_label(0.1), "↑0.1%");
        assert_eq!(format_hit_bar(1.0, 4), "████");
        assert_eq!(format_hit_bar(0.0, 4), "░░░░");
        assert_eq!(format_hit_bar(0.5, 4), "██░░");
        assert_eq!(format_hit_bar_default_width(0.5).chars().count(), 16);
        assert_eq!(format_hit_bar(2.0, 4), "████");
        assert_eq!(format_hit_bar(-1.0, 4), "░░░░");
    }

    #[test]
    fn text_size_and_limits_formatting() {
        assert_eq!(format_text_size(Some(TextSize { value: 3600.0, unit: TextUnit::Tokens }), ""), parts("~3.6", "K"));
        assert_eq!(format_text_size(Some(TextSize { value: 3600.0, unit: TextUnit::Bytes }), ""), parts("3.5", " KiB"));
        assert_eq!(
            format_text_size(Some(TextSize { value: 6.0 * 1024.0, unit: TextUnit::Bytes }), "≥"),
            parts("≥6", " KiB")
        );
        assert_eq!(format_text_size(Some(TextSize { value: 0.0, unit: TextUnit::Bytes }), ""), parts("0", " B"));
        assert_eq!(format_text_size(None, ""), parts("—", ""));
        let limit: ModelInfoLimit = serde_json::from_value(json!({
            "context": 400000, "input": 272000, "output": 128000
        }))
        .unwrap();
        assert_eq!(format_model_limits(&limit), "↔400K ↑272K ↓128K");
        let limit2: ModelInfoLimit = serde_json::from_value(json!({ "context": 128000, "output": 8000 })).unwrap();
        assert_eq!(format_model_limits(&limit2), "↔128K ↓8K");
    }

    #[test]
    fn config_normalization_and_durations() {
        assert_eq!(parse_duration("30s"), Some(30_000.0));
        assert_eq!(parse_duration("5m"), Some(300_000.0));
        assert_eq!(parse_duration("1.5h"), Some(5_400_000.0));
        assert_eq!(parse_duration("60"), Some(60_000.0));
        assert_eq!(parse_duration("0"), None);
        assert_eq!(parse_duration("-30s"), None);
        assert_eq!(parse_duration("2minutes"), Some(120_000.0));
        assert_eq!(parse_duration("1hour"), Some(3_600_000.0));
        assert_eq!(parse_duration("10seconds"), Some(10_000.0));
        assert_eq!(parse_duration("2hr"), Some(7_200_000.0));
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("nonsense"), None);

        let sections = normalize_sections(&json!({ "cache": false, "model": 0 }));
        assert!(!sections.cache);
        assert!(sections.context);
        assert!(sections.model);

        let display = normalize_display_config(&json!({}));
        assert_eq!(display.agent_popup_style, AgentPopupStyle::ContrastBorder);
        assert_eq!(display.subagent_max_depth, Some(5));
        assert_eq!(
            normalize_display_config(&json!({ "agentPopupStyle": "unknown" })).agent_popup_style,
            AgentPopupStyle::ContrastBorder
        );
        for style in ["plain", "contrast", "border", "contrast-border"] {
            assert_eq!(
                normalize_display_config(&json!({ "agentPopupStyle": style })).agent_popup_style,
                AgentPopupStyle::parse(style).unwrap()
            );
        }
        for depth in [0, 1, 2] {
            assert_eq!(normalize_display_config(&json!({ "subagentMaxDepth": depth })).subagent_max_depth, Some(depth));
        }
        for depth in [json!(null), json!(-1), json!(-5)] {
            assert_eq!(normalize_display_config(&json!({ "subagentMaxDepth": depth })).subagent_max_depth, None);
        }
        for depth in [json!(1.5), json!(-1.5), json!("1"), json!(true)] {
            assert_eq!(normalize_display_config(&json!({ "subagentMaxDepth": depth })).subagent_max_depth, Some(5));
        }
        let display = normalize_display_config(&json!({
            "contextBreakdownEstimate": false,
            "contextBreakdown": { "enable": null, "showSize": false }
        }));
        assert_eq!(
            display.context_breakdown,
            ContextBreakdownConfig { enable: false, show_size: false, show_percent: true }
        );
        let display = normalize_display_config(&json!({
            "contextBreakdownEstimate": false,
            "contextBreakdown": { "enable": true, "showPercent": false }
        }));
        assert_eq!(
            display.context_breakdown,
            ContextBreakdownConfig { enable: true, show_size: true, show_percent: false }
        );
        assert_eq!(
            normalize_display_config(&json!({ "sidebarPosition": "bottom" })).sidebar_position,
            SidebarPosition::Bottom
        );
        assert_eq!(
            normalize_display_config(&json!({ "sidebarPosition": "middle" })).sidebar_position,
            SidebarPosition::Top
        );

        for legacy in [None, Some(false), Some(true)] {
            for modern in [None, Some(false), Some(true)] {
                let mut display = serde_json::Map::new();
                if let Some(legacy) = legacy {
                    display.insert("contextBreakdownTokens".to_owned(), json!(legacy));
                }
                let mut root = serde_json::Map::new();
                if let Some(modern) = modern {
                    root.insert("estimateTokens".to_owned(), json!(modern));
                }
                root.insert("display".to_owned(), Value::Object(display));
                let config = normalize_plugin_config(&Value::Object(root));
                assert_eq!(config.estimate_tokens, modern.unwrap_or(true));
                assert_eq!(config.context_estimate_tokens, modern.or(legacy).unwrap_or(true));
            }
        }

        let config = normalize_plugin_config(&json!(null));
        assert_eq!(config.cost, DEFAULT_COST_DISPLAY);
        assert!(config.display.panel_border);
        assert!(config.display.context_breakdown.enable);
        assert!(config.estimate_tokens);
        assert!(config.cache_ttl.enabled);
        assert!(config.cache_ttl.providers.is_empty());

        let ttl = normalize_cache_ttl_config(&json!({
            "enabled": false,
            "providers": { "anthropic": "10m", "openai": 300, "anthropic:claude": "15m" }
        }));
        assert!(!ttl.enabled);
        assert_eq!(ttl.providers.get("anthropic").map(String::as_str), Some("10m"));
        assert_eq!(ttl.providers.get("openai"), None);
        assert_eq!(ttl.providers.get("anthropic:claude").map(String::as_str), Some("15m"));

        assert!(resolve_inline_plugin_config(&json!({})).is_none());
        assert!(resolve_inline_plugin_config(&json!([])).is_none());
        assert!(resolve_inline_plugin_config(&json!(null)).is_none());
        assert!(resolve_inline_plugin_config(&json!("options")).is_none());
        let inline = resolve_inline_plugin_config(&json!({ "display": { "sidebarPosition": "bottom" } })).unwrap();
        assert_eq!(inline.display.sidebar_position, SidebarPosition::Bottom);
        assert!(inline.display.panel_border);
        let unknown = resolve_inline_plugin_config(&json!({ "futureOption": true })).unwrap();
        assert_eq!(unknown, normalize_plugin_config(&json!({})));

        let parsed = parse_plugin_config("{\n// comment\n\"display\": { \"panelBorder\": false, },\n}").unwrap();
        assert!(!parsed.display.panel_border);
        assert!(parse_plugin_config("{ \"display\": { \"panelBorder\": false }").is_err());
        assert!(parse_plugin_config("{\"display\":{\"panelBorder\":false}}").is_ok());
        assert!(parse_plugin_config("not json").is_err());
    }

    #[test]
    fn model_families_and_colors() {
        assert_eq!(display_model_name("anthropic/claude-sonnet-4-20250514"), "claude-sonnet-4");
        assert_eq!(display_model_name("deepseek-v3.2-flash"), "deepseek-v3.2-flash");
        assert_eq!(display_variant(Some("default")), "");
        assert_eq!(display_variant(Some("fast")), " #fast");
        assert_eq!(display_variant(None), "");
        let cases = [
            ("claude-sonnet-4", "anthropic", ModelFamilyId::Claude),
            ("deepseek-v4-pro", "deepseek", ModelFamilyId::DeepSeek),
            ("gpt-5.5", "openai", ModelFamilyId::OpenAi),
            ("gemini-2.5-flash", "google", ModelFamilyId::Gemini),
            ("qwen3-235b", "qwen", ModelFamilyId::Qwen),
            ("glm-4.7", "zhipu", ModelFamilyId::Glm),
            ("kimi-k2", "moonshot", ModelFamilyId::Kimi),
            ("minimax-m2", "minimax", ModelFamilyId::Minimax),
            ("grok-4", "x-ai", ModelFamilyId::Grok),
            ("mimo-v2.5-pro", "", ModelFamilyId::Mimo),
            ("meta-llama/llama-3.3-70b", "meta", ModelFamilyId::Meta),
            ("mistral-large", "mistral", ModelFamilyId::Mistral),
        ];
        for (name, provider, family) in cases {
            assert_eq!(model_family_id(name, provider), Some(family));
        }
        assert_eq!(model_family_id("DeepSeek-V4-Pro", "DeepSeek"), Some(ModelFamilyId::DeepSeek));
        assert_eq!(model_family_id("ANTHROPIC/Claude-Sonnet-4", "Anthropic"), Some(ModelFamilyId::Claude));
        assert_eq!(model_family_id("Qwen3-235B", "Alibaba"), Some(ModelFamilyId::Qwen));
        assert!(model_row_color("deepseek-v4-pro", "deepseek").starts_with('#'));
        let ds = model_row_color("deepseek-v4-pro", "deepseek");
        let cl = model_row_color("claude-sonnet-4", "anthropic");
        let parse = |hex: &str| {
            let value = u32::from_str_radix(&hex[1..], 16).unwrap();
            ((value >> 16) & 0xff, (value >> 8) & 0xff, value & 0xff)
        };
        let (dr, _, db) = parse(&ds);
        let (cr, _, cb) = parse(&cl);
        assert!(db > dr);
        assert!(cr > cb);
        let (or, og, ob) = parse(&model_row_color("gpt-5.5", "openai"));
        assert!(og > or && og > ob);
        assert!(model_row_color("acme-widget-v1", "acme").starts_with('#'));
        assert_eq!(session_id_tail("ses_1234567890", 5), "…67890");
        assert_eq!(session_id_tail("abc", 5), "abc");
    }

    #[test]
    fn pricing_selects_tiers_and_cache_savings() {
        let costs: Vec<ModelCost> = serde_json::from_value(json!([
            { "input": 1, "output": 2, "cache": { "read": 0.1, "write": 1 } },
            { "tier": { "type": "context", "size": 100 }, "input": 2, "output": 4, "cache": { "read": 0.2, "write": 2 } },
            { "tier": { "type": "context", "size": 200 }, "input": 3, "output": 6, "cache": { "read": 0.3, "write": 3 } }
        ]))
        .unwrap();
        let selected = select_tier(&costs, 100.0);
        assert!(!selected.tier_active);
        assert_eq!(selected.next_threshold, Some(100.0));
        assert_eq!(selected.rates.map(|cost| cost.input), Some(1.0));
        let selected = select_tier(&costs, 101.0);
        assert!(selected.tier_active);
        assert_eq!(selected.next_threshold, Some(200.0));
        assert_eq!(selected.rates.map(|cost| cost.input), Some(2.0));
        let model_info = model(json!({
            "id": "m", "modelID": "m", "providerID": "p", "name": "M",
            "capabilities": { "tools": true, "input": ["text"], "output": ["text"] },
            "variants": [], "time": { "released": 0 }, "cost": costs,
            "status": "active", "enabled": true, "limit": { "context": 1000, "output": 100 }
        }));
        assert_eq!(compute_pricing(&[model_info.clone()], Some("p"), Some("m"), 1_000_000.0, 150.0).saved, 1.8);
        assert_eq!(compute_pricing(&[model_info.clone()], Some("p"), Some("m"), 1_000_000.0, 101.0).saved, 1.8);
        let sub = SubAgentSummary {
            id: "sub".to_owned(),
            model: "m".to_owned(),
            provider_id: "p".to_owned(),
            cache_read: 1_000_000.0,
            prompt_tokens: Some(101.0),
            ..SubAgentSummary::default()
        };
        assert_eq!(compute_subs_saved(&[sub], &[model_info]), 1.8);
    }

    #[test]
    fn context_fill_and_compactions() {
        let model_info = model(json!({
            "id": "model", "modelID": "model", "providerID": "provider", "name": "Model",
            "capabilities": { "tools": true, "input": ["text"], "output": ["text"] },
            "variants": [], "time": { "released": 0 }, "cost": [],
            "status": "active", "enabled": true, "limit": { "context": 100, "output": 10 }
        }));
        let assistant = message(json!({
            "id": "a", "type": "assistant", "agent": "build", "model": { "id": "model", "providerID": "provider" },
            "content": [], "time": { "created": 1, "streamed": 1001, "completed": 1101 },
            "tokens": { "input": 18, "output": 2, "reasoning": 3, "cache": { "read": 4, "write": 5 } }, "cost": 0.1
        }));
        assert_eq!(
            compute_context_fill(&[assistant.clone()], &[model_info.clone()], Some("provider"), Some("model")),
            ContextFill { used: 32.0, limit: 100.0, pct: 32.0 }
        );
        assert_eq!(prompt_used_tokens(&[assistant.clone()], None), 27.0);
        let assistant2 = message(json!({
            "id": "b", "type": "assistant", "agent": "build", "model": { "id": "model", "providerID": "provider" },
            "content": [], "time": { "created": 2 }, "tokens": { "input": 10, "output": 2, "reasoning": 0, "cache": { "read": 0, "write": 0 } }
        }));
        assert_eq!(prompt_used_tokens(&[assistant.clone(), assistant2], None), 10.0);

        let compaction = message(json!({
            "id": "compact", "type": "compaction", "status": "failed", "reason": "manual",
            "time": { "created": 1 }, "error": { "type": "x", "message": "private" }
        }));
        let info = detect_compaction(&[compaction]);
        assert!(info.compacted);
        assert!(!info.auto);
        assert_eq!(info.status, Some(CompactionStatus::Failed));
        assert_eq!(info.reason, Some(CompactionReason::Manual));
        assert_eq!(compaction_presentation(&info).label, "Compaction failed");
        assert_eq!(compaction_presentation(&info).role, PaletteKey::Error);
        for (status, reason, label, role) in [
            ("running", "auto", "Compacting...", PaletteKey::Warning),
            ("completed", "auto", "Compacted", PaletteKey::Success),
        ] {
            let info = CompactionInfo {
                compacted: true,
                auto: reason == "auto",
                status: Some(if status == "running" { CompactionStatus::Running } else { CompactionStatus::Completed }),
                reason: Some(CompactionReason::Auto),
            };
            let presented = compaction_presentation(&info);
            assert_eq!(presented.label, label);
            assert_eq!(presented.role, role);
        }

        let completed = message(json!({
            "id": "compact", "type": "compaction", "status": "completed", "reason": "auto",
            "summary": "checkpoint summary", "time": { "created": 2 }
        }));
        let before = message(
            json!({ "id": "before", "type": "assistant", "agent": "a", "model": { "id": "m", "providerID": "p" }, "content": [], "time": { "created": 1 } }),
        );
        let after = message(
            json!({ "id": "after", "type": "assistant", "agent": "a", "model": { "id": "m", "providerID": "p" }, "content": [], "time": { "created": 3 } }),
        );
        let list = [before, completed, after];
        assert_eq!(session_turns(&list, None), 2);
        let active = bound_active_context(&list, None);
        assert_eq!(active.iter().map(SessionMessageInfo::id).collect::<Vec<_>>(), vec!["compact", "after"]);
        let mut root = session("root", None, 1.0);
        root.revert = Some(serde_json::from_value(json!({ "messageID": "b" })).unwrap());
        let msgs = vec![
            message(
                json!({ "id": "a", "type": "assistant", "agent": "a", "model": { "id": "m", "providerID": "p" }, "content": [], "time": { "created": 1 } }),
            ),
            message(
                json!({ "id": "b", "type": "assistant", "agent": "a", "model": { "id": "m", "providerID": "p" }, "content": [], "time": { "created": 2 } }),
            ),
            message(
                json!({ "id": "c", "type": "assistant", "agent": "a", "model": { "id": "m", "providerID": "p" }, "content": [], "time": { "created": 3 } }),
            ),
        ];
        assert_eq!(session_turns(&msgs, Some(&root)), 1);
        assert_eq!(
            bound_active_context(&msgs, Some(&root)).iter().map(SessionMessageInfo::id).collect::<Vec<_>>(),
            vec!["a"]
        );

        let child = session("ses_f4f6a845affeOEiqz7c18g4zce", Some("root"), 1.0);
        let mut contexts = HashMap::new();
        contexts.insert("root".to_owned(), vec![assistant.clone()]);
        contexts.insert(
            child.id.0.clone(),
            vec![
                message(json!({
                    "id": "older", "type": "assistant", "agent": "general", "model": { "id": "coder", "providerID": "acme" },
                    "content": [], "time": { "created": 1, "completed": 2 },
                    "tokens": { "input": 2, "output": 19, "reasoning": 0, "cache": { "read": 5000, "write": 0 } }
                })),
                message(json!({
                    "id": "latest", "type": "assistant", "agent": "general", "model": { "id": "coder", "providerID": "acme" },
                    "content": [], "time": { "created": 1, "completed": 2 },
                    "tokens": { "input": 3, "output": 75, "reasoning": 0, "cache": { "read": 19609, "write": 307 } }
                })),
                message(json!({
                    "id": "inflight", "type": "assistant", "agent": "general", "model": { "id": "coder", "providerID": "acme" },
                    "content": [], "time": { "created": 1, "completed": 2 },
                    "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } }
                })),
            ],
        );
        assert_eq!(context_used_for_session(&child, &contexts, None), 19_994.0);
        let live: TokenUsageInfo = serde_json::from_value(json!({
            "input": 3, "output": 75, "reasoning": 0, "cache": { "read": 19609, "write": 307 }
        }))
        .unwrap();
        let child_live = session("child", Some("root"), 1.0);
        let mut contexts_live = HashMap::new();
        contexts_live.insert(child_live.id.0.clone(), vec![message(json!({
            "id": "completed", "type": "assistant", "agent": "general", "model": { "id": "coder", "providerID": "acme" },
            "content": [], "time": { "created": 1, "completed": 2 },
            "tokens": { "input": 10, "output": 2, "reasoning": 0, "cache": { "read": 1000, "write": 0 } }
        }))]);
        assert_eq!(context_used_for_session(&child_live, &contexts_live, Some(&live)), 19_994.0);
    }
    #[test]
    fn role_breakdown_matches_context_estimator() {
        let loaded = RoleBuckets { user: 20.0, tool_result: 40.0, ..EMPTY_ROLE_BUCKETS };
        let breakdown = role_breakdown(RoleBuckets { checkpoint: 100.0, ..EMPTY_ROLE_BUCKETS }, 0.0, TextUnit::Tokens);
        assert_eq!(breakdown.percentages.checkpoint, 100.0);
        let tokens = role_breakdown(loaded, 100.0, TextUnit::Tokens);
        assert_eq!(tokens.sizes.other, 40.0);
        assert_eq!(tokens.percentages.user, 20.0);
        assert_eq!(tokens.percentages.tool_result, 40.0);
        assert_eq!(tokens.percentages.other, 40.0);
        assert!(tokens.has_fill);
        assert!(tokens.approximate_share);
        let bytes = role_breakdown(loaded, 25.0, TextUnit::Bytes);
        assert_eq!(bytes.sizes.other, 40.0);
        assert!(bytes.has_fill);
        assert!(bytes.approximate_share);
        let bytes_small = role_breakdown(loaded, 10.0, TextUnit::Bytes);
        assert_eq!(bytes_small.sizes.other, 0.0);
        assert!(bytes_small.has_fill);
        assert!(!bytes_small.approximate_share);
        let bytes_empty = role_breakdown(loaded, 0.0, TextUnit::Bytes);
        assert_eq!(bytes_empty.sizes.other, 0.0);
        assert!(!bytes_empty.has_fill);
        assert!(!bytes_empty.approximate_share);
        assert_eq!(role_breakdown(EMPTY_ROLE_BUCKETS, 0.0, TextUnit::Bytes).percentages, EMPTY_ROLE_BUCKETS);
    }

    #[test]
    fn context_estimates_classify_messages_and_tools() {
        let messages = vec![
            message(
                json!({ "id": "system", "type": "system", "text": "system instructions", "time": { "created": 1 } }),
            ),
            message(json!({ "id": "user", "type": "user", "text": "user request", "time": { "created": 2 } })),
            message(
                json!({ "id": "skill", "type": "skill", "skill": "review", "name": "Review", "text": "skill instructions", "time": { "created": 3 } }),
            ),
            message(json!({
                "id": "assistant", "type": "assistant", "agent": "build", "model": { "id": "model", "providerID": "provider" },
                "content": [
                    { "type": "text", "text": "assistant response" },
                    { "type": "reasoning", "text": "assistant reasoning" },
                    { "type": "tool", "id": "tool", "name": "read", "time": { "created": 1, "completed": 2 },
                      "state": { "status": "completed", "input": { "path": "file" }, "content": [{ "type": "text", "text": "tool output" }] } }
                ],
                "time": { "created": 1, "streamed": 1001, "completed": 1101 },
                "tokens": { "input": 10, "output": 2, "reasoning": 0, "cache": { "read": 0, "write": 0 } }
            })),
            message(json!({
                "id": "shell", "type": "shell", "shellID": "shell", "command": "git status", "status": "exited",
                "output": { "output": "clean", "cursor": 5, "size": 5, "truncated": false },
                "time": { "created": 4, "completed": 5 }
            })),
            message(json!({
                "id": "compaction", "type": "compaction", "status": "completed", "reason": "manual",
                "summary": "checkpoint summary", "time": { "created": 6 }
            })),
        ];
        let loaded = compute_role_buckets(&messages, "agent instructions", TextUnit::Tokens);
        let breakdown = role_breakdown(loaded, 10_000.0, TextUnit::Tokens);
        assert!(breakdown.sizes.system > 0.0);
        assert!(breakdown.sizes.user > 0.0);
        assert!(breakdown.sizes.assistant > 0.0);
        assert!(breakdown.sizes.tool_call > 0.0);
        assert!(breakdown.sizes.tool_result > 0.0);
        assert!(breakdown.sizes.shell > 0.0);
        assert!(breakdown.sizes.reasoning > 0.0);
        assert_eq!(breakdown.sizes.checkpoint, 5.0);
        assert!(breakdown.sizes.other > 0.0);

        let tool_message = message(json!({
            "id": "a", "type": "assistant", "agent": "build", "model": { "id": "model", "providerID": "provider" },
            "content": [
                { "type": "tool", "id": "1", "name": "read", "time": { "created": 1 },
                  "state": { "status": "running", "input": {}, "metadata": {} } },
                { "type": "tool", "id": "2", "name": "read", "time": { "created": 2, "completed": 12 },
                  "state": { "status": "error", "input": {}, "error": { "type": "x", "message": "secret" } } },
                { "type": "tool", "id": "3", "name": "skill", "time": { "created": 3, "completed": 13 },
                  "state": { "status": "completed", "input": { "id": "wait-what" }, "metadata": { "name": "wait-what" },
                             "content": [{ "type": "text", "text": "skill instructions" }] } }
            ],
            "time": { "created": 1, "streamed": 2, "completed": 3 },
            "tokens": { "input": 10, "output": 2, "reasoning": 0, "cache": { "read": 0, "write": 0 } }
        }));
        let skill_message = message(json!({
            "id": "skill", "type": "skill", "skill": "review", "name": "Review",
            "text": "instructions", "time": { "created": 1 }
        }));
        let messages = [tool_message, skill_message];
        assert_eq!(session_turns(&messages, None), 3);
        let tools = count_tool_usage(&messages, Some(TextUnit::Tokens));
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].tool, "read");
        assert_eq!((tools[0].count, tools[0].running, tools[0].failed), (2, 1, 1));
        let skill_tool = tools.iter().find(|tool| tool.tool == "skill").unwrap();
        assert_eq!(skill_tool.count, 1);
        assert_eq!(skill_tool.size, Some(TextSize { value: 11.0, unit: TextUnit::Tokens }));

        let shell = ToolUsage {
            tool: "shell".to_owned(),
            count: 44,
            running: 0,
            failed: 2,
            size: Some(TextSize { value: 65_600.0, unit: TextUnit::Tokens }),
            attachments: AttachmentSizes::default(),
        };
        let formatted = format_tool_usage_parts(&shell);
        assert_eq!(formatted.calls, "×44");
        assert_eq!(formatted.running, "");
        assert_eq!(formatted.failed, "×2");
        assert_eq!(formatted.size, parts("~65.6", "K"));
        assert!(formatted.attachments.is_none());
        assert_eq!(format_tool_usage_parts(&ToolUsage { running: 3, ..shell.clone() }).running, "×3");
        assert_eq!(format_tool_usage_parts(&ToolUsage { running: 1, ..shell }).running, "×1");
    }

    #[test]
    fn skill_counts_and_formatting() {
        let skills = |messages: &[SessionMessageInfo], unit: Option<TextUnit>| compute_skill_usage(messages, unit);
        let manual = vec![message(json!({
            "id": "prompt", "type": "user", "text": "Apply @review", "time": { "created": 1 },
            "skills": [
                { "id": "review", "name": "Code Review", "text": "Review code.", "mention": { "start": 6, "end": 13, "text": "@review" } },
                { "id": "release", "name": "Release", "text": "Ship safely." }
            ]
        }))];
        assert_eq!(
            skills(&manual, Some(TextUnit::Bytes)),
            vec![
                SkillUsage {
                    id: "review".to_owned(),
                    name: "Code Review".to_owned(),
                    count: 1,
                    size: Some(TextSize { value: 12.0, unit: TextUnit::Bytes })
                },
                SkillUsage {
                    id: "release".to_owned(),
                    name: "Release".to_owned(),
                    count: 1,
                    size: Some(TextSize { value: 12.0, unit: TextUnit::Bytes })
                }
            ]
        );
        let repeated = message(json!({
            "id": "prompt", "type": "user", "text": "@review @review", "time": { "created": 1 },
            "skills": [
                { "id": "review", "name": "Review", "text": "Review code." },
                { "id": "review", "name": "Review" }
            ]
        }));
        let next = message(json!({
            "id": "next", "type": "user", "text": "@review", "time": { "created": 2 },
            "skills": [{ "id": "review", "name": "Review", "text": "Review code." }]
        }));
        assert_eq!(
            skills(&[repeated, next], Some(TextUnit::Bytes)),
            vec![SkillUsage {
                id: "review".to_owned(),
                name: "Review".to_owned(),
                count: 2,
                size: Some(TextSize { value: 12.0, unit: TextUnit::Bytes })
            }]
        );
        let mixed = vec![
            message(json!({
                "id": "prompt", "type": "user", "text": "@review", "time": { "created": 1 },
                "skills": [{ "id": "review", "name": "Review", "text": "Review code." }]
            })),
            message(
                json!({ "id": "standalone", "type": "skill", "skill": "review", "name": "Review", "text": "Check tests.", "time": { "created": 2 } }),
            ),
            message(json!({
                "id": "assistant", "type": "assistant", "agent": "build", "model": { "id": "model", "providerID": "provider" },
                "time": { "created": 3 }, "content": [{
                    "type": "tool", "id": "tool", "name": "skill", "time": { "created": 3, "completed": 4 },
                    "state": { "status": "completed", "input": { "id": "review" }, "metadata": { "name": "Review" },
                               "content": [{ "type": "text", "text": "Review code and tests." }] }
                }]
            })),
        ];
        assert_eq!(
            skills(&mixed, Some(TextUnit::Bytes)),
            vec![SkillUsage {
                id: "review".to_owned(),
                name: "Review".to_owned(),
                count: 3,
                size: Some(TextSize { value: 22.0, unit: TextUnit::Bytes })
            }]
        );
        assert_eq!(
            skills(&mixed, Some(TextUnit::Tokens)),
            vec![SkillUsage {
                id: "review".to_owned(),
                name: "Review".to_owned(),
                count: 3,
                size: Some(TextSize { value: 6.0, unit: TextUnit::Tokens })
            }]
        );
        let missing = vec![message(json!({
            "id": "prompt", "type": "user", "text": "@review", "time": { "created": 1 },
            "skills": [{ "id": "review", "name": "Review" }]
        }))];
        let missing_usage = skills(&missing, Some(TextUnit::Bytes));
        assert_eq!(missing_usage[0].size, None);
        assert_eq!(
            format_skill_usage_parts(&missing_usage[0]),
            SkillUsageParts { multiplier: "×1".to_owned(), size: parts("—", "") }
        );
        let empty = vec![message(json!({
            "id": "prompt", "type": "user", "text": "@review", "time": { "created": 1 },
            "skills": [{ "id": "review", "name": "Review", "text": "" }]
        }))];
        let empty_usage = skills(&empty, Some(TextUnit::Bytes));
        assert_eq!(format_skill_usage_parts(&empty_usage[0]).size, parts("0", " B"));
        let no_meta = vec![message(json!({
            "id": "assistant", "type": "assistant", "agent": "build", "model": { "id": "model", "providerID": "provider" },
            "time": { "created": 1 }, "content": [{
                "type": "tool", "id": "tool", "name": "skill", "time": { "created": 1, "completed": 2 },
                "state": { "status": "completed", "input": { "id": "review" }, "content": [{ "type": "text", "text": "Review code." }] }
            }]
        }))];
        assert_eq!(skills(&no_meta, Some(TextUnit::Bytes))[0].name, "review");
        let plain = vec![message(json!({
            "id": "prompt", "type": "user", "text": "@review <skill_content name=\"Review\">Review code.</skill_content>",
            "time": { "created": 1 }
        }))];
        assert!(skills(&plain, Some(TextUnit::Bytes)).is_empty());
        assert_eq!(
            format_skill_usage_parts(&SkillUsage {
                id: "review".to_owned(),
                name: "Review".to_owned(),
                count: 1,
                size: Some(TextSize { value: 3600.0, unit: TextUnit::Tokens })
            }),
            SkillUsageParts { multiplier: "×1".to_owned(), size: parts("~3.6", "K") }
        );
        let compaction_messages = vec![
            message(json!({
                "id": "before", "type": "user", "text": "@review", "time": { "created": 1 },
                "skills": [{ "id": "review", "name": "Review", "text": "Review code." }]
            })),
            message(json!({
                "id": "compact", "type": "compaction", "status": "completed", "reason": "auto",
                "summary": "Review work", "time": { "created": 2 }
            })),
            message(json!({
                "id": "after", "type": "user", "text": "@release", "time": { "created": 3 },
                "skills": [{ "id": "release", "name": "Release", "text": "Ship safely." }]
            })),
        ];
        let active = bound_active_context(&compaction_messages, None);
        assert_eq!(skills(active, Some(TextUnit::Bytes))[0].id, "release");
    }

    #[test]
    fn subagent_tree_orders_and_guides() {
        let a = session("a", Some("root"), 2.0);
        let b = session("b", Some("a"), 4.0);
        let c = session("c", Some("b"), 8.0);
        let d = session("d", Some("a"), 3.0);
        let e = session("e", Some("root"), 1.0);
        let f = session("f", Some("e"), 9.0);
        let family = vec![f.clone(), d.clone(), c.clone(), e.clone(), a.clone(), b.clone()];
        let rows = build_subagent_rows(&family, None);
        let pairs: Vec<(String, String, String)> = rows
            .iter()
            .map(|row| (row.session.id.0.clone(), row.name_prefix.clone(), row.detail_prefix.clone()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("a".to_owned(), "".to_owned(), "│ ".to_owned()),
                ("b".to_owned(), "├ ".to_owned(), "│ │ ".to_owned()),
                ("c".to_owned(), "│ └ ".to_owned(), "│     ".to_owned()),
                ("d".to_owned(), "└ ".to_owned(), "    ".to_owned()),
                ("e".to_owned(), "".to_owned(), "│ ".to_owned()),
                ("f".to_owned(), "└ ".to_owned(), "    ".to_owned()),
            ]
        );
        let flat = build_subagent_rows(&family, Some(0));
        assert_eq!(
            flat.iter().map(|row| row.session.id.0.as_str()).collect::<Vec<_>>(),
            creation_order(&family).iter().map(|session| session.id.0.as_str()).collect::<Vec<_>>()
        );
        assert!(flat.iter().all(|row| row.name_prefix.is_empty() && row.detail_prefix == "  "));
        assert_eq!(build_subagent_rows(&family, Some(0)), flat);
        let one = build_subagent_rows(&family, Some(1));
        assert_eq!(
            one.iter().map(|row| row.session.id.0.as_str()).collect::<Vec<_>>(),
            vec!["a", "c", "b", "d", "e", "f"]
        );
        let g = session("g", Some("c"), 10.0);
        let h = session("h", Some("d"), 11.0);
        let mut deeper = family.clone();
        deeper.push(g);
        deeper.push(h);
        let two = build_subagent_rows(&deeper, Some(2));
        assert_eq!(
            two.iter().map(|row| row.session.id.0.as_str()).collect::<Vec<_>>(),
            vec!["a", "b", "g", "c", "d", "h", "e", "f"]
        );
        let find = |id: &str| two.iter().find(|row| row.session.id.0.as_str() == id).unwrap();
        assert_eq!(find("b").detail_prefix, "│ │ ");
        assert_eq!(find("g").name_prefix, "│ ├ ");
        assert_eq!(find("c").detail_prefix, "│     ");
        assert_eq!(find("d").detail_prefix, "  │ ");
        let tied = vec![
            session("a", Some("root"), 1.0),
            session("z", Some("root"), 1.0),
            session("x", Some("z"), 2.0),
            session("y", Some("z"), 2.0),
        ];
        for max_depth in [None, Some(-1), Some(0), Some(1), Some(2)] {
            let forward = build_subagent_rows(&tied, max_depth);
            let mut reversed = tied.clone();
            reversed.reverse();
            assert_eq!(build_subagent_rows(&reversed, max_depth), forward);
            let ids: Vec<&str> = forward.iter().map(|row| row.session.id.0.as_str()).collect();
            if max_depth == Some(0) {
                assert_eq!(ids, vec!["y", "x", "z", "a"]);
            } else {
                assert_eq!(ids, vec!["z", "y", "x", "a"]);
            }
        }
        let chain: Vec<SessionInfo> = (0..18)
            .map(|depth| {
                let id = format!("node-{depth}");
                let parent = if depth == 0 { "root".to_owned() } else { format!("node-{}", depth - 1) };
                session(&id, Some(&parent), depth as f64)
            })
            .collect();
        let capped = build_subagent_rows(&chain, Some(5));
        assert_eq!(capped, build_subagent_rows_default(&chain));
        let mut expected: Vec<String> = chain.iter().take(5).map(|s| s.id.0.clone()).collect();
        expected.extend(chain.iter().skip(5).rev().map(|s| s.id.0.clone()));
        assert_eq!(capped.iter().map(|row| row.session.id.0.clone()).collect::<Vec<_>>(), expected);
        assert!(
            capped.iter().all(|row| row.name_prefix.chars().count() <= 10 && row.detail_prefix.chars().count() <= 12)
        );
        for unlimited in [None, Some(-1), Some(-5)] {
            let full = build_subagent_rows(&chain, unlimited);
            assert_eq!(
                full.iter().map(|row| row.session.id.0.clone()).collect::<Vec<_>>(),
                chain.iter().map(|row| row.id.0.clone()).collect::<Vec<_>>()
            );
            assert_eq!(full.last().unwrap().name_prefix.chars().count(), 34);
        }
        assert_eq!(build_subagent_rows(&[], None), Vec::new());
        let only_c = build_subagent_rows(&[c.clone()], None);
        assert_eq!(only_c.iter().map(|row| row.session.id.0.as_str()).collect::<Vec<_>>(), vec!["c"]);
        assert_eq!(
            build_subagent_rows(&[c.clone(), b.clone()], None)
                .iter()
                .map(|row| row.session.id.0.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "c"]
        );
        assert_eq!(
            build_subagent_rows(&[c, b, a], None).iter().map(|row| row.session.id.0.as_str()).collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
    }

    #[test]
    fn cache_ttl_resolution_and_status() {
        let config = CacheTTLConfig {
            enabled: true,
            providers: HashMap::from([
                ("anthropic".to_owned(), "10m".to_owned()),
                ("anthropic:claude".to_owned(), "15m".to_owned()),
                ("openai".to_owned(), "bogus".to_owned()),
            ]),
        };
        assert_eq!(get_ttl("anthropic", "claude", &config), 900_000.0);
        assert_eq!(get_ttl("anthropic", "other", &config), 600_000.0);
        assert_eq!(get_ttl("openai", "gpt", &config), 300_000.0);
        assert_eq!(get_ttl("deepseek", "x", &config), 7_200_000.0);
        assert_eq!(get_ttl("google", "x", &config), 3_600_000.0);
        assert_eq!(get_ttl("unknown", "x", &config), 300_000.0);
        assert_eq!(ttl_status(400_000.0, 300_000.0), TtlStatus { icon: "◐", level: TtlLevel::Aging });
        assert_eq!(ttl_status(65_000.0, 300_000.0), TtlStatus { icon: "●", level: TtlLevel::Fresh });
        assert_eq!(ttl_status(600_000.0, 300_000.0), TtlStatus { icon: "○", level: TtlLevel::Stale });
        assert_eq!(format_elapsed(0.0), "0s");
        assert_eq!(format_elapsed(65_000.0), "1m 5s");
        assert_eq!(format_elapsed(3_600_000.0), "1h 0m");
        let state = CacheTtlState { elapsed_ms: 65_000.0, ttl_ms: 300_000.0, status: ttl_status(65_000.0, 300_000.0) };
        assert_eq!(format_cache_ttl(&state), "● 1m 5s");
        assert_eq!(ttl_color_role(state.status.level), PaletteKey::Success);
        let now = 1_000_000.0;
        let cached = message(json!({
            "id": "assistant", "type": "assistant", "agent": "build",
            "model": { "id": "model", "providerID": "test" },
            "content": [], "time": { "created": 599000, "completed": 600000 },
            "tokens": { "input": 1, "output": 1, "reasoning": 0, "cache": { "read": 1, "write": 0 } },
            "cost": 0
        }));
        let resolved = cache_ttl_state(&[cached.clone()], &CacheTTLConfig::default(), "test", "model", now).unwrap();
        assert_eq!(resolved.status.level, TtlLevel::Aging);
        assert_eq!(resolved.elapsed_ms, 400_000.0);
        assert_eq!(cache_ttl_state(&[], &CacheTTLConfig::default(), "test", "model", now), None);
        let by_message = cache_ttl_state_for_messages(&[cached], &CacheTTLConfig::default(), now).unwrap();
        assert_eq!(by_message.status.level, TtlLevel::Aging);
    }
    #[test]
    fn speed_timing_streaming_and_sparkline() {
        let message_value = message(json!({
            "id": "msg_1", "type": "assistant", "agent": "build", "model": { "id": "model", "providerID": "provider" },
            "content": [{ "type": "tool", "id": "tool", "name": "read",
                "state": { "status": "error", "input": { "secret": true }, "error": { "type": "x", "message": "private" } },
                "time": { "created": 1200, "completed": 1400 } }],
            "time": { "created": 1000, "streamed": 3000, "completed": 3500 },
            "tokens": { "input": 10, "output": 20, "reasoning": 5, "cache": { "read": 2, "write": 1 } },
            "cost": 0.1
        }));
        let SessionMessageInfo::Assistant(assistant) = &message_value else {
            panic!("fixture");
        };
        let timing = timing_from_assistant_message(assistant);
        assert_eq!(timing.provider_duration_ms, Some(2000.0));
        assert_eq!(timing.full_duration_ms, Some(2500.0));
        assert_eq!(generation_duration_ms(&timing, Some(1500.0)), Some(1500.0));
        assert_eq!(compute_avg_token_speed(&[assistant], None), 12.5);
        let mut first_output = HashMap::new();
        first_output.insert("msg_1".to_owned(), 1500.0);
        let avg = compute_avg_token_speed(&[assistant], Some(&first_output));
        assert!((avg - 16.666_666).abs() < 0.01);
        assert_eq!(live_ttft_ms(Some(1000.0), 1250.0), Some(250.0));
        assert_eq!(live_ttft_ms(None, 1250.0), None);
        for kind in ["session.text.started", "session.reasoning.started", "session.tool.input.started"] {
            assert!(is_first_output_event(kind));
        }
        assert!(!is_first_output_event("session.text.delta"));
        assert_eq!(
            format_streaming_now_display(StreamingPhase::Idle, 0.0, "Idle"),
            StreamingNowDisplay { value: "Idle".to_owned(), suffix: String::new(), tone: StreamingTone::Idle }
        );
        assert_eq!(
            format_streaming_now_display(StreamingPhase::Warmup, 0.0, "Idle"),
            StreamingNowDisplay { value: "Idle".to_owned(), suffix: String::new(), tone: StreamingTone::Idle }
        );
        assert_eq!(
            format_streaming_now_display(StreamingPhase::Active, 21.7, "Idle"),
            StreamingNowDisplay { value: "~22".to_owned(), suffix: " tok/s".to_owned(), tone: StreamingTone::Live }
        );
        assert_eq!(format_token_speed(0.0), parts("<1", " tok/s"));
        assert_eq!(format_token_speed(45.4), parts("45", " tok/s"));
        assert_eq!(format_sparkline(&[], 7), "");
        assert_eq!(format_sparkline(&[42.0], 7), "▄");
        assert_eq!(format_sparkline(&[10.0, 10.0, 10.0], 7), "▄▄▄");
        let ascending = format_sparkline(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0], 7);
        assert_eq!(ascending.chars().count(), 7);
        assert!(ascending.contains('▁') && ascending.contains('█'));
        assert_eq!(format_sparkline(&[1.0, 2.0, 3.0, 4.0, 5.0], 3).chars().count(), 3);
        assert_eq!(collect_speed_values(&[], 7), Vec::<f64>::new());
        assert_eq!(
            collect_speed_values(&[SpeedRecord { duration_ms: None, output: Some(100.0) }], 7),
            Vec::<f64>::new()
        );
        assert_eq!(
            collect_speed_values(&[SpeedRecord { duration_ms: Some(400.0), output: Some(100.0) }], 7),
            Vec::<f64>::new()
        );
        assert_eq!(
            collect_speed_values(&[SpeedRecord { duration_ms: Some(1000.0), output: Some(100.0) }], 7),
            vec![100.0]
        );
        assert_eq!(
            collect_speed_values(
                &[
                    SpeedRecord { duration_ms: Some(1000.0), output: Some(100.0) },
                    SpeedRecord { duration_ms: Some(1000.0), output: Some(200.0) },
                    SpeedRecord { duration_ms: Some(1000.0), output: Some(300.0) },
                ],
                2,
            ),
            vec![200.0, 300.0]
        );
    }

    #[test]
    fn subagent_detail_fitting() {
        let cost = DEFAULT_COST_DISPLAY;
        let sub = SubAgentSummary {
            name_prefix: String::new(),
            detail_prefix: "  ".to_owned(),
            id: "sub-1".to_owned(),
            running: false,
            model: "claude-sonnet".to_owned(),
            provider_id: "anthropic".to_owned(),
            cost: 0.01,
            input: 1000.0,
            output: 200.0,
            ..SubAgentSummary::default()
        };
        let details =
            format_sub_agent_details(&SubAgentSummary { speed: Some(81.0), cost: 0.42, ..sub.clone() }, true, &cost);
        assert_eq!(details.speed, Some(parts("81", " tok/s")));
        assert_eq!(details.cost, "$0.42");
        let details_disabled =
            format_sub_agent_details(&SubAgentSummary { speed: Some(81.0), cost: 0.42, ..sub.clone() }, false, &cost);
        assert_eq!(details_disabled.speed, None);
        assert_eq!(details_disabled.cost, "$0.42");
        assert_eq!(
            format_sub_agent_details(&SubAgentSummary { cost: 0.0, ..sub.clone() }, true, &cost),
            SubAgentDetails { speed: None, cost: String::new() }
        );
        assert_eq!(
            format_sub_agent_details(&SubAgentSummary { cost: 0.0005, ..sub.clone() }, true, &cost).cost,
            "<$0.01"
        );

        let values = format_sub_agent_details(&SubAgentSummary { speed: Some(81.0), ..sub.clone() }, true, &cost);
        let measure = |text: &str| visual_width(text);
        let fit = |width: i64| fit_sub_agent_details(width, "claude-haiku-5-5", "", "…abcde", &values, &measure);
        assert_eq!(
            fit(38),
            SubAgentFittedDetails {
                model: "claude-haiku-5-5".to_owned(),
                id: "…abcde".to_owned(),
                speed: values.speed.clone(),
                cost: "$0.01".to_owned()
            }
        );
        assert_eq!(
            fit(29),
            SubAgentFittedDetails {
                model: "claude-haiku-5-5".to_owned(),
                id: "…abcde".to_owned(),
                speed: None,
                cost: "$0.01".to_owned()
            }
        );
        assert_eq!(
            fit(19),
            SubAgentFittedDetails {
                model: "…de-haiku-5-5".to_owned(),
                id: String::new(),
                speed: None,
                cost: "$0.01".to_owned()
            }
        );
        let cost_only = format_sub_agent_details(&SubAgentSummary { cost: 0.42, ..sub.clone() }, false, &cost);
        for version in ["5", "6"] {
            let model_name = format!("claude-sonnet-4-{version}");
            let fit = |width: i64| fit_sub_agent_details(width, &model_name, "", "", &cost_only, &measure);
            assert_eq!(
                fit(12),
                SubAgentFittedDetails {
                    model: format!("…t-4-{version}"),
                    id: String::new(),
                    speed: None,
                    cost: "$0.42".to_owned()
                }
            );
            assert_eq!(
                fit(11),
                SubAgentFittedDetails {
                    model: format!("…sonnet-4-{version}"),
                    id: String::new(),
                    speed: None,
                    cost: String::new()
                }
            );
        }
        assert_eq!(
            fit_sub_agent_details(9, "GPT", "", "", &cost_only, &measure),
            SubAgentFittedDetails { model: "GPT".to_owned(), id: String::new(), speed: None, cost: "$0.42".to_owned() }
        );
        let fit_title = |width: i64, title: &str| fit_agent_title(title, width, 3, &measure);
        assert_eq!(fit_title(10, "Review title"), AgentTitleFit { label: "Revie…".to_owned(), show_tokens: true });
        assert_eq!(fit_title(9, "Review title"), AgentTitleFit { label: "Review t…".to_owned(), show_tokens: false });
        assert_eq!(fit_title(7, "Fix"), AgentTitleFit { label: "Fix".to_owned(), show_tokens: true });
        assert_eq!(
            fit_title(15, "界界界界界 ABC"),
            AgentTitleFit { label: "界界界界界…".to_owned(), show_tokens: true }
        );
        assert_eq!(
            fit_title(14, "界界界界界 ABC"),
            AgentTitleFit { label: "界界界界界 ABC".to_owned(), show_tokens: false }
        );
        assert_eq!(agent_status(true, Some(AgentOutcome::Failed)).glyph, "●");
        assert_eq!(agent_status(false, Some(AgentOutcome::Succeeded)).glyph, "✓");
        assert_eq!(agent_status(false, Some(AgentOutcome::Failed)).glyph, "×");
        assert_eq!(agent_status(false, Some(AgentOutcome::Interrupted)).glyph, "■");
        assert_eq!(agent_status(false, None).glyph, "○");
        assert_eq!(agent_status(false, None).glyph.chars().count(), 1);
        for outcome in
            [None, Some(AgentOutcome::Succeeded), Some(AgentOutcome::Failed), Some(AgentOutcome::Interrupted)]
        {
            assert_eq!(agent_status(false, outcome).glyph.chars().count(), 1);
        }
    }

    #[test]
    fn header_summaries_text() {
        let text = |summary: &[SummaryPart]| summary_text(summary);
        let cost = CostDisplayConfig { decimals: 3, min_display: 0.01 };
        assert_eq!(format_cost(0.0, false, &cost), "");
        assert_eq!(format_cost(0.0, true, &cost), "$0.000");
        assert_eq!(format_cost(0.004, true, &cost), "<$0.01");
        assert_eq!(text(&cost_summary(0.0, &cost, true, Ink::token(PaletteKey::Success)).unwrap()), "$0.000");
        assert!(cost_summary(0.0, &cost, false, Ink::token(PaletteKey::Success)).is_none());
        assert_eq!(
            text(
                &context_summary(
                    &ContextFill { used: 122_600.0, limit: 200_000.0, pct: 61.3 },
                    Ink::token(PaletteKey::Text)
                )
                .unwrap()
            ),
            "122.6K (61.3%)"
        );
        assert_eq!(
            text(
                &context_summary(&ContextFill { used: 160.0, limit: 0.0, pct: 0.0 }, Ink::token(PaletteKey::Text))
                    .unwrap()
            ),
            "160"
        );
        assert!(
            context_summary(&ContextFill { used: 0.0, limit: 200_000.0, pct: 0.0 }, Ink::token(PaletteKey::Text))
                .is_none()
        );
        let rest = vec![SummaryPart::text("18 calls", Ink::token(PaletteKey::Muted))];
        let running =
            activity_summary(2, Some(rest.clone()), Ink::token(PaletteKey::Text), Ink::token(PaletteKey::Muted));
        assert_eq!(running[0], SummaryPart::Spinner { color: Ink::token(PaletteKey::Text) });
        assert_eq!(text(&running), "⠋2 · 18 calls");
        assert_eq!(
            text(&activity_summary(0, Some(rest), Ink::token(PaletteKey::Text), Ink::token(PaletteKey::Muted))),
            "18 calls"
        );
        assert_eq!(
            text(&text_size_summary(
                &[
                    Some(TextSize { value: 3000.0, unit: TextUnit::Tokens }),
                    Some(TextSize { value: 800.0, unit: TextUnit::Tokens })
                ],
                Ink::token(PaletteKey::Muted),
            )),
            "~3.8K"
        );
        assert_eq!(
            text(&text_size_summary(
                &[Some(TextSize { value: 6.0 * 1024.0, unit: TextUnit::Bytes }), None],
                Ink::token(PaletteKey::Muted),
            )),
            "≥6 KiB"
        );
        assert_eq!(text(&text_size_summary(&[None], Ink::token(PaletteKey::Muted))), "—");
        let model_summary_value = model_summary(
            "claude-opus-5-5-extended",
            Some("high"),
            16,
            Ink::token(PaletteKey::Text),
            Ink::token(PaletteKey::Text),
            &|value| visual_width(value),
        )
        .unwrap();
        assert_eq!(text(&model_summary_value), "…-extended #high");
        assert_eq!(
            text(
                &model_summary(
                    "gpt-6",
                    Some("default"),
                    16,
                    Ink::token(PaletteKey::Text),
                    Ink::token(PaletteKey::Text),
                    &|value| visual_width(value)
                )
                .unwrap()
            ),
            "gpt-6"
        );
        assert_eq!(
            text(
                &speed_summary(
                    &StreamingNow::new(StreamingPhase::Active, 45.0),
                    30.0,
                    "Last:",
                    Ink::token(PaletteKey::Success),
                    Ink::token(PaletteKey::Muted)
                )
                .unwrap()
            ),
            "~45 tok/s"
        );
        assert_eq!(
            text(
                &speed_summary(
                    &StreamingNow::new(StreamingPhase::Active, 0.0),
                    30.0,
                    "Last:",
                    Ink::token(PaletteKey::Success),
                    Ink::token(PaletteKey::Muted)
                )
                .unwrap()
            ),
            "Last: 30 tok/s"
        );
        assert!(
            speed_summary(
                &StreamingNow::new(StreamingPhase::Idle, 0.0),
                0.0,
                "Last:",
                Ink::token(PaletteKey::Success),
                Ink::token(PaletteKey::Muted)
            )
            .is_none()
        );
        let snapshot = SessionSnapshot {
            model: String::new(),
            provider_id: String::new(),
            variant: None,
            input: 1000.0,
            output: 500.0,
            reasoning: 0.0,
            cache_read: 200.0,
            cache_write: 0.0,
            cost: 0.0,
        };
        let cfg2 = DEFAULT_COST_DISPLAY;
        assert_eq!(
            text(
                &session_summary(
                    &snapshot,
                    &cfg2,
                    Ink::token(PaletteKey::Success),
                    Ink::token(PaletteKey::Muted),
                    "tok"
                )
                .unwrap()
            ),
            "1.7K tok"
        );
        assert_eq!(
            text(
                &session_summary(
                    &SessionSnapshot { cost: 0.004, ..snapshot.clone() },
                    &cfg2,
                    Ink::token(PaletteKey::Success),
                    Ink::token(PaletteKey::Muted),
                    "tok"
                )
                .unwrap()
            ),
            "<$0.01"
        );
        assert!(
            session_summary(
                &SessionSnapshot { input: 0.0, output: 0.0, cache_read: 0.0, ..snapshot },
                &cfg2,
                Ink::token(PaletteKey::Success),
                Ink::token(PaletteKey::Muted),
                "tok"
            )
            .is_none()
        );
        assert!(ttl_summary(None).is_none());
        assert_eq!(
            text(
                &ttl_summary(Some(&CacheTtlState {
                    elapsed_ms: 65_000.0,
                    ttl_ms: 300_000.0,
                    status: TtlStatus { icon: "●", level: TtlLevel::Fresh }
                }))
                .unwrap()
            ),
            "● 1m 5s"
        );
        assert_eq!(
            ttl_summary(Some(&CacheTtlState {
                elapsed_ms: 400_000.0,
                ttl_ms: 300_000.0,
                status: TtlStatus { icon: "◐", level: TtlLevel::Aging }
            }))
            .unwrap()[0]
                .color(),
            &Ink::token(PaletteKey::Warning)
        );
    }

    #[test]
    fn compute_usage_integration() {
        let model_info = model(json!({
            "id": "test-model", "modelID": "test-model", "providerID": "test-provider", "name": "Test Model",
            "family": "reasoning",
            "capabilities": { "tools": true, "input": ["text"], "output": ["text"] },
            "variants": [], "time": { "released": 0 },
            "cost": [{ "input": 2, "output": 1, "cache": { "read": 0.5, "write": 1 } }],
            "status": "active", "enabled": true, "limit": { "context": 4000, "output": 1000 }
        }));
        let context = vec![message(json!({
            "id": "assistant", "type": "assistant", "agent": "build",
            "model": { "id": "test-model", "providerID": "test-provider" },
            "content": [{ "type": "text", "text": "hello" }],
            "time": { "created": 1000, "streamed": 3000, "completed": 3500 },
            "tokens": { "input": 100, "output": 20, "reasoning": 0, "cache": { "read": 50, "write": 10 } },
            "cost": 2.0
        }))];
        let main = SessionSnapshot {
            model: "test-model".to_owned(),
            provider_id: "test-provider".to_owned(),
            cost: 2.0,
            input: 100.0,
            output: 20.0,
            cache_read: 50.0,
            cache_write: 10.0,
            ..SessionSnapshot::default()
        };
        let sub_agent = SubAgentSummary {
            id: "sub-1".to_owned(),
            model: "test-model".to_owned(),
            provider_id: "test-provider".to_owned(),
            running: false,
            cost: 1.0,
            cache_read: 1_000_000.0,
            ..SubAgentSummary::default()
        };
        let config = normalize_plugin_config(&json!({}));
        let mut folds = HashMap::new();
        folds.insert("tools".to_owned(), true);
        let sections = config.display.sections;
        let first_output = HashMap::new();
        let ttft = HashMap::from([("assistant".to_owned(), 250.0)]);
        let streaming = StreamingNow::default();
        let sub_agents = [sub_agent];
        let models = [model_info];
        let input = UsageInput {
            turns: session_turns(&context, None),
            context: &context,
            context_used: 180.0,
            prompt_tokens: 160.0,
            main: &main,
            sub_agents: &sub_agents,
            models: &models,
            first_output_time: &first_output,
            ttft_ms: &ttft,
            system_prompt_text: "",
            config: &config,
            panel_open: true,
            sections: &sections,
            folds: &folds,
            streaming_now: &streaming,
            retry_count: 0,
            agent_popup_style: AgentPopupStyle::ContrastBorder,
        };
        let computed = compute_usage(&input);
        assert_eq!(computed.pct_label, "33.3%");
        assert_eq!(computed.session_pct, "33.3%");
        assert_eq!(computed.context_fill, ContextFill { used: 180.0, limit: 4000.0, pct: 4.5 });
        assert_eq!(computed.context_fill_text, "180 / 4K (4.5%)");
        assert_eq!(computed.turns, 1);
        assert_eq!(computed.pricing.input_rate, 2.0);
        assert_eq!(computed.pricing.saved, 0.000_075);
        assert_eq!(computed.last_turn_cost, 2.0);
        assert_eq!(computed.model_short, "test-model");
        assert_eq!(computed.provider_display, "test-provider · reasoning");
        assert_eq!(computed.model_limits_text.as_deref(), Some("↔4K ↓1K"));
        assert_eq!(computed.model_variant_suffix, "#default");
        assert_eq!(computed.last_ttft, Some(250.0));
        assert_eq!(computed.last_ttft_label, "250ms");
        assert_eq!(computed.total_sub_cost, 1.0);
        assert_eq!(computed.subs_saved, 1.5);
        assert_eq!(summary_text(&computed.summary_usage(20)), "180 (4.5%) · $3.00");
        assert_eq!(summary_text(&computed.summary_model(20)), "test-model");
        assert_eq!(summary_text(&computed.summary_agents(20)), "$1.00");
        assert!(computed.has_data);
        assert_eq!(computed.context_breakdown.map(|breakdown| breakdown.unit), Some(TextUnit::Tokens));
        assert_eq!(computed.agent_popup_style, AgentPopupStyle::ContrastBorder);
        assert_eq!(computed.context_rows.len(), 2);
    }
}
