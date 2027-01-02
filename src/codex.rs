use crate::{
    attempt::EndedBy,
    platform,
    session::{self, Adapter, Events, Launch, Lifecycle},
    settings::Permissions,
    state::{Agent, State, Ticket},
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    env,
    io::ErrorKind,
    path::{Path, PathBuf},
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
/// Whether Codex turned a request down, or was never asked, so what was wanted did not start.
pub fn refused(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Refusal>().is_some()
}

/// Whether Codex refused an invalid request with a message that starts with `message`.
fn refused_as(error: &anyhow::Error, message: &str) -> bool {
    error
        .downcast_ref::<Refusal>()
        .is_some_and(|Refusal(_, error)| {
            error["code"].as_i64() == Some(-32600)
                && error["message"]
                    .as_str()
                    .is_some_and(|m| m.starts_with(message))
        })
}

/// When to stop waiting for Codex while stopping agents, all those of one request together, so the
/// command that asked for it still gets its answer.
pub fn stop_by() -> Instant {
    Instant::now() + Duration::from_secs(12)
}

/// How long a turn of the sous's may stay unanswered before kitchen connects anew.
fn unanswered() -> Duration {
    #[cfg(feature = "test-host")]
    if let Some(wait) = std::env::var("KITCHEN_TEST_CODEX_UNANSWERED_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        return Duration::from_millis(wait);
    }
    Duration::from_secs(60)
}

pub struct Client {
    home: PathBuf,
    socket: platform::CodexSocket,
    sequence: u64,
    /// A turn of the sous's that timed out and is still unanswered. Codex may start it yet.
    owed: Option<(u64, Instant)>,
    events: VecDeque<Value>,
    /// The cooks hired with a tier shorthand whose threads are on the tier's newest model, as
    /// looked up when the thread started, resumed or last took a ticket on this connection.
    current: HashSet<String>,
}
impl Client {
    pub fn connect(home: &Path, named: bool) -> Result<Self> {
        let path = home.join("app-server-control/app-server-control.sock");
        #[cfg(feature = "test-host")]
        let path = if named {
            path
        } else {
            env::var_os("KITCHEN_TEST_CODEX_SOCKET")
                .map(PathBuf::from)
                .unwrap_or(path)
        };
        if !path.exists() {
            let mut start = command(home, named);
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
                // Its output may quote the account's configuration, so name the command instead.
                bail!(
                    "cannot start Codex's app-server daemon ({}); to see why, run: CODEX_HOME='{}' codex app-server daemon start",
                    output.status,
                    home.display()
                );
            }
        }
        Self::connect_at(&path, home)
            .with_context(|| format!("could not connect to Codex at {}", path.display()))
    }
    fn connect_at(path: &Path, home: &Path) -> Result<Self> {
        loop {
            match Self::connect_once(path, home) {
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
    fn connect_once(path: &Path, home: &Path) -> Result<Self> {
        let mut client = Self {
            home: home.to_path_buf(),
            socket: platform::codex_socket(path)?,
            sequence: 0,
            owed: None,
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
        self.request_by(method, params, Instant::now() + Duration::from_secs(10))
    }
    /// Sends the request even when `deadline` has passed: Codex may still do it.
    fn request_by(&mut self, method: &str, params: Value, deadline: Instant) -> Result<Value> {
        let deadline = deadline.min(Instant::now() + Duration::from_secs(10));
        self.socket.get_mut().set_nonblocking(false)?;
        let result = (|| {
            self.sequence += 1;
            let id = self.sequence;
            self.socket.send(Message::Text(
                json!({"id":id,"method":method,"params":params})
                    .to_string()
                    .into(),
            ))?;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    bail!("Codex {method} timed out; outcome is unknown");
                }
                self.socket.get_mut().set_read_timeout(Some(left))?;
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
            Ok(Message::Text(text)) => {
                let value: Value = serde_json::from_str(&text)?;
                if self.owed.is_some_and(|(id, _)| value["id"] == id)
                    && value.get("method").is_none()
                {
                    self.owed = None;
                }
                Ok(Some(value))
            }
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
        let event = self.receive()?;
        if event.is_none()
            && self
                .owed
                .is_some_and(|(_, since)| since.elapsed() >= unanswered())
        {
            bail!("a turn was never answered");
        }
        Ok(event)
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
    /// Whether Codex says that `provider` is neither built in nor in its own config. An agent's
    /// window asks the same when it opens, and closes at once on that answer. Any other
    /// error, as from a Codex that doesn't know the request, says nothing about the provider.
    fn lacks_provider(&mut self, provider: &str) -> bool {
        let params = json!({"modelProvider": provider});
        self.request("account/gatewayOAuth/read", params)
            .is_err_and(|e| {
                e.downcast_ref::<Refusal>()
                    .is_some_and(|Refusal(_, error)| {
                        error["data"]["type"] == "modelProviderNotConfigured"
                    })
            })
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
                format!("Codex lists no {tier} model. To choose a model explicitly, pass its ID to kitchen hire --model, or for the sous to kitchen lead-model.")
            })
    }
    /// `writable` adds folders outside the agent's cwd that the sandbox lets it write.
    pub fn start_turn(
        &mut self,
        agent: &Agent,
        text: &str,
        writable: &[std::path::PathBuf],
    ) -> Result<String> {
        // Nothing has been asked of the thread yet, so any failure here is one before the turn.
        self.follow_tier(agent).map_err(|e| {
            if refused(&e) {
                e
            } else {
                Refusal(format!("{e:#}"), Value::Null).into()
            }
        })?;
        let mut params = json!({
            "threadId": agent.session,
            "input": [{"type": "text", "text": text}],
            // A turn with no model runs on the thread's, which a tier cook's thread already has.
            "model": if tier(agent).is_some() { None } else { agent.model.as_deref() },
            "effort": agent.effort,
        });
        for (key, value) in turn_access(agent.permissions, writable, agent.name == "sous") {
            params[key] = value;
        }
        let response = self.request("turn/start", params);
        if agent.name == "sous" && response.as_ref().is_err_and(|e| !refused(e)) {
            self.owed = Some((self.sequence, Instant::now()));
        }
        let response = response?;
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
            "config": environment(home, agent, &self.home)?,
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
    fn interrupt(&mut self, agent: &Agent, deadline: Instant) -> Result<()> {
        if let Some(turn) = &agent.prompt {
            self.request_by(
                "turn/interrupt",
                json!({"threadId":agent.session,"turnId":turn}),
                deadline,
            )?;
        }
        Ok(())
    }
    /// Ends the commands `agent`'s turns left running, which an interrupted turn doesn't take with
    /// it, and waits a little for Codex to list none. One that won't end leaves the agents stopped
    /// after this one time before `deadline`.
    fn end_commands(&mut self, agent: &Agent, deadline: Instant) -> Result<()> {
        let thread = json!({"threadId":agent.session});
        let give_up = Instant::now() + Duration::from_secs(3);
        let ended = self
            .request_by("thread/backgroundTerminals/clean", thread.clone(), deadline)
            .and_then(|_| {
                loop {
                    let left = self.request_by(
                        "thread/backgroundTerminals/list",
                        thread.clone(),
                        deadline,
                    )?;
                    let left = left["data"].as_array();
                    if left.context("Codex returned no commands")?.is_empty() {
                        return Ok(());
                    }
                    if Instant::now() >= give_up {
                        bail!("Codex still lists one it was asked to end");
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
        match ended {
            // Codex ends them as it unloads an idle conversation, which it forgets a moment before.
            Err(error) if refused_as(&error, "thread not found") => Ok(()),
            ended => ended,
        }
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
/// Approval and sandbox fields for `turn/start`; `writable` and `network` only matter inside the
/// sandbox. Without network access a command can't reach kitchen's socket either.
fn turn_access(
    permissions: Permissions,
    writable: &[std::path::PathBuf],
    network: bool,
) -> Vec<(&'static str, Value)> {
    match permissions {
        Permissions::Auto => vec![
            ("approvalPolicy", json!("on-request")),
            ("approvalsReviewer", json!("auto_review")),
            (
                "sandboxPolicy",
                json!({"type": "workspaceWrite", "networkAccess": network, "writableRoots": writable}),
            ),
        ],
        Permissions::Yolo => vec![
            ("approvalPolicy", json!("never")),
            ("sandboxPolicy", json!({"type": "dangerFullAccess"})),
        ],
    }
}
fn check_login(home: &Path, named: bool) -> Result<()> {
    #[cfg(feature = "test-host")]
    if env::var_os("KITCHEN_TEST_CODEX_SOCKET").is_some()
        && env::var_os("KITCHEN_TEST_CODEX_BIN").is_none()
    {
        return Ok(());
    }
    let output = command(home, named)
        .args(["login", "status"])
        .output()
        .context("Codex is not installed; install it and sign in first")?;
    if !output.status.success() {
        bail!("Codex is not logged in; sign in before hiring a Codex cook");
    }
    Ok(())
}
fn environment(home: &Path, agent: &Agent, directory: &Path) -> Result<Value> {
    let vars = session::environment(home, &agent.name, &agent.execution)?;
    let mut vars: std::collections::BTreeMap<_, _> = vars
        .into_iter()
        .filter(|(k, _)| !k.starts_with("KITCHEN_TEST_"))
        .collect();
    vars.extend(home_vars(agent, directory)?);
    let path = Command::new("bash")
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
    // The cook's own provider goes over any the file sets.
    if let Some(provider) = &agent.provider {
        crate::kitchen_json::merge(&mut config, json!({ "model_provider": provider }));
    }
    crate::kitchen_json::merge(
        &mut config,
        json!({
            "shell_environment_policy.set": vars,
            "shell_environment_policy.exclude": if agent.account.is_some() { vec!["REX_*", "OSC7577_*", "TERM_PROGRAM*", "OPENAI_*", "CODEX_*"] } else { vec!["REX_*", "OSC7577_*", "TERM_PROGRAM*"] },
        }),
    );
    if agent.name == "sous" {
        // Turns typed in its window take the thread's sandbox, not the last ticket's.
        config["sandbox_workspace_write.network_access"] = json!(true);
    }
    Ok(config)
}
/// The cooks.codex block of the kitchen.json files as thread config, read once at hire.
fn overlay(home: &Path, directory: &Path) -> Result<Value> {
    let overlay = crate::kitchen_json::read(home)?.cooks.codex;
    // A server may come from either file.
    let (global, folder) = crate::kitchen_json::paths(home)?;
    let files = format!("{} or {}", folder.display(), global.display());
    let user: toml::Table = std::fs::read_to_string(directory.join("config.toml"))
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
/// The user's own Codex folder.
pub fn codex_home() -> Result<std::path::PathBuf> {
    let path: PathBuf = match env::var_os("CODEX_HOME") {
        Some(home) => home.into(),
        None => {
            std::path::PathBuf::from(env::var_os("HOME").context("HOME is not set")?).join(".codex")
        }
    };
    let path = if path.is_absolute() {
        path
    } else {
        env::current_dir()?.join(path)
    };
    Ok(std::fs::canonicalize(&path).unwrap_or(path))
}

/// The folder an agent's Codex saves its conversations in.
pub fn home_of(home: &Path, agent: &Agent) -> Result<PathBuf> {
    let saved = agent.binding.as_ref().map(|b| b.folder.path.clone());
    let Some(name) = &agent.account else {
        return saved.map_or_else(codex_home, Ok);
    };
    let named = crate::kitchen_json::read(home)?.codex_home(name)?;
    if saved.is_some_and(|saved| saved != named) {
        return Err(crate::binding::Refusal::mismatch(format!(
            "account {name} in kitchen.json has another codex_home than when {} was hired on it. Put it back, or clock {} out and hire it again.",
            agent.name, agent.name
        )));
    }
    Ok(named)
}

/// The login folder an agent runs with. A named account's agent is also told the default one, so a
/// kitchen it opens keeps that as its own default.
fn home_vars(agent: &Agent, directory: &Path) -> Result<Vec<(String, String)>> {
    let mut vars = vec![("CODEX_HOME".into(), directory.display().to_string())];
    if agent.account.is_some() {
        vars.push((DEFAULT_HOME.into(), codex_home()?.display().to_string()));
    }
    Ok(vars)
}
/// Set for a named account's agent; a supervisor started under one restores `CODEX_HOME` from it.
pub const DEFAULT_HOME: &str = "KITCHEN_DEFAULT_CODEX_HOME";

fn command(home: &Path, named: bool) -> Command {
    let program = String::from("codex");
    #[cfg(feature = "test-host")]
    let program = env::var("KITCHEN_TEST_CODEX_BIN").unwrap_or(program);
    let mut cmd = Command::new(program);
    if named {
        for (key, _) in env::vars_os() {
            if key
                .to_str()
                .is_some_and(|key| key.starts_with("OPENAI_") || key.starts_with("CODEX_"))
            {
                cmd.env_remove(key);
            }
        }
    }
    cmd.env("CODEX_HOME", home);
    cmd
}

fn launch(home: &Path, agent: &Agent, directory: &Path) -> Result<Launch> {
    std::fs::create_dir_all(home.join("agents").join(&agent.execution))?;
    let program = String::from("codex");
    #[cfg(feature = "test-host")]
    let program = env::var("KITCHEN_TEST_AGENT").unwrap_or(program);
    let mut vars = session::environment(home, &agent.name, &agent.execution)?;
    vars.extend(home_vars(agent, directory)?);
    Ok(Launch {
        program,
        args: vec![
            "resume".into(),
            agent.session.clone().context("missing Codex thread id")?,
        ],
        cwd: agent.cwd.clone(),
        env: vars,
        unset: if agent.account.is_some() {
            vec!["OPENAI_*".into(), "CODEX_*".into()]
        } else {
            Vec::new()
        },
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
        // A turn Codex itself died in reads the same as one someone stopped.
        ended_by: None,
    })
}

/// Each canonical CODEX_HOME owns its connection and reconnect lifecycle. Executions stay bound
/// to their original connection so a config edit cannot redirect an in-flight turn.
#[derive(Default)]
pub struct Runtime {
    accounts: BTreeMap<PathBuf, AccountRuntime>,
    bindings: BTreeMap<String, PathBuf>,
    /// Executions whose account folder can't be used, already reported.
    unavailable: HashSet<String>,
}
impl Runtime {
    fn for_agent(&mut self, home: &Path, agent: &Agent) -> Result<&mut AccountRuntime> {
        let directory = match self.bindings.get(&agent.execution) {
            Some(path) => path.clone(),
            None => {
                let path = home_of(home, agent)?;
                // A default daemon may inherit its terminal's API-key login. A named profile must
                // never share that daemon and depend on which cook came first.
                if let Some(name) = &agent.account
                    && path == codex_home()?
                {
                    bail!(
                        "Codex account {name} uses the default CODEX_HOME; hire without --account or choose a separate login folder"
                    );
                }
                self.bindings.insert(agent.execution.clone(), path.clone());
                path
            }
        };
        Ok(self
            .accounts
            .entry(directory.clone())
            .or_insert_with(|| AccountRuntime {
                directory,
                named: agent.account.is_some(),
                ..Default::default()
            }))
    }
    fn existing(&mut self, agent: &Agent) -> Result<&mut AccountRuntime> {
        let directory = self.bindings.get(&agent.execution).cloned().or_else(|| {
            if agent.account.is_none() {
                home_of(Path::new(""), agent).ok()
            } else {
                None
            }
        });
        directory
            .and_then(|dir| self.accounts.get_mut(&dir))
            .context("Codex account connection unavailable; try again after reconnect")
    }
    fn group(&self, state: &State, directory: &Path) -> State {
        State {
            agents: state
                .agents
                .iter()
                .filter(|(_, a)| {
                    a.backend == session::Backend::Codex
                        && self
                            .bindings
                            .get(&a.execution)
                            .is_some_and(|p| p == directory)
                })
                .map(|(name, a)| (name.clone(), a.clone()))
                .collect(),
            ..Default::default()
        }
    }
    /// Stops `agent`'s turn and the commands its turns left running, for which it waits until
    /// `deadline`. Returns what it couldn't confirm.
    pub fn interrupt(&mut self, agent: &Agent, deadline: Instant) -> Vec<String> {
        if agent.backend != session::Backend::Codex {
            return Vec::new();
        }
        match self.existing(agent) {
            Ok(runtime) => runtime.interrupt(agent, deadline),
            Err(error) => vec![format!(
                "{}: {error:#}; remote turn may still be running",
                agent.name
            )],
        }
    }
    /// Stops `agent` as `interrupt` does and archives its conversation.
    pub fn retire(&mut self, agent: &Agent, deadline: Instant) -> Vec<String> {
        if agent.backend != session::Backend::Codex {
            return Vec::new();
        }
        match self.existing(agent) {
            Ok(runtime) => runtime.retire(agent, deadline),
            Err(error) => vec![format!(
                "{}: {error:#}; remote thread was not archived",
                agent.name
            )],
        }
    }
    /// Checks that a new agent could start: signed in, Codex answering, its model listed.
    pub fn preflight(&mut self, home: &Path, state: &State, agent: &Agent) -> Result<()> {
        self.for_agent(home, agent)?;
        let directory = self.bindings[&agent.execution].clone();
        let group = self.group(state, &directory);
        let runtime = self.accounts.get_mut(&directory).unwrap();
        runtime.check_login()?;
        runtime.connect(home, &group)?;
        if let Some(tier) = tier(agent) {
            runtime.client()?.newest_model(tier)?;
        }
        Ok(())
    }
    /// Archives the conversation of an agent that is no longer in `state`.
    pub fn archive(&mut self, home: &Path, state: &State, agent: &Agent) -> Result<()> {
        self.for_agent(home, agent)?;
        let directory = self.bindings[&agent.execution].clone();
        let group = self.group(state, &directory);
        let runtime = self.accounts.get_mut(&directory).unwrap();
        runtime.connect(home, &group)?;
        let warnings = runtime.retire(agent, stop_by());
        if !warnings.is_empty() {
            bail!("{}", warnings.join("; "));
        }
        Ok(())
    }
    /// Whether an agent's Codex can be asked for anything now.
    pub fn connected(&mut self, agent: &Agent) -> bool {
        self.existing(agent).is_ok_and(|r| r.client.is_some())
    }
    /// Whether a turn of the sous's timed out and is still unanswered.
    pub fn owes(&mut self, agent: &Agent) -> bool {
        let client = self.existing(agent).ok().and_then(|r| r.client.as_ref());
        client.is_some_and(|c| c.owed.is_some())
    }
    /// Starts a turn with `text` that isn't a ticket, and returns its id.
    pub fn tell(&mut self, home: &Path, agent: &Agent, text: &str) -> Result<String> {
        let dirs = session::shared_dirs(home)?;
        (self.for_agent(home, agent)?.client()?).start_turn(agent, text, &dirs)
    }
    /// The model an agent's next turn runs on has changed.
    pub fn model_changed(&mut self, agent: &Agent) {
        if let Ok(client) = self.existing(agent).and_then(AccountRuntime::client) {
            client.current.remove(&agent.name);
        }
    }
    pub fn failed(&mut self, agent: &Agent, text: String) -> Lifecycle<'static> {
        match self.existing(agent) {
            Ok(runtime) => runtime.failed(agent, text),
            Err(_) => Lifecycle::RecoveryFailed {
                text,
                interrupted: false,
            },
        }
    }
    #[cfg(test)]
    pub fn for_test(path: &Path) -> Self {
        let directory = codex_home().unwrap();
        Self {
            accounts: BTreeMap::from([(
                directory.clone(),
                AccountRuntime::for_test(path, directory),
            )]),
            ..Default::default()
        }
    }
    #[cfg(test)]
    pub fn client(&mut self) -> Result<&mut Client> {
        self.accounts
            .get_mut(&codex_home()?)
            .context("missing test account")?
            .client()
    }
    #[cfg(test)]
    pub fn reconnect_for_test(&mut self, path: &Path, home: &Path, state: &State) -> Result<()> {
        for a in state
            .agents
            .values()
            .filter(|a| a.backend == session::Backend::Codex)
        {
            self.for_agent(home, a)?;
        }
        let directory = codex_home()?;
        let group = self.group(state, &directory);
        self.accounts
            .get_mut(&directory)
            .context("missing test account")?
            .reconnect_for_test(path, home, &group)
    }
}
impl Adapter for Runtime {
    fn hire(&mut self, home: &Path, state: &State, agent: &mut Agent) -> Result<Option<Launch>> {
        self.for_agent(home, agent)?;
        let directory = self.bindings[&agent.execution].clone();
        // Codex signs in within its folder, so the folder is what every later start goes back to.
        agent.binding = Some(crate::binding::Binding {
            account: agent.account.clone(),
            folder: crate::binding::Folder::named(directory.clone()),
            launcher: None,
            who: None,
            endpoint: false,
        });
        let group = self.group(state, &directory);
        self.accounts
            .get_mut(&directory)
            .unwrap()
            .hire(home, &group, agent)
    }
    fn bootstrap(&mut self, home: &Path, agent: &Agent) -> Result<String> {
        self.for_agent(home, agent)?.bootstrap(home, agent)
    }
    fn reopen(&mut self, home: &Path, state: &State, agent: &Agent) -> Result<()> {
        // Bind the whole saved roster before reconnecting, so only this daemon's conversations
        // are reconciled, including peers which have not reopened their terminal UI yet.
        for a in state
            .agents
            .values()
            .filter(|a| a.backend == session::Backend::Codex)
        {
            let _ = self.for_agent(home, a);
        }
        self.for_agent(home, agent)?;
        let directory = self.bindings[&agent.execution].clone();
        let group = self.group(state, &directory);
        self.accounts
            .get_mut(&directory)
            .unwrap()
            .reopen(home, &group, agent)
    }
    fn launch(&mut self, home: &Path, agent: &Agent, resume: bool) -> Result<Launch> {
        self.for_agent(home, agent)?.launch(home, agent, resume)
    }
    fn turns_outlive_ui(&self) -> bool {
        true
    }
    fn accepts_tickets(&self, _: &Agent) -> bool {
        true
    }
    fn deliver(&mut self, home: &Path, agent: &Agent, t: &Ticket) -> Result<Option<String>> {
        self.for_agent(home, agent)?.deliver(home, agent, t)
    }
    fn poll(&mut self, home: &Path, state: &State) -> Result<Events<'static>> {
        let mut events = Vec::new();
        for a in state
            .agents
            .values()
            .filter(|a| a.backend == session::Backend::Codex)
        {
            let known = self.unavailable.contains(&a.execution);
            match self.for_agent(home, a) {
                Ok(runtime) if known => {
                    // Connecting makes every cook of the account ready. When another cook already
                    // holds the connection, only this one is checked against it.
                    let only = State {
                        agents: BTreeMap::from([(a.name.clone(), a.clone())]),
                        ..Default::default()
                    };
                    if runtime.client.is_some()
                        && let Err(error) = runtime.reconcile(home, &only)
                    {
                        eprintln!("Codex reconcile {}: {error:#}", a.name);
                    }
                    self.unavailable.remove(&a.execution);
                }
                Ok(_) => {}
                // Every event saves the state, so this is told once, not on every poll.
                Err(_) if known => {}
                Err(error) => {
                    self.unavailable.insert(a.execution.clone());
                    events.push((a.name.clone(), Lifecycle::Ready(false)));
                    events.push((
                        a.name.clone(),
                        Lifecycle::Notice {
                            // A later outage is reported again.
                            key: format!("{}:account:{}", a.execution, crate::pause::now()),
                            text: format!(
                                "Codex account unavailable: {error:#}. {}'s tickets wait until it can be used again. If its window has closed by then, run kitchen open --resume.",
                                a.name
                            ),
                            outcome: "warning",
                        },
                    ));
                }
            }
        }
        self.bindings.retain(|execution, _| {
            state
                .agents
                .values()
                .any(|a| a.backend == session::Backend::Codex && a.execution == *execution)
        });
        self.unavailable
            .retain(|execution| state.agents.values().any(|a| a.execution == *execution));
        self.accounts
            .retain(|path, _| self.bindings.values().any(|p| p == path));
        for directory in self.accounts.keys().cloned().collect::<Vec<_>>() {
            let group = self.group(state, &directory);
            let runtime = self.accounts.get_mut(&directory).unwrap();
            match runtime.poll(home, &group) {
                Ok(facts) => events.extend(facts),
                Err(error) => {
                    eprintln!("Codex account disconnected: {error:#}");
                    runtime.client = None;
                    events.extend(
                        group
                            .agents
                            .values()
                            .map(|a| (a.name.clone(), Lifecycle::Ready(false))),
                    );
                }
            }
        }
        Ok(events)
    }
}

/// The least time between two tries at connecting.
const RECONNECT: Duration = Duration::from_secs(3);
#[derive(Default)]
struct AccountRuntime {
    directory: PathBuf,
    named: bool,
    client: Option<Client>,
    last_connect: Option<Instant>,
    /// How long to wait after that before trying again.
    reconnect_after: Duration,
    /// Facts found while reconnecting, held until the next poll hands them to the supervisor,
    /// each with the execution it was found for.
    pending: Vec<(String, (String, Lifecycle<'static>))>,
    /// A test runtime talks to a mock server, so no Codex install or sign-in is needed.
    #[cfg(test)]
    mocked: bool,
}
impl AccountRuntime {
    #[cfg(test)]
    pub fn for_test(path: &Path, directory: PathBuf) -> Self {
        Self {
            client: Some(Client::connect_at(path, &directory).unwrap()),
            directory,
            named: false,
            last_connect: None,
            reconnect_after: RECONNECT,
            pending: Vec::new(),
            mocked: true,
        }
    }
    fn check_login(&self) -> Result<()> {
        #[cfg(test)]
        if self.mocked {
            return Ok(());
        }
        check_login(&self.directory, self.named)
    }

    pub fn client(&mut self) -> Result<&mut Client> {
        self.client
            .as_mut()
            .context("Codex control socket unavailable; try again after reconnect")
    }
    fn interrupt(&mut self, agent: &Agent, deadline: Instant) -> Vec<String> {
        let mut warnings = self.interrupt_turn(agent, deadline);
        let ended = self.client().and_then(|c| c.end_commands(agent, deadline));
        if let Err(error) = ended {
            warnings.push(format!(
                "{}: could not confirm that the commands it ran have ended: {error:#}. One may still be running.",
                agent.name
            ));
        }
        warnings
    }
    fn interrupt_turn(&mut self, agent: &Agent, deadline: Instant) -> Vec<String> {
        let mut warnings = Vec::new();
        if agent.backend == session::Backend::Codex
            && let Some(turn) = &agent.prompt
            && let Err(error) = self.client().and_then(|c| c.interrupt(agent, deadline))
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
    pub fn retire(&mut self, agent: &Agent, deadline: Instant) -> Vec<String> {
        // Archiving ends its commands too.
        let mut warnings = self.interrupt_turn(agent, deadline);
        if agent.backend == session::Backend::Codex
            && let Err(error) = self.client().and_then(|c| {
                c.request_by(
                    "thread/archive",
                    json!({"threadId":agent.session}),
                    deadline,
                )
            })
        {
            // An earlier close archived the thread before it could record that, so no turn of it
            // can still run.
            if refused_as(&error, "no rollout found for thread id") {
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
        let started = Instant::now();
        self.last_connect = Some(started);
        let client = Client::connect(&self.directory, self.named);
        // The supervisor does nothing else meanwhile, so a Codex that hangs is asked less often.
        self.reconnect_after = if client.is_err() && started.elapsed() >= Duration::from_secs(10) {
            Duration::from_secs(60)
        } else {
            RECONNECT
        };
        self.client = Some(client?);
        self.reconcile(home, state)
    }
    #[cfg(test)]
    pub fn reconnect_for_test(&mut self, path: &Path, home: &Path, state: &State) -> Result<()> {
        self.client = Some(Client::connect_at(path, &self.directory)?);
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
        let interrupted = self.client().and_then(|c| c.interrupt(agent, stop_by()));
        let text = match &interrupted {
            Ok(()) => text,
            Err(error) => format!(
                "{text}\nTurn interrupt failed: {error:#}. The saved turn is retained for clock-out."
            ),
        };
        Lifecycle::RecoveryFailed {
            text: if agent.name == "sous" {
                format!("{text}\nThe turn was not resent.")
            } else {
                format!(
                    "{text}\nClock out and rehire {} to continue; the turn was not resent.",
                    agent.name
                )
            },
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
                .is_none_or(|t| t.elapsed() >= self.reconnect_after)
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
                        // Each daemon numbers its own requests.
                        key: format!("codex-request:{}:{}", self.directory.display(), event["id"]),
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
                    let Some(mut fact) = finished(&turn) else {
                        continue;
                    };
                    // Told as it happened, so Codex was there to be asked to stop.
                    if let Lifecycle::TurnFinished { ended_by, .. } = &mut fact
                        && turn["status"] == "interrupted"
                    {
                        *ended_by = Some(EndedBy::Interrupt);
                    }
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

impl Adapter for AccountRuntime {
    fn hire(&mut self, home: &Path, state: &State, agent: &mut Agent) -> Result<Option<Launch>> {
        self.check_login()?;
        // The cooks' block of kitchen.json isn't the sous's.
        if agent.overlay.is_null() && agent.name == "sous" {
            agent.overlay = json!({});
        } else if agent.overlay.is_null() {
            agent.overlay = overlay(home, &self.directory)?;
        }
        self.connect(home, state)?;
        let provider = (agent.provider.as_deref()).or(agent.overlay["model_provider"].as_str());
        if let Some(provider) = provider
            && self.client()?.lacks_provider(provider)
        {
            bail!(
                "define the model provider {provider} in {}: Codex doesn't have it, and opens the cook's window without kitchen.json's config",
                self.directory.join("config.toml").display()
            );
        }
        let environment = environment(home, agent, &self.directory)?;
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
            self.retire(agent, stop_by());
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
        launch(home, agent, &self.directory)
    }
    fn turns_outlive_ui(&self) -> bool {
        true
    }
    fn accepts_tickets(&self, _: &Agent) -> bool {
        true
    }
    fn deliver(&mut self, home: &Path, agent: &Agent, t: &Ticket) -> Result<Option<String>> {
        let dirs = session::shared_dirs(home)?;
        let text = if agent.name == "sous" {
            crate::claude::envelope(agent, t)
        } else {
            format!("Kitchen ticket {}\n{}{}", t.id, t.sent_again_note(), t.text)
        };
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
    if role == "sous" {
        // Codex loads none of kitchen's plugin, so the skill the instructions name comes along.
        return Ok(format!(
            "{}\n\n# The using-kitchen skill\n\n{}\n\nWhen a sandbox restriction blocks work you need to do, request the native permission escalation with a concrete justification. Kitchen sends you tickets and cooks' reports as messages, so end your turn instead of waiting for one. Acknowledge these standing instructions briefly, then wait for the first message. Do no work yet.",
            crate::claude::write_sous_role(home)?,
            include_str!("../plugin/skills/using-kitchen/SKILL.md"),
        ));
    }
    let role = std::fs::read_to_string(session::role_prompt_path(home, role))?;
    Ok(format!(
        "{role}\nWhen a sandbox restriction blocks work required by your ticket (network or writing outside the folder), request the native permission escalation with a concrete justification; do not report failure without requesting it. Acknowledge these standing instructions briefly, then wait for your first ticket. Do no work yet."
    ))
}
