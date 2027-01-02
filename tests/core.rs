#![cfg(feature = "test-host")]
#[path = "support/codex.rs"]
mod codex_mock;
#[allow(dead_code)]
#[path = "support/release.rs"]
mod release;
#[path = "../src/runtime.rs"]
mod runtime;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
struct Kitchen {
    home: tempfile::TempDir,
    cwd: PathBuf,
}
impl Kitchen {
    fn new() -> Self {
        Self::new_in(&std::env::temp_dir())
    }
    fn new_in(base: &Path) -> Self {
        let home = tempfile::Builder::new()
            .prefix("k2-")
            .tempdir_in(base)
            .unwrap();
        let cwd = home.path().join("plain folder");
        fs::create_dir(&cwd).unwrap();
        Self { home, cwd }
    }
    fn instance(&self) -> PathBuf {
        fs::read_dir(self.home.path().join("kitchens"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
    }
    fn command(&self) -> Command {
        self.command_with(Path::new(env!("CARGO_BIN_EXE_kitchen")))
    }
    fn command_with(&self, program: &Path) -> Command {
        let mut c = Command::new(program);
        // Nothing from the shell running the tests reaches kitchen but the tools on its PATH.
        c.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.home.path())
            .env("KITCHEN_RUNTIME_DIR", runtime::test_runtime())
            .env("KITCHEN_HOME", self.home.path())
            .env("KITCHEN_TEST_CODEX_RETRY_MS", "300")
            .env(
                "KITCHEN_TEST_AGENT",
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/agent.py"),
            )
            .current_dir(&self.cwd);
        let socket = self.home.path().join("codex.sock");
        if socket.exists() {
            c.env("KITCHEN_TEST_CODEX_SOCKET", socket);
        }
        c
    }
    fn call(&self, args: &[&str]) -> Value {
        let out = self.command().args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let response: Value = serde_json::from_slice(&out.stdout).unwrap();
        if let Some(wiki) = response["wiki"].as_str() {
            assert!(
                fs::canonicalize(wiki)
                    .unwrap()
                    .starts_with(fs::canonicalize(self.home.path()).unwrap())
            );
        }
        response
    }
    fn wait(&self, check: impl Fn(&Value) -> bool) -> Value {
        self.wait_up_to(10, check)
    }
    fn wait_up_to(&self, seconds: u64, check: impl Fn(&Value) -> bool) -> Value {
        let start = Instant::now();
        loop {
            let v = self.call(&["status", "--full"]);
            if check(&v) {
                return v;
            }
            assert!(
                start.elapsed() < Duration::from_secs(seconds),
                "timed out: {v}"
            );
            thread::sleep(Duration::from_millis(30));
        }
    }
    /// Waits for a foreground kitchen open to create the kitchen and its sous to check in.
    fn wait_for_sous(&self) -> Value {
        let start = Instant::now();
        while !self
            .command()
            .arg("status")
            .output()
            .unwrap()
            .status
            .success()
        {
            assert!(start.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(30));
        }
        self.wait(|s| {
            s["agents"].as_array().is_some_and(|agents| {
                agents
                    .iter()
                    .any(|a| a["agent"]["name"] == "sous" && a["agent"]["ready"] == true)
            })
        })
    }
    /// Leaves a prompt in the agent's mailbox, as its delivery mod would pick one up.
    fn send(&self, agent: &Value, text: &str) {
        let execution = agent["execution"].as_str().unwrap();
        let mailbox = self
            .instance()
            .join("agents")
            .join(execution)
            .join("mailbox");
        let tmp = mailbox.join("send.tmp");
        fs::write(&tmp, json!({"execution":execution,"text":text}).to_string()).unwrap();
        fs::rename(tmp, mailbox.join(format!("{}.json", uuid::Uuid::new_v4()))).unwrap();
    }
    fn open(&self) {
        self.call(&["open", "--detach"]);
        self.wait(|s| agent(s, "sous")["ready"] == true);
    }
    fn wait_for_supervisor_exit(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while runtime::socket_path(&self.instance(), "control.sock")
            .unwrap()
            .exists()
        {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        }
    }
}
impl Drop for Kitchen {
    fn drop(&mut self) {
        if let Ok(entries) = fs::read_dir(self.home.path().join("kitchens")) {
            for entry in entries.flatten() {
                let _ = self
                    .command()
                    .arg("--kitchen-id")
                    .arg(entry.file_name())
                    .arg("close")
                    .output();
            }
        }
    }
}
/// Waits for `child` to exit. One that never does fails its test by name, instead of holding up the
/// whole run.
fn wait_to_exit(child: &mut std::process::Child) -> std::process::ExitStatus {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "still running");
        thread::sleep(Duration::from_millis(30));
    }
}
/// Closes the kitchen, then puts back its folder and saved project, so a test can stage the
/// saved state a reopen will find. Close itself deletes the folder.
fn close_keeping_record(k: &Kitchen) -> PathBuf {
    let home = k.instance();
    let project = fs::read(home.join("project.json")).unwrap();
    k.call(&["close"]);
    assert!(!home.exists());
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("project.json"), project).unwrap();
    home
}
fn agent<'a>(s: &'a Value, name: &str) -> &'a Value {
    &s["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["agent"]["name"] == name)
        .unwrap()["agent"]
}

#[test]
fn older_supervisor_refusals() {
    // A supervisor that predates an op refuses it, as `main`'s decode_request does, so the CLI
    // fails rather than printing something else: a full status for `--metadata`, and a message
    // that the supervisor lacks schedules for `schedule` or filters for `status --since`.
    for (args, op, stderr) in [
        (
            &["status", "--metadata"][..],
            "status-metadata",
            "ERR_KITCHEN UNSUPPORTED: this kitchen doesn't know the request op \"status-metadata\".",
        ),
        (
            &["schedule", "ls"][..],
            "schedule-ls",
            "ERR_KITCHEN UNSUPPORTED: This kitchen's supervisor does not support schedules. Restart the supervisor with a version that supports `kitchen schedule`.",
        ),
        (
            &["status", "--full", "--since", "e.1"][..],
            "status-changes",
            "ERR_KITCHEN This kitchen's supervisor does not support this status filter. Run `kitchen status --full` without filters.",
        ),
        (
            &["status", "--full", "--latest"][..],
            "status-latest",
            "ERR_KITCHEN This kitchen's supervisor does not support this status filter. Run `kitchen status --full` without filters.",
        ),
        // It would press the key if `press` just carried the session as a field it doesn't know.
        (
            &["press", "eng", "3", "--expect", "x", "--execution", "e1"][..],
            "press-in",
            "ERR_KITCHEN UNSUPPORTED: this kitchen doesn't know the request op \"press-in\".",
        ),
    ] {
        let k = Kitchen::new();
        let home = k.home.path().join("kitchens/legacy");
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join("project.json"),
            json!({"name":"legacy","cwd":k.cwd}).to_string(),
        )
        .unwrap();
        let socket = runtime::socket_path(&home, "control.sock").unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let old = thread::spawn(move || {
            use std::io::{BufRead, BufReader};
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let refused = json!({"version":2,"error":format!("UNSUPPORTED: this kitchen doesn't know the request op \"{op}\".")});
            writeln!(&stream, "{refused}").unwrap();
            line
        });
        let out = k
            .command()
            .args(["--kitchen", "legacy"])
            .args(args)
            .output()
            .unwrap();
        let asked: Value = serde_json::from_str(&old.join().unwrap()).unwrap();
        assert_eq!(asked["op"], op);
        assert!(!out.status.success());
        assert!(out.stdout.is_empty(), "{args:?}");
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), stderr);
    }
}

#[test]
fn status_since_and_tickets_narrow_a_full_status() {
    let k = Kitchen::new();
    k.open();
    let full = k.call(&["status", "--full"]);
    let cursor = full["cursor"].as_str().unwrap();
    let id = k.call(&["ticket", "sous", "since the cursor"])["ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    k.call(&["hire", "flash"]);
    let changed = k.call(&["status", "--full", "--since", cursor]);
    let ids: Vec<_> = changed["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| &t["id"])
        .collect();
    assert_eq!(ids, [&json!(id)]);
    assert!(agent(&changed, "sous")["ready"] == true);
    let named = k.call(&["status", "--full", "--tickets", &id]);
    assert_eq!(named["tickets"][0]["id"], json!(id));
    assert_eq!(changed["lifecycle"][0]["agent"], "flash");
    assert_eq!(named["lifecycle"], json!([]));
    assert!(changed["schedules"].is_array() && named["schedules"].is_array());
    let latest = k.call(&["status", "--full", "--latest"]);
    assert!(latest["tickets"].is_array() && latest["reports"].is_array());
    assert!(latest.get("cursor").is_none(), "{latest}");
    assert_eq!(latest["lifecycle"], json!([]));
    for args in [
        &["status", "--since", cursor][..],
        &["status", "--full", "--since", "stale.1"],
        &["status", "--full", "--tickets", "nope"],
        &["status", "--latest"],
        &["status", "--full", "--latest", "--tickets", &id],
    ] {
        let out = k.command().args(args).output().unwrap();
        assert!(!out.status.success() && out.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn plain_process_roundtrip_queue_replay_and_nested_hooks() {
    let k = Kitchen::new();
    k.open();
    let state = k.call(&["status", "--full"]);
    k.send(agent(&state, "sous"), "EXERCISE");
    let state = k.wait(|s| !s["reports"].as_array().unwrap().is_empty());
    assert!(!k.cwd.join(".git").exists());
    let sous = agent(&state, "sous");
    let received = k
        .instance()
        .join("agents")
        .join(sous["execution"].as_str().unwrap())
        .join("received.jsonl");
    k.wait(|s| s["reports"][0]["sent_to"].is_string());
    let received = fs::read_to_string(&received).unwrap();
    assert!(received.contains("Cook worker"));
    assert!(
        received.contains("From: sous\\nWrite the test result"),
        "{received}"
    );
    // The worker stays busy on the first ticket for longer than the checks below take on a slow
    // runner, so the second one is still queued when they look.
    let first = k.call(&["ticket", "worker", "sleep=3 first"])["ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    k.wait(|s| {
        s["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == first && t["status"] == "delivered")
    });
    let second = k.call(&["ticket", "worker", "second"])["ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    let state = k.call(&["status", "--full"]);
    assert_eq!(
        state["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == second)
            .unwrap()["status"],
        "queued"
    );
    // The metadata view names who ticketed whom and when, and never the ticket's words.
    let meta = k.call(&["status", "--metadata"]);
    let queued = meta["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == second)
        .unwrap();
    assert_eq!(
        (
            queued["from"].clone(),
            queued["to"].clone(),
            queued["state"].clone()
        ),
        (json!("sous"), json!("worker"), json!("queued"))
    );
    assert!(queued["first_seen"].as_u64().is_some());
    assert!(!meta.to_string().contains("sleep=3"));
    let worker = agent(&state, "worker");
    let exec = worker["execution"].as_str().unwrap();
    // A nested Claude inherits the launch marker, but its session is not this cook.
    let mut child = k
        .command()
        .args(["hook", "--marker"])
        .env("KITCHEN_EXECUTION", exec)
        .env("KITCHEN_INSTANCE", k.instance())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(),"{}",json!({"hook_event_name":"Stop","session_id":"nested-session","prompt_id":worker["prompt"],"last_assistant_message":"wrong"})).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
    let state = k.wait(|s| {
        s["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == second && t["status"] == "completed")
    });
    assert!(
        !state["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["text"] == "wrong")
    );
    let report = state["reports"][0]["id"].as_str().unwrap();
    k.call(&["reports", "--ack", report]);
    assert!(
        k.call(&["reports"])["reports"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["id"] != report)
    );
    // Stop just the sous, let a cook finish, then bring the sous back without wiping cooks.
    let sous = agent(&state, "sous");
    let pid = sous["handle"]["Hosted"]
        .as_str()
        .unwrap()
        .parse::<i32>()
        .unwrap();
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    wait_for_exit(pid.into());
    let id = k.call(&["ticket", "worker", "after sous exits"])["ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    // Reopening preserves the cook and delivers outstanding reports to the sous.
    k.call(&["open", "--resume", "--detach"]);
    let state = k.wait(|s| {
        s["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == id && t["status"] == "completed")
    });
    assert_eq!(agent(&state, "worker")["execution"], exec);
    assert_ne!(agent(&state, "sous")["execution"], sous["execution"]);
    let session = agent(&state, "sous")["session"].clone();
    k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["acknowledged"] == false)
            .all(|r| r["sent_to"] == session)
    });
    let out = k.command().args(["peek", "worker"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("UNSUPPORTED"));
}
/// open --detach --no-wait returns while the sous still sits on Claude's first-run screens; it
/// becomes ready once it gets past them. --no-wait is refused without --detach.
#[test]
fn open_detach_no_wait_returns_before_the_sous_checks_in() {
    let k = Kitchen::new();
    let out = k.command().args(["open", "--no-wait"]).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--detach"), "{err}");
    let first_run = k.home.path().join("first-run");
    fs::write(&first_run, "").unwrap();
    k.call(&["open", "--detach", "--no-wait"]);
    let state = k.call(&["status", "--full"]);
    assert_eq!(agent(&state, "sous")["ready"], false, "{state}");
    fs::remove_file(&first_run).unwrap();
    k.wait(|s| agent(s, "sous")["ready"] == true);
}
#[test]
fn hooks_are_silent_even_when_unmarked_or_broken() {
    let k = Kitchen::new();
    for args in [
        vec!["hook"],
        vec!["hook", "--marker"],
        vec!["hook", "--bad-argument"],
        vec!["statusline-segment"],
    ] {
        let out = k.command().args(args).output().unwrap();
        assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
    }
    assert!(!k.home.path().join("state.json").exists());
}
#[test]
fn hook_ignores_state_from_a_newer_kitchen() {
    let k = Kitchen::new();
    let mut state: Value = serde_json::from_str(
        &fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v0/state.json"),
        )
        .unwrap(),
    )
    .unwrap();
    // The test host owns a hook whose parent is the handle's process, so this cook owns the hook.
    state["agents"]["worker"]["handle"] = json!({"Hosted": std::process::id().to_string()});
    let execution = state["agents"]["worker"]["execution"].clone();
    for (version, recorded) in [
        (1, true),
        (2, true),
        (3, true),
        (4, true),
        (5, true),
        (6, true),
        (7, true),
        (8, true),
        (9, true),
        (10, true),
        (11, true),
        (12, true),
        (13, true),
        (14, true),
        (15, true),
        (16, true),
        (17, true),
        (18, true),
        (19, true),
        (20, true),
        (21, false),
        (0, false),
    ] {
        let home = k.home.path().join(format!("kitchens/v{version}"));
        fs::create_dir_all(home.join("events")).unwrap();
        state["version"] = json!(version);
        let bytes = if version == 0 {
            b"{corrupt".to_vec()
        } else {
            serde_json::to_vec(&state).unwrap()
        };
        fs::write(home.join("state.json"), bytes).unwrap();
        let mut child = k
            .command()
            .args(["hook", "--marker"])
            .env("KITCHEN_EXECUTION", execution.as_str().unwrap())
            .env("KITCHEN_INSTANCE", &home)
            .env("CLAUDE_CODE_MESSAGING_SOCKET", "/inbox.sock")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(
            child.stdin.take().unwrap(),
            "{}",
            json!({"hook_event_name":"Stop","session_id":"s","last_assistant_message":"done"})
        )
        .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
        let events: Vec<_> = fs::read_dir(home.join("events")).unwrap().collect();
        assert_eq!(!events.is_empty(), recorded, "state version {version}");
        // A release-10 supervisor drops an event without its session's socket.
        for event in events {
            let event: Value =
                serde_json::from_slice(&fs::read(event.unwrap().path()).unwrap()).unwrap();
            assert_eq!(event["socket"], "/inbox.sock");
        }
    }
}
#[test]
fn supervisor_outlives_opening_process_group() {
    use std::os::unix::process::CommandExt;
    let k = Kitchen::new();
    let mut command = k.command();
    command.args(["open", "--detach"]);
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut opener = command.spawn().unwrap();
    let group = opener.id() as i32;
    assert!(opener.wait().unwrap().success());
    unsafe {
        libc::kill(-group, libc::SIGHUP);
    }
    thread::sleep(Duration::from_millis(100));
    k.call(&["status", "--full"]);
}

#[test]
fn report_while_sous_is_down_replays_on_reopen() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
    let id = k.call(&["ticket", "worker", "sleep=0.5 finish while sous is down"])["ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    let state = k.wait(|s| agent(s, "worker")["prompt"].is_string());
    let old = agent(&state, "sous")["execution"].clone();
    let worker = agent(&state, "worker")["execution"].clone();
    let pid = agent(&state, "sous")["handle"]["Hosted"]
        .as_str()
        .unwrap()
        .parse::<i32>()
        .unwrap();
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == id)
    });
    k.call(&["open", "--resume", "--detach"]);
    let state = k.wait(|s| s["reports"][0]["sent_to"].is_string());
    assert_ne!(agent(&state, "sous")["execution"], old);
    assert_eq!(agent(&state, "worker")["execution"], worker);
    assert_eq!(
        state["reports"][0]["sent_to"],
        agent(&state, "sous")["session"]
    );
}

/// An open that found the sous running brought back the supervisor that had died.
fn assert_revived(output: &Output) {
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{error}");
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(answer["already_running"], true, "{answer}");
}

#[test]
fn confirmed_delivery_survives_restart() {
    for buffered in [false, true] {
        let k = Kitchen::new();
        k.open();
        k.call(&["hire", "worker"]);
        k.wait(|s| agent(s, "worker")["ready"] == true);
        let id = k.call(&["ticket", "worker", "sleep=0.8 crash test"])["ticket"]
            .as_str()
            .unwrap()
            .to_owned();
        let state = k.wait(|s| agent(s, "worker")["prompt"].is_string());
        let worker = agent(&state, "worker")["execution"]
            .as_str()
            .unwrap()
            .to_owned();
        unsafe {
            libc::kill(
                state["supervisor_pid"].as_i64().unwrap() as i32,
                libc::SIGKILL,
            );
        }
        if buffered {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let completed =
            fs::read_dir(k.instance().join("events")).unwrap().any(|e| {
                let path = e.unwrap().path();
                path.extension().is_some_and(|x| x == "json")
                    && serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap()["payload"]
                        ["hook_event_name"]
                        == "Stop"
            });
                if completed {
                    break;
                }
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(30));
            }
        } else {
            thread::sleep(Duration::from_millis(50));
        }
        let output = k
            .command_with(&k.instance().join("bin/kitchen"))
            .args(["open", "--detach"])
            .output()
            .unwrap();
        assert_revived(&output);
        assert!(
            fs::canonicalize(k.instance().join("bin/kitchen")).is_ok(),
            "reopen must not create a self-referential binary link"
        );
        let state = k.wait(|s| {
            s["reports"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["ticket"] == id)
        });
        assert_eq!(state["reports"][0]["outcome"], "completed");
        let text = state["reports"][0]["text"].as_str().unwrap();
        // The ticket came from this test's shell, not the sous.
        assert!(text.contains("Completed by worker") && text.contains("\nFrom: outside\n"));
        thread::sleep(Duration::from_millis(900));
        let received = fs::read_to_string(
            k.instance()
                .join("agents")
                .join(worker)
                .join("received.jsonl"),
        )
        .unwrap();
        assert_eq!(received.lines().filter(|l| l.contains(&id)).count(), 1);
    }
}

#[test]
fn one_home_hosts_two_project_folders() {
    let k = Kitchen::new();
    k.open();
    let first = k.call(&["status", "--full"]);
    let other = k.home.path().join("second-project");
    fs::create_dir(&other).unwrap();
    let out = k
        .command()
        .current_dir(&other)
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = k
        .command()
        .current_dir(&other)
        .args(["status", "--full"])
        .output()
        .unwrap();
    let second: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_ne!(
        agent(&first, "sous")["execution"],
        agent(&second, "sous")["execution"]
    );
    let out = k
        .command()
        .args(["--kitchen", "second-project", "status", "--full"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["supervisor_pid"],
        second["supervisor_pid"]
    );
    let hired = k.call(&[
        "--kitchen",
        "second-project",
        "hire",
        "separate",
        "--cwd",
        ".",
    ]);
    assert_eq!(hired["agent"], "separate");
    let second_state = k.call(&["--kitchen", "second-project", "status", "--full"]);
    assert_eq!(
        agent(&second_state, "separate")["cwd"],
        fs::canonicalize(&k.cwd).unwrap().to_string_lossy().as_ref()
    );
    assert!(
        k.command()
            .current_dir(&other)
            .arg("close")
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        k.call(&["status", "--full"])["supervisor_pid"],
        first["supervisor_pid"]
    );
}

#[test]
fn a_supervisor_crash_mid_delivery_never_resends_a_ticket() {
    for claimed in [false, true] {
        let k = Kitchen::new();
        k.open();
        k.call(&["hire", "worker"]);
        let state = k.wait(|s| agent(s, "worker")["ready"] == true);
        let mailbox = k
            .instance()
            .join("agents")
            .join(agent(&state, "worker")["execution"].as_str().unwrap())
            .join("mailbox");
        unsafe {
            libc::kill(
                state["supervisor_pid"].as_i64().unwrap() as i32,
                libc::SIGKILL,
            );
        }
        thread::sleep(Duration::from_millis(100));
        let path = k.instance().join("state.json");
        let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        state["tickets"].as_array_mut().unwrap().push(
            json!({"id":"uncertain","cook":"worker","text":"must not resend","status":"delivering"}),
        );
        state["agents"]["worker"]["active"] = json!("uncertain");
        state["agents"]["worker"]["busy"] = json!(true);
        fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        // Nothing posted: a build from before the mailbox sent it, or this one died before posting.
        // Claimed: the mod took it while the supervisor was down, and its outcome settles it.
        if claimed {
            fs::write(mailbox.join("uncertain.claimed"), "{}").unwrap();
        }
        let output = k.command().args(["open", "--detach"]).output().unwrap();
        assert_revived(&output);
        if claimed {
            let state = k.wait(|s| agent(s, "worker")["ready"] == true);
            assert_eq!(agent(&state, "worker")["active"], "uncertain");
            assert!(state["reports"].as_array().unwrap().is_empty(), "{state}");
            fs::write(mailbox.join("uncertain.accepted"), "").unwrap();
            let state = k.wait(|s| {
                s["tickets"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["full_id"] == "uncertain" && t["status"] == "delivered")
            });
            assert_eq!(agent(&state, "worker")["active"], "uncertain");
            assert!(state["reports"].as_array().unwrap().is_empty(), "{state}");
            continue;
        }
        let state = k.wait(|s| !s["reports"].as_array().unwrap().is_empty());
        let report = &state["reports"][0];
        let received = fs::read_to_string(mailbox.parent().unwrap().join("received.jsonl"))
            .unwrap_or_default();
        assert_eq!(report["outcome"], "interrupted");
        assert!(
            report["text"]
                .as_str()
                .unwrap()
                .contains("Kitchen did not resend it")
        );
        assert!(!received.contains("must not resend"), "{received}");
    }
}

#[test]
fn statusline_composes_user_command_and_is_silent_on_error() {
    let k = Kitchen::new();
    k.open();
    let mut child = k
        .command()
        .arg("statusline")
        .env("KITCHEN_INSTANCE", k.instance())
        .env("KITCHEN_AGENT", "sous")
        .env(
            "KITCHEN_USER_STATUSLINE",
            "cat >/dev/null; printf 'user line'; exit 1",
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{{}}").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "user line | plain folder | cooks 0/0 | unread 0\n"
    );
    let output = k
        .command()
        .arg("statusline")
        .env("KITCHEN_INSTANCE", k.instance())
        .env("KITCHEN_AGENT", "sous")
        .env("KITCHEN_USER_STATUSLINE", "exit 1")
        .output()
        .unwrap();
    assert!(output.status.success() && output.stdout.is_empty() && output.stderr.is_empty());
    let output = k
        .command()
        .arg("statusline")
        .env("KITCHEN_INSTANCE", k.home.path().join("missing"))
        .env("KITCHEN_AGENT", "sous")
        .env("KITCHEN_USER_STATUSLINE", "printf 'user line'")
        .output()
        .unwrap();
    assert!(output.status.success() && output.stderr.is_empty());
    assert_eq!(output.stdout, b"user line\n");
    let output = k.command().args(["attach", "sous"]).output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("UNSUPPORTED"));
}

#[test]
fn launch_preserves_remote_name_model_and_effort() {
    let k = Kitchen::new();
    k.open();
    for (name, effort, expected) in [("low", "low", "low"), ("ultra", "ultra", "max")] {
        k.call(&["hire", name, "--model", "sonnet", "--effort", effort]);
        let state = k.wait(|s| agent(s, name)["ready"] == true);
        let path = k
            .instance()
            .join("agents")
            .join(agent(&state, name)["execution"].as_str().unwrap())
            .join("launch-args.json");
        let args: Vec<String> = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert!(args.contains(&format!("--remote-control=plain folder/{name}")));
        assert!(args.windows(2).any(|pair| pair == ["--model", "sonnet"]));
        assert!(args.windows(2).any(|pair| pair == ["--effort", expected]));
        // --add-dir would stop the launch at Claude's trust question for an untrusted folder.
        assert!(!args.iter().any(|a| a == "--add-dir"), "{args:?}");
        let settings = args[args.iter().position(|a| a == "--settings").unwrap() + 1].clone();
        let settings: Value = serde_json::from_slice(&fs::read(settings).unwrap()).unwrap();
        let allowed = &settings["permissions"]["allow"];
        for dir in [&state["notes"], &state["wiki"]] {
            let dir = dir.as_str().unwrap();
            for tool in ["Read", "Edit"] {
                let rule = json!(format!("{tool}(/{dir}/**)"));
                assert!(allowed.as_array().unwrap().contains(&rule), "{allowed}");
            }
        }
    }
}

/// The settings file an agent was launched with.
fn launch_settings(k: &Kitchen, a: &Value) -> Value {
    let args = launch_args(k, a);
    let path = &args[args.iter().position(|x| x == "--settings").unwrap() + 1];
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

/// The folders an agent loads plugins from, past kitchen's own two.
fn extra_plugin_dirs(k: &Kitchen, a: &Value) -> Vec<String> {
    let args = launch_args(k, a);
    let dirs = args.windows(2).filter(|w| w[0] == "--plugin-dir");
    dirs.skip(2).map(|w| w[1].clone()).collect()
}

/// Writes the global kitchen.json, private to the user as kitchen requires.
fn write_global(k: &Kitchen, text: impl AsRef<[u8]>) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = fs::canonicalize(k.home.path())
        .unwrap()
        .join("kitchen.json");
    fs::write(&path, text).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    path
}

#[test]
fn a_cook_hired_under_an_account_starts_through_its_launcher_on_every_launch() {
    let k = Kitchen::new();
    write_global(
        &k,
        json!({"accounts": {"work": {"launcher": ["/usr/bin/env", "PROFILE_SENTINEL=work"]}}})
            .to_string(),
    );
    k.open();
    let launch_env = |s: &Value, name: &str| -> Value {
        let execution = agent(s, name)["execution"].as_str().unwrap().to_owned();
        let path = k
            .instance()
            .join(format!("agents/{execution}/launch-env.json"));
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    };
    k.call(&["hire", "eng", "--account", "work"]);
    k.call(&["hire", "plain"]);
    let ready = k.wait(|s| agent(s, "eng")["ready"] == true && agent(s, "plain")["ready"] == true);
    assert_eq!(launch_env(&ready, "eng")["PROFILE_SENTINEL"], "work");
    assert!(launch_env(&ready, "plain")["PROFILE_SENTINEL"].is_null());
    // The launcher is given Claude's whole command line.
    assert!(launch_args(&k, agent(&ready, "eng")).contains(&"--settings".to_owned()));
    let row = |name: &str| {
        k.call(&["status"])["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(row("eng")["account"], "work");
    assert!(row("plain").get("account").is_none());

    // A resumed cook starts through the same launcher.
    let first = agent(&ready, "eng")["execution"].clone();
    k.call(&["suspend"]);
    k.call(&["open", "--resume", "--detach"]);
    let resumed =
        k.wait(|s| agent(s, "eng")["ready"] == true && agent(s, "eng")["execution"] != first);
    assert_eq!(launch_env(&resumed, "eng")["PROFILE_SENTINEL"], "work");
    assert_eq!(row("eng")["account"], "work");
}

#[test]
fn a_cook_under_an_account_does_not_inherit_the_default_accounts_login() {
    let k = Kitchen::new();
    write_global(
        &k,
        json!({"accounts": {"work": {"launcher": ["/usr/bin/env", "PROFILE_SENTINEL=work"]}}})
            .to_string(),
    );
    // The default account's settings sign Claude in through a key helper, which outranks a token.
    let default_config = k.home.path().join(".claude");
    fs::create_dir_all(&default_config).unwrap();
    fs::write(
        default_config.join("settings.json"),
        json!({"apiKeyHelper": "echo default-account-key"}).to_string(),
    )
    .unwrap();
    // The supervisor runs with the default account's login in its environment.
    let mut open = k.command();
    for var in [
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CONFIG_DIR",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_BASE_URL",
        "AWS_ACCESS_KEY_ID",
    ] {
        open.env(var, "default-account");
    }
    // Claude settings that don't choose a login still reach every cook.
    open.env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "1234");
    assert!(
        open.args(["open", "--detach"])
            .output()
            .unwrap()
            .status
            .success()
    );
    k.call(&["hire", "eng", "--account", "work"]);
    k.call(&["hire", "plain"]);
    let ready = k.wait(|s| agent(s, "eng")["ready"] == true && agent(s, "plain")["ready"] == true);
    let launch_env = |name: &str| -> Value {
        let execution = agent(&ready, name)["execution"]
            .as_str()
            .unwrap()
            .to_owned();
        let path = k
            .instance()
            .join(format!("agents/{execution}/launch-env.json"));
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    };
    let (eng, plain) = (launch_env("eng"), launch_env("plain"));
    assert_eq!(eng["PROFILE_SENTINEL"], "work");
    assert_eq!(eng["CLAUDE_CODE_MAX_OUTPUT_TOKENS"], "1234");
    for var in [
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_BASE_URL",
        "AWS_ACCESS_KEY_ID",
    ] {
        assert!(eng[var].is_null(), "{var} reached the work cook: {eng}");
        // A cook without an account keeps the default login.
        assert_eq!(plain[var], "default-account");
    }
    // The work cook reads a clean folder kitchen keeps for the account, not ~/.claude.
    let config = PathBuf::from(eng["CLAUDE_CONFIG_DIR"].as_str().unwrap());
    assert_eq!(
        fs::canonicalize(&config).unwrap(),
        fs::canonicalize(k.instance().join("accounts/work")).unwrap()
    );
    assert!(
        !fs::read_dir(&config).unwrap().any(|_| true),
        "{config:?} is not empty"
    );
    assert_eq!(plain["CLAUDE_CONFIG_DIR"], "default-account");
}

#[test]
fn a_moved_cook_resumes_its_conversation_through_the_new_accounts_launcher() {
    let k = Kitchen::new();
    write_global(
        &k,
        json!({"accounts": {"work": {"launcher": ["/usr/bin/env", "PROFILE_SENTINEL=work"]}}})
            .to_string(),
    );
    k.open();
    k.call(&["hire", "eng"]);
    let ready = k.wait(|s| agent(s, "eng")["ready"] == true);
    let (first, session) = (
        agent(&ready, "eng")["execution"].clone(),
        agent(&ready, "eng")["session"].as_str().unwrap().to_owned(),
    );
    let transcript = PathBuf::from(agent(&ready, "eng")["transcript"].as_str().unwrap());
    fs::write(&transcript, "{\"turn\":1}\n").unwrap();
    let launch_env = |s: &Value| -> Value {
        let execution = agent(s, "eng")["execution"].as_str().unwrap().to_owned();
        let path = k
            .instance()
            .join(format!("agents/{execution}/launch-env.json"));
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    };

    let moved = k.call(&["move", "eng", "--account", "work"]);
    assert_eq!(moved["to"], "work");
    assert!(moved["from"].is_null());
    let after =
        k.wait(|s| agent(s, "eng")["ready"] == true && agent(s, "eng")["execution"] != first);
    assert_eq!(launch_env(&after)["PROFILE_SENTINEL"], "work");
    let args = launch_args(&k, agent(&after, "eng"));
    let at = args.iter().position(|a| a == "--resume").expect("resumed");
    assert_eq!(args[at + 1], session);
    // Its conversation was copied to where the work account's Claude looks for it.
    let copy = fs::canonicalize(k.instance())
        .unwrap()
        .join("accounts/work/projects")
        .join(transcript.parent().unwrap().file_name().unwrap())
        .join(transcript.file_name().unwrap());
    assert_eq!(fs::read_to_string(&copy).unwrap(), "{\"turn\":1}\n");
    let row = k.call(&["status"])["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "eng")
        .unwrap()
        .clone();
    assert_eq!(row["account"], "work");

    // Without --account it moves back to the user's own login.
    let second = agent(&after, "eng")["execution"].clone();
    k.call(&["move", "eng"]);
    let back =
        k.wait(|s| agent(s, "eng")["ready"] == true && agent(s, "eng")["execution"] != second);
    assert!(launch_env(&back)["PROFILE_SENTINEL"].is_null());
    assert!(agent(&back, "eng")["agent"].get("account").is_none());
    // A move keeps the cook on the roster, so its history still holds only the hire.
    let history = back["lifecycle"].as_array().unwrap();
    assert_eq!(history.len(), 1, "{history:?}");
    assert_eq!(history[0]["execution"], first);
}

/// Claude looked for the conversation in the launcher's folder, found none and exited, after the
/// move had already stopped the agent.
#[test]
fn a_move_whose_launcher_reads_another_config_folder_stops_nothing_and_names_the_setting() {
    let k = Kitchen::new();
    let folder = |name: &str| {
        let path = fs::canonicalize(k.home.path()).unwrap().join(name);
        fs::create_dir(&path).unwrap();
        path
    };
    let (read, other) = (folder("read-by-claude"), folder("other"));
    let accounts = |config_dir: Option<&Path>| {
        let set = format!("CLAUDE_CONFIG_DIR={}", read.display());
        let mut work = json!({"launcher": ["/usr/bin/env", set]});
        if let Some(dir) = config_dir {
            work["config_dir"] = json!(dir);
        }
        write_global(&k, json!({"accounts": {"work": work}}).to_string());
    };
    accounts(None);
    k.open();
    k.call(&["hire", "eng"]);
    let ready = k.wait(|s| agent(s, "eng")["ready"] == true && agent(s, "sous")["ready"] == true);
    for name in ["eng", "sous"] {
        fs::write(agent(&ready, name)["transcript"].as_str().unwrap(), "{}\n").unwrap();
    }
    let moves: [(&str, &[&str]); 2] = [
        ("eng", &["move", "eng", "--account", "work"]),
        (
            "sous",
            &["move", "--cutover", "--account", "work", "--", "sous"],
        ),
    ];
    let says = format!("Set config_dir to {}", read.display());
    for (attempt, config_dir) in [None, Some(other.as_path())].into_iter().enumerate() {
        accounts(config_dir);
        for (name, args) in moves {
            k.call(args);
            // Each refusal is told once.
            let after = k.wait(|s| {
                let told = s["reports"].as_array().unwrap().iter();
                told.filter(|r| r["cook"] == name && r["text"].as_str().unwrap().contains(&says))
                    .count()
                    > attempt
            });
            let (was, is) = (agent(&ready, name), agent(&after, name));
            assert_eq!(is["execution"], was["execution"], "{name} {config_dir:?}");
            assert_eq!(is["handle"], was["handle"], "{name} {config_dir:?}");
            assert!(is["account"].is_null(), "{name} {config_dir:?}");
            let mut rows = after["agents"].as_array().unwrap().iter();
            let row = rows.find(|a| a["agent"]["name"] == name).unwrap();
            assert_eq!(row["alive"], true, "{name} {config_dir:?}");
        }
    }

    // With the setting it asks for, both moves go through and Claude finds the conversation.
    accounts(Some(&read));
    for (name, args) in moves {
        k.call(args);
        let first = agent(&ready, name);
        k.wait(|s| {
            agent(s, name)["ready"] == true
                && agent(s, name)["account"] == "work"
                && agent(s, name)["execution"] != first["execution"]
        });
        let transcript = Path::new(first["transcript"].as_str().unwrap());
        let copy = read
            .join("projects")
            .join(transcript.parent().unwrap().file_name().unwrap())
            .join(transcript.file_name().unwrap());
        assert_eq!(fs::read_to_string(copy).unwrap(), "{}\n", "{name}");
    }
}

#[test]
fn a_cook_moved_mid_turn_carries_the_rest_of_that_turn_to_the_new_account() {
    let k = Kitchen::new();
    write_global(
        &k,
        json!({"accounts": {"work": {"launcher": ["/usr/bin/env"]}}}).to_string(),
    );
    k.open();
    k.call(&["hire", "eng"]);
    let ready = k.wait(|s| agent(s, "eng")["ready"] == true);
    let first = agent(&ready, "eng")["execution"].clone();
    let transcript = PathBuf::from(agent(&ready, "eng")["transcript"].as_str().unwrap());
    fs::write(&transcript, "{\"turn\":1}\n").unwrap();
    k.call(&["ticket", "eng", "sleep=3 a long turn"]);
    k.wait(|s| agent(s, "eng")["busy"] == true);

    k.call(&["move", "eng", "--account", "work"]);
    // The cook is still in its turn, and Claude keeps writing that turn to the old transcript.
    let mut old = fs::OpenOptions::new()
        .append(true)
        .open(&transcript)
        .unwrap();
    std::io::Write::write_all(&mut old, b"{\"turn\":2}\n").unwrap();
    drop(old);
    k.wait(|s| agent(s, "eng")["ready"] == true && agent(s, "eng")["execution"] != first);

    let copy = fs::canonicalize(k.instance())
        .unwrap()
        .join("accounts/work/projects")
        .join(transcript.parent().unwrap().file_name().unwrap())
        .join(transcript.file_name().unwrap());
    assert_eq!(
        fs::read_to_string(&copy).unwrap(),
        "{\"turn\":1}\n{\"turn\":2}\n"
    );
}

#[test]
fn a_busy_sous_cuts_over_with_its_conversation_and_queued_work() {
    let k = Kitchen::new();
    let account_config = k.home.path().join("work-account");
    fs::create_dir(&account_config).unwrap();
    write_global(
        &k,
        json!({"accounts": {"work": {
            "launcher": ["/usr/bin/env", "PROFILE_SENTINEL=work"],
            "config_dir": account_config,
        }}})
        .to_string(),
    );
    k.open();
    let instance = k.instance();
    let lead_id = instance.file_name().unwrap().to_str().unwrap();
    k.call(&["hire", "worker"]);
    let ready = k.wait(|s| agent(s, "worker")["ready"] == true);
    let worker = agent(&ready, "worker");
    let old = agent(&ready, "sous");
    let session = old["session"].as_str().unwrap();
    let transcript = Path::new(old["transcript"].as_str().unwrap());
    let transcript_text =
        "{\"type\":\"user\",\"message\":{\"content\":\"Continue the saved work\"}}\n";
    fs::write(transcript, transcript_text).unwrap();

    let peer = k.home.path().join("peer");
    fs::create_dir(&peer).unwrap();
    let out = k
        .command()
        .current_dir(&peer)
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let question = k.call(&["ticket", "sous", "Question for peer", "--kitchen", "peer"]);
    let question_id = question["ticket"].as_str().unwrap();
    let from_peer = |work, options: &[&str]| {
        let out = k
            .command()
            .current_dir(&peer)
            .args(["--kitchen-id", lead_id, "ticket", "sous", work])
            .args(options)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let response: Value = serde_json::from_slice(&out.stdout).unwrap();
        response["ticket"].as_str().unwrap().to_owned()
    };

    // Hold the accepted turn until its process exits, independent of machine speed.
    fs::write(k.home.path().join("hold-sous-turn"), "").unwrap();
    let active = k.call(&["ticket", "sous", "HOLD_SOUS_TURN"])["ticket"].clone();
    k.wait(|s| {
        agent(s, "sous")["busy"] == true
            && s["tickets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["full_id"] == active && t["status"] == "completed")
    });
    let reply = from_peer("QUEUED_PEER_ANSWER", &["--reply-to", question_id]);
    let followup = from_peer("QUEUED_PEER_QUESTION", &[]);
    let worker_ticket = k.call(&["ticket", "worker", "PRESERVE_UNREAD_REPORT"])["ticket"].clone();
    let before = k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == worker_ticket)
    });
    let report = before["reports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["ticket"] == worker_ticket)
        .unwrap();
    assert!(report["sent_to"].is_null());
    assert_eq!(report["acknowledged"], false);

    k.call(&["move", "--cutover", "--account", "work", "--", "sous"]);
    let after = k.wait(|s| {
        agent(s, "sous")["execution"] != old["execution"]
            && s["tickets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["full_id"] == followup && t["status"] == "completed")
            && s["reports"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["full_id"] == report["full_id"] && r["sent_to"] == session)
    });
    let sous = agent(&after, "sous");
    assert_eq!(sous["session"], session);
    assert_eq!(sous["account"], "work");
    assert_eq!(agent(&after, "worker")["execution"], worker["execution"]);
    assert_eq!(agent(&after, "worker")["handle"], worker["handle"]);
    assert!(
        after["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["full_id"] == report["full_id"] && r["acknowledged"] == false)
    );

    let dir = instance
        .join("agents")
        .join(sous["execution"].as_str().unwrap());
    let args: Vec<String> =
        serde_json::from_slice(&fs::read(dir.join("launch-args.json")).unwrap()).unwrap();
    assert!(
        args.windows(2)
            .any(|pair| pair[0] == "--resume" && pair[1] == session)
    );
    let env: Value =
        serde_json::from_slice(&fs::read(dir.join("launch-env.json")).unwrap()).unwrap();
    assert_eq!(env["PROFILE_SENTINEL"], "work");
    let launched_config = Path::new(env["CLAUDE_CONFIG_DIR"].as_str().unwrap());
    assert_eq!(
        fs::canonicalize(launched_config).unwrap(),
        fs::canonicalize(account_config).unwrap()
    );
    let copied = launched_config
        .join("projects")
        .join(transcript.parent().unwrap().file_name().unwrap())
        .join(transcript.file_name().unwrap());
    assert_eq!(fs::read_to_string(copied).unwrap(), transcript_text);

    let tickets = after["tickets"].as_array().unwrap();
    let accepted = tickets.iter().find(|t| t["full_id"] == active).unwrap();
    assert_eq!(accepted["status"], "completed");
    let answered = tickets.iter().find(|t| t["full_id"] == reply).unwrap();
    assert_eq!(answered["status"], "completed");
    assert_eq!(answered["reply_to"], question_id);
    let queried = tickets.iter().find(|t| t["full_id"] == followup).unwrap();
    assert_eq!(queried["origin"], answered["origin"]);
    let received = fs::read_to_string(dir.join("received.jsonl")).unwrap();
    assert!(!received.contains("HOLD_SOUS_TURN"), "{received}");
    assert!(
        received.contains("Continue the interrupted work from this conversation."),
        "{received}"
    );
    assert!(received.contains("PRESERVE_UNREAD_REPORT"), "{received}");
    let answer = received.find("QUEUED_PEER_ANSWER").unwrap();
    let question = received.find("QUEUED_PEER_QUESTION").unwrap();
    assert!(answer < question, "{received}");
    assert!(
        received.contains(&format!("Answer to your ticket {question_id}")),
        "{received}"
    );
    assert!(
        received.contains(&format!("--reply-to {followup}")),
        "{received}"
    );
}

/// The `--model` its sous was last launched with.
fn lead_model_flag(k: &Kitchen, s: &Value) -> Option<String> {
    let execution = agent(s, "sous")["execution"].as_str().unwrap();
    let path = k
        .instance()
        .join(format!("agents/{execution}/launch-args.json"));
    let args: Vec<String> = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let mut pairs = args.windows(2);
    pairs.find(|p| p[0] == "--model").map(|p| p[1].clone())
}
/// A kitchen whose sous runs on the `work` account, and that sous. The account's launcher starts it
/// with what `sentinel` holds.
fn open_on_work_account(k: &Kitchen) -> Value {
    fs::write(k.home.path().join("sentinel"), "right").unwrap();
    let script = format!(
        "PROFILE_SENTINEL=$(cat '{}') exec \"$@\"",
        k.home.path().join("sentinel").display()
    );
    let work = json!({"launcher": ["/bin/sh", "-c", script, "sh"]});
    write_global(k, json!({"accounts": {"work": work}}).to_string());
    k.open();
    let first = agent(&k.call(&["status", "--full"]), "sous").clone();
    fs::write(first["transcript"].as_str().unwrap(), "{}\n").unwrap();
    k.call(&["move", "--cutover", "--account", "work", "--", "sous"]);
    let ready =
        k.wait(|s| agent(s, "sous")["ready"] == true && agent(s, "sous")["account"] == "work");
    agent(&ready, "sous").clone()
}

#[test]
fn a_busy_sous_changes_model_and_back_keeping_its_account_conversation_and_queue() {
    let k = Kitchen::new();
    let lead = open_on_work_account(&k);
    fs::write(k.home.path().join("hold-sous-turn"), "").unwrap();
    k.call(&["ticket", "sous", "HOLD_SOUS_TURN"]);
    k.wait(|s| agent(s, "sous")["busy"] == true);
    let queued = k.call(&["ticket", "sous", "SENT_DURING_THE_SWITCH"])["ticket"].clone();

    let told = k.call(&["lead-model", "opus"]);
    assert_eq!((&told["from"], &told["to"]), (&Value::Null, &json!("opus")));
    let after = k.wait(|s| {
        let mut tickets = s["tickets"].as_array().unwrap().iter();
        agent(s, "sous")["cutover"].is_null()
            && tickets.any(|t| t["full_id"] == queued && t["status"] == "completed")
    });
    let sous = agent(&after, "sous");
    assert_eq!(lead_model_flag(&k, &after).as_deref(), Some("opus"));
    assert_eq!(
        (&sous["model"], &sous["account"]),
        (&json!("opus"), &json!("work"))
    );
    assert_eq!(sous["session"], lead["session"]);
    let received = k.instance().join(format!(
        "agents/{}/received.jsonl",
        sous["execution"].as_str().unwrap()
    ));
    let received = fs::read_to_string(received).unwrap();
    assert!(
        received.contains("Your model changed while you were working."),
        "{received}"
    );
    assert!(received.contains("SENT_DURING_THE_SWITCH"), "{received}");

    let again = k.command().args(["lead-model", "opus"]).output().unwrap();
    let error = String::from_utf8_lossy(&again.stderr);
    assert!(error.contains("already runs on that model"), "{error}");

    // Changing the account keeps the model, and `default` is saved, so later resumes name it too.
    k.wait(|s| agent(s, "sous")["ready"] == true && agent(s, "sous")["busy"] == false);
    k.call(&["move", "--cutover", "--", "sous"]);
    let own =
        k.wait(|s| agent(s, "sous")["ready"] == true && agent(s, "sous")["account"].is_null());
    assert_eq!(lead_model_flag(&k, &own).as_deref(), Some("opus"));
    k.call(&["lead-model", "default"]);
    let back =
        k.wait(|s| agent(s, "sous")["ready"] == true && agent(s, "sous")["model"] == "default");
    // Resumed without the flag, Claude would stay on opus.
    assert_eq!(lead_model_flag(&k, &back).as_deref(), Some("default"));
    assert_eq!(agent(&back, "sous")["session"], lead["session"]);
}

#[test]
fn a_model_change_that_loses_the_conversation_is_undone_by_open_resume() {
    let k = Kitchen::new();
    let lead = open_on_work_account(&k);
    let sentinel = k.home.path().join("sentinel");
    fs::write(k.home.path().join("hold-sous-turn"), "").unwrap();
    k.call(&["ticket", "sous", "HOLD_SOUS_TURN"]);
    k.wait(|s| agent(s, "sous")["busy"] == true);
    let queued = k.call(&["ticket", "sous", "WORK_AFTER_RECOVERY"])["ticket"].clone();
    fs::write(&sentinel, "wrong-session").unwrap();
    k.call(&["lead-model", "opus"]);
    let failed = k.wait(|s| {
        let mut rows = s["agents"].as_array().unwrap().iter();
        agent(s, "sous")["cutover"]["phase"] == "failed"
            && rows.any(|a| a["agent"]["name"] == "sous" && a["alive"] == false)
    });
    assert!(
        agent(&failed, "sous")["model"].is_null(),
        "still reports the model it had"
    );
    let why = agent(&failed, "sous")["blocked"]["reason"]
        .as_str()
        .unwrap();
    assert!(why.contains("kitchen lead-model MODEL"), "{why}");

    fs::write(&sentinel, "right").unwrap();
    k.call(&["open", "--resume", "--detach"]);
    let resumed = k.wait(|s| {
        let mut tickets = s["tickets"].as_array().unwrap().iter();
        tickets.any(|t| t["full_id"] == queued && t["status"] == "completed")
    });
    let sous = agent(&resumed, "sous");
    assert!(sous["cutover"].is_null(), "{sous}");
    assert!(sous["model"].is_null());
    assert_eq!(lead_model_flag(&k, &resumed), None);
    let received = k.instance().join(format!(
        "agents/{}/received.jsonl",
        sous["execution"].as_str().unwrap()
    ));
    let received = fs::read_to_string(received).unwrap();
    assert!(received.contains("Your model changed"), "{received}");
    assert_eq!(
        (&sous["account"], &sous["session"]),
        (&json!("work"), &lead["session"])
    );
}

#[test]
fn an_account_change_after_a_failed_model_change_drops_the_model_and_is_told_as_one() {
    let k = Kitchen::new();
    open_on_work_account(&k);
    fs::write(k.home.path().join("hold-sous-turn"), "").unwrap();
    k.call(&["ticket", "sous", "HOLD_SOUS_TURN"]);
    k.wait(|s| agent(s, "sous")["busy"] == true);
    fs::write(k.home.path().join("sentinel"), "wrong-session").unwrap();
    k.call(&["lead-model", "opus"]);
    k.wait(|s| agent(s, "sous")["cutover"]["phase"] == "failed");

    k.call(&["move", "--cutover", "--", "sous"]);
    let after =
        k.wait(|s| agent(s, "sous")["ready"] == true && agent(s, "sous")["account"].is_null());
    assert!(agent(&after, "sous")["model"].is_null());
    assert_eq!(lead_model_flag(&k, &after), None);
    let received = k.instance().join(format!(
        "agents/{}/received.jsonl",
        agent(&after, "sous")["execution"].as_str().unwrap()
    ));
    k.wait(|_| fs::read_to_string(&received).is_ok_and(|r| r.contains("Your account changed")));
}

/// Every text turn asked of `thread`, the role turn first.
fn codex_turns(mock: &codex_mock::Server, thread: &Value) -> Vec<Value> {
    let requests = mock.requests().into_iter();
    requests
        .filter(|r| r["method"] == "turn/start" && r["params"]["threadId"] == *thread)
        .map(|r| r["params"].clone())
        .collect()
}
fn turn_text(turn: &Value) -> &str {
    turn["input"][0]["text"].as_str().unwrap()
}
/// Whether the sous leads on `backend`, with no switch left.
fn leads_on(s: &Value, backend: &str) -> bool {
    let sous = agent(s, "sous");
    s["lead_switch"].is_null() && sous["backend"] == backend && sous["ready"] == true
}
fn received_by_sous(k: &Kitchen, s: &Value) -> String {
    let execution = agent(s, "sous")["execution"].as_str().unwrap();
    let path = k
        .instance()
        .join(format!("agents/{execution}/received.jsonl"));
    fs::read_to_string(path).unwrap_or_default()
}
#[test]
fn a_sous_moves_to_codex_and_back_with_its_queue_its_reports_and_a_handoff() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let lead = open_on_work_account(&k);
    let said = [
        json!({"type":"user","timestamp":"2026-01-01T00:00:00Z","message":{"content":"SHIP_THE_BLUE_BUTTON"}}),
        json!({"type":"assistant","timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"text","text":"I asked eng to paint it."}]}}),
    ];
    let transcript = lead["transcript"].as_str().unwrap();
    fs::write(transcript, format!("{}\n{}\n", said[0], said[1])).unwrap();
    k.call(&["hire", "eng"]);
    fs::write(k.home.path().join("hold-sous-turn"), "").unwrap();
    k.call(&["ticket", "sous", "HOLD_SOUS_TURN"]);
    k.wait(|s| agent(s, "sous")["busy"] == true);
    let waiting = k.call(&["ticket", "sous", "SENT_TO_THE_CLAUDE_SOUS"])["ticket"].clone();
    k.call(&["ticket", "eng", "PAINT_IT"]);
    k.wait(|s| !s["reports"].as_array().unwrap().is_empty());

    // The Claude sous never runs another turn: its usage may be why it is replaced.
    let told = k.call(&["lead-model", "--backend", "codex", "sol"]);
    assert_eq!(
        (&told["from"], &told["to"]),
        (&json!("claude"), &json!("codex"))
    );
    let on_codex = k.wait(|s| {
        leads_on(s, "codex")
            && ticket_status(s, &waiting) == "completed"
            && !s["reports"][0]["sent_to"].is_null()
            && agent(s, "sous")["busy"] == false
    });
    let sous = agent(&on_codex, "sous").clone();
    assert_eq!(
        (&sous["model"], &sous["account"]),
        (&json!("sol"), &Value::Null)
    );
    let turns = codex_turns(&mock, &sous["session"]);
    let texts: Vec<_> = turns.iter().map(turn_text).collect();
    assert!(
        texts[0].starts_with("You are the Sous Chef."),
        "{}",
        texts[0]
    );
    assert!(texts[0].contains("kitchen reports --ack"), "{}", texts[0]);
    let handoff = k.instance().join("notes/sous-handoff.md");
    assert!(texts[1].contains(handoff.to_str().unwrap()), "{}", texts[1]);
    assert!(
        texts[2].contains("From: outside\nSENT_TO_THE_CLAUDE_SOUS"),
        "{}",
        texts[2]
    );
    assert!(
        texts[3].contains("Cook eng") && texts[3].contains("PAINT_IT"),
        "{}",
        texts[3]
    );
    assert_eq!(texts.len(), 4, "{texts:?}");
    // Without network access its commands can't reach kitchen's socket.
    assert!(
        turns
            .iter()
            .all(|t| t["sandboxPolicy"]["networkAccess"] == true)
    );
    let written = fs::read_to_string(&handoff).unwrap();
    for part in [
        "moved from Claude to Codex",
        "in the middle of a turn",
        "SHIP_THE_BLUE_BUTTON",
        "I asked eng to paint it.",
        "SENT_TO_THE_CLAUDE_SOUS",
        "`eng`: role _default, on Claude",
    ] {
        assert!(written.contains(part), "no {part:?} in {written}");
    }
    let reports = on_codex["reports"].as_array().unwrap();
    assert!(reports.iter().all(|r| r["cook"] == "eng"), "{reports:?}");

    // And back, from the middle of a turn.
    let session = sous["session"].as_str().unwrap();
    let day = k.home.path().join(".codex/sessions/2026/01/01");
    fs::create_dir_all(&day).unwrap();
    let item = json!({"type":"event_msg","timestamp":"2026-01-01T00:00:02Z","payload":{"type":"item_completed","item":{"type":"AgentMessage","content":[{"type":"Text","text":"SAID_ON_CODEX"}]}}});
    fs::write(
        day.join(format!("rollout-1-{session}.jsonl")),
        format!("{item}\n"),
    )
    .unwrap();
    k.call(&["ticket", "sous", "LONG_TURN sleep=5"]);
    k.wait(|s| agent(s, "sous")["busy"] == true);
    let later = k.call(&["ticket", "sous", "SENT_TO_THE_CODEX_SOUS"])["ticket"].clone();
    k.call(&["lead-model", "--backend", "claude"]);
    let back = k.wait(|s| {
        leads_on(s, "claude")
            && ticket_status(s, &later) == "completed"
            && received_by_sous(&k, s).contains("PAINT_IT")
    });
    let sous = agent(&back, "sous");
    assert_eq!(sous["account"], "work", "as it was before Codex");
    assert_ne!(sous["session"], lead["session"]);
    let received = received_by_sous(&k, &back);
    assert!(received.contains(handoff.to_str().unwrap()), "{received}");
    assert!(received.contains("SENT_TO_THE_CODEX_SOUS"), "{received}");
    let written = fs::read_to_string(&handoff).unwrap();
    for part in [
        "moved from Codex to Claude",
        "in the middle of a turn",
        "SAID_ON_CODEX",
    ] {
        assert!(written.contains(part), "no {part:?} in {written}");
    }
    let requests = mock.requests();
    let asked = |method: &str| {
        requests
            .iter()
            .any(|r| r["method"] == method && r["params"]["threadId"] == session)
    };
    assert!(asked("turn/interrupt") && asked("thread/archive"));
}

#[test]
fn a_codex_sous_that_cannot_start_leaves_the_claude_one_leading() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let lead = open_on_work_account(&k);
    // Codex answers, so the old sous is stopped, and then it won't take the role.
    mock.reject(&["turn/start"]);
    k.call(&["lead-model", "--backend", "codex"]);
    let back = k.wait(|s| {
        leads_on(s, "claude")
            && received_by_sous(&k, s).contains("could not start the sous on Codex")
    });
    let sous = agent(&back, "sous");
    assert_eq!(
        (&sous["session"], &sous["account"]),
        (&lead["session"], &json!("work"))
    );
    assert_ne!(sous["execution"], lead["execution"]);
    let received = received_by_sous(&k, &back);
    assert!(received.contains("rejected turn/start"), "{received}");
    k.call(&["ticket", "sous", "STILL_LEADING"]);
    k.wait(|s| received_by_sous(&k, s).contains("STILL_LEADING"));
}

#[test]
fn a_move_to_a_codex_that_does_not_answer_is_refused_before_the_sous_stops() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let lead = open_on_work_account(&k);
    mock.reject(&["model/list"]);
    let refused = |args: &[&str], why: &str| {
        let out = k.command().args(args).output().unwrap();
        let error = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success() && error.contains(why), "{error}");
    };
    refused(
        &["lead-model", "--backend", "codex", "sol"],
        "rejected model/list",
    );
    refused(&["lead-model", "--backend", "agy"], "claude or codex");
    refused(
        &["lead-model", "--backend", "claude"],
        "already runs on Claude",
    );
    refused(
        &["lead-model", "--backend", "codex", "opus"],
        "other backend",
    );
    let after = k.call(&["status", "--full"]);
    assert!(after["lead_switch"].is_null());
    assert_eq!(agent(&after, "sous")["execution"], lead["execution"]);
}

#[test]
fn a_claude_sous_that_cannot_start_leaves_the_codex_one_leading() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.call(&["open", "--backend", "codex", "--detach"]);
    let lead = agent(&k.wait(|s| leads_on(s, "codex")), "sous").clone();
    fs::write(k.home.path().join("exit-start"), "").unwrap();
    k.call(&["lead-model", "--backend", "claude"]);
    let back =
        k.wait(|s| leads_on(s, "codex") && agent(s, "sous")["execution"] != lead["execution"]);
    assert_eq!(agent(&back, "sous")["session"], lead["session"]);
    k.wait(|_| {
        codex_turns(&mock, &lead["session"])
            .iter()
            .any(|t| turn_text(t).contains("could not start the sous on Claude"))
    });
}

#[test]
fn a_kitchen_opens_on_codex_and_resumes_the_same_conversation() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.call(&["open", "--backend", "codex", "--model", "sol", "--detach"]);
    // The command returns once the sous can take tickets.
    let lead = agent(&k.call(&["status", "--full"]), "sous").clone();
    assert_eq!(
        (&lead["ready"], &lead["backend"]),
        (&json!(true), &json!("codex"))
    );
    k.call(&["ticket", "sous", "BEFORE"]);
    k.wait(|s| agent(s, "sous")["busy"] == false && ticket_done(s, "BEFORE"));
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    let listed = k.call(&["ls"]);
    assert_eq!(listed["kitchens"][0]["resumable"], true, "{listed}");
    k.call(&["open", "--resume", "--detach"]);
    let resumed = k.wait(|s| leads_on(s, "codex"));
    assert_eq!(agent(&resumed, "sous")["session"], lead["session"]);
    k.call(&["ticket", "sous", "AFTER"]);
    k.wait(|s| ticket_done(s, "AFTER"));
    let turns = codex_turns(&mock, &lead["session"]);
    assert!(turn_text(turns.last().unwrap()).ends_with("AFTER"));
    assert!(resumed["reports"].as_array().unwrap().is_empty());

    // Another model needs no restart: Codex takes one with each turn.
    let out = k.command().args(["lead-model", "opus"]).output().unwrap();
    assert!(!out.status.success());
    k.call(&["lead-model", "gpt-6-astra"]);
    k.call(&["ticket", "sous", "ON_ASTRA"]);
    k.wait(|s| ticket_done(s, "ON_ASTRA"));
    let turns = codex_turns(&mock, &lead["session"]);
    assert_eq!(turns.last().unwrap()["model"], "gpt-6-astra");

    let out = (k.command().args(["open", "--backend", "codex", "--detach"]))
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("already has a sous"), "{error}");
}
fn ticket_done(s: &Value, text: &str) -> bool {
    let mut tickets = s["tickets"].as_array().unwrap().iter();
    tickets.any(|t| t["text"] == text && t["status"] == "completed")
}

/// Runs a command that must fail, and returns what it said.
fn refusal_of(k: &Kitchen, args: &[&str]) -> String {
    let out = k.command().args(args).output().unwrap();
    assert!(!out.status.success(), "{args:?} worked");
    String::from_utf8_lossy(&out.stderr).into_owned()
}
fn open_on_codex(k: &Kitchen) -> Value {
    k.call(&["open", "--backend", "codex", "--detach"]);
    agent(&k.wait(|s| leads_on(s, "codex")), "sous").clone()
}

#[test]
fn a_sous_that_has_exited_moves_to_codex() {
    let k = Kitchen::new();
    let _mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    let s = k.call(&["status", "--full"]);
    kill_hard(hosted(agent(&s, "sous")));
    k.wait(|s| agent(s, "sous")["ready"] == false);
    k.call(&["lead-model", "--backend", "codex"]);
    k.wait(|s| leads_on(s, "codex"));
}

#[test]
fn a_kitchen_whose_claude_sous_cannot_resume_moves_to_codex() {
    let k = Kitchen::new();
    let _mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    fs::create_dir_all(k.home.path().join(".claude")).unwrap();
    k.open();
    let s = k.call(&["status", "--full"]);
    fs::write(agent(&s, "sous")["transcript"].as_str().unwrap(), "{}\n").unwrap();
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    fs::write(k.home.path().join(".claude/signed-out"), "").unwrap();
    refusal_of(&k, &["open", "--resume", "--detach"]);
    k.call(&["lead-model", "--backend", "codex"]);
    k.wait(|s| leads_on(s, "codex"));
    k.call(&["open", "--resume", "--detach"]);
}

#[test]
fn what_codex_refuses_or_loses_still_reaches_the_sous() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let lead = open_on_codex(&k);
    k.call(&["hire", "eng"]);
    // Refused, so nothing started: it all waits, and nobody is told that it was lost.
    mock.reject(&["turn/start"]);
    let first = k.call(&["ticket", "sous", "T_ONE"])["ticket"].clone();
    let second = k.call(&["ticket", "sous", "T_TWO"])["ticket"].clone();
    k.call(&["ticket", "eng", "REFUSED_WORK"]);
    k.wait(|s| !s["reports"].as_array().unwrap().is_empty());
    thread::sleep(MANY_TICKS);
    let s = k.call(&["status", "--full"]);
    assert_eq!(ticket_status(&s, &first), "queued");
    assert_eq!(ticket_status(&s, &second), "queued");
    assert_eq!(
        s["reports"].as_array().unwrap().len(),
        1,
        "{}",
        s["reports"]
    );
    mock.reject(&[]);
    let turns = |text: &str| {
        let sent = codex_turns(&mock, &lead["session"]);
        let mut sent = sent.iter().map(|t| turn_text(t).to_owned());
        sent.by_ref().filter(|t| t.contains(text)).count()
    };
    let s = k.wait(|s| !s["reports"][0]["sent_to"].is_null() && turns("REFUSED_WORK") > 0);
    let sent = codex_turns(&mock, &lead["session"]);
    let last = |text: &str| sent.iter().rposition(|t| turn_text(t).contains(text));
    assert!(last("T_ONE") < last("T_TWO") && last("T_TWO") < last("REFUSED_WORK"));
    assert_eq!(ticket_status(&s, &first), "completed");
    assert_eq!(ticket_status(&s, &second), "completed");
    assert_eq!(
        s["reports"].as_array().unwrap().len(),
        1,
        "{}",
        s["reports"]
    );

    // Codex takes this one and hangs up, so it isn't sent again: the sous is pointed to it.
    mock.drop_answer("LOST_WORK");
    k.call(&["ticket", "eng", "LOST_WORK"]);
    k.wait(|_| turns("Kitchen can't tell whether you got report") == 1);
    thread::sleep(MANY_TICKS);
    assert_eq!(turns("LOST_WORK"), 1);
}

#[test]
fn a_sous_whose_conversation_is_gone_keeps_its_queue_after_a_failed_move() {
    for from in ["claude", "codex"] {
        let k = Kitchen::new();
        let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
        let to = if from == "claude" {
            k.open();
            let s = k.call(&["status", "--full"]);
            let _ = fs::remove_file(agent(&s, "sous")["transcript"].as_str().unwrap());
            fs::write(k.home.path().join("hold-sous-turn"), "").unwrap();
            k.call(&["ticket", "sous", "HOLD_SOUS_TURN"]);
            mock.reject(&["turn/start"]);
            "codex"
        } else {
            open_on_codex(&k);
            k.call(&["ticket", "sous", "LONG_TURN sleep=5"]);
            mock.reject(&["thread/resume"]);
            fs::write(k.home.path().join("exit-start"), "").unwrap();
            "claude"
        };
        let lead = agent(&k.wait(|s| agent(s, "sous")["busy"] == true), "sous").clone();
        let waiting = k.call(&["ticket", "sous", "NEVER_SENT"])["ticket"].clone();
        k.call(&["lead-model", "--backend", to]);
        // Neither sous can start, so it stays stopped, with its conversation and its queue.
        let s = k.wait(|s| agent(s, "sous")["blocked"]["id"] == "startup");
        let sous = agent(&s, "sous");
        assert_eq!(
            (&sous["backend"], &sous["session"]),
            (&json!(from), &lead["session"])
        );
        assert_eq!(ticket_status(&s, &waiting), "queued", "{from}");
        let said = sous["blocked"]["reason"].as_str().unwrap();
        assert!(said.contains("kitchen open --resume"), "{said}");
        let error = refusal_of(&k, &["open", "--detach"]);

        // What it names starts a new conversation, and the queue goes there.
        let s = if from == "claude" {
            for text in [said, &error] {
                assert!(text.contains("kitchen start-over"), "{text}");
            }
            let over = k.call(&["start-over"]);
            assert_eq!(over["code"], "started_over", "{over}");
            k.call(&["start-delivery", over["attempt"].as_str().unwrap()]);
            k.wait(|s| ticket_status(s, &waiting) == "completed")
        } else {
            for text in [said, &error, &refusal_of(&k, &["start-over"])] {
                assert!(text.contains("lead-model --backend claude"), "{text}");
            }
            fs::remove_file(k.home.path().join("exit-start")).unwrap();
            k.call(&["lead-model", "--backend", "claude"]);
            k.wait(|s| leads_on(s, "claude") && ticket_status(s, &waiting) == "completed")
        };
        assert_ne!(agent(&s, "sous")["session"], lead["session"], "{from}");
        let received = received_by_sous(&k, &s);
        assert!(received.contains("NEVER_SENT"), "{received}");
        assert!(received.contains("sous-handoff.md"), "{received}");
    }
}

#[test]
fn a_stopped_kitchen_whose_codex_conversation_is_gone_moves_to_claude_as_it_says() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let lead = open_on_codex(&k);
    suspend(&k);
    mock.reject(&["thread/resume"]);
    for args in [&["open", "--detach"][..], &["start-over"]] {
        let said = refusal_of(&k, args);
        let (first, then) = (
            said.find("kitchen open --resume"),
            said.find("kitchen lead-model --backend claude"),
        );
        assert!(first.is_some() && first < then, "{said}");
    }
    let said = refusal_of(&k, &["open", "--resume", "--detach"]);
    assert!(said.contains("lead-model --backend claude"), "{said}");
    k.call(&["lead-model", "--backend", "claude"]);
    let s = k.wait(|s| leads_on(s, "claude"));
    assert_ne!(agent(&s, "sous")["session"], lead["session"]);
}

#[test]
fn a_codex_turn_that_could_not_be_stopped_is_stopped_later_or_reported() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let lead = open_on_codex(&k);
    k.call(&["ticket", "sous", "LONG_TURN sleep=5"]);
    let busy = k.wait(|s| agent(s, "sous")["prompt"].is_string());
    let turn = agent(&busy, "sous")["prompt"].clone();
    mock.reject(&["turn/interrupt"]);
    k.call(&["lead-model", "--backend", "claude"]);
    k.wait(|s| leads_on(s, "claude"));
    let interrupts = || {
        let requests = mock.requests().into_iter();
        let ours =
            requests.filter(|r| r["method"] == "turn/interrupt" && r["params"]["turnId"] == turn);
        ours.count()
    };
    k.wait(|_| interrupts() == 2);
    let handoff = fs::read_to_string(k.instance().join("notes/sous-handoff.md")).unwrap();
    assert!(
        handoff.contains("didn't confirm that it stopped"),
        "{handoff}"
    );
    assert_ne!(lead["session"], Value::Null);
}

/// How many turns of `thread` were asked for with `text` in them.
fn turns_with(mock: &codex_mock::Server, thread: &Value, text: &str) -> usize {
    let turns = codex_turns(mock, thread);
    turns.iter().filter(|t| turn_text(t).contains(text)).count()
}

#[test]
fn one_message_codex_refuses_holds_nothing_else_up() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let lead = open_on_codex(&k);
    k.call(&["hire", "eng"]);
    mock.reject_text("TOO_LONG");
    let long = k.call(&["ticket", "sous", "TOO_LONG"])["ticket"].clone();
    let refused = k.wait(|s| agent(s, "sous")["blocked"]["id"] == "codex-refuses");
    let why = agent(&refused, "sous")["blocked"]["reason"].as_str();
    assert!(why.unwrap().contains("maximum length"), "{refused}");
    let brief = k.call(&["status"]);
    let rows = brief["agents"].as_array().unwrap();
    let row = rows.iter().find(|a| a["name"] == "sous").unwrap();
    assert_eq!(
        (&row["state"], &row["blocked"]["id"]),
        (&json!("blocked"), &json!("codex-refuses"))
    );
    let short = k.call(&["ticket", "sous", "SHORT"])["ticket"].clone();
    let s =
        k.wait(|s| ticket_status(s, &short) == "completed" && ticket_status(s, &long) != "queued");
    assert_eq!(ticket_status(&s, &long), "interrupted");
    k.wait(|_| {
        turns_with(
            &mock,
            &lead["session"],
            "Codex refused this ticket and took others",
        ) == 1
    });

    // The same for a report, which stays in kitchen reports.
    k.call(&["ticket", "eng", "TOO_LONG"]);
    k.call(&["ticket", "eng", "NEXT_ONE"]);
    let s = k.wait(|s| {
        turns_with(&mock, &lead["session"], "Codex refused to hand you report") == 1
            && turns_with(&mock, &lead["session"], "NEXT_ONE") == 1
            && agent(s, "sous")["blocked"].is_null()
    });
    let reports = s["reports"].as_array().unwrap();
    let refused = |r: &&Value| {
        let sent = r["sent_to"].as_str().unwrap_or_default();
        sent.starts_with("refused by Codex")
    };
    assert_eq!(reports.iter().filter(refused).count(), 1, "{reports:?}");
}

#[test]
fn a_ticket_codex_refuses_can_be_withdrawn_and_is_not_offered_again() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let lead = open_on_codex(&k);
    mock.reject_text("TOO_LONG");
    let long = k.call(&["ticket", "sous", "TOO_LONG"])["ticket"].clone();
    k.wait(|s| agent(s, "sous")["blocked"]["id"] == "codex-refuses");
    k.call(&["withdraw", long.as_str().unwrap()]);
    let offered = turns_with(&mock, &lead["session"], "TOO_LONG");
    let short = k.call(&["ticket", "sous", "SHORT"])["ticket"].clone();
    let s = k
        .wait(|s| ticket_status(s, &short) == "completed" && agent(s, "sous")["blocked"].is_null());
    assert_eq!(ticket_status(&s, &long), "interrupted");
    thread::sleep(MANY_TICKS);
    assert_eq!(turns_with(&mock, &lead["session"], "TOO_LONG"), offered);
    let s = k.call(&["status", "--full"]);
    assert!(s["reports"].as_array().unwrap().is_empty(), "{s}");
}

#[test]
fn the_handoff_leaves_out_what_was_withdrawn() {
    let k = Kitchen::new();
    let _mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    k.call(&["hire", "eng"]);
    fs::write(k.home.path().join("hold-sous-turn"), "").unwrap();
    k.call(&["ticket", "sous", "HOLD_SOUS_TURN"]);
    k.call(&["ticket", "eng", "sleep=60 STILL_RUNNING"]);
    k.wait(|s| agent(s, "sous")["busy"] == true && agent(s, "eng")["busy"] == true);
    for (to, text) in [("sous", "TAKEN_BACK_1"), ("eng", "TAKEN_BACK_2")] {
        let id = k.call(&["ticket", to, text])["ticket"].clone();
        k.call(&["withdraw", id.as_str().unwrap()]);
    }
    k.call(&["ticket", "eng", "STILL_WAITING"]);
    k.call(&["lead-model", "--backend", "codex"]);
    k.wait(|s| leads_on(s, "codex"));
    let written = fs::read_to_string(k.instance().join("notes/sous-handoff.md")).unwrap();
    assert!(!written.contains("TAKEN_BACK"), "{written}");
    for kept in ["STILL_RUNNING", "STILL_WAITING"] {
        assert!(written.contains(kept), "{written}");
    }
}

#[test]
fn a_failed_move_to_codex_goes_back_to_the_copy_only_once_that_had_a_turn() {
    for had_a_turn in [false, true] {
        let k = Kitchen::new();
        let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
        let original = move_into_a_copy(&k, |_| ());
        if had_a_turn {
            k.call(&["ticket", "sous", "SAID_IN_THE_COPY"]);
            k.wait(|s| ticket_done(s, "SAID_IN_THE_COPY") && agent(s, "sous")["copy"].is_null());
        }
        let before = agent(&k.call(&["status", "--full"]), "sous").clone();
        assert_eq!(before["copy"].is_null(), had_a_turn, "{before}");
        assert_eq!(before["session"] != original["session"], had_a_turn);
        fs::remove_file(k.home.path().join("copy-session")).unwrap();
        mock.reject(&["turn/start"]);
        k.call(&["lead-model", "--backend", "codex"]);
        let back = k.wait(|s| {
            leads_on(s, "claude")
                && received_by_sous(&k, s).contains("could not start the sous on Codex")
        });
        let sous = agent(&back, "sous");
        assert_eq!(sous["session"], before["session"], "{had_a_turn}");
        assert!(sous["copy"].is_null(), "{sous}");
    }
}

#[test]
fn several_messages_codex_refuses_hold_nothing_else_up() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    open_on_codex(&k);
    mock.reject_text("TOO_LONG");
    let long = [1, 2, 3].map(|n| {
        let text = format!("TOO_LONG {n}");
        k.call(&["ticket", "sous", &text])["ticket"].clone()
    });
    let short = k.call(&["ticket", "sous", "SHORT"])["ticket"].clone();
    k.wait_up_to(20, |s| {
        ticket_status(s, &short) == "completed"
            && long.iter().all(|t| ticket_status(s, t) == "interrupted")
            && agent(s, "sous")["blocked"].is_null()
    });
}

#[test]
fn a_kitchen_reopens_while_codex_refuses_its_sous() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    open_on_codex(&k);
    k.call(&["hire", "eng"]);
    mock.reject(&["turn/start"]);
    k.call(&["ticket", "eng", "WORK"]);
    let s = k.wait(|s| agent(s, "sous")["blocked"]["id"] == "codex-refuses");
    suspend(&k);
    k.call(&["open", "--resume", "--detach"]);
    k.wait(|s| agent(s, "sous")["blocked"]["id"] == "codex-refuses");
    let brief = k.call(&["status", "--metadata"]);
    let rows = brief["agents"].as_array().unwrap();
    let row = rows.iter().find(|a| a["name"] == "sous").unwrap();
    assert_eq!(row["state"], "blocked");
    // With nothing left to hand over, nothing is refused.
    let report = s["reports"][0]["id"].as_str().unwrap();
    k.call(&["reports", "--ack", report]);
    k.wait(|s| agent(s, "sous")["blocked"].is_null());
}

#[test]
fn a_turn_codex_never_answers_does_not_hold_the_sous_up_for_good() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let mut open = k.command();
    open.env("KITCHEN_TEST_CODEX_UNANSWERED_MS", "3000").args([
        "open",
        "--backend",
        "codex",
        "--detach",
    ]);
    assert!(open.output().unwrap().status.success());
    let lead = agent(&k.wait(|s| leads_on(s, "codex")), "sous").clone();
    k.call(&["hire", "coder", "--backend", "codex"]);
    k.wait(|s| agent(s, "coder")["ready"] == true);
    mock.ignore("NEVER_ANSWERED");
    // A cook's holds up nothing of the sous's.
    k.call(&["ticket", "coder", "NEVER_ANSWERED"]);
    let first = k.call(&["ticket", "sous", "FIRST"])["ticket"].clone();
    k.wait_up_to(20, |s| ticket_status(s, &first) == "completed");
    thread::sleep(Duration::from_secs(4));
    let requests = mock.requests().into_iter();
    let connections = requests.filter(|r| r["method"] == "initialize").count();
    assert_eq!(connections, 1);
    // The sous's own does, until kitchen connects anew.
    k.call(&["ticket", "sous", "NEVER_ANSWERED"]);
    let waits = k.call(&["ticket", "sous", "WAITS"])["ticket"].clone();
    let s = k.wait_up_to(20, |s| agent(s, "sous")["blocked"]["id"] == "codex-refuses");
    assert_eq!(ticket_status(&s, &waits), "queued");
    k.wait_up_to(20, |s| {
        ticket_status(s, &waits) == "completed" && agent(s, "sous")["blocked"].is_null()
    });
    assert_eq!(turns_with(&mock, &lead["session"], "NEVER_ANSWERED"), 1);
}

#[test]
fn a_model_tier_codex_stops_listing_loses_nothing() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.call(&["open", "--backend", "codex", "--model", "sol", "--detach"]);
    let lead = agent(&k.wait(|s| leads_on(s, "codex")), "sous").clone();
    mock.no_models(true);
    // The connection drops, so the tier is looked up again.
    mock.drop_answer("GOES_OUT");
    k.call(&["ticket", "sous", "GOES_OUT"]);
    k.wait(|_| turns_with(&mock, &lead["session"], "GOES_OUT") == 1);
    let waits = k.call(&["ticket", "sous", "WAITS"])["ticket"].clone();
    let s = k.wait(|s| {
        agent(s, "sous")["blocked"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("lists no sol model"))
    });
    assert_eq!(ticket_status(&s, &waits), "queued");
    mock.no_models(false);
    k.wait(|s| ticket_status(s, &waits) == "completed" && agent(s, "sous")["blocked"].is_null());
}

#[test]
fn a_slow_codex_is_left_to_catch_up() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    mock.stall("You have just taken over", Duration::from_secs(16));
    k.call(&["lead-model", "--backend", "codex"]);
    let s = k.wait(|s| s["lead_switch"].is_null() && agent(s, "sous")["backend"] == "codex");
    let thread = agent(&s, "sous")["session"].clone();
    let s = k.wait_up_to(20, |s| agent(s, "sous")["blocked"]["id"] == "codex-refuses");
    // Nothing more is asked of it meanwhile, so kitchen still answers.
    let asked = Instant::now();
    k.call(&["status"]);
    assert!(asked.elapsed() < Duration::from_secs(3), "{s}");
    k.wait_up_to(20, |s| {
        agent(s, "sous")["blocked"].is_null() && s["reports"][0]["sent_to"] == thread
    });
    // Once as itself, and once quoted in the report that it may not have arrived.
    assert_eq!(turns_with(&mock, &thread, "You have just taken over"), 2);
}

#[test]
fn a_supervisor_killed_while_it_hands_over_a_message_sends_no_report_twice() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let lead = open_on_codex(&k);
    k.call(&["hire", "eng"]);
    mock.stall("CUT_OFF", Duration::from_secs(3));
    k.call(&["ticket", "eng", "CUT_OFF"]);
    let started = Instant::now();
    while turns_with(&mock, &lead["session"], "CUT_OFF") == 0 {
        assert!(started.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(5));
    }
    kill_hard(saved_state(&k)["supervisor"]["pid"].as_i64().unwrap());
    k.call(&["open", "--resume", "--detach"]);
    k.wait_up_to(20, |_| {
        turns_with(
            &mock,
            &lead["session"],
            "Kitchen can't tell whether you got report",
        ) == 1
    });
    thread::sleep(MANY_TICKS);
    assert_eq!(turns_with(&mock, &lead["session"], "CUT_OFF"), 1);
}

#[test]
fn a_second_move_keeps_what_the_first_handed_over() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let lead = open_on_work_account(&k);
    let said = json!({"type":"user","timestamp":"2026-01-01T00:00:00Z","message":{"content":"SHIP_THE_BLUE_BUTTON"}});
    fs::write(lead["transcript"].as_str().unwrap(), format!("{said}\n")).unwrap();
    // It checks in, and then Codex takes no turn from it.
    mock.reject_text("You have just taken over");
    k.call(&["lead-model", "--backend", "codex"]);
    k.wait(|s| leads_on(s, "codex") && !agent(s, "sous")["blocked"].is_null());
    k.call(&["lead-model", "--backend", "claude"]);
    let s = k.wait(|s| {
        leads_on(s, "claude") && received_by_sous(&k, s).contains("You have just taken over")
    });
    let received = received_by_sous(&k, &s);
    assert!(
        !received.contains("Until now the sous ran on Claude"),
        "{received}"
    );
    let notes = k.instance().join("notes");
    let handoff = fs::read_to_string(notes.join("sous-handoff.md")).unwrap();
    let earlier = fs::read_dir(&notes).unwrap().map(|e| e.unwrap().path());
    let earlier = earlier
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("sous-handoff-")
        })
        .collect::<Vec<_>>();
    assert_eq!(earlier.len(), 1);
    assert!(handoff.contains(earlier[0].to_str().unwrap()), "{handoff}");
    let first = fs::read_to_string(&earlier[0]).unwrap();
    assert!(first.contains("SHIP_THE_BLUE_BUTTON"), "{first}");
}

#[test]
fn the_handoff_reaches_the_new_sous_when_its_connection_drops() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    mock.drop_answer("You have just taken over");
    k.call(&["lead-model", "--backend", "codex"]);
    let s = k.wait(|s| leads_on(s, "codex"));
    k.wait(|_| {
        let turns = codex_turns(&mock, &agent(&s, "sous")["session"]);
        let told = turns
            .iter()
            .filter(|t| turn_text(t).contains("You have just taken over"));
        told.count() == 2
    });
}

#[test]
fn a_kitchen_opened_on_codex_keeps_your_own_login() {
    let k = Kitchen::new();
    let _mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    open_on_codex(&k);
    let saved = saved_state(&k)["own_login"].clone();
    let s = k.call(&["status", "--full"]);
    kill_hard(s["supervisor_pid"].as_i64().unwrap());
    let (claude, codex) = (k.home.path().join("c2"), k.home.path().join("x2"));
    fs::create_dir_all(&claude).unwrap();
    fs::create_dir_all(&codex).unwrap();
    let mut open = k.command();
    open.env("CLAUDE_CONFIG_DIR", &claude)
        .env("CODEX_HOME", &codex)
        .args(["open", "--resume", "--detach"]);
    assert!(open.output().unwrap().status.success());
    k.wait(|s| leads_on(s, "codex"));
    k.call(&["hire", "coder", "--backend", "codex"]);
    k.call(&["lead-model", "--backend", "claude"]);
    k.wait(|s| leads_on(s, "claude"));
    let state = saved_state(&k);
    for (agent, elsewhere) in [("sous", &claude), ("coder", &codex)] {
        let folder = state["agents"][agent]["binding"]["folder"]["path"].as_str();
        assert_ne!(folder.unwrap(), elsewhere.to_str().unwrap(), "{agent}");
    }
    assert!(saved["claude"]["path"].is_string(), "{saved}");
}

#[test]
fn resume_only_leaves_a_codex_sous_as_it_was_saved() {
    let k = Kitchen::new();
    let _mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let lead = open_on_codex(&k);
    suspend(&k);
    let state = saved_state(&k);
    assert!(refusal_of(&k, &["resume-only"]).contains("kitchen open --resume"));
    let undo = refusal_of(&k, &["recover-change"]);
    assert!(
        undo.contains("has no change to undo; kitchen open --resume"),
        "{undo}"
    );
    assert_eq!(saved_state(&k), state);
    k.call(&["open", "--resume", "--detach"]);
    let back = k.wait(|s| leads_on(s, "codex"));
    assert_eq!(agent(&back, "sous")["session"], lead["session"]);
}

/// A Codex model change is one save with no restart, so there is never one to undo.
#[test]
fn a_codex_sous_takes_a_recoverable_model_change_and_has_none_to_undo() {
    let k = Kitchen::new();
    let _mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let lead = open_on_codex(&k);
    assert_eq!(k.call(&["recover-change", "--check"])["code"], "supported");
    k.call(&["lead-model", "--recoverable", "sol"]);
    let answer = resume_answer(start_recovery(&k, "recover-change", &[]));
    assert_eq!(answer["code"], "already_running", "{answer}");
    let after = k.wait(|s| leads_on(s, "codex"));
    let sous = agent(&after, "sous");
    assert_eq!(
        (&sous["model"], &sous["session"]),
        (&json!("sol"), &lead["session"])
    );
}

/// A move that fails goes back by itself, so undoing a change has to wait for it.
#[test]
fn recover_change_leaves_a_sous_on_its_way_to_codex_alone() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    mock.hold_check_ins(true);
    k.call(&["lead-model", "--backend", "codex"]);
    k.wait(|s| s["lead_switch"]["phase"] == "starting");
    let answer = resume_answer(start_recovery(&k, "recover-change", &[]));
    assert_eq!(answer["code"], "busy", "{answer}");
    mock.hold_check_ins(false);
    k.wait(|s| leads_on(s, "codex"));
}

#[test]
fn a_supervisor_killed_while_the_sous_moves_leaves_one_sous_and_the_queue() {
    for phase in ["stopping", "starting"] {
        let k = Kitchen::new();
        let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
        let mut open = k.command();
        open.env("KITCHEN_TEST_SLOW_STOP", "1")
            .args(["open", "--detach"]);
        assert!(open.output().unwrap().status.success());
        let first = k.call(&["status", "--full"]);
        let lead = agent(&first, "sous").clone();
        fs::write(lead["transcript"].as_str().unwrap(), "{}\n").unwrap();
        let pid = |s: &Value| {
            let execution = agent(s, "sous")["execution"].as_str().unwrap();
            fs::read_to_string(k.instance().join(format!("agents/{execution}/sous-pid")))
                .ok()
                .and_then(|p| p.parse::<i32>().ok())
        };
        let before = k.call(&["status", "--full"]);
        let old = pid(&before).unwrap();
        fs::write(k.instance().join("slow-exit"), "3").unwrap();
        // The new sous doesn't check in before the kill, however slowly the test looks.
        mock.hold_check_ins(true);
        k.call(&["lead-model", "--backend", "codex"]);
        let seen = k.wait(|s| s["lead_switch"]["phase"] == phase);
        let queued = k.call(&["ticket", "sous", "QUEUED_MIDWAY"])["ticket"].clone();
        let supervisor = seen["supervisor_pid"].as_i64().unwrap() as i32;
        unsafe { libc::kill(supervisor, libc::SIGKILL) };
        let started = Instant::now();
        while unsafe { libc::kill(supervisor, 0) } == 0 {
            assert!(started.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(saved_state(&k)["lead_switch"]["phase"], phase);
        mock.hold_check_ins(false);
        // It starts a supervisor, which goes on with the move; one that is under way refuses it.
        let _ = k
            .command()
            .args(["open", "--resume", "--detach"])
            .output()
            .unwrap();
        // A check-in that nobody was there to hear is given up on after 30 seconds, and then the
        // old sous leads again.
        let started = Instant::now();
        let after = loop {
            let s = k.call(&["status", "--full"]);
            let leads = leads_on(&s, "codex") || leads_on(&s, "claude");
            // One that was just being handed over may have run, so it is reported, not sent again.
            let mut reports = s["reports"].as_array().unwrap().iter();
            let told = reports.any(|r| r["ticket"] == queued && r["outcome"] == "interrupted");
            if leads && (told || ticket_status(&s, &queued) == "completed") {
                break s;
            }
            assert!(started.elapsed() < Duration::from_secs(50), "{phase}: {s}");
            thread::sleep(Duration::from_millis(100));
        };
        assert_ne!(
            unsafe { libc::kill(old, 0) },
            0,
            "{phase}: the old sous still runs"
        );
        let sous = agent(&after, "sous");
        if sous["backend"] == "claude" {
            assert_eq!(sous["session"], lead["session"], "{phase}");
        }
    }
}

/// Moves the sous of a kitchen to a login where Claude goes on in a copy of its conversation, and
/// waits until it has checked in. Returns the kitchen and the sous from before the move.
fn moved_into_a_copy(before_moving: impl Fn(&Kitchen)) -> (Kitchen, Value) {
    let k = Kitchen::new();
    let lead = move_into_a_copy(&k, before_moving);
    (k, lead)
}
fn move_into_a_copy(k: &Kitchen, before_moving: impl Fn(&Kitchen)) -> Value {
    write_global(
        k,
        json!({"accounts": {"work": {"launcher": ["/usr/bin/env"]}}}).to_string(),
    );
    k.open();
    let lead = agent(&k.call(&["status", "--full"]), "sous").clone();
    fs::write(
        lead["transcript"].as_str().unwrap(),
        "Said before the move\n",
    )
    .unwrap();
    before_moving(k);
    fs::write(k.home.path().join("copy-session"), "").unwrap();
    k.call(&["move", "--cutover", "--account", "work", "--", "sous"]);
    k.wait(|s| agent(s, "sous")["ready"] == true && agent(s, "sous")["account"] == "work");
    lead
}

#[test]
fn a_sous_moved_into_a_copy_of_its_conversation_goes_on_there_with_its_queue() {
    let (k, lead) = moved_into_a_copy(|k| {
        fs::write(k.home.path().join("hold-sous-turn"), "").unwrap();
        k.call(&["ticket", "sous", "HOLD_SOUS_TURN"]);
        k.wait(|s| agent(s, "sous")["busy"] == true);
        k.call(&["ticket", "sous", "SENT_DURING_THE_MOVE"]);
    });
    let done = k.wait(|s| {
        let mut tickets = s["tickets"].as_array().unwrap().iter();
        agent(s, "sous")["session"] != lead["session"]
            && agent(s, "sous")["busy"] == false
            && tickets.all(|t| t["status"] == "completed")
    });
    let sous = agent(&done, "sous").clone();
    assert!(
        sous["cutover"].is_null() && sous["copy"].is_null(),
        "{sous}"
    );
    let received = k.instance().join(format!(
        "agents/{}/received.jsonl",
        sous["execution"].as_str().unwrap()
    ));
    let received = fs::read_to_string(received).unwrap();
    for text in ["Your account changed", "SENT_DURING_THE_MOVE"] {
        assert_eq!(received.matches(text).count(), 1, "{received}");
    }

    // The copy is the conversation it comes back to from now on.
    fs::remove_file(k.home.path().join("copy-session")).unwrap();
    k.call(&["suspend"]);
    k.call(&["open", "--resume", "--detach"]);
    let back = k.wait(|s| {
        agent(s, "sous")["ready"] == true && agent(s, "sous")["execution"] != sous["execution"]
    });
    assert_eq!(agent(&back, "sous")["session"], sous["session"]);
}

#[test]
fn a_sous_stopped_before_its_copy_has_a_turn_comes_back_to_the_original_conversation() {
    let (k, lead) = moved_into_a_copy(|_| ());
    // The original isn't the new login's, so Claude makes a copy each time it is resumed there.
    k.call(&["suspend"]);
    k.call(&["open", "--resume", "--detach"]);
    let again = k.wait(|s| agent(s, "sous")["ready"] == true);
    assert_eq!(agent(&again, "sous")["session"], lead["session"]);
    k.call(&["suspend"]);
    let answer = resume_only(&k, &[]);
    assert_eq!(answer["code"], "resumed", "{answer}");
    let again = k.call(&["status", "--full"]);
    assert_eq!(agent(&again, "sous")["session"], lead["session"]);
    fs::remove_file(k.home.path().join("copy-session")).unwrap();
    k.call(&["suspend"]);
    let opened = k.call(&["open", "--resume", "--detach"]);
    assert!(
        opened.get("warnings").is_none_or(|w| w == &json!([])),
        "{opened}"
    );
    let back = k.wait(|s| agent(s, "sous")["ready"] == true);
    let sous = agent(&back, "sous");
    assert_eq!(
        (&sous["session"], &sous["account"]),
        (&lead["session"], &json!("work"))
    );
}

#[test]
fn a_copy_whose_file_came_after_the_supervisor_went_is_the_one_resume_only_brings_back() {
    let (k, _) = moved_into_a_copy(|_| ());
    let copy = agent(&k.call(&["status", "--full"]), "sous")["copy"].clone();
    k.call(&["suspend"]);
    fs::write(copy["transcript"].as_str().unwrap(), "Said in the copy\n").unwrap();
    fs::remove_file(k.home.path().join("copy-session")).unwrap();
    let answer = resume_only(&k, &[]);
    assert_eq!(answer["code"], "resumed", "{answer}");
    let back = k.call(&["status", "--full"]);
    assert_eq!(agent(&back, "sous")["session"], copy["session"]);
}

#[test]
fn a_report_waiting_when_the_sous_goes_on_in_a_copy_is_told_to_it_once() {
    let (k, lead) = moved_into_a_copy(|k| {
        k.call(&["hire", "eng"]);
        k.wait(|s| agent(s, "eng")["ready"] == true);
        fs::write(k.home.path().join("hold-sous-turn"), "").unwrap();
        k.call(&["ticket", "sous", "HOLD_SOUS_TURN"]);
        k.wait(|s| agent(s, "sous")["busy"] == true);
        k.call(&["ticket", "eng", "REPORTED_DURING_THE_MOVE"]);
        k.wait(|s| s["reports"].as_array().is_some_and(|r| !r.is_empty()));
    });
    let switched = k.wait(|s| {
        agent(s, "sous")["session"] != lead["session"] && agent(s, "sous")["busy"] == false
    });
    // Another turn after the switch, by when a second telling would have come.
    k.call(&["ticket", "sous", "AFTER_THE_SWITCH"]);
    let received = k.instance().join(format!(
        "agents/{}/received.jsonl",
        agent(&switched, "sous")["execution"].as_str().unwrap()
    ));
    k.wait(|_| fs::read_to_string(&received).is_ok_and(|r| r.contains("AFTER_THE_SWITCH")));
    std::thread::sleep(Duration::from_secs(1));
    let received = fs::read_to_string(&received).unwrap();
    assert_eq!(
        received.matches("Completed by eng").count(),
        1,
        "{received}"
    );
}

#[test]
fn recover_change_mutation_commands_use_recovery_capable_operations() {
    let k = Kitchen::new();
    let lead = open_on_work_account(&k);
    assert_eq!(k.call(&["recover-change", "--check"])["code"], "supported");
    k.call(&["lead-model", "--recoverable", "opus"]);
    k.wait(|s| agent(s, "sous")["model"] == "opus" && agent(s, "sous")["cutover"].is_null());
    k.call(&["move", "--cutover", "--recoverable", "--", "sous"]);
    let back =
        k.wait(|s| agent(s, "sous")["account"].is_null() && agent(s, "sous")["cutover"].is_null());
    assert_eq!(agent(&back, "sous")["session"], lead["session"]);
    assert_eq!(agent(&back, "sous")["model"], "opus");
}

#[test]
fn recover_change_probe_never_starts_or_changes_a_supervisor() {
    let k = Kitchen::new();
    k.open();
    let saved = fs::read(k.instance().join("state.json")).unwrap();
    let answer = k.call(&["recover-change", "--check"]);
    assert_eq!(answer["code"], "supported", "{answer}");
    assert_eq!(fs::read(k.instance().join("state.json")).unwrap(), saved);
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    let saved = fs::read(k.instance().join("state.json")).unwrap();
    let out = k
        .command()
        .args(["recover-change", "--check"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "a stopped supervisor cannot confirm capability"
    );
    assert_eq!(fs::read(k.instance().join("state.json")).unwrap(), saved);
    assert!(
        !k.instance().join("control.sock").exists()
            || !k.command().arg("status").output().unwrap().status.success()
    );
}

#[test]
fn recover_change_keeps_ambiguous_legacy_account_changes_untouched() {
    let mut c = Crashed::new();
    let path = c.k.instance().join("state.json");
    let mut saved: Value = serde_json::from_slice(&c.state).unwrap();
    saved["agents"]["sous"]["cutover"] = json!({
        "account": "unavailable", "phase": "failed", "interrupted": false
    });
    c.state = serde_json::to_vec(&saved).unwrap();
    fs::write(&path, &c.state).unwrap();
    let answer = resume_answer(start_recovery(&c.k, "recover-change", &[]));
    assert_eq!(answer["code"], "binding_unknown", "{answer}");
    c.assert_still_saved("a legacy change without its original path");
}

#[test]
fn recover_change_keeps_a_ready_original_lead_before_its_change_stopped_it() {
    let k = Kitchen::new();
    k.open();
    let before = k.call(&["status", "--full"]);
    kill_hard(before["supervisor_pid"].as_i64().unwrap());
    let path = k.instance().join("state.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["agents"]["sous"]["cutover"] = json!({
        "account": "unavailable", "phase": "requested", "interrupted": false
    });
    fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
    let answer = resume_answer(start_recovery(&k, "recover-change", &[]));
    assert_eq!(answer["code"], "already_running", "{answer}");
    let back = k.call(&["status", "--full"]);
    assert_eq!(
        agent(&back, "sous")["execution"],
        agent(&before, "sous")["execution"]
    );
    assert_eq!(
        agent(&back, "sous")["session"],
        agent(&before, "sous")["session"]
    );
    assert!(agent(&back, "sous")["cutover"].is_null());
    assert_eq!(back["delivery"]["awaiting_release"], answer["attempt"]);
}

#[test]
fn recover_change_refuses_a_surviving_previous_lead_without_changing_state() {
    let k = Kitchen::new();
    k.open();
    let before = k.call(&["status", "--full"]);
    let pid = hosted(agent(&before, "sous"));
    kill_hard(before["supervisor_pid"].as_i64().unwrap());
    let path = k.instance().join("state.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["agents"]["sous"]["cutover"] = json!({
        "account": "work", "phase": "failed", "interrupted": false
    });
    let saved = serde_json::to_vec(&state).unwrap();
    fs::write(&path, &saved).unwrap();
    let answer = resume_answer(start_recovery(&k, "recover-change", &[]));
    assert_eq!(answer["code"], "still_exiting", "{answer}");
    assert_eq!(
        unsafe { libc::kill(pid as i32, 0) },
        0,
        "the old lead stayed alive"
    );
    assert_eq!(fs::read(&path).unwrap(), saved);
}

#[test]
fn recover_change_survives_a_cutoff_without_replacing_its_conversation() {
    for phase in ["stopping", "failed"] {
        for point in ["written", "recorded", "saving", "saved"] {
            let mut c = Crashed::new();
            let path = c.k.instance().join("state.json");
            let mut saved: Value = serde_json::from_slice(&c.state).unwrap();
            saved["agents"]["sous"]["cutover"] = json!({
                "account": "unavailable", "model": "opus", "changes_model": true,
                "phase": phase, "interrupted": false,
                "original_transcript": saved["agents"]["sous"]["transcript"]
            });
            c.state = serde_json::to_vec(&saved).unwrap();
            fs::write(&path, &c.state).unwrap();
            c.cut_off_in("recover-change", &format!("sous {point}"));
            let answer = resume_answer(start_recovery(&c.k, "recover-change", &[]));
            assert!(
                ["resumed", "already_running"].contains(&answer["code"].as_str().unwrap()),
                "{phase} {point}: {answer}"
            );
            let back = c.assert_back(point);
            let sous = agent(&back, "sous");
            assert!(sous["cutover"].is_null(), "{phase} {point}: {sous}");
            assert_eq!(sous["model"], saved["agents"]["sous"]["model"]);
            assert_eq!(sous["account"], saved["agents"]["sous"]["account"]);
            assert_eq!(times_given(&c.k, "still queued"), 0);
            assert!(!c.k.home.path().join("two-sous").exists());
        }
    }
}

#[test]
fn recover_change_restores_the_original_account_and_holds_work_until_release() {
    recover_from_wrong_session_cutover(&["recover-change"]);
}

#[test]
fn recover_change_restores_the_original_model_and_holds_work_until_release() {
    let k = Kitchen::new();
    let lead = open_on_work_account(&k);
    fs::write(k.home.path().join("hold-sous-turn"), "").unwrap();
    k.call(&["ticket", "sous", "HOLD_SOUS_TURN"]);
    k.wait(|s| agent(s, "sous")["busy"] == true);
    let queued = k.call(&["ticket", "sous", "WORK_AFTER_RECOVERY"])["ticket"].clone();
    fs::write(k.home.path().join("sentinel"), "wrong-session").unwrap();
    k.call(&["lead-model", "opus"]);
    let failed = k.wait(|s| {
        agent(s, "sous")["cutover"]["phase"] == "failed"
            && s["agents"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["agent"]["name"] == "sous" && a["alive"] == false)
    });
    assert_eq!(agent(&failed, "sous")["session"], lead["session"]);
    assert_eq!(agent(&failed, "sous")["account"], lead["account"]);
    assert_eq!(agent(&failed, "sous")["model"], lead["model"]);
    fs::write(k.home.path().join("sentinel"), "right").unwrap();

    // A failed rollback leaves both the failed change and its work on disk.
    let state = fs::read(k.instance().join("state.json")).unwrap();
    fs::write(k.home.path().join("exit-start"), "").unwrap();
    let refused = resume_answer(start_recovery(&k, "recover-change", &[]));
    assert_eq!(refused["code"], "start_timed_out", "{refused}");
    assert_eq!(fs::read(k.instance().join("state.json")).unwrap(), state);
    fs::remove_file(k.home.path().join("exit-start")).unwrap();
    fs::write(k.home.path().join("copy-session"), "").unwrap();
    let refused = resume_answer(start_recovery(&k, "recover-change", &[]));
    assert_eq!(refused["code"], "conversation_missing", "{refused}");
    assert_eq!(fs::read(k.instance().join("state.json")).unwrap(), state);
    fs::remove_file(k.home.path().join("copy-session")).unwrap();

    let answer = resume_answer(start_recovery(&k, "recover-change", &[]));
    assert_eq!(answer["code"], "resumed", "{answer}");
    let recovered = k.call(&["status", "--full"]);
    let sous = agent(&recovered, "sous");
    assert_eq!(
        (&sous["session"], &sous["account"], &sous["model"]),
        (&lead["session"], &lead["account"], &lead["model"])
    );
    assert!(sous["cutover"].is_null(), "{sous}");
    assert_eq!(lead_model_flag(&k, &recovered).as_deref(), Some("default"));
    assert_eq!(times_given(&k, "WORK_AFTER_RECOVERY"), 0);
    assert_eq!(
        ticket(&recovered, queued.as_str().unwrap())["status"],
        "queued"
    );
    assert_eq!(recovered["delivery"]["awaiting_release"], answer["attempt"]);
    k.call(&["start-delivery", answer["attempt"].as_str().unwrap()]);
    k.wait(|s| {
        s["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["full_id"] == queued && t["status"] == "completed")
    });
    assert_eq!(times_given(&k, "WORK_AFTER_RECOVERY"), 1);
}

#[test]
fn a_wrong_session_cutover_stops_the_replacement_and_can_recover_on_the_original_account() {
    recover_from_wrong_session_cutover(&["move", "--cutover", "--", "sous"]);
}

#[test]
fn open_resume_restores_the_original_account_after_a_wrong_session_cutover() {
    recover_from_wrong_session_cutover(&["open", "--resume", "--detach"]);
}

fn recover_from_wrong_session_cutover(retry: &[&str]) {
    let k = Kitchen::new();
    write_global(
        &k,
        json!({"accounts": {
            "work": {"launcher": ["/usr/bin/env", "PROFILE_SENTINEL=wrong-session"]}
        }})
        .to_string(),
    );
    k.open();
    let before = k.call(&["status", "--full"]);
    let lead = agent(&before, "sous");
    let session = lead["session"].as_str().unwrap();
    let original = "Saved conversation before the account change\n";
    fs::write(lead["transcript"].as_str().unwrap(), original).unwrap();
    fs::write(k.home.path().join("hold-sous-turn"), "").unwrap();
    let active = k.call(&["ticket", "sous", "HOLD_SOUS_TURN"])["ticket"].clone();
    k.wait(|s| {
        agent(s, "sous")["busy"] == true
            && s["tickets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["full_id"] == active && t["status"] == "completed")
    });
    let queued = k.call(&["ticket", "sous", "WORK_AFTER_RECOVERY"])["ticket"].clone();

    k.call(&["move", "--cutover", "--account", "work", "--", "sous"]);
    let failed = k.wait(|s| agent(s, "sous")["cutover"]["phase"] == "failed");
    let replacement = agent(&failed, "sous");
    assert_eq!(replacement["session"], session);
    assert!(replacement["account"].is_null());
    assert_ne!(replacement["execution"], lead["execution"]);
    assert_eq!(
        fs::read_to_string(replacement["transcript"].as_str().unwrap()).unwrap(),
        original
    );
    assert!(
        failed["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| { t["full_id"] == queued && t["status"] == "queued" })
    );
    k.wait(|s| {
        s["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["agent"]["name"] == "sous" && a["alive"] == false)
    });

    if retry == ["recover-change"] {
        let rejected = Path::new(replacement["transcript"].as_str().unwrap());
        assert_eq!(
            replacement["cutover"]["original_transcript"],
            lead["transcript"]
        );
        assert_ne!(
            replacement["transcript"], lead["transcript"],
            "the failed move actually copied it"
        );
        fs::remove_file(rejected).unwrap();
        fs::create_dir(rejected).unwrap();
        let answer = resume_answer(start_recovery(&k, "recover-change", &[]));
        assert_eq!(answer["code"], "resumed", "{answer}");
        let held = k.call(&["status", "--full"]);
        assert_eq!(agent(&held, "sous")["session"], session);
        assert_eq!(
            fs::read_to_string(lead["transcript"].as_str().unwrap()).unwrap(),
            original
        );
        assert!(rejected.is_dir(), "the rejected copy must stay untouched");
        assert!(agent(&held, "sous")["account"].is_null());
        assert!(agent(&held, "sous")["cutover"].is_null());
        assert_eq!(times_given(&k, "WORK_AFTER_RECOVERY"), 0);
        assert_eq!(held["delivery"]["awaiting_release"], answer["attempt"]);
        k.call(&["start-delivery", answer["attempt"].as_str().unwrap()]);
    } else {
        k.call(retry);
    }
    let resumed = k.wait(|s| {
        agent(s, "sous")["ready"] == true
            && s["tickets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["full_id"] == queued && t["status"] == "completed")
    });
    let recovered = agent(&resumed, "sous");
    assert_eq!(recovered["session"], session);
    assert!(recovered["account"].is_null());
    assert!(recovered["cutover"].is_null());
    assert_ne!(recovered["execution"], replacement["execution"]);
}

#[test]
fn a_move_applied_by_another_restart_does_not_relaunch_the_cook_again() {
    let k = Kitchen::new();
    write_global(
        &k,
        json!({"accounts": {"work": {"launcher": ["/usr/bin/env", "PROFILE_SENTINEL=work"]}}})
            .to_string(),
    );
    k.open();
    k.call(&["hire", "eng"]);
    let ready = k.wait(|s| agent(s, "eng")["ready"] == true);
    let first = agent(&ready, "eng")["execution"].clone();
    k.call(&["ticket", "eng", "sleep=3 a long turn"]);
    k.wait(|s| agent(s, "eng")["busy"] == true);
    k.call(&["move", "eng", "--account", "work"]);

    // The kitchen stops before the turn ends; reopening it resumes the cook on the new account.
    k.call(&["suspend"]);
    k.call(&["open", "--resume", "--detach"]);
    let resumed =
        k.wait(|s| agent(s, "eng")["ready"] == true && agent(s, "eng")["execution"] != first);
    let execution = agent(&resumed, "eng")["execution"].clone();
    let env = k.instance().join(format!(
        "agents/{}/launch-env.json",
        execution.as_str().unwrap()
    ));
    let env: Value = serde_json::from_slice(&fs::read(env).unwrap()).unwrap();
    assert_eq!(env["PROFILE_SENTINEL"], "work");
    // The move is done: the relaunch loop leaves the resumed session alone.
    for _ in 0..30 {
        let s = k.call(&["status", "--full"]);
        assert_eq!(agent(&s, "eng")["execution"], execution);
        assert!(agent(&s, "eng").get("moving").is_none());
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_moved_cook_whose_transcript_is_gone_is_kept_and_reported() {
    let k = Kitchen::new();
    write_global(
        &k,
        json!({"accounts": {"work": {"launcher": ["/usr/bin/env"]}}}).to_string(),
    );
    k.open();
    k.call(&["hire", "eng"]);
    let ready = k.wait(|s| agent(s, "eng")["ready"] == true);
    let first = agent(&ready, "eng")["execution"].clone();
    let transcript = PathBuf::from(agent(&ready, "eng")["transcript"].as_str().unwrap());
    k.call(&["ticket", "eng", "sleep=3 a long turn"]);
    k.wait(|s| agent(s, "eng")["busy"] == true);
    k.call(&["move", "eng", "--account", "work"]);
    k.call(&["suspend"]);
    // Claude Code clears old transcripts away while the kitchen is stopped.
    fs::remove_file(&transcript).unwrap();
    let opened = k.call(&["open", "--resume", "--detach"]);
    let warning = opened["warnings"][0].as_str().unwrap();
    assert!(warning.contains("transcript file is missing"), "{warning}");
    let kept = k.call(&["status", "--full"]);
    assert_eq!(agent(&kept, "eng")["execution"], first);
    // Only a new hire starts it on another conversation.
    k.call(&["hire", "eng"]);
    k.wait(|s| agent(s, "eng")["ready"] == true && agent(s, "eng")["execution"] != first);
}

#[test]
fn a_move_to_an_unknown_or_the_same_account_is_refused() {
    let k = Kitchen::new();
    write_global(
        &k,
        json!({"accounts": {"work": {"launcher": ["/usr/bin/env"]}}}).to_string(),
    );
    k.open();
    k.call(&["hire", "eng", "--account", "work"]);
    k.wait(|s| agent(s, "eng")["ready"] == true);
    let refused = |args: &[&str]| {
        let out = k.command().args(args).output().unwrap();
        assert!(!out.status.success());
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let error = refused(&["move", "eng", "--account", "home"]);
    assert!(error.contains("no account home in kitchen.json"), "{error}");
    let error = refused(&["move", "eng", "--account", "work"]);
    assert!(
        error.contains("eng already runs on that account"),
        "{error}"
    );
    let error = refused(&["move", "nobody", "--account", "work"]);
    assert!(error.contains("nobody"), "{error}");
}

#[test]
fn a_hire_under_an_unknown_account_or_an_unsupported_backend_is_refused() {
    let k = Kitchen::new();
    write_global(
        &k,
        json!({"accounts": {"work": {"launcher": ["/usr/bin/env"]}}}).to_string(),
    );
    k.open();
    let refused = |args: &[&str]| {
        let out = k.command().args(args).output().unwrap();
        assert!(!out.status.success());
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let error = refused(&["hire", "eng", "--account", "home"]);
    assert!(
        error.contains("no account home in kitchen.json; accounts there: work"),
        "{error}"
    );
    let error = refused(&["hire", "eng", "--backend", "agy", "--account", "work"]);
    assert!(
        error.contains("--account is for Claude or Codex cooks"),
        "{error}"
    );
    // A launcher runs a command, so a kitchen folder's file may not name one.
    fs::write(
        k.cwd.join(".kitchen.json"),
        json!({"accounts": {"work": {"launcher": ["/bin/sh", "-c", "exit 1"]}}}).to_string(),
    )
    .unwrap();
    let error = refused(&["hire", "eng", "--account", "work"]);
    assert!(
        error.contains("name accounts in the global kitchen.json"),
        "{error}"
    );
    let status = k.call(&["status"]);
    assert!(
        status["agents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["name"] != "eng")
    );
}

#[test]
fn kitchen_json_layers_each_role_its_own_claude_overlay() {
    let k = Kitchen::new();
    let root = fs::canonicalize(k.home.path()).unwrap();
    for dir in ["tools/sous-plugin", "tools/cook-plugin"] {
        fs::create_dir_all(k.cwd.join(dir)).unwrap();
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    // The global file is under the folder's: its plugin folders are relative to the kitchen root,
    // and a folder server of the same name replaces its own whole.
    let global = json!({
        "sous": {"claude": {
            "settings": {"enabledPlugins": {"kept@market": true}},
            "pluginDirs": ["tools/cook-plugin", "tools/sous-plugin"],
            "mcpServers": {"ledger": {"type": "http", "url": "http://global", "headers": {"G": "GLOBAL"}},
                           "shared": {"command": "shared-mcp"}}}},
        "cooks": {"claude": {"settings": {"enabledPlugins": {"texts@market": true, "kept@market": true},
                                          "env": {"GLOBAL_VAR": "g"}}}}
    });
    write_global(&k, global.to_string());
    fs::write(
        k.cwd.join(".kitchen.json"),
        r#"{
          "sous": {"claude": {
            "settings": {"enabledPlugins": {"helper@market": true}, "env": {"BASH_MAX_TIMEOUT_MS": "600000"}},
            "pluginDirs": ["tools/sous-plugin"],
            "mcpServers": {"ledger": {"type": "http", "url": "http://localhost:1", "headers": {"A": "${TOKEN}"}}}}},
          "cooks": {"claude": {
            "settings": {"enabledPlugins": {"texts@market": false}, "deniedMcpServers": [{"serverName": "vault"}, {"serverName": "plugin:quickbooks:intuit-quickbooks"}],
                         "permissions": {"allow": ["Bash(ls:*)"]}, "env": {"SETTINGS_SECRET": "s"},
                         "statusLine": {"type": "command", "command": "theirs"}},
            "pluginDirs": ["tools/cook-plugin"]}}
        }"#,
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(k.home.path(), fs::Permissions::from_mode(0o750)).unwrap();
    k.open();
    k.call(&["hire", "cook"]);
    let s = k.wait(|s| agent(s, "cook")["ready"] == true);
    // A cook loses only the plugin and server the file names; every other plugin, server and
    // connector stays as Claude gives the folder, and its permissions gain the file's rule.
    let cook = launch_settings(&k, agent(&s, "cook"));
    assert_eq!(
        cook["enabledPlugins"],
        json!({"kept@market": true, "texts@market": false})
    );
    assert_eq!(
        cook["deniedMcpServers"],
        json!([{"serverName": "vault"}, {"serverName": "plugin:quickbooks:intuit-quickbooks"}])
    );
    let allow = cook["permissions"]["allow"].as_array().unwrap();
    assert!(
        allow.len() > 1 && allow.contains(&json!("Bash(ls:*)")),
        "{allow:?}"
    );
    let keys: Vec<_> = cook.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        [
            "deniedMcpServers",
            "enabledPlugins",
            "env",
            "permissions",
            "statusLine"
        ]
    );
    let folder = fs::canonicalize(&k.cwd).unwrap();
    assert_eq!(
        extra_plugin_dirs(&k, agent(&s, "cook")),
        [folder.join("tools/cook-plugin").display().to_string()]
    );
    assert!(!launch_args(&k, agent(&s, "cook")).contains(&"--mcp-config".into()));
    // Bash calls may run up to an hour unless the file says otherwise, as it does for the sous.
    assert_eq!(
        cook["env"],
        json!({"BASH_MAX_TIMEOUT_MS": "3600000", "GLOBAL_VAR": "g", "SETTINGS_SECRET": "s"})
    );
    // Kitchen's own settings go over the file's.
    let status = cook["statusLine"]["command"].as_str().unwrap();
    assert!(status.ends_with(" statusline"), "{status}");
    // The sous gets its own overlay and none of the cooks'.
    let sous = launch_settings(&k, agent(&s, "sous"));
    assert_eq!(
        sous["enabledPlugins"],
        json!({"helper@market": true, "kept@market": true})
    );
    assert_eq!(sous["env"], json!({"BASH_MAX_TIMEOUT_MS": "600000"}));
    assert!(sous.get("deniedMcpServers").is_none(), "{sous}");
    assert_eq!(
        extra_plugin_dirs(&k, agent(&s, "sous")),
        [
            root.join("tools/cook-plugin").display().to_string(),
            root.join("tools/sous-plugin").display().to_string(),
            folder.join("tools/sous-plugin").display().to_string()
        ]
    );
    let args = launch_args(&k, agent(&s, "sous"));
    let config = &args[args.iter().position(|a| a == "--mcp-config").unwrap() + 1];
    // Its launch files sit in a folder only the user can open; the kitchen home keeps its mode.
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(Path::new(config).parent().unwrap()), 0o700);
    assert_eq!(mode(k.home.path()), 0o750);
    let config: Value = serde_json::from_slice(&fs::read(config).unwrap()).unwrap();
    assert_eq!(
        config,
        json!({"mcpServers": {"ledger": {"type": "http", "url": "http://localhost:1", "headers": {"A": "${TOKEN}"}},
                              "shared": {"command": "shared-mcp"}}})
    );
    // The overlay leaves kitchen's own delivery and reporting working.
    let id = k.call(&["ticket", "cook", "report through the overlay"])["ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    k.wait(|s| {
        let done = |t: &Value| t["id"] == id && t["status"] == "completed";
        s["tickets"].as_array().unwrap().iter().any(done)
            && s["reports"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["ticket"] == id)
    });
}

#[test]
fn open_refuses_a_broken_kitchen_json_before_any_agent_starts() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let global = fs::canonicalize(k.home.path())
        .unwrap()
        .join("kitchen.json");
    let folder = fs::canonicalize(&k.cwd).unwrap().join(".kitchen.json");
    k.open();
    k.call(&["hire", "worker", "--backend", "codex"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    // A Codex cook comes back on its saved settings without reading either file, as soon as a
    // supervisor runs, so only a check before the supervisor starts keeps it stopped.
    let resumes = || {
        let requests = mock.requests();
        requests
            .iter()
            .filter(|r| r["method"] == "thread/resume")
            .count()
    };
    for path in [&global, &folder] {
        fs::write(path, "{").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        let out = k
            .command()
            .args(["open", "--resume", "--detach"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && stderr.contains(&format!("{}: ", path.display())),
            "{stderr}"
        );
        assert_eq!(resumes(), 0);
        fs::remove_file(path).unwrap();
    }
    k.call(&["open", "--resume", "--detach"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
}

#[test]
fn every_cook_reads_kitchen_json_from_the_kitchen_folder() {
    // `kitchen open side` makes a worktree kitchen of a checkout whose .kitchen.json isn't in git,
    // and its cook works in yet another folder.
    let mut k = Kitchen::new();
    let base = fs::canonicalize(k.home.path()).unwrap();
    k.cwd = base.join("repo");
    fs::create_dir(&k.cwd).unwrap();
    git(&k.cwd, &["init", "-q", "-b", "main"]);
    git(&k.cwd, &["commit", "-q", "--allow-empty", "-m", "seed"]);
    let overlay = r#"{"cooks":{"claude":{"settings":{"enabledPlugins":{"texts@market":false}}}}}"#;
    fs::write(k.cwd.join(".kitchen.json"), overlay).unwrap();
    let elsewhere = base.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join(".kitchen.json"), "{").unwrap();
    k.call(&["open", "side", "--detach"]);
    k.cwd = base.join("repo-side");
    assert!(!k.cwd.join(".kitchen.json").exists());
    k.call(&["hire", "cook", "--cwd", elsewhere.to_str().unwrap()]);
    let s = k.wait(|s| agent(s, "cook")["ready"] == true);
    assert_eq!(
        launch_settings(&k, agent(&s, "cook"))["enabledPlugins"],
        json!({"texts@market": false})
    );
}

#[test]
fn without_kitchen_json_agents_get_what_claude_gives_the_folder() {
    let k = Kitchen::new();
    fs::write(
        k.cwd.join(".mcp.json"),
        r#"{"mcpServers":{"account":{"command":"true"}}}"#,
    )
    .unwrap();
    k.open();
    k.call(&["hire", "cook"]);
    let s = k.wait(|s| agent(s, "cook")["ready"] == true);
    // Nothing about plugins, servers or connectors: Claude loads the folder's .mcp.json as it
    // would for anyone working there.
    for name in ["sous", "cook"] {
        let settings = launch_settings(&k, agent(&s, name));
        let keys: Vec<_> = settings.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["env", "permissions", "statusLine"], "{name}");
        assert_eq!(settings["env"], json!({"BASH_MAX_TIMEOUT_MS": "3600000"}));
        assert_eq!(settings["permissions"].as_object().unwrap().len(), 1);
        let args = launch_args(&k, agent(&s, name));
        for flag in ["--mcp-config", "--strict-mcp-config"] {
            assert!(!args.contains(&flag.into()), "{name}: {args:?}");
        }
        assert!(extra_plugin_dirs(&k, agent(&s, name)).is_empty());
    }
}

#[test]
fn a_kitchen_json_that_isnt_json_of_its_shape_stops_a_launch_naming_it() {
    use std::os::unix::fs::PermissionsExt;
    let k = Kitchen::new();
    k.open();
    let folder = fs::canonicalize(&k.cwd).unwrap().join(".kitchen.json");
    let global = fs::canonicalize(k.home.path())
        .unwrap()
        .join("kitchen.json");
    let shape = br#"{"cooks":{"claude":{"pluginDirs":"tools"}}}"#;
    let refused = |path: &Path, reason: &str| {
        let out = k.command().args(["hire", "cook"]).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success()
                && stderr.contains(&format!("{}: ", path.display()))
                && stderr.contains(reason)
                && !stderr.contains("SECRET"),
            "{stderr}"
        );
    };
    for (path, text, mode, error) in [
        (&folder, &b"{not json"[..], 0o644, "key must be a string"),
        // The rejected value, here a misplaced secret, stays out of the error.
        (
            &folder,
            br#"{"cooks":{"claude":{"settings":"sk-SECRET"}}}"#,
            0o644,
            "invalid type or shape at line 1 column 42",
        ),
        (&folder, b"\xff", 0o644, "valid UTF-8"),
        (&global, shape, 0o600, "invalid type or shape"),
        // Every kitchen's agents get the global file's servers, so it must be the user's alone.
        (&global, b"{}", 0o640, "chmod 600"),
        // A Codex variable table that isn't one is refused, without its value.
        (
            &folder,
            br#"{"cooks":{"codex":{"config":{"shell_environment_policy":{"set":"SECRET"}}}}}"#,
            0o644,
            "cooks.codex.config.shell_environment_policy.set must be an object",
        ),
        (
            &global,
            br#"{"cooks":{"codex":{"config":{"shell_environment_policy.set":false}}}}"#,
            0o600,
            "must be an object",
        ),
    ] {
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        refused(path, error);
        fs::remove_file(path).unwrap();
    }
    // Plugin folders relative to a kitchen root other users can change could be swapped for theirs.
    let root = global.parent().unwrap();
    fs::set_permissions(root, fs::Permissions::from_mode(0o770)).unwrap();
    fs::write(&global, r#"{"sous":{"claude":{"pluginDirs":["tools"]}}}"#).unwrap();
    fs::set_permissions(&global, fs::Permissions::from_mode(0o600)).unwrap();
    refused(root, "other users can change this folder");
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_file(&global).unwrap();
    // A FIFO is refused without waiting for a writer.
    let fifo = std::ffi::CString::new(global.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    refused(&global, "not a regular file");
    fs::remove_file(&global).unwrap();
    // A symlink at the global path is refused, even to a private file of the user's.
    let target = root.join("elsewhere.json");
    fs::write(&target, "{}").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&target, &global).unwrap();
    refused(&global, "use a regular file for kitchen.json");
    fs::remove_file(&global).unwrap();
    // No refused hire added a cook.
    let agents = k.call(&["status", "--full"])["agents"].clone();
    assert_eq!(agents.as_array().unwrap().len(), 1);
}

#[test]
fn hire_takes_no_mcp_grants_and_old_grants_still_load() {
    let k = Kitchen::new();
    k.open();
    let out = k
        .command()
        .args(["hire", "cook", "--mcp", "finance"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && stderr.contains("unexpected argument '--mcp'"),
        "{stderr}"
    );
    k.call(&["hire", "cook"]);
    k.wait(|s| agent(s, "cook")["ready"] == true);
    // A kitchen saved by an older build carries the cook's grants.
    k.call(&["suspend"]);
    let path = k.instance().join("state.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    saved["agents"]["cook"]["mcp"] = json!(["finance"]);
    fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    k.call(&["open", "--resume", "--detach"]);
    let s = k.wait(|s| agent(s, "cook")["ready"] == true);
    assert!(agent(&s, "cook").get("mcp").is_none(), "{s}");
    let status = k.call(&["status"]);
    let row = status["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "cook");
    assert!(row.unwrap().get("mcp").is_none(), "{status}");
}

#[test]
fn control_request_can_arrive_after_accept() {
    use std::{io::Read, os::unix::net::UnixStream};
    let k = Kitchen::new();
    k.open();
    let mut stream =
        UnixStream::connect(runtime::socket_path(&k.instance(), "control.sock").unwrap()).unwrap();
    thread::sleep(Duration::from_millis(200));
    stream.write_all(b"{\"op\":\"wake\"}\n").unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    // The socket frames one message per line, whatever the CLI prints.
    assert_eq!(response.matches('\n').count(), 1, "{response}");
    assert!(response.ends_with('\n'), "{response}");
    assert_eq!(
        serde_json::from_str::<Value>(&response).unwrap(),
        json!({"ok":true,"backends":["claude","codex","agy","hermes"],"build":"0.1.0 (local)","version":8})
    );
}

#[test]
fn versioned_protocol_and_state_refuse_newer_formats() {
    use std::{io::Read, os::unix::net::UnixStream};
    let k = Kitchen::new();
    k.open();
    assert_eq!(k.call(&["status"])["version"], 8);
    let state_path = k.instance().join("state.json");
    let state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    assert_eq!(state["version"], 20);
    let send = |line: &str| {
        let mut stream =
            UnixStream::connect(runtime::socket_path(&k.instance(), "control.sock").unwrap())
                .unwrap();
        writeln!(stream, "{line}").unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        serde_json::from_str::<Value>(&response).unwrap()
    };
    assert_eq!(
        send(r#"{"op":"wake","version":2,"added_later":1}"#)["ok"],
        true
    );
    assert_eq!(
        send(r#"{"op":"frobnicate","version":2}"#)["error"],
        r#"UNSUPPORTED: this kitchen doesn't know the request op "frobnicate"."#
    );
    let before = k.call(&["status", "--full"]);
    let refused = send(r#"{"op":"wake","version":9}"#)["error"]
        .as_str()
        .unwrap()
        .to_owned();
    let pid = &before["supervisor_pid"];
    let id = before["kitchen_id"].as_str().unwrap();
    assert_eq!(
        refused,
        format!(
            "UNSUPPORTED: this kitchen's supervisor (pid {pid}) runs an older build, kitchen 0.1.0 (local), and reads up to format version 8, but the request from a kitchen that didn't say its build uses version 9. Restart it with kill {pid}, then kitchen --kitchen-id {id} open --resume."
        )
    );
    // Run the two commands the refusal prints, from a folder that belongs to no kitchen.
    let (_, steps) = refused.split_once("Restart it with ").unwrap();
    let (kill, reopen) = steps
        .strip_suffix('.')
        .unwrap()
        .split_once(", then ")
        .unwrap();
    let elsewhere = k.home.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    assert!(
        Command::new("sh")
            .args(["-c", kill])
            .status()
            .unwrap()
            .success()
    );
    wait_for_exit(pid.as_i64().unwrap());
    let args: Vec<&str> = reopen.split(' ').collect();
    assert_eq!(args[0], "kitchen");
    // A command that opens the wrong kitchen runs its sous in the foreground, so bound the wait.
    let mut reopened = k
        .command()
        .args(&args[1..])
        .current_dir(&elsewhere)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = reopened.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > Duration::from_secs(10) {
            reopened.kill().unwrap();
            panic!("{reopen} did not finish");
        }
        thread::sleep(Duration::from_millis(30));
    };
    assert!(status.success());
    let after = k.call(&["status", "--full"]);
    assert_ne!(after["supervisor_pid"], before["supervisor_pid"]);
    assert_eq!(
        agent(&after, "sous")["execution"],
        agent(&before, "sous")["execution"]
    );
    assert_eq!(send(r#"{"op":"status"}"#)["agents"][0]["name"], "sous");

    let saved = fs::read(&state_path).unwrap();
    close_keeping_record(&k);
    let mut state: Value = serde_json::from_slice(&saved).unwrap();
    state["version"] = json!(21);
    state["supervisor"]["build"] = json!("9.1.0 (77)");
    let newer = serde_json::to_vec(&state).unwrap();
    fs::write(&state_path, &newer).unwrap();
    for args in [["open", "--detach"], ["open", "--resume"]] {
        let out = k.command().args(args).output().unwrap();
        assert!(!out.status.success());
        let error = String::from_utf8_lossy(&out.stderr);
        for part in [
            "the kitchen was not opened or changed",
            "UNSUPPORTED: state file",
            "uses kitchen format version 21",
            "kitchen 9.1.0 (77)",
            "kitchen 0.1.0 (local)",
        ] {
            assert!(error.contains(part), "{part}: {error}");
        }
        assert_eq!(fs::read(&state_path).unwrap(), newer);
        assert!(!k.instance().join("supervisor.log").exists());
    }
}

/// A kitchen whose supervisor and sous died with a ticket in progress, one queued and a hook event
/// waiting, and a cook still running.
struct Crashed {
    k: Kitchen,
    state: Vec<u8>,
    before: Value,
}
impl Crashed {
    fn new() -> Self {
        Self::of(Kitchen::new())
    }
    fn of(k: Kitchen) -> Self {
        k.open();
        k.call(&["hire", "worker"]);
        k.wait(|s| agent(s, "worker")["ready"] == true);
        k.call(&["ticket", "sous", "sleep=60 in progress"]);
        k.wait(|s| agent(s, "sous")["prompt"].is_string());
        k.call(&["ticket", "sous", "still queued"]);
        let before = k.call(&["status", "--full"]);
        kill_hard(before["supervisor_pid"].as_i64().unwrap());
        kill_hard(hosted(agent(&before, "sous")));
        let event = json!({"owned":true,"recorded_at":1,"execution":agent(&before, "worker")["execution"],
            "payload":{"hook_event_name":"UserPromptSubmit","session_id":agent(&before, "worker")["session"],"prompt_id":"p","prompt":"typed"}});
        fs::write(
            k.instance().join("events/1-waiting.json"),
            event.to_string(),
        )
        .unwrap();
        let state = fs::read(k.instance().join("state.json")).unwrap();
        Self { k, state, before }
    }
    /// The same, with a sous that never got as far as opening a conversation, which a plain open
    /// may replace.
    fn before_any_conversation() -> Self {
        let mut c = Self::new();
        c.state = forget_conversation(&c.k);
        c
    }
    fn assert_unchanged(&self, when: &str) {
        let home = self.k.instance();
        let state = fs::read(home.join("state.json")).unwrap();
        assert!(state == self.state, "{when}: state.json changed");
        assert!(
            home.join("events/1-waiting.json").exists(),
            "{when}: the event is gone"
        );
        assert!(!home.join("opening.json").exists(), "{when}");
        assert_eq!(self.sous_running(), 0, "{when}: a sous is still running");
        assert_eq!(
            unsafe { libc::kill(hosted(agent(&self.before, "worker")) as i32, 0) },
            0
        );
    }
    /// The folder of each sous of this kitchen that runs, by the pid each one records.
    fn sous_dirs(&self) -> impl Iterator<Item = PathBuf> {
        let started = fs::read_dir(self.k.instance().join("agents")).unwrap();
        started.map(|a| a.unwrap().path()).filter(|dir| {
            fs::read_to_string(dir.join("sous-pid"))
                .is_ok_and(|pid| unsafe { libc::kill(pid.parse().unwrap(), 0) } == 0)
        })
    }
    fn sous_running(&self) -> usize {
        self.sous_dirs().count()
    }
    /// A sous records its pid a moment after it is started.
    fn wait_for_running_sous(&self) {
        let start = Instant::now();
        while self.sous_running() == 0 {
            assert!(start.elapsed() < Duration::from_secs(20), "no sous started");
            thread::sleep(Duration::from_millis(30));
        }
    }
    /// It takes a stop as Claude does only once it is up, which is when it opens its transcript.
    fn wait_for_sous_that_is_up(&self) {
        let start = Instant::now();
        let up = |d: PathBuf| d.join("saved-transcript.jsonl").exists();
        while !self.sous_dirs().any(up) {
            assert!(start.elapsed() < Duration::from_secs(20), "not up");
            thread::sleep(Duration::from_millis(30));
        }
    }
    fn refused(&self, args: &[&str]) -> String {
        let out = self.k.command().args(args).output().unwrap();
        assert!(
            !out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8_lossy(&out.stderr).into_owned()
    }
}
/// As Claude leaves an agent that had no turn: it named its transcript, and wrote no file.
fn forget_turns(agent: &mut Value) {
    fs::remove_file(agent["transcript"].as_str().unwrap()).unwrap();
    (agent["prompt"], agent["last_observed_turn"]) = (Value::Null, Value::Null);
}
/// Edits a stopped kitchen's state to that of a sous that never had a turn.
fn forget_conversation(k: &Kitchen) -> Vec<u8> {
    let path = k.instance().join("state.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    forget_turns(&mut state["agents"]["sous"]);
    fs::write(&path, state.to_string()).unwrap();
    fs::read(path).unwrap()
}
fn hosted(agent: &Value) -> i64 {
    agent["handle"]["Hosted"].as_str().unwrap().parse().unwrap()
}
fn kill_hard(pid: i64) {
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    wait_for_exit(pid);
}

#[test]
fn a_plain_open_that_fails_leaves_the_saved_kitchen_as_it_was() {
    let c = Crashed::before_any_conversation();
    let fixture = |name: &str| c.k.home.path().join(name);
    // Refused before anything starts.
    let settings = fs::canonicalize(&c.k.cwd).unwrap().join(".kitchen.json");
    fs::write(&settings, "{").unwrap();
    c.refused(&["open", "--detach"]);
    c.assert_unchanged("broken settings");
    fs::remove_file(settings).unwrap();
    // Started, and gone before it checked in.
    fs::write(fixture("exit-start"), "").unwrap();
    let error = c.refused(&["open", "--detach"]);
    assert!(error.contains("exited before it checked in"), "{error}");
    c.assert_unchanged("the sous exited");
    fs::remove_file(fixture("exit-start")).unwrap();
    // The next open finds everything the failed ones did.
    c.k.call(&["open", "--detach"]);
    let after = c.k.wait(|s| agent(s, "worker")["prompt"] == "p");
    assert_eq!(c.sous_running(), 1);
    assert_ne!(
        agent(&after, "sous")["execution"],
        agent(&c.before, "sous")["execution"]
    );
    assert_eq!(
        agent(&after, "worker")["execution"],
        agent(&c.before, "worker")["execution"]
    );
    assert!(!c.k.instance().join("events/1-waiting.json").exists());
    // Only the open that succeeded gave up the ticket still queued for the old sous.
    let given_up = after["reports"].as_array().unwrap().iter();
    let given_up = given_up.filter(|r| r["cook"] == "sous" && r["outcome"] == "interrupted");
    assert_eq!(given_up.count(), 1, "{after}");
}

/// A close that couldn't retire a cook leaves a saved kitchen with that cook and no sous.
#[test]
fn a_plain_open_that_fails_leaves_a_saved_kitchen_without_a_sous_as_it_was() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    k.call(&["hire", "worker", "--backend", "codex"]);
    let before = k.wait(|s| agent(s, "worker")["ready"] == true);
    mock.reject(&["thread/archive"]);
    assert_eq!(k.call(&["close"])["stopped"], false);
    let path = k.instance().join("state.json");
    let saved = fs::read(&path).unwrap();
    let exit_start = k.home.path().join("exit-start");
    fs::write(&exit_start, "").unwrap();
    let out = k.command().args(["open", "--detach"]).output().unwrap();
    assert!(!out.status.success());
    assert!(fs::read(&path).unwrap() == saved, "state.json changed");
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("exited before it checked in"), "{error}");
    fs::remove_file(exit_start).unwrap();
    k.open();
    assert!(!k.instance().join("opening.json").exists());
    assert_eq!(
        agent(&k.call(&["status", "--full"]), "worker")["execution"],
        agent(&before, "worker")["execution"]
    );
    mock.reject(&[]);
}

#[test]
fn a_foreground_open_saves_its_sous_only_once_it_has_checked_in() {
    let c = Crashed::before_any_conversation();
    let first_run = c.k.home.path().join("first-run");
    fs::write(&first_run, "").unwrap();
    let mut open = c.k.command();
    let open = open.arg("open").stdin(Stdio::null());
    let open = open.stdout(Stdio::null()).stderr(Stdio::null());
    let mut opened = open.spawn().unwrap();
    c.wait_for_running_sous();
    assert!(fs::read(c.k.instance().join("state.json")).unwrap() == c.state);
    // Its terminal is closed before it checked in.
    unsafe { libc::kill(opened.id() as i32, libc::SIGTERM) };
    wait_to_exit(&mut opened);
    c.k.wait_for_supervisor_exit();
    c.assert_unchanged("its terminal closed");
    fs::remove_file(first_run).unwrap();
    let mut opened = open.spawn().unwrap();
    c.k.wait_for_sous();
    // Until the open reaches its supervisor, status shows the saved sous, which had checked in.
    let old = &agent(&c.before, "sous")["execution"];
    c.k.wait(|s| agent(s, "sous")["ready"] == true && agent(s, "sous")["execution"] != *old);
    assert!(fs::read(c.k.instance().join("state.json")).unwrap() != c.state);
    unsafe { libc::kill(opened.id() as i32, libc::SIGTERM) };
    wait_to_exit(&mut opened);
}

#[test]
fn a_plain_open_whose_sous_never_checks_in_leaves_the_saved_kitchen_as_it_was() {
    let c = Crashed::before_any_conversation();
    fs::write(c.k.home.path().join("first-run"), "").unwrap();
    let mut open = c.k.command();
    open.args(["open", "--detach"]);
    let opening = open
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    c.wait_for_running_sous();
    // Meanwhile it can be looked at, and nothing that would be lost is taken on.
    let status = c.k.call(&["status", "--full"]);
    assert_eq!(agent(&status, "sous")["ready"], false);
    let error = c.refused(&["ticket", "worker", "new"]);
    assert!(error.contains("still starting"), "{error}");
    assert_eq!(resume_only(&c.k, &[])["code"], "busy");
    assert!(fs::read(c.k.instance().join("state.json")).unwrap() == c.state);
    let out = opening.wait_with_output().unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        error.contains("did not load kitchen's delivery mod")
            && error.contains("left the saved kitchen as it was"),
        "{error}"
    );
    c.assert_unchanged("no check-in");
}

#[test]
fn a_plain_open_cut_off_before_the_check_in_leaves_one_sous_after_the_next() {
    let c = Crashed::before_any_conversation();
    let first_run = c.k.home.path().join("first-run");
    fs::write(&first_run, "").unwrap();
    c.k.call(&["open", "--detach", "--no-wait"]);
    let status = c.k.call(&["status", "--full"]);
    c.wait_for_running_sous();
    assert_eq!(c.sous_running(), 1);
    kill_hard(status["supervisor_pid"].as_i64().unwrap());
    assert!(fs::read(c.k.instance().join("state.json")).unwrap() == c.state);
    fs::remove_file(&first_run).unwrap();
    c.k.open();
    let after = c.k.call(&["status", "--full"]);
    assert_ne!(
        agent(&after, "sous")["execution"],
        agent(&status, "sous")["execution"]
    );
    assert_eq!(c.sous_running(), 1);
}

#[test]
fn a_hold_is_taken_while_a_plain_open_waits_for_its_sous() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
    let running = k.call(&["ticket", "worker", "sleep=60 in progress"]);
    let before = k.wait(|s| agent(s, "worker")["prompt"].is_string());
    k.call(&["ticket", "worker", "still queued"]);
    kill_hard(before["supervisor_pid"].as_i64().unwrap());
    kill_hard(hosted(agent(&before, "sous")));
    let state = forget_conversation(&k);
    let first_run = k.home.path().join("first-run");
    fs::write(&first_run, "").unwrap();
    k.call(&["open", "--detach", "--no-wait"]);
    let held = k.call(&["hold", "stop-1"]);
    let out = held["handed_over"].as_array().unwrap();
    assert_eq!(out.len(), 1, "{held}");
    assert_eq!(out[0]["ticket"], running["ticket"], "{held}");
    assert!(fs::read(k.instance().join("state.json")).unwrap() == state);
    fs::remove_file(&first_run).unwrap();
    let after = k.wait(|s| agent(s, "sous")["ready"] == true);
    assert_eq!(after["delivery"]["delivering"], false);
    assert_eq!(after["delivery"]["holds"][0]["id"], "stop-1");
}

#[test]
fn a_running_kitchens_failed_open_puts_its_sous_back() {
    let k = Kitchen::new();
    // The first sous exits before it opens a conversation.
    fs::write(k.home.path().join("exit-start"), "").unwrap();
    k.call(&["open", "--detach", "--no-wait"]);
    let settled = k.wait(|s| s["agents"][0]["alive"] == false);
    let before = settled.clone();
    let state = fs::read(k.instance().join("state.json")).unwrap();
    let out = k.command().args(["open", "--detach"]).output().unwrap();
    assert!(!out.status.success());
    assert!(fs::read(k.instance().join("state.json")).unwrap() == state);
    let after = k.call(&["status", "--full"]);
    assert_eq!(after["supervisor_pid"], settled["supervisor_pid"]);
    assert_eq!(
        agent(&after, "sous")["execution"],
        agent(&before, "sous")["execution"]
    );
    fs::remove_file(k.home.path().join("exit-start")).unwrap();
    k.open();
}

/// With the supervisor dead and the sous alive, a plain open brings the kitchen back, and says so.
#[test]
fn a_plain_open_restarts_the_supervisor_of_a_running_sous() {
    let k = Kitchen::new();
    k.open();
    let before = k.call(&["status", "--full"]);
    kill_hard(before["supervisor_pid"].as_i64().unwrap());
    let opened = k.call(&["open", "--detach"]);
    assert_eq!(opened["already_running"], true, "{opened}");
    let after = k.call(&["status", "--full"]);
    assert_ne!(after["supervisor_pid"], before["supervisor_pid"]);
    assert_eq!(
        agent(&after, "sous")["execution"],
        agent(&before, "sous")["execution"]
    );
}

/// `kitchen resume-only` in this test's kitchen, started from outside its folder.
fn start_resume(k: &Kitchen, vars: &[(&str, &str)]) -> std::process::Child {
    start_recovery(k, "resume-only", vars)
}
fn start_recovery(k: &Kitchen, command: &str, vars: &[(&str, &str)]) -> std::process::Child {
    let mut c = k.command();
    c.args([
        "--kitchen-id",
        k.instance().file_name().unwrap().to_str().unwrap(),
    ]);
    c.arg(command).current_dir(k.home.path());
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    c.envs(vars.iter().copied()).spawn().unwrap()
}
fn resume_answer(resume: std::process::Child) -> Value {
    let out = resume.wait_with_output().unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{error}");
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!answer["text"].as_str().unwrap().is_empty(), "{answer}");
    answer
}
fn resume_only(k: &Kitchen, vars: &[(&str, &str)]) -> Value {
    resume_answer(start_resume(k, vars))
}
impl Crashed {
    fn started(&self) -> usize {
        started(&self.k)
    }
    fn assert_still_saved(&self, when: &str) {
        self.assert_unchanged(when);
        assert!(!self.k.instance().join("attempt.json").exists(), "{when}");
    }
    /// The kitchen has the one sous it had, with its conversation.
    fn assert_back(&self, when: &str) -> Value {
        let ready = |s: &Value, name| agent(s, name)["ready"] == true;
        let after = self
            .k
            .wait_up_to(60, |s| ready(s, "sous") && ready(s, "worker"));
        assert_eq!(self.sous_running(), 1, "{when}");
        assert!(!self.k.home.path().join("two-sous").exists(), "{when}");
        assert!(!self.k.instance().join("attempt.json").exists(), "{when}");
        for name in ["sous", "worker"] {
            let session = &agent(&self.before, name)["session"];
            assert_eq!(&agent(&after, name)["session"], session, "{when}: {name}");
        }
        after
    }
    /// Starts a supervisor for `kitchen resume-only` and asks it, but has it killed at `point`.
    fn cut_off(&self, point: &str) {
        self.cut_off_in("resume-only", point);
    }
    fn cut_off_in(&self, op: &str, point: &str) {
        // As the CLI names it to the supervisor it starts.
        let home = fs::canonicalize(self.k.instance()).unwrap();
        let die_at = self.k.home.path().join("die-at");
        fs::write(&die_at, point).unwrap();
        let mut c = self.k.command();
        c.arg("supervisor").env("KITCHEN_INSTANCE", &home);
        c.env("KITCHEN_OPENING", "resume-only");
        let mut supervisor = c
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let socket = runtime::socket_path(&home, "control.sock").unwrap();
        let start = Instant::now();
        let mut stream = loop {
            match std::os::unix::net::UnixStream::connect(&socket) {
                Ok(stream) => break stream,
                Err(e) => assert!(start.elapsed() < Duration::from_secs(20), "{e}"),
            }
            thread::sleep(Duration::from_millis(20));
        };
        writeln!(stream, "{}", json!({"op":op,"version":8})).unwrap();
        while supervisor.try_wait().unwrap().is_none() {
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "{point}: never reached"
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!die_at.exists(), "{point}");
    }
}
/// How many times the sous was given the ticket with `text`, whichever of its processes got it.
fn times_given(k: &Kitchen, text: &str) -> usize {
    let agents = fs::read_dir(k.instance().join("agents")).unwrap();
    let received =
        agents.filter_map(|a| fs::read_to_string(a.unwrap().path().join("received.jsonl")).ok());
    received.map(|r| r.matches(text).count()).sum()
}

#[test]
fn resume_only_brings_the_same_conversation_back_and_waits_for_the_release() {
    let c = Crashed::new();
    let answer = resume_only(&c.k, &[]);
    assert_eq!(answer["code"], "resumed", "{answer}");
    let attempt = answer["attempt"].as_str().unwrap();
    let after = c.assert_back("resumed");
    let execution = |s: &Value, name: &str| agent(s, name)["execution"].clone();
    assert_ne!(execution(&after, "sous"), execution(&c.before, "sous"));
    // The cook that was still running is the same process.
    assert_eq!(execution(&after, "worker"), execution(&c.before, "worker"));
    assert!(!c.k.instance().join("events/1-waiting.json").exists());
    // The ticket it was on isn't sent again, and the one behind it waits.
    let standing = |s: &Value, text: &str| {
        let tickets = s["tickets"].as_array().unwrap().iter();
        let mut found = tickets.filter(|t| t["text"] == text);
        found.next().unwrap()["standing"].clone()
    };
    assert_eq!(standing(&after, "sleep=60 in progress"), "uncertain");
    assert_eq!(standing(&after, "still queued"), "waiting");
    assert_eq!(after["delivery"]["awaiting_release"], attempt);
    // Asking again, also after a lost answer, names the same release.
    let again = resume_only(&c.k, &[]);
    assert_eq!(again["code"], "already_running", "{again}");
    assert_eq!(again["attempt"], attempt);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(times_given(&c.k, "still queued"), 0);
    let released = c.k.call(&["start-delivery", attempt]);
    assert_eq!(released["code"], "released");
    c.k.wait(|s| standing(s, "still queued") == "finished");
    assert_eq!(times_given(&c.k, "still queued"), 1);
    assert_eq!(times_given(&c.k, "in progress"), 1);
    assert_eq!(resume_only(&c.k, &[])["attempt"], Value::Null);
}

#[test]
fn a_resume_only_that_cannot_start_the_sous_says_why_and_changes_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let mut c = Crashed::new();
    let home = c.k.instance();
    let started = c.started();
    let refused = |c: &Crashed, code: &str, vars: &[(&str, &str)]| {
        let answer = resume_only(&c.k, vars);
        assert_eq!(answer["code"], code, "{answer}");
        c.assert_still_saved(code);
        assert_eq!(c.started(), started, "{code}: a sous was started");
    };
    let mode = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    let transcript = PathBuf::from(agent(&c.before, "sous")["transcript"].as_str().unwrap());
    let aside = c.k.home.path().join("aside");
    fs::rename(&transcript, &aside).unwrap();
    refused(&c, "conversation_missing", &[]);
    fs::create_dir(&transcript).unwrap();
    refused(&c, "conversation_unreadable", &[]);
    fs::remove_dir(&transcript).unwrap();
    fs::rename(&aside, &transcript).unwrap();
    mode(&transcript, 0);
    refused(&c, "conversation_unreadable", &[]);
    mode(&transcript, 0o600);
    mode(transcript.parent().unwrap(), 0);
    let answer = resume_only(&c.k, &[]);
    mode(transcript.parent().unwrap(), 0o700);
    assert_eq!(answer["code"], "conversation_unreadable", "{answer}");
    c.assert_still_saved("unreadable folder");

    fs::rename(&c.k.cwd, &aside).unwrap();
    refused(&c, "folder_missing", &[]);
    fs::rename(&aside, &c.k.cwd).unwrap();
    refused(
        &c,
        "runtime_missing",
        &[("KITCHEN_TEST_AGENT", "/no/such/claude")],
    );

    let login = c.k.home.path().join(".claude");
    fs::create_dir_all(&login).unwrap();
    fs::write(login.join("signed-out"), "").unwrap();
    refused(&c, "not_signed_in", &[]);
    fs::remove_file(login.join("signed-out")).unwrap();
    fs::write(login.join("signed-in-as"), "someone@else.example").unwrap();
    refused(&c, "binding_mismatch", &[]);
    fs::remove_file(login.join("signed-in-as")).unwrap();

    c.k.call(&["hold", "a-stop"]);
    refused(&c, "stopped", &[]);
    c.k.call(&["lift-hold", "a-stop"]);

    // A process that says it is an agent of this kitchen, and none that was saved.
    let stranger = home.join("agents/nobody/settings.json");
    let mut stranger = Command::new("/usr/bin/env")
        .args([
            "python3",
            "-c",
            "import time; time.sleep(100)",
            "--settings",
        ])
        .arg(
            fs::canonicalize(&home)
                .unwrap()
                .join(stranger.strip_prefix(&home).unwrap()),
        )
        .spawn()
        .unwrap();
    let answer = resume_only(&c.k, &[]);
    stranger.kill().unwrap();
    stranger.wait().unwrap();
    assert_eq!(answer["code"], "survivor_unknown", "{answer}");
    c.assert_still_saved("a stranger");

    // What the saved state itself says.
    let saved: Value = serde_json::from_slice(&c.state).unwrap();
    type Edit = fn(&mut Value);
    let edits: [(&str, Edit); 7] = [
        ("binding_unknown", |s| {
            s["agents"]["sous"]["carry"] = json!(true);
        }),
        ("binding_unknown", |s| {
            s["agents"]["sous"]
                .as_object_mut()
                .unwrap()
                .remove("binding");
        }),
        ("binding_unknown", |s| {
            s["agents"]["sous"]["binding"]["endpoint"] = json!(true);
        }),
        ("conversation_missing", |s| {
            s["agents"]["sous"]["transcript"] = Value::Null;
        }),
        ("nothing_saved", |s| {
            s["agents"].as_object_mut().unwrap().remove("sous");
        }),
        ("closed", |s| s["run_state"] = json!("closed")),
        ("version_unsupported", |s| s["version"] = json!(99)),
    ];
    for (code, edit) in edits {
        let mut state = saved.clone();
        edit(&mut state);
        c.state = state.to_string().into_bytes();
        fs::write(home.join("state.json"), &c.state).unwrap();
        refused(&c, code, &[]);
    }
    for (changes_model, says) in [
        (true, "change of model wasn't finished"),
        (false, "change of account wasn't finished"),
    ] {
        let mut state = saved.clone();
        state["agents"]["sous"]["cutover"] = json!({"account": null, "model": "opus",
            "changes_model": changes_model, "phase": "failed", "interrupted": false});
        c.state = state.to_string().into_bytes();
        fs::write(home.join("state.json"), &c.state).unwrap();
        let answer = resume_only(&c.k, &[]);
        assert_eq!(answer["code"], "binding_unknown", "{answer}");
        assert!(answer["text"].as_str().unwrap().contains(says), "{answer}");
        c.assert_still_saved(says);
    }
    c.state = serde_json::to_vec(&saved).unwrap();
    fs::write(home.join("state.json"), &c.state).unwrap();
    assert_eq!(resume_only(&c.k, &[])["code"], "resumed");
    c.assert_back("after every refusal");
}

#[test]
fn a_resume_only_whose_sous_does_not_come_back_stops_it_and_changes_nothing() {
    let c = Crashed::new();
    let short = [("KITCHEN_TEST_RESUME_WAIT", "4")];
    for (file, text, code, vars) in [
        ("exit-start", "", "start_timed_out", &[][..]),
        ("exit-after", "3", "start_timed_out", &[]),
        ("first-run", "", "start_timed_out", &short),
        ("other-session", "", "conversation_missing", &[]),
    ] {
        let file = c.k.home.path().join(file);
        fs::write(&file, text).unwrap();
        // One that is to exit later is held before its check-in until then.
        let held = c.k.home.path().join("first-run");
        fs::write(&held, "").unwrap();
        let answer = resume_only(&c.k, vars);
        assert_eq!(answer["code"], code, "{}: {answer}", file.display());
        c.assert_still_saved(&file.display().to_string());
        fs::remove_file(&held).unwrap();
        let _ = fs::remove_file(&file);
    }
    assert_eq!(resume_only(&c.k, &[])["code"], "resumed");
    c.assert_back("after every failed start");
}

#[test]
fn a_resume_only_cut_off_at_any_point_leaves_one_sous_or_none() {
    for point in [
        "written", "started", "recorded", "saving", "saved", "ending",
    ] {
        for next in [
            &["resume-only"][..],
            &["open", "--resume", "--detach"],
            &["open", "--detach"],
        ] {
            let when = format!("{point}, then {next:?}");
            let c = Crashed::new();
            let before = c.started();
            if point == "ending" {
                fs::write(c.k.home.path().join("other-session"), "").unwrap();
            }
            c.cut_off(&format!("sous {point}"));
            let _ = fs::remove_file(c.k.home.path().join("other-session"));
            assert!(c.sous_running() <= 1, "{when}");
            let state = fs::read(c.k.instance().join("state.json")).unwrap();
            assert_eq!(state == c.state, point != "saved", "{when}");
            assert!(c.k.instance().join("attempt.json").exists(), "{when}");
            // A plain open never replaces the conversation, so it only stops what was cut off.
            let next = if next == ["open", "--detach"] && point != "saved" {
                c.refused(next);
                c.assert_still_saved(&when);
                &["resume-only"][..]
            } else {
                next
            };
            let refused = next == ["resume-only"] && when.contains("detach");
            let answer = c.k.call(next);
            c.assert_back(&when);
            if refused {
                continue;
            }
            if next == ["resume-only"] {
                // One still starting, or already saved, is the one that comes back.
                let goes_on = ["recorded", "saving", "saved"].contains(&point);
                let code = if point == "saved" {
                    "already_running"
                } else {
                    "resumed"
                };
                assert_eq!(answer["code"], code, "{when}: {answer}");
                // Any other was started, or about to be, and another one after it.
                let starts = if goes_on { 1 } else { 2 };
                assert_eq!(c.started(), before + starts, "{when}");
                assert_eq!(times_given(&c.k, "still queued"), 0, "{when}");
            }
        }
    }
}

#[test]
fn a_cook_whose_return_is_cut_off_comes_back_once_with_the_next_resume() {
    for point in ["written", "started", "recorded", "saved"] {
        let c = Crashed::new();
        kill_hard(hosted(agent(&c.before, "worker")));
        c.cut_off(&format!("worker {point}"));
        let answer = resume_only(&c.k, &[]);
        assert_eq!(answer["code"], "already_running", "{point}: {answer}");
        let left = if point == "saved" {
            json!([])
        } else {
            json!(["worker"])
        };
        assert_eq!(answer["cooks"], left, "{point}");
        c.assert_back(point);
        assert!(!c.k.home.path().join("two-worker").exists(), "{point}");
    }
}

/// Brings the sous back while the worker, stopped too, is held at its check-in; `meanwhile` runs
/// once the worker's new process is up.
fn while_the_cook_comes_back(meanwhile: impl FnOnce(&Crashed)) -> Crashed {
    let c = Crashed::new();
    kill_hard(hosted(agent(&c.before, "worker")));
    let held = c.k.home.path().join("first-run-worker");
    fs::write(&held, "").unwrap();
    let answer = resume_only(&c.k, &[]);
    assert_eq!(answer["cooks"], json!(["worker"]), "{answer}");
    let start = Instant::now();
    while running(&c.k, "worker").is_empty() {
        assert!(start.elapsed() < Duration::from_secs(20), "no worker");
        thread::sleep(Duration::from_millis(30));
    }
    meanwhile(&c);
    fs::remove_file(&held).unwrap();
    c
}
/// How many agents this kitchen ever started. Each start makes its folder first, so one stopped
/// before its process could record a pid counts too.
fn started(k: &Kitchen) -> usize {
    fs::read_dir(k.instance().join("agents")).unwrap().count()
}
/// The pids of the running processes started for agent `name`, by what each one records.
fn running(k: &Kitchen, name: &str) -> Vec<i32> {
    let started = fs::read_dir(k.instance().join("agents")).unwrap();
    let pids = started.filter_map(|a| {
        let file = a.unwrap().path().join(format!("{name}-pid"));
        fs::read_to_string(file).ok()?.parse().ok()
    });
    pids.filter(|pid| unsafe { libc::kill(*pid, 0) } == 0)
        .collect()
}
fn wait_until_gone(pids: &[i32]) {
    let start = Instant::now();
    while pids.iter().any(|pid| unsafe { libc::kill(*pid, 0) } == 0) {
        assert!(start.elapsed() < Duration::from_secs(20), "still running");
        thread::sleep(Duration::from_millis(30));
    }
}
fn told(s: &Value, text: &str) -> bool {
    let mut reports = s["reports"].as_array().unwrap().iter();
    reports.any(|r| r["text"].as_str().unwrap().contains(text))
}

#[test]
fn a_plain_open_leaves_the_cooks_that_are_coming_back_alone() {
    let c = while_the_cook_comes_back(|c| {
        let pids = running(&c.k, "worker");
        let error = c.refused(&["open", "--detach"]);
        assert!(error.contains("already open"), "{error}");
        thread::sleep(Duration::from_secs(1));
        assert_eq!(running(&c.k, "worker"), pids, "it was stopped");
    });
    c.assert_back("after an open");
}

#[test]
fn a_suspend_or_a_close_goes_through_when_the_starting_sous_is_slow_to_exit() {
    for (command, code) in [("suspend", "suspended"), ("close", "closed")] {
        let c = Crashed::new();
        fs::write(c.k.home.path().join("first-run"), "").unwrap();
        // Under a second supervisor it isn't that one's child, and takes a stop as a request.
        c.cut_off("sous recorded");
        c.wait_for_sous_that_is_up();
        let pids = running(&c.k, "sous");
        fs::write(c.k.instance().join("slow-exit"), "until removed").unwrap();
        let resuming = start_resume(&c.k, &[]);
        let start = Instant::now();
        while !c
            .k
            .command()
            .arg("status")
            .output()
            .unwrap()
            .status
            .success()
        {
            assert!(start.elapsed() < Duration::from_secs(20), "no supervisor");
            thread::sleep(Duration::from_millis(30));
        }
        thread::sleep(Duration::from_secs(1));
        c.k.call(&[command]);
        let answer = resume_answer(resuming);
        assert_eq!(answer["code"], code, "{answer}");
        wait_until_gone(&pids);
    }
}

#[test]
fn a_starting_sous_that_runs_as_a_copy_of_itself_is_stopped_with_it() {
    let c = Crashed::new();
    let copies = c.k.home.path().join("copies-itself");
    fs::write(&copies, "").unwrap();
    // It comes back as such a copy too.
    assert_eq!(resume_only(&c.k, &[])["code"], "resumed");
    c.assert_back("as a copy");

    // ps escapes such a name, and tests run without a locale, as a program started from the Dock.
    let base = tempfile::tempdir().unwrap();
    let base = base.path().join("Zoë 🧑‍🍳");
    fs::create_dir(&base).unwrap();
    let c = Crashed::of(Kitchen::new_in(&base));
    let copies = c.k.home.path().join("copies-itself");
    fs::write(&copies, "").unwrap();
    c.cut_off("sous recorded");
    c.wait_for_sous_that_is_up();
    let first = running(&c.k, "sous");
    let slow = c.k.instance().join("slow-exit");
    fs::write(&slow, "until removed").unwrap();
    c.k.call(&["open", "--resume", "--detach"]);
    assert_eq!(
        running(&c.k, "sous").iter().find(|p| first.contains(p)),
        None
    );
    fs::remove_file(slow).unwrap();
    c.assert_back("after a copy");
}

#[test]
fn a_copy_that_a_starting_sous_leaves_as_it_is_stopped_is_stopped_too() {
    let c = Crashed::new();
    let fixture = |name: &str| c.k.home.path().join(name);
    fs::write(fixture("copies-itself"), "").unwrap();
    fs::write(fixture("copies-late"), "").unwrap();
    fs::write(fixture("first-run"), "").unwrap();
    c.cut_off("sous recorded");
    c.wait_for_sous_that_is_up();
    let first = running(&c.k, "sous");
    c.k.call(&["hold", "a-stop"]);
    // The hold refuses the resume, which stops the sous that was starting.
    assert_eq!(resume_only(&c.k, &[])["code"], "stopped");
    wait_until_gone(&first);
    c.assert_still_saved("a late copy");
}

#[test]
fn resume_only_says_starting_while_kitchen_restarts_the_sous_itself() {
    for (command, what) in [
        (&["lead-model", "opus"][..], "model"),
        (&["move", "--account", "work", "--", "sous"], "account"),
    ] {
        let k = Kitchen::new();
        let work = json!({"launcher": ["/usr/bin/env", "PROFILE_SENTINEL=work"]});
        write_global(&k, json!({"accounts": {"work": work}}).to_string());
        k.open();
        let before = k.call(&["status", "--full"]);
        let sous = agent(&before, "sous");
        fs::write(sous["transcript"].as_str().unwrap(), "{}\n").unwrap();
        // Under a second supervisor it isn't that one's child, and takes a stop as a request.
        kill_hard(before["supervisor_pid"].as_i64().unwrap());
        let back = resume_only(&k, &[]);
        assert_eq!(back["code"], "already_running", "{back}");
        k.call(&["start-delivery", back["attempt"].as_str().unwrap()]);
        let slow = k.instance().join("slow-exit");
        fs::write(&slow, "until removed").unwrap();
        k.call(command);
        let status = k.wait(|s| {
            let sous = agent(s, "sous");
            sous["cutover"]["phase"] == "stopping" || sous["restarting"] == true
        });
        let answer = resume_only(&k, &[]);
        assert_eq!(answer["code"], "starting", "{what}: {answer}");
        assert_eq!(answer["attempt"], Value::Null, "{what}: {answer}");
        // Its supervisor dies too: the old process doesn't count as the sous being back.
        kill_hard(status["supervisor_pid"].as_i64().unwrap());
        let state = fs::read(k.instance().join("state.json")).unwrap();
        let answer = resume_only(&k, &[]);
        assert_eq!(answer["code"], "binding_unknown", "{what}: {answer}");
        let says = format!("change of {what} wasn't finished");
        assert!(answer["text"].as_str().unwrap().contains(&says), "{answer}");
        assert!(fs::read(k.instance().join("state.json")).unwrap() == state);
        k.wait_for_supervisor_exit();
        k.call(&["open", "--resume", "--detach"]);
        fs::remove_file(slow).unwrap();
        let after = k.wait_up_to(30, |s| {
            let now = agent(s, "sous");
            now["ready"] == true && now["execution"] != sous["execution"]
        });
        let expected = [("model", "opus"), ("account", "work")];
        let expected = expected.iter().find(|(key, _)| *key == what).unwrap().1;
        assert_eq!(agent(&after, "sous")[what], expected);
        assert_eq!(resume_only(&k, &[])["code"], "already_running");
    }
}

#[test]
fn a_running_sous_whose_restart_or_move_was_cut_off_is_not_taken_back() {
    for (key, code, turn_ended) in [
        ("restarting", "still_exiting", false),
        ("moving", "binding_unknown", false),
        // The end of its turn, which the move was waiting for, is still to be read.
        ("moving", "binding_unknown", true),
    ] {
        let k = Kitchen::new();
        k.open();
        let before = k.call(&["status", "--full"]);
        kill_hard(before["supervisor_pid"].as_i64().unwrap());
        let path = k.instance().join("state.json");
        let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let sous = &mut state["agents"]["sous"];
        sous[key] = json!(true);
        let event = k.instance().join("events/1-waiting.json");
        if turn_ended {
            (sous["busy"], sous["prompt"]) = (json!(true), json!("p"));
            let stop = json!({"owned": true, "recorded_at": 1, "execution": sous["execution"],
                "payload": {"hook_event_name": "Stop", "session_id": sous["session"],
                    "prompt_id": "p", "last_assistant_message": "done"}});
            fs::write(&event, stop.to_string()).unwrap();
        }
        let state = state.to_string();
        fs::write(&path, &state).unwrap();
        let answer = resume_only(&k, &[]);
        assert_eq!(answer["code"], code, "{key}: {answer}");
        assert_eq!(event.exists(), turn_ended, "{key}");
        assert!(fs::read_to_string(&path).unwrap() == state, "{key}");
        assert_eq!(running(&k, "sous").len(), 1, "{key}");
    }
}

#[test]
fn a_ticket_for_a_cook_that_is_coming_back_waits_for_it() {
    let c = while_the_cook_comes_back(|c| {
        let s = c.k.call(&["status"]);
        let mut agents = s["agents"].as_array().unwrap().iter();
        let worker = agents.find(|a| a["name"] == "worker").unwrap();
        assert_eq!(worker["state"], "starting", "{worker}");
        c.k.call(&["ticket", "worker", "sent meanwhile"]);
    });
    let after = c.assert_back("with a ticket");
    let attempt = after["delivery"]["awaiting_release"].as_str().unwrap();
    c.k.call(&["start-delivery", attempt]);
    c.k.wait_up_to(30, |_| times_given(&c.k, "sent meanwhile") == 1);
}

#[test]
fn a_close_stops_the_cook_that_is_coming_back() {
    let mut pids = Vec::new();
    while_the_cook_comes_back(|c| {
        pids = running(&c.k, "worker");
        c.k.call(&["close"]);
    });
    wait_until_gone(&pids);
}

#[test]
fn a_suspend_stops_the_cook_that_is_coming_back() {
    let mut pids = Vec::new();
    let c = while_the_cook_comes_back(|c| {
        pids = running(&c.k, "worker");
        c.k.call(&["suspend"]);
    });
    c.k.wait_for_supervisor_exit();
    wait_until_gone(&pids);
    assert!(!c.k.instance().join("attempt.json").exists());
    assert_eq!(resume_only(&c.k, &[])["code"], "resumed");
    c.assert_back("after a suspend");
}

#[test]
fn a_cook_clocked_out_or_hired_again_while_it_comes_back_is_not_reported_missing() {
    for command in ["clock-out", "hire"] {
        let (mut pids, mut asked) = (Vec::new(), None);
        let c = while_the_cook_comes_back(|c| {
            pids = running(&c.k, "worker");
            // A hire answers only once the new cook has checked in.
            let mut c = c.k.command();
            c.args([command, "worker"]).stdout(Stdio::null());
            asked = Some(c.spawn().unwrap());
            wait_until_gone(&pids);
        });
        assert!(asked.unwrap().wait().unwrap().success(), "{command}");
        let after = c.k.wait(|_| !c.k.instance().join("attempt.json").exists());
        assert!(!told(&after, "could not bring back"), "{command}: {after}");
        let left = if command == "hire" { 1 } else { 0 };
        assert_eq!(running(&c.k, "worker").len(), left, "{command}");
    }
}

#[test]
fn a_cook_whose_login_changes_while_it_comes_back_stays_as_it_was_saved() {
    let mut pids = Vec::new();
    let c = while_the_cook_comes_back(|c| {
        pids = running(&c.k, "worker");
        let login = c.k.home.path().join(".claude");
        fs::create_dir_all(&login).unwrap();
        fs::write(login.join("signed-in-as"), "someone@else.example").unwrap();
    });
    let after =
        c.k.wait_up_to(30, |s| told(s, "could not bring back cook worker"));
    wait_until_gone(&pids);
    for key in ["session", "execution"] {
        let before = &agent(&c.before, "worker")[key];
        assert_eq!(&agent(&after, "worker")[key], before, "{key}");
    }
}

#[test]
fn a_hold_keeps_cooks_from_coming_back_until_it_is_lifted() {
    let c = Crashed::new();
    assert_eq!(resume_only(&c.k, &[])["code"], "resumed");
    c.k.call(&["hold", "a-stop"]);
    kill_hard(hosted(agent(&c.before, "worker")));
    assert_eq!(resume_only(&c.k, &[])["code"], "stopped");
    thread::sleep(Duration::from_secs(1));
    assert_eq!(running(&c.k, "worker"), Vec::<i32>::new());
    c.k.call(&["lift-hold", "a-stop"]);
    assert_eq!(resume_only(&c.k, &[])["code"], "already_running");
    c.assert_back("once lifted");
}

#[test]
fn a_scheduled_run_that_fell_due_waits_for_the_cook_that_is_coming_back() {
    let c = Crashed::new();
    kill_hard(hosted(agent(&c.before, "worker")));
    let file = c.k.instance().join("state.json");
    let mut state: Value = serde_json::from_slice(&c.state).unwrap();
    state["schedules"] = json!([{
        "name": "daily", "to": "worker", "when": {"every": 86400}, "text": "Daily job.",
        "next_run": 1000, "last_ticket": null, "last_skip": null, "failures": 0,
        "counted": null, "paused": null
    }]);
    fs::write(&file, state.to_string()).unwrap();
    let held = c.k.home.path().join("first-run-worker");
    fs::write(&held, "").unwrap();
    let answer = resume_only(&c.k, &[]);
    c.k.call(&["start-delivery", answer["attempt"].as_str().unwrap()]);
    thread::sleep(Duration::from_secs(1));
    let schedules = c.k.call(&["schedule", "ls"]);
    assert!(
        schedules["schedules"][0]["last_skip"].is_null(),
        "{schedules}"
    );
    fs::remove_file(held).unwrap();
    c.assert_back("with a run due");
    c.k.wait(|s| {
        let mut tickets = s["tickets"].as_array().unwrap().iter();
        tickets.any(|t| t["text"].as_str().unwrap().contains("Daily job."))
    });
}

#[test]
fn a_cook_that_exits_while_another_comes_back_is_noticed_as_soon_as_ever() {
    let k = Kitchen::new();
    k.open();
    for name in ["busy", "lost"] {
        k.call(&["hire", name]);
        k.wait(|s| agent(s, name)["ready"] == true);
    }
    k.call(&["ticket", "busy", "sleep=100 work"]);
    let before = k.wait(|s| agent(s, "busy")["ticket_prompt"].is_string());
    fs::write(k.home.path().join("first-run-lost"), "").unwrap();
    kill_hard(hosted(agent(&before, "lost")));
    assert_eq!(resume_only(&k, &[])["cooks"], json!(["lost"]));
    kill_hard(hosted(agent(&before, "busy")));
    k.wait_up_to(30, |s| s["tickets"][0]["status"] != "delivered");
    assert!(k.instance().join("attempt.json").exists(), "lost gave up");
}

#[test]
fn a_sous_whose_restart_was_cut_off_is_resumed_once() {
    let c = Crashed::new();
    let mut state: Value = serde_json::from_slice(&c.state).unwrap();
    state["agents"]["sous"]["restarting"] = json!(true);
    fs::write(c.k.instance().join("state.json"), state.to_string()).unwrap();
    assert_eq!(resume_only(&c.k, &[])["code"], "resumed");
    let after = c.assert_back("cut-off restart");
    assert!(agent(&after, "sous")["restarting"] != true, "{after}");
}

#[test]
fn a_ticket_nobody_took_still_waits_after_a_resume_that_was_cut_off() {
    let k = Kitchen::new();
    k.open();
    k.call(&["ticket", "sous", "sleep=60 in progress"]);
    k.wait(|s| agent(s, "sous")["prompt"].is_string());
    k.call(&["release", "sous"]);
    k.call(&["ticket", "sous", "never taken"]);
    let before = k.wait(|s| s["tickets"][1]["status"] == "delivering");
    kill_hard(before["supervisor_pid"].as_i64().unwrap());
    kill_hard(hosted(agent(&before, "sous")));
    let state = fs::read(k.instance().join("state.json")).unwrap();
    let c = Crashed { k, state, before };
    c.cut_off("sous saving");
    assert_eq!(resume_only(&c.k, &[])["code"], "resumed");
    let after = c.k.call(&["status", "--full"]);
    assert_eq!(after["tickets"][1]["standing"], "waiting", "{after}");
}

#[test]
fn a_cook_whose_ticket_was_taken_back_before_a_crash_goes_on_working() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
    k.call(&["ticket", "worker", "sleep=5 in progress"]);
    k.wait(|s| agent(s, "worker")["ticket_prompt"].is_string());
    k.call(&["release", "worker"]);
    k.call(&["ticket", "worker", "never taken"]);
    let before = k.wait(|s| s["tickets"][1]["status"] == "delivering");
    kill_hard(before["supervisor_pid"].as_i64().unwrap());
    let id = before["tickets"][1]["full_id"].as_str().unwrap();
    let execution = agent(&before, "worker")["execution"].as_str().unwrap();
    let post = k.instance().join("agents").join(execution);
    let post = post.join("mailbox").join(format!("{id}.json"));
    fs::rename(&post, post.with_extension("withdrawn")).unwrap();
    k.call(&["open", "--resume", "--detach"]);
    k.wait_up_to(30, |s| s["tickets"][1]["status"] == "completed");
    assert_eq!(times_given(&k, "never taken"), 1);
}

#[test]
fn a_cook_in_a_restart_of_its_own_is_not_started_twice() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    let first = k.wait(|s| agent(s, "worker")["ready"] == true);
    // Under a second supervisor the cook isn't its child, and takes a stop as a request.
    kill_hard(first["supervisor_pid"].as_i64().unwrap());
    k.call(&["open", "--resume", "--detach"]);
    let s = k.wait(|s| agent(s, "sous")["ready"] == true && agent(s, "worker")["ready"] == true);
    let slow = k.instance().join("slow-exit");
    fs::write(&slow, "until removed").unwrap();
    let execution = agent(&s, "worker")["execution"].as_str().unwrap();
    // As a session from before the delivery mod is, it has no mailbox, so kitchen restarts it.
    fs::remove_dir_all(k.instance().join("agents").join(execution).join("mailbox")).unwrap();
    k.wait(|s| agent(s, "worker")["restarting"] == true);
    let before = started(&k);
    kill_hard(hosted(agent(&s, "sous")));
    let held = k.home.path().join("first-run-sous");
    fs::write(&held, "").unwrap();
    let resuming = start_resume(&k, &[]);
    let start = Instant::now();
    while running(&k, "sous").is_empty() {
        assert!(start.elapsed() < Duration::from_secs(20), "no sous");
        thread::sleep(Duration::from_millis(30));
    }
    fs::remove_file(slow).unwrap();
    wait_until_gone(&[hosted(agent(&s, "worker")) as i32]);
    fs::remove_file(held).unwrap();
    assert_eq!(resume_answer(resuming)["code"], "resumed");
    let after = k.wait_up_to(30, |s| agent(s, "worker")["ready"] == true);
    let session = &agent(&s, "worker")["session"];
    assert_eq!(&agent(&after, "worker")["session"], session);
    thread::sleep(Duration::from_secs(2));
    assert_eq!(started(&k), before + 2, "one of the sous, one of the cook");
    assert_eq!(running(&k, "worker").len(), 1);
}

/// A crashed kitchen with a Codex cook, stopped too.
fn crashed_codex() -> (Crashed, codex_mock::Server) {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    k.call(&["hire", "sol", "--backend", "codex"]);
    let before = k.wait(|s| agent(s, "sol")["ready"] == true);
    kill_hard(before["supervisor_pid"].as_i64().unwrap());
    kill_hosted_agents(&before, &["sous", "sol"]);
    let state = fs::read(k.instance().join("state.json")).unwrap();
    (Crashed { k, state, before }, mock)
}

#[test]
fn a_codex_cook_whose_thread_cannot_reopen_is_kept_and_never_started_afresh() {
    let (c, mock) = crashed_codex();
    mock.reject(&["thread/resume"]);
    let asked = mock.requests().len();
    assert_eq!(resume_only(&c.k, &[])["code"], "resumed");
    let after =
        c.k.wait_up_to(30, |s| told(s, "could not bring back cook sol"));
    for key in ["session", "execution"] {
        assert_eq!(agent(&after, "sol")[key], agent(&c.before, "sol")[key]);
    }
    let asked = mock.requests().split_off(asked);
    assert!(asked.iter().all(|r| r["method"] != "thread/start"));
}

#[test]
fn a_codex_cook_whose_return_is_cut_off_never_has_two_processes() {
    let (c, _mock) = crashed_codex();
    c.cut_off("sol started");
    let start = Instant::now();
    while running(&c.k, "sol").is_empty() {
        assert!(start.elapsed() < Duration::from_secs(20), "no process");
        thread::sleep(Duration::from_millis(30));
    }
    let first = running(&c.k, "sol");
    assert_eq!(resume_only(&c.k, &[])["cooks"], json!(["sol"]));
    c.k.wait_up_to(30, |s| agent(s, "sol")["ready"] == true);
    let now = running(&c.k, "sol");
    assert!(now.len() == 1 && now != first, "{first:?}, then {now:?}");
}

#[test]
fn a_close_or_a_stopped_supervisor_ends_the_sous_that_was_starting() {
    let c = Crashed::new();
    c.cut_off("sous recorded");
    c.wait_for_running_sous();
    let pids = running(&c.k, "sous");
    c.k.call(&["close"]);
    wait_until_gone(&pids);

    let c = Crashed::new();
    fs::write(c.k.home.path().join("first-run"), "").unwrap();
    let resuming = start_resume(&c.k, &[]);
    c.wait_for_running_sous();
    let supervisor = c.k.call(&["status", "--full"])["supervisor_pid"].clone();
    unsafe { libc::kill(supervisor.as_i64().unwrap() as i32, libc::SIGTERM) };
    let out = resuming.wait_with_output().unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("was stopped before the sous checked in"),
        "{error}"
    );
    c.k.wait_for_supervisor_exit();
    c.assert_still_saved("a stopped supervisor");
}

#[test]
fn a_resume_whose_supervisor_is_killed_late_still_brings_the_sous_back() {
    let c = Crashed::new();
    let held = c.k.home.path().join("first-run");
    fs::write(&held, "").unwrap();
    let resuming = start_resume(&c.k, &[]);
    c.wait_for_running_sous();
    let supervisor = c.k.call(&["status", "--full"])["supervisor_pid"].clone();
    // Longer than a caller waits for one that gives no answer at all.
    thread::sleep(Duration::from_secs(21));
    // The caller started it, so it stays a zombie until that ends.
    unsafe { libc::kill(supervisor.as_i64().unwrap() as i32, libc::SIGKILL) };
    fs::remove_file(held).unwrap();
    let answer = resume_answer(resuming);
    assert_eq!(answer["code"], "resumed", "{answer}");
    c.assert_back("killed late");
}

fn start_over(k: &Kitchen, vars: &[(&str, &str)]) -> Value {
    resume_answer(start_recovery(k, "start-over", vars))
}
impl Crashed {
    /// The kitchen has one sous, on a conversation that isn't the saved one.
    fn assert_started_over(&self, when: &str) -> Value {
        let after = self.k.wait_up_to(60, |s| agent(s, "sous")["ready"] == true);
        assert_eq!(self.sous_running(), 1, "{when}");
        assert!(!self.k.home.path().join("two-sous").exists(), "{when}");
        assert!(!self.k.instance().join("attempt.json").exists(), "{when}");
        let sous = agent(&after, "sous");
        assert_ne!(sous["session"], agent(&self.before, "sous")["session"]);
        assert_eq!(sous["session"], sous["execution"], "{when}");
        after
    }
    fn lose_the_conversation(&self) {
        let sous = agent(&self.before, "sous");
        fs::remove_file(sous["transcript"].as_str().unwrap()).unwrap();
    }
}

#[test]
fn starting_over_keeps_the_old_record_and_the_waiting_work() {
    let c = Crashed::new();
    c.lose_the_conversation();
    let path = c.k.instance().join("state.json");
    let mut saved: Value = serde_json::from_slice(&c.state).unwrap();
    saved["agents"]["sous"]["last_observed_turn"] = json!("old-turn");
    fs::write(&path, saved.to_string()).unwrap();
    assert_eq!(resume_only(&c.k, &[])["code"], "conversation_missing");
    let answer = start_over(&c.k, &[]);
    assert_eq!(answer["code"], "started_over", "{answer}");
    let after = c.assert_started_over("started over");
    let old = agent(&c.before, "sous");
    let new = agent(&after, "sous");
    assert_eq!(answer["replaced"]["session"], old["session"]);
    assert_eq!(answer["replaced"]["transcript"], old["transcript"]);
    assert!(new["transcript"].is_string() && new["transcript"] != old["transcript"]);
    let archive = fs::read_to_string(c.k.instance().join("archive.jsonl")).unwrap();
    let archived: Value = serde_json::from_str(archive.trim()).unwrap();
    for field in ["name", "execution", "session", "transcript"] {
        assert_eq!(archived["agent"][field], old[field], "{field}");
    }
    // Nothing the old conversation said about itself is said of the new one.
    assert_eq!(new["last_observed_turn"], Value::Null);
    // The cook goes on, and the ticket the old sous was on is for a person to decide about.
    let (worker, was) = (agent(&after, "worker"), agent(&c.before, "worker"));
    assert_eq!(worker["execution"], was["execution"]);
    let ticket = |s: &Value, text: &str| {
        let mut tickets = s["tickets"].as_array().unwrap().iter();
        tickets.find(|t| t["text"] == text).unwrap().clone()
    };
    let cut_off = ticket(&after, "sleep=60 in progress");
    assert_eq!(cut_off["standing"], "uncertain");
    let listed = json!([{"ticket": cut_off["id"], "full_id": cut_off["full_id"], "cook": "sous"}]);
    assert_eq!(answer["uncertain"], listed);
    assert_eq!(ticket(&after, "still queued")["standing"], "waiting");
    // A second press changes nothing.
    let state = || fs::read(c.k.instance().join("state.json")).unwrap();
    let saved = state();
    assert_eq!(start_over(&c.k, &[])["code"], "already_running");
    assert!(state() == saved);
    assert_eq!(times_given(&c.k, "still queued"), 0);
    c.k.call(&["start-delivery", answer["attempt"].as_str().unwrap()]);
    c.k.wait(|s| ticket(s, "still queued")["standing"] == "finished");
    assert_eq!(times_given(&c.k, "still queued"), 1);
    assert_eq!(times_given(&c.k, "in progress"), 1);
    // From here on the new conversation is the one that comes back.
    let before = c.k.call(&["status", "--full"]);
    c.k.call(&["suspend"]);
    c.k.wait_for_supervisor_exit();
    assert_eq!(resume_only(&c.k, &[])["code"], "resumed");
    let back = c.k.wait(|s| agent(s, "sous")["ready"] == true);
    let session = &agent(&before, "sous")["session"];
    assert_eq!(&agent(&back, "sous")["session"], session);
}

/// The sous of each of these can't be resumed, and `start-over` is what every refusal names.
#[test]
fn a_lost_conversation_can_always_be_started_over() {
    let failed = json!({"account": "work", "model": "opus", "changes_model": true,
        "phase": "failed", "interrupted": false});
    type Edit = fn(&mut Value, &Value);
    let edits: [(&str, Edit); 5] = [
        ("no identity", |a, _| a["binding"]["who"] = Value::Null),
        ("no login", |a, _| {
            a.as_object_mut().unwrap().remove("binding");
        }),
        ("unfinished cutover", |a, plan| a["cutover"] = plan.clone()),
        ("unfinished move", |a, _| {
            (a["account"], a["moving"], a["carry"]) = (json!("work"), json!(true), json!(true));
            a["moving_from"] = json!({"account": null});
        }),
        // As a build that didn't record where the session ran left it.
        ("failed move", |a, _| {
            (a["account"], a["carry"]) = (json!("work"), json!(true));
        }),
    ];
    for (case, edit) in edits {
        let mut c = Crashed::new();
        c.lose_the_conversation();
        let path = c.k.instance().join("state.json");
        let mut saved: Value = serde_json::from_slice(&c.state).unwrap();
        edit(&mut saved["agents"]["sous"], &failed);
        c.state = saved.to_string().into_bytes();
        fs::write(&path, &c.state).unwrap();
        // One that fails leaves an unfinished change as it was, too.
        let exit_start = c.k.home.path().join("exit-start");
        fs::write(&exit_start, "").unwrap();
        assert_eq!(start_over(&c.k, &[])["code"], "start_timed_out", "{case}");
        c.assert_still_saved(case);
        fs::remove_file(exit_start).unwrap();
        let answer = start_over(&c.k, &[]);
        assert_eq!(answer["code"], "started_over", "{case}: {answer}");
        let after = c.assert_started_over(case);
        let sous = agent(&after, "sous");
        assert!(
            sous.get("cutover").is_none() && sous.get("carry").is_none(),
            "{sous}"
        );
        assert!(sous.get("account").is_none(), "{case}: {sous}");
        assert_eq!(sous["model"], agent(&c.before, "sous")["model"], "{case}");
    }
}

/// Kitchen doesn't save an API address, so it comes from the shell of whoever starts over.
#[test]
fn starting_over_takes_an_api_address_from_the_shell() {
    let mut c = Crashed::new();
    c.lose_the_conversation();
    let path = c.k.instance().join("state.json");
    let mut saved: Value = serde_json::from_slice(&c.state).unwrap();
    saved["agents"]["sous"]["binding"]["endpoint"] = json!(true);
    saved["own_login"]["endpoint"] = json!(true);
    c.state = saved.to_string().into_bytes();
    fs::write(&path, &c.state).unwrap();
    let answer = start_over(&c.k, &[]);
    assert_eq!(answer["code"], "binding_unknown", "{answer}");
    let text = answer["text"].as_str().unwrap();
    assert!(text.contains("Run kitchen start-over where"), "{text}");
    c.assert_still_saved("no address");
    let address = "https://gateway.example.com";
    let answer = start_over(&c.k, &[("ANTHROPIC_BASE_URL", address)]);
    assert_eq!(answer["code"], "started_over", "{answer}");
    let after = c.assert_started_over("with the address");
    let execution = agent(&after, "sous")["execution"].as_str().unwrap();
    let launched = c.k.instance().join("agents").join(execution);
    let env = fs::read(launched.join("launch-env.json")).unwrap();
    let env: Value = serde_json::from_slice(&env).unwrap();
    assert_eq!(env["ANTHROPIC_BASE_URL"], address);
}

/// Between turns, only the last turn it saved tells a lost conversation from none.
#[test]
fn an_idle_sous_whose_conversation_is_lost_is_not_replaced() {
    let k = Kitchen::new();
    k.open();
    let ticket = k.call(&["ticket", "sous", "one turn"])["ticket"].clone();
    let before = k.wait(|s| {
        let mut tickets = s["tickets"].as_array().unwrap().iter();
        let done = tickets.any(|t| t["id"] == ticket && t["standing"] == "finished");
        done && agent(s, "sous")["busy"] == false
    });
    let sous = agent(&before, "sous");
    assert!(sous["prompt"].is_null(), "{sous}");
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    fs::remove_file(sous["transcript"].as_str().unwrap()).unwrap();
    let count = started(&k);
    for open in [&["open", "--detach"][..], &["open", "--resume", "--detach"]] {
        let out = k.command().args(open).output().unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && error.contains("start-over"),
            "{error}"
        );
    }
    assert_eq!(started(&k), count);
    let after = k.call(&["status", "--full"]);
    assert_eq!(agent(&after, "sous")["session"], sous["session"]);
}

#[test]
fn a_start_over_that_cannot_keep_a_record_starts_nothing() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    let before = k.wait(|s| agent(s, "worker")["ready"] == true);
    kill_hosted_agents(&before, &["sous", "worker"]);
    k.wait(|s| agent(s, "sous")["ready"] == false && agent(s, "worker")["ready"] == false);
    let archive = k.instance().join("archive.jsonl");
    fs::create_dir(&archive).unwrap();
    let mut command = k.command();
    let out = command.arg("start-over").output().unwrap();
    assert!(!out.status.success());
    let count = started(&k);
    thread::sleep(Duration::from_secs(1));
    let after = k.call(&["status", "--full"]);
    assert_eq!(started(&k), count, "a cook was started");
    for name in ["sous", "worker"] {
        assert_eq!(
            agent(&after, name)["execution"],
            agent(&before, name)["execution"]
        );
    }
    fs::remove_dir(archive).unwrap();
    assert_eq!(start_over(&k, &[])["code"], "started_over");
    k.wait(|s| agent(s, "sous")["ready"] == true && agent(s, "worker")["ready"] == true);
}

#[test]
fn a_start_over_that_fails_changes_nothing() {
    let c = Crashed::new();
    let started = c.started();
    let refused = |code: &str| {
        let answer = start_over(&c.k, &[]);
        assert_eq!(answer["code"], code, "{answer}");
        c.assert_still_saved(code);
        assert_eq!(c.started(), started, "{code}: a sous was started");
    };
    let login = c.k.home.path().join(".claude");
    fs::create_dir_all(&login).unwrap();
    fs::write(login.join("signed-out"), "").unwrap();
    refused("not_signed_in");
    fs::remove_file(login.join("signed-out")).unwrap();
    fs::write(login.join("signed-in-as"), "someone@else.example").unwrap();
    refused("binding_mismatch");
    fs::remove_file(login.join("signed-in-as")).unwrap();
    c.k.call(&["hold", "a-stop"]);
    refused("stopped");
    c.k.call(&["lift-hold", "a-stop"]);
    let aside = c.k.home.path().join("aside");
    fs::rename(&c.k.cwd, &aside).unwrap();
    refused("folder_missing");
    fs::rename(&aside, &c.k.cwd).unwrap();
    for (file, vars) in [
        ("exit-start", &[][..]),
        ("first-run", &[("KITCHEN_TEST_RESUME_WAIT", "4")]),
    ] {
        let file = c.k.home.path().join(file);
        fs::write(&file, "").unwrap();
        let answer = start_over(&c.k, vars);
        assert_eq!(answer["code"], "start_timed_out", "{answer}");
        c.assert_still_saved(&file.display().to_string());
        fs::remove_file(file).unwrap();
    }
    assert!(!c.k.instance().join("archive.jsonl").exists());
    assert_eq!(resume_only(&c.k, &[])["code"], "resumed");
    c.assert_back("after every failed start-over");
}

/// Whichever command follows a start-over that was cut off gets the conversation it asks for.
#[test]
fn a_start_over_cut_off_at_any_point_is_never_finished_by_a_resume() {
    for point in ["written", "started", "recorded", "saving", "saved"] {
        for next in [
            &["resume-only"][..],
            &["open", "--resume", "--detach"],
            &["start-over"],
        ] {
            let when = format!("{point}, then {next:?}");
            let c = Crashed::new();
            c.cut_off_in("start-over", &format!("sous {point}"));
            let state = fs::read(c.k.instance().join("state.json")).unwrap();
            assert_eq!(state == c.state, point != "saved", "{when}");
            let answer = c.k.call(next);
            let started_over = next == ["start-over"] || point == "saved";
            if next == ["start-over"] && point == "saved" {
                // The new sous is up already, so this left the kitchen as it was: with nothing to
                // serve it.
                c.k.wait_for_supervisor_exit();
                c.k.call(&["open", "--resume", "--detach"]);
            }
            if started_over {
                c.assert_started_over(&when);
            } else {
                c.assert_back(&when);
            }
            let code = match next[0] {
                "open" => continue,
                _ if point == "saved" => "already_running",
                "start-over" => "started_over",
                _ => "resumed",
            };
            assert_eq!(answer["code"], code, "{when}: {answer}");
        }
    }
    // Nor does a start-over finish a resume.
    let c = Crashed::new();
    c.cut_off("sous recorded");
    assert_eq!(start_over(&c.k, &[])["code"], "started_over");
    c.assert_started_over("after a resume");
}

#[test]
fn a_start_over_and_a_resume_at_once_do_not_answer_for_each_other() {
    let c = Crashed::new();
    let held = c.k.home.path().join("first-run");
    fs::write(&held, "").unwrap();
    let starting = start_recovery(&c.k, "start-over", &[]);
    c.wait_for_running_sous();
    assert_eq!(resume_only(&c.k, &[])["code"], "busy");
    assert_eq!(start_over(&c.k, &[])["code"], "starting");
    fs::remove_file(held).unwrap();
    assert_eq!(resume_answer(starting)["code"], "started_over");
    c.assert_started_over("both at once");
}

#[test]
fn a_start_over_leaves_a_running_sous_alone() {
    let k = Kitchen::new();
    k.open();
    let before = k.call(&["status", "--full"]);
    let path = k.instance().join("state.json");
    kill_hard(before["supervisor_pid"].as_i64().unwrap());
    let state = fs::read(&path).unwrap();
    let answer = start_over(&k, &[]);
    assert_eq!(answer["code"], "already_running", "{answer}");
    k.wait_for_supervisor_exit();
    assert!(fs::read(&path).unwrap() == state);
    assert_eq!(resume_only(&k, &[])["code"], "already_running");
    let after = k.call(&["status", "--full"]);
    for field in ["execution", "session"] {
        assert_eq!(agent(&after, "sous")[field], agent(&before, "sous")[field]);
    }
}

#[test]
fn an_open_never_replaces_a_saved_conversation() {
    let c = Crashed::new();
    let started = c.started();
    let error = c.refused(&["open", "--detach"]);
    for command in ["kitchen open --resume", "kitchen start-over"] {
        assert!(error.contains(command), "{error}");
    }
    c.assert_still_saved("a plain open");
    assert_eq!(c.started(), started);
    // One that can't be resumed is kept too, and its stopped cook isn't started without it.
    kill_hard(hosted(agent(&c.before, "worker")));
    c.lose_the_conversation();
    let error = c.refused(&["open", "--resume", "--detach"]);
    assert!(error.contains("kitchen start-over"), "{error}");
    assert_eq!(c.started(), started);
    let after = c.k.call(&["status", "--full"]);
    let session = &agent(&c.before, "sous")["session"];
    assert_eq!(&agent(&after, "sous")["session"], session);
}

/// Before its first turn an agent has no conversation to lose.
#[test]
fn an_agent_that_never_had_a_turn_begins_one_when_it_is_opened_again() {
    for reopen in [&["open", "--detach"][..], &["open", "--resume", "--detach"]] {
        let k = Kitchen::new();
        k.open();
        k.call(&["hire", "worker"]);
        let before = k.wait(|s| agent(s, "worker")["ready"] == true);
        kill_hard(before["supervisor_pid"].as_i64().unwrap());
        kill_hosted_agents(&before, &["sous", "worker"]);
        let path = k.instance().join("state.json");
        let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        for name in ["sous", "worker"] {
            forget_turns(&mut saved["agents"][name]);
        }
        fs::write(&path, saved.to_string()).unwrap();
        k.call(reopen);
        let resumes = reopen.contains(&"--resume");
        let after = k.wait(|s| {
            agent(s, "sous")["ready"] == true && (!resumes || agent(s, "worker")["ready"] == true)
        });
        let sous = agent(&after, "sous");
        assert_ne!(sous["execution"], agent(&before, "sous")["execution"]);
        assert_eq!(sous["session"], sous["execution"]);
    }
}

/// Runs `kitchen resume-only` while its sous is held before the check-in, does `meanwhile`, and
/// returns the answer.
fn resume_only_while(c: &Crashed, meanwhile: impl FnOnce()) -> Value {
    let held = c.k.home.path().join("first-run");
    fs::write(&held, "").unwrap();
    let resuming = start_resume(&c.k, &[]);
    c.wait_for_running_sous();
    meanwhile();
    let _ = fs::remove_file(&held);
    resume_answer(resuming)
}

#[test]
fn a_stop_or_another_login_while_the_sous_starts_undoes_the_resume() {
    let c = Crashed::new();
    let hold = || drop(c.k.call(&["hold", "a-stop"]));
    let answer = resume_only_while(&c, hold);
    assert_eq!(answer["code"], "stopped", "{answer}");
    c.assert_still_saved("held");
    c.k.call(&["lift-hold", "a-stop"]);
    let login = c.k.home.path().join(".claude");
    fs::create_dir_all(&login).unwrap();
    let signed_in = login.join("signed-in-as");
    let answer = resume_only_while(&c, || {
        fs::write(&signed_in, "someone@else.example").unwrap()
    });
    assert_eq!(answer["code"], "binding_mismatch", "{answer}");
    c.assert_still_saved("another login");
    fs::remove_file(signed_in).unwrap();
    // Meanwhile it can be followed, and nothing that would be lost is taken on.
    let answer = resume_only_while(&c, || {
        let following = resume_only(&c.k, &[]);
        assert_eq!(following["code"], "starting", "{following}");
        assert!(following["attempt"].is_string(), "{following}");
        let error = c.refused(&["ticket", "worker", "new"]);
        assert!(error.contains("being brought back"), "{error}");
        c.k.call(&["suspend"]);
    });
    assert_eq!(answer["code"], "suspended", "{answer}");
    c.k.wait_for_supervisor_exit();
    assert_eq!(c.sous_running(), 0);
    // A stopped kitchen comes back the same way.
    assert_eq!(resume_only(&c.k, &[])["code"], "resumed");
    c.assert_back("after a suspend");
}

#[test]
fn nothing_starts_until_the_last_attempt_has_exited() {
    let c = Crashed::new();
    c.cut_off("sous recorded");
    c.wait_for_sous_that_is_up();
    c.k.call(&["hold", "a-stop"]);
    let slow = c.k.instance().join("slow-exit");
    fs::write(&slow, "until removed").unwrap();
    fs::write(c.k.instance().join("unkillable"), "").unwrap();
    let answer = resume_only(&c.k, &[]);
    assert_eq!(answer["code"], "still_exiting", "{answer}");
    c.k.call(&["lift-hold", "a-stop"]);
    let error = c.refused(&["open", "--detach"]);
    assert!(error.contains("supervisor"), "{error}");
    assert_eq!(resume_only(&c.k, &[])["code"], "still_exiting");
    assert_eq!(c.sous_running(), 1);
    fs::remove_file(slow).unwrap();
    let start = Instant::now();
    while c.sous_running() > 0 {
        assert!(start.elapsed() < Duration::from_secs(30));
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(resume_only(&c.k, &[])["code"], "resumed");
    c.assert_back("once it had exited");
}

#[test]
fn resume_only_takes_back_a_sous_that_outlived_its_supervisor() {
    let k = Kitchen::new();
    k.open();
    let before = k.call(&["status", "--full"]);
    k.call(&["hold", "keep"]);
    k.call(&["ticket", "sous", "waits for the release"]);
    k.call(&["lift-hold", "keep"]);
    k.wait(|s| s["tickets"][0]["standing"] == "finished");
    kill_hard(before["supervisor_pid"].as_i64().unwrap());
    let answer = resume_only(&k, &[]);
    assert_eq!(answer["code"], "already_running", "{answer}");
    let after = k.call(&["status", "--full"]);
    assert_ne!(after["supervisor_pid"], before["supervisor_pid"]);
    let execution = &agent(&before, "sous")["execution"];
    assert_eq!(&agent(&after, "sous")["execution"], execution);
    let attempt = answer["attempt"].as_str().unwrap();
    assert_eq!(after["delivery"]["awaiting_release"], attempt);
}

#[test]
fn ten_resumes_at_once_start_one_sous() {
    let c = Crashed::new();
    let started = c.started();
    // Threads would each get a socket folder of their own, so these are only processes.
    let all: Vec<_> = (0..10).map(|_| start_resume(&c.k, &[])).collect();
    let answers: Vec<_> = all.into_iter().map(resume_answer).collect();
    for answer in &answers {
        let code = answer["code"].as_str().unwrap();
        let known = ["resumed", "starting", "already_running"].contains(&code);
        assert!(known, "{answer}");
    }
    assert!(
        answers.iter().any(|a| a["code"] == "resumed"),
        "{answers:?}"
    );
    c.assert_back("ten at once");
    assert_eq!(c.started(), started + 1);
}

#[test]
fn a_resumed_kitchen_whose_supervisor_dies_before_the_release_delivers_once_after_the_next() {
    let c = Crashed::new();
    let first = resume_only(&c.k, &[]);
    let status = c.assert_back("resumed");
    kill_hard(status["supervisor_pid"].as_i64().unwrap());
    let second = resume_only(&c.k, &[]);
    assert_eq!(second["code"], "already_running", "{second}");
    let late =
        c.k.call(&["start-delivery", first["attempt"].as_str().unwrap()]);
    assert_eq!(late["code"], "unknown_attempt");
    thread::sleep(Duration::from_millis(500));
    assert_eq!(times_given(&c.k, "still queued"), 0);
    for _ in 0..2 {
        c.k.call(&["start-delivery", second["attempt"].as_str().unwrap()]);
    }
    let start = Instant::now();
    while times_given(&c.k, "still queued") == 0 {
        assert!(start.elapsed() < Duration::from_secs(20));
        thread::sleep(Duration::from_millis(50));
    }
    thread::sleep(Duration::from_millis(500));
    assert_eq!(times_given(&c.k, "still queued"), 1);
}

#[test]
fn what_a_running_cook_finishes_during_a_failed_resume_is_reported_after_the_next_start() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
    k.call(&["ticket", "worker", "sleep=6 long work"]);
    let before = k.wait(|s| agent(s, "worker")["ticket_prompt"].is_string());
    kill_hard(before["supervisor_pid"].as_i64().unwrap());
    kill_hard(hosted(agent(&before, "sous")));
    let state = fs::read(k.instance().join("state.json")).unwrap();
    let held = k.home.path().join("first-run");
    fs::write(&held, "").unwrap();
    let answer = resume_only(&k, &[("KITCHEN_TEST_RESUME_WAIT", "9")]);
    assert_eq!(answer["code"], "start_timed_out", "{answer}");
    assert!(fs::read(k.instance().join("state.json")).unwrap() == state);
    fs::remove_file(held).unwrap();
    assert_eq!(resume_only(&k, &[])["code"], "resumed");
    let after = k.wait(|s| !s["reports"].as_array().unwrap().is_empty());
    assert_eq!(after["reports"][0]["outcome"], "completed", "{after}");
    assert_eq!(after["tickets"][0]["standing"], "finished", "{after}");
}

#[test]
fn stopped_cooks_follow_the_sous_and_one_that_cannot_keeps_its_record_and_tickets() {
    let k = Kitchen::new();
    let _mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    for (name, backend) in [("eng", "claude"), ("lost", "claude"), ("sol", "codex")] {
        k.call(&["hire", name, "--backend", backend]);
        k.wait(|s| agent(s, name)["ready"] == true);
    }
    k.call(&["hold", "keep"]);
    k.call(&["ticket", "lost", "still waiting"]);
    let before = k.call(&["status", "--full"]);
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    k.call(&["lift-hold", "keep"]);
    fs::remove_file(agent(&before, "lost")["transcript"].as_str().unwrap()).unwrap();
    let answer = resume_only(&k, &[]);
    assert_eq!(answer["code"], "resumed", "{answer}");
    assert_eq!(answer["cooks"], json!(["eng", "lost", "sol"]));
    // Three starts, one after another.
    let after = k.wait_up_to(60, |s| {
        let told = |r: &Value| {
            r["text"]
                .as_str()
                .unwrap()
                .contains("could not bring back cook lost")
        };
        agent(s, "eng")["ready"] == true
            && agent(s, "sol")["ready"] == true
            && s["reports"].as_array().unwrap().iter().any(told)
    });
    for name in ["eng", "sol"] {
        assert_eq!(
            agent(&after, name)["session"],
            agent(&before, name)["session"]
        );
        assert_ne!(
            agent(&after, name)["execution"],
            agent(&before, name)["execution"]
        );
    }
    for key in ["session", "execution", "transcript"] {
        assert_eq!(
            agent(&after, "lost")[key],
            agent(&before, "lost")[key],
            "{key}"
        );
    }
    assert_eq!(after["tickets"][0]["standing"], "waiting", "{after}");
    assert_eq!(after["tickets"][0]["status"], "queued", "{after}");
    assert!(!k.instance().join("attempt.json").exists());
}

#[test]
fn a_resume_only_from_an_agents_shell_uses_the_saved_login_and_none_of_that_shells() {
    let c = Crashed::new();
    let other = c.k.home.path().join("other-login");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("signed-in-as"), "someone@else.example").unwrap();
    let answer = resume_only(
        &c.k,
        &[
            ("CLAUDE_CONFIG_DIR", other.to_str().unwrap()),
            ("ANTHROPIC_API_KEY", "a-key"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "a-token"),
            ("PROFILE_SENTINEL", "from-the-shell"),
        ],
    );
    assert_eq!(answer["code"], "resumed", "{answer}");
    let after = c.assert_back("another shell");
    let execution = agent(&after, "sous")["execution"].as_str().unwrap();
    let env =
        c.k.instance()
            .join("agents")
            .join(execution)
            .join("launch-env.json");
    let env: Value = serde_json::from_slice(&fs::read(env).unwrap()).unwrap();
    for name in [
        "CLAUDE_CONFIG_DIR",
        "ANTHROPIC_API_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "PROFILE_SENTINEL",
    ] {
        assert_eq!(env[name], Value::Null, "{name}");
    }
}

#[test]
fn child_session_markers_do_not_reach_launched_agents() {
    let k = Kitchen::new();
    let output = k
        .command()
        .env("CLAUDE_CODE_CHILD_SESSION", "1")
        .env("CLAUDE_CODE_PARENT_SESSION_ID", "parent")
        .env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "1234")
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let state = k.wait(|s| agent(s, "sous")["ready"] == true);
    let path = k
        .instance()
        .join("agents")
        .join(agent(&state, "sous")["execution"].as_str().unwrap())
        .join("launch-env.json");
    let vars: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert!(vars["CLAUDE_CODE_CHILD_SESSION"].is_null());
    assert!(vars["CLAUDE_CODE_PARENT_SESSION_ID"].is_null());
    assert_eq!(vars["CLAUDE_CODE_MAX_OUTPUT_TOKENS"], "1234");
}

#[test]
fn agents_do_not_inherit_the_opening_terminals_rex_variables() {
    let k = Kitchen::new();
    let from_rex = |command: &mut Command| {
        for var in ["REX_SERVER", "REX_BLOCK", "REX_BIN_DIR", "OSC7577_TOKEN"] {
            command.env(var, "from-the-opening-pane");
        }
        command
            .env("TERM_PROGRAM", "rex")
            .env("TERM_PROGRAM_VERSION", "1.0.1");
    };
    let inherited = |state: &Value, name: &str| {
        let execution = agent(state, name)["execution"].as_str().unwrap();
        let path = k
            .instance()
            .join(format!("agents/{execution}/launch-env.json"));
        let vars: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        vars["rex"].clone()
    };
    let mut open = k.command();
    from_rex(&mut open);
    assert!(
        open.args(["open", "--detach"])
            .output()
            .unwrap()
            .status
            .success()
    );
    k.wait(|s| agent(s, "sous")["ready"] == true);
    k.call(&["hire", "eng"]);
    let state = k.wait(|s| agent(s, "eng")["ready"] == true);
    assert_eq!(inherited(&state, "sous"), json!([]));
    assert_eq!(inherited(&state, "eng"), json!([]));
    // A supervisor started with them some other way, as by an older kitchen, drops them itself.
    let pid = k.call(&["status", "--full"])["supervisor_pid"]
        .as_i64()
        .unwrap() as i32;
    unsafe { libc::kill(pid, libc::SIGTERM) };
    while unsafe { libc::kill(pid, 0) } == 0 {
        thread::sleep(Duration::from_millis(20));
    }
    let mut supervisor = k.command();
    from_rex(&mut supervisor);
    supervisor
        .arg("supervisor")
        .env("KITCHEN_INSTANCE", k.instance())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _supervisor = StandIn(supervisor.spawn().unwrap());
    let socket = runtime::socket_path(&k.instance(), "control.sock").unwrap();
    while !socket.exists() {
        thread::sleep(Duration::from_millis(20));
    }
    k.call(&["hire", "qa"]);
    let state = k.wait(|s| agent(s, "qa")["ready"] == true);
    assert_eq!(inherited(&state, "qa"), json!([]));
}

#[test]
fn the_codex_daemon_does_not_inherit_the_opening_agents_identity() {
    let k = Kitchen::new();
    let bin = k.home.path().join("fake-codex");
    fs::create_dir(&bin).unwrap();
    let codex = bin.join("codex");
    release::write_executable(&codex, b"#!/bin/sh\nenv > \"$0.env\"\nexit 1\n", "755");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let from_sous = |command: &mut Command| {
        for var in ["AGENT", "EXECUTION", "NAME", "WIKI", "NOTES"] {
            command.env(format!("KITCHEN_{var}"), "the-opening-sous");
        }
        command.env("PATH", &path).env(
            "KITCHEN_TEST_CODEX_SOCKET",
            k.home.path().join("codex.sock"),
        );
    };
    let daemon_env = |cook: &str| {
        let _ = fs::remove_file(bin.join("codex.env"));
        let mut hire = k.command();
        from_sous(&mut hire);
        hire.args(["hire", cook, "--backend", "codex"])
            .output()
            .unwrap();
        let env = fs::read_to_string(bin.join("codex.env")).unwrap();
        let mut names: Vec<_> = env
            .lines()
            .filter(|line| line.starts_with("KITCHEN_") && !line.starts_with("KITCHEN_TEST_"))
            .map(|line| line.split('=').next().unwrap().to_owned())
            .collect();
        names.sort();
        names
    };
    let mut open = k.command();
    from_sous(&mut open);
    assert!(
        open.args(["open", "--detach"])
            .output()
            .unwrap()
            .status
            .success()
    );
    k.wait(|s| agent(s, "sous")["ready"] == true);
    let kept = ["KITCHEN_HOME", "KITCHEN_RUNTIME_DIR"];
    assert_eq!(daemon_env("first"), kept);
    // A supervisor started with them some other way drops them itself.
    let pid = k.call(&["status", "--full"])["supervisor_pid"]
        .as_i64()
        .unwrap() as i32;
    unsafe { libc::kill(pid, libc::SIGTERM) };
    while unsafe { libc::kill(pid, 0) } == 0 {
        thread::sleep(Duration::from_millis(20));
    }
    let mut supervisor = k.command();
    from_sous(&mut supervisor);
    supervisor
        .arg("supervisor")
        .env("KITCHEN_INSTANCE", k.instance())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _supervisor = StandIn(supervisor.spawn().unwrap());
    let socket = runtime::socket_path(&k.instance(), "control.sock").unwrap();
    while !socket.exists() {
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(daemon_env("second"), kept);
}

#[test]
fn clear_manual_reports_compact_status_and_project_memory() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker", "--role", "qa"]);
    let state = k.wait(|s| agent(s, "worker")["ready"] == true);
    k.send(agent(&state, "worker"), "CLEAR");
    let state = k.wait(|s| {
        agent(s, "worker")["session"] != agent(s, "worker")["execution"]
            && agent(s, "worker")["ready"] == true
    });
    k.send(agent(&state, "worker"), "manual head-chef turn");
    let state = k.wait(|s| !s["reports"].as_array().unwrap().is_empty());
    assert!(state["reports"][0]["ticket"].is_null());
    let id = k.call(&["ticket", "worker", "after clear"])["ticket"].clone();
    assert_eq!(id.as_str().unwrap().len(), 8);
    k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == id)
    });
    let compact = k.call(&["status"]);
    assert!(compact.get("tickets").is_none() && compact.get("reports").is_none());
    assert!(compact["agents"][0].get("state").is_some());
    let full = k.call(&["status", "--full"]);
    let wiki = PathBuf::from(full["wiki"].as_str().unwrap());
    let notes = PathBuf::from(full["notes"].as_str().unwrap());
    fs::write(wiki.join("keep.md"), "keep").unwrap();
    fs::write(notes.join("discard.md"), "discard").unwrap();
    // Close deletes the kitchen folder, notes included, and keeps the project wiki.
    let home = close_keeping_record(&k);
    assert_eq!(fs::read_to_string(wiki.join("keep.md")).unwrap(), "keep");
    assert!(!notes.exists());
    // An earlier kitchen kept its wiki inside its folder; close moves it out before deleting.
    let old_wiki = home.join("wiki");
    fs::rename(&wiki, &old_wiki).unwrap();
    k.call(&["close"]);
    assert!(!home.exists());
    assert_eq!(fs::read_to_string(wiki.join("keep.md")).unwrap(), "keep");
    // Opening a kitchen that still keeps its wiki inside moves it out and links the old path.
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("project.json"),
        json!({"name":"plain folder","cwd":fs::canonicalize(&k.cwd).unwrap()}).to_string(),
    )
    .unwrap();
    fs::rename(&wiki, &old_wiki).unwrap();
    // Its roles are listed before the open moves the wiki.
    fs::create_dir_all(old_wiki.join("roles")).unwrap();
    fs::write(
        old_wiki.join("roles/old.md"),
        "+++\ndescription = \"Old.\"\n+++\n",
    )
    .unwrap();
    assert_eq!(k.call(&["roles"])["custom"][0]["name"], "old");
    k.open();
    assert_eq!(
        fs::read_to_string(old_wiki.join("keep.md")).unwrap(),
        "keep"
    );
    assert!(wiki.join("keep.md").exists());
    let error = k
        .command()
        .args(["ticket", "nobody", "task"])
        .output()
        .unwrap();
    let error = String::from_utf8(error.stderr).unwrap();
    assert!(error.contains("available:") && error.contains("kitchen hire"));
}

#[test]
fn role_catalog_is_installed_and_listed_for_the_sous() {
    let k = Kitchen::new();
    let catalog = k.call(&["roles", "--json"]);
    assert_eq!(catalog["specVersion"], "0.9");
    let entries = catalog["entries"].as_array().unwrap();
    let expected = [
        (
            "urn:air:plow.co:kitchen.eng:role",
            "eng",
            "Use when a ticket requires implementation or technical research; not for read-only review or behavior verification.",
        ),
        (
            "urn:air:plow.co:kitchen.reviewer:role",
            "reviewer",
            "Use for read-only review of specs, and of code as the kitchen's review guidance directs; not for editing or implementing fixes.",
        ),
        (
            "urn:air:plow.co:kitchen.qa:role",
            "qa",
            "Use when requirements need independent testing or reproduction; not for implementation or code review.",
        ),
        (
            "urn:air:plow.co:kitchen._default:role",
            "_default",
            "Use when work needs no engineering, review, or QA specialization; not for tasks covered by those roles.",
        ),
        (
            "urn:air:plow.co:kitchen.bare:role",
            "bare",
            "Use when a strong model needs only how to work with the sous, without working-style advice; not when a specialized role fits.",
        ),
    ];
    assert_eq!(entries.len(), expected.len());
    for (entry, (identifier, name, description)) in entries.iter().zip(expected) {
        assert_eq!(entry["identifier"], identifier);
        assert_eq!(entry["displayName"], name);
        assert_eq!(entry["description"], description);
        assert_eq!(entry["type"], "text/markdown");
        assert!(entry.get("data").is_some() && entry.get("url").is_none());
    }

    k.open();
    let plugin = k.instance().join("plugin");
    let installed: Value =
        serde_json::from_slice(&fs::read(plugin.join("ai-catalog.json")).unwrap()).unwrap();
    assert_eq!(installed, catalog);
    let sous = fs::read_to_string(plugin.join("roles/sous.md")).unwrap();
    for (_, name, description) in expected {
        assert!(sous.contains(&format!("- `{name}`: {description}")));
    }
    let core = fs::read_to_string(plugin.join("roles/cook.md")).unwrap();
    let advice = "Investigate before fixing";
    assert!(!core.contains(advice));
    for name in ["eng", "reviewer", "qa", "_default"] {
        let prompt = fs::read_to_string(plugin.join(format!("roles/{name}.md"))).unwrap();
        assert!(
            prompt.starts_with(&core) && prompt.contains(advice),
            "{name}"
        );
    }
}

#[test]
fn custom_roles_are_the_core_plus_their_file_and_a_bad_file_refuses_only_its_role() {
    let k = Kitchen::new();
    let builtin = ["eng", "reviewer", "qa", "_default", "bare"];
    assert_eq!(k.call(&["roles"])["roles"], json!(builtin));
    let role = |description: &str, body: &str| {
        format!("+++\ndescription = \"{description}\"\n+++\n{body}")
    };
    // A role file written before roles had frontmatter is refused, but the sous still starts.
    let global = fs::canonicalize(k.home.path()).unwrap().join("roles");
    fs::create_dir_all(&global).unwrap();
    // CRLF frontmatter ends at its own +++ line, not at a later LF one in the body.
    let crlf = role("Shared.", "Shared.\n").replace('\n', "\r\n") + "+++\n";
    fs::write(global.join("shared.md"), crlf).unwrap();
    fs::write(global.join("mine.md"), role("Mine.", "Global.\n")).unwrap();
    let expert = global.join("rust-expert.md");
    fs::write(&expert, "# Expert: Rust (kitchen)\n\nPrefer small diffs.\n").unwrap();
    let reason =
        "it has no +++ frontmatter; start it with +++, a description = \"...\" line, and +++";
    let missing = format!("role file {}: {reason}", expert.display());
    k.open();
    let roles = k.instance().join("plugin/roles");
    // The sous's own prompt lists only the built-in roles.
    let sous = fs::read_to_string(roles.join("sous.md")).unwrap();
    assert!(
        sous.contains("- `bare`: ") && !sous.contains("`shared`"),
        "{sous}"
    );

    let wiki = PathBuf::from(k.call(&["status", "--full"])["wiki"].as_str().unwrap());
    let kitchen = wiki.join("roles");
    fs::create_dir_all(&kitchen).unwrap();
    fs::write(kitchen.join("mine.md"), role("Mine.", "Kitchen.\n")).unwrap();
    let listed = k.call(&["roles"]);
    assert_eq!(
        listed["roles"],
        json!([&builtin[..], &["mine", "shared"]].concat())
    );
    assert_eq!(
        listed["custom"],
        json!([
            {"name": "mine", "source": "kitchen", "file": kitchen.join("mine.md")},
            {"name": "shared", "source": "global", "file": global.join("shared.md")},
        ])
    );
    let errors = json!([{"file": expert, "error": reason}]);
    assert_eq!(listed["errors"], errors);
    assert_eq!(k.call(&["roles", "--json"])["errors"], errors);
    // A kitchen id needs no working folder.
    let id = k.call(&["ls"])["kitchens"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    fs::create_dir(k.home.path().join("gone")).unwrap();
    let script = format!("cd gone && rmdir ../gone && exec \"$0\" roles --kitchen-id {id}");
    let mut sh = k.command_with(Path::new("/bin/sh"));
    sh.current_dir(k.home.path())
        .args(["-c", &script, env!("CARGO_BIN_EXE_kitchen")]);
    let by_id: Value = serde_json::from_slice(&sh.output().unwrap().stdout).unwrap();
    assert_eq!(by_id["custom"], listed["custom"]);

    let prompt = |role: &str| fs::read_to_string(roles.join(format!("{role}.md"))).unwrap();
    k.call(&["hire", "lean", "--role", "bare"]);
    k.call(&["hire", "custom", "--role", "mine"]);
    k.wait(|s| agent(s, "lean")["ready"] == true && agent(s, "custom")["ready"] == true);
    assert_eq!(prompt("bare"), format!("{}\n", prompt("cook")));
    assert_eq!(prompt("mine"), format!("{}\nKitchen.\n", prompt("cook")));

    let refused = |role: &str, expected: &str| {
        let out = k
            .command()
            .args(["hire", "x", "--role", role])
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && error.contains(expected), "{error}");
    };
    refused("sous", "the sous role is the kitchen's own");
    refused(
        "nope",
        "unknown role: nope; run kitchen roles to see available roles",
    );
    refused(
        "rust-expert",
        &format!("role rust-expert is unusable: {missing}"),
    );
    fs::write(kitchen.join("review-x.md"), role("Taken.", "")).unwrap();
    refused("review-x", "review-x is a kitchen role name");
    // On a case-insensitive disk too, hiring uses the file that kitchen roles lists.
    fs::write(kitchen.join("Shared.md"), role("Upper.", "Upper.\n")).unwrap();
    k.call(&["hire", "both", "--role", "shared"]);
    assert!(!prompt("shared").contains("Upper."));
    // A roles path that isn't a folder breaks no other role's hire.
    fs::remove_dir_all(&kitchen).unwrap();
    fs::write(&kitchen, "not a folder").unwrap();
    k.call(&["hire", "plain", "--role", "eng"]);
    k.call(&["hire", "global", "--role", "shared"]);
    let not_folder = json!({"file": kitchen, "error": "not a folder"});
    assert_eq!(k.call(&["roles"])["errors"], json!([not_folder, errors[0]]));
}

#[test]
fn agent_routes_by_instance_from_subfolder_and_custom_cwd() {
    let k = Kitchen::new();
    let opened = k
        .command()
        .env("KITCHEN_HOME", "..")
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(opened.status.success());
    k.wait(|s| agent(s, "sous")["ready"] == true);
    let sub = k.cwd.join("sub");
    let other = k.home.path().join("elsewhere/deep");
    fs::create_dir(&sub).unwrap();
    fs::create_dir_all(&other).unwrap();
    k.call(&["hire", "worker", "--cwd", other.to_str().unwrap()]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
    for cwd in [&sub, &other] {
        let out = k
            .command()
            .env("KITCHEN_INSTANCE", k.instance())
            .current_dir(cwd)
            .args(["status", "--full"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let status: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            agent(&status, "worker")["cwd"],
            fs::canonicalize(&other).unwrap().to_str().unwrap()
        );
    }
    let id = k.call(&["ticket", "worker", "CHECK_ROUTING"])["ticket"].clone();
    k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == id)
    });
    let exec = k.call(&["status", "--full"]);
    let path = k
        .instance()
        .join("agents")
        .join(agent(&exec, "worker")["execution"].as_str().unwrap());
    assert!(path.join("routing-ok").exists());
}

#[test]
fn peer_acceptance_completes_without_report_and_reply_is_a_ticket() {
    let k = Kitchen::new();
    k.open();
    let other = k.home.path().join("peer");
    fs::create_dir(&other).unwrap();
    assert!(
        k.command()
            .current_dir(&other)
            .args(["open", "--detach"])
            .status()
            .unwrap()
            .success()
    );
    let id =
        k.call(&["ticket", "sous", "peer work sleep=1", "--kitchen", "peer"])["ticket"].clone();
    let start = Instant::now();
    loop {
        let state = k.call(&["status", "--full", "--kitchen", "peer"]);
        if state["tickets"][0]["status"] == "completed" {
            assert_eq!(state["tickets"][0]["id"], id);
            assert_eq!(agent(&state, "sous")["busy"], true);
            assert!(agent(&state, "sous")["active"].is_null());
            break;
        }
        assert!(
            start.elapsed() < Duration::from_millis(800),
            "not completed on acceptance: {state}"
        );
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(1200));
    assert_eq!(k.call(&["reports"])["reports"], json!([]));
    assert_eq!(
        k.call(&["reports", "--kitchen", "peer"])["reports"],
        json!([])
    );
    let peer = fs::read_dir(k.home.path().join("kitchens"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            fs::read_to_string(p.join("project.json"))
                .unwrap()
                .contains("peer")
        })
        .unwrap();
    let sub = other.join("sub");
    fs::create_dir(&sub).unwrap();
    let out = k
        .command()
        .env("KITCHEN_INSTANCE", peer)
        .current_dir(sub)
        .args([
            "ticket",
            "sous",
            "PEER_REPLY",
            "--kitchen",
            "plain folder",
            "--reply-to",
            id.as_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = k.wait(|s| {
        s["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["text"] == "PEER_REPLY" && t["status"] == "completed")
    });
    assert_eq!(state["reports"], json!([]));
    assert_eq!(state["tickets"][0]["reply_to"], id);
    // The kitchen that answered knows its answer arrived.
    let answered = k.call(&["status", "--full", "--kitchen", "peer"]);
    let answered = &answered["tickets"][0];
    assert_eq!(answered["attempts"][0]["reply"], "taken", "{answered}");
    assert_eq!(answered["standing"], "finished");
    let received = fs::read_to_string(
        Path::new(state["notes"].as_str().unwrap())
            .parent()
            .unwrap()
            .join("agents")
            .join(agent(&state, "sous")["execution"].as_str().unwrap())
            .join("received.jsonl"),
    )
    .unwrap();
    let frame: Value = serde_json::from_str(
        received
            .lines()
            .find(|line| line.contains("PEER_REPLY"))
            .unwrap(),
    )
    .unwrap();
    let text = frame["text"].as_str().unwrap();
    assert!(text.contains("Answer to your ticket"));
    assert!(!text.contains("Reply when ready"));
}

#[test]
fn shell_tickets_the_sous_from_outside_any_kitchen_and_its_own_folder() {
    let k = Kitchen::new();
    k.open();
    let instance = k.instance();
    // Selected by ID: the alias below shares the kitchen's display name.
    let name = instance.file_name().unwrap().to_str().unwrap().to_owned();
    let elsewhere = k.home.path().join("no kitchen here");
    fs::create_dir(&elsewhere).unwrap();
    // An alias of the kitchen's folder selects the same kitchen.
    let alias = k.home.path().join("kitchens/alias");
    std::os::unix::fs::symlink(&instance, &alias).unwrap();
    let stale = k.home.path().join("kitchens/closed-long-ago");
    let ticket = |dir: &Path, selector: &str, text: &str, extra: &[&str], marker: Option<&Path>| {
        let mut c = k.command();
        if let Some(marker) = marker {
            c.env("KITCHEN_INSTANCE", marker);
        }
        c.current_dir(dir)
            .args(["ticket", "sous", text, "--kitchen", selector])
            .args(extra)
            .output()
            .unwrap()
    };
    let sent = [
        (&elsewhere, name.as_str(), "OUTSIDE_PLAIN", None),
        (&k.cwd, name.as_str(), "OUTSIDE_OWN", None),
        (&elsewhere, "alias", "OUTSIDE_ALIAS", None),
        // A stale or foreign marker follows the shell rules.
        (
            &elsewhere,
            name.as_str(),
            "OUTSIDE_STALE",
            Some(stale.as_path()),
        ),
        (
            &k.cwd,
            name.as_str(),
            "OUTSIDE_STALE_OWN",
            Some(stale.as_path()),
        ),
        (
            &k.cwd,
            name.as_str(),
            "OUTSIDE_FOREIGN",
            Some(elsewhere.as_path()),
        ),
    ];
    for (dir, selector, text, marker) in sent {
        let out = ticket(dir, selector, text, &[], marker);
        assert!(
            out.status.success(),
            "{text}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    // The kitchen's own agents can't ticket its sous, however the kitchen is named.
    for (selector, marker) in [
        (name.as_str(), &instance),
        ("alias", &instance),
        (name.as_str(), &alias),
    ] {
        let own = ticket(&elsewhere, selector, "FROM_ITSELF", &[], Some(marker));
        assert!(!own.status.success());
        assert!(
            String::from_utf8_lossy(&own.stderr)
                .contains("Refused: an agent can't ticket its own kitchen's sous."),
            "{}",
            String::from_utf8_lossy(&own.stderr)
        );
    }
    let reply = ticket(
        &elsewhere,
        &name,
        "ORPHAN_REPLY",
        &["--reply-to", "abc"],
        None,
    );
    assert!(
        String::from_utf8_lossy(&reply.stderr)
            .contains("Refused: --reply-to requires a sending kitchen.")
    );

    let state = k.wait(|s| {
        s["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["status"] == "completed")
            .count()
            == sent.len()
    });
    assert_eq!(state["tickets"].as_array().unwrap().len(), sent.len());
    assert!(
        state["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["origin"].is_null())
    );
    let received = fs::read_to_string(
        instance
            .join("agents")
            .join(agent(&state, "sous")["execution"].as_str().unwrap())
            .join("received.jsonl"),
    )
    .unwrap();
    for (_, _, text, _) in sent {
        let frame: Value =
            serde_json::from_str(received.lines().find(|l| l.contains(text)).unwrap()).unwrap();
        let content = frame["text"].as_str().unwrap();
        // No route line, so a kitchen-view of any release draws the text's first line.
        let id = &content["Kitchen ticket ".len()..][..8];
        assert_eq!(
            content,
            format!("Kitchen ticket {id}\nFrom: outside\n{text}")
        );
    }
    fs::remove_file(alias).unwrap();
}

#[test]
fn notices_from_a_peer_agent_and_from_outside_ask_for_no_reply() {
    let k = Kitchen::new();
    k.open();
    let peer_dir = k.home.path().join("peer");
    fs::create_dir(&peer_dir).unwrap();
    assert!(
        k.command()
            .current_dir(&peer_dir)
            .args(["open", "--detach"])
            .status()
            .unwrap()
            .success()
    );
    let kitchen = |folder: &str| {
        fs::read_dir(k.home.path().join("kitchens"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                fs::read_to_string(p.join("project.json"))
                    .unwrap()
                    .contains(folder)
            })
            .unwrap()
    };
    let (main, peer) = (kitchen("plain folder"), kitchen("\"peer\""));
    let id = main.file_name().unwrap().to_str().unwrap();
    let elsewhere = k.home.path().join("no kitchen here");
    fs::create_dir(&elsewhere).unwrap();
    let notice = |marker: Option<&Path>, to: &str, extra: &[&str], text: &str| {
        let mut c = k.command();
        if let Some(marker) = marker {
            c.env("KITCHEN_INSTANCE", marker);
        }
        c.current_dir(&elsewhere)
            .args(["--kitchen-id", id, "ticket", to, "--notice"])
            .args(extra)
            .args(["--", text])
            .output()
            .unwrap()
    };
    for (marker, text) in [
        (Some(peer.as_path()), "PEER_NOTICE"),
        (None, "OUTSIDE_NOTICE"),
    ] {
        let out = notice(marker, "sous", &[], text);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    // Refused as usage before any kitchen is looked up, so also where there is none.
    let unselected = k
        .command()
        .current_dir(&elsewhere)
        .args(["ticket", "eng", "--notice", "TO_A_COOK"])
        .output()
        .unwrap();
    assert_eq!(unselected.status.code(), Some(2));
    let refused = notice(None, "eng", &[], "TO_A_COOK");
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .starts_with("ERR_USAGE Use `--notice` with `kitchen ticket sous`.")
    );
    let both = notice(Some(&peer), "sous", &["--reply-to", "abc"], "BOTH");
    assert!(!both.status.success());
    // A notice completes on delivery and asks for no reply, so none comes back as a report.
    let state = k.wait(|s| {
        let tickets = s["tickets"].as_array().unwrap();
        tickets.len() == 2 && tickets.iter().all(|t| t["status"] == "completed")
    });
    assert!(
        state["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["notice"] == true)
    );
    assert_eq!(
        k.call(&["reports", "--kitchen-id", id])["reports"],
        json!([])
    );
    let received = fs::read_to_string(
        main.join("agents")
            .join(agent(&state, "sous")["execution"].as_str().unwrap())
            .join("received.jsonl"),
    )
    .unwrap();
    for (from, text) in [("peer/sous", "PEER_NOTICE"), ("outside", "OUTSIDE_NOTICE")] {
        let frame: Value =
            serde_json::from_str(received.lines().find(|l| l.contains(text)).unwrap()).unwrap();
        let content = frame["text"].as_str().unwrap();
        let short = &content["Kitchen ticket ".len()..][..8];
        assert_eq!(
            content,
            format!(
                "Kitchen ticket {short}\nFrom: {from}\nNotice: information only. This is not a new work ticket; do not answer it.\n{text}"
            )
        );
    }
}

#[test]
fn outside_agent_resolves_git_projects_and_lists_kitchens() {
    let k = Kitchen::new();
    k.open();
    let listed = k.call(&["ls"]);
    assert_eq!(listed["kitchens"].as_array().unwrap().len(), 1);
    assert!(listed["kitchens"][0]["id"].is_string());
    let duplicate = k.command().args(["open", "--detach"]).output().unwrap();
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("attach sous"));
    let mut wikis = Vec::new();
    for name in ["repo-a", "repo-b"] {
        let repo = k.home.path().join(name);
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                "git@example.test:team/shared.git",
            ],
        );
        let nested = repo.join("nested");
        fs::create_dir(&nested).unwrap();
        assert!(
            k.command()
                .current_dir(&nested)
                .args(["open", "--detach"])
                .status()
                .unwrap()
                .success()
        );
        let out = k
            .command()
            .current_dir(&nested)
            .arg("status")
            .output()
            .unwrap();
        assert!(out.status.success());
        let state: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            state["kitchen"]["cwd"],
            fs::canonicalize(&nested).unwrap().to_str().unwrap()
        );
        wikis.push(state["wiki"].clone());
    }
    assert_eq!(wikis[0], wikis[1]);
}

#[test]
fn sous_open_options_and_statusline_survive_unavailable_supervisor() {
    let k = Kitchen::new();
    k.call(&["open", "--detach", "--model", "sonnet", "--effort", "low"]);
    let state = k.wait(|s| agent(s, "sous")["ready"] == true);
    let args: Value = serde_json::from_slice(
        &fs::read(
            k.instance()
                .join("agents")
                .join(agent(&state, "sous")["execution"].as_str().unwrap())
                .join("launch-args.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        args.as_array()
            .unwrap()
            .windows(2)
            .any(|p| p == [json!("--model"), json!("sonnet")])
    );
    assert!(
        args.as_array()
            .unwrap()
            .windows(2)
            .any(|p| p == [json!("--effort"), json!("low")])
    );
    let pid = state["supervisor_pid"].as_i64().unwrap() as i32;
    unsafe {
        libc::kill(pid, libc::SIGSTOP);
    }
    let start = Instant::now();
    let out = k
        .command()
        .arg("statusline")
        .env("KITCHEN_INSTANCE", k.instance())
        .env("KITCHEN_AGENT", "sous")
        .env("KITCHEN_USER_STATUSLINE", "printf 'user line'")
        .output()
        .unwrap();
    unsafe {
        libc::kill(pid, libc::SIGCONT);
    }
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(out.stdout, b"user line\n");
    let instance = k.instance();
    k.call(&["close"]);
    let out = k
        .command()
        .arg("statusline")
        .env("KITCHEN_INSTANCE", &instance)
        .env("KITCHEN_AGENT", "sous")
        .env("KITCHEN_USER_STATUSLINE", "printf 'user line'")
        .output()
        .unwrap();
    assert_eq!(out.stdout, b"user line\n");
}

#[test]
fn inherited_instance_cannot_override_a_different_kitchen_home() {
    let first = Kitchen::new();
    let mut second = Kitchen::new();
    second.cwd = first.cwd.clone();
    first.open();
    second.open();
    let expected = second.call(&["status", "--full"]);
    let alias = second.home.path().join("kitchens/foreign");
    std::os::unix::fs::symlink(first.instance(), &alias).unwrap();
    for inherited in [
        first.instance(),
        alias.clone(),
        second.home.path().join("missing"),
    ] {
        let output = second
            .command()
            .env("KITCHEN_INSTANCE", inherited)
            .args(["status", "--full"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(actual["notes"], expected["notes"]);
        assert_eq!(
            agent(&actual, "sous")["execution"],
            agent(&expected, "sous")["execution"]
        );
    }
    fs::remove_file(alias).unwrap();
}

#[test]
fn peer_reply_uses_instance_id_when_project_names_collide() {
    let k = Kitchen::new();
    k.open();
    let origin = k.instance();
    let selector = origin.file_name().unwrap().to_str().unwrap();
    let duplicate = k.home.path().join("another/plain folder");
    fs::create_dir_all(&duplicate).unwrap();
    let opened = k
        .command()
        .current_dir(&duplicate)
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(opened.status.success());
    let status = k
        .command()
        .current_dir(&duplicate)
        .args(["status", "--full"])
        .output()
        .unwrap();
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    let peer = Path::new(status["notes"].as_str().unwrap())
        .parent()
        .unwrap();
    let peer_id = peer.file_name().unwrap().to_str().unwrap();
    k.call(&[
        "ticket",
        "sous",
        "test duplicate name reply",
        "--kitchen",
        peer_id,
    ]);
    let start = Instant::now();
    let received = loop {
        let path = peer
            .join("agents")
            .join(agent(&status, "sous")["execution"].as_str().unwrap())
            .join("received.jsonl");
        if let Ok(text) = fs::read_to_string(path)
            && text.contains('\n')
        {
            break text;
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(20));
    };
    let frame: Value = serde_json::from_str(received.lines().next().unwrap()).unwrap();
    let text = frame["text"].as_str().unwrap();
    assert!(
        text.contains(&format!("--kitchen-id '{selector}' --reply-to")),
        "{text}"
    );
    let reply = k
        .command()
        .current_dir(&duplicate)
        .args(["ticket", "sous", "answer", "--kitchen-id", selector])
        .output()
        .unwrap();
    assert!(
        reply.status.success(),
        "{}",
        String::from_utf8_lossy(&reply.stderr)
    );
}

#[test]
fn codex_threads_queue_and_report_through_control_socket() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    for (name, model, effort) in [("a", "model-a", "low"), ("b", "model-b", "high")] {
        k.call(&[
            "hire",
            name,
            "--backend",
            "codex",
            "--model",
            model,
            "--effort",
            effort,
        ]);
    }
    let a1 = k.call(&["ticket", "a", "FIRST sleep=0.6"])["ticket"].clone();
    let a2 = k.call(&["ticket", "a", "SECOND"])["ticket"].clone();
    let b = k.call(&["ticket", "b", "OTHER"])["ticket"].clone();
    let state = k.wait(|s| s["reports"].as_array().unwrap().len() == 3);
    for (id, name, text) in [(a1, "a", "FIRST"), (a2, "a", "SECOND"), (b, "b", "OTHER")] {
        let report = state["reports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["ticket"] == id)
            .unwrap();
        assert_eq!(report["cook"], name);
        assert!(report["text"].as_str().unwrap().contains(text));
    }
    assert_ne!(agent(&state, "a")["session"], agent(&state, "b")["session"]);
    for name in ["a", "b"] {
        let a = agent(&state, name);
        assert_eq!(a["context"]["percent"], 10.0);
        let args: Value = serde_json::from_slice(
            &fs::read(
                k.instance()
                    .join("agents")
                    .join(a["execution"].as_str().unwrap())
                    .join("launch-args.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(args, json!(["resume", a["session"]]));
    }
    let requests = mock.requests();
    let turns: Vec<_> = requests
        .iter()
        .filter(|r| r["method"] == "turn/start")
        .collect();
    assert_eq!(turns.len(), 5); // two roles, three tickets
    for request in turns {
        let p = &request["params"];
        assert_eq!(p["approvalPolicy"], "on-request");
        assert_eq!(p["approvalsReviewer"], "auto_review");
        assert_eq!(p["sandboxPolicy"]["type"], "workspaceWrite");
        assert_eq!(p["sandboxPolicy"]["networkAccess"], false);
        assert_eq!(
            p["sandboxPolicy"]["writableRoots"],
            json!([state["notes"], state["wiki"]])
        );
        let name = if p["threadId"] == agent(&state, "a")["session"] {
            "a"
        } else {
            "b"
        };
        assert_eq!(p["model"], format!("model-{name}"));
        assert_eq!(p["effort"], if name == "a" { "low" } else { "high" });
    }
    assert!(
        !requests
            .iter()
            .any(|r| r["params"]["threadId"] == "unrelated-user-thread")
    );
}

#[test]
fn codex_hire_reconnects_after_the_daemon_restarts_with_no_codex_cooks() {
    for failed_hire in [false, true] {
        let k = Kitchen::new();
        let socket = k.home.path().join("codex.sock");
        let mock = codex_mock::Server::start(&socket);
        k.open();
        if failed_hire {
            mock.reject(&["thread/start"]);
            let hire = k
                .command()
                .args(["hire", "first", "--backend", "codex"])
                .output()
                .unwrap();
            let error = String::from_utf8_lossy(&hire.stderr);
            assert!(!hire.status.success());
            assert!(
                error.contains("Codex thread/start") && error.contains("-32000"),
                "{error}"
            );
        } else {
            k.call(&["hire", "first", "--backend", "codex"]);
            k.call(&["clock-out", "first"]);
        }
        drop(mock);
        fs::remove_file(&socket).unwrap();
        let _mock = codex_mock::Server::start(&socket);
        k.call(&["hire", "second", "--backend", "codex"]);
        k.wait(|s| agent(s, "second")["ready"] == true);
    }
}

#[test]
fn codex_recovery_cases() {
    for missing in [false, true] {
        let k = Kitchen::new();
        let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
        k.open();
        k.call(&["hire", "worker", "--backend", "codex"]);
        let id = k.call(&["ticket", "worker", "DURABLE sleep=0.6"])["ticket"].clone();
        let active = k.wait(|s| agent(s, "worker")["ticket_prompt"].is_string());
        unsafe {
            libc::kill(
                active["supervisor_pid"].as_i64().unwrap() as i32,
                libc::SIGKILL,
            );
        }
        thread::sleep(Duration::from_millis(850));
        if missing {
            mock.forget(
                agent(&active, "worker")["session"].as_str().unwrap(),
                agent(&active, "worker")["ticket_prompt"].as_str().unwrap(),
            );
        }
        let output = k.command().args(["open", "--detach"]).output().unwrap();
        assert_revived(&output);
        let state = k.wait(|s| {
            s["reports"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["ticket"] == id)
        });
        let report = state["reports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["ticket"] == id)
            .unwrap();
        assert_eq!(
            report["outcome"],
            if missing { "interrupted" } else { "completed" }
        );
        if missing {
            assert!(
                mock.requests()
                    .iter()
                    .any(|r| r["method"] == "turn/interrupt"
                        && r["params"]["turnId"] == agent(&active, "worker")["prompt"])
            );
        } else {
            assert!(report["text"].as_str().unwrap().contains("DURABLE"));
        }
        assert!(agent(&state, "worker")["active"].is_null());
        assert_eq!(agent(&state, "worker")["busy"], false);
        assert_eq!(
            mock.requests()
                .iter()
                .filter(|r| r["method"] == "turn/start")
                .count(),
            2
        );
        drop(k);
    }
}

#[test]
fn idle_only_clock_out_returns_a_refusal_from_the_cli() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);

    let queued = k.call(&["ticket", "worker", "sleep=30 review"]);
    let refusal = k
        .command()
        .args(["clock-out", "--idle-only", "--", "worker"])
        .output()
        .unwrap();
    assert_eq!(refusal.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refusal.stderr).starts_with("ERR_KITCHEN not_idle: "));
    let status = k.call(&["status", "--full"]);
    assert_eq!(agent(&status, "worker")["name"], "worker");
    let review = status["tickets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == queued["ticket"])
        .unwrap();
    assert!(matches!(
        review["status"].as_str(),
        Some("queued" | "delivering" | "delivered")
    ));
}

#[test]
fn a_hermes_cook_takes_tickets_reports_and_ends_its_process_on_clock_out() {
    let k = Kitchen::new();
    // A copy of the fake ACP agent under this kitchen, so its processes can be told apart.
    let fake = k.home.path().join("hermes_fake.py");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/acp_agent.py"),
        &fake,
    )
    .unwrap();
    let log = k.home.path().join("acp.log");
    let mut open = k.command();
    open.env("KITCHEN_TEST_HERMES", &fake)
        .env("FAKE_ACP_PROVIDER", "1")
        .env("FAKE_ACP_LOG", &log)
        // The sous's own session, which Hermes is no part of.
        .env("CLAUDE_CODE_SESSION_ACCESS_TOKEN", "secret")
        .args(["open", "--detach"]);
    assert!(open.output().unwrap().status.success());
    k.wait(|s| agent(s, "sous")["ready"] == true);
    let running = || {
        Command::new("pgrep")
            .args(["-f", fake.to_str().unwrap()])
            .output()
            .unwrap()
            .status
            .success()
    };

    k.call(&["hire", "worker", "--backend", "hermes"]);
    let s = k.wait(|s| agent(s, "worker")["ready"] == true);
    assert_eq!(agent(&s, "worker")["session"], "sess-1");
    assert!(running());

    let id = k.call(&["ticket", "worker", "hello"])["ticket"].clone();
    let s = k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == id)
    });
    let report = s["reports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["ticket"] == id)
        .unwrap();
    assert_eq!(report["outcome"], "completed");
    assert_eq!(report["text"], "echo: hello");
    let sent = fs::read_to_string(&log).unwrap();
    assert!(
        sent.contains(&format!("Kitchen ticket {}", id.as_str().unwrap())),
        "{sent}"
    );

    let id = k.call(&["ticket", "worker", "env"])["ticket"].clone();
    let s = k.wait(|s| {
        let mut reports = s["reports"].as_array().unwrap().iter();
        reports.any(|r| r["ticket"] == id)
    });
    let mut reports = s["reports"].as_array().unwrap().iter();
    let seen = reports.find(|r| r["ticket"] == id).unwrap()["text"].to_string();
    assert!(seen.contains("KITCHEN_"), "{seen}");
    assert!(!seen.contains("CLAUDE_CODE_SESSION"), "{seen}");

    k.call(&["ticket", "worker", "slow"]);
    k.wait(|s| agent(s, "worker")["ticket_prompt"].is_string());
    k.call(&["clock-out", "worker"]);
    assert!(fs::read_to_string(&log).unwrap().contains("session/cancel"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while running() {
        assert!(Instant::now() < deadline, "hermes acp outlived clock-out");
        thread::sleep(Duration::from_millis(30));
    }
    let s = k.call(&["status", "--full"]);
    let agents = s["agents"].as_array().unwrap();
    assert!(
        !agents.iter().any(|a| a["agent"]["name"] == "worker"),
        "{s}"
    );
}

#[test]
fn a_hermes_cook_works_through_its_queue_once_hermes_is_back_and_each_outage_is_reported() {
    let k = Kitchen::new();
    let down = k.home.path().join("hermes-down");
    let fake = k.home.path().join("hermes_fake.py");
    let agent_py = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/acp_agent.py");
    // The fake agent, which won't start while `down` exists.
    let script = format!(
        "import os, sys\nif os.path.exists({down:?}): sys.exit(1)\n{}",
        fs::read_to_string(agent_py).unwrap()
    );
    fs::write(&fake, script).unwrap();
    let mut open = k.command();
    open.env("KITCHEN_TEST_HERMES", &fake)
        .env("FAKE_ACP_PROVIDER", "1")
        .args(["open", "--detach"]);
    assert!(open.output().unwrap().status.success());
    k.wait(|s| agent(s, "sous")["ready"] == true);
    k.call(&["hire", "worker", "--backend", "hermes"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);

    let outages = |s: &Value| {
        let reports = s["reports"].as_array().unwrap().iter();
        reports
            .filter(|r| r["text"].as_str().unwrap().contains("can't be reached"))
            .map(|r| r["outcome"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    for (told, text) in [(1, "first"), (2, "second")] {
        fs::write(&down, "").unwrap();
        k.call(&["ticket", "worker", "exit"]);
        k.wait(|s| outages(s).len() == told);
        let id = k.call(&["ticket", "worker", text])["ticket"].clone();
        fs::remove_file(&down).unwrap();
        let s = k.wait(|s| {
            let mut reports = s["reports"].as_array().unwrap().iter();
            reports.any(|r| r["ticket"] == id)
        });
        let mut reports = s["reports"].as_array().unwrap().iter();
        let report = reports.find(|r| r["ticket"] == id).unwrap();
        assert_eq!(report["text"], format!("echo: {text}"));
        assert_eq!(outages(&s), vec!["warning"; told]);
    }
}

#[test]
fn codex_rehire_refuses_a_live_turn_after_ui_exit() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    k.call(&["hire", "worker", "--backend", "codex"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
    k.call(&["ticket", "worker", "LONG sleep=5"]);
    let s = k.wait(|s| agent(s, "worker")["ticket_prompt"].is_string());
    let a = agent(&s, "worker");
    let pid: i32 = a["handle"]["Hosted"].as_str().unwrap().parse().unwrap();
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    k.wait(|s| agent(s, "worker")["ready"] == false);
    let out = k
        .command()
        .args(["hire", "worker", "--backend", "codex"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "rehire lost the live daemon turn");
    assert!(String::from_utf8_lossy(&out.stderr).contains("clock"));
    k.call(&["clock-out", "worker"]);
    let requests = mock.requests();
    assert!(
        requests
            .iter()
            .any(|r| r["method"] == "turn/interrupt" && r["params"]["turnId"] == a["prompt"])
    );
    assert!(
        requests
            .iter()
            .any(|r| r["method"] == "thread/archive" && r["params"]["threadId"] == a["session"])
    );
    drop(k);
}

/// Codex tells of a turn kitchen interrupted just as of one someone did.
#[test]
fn a_codex_turn_says_who_cut_it_off() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    mock.end_on_interrupt();
    k.open();
    for name in ["basil", "sage"] {
        k.call(&["hire", name, "--backend", "codex"]);
        k.wait(|s| agent(s, name)["ready"] == true);
    }
    let send = |name, text| {
        let id = k.call(&["ticket", name, text])["ticket"].clone();
        id.as_str().unwrap().to_owned()
    };
    let ended_by = |s: &Value, id: &str| ticket(s, id)["attempts"][0]["ended_by"].clone();
    let esc = send("basil", "PRESSED_ESC");
    let s = k.wait(|s| ticket(s, &esc)["status"] == "interrupted");
    assert_eq!(ended_by(&s, &esc), "interrupt");

    let long = ["basil", "sage"].map(|name| send(name, "LONG sleep=5"));
    k.wait(|s| long.iter().all(|id| ticket(s, id)["status"] == "delivered"));
    k.call(&["clock-out", "basil"]);
    let s = k.call(&["status", "--full"]);
    assert_eq!(ended_by(&s, &long[0]), "clock_out");
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    let saved = fs::read(k.instance().join("state.json")).unwrap();
    let saved: Value = serde_json::from_slice(&saved).unwrap();
    let mut tickets = saved["tickets"].as_array().unwrap().iter();
    let cut_off = tickets.find(|t| t["id"] == long[1]).unwrap();
    assert_eq!(cut_off["attempts"][0]["ended_by"], "restart");
}

/// A kitchen with Codex cooks `worker`, in the middle of a ticket that runs a command, and `idle`.
fn running_a_codex_command() -> (Kitchen, codex_mock::Server, String) {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    mock.end_on_interrupt();
    k.open();
    for name in ["worker", "idle"] {
        k.call(&["hire", name, "--backend", "codex"]);
        k.wait(|s| agent(s, name)["ready"] == true);
    }
    let id = k.call(&["ticket", "worker", "RUNS_COMMAND sleep=5"])["ticket"].clone();
    k.wait(|s| agent(s, "worker")["ticket_prompt"].is_string());
    assert_eq!(mock.commands().len(), 1);
    (k, mock, id.as_str().unwrap().into())
}
#[test]
fn a_released_codex_cook_has_stopped_working_on_its_ticket() {
    let (k, mock, id) = running_a_codex_command();
    mock.slow_to_end(3);
    let released = k.call(&["release", "worker"]);
    assert_eq!(mock.commands(), [""; 0]);
    assert_eq!(released["still_running"], false, "{released}");
    let next = k.call(&["ticket", "worker", "next"])["ticket"].clone();
    let s = k.wait(|s| ticket(s, next.as_str().unwrap())["status"] == "completed");
    assert_eq!(ticket(&s, &id)["attempts"][0]["ended_by"], "release");
    let reports = s["reports"].as_array().unwrap();
    let outcomes: Vec<_> = reports.iter().map(|r| &r["outcome"]).collect();
    assert_eq!(outcomes, ["interrupted", "completed"], "{reports:?}");
}
#[test]
fn a_suspended_kitchen_leaves_no_codex_command_running() {
    let (k, mock, _) = running_a_codex_command();
    let s = k.call(&["status", "--full"]);
    mock.unload(agent(&s, "idle")["session"].as_str().unwrap());
    mock.slow_to_end(3);
    let suspended = k.call(&["suspend"]);
    assert_eq!(mock.commands(), [""; 0]);
    assert_eq!(suspended["warnings"], json!([]));
}
#[test]
fn a_codex_command_that_may_still_run_is_told_of() {
    for method in ["clean", "list"] {
        let (k, mock, _) = running_a_codex_command();
        let method = format!("thread/backgroundTerminals/{method}");
        mock.reject(&[&method]);
        let released = k.call(&["release", "worker"]);
        assert_eq!(released["still_running"], true, "{released}");
        assert!(released["warnings"][0].as_str().unwrap().contains(&method));
        let next = k.call(&["ticket", "worker", "next"])["ticket"].clone();
        let s = k.wait(|s| ticket(s, next.as_str().unwrap())["status"] == "completed");
        let reports = s["reports"].as_array().unwrap();
        let outcomes: Vec<_> = reports.iter().map(|r| &r["outcome"]).collect();
        assert_eq!(outcomes, ["interrupted", "completed"], "{reports:?}");
        let said = reports[0]["text"].as_str().unwrap();
        assert!(said.contains("may still be running"), "{said}");
        let suspended = k.call(&["suspend"]);
        assert!(suspended["warnings"][0].as_str().unwrap().contains(&method));
    }
}

/// The first release leaves the cook without a turn of its own, so the second has to ask Codex.
#[test]
fn a_codex_cook_released_again_is_stopped_by_then() {
    for unstopped in [
        &["thread/backgroundTerminals/clean"][..],
        &["turn/interrupt", "thread/backgroundTerminals/clean"],
    ] {
        let (k, mock, _) = running_a_codex_command();
        mock.reject(unstopped);
        let turn_runs = unstopped.contains(&"turn/interrupt");
        for _ in 0..2 {
            let released = k.call(&["release", "worker"]);
            assert_eq!(released["still_running"], true, "{released}");
            let warnings = released["warnings"].as_array().unwrap();
            assert_eq!(warnings.len(), unstopped.len(), "{released}");
            assert_eq!(mock.commands().len(), 1);
        }
        mock.reject(&[]);
        let released = k.call(&["release", "worker"]);
        assert_eq!(released["still_running"], false, "{released}");
        assert_eq!(mock.commands(), [""; 0]);
        let requests = mock.requests();
        let interrupts = requests.iter().filter(|r| r["method"] == "turn/interrupt");
        assert_eq!(interrupts.count(), if turn_runs { 3 } else { 1 });
        let s = k.call(&["status", "--full"]);
        let reports = s["reports"].as_array().unwrap();
        // A turn first told of as perhaps running is told of again once it ends.
        let outcomes: Vec<_> = reports.iter().map(|r| &r["outcome"]).collect();
        let told = if turn_runs { 2 } else { 1 };
        assert_eq!(outcomes, vec!["interrupted"; told], "{reports:?}");
    }
}
#[test]
fn a_codex_that_does_not_answer_does_not_keep_a_stop_from_answering() {
    for stop in ["suspend", "close"] {
        let (k, mock, _) = running_a_codex_command();
        mock.leave_unanswered(&[
            "turn/interrupt",
            "thread/backgroundTerminals/clean",
            "thread/archive",
        ]);
        let released = k.call(&["release", "worker"]);
        assert_eq!(released["still_running"], true, "{released}");
        let warnings = k.call(&[stop])["warnings"].to_string();
        for name in ["worker", "idle"] {
            assert!(warnings.contains(&format!("{name}: ")), "{warnings}");
        }
    }
}
#[test]
fn a_codex_command_that_will_not_end_leaves_the_other_cooks_confirmed() {
    let (k, mock, _) = running_a_codex_command();
    k.call(&["hire", "zest", "--backend", "codex"]);
    k.wait(|s| agent(s, "zest")["ready"] == true);
    mock.slow_to_end(usize::MAX);
    let suspended = k.call(&["suspend"]);
    let warnings = suspended["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{suspended}");
    let said = warnings[0].as_str().unwrap();
    assert!(
        said.starts_with("worker: ") && said.contains("still lists one"),
        "{said}"
    );
}
#[test]
fn a_kitchen_closed_while_its_sous_moves_to_a_codex_that_went_silent_answers() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    k.call(&["hire", "worker", "--backend", "codex"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
    mock.hold_check_ins(true);
    k.call(&["lead-model", "--backend", "codex"]);
    k.wait(|s| s["lead_switch"]["phase"] == "starting");
    mock.leave_unanswered(&["turn/interrupt", "thread/archive"]);
    let warnings = k.call(&["close"])["warnings"].to_string();
    assert!(
        warnings.contains("worker: thread/archive failed"),
        "{warnings}"
    );
}
#[test]
fn an_idle_codex_sous_that_moves_is_not_said_to_have_a_turn_running() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    open_on_codex(&k);
    mock.reject(&["thread/backgroundTerminals/clean", "thread/archive"]);
    k.call(&["lead-model", "--backend", "claude"]);
    k.wait(|s| leads_on(s, "claude"));
    let handoff = fs::read_to_string(k.instance().join("notes/sous-handoff.md")).unwrap();
    assert!(handoff.contains("was idle"), "{handoff}");
    assert!(!handoff.contains("didn't confirm"), "{handoff}");
}

#[test]
fn codex_human_approval_is_reported_without_finishing_the_ticket() {
    let k = Kitchen::new();
    let _mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    k.call(&["hire", "worker", "--backend", "codex"]);
    k.call(&["ticket", "worker", "HUMAN_APPROVAL"]);
    let s = k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["outcome"] == "blocked")
    });
    assert_eq!(agent(&s, "worker")["busy"], true);
    assert!(agent(&s, "worker")["active"].is_string());
    assert!(
        s["reports"][0]["text"]
            .as_str()
            .unwrap()
            .contains("needs approval")
    );
    k.wait(|s| s["reports"][0]["sent_to"].is_string());
    assert!(
        !fs::read_to_string(k.instance().join("state.json"))
            .unwrap()
            .contains("SECRET_APPROVAL_SENTINEL")
    );
    let inbox = k
        .instance()
        .join("agents")
        .join(agent(&s, "sous")["execution"].as_str().unwrap())
        .join("received.jsonl");
    assert!(
        !fs::read_to_string(inbox)
            .unwrap()
            .contains("SECRET_APPROVAL_SENTINEL")
    );
    drop(k);
}

#[test]
fn codex_names_and_archives_threads_and_expands_model_shorthand() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    k.call(&["hire", "worker", "--backend", "codex", "--model", "astra"]);
    let s = k.wait(|s| agent(s, "worker")["ready"] == true);
    let tid = agent(&s, "worker")["session"].clone();
    k.call(&["close"]);
    let requests = mock.requests();
    assert!(requests.iter().any(|r| r["method"] == "thread/name/set"
        && r["params"]["threadId"] == tid
        && r["params"]["name"] == "[plain folder/worker]"));
    assert!(
        requests
            .iter()
            .any(|r| r["method"] == "thread/archive" && r["params"]["threadId"] == tid)
    );
    assert!(
        requests
            .iter()
            .any(|r| r["method"] == "thread/start" && r["params"]["model"] == "gpt-6.2-astra")
    );
    drop(k);
}

#[test]
fn codex_model_tiers_follow_the_newest_listed_version_across_resumes() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    // .kitchen.json's cooks.codex block goes with each thread, in Codex's own field names.
    let overlay = |foo: &str| {
        let codex = json!({"env": {"FOO": foo}, "mcpServers": {"s": {"headers": {"A": "b"}}},
            "config": {"shell_environment_policy.set": {"RAW": "r"}, "mcp_servers": {"r": {"url": "http://f"}},
                "shell_environment_policy": {"set": {"NEST": "f"}}, "shell_environment_policy.set.DOT": "f"}});
        fs::write(
            k.cwd.join(".kitchen.json"),
            json!({"cooks": {"codex": codex}}).to_string(),
        )
    };
    overlay("1").unwrap();
    // The global file's block goes with it, under the folder's.
    let global = json!({"cooks": {"codex": {"env": {"FOO": "global", "RAW": "global", "NEST": "global", "DOT": "global", "WIDE": "w"},
        "config": {"mcp_servers.r.url": "http://g", "mcp_servers.r.http_headers": {"A": "G"}}}}});
    write_global(&k, global.to_string());
    k.open();
    // A server named like one of the user's own would inherit its credentials.
    let user = k.home.path().join(".codex");
    fs::create_dir_all(&user).unwrap();
    fs::write(
        user.join("config.toml"),
        "[mcp_servers.s]\ncommand = \"x\"\n",
    )
    .unwrap();
    let hire = ["hire", "worker", "--backend", "codex", "--model", "sol"];
    let out = k.command().args(hire).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("cooks.codex.mcpServers.s is also"));
    // A dotted name would reach into the user's server `s` through Codex's config path.
    let dotted = r#"{"cooks":{"codex":{"mcpServers":{"s.url":{}}}}}"#;
    fs::write(k.cwd.join(".kitchen.json"), dotted).unwrap();
    let out = k.command().args(hire).output().unwrap();
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("s.url: server names can't contain dots")
    );
    overlay("1").unwrap();
    fs::remove_dir_all(&user).unwrap();
    k.call(&["hire", "worker", "--backend", "codex", "--model", "sol"]);
    let s = k.wait(|s| agent(s, "worker")["ready"] == true);
    assert_eq!(agent(&s, "worker")["model"], "sol");
    let models = |method: &str| {
        let requests = mock.requests();
        let sent = requests.iter().filter(|r| r["method"] == method);
        sent.map(|r| r["params"]["model"].clone())
            .collect::<Vec<_>>()
    };
    let resume = || {
        k.call(&["suspend"]);
        k.wait_for_supervisor_exit();
        k.call(&["open", "--resume", "--detach"]);
        k.wait(|s| agent(s, "worker")["ready"] == true);
    };
    let report = |text: &str| {
        let id = k.call(&["ticket", "worker", text])["ticket"].clone();
        let s = k.wait(|s| {
            s["reports"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["ticket"] == id)
        });
        let reports = s["reports"].as_array().unwrap();
        reports.iter().find(|r| r["ticket"] == id).unwrap().clone()
    };
    // One lookup, two pages, serves the whole hire.
    assert_eq!(models("model/list").len(), 2);
    assert_eq!(models("thread/start"), ["gpt-6.2-sol"]);
    // Commands run with the shared daemon's environment, minus any Rex terminal's.
    let config = |method: &str| {
        let requests = mock.requests();
        let sent = requests.iter().filter(|r| r["method"] == method);
        sent.map(|r| r["params"]["config"].clone())
            .collect::<Vec<_>>()
    };
    let start = &config("thread/start")[0];
    let exclude = &start["shell_environment_policy.exclude"];
    assert_eq!(*exclude, json!(["REX_*", "OSC7577_*", "TERM_PROGRAM*"]));
    assert_eq!(start["mcp_servers.s"]["http_headers"]["A"], "b");
    assert_eq!(start["shell_environment_policy.set"]["FOO"], "1");
    assert_eq!(start["shell_environment_policy.set"]["WIDE"], "w");
    // The folder's raw server replaces the global one under either spelling, headers and all.
    assert_eq!(start["mcp_servers"]["r"], json!({"url": "http://f"}));
    assert!(
        start.get("mcp_servers.r.url").is_none()
            && start.get("mcp_servers.r.http_headers").is_none()
    );
    assert_eq!(start["shell_environment_policy.set"]["RAW"], "r");
    // The folder's value wins over the global file's for a variable under any spelling.
    for name in ["NEST", "DOT"] {
        assert_eq!(start["shell_environment_policy.set"][name], "f");
    }
    assert!(agent(&s, "worker").get("overlay").is_none());
    // Turns run on the thread's model, so they name none.
    assert_eq!(models("turn/start"), [Value::Null]);

    mock.release("gpt-6.10-sol");
    // An edit applies when the cook is hired again; resumes send the hire's.
    overlay("2").unwrap();
    resume();
    let resumed = config("thread/resume");
    assert_eq!(resumed[0]["shell_environment_policy.set"]["FOO"], "1");
    assert_eq!(resumed[0]["mcp_servers.s"], start["mcp_servers.s"]);
    assert!(
        resumed
            .iter()
            .all(|c| c["shell_environment_policy.exclude"] == *exclude)
    );
    report("after the release");
    assert_eq!(models("turn/start").len(), 2);
    // The thread's settings move to it, so turns typed in its window use it too.
    let updates = models("thread/settings/update");
    assert_eq!(updates.last().unwrap(), "gpt-6.10-sol");

    // A lookup that fails after a resume refuses the ticket and keeps the conversation.
    mock.reject(&["model/list"]);
    resume();
    let failed = report("no catalog");
    assert_eq!(failed["outcome"], "interrupted", "{failed}");
    assert!(
        failed["text"]
            .as_str()
            .unwrap()
            .contains("rejected model/list")
    );
    assert_eq!(models("turn/start").len(), 2);
    assert!(
        mock.requests()
            .iter()
            .all(|r| r["method"] != "thread/archive")
    );
    // Once the catalog recovers, the next ticket looks the model up again, moves the thread's
    // settings to it as a resume does, and runs.
    mock.reject(&[]);
    assert_eq!(report("catalog back")["outcome"], "completed");
    let moved = models("thread/settings/update");
    assert_eq!(moved[updates.len()..], ["gpt-6.10-sol"]);
    assert!(models("turn/start").iter().all(Value::is_null));

    let out = k
        .command()
        .args(["hire", "claude-sol", "--model", "sol"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("model shorthand belongs to the other backend")
    );
    k.call(&["close"]);
}

#[test]
fn codex_cook_on_another_provider_keeps_it_across_resumes() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    // A provider in the user's Codex config is inert until a cook picks it.
    let user = k.home.path().join(".codex");
    fs::create_dir_all(&user).unwrap();
    fs::write(
        user.join("config.toml"),
        "[model_providers.or]\nname = 'Other'\nbase_url = 'http://example.com/v1'\n",
    )
    .unwrap();
    let folder = k.cwd.join(".kitchen.json");
    k.open();
    let refused = |args: &[&str], message: &str| {
        let out = k.command().args(args).output().unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(message),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    for backend in ["claude", "agy"] {
        refused(
            &["hire", "c", "--backend", backend, "--provider", "or"],
            "--provider is for Codex cooks",
        );
    }
    refused(
        &["hire", "c", "--backend", "codex", "--provider", "or"],
        "--provider needs the provider's model ID",
    );
    refused(
        &[
            "hire",
            "c",
            "--backend",
            "codex",
            "--provider",
            "or",
            "--model",
            "sol",
        ],
        "--provider needs the provider's model ID",
    );
    // The cook's window reads only Codex's own config, so it would close at once.
    for config in [
        json!({"model_providers": {"here": {"name": "Here"}}}),
        json!({"model_providers.here": {"name": "Here"}}),
        json!({"model_providers.here.name": "Here"}),
    ] {
        fs::write(
            &folder,
            json!({"cooks": {"codex": {"config": config}}}).to_string(),
        )
        .unwrap();
        refused(
            &[
                "hire",
                "c",
                "--backend",
                "codex",
                "--provider",
                "here",
                "--model",
                "m",
            ],
            "define the model provider here in",
        );
    }
    // The same when the folder's file picks the provider itself.
    let config = json!({"model_provider": "here", "model_providers": {"here": {"name": "Here"}}});
    fs::write(
        &folder,
        json!({"cooks": {"codex": {"config": config}}}).to_string(),
    )
    .unwrap();
    refused(
        &["hire", "c", "--backend", "codex"],
        "define the model provider here in",
    );
    assert!(
        mock.requests()
            .iter()
            .all(|r| r["method"] != "thread/start")
    );
    // What the folder adds to a provider Codex has goes with the cook.
    let added = json!({"or": {"query_params": {"v": "1"}}});
    fs::write(
        &folder,
        json!({"cooks": {"codex": {"config": {"model_providers": added}}}}).to_string(),
    )
    .unwrap();
    k.call(&[
        "hire",
        "grok",
        "--backend",
        "codex",
        "--provider",
        "or",
        "--model",
        "x-ai/grok-4.7",
    ]);
    k.call(&["hire", "plain", "--backend", "codex", "--model", "gpt-x"]);
    k.wait(|s| agent(s, "grok")["ready"] == true && agent(s, "plain")["ready"] == true);
    let sent = |method: &str| {
        let requests = mock.requests();
        let sent = requests.iter().filter(|r| r["method"] == method);
        sent.map(|r| r["params"].clone()).collect::<Vec<_>>()
    };
    // A hire answers once its thread has started, so threads start in hire order; the model
    // itself goes with each turn.
    let starts = sent("thread/start");
    assert_eq!(starts.len(), 2);
    let (grok, plain) = (&starts[0], &starts[1]);
    assert!(
        sent("turn/start")
            .iter()
            .any(|p| p["model"] == "x-ai/grok-4.7")
    );
    assert_eq!(grok["config"]["model_provider"], "or");
    assert!(plain["config"].get("model_provider").is_none());
    for start in [grok, plain] {
        assert_eq!(start["config"]["model_providers"], added);
    }
    let rows = k.call(&["status"])["agents"].clone();
    let row = |name: &str| {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(row("grok")["provider"], "or");
    assert!(row("plain").get("provider").is_none());
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    k.call(&["open", "--resume", "--detach"]);
    let s = k.wait(|s| agent(s, "grok")["ready"] == true && agent(s, "plain")["ready"] == true);
    // Every resume of a thread carries its cook's provider, and only its own.
    for (name, expected) in [("grok", json!("or")), ("plain", Value::Null)] {
        let thread = &agent(&s, name)["session"];
        let resumes: Vec<_> = sent("thread/resume")
            .into_iter()
            .filter(|p| p["threadId"] == *thread)
            .collect();
        assert!(!resumes.is_empty(), "{name}");
        for p in resumes {
            assert_eq!(p["config"]["model_provider"], expected, "{name}");
        }
    }
    // A provider built into Codex needs no entry in its config, also when the folder adds to it.
    let config = json!({"model_providers": {"amazon-bedrock": {"aws": {"region": "eu-west-1"}}}});
    fs::write(
        &folder,
        json!({"cooks": {"codex": {"config": config}}}).to_string(),
    )
    .unwrap();
    k.call(&[
        "hire",
        "built-in",
        "--backend",
        "codex",
        "--provider",
        "amazon-bedrock",
        "--model",
        "m",
    ]);
    let start = sent("thread/start").pop().unwrap();
    assert_eq!(start["config"]["model_provider"], "amazon-bedrock");
}

#[test]
fn a_failed_codex_rehire_keeps_the_old_cook_and_its_tickets() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    k.call(&["hire", "worker"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
    k.call(&["ticket", "worker", "LONG sleep=5"]);
    let queued = k.call(&["ticket", "worker", "still wanted"])["ticket"].clone();
    let s = k.wait(|s| agent(s, "worker")["busy"] == true);
    let pid: i32 = agent(&s, "worker")["handle"]["Hosted"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    let old = k.wait(|s| agent(s, "worker")["ready"] == false);
    let archives = || {
        let requests = mock.requests();
        requests
            .iter()
            .filter(|r| r["method"] == "thread/archive")
            .count()
    };
    // Any step of the replacement's start that fails, through its role's first turn, refuses
    // the rehire and leaves the old cook and its queue as they were. A thread Codex refused a
    // role turn for is archived.
    for (tier, rejected, error, archived) in [
        ("luna", "", "pass its ID to kitchen hire --model", 0),
        ("sol", "thread/start", "\"message\":\"request refused", 0),
        ("sol", "thread/name/set", "rejected thread/name/set", 1),
        ("sol", "turn/start", "rejected turn/start", 1),
    ] {
        let before = archives();
        mock.reject(&[rejected]);
        let out = k
            .command()
            .args(["hire", "worker", "--backend", "codex", "--model", tier])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && stderr.contains(error), "{stderr}");
        let s = k.call(&["status", "--full"]);
        assert_eq!(agent(&s, "worker")["backend"], "claude", "{rejected}");
        let ticket = s["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == queued);
        assert_eq!(ticket.unwrap()["status"], "queued", "{rejected}: {s}");
        assert_eq!(archives(), before + archived, "{rejected}");
    }
    // A rehire that succeeds reports the old cook's tickets under the old cook's execution.
    mock.reject(&[]);
    k.call(&["hire", "worker", "--backend", "codex", "--model", "sol"]);
    let s = k.call(&["status", "--full"]);
    let reports = s["reports"].as_array().unwrap();
    let report = reports.iter().find(|r| r["ticket"] == queued).unwrap();
    assert_eq!(report["outcome"], "interrupted", "{report}");
    assert_eq!(report["execution"], agent(&old, "worker")["execution"]);
    k.call(&["close"]);
}

#[test]
fn codex_reports_manual_turns_completed_entirely_while_supervisor_was_down() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    k.call(&["hire", "worker", "--backend", "codex"]);
    let before = k.wait(|s| agent(s, "worker")["ready"] == true);
    unsafe {
        libc::kill(
            before["supervisor_pid"].as_i64().unwrap() as i32,
            libc::SIGKILL,
        );
    }
    thread::sleep(Duration::from_millis(100));
    let tid = agent(&before, "worker")["session"].as_str().unwrap();
    for text in ["manual one", "manual two", "manual three"] {
        mock.saved_manual_turn(tid, text);
    }
    let _ = k.command().args(["open", "--detach"]).output().unwrap();
    let after = k.call(&["status", "--full"]);
    let reports = after["reports"].as_array().unwrap();
    assert_eq!(reports.len(), 3, "{after}");
    for (report, text) in reports
        .iter()
        .zip(["manual one", "manual two", "manual three"])
    {
        assert_eq!(report["text"], text);
        assert!(report["ticket"].is_null());
        assert_eq!(report["outcome"], "completed");
    }
    unsafe {
        libc::kill(
            after["supervisor_pid"].as_i64().unwrap() as i32,
            libc::SIGKILL,
        );
    }
    thread::sleep(Duration::from_millis(100));
    let _ = k.command().args(["open", "--detach"]).output().unwrap();
    let again = k.call(&["status", "--full"]);
    assert_eq!(again["reports"].as_array().unwrap().len(), 3);
    k.call(&["close"]);
}

#[test]
fn codex_completion_buffered_during_retire_is_saved() {
    for operation in ["clock-out", "close"] {
        let k = Kitchen::new();
        let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
        k.open();
        k.call(&["hire", "worker", "--backend", "codex"]);
        k.wait(|s| agent(s, "worker")["ready"] == true);
        let ticket =
            k.call(&["ticket", "worker", "sleep=5 finish during retire"])["ticket"].clone();
        k.wait(|s| {
            s["tickets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["id"] == ticket && t["status"] == "delivered")
        });
        mock.complete_on_interrupt();
        if operation == "close" {
            // Close deletes the kitchen, so the saved completion shows only as the unread
            // report the close warns about.
            let closed = k.call(&["close"]);
            assert_eq!(
                closed["warnings"],
                json!(["1 unread report was deleted with the kitchen"]),
                "{closed}"
            );
            continue;
        }
        k.call(&["clock-out", "worker"]);
        let saved: Value =
            serde_json::from_slice(&fs::read(k.instance().join("state.json")).unwrap()).unwrap();
        let reports: Vec<_> = saved["reports"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| {
                r["ticket"]
                    .as_str()
                    .is_some_and(|id| id.starts_with(ticket.as_str().unwrap()))
            })
            .collect();
        assert_eq!(reports.len(), 1, "{operation}");
        assert_eq!(reports[0]["outcome"], "completed", "{operation}");
        assert!(
            reports[0]["text"]
                .as_str()
                .unwrap()
                .contains("finish during retire")
        );
    }
}

#[test]
fn json_is_indented_and_pretty_is_accepted_and_changes_nothing() {
    let k = Kitchen::new();
    k.open();
    for command in ["roles", "ls", "status", "reports"] {
        let plain = k.command().arg(command).output().unwrap();
        assert!(plain.status.success());
        let value: Value = serde_json::from_slice(&plain.stdout).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&plain.stdout),
            format!("{}\n", serde_json::to_string_pretty(&value).unwrap())
        );
        for args in [["--pretty", command], [command, "--pretty"]] {
            let pretty = k.command().args(args).output().unwrap();
            assert!(
                pretty.status.success(),
                "{}",
                String::from_utf8_lossy(&pretty.stderr)
            );
            assert_eq!(pretty.stdout, plain.stdout);
        }
    }
    let error = k.command().args(["peek", "missing"]).output().unwrap();
    let pretty = k
        .command()
        .args(["--pretty", "peek", "missing"])
        .output()
        .unwrap();
    assert_eq!(error.status.code(), pretty.status.code());
    assert_eq!(error.stderr, pretty.stderr);
    assert!(pretty.stdout.is_empty());
    for args in [["--pretty", "hook"], ["hook", "--pretty"]] {
        let hook = k.command().args(args).output().unwrap();
        assert!(hook.status.success());
        assert!(hook.stdout.is_empty() && hook.stderr.is_empty());
    }
}

#[test]
fn each_launch_reloads_shell_profile_and_still_clears_child_markers() {
    let k = Kitchen::new();
    let profile = k.home.path().join("shell-profile");
    fs::write(
        &profile,
        "export PROFILE_SENTINEL=first\nexport CLAUDE_CODE_CHILD_SESSION=1\n",
    )
    .unwrap();
    let out = k
        .command()
        .env("BASH_ENV", &profile)
        .env("PROFILE_SENTINEL", "inherited")
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for (name, expected) in [("sous", "first"), ("worker", "second")] {
        if name == "worker" {
            fs::write(
                &profile,
                "export PROFILE_SENTINEL=second\nexport CLAUDE_CODE_CHILD_SESSION=1\n",
            )
            .unwrap();
            k.call(&["hire", name]);
        }
        let s = k.wait(|s| agent(s, name)["ready"] == true);
        let vars: Value = serde_json::from_slice(
            &fs::read(
                k.instance()
                    .join("agents")
                    .join(agent(&s, name)["execution"].as_str().unwrap())
                    .join("launch-env.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(vars["PROFILE_SENTINEL"], expected);
        assert!(vars["CLAUDE_CODE_CHILD_SESSION"].is_null());
    }
}

#[test]
fn silent_reports_do_not_count_as_unread() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    k.call(&["ticket", "worker", "CHECK_SILENT"]);
    let state = k.wait(|s| !s["reports"].as_array().unwrap().is_empty());
    assert_eq!(state["reports"][0]["acknowledged"], true);
    let status = k.call(&["status"]);
    println!("SILENT status: {status}");
    assert_eq!(status["unread"], 0);
    assert!(
        status["agents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["unread"] == 0)
    );
    assert!(
        k.call(&["reports"])["reports"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn each_permission_prompt_is_reported_once_and_clears_when_the_turn_ends() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
    let hooks: Value =
        serde_json::from_slice(&fs::read(k.instance().join("plugin/hooks/hooks.json")).unwrap())
            .unwrap();
    assert!(hooks["hooks"]["PostToolUse"].is_null());
    k.call(&["ticket", "worker", "CHECK_PERMISSION"]);
    let after = k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["outcome"] == "completed")
    });
    let blocked: Vec<_> = after["reports"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["outcome"] == "blocked")
        .collect();
    assert_eq!(blocked.len(), 2, "{after}");
    assert!(
        blocked[0]["text"]
            .as_str()
            .unwrap()
            .contains("kitchen peek worker")
    );
    assert!(agent(&after, "worker")["blocked"].is_null());
}

fn kill_hosted_agents(state: &Value, names: &[&str]) {
    for name in names {
        let pid = agent(state, name)["handle"]["Hosted"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    }
    thread::sleep(Duration::from_millis(100));
}

#[test]
fn resume_restores_dead_agents_and_leaves_live_cooks_untouched() {
    for sous_alive in [false, true] {
        let k = Kitchen::new();
        let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
        k.open();
        k.call(&[
            "hire", "claude", "--role", "qa", "--model", "sonnet", "--effort", "low",
        ]);
        k.call(&["hire", "codex", "--backend", "codex", "--role", "reviewer"]);
        let before =
            k.wait(|s| agent(s, "claude")["ready"] == true && agent(s, "codex")["ready"] == true);
        let stopped: &[&str] = if sous_alive {
            &["claude", "codex"]
        } else {
            &["sous", "claude", "codex"]
        };
        kill_hosted_agents(&before, stopped);
        let opened = k.call(&["open", "--resume", "--detach"]);
        assert_eq!(opened["already_running"] == true, sous_alive);
        let restored = k.wait(|s| {
            ["sous", "claude", "codex"].iter().all(|n| {
                agent(s, n)["ready"] == true
                    && (!stopped.contains(n)
                        || agent(s, n)["execution"] != agent(&before, n)["execution"])
            })
        });
        for name in ["sous", "claude", "codex"] {
            let a = agent(&restored, name);
            let old = agent(&before, name);
            for field in ["session", "backend", "role", "model", "effort", "cwd"] {
                assert_eq!(a[field], old[field], "{name}: {field}");
            }
            if name == "sous" && sous_alive {
                assert_eq!(a["handle"], old["handle"]);
                assert_eq!(a["execution"], old["execution"]);
                continue;
            }
            assert_ne!(a["handle"], old["handle"]);
            assert_ne!(a["execution"], old["execution"]);
            let args: Vec<String> = serde_json::from_slice(
                &fs::read(
                    k.instance()
                        .join("agents")
                        .join(a["execution"].as_str().unwrap())
                        .join("launch-args.json"),
                )
                .unwrap(),
            )
            .unwrap();
            if name == "claude" {
                assert!(args.windows(2).any(|w| w == ["--model", "sonnet"]));
                assert!(args.windows(2).any(|w| w == ["--effort", "low"]));
            }
            assert!(args.windows(2).any(|w| w[0]
                == if name == "codex" {
                    "resume"
                } else {
                    "--resume"
                }
                && w[1] == a["session"].as_str().unwrap()));
        }
        kill_hosted_agents(&restored, &["sous"]);
        k.call(&["open", "--resume", "--detach"]);
        let again = k.wait(|s| agent(s, "sous")["ready"] == true);
        for name in ["claude", "codex"] {
            assert_eq!(
                agent(&again, name)["handle"],
                agent(&restored, name)["handle"]
            );
            assert_eq!(
                agent(&again, name)["execution"],
                agent(&restored, name)["execution"]
            );
            k.call(&["ticket", name, "after resume"]);
        }
        k.wait(|s| {
            s["reports"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r["outcome"] == "completed")
                .count()
                >= 2
        });
        let current = k.call(&["status", "--full"]);
        unsafe {
            libc::kill(
                current["supervisor_pid"].as_i64().unwrap() as i32,
                libc::SIGKILL,
            );
        }
        k.call(&["open", "--resume", "--detach"]);
        let after = k.call(&["status", "--full"]);
        for name in ["sous", "claude", "codex"] {
            let (now, then) = (agent(&after, name), agent(&current, name));
            // Only an agent whose process is gone is started again, so say which one that was.
            for field in ["execution", "handle"] {
                assert_eq!(
                    now[field], then[field],
                    "{name} was started again (sous_alive: {sous_alive}).\nbefore: {then}\nafter: {now}"
                );
            }
        }
        assert_eq!(
            mock.requests()
                .iter()
                .filter(|r| r["method"] == "thread/start")
                .count(),
            1
        );
        k.call(&["close"]);
    }
}

#[test]
fn a_codex_cook_whose_resume_is_refused_is_kept_with_its_tickets() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let foo = |v: &str| format!(r#"{{"cooks":{{"codex":{{"env":{{"FOO":"{v}"}}}}}}}}"#);
    fs::write(k.cwd.join(".kitchen.json"), foo("1")).unwrap();
    k.open();
    k.call(&["hire", "worker", "--backend", "codex"]);
    let before = k.wait(|s| agent(s, "worker")["ready"] == true);
    let ticket = k.call(&[
        "ticket",
        "worker",
        "sleep=5 finish during resume retirement",
    ])["ticket"]
        .clone();
    k.wait(|s| {
        s["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == ticket && t["status"] == "delivered")
    });
    mock.complete_on_interrupt();
    kill_hosted_agents(&before, &["sous", "worker"]);
    mock.reject(&["thread/resume"]);
    fs::write(k.cwd.join(".kitchen.json"), foo("2")).unwrap();
    fs::write(
        k.home.path().join("config.toml"),
        "permissions = \"yolo\"\n",
    )
    .unwrap();
    let resumed = mock.requests().len();
    k.call(&["open", "--resume", "--detach"]);
    let after = k.wait(|s| agent(s, "sous")["ready"] == true);
    let mut asked = mock.requests().split_off(resumed).into_iter();
    assert!(!asked.any(|r| r["method"] == "thread/start"));
    for field in ["session", "execution"] {
        let was = &agent(&before, "worker")[field];
        assert_eq!(&agent(&after, "worker")[field], was);
    }
    assert_eq!(agent(&after, "worker")["backend"], "codex");
    assert!(after["reports"].as_array().unwrap().iter().any(|r| {
        r["text"]
            .as_str()
            .unwrap()
            .contains("\"message\":\"request refused\"")
    }));
    // Once it can be resumed, it goes on in the same conversation and its turn is reported.
    mock.reject(&[]);
    k.call(&["open", "--resume", "--detach"]);
    let back = k.wait(|s| {
        let mut reports = s["reports"].as_array().unwrap().iter();
        agent(s, "worker")["ready"] == true
            && reports.any(|r| r["ticket"] == ticket && r["outcome"] == "completed")
    });
    let session = &agent(&before, "worker")["session"];
    assert_eq!(&agent(&back, "worker")["session"], session);
    k.call(&["close"]);
}

#[test]
fn exited_resume_keeps_conversation_for_retry() {
    for terminal in [false, true] {
        let k = Kitchen::new();
        k.open();
        let before = k.call(&["status", "--full"]);
        let old = agent(&before, "sous");
        unsafe {
            libc::kill(
                old["handle"]["Hosted"].as_str().unwrap().parse().unwrap(),
                libc::SIGKILL,
            );
        }
        thread::sleep(Duration::from_millis(100));
        fs::write(k.instance().join("exit-resume"), "").unwrap();
        let mut command = k.command();
        command.args(["open", "--resume"]);
        if !terminal {
            command.arg("--detach");
        }
        let _ = command.output().unwrap();
        thread::sleep(Duration::from_secs(4));
        let after = k.call(&["status", "--full"]);
        assert_eq!(agent(&after, "sous")["session"], old["session"]);
        assert!(after["reports"].as_array().unwrap().is_empty());
        assert!(!after["agents"][0]["alive"].as_bool().unwrap());
        fs::remove_file(k.instance().join("exit-resume")).unwrap();
        k.call(&["open", "--resume", "--detach"]);
        let retried = k.wait(|s| agent(s, "sous")["ready"] == true);
        assert_eq!(agent(&retried, "sous")["session"], old["session"]);
    }
}

#[test]
fn failed_fresh_cook_preserves_record_and_does_not_abort_resume() {
    for disconnected in [false, true] {
        let k = Kitchen::new();
        let mut mock = Some(codex_mock::Server::start(&k.home.path().join("codex.sock")));
        k.open();
        k.call(&["hire", "a_codex", "--backend", "codex"]);
        k.call(&["hire", "z_claude"]);
        let before = k.wait(|s| {
            agent(s, "a_codex")["ready"] == true && agent(s, "z_claude")["ready"] == true
        });
        kill_hosted_agents(&before, &["sous", "a_codex", "z_claude"]);
        if disconnected {
            drop(mock.take());
        } else {
            mock.as_ref()
                .unwrap()
                .reject(&["thread/resume", "thread/start"]);
        }
        let result = k.call(&["open", "--resume", "--detach"]);
        assert!(!result["warnings"].as_array().unwrap().is_empty());
        let after = k.wait(|s| {
            agent(s, "sous")["ready"] == true
                && agent(s, "z_claude")["ready"] == true
                && agent(s, "sous")["execution"] != agent(&before, "sous")["execution"]
        });
        for field in ["session", "role", "backend", "execution"] {
            assert_eq!(
                agent(&after, "a_codex")[field],
                agent(&before, "a_codex")[field]
            );
        }
        assert!(
            after["reports"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["cook"] == "a_codex" && r["outcome"] == "warning")
        );
        if disconnected {
            continue;
        }
        mock.as_ref().unwrap().reject(&[]);
        k.call(&["open", "--resume", "--detach"]);
        let retried = k.wait(|s| agent(s, "a_codex")["ready"] == true);
        assert_eq!(
            agent(&retried, "a_codex")["session"],
            agent(&before, "a_codex")["session"]
        );
    }
}

#[test]
fn suspend_stops_agents_and_preserves_conversations_notes_and_queue() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    let prompt = k.instance().join("plugin/roles/sous.md");
    let before_review = fs::read_to_string(&prompt).unwrap();
    assert!(before_review.contains("Review is one `reviewer` ticket"));
    k.call(&["hire", "claude"]);
    k.call(&["hire", "codex", "--backend", "codex"]);
    k.wait(|s| agent(s, "claude")["ready"] == true && agent(s, "codex")["ready"] == true);
    let first = k.call(&["ticket", "claude", "sleep=5 active before suspend"])["ticket"].clone();
    let codex = k.call(&["ticket", "codex", "sleep=5 finish during suspend"])["ticket"].clone();
    k.wait(|s| {
        [first.clone(), codex.clone()].iter().all(|id| {
            s["tickets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["id"] == *id && t["status"] == "delivered")
        })
    });
    let queued = k.call(&["ticket", "claude", "queued before suspend"])["ticket"].clone();
    fs::write(k.instance().join("notes/keep.txt"), "keep me").unwrap();
    mock.complete_on_interrupt();
    let before = k.call(&["status", "--full"]);
    assert_eq!(k.call(&["suspend"])["suspended"], true);
    let deadline = Instant::now() + Duration::from_secs(5);
    while runtime::socket_path(&k.instance(), "control.sock")
        .unwrap()
        .exists()
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    let saved: Value =
        serde_json::from_slice(&fs::read(k.instance().join("state.json")).unwrap()).unwrap();
    for name in ["sous", "claude", "codex"] {
        let a = agent(&before, name);
        assert_eq!(saved["agents"][name]["session"], a["session"]);
        assert_eq!(saved["agents"][name]["execution"], a["execution"]);
        assert_eq!(saved["agents"][name]["ready"], false);
        let mailbox = k
            .instance()
            .join("agents")
            .join(a["execution"].as_str().unwrap());
        assert!(!mailbox.join("mailbox").exists(), "{name}");
        assert_eq!(
            unsafe { libc::kill(a["handle"]["Hosted"].as_str().unwrap().parse().unwrap(), 0) },
            -1
        );
    }
    assert_eq!(
        fs::read_to_string(k.instance().join("notes/keep.txt")).unwrap(),
        "keep me"
    );
    assert!(saved["tickets"].as_array().unwrap().iter().any(|t| {
        t["id"]
            .as_str()
            .unwrap()
            .starts_with(queued.as_str().unwrap())
            && t["status"] == "queued"
    }));
    assert!(
        mock.requests()
            .iter()
            .any(|r| r["method"] == "turn/interrupt")
    );
    assert!(
        !mock
            .requests()
            .iter()
            .any(|r| r["method"] == "thread/archive")
    );
    // A malformed review setting refuses the open before any cook restarts.
    let global = k.home.path().join("config.toml");
    fs::write(&global, "review = \"reviewers\"\n").unwrap();
    let refused = k
        .command()
        .args(["open", "--resume", "--detach"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let status = k.call(&["status"]);
    for a in status["agents"].as_array().unwrap() {
        assert_eq!(a["state"], "exited", "{a}");
    }
    fs::write(&global, "review = \"knightwatch\"\n").unwrap();
    k.call(&["open", "--resume", "--detach"]);
    let after = k.wait(|s| {
        ["sous", "claude", "codex"]
            .iter()
            .all(|n| agent(s, n)["ready"] == true)
            && s["reports"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["ticket"] == queued && r["outcome"] == "completed")
    });
    let review = fs::read_to_string(prompt).unwrap();
    assert!(review.contains("knightwatch review branch --head <sha>"));
    assert!(!review.contains("Review is one `reviewer` ticket"));
    assert!(!review.contains("{review}"));
    assert!(review.contains("A `reviewer` ticket checks the spec first"));
    for name in ["sous", "claude", "codex"] {
        assert_eq!(
            agent(&after, name)["session"],
            agent(&before, name)["session"]
        );
        assert_ne!(
            agent(&after, name)["execution"],
            agent(&before, name)["execution"]
        );
    }
    assert!(
        after["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == first && r["outcome"] == "interrupted")
    );
    assert!(
        after["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == codex && r["outcome"] == "completed")
    );
}

#[test]
fn fixture_cleanup_stops_agents_when_supervisor_is_unavailable() {
    let k = Kitchen::new();
    k.open();
    let state = k.call(&["status", "--full"]);
    let pid = agent(&state, "sous")["handle"]["Hosted"]
        .as_str()
        .unwrap()
        .parse::<i32>()
        .unwrap();
    unsafe {
        libc::kill(
            state["supervisor_pid"].as_i64().unwrap() as i32,
            libc::SIGKILL,
        );
    }
    thread::sleep(Duration::from_millis(100));
    drop(k);
    let deadline = Instant::now() + Duration::from_secs(3);
    while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let leaked = unsafe { libc::kill(pid, 0) } == 0;
    if leaked {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    assert!(
        !leaked,
        "fake agent survived fixture cleanup after supervisor failure"
    );
}

#[test]
fn deep_kitchen_home_can_open_and_report() {
    let parent = tempfile::tempdir().unwrap();
    let deep = parent.path().join("nested-kitchen-home-".repeat(8));
    fs::create_dir_all(&deep).unwrap();
    let home = tempfile::tempdir_in(deep).unwrap();
    let cwd = home.path().join("project");
    fs::create_dir(&cwd).unwrap();
    let k = Kitchen { home, cwd };
    k.open();
    assert!(
        runtime::socket_path(&k.instance(), "control.sock")
            .unwrap()
            .exists()
    );
    k.call(&["hire", "worker"]);
    let ticket = k.call(&["ticket", "worker", "deep home roundtrip"])["ticket"].clone();
    let state = k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == ticket)
    });
    let report = state["reports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["ticket"] == ticket)
        .unwrap();
    assert_eq!(report["outcome"], "completed");
    assert!(
        report["text"]
            .as_str()
            .unwrap()
            .contains("deep home roundtrip")
    );
}

#[test]
fn supervisor_signal_removes_control_socket() {
    let k = Kitchen::new();
    k.open();
    let state = k.call(&["status", "--full"]);
    let socket = runtime::socket_path(&k.instance(), "control.sock").unwrap();
    assert!(socket.exists());
    let pid = state["supervisor_pid"].as_i64().unwrap() as i32;
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !socket.exists(),
        "supervisor left its socket after SIGTERM: {}",
        socket.display()
    );
}

#[test]
fn hire_relative_cwd_uses_invoking_directory() {
    let k = Kitchen::new();
    k.open();
    let caller = k.cwd.join("caller");
    let target = caller.join("worker");
    fs::create_dir_all(&target).unwrap();
    let out = k
        .command()
        .current_dir(&caller)
        .args([
            "--kitchen",
            "plain folder",
            "hire",
            "worker",
            "--cwd",
            "worker",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        agent(&k.call(&["status", "--full"]), "worker")["cwd"],
        fs::canonicalize(target).unwrap().to_str().unwrap()
    );
}

#[test]
fn inherited_instance_routes_before_caller_directory() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    let other = k.home.path().join("foreign");
    fs::create_dir(&other).unwrap();
    for (args, expected) in [
        (vec!["ticket", "worker", "inherited route"], true),
        (vec!["--kitchen", "missing", "status"], false),
    ] {
        let out = k
            .command()
            .current_dir(&other)
            .env("KITCHEN_INSTANCE", k.instance())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.success(),
            expected,
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn codex_fetches_full_turn_when_completion_items_are_empty() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    mock.empty_completion_items();
    k.open();
    k.call(&["hire", "worker", "--backend", "codex"]);
    let id = k.call(&["ticket", "worker", "FULL_REPORT"])["ticket"].clone();
    let state = k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == id)
    });
    let report = state["reports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["ticket"] == id)
        .unwrap();
    assert!(report["text"].as_str().unwrap().contains("FULL_REPORT"));
    assert!(
        mock.requests()
            .iter()
            .any(|r| r["method"] == "thread/turns/list")
    );
}

#[test]
fn codex_hire_requires_running_supervisor_capability() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    for backends in [
        None,
        Some(json!(["claude"])),
        Some(json!(["claude", "codex"])),
    ] {
        let k = Kitchen::new();
        let home = k.home.path().join("kitchens/test");
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join("project.json"),
            serde_json::to_vec(&json!({"name":"test","cwd":k.cwd})).unwrap(),
        )
        .unwrap();
        let path = runtime::socket_path(&home, "control.sock").unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        let supported = backends
            .as_ref()
            .is_some_and(|v| v.as_array().unwrap().contains(&json!("codex")));
        let server = thread::spawn(move || {
            let mut operations = Vec::new();
            loop {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                let op = request["op"].as_str().unwrap().to_owned();
                operations.push(op.clone());
                writeln!(stream, "{}", json!({"ok":true,"backends":backends})).unwrap();
                if op != "wake" || !supported {
                    break;
                }
            }
            operations
        });
        let output = k
            .command()
            .args(["--kitchen", "test", "hire", "eng", "--backend", "codex"])
            .output()
            .unwrap();
        let operations = server.join().unwrap();
        fs::remove_file(path).unwrap();
        assert_eq!(output.status.success(), supported);
        if supported {
            assert_eq!(operations, ["wake", "hire"]);
        } else {
            assert_eq!(operations, ["wake"]);
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("The running supervisor doesn't support Codex cooks. Restart it with this binary: kitchen close, then kitchen open. Closing forgets agents.")
            );
        }
    }
}

#[test]
fn resume_preserves_claude_rate_limit_pause() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    let before = k.wait(|s| agent(s, "worker")["ready"] == true);
    k.call(&["suspend"]);
    let path = k.instance().join("state.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    saved["agents"]["worker"]["paused"] = json!("rate limited");
    fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    k.call(&["open", "--resume", "--detach"]);
    let after = k.wait(|s| agent(s, "worker")["ready"] == true);
    let worker = agent(&after, "worker");
    assert_eq!(worker["session"], agent(&before, "worker")["session"]);
    assert_eq!(worker["paused"], "rate limited");
}

#[test]
fn statusline_context_is_used_for_status_and_report_snapshots() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    let before = k.wait(|s| agent(s, "worker")["ready"] == true);
    let ticket = k.call(&["ticket", "worker", "first report before statusline"])["ticket"].clone();
    let first = k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == ticket)
    });
    assert!(
        first["reports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["ticket"] == ticket)
            .unwrap()["context"]
            .is_null()
    );
    let execution = agent(&before, "worker")["execution"].as_str().unwrap();
    let mut child = k
        .command()
        .arg("statusline")
        .env("KITCHEN_INSTANCE", k.instance())
        .env("KITCHEN_AGENT", "worker")
        .env("KITCHEN_EXECUTION", execution)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        child.stdin.take().unwrap(),
        "{}",
        json!({"context_window":{"used_percentage":42.5,"context_window_size":200000}})
    )
    .unwrap();
    assert!(child.wait_with_output().unwrap().status.success());
    let after = k.wait(|s| agent(s, "worker")["context"]["percent"] == 42.5);
    assert_eq!(agent(&after, "worker")["context"]["percent"], 42.5);
    let status = k.call(&["status"]);
    assert_eq!(
        status["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == "worker")
            .unwrap()["ctx_percent"],
        42.5
    );
    let done = k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == ticket && r["context"]["percent"] == 42.5)
    });
    let report = done["reports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["ticket"] == ticket)
        .unwrap();
    assert_eq!(report["context"]["percent"], 42.5);
    let saved: Value =
        serde_json::from_slice(&fs::read(k.instance().join("state.json")).unwrap()).unwrap();
    assert_eq!(
        saved["reports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["ticket"] == ticket)
            .unwrap()["context"]["percent"],
        42.5
    );
}

#[test]
fn statusline_rate_limits_show_in_status_once_claude_reports_them() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    let ready = k.wait(|s| agent(s, "worker")["ready"] == true);
    let execution = agent(&ready, "worker")["execution"]
        .as_str()
        .unwrap()
        .to_owned();
    let statusline = |payload: Value| {
        let mut child = k
            .command()
            .arg("statusline")
            .env("KITCHEN_INSTANCE", k.instance())
            .env("KITCHEN_AGENT", "worker")
            .env("KITCHEN_EXECUTION", &execution)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{payload}").unwrap();
        assert!(child.wait_with_output().unwrap().status.success());
    };
    let row = |status: &Value| {
        status["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == "worker")
            .unwrap()
            .clone()
    };
    // Before its first reply a session reports no rate_limits, and status shows none.
    statusline(json!({"context_window":{"used_percentage":1.0}}));
    k.wait(|s| agent(s, "worker")["context"]["percent"] == 1.0);
    assert!(row(&k.call(&["status"])).get("rate_limits").is_none());
    let limits = json!({
        "five_hour":{"used_percentage":23.5,"resets_at":1738425600},
        "seven_day":{"used_percentage":41.2,"resets_at":1738857600}
    });
    statusline(json!({"context_window":{"used_percentage":2.0},"rate_limits":limits}));
    k.wait(|s| agent(s, "worker")["context"]["percent"] == 2.0);
    let status = k.call(&["status"]);
    assert_eq!(row(&status)["rate_limits"], limits);
    assert_eq!(row(&status)["ctx_percent"], 2.0);
}

fn git(dir: &Path, args: &[&str]) -> String {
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
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn cook_settings_grant_reads_to_all_notes_and_sibling_worktrees() {
    let mut k = Kitchen::new();
    let base = fs::canonicalize(k.home.path()).unwrap();
    let repo = base.join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "seed"]);
    git(
        &repo,
        &["worktree", "add", "-q", "-b", "side", "../repo-side"],
    );
    k.cwd = repo.clone();
    k.call(&["open", "--detach"]);
    k.call(&["hire", "cook"]);
    let state = k.wait(|s| {
        s["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["agent"]["name"] == "cook" && a["agent"]["ready"] == true)
    });
    let settings = k
        .instance()
        .join("agents")
        .join(agent(&state, "cook")["execution"].as_str().unwrap())
        .join("settings.json");
    let settings: Value = serde_json::from_slice(&fs::read(settings).unwrap()).unwrap();
    let allowed: Vec<&str> = settings["permissions"]["allow"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap())
        .collect();
    let own: Vec<String> = [&state["notes"], &state["wiki"]]
        .iter()
        .flat_map(|dir| ["Read", "Edit"].map(|t| format!("{t}(/{}/**)", dir.as_str().unwrap())))
        .collect();
    let extra: Vec<&str> = allowed
        .iter()
        .copied()
        .filter(|r| !own.iter().any(|o| o == r))
        .collect();
    let notes = fs::canonicalize(state["notes"].as_str().unwrap()).unwrap();
    let kitchens = notes.parent().unwrap().parent().unwrap();
    assert_eq!(
        extra,
        [
            format!("Read(/{}/*/notes/**)", kitchens.display()),
            format!("Read(/{}/**)", repo.display()),
            format!("Read(/{}/**)", base.join("repo-side").display()),
        ],
        "{allowed:?}"
    );
    // Reads only: no Edit rule outside the kitchen's own folders.
    assert!(extra.iter().all(|r| r.starts_with("Read(")));
}

#[test]
fn folder_kitchens_open_where_run_and_share_the_repo_wiki() {
    let k = Kitchen::new();
    let repo = k.home.path().join("kitchen-agents");
    for folder in ["cos/scripts", "ea"] {
        fs::create_dir_all(repo.join(folder)).unwrap();
    }
    git(&repo, &["init", "-q"]);
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "git@example.test:team/kitchen-agents.git",
        ],
    );
    let run = |dir: &Path, args: &[&str]| k.command().current_dir(dir).args(args).output().unwrap();
    let json = |out: &Output| -> Value {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let folder = |dir: &Path| json!(fs::canonicalize(dir).unwrap());

    // (b) The repo's top folder gets the repo's kitchen, and later subfolder kitchens leave it be.
    let top = json(&run(&repo, &["open", "--detach"]));
    assert_eq!(
        top["created"],
        json!({"name": "kitchen-agents", "folder": folder(&repo)})
    );
    let top_status = json(&run(&repo, &["status"]));
    let saved = |status: &Value| {
        let notes = Path::new(status["notes"].as_str().unwrap());
        fs::read(notes.parent().unwrap().join("project.json")).unwrap()
    };
    let top_saved = saved(&top_status);

    // (a) A subfolder gets its own kitchen running there, and opening it again reopens it.
    let cos = repo.join("cos");
    let opened = json(&run(&cos, &["open", "--detach"]));
    assert_eq!(
        opened["created"],
        json!({"name": "kitchen-agents-cos", "folder": folder(&cos)})
    );
    let cos_status = json(&run(&cos, &["status", "--full"]));
    assert_eq!(cos_status["kitchen"]["name"], "kitchen-agents-cos");
    assert_eq!(cos_status["kitchen"]["cwd"], folder(&cos));
    assert_eq!(agent(&cos_status, "sous")["cwd"], folder(&cos));
    let again = json(&run(&cos, &["open", "--resume", "--detach"]));
    assert_eq!(again["already_running"], true);
    assert!(again.get("created").is_none(), "{again}");
    let count = || {
        fs::read_dir(k.home.path().join("kitchens"))
            .unwrap()
            .count()
    };
    assert_eq!(count(), 2);

    // (c) Other commands use the nearest kitchen at or above the folder, so a nested kitchen
    // claims its own subtree and leaves the rest of its parent's.
    let scripts = cos.join("scripts");
    let drafts = cos.join("drafts");
    fs::create_dir_all(drafts.join("x")).unwrap();
    assert_eq!(
        json(&run(&scripts, &["status"]))["kitchen"]["name"],
        "kitchen-agents-cos"
    );
    let nested = json(&run(&drafts, &["open", "--detach"]));
    assert_eq!(
        nested["created"],
        json!({"name": "kitchen-agents-cos-drafts", "folder": folder(&drafts)})
    );
    assert_eq!(
        json(&run(&drafts.join("x"), &["status"]))["kitchen"]["name"],
        "kitchen-agents-cos-drafts"
    );
    assert_eq!(
        json(&run(&scripts, &["status"]))["kitchen"]["name"],
        "kitchen-agents-cos"
    );
    let named = json(&run(
        &scripts,
        &["--kitchen", "kitchen-agents-cos-drafts", "status"],
    ));
    assert_eq!(named["kitchen"]["cwd"], folder(&drafts));

    // An agent's marker does not redirect open: in cos with the top kitchen's marker, open
    // reopens cos's own kitchen, and in a new folder it creates one there.
    let top_instance = Path::new(top_status["notes"].as_str().unwrap())
        .parent()
        .unwrap();
    let marked = |dir: &Path, args: &[&str]| {
        k.command()
            .current_dir(dir)
            .env("KITCHEN_INSTANCE", top_instance)
            .args(args)
            .output()
            .unwrap()
    };
    let reopened = json(&marked(&cos, &["open", "--resume", "--detach"]));
    assert_eq!(reopened["already_running"], true, "{reopened}");
    assert_eq!(
        json(&marked(&cos, &["status"]))["kitchen"]["name"],
        "kitchen-agents"
    );
    let fresh = repo.join("fresh");
    fs::create_dir(&fresh).unwrap();
    let created = json(&marked(&fresh, &["open", "--detach"]));
    assert_eq!(created["created"]["name"], "kitchen-agents-fresh");

    // open --resume never creates a kitchen.
    let unsaved = repo.join("unsaved");
    fs::create_dir(&unsaved).unwrap();
    let before = fs::read_dir(k.home.path().join("kitchens"))
        .unwrap()
        .count();
    let refused = run(&unsaved, &["open", "--resume", "--detach"]);
    assert!(!refused.status.success());
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(
        error.contains("No saved kitchen in this folder to resume.")
            && error.contains("--kitchen NAME")
            && error.contains("kitchen open here"),
        "{error}"
    );
    assert_eq!(
        fs::read_dir(k.home.path().join("kitchens"))
            .unwrap()
            .count(),
        before
    );

    // (d) An agent's own kitchen wins wherever it runs.
    let cos_instance = Path::new(cos_status["notes"].as_str().unwrap())
        .parent()
        .unwrap();
    for dir in [&scripts, &repo] {
        let out = k
            .command()
            .current_dir(dir)
            .env("KITCHEN_INSTANCE", cos_instance)
            .arg("status")
            .output()
            .unwrap();
        assert_eq!(json(&out)["kitchen"]["name"], "kitchen-agents-cos");
    }

    // (e) Kitchens in one repo share its wiki and keep their own notes.
    let ea = repo.join("ea");
    json(&run(&ea, &["open", "--detach"]));
    let ea_status = json(&run(&ea, &["status"]));
    assert_eq!(ea_status["kitchen"]["name"], "kitchen-agents-ea");
    assert_eq!(ea_status["wiki"], cos_status["wiki"]);
    assert_eq!(ea_status["wiki"], top_status["wiki"]);
    assert_ne!(ea_status["notes"], cos_status["notes"]);
    assert_eq!(saved(&top_status), top_saved);
    assert_eq!(
        json(&run(&repo, &["status"]))["kitchen"]["name"],
        "kitchen-agents"
    );
}

#[test]
fn only_a_git_subfolder_finds_the_kitchen_above_it() {
    let k = Kitchen::new();
    let status = |dir: &Path| k.command().current_dir(dir).arg("status").output().unwrap();
    k.open();
    let sub = k.cwd.join("sub");
    fs::create_dir(&sub).unwrap();
    let out = status(&sub);
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains(
            "No kitchen for this folder. Run kitchen open in the folder whose kitchen you want, or pass --kitchen NAME."
        ),
        "{error}"
    );

    let repo = k.home.path().join("repo");
    fs::create_dir_all(repo.join("sub")).unwrap();
    git(&repo, &["init", "-q"]);
    let opened = k
        .command()
        .current_dir(&repo)
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(opened.status.success());
    let out = status(&repo.join("sub"));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let found: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(found["kitchen"]["name"], "repo");
}

#[test]
fn worktree_kitchens_open_resume_and_close() {
    let k = Kitchen::new();
    let repo = k.home.path().join("repo");
    let seed = k.home.path().join("seed");
    fs::create_dir(&seed).unwrap();
    git(&seed, &["init", "-q", "-b", "main"]);
    git(&seed, &["commit", "-q", "--allow-empty", "-m", "seed"]);
    fs::create_dir(&repo).unwrap();
    git(
        &repo,
        &["clone", "-q", "--bare", seed.to_str().unwrap(), ".bare"],
    );
    fs::write(repo.join(".git"), "gitdir: ./.bare\n").unwrap();
    git(&repo, &["remote", "remove", "origin"]);
    git(&repo, &["worktree", "add", "-q", "main", "main"]);
    let main = repo.join("main");
    let log = k.home.path().join("scripts.log");
    fs::create_dir(main.join(".kitchen")).unwrap();
    for script in ["on-open", "on-close"] {
        fs::write(
            main.join(format!(".kitchen/{script}.sh")),
            format!("echo \"{script} $KITCHEN_NAME $(basename \"$PWD\") $(basename \"$KITCHEN_SOURCE\")\" >> '{}'\n[ -f \"$KITCHEN_SOURCE/.kitchen/clean\" ] && rm -rf out\ntrue\n", log.display()),
        )
        .unwrap();
    }
    let run = |dir: &Path, args: &[&str]| k.command().current_dir(dir).args(args).output().unwrap();
    let call = |dir: &Path, args: &[&str]| {
        let out = run(dir, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let scripts = || fs::read_to_string(&log).unwrap_or_default();
    let wiki = format!(
        "repo-{}",
        &runtime::path_id(&fs::canonicalize(&repo).unwrap())[..8]
    );
    let id = "repo";

    // The main kitchen, then gui on a new branch beside it. A broken kitchen.json refuses the
    // first open after its one-time setup, which the corrected retry doesn't repeat.
    let global = write_global(&k, "{");
    assert!(!run(&main, &["open", "--detach"]).status.success());
    fs::remove_file(&global).unwrap();
    let opened = call(&main, &["open", "--detach"]);
    assert!(
        opened["wiki_created"]
            .as_str()
            .unwrap()
            .ends_with(&format!("wiki/{wiki}"))
    );
    // Settings, like the scripts, come from the source checkout.
    let settings = main.join(".kitchen/config.toml");
    fs::write(&settings, "permissions = \"yolo\"\n").unwrap();
    let opened = call(&main, &["open", "gui", "--detach"]);
    assert!(
        opened.get("wiki_created").is_none(),
        "gui shares main's wiki"
    );
    let gui = repo.join("gui");
    assert_eq!(git(&gui, &["branch", "--show-current"]), "gui");
    let config = call(&gui, &["config"]);
    assert_eq!(config["permissions"], "yolo");
    assert_eq!(
        fs::canonicalize(config["source"].as_str().unwrap()).unwrap(),
        fs::canonicalize(&settings).unwrap()
    );
    assert_eq!(call(&gui, &["status"])["agents"][0]["permissions"], "yolo");
    let names = |s: &Value| -> Vec<String> {
        s["kitchens"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let listed = names(&call(&main, &["ls"]));
    assert!(
        listed.contains(&format!("{id}-main")) && listed.contains(&format!("{id}-gui")),
        "{listed:?}"
    );
    let resumed = call(&main, &["open", "gui", "--resume", "--detach"]);
    assert_eq!(resumed["already_running"], true);
    assert_eq!(
        call(&repo.join("gui"), &["open", "--resume", "--detach"])["already_running"],
        true
    );
    assert_eq!(
        call(&main, &["--kitchen", "gui", "status"])["kitchen"]["name"],
        format!("{id}-gui")
    );
    assert_eq!(
        scripts(),
        format!("on-open {id}-main main main\non-open {id}-gui gui main\n")
    );

    // An existing branch gets a worktree; an unrelated folder is refused and nothing is created.
    git(&main, &["branch", "feat"]);
    call(&main, &["open", "feat", "--detach"]);
    assert_eq!(
        git(&repo.join("feat"), &["branch", "--show-current"]),
        "feat"
    );
    fs::create_dir(repo.join("junk")).unwrap();
    let refused = run(&main, &["open", "junk", "--detach"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("isn't a worktree of this repo"));
    assert!(
        !names(&call(&main, &["ls"]))
            .iter()
            .any(|n| n.ends_with("junk"))
    );

    // A worktree made by hand is never removed by close.
    git(&main, &["worktree", "add", "-q", "-b", "hand", "../hand"]);
    call(&main, &["open", "hand", "--detach"]);
    let closed = call(&main, &["--kitchen", "hand", "close"]);
    assert!(closed.get("worktree").is_none());
    assert!(repo.join("hand").is_dir());

    // Inside an agent of the main kitchen, open NAME still opens NAME's kitchen.
    let main_home = fs::read_dir(k.home.path().join("kitchens"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            fs::read_to_string(p.join("project.json"))
                .unwrap()
                .contains(&format!("\"{id}-main\""))
        })
        .unwrap();
    let out = k
        .command()
        .current_dir(&main)
        .env("KITCHEN_INSTANCE", &main_home)
        .args(["open", "agent", "--detach"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        call(&main, &["--kitchen", "agent", "status"])["kitchen"]["name"],
        format!("{id}-agent")
    );
    assert_eq!(
        call(&main, &["status"])["kitchen"]["name"],
        format!("{id}-main")
    );

    // Close keeps a dirty worktree and removes a clean one with unpushed commits, keeping its branch.
    fs::write(gui.join("draft.txt"), "work").unwrap();
    let closed = call(&main, &["--kitchen", "gui", "close"]);
    assert_eq!(closed["worktree"]["removed"], false);
    assert!(
        closed["worktree"]["reason"]
            .as_str()
            .unwrap()
            .contains("uncommitted")
    );
    assert!(gui.join("draft.txt").exists());
    let feat = repo.join("feat");
    git(&feat, &["commit", "-q", "--allow-empty", "-m", "unpushed"]);
    let closed = call(&main, &["--kitchen", "feat", "close"]);
    assert_eq!(closed["worktree"]["removed"], true);
    assert!(!feat.exists());
    assert!(git(&main, &["branch", "--list", "feat"]).contains("feat"));
    assert!(scripts().contains(&format!("on-close {id}-gui gui main\n")));
    assert!(scripts().contains(&format!("on-close {id}-feat feat main\n")));
    // A closed kitchen is gone; the kitchen whose worktree close kept is gone too.
    for name in ["feat", "gui"] {
        let out = run(&main, &["--kitchen", name, "ticket", "sous", "hello"]);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            error.contains(&format!("unknown kitchen: {name}")),
            "{error}"
        );
    }

    // After removal, a worktree made by hand at the same path isn't kitchen's to remove.
    git(&main, &["worktree", "add", "-q", "../feat", "feat"]);
    call(&main, &["open", "feat", "--detach"]);
    let closed = call(&main, &["--kitchen", "feat", "close"]);
    assert!(closed.get("worktree").is_none(), "{closed}");
    assert!(feat.is_dir());
    // Only an open that runs git worktree add makes it kitchen's again.
    git(&main, &["worktree", "remove", "../feat"]);
    call(&main, &["open", "feat", "--detach"]);
    assert_eq!(
        call(&main, &["--kitchen", "feat", "close"])["worktree"]["removed"],
        true
    );

    // Ignored files keep the worktree, unless on-close.sh cleans them up first.
    call(&main, &["open", "built", "--detach"]);
    let built = repo.join("built");
    fs::write(built.join(".gitignore"), "out/\n").unwrap();
    git(&built, &["add", ".gitignore"]);
    git(&built, &["commit", "-q", "-m", "ignore out"]);
    fs::create_dir(built.join("out")).unwrap();
    fs::write(built.join("out/app.db"), "data").unwrap();
    let closed = call(&main, &["--kitchen", "built", "close"]);
    assert_eq!(closed["worktree"]["removed"], false);
    assert!(
        closed["worktree"]["reason"]
            .as_str()
            .unwrap()
            .contains("out/"),
        "{closed}"
    );
    assert!(built.join("out/app.db").exists());
    git(&main, &["worktree", "remove", "--force", "../built"]);
    call(&main, &["open", "built", "--detach"]);
    fs::create_dir(built.join("out")).unwrap();
    fs::write(main.join(".kitchen/clean"), "").unwrap();
    let closed = call(&main, &["--kitchen", "built", "close"]);
    fs::remove_file(main.join(".kitchen/clean")).unwrap();
    assert_eq!(closed["worktree"]["removed"], true, "{closed}");
    assert!(!built.exists());

    // A detached HEAD that no branch or tag contains is kept.
    call(&main, &["open", "loose", "--detach"]);
    let loose = repo.join("loose");
    git(&loose, &["checkout", "-q", "--detach"]);
    git(
        &loose,
        &["commit", "-q", "--allow-empty", "-m", "only here"],
    );
    let closed = call(&main, &["--kitchen", "loose", "close"]);
    assert_eq!(closed["worktree"]["removed"], false);
    assert!(
        closed["worktree"]["reason"]
            .as_str()
            .unwrap()
            .contains("detached HEAD")
    );
    assert!(loose.is_dir());

    // Outside git, open NAME fails and creates nothing.
    let before = fs::read_dir(k.home.path().join("kitchens"))
        .unwrap()
        .count();
    let refused = run(&k.cwd, &["open", "x", "--detach"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("needs a git work tree"));
    assert!(!k.cwd.parent().unwrap().join("x").exists());
    assert_eq!(
        fs::read_dir(k.home.path().join("kitchens"))
            .unwrap()
            .count(),
        before
    );
}

/// A kitchen run from an installed copy of the binary; `update` then swaps
/// that copy for a signed release served locally.
fn installed_kitchen(k: Kitchen) -> (Kitchen, PathBuf) {
    let bin = k.home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let exe = bin.join("kitchen");
    release::write_executable(
        &exe,
        &fs::read(env!("CARGO_BIN_EXE_kitchen")).unwrap(),
        "700",
    );
    (k, exe)
}

fn update_command(
    k: &Kitchen,
    exe: &Path,
    releases: &release::Releases,
    build: Option<u64>,
) -> Command {
    let mut command = k.command_with(exe);
    command
        .arg("update")
        .env("KITCHEN_TEST_UPDATE_URL", &releases.url)
        .env("KITCHEN_TEST_RELEASE_KEY", releases.key.public());
    if let Some(build) = build {
        command.env("KITCHEN_TEST_BUILD", build.to_string());
    }
    command
}

fn update(k: &Kitchen, exe: &Path, releases: &release::Releases, build: Option<u64>) -> Output {
    update_command(k, exe, releases, build).output().unwrap()
}

/// Runs a command line the update printed, from `cwd`, without the harness's KITCHEN_HOME.
fn run_printed(k: &Kitchen, cwd: &Path, line: &str) -> Output {
    let mut command = k.command_with(Path::new("sh"));
    command.env_remove("KITCHEN_HOME").current_dir(cwd);
    command.args(["-c", line]).output().unwrap()
}

#[test]
fn update_restarts_every_kitchen_from_the_new_binary_before_checking_any() {
    let (k, exe) = installed_kitchen(Kitchen::new());
    let other = k.home.path().join("other folder");
    fs::create_dir(&other).unwrap();
    let run = |cwd: &Path, args: &[&str]| -> Value {
        let out = k
            .command_with(&exe)
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap_or(Value::Null)
    };
    for cwd in [&k.cwd, &other] {
        run(cwd, &["open", "--detach"]);
    }
    let mut homes: Vec<PathBuf> = fs::read_dir(k.home.path().join("kitchens"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    homes.sort();
    // The kitchen restarted first gets a check that waits until the test ends it.
    let slow = &homes[0];
    let first = run(&k.cwd, &["status"])["kitchen_id"].clone();
    let (cwd, next) = if slow.ends_with(first.as_str().unwrap()) {
        (k.cwd.as_path(), other.as_path())
    } else {
        (other.as_path(), k.cwd.as_path())
    };
    let status = || run(cwd, &["status", "--full"]);
    run(cwd, &["hire", "worker"]);
    let start = Instant::now();
    let mailbox = |state: &Value| {
        let execution = agent(state, "worker")["execution"]
            .as_str()
            .unwrap_or_default();
        slow.join("agents").join(execution).join("mailbox/ready")
    };
    let state = loop {
        let state = status();
        if agent(&state, "worker")["ready"] == true && mailbox(&state).exists() {
            break state;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{state}");
        thread::sleep(Duration::from_millis(30));
    };
    let pid = state["supervisor_pid"].as_i64().unwrap();
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    wait_for_exit(pid);
    fs::remove_file(mailbox(&state)).unwrap();
    let path = slow.join("state.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let due = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 600;
    let worker = &mut saved["agents"]["worker"];
    (
        worker["paused"],
        worker["ready"],
        worker["startup_deadline"],
    ) = (json!("rate limited"), json!(false), json!(due));
    fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    // The sous is still running, so open only starts the supervisor.
    k.command_with(&exe)
        .args(["open", "--detach"])
        .current_dir(cwd)
        .output()
        .unwrap();

    // The release logs how it is run, then runs this build.
    let real = Path::new(env!("CARGO_BIN_EXE_kitchen"));
    let log = k.home.path().join("release.log");
    let script = format!(
        "#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
        log.display(),
        real.display()
    );
    let releases = release::Releases::new();
    releases.release(42, script.as_bytes());
    let old = run(next, &["status", "--full"])["supervisor_pid"].clone();
    assert!(old.is_i64(), "{old}");
    let mut updating = update_command(&k, &exe, &releases, Some(41))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The other kitchen is restarted while the first one's check still waits.
    let start = Instant::now();
    let pid = || {
        let out = k
            .command()
            .args(["status", "--full"])
            .current_dir(next)
            .output()
            .unwrap();
        // Between the stop and the start the kitchen is briefly not open.
        serde_json::from_slice::<Value>(&out.stdout).unwrap_or_default()["supervisor_pid"].clone()
    };
    while [Value::Null, old.clone()].contains(&pid()) {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the next kitchen was not restarted while the first check waited"
        );
        thread::sleep(Duration::from_millis(50));
    }
    // The check waits on the paused worker that never checked in; it can't end on its own.
    thread::sleep(Duration::from_secs(1));
    assert!(
        updating.try_wait().unwrap().is_none(),
        "the check did not wait for the paused worker"
    );
    let worker: i32 = agent(&state, "worker")["handle"]["Hosted"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    unsafe { libc::kill(worker, libc::SIGKILL) };
    let out = updating.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["restarted"].as_array().unwrap().len(), 2, "{answer}");
    let warnings = answer["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{answer}");
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .contains("worker can't take tickets"),
        "{answer}"
    );
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "update --restart-supervisors\n"
    );
}

/// A kitchen whose new supervisor can't start stays stopped; the warning says how to resume it.
#[test]
fn update_tells_how_to_resume_a_kitchen_whose_new_supervisor_cannot_start() {
    let (k, exe) = installed_kitchen(Kitchen::new());
    let out = k
        .command_with(&exe)
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(out.status.success());
    k.wait(|s| agent(s, "sous")["ready"] == true);
    // The new supervisor's log can't be opened.
    let log = k.instance().join("supervisor.log");
    fs::rename(&log, log.with_extension("old")).unwrap();
    fs::create_dir(&log).unwrap();
    let releases = release::Releases::new();
    releases.release(42, &fs::read(&exe).unwrap());
    let out = update(&k, &exe, &releases, Some(41));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["restarted"], json!([]), "{answer}");
    assert_eq!(answer["finished"], false, "{answer}");
    assert_eq!(answer["not_restarted"], json!(["plain folder"]), "{answer}");
    let warning = answer["warnings"][0].as_str().unwrap();
    let (_, open) = warning
        .split_once("If a kitchen stayed stopped, run ")
        .unwrap();
    let open = open.strip_suffix(" in its folder").unwrap();

    fs::remove_dir(&log).unwrap();
    let out = run_printed(&k, &k.cwd, &format!("{open} --detach"));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    k.wait(|s| agent(s, "sous")["ready"] == true);
}

/// When the installed release can't restart the kitchens, the update fails and keeps the
/// release; the command it suggests then restarts them.
#[test]
fn update_fails_loudly_when_the_new_binary_cannot_restart_the_kitchens() {
    let (k, exe) = installed_kitchen(Kitchen::new());
    let out = k
        .command_with(&exe)
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let before = k.wait(|s| agent(s, "sous")["ready"] == true);
    // The release fails its first run, then runs this build.
    let real = Path::new(env!("CARGO_BIN_EXE_kitchen"));
    let failed = k.home.path().join("failed-once");
    let script = format!(
        "#!/bin/sh\nif [ ! -e '{0}' ]; then touch '{0}'; echo 'cannot start' >&2; exit 3; fi\nexec '{1}' \"$@\"\n",
        failed.display(),
        real.display()
    );
    let releases = release::Releases::new();
    releases.release(42, script.as_bytes());
    let out = update(&k, &exe, &releases, Some(41));
    assert_eq!(out.status.code(), Some(1));
    let error = String::from_utf8_lossy(&out.stderr);
    let (_, restart) = error.split_once(" old build; run ").unwrap();
    let (restart, _) = restart
        .split_once(" to restart every running kitchen")
        .unwrap();
    let cargo = env!("CARGO_PKG_VERSION");
    for part in [
        format!("ERR_KITCHEN kitchen updated from v{cargo}-41 to v{cargo}-42, "),
        format!(
            "{} update --restart-supervisors failed: exit status: 3: cannot start",
            exe.display()
        ),
    ] {
        assert!(error.contains(&part), "{part:?} not in {error}");
    }
    assert_eq!(
        fs::read(&exe).unwrap(),
        script.as_bytes(),
        "the release stays installed"
    );
    assert_eq!(
        k.call(&["status", "--full"])["supervisor_pid"],
        before["supervisor_pid"]
    );

    // Run twice: a second run, like one after a partial restart, restarts the new supervisor.
    let mut last = before["supervisor_pid"].clone();
    for _ in 0..2 {
        let out = run_printed(&k, &k.cwd, restart);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            answer,
            json!({"restarted": [before["kitchen"]["name"]], "warnings": []})
        );
        let pid = k.call(&["status", "--full"])["supervisor_pid"].clone();
        assert_ne!(pid, last);
        last = pid;
    }
}

#[test]
fn a_cook_whose_folder_is_gone_keeps_running_until_it_is_back() {
    let k = Kitchen::new();
    k.open();
    let folder = k.home.path().join("worktree");
    fs::create_dir(&folder).unwrap();
    k.call(&["hire", "worker", "--cwd", folder.to_str().unwrap()]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
    let state = kill_supervisor(&k);
    let old = agent(&state, "worker");
    let execution = old["execution"].as_str().unwrap().to_owned();
    fs::remove_dir_all(k.instance().join("agents").join(&execution).join("mailbox")).unwrap();
    fs::remove_dir_all(&folder).unwrap();
    k.command().args(["open", "--detach"]).output().unwrap();
    let state = k.wait(|s| agent(s, "worker")["blocked"].is_object());
    let worker = agent(&state, "worker");
    assert!(
        (worker["blocked"]["reason"].as_str().unwrap()).contains("no longer exists"),
        "{worker}"
    );
    assert_eq!(worker["execution"], execution.as_str());
    let process = old["handle"]["Hosted"].as_str().unwrap().parse().unwrap();
    assert!(
        unsafe { libc::kill(process, 0) } == 0,
        "the old session keeps running"
    );
    fs::create_dir(&folder).unwrap();
    let state = k.wait(|s| agent(s, "worker")["ready"] == true);
    let worker = agent(&state, "worker");
    assert_ne!(worker["execution"], execution.as_str());
    assert!(worker["blocked"].is_null() && worker["session"] == old["session"]);
}

#[test]
fn a_relaunch_that_fails_after_the_stop_says_how_to_recover() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    let state = k.wait(|s| agent(s, "worker")["ready"] == true);
    let pid = state["supervisor_pid"].as_i64().unwrap();
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    wait_for_exit(pid);
    let execution = agent(&state, "worker")["execution"].as_str().unwrap();
    fs::remove_dir_all(k.instance().join("agents").join(execution).join("mailbox")).unwrap();
    // Nothing checked before the stop catches a launch folder kitchen can't make; the cook's
    // launch fails on it.
    use std::os::unix::fs::PermissionsExt;
    let agents = k.instance().join("agents");
    let mode = |m| fs::set_permissions(&agents, fs::Permissions::from_mode(m)).unwrap();
    mode(0o500);
    k.command().args(["open", "--detach"]).output().unwrap();
    let state = k.wait(|s| agent(s, "worker")["blocked"].is_object());
    mode(0o700);
    let reason = agent(&state, "worker")["blocked"]["reason"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        reason.contains("but the restart failed: ") && reason.contains("ermission denied"),
        "{reason}"
    );
    assert!(reason.ends_with("Run kitchen open --resume to start it again with its conversation."));
    assert!(!reason.contains("/reload-plugins"));
}

#[test]
fn restart_resumes_one_held_cook_and_leaves_the_rest_running() {
    let k = Kitchen::new();
    k.open();
    for name in ["worker", "other"] {
        k.call(&["hire", name]);
        k.wait(|s| agent(s, name)["ready"] == true);
    }
    // Held as a cook from before the delivery mod is, once its released turn was never seen to end.
    let before = kill_supervisor(&k);
    let old = agent(&before, "worker").clone();
    let execution = old["execution"].as_str().unwrap();
    fs::remove_dir_all(k.instance().join("agents").join(execution).join("mailbox")).unwrap();
    let path = k.instance().join("state.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let worker = &mut state["agents"]["worker"];
    worker["ready"] = json!(false);
    worker["released"] = json!("p0");
    worker["blocked"] =
        json!({"id": "startup", "kind": "startup", "reason": "held", "since": 1, "reported": true});
    fs::write(&path, state.to_string()).unwrap();
    k.command().args(["open", "--detach"]).output().unwrap();
    thread::sleep(Duration::from_millis(1500));
    let held = k.call(&["status", "--full"]);
    assert_eq!(agent(&held, "worker")["execution"], execution);
    assert!(agent(&held, "worker")["blocked"].is_object());

    assert_eq!(k.call(&["restart", "worker"])["restarting"], "worker");
    let after = k.wait(|s| agent(s, "worker")["ready"] == true);
    let new = agent(&after, "worker");
    assert_ne!(new["execution"], execution);
    assert_eq!(new["session"], old["session"]);
    assert!(new["blocked"].is_null(), "{new}");
    for name in ["sous", "other"] {
        let kept = |s: &Value| agent(s, name)["execution"].clone();
        assert_eq!(kept(&after), kept(&before), "{name}");
    }
    let id = k.call(&["ticket", "worker", "after the restart"])["ticket"].clone();
    k.wait(|s| {
        let mut reports = s["reports"].as_array().unwrap().iter();
        reports.any(|r| r["ticket"] == id)
    });
    // It isn't held any more.
    let again = k.command().args(["restart", "worker"]).output().unwrap();
    let error = String::from_utf8_lossy(&again.stderr);
    assert!(
        !again.status.success() && error.contains("isn't held"),
        "{error}"
    );
}

#[test]
fn a_live_claude_from_before_the_mod_is_resumed_on_it_once() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    let before = k.wait(|s| agent(s, "worker")["ready"] == true);
    let old = agent(&before, "worker").clone();
    let restart = |k: &Kitchen| {
        let pid = k.call(&["status", "--full"])["supervisor_pid"]
            .as_i64()
            .unwrap() as i32;
        unsafe { libc::kill(pid, libc::SIGKILL) };
        wait_for_exit(pid.into());
    };
    // A session launched by a build without the mod has no mailbox.
    restart(&k);
    fs::write(k.instance().join("slow-exit"), "2").unwrap();
    let agents = k.instance().join("agents");
    let execution = |s: &Value, n: &str| agent(s, n)["execution"].as_str().unwrap().to_owned();
    for name in ["sous", "worker"] {
        fs::remove_dir_all(agents.join(execution(&before, name)).join("mailbox")).unwrap();
    }
    k.command().args(["open", "--detach"]).output().unwrap();
    // The sous, then the cook; an open --resume arrives while each old one is exiting.
    for name in ["sous", "worker"] {
        k.wait(|s| agent(s, name)["handle"]["Terminal"].is_object());
        k.call(&["open", "--resume", "--detach"]);
    }
    let after = k.wait(|s| {
        ["sous", "worker"]
            .iter()
            .all(|n| agent(s, n)["ready"] == true)
    });
    let new = agent(&after, "worker");
    // Each old process had exited before the new one started on the same conversation.
    let modified = |path: PathBuf| fs::metadata(path).unwrap().modified().unwrap();
    for name in ["sous", "worker"] {
        let old_exit = modified(agents.join(execution(&before, name)).join("exited"));
        let new_start = modified(
            agents
                .join(execution(&after, name))
                .join("launch-args.json"),
        );
        assert!(old_exit <= new_start, "{name}");
    }
    let args = fs::read_to_string(
        agents
            .join(new["execution"].as_str().unwrap())
            .join("launch-args.json"),
    )
    .unwrap();
    assert!(
        args.contains(&format!(
            r#""--resume", "{}""#,
            old["session"].as_str().unwrap()
        )),
        "{args}"
    );
    let id = k.call(&["ticket", "worker", "after the relaunch"])["ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == id)
    });
    // It has a mailbox now, so a later restart before its check-in does not relaunch it again.
    restart(&k);
    fs::remove_file(
        agents
            .join(new["execution"].as_str().unwrap())
            .join("mailbox/ready"),
    )
    .unwrap();
    k.command().args(["open", "--detach"]).output().unwrap();
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        agent(&k.call(&["status", "--full"]), "worker")["execution"],
        new["execution"]
    );
}

#[test]
fn update_waits_for_the_lifecycle_lock_a_stopping_supervisor_still_holds() {
    let k = Kitchen::new();
    k.open();
    let name = k.call(&["status", "--full"])["kitchen"]["name"].clone();
    let _old = replace_supervisor(
        &k,
        r#"{"version":1}"#,
        Some(("KITCHEN_TEST_TERM_LINGERS", "1000")),
    );
    let answer = k.call(&["update", "--restart-supervisors"]);
    assert_eq!(answer, json!({"restarted": [name], "warnings": []}));
    assert!(k.call(&["status", "--full"])["supervisor_pid"].is_i64());
}

#[test]
fn update_restarts_running_supervisors_and_keeps_agents() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let (k, exe) = installed_kitchen(Kitchen::new());
    let out = k
        .command_with(&exe)
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    k.wait(|s| agent(s, "sous")["ready"] == true);
    k.call(&["hire", "worker"]);
    let before = k.wait(|s| agent(s, "worker")["ready"] == true);
    let old_supervisor = before["supervisor_pid"].as_i64().unwrap() as i32;
    let pids: Vec<i32> = ["sous", "worker"]
        .iter()
        .map(|name| {
            agent(&before, name)["handle"]["Hosted"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    let releases = release::Releases::new();
    let tag = releases.release(42, &fs::read(&exe).unwrap());
    let inode = fs::metadata(&exe).unwrap().ino();

    let out = update(&k, &exe, &releases, Some(41));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    let name = before["kitchen"]["name"].clone();
    assert_eq!(
        answer,
        json!({"updated": true, "from": format!("v{}-41", env!("CARGO_PKG_VERSION")), "to": tag, "restarted": [name], "finished": true})
    );
    let installed = fs::metadata(&exe).unwrap();
    assert_ne!(
        installed.ino(),
        inode,
        "the binary is renamed over, not rewritten"
    );
    assert_eq!(installed.permissions().mode() & 0o777, 0o755);

    let after = k.call(&["status", "--full"]);
    let new_supervisor = after["supervisor_pid"].as_i64().unwrap() as i32;
    assert_ne!(new_supervisor, old_supervisor);
    assert_ne!(
        unsafe { libc::kill(old_supervisor, 0) },
        0,
        "the old supervisor exited"
    );
    for (name, pid) in ["sous", "worker"].iter().zip(pids) {
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "{name} is still running");
        assert_eq!(
            agent(&after, name)["execution"],
            agent(&before, name)["execution"],
            "{name} was not relaunched"
        );
    }
    let id = k.call(&["ticket", "worker", "work after the update"])["ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    let state = k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == id)
    });
    assert_eq!(state["reports"][0]["outcome"], "completed");

    // The installed kitchen is current, but the supervisor still says it is build 41.
    let again = || -> Value {
        let out = update(&k, &exe, &releases, Some(42));
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let answer = again();
    assert_eq!(answer["updated"], false);
    assert_eq!(answer["restarted"], json!([]));
    assert_eq!(answer["finished"], false, "{answer}");
    assert_eq!(answer["not_restarted"], json!(["plain folder"]), "{answer}");
    assert_eq!(
        k.call(&["status", "--full"])["supervisor_pid"],
        new_supervisor
    );

    // The command it prints restarts the kitchen on build 42, and the next update leaves it alone.
    let warning = answer["warnings"][0].as_str().unwrap();
    let (_, restart) = warning.split_once("; run ").unwrap();
    let (restart, _) = restart.split_once(" to restart every").unwrap();
    let restart = format!("export KITCHEN_TEST_BUILD=42; {restart}");
    let out = run_printed(&k, &k.cwd, &restart);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let current = k.call(&["status", "--full"])["supervisor_pid"].clone();
    assert_ne!(current, new_supervisor);
    let answer = again();
    assert_eq!(answer["finished"], true, "{answer}");
    assert_eq!(answer["restarted"], json!([]));
    assert!(answer.get("not_restarted").is_none(), "{answer}");
    assert!(answer.get("warnings").is_none(), "{answer}");
    assert_eq!(k.call(&["status", "--full"])["supervisor_pid"], current);
}

#[test]
fn version_shows_the_build_in_parentheses() {
    let k = Kitchen::new();
    let cargo = env!("CARGO_PKG_VERSION");
    for (build, shown) in [(Some("2042"), "2042"), (None, "local")] {
        let mut command = k.command();
        command.arg("--version");
        if let Some(build) = build {
            command.env("KITCHEN_TEST_BUILD", build);
        }
        let out = command.output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("kitchen {cargo} ({shown})\n")
        );
    }
}

#[test]
fn update_refuses_a_local_build_before_downloading() {
    let (k, exe) = installed_kitchen(Kitchen::new());
    let releases = release::Releases::new();
    releases.release(42, b"a newer kitchen");
    let original = fs::read(&exe).unwrap();
    let out = update(&k, &exe, &releases, None);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("local build"), "{stderr}");
    assert!(
        stderr
            .trim_end()
            .ends_with("with curl -fsSL https://github.com/plow-pbc/kitchen/releases/latest/download/install.sh | sh"),
        "{stderr}"
    );
    assert_eq!(*releases.requests.lock().unwrap(), 0);
    assert_eq!(fs::read(&exe).unwrap(), original);
}

#[test]
fn plain_clone_worktree_kitchen_is_named_after_the_clone() {
    let k = Kitchen::new();
    let src = k.home.path().join("src");
    let app = src.join("app");
    fs::create_dir_all(&app).unwrap();
    git(&app, &["init", "-q", "-b", "main"]);
    git(&app, &["commit", "-q", "--allow-empty", "-m", "seed"]);
    git(
        &app,
        &["remote", "add", "origin", "git@github.com:o/backend.git"],
    );
    git(&app, &["worktree", "add", "-q", "-b", "inner", "inner"]);
    let run = |dir: &Path, args: &[&str]| k.command().current_dir(dir).args(args).output().unwrap();
    let call = |dir: &Path, args: &[&str]| {
        let out = run(dir, args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    // From the clone, a sibling or a nested worktree, NAME is CLONE-NAME beside the clone.
    for (from, name) in [("app", "gui"), ("app-gui", "api"), ("app/inner", "web")] {
        let from = src.join(from);
        call(&from, &["open", name, "--detach"]);
        assert_eq!(
            git(
                &src.join(format!("app-{name}")),
                &["branch", "--show-current"]
            ),
            name
        );
        let status = call(&from, &["--kitchen", name, "status"]);
        assert_eq!(status["kitchen"]["name"], format!("backend-app-{name}"));
    }
    assert_eq!(
        call(&app, &["--kitchen", "gui", "close"])["worktree"]["removed"],
        true
    );
    let out = run(
        &src.join("app-api"),
        &["--kitchen", "gui", "ticket", "sous", "hi"],
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown kitchen: gui"));
    for name in ["feat/x", ".", "..", ""] {
        let out = run(&app, &["open", name, "--detach"]);
        assert!(String::from_utf8_lossy(&out.stderr).contains("must be one folder name"));
    }
}

#[test]
fn ticket_to_a_closed_kitchen_says_it_is_gone() {
    let k = Kitchen::new();
    let other = k.home.path().join("other folder");
    fs::create_dir(&other).unwrap();
    let opened = k
        .command()
        .current_dir(&other)
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(opened.status.success());
    let closed = k
        .command()
        .current_dir(&other)
        .arg("close")
        .output()
        .unwrap();
    assert!(closed.status.success());
    k.open();
    let out = k
        .command()
        .args(["ticket", "sous", "hello", "--kitchen", "other folder"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains(
            "unknown kitchen: other folder; run kitchen open from that project folder first"
        ),
        "{error}"
    );
    assert_eq!(k.call(&["ls"])["kitchens"].as_array().unwrap().len(), 1);
}

#[test]
fn attach_without_a_name_opens_the_whole_kitchen_from_anywhere() {
    let k = Kitchen::new();
    k.open();
    let status = k.call(&["status"]);
    assert_eq!(status["attach_command"], "'echo' 'whole test kitchen'");
    let elsewhere = k.home.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let out = k
        .command()
        .current_dir(&elsewhere)
        .args(["attach", "--kitchen", "plain folder"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"whole test kitchen\n");
}

/// Runs a command kitchen printed for a person, as their shell would, from `dir`.
fn in_shell(k: &Kitchen, command: &str, dir: &Path) -> std::process::Output {
    let binary = format!("'{}'", env!("CARGO_BIN_EXE_kitchen"));
    let mut sh = k.command_with(Path::new("/bin/sh"));
    sh.current_dir(dir)
        .arg("-c")
        .arg(command.replacen("kitchen", &binary, 1));
    sh.output().unwrap()
}

/// Runs the CLI with a terminal on stdin and stdout captured.
fn on_terminal(mut command: Command) -> std::process::Output {
    use std::os::fd::FromRawFd;
    let (mut controller, mut terminal) = (0, 0);
    let opened = unsafe {
        libc::openpty(
            &mut controller,
            &mut terminal,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0);
    let controller = unsafe { std::fs::File::from_raw_fd(controller) };
    let terminal = unsafe { std::fs::File::from_raw_fd(terminal) };
    let output = command.stdin(Stdio::from(terminal)).output().unwrap();
    drop(controller);
    output
}

#[test]
fn open_on_a_running_kitchen_attaches_to_the_sous_from_a_terminal() {
    let k = Kitchen::new();
    let opened = k
        .command()
        .env("KITCHEN_TEST_ATTACH", "1")
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(opened.status.success());
    k.wait(|s| agent(s, "sous")["ready"] == true);
    let handle = agent(&k.call(&["status", "--full"]), "sous")["handle"]["Hosted"]
        .as_str()
        .unwrap()
        .to_owned();
    for args in [&["open"][..], &["open", "--resume"]] {
        let mut command = k.command();
        command.args(args);
        let out = on_terminal(command);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("attached {handle}\n"),
            "{args:?}"
        );
    }
    let mut command = k.command();
    command.args(["open", "--resume", "--detach"]);
    let detached: Value = serde_json::from_slice(&on_terminal(command).stdout).unwrap();
    assert_eq!(detached["already_running"], true);
    assert_eq!(k.call(&["open", "--resume"])["already_running"], true);
    let out = k.command().arg("open").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("kitchen already open"));
}

#[test]
fn foreground_open_passes_signals_to_its_sous_and_ends_as_it_did() {
    use std::os::unix::process::ExitStatusExt;
    // The test agent exits 0 on SIGTERM and dies of SIGHUP.
    for (signal, code, died_of) in [
        (libc::SIGTERM, Some(0), None),
        (libc::SIGHUP, None, Some(libc::SIGHUP)),
    ] {
        let k = Kitchen::new();
        let mut open = k
            .command()
            .arg("open")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let state = k.wait_for_sous();
        let handle = &agent(&state, "sous")["handle"]["Terminal"]["pid"];
        assert_eq!(
            handle.as_u64(),
            Some(open.id() as u64),
            "the handle is kitchen open"
        );
        let children = Command::new("pgrep")
            .args(["-P", &open.id().to_string(), "-f", "agent.py"])
            .output()
            .unwrap();
        let sous: i32 = String::from_utf8_lossy(&children.stdout)
            .trim()
            .parse()
            .unwrap();
        unsafe { libc::kill(open.id() as i32, signal) };
        let status = open.wait().unwrap();
        assert_eq!((status.code(), status.signal()), (code, died_of));
        assert_ne!(unsafe { libc::kill(sous, 0) }, 0, "its sous is gone");
    }
}

#[test]
fn the_test_agent_exits_on_a_stop_that_lands_in_a_destructor() {
    let k = Kitchen::new();
    let mut open = k
        .command()
        .arg("open")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let state = k.wait_for_sous();
    k.send(agent(&state, "sous"), "STOP_IN_DESTRUCTOR");
    assert_eq!(wait_to_exit(&mut open).code(), Some(0));
}

#[test]
fn one_ctrl_c_reaches_a_foreground_sous_once() {
    use std::os::{fd::FromRawFd, unix::process::CommandExt};
    let k = Kitchen::new();
    let (mut controller, mut terminal) = (0, 0);
    let opened = unsafe {
        libc::openpty(
            &mut controller,
            &mut terminal,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0);
    let mut controller = unsafe { fs::File::from_raw_fd(controller) };
    let terminal = unsafe { fs::File::from_raw_fd(terminal) };
    // A terminal nobody reads holds up the exit of a program that wrote to it.
    let mut screen = controller.try_clone().unwrap();
    thread::spawn(move || std::io::copy(&mut screen, &mut std::io::sink()));
    let mut command = k.command();
    command
        .arg("open")
        .stdin(terminal.try_clone().unwrap())
        .stdout(terminal.try_clone().unwrap())
        .stderr(terminal);
    // As in a shell: its own session, with the terminal as its controlling terminal and its
    // process group in the foreground.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut open = command.spawn().unwrap();
    let state = k.wait_for_sous();
    let execution = agent(&state, "sous")["execution"]
        .as_str()
        .unwrap()
        .to_owned();
    let interrupts = k
        .instance()
        .join("agents")
        .join(execution)
        .join("interrupts");
    controller.write_all(b"\x03").unwrap();
    let start = Instant::now();
    while !interrupts.exists() && start.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(30));
    }
    thread::sleep(Duration::from_millis(500));
    let count = fs::read_to_string(&interrupts).unwrap_or_default().len();
    unsafe { libc::kill(open.id() as i32, libc::SIGTERM) };
    open.wait().unwrap();
    assert_eq!(count, 1, "SIGINTs the sous got for one Ctrl-C");
}

#[test]
fn a_claude_nested_in_a_foreground_sous_cannot_take_over_its_session() {
    let k = Kitchen::new();
    let mut open = k
        .command()
        .arg("open")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let state = k.wait_for_sous();
    let sous = agent(&state, "sous").clone();
    k.send(&sous, "NESTED_SESSION");
    let execution = sous["execution"].as_str().unwrap();
    let ran = k
        .instance()
        .join("agents")
        .join(execution)
        .join("nested-ran");
    let start = Instant::now();
    while !ran.exists() {
        assert!(start.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(30));
    }
    // Give the supervisor time to take in the nested SessionStart, if it was let through.
    let start = Instant::now();
    let mut state = k.call(&["status", "--full"]);
    while agent(&state, "sous")["session"] == sous["session"]
        && start.elapsed() < Duration::from_secs(2)
    {
        thread::sleep(Duration::from_millis(50));
        state = k.call(&["status", "--full"]);
    }
    unsafe { libc::kill(open.id() as i32, libc::SIGTERM) };
    open.wait().unwrap();
    assert_eq!(agent(&state, "sous")["session"], sous["session"]);
    assert_eq!(agent(&state, "sous")["transcript"], sous["transcript"]);
}

#[test]
fn open_points_to_the_terminal_already_running_the_sous() {
    let k = Kitchen::new();
    let mut foreground = k
        .command()
        .arg("open")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !k
        .command()
        .args(["status"])
        .output()
        .unwrap()
        .status
        .success()
    {
        assert!(start.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(30));
    }
    // The supervisor answers status before the foreground open has registered the sous.
    let state = k.wait(|s| {
        s["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["agent"]["name"] == "sous" && a["agent"]["ready"] == true)
    });
    assert!(agent(&state, "sous")["handle"]["Terminal"].is_object());
    let piped = k.command().arg("open").output().unwrap();
    let mut command = k.command();
    command.arg("open");
    let terminal = on_terminal(command);
    unsafe { libc::kill(foreground.id() as i32, libc::SIGTERM) };
    foreground.wait().unwrap();
    for out in [piped, terminal] {
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("kitchen already open in another terminal; switch to that terminal"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

fn launch_args(k: &Kitchen, a: &Value) -> Vec<String> {
    let path = k
        .instance()
        .join("agents")
        .join(a["execution"].as_str().unwrap())
        .join("launch-args.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn yolo_reaches_the_sous_and_every_cook() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let global = k.home.path().join("config.toml");
    fs::write(&global, "permissions = \"yolo\"\n").unwrap();
    let config = k.call(&["open", "--detach"]);
    assert!(config.get("permissions").is_none(), "{config}");
    k.wait(|s| agent(s, "sous")["ready"] == true);
    let config = k.call(&["config"]);
    assert_eq!(config["permissions"], "yolo");
    assert_eq!(
        fs::canonicalize(config["source"].as_str().unwrap()).unwrap(),
        fs::canonicalize(&global).unwrap()
    );
    k.call(&["hire", "claude"]);
    k.call(&["hire", "codex", "--backend", "codex"]);
    let ticket = k.call(&["ticket", "codex", "WORK"])["ticket"].clone();
    let state = k.wait(|s| {
        agent(s, "claude")["ready"] == true
            && s["reports"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["ticket"] == ticket)
    });
    for name in ["sous", "claude"] {
        let a = agent(&state, name);
        assert_eq!(a["permissions"], "yolo");
        let args = launch_args(&k, a);
        assert!(
            args.contains(&"--dangerously-skip-permissions".into()),
            "{args:?}"
        );
        assert!(!args.contains(&"--permission-mode".into()), "{args:?}");
        let settings: Value = serde_json::from_slice(
            &fs::read(
                k.instance()
                    .join("agents")
                    .join(a["execution"].as_str().unwrap())
                    .join("settings.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(settings["skipDangerousModePermissionPrompt"], true);
    }
    let requests = mock.requests();
    let thread = requests
        .iter()
        .find(|r| r["method"] == "thread/start")
        .unwrap();
    assert_eq!(thread["params"]["approvalPolicy"], "never");
    assert_eq!(thread["params"]["sandbox"], "danger-full-access");
    let turns: Vec<_> = requests
        .iter()
        .filter(|r| r["method"] == "turn/start")
        .collect();
    assert_eq!(turns.len(), 2); // role, ticket
    for turn in turns {
        assert_eq!(turn["params"]["approvalPolicy"], "never");
        assert_eq!(
            turn["params"]["sandboxPolicy"],
            json!({"type":"dangerFullAccess"})
        );
    }
    let compact = k.call(&["status"]);
    for row in compact["agents"].as_array().unwrap() {
        assert_eq!(row["permissions"], "yolo", "{row}");
    }
}

#[test]
fn auto_is_the_default_and_hidden_from_status() {
    let k = Kitchen::new();
    k.open();
    assert_eq!(
        k.call(&["config"]),
        json!({"permissions":"auto","source":"default","host":"tmux","host_source":"default"})
    );
    k.call(&["hire", "claude"]);
    let state = k.wait(|s| agent(s, "claude")["ready"] == true);
    let args = launch_args(&k, agent(&state, "claude"));
    assert!(args.windows(2).any(|w| w == ["--permission-mode", "auto"]));
    assert!(!args.contains(&"--dangerously-skip-permissions".into()));
    let compact = k.call(&["status"]);
    for row in compact["agents"].as_array().unwrap() {
        assert!(row.get("permissions").is_none(), "{row}");
    }
}

#[test]
fn config_shows_the_host_and_the_file_that_chose_it() {
    let k = Kitchen::new();
    fs::create_dir(k.cwd.join(".kitchen")).unwrap();
    let project = k.cwd.join(".kitchen/config.toml");
    fs::write(&project, "host = \"bogus\"\n").unwrap();
    let out = k.command().args(["open", "--detach"]).output().unwrap();
    assert!(!out.status.success());
    fs::write(&project, "host = \"tmux\"\n").unwrap();
    let out = (k
        .command()
        .args(["open", "--detach", "--model", "astra"])
        .output())
    .unwrap();
    assert!(
        !out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    fs::write(&project, "host = \"rex\"\n").unwrap();
    k.open();
    let saved = || {
        let state: Value =
            serde_json::from_slice(&fs::read(k.instance().join("state.json")).unwrap()).unwrap();
        state["host"].clone()
    };
    assert_eq!(saved(), "rex", "the first open keeps the corrected setting");
    fs::write(&project, "host = \"tmux\"\n").unwrap();
    assert_eq!(k.call(&["config"])["host"], "tmux");
    k.call(&["hire", "claude"]);
    assert_eq!(saved(), "rex", "an open kitchen keeps its host");
    fs::write(&project, "host = \"rex\"\n").unwrap();
    let config = k.call(&["config"]);
    assert_eq!(
        (&config["host"], &config["source"]),
        (&json!("rex"), &json!("default"))
    );
    assert_eq!(
        fs::canonicalize(config["host_source"].as_str().unwrap()).unwrap(),
        fs::canonicalize(&project).unwrap()
    );
}

#[test]
fn broken_settings_refuse_open_and_hire_naming_the_file() {
    let k = Kitchen::new();
    let project = k.cwd.join(".kitchen/config.toml");
    fs::create_dir(k.cwd.join(".kitchen")).unwrap();
    let fails = |args: &[&str], key: &str| {
        let out = k.command().args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?} succeeded");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("config.toml"), "{error}");
        assert!(error.contains(key), "{error}");
    };
    fs::write(&project, "permissions = \"full\"\n").unwrap();
    fails(&["open", "--detach"], "permissions");
    fs::remove_file(&project).unwrap();
    k.open();
    fs::write(&project, "models = \"opus\"\n").unwrap();
    fails(&["hire", "claude"], "models");
    fails(&["config"], "models");
}

/// The mode a Codex request asks for.
fn codex_mode(request: &Value) -> &'static str {
    match request["params"]["approvalPolicy"].as_str() {
        Some("never") => "yolo",
        Some("on-request") => "auto",
        other => panic!("no approval policy {other:?} in {request}"),
    }
}

/// Asserts that every Codex `method` request in `requests` asks for `mode`, and that there is one.
fn assert_codex_mode(requests: &[Value], method: &str, mode: &str) {
    let sent: Vec<_> = requests.iter().filter(|r| r["method"] == method).collect();
    assert!(!sent.is_empty(), "no {method}");
    for r in sent {
        assert_eq!(codex_mode(r), mode, "{r}");
    }
}

#[test]
fn resume_restarts_stopped_agents_in_the_current_mode_and_running_ones_keep_theirs() {
    for (from, to) in [("auto", "yolo"), ("yolo", "auto")] {
        let k = Kitchen::new();
        let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
        let global = k.home.path().join("config.toml");
        fs::write(&global, format!("permissions = \"{from}\"\n")).unwrap();
        k.open();
        k.call(&["hire", "claude"]);
        k.call(&["hire", "codex", "--backend", "codex"]);
        let before =
            k.wait(|s| agent(s, "claude")["ready"] == true && agent(s, "codex")["ready"] == true);
        for name in ["sous", "claude", "codex"] {
            assert_eq!(agent(&before, name)["permissions"], from);
        }
        k.call(&["suspend"]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while runtime::socket_path(&k.instance(), "control.sock")
            .unwrap()
            .exists()
        {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        }
        fs::write(&global, format!("permissions = \"{to}\"\n")).unwrap();
        let suspended = mock.requests().len();
        k.call(&["open", "--resume", "--detach"]);
        let after = k.wait(|s| {
            ["sous", "claude", "codex"].iter().all(|n| {
                agent(s, n)["ready"] == true
                    && agent(s, n)["execution"] != agent(&before, n)["execution"]
            })
        });
        let saved: Value =
            serde_json::from_slice(&fs::read(k.instance().join("state.json")).unwrap()).unwrap();
        for name in ["sous", "claude", "codex"] {
            assert_eq!(agent(&after, name)["permissions"], to, "{name}");
            assert_eq!(saved["agents"][name]["permissions"], to, "{name}");
        }
        for name in ["sous", "claude"] {
            let args = launch_args(&k, agent(&after, name));
            let yolo = args.contains(&"--dangerously-skip-permissions".into());
            let auto = args.windows(2).any(|w| w == ["--permission-mode", "auto"]);
            assert_eq!(
                (yolo, auto),
                (to == "yolo", to == "auto"),
                "{name}: {args:?}"
            );
        }
        let ticket = k.call(&["ticket", "codex", "AFTER"])["ticket"].clone();
        k.wait(|s| {
            s["reports"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["ticket"] == ticket)
        });
        // Every resume of the stopped cook's thread, the first included, asks for the new mode.
        let resumed = mock.requests().split_off(suspended);
        assert_codex_mode(&resumed, "thread/resume", to);
        assert_codex_mode(&resumed, "turn/start", to);
        let compact = k.call(&["status"]);
        for row in compact["agents"].as_array().unwrap() {
            assert_eq!(
                row["permissions"].as_str(),
                (to == "yolo").then_some("yolo")
            );
        }

        // A restarted supervisor reconciles a running cook in the mode it started with.
        fs::write(&global, format!("permissions = \"{from}\"\n")).unwrap();
        let pid = k.call(&["status", "--full"])["supervisor_pid"]
            .as_i64()
            .unwrap();
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
        wait_for_exit(pid);
        let restarted = mock.requests().len();
        k.call(&["open", "--resume", "--detach"]);
        let running = k.call(&["status", "--full"]);
        for name in ["sous", "claude", "codex"] {
            assert_eq!(
                agent(&running, name)["execution"],
                agent(&after, name)["execution"]
            );
            assert_eq!(agent(&running, name)["permissions"], to, "{name}");
        }
        assert_codex_mode(&mock.requests().split_off(restarted), "thread/resume", to);
    }
}

/// A stand-in supervisor process, killed when the test ends even if it fails.
struct StandIn(std::process::Child);
impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Stops `k`'s supervisor and runs a stand-in from another release in its place: a real
/// `kitchen supervisor` process for this kitchen that answers every request with `reply`.
fn replace_supervisor(k: &Kitchen, reply: &str, on_term: Option<(&str, &str)>) -> StandIn {
    let pid = k.call(&["status", "--full"])["supervisor_pid"]
        .as_i64()
        .unwrap() as i32;
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let start = Instant::now();
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "supervisor did not stop"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let mut command = k.command();
    command
        .arg("supervisor")
        .env("KITCHEN_INSTANCE", k.instance())
        .env("KITCHEN_TEST_SUPERVISOR_REPLY", reply)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some((key, value)) = on_term {
        command.env(key, value);
    }
    let child = StandIn(command.spawn().unwrap());
    let socket = runtime::socket_path(&k.instance(), "control.sock").unwrap();
    while !socket.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "stand-in did not listen"
        );
        thread::sleep(Duration::from_millis(20));
    }
    child
}

#[test]
fn close_by_an_older_supervisor_warns_that_the_kitchen_was_not_deleted() {
    let k = Kitchen::new();
    k.open();
    let home = k.instance();
    let id = home.file_name().unwrap().to_string_lossy().into_owned();
    // An older build closes and stops its agents, but leaves deleting the kitchen to its CLI.
    let stand_in = replace_supervisor(
        &k,
        r#"{"version":2,"closed":true,"stopped":true,"warnings":[]}"#,
        None,
    );
    let closed = k.call(&["close"]);
    assert_eq!(
        closed["warnings"],
        json!([format!(
            "The kitchen wasn't deleted: its supervisor is from an older build. Run kitchen close --kitchen-id {id} again."
        )])
    );
    assert!(home.join("project.json").exists());
    drop(stand_in);
    // The retry starts a current supervisor, which deletes the kitchen.
    k.call(&["close", "--kitchen-id", &id]);
    assert!(!home.exists());
}

#[test]
fn ls_gives_a_running_kitchen_the_command_that_attaches_it_and_a_stopped_one_none() {
    let k = Kitchen::new();
    k.open();
    let listed = || k.call(&["ls"])["kitchens"][0].clone();
    let id = listed()["id"].as_str().unwrap().to_owned();
    let command = format!("kitchen attach --kitchen-id='{id}'");
    assert_eq!(listed()["attach_command"], command);
    // A sous opened in the foreground, with no cook hired, leaves the host nothing to attach: as status, ls offers none.
    let ls = k
        .command()
        .env("KITCHEN_TEST_NO_SESSION", "1")
        .arg("ls")
        .output()
        .unwrap();
    let foreground: Value = serde_json::from_slice(&ls.stdout).unwrap();
    assert_eq!(foreground["kitchens"][0]["attach_command"], Value::Null);
    let elsewhere = k.home.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let out = in_shell(&k, &command, &elsewhere);
    assert_eq!(
        out.stdout,
        b"whole test kitchen\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    k.call(&["suspend"]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while listed()["running"] == true {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(listed()["attach_command"], Value::Null);
}

/// Every file and folder under `dir`, with each file's content and modification time.
fn tree(dir: &Path) -> Vec<(PathBuf, Option<Vec<u8>>, std::time::SystemTime)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let modified = fs::symlink_metadata(&path).unwrap().modified().unwrap();
        if path.is_dir() {
            found.push((path.clone(), None, modified));
            found.extend(tree(&path));
        } else {
            found.push((path.clone(), fs::read(&path).ok(), modified));
        }
    }
    found.sort();
    found
}

#[test]
fn ls_tells_a_crashed_kitchen_from_a_suspended_one() {
    let k = Kitchen::new();
    k.open();
    let listed = || k.call(&["ls"])["kitchens"][0].clone();
    let running = listed();
    assert_eq!(running["lifecycle"], "running");
    assert_eq!(running["resumable"], true);
    let supervisor = &running["supervisor"];
    let pid = k.call(&["status", "--full"])["supervisor_pid"]
        .as_i64()
        .unwrap();
    assert_eq!(supervisor["pid"], pid);
    assert_eq!(supervisor["alive"], true);
    assert!(supervisor["started"].as_u64().unwrap() > 0);
    assert!(!supervisor["boot"].as_str().unwrap().is_empty());
    let version = k.command().arg("--version").output().unwrap().stdout;
    let version = String::from_utf8(version).unwrap();
    assert_eq!(
        version.trim(),
        format!("kitchen {}", supervisor["build"].as_str().unwrap())
    );
    assert_eq!(supervisor["formats"], json!({"request": 8, "state": 20}));
    assert_eq!(running["state_format"], 20);

    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    wait_for_exit(pid);
    let before = tree(k.home.path());
    let crashed = listed();
    assert_eq!(tree(k.home.path()), before, "ls changed something");
    assert_eq!(crashed["running"], false);
    assert_eq!(crashed["lifecycle"], "running");
    assert_eq!(crashed["resumable"], true);
    assert_eq!(crashed["supervisor"]["id"], supervisor["id"]);
    assert_eq!(crashed["supervisor"]["alive"], false);

    // The next supervisor is another one, and a suspend is not a crash.
    k.call(&["open", "--resume", "--detach"]);
    let resumed = listed();
    assert_eq!(resumed["lifecycle"], "running");
    assert_ne!(resumed["supervisor"]["id"], supervisor["id"]);
    assert_eq!(resumed["supervisor"]["alive"], true);
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    let suspended = listed();
    assert_eq!(suspended["lifecycle"], "suspended");
    assert_eq!(suspended["resumable"], true);
}

#[test]
fn ls_does_not_take_another_process_or_boot_for_the_supervisor() {
    let k = Kitchen::new();
    k.open();
    let pid = k.call(&["status", "--full"])["supervisor_pid"]
        .as_i64()
        .unwrap();
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    wait_for_exit(pid);
    let path = k.instance().join("state.json");
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    // A supervisor of another kitchen, whose identity is of a process that still runs.
    let other = Kitchen::new();
    other.open();
    let live = other.call(&["ls"])["kitchens"][0]["supervisor"].clone();
    let alive = |identity: &Value| {
        let mut state = saved.clone();
        state["supervisor"] = identity.clone();
        fs::write(&path, state.to_string()).unwrap();
        k.call(&["ls"])["kitchens"][0]["supervisor"]["alive"].clone()
    };
    assert_eq!(alive(&live), true);
    let mut reused = live.clone();
    reused["started"] = json!(live["started"].as_u64().unwrap() - 1);
    assert_eq!(alive(&reused), false);
    let mut rebooted = live.clone();
    rebooted["boot"] = json!("an-earlier-boot");
    assert_eq!(alive(&rebooted), false);
}

#[test]
fn ls_says_unknown_for_state_that_does_not_say_and_state_it_cannot_read() {
    let k = Kitchen::new();
    let home = k.home.path().join("kitchens/saved");
    fs::create_dir_all(&home).unwrap();
    let project = json!({"name": "plain folder", "cwd": fs::canonicalize(&k.cwd).unwrap()});
    fs::write(home.join("project.json"), project.to_string()).unwrap();
    let shown = || {
        let listed = k.call(&["ls"])["kitchens"][0].clone();
        assert_eq!(listed["running"], false);
        assert_eq!(listed["supervisor"], Value::Null);
        ["lifecycle", "resumable", "state_format"].map(|key| listed[key].clone())
    };
    assert_eq!(shown(), [json!("unknown"), json!(false), Value::Null]);
    let state = home.join("state.json");
    let old = include_str!("fixtures/v0/state.json");
    fs::write(&state, old).unwrap();
    assert_eq!(shown(), [json!("unknown"), json!(false), json!(0)]);
    // The newest state from before the lifecycle was recorded.
    let mut value: Value = serde_json::from_str(old).unwrap();
    value["version"] = json!(12);
    fs::write(&state, value.to_string()).unwrap();
    assert_eq!(shown(), [json!("unknown"), json!(false), json!(12)]);
    // A newer build may mean something else by the same names.
    let newer =
        json!({"version": 99, "run_state": "running", "agents": {}, "tickets": [], "reports": []});
    fs::write(&state, newer.to_string()).unwrap();
    assert_eq!(shown(), [json!("unknown"), Value::Null, json!(99)]);
    fs::write(&state, "{ cut off").unwrap();
    assert_eq!(shown(), [json!("unknown"), Value::Null, Value::Null]);
}

#[test]
fn ls_lists_this_builds_formats_and_commands_even_without_a_kitchen() {
    let k = Kitchen::new();
    let listed = k.call(&["ls"]);
    assert_eq!(listed["kitchens"], json!([]));
    assert_eq!(listed["formats"], json!({"request": 8, "state": 20}));
    let operations = listed["operations"].as_array().unwrap();
    for name in [
        "open",
        "suspend",
        "clock-out",
        "ls",
        "hold",
        "lift-hold",
        "start-delivery",
        "resume-only",
    ] {
        assert!(operations.contains(&json!(name)), "{name}: {operations:?}");
    }
    for name in ["hook", "supervisor"] {
        assert!(!operations.contains(&json!(name)), "{name}: {operations:?}");
    }
}

#[test]
fn ls_quotes_a_kitchen_id_the_shell_would_split() {
    let k = Kitchen::new();
    // A kitchen saved under an older directory ID keeps it, and such an ID may hold a space.
    let saved = k.home.path().join("kitchens/qa west");
    fs::create_dir_all(&saved).unwrap();
    let project = json!({"name": "plain folder", "cwd": fs::canonicalize(&k.cwd).unwrap()});
    fs::write(saved.join("project.json"), project.to_string()).unwrap();
    k.open();
    let listed = k.call(&["ls"]);
    let command = listed["kitchens"][0]["attach_command"].as_str().unwrap();
    let out = in_shell(&k, command, &k.cwd);
    assert_eq!(
        out.stdout,
        b"whole test kitchen\n",
        "{command}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn ls_counts_a_supervisor_running_even_when_its_answer_cannot_be_read() {
    let k = Kitchen::new();
    k.open();
    // A newer build's answer is unreadable here, as a busy supervisor's is late, yet it runs.
    let _newer = replace_supervisor(&k, r#"{"version":99}"#, None);
    assert_eq!(k.call(&["ls"])["kitchens"][0]["running"], true);
}

#[test]
fn update_kills_an_older_supervisor_that_refuses_requests_and_ignores_sigterm() {
    let (k, exe) = installed_kitchen(Kitchen::new());
    let out = k
        .command_with(&exe)
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let before = k.wait(|s| agent(s, "sous")["ready"] == true);
    let sous: i32 = agent(&before, "sous")["handle"]["Hosted"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let mut old = replace_supervisor(
        &k,
        r#"{"version":1,"error":"UNSUPPORTED: request uses kitchen format version 2, but this kitchen reads up to version 1"}"#,
        Some(("KITCHEN_TEST_IGNORE_TERM", "1")),
    );
    let refused = k.command().arg("status").output().unwrap();
    assert!(String::from_utf8_lossy(&refused.stderr).contains("UNSUPPORTED"));
    // Neither may be signalled: a process that only has the lock file open, under a command
    // ending in "supervisor" and this kitchen's KITCHEN_INSTANCE, and an unrelated process whose
    // pid is written in the lock file.
    let lock = k.instance().join("supervisor.lock");
    let decoy = StandIn(
        Command::new("python3")
            .args([
                "-c",
                "import sys, time; f = open(sys.argv[1]); time.sleep(60)",
            ])
            .arg(&lock)
            .arg("supervisor")
            .env("KITCHEN_INSTANCE", k.instance())
            .spawn()
            .unwrap(),
    );
    let unrelated = StandIn(Command::new("sleep").arg("60").spawn().unwrap());
    fs::write(&lock, unrelated.0.id().to_string()).unwrap();

    let releases = release::Releases::new();
    releases.release(42, &fs::read(&exe).unwrap());
    let out = update(&k, &exe, &releases, Some(41));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        answer["restarted"],
        json!([before["kitchen"]["name"]]),
        "{answer}"
    );
    assert!(answer.get("warnings").is_none(), "{answer}");
    let start = Instant::now();
    while old.0.try_wait().unwrap().is_none() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "old supervisor still runs"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let after = k.call(&["status", "--full"]);
    assert_ne!(after["supervisor_pid"], before["supervisor_pid"]);
    assert_eq!(unsafe { libc::kill(sous, 0) }, 0, "the sous kept running");
    for (process, what) in [(decoy, "the decoy"), (unrelated, "the unrelated process")] {
        let mut process = process;
        assert!(
            process.0.try_wait().unwrap().is_none(),
            "{what} was signalled"
        );
    }
}

#[test]
fn open_finds_a_newer_supervisor_running_instead_of_starting_another() {
    let k = Kitchen::new();
    k.open();
    let newer = replace_supervisor(&k, r#"{"version":99,"ok":true}"#, None);
    let out = k.command().args(["open", "--detach"]).output().unwrap();
    drop(newer);
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(error.contains("format version 99"), "{error}");
}

#[test]
fn update_does_not_kill_a_process_that_stops_looking_like_the_supervisor() {
    let (k, exe) = installed_kitchen(Kitchen::new());
    let out = k
        .command_with(&exe)
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(out.status.success());
    k.wait(|s| agent(s, "sous")["ready"] == true);
    // On SIGTERM it turns into an unrelated program that still holds the lock.
    let changed = replace_supervisor(
        &k,
        r#"{"version":1,"error":"UNSUPPORTED"}"#,
        Some(("KITCHEN_TEST_TERM_BECOMES", "sleep 60")),
    );
    let releases = release::Releases::new();
    releases.release(42, &fs::read(&exe).unwrap());
    let out = update(&k, &exe, &releases, Some(41));
    assert!(out.status.success());
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["restarted"], json!([]), "{answer}");
    let warning = answer["warnings"][0].as_str().unwrap();
    assert!(warning.contains("was not killed"), "{warning}");
    let mut changed = changed;
    assert!(changed.0.try_wait().unwrap().is_none(), "it was killed");
}

/// On macOS /tmp is a link to /private/tmp, so a supervisor started with the /tmp spelling must
/// still be found from the kitchen's canonical path.
#[test]
fn update_finds_a_supervisor_started_under_another_spelling_of_its_home() {
    let (k, exe) = installed_kitchen(Kitchen::new_in(Path::new("/tmp")));
    let out = k
        .command_with(&exe)
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(out.status.success());
    k.wait(|s| agent(s, "sous")["ready"] == true);
    assert!(k.instance().starts_with("/tmp"));
    let _old = replace_supervisor(&k, r#"{"version":1,"error":"UNSUPPORTED"}"#, None);
    let releases = release::Releases::new();
    releases.release(42, &fs::read(&exe).unwrap());
    let out = update(&k, &exe, &releases, Some(41));
    assert!(out.status.success());
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["restarted"], json!(["plain folder"]), "{answer}");
    assert_eq!(answer["finished"], true, "{answer}");
    assert!(answer.get("not_restarted").is_none(), "{answer}");
}

/// ps escapes the emoji in every locale, and the letter where there is no UTF-8 one.
#[test]
fn update_finds_the_supervisor_of_a_kitchen_whose_folder_ps_escapes() {
    let base = tempfile::tempdir().unwrap();
    let folder = base.path().join("Zoë 🧑‍🍳");
    fs::create_dir(&folder).unwrap();
    let (k, exe) = installed_kitchen(Kitchen::new_in(&folder));
    let run = |args: &[&str]| k.command_with(&exe).args(args).output().unwrap();
    let out = run(&["open", "--detach"]);
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{error}");
    let before = k.wait(|s| agent(s, "sous")["ready"] == true);
    // Another kitchen's supervisor under the same folder is not this one's.
    let other = Kitchen::new_in(&folder);
    other.open();
    let others = other.call(&["status", "--full"])["supervisor_pid"].clone();

    let releases = release::Releases::new();
    releases.release(42, &fs::read(&exe).unwrap());
    let out = update(&k, &exe, &releases, Some(41));
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{error}");
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["restarted"], json!(["plain folder"]), "{answer}");
    assert!(answer.get("warnings").is_none(), "{answer}");
    let after = k.call(&["status", "--full"]);
    assert_ne!(after["supervisor_pid"], before["supervisor_pid"]);
    let still = other.call(&["status", "--full"])["supervisor_pid"].clone();
    assert_eq!(
        still, others,
        "the other kitchen's supervisor was restarted"
    );
}

#[test]
fn state_from_version_10_resumes_its_claude_accounts_and_codex_cooks() {
    older_state_resumes_its_claude_accounts_and_codex_cooks(10);
}

#[test]
fn state_from_version_11_resumes_its_claude_accounts_and_codex_cooks() {
    older_state_resumes_its_claude_accounts_and_codex_cooks(11);
}

/// Neither version kept roster history, so resuming its cooks must not invent any.
fn older_state_resumes_its_claude_accounts_and_codex_cooks(version: u64) {
    let k = Kitchen::new_in(Path::new("/tmp"));
    let _codex = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    write_global(
        &k,
        json!({"accounts": {"work": {"launcher": ["/usr/bin/env", "PROFILE_SENTINEL=work"]}}})
            .to_string(),
    );
    k.open();
    k.call(&["hire", "worker", "--account", "work"]);
    k.call(&["hire", "coder", "--backend", "codex"]);
    let before = k.wait(|s| {
        ["worker", "coder"]
            .iter()
            .all(|n| agent(s, n)["ready"] == true)
    });
    fs::write(
        agent(&before, "worker")["transcript"].as_str().unwrap(),
        "{}\n",
    )
    .unwrap();
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    let path = k.instance().join("state.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["version"] = json!(version);
    state.as_object_mut().unwrap().remove("lifecycle").unwrap();
    fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
    k.call(&["open", "--resume", "--detach"]);
    let resumed = k.wait(|s| {
        ["worker", "coder"].iter().all(|n| {
            agent(s, n)["ready"] == true
                && agent(s, n)["execution"] != agent(&before, n)["execution"]
        })
    });
    for name in ["worker", "coder"] {
        assert_eq!(
            agent(&resumed, name)["session"],
            agent(&before, name)["session"]
        );
    }
    assert_eq!(agent(&resumed, "worker")["account"], "work");
    assert!(agent(&resumed, "coder")["account"].is_null());
    assert_eq!(resumed["lifecycle"], json!([]));
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["version"], 20);
}

#[test]
fn release_state_from_version_1_resumes_its_agents_as_auto() {
    let k = Kitchen::new();
    k.open();
    close_keeping_record(&k);
    let mut state: Value = serde_json::from_str(
        &fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1/state.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(state["version"], 1);
    let mut exited = Command::new("true").spawn().unwrap();
    exited.wait().unwrap();
    for (_, a) in state["agents"].as_object_mut().unwrap() {
        assert!(a.get("permissions").is_none());
        a["cwd"] = json!(k.cwd);
        a["handle"] = json!({"Hosted": exited.id().to_string()});
        let transcript = k
            .home
            .path()
            .join(format!("{}.jsonl", a["session"].as_str().unwrap()));
        fs::write(&transcript, "").unwrap();
        a["transcript"] = json!(transcript);
    }
    fs::write(
        k.instance().join("state.json"),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
    k.call(&["open", "--resume", "--detach"]);
    let resumed = k.wait(|s| {
        ["sous", "worker"].iter().all(|n| {
            agent(s, n)["ready"] == true
                && agent(s, n)["execution"] != state["agents"][n]["execution"]
        })
    });
    for name in ["sous", "worker"] {
        let a = agent(&resumed, name);
        assert_eq!(a["permissions"], "auto");
        assert_eq!(a["session"], state["agents"][name]["session"]);
        let args = launch_args(&k, a);
        assert!(
            args.windows(2).any(|w| w == ["--permission-mode", "auto"]),
            "{name}: {args:?}"
        );
    }
    let saved: Value =
        serde_json::from_slice(&fs::read(k.instance().join("state.json")).unwrap()).unwrap();
    assert_eq!(saved["version"], 20);
}

fn wait_for_exit(pid: i64) {
    let start = Instant::now();
    while unsafe { libc::kill(pid as i32, 0) } == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "supervisor {pid} did not stop"
        );
        thread::sleep(Duration::from_millis(30));
    }
}

/// Writes `worker` the way the Python-kitchen migration guide does: not running, no saved turn,
/// only the Codex thread id to resume.
fn import_codex_cook(k: &Kitchen, thread: &Value, imported: bool) {
    let path = k.instance().join("state.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut worker = json!({
        "name": "worker", "role": "eng", "backend": "codex",
        "model": null, "effort": null, "permissions": "auto",
        "cwd": k.cwd,
        "execution": "0b7c9f52-5f39-4c4e-9d55-3a8f1e0c2d11",
        "handle": "Starting", "socket": null,
        "ready": false, "busy": false, "prompt": null, "active": null,
        "session": thread,
        "transcript": null
    });
    if imported {
        worker["imported"] = json!(true);
    }
    state["agents"]["worker"] = worker;
    fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
}

#[test]
fn imported_codex_cook_resumes_its_thread_and_takes_a_ticket() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    k.call(&["hire", "worker", "--backend", "codex"]);
    let before = k.wait(|s| agent(s, "worker")["ready"] == true);
    let thread = agent(&before, "worker")["session"].clone();
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    import_codex_cook(&k, &thread, true);
    k.call(&["open", "--resume", "--detach"]);
    let after = k.wait(|s| agent(s, "worker")["ready"] == true);
    let worker = agent(&after, "worker");
    assert!(worker["paused"].is_null(), "{worker}");
    assert_eq!(worker["session"], thread);
    assert!(
        mock.requests()
            .iter()
            .any(|r| r["method"] == "thread/resume" && r["params"]["threadId"] == thread)
    );
    let id = k.call(&["ticket", "worker", "after import"])["ticket"].clone();
    let done = k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == id)
    });
    let report = done["reports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["ticket"] == id)
        .unwrap();
    assert_eq!(report["outcome"], "completed", "{report}");
    assert!(report["text"].as_str().unwrap().contains("after import"));
    assert_eq!(agent(&done, "worker")["session"], thread);
}

#[test]
fn unmarked_codex_cook_without_a_bootstrap_turn_still_pauses_on_resume() {
    let k = Kitchen::new();
    let _mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    k.call(&["hire", "worker", "--backend", "codex"]);
    let before = k.wait(|s| agent(s, "worker")["ready"] == true);
    let thread = agent(&before, "worker")["session"].clone();
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    import_codex_cook(&k, &thread, false);
    k.call(&["open", "--resume", "--detach"]);
    k.wait(|s| {
        agent(s, "worker")["paused"]
            .as_str()
            .is_some_and(|p| p.contains("interrupted before its turn id was saved"))
    });
}

#[test]
fn release_state_from_version_2_resumes_its_agents() {
    let k = Kitchen::new();
    let _mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    // The fixture's Codex reviewer was the first thread this mock server started.
    k.call(&[
        "hire",
        "reviewer",
        "--backend",
        "codex",
        "--role",
        "reviewer",
    ]);
    let hired = k.wait(|s| agent(s, "reviewer")["ready"] == true);
    close_keeping_record(&k);
    let mut state: Value = serde_json::from_str(
        &fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v2/state.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(state["version"], 2);
    assert_eq!(
        agent(&hired, "reviewer")["session"],
        state["agents"]["reviewer"]["session"]
    );
    let mut exited = Command::new("true").spawn().unwrap();
    exited.wait().unwrap();
    for (_, a) in state["agents"].as_object_mut().unwrap() {
        assert!(a.get("imported").is_none());
        a["cwd"] = json!(k.cwd);
        a["handle"] = json!({"Hosted": exited.id().to_string()});
        if let Some(session) = a["transcript"].as_str().and(a["session"].as_str()) {
            let transcript = k.home.path().join(format!("{session}.jsonl"));
            fs::write(&transcript, "").unwrap();
            a["transcript"] = json!(transcript);
        }
    }
    fs::write(
        k.instance().join("state.json"),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
    k.call(&["open", "--resume", "--detach"]);
    let names = ["sous", "worker", "reviewer"];
    let resumed = k.wait(|s| {
        names.iter().all(|n| {
            agent(s, n)["ready"] == true
                && agent(s, n)["execution"] != state["agents"][n]["execution"]
        })
    });
    for name in names {
        let a = agent(&resumed, name);
        assert_eq!(a["session"], state["agents"][name]["session"]);
        assert!(a["paused"].is_null(), "{name}: {a}");
    }
    let saved: Value =
        serde_json::from_slice(&fs::read(k.instance().join("state.json")).unwrap()).unwrap();
    assert_eq!(saved["version"], 20);
}

#[test]
fn a_second_plain_open_returns_to_the_same_kitchen() {
    let k = Kitchen::new();
    let opened = k
        .command()
        .env("KITCHEN_TEST_ATTACH", "1")
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(opened.status.success());
    let state = k.wait(|s| agent(s, "sous")["ready"] == true);
    let handle = agent(&state, "sous")["handle"]["Hosted"]
        .as_str()
        .unwrap()
        .to_owned();
    let count = || {
        fs::read_dir(k.home.path().join("kitchens"))
            .unwrap()
            .count()
    };
    let before = count();
    let mut command = k.command();
    command.arg("open");
    let out = on_terminal(command);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("attached {handle}\n")
    );
    let piped = k.command().arg("open").output().unwrap();
    assert!(String::from_utf8_lossy(&piped.stderr).contains("kitchen already open"));
    assert_eq!(count(), before);
    assert_eq!(
        agent(&k.call(&["status", "--full"]), "sous")["execution"],
        agent(&state, "sous")["execution"]
    );
}

#[test]
fn outside_git_the_missing_kitchen_error_names_no_checkout() {
    let k = Kitchen::new();
    let out = k.command().arg("status").output().unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains(
            "No kitchen for this folder. Run kitchen open in the folder whose kitchen you want, or pass --kitchen NAME."
        ),
        "{error}"
    );
    assert!(!error.contains("checkout"), "{error}");
    let repo = k.home.path().join("repo-without-kitchen");
    fs::create_dir_all(repo.join("sub")).unwrap();
    git(&repo, &["init", "-q"]);
    let out = k
        .command()
        .current_dir(repo.join("sub"))
        .arg("status")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains(
        "No kitchen for this folder or any folder above it in this checkout. Run kitchen open in the folder whose kitchen you want, or pass --kitchen NAME."
    ));
}

/// Kills the supervisor and waits for it to exit, leaving its agents running.
fn kill_supervisor(k: &Kitchen) -> Value {
    let state = k.call(&["status", "--full"]);
    let pid = state["supervisor_pid"].as_i64().unwrap();
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
    wait_for_exit(pid);
    state
}

#[test]
fn close_on_a_stopped_kitchen_stops_leftover_agents_and_forgets_them() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    k.call(&["hire", "worker"]);
    k.call(&["hire", "coder", "--backend", "codex"]);
    k.wait(|s| agent(s, "worker")["ready"] == true && agent(s, "coder")["ready"] == true);
    let ticket = k.call(&["ticket", "worker", "sleep=30 long task"])["ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    k.wait(|s| agent(s, "worker")["busy"] == true);
    let state = kill_supervisor(&k);
    let pids: Vec<i32> = ["sous", "worker"]
        .iter()
        .map(|n| {
            agent(&state, n)["handle"]["Hosted"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    assert!(pids.iter().all(|&pid| unsafe { libc::kill(pid, 0) } == 0));
    let notes = PathBuf::from(state["notes"].as_str().unwrap());
    let wiki = PathBuf::from(state["wiki"].as_str().unwrap());
    fs::create_dir_all(&notes).unwrap();
    fs::write(notes.join("scratch.md"), "note").unwrap();
    fs::write(wiki.join("lesson.md"), "keep").unwrap();
    let status = k.command().arg("status").output().unwrap();
    let error = String::from_utf8_lossy(&status.stderr);
    assert!(
        error.contains("kitchen plain folder is not open; run kitchen open --resume in"),
        "{error}"
    );
    assert!(!error.contains("os error"), "{error}");

    let home = k.instance();
    let closed = k.call(&["close"]);
    assert_eq!(closed["closed"], true);
    assert_eq!(closed["stopped"], true, "{closed}");
    // The interrupted ticket's report was never read, and it goes with the kitchen.
    assert_eq!(
        closed["warnings"],
        json!(["1 unread report was deleted with the kitchen"]),
        "{closed} (ticket {ticket})"
    );
    for pid in pids {
        wait_for_exit(pid.into());
    }
    let thread = &agent(&state, "coder")["session"];
    assert!(
        mock.requests()
            .iter()
            .any(|r| r["method"] == "thread/archive" && r["params"]["threadId"] == *thread),
        "{:?}",
        mock.requests()
    );
    assert!(!home.exists());
    assert!(!notes.exists());
    assert_eq!(fs::read_to_string(wiki.join("lesson.md")).unwrap(), "keep");
    assert_eq!(k.call(&["ls"])["kitchens"], json!([]));
    // Reopening the folder starts a new kitchen that finds the same wiki.
    k.open();
    let reopened = k.call(&["status", "--full"]);
    assert_eq!(reopened["wiki"], state["wiki"]);
    assert_eq!(reopened["agents"].as_array().unwrap().len(), 1);
    assert_eq!(reopened["reports"], json!([]));
}

#[test]
fn close_on_a_stopped_worktree_kitchen_removes_its_clean_worktree() {
    let k = Kitchen::new();
    let repo = k.home.path().join("repo");
    let seed = k.home.path().join("seed");
    fs::create_dir(&seed).unwrap();
    git(&seed, &["init", "-q", "-b", "main"]);
    git(&seed, &["commit", "-q", "--allow-empty", "-m", "seed"]);
    fs::create_dir(&repo).unwrap();
    git(
        &repo,
        &["clone", "-q", "--bare", seed.to_str().unwrap(), ".bare"],
    );
    fs::write(repo.join(".git"), "gitdir: ./.bare\n").unwrap();
    git(&repo, &["remote", "remove", "origin"]);
    git(&repo, &["worktree", "add", "-q", "main", "main"]);
    let main = repo.join("main");
    let call = |args: &[&str]| {
        let out = k.command().current_dir(&main).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    for (name, dirty) in [("feat", false), ("gui", true)] {
        call(&["open", name, "--detach"]);
        let state = call(&["--kitchen", name, "status", "--full"]);
        let pid = state["supervisor_pid"].as_i64().unwrap();
        assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
        wait_for_exit(pid);
        let worktree = repo.join(name);
        if dirty {
            fs::write(worktree.join("draft.txt"), "work").unwrap();
        }
        let closed = call(&["--kitchen", name, "close"]);
        assert_eq!(closed["closed"], true, "{closed}");
        assert_eq!(closed["worktree"]["removed"], !dirty, "{closed}");
        assert_eq!(worktree.exists(), dirty);
        assert!(git(&main, &["branch", "--list", name]).contains(name));
    }
}

#[test]
fn kitchen_and_kitchen_id_together_are_refused_on_either_side_of_the_command() {
    let k = Kitchen::new();
    k.open();
    let first = k.instance();
    let second_folder = k.home.path().join("second");
    fs::create_dir(&second_folder).unwrap();
    let opened = k
        .command()
        .args(["open", "--detach"])
        .current_dir(&second_folder)
        .output()
        .unwrap();
    assert!(
        opened.status.success(),
        "{}",
        String::from_utf8_lossy(&opened.stderr)
    );
    let second = k
        .home
        .path()
        .join("kitchens")
        .join(runtime::path_id(&fs::canonicalize(&second_folder).unwrap()));
    let id = second.file_name().unwrap().to_str().unwrap();
    for args in [
        ["--kitchen", "plain folder", "close", "--kitchen-id", id],
        ["--kitchen-id", id, "close", "--kitchen", "plain folder"],
        ["close", "--kitchen", "plain folder", "--kitchen-id", id],
    ] {
        let out = k.command().args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("Refused: pass --kitchen NAME or --kitchen-id ID, not both."),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(first.join("project.json").exists(), "{args:?}");
        assert!(second.join("project.json").exists(), "{args:?}");
    }
}

#[test]
fn close_refuses_symlinked_kitchen_paths() {
    // Rows: the kitchen's own folder is a symlink; the kitchens folder holding it is.
    for kitchens_link in [false, true] {
        let k = Kitchen::new();
        let outside = k.home.path().join("outside");
        let kitchens = k.home.path().join("kitchens");
        let (entry, link) = if kitchens_link {
            (outside.join("linked"), kitchens.clone())
        } else {
            fs::create_dir_all(&kitchens).unwrap();
            (outside.clone(), kitchens.join("linked"))
        };
        fs::create_dir_all(entry.join("notes")).unwrap();
        fs::write(entry.join("notes/keep.md"), "keep").unwrap();
        fs::write(
            entry.join("project.json"),
            json!({"name":"linked","cwd":k.cwd}).to_string(),
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let out = k
            .command()
            .args(["--kitchen", "linked", "close"])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{kitchens_link}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("isn't a kitchen folder in"), "{error}");
        assert_eq!(
            fs::read_to_string(entry.join("notes/keep.md")).unwrap(),
            "keep"
        );
        // No supervisor was started there.
        assert!(!entry.join("supervisor.log").exists());
        assert!(link.is_symlink());
    }
}

#[test]
fn close_keeps_a_kitchen_whose_inside_wiki_would_be_lost() {
    let k = Kitchen::new();
    k.open();
    let wiki = PathBuf::from(k.call(&["status", "--full"])["wiki"].as_str().unwrap());
    fs::write(wiki.join("shared.md"), "shared").unwrap();
    // An older kitchen kept its own wiki inside its folder, and the project wiki exists too.
    let home = close_keeping_record(&k);
    let inside = home.join("wiki");
    fs::create_dir(&inside).unwrap();
    fs::write(inside.join("old.md"), "old").unwrap();
    // Another kitchen is named after this kitchen's id, so the retry must select by id.
    let id = home.file_name().unwrap().to_string_lossy().into_owned();
    let namesake = k.home.path().join(&id);
    fs::create_dir(&namesake).unwrap();
    let out = k
        .command()
        .args(["open", "--detach"])
        .current_dir(&namesake)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let other = k
        .home
        .path()
        .join("kitchens")
        .join(runtime::path_id(&fs::canonicalize(&namesake).unwrap()));
    let closed = k.call(&["close"]);
    let warning = closed["warnings"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .as_str()
        .unwrap();
    let (old, shared) = (
        fs::canonicalize(&inside).unwrap(),
        fs::canonicalize(&wiki).unwrap(),
    );
    let (old, shared) = (old.display(), shared.display());
    assert_eq!(
        warning,
        format!(
            "The kitchen wasn't deleted: it has an old wiki at {old}, and the project wiki already exists at {shared}. Move anything you need from {old} into {shared}, then delete {old}. Run kitchen close --kitchen-id {id} again."
        )
    );
    assert_eq!(fs::read_to_string(inside.join("old.md")).unwrap(), "old");
    // Once the old wiki is merged and removed, the printed retry, run from a folder with no
    // kitchen of its own, deletes this kitchen and not its namesake.
    fs::remove_dir_all(&inside).unwrap();
    let elsewhere = k.home.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let retry = format!("close --kitchen-id {id}");
    let out = k
        .command()
        .args(retry.split(' '))
        .current_dir(&elsewhere)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!home.exists());
    assert!(other.join("project.json").exists());
    assert_eq!(
        fs::read_to_string(wiki.join("shared.md")).unwrap(),
        "shared"
    );
}

#[test]
fn close_keeps_a_cook_it_could_not_retire_until_a_retry_succeeds() {
    // Rows: Codex rejects archiving an idle cook's thread; Codex disconnects mid-ticket; Codex
    // archives the thread but rejects interrupting its turn, so the retry finds it archived; as
    // before, but the retry's archive error only resembles Codex's already-archived answer.
    let near_misses = [
        (
            "near-code",
            json!({"code":-326001,"message":"no rollout found for thread id thread-1"}),
        ),
        (
            "nested",
            json!({"code":-32000,"message":"failed","data":{"code":-32600,"message":"no rollout found for thread id thread-1"}}),
        ),
    ];
    for row in ["archive", "disconnect", "interrupt", "near-code", "nested"] {
        let k = Kitchen::new();
        let mut mock = Some(codex_mock::Server::start(&k.home.path().join("codex.sock")));
        k.open();
        k.call(&["hire", "worker", "--backend", "codex"]);
        let mut before = k.wait(|s| agent(s, "worker")["ready"] == true);
        if row == "archive" {
            mock.as_ref().unwrap().reject(&["thread/archive"]);
        } else {
            let text = if row == "disconnect" {
                "HUMAN_APPROVAL"
            } else {
                "sleep=5 work"
            };
            k.call(&["ticket", "worker", text]);
            before = k.wait(|s| agent(s, "worker")["ticket_prompt"].is_string());
        }
        match row {
            "archive" => {}
            "disconnect" => mock = None,
            _ => mock.as_ref().unwrap().reject(&["turn/interrupt"]),
        }
        let home = k.instance();
        let id = home.file_name().unwrap().to_string_lossy().into_owned();
        let first = k.call(&["close"]);
        // A Codex turn may still run, so the kitchen keeps its record for a later close.
        assert_eq!(first["stopped"], false, "{first}");
        assert_eq!(
            first["warnings"].as_array().unwrap().last().unwrap(),
            &format!(
                "The kitchen wasn't deleted: an agent may still be running. Run kitchen close --kitchen-id {id} again once it has stopped."
            )
        );
        // Only the cook whose Codex thread close couldn't retire is kept, for that retry.
        let saved: Value =
            serde_json::from_slice(&fs::read(home.join("state.json")).unwrap()).unwrap();
        assert_eq!(
            saved["agents"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["worker"]
        );
        assert!(
            saved["reports"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["outcome"] != "warning")
        );
        wait_for_exit(
            agent(&before, "sous")["handle"]["Hosted"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap(),
        );
        let Some(mock) = mock else { continue };
        mock.reject(&[]);
        let near_miss = near_misses.iter().find(|(name, _)| *name == row);
        if let Some((_, error)) = near_miss {
            mock.archived_error(error.clone());
        }
        let retried = k.call(&["close"]);
        if near_miss.is_some() {
            assert_eq!(retried["stopped"], false, "{row}: {retried}");
            assert!(home.join("project.json").exists(), "{row}");
            continue;
        }
        assert_eq!(retried["stopped"], true, "{retried}");
        assert_eq!(
            mock.requests()
                .iter()
                .filter(|r| r["method"] == "thread/archive")
                .count(),
            2
        );
        assert!(!home.exists());
        assert_eq!(k.call(&["ls"])["kitchens"], json!([]));
    }
}

#[test]
fn close_refuses_to_move_an_old_wiki_out_of_the_wiki_folder() {
    // Rows: a crafted wiki id that leaves the wiki folder; a wiki folder that is a symlink.
    for row in ["id", "symlink"] {
        let k = Kitchen::new();
        k.open();
        let root = k.home.path();
        let home = close_keeping_record(&k);
        fs::create_dir_all(home.join("wiki")).unwrap();
        fs::write(home.join("wiki/old.md"), "old").unwrap();
        fs::create_dir_all(home.join("notes")).unwrap();
        fs::write(home.join("notes/keep.md"), "keep").unwrap();
        let elsewhere = root.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        if row == "id" {
            let mut project: Value =
                serde_json::from_slice(&fs::read(home.join("project.json")).unwrap()).unwrap();
            project["wiki"] = json!("../elsewhere/escaped");
            fs::write(home.join("project.json"), project.to_string()).unwrap();
        } else {
            fs::remove_dir_all(root.join("wiki")).unwrap();
            std::os::unix::fs::symlink(&elsewhere, root.join("wiki")).unwrap();
        }
        let out = k.command().arg("close").output().unwrap();
        assert!(!out.status.success(), "{row}");
        let error = String::from_utf8_lossy(&out.stderr);
        let reason = if row == "id" {
            "isn't a single folder name"
        } else {
            "would move through the symlink"
        };
        assert!(
            error.contains("Refused: its") && error.contains(reason),
            "{error}"
        );
        // Refused before close deleted anything, and nothing was moved out.
        assert_eq!(
            fs::read_to_string(home.join("notes/keep.md")).unwrap(),
            "keep"
        );
        assert_eq!(fs::read_to_string(home.join("wiki/old.md")).unwrap(), "old");
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0, "{row}");
        if row == "symlink" {
            fs::remove_file(root.join("wiki")).unwrap();
        }
    }
}

#[test]
fn close_deletes_only_the_tombstone_it_made() {
    let k = Kitchen::new();
    k.open();
    let root = k.home.path();
    // Folders that only look like tombstones, one holding a symlink to a file outside.
    fs::create_dir_all(root.join(".deleting-x")).unwrap();
    fs::write(root.join(".deleting-x/keep.md"), "keep").unwrap();
    fs::write(root.join("outside.md"), "outside").unwrap();
    fs::create_dir_all(root.join(".deleting-linked")).unwrap();
    std::os::unix::fs::symlink(root.join("outside.md"), root.join(".deleting-linked/link"))
        .unwrap();
    // Something already in the deleting folder, such as a tombstone an interrupted close left.
    fs::create_dir_all(root.join("deleting/personal-backup")).unwrap();
    fs::write(root.join("deleting/personal-backup/keep.md"), "keep").unwrap();
    let home = k.instance();
    k.call(&["close"]);
    assert!(!home.exists());
    assert_eq!(
        fs::read_to_string(root.join(".deleting-x/keep.md")).unwrap(),
        "keep"
    );
    assert!(root.join(".deleting-linked/link").is_symlink());
    assert_eq!(
        fs::read_to_string(root.join("outside.md")).unwrap(),
        "outside"
    );
    assert_eq!(
        fs::read_to_string(root.join("deleting/personal-backup/keep.md")).unwrap(),
        "keep"
    );
    assert_eq!(fs::read_dir(root.join("deleting")).unwrap().count(), 1);
    // A deleting folder that is a symlink is refused, and nothing it points to is swept.
    let k = Kitchen::new();
    k.open();
    let root = k.home.path();
    fs::create_dir_all(root.join("elsewhere/keep")).unwrap();
    std::os::unix::fs::symlink(root.join("elsewhere"), root.join("deleting")).unwrap();
    let home = k.instance();
    let closed = k.call(&["close"]);
    assert!(
        closed["warnings"]
            .to_string()
            .contains("isn't a real folder"),
        "{closed}"
    );
    assert!(home.join("project.json").exists());
    assert!(root.join("elsewhere/keep").exists());
    fs::remove_file(root.join("deleting")).unwrap();
}

#[test]
fn close_of_a_stopped_kitchen_holds_both_supervisor_locks_from_its_on_close_hook() {
    let k = Kitchen::new();
    k.open();
    let home = k.instance();
    let id = home.file_name().unwrap().to_string_lossy().into_owned();
    kill_supervisor(&k);
    // The hook reports whether an open or a supervisor of any build could start meanwhile.
    let seen = k.home.path().join("seen");
    fs::create_dir(k.cwd.join(".kitchen")).unwrap();
    fs::write(
        k.cwd.join(".kitchen/on-close.sh"),
        format!(
            "python3 -c 'import fcntl, sys\nseen = []\nfor path in sys.argv[2:]:\n    f = open(path, \"a\")\n    try:\n        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)\n        seen.append(\"free\")\n    except OSError:\n        seen.append(\"held\")\nopen(sys.argv[1], \"w\").write(\" \".join(seen))' {} {} {}\n",
            seen.display(),
            k.home.path().join("locks").join(format!("{id}.lock")).display(),
            home.join("supervisor.lock").display(),
        ),
    )
    .unwrap();
    let closed = k.call(&["close"]);
    assert_eq!(closed["stopped"], true, "{closed}");
    assert_eq!(fs::read_to_string(&seen).unwrap(), "held held");
    assert!(!home.exists());
}

#[test]
fn close_interrupted_at_any_point_leaves_a_kitchen_a_retry_closes() {
    for delay in [0, 10, 20, 30, 40, 50, 200] {
        let k = Kitchen::new();
        k.open();
        k.call(&["hire", "worker"]);
        k.wait(|s| agent(s, "worker")["ready"] == true);
        let home = k.instance();
        let id = home.file_name().unwrap().to_string_lossy().into_owned();
        kill_supervisor(&k);
        let mut closing = k
            .command()
            .arg("close")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(delay));
        unsafe { libc::kill(closing.id() as i32, libc::SIGINT) };
        closing.wait().unwrap();
        if home.exists() {
            assert!(home.join("project.json").exists(), "{delay}ms");
            let retried = k.call(&["close", "--kitchen-id", &id]);
            assert_eq!(retried["stopped"], true, "{delay}ms: {retried}");
        }
        assert!(!home.exists(), "{delay}ms");
    }
}

/// Holds kitchen `id`'s lifecycle lock, as a close deleting it does, until the result is dropped.
fn hold_kitchen_lock(k: &Kitchen, id: &str) -> fs::File {
    use std::os::unix::io::AsRawFd;
    let locks = k.home.path().join("locks");
    fs::create_dir_all(&locks).unwrap();
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(locks.join(format!("{id}.lock")))
        .unwrap();
    // A close that its running supervisor answered returns before that supervisor exits and
    // releases the lock, so wait for it as an open would.
    let deadline = Instant::now() + Duration::from_secs(10);
    while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        assert!(Instant::now() < deadline, "kitchen lock still held");
        thread::sleep(Duration::from_millis(20));
    }
    file
}

#[test]
fn close_holds_the_kitchen_lock_from_shutdown_until_the_kitchen_is_deleted() {
    use std::os::unix::io::AsRawFd;
    let k = Kitchen::new();
    k.open();
    let home = k.instance();
    let id = home.file_name().unwrap().to_string_lossy().into_owned();
    let lock = fs::File::open(k.home.path().join("locks").join(format!("{id}.lock"))).unwrap();
    let mut closing = k.command().arg("close").spawn().unwrap();
    // Whenever the lock is free while the kitchen still exists, an open could take the kitchen
    // and a reopened session's saved state could be deleted with it.
    let mut free_while_saved = 0;
    while closing.try_wait().unwrap().is_none() {
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            if home.join("project.json").exists() {
                free_while_saved += 1;
            }
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
        }
    }
    assert!(closing.wait().unwrap().success());
    assert!(!home.exists());
    assert_eq!(free_while_saved, 0);
}

#[test]
fn open_waits_for_a_close_holding_the_kitchen_lock_and_writes_nothing_meanwhile() {
    let k = Kitchen::new();
    k.open();
    let home = k.instance();
    let id = home.file_name().unwrap().to_string_lossy().into_owned();
    k.call(&["close"]);
    assert!(!home.exists());
    let lock = hold_kitchen_lock(&k, &id);
    let mut opening = k
        .command()
        .args(["open", "--detach"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(1000));
    assert!(opening.try_wait().unwrap().is_none());
    assert!(
        !home.exists(),
        "open wrote into a kitchen close was deleting"
    );
    drop(lock);
    let out = opening.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    k.wait(|s| agent(s, "sous")["ready"] == true);
    // A running kitchen's supervisor holds the lock, and opening it again doesn't wait for it.
    let start = Instant::now();
    let again = k.command().args(["open", "--detach"]).output().unwrap();
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(String::from_utf8_lossy(&again.stderr).contains("attach sous"));
}

#[test]
fn a_supervisor_refused_by_the_kitchen_lock_writes_nothing_in_the_kitchen() {
    let k = Kitchen::new();
    k.open();
    let home = close_keeping_record(&k);
    let id = home.file_name().unwrap().to_string_lossy().into_owned();
    let lock = hold_kitchen_lock(&k, &id);
    let out = k
        .command()
        .arg("supervisor")
        .env("KITCHEN_INSTANCE", &home)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is busy"));
    let entries: Vec<_> = fs::read_dir(&home)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(entries, ["project.json"]);
    drop(lock);
}

#[test]
fn reports_reach_the_sous_in_the_layout_kitchen_view_reads() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    let state = k.wait(|s| agent(s, "worker")["ready"] == true);
    let view = k.instance().join("plugin-view");
    assert!(view.join("hooks/view.tsx").is_file());
    for name in ["sous", "worker"] {
        let args = launch_args(&k, agent(&state, name));
        assert!(
            args.windows(2).any(|w| w[0] == "--plugin-dir"
                && fs::canonicalize(&w[1]).ok() == fs::canonicalize(&view).ok()),
            "{name}: {args:?}"
        );
    }
    let id = k.call(&["ticket", "worker", "Fix the parser\nwith details"])["ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    let sous = agent(&state, "sous")["execution"].as_str().unwrap();
    let received = k
        .instance()
        .join("agents")
        .join(sous)
        .join("received.jsonl");
    let start = Instant::now();
    let delivery = loop {
        let lines = fs::read_to_string(&received).unwrap_or_default();
        if let Some(line) = lines.lines().find(|l| l.contains(&id[..8])) {
            break serde_json::from_str::<Value>(line).unwrap();
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "no report reached the sous"
        );
        thread::sleep(Duration::from_millis(30));
    };
    let text = delivery["text"].as_str().unwrap();
    // kitchen-view draws the row from the text: its header lines, the answer, the ack line.
    let lines: Vec<_> = text.lines().collect();
    assert!(
        lines[0] == "From: kitchen-supervisor"
            && lines[1].starts_with("Cook worker · ticket ")
            && lines[2].starts_with("Report ")
            && lines[3].starts_with("Completed by worker: ")
            && lines[lines.len() - 1].starts_with("Acknowledge with: kitchen reports --ack "),
        "{text}"
    );
}

#[test]
fn a_scheduled_command_tickets_its_sous_as_an_outside_caller() {
    let k = Kitchen::new();
    k.open();
    let run = format!(
        "'{}' ticket sous FROM_THE_SCHEDULE",
        env!("CARGO_BIN_EXE_kitchen")
    );
    k.call(&["schedule", "add", "wake", "--every", "1h", "--run", &run]);
    // Make it due now: it fires as soon as the kitchen opens again.
    k.call(&["suspend"]);
    let path = k.instance().join("state.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    saved["schedules"][0]["next_run"] = json!(0);
    fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    k.call(&["open", "--resume", "--detach"]);
    let state = k.wait(|s| s["schedules"][0]["command"]["last_run"]["result"].is_string());
    // A refused ticket would fail the run and ticket the sous with the refusal instead.
    let tickets = state["tickets"].as_array().unwrap();
    assert_eq!(
        state["schedules"][0]["command"]["last_run"]["result"], "exit 0",
        "{tickets:?}"
    );
    let received = k
        .instance()
        .join("agents")
        .join(agent(&state, "sous")["execution"].as_str().unwrap())
        .join("received.jsonl");
    let start = Instant::now();
    while !fs::read_to_string(&received).is_ok_and(|r| r.contains("FROM_THE_SCHEDULE")) {
        assert!(start.elapsed() < Duration::from_secs(10), "{state}");
        thread::sleep(Duration::from_millis(30));
    }
    let received = fs::read_to_string(&received).unwrap();
    let line = received
        .lines()
        .find(|l| l.contains("FROM_THE_SCHEDULE"))
        .unwrap();
    assert!(line.contains(r"\nFrom: outside\n"), "{line}");
}

#[test]
fn schedule_commands_add_list_and_remove_through_the_cli() {
    let k = Kitchen::new();
    k.open();
    let added = k.call(&[
        "schedule",
        "add",
        "standup",
        "--at",
        "09:00",
        "--days",
        "mon-fri",
        "--",
        "Plan the day.",
    ]);
    assert_eq!(added["schedule"]["when"], "mon-fri at 09:00");
    assert_eq!(added["schedule"]["to"], "sous");
    k.call(&[
        "schedule", "add", "sweep", "--every", "2h", "--to", "sous", "Sweep.",
    ]);
    let listed = k.call(&["schedule", "ls"]);
    assert_eq!(k.call(&["schedule", "ls", "--json"]), listed);
    let names: Vec<_> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].clone())
        .collect();
    assert_eq!(names, ["standup", "sweep"]);
    assert_eq!(k.call(&["status"])["schedules"], listed);
    for args in [
        &["schedule", "add", "x", "--", "text"][..],
        &[
            "schedule", "add", "x", "--every", "1h", "--at", "09:00", "text",
        ],
        &[
            "schedule", "add", "x", "--every", "1h", "--days", "mon", "text",
        ],
    ] {
        let out = k.command().args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
    }
    // Neither timing flag: the usage offers them as alternatives.
    let out = k
        .command()
        .args(["schedule", "add", "x", "--", "text"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("<--every <EVERY>|--at <AT>>"), "{err}");
    let out = k
        .command()
        .args([
            "schedule", "add", "x", "--every", "1h", "--to", "nobody", "text",
        ])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("No agent named nobody in this kitchen.")
    );
    k.call(&["schedule", "rm", "standup"]);
    assert_eq!(k.call(&["schedule", "ls"]).as_array().unwrap().len(), 1);
}

#[test]
fn codex_accounts_keep_daemons_events_and_ui_logins_separate() {
    let k = Kitchen::new_in(Path::new("/tmp"));
    let default = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let work = k.home.path().join("work");
    let control = work.join("app-server-control");
    fs::create_dir_all(&control).unwrap();
    let work_server = codex_mock::Server::start(&control.join("app-server-control.sock"));
    let alias = k.home.path().join("work-alias");
    std::os::unix::fs::symlink(&work, &alias).unwrap();
    write_global(
        &k,
        json!({"accounts": {
            "work": {"codex_home": work},
            "same-work": {"codex_home": alias}
        }})
        .to_string(),
    );
    let open = k
        .command()
        .env("OPENAI_API_KEY", "openai-sentinel")
        .env("CODEX_API_KEY", "codex-sentinel")
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(open.status.success());
    k.wait(|s| agent(s, "sous")["ready"] == true);
    k.call(&["hire", "personal", "--backend", "codex"]);
    k.call(&["hire", "work", "--backend", "codex", "--account", "work"]);
    let ready = k.wait(|s| {
        ["personal", "work"].iter().all(|name| {
            let a = agent(s, name);
            a["ready"] == true
                && a["execution"].as_str().is_some_and(|e| {
                    k.instance()
                        .join("agents")
                        .join(e)
                        .join("launch-env.json")
                        .exists()
                })
        })
    });
    // Independent daemons may use the same thread IDs: the connection identifies the account.
    assert_eq!(
        agent(&ready, "personal")["session"],
        agent(&ready, "work")["session"]
    );
    for name in ["personal", "work"] {
        let a = agent(&ready, name);
        let env: Value = serde_json::from_slice(
            &fs::read(
                k.instance()
                    .join("agents")
                    .join(a["execution"].as_str().unwrap())
                    .join("launch-env.json"),
            )
            .unwrap(),
        )
        .unwrap();
        if name == "work" {
            assert_eq!(env["CODEX_HOME"], json!(fs::canonicalize(&work).unwrap()));
            assert!(env["OPENAI_API_KEY"].is_null() && env["CODEX_API_KEY"].is_null());
            assert_eq!(
                env["KITCHEN_DEFAULT_CODEX_HOME"],
                json!(k.home.path().join(".codex"))
            );
        } else {
            assert_eq!(env["CODEX_HOME"], json!(k.home.path().join(".codex")));
            assert_eq!(env["OPENAI_API_KEY"], "openai-sentinel");
            assert_eq!(env["CODEX_API_KEY"], "codex-sentinel");
        }
    }
    let excluded = |server: &codex_mock::Server| {
        let requests = server.requests();
        let start = requests.iter().find(|r| r["method"] == "thread/start");
        start.unwrap()["params"]["config"]["shell_environment_policy.exclude"].clone()
    };
    for name in ["OPENAI_*", "CODEX_*"] {
        assert!(
            excluded(&work_server)
                .as_array()
                .unwrap()
                .contains(&json!(name))
        );
        assert!(
            !excluded(&default)
                .as_array()
                .unwrap()
                .contains(&json!(name))
        );
    }
    let personal = k.call(&["ticket", "personal", "PERSONAL_ONLY"])["ticket"].clone();
    let business = k.call(&["ticket", "work", "WORK_ONLY sleep=0.6"])["ticket"].clone();
    let done = k.wait(|s| s["reports"].as_array().unwrap().len() == 2);
    for (id, name, text) in [
        (personal, "personal", "PERSONAL_ONLY"),
        (business, "work", "WORK_ONLY"),
    ] {
        let row = done["reports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["ticket"] == id)
            .unwrap();
        assert_eq!(row["cook"], name);
        assert!(row["text"].as_str().unwrap().contains(text));
    }
    k.call(&[
        "hire",
        "colleague",
        "--backend",
        "codex",
        "--account",
        "same-work",
    ]);
    k.wait(|s| agent(s, "colleague")["ready"] == true);
    assert_eq!(
        default
            .requests()
            .iter()
            .filter(|r| r["method"] == "thread/start")
            .count(),
        1
    );
    assert_eq!(
        work_server
            .requests()
            .iter()
            .filter(|r| r["method"] == "thread/start")
            .count(),
        2
    );
    assert_eq!(
        work_server
            .requests()
            .iter()
            .filter(|r| r["method"] == "initialize")
            .count(),
        1
    );
    k.call(&["suspend"]);
    k.call(&["open", "--resume", "--detach"]);
    let resumed = k.wait(|s| {
        agent(s, "personal")["ready"] == true
            && agent(s, "work")["ready"] == true
            && agent(s, "colleague")["ready"] == true
    });
    assert_eq!(agent(&resumed, "work")["account"], "work");
    assert_eq!(agent(&resumed, "colleague")["account"], "same-work");
    assert!(
        work_server
            .requests()
            .iter()
            .any(|r| r["method"] == "thread/resume")
    );
    drop(work_server);
    let ticket = k.call(&["ticket", "personal", "STILL_PERSONAL"])["ticket"].clone();
    let healthy = k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == ticket)
    });
    assert_eq!(agent(&healthy, "personal")["ready"], true);
    assert!(
        healthy["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == ticket
                && r["cook"] == "personal"
                && r["text"].as_str().unwrap().contains("STILL_PERSONAL"))
    );
}

#[test]
fn a_kitchen_opened_by_a_named_codex_cook_keeps_the_default_login() {
    let k = Kitchen::new_in(Path::new("/tmp"));
    let _default = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let work = k.home.path().join("work");
    let default_home = k.home.path().join(".codex");
    fs::create_dir_all(&work).unwrap();
    // As a named account's cook runs it.
    let out = k
        .command()
        .env("CODEX_HOME", &work)
        .env("KITCHEN_DEFAULT_CODEX_HOME", &default_home)
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    k.wait(|s| agent(s, "sous")["ready"] == true);
    k.call(&["hire", "coder", "--backend", "codex"]);
    let env = |s: &Value| -> Option<Value> {
        let execution = agent(s, "coder")["execution"].as_str()?;
        let path = k
            .instance()
            .join(format!("agents/{execution}/launch-env.json"));
        serde_json::from_slice(&fs::read(path).ok()?).ok()
    };
    let ready = k.wait(|s| agent(s, "coder")["ready"] == true && env(s).is_some());
    let env = env(&ready).unwrap();
    assert_eq!(env["CODEX_HOME"], json!(default_home));
    assert!(env["KITCHEN_DEFAULT_CODEX_HOME"].is_null());
}

#[test]
fn a_codex_cook_waits_out_its_missing_account_folder() {
    use std::os::unix::fs::MetadataExt;
    let k = Kitchen::new_in(Path::new("/tmp"));
    let work = k.home.path().join("work");
    let alias = k.home.path().join("work-alias");
    let control = work.join("app-server-control");
    fs::create_dir_all(&control).unwrap();
    let server = codex_mock::Server::start(&control.join("app-server-control.sock"));
    // The default login's socket, so the login check passes without a codex program.
    let _default = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    std::os::unix::fs::symlink(&work, &alias).unwrap();
    write_global(
        &k,
        json!({"accounts": {"work": {"codex_home": work}, "alias": {"codex_home": alias}}})
            .to_string(),
    );
    k.open();
    k.call(&["hire", "peer", "--backend", "codex", "--account", "work"]);
    k.call(&["hire", "coder", "--backend", "codex", "--account", "alias"]);
    k.wait(|s| agent(s, "peer")["ready"] == true && agent(s, "coder")["ready"] == true);
    // The supervisor restarts under a running cook while the folder is away.
    let stop = || {
        let pid = k.call(&["status", "--full"])["supervisor_pid"]
            .as_i64()
            .unwrap();
        assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGTERM) }, 0);
        wait_for_exit(pid);
    };
    stop();
    fs::remove_file(&alias).unwrap();
    k.call(&["open", "--resume", "--detach"]);
    let unavailable = |s: &Value| {
        let reports = s["reports"].as_array().unwrap().iter();
        let texts = reports.map(|r| r["text"].as_str().unwrap());
        texts
            .filter(|t| t.contains("Codex account unavailable"))
            .count()
    };
    k.wait(|s| {
        unavailable(s) == 1
            && agent(s, "coder")["ready"] == false
            && agent(s, "peer")["ready"] == true
    });
    // Every save replaces the file, so an unchanged inode means nothing was saved.
    let path = k.instance().join("state.json");
    let start = Instant::now();
    loop {
        let before = fs::metadata(&path).unwrap().ino();
        thread::sleep(Duration::from_millis(1500));
        if fs::metadata(&path).unwrap().ino() == before {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(12),
            "state.json is still being rewritten"
        );
    }
    let connects = || {
        let requests = server.requests().into_iter();
        requests.filter(|r| r["method"] == "initialize").count()
    };
    let before = connects();
    let ticket = k.call(&["ticket", "coder", "AFTER_RETURN"])["ticket"].clone();
    // The other cook on this login already holds the connection when the folder returns.
    std::os::unix::fs::symlink(&work, &alias).unwrap();
    let back = k.wait(|s| {
        let mut reports = s["reports"].as_array().unwrap().iter();
        reports.any(|r| r["ticket"] == ticket && r["outcome"] == "completed")
    });
    assert_eq!(unavailable(&back), 1);
    assert_eq!(connects(), before);
    assert!(agent(&back, "coder")["paused"].is_null());

    // A second outage is told too, though the first report is still there.
    stop();
    fs::remove_file(&alias).unwrap();
    k.call(&["open", "--resume", "--detach"]);
    k.wait(|s| unavailable(s) == 2);

    // With its window closed too, it comes back on the next resume with its conversation.
    let session = agent(&back, "coder")["session"].clone();
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    k.command()
        .args(["open", "--resume", "--detach"])
        .output()
        .unwrap();
    k.wait(|s| agent(s, "peer")["ready"] == true && agent(s, "coder")["ready"] == false);
    std::os::unix::fs::symlink(&work, &alias).unwrap();
    k.call(&["open", "--resume", "--detach"]);
    let reopened = k.wait(|s| agent(s, "coder")["ready"] == true);
    assert_eq!(agent(&reopened, "coder")["session"], session);
    let ticket = k.call(&["ticket", "coder", "REOPENED"])["ticket"].clone();
    k.wait(|s| {
        let mut reports = s["reports"].as_array().unwrap().iter();
        reports.any(|r| r["ticket"] == ticket && r["outcome"] == "completed")
    });
}

#[test]
fn a_codex_account_checks_login_and_starts_its_daemon_with_its_own_home() {
    use std::os::unix::fs::PermissionsExt;
    let k = Kitchen::new_in(Path::new("/tmp"));
    let work = k.home.path().join("work");
    fs::create_dir_all(work.join("app-server-control")).unwrap();
    let cli = k.home.path().join("codex-fake.py");
    fs::write(&cli,r#"#!/usr/bin/env python3
import json,os,sys,time
from pathlib import Path
home=Path(os.environ['CODEX_HOME'])
with (home/'commands.jsonl').open('a') as f:
    f.write(json.dumps({'home':str(home),'args':sys.argv[1:],'has_openai_key':'OPENAI_API_KEY' in os.environ,'has_codex_key':'CODEX_API_KEY' in os.environ})+'\n')
if sys.argv[1:]==['login','status']:
    sys.exit(0)
assert sys.argv[1:]==['app-server','daemon','start']
(home/'start-request').touch()
deadline=time.monotonic()+8
while not (home/'started').exists():
    assert time.monotonic()<deadline
    time.sleep(.01)
"#).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    write_global(
        &k,
        json!({"accounts":{"work":{"codex_home":work}}}).to_string(),
    );
    let out = k
        .command()
        .env("KITCHEN_TEST_CODEX_BIN", &cli)
        .env("OPENAI_API_KEY", "default-key-sentinel")
        .env("CODEX_API_KEY", "default-code-key-sentinel")
        .args(["open", "--detach"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    k.wait(|s| agent(s, "sous")["ready"] == true);
    let directory = work.clone();
    let starter = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !directory.join("start-request").exists() {
            assert!(
                Instant::now() < deadline,
                "fake Codex was never asked to start"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let server = codex_mock::Server::start(
            &directory.join("app-server-control/app-server-control.sock"),
        );
        fs::write(directory.join("started"), "").unwrap();
        server
    });
    k.call(&["hire", "worker", "--backend", "codex", "--account", "work"]);
    let _server = starter.join().unwrap();
    k.wait(|s| agent(s, "worker")["ready"] == true);
    let commands: Vec<Value> = fs::read_to_string(work.join("commands.jsonl"))
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0]["args"], json!(["login", "status"]));
    assert_eq!(
        commands[1]["args"],
        json!(["app-server", "daemon", "start"])
    );
    for command in commands {
        assert_eq!(command["home"], json!(fs::canonicalize(&work).unwrap()));
        assert_eq!(command["has_openai_key"], false);
        assert_eq!(command["has_codex_key"], false);
    }
    k.call(&["close"]);
}

#[test]
fn a_codex_account_reads_its_own_config_and_refuses_missing_profiles() {
    let k = Kitchen::new_in(Path::new("/tmp"));
    let _default = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let work = k.home.path().join("work");
    fs::create_dir_all(work.join("app-server-control")).unwrap();
    let _work_server =
        codex_mock::Server::start(&work.join("app-server-control/app-server-control.sock"));
    fs::write(
        work.join("config.toml"),
        "[mcp_servers.private]\ncommand = 'true'\n",
    )
    .unwrap();
    let default_home = k.home.path().join(".codex");
    fs::create_dir_all(&default_home).unwrap();
    let not_directory = k.home.path().join("not-directory");
    fs::write(&not_directory, "not a profile").unwrap();
    write_global(
        &k,
        json!({"accounts":{
        "work":{"codex_home":"work"},
        "default-alias":{"codex_home":default_home},
        "missing":{"codex_home":"missing"},
        "file":{"codex_home":not_directory},
        "tilde":{"codex_home":"~/work"},
        "claude-only":{"launcher":["env"]}
    },"cooks":{"codex":{"mcpServers":{"private":{"command":"true"}}}}})
        .to_string(),
    );
    k.open();
    for (account, expected) in [
        ("work", "is also a server in your Codex config"),
        ("claude-only", "has no codex_home"),
        ("absent", "no account absent"),
        ("default-alias", "uses the default CODEX_HOME"),
        ("missing", "must be an existing folder"),
        ("file", "must be an existing folder"),
        ("tilde", "must be an existing folder"),
    ] {
        let out = k
            .command()
            .args(["hire", "worker", "--backend", "codex", "--account", account])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(expected),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let out = k
        .command()
        .args(["hire", "worker", "--account", "work"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("has no launcher command"));
    assert_eq!(k.call(&["status"])["agents"].as_array().unwrap().len(), 1);
}
/// The whole command, from a hired cook's saved file to its turns; `src/transcript.rs` tests what
/// counts as one.
#[test]
fn transcript_prints_what_was_said_since_its_cursor() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker", "--role", "eng"]);
    let ready = k.wait(|s| agent(s, "worker")["ready"] == true);
    let saved = PathBuf::from(agent(&ready, "worker")["transcript"].as_str().unwrap());
    let first = k.call(&["transcript", "worker"]);
    assert_eq!(first["turns"], json!([]), "{first}");
    let time = chrono::Utc::now().to_rfc3339();
    let said = json!({"type":"assistant","timestamp":time,"message":{"content":[{"type":"text","text":"Done."}]}});
    fs::write(&saved, format!("{said}\n")).unwrap();
    let cursor = first["cursor"].as_str().unwrap();
    let next = k.call(&["transcript", "worker", "--since", cursor]);
    assert_eq!(
        next["turns"],
        json!([{"role":"assistant","text":"Done.","time":time}])
    );
    assert_ne!(next["cursor"], first["cursor"]);
}

/// What an agent's Claude or Codex was started with.
fn launch_env(k: &Kitchen, agent: &Value) -> Value {
    let execution = agent["execution"].as_str().unwrap();
    let path = k
        .instance()
        .join(format!("agents/{execution}/launch-env.json"));
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
/// Runs kitchen from the shell of an agent on someone else's account.
fn from_another_accounts_shell(k: &Kitchen, args: &[&str]) -> Output {
    let other = k.home.path().join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("signed-in-as"), "other@example.com").unwrap();
    k.command()
        .env("CLAUDE_CONFIG_DIR", &other)
        .env("CLAUDE_CODE_OAUTH_TOKEN", "other-token")
        .env("ANTHROPIC_BASE_URL", "https://other.example.com")
        .env("CODEX_HOME", &other)
        .env("CLAUDE_CODE_PARENT_SESSION_ID", "other-session")
        .args(args)
        .output()
        .unwrap()
}
fn suspend(k: &Kitchen) {
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
}
/// The kitchen's saved state, with no supervisor running.
fn saved_state(k: &Kitchen) -> Value {
    serde_json::from_slice(&fs::read(k.instance().join("state.json")).unwrap()).unwrap()
}
/// The executions that were ever launched. Each launch makes its folder first, so one stopped before
/// its process wrote anything counts too.
fn launches(k: &Kitchen) -> Vec<PathBuf> {
    let mut launched: Vec<_> = fs::read_dir(k.instance().join("agents"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    launched.sort();
    launched
}
fn refusal(out: &Output) -> String {
    assert!(!out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn agents_keep_their_own_login_when_another_accounts_shell_starts_them() {
    // With CLAUDE_CONFIG_DIR unset, as for most people, and with a folder of the person's own.
    for own in [None, Some("mine")] {
        let k = Kitchen::new_in(Path::new("/tmp"));
        let _codex = codex_mock::Server::start(&k.home.path().join("codex.sock"));
        let own = own.map(|name| k.home.path().join(name));
        // Opening either file would wait for good: only the runtime may read a login.
        for folder in [
            own.clone().unwrap_or(k.home.path().join(".claude")),
            k.home.path().join("other"),
        ] {
            fs::create_dir_all(&folder).unwrap();
            let file = folder.join(".credentials.json");
            let file = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(file.as_ptr(), 0o600) }, 0);
        }
        let mut open = k.command();
        if let Some(own) = &own {
            open.env("CLAUDE_CONFIG_DIR", own);
        }
        let out = open.args(["open", "--detach"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        k.call(&["hire", "eng"]);
        k.call(&["hire", "coder", "--backend", "codex"]);
        let names = ["sous", "eng", "coder"];
        let ready = |s: &Value| names.iter().all(|name| agent(s, name)["ready"] == true);
        let first = k.wait(ready);
        assert!(!first.to_string().contains("you@example.com"));
        suspend(&k);
        assert!(!saved_state(&k).to_string().contains("you@example.com"));

        let out = from_another_accounts_shell(&k, &["open", "--detach", "--resume"]);
        assert!(out.status.success(), "{out:?}");
        // One hired later belongs to the same person.
        k.call(&["hire", "late"]);
        let after = k.wait(|s| ready(s) && agent(s, "late")["ready"] == true);
        for name in ["sous", "eng", "late"] {
            let env = launch_env(&k, agent(&after, name));
            assert_eq!(env["CLAUDE_CONFIG_DIR"], json!(own), "{name}: {env}");
            assert!(env["CLAUDE_CODE_OAUTH_TOKEN"].is_null(), "{name}: {env}");
            assert!(env["ANTHROPIC_BASE_URL"].is_null(), "{name}: {env}");
        }
        for name in ["sous", "eng"] {
            let (was, is) = (agent(&first, name), agent(&after, name));
            assert_eq!(was["session"], is["session"], "{name}");
        }
        let env = launch_env(&k, agent(&after, "coder"));
        let codex = PathBuf::from(env["CODEX_HOME"].as_str().unwrap());
        assert_eq!(codex.file_name().unwrap(), ".codex", "{env}");
    }
}

#[test]
fn a_start_that_is_stopped_at_once_counts_as_a_launch() {
    let k = Kitchen::new();
    k.open();
    suspend(&k);
    let launched = launches(&k);
    // Its sous exits before it writes anything.
    fs::write(k.instance().join("exit-resume"), "").unwrap();
    let mut open = k.command();
    open.args(["open", "--detach", "--resume"])
        .output()
        .unwrap();
    assert!(launches(&k).len() > launched.len());
}

#[test]
fn another_login_in_the_same_folder_stops_the_agent_before_anything_starts() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "eng"]);
    k.wait(|s| agent(s, "eng")["ready"] == true);
    suspend(&k);
    let folder = k.home.path().join(".claude");
    fs::create_dir_all(&folder).unwrap();
    let (before, launched) = (saved_state(&k), launches(&k));
    let resume = || {
        k.command()
            .args(["open", "--detach", "--resume"])
            .output()
            .unwrap()
    };
    fs::write(folder.join("signed-out"), "").unwrap();
    let error = refusal(&resume());
    assert!(error.contains("not_signed_in"), "{error}");
    fs::remove_file(folder.join("signed-out")).unwrap();
    fs::write(folder.join("signed-in-as"), "other@example.com").unwrap();
    let error = refusal(&resume());
    assert!(error.contains("binding_mismatch"), "{error}");
    assert!(!error.contains("example.com"), "{error}");
    let status = k.call(&["status", "--full"]);
    assert_eq!(launches(&k), launched, "nothing was started");
    for name in ["sous", "eng"] {
        let (was, is) = (&before["agents"][name], agent(&status, name));
        for kept in ["execution", "session", "transcript"] {
            assert_eq!(was[kept], is[kept], "{name} {kept}");
        }
        let told = status["reports"].as_array().unwrap().iter();
        let fresh = told.filter(|r| r["text"].as_str().unwrap().contains("fresh conversation"));
        assert_eq!(fresh.count(), 0, "{name}");
    }

    // The right person signs in again, or the new one is confirmed.
    for name in ["sous", "eng"] {
        k.call(&["confirm-account", name]);
    }
    assert!(resume().status.success());
    let after = k.wait(|s| ["sous", "eng"].iter().all(|n| agent(s, n)["ready"] == true));
    assert_eq!(
        agent(&after, "sous")["session"],
        before["agents"]["sous"]["session"]
    );
    suspend(&k);
    fs::remove_file(folder.join("signed-in-as")).unwrap();
    let error = refusal(&resume());
    assert!(error.contains("binding_mismatch"), "{error}");
}

#[test]
fn an_agent_saved_without_a_login_is_unconfirmed_until_someone_confirms_it() {
    let k = Kitchen::new();
    k.open();
    suspend(&k);
    let mut state = saved_state(&k);
    state["version"] = json!(12);
    state["agents"]["sous"]
        .as_object_mut()
        .unwrap()
        .remove("binding")
        .unwrap();
    state.as_object_mut().unwrap().remove("own_login").unwrap();
    fs::write(k.instance().join("state.json"), state.to_string()).unwrap();
    let confirmed = |s: &Value| s["agents"][0]["login_confirmed"].clone();

    k.call(&["open", "--detach", "--resume"]);
    let resumed = k.wait(|s| agent(s, "sous")["ready"] == true);
    assert_eq!(confirmed(&resumed), false, "resuming it guesses nothing");
    k.call(&["confirm-account", "sous"]);
    assert_eq!(confirmed(&k.call(&["status", "--full"])), true);
    suspend(&k);
    let out = from_another_accounts_shell(&k, &["open", "--detach", "--resume"]);
    assert!(out.status.success(), "{out:?}");
    let after = k.wait(|s| agent(s, "sous")["ready"] == true);
    let env = launch_env(&k, agent(&after, "sous"));
    assert!(env["CLAUDE_CONFIG_DIR"].is_null(), "{env}");
}

#[test]
fn a_named_accounts_agent_stops_when_its_launcher_or_identity_changes() {
    let k = Kitchen::new();
    let account = |launcher: Value, identity: &str| {
        let work = json!({"launcher": launcher, "identity": identity});
        write_global(&k, json!({"accounts": {"work": work}}).to_string());
    };
    // Claude can't name who a token signs in.
    let token = json!(["/usr/bin/env", "CLAUDE_CODE_OAUTH_TOKEN=secret-token"]);
    account(token.clone(), "sam 1");
    k.open();
    k.call(&["hire", "eng", "--account", "work"]);
    let hired = k.wait(|s| agent(s, "eng")["ready"] == true);
    let execution = agent(&hired, "eng")["execution"].clone();
    suspend(&k);
    assert!(!saved_state(&k).to_string().contains("secret-token"));

    let other = json!(["/usr/bin/env", "CLAUDE_CODE_OAUTH_TOKEN=other"]);
    for (launcher, identity, code) in [
        (other, "sam 1", "binding_mismatch"),
        (token.clone(), "sam 2", "binding_unknown"),
    ] {
        account(launcher, identity);
        let opened = k.call(&["open", "--detach", "--resume"]);
        let warning = opened["warnings"][0].as_str().unwrap();
        assert!(warning.contains(code), "{warning}");
        let status = k.call(&["status", "--full"]);
        assert_eq!(agent(&status, "eng")["execution"], execution, "{code}");
        suspend(&k);
    }
    account(token, "sam 1");
    k.call(&["open", "--detach", "--resume"]);
    let back = k.wait(|s| agent(s, "eng")["ready"] == true);
    assert_ne!(agent(&back, "eng")["execution"], execution);
}

#[test]
fn a_moved_agent_belongs_to_the_login_it_moved_to() {
    let k = Kitchen::new();
    let work = fs::canonicalize(k.home.path()).unwrap().join("work");
    fs::create_dir(&work).unwrap();
    fs::write(work.join("signed-in-as"), "work@example.com").unwrap();
    let account = json!({"launcher": ["/usr/bin/env"], "config_dir": work});
    write_global(&k, json!({"accounts": {"work": account}}).to_string());
    k.open();
    k.call(&["hire", "eng"]);
    let first = k.wait(|s| agent(s, "eng")["ready"] == true);
    for name in ["eng", "sous"] {
        fs::write(agent(&first, name)["transcript"].as_str().unwrap(), "{}\n").unwrap();
    }
    k.call(&["move", "eng", "--account", "work"]);
    k.call(&["move", "--cutover", "--account", "work", "--", "sous"]);
    k.wait(|s| {
        ["eng", "sous"].iter().all(|name| {
            let a = agent(s, name);
            a["account"] == "work" && a["ready"] == true
        })
    });
    suspend(&k);
    let resume = || {
        k.command()
            .args(["open", "--detach", "--resume"])
            .output()
            .unwrap()
    };
    let launched = launches(&k);
    fs::write(work.join("signed-in-as"), "other@example.com").unwrap();
    let error = refusal(&resume());
    assert!(error.contains("binding_mismatch"), "{error}");
    assert_eq!(launches(&k), launched, "nothing was started");
    // The sous goes on with that login; its cook still belongs to the first one.
    k.call(&["confirm-account", "sous"]);
    let opened = k.call(&["open", "--detach", "--resume"]);
    let warning = opened["warnings"][0].as_str().unwrap();
    assert!(
        warning.contains("eng") && warning.contains("binding_mismatch"),
        "{warning}"
    );
    fs::write(work.join("signed-in-as"), "work@example.com").unwrap();
    assert!(resume().status.success());
    k.wait(|s| ["eng", "sous"].iter().all(|n| agent(s, n)["ready"] == true));
}

#[test]
fn a_refused_sous_leaves_its_cooks_stopped() {
    let k = Kitchen::new();
    let work = k.home.path().join("work");
    fs::create_dir(&work).unwrap();
    let account = json!({"launcher": ["/usr/bin/env"], "config_dir": work});
    write_global(&k, json!({"accounts": {"work": account}}).to_string());
    k.open();
    k.call(&["hire", "eng", "--account", "work"]);
    k.wait(|s| agent(s, "eng")["ready"] == true);
    suspend(&k);
    let (before, launched) = (saved_state(&k), launches(&k));
    let own = k.home.path().join(".claude");
    fs::create_dir_all(&own).unwrap();
    fs::write(own.join("signed-in-as"), "other@example.com").unwrap();
    let mut open = k.command();
    let error = refusal(
        &open
            .args(["open", "--detach", "--resume"])
            .output()
            .unwrap(),
    );
    assert!(error.contains("binding_mismatch"), "{error}");
    let status = k.call(&["status", "--full"]);
    assert_eq!(launches(&k), launched);
    let eng = agent(&status, "eng");
    assert_eq!(eng["execution"], before["agents"]["eng"]["execution"]);
    let rows = status["agents"].as_array().unwrap();
    assert!(rows.iter().all(|row| row["alive"] == false), "{status}");
}

#[test]
fn an_endpoint_of_your_own_is_kept_and_does_not_hide_who_is_signed_in() {
    let k = Kitchen::new();
    let open = |resume: &[&str]| {
        let mut open = k.command();
        open.env("ANTHROPIC_BASE_URL", "https://gateway.example.com");
        let out = open.args(["open", "--detach"]).args(resume).output();
        assert!(out.as_ref().unwrap().status.success(), "{out:?}");
        let status = k.wait(|s| agent(s, "sous")["ready"] == true);
        assert_eq!(status["agents"][0]["login_confirmed"], true);
        let env = launch_env(&k, agent(&status, "sous"));
        assert_eq!(env["ANTHROPIC_BASE_URL"], "https://gateway.example.com");
    };
    open(&[]);
    suspend(&k);
    open(&["--resume"]);
    suspend(&k);
    let folder = k.home.path().join(".claude");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("signed-in-as"), "other@example.com").unwrap();
    let mut plain = k.command();
    let error = refusal(
        &plain
            .args(["open", "--detach", "--resume"])
            .output()
            .unwrap(),
    );
    assert!(error.contains("binding_mismatch"), "{error}");
}

/// Every ticket prompt the kitchen's agents were given, by any of their sessions.
fn prompts(k: &Kitchen) -> Vec<String> {
    let agents = fs::read_dir(k.instance().join("agents")).unwrap().flatten();
    let received = agents.map(|a| fs::read_to_string(a.path().join("received.jsonl")));
    let received = received.map(Result::unwrap_or_default).collect::<String>();
    let frames = received
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap());
    let texts = frames.map(|f| f["text"].as_str().unwrap().to_owned());
    texts.filter(|t| t.starts_with("Kitchen ticket ")).collect()
}
fn ticket<'a>(s: &'a Value, id: &str) -> &'a Value {
    let mut tickets = s["tickets"].as_array().unwrap().iter();
    tickets.find(|t| t["full_id"] == id).unwrap()
}

#[test]
fn a_ticket_cut_off_by_a_crash_runs_again_only_when_asked_and_then_once() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    let state = k.wait(|s| agent(s, "worker")["ready"] == true);
    let id = k.call(&["ticket", "worker", "sleep=60 DEPLOY"])["ticket"].clone();
    let id = id.as_str().unwrap();
    let waiting = k.call(&["ticket", "worker", "AFTERWARDS"])["ticket"].clone();
    k.wait(|s| ticket(s, id)["status"] == "delivered");
    let pid: i32 = agent(&state, "worker")["handle"]["Hosted"]
        .as_str()
        .unwrap()
        .split(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    kill_supervisor(&k);
    unsafe { libc::kill(pid, libc::SIGKILL) };
    wait_for_exit(pid.into());

    k.call(&["open", "--resume", "--detach"]);
    let state = k.wait(|s| ticket(s, waiting.as_str().unwrap())["status"] == "completed");
    assert_eq!(ticket(&state, id)["standing"], "uncertain", "{state}");
    assert_eq!(ticket(&state, id)["attempts"][0]["ended_by"], "restart");
    let runs = || prompts(&k).iter().filter(|p| p.contains("DEPLOY")).count();
    assert_eq!(runs(), 1);

    // Its instructions would hold the test up again, so shorten them as only a test can.
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    let path = k.instance().join("state.json");
    let saved = fs::read_to_string(&path).unwrap();
    fs::write(&path, saved.replace("sleep=60 DEPLOY", "DEPLOY")).unwrap();
    k.call(&["open", "--resume", "--detach"]);
    let first = k.call(&["resend", id, "--after", "1"]);
    assert_eq!(
        (&first["ticket"], &first["attempt"]),
        (&json!(id), &json!(2))
    );
    let state = k.wait(|s| ticket(s, id)["standing"] == "finished");
    assert_eq!(runs(), 2);
    let reports = state["reports"].as_array().unwrap().iter();
    let about: Vec<_> = reports
        .filter(|r| r["ticket"] == id)
        .map(|r| (r["attempt"].clone(), r["outcome"].clone()))
        .collect();
    assert_eq!(
        about,
        [
            (json!(1), json!("interrupted")),
            (json!(2), json!("completed"))
        ]
    );
    let late = k.call(&["resend", id, "--after", "1"]);
    assert_eq!(
        (&late["status"], &late["attempt"]),
        (&json!("completed"), &json!(2))
    );
    let again = k.command().args(["resend", id]).output().unwrap();
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("has finished"));
    assert_eq!(runs(), 2);
}

#[test]
fn a_ticket_withdrawn_from_the_queue_never_reaches_its_cook_even_after_a_restart() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
    let send = |text| k.call(&["ticket", "worker", text])["ticket"].clone();
    let running = send("sleep=60 RUNNING");
    let running = running.as_str().unwrap();
    k.wait(|s| ticket(s, running)["status"] == "delivered");
    let reminder = send("REMINDER");
    let reminder = reminder.as_str().unwrap();
    let withdrawn = k.call(&["withdraw", reminder]);
    assert_eq!(withdrawn["withdrawn"], reminder);
    let refused = k.command().args(["withdraw", running]).output().unwrap();
    assert!(!refused.status.success());
    let why = String::from_utf8_lossy(&refused.stderr);
    assert!(why.contains("already gone to worker"), "{why}");

    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    k.call(&["open", "--resume", "--detach"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
    let after = send("AFTERWARDS");
    let state = k.wait(|s| ticket(s, after.as_str().unwrap())["standing"] == "finished");
    let sent = ticket(&state, reminder);
    assert_eq!(sent["standing"], "failed", "{state}");
    assert_eq!(sent["attempts"][0]["outcome"], "withdrawn", "{state}");
    let reports = state["reports"].as_array().unwrap();
    assert!(!reports.iter().any(|r| r["ticket"] == reminder), "{state}");
    assert!(!prompts(&k).iter().any(|p| p.contains("REMINDER")));
}

#[test]
fn state_from_version_12_sends_only_the_ticket_that_never_went_out() {
    let k = Kitchen::new();
    k.open();
    close_keeping_record(&k);
    let old = include_str!("fixtures/v12/state.json");
    let mut state: Value = serde_json::from_str(old).unwrap();
    assert_eq!(state["version"], 12);
    let mut exited = Command::new("true").spawn().unwrap();
    exited.wait().unwrap();
    for (_, a) in state["agents"].as_object_mut().unwrap() {
        a["cwd"] = json!(k.cwd);
        a["handle"] = json!({"Hosted": exited.id().to_string()});
        let session = a["session"].as_str().unwrap();
        let transcript = k.home.path().join(format!("{session}.jsonl"));
        fs::write(&transcript, "").unwrap();
        a["transcript"] = json!(transcript);
    }
    let path = k.instance().join("state.json");
    fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
    k.call(&["open", "--resume", "--detach"]);
    let state = k.wait(|s| ticket(s, "7363ef91")["standing"] == "finished");
    assert_eq!(ticket(&state, "81fe0790")["standing"], "finished");
    assert_eq!(ticket(&state, "51d40821")["standing"], "uncertain");
    let sent = prompts(&k);
    let sent = |text| sent.iter().filter(|p| p.contains(text)).count();
    assert_eq!(
        [sent("first task"), sent("second task"), sent("third task")],
        [0, 0, 1]
    );
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["version"], 20);
}

/// What the agent's delivery mod was handed, over its whole life.
fn received(k: &Kitchen, state: &Value, name: &str) -> String {
    let execution = agent(state, name)["execution"].as_str().unwrap();
    let file = k.instance().join("agents").join(execution);
    fs::read_to_string(file.join("received.jsonl")).unwrap_or_default()
}
fn ticket_status(state: &Value, id: &Value) -> Value {
    let tickets = state["tickets"].as_array().unwrap();
    tickets.iter().find(|t| t["id"] == *id).unwrap()["status"].clone()
}
/// Kills the supervisor and marks its state as a recovery that `attempt` committed, with nothing
/// released yet.
fn commit_recovery(k: &Kitchen, attempt: &str) {
    kill_supervisor(k);
    let path = k.instance().join("state.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["recovery"] = json!({"attempt": attempt});
    fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
}
/// Long enough for many supervisor ticks, each of which delivers whatever it may.
const MANY_TICKS: Duration = Duration::from_millis(1500);

#[test]
fn a_hold_before_the_delivery_keeps_it_from_happening_until_that_hold_is_lifted() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);

    let held = k.call(&["hold", "stop-1"]);
    assert_eq!(held["held"], "stop-1");
    assert_eq!(held["handed_over"], json!([]));
    let ticket = k.call(&["ticket", "worker", "after the stop"])["ticket"].clone();
    thread::sleep(MANY_TICKS);
    let state = k.call(&["status", "--full"]);
    assert_eq!(ticket_status(&state, &ticket), "queued");
    assert!(!received(&k, &state, "worker").contains("after the stop"));
    assert_eq!(k.call(&["status"])["delivery"]["delivering"], false);

    // A second stop's hold outlives the first one's, and an unknown one lifts nothing.
    k.call(&["hold", "stop-2"]);
    assert_eq!(k.call(&["lift-hold", "stop-1"])["lifted"], true);
    assert_eq!(k.call(&["lift-hold", "nobody"])["lifted"], false);
    thread::sleep(MANY_TICKS);
    let state = k.call(&["status", "--full"]);
    assert_eq!(ticket_status(&state, &ticket), "queued");

    k.call(&["lift-hold", "stop-2"]);
    k.wait(|s| ticket_status(s, &ticket) == "completed");
}

#[test]
fn a_hold_after_the_delivery_names_the_ticket_that_was_handed_over() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
    let first = k.call(&["ticket", "worker", "sleep=5 already going"])["ticket"].clone();
    k.wait(|s| ticket_status(s, &first) == "delivered");
    let second = k.call(&["ticket", "worker", "still waiting"])["ticket"].clone();

    let named = |answer: Value| {
        let tickets = answer["handed_over"].as_array().unwrap().iter();
        tickets.map(|t| t["ticket"].clone()).collect::<Vec<_>>()
    };
    assert_eq!(
        named(k.call(&["hold", "stop"])),
        std::slice::from_ref(&first)
    );
    // The answer was lost, so the same stop asks again.
    assert_eq!(
        named(k.call(&["hold", "stop"])),
        std::slice::from_ref(&first)
    );
    let state = k.wait(|s| ticket_status(s, &first) == "completed");
    assert_eq!(ticket_status(&state, &second), "queued");
    thread::sleep(MANY_TICKS);
    let state = k.call(&["status", "--full"]);
    assert_eq!(ticket_status(&state, &second), "queued");
    let listed = k.call(&["ls"])["kitchens"][0]["delivery"].clone();
    assert_eq!(listed["delivering"], false);
    assert_eq!(listed["holds"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["holds"][0]["id"], "stop");
}

#[test]
fn a_hold_racing_deliveries_names_exactly_the_tickets_that_go_out() {
    let k = Kitchen::new();
    k.open();
    let cooks = ["a1", "a2", "a3", "a4", "a5", "a6"];
    for cook in cooks {
        k.call(&["hire", cook]);
    }
    k.wait(|s| cooks.iter().all(|c| agent(s, c)["ready"] == true));
    let held = thread::scope(|scope| {
        let mut held = None;
        for (i, cook) in cooks.into_iter().enumerate() {
            // Made on this thread, which owns the test's runtime folder.
            let mut ticket = k.command();
            ticket.args(["ticket", cook, "sleep=8 raced"]);
            scope.spawn(move || assert!(ticket.output().unwrap().status.success()));
            if i == 3 {
                let mut hold = k.command();
                hold.args(["hold", "stop"]);
                held = Some(scope.spawn(move || hold.output().unwrap().stdout));
            }
            thread::sleep(Duration::from_millis(100));
        }
        serde_json::from_slice::<Value>(&held.unwrap().join().unwrap()).unwrap()
    });
    thread::sleep(MANY_TICKS);
    let state = k.call(&["status", "--full"]);
    let went_out: Vec<_> = cooks
        .into_iter()
        .filter(|c| received(&k, &state, c).contains("raced"))
        .collect();
    let mut named: Vec<_> = held["handed_over"].as_array().unwrap().iter().collect();
    named.sort_by_key(|t| t["cook"].as_str().unwrap().to_owned());
    let named: Vec<_> = named.iter().map(|t| t["cook"].as_str().unwrap()).collect();
    assert_eq!(went_out, named);
}

#[test]
fn a_hold_without_a_supervisor_is_saved_and_outlives_the_next_start() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);
    let going = k.call(&["ticket", "worker", "sleep=5 already going"])["ticket"].clone();
    k.wait(|s| ticket_status(s, &going) == "delivered");
    let waiting = k.call(&["ticket", "worker", "still waiting"])["ticket"].clone();
    kill_supervisor(&k);
    let saved = fs::read(k.instance().join("state.json")).unwrap();

    let held = k.call(&["hold", "stop"]);
    assert_eq!(held["handed_over"].as_array().unwrap().len(), 1, "{held}");
    assert_eq!(held["handed_over"][0]["ticket"], going);
    assert_eq!(
        fs::read(k.instance().join("state.json")).unwrap(),
        saved,
        "a hold changes no saved agent or ticket"
    );

    k.call(&["open", "--resume", "--detach"]);
    k.wait(|s| ticket_status(s, &going) != "delivered");
    thread::sleep(MANY_TICKS);
    let state = k.call(&["status", "--full"]);
    assert_eq!(ticket_status(&state, &waiting), "queued");

    // Lifting works without a supervisor too.
    kill_supervisor(&k);
    assert_eq!(k.call(&["lift-hold", "stop"])["lifted"], true);
    k.call(&["open", "--resume", "--detach"]);
    k.wait(|s| ticket_status(s, &waiting) == "completed");
}

#[test]
fn a_recovered_kitchen_delivers_only_after_its_own_release_and_a_late_one_does_nothing() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "worker"]);
    k.wait(|s| agent(s, "worker")["ready"] == true);

    commit_recovery(&k, "attempt-1");
    k.call(&["open", "--resume", "--detach"]);
    let ticket = k.call(&["ticket", "worker", "needs the release"])["ticket"].clone();
    thread::sleep(MANY_TICKS);
    let state = k.wait(|s| agent(s, "worker")["ready"] == true);
    assert_eq!(ticket_status(&state, &ticket), "queued");
    let delivery = &k.call(&["ls"])["kitchens"][0]["delivery"];
    assert_eq!(delivery["awaiting_release"], "attempt-1");

    // The stop wins over a release that arrives after it, and stays.
    k.call(&["hold", "stop"]);
    let late = k.call(&["start-delivery", "attempt-1"]);
    assert_eq!(late["released"], false);
    assert_eq!(late["code"], "stopped");
    thread::sleep(MANY_TICKS);
    let state = k.call(&["status", "--full"]);
    assert_eq!(ticket_status(&state, &ticket), "queued");
    assert_eq!(state["delivery"]["holds"][0]["id"], "stop");

    // The refused release was not kept for later.
    k.call(&["lift-hold", "stop"]);
    thread::sleep(MANY_TICKS);
    let state = k.call(&["status", "--full"]);
    assert_eq!(ticket_status(&state, &ticket), "queued");
    // Neither is another attempt's.
    let other = k.call(&["start-delivery", "attempt-0"]);
    assert_eq!(other["code"], "unknown_attempt");
    assert_eq!(k.call(&["start-delivery", "attempt-1"])["released"], true);
    k.wait(|s| ticket_status(s, &ticket) == "completed");
    // Sent again because its answer was lost.
    assert_eq!(k.call(&["start-delivery", "attempt-1"])["released"], true);

    // The next recovery needs a release of its own.
    commit_recovery(&k, "attempt-2");
    k.call(&["open", "--resume", "--detach"]);
    assert_eq!(
        k.call(&["start-delivery", "attempt-1"])["code"],
        "unknown_attempt"
    );
}
