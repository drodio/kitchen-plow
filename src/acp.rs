//! Agent Client Protocol (ACP) over stdio: JSON-RPC 2.0, one message per line, as `hermes acp`
//! speaks it (hermes-agent v1.0.3, agent-client-protocol 0.9). The client owns the agent
//! process; a reader thread turns its stdout into messages, and `poll` turns those into events. A
//! writer thread feeds its stdin, so an agent that isn't reading never holds up the caller.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

pub const PROTOCOL_VERSION: u64 = 1;
/// Why a prompt failed when the agent went away before ending it.
pub const GONE: &str = "the agent closed the connection mid-turn";
/// How often a wait for a message checks that the agent is still running.
const EXIT_CHECK: Duration = Duration::from_millis(100);
/// How long an exited agent's last output may take to be read.
const LAST_OUTPUT: Duration = Duration::from_secs(1);

/// What the agent said about itself in `initialize`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    pub version: Option<String>,
    /// A model provider is configured: the agent offers an auth method other than its
    /// terminal setup, which it always offers.
    pub provider_ready: bool,
    pub resume: bool,
}

/// How the client answers the agent's `session/request_permission`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    AllowOnce,
    Reject,
}

/// Why a prompt turn ended (`stopReason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    EndTurn,
    Cancelled,
    Refusal,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A chunk of the agent's reply.
    Text { session: String, text: String },
    /// The prompt with this request id ended.
    Finished { prompt: u64, stop: Stop },
    /// The prompt with this request id failed: an error answer, or the agent went away.
    Failed { prompt: u64, message: String },
    /// The agent closed its stdout; nothing more will come.
    Closed,
}

pub struct Client {
    child: Child,
    /// Once the agent is reaped, when to stop waiting for its last output.
    drained: Option<Instant>,
    /// Lines for the writer thread.
    outgoing: Sender<Vec<u8>>,
    /// Ends the agent at the next wait: set by `stopper`, or when a write to it fails.
    stop: Arc<AtomicBool>,
    incoming: Receiver<Value>,
    /// Events met while waiting for a response, for the next `poll`.
    held: VecDeque<Event>,
    next_id: u64,
    /// Open prompts by request id: their session, and whether it was cancelled.
    prompts: HashMap<u64, (String, bool)>,
    /// A `session/resume` still unanswered (its id, its session): updates for the session are
    /// history until the answer comes, even one that comes after `resume_session` gave up.
    replay: Option<(u64, String)>,
    permission: Permission,
    closed: bool,
}

impl Client {
    /// Start `command` with its stdin and stdout piped to the client. Its arguments, working
    /// folder, environment and stderr are the caller's to set. The agent leads its own process
    /// group, so what it starts in that group ends with it.
    pub fn spawn(mut command: Command, permission: Permission) -> Result<Client> {
        use std::os::unix::process::CommandExt;
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .with_context(|| format!("start {}", Path::new(command.get_program()).display()))?;
        let mut stdin = child.stdin.take().context("agent stdin")?;
        let stdout = child.stdout.take().context("agent stdout")?;
        let (tx, incoming) = mpsc::channel();
        std::thread::spawn(move || {
            let mut stdout = BufReader::new(stdout);
            let mut line = Vec::new();
            loop {
                line.clear();
                match stdout.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                // A line that isn't JSON-RPC (or isn't UTF-8) is the agent's bug, not a message.
                if let Ok(message) = serde_json::from_slice::<Value>(&line)
                    && message["jsonrpc"] == "2.0"
                    && tx.send(message).is_err()
                {
                    break;
                }
            }
        });
        let (outgoing, lines) = mpsc::channel::<Vec<u8>>();
        let stop = Arc::new(AtomicBool::new(false));
        let broken = stop.clone();
        std::thread::spawn(move || {
            for line in lines {
                if stdin.write_all(&line).and_then(|()| stdin.flush()).is_err() {
                    broken.store(true, Ordering::Relaxed);
                    break;
                }
            }
        });
        Ok(Client {
            child,
            drained: None,
            outgoing,
            stop,
            incoming,
            held: VecDeque::new(),
            next_id: 0,
            prompts: HashMap::new(),
            replay: None,
            permission,
            closed: false,
        })
    }

    /// A flag that, once set, ends the agent within `EXIT_CHECK` of any wait on it, for a caller
    /// that has handed the client to another thread.
    pub fn stopper(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }

    pub fn initialize(&mut self, wait: Duration) -> Result<Agent> {
        let result = self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false
                }
            }),
            wait,
        )?;
        let version = result["protocolVersion"].as_u64();
        if version != Some(PROTOCOL_VERSION) {
            bail!("the agent speaks ACP version {version:?}, not {PROTOCOL_VERSION}");
        }
        let methods = result["authMethods"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        Ok(Agent {
            version: result["agentInfo"]["version"].as_str().map(String::from),
            provider_ready: methods.iter().any(|m| m["type"] != "terminal"),
            resume: result["agentCapabilities"]["sessionCapabilities"]["resume"].is_object(),
        })
    }

    pub fn new_session(&mut self, cwd: &Path, wait: Duration) -> Result<String> {
        let cwd = cwd.to_str().context("the working folder isn't UTF-8")?;
        let result = self.request("session/new", json!({"cwd": cwd, "mcpServers": []}), wait)?;
        result["sessionId"]
            .as_str()
            .map(String::from)
            .context("session/new answered without a sessionId")
    }

    /// Reattach to `session`. ACP says a resume replays nothing, but Hermes sends the session's
    /// history as updates before it answers. No turn runs meanwhile, so every update for `session`
    /// that arrives before the answer is dropped: it was reported when it happened. After a
    /// timeout the session stays muted until the late answer arrives, and until then `prompt`
    /// refuses it and no other resume can start.
    pub fn resume_session(&mut self, session: &str, cwd: &Path, wait: Duration) -> Result<()> {
        let cwd = cwd.to_str().context("the working folder isn't UTF-8")?;
        self.resume_answered()?;
        let method = "session/resume";
        let id = self.send_request(
            method,
            json!({"sessionId": session, "cwd": cwd, "mcpServers": []}),
        )?;
        self.replay = Some((id, session.to_string()));
        self.response(id, method, wait).map(drop)
    }

    /// Start a turn; its end arrives from `poll` as `Finished` or `Failed` with this id.
    pub fn prompt(&mut self, session: &str, text: &str) -> Result<u64> {
        if self.closed {
            bail!("the agent has closed the connection");
        }
        if self
            .replay
            .as_ref()
            .is_some_and(|(_, muted)| muted == session)
        {
            self.resume_answered()?;
        }
        let id = self.send_request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        )?;
        self.prompts.insert(id, (session.to_string(), false));
        Ok(id)
    }

    /// Ask the agent to stop the running turn, which it should then end as `Cancelled`. Until
    /// that turn ends, the agent's permission requests for `session` are answered `cancelled`.
    pub fn cancel(&mut self, session: &str) -> Result<()> {
        self.write(&json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {"sessionId": session}
        }))?;
        for (open, cancelled) in self.prompts.values_mut() {
            if open == session {
                *cancelled = true;
            }
        }
        Ok(())
    }

    /// Events since the last call, waiting up to `wait` for the first one. After `Closed` it
    /// returns nothing, at once.
    pub fn poll(&mut self, wait: Duration) -> Vec<Event> {
        let mut events: Vec<Event> = self.held.drain(..).collect();
        let deadline = Instant::now() + wait;
        while !self.closed {
            // Once there is something to return, take only what has already arrived.
            let timeout = if events.is_empty() {
                deadline.saturating_duration_since(Instant::now())
            } else {
                Duration::ZERO
            };
            match self.receive(timeout) {
                Ok(message) => events.extend(self.handle(message)),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => events.extend(self.close()),
            }
        }
        events
    }

    /// End the agent process and everything in its group.
    pub fn kill(&mut self) {
        if self.drained.is_none() {
            let _ = crate::platform::kill_group(&mut self.child);
            self.drained = Some(Instant::now() + LAST_OUTPUT);
        }
    }

    /// The next message, waiting up to `wait`. A tool the agent left running can hold its stdout
    /// open, so the agent's exit ends the connection too, once its last output has been read.
    fn receive(&mut self, wait: Duration) -> Result<Value, RecvTimeoutError> {
        let deadline = Instant::now() + wait;
        loop {
            if self.drained.is_none()
                && (self.stop.load(Ordering::Relaxed) || crate::platform::exited(&self.child))
            {
                self.kill();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if let Some(drained) = self.drained {
                let draining = drained.saturating_duration_since(Instant::now());
                return match self.incoming.recv_timeout(left.min(draining)) {
                    Err(RecvTimeoutError::Timeout) if draining <= left => {
                        Err(RecvTimeoutError::Disconnected)
                    }
                    other => other,
                };
            }
            match self.incoming.recv_timeout(left.min(EXIT_CHECK)) {
                Err(RecvTimeoutError::Timeout) if left > EXIT_CHECK => {}
                other => return other,
            }
        }
    }

    fn close(&mut self) -> Vec<Event> {
        self.closed = true;
        let mut open: Vec<u64> = self.prompts.drain().map(|(id, _)| id).collect();
        open.sort_unstable();
        open.into_iter()
            .map(|prompt| Event::Failed {
                prompt,
                message: GONE.into(),
            })
            .chain([Event::Closed])
            .collect()
    }

    fn handle(&mut self, message: Value) -> Option<Event> {
        match message["method"].as_str() {
            Some("session/update") => {
                if self.is_replay(&message) {
                    return None;
                }
                let params = &message["params"];
                let update = &params["update"];
                if update["sessionUpdate"] != "agent_message_chunk"
                    || update["content"]["type"] != "text"
                {
                    return None;
                }
                Some(Event::Text {
                    session: params["sessionId"].as_str()?.to_string(),
                    text: update["content"]["text"].as_str()?.to_string(),
                })
            }
            Some("session/request_permission") => {
                let params = &message["params"];
                let cancelled = self
                    .prompts
                    .values()
                    .any(|(open, cancelled)| *cancelled && params["sessionId"] == open.as_str());
                let outcome = if cancelled {
                    json!({"outcome": "cancelled"})
                } else {
                    permission_outcome(self.permission, &params["options"])
                };
                let _ = self.write(&json!({
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {"outcome": outcome}
                }));
                None
            }
            Some(_) => {
                // A request this client doesn't implement (file system, terminal) is refused
                // so the agent doesn't wait on it; notifications need no answer.
                if !message["id"].is_null() {
                    let _ = self.write(&json!({
                        "jsonrpc": "2.0",
                        "id": message["id"],
                        "error": {"code": -32601, "message": "Method not found"}
                    }));
                }
                None
            }
            None => {
                let id = response_id(&message)?;
                self.answered(id);
                self.prompts.remove(&id)?;
                if let Some(error) = message.get("error") {
                    return Some(Event::Failed {
                        prompt: id,
                        message: error_text(error),
                    });
                }
                let stop = match message["result"]["stopReason"].as_str() {
                    Some("end_turn") => Stop::EndTurn,
                    Some("cancelled") => Stop::Cancelled,
                    Some("refusal") => Stop::Refusal,
                    _ => Stop::Other,
                };
                Some(Event::Finished { prompt: id, stop })
            }
        }
    }

    fn request(&mut self, method: &str, params: Value, wait: Duration) -> Result<Value> {
        let id = self.send_request(method, params)?;
        self.response(id, method, wait)
    }

    /// Wait for the answer to request `id`, answering the agent's own requests meanwhile.
    fn response(&mut self, id: u64, method: &str, wait: Duration) -> Result<Value> {
        let deadline = Instant::now() + wait;
        loop {
            let message = match self.receive(deadline.saturating_duration_since(Instant::now())) {
                Ok(message) => message,
                Err(RecvTimeoutError::Timeout) => bail!("no answer to {method} in {wait:?}"),
                Err(RecvTimeoutError::Disconnected) => {
                    bail!("the agent closed the connection before answering {method}")
                }
            };
            if response_id(&message) == Some(id) {
                self.answered(id);
                if let Some(error) = message.get("error") {
                    bail!("{method} failed: {}", error_text(error));
                }
                return Ok(message["result"].clone());
            }
            // The agent may wait on its own request before answering, so `handle` answers it
            // now; what else it yields waits for the next `poll`.
            if let Some(event) = self.handle(message) {
                self.held.push_back(event);
            }
        }
    }

    /// Request `id` has its answer: if it was the pending resume, the replay is over.
    fn answered(&mut self, id: u64) {
        if self
            .replay
            .as_ref()
            .is_some_and(|(replay, _)| *replay == id)
        {
            self.replay = None;
        }
    }

    /// An error while a resume is unanswered.
    fn resume_answered(&self) -> Result<()> {
        if let Some((_, session)) = &self.replay {
            bail!("the agent hasn't yet answered the resume of {session}");
        }
        Ok(())
    }

    fn is_replay(&self, message: &Value) -> bool {
        self.replay.as_ref().is_some_and(|(_, session)| {
            message["method"] == "session/update" && message["params"]["sessionId"] == *session
        })
    }

    fn send_request(&mut self, method: &str, params: Value) -> Result<u64> {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        Ok(id)
    }

    fn write(&mut self, message: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        if crate::platform::exited(&self.child) || self.outgoing.send(line).is_err() {
            bail!("the agent has gone");
        }
        Ok(())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.kill();
    }
}

/// The id of a response: a message with no method that carries a result or an error.
fn response_id(message: &Value) -> Option<u64> {
    if !message["method"].is_null()
        || (message.get("result").is_none() && message.get("error").is_none())
    {
        return None;
    }
    message["id"].as_u64()
}

/// What a JSON-RPC error says. ACP libraries put the cause of an "Internal error" in its data.
fn error_text(error: &Value) -> String {
    let message = error["message"].as_str().unwrap_or("error");
    let data = &error["data"];
    match data["details"].as_str().or(data.as_str()) {
        Some(cause) => format!("{message}: {cause}"),
        None if data.is_null() => message.to_string(),
        None => format!("{message}: {data}"),
    }
}

/// The option matching `permission`, or `cancelled` when the agent offers none.
fn permission_outcome(permission: Permission, options: &Value) -> Value {
    let kinds: &[&str] = match permission {
        Permission::AllowOnce => &["allow_once"],
        Permission::Reject => &["reject_once", "reject_always"],
    };
    let chosen = options.as_array().and_then(|options| {
        kinds.iter().find_map(|kind| {
            options
                .iter()
                .find(|o| o["kind"] == *kind)
                .and_then(|o| o["optionId"].as_str())
        })
    });
    match chosen {
        Some(id) => json!({"outcome": "selected", "optionId": id}),
        None => json!({"outcome": "cancelled"}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::from_secs(10);

    struct Fake {
        client: Client,
        log: std::path::PathBuf,
        _dir: tempfile::TempDir,
    }

    fn fake(provider: bool, permission: Permission) -> Fake {
        fake_with(provider, permission, false)
    }

    fn fake_with(provider: bool, permission: Permission, ask: bool) -> Fake {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("received.jsonl");
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/acp_agent.py");
        let mut command = Command::new("python3");
        // Nothing from the shell running the tests reaches the fake but the tools on its PATH.
        command
            .arg(script)
            .current_dir(dir.path())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("FAKE_ACP_LOG", &log)
            .env("FAKE_ACP_PROVIDER", if provider { "1" } else { "0" })
            .env("FAKE_ACP_ASK", if ask { "1" } else { "0" });
        let client = Client::spawn(command, permission).unwrap();
        Fake {
            client,
            log,
            _dir: dir,
        }
    }

    /// Events until one matches `last`, which is included.
    fn until(client: &mut Client, last: impl Fn(&Event) -> bool) -> Vec<Event> {
        let deadline = Instant::now() + WAIT;
        let mut seen = Vec::new();
        while Instant::now() < deadline {
            for event in client.poll(Duration::from_millis(200)) {
                let done = last(&event);
                seen.push(event);
                if done {
                    return seen;
                }
            }
        }
        panic!("timed out; saw {seen:?}");
    }

    fn wait_for_exit(client: &Client) {
        let deadline = Instant::now() + WAIT;
        while !crate::platform::exited(&client.child) {
            assert!(Instant::now() < deadline, "the agent never exited");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn received(log: &Path) -> Vec<Value> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Prompts `input` and expects it echoed back, then the turn's end.
    fn assert_echo(client: &mut Client, session: &str, input: &str) {
        let id = client.prompt(session, input).unwrap();
        let events = until(client, |e| matches!(e, Event::Finished { .. }));
        assert_eq!(
            events,
            [
                text(session, &format!("echo: {input}")),
                Event::Finished {
                    prompt: id,
                    stop: Stop::EndTurn
                }
            ]
        );
    }

    fn text(session: &str, text: &str) -> Event {
        Event::Text {
            session: session.into(),
            text: text.into(),
        }
    }

    #[test]
    fn a_prompt_goes_out_and_the_reply_and_its_end_come_back() {
        let mut f = fake(true, Permission::AllowOnce);
        let agent = f.client.initialize(WAIT).unwrap();
        assert_eq!(
            agent,
            Agent {
                version: Some("1.0.3".into()),
                provider_ready: true,
                resume: true
            }
        );
        let session = f.client.new_session(f._dir.path(), WAIT).unwrap();
        assert_eq!(session, "sess-1");
        assert_echo(&mut f.client, &session, "hello");
        let sent = received(&f.log);
        let prompt = sent
            .iter()
            .find(|m| m["method"] == "session/prompt")
            .unwrap();
        assert_eq!(prompt["params"]["sessionId"], "sess-1");
        assert_eq!(prompt["params"]["prompt"][0]["text"], "hello");
    }

    #[test]
    fn an_agent_with_only_terminal_setup_has_no_provider() {
        let mut f = fake(false, Permission::AllowOnce);
        assert!(!f.client.initialize(WAIT).unwrap().provider_ready);
    }

    #[test]
    fn cancel_ends_the_running_turn_as_cancelled() {
        let mut f = fake(true, Permission::AllowOnce);
        f.client.initialize(WAIT).unwrap();
        let session = f.client.new_session(f._dir.path(), WAIT).unwrap();
        let id = f.client.prompt(&session, "slow").unwrap();
        until(&mut f.client, |e| *e == text("sess-1", "working"));
        f.client.cancel(&session).unwrap();
        let events = until(&mut f.client, |e| matches!(e, Event::Finished { .. }));
        assert_eq!(
            events.last(),
            Some(&Event::Finished {
                prompt: id,
                stop: Stop::Cancelled
            })
        );
    }

    #[test]
    fn permission_requests_are_answered_with_the_configured_choice() {
        for (permission, said) in [
            (Permission::AllowOnce, "picked allow"),
            (Permission::Reject, "picked reject"),
        ] {
            let mut f = fake(true, permission);
            f.client.initialize(WAIT).unwrap();
            let session = f.client.new_session(f._dir.path(), WAIT).unwrap();
            f.client.prompt(&session, "edit").unwrap();
            let events = until(&mut f.client, |e| matches!(e, Event::Finished { .. }));
            assert_eq!(events[0], text("sess-1", said), "{permission:?}");
        }
        assert_eq!(
            permission_outcome(
                Permission::AllowOnce,
                &json!([{"optionId": "x", "kind": "allow_always"}])
            ),
            json!({"outcome": "cancelled"}),
            "allowing once never picks an always-allow option"
        );
    }

    #[test]
    fn a_refusal_and_an_agent_that_goes_away_mid_turn_are_reported() {
        let mut f = fake(true, Permission::AllowOnce);
        f.client.initialize(WAIT).unwrap();
        let session = f.client.new_session(f._dir.path(), WAIT).unwrap();
        let refused = f.client.prompt(&session, "refuse").unwrap();
        let events = until(&mut f.client, |e| matches!(e, Event::Finished { .. }));
        assert_eq!(
            events,
            [Event::Finished {
                prompt: refused,
                stop: Stop::Refusal
            }]
        );
        let lost = f.client.prompt(&session, "exit").unwrap();
        let events = until(&mut f.client, |e| *e == Event::Closed);
        assert_eq!(
            events,
            [
                Event::Failed {
                    prompt: lost,
                    message: "the agent closed the connection mid-turn".into()
                },
                Event::Closed
            ]
        );
        assert!(f.client.poll(Duration::from_millis(50)).is_empty());
        assert!(f.client.prompt(&session, "more").is_err());
    }

    #[test]
    fn a_tool_the_agent_left_running_doesnt_hide_that_it_is_gone() {
        // One tool stays in the agent's process group; the other has a session of its own, so
        // ending the group doesn't reach it.
        for input in ["orphan", "orphan elsewhere"] {
            let mut f = fake(true, Permission::AllowOnce);
            f.client.initialize(WAIT).unwrap();
            let session = f.client.new_session(f._dir.path(), WAIT).unwrap();
            let lost = f.client.prompt(&session, input).unwrap();
            // What it said before it exited still counts.
            wait_for_exit(&f.client);
            let started = Instant::now();
            let early = f.client.poll(Duration::ZERO);
            f.client.held.extend(early);
            assert!(
                started.elapsed() < LAST_OUTPUT / 2,
                "a zero wait doesn't wait"
            );
            let events = until(&mut f.client, |e| *e == Event::Closed);
            assert!(
                matches!(&events[..], [said, Event::Failed { prompt, .. }, Event::Closed]
                    if *said == text("sess-1", "last words") && *prompt == lost),
                "{input}: {events:?}"
            );
        }
        // The agent exits while a single long wait is under way, which then ends early.
        let mut f = fake(true, Permission::AllowOnce);
        f.client.initialize(WAIT).unwrap();
        f.client.prompt("sess-1", "orphan elsewhere").unwrap();
        let started = Instant::now();
        let error = f.client.new_session(f._dir.path(), WAIT).unwrap_err();
        assert!(started.elapsed() < WAIT / 2, "{:?}", started.elapsed());
        assert!(
            error.to_string().contains("closed the connection"),
            "{error}"
        );
    }

    #[test]
    fn a_turn_that_ends_during_another_request_is_reported_by_the_next_poll() {
        let mut f = fake(true, Permission::AllowOnce);
        f.client.initialize(WAIT).unwrap();
        let session = f.client.new_session(f._dir.path(), WAIT).unwrap();
        let id = f.client.prompt(&session, "hello").unwrap();
        f.client.new_session(f._dir.path(), WAIT).unwrap();
        assert_eq!(
            f.client.poll(Duration::ZERO),
            [
                text("sess-1", "echo: hello"),
                Event::Finished {
                    prompt: id,
                    stop: Stop::EndTurn
                }
            ]
        );
    }

    #[test]
    fn writing_to_an_agent_that_has_gone_is_an_error() {
        let mut f = fake(true, Permission::AllowOnce);
        f.client.initialize(WAIT).unwrap();
        let session = f.client.new_session(f._dir.path(), WAIT).unwrap();
        let lost = f.client.prompt(&session, "exit").unwrap();
        wait_for_exit(&f.client);
        // Nothing has polled yet, so only the write can tell.
        assert!(f.client.prompt(&session, "more").is_err());
        assert!(f.client.cancel(&session).is_err());
        let events = until(&mut f.client, |e| *e == Event::Closed);
        assert!(
            matches!(&events[..], [Event::Failed { prompt, .. }, Event::Closed] if *prompt == lost),
            "only the prompt that went out fails: {events:?}"
        );
    }

    #[test]
    fn a_prompt_the_agent_isnt_reading_doesnt_hold_up_its_sender() {
        let mut command = Command::new("sleep");
        command.arg("5");
        let mut client = Client::spawn(command, Permission::Reject).unwrap();
        let started = Instant::now();
        // More than a pipe holds.
        client.prompt("sess-1", &"x".repeat(1 << 20)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_prompt_to_an_agent_that_closed_its_input_fails() {
        let mut command = Command::new("sh");
        command.args(["-c", "exec <&-; echo; exec sleep 30"]);
        let mut client = Client::spawn(command, Permission::Reject).unwrap();
        // Either the write is refused at once or the turn it started fails.
        if let Ok(prompt) = client.prompt("sess-1", &"x".repeat(1 << 20)) {
            let events = until(&mut client, |e| *e == Event::Closed);
            assert!(
                matches!(&events[..], [Event::Failed { prompt: p, .. }, Event::Closed] if *p == prompt),
                "{events:?}"
            );
        }
    }

    #[test]
    fn an_error_answer_fails_the_prompt_and_stray_output_is_skipped() {
        let mut f = fake(true, Permission::AllowOnce);
        f.client.initialize(WAIT).unwrap();
        let session = f.client.new_session(f._dir.path(), WAIT).unwrap();
        let failed = f.client.prompt(&session, "error").unwrap();
        let events = until(&mut f.client, |e| matches!(e, Event::Failed { .. }));
        assert_eq!(
            events,
            [Event::Failed {
                prompt: failed,
                message: "Internal error: boom".into()
            }]
        );
        for input in ["junk", "stray"] {
            assert_echo(&mut f.client, &session, input);
        }
    }

    #[test]
    fn a_request_the_client_lacks_is_refused_so_setup_still_finishes() {
        let mut f = fake_with(true, Permission::AllowOnce, true);
        f.client.initialize(WAIT).unwrap();
        assert_eq!(f.client.new_session(f._dir.path(), WAIT).unwrap(), "sess-1");
        let refusal = received(&f.log)
            .into_iter()
            .find(|m| m["id"] == "ask-1")
            .unwrap();
        assert_eq!(refusal["error"]["code"], -32601);
    }

    #[test]
    fn a_response_is_a_result_or_an_error_even_a_null_one() {
        assert_eq!(response_id(&json!({"id": 4, "result": null})), Some(4));
        assert_eq!(response_id(&json!({"id": 4, "error": {}})), Some(4));
        assert_eq!(response_id(&json!({"id": 4, "params": {}})), None);
    }

    #[test]
    fn an_error_keeps_whatever_cause_its_data_gives() {
        for (data, said) in [
            (json!(null), "bad"),
            (json!({"details": "why"}), "bad: why"),
            (json!("why"), "bad: why"),
            (json!({"errors": [1]}), r#"bad: {"errors":[1]}"#),
        ] {
            assert_eq!(error_text(&json!({"message": "bad", "data": data})), said);
        }
    }

    #[test]
    fn rejecting_falls_back_to_reject_always() {
        assert_eq!(
            permission_outcome(
                Permission::Reject,
                &json!([{"optionId": "never", "kind": "reject_always"}])
            ),
            json!({"outcome": "selected", "optionId": "never"})
        );
    }

    #[test]
    fn a_working_folder_that_isnt_utf8_is_an_error_and_nothing_is_sent() {
        use std::os::unix::ffi::OsStrExt;
        let mut f = fake(true, Permission::AllowOnce);
        f.client.initialize(WAIT).unwrap();
        let odd = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/\xff"));
        assert!(f.client.new_session(odd, WAIT).is_err());
        assert!(f.client.resume_session("sess-1", odd, WAIT).is_err());
        let sent: Vec<Value> = received(&f.log);
        assert_eq!(
            sent.iter().map(|m| m["method"].clone()).collect::<Vec<_>>(),
            [json!("initialize")]
        );
    }

    #[test]
    fn resuming_drops_the_replayed_history_and_new_turns_still_report() {
        let mut f = fake(true, Permission::AllowOnce);
        f.client.initialize(WAIT).unwrap();
        f.client
            .resume_session("sess-1", f._dir.path(), WAIT)
            .unwrap();
        assert_echo(&mut f.client, "sess-1", "again");
        let sent = received(&f.log);
        assert!(
            sent.iter()
                .any(|m| m["method"] == "session/resume" && m["params"]["sessionId"] == "sess-1")
        );
    }

    #[test]
    fn the_fake_agent_doesnt_inherit_the_test_runs_environment() {
        let mut f = fake(true, Permission::AllowOnce);
        f.client.initialize(WAIT).unwrap();
        let session = f.client.new_session(f._dir.path(), WAIT).unwrap();
        f.client.prompt(&session, "env").unwrap();
        let events = until(&mut f.client, |e| matches!(e, Event::Finished { .. }));
        let Event::Text { text, .. } = &events[0] else {
            panic!("{events:?}")
        };
        assert!(std::env::var_os("HOME").is_some());
        assert!(!text.split(' ').any(|name| name == "HOME"), "{text}");
    }

    #[test]
    fn resuming_an_unknown_session_leaves_nothing_muted() {
        let mut f = fake(true, Permission::AllowOnce);
        f.client.initialize(WAIT).unwrap();
        // Like Hermes, the fake answers at once and replays nothing: it started an empty session
        // under an id it doesn't say.
        f.client
            .resume_session("gone", f._dir.path(), WAIT)
            .unwrap();
        let refused = f.client.prompt("gone", "hello").unwrap();
        let events = until(&mut f.client, |e| matches!(e, Event::Finished { .. }));
        assert_eq!(
            events,
            [Event::Finished {
                prompt: refused,
                stop: Stop::Refusal
            }]
        );
        assert_echo(&mut f.client, "sess-1", "again");
    }

    #[test]
    fn a_permission_asked_after_cancel_is_answered_cancelled() {
        let mut f = fake(true, Permission::AllowOnce);
        f.client.initialize(WAIT).unwrap();
        let session = f.client.new_session(f._dir.path(), WAIT).unwrap();
        f.client.cancel(&session).unwrap();
        f.client.prompt(&session, "edit").unwrap();
        let events = until(&mut f.client, |e| matches!(e, Event::Finished { .. }));
        assert_eq!(
            events[0],
            text("sess-1", "picked allow"),
            "cancelled while idle"
        );
        f.client.prompt(&session, "edit").unwrap();
        f.client.cancel(&session).unwrap();
        let events = until(&mut f.client, |e| matches!(e, Event::Finished { .. }));
        assert_eq!(events[0], text("sess-1", "picked cancelled"));
        f.client.prompt(&session, "edit").unwrap();
        let events = until(&mut f.client, |e| matches!(e, Event::Finished { .. }));
        assert_eq!(events[0], text("sess-1", "picked allow"), "the next turn");
    }

    #[test]
    fn history_replayed_after_a_resume_times_out_is_still_dropped() {
        let mut f = fake(true, Permission::AllowOnce);
        f.client.initialize(WAIT).unwrap();
        let dir = f._dir.path();
        assert!(
            f.client
                .resume_session("slow", dir, Duration::ZERO)
                .is_err()
        );
        assert!(f.client.prompt("slow", "too soon").is_err());
        assert!(f.client.resume_session("sess-1", dir, WAIT).is_err());
        // The fake replays and answers the resume only once it reads session/new, so both
        // arrive while that request waits.
        f.client.new_session(dir, WAIT).unwrap();
        assert_echo(&mut f.client, "slow", "again");
    }
}
