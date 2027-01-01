//! Moving the sous between Claude and Codex. Neither can open the other's conversation, so the new
//! sous starts a fresh one and is handed a written handoff. Kitchen writes it, because the sous
//! being replaced may have no usage left to run a turn.
//!
//! The old sous stops first, so two never lead at once, and stays on record until the new one has
//! checked in. If that one fails, the old one is resumed. Each step is saved before the next, so a
//! supervisor that starts midway goes on from there.

use super::*;
use crate::state::{LeadProfile, LeadSwitch, SwitchPhase};
use std::{fmt::Write, time::Instant};

/// How long a new sous has for its role turn, which Codex runs before its window opens.
const ROLE_TURN: u64 = 180;
/// The handoff's name in the kitchen's notes. The one before it is kept under its date.
pub(super) const FILE: &str = "sous-handoff.md";
/// How many of the old conversation's last messages the handoff quotes, and how much of each.
const QUOTED: usize = 16;
const QUOTED_CHARS: usize = 3000;

/// What this supervisor knows of a sous on its way between backends, or on Codex, beyond the saved
/// state.
#[derive(Default)]
pub(super) struct Progress {
    stop: Option<Stop>,
    /// Why the new sous won't start.
    problem: Option<String>,
    /// When the new sous's process was last looked for.
    looked: Option<Instant>,
    pub(super) mail: codex_mail::Mail,
}
/// The old sous was told to stop, and its process hadn't exited yet.
struct Stop {
    process: Option<platform::Process>,
    since: Instant,
}

fn title(backend: Backend) -> &'static str {
    match backend {
        Backend::Claude => "Claude",
        Backend::Codex => "Codex",
        Backend::Agy => "agy",
        Backend::Hermes => "Hermes",
    }
}
/// `text`, cut to its last `QUOTED_CHARS` characters, as a Markdown quote.
fn quoted(text: &str) -> String {
    let skip = text.chars().count().saturating_sub(QUOTED_CHARS);
    let kept: String = text.chars().skip(skip).collect();
    let cut = if skip > 0 { "[…] " } else { "" };
    let lines: Vec<_> = kept.lines().map(|l| format!("> {l}")).collect();
    format!("{cut}\n{}", lines.join("\n")).trim_start().into()
}

impl Supervisor {
    /// Whether the sous is on its way from one backend to the other.
    pub(super) fn switching_lead(&self) -> bool {
        self.state.lead_switch.is_some()
    }
    fn starting_lead(&self) -> bool {
        (self.state.lead_switch.as_ref()).is_some_and(|s| s.phase == SwitchPhase::Starting)
    }
    /// The switch for status: null when there is none.
    pub(super) fn lead_switch_status(&self) -> Value {
        let (Some(switch), Some(lead)) = (&self.state.lead_switch, self.state.agents.get("sous"))
        else {
            return Value::Null;
        };
        let (from, to) = match switch.phase {
            SwitchPhase::Stopping => (lead.backend, switch.other.backend),
            SwitchPhase::Starting => (switch.other.backend, lead.backend),
        };
        json!({"from": from, "to": to, "phase": switch.phase})
    }
    /// Asks for a sous on `backend` in place of the one that runs now. What can be checked is
    /// checked here, while the old one still runs.
    pub(super) fn move_lead(
        &mut self,
        backend: Backend,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<Value> {
        if !matches!(backend, Backend::Claude | Backend::Codex) {
            bail!("the sous runs on claude or codex");
        }
        self.drain_events()?;
        if self.switching_lead() {
            bail!("the sous is already moving to another backend");
        }
        let old = (self.state.agents.get("sous")).context("the sous is not running")?;
        if old.role != "sous" {
            bail!("this kitchen's sous was saved without its role, so it can't be replaced");
        }
        if old.backend == backend {
            return match model {
                Some(model) if effort.is_none() => self.change_lead_model(model),
                Some(_) => bail!("--effort is only for a change of backend"),
                None => bail!("the sous already runs on {}", title(backend)),
            };
        }
        let old = old.clone();
        let pending = (old.cutover.as_ref()).is_some_and(|p| p.phase != CutoverPhase::Failed)
            || old.moving
            || old.carry
            || old.restarting
            || self.relaunching()
            // One that has exited has no mailbox either, but nothing is going to restart it.
            || (self.awaits_relaunch(&old) && old.handle.alive(&mut *self.host));
        if pending {
            bail!("the sous already has a restart or a change of account or model pending");
        }
        if !old.cwd.is_dir() {
            bail!("the sous's project folder no longer exists");
        }
        let (cwd, from) = (old.cwd.clone(), old.backend);
        // Going back takes up what the sous had there, unless something else was asked for.
        let before = (self.state.lead_before.clone()).filter(|p| p.backend == backend);
        let (account, last_model, last_effort) =
            before.map_or((None, None, None), |p| (p.account, p.model, p.effort));
        // Claude Code has a model named default; for Codex it is naming none.
        let model = match model {
            Some("default") if backend == Backend::Codex => None,
            Some(model) => Some(model.to_owned()),
            None => last_model,
        };
        let mut new = new_agent(
            "sous",
            "sous",
            cwd,
            Profile {
                backend,
                model,
                effort: effort.map(String::from).or(last_effort),
                permissions: settings::for_kitchen(&self.home)?.permissions,
                account,
                record_lifecycle: false,
            },
        )?;
        if backend == Backend::Codex {
            self.codex.preflight(&self.home, &self.state, &new)?;
        } else {
            new.binding = Some(claude::bind(&self.home, &new, &new.account, self.login)?);
        }
        let told = json!({
            "agent": "sous",
            "status": "pending",
            "from": from,
            "to": backend,
            "model": new.model,
        });
        self.state.lead_switch = Some(LeadSwitch {
            phase: SwitchPhase::Stopping,
            other: Box::new(new),
            interrupted: false,
            unstopped: false,
            process: None,
        });
        // A kitchen whose resume failed is still marked suspended, and does nothing until it isn't.
        let was = (self.state.suspended, self.state.run_state);
        (self.state.suspended, self.state.run_state) = (false, Some(RunState::Running));
        if let Err(error) = self.save() {
            self.state.lead_switch = None;
            (self.state.suspended, self.state.run_state) = was;
            return Err(error);
        }
        self.lead.stop = None;
        self.lead.problem = None;
        Ok(told)
    }
    /// Takes a switch in progress one step further.
    pub(super) fn step_lead_switch(&mut self) -> Result<()> {
        match self.state.lead_switch.as_ref().map(|s| s.phase) {
            None => Ok(()),
            Some(SwitchPhase::Stopping) => self.stop_old_lead(),
            Some(SwitchPhase::Starting) => match self.new_lead_problem() {
                Some(problem) => self.restore_lead(&problem),
                None => Ok(()),
            },
        }
    }
    fn stop_old_lead(&mut self) -> Result<()> {
        let Some(stop) = &self.lead.stop else {
            let old = self.state.agents["sous"].clone();
            let saved = self.state.lead_switch.as_ref().unwrap().process.clone();
            let interrupted = old.prompt.is_some()
                || old.released.is_some()
                || (old.busy && old.active.is_none());
            self.state.lead_switch.as_mut().unwrap().interrupted |= interrupted;
            self.save()?;
            // A Codex turn goes on without its window. One that can't be reached doesn't hold the
            // switch up: this may be the way off a Codex that no longer answers.
            let warnings = self.codex.interrupt(&old);
            // Before the turn's own end is read, which would say someone stopped it. A Claude works
            // on until it is stopped below, which can fail.
            if old.backend != Backend::Claude {
                self.state.cut_off("sous", EndedBy::Restart);
            }
            if !warnings.is_empty() {
                eprintln!("moving the sous: {}", warnings.join("; "));
                self.state.lead_switch.as_mut().unwrap().unstopped = true;
                self.save()?;
            }
            // Saved, so a supervisor cut off here still knows what has to be gone before the next
            // sous starts.
            let process = old.handle.process(&*self.host).or(saved);
            self.state.lead_switch.as_mut().unwrap().process = process.clone();
            self.save()?;
            if let Err(error) = old.handle.stop(&mut *self.host)
                && old.handle.alive(&mut *self.host)
            {
                return self.keep_lead(&format!("it could not be stopped: {error:#}"));
            }
            self.lead.stop = Some(Stop {
                process,
                since: Instant::now(),
            });
            return Ok(());
        };
        let waited = stop.since.elapsed();
        let process = stop.process.clone().filter(|p| p.alive());
        let old = &self.state.agents["sous"];
        if process.is_some() || old.handle.alive(&mut *self.host) {
            if waited < Duration::from_secs(12) {
                if let Some(process) = process.filter(|_| waited >= Duration::from_secs(10)) {
                    platform::kill(process.pid);
                }
                return Ok(());
            }
            return self.keep_lead("its process did not exit");
        }
        self.lead.stop = None;
        self.replace_old_lead()
    }
    /// Gives a switch up before the old sous has stopped.
    fn keep_lead(&mut self, why: &str) -> Result<()> {
        self.lead.stop = None;
        let switch = self.state.lead_switch.take().context("no switch")?;
        self.state.untracked(
            "sous",
            format!("switch-failed:{}", switch.other.execution),
            format!(
                "Kitchen kept the sous on {}: {why}.",
                title(self.state.agents["sous"].backend)
            ),
            "warning",
        );
        self.save()
    }
    /// The old sous has exited: puts the new one in its place and starts it.
    fn replace_old_lead(&mut self) -> Result<()> {
        self.drain_events()?;
        let reason = "the sous was stopped to move it to another backend";
        let turn = self.state.agents["sous"].prompt.clone();
        if self.state.agents["sous"].backend == Backend::Claude {
            self.settle("sous", reason);
        } else {
            self.free("sous", reason, EndedBy::Restart);
            self.state.session_ended("sous");
        }
        self.write_handoff()?;
        let switch = self.state.lead_switch.as_mut().context("no switch")?;
        let old = self.state.agents.get_mut("sous").unwrap();
        (old.ready, old.startup_deadline, old.blocked) = (false, None, None);
        // A Codex turn that couldn't be stopped stays on record, to be stopped when Codex answers.
        let turn = turn.filter(|_| switch.unstopped);
        (old.busy, old.prompt, old.released) = (turn.is_some(), turn, None);
        std::mem::swap(old, &mut switch.other);
        switch.phase = SwitchPhase::Starting;
        // No longer the old sous, but the new one, which hasn't started.
        let backend = old.backend;
        let wait = if backend == Backend::Codex {
            ROLE_TURN
        } else {
            30
        };
        old.startup_deadline = Some(crate::pause::now() + wait);
        for report in self.state.reports.iter_mut().filter(|r| !r.acknowledged) {
            report.sent_to = None;
        }
        self.save()?;
        claude::retire(&self.home, &self.state.lead_switch.as_ref().unwrap().other);
        let started = if backend == Backend::Codex {
            self.start_codex_lead()
        } else {
            self.start_claude_lead()
        };
        match started {
            Ok(()) => self.save(),
            Err(error) => self.restore_lead(&format!("{error:#}")),
        }
    }
    fn start_codex_lead(&mut self) -> Result<()> {
        // Connecting checks every Codex conversation in the state, and this one doesn't exist yet.
        let mut new = self.state.agents.remove("sous").context("no sous")?;
        let hired = self.codex.hire(&self.home, &self.state, &mut new);
        self.state.agents.insert("sous".into(), new.clone());
        hired?;
        self.save()?;
        let turn = self.codex.bootstrap(&self.home, &new)?;
        let new = self.state.agents.get_mut("sous").unwrap();
        new.last_observed_turn = Some(turn.clone());
        (new.prompt, new.busy) = (Some(turn), true);
        Ok(())
    }
    fn start_claude_lead(&mut self) -> Result<()> {
        let launch = (self.claude).launch(&self.home, &self.state.agents["sous"], false)?;
        let handle = Handle::Hosted(self.host.start(&launch)?);
        self.state.agents.get_mut("sous").unwrap().handle = handle;
        Ok(())
    }
    /// Why the new sous won't take over, if it won't.
    fn new_lead_problem(&mut self) -> Option<String> {
        if let Some(problem) = self.lead.problem.take() {
            return Some(problem);
        }
        let new = &self.state.agents["sous"];
        if (new.startup_deadline).is_none_or(|at| crate::pause::now() >= at) {
            return Some(match new.backend {
                Backend::Claude => claude::startup_problem(),
                _ => "It did not check in in time.".into(),
            });
        }
        if !matches!(new.handle, Handle::Starting) {
            if (self.lead.looked).is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
                return None;
            }
            self.lead.looked = Some(Instant::now());
            return (!new.handle.alive(&mut *self.host))
                .then(|| "It exited before it checked in.".into());
        }
        // Its start wasn't saved, so an earlier supervisor stopped in the middle of it.
        (new.prompt.is_none()).then(|| "Kitchen stopped while it was starting.".into())
    }
    /// Notes why the new sous failed to start, for the next step. True if one is starting.
    pub(super) fn lead_failed(&mut self, why: &str) -> bool {
        let starting = self.starting_lead();
        if starting {
            self.lead.problem = Some(why.into());
        }
        starting
    }
    /// Stops the new sous and puts the old one back on record, still stopped.
    fn drop_new_lead(&mut self) -> Result<Agent> {
        self.lead.problem = None;
        let new = self.state.agents["sous"].clone();
        let process = new.handle.process(&*self.host);
        for warning in self.codex.retire(&new) {
            eprintln!("stopping the new sous: {warning}");
        }
        let stopped = new.handle.stop(&mut *self.host);
        if let Some(process) = process {
            let one = [("sous".to_owned(), process.clone())];
            if !crate::session::wait_for_exit(&one).is_empty() {
                platform::kill(process.pid);
                if let Some(left) = crate::session::wait_for_exit(&one).pop() {
                    bail!("{left}");
                }
            }
        } else if new.handle.alive(&mut *self.host) {
            stopped?;
            bail!("the new sous is still running");
        }
        let switch = self.state.lead_switch.take().context("no switch")?;
        self.state.agents.insert("sous".into(), *switch.other);
        claude::retire(&self.home, &new);
        Ok(new)
    }
    /// The new sous can't lead: goes back to the old one, in its own conversation.
    fn restore_lead(&mut self, why: &str) -> Result<()> {
        let to = title(self.state.agents["sous"].backend);
        if let Err(error) = self.drop_new_lead() {
            // Never two at once. The switch stays, and this is tried again.
            eprintln!("moving the sous back: {error:#}");
            self.lead.problem = Some(why.into());
            return Ok(());
        }
        self.save()?;
        let old = self.state.agents.get_mut("sous").unwrap();
        let from = title(old.backend);
        if let Some(plan) = &mut old.cutover {
            plan.account.clone_from(&old.account);
            plan.model = None;
        }
        eprintln!("the sous could not move to {to}: {why}");
        let other = if old.backend == Backend::Claude {
            "kitchen start-over to start a new conversation"
        } else {
            "kitchen lead-model --backend claude to try the move again"
        };
        match self.resume_checked("sous", None, None, false) {
            // It never had a turn, so there was no conversation to go back to.
            Ok(result) if result["resumed"] != true => self.tell_lead(format!(
                "You are this kitchen's sous, on {from}. Kitchen tried to move the sous to {to}, and could not start it there. Tell the head chef. Read {} first: it says what was in progress. Then go on from there, and check what already happened before repeating any action. Waiting tickets and unread reports follow as messages.\nWhat went wrong on {to}: {why}",
                self.home.join("notes").join(FILE).display(),
            )),
            Ok(_) => self.tell_lead(format!(
                "Kitchen could not start the sous on {to}, so you are still the sous, on {from}, in this conversation. Tell the head chef. Then continue any work the attempt interrupted, and check what already happened before repeating any action.\nWhat went wrong: {why}"
            )),
            Err(error) => {
                let reason = format!(
                    "The sous could not start on {to}: {why}\nKitchen could not bring it back on {from} either: {error:#}\nIts conversation, tickets and reports are kept. Run kitchen open --resume to try again, or {other}."
                );
                (self.state).block("sous", BlockKind::Startup, "startup".into(), reason);
                // For whichever sous comes next, the old one or a new one.
                (self.state.tickets)
                    .retain(|t| !(t.cook == "sous" && t.status == "queued" && is_continuation(t)));
                self.tell_lead(format!(
                    "Kitchen tried to move this kitchen's sous from {from} to {to}. That failed, and the sous was stopped until now. Tell the head chef. If you don't remember this kitchen's work, you are its new sous: read {} first, which says what was in progress. Then go on from there, and check what already happened before repeating any action.\nWhat went wrong on {to}: {why}",
                    self.home.join("notes").join(FILE).display(),
                ));
            }
        }
        self.save()
    }
    /// Ends a switch because the kitchen is stopping, leaving the old sous on record.
    pub(super) fn abandon_lead_switch(&mut self) -> Result<()> {
        self.lead.stop = None;
        if self.starting_lead() {
            self.drop_new_lead()?;
        }
        self.state.lead_switch = None;
        Ok(())
    }
    /// The new sous has checked in, so it leads from here. The caller saves.
    pub(super) fn finish_lead_switch(&mut self) {
        if !self.starting_lead() {
            return;
        }
        let switch = self.state.lead_switch.take().unwrap();
        let old = *switch.other;
        self.lead.problem = None;
        let new = self.state.agents["sous"].clone();
        self.keep_own_login(&new);
        self.lead.mail = codex_mail::Mail::default();
        // What an earlier move or restart still had to say was for the sous before this one.
        (self.state.tickets)
            .retain(|t| !(t.cook == "sous" && t.status == "queued" && is_continuation(t)));
        let archived = if old.backend == Backend::Codex {
            self.codex.archive(&self.home, &self.state, &old)
        } else {
            Ok(())
        };
        let still_running = if switch.unstopped && archived.is_err() {
            " Kitchen could not stop its last turn, which may still be running on Codex."
        } else {
            ""
        };
        self.tell_lead(format!(
            "You have just taken over as this kitchen's sous. Until now the sous ran on {}, in a conversation that can't be opened here.{still_running} Read {} first: it says what was in progress. Then go on from there, and check what already happened before repeating any action. Waiting tickets and unread reports follow as messages.",
            title(old.backend),
            self.home.join("notes").join(FILE).display(),
        ));
        if let Err(error) = archived {
            eprintln!("archiving the old sous's conversation: {error:#}");
        }
        self.state.lead_before = Some(LeadProfile {
            backend: old.backend,
            account: old.account,
            model: old.model,
            effort: old.effort,
        });
    }
    /// Queues a message from kitchen that the sous gets ahead of its other tickets.
    pub(super) fn tell_lead(&mut self, text: String) {
        let ticket = Ticket {
            id: self.state.ticket_id(),
            cook: "sous".into(),
            text,
            status: "queued".into(),
            origin: None,
            reply_to: None,
            from: Some(CUTOVER_NOTICE_SENDER.into()),
            notice: true,
            queued_at: Some(crate::pause::now()),
            finished_at: None,
            uid: Some(attempt::uid(&self.home)),
            attempts: vec![],
        };
        self.state.tickets.push(ticket);
    }
    fn write_handoff(&self) -> Result<()> {
        let notes = self.home.join("notes");
        fs::create_dir_all(&notes)?;
        let path = notes.join(FILE);
        // The sous it was for may never have acted on it, so the new one points to it.
        let earlier = match fs::metadata(&path).and_then(|m| m.modified()) {
            Ok(written) => {
                let written = chrono::DateTime::<chrono::Utc>::from(written);
                let kept = format!("sous-handoff-{}.md", written.format("%Y%m%d-%H%M%S"));
                fs::copy(&path, notes.join(&kept))?;
                Some(notes.join(kept))
            }
            Err(_) => None,
        };
        platform::atomic(&path, self.lead_handoff(earlier).as_bytes())
    }
    /// What the new sous needs to know, from kitchen's own records and the old conversation.
    fn lead_handoff(&self, earlier: Option<PathBuf>) -> String {
        let old = &self.state.agents["sous"];
        let switch = self.state.lead_switch.as_ref().unwrap();
        let mut out = format!(
            "# Handoff: the sous moved from {} to {}\n\nKitchen wrote this when it stopped the old sous. It isn't a message from the head chef: it records what was going on.\n",
            title(old.backend),
            title(switch.other.backend)
        );
        // Writing to a String can't fail.
        let _ = if switch.interrupted {
            writeln!(
                out,
                "\nThe old sous was in the middle of a turn when it was stopped. Its last action may be half done: check before repeating it."
            )
        } else {
            writeln!(out, "\nThe old sous was idle when it was stopped.")
        };
        if switch.unstopped {
            let _ = writeln!(
                out,
                "\nCodex didn't confirm that it stopped that turn, so it may have gone on for a while."
            );
        }
        if let Some(earlier) = earlier {
            let _ = writeln!(
                out,
                "\nThe handoff from an earlier move is in {}. Read that too: the old sous may not have got to all of it.",
                earlier.display()
            );
        }
        let own = self.home.join("notes/handoff.md");
        if own.is_file() {
            let _ = writeln!(
                out,
                "\nThe old sous's own notes are in {}. They may be older than what follows.",
                own.display()
            );
        }
        let _ = writeln!(out, "\n## Cooks\n");
        let mut cooks = (self.state.agents.values())
            .filter(|a| a.name != "sous")
            .peekable();
        if cooks.peek().is_none() {
            let _ = writeln!(out, "None.");
        }
        for a in cooks {
            let _ = writeln!(
                out,
                "- `{}`: role {}, on {}, in {}{}",
                a.name,
                a.role,
                title(a.backend),
                a.cwd.display(),
                if a.busy { ", busy" } else { "" }
            );
        }
        let _ = writeln!(out, "\n## Unfinished tickets\n");
        let unfinished = |t: &&Ticket| {
            let standing = self.state.standing(t);
            // One withdrawn after an attempt that may have run is uncertain, and stays listed.
            let taken_back = standing == Standing::Failed && t.is_withdrawn();
            standing != Standing::Finished
                && !taken_back
                && !(t.cook == "sous" && is_continuation(t))
        };
        let mut tickets = self.state.tickets.iter().filter(unfinished).peekable();
        if tickets.peek().is_none() {
            let _ = writeln!(out, "None.");
        }
        for t in tickets {
            let to = if t.cook == "sous" {
                "to you"
            } else {
                t.cook.as_str()
            };
            let state = match self.state.standing(t) {
                Standing::Waiting if t.cook == "sous" => {
                    "waiting; it reaches you as its own message"
                }
                Standing::Waiting => "waiting",
                Standing::Running => "running",
                _ => "may have been cut off",
            };
            let _ = writeln!(
                out,
                "- {} ({to}, {state}):\n{}",
                short(&t.id),
                quoted(&t.text)
            );
        }
        let unread = self.state.reports.iter().filter(|r| !r.acknowledged);
        let _ = writeln!(
            out,
            "\n## Unread reports\n\n{}. Each reaches you as its own message; `kitchen reports` lists them.",
            unread.count()
        );
        let _ = writeln!(out, "\n## The end of the old conversation\n");
        let source = crate::transcript::Source {
            agent: old.name.clone(),
            backend: old.backend,
            session: old.session.clone(),
            path: old.transcript.clone(),
            codex_home: codex::home_of(&self.home, old).ok(),
        };
        match crate::transcript::recent(&source, QUOTED) {
            Ok(said) if said.is_empty() => {
                let _ = writeln!(out, "Nothing was said yet.");
            }
            Ok(said) => {
                let _ = writeln!(
                    out,
                    "Its last messages, oldest first, without tool calls. \"To the sous\" is the head chef, a ticket or a report."
                );
                for (role, text) in said {
                    let who = if role == "user" {
                        "To the sous"
                    } else {
                        "The sous"
                    };
                    let _ = writeln!(out, "\n**{who}:**\n\n{}", quoted(&text));
                }
            }
            Err(error) => {
                let _ = writeln!(out, "Kitchen could not read it: {error:#}");
            }
        }
        out
    }
}
