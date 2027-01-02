use crate::{
    agy,
    attempt::{self, EndedBy, Outcome, Reply, Standing},
    claude, codex, hermes, hold, platform,
    protocol::{self, Request},
    schedule::{self, Schedule},
    session::{Adapter, Backend, Handle, Host, Lifecycle, Living, Taken},
    settings::{self, Permissions},
    state::{
        Agent, BlockKind, Copied, CutoverPhase, LeadCutover, LifecycleKind, RunState, RunsOn,
        State, SupervisorIdentity, Ticket, short,
    },
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    time::Duration,
};

mod codex_mail;
mod lead_switch;
pub mod opening;
pub mod recovery;

const CUTOVER_NOTICE_SENDER: &str = "kitchen-supervisor";

/// Seconds since kitchen posted the agent's Claude ticket, once it has waited unclaimed longer
/// than `claude::UNCONFIRMED`.
fn delivering_seconds(home: &Path, state: &State, a: &Agent) -> Option<u64> {
    let t = state.tickets.iter().find(|t| t.is_posted_to(a))?;
    if a.backend != Backend::Claude {
        return None;
    }
    let age = claude::posted_for(home, a, &t.delivery_key())?;
    (age > claude::UNCONFIRMED).then_some(age.as_secs())
}

/// Puts the agent's Claude ticket back in the queue if there is proof its session never took it;
/// true if it did. A post is withdrawn first, so the ticket can't also run from the mailbox.
fn requeue_unclaimed(home: &Path, a: &mut Agent, tickets: &mut [Ticket]) -> bool {
    let posted = |t: &&mut Ticket| a.backend == Backend::Claude && t.is_posted_to(a);
    let Some(t) = tickets.iter_mut().find(posted) else {
        return false;
    };
    let key = t.delivery_key();
    let refused = matches!(
        claude::pickup(home, a, &key),
        claude::Pickup::NotSubmitted(_)
    );
    if !refused && !claude::withdraw(home, a, &key) {
        return false;
    }
    t.wait_again(if refused {
        Outcome::NotSubmitted
    } else {
        Outcome::Withdrawn
    });
    a.active = None;
    if a.is_stalled() {
        a.blocked = None;
    }
    true
}

pub struct Supervisor {
    pub home: PathBuf,
    pub state: State,
    host: Box<dyn Host>,
    closing: bool,
    last_liveness: Option<std::time::Instant>,
    /// Whether Claude is installed and signed in, so a relaunch can start; tests replace it.
    login: fn() -> Result<()>,
    relaunch: Option<Relaunch>,
    /// Agents `kitchen restart` was asked for while their unseen turn may still run: by name, their
    /// execution and that turn. Not saved: a supervisor that dies first leaves them held, to ask again.
    asked: HashMap<String, (String, String)>,
    claude: claude::Claude,
    codex: codex::Runtime,
    agy: agy::Agy,
    hermes: hermes::Hermes,
    changes: Changes,
    /// Command schedules' runs in progress, by schedule name.
    runs: HashMap<String, schedule::Run>,
    /// When finished work was last moved out of the saved state; `None` until the first tick.
    last_prune: Option<std::time::Instant>,
    /// A plain open in progress, while nothing is saved.
    opening: Option<opening::Opening>,
    lead: lead_switch::Progress,
    /// The process `kitchen resume-only` has started for an agent and not saved yet.
    attempt: Option<recovery::Attempt>,
    /// The cooks it still has to bring back, the one it is on first.
    to_resume: VecDeque<String>,
}
/// How often a running supervisor moves finished work out of the saved state.
const PRUNE_EVERY: Duration = Duration::from_secs(600);
/// A relaunch on the delivery mod in progress. Its slow steps are polled from tick to tick, so the
/// supervisor keeps answering requests meanwhile.
struct Relaunch {
    name: String,
    execution: String,
    process: Option<platform::Process>,
    /// The login check, run on its own thread while the old session still runs.
    login: Option<std::thread::JoinHandle<Result<claude::Checked>>>,
    /// What that check found, for the launch that follows.
    checked: Option<claude::Checked>,
    /// The account that check is for.
    account: Option<String>,
    /// When the old session was stopped; it is resumed once its process has exited, which is
    /// forced after 10 seconds.
    since: std::time::Instant,
}
/// What `status --since` counts as changed: each ticket and report as the last status read saw it,
/// with the read that first saw it that way. Tickets and reports are appended, and a prune takes
/// the same ones out of both lists, so an index names the same one between reads. Kept in memory
/// only: each supervisor run has its own
/// epoch, so a cursor from an earlier run is refused rather than trusted against a state it
/// never saw.
#[derive(Default)]
struct Changes {
    epoch: String,
    /// The last read; every read from 1 up to it has given out its cursor or could have.
    seq: u64,
    tickets: Vec<(u64, Ticket)>,
    reports: Vec<(u64, crate::state::Report)>,
    lifecycle: Vec<(u64, crate::state::LifecycleRecord)>,
    /// Each report's shown ID length, which grows when a later report shares its prefix.
    shown: Vec<usize>,
}
impl Changes {
    fn observe(&mut self, state: &State) {
        fn diff<T: Clone + PartialEq>(seen: &mut Vec<(u64, T)>, now: &[T], seq: u64) -> bool {
            seen.truncate(now.len());
            let mut changed = false;
            for (i, item) in now.iter().enumerate() {
                match seen.get_mut(i) {
                    Some((_, old)) if old == item => continue,
                    Some(slot) => *slot = (seq, item.clone()),
                    None => seen.push((seq, item.clone())),
                }
                changed = true;
            }
            changed
        }
        let next = self.seq + 1;
        let mut changed = diff(&mut self.tickets, &state.tickets, next);
        changed |= diff(&mut self.reports, &state.reports, next);
        changed |= diff(&mut self.lifecycle, &state.lifecycle, next);
        let shown = crate::state::shown_ids(&state.reports);
        let shown: Vec<_> = shown.iter().map(|id| id.len()).collect();
        for (i, len) in shown.iter().enumerate() {
            if self.shown.get(i).is_some_and(|old| old != len) {
                self.reports[i].0 = next;
                changed = true;
            }
        }
        self.shown = shown;
        // The first read counts even with nothing to see, so no cursor names the time before it.
        if changed || self.seq == 0 {
            self.seq = next;
        }
    }
    /// Drops what a prune took out of the state, so the indexes still line up. Anything appended
    /// since the last read is not seen yet, and has no entry to drop.
    fn retain(&mut self, pruned: &crate::state::Pruned) {
        fn keep<T>(seen: &mut Vec<T>, kept: &[bool]) {
            let mut kept = kept.iter();
            seen.retain(|_| kept.next().copied().unwrap_or(true));
        }
        keep(&mut self.tickets, &pruned.kept_tickets);
        keep(&mut self.reports, &pruned.kept_reports);
        keep(&mut self.shown, &pruned.kept_reports);
    }
    /// The read a cursor names, refused unless this run gave it out.
    fn after(&self, cursor: &str, kitchen: &str) -> Result<u64> {
        cursor
            .split_once('.')
            .filter(|(epoch, _)| *epoch == self.epoch)
            .and_then(|(_, seq)| seq.parse().ok())
            .filter(|seq| (1..=self.seq).contains(seq))
            .with_context(|| format!("Invalid status cursor {cursor}. Run `kitchen --kitchen-id {kitchen} status --full` and pass the new cursor to `--since`."))
    }
}
fn cant_restart(name: &str, e: &anyhow::Error) -> String {
    format!(
        "{name}'s Claude started before kitchen's delivery mod, and kitchen left it running because it can't restart it: {e:#}. {LOAD_MOD}"
    )
}
/// Whether a `kitchen restart` was asked for this session with its unseen turn as it is now: a turn
/// released since isn't the one someone chose to end.
fn is_for((execution, turn): &(String, String), a: &Agent) -> bool {
    a.execution == *execution && a.released.as_ref() == Some(turn)
}
/// Typed into an open dialog, its Enter would answer that instead.
const LOAD_MOD: &str = "Once kitchen peek shows no dialog open in it, run /reload-plugins there so it can take tickets.";
/// An account as people read it; none is the user's own login.
fn login_name(account: &Option<String>) -> &str {
    account.as_deref().unwrap_or("your own login")
}
/// The account an agent's next launch uses.
fn target(a: &Agent) -> &Option<String> {
    a.cutover.as_ref().map_or(&a.account, |p| &p.account)
}
/// Whether kitchen knows who the agent's account is, so it can refuse to start it on another.
fn login_confirmed(a: &Agent) -> bool {
    a.binding.as_ref().is_some_and(|b| b.who.is_some())
}
fn public_agent(a: &Agent) -> Agent {
    let mut a = Agent {
        overlay: Value::Null,
        binding: None,
        ..a.clone()
    };
    if let Some(plan) = &mut a.cutover {
        plan.binding = None;
    }
    a
}
/// An agent's state for `status`, where a stopped cook in `returning` is on its way back.
fn state_of(a: &Agent, alive: bool, returning: &VecDeque<String>) -> &'static str {
    if returning.contains(&a.name) {
        return "starting";
    }
    a.state(alive)
}
/// The key of the one report that the Claude of `execution` exited.
fn exit_key(execution: &str) -> String {
    format!("{execution}:stalled")
}
/// The key a report has in the mailbox of the sous's conversation.
fn report_key(id: &str, sous: &Agent) -> String {
    format!("report-{id}-{}", sous.conversation())
}
/// Whether a move chose the account its next launch uses.
fn moved(a: &Agent) -> bool {
    a.moving || a.carry || *target(a) != a.account
}
/// How to leave a sous on Codex behind. Moving it takes a running kitchen, which even a resume that
/// fails leaves.
const OFF_CODEX: &str = "to move the sous to Claude on a new conversation, run kitchen open --resume and then, even if that fails, kitchen lead-model --backend claude";
const LOST_LEAD: &str = "the sous's saved conversation can't be opened: its transcript file is missing. The saved kitchen is kept. If the file is on a disk that isn't connected, connect it and try again; kitchen start-over starts a new conversation instead and keeps a record of the old one.";
fn restart_failed(name: &str, e: &anyhow::Error) -> String {
    format!(
        "{name}'s Claude was stopped to restart it on kitchen's delivery mod, but the restart failed: {e:#}. Run kitchen open --resume to start it again with its conversation."
    )
}
fn move_failed(a: &Agent, e: &anyhow::Error) -> String {
    format!(
        "{}'s move to {} failed after its Claude was stopped: {e:#}. Run kitchen open --resume to start it there with its conversation.",
        a.name,
        login_name(&a.account)
    )
}
/// The one place core picks a backend.
fn adapter<'a>(
    claude: &'a mut claude::Claude,
    codex: &'a mut codex::Runtime,
    agy: &'a mut agy::Agy,
    hermes: &'a mut hermes::Hermes,
    backend: Backend,
) -> &'a mut dyn Adapter {
    match backend {
        Backend::Claude => claude,
        Backend::Codex => codex,
        Backend::Agy => agy,
        Backend::Hermes => hermes,
    }
}
/// Kitchen `home`'s saved state, or a new kitchen's empty one.
pub fn load(home: &Path) -> Result<State> {
    let path = home.join("state.json");
    if !path.exists() {
        return Ok(State::default());
    }
    let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    protocol::read_state(
        serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?,
        &format!("state file {}", path.display()),
    )
}
/// Kitchen's own message to the sous about a restart or a move, which goes ahead of its tickets.
fn is_continuation(t: &Ticket) -> bool {
    t.notice && t.from.as_deref() == Some(CUTOVER_NOTICE_SENDER)
}
/// A new agent that hasn't started, in a conversation of its own.
fn new_agent(name: &str, role: &str, cwd: PathBuf, profile: Profile) -> Result<Agent> {
    let Profile {
        backend,
        model,
        effort,
        provider,
        permissions,
        account,
        record_lifecycle: _,
    } = profile;
    let execution = uuid::Uuid::new_v4().to_string();
    Ok(Agent {
        name: name.into(),
        role: role.into(),
        cwd,
        execution: execution.clone(),
        backend,
        model: backend.model(model.as_deref())?,
        effort: backend.effort(effort.as_deref()),
        provider,
        permissions,
        handle: Handle::Starting,
        ready: false,
        startup_deadline: Some(crate::pause::now() + 30),
        blocked: None,
        busy: false,
        prompt: None,
        active: None,
        paused: None,
        ticket_prompt: None,
        session: Some(execution.clone()),
        last_observed_turn: None,
        released: None,
        context: None,
        transcript: None,
        imported: false,
        reported_turns: None,
        moving: false,
        moving_from: None,
        restarting: false,
        carry: false,
        cutover: None,
        copy: None,
        overlay: Value::Null,
        account,
        binding: None,
    })
}
/// Ends a released ticket's report when Codex didn't confirm the stop.
const CODEX_RUNS: &str = "; its Codex turn, or a command that ran in it, may still be running";
impl Supervisor {
    pub fn new(home: PathBuf, host: Box<dyn Host>) -> Result<Self> {
        fs::create_dir_all(home.join("events"))?;
        // Saved state can hold secrets from .kitchen.json.
        fs::set_permissions(&home, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;

        fs::create_dir_all(home.join("notes"))?;
        let mut state = load(&home)?;
        // Its file may have come after the last supervisor went.
        for a in state.agents.values_mut() {
            a.keep_copy();
        }
        Ok(Self {
            home,
            state,
            host,
            closing: false,
            last_liveness: None,
            login: claude::check_login,
            relaunch: None,
            asked: HashMap::new(),
            claude: claude::Claude,
            codex: codex::Runtime::default(),
            agy: agy::Agy::default(),
            hermes: hermes::Hermes::default(),
            runs: HashMap::new(),
            last_prune: None,
            opening: None,
            lead: lead_switch::Progress::default(),
            attempt: None,
            to_resume: VecDeque::new(),
            changes: Changes {
                epoch: crate::state::short_id(),
                ..Changes::default()
            },
        })
    }
    fn unknown_agent(&self, name: &str) -> String {
        format!(
            "unknown cook {name}; available: {}. Use kitchen hire NAME --role ROLE",
            self.state
                .agents
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
    /// Takes a cook off the roster and records its departure; the sous isn't a roster cook.
    fn remove_agent(&mut self, name: &str) -> Agent {
        let agent = self
            .state
            .agents
            .remove(name)
            .expect("removed cook is on the roster");
        if name != "sous" {
            self.state
                .record_lifecycle(&agent, LifecycleKind::ClockedOut, "clocked_out");
        }
        agent
    }
    /// Saves the state, except during a plain open, which saves once it has succeeded.
    fn save(&self) -> Result<()> {
        if self.opening.is_some() {
            return Ok(());
        }
        platform::atomic(
            &self.home.join("state.json"),
            &serde_json::to_vec_pretty(&protocol::stamp_state(&self.state)?)?,
        )
    }
    /// Moves read reports and finished tickets past their retention into `archive.jsonl`, one JSON
    /// line each, and saves the smaller state. The archive is written before anything leaves the
    /// state, so a failed write loses nothing.
    fn prune_state(&mut self, now: u64) -> Result<()> {
        let plan = self.state.prunable(now);
        let gone = |kept: &[bool], i: usize| !kept[i];
        let mut lines = Vec::new();
        for (i, t) in self.state.tickets.iter().enumerate() {
            if gone(&plan.kept_tickets, i) {
                serde_json::to_writer(&mut lines, &json!({"archived_at": now, "ticket": t}))?;
                lines.push(b'\n');
            }
        }
        for (i, r) in self.state.reports.iter().enumerate() {
            if gone(&plan.kept_reports, i) {
                serde_json::to_writer(&mut lines, &json!({"archived_at": now, "report": r}))?;
                lines.push(b'\n');
            }
        }
        if lines.is_empty() {
            return Ok(());
        }
        self.archive(&lines)?;
        let pruned = self.state.prune(now);
        self.changes.retain(&pruned);
        self.save()
    }
    fn archive(&self, lines: &[u8]) -> Result<()> {
        let path = self.home.join("archive.jsonl");
        let mut archive = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        std::io::Write::write_all(&mut archive, lines)
            .and_then(|()| archive.sync_data())
            .with_context(|| format!("writing to {}", path.display()))
    }
    /// Keeps a record of an agent whose conversation is about to be replaced.
    fn archive_agent(&self, agent: &Agent) -> Result<()> {
        let record = json!({"archived_at": crate::pause::now(), "agent": public_agent(agent)});
        self.archive(format!("{record}\n").as_bytes())
    }
    fn attach_command(&mut self) -> Option<String> {
        self.host.attach_kitchen().ok().map(|args| {
            args.iter()
                .map(|a| crate::platform::quote(a))
                .collect::<Vec<_>>()
                .join(" ")
        })
    }
    /// Every running agent, for a pass over all of them.
    fn living(&mut self) -> Option<Living> {
        let mut agents = self.state.agents.values();
        if !agents.any(|a| matches!(a.handle, Handle::Hosted(_))) {
            return None;
        }
        self.host.living()
    }
    /// The full status, with only the tickets and reports whose index the filters keep, and with
    /// `cursor` the cursor for a later `status --since`.
    fn full(
        &mut self,
        cursor: bool,
        ticket: impl Fn(usize) -> bool,
        report: impl Fn(usize) -> bool,
        lifecycle: impl Fn(usize) -> bool,
    ) -> Result<Value> {
        let attach = self.attach_command();
        let living = self.living();
        let (all, reports) = (&self.state.tickets, &self.state.reports);
        let shown = crate::state::shown_ids(reports);
        let tickets: Vec<_> = (0..all.len())
            .filter(|i| ticket(*i))
            .map(|i| {
                let mut ticket = all[i].public();
                ticket["full_id"] = json!(all[i].id);
                ticket["standing"] = json!(self.state.standing(&all[i]));
                ticket
            })
            .collect();
        let reports: Vec<_> = (0..reports.len())
            .filter(|i| report(*i))
            .map(|i| {
                let mut report = reports[i].public(shown[i]);
                report["full_id"] = json!(reports[i].id);
                report
            })
            .collect();
        let lifecycle: Vec<_> = self
            .state
            .lifecycle
            .iter()
            .enumerate()
            .filter(|(i, _)| lifecycle(*i))
            .map(|(_, event)| event)
            .collect();
        // A cook's saved overlay can hold secrets from .kitchen.json. Of its login, only whether
        // kitchen knows whose it is leaves the state.
        let agents: Vec<_> = (self.state.agents.values())
            .map(|a| {
                let a = &*self.lead.mail.shown(a);
                json!({
                    "agent": public_agent(a),
                    "login_confirmed": login_confirmed(a),
                    "alive": a.handle.alive_in(living.as_ref(), &mut *self.host),
                    "view": a.handle.view(&*self.host),
                    "delivering_seconds": delivering_seconds(&self.home, &self.state, a),
                })
            })
            .collect();
        let mut status = json!({"kitchen":crate::project::read(&self.home).ok(),"kitchen_id":self.home.file_name().map(|s|s.to_string_lossy()),"attach_command":attach,"wiki":crate::project::wiki(&self.home)?.0,"notes":self.home.join("notes"),"supervisor_pid":std::process::id(),"agents":agents,"tickets":tickets,"reports":reports,"lifecycle":lifecycle,"schedules":self.schedules(),"delivery":hold::describe(&self.home, &self.state)});
        if self.switching_lead() {
            status["lead_switch"] = self.lead_switch_status();
        }
        if cursor {
            status["cursor"] = json!(format!("{}.{}", self.changes.epoch, self.changes.seq));
        }
        Ok(status)
    }
    /// Records why kitchen has just asked an agent's backend to end its turn, before that end is
    /// read, which would say someone stopped it. Any other agent works on until it is stopped, which
    /// can fail.
    fn asked_to_end(&mut self, name: &str, by: EndedBy) {
        let backend = self.state.agents.get(name).map(|a| a.backend);
        if matches!(backend, Some(Backend::Codex | Backend::Hermes)) {
            self.state.cut_off(name, by);
        }
    }
    fn interrupt(&mut self, name: &str, reason: &str, by: EndedBy) {
        self.state.cut_off(name, by);
        // Taken back first where that is possible, so the record says it never ran.
        if let Some(a) = self.state.agents.get_mut(name) {
            requeue_unclaimed(&self.home, a, &mut self.state.tickets);
        }
        let ids: Vec<_> = self
            .state
            .tickets
            .iter()
            .filter(|t| t.cook == name && t.is_pending())
            .map(|t| t.id.clone())
            .collect();
        for id in ids {
            self.state.report(&id, reason.into(), "interrupted");
        }
        if let Some(a) = self.state.agents.get_mut(name) {
            a.active = None;
            a.ticket_prompt = None;
        }
        self.state.session_ended(name);
    }
    /// Settles a Claude execution that has ended; the caller saves before retiring its mailbox.
    /// A ticket its delivery mod never claimed goes back to the queue, and queued tickets wait
    /// there for the next execution. A claimed ticket whose turn was never seen to start may or
    /// may not have run, so it is reported for the operator to check rather than sent again.
    fn settle(&mut self, name: &str, reason: &str) {
        self.state.cut_off(name, EndedBy::Restart);
        let a = self.state.agents.get_mut(name).unwrap();
        let mut reason = reason.to_owned();
        let posted = self.state.tickets.iter().find(|t| t.is_posted_to(a));
        if let Some(key) = posted.map(Ticket::delivery_key)
            && !requeue_unclaimed(&self.home, a, &mut self.state.tickets)
        {
            match claude::pickup(&self.home, a, &key) {
                claude::Pickup::Waiting | claude::Pickup::NotSubmitted(_) => {}
                claude::Pickup::Claimed => reason.push_str("; Claude had taken the ticket but its turn was never seen to start, so it may not have run: check the cook's transcript before sending it again"),
                claude::Pickup::Accepted => {}
                claude::Pickup::Unknown(why) => {
                    reason = format!("Claude gave an error for the ticket, so it may have run: {why}")
                }
            }
        }
        self.free(name, &reason, EndedBy::Restart);
        self.state.session_ended(name);
    }
    /// Gives every Claude execution a mailbox, except a live session launched by a build without
    /// the delivery mod. That one has none until `relaunch_without_mod` resumes it on the mod, so
    /// the missing mailbox marks it across restarts and it is relaunched at most once.
    fn open_mailboxes(&mut self) -> Result<()> {
        for a in self.state.agents.values_mut() {
            if a.backend == Backend::Claude {
                if a.ready && !claude::mod_ready(&self.home, a) {
                    (a.ready, a.startup_deadline) = (false, Some(crate::pause::now() + 30));
                }
                let mailbox = claude::mailbox(&self.home, a);
                let hosted = matches!(a.handle, Handle::Hosted(_));
                if mailbox.exists() || !hosted || !a.handle.alive(&mut *self.host) {
                    fs::create_dir_all(mailbox)?;
                }
            }
        }
        Ok(())
    }
    /// Relaunches each idle session that predates the delivery mod, one at a time, resuming its
    /// conversation so it loads the mod at start. One that is mid-turn, or whose released turn has
    /// not ended, waits for its turn to end. Each call takes the current relaunch one step.
    fn relaunch_without_mod(&mut self) -> Result<()> {
        // Once the turn has ended, or the session was replaced, nothing is left of the request.
        let agents = &self.state.agents;
        self.asked
            .retain(|name, asked| agents.get(name).is_some_and(|a| is_for(asked, a)));
        let Some(mut r) = self.relaunch.take() else {
            return match self.next_relaunch()? {
                Some((name, why)) => {
                    self.state
                        .block(&name, BlockKind::Startup, "startup".into(), why);
                    self.save()
                }
                None => Ok(()),
            };
        };
        let current = |a: &Agent| a.execution == r.execution;
        if !self.state.agents.get(&r.name).is_some_and(current) {
            return Ok(());
        }
        let cutover = self.state.agents[&r.name].cutover.is_some();
        let why = if let Some(login) = r.login.take() {
            if !login.is_finished() {
                r.login = Some(login);
                self.relaunch = Some(r);
                return Ok(());
            }
            let found = r.process.is_some().then_some(());
            let ready = (login.join())
                .unwrap_or_else(|_| Err(anyhow::anyhow!("its login check failed")))
                .map(|checked| r.checked = Some(checked))
                .and_then(|()| found.context("its Claude process can't be found"));
            // A prompt submitted during the check makes it busy; it is retried on a later tick.
            self.drain_events()?;
            let a = &self.state.agents[&r.name];
            let asked = self.asked(a);
            // A move made during the check may name an account it says nothing about; the next tick
            // checks that one.
            if *target(a) != r.account {
                return Ok(());
            }
            // A folder deleted during the check is blocked on the next tick, before anything stops.
            if !cutover
                && ready.is_ok()
                && (a.busy || a.released.is_some() && !asked || !a.cwd.is_dir())
            {
                return Ok(());
            }
            let ready = ready.and_then(|()| {
                if cutover {
                    let a = &self.state.agents[&r.name];
                    if !a.cwd.is_dir() {
                        bail!("its project folder no longer exists");
                    }
                    if !claude::can_resume(a) {
                        bail!("its saved transcript is missing");
                    }
                    if let Some(account) = a.cutover.as_ref().and_then(|p| p.account.as_deref()) {
                        crate::kitchen_json::read(&self.home)?
                            .account_config_dir(&self.home, account)?;
                    }
                }
                Ok(())
            });
            let mailbox =
                fs::create_dir_all(claude::mailbox(&self.home, &self.state.agents[&r.name]));
            let ready = if cutover {
                ready
                    .and(mailbox.map_err(Into::into))
                    .and_then(|()| self.begin_lead_stop())
            } else {
                mailbox?;
                ready
            };
            let a = &self.state.agents[&r.name];
            let (running, deadline) = (a.handle.clone(), a.startup_deadline);
            // Saved before the stop, so no supervisor finds the cook stopped without knowing why.
            let stopped = ready.and_then(|()| {
                if !cutover {
                    let a = self.state.agents.get_mut(&r.name).unwrap();
                    a.handle = Handle::Terminal(r.process.clone().unwrap());
                    (a.restarting, a.startup_deadline) = (true, None);
                    self.save()?;
                }
                running.stop(&mut *self.host)
            });
            match stopped {
                Ok(()) => {
                    // Until its old Claude exits, the agent is that process to status, open and
                    // close, as a saved handle survives a restart.
                    let a = self.state.agents.get_mut(&r.name).unwrap();
                    (a.handle, a.startup_deadline) =
                        (Handle::Terminal(r.process.clone().unwrap()), None);
                    r.since = std::time::Instant::now();
                    self.relaunch = Some(r);
                    return self.save();
                }
                Err(e) => {
                    if !cutover {
                        let a = self.state.agents.get_mut(&r.name).unwrap();
                        (a.handle, a.startup_deadline) = (running, deadline);
                    }
                    if cutover
                        && self.state.agents[&r.name]
                            .cutover
                            .as_ref()
                            .is_some_and(|p| p.phase == CutoverPhase::Stopping)
                        && let Some(process) = r.process.clone()
                    {
                        self.state.agents.get_mut(&r.name).unwrap().handle =
                            Handle::Terminal(process);
                    }
                    if cutover {
                        cant_restart(&r.name, &e)
                    } else if asked {
                        self.restart_not_begun(&r.name, &e)
                    } else {
                        self.left_running(&r.name, &e)
                    }
                }
            }
        } else {
            let process = r.process.as_ref().filter(|p| p.alive());
            let waited = r.since.elapsed();
            if let Some(process) = process
                && waited < Duration::from_secs(12)
            {
                if waited >= Duration::from_secs(10) {
                    platform::kill(process.pid);
                }
                self.relaunch = Some(r);
                return Ok(());
            }
            let resumed = if let Some(process) = process {
                Err(anyhow::anyhow!(
                    "its old Claude (pid {}) did not exit",
                    process.pid
                ))
            } else {
                // The relaunch checked the login just before it stopped the session.
                (self.resume_checked(&r.name, None, r.checked.take(), false)).map(drop)
            };
            match resumed {
                Ok(()) => return Ok(()),
                Err(e) => {
                    // Nothing new started, so nothing is due to check in.
                    if let Some(a) = self.state.agents.get_mut(&r.name) {
                        a.startup_deadline = None;
                    }
                    match self.state.agents.get(&r.name) {
                        Some(a) if a.moving => move_failed(a, &e),
                        _ => restart_failed(&r.name, &e),
                    }
                }
            }
        };
        if cutover {
            self.fail_lead_cutover(why);
            return self.save();
        }
        self.asked.remove(&r.name);
        // One attempt per move: a relaunch that fails blocks the cook instead of retrying.
        if let Some(a) = self.state.agents.get_mut(&r.name) {
            (a.moving, a.moving_from, a.restarting) = (false, None, false);
        }
        self.state
            .block(&r.name, BlockKind::Startup, "startup".into(), why);
        self.save()
    }
    /// Whether `kitchen restart` was asked for this session, though its released turn may still run.
    fn asked(&self, a: &Agent) -> bool {
        self.asked
            .get(&a.name)
            .is_some_and(|asked| is_for(asked, a))
    }
    /// Whether the agent is an idle session from before the delivery mod, waiting to be relaunched,
    /// or one whose relaunch an earlier supervisor left unfinished.
    fn awaits_relaunch(&self, a: &Agent) -> bool {
        if let Some(cutover) = &a.cutover {
            return matches!(
                cutover.phase,
                CutoverPhase::Requested | CutoverPhase::Stopping
            );
        }
        a.restarting
            || a.backend == Backend::Claude
                && !a.busy
                && (a.released.is_none() || self.asked(a))
                && matches!(a.handle, Handle::Hosted(_))
                && (a.moving || !claude::mailbox(&self.home, a).exists())
    }
    /// Starts relaunching the next idle session that predates the delivery mod, or returns the
    /// block for one that can't be.
    fn next_relaunch(&mut self) -> Result<Option<(String, String)>> {
        let names = self
            .state
            .agents
            .values()
            .filter(|a| self.awaits_relaunch(a));
        let mut names: Vec<_> = names.map(|a| a.name.clone()).collect();
        names.sort_by_key(|name| {
            let a = &self.state.agents[name];
            a.cutover.is_none() && !a.restarting
        });
        for name in names {
            // A session that exited has its mailbox retired; it is not this one.
            let a = &self.state.agents[&name];
            if a.restarting {
                self.relaunch = Some(Relaunch {
                    execution: a.execution.clone(),
                    process: a.handle.process(&*self.host),
                    login: None,
                    checked: None,
                    account: None,
                    since: std::time::Instant::now(),
                    name,
                });
                return Ok(None);
            }
            let alive = a.handle.alive(&mut *self.host);
            let cutover = a.cutover.as_ref();
            if let Some(plan) = cutover
                && (!alive
                    || (plan.phase == CutoverPhase::Stopping
                        && matches!(a.handle, Handle::Terminal(_))))
            {
                let (execution, process) = (a.execution.clone(), a.handle.process(&*self.host));
                self.begin_lead_stop()?;
                self.relaunch = Some(Relaunch {
                    name,
                    execution,
                    process,
                    login: None,
                    checked: None,
                    account: None,
                    since: std::time::Instant::now(),
                });
                return Ok(None);
            }
            if !alive {
                self.asked.remove(&name);
                continue;
            }
            // A launch can't enter a deleted folder, so the session stays until the folder is back.
            if !a.cwd.is_dir() {
                if cutover.is_some() {
                    self.fail_lead_cutover("Its project folder no longer exists.".into());
                    self.save()?;
                    continue;
                }
                if a.moving {
                    let e =
                        anyhow::anyhow!("its project folder {} no longer exists", a.cwd.display());
                    // Like any failed move it is over, so it isn't looked at again next tick.
                    fs::create_dir_all(claude::mailbox(&self.home, a))?;
                    let why = self.left_running(&name, &e);
                    return Ok(Some((name, why)));
                }
                let why = format!(
                    "{name}'s Claude started before kitchen's delivery mod, and kitchen left it running because its folder {} no longer exists. Recreate the folder and kitchen restarts it on the mod with its conversation, or run kitchen clock-out {name}.",
                    a.cwd.display()
                );
                // Looked at again on every tick, so it is told unless it already shows.
                if a.blocked.as_ref().is_none_or(|b| b.reason != why) {
                    return Ok(Some((name, why)));
                }
                continue;
            }
            if !claude::can_resume(a) {
                if cutover.is_some() {
                    self.fail_lead_cutover("Its saved transcript is missing.".into());
                    self.save()?;
                    continue;
                }
                let e = anyhow::anyhow!("its saved transcript is missing");
                if self.asked(a) {
                    let why = self.restart_not_begun(&name, &e);
                    return Ok(Some((name, why)));
                }
                fs::create_dir_all(claude::mailbox(&self.home, a))?;
                let why = self.left_running(&name, &e);
                return Ok(Some((name, why)));
            }
            // What a relaunch needs is checked while the original still runs.
            let process = a.handle.process(&*self.host);
            // The supervisor's own login says nothing about another account's; that login is
            // checked by starting it, and only its config folder is checked here.
            let account = target(a).clone();
            let check = {
                let (home, a, own_login) = (self.home.clone(), a.clone(), self.login);
                move || claude::check_binding(&home, &a, target(&a), moved(&a), own_login)
            };
            let login = match &account {
                Some(account) if a.moving || cutover.is_some() => {
                    let (home, a, account) = (self.home.clone(), a.clone(), account.clone());
                    std::thread::spawn(move || {
                        claude::check_account_config(&home, &a, &account)?;
                        check()
                    })
                }
                _ => std::thread::spawn(check),
            };
            let execution = a.execution.clone();
            self.relaunch = Some(Relaunch {
                name,
                execution,
                process,
                login: Some(login),
                checked: None,
                account,
                since: std::time::Instant::now(),
            });
            return Ok(None);
        }
        Ok(None)
    }
    /// Why a relaunch that failed before it stopped the old session left the cook as it was. A
    /// move ends there: the cook is named on the account it still runs on, with nothing to copy.
    fn left_running(&mut self, name: &str, e: &anyhow::Error) -> String {
        let a = self.state.agents.get_mut(name).unwrap();
        if !std::mem::take(&mut a.moving) {
            return cant_restart(name, e);
        }
        let to = login_name(&a.account).to_owned();
        let mut why = format!("{name} could not be moved to {to}: {e:#}. It still runs on ");
        if let Some(from) = a.moving_from.take() {
            (a.account, a.carry) = (from.account, false);
            why.push_str(login_name(&a.account));
        } else {
            why.push_str("the account it had before, though status ");
            why.push_str(&match &a.account {
                Some(to) => format!("names {to}"),
                None => "shows no account".into(),
            });
        }
        why.push_str(". Once that is fixed, run kitchen move again");
        // A release would also end a limit pause, and send its next ticket to that same account. It
        // would interrupt a ticket the cook started while the move was being checked.
        if a.paused.is_none() && a.active.is_none() {
            why.push_str(&format!(
                ", or run kitchen release {name} to let it work on where it is"
            ));
        }
        why.push('.');
        if !claude::mod_ready(&self.home, a) {
            why.push_str(&format!(
                " Its Claude also hasn't loaded kitchen's delivery mod. {LOAD_MOD}"
            ));
        }
        why
    }
    /// Why an asked restart that failed before the old session was stopped leaves the agent held. It
    /// has no mailbox then, as before, so the restart can be asked for again.
    fn restart_not_begun(&mut self, name: &str, e: &anyhow::Error) -> String {
        self.asked.remove(name);
        let a = &self.state.agents[name];
        let _ = fs::remove_dir(claude::mailbox(&self.home, a));
        if a.moving {
            return self.left_running(name, e);
        }
        format!(
            "{name}'s Claude has a turn that was released or interrupted, and kitchen hasn't seen it end. Kitchen left it running because it couldn't restart it: {e:#}. Once that is fixed, run kitchen restart {name} again."
        )
    }
    /// Stops the Codex turn `name` runs its ticket in, or ran it in when it was released before, and
    /// the commands its turns left running, for a release. Says whether a turn or a command may
    /// still run, and why. A turn someone else started is left alone, and so is the sous.
    fn stop_codex_ticket(&mut self, name: &str) -> Result<(bool, Vec<String>)> {
        let codex = |a: &&Agent| a.backend == Backend::Codex;
        let Some(a) = self.state.agents.get(name).filter(codex) else {
            return Ok((false, Vec::new()));
        };
        if name == "sous" {
            return Ok((a.prompt.is_some() || a.released.is_some(), Vec::new()));
        }
        let mut a = a.clone();
        let ours = if a.prompt.is_some() {
            a.prompt == a.ticket_prompt
        } else {
            // Kept until Codex tells of its end.
            a.prompt = a.released.take();
            let mut attempts = self.state.tickets.iter().flat_map(|t| &t.attempts);
            a.prompt.is_none() || attempts.any(|attempt| attempt.turn == a.prompt)
        };
        if !ours {
            return Ok((true, Vec::new()));
        }
        let warnings = self.codex.interrupt(&a, codex::stop_by());
        let (ticket, told) = (a.active.clone(), self.state.reports.len());
        self.state.cut_off(name, EndedBy::Release);
        // Codex has told of a stopped turn's end by now, which makes the ticket's one report.
        self.drain_events()?;
        let mut new = self.state.reports[told..].iter_mut();
        if !warnings.is_empty()
            && let Some(report) = new.find(|r| r.cook == name && r.ticket == ticket)
        {
            report.text += CODEX_RUNS;
        }
        Ok((!warnings.is_empty(), warnings))
    }
    /// Reports the cook's open ticket as interrupted and lets its queue move. Its turn is kept
    /// apart, so a reply that still arrives is reported on its own: for its ticket, or untracked.
    fn free(&mut self, name: &str, reason: &str, by: EndedBy) {
        self.state.cut_off(name, by);
        let a = self.state.agents.get_mut(name).unwrap();
        a.busy = false;
        a.released = a.prompt.take().or(a.released.take());
        a.ticket_prompt = None;
        if let Some(ticket) = a.active.take() {
            self.state.report(&ticket, reason.into(), "interrupted");
        }
    }
    fn add(
        &mut self,
        name: &str,
        role: &str,
        cwd: PathBuf,
        terminal: Option<u32>,
        profile: Profile,
    ) -> Result<Value> {
        if name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
        {
            bail!("invalid agent name; use letters, digits, underscore or hyphen");
        }
        self.drain_events()?;
        if let Some(a) = self.state.agents.get(name) {
            let outlives = adapter(
                &mut self.claude,
                &mut self.codex,
                &mut self.agy,
                &mut self.hermes,
                a.backend,
            )
            .turns_outlive_ui();
            if (outlives && a.prompt.is_some()) || a.handle.alive(&mut *self.host) {
                bail!(
                    "agent already running: {name}; send a ticket or clock it out before rehiring"
                );
            }
        }
        let cwd = fs::canonicalize(cwd)
            .context("working directory does not exist; pass --cwd with an existing folder")?;
        if !cwd.is_dir() {
            bail!("working directory is not a folder; choose a directory with --cwd");
        }
        let (backend, record_lifecycle) = (profile.backend, profile.record_lifecycle);
        if role != "sous" {
            claude::write_role(&self.home, role)?;
        }
        let mut agent = new_agent(name, role, cwd, profile)?;
        let execution = agent.execution.clone();
        let hired = adapter(
            &mut self.claude,
            &mut self.codex,
            &mut self.agy,
            &mut self.hermes,
            backend,
        )
        .hire(&self.home, &self.state, &mut agent)?;
        if let Some(launch) = &hired {
            agent.handle = match terminal {
                Some(pid) => Handle::Terminal(platform::Process::capture(pid)?),
                None => Handle::Hosted(self.host.start(launch)?),
            };
        }
        let replaced_agent = self.state.agents.get(name).cloned();
        let replaced = replaced_agent.is_some();
        if hired.is_none() {
            // A new cook's conversation already exists outside kitchen, so it is saved before its
            // first turn. A replaced cook stays on record until that turn starts, even if the
            // supervisor stops first.
            if !replaced {
                self.state.agents.insert(name.into(), agent.clone());
                if record_lifecycle {
                    self.state
                        .record_lifecycle(&agent, LifecycleKind::Hired, "hired");
                }
                self.save()?;
            }
            let turn = adapter(
                &mut self.claude,
                &mut self.codex,
                &mut self.agy,
                &mut self.hermes,
                backend,
            )
            .bootstrap(&self.home, &agent);
            if turn.is_err() && !replaced {
                self.state.agents.remove(name);
                // No status read runs during a hire, so no client has seen this record.
                self.state
                    .lifecycle
                    .retain(|event| event.execution != execution);
                self.save()?;
            }
            let turn = turn?;
            agent.last_observed_turn = Some(turn.clone());
            agent.prompt = Some(turn);
            agent.busy = true;
        }
        // A hire that fails leaves the old cook and its queued tickets for the next one. The old
        // record is still in place here, so the reports name its execution.
        if replaced && self.opening.is_none() {
            self.interrupt(
                name,
                "agent replaced before completing its tickets",
                EndedBy::ClockOut,
            );
        }
        // A new cook saved before its first turn has its hire on record already.
        let recorded = hired.is_none() && !replaced;
        let foreground = terminal.and(hired);
        let view = agent.handle.view(&*self.host);
        if record_lifecycle && !recorded {
            if let Some(old) = &replaced_agent {
                self.state
                    .record_lifecycle(old, LifecycleKind::ClockedOut, "replaced");
            }
            self.state
                .record_lifecycle(&agent, LifecycleKind::Hired, "hired");
        }
        if name == "sous" {
            self.keep_own_login(&agent);
        }
        self.state.agents.insert(name.into(), agent);
        self.save()?;
        Ok(json!({"agent":name,"execution":execution,"view":view,"launch":foreground}))
    }
    /// Gives every stopped agent the permissions in effect now, so that its next launch and every
    /// Codex resume of its thread use them. Running agents keep the mode they started with.
    fn apply_permissions_to_stopped(&mut self, permissions: Permissions) {
        for a in self.state.agents.values_mut() {
            if !a.handle.alive(&mut *self.host) {
                a.permissions = permissions;
            }
        }
    }
    /// Points a Claude cook at another account and queues its relaunch there, which resumes its
    /// conversation once its turn has ended. The transcript is copied at that relaunch, after the
    /// old session has exited, so the copy holds the whole conversation.
    fn move_agent(&mut self, name: &str, account: Option<String>) -> Result<Value> {
        self.drain_events()?;
        let a = self
            .state
            .agents
            .get(name)
            .with_context(|| self.unknown_agent(name))?;
        if name == "sous" && a.backend != Backend::Claude {
            bail!(
                "only a sous on Claude has an account to move; kitchen lead-model --backend claude moves it there"
            );
        }
        if a.backend != Backend::Claude {
            bail!(
                "kitchen move is for Claude cooks; clock {name} out and hire it again on the other account"
            );
        }
        if a.cutover.is_some() {
            bail!("the sous already has a change of account or model pending");
        }
        // A failed move whose copy is still owed left an account named that the cook never ran on: one
        // that failed after the stop, or in an older build, which didn't record where the session is.
        let unknown = a.carry && !a.moving;
        let running = matches!(a.handle, Handle::Hosted(_)) && a.handle.alive(&mut *self.host);
        // Once that session has exited there is nothing left to move.
        if a.account == account && !(unknown && running) {
            bail!("{name} already runs on that account");
        }
        if let Some(account) = &account {
            crate::kitchen_json::read(&self.home)?.launcher(account)?;
        }
        if !claude::can_resume(a) {
            bail!(
                "{name} has no saved conversation to move; clock it out and hire it again with --account"
            );
        }
        let a = self.state.agents.get_mut(name).unwrap();
        let from = std::mem::replace(&mut a.account, account.clone());
        // A move changed before it started still leaves the session on the account it began with.
        if !a.moving && !unknown {
            a.moving_from = Some(RunsOn { account: from });
        }
        (a.moving, a.carry) = (true, true);
        let runs_on = a.moving_from.clone();
        let leaves = match &runs_on {
            Some(from) if from.account != account => {
                format!("from {} ", login_name(&from.account))
            }
            _ => String::new(),
        };
        let to = login_name(&account);
        let text = if a.restarting {
            format!("{name} moves {leaves}to {to} as kitchen restarts it.")
        } else if running {
            format!("{name} moves {leaves}to {to} when its current turn ends.")
        } else if a.handle.alive(&mut *self.host) {
            // In someone's own terminal, or left by a stop it outlived: kitchen can't restart it.
            format!(
                "{name} moves {leaves}to {to} once its Claude has exited and kitchen open --resume starts it again."
            )
        } else {
            format!(
                "{name} has no running Claude to move. kitchen open --resume starts it on {to} with its conversation."
            )
        };
        let key = format!("{}:move:{}", a.execution, uuid::Uuid::new_v4());
        self.state.untracked(name, key, text.clone(), "moved");
        self.save()?;
        let mut told = json!({"agent": name, "to": account, "message": text});
        // Null is your own login, so an account that isn't known is left out.
        if let Some(from) = runs_on {
            told["from"] = json!(from.account);
        }
        Ok(told)
    }

    /// Restarts an agent held because its released turn was never seen to end: it is relaunched like
    /// any idle session from before the delivery mod. The turn is kept until then, since it may still
    /// run: an answer that comes before the old session is replaced is reported.
    fn restart_held(&mut self, name: &str) -> Result<Value> {
        self.drain_events()?;
        if name == "sous" && self.switching_lead() {
            bail!("the sous is still moving to another backend; try again in a minute");
        }
        let a = (self.state.agents.get(name)).with_context(|| self.unknown_agent(name))?;
        if a.restarting || self.asked(a) {
            bail!("{name} is already restarting");
        }
        let held = a.blocked.as_ref();
        if a.released.is_none()
            || a.backend != Backend::Claude
            || claude::mailbox(&self.home, a).exists()
            || held.is_none_or(|b| b.id != "startup")
        {
            bail!("{name} isn't held for a turn kitchen never saw end");
        }
        if a.busy {
            bail!("{name} is working");
        }
        if !matches!(a.handle, Handle::Hosted(_)) {
            bail!(
                "{name} runs in someone's own terminal, where kitchen can't restart it. Type /exit there, then run kitchen open --resume"
            );
        }
        if !a.handle.alive(&mut *self.host) {
            bail!("{name} isn't running. kitchen open --resume starts it with its conversation");
        }
        if !a.cwd.is_dir() {
            bail!("{name}'s folder {} no longer exists", a.cwd.display());
        }
        if !claude::can_resume(a) {
            bail!("{name}'s saved transcript is missing");
        }
        let a = self.state.agents.get_mut(name).unwrap();
        a.blocked = None;
        let turn = a.released.clone().unwrap();
        self.asked.insert(name.into(), (a.execution.clone(), turn));
        self.save()?;
        Ok(json!({"restarting":name}))
    }

    fn cutover_lead(&mut self, name: &str, account: Option<String>) -> Result<Value> {
        if name != "sous" {
            bail!("--cutover is for the sous");
        }
        self.replace_lead(Some(account), None)
    }
    fn relaunching(&self) -> bool {
        self.relaunch.as_ref().is_some_and(|r| r.name == "sous")
    }
    fn change_lead_model(&mut self, model: &str) -> Result<Value> {
        let lead = self.state.agents.get("sous").cloned();
        if let Some(mut lead) = lead.filter(|a| a.backend == Backend::Codex) {
            if self.switching_lead() {
                bail!("the sous is moving to another backend; try again once it has");
            }
            if model == "default" {
                bail!("a Codex conversation keeps its model until another is named; name one");
            }
            let from = lead.model.take();
            lead.model = Backend::Codex.model(Some(model))?;
            // Codex takes a model with each turn, so nothing needs to restart.
            self.codex.preflight(&self.home, &self.state, &lead)?;
            let saved = self.state.agents.get_mut("sous").unwrap();
            saved.model.clone_from(&lead.model);
            self.codex.model_changed(&lead);
            self.lead.mail = codex_mail::Mail::default();
            self.save()?;
            return Ok(
                json!({"agent": "sous", "status": "changed", "from": from, "to": lead.model}),
            );
        }
        self.replace_lead(None, Backend::Claude.model(Some(model))?)
    }
    /// Asks for the sous to be restarted now on another account or model, resuming its
    /// conversation. None keeps the one it runs on.
    fn replace_lead(
        &mut self,
        account: Option<Option<String>>,
        model: Option<String>,
    ) -> Result<Value> {
        let name = "sous";
        self.drain_events()?;
        if self.switching_lead() {
            bail!("the sous is moving to another backend; try again once it has");
        }
        let a = self
            .state
            .agents
            .get(name)
            .context("the sous is not running")?;
        if a.role != "sous" || a.backend != Backend::Claude {
            bail!("only a sous that runs on Claude can change its account or model");
        }
        let failed = a
            .cutover
            .as_ref()
            .filter(|plan| plan.phase == CutoverPhase::Failed);
        if (a.cutover.is_some() && failed.is_none()) || a.moving || a.carry || self.relaunching() {
            bail!("the sous already has a restart or a change of account or model pending");
        }
        let changes_account = account.is_some();
        let account = account.unwrap_or_else(|| a.account.clone());
        if failed.is_none() && changes_account && a.account == account {
            bail!("the sous already runs on that account");
        }
        if failed.is_none() && model.is_some() && model == a.model {
            bail!("the sous already runs on that model");
        }
        if failed.is_none()
            && (!a.ready || !a.handle.process(&*self.host).is_some_and(|p| p.alive()))
        {
            bail!("the sous is not running a ready Claude session");
        }
        // A failed launch may still be exiting. The normal stop-and-wait sequence may finish
        // stopping it, but a live process without a known identity must never be replaced.
        if failed.is_some()
            && a.handle.alive(&mut *self.host)
            && !a.handle.process(&*self.host).is_some_and(|p| p.alive())
        {
            bail!(
                "cannot identify the failed sous process; stop it from its terminal before trying the cutover again"
            );
        }
        if !a.cwd.is_dir() || !claude::can_resume(a) {
            bail!(
                "the sous needs its project folder and saved transcript to change its account or model"
            );
        }
        if let Some(account) = &account {
            crate::kitchen_json::read(&self.home)?.account_config_dir(&self.home, account)?;
        }
        let mut told = json!({"agent": name, "status": "pending"});
        let (from, to) = match &model {
            Some(_) => (&a.model, &model),
            None => (&a.account, &account),
        };
        (told["from"], told["to"]) = (json!(from), json!(to));
        let interrupted = failed.is_some_and(|p| p.interrupted);
        let failed_replacement = failed.is_some_and(|p| p.failed_replacement);
        let original_transcript = match &a.cutover {
            Some(plan) => plan.original_transcript.clone(),
            None => a.transcript.clone(),
        };
        let previous = self
            .state
            .agents
            .get_mut(name)
            .unwrap()
            .cutover
            .replace(LeadCutover {
                account,
                original_transcript,
                changes_model: model.is_some(),
                model,
                phase: CutoverPhase::Requested,
                interrupted,
                failed_replacement,
                binding: None,
            });
        if let Err(error) = self.save() {
            self.state.agents.get_mut(name).unwrap().cutover = previous;
            return Err(error);
        }
        Ok(told)
    }

    /// Saves the login signed in now as `name`'s own, for an agent saved before logins were or one
    /// whose login changed on purpose.
    fn confirm_account(&mut self, name: &str) -> Result<Value> {
        let a = (self.state.agents.get(name)).with_context(|| self.unknown_agent(name))?;
        if name == "sous" && a.backend != Backend::Claude {
            bail!("only a sous on Claude has a login to confirm");
        }
        if a.backend != Backend::Claude {
            bail!(
                "kitchen confirm-account is for Claude agents; clock {name} out and hire it again on the login you want"
            );
        }
        if moved(a)
            || a.cutover.is_some()
            || a.restarting
            || (name == "sous" && self.switching_lead())
        {
            bail!("{name} has a restart or account move pending; try again once it has finished");
        }
        let binding = claude::bind(&self.home, a, &a.account, self.login)?;
        if binding.who.is_none() {
            return Err(crate::binding::Refusal::unknown(format!(
                "Claude doesn't say who is signed in for {name}. Sign in to its account first; for a token, give the account an identity in the global kitchen.json."
            )));
        }
        let account = a.account.clone();
        let a = self.state.agents.get_mut(name).unwrap();
        a.binding = Some(binding);
        let a = a.clone();
        if name == "sous" {
            self.keep_own_login(&a);
        }
        self.save()?;
        Ok(json!({"agent": name, "account": account, "confirmed": true}))
    }
    /// Saves the login the sous runs on as this kitchen's own, unless it is a named account's.
    fn keep_own_login(&mut self, sous: &Agent) {
        let login = sous.binding.as_ref().filter(|b| b.account.is_none());
        if sous.backend == Backend::Codex {
            // The Claude login is then the one of the shell that opened the kitchen, unless a
            // Claude sous had its own.
            if let (None, Some(login)) = (&self.state.own_login, login) {
                self.state.own_login = Some(crate::binding::OwnLogin {
                    claude: claude::own_login_folder(),
                    in_folder: false,
                    endpoint: false,
                    codex_home: login.folder.path.clone(),
                });
            }
        } else if let Some(login) = login
            && let Ok(codex_home) = codex::codex_home()
        {
            self.state.own_login = Some(crate::binding::OwnLogin {
                claude: login.folder.clone(),
                in_folder: login.who.is_some(),
                endpoint: login.endpoint,
                codex_home,
            });
        }
    }

    fn begin_lead_stop(&mut self) -> Result<()> {
        let lead = self.state.agents.get_mut("sous").unwrap();
        let cutover = lead.cutover.as_mut().unwrap();
        let previous = cutover.clone();
        cutover.phase = CutoverPhase::Stopping;
        // A posted but unclaimed ticket has no prompt of its own. Its original queue entry will
        // go back to waiting after the old process exits.
        if !cutover.failed_replacement {
            cutover.interrupted |= lead.prompt.is_some()
                || lead.released.is_some()
                || (lead.busy && lead.active.is_none());
        }
        if let Err(error) = self.save() {
            self.state.agents.get_mut("sous").unwrap().cutover = Some(previous);
            return Err(error);
        }
        Ok(())
    }

    fn fail_lead_cutover(&mut self, mut reason: String) {
        let lead = self.state.agents.get_mut("sous").unwrap();
        let plan = lead.cutover.as_mut().unwrap();
        let what = plan.changes();
        if plan.phase == CutoverPhase::Requested
            && !plan.failed_replacement
            && lead.handle.alive(&mut *self.host)
            && lead.handle.process(&*self.host).is_some_and(|p| p.alive())
        {
            lead.cutover = None;
            self.state.untracked(
                "sous",
                format!("cutover-failed:{}", uuid::Uuid::new_v4()),
                format!("Kitchen kept the sous on its current {what}. The change of {what} failed before stopping it: {reason}"),
                "warning",
            );
            return;
        }
        let checking_replacement = plan.checking_replacement();
        plan.failed_replacement |= checking_replacement;
        if checking_replacement && lead.handle.alive(&mut *self.host) {
            if let Some(process) = lead.handle.process(&*self.host) {
                if let Err(error) = lead.handle.stop(&mut *self.host) {
                    reason.push_str(&format!(
                        " Kitchen could not stop the failed replacement: {error:#}."
                    ));
                }
                // A pane can be gone even when its process is still exiting, including after
                // a stop error. Keep the exact process on record through an explicit retry.
                lead.handle = Handle::Terminal(process);
            } else {
                reason.push_str(" Kitchen could not identify the failed replacement's process. Stop it from its terminal before retrying.");
            }
        }
        plan.phase = CutoverPhase::Failed;
        lead.copy = None;
        reason.push_str(if plan.changes_model {
            " After the old process exits, run kitchen recover-change to restore the previous model, or kitchen lead-model MODEL to choose another."
        } else {
            " After the old process exits, run kitchen recover-change to restore the previous login. Run kitchen move --cutover --account NAME -- sous to choose a named login, or kitchen move --cutover -- sous to use your own login."
        });
        lead.blocked = None;
        lead.ready = false;
        lead.context = None;
        lead.startup_deadline = None;
        self.state
            .block("sous", BlockKind::Startup, "startup".into(), reason);
    }

    /// Copies a moved cook's transcript into its new account's config folder, where `--resume`
    /// looks for it, and points the cook at the copy. Run once the old session has exited, so
    /// nothing more is written to the original. A transcript that is gone is left for the resume
    /// to find missing.
    fn carry_transcript(
        &mut self,
        name: &str,
        login: Option<&crate::binding::Binding>,
    ) -> Result<()> {
        let a = &self.state.agents[name];
        let Some(transcript) = a.transcript.clone().filter(|t| t.is_file()) else {
            if a.cutover.is_some() {
                bail!("the sous's saved transcript is missing");
            }
            return Ok(());
        };
        let config = match (login, target(a)) {
            (Some(login), _) => login.folder.path.clone(),
            (None, Some(account)) => {
                crate::kitchen_json::read(&self.home)?.account_config_dir(&self.home, account)?
            }
            (None, None) => claude::own_config_dir(),
        };
        let project = transcript.parent().and_then(Path::file_name);
        let copy = config
            .join("projects")
            .join(project.unwrap_or_default())
            .join(transcript.file_name().unwrap_or_default());
        if copy != transcript {
            fs::create_dir_all(copy.parent().unwrap())?;
            let mut private = tempfile::NamedTempFile::new_in(copy.parent().unwrap())?;
            std::io::copy(&mut fs::File::open(&transcript)?, &mut private)?;
            private
                .persist(&copy)
                .with_context(|| format!("copy {name}'s conversation to {}", copy.display()))?;
        }
        self.state.agents.get_mut(name).unwrap().transcript = Some(copy);
        Ok(())
    }
    /// Whether opening again puts the sous back on the login it had before a failed cutover.
    fn restoring_lead(&self) -> bool {
        let plan = self
            .state
            .agents
            .get("sous")
            .and_then(|a| a.cutover.as_ref());
        plan.is_some_and(|p| p.phase == CutoverPhase::Failed)
    }
    fn lead_restored<T>(&mut self, restoring: bool, result: Result<T>) -> Result<T> {
        if let Err(error) = &result
            && restoring
        {
            self.fail_lead_cutover(format!(
                "Kitchen could not restore the sous as it was before: {error:#}."
            ));
            self.save()?;
        }
        result
    }
    /// Checks the login and the conversation of a sous about to be resumed, so that one that is
    /// refused leaves its cooks stopped too. None when there is no sous to resume.
    fn check_lead(&mut self) -> Result<Option<claude::Checked>> {
        self.drain_events()?;
        let restoring = self.restoring_lead();
        let Some(lead) = self.state.agents.get_mut("sous") else {
            return Ok(None);
        };
        if lead.backend != Backend::Claude
            || lead.session.is_none()
            || lead.handle.alive(&mut *self.host)
        {
            return Ok(None);
        }
        if let Some(plan) = lead.cutover.as_mut().filter(|_| restoring) {
            plan.account.clone_from(&lead.account);
            // The replacement never ran a turn, so the conversation is still on its own model.
            plan.model = None;
        }
        let checked =
            claude::check_binding(&self.home, lead, target(lead), moved(lead), self.login);
        let checked = match checked {
            Ok(_) if lead.has_conversation() && !claude::can_resume(lead) => {
                Err(anyhow::anyhow!(LOST_LEAD))
            }
            checked => checked,
        };
        self.lead_restored(restoring, checked).map(Some)
    }
    fn resume_agent(&mut self, name: &str, terminal: Option<u32>) -> Result<Value> {
        self.resume_checked(name, terminal, None, false)
    }
    /// Resumes an agent whose login its caller may have `checked` just before. One whose
    /// conversation can't be reopened is left as it is. With `attempt`, its new process belongs to
    /// an attempt until it is saved.
    fn resume_checked(
        &mut self,
        name: &str,
        terminal: Option<u32>,
        checked: Option<claude::Checked>,
        attempt: bool,
    ) -> Result<Value> {
        self.drain_events()?;
        let agent = &self.state.agents[name];
        // A queued relaunch may have observed a dead pane without finding a PID. Check the
        // saved handle again before launch, including when an operator runs open --resume.
        if agent.cutover.is_some() && agent.handle.alive(&mut *self.host) {
            bail!("the sous's previous process has not exited");
        }
        // An agent on another login than its own is refused here, before anything is changed or
        // started.
        let binding = match agent.backend {
            Backend::Claude => {
                let (account, moved) = (target(agent), moved(agent));
                // A move made since that check may name an account it says nothing about.
                let still_right = |c: &claude::Checked| match &c.0 {
                    Some(login) => login.account == *account,
                    None => !moved,
                };
                match checked.filter(still_right) {
                    Some(checked) => checked.0,
                    None => claude::check_binding(&self.home, agent, account, moved, self.login)?.0,
                }
            }
            Backend::Codex if agent.binding.is_some() => {
                codex::home_of(&self.home, agent)?;
                agent.binding.clone()
            }
            _ => agent.binding.clone(),
        };
        if self.state.agents[name].carry || self.state.agents[name].cutover.is_some() {
            self.carry_transcript(name, binding.as_ref())?;
        }
        let saved = &self.state.agents[name];
        // A cook saved with the sous role by an older release has no cook prompt to write, and a
        // Codex thread keeps the role text it was hired with.
        if saved.role != "sous" && saved.backend != Backend::Codex {
            claude::write_role(&self.home, &saved.role)?;
        }
        let backend = saved.backend;
        let resumes = saved.has_conversation();
        if resumes {
            adapter(
                &mut self.claude,
                &mut self.codex,
                &mut self.agy,
                &mut self.hermes,
                backend,
            )
            .reopen(&self.home, &self.state, saved)
            .with_context(|| format!("could not resume {name}'s saved conversation"))?;
        }
        // Reconnecting may have reconciled the saved turn.
        self.drain_events()?;
        if backend == Backend::Claude {
            self.settle(name, "agent restarted; the interrupted turn was not resent");
        }
        let old = self.state.agents[name].clone();
        let mut a = old.clone();
        a.execution = uuid::Uuid::new_v4().to_string();
        a.copy = None;
        if !resumes {
            a.session = Some(a.execution.clone());
        }
        a.ready = false;
        a.blocked = None;
        // Whichever restart this is, it launches on the account a move chose, where the limit that
        // paused the cook doesn't apply.
        if a.moving || a.carry {
            a.paused = None;
        }
        (a.moving, a.moving_from, a.carry, a.restarting) = (false, None, false, false);
        if name == "sous" && backend == Backend::Codex {
            a.paused = None;
        }
        a.startup_deadline = Some(crate::pause::now() + 30);
        if let Some(plan) = &mut a.cutover {
            a.account = plan.account.clone();
            if plan.model.is_some() {
                a.model.clone_from(&plan.model);
            }
            a.context = None;
            a.paused = None;
            a.released = None;
            plan.phase = CutoverPhase::AwaitingSession;
            plan.failed_replacement = false;
        }
        a.binding = binding;
        let adapter = adapter(
            &mut self.claude,
            &mut self.codex,
            &mut self.agy,
            &mut self.hermes,
            backend,
        );
        let launch = adapter.launch(&self.home, &a, resumes);
        let turns_outlive_ui = adapter.turns_outlive_ui();
        let launch = launch?;
        if !turns_outlive_ui {
            if let Some(ticket) = &a.active {
                self.state.report_cut_off(
                    ticket,
                    "agent restarted; the interrupted turn was not resent".into(),
                    EndedBy::Restart,
                );
            }
            a.prompt = None;
            a.ticket_prompt = None;
            a.active = None;
            a.busy = false;
            a.released = None;
        }
        if attempt {
            self.record_attempt(&old, &a.execution, a.permissions)?;
        }
        a.handle = match terminal {
            Some(pid) => Handle::Terminal(platform::Process::capture(pid)?),
            None => Handle::Hosted(self.host.start(&launch)?),
        };
        recovery::reached(&self.home, name, "started");
        if let Some(plan) = &mut a.cutover {
            // The new process has not checked in yet. Keep reporting the previous account and model
            // until Claude confirms it reopened the same conversation on the new launch.
            (a.account, a.model) = (old.account.clone(), old.model.clone());
            plan.binding = std::mem::replace(&mut a.binding, old.binding.clone());
        }
        let result = json!({"agent":name,"execution":a.execution,"session":a.session,"resumed":resumes,"view":a.handle.view(&*self.host),"launch":terminal.map(|_| launch)});
        self.state.agents.insert(name.into(), a);
        if name == "sous" {
            for report in &mut self.state.reports {
                if !report.acknowledged {
                    report.sent_to = None;
                }
            }
        }
        self.save()?;
        if attempt {
            self.end_attempt()?;
        }
        claude::retire(&self.home, &old);
        Ok(result)
    }
    fn hire(&mut self, name: &str, role: &str, cwd: PathBuf, profile: Profile) -> Result<Value> {
        if name == "sous" {
            bail!("sous is reserved");
        }
        if role == "sous" {
            bail!("the sous role is the kitchen's own; choose a cook role (kitchen roles)");
        }
        if !self.state.agents.contains_key("sous") {
            bail!("open the kitchen first");
        }
        if let Some(account) = &profile.account {
            let file = crate::kitchen_json::read(&self.home)?;
            match profile.backend {
                Backend::Claude => {
                    file.launcher(account)?;
                }
                Backend::Codex => {
                    file.codex_home(account)?;
                }
                Backend::Agy | Backend::Hermes => {
                    bail!("--account is for Claude or Codex cooks; hire without it")
                }
            }
        }
        self.add(name, role, cwd, None, profile)
    }
    fn opened(&mut self, result: Value) -> Result<Value> {
        self.state.suspended = false;
        self.state.run_state = Some(RunState::Running);
        self.save()?;
        Ok(result)
    }
    /// `status --metadata`: who is busy, and who ticketed or reported to whom and when.
    /// Names, states, ids and times only: never a ticket, report, prompt or screen text,
    /// so a dashboard can read it without seeing the work.
    fn metadata(&mut self) -> Value {
        let kitchen = self
            .home
            .file_name()
            .map(|s| s.to_string_lossy().into_owned());
        let sous = self.state.agents.get("sous").map(|a| a.name.clone());
        let other = |path: &Option<PathBuf>| {
            path.as_ref()
                .and_then(|p| p.file_name())
                .map(|k| format!("kitchen:{}", k.to_string_lossy()))
        };
        let living = self.living();
        let agents: Vec<_> = self
            .state
            .agents
            .values()
            .map(|a| {
                let a = &*self.lead.mail.shown(a);
                let alive = a.handle.alive_in(living.as_ref(), &mut *self.host);
                let state = state_of(a, alive, &self.to_resume);
                let own_sous = if a.name == "sous" { None } else { sous.clone() };
                json!({"name": a.name, "role": a.role, "state": state, "busy": state == "busy", "sous": own_sous})
            })
            .collect();
        let tickets: Vec<_> = self
            .state
            .tickets
            .iter()
            .map(|t| {
                // From another kitchen when it names one; else the sous, unless the ticket is to the sous itself.
                let from = other(&t.origin).or_else(|| sous.clone().filter(|s| *s != t.cook));
                json!({"id": crate::state::short(&t.id), "from": from, "to": t.cook, "state": t.status, "first_seen": t.queued_at})
            })
            .collect();
        let reports: Vec<_> = self
            .state
            .reports
            .iter()
            .zip(crate::state::shown_ids(&self.state.reports))
            .map(|(r, shown)| {
                // To whoever sent its ticket: another kitchen, or the sous.
                let origin = r.ticket.as_ref().and_then(|id| self.state.tickets.iter().find(|t| &t.id == id)).and_then(|t| other(&t.origin));
                let to = origin.or_else(|| sous.clone().filter(|s| *s != r.cook));
                json!({"id": shown, "from": r.cook, "to": to, "ticket": r.ticket.as_deref().map(crate::state::short), "outcome": r.outcome, "first_seen": r.received_at})
            })
            .collect();
        json!({"kitchen_id": kitchen, "sous": sous, "agents": agents, "tickets": tickets, "reports": reports})
    }
    pub fn command(&mut self, request: &Request) -> Result<Value> {
        self.admit(request)?;
        match request {
            Request::Open { resume: false, .. } => self.open_unsaved(request),
            _ => self.perform(request),
        }
    }
    fn perform(&mut self, request: &Request) -> Result<Value> {
        match request {
            Request::Wake => Ok(json!({"ok":true,"backends":["claude","codex","agy","hermes"]})),
            Request::Open {
                resume,
                attach,
                model,
                effort,
                cwd,
                terminal_pid,
                wait: _,
            } => {
                if self.switching_lead() {
                    bail!(
                        "the sous is still moving to another backend; run kitchen open --resume in a minute, which also lets a move that was cut off go on"
                    );
                }
                // A broken settings file refuses the open, even when every agent resumes.
                let settings = settings::for_kitchen(&self.home)?;
                let permissions = settings.permissions;
                // A new kitchen takes this open's host and saves it with its first agent, so an
                // open that fails before launching leaves the next one free to choose again.
                if self.state.agents.is_empty() {
                    self.state.host = Some(settings.host);
                    self.host = host_for(&self.home, &self.state)?;
                }
                let mut warnings = Vec::new();
                let lead = if *resume { self.check_lead()? } else { None };
                if *resume {
                    self.apply_permissions_to_stopped(permissions);
                    let names: Vec<_> = self
                        .state
                        .agents
                        .keys()
                        .filter(|name| name.as_str() != "sous")
                        .cloned()
                        .collect();
                    for name in names {
                        if !self.state.agents[&name].handle.alive(&mut *self.host)
                            && let Err(error) = self.resume_agent(&name, None)
                        {
                            let message = format!(
                                "Could not restore cook {name}: {error:#}. Its saved conversation and tickets are kept. Retry kitchen open --resume, or clock {name} out and hire it again to start a new conversation."
                            );
                            self.state.untracked(
                                &name,
                                uuid::Uuid::new_v4().to_string(),
                                message.clone(),
                                "warning",
                            );
                            warnings.push(message);
                            self.save()?;
                        }
                    }
                }

                if let Some(a) = self.state.agents.get("sous")
                    && a.handle.alive(&mut *self.host)
                {
                    if *resume
                        && a.cutover
                            .as_ref()
                            .is_some_and(|p| p.phase == CutoverPhase::Failed)
                    {
                        bail!(
                            "the sous process from a failed cutover is still running; wait for it to exit or retry with kitchen move --cutover or kitchen lead-model"
                        );
                    }
                    if *attach && let Handle::Hosted(h) = &a.handle {
                        let attach = self.host.attach(h)?;
                        return self.opened(json!({"attach":attach,"warnings":warnings}));
                    }
                    // Its supervisor had died, and this open has brought it back.
                    let revived = self.opening.as_ref().is_some_and(|o| o.fresh);
                    if *resume || revived {
                        return self.opened(json!({"agent":"sous","already_running":true,"view":a.handle.view(&*self.host),"warnings":warnings}));
                    }
                    if matches!(a.handle, Handle::Terminal(_)) {
                        bail!("kitchen already open in another terminal; switch to that terminal");
                    }
                    bail!("kitchen already open; use kitchen attach sous");
                }
                if *resume
                    && self
                        .state
                        .agents
                        .get("sous")
                        .is_some_and(|a| a.session.is_some())
                {
                    // A sous that was still running above has exited since.
                    let lead = match lead {
                        None => self.check_lead()?,
                        checked => checked,
                    };
                    let restoring = self.restoring_lead();
                    let result = self.resume_checked("sous", *terminal_pid, lead, false);
                    let result = if self.state.agents["sous"].backend == Backend::Codex {
                        result.context("the sous on Codex did not come back. Its conversation and tickets are kept. Try again, or run kitchen lead-model --backend claude to move it to Claude on a new conversation")
                    } else {
                        result
                    };
                    let mut result = self.lead_restored(restoring, result)?;
                    result["warnings"] = json!(warnings);
                    return self.opened(result);
                }
                if self
                    .state
                    .agents
                    .get("sous")
                    .is_some_and(|a| a.cutover.is_some())
                {
                    bail!(
                        "the sous has a saved change of account or model; use kitchen open --resume"
                    );
                }
                if let Some(lead) = (self.state.agents.get("sous")).filter(|a| a.has_conversation())
                {
                    let other = if lead.backend == Backend::Claude {
                        "kitchen start-over to start a new one and keep a record of the old one"
                    } else {
                        OFF_CODEX
                    };
                    bail!(
                        "this kitchen's sous has a saved conversation, and kitchen open doesn't replace it. Run kitchen open --resume to go on with it, or {other}."
                    );
                }
                let result = self.add(
                    "sous",
                    "sous",
                    cwd.clone(),
                    *terminal_pid,
                    Profile {
                        backend: Backend::Claude,
                        model: model.clone(),
                        effort: effort.clone(),
                        provider: None,
                        permissions,
                        account: None,
                        record_lifecycle: false,
                    },
                )?;
                self.opened(result)
            }
            Request::OpenCodex { model, effort, cwd } => {
                if self.state.agents.contains_key("sous") {
                    bail!(
                        "this kitchen already has a sous. Run kitchen open --resume, then kitchen lead-model --backend codex"
                    );
                }
                let settings = settings::for_kitchen(&self.home)?;
                if self.state.agents.is_empty() {
                    self.state.host = Some(settings.host);
                    self.host = host_for(&self.home, &self.state)?;
                }
                let profile = Profile {
                    backend: Backend::Codex,
                    model: model.clone(),
                    effort: effort.clone(),
                    provider: None,
                    permissions: settings.permissions,
                    account: None,
                    record_lifecycle: false,
                };
                match self.add("sous", "sous", cwd.clone(), None, profile) {
                    Ok(result) => self.opened(result),
                    Err(error) => {
                        // Nothing is left to supervise, and the next open starts another.
                        self.closing = self.state.agents.is_empty();
                        Err(error)
                    }
                }
            }
            Request::Hire {
                backend,
                name,
                role,
                cwd,
                model,
                effort,
                account,
            } => {
                let profile = Profile {
                    backend: *backend,
                    model: model.clone(),
                    effort: effort.clone(),
                    provider: None,
                    permissions: settings::for_kitchen(&self.home)?.permissions,
                    account: account.clone(),
                    record_lifecycle: true,
                };
                self.hire(name, role, cwd.clone(), profile)
            }
            Request::HireOnProvider {
                provider,
                model,
                name,
                role,
                cwd,
                effort,
                account,
            } => {
                if crate::codex::TIERS.contains(&model.as_str()) {
                    bail!(
                        "--provider needs the provider's model ID in --model; {model} names an OpenAI model"
                    );
                }
                let profile = Profile {
                    backend: Backend::Codex,
                    model: Some(model.clone()),
                    effort: effort.clone(),
                    provider: Some(provider.clone()),
                    permissions: settings::for_kitchen(&self.home)?.permissions,
                    account: account.clone(),
                    record_lifecycle: true,
                };
                self.hire(name, role, cwd.clone(), profile)
            }
            Request::Ticket {
                name,
                text,
                origin,
                reply_to,
                from,
                notice,
            } => {
                let a = self
                    .state
                    .agents
                    .get(name)
                    .with_context(|| self.unknown_agent(name))?;

                let lead_moving = a
                    .cutover
                    .as_ref()
                    .is_some_and(|p| p.phase != CutoverPhase::Failed);
                let lead_moving = lead_moving || (name == "sous" && self.switching_lead());
                if !lead_moving
                    && !self.resumes_later(name)
                    && !matches!(a.handle, Handle::Starting)
                    && !a.handle.alive(&mut *self.host)
                {
                    if name == "sous" {
                        let kitchen = self
                            .home
                            .file_name()
                            .context("kitchen home has no id")?
                            .to_string_lossy()
                            .into_owned();
                        let kitchen = if kitchen
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
                        {
                            kitchen
                        } else {
                            platform::quote(&kitchen)
                        };
                        bail!(
                            "The sous isn't running. Start it in the background with kitchen --kitchen-id {kitchen} open --resume --detach."
                        );
                    }
                    bail!("Cook {name} isn't running. Hire it again with kitchen hire {name}.");
                }
                let id = self.state.ticket_id();
                self.state.tickets.push(Ticket {
                    id: id.clone(),
                    cook: name.clone(),
                    text: text.clone(),
                    status: "queued".into(),
                    origin: origin.clone(),
                    reply_to: reply_to.clone(),
                    from: from.clone(),
                    notice: *notice,
                    queued_at: Some(crate::pause::now()),
                    finished_at: None,
                    uid: Some(attempt::uid(&self.home)),
                    attempts: vec![],
                });
                self.save()?;
                Ok(json!({"ticket":id,"status":"queued"}))
            }
            Request::Reports { ack } => {
                if let Some(id) = ack {
                    let matches: Vec<_> = self
                        .state
                        .reports
                        .iter()
                        .enumerate()
                        .filter(|(_, r)| r.id.starts_with(id))
                        .map(|(i, _)| i)
                        .collect();
                    let index = match matches.as_slice() {
                        [index] => *index,
                        [] => {
                            bail!("unknown report; run kitchen reports and use a listed report id")
                        }
                        _ => bail!(
                            "ambiguous report id; run kitchen reports and use a longer prefix"
                        ),
                    };
                    let report = &mut self.state.reports[index];
                    report.acknowledged = true;
                    self.save()?;
                    return Ok(json!({"acknowledged":id}));
                }
                Ok(
                    json!({"reports":self.state.reports.iter().zip(crate::state::shown_ids(&self.state.reports)).filter(|(x, _)|!x.acknowledged).map(|(r, shown)|r.public(shown)).collect::<Vec<_>>()}),
                )
            }
            Request::Statusline => {
                // Every pane asks on each refresh within a short timeout, so send only what the
                // segment shows. Unread reports stay a list so older statusline clients count them.
                let agents: Vec<_> = self
                    .state
                    .agents
                    .values()
                    .map(|a| json!({"agent":{"name":a.name,"role":a.role,"busy":a.busy,"active":a.active,"blocked":a.blocked.as_ref().map(|b| b.id == "startup")},"alive":a.ready}))
                    .collect();
                let unread: Vec<_> = self
                    .state
                    .reports
                    .iter()
                    .filter(|r| !r.acknowledged)
                    .map(|_| json!({"acknowledged":false}))
                    .collect();
                Ok(
                    json!({"kitchen":crate::project::read(&self.home)?,"agents":agents,"reports":unread}),
                )
            }
            Request::Release { name } if name == "sous" && self.switching_lead() => {
                bail!("the sous is still moving to another backend; try again in a minute")
            }
            Request::Release { name } => {
                if name == "sous" {
                    self.lead.mail = codex_mail::Mail::default();
                }
                let (codex_runs, warnings) = self.stop_codex_ticket(name)?;
                let error = self.unknown_agent(name);
                let a = self.state.agents.get(name);
                // A stalled ticket goes back to the head of the queue; one just posted is given up.
                let stalled = a.is_some_and(|a| {
                    let mut tickets = self.state.tickets.iter();
                    tickets.any(|t| t.is_posted_to(a) && t.status == "queued")
                });
                let a = self.state.agents.get_mut(name).context(error)?;
                if stalled {
                    requeue_unclaimed(&self.home, a, &mut self.state.tickets);
                }
                a.paused = None;
                a.blocked = None;
                self.state.cut_off(name, EndedBy::Release);
                let a = self.state.agents.get_mut(name).unwrap();
                let held = attempt::held_key(&self.state.tickets, a);
                let held = held.filter(|_| a.backend == Backend::Claude);
                let taken = held.is_some_and(|key| !claude::withdraw(&self.home, a, &key));
                let given_up = a
                    .active
                    .clone()
                    .filter(|_| a.backend == Backend::Claude && !taken);
                let tickets = self.state.tickets.iter_mut();
                if let Some(t) = tickets
                    .into_iter()
                    .find(|t| given_up.as_ref() == Some(&t.id))
                {
                    t.settle(Outcome::Withdrawn);
                }
                let still = if taken {
                    "; Claude had already taken the ticket, so its turn may still run and its reply would come back as a late report for the ticket"
                } else if codex_runs {
                    CODEX_RUNS
                } else {
                    ""
                };
                let reason = format!("released by the sous{still}");
                self.free(name, &reason, EndedBy::Release);
                self.save()?;
                Ok(json!({"released":name,"still_running":taken || codex_runs,"warnings":warnings}))
            }
            Request::Resend { ticket } | Request::ResendAfter { ticket, .. } => {
                let after = match request {
                    Request::ResendAfter { after, .. } => Some(*after),
                    _ => None,
                };
                let t = self.state.resend(ticket, after)?;
                let queued = json!({"ticket":t.id,"cook":t.cook,"status":t.status,"attempt":t.attempts.last().map(|a| a.number)});
                self.save()?;
                Ok(queued)
            }
            Request::Withdraw { ticket } => {
                let t = self.state.withdraw(ticket)?;
                let withdrawn = json!({"withdrawn":t.id,"cook":t.cook});
                self.save()?;
                Ok(withdrawn)
            }
            Request::Replying { ticket, to, taken } => {
                let reply = if *taken { Reply::Taken } else { Reply::Sending };
                let known = self.state.replied(ticket, to, reply);
                self.save()?;
                Ok(json!({"ticket":ticket,"known":known}))
            }
            Request::StatusMetadata => Ok(self.metadata()),
            Request::Status { full, .. } => {
                if !*full {
                    let attach = self.attach_command();
                    let living = self.living();
                    let agents:Vec<_>=self.state.agents.values().map(|a| {
                        let a = &*self.lead.mail.shown(a);
                        let alive=a.handle.alive_in(living.as_ref(), &mut *self.host);
                        let mut row = json!({"name":a.name,"role":a.role,"backend":a.backend,"model":a.model,"effort":a.effort,"state":state_of(a, alive, &self.to_resume),"active":a.active.as_deref().map(crate::state::short),"queued":self.state.tickets.iter().filter(|t|t.cook==a.name && t.status=="queued").count(),"unread":self.state.reports.iter().filter(|r|r.cook==a.name && !r.acknowledged).count(),"ctx_percent":a.context.as_ref().and_then(|c|c.percent),"blocked":a.blocked,"ready":a.ready});
                        let active = self.state.tickets.iter().find(|t| a.active.as_ref() == Some(&t.id));
                        if let Some(at) = active.and_then(|t| t.queued_at) {
                            row["active_seconds"] = json!(crate::pause::now().saturating_sub(at));
                        }
                        if let Some(seconds) = delivering_seconds(&self.home, &self.state, a) {
                            row["delivering_seconds"] = json!(seconds);
                        }
                        if let Some(limits) = a.context.as_ref().and_then(|c| c.rate_limits.as_ref()) {
                            row["rate_limits"] = limits.clone();
                        }
                        if let Some(account) = &a.account {
                            row["account"] = json!(account);
                        }
                        if a.name == "sous" && a.role == "sous" && a.backend == Backend::Claude {
                            row["lead_cutover"] = json!({
                                "account": a.account,
                                "moving": a.cutover.as_ref().is_some_and(|p| p.phase != CutoverPhase::Failed),
                            });
                        }
                        if a.permissions != Permissions::Auto {
                            row["permissions"] = json!(a.permissions);
                        }
                        if let Some(provider) = &a.provider {
                            row["provider"] = json!(provider);
                        }
                        row
                    }).collect();
                    let mut status = json!({"kitchen":crate::project::read(&self.home)?,"kitchen_id":self.home.file_name().map(|s|s.to_string_lossy()),"attach_command":attach,"wiki":crate::project::wiki(&self.home)?.0,"notes":self.home.join("notes"),"agents":agents,"unread":self.state.reports.iter().filter(|r|!r.acknowledged).count(),"schedules":self.schedules()});
                    if self.switching_lead() {
                        status["lead_switch"] = self.lead_switch_status();
                    }
                    if !hold::delivering(&self.home, &self.state) {
                        status["delivery"] = hold::describe(&self.home, &self.state);
                    }
                    return Ok(status);
                }
                self.changes.observe(&self.state);
                self.full(true, |_| true, |_| true, |_| true)
            }
            Request::StatusChanges { since, tickets } => {
                if let Some(since) = since {
                    let kitchen = self.home.file_name().unwrap_or_default().to_string_lossy();
                    let after = self.changes.after(since, &kitchen)?;
                    self.changes.observe(&self.state);
                    let (t, r) = (&self.changes.tickets, &self.changes.reports);
                    let t: Vec<_> = t.iter().map(|x| x.0 > after).collect();
                    let r: Vec<_> = r.iter().map(|x| x.0 > after).collect();
                    let l: Vec<_> = self.changes.lifecycle.iter().map(|x| x.0 > after).collect();
                    return self.full(true, |i| t[i], |i| r[i], |i| l[i]);
                }
                let all = &self.state.tickets;
                let mut ids = Vec::new();
                for id in tickets {
                    let mut named: Vec<_> = all.iter().filter(|t| t.id == *id).collect();
                    if named.is_empty() {
                        named = all.iter().filter(|t| short(&t.id) == id).collect();
                    }
                    match named.as_slice() {
                        [] => bail!(
                            "No ticket with ID {id} in this kitchen. Run `kitchen status --full` to find ticket IDs. Tickets finished over {} hours ago are in {}.",
                            crate::state::RETENTION_SECS / 3600,
                            self.home.join("archive.jsonl").display()
                        ),
                        [t] => ids.push(&t.id),
                        _ => bail!(
                            "ambiguous ticket {id}: {} tickets have that ID; name one by its full ID",
                            named.len()
                        ),
                    }
                }
                let r = self.state.reports.iter();
                let r: Vec<_> = r
                    .map(|r| r.ticket.as_ref().is_some_and(|id| ids.contains(&id)))
                    .collect();
                let t: Vec<_> = all.iter().map(|t| ids.contains(&&t.id)).collect();
                self.full(false, |i| t[i], |i| r[i], |_| false)
            }
            Request::StatusLatest => {
                let agents = &self.state.agents;
                let held: Vec<_> = agents.values().filter_map(|a| a.active.as_ref()).collect();
                let t: Vec<_> = self
                    .state
                    .tickets
                    .iter()
                    .map(|t| held.contains(&&t.id))
                    .collect();
                let reports = &self.state.reports;
                let mut latest = vec![false; reports.len()];
                for name in agents.keys() {
                    if let Some(i) = reports.iter().rposition(|r| r.cook == *name) {
                        latest[i] = true;
                    }
                }
                self.full(false, |i| t[i], |i| latest[i], |_| false)
            }
            Request::Attach { name: None } => Ok(json!({"attach":self.host.attach_kitchen()?})),
            Request::Attach { name: Some(name) } => {
                let a = self
                    .state
                    .agents
                    .get(name)
                    .with_context(|| self.unknown_agent(name))?;
                let Handle::Hosted(h) = &a.handle else {
                    bail!("UNSUPPORTED: agent already runs in a user terminal");
                };
                Ok(json!({"attach":self.host.attach(h)?}))
            }
            Request::ScheduleAdd(add) => {
                let folder = crate::project::read(&self.home)?.cwd;
                let schedule = Schedule::new(add, crate::pause::now(), folder)?;
                let (name, to) = (&add.name, &add.to);
                if !self.state.agents.contains_key(to) {
                    bail!(
                        "No agent named {to} in this kitchen. Run `kitchen status` to find a name for `--to`."
                    );
                }
                if self.state.schedules.iter().any(|s| s.name == *name) {
                    bail!(
                        "Schedule {name} already exists. Use a different name, or run `kitchen schedule rm -- {name}` before adding a replacement."
                    );
                }
                self.state.schedules.push(schedule);
                self.save()?;
                Ok(json!({"schedule": self.schedules().pop()}))
            }
            Request::ScheduleRm { name } => {
                let index = self.schedule(name)?;
                self.state.schedules.remove(index);
                self.runs.remove(name);
                self.save()?;
                Ok(json!({"removed": name}))
            }
            Request::ScheduleLs => Ok(json!({"schedules": self.schedules()})),
            Request::ScheduleResume { name } => {
                let index = self.schedule(name)?;
                let s = &mut self.state.schedules[index];
                if !self.state.agents.contains_key(&s.to) {
                    bail!(
                        "Could not resume schedule {name} because {} is no longer in this kitchen.",
                        s.to
                    );
                }
                (s.paused, s.failures) = (None, 0);
                let now = crate::pause::now();
                s.next_run = schedule::next_run(&s.when, now, now);
                let resumed = s.public(&self.state.tickets, self.runs.contains_key(name));
                self.save()?;
                Ok(json!({"schedule": resumed}))
            }
            Request::Unknown => bail!("unknown request op"),
            Request::Peek { name, full } => {
                let a = self
                    .state
                    .agents
                    .get(name)
                    .with_context(|| self.unknown_agent(name))?;
                let alive = a.handle.alive(&mut *self.host);
                // A dead pane has no screen to capture; its state already says it exited.
                let screen = if !alive && matches!(a.handle, Handle::Hosted(_)) {
                    String::new()
                } else {
                    a.handle.screen(&*self.host, *full)?
                };
                Ok(
                    json!({"agent":a.name,"state":state_of(a, alive, &self.to_resume),"lines":screen.lines().collect::<Vec<_>>()}),
                )
            }
            Request::Transcript { name } => {
                let a = self
                    .state
                    .agents
                    .get(name)
                    .with_context(|| self.unknown_agent(name))?;
                Ok(serde_json::to_value(crate::transcript::Source {
                    agent: a.name.clone(),
                    backend: a.backend,
                    session: a.session.clone(),
                    path: a.transcript.clone(),
                    codex_home: match a.backend {
                        Backend::Codex => Some(crate::codex::home_of(&self.home, a)?),
                        _ => None,
                    },
                })?)
            }
            Request::Press {
                name,
                key: input,
                expect,
            }
            | Request::PressIn {
                name,
                key: input,
                expect,
                ..
            }
            | Request::Type {
                name,
                text: input,
                expect,
            } => {
                let a = self
                    .state
                    .agents
                    .get(name)
                    .with_context(|| self.unknown_agent(name))?;
                // A line break would submit before the separate Enter in agents that don't take
                // pastes.
                if matches!(request, Request::Type { .. }) && input.contains(['\n', '\r']) {
                    bail!(
                        "type takes one line of text; send Enter with kitchen press NAME Enter --expect TEXT"
                    );
                }
                let screen = a.handle.screen(&*self.host, false)?;
                if expect.is_empty() || !screen.contains(expect) {
                    bail!(
                        "STALE_SCREEN: expected text is no longer on screen; run kitchen peek and retry with current text"
                    );
                }
                let Handle::Hosted(h) = &a.handle else {
                    bail!("UNSUPPORTED: foreground keyboard");
                };
                if matches!(request, Request::Type { .. }) {
                    // The typed text may be a secret, so the reply does not repeat it.
                    self.host.type_text(h, input)?;
                    return Ok(json!({"typed":true}));
                }
                // Last before the key: Claude can close or replace its dialog at any time. The session
                // can't change here, and the mark is as fresh as the delivery mod's file.
                if let Request::PressIn {
                    execution, dialog, ..
                } = request
                {
                    if a.execution != *execution {
                        bail!(
                            "STALE_SESSION: {name} is no longer the session {execution}; nothing was pressed"
                        );
                    }
                    if let Some(mark) = dialog
                        && claude::dialog_mark(&self.home, a).as_ref() != Some(mark)
                    {
                        bail!(
                            "STALE_DIALOG: the dialog this key is for is no longer open on {name}; nothing was pressed"
                        );
                    }
                }
                self.host.press(h, input)?;
                Ok(json!({"pressed":input}))
            }
            Request::Move { name, account } => self.move_agent(name, account.clone()),
            Request::Restart { name } => self.restart_held(name).context("restart refused"),
            Request::LeadModel { model } | Request::RecoverableLeadModel { model } => {
                if matches!(request, Request::RecoverableLeadModel { .. }) {
                    self.can_change_safely()?;
                }
                self.change_lead_model(model)
                    .context("lead model change refused")
            }
            Request::LeadBackend {
                backend,
                model,
                effort,
            } => self
                .move_lead(*backend, model.as_deref(), effort.as_deref())
                .context("lead backend change refused"),
            Request::ConfirmAccount { name } => self.confirm_account(name),
            Request::Cutover { name, account } | Request::RecoverableCutover { name, account } => {
                if matches!(request, Request::RecoverableCutover { .. }) {
                    self.can_change_safely()?;
                }
                self.cutover_lead(name, account.clone())
                    .context("lead cutover refused")
            }
            Request::ClockOut { name } | Request::ClockOutIdle { name } => {
                if name == "sous" {
                    bail!("use close to stop the sous");
                }
                self.drain_events()?;
                let a = self
                    .state
                    .agents
                    .get(name)
                    .with_context(|| self.unknown_agent(name))?;
                if matches!(request, Request::ClockOutIdle { .. })
                    && (a.released.is_some()
                        || self
                            .state
                            .tickets
                            .iter()
                            .any(|t| t.cook == *name && t.is_pending())
                        || a.state(a.handle.alive(&mut *self.host)) != "idle")
                {
                    bail!("not_idle: cook {name} is not idle or has unfinished work");
                }
                let mut warnings = self.codex.retire(a, codex::stop_by());
                warnings.extend(self.hermes.retire(a));
                self.asked_to_end(name, EndedBy::ClockOut);
                self.drain_events()?;
                self.state.agents[name].handle.stop(&mut *self.host)?;
                self.interrupt(name, "cook clocked out", EndedBy::ClockOut);
                let a = self.remove_agent(name);
                claude::retire(&self.home, &a);
                self.save()?;
                Ok(json!({"clocked_out":name,"warnings":warnings}))
            }
            Request::Hold { id } => hold::add(&self.home, id, Some(&self.state)),
            Request::LiftHold { id } => hold::lift(&self.home, id),
            Request::ResumeOnly => self.recover(false, false),
            Request::RecoverChange => self.recover(false, true),
            Request::CheckChangeRecovery => {
                self.can_change_safely()?;
                Ok(recovery::coded(
                    "supported",
                    "This supervisor can recover this lead's change.",
                ))
            }
            Request::StartOver => self.recover(true, false),
            Request::StartDelivery { attempt } => {
                let answer = hold::release(&self.home, &mut self.state, attempt)?;
                self.save()?;
                Ok(answer)
            }
            Request::Close | Request::Suspend => {
                let suspend = *request == Request::Suspend;
                self.runs.clear();
                // Connects to Codex, which a move given up on may need.
                self.drain_events()?;
                let stop_by = codex::stop_by();
                self.abandon_lead_switch(stop_by)?;
                self.drain_events()?;
                // Saved before any agent stops, so a supervisor that dies partway doesn't leave a
                // kitchen someone stopped looking like one that crashed.
                self.state.run_state = Some(if suspend {
                    RunState::Suspended
                } else {
                    RunState::Closed
                });
                self.save()?;
                let mut warnings = Vec::new();
                // An unconfirmed Codex retirement may leave a turn running, so close counts it as not stopped.
                let mut stop_failures = Vec::new();
                // Agents whose shutdown close couldn't confirm; close keeps them for a retry.
                let mut unconfirmed = std::collections::BTreeSet::new();
                for a in self.state.agents.values() {
                    if suspend {
                        warnings.extend(self.codex.interrupt(a, stop_by));
                        warnings.extend(self.hermes.interrupt(a));
                    } else {
                        let mut failures = self.codex.retire(a, stop_by);
                        failures.extend(self.hermes.retire(a));
                        if !failures.is_empty() {
                            unconfirmed.insert(a.name.clone());
                        }
                        stop_failures.extend(failures);
                    }
                }
                let by = if suspend {
                    EndedBy::Restart
                } else {
                    EndedBy::ClockOut
                };
                for name in self.state.agents.keys().cloned().collect::<Vec<_>>() {
                    self.asked_to_end(&name, by);
                }
                self.drain_events()?;
                let processes: Vec<_> = self
                    .state
                    .agents
                    .values()
                    .filter_map(|a| a.handle.process(&*self.host).map(|p| (a.name.clone(), p)))
                    .collect();
                for a in self.state.agents.values_mut() {
                    // Kept past a close that can't confirm the stop, this would start the cook at
                    // the next open.
                    a.restarting = false;
                    if let Err(error) = a.handle.stop(&mut *self.host) {
                        unconfirmed.insert(a.name.clone());
                        stop_failures.push(format!("could not stop agent {}: {error}", a.name));
                    }
                }
                stop_failures.extend(crate::session::wait_for_exit(&processes));
                for (name, process) in &processes {
                    if process.alive() {
                        unconfirmed.insert(name.clone());
                    }
                }
                let stopped = stop_failures.is_empty();
                warnings.extend(stop_failures);
                self.host.close()?;
                self.drain_events()?;
                if suspend {
                    for name in self.state.agents.keys().cloned().collect::<Vec<_>>() {
                        if !unconfirmed.contains(&name) {
                            self.state.cut_off(&name, EndedBy::Restart);
                        }
                    }
                    let stopped =
                        self.state.agents.values().filter(|a| {
                            a.backend == Backend::Claude && !unconfirmed.contains(&a.name)
                        });
                    let stopped: Vec<_> = stopped.map(|a| a.name.clone()).collect();
                    for name in &stopped {
                        self.settle(name, "kitchen suspended");
                    }
                    for a in self.state.agents.values_mut() {
                        a.ready = false;
                        a.startup_deadline = None;
                        a.blocked = None;
                    }
                    self.save()?;
                    for name in &stopped {
                        claude::retire(&self.home, &self.state.agents[name]);
                    }
                } else {
                    let names: Vec<_> = self
                        .state
                        .agents
                        .keys()
                        .filter(|name| !unconfirmed.contains(*name))
                        .cloned()
                        .collect();
                    for name in names {
                        self.interrupt(&name, "kitchen closed", EndedBy::ClockOut);
                        self.remove_agent(&name);
                    }
                    if self.home.join("notes").exists() {
                        fs::remove_dir_all(self.home.join("notes"))?;
                    }
                }
                self.state.suspended = suspend;
                self.closing = true;
                self.save()?;
                if suspend {
                    return Ok(json!({"suspended":true,"warnings":warnings}));
                }
                // This supervisor has held the lifecycle lock since it started, so no open can
                // take the kitchen between its shutdown and its deletion.
                let mut response = json!({"closed":true,"stopped":stopped});
                if let Some(worktree) = crate::project::remove_worktree(&self.home, stopped)? {
                    response["worktree"] = worktree;
                }
                // An agent that may still run keeps its record, so a later close can find it.
                let kept = if stopped {
                    match crate::project::forget(&self.home) {
                        Ok(0) => None,
                        Ok(1) => {
                            warnings.push("1 unread report was deleted with the kitchen".into());
                            None
                        }
                        Ok(unread) => {
                            warnings.push(format!(
                                "{unread} unread reports were deleted with the kitchen"
                            ));
                            None
                        }
                        Err(error) => Some((format!("{error:#}"), "")),
                    }
                } else {
                    Some((
                        "an agent may still be running".into(),
                        " once it has stopped",
                    ))
                };
                // The retry names the kitchen, so it closes this one wherever it is run from.
                if let Some((reason, when)) = kept {
                    let id = self.home.file_name().unwrap_or_default().to_string_lossy();
                    warnings.push(format!(
                        "The kitchen wasn't deleted: {reason}. Run kitchen close --kitchen-id {id} again{when}."
                    ));
                }
                response["deleted"] = json!(!self.home.exists());
                response["warnings"] = json!(warnings);
                Ok(response)
            }
        }
    }
    fn hook(&mut self, e: &Value, key: &str) {
        for (name, fact) in claude::signals(&self.state, e, key) {
            self.event(&name, fact);
        }
    }

    fn check_in(&mut self, name: &str) {
        if name == "sous" {
            self.finish_lead_switch();
        }
        let a = self.state.agents.get_mut(name).unwrap();
        if let Some(plan) = &a.cutover {
            if plan.phase != CutoverPhase::AwaitingMailbox {
                return;
            }
            let plan = a.cutover.take().unwrap();
            let what = plan.changes();
            (a.account, a.binding) = (plan.account, plan.binding);
            if plan.model.is_some() {
                a.model = plan.model;
            }
            if plan.interrupted {
                self.tell_lead(format!(
                    "Your {what} changed while you were working. Continue the interrupted work from this conversation. Check what already happened before repeating any action."
                ));
            }
        }
        self.state.check_in(name);
    }

    /// Ends what the agent had open in the conversation its Claude has left.
    fn switched(&mut self, name: &str) {
        let a = self.state.agents.get_mut(name).unwrap();
        a.busy = false;
        a.prompt = None;
        a.blocked = None;
        a.ticket_prompt = None;
        a.context = None;
        if !requeue_unclaimed(&self.home, a, &mut self.state.tickets)
            && let Some(id) = a.active.take()
        {
            self.state.report_cut_off(
                &id,
                "conversation switched before the ticket finished; send a new ticket if needed"
                    .into(),
                EndedBy::Interrupt,
            );
        }
    }

    fn event(&mut self, name: &str, kind: Lifecycle<'_>) {
        if name == "sous"
            && let Lifecycle::RecoveryFailed { text, .. } = &kind
            && self.lead_failed(text)
        {
            return;
        }
        let Some(a) = self.state.agents.get_mut(name) else {
            return;
        };
        if a.cutover.as_ref().is_some_and(|p| p.failed_replacement) {
            return;
        }
        let codex_lead = name == "sous" && a.backend == Backend::Codex;
        match kind {
            Lifecycle::Started { session } => {
                let ready = a.backend != Backend::Claude || claude::mod_ready(&self.home, a);
                let changed = a.conversation() != session;
                if let Some(plan) = &mut a.cutover
                    && plan.checking_replacement()
                {
                    if changed {
                        self.fail_lead_cutover("Claude started a different conversation. The saved sous conversation and queue were kept.".into());
                        return;
                    }
                    plan.phase = CutoverPhase::AwaitingMailbox;
                    if ready {
                        self.check_in(name);
                    }
                    return;
                }
                if a.copy.is_none() || changed {
                    (a.session, a.copy) = (Some(session.into()), None);
                }
                if changed {
                    self.switched(name);
                }
                if ready {
                    self.check_in(name);
                }
            }
            Lifecycle::Copied {
                session,
                transcript,
            } => {
                a.copy = Some(Copied {
                    session: session.into(),
                    transcript: transcript.into(),
                });
                let ready = claude::mod_ready(&self.home, a);
                match &mut a.cutover {
                    Some(plan) if plan.checking_replacement() => {
                        plan.phase = CutoverPhase::AwaitingMailbox;
                    }
                    _ => self.switched(name),
                }
                if ready {
                    self.check_in(name);
                }
            }
            Lifecycle::Prompt {
                prompt,
                tickets,
                attempt,
            } => {
                // It ends a Stop, whose marker may be gone before a poll could say so.
                if let Some(key) = attempt::held_key(&self.state.tickets, a)
                    && a.blocked.as_ref().is_some_and(|b| b.id == claude::STOPPED)
                {
                    claude::restart_wait(&self.home, a, &key);
                }
                a.blocked = None;
                a.busy = true;
                a.paused = None;
                a.prompt = prompt.map(String::from);
                if a.prompt.is_some() {
                    a.last_observed_turn.clone_from(&a.prompt);
                }
                if let Some(plan) = &mut a.cutover
                    && matches!(
                        plan.phase,
                        CutoverPhase::Requested | CutoverPhase::Stopping | CutoverPhase::Failed
                    )
                {
                    plan.interrupted = true;
                }
                // A turn starts only once the one before it ended, so a released turn is over.
                if prompt.is_some() && a.released.is_some() && a.prompt != a.released {
                    a.released = None;
                }
                // Another prompt hook may still refuse the ticket: the mod's accepted file, not
                // this hook, says its turn started.
                let latest = |id: &String| {
                    let t = self.state.tickets.iter().find(|t| t.id == *id);
                    t.is_none_or(|t| t.is_latest(attempt))
                };
                if let Some(id) = &a.active
                    && name != "sous"
                    && latest(id)
                    && tickets
                        .iter()
                        .any(|marker| *marker == id || *marker == crate::state::short(id))
                {
                    a.ticket_prompt = a.prompt.clone();
                }
                let execution = a.execution.clone();
                if let (Some(turn), Some(label)) = (prompt, tickets.first()) {
                    self.state.turn_started(&execution, label, attempt, turn);
                }
            }
            Lifecycle::Blocked {
                again,
                prompt,
                text,
            } => {
                let running = [&a.prompt, &a.released]
                    .iter()
                    .any(|turn| turn.as_deref() == Some(prompt));
                let told = again && (!running || a.permission_prompt().is_some());
                if running && !told {
                    self.state
                        .block(name, BlockKind::Approval, prompt.into(), text);
                } else if !told && name != "sous" {
                    // Work an ended turn left in the background asks. Only a turn's end lifts a
                    // block, so one here would hold the queue for good.
                    let key = format!("attention:{}", uuid::Uuid::new_v4());
                    let text = format!("{text}\nLook at its screen with kitchen peek {name}.");
                    self.state.untracked(name, key, text, "blocked");
                }
            }
            Lifecycle::UiRead => {
                if !matches!(a.handle, Handle::Starting) && a.startup_deadline.is_some() {
                    self.check_in(name);
                }
            }
            Lifecycle::Approval { id, text } => {
                // One sent again, as after a reconnect, is no news. A restarted daemon numbers its
                // requests from the start, but not within a turn.
                let turn = a.prompt.as_deref().unwrap_or_default();
                let key = format!("approval:{}:{turn}:{id}", a.execution);
                let mut reports = self.state.reports.iter();
                if a.permission_prompt().is_some()
                    && reports.any(|r| r.cook == name && r.prompt.as_ref() == Some(&key))
                {
                    return;
                }
                let report = format!("{text}\nLook at its screen with kitchen peek {name}.");
                let kind = BlockKind::Approval;
                self.state.block_with(name, kind, id, text, report, key);
            }
            Lifecycle::Finished {
                prompt,
                text,
                silent,
            } => {
                if let Some(plan) = &mut a.cutover
                    && matches!(
                        plan.phase,
                        CutoverPhase::Requested | CutoverPhase::Stopping | CutoverPhase::Failed
                    )
                    && (a.prompt.as_deref() == Some(prompt)
                        || (!a.busy && a.released.as_deref() == Some(prompt)))
                {
                    plan.interrupted = false;
                }
                self.state
                    .finish_turn(name, Some(prompt), text, "completed", silent);
            }
            Lifecycle::Failed { key, prompt, text } => {
                if self
                    .state
                    .reports
                    .iter()
                    .any(|r| r.cook == name && r.prompt.as_deref() == Some(key))
                {
                    return;
                }
                let tracked = a.ticket_prompt.is_some()
                    && a.ticket_prompt.as_deref() == prompt.or(a.prompt.as_deref());
                if !tracked && let Some(turn) = prompt {
                    self.state.turn_ended(name, turn, &text, "failed");
                }
                let a = self.state.agents.get_mut(name).unwrap();
                if prompt.is_some() && !tracked && prompt != a.prompt.as_deref() {
                    a.end_released(prompt);
                    return;
                }
                a.paused = Some(text.clone());
                if prompt.is_none() || prompt == a.prompt.as_deref() {
                    // Claude runs one turn at a time, so a released one is over too.
                    a.released = None;
                    a.busy = false;
                    a.prompt = None;
                    a.blocked = None;
                }
                if tracked {
                    a.ticket_prompt = None;
                    if let Some(id) = a.active.take() {
                        self.state.report(&id, text, "paused");
                        if let Some(report) = self
                            .state
                            .reports
                            .iter_mut()
                            .rev()
                            .find(|r| r.ticket.as_deref() == Some(&id))
                        {
                            report.prompt = Some(key.into());
                        }
                    }
                } else if name != "sous" {
                    self.state.untracked(name, key.into(), text, "paused");
                }
            }
            Lifecycle::Ready(true) => {
                a.ready = a.startup_deadline.is_none() && a.handle.alive(&mut *self.host)
            }
            Lifecycle::Ready(false) | Lifecycle::Ended => a.ready = false,
            // A released turn stays released; only its end is reported.
            Lifecycle::TurnStarted(id) if a.released.as_ref() == Some(&id) => {}
            Lifecycle::TurnStarted(id) => {
                a.busy = true;
                // Someone typed at a sous whose last turn failed, so it can go on.
                if codex_lead {
                    a.paused = None;
                }
                a.prompt = Some(id.clone());
                a.last_observed_turn = Some(id);
            }
            Lifecycle::Context(usage) => a.context = Some(usage),
            Lifecycle::Transcript(path) => a.transcript = Some(path.into()),
            Lifecycle::Checkpoint(turns) => a.reported_turns = Some(turns),
            Lifecycle::CheckedIn => self.check_in(name),
            // Its queue waits; the report key is the stop's mark, so one stop is reported once.
            Lifecycle::Stopped(Some(mark)) => {
                let text = format!(
                    "Cook {name} was stopped (Esc or Ctrl+C). Its Claude takes no kitchen tickets until someone types at it, so its queue waits.\nTo resume, type any line and press Enter: `kitchen type {name} ok --expect ❯`, then `kitchen press {name} Enter --expect ok`. Its queued tickets then go out on their own."
                );
                if a.is_stalled() {
                    a.blocked = None;
                }
                a.blocked.get_or_insert(crate::state::Blocked {
                    id: claude::STOPPED.into(),
                    kind: Some(BlockKind::Stopped),
                    reason: "stopped; Claude takes no tickets until someone types at it".into(),
                    since: crate::pause::now(),
                    reported: true,
                    behind: None,
                });
                self.state
                    .untracked(name, claude::stop_key(&mark), text, "blocked");
            }
            Lifecycle::Stopped(None) => {
                a.blocked = None;
                if let Some(key) = attempt::held_key(&self.state.tickets, a) {
                    claude::restart_wait(&self.home, a, &key);
                }
            }
            Lifecycle::Dialog(Some(mark)) => {
                let text = format!(
                    "Cook {name} is held by a Claude dialog (an account choice after a login change, or the usage-limit menu, for example), so its queue waits until the dialog closes. Read it with kitchen peek {name} before pressing any key, since Enter takes the highlighted choice, then answer it with kitchen press {name} KEY --expect TEXT."
                );
                let reason = "held by a Claude dialog; tickets wait until it closes";
                let (id, key) = (claude::DIALOG.into(), claude::dialog_key(&mark));
                let kind = BlockKind::Approval;
                self.state
                    .block_with(name, kind, id, reason.into(), text, key);
            }
            // Told only while the block is the dialog's own. A Stop comes back from its marker.
            Lifecycle::Dialog(None) => {
                a.blocked = a.blocked.take().and_then(|b| b.behind).map(|b| *b);
                if let Some(key) = attempt::held_key(&self.state.tickets, a) {
                    claude::restart_wait(&self.home, a, &key);
                }
            }
            Lifecycle::Delivery { ticket, taken } => {
                let Some(t) = self.state.tickets.iter_mut().find(|t| t.id == ticket) else {
                    return;
                };
                // An outcome after the timeout settles what the timeout left blocked.
                if a.blocked.as_ref().is_some_and(|b| b.id == ticket) {
                    a.blocked = None;
                }
                match taken {
                    Taken::Accepted => {
                        t.accepted(None);
                        if name == "sous" {
                            (t.status, a.active) = ("completed".into(), None);
                            t.finished_at = Some(crate::pause::now());
                        } else {
                            t.status = "delivered".into();
                        }
                    }
                    Taken::NotSubmitted(_) | Taken::Unknown(_) => {
                        // A turn someone typed at a cook goes on; only the refused prompt's own is
                        // over. The sous's prompts aren't matched to its tickets.
                        if name == "sous" || a.prompt == a.ticket_prompt || a.prompt.is_none() {
                            // After an error the turn may still run; its answer is then late.
                            if name != "sous" && matches!(taken, Taken::Unknown(_)) {
                                a.released = a.prompt.take().or(a.released.take());
                            }
                            (a.busy, a.prompt) = (false, None);
                        }
                        (a.active, a.ticket_prompt) = (None, None);
                        match taken {
                            // Once more, in case it was only this try; then someone should know.
                            Taken::NotSubmitted(_) if !t.not_submitted_before() => {
                                t.wait_again(Outcome::NotSubmitted)
                            }
                            Taken::NotSubmitted(why) => {
                                t.settle(Outcome::NotSubmitted);
                                let why = format!("Claude refused the ticket twice: {why}");
                                self.state.report(&ticket, why, "failed");
                            }
                            Taken::Unknown(why) => {
                                // The error of a Claude that has gone is how its end looked from inside.
                                if !a.handle.alive(&mut *self.host) {
                                    t.cut_off(EndedBy::Restart);
                                }
                                t.settle(Outcome::Unknown);
                                let why = format!(
                                    "Claude gave an error while it was handed the ticket, so the ticket may have run: {why}\nKitchen did not send it again. Check the agent's conversation before you do, with `kitchen resend {}`.",
                                    short(&ticket)
                                );
                                self.state.report(&ticket, why, "interrupted");
                            }
                            Taken::Accepted => unreachable!(),
                        }
                    }
                }
            }
            // The sous's turn, if it ran, needs nothing more, so its queue moves on; a turn of
            // its own that is running stays tracked. A cook's reply would end its ticket, so a
            // cook waits for the operator.
            Lifecycle::Unconfirmed { ticket } => {
                let short = crate::state::short(&ticket);
                let lost = format!(
                    "Kitchen could not confirm delivery of ticket {short} after two minutes."
                );
                if name == "sous" {
                    a.active = None;
                    if a.prompt.is_none() {
                        a.busy = false;
                    }
                    let text = format!(
                        "Kitchen stopped waiting for confirmation of ticket {short} after two minutes. The ticket may already have run or may still start. Check the sous's conversation before sending it again."
                    );
                    self.state.report_cut_off(&ticket, text, EndedBy::Delivery);
                } else {
                    let text = format!(
                        "{lost}\nCheck the cook's screen with `kitchen peek {name}`. To let its queue continue, run `kitchen release {name}`. The original ticket may still start after release."
                    );
                    let reason =
                        format!("{lost} Run `kitchen peek {name}` before releasing the cook.");
                    let key = format!("attention:{}", uuid::Uuid::new_v4());
                    let kind = BlockKind::Unconfirmed;
                    self.state.block_with(name, kind, ticket, reason, text, key);
                }
            }
            // It cannot have run, so it counts as queued, but it stays posted: a mod that starts
            // polling again takes it and ends the block. Any other prompt clears the block too; while the post still waits it comes
            // back, and one wait is reported once.
            Lifecycle::Unclaimed { ticket, posted } => {
                let key = attempt::held_key(&self.state.tickets, a);
                if key.is_none_or(|key| {
                    claude::pickup(&self.home, a, &key) != claude::Pickup::Waiting
                }) {
                    return;
                }
                if a.prompt.is_none() {
                    a.busy = false;
                }
                if let Some(t) = self.state.tickets.iter_mut().find(|t| t.id == ticket) {
                    t.status = "queued".into();
                }
                let short = crate::state::short(&ticket);
                let stalled = "Claude stopped picking up tickets";
                // Read now: a restart removes the mailbox.
                let check = claude::last_check(&self.home, a)
                    .map(|check| format!(" Its delivery mod's last record, {check}."))
                    .unwrap_or_default();
                let text = format!(
                    "Cook {name} did not take ticket {short} within two minutes. {stalled}.{check} The ticket still waits, and goes out on its own if {name} starts taking tickets again. If it doesn't, restart only this cook, keeping its conversation and queue: quit its Claude with /exit in its window (`kitchen attach {name}`; close any open dialog first), then run `kitchen open --resume`."
                );
                let reason = format!(
                    "{stalled}; its ticket waits and goes out if it starts again. If it doesn't, restart the cook."
                );
                let key = format!("unclaimed:{ticket}:{posted}");
                let kind = BlockKind::Unclaimed;
                self.state.block_with(name, kind, ticket, reason, text, key);
            }
            Lifecycle::Claimed { ticket } => {
                if let Some(key) = attempt::held_key(&self.state.tickets, a) {
                    claude::restart_wait(&self.home, a, &key);
                }
                if a.is_stalled() {
                    a.blocked = None;
                }
                a.busy = true;
                if let Some(t) = self.state.tickets.iter_mut().find(|t| t.id == ticket) {
                    t.status = "delivering".into();
                }
            }
            Lifecycle::Notice { key, text, outcome } => {
                // About a conversation kitchen doesn't know, so not a reason to hold the sous.
                if outcome == "blocked" && !codex_lead {
                    a.paused = Some(text.clone());
                }
                self.state.untracked(name, key, text, outcome);
            }
            Lifecycle::RecoveryFailed {
                mut text,
                interrupted,
            } => {
                if codex_lead {
                    text.push_str("\nTo go on, run kitchen suspend and then kitchen open --resume, or move the sous with kitchen lead-model --backend claude.");
                }
                a.ready = false;
                a.paused = Some(text.clone());
                let key = format!("{}:recovery", a.execution);
                if interrupted {
                    let prompt = a.prompt.clone();
                    // Kitchen stopped the turn because it could not pick it up again.
                    self.state.cut_off(name, EndedBy::Restart);
                    let a = &self.state.agents[name];
                    let bootstrap = matches!(a.handle, Handle::Starting);
                    self.state.finish_turn(
                        name,
                        prompt.as_deref(),
                        text.clone(),
                        "interrupted",
                        false,
                    );
                    if bootstrap {
                        self.state.untracked(name, key, text, "interrupted");
                    }
                } else {
                    self.state.untracked(name, key, text, "blocked");
                }
            }
            Lifecycle::TurnFinished {
                id,
                outcome,
                text,
                silent,
                ended_by,
            } => {
                // A released turn may end after newer turns, so it never moves the history marker.
                let released = a.released.as_deref() == Some(&id);
                if let Some(by) = ended_by {
                    self.state.turn_cut_off(name, &id, by);
                }
                if !self
                    .state
                    .finish_turn(name, Some(&id), text.clone(), &outcome, silent)
                {
                    return;
                }
                let a = self.state.agents.get_mut(name).unwrap();
                if !released {
                    a.last_observed_turn = Some(id);
                }
                if matches!(a.handle, Handle::Starting) {
                    let failure = if outcome == "completed" {
                        match adapter(
                            &mut self.claude,
                            &mut self.codex,
                            &mut self.agy,
                            &mut self.hermes,
                            a.backend,
                        )
                        .launch(&self.home, a, false)
                        .and_then(|launch| self.host.start(&launch))
                        {
                            Ok(handle) => {
                                a.handle = Handle::Hosted(handle);
                                a.ready = false;
                                a.startup_deadline = Some(crate::pause::now() + 30);
                                None
                            }
                            Err(error) => Some(format!(
                                "{:?} role finished but UI launch failed: {error:#}",
                                a.backend
                            )),
                        }
                    } else {
                        Some(format!("{:?} role bootstrap {outcome}: {text}", a.backend))
                    };
                    if let Some(text) = failure {
                        let fact = if a.backend == Backend::Hermes {
                            self.hermes.retire(a);
                            Lifecycle::RecoveryFailed {
                                text: format!("{text}\nClock out and rehire {name} to continue."),
                                interrupted: true,
                            }
                        } else {
                            self.codex.failed(a, text)
                        };
                        self.event(name, fact);
                    }
                } else if outcome == "failed" {
                    a.paused = Some(text);
                }
            }
        }
    }
    /// The hook events not taken in yet, oldest first.
    fn waiting_events(&self) -> Result<Vec<(PathBuf, Value)>> {
        let mut events = Vec::new();
        for entry in fs::read_dir(self.home.join("events"))? {
            let path = entry?.path();
            if path.extension().is_some_and(|x| x == "json") {
                let event = serde_json::from_slice(&fs::read(&path)?)?;
                events.push((path, event));
            }
        }
        // Files may be enumerated out of order. Hooks carry their submission order in the spool name.
        events.sort_by(|(a, _), (b, _)| a.cmp(b));
        Ok(events)
    }
    fn drain_events(&mut self) -> Result<()> {
        let mut filled_context = false;
        for a in self.state.agents.values_mut() {
            if a.cutover.as_ref().is_some_and(|p| p.failed_replacement) {
                continue;
            }
            let adapter = adapter(
                &mut self.claude,
                &mut self.codex,
                &mut self.agy,
                &mut self.hermes,
                a.backend,
            );
            if let Some(usage) = adapter.context(&self.home, a) {
                a.context = Some(usage);
                for report in self.state.reports.iter_mut().filter(|r| {
                    r.cook == a.name
                        && r.execution.as_deref() == Some(a.execution.as_str())
                        && r.context.is_none()
                }) {
                    report.context = a.context.clone();
                    filled_context = true;
                }
            }
        }
        if filled_context {
            self.save()?;
        }
        // Events are durable until the state change has been saved.
        for (path, e) in self.waiting_events()? {
            let of_attempt = (self.attempt.as_ref()).is_some_and(|a| e["execution"] == a.execution);
            if of_attempt || (self.opening.as_ref()).is_some_and(|o| !o.takes(&path, &e)) {
                continue;
            }
            self.hook(
                &e,
                path.file_name()
                    .unwrap()
                    .to_str()
                    .context("invalid event filename")?,
            );
            if let Some(opening) = &mut self.opening {
                opening.took(path);
                continue;
            }
            self.save()?;
            fs::remove_file(path)?;
        }
        let mut agents = self.state.agents.values_mut();
        if agents.any(|a| a.keep_copy()) {
            self.save()?;
        }
        let hears = |opening: &Option<opening::Opening>, backend, name: Option<&str>| {
            (opening.as_ref()).is_none_or(|o| o.hears(backend, name))
        };
        for &backend in <Backend as clap::ValueEnum>::value_variants() {
            if !hears(&self.opening, backend, None) {
                continue;
            }
            let events = adapter(
                &mut self.claude,
                &mut self.codex,
                &mut self.agy,
                &mut self.hermes,
                backend,
            )
            .poll(&self.home, &self.state)?;
            if !events.is_empty() {
                for (name, fact) in events {
                    if hears(&self.opening, backend, Some(&name)) {
                        self.event(&name, fact);
                    }
                }
                self.save()?;
            }
        }
        self.take_back_answered()
    }
    /// Takes back a ticket sent again whose earlier attempt answered before this one was taken.
    fn take_back_answered(&mut self) -> Result<()> {
        let answered = |t: &Ticket| self.state.standing(t) == Standing::Finished;
        let held: Vec<_> = (self.state.agents.values())
            .filter(|a| (self.state.tickets.iter()).any(|t| t.is_posted_to(a) && answered(t)))
            .map(|a| a.name.clone())
            .collect();
        for name in held {
            let a = self.state.agents.get_mut(&name).unwrap();
            if requeue_unclaimed(&self.home, a, &mut self.state.tickets) {
                a.busy = a.prompt.is_some();
                self.save()?;
            }
        }
        Ok(())
    }
    fn schedules(&self) -> Vec<Value> {
        self.state
            .schedules
            .iter()
            .map(|s| s.public(&self.state.tickets, self.runs.contains_key(&s.name)))
            .collect()
    }
    fn schedule(&self, name: &str) -> Result<usize> {
        let found = self.state.schedules.iter().position(|s| s.name == name);
        found.with_context(|| format!("unknown schedule {name}; kitchen schedule ls lists them"))
    }
    /// Takes in each schedule's last result, then fires each one due at `now`. A firing's ticket
    /// and the schedule's new state are saved together, so a restart neither repeats nor loses it.
    fn fire_schedules(&mut self, now: u64) -> Result<()> {
        let finished: Vec<_> = (self.runs.iter_mut())
            .filter_map(|(name, run)| Some((name.clone(), run.finished()?)))
            .collect();
        for (name, ran) in finished {
            self.runs.remove(&name);
            let index = self.schedule(&name)?;
            let mut s = self.state.schedules[index].clone();
            if let Some(pause) = self.ran(&mut s, ran, now) {
                self.pause(&mut s, pause, now);
            }
            self.state.schedules[index] = s;
            self.save()?;
        }
        // A run that falls due meanwhile starts once, afterwards, as after a suspend.
        if !hold::delivering(&self.home, &self.state) {
            return Ok(());
        }
        for index in 0..self.state.schedules.len() {
            // Most ticks have nothing to do: look before copying the schedule.
            let s = &self.state.schedules[index];
            let ended = ended(s, &self.state.tickets).map(|t| (t.id.clone(), t.status.clone()));
            if s.paused.is_some() || (ended.is_none() && now < s.next_run) {
                continue;
            }
            // A run for a cook that is coming back waits for it, rather than being skipped.
            if self.resumes_later(&s.to) {
                continue;
            }
            let mut s = s.clone();
            let counted = ended.map(|(id, status)| count(&mut s, id, &status));
            // Why it pauses, and the notice that tells the sous.
            let mut pause = None;
            if let Some(last) = counted
                .as_ref()
                .filter(|_| s.failures >= schedule::FAILURES)
            {
                let reason = format!(
                    "three unsuccessful cook runs without a completed run between them; the last {last}"
                );
                let notice = format!(
                    "Schedule {0} paused after three unsuccessful cook runs without a completed run between them. Check ticket {1}. After fixing the cause, run `kitchen schedule resume -- {0}`.",
                    s.name,
                    crate::state::short(s.counted.as_deref().expect("count sets counted"))
                );
                pause = Some((reason, notice));
            } else if now >= s.next_run {
                s.next_run = schedule::next_run(&s.when, s.next_run, now);
                let waiting = |id: &String| {
                    let t = self.state.tickets.iter().find(|t| t.id == *id);
                    t.is_some_and(Ticket::is_pending)
                };
                let skip = match self.state.agents.get(&s.to) {
                    None => {
                        pause = Some(gone(&s));
                        None
                    }
                    // A command runs whatever its target is doing; a failure's ticket waits.
                    Some(_) if s.command.is_some() && self.runs.contains_key(&s.name) => {
                        Some("previous run still running")
                    }
                    Some(_) if s.command.is_some() => {
                        match schedule::Run::start(s.command.as_ref().unwrap(), now) {
                            Ok(run) => drop(self.runs.insert(s.name.clone(), run)),
                            Err(e) => {
                                let ran = schedule::Ran {
                                    at: now,
                                    result: format!("could not start: {e}"),
                                    seconds: 0,
                                    tail: String::new(),
                                };
                                pause = self.ran(&mut s, ran, now);
                            }
                        }
                        None
                    }
                    Some(a)
                        if !matches!(a.handle, Handle::Starting)
                            && !a.handle.alive(&mut *self.host) =>
                    {
                        Some("target stopped")
                    }
                    Some(_) if s.last_ticket.as_ref().is_some_and(waiting) => {
                        Some("previous ticket unfinished")
                    }
                    Some(_) => {
                        let text = format!("Scheduled run: {}\n{}", s.name, s.text);
                        s.last_ticket = Some(self.queue(&s.to, &s.name, text, false, now));
                        None
                    }
                };
                if let Some(reason) = skip {
                    s.last_skip = Some(schedule::Skip {
                        at: now,
                        reason: reason.into(),
                    });
                }
            }
            if let Some(pause) = pause {
                self.pause(&mut s, pause, now);
            }
            self.state.schedules[index] = s;
            self.save()?;
        }
        Ok(())
    }
    fn pause(&mut self, s: &mut Schedule, (reason, notice): (String, String), now: u64) {
        s.paused = Some(reason);
        self.queue("sous", &s.name, notice, true, now);
    }
    /// Takes in a command's result: a failure tickets the target, and a third in a row, or a
    /// target that has left, returns the pause.
    fn ran(&mut self, s: &mut Schedule, ran: schedule::Ran, now: u64) -> Option<(String, String)> {
        let c = s.command.as_mut().expect("only command schedules run");
        let failed = format!(
            "Scheduled command failed: {}\nFolder: {}\nResult: {} after {}s\nLast output:\n{}",
            s.name,
            c.cwd.display(),
            ran.result,
            ran.seconds,
            ran.tail
        );
        let result = ran.result.clone();
        c.last = Some(ran);
        if result == "exit 0" {
            s.failures = 0;
            return None;
        }
        if !self.state.agents.contains_key(&s.to) {
            return Some(gone(s));
        }
        let id = self.queue(&s.to, &s.name, failed, false, now);
        s.last_ticket = Some(id.clone());
        s.failures += 1;
        (s.failures >= schedule::FAILURES).then(|| {
            let notice = format!(
                "Schedule {0} paused after three failed runs in a row. Check ticket {1}. After fixing the cause, run `kitchen schedule resume -- {0}`.",
                s.name,
                crate::state::short(&id)
            );
            (format!("three failed runs in a row; the last {result}"), notice)
        })
    }
    /// Queues a schedule's ticket without the admission check, so a notice waits for a sous
    /// that is down.
    fn queue(&mut self, to: &str, schedule: &str, text: String, notice: bool, now: u64) -> String {
        let id = self.state.ticket_id();
        self.state.tickets.push(Ticket {
            id: id.clone(),
            cook: to.into(),
            text,
            status: "queued".into(),
            origin: None,
            reply_to: None,
            from: Some(format!("schedule:{schedule}")),
            notice,
            queued_at: Some(now),
            finished_at: None,
            uid: Some(attempt::uid(&self.home)),
            attempts: vec![],
        });
        id
    }
    fn tick(&mut self) -> Result<()> {
        self.drain_events()?;
        self.resume_cooks()?;
        if self.last_prune.is_none_or(|at| at.elapsed() >= PRUNE_EVERY) {
            self.last_prune = Some(std::time::Instant::now());
            // Housekeeping: a failed prune leaves the state whole and is tried again later.
            if let Err(e) = self.prune_state(crate::pause::now()) {
                eprintln!("{e:#}");
            }
            for a in self.state.agents.values() {
                if a.backend == Backend::Claude
                    && claude::mailbox(&self.home, a).exists()
                    && let Err(e) = claude::clear_settled(&self.home, a, &self.state)
                {
                    eprintln!("clearing {}'s mailbox: {e:#}", a.name);
                }
            }
        }
        self.relaunch_without_mod()?;
        self.step_lead_switch()?;
        self.fire_schedules(crate::pause::now())?;
        let now = crate::pause::now();
        let overdue: Vec<_> = self
            .state
            .agents
            .values()
            // A session waiting its turn to be relaunched has not been asked to check in yet.
            .filter(|a| {
                a.startup_deadline.is_some_and(|deadline| now >= deadline)
                    && a.blocked.is_none()
                    && !self.resumes_later(&a.name)
                    && !self.awaits_relaunch(a)
                    && !(a.name == "sous" && self.switching_lead())
            })
            .map(|a| a.name.clone())
            .collect();
        let changed = !overdue.is_empty();
        for name in overdue {
            let a = self.state.agents.get_mut(&name).unwrap();
            if let Some(plan) = &a.cutover {
                let what = plan.changes();
                self.fail_lead_cutover(format!(
                    "The sous did not check in on the saved conversation after its change of {what}."
                ));
                continue;
            }
            let reason = match a.backend {
                Backend::Claude if !claude::mailbox(&self.home, a).exists() => match a.released {
                    Some(_) => format!(
                        "{name}'s Claude has a turn that was released or interrupted, and kitchen hasn't seen it end, so it doesn't restart {name} on the delivery mod by itself. To restart it now with its conversation, run kitchen restart {name}. If that turn is still running, this ends it."
                    ),
                    None => format!(
                        "{name}'s Claude is still in a turn it began before kitchen's update, so it can't take tickets yet. Kitchen restarts it on the delivery mod, with its conversation, when the turn ends."
                    ),
                },
                Backend::Claude => claude::startup_problem(),
                _ => "No startup check-in within 30 seconds; the agent may be waiting at a popup."
                    .into(),
            };
            a.ready = false;
            self.state
                .block(&name, BlockKind::Startup, "startup".into(), reason);
        }
        let names: Vec<_> = self.state.agents.keys().cloned().collect();
        if changed {
            self.save()?;
        }
        if self
            .last_liveness
            .is_none_or(|last| last.elapsed() >= Duration::from_secs(3))
        {
            self.last_liveness = Some(std::time::Instant::now());
            let living = self.living();
            for name in &names {
                let a = &self.state.agents[name];
                let moving = name == "sous" && self.switching_lead();
                if a.cutover.is_some() || moving || self.resumes_later(name) {
                    continue;
                }
                // A Claude cook's queued tickets wait for its next execution, one still posted to
                // this execution aside.
                let outstanding = self.state.tickets.iter().any(|t| {
                    t.cook == *name
                        && t.is_pending()
                        && (t.status != "queued"
                            || a.backend != Backend::Claude
                            || t.is_posted_to(a))
                });
                // A ticket held behind a dialog or a Stop was never posted, so an exit Claude announced
                // is looked for here too, if the cook had checked in, until it is told and the mailbox
                // goes.
                let held = a.backend == Backend::Claude
                    && name != "sous"
                    && claude::mod_ready(&self.home, a)
                    && (self.state.tickets.iter()).any(|t| t.cook == *name && t.status == "queued");
                // One kitchen is restarting exits by design, or is started again if it exits first.
                let restarting =
                    a.restarting || self.relaunch.as_ref().is_some_and(|r| r.name == *name);
                if matches!(a.handle, Handle::Starting) || restarting {
                    continue;
                }
                let starting = a.startup_deadline.is_some();
                if (a.ready || outstanding || held || a.startup_deadline.is_some())
                    && !a.handle.alive_in(living.as_ref(), &mut *self.host)
                {
                    // The turn keeps running in the backend; only its UI is gone.
                    if adapter(
                        &mut self.claude,
                        &mut self.codex,
                        &mut self.agy,
                        &mut self.hermes,
                        a.backend,
                    )
                    .turns_outlive_ui()
                    {
                        let a = self.state.agents.get_mut(name).unwrap();
                        a.ready = false;
                        a.startup_deadline = None;
                        self.save()?;
                        continue;
                    }
                    if a.backend == Backend::Claude {
                        self.settle(name, "agent process exited");
                    } else if !a.ready && a.session.is_some() {
                        self.free(name, "agent process exited", EndedBy::Restart);
                        self.state.session_ended(name);
                    } else {
                        self.interrupt(name, "agent process exited", EndedBy::Restart);
                    }
                    let queued = self.state.tickets.iter();
                    let queued = queued.filter(|t| t.cook == *name && t.status == "queued");
                    let queued = queued.count();
                    let a = self.state.agents.get_mut(name).unwrap();
                    a.ready = false;
                    a.startup_deadline = None;
                    a.busy = false;
                    a.prompt = None;
                    if a.backend == Backend::Claude && (queued > 0 || starting) && name != "sous" {
                        let key = exit_key(&a.execution);
                        let when = if starting {
                            " before it could take tickets"
                        } else {
                            ""
                        };
                        let waits = if queued > 0 {
                            format!("{queued} queued ticket(s) wait, undelivered,")
                        } else {
                            "It takes no tickets".into()
                        };
                        let text = format!(
                            "Cook {name}'s Claude exited{when}. {waits} until kitchen open --resume restarts it."
                        );
                        self.state.untracked(name, key, text, "interrupted");
                    }
                    self.save()?;
                    let a = &self.state.agents[name];
                    if a.backend == Backend::Claude {
                        claude::retire(&self.home, a);
                    }
                }
            }
        }
        for name in names {
            let a = self.state.agents[&name].clone();
            if !a.ready
                || a.busy
                || a.active.is_some()
                || a.paused.is_some()
                || a.blocked.is_some()
                || a.cutover.is_some()
                || (name == "sous" && self.switching_lead())
                // Its tickets go to the Claude that replaces this one.
                || self.awaits_relaunch(&a)
            {
                continue;
            }
            let codex_lead = name == "sous" && a.backend == Backend::Codex;
            let next = codex_lead.then(|| self.next_for_codex_lead(&a));
            if codex_lead && !matches!(next, Some(Some(codex_mail::Item::Ticket(_)))) {
                continue;
            }
            if !adapter(
                &mut self.claude,
                &mut self.codex,
                &mut self.agy,
                &mut self.hermes,
                a.backend,
            )
            .accepts_tickets(&a)
                || (a.backend == Backend::Claude && !claude::mod_ready(&self.home, &a))
            {
                continue;
            }
            let mut pending = self
                .state
                .tickets
                .iter()
                .enumerate()
                .filter(|(_, t)| t.cook == name && t.status == "queued");
            let Some((first, ticket)) = pending.next() else {
                continue;
            };
            // Resume the interrupted lead turn before opening another ticket. The history stays
            // append-only so status cursors continue to name the same records.
            let index = if let Some(Some(codex_mail::Item::Ticket(index))) = next {
                index
            } else if name == "sous" && !is_continuation(ticket) {
                pending
                    .find(|(_, t)| is_continuation(t))
                    .map_or(first, |(i, _)| i)
            } else {
                first
            };
            if !hold::delivering(&self.home, &self.state) {
                break;
            }
            if self.state.standing(&self.state.tickets[index]) != Standing::Waiting {
                self.state.tickets[index].status = "completed".into();
                self.save()?;
                continue;
            }
            let ticket = &mut self.state.tickets[index];
            ticket.prepare(&a.execution, crate::pause::now());
            if a.backend == Backend::Agy {
                // agy names a turn by its delivery, so its answer is matched even if the send fails.
                let turn = Some(ticket.delivery_key());
                ticket.attempts.last_mut().unwrap().turn = turn;
            }
            ticket.status = "delivering".into();
            let t = ticket.clone();
            self.state.agents.get_mut(&name).unwrap().active = Some(t.id.clone());
            self.state.agents.get_mut(&name).unwrap().busy = true;
            self.save()?;
            let delivered = adapter(
                &mut self.claude,
                &mut self.codex,
                &mut self.agy,
                &mut self.hermes,
                a.backend,
            )
            .deliver(&self.home, &a, &t);
            match delivered {
                // A posted Claude ticket stays delivering until its prompt is seen to start.
                Ok(prompt) => {
                    if a.backend != Backend::Claude {
                        self.state.tickets[index].accepted(prompt.clone());
                    }
                    if let Some(turn) = prompt {
                        let a = self.state.agents.get_mut(&name).unwrap();
                        a.prompt = Some(turn.clone());
                        a.ticket_prompt = Some(turn);
                    }
                    if a.backend != Backend::Claude {
                        let ticket = &mut self.state.tickets[index];
                        // A ticket to the sous ends once it has it; nothing reports on it.
                        if name == "sous" {
                            self.lead.mail.took(&t.id);
                            ticket.status = "completed".into();
                            ticket.finished_at = Some(crate::pause::now());
                            let a = self.state.agents.get_mut(&name).unwrap();
                            (a.active, a.ticket_prompt) = (None, None);
                        } else {
                            ticket.status = "delivered".into();
                        }
                    }
                }
                // The runtime may have taken it before the error.
                Err(e) => {
                    let ticket = &mut self.state.tickets[index];
                    if codex_lead {
                        self.lead_ticket_failed(index, &e);
                    } else {
                        ticket.settle(Outcome::Unknown);
                        let text = format!("delivery interrupted: {e}");
                        self.state.report(&t.id, text, "interrupted");
                    }
                    let a = self.state.agents.get_mut(&name).unwrap();
                    a.active = None;
                    a.busy = false;
                    a.prompt = None;
                    a.ticket_prompt = None;
                }
            }
            self.save()?;
        }
        self.drop_fixed_exits()?;
        let Some(sous) = self.state.agents.get("sous").cloned() else {
            return Ok(());
        };
        if !sous.ready || sous.cutover.is_some() || self.switching_lead() {
            return Ok(());
        }
        if sous.backend == Backend::Codex {
            return self.report_to_codex_lead(&sous);
        }
        for index in 0..self.state.reports.len() {
            let r = self.state.reports[index].clone();
            let sent = r.sent_to.as_deref();
            if r.acknowledged
                || sent == Some(sous.conversation())
                || sent.is_some_and(|s| s.starts_with("refused"))
            {
                continue;
            }
            // A report counts as sent once the sous's mod says its turn started. A refused one
            // is not offered again in this conversation; kitchen reports shows why.
            let session = sous.conversation().to_owned();
            let key = report_key(&r.id, &sous);
            match claude::pickup(&self.home, &sous, &key) {
                claude::Pickup::Waiting if !claude::posted(&self.home, &sous, &key) => {}
                claude::Pickup::Accepted => {
                    self.state.reports[index].sent_to = Some(session);
                    self.save()?;
                    continue;
                }
                // A refused prompt never ran, though its prompt hook marked the sous busy.
                claude::Pickup::NotSubmitted(why) | claude::Pickup::Unknown(why) => {
                    self.state.reports[index].sent_to = Some(format!("refused by Claude: {why}"));
                    let s = self.state.agents.get_mut("sous").unwrap();
                    (s.busy, s.prompt) = (false, None);
                    self.save()?;
                    continue;
                }
                _ => continue,
            }
            if !hold::delivering(&self.home, &self.state) {
                continue;
            }
            let text = self.report_text(index);
            // kitchen-view (plugin-view/hooks/view.tsx) draws the row from this text's layout.
            let _ = claude::post(&self.home, &sous, &key, &text);
        }
        Ok(())
    }
    /// The report at `index` as the sous reads it.
    fn report_text(&self, index: usize) -> String {
        let r = &self.state.reports[index];
        let ctx = self
            .state
            .agents
            .get(&r.cook)
            .and_then(|a| a.context.as_ref())
            .and_then(|c| c.percent)
            .or_else(|| r.context.as_ref().and_then(|c| c.percent))
            .map(|n| format!("{n}%"))
            .unwrap_or("unknown".into());
        let shown = crate::state::shown_ids(&self.state.reports)[index];
        format!(
            "From: kitchen-supervisor\nCook {} · ticket {} · ctx={}\nReport {} ({})\n{}\nAcknowledge with: kitchen reports --ack {}",
            r.cook,
            r.ticket
                .as_deref()
                .map(crate::state::short)
                .unwrap_or("untracked"),
            ctx,
            shown,
            r.outcome,
            r.text,
            shown
        )
    }
    /// Counts as read each report that a cook's Claude exited once that cook has checked in on a new
    /// one, taking it back from the sous's mailbox. After a Mac's restart the sous would otherwise
    /// look into every cook, all of them already back. One the sous has begun to read stays, as its
    /// outcome is still to be settled.
    fn drop_fixed_exits(&mut self) -> Result<()> {
        let sous = self.state.agents.get("sous");
        let mut dropped = false;
        for r in self.state.reports.iter_mut().filter(|r| !r.acknowledged) {
            let (Some(exited), Some(cook)) = (&r.execution, self.state.agents.get(&r.cook)) else {
                continue;
            };
            let is_exit = r.prompt.as_ref() == Some(&exit_key(exited));
            if !is_exit || !cook.ready || cook.execution == *exited {
                continue;
            }
            if let Some(sous) = sous {
                let key = report_key(&r.id, sous);
                let untaken = if sous.backend == Backend::Codex {
                    r.sent_to.is_none()
                } else if claude::posted(&self.home, sous, &key) {
                    claude::withdraw(&self.home, sous, &key)
                } else {
                    claude::pickup(&self.home, sous, &key) == claude::Pickup::Waiting
                };
                if !untaken {
                    continue;
                }
            }
            r.acknowledged = true;
            dropped = true;
        }
        if dropped {
            self.save()?;
        }
        Ok(())
    }
    /// Takes over the saved kitchen: what happened while no supervisor ran is settled and saved.
    fn start_up(&mut self) -> Result<()> {
        self.state.supervisor = Some(SupervisorIdentity::current()?);
        self.open_mailboxes()?;
        // Before the first drain reconnects Codex and resumes each saved thread. A broken settings
        // file is reported by the open that follows, so here it leaves the saved modes.
        if let Ok(settings) = settings::for_kitchen(&self.home) {
            self.apply_permissions_to_stopped(settings.permissions);
        }
        self.sort_saved()
    }
    /// Settles what the last supervisor left on its way, before this one sends anything.
    fn sort_saved(&mut self) -> Result<()> {
        // A Hermes process belongs to the supervisor that started it, so its turns ended with that one.
        for a in self.state.agents.values_mut() {
            if a.backend == Backend::Hermes {
                a.released = None;
            }
        }
        // Hooks may confirm a send or finish a turn while the supervisor is down.
        self.drain_events()?;
        // One taken back by a supervisor that ended before it saved that never ran.
        for a in self.state.agents.values_mut() {
            let posted = self.state.tickets.iter().find(|t| t.is_posted_to(a));
            if posted.is_some_and(|t| claude::withdrawn(&self.home, a, &t.delivery_key())) {
                let back = requeue_unclaimed(&self.home, a, &mut self.state.tickets);
                a.busy &= !back || a.prompt.is_some();
            }
        }
        // Only a send without a confirmed prompt has an uncertain outcome. A Claude ticket still
        // posted, or already claimed, stays for the agent's mod to settle. One with nothing in the
        // mailbox may have been sent by a build from before it, so like any other it is reported,
        // never sent twice.
        let active: Vec<_> = self
            .state
            .tickets
            .iter()
            .filter(|t| t.status == "delivering")
            .map(|t| t.id.clone())
            .collect();
        for id in active {
            let claude = self
                .state
                .agents
                .values()
                .find(|a| a.active.as_deref() == Some(&id) && a.backend == Backend::Claude);
            let kept = |a: &Agent| {
                let key = attempt::held_key(&self.state.tickets, a).unwrap_or_default();
                claude::posted(&self.home, a, &key)
                    || claude::pickup(&self.home, a, &key) != claude::Pickup::Waiting
            };
            if claude.is_some_and(kept) {
                continue;
            }
            let mut text = format!(
                "After restarting, Kitchen could not confirm delivery of ticket {}. Kitchen did not resend it. Check the agent's conversation before sending it again.",
                crate::state::short(&id)
            );
            text.push_str(&codex_mail::said(&self.state, &id));
            self.state.report_cut_off(&id, text, EndedBy::Restart);
            for a in self.state.agents.values_mut() {
                if a.active.as_deref() == Some(&id) {
                    a.active = None;
                    if a.prompt.is_none() {
                        a.busy = false;
                    }
                }
            }
        }
        self.settle_lost_report();
        for (id, why) in self.state.check_archive(&self.home.join("archive.jsonl")) {
            let text = format!(
                "Kitchen did not send ticket {}: {why}. To send it, run `kitchen resend {}`.",
                short(&id),
                short(&id)
            );
            self.state.report(&id, text, "interrupted");
        }
        self.save()
    }
    fn install(&self) -> Result<()> {
        claude::install(&self.home, &fs::canonicalize(std::env::current_exe()?)?)
    }
    /// Puts this build's files in the kitchen, and ends what an earlier supervisor was cut off in.
    fn take_kitchen(&mut self) -> Result<()> {
        self.install()?;
        self.finish_attempt(false)?;
        self.clear_unfinished_open()
    }
    /// Runs until the kitchen closes. When a command started this supervisor, nothing is saved
    /// until that has succeeded.
    pub fn run(mut self, lock: platform::KitchenLock, start: Start) -> Result<()> {
        platform::watch_termination()?;
        let endpoint = platform::Endpoint::bind(&self.home, lock)?;
        let kitchen = self
            .home
            .file_name()
            .context("kitchen home has no id")?
            .to_string_lossy()
            .into_owned();
        match start {
            Start::Usual => {
                self.take_kitchen()?;
                self.start_up()?;
            }
            Start::Open => {
                self.take_kitchen()?;
                self.await_open()?;
            }
            Start::ResumeOnly | Start::Afresh => self.await_resume()?,
        }
        while !self.closing && !platform::termination_requested() {
            match endpoint.listener.accept() {
                Ok((mut stream, _)) => {
                    let mut line = String::new();
                    let mut waits = false;
                    let result = (|| -> Result<Value> {
                        stream.set_nonblocking(false)?;
                        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
                        BufReader::new(&stream).read_line(&mut line)?;
                        let request = protocol::decode_request(&line, &kitchen)?;
                        let result = self.command(&request)?;
                        waits = (matches!(request, Request::Open { resume: false, .. })
                            || opening::recovers(&request))
                            && self.answers_later(&stream, &result)?;
                        Ok(result)
                    })();
                    let response = match result {
                        Ok(v) => v,
                        Err(e) => json!({"error":format!("{e:#}")}),
                    };
                    let response = protocol::stamp(&response)?;
                    if !waits {
                        let _ = reply(&mut stream, &response);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50))
                }
                Err(e) => return Err(e.into()),
            }
            if self.closing {
                break;
            }
            if self.opening.is_some() {
                self.tick_open()?;
            } else if !self.state.suspended {
                self.tick()?;
            }
        }
        self.cut_off_open();
        Ok(())
    }
}
/// A schedule's last cook ticket once it has ended, if its result isn't counted yet. A sous's
/// tickets complete on delivery and don't count.
fn ended<'a>(s: &Schedule, tickets: &'a [Ticket]) -> Option<&'a Ticket> {
    let id = s
        .last_ticket
        .as_ref()
        .filter(|id| s.to != "sous" && s.command.is_none() && s.counted.as_ref() != Some(id))?;
    tickets
        .iter()
        .find(|t| t.id == *id)
        .filter(|t| !t.is_pending())
}
/// Why a schedule whose target has left pauses, and the notice that tells the sous.
fn gone(s: &Schedule) -> (String, String) {
    let notice = format!(
        "Schedule {0} paused because {1} is no longer in this kitchen. Add the agent again before running `kitchen schedule resume -- {0}`, or remove the schedule with `kitchen schedule rm -- {0}`.",
        s.name, s.to
    );
    (format!("{} is no longer in this kitchen", s.to), notice)
}
/// Takes in an ended run's result and describes it. Completed resets the failure streak;
/// interrupted (suspend, close, clock-out, release, update) leaves it; any other outcome adds to it.
fn count(s: &mut Schedule, id: String, status: &str) -> String {
    match status {
        "completed" => s.failures = 0,
        "interrupted" => {}
        _ => s.failures += 1,
    }
    let last = format!("ticket {} ended {status}", crate::state::short(&id));
    s.counted = Some(id);
    last
}
/// Sends `response` and its newline in one write. The socket is unbuffered, and formatting a
/// `Value` straight onto it costs a system call per JSON token.
fn reply(stream: &mut impl Write, response: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(response)?;
    line.push(b'\n');
    stream.write_all(&line)
}
/// The backend and its options for a new agent.
struct Profile {
    backend: Backend,
    model: Option<String>,
    effort: Option<String>,
    provider: Option<String>,
    permissions: Permissions,
    account: Option<String>,
    /// Only an explicit roster addition records a hire, not open or resume recovery.
    record_lifecycle: bool,
}
/// The host `state` keeps its agents in: the one its first agent was saved with, tmux for a
/// kitchen saved before that was kept, else the settings' choice.
pub fn host_kind(home: &Path, state: &State) -> Result<crate::settings::Host> {
    if let Some(host) = state.host {
        return Ok(host);
    }
    if !state.agents.is_empty() {
        return Ok(crate::settings::Host::Tmux);
    }
    Ok(settings::for_kitchen(home)?.host)
}
/// The host for kitchen `home` as `state` keeps it. Broken settings give tmux until an open,
/// which refuses them, chooses.
pub fn host_for(home: &Path, state: &State) -> Result<Box<dyn Host>> {
    let host: Box<dyn Host> = match host_kind(home, state).unwrap_or_default() {
        crate::settings::Host::Rex => Box::new(crate::rex_host::RexHost::new(home)?),
        crate::settings::Host::Tmux => Box::new(crate::host::Multiplexer::new(home)?),
    };
    #[cfg(feature = "test-host")]
    let host: Box<dyn Host> = if std::env::var_os("KITCHEN_TEST_AGENT").is_some() {
        Box::new(crate::test_host::ProcessHost::default())
    } else {
        host
    };
    Ok(host)
}
pub fn host(home: &Path) -> Result<Box<dyn Host>> {
    host_for(home, &load(home)?)
}
/// What a supervisor was started for.
#[derive(Clone, Copy, PartialEq)]
pub enum Start {
    Usual,
    /// A plain open, which holds its startup back until its sous has checked in.
    Open,
    /// `kitchen resume-only`, which does none of it until the saved sous is back.
    ResumeOnly,
    /// `kitchen start-over`, which does none of it until the new sous is up.
    Afresh,
}
impl Start {
    /// Names it to the supervisor.
    pub const ENV: &str = "KITCHEN_OPENING";
    pub fn name(self) -> Option<&'static str> {
        match self {
            Self::Usual => None,
            Self::Open => Some("open"),
            Self::ResumeOnly => Some("resume-only"),
            Self::Afresh => Some("start-over"),
        }
    }
    pub fn named(name: Option<std::ffi::OsString>) -> Self {
        match name {
            None => Self::Usual,
            Some(name) if name == "resume-only" => Self::ResumeOnly,
            Some(name) if name == "start-over" => Self::Afresh,
            Some(_) => Self::Open,
        }
    }
}
/// Runs kitchen `home`'s supervisor.
pub fn run(home: &Path, start: Start) -> Result<()> {
    #[cfg(feature = "test-host")]
    if let Ok(reply) = std::env::var("KITCHEN_TEST_SUPERVISOR_REPLY") {
        return stand_in(home, &reply);
    }
    let lock = lifecycle_lock(home)?;
    Supervisor::new(home.to_owned(), host(home)?)?.run(lock, start)
}

/// Closes kitchen `home`, whose supervisor isn't running, in this process: the close a supervisor
/// runs, with no ticket dispatched first. The caller holds the kitchen's supervisor locks from
/// before shutdown through deletion. Returns the answer a supervisor would send.
pub fn close_stopped(home: &Path) -> Result<Value> {
    if !home.join("project.json").exists() {
        bail!("kitchen {} was already closed", home.display());
    }
    let mut supervisor = Supervisor::new(home.to_owned(), host(home)?)?;
    supervisor.clear_unfinished_open()?;
    let response = supervisor.command(&Request::Close)?;
    protocol::stamp(&response)
}

/// Holds, or lifts a hold on, kitchen `home`, whose supervisor isn't running. The caller holds the
/// kitchen's supervisor locks, so none starts and delivers meanwhile.
pub fn hold_stopped(home: &Path, request: &Request) -> Result<Value> {
    let response = match request {
        // Held either way; without readable state, what had gone out is unknown.
        Request::Hold { id } => {
            let state = load(home);
            let mut answer = hold::add(home, id, state.as_ref().ok())?;
            if let Err(e) = state {
                answer["warnings"] = json!([format!("{e:#}")]);
            }
            answer
        }
        Request::LiftHold { id } => hold::lift(home, id)?,
        _ => bail!("only a hold can be changed without a supervisor"),
    };
    protocol::stamp(&response)
}

/// Takes the kitchen's lifecycle lock before the supervisor writes anything in its folder, and
/// refuses a kitchen that close deleted meanwhile.
fn lifecycle_lock(home: &Path) -> Result<platform::KitchenLock> {
    let lock = platform::lock_kitchen(home, Duration::ZERO)?;
    if !home.join("project.json").exists() {
        bail!(
            "kitchen {} was closed; run kitchen open again",
            home.display()
        );
    }
    Ok(lock)
}

/// A supervisor from another release, for tests: it holds the lock and answers every request
/// with `reply`. On SIGTERM it keeps running with KITCHEN_TEST_IGNORE_TERM, or with
/// KITCHEN_TEST_TERM_BECOMES turns into that program while still holding the lock. With
/// KITCHEN_TEST_TERM_LINGERS=MS it frees its supervisor lock first and exits MS later, holding the
/// lifecycle lock until then, as an exiting supervisor does for a moment.
#[cfg(feature = "test-host")]
fn stand_in(home: &Path, reply: &str) -> Result<()> {
    if std::env::var_os("KITCHEN_TEST_IGNORE_TERM").is_some() {
        // SAFETY: SIG_IGN installs no handler code; signal touches no memory of ours.
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        }
    }
    let becomes = std::env::var("KITCHEN_TEST_TERM_BECOMES").ok();
    let lingers = std::env::var("KITCHEN_TEST_TERM_LINGERS")
        .ok()
        .and_then(|ms| ms.parse().ok());
    if becomes.is_some() || lingers.is_some() {
        platform::watch_termination()?;
    }
    let endpoint = platform::Endpoint::bind(home, lifecycle_lock(home)?)?;
    loop {
        if let Some(ms) = lingers
            && platform::termination_requested()
        {
            // In a real supervisor's order: socket gone, then the supervisor lock freed.
            let _ = std::fs::remove_file(crate::runtime::socket_path(home, "control.sock")?);
            // SAFETY: flock only releases this descriptor's lock; it touches no memory of ours.
            unsafe { libc::flock(endpoint.lock_fd(), libc::LOCK_UN) };
            std::thread::sleep(Duration::from_millis(ms));
            return Ok(());
        }
        if let Some(program) = &becomes
            && platform::termination_requested()
        {
            // SAFETY: fcntl only changes the descriptor's flags, so the lock survives exec.
            unsafe { libc::fcntl(endpoint.lock_fd(), libc::F_SETFD, 0) };
            let mut words = program.split(' ');
            let mut command = std::process::Command::new(words.next().unwrap());
            command.args(words);
            return platform::exec(command);
        }
        match endpoint.listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false)?;
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line)?;
                writeln!(stream, "{reply}")?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests;
