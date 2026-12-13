//! agy (Antigravity CLI) cooks. The stock agy TUI runs in the pane; kitchen talks to the
//! language server that TUI runs on localhost. Kitchen picks the server's CSRF token at launch
//! and reads the server's port from the log file it names.
use crate::platform::quote;
use crate::session::{Adapter, Events, Launch, Lifecycle};
use crate::settings::Permissions;
use crate::state::{Agent, State, Ticket};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const LS: &str = "exa.language_server_pb.LanguageServerService";
/// The supervisor ticks far more often than turns change.
const POLL_EVERY: Duration = Duration::from_secs(1);
/// A ready cook with no ticket only has news when someone types in its pane.
const IDLE_POLL_EVERY: Duration = Duration::from_secs(10);

#[derive(Default)]
pub struct Agy {
    /// When each cook's server was last asked, by cook name.
    last_poll: std::collections::HashMap<String, Instant>,
}

fn poll_every(state: &State, a: &Agent) -> Duration {
    let ticket = || {
        state
            .tickets
            .iter()
            .any(|t| t.cook == a.name && t.is_pending())
    };
    if !a.ready || a.busy || ticket() {
        POLL_EVERY
    } else {
        IDLE_POLL_EVERY
    }
}

fn dir(home: &Path, agent: &Agent) -> PathBuf {
    home.join("agents").join(&agent.execution)
}

/// Copies a folder's files into the new folder `to`, following symlinks, so the copy holds none.
fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir(to)?;
    for entry in fs::read_dir(from).with_context(|| from.display().to_string())? {
        let from = entry?.path();
        let to = to.join(from.file_name().unwrap());
        if fs::metadata(&from)?.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

struct Server {
    port: u16,
    token: String,
    version: String,
}
impl Server {
    /// The cook's server once agy has logged its port; `None` while it is still starting.
    fn find(dir: &Path) -> Result<Option<Self>> {
        let token = fs::read_to_string(dir.join("token")).context("agy token file is missing")?;
        let log = fs::read_to_string(dir.join("agy.log")).unwrap_or_default();
        let port = log.lines().rev().find_map(|l| {
            l.strip_suffix(" for HTTP")?
                .rsplit(' ')
                .next()?
                .parse()
                .ok()
        });
        let version = log
            .lines()
            .find_map(|l| Some(l.split_once("Language server version: ")?.1.trim()));
        Ok(port.map(|port| Self {
            port,
            token: token.trim().into(),
            version: version.unwrap_or("unknown").into(),
        }))
    }
    /// curl for one Connect unary call, and the config it reads on stdin, so neither the token
    /// nor the body is in argv. The server is on localhost, so proxies are bypassed.
    fn request(&self, service: &str, method: &str, body: &Value) -> Result<(Command, String)> {
        let escape = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        let config = format!(
            "url = \"http://127.0.0.1:{}/{service}/{method}\"\nheader = \"x-antigravity-csrf-token: {}\"\ndata = \"{}\"\n",
            self.port,
            escape(&self.token),
            escape(&body.to_string())
        );
        let mut curl = Command::new(crate::platform::program("curl")?);
        curl.args([
            "--silent",
            "--show-error",
            "--max-time",
            "10",
            "--noproxy",
            "*",
            "--write-out",
            "\n%{http_code}",
            "--config",
            "-",
        ])
        .args([
            "-H",
            "Content-Type: application/json",
            "-H",
            "Connect-Protocol-Version: 1",
        ]);
        Ok((curl, config))
    }
    fn call(&self, service: &str, method: &str, body: Value) -> Result<Value> {
        self.send(self.request(service, method, &body)?, method)
    }
    fn send(&self, (mut curl, config): (Command, String), method: &str) -> Result<Value> {
        let mut child = curl
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("cannot run curl")?;
        child.stdin.take().unwrap().write_all(config.as_bytes())?;
        let out = child.wait_with_output()?;
        if !out.status.success() {
            let error = String::from_utf8_lossy(&out.stderr);
            bail!(
                "agy server on port {} did not answer {method}: {}",
                self.port,
                error.trim()
            );
        }
        let out = String::from_utf8_lossy(&out.stdout);
        let (body, status) = out.rsplit_once('\n').unwrap_or(("", &out));
        if status == "404" {
            bail!("agy {} doesn't serve {method} (HTTP 404)", self.version);
        }
        let v: Value = serde_json::from_str(body).with_context(|| {
            format!(
                "agy server answered {method} with HTTP {status}: {:.200}",
                body.trim()
            )
        })?;
        if let (Some(code), Some(message)) = (v["code"].as_str(), v["message"].as_str()) {
            bail!("agy server refused {method}: {code}: {message}");
        }
        Ok(v)
    }
}

/// The conversation's finished turns from index `offset` on; only the newest can be running.
fn finished_turns(server: &Server, id: &str, offset: u64) -> Result<Vec<Value>> {
    let body = json!({"cascadeId": id, "executorMetadataOffset": offset});
    let v = server.call(LS, "GetCascadeTrajectoryExecutorMetadatas", body)?;
    let mut turns = v["executorMetadata"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    turns.retain(|m| m["terminationReason"].is_string());
    Ok(turns)
}

fn last_step(turn: &Value) -> u64 {
    turn["lastStepIdx"].as_u64().unwrap_or(0)
}

/// Facts from one cook's server: its check-in, then each turn that finished after the ones its
/// saved state has reported, with the new count. The count travels with those reports, so a
/// reply is never marked read before it is saved.
fn observe(home: &Path, agent: &Agent) -> Result<Events<'static>> {
    let d = dir(home, agent);
    let server = Server::find(&d)?.context("agy has not logged its server port in agy.log")?;
    let name = agent.name.clone();
    if !agent.ready {
        let id = match agent.session.as_deref().filter(|s| *s != agent.execution) {
            Some(id) => id.to_owned(),
            // The status line saved `"conversation_id":"<id>"`.
            None => match fs::read_to_string(d.join("conversation"))
                .unwrap_or_default()
                .split('"')
                .nth(3)
            {
                Some(id) if !id.is_empty() => id.to_owned(),
                _ => return Ok(vec![]),
            },
        };
        // agy lists a turn only once it has finished, so this waits for the check-in prompt.
        if finished_turns(&server, &id, 0)?.is_empty() {
            return Ok(vec![]);
        }
        // Lifecycle borrows the session id; one short string per check-in is leaked to lend it.
        let session: &'static str = Box::leak(id.into_boxed_str());
        let started = Lifecycle::Started { session };
        let mut events = vec![(name.clone(), started)];
        // A fresh conversation's first turn is kitchen's check-in prompt; a resumed one keeps
        // its saved count.
        if agent.reported_turns.is_none() {
            events.push((name, Lifecycle::Checkpoint(1)));
        }
        return Ok(events);
    }
    let id = agent
        .session
        .as_deref()
        .context("agy cook has no conversation")?;
    let reported = agent.reported_turns.unwrap_or(0);
    // The last reported turn comes back too, for the step its successor starts at.
    let turns = finished_turns(&server, id, reported.saturating_sub(1))?;
    let (mut step, new) = match (reported, turns.split_first()) {
        (0, _) => (0, &turns[..]),
        (_, Some((previous, new))) => (last_step(previous) + 1, new),
        (_, None) => return Ok(vec![]),
    };
    let mut events = Vec::new();
    for turn in new {
        let body = json!({"cascadeId": id, "stepOffset": step});
        let v = server.call(LS, "GetCascadeTrajectorySteps", body)?;
        let count = (last_step(turn) + 1).saturating_sub(step) as usize;
        let steps: Vec<&Value> = v["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .take(count)
            .collect();
        step = last_step(turn) + 1;
        let prompt = steps
            .iter()
            .find_map(|s| s["userInput"]["clientMessageId"].as_str())
            .or(turn["executionId"].as_str())
            .unwrap_or("agy-turn")
            .to_owned();
        let text = steps
            .iter()
            .rev()
            .find_map(|s| {
                s["plannerResponse"]["response"]
                    .as_str()
                    .filter(|r| !r.is_empty())
            })
            .unwrap_or("the turn ended before agy replied")
            .to_owned();
        let reason = turn["terminationReason"].as_str().unwrap_or_default();
        let (outcome, text) = match reason {
            "EXECUTOR_TERMINATION_REASON_NO_TOOL_CALL" => ("completed", text),
            "EXECUTOR_TERMINATION_REASON_USER_CANCELED" => ("interrupted", text),
            _ => ("failed", format!("agy turn ended with {reason}: {text}")),
        };
        let (silent, outcome) = (text == "SILENT", outcome.into());
        let finished = Lifecycle::TurnFinished {
            silent,
            id: prompt.clone(),
            outcome,
            text,
        };
        events.extend([
            (name.clone(), Lifecycle::TurnStarted(prompt)),
            (name.clone(), finished),
        ]);
    }
    if !new.is_empty() {
        events.push((name, Lifecycle::Checkpoint(reported + new.len() as u64)));
    }
    Ok(events)
}

impl Adapter for Agy {
    fn hire(&mut self, home: &Path, _: &State, agent: &mut Agent) -> Result<Option<Launch>> {
        if agent.name == "sous" {
            bail!("the sous cannot be an agy cook; hire agy cooks under a Claude sous");
        }
        self.launch(home, agent, false).map(Some)
    }
    fn reopen(&mut self, _: &Path, _: &State, agent: &Agent) -> Result<()> {
        if !self.accepts_tickets(agent) {
            bail!("agy never reported a conversation to resume");
        }
        Ok(())
    }
    fn launch(&mut self, home: &Path, agent: &Agent, resume: bool) -> Result<Launch> {
        let d = dir(home, agent);
        let rules = d.join("agy/.agents/rules");
        fs::create_dir_all(&rules)?;
        // Its MCP config can carry credentials from .kitchen.json.
        fs::set_permissions(&d, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let token = format!("kt-{}", uuid::Uuid::new_v4().simple());
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(d.join("token"))?
            .write_all(token.as_bytes())?;
        let role = fs::read_to_string(crate::session::role_prompt_path(home, &agent.role))?;
        fs::write(
            rules.join("kitchen-role.md"),
            format!(
                "---\ntrigger: always_on\n---\nYou are kitchen cook {}.\n\n{role}",
                agent.name
            ),
        )?;
        let [notes, wiki] = crate::session::shared_dirs(home)?;
        let dirs = [d.join("agy"), notes, wiki];
        let conversation = quote(&d.join("conversation").to_string_lossy());
        let overlay = crate::kitchen_json::read(home)?;
        let overlay = overlay.agy();
        // agy skips symlinked plugins, so each is copied into the cook's workspace, which every
        // launch makes anew. Two plugin folders with one name fail on the second.
        let plugins = d.join("agy/.agents/plugins");
        for from in &overlay.plugin_dirs {
            fs::create_dir_all(&plugins)?;
            let name = from.file_name().context("plugin folder has no name")?;
            copy_dir(from, &plugins.join(name)).with_context(|| from.display().to_string())?;
        }
        overlay.write_mcp_config(d.join("agy/.agents/mcp_config.json"))?;
        // Kitchen's own settings replace the file's. They go in a file, out of the command line.
        let mut settings = Value::Object(overlay.settings.clone());
        settings["trustedWorkspaces"] = json!([&agent.cwd, &dirs[0], &dirs[1], &dirs[2]]);
        // agy pipes its state to this command; kitchen keeps only the conversation id.
        settings["statusLine"] = json!({"command": format!("tr -d ' \\n' | grep -o '\"conversation_id\":\"[^\"]*\"' > {conversation}; true"), "stack_with_default": true});
        fs::write(d.join("settings.json"), settings.to_string())?;
        let mut args = vec![
            "-c".into(),
            // The token reaches agy through its environment, read from a private file.
            "ANTIGRAVITY_SERVER_CSRF_TOKEN=\"$(cat \"$0\")\" && export ANTIGRAVITY_SERVER_CSRF_TOKEN && exec agy \"$@\"".into(),
            d.join("token").display().to_string(),
            "--log-file".into(),
            d.join("agy.log").display().to_string(),
            "--settings".into(),
            d.join("settings.json").display().to_string(),
        ];
        for dir in &dirs {
            args.extend(["--add-dir".into(), dir.display().to_string()]);
        }
        for (flag, value) in [("--model", &agent.model), ("--effort", &agent.effort)] {
            if let Some(value) = value {
                args.extend([flag.into(), value.clone()]);
            }
        }
        if agent.permissions == Permissions::Yolo {
            args.push("--dangerously-skip-permissions".into());
        }
        match agent.session.as_deref().filter(|s| resume && *s != agent.execution) {
            Some(id) => args.extend(["--conversation".into(), id.into()]),
            None => args.extend(["-i".into(), format!("You are kitchen cook {}. Reply with the single word READY, then wait for tickets.", agent.name)]),
        }
        Ok(Launch {
            program: "sh".into(),
            args,
            env: crate::session::environment(home, &agent.name, &agent.execution)?,
            cwd: agent.cwd.clone(),
        })
    }
    fn turns_outlive_ui(&self) -> bool {
        false
    }
    fn accepts_tickets(&self, agent: &Agent) -> bool {
        matches!(&agent.session, Some(id) if *id != agent.execution)
    }
    fn deliver(&mut self, home: &Path, agent: &Agent, t: &Ticket) -> Result<Option<String>> {
        let server = Server::find(&dir(home, agent))?.context("agy server has no port yet")?;
        let text = format!("Kitchen ticket {}\n{}", crate::state::short(&t.id), t.text);
        // A ticket that races a person's prompt waits for that turn instead of steering it.
        let body = json!({"cascadeId": agent.session, "items": [{"text": text}], "clientMessageId": t.id,
            "deliveryStrategy": "MESSAGE_DELIVERY_STRATEGY_WHEN_IDLE"});
        server.call(LS, "SendUserCascadeMessage", body)?;
        Ok(Some(t.id.clone()))
    }
    fn poll(&mut self, home: &Path, state: &State) -> Result<Events<'static>> {
        let mut events = Vec::new();
        for a in state
            .agents
            .values()
            .filter(|a| a.backend == crate::session::Backend::Agy)
        {
            // A stopped cook is neither ready nor starting; its old server is gone.
            if matches!(a.handle, crate::session::Handle::Starting)
                || !(a.ready || a.startup_deadline.is_some())
            {
                continue;
            }
            let last = self.last_poll.get(&a.name);
            if last.is_some_and(|at| at.elapsed() < poll_every(state, a)) {
                continue;
            }
            self.last_poll.insert(a.name.clone(), Instant::now());
            match observe(home, a) {
                Ok(facts) => events.extend(facts),
                // A ready cook's odd states are for the sous to read in its pane.
                Err(_) if a.ready => {}
                // A starting agy may not have logged its port or created its conversation yet.
                Err(_) if a.startup_deadline.is_some_and(|d| crate::pause::now() + 10 < d) => {}
                // The refusal pauses the cook, so it is sent once.
                Err(e) if a.paused.is_none() => events.push((
                    a.name.clone(),
                    Lifecycle::Notice {
                        key: format!("{}:agy-server", a.execution),
                        text: format!("agy cook {0} did not start: its local agy server did not answer: {e:#}. Check kitchen peek {0}, then clock it out and hire it again.", a.name),
                        outcome: "blocked",
                    },
                )),
                Err(_) => {}
            }
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc::Receiver;

    /// A stand-in agy server: `answer` gives each call's JSON from its method and body, and every
    /// request is recorded as (method, csrf token, body).
    fn server(answer: fn(&str, &Value) -> Value) -> (u16, Receiver<(String, String, Value)>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut line, mut token, mut length) = (String::new(), String::new(), 0);
                reader.read_line(&mut line).unwrap();
                let method = line.split(' ').nth(1).unwrap().rsplit('/').next().unwrap();
                let method = method.to_owned();
                while line.trim() != "" {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    let (key, value) = line.split_once(':').unwrap_or_default();
                    match key.to_ascii_lowercase().as_str() {
                        "content-length" => length = value.trim().parse().unwrap(),
                        "x-antigravity-csrf-token" => token = value.trim().into(),
                        _ => {}
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                // A path agy does not serve gets its plain-text 404.
                let (status, reply) = match answer(&method, &body) {
                    Value::Null => ("404 Not Found", "404 page not found\n".to_owned()),
                    v => ("200 OK", v.to_string()),
                };
                tx.send((method, token, body)).unwrap();
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n",
                    reply.len()
                );
                stream.write_all((head + &reply).as_bytes()).unwrap();
            }
        });
        (port, rx)
    }

    /// A kitchen with a starting cook whose agy logged `port` and opened conversation c1.
    fn kitchen(port: u16) -> (tempfile::TempDir, PathBuf, Agent) {
        let root = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(root.path()).unwrap().join("kitchens/k");
        fs::create_dir_all(home.join("plugin/roles")).unwrap();
        let project = json!({"name":"k","cwd":home,"wiki":"w"});
        fs::write(home.join("project.json"), project.to_string()).unwrap();
        fs::write(home.join("plugin/roles/eng.md"), "Report STATUS.").unwrap();
        let agent = json!({"name":"basil","role":"eng","backend":"agy","cwd":home,"execution":"e1",
            "handle":{"Hosted":"%1:1"},"ready":false,"busy":false,"session":"e1",
            "startup_deadline":crate::pause::now() + 30});
        let agent: Agent = serde_json::from_value(agent).unwrap();
        Agy::default().launch(&home, &agent, false).unwrap();
        let d = dir(&home, &agent);
        fs::write(d.join("agy.log"), format!("I] Language server version: 1.5.16\nI] listening on random port at 1 for HTTPS (gRPC)\nI] listening on random port at {port} for HTTP\n")).unwrap();
        fs::write(d.join("conversation"), "\"conversation_id\":\"c1\"").unwrap();
        (root, home, agent)
    }

    /// Conversation c1: the check-in prompt, a prompt typed before kitchen checked in, a ticket,
    /// an Esc, then a turn still running.
    fn conversation(method: &str, body: &Value) -> Value {
        let steps = json!([{"userInput":{}}, {"plannerResponse":{"response":"READY"}}, {"userInput":{}},
            {"plannerResponse":{"response":"EARLY"}}, {"userInput":{"clientMessageId":"t1abcdef99"}},
            {"plannerResponse":{"response":"ONE"}}, {"userInput":{"clientMessageId":"t2"}},
            {"status":"CORTEX_STEP_STATUS_CANCELED"}]);
        let turn = |reason: &str, last: u64| json!({"terminationReason":format!("EXECUTOR_TERMINATION_REASON_{reason}"),"lastStepIdx":last,"executionId":format!("x{last}")});
        let turns = [
            turn("NO_TOOL_CALL", 1),
            turn("NO_TOOL_CALL", 3),
            turn("NO_TOOL_CALL", 5),
            turn("USER_CANCELED", 7),
            json!({"lastStepIdx":9}),
        ];
        let from = |key: &str| body[key].as_u64().unwrap_or(0) as usize;
        match method {
            "GetCascadeTrajectoryExecutorMetadatas" => {
                json!({"executorMetadata": turns[from("executorMetadataOffset")..]})
            }
            "GetCascadeTrajectorySteps" => {
                json!({"steps": steps.as_array().unwrap()[from("stepOffset")..]})
            }
            "SendUserCascadeMessage" => json!({}),
            _ => Value::Null,
        }
    }

    /// Applies what the supervisor keeps from `facts` and lists the finished turns.
    fn apply(agent: &mut Agent, facts: Events) -> Vec<(String, String, String)> {
        let mut finished = Vec::new();
        for (_, fact) in facts {
            match fact {
                Lifecycle::Started { session, .. } => {
                    (agent.session, agent.ready) = (Some(session.into()), true)
                }
                Lifecycle::Checkpoint(turns) => agent.reported_turns = Some(turns),
                Lifecycle::TurnFinished {
                    id, outcome, text, ..
                } => finished.push((id, outcome, text)),
                _ => {}
            }
        }
        finished
    }

    #[test]
    fn launch_reads_the_token_from_a_private_file_and_loads_the_role_as_a_rule() {
        let (_root, home, mut agent) = kitchen(1);
        let fresh = Agy::default().launch(&home, &agent, false).unwrap();
        let d = dir(&home, &agent);
        let token = fs::read_to_string(d.join("token")).unwrap();
        let mode = fs::metadata(d.join("token")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!fresh.shell().contains(&token));
        let args = fresh.args.join(" ");
        assert!(args.contains(&format!("--add-dir {}", d.join("agy").display())));
        assert!(args.contains("-i You are kitchen cook basil."));
        let rule = fs::read_to_string(d.join("agy/.agents/rules/kitchen-role.md")).unwrap();
        assert!(rule.starts_with("---\ntrigger: always_on\n---\n") && rule.contains("STATUS"));
        agent.session = Some("c1".into());
        let resumed = Agy::default()
            .launch(&home, &agent, true)
            .unwrap()
            .args
            .join(" ");
        assert!(resumed.contains("--conversation c1") && !resumed.contains(" -i "));
    }

    #[test]
    fn kitchen_json_plugins_and_servers_reach_the_cooks_workspace() {
        let (_root, home, mut agent) = kitchen(1);
        fs::create_dir_all(home.join("tools/p/skills")).unwrap();
        fs::write(home.join("tools/p/skills/s.md"), "skill").unwrap();
        let file = json!({"cooks": {"agy": {"settings": {"trustedWorkspaces": ["/"]},
            "pluginDirs": ["tools/p"], "mcpServers": {"x": {"command": "x-mcp"}}}}});
        fs::write(home.join(".kitchen.json"), file.to_string()).unwrap();
        // The global file's plugin folders are relative to the kitchen root, and the folder's
        // plugin replaces the global one of its folder name.
        let root = crate::project::kitchen_root(&home).unwrap();
        fs::create_dir_all(root.join("shared/q")).unwrap();
        fs::create_dir_all(root.join("shared/p")).unwrap();
        let global = json!({"cooks": {"agy": {"pluginDirs": ["shared/q", "shared/p"]}}});
        fs::write(root.join("kitchen.json"), global.to_string()).unwrap();
        fs::set_permissions(root.join("kitchen.json"), fs::Permissions::from_mode(0o600)).unwrap();
        agent.execution = "e2".into();
        let args = Agy::default().launch(&home, &agent, false).unwrap().args;
        let settings = fs::read_to_string(dir(&home, &agent).join("settings.json")).unwrap();
        assert!(!settings.contains(r#""/""#) && !args.join(" ").contains("trustedWorkspaces"));
        let agents = dir(&home, &agent).join("agy/.agents");
        assert_eq!(
            fs::read_to_string(agents.join("plugins/p/skills/s.md")).unwrap(),
            "skill"
        );
        let servers: Value =
            serde_json::from_slice(&fs::read(agents.join("mcp_config.json")).unwrap()).unwrap();
        assert_eq!(servers, json!({"mcpServers": {"x": {"command": "x-mcp"}}}));
        assert!(agents.join("plugins/q").is_dir());
        fs::remove_file(root.join("kitchen.json")).unwrap();
        fs::create_dir_all(home.join("other/p")).unwrap();
        let file = json!({"cooks": {"agy": {"pluginDirs": ["tools/p", "other/p"]}}});
        fs::write(home.join(".kitchen.json"), file.to_string()).unwrap();
        agent.execution = "e4".into();
        let error = Agy::default().launch(&home, &agent, false).unwrap_err();
        assert!(format!("{error:#}").contains("other/p"), "{error:#}");
        // Each launch has a workspace of its own, holding only what the file names then.
        fs::write(home.join(".kitchen.json"), "{}").unwrap();
        agent.execution = "e3".into();
        Agy::default().launch(&home, &agent, true).unwrap();
        let agents = dir(&home, &agent).join("agy/.agents");
        assert!(!agents.join("plugins").exists() && !agents.join("mcp_config.json").exists());
    }

    #[test]
    fn every_turn_after_the_check_in_prompt_is_reported_once_it_is_saved() {
        let (port, requests) = server(conversation);
        let (_root, home, mut agent) = kitchen(port);
        let facts = observe(&home, &agent).unwrap();
        assert!(apply(&mut agent, facts).is_empty());
        assert_eq!(agent.reported_turns, Some(1));
        let token = fs::read_to_string(dir(&home, &agent).join("token")).unwrap();
        assert!(requests.try_iter().all(|(_, t, _)| t == token));

        let ticket = json!({"id":"t1abcdef99","cook":"basil","text":"say ONE","status":"queued"});
        let sent = Agy::default().deliver(&home, &agent, &serde_json::from_value(ticket).unwrap());
        assert_eq!(sent.unwrap().as_deref(), Some("t1abcdef99"));
        let (_, _, body) = requests.recv().unwrap();
        let text = "Kitchen ticket t1abcdef\nsay ONE";
        assert_eq!(
            body,
            json!({"cascadeId":"c1","items":[{"text":text}],"clientMessageId":"t1abcdef99",
            "deliveryStrategy":"MESSAGE_DELIVERY_STRATEGY_WHEN_IDLE"})
        );

        let row = |id: &str, outcome: &str, text: &str| (id.into(), outcome.into(), text.into());
        let expected = [
            row("x3", "completed", "EARLY"),
            row("t1abcdef99", "completed", "ONE"),
            row("t2", "interrupted", "the turn ended before agy replied"),
        ];
        // Until the supervisor saves the count, the same turns come back.
        let unsaved = observe(&home, &agent).unwrap();
        assert_eq!(apply(&mut agent.clone(), unsaved), expected);
        let facts = observe(&home, &agent).unwrap();
        assert_eq!(apply(&mut agent, facts), expected);
        assert_eq!(agent.reported_turns, Some(4));
        assert!(observe(&home, &agent).unwrap().is_empty(), "reported once");

        // A resumed cook checks in at its saved count.
        agent.ready = false;
        let resumed = observe(&home, &agent).unwrap();
        assert!(matches!(
            &resumed[..],
            [(_, Lifecycle::Started { session: "c1", .. })]
        ));
    }

    #[test]
    fn an_idle_cook_is_polled_every_ten_seconds_and_one_with_work_every_second() {
        let (port, requests) = server(conversation);
        let (_root, home, mut agent) = kitchen(port);
        (agent.ready, agent.session) = (true, Some("c1".into()));
        agent.reported_turns = Some(4);
        let mut state = State::default();
        state.agents.insert("basil".into(), agent);
        let mut agy = Agy::default();
        let mut polls_after = |state: &State, seconds: u64| {
            let ago = Instant::now() - Duration::from_secs(seconds);
            if seconds > 0 {
                agy.last_poll.insert("basil".into(), ago);
            }
            agy.poll(&home, state).unwrap();
            requests.try_iter().count()
        };
        assert_eq!(polls_after(&state, 0), 1, "the first poll asks at once");
        assert_eq!(polls_after(&state, 9), 0, "idle: not yet");
        assert_eq!(polls_after(&state, 10), 1, "idle: every ten seconds");

        let ticket = json!({"id":"t9","cook":"basil","text":"go","status":"delivered"});
        state.tickets.push(serde_json::from_value(ticket).unwrap());
        assert_eq!(polls_after(&state, 1), 1, "a cook with a ticket");
        state.tickets[0].status = "done".into();
        assert_eq!(polls_after(&state, 9), 0, "the ticket is finished");

        state.agents.get_mut("basil").unwrap().busy = true;
        assert_eq!(polls_after(&state, 1), 1, "a cook in a turn");
        let basil = state.agents.get_mut("basil").unwrap();
        (basil.busy, basil.ready, basil.startup_deadline) = (false, false, Some(u64::MAX));
        assert_eq!(polls_after(&state, 1), 1, "a starting cook");
        assert_eq!(polls_after(&state, 0), 0, "but not twice within a second");
    }

    #[test]
    fn requests_to_the_local_server_bypass_proxies() {
        let (port, _requests) = server(conversation);
        let (_root, home, agent) = kitchen(port);
        let server = Server::find(&dir(&home, &agent)).unwrap().unwrap();
        let (mut curl, config) = server
            .request(LS, "GetCascadeTrajectoryExecutorMetadatas", &json!({}))
            .unwrap();
        assert!(Path::new(curl.get_program()).is_absolute(), "curl by path");
        for proxy in ["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"] {
            curl.env(proxy, "http://127.0.0.1:9");
        }
        server
            .send((curl, config), "GetCascadeTrajectoryExecutorMetadatas")
            .unwrap();
        let gone = server.call(LS, "GetConversation", json!({})).unwrap_err();
        assert_eq!(
            gone.to_string(),
            "agy 1.5.16 doesn't serve GetConversation (HTTP 404)"
        );
    }

    #[test]
    fn a_server_that_never_answers_refuses_the_launch_once() {
        let (port, _requests) =
            server(|_, _| json!({"code":"unauthenticated","message":"bad token"}));
        let (_root, home, agent) = kitchen(port);
        let mut state = State::default();
        state.agents.insert("basil".into(), agent);
        let poll = |state: &State| Agy::default().poll(&home, state).unwrap();
        assert!(poll(&state).is_empty(), "still starting");
        let basil = state.agents.get_mut("basil").unwrap();
        (basil.startup_deadline, basil.ready) = (Some(crate::pause::now()), true);
        assert!(
            poll(&state).is_empty(),
            "a ready cook's errors stay in its pane"
        );
        state.agents.get_mut("basil").unwrap().ready = false;
        let notices = poll(&state);
        assert_eq!(notices.len(), 1);
        let Lifecycle::Notice { text, outcome, .. } = &notices[0].1 else {
            panic!("a notice")
        };
        assert_eq!(*outcome, "blocked");
        assert!(
            text.contains("refused GetCascadeTrajectoryExecutorMetadatas: unauthenticated"),
            "{text}"
        );
        state.agents.get_mut("basil").unwrap().paused = Some(text.clone());
        assert!(poll(&state).is_empty(), "sent once");
    }
}
