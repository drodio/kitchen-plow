use crate::attempt::EndedBy;
use crate::state::{Agent, Ticket};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Launch {
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Variables the agent must not inherit from the supervisor, on top of [`SESSION_VARS`]: names,
    /// or name prefixes ending in `*`. They are cleared before `env` is exported, so `env` still
    /// sets any of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unset: Vec<String>,
    pub cwd: PathBuf,
}
impl Launch {
    pub fn shell(&self) -> String {
        let mut script = format!("unset {}; ", SESSION_VARS.join(" "));
        // Only names and prefixes reach the script; anything else could be shell syntax.
        let patterns: Vec<&str> = self
            .unset
            .iter()
            .map(String::as_str)
            .filter(|p| {
                let name = p.strip_suffix('*').unwrap_or(p);
                name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
            .collect();
        if !patterns.is_empty() {
            script.push_str(&format!(
                "for __kitchen_v in $(compgen -e); do case $__kitchen_v in {}) unset \"$__kitchen_v\";; esac; done; unset __kitchen_v; ",
                patterns.join("|")
            ));
        }
        for (key, value) in &self.env {
            script.push_str(&format!(
                "export {}; ",
                crate::platform::quote(&format!("{key}={value}"))
            ));
        }
        if let Some(home) = self.env.get("KITCHEN_INSTANCE") {
            script.push_str(&format!(
                "export PATH={}:\"$PATH\"; ",
                crate::platform::quote(&Path::new(home).join("bin").to_string_lossy())
            ));
        }
        // tmux starts a pane in $HOME when its folder is missing; the agent must not run there.
        script.push_str(&format!(
            "builtin cd -- {} || exit 1; exec ",
            crate::platform::quote(&self.cwd.to_string_lossy())
        ));
        script.push_str(&crate::platform::quote(&self.program));
        for arg in &self.args {
            script.push(' ');
            script.push_str(&crate::platform::quote(arg));
        }
        script
    }
    pub fn command(&self) -> Command {
        let mut command = Command::new("bash");
        command.args(["-lc", &self.shell()]).current_dir(&self.cwd);
        command
    }
}

/// Whether `key`, one `kitchen press` accepts, is a named key rather than a letter or digit.
pub fn named_key(key: &str) -> Result<bool> {
    if ["Enter", "Escape", "Up", "Down", "Left", "Right", "Tab"].contains(&key) {
        Ok(true)
    } else if key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric() {
        Ok(false)
    } else {
        bail!(
            "unsupported key; choose a single letter/digit, Enter, Escape, Up, Down, Left, Right or Tab"
        )
    }
}

/// The handles of the agents a host found running.
pub type Living = std::collections::HashSet<String>;

pub trait Host {
    fn process(&self, _handle: &str) -> Option<crate::platform::Process> {
        None
    }
    fn start(&mut self, launch: &Launch) -> Result<String>;
    fn alive(&mut self, handle: &str) -> bool;
    /// Every running agent, from one look at the host, or None if the host can't tell that way.
    /// It ages at once: ask `alive` about an agent before typing into it or stopping it.
    fn living(&mut self) -> Option<Living> {
        None
    }
    fn owns_hook(&self, _handle: &str, _parent: u32) -> bool {
        false
    }
    fn stop(&mut self, handle: &str) -> Result<()>;
    fn view(&self, handle: &str) -> String;
    fn attach(&self, _handle: &str) -> Result<Vec<String>> {
        bail!("UNSUPPORTED: host cannot attach")
    }
    /// The command that shows every hosted agent at once.
    fn attach_kitchen(&self) -> Result<Vec<String>> {
        bail!("UNSUPPORTED: host cannot attach")
    }
    fn screen(&self, _handle: &str, _full: bool) -> Result<String> {
        bail!("UNSUPPORTED: host has no screen")
    }
    fn press(&self, _handle: &str, _key: &str) -> Result<()> {
        bail!("UNSUPPORTED: host has no keyboard")
    }
    fn type_text(&self, _handle: &str, _text: &str) -> Result<()> {
        bail!("UNSUPPORTED: host has no keyboard")
    }
    fn close(&mut self) -> Result<()>;
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Handle {
    Starting,
    Hosted(String),
    Terminal(crate::platform::Process),
}
impl Handle {
    pub fn process(&self, host: &dyn Host) -> Option<crate::platform::Process> {
        match self {
            Self::Hosted(h) => host.process(h),
            Self::Terminal(p) => Some(p.clone()),
            Self::Starting => None,
        }
    }
    pub fn owns_hook(&self, host: &dyn Host, parent: u32) -> bool {
        match self {
            Self::Starting => false,
            Self::Hosted(h) => host.owns_hook(h, parent),
            Self::Terminal(p) => {
                p.alive()
                    && crate::platform::sous_process(parent, p.pid)
                        .is_some_and(|owner| crate::platform::owned_hook(parent, owner))
            }
        }
    }
    pub fn alive(&self, host: &mut dyn Host) -> bool {
        match self {
            Self::Starting => false,
            Self::Hosted(h) => host.alive(h),
            Self::Terminal(p) => p.alive(),
        }
    }
    /// `alive`, answered from `living` where the host gave one.
    pub fn alive_in(&self, living: Option<&Living>, host: &mut dyn Host) -> bool {
        match (self, living) {
            (Self::Hosted(h), Some(living)) => living.contains(h),
            _ => self.alive(host),
        }
    }
    pub fn stop(&self, host: &mut dyn Host) -> Result<()> {
        match self {
            Self::Starting => Ok(()),
            Self::Hosted(h) => host.stop(h),
            Self::Terminal(p) => {
                p.stop();
                Ok(())
            }
        }
    }
    pub fn view(&self, host: &dyn Host) -> String {
        match self {
            Self::Starting => "waiting for role bootstrap before attaching the UI".into(),
            Self::Hosted(h) => host.view(h),
            Self::Terminal(p) => format!("user terminal (pid {})", p.pid),
        }
    }
    pub fn screen(&self, host: &dyn Host, full: bool) -> Result<String> {
        match self {
            Self::Hosted(h) => host.screen(h, full),
            _ => bail!("UNSUPPORTED: foreground terminal has no screen capture"),
        }
    }
}

pub fn environment(home: &Path, name: &str, execution: &str) -> Result<BTreeMap<String, String>> {
    let mut vars: BTreeMap<String, String> = env::vars()
        .filter(|(k, _)| k.starts_with("KITCHEN_"))
        .collect();
    vars.insert(
        "KITCHEN_HOME".into(),
        crate::project::kitchen_root(&std::fs::canonicalize(home)?)
            .context("invalid kitchen instance path")?
            .display()
            .to_string(),
    );
    vars.insert("KITCHEN_INSTANCE".into(), home.display().to_string());
    let project = crate::project::read(home)?;
    vars.insert("KITCHEN_NAME".into(), project.name.clone());
    let [notes, wiki] = shared_dirs(home)?;
    vars.insert("KITCHEN_WIKI".into(), wiki.display().to_string());
    vars.insert("KITCHEN_NOTES".into(), notes.display().to_string());
    vars.insert("KITCHEN_EXECUTION".into(), execution.into());
    vars.insert("KITCHEN_AGENT".into(), name.into());
    Ok(vars)
}

/// Whether `kitchen open --resume` has a conversation of `agent`'s to go back to. Codex keeps its
/// own, so there it only looks whether one was begun.
pub fn can_resume(agent: &Agent) -> bool {
    match agent.backend {
        Backend::Codex => agent.session.is_some(),
        _ => crate::claude::can_resume(agent),
    }
}

/// The kitchen's notes and wiki folders. They sit outside every project folder, so agents
/// must be granted them explicitly to read and write handoffs without a permission prompt.
pub fn shared_dirs(home: &Path) -> Result<[PathBuf; 2]> {
    Ok([home.join("notes"), crate::project::wiki(home)?.0])
}

/// Where role `role`'s prompt is written for every backend to read.
pub fn role_prompt_path(home: &Path, role: &str) -> PathBuf {
    home.join("plugin/roles").join(format!("{role}.md"))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    #[default]
    Claude,
    Codex,
    Agy,
    Hermes,
}

impl Backend {
    pub fn model(self, model: Option<&str>) -> Result<Option<String>> {
        let other: &[&str] = match self {
            Self::Claude => &crate::codex::TIERS,
            Self::Codex => &["fable", "sonnet", "opus"],
            Self::Agy => &[],
            Self::Hermes if model.is_some() => {
                bail!("Hermes runs the model chosen in `hermes setup`; hire it without --model")
            }
            Self::Hermes => &[],
        };
        if model.is_some_and(|m| other.contains(&m)) {
            bail!("model shorthand belongs to the other backend; select the matching backend")
        }
        Ok(model.map(String::from))
    }
    pub fn effort(self, effort: Option<&str>) -> Option<String> {
        effort.map(|e| {
            if self == Self::Claude && e == "ultra" {
                "max"
            } else {
                e
            }
            .into()
        })
    }
}

/// The variables naming where this process was started: the terminal Rex gave it, and the agent
/// and session it ran as. Every agent is given its own, so supervisors and Codex's shared daemon drop them.
pub fn inherited_vars() -> Vec<std::ffi::OsString> {
    const AGENT: &[&str] = &[
        "KITCHEN_AGENT",
        "KITCHEN_EXECUTION",
        "KITCHEN_NAME",
        "KITCHEN_WIKI",
        "KITCHEN_NOTES",
    ];
    let in_rex = env::var_os("TERM_PROGRAM").is_some_and(|p| p == "rex");
    let inherited = |name: &std::ffi::OsStr| {
        let name = name.to_string_lossy();
        name.starts_with("REX_")
            || name.starts_with("OSC7577_")
            || (in_rex && name.starts_with("TERM_PROGRAM"))
            || AGENT.contains(&name.as_ref())
            || SESSION_VARS.contains(&name.as_ref())
    };
    env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| inherited(name))
        .collect()
}
pub const SESSION_VARS: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_PARENT_SESSION_ID",
    "CLAUDE_CODE_LAUNCHED_BY_SESSION_IDS",
    "CLAUDE_CODE_SESSION_LOG",
    "CLAUDE_CODE_SESSION_NAME",
    "CLAUDE_CODE_SESSION_KIND",
    "CLAUDE_CODE_SESSION_ORIGIN",
    "CLAUDE_CODE_SESSION_CREATED_AT_MS",
    "CLAUDE_CODE_SESSION_BEGAN_AS_COPY",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
    "CLAUDE_CODE_RESUME_FROM_SESSION",
    "CLAUDE_CODE_REMOTE_SESSION_ID",
    "CLAUDE_CODE_REMOTE_SESSION_UUID",
    "CLAUDE_CODE_REMOTE_SESSION_ORIGIN",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_BRIDGE_SESSION_ID",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "AGENT_NAME",
    "AGENT_KITCHEN",
    "STATUS_DIR",
    "CODEX_SESSION_ID",
    "CODEX_THREAD_ID",
    "CODEX_TOOL_CALL_ID",
];

pub fn wait_for_exit(processes: &[(String, crate::platform::Process)]) -> Vec<String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let running: Vec<_> = processes
            .iter()
            .filter(|(_, process)| process.alive())
            .collect();
        if running.is_empty() || std::time::Instant::now() >= deadline {
            return running
                .into_iter()
                .map(|(name, process)| {
                    format!(
                        "agent {name} (pid {}) is still running after shutdown",
                        process.pid
                    )
                })
                .collect();
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// What the runtime did with a ticket it was handed.
pub enum Taken {
    /// Its turn started.
    Accepted,
    /// Proof that it never took it, and why.
    NotSubmitted(String),
    /// An error, which proves nothing either way.
    Unknown(String),
}

pub enum Lifecycle<'a> {
    Started {
        session: &'a str,
    },
    /// It started in a copy of the conversation it was told to resume.
    Copied {
        session: &'a str,
        transcript: &'a str,
    },
    Prompt {
        prompt: Option<&'a str>,
        tickets: Vec<&'a str>,
        /// The attempt the prompt says it is, for a ticket sent again.
        attempt: Option<u32>,
    },
    Finished {
        silent: bool,
        prompt: &'a str,
        text: String,
    },
    Failed {
        key: &'a str,
        prompt: Option<&'a str>,
        text: String,
    },
    /// Claude waits on a permission prompt. `again` is its reminder of one it already raised.
    Blocked {
        again: bool,
        prompt: &'a str,
        text: String,
    },
    UiRead,
    Approval {
        id: String,
        text: String,
    },
    Ended,
    Ready(bool),
    TurnStarted(String),
    TurnFinished {
        id: String,
        outcome: String,
        text: String,
        silent: bool,
        /// What cut it off, if the backend knows.
        ended_by: Option<EndedBy>,
    },
    RecoveryFailed {
        text: String,
        interrupted: bool,
    },
    Notice {
        key: String,
        text: String,
        outcome: &'static str,
    },
    Context(crate::context::Usage),
    /// Where the backend keeps the conversation it can resume from.
    Transcript(&'a str),
    /// How many of the conversation's finished turns have been reported, saved with those reports.
    Checkpoint(u64),
    /// The agent's delivery mod checked in, so it can take tickets.
    CheckedIn,
    /// The agent's Claude was stopped and takes no tickets until a person types at it, marked
    /// with when; `None` once it takes them again.
    Stopped(Option<String>),
    /// One of Claude's dialogs holds the session (an account choice, the usage-limit menu), marked
    /// with when it opened; `None` once it closes.
    Dialog(Option<String>),
    /// What became of a posted ticket.
    Delivery {
        ticket: String,
        taken: Taken,
    },
    /// A posted ticket's claim has had no outcome for `UNCONFIRMED`.
    Unconfirmed {
        ticket: String,
    },
    /// A cook's ticket, posted at the unix time `posted`, has waited `UNCONFIRMED` without its
    /// delivery mod claiming it.
    Unclaimed {
        ticket: String,
        posted: u64,
    },
    /// The delivery mod took a stalled ticket.
    Claimed {
        ticket: String,
    },
}

pub type Events<'a> = Vec<(String, Lifecycle<'a>)>;

/// One agent backend as core sees it: launch, ticket delivery and backend signals turned into
/// `Lifecycle` facts. Adapters report what happened; the supervisor decides what it means for
/// tickets, readiness and state, and only it writes state.
pub trait Adapter {
    /// Checks a new agent can start and opens its conversation. Returns the UI launch, or `None`
    /// when the conversation lives outside the UI: the supervisor then saves the agent and calls
    /// `bootstrap`, and the UI opens once that first turn finishes.
    fn hire(
        &mut self,
        home: &Path,
        state: &crate::state::State,
        agent: &mut Agent,
    ) -> Result<Option<Launch>>;
    /// Sends the role as the first turn of a conversation `hire` opened without a UI and
    /// returns that turn's prompt id.
    fn bootstrap(&mut self, _home: &Path, _agent: &Agent) -> Result<String> {
        bail!("invariant: only an agent hired without a UI is bootstrapped")
    }
    /// Reattaches a saved conversation. An error means it can't be resumed.
    fn reopen(&mut self, home: &Path, state: &crate::state::State, agent: &Agent) -> Result<()>;
    /// The UI launch for an agent whose conversation already exists.
    fn launch(&mut self, home: &Path, agent: &Agent, resume: bool) -> Result<Launch>;
    /// Whether a turn keeps running in the backend after the agent's UI process exits.
    fn turns_outlive_ui(&self) -> bool;
    /// Whether a ready agent has a channel a ticket can be sent through yet.
    fn accepts_tickets(&self, agent: &Agent) -> bool;
    /// Sends a ticket. Returns the prompt id when the backend assigns one at send time.
    fn deliver(&mut self, home: &Path, agent: &Agent, ticket: &Ticket) -> Result<Option<String>>;
    /// The agent's latest context usage, for backends that report it outside their events.
    fn context(&self, _home: &Path, _agent: &Agent) -> Option<crate::context::Usage> {
        None
    }
    /// Facts the backend reported since the last call.
    fn poll(&mut self, home: &Path, state: &crate::state::State) -> Result<Events<'static>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_unsets_only_names_and_prefixes() {
        let launch = Launch {
            program: "claude".into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            unset: vec![
                "ANTHROPIC_*".into(),
                "X;touch /tmp/owned".into(),
                "$(id)".into(),
            ],
            cwd: PathBuf::from("/"),
        };
        let script = launch.shell();
        assert!(
            script.contains("case $__kitchen_v in ANTHROPIC_*) unset"),
            "{script}"
        );
        assert!(
            !script.contains("owned") && !script.contains("$(id)"),
            "{script}"
        );
    }
}
