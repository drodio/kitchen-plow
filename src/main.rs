mod agy;
mod claude;
mod codex;
mod context;
mod host;
mod kitchen_json;
mod pause;
mod platform;
mod project;
mod protocol;
mod rex_host;
mod runtime;
mod schedule;
mod session;
mod settings;
mod state;
mod statusline;
mod supervisor;
#[cfg(feature = "test-host")]
mod test_host;
mod update;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use protocol::Request;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::IsTerminal,
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};

#[derive(Parser)]
#[command(
    version = update::version(),
    about = "Run a team of Claude Code and Codex agents in tmux, led by a Claude Code session you talk to."
)]
struct Cli {
    /// Accepted for scripts that pass it: JSON output is always indented.
    #[arg(long = "pretty", global = true)]
    _pretty: bool,
    /// Select a kitchen by name or ID; a matching name takes precedence over an ID. Inside a repo,
    /// the NAME you'd give kitchen open also works. Use --kitchen-id to select by ID only.
    #[arg(long, global = true)]
    kitchen: Option<String>,
    /// Select a kitchen by the exact ID shown by kitchen ls.
    #[arg(long, global = true)]
    kitchen_id: Option<String>,
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Start the sous of this folder, or of worktree NAME.
    Open {
        /// Worktree to open: the folder NAME beside this checkout, or CLONE-NAME beside a plain clone. A missing one is added on branch NAME.
        name: Option<String>,
        /// Start the sous in the kitchen's host, tmux or Rex, instead of this terminal; view it with kitchen attach sous.
        #[arg(long)]
        detach: bool,
        /// With --detach, return once the sous starts instead of waiting for it to take tickets, so someone can finish Claude's first-run screens with kitchen attach sous; kitchen status shows whether it is ready. Run both in the opened folder (with kitchen open NAME, that worktree) or with --kitchen-id for that kitchen; inside a kitchen agent, whose own kitchen comes first, use --kitchen-id.
        #[arg(long, requires = "detach")]
        no_wait: bool,
        /// Restore saved conversations and restart stopped agents.
        #[arg(long)]
        resume: bool,
        /// Model name passed to Claude Code.
        #[arg(long)]
        model: Option<String>,
        /// Reasoning effort passed to Claude Code.
        #[arg(long)]
        effort: Option<String>,
    },
    /// Stop the kitchen and delete its agents, their conversations, notes, tickets and reports. Your project files and the wiki are kept.
    ///
    /// If kitchen open NAME added this kitchen's worktree, close also removes it, unless an agent is still running, it has uncommitted, untracked or ignored files, or its detached HEAD is on no branch or tag. The branch is never deleted.
    Close,
    /// Stop the kitchen and save its agents’ conversations, queued tickets, and notes for `kitchen open --resume`.
    Suspend,
    /// Launch a cook; use kitchen roles to list roles.
    Hire {
        /// Override defaultCookBackend (defaults to claude). The sous uses Claude Code.
        #[arg(long, value_enum)]
        backend: Option<session::Backend>,
        name: String,
        /// Use kitchen roles to list roles.
        #[arg(long, default_value = "_default")]
        role: String,
        /// Working folder; defaults to the selected project.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Model ID or shorthand: sol, luna, or astra for Codex, each the newest Codex lists in that tier when the cook starts or resumes; fable, sonnet, or opus for Claude Code.
        #[arg(long)]
        model: Option<String>,
        /// Reasoning effort; Claude Code maps ultra to max.
        #[arg(long)]
        effort: Option<String>,
    },
    /// Stop a cook and mark the ticket it is working on interrupted. Refused while other tickets
    /// wait in its queue, unless you say what happens to them.
    ClockOut {
        name: String,
        /// Give the waiting tickets to this cook, in the order they were queued.
        #[arg(long, value_name = "COOK")]
        move_to: Option<String>,
        /// Mark the waiting tickets interrupted too.
        #[arg(long, conflicts_with = "move_to")]
        force: bool,
    },
    /// Take back a ticket that is still waiting in the queue, so its agent never sees it. No report
    /// is sent. Refused once the agent has the ticket.
    Cancel {
        /// The ticket's ID, or a prefix no other ticket shares.
        #[arg(value_parser = clap::builder::NonEmptyStringValueParser::new())]
        ticket: String,
    },
    /// Queue a task for a cook or another kitchen’s sous.
    Ticket {
        name: String,
        /// Full task instructions, including the expected result.
        text: String,
        /// Peer ticket ID to answer without asking for another reply.
        #[arg(long)]
        reply_to: Option<String>,
        /// Send an update to a sous without asking for a reply.
        #[arg(long, conflicts_with = "reply_to")]
        notice: bool,
    },
    /// List unread reports or acknowledge one.
    Reports {
        /// Unique report ID prefix to acknowledge after reading.
        #[arg(long)]
        ack: Option<String>,
    },
    /// Show agent state and reports.
    ///
    /// After two minutes without confirmation, `delivering_seconds` shows how many seconds have
    /// passed since Kitchen posted the Claude ticket. Until then, compact status omits the field
    /// and `--full` shows `null`.
    Status {
        /// Include ticket and report history.
        #[arg(long)]
        full: bool,
        /// Only names, states and ids: who is busy, and who ticketed or reported to whom and when. No text.
        #[arg(long, conflicts_with = "full")]
        metadata: bool,
        /// Filter ticket and report history to changes since the cursor from an earlier `kitchen status --full` response. Requires --full.
        #[arg(long, requires = "full", conflicts_with = "tickets")]
        since: Option<String>,
        /// Filter ticket and report history by ticket ID. Separate full or short IDs with commas. Requires --full.
        #[arg(long, requires = "full", value_delimiter = ',')]
        tickets: Option<Vec<String>>,
    },
    /// List cook roles.
    Roles {
        /// Print the roles as an AI Catalog.
        #[arg(long)]
        json: bool,
    },
    /// Show this kitchen's permissions setting and the file it came from.
    Config,
    /// List known kitchens and running supervisors.
    Ls,
    /// Free a cook that is idle on screen but still holds a ticket, is paused or is blocked:
    /// its open ticket is reported interrupted and its queue moves on.
    Release { name: String },
    /// Show an agent in the session host. Omit NAME to show the kitchen's session. In tmux, press Ctrl-b, then d, to leave.
    Attach { name: Option<String> },
    /// Show agent state and screen lines as JSON.
    Peek {
        name: String,
        /// Include all available scrollback.
        #[arg(long)]
        full: bool,
    },
    /// Press one key when the expected text is present.
    Press {
        name: String,
        /// One letter or digit, Enter, Escape, Up, Down, Left, Right, or Tab.
        key: String,
        /// Text that must be present in the visible pane before pressing the key.
        #[arg(long)]
        expect: String,
    },
    /// Type text into an agent, without pressing Enter, when the expected text is present.
    Type {
        name: String,
        /// The text to type, such as a sign-in code or a slash command.
        text: String,
        /// Text that must be present in the visible pane before typing.
        #[arg(long)]
        expect: String,
    },
    /// Send a ticket or run a command on a timer: add, list, remove or resume a schedule.
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
    /// Update kitchen to the newest release. Running kitchens restart on it and their agents keep running.
    Update {
        /// Only restart the running supervisors on this binary; update runs it after installing.
        #[arg(long, hide = true)]
        restart_supervisors: bool,
    },
    #[command(hide = true)]
    Hook,
    #[command(hide = true)]
    Supervisor,
}
#[derive(Subcommand)]
enum ScheduleAction {
    /// Ticket an agent, or run a command, every DURATION or at a local time on some days.
    Add(protocol::ScheduleAdd),
    /// List schedules with their next run, last ticket or command result, and any pause.
    Ls {
        /// Accepted for scripts that pass it: the list is always JSON.
        #[arg(long = "json")]
        _json: bool,
    },
    /// Remove a schedule.
    Rm { name: String },
    /// Clear a schedule's pause and failure count, and work out its next run from now.
    Resume { name: String },
}
/// The kitchen root, made by `create` when missing. Without `create` a missing root is returned
/// as is, and a command finds no kitchen in it.
fn home(create: bool) -> Result<PathBuf> {
    let p = match env::var_os("KITCHEN_HOME") {
        Some(p) => PathBuf::from(p),
        None => default_home()?,
    };
    // An empty root would put kitchens in whatever folder a command runs in.
    if p.as_os_str().is_empty() {
        bail!(
            "KITCHEN_HOME is set but empty. Set it to the kitchen root or unset it to use the default root."
        );
    }
    let exists = p
        .try_exists()
        .with_context(|| format!("cannot read the kitchen root {}", p.display()))?;
    if exists && !p.is_dir() {
        bail!("The kitchen root {} is not a folder.", p.display());
    }
    if !exists {
        if !create {
            return Ok(p);
        }
        fs::create_dir_all(&p)
            .with_context(|| format!("cannot create the kitchen root {}", p.display()))?;
    }
    Ok(fs::canonicalize(p)?)
}
/// `~/.kitchen` while it exists, so an install keeps its kitchens; `~/.plow/kitchen` otherwise.
fn default_home() -> Result<PathBuf> {
    let user = PathBuf::from(env::var_os("HOME").context("HOME is not set")?);
    if user.as_os_str().is_empty() {
        bail!("HOME is set but empty. Set it, or set KITCHEN_HOME to the kitchen root.");
    }
    let old = user.join(".kitchen");
    // Only an absent entry gives the new root. A file there is refused later, and a broken link
    // or one that cannot be read here.
    if let Err(e) = old.symlink_metadata()
        && e.kind() == std::io::ErrorKind::NotFound
    {
        return Ok(user.join(".plow/kitchen"));
    }
    fs::canonicalize(&old).with_context(|| format!("cannot read {}", old.display()))?;
    Ok(old)
}
fn ensure_supervisor(home: &std::path::Path, exe: &std::path::Path) -> Result<()> {
    crate::runtime::socket_path(home, "control.sock")?;
    if platform::answers(home) {
        return Ok(());
    }
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("supervisor.log"))?;
    let mut command = Command::new(exe);
    for name in session::inherited_vars() {
        command.env_remove(name);
    }
    command
        .arg("supervisor")
        .env("KITCHEN_INSTANCE", home)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    platform::detach(&mut command);
    let mut child = command.spawn()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        if platform::answers(home) {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            bail!(
                "supervisor exited ({status}); see {}/supervisor.log",
                home.display()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    bail!(
        "supervisor did not start; see {}/supervisor.log",
        home.display()
    )
}
/// The roles `kitchen roles` lists: the built-in ones, and kitchen `home`'s custom ones.
fn roles(catalog: bool, home: Option<&std::path::Path>) -> Result<Value> {
    if catalog {
        return claude::catalog(home);
    }
    let roles = claude::roles(home)?;
    let names = roles.usable.iter().map(|r| &r.name).collect::<Vec<_>>();
    let custom = roles.usable.iter().filter_map(|r| {
        (r.file.as_ref()).map(|file| json!({"name": r.name, "source": r.source, "file": file}))
    });
    Ok(json!({"roles": names, "custom": custom.collect::<Vec<_>>(), "errors": roles.errors()}))
}
/// Who is calling kitchen `home`: one of its agents, another kitchen's as `<kitchen>/<agent>`, or
/// `outside` for a shell.
fn sender(root: &std::path::Path, home: &std::path::Path) -> Result<String> {
    let agent = env::var("KITCHEN_AGENT").unwrap_or_else(|_| "sous".into());
    Ok(match project::agent_instance(root)? {
        Some(own) if own == fs::canonicalize(home)? => agent,
        Some(own) => format!("{}/{agent}", project::read(&own)?.name),
        None => "outside".into(),
    })
}
fn run(cli: Cli, rex_token: Option<String>) -> Result<()> {
    // Global flags can sit on either side of the subcommand, where clap doesn't check conflicts.
    if cli.kitchen.is_some() && cli.kitchen_id.is_some() {
        bail!("Refused: pass --kitchen NAME or --kitchen-id ID, not both.");
    }
    if let Action::Open { name: Some(_), .. } = cli.command {
        let flag = if cli.kitchen_id.is_some() {
            Some("--kitchen-id")
        } else {
            cli.kitchen.as_ref().map(|_| "--kitchen")
        };
        if let Some(flag) = flag {
            bail!("kitchen open NAME selects its own kitchen; drop {flag}");
        }
    }
    let lookup = match cli.command {
        Action::Open {
            resume: true,
            name: None,
            ..
        } => project::Lookup::Resume,
        Action::Open { .. } => project::Lookup::Open,
        _ => project::Lookup::Find,
    };
    // Only an open that may add a kitchen makes the root, before anything else runs: open NAME, or
    // an open that names no saved kitchen. Everything else leaves no folder behind.
    let root =
        home(lookup == project::Lookup::Open && cli.kitchen.is_none() && cli.kitchen_id.is_none())?;
    if matches!(cli.command, Action::Ls) {
        return output(&project::list(&root)?);
    }
    if let Action::Update {
        restart_supervisors,
    } = cli.command
    {
        return output(&update::run(&root, restart_supervisors)?);
    }
    if matches!(cli.command, Action::Supervisor) {
        return supervisor::run(&PathBuf::from(env::var("KITCHEN_INSTANCE")?));
    }
    let (home, created) = match &cli.command {
        Action::Open {
            name: Some(name), ..
        } => project::open_worktree(&root, &env::current_dir()?, name)?,
        _ if let Some(id) = &cli.kitchen_id => (project::by_id(&root, id)?, false),
        // With no kitchen here, only the built-in roles are listed.
        Action::Roles { json } if cli.kitchen.is_none() => {
            let home = project::nearest(&root, &env::current_dir()?)?;
            return output(&roles(*json, home.as_deref())?);
        }
        _ => project::resolve(&root, cli.kitchen.as_deref(), &env::current_dir()?, lookup)?,
    };
    if let Action::Roles { json } = &cli.command {
        return output(&roles(*json, Some(&home))?);
    }
    if matches!(cli.command, Action::Config) {
        return output(&serde_json::to_value(settings::for_kitchen(&home)?)?);
    }
    let mut warnings = Vec::new();
    let mut extra = serde_json::Map::new();
    let mut stopped = None;
    let wait_for_check_in = matches!(
        cli.command,
        Action::Hire { .. } | Action::Open { no_wait: false, .. }
    );
    let request = match cli.command {
        Action::Open {
            name: _,
            detach,
            no_wait: _,
            resume,
            model,
            effort,
        } => {
            // Held while this open writes the kitchen's files, so a close deleting the kitchen
            // finishes first; released before the supervisor starts, since it takes it too.
            let lock = project::lock_for_open(&home)?;
            if !home.join("project.json").exists() {
                bail!("kitchen close just deleted this kitchen; run kitchen open again");
            }
            if created {
                let project = project::read(&home)?;
                extra.insert(
                    "created".into(),
                    json!({"name": project.name, "folder": project.cwd}),
                );
                warnings.extend(project::script(&home, "on-open"));
            }
            // A broken kitchen.json refuses the open before the supervisor or any agent starts,
            // after the setup script's warning, which a retry won't repeat.
            if let Err(e) = kitchen_json::read(&home) {
                warnings.iter().for_each(|w| eprintln!("{w}"));
                return Err(e);
            }
            let (wiki, new) = project::wiki(&home)?;
            if new {
                extra.insert("wiki_created".into(), json!(wiki));
            }
            drop(lock);
            ensure_supervisor(&home, &fs::canonicalize(env::current_exe()?)?)?;
            // From a terminal, a kitchen that is already running shows its sous instead of an answer.
            let attach = !detach && std::io::stdin().is_terminal();
            Request::Open {
                resume,
                attach,
                model,
                effort,
                cwd: project::read(&home)?.cwd,
                terminal_pid: (!detach).then(std::process::id),
            }
        }
        Action::Close => {
            project::check_deletable(&root, &home)?;
            // With no supervisor running, close holds the lifecycle lock and the lock older
            // supervisors take, from before the on-close hook through deletion, so no open or
            // supervisor of any build starts in between.
            if let Some(lifecycle) = project::lock_for_open(&home)? {
                stopped = platform::lock_supervisor(&home)?.map(|own| (lifecycle, own));
            }
            warnings.extend(project::script(&home, "on-close"));
            Request::Close
        }
        Action::Suspend => Request::Suspend,
        Action::Hire {
            backend,
            name,
            role,
            cwd,
            model,
            effort,
        } => {
            let config = kitchen_json::read(&home)?;
            let backend = backend.or(config.default_cook_backend).unwrap_or_default();
            if backend != session::Backend::Claude {
                let capabilities = platform::request(&home, &Request::Wake)?;
                if !capabilities["backends"]
                    .as_array()
                    .is_some_and(|backends| backends.contains(&json!(backend)))
                {
                    bail!(
                        "The running supervisor doesn't support {backend:?} cooks. Restart it with this binary: kitchen close, then kitchen open. Closing forgets agents."
                    );
                }
            }
            let cwd = match cwd {
                Some(path) => env::current_dir()?.join(path),
                None => project::read(&home)?.cwd,
            };
            Request::Hire {
                backend,
                name,
                role,
                cwd,
                model,
                effort,
            }
        }
        Action::ClockOut {
            name,
            move_to,
            force,
        } => Request::ClockOut {
            name,
            move_to,
            force,
        },
        Action::Cancel { ticket } => Request::Cancel {
            ticket,
            from: sender(&root, &home)?,
            origin: project::agent_instance(&root)?,
        },
        Action::Ticket {
            name,
            text,
            reply_to,
            notice,
        } => {
            if reply_to.is_some() && name != "sous" {
                bail!("--reply-to is for sous-to-sous answers only");
            }
            let origin = if name == "sous" {
                // Kitchens are compared canonically, so an alias of the target is the target.
                let target = fs::canonicalize(&home)?;
                // An agent sends from its own kitchen. A shell, or an agent whose marker names
                // no saved kitchen, sends from its folder's kitchen, or from outside when it has
                // none or it is the target.
                match project::agent_instance(&root)? {
                    Some(own) if own == target => bail!(
                        "Refused: an agent can't ticket its own kitchen's sous. Use --kitchen NAME to ticket another sous."
                    ),
                    Some(own) => Some(own),
                    None => {
                        project::resolve(&root, None, &env::current_dir()?, project::Lookup::Find)
                            .ok()
                            .map(|(origin, _)| fs::canonicalize(origin))
                            .transpose()?
                            .filter(|origin| *origin != target)
                    }
                }
            } else {
                None
            };
            // A cook's ticket names its sender.
            let from = (name != "sous").then(|| sender(&root, &home)).transpose()?;
            if reply_to.is_some() && origin.is_none() {
                bail!(
                    "Refused: --reply-to requires a sending kitchen. Run it from the replying kitchen's sous and use --kitchen to name the original sender."
                );
            }
            Request::Ticket {
                name,
                text,
                origin,
                reply_to,
                from,
                notice,
            }
        }
        Action::Reports { ack } => Request::Reports { ack },
        Action::Schedule { action } => match action {
            ScheduleAction::Add(mut add) => {
                if let Some(cwd) = add.cwd.take() {
                    add.cwd = Some(env::current_dir()?.join(cwd));
                }
                Request::ScheduleAdd(add)
            }
            ScheduleAction::Ls { .. } => Request::ScheduleLs,
            ScheduleAction::Rm { name } => Request::ScheduleRm { name },
            ScheduleAction::Resume { name } => Request::ScheduleResume { name },
        },
        Action::Attach { name } => Request::Attach { name },
        Action::Status { metadata: true, .. } => Request::StatusMetadata,
        Action::Status {
            since: None,
            tickets: None,
            full,
            ..
        } => Request::Status { full },
        Action::Status { since, tickets, .. } => Request::StatusChanges {
            since,
            tickets: tickets.unwrap_or_default(),
        },
        Action::Release { name } => Request::Release { name },
        Action::Peek { name, full } => Request::Peek { name, full },
        Action::Press { name, key, expect } => Request::Press { name, key, expect },
        Action::Type { name, text, expect } => Request::Type { name, text, expect },
        Action::Hook
        | Action::Supervisor
        | Action::Roles { .. }
        | Action::Ls
        | Action::Update { .. }
        | Action::Config => {
            unreachable!()
        }
    };
    // A stopped kitchen still has saved agents, and possibly leftover agent processes or a Codex
    // thread. Close stops and retires them here as its supervisor would, without delivering a
    // queued ticket first.
    let schedules = matches!(
        request,
        Request::ScheduleAdd(_)
            | Request::ScheduleRm { .. }
            | Request::ScheduleLs
            | Request::ScheduleResume { .. }
    );
    let mut response = match stopped {
        Some(_locks) => supervisor::close_stopped(&home)?,
        // A supervisor from before the status filters or schedules refuses their op by name.
        None => platform::request(&home, &request).map_err(|e| {
            let unknown = format!("{e:#}").contains("doesn't know the request op");
            match request {
                Request::StatusChanges { .. } if unknown => anyhow::anyhow!(
                    "This kitchen's supervisor does not support status filters. Run `kitchen status --full` without filters."
                ),
                _ if schedules && unknown => anyhow::anyhow!(
                    "UNSUPPORTED: This kitchen's supervisor does not support schedules. Restart the supervisor with a version that supports `kitchen schedule`."
                ),
                _ => e,
            }
        })?,
    };
    if request == Request::ScheduleLs {
        return output(&response["schedules"]);
    }
    if wait_for_check_in
        && response["launch"].is_null()
        && response.get("attach").is_none()
        && let Some(name) = response["agent"].as_str()
    {
        wait_for_delivery(&home, name)?;
    }
    // A supervisor from an older build closes without deleting the kitchen or saying whether it did.
    if response["closed"] == true
        && response.get("deleted").is_none()
        && home.join("project.json").exists()
    {
        let id = home.file_name().unwrap_or_default().to_string_lossy();
        warnings.push(format!(
            "The kitchen wasn't deleted: its supervisor is from an older build. Run kitchen close --kitchen-id {id} again."
        ));
    }
    if !warnings.is_empty() {
        extra.insert("warnings".into(), json!(warnings));
    }
    if let Value::Object(ref mut obj) = response {
        for (key, value) in extra.clone() {
            match (obj.get_mut(&key), value) {
                (Some(Value::Array(existing)), Value::Array(more)) => existing.extend(more),
                (_, value) => {
                    obj.insert(key, value);
                }
            }
        }
    }
    if let Some(args) = response.get("attach") {
        let args: Vec<String> = serde_json::from_value(args.clone())?;
        if let Some(warnings) = response["warnings"].as_array().filter(|w| !w.is_empty()) {
            output(&json!({ "warnings": warnings }))?;
        }
        let mut command = Command::new(&args[0]);
        command.args(&args[1..]);
        return platform::exec(command);
    }
    if let Some(launch) = response.get("launch").filter(|x| !x.is_null()) {
        let launch: session::Launch = serde_json::from_value(launch.clone())?;
        if !extra.is_empty() {
            output(&Value::Object(extra))?;
        }
        // Rex restarts this terminal with `kitchen open --resume`, given a trust rule for it.
        if let Some(token) = rex_token {
            let report = || -> Result<()> {
                let kitchen = fs::canonicalize(env::current_exe()?)?;
                let argv = [
                    kitchen.to_string_lossy().into_owned(),
                    "open".into(),
                    "--resume".into(),
                ];
                platform::report_resume(&token, &argv, &project::read(&home)?.cwd)
            };
            report().map_err(|e| {
                anyhow::anyhow!(
                    "The sous did not start because Kitchen could not save the resume command in Rex. Run `kitchen open --resume` from a terminal outside Rex. ({e:#})"
                )
            })?;
        }
        return platform::run_child(launch.command());
    }
    // Launch configuration is internal; return only the command result.
    if let Value::Object(ref mut obj) = response {
        obj.remove("launch");
    }
    output(&response)
}
/// Waits until a Claude agent's delivery mod has checked in, so a hire or resume that can never
/// take tickets fails here with the supervisor's reason instead of leaving them queued.
fn wait_for_delivery(home: &std::path::Path, name: &str) -> Result<()> {
    for _ in 0..300 {
        let status = platform::request(home, &Request::Status { full: false })?;
        let rows = status["agents"].as_array().context("no agents")?;
        let row = rows
            .iter()
            .find(|r| r["name"] == name)
            .context("the agent is gone")?;
        match (row["backend"].as_str(), row["state"].as_str()) {
            (Some("claude"), Some("blocked" | "exited")) => bail!(
                "{name} can't take tickets: {}",
                row["blocked"]["reason"]
                    .as_str()
                    .unwrap_or("its Claude exited first")
            ),
            // A paused agent may not have checked in either.
            (Some("claude"), _) if row["ready"] != true => {}
            _ => return Ok(()),
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    bail!("{name} has not checked in after a minute; see kitchen status")
}
/// What a command prints for a person or a script: indented JSON. Socket lines stay one per message.
fn output(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn main() {
    // Only kitchen open reports to Rex. Claude's own hook, a cook, or anything else kitchen starts
    // must not report a resume command for the terminal in its place.
    let rex_token = env::var("OSC7577_TOKEN").ok().filter(|t| !t.is_empty());
    // SAFETY: no other thread exists yet to read the environment concurrently.
    unsafe { env::remove_var("OSC7577_TOKEN") };
    let mut args = env::args().skip(1);
    let command = loop {
        match args.next() {
            Some(arg)
                if arg == "--pretty"
                    || arg.starts_with("--kitchen=")
                    || arg.starts_with("--kitchen-id=") =>
            {
                continue;
            }
            Some(arg) if arg == "--kitchen" || arg == "--kitchen-id" => {
                args.next();
            }
            command => break command,
        }
    };
    // Rex's variables name the terminal that started the supervisor, and an agent's variables
    // the agent that ran kitchen open or update; neither it, its tmux server nor its agents run
    // as those. kitchen open and update start it without them; a supervisor started any other way,
    // such as by an older kitchen, drops them here. Each agent and Rex tab is given its own.
    if command.as_deref() == Some("supervisor") {
        for name in session::inherited_vars() {
            // SAFETY: no other thread exists yet to read the environment concurrently.
            unsafe { env::remove_var(name) };
        }
    }
    match command.as_deref() {
        Some("statusline-segment") => return,
        Some("statusline") => {
            let _ = statusline::run();
            return;
        }
        _ => {}
    }
    // A global, unmarked hook must be a silent no-op, including malformed input.
    if command.as_deref() == Some("hook") {
        let _ = claude::hook();
        return;
    }
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            if matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                print!("{e}");
                return;
            }
            eprintln!("ERR_USAGE {}", e.to_string().replace('\n', " "));
            std::process::exit(2);
        }
    };
    // A notice to a cook is a usage mistake, refused before any kitchen is looked up.
    if let Action::Ticket {
        name, notice: true, ..
    } = &cli.command
        && name != "sous"
    {
        eprintln!(
            "ERR_USAGE Use `--notice` with `kitchen ticket sous`. Remove `--notice` to send a cook a ticket."
        );
        std::process::exit(2);
    }
    if let Err(e) = run(cli, rex_token) {
        eprintln!("ERR_KITCHEN {}", format!("{e:#}").replace('\n', " "));
        std::process::exit(1);
    }
}
