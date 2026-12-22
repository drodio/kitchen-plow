use crate::{
    platform,
    session::{self, Adapter, Events, Launch, Lifecycle},
    settings::Permissions,
    state::{Agent, State, Ticket},
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    collections::{HashSet, VecDeque},
    env,
    io::ErrorKind,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
use tungstenite::{Error, Message};

/// An error Codex answered a request with: its message for people, and the error object.
#[derive(Debug)]
struct Refusal(String, Value);
impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Refusal {}

pub struct Client {
    socket: platform::CodexSocket,
    sequence: u64,
    events: VecDeque<Value>,
    /// The cooks hired with a tier shorthand whose threads are on the tier's newest model, as
    /// looked up when the thread started, resumed or last took a ticket on this connection.
    current: HashSet<String>,
}
impl Client {
    pub fn connect() -> Result<Self> {
        let path = control_socket()?;
        if !path.exists() {
            let mut start = Command::new("codex");
            // The daemon serves every kitchen, so it takes no supervisor's kitchen either.
            for name in session::inherited_vars() {
                start.env_remove(name);
            }
            start.env_remove("KITCHEN_INSTANCE");
            let output = start
                .args(["app-server", "daemon", "start"])
                .output()
                .context("Codex is not installed; install it and sign in first")?;
            if !output.status.success() {
                bail!(
                    "cannot start Codex's shared daemon: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
        Self::connect_at(&path)
            .with_context(|| format!("could not connect to Codex at {}", path.display()))
    }
    fn connect_at(path: &Path) -> Result<Self> {
        loop {
            match Self::connect_once(path) {
                Err(error)
                    if error.chain().any(|cause| {
                        cause
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == ErrorKind::Interrupted)
                    }) =>
                {
                    continue;
                }
                result => return result,
            }
        }
    }
    fn connect_once(path: &Path) -> Result<Self> {
        let mut client = Self {
            socket: platform::codex_socket(path)?,
            sequence: 0,
            events: VecDeque::new(),
            current: HashSet::new(),
        };
        client.request("initialize", json!({"clientInfo":{"name":"kitchen","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}}))?;
        client.socket.send(Message::Text(
            json!({"method":"initialized","params":{}})
                .to_string()
                .into(),
        ))?;
        Ok(client)
    }
    pub fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.socket.get_mut().set_nonblocking(false)?;
        let result = (|| {
            self.sequence += 1;
            let id = self.sequence;
            self.socket.send(Message::Text(
                json!({"id":id,"method":method,"params":params})
                    .to_string()
                    .into(),
            ))?;
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if Instant::now() >= deadline {
                    bail!("Codex {method} timed out; outcome is unknown");
                }
                let Some(value) = self.receive()? else {
                    continue;
                };
                if value["id"] == id && value.get("method").is_none() {
                    if let Some(error) = value.get("error") {
                        // Codex's message and data can quote config values, which may be secrets.
                        let error = match method {
                            "thread/start" | "thread/resume" => json!({"code": error["code"],
                                "message": "request refused"}),
                            _ => error.clone(),
                        };
                        return Err(Refusal(format!("Codex {method}: {error}"), error).into());
                    }
                    return Ok(value["result"].clone());
                }
                self.events.push_back(value);
            }
        })();
        self.socket.get_mut().set_nonblocking(true)?;
        result
    }
    fn receive(&mut self) -> Result<Option<Value>> {
        match self.socket.read() {
            Ok(Message::Text(text)) => Ok(Some(serde_json::from_str(&text)?)),
            Ok(Message::Close(_)) => bail!("Codex control socket closed"),
            Ok(_) => Ok(None),
            Err(Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
            {
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }
    pub fn poll(&mut self) -> Result<Option<Value>> {
        if let Some(event) = self.events.pop_front() {
            return Ok(Some(event));
        }
        self.receive()
    }
    pub fn start_thread(&mut self, agent: &Agent, environment: Value) -> Result<String> {
        let model = tier(agent).map(|t| self.newest_model(t)).transpose()?;
        let mut params = json!({"cwd":agent.cwd,"ephemeral":false,"config":environment});
        if let Some(id) = &model {
            params["model"] = json!(id);
        }
        for (key, value) in thread_access(agent.permissions) {
            params[key] = value;
        }
        let response = self.request("thread/start", params)?;
        let thread = response["thread"]["id"]
            .as_str()
            .context("Codex returned no thread id")?;
        if model.is_some() {
            self.current.insert(agent.name.clone());
        }
        Ok(thread.into())
    }
    /// Moves a tier cook's thread to its tier's newest model unless it is already there on this
    /// connection, so one whose last lookup failed is looked up again and a catalog that
    /// recovers serves it.
    fn follow_tier(&mut self, agent: &Agent) -> Result<()> {
        let Some(tier) = tier(agent) else {
            return Ok(());
        };
        if self.current.contains(&agent.name) {
            return Ok(());
        }
        let id = self.newest_model(tier)?;
        // Settings, unlike thread/resume, reach a window that already has the thread open.
        let params = json!({"threadId": agent.session, "model": id});
        self.request("thread/settings/update", params)?;
        self.current.insert(agent.name.clone());
        Ok(())
    }
    /// The listed model with the highest version in `tier`: gpt-6.2-sol over gpt-6.1-sol and
    /// gpt-6-sol, whatever order Codex lists them in.
    pub fn newest_model(&mut self, tier: &str) -> Result<String> {
        let mut ids = Vec::new();
        let mut cursor = Value::Null;
        loop {
            let page = self.request(
                "model/list",
                json!({"cursor": cursor, "includeHidden": false}),
            )?;
            let listed = page["data"].as_array().into_iter().flatten();
            ids.extend(listed.filter_map(|m| m["id"].as_str().map(String::from)));
            cursor = page["nextCursor"].clone();
            if cursor.is_null() {
                break;
            }
        }
        let suffix = format!("-{tier}");
        ids.into_iter()
            .filter_map(|id| {
                let version = id.strip_prefix("gpt-")?.strip_suffix(&suffix)?;
                let version: Vec<u64> = version
                    .split('.')
                    .map(|n| n.parse().ok())
                    .collect::<Option<_>>()?;
                Some((version, id))
            })
            .max()
            .map(|(_, id)| id)
            .with_context(|| {
                format!("Codex lists no {tier} model. To choose a model explicitly, pass its ID to kitchen hire --model.")
            })
    }
    /// `writable` adds folders outside the agent's cwd that the sandbox lets it write.
    pub fn start_turn(
        &mut self,
        agent: &Agent,
        text: &str,
        writable: &[std::path::PathBuf],
    ) -> Result<String> {
        self.follow_tier(agent)?;
        let mut params = json!({
            "threadId": agent.session,
            "input": [{"type": "text", "text": text}],
            // A turn with no model runs on the thread's, which a tier cook's thread already has.
            "model": if tier(agent).is_some() { None } else { agent.model.as_deref() },
            "effort": agent.effort,
        });
        for (key, value) in turn_access(agent.permissions, writable) {
            params[key] = value;
        }
        let response = self.request("turn/start", params)?;
        Ok(response["turn"]["id"]
            .as_str()
            .context("Codex returned no turn id")?
            .into())
    }
    /// Resumes a thread and moves a tier cook to its tier's newest model. A failed lookup or
    /// settings update keeps the conversation; the cook's next ticket tries both again.
    pub fn resume(&mut self, agent: &Agent, home: &Path) -> Result<()> {
        let mut params = json!({
            "threadId": agent.session,
            "excludeTurns": true,
            "config": environment(home, agent)?,
        });
        // A thread the server reloads would otherwise take the user's defaults for turns typed
        // in its window.
        for (key, value) in thread_access(agent.permissions) {
            params[key] = value;
        }
        self.request("thread/resume", params)?;
        self.current.remove(&agent.name);
        let _ = self.follow_tier(agent);
        Ok(())
    }
    pub fn prepare_ui_resume(&mut self, agent: &Agent) -> Result<()> {
        let thread = self.request(
            "thread/read",
            json!({"threadId":agent.session,"includeTurns":false}),
        )?;
        if thread["readState"]["firstUnread"].is_null() {
            let revision = thread["readState"]["revision"]
                .as_str()
                .context("Codex returned no read-state revision")?;
            // A read thread emits no new check-in when its UI opens unless it is first marked unread.
            self.request("thread/readState/update", json!({"threadId":agent.session,"expectedRevision":revision,"operation":{"type":"unread"}}))?;
        }
        Ok(())
    }
    pub fn turn(&mut self, thread: &str, id: &str) -> Result<Value> {
        Ok(self.turns_through(thread, id)?.pop().unwrap())
    }
    fn turns_through(&mut self, thread: &str, marker: &str) -> Result<Vec<Value>> {
        let mut cursor = Value::Null;
        let mut turns = Vec::new();
        loop {
            let page = self.request("thread/turns/list", json!({"threadId":thread,"cursor":cursor,"itemsView":"full","sortDirection":"desc","limit":50}))?;
            for turn in page["data"].as_array().context("Codex returned no turns")? {
                turns.push(turn.clone());
                if turn["id"].as_str() == Some(marker) {
                    return Ok(turns);
                }
            }
            cursor = page["nextCursor"].clone();
            if cursor.is_null() {
                bail!("Codex no longer has observed turn {marker}");
            }
        }
    }
    pub fn interrupt(&mut self, agent: &Agent) -> Result<()> {
        if let Some(turn) = &agent.prompt {
            self.request(
                "turn/interrupt",
                json!({"threadId":agent.session,"turnId":turn}),
            )?;
        }
        Ok(())
    }
}
/// Approval and sandbox fields for `thread/start` and `thread/resume`.
fn thread_access(permissions: Permissions) -> Vec<(&'static str, Value)> {
    match permissions {
        Permissions::Auto => vec![
            ("approvalPolicy", json!("on-request")),
            ("approvalsReviewer", json!("auto_review")),
            ("sandbox", json!("workspace-write")),
        ],
        Permissions::Yolo => vec![
            ("approvalPolicy", json!("never")),
            ("sandbox", json!("danger-full-access")),
        ],
    }
}
/// Approval and sandbox fields for `turn/start`; `writable` only matters inside the sandbox.
fn turn_access(
    permissions: Permissions,
    writable: &[std::path::PathBuf],
) -> Vec<(&'static str, Value)> {
    match permissions {
        Permissions::Auto => vec![
            ("approvalPolicy", json!("on-request")),
            ("approvalsReviewer", json!("auto_review")),
            (
                "sandboxPolicy",
                json!({"type": "workspaceWrite", "networkAccess": false, "writableRoots": writable}),
            ),
        ],
        Permissions::Yolo => vec![
            ("approvalPolicy", json!("never")),
            ("sandboxPolicy", json!({"type": "dangerFullAccess"})),
        ],
    }
}
pub fn check_login() -> Result<()> {
    #[cfg(feature = "test-host")]
    if env::var_os("KITCHEN_TEST_CODEX_SOCKET").is_some() {
        return Ok(());
    }
    let output = Command::new("codex")
        .args(["login", "status"])
        .output()
        .context("Codex is not installed; install it and sign in first")?;
    if !output.status.success() {
        bail!("Codex is not logged in; sign in before hiring a Codex cook");
    }
    Ok(())
}
pub fn environment(home: &Path, agent: &Agent) -> Result<Value> {
    let vars = session::environment(home, &agent.name, &agent.execution)?;
    let mut vars: std::collections::BTreeMap<_, _> = vars
        .into_iter()
        .filter(|(k, _)| !k.starts_with("KITCHEN_TEST_"))
        .collect();
    let path = Command::new(crate::platform::program("bash")?)
        .args(["-lc", "printf %s \"$PATH\""])
        .output()?;
    if !path.status.success() {
        bail!("cannot read PATH from the login shell");
    }
    vars.insert(
        "PATH".into(),
        format!(
            "{}:{}",
            home.join("bin").display(),
            String::from_utf8(path.stdout)?
        ),
    );
    // Commands take the shared daemon's environment, which may be that of the terminal that
    // started it. Kitchen's own settings go over the hire's kitchen.json overlay.
    let mut config = agent.overlay.clone();
    crate::kitchen_json::merge(
        &mut config,
        json!({
            "shell_environment_policy.set": vars,
            "shell_environment_policy.exclude": ["REX_*", "OSC7577_*", "TERM_PROGRAM*"],
        }),
    );
    Ok(config)
}
/// The cooks.codex block of the kitchen.json files as thread config, read once at hire.
fn overlay(home: &Path) -> Result<Value> {
    let overlay = crate::kitchen_json::read(home)?.cooks.codex;
    // A server may come from either file.
    let (global, folder) = crate::kitchen_json::paths(home)?;
    let files = format!("{} or {}", folder.display(), global.display());
    let user: toml::Table = std::fs::read_to_string(codex_home()?.join("config.toml"))
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or_default();
    let mut config = Value::Object(overlay.config);
    for (name, mut server) in overlay.mcp_servers {
        // A dot would make the name a path into another of Codex's servers.
        if name.contains('.') {
            bail!("{files}: cooks.codex.mcpServers.{name}: server names can't contain dots");
        }
        // Codex merges a same-name server with the user's, which would keep its credentials.
        if user.get("mcp_servers").and_then(|s| s.get(&name)).is_some() {
            bail!(
                "{files}: cooks.codex.mcpServers.{name} is also a server in your Codex config; rename it"
            );
        }
        // Codex reads a server's headers from `http_headers` and ignores `headers`.
        if let Some(server) = server.as_object_mut()
            && let Some(headers) = server.remove("headers")
        {
            server.insert("http_headers".into(), headers);
        }
        config[format!("mcp_servers.{name}")] = server;
    }
    Ok(config)
}
fn codex_home() -> Result<std::path::PathBuf> {
    Ok(match env::var_os("CODEX_HOME") {
        Some(home) => home.into(),
        None => {
            std::path::PathBuf::from(env::var_os("HOME").context("HOME is not set")?).join(".codex")
        }
    })
}
/// Where Codex's shared daemon listens.
fn control_socket() -> Result<std::path::PathBuf> {
    #[cfg(feature = "test-host")]
    if let Some(path) = env::var_os("KITCHEN_TEST_CODEX_SOCKET") {
        return Ok(path.into());
    }
    Ok(codex_home()?.join("app-server-control/app-server-control.sock"))
}
fn launch(home: &Path, agent: &Agent) -> Result<Launch> {
    std::fs::create_dir_all(home.join("agents").join(&agent.execution))?;
    let program = String::from("codex");
    #[cfg(feature = "test-host")]
    let program = env::var("KITCHEN_TEST_AGENT").unwrap_or(program);
    Ok(Launch {
        program,
        args: vec![
            "resume".into(),
            agent.session.clone().context("missing Codex thread id")?,
            // Codex's startup menu for a newer version would hold the cook until someone answers it.
            "-c".into(),
            "check_for_update_on_startup=false".into(),
            // With that setting alone the window starts a private server, where kitchen never sees
            // it open the thread.
            "--remote".into(),
            format!("unix://{}", control_socket()?.display()),
        ],
        cwd: agent.cwd.clone(),
        env: session::environment(home, &agent.name, &agent.execution)?,
    })
}
pub fn report(turn: &Value) -> (String, bool) {
    let items = turn["items"].as_array();
    let text = items
        .and_then(|items| {
            items
                .iter()
                .rev()
                .find(|i| i["type"] == "agentMessage" && i["phase"] == "final_answer")
        })
        .or_else(|| {
            items.and_then(|items| items.iter().rev().find(|i| i["type"] == "agentMessage"))
        })
        .and_then(|item| item["text"].as_str())
        .unwrap_or("turn ended without a final report");
    let report = if turn["error"].is_null() {
        text.into()
    } else {
        format!("{text}\nCodex error: {}", turn["error"])
    };
    (report, text == "SILENT")
}
/// The kitchen fact for a finished Codex turn; only a clean completion can be silent.
pub fn finished(turn: &Value) -> Option<Lifecycle<'static>> {
    let outcome = turn["status"].as_str().unwrap_or("interrupted");
    let (text, silent) = report(turn);
    Some(Lifecycle::TurnFinished {
        id: turn["id"].as_str()?.into(),
        outcome: outcome.into(),
        silent: silent && outcome == "completed" && turn["error"].is_null(),
        text,
    })
}

#[derive(Default)]
pub struct Runtime {
    client: Option<Client>,
    last_connect: Option<Instant>,
    /// Facts found while reconnecting, held until the next poll hands them to the supervisor,
    /// each with the execution it was found for.
    pending: Vec<(String, (String, Lifecycle<'static>))>,
}
impl Runtime {
    #[cfg(test)]
    pub fn for_test(path: &Path) -> Self {
        Self {
            client: Some(Client::connect_at(path).unwrap()),
            last_connect: None,
            pending: Vec::new(),
        }
    }

    pub fn client(&mut self) -> Result<&mut Client> {
        self.client
            .as_mut()
            .context("Codex control socket unavailable; try again after reconnect")
    }
    pub fn interrupt(&mut self, agent: &Agent) -> Vec<String> {
        let mut warnings = Vec::new();
        if agent.backend == session::Backend::Codex
            && let Some(turn) = &agent.prompt
            && let Err(error) = self.client().and_then(|c| c.interrupt(agent))
        {
            warnings.push(format!(
                        "{}: turn/interrupt failed for thread {} turn {turn}: {error:#}. Remote turn may still be running.",
                        agent.name, agent.session.as_deref().unwrap_or("unknown")
                    ));
        }
        warnings
    }
    fn start_role(&mut self, home: &Path, agent: &Agent) -> Result<String> {
        let name = format!("[{}/{}]", crate::project::read(home)?.name, agent.name);
        self.client()?.request(
            "thread/name/set",
            json!({"threadId": agent.session, "name": name}),
        )?;
        let role = role(home, &agent.role)?;
        let dirs = session::shared_dirs(home)?;
        self.client()?.start_turn(agent, &role, &dirs)
    }
    pub fn retire(&mut self, agent: &Agent) -> Vec<String> {
        let mut warnings = self.interrupt(agent);
        if agent.backend == session::Backend::Codex
            && let Err(error) = self
                .client()
                .and_then(|c| c.request("thread/archive", json!({"threadId":agent.session})))
        {
            // An earlier close archived the thread before it could record that, so no turn of it
            // can still run.
            if error
                .downcast_ref::<Refusal>()
                .is_some_and(|Refusal(_, error)| {
                    error["code"].as_i64() == Some(-32600)
                        && error["message"]
                            .as_str()
                            .is_some_and(|m| m.starts_with("no rollout found for thread id"))
                })
            {
                return Vec::new();
            }
            warnings.push(format!(
                "{}: thread/archive failed for thread {}: {error:#}",
                agent.name,
                agent.session.as_deref().unwrap_or("unknown")
            ));
        }
        warnings
    }
    fn connect(&mut self, home: &Path, state: &State) -> Result<()> {
        if self.client.is_some() {
            return Ok(());
        }
        self.last_connect = Some(Instant::now());
        self.client = Some(Client::connect()?);
        self.reconcile(home, state)
    }
    #[cfg(test)]
    pub fn reconnect_for_test(&mut self, path: &Path, home: &Path, state: &State) -> Result<()> {
        self.client = Some(Client::connect_at(path)?);
        self.reconcile(home, state)
    }
    /// Checks each saved Codex conversation against the server after a (re)connect.
    fn reconcile(&mut self, home: &Path, state: &State) -> Result<()> {
        let mut events = Vec::new();
        for agent in state
            .agents
            .values()
            .filter(|a| a.backend == session::Backend::Codex)
        {
            let mut emit = |fact| {
                events.push((agent.execution.clone(), (agent.name.clone(), fact)));
            };
            let thread = agent
                .session
                .as_deref()
                .context("missing Codex thread id")?;
            if let Err(error) = self.client()?.resume(agent, home) {
                emit(self.failed(agent, format!("cannot reconcile Codex thread: {error:#}")));
                continue;
            }
            emit(Lifecycle::Ready(true));
            if let Some(id) = &agent.prompt {
                match self.client()?.turn(thread, id) {
                    Ok(turn) if turn["status"] != "inProgress" => {
                        if let Some(fact) = finished(&turn) {
                            emit(fact);
                        }
                    }
                    Ok(_) => {}
                    Err(error) => emit(self.failed(
                        agent,
                        format!("Codex turn outcome could not be confirmed: {error:#}"),
                    )),
                }
            } else if matches!(agent.handle, session::Handle::Starting) && !agent.imported {
                emit(self.failed(
                    agent,
                    "Codex role start was interrupted before its turn id was saved".into(),
                ));
            }
            // A released turn has no ticket left, so only an end it reached is reported.
            if let Some(id) = &agent.released
                && let Ok(turn) = self.client()?.turn(thread, id)
                && turn["status"] != "inProgress"
                && let Some(fact) = finished(&turn)
            {
                emit(fact);
            }
            let Some(marker) = agent.last_observed_turn.as_deref() else {
                continue;
            };
            match self.client()?.turns_through(thread, marker) {
                Ok(turns) => {
                    for turn in turns.into_iter().rev().skip(1) {
                        let Some(id) = turn["id"].as_str() else {
                            continue;
                        };
                        if Some(id) == agent.prompt.as_deref()
                            || Some(id) == agent.released.as_deref()
                        {
                            continue;
                        }
                        emit(Lifecycle::TurnStarted(id.into()));
                        if turn["status"] != "inProgress"
                            && let Some(fact) = finished(&turn)
                        {
                            emit(fact);
                        }
                    }
                }
                Err(error) => emit(Lifecycle::Notice {
                    outcome: "warning",
                    key: format!("{}:turn-history", agent.execution),
                    text: format!("Could not reconcile later Codex turns: {error:#}"),
                }),
            }
        }
        self.pending.extend(events);
        Ok(())
    }
    pub fn failed(&mut self, agent: &Agent, text: String) -> Lifecycle<'static> {
        let interrupted = self.client().and_then(|c| c.interrupt(agent));
        let text = match &interrupted {
            Ok(()) => text,
            Err(error) => format!(
                "{text}\nTurn interrupt failed: {error:#}. The saved turn is retained for clock-out."
            ),
        };
        Lifecycle::RecoveryFailed {
            text: format!(
                "{text}\nClock out and rehire {} to continue; the turn was not resent.",
                agent.name
            ),
            interrupted: interrupted.is_ok(),
        }
    }
    /// Queued reconnect facts for agents still on the execution they were found for. An agent
    /// hired over a stopped one reuses its name, so a fact about the old conversation is dropped.
    fn take_pending(&mut self, state: &State) -> Events<'static> {
        std::mem::take(&mut self.pending)
            .into_iter()
            .filter(|(execution, (name, _))| {
                state
                    .agents
                    .get(name)
                    .is_some_and(|a| a.execution == *execution)
            })
            .map(|(_, event)| event)
            .collect()
    }
    fn tick(&mut self, home: &Path, state: &State) -> Result<Events<'static>> {
        if !state
            .agents
            .values()
            .any(|a| a.backend == session::Backend::Codex)
        {
            // An idle connection could outlive a daemon restart, so the next hire connects anew.
            self.client = None;
        } else if self.client.is_none()
            && self
                .last_connect
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(3))
            && let Err(e) = self.connect(home, state)
        {
            eprintln!("Codex reconnect: {e:#}");
        }
        let mut events = self.take_pending(state);
        loop {
            let event = match self.client.as_mut().map(Client::poll) {
                Some(Ok(Some(event))) => event,
                Some(Err(error)) => {
                    eprintln!("Codex disconnected: {error:#}");
                    self.client = None;
                    events.extend(
                        state
                            .agents
                            .values()
                            .filter(|a| a.backend == session::Backend::Codex)
                            .map(|a| (a.name.clone(), Lifecycle::Ready(false))),
                    );
                    break;
                }
                _ => break,
            };
            let p = &event["params"];
            let thread = p["threadId"].as_str().or(p["conversationId"].as_str());
            let name = state
                .agents
                .values()
                .find(|a| a.backend == session::Backend::Codex && a.session.as_deref() == thread)
                .map(|a| a.name.clone());
            // Server requests are not notifications; a person must answer in the native UI.
            if event.get("id").is_some() && event["method"].is_string() {
                let cook = name.as_deref().unwrap_or("sous");
                let text = format!(
                    "Codex blocked, needs approval: {} (request {}). Inspect with kitchen attach {cook}; resolve the request there.",
                    event["method"], event["id"]
                );
                let fact = if name.is_some() {
                    Lifecycle::Approval {
                        id: event["id"].to_string(),
                        text,
                    }
                } else {
                    Lifecycle::Notice {
                        key: format!("codex-request:{}", event["id"]),
                        text,
                        outcome: "blocked",
                    }
                };
                events.push((cook.into(), fact));
                continue;
            }
            let Some(name) = name else {
                continue;
            };
            let kind = match event["method"].as_str().unwrap_or("") {
                "thread/readState/changed" if p["readState"]["firstUnread"].is_null() => {
                    Lifecycle::UiRead
                }
                "turn/started" => {
                    let Some(id) = p["turn"]["id"].as_str() else {
                        continue;
                    };
                    Lifecycle::TurnStarted(id.into())
                }
                "turn/completed" => {
                    let mut turn = p["turn"].clone();
                    if turn["items"]
                        .as_array()
                        .is_none_or(|items| items.is_empty())
                    {
                        turn = self.client()?.turn(
                            thread.unwrap(),
                            turn["id"]
                                .as_str()
                                .context("Codex completion has no turn id")?,
                        )?;
                    }
                    let Some(fact) = finished(&turn) else {
                        continue;
                    };
                    fact
                }
                "thread/tokenUsage/updated" => {
                    let usage = &p["tokenUsage"];
                    let Some(input) = usage["last"]["inputTokens"].as_u64() else {
                        continue;
                    };
                    let max = usage["modelContextWindow"].as_u64();
                    Lifecycle::Context(crate::context::Usage {
                        input: Some(input),
                        max,
                        percent: max
                            .filter(|m| *m > 0)
                            .map(|m| (input.saturating_mul(100) / m) as f64),
                        rate_limits: None,
                    })
                }
                _ => continue,
            };
            events.push((name, kind));
        }
        Ok(events)
    }
}

impl Adapter for Runtime {
    fn hire(&mut self, home: &Path, state: &State, agent: &mut Agent) -> Result<Option<Launch>> {
        if agent.name == "sous" {
            bail!("the sous must use Claude");
        }
        check_login()?;
        if agent.overlay.is_null() {
            agent.overlay = overlay(home)?;
        }
        self.connect(home, state)?;
        let environment = environment(home, agent)?;
        agent.session = Some(self.client()?.start_thread(agent, environment)?);
        Ok(None)
    }
    fn bootstrap(&mut self, home: &Path, agent: &Agent) -> Result<String> {
        let started = self.start_role(home, agent);
        // A thread whose role turn Codex refused runs nothing, so it is archived, not left behind.
        if started
            .as_ref()
            .is_err_and(|e| e.downcast_ref::<Refusal>().is_some())
        {
            self.retire(agent);
        }
        started
    }
    fn reopen(&mut self, home: &Path, state: &State, agent: &Agent) -> Result<()> {
        self.connect(home, state)?;
        self.client()?.resume(agent, home)
    }
    fn launch(&mut self, home: &Path, agent: &Agent, resume: bool) -> Result<Launch> {
        if resume {
            self.client()?.prepare_ui_resume(agent)?;
        }
        launch(home, agent)
    }
    fn turns_outlive_ui(&self) -> bool {
        true
    }
    fn accepts_tickets(&self, _: &Agent) -> bool {
        true
    }
    fn deliver(&mut self, home: &Path, agent: &Agent, t: &Ticket) -> Result<Option<String>> {
        let dirs = session::shared_dirs(home)?;
        let text = format!("Kitchen ticket {}\n{}", t.id, t.text);
        self.client()?.start_turn(agent, &text, &dirs).map(Some)
    }
    fn poll(&mut self, home: &Path, state: &State) -> Result<Events<'static>> {
        self.tick(home, state)
    }
}

/// Codex model shorthands, each naming a tier whose newest listed model a cook runs on.
pub const TIERS: [&str; 3] = ["sol", "luna", "astra"];
fn tier(agent: &Agent) -> Option<&str> {
    agent.model.as_deref().filter(|m| TIERS.contains(m))
}

fn role(home: &Path, role: &str) -> Result<String> {
    let role = std::fs::read_to_string(session::role_prompt_path(home, role))?;
    Ok(format!(
        "{role}\nWhen a sandbox restriction blocks work required by your ticket (network or writing outside the folder), request the native permission escalation with a concrete justification; do not report failure without requesting it. Acknowledge these standing instructions briefly, then wait for your first ticket. Do no work yet."
    ))
}
