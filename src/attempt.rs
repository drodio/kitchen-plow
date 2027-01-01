//! What kitchen knows about each time it sent a ticket, and what that says about the ticket.
//!
//! An attempt is saved before the runtime is called, so a supervisor that dies at any point leaves
//! a record that the ticket may have been taken. Nothing whose outcome is unknown is sent again
//! unless someone asks for that ticket by name.

use crate::{
    session::Backend,
    state::{Agent, Report, State, Ticket, short},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    io::{BufRead, BufReader},
    path::Path,
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Attempt {
    pub number: u32,
    /// The agent execution it was prepared for; none while it waits in the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<String>,
    /// Unix seconds, saved before the runtime was called.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_at: Option<u64>,
    pub outcome: Outcome,
    /// The runtime's own id for the turn, once known. An answer is matched to its attempt by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    /// Whether the answer this agent sent to another kitchen arrived there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<Reply>,
    /// What cut it off, if kitchen knows. The first cause stays, except that a
    /// proven refusal says so; an answer or a failure clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_by: Option<EndedBy>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndedBy {
    /// Its agent or the supervisor stopped or was restarted, in a crash or on purpose.
    Restart,
    /// `kitchen release`.
    Release,
    /// Its agent was clocked out or replaced, or the kitchen closed.
    ClockOut,
    /// Someone stopped the turn, or left its conversation, in the agent's own window.
    Interrupt,
    /// The runtime refused it, or gave an error or no answer when it was handed over.
    Delivery,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Asked for by `kitchen resend`, and not sent yet.
    Queued,
    /// About to be sent, or sent with nothing heard since.
    Prepared,
    /// The runtime proved it never took it.
    NotSubmitted,
    /// Kitchen took it back before the runtime did. With no execution, someone withdrew the ticket
    /// while it waited.
    Withdrawn,
    /// Its turn started.
    Accepted,
    Completed,
    Failed,
    Interrupted,
    /// The runtime gave an error or no answer, which proves nothing.
    Unknown,
    /// An earlier attempt's answer came before this one was sent.
    Dropped,
}
impl Outcome {
    /// What a report's outcome says of the attempt it is for.
    fn reported(outcome: &str) -> Self {
        match outcome {
            "completed" => Self::Completed,
            "interrupted" => Self::Interrupted,
            _ => Self::Failed,
        }
    }
    fn may_have_run(self) -> bool {
        !matches!(
            self,
            Self::Queued | Self::NotSubmitted | Self::Withdrawn | Self::Dropped
        )
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    /// About to go; whether the other kitchen has it is unknown.
    Sending,
    Taken,
}

/// Where a ticket stands, worked out from its attempts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    /// Goes out when its agent is free.
    Waiting,
    /// With its agent now.
    Running,
    /// Answered.
    Finished,
    /// Ended without an answer, and kitchen knows so: its turn failed, or it was never sent.
    Failed,
    /// It may have run in full, in part or not at all. Never sent again unless asked for.
    Uncertain,
}

impl Attempt {
    fn is_open(&self) -> bool {
        matches!(self.outcome, Outcome::Prepared | Outcome::Accepted)
    }
    fn end(&mut self, outcome: Outcome) {
        self.outcome = outcome;
        self.ended_by = match outcome {
            Outcome::Completed | Outcome::Failed => None,
            Outcome::NotSubmitted => Some(EndedBy::Delivery),
            Outcome::Unknown => self.ended_by.or(Some(EndedBy::Delivery)),
            _ => self.ended_by,
        };
    }
}
impl Ticket {
    /// The latest attempt that was prepared for an agent.
    pub fn sent(&self) -> Option<&Attempt> {
        self.attempts.iter().rev().find(|a| a.execution.is_some())
    }
    fn sent_mut(&mut self) -> Option<&mut Attempt> {
        (self.attempts.iter_mut().rev()).find(|a| a.execution.is_some())
    }
    /// The name its latest delivery goes by. A resend to the same session has a name of its own, so
    /// the first one's files say nothing about it.
    pub fn delivery_key(&self) -> String {
        match self.sent() {
            Some(a) if a.number > 1 => format!("{}-{}", self.id, a.number),
            _ => self.id.clone(),
        }
    }
    /// Records that the ticket is about to go to `execution`; the caller saves before sending it.
    pub fn prepare(&mut self, execution: &str, now: u64) {
        if self.attempts.last().map(|a| a.outcome) != Some(Outcome::Queued) {
            self.add_attempt();
        }
        let attempt = self.attempts.last_mut().unwrap();
        attempt.execution = Some(execution.into());
        attempt.prepared_at = Some(now);
        attempt.outcome = Outcome::Prepared;
    }
    pub fn add_attempt(&mut self) {
        self.attempts.push(Attempt {
            number: self.attempts.last().map_or(1, |a| a.number + 1),
            execution: None,
            prepared_at: None,
            outcome: Outcome::Queued,
            turn: None,
            reply: None,
            ended_by: None,
        });
    }
    /// Records what became of the latest attempt sent.
    pub fn settle(&mut self, outcome: Outcome) {
        if let Some(a) = self.sent_mut() {
            a.end(outcome);
        }
    }
    /// Records why the latest attempt is about to end, unless it has ended.
    pub fn cut_off(&mut self, by: EndedBy) {
        if let Some(a) = self.sent_mut().filter(|a| a.is_open()) {
            a.ended_by.get_or_insert(by);
        }
    }
    /// Records a report's outcome, unless more is known of the attempt already.
    pub fn reported(&mut self, outcome: &str) {
        let known = [Outcome::NotSubmitted, Outcome::Withdrawn, Outcome::Unknown];
        let known = self.sent().is_some_and(|a| known.contains(&a.outcome));
        if !(known && outcome != "completed") {
            self.settle(Outcome::reported(outcome));
        }
    }
    /// Records that the latest attempt's turn started. Its end may have been read first.
    pub fn accepted(&mut self, turn: Option<String>) {
        if let Some(a) = self.sent_mut() {
            if a.outcome == Outcome::Prepared {
                a.outcome = Outcome::Accepted;
            }
            if turn.is_some() {
                a.turn = turn;
            }
        }
    }
    /// The latest attempt is proved never to have been taken, as `outcome` says, so the ticket waits
    /// in its old place, unless an earlier attempt has answered it.
    pub fn wait_again(&mut self, outcome: Outcome) {
        self.settle(outcome);
        if self.finished(self.cook == "sous") {
            self.status = "completed".into();
            self.finished_at = Some(crate::pause::now());
        } else {
            self.status = "queued".into();
        }
    }
    /// The attempt just prepared never went out, so the ticket keeps waiting.
    pub fn not_sent(&mut self) {
        if let Some(a) = self.attempts.last_mut() {
            (a.outcome, a.execution, a.prepared_at) = (Outcome::Queued, None, None);
        }
        self.status = "queued".into();
    }
    /// Whether the runtime didn't submit the attempt before the latest either.
    pub fn not_submitted_before(&self) -> bool {
        let mut sent = (self.attempts.iter().rev()).filter(|a| a.execution.is_some());
        sent.nth(1)
            .is_some_and(|a| a.outcome == Outcome::NotSubmitted)
    }
    /// What an agent is told ahead of a ticket that an earlier attempt may have run, else nothing.
    /// `prompted` reads the attempt's number back from the prompt.
    pub fn sent_again_note(&self) -> String {
        let Some((latest, earlier)) = self.attempts.split_last() else {
            return String::new();
        };
        let Some(ran) = earlier.iter().find(|a| a.outcome.may_have_run()) else {
            return String::new();
        };
        // A ticket from before attempts were recorded says only when it was queued.
        let (did, at) = match ran.prepared_at {
            Some(at) => ("sent", Some(at)),
            None => ("queued", self.queued_at),
        };
        let first = at
            .and_then(|at| chrono::DateTime::from_timestamp(at as i64, 0))
            .map(|at| {
                format!(
                    " It was first {did} on {}.",
                    at.format("%Y-%m-%d %H:%M UTC")
                )
            })
            .unwrap_or_default();
        format!(
            "{SENT_AGAIN}{}): an earlier attempt may have run in full or in part.{first} Check what was already done before repeating any of it.\n",
            latest.number
        )
    }
    /// Which attempt a prompt is, by the number it names. One that names none has no
    /// `sent_again_note`, so no attempt before it may have run. A number no attempt has is from the
    /// ticket's own text, which can quote another ticket's note.
    fn prompted(&self, number: Option<u32>) -> Option<usize> {
        let first = || {
            let ran = self.attempts.iter().position(|a| a.outcome.may_have_run());
            ran.or(self.attempts.len().checked_sub(1))
        };
        let named = |n| self.attempts.iter().position(|a| a.number == n);
        number.and_then(named).or_else(first)
    }
    /// Whether a prompt that names attempt `number` is the latest one sent, not an earlier one that
    /// started late.
    pub fn is_latest(&self, number: Option<u32>) -> bool {
        let latest = self.sent().map(|a| a.number);
        latest.is_none() || latest == self.prompted(number).map(|i| self.attempts[i].number)
    }
    /// Whether `id` is this ticket's permanent identity, its label or its label as status shows it.
    fn is_named(&self, id: &str) -> bool {
        self.uid.as_deref() == Some(id) || short(&self.id) == id || self.id == id
    }
    /// Whether someone withdrew it while it waited, and nobody asked for it since.
    pub fn is_withdrawn(&self) -> bool {
        self.status == "interrupted"
            && (self.attempts.last())
                .is_some_and(|a| a.outcome == Outcome::Withdrawn && a.execution.is_none())
    }
    fn finished(&self, cook_is_sous: bool) -> bool {
        // A sous's ticket is `completed` as soon as its turn starts, so its attempts decide.
        let by_status = self.status == "completed" && (self.attempts.is_empty() || !cook_is_sous);
        by_status
            || self.attempts.iter().any(|a| match a.reply {
                Some(reply) => reply == Reply::Taken,
                None => a.outcome == Outcome::Completed,
            })
    }
}
const SENT_AGAIN: &str = "Sent again (attempt ";
/// The attempt that `line`, a ticket's `sent_again_note`, names.
pub fn noted(line: &str) -> Option<u32> {
    let number = line.strip_prefix(SENT_AGAIN)?;
    number.split_once(')')?.0.parse().ok()
}

impl State {
    pub fn standing(&self, t: &Ticket) -> Standing {
        let agent = self.agents.get(&t.cook);
        if t.finished(t.cook == "sous") {
            return Standing::Finished;
        }
        let held = agent.is_some_and(|a| a.active.as_ref() == Some(&t.id));
        if t.status == "queued" && !held {
            return Standing::Waiting;
        }
        let doubt =
            (t.attempts.iter()).any(|a| a.outcome.may_have_run() && a.outcome != Outcome::Failed);
        let Some(attempt) = t.sent() else {
            // One from before attempts were recorded, or one that ended while it still waited.
            return match t.status.as_str() {
                _ if held => Standing::Running,
                _ if doubt => Standing::Uncertain,
                "failed" | "paused" => Standing::Failed,
                "interrupted" if t.uid.is_some() || t.is_withdrawn() => Standing::Failed,
                _ => Standing::Uncertain,
            };
        };
        match attempt.outcome {
            Outcome::Prepared | Outcome::Accepted if self.with_agent(t, attempt) => {
                Standing::Running
            }
            // One attempt that may have finished is enough, whatever became of the later ones.
            // `Completed` here is a turn that ended with its reply still on the way.
            _ if doubt => Standing::Uncertain,
            _ => Standing::Failed,
        }
    }
    /// Whether the agent it was sent to holds `attempt` or still runs its turn.
    pub fn with_agent(&self, t: &Ticket, attempt: &Attempt) -> bool {
        let Some(a) = self.agents.get(&t.cook) else {
            return false;
        };
        // A Claude that exited is no longer ready, and nothing is left to end its released turn.
        let released = (a.released.as_ref()).filter(|_| a.ready || a.backend != Backend::Claude);
        let turn = attempt.turn.as_ref();
        a.active.as_ref() == Some(&t.id)
            || turn.is_some() && (a.prompt.as_ref() == turn || released == turn)
    }
    /// Queues an uncertain or failed ticket once more, at someone's request. Asking again before it
    /// goes out changes nothing. With `after`, the number of the attempt someone decided on (0 if
    /// the ticket had none), neither does asking once a later one exists. The caller saves.
    pub fn resend(&mut self, id: &str, after: Option<u32>) -> anyhow::Result<&Ticket> {
        let Some(t) = self.tickets.iter().find(|t| t.is_named(id)) else {
            anyhow::bail!(
                "unknown ticket {id}; run kitchen status --full. A ticket kitchen has archived can't be sent again."
            );
        };
        let (cook, id) = (t.cook.clone(), t.id.clone());
        let latest = t.attempts.last().map_or(0, |a| a.number);
        match self.standing(t) {
            _ if after.is_some_and(|after| after != latest) => {}
            Standing::Waiting => {}
            Standing::Finished => {
                anyhow::bail!("ticket {id} has finished, so it isn't sent again")
            }
            Standing::Running => anyhow::bail!("ticket {id} is still with {cook}"),
            _ if t.attempts.iter().any(|a| self.with_agent(t, a)) => {
                anyhow::bail!(
                    "kitchen hasn't seen {cook}'s earlier turn on ticket {id} end, so it may still be running. If {cook} is idle, give it another ticket, which ends that turn, then resend this one."
                )
            }
            _ if !self.agents.contains_key(&cook) => anyhow::bail!(
                "{cook} is no longer in this kitchen, and ticket {id} isn't given to anyone else"
            ),
            Standing::Failed | Standing::Uncertain => {
                let t = self.tickets.iter_mut().find(|t| t.id == id).unwrap();
                // One from before attempts were recorded was sent, so this isn't its first.
                if t.attempts.is_empty() && t.uid.is_none() {
                    t.add_attempt();
                    t.attempts[0].outcome = Outcome::Unknown;
                }
                t.add_attempt();
                t.status = "queued".into();
                t.finished_at = None;
            }
        }
        Ok(self.tickets.iter().find(|t| t.id == id).unwrap())
    }
    /// Ends a ticket that waits in the queue, so it never goes out. Asking again changes nothing. It
    /// is saved as `interrupted`, like any ticket that ended unsent, and its `Withdrawn` attempt,
    /// prepared for no agent, says why. No report is filed, since one would start a turn of the
    /// sous. The caller saves.
    pub fn withdraw(&mut self, id: &str) -> anyhow::Result<&Ticket> {
        let Some(index) = self.tickets.iter().position(|t| t.is_named(id)) else {
            anyhow::bail!("unknown ticket {id}; run kitchen status --full");
        };
        let t = &self.tickets[index];
        if !t.is_withdrawn() {
            let (cook, id) = (&t.cook, &t.id);
            match self.standing(t) {
                Standing::Waiting => {}
                Standing::Running => anyhow::bail!(
                    "ticket {id} has already gone to {cook}, so it can't be withdrawn"
                ),
                Standing::Finished => {
                    anyhow::bail!("ticket {id} has finished, so it can't be withdrawn")
                }
                Standing::Failed | Standing::Uncertain => anyhow::bail!(
                    "ticket {id} has already ended and isn't waiting, so there is nothing to withdraw"
                ),
            }
            let t = &mut self.tickets[index];
            // One asked for by `resend` already has an attempt that waits.
            if t.attempts.last().map(|a| a.outcome) != Some(Outcome::Queued) {
                t.add_attempt();
            }
            t.attempts.last_mut().unwrap().outcome = Outcome::Withdrawn;
            t.status = "interrupted".into();
            t.finished_at = Some(crate::pause::now());
        }
        Ok(&self.tickets[index])
    }
    /// A prompt carrying ticket `label` started as `turn` in `execution`. `number` is the attempt
    /// the prompt names, which only one sent again does.
    pub fn turn_started(&mut self, execution: &str, label: &str, number: Option<u32>, turn: &str) {
        let tickets = self.tickets.iter_mut().rev();
        for t in tickets.filter(|t| t.id == label || short(&t.id) == label) {
            let attempt = t.prompted(number).map(|i| &mut t.attempts[i]);
            let this = |a: &&mut Attempt| {
                a.execution.as_deref() == Some(execution)
                    && a.outcome.may_have_run()
                    && a.turn.is_none()
            };
            if let Some(attempt) = attempt.filter(this) {
                attempt.turn = Some(turn.into());
                return;
            }
        }
    }
    /// Takes in the end of a turn no agent holds as its ticket's any more: a sous's, or one kitchen
    /// had stopped waiting for. True if it was an attempt's and its answer is now that ticket's.
    pub fn turn_ended(&mut self, cook: &str, turn: &str, text: &str, outcome: &str) -> bool {
        let of = |a: &Attempt| a.turn.as_deref() == Some(turn);
        let mut tickets = self.tickets.iter_mut();
        let Some(t) = tickets.find(|t| t.cook == cook && t.attempts.iter().any(of)) else {
            return false;
        };
        let attempt = t.attempts.iter_mut().find(|a| of(a)).unwrap();
        if attempt.outcome == Outcome::Completed {
            return false;
        }
        attempt.end(Outcome::reported(outcome));
        let (completed, number) = (attempt.outcome == Outcome::Completed, attempt.number);
        if !completed {
            return false;
        }
        if t.status == "queued"
            && let Some(next) = t.attempts.iter_mut().find(|a| a.outcome == Outcome::Queued)
        {
            next.outcome = Outcome::Dropped;
        }
        let held = self
            .agents
            .values()
            .any(|a| a.active.as_ref() == Some(&t.id));
        if !held {
            t.status = "completed".into();
            t.finished_at = Some(crate::pause::now());
        }
        if t.cook == "sous" {
            return false;
        }
        let id = t.id.clone();
        self.push_report(&id, Some(number), text.into(), outcome);
        true
    }
    /// Records why every turn of `name`'s that is still open is about to end.
    pub fn cut_off(&mut self, name: &str, by: EndedBy) {
        self.cut_off_where(name, by, |_, _| true);
    }
    /// Records why `name`'s turn `turn` ended.
    pub fn turn_cut_off(&mut self, name: &str, turn: &str, by: EndedBy) {
        self.cut_off_where(name, by, |a, attempt| {
            attempt.turn.as_deref() == Some(turn)
                || attempt.turn.is_none() && a.ticket_prompt.as_deref() == Some(turn)
        });
    }
    fn cut_off_where(&mut self, name: &str, by: EndedBy, of: impl Fn(&Agent, &Attempt) -> bool) {
        let Some(a) = self.agents.get(name) else {
            return;
        };
        let mut open = vec![];
        for (i, t) in self
            .tickets
            .iter()
            .enumerate()
            .filter(|(_, t)| t.cook == name)
        {
            for (j, attempt) in t.attempts.iter().enumerate().filter(|(_, at)| at.is_open()) {
                // An agent restarted around a turn that went on has a new execution.
                let its =
                    attempt.execution.as_ref() == Some(&a.execution) || self.with_agent(t, attempt);
                if its && of(a, attempt) {
                    open.push((i, j));
                }
            }
        }
        for (i, j) in open {
            self.tickets[i].attempts[j].ended_by.get_or_insert(by);
        }
    }
    /// The session `name` ran in has ended, so no turn of it is still running. A Claude's released
    /// turn is kept until it restarts, since a hook file can still tell its end.
    pub fn session_ended(&mut self, name: &str) {
        let Some(a) = self.agents.get_mut(name) else {
            return;
        };
        if a.backend != Backend::Claude {
            a.released = None;
        }
        let of = |attempt: &&mut Attempt| attempt.execution.as_ref() == Some(&a.execution);
        let tickets = self.tickets.iter_mut().filter(|t| t.cook == name);
        for attempt in tickets.flat_map(|t| &mut t.attempts).filter(of) {
            if attempt.is_open() {
                attempt.outcome = Outcome::Interrupted;
            }
        }
    }
    /// A reply to a ticket from the kitchen `to` is about to go, or has arrived there.
    pub fn replied(&mut self, id: &str, to: &Path, reply: Reply) -> bool {
        let of =
            |t: &&mut Ticket| (t.id == id || short(&t.id) == id) && t.origin.as_deref() == Some(to);
        let Some(attempt) = (self.tickets.iter_mut().rev().find(of)).and_then(Ticket::sent_mut)
        else {
            return false;
        };
        // Once one reply arrived, a later one that didn't changes nothing.
        if attempt.reply != Some(Reply::Taken) {
            attempt.reply = Some(reply);
        }
        true
    }
    /// Checks work that isn't known to be finished against `archive.jsonl`, where finished work
    /// goes, before any of it is sent. Returns the tickets that can't be sent, and why; each then
    /// has an attempt that says it may have run. One someone asked to send again still goes.
    pub fn check_archive(&mut self, path: &Path) -> Vec<(String, String)> {
        let open: Vec<_> = (self.tickets.iter())
            .filter(|t| self.standing(t) != Standing::Finished)
            .map(|t| {
                let asked = (t.attempts.last()).is_some_and(|a| a.outcome == Outcome::Queued);
                (t.id.clone(), t.uid.clone(), t.status == "queued" && !asked)
            })
            .collect();
        if open.is_empty() {
            return vec![];
        }
        let (mut finished, mut unclear) = (HashSet::new(), HashSet::new());
        let read = scan(path, |line| {
            let named = |(id, uid, _): &&(String, Option<String>, bool)| {
                uid.as_ref().map_or(line.contains(id.as_str()), |uid| {
                    line.contains(uid.as_str())
                })
            };
            for (id, uid, _) in open.iter().filter(named) {
                #[derive(Deserialize)]
                struct Line {
                    ticket: Option<Ticket>,
                    report: Option<Report>,
                }
                let Ok(line) = serde_json::from_str::<Line>(line) else {
                    unclear.insert(id.clone());
                    continue;
                };
                let Some(uid) = uid else {
                    // Eight characters alone never say it is the same ticket.
                    let ticket = line.ticket.is_some_and(|t| t.id == *id);
                    if ticket || line.report.is_some_and(|r| r.ticket.as_ref() == Some(id)) {
                        unclear.insert(id.clone());
                    }
                    continue;
                };
                let ticket = (line.ticket)
                    .is_some_and(|t| t.uid.as_ref() == Some(uid) && t.finished(t.cook == "sous"));
                let report = (line.report).is_some_and(|r| {
                    r.ticket_uid.as_ref() == Some(uid) && r.outcome == "completed"
                });
                if ticket || report {
                    finished.insert(id.clone());
                }
            }
        });
        for t in self.tickets.iter_mut().filter(|t| finished.contains(&t.id)) {
            t.status = "completed".into();
            t.finished_at.get_or_insert_with(crate::pause::now);
            match t.attempts.last_mut() {
                Some(a) if a.outcome == Outcome::Queued => a.outcome = Outcome::Dropped,
                Some(a) => a.outcome = Outcome::Completed,
                None => {}
            }
        }
        let why = match &read {
            Ok(()) => "an archived ticket has the same ID, so it may already have run".to_owned(),
            Err(e) => {
                format!("the archive that would show whether it finished can't be read ({e})")
            }
        };
        let unsent: Vec<_> = (open.into_iter())
            .filter(|(id, _, waiting)| {
                *waiting && !finished.contains(id) && (read.is_err() || unclear.contains(id))
            })
            .map(|(id, ..)| (id, why.clone()))
            .collect();
        for (id, _) in &unsent {
            let t = self.tickets.iter_mut().find(|t| t.id == *id).unwrap();
            t.add_attempt();
            t.attempts.last_mut().unwrap().outcome = Outcome::Unknown;
        }
        unsent
    }
}
/// Calls `each` with every line; no archive yet is an empty one.
fn scan(path: &Path, mut each: impl FnMut(&str)) -> std::io::Result<()> {
    let file = match fs::File::open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        file => file?,
    };
    let mut lines = BufReader::new(file);
    let mut line = Vec::new();
    while lines.read_until(b'\n', &mut line)? > 0 {
        each(&String::from_utf8_lossy(&line));
        line.clear();
    }
    Ok(())
}
/// A new ticket's permanent identity: the kitchen that made it and an id that is never used again.
pub fn uid(home: &Path) -> String {
    let kitchen = home.file_name().unwrap_or_default().to_string_lossy();
    format!("{kitchen}/{}", uuid::Uuid::new_v4())
}
/// The name the delivery of the ticket `agent` holds goes by.
pub fn held_key(tickets: &[Ticket], agent: &Agent) -> Option<String> {
    let ticket = tickets
        .iter()
        .find(|t| agent.active.as_ref() == Some(&t.id));
    ticket.map(Ticket::delivery_key)
}
