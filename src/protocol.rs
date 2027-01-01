//! The control-socket protocol between the CLI and the supervisor, and the version stamps of it and
//! of the persisted `state.json`.
//!
//! Every socket line carries `version`, and the state file carries `version` from its own sequence. A line or file without one is version 0,
//! the format written before the stamp existed, and reads exactly like the current version. Input
//! from a newer version is refused rather than half-understood, because a field this build does not
//! know may change what the request or state means. This module only encodes and decodes; it never
//! acts on a request.

use crate::session::Backend;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::path::PathBuf;

/// The format this build writes and the newest it reads.
/// Version 2 adds each agent's saved `permissions`; a version 1 binary would drop it on save.
/// Version 3 replaces the `unpause` request with `release` and drops `pause_until`.
/// Version 4 delivers to Claude through its mailbox and drops each agent's `socket`; a version 3
/// binary would wait for a socket and never deliver.
/// Version 5 adds a ticket's `notice`; a version 4 supervisor would deliver it with a reply line.
/// Version 6 adds command schedules; a version 5 supervisor would add one as a ticket schedule.
/// Version 7 adds a hire's MCP grants; a version 6 supervisor would hire the cook without them.
/// This build refuses a hire that carries them.
/// Version 8 adds a hire's `account`; a version 7 supervisor would hire the cook without it.
pub const VERSION: u64 = 8;
/// The state format this build writes and the newest it reads. It counts on from `VERSION` 5,
/// which state shared until then, so a new field in state alone needs no new request format.
/// Version 6 adds `schedules`; a version 5 binary would drop them on save.
/// Version 7 adds command schedules; a version 6 binary would load one as a ticket schedule.
/// Version 8 adds each cook's MCP grants; a version 7 binary would drop them on save, as this
/// build does.
/// Version 9 adds each cook's `account`; a version 8 binary would drop it on save and resume the
/// cook under the default login.
/// Version 10 saves pending lead account cutovers, which must survive a supervisor restart.
/// Version 11 permits a Codex account; version 10 would resume it on the default daemon.
/// Version 12 retains roster lifecycle history; a version 11 binary would drop it on save.
/// Version 13 saves the login each agent was hired on; a version 12 binary would drop it on save
/// and start the agent on whichever login its shell had.
/// Version 14 saves each ticket's permanent identity and delivery attempts; a version 13 binary
/// would drop them on save, and with them that a ticket may already have run.
/// Version 15 saves a pending change of the lead's model; a version 14 binary taking over midway
/// would drop it and leave the lead running on a model that its state doesn't name.
/// Version 16 saves the copy of its conversation that an agent went on in; a
/// version 15 binary would drop it and ignore everything the agent does there.
/// Version 17 saves the lead's original transcript for change recovery; a version 16 binary
/// would drop it on save and leave a failed account change without a rollback path.
/// Version 18 permits a Codex sous and saves its move from or to Claude; a version 17 binary would
/// check the sous's Codex login as a Claude one, and hand it no reports.
/// Version 19 saves what cut each attempt off; a version 18 binary would drop it on save, and work a
/// crash cut off could no longer be told from work someone stopped.
/// Version 20 saves the model provider a Codex cook runs on; a version 19 binary would drop it on
/// save and resume the cook's conversation on the user's default provider.
pub const STATE_VERSION: u64 = 20;
/// The newest request and state formats a build reads, which are also the ones it writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Formats {
    pub request: u64,
    pub state: u64,
}
pub const FORMATS: Formats = Formats {
    request: VERSION,
    state: STATE_VERSION,
};
/// One control-socket request. Variant and field names are the wire format; old clients send them
/// without `version`, so fields they never sent need a default.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Request {
    Wake,
    Open {
        #[serde(default)]
        resume: bool,
        #[serde(default)]
        attach: bool,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
        cwd: PathBuf,
        #[serde(default)]
        terminal_pid: Option<u32>,
        /// Answer a plain open once its sous has checked in or failed to. A supervisor that
        /// predates it answers at once, so the CLI still looks for the check-in itself.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        wait: bool,
    },
    Close,
    Suspend,
    /// Hand out no more work until this hold is lifted.
    Hold {
        id: String,
    },
    LiftHold {
        id: String,
    },
    /// Hand out the work that waited for the recovery `attempt`.
    StartDelivery {
        attempt: String,
    },
    /// Brings the saved agents back with their own conversations, or changes nothing. An operation
    /// of its own: an older supervisor refuses it, and would have ignored a field of `Open`.
    ResumeOnly,
    /// Undo an unfinished lead change and resume the saved conversation on its original binding.
    RecoverChange,
    /// Read-only proof from the running supervisor, not just its client binary.
    CheckChangeRecovery,
    /// The same, with the sous on a new conversation. Only for a person who asked for that.
    StartOver,
    Hire {
        #[serde(default)]
        backend: Backend,
        name: String,
        role: String,
        cwd: PathBuf,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
        /// The kitchen.json account the cook runs under; none is the user's own login.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
    /// Hire a Codex cook on a model provider other than the user's default. An operation of its
    /// own: an older supervisor refuses it, and would have ignored a field of `Hire`.
    HireOnProvider {
        provider: String,
        /// The provider's own model ID: Codex's default is one of OpenAI's.
        model: String,
        name: String,
        role: String,
        cwd: PathBuf,
        #[serde(default)]
        effort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
    ClockOut {
        name: String,
    },
    /// A separate op so an older supervisor refuses it instead of ignoring the idle condition.
    ClockOutIdle {
        name: String,
    },
    /// Relaunch a Claude cook under another kitchen.json account (none: the user's own login),
    /// resuming its conversation once its current turn has ended.
    Move {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
    /// Relaunch the lead on another account without waiting for its current turn.
    Cutover {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
    /// Relaunch the lead on another model without waiting for its current turn. It keeps its account.
    LeadModel {
        model: String,
    },
    /// Replace the lead with one on another backend, which starts from a written handoff.
    LeadBackend {
        backend: Backend,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
    },
    /// Open a kitchen that has no sous yet with one on Codex. A separate op, so an older
    /// supervisor refuses it instead of starting Claude.
    OpenCodex {
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
        cwd: PathBuf,
    },
    /// Model/account mutations with recovery guaranteed by the receiving supervisor.
    RecoverableLeadModel {
        model: String,
    },
    RecoverableCutover {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
    /// Save the login signed in now as the one an agent belongs to.
    ConfirmAccount {
        name: String,
    },
    /// Restart an agent held because kitchen never saw its released turn end, resuming its
    /// conversation. A supervisor that predates it refuses it as an unknown op.
    Restart {
        name: String,
    },
    Ticket {
        name: String,
        text: String,
        #[serde(default)]
        origin: Option<PathBuf>,
        #[serde(default)]
        reply_to: Option<String>,
        /// Who sent a cook's ticket: an agent of its kitchen, `<kitchen>/<agent>`, or `outside`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        notice: bool,
    },
    Reports {
        #[serde(default)]
        ack: Option<String>,
    },
    Statusline,
    Release {
        name: String,
    },
    /// Queue a ticket again whose earlier attempt may not have finished. A supervisor that predates
    /// it refuses it as an unknown op.
    Resend {
        ticket: String,
    },
    /// `Resend`, unless an attempt later than number `after` exists. It is an op of its own because a
    /// supervisor that predates it would ignore a new field of `Resend` and send the ticket again.
    ResendAfter {
        ticket: String,
        after: u32,
    },
    /// End a ticket that still waits in the queue, so it never goes out. A supervisor that predates
    /// it refuses it as an unknown op.
    Withdraw {
        ticket: String,
    },
    /// This kitchen's sous is answering `ticket`, from the kitchen whose home is `to`: sent just
    /// before the answer goes, and once more with `taken` when it has arrived.
    Replying {
        ticket: String,
        to: PathBuf,
        #[serde(default)]
        taken: bool,
    },
    Status {
        #[serde(default)]
        full: bool,
    },
    /// Names, states, ids and times only (`status --metadata`). A supervisor that predates it
    /// refuses it as an unknown op, so the CLI never gets a full status in its place.
    StatusMetadata,
    /// A full status whose tickets and reports are only those changed after the cursor `since`,
    /// or only the `tickets` named and their reports. A supervisor that predates it refuses the
    /// op, so the CLI never gets a full status in its place.
    StatusChanges {
        #[serde(default)]
        since: Option<String>,
        #[serde(default)]
        tickets: Vec<String>,
    },
    /// A full status whose tickets are only those the current agents hold, and whose reports are
    /// only each current agent's latest that isn't in `archive.jsonl` (`status --full --latest`).
    /// It has no roster history. A supervisor that predates it
    /// refuses the op, so the CLI never gets a full status in its place.
    StatusLatest,
    Attach {
        #[serde(default)]
        name: Option<String>,
    },
    Peek {
        name: String,
        #[serde(default)]
        full: bool,
    },
    /// Where an agent's conversation is saved; the CLI reads it.
    Transcript {
        name: String,
    },
    Press {
        name: String,
        key: String,
        expect: String,
    },
    /// `Press`, only while the agent is still the session `execution` names and, with `dialog`,
    /// still held by the dialog of that mark. A supervisor that predates it refuses it as an
    /// unknown op; it would ignore new fields on `Press` and send the key.
    PressIn {
        name: String,
        key: String,
        expect: String,
        execution: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dialog: Option<String>,
    },
    Type {
        name: String,
        text: String,
        expect: String,
    },
    ScheduleAdd(ScheduleAdd),
    ScheduleRm {
        name: String,
    },
    ScheduleLs,
    ScheduleResume {
        name: String,
    },
    /// An `op` this build does not know; `decode_request` refuses it, so the supervisor never sees it.
    #[serde(other)]
    Unknown,
}

/// `kitchen schedule add`'s arguments, which the supervisor checks: the CLI sends them as given.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, clap::Args)]
#[command(group(clap::ArgGroup::new("when").required(true).args(["every", "at"])))]
pub struct ScheduleAdd {
    pub name: String,
    /// A fixed interval: a whole number of minutes, hours or days, such as 30m, 2h or 1d. At least 1m.
    #[arg(long)]
    pub every: Option<String>,
    /// A 24-hour time HH:MM in this machine's time zone.
    #[arg(long)]
    pub at: Option<String>,
    /// With --at: daily (the default), or days such as mon-fri or sat,sun.
    #[arg(long, requires = "at", conflicts_with = "every")]
    pub days: Option<String>,
    /// The agent each run tickets; with --run, each failed run.
    #[arg(long, default_value = "sous")]
    pub to: String,
    /// A command to run with sh -c instead of sending a ticket. A run that succeeds sends
    /// nothing; a failed one tickets --to with the end of its output, so never print secrets.
    /// It runs as an outside caller, so it can wake the sous itself with `kitchen ticket sous`.
    #[arg(long, conflicts_with = "text")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// With --run: the folder it runs in (default: the kitchen's folder).
    #[arg(long, requires = "run")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// With --run: how long a run may take before it is killed, such as 90s or 2m (default 10m).
    #[arg(long, requires = "run")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
    /// The ticket text; each run's ticket starts with the line `Scheduled run: NAME`.
    #[arg(required_unless_present = "run")]
    pub text: Option<String>,
}

/// Puts `version` first, ahead of the body's own fields.
#[derive(Serialize)]
struct Versioned<'a, T> {
    version: u64,
    /// The build that wrote it, so a reader too old for it can name it. Saved state names its
    /// supervisor's build instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    build: Option<&'a str>,
    #[serde(flatten)]
    body: &'a T,
}

/// Serializes `body`, which must be a JSON object, with the current version stamp.
pub fn stamp<T: Serialize>(body: &T) -> Result<Value> {
    Ok(serde_json::to_value(Versioned {
        version: VERSION,
        build: Some(crate::update::version()),
        body,
    })?)
}
/// Serializes kitchen state with the current state version stamp.
pub fn stamp_state(state: &crate::state::State) -> Result<Value> {
    Ok(serde_json::to_value(Versioned {
        version: STATE_VERSION,
        build: None,
        body: state,
    })?)
}

/// Reads a stamped object as `T`, refusing a version newer than this build. `what` names the input
/// in the error.
pub fn read<T: DeserializeOwned>(value: Value, what: &str) -> Result<T> {
    read_up_to(value, what, VERSION)
}
/// Reads saved kitchen state, refusing a state version newer than this build.
pub fn read_state(value: Value, what: &str) -> Result<crate::state::State> {
    read_up_to(value, what, STATE_VERSION)
}
fn read_up_to<T: DeserializeOwned>(value: Value, what: &str, newest: u64) -> Result<T> {
    let version = version_of(&value, what)?;
    if version > newest {
        let build = [&value["build"], &value["supervisor"]["build"]]
            .into_iter()
            .find_map(Value::as_str);
        let (writer, needed) = match build {
            Some(build) => (
                format!("kitchen {build}"),
                format!("kitchen {build} or newer"),
            ),
            None => (
                "a newer kitchen that didn't record its build".into(),
                "the kitchen that wrote it, or a newer one".into(),
            ),
        };
        bail!(
            "UNSUPPORTED: {what} uses kitchen format version {version}, written by {writer}, but this is kitchen {}, which reads up to version {newest}. Use {needed}. kitchen update helps only if the newest release is at least that new.",
            crate::update::version()
        );
    }
    serde_json::from_value(value).with_context(|| format!("invalid {what}"))
}

/// The version `value` is stamped with; 0 without a stamp.
pub fn version_of(value: &Value, what: &str) -> Result<u64> {
    match value.get("version") {
        None => Ok(0),
        Some(version) => version
            .as_u64()
            .with_context(|| format!("{what} has an invalid version")),
    }
}

/// Decodes a request in the supervisor of the kitchen with id `kitchen`. A newer request means the
/// CLI was updated while this supervisor kept running the old build, so the refusal says how to
/// restart it; its agents keep running and the restarted supervisor picks them up. The restart
/// command names the kitchen by ID because the caller may have selected it from another folder,
/// and a name could match a different kitchen.
pub fn decode_request(line: &str, kitchen: &str) -> Result<Request> {
    let value: Value = serde_json::from_str(line).context("invalid request")?;
    let version = version_of(&value, "request")?;
    if version > VERSION {
        let pid = std::process::id();
        let own = crate::update::version();
        let sender = match value["build"].as_str() {
            Some(build) => format!("kitchen {build}"),
            None => "a kitchen that didn't say its build".into(),
        };
        bail!(
            "UNSUPPORTED: this kitchen's supervisor (pid {pid}) runs an older build, kitchen {own}, and reads up to format version {VERSION}, but the request from {sender} uses version {version}. Restart it with kill {pid}, then kitchen --kitchen-id {kitchen} open --resume."
        );
    }
    let op = value.get("op").cloned().unwrap_or(Value::Null);
    if op == "hire" && value.get("mcp").is_some() {
        bail!(
            "UNSUPPORTED: hire --mcp is gone. Retry without --mcp. To add servers for Claude cooks, use cooks.claude.mcpServers in .kitchen.json."
        );
    }
    match serde_json::from_value(value).context("invalid request")? {
        Request::Unknown => bail!("UNSUPPORTED: this kitchen doesn't know the request op {op}."),
        request => Ok(request),
    }
}

/// Returns a supervisor response line as JSON, or its error message as an error.
pub fn decode_response(line: &str) -> Result<Value> {
    let mut response: Value = read(
        serde_json::from_str(line).context("invalid supervisor response")?,
        "supervisor response",
    )?;
    if let Some(error) = response.get("error") {
        bail!("{}", error.as_str().unwrap_or("request failed"));
    }
    // Only a version error uses it, and commands print the answer.
    if let Some(response) = response.as_object_mut() {
        response.remove("build");
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    #[test]
    fn recover_change_uses_the_shared_wire_contract() {
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/contracts/recover-change.json")).unwrap();
        assert_eq!(
            decode_request(&fixture["request"].to_string(), KITCHEN).unwrap(),
            Request::RecoverChange
        );
        assert_eq!(
            stamp(&Request::RecoverChange).unwrap()["op"],
            fixture["operation"]
        );
        assert_eq!(
            decode_request(&fixture["probe_request"].to_string(), KITCHEN).unwrap(),
            Request::CheckChangeRecovery
        );
        assert_eq!(
            decode_request(&fixture["model_request"].to_string(), KITCHEN).unwrap(),
            Request::RecoverableLeadModel {
                model: "opus".into()
            }
        );
        assert_eq!(
            decode_request(&fixture["account_request"].to_string(), KITCHEN).unwrap(),
            Request::RecoverableCutover {
                name: "sous".into(),
                account: Some("work".into())
            }
        );
    }

    #[test]
    fn a_hire_with_mcp_grants_from_an_older_cli_is_refused() {
        let line =
            r#"{"version":7,"op":"hire","name":"eng","role":"qa","cwd":"/w","mcp":["finance"]}"#;
        let error = decode_request(line, KITCHEN).unwrap_err();
        assert!(
            format!("{error:#}").contains("UNSUPPORTED: hire --mcp is gone"),
            "{error:#}"
        );
    }

    #[test]
    fn a_malformed_version_stamp_is_refused_without_quoting_it() {
        for line in [
            r#"{"version":"SECRET","metadata":1,"kitchen_id":"k","sous":null,"agents":[],"tickets":[],"reports":[]}"#,
            r#"{"version":{"SECRET":1},"metadata":1,"kitchen_id":"k","sous":null,"agents":[],"tickets":[],"reports":[]}"#,
            r#"{"version":-1,"metadata":1,"kitchen_id":"k","sous":null,"agents":[],"tickets":[],"reports":[]}"#,
        ] {
            let err = format!("{:#}", decode_response(line).unwrap_err());
            assert!(err.contains("invalid version"), "{err}");
            assert!(!err.contains("SECRET") && !err.contains("-1"), "{err}");
        }
    }

    use super::*;
    use serde_json::json;

    const KITCHEN: &str = "0d6e63e0fe482ea7";

    const V0: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/v0");

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!("{V0}/{name}")).unwrap()
    }

    #[test]
    fn unversioned_requests_decode_and_reencode_with_only_a_version_added() {
        for line in fixture("requests.jsonl").lines() {
            let request = decode_request(line, KITCHEN).unwrap();
            let mut encoded = stamp(&request).unwrap();
            assert_eq!(encoded["version"], json!(VERSION));
            encoded.as_object_mut().unwrap().remove("version");
            // The build says who sent it, should the version be refused.
            assert_eq!(encoded["build"], "0.1.0 (local)");
            encoded.as_object_mut().unwrap().remove("build");
            assert_eq!(encoded, serde_json::from_str::<Value>(line).unwrap());
        }
    }

    #[test]
    fn requests_round_trip_with_wire_names_and_defaults() {
        assert_eq!(
            stamp(&Request::ClockOut { name: "eng".into() }).unwrap(),
            json!({"version":VERSION,"build":"0.1.0 (local)","op":"clock-out","name":"eng"})
        );
        let idle = Request::ClockOutIdle { name: "eng".into() };
        let encoded = stamp(&idle).unwrap();
        assert_eq!(
            encoded,
            json!({"version":VERSION,"build":"0.1.0 (local)","op":"clock-out-idle","name":"eng"})
        );
        assert_eq!(decode_request(&encoded.to_string(), KITCHEN).unwrap(), idle);
        // Fields an older client never sent fall back to their defaults.
        assert_eq!(
            decode_request(
                r#"{"op":"hire","name":"eng","role":"qa","cwd":"/w"}"#,
                KITCHEN
            )
            .unwrap(),
            Request::Hire {
                backend: Backend::Claude,
                name: "eng".into(),
                role: "qa".into(),
                cwd: "/w".into(),
                model: None,
                effort: None,
                account: None,
            }
        );
        for request in [
            Request::Wake,
            Request::Hold { id: "stop".into() },
            Request::LiftHold { id: "stop".into() },
            Request::StartDelivery {
                attempt: "a1".into(),
            },
            Request::ResumeOnly,
            Request::RecoverChange,
            Request::CheckChangeRecovery,
            Request::RecoverableLeadModel {
                model: "opus".into(),
            },
            Request::RecoverableCutover {
                name: "sous".into(),
                account: Some("work".into()),
            },
            Request::StartOver,
            Request::Withdraw {
                ticket: "t1".into(),
            },
            Request::ResendAfter {
                ticket: "t1".into(),
                after: 1,
            },
            Request::Restart { name: "eng".into() },
            Request::Open {
                resume: true,
                attach: false,
                model: Some("opus".into()),
                effort: None,
                cwd: "/w".into(),
                terminal_pid: Some(42),
                wait: false,
            },
            Request::Status { full: true },
            Request::StatusMetadata,
            Request::StatusChanges {
                since: Some("e.1".into()),
                tickets: vec!["t1".into()],
            },
            Request::StatusLatest,
            Request::Attach { name: None },
            Request::Press {
                name: "eng".into(),
                key: "Enter".into(),
                expect: "Trust".into(),
            },
            Request::PressIn {
                name: "eng".into(),
                key: "Enter".into(),
                expect: "Trust".into(),
                execution: "e1".into(),
                dialog: Some("1000".into()),
            },
        ] {
            let line = stamp(&request).unwrap().to_string();
            assert_eq!(decode_request(&line, KITCHEN).unwrap(), request);
        }
    }

    #[test]
    fn a_version_refusal_names_both_builds() {
        let refused = |result: Result<()>| format!("{:#}", result.unwrap_err());
        let request = json!({"version":VERSION + 1,"build":"9.1.0 (77)","op":"wake"});
        let response = json!({"version":VERSION + 1,"build":"9.1.0 (77)","ok":true});
        let state = json!({"version":STATE_VERSION + 1,"supervisor":{"build":"9.1.0 (77)"}});
        for error in [
            refused(decode_request(&request.to_string(), KITCHEN).map(drop)),
            refused(decode_response(&response.to_string()).map(drop)),
            refused(read_state(state, "state file").map(drop)),
        ] {
            assert!(error.contains("kitchen 9.1.0 (77)"), "{error}");
            assert!(error.contains("kitchen 0.1.0 (local)"), "{error}");
        }
        // A build that recorded nothing is said to be unknown, and no update is promised.
        let error =
            refused(read_state(json!({"version":STATE_VERSION + 1}), "state file").map(drop));
        assert!(error.contains("didn't record its build"), "{error}");
        assert!(!error.contains("run kitchen update"), "{error}");
    }

    #[test]
    fn newer_versions_are_refused_by_name() {
        let next = VERSION + 1;
        let error =
            decode_request(&json!({"version":next,"op":"wake"}).to_string(), KITCHEN).unwrap_err();
        let pid = std::process::id();
        assert_eq!(
            format!("{error:#}"),
            format!(
                "UNSUPPORTED: this kitchen's supervisor (pid {pid}) runs an older build, kitchen 0.1.0 (local), and reads up to format version {VERSION}, but the request from a kitchen that didn't say its build uses version {next}. Restart it with kill {pid}, then kitchen --kitchen-id {KITCHEN} open --resume."
            )
        );
        let error = decode_response(&json!({"version":next,"ok":true}).to_string()).unwrap_err();
        assert!(format!("{error:#}").contains(&format!(
            "supervisor response uses kitchen format version {next}"
        )));
        let newer = STATE_VERSION + 1;
        let error = read_state(json!({"version":newer}), "state file").unwrap_err();
        assert!(
            format!("{error:#}")
                .contains(&format!("state file uses kitchen format version {newer}"))
        );
        assert!(decode_request(r#"{"version":"1","op":"wake"}"#, KITCHEN).is_err());
    }

    #[test]
    fn every_fixture_loads() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
        let mut loaded = 0;
        for dir in std::fs::read_dir(root).unwrap() {
            let dir = dir.unwrap().path();
            for file in std::fs::read_dir(&dir).unwrap() {
                let path = file.unwrap().path();
                let text = std::fs::read_to_string(&path).unwrap();
                let name = path.file_name().unwrap().to_str().unwrap();
                match name {
                    "state.json" => {
                        read_state(serde_json::from_str(&text).unwrap(), name).map(drop)
                    }
                    "requests.jsonl" => text
                        .lines()
                        .try_for_each(|l| decode_request(l, KITCHEN).map(drop)),
                    // A response carrying an error is still a readable response.
                    "responses.jsonl" => text.lines().try_for_each(|l| {
                        read::<Value>(serde_json::from_str(l).unwrap(), name).map(drop)
                    }),
                    _ => panic!("no loader for fixture {}", path.display()),
                }
                .unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
                loaded += 1;
            }
        }
        assert!(loaded >= 4, "loaded {loaded} fixtures");
    }

    #[test]
    fn unknown_ops_are_refused_by_name_not_as_a_serde_error() {
        for line in [
            json!({"version":VERSION,"op":"frobnicate","name":"eng"}),
            json!({"op":"frobnicate"}),
        ] {
            let error = decode_request(&line.to_string(), KITCHEN).unwrap_err();
            assert_eq!(
                format!("{error:#}"),
                "UNSUPPORTED: this kitchen doesn't know the request op \"frobnicate\"."
            );
        }
        // A newer request with an op this build lacks gets the restart hint, not this refusal.
        let error = decode_request(
            &json!({"version":VERSION + 1,"op":"frobnicate"}).to_string(),
            KITCHEN,
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("Restart it with kill"),
            "{error:#}"
        );
    }

    #[test]
    fn unversioned_responses_stay_readable() {
        let lines: Vec<_> = fixture("responses.jsonl")
            .lines()
            .map(decode_response)
            .collect();
        let [brief, full, ticket, unknown] = lines.as_slice() else {
            panic!("expected four fixture responses");
        };
        assert_eq!(brief.as_ref().unwrap()["agents"][1]["state"], "busy");
        assert_eq!(full.as_ref().unwrap()["agents"][1]["agent"]["busy"], true);
        assert_eq!(ticket.as_ref().unwrap()["status"], "queued");
        assert!(
            unknown
                .as_ref()
                .unwrap_err()
                .to_string()
                .starts_with("unknown cook nobody")
        );
    }

    #[test]
    fn state_from_before_schedules_loads_and_round_trips_with_none() {
        for version in [None, Some(5)] {
            let mut input: Value = serde_json::from_str(&fixture("state.json")).unwrap();
            if let Some(version) = version {
                input["version"] = json!(version);
            }
            let state = read_state(input, "state file").unwrap();
            assert!(state.schedules.is_empty());
            assert_eq!(state.agents["worker"].active.as_deref(), Some("7c8a599a"));
            assert_eq!((state.tickets.len(), state.reports.len()), (4, 1));
            let saved = stamp_state(&state).unwrap();
            assert_eq!(saved["version"], json!(STATE_VERSION));
            assert_eq!(saved["schedules"], json!([]));
            let reloaded = read_state(saved.clone(), "state file").unwrap();
            assert_eq!(stamp_state(&reloaded).unwrap(), saved);
        }
    }

    #[test]
    fn state_with_a_recovery_transcript_refuses_a_version_16_reader() {
        let mut input: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/v10/state.json"
        )))
        .unwrap();
        input["version"] = json!(16);
        let mut state = read_state(input, "state file").unwrap();
        let cutover = state
            .agents
            .get_mut("sous")
            .unwrap()
            .cutover
            .as_mut()
            .unwrap();
        assert!(cutover.original_transcript.is_none());
        cutover.original_transcript = Some("/fixture/original.jsonl".into());
        let saved = stamp_state(&state).unwrap();
        assert_eq!(
            saved["agents"]["sous"]["cutover"]["original_transcript"],
            "/fixture/original.jsonl"
        );
        let error = read_up_to::<crate::state::State>(saved, "state file", 16)
            .map(drop)
            .unwrap_err();
        assert!(format!("{error:#}").starts_with("UNSUPPORTED:"));
        assert!(format!("{error:#}").contains("reads up to version 16"));
    }

    #[test]
    fn version_9_claude_accounts_remain_readable() {
        let mut input: Value = serde_json::from_str(&fixture("state.json")).unwrap();
        input["version"] = json!(9);
        input["agents"]["worker"]["account"] = json!("claude-work");
        let state = read_state(input, "state file").unwrap();
        assert_eq!(
            state.agents["worker"].account.as_deref(),
            Some("claude-work")
        );
        let saved = stamp_state(&state).unwrap();
        assert_eq!(saved["version"], json!(STATE_VERSION));
        assert_eq!(saved["agents"]["worker"]["account"], "claude-work");
    }

    #[test]
    fn version_10_account_moves_and_cutovers_remain_readable() {
        let input = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/v10/state.json"
        ));
        let state = read_state(serde_json::from_str(input).unwrap(), "state file").unwrap();
        let saved = stamp_state(&state).unwrap();
        assert_eq!(saved["version"], json!(STATE_VERSION));
        let worker = &saved["agents"]["worker"];
        assert_eq!(worker["account"], "claude-work");
        assert_eq!(
            (&worker["moving"], &worker["carry"]),
            (&json!(true), &json!(true))
        );
        assert_eq!(
            saved["agents"]["sous"]["cutover"],
            json!({"account":"claude-work","phase":"requested","interrupted":false})
        );
        assert_eq!(saved["tickets"][0]["finished_at"], 1700000000);
        assert!(saved["agents"]["reviewer"].get("account").is_none());
    }

    #[test]
    fn a_build_from_before_model_changes_refuses_the_state() {
        let input = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/v10/state.json"
        ));
        let mut input: Value = serde_json::from_str(input).unwrap();
        input["agents"]["sous"]["cutover"] = json!({"account":null,"model":"opus",
            "changes_model":true,"phase":"awaiting_mailbox","interrupted":false});
        let state = read_state(input, "state file").unwrap();
        let saved = stamp_state(&state).unwrap();
        assert_eq!(saved["agents"]["sous"]["cutover"]["model"], "opus");
        assert!(read_up_to::<crate::state::State>(saved, "state file", 14).is_err());
    }

    #[test]
    fn a_build_from_before_codex_leads_refuses_the_state() {
        let mut input: Value = serde_json::from_str(&fixture("state.json")).unwrap();
        input["lead_before"] = json!({"backend":"claude","account":"work","model":"opus",
            "effort":null});
        let saved = stamp_state(&read_state(input, "state file").unwrap()).unwrap();
        assert_eq!(saved["lead_before"]["account"], "work");
        assert!(read_up_to::<crate::state::State>(saved, "state file", 17).is_err());
    }

    #[test]
    fn a_build_from_before_causes_refuses_the_state() {
        let mut input: Value = serde_json::from_str(&fixture("state.json")).unwrap();
        input["tickets"][0]["attempts"] =
            json!([{"number":1,"outcome":"interrupted","ended_by":"restart"}]);
        let saved = stamp_state(&read_state(input, "state file").unwrap()).unwrap();
        assert_eq!(saved["tickets"][0]["attempts"][0]["ended_by"], "restart");
        assert!(read_up_to::<crate::state::State>(saved, "state file", 18).is_err());
    }

    #[test]
    fn a_build_from_before_providers_refuses_the_state() {
        let mut input: Value = serde_json::from_str(&fixture("state.json")).unwrap();
        input["agents"]["worker"]["provider"] = json!("openrouter");
        let saved = stamp_state(&read_state(input, "state file").unwrap()).unwrap();
        assert_eq!(saved["agents"]["worker"]["provider"], "openrouter");
        assert!(read_up_to::<crate::state::State>(saved, "state file", 19).is_err());
    }

    #[test]
    fn a_build_from_before_copies_refuses_the_state() {
        let input = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/v12/state.json"
        ));
        let mut input: Value = serde_json::from_str(input).unwrap();
        let copy = json!({"session":"copy-1","transcript":"/tmp/copy-1.jsonl"});
        let agents = input["agents"].as_object_mut().unwrap();
        let name = agents.keys().next().unwrap().clone();
        agents[&name]["copy"] = copy.clone();
        let saved = stamp_state(&read_state(input, "state file").unwrap()).unwrap();
        assert_eq!(saved["agents"][&name]["copy"], copy);
        assert!(read_up_to::<crate::state::State>(saved, "state file", 15).is_err());
    }

    #[test]
    fn ticket_schedules_saved_by_version_6_load_and_command_schedules_need_the_new_versions() {
        let mut input: Value = serde_json::from_str(&fixture("state.json")).unwrap();
        input["version"] = json!(6);
        input["schedules"] = json!([{"name":"standup","when":{"every":3600},"to":"worker",
            "text":"hello","next_run":5,"last_ticket":null,"last_skip":null,"failures":0,
            "counted":null,"paused":null}]);
        let state = read_state(input.clone(), "state file").unwrap();
        assert!(state.schedules[0].command.is_none());
        let saved = stamp_state(&state).unwrap();
        assert_eq!(saved["schedules"], input["schedules"]);
        // A binary from before command schedules reads neither the state nor the request.
        let refused = read_up_to::<crate::state::State>(saved, "state file", 6).unwrap_err();
        assert!(
            format!("{refused:#}").contains(&format!("version {STATE_VERSION}")),
            "{refused:#}"
        );
        let add =
            json!({"op":"schedule-add","name":"agenda","every":"30m","to":"sous","run":"true"});
        let request = stamp(&serde_json::from_value::<Request>(add).unwrap()).unwrap();
        assert!(read_up_to::<Request>(request, "request", 5).is_err());
    }

    #[test]
    fn agents_saved_before_version_2_load_as_auto() {
        let mut state: Value = serde_json::from_str(&fixture("state.json")).unwrap();
        assert!(!state["agents"].as_object().unwrap().is_empty());
        for version in [None, Some(1)] {
            if let Some(version) = version {
                state["version"] = json!(version);
            }
            let loaded = read_state(state.clone(), "state file").unwrap();
            for agent in loaded.agents.values() {
                assert_eq!(agent.permissions, crate::settings::Permissions::Auto);
            }
        }
    }
}
