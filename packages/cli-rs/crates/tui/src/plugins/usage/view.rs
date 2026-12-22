//! Native v2 node rendering for the usage panel, sub-agent tooltips, and context menu.
//!
//! The layout math, labels, and colors come from [`super::model`] so the native renderer stays in
//! parity with the TypeScript `opencode-tui-usage` plugin.

use opencode_plugin::abi::interact::Interact;
use opencode_plugin::abi::v2::{self, Node};
use opencode_plugin::abi::{Border, Click, Color, Edges, Layout, Rgba, Sides, Span, Width, Wrap};

use super::folds::Folds;
use super::model::{
    AgentPopupStyle, CacheTtlState, ComputedUsage, DisplayValue, HEADER_PREFIX, Ink, PANEL_GUTTER, PaletteKey,
    SPINNER_PLACEHOLDER, STRINGS, StreamingTone, SubAgentRowView, SummaryPart, TITLE_TOKEN_GAP, TextParts,
    TokenDetailRow, DEFAULT_PANEL_WIDTH, column_padding, display_variant, fit_row_label, format_cache_ttl,
    justify_row, metric_row_gap, model_row_color, pad_before_title_summary, sep_after_prefix, separator_line,
    summary_text, summary_width, ttl_color_role, visual_width,
};

/// Sidebar label kept in sync with the plugin's `package.json` version.
pub const PLUGIN_VERSION: &str = "2.9.0-fork.lite.1";

const PANEL_ID: &str = "usage.panel";
const PANEL_TITLE_ID: &str = "usage.panel.title";
const TOOLTIP_ID: &str = "usage.tooltip";
const MENU_ID: &str = "usage.menu";
const MENU_OPEN_ID: &str = "usage.menu.open";
const MENU_COPY_ID: &str = "usage.menu.copy";
const MODEL_ID: &str = "usage.model";
const VARIANT_ID: &str = "usage.variant";
const MENU_WIDTH: u16 = 17;
const TOOLTIP_PREFERRED_WIDTH: u16 = 42;

pub struct ViewInput<'a> {
    pub usage: &'a ComputedUsage,
    pub folds: &'a Folds,
    pub cache_ttl: Option<&'a CacheTtlState>,
    /// Actual cells available to the panel (SurfaceInput.width); 0 falls back to DEFAULT_PANEL_WIDTH.
    pub width: u16,
    /// Session that the panel belongs to (used only for overlay/view ids if needed).
    pub session_id: &'a str,
    /// Only the cache TTL changed since the last accepted view: rebuild the Cache section and reuse every other
    /// section's accepted subtree (`Node::keep`). Keeps a 500+ row subagent list cheap on the one-second TTL tick.
    pub ttl_only: bool,
    /// The subagent summaries did not change since the last accepted view: reuse the Subagents section subtree.
    pub keep_agents: bool,
}

/// Tooltip overlay node (for the hover/agent tooltip surface) or context-menu overlay node.
#[derive(Clone, Debug)]
pub enum TooltipKind {
    Title,
    Id,
}

pub struct TooltipInput<'a> {
    pub kind: TooltipKind,
    pub title: &'a str,
    pub agent: &'a str,
    pub session_id: &'a str,
    pub model: &'a str,
    pub provider_id: &'a str,
    pub variant: Option<&'a str>,
    pub popup_style: AgentPopupStyle,
    pub width: u16,
}

fn token_color(token: &'static str) -> Color {
    Color::from(token)
}

fn muted_color() -> Color {
    token_color("text.muted")
}

fn text_color() -> Color {
    token_color("text.base")
}

fn success_color() -> Color {
    token_color("text.feedback.success.base")
}

fn warning_color() -> Color {
    token_color("text.feedback.warning.base")
}

fn error_color() -> Color {
    token_color("text.feedback.error.base")
}

fn border_color() -> Color {
    token_color("border.base")
}

fn palette_color(key: PaletteKey) -> Color {
    token_color(key.token())
}

fn ink_color(ink: &Ink) -> Color {
    match ink {
        Ink::Token(key) => palette_color(*key),
        Ink::Hex(value) => hex_color(value),
    }
}

fn hex_color(value: &str) -> Color {
    match Rgba::parse(value) {
        Some(rgba) => Color::Rgba(rgba),
        None => text_color(),
    }
}

#[derive(Clone, Copy)]
struct ValueParts<'a> {
    value: &'a str,
    suffix: &'a str,
    trailing: &'a str,
}

impl<'a> ValueParts<'a> {
    fn text_only(value: &'a str) -> Self {
        Self { value, suffix: "", trailing: "" }
    }

    fn from_parts(parts: &'a TextParts) -> Self {
        Self { value: &parts.value, suffix: &parts.suffix, trailing: "" }
    }

    fn from_display(display: &'a DisplayValue) -> Self {
        Self {
            value: &display.value,
            suffix: &display.suffix,
            trailing: &display.trailing_padding,
        }
    }

    fn text(&self) -> String {
        format!("{}{}{}", self.value, self.suffix, self.trailing)
    }
}

fn push_value_spans(spans: &mut Vec<Span>, value: ValueParts<'_>, color: Color) {
    if !value.value.is_empty() {
        spans.push(Span::new(value.value).fg(color.clone()));
    }
    if !value.suffix.is_empty() {
        spans.push(Span::new(value.suffix).fg(color).dim());
    }
    if !value.trailing.is_empty() {
        spans.push(Span::new(value.trailing));
    }
}

fn metric_row(
    label: &str,
    value: ValueParts<'_>,
    gauge: i64,
    fit_label: bool,
    label_color: Color,
    value_color: Color,
) -> Node {
    let value_text = value.text();
    let label = if fit_label { fit_row_label(label, &value_text, gauge) } else { label.to_owned() };
    let gap = metric_row_gap(&label, &value_text, gauge);
    let mut spans = vec![Span::new(label).fg(label_color), Span::new(gap)];
    push_value_spans(&mut spans, value, value_color);
    Node::text(spans).wrap(Wrap::None).layout(Layout::default().min_width(0))
}

fn summary_nodes(summary: &[SummaryPart]) -> Vec<Node> {
    summary
        .iter()
        .map(|part| match part {
            SummaryPart::Text { text, color } => {
                Node::text([Span::new(text.clone()).fg(ink_color(color))])
            }
            SummaryPart::Spinner { color } => {
                Node::text([Span::new(SPINNER_PLACEHOLDER).fg(ink_color(color))])
            }
        })
        .map(|node| node.wrap(Wrap::None).layout(Layout::default().shrink(false)))
        .collect()
}

fn summary_columns(title: &str, suffix: Option<&str>, gauge: i64, inset: i64) -> usize {
    let prefix = format!("▶ {title}{} ", suffix.unwrap_or(""));
    (gauge + inset - visual_width(&prefix) - 2).max(0) as usize
}

fn panel_title(open: bool, usage: &ComputedUsage, panel_width: i64, gutter: i64) -> Node {
    let title = STRINGS.title;
    let title_width = visual_width(title);
    let mut spans = vec![
        Span::new(if open { "▼ " } else { "▶ " }).fg(muted_color()),
        Span::new(title).fg(palette_color(PaletteKey::Primary)).bold(),
    ];
    if open && !PLUGIN_VERSION.is_empty() {
        spans.push(Span::new(format!(" (v{PLUGIN_VERSION})")).fg(muted_color()));
    }
    let summary = if open {
        None
    } else {
        let columns = (panel_width - gutter - HEADER_PREFIX - title_width - 1).max(0) as usize;
        let parts = usage.summary_usage(columns);
        if parts.is_empty() { None } else { Some(parts) }
    };
    let mut children = Vec::new();
    if let Some(parts) = &summary {
        let padding = pad_before_title_summary(panel_width, gutter, title_width, summary_width(parts));
        spans.push(Span::new(" ".repeat(padding)));
    }
    children.push(Node::text(spans).wrap(Wrap::None).layout(Layout::default().shrink(false)));
    if let Some(parts) = &summary {
        children.extend(summary_nodes(parts));
    }
    Node::row(children)
        .with_id(PANEL_TITLE_ID)
        .on_click(Click::command("usage.toggle").input("panel").on_down())
        .clip()
        .layout(Layout::default().height(Width::Cells(1)).shrink(false).min_width(0))
}

fn section(
    key: &str,
    open: bool,
    title: &str,
    suffix: Option<&str>,
    summary: Option<Vec<SummaryPart>>,
    gauge: i64,
    inset: i64,
    body: Vec<Node>,
) -> Node {
    let arrow = if open { "▼" } else { "▶" };
    let suffix = suffix.unwrap_or("");
    let prefix = format!("{arrow} {title}{suffix} ");
    let row_width = gauge + inset;
    let mut left = vec![
        Span::new(format!("{arrow} ")).fg(muted_color()),
        Span::new(title).fg(palette_color(PaletteKey::Primary)).bold(),
    ];
    if !suffix.is_empty() {
        left.push(Span::new(suffix).fg(muted_color()));
    }
    let summary = summary.filter(|parts| !parts.is_empty());
    let mut header_children = Vec::new();
    match (&summary, open) {
        (Some(parts), false) => {
            let rest = sep_after_prefix(&format!("{prefix} {}", summary_text(parts)), row_width);
            let fill = if inset > 0 { " ".repeat(rest.chars().count()) } else { rest };
            left.push(Span::new(format!(" {fill} ")).fg(muted_color()));
            header_children.push(Node::text(left).wrap(Wrap::None).layout(Layout::default().shrink(false)));
            header_children.extend(summary_nodes(parts));
        }
        _ => {
            let filler = if inset > 0 {
                String::new()
            } else {
                format!(" {}", sep_after_prefix(&prefix, gauge))
            };
            if !filler.is_empty() {
                left.push(Span::new(filler).fg(muted_color()));
            }
            header_children.push(Node::text(left).wrap(Wrap::None).layout(Layout::default().shrink(false)));
        }
    }
    let header = Node::row(header_children)
        .with_id(format!("usage.header.{key}"))
        .on_click(Click::command("usage.toggle").input(key).on_down())
        .clip()
        .layout(Layout::default().height(Width::Cells(1)).shrink(false).min_width(0));
    let mut content = vec![header];
    if open {
        content.extend(body);
    }
    let mut boxed = Node::column(content);
    if inset > 0 {
        boxed = boxed.padding_sides(Edges { left: inset as i16, right: 0, top: 0, bottom: 0 });
    }
    boxed.with_id(format!("usage.section.{key}"))
}

fn token_rows(rows: &[TokenDetailRow], gauge: i64) -> Vec<Node> {
    let muted = muted_color();
    rows.iter()
        .map(|row| {
            let value = ValueParts { value: &row.value, suffix: row.suffix, trailing: "" };
            metric_row(row.label, value, gauge, false, muted.clone(), muted.clone())
        })
        .collect()
}

fn cache_body(usage: &ComputedUsage, cache_ttl: Option<&CacheTtlState>, gauge: i64) -> Vec<Node> {
    let text = text_color();
    let muted = muted_color();
    let mut hit_spans = vec![
        Span::new(format!("{} ", usage.hit_label)).fg(text.clone()),
        Span::new(format!("[{}] ", usage.bar_for_gauge(gauge))).fg(palette_color(usage.hit_color_role)),
        Span::new(usage.pct_label.clone()).fg(text.clone()),
    ];
    if usage.has_trend {
        hit_spans.push(Span::new(format!(" {}", usage.trend_label)).fg(palette_color(usage.trend_color_role)));
    }
    let mut rows = vec![Node::text(hit_spans).wrap(Wrap::None).layout(Layout::default().min_width(0))];
    rows.push(metric_row(
        STRINGS.total_hit,
        ValueParts::text_only(&usage.session_pct),
        gauge,
        false,
        muted.clone(),
        muted.clone(),
    ));
    if let Some(state) = cache_ttl {
        let value = format_cache_ttl(state);
        let color = palette_color(ttl_color_role(state.status.level));
        let row = justify_row(STRINGS.sec_ttl, &value, gauge);
        rows.push(Node::text([Span::new(row).fg(color)]).wrap(Wrap::None).layout(Layout::default().min_width(0)));
    }
    rows
}

fn context_body(usage: &ComputedUsage, gauge: i64) -> Vec<Node> {
    let text = text_color();
    let muted = muted_color();
    let mut rows = vec![metric_row(
        STRINGS.fill,
        ValueParts::text_only(&usage.context_fill_text),
        gauge,
        false,
        text.clone(),
        text,
    )];
    if usage.compaction.compacted {
        let presentation = &usage.compaction_presentation;
        let role_color = palette_color(presentation.role);
        let mut spans = Vec::new();
        if presentation.spinning {
            spans.push(Span::new(SPINNER_PLACEHOLDER).fg(role_color.clone()));
            spans.push(Span::new(" "));
        }
        spans.push(Span::new(presentation.label).fg(role_color));
        if let Some(reason) = &usage.compaction_reason {
            spans.push(Span::new(format!(" {reason}")).fg(muted.clone()));
        }
        rows.push(Node::text(spans).wrap(Wrap::None).layout(Layout::default().min_width(0)));
    }
    for row in &usage.context_rows {
        let display = row.display_value();
        rows.push(metric_row(
            row.label,
            ValueParts::from_display(&display),
            gauge,
            true,
            muted.clone(),
            muted.clone(),
        ));
    }
    rows
}

fn session_body(usage: &ComputedUsage, gauge: i64) -> Vec<Node> {
    let muted = muted_color();
    let success = success_color();
    let mut rows = token_rows(&usage.session_token_rows, gauge);
    if usage.last_turn_cost > 0.0 {
        rows.push(metric_row(
            STRINGS.last_turn_cost,
            ValueParts::text_only(&usage.last_turn_cost_display),
            gauge,
            false,
            muted.clone(),
            muted.clone(),
        ));
    }
    if usage.pricing.saved > 0.0 {
        rows.push(metric_row(
            STRINGS.saved,
            ValueParts::text_only(&usage.saved_display),
            gauge,
            false,
            muted.clone(),
            muted.clone(),
        ));
    }
    if usage.main.cost > 0.0 {
        rows.push(metric_row(
            STRINGS.cost,
            ValueParts::text_only(&usage.main_cost_display),
            gauge,
            false,
            success.clone(),
            success,
        ));
    }
    rows
}

fn model_body(usage: &ComputedUsage, gauge: i64) -> Vec<Node> {
    let muted = muted_color();
    let text = text_color();
    let mut rows = Vec::new();
    if let Some(name) = &usage.model_display_name {
        rows.push(metric_row(
            "Name:",
            ValueParts::text_only(name),
            gauge,
            false,
            muted.clone(),
            text.clone(),
        ));
    }
    if !usage.model_short.is_empty() {
        let label = STRINGS.model;
        let value = usage.model_short.as_str();
        let suffix = usage.model_variant_suffix.as_str();
        let used = visual_width(label) + visual_width(value) + visual_width(suffix) + 1;
        let gap = (gauge - used).max(1) as usize;
        let model = Node::text(vec![
            Span::new(label).fg(muted.clone()),
            Span::new(" ".repeat(gap)),
            Span::new(value).fg(hex_color(&usage.model_row_color)),
        ])
        .with_id(MODEL_ID)
        .on_click(Click::command("model.list"))
        .wrap(Wrap::None)
        .layout(Layout::default().shrink(false));
        let variant = Node::text([Span::new(format!(" {suffix}")).fg(text.clone())])
            .with_id(VARIANT_ID)
            .on_click(Click::command("variant.list"))
            .wrap(Wrap::None)
            .layout(Layout::default().shrink(false));
        rows.push(
            Node::row(vec![model, variant])
                .layout(Layout::default().height(Width::Cells(1)).shrink(false).min_width(0)),
        );
    }
    if !usage.provider_name.is_empty() {
        rows.push(metric_row(
            STRINGS.provider,
            ValueParts::text_only(&usage.provider_display),
            gauge,
            false,
            muted.clone(),
            muted.clone(),
        ));
    }
    if let Some(limits) = usage.model_limits.as_deref() {
        rows.push(metric_row(
            "Limits:",
            ValueParts::text_only(limits),
            gauge,
            false,
            muted.clone(),
            muted.clone(),
        ));
    }
    if let Some(next) = &usage.next_tier {
        rows.push(metric_row(
            next.label,
            ValueParts::from_parts(&next.value),
            gauge,
            false,
            muted.clone(),
            muted.clone(),
        ));
    }
    if usage.pricing.input_rate > 0.0 {
        rows.push(
            Node::text([Span::new(usage.pricing_tier_label.clone()).fg(muted.clone())])
                .wrap(Wrap::None)
                .layout(Layout::default().min_width(0)),
        );
        for row in &usage.pricing_rows {
            let gap = (gauge - visual_width("  ") - visual_width(&row.label) - visual_width(&row.value)).max(1);
            let line = format!("  {}{}{}", row.label, " ".repeat(gap as usize), row.value);
            rows.push(
                Node::text([Span::new(line).fg(muted.clone())])
                    .wrap(Wrap::None)
                    .layout(Layout::default().min_width(0)),
            );
        }
    }
    rows
}

fn tools_body(usage: &ComputedUsage, gauge: i64) -> Vec<Node> {
    let muted = muted_color();
    let error = error_color();
    let text = text_color();
    let counter_width = usage.tool_counter_width;
    let size_width = usage.tool_size_width;
    usage
        .tool_rows
        .iter()
        .map(|row| {
            let name = row.detail_name_column(gauge, counter_width, size_width);
            let mut spans = vec![
                Span::new(name).fg(muted.clone()),
                Span::new(column_padding(&row.counters, counter_width)).fg(muted.clone()),
            ];
            if !row.running.is_empty() {
                spans.push(Span::new(SPINNER_PLACEHOLDER).fg(text.clone()));
                spans.push(Span::new(format!("{} ", row.running)).fg(muted.clone()));
            }
            if !row.failed.is_empty() {
                spans.push(Span::new(format!("{} ", row.failed)).fg(error.clone()));
            }
            spans.push(Span::new(format!("{} ", row.calls)).fg(muted.clone()));
            spans.push(Span::new(column_padding(&row.size_text, size_width)).fg(muted.clone()));
            spans.push(Span::new(row.size.value.clone()).fg(muted.clone()));
            if !row.size.suffix.is_empty() {
                spans.push(Span::new(row.size.suffix.clone()).fg(muted.clone()).dim());
            }
            Node::text(spans).wrap(Wrap::None).layout(Layout::default().min_width(0))
        })
        .collect()
}

fn skills_body(usage: &ComputedUsage, gauge: i64) -> Vec<Node> {
    let muted = muted_color();
    let multiplier_width = usage.skill_multiplier_width;
    let size_width = usage.skill_size_width;
    usage
        .skill_rows
        .iter()
        .map(|row| {
            let name = row.detail_name_column(gauge, multiplier_width, size_width);
            let mut spans = vec![
                Span::new(name).fg(muted.clone()),
                Span::new(column_padding(&row.multiplier, multiplier_width)).fg(muted.clone()),
                Span::new(format!("{} ", row.multiplier)).fg(muted.clone()),
                Span::new(column_padding(&row.size_text, size_width)).fg(muted.clone()),
                Span::new(row.size.value.clone()).fg(muted.clone()),
            ];
            if !row.size.suffix.is_empty() {
                spans.push(Span::new(row.size.suffix.clone()).fg(muted.clone()).dim());
            }
            Node::text(spans).wrap(Wrap::None).layout(Layout::default().min_width(0))
        })
        .collect()
}

fn speed_body(usage: &ComputedUsage, gauge: i64) -> Vec<Node> {
    let muted = muted_color();
    let text = text_color();
    let success = success_color();
    let warning = warning_color();
    let mut rows = Vec::new();
    let now_color = if usage.now_display.tone == StreamingTone::Live {
        success.clone()
    } else {
        muted.clone()
    };
    rows.push(metric_row(
        STRINGS.now,
        ValueParts { value: &usage.now_display.value, suffix: &usage.now_display.suffix, trailing: "" },
        gauge,
        false,
        now_color.clone(),
        now_color,
    ));
    rows.push(metric_row(
        STRINGS.last_call,
        ValueParts::from_parts(&usage.last_speed_display),
        gauge,
        false,
        muted.clone(),
        muted.clone(),
    ));
    rows.push(metric_row(
        STRINGS.avg,
        ValueParts::from_parts(&usage.avg_speed_display),
        gauge,
        false,
        muted.clone(),
        muted.clone(),
    ));
    if !usage.sparkline.is_empty() {
        rows.push(metric_row(
            STRINGS.trend,
            ValueParts::text_only(&usage.sparkline),
            gauge,
            false,
            muted.clone(),
            muted.clone(),
        ));
    }
    let ttft_color = if usage.last_ttft.is_some() { text.clone() } else { muted.clone() };
    rows.push(metric_row(
        STRINGS.ttft,
        ValueParts::text_only(&usage.last_ttft_label),
        gauge,
        false,
        ttft_color.clone(),
        ttft_color,
    ));
    if usage.retry_count > 0 {
        let value = usage.retry_count.to_string();
        rows.push(metric_row(
            "Retries",
            ValueParts::text_only(&value),
            gauge,
            false,
            warning.clone(),
            warning,
        ));
    }
    rows
}

fn agents_body(usage: &ComputedUsage, gauge: i64) -> Vec<Node> {
    let muted = muted_color();
    let success = success_color();
    let mut rows = token_rows(&usage.sub_token_rows, gauge);
    if usage.subs_saved > 0.0 {
        rows.push(metric_row(
            STRINGS.saved,
            ValueParts::text_only(&usage.subs_saved_display),
            gauge,
            false,
            muted.clone(),
            muted.clone(),
        ));
    }
    if usage.total_sub_cost > 0.0 {
        rows.push(metric_row(
            STRINGS.cost,
            ValueParts::text_only(&usage.sub_cost_display),
            gauge,
            false,
            success.clone(),
            success,
        ));
    }
    let children: Vec<Node> = usage.sub_rows_at(gauge).iter().map(agent_row).collect();
    rows.push(Node::column(children).layout(Layout::default().shrink(false).min_width(0)));
    rows
}

fn agent_row(row: &SubAgentRowView) -> Node {
    let muted = muted_color();
    let text = text_color();
    let success = success_color();
    let summary = &row.summary;
    let id = summary.id.as_str();
    let open = Click::command("usage.open").input(id);
    let copy = Click::command("usage.copy").input(id);

    let mut top_children = Vec::new();
    if !summary.name_prefix.is_empty() {
        top_children.push(
            Node::text([Span::new(summary.name_prefix.clone()).fg(muted.clone())])
                .wrap(Wrap::None)
                .layout(Layout::default().shrink(false)),
        );
    }
    if summary.running {
        top_children.push(
            Node::text([Span::new(SPINNER_PLACEHOLDER).fg(text.clone())])
                .wrap(Wrap::None)
                .layout(Layout::default().width(Width::Cells(1)).shrink(false)),
        );
    } else {
        top_children.push(
            Node::text([Span::new(row.status.glyph).fg(palette_color(row.status.role.palette()))])
                .wrap(Wrap::None)
                .layout(Layout::default().shrink(false)),
        );
    }
    top_children.push(Node::text([Span::new(" ")]).layout(Layout::default().shrink(false)));
    top_children.push(
        Node::text([Span::new(row.title_fit.label.clone())])
            .with_id(format!("usage.agent.{id}.title"))
            .fg(text)
            .hover_fg(success.clone())
            .hover_events()
            .on_click(open.clone())
            .wrap(Wrap::None)
            .unselectable()
            .layout(Layout::default().shrink(false)),
    );
    top_children.push(Node::column(Vec::new()).layout(Layout::default().grow().min_width(0)));
    if row.title_fit.show_tokens {
        let mut spans = vec![Span::new(row.tokens.value.clone()).fg(muted.clone())];
        if !row.tokens.suffix.is_empty() {
            spans.push(Span::new(row.tokens.suffix.clone()).fg(muted.clone()).dim());
        }
        top_children.push(
            Node::text(spans).wrap(Wrap::None).layout(Layout::default().shrink(false).margin(Edges {
                left: TITLE_TOKEN_GAP as i16,
                ..Edges::default()
            })),
        );
    }
    let top = Node::row(top_children)
        .with_id(format!("usage.agent.{id}.top"))
        .interact(Interact { pointer: true, ..Interact::default() })
        .layout(
            Layout::default()
                .width(Width::Percent(100.0))
                .height(Width::Cells(1))
                .shrink(false)
                .min_width(0),
        );

    let mut detail_children = Vec::new();
    detail_children.push(
        Node::text([Span::new(summary.detail_prefix.clone()).fg(muted.clone())])
            .wrap(Wrap::None)
            .layout(Layout::default().shrink(false)),
    );
    detail_children.push(
        Node::text([Span::new(row.detail_fit.model.clone())])
            .with_id(format!("usage.agent.{id}.model"))
            .fg(hex_color(&row.model_color))
            .hover_fg(success.clone())
            .hover_events()
            .on_click(open)
            .wrap(Wrap::None)
            .unselectable()
            .layout(Layout::default().shrink(false)),
    );
    detail_children.push(Node::column(Vec::new()).layout(Layout::default().grow().min_width(0)));
    if let Some(speed) = &row.detail_fit.speed {
        let mut spans = vec![Span::new(speed.value.clone()).fg(muted.clone())];
        if !speed.suffix.is_empty() {
            spans.push(Span::new(speed.suffix.clone()).fg(muted.clone()).dim());
        }
        detail_children.push(
            Node::text(spans).wrap(Wrap::None).layout(Layout::default().shrink(false).margin(Edges {
                left: 1,
                ..Edges::default()
            })),
        );
    }
    if !row.detail_fit.id.is_empty() {
        detail_children.push(
            Node::text([Span::new(row.detail_fit.id.clone())])
                .with_id(format!("usage.agent.{id}.id"))
                .fg(muted.clone())
                .hover_fg(success.clone())
                .hover_events()
                .on_click(copy)
                .wrap(Wrap::None)
                .unselectable()
                .layout(Layout::default().shrink(false).margin(Edges {
                    left: 1,
                    ..Edges::default()
                })),
        );
    }
    if !row.detail_fit.cost.is_empty() {
        detail_children.push(
            Node::text([Span::new(row.detail_fit.cost.clone()).fg(muted.clone())])
                .wrap(Wrap::None)
                .layout(Layout::default().shrink(false).margin(Edges {
                    left: 1,
                    ..Edges::default()
                })),
        );
    }
    let detail = Node::row(detail_children)
        .with_id(format!("usage.agent.{id}.detail"))
        .interact(Interact { pointer: true, ..Interact::default() })
        .layout(
            Layout::default()
                .width(Width::Percent(100.0))
                .height(Width::Cells(1))
                .shrink(false)
                .min_width(0),
        );

    Node::column(vec![top, detail])
        .with_id(format!("usage.agent.{id}"))
        .layout(
            Layout::default()
                .width(Width::Percent(100.0))
                .height(Width::Cells(2))
                .shrink(false)
                .min_width(0),
        )
}

/// Render the complete usage panel (title row, collapsed summaries, and open sections).
pub fn panel(input: &ViewInput<'_>) -> Node {
    let usage = input.usage;
    let folds = input.folds;
    let display = &usage.config.display;
    let border_on = display.panel_border;
    let panel_width = if input.width == 0 { DEFAULT_PANEL_WIDTH } else { i64::from(input.width) };
    let gutter = if border_on { PANEL_GUTTER } else { 0 };
    let inset = if border_on { 0 } else { HEADER_PREFIX };
    let gauge = (panel_width - gutter - 2 * inset).max(1);
    let panel_open = folds.panel;
    let title = panel_title(panel_open, usage, panel_width, gutter);
    let body: Vec<Node> = if !panel_open {
        Vec::new()
    } else if !usage.has_data {
        let mut children = vec![
            Node::text([Span::new(format!("> {}", STRINGS.no_data)).fg(muted_color())])
                .wrap(Wrap::None)
                .layout(Layout::default().min_width(0)),
        ];
        if usage.sections.model && !usage.model_short.is_empty() {
            if border_on {
                children.push(
                    Node::text([Span::new(separator_line(gauge)).fg(muted_color())])
                        .wrap(Wrap::None)
                        .layout(Layout::default().min_width(0)),
                );
            }
            let open = folds.model;
            let summary = (!open).then(|| {
                usage.summary_model(summary_columns(STRINGS.sec_model, None, gauge, inset))
            });
            let section_body = if open { model_body(usage, gauge) } else { Vec::new() };
            children.push(section(
                "model",
                open,
                STRINGS.sec_model,
                None,
                summary,
                gauge,
                inset,
                section_body,
            ));
        }
        children
    } else {
        let mut children = Vec::new();
        if usage.sections.cache {
            let open = folds.cache;
            let summary = (!open).then(|| {
                usage.summary_cache(summary_columns(STRINGS.sec_cache, None, gauge, inset), input.cache_ttl)
            });
            let section_body = if open { cache_body(usage, input.cache_ttl, gauge) } else { Vec::new() };
            children.push(section(
                "cache",
                open,
                STRINGS.sec_cache,
                None,
                summary,
                gauge,
                inset,
                section_body,
            ));
        }
        if usage.sections.usage {
            if input.ttl_only {
                children.push(Node::keep("usage.section.usage"));
            } else {
                let open = folds.usage;
                let summary = (!open).then(|| {
                    usage.summary_session(summary_columns(STRINGS.sec_usage, None, gauge, inset))
                });
                let section_body = if open { session_body(usage, gauge) } else { Vec::new() };
                children.push(section(
                    "usage",
                    open,
                    STRINGS.sec_usage,
                    None,
                    summary,
                    gauge,
                    inset,
                    section_body,
                ));
            }
        }
        if usage.sections.context {
            if input.ttl_only {
                children.push(Node::keep("usage.section.context"));
            } else {
                let open = folds.context;
                let summary = (!open).then(|| {
                    usage.summary_context(summary_columns(STRINGS.sec_context, None, gauge, inset))
                });
                let section_body = if open { context_body(usage, gauge) } else { Vec::new() };
                children.push(section(
                    "context",
                    open,
                    STRINGS.sec_context,
                    None,
                    summary,
                    gauge,
                    inset,
                    section_body,
                ));
            }
        }
        if usage.sections.tools && !usage.tools.is_empty() {
            if input.ttl_only {
                children.push(Node::keep("usage.section.tools"));
            } else {
                let suffix = usage.tools_header_suffix.as_deref();
                let open = folds.tools;
                let summary = (!open).then(|| {
                    usage.summary_tools(summary_columns(STRINGS.sec_tools, suffix, gauge, inset))
                });
                let section_body = if open { tools_body(usage, gauge) } else { Vec::new() };
                children.push(section(
                    "tools",
                    open,
                    STRINGS.sec_tools,
                    suffix,
                    summary,
                    gauge,
                    inset,
                    section_body,
                ));
            }
        }
        if usage.sections.skills && !usage.skills.is_empty() {
            if input.ttl_only {
                children.push(Node::keep("usage.section.skills"));
            } else {
                let suffix = usage.skills_header_suffix.as_deref();
                let open = folds.skills;
                let summary = (!open).then(|| {
                    usage.summary_skills(summary_columns(STRINGS.sec_skills, suffix, gauge, inset))
                });
                let section_body = if open { skills_body(usage, gauge) } else { Vec::new() };
                children.push(section(
                    "skills",
                    open,
                    STRINGS.sec_skills,
                    suffix,
                    summary,
                    gauge,
                    inset,
                    section_body,
                ));
            }
        }
        if usage.sections.speed {
            if input.ttl_only {
                children.push(Node::keep("usage.section.speed"));
            } else {
                let open = folds.speed;
                let summary = (!open).then(|| {
                    usage.summary_speed(summary_columns(STRINGS.sec_speed, None, gauge, inset))
                });
                let section_body = if open { speed_body(usage, gauge) } else { Vec::new() };
                children.push(section(
                    "speed",
                    open,
                    STRINGS.sec_speed,
                    None,
                    summary,
                    gauge,
                    inset,
                    section_body,
                ));
            }
        }
        if usage.sections.model && !usage.model_short.is_empty() {
            if input.ttl_only {
                children.push(Node::keep("usage.section.model"));
            } else {
                let open = folds.model;
                let summary = (!open).then(|| {
                    usage.summary_model(summary_columns(STRINGS.sec_model, None, gauge, inset))
                });
                let section_body = if open { model_body(usage, gauge) } else { Vec::new() };
                children.push(section(
                    "model",
                    open,
                    STRINGS.sec_model,
                    None,
                    summary,
                    gauge,
                    inset,
                    section_body,
                ));
            }
        }
        if usage.sections.agents && !usage.subs.is_empty() {
            if input.ttl_only || input.keep_agents {
                children.push(Node::keep("usage.section.agents"));
            } else {
                let suffix = usage.subs_header_suffix.as_deref();
                let open = folds.agents;
                let summary = (!open).then(|| {
                    usage.summary_agents(summary_columns(STRINGS.sec_agents, suffix, gauge, inset))
                });
                let section_body = if open { agents_body(usage, gauge) } else { Vec::new() };
                children.push(section(
                    "agents",
                    open,
                    STRINGS.sec_agents,
                    suffix,
                    summary,
                    gauge,
                    inset,
                    section_body,
                ));
            }
        }
        children
    };

    if border_on {
        let mut outer = Vec::new();
        let mut header = Node::column(vec![title]).padding(1, 0);
        if panel_open {
            header = header.border(
                Border::new()
                    .sides(Sides { top: false, right: false, bottom: true, left: false })
                    .color(border_color()),
            );
        }
        outer.push(header);
        if panel_open {
            outer.push(Node::column(body).padding(1, 0));
        }
        Node::column(outer)
            .with_id(PANEL_ID)
            .border(Border::new().color(border_color()))
            .layout(Layout::default().width(Width::Percent(100.0)).min_width(0))
    } else {
        let mut outer = vec![title];
        if panel_open {
            outer.push(Node::column(body).gap(1));
        }
        Node::column(outer)
            .with_id(PANEL_ID)
            .layout(Layout::default().width(Width::Percent(100.0)).min_width(0))
    }
}

fn detail_line(label: &str, value: &str, value_color: Color, label_color: Color) -> Node {
    Node::text(vec![Span::new(label).fg(label_color), Span::new(value).fg(value_color)])
        .wrap(Wrap::Word)
        .unselectable()
}

/// Render the sub-agent tooltip overlay.
pub fn tooltip(input: &TooltipInput<'_>) -> v2::Node {
    let contrast = matches!(input.popup_style, AgentPopupStyle::Contrast | AgentPopupStyle::ContrastBorder);
    let bordered = matches!(input.popup_style, AgentPopupStyle::Border | AgentPopupStyle::ContrastBorder);
    let background: Color =
        Color::from(if contrast { "background.raised.high" } else { "background.raised.base" });
    let muted = muted_color();
    let text = text_color();
    let mut rows = Vec::new();
    match &input.kind {
        TooltipKind::Id => {
            rows.push(
                Node::text([Span::new("Session ID:")])
                    .fg(muted.clone())
                    .wrap(Wrap::Word)
                    .unselectable(),
            );
            rows.push(
                Node::text([Span::new(input.session_id)])
                    .fg(text.clone())
                    .wrap(Wrap::Word)
                    .unselectable(),
            );
        }
        TooltipKind::Title => {
            rows.push(
                Node::text([Span::new(input.title)])
                    .fg(text.clone())
                    .wrap(Wrap::Word)
                    .unselectable(),
            );
            rows.push(detail_line("Agent: ", input.agent, text.clone(), muted.clone()));
            rows.push(detail_line("Session ID: ", input.session_id, text.clone(), muted.clone()));
            let raw_model = input.model;
            let model = if raw_model.is_empty() { "Unknown model" } else { raw_model };
            let model_text = format!("{model}{}", display_variant(input.variant));
            let model_color = hex_color(&model_row_color(raw_model, input.provider_id));
            rows.push(detail_line("Model: ", &model_text, model_color, muted.clone()));
        }
    }
    let width = if input.width == 0 { TOOLTIP_PREFERRED_WIDTH } else { input.width }.max(1);
    let padding = if bordered { (0, 0) } else { (1, 0) };
    let mut node = Node::column(rows)
        .with_id(TOOLTIP_ID)
        .bg(background)
        .padding(padding.0, padding.1)
        .clip()
        .layout(
            Layout::default()
                .width(Width::Cells(width))
                .max_width(Width::Cells(width))
                .min_width(0),
        );
    if bordered {
        node = node.border(Border::new().color(border_color()));
    }
    node
}

/// Render the sub-agent context menu overlay.
pub fn menu(popup_style: AgentPopupStyle, width: u16) -> v2::Node {
    let contrast = matches!(popup_style, AgentPopupStyle::Contrast | AgentPopupStyle::ContrastBorder);
    let border_style = matches!(popup_style, AgentPopupStyle::Border | AgentPopupStyle::ContrastBorder);
    let background: Color =
        Color::from(if contrast { "background.raised.high" } else { "background.raised.base" });
    let highlight: Color =
        Color::from(if contrast { "background.raised.max" } else { "background.raised.high" });
    let available = if width == 0 { MENU_WIDTH } else { width };
    let right_inset = if border_style && available >= MENU_WIDTH - 1 { 1 } else { 0 };
    let menu_width = MENU_WIDTH.min(available.saturating_sub(right_inset)).max(1);
    let frame = border_style && right_inset > 0 && menu_width == MENU_WIDTH;
    let row_padding: u16 = if frame || menu_width < MENU_WIDTH { 0 } else { 1 };
    let row = |label: &str, id: &str| {
        Node::column(vec![
            Node::text([Span::new(label)]).fg(text_color()).wrap(Wrap::None).unselectable(),
        ])
        .with_id(id)
        .padding_sides(Edges {
            left: row_padding as i16,
            right: row_padding as i16,
            top: 0,
            bottom: 0,
        })
        .interact(Interact { pointer: true, hover: Some(highlight.clone()), ..Interact::default() })
        .layout(Layout::default().height(Width::Cells(1)).shrink(false).min_width(0))
    };
    let mut node = Node::column(vec![
        row("Open", MENU_OPEN_ID),
        row("Copy Session ID", MENU_COPY_ID),
    ])
    .with_id(MENU_ID)
    .bg(background)
    .layout(
        Layout::default()
            .width(Width::Cells(menu_width))
            .max_width(Width::Cells(menu_width))
            .min_width(0),
    );
    if frame {
        node = node.border(Border::new().color(border_color()));
    }
    node
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_keys_map_to_semantic_tokens() {
        assert_eq!(palette_color(PaletteKey::Primary), Color::from("text.base"));
        assert_eq!(palette_color(PaletteKey::Muted), Color::from("text.muted"));
        assert_eq!(palette_color(PaletteKey::Success), Color::from("text.feedback.success.base"));
        assert_eq!(palette_color(PaletteKey::Warning), Color::from("text.feedback.warning.base"));
        assert_eq!(palette_color(PaletteKey::Error), Color::from("text.feedback.error.base"));
        assert_eq!(palette_color(PaletteKey::Border), Color::from("border.base"));
    }

    #[test]
    fn hex_ink_parses_to_rgba() {
        assert_eq!(
            ink_color(&Ink::hex("#4d6bfe")),
            Color::from(Rgba::new(0x4d, 0x6b, 0xfe, 0xff))
        );
        assert_eq!(ink_color(&Ink::hex("not-a-color")), text_color());
    }
}
