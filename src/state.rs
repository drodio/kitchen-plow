use crate::{
    attempt::{EndedBy, Outcome, Standing},
    session::Handle,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Agent {
    pub name: String,
    pub role: String,
    #[serde(default)]
    pub backend: crate::session::Backend,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// The Codex model provider a cook runs on; none is the user's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Resolved from settings at hire; an agent saved before settings existed resumes as `auto`.
    #[serde(default)]
    pub permissions: crate::settings::Permissions,
    pub cwd: PathBuf,
    pub execution: String,
    pub handle: Handle,
    pub ready: bool,
    #[serde(default)]
    pub startup_deadline: Option<u64>,
    #[serde(default)]
    pub blocked: Option<Blocked>,
    pub busy: bool,
    pub prompt: Option<String>,
    pub active: Option<String>,
    #[serde(default)]
    pub paused: Option<String>,
    #[serde(default)]
    pub ticket_prompt: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub last_observed_turn: Option<String>,
    /// The turn running when the sous released the cook; its reply is reported on its own.
    #[serde(default)]
    pub released: Option<String>,
    #[serde(default)]
    pub context: Option<crate::context::Usage>,
    #[serde(default)]
    pub transcript: Option<PathBuf>,
    /// Finished agy turns already reported, so a resumed cook reports only newer ones.
    #[serde(default)]
    pub reported_turns: Option<u64>,
    /// Written by the Python-kitchen migration guide on agents it brings over. An imported Codex
    /// cook is saved as `Starting` with no turn, which a native hire only is when its role turn
    /// was cut off, so the marker tells resume this conversation is already set up.
    #[serde(default)]
    pub imported: bool,
    /// A Codex cook's `.kitchen.json` thread config from its hire, sent again on every resume.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub overlay: serde_json::Value,
    /// The kitchen.json account a Claude or Codex cook was hired under, kept for every relaunch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The login it was hired, moved or confirmed on. Absent on an agent saved before logins were,
    /// which starts on whatever its account names now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<crate::binding::Binding>,
    /// `kitchen move` changed `account`; the session relaunches on it once its turn has ended.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moving: bool,
    /// While `moving`, the account its session still runs on, which a move that fails goes back to.
    /// Absent when a build that didn't record it began the move, or left an earlier one failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moving_from: Option<RunsOn>,
    /// Kitchen stopped its Claude to restart it and has not started the new one, so a supervisor
    /// that starts meanwhile finishes the restart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restarting: bool,
    /// `kitchen move` changed `account` and its transcript is not yet in that account's config
    /// folder; the next resume copies it there, whether or not the queued relaunch succeeded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub carry: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cutover: Option<LeadCutover>,
    /// The copy of its conversation that Claude went on in, until the copy's file exists. Until then `session` and `transcript` stay the original's, which is all there is to
    /// come back to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<Copied>,
}

/// A conversation Claude started as a copy of another.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Copied {
    pub session: String,
    pub transcript: PathBuf,
}

/// The account a session runs on; none is the user's own login.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunsOn {
    pub account: Option<String>,
}

/// A change of account or model stays separate from the effective one until the new lead checks in.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LeadCutover {
    pub account: Option<String>,
    /// Exact pre-change path, before carry_transcript can point at another account's copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_transcript: Option<PathBuf>,
    /// The model to change to; none keeps the sous's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Whether the model is what was asked to change, for the words it is told in.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changes_model: bool,
    pub phase: CutoverPhase,
    pub interrupted: bool,
    /// This execution belongs to a rejected replacement, even while an explicit retry stops it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failed_replacement: bool,
    /// The replacement's login, which becomes the sous's once it checks in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<crate::binding::Binding>,
}

impl LeadCutover {
    /// What it changes, as people read it.
    pub fn changes(&self) -> &'static str {
        if self.changes_model {
            "model"
        } else {
            "account"
        }
    }
    pub fn checking_replacement(&self) -> bool {
        matches!(
            self.phase,
            CutoverPhase::AwaitingSession | CutoverPhase::AwaitingMailbox
        )
    }
}

/// The sous is moving between Claude and Codex. Neither can open the other's conversation, so a new
/// sous takes over from a written handoff, and the old one is kept until it has checked in.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LeadSwitch {
    pub phase: SwitchPhase,
    /// The sous that isn't in `State::agents`: the new one while the old one stops, then the old
    /// one while the new one starts.
    pub other: Box<Agent>,
    /// The old sous was in a turn when it was stopped.
    #[serde(default)]
    pub interrupted: bool,
    /// Codex didn't confirm that it stopped that turn.
    #[serde(default)]
    pub unstopped: bool,
    /// The old sous's process, once it was told to stop.
    #[serde(default)]
    pub process: Option<crate::platform::Process>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitchPhase {
    Stopping,
    Starting,
}
/// What the sous last ran with on the backend it isn't on now, for a switch back.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LeadProfile {
    pub backend: crate::session::Backend,
    pub account: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CutoverPhase {
    Requested,
    Stopping,
    AwaitingSession,
    AwaitingMailbox,
    Failed,
}
impl Agent {
    /// Blocked only because its delivery mod takes no tickets. Anything else that blocks it
    /// takes over, since that is what someone must act on.
    pub fn is_stalled(&self) -> bool {
        self.blocked.as_ref().and_then(|b| b.kind) == Some(BlockKind::Unclaimed)
    }
    /// The permission prompt that blocks it, whether it shows or one of Claude's dialogs does.
    pub fn permission_prompt(&self) -> Option<&Blocked> {
        let shown = self.blocked.as_ref()?;
        if shown.id == crate::claude::DIALOG {
            return shown.behind.as_deref();
        }
        (shown.kind == Some(BlockKind::Approval)).then_some(shown)
    }
    /// Whether the turn that ended, `prompt`, is the released one. That ends the permission prompt it
    /// raised too; a newer turn's own stays.
    pub fn end_released(&mut self, prompt: Option<&str>) -> bool {
        let ended = prompt.is_some() && self.released.as_deref() == prompt;
        if ended {
            self.released = None;
            if self.prompt.is_none() && self.permission_prompt().is_some() {
                self.blocked = None;
            }
        }
        ended
    }
    /// The lifecycle label shown by `status` and `peek`; `alive` is the host's
    /// view of whether the session process is still running.
    pub fn state(&self, alive: bool) -> &'static str {
        if matches!(self.handle, Handle::Starting) {
            "starting"
        } else if !alive {
            "exited"
        } else if self.blocked.is_some() {
            "blocked"
        } else if self.paused.is_some() {
            "paused"
        } else if !self.ready {
            "starting"
        } else if self.busy {
            "busy"
        } else {
            "idle"
        }
    }
}
/// Why an agent is blocked, for programs that read `status`; `reason` says it to people.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    /// Its session waits for someone to allow or refuse something, or to answer one of Claude's
    /// dialogs (the block's id is then `dialog`).
    Approval,
    /// It has not checked in, or could not be restarted.
    Startup,
    /// Its Claude was stopped and takes no tickets until someone types at it.
    Stopped,
    /// Its delivery mod leaves a posted ticket unclaimed. The block ends if the mod takes it.
    Unclaimed,
    /// A ticket it claimed has had no outcome, so it may have run or may still run.
    Unconfirmed,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Blocked {
    pub id: String,
    /// Absent on a block saved before kinds were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<BlockKind>,
    pub reason: String,
    pub since: u64,
    /// Always true: a block is reported when it starts. Version 2 readers require the field.
    pub reported: bool,
    /// The permission prompt one of Claude's dialogs is shown in front of. It shows again when the
    /// dialog closes: kitchen isn't told when a prompt is answered, so it may still wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind: Option<Box<Blocked>>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ticket {
    pub id: String,
    pub cook: String,
    pub text: String,
    pub status: String,
    #[serde(default)]
    pub origin: Option<PathBuf>,
    #[serde(default)]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub from: Option<String>,
    /// Information for a sous: delivered asking for no reply.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub notice: bool,
    /// When the ticket was queued, unix seconds; absent on tickets saved before it was recorded.
    #[serde(default)]
    pub queued_at: Option<u64>,
    /// When the ticket stopped being pending, unix seconds; a prune ages a finished ticket from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    /// The ticket's permanent identity, never used again; `id` is only its label. Absent on tickets
    /// saved before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    /// Each time it was sent, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<crate::attempt::Attempt>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub id: String,
    pub cook: String,
    #[serde(default)]
    pub execution: Option<String>,
    pub ticket: Option<String>,
    /// The ticket's permanent identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket_uid: Option<String>,
    /// The number of the ticket's attempt it is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub context: Option<crate::context::Usage>,
    pub text: String,
    pub outcome: String,
    pub acknowledged: bool,
    pub sent_to: Option<String>,
    /// When the report arrived, unix seconds; absent on reports saved before it was recorded.
    #[serde(default)]
    pub received_at: Option<u64>,
}
/// A committed roster change, retained even after the agent leaves the roster.
/// Requester identity is not available on the control protocol and is not inferred.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LifecycleRecord {
    pub id: String,
    /// Unix seconds at the source, independent of a later status read.
    pub at: u64,
    pub kind: LifecycleKind,
    pub agent: String,
    pub execution: String,
    pub reason: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleKind {
    Hired,
    ClockedOut,
}

/// What was last asked of the kitchen as a whole, written at each open, suspend and close. A
/// supervisor that dies leaves `Running` behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Suspended,
    Closed,
}
/// Which supervisor process last served the kitchen.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SupervisorIdentity {
    /// Random, new at each start.
    pub id: String,
    #[serde(flatten)]
    pub process: crate::platform::Process,
    /// The machine's boot it started in, where the system names one.
    pub boot: Option<String>,
    pub build: String,
    pub formats: crate::protocol::Formats,
}
impl SupervisorIdentity {
    /// A new identity for this process.
    pub fn current() -> anyhow::Result<Self> {
        Ok(Self {
            id: uuid::Uuid::new_v4().to_string(),
            process: crate::platform::Process::capture(std::process::id())?,
            boot: crate::platform::boot_id(),
            build: crate::update::version().into(),
            formats: crate::protocol::FORMATS,
        })
    }
    /// Whether that same process still runs, not another that was given its pid.
    pub fn alive(&self) -> bool {
        self.boot == crate::platform::boot_id() && self.process.alive()
    }
}

/// A recovery that brought the agents back. Nothing is delivered until it is released.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Recovery {
    pub attempt: String,
    #[serde(default)]
    pub released: bool,
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub struct State {
    /// Also false after a close and in state saved before it existed; `run_state` tells them apart.
    #[serde(default)]
    pub suspended: bool,
    /// Absent on state saved before it was recorded, and dropped by a build that doesn't know it.
    /// Either way nothing is known, so it needs no new state version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_state: Option<RunState>,
    /// Absent under the same conditions as `run_state`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor: Option<SupervisorIdentity>,
    /// The recovery that last brought the agents back; absent when none did. A build that drops it
    /// would deliver without the release, so state holding one must be stamped with a version that
    /// such a build refuses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<Recovery>,
    /// Where the kitchen runs its agents, saved by its first open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<crate::settings::Host>,
    /// The user's own login for this kitchen, saved with its sous.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_login: Option<crate::binding::OwnLogin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_switch: Option<LeadSwitch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_before: Option<LeadProfile>,
    pub agents: BTreeMap<String, Agent>,
    pub tickets: Vec<Ticket>,
    pub reports: Vec<Report>,
    #[serde(default)]
    pub lifecycle: Vec<LifecycleRecord>,
    #[serde(default)]
    pub schedules: Vec<crate::schedule::Schedule>,
}
impl Agent {
    /// The conversation its Claude is in now, a copy whose file isn't written yet included.
    pub fn conversation(&self) -> &str {
        let copy = self.copy.as_ref().map(|c| &c.session);
        copy.or(self.session.as_ref()).unwrap_or(&self.execution)
    }
    /// Makes a copy its conversation once a move there is over and the copy's file exists. Says
    /// whether it did.
    pub fn keep_copy(&mut self) -> bool {
        let moving = (self.cutover.as_ref()).is_some_and(|p| p.checking_replacement());
        let Some(copy) = (self.copy).take_if(|c| !moving && c.transcript.is_file()) else {
            return false;
        };
        (self.session, self.transcript) = (Some(copy.session), Some(copy.transcript));
        true
    }
    /// Whether it has a conversation that starting it afresh would lose. Claude names its transcript
    /// when it starts but writes the file at the first turn, so a missing file counts as lost if
    /// anything saved shows a turn, or that the agent isn't on its first start.
    pub fn has_conversation(&self) -> bool {
        self.transcript.as_ref().is_some_and(|path| path.exists())
            || (self.session.as_ref()).is_some_and(|session| *session != self.execution)
            || self.last_observed_turn.is_some()
            || self.prompt.is_some()
            || (self.context.as_ref()).is_some_and(|used| used.percent != Some(0.0))
    }
}
impl State {
    pub fn record_lifecycle(&mut self, agent: &Agent, kind: LifecycleKind, reason: &str) {
        self.lifecycle.push(LifecycleRecord {
            id: uuid::Uuid::new_v4().to_string(),
            at: crate::pause::now(),
            kind,
            agent: agent.name.clone(),
            execution: agent.execution.clone(),
            reason: reason.into(),
        });
    }
    /// A new ticket's id, unlike any ticket's still in the state: lookups by id take the first match.
    pub fn ticket_id(&self) -> String {
        self.unused_id(short_id)
    }
    fn unused_id(&self, mut draw: impl FnMut() -> String) -> String {
        loop {
            let id = draw();
            if !self.tickets.iter().any(|t| t.id == id) {
                return id;
            }
        }
    }
    pub fn check_in(&mut self, name: &str) {
        let a = self.agents.get_mut(name).unwrap();
        a.ready = true;
        a.startup_deadline = None;
        if a.blocked.as_ref().is_some_and(|b| b.id == "startup") {
            a.blocked = None;
        }
    }
    /// Blocks an agent and reports it. The sous is blocked only at startup, and only in status.
    pub fn block(&mut self, name: &str, kind: BlockKind, id: String, reason: String) {
        let text = format!("{reason}\nLook at its screen with kitchen peek {name}.");
        let key = format!("attention:{}", uuid::Uuid::new_v4());
        self.block_with(name, kind, id, reason, text, key);
    }
    /// Blocks an agent for `reason`, reporting `text` unless `key` was reported before.
    pub fn block_with(
        &mut self,
        name: &str,
        kind: BlockKind,
        id: String,
        reason: String,
        text: String,
        key: String,
    ) {
        if name == "sous" && kind != BlockKind::Startup {
            return;
        }
        let a = self.agents.get_mut(name).unwrap();
        let stalled = a.is_stalled();
        let dialog = id == crate::claude::DIALOG;
        let shown_dialog = (a.blocked.as_ref()).is_some_and(|b| b.id == crate::claude::DIALOG);
        let mut block = Blocked {
            id,
            kind: Some(kind),
            reason,
            since: crate::pause::now(),
            reported: true,
            behind: None,
        };
        match (&mut a.blocked, kind) {
            (None, _) => a.blocked = Some(block),
            // A start or restart that failed leaves a cook that can't go on, whatever else held it.
            (Some(_), BlockKind::Startup) => a.blocked = Some(block),
            // Then a dialog, since it is what someone must answer first.
            (Some(_), _) if dialog && shown_dialog => return,
            (Some(shown), _) if dialog => {
                if shown.kind == Some(BlockKind::Approval) {
                    block.behind = Some(Box::new(shown.clone()));
                }
                a.blocked = Some(block);
            }
            // Then a permission prompt, kept behind an open dialog. A new one takes the place of the
            // last, which was answered unless the agent asks for several things at once.
            (Some(shown), BlockKind::Approval) if shown_dialog => {
                shown.behind = Some(Box::new(block));
            }
            (Some(_), BlockKind::Approval) => a.blocked = Some(block),
            // A stall gives way to all but another. What is turned away here is told again by the
            // next poll after the block in place ends.
            (Some(_), _) if stalled && kind != BlockKind::Unclaimed => a.blocked = Some(block),
            _ => return,
        }
        if name == "sous" {
            return;
        }
        self.untracked(name, key, text, "blocked");
    }

    pub fn finish_turn(
        &mut self,
        name: &str,
        prompt: Option<&str>,
        text: String,
        outcome: &str,
        silent: bool,
    ) -> bool {
        let count = self.reports.len();
        let a = self.agents.get_mut(name).unwrap();
        let released = a.end_released(prompt);
        let tracked =
            !released && a.ticket_prompt.is_some() && a.ticket_prompt.as_deref() == prompt;
        let running = a.prompt.as_deref() == prompt;
        let late =
            !tracked && prompt.is_some_and(|turn| self.turn_ended(name, turn, &text, outcome));
        if !tracked && !released && !running {
            if late {
                self.reports[count].quiet(silent);
            }
            return false;
        }
        let a = self.agents.get_mut(name).unwrap();
        if !released && a.prompt.as_deref() == prompt {
            a.busy = false;
            a.prompt = None;
            a.blocked = None;
        }
        let report_key = format!(
            "{}:{}",
            a.session.as_deref().unwrap_or(&a.execution),
            prompt.unwrap_or("failed")
        );
        if tracked {
            a.ticket_prompt = None;
            if let Some(ticket) = a.active.take() {
                self.report(&ticket, text, outcome);
            }
        } else if !late && name != "sous" && !matches!(a.handle, Handle::Starting) {
            self.untracked(name, report_key, text, outcome);
        }
        if let Some(report) = self.reports.get_mut(count) {
            report.quiet(silent);
        }
        true
    }
    pub fn untracked(&mut self, cook: &str, prompt: String, text: String, outcome: &str) {
        if self
            .reports
            .iter()
            .any(|r| r.cook == cook && r.prompt.as_deref() == Some(&prompt))
        {
            return;
        }
        self.reports.push(Report {
            id: uuid::Uuid::new_v4().simple().to_string(),
            cook: cook.into(),
            execution: self.agents.get(cook).map(|a| a.execution.clone()),
            ticket: None,
            ticket_uid: None,
            attempt: None,
            prompt: Some(prompt),
            context: self.agents.get(cook).and_then(|a| a.context.clone()),
            text,
            outcome: outcome.into(),
            acknowledged: false,
            sent_to: None,
            received_at: Some(crate::pause::now()),
        });
    }
    /// Ends the ticket's latest attempt with `outcome` and reports it, once for each attempt.
    pub fn report(&mut self, ticket: &str, text: String, outcome: &str) {
        let Some(t) = self.tickets.iter_mut().find(|t| t.id == ticket) else {
            return;
        };
        // One still waiting to go out again ends without being sent.
        let waiting = (t.attempts.last_mut()).filter(|a| a.outcome == Outcome::Queued);
        let unsent = waiting.map(|a| a.outcome = Outcome::Dropped).is_some();
        let attempt = t.sent().filter(|_| !unsent).map(|a| a.number);
        let told = |r: &Report| r.ticket.as_deref() == Some(ticket) && r.attempt == attempt;
        if !unsent && self.reports.iter().any(told) {
            return;
        }
        if !unsent {
            t.reported(outcome);
        }
        t.status = outcome.into();
        t.finished_at = Some(crate::pause::now());
        self.push_report(ticket, attempt, text, outcome);
    }
    /// Reports the ticket interrupted, and why.
    pub fn report_cut_off(&mut self, ticket: &str, text: String, by: EndedBy) {
        if let Some(t) = self.tickets.iter_mut().find(|t| t.id == ticket) {
            t.cut_off(by);
        }
        self.report(ticket, text, "interrupted");
    }
    /// Files `attempt`'s report, saying so when another attempt had finished too.
    pub fn push_report(
        &mut self,
        ticket: &str,
        attempt: Option<u32>,
        mut text: String,
        outcome: &str,
    ) {
        let Some(t) = self.tickets.iter().find(|t| t.id == ticket) else {
            return;
        };
        let mut others = (t.attempts.iter()).filter(|a| Some(a.number) != attempt);
        if outcome == "completed" && others.any(|a| a.outcome == Outcome::Completed) {
            text.push_str(RAN_TWICE);
        }
        let agent = self.agents.get(&t.cook);
        self.reports.push(Report {
            id: uuid::Uuid::new_v4().simple().to_string(),
            cook: t.cook.clone(),
            execution: agent.map(|a| a.execution.clone()),
            ticket: Some(t.id.clone()),
            ticket_uid: t.uid.clone(),
            attempt,
            prompt: None,
            context: agent.and_then(|a| a.context.clone()),
            text,
            outcome: outcome.into(),
            acknowledged: false,
            sent_to: None,
            received_at: Some(crate::pause::now()),
        });
    }
}

const RAN_TWICE: &str =
    "\n\nAnother attempt of this ticket also finished, so its work may have been done twice.";
impl Report {
    /// Counts a silent turn's report as read, unless it says the work may have been done twice.
    fn quiet(&mut self, silent: bool) {
        self.acknowledged = silent && !self.text.ends_with(RAN_TWICE);
    }
}

/// How long a finished ticket and a read report stay in the saved state. The supervisor rewrites
/// the whole state on every change, so everything kept is written again many times a minute.
pub const RETENTION_SECS: u64 = 6 * 3600;
/// How long a ticket that may not have finished stays, for someone to decide on.
pub const UNCERTAIN_SECS: u64 = 7 * 24 * 3600;
/// What `State::prune` took out, and which of the tickets and reports before it each kept.
#[derive(Debug, Default)]
pub struct Pruned {
    pub tickets: Vec<Ticket>,
    pub reports: Vec<Report>,
    pub kept_tickets: Vec<bool>,
    pub kept_reports: Vec<bool>,
}
impl State {
    /// Which tickets and reports outlive a prune as of `now`, with nothing taken out yet. Read
    /// reports and finished tickets older than `RETENTION_SECS` go. A ticket stays while it has an
    /// unread or recent report, an agent holds it, or a schedule names it. A cook's newest Stop
    /// report and newest dialog report stay with it, since either hold may still be open, and its
    /// report is what keeps it from being told again. A ticket is aged from when it finished, or
    /// when it was queued if it finished before that was recorded; one saved before either was
    /// recorded counts as old.
    pub fn prunable(&self, now: u64) -> Pruned {
        let past = |at: Option<u64>, keep| at.is_none_or(|at| now.saturating_sub(at) > keep);
        let old = |at: Option<u64>| past(at, RETENTION_SECS);
        let mut kept_reports: Vec<bool> = self
            .reports
            .iter()
            .map(|r| !r.acknowledged || !old(r.received_at))
            .collect();
        let mut newest = std::collections::HashSet::new();
        for (r, kept) in self.reports.iter().zip(&mut kept_reports).rev() {
            let hold = r.prompt.as_deref().and_then(crate::claude::hold_of);
            if let Some(hold) = hold
                && self.agents.contains_key(&r.cook)
                && newest.insert((&r.cook, hold))
            {
                *kept = true;
            }
        }
        let reported: std::collections::HashSet<&String> = (self.reports.iter().zip(&kept_reports))
            .filter(|(_, kept)| **kept)
            .filter_map(|(r, _)| r.ticket.as_ref())
            .collect();
        let held = |id: &String| {
            self.agents.values().any(|a| a.active.as_ref() == Some(id))
                || self
                    .schedules
                    .iter()
                    .any(|s| s.last_ticket.as_ref() == Some(id) || s.counted.as_ref() == Some(id))
                || reported.contains(id)
        };
        let kept_tickets = (self.tickets.iter())
            .map(|t| {
                let at = t.finished_at.or(t.queued_at);
                t.is_pending()
                    || !old(at)
                    || held(&t.id)
                    || (!past(at, UNCERTAIN_SECS) && self.standing(t) == Standing::Uncertain)
            })
            .collect();
        Pruned {
            kept_tickets,
            kept_reports,
            ..Pruned::default()
        }
    }
    /// Takes out what `prunable` would, returning it.
    pub fn prune(&mut self, now: u64) -> Pruned {
        fn split<T>(items: &mut Vec<T>, kept: &[bool]) -> Vec<T> {
            let (keep, gone): (Vec<_>, Vec<_>) = std::mem::take(items)
                .into_iter()
                .zip(kept)
                .partition(|(_, kept)| **kept);
            *items = keep.into_iter().map(|(item, _)| item).collect();
            gone.into_iter().map(|(item, _)| item).collect()
        }
        let mut pruned = self.prunable(now);
        pruned.tickets = split(&mut self.tickets, &pruned.kept_tickets);
        pruned.reports = split(&mut self.reports, &pruned.kept_reports);
        pruned
    }
}

pub fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_owned()
}
pub fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// Each report's shown ID: the shortest prefix, at least 8 characters, that no other report's ID
/// starts with. An ID shares its longest prefix with a neighbour in sorted order, so one sort
/// finds every length.
pub fn shown_ids(reports: &[Report]) -> Vec<&str> {
    let mut ids: Vec<&str> = reports.iter().map(|r| r.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    let mut shared = vec![0; ids.len()];
    for i in 1..ids.len() {
        let common = ids[i - 1].bytes().zip(ids[i].bytes());
        let len = 1 + common.take_while(|(a, b)| a == b).count();
        shared[i - 1] = shared[i - 1].max(len);
        shared[i] = len;
    }
    let shown = |id: &'_ str| shared[ids.binary_search(&id).unwrap()].max(8).min(id.len());
    reports.iter().map(|r| &r.id[..shown(&r.id)]).collect()
}
impl Report {
    /// The report as status and reports show it, with `shown` from `shown_ids` as its ID.
    pub fn public(&self, shown: &str) -> serde_json::Value {
        let mut value = serde_json::to_value(self).unwrap();
        value["id"] = serde_json::json!(shown);
        value["ticket"] = serde_json::json!(self.ticket.as_deref().map(short));
        value
    }
}
impl Ticket {
    /// Whether `agent` holds this ticket and its delivery has not settled: `delivering`, or
    /// `queued` again while its post waits for a delivery mod that stopped taking tickets.
    pub fn is_posted_to(&self, agent: &Agent) -> bool {
        agent.active.as_ref() == Some(&self.id)
            && matches!(self.status.as_str(), "queued" | "delivering")
    }
    /// Not finished yet: waiting in the queue, being delivered, or with its agent.
    pub fn is_pending(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "delivering" | "delivered")
    }
    pub fn public(&self) -> serde_json::Value {
        let mut value = serde_json::to_value(self).unwrap();
        value["id"] = serde_json::json!(short(&self.id));
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shown_ids_are_the_shortest_prefix_no_other_report_shares() {
        let ids: Vec<_> = concat!(
            "aaaaaaaa1 bbbbbbbbbbbb aaaaaaaa2 aaaaaaaa1 bbbbbbbbbbbbc abc aaaaaaaa1x bbbbbbbb",
            " bbbbbbbbbbbbcd zzzz 12345678a0 12345678b0"
        )
        .split(' ')
        .collect();
        let reports: Vec<_> = ids
            .iter()
            .map(|id| serde_json::from_value::<Report>(serde_json::json!({"id":id,"cook":"eng","ticket":null,"text":"","outcome":"completed","acknowledged":false,"sent_to":null})).unwrap())
            .collect();
        // Compared with every other ID, as the definition reads.
        let expected: Vec<_> = ids
            .iter()
            .map(|id| {
                let shared = ids.iter().filter(|o| *o != id);
                let len = shared.map(|o| {
                    1 + o
                        .bytes()
                        .zip(id.bytes())
                        .take_while(|(a, b)| a == b)
                        .count()
                });
                &id[..len.max().unwrap_or(0).max(8).min(id.len())]
            })
            .collect();
        assert_eq!(shown_ids(&reports), expected);
    }

    fn ticket(id: &str, status: &str, queued_at: Option<u64>) -> Ticket {
        serde_json::from_value(serde_json::json!({
            "id": id, "cook": "eng", "text": "work", "status": status, "queued_at": queued_at
        }))
        .unwrap()
    }
    fn report(ticket: Option<&str>, acknowledged: bool, received_at: Option<u64>) -> Report {
        serde_json::from_value(serde_json::json!({
            "id": uuid::Uuid::new_v4().simple().to_string(), "cook": "eng", "ticket": ticket,
            "text": "done", "outcome": "completed", "acknowledged": acknowledged,
            "sent_to": null, "received_at": received_at
        }))
        .unwrap()
    }
    #[test]
    fn prune_drops_only_finished_tickets_and_read_reports_past_retention() {
        let now = 1_000_000;
        let old = Some(now - RETENTION_SECS - 1);
        let new = Some(now - 60);
        let mut state = State {
            tickets: vec![
                ticket("done-old", "completed", old),
                ticket("done-new", "completed", new),
                ticket("queued-old", "queued", old),
                ticket("delivered-old", "delivered", old),
                ticket("unread-old", "completed", old),
                ticket("untimed", "interrupted", None),
                ticket("scheduled", "completed", old),
            ],
            reports: vec![
                report(Some("done-old"), true, old),
                report(Some("done-new"), true, new),
                report(Some("unread-old"), false, old),
                report(None, true, old),
                report(None, false, old),
                report(None, true, None),
                report(Some("untimed"), true, None),
            ],
            ..State::default()
        };
        let schedule: crate::schedule::Schedule = serde_json::from_value(serde_json::json!({
            "name": "nightly", "when": {"every": 3600}, "to": "eng", "text": "go",
            "next_run": now, "last_ticket": "scheduled", "failures": 0
        }))
        .unwrap();
        state.schedules.push(schedule);
        let pruned = state.prune(now);
        let ids: Vec<_> = state.tickets.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "done-new",
                "queued-old",
                "delivered-old",
                "unread-old",
                "scheduled"
            ]
        );
        assert_eq!(
            pruned.kept_tickets,
            [false, true, true, true, true, false, true]
        );
        assert_eq!(
            pruned.kept_reports,
            [false, true, true, false, true, false, false]
        );
        let gone: Vec<_> = pruned.tickets.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(gone, ["done-old", "untimed"]);
        assert_eq!(pruned.reports.len(), 4);
        assert_eq!(state.reports.len(), 3);
        assert!(
            state
                .reports
                .iter()
                .all(|r| !r.acknowledged || r.received_at == new)
        );
        // Nothing is left to prune a second time.
        let again = state.prune(now);
        assert!(again.tickets.is_empty() && again.reports.is_empty());
    }
    #[test]
    fn a_ticket_is_aged_from_when_it_finished() {
        let now = 1_000_000;
        let mut state = State {
            tickets: vec![
                ticket("late", "queued", Some(0)),
                ticket("quiet", "completed", Some(0)),
            ],
            ..State::default()
        };
        state.report("late", "done".into(), "completed");
        state.reports[0].acknowledged = true;
        state.tickets[1].finished_at = Some(now - 60);
        for r in &mut state.reports {
            r.received_at = Some(now - 60);
        }
        assert!(state.tickets[0].finished_at.is_some());
        assert!(state.prune(now).tickets.is_empty());
        assert_eq!(state.tickets.len(), 2);
    }
    #[test]
    fn a_ticket_an_agent_still_holds_is_kept() {
        let now = 1_000_000;
        let mut state = State {
            tickets: vec![ticket("held", "paused", Some(0))],
            ..State::default()
        };
        state.agents.insert(
            "eng".into(),
            serde_json::from_value(serde_json::json!({
                "name": "eng", "role": "eng", "cwd": "/", "execution": "e", "handle": "Starting",
                "ready": true, "busy": false, "prompt": null, "active": "held"
            }))
            .unwrap(),
        );
        assert!(state.prune(now).tickets.is_empty());
        assert_eq!(state.tickets.len(), 1);
    }

    #[test]
    fn a_new_ticket_id_skips_one_already_taken() {
        let mut state = State::default();
        let old: Ticket = serde_json::from_value(serde_json::json!({
            "id": "0badc0de", "cook": "eng", "text": "old run", "status": "completed"
        }))
        .unwrap();
        state.tickets.push(old);
        let mut draws = ["0badc0de", "0badc0de", "1234abcd"]
            .into_iter()
            .map(String::from);
        assert_eq!(state.unused_id(|| draws.next().unwrap()), "1234abcd");
        assert_ne!(state.ticket_id(), "0badc0de");
    }
}
