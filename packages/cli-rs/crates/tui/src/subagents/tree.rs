//! The `Subagents` tab's rows: the family as one indented tree, folded and filtered, from metadata alone.

use std::collections::HashSet;

use opencode_api::generated::SessionInfo;
use opencode_store::State;

use super::{ChildId, Family, Glyph, Names};
use crate::prelude::*;

/// A popup row's identity, which the selection, folds and arming follow across rebuilds.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    Session(SessionID),
    Shell(String),
    Job(String),
    /// A terminal, or the `+ New terminal` row.
    Terminal(Option<String>),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Tone {
    #[default]
    Muted,
    Warning,
    Error,
}

/// One popup row, whatever the tab.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Row {
    pub key: Option<Key>,
    pub depth: usize,
    /// Whether this row is the last child at its level; selects `└─` instead of `├─`.
    pub last: bool,
    /// For each ancestor level from the root, whether that ancestor was itself the last child. A non-last ancestor
    /// keeps its vertical connector (`│ `) in the indent; a last one leaves two spaces.
    pub ancestors_last: Vec<bool>,
    /// `Some(open)` when the row has children to fold. The indent shows them; folded, the badge counts them.
    pub fold: Option<bool>,
    pub glyph: Option<Glyph>,
    /// A job's kind (`Script`, `Image`, `Video`), shown padded on the left while the Jobs tab mixes kinds.
    pub kind: Option<&'static str>,
    pub title: String,
    /// The agent's display name (`General`, `Explore`), shown muted after a session row's title.
    pub agent: Option<String>,
    /// Inline detail right after the title (an image job's model), muted and truncated with it.
    pub detail: Option<String>,
    /// Live progress text (percent, message, or phase), shown muted before the elapsed clock.
    pub progress: Option<String>,
    /// The model and variant, shown muted on the right where the row is wide.
    pub model: Option<String>,
    /// A live clock's start, in milliseconds; the badge counts from it.
    pub clock: Option<f64>,
    /// Shown while a filter flattens the tree.
    pub parent: Option<String>,
    /// Formatted session spend (`$0.45`), shown before the badge when positive (muted, or focused foreground).
    pub cost: Option<String>,
    pub badge: String,
    pub tone: Tone,
    /// The viewed session or the shown terminal: the subtle `▪` the model picker gives its current item.
    pub current: bool,
    /// Sessions working below it, which the stop takes along.
    pub below: usize,
    /// It works itself, whatever its glyph says: an ask shows over the work it interrupts.
    pub working: bool,
    /// Paused by the user: stopped from the tree and kept visible so it can be resumed with a message.
    pub paused: bool,
}

impl Row {
    pub fn stoppable(&self) -> bool {
        self.working || self.below > 0
    }

    /// The exact branch prefix drawn before the row (`├─ `, `└─ `, `│ ├─ `, `  └─ `, …): `2 * (depth - 1)` cells of
    /// ancestor guides plus a 3-cell connector, so `2 * depth + 1` cells at depth ≥ 1.
    pub fn branch(&self) -> String {
        if self.depth == 0 {
            return String::new();
        }
        let mut out = String::with_capacity(self.depth * 3);
        for &ancestor_last in self.ancestors_last.iter().take(self.depth.saturating_sub(1)) {
            out.push_str(if ancestor_last { "  " } else { "│ " });
        }
        out.push_str(if self.last { "└─ " } else { "├─ " });
        out
    }
}

/// What the tree lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Show {
    /// What works or asks, and the way to the viewed session.
    #[default]
    Active,
    /// Failed sessions and the way to them, newest first.
    Failed,
    All,
}

/// How the tree is drawn: what is folded, what shows, the filter, and the catalog's model names.
pub(super) struct Tree<'a> {
    pub folded: &'a HashSet<Key>,
    pub show: Show,
    pub filter: Option<&'a str>,
    pub names: &'a Names,
}

pub(super) struct Built {
    pub rows: Vec<Row>,
    /// The family's failed sessions, whatever shows.
    pub failed: usize,
    /// Sessions working in the family, for the children worth listing once.
    pub working: Vec<SessionID>,
}

/// What one session contributes to its row and its ancestors' rows.
#[derive(Clone, Copy)]
struct Facts {
    glyph: Glyph,
    working: bool,
    /// Itself or any session below works or asks.
    active: bool,
    /// The strongest ask in its subtree, itself included: a permission over a question.
    attention: Option<Glyph>,
    /// Itself or any session below failed.
    failed: bool,
    /// Paused by the user (kept visible in Active view).
    paused: bool,
    /// Sessions working below it, at any depth (`N agents`).
    below: usize,
    /// When it or anything below last settled or changed, for the newest-first failed view.
    recent: f64,
}

/// The order rows take at a level: asks first, then what works, oldest first, then what settled, newest first.
fn order(created: f64, active: bool, asking: bool, recent: f64) -> (bool, bool, i64) {
    (!asking, !active, if active { created as i64 } else { -(recent as i64) })
}

fn strongest(one: Option<Glyph>, other: Option<Glyph>) -> Option<Glyph> {
    match (one, other) {
        (Some(Glyph::Permission), _) | (_, None) => one,
        (_, Some(found)) => Some(found),
    }
}

/// How many sessions below the family's root work or ask. With none, the popup opens on every row, newest first,
/// rather than on an empty active view. Counts job-placed (not yet loaded) subagents too.
pub(super) fn active(state: &State, session: &SessionID) -> usize {
    let family = Family::read(state, session);
    active_with(state, &family, family.root)
}

pub(super) fn active_with(state: &State, family: &Family<'_>, root: &str) -> usize {
    let asking = |id: &str| !state.permissions(id).is_empty() || !state.forms(id, None).is_empty();
    family.subtree(root).into_iter().filter(|id| family.working(state, id) || asking(id)).count()
}

/// Builds the tree from a [`Family`] the caller already read, so one rebuild reads the family and its jobs once.
pub(super) fn build_with(state: &State, session: &SessionID, tree: &Tree<'_>, family: &Family<'_>) -> Built {
    let mut facts: HashMap<&str, Facts> = HashMap::new();
    fill(state, family, family.root, &mut facts, &mut HashSet::new());
    let members = family.subtree(family.root);
    let failed = members.iter().filter(|id| facts.get(**id).is_some_and(|facts| facts.glyph == Glyph::Failed)).count();
    let working = members
        .iter()
        .filter(|id| facts.get(**id).is_some_and(|facts| facts.working))
        .map(|id| SessionID((*id).to_owned()))
        .collect();
    let mut rows = Vec::new();
    if let Some(query) = tree.filter.map(str::trim).filter(|query| !query.is_empty()) {
        let query = query.to_lowercase();
        let mut found: Vec<(&str, Option<&SessionInfo>, &Facts)> = members
            .iter()
            .filter_map(|id| {
                let facts = facts.get(*id)?;
                Some((*id, state.session(*id), facts))
            })
            .collect();
        found.sort_by_cached_key(|(id, _, facts)| {
            let created = created_at(state, family, id);
            order(created, facts.active, facts.attention.is_some(), facts.recent)
        });
        for (id, info, facts) in found {
            let matched = match query.as_str() {
                "!" => facts.glyph.attention(),
                "✕" | "x" | "failed" => facts.glyph == Glyph::Failed,
                _ => match info {
                    Some(info) => format!("{} {}", super::agent(info), super::title(info)).to_lowercase().contains(&query),
                    None => {
                        let fallback = family.job_for(id);
                        let agent = fallback.map(|job| opencode_tui_ui::tool_info::titlecase(&job.agent)).unwrap_or_default();
                        let title = fallback.map(ghost_title).unwrap_or_else(|| id.to_owned());
                        format!("{agent} {title}").to_lowercase().contains(&query)
                    }
                },
            };
            if !matched {
                continue;
            }
            let parent = info
                .and_then(|info| info.parent_id.as_ref())
                .and_then(|parent| state.session(parent))
                .filter(|parent| parent.parent_id.is_some())
                .map(super::title)
                .or_else(|| {
                    family
                        .job_for(id)
                        .and_then(|job| state.session(&job.session_id))
                        .filter(|parent| parent.parent_id.is_some())
                        .map(super::title)
                });
            let current = id == session.as_str();
            let mut row = match info {
                Some(info) => session_row(info, facts, state.cost(id), 0, None, current, tree.names),
                None => ghost_row(family, id, facts, 0, None, current),
            };
            row.parent = parent;
            rows.push(row);
        }
        return Built { rows, failed, working };
    }
    let viewing: HashSet<&str> = std::iter::once(session.as_str())
        .chain(super::ancestors(state, session).into_iter().map(|info| info.id.as_str()))
        .collect();
    let cx = Level { state, family, facts: &facts, session, viewing: &viewing, tree };
    level(&cx, family.root, 0, &mut Vec::new(), &mut rows, &mut HashSet::new());
    Built { rows, failed, working }
}

fn created_at(state: &State, family: &Family<'_>, id: &str) -> f64 {
    state
        .session(id)
        .map(|info| info.time.created)
        .or_else(|| family.job_for(id).map(|job| job.time.started))
        .unwrap_or(0.0)
}

fn ghost_title(job: &opencode_api::generated::JobSubagent) -> String {
    let description = job.description.trim();
    if !description.is_empty() {
        return description.to_owned();
    }
    job.title.clone().filter(|title| !title.trim().is_empty()).unwrap_or_else(|| job.id.clone())
}

/// Post-order facts for `id` and everything below it (including job-placed children); a `parentID` cycle ends the
/// walk.
fn fill<'a>(
    state: &State,
    family: &Family<'a>,
    id: &'a str,
    facts: &mut HashMap<&'a str, Facts>,
    seen: &mut HashSet<&'a str>,
) -> Option<Facts> {
    if !seen.insert(id) {
        return facts.get(id).copied();
    }
    let info = state.session(id);
    let paused = info.is_some_and(super::paused);
    let own = family.glyph_for(state, info, id);
    let mut out = Facts {
        glyph: own,
        working: own == Glyph::Working || family.working(state, id),
        active: false,
        attention: own.attention().then_some(own),
        failed: own == Glyph::Failed,
        paused,
        below: 0,
        recent: info.map_or_else(
            || family.job_for(id).map(|job| job.time.completed.unwrap_or(job.time.started)).unwrap_or(0.0),
            |info| info.time.idle.unwrap_or(info.time.updated),
        ),
    };
    for child in family.all_children(state, id) {
        let child_id: &'a str = match child {
            ChildId::Loaded(id, _) | ChildId::Unloaded(id, _) => id,
        };
        let Some(child) = fill(state, family, child_id, facts, seen) else { continue };
        out.below += child.below + usize::from(child.working);
        out.attention = strongest(out.attention, child.attention);
        out.failed |= child.failed;
        out.paused |= child.paused;
        out.active |= child.active;
        out.recent = out.recent.max(child.recent);
    }
    out.active |= out.working || out.paused || out.attention.is_some();
    facts.insert(id, out);
    Some(out)
}

fn session_row(
    info: &SessionInfo,
    facts: &Facts,
    cost: f64,
    depth: usize,
    fold: Option<bool>,
    current: bool,
    names: &Names,
) -> Row {
    // An ancestor's glyph shows the strongest ask in its subtree; its badge, its own state and clock.
    let paused = super::paused(info);
    let shown = facts.attention.unwrap_or(if paused { Glyph::Interrupted } else { facts.glyph });
    let (badge, tone, clock) = if paused {
        ("paused".to_owned(), Tone::Warning, None)
    } else {
        match facts.glyph {
            Glyph::Permission => ("needs permission".to_owned(), Tone::Warning, None),
            Glyph::Question => ("has a question".to_owned(), Tone::Warning, None),
            Glyph::Failed => ("failed".to_owned(), Tone::Error, None),
            Glyph::Working => (String::new(), Tone::Muted, Some(super::started(info))),
            Glyph::Idle => ("idle".to_owned(), Tone::Muted, None),
            Glyph::Interrupted => ("stopped".to_owned(), Tone::Muted, None),
            Glyph::Done => (super::clock(super::worked(info) as f64), Tone::Muted, None),
        }
    };
    Row {
        key: Some(Key::Session(info.id.clone())),
        depth,
        last: false,
        ancestors_last: Vec::new(),
        fold,
        glyph: Some(shown),
        kind: None,
        title: super::title(info),
        agent: Some(super::agent(info)),
        detail: None,
        progress: None,
        // The model's display name, and its variant as the prompt shows it, apart: `GPT 6 Astra · medium`.
        model: info.model.as_ref().map(|model| {
            let key = (model.provider_id.to_string(), model.id.clone());
            let name = names.get(&key).cloned().unwrap_or_else(|| model.id.clone());
            match super::variant(model) {
                Some(variant) => format!("{name} · {variant}"),
                None => name,
            }
        }),
        clock,
        parent: None,
        cost: (cost.is_finite() && cost > 0.0).then(|| crate::plugins::sidebar_context::money(cost)),
        badge,
        tone,
        current,
        below: facts.below,
        working: facts.working,
        paused,
    }
}

fn ghost_row(
    family: &Family<'_>,
    id: &str,
    facts: &Facts,
    depth: usize,
    fold: Option<bool>,
    current: bool,
) -> Row {
    let job = family.job_for(id);
    let title = job.map(ghost_title).unwrap_or_else(|| id.to_owned());
    let agent = job.map(|job| opencode_tui_ui::tool_info::titlecase(&job.agent));
    let clock = job.map(|job| job.time.started).or_else(|| facts.working.then_some(0.0));
    Row {
        key: Some(Key::Session(SessionID(id.to_owned()))),
        depth,
        last: false,
        ancestors_last: Vec::new(),
        fold,
        glyph: Some(facts.attention.unwrap_or(facts.glyph)),
        kind: None,
        title,
        agent,
        detail: None,
        progress: None,
        model: None,
        clock,
        parent: None,
        cost: None,
        badge: String::new(),
        tone: Tone::Muted,
        current,
        below: facts.below,
        working: facts.working,
        paused: false,
    }
}

struct Level<'a, 'b> {
    state: &'b State,
    family: &'b Family<'a>,
    facts: &'b HashMap<&'a str, Facts>,
    session: &'b SessionID,
    viewing: &'b HashSet<&'b str>,
    tree: &'b Tree<'b>,
}

impl<'a> Level<'a, '_> {
    fn fact(&self, id: &str) -> Option<Facts> {
        self.facts.get(id).copied()
    }

    /// Active: what works or asks. Failed: what failed, and the way to it. All: everything. Every view keeps the way
    /// to the viewed session.
    fn shown(&self, id: &str) -> bool {
        let Some(facts) = self.fact(id) else { return false };
        self.viewing.contains(id)
            || match self.tree.show {
                Show::Active => facts.active,
                Show::Failed => facts.failed,
                Show::All => true,
            }
    }

    fn unfolds(&self, id: &str) -> bool {
        self.family.all_children(self.state, id).into_iter().any(|child| self.shown(child.id()))
    }

    /// Total shown descendants hidden beneath `id`, guarding against `parentID` cycles.
    fn hidden_descendants(&self, id: &'a str) -> usize {
        let mut visited: HashSet<&'a str> = HashSet::from([id]);
        let mut stack: Vec<&'a str> = vec![id];
        let mut count = 0;
        while let Some(current) = stack.pop() {
            for child in self.family.all_children(self.state, current) {
                let child_id: &'a str = match child {
                    ChildId::Loaded(id, _) | ChildId::Unloaded(id, _) => id,
                };
                if visited.insert(child_id) && self.shown(child_id) {
                    count += 1;
                    stack.push(child_id);
                }
            }
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use super::Row;

    fn row(depth: usize, ancestors_last: &[bool], last: bool) -> Row {
        Row { depth, ancestors_last: ancestors_last.to_vec(), last, ..Row::default() }
    }

    #[test]
    fn branch_prefix_uses_last_flags_and_reserves_its_exact_width() {
        assert_eq!(row(0, &[], true).branch(), "");
        assert_eq!(row(1, &[], false).branch(), "├─ ");
        assert_eq!(row(1, &[], true).branch(), "└─ ");
        assert_eq!(row(2, &[false], false).branch(), "│ ├─ ");
        assert_eq!(row(2, &[true], true).branch(), "  └─ ");
        assert_eq!(row(3, &[false, true], false).branch(), "│   ├─ ");
        assert_eq!(row(3, &[true, true], true).branch(), "    └─ ");
        assert_eq!(row(4, &[false, true, false], true).branch(), "│   │ └─ ");
        for (depth, ancestors, last) in [
            (0, vec![], true),
            (1, vec![], false),
            (2, vec![false], true),
            (5, vec![true, false, true, false], false),
        ] {
            let prefix = row(depth, &ancestors, last).branch();
            let expected = if depth == 0 { 0 } else { depth * 2 + 1 };
            assert_eq!(super::super::width(&prefix), expected, "{prefix:?}");
        }
    }
}

fn level<'a>(
    cx: &Level<'a, '_>,
    parent: &'a str,
    depth: usize,
    ancestors_last: &mut Vec<bool>,
    rows: &mut Vec<Row>,
    seen: &mut HashSet<&'a str>,
) {
    if !seen.insert(parent) {
        return;
    }
    let mut children: Vec<(&'a str, bool, f64, Facts)> = cx
        .family
        .all_children(cx.state, parent)
        .into_iter()
        .filter_map(|child| {
            let id: &'a str = match child {
                ChildId::Loaded(id, _) | ChildId::Unloaded(id, _) => id,
            };
            if !cx.shown(id) {
                return None;
            }
            let facts = cx.fact(id)?;
            Some((id, cx.state.session(id).is_some(), created_at(cx.state, cx.family, id), facts))
        })
        .collect();
    children.sort_by_cached_key(|(_, _, created, facts)| match cx.tree.show {
        // Newest first.
        Show::Failed => (false, false, -(facts.recent as i64)),
        _ => order(*created, facts.active, facts.attention.is_some(), facts.recent),
    });
    let total = children.len();
    for (index, (id, loaded, _, facts)) in children.into_iter().enumerate() {
        let last = index + 1 == total;
        let row_depth = depth + 1;
        let fold = cx.unfolds(id).then(|| !cx.tree.folded.contains(&Key::Session(SessionID(id.to_owned()))));
        let mut row = if loaded {
            let info = cx.state.session(id).expect("loaded child");
            session_row(
                info,
                &facts,
                cx.state.cost(&info.id),
                row_depth,
                fold,
                info.id == *cx.session,
                cx.tree.names,
            )
        } else {
            ghost_row(cx.family, id, &facts, row_depth, fold, id == cx.session.as_str())
        };
        row.last = last;
        row.ancestors_last = ancestors_last.clone();
        row.depth = row_depth;
        // A folded branch counts what it hides, unless it asks itself: the agents working in it, else its rows.
        if fold == Some(false) && !facts.glyph.attention() {
            let hidden = match facts.below {
                0 => cx.hidden_descendants(id),
                below => below,
            };
            (row.badge, row.tone, row.clock) = (super::agents(hidden), Tone::Muted, None);
        }
        rows.push(row);
        if fold == Some(true) {
            ancestors_last.push(last);
            level(cx, id, row_depth, ancestors_last, rows, seen);
            ancestors_last.pop();
        }
    }
}
