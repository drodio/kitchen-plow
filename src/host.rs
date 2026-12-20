//! The tmux backend owns all server, pane, and key details.
use crate::{
    platform::quote,
    session::{Host, Launch},
};
use anyhow::{Context, Result, bail};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// Kitchen's own tmux look and feel, set on its private server before the first window opens
/// so they apply whether or not the user has a tmux.conf. Each entry is one set-option call.
const SETTINGS: &[&[&str]] = &[
    // Clickable window tabs, and the wheel scrolls back through an agent's output.
    &["-g", "mouse", "on"],
    &["-g", "status", "on"],
    &["-g", "history-limit", "10000"],
    // Window numbers in the tab bar start at 1.
    &["-g", "base-index", "1"],
    &["-gw", "pane-base-index", "1"],
    // Tabs keep the agent names kitchen gives them.
    &["-g", "allow-rename", "off"],
    // Escape reaches the agent at once instead of waiting for a key sequence.
    &["-s", "escape-time", "10"],
    // A quiet status bar: kitchen on the left, plain tabs, the current tab bold cyan.
    &["-g", "status-style", "bg=default,fg=white"],
    &["-g", "status-left", "#[bold] #S "],
    &["-g", "status-right", ""],
    &["-g", "window-status-format", " #W "],
    &["-g", "window-status-current-format", "#[bold,fg=cyan] #W "],
];

/// A pane's handle, then whether its program has ended.
const PANE: &str = "#{pane_id}:#{pane_pid}:#{pane_dead}";

type Panes = std::collections::HashSet<String>;
pub struct Multiplexer {
    socket: PathBuf,
    /// The handles of the panes that were running when `seen` last asked tmux, or why it
    /// couldn't tell. A start, a stop and a close drop it.
    seen: Option<Result<Panes, String>>,
}
impl Multiplexer {
    pub fn new(home: &Path) -> Result<Self> {
        Ok(Self {
            socket: crate::runtime::socket_path(home, "host.sock")?,
            seen: None,
        })
    }
    fn attach_args(&self, h: &str) -> Vec<String> {
        [
            "tmux",
            "-S",
            &self.socket.to_string_lossy(),
            "select-window",
            "-t",
            h.split(':').next().unwrap_or(h),
            ";",
            "attach-session",
            "-t",
            "=kitchen",
        ]
        .into_iter()
        .map(String::from)
        .collect()
    }
    fn target(&self, handle: &str) -> Result<String> {
        let pane = handle.split(':').next().unwrap_or(handle);
        if self.run(&["display-message", "-p", "-t", pane, PANE])? != format!("{handle}:0") {
            bail!("stale session handle");
        }
        Ok(pane.to_owned())
    }
    /// tmux on this kitchen's server, by its absolute path.
    fn tmux(&self) -> Result<Command> {
        let mut command = Command::new(crate::platform::program("tmux")?);
        command.arg("-S").arg(&self.socket);
        Ok(command)
    }
    /// The handles of the running panes in a list-panes reply. Only a server that is gone means
    /// every pane is; any other failure, the socket's or one odd row included, gives no reading.
    fn running(socket: &Path, panes: Result<String>) -> Result<Panes> {
        let panes = match panes {
            Err(_) if !socket.try_exists()? => String::new(),
            Err(e) if e.to_string().starts_with("tmux: no server running") => String::new(),
            panes => panes.context("can't tell which agents are running")?,
        };
        let number = |s: &str| s.parse::<u32>().is_ok();
        let row = |row: &str| match row.split(':').collect::<Vec<_>>()[..] {
            [id, pid, dead @ ("0" | "1")]
                if id.strip_prefix('%').is_some_and(number) && number(pid) =>
            {
                Ok((dead == "0").then(|| format!("{id}:{pid}")))
            }
            _ => bail!("can't tell which agents are running: tmux listed a pane as {row:?}"),
        };
        panes.lines().filter_map(|r| row(r).transpose()).collect()
    }
    fn run(&self, args: &[&str]) -> Result<String> {
        let output = self.tmux()?.args(args).output()?;
        if !output.status.success() {
            bail!("tmux: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned())
    }
}
impl Host for Multiplexer {
    fn process(&self, handle: &str) -> Option<crate::platform::Process> {
        self.target(handle).ok()?;
        crate::platform::Process::capture(handle.split_once(':')?.1.parse().ok()?).ok()
    }
    fn start(&mut self, launch: &Launch) -> Result<String> {
        // A tmux server started by an older kitchen may still carry the Rex terminal's variables.
        let script = format!(
            "unset TMUX TMUX_PANE; for v in $(compgen -e); do case $v in REX_*|OSC7577_*) unset \"$v\";; esac; done; {}",
            launch.shell()
        );
        let command = format!("{}bash -lc {}", memory_cap(), quote(&script));
        let cwd = launch.cwd.to_string_lossy();
        let name = launch
            .env
            .get("KITCHEN_AGENT")
            .map(String::as_str)
            .unwrap_or("agent");
        let result = if self.run(&["has-session", "-t", "=kitchen"]).is_ok() {
            self.run(&[
                "new-window",
                "-d",
                "-P",
                "-F",
                "#{pane_id}:#{pane_pid}",
                "-t",
                "kitchen:",
                "-n",
                name,
                "-c",
                &cwd,
                "bash",
                "-c",
                &command,
            ])?
        } else {
            let mut args = vec!["start-server"];
            for setting in SETTINGS {
                args.push(";");
                args.push("set-option");
                args.extend_from_slice(setting);
            }
            args.push(";");
            let pane = self.run(
                &[
                    &args[..],
                    &[
                        "new-session",
                        "-d",
                        "-P",
                        "-F",
                        "#{pane_id}:#{pane_pid}",
                        "-s",
                        "kitchen",
                        "-x",
                        "140",
                        "-y",
                        "45",
                        "-n",
                        name,
                        "-c",
                        &cwd,
                        "bash",
                        "-c",
                        &command,
                    ],
                ]
                .concat(),
            )?;
            // A test process can die without unwinding; its server, and whatever runs in it, go too.
            // A pane that ended at once may have taken its server with it already.
            #[cfg(test)]
            let _ = self.run(&[
                "run-shell",
                "-b",
                &format!(
                    "while kill -0 {} 2>/dev/null; do sleep 1; done; tmux -S {} kill-server",
                    std::process::id(),
                    quote(&self.socket.to_string_lossy())
                ),
            ]);
            pane
        };
        // tmux starts a pane it can't enter the folder of in $HOME; the launch script then exits.
        let pane = result.split(':').next().unwrap();
        // The marker keeps a folder name's trailing spaces from the reply's trim.
        let entered = self.run(&["display-message", "-p", "-t", pane, "#{pane_current_path}|"]);
        let entered = entered
            .ok()
            .and_then(|p| p.strip_suffix('|').map(PathBuf::from));
        if entered.is_none() || fs::canonicalize(&launch.cwd).ok() != entered {
            let _ = self.run(&["kill-pane", "-t", pane]);
            let folder = launch.cwd.display();
            bail!(
                "can't start the agent in {folder}: the folder doesn't exist or can't be entered"
            );
        }
        self.run(&["set-window-option", "-t", pane, "automatic-rename", "off"])?;
        self.seen = None;
        Ok(result)
    }
    fn alive(&mut self, h: &str) -> bool {
        self.target(h).is_ok()
    }
    fn refresh(&mut self) {
        self.seen = None;
    }
    fn seen(&mut self, h: &str) -> Result<bool> {
        if self.seen.is_none() {
            // One call for every pane. A failure is kept too, so asking again doesn't call again.
            let panes = self.run(&["list-panes", "-a", "-F", PANE]);
            self.seen = Some(Self::running(&self.socket, panes).map_err(|e| format!("{e:#}")));
        }
        let seen = self.seen.as_ref().unwrap().as_ref();
        seen.map(|seen| seen.contains(h))
            .map_err(|e| anyhow::Error::msg(e.clone()))
    }
    fn owns_hook(&self, h: &str, parent: u32) -> bool {
        h.split_once(':')
            .and_then(|(_, pid)| pid.parse().ok())
            .is_some_and(|pid| crate::platform::owned_hook(parent, pid))
    }
    fn stop(&mut self, h: &str) -> Result<()> {
        if let Ok(pane) = self.target(h) {
            self.run(&["kill-pane", "-t", &pane])?;
        }
        self.seen = None;
        Ok(())
    }
    fn view(&self, h: &str) -> String {
        self.attach_args(h)
            .iter()
            .map(|s| quote(s))
            .collect::<Vec<_>>()
            .join(" ")
    }
    fn attach(&self, h: &str) -> Result<Vec<String>> {
        self.target(h)?;
        Ok(self.attach_args(h))
    }
    fn attach_kitchen(&self) -> Result<Vec<String>> {
        if self.run(&["has-session", "-t", "=kitchen"]).is_err() {
            bail!(
                "no agent in this kitchen is running in the background yet; hire a cook, or start the kitchen with kitchen open --detach"
            );
        }
        // The status line holds the window list, so turn it on; its look stays the user's own.
        Ok([
            "tmux",
            "-S",
            &self.socket.to_string_lossy(),
            "set-option",
            "-t",
            "=kitchen:",
            "status",
            "on",
            ";",
            "attach-session",
            "-t",
            "=kitchen",
        ]
        .into_iter()
        .map(String::from)
        .collect())
    }
    fn screen(&self, h: &str, full: bool) -> Result<String> {
        self.run(&[
            "capture-pane",
            "-p",
            "-t",
            &self.target(h)?,
            "-S",
            if full { "-" } else { "0" },
        ])
    }
    fn press(&self, h: &str, key: &str) -> Result<()> {
        crate::session::named_key(key)?;
        self.run(&["send-keys", "-t", &self.target(h)?, key])?;
        Ok(())
    }
    fn type_text(&self, h: &str, text: &str) -> Result<()> {
        let target = self.target(h)?;
        // On stdin, so the text never shows in a process list.
        let mut load = self
            .tmux()?
            .args(["load-buffer", "-b", "kitchen-type", "-"])
            .stdin(Stdio::piped())
            .spawn()?;
        load.stdin
            .take()
            .context("tmux stdin")?
            .write_all(text.as_bytes())?;
        if !load.wait()?.success() {
            bail!("tmux could not load the text");
        }
        // A bracketed paste where the agent asks for one.
        self.run(&["paste-buffer", "-dp", "-b", "kitchen-type", "-t", &target])?;
        Ok(())
    }
    fn close(&mut self) -> Result<()> {
        self.seen = None;
        if self.run(&["has-session", "-t", "=kitchen"]).is_ok() {
            self.run(&["kill-server"])?;
        }
        if self.socket.exists() {
            fs::remove_file(&self.socket)?;
        }
        Ok(())
    }
}

/// A test that panics still takes its server down.
/// The prefix that starts an agent in its own systemd scope under a memory limit, so a runaway
/// command (an unbounded pipe buffer, say) is killed there instead of exhausting the host and
/// taking every other agent with it. The kill takes only that command: a soft limit would
/// throttle the agent along with it, and systemd's default policy would stop the whole scope.
/// It covers the pane's processes only, not commands Codex's shared daemon runs for the agent.
/// A plain `exec` where there is no systemd user manager to ask.
#[cfg(target_os = "linux")]
fn memory_cap() -> String {
    const SCOPE: &[&str] = &[
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        "--description=kitchen-agent",
        "-p",
        "MemoryMax=16G",
        "-p",
        "OOMPolicy=continue",
    ];
    let Ok(run) = crate::platform::program("systemd-run") else {
        return "exec ".into();
    };
    let probe = Command::new(&run)
        .args(SCOPE)
        .arg("true")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !probe.is_ok_and(|s| s.success()) {
        return "exec ".into();
    }
    // tmux built with systemd moves each new pane into a scope of its own without waiting for
    // the move, so the agent waits to leave its tmux server's cgroup (a second at most) rather
    // than have that move undo this one.
    format!(
        "for _ in {{1..100}}; do [[ $(</proc/self/cgroup) != $(</proc/$PPID/cgroup) ]] && break; \
         sleep 0.01; done; exec {} {} ",
        quote(&run.to_string_lossy()),
        SCOPE.join(" ")
    )
}
#[cfg(not(target_os = "linux"))]
fn memory_cap() -> String {
    "exec ".into()
}

#[cfg(test)]
impl Drop for Multiplexer {
    fn drop(&mut self) {
        if self.socket.exists() {
            let _ = self.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    #[test]
    fn tmux_runs_by_its_absolute_path() {
        let home = tempfile::tempdir().unwrap();
        let host = Multiplexer::new(home.path()).unwrap();
        match crate::platform::program("tmux") {
            Ok(tmux) => {
                let command = host.tmux().unwrap();
                assert!(Path::new(command.get_program()).is_absolute());
                assert_eq!(command.get_program(), tmux);
                let args: Vec<_> = command.get_args().collect();
                assert_eq!(args, [std::ffi::OsStr::new("-S"), host.socket.as_os_str()]);
            }
            // Without tmux the command is refused up front, not searched for at each spawn.
            Err(_) => {
                let error = host.tmux().unwrap_err().to_string();
                assert!(error.starts_with("tmux not found in PATH"), "{error}");
            }
        }
    }
    #[test]
    fn only_a_missing_server_reads_as_no_panes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("file"), "").unwrap();
        let read = |socket: &str, panes: Result<&str, &str>| {
            let panes = panes.map(String::from);
            let panes = panes.map_err(|e| anyhow::anyhow!("tmux: {e}"));
            Multiplexer::running(&dir.path().join(socket), panes).map(|r| r.len())
        };
        // A reply is used whatever the socket path looks like, unless any row of it is odd.
        assert_eq!(read("file/below", Ok("%1:5:0\n%2:6:1")).unwrap(), 1);
        for odd in ["%1:5:0\n%2:6", "%1:5:2", "1:5:0", "%1:x:0"] {
            assert!(read("", Ok(odd)).is_err(), "{odd}");
        }
        assert_eq!(read("missing", Err("lost")).unwrap(), 0);
        assert_eq!(read("", Err("no server running on /a")).unwrap(), 0);
        // Neither another failure nor a socket path that can't be checked is a missing server.
        assert!(read("", Err("lost")).is_err() && read("file/below", Err("lost")).is_err());
        // A failed reading is kept until the next pass.
        let (socket, seen) = (dir.path().join("file/below"), None);
        let mut host = Multiplexer { socket, seen };
        assert!(host.seen("%1:5").is_err());
        host.socket = dir.path().join("missing");
        assert!(host.seen("%1:5").is_err());
        host.refresh();
        assert!(!host.seen("%1:5").unwrap());
    }
    /// The pane's screen once it shows `marker`, failing with the full screen after ten seconds.
    fn wait_for_screen(host: &Multiplexer, handle: &str, marker: &str) -> String {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let screen = host.screen(handle, false).unwrap();
            if screen.contains(marker) {
                return screen;
            }
            let full = host.screen(handle, true).unwrap();
            assert!(std::time::Instant::now() < deadline, "{full}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    /// A command that buffers without bound (`yes | script …`) once took 93 GB and the host's
    /// OOM killer with it; each agent's processes run under their own memory limit instead.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "live host check: requires the installed session host and a systemd user manager"]
    fn caps_each_agents_memory() {
        let home = tempfile::tempdir().unwrap();
        let launch = Launch {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "echo limit=$(cat /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.max)=; exec sleep 60"
                    .into(),
            ],
            env: BTreeMap::from([("KITCHEN_AGENT".into(), "capped".into())]),
            cwd: home.path().into(),
        };
        let mut host = Multiplexer::new(home.path()).unwrap();
        let handle = host.start(&launch).unwrap();
        let screen = wait_for_screen(&host, &handle, "limit=");
        assert!(
            screen.contains(&format!("limit={}=", 16u64 << 30)),
            "{screen}"
        );
    }
    #[test]
    #[ignore = "live host check: requires the installed session host"]
    fn handles_windows_and_socket_cleanup() {
        let root = std::env::temp_dir();
        let home = tempfile::Builder::new()
            .prefix(&format!("host-test-{}", "x".repeat(100)))
            .tempdir_in(root)
            .unwrap();
        let execution = "test";
        fs::create_dir_all(home.path().join("agents").join(execution)).unwrap();
        let launch = Launch {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "i=0; while [ $i -lt 250 ]; do echo line-$i; i=$((i + 1)); done; exec sleep 60"
                    .into(),
            ],
            env: BTreeMap::from([
                ("KITCHEN_EXECUTION".into(), execution.into()),
                ("KITCHEN_AGENT".into(), "cook-name".into()),
            ]),
            cwd: home.path().into(),
        };
        let mut host = Multiplexer::new(home.path()).unwrap();
        let first = host.start(&launch).unwrap();
        // The whole output, however long the login shell takes to start.
        wait_for_screen(&host, &first, "line-249");
        let short_screen = host.screen(&first, false).unwrap();
        let full_screen = host.screen(&first, true).unwrap();
        let pane = first.split(':').next().unwrap();
        let settings: Vec<_> = SETTINGS
            .iter()
            .map(|setting| {
                host.run(&["show-options", "-v", setting[0], setting[1]])
                    .unwrap()
            })
            .collect();
        let first_window = host
            .run(&["display-message", "-p", "-t", pane, "#{window_index}"])
            .unwrap();
        let window_name = host
            .run(&["display-message", "-p", "-t", pane, "#{window_name}"])
            .unwrap();
        let automatic = host
            .run(&["show-window-options", "-v", "-t", pane, "automatic-rename"])
            .unwrap();
        assert!(host.attach(&first).unwrap().contains(&pane.to_owned()));
        let active = host
            .run(&["display-message", "-p", "#{window_id}"])
            .unwrap();
        // One reading covers every pane, and a start or stop takes a new one.
        let seen = |host: &mut Multiplexer, h: &str| host.seen(h).unwrap();
        assert!(seen(&mut host, &first) && !seen(&mut host, "%99:1"));
        let second = host.start(&launch).unwrap();
        assert_ne!(first, second);
        assert!(seen(&mut host, &second));
        assert!(seen(&mut host, &first));
        // A tmux.conf that hides the status line and styles it.
        host.run(&["set-option", "-g", "status", "off"]).unwrap();
        host.run(&["set-option", "-g", "window-status-format", " #W "])
            .unwrap();
        let whole = host.attach_kitchen().unwrap();
        let commands: Vec<_> = whole[3..].split(|a| a == ";").collect();
        assert_eq!(
            commands.last().unwrap(),
            &["attach-session", "-t", "=kitchen"]
        );
        for command in &commands[..commands.len() - 1] {
            host.run(&command.iter().map(String::as_str).collect::<Vec<_>>())
                .unwrap();
        }
        let status = host
            .run(&["show-options", "-v", "-t", "=kitchen:", "status"])
            .unwrap();
        let session_options = host.run(&["show-options", "-t", "=kitchen:"]).unwrap();
        let windows = host
            .run(&["list-windows", "-t", "=kitchen", "-F", "#{window_name}"])
            .unwrap();
        assert_eq!(
            host.run(&["display-message", "-p", "#{window_id}"])
                .unwrap(),
            active
        );
        host.close().unwrap();
        assert!(!host.socket.exists());
        assert!(host.attach_kitchen().is_err());
        std::thread::sleep(std::time::Duration::from_millis(100));
        let next = host.start(&launch).unwrap();
        let old_alive = host.alive(&first);
        assert!(!seen(&mut host, &first) && seen(&mut host, &next));
        host.stop(&next).unwrap();
        assert!(!seen(&mut host, &next));
        host.close().unwrap();
        assert!(full_screen.contains("line-0\n"));
        assert!(!short_screen.contains("line-0\n"));
        assert!(full_screen.lines().count() > short_screen.lines().count());
        println!(
            "screen lines: recent={} full={}",
            short_screen.lines().count(),
            full_screen.lines().count()
        );
        assert_eq!(status, "on");
        for (setting, value) in SETTINGS.iter().zip(&settings) {
            assert_eq!(value, setting[2].trim_end(), "{setting:?}");
        }
        assert_eq!(first_window, "1");
        assert!(
            !session_options.contains("status-format")
                && !session_options.contains("window-status"),
            "{session_options}"
        );
        assert_eq!(windows, "cook-name\ncook-name");
        assert_eq!(window_name, "cook-name");
        assert_eq!(automatic, "off");
        assert!(!old_alive, "a recycled pane must not revive an old handle");
    }
    #[test]
    #[ignore = "live screen regression: uses a disposable host"]
    fn current_screen_excludes_old_popup_scrollback() {
        let home = disposable_home("screen-test-");
        let launch=Launch{program:"/bin/sh".into(),args:vec!["-c".into(),"echo OLD_POPUP; read answer; i=0; while [ $i -lt 60 ]; do echo cleared-$i; i=$((i+1)); done; read answer".into()],env:BTreeMap::from([("KITCHEN_EXECUTION".into(),"test".into())]),cwd:home.path().into()};
        let mut host = Multiplexer::new(home.path()).unwrap();
        let h = host.start(&launch).unwrap();
        for _ in 0..100 {
            if host.screen(&h, false).unwrap().contains("OLD_POPUP") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        host.press(&h, "Enter").unwrap();
        for _ in 0..100 {
            if host.screen(&h, false).unwrap().contains("cleared-59") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let visible = host.screen(&h, false).unwrap();
        let full = host.screen(&h, true).unwrap();
        host.close().unwrap();
        assert!(full.contains("OLD_POPUP"));
        assert!(
            !visible.contains("OLD_POPUP"),
            "old popup remains in the press guard's screen"
        );
    }

    #[test]
    #[ignore = "live host check: requires tmux"]
    fn typed_text_waits_for_enter() {
        let home = disposable_home("type-test-");
        let launch = Launch {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "read line; echo got:$line; read line".into()],
            env: BTreeMap::new(),
            cwd: home.path().into(),
        };
        let mut host = Multiplexer::new(home.path()).unwrap();
        let h = host.start(&launch).unwrap();
        let shows = |text| host.screen(&h, false).unwrap().contains(text);
        host.type_text(&h, "code 'a b'").unwrap();
        wait_for("typed text", || shows("code 'a b'"));
        assert!(!shows("got:"));
        host.press(&h, "Enter").unwrap();
        wait_for("submit", || shows("got:code 'a b'"));
        host.close().unwrap();
    }
    /// A bypass-permissions launch in `cwd` that leaves `ran` behind if it ever runs.
    fn touching(ran: &Path, cwd: &Path) -> Launch {
        let args = [
            "-c",
            "touch \"$0\"; sleep 30",
            &ran.to_string_lossy(),
            "--dangerously-skip-permissions",
        ];
        Launch {
            program: "/bin/sh".into(),
            args: args.map(String::from).into(),
            env: BTreeMap::new(),
            cwd: cwd.into(),
        }
    }
    #[test]
    fn a_pane_whose_folder_vanished_never_runs_its_agent() {
        // tmux starts such a pane in $HOME; the launch script itself must refuse to go on.
        let home = disposable_home("vanished-cwd-");
        let ran = home.path().join("ran");
        let launch = touching(&ran, &home.path().join("deleted"));
        // A login profile may wrap cd in a function that succeeds whatever the builtin did.
        let profile = "cd() { builtin cd \"$@\"; pwd; }; ";
        let status = Command::new("bash")
            .args(["-c", &format!("{profile}{}", launch.shell())])
            .current_dir(home.path())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success() && !ran.exists());
    }
    #[test]
    #[ignore = "live host check: requires tmux"]
    fn an_agent_starts_only_in_a_folder_tmux_entered() {
        use std::os::unix::fs::PermissionsExt;
        let home = disposable_home("launch-cwd-");
        // One that exists but can't be entered stands for one removed just before the spawn.
        let [gone, locked, spaced] =
            ["gone", "locked", "ends in a space "].map(|f| home.path().join(f));
        for folder in [&locked, &spaced] {
            fs::create_dir(folder).unwrap();
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        for (cwd, starts) in [(&gone, false), (&locked, false), (&spaced, true)] {
            let ran = home.path().join(format!("ran-{starts}"));
            let mut host = Multiplexer::new(home.path()).unwrap();
            let started = host.start(&touching(&ran, cwd)).map_err(|e| e.to_string());
            if starts {
                wait_for("the agent to run", || ran.exists());
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
            let panes = host.run(&["list-panes", "-a"]).unwrap_or_default();
            assert_eq!(
                ran.exists() && !panes.is_empty(),
                starts,
                "{cwd:?}: {panes}"
            );
            assert!(
                started
                    .as_ref()
                    .map_or_else(|e| e.contains("can't be entered"), |_| starts),
                "{started:?}"
            );
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fn disposable_home(prefix: &str) -> tempfile::TempDir {
        // Under /tmp, whatever KITCHEN_HOME says, so the socket path stays short.
        let home = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in("/tmp")
            .unwrap();
        fs::create_dir_all(home.path().join("agents/test")).unwrap();
        home
    }
    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..250 {
            if done() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("timed out waiting for {what}");
    }
    /// Run by `a_test_that_dies_takes_its_server_down`: starts a pane in the folder it is
    /// given, writes its server's socket and pid there, then panics or waits to be killed.
    #[test]
    #[ignore = "helper: run by a_test_that_dies_takes_its_server_down"]
    fn dying_test() {
        let Some(dir) = std::env::var_os("KITCHEN_DYING_TEST").map(PathBuf::from) else {
            return;
        };
        let mut host = Multiplexer::new(&dir).unwrap();
        host.start(&Launch {
            program: "/bin/sleep".into(),
            args: vec!["60".into()],
            env: BTreeMap::new(),
            cwd: dir.clone(),
        })
        .unwrap();
        let pid = host.run(&["display-message", "-p", "#{pid}"]).unwrap();
        let seen = format!("{}\n{pid}", host.socket.display());
        fs::write(dir.join("seen.tmp"), seen).unwrap();
        fs::rename(dir.join("seen.tmp"), dir.join("seen")).unwrap();
        if dir.ends_with("panic") {
            panic!("dying on purpose");
        }
        std::thread::sleep(std::time::Duration::from_secs(60));
    }

    #[test]
    #[ignore = "live host check: requires tmux"]
    fn a_test_that_dies_takes_its_server_down() {
        let root = disposable_home("dying-");
        for how in ["panic", "kill"] {
            let dir = root.path().join(how);
            fs::create_dir_all(&dir).unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["host::tests::dying_test", "--exact", "--ignored"])
                .env("KITCHEN_DYING_TEST", &dir)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            wait_for("the helper's server", || dir.join("seen").exists());
            let seen = fs::read_to_string(dir.join("seen")).unwrap();
            let (socket, pid) = seen.split_once('\n').unwrap();
            if how == "kill" {
                child.kill().unwrap();
            }
            child.wait().unwrap();
            let alive = || {
                std::process::Command::new("kill")
                    .args(["-0", pid])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            };
            wait_for(&format!("the {how} helper's server to stop"), || !alive());
            let _ = fs::remove_dir_all(Path::new(socket).parent().unwrap());
        }
    }
}
