//! Hermes agents over ACP. Hermes has no terminal UI that can attach to an ACP session, so the
//! supervisor owns one `hermes acp` process per agent and talks to it directly. The agent's pane
//! only shows a transcript kitchen writes from the agent's replies.

use crate::acp::{self, Client, Event, Permission, Stop};
use crate::attempt::EndedBy;
use crate::session::{self, Adapter, Backend, Events, Launch, Lifecycle};
use crate::settings::Permissions;
use crate::state::{Agent, State, Ticket};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

/// How long `initialize` and `session/new|resume` may take before the agent counts as broken.
const SETUP: Duration = Duration::from_secs(30);
/// How soon an agent whose process is gone is first tried again; each failure doubles it.
const RECONNECT: Duration = Duration::from_secs(3);
const RECONNECT_MAX: Duration = Duration::from_secs(60);
/// What the report of a turn that went with its process says.
const LOST_TURN: &str = "Hermes stopped mid-turn; the turn was not resent";
/// How long a stopped agent's cancelled turn may take to end before its process is killed.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// The turn running in a connection: kitchen's id for it and the reply so far.
struct Turn {
    request: u64,
    id: String,
    reply: String,
}

struct Conn {
    /// The execution the connection was opened for; a rehired name gets a new one.
    execution: String,
    client: Client,
    session: String,
    /// The session id lent to `Lifecycle::Started`, leaked once per connection.
    started: &'static str,
    turn: Option<Turn>,
    /// The session was resumed and no turn has ended since, so Hermes may not have it.
    unproven: bool,
    transcript: File,
    /// The agent's pane is up and it was reported started.
    checked_in: bool,
}

pub struct Hermes {
    /// The program and arguments that speak ACP on stdio.
    command: Vec<String>,
    conns: HashMap<String, Conn>,
    /// Agents whose process is gone and when kitchen tries to reach them next.
    lost: HashMap<String, Lost>,
    /// Executions of agents kitchen stopped, which are never reconnected.
    retired: HashSet<String>,
}

struct Lost {
    /// When this outage was first seen, in unix seconds.
    since: u64,
    next: Instant,
    delay: Duration,
    /// The turn the process was running when it went has been reported.
    reported: bool,
    /// The attempt under way.
    opening: Option<Opening>,
}

/// A reconnect on a thread of its own: starting Hermes takes seconds, and one that hangs would
/// hold up every other agent.
struct Opening {
    result: Receiver<Result<Client>>,
    /// Ends Hermes when the attempt is dropped; taken once its client is in use.
    stop: Option<Arc<AtomicBool>>,
}

impl Drop for Opening {
    fn drop(&mut self) {
        if let Some(stop) = &self.stop {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

impl Lost {
    fn new() -> Self {
        Self {
            since: crate::pause::now(),
            next: Instant::now() + RECONNECT,
            delay: RECONNECT,
            reported: false,
            opening: None,
        }
    }
}

impl Default for Hermes {
    fn default() -> Self {
        let command = vec!["hermes".into(), "acp".into()];
        #[cfg(feature = "test-host")]
        let command = std::env::var("KITCHEN_TEST_HERMES")
            .map(|script| vec!["python3".into(), script])
            .unwrap_or(command);
        Self {
            command,
            conns: HashMap::new(),
            lost: HashMap::new(),
            retired: HashSet::new(),
        }
    }
}

/// Where kitchen writes an agent's conversation for its pane; it follows the session.
fn transcript(home: &Path, session: &str) -> PathBuf {
    home.join("hermes").join(format!("{session}.log"))
}

fn permission(agent: &Agent) -> Permission {
    match agent.permissions {
        Permissions::Yolo => Permission::AllowOnce,
        // Nobody sits at an ACP session to approve a request, so it is refused.
        Permissions::Auto => Permission::Reject,
    }
}

fn outcome(stop: Stop) -> &'static str {
    match stop {
        Stop::EndTurn => "completed",
        Stop::Cancelled => "interrupted",
        Stop::Refusal | Stop::Other => "failed",
    }
}

/// Waits for a started `hermes acp` and checks it can run turns.
fn initialize(client: &mut Client) -> Result<acp::Agent> {
    let info = client
        .initialize(SETUP)
        .context("`hermes acp` didn't start; run `hermes acp --check` to see why")?;
    if !info.provider_ready {
        bail!("Hermes has no model provider set up. Run `hermes setup`, then hire again");
    }
    Ok(info)
}

fn resume(mut client: Client, session: &str, cwd: &Path) -> Result<Client> {
    if !initialize(&mut client)?.resume {
        bail!("this Hermes can't resume a session");
    }
    client.resume_session(session, cwd, SETUP)?;
    Ok(client)
}

impl Hermes {
    /// Starts the agent's `hermes acp`.
    fn spawn(&self, home: &Path, agent: &Agent) -> Result<Client> {
        let dir = home.join("agents").join(&agent.execution);
        fs::create_dir_all(&dir)?;
        let stderr = File::create(dir.join("hermes.err"))?;
        let vars = session::environment(home, &agent.name, &agent.execution)?;
        let (program, args) = self.command.split_first().context("no Hermes command")?;
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(&agent.cwd)
            .envs(&vars)
            .stderr(stderr);
        for name in session::SESSION_VARS {
            command.env_remove(name);
        }
        Client::spawn(command, permission(agent)).map_err(|error| {
            let missing = error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                && agent.cwd.is_dir();
            if missing {
                error.context("Hermes isn't installed: no `hermes` on PATH. Install hermes-agent, run `hermes setup`, then hire again")
            } else {
                error
            }
        })
    }

    fn connect(
        &mut self,
        home: &Path,
        agent: &Agent,
        client: Client,
        session: String,
        resumed: bool,
    ) -> Result<()> {
        // The id names the transcript file, so it must stay one plain file name.
        if session.is_empty()
            || session.starts_with('.')
            || !session
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            bail!("Hermes answered with an unusable session id {session:?}");
        }
        let path = transcript(home, &session);
        fs::create_dir_all(path.parent().unwrap())?;
        let transcript = OpenOptions::new().create(true).append(true).open(&path)?;
        // A live connection ends any earlier stop or loss; a crash after it backs off afresh.
        self.lost.remove(&agent.name);
        self.retired.remove(&agent.execution);
        self.conns.insert(
            agent.name.clone(),
            Conn {
                execution: agent.execution.clone(),
                client,
                started: Box::leak(session.clone().into_boxed_str()),
                session,
                turn: None,
                unproven: resumed,
                transcript,
                checked_in: false,
            },
        );
        Ok(())
    }

    /// Starts a turn on the agent's connection and returns kitchen's id for it.
    fn prompt(&mut self, agent: &Agent, heading: &str, text: &str) -> Result<String> {
        let conn = self
            .conns
            .get_mut(&agent.name)
            .context("Hermes isn't connected; try again after it reconnects")?;
        if conn.turn.is_some() {
            bail!("invariant: Hermes runs one turn at a time");
        }
        let request = conn.client.prompt(&conn.session, text)?;
        let id = format!("hermes-{}", crate::state::short_id());
        let _ = writeln!(conn.transcript, "\n── {heading}\n{text}\n──");
        conn.turn = Some(Turn {
            request,
            id: id.clone(),
            reply: String::new(),
        });
        Ok(id)
    }

    /// Asks the agent's running turn to stop; it then finishes as interrupted.
    pub fn interrupt(&mut self, agent: &Agent) -> Vec<String> {
        if agent.backend != Backend::Hermes {
            return Vec::new();
        }
        match self.conns.get_mut(&agent.name) {
            Some(conn) if conn.turn.is_some() => match conn.client.cancel(&conn.session) {
                Ok(()) => Vec::new(),
                Err(error) => vec![format!("{}: session/cancel failed: {error:#}", agent.name)],
            },
            _ => Vec::new(),
        }
    }

    /// Stops the agent: cancels its turn and ends its process.
    pub fn retire(&mut self, agent: &Agent) -> Vec<String> {
        let warnings = self.interrupt(agent);
        if agent.backend == Backend::Hermes {
            self.lost.remove(&agent.name);
            self.retired.insert(agent.execution.clone());
            if let Some(mut conn) = self.conns.remove(&agent.name) {
                // A cancelled turn gets a moment to end, so Hermes can save the session. What
                // it says meanwhile is dropped: the stop already reports the ticket interrupted.
                if let Some(turn) = conn.turn.as_ref().filter(|_| warnings.is_empty()) {
                    let deadline = Instant::now() + STOP_WAIT;
                    'wait: while Instant::now() < deadline {
                        for event in conn.client.poll(deadline - Instant::now()) {
                            match event {
                                Event::Finished { prompt, .. } | Event::Failed { prompt, .. }
                                    if prompt == turn.request =>
                                {
                                    break 'wait;
                                }
                                Event::Closed => break 'wait,
                                _ => {}
                            }
                        }
                    }
                }
                conn.client.kill();
            }
        }
        warnings
    }

    /// The facts one connection's new events mean, and whether it closed.
    fn drain(conn: &mut Conn, name: &str) -> (Events<'static>, bool) {
        let mut events = Vec::new();
        let mut closed = false;
        for event in conn.client.poll(Duration::ZERO) {
            let (request, result) = match event {
                Event::Text { session, text } if session == conn.session => {
                    let _ = conn.transcript.write_all(text.as_bytes());
                    if let Some(turn) = &mut conn.turn {
                        turn.reply.push_str(&text);
                    }
                    continue;
                }
                Event::Text { .. } => continue,
                Event::Finished { prompt, stop } => (prompt, Ok(stop)),
                Event::Failed { prompt, message } => (prompt, Err(message)),
                Event::Closed => {
                    closed = true;
                    continue;
                }
            };
            let Some(turn) = conn.turn.take_if(|t| t.request == request) else {
                continue;
            };
            let _ = writeln!(conn.transcript);
            let reply = turn.reply.trim().to_string();
            // Resuming a session it doesn't know is no error to Hermes, which then refuses the
            // first prompt to it.
            let first = std::mem::take(&mut conn.unproven);
            if first && matches!(result, Ok(Stop::Refusal)) && reply.is_empty() {
                let text = format!(
                    "Hermes no longer has this conversation, so the turn didn't run. Clock out and rehire {name} to continue."
                );
                events.push((
                    name.to_string(),
                    Lifecycle::TurnFinished {
                        id: turn.id,
                        outcome: "failed".into(),
                        text: text.clone(),
                        silent: false,
                        ended_by: None,
                    },
                ));
                events.push((
                    name.to_string(),
                    Lifecycle::RecoveryFailed {
                        text,
                        interrupted: false,
                    },
                ));
                continue;
            }
            let ended_by = match &result {
                Ok(Stop::Cancelled) => Some(EndedBy::Interrupt),
                Err(message) if message == acp::GONE => Some(EndedBy::Restart),
                _ => None,
            };
            let (outcome, text) = match result {
                Ok(Stop::Refusal) => ("failed", format!("Hermes refused the turn. {reply}")),
                Ok(stop) => (outcome(stop), reply.clone()),
                Err(message) if message == acp::GONE => ("interrupted", LOST_TURN.into()),
                Err(message) => ("failed", format!("Hermes turn failed: {message}")),
            };
            let text = if text.is_empty() {
                "the turn ended before Hermes replied".into()
            } else {
                text
            };
            events.push((
                name.to_string(),
                Lifecycle::TurnFinished {
                    id: turn.id,
                    silent: outcome == "completed" && reply == "SILENT",
                    outcome: outcome.into(),
                    text,
                    ended_by,
                },
            ));
        }
        (events, closed)
    }

    /// Reattaches an agent whose process is gone, after a supervisor restart or a crash.
    fn recover(&mut self, home: &Path, agent: &Agent) -> Events<'static> {
        let name = agent.name.clone();
        let mut events = Vec::new();
        let lost = self.lost.entry(name.clone()).or_insert_with(Lost::new);
        // The turn ran in the process that is gone, so it can't finish.
        if let Some(id) = agent.prompt.clone().filter(|_| !lost.reported) {
            events.push((
                name.clone(),
                Lifecycle::TurnFinished {
                    id,
                    outcome: "interrupted".into(),
                    text: LOST_TURN.into(),
                    silent: false,
                    ended_by: Some(EndedBy::Restart),
                },
            ));
        }
        lost.reported = true;
        let opened = match lost.opening.as_mut().map(|o| (o.result.try_recv(), o)) {
            None => self.start_reopening(home, agent),
            Some((Err(TryRecvError::Empty), _)) => return events,
            Some((Err(TryRecvError::Disconnected), _)) => Err(anyhow!("the reconnect failed")),
            Some((Ok(client), opening)) => {
                opening.stop = None;
                client.and_then(|client| {
                    let session = agent.session.clone().context("missing Hermes session id")?;
                    self.connect(home, agent, client, session, true)
                })
            }
        };
        if let Err(error) = opened {
            let lost = self.lost.get_mut(&name).unwrap();
            lost.opening = None;
            lost.delay = (lost.delay * 2).min(RECONNECT_MAX);
            lost.next = Instant::now() + lost.delay;
            events.push((
                name.clone(),
                Lifecycle::Notice {
                    // The retries of one outage are reported once, a later outage again.
                    key: format!("{}:hermes-reconnect:{}", agent.execution, lost.since),
                    text: format!(
                        "Hermes agent {name} can't be reached: {error:#}. Kitchen keeps trying, and {name}'s tickets wait until it is back."
                    ),
                    outcome: "warning",
                },
            ));
        }
        events
    }

    fn start_reopening(&mut self, home: &Path, agent: &Agent) -> Result<()> {
        let session = agent.session.clone().context("missing Hermes session id")?;
        let client = self.spawn(home, agent)?;
        let (stop, cwd) = (client.stopper(), agent.cwd.clone());
        let (tx, result) = mpsc::channel();
        std::thread::spawn(move || {
            // Nobody takes the client once the agent has been stopped; dropping it ends Hermes.
            let _ = tx.send(resume(client, &session, &cwd));
        });
        let lost = self.lost.entry(agent.name.clone());
        lost.or_insert_with(Lost::new).opening = Some(Opening {
            result,
            stop: Some(stop),
        });
        Ok(())
    }
}

impl Adapter for Hermes {
    fn hire(&mut self, home: &Path, _: &State, agent: &mut Agent) -> Result<Option<Launch>> {
        if agent.name == "sous" {
            bail!("the sous must use Claude");
        }
        let mut client = self.spawn(home, agent)?;
        initialize(&mut client)?;
        let session = client.new_session(&agent.cwd, SETUP)?;
        agent.session = Some(session.clone());
        self.connect(home, agent, client, session, false)?;
        Ok(None)
    }
    fn bootstrap(&mut self, home: &Path, agent: &Agent) -> Result<String> {
        let role = fs::read_to_string(session::role_prompt_path(home, &agent.role))?;
        let role = format!(
            "{role}\nAcknowledge these standing instructions briefly, then wait for your first ticket. Do no work yet."
        );
        let started = self.prompt(agent, "role", &role);
        if started.is_err() {
            self.retire(agent);
        }
        started
    }
    fn reopen(&mut self, home: &Path, _: &State, agent: &Agent) -> Result<()> {
        match self.conns.get(&agent.name) {
            Some(conn) if Some(&conn.session) == agent.session.as_ref() => Ok(()),
            _ => {
                let session = agent.session.clone().context("missing Hermes session id")?;
                let client = resume(self.spawn(home, agent)?, &session, &agent.cwd)?;
                self.connect(home, agent, client, session, true)
            }
        }
    }
    fn launch(&mut self, home: &Path, agent: &Agent, _resume: bool) -> Result<Launch> {
        let session = agent
            .session
            .as_deref()
            .context("missing Hermes session id")?;
        if let Some(conn) = self.conns.get_mut(&agent.name) {
            // The pane is new: the agent checks in again once it is up.
            conn.checked_in = false;
            conn.execution = agent.execution.clone();
        }
        Ok(Launch {
            program: "tail".into(),
            args: vec![
                "-n".into(),
                "+1".into(),
                "-F".into(),
                transcript(home, session).display().to_string(),
            ],
            cwd: agent.cwd.clone(),
            env: session::environment(home, &agent.name, &agent.execution)?,
            unset: Vec::new(),
        })
    }
    fn turns_outlive_ui(&self) -> bool {
        true
    }
    fn accepts_tickets(&self, agent: &Agent) -> bool {
        self.conns
            .get(&agent.name)
            .is_some_and(|c| c.turn.is_none())
    }
    fn deliver(&mut self, _: &Path, agent: &Agent, t: &Ticket) -> Result<Option<String>> {
        let text = format!("Kitchen ticket {}\n{}{}", t.id, t.sent_again_note(), t.text);
        self.prompt(agent, &format!("ticket {}", t.delivery_key()), &text)
            .map(Some)
    }
    fn poll(&mut self, home: &Path, state: &State) -> Result<Events<'static>> {
        // A connection whose agent was stopped or replaced elsewhere ends with it.
        self.conns.retain(|name, conn| {
            state.agents.get(name).is_some_and(|a| {
                a.backend == Backend::Hermes && a.session.as_ref() == Some(&conn.session)
            })
        });
        let mut events = Vec::new();
        let names: Vec<String> = self.conns.keys().cloned().collect();
        for name in names {
            let conn = self.conns.get_mut(&name).unwrap();
            let agent = &state.agents[&name];
            let (facts, closed) = Self::drain(conn, &name);
            events.extend(facts);
            if closed {
                let mut conn = self.conns.remove(&name).unwrap();
                conn.client.kill();
                self.lost.insert(name.clone(), Lost::new());
                events.push((name, Lifecycle::Ready(false)));
                continue;
            }
            // The pane is up: the agent can take tickets.
            if !conn.checked_in
                && matches!(agent.handle, session::Handle::Hosted(_))
                && agent.execution == conn.execution
            {
                conn.checked_in = true;
                let session = conn.started;
                events.push((name, Lifecycle::Started { session }));
            }
        }
        self.retired
            .retain(|execution| state.agents.values().any(|a| a.execution == *execution));
        let lost: Vec<&Agent> = state
            .agents
            .values()
            .filter(|a| {
                a.backend == Backend::Hermes
                    && !self.conns.contains_key(&a.name)
                    && !self.retired.contains(&a.execution)
                    && !matches!(a.handle, session::Handle::Starting)
            })
            .collect();
        for agent in lost {
            let due = self
                .lost
                .get(&agent.name)
                .is_none_or(|lost| lost.opening.is_some() || Instant::now() >= lost.next);
            if due {
                events.extend(self.recover(home, agent));
            }
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Handle;
    use serde_json::json;

    const WAIT: Duration = Duration::from_secs(10);

    struct Kitchen {
        _root: tempfile::TempDir,
        home: PathBuf,
        hermes: Hermes,
        state: State,
    }

    /// A kitchen with one Hermes agent, `basil`, not yet hired; the fake agent offers a model
    /// provider when `provider` is set.
    fn kitchen(provider: bool, permissions: &str) -> Kitchen {
        let root = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(root.path()).unwrap().join("kitchens/k");
        fs::create_dir_all(home.join("plugin/roles")).unwrap();
        let project = json!({"name":"k","cwd":home,"wiki":"w"});
        fs::write(home.join("project.json"), project.to_string()).unwrap();
        fs::write(home.join("plugin/roles/eng.md"), "Report STATUS.").unwrap();
        let agent = json!({"name":"basil","role":"eng","backend":"hermes","cwd":home,"execution":"e1",
            "handle":"Starting","ready":false,"busy":false,"session":"e1","permissions":permissions});
        let agent: Agent = serde_json::from_value(agent).unwrap();
        let mut state = State::default();
        state.agents.insert("basil".into(), agent);
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/acp_agent.py");
        let hermes = Hermes {
            command: vec![
                "env".into(),
                format!("FAKE_ACP_PROVIDER={}", u8::from(provider)),
                "python3".into(),
                script.display().to_string(),
            ],
            conns: HashMap::new(),
            lost: HashMap::new(),
            retired: HashSet::new(),
        };
        Kitchen {
            _root: root,
            home,
            hermes,
            state,
        }
    }

    impl Kitchen {
        fn agent(&mut self) -> &mut Agent {
            self.state.agents.get_mut("basil").unwrap()
        }
        fn hire(&mut self) -> Result<()> {
            let mut agent = self.state.agents["basil"].clone();
            let hired = self.hermes.hire(&self.home, &self.state, &mut agent)?;
            assert!(hired.is_none(), "Hermes has no UI to start at hire");
            *self.agent() = agent;
            Ok(())
        }
        /// Polls until a fact matching `want` arrives, returning every fact seen.
        fn until(&mut self, want: impl Fn(&Lifecycle) -> bool) -> Vec<Lifecycle<'static>> {
            let deadline = Instant::now() + WAIT;
            let mut seen = Vec::new();
            while Instant::now() < deadline {
                let facts = self.hermes.poll(&self.home, &self.state).unwrap();
                let done = facts.iter().any(|(_, f)| want(f));
                seen.extend(facts.into_iter().map(|(_, f)| f));
                if done {
                    return seen;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("no matching fact in {WAIT:?}");
        }
        /// The finished turn `id`'s outcome and text.
        fn finished(&mut self, id: &str) -> (String, String, bool) {
            let (outcome, text, silent, _) = self.ended(id);
            (outcome, text, silent)
        }
        /// The same, and what cut it off.
        fn ended(&mut self, id: &str) -> (String, String, bool, Option<EndedBy>) {
            let facts =
                self.until(|f| matches!(f, Lifecycle::TurnFinished { id: i, .. } if i == id));
            facts
                .into_iter()
                .find_map(|f| match f {
                    Lifecycle::TurnFinished {
                        id: i,
                        outcome,
                        text,
                        silent,
                        ended_by,
                    } if i == id => Some((outcome, text, silent, ended_by)),
                    _ => None,
                })
                .unwrap()
        }
        fn deliver(&mut self, text: &str) -> String {
            let ticket = Ticket {
                id: "t1abcdef".into(),
                cook: "basil".into(),
                text: text.into(),
                status: "queued".into(),
                ..serde_json::from_value(json!({"id":"","cook":"","text":"","status":""})).unwrap()
            };
            let agent = self.state.agents["basil"].clone();
            self.hermes
                .deliver(&self.home, &agent, &ticket)
                .unwrap()
                .expect("Hermes names the turn when it is sent")
        }
        /// Hires basil, runs its role turn and opens its pane, as the supervisor would.
        fn ready(&mut self) {
            self.hire().unwrap();
            let agent = self.state.agents["basil"].clone();
            let role = self.hermes.bootstrap(&self.home, &agent).unwrap();
            assert_eq!(self.finished(&role).0, "completed");
            self.agent().handle = Handle::Hosted("%1:1".into());
            let facts = self.until(|f| matches!(f, Lifecycle::Started { .. }));
            assert!(
                facts
                    .iter()
                    .any(|f| matches!(f, Lifecycle::Started { session: "sess-1" }))
            );
        }
    }

    #[test]
    fn a_ticket_and_its_reply_travel_both_ways_and_reach_the_pane() {
        let mut k = kitchen(true, "auto");
        k.ready();
        assert_eq!(k.state.agents["basil"].session.as_deref(), Some("sess-1"));
        let agent = k.state.agents["basil"].clone();
        assert!(k.hermes.accepts_tickets(&agent));
        let turn = k.deliver("hello there");
        assert!(!k.hermes.accepts_tickets(&agent), "one turn at a time");
        assert_eq!(
            k.finished(&turn),
            ("completed".into(), "echo: hello there".into(), false)
        );
        assert!(k.hermes.accepts_tickets(&agent));
        let launch = k.hermes.launch(&k.home, &agent, false).unwrap();
        assert_eq!(launch.program, "tail");
        let pane = fs::read_to_string(launch.args.last().unwrap()).unwrap();
        assert!(
            pane.contains("Kitchen ticket t1abcdef\nhello there"),
            "{pane}"
        );
        assert!(pane.contains("echo: hello there"), "{pane}");
    }

    #[test]
    fn stop_cancels_the_running_turn_which_ends_interrupted() {
        let mut k = kitchen(true, "auto");
        k.ready();
        let turn = k.deliver("slow");
        // The fake says "working" before it waits for the cancel.
        let pane = transcript(&k.home, "sess-1");
        let deadline = Instant::now() + WAIT;
        while !fs::read_to_string(&pane).unwrap().contains("working") {
            assert!(Instant::now() < deadline, "the turn never started");
            k.hermes.poll(&k.home, &k.state).unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        let agent = k.state.agents["basil"].clone();
        assert_eq!(k.hermes.interrupt(&agent), Vec::<String>::new());
        assert_eq!(
            k.ended(&turn),
            (
                "interrupted".into(),
                "working".into(),
                false,
                Some(EndedBy::Interrupt)
            )
        );
    }

    #[test]
    fn a_refusal_and_an_error_fail_the_turn() {
        let mut k = kitchen(true, "auto");
        k.ready();
        let turn = k.deliver("refuse");
        let (outcome, text, _) = k.finished(&turn);
        assert_eq!(outcome, "failed");
        assert!(text.starts_with("Hermes refused the turn"), "{text}");
        let turn = k.deliver("error");
        let (outcome, text, _) = k.finished(&turn);
        assert_eq!(
            (outcome.as_str(), text.as_str()),
            ("failed", "Hermes turn failed: Internal error: boom")
        );
    }

    #[test]
    fn permission_requests_follow_the_kitchen_permission_mode() {
        for (mode, picked) in [("auto", "picked reject"), ("yolo", "picked allow")] {
            let mut k = kitchen(true, mode);
            k.ready();
            let turn = k.deliver("edit");
            assert_eq!(k.finished(&turn).1, picked, "{mode}");
        }
    }

    #[test]
    fn hiring_without_a_model_provider_says_to_run_setup() {
        let mut k = kitchen(false, "auto");
        let error = format!("{:#}", k.hire().unwrap_err());
        assert!(error.contains("hermes setup"), "{error}");
    }

    #[test]
    fn a_missing_hermes_says_to_install_it() {
        let mut k = kitchen(true, "auto");
        k.hermes.command = vec!["/nonexistent/hermes".into(), "acp".into()];
        let error = format!("{:#}", k.hire().unwrap_err());
        assert!(error.contains("Hermes isn't installed"), "{error}");
    }

    #[test]
    fn a_crashed_agents_turn_is_interrupted_and_it_resumes_its_session_without_replaying_it() {
        let mut k = kitchen(true, "auto");
        k.ready();
        let turn = k.deliver("exit");
        k.agent().prompt = Some(turn.clone());
        let facts = k.until(|f| matches!(f, Lifecycle::Ready(false)));
        assert!(facts.iter().any(|f| matches!(f,
            Lifecycle::TurnFinished { id, outcome, text, ended_by: Some(EndedBy::Restart), .. }
                if *id == turn && outcome == "interrupted" && text.contains("not resent"))));
        k.agent().prompt = None;
        // Reconnecting resumes sess-1; its replayed history is not a new reply.
        let facts = k.until(|f| matches!(f, Lifecycle::Started { .. }));
        assert!(
            !facts
                .iter()
                .any(|f| matches!(f, Lifecycle::TurnFinished { .. } | Lifecycle::Notice { .. })),
            "{}",
            facts.len()
        );
        let agent = k.state.agents["basil"].clone();
        let pane = fs::read_to_string(transcript(&k.home, "sess-1")).unwrap();
        assert!(!pane.contains("earlier reply"), "{pane}");
        let turn = k.deliver("again");
        assert_eq!(k.finished(&turn).1, "echo: again");
        assert!(k.hermes.accepts_tickets(&agent));
    }

    #[test]
    fn a_turn_lost_with_the_supervisor_is_reported_interrupted_on_reconnect() {
        let mut k = kitchen(true, "auto");
        k.agent().session = Some("sess-1".into());
        k.agent().handle = Handle::Hosted("%1:1".into());
        k.agent().prompt = Some("hermes-old".into());
        let (outcome, text, _, by) = k.ended("hermes-old");
        assert_eq!(
            (outcome.as_str(), by),
            ("interrupted", Some(EndedBy::Restart))
        );
        assert!(text.contains("not resent"), "{text}");
        k.agent().prompt = None;
        k.until(|f| matches!(f, Lifecycle::Started { .. }));
        let agent = k.state.agents["basil"].clone();
        assert!(k.hermes.accepts_tickets(&agent));
    }

    #[test]
    fn an_agent_reopened_after_a_stop_is_recovered_when_its_process_dies() {
        let mut k = kitchen(true, "auto");
        k.ready();
        let agent = k.state.agents["basil"].clone();
        k.hermes.retire(&agent);
        k.hermes.reopen(&k.home, &k.state, &agent).unwrap();
        let turn = k.deliver("exit");
        k.until(|f| matches!(f, Lifecycle::TurnFinished { id, .. } if *id == turn));
        k.until(|f| matches!(f, Lifecycle::Started { .. }));
        assert!(k.hermes.accepts_tickets(&agent));
    }

    #[test]
    fn a_resume_that_hangs_holds_up_nobody_and_ends_with_a_clock_out() {
        let mut k = kitchen(true, "auto");
        // The home is an argument the fake ignores, so its process can be found.
        let home = k.home.display().to_string();
        k.hermes.command.push(home.clone());
        let running = || {
            let found = Command::new("pgrep").args(["-f", &home]).output().unwrap();
            found.status.success()
        };
        // The fake answers this session's resume only once another message comes.
        k.agent().session = Some("slow".into());
        k.agent().handle = Handle::Hosted("%1:1".into());
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(1) || !running() {
            assert!(started.elapsed() < WAIT, "Hermes never started");
            let poll = Instant::now();
            k.hermes.poll(&k.home, &k.state).unwrap();
            assert!(poll.elapsed() < Duration::from_secs(1), "the poll waited");
            std::thread::sleep(Duration::from_millis(10));
        }
        let agent = k.state.agents["basil"].clone();
        assert!(!k.hermes.accepts_tickets(&agent));
        k.hermes.retire(&agent);
        let stopped = Instant::now();
        while running() {
            assert!(
                stopped.elapsed() < WAIT,
                "hermes acp outlived the clock-out"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(k.hermes.poll(&k.home, &k.state).unwrap().is_empty());
    }

    #[test]
    fn a_session_hermes_forgot_stops_the_agent_with_a_reason() {
        let mut k = kitchen(true, "auto");
        k.agent().session = Some("gone".into());
        k.agent().handle = Handle::Hosted("%1:1".into());
        k.until(|f| matches!(f, Lifecycle::Started { .. }));
        let turn = k.deliver("hello");
        let facts = k.until(|f| matches!(f, Lifecycle::RecoveryFailed { .. }));
        assert!(matches!(&facts[..], [
                Lifecycle::TurnFinished { id, outcome, .. },
                Lifecycle::RecoveryFailed { text, .. },
            ] if *id == turn && outcome == "failed" && text.contains("Clock out and rehire basil")));
    }

    #[test]
    fn a_refusal_in_a_resumed_session_hermes_still_has_only_fails_the_turn() {
        for (first, outcome) in [("hello", "completed"), ("error", "failed")] {
            let mut k = kitchen(true, "auto");
            k.agent().session = Some("sess-1".into());
            k.agent().handle = Handle::Hosted("%1:1".into());
            k.until(|f| matches!(f, Lifecycle::Started { .. }));
            let turn = k.deliver(first);
            assert_eq!(k.finished(&turn).0, outcome);
            let turn = k.deliver("refuse");
            let facts = k.until(|f| matches!(f, Lifecycle::TurnFinished { id, .. } if *id == turn));
            assert_eq!(facts.len(), 1, "after {first}");
        }
    }

    #[test]
    fn clocking_out_ends_the_agent_process() {
        let mut k = kitchen(true, "auto");
        k.ready();
        let agent = k.state.agents["basil"].clone();
        assert!(k.hermes.retire(&agent).is_empty());
        assert!(!k.hermes.accepts_tickets(&agent));
        // The supervisor drains events before it forgets the agent: nothing reconnects it.
        for _ in 0..5 {
            assert!(k.hermes.poll(&k.home, &k.state).unwrap().is_empty());
        }
        assert!(!k.hermes.accepts_tickets(&agent));
        k.state.agents.clear();
        assert!(k.hermes.poll(&k.home, &k.state).unwrap().is_empty());
    }
}
