//! The family tree of subagent and Code Mode sessions, shared by the child
//! view's chrome, the session popup (`Subagents · Shell · Scripts/Jobs · Terminals`), and the permission and form docks.
//!
//! Everything here reads metadata only: session infos, statuses, jobs and the per-location asks. Nothing reads a
//! transcript of a session the user did not open.

pub mod chrome;
pub mod popup;
mod tree;

use std::collections::HashSet;

use opencode_api::generated::{
    ExperimentalJobCancelInput, JobInfo, ModelRef, SessionInfo, SessionInfoOutcome, SessionInterruptInput,
    SessionMessageShellStatus,
};
use opencode_store::{SessionStatus, State};
use regex::Regex;
use std::sync::LazyLock;

use crate::prelude::*;

static AGENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"@([A-Za-z0-9_]+) subagent").expect("valid regex"));

/// A session's state, as every surface draws it. Only `!`, `?` and `✕` propagate to ancestors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Glyph {
    Permission,
    Question,
    Failed,
    Working,
    Idle,
    Interrupted,
    Done,
}

impl Glyph {
    pub fn symbol(self) -> &'static str {
        match self {
            Glyph::Permission => "!",
            Glyph::Question => "?",
            Glyph::Failed => "✕",
            Glyph::Working => "⠖",
            Glyph::Idle => "◌",
            Glyph::Interrupted => "■",
            Glyph::Done => "✓",
        }
    }

    pub fn attention(self) -> bool {
        matches!(self, Glyph::Permission | Glyph::Question)
    }

    pub fn color(self, theme: &Theme) -> Color {
        match self {
            Glyph::Permission | Glyph::Question => theme.text.feedback.warning.base,
            Glyph::Failed => theme.text.feedback.error.base,
            Glyph::Working => theme.text.base,
            Glyph::Done => theme.text.feedback.success.base,
            Glyph::Idle | Glyph::Interrupted => theme.text.muted,
        }
    }
}

/// Whether the user paused this session from the subagent tree (`metadata.reallyopencode.paused`).
pub fn paused(info: &SessionInfo) -> bool {
    info.metadata
        .as_ref()
        .and_then(|metadata| metadata.get("reallyopencode"))
        .and_then(|value| value.get("paused"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The marker Code Mode's `agent()` and `agent.start()` write on the child they start.
pub struct Marker {
    pub worker: bool,
    pub closed: bool,
}

pub fn marker(info: &SessionInfo) -> Option<Marker> {
    let entry = info.metadata.as_ref()?.get("codemodeAgent")?.as_object()?;
    if entry.get("childID")?.as_str()? != info.id.as_str() {
        return None;
    }
    Some(Marker {
        worker: entry.get("kind").and_then(Value::as_str) != Some("agent"),
        closed: entry.get("closed").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// One read of a family: each loaded session's children, oldest first, and the sessions running a job of their own.
pub struct Family<'a> {
    pub root: &'a str,
    pub children: HashMap<&'a str, Vec<&'a SessionInfo>>,
    owners: HashSet<&'a str>,
    /// Running subagent jobs of the family's tree, by the session that started them. A job whose child session is not
    /// loaded yet still counts and appears in the tree from the job metadata (unified Family/Jobs view).
    job_children: HashMap<&'a str, Vec<&'a opencode_api::generated::JobSubagent>>,
    jobs_by_child: HashMap<&'a str, &'a opencode_api::generated::JobSubagent>,
}

impl<'a> Family<'a> {
    pub fn read(state: &'a State, id: &'a SessionID) -> Self {
        let root = state.root(id);
        let mut children: HashMap<&str, Vec<&SessionInfo>> = HashMap::new();
        for info in state.family(id).iter().filter_map(|member| state.session(member)) {
            if let Some(parent) = &info.parent_id {
                children.entry(parent.as_str()).or_default().push(info);
            }
        }
        for list in children.values_mut() {
            list.sort_by(|a, b| a.time.created.total_cmp(&b.time.created).then_with(|| a.id.0.cmp(&b.id.0)));
            list.dedup_by(|a, b| a.id == b.id);
        }
        // The root's job tree, once: a subagent job is its child's work, any other job its owner's. A background shell
        // is nobody's: a finished subagent that leaves one running is done, not working forever.
        let jobs = state.jobs(&SessionID(root.to_owned()));
        let owners = jobs
            .iter()
            .copied()
            .filter_map(|job| match job {
                JobInfo::Subagent(job) => Some(job.child_session_id.as_str()),
                JobInfo::Shell(_) => None,
                _ => Some(job.session_id()),
            })
            .collect();
        let mut job_children: HashMap<&str, Vec<&opencode_api::generated::JobSubagent>> = HashMap::new();
        let mut jobs_by_child: HashMap<&str, &opencode_api::generated::JobSubagent> = HashMap::new();
        for job in jobs.iter().copied() {
            if let JobInfo::Subagent(job) = job {
                let child = job.child_session_id.as_str();
                jobs_by_child.entry(child).or_insert(job);
                let list = job_children.entry(job.session_id.as_str()).or_default();
                if !list.iter().any(|known| known.child_session_id.as_str() == child) {
                    list.push(job);
                }
            }
        }
        for list in job_children.values_mut() {
            list.sort_by(|a, b| a.time.started.total_cmp(&b.time.started).then_with(|| a.child_session_id.0.cmp(&b.child_session_id.0)));
        }
        Self { root, children, owners, job_children, jobs_by_child }
    }

    pub fn children(&self, id: &str) -> &[&'a SessionInfo] {
        self.children.get(id).map_or(&[], Vec::as_slice)
    }

    /// Running subagent jobs under `parent`, oldest first.
    pub fn job_children(&self, parent: &str) -> &[&'a opencode_api::generated::JobSubagent] {
        self.job_children.get(parent).map_or(&[], Vec::as_slice)
    }

    /// The subagent job metadata of a session that is not loaded yet, when a running job places it.
    pub fn job_for(&self, id: &str) -> Option<&'a opencode_api::generated::JobSubagent> {
        self.jobs_by_child.get(id).copied()
    }

    /// The children of `id` visible to the tree: loaded sessions plus running job children whose info is not loaded
    /// yet, with each child exactly once and in chronological order.
    pub fn all_children(&self, state: &State, id: &str) -> Vec<ChildId<'a>> {
        let mut out: Vec<ChildId<'a>> = self
            .children(id)
            .iter()
            .map(|info| ChildId::Loaded(info.id.as_str(), info.time.created))
            .collect();
        let mut seen: HashSet<&str> = out.iter().map(|child| child.id()).collect();
        for job in self.job_children(id) {
            let child = job.child_session_id.as_str();
            if !seen.insert(child) {
                continue;
            }
            match state.session(child) {
                Some(info) => out.push(ChildId::Loaded(child, info.time.created)),
                None => out.push(ChildId::Unloaded(child, job.time.started)),
            }
        }
        out.sort_by(|a, b| a.created().total_cmp(&b.created()).then_with(|| a.id().cmp(b.id())));
        out
    }

    /// Every session below `id` (loaded or placed by a running job), breadth first; a `parentID` cycle ends the walk.
    pub fn subtree(&self, id: &str) -> Vec<&'a str> {
        let mut out: Vec<&'a str> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::from([id]);
        let mut queue: std::collections::VecDeque<&'a str> = std::collections::VecDeque::new();
        let push_children = |parent: &str, queue: &mut std::collections::VecDeque<&'a str>| {
            for info in self.children(parent) {
                queue.push_back(info.id.as_str());
            }
            for job in self.job_children(parent) {
                let child = job.child_session_id.as_str();
                if self.children(parent).iter().all(|info| info.id.as_str() != child) {
                    queue.push_back(child);
                }
            }
        };
        push_children(id, &mut queue);
        while let Some(current) = queue.pop_front() {
            if seen.insert(current) {
                out.push(current);
                push_children(current, &mut queue);
            }
        }
        out
    }

    /// Running itself, or running a job of its own (a script, the subagent it is), though not a background shell.
    pub fn working(&self, state: &State, id: &str) -> bool {
        state.status(id) == SessionStatus::Running || self.owners.contains(id)
    }

    /// The session's own state, without its descendants. `info` is absent for a session known only from its job.
    pub fn glyph_for(&self, state: &State, info: Option<&SessionInfo>, id: &str) -> Glyph {
        if !state.permissions(id).is_empty() {
            return Glyph::Permission;
        }
        if !state.forms(id, None).is_empty() {
            return Glyph::Question;
        }
        if self.working(state, id) {
            return Glyph::Working;
        }
        let Some(info) = info else {
            return Glyph::Done;
        };
        let idle_worker = marker(info).is_some_and(|marker| marker.worker && !marker.closed)
            && info.parent_id.as_ref().is_some_and(|parent| self.working(state, parent.as_str()));
        match info.outcome {
            Some(SessionInfoOutcome::Failed) => Glyph::Failed,
            Some(SessionInfoOutcome::Interrupted) => Glyph::Interrupted,
            _ if idle_worker => Glyph::Idle,
            _ => Glyph::Done,
        }
    }

    /// The session's own state, without its descendants.
    pub fn glyph(&self, state: &State, info: &SessionInfo) -> Glyph {
        self.glyph_for(state, Some(info), info.id.as_str())
    }

    /// The sessions working below `id`, which a stop of `id` stops too.
    pub fn working_below(&self, state: &State, id: &str) -> usize {
        self.subtree(id).into_iter().filter(|member| self.working(state, member)).count()
    }

    /// Every agent working below `id`, at any depth (`N agents`), including subagents placed only by running jobs.
    pub fn agents_below(&self, state: &State, id: &str) -> usize {
        self.working_below(state, id)
    }

    /// The siblings of a child, oldest first, and its position among them.
    pub fn siblings(&self, state: &State, id: &SessionID) -> (Vec<SessionID>, usize) {
        let Some(parent) = state.session(id).and_then(|info| info.parent_id.as_ref()) else { return (Vec::new(), 0) };
        let list: Vec<SessionID> = self
            .all_children(state, parent.as_str())
            .into_iter()
            .map(|child| SessionID(child.id().to_owned()))
            .collect();
        let index = list.iter().position(|sibling| sibling == id).unwrap_or(0);
        (list, index)
    }
}

/// A child entry of the family tree: a loaded session or one placed only by a running job.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ChildId<'a> {
    Loaded(&'a str, f64),
    Unloaded(&'a str, f64),
}

impl<'a> ChildId<'a> {
    pub fn id(self) -> &'a str {
        match self {
            Self::Loaded(id, _) | Self::Unloaded(id, _) => id,
        }
    }

    pub fn created(self) -> f64 {
        match self {
            Self::Loaded(_, created) | Self::Unloaded(_, created) => created,
        }
    }
}

/// The work running in the background of a session, as its prompt footer and Quiet's live line count it: every agent
/// working below it (`N agents`), its running shells, and the scripts and image/video jobs it runs itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Busy {
    pub agents: usize,
    pub scripts: usize,
    pub shells: usize,
    pub images: usize,
    pub videos: usize,
}

impl Busy {
    pub fn read(state: &State, id: &SessionID) -> Self {
        let jobs = state.jobs(id);
        let (scripts, images, videos) = crate::plugins::host::listed_job_counts(&jobs, id);
        Self {
            agents: Family::read(state, id).agents_below(state, id.as_str()),
            scripts,
            shells: state
                .session_shells(id)
                .into_iter()
                .filter(|shell| shell.info.status == SessionMessageShellStatus::Running)
                .count(),
            images,
            videos,
        }
    }

    pub fn any(self) -> bool {
        self.agents + self.scripts + self.shells + self.images + self.videos > 0
    }

    /// One pill for the most pressing live work, and the popup tab it opens: subagents (`3 agents`), else background
    /// jobs (scripts, images, videos, or `jobs` when mixed), else shells.
    pub fn pill(self) -> Option<(String, &'static str)> {
        let plural = |count: usize, what: &str| format!("{count} {what}{}", if count == 1 { "" } else { "s" });
        match (self.agents, self.scripts, self.images, self.videos, self.shells) {
            (1.., _, _, _, _) => Some((agents(self.agents), "subagents")),
            (0, 1.., 0, 0, _) => Some((plural(self.scripts, "script"), "jobs")),
            (0, 0, 1.., 0, _) => Some((plural(self.images, "image"), "jobs")),
            (0, 0, 0, 1.., _) => Some((plural(self.videos, "video"), "jobs")),
            (0, s, i, v, _) if s > 0 || i > 0 || v > 0 => {
                Some((plural(s.saturating_add(i).saturating_add(v), "job"), "jobs"))
            }
            (0, 0, 0, 0, 1..) => Some((plural(self.shells, "shell"), "shell")),
            _ => None,
        }
    }
}

/// `id` and every known session below it (the viewed session first).
pub fn subtree(state: &State, id: &SessionID) -> Vec<SessionID> {
    let family = Family::read(state, id);
    std::iter::once(id.clone())
        .chain(family.subtree(id.as_str()).into_iter().map(|id| SessionID(id.to_owned())))
        .collect()
}

/// Whether `id` is `root` or a known session below it. No chain below `root` is longer than its family, so a
/// `parentID` cycle ends the walk there.
pub fn within(state: &State, root: &SessionID, id: &str) -> bool {
    let parent = |id: &str| state.session(id)?.parent_id.as_ref().map(SessionID::as_str);
    let steps = state.family(root).len().max(1);
    std::iter::successors(Some(id), |id| parent(id)).take(steps).any(|id| id == root.as_str())
}

/// The loaded ancestors of `id`, its parent first.
pub fn ancestors<'a>(state: &'a State, id: &SessionID) -> Vec<&'a SessionInfo> {
    let mut out: Vec<&SessionInfo> = Vec::new();
    let mut current = state.session(id).and_then(|info| info.parent_id.as_ref());
    while let Some(info) = current.and_then(|parent| state.session(parent)) {
        if info.id == *id || out.iter().any(|seen| seen.id == info.id) {
            break;
        }
        out.push(info);
        current = info.parent_id.as_ref();
    }
    out
}

/// Where an ask from below the viewed session came from: `Explore · Parent… › Title`.
pub fn origin(state: &State, viewed: &SessionID, asker: &SessionID) -> Option<String> {
    if asker == viewed {
        return None;
    }
    let info = state.session(asker)?;
    let mut crumbs = vec![title(info)];
    if let Some(parent) = ancestors(state, asker).into_iter().next().filter(|parent| parent.id != *viewed) {
        crumbs.insert(0, cut(&title(parent), 20));
    }
    Some(format!("{} · {}", agent(info), crumbs.join(" › ")))
}

/// The agent's display name: the session's agent, else the legacy `@agent subagent` title marker.
pub fn agent(info: &SessionInfo) -> String {
    let title = crate::dialogs::session_list::title(info);
    match (&info.agent, AGENT.captures(&title)) {
        (Some(agent), _) => opencode_tui_ui::tool_info::titlecase(&agent.0),
        (None, Some(found)) => opencode_tui_ui::tool_info::titlecase(&found[1]),
        (None, None) => "Subagent".to_owned(),
    }
}

/// The session's title without the legacy `(@agent subagent)` marker.
pub fn title(info: &SessionInfo) -> String {
    let title = crate::dialogs::session_list::title(info);
    let Some(found) = AGENT.captures(&title) else { return title };
    let stripped = title.replacen(&found[0], "", 1).replace("()", "").trim().to_owned();
    if stripped.is_empty() { title } else { stripped }
}

/// The catalog's model names by provider and model, read once per rebuild instead of a scan per row.
pub type Names = HashMap<(String, String), String>;

pub fn names(tui: &Tui) -> Names {
    tui.local.models(|models| {
        models.iter().map(|model| ((model.provider_id.to_string(), model.id.clone()), model.name.clone())).collect()
    })
}

/// How the prompt names a model (`prompt/metadata.rs`): the model's display name, its provider's, and the variant as
/// stored (`xhigh`), each shown apart.
#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
    pub model: String,
    pub provider: String,
    pub variant: Option<String>,
}

/// The catalog's names for `model`, else its IDs. Each lookup is a read of its own, so not inside another.
pub fn identity(tui: &Tui, model: &ModelRef) -> Identity {
    let name = tui.local.models(|models| {
        let found = models.iter().find(|info| info.provider_id == model.provider_id && info.id == model.id);
        found.map(|info| info.name.clone())
    });
    let provider = tui.local.providers(|providers| {
        providers.iter().find(|info| info.id == model.provider_id).map(|info| info.name.clone())
    });
    Identity {
        model: name.unwrap_or_else(|| model.id.clone()),
        provider: provider.unwrap_or_else(|| model.provider_id.to_string()),
        variant: variant(model),
    }
}

/// The variant as stored, unless it is the default.
pub fn variant(model: &ModelRef) -> Option<String> {
    model.variant.clone().filter(|variant| !variant.is_empty() && variant != "default")
}

/// Seconds as `0:33`, `12:04` or `1:02:03`.
pub fn clock(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let (hours, minutes, seconds) = (total / 3600, (total / 60) % 60, total % 60);
    if hours > 0 { format!("{hours}:{minutes:02}:{seconds:02}") } else { format!("{minutes}:{seconds:02}") }
}

pub fn now() -> f64 {
    crate::dialogs::session_list::now_ms()
}

/// How long a settled session worked, in whole seconds: from creation to its last idle.
pub fn worked(info: &SessionInfo) -> u64 {
    ((info.time.idle.unwrap_or(info.time.updated) - info.time.created) / 1000.0).max(0.0) as u64
}

/// When a working session's clock starts, in milliseconds.
pub fn started(info: &SessionInfo) -> f64 {
    info.time.busy.unwrap_or(info.time.created)
}

/// Cuts `text` to `width` cells at its end, with an ellipsis.
pub fn cut(text: &str, width: usize) -> String {
    if self::width(text) <= width {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    for character in text.chars() {
        let next = unicode_width::UnicodeWidthChar::width(character).unwrap_or(0);
        if used + next + 1 > width {
            break;
        }
        used += next;
        out.push(character);
    }
    if width > 0 {
        out.push('…');
    }
    out
}

pub fn width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

/// How long each interrupt or job cancel a stop sends may take, so one stuck call does not hold up the rest.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// What a stop of a session tree did: how many sessions below the target were working, and how many operations
/// succeeded or failed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StopReport {
    pub below: usize,
    pub interrupted: usize,
    pub cancelled: usize,
    pub failed: usize,
}

/// The sessions to interrupt, deepest first, and the jobs to cancel for stopping one session tree.
pub struct StopPlan {
    /// Working sessions below the target.
    pub below: usize,
    sessions: Vec<SessionID>,
    jobs: Vec<String>,
}

impl StopPlan {
    /// Whether there is an operation to run.
    pub fn pending(&self) -> bool {
        !self.sessions.is_empty() || !self.jobs.is_empty()
    }

    /// Does not interrupt `session` itself, for a caller that handles it separately (the root prompt's take-back
    /// interrupt); jobs still cancel.
    pub fn without_session(mut self, session: &SessionID) -> Self {
        self.sessions.retain(|member| member != session);
        self
    }

    /// Cancels jobs first (non-quiet, one at a time), then interrupts the remaining sessions deepest first, each
    /// bounded by [`STOP_TIMEOUT`]. Sequential phases keep the cascade ordered and avoid racing `job.cancel`
    /// (which stops a subagent's child) against a second `session.interrupt` of the same child. Failures are
    /// logged and counted instead of stopping the rest.
    pub fn run(self, tui: &Tui) -> impl std::future::Future<Output = StopReport> + Send + 'static {
        let client = tui.data.client().clone();
        let below = self.below;
        async move {
            let mut report = StopReport { below, ..StopReport::default() };
            for id in self.jobs {
                let input = ExperimentalJobCancelInput { id: id.clone(), quiet: Some(false) };
                match tokio::time::timeout(STOP_TIMEOUT, client.experimental_job_cancel(&input)).await {
                    Ok(Ok(())) => report.cancelled += 1,
                    Ok(Err(error)) => {
                        report.failed += 1;
                        log::warn!("failed to cancel job {id}: {error}");
                    }
                    Err(_) => {
                        report.failed += 1;
                        log::warn!("failed to cancel job {id}: timed out");
                    }
                }
            }
            for session in self.sessions {
                let input = SessionInterruptInput { session_id: session.clone(), resume: None };
                match tokio::time::timeout(STOP_TIMEOUT, client.session_interrupt(&input)).await {
                    Ok(Ok(_)) => report.interrupted += 1,
                    Ok(Err(error)) => {
                        report.failed += 1;
                        log::warn!("failed to interrupt {}: {error}", session.0);
                    }
                    Err(_) => {
                        report.failed += 1;
                        log::warn!("failed to interrupt {}: timed out", session.0);
                    }
                }
            }
            report
        }
    }
}

/// Stops `id` and everything running below it, deepest first (HTTP interrupt does not cascade), and cancels their
/// jobs. The scope follows both loaded children and the root's subagent job tree, including unplaced children.
pub fn stop_tree(tui: &Tui, id: &SessionID) -> StopPlan {
    tui.data.read(|state| {
        let family = Family::read(state, id);
        let jobs = state.jobs(&SessionID(family.root.to_owned()));
        // Every loaded child by parent, so children reached through a job tree are followed even when their parent
        // is not loaded.
        let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
        for info in state.sessions() {
            if let Some(parent) = &info.parent_id {
                children.entry(parent.as_str()).or_default().push(info.id.as_str());
            }
        }
        // A subagent job places its child under the session that started it, loaded or not.
        for job in &jobs {
            if let JobInfo::Subagent(job) = job {
                children.entry(job.session_id.as_str()).or_default().push(job.child_session_id.as_str());
            }
        }
        let mut scope: HashSet<&str> = HashSet::new();
        let mut depths: HashMap<&str, usize> = HashMap::new();
        let mut queue: std::collections::VecDeque<(&str, usize)> = std::collections::VecDeque::from([(id.as_str(), 0)]);
        while let Some((current, depth)) = queue.pop_front() {
            if !scope.insert(current) {
                continue;
            }
            depths.insert(current, depth);
            for &child in children.get(current).into_iter().flatten() {
                if !scope.contains(child) {
                    queue.push_back((child, depth + 1));
                }
            }
        }
        let working_members: Vec<&str> = scope.iter().copied().filter(|member| family.working(state, member)).collect();
        let jobs_in_scope: Vec<&JobInfo> = jobs
            .iter()
            .copied()
            .filter(|job| {
                let owner = match job {
                    JobInfo::Subagent(job) => job.child_session_id.as_str(),
                    _ => job.session_id(),
                };
                scope.contains(owner)
            })
            .collect();
        // A subagent job's child is stopped by `job.cancel`; do not send it a second `session.interrupt`.
        let stopped_by_job: HashSet<&str> = jobs_in_scope
            .iter()
            .filter_map(|job| match job {
                JobInfo::Subagent(job) => Some(job.child_session_id.as_str()),
                _ => None,
            })
            .collect();
        let mut targets: Vec<(usize, SessionID)> = working_members
            .iter()
            .filter(|member| !stopped_by_job.contains(**member))
            .map(|member| {
                let member = *member;
                (depths.get(member).copied().unwrap_or(0), SessionID(member.to_owned()))
            })
            .collect();
        targets.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.0.cmp(&b.1.0)));
        let sessions: Vec<SessionID> = targets.into_iter().map(|(_, session)| session).collect();
        let below = working_members.iter().filter(|member| **member != id.as_str()).count();
        let cancels: Vec<String> = jobs_in_scope.iter().map(|job| job.id().to_owned()).collect();
        StopPlan { below, sessions, jobs: cancels }
    })
}

/// `1 agent`, `21 agents`, as the prompt footer and Quiet's line word them too.
pub fn agents(count: usize) -> String {
    format!("{count} agent{}", if count == 1 { "" } else { "s" })
}

/// Lists once the children of each direct child of `id` that works, as the session opens and as each starts, so the
/// agents a coordinator or its script starts count in the footer and Quiet's line before the popup opens. Metadata
/// only, as [`discover`]; the children's own new children arrive as they are created.
pub fn discover_working(tui: &Tui, id: &SessionID, done: &RefCell<HashSet<SessionID>>) {
    let working: Vec<SessionID> = tui.data.read(|state| {
        let family = Family::read(state, id);
        family
            .all_children(state, id.as_str())
            .into_iter()
            .filter(|child| !done.borrow().contains(&SessionID(child.id().to_owned())))
            .filter(|child| family.working(state, child.id()))
            .map(|child| SessionID(child.id().to_owned()))
            .collect()
    });
    discover(tui, working, done);
}

/// Lists the children of each session in `ids` once per popup, so a grandchild shows before its parent was opened.
/// Metadata only: `session_sync(id, true)` reads the info and the direct children, never messages.
pub fn discover(tui: &Tui, ids: impl IntoIterator<Item = SessionID>, done: &RefCell<HashSet<SessionID>>) {
    for id in ids {
        if done.borrow_mut().insert(id.clone()) {
            crate::routes::session::form::quiet(tui, tui.data.session_sync(&id, true));
        }
    }
}
