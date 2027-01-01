//! Reuses a ready service and waits for a starting one. Start contenders only if no live process owns the
//! registration.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use futures_util::future::join_all;
use opencode_api::transport::Transport;
use opencode_local::registration::{self, Registration};

use crate::contender::{Delays, Pool};
use crate::discover;
use crate::handoff;
use crate::probe::{self, Decision, LocalService, Probe};
use crate::spawn::Contender;
use crate::stop::{self, Poll};
use crate::ts_command::TsCommand;

#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub poll: Duration,
    pub request: Duration,
    pub delays: Delays,
    /// Wall-clock bound of the whole wait (`promiseTimeout`).
    pub deadline: Duration,
    pub stop: Poll,
}

impl Default for Timing {
    /// `defaultEnsureTiming`.
    fn default() -> Self {
        Self {
            poll: Duration::from_millis(25),
            request: probe::REQUEST_TIMEOUT,
            delays: Delays { spawn: Duration::from_secs(5), max_spawn: Duration::from_secs(30) },
            deadline: Duration::from_secs(120),
            stop: Poll::default(),
        }
    }
}

/// How `ensure` finds and starts the service.
#[derive(Clone, Debug)]
pub struct Options {
    /// The client channel's registration file, probed with the full TS semantics.
    pub file: PathBuf,
    /// The state directory, scanned for the registration of a started TS binary of another channel.
    pub state: PathBuf,
    /// The service command, program first (`TsCommand::service`).
    pub command: Vec<OsString>,
    /// Added to the inherited environment (the service config's `env`).
    pub env: Vec<(String, String)>,
    /// The oldest service to use ([`discover::older`]); an older one is replaced, up to [`REPLACEMENTS`] times. Accept any
    /// version started by this call to avoid a replacement loop.
    pub version: Option<String>,
    pub timing: Timing,
    /// Set for the native server: never adopt a TypeScript OpenCode service found under another channel.
    pub native_only: bool,
}

impl Options {
    pub fn new(file: PathBuf, state: PathBuf, ts: &TsCommand) -> Self {
        Self {
            file,
            state,
            command: ts.service(),
            env: Vec::new(),
            version: None,
            timing: Timing::default(),
            native_only: ts.is_native_server(),
        }
    }
}

/// Why `ensure` starts a service (`EnsureReason`), with the version of the service it replaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    Missing,
    VersionMismatch { previous: Option<String> },
}

/// The service to use, and where it is registered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ensured {
    pub service: LocalService,
    pub file: PathBuf,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Error(pub String);

/// Probes in a row without an answer before a registered service counts as unresponsive.
const UNRESPONSIVE: u32 = 3;

/// Older services `ensure` replaces before it takes one, so it never fights another client for long.
const REPLACEMENTS: u32 = 5;

/// Returns a ready service, starting one when needed. `on_start` runs once, with the first reason: before a service of
/// another version is stopped, or before the first contender starts.
pub async fn ensure(
    transport: Arc<dyn Transport>,
    options: &Options,
    on_start: &mut (dyn FnMut(Reason) + Send),
) -> Result<Ensured, Error> {
    let mut run = Run {
        transport,
        options,
        pool: Pool::new(options.timing.delays),
        timeouts: None,
        announced: false,
        spawned: false,
        replaced: 0,
        on_start,
        changed: false,
        file_stamp: None,
        elsewhere_stamp: None,
        elsewhere_at: None,
        elsewhere_delay: options.timing.poll,
    };
    let start = Instant::now();
    let mut wait = options.timing.poll;
    let result = loop {
        run.changed = false;
        match run.round().await {
            Ok(Some(found)) => break Ok(found),
            Err(error) => break Err(error),
            Ok(None) => {}
        }
        if start.elapsed() >= options.timing.deadline {
            break Err(Error(
                run.pool
                    .failure()
                    .map_or_else(|| "Timed out waiting for the background service to start".to_owned(), str::to_owned),
            ));
        }
        let remaining = options.timing.deadline.saturating_sub(start.elapsed());
        tokio::time::sleep(wait.min(remaining)).await;
        wait = if run.changed { options.timing.poll } else { next_poll(wait) };
    };
    run.pool.release_all();
    result
}

// Slower polling after quiet rounds (50, 100, 250, then 500 ms), never faster than the configured poll.
fn next_poll(current: Duration) -> Duration {
    let next = if current < Duration::from_millis(50) {
        Duration::from_millis(50)
    } else if current < Duration::from_millis(100) {
        Duration::from_millis(100)
    } else if current < Duration::from_millis(250) {
        Duration::from_millis(250)
    } else {
        Duration::from_millis(500)
    };
    current.max(next)
}

#[derive(Clone, PartialEq, Eq)]
struct EntryStamp {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

fn file_stamp(file: &Path) -> Option<(u64, Option<SystemTime>)> {
    let metadata = std::fs::metadata(file).ok()?;
    Some((metadata.len(), metadata.modified().ok()))
}

fn state_stamp(state: &Path) -> Vec<EntryStamp> {
    let Ok(entries) = std::fs::read_dir(state) else { return Vec::new() };
    let mut stamps: Vec<_> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with("service") && name.ends_with(".json")) {
                return None;
            }
            let metadata = entry.metadata().ok().filter(std::fs::Metadata::is_file)?;
            Some(EntryStamp { path: entry.path(), len: metadata.len(), modified: metadata.modified().ok() })
        })
        .collect();
    stamps.sort_by(|left, right| left.path.cmp(&right.path));
    stamps
}

struct Run<'a> {
    transport: Arc<dyn Transport>,
    options: &'a Options,
    pool: Pool<Contender>,
    timeouts: Option<(Registration, u32)>,
    announced: bool,
    spawned: bool,
    replaced: u32,
    on_start: &'a mut (dyn FnMut(Reason) + Send),
    changed: bool,
    file_stamp: Option<Option<(u64, Option<SystemTime>)>>,
    elsewhere_stamp: Option<Vec<EntryStamp>>,
    elsewhere_at: Option<Instant>,
    elsewhere_delay: Duration,
}

impl Run<'_> {
    async fn round(&mut self) -> Result<Option<Ensured>, Error> {
        let file = &self.options.file;
        let stamp = file_stamp(file);
        if self.file_stamp.as_ref() != Some(&stamp) {
            self.file_stamp = Some(stamp);
            self.changed = true;
        }
        let info = registration::read(file);
        let alive = info.as_ref().is_some_and(|info| stop::running(info.pid));
        if let Some(info) = &info
            && !alive
            && registration::read(file).is_some_and(|current| current.same(info))
        {
            // A dead PID's registration is stale. Remove it without signalling a PID that may be reused.
            let _ = std::fs::remove_file(file);
            self.changed = true;
        }
        let probe = match &info {
            Some(info) if alive => probe::probe(self.transport.as_ref(), info, self.options.timing.request).await,
            _ => Probe { service: None, timed_out: false },
        };
        match (&info, alive, probe.timed_out) {
            (Some(info), true, true) => self.unresponsive(info).await?,
            _ => self.timeouts = None,
        }
        // Only a registration whose process may still be starting is worth waiting for. Dead PIDs and a live
        // process that refused the probe are stale: waiting a spawn delay for them only delays recovery.
        let pending = alive && (probe.timed_out || probe.service.is_some());
        // Only a service registered in `file` that this call did not start is held to the version (TS checks its own file
        // alone); one registered elsewhere is the TS binary's of another channel. It stays held to it after this call starts
        // one: an open window of an older client starts its own when the old one stops, and is often first.
        let ours = info.as_ref().is_some_and(|info| self.pool.owns(info.pid));
        let required = self.options.version.as_deref().filter(|_| !ours && self.replaced < REPLACEMENTS);
        let matches = |version: &str| required.is_none_or(|required| !discover::older(version, required));
        let answered = match probe.service {
            Some(service) => Some((service, file.clone(), required.is_some())),
            None if self.spawned => self.started_elsewhere().await.map(|(service, file)| (service, file, false)),
            None => None,
        };
        if let Some((service, file, held)) = answered {
            self.pool.service_answered();
            self.changed = true;
            let requirement: probe::Requirement<'_> = if held { Some(&matches) } else { None };
            return match probe::decide(&service, requirement) {
                Decision::Fail(reason) => Err(Error(reason)),
                Decision::Reuse => {
                    handoff::complete(&file, &service.registration);
                    Ok(Some(Ensured { service, file }))
                }
                Decision::Replace { handoff } => {
                    self.replace(&service, handoff).await;
                    Ok(None)
                }
                Decision::Wait => Ok(None),
            };
        }
        if let Some(failure) = self.pool.reap() {
            return Err(Error(failure));
        }
        // A live registered service we did not start that stops answering is not contended with: it may be
        // busy, and stopping or racing it would destroy its work. Retry with backoff and report it once it
        // stays unresponsive.
        if probe.timed_out && !self.pool.owns(info.as_ref().map_or(0, |info| info.pid)) {
            return Ok(None);
        }
        if self.pool.should_recruit(pending, Instant::now()) {
            self.announce();
            let contender = Contender::spawn(&self.options.command, &self.environment())
                .map_err(|error| Error(spawn_error(&self.options.command, &error)))?;
            self.pool.add(contender, Instant::now());
            self.spawned = true;
            self.changed = true;
        }
        Ok(None)
    }

    async fn started_elsewhere(&mut self) -> Option<(LocalService, PathBuf)> {
        let stamp = state_stamp(&self.options.state);
        let changed = self.elsewhere_stamp.as_ref() != Some(&stamp);
        if changed {
            self.elsewhere_stamp = Some(stamp);
            self.elsewhere_delay = self.options.timing.poll;
            self.changed = true;
        }
        let now = Instant::now();
        if !changed && self.elsewhere_at.is_some_and(|at| now < at) {
            return None;
        }
        self.elsewhere_at = Some(now + self.elsewhere_delay);
        self.elsewhere_delay = next_poll(self.elsewhere_delay);
        started_elsewhere(self.transport.as_ref(), self.options, &self.pool).await
    }

    // A registered service that keeps timing out. TS stops it and starts another; the Rust client
    // does that only for a process it started itself, and otherwise gives up (docs/architecture.md).
    async fn unresponsive(&mut self, info: &Registration) -> Result<(), Error> {
        let count = match &self.timeouts {
            Some((previous, count)) if previous.same(info) => count + 1,
            _ => 1,
        };
        self.timeouts = Some((info.clone(), count));
        if count < UNRESPONSIVE {
            return Ok(());
        }
        if !self.pool.owns(info.pid) {
            if stop::running(info.pid) {
                return Err(Error(format!(
                    "Background service at {} (pid {}) is not responding. Stop it with `opencode service stop`, or pass --server.",
                    info.url, info.pid
                )));
            }
            // The process exited while timing out. Drop the stale registration without signalling a PID
            // that may already have been reused.
            self.announce();
            handoff::clear(&self.options.file);
            if registration::read(&self.options.file).is_some_and(|current| current.same(info)) {
                let _ = std::fs::remove_file(&self.options.file);
            }
            self.timeouts = None;
            self.changed = true;
            self.pool.recruit_now(Instant::now());
            return Ok(());
        }
        self.announce();
        handoff::clear(&self.options.file);
        stop::terminate(info, &self.options.file, self.options.timing.stop)
            .await
            .map_err(|error| Error(error.to_string()))?;
        self.pool.evict(info.pid);
        self.pool.recruit_now(Instant::now());
        self.timeouts = None;
        self.changed = true;
        Ok(())
    }

    // A ready service hands off terminals before replacement. If stopping fails, the next round discovers it again.
    async fn replace(&mut self, service: &LocalService, handoff: bool) {
        self.replaced += 1;
        self.changed = true;
        self.announce_reason(Reason::VersionMismatch { previous: service.version.clone() });
        if !handoff {
            log::warn!("Background service is not ready; replacement cannot preserve persistent terminals");
        }
        let pty = if handoff { stop::Pty::Handoff } else { stop::Pty::Clear };
        let (file, stop) = (&self.options.file, self.options.timing.stop);
        if let Err(error) = stop::replace(self.transport.clone(), file, &service.registration, pty, stop).await {
            log::warn!("failed to stop the background service of another version: {error}");
        }
        self.pool.evict(service.registration.pid);
    }

    fn announce(&mut self) {
        self.announce_reason(Reason::Missing);
    }

    fn announce_reason(&mut self, reason: Reason) {
        if !self.announced {
            self.announced = true;
            (self.on_start)(reason);
        }
    }

    fn environment(&self) -> Vec<(String, Option<String>)> {
        self.options
            .env
            .iter()
            .map(|(name, value)| (name.clone(), Some(value.clone())))
            .chain([handoff::environment(&self.options.file)])
            .collect()
    }
}

// The TS binary registers under its own build channel, which may not be the client's. Any other
// registration that answers ready is taken, newest first. One that is starting or failed counts
// only when this call started its process: it is the service this call waits for.
async fn started_elsewhere(
    transport: &dyn Transport,
    options: &Options,
    pool: &Pool<Contender>,
) -> Option<(LocalService, PathBuf)> {
    let files = discover::scan(&options.state, std::slice::from_ref(&options.file));
    let probes = files.into_iter().map(|file| async move {
        let info = registration::read(&file)?;
        if !stop::running(info.pid) {
            return None;
        }
        let service = probe::probe(transport, &info, options.timing.request).await.service?;
        Some((service, file))
    });
    let mut answered: Vec<_> = join_all(probes).await.into_iter().flatten().collect();
    let ready = answered.iter().position(|(service, _)| {
        (!options.native_only || service.runtime.as_deref() == Some("rust"))
            && probe::decide(service, None) == Decision::Reuse
    });
    let owned = answered.iter().position(|(service, _)| pool.owns(service.registration.pid));
    ready.or(owned).map(|index| answered.swap_remove(index))
}

fn spawn_error(command: &[OsString], error: &std::io::Error) -> String {
    let program = command.first().map(|program| program.to_string_lossy().into_owned()).unwrap_or_default();
    format!(
        "Failed to start server: {program}: {error}. Install opencode or set {} to the TypeScript opencode binary.",
        TsCommand::VAR
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{DEAD_PID, Live, Reply, Server};

    fn options(dir: &Path, timing: Timing) -> Options {
        Options {
            file: dir.join("service.json"),
            state: dir.to_owned(),
            command: vec!["/nonexistent/opencode".into()],
            env: Vec::new(),
            version: None,
            timing,
            native_only: false,
        }
    }

    fn timing() -> Timing {
        Timing {
            poll: Duration::from_millis(10),
            request: Duration::from_millis(20),
            delays: Delays { spawn: Duration::from_secs(5), max_spawn: Duration::from_secs(5) },
            deadline: Duration::from_millis(300),
            stop: Poll::default(),
        }
    }

    fn register(options: &Options, pid: u32) {
        std::fs::write(&options.file, format!(r#"{{"url":"http://127.0.0.1:9","pid":{pid},"password":"p"}}"#)).unwrap();
    }

    #[tokio::test]
    async fn a_dead_registration_does_not_wait_the_spawn_delay() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let options = options(dir.path(), timing());
        register(&options, DEAD_PID);
        let server: Arc<dyn Transport> = Arc::new(Server::default());
        let started = Instant::now();
        let error = ensure(server, &options, &mut |_| {}).await.unwrap_err().to_string();
        assert!(error.starts_with("Failed to start server"), "{error}");
        assert!(started.elapsed() < options.timing.deadline, "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn a_live_registration_that_refuses_does_not_wait_the_spawn_delay() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let live = Live::new();
        let options = options(dir.path(), timing());
        register(&options, live.pid());
        let server: Arc<dyn Transport> = Arc::new(Server::default());
        let started = Instant::now();
        let error = ensure(server, &options, &mut |_| {}).await.unwrap_err().to_string();
        assert!(error.starts_with("Failed to start server"), "{error}");
        assert!(started.elapsed() < options.timing.deadline, "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn a_live_unresponsive_registration_is_not_contended_with() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let live = Live::new();
        let mut timing = timing();
        timing.deadline = Duration::from_secs(1);
        timing.delays = Delays { spawn: Duration::from_millis(30), max_spawn: Duration::from_millis(30) };
        let options = options(dir.path(), timing);
        register(&options, live.pid());
        let server = Arc::new(Server::default().reply("http://127.0.0.1:9/api/info", Reply::Hang));
        let error = ensure(server.clone(), &options, &mut |_| {}).await.unwrap_err().to_string();
        assert!(error.contains("is not responding"), "{error}");
        assert_eq!(server.requests().len(), 3);
    }
}
