use crate::session::Handle;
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
    /// The turn running when the sous released the cook; its reply becomes an untracked report.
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
    /// The kitchen.json account a Claude cook was hired under, kept for every relaunch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// `kitchen move` changed `account`; the session relaunches on it once its turn has ended.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moving: bool,
    /// `kitchen move` changed `account` and its transcript is not yet in that account's config
    /// folder; the next resume copies it there, whether or not the queued relaunch succeeded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub carry: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cutover: Option<LeadCutover>,
}

/// An account change stays separate from the effective account until the new lead checks in.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LeadCutover {
    pub account: Option<String>,
    pub phase: CutoverPhase,
    pub interrupted: bool,
    /// This execution belongs to a rejected replacement, even while an explicit retry stops it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failed_replacement: bool,
}

impl LeadCutover {
    pub fn checking_replacement(&self) -> bool {
        matches!(
            self.phase,
            CutoverPhase::AwaitingSession | CutoverPhase::AwaitingMailbox
        )
    }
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
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Blocked {
    pub id: String,
    pub reason: String,
    pub since: u64,
    /// Always true: a block is reported when it starts. Version 2 readers require the field.
    pub reported: bool,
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
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub id: String,
    pub cook: String,
    #[serde(default)]
    pub execution: Option<String>,
    pub ticket: Option<String>,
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
#[derive(Default, Debug, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub suspended: bool,
    /// Where the kitchen runs its agents, saved by its first open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<crate::settings::Host>,
    pub agents: BTreeMap<String, Agent>,
    pub tickets: Vec<Ticket>,
    pub reports: Vec<Report>,
    #[serde(default)]
    pub schedules: Vec<crate::schedule::Schedule>,
}
impl State {
    /// A new ticket's id, unlike any ticket's before it: lookups by id take the first match.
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
    pub fn block(&mut self, name: &str, id: String, reason: String) {
        let text = format!("{reason}\nLook at its screen with kitchen peek {name}.");
        self.block_with(name, id, reason, text);
    }
    /// Blocks an agent for `reason`, reporting `text`.
    pub fn block_with(&mut self, name: &str, id: String, reason: String, text: String) {
        if name == "sous" && id != "startup" {
            return;
        }
        let a = self.agents.get_mut(name).unwrap();
        if a.blocked.is_some() {
            return;
        }
        a.blocked = Some(Blocked {
            id,
            reason,
            since: crate::pause::now(),
            reported: true,
        });
        if name == "sous" {
            return;
        }
        self.untracked(
            name,
            format!("attention:{}", uuid::Uuid::new_v4()),
            text,
            "blocked",
        );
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
        let released = prompt.is_some() && a.released.as_deref() == prompt;
        if released {
            a.released = None;
        }
        let tracked =
            !released && a.ticket_prompt.is_some() && a.ticket_prompt.as_deref() == prompt;
        if !tracked && !released && a.prompt.as_deref() != prompt {
            return false;
        }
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
        } else if name != "sous" && !matches!(a.handle, Handle::Starting) {
            self.untracked(name, report_key, text, outcome);
        }
        if let Some(report) = self.reports.get_mut(count) {
            report.acknowledged = silent;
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
            prompt: Some(prompt),
            context: self.agents.get(cook).and_then(|a| a.context.clone()),
            text,
            outcome: outcome.into(),
            acknowledged: false,
            sent_to: None,
            received_at: Some(crate::pause::now()),
        });
    }
    pub fn report(&mut self, ticket: &str, text: String, outcome: &str) {
        if self
            .reports
            .iter()
            .any(|r| r.ticket.as_deref() == Some(ticket))
        {
            return;
        }
        if let Some(t) = self.tickets.iter_mut().find(|t| t.id == ticket) {
            t.status = outcome.into();
            self.reports.push(Report {
                id: uuid::Uuid::new_v4().simple().to_string(),
                cook: t.cook.clone(),
                execution: self.agents.get(&t.cook).map(|a| a.execution.clone()),
                ticket: Some(t.id.clone()),
                prompt: None,
                context: self.agents.get(&t.cook).and_then(|a| a.context.clone()),
                text,
                outcome: outcome.into(),
                acknowledged: false,
                sent_to: None,
                received_at: Some(crate::pause::now()),
            });
        }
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
