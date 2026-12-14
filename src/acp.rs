//! Agent Client Protocol (ACP) over stdio: JSON-RPC 2.0, one message per line, as `hermes acp`
//! speaks it (hermes-agent v1.0.3, agent-client-protocol 0.9). The client owns the agent
//! process; a reader thread turns its stdout into messages, and `poll` turns those into events.

// The Hermes backend is this module's first caller; until it is wired in, only tests call it.
#![cfg_attr(not(test), allow(dead_code))]

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

pub const PROTOCOL_VERSION: u64 = 1;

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
    stdin: ChildStdin,
    incoming: Receiver<Value>,
    /// Messages read while waiting for a response, for the next `poll`.
    held: VecDeque<Value>,
    next_id: u64,
    prompts: HashSet<u64>,
    permission: Permission,
    closed: bool,
}

impl Client {
    pub fn spawn(
        program: &Path,
        args: &[&str],
        cwd: &Path,
        env: &[(&str, &str)],
        stderr: Stdio,
        permission: Permission,
    ) -> Result<Client> {
        let mut child = Command::new(program)
            .args(args)
            .current_dir(cwd)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .with_context(|| format!("start {}", program.display()))?;
        let stdin = child.stdin.take().context("agent stdin")?;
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
                    && tx.send(message).is_err()
                {
                    break;
                }
            }
        });
        Ok(Client {
            child,
            stdin,
            incoming,
            held: VecDeque::new(),
            next_id: 0,
            prompts: HashSet::new(),
            permission,
            closed: false,
        })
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

    /// Reattach to `session`. ACP has the agent replay the session's history as updates before
    /// it answers, and no turn runs meanwhile, so every update for `session` that arrives
    /// before the answer is history. It is dropped: it was reported when it happened.
    pub fn resume_session(&mut self, session: &str, cwd: &Path, wait: Duration) -> Result<()> {
        let cwd = cwd.to_str().context("the working folder isn't UTF-8")?;
        let before = self.held.len();
        self.request(
            "session/resume",
            json!({"sessionId": session, "cwd": cwd, "mcpServers": []}),
            wait,
        )?;
        let mut index = 0;
        self.held.retain(|message| {
            index += 1;
            index <= before || !is_update_for(message, session)
        });
        Ok(())
    }

    /// Start a turn; its end arrives from `poll` as `Finished` or `Failed` with this id.
    pub fn prompt(&mut self, session: &str, text: &str) -> Result<u64> {
        if self.closed {
            bail!("the agent has closed the connection");
        }
        let id = self.send_request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        )?;
        self.prompts.insert(id);
        Ok(id)
    }

    /// Ask the agent to stop the running turn; the prompt then finishes as `Cancelled`.
    pub fn cancel(&mut self, session: &str) -> Result<()> {
        self.write(&json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {"sessionId": session}
        }))
    }

    /// Events since the last call, waiting up to `wait` for the first one. After `Closed` it
    /// returns nothing, at once.
    pub fn poll(&mut self, wait: Duration) -> Vec<Event> {
        let mut events = Vec::new();
        while let Some(message) = self.held.pop_front() {
            events.extend(self.handle(message));
        }
        let deadline = Instant::now() + wait;
        while !self.closed {
            let message = if events.is_empty() {
                match self
                    .incoming
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                {
                    Ok(message) => message,
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => {
                        events.extend(self.close());
                        break;
                    }
                }
            } else {
                match self.incoming.try_recv() {
                    Ok(message) => message,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        events.extend(self.close());
                        break;
                    }
                }
            };
            events.extend(self.handle(message));
        }
        events
    }

    /// End the agent process.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn close(&mut self) -> Vec<Event> {
        self.closed = true;
        let mut open: Vec<u64> = self.prompts.drain().collect();
        open.sort_unstable();
        open.into_iter()
            .map(|prompt| Event::Failed {
                prompt,
                message: "the agent closed the connection mid-turn".into(),
            })
            .chain([Event::Closed])
            .collect()
    }

    fn handle(&mut self, message: Value) -> Option<Event> {
        match message["method"].as_str() {
            Some("session/update") => {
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
                let outcome = permission_outcome(self.permission, &message["params"]["options"]);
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
                let id = message["id"].as_u64()?;
                if !self.prompts.remove(&id) {
                    return None;
                }
                if let Some(error) = message.get("error") {
                    return Some(Event::Failed {
                        prompt: id,
                        message: error["message"].as_str().unwrap_or("error").to_string(),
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
        let deadline = Instant::now() + wait;
        loop {
            let message = match self
                .incoming
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(message) => message,
                Err(RecvTimeoutError::Timeout) => bail!("no answer to {method} in {wait:?}"),
                Err(RecvTimeoutError::Disconnected) => {
                    bail!("the agent closed the connection before answering {method}")
                }
            };
            if message["method"].is_null() && message["id"].as_u64() == Some(id) {
                if let Some(error) = message.get("error") {
                    let message = error["message"].as_str().unwrap_or("error");
                    bail!("{method} failed: {message}");
                }
                return Ok(message["result"].clone());
            }
            // The agent may wait on its own request before answering: answer those now. For a
            // request, `handle` only writes the answer; it neither yields an event nor touches
            // `held`, which `resume_session` relies on.
            if message["method"].is_string() && !message["id"].is_null() {
                self.handle(message);
            } else {
                self.held.push_back(message);
            }
        }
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
        self.stdin
            .write_all(&line)
            .and_then(|()| self.stdin.flush())
            .context("write to the agent")
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.kill();
    }
}

fn is_update_for(message: &Value, session: &str) -> bool {
    message["method"] == "session/update" && message["params"]["sessionId"] == session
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
        let log_str = log.to_str().unwrap().to_string();
        let client = Client::spawn(
            Path::new("python3"),
            &[script],
            dir.path(),
            &[
                ("FAKE_ACP_LOG", log_str.as_str()),
                ("FAKE_ACP_PROVIDER", if provider { "1" } else { "0" }),
                ("FAKE_ACP_ASK", if ask { "1" } else { "0" }),
            ],
            Stdio::inherit(),
            permission,
        )
        .unwrap();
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

    fn received(log: &Path) -> Vec<Value> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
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
        let id = f.client.prompt(&session, "hello").unwrap();
        let events = until(&mut f.client, |e| matches!(e, Event::Finished { .. }));
        assert_eq!(
            events,
            [
                text("sess-1", "echo: hello"),
                Event::Finished {
                    prompt: id,
                    stop: Stop::EndTurn
                }
            ]
        );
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
                message: "boom".into()
            }]
        );
        let id = f.client.prompt(&session, "junk").unwrap();
        let events = until(&mut f.client, |e| matches!(e, Event::Finished { .. }));
        assert_eq!(
            events,
            [
                text("sess-1", "echo: junk"),
                Event::Finished {
                    prompt: id,
                    stop: Stop::EndTurn
                }
            ]
        );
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
    fn rejecting_falls_back_to_reject_always() {
        assert_eq!(
            permission_outcome(
                Permission::Reject,
                &json!([{"optionId": "never", "kind": "reject_always"}])
            ),
            json!({"outcome": "selected", "optionId": "never"})
        );
    }

    #[cfg(unix)]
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
        let id = f.client.prompt("sess-1", "again").unwrap();
        let events = until(&mut f.client, |e| matches!(e, Event::Finished { .. }));
        assert_eq!(
            events,
            [
                text("sess-1", "echo: again"),
                Event::Finished {
                    prompt: id,
                    stop: Stop::EndTurn
                }
            ]
        );
        let sent = received(&f.log);
        assert!(
            sent.iter()
                .any(|m| m["method"] == "session/resume" && m["params"]["sessionId"] == "sess-1")
        );
    }
}
