//! Session statistics poster.

use std::collections::{BTreeMap, HashMap, VecDeque};

use opencode_api::client::Client;
use opencode_api::generated::{
    ExperimentalSessionStatsInput, ExperimentalSessionStatsInputTools, ModelRef, SessionStatsInfo,
    TokenUsageInfo,
};
use opencode_plugin::abi::interact::{Event, Handled};
use opencode_plugin::abi::v2::{Node, Place, Surface};
use opencode_plugin::abi::{self, Align, Command, Justify, Layout, Read, RequestId, Rgba, Scope, Span, Width, Wrap};
use opencode_tui_ui::activity_calendar::{activity_calendar, time_zone};
use opencode_tui_ui::theme::tint;
use opencode_util::time::{self, Date, Zone};
use opentui::style::Color;

use super::fetch::{data, fetch_of};

use crate::prelude::*;

const ID: &str = "opencode.stats";
const ROUTE: &str = "stats";

pub fn plugin() -> abi::Plugin {
    abi::Plugin { id: ID, setup }
}

#[derive(Default)]
struct State {
    previous: RefCell<abi::Route>,
    /// The mounts of the route: a remount mounts the next before the last goes.
    mounts: Cell<usize>,
    /// The request whose reply the route waits for.
    request: Cell<Option<RequestId>>,
    stats: RefCell<Option<Result<SessionStatsInfo, String>>>,
    fallback: RefCell<Option<Fallback>>,
}

/// Client-side aggregation used when the connected server's `/session/stats` endpoint fails
/// (older TypeScript servers can return 500). All requests are async through the plugin host.
struct Fallback {
    from: f64,
    to: f64,
    list_request: Option<RequestId>,
    queue: VecDeque<(String, bool)>,
    pending: HashMap<RequestId, (String, bool)>,
    remaining: usize,
    prompts: i64,
    steps: i64,
    tokens: TokenUsageInfo,
    cost: f64,
    sessions: HashMap<String, ()>,
    subagents: HashMap<String, ()>,
    activity: BTreeMap<i64, i64>,
    models: HashMap<String, (ModelRef, i64, TokenUsageInfo, f64)>,
}

fn setup(setup: &mut abi::Setup) -> Result<(), String> {
    let state = Rc::new(State::default());
    let shown = state.clone();
    let page = Surface::new(ROUTE, Place::Route(ROUTE.to_owned()), move |cx| {
        let changed = &cx.input.changed;
        if !cx.input.full && !(changed.all || changed.size || changed.woken) {
            return Node::Keep { key: PAGE.to_owned() };
        }
        let node = match &*shown.stats.borrow() {
            None => Node::text([Span::new("Gathering your stats…")]).fg("text.muted"),
            Some(Ok(stats)) => poster(cx.read, stats),
            Some(Err(_)) => Node::text([Span::new("Could not load stats. Reopen /stats to try again.")])
                .fg("text.feedback.error.base"),
        };
        // Use the terminal height during resize; the view notification precedes layout of the new route size.
        page(node, cx.read.info().size.1)
    });
    // Fetch on each mount and discard replies after unmount.
    let mounted = state.clone();
    // The calendar and the logo compute their colors from the theme's, so a theme change calls the view (the 1.x route
    // rendered again on one).
    let page = page.palette().mounts().on(move |host, event| {
        let Event::Mount { mounted: mount, .. } = event else { return Handled::Pass };
        if *mount {
            mounted.mounts.set(mounted.mounts.get() + 1);
            *mounted.stats.borrow_mut() = None;
            *mounted.fallback.borrow_mut() = None;
            match host.try_fetch(request()) {
                Ok(id) => mounted.request.set(Some(id)),
                Err(error) => *mounted.stats.borrow_mut() = Some(data(Err(error))),
            }
            return Handled::Pass;
        }
        mounted.mounts.set(mounted.mounts.get().saturating_sub(1));
        if mounted.mounts.get() == 0 {
            mounted.request.set(None);
            *mounted.fallback.borrow_mut() = None;
        }
        Handled::Pass
    });
    setup.surface(page);
    let (open, id) = (state.clone(), setup.id().to_owned());
    let command = Command::new("stats.open").title("Usage statistics").group("System").slash("stats").palette();
    setup.command(command, move |host, _| {
        let current = host.route();
        if matches!(&current, abi::Route::Plugin { id: open_id, name } if *open_id == id && name == ROUTE) {
            return;
        }
        *open.previous.borrow_mut() = current;
        host.navigate(abi::Route::Plugin { id: id.clone(), name: ROUTE.to_owned() });
    });
    let back = state.clone();
    let command = Command::new("stats.back").title("back").keybind("escape").scope(Scope::Route(ROUTE.to_owned()));
    setup.command(command, move |host, _| host.navigate(back.previous.borrow().clone()));
    setup.on_reply(move |host, id, reply| {
        if state.request.get() == Some(id) {
            state.request.set(None);
            match data::<SessionStatsInfo>(reply) {
                Ok(stats) => *state.stats.borrow_mut() = Some(Ok(stats)),
                Err(_) => start_fallback(host, &state),
            }
            return;
        }
        handle_fallback(host, &state, id, reply);
    });
    Ok(())
}

fn range() -> (f64, f64) {
    let now = time::now_ms();
    let year = Zone::Local.at(now).unwrap_or_default().date.year;
    let from = Zone::Local.instant(Date { year, month: 1, day: 1 }, 0);
    (from as f64, now as f64)
}

/// This year's stats in the local time zone, without tool details.
fn request() -> abi::Fetch {
    let (from, _) = range();
    let input = ExperimentalSessionStatsInput {
        from: Some(from),
        timezone: Some(time_zone()),
        tools: Some(ExperimentalSessionStatsInputTools::None),
        ..ExperimentalSessionStatsInput::default()
    };
    fetch_of(Client::experimental_session_stats_call(&input).expect("the stats input encodes"))
}

fn start_fallback(host: &dyn abi::Host, state: &Rc<State>) {
    let (from, to) = range();
    let fetch = abi::Fetch::new("GET", "/api/session").query(vec![(
        "limit".to_owned(),
        "1000".to_owned(),
    )]);
    match host.try_fetch(fetch) {
        Ok(id) => {
            *state.fallback.borrow_mut() = Some(Fallback {
                from,
                to,
                list_request: Some(id),
                queue: VecDeque::new(),
                pending: HashMap::new(),
                remaining: 0,
                prompts: 0,
                steps: 0,
                tokens: TokenUsageInfo::default(),
                cost: 0.0,
                sessions: HashMap::new(),
                subagents: HashMap::new(),
                activity: BTreeMap::new(),
                models: HashMap::new(),
            });
        }
        Err(error) => *state.stats.borrow_mut() = Some(Err(error)),
    }
}

fn handle_fallback(
    host: &dyn abi::Host,
    state: &Rc<State>,
    id: RequestId,
    reply: Result<Value, String>,
) {
    let Some(mut fallback) = state.fallback.borrow_mut().take() else { return };
    if fallback.list_request == Some(id) {
        fallback.list_request = None;
        let Ok(value) = reply else {
            *state.stats.borrow_mut() = Some(Err("Could not load stats".into()));
            return;
        };
        let sessions = value
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for session in sessions {
            let Some(session_id) = session.get("id").and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            let child = session.get("parentID").and_then(Value::as_str).is_some();
            fallback.queue.push_back((session_id, child));
        }
        fallback.remaining = fallback.queue.len();
        pump_fallback(host, &mut fallback);
        if fallback.remaining == 0 {
            finish_fallback(state, fallback);
        } else {
            *state.fallback.borrow_mut() = Some(fallback);
        }
        return;
    }
    let Some((session_id, child)) = fallback.pending.remove(&id) else {
        *state.fallback.borrow_mut() = Some(fallback);
        return;
    };
    if let Ok(value) = reply {
        if let Some(messages) = value.get("data").and_then(Value::as_array) {
            aggregate_messages(&mut fallback, &session_id, child, messages);
        }
    }
    fallback.remaining = fallback.remaining.saturating_sub(1);
    pump_fallback(host, &mut fallback);
    if fallback.remaining == 0 {
        finish_fallback(state, fallback);
    } else {
        *state.fallback.borrow_mut() = Some(fallback);
    }
}

fn pump_fallback(host: &dyn abi::Host, fallback: &mut Fallback) {
    const CONCURRENCY: usize = 6;
    while fallback.pending.len() < CONCURRENCY {
        let Some((session_id, child)) = fallback.queue.pop_front() else {
            break;
        };
        let fetch = abi::Fetch::new("GET", format!("/api/session/{session_id}/message")).query(vec![
            ("limit".to_owned(), "1000".to_owned()),
            ("order".to_owned(), "asc".to_owned()),
        ]);
        match host.try_fetch(fetch) {
            Ok(id) => {
                fallback.pending.insert(id, (session_id, child));
            }
            Err(_) => {
                fallback.remaining = fallback.remaining.saturating_sub(1);
            }
        }
    }
}

fn aggregate_messages(
    fallback: &mut Fallback,
    session_id: &str,
    child: bool,
    messages: &[Value],
) {
    for message in messages {
        let kind = message.get("type").and_then(Value::as_str).unwrap_or("");
        let Some(created) = message.pointer("/time/created").and_then(Value::as_f64) else {
            continue;
        };
        if created < fallback.from || created >= fallback.to {
            continue;
        }
        match kind {
            "user" => {
                if !child {
                    fallback.prompts += 1;
                }
            }
            "assistant" => {
                fallback.steps += 1;
                if child {
                    fallback.subagents.insert(session_id.to_owned(), ());
                } else {
                    fallback.sessions.insert(session_id.to_owned(), ());
                }
                let day = time::UTC
                    .at(created as i64)
                    .map(|date| date.date.days())
                    .unwrap_or(0);
                *fallback.activity.entry(day).or_insert(0) += 1;
                let tokens = message
                    .get("tokens")
                    .cloned()
                    .and_then(|value| serde_json::from_value::<TokenUsageInfo>(value).ok())
                    .unwrap_or_default();
                let cost = message.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
                add_tokens(&mut fallback.tokens, &tokens);
                fallback.cost += cost;
                if let Some(model) = message
                    .get("model")
                    .cloned()
                    .and_then(|value| serde_json::from_value::<ModelRef>(value).ok())
                {
                    let key = format!(
                        "{}/{}{}",
                        model.provider_id.0,
                        model.id,
                        model
                            .variant
                            .as_deref()
                            .map(|variant| format!("#{variant}"))
                            .unwrap_or_default()
                    );
                    let entry = fallback.models.entry(key).or_insert_with(|| {
                        (model.clone(), 0, TokenUsageInfo::default(), 0.0)
                    });
                    entry.1 += 1;
                    add_tokens(&mut entry.2, &tokens);
                    entry.3 += cost;
                }
            }
            _ => {}
        }
    }
}

fn add_tokens(total: &mut TokenUsageInfo, add: &TokenUsageInfo) {
    total.input += add.input;
    total.output += add.output;
    total.reasoning += add.reasoning;
    total.cache.read += add.cache.read;
    total.cache.write += add.cache.write;
}

fn finish_fallback(state: &Rc<State>, fallback: Fallback) {
    let active_days = fallback.activity.len() as i64;
    let streak = longest_streak(fallback.activity.keys().copied());
    let activity: Vec<Value> = fallback
        .activity
        .iter()
        .map(|(day, steps)| json!({ "date": Date::from_days(*day).to_string(), "steps": steps }))
        .collect();
    let models: Vec<Value> = fallback
        .models
        .values()
        .map(|(model, steps, tokens, cost)| {
            json!({
                "model": model,
                "steps": steps,
                "tokens": tokens,
                "cost": cost,
            })
        })
        .collect();
    let value = json!({
        "range": { "from": fallback.from, "to": fallback.to },
        "sessions": fallback.sessions.len() as i64,
        "subagents": fallback.subagents.len() as i64,
        "prompts": fallback.prompts,
        "steps": fallback.steps,
        "tokens": fallback.tokens,
        "cost": fallback.cost,
        "tools": { "mode": "none" },
        "activeDays": active_days,
        "streak": streak,
        "activity": activity,
        "models": models,
    });
    let result = serde_json::from_value::<SessionStatsInfo>(value).map_err(|error| error.to_string());
    *state.stats.borrow_mut() = Some(result);
}

fn longest_streak(days: impl IntoIterator<Item = i64>) -> i64 {
    let mut best = 0;
    let mut current = 0;
    let mut previous = None;
    for day in days {
        current = if previous.is_some_and(|previous| day == previous + 1) {
            current + 1
        } else {
            1
        };
        best = best.max(current);
        previous = Some(day);
    }
    best
}

const DIGITS: [(char, [&str; 5]); 15] = [
    ('0', ["111", "101", "101", "101", "111"]),
    ('1', ["010", "110", "010", "010", "111"]),
    ('2', ["111", "001", "111", "100", "111"]),
    ('3', ["111", "001", "111", "001", "111"]),
    ('4', ["101", "101", "111", "001", "001"]),
    ('5', ["111", "100", "111", "001", "111"]),
    ('6', ["111", "100", "111", "101", "111"]),
    ('7', ["111", "001", "010", "010", "010"]),
    ('8', ["111", "101", "111", "101", "111"]),
    ('9', ["111", "101", "111", "001", "111"]),
    ('.', ["0", "0", "0", "0", "1"]),
    ('K', ["101", "110", "100", "110", "101"]),
    ('M', ["10001", "11011", "10101", "10001", "10001"]),
    ('B', ["110", "101", "110", "101", "110"]),
    ('T', ["111", "010", "010", "010", "010"]),
];

/// Stable key for the page's scroll offset.
const PAGE: &str = "page";

fn page(content: Node, height: u16) -> Node {
    let room = Layout { min_height: Some(Width::Cells(height)), ..Layout::default() };
    let centered = Node::column(vec![content]).align(Align::Center).justify(Justify::Center).padding(0, 1).layout(room);
    Node::scroll(vec![centered]).layout(Layout::default().grow()).with_id(PAGE)
}

fn text(text: impl Into<String>, fg: &'static str) -> Node {
    Node::text([Span::new(text)]).fg(fg)
}

fn bold(text: impl Into<String>, fg: &'static str) -> Node {
    Node::text([Span::new(text).bold()]).fg(fg)
}

fn full() -> Layout {
    Layout { width: Some(Width::Percent(100.0)), ..Layout::default() }
}

fn poster(read: &dyn Read, stats: &SessionStatsInfo) -> Node {
    let (columns, rows) = read.info().size;
    let width = (i64::from(columns) - 8).clamp(12, 110) as u16;
    let compact = rows < 38;
    let tokens = stats.tokens.input
        + stats.tokens.output
        + stats.tokens.reasoning
        + stats.tokens.cache.read
        + stats.tokens.cache.write;
    let total = number(tokens);
    let mut children = Vec::new();
    let title =
        vec![bold("opencode / stats", "text.base"), text(dates(stats.range.from, stats.range.to), "text.muted")];
    let title = if width < 44 { Node::column(title) } else { Node::row(title) };
    children.push(title.justify(Justify::SpaceBetween).layout(full()));
    if !compact {
        children.push(logo(read, columns, rows));
    }
    let letters: Option<Vec<&[&str; 5]>> =
        total.chars().map(|char| DIGITS.iter().find(|(key, _)| *key == char).map(|(_, rows)| rows)).collect();
    let large = letters.as_ref().filter(|letters| {
        letters.iter().map(|letter| letter[0].len() as i64 * 2 + 2).sum::<i64>() - 2 <= i64::from(width)
    });
    let number = match large {
        Some(letters) => Node::column(
            (0..5)
                .map(|row| {
                    let line: Vec<String> =
                        letters.iter().map(|letter| letter[row].replace('1', "██").replace('0', "  ")).collect();
                    text(line.join("  "), "text.base").unselectable()
                })
                .collect(),
        ),
        None => bold(total, "text.base"),
    };
    children.push(Node::column(vec![number, text("TOKENS", "text.muted")]).align(Align::Center).gap(1));
    children.push(calendar(read, stats, width));
    let metrics = [("best streak", stats.streak), ("active days", stats.active_days), ("sessions", stats.sessions)]
        .into_iter()
        .map(|(label, value)| {
            let suffix = if label == "best streak" { " days" } else { "" };
            let value = bold(format!("{}{suffix}", self::number(value as f64)), "text.base");
            Node::column(vec![value, text(label, "text.muted")]).align(Align::Center)
        })
        .collect();
    children.push(Node::row(metrics).justify(Justify::SpaceAround).layout(full()));
    children.push(Node::row(vec![text("opencode.ai", "text.base")]).justify(Justify::End).layout(full()));
    Node::column(children)
        .align(Align::Center)
        .gap(if compact { 1 } else { 2 })
        .layout(Layout { width: Some(Width::Cells(width)), ..Layout::default() }.shrink(false))
}

fn calendar(read: &dyn Read, stats: &SessionStatsInfo, width: u16) -> Node {
    let calendar = activity_calendar(
        Zone::Local,
        &stats.activity,
        stats.range.from as i64,
        stats.range.to as i64,
        f64::from(width.saturating_sub(4) / 2),
    );
    let (base, accent) = (color(read, "background.base"), color(read, "categorical.0.200"));
    let shades: Vec<abi::Color> = std::iter::once("text.muted".into())
        .chain([0.3, 0.5, 0.75, 1.0].into_iter().map(|alpha| rgba(tint(base, accent, alpha)).into()))
        .collect();
    let months: String = calendar
        .months
        .iter()
        .map(|month| {
            let label = if month.label.len() <= month.span * 2 { month.label } else { "" };
            format!("{label:<width$}", width = month.span * 2)
        })
        .collect();
    let mut rows = vec![text(format!("    {months}"), "text.muted")];
    for (index, day) in ["M", "T", "W", "T", "F", "S", "S"].into_iter().enumerate() {
        let mut spans = vec![Span::new(format!("{day}   ")).fg("text.muted")];
        for week in &calendar.weeks {
            let level = week[index].level;
            let cell = match level {
                -1 => "  ",
                0 => "\u{b7} ",
                _ => "\u{25a0} ",
            };
            spans.push(Span::new(cell).fg(shades[level.max(0) as usize].clone()));
        }
        rows.push(Node::row(vec![Node::text(spans).wrap(Wrap::None).unselectable()]));
    }
    if calendar.clipped {
        rows.push(text(format!("Your last {} weeks", calendar.weeks.len()), "text.muted"));
    }
    Node::column(rows).align(Align::Center)
}

fn logo(read: &dyn Read, width: u16, height: u16) -> Node {
    use crate::routes::home::{GO_RIGHT, LOGO_LEFT, LOGO_RIGHT};
    let (base, muted, background) =
        (color(read, "text.base"), color(read, "text.muted"), color(read, "background.base"));
    let line = |left: Option<&str>, right: Option<&str>| {
        let mut row = Vec::new();
        if let Some(left) = left {
            row.push(Node::text(spans(left, muted, background, false)).unselectable());
        }
        if let Some(right) = right {
            row.push(Node::text(spans(right, base, background, true)).unselectable());
        }
        Node::row(row).gap(1)
    };
    let rows: Vec<Node> = if height < 12 {
        Vec::new()
    } else if width < 22 {
        GO_RIGHT[1..].iter().map(|right| line(None, Some(right))).collect()
    } else if width < 44 {
        LOGO_LEFT[1..]
            .iter()
            .map(|left| line(Some(left), None))
            .chain(LOGO_RIGHT.iter().map(|right| line(None, Some(right))))
            .collect()
    } else {
        LOGO_LEFT.iter().zip(LOGO_RIGHT).map(|(left, right)| line(Some(left), Some(right))).collect()
    };
    Node::column(rows).layout(Layout::default().shrink(false))
}

/// `renderLine`: one span per cell, so each shadow cell gets its own colors.
fn spans(line: &str, fg: Color, background: Color, bold: bool) -> Vec<Span> {
    let shadow = rgba(tint(background, fg, 0.25));
    let fg = rgba(fg);
    line.chars()
        .map(|char| {
            let (text, fg, bg) = match char {
                '_' => (' ', fg, Some(shadow)),
                '^' => ('▀', fg, Some(shadow)),
                '~' => ('▀', shadow, None),
                ',' => ('▄', shadow, None),
                char => (char, fg, None),
            };
            Span { bold, bg: bg.map(Into::into), ..Span::new(text).fg(fg) }
        })
        .collect()
}

fn color(read: &dyn Read, token: &str) -> Color {
    read.color(token).map_or(Color::rgba(255, 255, 255, 255), |rgba| Color::rgba(rgba.r, rgba.g, rgba.b, rgba.a))
}

fn rgba(color: Color) -> Rgba {
    Rgba::new(color.r, color.g, color.b, color.a)
}

pub fn number(value: f64) -> String {
    const UNITS: [(f64, &str); 5] = [(1.0, ""), (1e3, "K"), (1e6, "M"), (1e9, "B"), (1e12, "T")];
    let round = |value: f64| (value * 10.0).round() / 10.0;
    let mut index = UNITS.iter().rposition(|(scale, _)| value.abs() >= *scale).unwrap_or(0);
    if round(value / UNITS[index].0).abs() >= 1000.0 && index + 1 < UNITS.len() {
        index += 1;
    }
    let text = format!("{:.1}", round(value / UNITS[index].0));
    format!("{}{}", text.strip_suffix(".0").unwrap_or(&text), UNITS[index].1)
}

fn dates(from: f64, to: f64) -> String {
    let date = |time: f64| Zone::Local.at(time as i64).map_or(Date::default(), |date| date.date);
    let (start, end) = (date(from), date(from.max(to - 1.0)));
    let month = |date: Date| time::MONTHS[date.month as usize - 1];
    if start.year != end.year {
        return format!("{} {} – {} {}", month(start), start.year, month(end), end.year);
    }
    if start.month != end.month {
        return format!("{} – {} {}", month(start), month(end), end.year);
    }
    format!("{} {}", month(end), end.year)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_like_intl_compact() {
        let cases = [
            (0.0, "0"),
            (5.0, "5"),
            (999.0, "999"),
            (1000.0, "1K"),
            (1234.0, "1.2K"),
            (12345.0, "12.3K"),
            (99999.0, "100K"),
            (999_949.0, "999.9K"),
            (999_950.0, "1M"),
            (1_234_567.0, "1.2M"),
            (1e9, "1B"),
            (2.5e12, "2.5T"),
        ];
        for (value, want) in cases {
            assert_eq!(number(value), want, "{value}");
        }
    }
}
