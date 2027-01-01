//! A plain `kitchen open` over a saved kitchen. Nothing it does is saved until its sous has checked
//! in: until then `state.json` and every waiting hook event stay as they were, so an open that fails
//! anywhere before that leaves the kitchen to be opened again.

use super::*;
use crate::session::wait_for_exit;
use std::{collections::BTreeSet, os::unix::net::UnixStream, time::Instant};

/// The sous that was started and isn't saved yet, as state holding only it. Its hooks find it here,
/// and so does the next supervisor if this one dies first.
const FILE: &str = "opening.json";
/// How long the sous has to check in, and a supervisor started for an open to be sent it.
pub(super) const WAIT: u64 = 30;

pub(super) struct Opening {
    /// This open started the supervisor, whose startup work waits for the sous too.
    pub(super) fresh: bool,
    /// It is for `kitchen resume-only` or `kitchen start-over`, which never replace a running sous.
    pub(super) resumes: bool,
    /// The sous it brings back starts a new conversation: `kitchen start-over`.
    pub(super) starts_over: bool,
    /// Restore the lead's saved binding instead of an unfinished change.
    pub(super) undo_change: bool,
    /// Since when that waits for a sous that outlived its supervisor.
    pub(super) survivor: Option<Instant>,
    pub(super) since: Instant,
    /// The state to go back to.
    before: Value,
    lead: Option<Agent>,
    /// The saved sous that `lead` replaces.
    old: Option<Agent>,
    /// The caller waits for the check-in, so one that doesn't come in time fails the open.
    wait: bool,
    waiting: Option<(UnixStream, Value)>,
    pub(super) committing: bool,
    /// Events taken in, removed once the state that includes them is saved.
    pub(super) taken: BTreeSet<PathBuf>,
}
impl Opening {
    fn new(state: &State, fresh: bool) -> Result<Self> {
        Ok(Self {
            fresh,
            resumes: false,
            starts_over: false,
            undo_change: false,
            survivor: None,
            since: Instant::now(),
            before: serde_json::to_value(state)?,
            lead: None,
            old: None,
            wait: false,
            waiting: None,
            committing: false,
            taken: BTreeSet::new(),
        })
    }
    pub(super) fn for_resume(state: &State, fresh: bool) -> Result<Self> {
        Ok(Self {
            resumes: true,
            wait: true,
            ..Self::new(state, fresh)?
        })
    }
    /// Whether to take in the event at `path` now. Before the commit only the new sous's count; the
    /// commit takes in the rest, while the saved sous is back in its place.
    pub(super) fn takes(&self, path: &Path, event: &Value) -> bool {
        let leads = (self.lead.as_ref()).is_some_and(|a| event["execution"] == a.execution);
        leads != self.committing && !self.taken.contains(path)
    }
    /// Whether to act on what `backend` says about `name` now. The rest is asked again later.
    pub(super) fn hears(&self, backend: Backend, name: Option<&str>) -> bool {
        let sous = backend == Backend::Claude && name.is_none_or(|name| name == "sous");
        self.committing || (sous && !self.resumes)
    }
    pub(super) fn took(&mut self, path: PathBuf) {
        self.taken.insert(path);
    }
}

/// The state of a sous that is starting and not saved yet, for its hooks.
pub fn starting(home: &Path) -> Option<State> {
    read(home).ok().flatten()
}
fn read(home: &Path) -> Result<Option<State>> {
    let path = home.join(FILE);
    match fs::read(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        bytes => {
            let bytes = bytes.with_context(|| format!("reading {}", path.display()))?;
            let value = serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display()))?;
            protocol::read_state(value, &format!("file {}", path.display())).map(Some)
        }
    }
}
fn stop(agent: &Agent, host: &mut dyn Host) -> Result<()> {
    let process = agent.handle.process(host);
    agent.handle.stop(host)?;
    let process: Vec<_> = process
        .map(|p| (agent.name.clone(), p))
        .into_iter()
        .collect();
    let running = wait_for_exit(&process);
    if !running.is_empty() {
        bail!("{}", running.join("; "));
    }
    Ok(())
}
/// Brings the saved agents back as an attempt, and answers with a code whatever is in its way.
pub(super) fn recovers(request: &Request) -> bool {
    matches!(
        request,
        Request::ResumeOnly | Request::StartOver | Request::RecoverChange
    )
}
/// Only looks at the kitchen, or at the screen of a sous waiting for an answer before it can start,
/// or changes a hold, which has a file of its own: a stop never waits for an open.
pub(super) fn leaves_state_alone(request: &Request) -> bool {
    matches!(
        request,
        Request::Wake
            | Request::CheckChangeRecovery
            | Request::Status { .. }
            | Request::StatusMetadata
            | Request::StatusChanges { .. }
            | Request::StatusLatest
            | Request::Statusline
            | Request::Reports { ack: None }
            | Request::Attach { .. }
            | Request::Peek { .. }
            | Request::Transcript { .. }
            | Request::Press { .. }
            | Request::PressIn { .. }
            | Request::Type { .. }
            | Request::ScheduleLs
            | Request::Hold { .. }
            | Request::LiftHold { .. }
    )
}

impl Supervisor {
    /// Holds this supervisor's startup back until the open that started it has succeeded.
    pub(super) fn await_open(&mut self) -> Result<()> {
        self.opening = Some(Opening::new(&self.state, true)?);
        Ok(())
    }
    /// Stops the sous of an open that was cut off, so a second never runs beside it. One that was
    /// saved before the cut stays.
    pub(super) fn clear_unfinished_open(&mut self) -> Result<()> {
        let Some(unfinished) = read(&self.home)? else {
            return Ok(());
        };
        for a in unfinished.agents.values() {
            if !(self.state.agents.values()).any(|saved| saved.execution == a.execution) {
                stop(a, &mut *self.host)
                    .context("a kitchen open was cut off, and the sous it started won't stop")?;
                claude::retire(&self.home, a);
            }
        }
        Ok(fs::remove_file(self.home.join(FILE))?)
    }
    /// Lets `request` through, or says why it has to wait for the sous that is starting.
    pub(super) fn admit(&mut self, request: &Request) -> Result<()> {
        let opens = matches!(request, Request::Open { .. });
        let Some(opening) = &self.opening else {
            if opens {
                self.clear_unfinished_open()?;
            }
            // An open that finds the sous up starts nothing, so its cooks go on coming back.
            let restarts = match request {
                Request::Open { resume: true, .. } | Request::Close | Request::Suspend => true,
                Request::Open { .. } => {
                    let lead = self.state.agents.get("sous").cloned();
                    !lead.is_some_and(|a| a.handle.alive(&mut *self.host))
                }
                _ => false,
            };
            if restarts {
                self.drop_attempt()?;
            }
            return Ok(());
        };
        if opening.resumes {
            return self.admit_resuming(request);
        }
        // A resume is told that this open is in its way.
        if leaves_state_alone(request) || recovers(request) {
            return Ok(());
        }
        let fresh = opening.fresh;
        if let Some(lead) = &opening.lead {
            let ends = matches!(request, Request::Close | Request::Suspend);
            if !ends && !(opens && !lead.handle.alive(&mut *self.host)) {
                bail!(
                    "the sous is still starting, and nothing can be changed until it has checked in; see kitchen peek sous, then try again"
                );
            }
            let waiting = self.waiting();
            self.roll_back()?;
            answer(
                waiting,
                &json!({"error": "the sous was stopped before it checked in"}),
            );
            if !fresh {
                return Ok(());
            }
            self.closing = false;
            self.await_open()?;
        }
        if matches!(request, Request::Open { resume: false, .. }) {
            return Ok(());
        }
        // Nobody opened the kitchen, so this supervisor starts as any other does.
        self.opening = None;
        self.start_up()
    }
    /// Runs a plain open. Over saved state, the new sous is saved once it checks in. A first open
    /// has none to go back to, so its sous is saved at once and may wait at a popup.
    pub(super) fn open_unsaved(&mut self, request: &Request) -> Result<Value> {
        if self.opening.is_none() {
            self.opening = Some(Opening::new(&self.state, false)?);
        }
        let old = self.state.agents.get("sous").cloned();
        let opened = self.perform(request);
        let started = |a: &&mut Agent| old.as_ref().is_none_or(|o| o.execution != a.execution);
        let lead = (self.state.agents.get_mut("sous")).filter(started);
        let lead = lead.map(|a| {
            // The sign-in check before the launch may have used up the first deadline.
            a.startup_deadline = Some(crate::pause::now() + WAIT);
            a.clone()
        });
        let waits = lead.is_some() && self.home.join("state.json").exists();
        let opening = self.opening.as_mut().context("no open in progress")?;
        (opening.lead, opening.old) = (lead, old);
        opening.wait = matches!(request, Request::Open { wait: true, .. });
        let finished = opened.and_then(|result| {
            if waits {
                self.record_starting()?;
            } else {
                self.commit_open()?;
            }
            Ok(result)
        });
        finished.map_err(|e| self.undo_open(e))
    }
    fn record_starting(&self) -> Result<()> {
        let mut starting = State {
            host: self.state.host,
            ..State::default()
        };
        if let Some(lead) = self.opening.as_ref().and_then(|o| o.lead.clone()) {
            starting.agents.insert(lead.name.clone(), lead);
        }
        platform::atomic(
            &self.home.join(FILE),
            &serde_json::to_vec_pretty(&protocol::stamp_state(&starting)?)?,
        )
    }
    /// Keeps the answer to an open whose caller waits for the check-in, and says whether it did.
    pub(super) fn answers_later(&mut self, stream: &UnixStream, result: &Value) -> Result<bool> {
        let unheard = |o: &&mut Opening| o.wait && o.waiting.is_none();
        let Some(opening) = self.opening.as_mut().filter(unheard) else {
            return Ok(false);
        };
        opening.waiting = Some((stream.try_clone()?, result.clone()));
        Ok(true)
    }
    pub(super) fn waiting(&mut self) -> Option<UnixStream> {
        Some(self.opening.as_mut()?.waiting.take()?.0)
    }
    /// One step of waiting for the sous. Nothing else runs meanwhile: no ticket and no schedule.
    pub(super) fn tick_open(&mut self) -> Result<()> {
        let Some(opening) = &self.opening else {
            return Ok(());
        };
        if opening.resumes {
            return self.tick_resume();
        }
        if opening.lead.is_none() {
            // Whoever started this supervisor never sent its open.
            self.closing = opening.since.elapsed() >= Duration::from_secs(WAIT);
            return Ok(());
        }
        let wait = opening.wait;
        let failed = match self.starting_problem(wait) {
            Ok(None) => return Ok(()),
            Ok(Some(problem)) => anyhow::anyhow!(problem),
            Err(e) => e,
        };
        let waiting = self.waiting();
        let failed = self.undo_open(failed.context("sous can't take tickets"));
        eprintln!("{failed:#}");
        answer(waiting, &json!({"error": format!("{failed:#}")}));
        Ok(())
    }
    /// Saves the sous once it has checked in, or says why it never will.
    fn starting_problem(&mut self, wait: bool) -> Result<Option<String>> {
        self.drain_events()?;
        let sous = self.state.agents.get("sous").context("the sous is gone")?;
        if sous.ready {
            self.commit_open()?;
            return Ok(None);
        }
        let look = self
            .last_liveness
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
        if look {
            self.last_liveness = Some(Instant::now());
            if !sous.handle.alive(&mut *self.host) {
                return Ok(Some("its Claude exited before it checked in".into()));
            }
        }
        let late = sous
            .startup_deadline
            .is_some_and(|d| crate::pause::now() >= d);
        if late && wait {
            return Ok(Some(format!(
                "{} Kitchen stopped it and left the saved kitchen as it was. To answer a popup, run kitchen open in a terminal.",
                claude::startup_problem()
            )));
        }
        if late && sous.blocked.is_none() {
            // Someone is at its terminal, or can attach to it, to answer what it waits for.
            let reason = claude::startup_problem();
            (self.state).block("sous", BlockKind::Startup, "startup".into(), reason);
        }
        Ok(None)
    }
    /// Saves everything the open did in one write, then removes the events it includes.
    fn commit_open(&mut self) -> Result<()> {
        let opening = self.opening.as_mut().context("no open in progress")?;
        opening.committing = true;
        let (fresh, old) = (opening.fresh, opening.old.clone());
        let started = opening.lead.is_some();
        let replaced = started && old.is_some();
        // What the saved sous did last is taken in before it is replaced.
        let lead = started.then(|| self.state.agents.remove("sous")).flatten();
        if let Some(old) = old.filter(|_| started) {
            self.state.agents.insert("sous".into(), old);
        }
        if fresh {
            self.start_up()?;
        } else if replaced {
            self.drain_events()?;
        }
        if replaced {
            self.interrupt(
                "sous",
                "agent replaced before completing its tickets",
                EndedBy::ClockOut,
            );
        }
        if let Some(lead) = lead {
            self.state.agents.insert("sous".into(), lead);
        }
        let opening = self.opening.take().context("no open in progress")?;
        if let Err(e) = self.save() {
            self.opening = Some(opening);
            return Err(e);
        }
        let taken = opening.taken.into_iter();
        for path in taken.chain([self.home.join(FILE)]) {
            if let Err(e) = remove(&path) {
                eprintln!("{e:#}");
            }
        }
        if let Some((stream, result)) = opening.waiting {
            answer(Some(stream), &result);
        }
        Ok(())
    }
    /// Undoes the open that failed with `error`, and returns what to tell its caller.
    pub(super) fn undo_open(&mut self, error: anyhow::Error) -> anyhow::Error {
        match self.roll_back() {
            Ok(()) => error,
            Err(e) => anyhow::anyhow!("{error:#}. Its sous could not be stopped: {e:#}"),
        }
    }
    /// Stops the sous the open started and goes back to the state from before it. A supervisor
    /// started for the open then exits, since only its startup is left to save.
    pub(super) fn roll_back(&mut self) -> Result<()> {
        let Some(opening) = self.opening.take() else {
            return Ok(());
        };
        self.closing = opening.fresh;
        self.state = serde_json::from_value(opening.before)?;
        if opening.resumes {
            return match self.attempt.take() {
                Some(attempt) => self.stop_attempt(attempt),
                None => Ok(()),
            };
        }
        let Some(lead) = opening.lead else {
            return Ok(());
        };
        // Until its exit is confirmed the file stays, so the next open stops it first.
        stop(&lead, &mut *self.host)?;
        claude::retire(&self.home, &lead);
        remove(&self.home.join(FILE))
    }
    /// Ends an open the supervisor is stopped in the middle of.
    pub(super) fn cut_off_open(&mut self) {
        let starting = |o: &Opening| o.lead.is_some() || self.attempt.is_some();
        if self.opening.as_ref().is_some_and(starting) {
            let waiting = self.waiting();
            let stopped =
                anyhow::anyhow!("kitchen's supervisor was stopped before the sous checked in");
            let error = self.undo_open(stopped);
            answer(waiting, &json!({"error": format!("{error:#}")}));
        } else if let Err(e) = self.drop_attempt() {
            eprintln!("{e:#}");
        }
    }
}
/// Removes a file that may be gone already.
pub(super) fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}
/// Answers an open whose caller waited. One that has gone away reads nothing.
pub(super) fn answer(stream: Option<UnixStream>, response: &Value) {
    if let Some(mut stream) = stream
        && let Ok(response) = protocol::stamp(response)
    {
        let _ = reply(&mut stream, &response);
    }
}
