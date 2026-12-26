//! Handing tickets and reports to a sous on Codex. Codex starts a turn when it is asked to, so each
//! goes out while the sous is idle, one per turn. What Codex refuses never started, and waits; what
//! it may have taken is never sent twice, since the sous could act on it twice.

use super::*;
use std::{borrow::Cow, time::Instant};

/// How long to leave Codex alone after a failure. It doubles with each one in a row.
const LONGEST: Duration = Duration::from_secs(300);
fn retry() -> Duration {
    #[cfg(feature = "test-host")]
    if let Some(pause) = std::env::var("KITCHEN_TEST_CODEX_RETRY_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        return Duration::from_millis(pause);
    }
    Duration::from_secs(10)
}
/// After this many refusals in a row, something else is tried in the refused message's place.
const TRIES: u32 = 2;
/// Marks a report on its way, in place of the conversation that has it.
const HANDING: &str = "being handed over";

/// The next thing to hand over, by its place in the state.
#[derive(Clone, Copy)]
pub(super) enum Item {
    Ticket(usize),
    Report(usize),
}
/// How handing things over has gone since Codex last took one.
#[derive(Default)]
pub(super) struct Mail {
    trouble: Option<Trouble>,
    refused: Option<Refused>,
}
struct Trouble {
    /// Unix seconds.
    since: u64,
    last: Instant,
    failures: u32,
    why: String,
}
/// The message Codex refused last.
struct Refused {
    id: String,
    tries: u32,
    /// Codex has taken another since, so it is this one it won't have.
    took_another: bool,
}
impl Mail {
    fn waits(&self) -> bool {
        self.trouble.as_ref().is_some_and(|t| {
            let pause = retry() * 2u32.pow(t.failures.saturating_sub(1).min(5));
            t.last.elapsed() < pause.min(LONGEST)
        })
    }
    fn failed(&mut self, error: &anyhow::Error) {
        eprintln!("handing the sous a message: {error:#}");
        let trouble = self.trouble.get_or_insert_with(|| Trouble {
            since: crate::pause::now(),
            last: Instant::now(),
            failures: 0,
            why: String::new(),
        });
        trouble.last = Instant::now();
        trouble.failures += 1;
        trouble.why = format!("{error:#}");
    }
    /// Codex refused message `id`. True if it takes others, so there is no use in going on with it.
    fn turned_down(&mut self, id: &str, error: &anyhow::Error) -> bool {
        match &mut self.refused {
            Some(r) if r.id == id && r.took_another => {
                eprintln!("handing the sous a message: {error:#}");
                self.refused = None;
                return true;
            }
            Some(r) if r.id == id => r.tries += 1,
            // Refusing whatever it is offered says nothing about either message.
            Some(r) if r.tries >= TRIES => self.refused = None,
            _ => {
                self.refused = Some(Refused {
                    id: id.into(),
                    tries: 1,
                    took_another: false,
                });
            }
        }
        self.failed(error);
        false
    }
    pub(super) fn took(&mut self, id: &str) {
        self.trouble = None;
        match &mut self.refused {
            Some(r) if r.id != id => r.took_another = true,
            _ => self.refused = None,
        }
    }
    /// Agent `a` as status shows it: a sous Codex takes nothing for is blocked.
    pub(super) fn shown<'a>(&self, a: &'a Agent) -> Cow<'a, Agent> {
        let lead = a.name == "sous" && a.backend == Backend::Codex && a.blocked.is_none();
        let Some(trouble) = self.trouble.as_ref().filter(|_| lead) else {
            return Cow::Borrowed(a);
        };
        let mut a = a.clone();
        a.blocked = Some(crate::state::Blocked {
            id: "codex-refuses".into(),
            kind: None,
            reason: format!(
                "Codex isn't taking the sous's tickets and reports. They are kept, and Kitchen keeps trying. The last answer: {}",
                trouble.why
            ),
            since: trouble.since,
            reported: true,
            behind: None,
        });
        Cow::Owned(a)
    }
}
/// What ticket `id` says, for the report that it may not have arrived, if it is kitchen's own
/// message to the sous: nobody else could send that again.
pub(super) fn said(state: &State, id: &str) -> String {
    let ours = |t: &&Ticket| t.id == id && t.cook == "sous" && is_continuation(t);
    match state.tickets.iter().find(ours) {
        Some(t) => format!(
            "\nIt was a message from Kitchen. If you haven't seen it, it said:\n{}",
            t.text
        ),
        None => String::new(),
    }
}

impl Supervisor {
    /// What an idle Codex sous gets next, if it can be handed anything now: kitchen's own messages
    /// first, then tickets, then reports.
    pub(super) fn next_for_codex_lead(&mut self, sous: &Agent) -> Option<Item> {
        if self.lead.mail.waits() || !self.codex.answers(sous) {
            return None;
        }
        let session = sous.session.as_deref().unwrap_or(&sous.execution);
        let tickets = self.state.tickets.iter().enumerate();
        let mut waiting: Vec<_> = tickets
            .filter(|(_, t)| t.cook == "sous" && t.status == "queued")
            .collect();
        waiting.sort_by_key(|(_, t)| !is_continuation(t));
        let reports = self.state.reports.iter().enumerate().filter(|(_, r)| {
            let sent = r.sent_to.as_deref();
            !r.acknowledged
                && sent != Some(session)
                && !sent.is_some_and(|s| s.starts_with("refused"))
        });
        let mut queue = (waiting.into_iter())
            .map(|(i, t)| (t.id.as_str(), Item::Ticket(i)))
            .chain(reports.map(|(i, r)| (r.id.as_str(), Item::Report(i))));
        let first = queue.next()?;
        Some(match &self.lead.mail.refused {
            Some(r) if r.took_another => {
                let mut rest = std::iter::once(first).chain(queue);
                rest.find(|(id, _)| *id == r.id).unwrap_or(first).1
            }
            Some(r) if r.id == first.0 && r.tries >= TRIES => queue.next().unwrap_or(first).1,
            _ => first.1,
        })
    }
    /// The ticket at `index` could not be handed to the Codex sous.
    pub(super) fn lead_ticket_failed(&mut self, index: usize, error: &anyhow::Error) {
        let ticket = &mut self.state.tickets[index];
        let id = ticket.id.clone();
        let text = if !codex::refused(error) {
            self.lead.mail.failed(error);
            ticket.settle(Outcome::Unknown);
            format!("delivery interrupted: {error}")
        } else if self.lead.mail.turned_down(&id, error) {
            ticket.settle(Outcome::NotSubmitted);
            format!(
                "Codex refused this ticket and took others, so Kitchen gave up on it: {error:#}"
            )
        } else {
            ticket.not_sent();
            return;
        };
        let text = text + &said(&self.state, &id);
        self.state.report(&id, text, "interrupted");
    }
    /// Hands the next unread report to a Codex sous that is idle. Its tickets go first.
    pub(super) fn report_to_codex_lead(&mut self, sous: &Agent) -> Result<()> {
        if sous.busy
            || sous.active.is_some()
            || sous.paused.is_some()
            || !hold::delivering(&self.home, &self.state)
        {
            return Ok(());
        }
        let Some(Item::Report(index)) = self.next_for_codex_lead(sous) else {
            return Ok(());
        };
        let session = sous.session.clone().unwrap_or(sous.execution.clone());
        let text = self.report_text(index);
        let id = self.state.reports[index].id.clone();
        self.state.reports[index].sent_to = Some(HANDING.into());
        self.save()?;
        match self.codex.tell(&self.home, sous, &text) {
            Ok(turn) => {
                self.lead.mail.took(&id);
                self.state.reports[index].sent_to = Some(session);
                let a = self.state.agents.get_mut("sous").unwrap();
                (a.busy, a.prompt) = (true, Some(turn.clone()));
                a.last_observed_turn = Some(turn);
            }
            Err(error) if codex::refused(&error) => {
                if self.lead.mail.turned_down(&id, &error) {
                    self.state.reports[index].sent_to =
                        Some(format!("refused by Codex: {error:#}"));
                    self.point_to_report(index, "Codex refused to hand you");
                } else {
                    self.state.reports[index].sent_to = None;
                }
            }
            Err(error) => {
                self.lead.mail.failed(&error);
                self.state.reports[index].sent_to = Some(session);
                self.point_to_report(index, "Kitchen can't tell whether you got");
            }
        }
        self.save()
    }
    /// The last supervisor ended while it handed over a report.
    pub(super) fn settle_lost_report(&mut self) {
        let handing = |r: &crate::state::Report| r.sent_to.as_deref() == Some(HANDING);
        let Some(index) = self.state.reports.iter().position(handing) else {
            return;
        };
        let sous = self.state.agents.get("sous");
        self.state.reports[index].sent_to = sous.and_then(|a| a.session.clone());
        self.point_to_report(index, "Kitchen can't tell whether you got");
    }
    fn point_to_report(&mut self, index: usize, what: &str) {
        let id = crate::state::shown_ids(&self.state.reports)[index];
        let text = format!(
            "{what} report {id}, about cook {}. If you haven't seen it, read it with kitchen reports.",
            self.state.reports[index].cook
        );
        self.tell_lead(text);
    }
}
