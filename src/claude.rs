use crate::attempt::EndedBy;
use crate::session::{Adapter, Backend, Events, Lifecycle, Taken};
use crate::state::{Agent, BlockKind, CutoverPhase, Report, State, Ticket};
use crate::{
    binding::{self, Binding, Folder, Refusal, Who},
    platform,
    session::Launch,
    settings::Permissions,
};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

pub struct Event<'a> {
    pub execution: &'a str,
    pub session: &'a str,
    pub owned: bool,
    pub transcript: Option<&'a str>,
    /// Claude says its session is a copy of another one.
    pub forked: bool,
    pub kind: Lifecycle<'a>,
}
/// The attempt a ticket's prompt says it is, from the one line where `deliver` writes that. The
/// ticket's own text below it may quote another's.
fn sent_again(prompt: &str) -> Option<u32> {
    let mut lines = prompt.lines();
    lines.find(|l| l.starts_with("Kitchen ticket "))?;
    lines.next().filter(|l| l.starts_with("From: "))?;
    let line = lines.next()?;
    let reply = [ANSWER, REPLY, NOTICE].iter().any(|r| line.starts_with(r));
    crate::attempt::noted(if reply { lines.next()? } else { line })
}
pub fn decode<'a>(event: &'a Value, key: &'a str) -> Option<Event<'a>> {
    let p = &event["payload"];
    let prompt = p["prompt_id"].as_str();
    let session = p["session_id"].as_str()?;
    let kind = match p["hook_event_name"].as_str()? {
        "SessionStart" => Lifecycle::Started { session },
        "UserPromptSubmit" => Lifecycle::Prompt {
            prompt,
            attempt: sent_again(p["prompt"].as_str().unwrap_or("")),
            tickets: p["prompt"]
                .as_str()
                .unwrap_or("")
                .lines()
                .filter_map(|line| line.strip_prefix("Kitchen ticket "))
                .collect(),
        },
        "Stop" => {
            let mut text = p["last_assistant_message"]
                .as_str()
                .unwrap_or("turn finished without a report")
                .to_owned();
            let silent = text == "SILENT";
            if let Some(tasks) = p["background_tasks"].as_array().filter(|t| !t.is_empty()) {
                // A command can be long, and the same list comes with every report while it runs.
                let mut tasks = tasks.clone();
                for task in tasks.iter_mut().filter_map(Value::as_object_mut) {
                    task.remove("command");
                }
                text.push_str(&format!("\n\nBackground work remains: {}. The turn has finished; these tasks are not awaited.", serde_json::to_string(&tasks).unwrap()));
            }
            Lifecycle::Finished {
                silent,
                prompt: prompt?,
                text,
            }
        }
        "StopFailure" => Lifecycle::Failed {
            key,
            prompt,
            text: format!(
                "{}: {}",
                p["error"].as_str().unwrap_or("turn failed"),
                p["error_details"]
                    .as_str()
                    .or(p["last_assistant_message"].as_str())
                    .unwrap_or("no details supplied")
            ),
        },
        "PermissionRequest" | "Notification"
            if p["hook_event_name"] == "PermissionRequest"
                || p["notification_type"] == "permission_prompt" =>
        {
            Lifecycle::Blocked {
                again: p["hook_event_name"] == "Notification",
                prompt: prompt?,
                text: format!(
                    "Claude blocked, needs approval: {}",
                    p["message"]
                        .as_str()
                        .or(p["tool_name"].as_str())
                        .unwrap_or("PermissionRequest")
                ),
            }
        }
        "Interrupt" => Lifecycle::TurnFinished {
            id: prompt?.into(),
            outcome: "interrupted".into(),
            text: format!(
                "The turn was interrupted before it finished ({}).",
                p["reason"].as_str().unwrap_or("other")
            ),
            silent: false,
            // An older Claude names no source.
            ended_by: matches!(p["source"].as_str(), None | Some("user"))
                .then_some(EndedBy::Interrupt),
        },
        "SessionEnd" => Lifecycle::Ended,
        _ => return None,
    };
    Some(Event {
        execution: event["execution"].as_str()?,
        session,
        owned: event["owned"].as_bool().unwrap_or(false),
        transcript: p["transcript_path"].as_str(),
        forked: p["source"] == "fork",
        kind,
    })
}

/// Turns one spooled hook into facts about the agent whose execution sent it. Hooks from a
/// replaced execution or a nested session are dropped.
pub fn signals<'a>(state: &State, event: &'a Value, key: &'a str) -> Events<'a> {
    let Some(e) = decode(event, key) else {
        return vec![];
    };
    let Some(a) = state.agents.values().find(|a| a.execution == e.execution) else {
        return vec![];
    };
    if a.cutover.as_ref().is_some_and(|p| p.failed_replacement) {
        return vec![];
    }
    let started = matches!(e.kind, Lifecycle::Started { .. });
    let current = a.conversation();
    if e.session != current && !(started && e.owned) {
        return vec![];
    }
    // A fork is a copy of the conversation the agent is in: the one it was resumed on, if it has
    // named no other yet. It is held as a copy until its file exists. A lead being moved that has
    // named its conversation should make no other, so there it counts as a different one.
    let named = (a.cutover.as_ref()).is_some_and(|p| p.phase == CutoverPhase::AwaitingMailbox);
    if let (true, true, false, Some(transcript)) = (started, e.forked, named, e.transcript)
        && e.session != current
    {
        let session = e.session;
        let copied = Lifecycle::Copied {
            session,
            transcript,
        };
        return vec![(a.name.clone(), copied)];
    }
    let mut facts = Vec::new();
    let in_copy = a.copy.as_ref().is_some_and(|c| c.session == e.session);
    if let Some(path) = e.transcript.filter(|_| {
        !in_copy
            && (!a.cutover.as_ref().is_some_and(|p| p.checking_replacement())
                || e.session == current)
    }) {
        facts.push((a.name.clone(), Lifecycle::Transcript(path)));
    }
    facts.push((a.name.clone(), e.kind));
    facts
}

/// A ticket as `agent` reads it: who it is from and how to answer it, then its text.
pub fn envelope(agent: &Agent, t: &Ticket) -> String {
    let sender = t.origin.as_ref().and_then(|p| crate::project::read(p).ok());
    let selector = t
        .origin
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|id| id.to_string_lossy());
    let reply = match (&t.reply_to, &selector) {
        _ if t.notice => format!("\n{NOTICE}"),
        (Some(id), _) => {
            format!("\n{ANSWER}{id}. This is not a new work ticket; do not answer it.")
        }
        (None, Some(p)) => format!(
            "\n{REPLY}kitchen ticket sous --kitchen-id {} --reply-to {} \"your answer\"",
            platform::quote(p),
            t.id
        ),
        _ => String::new(),
    };
    // A ticket to the sous with no sending kitchen came from a shell or a script; the sous role
    // says how to answer one.
    let outside = agent.name == "sous" && t.origin.is_none();
    let sender = match (&t.from, sender) {
        (Some(from), _) => from.clone(),
        (None, Some(p)) => format!("{}/sous", p.name),
        (None, None) if outside => "outside".into(),
        (None, None) => "sous".into(),
    };
    let short = crate::state::short(&t.id);
    // kitchen-view (plugin-view/hooks/view.tsx) draws the row from this text's layout.
    let again = t.sent_again_note();
    format!(
        "Kitchen ticket {short}\nFrom: {sender}{reply}\n{again}{}",
        t.text
    )
}

pub struct Claude;
impl Adapter for Claude {
    fn hire(&mut self, home: &Path, _: &State, agent: &mut Agent) -> Result<Option<Launch>> {
        agent.binding = Some(bind(home, agent, &agent.account, check_login)?);
        self.launch(home, agent, false).map(Some)
    }
    fn reopen(&mut self, _: &Path, _: &State, agent: &Agent) -> Result<()> {
        if !can_resume(agent) {
            bail!("saved transcript file is missing");
        }
        Ok(())
    }
    fn launch(&mut self, home: &Path, agent: &Agent, resume: bool) -> Result<Launch> {
        launch(home, agent, agent.session.as_deref().filter(|_| resume))
    }
    fn turns_outlive_ui(&self) -> bool {
        false
    }
    fn accepts_tickets(&self, _: &Agent) -> bool {
        true
    }
    fn deliver(&mut self, home: &Path, agent: &Agent, t: &Ticket) -> Result<Option<String>> {
        post(home, agent, &t.delivery_key(), &envelope(agent, t))?;
        Ok(None)
    }
    fn context(&self, home: &Path, agent: &Agent) -> Option<crate::context::Usage> {
        crate::context::read(home, &agent.execution)
    }
    /// Reads each Claude execution's mailbox for its mod's check-in and its ticket's outcome.
    fn poll(&mut self, home: &Path, state: &State) -> Result<Events<'static>> {
        let mut facts = Vec::new();
        for a in state
            .agents
            .values()
            .filter(|a| a.backend == Backend::Claude)
        {
            let checked_in = a.startup_deadline.is_some() && mod_ready(home, a);
            if checked_in {
                facts.push((a.name.clone(), Lifecycle::CheckedIn));
            }
            // The sous is never blocked by a Stop or a dialog: its mod still holds its deliveries.
            if a.name != "sous" {
                let mark = |id: &str| fs::read_to_string(mailbox(home, a).join(id)).ok();
                let blocked = |id: &str| a.blocked.as_ref().is_some_and(|b| b.id == id);
                let (stopped, dialog) = (mark(STOPPED), mark(DIALOG));
                // A failed start or restart comes first; a dialog still open after it is told then.
                let unstarted = a.blocked.as_ref().and_then(|b| b.kind) == Some(BlockKind::Startup)
                    && !checked_in;
                // Each is told only when the block in place differs, and a hold that ended goes
                // first, so the other takes over in the same poll and no ticket is sent between
                // them. A dialog shows over a Stop: the Stop's advice is to type and press Enter,
                // which could answer the dialog.
                let mut holds = Vec::new();
                if blocked(STOPPED) && stopped.is_none() {
                    holds.push(Lifecycle::Stopped(None));
                }
                if blocked(DIALOG) && dialog.is_none() {
                    holds.push(Lifecycle::Dialog(None));
                }
                if dialog.is_some() {
                    if !blocked(DIALOG) && !unstarted {
                        holds.push(Lifecycle::Dialog(dialog));
                    }
                } else if let Some(mark) = stopped
                    && !blocked(STOPPED)
                {
                    // Behind another block a Stop is told once, not saved again on every poll. The
                    // dialog that just closed covers it no longer.
                    let covered = a.blocked.is_some() && !a.is_stalled() && !blocked(DIALOG);
                    let key = stop_key(&mark);
                    let told = |r: &Report| r.cook == a.name && r.prompt.as_ref() == Some(&key);
                    if !covered || !state.reports.iter().any(told) {
                        holds.push(Lifecycle::Stopped(Some(mark)));
                    }
                }
                facts.extend(holds.into_iter().map(|hold| (a.name.clone(), hold)));
            }
            let Some(t) = state.tickets.iter().find(|t| t.is_posted_to(a)) else {
                continue;
            };
            let key = t.delivery_key();
            let taken = match pickup(home, a, &key) {
                Pickup::Accepted => Taken::Accepted,
                Pickup::NotSubmitted(why) => Taken::NotSubmitted(why),
                Pickup::Unknown(why) => Taken::Unknown(why),
                // Only a stalled ticket is queued while posted.
                Pickup::Claimed if t.status == "queued" => {
                    let ticket = t.id.clone();
                    facts.push((a.name.clone(), Lifecycle::Claimed { ticket }));
                    continue;
                }
                // Once the agent is blocked or its ticket turn started, the event changes nothing.
                Pickup::Claimed
                    if claimed_for(home, a, &key) > Some(UNCONFIRMED)
                        && (a.name == "sous"
                            || (a.ticket_prompt.is_none() && a.blocked.is_none())) =>
                {
                    let ticket = t.id.clone();
                    facts.push((a.name.clone(), Lifecycle::Unconfirmed { ticket }));
                    continue;
                }
                // The mod claims within a second, or a minute behind a slow submit, so a post
                // older than that means its polling stopped. The sous is left to its own checks.
                Pickup::Waiting
                    if a.name != "sous"
                        && a.blocked.is_none()
                        && posted_for(home, a, &key) > Some(UNCONFIRMED) =>
                {
                    let ticket = t.id.clone();
                    let posted = posted_at(home, a, &key);
                    facts.push((a.name.clone(), Lifecycle::Unclaimed { ticket, posted }));
                    continue;
                }
                Pickup::Waiting | Pickup::Claimed => continue,
            };
            let ticket = t.id.clone();
            facts.push((a.name.clone(), Lifecycle::Delivery { ticket, taken }));
        }
        Ok(facts)
    }
}

pub fn install(home: &Path, binary: &Path) -> Result<()> {
    let root = home.join("plugin");
    for (path, content) in [
        (
            ".claude-plugin/plugin.json",
            include_str!("../plugin/.claude-plugin/plugin.json"),
        ),
        (
            "hooks/hooks.json",
            include_str!("../plugin/hooks/hooks.json"),
        ),
        (
            "hooks/delivery.ts",
            include_str!("../plugin/hooks/delivery.ts"),
        ),
        ("roles/cook.md", CORE),
        (
            "skills/using-kitchen/SKILL.md",
            include_str!("../plugin/skills/using-kitchen/SKILL.md"),
        ),
    ] {
        let p = root.join(path);
        fs::create_dir_all(p.parent().unwrap())?;
        fs::write(p, content)?;
    }
    for role in roles(None)?.usable {
        write_prompt(home, &role)?;
    }
    fs::write(
        root.join("ai-catalog.json"),
        serde_json::to_vec_pretty(&catalog(None)?)?,
    )?;
    for (path, content) in [
        (
            ".claude-plugin/plugin.json",
            include_str!("../plugin-view/.claude-plugin/plugin.json"),
        ),
        (
            "hooks/hooks.json",
            include_str!("../plugin-view/hooks/hooks.json"),
        ),
        (
            "hooks/view.tsx",
            include_str!("../plugin-view/hooks/view.tsx"),
        ),
    ] {
        let p = home.join("plugin-view").join(path);
        fs::create_dir_all(p.parent().unwrap())?;
        fs::write(p, content)?;
    }
    if root.join("roles/review.md").exists() {
        fs::remove_file(root.join("roles/review.md"))?;
    }
    fs::create_dir_all(home.join("bin"))?;
    platform::link(binary, &home.join("bin/kitchen"))?;
    platform::link(binary, &root.join("kitchen"))?;
    Ok(())
}
/// Links each skill in the operator's reviewed company wiki (`COMPANY_RUNBOOK_REVIEWED` in
/// `~/.config/kitchen/operator.env`) into the kitchen's plugin, so every Claude it launches lists
/// them. Only a reviewed copy is linked: a live wiki agents write would load unreviewed text into
/// every agent. A name already taken stays as it is; a link whose skill is gone is dropped.
fn link_company_skills(home: &Path, user: &Path) -> Result<()> {
    let plugin = home.join("plugin/skills");
    fs::create_dir_all(&plugin)?;
    for entry in fs::read_dir(&plugin)? {
        let path = entry?.path();
        if path.is_symlink() && !path.exists() {
            fs::remove_file(path)?;
        }
    }
    let settings =
        fs::read_to_string(user.join(".config/kitchen/operator.env")).unwrap_or_default();
    let Some(value) = settings
        .lines()
        .find_map(|l| l.strip_prefix("COMPANY_RUNBOOK_REVIEWED="))
    else {
        return Ok(());
    };
    let value = value.trim().trim_matches(['"', '\'']);
    let wiki = match value.strip_prefix("~/") {
        Some(rest) => user.join(rest),
        None => PathBuf::from(value),
    };
    let Ok(dir) = fs::canonicalize(wiki.join("skills")) else {
        return Ok(());
    };
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        // A SKILL.md reached through a symlink out of the wiki is not that wiki's to offer.
        let inside =
            fs::canonicalize(entry.path().join("SKILL.md")).is_ok_and(|p| p.starts_with(&dir));
        let link = plugin.join(entry.file_name());
        if inside && fs::symlink_metadata(&link).is_err() {
            std::os::unix::fs::symlink(entry.path(), link)?;
        }
    }
    Ok(())
}
pub fn check_login() -> Result<()> {
    #[cfg(feature = "test-host")]
    if env::var_os("KITCHEN_TEST_AGENT").is_some() {
        return Ok(());
    }
    login_status(Command::new("claude"), std::time::Duration::from_secs(30))
}
/// Whether the shell that starts agents finds Claude Code.
pub fn installed() -> Result<()> {
    let program = String::from("claude");
    #[cfg(feature = "test-host")]
    let program = env::var("KITCHEN_TEST_AGENT").unwrap_or(program);
    let mut look = Command::new("bash");
    look.args(["-lc", r#"command -v -- "$0""#, &program]);
    match output_within(&mut look, std::time::Duration::from_secs(30))? {
        Some((status, _)) if status.success() => Ok(()),
        Some(_) => bail!("Claude Code isn't installed, or isn't on PATH."),
        None => bail!("The login shell didn't say in time whether Claude Code is installed."),
    }
}
/// Runs `claude auth status`, killing it if it hasn't finished within `timeout`.
fn login_status(mut command: Command, timeout: std::time::Duration) -> Result<()> {
    let run = output_within(command.args(["auth", "status"]), timeout).with_context(|| {
        let path = env::var("PATH").unwrap_or_default();
        format!("Claude Code not found in PATH {path}; install it or add its directory to PATH")
    })?;
    let Some((status, stdout)) = run else {
        bail!("claude auth status didn't finish in time");
    };
    let v: Value = serde_json::from_slice(&stdout)
        .context("cannot read Claude login status; check claude auth status")?;
    if !status.success() || v["loggedIn"] != true {
        bail!("Claude is not logged in; sign in before opening a kitchen");
    }
    Ok(())
}
/// Runs `command` for its exit status and output, or kills it with what it started and returns
/// None if it hasn't finished within `timeout`.
fn output_within(
    command: &mut Command,
    timeout: std::time::Duration,
) -> Result<Option<(std::process::ExitStatus, Vec<u8>)>> {
    use std::io::Seek;
    let deadline = std::time::Instant::now() + timeout;
    // A file, not a pipe: a descendant that keeps its output open can't hold up the read.
    let mut output = tempfile::tempfile()?;
    use std::os::unix::process::CommandExt;
    let mut child = (command.stdout(output.try_clone()?).process_group(0)).spawn()?;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            platform::kill_group(&mut child)?;
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let mut stdout = Vec::new();
    output.rewind()?;
    output.read_to_end(&mut stdout)?;
    Ok(Some((status, stdout)))
}
/// Checks that Claude started through `account`'s launcher reads the config folder a move copies
/// the conversation to. Only the launcher knows which folder it sets, so it is run as for Claude,
/// with a command that prints that folder in Claude's place.
pub fn check_account_config(home: &Path, agent: &crate::state::Agent, account: &str) -> Result<()> {
    const FOLDER: &str = "kitchen reads config folder ";
    let file = crate::kitchen_json::read(home)?;
    let mut probe = Launch {
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            r#"printf '\n%s%s\n' "$0" "${CLAUDE_CONFIG_DIR-$HOME/.claude}""#.into(),
            FOLDER.into(),
        ],
        env: crate::session::environment(home, &agent.name, &agent.execution)?,
        unset: Vec::new(),
        cwd: agent.cwd.clone(),
    };
    let copied_to = through_account(&mut probe, &file, home, account)?;
    let mut command = probe.command();
    // A launcher handles credentials, so nothing it says is logged or reported.
    (command.stdin(std::process::Stdio::null())).stderr(std::process::Stdio::null());
    let run = output_within(&mut command, std::time::Duration::from_secs(30))?;
    let Some((status, stdout)) = run else {
        bail!("the launcher of account {account} in kitchen.json didn't start a command in time");
    };
    let stdout = String::from_utf8_lossy(&stdout);
    let read = (stdout.lines().next_back())
        .and_then(|line| line.strip_prefix(FOLDER))
        .filter(|read| status.success() && !read.is_empty());
    let Some(read) = read else {
        bail!(
            "the launcher of account {account} in kitchen.json didn't run the command it was given with a config folder set ({status})"
        );
    };
    let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    if real(Path::new(read)) != real(&copied_to) {
        bail!(
            "its launcher has Claude read the config folder {read}, but the conversation would be copied to {}. Set config_dir to {read} for account {account} in the global kitchen.json",
            copied_to.display()
        );
    }
    Ok(())
}
pub fn launch(home: &Path, agent: &crate::state::Agent, resume: Option<&str>) -> Result<Launch> {
    let name = agent.name.as_str();
    let role = agent.role.as_str();
    let execution = agent.execution.as_str();
    let project = crate::project::read(home)?;
    let dir = home.join("agents").join(execution);
    fs::create_dir_all(&dir)?;
    // Its settings and MCP config can carry credentials from .kitchen.json.
    fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let env_home = env::var_os("HOME").map(PathBuf::from);
    if let Some(user) = &env_home {
        link_company_skills(home, user)?;
    }
    // Notes and the wiki sit outside the project folder. Permission rules let the agent read and
    // write them without a prompt; --add-dir would instead stop the launch at Claude's question
    // about trusting a folder it has not worked in.
    let mut allow = allow_rules(&crate::session::shared_dirs(home)?)?;
    allow.extend(read_rules(
        home,
        &agent.cwd,
        platform::account_home().as_deref(),
        env_home.as_deref(),
    )?);
    if role == "sous" {
        write_sous_role(home)?;
    }
    let file = crate::kitchen_json::read(home)?;
    let overlay = file.claude(name == "sous");
    // A long command such as a review may take its Bash call up to an hour, as an explicit timeout;
    // the file can change that. Kitchen's own settings go over the file's.
    let mut settings = json!({"env":{"BASH_MAX_TIMEOUT_MS":"3600000"}});
    crate::kitchen_json::merge(&mut settings, Value::Object(overlay.settings.clone()));
    crate::kitchen_json::merge(
        &mut settings,
        json!({"permissions":{"allow":allow}, "statusLine":{"type":"command","command":format!("{} statusline",platform::quote(&home.join("bin/kitchen").to_string_lossy()))}}),
    );
    let permissions: &[&str] = match agent.permissions {
        Permissions::Auto => &["--permission-mode", "auto"],
        Permissions::Yolo => {
            // Bypass mode otherwise asks for confirmation on a screen no ticket can answer.
            settings["skipDangerousModePermissionPrompt"] = json!(true);
            &["--dangerously-skip-permissions"]
        }
    };
    fs::write(
        dir.join("settings.json"),
        serde_json::to_vec_pretty(&settings)?,
    )?;
    let mut vars = crate::session::environment(home, name, execution)?;
    if let Some(command) = crate::statusline::user_command() {
        vars.insert("KITCHEN_USER_STATUSLINE".into(), command);
    } else {
        vars.remove("KITCHEN_USER_STATUSLINE");
    }
    vars.insert("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into());
    vars.insert(
        "CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION".into(),
        "false".into(),
    );
    let program = String::from("claude");
    #[cfg(feature = "test-host")]
    let program = env::var("KITCHEN_TEST_AGENT").unwrap_or(program);
    let mut launch = Launch {
        program,
        cwd: agent.cwd.clone(),
        env: vars,
        unset: Vec::new(),
        args: vec![
            "--disallowedTools".into(),
            "AskUserQuestion".into(),
            if resume.is_some() {
                "--resume"
            } else {
                "--session-id"
            }
            .into(),
            resume.unwrap_or(execution).into(),
            format!("--remote-control={}/{name}", project.name),
            "--name".into(),
            name.into(),
            "--settings".into(),
            dir.join("settings.json").display().to_string(),
            "--plugin-dir".into(),
            home.join("plugin").display().to_string(),
            "--plugin-dir".into(),
            home.join("plugin-view").display().to_string(),
            "--append-system-prompt-file".into(),
            crate::session::role_prompt_path(home, role)
                .display()
                .to_string(),
        ],
    };
    launch
        .args
        .extend(permissions.iter().map(|arg| arg.to_string()));
    for plugin in &overlay.plugin_dirs {
        launch
            .args
            .extend(["--plugin-dir".into(), plugin.display().to_string()]);
    }
    if let Some(path) = overlay.write_mcp_config(dir.join("mcp.json"))? {
        launch
            .args
            .extend(["--mcp-config".into(), path.display().to_string()]);
    }
    fs::create_dir_all(mailbox(home, agent))?;
    for (flag, value) in [("--model", &agent.model), ("--effort", &agent.effort)] {
        if let Some(value) = value {
            launch.args.extend([flag.into(), value.clone()]);
        }
    }
    if let Some(account) = &agent.account {
        through_account(&mut launch, &file, home, account)?;
    } else if let Some(binding) = &agent.binding {
        on_own_login(&mut launch, binding);
    }
    Ok(launch)
}
/// Starts `launch` on the user's own login as `binding` saved it, whatever this supervisor or its
/// host inherited.
fn on_own_login(launch: &mut Launch, binding: &Binding) {
    launch.unset = vec!["CLAUDE_CONFIG_DIR".into()];
    if let Some(folder) = &binding.folder.set {
        launch
            .env
            .insert("CLAUDE_CONFIG_DIR".into(), folder.display().to_string());
    }
    if binding.who.is_some() {
        (launch.unset).extend(binding::LOGIN_VARS.iter().map(|v| v.to_string()));
        if !binding.endpoint {
            (launch.unset).extend(binding::ENDPOINT_VARS.iter().map(|v| v.to_string()));
        }
    }
}
/// Starts `launch` through `account`'s launcher, which chooses the login, then execs the command
/// line it is given. Returns the config folder the launcher is handed.
fn through_account(
    launch: &mut Launch,
    file: &crate::kitchen_json::File,
    home: &Path,
    account: &str,
) -> Result<PathBuf> {
    let launcher = file.launcher(account)?;
    // The supervisor's own login must not reach the launcher: Claude would prefer an inherited
    // token over the account's.
    launch.unset = ACCOUNT_VARS.iter().map(|v| v.to_string()).collect();
    // Without a config folder Claude would read ~/.claude, the default account's settings and
    // credentials; this one is the account's own unless its launcher names another.
    let config = file.account_config_dir(home, account)?;
    launch
        .env
        .insert("CLAUDE_CONFIG_DIR".into(), config.display().to_string());
    let program = std::mem::replace(&mut launch.program, launcher[0].clone());
    let args = std::mem::take(&mut launch.args);
    launch.args = launcher[1..]
        .iter()
        .cloned()
        .chain([program])
        .chain(args)
        .collect();
    Ok(config)
}

/// The variables that choose which Claude login, endpoint or configuration a cook runs with.
/// ANTHROPIC_* goes whole, model overrides such as ANTHROPIC_MODEL included: a launcher sets
/// what its account needs.
/// AWS_* goes too: a launcher that turns on Bedrock must bring the account's own credentials.
const ACCOUNT_VARS: &[&str] = &[
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_OAUTH_*",
    "CLAUDE_CODE_USE_*",
    "ANTHROPIC_*",
    "AWS_*",
];

const ANSWER: &str = "Answer to your ticket ";
const REPLY: &str = "Reply when ready: ";
/// The route line of a notice; kitchen-view (plugin-view/hooks/view.tsx) matches it exactly.
pub const NOTICE: &str =
    "Notice: information only. This is not a new work ticket; do not answer it.";

/// Read and Edit allow rules for whole folders. Rule paths are gitignore-style patterns, so a
/// pattern character in a folder's path could match its siblings too; such a path is refused.
fn allow_rules(dirs: &[PathBuf]) -> Result<Vec<String>> {
    let mut rules = Vec::new();
    for dir in dirs {
        let path = dir.display().to_string();
        if !pattern_free(&path) {
            bail!(
                "kitchen folder path contains * ? [ ] or \\, which Claude permission rules treat as a pattern: {path}; set KITCHEN_HOME to a folder without them"
            );
        }
        rules.extend(["Read", "Edit"].map(|tool| format!("{tool}(/{path}/**)")));
    }
    Ok(rules)
}

fn pattern_free(path: &str) -> bool {
    !path.contains(['*', '?', '[', ']', '\\'])
}

/// Read-only rules for folders kitchen points an agent at beyond its own notes and wiki: every
/// kitchen's notes (cross-kitchen tickets cite them; the wildcard covers kitchens added later) and
/// every work tree of the agent's repository (a cook may sit in one worktree while its ticket
/// names files in another). A work tree whose path has pattern characters is left out rather than
/// matching its neighbours, and so is one that would open a home folder (see [`protected`]).
fn read_rules(
    home: &Path,
    cwd: &Path,
    account_home: Option<&Path>,
    env_home: Option<&Path>,
) -> Result<Vec<String>> {
    let root = crate::project::kitchen_root(home).context("invalid kitchen home")?;
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_owned());
    let kitchens = root.join("kitchens").display().to_string();
    if !pattern_free(&kitchens) {
        bail!(
            "kitchen folder path contains * ? [ ] or \\, which Claude permission rules treat as a pattern: {kitchens}; set KITCHEN_HOME to a folder without them"
        );
    }
    let mut rules = vec![format!("Read(/{kitchens}/*/notes/**)")];
    let Some(protected) = protected(account_home, env_home, &root) else {
        return Ok(rules);
    };
    for tree in crate::project::worktrees(cwd) {
        let path = tree.display().to_string();
        if pattern_free(&path) && grantable(&tree, &protected) {
            rules.push(format!("Read(/{path}/**)"));
        }
    }
    Ok(rules)
}

/// The real paths no work tree rule may cover: the account's home folder from the user database,
/// `$HOME` when set, and the kitchen root, which holds every kitchen's state wherever it lies. None
/// when the account home is unknown or a home cannot be resolved, so the caller grants no work
/// trees rather than guess.
fn protected(
    account_home: Option<&Path>,
    env_home: Option<&Path>,
    root: &Path,
) -> Option<Vec<PathBuf>> {
    let mut homes = vec![fs::canonicalize(account_home?).ok()?];
    if let Some(home) = env_home {
        homes.push(fs::canonicalize(home).ok()?);
    }
    homes.push(root.to_owned());
    Some(homes)
}

/// Whether a work tree (a real path) may get a read rule. A filesystem root, or a tree that is or
/// contains a protected folder (a dotfiles repo checked out at `~`), would open `~/.ssh` and
/// every other credential to reads without a prompt.
fn grantable(tree: &Path, protected: &[PathBuf]) -> bool {
    tree.parent().is_some() && !protected.iter().any(|p| p.starts_with(tree))
}

/// The folder where kitchen's delivery mod (`plugin/hooks/delivery.ts`) in one Claude execution
/// picks up its deliveries and leaves its readiness, claims and refusals.
pub fn mailbox(home: &Path, agent: &Agent) -> PathBuf {
    mailbox_of(home, &agent.execution)
}
fn mailbox_of(home: &Path, execution: &str) -> PathBuf {
    home.join("agents").join(execution).join("mailbox")
}

/// Leaves `text` for the agent's delivery mod to submit as a prompt of its own.
pub fn post(home: &Path, agent: &Agent, key: &str, text: &str) -> Result<()> {
    let delivery = json!({"execution": agent.execution, "text": text});
    platform::atomic(
        &mailbox(home, agent).join(format!("{key}.json")),
        &serde_json::to_vec(&delivery)?,
    )
}

/// The block id of a cook whose Claude was stopped; its delivery mod marks the stop in the mailbox.
pub const STOPPED: &str = "stopped";
/// The key of the one report a Stop gets, from its mark.
pub fn stop_key(mark: &str) -> String {
    format!("{STOPPED}:{mark}")
}
/// The block id of a cook held by one of Claude's dialogs; its delivery mod marks it in the mailbox.
pub const DIALOG: &str = "dialog";
/// The mark of the dialog that holds `agent`, if one is open.
pub fn dialog_mark(home: &Path, agent: &Agent) -> Option<String> {
    fs::read_to_string(mailbox(home, agent).join(DIALOG)).ok()
}
/// The key of the one report a dialog gets, from its mark.
pub fn dialog_key(mark: &str) -> String {
    format!("{DIALOG}:{mark}")
}
/// Which hold a report's key is for, if it is a Stop's or a dialog's.
pub fn hold_of(key: &str) -> Option<&'static str> {
    let (hold, _) = key.split_once(':')?;
    [STOPPED, DIALOG].into_iter().find(|id| *id == hold)
}

/// What the delivery mod did with a posted delivery.
#[derive(Debug, PartialEq)]
pub enum Pickup {
    Waiting,
    /// Taken, with no outcome yet: the prompt may or may not reach the model.
    Claimed,
    /// Its prompt's turn started.
    Accepted,
    /// It says it never submitted the prompt, or a prompt hook dropped it.
    NotSubmitted(String),
    /// Submitting gave an error, which can come after Claude took the prompt.
    Unknown(String),
}
pub fn pickup(home: &Path, agent: &Agent, key: &str) -> Pickup {
    let file = |end: &str| mailbox(home, agent).join(format!("{key}.{end}"));
    let read = |end| fs::read_to_string(file(end)).ok();
    if let Some(reason) = read("not_submitted") {
        return Pickup::NotSubmitted(reason);
    }
    // An older mod wrote `refused` both for a prompt it never submitted and for one that gave an
    // error after Claude may have taken it.
    match read("unknown").or_else(|| read("refused")) {
        Some(reason) => Pickup::Unknown(reason),
        None if file("accepted").exists() => Pickup::Accepted,
        None if file("claimed").exists() => Pickup::Claimed,
        None => Pickup::Waiting,
    }
}

/// Whether a delivery for `key` is still in the mailbox, unclaimed.
pub fn posted(home: &Path, agent: &Agent, key: &str) -> bool {
    mailbox(home, agent).join(format!("{key}.json")).exists()
}

/// How long ago a delivery for `key` was posted, while it waits unclaimed.
pub fn posted_for(home: &Path, agent: &Agent, key: &str) -> Option<std::time::Duration> {
    age(&mailbox(home, agent).join(format!("{key}.json")))
}
/// How long ago the mod claimed the delivery for `key`.
pub fn claimed_for(home: &Path, agent: &Agent, key: &str) -> Option<std::time::Duration> {
    age(&mailbox(home, agent).join(format!("{key}.claimed")))
}
/// When a delivery for `key` was posted, unix seconds; 0 if it is gone.
fn posted_at(home: &Path, agent: &Agent, key: &str) -> u64 {
    let post = mailbox(home, agent).join(format!("{key}.json"));
    let at = fs::metadata(post).and_then(|m| m.modified()).ok();
    at.and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |at| at.as_secs())
}
/// Counts the wait of a post or its claim from now. A claim is the renamed post, so until the mod
/// touches it, it carries the time of a post that may already have waited longer than
/// `UNCONFIRMED`; time spent behind a Stop or a dialog is no sign of trouble either.
pub fn restart_wait(home: &Path, agent: &Agent, key: &str) {
    for end in ["json", "claimed"] {
        if let Ok(file) = fs::File::open(mailbox(home, agent).join(format!("{key}.{end}"))) {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
    }
}
fn age(path: &Path) -> Option<std::time::Duration> {
    let made = fs::metadata(path).and_then(|m| m.modified()).ok()?;
    Some(made.elapsed().unwrap_or_default())
}
/// How long a claim may go without an outcome before its delivery counts as unconfirmed: its
/// prompt may have run, may still run, or never will (the mod reloaded or could not write it).
pub const UNCONFIRMED: std::time::Duration = std::time::Duration::from_secs(120);

/// Whether the delivery mod has loaded in the agent's Claude.
pub fn mod_ready(home: &Path, agent: &Agent) -> bool {
    ready_in(home, &agent.execution)
}
/// The same for an execution that isn't an agent's yet.
pub fn ready_in(home: &Path, execution: &str) -> bool {
    mailbox_of(home, execution).join("ready").exists()
}

/// What the delivery mod last recorded about its once-a-second check, and how long ago; None for a
/// mod too old to record it, or one that hasn't yet.
pub fn last_check(home: &Path, agent: &Agent) -> Option<String> {
    let record = fs::read_to_string(mailbox(home, agent).join("tick")).ok()?;
    let (taken, doing) = record.split_once(' ')?;
    let taken = std::time::Duration::from_millis(taken.parse().ok()?);
    let ago = std::time::UNIX_EPOCH.elapsed().ok()?.saturating_sub(taken);
    Some(format!("{} s ago: {doing}", ago.as_secs()))
}

/// Takes back a delivery the mod has not claimed yet; true only if that proves it never will. The
/// mod claims by renaming the same file, so only one of the two renames can succeed. A file that
/// is gone, a claim beside it, or any other failure proves nothing. One already taken back, by a
/// supervisor that ended before it saved that, still counts.
pub fn withdraw(home: &Path, agent: &Agent, key: &str) -> bool {
    let file = |end: &str| mailbox(home, agent).join(format!("{key}.{end}"));
    let untouched = || pickup(home, agent, key) == Pickup::Waiting;
    untouched()
        && (fs::rename(file("json"), file("withdrawn")).is_ok() || withdrawn(home, agent, key))
        && untouched()
}
/// Whether kitchen took the delivery for `key` back and hasn't posted it again.
pub fn withdrawn(home: &Path, agent: &Agent, key: &str) -> bool {
    mailbox(home, agent)
        .join(format!("{key}.withdrawn"))
        .exists()
        && !posted(home, agent, key)
}

/// Removes what the mod left of deliveries whose ticket or report is no longer in `state`: it lists
/// the whole mailbox every second, so in a long session these would slow every later claim. One
/// still in `state` keeps its files, since they are what stops it going out twice.
pub fn clear_settled(home: &Path, agent: &Agent, state: &State) -> Result<()> {
    let mailbox = mailbox(home, agent);
    let part_of = |key: &str, id: &str| {
        (key.strip_prefix(id)).is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
    };
    for entry in fs::read_dir(&mailbox)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        let Some((key, end)) = name.rsplit_once('.') else {
            continue;
        };
        let left = matches!(
            end,
            "claimed" | "accepted" | "not_submitted" | "unknown" | "refused" | "withdrawn"
        );
        let known = match key.strip_prefix("report-") {
            Some(key) => state.reports.iter().any(|r| part_of(key, &r.id)),
            None => state.tickets.iter().any(|t| part_of(key, &t.id)),
        };
        if left && !known && !mailbox.join(format!("{key}.json")).exists() {
            fs::remove_file(mailbox.join(&name))?;
        }
    }
    Ok(())
}

/// Removes the mailbox of an execution that has stopped or been replaced.
pub fn retire(home: &Path, agent: &Agent) {
    retire_execution(home, &agent.execution);
}
pub fn retire_execution(home: &Path, execution: &str) {
    let _ = fs::remove_dir_all(mailbox_of(home, execution));
}

/// Why a Claude session never confirmed that kitchen's delivery mod loaded.
pub fn startup_problem() -> String {
    let version = Command::new("claude")
        .arg("--version")
        .output()
        .ok()
        .and_then(|out| {
            String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .next()
                .map(String::from)
        })
        .unwrap_or_else(|| "of unknown version".into());
    format!(
        "Claude Code {version} did not load kitchen's delivery mod within 30 seconds, so it can't receive tickets. Mods need Claude Code 2.1.287 or later, and --safe-mode, --bare, disableAllHooks and an organization's allowManagedModsOnly turn them off. Claude may also be waiting at a popup: check with kitchen peek. A session started by an older kitchen loads the mod when /reload-plugins is run in it."
    )
}

pub fn hook() -> Result<()> {
    if !env::args().any(|a| a == "--marker") {
        return Ok(());
    }
    let execution = env::var("KITCHEN_EXECUTION")?;
    let home = PathBuf::from(env::var("KITCHEN_INSTANCE")?);
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    let payload: Value = serde_json::from_str(&text)?;
    // The launching process may still be saving its handle when SessionStart fires.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        let state: Option<crate::state::State> = match fs::read(home.join("state.json")) {
            Ok(bytes) => {
                // A newer kitchen owns this state, and corrupt state names no agent: neither
                // records the event.
                let Some(state) = serde_json::from_slice(&bytes)
                    .ok()
                    .and_then(|state| crate::protocol::read_state(state, "state file").ok())
                else {
                    return Ok(());
                };
                Some(state)
            }
            Err(_) => None,
        };
        // One that kitchen resume-only just started isn't in the saved state until it checks in.
        if let Some(state) = &state
            && let Some(handle) = crate::supervisor::recovery::starting(&home, &execution)
        {
            // Its handle is written down a moment after it starts.
            if !matches!(handle, crate::session::Handle::Starting) {
                let host = crate::supervisor::host_for(&home, state)?;
                if !handle.owns_hook(&*host, platform::parent_pid()) {
                    return Ok(());
                }
                break;
            }
        }
        // Nor is a sous that kitchen open just started.
        let starting = crate::supervisor::opening::starting(&home);
        let states = state.iter().chain(&starting);
        if let Some((state, agent)) = states
            .flat_map(|state| state.agents.values().map(move |a| (state, a)))
            .find(|(_, a)| a.execution == execution)
        {
            let host = crate::supervisor::host_for(&home, state)?;
            if !agent.handle.owns_hook(&*host, platform::parent_pid()) {
                return Ok(());
            }
            break;
        }
        if std::time::Instant::now() >= deadline {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if payload["hook_event_name"] == "SessionStart"
        && let Ok(path) = env::var("CLAUDE_ENV_FILE")
    {
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)?;
        writeln!(f, "export PATH={}", platform::quote(&env::var("PATH")?))?;
    }
    // The socket lets a release-10 supervisor, still running while kitchen updates, take the event.
    let event = json!({"owned":true,"recorded_at":crate::pause::now(),"execution":execution,"payload":payload,"socket":env::var("CLAUDE_CODE_MESSAGING_SOCKET").ok()});
    let path = home.join("events").join(format!(
        "{:020}-{}.json",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos(),
        uuid::Uuid::new_v4()
    ));
    platform::atomic(&path, &serde_json::to_vec(&event)?)?;
    let _ = platform::request(&home, &crate::protocol::Request::Wake);
    Ok(())
}

const ROLE_SOURCES: &[(&str, &str)] = &[
    ("eng", include_str!("../plugin/roles/eng.md")),
    ("reviewer", include_str!("../plugin/roles/reviewer.md")),
    ("qa", include_str!("../plugin/roles/qa.md")),
    ("_default", include_str!("../plugin/roles/_default.md")),
    ("bare", include_str!("../plugin/roles/bare.md")),
];

/// What every cook's prompt starts with: how to work with the sous and report.
const CORE: &str = include_str!("../plugin/roles/cook.md");
/// How the specialized built-in roles work, ahead of their own text.
const WORKING_STYLE: &str = include_str!("../plugin/roles/working-style.md");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleMetadata {
    description: String,
    #[serde(default)]
    tags: Vec<String>,
}

pub struct Role {
    pub name: String,
    description: String,
    tags: Vec<String>,
    body: String,
    /// built-in, global (`<KITCHEN_HOME>/roles`) or kitchen (`roles` in the kitchen's wiki).
    pub source: &'static str,
    /// The file a custom role comes from.
    pub file: Option<PathBuf>,
}

/// A custom role file that can't be used, and why.
struct Refused {
    file: PathBuf,
    error: String,
}

pub struct Roles {
    pub usable: Vec<Role>,
    refused: Vec<Refused>,
}

impl Roles {
    pub fn errors(&self) -> Value {
        let errors = self
            .refused
            .iter()
            .map(|r| json!({"file": r.file, "error": r.error}));
        json!(errors.collect::<Vec<_>>())
    }
}

/// Splits a role file at its first two `+++` lines, which may end in LF or CRLF.
fn parse_role(source: &str) -> Result<(RoleMetadata, String)> {
    let delimiter = |line: &str| line.trim_end_matches(['\r', '\n']) == "+++";
    let mut lines = source.split_inclusive('\n');
    let open = lines.next().filter(|line| delimiter(line)).context(
        "it has no +++ frontmatter; start it with +++, a description = \"...\" line, and +++",
    )?;
    let mut end = open.len();
    for line in lines {
        if delimiter(line) {
            let frontmatter = toml::from_str(&source[open.len()..end])?;
            return Ok((frontmatter, source[end + line.len()..].into()));
        }
        end += line.len();
    }
    bail!("role frontmatter is not closed with +++")
}

/// Role `name` from its file `path`, unless it takes the name of a role in `taken`.
fn custom_role(path: &Path, name: &str, source: &'static str, taken: &[Role]) -> Result<Role> {
    // Lowercase only, so on a case-insensitive disk no two names share one prompt file.
    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c))
    {
        bail!("use only a-z, 0-9, _ or - before .md");
    }
    if taken.iter().any(|r| r.name == name)
        || ["sous", "cook"].contains(&name)
        || name.starts_with("review-")
    {
        bail!("{name} is a kitchen role name; rename the file");
    }
    let (metadata, body) = parse_role(&fs::read_to_string(path)?)?;
    Ok(Role {
        name: name.into(),
        description: metadata.description,
        tags: metadata.tags,
        body,
        source,
        file: Some(path.into()),
    })
}

fn built_in_roles() -> Result<Vec<Role>> {
    ROLE_SOURCES
        .iter()
        .map(|(name, source)| {
            let (metadata, mut body) = parse_role(source)?;
            if *name != "bare" {
                body.insert_str(0, WORKING_STYLE);
            }
            Ok(Role {
                name: name.to_string(),
                description: metadata.description,
                tags: metadata.tags,
                body,
                source: "built-in",
                file: None,
            })
        })
        .collect()
}

/// Kitchen `home`'s custom role files by name: a kitchen file replaces a global one of the same
/// name. Names are file names as listed, so a lookup never matches a file of another case. A
/// roles path that isn't a folder holds no roles and goes to `refused`.
fn custom_files(
    home: &Path,
    refused: &mut Vec<Refused>,
) -> Result<std::collections::BTreeMap<String, (PathBuf, &'static str)>> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    let root = crate::project::kitchen_root(home).context("invalid kitchen home")?;
    let wiki = crate::project::wiki_folder(home)?.join("roles");
    let mut files = std::collections::BTreeMap::new();
    for (dir, source) in [(root.join("roles"), "global"), (wiki, "kitchen")] {
        let entries = match fs::read_dir(&dir) {
            Err(e) if e.kind() == NotFound => continue,
            Err(e) if e.kind() == NotADirectory => {
                let error = "not a folder".into();
                refused.push(Refused { file: dir, error });
                continue;
            }
            entries => entries?,
        };
        for entry in entries {
            let path = entry?.path();
            if let (Some(name), Some("md")) = (
                path.file_stem().and_then(|n| n.to_str()),
                path.extension().and_then(|e| e.to_str()),
            ) {
                files.insert(name.to_owned(), (path, source));
            }
        }
    }
    Ok(files)
}

/// The built-in roles, then, for a kitchen `home`, the custom ones.
pub fn roles(home: Option<&Path>) -> Result<Roles> {
    let mut usable = built_in_roles()?;
    let mut refused = Vec::new();
    if let Some(home) = home {
        for (name, (file, source)) in custom_files(home, &mut refused)? {
            match custom_role(&file, &name, source, &usable) {
                Ok(role) => usable.push(role),
                Err(e) => refused.push(Refused {
                    file,
                    error: format!("{e:#}"),
                }),
            }
        }
    }
    Ok(Roles { usable, refused })
}

/// Writes the prompt of role `name`: a built-in one, else its file in the kitchen's wiki or the
/// global roles folder, refused if that file is unusable.
pub fn write_role(home: &Path, name: &str) -> Result<()> {
    let built_in = built_in_roles()?;
    if let Some(role) = built_in.iter().find(|role| role.name == name) {
        return Ok(write_prompt(home, role)?);
    }
    let Some((path, source)) = custom_files(home, &mut Vec::new())?.remove(name) else {
        bail!("unknown role: {name}; run kitchen roles to see available roles");
    };
    let role = custom_role(&path, name, source, &built_in)
        .with_context(|| format!("role {name} is unusable: role file {}", path.display()))?;
    Ok(write_prompt(home, &role)?)
}

/// Writes `role`'s prompt, the core then the role's own text, where every backend reads it.
fn write_prompt(home: &Path, role: &Role) -> std::io::Result<()> {
    let path = crate::session::role_prompt_path(home, &role.name);
    fs::write(path, format!("{CORE}\n{}", role.body))
}

fn role_lines() -> Result<String> {
    Ok(format!(
        "## Available cook roles\n\n{}",
        roles(None)?
            .usable
            .into_iter()
            .map(|role| format!("- `{}`: {}", role.name, role.description))
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

/// Writes the sous's instructions where every backend reads a role, and returns them.
pub fn write_sous_role(home: &Path) -> Result<String> {
    let root = crate::project::kitchen_root(home).context("invalid kitchen home")?;
    let text = sous_instructions(root)?;
    fs::write(crate::session::role_prompt_path(home, "sous"), &text)?;
    Ok(text)
}
/// The sous's instructions, with the review guidance the global settings in `root` choose.
fn sous_instructions(root: &Path) -> Result<String> {
    let review = match crate::settings::review(root)? {
        crate::settings::Review::Cooks => include_str!("../plugin/roles/review-cooks.md"),
        crate::settings::Review::Knightwatch => {
            include_str!("../plugin/roles/review-knightwatch.md")
        }
    };
    let sous = include_str!("../plugin/roles/sous.md").replace("{review}\n", review);
    Ok(format!("{sous}\n\n{}", role_lines()?))
}

pub fn catalog(home: Option<&Path>) -> Result<Value> {
    let roles = roles(home)?;
    let entries = roles
        .usable
        .iter()
        .map(|role| {
            json!({
                "identifier": format!("urn:air:plow.co:kitchen.{}:role", role.name),
                "displayName": role.name,
                "type": "text/markdown",
                "data": role.body,
                "description": role.description,
                "tags": role.tags,
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({"specVersion":"0.9","entries":entries,"errors":roles.errors()}))
}

/// The config folder an agent on the user's own login reads: `CLAUDE_CONFIG_DIR` when it is set,
/// else `~/.claude`.
fn own_folder(set: Option<PathBuf>) -> Folder {
    let path = (set.clone())
        .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(".claude"));
    Folder { set, path }
}
/// The folder of the user's own Claude login, as this process's environment names it.
pub fn own_login_folder() -> Folder {
    own_folder(env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from))
}
pub fn own_config_dir() -> PathBuf {
    own_folder(env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from)).path
}

/// What Claude says about the login a launch would use.
struct SignIn {
    /// `CLAUDE_CONFIG_DIR` as Claude was given it.
    folder: Option<PathBuf>,
    /// Whether a variable, rather than the folder, may sign it in.
    in_environment: bool,
    /// Whether a variable chose where it sends its login.
    endpoint: bool,
    /// None when Claude gave no answer.
    logged_in: Option<bool>,
    /// The email and organization, which Claude gives for a login kept in a folder.
    who: Option<[String; 2]>,
}
/// Asks Claude who is signed in, started just as `agent` would be on `account` with `saved`, or
/// with what it inherits when nothing is saved. None if it can't be asked.
fn ask_sign_in(
    home: &Path,
    agent: &Agent,
    account: &Option<String>,
    saved: Option<&Binding>,
) -> Result<Option<SignIn>> {
    const MARK: &str = "kitchen asks who is signed in";
    let program = String::from("claude");
    #[cfg(feature = "test-host")]
    let program = env::var("KITCHEN_TEST_AGENT").unwrap_or(program);
    // Unit tests never reach the login of whoever runs them.
    #[cfg(test)]
    if program == "claude" {
        return Ok(None);
    }
    let script = format!(
        r#"printf '\n%s\n' "$1"
if [ -n "${{CLAUDE_CONFIG_DIR+x}}" ]; then printf 'set %s\n' "$CLAUDE_CONFIG_DIR"; else echo unset; fi
login=folder; endpoint=none
for v in $(compgen -e); do case $v in {}) login=environment;; {}) endpoint=set;; esac; done
echo $login; echo $endpoint
exec "$0" auth status --json"#,
        binding::LOGIN_VARS.join("|"),
        binding::ENDPOINT_VARS.join("|")
    );
    let mut ask = Launch {
        program: "bash".into(),
        args: vec!["-c".into(), script, program, MARK.into()],
        env: crate::session::environment(home, &agent.name, &agent.execution)?,
        unset: Vec::new(),
        cwd: agent.cwd.clone(),
    };
    match (account, saved) {
        (Some(account), _) => {
            let file = crate::kitchen_json::read(home)?;
            through_account(&mut ask, &file, home, account)?;
        }
        (None, Some(binding)) => on_own_login(&mut ask, binding),
        (None, None) => {}
    }
    let mut command = ask.command();
    // A launcher handles credentials, so nothing it says is logged or reported.
    (command.stdin(std::process::Stdio::null())).stderr(std::process::Stdio::null());
    let run = output_within(&mut command, std::time::Duration::from_secs(30))
        .context("asking Claude who is signed in")?;
    let Some((_, stdout)) = run else {
        return Ok(None);
    };
    let stdout = String::from_utf8_lossy(&stdout);
    let Some((_, answer)) = stdout.rsplit_once(&format!("\n{MARK}\n")) else {
        return Ok(None);
    };
    let mut lines = answer.splitn(4, '\n');
    let folder = lines.next().and_then(|l| l.strip_prefix("set "));
    let in_environment = lines.next() == Some("environment");
    let endpoint = lines.next() == Some("set");
    let status: Value = serde_json::from_str(lines.next().unwrap_or("")).unwrap_or_default();
    let text = |key: &str| status[key].as_str().filter(|v| !v.is_empty());
    Ok(Some(SignIn {
        folder: folder.map(PathBuf::from),
        in_environment,
        endpoint,
        logged_in: status["loggedIn"].as_bool(),
        who: text("email").map(|email| [email.into(), text("orgId").unwrap_or("").into()]),
    }))
}
/// The folder and launcher `account` names now, the launcher as a keyed hash.
fn named_login(home: &Path, account: &str, create: bool) -> Result<(Folder, String)> {
    let file = crate::kitchen_json::read(home)?;
    let folder = Folder::named(file.account_config_dir(home, account)?);
    let launcher: Vec<&str> = file.launcher(account)?.iter().map(String::as_str).collect();
    Ok((folder, binding::keyed(home, &launcher, create)?))
}
/// Who `found` says is signed in, or else who kitchen.json says `account` is.
fn who(
    home: &Path,
    account: &Option<String>,
    found: Option<&SignIn>,
    create: bool,
) -> Result<Option<Who>> {
    if let Some([email, organization]) = found.and_then(|f| f.who.as_ref()) {
        let hash = binding::keyed(home, &["claude", email, organization], create)?;
        return Ok(Some(Who::Reported(hash)));
    }
    let Some(account) = account else {
        return Ok(None);
    };
    let file = crate::kitchen_json::read(home)?;
    (file.identity(account))
        .map(|id| binding::keyed(home, &["declared", id], create).map(Who::Declared))
        .transpose()
}
/// The login `agent` would start on now under `account`, to be saved as its own.
pub fn bind(
    home: &Path,
    agent: &Agent,
    account: &Option<String>,
    own_login: fn() -> Result<()>,
) -> Result<Binding> {
    let named = (account.as_ref())
        .map(|account| named_login(home, account, true))
        .transpose()?;
    let found = ask_sign_in(home, agent, account, None)?;
    let signed_out = found.as_ref().is_some_and(|f| f.logged_in == Some(false));
    if let Some((folder, launcher)) = named {
        // A new account's folder has no login until someone answers Claude's first screens.
        let who = if signed_out {
            None
        } else {
            who(home, account, found.as_ref(), true)?
        };
        return Ok(Binding {
            account: account.clone(),
            folder,
            launcher: Some(launcher),
            who,
            endpoint: false,
        });
    }
    if signed_out {
        bail!("Claude is not logged in; sign in before opening a kitchen");
    }
    let in_folder = found.as_ref().filter(|f| !f.in_environment);
    let who = who(home, account, in_folder, true)?;
    if who.is_none() {
        own_login()?;
    }
    let endpoint = found.as_ref().is_some_and(|f| f.endpoint);
    let set = match found {
        Some(found) => found.folder,
        None => env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from),
    };
    Ok(Binding {
        account: None,
        folder: own_folder(set),
        launcher: None,
        who,
        endpoint,
    })
}
/// Refuses `agent` when its saved login is no longer the one it would start on.
fn verify(
    home: &Path,
    agent: &Agent,
    saved: &Binding,
    own_login: fn() -> Result<()>,
) -> Result<()> {
    let name = &agent.name;
    let accept = format!(
        "Sign in to the right account, or run kitchen confirm-account {name} to continue on this one"
    );
    let uncompared = |e: anyhow::Error| {
        Refusal::unknown(format!(
            "kitchen can't tell whether {name}'s login is the one it was hired on: {e:#}. {accept}."
        ))
    };
    if let Some(account) = &saved.account {
        // An account that is gone or unusable says so itself.
        crate::kitchen_json::read(home)?.account_config_dir(home, account)?;
        let (folder, launcher) = named_login(home, account, false).map_err(uncompared)?;
        if folder != saved.folder || Some(launcher) != saved.launcher {
            return Err(Refusal::mismatch(format!(
                "account {account} in kitchen.json has another launcher or config_dir than when {name} was hired on it. Put it back, or run kitchen confirm-account {name} to continue on the new one."
            )));
        }
    } else if saved.folder.set.is_none() && own_folder(None) != saved.folder {
        return Err(Refusal::mismatch(format!(
            "{name} was hired on the login in {}, but HOME now names another folder",
            saved.folder.path.display()
        )));
    }
    let Some(was) = &saved.who else {
        return if saved.account.is_none() {
            own_login()
        } else {
            Ok(())
        };
    };
    let found = ask_sign_in(home, agent, &saved.account, Some(saved))?;
    let folder = saved.folder.path.display();
    if found.as_ref().is_some_and(|f| f.logged_in == Some(false)) {
        return Err(Refusal::signed_out(format!(
            "Claude is signed out in {folder}, where {name} was hired. Sign in there again."
        )));
    }
    match (
        was,
        who(home, &saved.account, found.as_ref(), false).map_err(uncompared)?,
    ) {
        (was, Some(is)) if *was == is => Ok(()),
        (Who::Reported(_), Some(Who::Reported(_))) => Err(Refusal::mismatch(format!(
            "Claude in {folder} is signed in to a different account than when {name} was hired. {accept}."
        ))),
        _ => Err(Refusal::unknown(format!(
            "kitchen can't confirm that Claude's account in {folder} is the one {name} was hired on. {accept}."
        ))),
    }
}
/// The login check for one launch, done.
pub struct Checked(
    /// The login to save with the agent; none for one saved before logins were, which starts on
    /// whatever its account names until someone confirms it.
    pub Option<Binding>,
);
/// Checks the login `agent` starts on next, under `account`. `moved` says that a move chose it.
pub fn check_binding(
    home: &Path,
    agent: &Agent,
    account: &Option<String>,
    moved: bool,
    own_login: fn() -> Result<()>,
) -> Result<Checked> {
    match &agent.binding {
        Some(saved) if saved.account == *account => {
            verify(home, agent, saved, own_login)?;
            Ok(Checked(Some(saved.clone())))
        }
        None if !moved => own_login().map(|()| Checked(None)),
        _ => bind(home, agent, account, own_login).map(|new| Checked(Some(new))),
    }
}

pub fn can_resume(agent: &crate::state::Agent) -> bool {
    agent.session.is_some() && agent.transcript.as_ref().is_some_and(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A tmux server keeps the variables of the shell that first started it, whatever the
    /// supervisor's are now.
    #[test]
    fn an_agent_on_your_own_login_drops_the_login_its_host_inherited() {
        let run = |set: Option<&str>, who: Option<Who>| {
            let mut launch = Launch {
                program: "/usr/bin/env".into(),
                args: Vec::new(),
                env: Default::default(),
                unset: Vec::new(),
                cwd: "/".into(),
            };
            let binding = Binding {
                account: None,
                folder: own_folder(set.map(PathBuf::from)),
                launcher: None,
                who,
                endpoint: false,
            };
            on_own_login(&mut launch, &binding);
            let mut command = launch.command();
            command
                .env_clear()
                .env("PATH", env::var_os("PATH").unwrap());
            for name in ["CLAUDE_CONFIG_DIR", "CLAUDE_CODE_OAUTH_TOKEN"] {
                command.env(name, "/other");
            }
            let out = command.env("AWS_PROFILE", "/other").output().unwrap();
            let out = String::from_utf8(out.stdout).unwrap();
            let mut kept: Vec<_> = out
                .lines()
                .filter(|l| l.starts_with("CLAUDE") || l.starts_with("AWS"))
                .map(String::from)
                .collect();
            kept.sort();
            kept
        };
        let known = || Some(Who::Reported("hash".into()));
        assert_eq!(run(None, known()), ["AWS_PROFILE=/other"]);
        assert_eq!(
            run(Some("/mine"), known()),
            ["AWS_PROFILE=/other", "CLAUDE_CONFIG_DIR=/mine"]
        );
        // Here the variables may be the login itself.
        assert_eq!(
            run(None, None),
            ["AWS_PROFILE=/other", "CLAUDE_CODE_OAUTH_TOKEN=/other"]
        );
    }
    #[test]
    fn the_global_review_setting_chooses_the_sous_review_guidance() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("config.toml");
        let missing = sous_instructions(root.path()).unwrap();
        assert!(
            missing.contains("Review is one `reviewer` ticket") && !missing.contains("knightwatch")
        );
        assert!(!missing.contains("{review}") && missing.contains("## Available cook roles"));

        fs::write(&file, "review = \"cooks\"\n").unwrap();
        assert_eq!(sous_instructions(root.path()).unwrap(), missing);

        fs::write(&file, "review = \"reviewers\"\n").unwrap();
        let error = format!("{:#}", sous_instructions(root.path()).unwrap_err());
        assert!(
            error.contains(&file.display().to_string()) && error.contains("review"),
            "{error}"
        );
    }

    #[test]
    fn a_login_check_ends_by_its_deadline_whatever_its_descendants_do() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("claude");
        let pid = dir.path().join("claude.pid");
        // Run by sh rather than exec'd: a file just written can't be exec'd while another test
        // thread's fork still holds it open.
        let run = |body: &str, expect: &str| {
            fs::write(&script, format!("echo $$ > \"$0.pid\"\n{body}\n")).unwrap();
            let started = std::time::Instant::now();
            let mut sh = Command::new("/bin/sh");
            sh.arg(&script);
            let result = login_status(sh, std::time::Duration::from_secs(1));
            let result = result.map_err(|e| e.to_string());
            assert!(
                started.elapsed() < std::time::Duration::from_secs(3),
                "{body}: {result:?}"
            );
            assert!(
                result
                    .as_ref()
                    .map_or_else(|e| e.contains(expect), |()| expect.is_empty()),
                "{result:?}"
            );
            platform::alive(fs::read_to_string(&pid).unwrap().trim().parse().unwrap())
        };
        // One that exits while a descendant keeps its output open, then one that hangs.
        run("sleep 5 & echo '{\"loggedIn\":true}'", "");
        assert!(
            !run("exec sleep 60", "didn't finish"),
            "claude auth status still runs"
        );
        run("sleep 60 & echo $! > \"$0.child\"; wait", "didn't finish");
        let child = fs::read_to_string(dir.path().join("claude.child")).unwrap();
        let child = child.trim().parse().unwrap();
        // Orphaned, it still counts as alive until init reaps it.
        let killed = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            !platform::alive(child)
        });
        assert!(killed, "what it started still runs");
    }

    #[test]
    fn shared_folder_rules_refuse_pattern_characters() {
        let plain = allow_rules(&[PathBuf::from("/k/notes")]).unwrap();
        assert_eq!(plain, ["Read(//k/notes/**)", "Edit(//k/notes/**)"]);
        for odd in ["/k*/notes", "/k?/notes", "/k[1]/notes", "/k\\x/notes"] {
            let error = allow_rules(&[PathBuf::from(odd)]).unwrap_err().to_string();
            assert!(
                error.contains(odd) && error.contains("KITCHEN_HOME"),
                "{error}"
            );
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q", "-b", "main"]);
        git(dir, &["commit", "-q", "--allow-empty", "-m", "seed"]);
    }

    /// A temp base folder holding a kitchen home and an account home that holds no repository.
    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let account = base.join("account");
        fs::create_dir(&account).unwrap();
        (dir, base.clone(), base.join("kh/kitchens/k1"), account)
    }

    fn worktree_rules(rules: &[String]) -> Vec<String> {
        let mut rules = rules[1..].to_vec();
        rules.sort();
        rules
    }

    #[test]
    fn read_rules_cover_all_notes_and_the_repos_worktrees_only() {
        let (_dir, base, home, account) = setup();
        let main = base.join("repo");
        repo(&main);
        fs::create_dir(base.join("elsewhere")).unwrap();
        git(
            &main,
            &["worktree", "add", "-q", "-b", "side", "../repo-side"],
        );
        git(
            &main,
            &["worktree", "add", "-q", "-b", "odd", "../repo-[odd]"],
        );
        // A worktree added through a symlink is granted at its real path, not the link's.
        std::os::unix::fs::symlink(base.join("elsewhere"), base.join("link")).unwrap();
        git(
            &main,
            &["worktree", "add", "-q", "-b", "linked", "../link/wt"],
        );
        let rules = read_rules(&home, &base.join("repo-side"), Some(&account), None).unwrap();
        assert_eq!(
            rules[0],
            format!("Read(/{}/kh/kitchens/*/notes/**)", base.display())
        );
        assert_eq!(
            worktree_rules(&rules),
            ["elsewhere/wt", "repo-side", "repo"]
                .map(|p| format!("Read(/{}/{p}/**)", base.display()))
        );

        // Outside git there is no repository to grant.
        let plain = base.join("plain");
        fs::create_dir(&plain).unwrap();
        assert_eq!(
            read_rules(&home, &plain, Some(&account), None)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn a_stale_worktree_path_now_holding_something_else_gets_no_rule() {
        let (_dir, base, home, account) = setup();
        let main = base.join("repo");
        let other = base.join("other");
        repo(&main);
        repo(&other);
        fs::create_dir_all(main.join("sub")).unwrap();
        fs::create_dir(base.join("plain")).unwrap();
        let mut targets = vec![other.clone(), base.join("plain"), main.join("sub")];
        // Moving a worktree by hand leaves git's record at the old path; a symlink then puts
        // another repository, a plain folder, or a folder inside the main checkout there.
        for (i, target) in targets.drain(..).enumerate() {
            let old = base.join(format!("wt{i}"));
            let branch = format!("b{i}");
            git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &branch,
                    old.to_str().unwrap(),
                ],
            );
            fs::rename(&old, base.join(format!("moved{i}"))).unwrap();
            std::os::unix::fs::symlink(&target, &old).unwrap();
        }
        let rules = read_rules(&home, &main, Some(&account), None).unwrap();
        assert_eq!(
            worktree_rules(&rules),
            [format!("Read(/{}/repo/**)", base.display())],
            "{rules:?}"
        );
    }

    #[test]
    fn read_rules_skip_a_worktree_that_is_or_contains_a_home_folder() {
        let (_dir, base, home, _) = setup();
        let user = base.join("users/me");
        fs::create_dir_all(user.join("project")).unwrap();
        // A dotfiles repo checked out at the home folder itself, from the user database or $HOME.
        repo(&user);
        for (account, env_home) in [(&user, None), (&base.join("kh"), Some(user.as_path()))] {
            let rules = read_rules(&home, &user.join("project"), Some(account), env_home).unwrap();
            assert_eq!(rules.len(), 1, "{rules:?}");
        }
        // Paths are compared real: a home given through a symlink still matches.
        std::os::unix::fs::symlink(&user, base.join("home-link")).unwrap();
        let rules = read_rules(&home, &user, Some(&base.join("home-link")), None).unwrap();
        assert_eq!(rules.len(), 1, "{rules:?}");

        // A repo above the home folder contains it; its sibling worktree is still granted.
        fs::remove_dir_all(user.join(".git")).unwrap();
        let users = base.join("users");
        repo(&users);
        git(
            &users,
            &["worktree", "add", "-q", "-b", "side", "../users-side"],
        );
        let rules = read_rules(&home, &users, Some(&user), None).unwrap();
        assert_eq!(
            worktree_rules(&rules),
            [format!("Read(/{}/users-side/**)", base.display())]
        );
    }

    #[test]
    fn a_worktree_holding_the_kitchen_home_never_gets_a_rule() {
        let (_dir, base, home, account) = setup();
        // The kitchen home sits inside a repository, outside or inside the account home.
        repo(&base);
        fs::create_dir_all(&home).unwrap();
        let rules = read_rules(&home, &base, Some(&account), None).unwrap();
        assert_eq!(rules.len(), 1, "{rules:?}");
        let rules = read_rules(&home, &base, Some(&base), None).unwrap();
        assert_eq!(rules.len(), 1, "{rules:?}");

        // Inside the home folder too: KITCHEN_HOME=~/repo/.kitchen, with the agent in the sibling
        // worktree ~/repo-side. ~/repo holds every kitchen's state and gets no rule.
        let user = base.join("user");
        let main = user.join("repo");
        repo(&main);
        let home = main.join(".kitchen/kitchens/k1");
        fs::create_dir_all(&home).unwrap();
        git(
            &main,
            &["worktree", "add", "-q", "-b", "side", "../repo-side"],
        );
        let rules = read_rules(&home, &user.join("repo-side"), Some(&user), None).unwrap();
        assert_eq!(
            worktree_rules(&rules),
            [format!("Read(/{}/repo-side/**)", user.display())],
            "{rules:?}"
        );
    }

    #[test]
    fn worktree_rules_fail_closed_when_a_home_cannot_be_resolved() {
        let (_dir, base, home, account) = setup();
        let main = base.join("repo");
        repo(&main);
        let granted = format!("Read(/{}/repo/**)", base.display());
        // $HOME unset: the account home alone protects, and worktrees are still granted.
        let rules = read_rules(&home, &main, Some(&account), None).unwrap();
        assert_eq!(worktree_rules(&rules), [granted]);
        let missing = base.join("missing");
        for (account, env_home) in [
            (None, None),
            (None, Some(account.as_path())),
            (Some(missing.as_path()), None),
            (Some(account.as_path()), Some(missing.as_path())),
        ] {
            let rules = read_rules(&home, &main, account, env_home).unwrap();
            assert_eq!(
                rules,
                [format!("Read(/{}/kh/kitchens/*/notes/**)", base.display())],
                "{account:?} {env_home:?}"
            );
        }
    }

    #[test]
    fn the_account_home_comes_from_the_user_database() {
        let home = platform::account_home().unwrap();
        assert!(home.is_absolute() && home.is_dir(), "{home:?}");
    }

    #[test]
    fn a_filesystem_root_is_never_a_grantable_worktree() {
        let me = [PathBuf::from("/Users/me")];
        assert!(!grantable(Path::new("/"), &[]));
        assert!(!grantable(Path::new("/"), &me));
        assert!(grantable(Path::new("/srv/repo"), &me));
        assert!(!grantable(Path::new("/Users"), &me));
        assert!(!grantable(Path::new("/Users/me"), &me));
        assert!(grantable(Path::new("/Users/me/repo"), &me));
    }

    #[test]
    fn launches_list_only_the_reviewed_company_skills() {
        let (_dir, base, home, user) = setup();
        let skill = |wiki: &str, name: &str| {
            let d = base.join(wiki).join("skills").join(name);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("SKILL.md"), wiki).unwrap();
        };
        skill("reviewed", "how-to-merge");
        skill("reviewed", "how-to-gone");
        skill("reviewed", "using-kitchen");
        skill("live", "how-to-unreviewed");
        skill("personal", "how-to-ask");
        let escaping = base.join("reviewed/skills/how-to-escape");
        fs::create_dir_all(&escaping).unwrap();
        std::os::unix::fs::symlink(
            base.join("personal/skills/how-to-ask/SKILL.md"),
            escaping.join("SKILL.md"),
        )
        .unwrap();
        fs::create_dir_all(home.join("plugin/skills/using-kitchen")).unwrap();
        fs::create_dir_all(user.join(".config/kitchen")).unwrap();
        fs::write(
            user.join(".config/kitchen/operator.env"),
            format!(
                "# wikis\nCOMPANY_RUNBOOK=~/../live\nCOMPANY_RUNBOOK_REVIEWED=\"{}\"\nPERSONAL_RUNBOOK=~/../personal\n",
                base.join("reviewed").display()
            ),
        )
        .unwrap();
        link_company_skills(&home, &user).unwrap();
        fs::remove_dir_all(base.join("reviewed/skills/how-to-gone")).unwrap();
        link_company_skills(&home, &user).unwrap();

        let plugin = home.join("plugin/skills");
        let mut listed: Vec<_> = fs::read_dir(&plugin)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        listed.sort();
        assert_eq!(listed, ["how-to-merge", "using-kitchen"]);
        assert!(!plugin.join("using-kitchen").is_symlink());
    }
}
