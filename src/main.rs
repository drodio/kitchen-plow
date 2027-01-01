mod acp;
mod agy;
mod attempt;
mod binding;
mod claude;
mod codex;
mod context;
mod hermes;
mod hold;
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
mod transcript;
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
    about = "Run a team of Claude Code and Codex agents in tmux, led by a session you talk to."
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
        /// Agent runtime of a new kitchen's sous, claude or codex. To change it later, use kitchen lead-model --backend.
        #[arg(long, value_enum, conflicts_with = "resume")]
        backend: Option<session::Backend>,
        /// Model of the new sous.
        #[arg(long)]
        model: Option<String>,
        /// Reasoning effort of the new sous.
        #[arg(long)]
        effort: Option<String>,
    },
    /// Stop the kitchen and delete its agents, their conversations, notes, tickets and reports. Your project files and the wiki are kept.
    ///
    /// If kitchen open NAME added this kitchen's worktree, close also removes it, unless an agent is still running, it has uncommitted, untracked or ignored files, or its detached HEAD is on no branch or tag. The branch is never deleted.
    Close,
    /// Stop the kitchen and save its agents’ conversations, queued tickets, and notes for `kitchen open --resume`.
    Suspend,
    /// Hand out no more tickets, reports or scheduled runs until `kitchen lift-hold` names this ID.
    ///
    /// Agents keep running, new tickets queue, and the hold outlives a restart. Works on a stopped kitchen too. The answer lists the unfinished tickets that had already been handed over; if it is lost, run the same command again.
    Hold {
        /// An ID you choose, one for each stop.
        id: String,
    },
    /// Remove one hold. Work goes out again once no hold is left.
    LiftHold {
        /// The ID given to `kitchen hold`.
        id: String,
    },
    /// Bring a stopped kitchen's agents back with their own conversations, or change nothing.
    ///
    /// Never starts a new conversation. The answer's `code` says how it went. Work waits until `kitchen start-delivery` names the answer's `attempt`.
    ResumeOnly,
    /// Undo an interrupted model/account change and resume the original conversation.
    /// Work stays held until start-delivery names the committed attempt.
    RecoverChange {
        /// Ask the running supervisor whether it supports recovery; starts and changes nothing.
        #[arg(long)]
        check: bool,
    },
    /// Start the sous of a stopped kitchen on a new conversation, for a person who asked for one.
    ///
    /// The old conversation can't be gone back to afterwards; its record is kept in archive.jsonl. Notes, cooks and waiting tickets stay. If the new sous doesn't start, nothing changes. A sous on Codex can't start over yet. Programs and agents never run this on their own. The answer is like that of `kitchen resume-only`.
    StartOver,
    /// Hand out the work that waited for a recovery's release. Refused, with a code, while the kitchen is held or if another recovery came since.
    StartDelivery {
        /// The recovery's attempt ID, `awaiting_release` in `kitchen ls`.
        attempt: String,
    },
    /// Launch a cook; use kitchen roles to list roles.
    Hire {
        /// Agent runtime.
        #[arg(long, value_enum, default_value = "claude")]
        backend: session::Backend,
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
        /// Model provider for a Codex cook: its ID under model_providers in your Codex config.toml. Pass the provider's model ID with --model.
        #[arg(long)]
        provider: Option<String>,
        /// Run a Claude or Codex cook under an account named in kitchen.json's accounts.
        #[arg(long)]
        account: Option<String>,
    },
    /// Stop a cook and mark its outstanding work interrupted.
    ClockOut {
        name: String,
        /// Refuse if the cook is not idle or has unfinished work.
        #[arg(long)]
        idle_only: bool,
    },
    /// Move a Claude cook to another kitchen.json account, keeping its conversation: it relaunches
    /// there once its current turn ends (a paused cook moves at once). Without --account it moves
    /// back to your own login.
    Move {
        name: String,
        #[arg(long)]
        account: Option<String>,
        /// Resume the sous on the new account now, interrupting any active turn.
        #[arg(long)]
        cutover: bool,
        /// Require a supervisor with transactional change recovery.
        #[arg(long, requires = "cutover")]
        recoverable: bool,
    },
    /// Run the sous on MODEL, keeping its conversation, account, waiting tickets and unread
    /// reports. A Claude sous restarts now, interrupting any active turn; a Codex sous takes the
    /// model from its next turn.
    ///
    /// With --backend the sous moves between Claude and Codex, which can't open each other's
    /// conversations: the new sous starts a fresh one from a handoff that kitchen writes, with the
    /// waiting tickets and unread reports. If it can't start, the old sous comes back.
    LeadModel {
        /// A model the sous's backend takes, such as opus or sol; default is Claude Code's own
        /// default. With --backend, omit it for the model the sous last had there.
        #[arg(required_unless_present = "backend")]
        model: Option<String>,
        /// Move the sous to claude or codex.
        #[arg(long, value_enum)]
        backend: Option<session::Backend>,
        /// Reasoning effort on the new backend; omit it for what the sous last had there.
        #[arg(long, requires = "backend")]
        effort: Option<String>,
        /// Require a supervisor with transactional change recovery.
        #[arg(long, conflicts_with = "backend")]
        recoverable: bool,
    },
    /// Save the Claude login an agent's account is signed in to now as the agent's own. Kitchen
    /// then refuses to start it on any other login.
    ConfirmAccount { name: String },
    /// Restart an agent that `kitchen status` shows held for a turn kitchen never saw end, keeping
    /// its conversation. If that turn is still running, this ends it. Other agents aren't touched.
    Restart { name: String },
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
        /// Show each current agent's held ticket and latest report that isn't archived. Requires --full.
        #[arg(long, requires = "full", conflicts_with_all = ["since", "tickets"])]
        latest: bool,
    },
    /// List cook roles.
    Roles {
        /// Print the roles as an AI Catalog.
        #[arg(long)]
        json: bool,
    },
    /// Show this kitchen's permissions setting and the file it came from.
    Config,
    /// List known kitchens and running supervisors, what each kitchen's saved state says, and the
    /// formats and commands this build has. Asks no supervisor. Checks a running kitchen's session
    /// host for its attach command, and may create Kitchen's home and runtime folders.
    Ls,
    /// Free a cook that is idle on screen but still holds a ticket, is paused or is blocked:
    /// its open ticket is reported interrupted and its queue moves on.
    Release { name: String },
    /// Send a ticket again that may not have finished. It keeps its ID and place in the queue, and
    /// its agent is told an earlier attempt may have run. Refused while that attempt still runs, or
    /// once the ticket has finished.
    Resend {
        /// The ticket's ID, as `kitchen status --full` shows it.
        ticket: String,
        /// Send it only if N is still its latest attempt, by the `number` in `kitchen status
        /// --full`. Otherwise nothing changes, and the answer names the latest.
        #[arg(long, value_name = "N")]
        after: Option<u32>,
    },
    /// Take back a ticket that still waits in the queue, so its agent never gets it. No report
    /// comes. Refused once the ticket has gone to its agent or has ended.
    Withdraw {
        /// The ticket's ID, as `kitchen ticket` printed it.
        ticket: String,
    },
    /// Show an agent in the session host. Omit NAME to show the kitchen's session. In tmux, press Ctrl-b, then d, to leave.
    Attach { name: Option<String> },
    /// Show agent state and screen lines as JSON.
    Peek {
        name: String,
        /// Include all available scrollback.
        #[arg(long)]
        full: bool,
    },
    /// Show what was said to a Claude or Codex agent and what it said, as JSON turns without tool
    /// calls or their output.
    ///
    /// Without --since it prints no turns, only the cursor for now: pass that to the next call.
    /// `more: true` means further turns wait behind the new cursor.
    Transcript {
        name: String,
        /// Print the turns after the cursor from an earlier `kitchen transcript` of this agent.
        #[arg(long)]
        since: Option<String>,
    },
    /// Press one key when the expected text is present.
    Press {
        name: String,
        /// One letter or digit, Enter, Escape, Up, Down, Left, Right, or Tab.
        key: String,
        /// Text that must be present in the visible pane before pressing the key.
        #[arg(long)]
        expect: String,
        /// Press only while the agent is still this session: its `execution` in `kitchen status --full`.
        #[arg(long, value_name = "ID")]
        execution: Option<String>,
        /// Press only while Claude's dialog with this mark is still open: the text of
        /// `agents/EXECUTION/mailbox/dialog` in the kitchen's folder. A dialog that opens
        /// after another closes has a mark of its own. The file is updated about once a second, so
        /// name a line only the right dialog has in `--expect` too.
        #[arg(long, value_name = "MARK", requires = "execution")]
        dialog: Option<String>,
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
fn home() -> Result<PathBuf> {
    let p = env::var_os("KITCHEN_HOME")
        .map(PathBuf::from)
        .unwrap_or(PathBuf::from(env::var_os("HOME").context("HOME is not set")?).join(".kitchen"));
    fs::create_dir_all(&p)?;
    Ok(fs::canonicalize(p)?)
}
/// The locks that keep any supervisor of kitchen `home` from starting, or None while one runs.
fn lock_stopped(
    home: &std::path::Path,
) -> Result<Option<(platform::KitchenLock, platform::KitchenLock)>> {
    let Some(lifecycle) = project::lock_for_open(home)? else {
        return Ok(None);
    };
    Ok(platform::lock_supervisor(home)?.map(|own| (lifecycle, own)))
}
/// What a supervisor started by `kitchen resume-only` keeps of its caller's environment: enough to
/// find the agents' programs and the person's own files. Logins come from the saved kitchen.
const KEPT_VARS: &[&str] = &[
    "HOME",
    "PATH",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TZ",
    "SSH_AUTH_SOCK",
    "KITCHEN_HOME",
    "KITCHEN_RUNTIME_DIR",
];
fn kept(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    KEPT_VARS.contains(&name.as_ref())
        || (cfg!(feature = "test-host") && name.starts_with("KITCHEN_TEST_"))
}
/// Starts kitchen `home`'s supervisor for `start` if none answers, and says whether it did.
fn ensure_supervisor(
    home: &std::path::Path,
    exe: &std::path::Path,
    start: supervisor::Start,
) -> Result<bool> {
    crate::runtime::socket_path(home, "control.sock")?;
    if platform::answers(home) {
        return Ok(false);
    }
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("supervisor.log"))?;
    let mut command = Command::new(exe);
    if start == supervisor::Start::ResumeOnly {
        command
            .env_clear()
            .envs(env::vars_os().filter(|(name, _)| kept(name)));
    }
    for name in session::inherited_vars() {
        command.env_remove(name);
    }
    command
        .arg("supervisor")
        .env("KITCHEN_INSTANCE", home)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    if let Some(name) = start.name() {
        command.env(supervisor::Start::ENV, name);
    }
    platform::detach(&mut command);
    let mut child = command.spawn()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        if platform::answers(home) {
            return Ok(true);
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
/// Runs `kitchen resume-only` or `kitchen start-over`, as `request` says, on kitchen `home`.
/// Several may run at once: one supervisor takes the kitchen's locks, and the others' callers ask
/// that one.
fn recover(home: &std::path::Path, request: &Request) -> Result<Value> {
    use supervisor::recovery::{coded, unsupported};
    let exe = fs::canonicalize(env::current_exe()?)?;
    // A person's own shell can hold what their login needs, as for kitchen open.
    let start = match request {
        Request::StartOver => supervisor::Start::Afresh,
        _ => supervisor::Start::ResumeOnly,
    };
    let patience = Duration::from_secs(20);
    let mut deadline = std::time::Instant::now() + patience;
    let mut failures = 0;
    loop {
        if let Some(answer) = unsupported(home)? {
            return Ok(answer);
        }
        let asked = std::time::Instant::now();
        match ensure_supervisor(home, &exe, start) {
            // Longer than its checks and the wait for the check-in can take together.
            Ok(_) => match platform::answer(home, request, Duration::from_secs(240)) {
                Some(Err(e)) if format!("{e:#}").contains("UNSUPPORTED") => {
                    return Ok(coded("version_unsupported", format!("{e:#}")));
                }
                Some(answer) => return answer,
                // It was ending as we asked, or was killed while we waited for its answer.
                None if asked.elapsed() < Duration::from_secs(1) => {}
                None => {
                    failures += 1;
                    if failures >= 3 {
                        bail!(
                            "kitchen's supervisor ended three times without an answer; see supervisor.log in {}",
                            home.display()
                        );
                    }
                    deadline = std::time::Instant::now() + patience;
                }
            },
            Err(e) => {
                // One that lost the locks to another caller's is no failure.
                failures += u32::from(platform::lock_kitchen(home, Duration::ZERO).is_ok());
                if failures >= 3 {
                    return Err(e);
                }
            }
        }
        if std::time::Instant::now() >= deadline {
            let text = "Something else is using this kitchen and gave no answer.";
            return Ok(coded("busy", text));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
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
/// The commands this build has, so a caller can tell whether one exists without running it.
fn operations() -> Vec<String> {
    <Cli as clap::CommandFactory>::command()
        .get_subcommands()
        .filter(|command| !command.is_hide_set())
        .map(|command| command.get_name().to_owned())
        .collect()
}
fn run(cli: Cli, rex_token: Option<String>) -> Result<()> {
    // Global flags can sit on either side of the subcommand, where clap doesn't check conflicts.
    if cli.kitchen.is_some() && cli.kitchen_id.is_some() {
        bail!("Refused: pass --kitchen NAME or --kitchen-id ID, not both.");
    }
    let root = home()?;
    if matches!(cli.command, Action::Ls) {
        let mut listed = project::list(&root)?;
        listed["formats"] = json!(protocol::FORMATS);
        listed["operations"] = json!(operations());
        return output(&listed);
    }
    if let Action::Update {
        restart_supervisors,
    } = cli.command
    {
        return output(&update::run(&root, restart_supervisors)?);
    }
    if matches!(cli.command, Action::Supervisor) {
        let start = supervisor::Start::named(env::var_os(supervisor::Start::ENV));
        // Its agents are given kitchen's variables, and this one is only for it.
        // SAFETY: no other thread exists yet to read the environment concurrently.
        unsafe { env::remove_var(supervisor::Start::ENV) };
        return supervisor::run(&PathBuf::from(env::var("KITCHEN_INSTANCE")?), start);
    }
    let (home, created) = match &cli.command {
        Action::Open {
            name: Some(name), ..
        } => {
            let flag = if cli.kitchen_id.is_some() {
                Some("--kitchen-id")
            } else {
                cli.kitchen.as_ref().map(|_| "--kitchen")
            };
            if let Some(flag) = flag {
                bail!("kitchen open NAME selects its own kitchen; drop {flag}");
            }
            project::open_worktree(&root, &env::current_dir()?, name)?
        }
        _ if let Some(id) = &cli.kitchen_id => (project::by_id(&root, id)?, false),
        // With no kitchen here, only the built-in roles are listed.
        Action::Roles { json } if cli.kitchen.is_none() => {
            let home = project::nearest(&root, &env::current_dir()?)?;
            return output(&roles(*json, home.as_deref())?);
        }
        command => project::resolve(
            &root,
            cli.kitchen.as_deref(),
            &env::current_dir()?,
            match command {
                Action::Open { resume: true, .. } => project::Lookup::Resume,
                Action::Open { .. } => project::Lookup::Open,
                _ => project::Lookup::Find,
            },
        )?,
    };
    if let Action::Roles { json } = &cli.command {
        return output(&roles(*json, Some(&home))?);
    }
    if matches!(cli.command, Action::Config) {
        return output(&serde_json::to_value(settings::for_kitchen(&home)?)?);
    }
    if let Action::RecoverChange { check } = &cli.command {
        if *check {
            let answer =
                platform::answer(&home, &Request::CheckChangeRecovery, Duration::from_secs(5))
                    .context("the supervisor is not available to confirm safe change recovery")??;
            return output(&answer);
        }
        return output(&recover(&home, &Request::RecoverChange)?);
    }
    if matches!(cli.command, Action::ResumeOnly) {
        return output(&recover(&home, &Request::ResumeOnly)?);
    }
    if matches!(cli.command, Action::StartOver) {
        return output(&recover(&home, &Request::StartOver)?);
    }
    let mut warnings = Vec::new();
    let mut extra = serde_json::Map::new();
    let mut transcript_since = None;
    let mut stopped = None;
    let mut started = false;
    let mut attach_codex = false;
    let wait_for_check_in = matches!(
        cli.command,
        Action::Hire { .. } | Action::Open { no_wait: false, .. }
    );
    let request = match cli.command {
        Action::Open {
            name: _,
            detach,
            no_wait,
            resume,
            backend,
            model,
            effort,
        } => {
            let on_codex = match backend {
                Some(session::Backend::Codex) => true,
                None | Some(session::Backend::Claude) => false,
                Some(_) => bail!("the sous runs on claude or codex"),
            };
            // Held while this open writes the kitchen's files, so a close deleting the kitchen
            // finishes first; released before the supervisor starts, since it takes it too.
            let lock = project::lock_for_open(&home)?;
            if !home.join("project.json").exists() {
                bail!("kitchen close just deleted this kitchen; run kitchen open again");
            }
            // Before anything is written: saved state this build can't read stays as it is.
            supervisor::load(&home).context("the kitchen was not opened or changed")?;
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
            let start = if resume || on_codex {
                supervisor::Start::Usual
            } else {
                supervisor::Start::Open
            };
            started = ensure_supervisor(&home, &fs::canonicalize(env::current_exe()?)?, start)?;
            // From a terminal, a kitchen that is already running shows its sous instead of an answer.
            let attach = !detach && std::io::stdin().is_terminal();
            let cwd = project::read(&home)?.cwd;
            attach_codex = on_codex && attach;
            if on_codex {
                Request::OpenCodex { model, effort, cwd }
            } else {
                Request::Open {
                    resume,
                    attach,
                    model,
                    effort,
                    cwd,
                    terminal_pid: (!detach).then(std::process::id),
                    wait: detach && !no_wait,
                }
            }
        }
        Action::Close => {
            project::check_deletable(&root, &home)?;
            // With no supervisor running, close holds the lifecycle lock and the lock older
            // supervisors take, from before the on-close hook through deletion, so no open or
            // supervisor of any build starts in between.
            stopped = lock_stopped(&home)?;
            warnings.extend(project::script(&home, "on-close"));
            Request::Close
        }
        Action::Suspend => Request::Suspend,
        Action::Hold { id } => {
            stopped = lock_stopped(&home)?;
            Request::Hold { id }
        }
        Action::LiftHold { id } => {
            stopped = lock_stopped(&home)?;
            Request::LiftHold { id }
        }
        Action::StartDelivery { attempt } => Request::StartDelivery { attempt },
        Action::Hire {
            backend,
            name,
            role,
            cwd,
            model,
            effort,
            provider,
            account,
        } => {
            kitchen_json::read(&home)?;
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
            match provider {
                None => Request::Hire {
                    backend,
                    name,
                    role,
                    cwd,
                    model,
                    effort,
                    account,
                },
                Some(_) if backend != session::Backend::Codex => {
                    bail!("--provider is for Codex cooks; add --backend codex")
                }
                Some(provider) => Request::HireOnProvider {
                    provider,
                    model: model.context("--provider needs the provider's model ID in --model; Codex's default is an OpenAI model")?,
                    name,
                    role,
                    cwd,
                    effort,
                    account,
                },
            }
        }
        Action::ClockOut { name, idle_only } => {
            if idle_only {
                Request::ClockOutIdle { name }
            } else {
                Request::ClockOut { name }
            }
        }
        Action::Move {
            name,
            account,
            cutover,
            recoverable,
        } => {
            if recoverable {
                Request::RecoverableCutover { name, account }
            } else if cutover {
                Request::Cutover { name, account }
            } else {
                Request::Move { name, account }
            }
        }
        Action::LeadModel {
            model,
            backend: Some(backend),
            effort,
            ..
        } => Request::LeadBackend {
            backend,
            model,
            effort,
        },
        Action::LeadModel {
            model, recoverable, ..
        } => {
            let model = model.context("name a model")?;
            if recoverable {
                Request::RecoverableLeadModel { model }
            } else {
                Request::LeadModel { model }
            }
        }
        Action::ConfirmAccount { name } => Request::ConfirmAccount { name },
        Action::Restart { name } => Request::Restart { name },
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
            // A cook's ticket names its sender: an agent of this kitchen or another, or a shell.
            let from = (name != "sous")
                .then(|| -> Result<String> {
                    let agent = env::var("KITCHEN_AGENT").unwrap_or_else(|_| "sous".into());
                    Ok(match project::agent_instance(&root)? {
                        Some(own) if own == fs::canonicalize(&home)? => agent,
                        Some(own) => format!("{}/{agent}", project::read(&own)?.name),
                        None => "outside".into(),
                    })
                })
                .transpose()?;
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
        Action::Status { latest: true, .. } => Request::StatusLatest,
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
        Action::Resend {
            ticket,
            after: None,
        } => Request::Resend { ticket },
        Action::Resend {
            ticket,
            after: Some(after),
        } => Request::ResendAfter { ticket, after },
        Action::Withdraw { ticket } => Request::Withdraw { ticket },
        Action::Peek { name, full } => Request::Peek { name, full },
        Action::Transcript { name, since } => {
            transcript_since = since;
            Request::Transcript { name }
        }
        Action::Press {
            name,
            key,
            expect,
            execution,
            dialog,
        } => match execution {
            Some(execution) => Request::PressIn {
                name,
                key,
                expect,
                execution,
                dialog,
            },
            None => Request::Press { name, key, expect },
        },
        Action::Type { name, text, expect } => Request::Type { name, text, expect },
        Action::Hook
        | Action::Supervisor
        | Action::Roles { .. }
        | Action::Ls
        | Action::ResumeOnly
        | Action::RecoverChange { .. }
        | Action::StartOver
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
    // An answer to another kitchen is saved over there, so this kitchen notes on the ticket that one
    // is about to go, and then that it arrived. A supervisor too old to note it doesn't stop it.
    let answering = match &request {
        Request::Ticket {
            origin: Some(own),
            reply_to: Some(ticket),
            ..
        } => Some((own.clone(), ticket.clone(), fs::canonicalize(&home)?)),
        _ => None,
    };
    let note = |taken| {
        if let Some((own, ticket, to)) = answering.clone() {
            let _ = platform::request(&own, &Request::Replying { ticket, to, taken });
        }
    };
    note(false);
    let mut response = match stopped {
        Some(_locks) if request == Request::Close => supervisor::close_stopped(&home)?,
        Some(_locks) => supervisor::hold_stopped(&home, &request)?,
        // A supervisor from before the status filters or schedules refuses their op by name.
        None => platform::request_timeout(&home, &request, answer_within(&request)).map_err(|e| {
            if started && matches!(request, Request::Open { resume: false, .. }) {
                // The supervisor started for this open exits with it; the next open needs it gone.
                let _ = platform::lock_kitchen(&home, Duration::from_secs(5));
            }
            let unknown = format!("{e:#}").contains("doesn't know the request op");
            match request {
                Request::StatusChanges { .. } | Request::StatusLatest if unknown => anyhow::anyhow!(
                    "This kitchen's supervisor does not support this status filter. Run `kitchen status --full` without filters."
                ),
                Request::Transcript { .. } if unknown => anyhow::anyhow!(
                    "UNSUPPORTED: This kitchen's supervisor does not support transcripts. Restart the supervisor with a version that supports `kitchen transcript`."
                ),
                _ if schedules && unknown => anyhow::anyhow!(
                    "UNSUPPORTED: This kitchen's supervisor does not support schedules. Restart the supervisor with a version that supports `kitchen schedule`."
                ),
                _ => e,
            }
        })?,
    };
    note(true);
    if matches!(request, Request::Transcript { .. }) {
        let source = serde_json::from_value(response)?;
        return output(&transcript::read(&source, transcript_since.as_deref())?);
    }
    if request == Request::ScheduleLs {
        return output(&response["schedules"]);
    }
    if wait_for_check_in
        && response["launch"].is_null()
        && response.get("attach").is_none()
        && response["already_running"] != true
        && let Some(name) = response["agent"].as_str()
    {
        wait_for_delivery(&home, name)?;
    }
    if attach_codex {
        // Codex runs the sous's role turn before it has a window to show.
        let sous = Some("sous".into());
        response = platform::request(&home, &Request::Attach { name: sous })?;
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
/// How long the supervisor may take to answer. A plain open covers the sign-in check and the wait
/// for its sous to check in, each up to 30 seconds, so the CLI never gives up on one that succeeds.
fn answer_within(request: &Request) -> Duration {
    match request {
        // The sign-in check alone may take 30 seconds.
        Request::Open { resume: false, .. } | Request::LeadBackend { .. } => {
            Duration::from_secs(120)
        }
        _ => Duration::from_secs(20),
    }
}
/// Waits until a Claude agent's delivery mod has checked in, so a hire or resume that can never
/// take tickets fails here with the supervisor's reason instead of leaving them queued.
fn wait_for_delivery(home: &std::path::Path, name: &str) -> Result<()> {
    let started = std::time::Instant::now();
    loop {
        let status = platform::request(home, &Request::Status { full: false })?;
        let rows = status["agents"].as_array().context("no agents")?;
        let row = rows
            .iter()
            .find(|r| r["name"] == name)
            .context("the agent is gone")?;
        let mut wait = 60;
        match (row["backend"].as_str(), row["state"].as_str()) {
            (Some("claude"), Some("blocked" | "exited")) => bail!(
                "{name} can't take tickets: {}",
                row["blocked"]["reason"]
                    .as_str()
                    .unwrap_or("its Claude exited first")
            ),
            // It is up, and what Codex refuses for now is kept.
            (Some("codex"), _) if row["blocked"]["id"] == "codex-refuses" => return Ok(()),
            (Some("codex"), Some("blocked" | "exited" | "paused")) if name == "sous" => bail!(
                "sous can't take tickets: {}",
                row["blocked"]["reason"]
                    .as_str()
                    .unwrap_or("see kitchen status --full")
            ),
            // A paused agent may not have checked in either.
            (Some("claude"), _) if row["ready"] != true => {}
            // Its role turn comes before its window opens.
            (Some("codex"), _) if name == "sous" && row["ready"] != true => wait = 240,
            _ => return Ok(()),
        }
        if started.elapsed() >= Duration::from_secs(wait) {
            bail!("{name} has not checked in after {wait} seconds; see kitchen status");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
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
        if let Some(home) = env::var_os(codex::DEFAULT_HOME) {
            // SAFETY: as above.
            unsafe {
                env::set_var("CODEX_HOME", home);
                env::remove_var(codex::DEFAULT_HOME);
            }
        }
        if let Some(home) = env::var_os("KITCHEN_INSTANCE") {
            // SAFETY: as above.
            unsafe { binding::restore_environment(&PathBuf::from(home)) };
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
