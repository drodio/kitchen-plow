//! Whether a kitchen may hand out work. A stop leaves a hold in the kitchen's folder, and a kitchen
//! brought back by a recovery waits for that recovery's release.
//!
//! One order: whoever holds the kitchen's supervisor locks is the only one to write a hold, apply a
//! release or deliver. That is the supervisor, which does one thing at a time, or, with none
//! running, the command that took the locks. So a hold comes either before a delivery, which then
//! doesn't happen, or after it, and then the hold's answer names it.

use crate::state::{State, short};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{fs, path::Path};

/// One stop's hold. Each is lifted by its own id, so ending one stop doesn't end another.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hold {
    pub id: String,
    /// Unix seconds.
    pub at: u64,
    /// The unfinished tickets that had gone out when it was placed, so asking again after a lost
    /// answer still names those that have finished since. None when the state couldn't be read.
    #[serde(default)]
    pub handed_over: Option<Vec<Value>>,
}

/// Its own file, not part of the state: a hold must be savable while a recovery has promised to
/// leave the state as it was, and for state this build can't read.
const FILE: &str = "hold.json";

fn read(home: &Path) -> Result<Vec<Hold>> {
    let path = home.join(FILE);
    match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}
fn write(home: &Path, holds: &[Hold]) -> Result<()> {
    crate::platform::atomic(&home.join(FILE), &serde_json::to_vec_pretty(holds)?)
}

/// Whether work may be handed out now. A hold file that can't be read holds.
pub fn delivering(home: &Path, state: &State) -> bool {
    state.recovery.as_ref().is_none_or(|r| r.released) && !held(home)
}

/// Whether a stop holds the kitchen, whatever a recovery waits for.
pub fn held(home: &Path) -> bool {
    !read(home).is_ok_and(|holds| holds.is_empty())
}

/// What status and `kitchen ls` say about it. `holds` is null when the file can't be read.
pub fn describe(home: &Path, state: &State) -> Value {
    let awaiting = state.recovery.as_ref().filter(|r| !r.released);
    json!({
        "delivering": delivering(home, state),
        "holds": read(home).ok(),
        "awaiting_release": awaiting.map(|r| &r.attempt),
    })
}

/// Saves hold `id` and gives its answer; asking again gives the same one. `state` is None when it
/// can't be read. An error may leave the hold saved, but then its stop isn't confirmed.
pub fn add(home: &Path, id: &str, state: Option<&State>) -> Result<Value> {
    let mut holds = read(home)?;
    let index = match holds.iter().position(|h| h.id == id) {
        Some(index) => index,
        None => {
            holds.push(Hold {
                id: id.into(),
                at: crate::pause::now(),
                handed_over: state.map(handed_over),
            });
            write(home, &holds)?;
            holds.len() - 1
        }
    };
    if let Some(sous) = state.and_then(|s| s.agents.get("sous")) {
        take_back_reports(&crate::claude::mailbox(home, sous))
            .context("the hold is saved, but reports still waiting for the sous may go out")?;
    }
    Ok(json!({"held": id, "handed_over": holds[index].handed_over}))
}

/// Removes hold `id` and no other.
pub fn lift(home: &Path, id: &str) -> Result<Value> {
    let mut holds = read(home)?;
    let before = holds.len();
    holds.retain(|h| h.id != id);
    let lifted = holds.len() < before;
    if lifted {
        write(home, &holds)?;
    }
    Ok(json!({"lifted": lifted, "holds": holds}))
}

/// Takes back the reports the sous hasn't taken from its mailbox, where its mod would otherwise
/// start a turn with each of them during the hold. Unread ones are posted again once nothing holds.
fn take_back_reports(mailbox: &Path) -> Result<()> {
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let entries = match fs::read_dir(mailbox) {
        Err(e) if gone(&e) => return Ok(()),
        entries => entries.with_context(|| format!("reading {}", mailbox.display()))?,
    };
    for entry in entries {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with("report-") && name.ends_with(".json") {
            match fs::remove_file(&path) {
                Err(e) if !gone(&e) => {
                    return Err(e).with_context(|| format!("removing {}", path.display()));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// The unfinished tickets that have already gone out. One still posted counts, even when it is
/// queued again, because its agent can take it at any moment, and so does the one the sous is on.
fn handed_over(state: &State) -> Vec<Value> {
    let out = state.tickets.iter().filter(|t| {
        let agents = || state.agents.values();
        (t.is_pending() && (t.status != "queued" || agents().any(|a| t.is_posted_to(a))))
            || t.attempts.iter().any(|a| state.with_agent(t, a))
    });
    out.map(named).collect()
}
/// How an answer lists a ticket.
pub fn named(t: &crate::state::Ticket) -> Value {
    json!({"ticket": short(&t.id), "full_id": t.id, "cook": t.cook})
}

/// Lets waiting work go out after the recovery `attempt`. `code` says why it didn't.
pub fn release(home: &Path, state: &mut State, attempt: &str) -> Result<Value> {
    let code = match &mut state.recovery {
        Some(r) if r.attempt == attempt => {
            if read(home)?.is_empty() {
                r.released = true;
                "released"
            } else {
                "stopped"
            }
        }
        _ => "unknown_attempt",
    };
    Ok(json!({"released": code == "released", "code": code}))
}
