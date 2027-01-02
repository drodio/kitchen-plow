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
    /// Runs kitchen with `args` against the kitchen root `root` instead of the fixture's own.
    fn run_at_root(&self, root: &Path, args: &[&str]) -> Output {
        self.command()
            .env("KITCHEN_HOME", root)
            .args(args)
            .output()
            .unwrap()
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
        let start = Instant::now();
        loop {
            let v = self.call(&["status", "--full"]);
            if check(&v) {
                return v;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "timed out: {v}");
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
            "ERR_KITCHEN This kitchen's supervisor does not support status filters. Run `kitchen status --full` without filters.",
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
    assert!(changed["schedules"].is_array() && named["schedules"].is_array());
    for args in [
        &["status", "--since", cursor][..],
        &["status", "--full", "--since", "stale.1"],
        &["status", "--full", "--tickets", "nope"],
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
    // Stop just the sous, let a cook finish, then open the sous again without wiping cooks.
    let sous = agent(&state, "sous");
    let pid = sous["handle"]["Hosted"]
        .as_str()
        .unwrap()
        .parse::<i32>()
        .unwrap();
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let id = k.call(&["ticket", "worker", "after sous exits"])["ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    // Reopening preserves the cook and delivers outstanding reports to the sous.
    k.call(&["open", "--detach"]);
    let state = k.wait(|s| {
        s["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == id && t["status"] == "completed")
    });
    assert_eq!(agent(&state, "worker")["execution"], exec);
    let conversation = agent(&state, "sous")["session"].clone();
    k.wait(|s| {
        s["reports"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["acknowledged"] == false)
            .all(|r| r["sent_to"] == conversation)
    });
    let out = k.command().args(["peek", "worker"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("UNSUPPORTED"));
}
/// open --detach --no-wait returns while the sous still sits on Claude's first-run screens, but a
/// detached resume waits for it; it becomes ready once it gets past them. --no-wait is refused
/// without --detach.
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
    // A detached resume finding the sous running still waits for its check-in.
    let mut resume = k
        .command()
        .args(["open", "--resume", "--detach"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_secs(1));
    assert!(
        resume.try_wait().unwrap().is_none(),
        "the resume did not wait"
    );
    fs::remove_file(&first_run).unwrap();
    let out = resume.wait_with_output().unwrap();
    assert!(out.status.success());
    let resumed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(resumed["already_running"], true, "{resumed}");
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
/// Fixture state whose worker owns hooks run by this test process: the test host owns a hook
/// whose parent is the handle's process.
fn owned_hook_state() -> Value {
    let mut state: Value = serde_json::from_str(include_str!("fixtures/v0/state.json")).unwrap();
    state["agents"]["worker"]["handle"] = json!({"Hosted": std::process::id().to_string()});
    state
}
fn run_hook(command: &mut Command, payload: Value) -> Output {
    let mut child = command
        .args(["hook", "--marker"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{payload}").unwrap();
    child.wait_with_output().unwrap()
}
#[test]
fn hook_ignores_state_from_a_newer_kitchen() {
    let k = Kitchen::new();
    let mut state = owned_hook_state();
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
        (9, false),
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
        let out = run_hook(
            k.command()
                .env("KITCHEN_EXECUTION", execution.as_str().unwrap())
                .env("KITCHEN_INSTANCE", &home)
                .env("CLAUDE_CODE_MESSAGING_SOCKET", "/inbox.sock"),
            json!({"hook_event_name":"Stop","session_id":"s","last_assistant_message":"done"}),
        );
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
/// A cook's ticket starts with the skills a small model matched to it, and its first DONE is
/// held back once for the learning question before the report is recorded.
#[test]
fn tickets_start_with_matched_skills_and_done_asks_what_was_learned() {
    let k = Kitchen::new();
    let state = owned_hook_state();
    let home = k.home.path().join("kitchens/learn");
    fs::create_dir_all(home.join("events")).unwrap();
    fs::write(home.join("state.json"), serde_json::to_vec(&state).unwrap()).unwrap();
    let plugin = k.home.path().join("learn-plugin");
    for name in ["how-to-find-an-address", "how-to-merge-a-pr"] {
        fs::create_dir_all(plugin.join("skills").join(name)).unwrap();
        fs::write(
            plugin.join("skills").join(name).join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Use when {name}\n---\n"),
        )
        .unwrap();
    }
    // The model's reply names one real skill and one that doesn't exist.
    let bin = k.home.path().join("learn-bin");
    fs::create_dir_all(&bin).unwrap();
    release::write_executable(
        &bin.join("claude"),
        b"#!/bin/sh\ncase \"$(cat)\" in *how-to-find-an-address*\"Kitchen ticket\"*) printf 'how-to-find-an-address\\nhow-to-invented\\n';; esac\n",
        "755",
    );
    let hook = |payload: Value| {
        let out = run_hook(
            k.command()
                .env(
                    "KITCHEN_EXECUTION",
                    state["agents"]["worker"]["execution"].as_str().unwrap(),
                )
                .env("KITCHEN_INSTANCE", &home)
                .env("CLAUDE_PLUGIN_ROOT", &plugin)
                .env(
                    "PATH",
                    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
                ),
            payload,
        );
        assert!(out.status.success());
        let events = fs::read_dir(home.join("events")).unwrap().count();
        (String::from_utf8(out.stdout).unwrap(), events)
    };
    let (out, before) = hook(
        json!({"hook_event_name":"UserPromptSubmit","session_id":"s","prompt":"Kitchen ticket t1\nFrom: sous\nsend the gift"}),
    );
    let context: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        context["hookSpecificOutput"]["additionalContext"],
        "Load these skills before acting on this ticket: how-to-find-an-address."
    );
    let done = "Sent.\nSTATUS: DONE";
    let (out, events) =
        hook(json!({"hook_event_name":"Stop","session_id":"s","last_assistant_message":done}));
    let held: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(held["decision"], "block");
    assert!(
        held["reason"]
            .as_str()
            .unwrap()
            .contains("did you learn something another agent would need")
    );
    assert_eq!(events, before, "a held DONE is not recorded as the report");
    let (out, events) = hook(
        json!({"hook_event_name":"Stop","session_id":"s","stop_hook_active":true,"last_assistant_message":done}),
    );
    assert!(out.is_empty());
    assert_eq!(events, before + 1);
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
    k.call(&["open", "--detach"]);
    let state = k.wait(|s| s["reports"][0]["sent_to"].is_string());
    assert_ne!(agent(&state, "sous")["execution"], old);
    assert_eq!(agent(&state, "worker")["execution"], worker);
    assert_eq!(
        state["reports"][0]["sent_to"],
        agent(&state, "sous")["session"]
    );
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
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("attach sous"));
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
        assert!(String::from_utf8_lossy(&output.stderr).contains("attach sous"));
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
fn hire_uses_flag_then_folder_then_global_then_claude() {
    let k = Kitchen::new();
    let _mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    k.call(&["hire", "builtin"]);
    write_global(&k, r#"{"defaultCookBackend":"codex"}"#);
    k.call(&["hire", "global"]);
    k.call(&["hire", "explicit", "--backend", "claude"]);
    let folder = k.cwd.join(".kitchen.json");
    fs::write(&folder, r#"{"defaultCookBackend":"claude"}"#).unwrap();
    k.call(&["hire", "local"]);
    let status = k.call(&["status", "--full"]);
    for name in ["sous", "builtin", "explicit", "local"] {
        assert_eq!(agent(&status, name)["backend"], "claude", "{name}");
    }
    assert_eq!(agent(&status, "global")["backend"], "codex");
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
                                          "env": {"GLOBAL_VAR": "g"}},
                             "pluginDirs": ["tools/cook-plugin"]}}
    });
    write_global(&k, global.to_string());
    fs::write(
        k.cwd.join(".kitchen.json"),
        r#"{
          "globalPluginDirs": false,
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
    // globalPluginDirs false drops the global file's plugin folders from every role and keeps
    // the rest of it. A cook loses only the plugin and server the file names; every other plugin, server and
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
        [folder.join("tools/sous-plugin").display().to_string()]
    );
    // Without the key, the global plugin folders come before the folder's own.
    let file = k.cwd.join(".kitchen.json");
    let text = fs::read_to_string(&file).unwrap();
    fs::write(&file, text.replace(r#""globalPluginDirs": false,"#, "")).unwrap();
    k.call(&["hire", "cook2"]);
    let s2 = k.wait(|s| agent(s, "cook2")["ready"] == true);
    assert_eq!(
        extra_plugin_dirs(&k, agent(&s2, "cook2")),
        [
            root.join("tools/cook-plugin").display().to_string(),
            folder.join("tools/cook-plugin").display().to_string()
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
        (
            &folder,
            br#"{"defaultCookBackend":"typo"}"#,
            0o644,
            "invalid type or shape",
        ),
        // The rejected value, here a misplaced secret, stays out of the error.
        (
            &folder,
            br#"{"cooks":{"claude":{"settings":"sk-SECRET"}}}"#,
            0o644,
            "invalid type or shape at line 1 column 42",
        ),
        (&folder, b"\xff", 0o644, "valid UTF-8"),
        // globalPluginDirs is true or false; an explicit null is not leaving it out.
        (
            &folder,
            br#"{"globalPluginDirs":null}"#,
            0o644,
            "invalid type or shape",
        ),
        (
            &folder,
            br#"{"globalPluginDirs":"no"}"#,
            0o644,
            "invalid type or shape",
        ),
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
        json!({"ok":true,"backends":["claude","codex","agy"],"version":7})
    );
}

#[test]
fn versioned_protocol_and_state_refuse_newer_formats() {
    use std::{io::Read, os::unix::net::UnixStream};
    let k = Kitchen::new();
    k.open();
    assert_eq!(k.call(&["status"])["version"], 7);
    let state_path = k.instance().join("state.json");
    let state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    assert_eq!(state["version"], 8);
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
    let refused = send(r#"{"op":"wake","version":8}"#)["error"]
        .as_str()
        .unwrap()
        .to_owned();
    let pid = &before["supervisor_pid"];
    let id = before["kitchen_id"].as_str().unwrap();
    assert_eq!(
        refused,
        format!(
            "UNSUPPORTED: this kitchen's supervisor (pid {pid}) runs an older build and reads up to format version 7, but the request uses version 8. Restart it with kill {pid}, then kitchen --kitchen-id {id} open --resume."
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
    state["version"] = json!(9);
    fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    let out = k.command().args(["open", "--detach"]).output().unwrap();
    assert!(!out.status.success());
    let log = fs::read_to_string(k.instance().join("supervisor.log")).unwrap();
    assert!(
        log.contains("UNSUPPORTED: state file") && log.contains("uses kitchen format version 9"),
        "{log}"
    );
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
    assert!(core.contains("Never print Yoke's `control.json`"));
    assert!(core.contains("`jq` to read only the specific non-secret field"));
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
        assert!(String::from_utf8_lossy(&output.stderr).contains("attach sous"));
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
fn a_permission_prompt_is_reported_once_and_clears_when_the_turn_ends() {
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
    assert_eq!(blocked.len(), 1, "{after}");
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
            assert_eq!(
                agent(&after, name)["execution"],
                agent(&current, name)["execution"]
            );
            assert_eq!(
                agent(&after, name)["handle"],
                agent(&current, name)["handle"]
            );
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
fn failed_claude_resume_starts_fresh_and_reports_the_loss() {
    let k = Kitchen::new();
    k.open();
    let state = k.call(&["status", "--full"]);
    unsafe {
        libc::kill(
            state["supervisor_pid"].as_i64().unwrap() as i32,
            libc::SIGKILL,
        );
        libc::kill(
            agent(&state, "sous")["handle"]["Hosted"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap(),
            libc::SIGKILL,
        );
    }
    thread::sleep(Duration::from_millis(100));
    let path = k.instance().join("state.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    fs::remove_file(saved["agents"]["sous"]["transcript"].as_str().unwrap()).unwrap();
    saved["agents"]["sous"]["session"] = json!("missing-session");
    fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    k.call(&["open", "--resume", "--detach"]);
    let after = k.wait(|s| agent(s, "sous")["ready"] == true);
    assert_ne!(agent(&after, "sous")["session"], "missing-session");
    assert!(after["reports"].as_array().unwrap().iter().any(|r| {
        r["text"]
            .as_str()
            .unwrap()
            .contains("Could not resume sous conversation missing-session")
    }));
}

#[test]
fn rejected_codex_resume_starts_fresh_and_reports_the_loss() {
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
    let after =
        k.wait(|s| agent(s, "sous")["ready"] == true && agent(s, "worker")["ready"] == true);
    // The fresh conversation also takes the permissions in effect now.
    assert_eq!(agent(&after, "worker")["permissions"], "yolo");
    let fresh = mock.requests().split_off(resumed);
    let thread = fresh
        .iter()
        .find(|r| r["method"] == "thread/start")
        .unwrap();
    assert_eq!(thread["params"]["approvalPolicy"], "never");
    // It keeps the hire's .kitchen.json settings, as a resume would.
    assert_eq!(
        thread["params"]["config"]["shell_environment_policy.set"]["FOO"],
        "1"
    );
    assert_ne!(
        agent(&after, "worker")["session"],
        agent(&before, "worker")["session"]
    );
    assert_eq!(agent(&after, "worker")["backend"], "codex");
    assert!(after["reports"].as_array().unwrap().iter().any(|r| {
        r["text"]
            .as_str()
            .unwrap()
            .contains("\"message\":\"request refused\"")
    }));
    assert!(
        after["reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["ticket"] == ticket && r["outcome"] == "completed")
    );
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
        json!({"updated": true, "from": format!("v{}-41", env!("CARGO_PKG_VERSION")), "to": tag, "restarted": [name]})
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

    let out = update(&k, &exe, &releases, Some(42));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["updated"], false);
    assert_eq!(answer["restarted"], json!([]));
    assert_eq!(
        k.call(&["status", "--full"])["supervisor_pid"],
        new_supervisor
    );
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
    assert_eq!(saved["version"], 8);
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
    assert_eq!(saved["version"], 8);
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

#[test]
fn commands_without_a_kitchen_leave_no_kitchen_folders() {
    let k = Kitchen::new();
    let root = k.home.path().join("kitchen root");
    let run = |args: &[&str]| k.run_at_root(&root, args);
    for args in [
        &["status"][..],
        &["peek", "sous"],
        &["open", "--resume", "--detach"],
    ] {
        let out = run(args);
        assert!(!out.status.success(), "{args:?}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            error.contains("No ") && error.contains("kitchen"),
            "{args:?}: {error}"
        );
    }
    for args in [&["ls"][..], &["roles"]] {
        let out = run(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    for args in [
        &["--kitchen-id", "nope", "open", "--detach"][..],
        &["--kitchen", "nope", "open", "--detach"],
    ] {
        assert!(!run(args).status.success(), "{args:?}");
    }
    for flag in ["--kitchen", "--kitchen-id"] {
        let out = run(&[flag, "nope", "open", "gui", "--detach"]);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains(&format!("drop {flag}")), "{error}");
    }
    let out = k.run_at_root(Path::new(""), &["open", "--detach"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains(
        "KITCHEN_HOME is set but empty. Set it to the kitchen root or unset it to use the default root."
    ));
    assert_eq!(fs::read_dir(&k.cwd).unwrap().count(), 0);
    assert!(!root.exists());
    fs::create_dir(&root).unwrap();
    assert!(!run(&["status"]).status.success());
    assert!(run(&["ls"]).status.success());
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
}

/// Without KITCHEN_HOME the kitchen root is ~/.kitchen when anything is there and ~/.plow/kitchen
/// otherwise; KITCHEN_HOME wins over both. Nothing is made where the root is not, and a
/// ~/.kitchen that leads nowhere is an error.
#[test]
fn the_default_kitchen_root_is_an_existing_dot_kitchen_or_else_plow_kitchen() {
    let default = |k: &Kitchen| {
        let mut c = k.command();
        c.env_remove("KITCHEN_HOME");
        c
    };
    // open NAME outside a checkout makes the kitchen root, then stops.
    let make_root = |c: &mut Command| {
        let out = c.args(["open", "gui", "--detach"]).output().unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("needs a git work tree"), "{error}");
    };
    // A file in place of the root shows which root a command reads.
    let reads = |k: &Kitchen, root: &Path| {
        fs::write(root, "").unwrap();
        let out = default(k).arg("status").output().unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        let said = format!("The kitchen root {} is not a folder.", root.display());
        assert!(error.contains(&said), "{error}");
    };

    let k = Kitchen::new();
    let (old, new) = (
        k.home.path().join(".kitchen"),
        k.home.path().join(".plow/kitchen"),
    );
    make_root(&mut default(&k));
    assert!(new.is_dir());
    assert!(!old.exists());
    fs::remove_dir(&new).unwrap();
    reads(&k, &new);
    std::os::unix::fs::symlink(k.home.path().join("gone"), &old).unwrap();
    let out = default(&k).arg("ls").output().unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        error.contains(&format!("cannot read {}", old.display())),
        "{error}"
    );

    let k = Kitchen::new();
    let (old, plow) = (k.home.path().join(".kitchen"), k.home.path().join(".plow"));
    fs::create_dir(&old).unwrap();
    fs::write(old.join("config.toml"), "").unwrap();
    make_root(&mut default(&k));
    assert!(!plow.exists());
    fs::remove_file(old.join("config.toml")).unwrap();
    let set = k.home.path().join("set root");
    make_root(k.command().env("KITCHEN_HOME", &set));
    assert!(set.is_dir());
    assert!(!plow.exists());
    fs::remove_dir(&old).unwrap();
    reads(&k, &old);
    assert!(!plow.exists());
}

/// A kitchen root that exists but is not a folder, or that lies below a file, is refused before
/// any command acts, so open NAME adds no worktree.
#[test]
fn a_kitchen_root_that_is_a_file_is_refused() {
    let mut k = Kitchen::new();
    let file = k.home.path().join("root-file");
    fs::write(&file, "").unwrap();
    let repo = k.home.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
    k.cwd = repo.clone();
    let below = file.join("root");
    for (root, said) in [
        (
            &file,
            format!("The kitchen root {} is not a folder.", file.display()),
        ),
        (
            &below,
            format!("cannot read the kitchen root {}", below.display()),
        ),
    ] {
        for args in [&["status"][..], &["open", "gui", "--detach"]] {
            let error = String::from_utf8_lossy(&k.run_at_root(root, args).stderr).into_owned();
            assert!(error.contains(&said), "{args:?}: {error}");
        }
    }
    assert!(!k.home.path().join("repo-gui").exists());
    assert_eq!(git(&repo, &["branch", "--list", "gui"]), "");
}

/// open NAME creates a missing kitchen root before adding the worktree, so a root inside the new
/// worktree's folder is refused instead of being supplied by the branch's checkout.
#[test]
fn open_name_refuses_a_worktree_that_would_hold_the_kitchen_root() {
    let mut k = Kitchen::new();
    let repo = k.home.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
    git(&repo, &["checkout", "-q", "-b", "gui"]);
    fs::create_dir(repo.join(".kroot")).unwrap();
    fs::write(repo.join(".kroot/config.toml"), "permissions = \"yolo\"\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "kitchen root"]);
    git(&repo, &["checkout", "-q", "main"]);
    k.cwd = repo;
    let root = k.home.path().join("repo-gui/.kroot");
    let out = k.run_at_root(&root, &["open", "gui", "--detach"]);
    if out.status.success() {
        let status = k.run_at_root(&root, &["--kitchen", "gui", "status", "--full"]);
        k.run_at_root(&root, &["--kitchen", "gui", "close"]);
        panic!(
            "open gui used the checkout's kitchen root: {}",
            String::from_utf8_lossy(&status.stdout)
        );
    }
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("exists but isn't a worktree"), "{error}");
    assert!(!root.join("config.toml").exists());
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

/// Polls a full status until `check` holds, for longer than `Kitchen::wait`: a crash is noticed
/// within seconds, and restored after a pause.
fn wait_restored(k: &Kitchen, mut check: impl FnMut(&Value) -> bool) -> Value {
    let start = Instant::now();
    loop {
        let v = k.call(&["status", "--full"]);
        if check(&v) {
            return v;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "timed out: {v}");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_crashed_team_comes_back_one_agent_first_and_resends_nothing() {
    let k = Kitchen::new();
    let _codex = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    let settings = k.cwd.join(".kitchen/config.toml");
    fs::create_dir(k.cwd.join(".kitchen")).unwrap();
    fs::write(&settings, "permissions = \"yolo\"\n").unwrap();
    k.open();
    let cooks = ["a", "b", "c", "d", "x"];
    for name in &cooks[..4] {
        k.call(&["hire", name]);
    }
    k.call(&["hire", "x", "--backend", "codex"]);
    k.wait(|s| agent(s, "x")["ready"] == true);
    let codex = k.call(&["ticket", "x", "sleep=5 goes on without its window"])["ticket"].clone();
    let cut_off = k.call(&["ticket", "a", "sleep=60 cut off"])["ticket"].clone();
    let queued = k.call(&["ticket", "a", "still waiting"])["ticket"].clone();
    let status = |s: &Value, id: &Value| {
        let mut tickets = s["tickets"].as_array().unwrap().iter();
        tickets.find(|t| t["id"] == *id).unwrap()["status"].clone()
    };
    let before = k.wait(|s| {
        [&cut_off, &codex]
            .iter()
            .all(|id| status(s, id) == "delivered")
    });

    // While the first one back hasn't checked in, no other starts.
    let hold = k.home.path().join("first-run");
    fs::write(&hold, "").unwrap();
    fs::write(&settings, "permissions = \"auto\"\n").unwrap();
    // One loses its terminal and says goodbye first; the others just die.
    let d = agent(&before, "d")["handle"]["Hosted"].as_str().unwrap();
    unsafe { libc::kill(d.parse().unwrap(), libc::SIGHUP) };
    kill_hosted_agents(&before, &["sous", "a", "b", "c", "x"]);
    let moved =
        |s: &Value, name: &str| agent(s, name)["execution"] != agent(&before, name)["execution"];
    wait_restored(&k, |s| moved(s, "sous"));
    thread::sleep(Duration::from_secs(2));
    let held = k.call(&["status", "--full"]);
    assert!(!cooks.iter().any(|name| moved(&held, name)), "{held}");
    // A cook that is on its way back takes tickets.
    let late = k.call(&["ticket", "b", "sent meanwhile"])["ticket"].clone();

    fs::remove_file(&hold).unwrap();
    let after = wait_restored(&k, |s| {
        let starting = cooks
            .iter()
            .filter(|name| moved(s, name) && agent(s, name)["ready"] == false);
        assert!(starting.count() <= 3, "{s}");
        status(s, &queued) == "completed"
            && status(s, &late) == "completed"
            && status(s, &codex) == "completed"
            && cooks
                .iter()
                .all(|name| moved(s, name) && agent(s, name)["ready"] == true)
    });
    for name in ["sous", "a", "b", "c", "d", "x"] {
        assert_eq!(
            agent(&after, name)["session"],
            agent(&before, name)["session"]
        );
        let permissions = |s: &Value| agent(s, name)["permissions"].clone();
        assert_eq!(
            (permissions(&before), permissions(&after)),
            (json!("yolo"), json!("auto"))
        );
    }
    assert_eq!(status(&after, &cut_off), "interrupted");
    let reports = after["reports"].as_array().unwrap().iter();
    assert_eq!(reports.filter(|r| r["ticket"] == cut_off).count(), 1);
    let execution = agent(&after, "a")["execution"].as_str().unwrap();
    let received = k
        .instance()
        .join("agents")
        .join(execution)
        .join("received.jsonl");
    assert!(!fs::read_to_string(received).unwrap().contains("cut off"));
}

#[test]
fn an_agent_that_dies_again_after_its_restore_stays_stopped() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "eng"]);
    let before = k.wait(|s| agent(s, "eng")["ready"] == true);
    fs::write(k.instance().join("exit-resume"), "").unwrap();
    kill_hosted_agents(&before, &["eng"]);
    let again = |s: &Value| {
        let reports = s["reports"].as_array().unwrap().iter();
        reports
            .filter(|r| r["cook"] == "eng" && r["text"].as_str().unwrap().contains("stopped again"))
            .count()
    };
    let left = wait_restored(&k, |s| again(s) == 1);
    let tried = agent(&left, "eng")["execution"].clone();
    assert_ne!(tried, agent(&before, "eng")["execution"]);
    thread::sleep(Duration::from_secs(10));
    let later = k.call(&["status", "--full"]);
    assert_eq!(
        (again(&later), &agent(&later, "eng")["execution"]),
        (1, &tried)
    );

    fs::remove_file(k.instance().join("exit-resume")).unwrap();
    k.call(&["open", "--resume", "--detach"]);
    let back = k.wait(|s| agent(s, "eng")["ready"] == true);
    assert_eq!(
        agent(&back, "eng")["session"],
        agent(&before, "eng")["session"]
    );
}

#[test]
fn agents_stopped_on_purpose_or_found_dead_wait_for_a_resume() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "eng"]);
    let before = k.wait(|s| agent(s, "eng")["ready"] == true);
    let stays_down = |old: &Value| {
        thread::sleep(Duration::from_secs(10));
        let now = k.call(&["status", "--full"]);
        let eng = agent(&now, "eng");
        assert_eq!(eng["execution"], agent(old, "eng")["execution"]);
        assert_eq!(eng["ready"], false);
    };
    // Suspended while it waits to be restored.
    kill_hosted_agents(&before, &["eng"]);
    wait_restored(&k, |s| agent(s, "eng")["crashed"].is_number());
    k.call(&["suspend"]);
    k.wait_for_supervisor_exit();
    k.open();
    stays_down(&before);

    // Dead before this supervisor started, as after a reboot.
    k.call(&["open", "--resume", "--detach"]);
    let back = k.wait(|s| agent(s, "eng")["ready"] == true);
    kill_supervisor(&k);
    kill_hosted_agents(&back, &["eng"]);
    let _ = k.command().args(["open", "--detach"]).output().unwrap();
    stays_down(&back);

    // Nor does a restore that the last supervisor still had to do happen now, and it says so.
    k.call(&["open", "--resume", "--detach"]);
    let back = k.wait(|s| agent(s, "eng")["ready"] == true);
    kill_hosted_agents(&back, &["eng"]);
    wait_restored(&k, |s| agent(s, "eng")["crashed"].is_number());
    kill_supervisor(&k);
    let _ = k.command().args(["open", "--detach"]).output().unwrap();
    stays_down(&back);
    let state = k.call(&["status", "--full"]).to_string();
    assert!(state.contains("Could not restore eng: kitchen's supervisor stopped first"));
    assert!(!state.contains("stopped again"), "{state}");
}

#[test]
fn a_crashed_codex_cook_whose_thread_cannot_resume_is_left_as_it_is() {
    let k = Kitchen::new();
    let mock = codex_mock::Server::start(&k.home.path().join("codex.sock"));
    k.open();
    k.call(&["hire", "x", "--backend", "codex"]);
    let before = k.wait(|s| agent(s, "x")["ready"] == true);
    mock.reject(&["thread/resume"]);
    let asked = mock.requests().len();
    kill_hosted_agents(&before, &["x"]);
    let sent = k.call(&["ticket", "x", "waits"])["ticket"].clone();
    let after = wait_restored(&k, |s| s.to_string().contains("Could not restore x"));
    assert!(after.to_string().contains("1 queued ticket(s) wait"));
    let (old, new) = (agent(&before, "x"), agent(&after, "x"));
    assert_eq!(
        (&old["session"], &old["execution"]),
        (&new["session"], &new["execution"])
    );
    let mut tickets = after["tickets"].as_array().unwrap().iter();
    assert_eq!(
        tickets.find(|t| t["id"] == sent).unwrap()["status"],
        "queued"
    );
    let replaced = |r: &Value| {
        ["thread/start", "thread/archive"]
            .map(Value::from)
            .contains(&r["method"])
    };
    assert!(!mock.requests()[asked..].iter().any(replaced));
}

#[test]
fn a_crash_not_noticed_yet_loses_no_conversation_or_ticket() {
    let k = Kitchen::new();
    let settings = k.cwd.join(".kitchen/config.toml");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(&settings, "permissions = \"yolo\"\n").unwrap();
    k.open();
    k.call(&["hire", "eng"]);
    let before = k.wait(|s| agent(s, "sous")["ready"] == true && agent(s, "eng")["ready"] == true);
    // One whose conversation was never saved starts a new one, and its queue still waits for it.
    let transcript = agent(&before, "eng")["transcript"].as_str().unwrap();
    fs::remove_file(transcript).unwrap();
    kill_hosted_agents(&before, &["sous", "eng"]);
    let sent = k.call(&["ticket", "eng", "sent at once"])["ticket"].clone();
    fs::write(&settings, "permissions = \"auto\"\n").unwrap();
    k.call(&["open", "--detach"]);
    let after = k.wait(|s| agent(s, "sous")["ready"] == true);
    assert_eq!(
        agent(&after, "sous")["session"],
        agent(&before, "sous")["session"]
    );
    assert_eq!(agent(&after, "sous")["permissions"], "auto");
    let after = wait_restored(&k, |s| {
        let sent = s["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == sent)
            .unwrap();
        assert_ne!(sent["status"], "interrupted");
        sent["status"] == "completed"
    });
    assert_ne!(
        agent(&after, "eng")["session"],
        agent(&before, "eng")["session"]
    );
}

#[test]
fn opening_after_a_crash_still_restores_the_sous_first_and_keeps_its_queue() {
    let k = Kitchen::new();
    k.open();
    k.call(&["hire", "eng"]);
    let before = k.wait(|s| agent(s, "sous")["ready"] == true && agent(s, "eng")["ready"] == true);
    fs::remove_file(agent(&before, "sous")["transcript"].as_str().unwrap()).unwrap();
    let hold = k.home.path().join("first-run");
    fs::write(&hold, "").unwrap();
    kill_hosted_agents(&before, &["sous", "eng"]);
    let sent = k.call(&["ticket", "sous", "sent at once"])["ticket"].clone();
    k.call(&["open", "--detach", "--no-wait"]);
    thread::sleep(Duration::from_secs(10));
    let held = k.call(&["status", "--full"]);
    assert_eq!(
        agent(&held, "eng")["execution"],
        agent(&before, "eng")["execution"]
    );
    fs::remove_file(&hold).unwrap();
    wait_restored(&k, |s| {
        let sent = s["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == sent)
            .unwrap();
        assert_ne!(sent["status"], "interrupted");
        sent["status"] == "completed" && agent(s, "eng")["ready"] == true
    });
}
