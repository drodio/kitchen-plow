//! A session host that runs agents in Rex terminals instead of tmux panes, through the `rex` CLI.
//!
//! Each kitchen gets one Rex session of its own; each agent is one tab in it. A handle is
//! `SESSION|BLOCK|PID|STARTED`, the agent's own process and its start time: Rex starts a
//! terminal's program under `/usr/bin/login`, so the block's reported process is login and the
//! agent is its child.
use crate::session::{Host, Launch};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const FLAVOR: &str = "com.superlogical.terminal.shell";
/// Where the Rex app keeps its CLI on macOS, for a supervisor whose PATH lacks `rex`.
const BUNDLED: &str = "Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex";

pub struct RexHost {
    /// Holds the ID of this kitchen's Rex session once the first agent starts.
    record: PathBuf,
    label: String,
    program: std::ffi::OsString,
}

struct Target<'a> {
    session: &'a str,
    block: &'a str,
    agent: crate::platform::Process,
}
fn parse(handle: &str) -> Result<Target<'_>> {
    let parts: Vec<_> = handle.split('|').collect();
    let [session, block, pid, started] = parts[..] else {
        bail!("not a Rex handle: {handle}");
    };
    Ok(Target {
        session,
        block,
        agent: crate::platform::Process {
            pid: pid.parse().context("bad pid in Rex handle")?,
            started: started.parse().context("bad start time in Rex handle")?,
        },
    })
}

/// Whether a failed call means Rex has no such session or block, rather than that it couldn't
/// be asked.
fn missing(error: &anyhow::Error) -> bool {
    let error = error.to_string();
    error.contains("code=not_found") || error.contains("code=session_not_found")
}

/// The rex CLI: `rex` on PATH, else the one inside the Rex app.
fn program() -> std::ffi::OsString {
    let on_path = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("rex").is_file()));
    let bundled = std::env::var_os("HOME").map(|home| Path::new(&home).join(BUNDLED));
    match bundled {
        Some(bundled) if !on_path && bundled.is_file() => bundled.into(),
        _ => "rex".into(),
    }
}

const RECORD: &str = "rex-host";

/// The characters of Rex's escape-sequence screen, with the gaps it skips with cursor moves as
/// spaces.
struct Text(String);
impl vte::Perform for Text {
    fn print(&mut self, c: char) {
        self.0.push(c);
    }
    fn execute(&mut self, byte: u8) {
        if byte == b'\n' {
            self.0.push('\n');
        }
    }
    fn csi_dispatch(&mut self, params: &vte::Params, _: &[u8], _: bool, action: char) {
        if action == 'C' {
            let n = params.iter().next().map_or(1, |p| p[0].max(1));
            self.0.extend(std::iter::repeat_n(' ', n.into()));
        }
    }
}

impl RexHost {
    pub fn new(home: &Path) -> Result<Self> {
        Self::with_program(home, program())
    }
    fn with_program(home: &Path, program: std::ffi::OsString) -> Result<Self> {
        let name = crate::project::read(home).map_or_else(
            |_| {
                home.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            },
            |p| p.name,
        );
        Ok(Self {
            record: home.join(RECORD),
            label: format!("kitchen {name}"),
            program,
        })
    }
    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        // The supervisor may have been started from a Rex terminal; its pane is not ours to target.
        for var in ["REX_BLOCK", "REX_SESSION", "REX_CLIENT", "OSC7577_TOKEN"] {
            command.env_remove(var);
        }
        command.arg("--autostart=false");
        command
    }
    fn rex(&self, args: &[&str], input: Option<&Value>) -> Result<String> {
        let mut command = self.command();
        command
            .args(args)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().context("can't run rex")?;
        if let Some(input) = input {
            // On stdin, so typed text never shows in a process list.
            child
                .stdin
                .take()
                .context("rex stdin")?
                .write_all(&serde_json::to_vec(input)?)?;
        }
        let output = child.wait_with_output()?;
        if !output.status.success() {
            bail!("rex: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
    fn api(&self, method: &str, args: &Value) -> Result<Value> {
        Ok(serde_json::from_str(
            &self.rex(&["api", "call", method, "-"], Some(args))?,
        )?)
    }
    fn block(&self, block: &str, method: &str, args: Value) -> Result<Value> {
        Ok(serde_json::from_str(&self.rex(
            &["block", "call", "-b", block, method, &args.to_string()],
            None,
        )?)?)
    }
    /// The command that shows `session`, at `window` if given, in the Rex app on this Mac.
    fn select(&self, session: &str, window: Option<&str>) -> Result<Vec<String>> {
        let clients = self.api("client.list", &json!({}))?;
        let mut local = (clients["clients"].as_array().into_iter().flatten())
            .filter(|c| c["info"]["kind"] == "app" && c["principal"]["transport"] == "unix");
        let app = local
            .next()
            .context("no Rex app is open on this Mac to show the kitchen in")?;
        if local.next().is_some() {
            bail!("several Rex apps are open on this Mac; kitchen can't tell which to use");
        }
        let app = app["client_id"].as_str().context("client id")?;
        let mut argv: Vec<String> = [self.program.to_string_lossy().as_ref(), "--autostart=false"]
            .into_iter()
            .chain(["-C", app, "do", "session.select"])
            .map(String::from)
            .collect();
        argv.push(format!("session_id={session}"));
        if let Some(window) = window {
            argv.push(format!("window_id={window}"));
        }
        Ok(argv)
    }
    fn session(&self) -> Option<String> {
        let id = fs::read_to_string(&self.record).ok()?.trim().to_owned();
        (!id.is_empty()).then_some(id)
    }
    /// Whether Rex still has session `id`; an error when Rex can't be asked.
    fn session_exists(&self, id: &str) -> Result<bool> {
        match self.api("session.view", &json!({ "session_id": id })) {
            Ok(_) => Ok(true),
            Err(e) if missing(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }
    /// `handle`'s target, once its tab still runs the agent it started: the same process, still
    /// the child of the tab's program. Rex can restore a closed tab as a plain shell.
    fn current<'h>(&self, handle: &'h str) -> Result<Target<'h>> {
        let t = parse(handle)?;
        let process = self.block(t.block, "process", json!({}))?;
        let login = process["child"]["pid"].as_u64();
        if !t.agent.alive()
            || !process["last_exit"].is_null()
            || login != crate::platform::process_parent(t.agent.pid).map(u64::from)
        {
            bail!("stale session handle: the agent no longer runs in its Rex tab");
        }
        Ok(t)
    }
    /// The agent's process: the child of the `login` that Rex runs the terminal's program under.
    fn agent_pid(&self, block: &str) -> Result<u32> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let process = self.block(block, "process", json!({}))?;
            if !process["last_exit"].is_null() {
                bail!(
                    "the agent's terminal exited at once: {}",
                    process["last_exit"]
                );
            }
            if let Some(login) = process["child"]["pid"].as_u64() {
                let children = Command::new("pgrep")
                    .args(["-P", &login.to_string()])
                    .output()?;
                let children = String::from_utf8_lossy(&children.stdout);
                if let Some(pid) = children.lines().next().and_then(|p| p.trim().parse().ok()) {
                    return Ok(pid);
                }
            }
            if Instant::now() > deadline {
                bail!("the agent's process never appeared in its Rex terminal");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Host for RexHost {
    fn process(&self, handle: &str) -> Option<crate::platform::Process> {
        let t = parse(handle).ok()?;
        t.agent.alive().then_some(t.agent)
    }
    fn start(&mut self, launch: &Launch) -> Result<String> {
        let name = launch
            .env
            .get("KITCHEN_AGENT")
            .map(String::as_str)
            .unwrap_or("agent");
        let mut env = serde_json::Map::new();
        if let Some(path) = std::env::var_os("PATH") {
            env.insert("PATH".into(), json!(path.to_string_lossy()));
        }
        let block = json!({
            "flavor": FLAVOR,
            "label": name,
            "options": {
                "shell": "none",
                "command": ["bash", "-lc", launch.shell()],
                "cwd": launch.cwd,
                "env": env,
                "size": {"columns": 140, "rows": 45},
                "exit": {"on_completion": true, "quick_exit_threshold_ms": 0},
            },
        });
        let window = json!({"window_label": name, "layout": {"block": block}});
        let existing = match self.session() {
            Some(session) if self.session_exists(&session)? => Some(session),
            _ => None,
        };
        let (session, block) = match existing {
            Some(session) => {
                let made = self.api(
                    "session.new_window",
                    &json!({"session_id": session, "window_label": name, "layout": window["layout"], "focus": false}),
                )?;
                (
                    session,
                    made["block_ids"][0]
                        .as_str()
                        .context("no block")?
                        .to_owned(),
                )
            }
            None => {
                let made = self.api(
                    "session.create",
                    &json!({"label": self.label, "initial_windows": [window]}),
                )?;
                let session = made["session_id"]
                    .as_str()
                    .context("no session")?
                    .to_owned();
                fs::write(&self.record, &session)?;
                let block = made["initial_windows"][0]["block_ids"][0]
                    .as_str()
                    .context("no block")?
                    .to_owned();
                (session, block)
            }
        };
        let agent = self
            .agent_pid(&block)
            .and_then(crate::platform::Process::capture);
        match agent {
            Ok(agent) => Ok(format!("{session}|{block}|{}|{}", agent.pid, agent.started)),
            Err(e) => {
                let _ = self.api(
                    "block.close",
                    &json!({"session_id": session, "block_id": block}),
                );
                Err(e)
            }
        }
    }
    fn alive(&mut self, handle: &str) -> bool {
        let Ok(t) = parse(handle) else { return false };
        // Only a definite answer from Rex counts against a running agent: a failed call doesn't.
        t.agent.alive()
            && match self.block(t.block, "process", json!({})) {
                Ok(process) => process["last_exit"].is_null(),
                Err(e) => !missing(&e),
            }
    }
    fn owns_hook(&self, handle: &str, parent: u32) -> bool {
        parse(handle).is_ok_and(|t| crate::platform::owned_hook(parent, t.agent.pid))
    }
    fn stop(&mut self, handle: &str) -> Result<()> {
        let t = parse(handle)?;
        let closed = self.api(
            "block.close",
            &json!({"session_id": t.session, "block_id": t.block}),
        );
        if let Err(e) = closed
            && !missing(&e)
        {
            return Err(e);
        }
        Ok(())
    }
    fn view(&self, _handle: &str) -> String {
        format!(
            "a tab in the Rex session {:?}; kitchen attach shows it",
            self.label
        )
    }
    fn attach(&self, handle: &str) -> Result<Vec<String>> {
        let t = parse(handle)?;
        let view = self.api("session.view", &json!({ "session_id": t.session }))?;
        let holds = |window: &&Value| {
            let layers = window["layers"].as_array().into_iter().flatten();
            let mut blocks = layers.flat_map(|l| l["blocks"].as_array().into_iter().flatten());
            blocks.any(|b| b["block_id"] == t.block)
        };
        let window = view["windows"]
            .as_array()
            .and_then(|windows| windows.iter().find(holds))
            .and_then(|w| w["window_id"].as_str())
            .context("the agent's Rex tab is gone")?;
        self.select(t.session, Some(window))
    }
    fn attach_kitchen(&self) -> Result<Vec<String>> {
        let Some(session) = self.session() else {
            bail!("no agent in this kitchen is running in Rex yet");
        };
        if !self.session_exists(&session)? {
            bail!("this kitchen's Rex session is gone");
        }
        self.select(&session, None)
    }
    fn screen(&self, handle: &str, full: bool) -> Result<String> {
        let t = parse(handle)?;
        if full {
            let text = self.block(t.block, "format", json!({"trim": true}))?;
            let text = text["content"].as_str().unwrap_or_default();
            return Ok(text.trim_end_matches('\n').to_owned());
        }
        // Scrollback then screen, one line per row. The plain-text form drops the screen's
        // trailing blank rows, so its last screen-height lines can reach into scrollback.
        let rows = self.block(t.block, "size", json!({}))?["rows"]
            .as_u64()
            .context("Rex gave no screen size")? as usize;
        let vt = self.block(t.block, "format", json!({"format": "vt"}))?;
        let vt = vt["content"].as_str().context("Rex gave no screen")?;
        let mut text = Text(String::new());
        vte::Parser::new().advance(&mut text, vt.as_bytes());
        let lines: Vec<_> = text.0.split('\n').map(str::trim_end).collect();
        Ok(lines[lines.len().saturating_sub(rows)..].join("\n"))
    }
    fn press(&self, handle: &str, key: &str) -> Result<()> {
        // send-key reads letters case-insensitively, so exact text goes through send.
        let name = key.to_ascii_lowercase();
        let (command, key) = if crate::session::named_key(key)? {
            ("send-key", name.as_str())
        } else {
            ("send", key)
        };
        let t = self.current(handle)?;
        self.rex(&[command, "-b", t.block, key], None)?;
        Ok(())
    }
    fn type_text(&self, handle: &str, text: &str) -> Result<()> {
        let t = self.current(handle)?;
        // A paste event, which Rex brackets when the program asks for bracketed paste.
        self.api(
            "block.event",
            &json!({"session_id": t.session, "block_id": t.block,
                    "event": {"type": "paste", "payload": {"text": text}}}),
        )?;
        Ok(())
    }
    fn close(&mut self) -> Result<()> {
        if let Some(session) = self.session()
            && self.session_exists(&session)?
        {
            self.api("session.destroy", &json!({ "session_id": session }))?;
        }
        match fs::remove_file(&self.record) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, os::unix::fs::PermissionsExt};

    /// A stand-in `rex` that logs each call's arguments, saves each API call's input under the
    /// method's name, and answers like a Rex server with one session, `session:s`. Files beside
    /// it change its answers: `down` fails every call as an unreachable server would,
    /// `destroyed` makes the session missing, `exited` reports the tab's program exited, and
    /// `remote-only` leaves only an app on another Mac connected.
    const FAKE: &str = r#"#!/bin/sh
dir=$(dirname "$0")
printf '%s\n' "$*" >> "$dir/calls"
if [ -e "$dir/down" ]; then echo 'Error: dial unix server.sock: connection refused' >&2; exit 1; fi
[ "$5" = - ] && cat > "$dir/in-$4"
case "$2 $3 $4 $5" in
"api call session.create -") echo '{"session_id":"session:s","initial_windows":[{"window_id":"window:a","block_ids":["block:a"]}]}' ;;
"api call session.new_window -") echo '{"window_id":"window:b","block_ids":["block:b"]}' ;;
"api call session.view -")
  if [ -e "$dir/destroyed" ]; then echo 'Error: session session:s not found (status=404 code=session_not_found)' >&2; exit 1; fi
  echo '{"windows":[{"window_id":"window:a","layers":[{"blocks":[{"block_id":"block:a"}]}]},{"window_id":"window:b","layers":[{"blocks":[{"block_id":"block:c"},{"block_id":"block:b"}]}]}]}' ;;
"api call session.destroy -") touch "$dir/destroyed"; echo '{}' ;;
"api call client.list -")
  far='{"client_id":"client:far","info":{"kind":"app"},"principal":{"transport":"tailscale"}}'
  here='{"client_id":"client:here","info":{"kind":"app"},"principal":{"transport":"unix"}}'
  if [ -e "$dir/remote-only" ]; then here='{"client_id":"client:cli"}'; fi
  echo "{\"clients\":[{\"client_id\":\"client:cli\"},$far,$here]}" ;;
"block call -b block:"*) case "$6" in
  process) exit=null; [ -e "$dir/exited" ] && exit='{"code":0}'
    echo "{\"last_exit\":$exit,\"child\":{\"pid\":$(cat "$dir/login")}}" ;;
  format) case "$7" in
    *vt*) if [ -e "$dir/raced" ]; then
      printf '{"content":"old\\r\\nline 1\\r\\nline 2\\r\\nline 3\\r\\nline 4\\r\\nline 5"}\n'; exit; fi
      printf '{"content":"old\\r\\nline 1\\r\\nline\\u001b[1C2\\u001b[0m\\r\\n\\u001b[0m\\r\\n\\u001b]8;;\\u0007\\r\\n\\u001b[3;1H"}\n' ;;
    *) printf '{"content":"old\\nline 1\\nline 2\\n"}\n' ;;
    esac ;;
  size) echo '{"rows":4}' ;;
  esac ;;
*) echo '{}' ;;
esac
"#;

    struct Fake {
        dir: tempfile::TempDir,
        host: RexHost,
        /// Stands in for the `login` Rex runs a terminal's program under; its child is the agent.
        login: std::process::Child,
    }
    impl Fake {
        fn new() -> Fake {
            let dir = tempfile::tempdir().unwrap();
            let rex = dir.path().join("rex");
            fs::write(&rex, FAKE).unwrap();
            fs::set_permissions(&rex, fs::Permissions::from_mode(0o755)).unwrap();
            let login = Command::new("sh")
                .args(["-c", "sleep 60; :"])
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            fs::write(dir.path().join("login"), login.id().to_string()).unwrap();
            let host = RexHost::with_program(dir.path(), rex.into()).unwrap();
            Fake { dir, host, login }
        }
        fn calls(&self) -> Vec<String> {
            let calls = fs::read_to_string(self.dir.path().join("calls")).unwrap_or_default();
            calls.lines().map(String::from).collect()
        }
        fn input(&self, method: &str) -> Value {
            serde_json::from_slice(&fs::read(self.dir.path().join(format!("in-{method}"))).unwrap())
                .unwrap()
        }
        fn set(&self, flag: &str, on: bool) {
            let path = self.dir.path().join(flag);
            if on {
                fs::write(path, "").unwrap();
            } else {
                let _ = fs::remove_file(path);
            }
        }
        fn launch(&self, name: &str) -> Launch {
            Launch {
                program: "claude".into(),
                args: vec![],
                env: BTreeMap::from([("KITCHEN_AGENT".into(), name.into())]),
                unset: Vec::new(),
                cwd: self.dir.path().into(),
            }
        }
        /// The agent's pid: the stand-in login's child.
        fn agent(&self) -> u32 {
            let out = Command::new("pgrep")
                .args(["-P", &self.login.id().to_string()])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
        }
    }
    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = self.login.kill();
            let _ = self.login.wait();
        }
    }

    #[test]
    fn agents_open_as_tabs_of_one_session_the_kitchen_keeps() {
        let mut fake = Fake::new();
        let first = fake.host.start(&fake.launch("sous")).unwrap();
        let create = fake.input("session.create");
        let cook = fake.host.start(&fake.launch("cook")).unwrap();
        let window = fake.input("session.new_window");
        let agent = crate::platform::Process::capture(fake.agent()).unwrap();
        let id = format!("{}|{}", agent.pid, agent.started);
        assert_eq!(first, format!("session:s|block:a|{id}"));
        assert_eq!(cook, format!("session:s|block:b|{id}"));
        assert_eq!(create["initial_windows"][0]["window_label"], "sous");
        let block = &create["initial_windows"][0]["layout"]["block"];
        assert_eq!(block["options"]["shell"], "none");
        assert_eq!(
            block["options"]["command"],
            json!(["bash", "-lc", fake.launch("sous").shell()])
        );
        assert_eq!(block["options"]["cwd"], json!(fake.dir.path()));
        assert_eq!(
            (window["session_id"].clone(), window["focus"].clone()),
            (json!("session:s"), json!(false))
        );
        assert_eq!(window["window_label"], "cook");
        assert!(fake.host.alive(&cook));
        assert!(fake.host.process(&cook).is_some());
        let restarted = format!("session:s|block:b|{}|{}", agent.pid, agent.started + 1);
        assert!(
            !fake.host.alive(&restarted),
            "a reused pid is another process"
        );
        assert!(
            fake.calls()
                .iter()
                .all(|c| c.starts_with("--autostart=false "))
        );
    }

    #[test]
    fn keys_text_and_screens_reach_the_agents_tab() {
        let mut fake = Fake::new();
        let h = fake.host.start(&fake.launch("cook")).unwrap();
        fake.host.press(&h, "Enter").unwrap();
        fake.host.press(&h, "G").unwrap();
        assert!(fake.host.press(&h, "F1").is_err());
        fake.host.type_text(&h, "a secret").unwrap();
        let calls = fake.calls();
        assert!(calls.contains(&"--autostart=false send-key -b block:a enter".into()));
        assert!(calls.contains(&"--autostart=false send -b block:a G".into()));
        assert!(!calls.iter().any(|c| c.contains("secret")), "{calls:?}");
        assert_eq!(
            fake.input("block.event"),
            json!({"session_id":"session:s","block_id":"block:a",
                   "event":{"type":"paste","payload":{"text":"a secret"}}})
        );
        assert_eq!(fake.host.screen(&h, true).unwrap(), "old\nline 1\nline 2");
        // The screen ends in three blank rows, which keep "old" in the scrollback.
        assert_eq!(fake.host.screen(&h, false).unwrap(), "line 2\n\n\n");
        // Output that arrives after a plain-text capture fills those rows; the visible screen
        // comes from one capture, so it shows that output and still not "old".
        fake.set("raced", true);
        let screen = fake.host.screen(&h, false).unwrap();
        assert_eq!(screen, "line 2\nline 3\nline 4\nline 5");
    }

    #[test]
    fn no_input_reaches_a_tab_that_no_longer_runs_the_agent() {
        let mut fake = Fake::new();
        let h = fake.host.start(&fake.launch("cook")).unwrap();
        // Rex restored the tab with a new program: the tab's process is no longer the agent's parent.
        fs::write(
            fake.dir.path().join("login"),
            std::process::id().to_string(),
        )
        .unwrap();
        let before = fake.calls().len();
        assert!(fake.host.press(&h, "Enter").is_err());
        assert!(fake.host.type_text(&h, "text").is_err());
        fs::write(fake.dir.path().join("login"), fake.login.id().to_string()).unwrap();
        fake.set("exited", true);
        assert!(fake.host.press(&h, "Enter").is_err());
        let sent = fake.calls()[before..]
            .iter()
            .filter(|c| !c.contains(" process "))
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(sent, Vec::<String>::new());
    }

    #[test]
    fn an_unreachable_rex_does_not_end_a_running_agent() {
        let mut fake = Fake::new();
        let h = fake.host.start(&fake.launch("cook")).unwrap();
        fake.set("down", true);
        assert!(fake.host.alive(&h), "a failed probe isn't an exit");
        fake.set("down", false);
        fake.set("exited", true);
        assert!(!fake.host.alive(&h), "Rex says the tab's program exited");
        fake.set("exited", false);
        fake.set("destroyed", true);
        fake.set("down", true);
        let agent = fake.agent().to_string();
        Command::new("kill").arg(&agent).status().unwrap();
        let _ = fake.login.wait();
        assert!(!fake.host.alive(&h), "the agent's process is gone");
    }

    #[test]
    fn an_unreachable_rex_keeps_the_kitchens_session() {
        let mut fake = Fake::new();
        fake.host.start(&fake.launch("sous")).unwrap();
        fake.set("down", true);
        assert!(fake.host.start(&fake.launch("cook")).is_err());
        assert!(fake.host.close().is_err());
        assert!(fake.host.attach_kitchen().is_err());
        fake.set("down", false);
        assert_eq!(
            fs::read_to_string(fake.dir.path().join(RECORD)).unwrap(),
            "session:s"
        );
        let creates = fake
            .calls()
            .iter()
            .filter(|c| c.contains("session.create"))
            .count();
        assert_eq!(creates, 1);
        fake.host.close().unwrap();
        assert_eq!(
            fake.input("session.destroy"),
            json!({"session_id":"session:s"})
        );
    }

    #[test]
    fn attach_shows_the_agents_tab_in_this_macs_app() {
        let mut fake = Fake::new();
        fake.host.start(&fake.launch("sous")).unwrap();
        let cook = fake.host.start(&fake.launch("cook")).unwrap();
        let rex = fake.dir.path().join("rex").display().to_string();
        let show = |window: &[&str]| {
            [
                &rex,
                "--autostart=false",
                "-C",
                "client:here",
                "do",
                "session.select",
            ]
            .iter()
            .chain([&"session_id=session:s"])
            .chain(window)
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
        };
        assert_eq!(
            fake.host.attach(&cook).unwrap(),
            show(&["window_id=window:b"])
        );
        assert_eq!(fake.host.attach_kitchen().unwrap(), show(&[]));
        fake.set("remote-only", true);
        let error = fake.host.attach(&cook).unwrap_err().to_string();
        assert!(error.contains("no Rex app is open on this Mac"), "{error}");
    }

    #[test]
    fn stop_closes_a_tab_and_close_ends_the_session() {
        let mut fake = Fake::new();
        let cook = fake.host.start(&fake.launch("cook")).unwrap();
        fake.host.stop(&cook).unwrap();
        assert_eq!(
            fake.input("block.close"),
            json!({"session_id":"session:s","block_id":"block:a"})
        );
        fake.host.close().unwrap();
        assert_eq!(
            fake.input("session.destroy"),
            json!({"session_id":"session:s"})
        );
        assert!(fake.host.attach_kitchen().is_err());
    }

    #[test]
    fn a_kitchen_keeps_the_host_its_state_names() {
        use crate::{settings::Host, state::State, supervisor::host_kind};
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        fs::create_dir_all(project.join(".kitchen")).unwrap();
        let home = root.path().join("kitchens/k");
        fs::create_dir_all(&home).unwrap();
        let saved = json!({"name":"project","cwd":project});
        fs::write(home.join("project.json"), saved.to_string()).unwrap();
        let global = root.path().join("config.toml");
        let local = project.join(".kitchen/config.toml");
        let config = |global_text: Option<&str>, local_text: Option<&str>| {
            for (path, text) in [(&global, global_text), (&local, local_text)] {
                let _ = fs::remove_file(path);
                if let Some(text) = text {
                    fs::write(path, text).unwrap();
                }
            }
        };
        let rex = Some("host = \"rex\"");
        let tmux = Some("host = \"tmux\"");
        let fresh = State::default();
        for (global_text, local_text, host) in [
            (None, None, Host::Tmux),
            (rex, None, Host::Rex),
            (rex, tmux, Host::Tmux),
            (None, rex, Host::Rex),
        ] {
            config(global_text, local_text);
            let chose = host_kind(&home, &fresh).unwrap();
            assert_eq!(chose, host, "{global_text:?} {local_text:?}");
        }
        config(None, Some("host = \"bogus\""));
        assert!(host_kind(&home, &fresh).is_err());
        // A kitchen that has chosen keeps its host whatever the settings say now.
        let chosen = |host| State {
            host: Some(host),
            ..State::default()
        };
        config(rex, None);
        assert_eq!(host_kind(&home, &chosen(Host::Tmux)).unwrap(), Host::Tmux);
        config(None, tmux);
        assert_eq!(host_kind(&home, &chosen(Host::Rex)).unwrap(), Host::Rex);
        // State saved before kitchens kept a host ran its agents in tmux.
        config(rex, None);
        let fixture = include_str!("../tests/fixtures/v2/state.json");
        let legacy = crate::protocol::read_state(serde_json::from_str(fixture).unwrap(), "v2");
        let mut legacy = legacy.unwrap();
        assert_eq!(host_kind(&home, &legacy).unwrap(), Host::Tmux);
        // Even when its only agent is a sous in the terminal that opened it.
        legacy.agents.retain(|name, _| name == "sous");
        let terminal = crate::platform::Process { pid: 1, started: 1 };
        legacy.agents.get_mut("sous").unwrap().handle = crate::session::Handle::Terminal(terminal);
        assert_eq!(host_kind(&home, &legacy).unwrap(), Host::Tmux);
    }
}
