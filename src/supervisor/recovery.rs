//! `kitchen resume-only`: brings the saved agents back with their own conversations, or changes
//! nothing. It never starts a fresh conversation. `kitchen start-over` goes the same way for a
//! person who asked for one: only the sous's conversation differs, and the old one is archived.
//!
//! The sous comes first, while nothing is saved (`Opening`). Its new process belongs to an attempt,
//! kept in a file of its own, until it has checked in with the saved conversation; one save then
//! makes it the kitchen's sous. The cooks follow one at a time in the running kitchen, each with an
//! attempt of its own. Any other end stops the process and leaves the agent as it was saved.

use super::opening::{Opening, answer, leaves_state_alone, recovers, remove};
use super::*;
use crate::{binding::Refusal, session::wait_for_exit};
use std::time::Instant;

const FILE: &str = "attempt.json";
/// How long an agent has to open its conversation and check in.
const WAIT: u64 = 60;
/// How long what is left of an agent has to go before it counts as one nobody knows.
const LEAVING: Duration = Duration::from_secs(3);
/// How many times an agent that is stopped can be found running again before kitchen gives up.
const STOPS: usize = 5;

/// A process started for an agent and not saved as that agent yet. It holds no agent settings,
/// which can be secret.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct Attempt {
    id: String,
    agent: String,
    /// The saved execution it is to replace.
    replaces: String,
    pub(super) execution: String,
    /// Unix seconds.
    began: u64,
    /// `Starting` until its process is known.
    handle: Handle,
    /// The process itself, which can outlive its place in the host.
    process: Option<platform::Process>,
    /// The mode it was started in.
    permissions: Permissions,
    /// It starts a new conversation. A build that doesn't know this stops it, because it doesn't
    /// open the saved one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    starts_over: bool,
    /// The attempt rolls back a lead change, never its conversation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    undo_change: bool,
    /// It is being stopped, so it is never saved.
    ending: bool,
    /// When this supervisor last looked whether it runs.
    #[serde(skip)]
    looked: Option<Instant>,
}

fn read(home: &Path) -> Result<Option<Attempt>> {
    let path = home.join(FILE);
    let bytes = match fs::read(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        bytes => bytes.with_context(|| format!("reading {}", path.display()))?,
    };
    let value =
        serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?;
    protocol::read(value, &format!("file {}", path.display())).map(Some)
}
fn write(home: &Path, attempt: &Attempt) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(&protocol::stamp(attempt)?)?;
    platform::atomic(&home.join(FILE), &bytes)
}
/// The process that runs as `execution`, when it belongs to an attempt, for its hooks.
pub fn starting(home: &Path, execution: &str) -> Option<Handle> {
    let attempt = read(home).ok().flatten()?;
    (attempt.execution == execution).then_some(attempt.handle)
}

/// An answer that programs read by its `code`, and people by its `text`.
pub fn coded(code: &str, text: impl Into<String>) -> Value {
    json!({"code": code, "text": text.into()})
}
fn refuse(code: &'static str, text: impl Into<String>) -> anyhow::Error {
    Refusal::error(code, text.into())
}
/// Why agent `a` can't come back while a change of its account or model, or a restart, is under way.
fn unfinished(a: &Agent) -> anyhow::Error {
    if a.cutover.is_none() && !moved(a) {
        let text = format!(
            "Kitchen was restarting {}, and its old Claude is still running. kitchen open --resume finishes the restart.",
            a.name
        );
        return refuse("still_exiting", text);
    }
    let (name, what) = (
        &a.name,
        a.cutover.as_ref().map_or("account", |c| c.changes()),
    );
    let text = format!(
        "{name}'s change of {what} wasn't finished. kitchen recover-change restores its previous account and model."
    );
    refuse("binding_unknown", text)
}
fn still_runs() -> anyhow::Error {
    let text = "The sous is still running with its conversation, so nothing was changed. If the kitchen isn't open, kitchen open --resume brings it back.";
    refuse("already_running", text)
}
/// `a` on the account and model it last ran on, without a change of them that wasn't finished.
fn unchanged(a: &Agent) -> Agent {
    let mut a = a.clone();
    if a.moving || a.carry {
        let bound = a.binding.as_ref().map(|b| b.account.clone());
        let ran_on = a.moving_from.take().map(|from| from.account).or(bound);
        a.account = ran_on.unwrap_or(a.account);
    }
    (a.cutover, a.moving, a.carry) = (None, false, false);
    a
}
/// The original path is journaled before a move can copy it. An older failed move
/// without that record is ambiguous: keep it rather than infer a path in an account.
fn original_lead(a: &Agent) -> Result<Agent> {
    let mut old = unchanged(a);
    if let Some(path) = a
        .cutover
        .as_ref()
        .and_then(|p| p.original_transcript.as_ref())
    {
        old.transcript = Some(path.clone());
    } else {
        let changed_account = a.cutover.as_ref().is_some_and(|p| p.account != a.account);
        let untouched = a.cutover.as_ref().is_some_and(|p| {
            matches!(p.phase, CutoverPhase::Requested | CutoverPhase::Stopping)
                && !p.failed_replacement
                && a.ready
        });
        if a.moving || a.carry || changed_account && !untouched {
            return Err(refuse(
                "binding_unknown",
                "The original transcript path was not recorded before this account change. The saved conversation and waiting work were kept.",
            ));
        }
    }
    Ok(old)
}
/// The answer to a caller whose resume failed with `e`.
fn refusal(e: &anyhow::Error) -> Value {
    match e.downcast_ref::<Refusal>() {
        Some(refusal) => coded(refusal.code, &refusal.text),
        None => json!({"error": format!("{e:#}")}),
    }
}
/// Why kitchen `home` can't be resumed by this build at all, without starting a supervisor.
pub fn unsupported(home: &Path) -> Result<Option<Value>> {
    if !home.join("project.json").exists() {
        return Ok(Some(coded("closed", "This kitchen was closed.")));
    }
    for (file, newest) in [
        ("state.json", protocol::STATE_VERSION),
        (FILE, protocol::VERSION),
    ] {
        let bytes = match fs::read(home.join(file)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            bytes => bytes.with_context(|| format!("reading {file}"))?,
        };
        let value = serde_json::from_slice(&bytes).with_context(|| format!("parsing {file}"))?;
        let version = protocol::version_of(&value, file)?;
        if version > newest {
            let text = format!(
                "A newer kitchen saved this one: its {file} uses format {version}, and this build reads up to {newest}."
            );
            return Ok(Some(coded("version_unsupported", text)));
        }
    }
    Ok(None)
}

/// Where a test can kill the supervisor: `die-at` in the kitchens' root names the agent and point.
#[cfg(feature = "test-host")]
pub(super) fn reached(home: &Path, agent: &str, point: &str) {
    let file = crate::project::kitchen_root(home).map(|root| root.join("die-at"));
    if let Some(file) = file
        && fs::read_to_string(&file).is_ok_and(|named| named == format!("{agent} {point}"))
    {
        fs::remove_file(file).unwrap();
        platform::kill(std::process::id());
        std::thread::sleep(Duration::from_secs(5));
    }
}
#[cfg(not(feature = "test-host"))]
pub(super) fn reached(_: &Path, _: &str, _: &str) {}

/// Whether a test wants its agents to outlast even a kill, as a process stuck in the system does.
fn unkillable(_home: &Path) -> bool {
    #[cfg(feature = "test-host")]
    return _home.join("unkillable").exists();
    #[cfg(not(feature = "test-host"))]
    false
}

fn wait_seconds() -> u64 {
    #[cfg(feature = "test-host")]
    if let Some(wait) = std::env::var("KITCHEN_TEST_RESUME_WAIT")
        .ok()
        .and_then(|w| w.parse().ok())
    {
        return wait;
    }
    WAIT
}

fn folder(a: &Agent) -> Result<()> {
    fs::read_dir(&a.cwd).map(drop).map_err(|e| {
        let text = format!(
            "{}'s folder {} can't be opened: {e}.",
            a.name,
            a.cwd.display()
        );
        refuse("folder_missing", text)
    })
}
/// Whether the agent's conversation is there to go back to.
fn conversation(a: &Agent) -> Result<()> {
    let name = &a.name;
    let (Some(_), Some(path)) = (&a.session, &a.transcript) else {
        let text = format!("No conversation was saved for {name}.");
        return Err(refuse("conversation_missing", text));
    };
    let shown = path.display();
    match fs::File::open(path).and_then(|file| file.metadata()) {
        Ok(found) if found.is_file() => Ok(()),
        Ok(_) => Err(refuse(
            "conversation_unreadable",
            format!("{name}'s saved conversation {shown} isn't a file."),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(refuse(
            "conversation_missing",
            format!("{name}'s saved conversation isn't at {shown}."),
        )),
        Err(e) => Err(refuse(
            "conversation_unreadable",
            format!("{name}'s saved conversation {shown} can't be read: {e}."),
        )),
    }
}

impl Supervisor {
    /// Holds this supervisor's startup back, and everything else, for the resume it was started for.
    pub(super) fn await_resume(&mut self) -> Result<()> {
        self.opening = Some(Opening::for_resume(&self.state, true)?);
        Ok(())
    }
    fn resume_begun(&self) -> bool {
        self.attempt.is_some() || (self.opening.as_ref()).is_some_and(|o| o.survivor.is_some())
    }
    /// Lets `request` through while a resume holds the kitchen, or says why it has to wait.
    pub(super) fn admit_resuming(&mut self, request: &Request) -> Result<()> {
        if leaves_state_alone(request) || recovers(request) {
            return Ok(());
        }
        let ended = match request {
            Request::Close => Some("closed"),
            Request::Suspend => Some("suspended"),
            _ => None,
        };
        let begun = self.resume_begun();
        if ended.is_none() && (begun || !matches!(request, Request::Open { .. })) {
            bail!(
                "this kitchen's agents are being brought back, and nothing can be changed until the sous has checked in; try again in a minute"
            );
        }
        let fresh = self.opening.as_ref().is_some_and(|o| o.fresh);
        if let Some(code) = ended.filter(|_| begun) {
            let waiting = self.waiting();
            let undone = self.roll_back();
            let said = match &undone {
                Ok(()) => coded(code, format!("The kitchen was {code} meanwhile.")),
                Err(e) => refusal(e),
            };
            answer(waiting, &said);
            undone?;
        }
        self.opening = None;
        if !fresh {
            return Ok(());
        }
        // The request takes over a supervisor that has done none of its startup.
        self.closing = false;
        self.take_kitchen()?;
        if matches!(request, Request::Open { resume: false, .. }) {
            return self.await_open();
        }
        self.start_up()
    }
    fn starting_over(&self) -> bool {
        self.opening.as_ref().is_some_and(|o| o.starts_over)
    }
    fn undoing_change(&self) -> bool {
        self.opening.as_ref().is_some_and(|o| o.undo_change)
    }
    /// Brings the agents back, with `starts_over` the sous on a new conversation. A `starting`
    /// answer that began it is replaced by how it ended.
    pub(super) fn recover(&mut self, starts_over: bool, undo_change: bool) -> Result<Value> {
        match &self.opening {
            Some(opening) if !opening.resumes => {
                let text = "Another kitchen open is starting this kitchen's sous.";
                return Ok(coded("busy", text));
            }
            Some(opening) if self.resume_begun() => {
                if opening.starts_over == starts_over && opening.undo_change == undo_change {
                    return Ok(self.resuming());
                }
                let text = "This kitchen's sous is starting already, for another command.";
                return Ok(coded("busy", text));
            }
            Some(_) => {}
            None => {
                if self.switching_lead() && !self.state.suspended {
                    let text = "The sous is moving to another backend.";
                    if starts_over || undo_change {
                        return Ok(coded("busy", text));
                    }
                    let mut said = coded("starting", text);
                    said["attempt"] = Value::Null;
                    return Ok(said);
                }
                let pending_change = undo_change
                    && self
                        .state
                        .agents
                        .get("sous")
                        .is_some_and(|a| a.cutover.is_some());
                if !pending_change && let Some(answer) = self.lead_up(starts_over)? {
                    return Ok(answer);
                }
                self.drop_attempt()?;
                self.opening = Some(Opening::for_resume(&self.state, false)?);
            }
        }
        if let Some(opening) = &mut self.opening {
            opening.starts_over = starts_over;
            opening.undo_change = undo_change;
        }
        match self.begin_resume() {
            Ok(()) => Ok(self.resuming()),
            Err(e) => {
                let said = self.undo_resume(e);
                match said["error"].as_str() {
                    Some(error) => bail!("{error}"),
                    None => Ok(said),
                }
            }
        }
    }
    /// Whether the next tick restarts the sous, so the process it has now is not to stay.
    fn restart_waits(&mut self, lead: &Agent) -> bool {
        // A move of one that has exited waits for an open --resume instead.
        let changes = lead.cutover.is_some() || lead.moving && lead.handle.alive(&mut *self.host);
        lead.restarting || changes && self.awaits_relaunch(lead)
    }
    fn resuming(&self) -> Value {
        let text = if self.starting_over() {
            "The sous is starting on a new conversation."
        } else {
            "The sous is starting on its saved conversation."
        };
        let mut said = coded("starting", text);
        said["attempt"] = json!(self.attempt.as_ref().map(|a| &a.id));
        said
    }
    /// The answer for a running kitchen whose sous is up. Unless it was to start over, its stopped
    /// cooks follow.
    fn lead_up(&mut self, starts_over: bool) -> Result<Option<Value>> {
        let Some(lead) = self.state.agents.get("sous").cloned() else {
            return Ok(None);
        };
        // While kitchen restarts it, what runs may be the old process, on its way out.
        let relaunching = self.relaunch.as_ref().is_some_and(|r| r.name == "sous");
        if relaunching || self.restart_waits(&lead) {
            let mut said = coded("starting", "Kitchen is restarting the sous.");
            said["attempt"] = Value::Null;
            return Ok(Some(said));
        }
        if !lead.handle.alive(&mut *self.host) {
            return Ok(None);
        }
        if starts_over {
            return Ok(Some(refusal(&still_runs())));
        }
        if !lead.ready {
            let mut said = coded("starting", "The sous is still starting.");
            if let Some(blocked) = &lead.blocked {
                said = coded("start_timed_out", &blocked.reason);
            }
            said["attempt"] = Value::Null;
            return Ok(Some(said));
        }
        if let Err(e) = self.not_held() {
            return Ok(Some(refusal(&e)));
        }
        self.queue_cooks();
        let unreleased = self.state.recovery.as_ref().filter(|r| !r.released);
        let attempt = unreleased.map(|r| r.attempt.clone());
        Ok(Some(self.back("already_running", attempt)))
    }
    fn back(&self, code: &str, attempt: Option<String>) -> Value {
        let mut text = match code {
            "resumed" => "The sous is back with its conversation.",
            "started_over" => {
                "The sous has a new conversation. The old one's record is in archive.jsonl."
            }
            _ => "The sous was still running.",
        }
        .to_owned();
        if let Some(attempt) = &attempt {
            text.push_str(&format!(
                " Waiting work goes out after kitchen start-delivery {attempt}."
            ));
        }
        let mut said = coded(code, text);
        said["attempt"] = json!(attempt);
        said["agent"] = json!("sous");
        said["cooks"] = json!(self.to_resume);
        said
    }
    /// Lines up the stopped cooks. Until each is back it takes no tickets, and no relaunch that was
    /// cut off starts it as well. One this supervisor is relaunching already is left to that.
    fn queue_cooks(&mut self) {
        for a in self.state.agents.values_mut() {
            let relaunching = self.relaunch.as_ref().is_some_and(|r| r.name == a.name);
            let waits = self.to_resume.contains(&a.name) || relaunching;
            if a.name != "sous" && !waits && !a.handle.alive(&mut *self.host) {
                (a.ready, a.restarting) = (false, false);
                self.to_resume.push_back(a.name.clone());
            }
        }
    }

    /// Checks everything, then starts the sous, or goes on with one that is already up.
    fn begin_resume(&mut self) -> Result<()> {
        self.finish_attempt(true)?;
        self.clear_unfinished_open()
            .map_err(|e| refuse("still_exiting", format!("{e:#}")))?;
        self.not_held()?;
        if self.state.run_state == Some(RunState::Closed) {
            return Err(refuse("closed", "This kitchen was closed."));
        }
        let Some(lead) = self.state.agents.get("sous").cloned() else {
            return Err(refuse("nothing_saved", "This kitchen has no saved sous."));
        };
        if self.switching_lead() {
            bail!(
                "the sous's move to another backend wasn't finished; kitchen open --resume finishes it"
            );
        }
        if lead.backend != Backend::Claude {
            if self.starting_over() {
                bail!("kitchen start-over can't start a sous on Codex yet; {OFF_CODEX}");
            }
            if self.undoing_change() {
                bail!(
                    "a sous on Codex has no change to undo; kitchen open --resume brings it back"
                );
            }
            bail!(
                "kitchen resume-only can't bring back a sous on Codex yet; use kitchen open --resume"
            );
        }
        self.no_strangers()?;
        if self.attempt.is_some() {
            return Ok(());
        }
        let survives = lead.handle.alive(&mut *self.host);
        let keeping_original = survives
            && self.undoing_change()
            && lead.cutover.as_ref().is_some_and(|p| {
                p.phase == CutoverPhase::Requested && !p.failed_replacement && lead.ready
            });
        if survives && self.undoing_change() && lead.cutover.is_some() && !keeping_original {
            return Err(refuse(
                "still_exiting",
                "The previous lead process has not exited; nothing was changed.",
            ));
        }
        if keeping_original {
            self.can_start(&lead)?;
        }
        if survives && self.restart_waits(&lead) && !keeping_original {
            return Err(unfinished(&lead));
        }
        if survives && self.starting_over() {
            return Err(still_runs());
        }
        if !survives {
            self.can_start(&lead)?;
        }
        let opening = self.opening.as_mut().context("no resume in progress")?;
        if survives {
            opening.survivor = Some(Instant::now());
        }
        if opening.fresh {
            self.install()?;
        }
        if survives {
            return Ok(());
        }
        self.start_attempt(&lead)
    }
    fn not_held(&self) -> Result<()> {
        if hold::held(&self.home) {
            let text = "This kitchen is stopped by a kitchen hold; lift it first.";
            return Err(refuse("stopped", text));
        }
        Ok(())
    }
    /// Refuses while an agent of this kitchen runs that isn't one of the saved agents still up:
    /// starting beside it could give a conversation two.
    fn no_strangers(&mut self) -> Result<()> {
        let since = Instant::now();
        loop {
            let agents: Vec<_> = (self.state.agents.values())
                .map(|a| (a.execution.clone(), a.handle.clone()))
                .collect();
            let mut known: Vec<_> = agents
                .into_iter()
                .filter(|(_, handle)| handle.alive(&mut *self.host))
                .map(|(execution, _)| execution)
                .collect();
            known.extend(self.attempt.as_ref().map(|a| a.execution.clone()));
            let mut running = platform::agents_of(&self.home)
                .map_err(|e| refuse("survivor_unknown", format!("{e:#}")))?;
            running.retain(|(_, execution)| !known.contains(execution));
            let Some((pid, _)) = running.first() else {
                return Ok(());
            };
            if since.elapsed() >= LEAVING {
                let text = format!(
                    "An agent of this kitchen is still running (pid {pid}), and kitchen can't tell which one it is."
                );
                return Err(refuse("survivor_unknown", text));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    /// A recoverable mutation must verify the source it could roll back to first.
    pub(super) fn can_change_safely(&self) -> Result<()> {
        if self.switching_lead() {
            bail!("the sous is moving to another backend; try again once it has");
        }
        let lead = self
            .state
            .agents
            .get("sous")
            .context("the sous is not running")?;
        if lead.backend == Backend::Codex {
            // Its model changes with one save and no restart, which leaves nothing to roll back.
            return Ok(());
        }
        self.can_start(&original_lead(lead)?)
    }

    /// Whether Claude agent `a` can start on the login it had, and on its conversation unless it
    /// starts over.
    fn can_start(&self, a: &Agent) -> Result<()> {
        let a = &self.as_started(a)?;
        folder(a)?;
        if !self.starting_over() {
            conversation(a)?;
        }
        claude::installed().map_err(|e| refuse("runtime_missing", format!("{e:#}")))?;
        self.same_login(a)
    }
    /// `a` as this recovery starts it. Starting over drops an unfinished change of its login.
    fn as_started(&self, a: &Agent) -> Result<Agent> {
        if self.undoing_change() && a.name == "sous" {
            original_lead(a)
        } else if self.starting_over() {
            Ok(unchanged(a))
        } else {
            Ok(a.clone())
        }
    }
    /// Checks the login `a` starts on. One that starts over needs no proof of whose conversation it
    /// opens, so it starts wherever kitchen open --resume would.
    fn same_login(&self, a: &Agent) -> Result<()> {
        let starts_over = self.starting_over();
        let a = &self.as_started(a)?;
        let unknown = |text: String| refuse("binding_unknown", text);
        let name = &a.name;
        if moved(a) || a.cutover.is_some() {
            return Err(unfinished(a));
        }
        if !starts_over && !login_confirmed(a) {
            return Err(unknown(format!(
                "Kitchen doesn't know which account {name} ran on. Start it with kitchen open --resume, then run kitchen confirm-account {name}."
            )));
        }
        let endpoint = a.binding.as_ref().is_some_and(|b| b.endpoint);
        if endpoint && !crate::binding::has_endpoint() {
            return Err(unknown(format!(
                "{name} was hired with an API address of its own ({}), which kitchen doesn't save. Run kitchen {} where it is set.",
                crate::binding::ENDPOINT_VARS.join(" or "),
                if starts_over {
                    "start-over"
                } else {
                    "open --resume"
                }
            )));
        }
        match claude::check_binding(&self.home, a, &a.account, false, self.login) {
            Err(e) if !e.is::<Refusal>() => Err(unknown(format!("{e:#}"))),
            checked => checked.map(drop),
        }
    }

    /// Writes down that a process is about to start in place of `old`, before it does.
    pub(super) fn record_attempt(
        &mut self,
        old: &Agent,
        execution: &str,
        permissions: Permissions,
    ) -> Result<()> {
        self.finish_attempt(false)?;
        let attempt = Attempt {
            id: uuid::Uuid::new_v4().to_string(),
            agent: old.name.clone(),
            replaces: old.execution.clone(),
            execution: execution.into(),
            began: crate::pause::now(),
            handle: Handle::Starting,
            process: None,
            permissions,
            starts_over: self.starting_over(),
            undo_change: self.undoing_change() && old.name == "sous",
            ending: false,
            looked: None,
        };
        write(&self.home, &attempt)?;
        self.attempt = Some(attempt);
        reached(&self.home, &old.name, "written");
        Ok(())
    }
    /// Starts Claude agent `old` as an attempt.
    fn start_attempt(&mut self, old: &Agent) -> Result<()> {
        let mut a = self.as_started(old)?;
        if self.undoing_change() && a.name == "sous" && a.model.is_none() {
            // Resume must not inherit a model the failed replacement selected.
            a.model = Some("default".into());
        }
        a.execution = uuid::Uuid::new_v4().to_string();
        a.permissions = settings::for_kitchen(&self.home)?.permissions;
        if a.role != "sous" {
            claude::write_role(&self.home, &a.role)?;
        }
        let launch = (self.claude).launch(&self.home, &a, !self.starting_over())?;
        self.record_attempt(old, &a.execution, a.permissions)?;
        let handle = Handle::Hosted(self.host.start(&launch)?);
        reached(&self.home, &old.name, "started");
        let attempt = self.attempt.as_mut().context("no attempt in progress")?;
        attempt.process = handle.process(&*self.host);
        attempt.handle = handle;
        write(&self.home, attempt)?;
        reached(&self.home, &old.name, "recorded");
        Ok(())
    }
    /// Whether the attempt's process has opened its conversation and can take tickets. An
    /// error says why it never will.
    fn checked_in(&mut self) -> Result<bool> {
        let attempt = self.attempt.clone().context("no attempt in progress")?;
        let name = &attempt.agent;
        let saved = self.state.agents.get(name).context("no such agent")?;
        let session = if attempt.starts_over {
            Some(attempt.execution.as_str())
        } else {
            saved.session.as_deref()
        };
        let mut opened = false;
        for (_, event) in self.waiting_events()? {
            if event["execution"] != attempt.execution
                || event["payload"]["hook_event_name"] != "SessionStart"
            {
                continue;
            }
            // A copy of the conversation is kept as one when the attempt is saved.
            let copied = !attempt.starts_over
                && !attempt.undo_change
                && event["payload"]["source"] == "fork"
                && event["payload"]["transcript_path"].is_string();
            if event["payload"]["session_id"].as_str() != session && !copied {
                let text = format!(
                    "Claude opened another conversation than the one kitchen started {name} on."
                );
                return Err(refuse("conversation_missing", text));
            }
            opened = true;
        }
        let ready = opened && claude::ready_in(&self.home, &attempt.execution);
        let look = (attempt.looked).is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
        if ready || look {
            if let Some(attempt) = &mut self.attempt {
                attempt.looked = Some(Instant::now());
            }
            if !attempt.handle.alive(&mut *self.host) {
                let text = format!("{name}'s Claude exited before it checked in.");
                return Err(refuse("start_timed_out", text));
            }
        }
        let wait = wait_seconds();
        if !ready && crate::pause::now().saturating_sub(attempt.began) >= wait {
            return Err(refuse(
                "start_timed_out",
                format!(
                    "{name}'s Claude didn't check in on its conversation within {wait} seconds. It may have been waiting at a popup, or its version is older than kitchen needs."
                ),
            ));
        }
        Ok(ready)
    }
    /// The same for a sous that outlived its supervisor, which is never stopped.
    fn survivor_ready(&mut self, since: Instant) -> Result<bool> {
        let lead = self.state.agents.get("sous").context("the sous is gone")?;
        let ready = claude::mod_ready(&self.home, lead);
        let look = (self.last_liveness).is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
        if ready || look {
            self.last_liveness = Some(Instant::now());
            if !lead.handle.alive(&mut *self.host) {
                let text = "The sous was still running, but exited before kitchen took it back.";
                return Err(refuse("start_timed_out", text));
            }
        }
        if !ready && since.elapsed() >= Duration::from_secs(wait_seconds()) {
            let text = "The sous is running but can't take tickets; it may be waiting at a popup. Kitchen left it as it is.";
            return Err(refuse("start_timed_out", text));
        }
        Ok(ready)
    }
    /// One step of waiting for the sous. Nothing else runs meanwhile.
    pub(super) fn tick_resume(&mut self) -> Result<()> {
        let opening = self.opening.as_ref().context("no resume in progress")?;
        let ready = match opening.survivor {
            _ if self.attempt.is_some() => self.checked_in(),
            Some(since) => self.survivor_ready(since),
            None => {
                // Whoever started this supervisor never asked for the resume.
                self.closing = opening.since.elapsed() >= Duration::from_secs(opening::WAIT);
                return Ok(());
            }
        };
        if matches!(ready, Ok(false)) {
            return Ok(());
        }
        let waiting = self.waiting();
        let said = match ready.and_then(|_| self.commit_resume()) {
            Ok(said) => said,
            Err(e) => self.undo_resume(e),
        };
        answer(waiting, &said);
        Ok(())
    }
    /// Goes back to how the kitchen was saved, and gives the answer for the resume that failed.
    fn undo_resume(&mut self, error: anyhow::Error) -> Value {
        eprintln!("resume-only: {error:#}");
        match self.roll_back() {
            Ok(()) => refusal(&error),
            Err(e) => {
                eprintln!("resume-only: {e:#}");
                refusal(&e)
            }
        }
    }
    fn commit_resume(&mut self) -> Result<Value> {
        let attempt = self.attempt.clone();
        let saved = self.save_resumed();
        if saved.is_err() {
            self.attempt = attempt;
        }
        saved
    }
    /// Saves the sous, the sorted tickets and the attempt in one write. Until then nothing is
    /// replaced, and from then on only the attempt's release hands out work.
    fn save_resumed(&mut self) -> Result<Value> {
        self.not_held()?;
        if self.attempt.is_some() {
            // Someone may have signed in as somebody else since it started.
            self.same_login(&self.state.agents["sous"])?;
        }
        if self.attempt.is_none() && self.undoing_change() {
            self.can_start(&self.state.agents["sous"])?;
        }
        let opening = self.opening.as_mut().context("no resume in progress")?;
        opening.committing = true;
        let fresh = opening.fresh;
        // Old replacement events must not finish the rejected change while committing
        // recovery. Its original binding is restored before the first event drain.
        let restored = self
            .attempt
            .clone()
            .filter(|a| a.undo_change)
            .map(|a| self.replace_with(&a))
            .transpose()?;
        if self.attempt.is_none() && self.undoing_change() {
            let lead = original_lead(&self.state.agents["sous"])?;
            self.state.agents.insert("sous".into(), lead);
        }
        if fresh {
            self.start_up()?;
        } else {
            self.drain_events()?;
        }
        let (code, id, old) = match self.attempt.take() {
            Some(attempt) => {
                let old = match restored {
                    Some(old) => old,
                    None => self.replace_with(&attempt)?,
                };
                if attempt.starts_over {
                    // Written before the save, so that none can lose the old one's only record.
                    self.archive_agent(&old)?;
                }
                // Its own check-in, held back until now.
                self.drain_events()?;
                let code = if attempt.starts_over {
                    "started_over"
                } else {
                    "resumed"
                };
                (code, attempt.id, Some(old))
            }
            None => ("already_running", uuid::Uuid::new_v4().to_string(), None),
        };
        let lead = self.state.agents["sous"].clone();
        if old.is_none() && self.restart_waits(&lead) {
            // The end of the turn it was waiting for was among the events.
            return Err(unfinished(&lead));
        }
        if !lead.ready || !lead.handle.alive(&mut *self.host) {
            let text = "The sous was ready, but has stopped since.";
            return Err(refuse("start_timed_out", text));
        }
        self.state.recovery = Some(crate::state::Recovery {
            attempt: id.clone(),
            released: false,
        });
        self.state.suspended = false;
        self.state.run_state = Some(RunState::Running);
        self.queue_cooks();
        reached(&self.home, "sous", "saving");
        let opening = self.opening.take().context("no resume in progress")?;
        if let Err(e) = self.save() {
            self.opening = Some(opening);
            self.to_resume.clear();
            return Err(e);
        }
        reached(&self.home, "sous", "saved");
        for path in opening.taken.iter().chain([&self.home.join(FILE)]) {
            if let Err(e) = remove(path) {
                eprintln!("{e:#}");
            }
        }
        let mut said = self.back(code, Some(id));
        if let Some(old) = &old {
            claude::retire(&self.home, old);
            if code == "started_over" {
                said["replaced"] = json!({"session": old.session, "transcript": old.transcript});
                let tickets = self.state.tickets.iter();
                let uncertain =
                    tickets.filter(|t| self.state.standing(t) == attempt::Standing::Uncertain);
                said["uncertain"] = uncertain.map(hold::named).collect();
            }
        }
        Ok(said)
    }
    /// Puts the attempt's process in place of the saved agent, whose turn has ended, and returns
    /// the agent as it was.
    fn replace_with(&mut self, attempt: &Attempt) -> Result<Agent> {
        let name = &attempt.agent;
        self.settle(name, "agent restarted; the interrupted turn was not resent");
        let a = self.state.agents.get_mut(name).unwrap();
        let old = a.clone();
        a.execution = attempt.execution.clone();
        a.handle = attempt.handle.clone();
        a.permissions = attempt.permissions;
        a.startup_deadline = Some(crate::pause::now() + opening::WAIT);
        (a.ready, a.busy, a.blocked, a.restarting) = (false, false, None, false);
        a.copy = None;
        (a.prompt, a.ticket_prompt, a.active, a.released) = (None, None, None, None);
        if attempt.undo_change {
            *a = original_lead(a)?;
        }
        if attempt.starts_over {
            *a = unchanged(a);
            a.session = Some(attempt.execution.clone());
            (a.transcript, a.context, a.last_observed_turn) = (None, None, None);
            (a.paused, a.reported_turns, a.imported) = (None, None, false);
        }
        if name == "sous" {
            let unread = (self.state.reports.iter_mut()).filter(|r| !r.acknowledged);
            unread.for_each(|r| r.sent_to = None);
        }
        Ok(old)
    }

    /// Deals with an attempt an earlier supervisor was cut off in. With `go_on`, a sous still
    /// starting becomes this supervisor's to wait for, if it is on the conversation that was asked
    /// for; any other process of one is stopped.
    pub(super) fn finish_attempt(&mut self, go_on: bool) -> Result<()> {
        let Some(attempt) = read(&self.home)? else {
            return Ok(());
        };
        let saved = |a: &Agent| a.execution == attempt.execution;
        if self.state.agents.values().any(saved) {
            return remove(&self.home.join(FILE));
        }
        if go_on
            && attempt.agent == "sous"
            && attempt.starts_over == self.starting_over()
            && attempt.undo_change == self.undoing_change()
            && !attempt.ending
            && attempt.handle.alive(&mut *self.host)
        {
            self.attempt = Some(attempt);
            return Ok(());
        }
        self.stop_attempt(attempt)
    }
    /// Stops what an attempt started. Its file stays until the exit is confirmed, and nothing else
    /// starts meanwhile.
    pub(super) fn stop_attempt(&mut self, mut attempt: Attempt) -> Result<()> {
        attempt.ending = true;
        write(&self.home, &attempt)?;
        reached(&self.home, &attempt.agent, "ending");
        let name = &attempt.agent;
        let still = |why: String| {
            let text = format!("{name}'s last start hasn't ended yet: {why}.");
            refuse("still_exiting", text)
        };
        // Claude can run as a copy that the recorded process started, and outlive it. Every command
        // that starts an agent names it, so one cut off before it was recorded is found as well.
        let list = || {
            let found = match attempt.process {
                None => platform::naming(&attempt.execution),
                Some(_) => platform::running_as(&self.home, &attempt.execution),
            };
            found.map_err(|e| still(format!("{e:#}")))
        };
        let mut processes: Vec<_> = attempt.process.iter().cloned().collect();
        processes.extend(list()?);
        let stopped = attempt.handle.stop(&mut *self.host);
        let mut stops = 0;
        while !processes.is_empty() {
            if stops == STOPS {
                return Err(still("it keeps starting again".into()));
            }
            stops += 1;
            processes.iter().for_each(platform::Process::stop);
            let stopping: Vec<_> = processes.into_iter().map(|p| (name.clone(), p)).collect();
            let mut running = wait_for_exit(&stopping);
            if !running.is_empty() && !unkillable(&self.home) {
                // It holds no work yet, and a suspend or a close shouldn't fail because it is slow.
                let left = stopping.iter().filter(|(_, p)| p.alive());
                left.for_each(|(_, p)| platform::kill(p.pid));
                running = wait_for_exit(&stopping);
            }
            if !running.is_empty() {
                return Err(still(running.join("; ")));
            }
            // One can have started a copy after it was listed, and before it exited.
            processes = list()?;
        }
        if let Err(e) = stopped
            && attempt.handle.alive(&mut *self.host)
        {
            return Err(still(format!("{e:#}")));
        }
        claude::retire_execution(&self.home, &attempt.execution);
        remove(&self.home.join(FILE))
    }
    /// Gives up on the cooks still to follow, and stops the one that is starting.
    pub(super) fn drop_attempt(&mut self) -> Result<()> {
        self.attempt = None;
        self.finish_attempt(false)?;
        self.to_resume.clear();
        Ok(())
    }

    /// Whether cook `name` is still to be brought back, so nothing else may act on its exit.
    pub(super) fn resumes_later(&self, name: &str) -> bool {
        self.to_resume.iter().any(|n| n == name)
    }
    /// One step of bringing the cooks back. One that can't be keeps its record and its tickets.
    pub(super) fn resume_cooks(&mut self) -> Result<()> {
        let Some(name) = self.to_resume.front().cloned() else {
            return Ok(());
        };
        let clocked_out = |t: &Attempt| {
            let cook = self.state.agents.get(&t.agent);
            cook.is_none_or(|a| a.execution != t.replaces)
        };
        if self.attempt.as_ref().is_some_and(clocked_out) {
            // Clocked out or hired again meanwhile, so there is nobody to bring back.
            self.to_resume.pop_front();
            self.attempt = None;
            return self.finish_attempt(false).or_else(|e| {
                eprintln!("{e:#}");
                Ok(())
            });
        }
        let step = if self.attempt.is_some() {
            self.checked_in().and_then(|ready| {
                if ready {
                    self.same_login(&self.state.agents[&name])?;
                }
                Ok(ready)
            })
        } else if hold::held(&self.home) {
            return Ok(());
        } else {
            self.begin_cook(&name)
        };
        if matches!(step, Ok(false)) {
            return Ok(());
        }
        if step.is_ok() && self.attempt.is_some() {
            // Failing to save ends the supervisor, and the next start stops the attempt.
            self.commit_cook()?;
        }
        let stopped = match self.attempt.take() {
            Some(attempt) => self.stop_attempt(attempt),
            None => Ok(()),
        };
        self.to_resume.pop_front();
        if let Err(e) = step.and(stopped) {
            let why = match e.downcast_ref::<Refusal>() {
                Some(refusal) => refusal.text.clone(),
                None => format!("{e:#}"),
            };
            let text = format!(
                "Kitchen could not bring back cook {name}: {why} Its record and tickets are kept. Run kitchen resume-only to try again."
            );
            let key = format!("resume-only:{}", uuid::Uuid::new_v4());
            self.state.untracked(&name, key, text, "warning");
            self.save()?;
        }
        Ok(())
    }
    /// Starts cook `name`, and says whether it is already back.
    fn begin_cook(&mut self, name: &str) -> Result<bool> {
        let Some(cook) = self.state.agents.get(name).cloned() else {
            return Ok(true);
        };
        if cook.handle.alive(&mut *self.host) {
            return Ok(true);
        }
        if cook.backend == Backend::Claude {
            self.can_start(&cook)?;
            self.start_attempt(&cook)?;
            return Ok(false);
        }
        if cook.backend == Backend::Codex && cook.binding.is_none() {
            let text = format!("Kitchen doesn't know which account {name} ran on.");
            return Err(refuse("binding_unknown", text));
        }
        // Codex opens the saved thread, or refuses, before anything is started.
        self.resume_checked(name, None, None, true)?;
        Ok(true)
    }
    fn commit_cook(&mut self) -> Result<()> {
        let attempt = self.attempt.clone().context("no attempt in progress")?;
        let old = self.replace_with(&attempt)?;
        self.save()?;
        reached(&self.home, &attempt.agent, "saved");
        self.end_attempt()?;
        claude::retire(&self.home, &old);
        Ok(())
    }
    /// The attempt's process is saved as its agent.
    pub(super) fn end_attempt(&mut self) -> Result<()> {
        self.attempt = None;
        remove(&self.home.join(FILE))
    }
}
