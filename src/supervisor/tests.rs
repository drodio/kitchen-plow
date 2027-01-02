use super::*;
mod attempts;
mod hold;
mod lifecycle;
mod liveness;
mod schedules;
fn request(value: Value) -> Request {
    serde_json::from_value(value).unwrap()
}
struct TestHome {
    root: tempfile::TempDir,
    home: PathBuf,
}
impl TestHome {
    fn path(&self) -> &Path {
        &self.home
    }
}
fn active() -> (TestHome, Supervisor) {
    let root = tempfile::tempdir().unwrap();
    let home = TestHome {
        home: root.path().join("kitchens/test"),
        root,
    };
    fs::create_dir_all(home.path()).unwrap();
    fs::write(
        home.path().join("project.json"),
        json!({"name":"test","cwd":home.path()}).to_string(),
    )
    .unwrap();
    let mut s = Supervisor::new(
        home.path().into(),
        Box::new(crate::host::Multiplexer::new(home.path()).unwrap()),
    )
    .unwrap();
    s.state.agents.insert("eng".into(),serde_json::from_value(json!({"name":"eng","role":"eng","cwd":home.path(),"execution":"main-session","handle":{"Terminal":platform::Process::capture(std::process::id()).unwrap()},"socket":null,"ready":true,"busy":true,"prompt":"p1","ticket_prompt":"p1","active":"t1"})).unwrap());
    s.state.tickets.push(Ticket {
        id: "t1".into(),
        cook: "eng".into(),
        text: "work".into(),
        status: "delivered".into(),
        origin: None,
        reply_to: None,
        from: None,
        notice: false,
        queued_at: None,
        finished_at: None,
        uid: None,
        attempts: vec![],
    });
    // Each Claude execution the tests name has checked in through its delivery mod.
    for execution in ["main-session", "sous-session", "sous-execution"] {
        let mailbox = home.path().join("agents").join(execution).join("mailbox");
        fs::create_dir_all(&mailbox).unwrap();
        fs::write(mailbox.join("ready"), "test").unwrap();
    }
    (home, s)
}
#[allow(dead_code)]
mod codex_mock {
    include!("../../tests/support/codex.rs");
}
#[test]
fn status_metadata_has_names_states_ids_and_times_but_no_text() {
    let (_home, mut s) = active();
    s.state.agents.insert("sous".into(), serde_json::from_value(json!({"name":"sous","role":"sous","cwd":"/w","execution":"sous-session","handle":{"Terminal":platform::Process::capture(std::process::id()).unwrap()},"socket":null,"ready":true,"busy":false})).unwrap());
    s.state.tickets[0].text = "SECRET TICKET TEXT".into();
    s.state.tickets[0].queued_at = Some(1_795_000_000);
    s.state.tickets.push(Ticket {
        id: "t2abcdefg".into(),
        cook: "sous".into(),
        text: "SECRET FROM AFAR".into(),
        status: "queued".into(),
        origin: Some("/k/kitchens/other-kitchen".into()),
        reply_to: None,
        from: None,
        notice: false,
        queued_at: Some(1_795_000_100),
        finished_at: None,
        uid: None,
        attempts: vec![],
    });
    s.state
        .report("t1", "SECRET REPORT TEXT".into(), "completed");
    let v = s
        .command(&request(json!({"op":"status-metadata"})))
        .unwrap();
    let text = v.to_string();
    for secret in ["SECRET", "work", "prompt", "screen", "text"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(
        keys(&v),
        ["agents", "kitchen_id", "reports", "sous", "tickets"]
    );
    assert_eq!(
        keys(&v["agents"][0]),
        ["busy", "name", "role", "sous", "state"]
    );
    assert_eq!(
        keys(&v["tickets"][0]),
        ["first_seen", "from", "id", "state", "to"]
    );
    assert_eq!(
        keys(&v["reports"][0]),
        ["first_seen", "from", "id", "outcome", "ticket", "to"]
    );
    let eng = v["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "eng")
        .unwrap();
    assert_eq!(
        (eng["busy"].clone(), eng["sous"].clone()),
        (json!(true), json!("sous"))
    );
    let sous = v["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "sous")
        .unwrap();
    assert_eq!(sous["sous"], Value::Null);
    assert_eq!(
        v["tickets"][0],
        json!({"id":"t1","from":"sous","to":"eng","state":"completed","first_seen":1_795_000_000u64})
    );
    assert_eq!(
        v["tickets"][1],
        json!({"id":"t2abcdef","from":"kitchen:other-kitchen","to":"sous","state":"queued","first_seen":1_795_000_100u64})
    );
    assert_eq!(
        (
            v["reports"][0]["from"].clone(),
            v["reports"][0]["to"].clone(),
            v["reports"][0]["ticket"].clone()
        ),
        (json!("eng"), json!("sous"), json!("t1"))
    );
    assert!(v["reports"][0]["first_seen"].as_u64().is_some());
}

#[test]
fn close_is_not_stopped_when_codex_retirement_fails() {
    for archived in [true, false] {
        let (home, mut s) = active();
        let path = home.path().join("codex.sock");
        let mock = codex_mock::Server::start(&path);
        if !archived {
            mock.reject(&["thread/archive"]);
        }
        s.codex = codex::Runtime::for_test(&path);
        let a = s.state.agents.get_mut("eng").unwrap();
        a.backend = Backend::Codex;
        a.handle = Handle::Starting;
        a.session = Some("thread-1".into());
        a.prompt = None;
        let response = s.command(&request(json!({"op":"close"}))).unwrap();
        assert_eq!(response["stopped"], archived, "{response}");
        if !archived {
            assert!(
                response["warnings"]
                    .to_string()
                    .contains("thread/archive failed"),
                "{response}"
            );
        }
    }
}
#[test]
fn clock_out_stops_the_ui_created_by_buffered_bootstrap() {
    struct RecordingHost(std::rc::Rc<std::cell::RefCell<Vec<String>>>);
    impl Host for RecordingHost {
        fn start(&mut self, _: &crate::session::Launch) -> Result<String> {
            self.0.borrow_mut().push("start".into());
            Ok("ui".into())
        }
        fn stop(&mut self, handle: &str) -> Result<()> {
            self.0.borrow_mut().push(format!("stop:{handle}"));
            Ok(())
        }
        fn alive(&mut self, _: &str) -> bool {
            true
        }
        fn view(&self, _: &str) -> String {
            String::new()
        }
        fn close(&mut self) -> Result<()> {
            Ok(())
        }
    }
    let (home, mut s) = active();
    let path = home.path().join("codex.sock");
    let _mock = codex_mock::Server::start(&path);
    fs::write(
        s.home.join("project.json"),
        serde_json::to_vec(&json!({"name":"test","cwd":home.path()})).unwrap(),
    )
    .unwrap();
    s.codex = codex::Runtime::for_test(&path);
    let eng = s.state.agents["eng"].clone();
    let thread = s
        .codex
        .client()
        .unwrap()
        .start_thread(&eng, json!({}))
        .unwrap();
    let a = s.state.agents.get_mut("eng").unwrap();
    a.backend = Backend::Codex;
    a.handle = Handle::Starting;
    a.session = Some(thread);
    a.active = None;
    a.ticket_prompt = None;
    let turn = s
        .codex
        .client()
        .unwrap()
        .start_turn(a, "bootstrap", &[])
        .unwrap();
    a.prompt = Some(turn);
    let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    s.host = Box::new(RecordingHost(calls.clone()));
    s.command(&request(json!({"op":"clock-out","name":"eng"})))
        .unwrap();
    assert_eq!(*calls.borrow(), ["start", "stop:ui"]);
    assert!(!s.state.agents.contains_key("eng"));
}
#[test]
fn fixture_wiki_is_owned_and_removed() {
    let (home, s) = active();
    fs::write(
        s.home.join("project.json"),
        serde_json::to_vec(&json!({"name":"test","cwd":s.home})).unwrap(),
    )
    .unwrap();
    let wiki = crate::project::wiki(&s.home).unwrap().0;
    assert!(wiki.starts_with(home.root.path()));
    assert!(wiki.is_dir());
    drop(s);
    drop(home);
    assert!(!wiki.exists());
}
#[test]
fn dead_claude_before_checkin_keeps_its_queue() {
    let (_home, mut s) = active();
    let a = s.state.agents.get_mut("eng").unwrap();
    a.handle = Handle::Hosted("missing".into());
    a.ready = false;
    a.active = None;
    s.state.tickets[0].status = "queued".into();
    fs::remove_file(s.home.join("agents/main-session/mailbox/ready")).unwrap();
    s.tick().unwrap();
    assert_eq!(s.state.tickets[0].status, "queued");
    assert!(s.state.reports.is_empty());
}
#[test]
fn dead_resumed_claude_preserves_queue_before_checkin() {
    let (_home, mut s) = active();
    let a = s.state.agents.get_mut("eng").unwrap();
    a.handle = Handle::Hosted("missing".into());
    a.ready = false;
    a.session = Some("saved-conversation".into());
    a.startup_deadline = Some(crate::pause::now() + 30);
    let mut queued = s.state.tickets[0].clone();
    queued.id = "queued".into();
    queued.status = "queued".into();
    s.state.tickets.push(queued);
    for _ in 0..2 {
        s.last_liveness = None;
        s.tick().unwrap();
        assert_eq!(s.state.tickets[0].status, "interrupted");
        assert_eq!(s.state.tickets[1].status, "queued");
        let a = &s.state.agents["eng"];
        assert!(!a.ready && !a.busy);
        assert!(a.active.is_none() && a.prompt.is_none() && a.ticket_prompt.is_none());
    }
    // The interrupted ticket, and one notice that the queued one waits for a resume.
    assert_eq!(s.state.reports.len(), 2);
    assert!(s.state.reports[1].text.contains("1 queued ticket(s) wait"));
}
#[test]
fn buffered_completion_survives_clock_out() {
    let (home, mut s) = active();
    s.state.agents.get_mut("eng").unwrap().handle = Handle::Hosted("missing".into());
    fs::write(home.path().join("events/1.json"), serde_json::to_vec(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p1","last_assistant_message":"done"}})).unwrap()).unwrap();
    s.command(&request(json!({"op":"clock-out","name":"eng"})))
        .unwrap();
    assert_eq!(s.state.reports[0].outcome, "completed");
}
#[test]
#[ignore = "live host check: requires the installed session host"]
fn close_waits_after_host_pane_disappears() {
    let (home, mut s) = active();
    fs::create_dir_all(home.path().join("agents/native")).unwrap();
    let launch = crate::session::Launch {
        program: "/usr/bin/python3".into(),
        args: vec!["-c".into(), "import pathlib, signal, sys, time\np=pathlib.Path(sys.argv[1])\ndef stop(*args):\n time.sleep(0.3)\n (p/'finished').touch()\n sys.exit(0)\nsignal.signal(signal.SIGHUP, stop)\nsignal.signal(signal.SIGTERM, stop)\nprint('READY: delayed-exit agent', flush=True)\n(p/'ready').touch()\ntime.sleep(15)".into(), home.root.path().display().to_string()],
        env: std::collections::BTreeMap::from([("KITCHEN_EXECUTION".into(), "native".into()), ("KITCHEN_INSTANCE".into(), home.path().display().to_string())]),
        unset: Vec::new(),
        cwd: home.path().into(),
    };
    let handle = s.host.start(&launch).unwrap();
    s.state.agents.get_mut("eng").unwrap().handle = Handle::Hosted(handle.clone());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !home.root.path().join("ready").exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    println!("{}", s.host.screen(&handle, false).unwrap());
    let process = s.host.process(&handle).unwrap();
    let response = s.command(&request(json!({"op":"close"}))).unwrap();
    println!(
        "close result: {response}; process alive: {}",
        process.alive()
    );
    assert!(home.root.path().join("finished").exists());
    assert!(!process.alive());
    // Close interrupts the cook's ticket, and its report goes with the deleted kitchen.
    assert_eq!(
        response["warnings"],
        json!(["1 unread report was deleted with the kitchen"])
    );
}
#[test]
fn close_waits_for_agent_exit_and_reports_survivors() {
    for (operation, slow) in [
        ("close", false),
        ("close", true),
        ("suspend", false),
        ("suspend", true),
    ] {
        let (home, mut s) = active();
        let script = "import pathlib, signal, sys, time\np=pathlib.Path(sys.argv[1])\ndef stop(*args):\n time.sleep(float(sys.argv[2]))\n (p/'finished').touch()\n sys.exit(0)\nsignal.signal(signal.SIGTERM, stop)\n(p/'ready').touch()\ntime.sleep(15)";
        let mut child = std::process::Command::new("python3")
            .args(["-c", script])
            .arg(home.root.path())
            .arg(if slow { "10" } else { "0.3" })
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !home.root.path().join("ready").exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        s.state.agents.get_mut("eng").unwrap().handle =
            Handle::Terminal(platform::Process::capture(child.id()).unwrap());
        let start = std::time::Instant::now();
        let response = s.command(&request(json!({"op":operation}))).unwrap();
        let finished = home.root.path().join("finished").exists();
        let exited = child.try_wait().unwrap().is_some();
        let _ = child.kill();
        child.wait().unwrap();
        if operation == "close" {
            assert_eq!(response["stopped"], !slow);
        }
        if slow {
            assert!(start.elapsed() < Duration::from_secs(5));
            assert!(
                response["warnings"].as_array().unwrap().iter().any(|w| w
                    .as_str()
                    .unwrap()
                    .contains("eng")
                    && w.as_str().unwrap().contains("still running"))
            );
        } else {
            assert!(
                finished && exited,
                "close returned while the agent could still write"
            );
            // Close interrupts the cook's ticket, and its report goes with the deleted kitchen.
            let unread = ["1 unread report was deleted with the kitchen"];
            let expected = if operation == "close" {
                &unread[..]
            } else {
                &[]
            };
            assert_eq!(response["warnings"], json!(expected));
        }
    }
}
#[test]
fn close_drains_completion_written_during_stop() {
    struct CompletingHost(PathBuf);
    impl Host for CompletingHost {
        fn start(&mut self, _: &crate::session::Launch) -> Result<String> {
            unreachable!()
        }
        fn alive(&mut self, _: &str) -> bool {
            true
        }
        fn view(&self, _: &str) -> String {
            String::new()
        }
        fn close(&mut self) -> Result<()> {
            Ok(())
        }
        fn stop(&mut self, _: &str) -> Result<()> {
            fs::write(
                self.0.join("events/stop.json"),
                serde_json::to_vec(
                    &json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p1","last_assistant_message":"completed during stop"}}),
                )?,
            )?;
            Ok(())
        }
    }
    let (home, mut s) = active();
    s.host = Box::new(CompletingHost(home.path().into()));
    s.state.agents.get_mut("eng").unwrap().handle = Handle::Hosted("eng".into());
    s.command(&request(json!({"op":"close"}))).unwrap();
    assert_eq!(s.state.reports.len(), 1);
    assert_eq!(s.state.reports[0].outcome, "completed");
    assert_eq!(s.state.reports[0].text, "completed during stop");
    assert!(!home.path().join("events/stop.json").exists());
}
#[test]
fn spooled_completion_survives_retirement_and_replacement() {
    for operation in ["clock-out", "close", "hire"] {
        let (home, mut s) = active();
        s.state.agents.get_mut("eng").unwrap().handle = Handle::Hosted("missing".into());
        fs::write(home.path().join("events/stop.json"), serde_json::to_vec(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p1","last_assistant_message":"completed before retirement"}})).unwrap()).unwrap();
        if operation == "hire" {
            let _ = s.add(
                "eng",
                "eng",
                home.path().join("missing-directory"),
                None,
                Profile {
                    backend: Backend::Claude,
                    model: None,
                    effort: None,
                    provider: None,
                    permissions: Permissions::Auto,
                    account: None,
                    record_lifecycle: true,
                },
            );
        } else {
            s.command(&request(json!({"op":operation,"name":"eng"})))
                .unwrap();
        }
        assert_eq!(s.state.reports.len(), 1, "{operation}");
        assert_eq!(s.state.reports[0].outcome, "completed", "{operation}");
        assert_eq!(s.state.reports[0].text, "completed before retirement");
        assert!(!home.path().join("events/stop.json").exists());
    }
}
#[test]
fn report_prefixes_are_unambiguous_and_ids_remain_full() {
    let (_home, mut s) = active();
    s.state.report("t1", "first".into(), "completed");
    assert_eq!(s.state.reports[0].id.len(), 32);
    s.state.reports[0].id = "12345678a00000000000000000000000".into();
    let mut second = s.state.reports[0].clone();
    second.id = "12345678b00000000000000000000000".into();
    s.state.reports.push(second);
    assert_eq!(crate::state::shown_ids(&s.state.reports)[0], "12345678a");
    assert!(
        s.command(&request(json!({"op":"reports","ack":"12345678"})))
            .is_err()
    );
    s.command(&request(json!({"op":"reports","ack":"12345678b000"})))
        .unwrap();
    assert!(!s.state.reports[0].acknowledged);
    assert!(s.state.reports[1].acknowledged);
}
struct CountingHost(std::rc::Rc<std::cell::Cell<usize>>, bool);
impl Host for CountingHost {
    fn start(&mut self, _: &crate::session::Launch) -> Result<String> {
        unreachable!()
    }
    fn alive(&mut self, _: &str) -> bool {
        self.0.set(self.0.get() + 1);
        self.1
    }
    fn stop(&mut self, _: &str) -> Result<()> {
        Ok(())
    }
    fn view(&self, _: &str) -> String {
        String::new()
    }
    fn close(&mut self) -> Result<()> {
        Ok(())
    }
}

fn idle_cook() -> (TestHome, Supervisor) {
    let (home, mut s) = active();
    s.host = Box::new(CountingHost(Default::default(), true));
    let a = s.state.agents.get_mut("eng").unwrap();
    a.handle = Handle::Hosted("fake-eng".into());
    (a.busy, a.active, a.prompt, a.ticket_prompt) = (false, None, None, None);
    s.state.tickets.clear();
    (home, s)
}

#[test]
fn idle_only_clock_out_preserves_work_queued_after_selection() {
    let (_home, mut s) = idle_cook();
    let selected = s.command(&request(json!({"op":"status"}))).unwrap();
    assert_eq!(selected["agents"][0]["state"], "idle");
    assert_eq!(selected["agents"][0]["queued"], 0);
    let queued = s
        .command(&request(
            json!({"op":"ticket","name":"eng","text":"New review"}),
        ))
        .unwrap();
    assert_eq!(queued["status"], "queued");

    let refused = s
        .command(&request(json!({"op":"clock-out-idle","name":"eng"})))
        .unwrap_err();
    assert!(refused.to_string().starts_with("not_idle:"));
    assert_eq!(s.state.agents["eng"].execution, "main-session");
    assert_eq!(s.state.tickets[0].id, queued["ticket"].as_str().unwrap());
    assert_eq!(s.state.tickets[0].status, "queued");
    assert!(s.state.reports.is_empty());
}

#[test]
fn idle_only_clock_out_waits_for_a_released_turn_that_still_runs() {
    let (_home, mut s) = idle_cook();
    s.state.agents.get_mut("eng").unwrap().released = Some("p1".into());
    let retire = request(json!({"op":"clock-out-idle","name":"eng"}));
    let refused = s.command(&retire).unwrap_err();
    assert!(refused.to_string().starts_with("not_idle:"));
    assert!(s.state.agents.contains_key("eng"));
}

#[test]
fn idle_only_clock_out_checks_the_prompt_reported_by_a_buffered_event() {
    let (home, mut s) = idle_cook();
    let event = home.path().join("events/prompt.json");
    fs::write(&event, json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"UserPromptSubmit","prompt_id":"manual","prompt":"Manual work"}}).to_string()).unwrap();

    let retire = request(json!({"op":"clock-out-idle","name":"eng"}));
    assert!(
        s.command(&retire)
            .unwrap_err()
            .to_string()
            .starts_with("not_idle:")
    );
    assert!(!event.exists(), "clock-out checked the drained event");
    assert_eq!(s.state.agents["eng"].prompt.as_deref(), Some("manual"));

    fs::write(home.path().join("events/stop.json"), json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"manual","last_assistant_message":"done"}}).to_string()).unwrap();
    assert_eq!(s.command(&retire).unwrap()["clocked_out"], "eng");
    assert!(!s.state.agents.contains_key("eng"));
}

#[test]
fn liveness_checks_run_on_slow_beat() {
    let (_home, mut s) = active();
    let calls = std::rc::Rc::new(std::cell::Cell::new(0));
    s.host = Box::new(CountingHost(calls.clone(), true));
    s.state.agents.get_mut("eng").unwrap().handle = Handle::Hosted("live".into());
    for _ in 0..20 {
        s.tick().unwrap();
    }
    assert_eq!(calls.get(), 1);
    s.last_liveness = Some(std::time::Instant::now() - Duration::from_secs(4));
    s.tick().unwrap();
    assert_eq!(calls.get(), 2);
}
#[test]
fn manual_turn_reports_without_discarding_ticket() {
    let (_home, mut s) = active();
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"UserPromptSubmit","prompt_id":"manual","prompt":"head chef request"}}), "test-event");
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"manual","last_assistant_message":"manual answer"}}), "test-event");
    assert_eq!(s.state.agents["eng"].active.as_deref(), Some("t1"));
    assert_eq!(s.state.reports[0].text, "manual answer");
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p1","last_assistant_message":"ticket answer"}}), "test-event");
    assert_eq!(s.state.reports.len(), 2);
    assert_eq!(s.state.reports[1].text, "ticket answer");
}
#[test]
fn session_switch_preserves_queued_work() {
    let (home, mut s) = active();
    fs::create_dir_all(home.path().join("agents/main-session/mailbox")).unwrap();
    fs::write(home.path().join("agents/main-session/mailbox/ready"), "").unwrap();
    s.state.agents.get_mut("eng").unwrap().active = None;
    s.state.tickets[0].status = "queued".into();
    s.state.block(
        "eng",
        BlockKind::Approval,
        "permission".into(),
        "waiting for approval".into(),
    );
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"SessionStart"}}), "same-session");
    assert!(s.state.agents["eng"].blocked.is_some());
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"SessionEnd","reason":"clear"}}), "test-event");
    s.hook(&json!({"execution":"main-session","owned":true,"payload":{"session_id":"new-session","hook_event_name":"SessionStart"}}), "test-event");
    assert!(s.state.agents["eng"].ready);
    assert!(s.state.agents["eng"].prompt.is_none());
    assert!(s.state.agents["eng"].blocked.is_none());
    assert_eq!(s.state.tickets[0].status, "queued");
}
#[test]
fn failed_send_frees_cook_for_later_work() {
    let (_home, mut s) = active();
    let calls = std::rc::Rc::new(std::cell::Cell::new(0));
    s.host = Box::new(CountingHost(calls, true));
    let a = s.state.agents.get_mut("eng").unwrap();
    a.handle = Handle::Hosted("live".into());
    a.busy = false;
    a.active = None;
    s.state.tickets[0].status = "queued".into();
    // A folder in the delivery's place makes posting it fail.
    fs::create_dir(s.home.join("agents/main-session/mailbox/t1.json")).unwrap();
    s.tick().unwrap();
    assert!(!s.state.agents["eng"].busy);
    assert_eq!(s.state.reports[0].outcome, "interrupted");
}
#[test]
fn failure_retires_ticket_after_an_unrelated_prompt() {
    let (_home, mut s) = active();
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"UserPromptSubmit","prompt_id":"manual","prompt":"unrelated"}}), "test-event");
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"StopFailure","prompt_id":"p1","error":"failed"}}), "test-event");
    assert_eq!(s.state.tickets[0].status, "paused");
    assert!(s.state.agents["eng"].active.is_none());
    assert_eq!(s.state.agents["eng"].prompt.as_deref(), Some("manual"));
}
#[test]
fn context_backfill_requires_the_reports_originating_execution() {
    for mode in ["replacement", "matching", "legacy"] {
        let (_home, mut s) = active();
        s.state.report("t1", "tracked".into(), "completed");
        s.state
            .untracked("eng", "manual".into(), "untracked".into(), "completed");
        s.save().unwrap();
        let mut saved: Value =
            serde_json::from_slice(&fs::read(s.home.join("state.json")).unwrap()).unwrap();
        if mode == "legacy" {
            for report in saved["reports"].as_array_mut().unwrap() {
                report.as_object_mut().unwrap().remove("execution");
            }
        }
        s.state = serde_json::from_value(saved).unwrap();
        if mode == "replacement" {
            s.state.agents.get_mut("eng").unwrap().execution = "replacement".into();
        }
        let directory = s.home.join("agents").join(&s.state.agents["eng"].execution);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("context.json"), br#"{"percent":42.5}"#).unwrap();
        s.drain_events().unwrap();
        for report in &s.state.reports {
            assert_eq!(
                report.context.as_ref().and_then(|c| c.percent),
                (mode == "matching").then_some(42.5),
                "{mode}"
            );
            let saved = serde_json::to_value(report).unwrap();
            assert_eq!(
                saved["execution"],
                if mode == "legacy" {
                    Value::Null
                } else {
                    json!("main-session")
                }
            );
        }
    }
}
#[test]
fn notification_uses_current_context_without_rewriting_snapshot() {
    let (home, mut s) = active();
    s.state.agents.get_mut("eng").unwrap().context =
        Some(serde_json::from_value(json!({"percent":10.0})).unwrap());
    s.state.report("t1", "first report".into(), "completed");
    s.state.agents.get_mut("eng").unwrap().context =
        Some(serde_json::from_value(json!({"percent":77.0})).unwrap());
    let mailbox = home.path().join("agents/sous-session/mailbox");
    fs::create_dir_all(&mailbox).unwrap();
    let mut sous = s.state.agents["eng"].clone();
    sous.name = "sous".into();
    sous.execution = "sous-session".into();
    sous.session = Some("sous-session".into());
    s.state.agents.insert("sous".into(), sous);
    s.tick().unwrap();
    let file = mailbox.join(format!(
        "report-{}-sous-session.json",
        s.state.reports[0].id
    ));
    let notification: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    let text = notification["text"].as_str().unwrap();
    assert!(text.starts_with("From: kitchen-supervisor\n") && text.contains("ctx=77%"));
    assert_eq!(
        s.state.reports[0].context.as_ref().unwrap().percent,
        Some(10.0)
    );
}
#[test]
fn stopped_agent_message_offers_hiring_only_for_cooks() {
    for (name, expected) in [
        (
            "eng",
            "Cook eng isn't running. Hire it again with kitchen hire eng.",
        ),
        (
            "sous",
            "The sous isn't running. Start it in the background with kitchen --kitchen-id test open --resume --detach.",
        ),
    ] {
        let (_home, mut s) = active();
        fs::write(
            s.home.join("project.json"),
            json!({"name":"demo app","cwd":"/tmp"}).to_string(),
        )
        .unwrap();
        let mut agent = s.state.agents.remove("eng").unwrap();
        agent.name = name.into();
        agent.handle = Handle::Hosted("missing".into());
        s.state.agents.insert(name.into(), agent);
        let error = s
            .command(&request(
                json!({"op":"ticket","name":name,"text":"request"}),
            ))
            .unwrap_err();
        assert_eq!(error.to_string(), expected);
    }
}
#[test]
fn promptless_failures_use_spool_identity_across_replay() {
    for tracked in [false, true] {
        let (home, mut s) = active();
        if !tracked {
            let a = s.state.agents.get_mut("eng").unwrap();
            a.active = None;
            a.ticket_prompt = None;
            a.prompt = None;
        }
        let event = json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"StopFailure","error":"failed"}});
        let path = home.path().join("events/failure-one.json");
        fs::write(&path, serde_json::to_vec(&event).unwrap()).unwrap();
        s.drain_events().unwrap();
        assert_eq!(s.state.reports.len(), 1, "tracked={tracked}");
        assert_eq!(
            s.state.reports[0].prompt.as_deref(),
            Some("failure-one.json")
        );
        s.state =
            serde_json::from_slice(&fs::read(home.path().join("state.json")).unwrap()).unwrap();
        fs::write(&path, serde_json::to_vec(&event).unwrap()).unwrap();
        s.drain_events().unwrap();
        assert_eq!(s.state.reports.len(), 1, "saved event replayed");
        fs::write(
            home.path().join("events/failure-two.json"),
            serde_json::to_vec(&event).unwrap(),
        )
        .unwrap();
        s.drain_events().unwrap();
        assert_eq!(s.state.reports.len(), 2, "new promptless failure lost");
    }
}
#[test]
fn accepted_promptless_failure_clears_the_prompt_and_block() {
    let (_home, mut s) = active();
    s.state.block(
        "eng",
        BlockKind::Approval,
        "permission".into(),
        "waiting for approval".into(),
    );
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"StopFailure","prompt_id":"stale","error":"failed"}}), "stale-failure");
    assert!(s.state.agents["eng"].blocked.is_some());
    let failure = json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"StopFailure","error":"failed"}});
    s.hook(&failure, "promptless-failure");
    assert!(s.state.agents["eng"].prompt.is_none());
    assert!(s.state.agents["eng"].blocked.is_none());
    assert!(s.state.agents["eng"].paused.is_some());
    assert_eq!(s.state.reports.last().unwrap().outcome, "paused");
    s.state.block(
        "eng",
        BlockKind::Approval,
        "new-permission".into(),
        "another approval".into(),
    );
    s.hook(&failure, "promptless-failure");
    assert!(s.state.agents["eng"].blocked.is_some());
}
#[test]
fn failure_pauses_queue_and_preserves_reset_message() {
    let (_home, mut s) = active();
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"StopFailure","prompt_id":"p1","error":"rate_limit","error_details":"Limit reached; resets at 17:00 UTC"}}), "test-event");
    assert_eq!(s.state.reports.len(), 1);
    assert!(s.state.reports[0].text.contains("resets at 17:00 UTC"));
    assert!(serde_json::to_value(&s.state.agents["eng"]).unwrap()["paused"].is_string());
}
#[test]
fn background_work_does_not_hold_the_queue() {
    let (_home, mut s) = active();
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p1","background_tasks":[{"id":"bg","type":"shell","status":"running"}],"last_assistant_message":"server started"}}), "test-event");
    assert_eq!(s.state.reports.len(), 1);
    assert!(s.state.reports[0].text.contains("server started"));
    assert!(s.state.reports[0].text.contains("Background work"));
    assert!(!s.state.agents["eng"].busy);
    assert!(s.state.agents["eng"].active.is_none());
}
#[test]
fn a_report_names_background_work_without_its_commands() {
    let (_home, mut s) = active();
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p1","background_tasks":[{"id":"bg","type":"shell","status":"running","description":"Run the tests","command":"bash long-script.sh"}],"last_assistant_message":"tests started"}}), "test-event");
    let text = &s.state.reports[0].text;
    let list = text.split("Background work remains: ").nth(1).unwrap();
    let list = list.split(". The turn has finished").next().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(list).unwrap(),
        json!([{"id":"bg","type":"shell","status":"running","description":"Run the tests"}])
    );
}
#[test]
fn unrelated_prompt_before_ticket_marker_does_not_bind_or_cancel() {
    let (_home, mut s) = active();
    s.state.agents.get_mut("eng").unwrap().prompt = None;
    s.state.agents.get_mut("eng").unwrap().ticket_prompt = None;
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"UserPromptSubmit","prompt_id":"other","prompt":"unrelated"}}), "test-event");
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"other","last_assistant_message":"not the ticket"}}), "test-event");
    assert_eq!(s.state.reports.len(), 1);
    assert!(s.state.reports[0].ticket.is_none());
    assert_eq!(s.state.agents["eng"].active.as_deref(), Some("t1"));
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"UserPromptSubmit","prompt_id":"ticket","prompt":"Kitchen ticket t1\nwork"}}), "test-event");
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"ticket","last_assistant_message":"real report"}}), "test-event");
    assert_eq!(s.state.reports[1].text, "real report");
}
#[test]
fn nested_and_replaced_sessions_cannot_complete_ticket() {
    let (_home, mut s) = active();
    for (execution, session) in [("main-session", "nested"), ("old-session", "old-session")] {
        s.hook(&json!({"execution":execution,"payload":{"session_id":session,"hook_event_name":"Stop","prompt_id":"p1","last_assistant_message":"wrong"}}), "test-event");
    }
    assert!(s.state.reports.is_empty());
    assert_eq!(s.state.agents["eng"].active.as_deref(), Some("t1"));
}
struct ScreenHost {
    screen: std::rc::Rc<std::cell::RefCell<String>>,
    reads: std::rc::Rc<std::cell::Cell<usize>>,
    presses: std::rc::Rc<std::cell::Cell<usize>>,
}
impl Host for ScreenHost {
    fn start(&mut self, _: &crate::session::Launch) -> Result<String> {
        unreachable!()
    }
    fn alive(&mut self, _: &str) -> bool {
        true
    }
    fn stop(&mut self, _: &str) -> Result<()> {
        Ok(())
    }
    fn view(&self, _: &str) -> String {
        "test screen".into()
    }
    fn screen(&self, _: &str, _: bool) -> Result<String> {
        self.reads.set(self.reads.get() + 1);
        Ok(self.screen.borrow().clone())
    }
    fn press(&self, _: &str, _: &str) -> Result<()> {
        self.presses.set(self.presses.get() + 1);
        Ok(())
    }
    fn type_text(&self, _: &str, _: &str) -> Result<()> {
        self.presses.set(self.presses.get() + 1);
        Ok(())
    }
    fn close(&mut self) -> Result<()> {
        Ok(())
    }
}
#[test]
fn startup_attention_reports_once_without_reading_the_screen_and_stale_press_never_sends_a_key() {
    let (_home, mut s) = active();
    let screen = std::rc::Rc::new(std::cell::RefCell::new("Trust this folder?".into()));
    let reads = std::rc::Rc::new(std::cell::Cell::new(0));
    let presses = std::rc::Rc::new(std::cell::Cell::new(0));
    s.host = Box::new(ScreenHost {
        screen: screen.clone(),
        reads: reads.clone(),
        presses: presses.clone(),
    });
    fs::remove_file(s.home.join("agents/main-session/mailbox/ready")).unwrap();
    let a = s.state.agents.get_mut("eng").unwrap();
    a.ready = false;
    a.handle = Handle::Hosted("popup".into());
    a.startup_deadline = Some(crate::pause::now() - 31);
    s.tick().unwrap();
    s.tick().unwrap();
    assert_eq!(s.state.reports.len(), 1);
    assert_eq!(s.state.reports[0].outcome, "blocked");
    assert!(
        s.state.reports[0].text.contains("kitchen peek eng"),
        "{}",
        s.state.reports[0].text
    );
    assert_eq!(reads.get(), 0);
    assert!(s.state.agents["eng"].busy);
    assert!(s.state.agents["eng"].active.is_some());
    s.command(&request(
        json!({"op":"press","name":"eng","key":"Enter","expect":"Trust this folder?"}),
    ))
    .unwrap();
    *screen.borrow_mut() = "Ready".into();
    let error = s
        .command(&request(
            json!({"op":"press","name":"eng","key":"Enter","expect":"Trust this folder?"}),
        ))
        .unwrap_err();
    assert!(error.to_string().contains("STALE_SCREEN"));
    assert_eq!(presses.get(), 1);
    let typing = |expect| json!({"op":"type","name":"eng","text":"s3cret","expect":expect});
    let error = s
        .command(&request(typing("Trust this folder?")))
        .unwrap_err();
    assert!(error.to_string().contains("STALE_SCREEN"));
    let typed = s.command(&request(typing("Ready"))).unwrap();
    assert!(!typed.to_string().contains("s3cret"), "{typed}");
    assert_eq!(presses.get(), 2);
    for text in ["code\n", "a\rb"] {
        let lines = json!({"op":"type","name":"eng","text":text,"expect":"Ready"});
        let error = s.command(&request(lines)).unwrap_err().to_string();
        assert!(
            error.contains("one line") && error.contains("press"),
            "{error}"
        );
    }
    assert_eq!(presses.get(), 2);
    fs::create_dir_all(s.home.join("agents/main-session/mailbox")).unwrap();
    fs::write(s.home.join("agents/main-session/mailbox/ready"), "").unwrap();
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"SessionStart"}}), "test-event");
    assert!(s.state.agents["eng"].ready);
    assert!(s.state.agents["eng"].blocked.is_none());
    assert!(s.state.agents["eng"].startup_deadline.is_none());
}
#[test]
fn a_key_for_one_session_and_its_dialog_goes_to_no_other() {
    let (_home, mut s) = active();
    let presses = std::rc::Rc::new(std::cell::Cell::new(0));
    // The same dialog is on every session's screen.
    s.host = Box::new(ScreenHost {
        screen: std::rc::Rc::new(std::cell::RefCell::new("Which account?".into())),
        reads: std::rc::Rc::new(std::cell::Cell::new(0)),
        presses: presses.clone(),
    });
    s.state.agents.get_mut("eng").unwrap().handle = Handle::Hosted("popup".into());
    let dialog = s.home.join("agents/main-session/mailbox/dialog");
    let press = |execution: &str, dialog: Option<&str>| {
        request(
            json!({"op":"press-in","name":"eng","key":"3","expect":"Which account?","execution":execution,"dialog":dialog}),
        )
    };
    let refused = |s: &mut Supervisor, asked: &Request, code: &str| {
        let before = presses.get();
        let error = s.command(asked).unwrap_err().to_string();
        assert!(
            error.starts_with(code) && error.contains("nothing was pressed"),
            "{error}"
        );
        assert_eq!(presses.get(), before, "{error}");
    };
    // The current session, with and without a dialog named.
    s.command(&press("main-session", None)).unwrap();
    refused(&mut s, &press("main-session", Some("1000")), "STALE_DIALOG");
    fs::write(&dialog, "1000").unwrap();
    s.command(&press("main-session", Some("1000"))).unwrap();
    assert_eq!(presses.get(), 2);
    // Another dialog since.
    fs::write(&dialog, "2000").unwrap();
    refused(&mut s, &press("main-session", Some("1000")), "STALE_DIALOG");
    // Another session since, held by a dialog with the same mark.
    s.state.agents.get_mut("eng").unwrap().execution = "replacement".into();
    let mailbox = s.home.join("agents/replacement/mailbox");
    fs::create_dir_all(&mailbox).unwrap();
    fs::write(mailbox.join("dialog"), "1000").unwrap();
    for dialog in [None, Some("1000")] {
        refused(&mut s, &press("main-session", dialog), "STALE_SESSION");
    }
    s.command(&press("replacement", Some("1000"))).unwrap();
    assert_eq!(presses.get(), 3);
}
#[test]
fn peek_and_status_agree_that_a_paused_cook_is_paused() {
    let (home, mut s) = active();
    fs::write(
        s.home.join("project.json"),
        serde_json::to_vec(&json!({"name":"test","cwd":home.path()})).unwrap(),
    )
    .unwrap();
    s.host = Box::new(ScreenHost {
        screen: std::rc::Rc::new(std::cell::RefCell::new("Rate limited".into())),
        reads: std::rc::Rc::new(std::cell::Cell::new(0)),
        presses: std::rc::Rc::new(std::cell::Cell::new(0)),
    });
    let a = s.state.agents.get_mut("eng").unwrap();
    a.handle = Handle::Hosted("popup".into());
    a.paused = Some("rate limited".into());
    let status = s.command(&request(json!({"op":"status"}))).unwrap();
    let peek = s
        .command(&request(json!({"op":"peek","name":"eng"})))
        .unwrap();
    assert_eq!(status["agents"][0]["state"], "paused", "{status}");
    assert_eq!(peek["state"], "paused", "{peek}");
}
#[test]
fn peek_reports_an_exited_hosted_cook_without_reading_its_screen() {
    struct DeadHost;
    impl Host for DeadHost {
        fn start(&mut self, _: &crate::session::Launch) -> Result<String> {
            unreachable!()
        }
        fn alive(&mut self, _: &str) -> bool {
            false
        }
        fn stop(&mut self, _: &str) -> Result<()> {
            Ok(())
        }
        fn view(&self, _: &str) -> String {
            String::new()
        }
        fn screen(&self, _: &str, _: bool) -> Result<String> {
            bail!("can't find pane")
        }
        fn close(&mut self) -> Result<()> {
            Ok(())
        }
    }
    let (_home, mut s) = active();
    s.host = Box::new(DeadHost);
    s.state.agents.get_mut("eng").unwrap().handle = Handle::Hosted("gone".into());
    let peek = s
        .command(&request(json!({"op":"peek","name":"eng"})))
        .unwrap();
    assert_eq!(peek["state"], "exited", "{peek}");
    assert_eq!(peek["lines"], json!([]), "{peek}");
}
#[test]
fn sous_never_gets_self_directed_blocked_reports() {
    for startup in [false, true] {
        let (_home, mut s) = active();
        let mut sous = s.state.agents.remove("eng").unwrap();
        sous.name = "sous".into();
        sous.active = None;
        sous.ticket_prompt = None;
        sous.ready = !startup;
        sous.startup_deadline = startup.then(|| crate::pause::now() - 31);
        s.state.agents.insert("sous".into(), sous);
        s.state.tickets.clear();
        if !startup {
            s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"PermissionRequest","prompt_id":"p1"}}), "test-event");
        }
        s.tick().unwrap();
        assert!(
            s.state.reports.is_empty(),
            "startup={startup}: {:?}",
            s.state.reports
        );
        assert!(s.state.agents["sous"].blocked.is_none());
    }
}
#[test]
fn permission_hooks_match_the_current_turn_and_idle_is_not_blocked() {
    let (_home, mut s) = active();
    for (event, prompt, kind) in [
        ("Notification", "p1", "idle_prompt"),
        ("Notification", "old", "permission_prompt"),
    ] {
        s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":event,"prompt_id":prompt,"notification_type":kind}}), "test-event");
    }
    assert!(s.state.reports.is_empty());
    for event in ["PermissionRequest", "Notification"] {
        s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":event,"prompt_id":"p1","notification_type":"permission_prompt"}}), "test-event");
    }
    assert_eq!(s.state.reports.len(), 1);
    assert_eq!(s.state.reports[0].outcome, "blocked");
    assert!(s.state.reports[0].text.contains("kitchen peek eng"));
    assert_eq!(s.state.agents["eng"].active.as_deref(), Some("t1"));
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p1","last_assistant_message":"finished"}}), "test-event");
    assert!(s.state.agents["eng"].blocked.is_none());
    assert_eq!(s.state.reports.len(), 2);
    assert_eq!(s.state.reports[1].ticket.as_deref(), Some("t1"));
}
#[test]
fn a_block_stays_through_tool_and_idle_hooks_until_the_turn_ends() {
    let (_home, mut s) = active();
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"PermissionRequest","prompt_id":"p1"}}), "test-event");
    for (event, kind) in [("PostToolUse", ""), ("Notification", "idle_prompt")] {
        s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":event,"prompt_id":"p1","notification_type":kind}}), "test-event");
        assert!(s.state.agents["eng"].blocked.is_some(), "{event}");
    }
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"PermissionRequest","prompt_id":"p1"}}), "test-event");
    s.tick().unwrap();
    assert_eq!(s.state.reports.len(), 2, "each prompt is reported");
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p1","last_assistant_message":"finished"}}), "test-event");
    assert!(s.state.agents["eng"].blocked.is_none());
}
#[test]
fn each_codex_approval_in_a_turn_is_reported_once() {
    let (_home, mut s) = active();
    s.state.agents.get_mut("eng").unwrap().backend = Backend::Codex;
    // The first is sent again, as after kitchen reconnects.
    for id in ["0", "1", "0"] {
        s.event(
            "eng",
            Lifecycle::Approval {
                id: id.into(),
                text: "Codex blocked, needs approval".into(),
            },
        );
    }
    assert_eq!(s.state.reports.len(), 2);
    let shown = s.state.agents["eng"].blocked.as_ref().unwrap();
    assert_eq!(shown.id, "1", "the newest still shows");
    assert!(s.state.reports.iter().all(|r| r.outcome == "blocked"));
    let turn = json!({"id":"p1","status":"completed","items":[{"type":"agentMessage","phase":"final_answer","text":"done"}]});
    s.event("eng", codex::finished(&turn).unwrap());
    assert!(s.state.agents["eng"].blocked.is_none());
}
#[test]
fn silent_turn_only_acknowledges_successful_completion() {
    for status in ["failed", "interrupted", "completed"] {
        for error in [json!({"message":"turn failed"}), Value::Null] {
            let (_home, mut s) = active();
            let a = s.state.agents.get_mut("eng").unwrap();
            a.backend = Backend::Codex;
            a.handle = Handle::Hosted("unused".into());
            let turn = json!({"id":"p1","status":status,"error":error,"items":[{"type":"agentMessage","phase":"final_answer","text":"SILENT"}]});
            s.event("eng", codex::finished(&turn).unwrap());
            assert_eq!(s.state.reports.len(), 1);
            let report = &s.state.reports[0];
            assert_eq!(report.outcome, status);
            assert_eq!(
                report.acknowledged,
                status == "completed" && error.is_null(),
                "status={status}, error={error}"
            );
            if !error.is_null() {
                assert!(report.text.contains("Codex error:"));
                assert!(report.text.contains("turn failed"));
            }
        }
    }
}
#[test]
fn exact_silent_is_saved_as_read_without_notifying_the_sous() {
    for text in ["SILENT", " SILENT", "SILENT\nSTATUS: DONE"] {
        let (_, silent) = codex::report(
            &json!({"items":[{"type":"agentMessage","phase":"final_answer","text":text}]}),
        );
        assert_eq!(silent, text == "SILENT");
        let (home, mut s) = active();
        let mailbox = home.path().join("agents/sous-execution/mailbox");
        fs::create_dir_all(&mailbox).unwrap();
        let mut sous = s.state.agents["eng"].clone();
        sous.name = "sous".into();
        sous.execution = "sous-execution".into();
        sous.active = None;
        sous.prompt = None;
        sous.ticket_prompt = None;
        s.state.agents.insert("sous".into(), sous);
        s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p1","last_assistant_message":text,"background_tasks":[{"id":"still-running"}]}}), "test-event");
        s.save().unwrap();
        s.tick().unwrap();
        let reports = s.command(&request(json!({"op":"reports"}))).unwrap();
        assert_eq!(
            reports["reports"].as_array().unwrap().len(),
            usize::from(text != "SILENT")
        );
        assert_eq!(s.state.tickets[0].status, "completed");
        assert_eq!(s.state.reports[0].acknowledged, text == "SILENT");
        let id = &s.state.reports[0].id;
        let posted = mailbox.join(format!("report-{id}-sous-execution.json"));
        assert_eq!(posted.exists(), text != "SILENT");
        let saved: State =
            serde_json::from_slice(&fs::read(home.path().join("state.json")).unwrap()).unwrap();
        assert_eq!(saved.reports.len(), 1);
        assert_eq!(saved.reports[0].acknowledged, text == "SILENT");
        assert!(saved.reports[0].text.contains("Background work remains"));
    }
}
#[test]
fn release_frees_the_cook_and_keeps_its_late_reply() {
    let (_home, mut s) = active();
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"PermissionRequest","prompt_id":"p1"}}), "test-event");
    s.state.agents.get_mut("eng").unwrap().paused = Some("rate limited".into());
    s.state.tickets.push(Ticket {
        status: "queued".into(),
        id: "t2".into(),
        ..s.state.tickets[0].clone()
    });
    s.command(&request(json!({"op":"release","name":"eng"})))
        .unwrap();
    let a = &s.state.agents["eng"];
    assert!(a.paused.is_none() && a.blocked.is_none() && a.active.is_none() && !a.busy);
    assert_eq!(s.state.tickets[0].status, "interrupted");
    assert_eq!(s.state.tickets[1].status, "queued");
    // The queue moves on before the released turn's reply arrives, as a Codex delivery records it.
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.active, a.prompt, a.ticket_prompt) =
        (Some("t2".into()), Some("p2".into()), Some("p2".into()));
    a.busy = true;
    s.state.tickets[1].status = "delivered".into();
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p1","last_assistant_message":"late reply"}}), "late");
    let late = s.state.reports.last().unwrap();
    assert_eq!(
        (late.ticket.as_deref(), late.text.as_str()),
        (None, "late reply")
    );
    let a = &s.state.agents["eng"];
    assert_eq!(
        (a.active.as_deref(), a.prompt.as_deref()),
        (Some("t2"), Some("p2"))
    );
    assert!(a.busy);
}
#[test]
fn reconnect_facts_never_reach_a_replacement_cook() {
    let (home, mut s) = active();
    let path = home.path().join("codex.sock");
    let mock = codex_mock::Server::start(&path);
    fs::write(
        s.home.join("project.json"),
        serde_json::to_vec(&json!({"name":"test","cwd":home.path()})).unwrap(),
    )
    .unwrap();
    s.codex = codex::Runtime::for_test(&path);
    let old = s.state.agents.get_mut("eng").unwrap();
    old.backend = Backend::Codex;
    old.session = Some("old-thread".into());
    // Hiring over a stopped cook reconnects while the old conversation is still saved.
    mock.reject(&["thread/resume"]);
    s.codex
        .reconnect_for_test(&path, home.path(), &s.state)
        .unwrap();
    let new = s.state.agents.get_mut("eng").unwrap();
    new.execution = "replacement".into();
    new.handle = Handle::Starting;
    new.session = Some("new-thread".into());
    new.prompt = Some("bootstrap".into());
    new.active = None;
    new.ticket_prompt = None;
    new.busy = true;
    s.drain_events().unwrap();
    let eng = &s.state.agents["eng"];
    assert_eq!(eng.prompt.as_deref(), Some("bootstrap"));
    assert!(eng.paused.is_none(), "{:?}", eng.paused);
    assert!(
        s.state
            .reports
            .iter()
            .all(|r| r.outcome != "interrupted" && r.outcome != "blocked"),
        "{:?}",
        s.state.reports
    );
}
#[test]
fn a_codex_reconnect_looks_up_a_tier_cooks_model_again() {
    let (home, mut s) = active();
    let path = home.path().join("codex.sock");
    let mock = codex_mock::Server::start(&path);
    s.codex = codex::Runtime::for_test(&path);
    let mut a = s.state.agents["eng"].clone();
    (a.backend, a.prompt, a.active) = (Backend::Codex, None, None);
    a.session = Some(
        s.codex
            .client()
            .unwrap()
            .start_thread(&a, json!({}))
            .unwrap(),
    );
    a.model = Some("sol".into());
    s.state.agents.insert("eng".into(), a.clone());
    for release in ["gpt-6.2-sol", "gpt-6.10-sol"] {
        mock.release(release);
        s.codex
            .reconnect_for_test(&path, home.path(), &s.state)
            .unwrap();
        s.codex.client().unwrap().start_turn(&a, "go", &[]).unwrap();
    }
    let requests = mock.requests();
    let moves = requests
        .iter()
        .filter(|r| r["method"] == "thread/settings/update");
    let models: Vec<_> = moves.map(|r| r["params"]["model"].clone()).collect();
    assert_eq!(models, ["gpt-6.2-sol", "gpt-6.10-sol"]);
}
#[test]
fn a_codex_reconnect_leaves_a_stopped_cook_unready() {
    let (home, mut s) = active();
    let path = home.path().join("codex.sock");
    let _mock = codex_mock::Server::start(&path);
    s.codex = codex::Runtime::for_test(&path);
    let mut a = s.state.agents["eng"].clone();
    (a.backend, a.prompt, a.active, a.ready) = (Backend::Codex, None, None, false);
    let thread = s.codex.client().unwrap().start_thread(&a, json!({}));
    a.session = Some(thread.unwrap());
    // Its window is gone, as after a restore the supervisor refused.
    a.handle = Handle::Hosted("gone".into());
    s.state.agents.insert("eng".into(), a);
    s.codex
        .reconnect_for_test(&path, home.path(), &s.state)
        .unwrap();
    s.drain_events().unwrap();
    assert!(!s.state.agents["eng"].ready);
}
#[test]
fn codex_resume_sends_the_saved_permissions() {
    let (home, mut s) = active();
    let path = home.path().join("codex.sock");
    let mock = codex_mock::Server::start(&path);
    fs::write(
        s.home.join("project.json"),
        serde_json::to_vec(&json!({"name":"test","cwd":home.path()})).unwrap(),
    )
    .unwrap();
    s.codex = codex::Runtime::for_test(&path);
    let mut eng = s.state.agents["eng"].clone();
    eng.permissions = Permissions::Yolo;
    eng.model = Some("gpt-6.2-sol".into());
    let client = s.codex.client().unwrap();
    eng.session = Some(client.start_thread(&eng, json!({})).unwrap());
    client.resume(&eng, &s.home).unwrap();
    let requests = mock.requests();
    let resume = requests
        .iter()
        .find(|r| r["method"] == "thread/resume")
        .unwrap();
    assert_eq!(resume["params"]["approvalPolicy"], "never");
    assert_eq!(resume["params"]["sandbox"], "danger-full-access");
    // A cook hired with a full model ID leaves the thread's model to Codex and the user.
    let start = requests.iter().find(|r| r["method"] == "thread/start");
    assert!(start.unwrap()["params"]["model"].is_null());
    assert!(resume["params"]["model"].is_null());
    assert!(
        requests
            .iter()
            .all(|r| r["method"] != "thread/settings/update")
    );
}
#[test]
fn status_shows_how_long_the_active_ticket_has_been_open() {
    let (_home, mut s) = active();
    s.state.tickets[0].queued_at = Some(crate::pause::now() - 90);
    let v = s.command(&request(json!({"op":"status"}))).unwrap();
    let open = v["agents"][0]["active_seconds"].as_u64().unwrap();
    assert!((90..95).contains(&open), "{open}");
}
#[test]
fn a_released_codex_turn_that_ends_while_disconnected_reports_once() {
    for newer_ticket in [false, true] {
        let (home, mut s) = active();
        let path = home.path().join("codex.sock");
        let _mock = codex_mock::Server::start(&path);
        s.codex = codex::Runtime::for_test(&path);
        let mut a = s.state.agents["eng"].clone();
        a.backend = Backend::Codex;
        let client = s.codex.client().unwrap();
        a.session = Some(client.start_thread(&a, json!({})).unwrap());
        client.start_turn(&a, "role", &[]).unwrap();
        let p1 = client.start_turn(&a, "first", &[]).unwrap();
        (a.prompt, a.ticket_prompt) = (Some(p1.clone()), Some(p1.clone()));
        a.last_observed_turn = Some(p1);
        s.state.agents.insert("eng".into(), a);
        s.command(&request(json!({"op":"release","name":"eng"})))
            .unwrap();
        if newer_ticket {
            s.state.tickets.push(Ticket {
                id: "t2".into(),
                ..s.state.tickets[0].clone()
            });
            let a = s.state.agents.get_mut("eng").unwrap();
            let p2 = s.codex.client().unwrap().start_turn(a, "second", &[]);
            (a.active, a.ticket_prompt) = (Some("t2".into()), Some(p2.unwrap()));
            (a.prompt, a.busy) = (a.ticket_prompt.clone(), true);
        }
        // The turns complete while kitchen is disconnected; only reconciliation can see them.
        std::thread::sleep(Duration::from_millis(300));
        for _ in 0..2 {
            s.codex
                .reconnect_for_test(&path, home.path(), &s.state)
                .unwrap();
            s.drain_events().unwrap();
        }
        let count = |text: &str, ticket: Option<&str>| {
            (s.state.reports.iter())
                .filter(|r| r.text == text && r.ticket.as_deref() == ticket)
                .count()
        };
        assert_eq!(count("DONE: first", None), 1, "{newer_ticket}");
        let newer = usize::from(newer_ticket);
        assert_eq!(count("DONE: second", Some("t2")), newer, "{newer_ticket}");
        let second = s.state.reports.iter().filter(|r| r.text == "DONE: second");
        assert_eq!(second.count(), newer, "{newer_ticket}");
    }
}
#[test]
fn a_release_leaves_a_codex_turn_someone_typed_running_and_says_so() {
    let (home, mut s) = active();
    let path = home.path().join("codex.sock");
    let mock = codex_mock::Server::start(&path);
    s.codex = codex::Runtime::for_test(&path);
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.backend, a.prompt) = (Backend::Codex, Some("typed".into()));
    for _ in 0..2 {
        let released = s.command(&request(json!({"op":"release","name":"eng"})));
        assert_eq!(released.unwrap()["still_running"], true);
    }
    assert!(s.state.reports[0].text.contains("may still be running"));
    // Nothing of the sous's is stopped, not even a turn that a ticket to it started.
    let mut sous = s.state.agents["eng"].clone();
    (sous.name, sous.active, sous.released) = ("sous".into(), None, None);
    s.state.agents.insert("sous".into(), sous);
    let released = s.command(&request(json!({"op":"release","name":"sous"})));
    assert_eq!(released.unwrap()["still_running"], false);
    s.state.agents.get_mut("sous").unwrap().prompt = Some("t1-turn".into());
    s.state.tickets[0].prepare("sous", 1);
    s.state.tickets[0].accepted(Some("t1-turn".into()));
    for _ in 0..2 {
        let released = s.command(&request(json!({"op":"release","name":"sous"})));
        assert_eq!(released.unwrap()["still_running"], true);
    }
    let asked = ["turn/interrupt", "thread/backgroundTerminals/clean"];
    assert!(!(mock.requests().iter()).any(|r| asked.iter().any(|m| r["method"] == *m)));
}
#[test]
fn a_released_turn_reported_with_its_start_leaves_the_cook_idle() {
    let (_home, mut s) = active();
    s.command(&request(json!({"op":"release","name":"eng"})))
        .unwrap();
    // agy reports a turn's start together with its end.
    s.event("eng", Lifecycle::TurnStarted("p1".into()));
    s.event(
        "eng",
        Lifecycle::TurnFinished {
            id: "p1".into(),
            outcome: "completed".into(),
            text: "late reply".into(),
            silent: false,
            ended_by: None,
        },
    );
    let late = s.state.reports.last().unwrap();
    assert_eq!(
        (late.ticket.as_deref(), late.text.as_str()),
        (None, "late reply")
    );
    let a = &s.state.agents["eng"];
    assert!(!a.busy && a.prompt.is_none(), "{:?}", a.prompt);
}

#[test]
fn statusline_answer_stays_small_with_a_long_report_history() {
    let (_home, mut s) = active();
    s.state.agents.insert("sous".into(), serde_json::from_value(json!({"name":"sous","role":"sous","cwd":"/w","execution":"sous-session","handle":{"Terminal":platform::Process::capture(std::process::id()).unwrap()},"socket":null,"ready":true,"busy":false})).unwrap());
    s.state
        .report("t1", "report text ".repeat(100), "completed");
    let report = s.state.reports.pop().unwrap();
    s.state.reports = (0..3000)
        .map(|i| crate::state::Report {
            acknowledged: i >= 4,
            ..report.clone()
        })
        .collect();
    let v = s.command(&request(json!({"op":"statusline"}))).unwrap();
    let size = v.to_string().len();
    assert!(size < 2048, "statusline answer is {size} bytes");
    assert_eq!(
        crate::statusline::segment(&v, "sous").unwrap(),
        "test | cooks 1/1 | unread 4"
    );
    assert_eq!(
        crate::statusline::segment(&v, "eng").unwrap(),
        "test/eng | eng | t1"
    );
}

/// Clears eng's turn and queues its ticket, so the next tick posts it; returns eng's mailbox.
fn idle_with_queued_ticket(s: &mut Supervisor) -> PathBuf {
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.busy, a.active, a.prompt, a.ticket_prompt) = (false, None, None, None);
    s.state.tickets[0].status = "queued".into();
    s.home.join("agents/main-session/mailbox")
}
#[test]
fn a_claude_ticket_returns_to_the_queue_only_while_unclaimed() {
    let (_home, mut s) = active();
    let mailbox = idle_with_queued_ticket(&mut s);
    for claimed in [false, true] {
        fs::create_dir_all(&mailbox).unwrap();
        fs::write(mailbox.join("ready"), "").unwrap();
        let a = s.state.agents.get_mut("eng").unwrap();
        (a.ready, a.handle) = (true, Handle::Hosted("pane".into()));
        s.host = Box::new(CountingHost(Default::default(), true));
        (s.last_liveness, s.state.tickets[0].status) = (None, "queued".into());
        s.tick().unwrap();
        let key = s.state.tickets[0].delivery_key();
        let posted = fs::read_to_string(mailbox.join(format!("{key}.json"))).unwrap();
        assert!(posted.contains(r#""text":"Kitchen ticket t1\nFrom: sous\nwork""#));
        if claimed {
            fs::create_dir(mailbox.join(format!("{key}.claimed"))).unwrap();
        }
        s.host = Box::new(CountingHost(Default::default(), false));
        s.last_liveness = None;
        s.tick().unwrap();
        assert!(!mailbox.exists());
    }
    // Unclaimed, it was queued again and the sous heard once that it waits for a resume.
    assert!(
        s.state.reports[0]
            .text
            .contains("until kitchen open --resume")
    );
    assert!(s.state.reports[1].text.contains("may not have run"));
    assert_eq!(s.state.tickets[0].status, "interrupted");
}
#[test]
fn a_vetoed_ticket_prompt_goes_out_once_more_then_fails_and_only_acceptance_delivers() {
    for name in ["eng", "sous"] {
        let (_home, mut s) = active();
        let mut mailbox = idle_with_queued_ticket(&mut s);
        let mut execution = "main-session";
        if name == "sous" {
            let mut sous = s.state.agents.remove("eng").unwrap();
            (sous.name, sous.execution) = ("sous".into(), "sous-session".into());
            s.state.agents.insert("sous".into(), sous);
            s.state.tickets[0].cook = "sous".into();
            (execution, mailbox) = ("sous-session", s.home.join("agents/sous-session/mailbox"));
        }
        for (outcome, status) in [
            ("not_submitted", "delivering"),
            ("not_submitted", "failed"),
            ("accepted", "delivered"),
        ] {
            s.tick().unwrap();
            // The marker hook runs before a later prompt hook may refuse the prompt.
            s.hook(&json!({"execution":execution,"payload":{"session_id":execution,"hook_event_name":"UserPromptSubmit","prompt_id":"p2","prompt":"Kitchen ticket t1"}}), "test-event");
            assert_eq!(s.state.tickets[0].status, "delivering");
            let key = s.state.tickets[0].delivery_key();
            fs::write(
                mailbox.join(format!("{key}.{outcome}")),
                "a hook dropped it",
            )
            .unwrap();
            s.tick().unwrap();
            s.tick().unwrap();
            let done = if name == "sous" && outcome == "accepted" {
                "completed"
            } else {
                status
            };
            assert_eq!(s.state.tickets[0].status, done);
            if status == "delivering" {
                continue;
            }
            s.state.tickets[0].status = "queued".into();
            let a = s.state.agents.get_mut(name).unwrap();
            assert!(!a.busy && a.active.is_none() || outcome == "accepted");
            (a.busy, a.active) = (false, None);
        }
        assert_eq!(s.state.reports.len(), 1);
        assert_eq!(
            s.state.reports[0].text,
            "Claude refused the ticket twice: a hook dropped it"
        );
    }
}
#[test]
fn a_report_counts_as_sent_only_once_this_conversation_accepts_it() {
    let (home, mut s) = active();
    let mut sous = s.state.agents["eng"].clone();
    (sous.name, sous.execution) = ("sous".into(), "sous-session".into());
    (sous.busy, sous.active, sous.prompt, sous.ticket_prompt) = (false, None, None, None);
    s.state.agents.insert("sous".into(), sous);
    s.state.report("t1", "done".into(), "completed");
    let id = s.state.reports[0].id.clone();
    let file = |session: &str, end: &str| {
        home.path().join(format!(
            "agents/sous-session/mailbox/report-{id}-{session}.{end}"
        ))
    };
    for (session, outcome) in [("c1", "accepted"), ("c2", "refused")] {
        s.state.agents.get_mut("sous").unwrap().session = Some(session.into());
        s.tick().unwrap();
        assert!(file(session, "json").exists());
        assert!(s.state.reports[0].sent_to.as_deref() != Some(session));
        fs::write(file(session, outcome), "dropped").unwrap();
        s.state.agents.get_mut("sous").unwrap().busy = true;
        s.tick().unwrap();
    }
    // After /clear the report went to the new conversation, which refused it.
    assert_eq!(
        s.state.reports[0].sent_to.as_deref(),
        Some("refused by Claude: dropped")
    );
    assert!(!s.state.agents["sous"].busy);
}
#[test]
fn releasing_a_claimed_ticket_says_its_turn_may_still_run() {
    let (_home, mut s) = active();
    let mailbox = idle_with_queued_ticket(&mut s);
    s.tick().unwrap();
    fs::create_dir(mailbox.join("t1.claimed")).unwrap();
    let released = s
        .command(&request(json!({"op":"release","name":"eng"})))
        .unwrap();
    assert_eq!(released["still_running"], true);
    assert!(s.state.reports[0].text.contains("may still run"));
}
#[test]
fn claude_from_before_the_mod_waits_for_its_check_in() {
    let (_home, mut s) = active();
    let mailbox = idle_with_queued_ticket(&mut s);
    fs::remove_dir_all(&mailbox).unwrap();
    s.open_mailboxes().unwrap();
    s.tick().unwrap();
    assert!(mailbox.is_dir() && !mailbox.join("t1.json").exists());
    assert!(!s.state.agents["eng"].ready);
    // Past its startup deadline (say, held on Claude's first-run screens) it is blocked; a late
    // check-in clears that and delivers its queue.
    s.state.agents.get_mut("eng").unwrap().startup_deadline = Some(0);
    s.tick().unwrap();
    let eng = &s.state.agents["eng"];
    assert_eq!(eng.blocked.as_ref().map(|b| b.id.as_str()), Some("startup"));
    assert!(!mailbox.join("t1.json").exists());
    fs::write(mailbox.join("ready"), "").unwrap();
    s.tick().unwrap();
    s.tick().unwrap();
    let eng = &s.state.agents["eng"];
    assert!(eng.ready && eng.blocked.is_none(), "{:?}", eng.blocked);
    assert!(mailbox.join("t1.json").exists());
    // A sous that never checks in says so in its statusline.
    let mut sous = s.state.agents["eng"].clone();
    (sous.name, sous.execution, sous.startup_deadline) = ("sous".into(), "x".into(), Some(0));
    s.state.agents.insert("sous".into(), sous);
    s.tick().unwrap();
    let line = s.command(&request(json!({"op":"statusline"}))).unwrap();
    let segment = crate::statusline::segment(&line, "sous").unwrap();
    assert!(
        segment.ends_with("NOT RECEIVING TICKETS: see kitchen status"),
        "{segment}"
    );
}
/// Runs one relaunch to its end, or until it waits on the stopped session's exit.
fn relaunch(s: &mut Supervisor) {
    s.relaunch_without_mod().unwrap();
    while s.relaunch.as_ref().is_some_and(|r| r.login.is_some()) {
        std::thread::sleep(Duration::from_millis(10));
        s.relaunch_without_mod().unwrap();
    }
}
#[test]
fn a_session_with_a_turn_that_may_still_run_is_not_relaunched() {
    let (home, mut s, pid) = slow_relaunch(|| Ok(()));
    // Its prompt hook lands while the relaunch's prerequisites are checked.
    fs::write(home.path().join("events/prompt.json"), json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"UserPromptSubmit","prompt_id":"p9","prompt":"a human prompt"}}).to_string()).unwrap();
    relaunch(&mut s);
    assert!(s.host.alive("pane"), "not stopped");
    let a = &s.state.agents["eng"];
    assert!(a.busy && a.execution == "main-session" && a.blocked.is_none());
    // A turn the sous released is not busy, but its reply may still come.
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.busy, a.prompt, a.released) = (false, None, Some("p9".into()));
    relaunch(&mut s);
    assert!(s.host.alive("pane"), "not stopped");
    assert!(!claude::mailbox(&s.home, &s.state.agents["eng"]).exists());
    platform::kill(pid);
}
/// A session whose pane a stop closes and whose Claude a stop leaves running, as one slow to exit.
struct SlowExit(std::process::Child, bool);
impl Host for SlowExit {
    fn process(&self, _: &str) -> Option<platform::Process> {
        (!self.1).then(|| platform::Process::capture(self.0.id()).ok())?
    }
    fn start(&mut self, _: &crate::session::Launch) -> Result<String> {
        Ok("new".into())
    }
    fn alive(&mut self, pane: &str) -> bool {
        pane == "new" || !self.1
    }
    fn stop(&mut self, _: &str) -> Result<()> {
        self.1 = true;
        Ok(())
    }
    fn view(&self, _: &str) -> String {
        String::new()
    }
    fn close(&mut self) -> Result<()> {
        Ok(())
    }
}
/// eng as an idle session from before the mod, with a conversation to resume, on a SlowExit host
/// and with a login check that takes `login`.
fn slow_relaunch(login: fn() -> Result<()>) -> (TestHome, Supervisor, u32) {
    let (home, mut s) = active();
    s.login = login;
    // A Claude that a stop's SIGTERM doesn't end.
    let ignoring = r#"$SIG{TERM} = "IGNORE"; $| = 1; print "ready\n"; sleep 30"#;
    let mut claude = std::process::Command::new("perl")
        .args(["-e", ignoring])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Until it says so, a SIGTERM would still end it.
    let mut ready = [0; 6];
    std::io::Read::read_exact(claude.stdout.as_mut().unwrap(), &mut ready).unwrap();
    let pid = claude.id();
    s.host = Box::new(SlowExit(claude, false));
    fs::remove_dir_all(home.path().join("agents/main-session/mailbox")).unwrap();
    let transcript = home.path().join("transcript.jsonl");
    fs::write(&transcript, "").unwrap();
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.busy, a.active, a.handle) = (false, None, Handle::Hosted("pane".into()));
    (a.session, a.transcript) = (Some("main-session".into()), Some(transcript));
    a.ready = false;
    let folder = home.path().join("worktree");
    fs::create_dir(&folder).unwrap();
    s.state.agents.get_mut("eng").unwrap().cwd = folder;
    (home, s, pid)
}
#[test]
fn a_relaunch_keeps_answering_through_a_slow_login_check_and_exit() {
    let (_home, mut s, pid) = slow_relaunch(|| {
        std::thread::sleep(Duration::from_millis(600));
        Ok(())
    });
    let quick = |s: &mut Supervisor| {
        let started = std::time::Instant::now();
        s.relaunch_without_mod().unwrap();
        assert!(started.elapsed() < Duration::from_millis(200));
        let woke = s.command(&request(json!({"op":"wake"}))).unwrap();
        assert_eq!(woke["ok"], true);
    };
    quick(&mut s);
    assert!(s.relaunch.as_ref().is_some_and(|r| r.login.is_some()));
    while s.relaunch.as_ref().is_some_and(|r| r.login.is_some()) {
        std::thread::sleep(Duration::from_millis(50));
        quick(&mut s);
    }
    assert!(s.relaunch.as_ref().is_some_and(|r| r.login.is_none()));
    quick(&mut s);
    assert!(s.relaunch.as_ref().is_some_and(|r| r.login.is_none()));
    let status = s.command(&request(json!({"op":"status"}))).unwrap();
    assert_eq!(
        status["agents"][0]["state"], "starting",
        "its pane is gone, but not the cook"
    );
    platform::kill(pid);
}
#[test]
fn a_folder_deleted_during_the_login_check_stops_nothing() {
    let (home, mut s, pid) = slow_relaunch(|| {
        std::thread::sleep(Duration::from_millis(300));
        Ok(())
    });
    s.relaunch_without_mod().unwrap();
    fs::remove_dir(home.path().join("worktree")).unwrap();
    relaunch(&mut s);
    relaunch(&mut s);
    let a = &s.state.agents["eng"];
    assert!(s.relaunch.is_none() && !claude::mailbox(&s.home, a).exists());
    let reason = &a.blocked.as_ref().unwrap().reason;
    assert!(reason.contains("no longer exists"), "{reason}");
    assert!(a.handle.alive(&mut *s.host), "the session was not stopped");
    platform::kill(pid);
}
// plugin-view/view.test.tsx draws its one-line row from this exact text; change both together.
#[test]
fn a_report_reaches_the_sous_in_the_layout_kitchen_view_reads() {
    let (home, mut s) = active();
    let mut sous = s.state.agents["eng"].clone();
    (sous.name, sous.execution) = ("sous".into(), "sous-session".into());
    (sous.busy, sous.active, sous.prompt, sous.ticket_prompt) = (false, None, None, None);
    s.state.agents.insert("sous".into(), sous);
    let reason =
        "\nNo startup check-in within 30 seconds.\nLook at its screen with kitchen peek eng.";
    s.state
        .untracked("eng", "k".into(), reason.into(), "blocked");
    s.tick().unwrap();
    let id = &s.state.reports[0].id;
    let prefix = crate::state::shown_ids(&s.state.reports)[0];
    let session = s.state.agents["sous"].execution.clone();
    let path = home.path().join(format!(
        "agents/sous-session/mailbox/report-{id}-{session}.json"
    ));
    let delivery: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(
        delivery["text"].as_str().unwrap().replace(prefix, "<id>"),
        "From: kitchen-supervisor\nCook eng · ticket untracked · ctx=unknown\nReport <id> (blocked)\n\n\
         No startup check-in within 30 seconds.\nLook at its screen with kitchen peek eng.\n\
         Acknowledge with: kitchen reports --ack <id>"
    );
    assert_eq!(delivery.as_object().unwrap().len(), 2, "{delivery}");
}
#[test]
fn a_new_prompt_ends_the_released_turn() {
    let (_home, mut s) = active();
    s.state.agents.get_mut("eng").unwrap().released = Some("p0".into());
    for (prompt, kept) in [(Some("p0"), true), (None, true), (Some("p1"), false)] {
        let tickets = vec![];
        s.event(
            "eng",
            Lifecycle::Prompt {
                prompt,
                tickets,
                attempt: None,
            },
        );
        assert_eq!(s.state.agents["eng"].released.is_some(), kept, "{prompt:?}");
    }
}
#[test]
fn a_released_pre_mod_cook_is_told_how_to_restart_it() {
    let (home, mut s) = active();
    fs::remove_dir_all(home.path().join("agents/main-session/mailbox")).unwrap();
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.busy, a.ready, a.startup_deadline) = (false, false, Some(0));
    a.released = Some("p0".into());
    s.tick().unwrap();
    let reason = &s.state.agents["eng"].blocked.as_ref().unwrap().reason;
    assert!(reason.contains("released or interrupted"), "{reason}");
    assert!(reason.contains("run kitchen restart eng"), "{reason}");
}
/// eng as `slow_relaunch` leaves it, held because its released turn was never seen to end.
fn held_for_an_unseen_end() -> (TestHome, Supervisor, u32) {
    let (home, mut s, pid) = slow_relaunch(|| Ok(()));
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.prompt, a.released, a.startup_deadline) = (None, Some("p0".into()), Some(0));
    s.tick().unwrap();
    assert!(s.state.agents["eng"].blocked.is_some());
    (home, s, pid)
}
#[test]
fn restart_brings_a_held_agent_back_with_its_conversation_and_leaves_the_others_alone() {
    let (home, mut s, pid) = held_for_an_unseen_end();
    fs::create_dir_all(home.path().join("plugin/roles")).unwrap();
    let mut other = s.state.agents["eng"].clone();
    (other.name, other.execution) = ("other".into(), "other-session".into());
    s.state.agents.insert("other".into(), other);
    let untouched = serde_json::to_value(&s.state.agents["other"]).unwrap();
    s.command(&request(json!({"op":"restart","name":"eng"})))
        .unwrap();
    // Not held again while its restart is under way.
    s.tick().unwrap();
    let status = s.command(&request(json!({"op":"status"}))).unwrap();
    let eng = |v: &Value| {
        let agents = v["agents"].as_array().unwrap().iter();
        agents.clone().find(|a| a["name"] == "eng").unwrap()["state"].clone()
    };
    assert_eq!(eng(&status), "starting");
    relaunch(&mut s);
    assert!(!s.host.alive("pane"), "its old Claude was stopped");
    platform::kill(pid);
    let ended = std::time::Instant::now();
    while s.relaunch.is_some() && ended.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
        s.relaunch_without_mod().unwrap();
    }
    let a = &s.state.agents["eng"];
    assert!(a.blocked.is_none(), "{:?}", a.blocked);
    assert!(matches!(&a.handle, Handle::Hosted(pane) if pane == "new"));
    assert_ne!(a.execution, "main-session");
    assert_eq!(a.session.as_deref(), Some("main-session"));
    let after = serde_json::to_value(&s.state.agents["other"]).unwrap();
    assert_eq!(after, untouched);
}
/// The unseen turn's end, reported by the old session's Stop hook.
fn unseen_turn_ends(home: &TestHome) {
    fs::write(home.path().join("events/end.json"), json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p0","last_assistant_message":"the late answer"}}).to_string()).unwrap();
}
fn late_answers(s: &Supervisor) -> usize {
    let answers = s.state.reports.iter();
    answers.filter(|r| r.text == "the late answer").count()
}
#[test]
fn a_reply_from_the_unseen_turn_is_reported_until_its_session_is_replaced() {
    // During the login check, and once the old session was asked to stop.
    for stopped in [false, true] {
        let (home, mut s, pid) = held_for_an_unseen_end();
        fs::create_dir_all(home.path().join("plugin/roles")).unwrap();
        s.command(&request(json!({"op":"restart","name":"eng"})))
            .unwrap();
        s.relaunch_without_mod().unwrap();
        if stopped {
            relaunch(&mut s);
            assert!(!s.host.alive("pane"));
        }
        unseen_turn_ends(&home);
        s.tick().unwrap();
        assert_eq!(late_answers(&s), 1, "stopped: {stopped}");
        platform::kill(pid);
    }
}
#[test]
fn a_restart_whose_login_check_fails_leaves_the_agent_held_and_can_be_tried_again() {
    let (home, mut s, pid) = held_for_an_unseen_end();
    let restart = |s: &mut Supervisor| s.command(&request(json!({"op":"restart","name":"eng"})));
    s.login = || bail!("no answer about the login");
    restart(&mut s).unwrap();
    relaunch(&mut s);
    s.tick().unwrap();
    let a = &s.state.agents["eng"];
    let reason = a.blocked.as_ref().unwrap().reason.clone();
    assert!(reason.contains("no answer about the login"), "{reason}");
    assert!(reason.contains("run kitchen restart eng"), "{reason}");
    assert!(s.host.alive("pane") && s.relaunch.is_none());
    // What the turn does is still known: its cook isn't idle, and its answer is reported.
    let idle = s.command(&request(json!({"op":"clock-out-idle","name":"eng"})));
    assert!(idle.is_err());
    s.login = || Ok(());
    restart(&mut s).unwrap();
    let twice = format!("{:#}", restart(&mut s).unwrap_err());
    assert!(twice.contains("already restarting"), "{twice}");
    unseen_turn_ends(&home);
    relaunch(&mut s);
    assert!(!s.host.alive("pane"), "stopped this time");
    assert_eq!(late_answers(&s), 1);
    let twice = format!("{:#}", restart(&mut s).unwrap_err());
    assert!(twice.contains("already restarting"), "{twice}");
    platform::kill(pid);
}
#[test]
fn a_held_sous_on_its_way_to_another_backend_is_not_restarted() {
    let (_home, mut s, pid) = held_for_an_unseen_end();
    let mut sous = s.state.agents["eng"].clone();
    (sous.name, sous.role) = ("sous".into(), "sous".into());
    let mut next = sous.clone();
    next.backend = Backend::Codex;
    s.state.agents.insert("sous".into(), sous);
    s.state.lead_switch = Some(crate::state::LeadSwitch {
        phase: crate::state::SwitchPhase::Stopping,
        other: Box::new(next),
        interrupted: false,
        unstopped: false,
        process: None,
    });
    let refused = s.command(&request(json!({"op":"restart","name":"sous"})));
    platform::kill(pid);
    let refused = format!("{:#}", refused.unwrap_err());
    assert!(refused.contains("moving to another backend"), "{refused}");
    assert!(s.state.agents["sous"].blocked.is_some(), "held as before");
}
#[test]
fn a_restart_a_dying_supervisor_had_not_begun_leaves_the_agent_held() {
    let (_home, mut s, pid) = held_for_an_unseen_end();
    s.command(&request(json!({"op":"restart","name":"eng"})))
        .unwrap();
    // Only what is saved outlives the supervisor.
    s.state = load(&s.home).unwrap();
    s.asked.clear();
    s.tick().unwrap();
    let a = &s.state.agents["eng"];
    assert!(a.blocked.is_some() && a.released.is_some());
    assert!(s.host.alive("pane") && s.relaunch.is_none());
    platform::kill(pid);
}
#[test]
fn a_restart_ends_no_turn_but_the_one_it_was_asked_for() {
    let (home, mut s, pid) = held_for_an_unseen_end();
    s.command(&request(json!({"op":"restart","name":"eng"})))
        .unwrap();
    // A person types a prompt, and that turn is released before kitchen looks again.
    fs::write(home.path().join("events/prompt.json"), json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"UserPromptSubmit","prompt_id":"p9","prompt":"a human prompt"}}).to_string()).unwrap();
    s.drain_events().unwrap();
    s.command(&request(json!({"op":"release","name":"eng"})))
        .unwrap();
    assert_eq!(s.state.agents["eng"].released.as_deref(), Some("p9"));
    relaunch(&mut s);
    assert!(s.host.alive("pane"), "not stopped");
    platform::kill(pid);
}
#[test]
fn a_restart_that_is_over_is_not_called_under_way() {
    let restart = |s: &mut Supervisor| s.command(&request(json!({"op":"restart","name":"eng"})));
    // Its transcript goes away before kitchen gets to it, and comes back.
    let (_home, mut s, pid) = held_for_an_unseen_end();
    let transcript = s.state.agents["eng"].transcript.clone().unwrap();
    restart(&mut s).unwrap();
    fs::remove_file(&transcript).unwrap();
    relaunch(&mut s);
    let reason = &s.state.agents["eng"].blocked.as_ref().unwrap().reason;
    assert!(reason.contains("transcript is missing"), "{reason}");
    let refused = format!("{:#}", restart(&mut s).unwrap_err());
    assert!(refused.contains("transcript is missing"), "{refused}");
    fs::write(&transcript, "").unwrap();
    restart(&mut s).unwrap();
    relaunch(&mut s);
    assert!(!s.host.alive("pane"), "stopped this time");
    // The old session ended, and the new one can't start: there is no folder for its role.
    platform::kill(pid);
    let ended = std::time::Instant::now();
    while s.relaunch.is_some() && ended.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
        s.relaunch_without_mod().unwrap();
    }
    assert!(s.state.agents["eng"].blocked.is_some());
    let refused = format!("{:#}", restart(&mut s).unwrap_err());
    assert!(!refused.contains("already restarting"), "{refused}");
    // It exits by itself before kitchen gets to it.
    let (_home, mut s, pid) = held_for_an_unseen_end();
    restart(&mut s).unwrap();
    platform::kill(pid);
    s.host = Box::new(CountingHost(Default::default(), false));
    relaunch(&mut s);
    let refused = format!("{:#}", restart(&mut s).unwrap_err());
    assert!(!refused.contains("already restarting"), "{refused}");
}
#[test]
fn restart_refuses_and_changes_nothing_when_it_could_not_bring_the_agent_back() {
    type Change = fn(&mut Agent);
    let cases: [(Change, &str); 6] = [
        (|a| a.released = None, "isn't held"),
        (|a| a.busy = true, "is working"),
        (|a| a.blocked = None, "isn't held"),
        (|a| fs::remove_dir(&a.cwd).unwrap(), "no longer exists"),
        (
            |a| fs::remove_file(a.transcript.as_ref().unwrap()).unwrap(),
            "transcript is missing",
        ),
        (
            |a| {
                let own = platform::Process::capture(std::process::id()).unwrap();
                a.handle = Handle::Terminal(own);
            },
            "someone's own terminal",
        ),
    ];
    for (change, says) in cases {
        let (_home, mut s, pid) = held_for_an_unseen_end();
        change(s.state.agents.get_mut("eng").unwrap());
        let before = serde_json::to_value(&s.state.agents["eng"]).unwrap();
        let refused = s.command(&request(json!({"op":"restart","name":"eng"})));
        let refused = format!("{:#}", refused.unwrap_err());
        assert!(refused.contains(says), "{says}: {refused}");
        let after = serde_json::to_value(&s.state.agents["eng"]).unwrap();
        assert_eq!(after, before, "{says}");
        assert!(s.host.alive("pane"), "{says}: not stopped");
        platform::kill(pid);
    }
    let (_home, mut s, pid) = held_for_an_unseen_end();
    platform::kill(pid);
    s.host = Box::new(CountingHost(Default::default(), false));
    let exited = s.command(&request(json!({"op":"restart","name":"eng"})));
    let exited = format!("{:#}", exited.unwrap_err());
    assert!(exited.contains("isn't running"), "{exited}");
    assert!(s.state.agents["eng"].blocked.is_some());
    let unknown = s.command(&request(json!({"op":"restart","name":"ghost"})));
    assert!(unknown.is_err());
}
#[test]
fn close_waits_for_a_claude_the_relaunch_stopped_even_after_a_restart() {
    let (home, mut s, pid) = slow_relaunch(|| Ok(()));
    relaunch(&mut s);
    assert!(s.relaunch.as_ref().is_some_and(|r| r.login.is_none()));
    // A supervisor started anew knows the old Claude only from the saved state.
    let none = std::process::Command::new("true").spawn().unwrap();
    let mut s = Supervisor::new(home.path().into(), Box::new(SlowExit(none, true))).unwrap();
    let closed = s.command(&request(json!({"op":"close"}))).unwrap();
    assert_eq!(closed["stopped"], false, "{closed}");
    assert!(
        s.state.agents.contains_key("eng"),
        "its record is kept for a later close"
    );
    platform::kill(pid);
}
fn ids(v: &Value, key: &str) -> Vec<String> {
    let items = v[key].as_array().unwrap().iter();
    items
        .map(|x| x["id"].as_str().unwrap().to_owned())
        .collect()
}
fn since(s: &mut Supervisor, cursor: &str) -> Result<Value> {
    s.command(&request(json!({"op":"status-changes","since":cursor})))
}
#[test]
fn status_since_lists_only_tickets_and_reports_changed_after_the_cursor() {
    let (_home, mut s) = active();
    let full = s
        .command(&request(json!({"op":"status","full":true})))
        .unwrap();
    assert_eq!(ids(&full, "tickets"), ["t1"]);
    let c0 = full["cursor"].as_str().unwrap().to_owned();
    let v = since(&mut s, &c0).unwrap();
    assert_eq!((ids(&v, "tickets"), ids(&v, "reports")), (vec![], vec![]));
    assert_eq!(v["cursor"], c0.as_str());
    assert_eq!(v["agents"][0]["agent"]["name"], "eng");

    let mut queued = s.state.tickets[0].clone();
    (queued.id, queued.status) = ("t2".into(), "queued".into());
    s.state.tickets.push(queued);
    let v = since(&mut s, &c0).unwrap();
    assert_eq!(ids(&v, "tickets"), ["t2"]);
    let c1 = v["cursor"].as_str().unwrap().to_owned();
    assert_ne!(c1, c0);

    s.state.report("t1", "done".into(), "completed");
    let v = since(&mut s, &c1).unwrap();
    assert_eq!(ids(&v, "tickets"), ["t1"]);
    assert_eq!(v["tickets"][0]["status"], "completed");
    assert_eq!(v["reports"][0]["ticket"], "t1");
    let c2 = v["cursor"].as_str().unwrap().to_owned();
    // An older cursor still gets everything changed after it.
    assert_eq!(ids(&since(&mut s, &c0).unwrap(), "tickets"), ["t1", "t2"]);

    s.state.reports[0].acknowledged = true;
    let v = since(&mut s, &c2).unwrap();
    assert_eq!(ids(&v, "tickets"), Vec::<String>::new());
    assert_eq!(v["reports"][0]["acknowledged"], true);
}
#[test]
fn status_since_refuses_a_cursor_this_supervisor_never_gave_out() {
    let (home, mut s) = active();
    let full = s
        .command(&request(json!({"op":"status","full":true})))
        .unwrap();
    let cursor = full["cursor"].as_str().unwrap().to_owned();
    let (epoch, _) = cursor.split_once('.').unwrap();
    let mut restarted = Supervisor::new(
        home.path().into(),
        Box::new(crate::host::Multiplexer::new(home.path()).unwrap()),
    )
    .unwrap();
    // The next read's cursor is refused even once a change would make the read that issues it.
    let (_, seq) = cursor.split_once('.').unwrap();
    let next = format!("{epoch}.{}", seq.parse::<u64>().unwrap() + 1);
    s.state.reports.clear();
    s.state.report("t1", "done".into(), "completed");
    let errors = [
        since(&mut s, "garbage"),
        since(&mut s, &format!("{epoch}.0")),
        since(&mut s, &next),
        since(&mut s, &format!("{epoch}.99")),
        since(&mut s, &format!("{epoch}.x")),
        since(&mut restarted, &cursor),
    ];
    for error in errors {
        let error = format!("{:#}", error.unwrap_err());
        assert!(error.starts_with("Invalid status cursor "), "{error}");
        assert!(
            error.ends_with(". Run `kitchen --kitchen-id test status --full` and pass the new cursor to `--since`."),
            "{error}"
        );
    }
    // The change is still there for the cursor that was given out.
    assert_eq!(ids(&since(&mut s, &cursor).unwrap(), "tickets"), ["t1"]);
}
#[test]
fn status_tickets_lists_only_the_named_tickets_and_their_reports() {
    let (_home, mut s) = active();
    let mut other = s.state.tickets[0].clone();
    other.id = "0123456789abcdef".into();
    s.state.tickets.push(other);
    s.state.report("t1", "done".into(), "completed");
    s.state
        .report("0123456789abcdef", "other".into(), "completed");
    let tickets = |s: &mut Supervisor, ids: &[&str]| {
        s.command(&request(json!({"op":"status-changes","tickets":ids})))
    };
    let v = tickets(&mut s, &["01234567"]).unwrap();
    assert_eq!(ids(&v, "tickets"), ["01234567"]);
    assert_eq!(v["reports"].as_array().unwrap().len(), 1);
    assert_eq!(v["reports"][0]["text"], "other");
    // A filtered reply gives no cursor: polling from it would skip what the filter left out.
    assert!(v.get("cursor").is_none(), "{v}");
    let v = tickets(&mut s, &["t1", "01234567"]).unwrap();
    assert_eq!(ids(&v, "tickets"), ["t1", "01234567"]);
    let error = format!("{:#}", tickets(&mut s, &["t1", "nope"]).unwrap_err());
    assert_eq!(
        error,
        format!(
            "No ticket with ID nope in this kitchen. Run `kitchen status --full` to find ticket IDs. Tickets finished over 6 hours ago are in {}.",
            s.home.join("archive.jsonl").display()
        )
    );
    // A shared short ID names no ticket; a full ID names its own.
    let mut twin = s.state.tickets[1].clone();
    twin.id = "0123456700000000".into();
    s.state.tickets.push(twin);
    let error = format!("{:#}", tickets(&mut s, &["01234567"]).unwrap_err());
    assert!(error.starts_with("ambiguous ticket 01234567"), "{error}");
    let v = tickets(&mut s, &["0123456789abcdef"]).unwrap();
    assert_eq!(v["tickets"].as_array().unwrap().len(), 1);
    assert_eq!(v["reports"][0]["text"], "other");
}
#[test]
fn status_latest_lists_held_tickets_and_each_current_agents_latest_report() {
    let (_home, mut s) = active();
    let mut done = s.state.tickets[0].clone();
    done.id = "t0".into();
    s.state.tickets.insert(0, done);
    s.state.report("t0", "older".into(), "completed");
    for (cook, text) in [("eng", "newest"), ("gone", "retired cook")] {
        s.state
            .untracked(cook, "manual".into(), text.into(), "completed");
    }
    let v = s.command(&request(json!({"op":"status-latest"}))).unwrap();
    // Only the ticket eng holds, not its finished one.
    assert_eq!(ids(&v, "tickets"), ["t1"]);
    // eng's latest report, even with no ticket; none from an agent no longer in the kitchen.
    assert_eq!(v["reports"].as_array().unwrap().len(), 1);
    assert_eq!(v["reports"][0]["text"], "newest");
    assert!(v.get("cursor").is_none(), "{v}");
}
#[test]
fn status_since_returns_a_report_whose_shown_id_grew() {
    let (_home, mut s) = active();
    s.state.report("t1", "first".into(), "completed");
    s.state.reports[0].id = "12345678a00000000000000000000000".into();
    let full = s
        .command(&request(json!({"op":"status","full":true})))
        .unwrap();
    assert_eq!(ids(&full, "reports"), ["12345678"]);
    let mut second = s.state.reports[0].clone();
    second.id = "12345678b00000000000000000000000".into();
    s.state.reports.push(second);
    let v = since(&mut s, full["cursor"].as_str().unwrap()).unwrap();
    assert_eq!(ids(&v, "reports"), ["12345678a", "12345678b"]);
    // The full ID stays the same while the shown one grows.
    assert_eq!(full["reports"][0]["full_id"], s.state.reports[0].id);
    assert_eq!(v["reports"][0]["full_id"], s.state.reports[0].id);
}
#[test]
fn tickets_that_share_a_shown_id_differ_by_full_id_in_every_status_reply() {
    let (_home, mut s) = active();
    let full = s
        .command(&request(json!({"op":"status","full":true})))
        .unwrap();
    for id in ["0123456700000000", "0123456711111111"] {
        let mut ticket = s.state.tickets[0].clone();
        ticket.id = id.into();
        s.state.tickets.push(ticket);
    }
    let replies = [
        s.command(&request(json!({"op":"status","full":true})))
            .unwrap(),
        since(&mut s, full["cursor"].as_str().unwrap()).unwrap(),
        s.command(&request(
            json!({"op":"status-changes","tickets":["0123456700000000","0123456711111111"]}),
        ))
        .unwrap(),
    ];
    for v in replies {
        let twins: Vec<_> = v["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["id"] == "01234567")
            .map(|t| t["full_id"].clone())
            .collect();
        assert_eq!(
            twins,
            [json!("0123456700000000"), json!("0123456711111111")],
            "{v}"
        );
    }
}
/// Where ticket t1 stands.
fn standing(s: &Supervisor) -> Standing {
    s.state.standing(&s.state.tickets[0])
}
/// Agent `name` with ticket t1 posted and claimed, and t2 queued behind it; returns its mailbox.
fn claimed_ticket(name: &str) -> (TestHome, Supervisor, PathBuf) {
    let (home, mut s) = active();
    let mut mailbox = idle_with_queued_ticket(&mut s);
    if name == "sous" {
        let mut sous = s.state.agents.remove("eng").unwrap();
        (sous.name, sous.execution) = ("sous".into(), "sous-session".into());
        s.state.agents.insert("sous".into(), sous);
        s.state.tickets[0].cook = "sous".into();
        mailbox = s.home.join("agents/sous-session/mailbox");
    }
    let mut next = s.state.tickets[0].clone();
    next.id = "t2".into();
    s.state.tickets.push(next);
    s.tick().unwrap();
    fs::rename(mailbox.join("t1.json"), mailbox.join("t1.claimed")).unwrap();
    (home, s, mailbox)
}
fn backdate(path: &Path, seconds: u64) {
    let file = fs::File::open(path).unwrap();
    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(seconds))
        .unwrap();
}

/// The delivery mod lists the whole mailbox every second: one session's had grown to 13,000 files,
/// and its tickets waited many seconds, once a quarter of an hour, to be taken.
#[test]
fn a_mailbox_keeps_only_the_deliveries_the_state_still_has() {
    let (_home, mut s, mailbox) = claimed_ticket("sous");
    s.state
        .untracked("eng", "p1".into(), "unread".into(), "completed");
    let unread = s.state.reports[0].id.clone();
    let kept = [
        "ready".into(),
        "tick".into(),
        "t1.claimed".into(),
        "t1-2.claimed".into(),
        "t1-2.accepted".into(),
        format!("report-{unread}-sess.claimed"),
        format!("report-{unread}-sess.accepted"),
        "waiting.json".into(),
        "waiting.not_submitted".into(),
    ];
    let gone = [
        "t10.claimed",
        "t10.accepted",
        "old.claimed",
        "old.not_submitted",
        "old-2.withdrawn",
        "older.unknown",
        "older.refused",
        "report-read-sess.claimed",
        "report-read-sess.accepted",
    ];
    for name in kept.iter().map(String::as_str).chain(gone) {
        fs::write(mailbox.join(name), "").unwrap();
    }
    s.last_prune = None;
    s.tick().unwrap();
    for name in &kept {
        assert!(mailbox.join(name).exists(), "{name} went");
    }
    for name in gone {
        assert!(!mailbox.join(name).exists(), "{name} stayed");
    }
}

/// The shape a lost outcome leaves, as seen on a sous stuck for a day: `<id>.json` and the
/// `<id>.claimed` with no `.accepted` or `.refused`, while its mod kept delivering reports.
#[test]
fn a_claimed_ticket_whose_outcome_was_lost_frees_the_sous_and_blocks_a_cook() {
    for name in ["sous", "eng"] {
        let (_home, mut s, mailbox) = claimed_ticket(name);
        s.tick().unwrap();
        assert_eq!(s.state.tickets[0].status, "delivering");
        assert!(s.state.reports.is_empty());
        backdate(&mailbox.join("t1.claimed"), 121);
        s.tick().unwrap();
        s.tick().unwrap();
        let a = &s.state.agents[name];
        let text = &s.state.reports[0].text;
        if name == "sous" {
            assert_eq!(s.state.tickets[0].status, "interrupted");
            assert!(
                text.contains("may already have run or may still start"),
                "{text}"
            );
            assert_eq!(a.active.as_deref(), Some("t2"));
            assert!(mailbox.join("t2.json").exists());
        } else {
            assert_eq!(s.state.tickets[0].status, "delivering");
            let blocked = a.blocked.as_ref().unwrap();
            assert_eq!(blocked.id, "t1");
            assert!(
                blocked
                    .reason
                    .ends_with("Run `kitchen peek eng` before releasing the cook.")
            );
            let peek = text.find("kitchen peek eng").unwrap();
            assert!(peek < text.find("kitchen release eng").unwrap(), "{text}");
            assert!(!mailbox.join("t2.json").exists());
            // Blocked, the claim has nothing more to change, so polling raises no event to save.
            assert!(s.claude.poll(&s.home, &s.state).unwrap().is_empty());
        }
        assert_eq!(s.state.reports.len(), 1);
    }
}

/// eng, blocked because its delivery mod left t1 unclaimed, with t2 queued behind; its mailbox.
fn stalled() -> (TestHome, Supervisor, PathBuf) {
    let (home, mut s) = active();
    let mailbox = idle_with_queued_ticket(&mut s);
    let mut next = s.state.tickets[0].clone();
    next.id = "t2".into();
    s.state.tickets.push(next);
    s.tick().unwrap();
    backdate(&mailbox.join("t1.json"), 121);
    let status = s.command(&request(json!({"op":"status"}))).unwrap();
    let row = &status["agents"][0];
    assert!(row["delivering_seconds"].as_u64().unwrap() >= 121, "{row}");
    s.tick().unwrap();
    assert_eq!(blocked_kind(&mut s), "unclaimed");
    (home, s, mailbox)
}
/// Why eng is blocked, as `kitchen status` gives it; null when it isn't.
fn blocked_kind(s: &mut Supervisor) -> Value {
    let status = s.command(&request(json!({"op":"status"}))).unwrap();
    status["agents"][0]["blocked"]["kind"].clone()
}

/// The overnight stall: the delivery mod stopped polling, so a posted ticket sat unclaimed for
/// hours while the cook showed busy and nothing was reported.
#[test]
fn a_ticket_the_mod_never_takes_blocks_the_cook_and_goes_out_once_released() {
    let (_home, mut s, mailbox) = stalled();
    s.tick().unwrap();
    let status = s.command(&request(json!({"op":"status"}))).unwrap();
    let row = &status["agents"][0];
    assert!(row["delivering_seconds"].as_u64().unwrap() >= 121, "{row}");
    // It can't have run, so it is queued to anyone reading status, though it is still posted.
    assert_eq!(
        (&row["state"], &row["queued"]),
        (&json!("blocked"), &json!(2))
    );
    assert_eq!(s.state.tickets[0].status, "queued");
    assert!(mailbox.join("t1.json").exists() && !mailbox.join("t2.json").exists());
    assert_eq!(s.state.reports.len(), 1);
    let report = &s.state.reports[0];
    assert_eq!(report.outcome, "blocked");
    for part in [
        "Cook eng",
        "ticket t1",
        "Claude stopped picking up tickets",
        "quit its Claude with /exit in its window (`kitchen attach eng`; close any open dialog first), then run `kitchen open --resume`.",
    ] {
        assert!(report.text.contains(part), "{}", report.text);
    }
    // Released, the unclaimed ticket goes first, ahead of the one queued behind it.
    let released = s.command(&request(json!({"op":"release","name":"eng"})));
    assert_eq!(released.unwrap()["still_running"], false);
    assert_eq!(s.state.tickets[0].status, "queued");
    assert!(!mailbox.join("t1.json").exists());
    s.tick().unwrap();
    assert!(mailbox.join("t1-2.json").exists() && !mailbox.join("t2.json").exists());
    assert_eq!(s.state.reports.len(), 1);
    // Stalled again, it is reported again.
    backdate(&mailbox.join("t1-2.json"), 300);
    s.tick().unwrap();
    assert_eq!(s.state.reports.len(), 2);
}

/// A restart removes the mailbox, so the report itself says what the mod was last doing.
#[test]
fn a_stall_report_carries_the_mods_last_check_record() {
    let (_home, mut s, mailbox) = stalled();
    let report = &s.state.reports[0].text;
    assert!(!report.contains("last record"), "{report}");
    s.command(&request(json!({"op":"release","name":"eng"})))
        .unwrap();
    s.tick().unwrap();
    // The file is new; the record in it was taken 200 seconds ago.
    let taken = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() - 200_000;
    let record = format!("{taken} no check is held up");
    fs::write(mailbox.join("tick"), record).unwrap();
    backdate(&mailbox.join("t1-2.json"), 300);
    s.tick().unwrap();
    let report = &s.state.reports[1].text;
    let (_, record) = report
        .split_once("Its delivery mod's last record, ")
        .expect(report);
    let (seconds, doing) = record.split_once(" s ago: ").expect(report);
    assert!(
        (200..210).contains(&seconds.parse::<u64>().unwrap()),
        "{report}"
    );
    assert!(
        doing.starts_with("no check is held up. The ticket still waits"),
        "{report}"
    );
}

#[test]
fn a_stalled_cook_frees_itself_once_its_mod_takes_the_ticket() {
    let (_home, mut s, mailbox) = stalled();
    fs::rename(mailbox.join("t1.json"), mailbox.join("t1.claimed")).unwrap();
    s.tick().unwrap();
    s.tick().unwrap();
    // The claim keeps the old post's time until the mod marks it; its two minutes start now.
    assert_eq!(blocked_kind(&mut s), Value::Null);
    assert!(s.state.agents["eng"].busy);
    assert_eq!(s.state.tickets[0].status, "delivering");
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"UserPromptSubmit","prompt_id":"p2","prompt":"Kitchen ticket t1"}}), "e1");
    fs::write(mailbox.join("t1.accepted"), "").unwrap();
    s.tick().unwrap();
    assert_eq!(s.state.tickets[0].status, "delivered");
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p2","last_assistant_message":"done"}}), "e2");
    assert_eq!(s.state.tickets[0].status, "completed");
    s.tick().unwrap();
    assert!(mailbox.join("t2.json").exists());
    // The stall and the finished ticket.
    assert_eq!(s.state.reports.len(), 2);
}

#[test]
fn a_stalled_ticket_claimed_without_an_outcome_is_unconfirmed() {
    let (_home, mut s, mailbox) = stalled();
    fs::rename(mailbox.join("t1.json"), mailbox.join("t1.claimed")).unwrap();
    s.tick().unwrap();
    backdate(&mailbox.join("t1.claimed"), 121);
    s.tick().unwrap();
    assert_eq!(blocked_kind(&mut s), "unconfirmed");
    fs::write(mailbox.join("t1.refused"), "no").unwrap();
    s.tick().unwrap();
    assert_eq!(blocked_kind(&mut s), Value::Null);
    // An older mod wrote this for an error too, which can come after the prompt was taken.
    assert_eq!(s.state.tickets[0].status, "interrupted");
    assert_eq!(standing(&s), Standing::Uncertain);
}

#[test]
fn a_stalled_cook_someone_types_at_stays_blocked_and_is_reported_once() {
    let (_home, mut s, _mailbox) = stalled();
    for event in ["UserPromptSubmit", "Stop"] {
        s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":event,"prompt_id":"typed","prompt":"hello","last_assistant_message":"hi"}}), event);
        s.tick().unwrap();
        assert_eq!(blocked_kind(&mut s), "unclaimed", "{event}");
    }
    let stalls = s.state.reports.iter().filter(|r| r.outcome == "blocked");
    assert_eq!(stalls.count(), 1);
    assert_eq!(s.state.agents["eng"].active.as_deref(), Some("t1"));
}

/// Left in the mailbox after its ticket was reported interrupted, a post would still run later.
#[test]
fn an_unclaimed_ticket_returns_to_the_queue_when_the_conversation_or_claude_ends() {
    let (_home, mut s, mailbox) = stalled();
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"SessionEnd","reason":"clear"}}), "end");
    s.hook(&json!({"execution":"main-session","owned":true,"payload":{"session_id":"after-clear","hook_event_name":"SessionStart"}}), "clear");
    assert_eq!(s.state.tickets[0].status, "queued");
    assert!(!mailbox.join("t1.json").exists());
    s.tick().unwrap();
    assert!(mailbox.join("t1-2.json").exists());

    let (_home, mut s, mailbox) = stalled();
    s.state.agents.get_mut("eng").unwrap().handle = Handle::Hosted("pane".into());
    s.host = Box::new(CountingHost(Default::default(), false));
    s.last_liveness = None;
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"SessionEnd","reason":"prompt_input_exit"}}), "exit");
    s.tick().unwrap();
    assert_eq!(s.state.tickets[0].status, "queued");
    assert!(s.state.agents["eng"].active.is_none() && !mailbox.exists());
    // Nothing is posted any more, so it no longer says the ticket goes out on its own.
    assert_eq!(blocked_kind(&mut s), Value::Null);
}

/// A hook from eng's Claude during the prompt someone typed at it.
fn typed(s: &mut Supervisor, event: &str) {
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":event,"prompt_id":"typed","prompt":"hello","tool_name":"Bash","last_assistant_message":"hi"}}), event);
}

/// Behind the stall's block, a cook waiting for an answer looked like one to restart.
#[test]
fn an_approval_or_a_stop_during_a_stall_takes_over_until_it_is_settled() {
    let (_home, mut s, mailbox) = stalled();
    typed(&mut s, "UserPromptSubmit");
    s.tick().unwrap();
    typed(&mut s, "PermissionRequest");
    s.tick().unwrap();
    assert_eq!(blocked_kind(&mut s), "approval");
    let asked = |r: &crate::state::Report| r.text.contains("needs approval");
    assert!(s.state.reports.iter().any(asked));
    typed(&mut s, "Stop");
    s.tick().unwrap();
    assert_eq!(blocked_kind(&mut s), "unclaimed");
    fs::write(mailbox.join("stopped"), "1").unwrap();
    s.tick().unwrap();
    assert_eq!(blocked_kind(&mut s), "stopped");
    fs::remove_file(mailbox.join("stopped")).unwrap();
    s.tick().unwrap();
    s.tick().unwrap();
    // The mod gets two minutes from the Stop's end to take it.
    assert_eq!(blocked_kind(&mut s), Value::Null);
    backdate(&mailbox.join("t1.json"), 121);
    s.tick().unwrap();
    assert_eq!(blocked_kind(&mut s), "unclaimed");
}

/// The refusal cleared the typed turn too, so its end was never seen: its reply was lost and the
/// cook stayed blocked on an approval already given.
#[test]
fn a_ticket_refused_during_a_typed_turn_leaves_that_turn_running() {
    let (_home, mut s, mailbox) = stalled();
    typed(&mut s, "UserPromptSubmit");
    typed(&mut s, "PermissionRequest");
    fs::rename(mailbox.join("t1.json"), mailbox.join("t1.claimed")).unwrap();
    s.tick().unwrap();
    fs::write(mailbox.join("t1.unknown"), "the submit gave an error").unwrap();
    s.tick().unwrap();
    assert_eq!(s.state.tickets[0].status, "interrupted");
    assert!(s.state.agents["eng"].busy && !mailbox.join("t2.json").exists());
    typed(&mut s, "Stop");
    assert!(s.state.reports.iter().any(|r| r.text == "hi"));
    s.tick().unwrap();
    assert_eq!(blocked_kind(&mut s), Value::Null);
    assert!(mailbox.join("t2.json").exists());
}

/// `queued` means the ticket can't have run, so a claim ends that whatever else blocks the cook.
#[test]
fn a_stalled_ticket_stops_reading_as_queued_once_claimed() {
    for (events, kind) in [
        (&["UserPromptSubmit"][..], Value::Null),
        (
            &["UserPromptSubmit", "PermissionRequest"][..],
            json!("approval"),
        ),
    ] {
        let (_home, mut s, mailbox) = stalled();
        for event in events {
            typed(&mut s, event);
        }
        fs::rename(mailbox.join("t1.json"), mailbox.join("t1.claimed")).unwrap();
        s.tick().unwrap();
        s.tick().unwrap();
        assert_eq!(s.state.tickets[0].status, "delivering");
        assert_eq!(blocked_kind(&mut s), kind);
        let lost = |r: &crate::state::Report| r.text.contains("could not confirm");
        assert!(!s.state.reports.iter().any(lost));
    }
}

#[test]
fn a_block_says_what_kind_it_is() {
    let (_home, mut s) = active();
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"PermissionRequest","prompt_id":"p1","tool_name":"Bash"}}), "ask");
    assert_eq!(blocked_kind(&mut s), "approval");
    let (_home, mut s) = active();
    s.event("eng", Lifecycle::Stopped(Some("1".into())));
    assert_eq!(blocked_kind(&mut s), "stopped");
    let (_home, mut s) = active();
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.ready, a.startup_deadline) = (false, Some(0));
    fs::remove_file(s.home.join("agents/main-session/mailbox/ready")).unwrap();
    s.tick().unwrap();
    assert_eq!(blocked_kind(&mut s), "startup");
    // One saved by a build from before kinds loads without one.
    let old = json!({"id":"t1","reason":"r","since":1,"reported":true});
    let old: crate::state::Blocked = serde_json::from_value(old).unwrap();
    assert!(serde_json::to_value(old).unwrap().get("kind").is_none());
}

#[test]
fn a_claim_made_while_the_stall_is_noticed_is_no_stall() {
    let (_home, mut s) = active();
    let mailbox = idle_with_queued_ticket(&mut s);
    s.tick().unwrap();
    backdate(&mailbox.join("t1.json"), 121);
    let events = s.claude.poll(&s.home, &s.state).unwrap();
    assert_eq!(events.len(), 1);
    fs::rename(mailbox.join("t1.json"), mailbox.join("t1.claimed")).unwrap();
    for (name, fact) in events {
        s.event(&name, fact);
    }
    assert_eq!(s.state.tickets[0].status, "delivering");
    let a = &s.state.agents["eng"];
    assert!(a.blocked.is_none() && a.active.as_deref() == Some("t1"));
    assert!(s.state.reports.is_empty());
}

#[test]
fn an_outcome_after_the_timeout_clears_the_block_it_caused() {
    let (_home, mut s, mailbox) = claimed_ticket("eng");
    backdate(&mailbox.join("t1.claimed"), 121);
    s.tick().unwrap();
    assert!(s.state.agents["eng"].blocked.is_some());
    fs::write(mailbox.join("t1.unknown"), "the submit gave an error").unwrap();
    s.tick().unwrap();
    s.tick().unwrap();
    assert_eq!(s.state.tickets[0].status, "interrupted");
    assert!(s.state.agents["eng"].blocked.is_none());
    assert!(mailbox.join("t2.json").exists());
}

#[test]
fn a_sous_ticket_timing_out_leaves_the_sous_turn_that_is_running() {
    let (_home, mut s, mailbox) = claimed_ticket("sous");
    let a = s.state.agents.get_mut("sous").unwrap();
    (a.busy, a.prompt) = (true, Some("typed".into()));
    backdate(&mailbox.join("t1.claimed"), 121);
    s.tick().unwrap();
    s.tick().unwrap();
    let a = &s.state.agents["sous"];
    assert_eq!(s.state.tickets[0].status, "interrupted");
    assert_eq!((a.busy, a.prompt.as_deref()), (true, Some("typed")));
    assert!(a.released.is_none());
    assert!(!mailbox.join("t2.json").exists());
}

#[test]
fn a_reply_reaches_the_socket_in_one_write() {
    struct Writes(Vec<Vec<u8>>);
    impl Write for Writes {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.push(buf.to_vec());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let response = json!({"reports":[{"id":"t1","text":"done","tags":["a","b"]},{"id":"t2"}]});
    let mut writes = Writes(Vec::new());
    reply(&mut writes, &response).unwrap();
    assert_eq!(writes.0, [format!("{response}\n").into_bytes()]);
}

/// Esc ends a Claude turn without a Stop hook, so before Interrupt was heard the cook stayed busy
/// holding its ticket until someone released it.
#[test]
fn an_interrupted_turn_reports_its_ticket_interrupted_and_frees_the_cook() {
    let (_home, mut s) = active();
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Interrupt","prompt_id":"p1","source":"user","reason":"stop"}}), "test-event");
    assert_eq!(s.state.tickets[0].status, "interrupted");
    let text = &s.state.reports[0].text;
    assert!(
        text.contains("interrupted before it finished (stop)"),
        "{text}"
    );
    let a = &s.state.agents["eng"];
    assert!(!a.busy && a.active.is_none());
}

/// After Esc, Claude drops every ticket the mod submits until someone types at it, so the queue
/// waits behind one report instead of each ticket failing.
#[test]
fn a_stopped_cook_is_reported_once_and_its_queue_waits_until_it_takes_input() {
    let (_home, mut s) = active();
    let mailbox = idle_with_queued_ticket(&mut s);
    fs::write(mailbox.join("stopped"), "1000").unwrap();
    s.tick().unwrap();
    assert!(!mailbox.join("t1.json").exists());
    assert!(s.state.agents["eng"].blocked.as_ref().unwrap().id == "stopped");
    // A background task's turn clears the block, but the same stop is not reported again.
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"UserPromptSubmit","prompt_id":"wake","prompt":"task done"}}), "wake");
    s.state.agents.get_mut("eng").unwrap().busy = false;
    s.tick().unwrap();
    assert!(!mailbox.join("t1.json").exists());
    assert_eq!(s.state.reports.len(), 1);
    let (outcome, text) = (&s.state.reports[0].outcome, &s.state.reports[0].text);
    let resume = "`kitchen type eng ok --expect ❯`, then `kitchen press eng Enter --expect ok`";
    assert!(outcome == "blocked" && text.contains(resume), "{text}");
    fs::remove_file(mailbox.join("stopped")).unwrap();
    s.tick().unwrap();
    s.tick().unwrap();
    assert!(s.state.agents["eng"].blocked.is_none());
    assert!(mailbox.join("t1.json").exists());
}
/// After a login change Claude holds a cook on its account dialog, then its usage-limit menu, while
/// its turn still looks busy; a ticket submitted meanwhile can't reach the prompt.
#[test]
fn a_cook_held_by_a_claude_dialog_shows_blocked_and_its_queue_waits_until_it_closes() {
    let (_home, mut s) = active();
    let mailbox = idle_with_queued_ticket(&mut s);
    fs::write(mailbox.join("dialog"), "1000").unwrap();
    s.tick().unwrap();
    assert!(!mailbox.join("t1.json").exists());
    let status = s.command(&request(json!({"op":"status"}))).unwrap();
    assert_eq!(status["agents"][0]["state"], "blocked", "{status}");
    // A turn ending clears the block, and the next poll restores it without a second report.
    s.state.agents.get_mut("eng").unwrap().blocked = None;
    s.tick().unwrap();
    assert!(!mailbox.join("t1.json").exists());
    assert_eq!(s.state.reports.len(), 1);
    let (outcome, text) = (&s.state.reports[0].outcome, &s.state.reports[0].text);
    assert!(
        outcome == "blocked"
            && text.contains("kitchen peek eng")
            && text.contains("before pressing any key"),
        "{text}"
    );
    fs::remove_file(mailbox.join("dialog")).unwrap();
    s.tick().unwrap();
    s.tick().unwrap();
    assert!(s.state.agents["eng"].blocked.is_none());
    assert!(mailbox.join("t1.json").exists());
    // A later dialog is a new hold, reported again.
    fs::write(mailbox.join("dialog"), "2000").unwrap();
    s.tick().unwrap();
    assert_eq!(s.state.reports.len(), 2);
}
/// The report is what stops a second one for the same marker, so it outlives its retention while
/// the marker may still be there.
#[test]
fn a_stop_or_dialog_open_past_its_reports_retention_is_not_reported_again() {
    for hold in ["stopped", "dialog"] {
        let (_home, mut s) = active();
        let mailbox = idle_with_queued_ticket(&mut s);
        let now = crate::pause::now();
        let read_long_ago = |s: &mut Supervisor| {
            for r in &mut s.state.reports {
                r.acknowledged = true;
                r.received_at = Some(now - crate::state::RETENTION_SECS - 1);
            }
        };
        // An earlier hold, over by now, and then the one that stays open.
        for mark in ["1000", "2000"] {
            fs::write(mailbox.join(hold), mark).unwrap();
            s.tick().unwrap();
            fs::remove_file(mailbox.join(hold)).unwrap();
            s.tick().unwrap();
        }
        fs::write(mailbox.join(hold), "2000").unwrap();
        s.state.block(
            "eng",
            BlockKind::Startup,
            "start".into(),
            "did not start".into(),
        );
        assert_eq!(s.state.reports.len(), 3, "{hold}");
        read_long_ago(&mut s);
        s.prune_state(now).unwrap();
        s.tick().unwrap();
        // Then with the other block gone, when the hold shows again.
        s.state.agents.get_mut("eng").unwrap().blocked = None;
        s.tick().unwrap();
        let blocked = s.state.agents["eng"].blocked.as_ref();
        assert_eq!(blocked.map(|b| b.id.as_str()), Some(hold));
        let kept: Vec<_> = (s.state.reports.iter())
            .map(|r| (r.prompt.clone().unwrap(), r.acknowledged))
            .collect();
        assert_eq!(kept, [(format!("{hold}:2000"), true)]);
        // A cook that is gone has no marker left to report.
        s.state.agents.remove("eng");
        s.prune_state(now).unwrap();
        assert!(s.state.reports.is_empty(), "{hold}");
    }
}
/// A ticket held behind a dialog is older than the two minutes that make a stall, so the poll
/// between the dialog closing and the mod's next step reported a stall that wasn't one.
#[test]
fn time_behind_a_dialog_does_not_count_as_a_stall_or_a_lost_claim() {
    for held in ["t1.json", "t1.claimed"] {
        let (_home, mut s) = active();
        let mailbox = idle_with_queued_ticket(&mut s);
        s.tick().unwrap();
        fs::write(mailbox.join("dialog"), "1000").unwrap();
        if held == "t1.claimed" {
            fs::rename(mailbox.join("t1.json"), mailbox.join(held)).unwrap();
        }
        s.tick().unwrap();
        backdate(&mailbox.join(held), 300);
        s.tick().unwrap();
        assert_eq!(s.state.agents["eng"].blocked.as_ref().unwrap().id, "dialog");
        fs::remove_file(mailbox.join("dialog")).unwrap();
        s.tick().unwrap();
        s.tick().unwrap();
        assert_eq!(blocked_kind(&mut s), Value::Null, "{held}");
        assert_eq!(s.state.reports.len(), 1, "{held}");
        // From here it has two minutes again.
        backdate(&mailbox.join(held), 121);
        s.tick().unwrap();
        assert_ne!(blocked_kind(&mut s), Value::Null, "{held}");
    }
}
/// The Stop's marker follows the Stop by up to a second, and a ticket posted in between waits it out
/// in the mailbox. The poll between the Stop's end and the mod's next step told of a stall.
#[test]
fn time_behind_a_stop_does_not_count_as_a_stall_or_a_lost_claim() {
    // Claude's prompt hook lifts the block too, and a marker can go before a poll puts it back.
    for (held, prompted) in [
        ("t1.json", false),
        ("t1.claimed", false),
        ("t1.json", true),
        ("t1.claimed", true),
    ] {
        let (_home, mut s) = active();
        let mailbox = idle_with_queued_ticket(&mut s);
        s.tick().unwrap();
        assert!(mailbox.join("t1.json").exists());
        fs::write(mailbox.join("stopped"), "1000").unwrap();
        s.tick().unwrap();
        backdate(&mailbox.join("t1.json"), 300);
        s.tick().unwrap();
        assert_eq!(blocked_kind(&mut s), "stopped");
        if prompted {
            typed(&mut s, "UserPromptSubmit");
        }
        // The mod may claim it before the poll that sees the marker gone.
        fs::remove_file(mailbox.join("stopped")).unwrap();
        if held == "t1.claimed" {
            fs::rename(mailbox.join("t1.json"), mailbox.join(held)).unwrap();
        }
        s.tick().unwrap();
        s.tick().unwrap();
        let case = format!("{held}, prompted: {prompted}");
        assert_eq!(blocked_kind(&mut s), Value::Null, "{case}");
        assert_eq!(s.state.reports.len(), 1, "{case}");
        backdate(&mailbox.join(held), 121);
        s.tick().unwrap();
        assert_ne!(blocked_kind(&mut s), Value::Null, "{case}");
    }
}
/// A permission prompt in eng's running turn, as Claude's hook reports it.
fn ask_permission(s: &mut Supervisor) {
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"PermissionRequest","prompt_id":"p1","message":"Bash"}}), "permission");
}
/// Claude's reminder, some seconds into a prompt, that it still waits.
fn remind_permission(s: &mut Supervisor) {
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Notification","notification_type":"permission_prompt","prompt_id":"p1","message":"Bash"}}), "reminder");
}
fn blocked_id(s: &Supervisor) -> Option<&str> {
    let blocked = s.state.agents["eng"].blocked.as_ref();
    blocked.map(|b| b.id.as_str())
}
/// Kitchen isn't told when a permission prompt is answered, so its block outlives the answer and
/// hid a dialog that opened later in the same turn: nobody was told what really held the cook.
#[test]
fn a_dialog_takes_over_from_a_permission_prompt_which_shows_again_once_it_closes() {
    let (_home, mut s) = active();
    let mailbox = s.home.join("agents/main-session/mailbox");
    fs::create_dir_all(&mailbox).unwrap();
    ask_permission(&mut s);
    let asked = s.state.agents["eng"].blocked.clone().unwrap();
    fs::write(mailbox.join("dialog"), "1000").unwrap();
    s.tick().unwrap();
    assert_eq!(blocked_id(&s), Some("dialog"));
    assert_eq!(s.state.reports.len(), 2);
    assert!(s.state.reports[1].text.contains("before pressing any key"));
    // Read back from disk, as after a supervisor restart, the prompt behind it is still known.
    let saved = fs::read(s.home.join("state.json")).unwrap();
    s.state = serde_json::from_slice(&saved).unwrap();
    // It may still wait for an answer, so the cook must not read as busy.
    fs::remove_file(mailbox.join("dialog")).unwrap();
    s.tick().unwrap();
    let back = s.state.agents["eng"].blocked.clone().unwrap();
    assert_eq!((back.reason, back.since), (asked.reason, asked.since));
    assert_eq!(s.state.reports.len(), 2);
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p1","last_assistant_message":"finished"}}), "end");
    s.tick().unwrap();
    assert_eq!(blocked_id(&s), None);
}
/// The mod takes a dialog's marker away up to a second after it closes, so a prompt that follows
/// at once arrives while the dialog still shows. It was dropped, and the cook then read as busy.
#[test]
fn a_permission_prompt_during_a_dialog_is_reported_and_shows_once_the_dialog_closes() {
    let (_home, mut s) = active();
    let mailbox = s.home.join("agents/main-session/mailbox");
    fs::create_dir_all(&mailbox).unwrap();
    fs::write(mailbox.join("dialog"), "1000").unwrap();
    s.tick().unwrap();
    // Claude raises a hook and a notification for the one prompt.
    ask_permission(&mut s);
    remind_permission(&mut s);
    s.tick().unwrap();
    assert_eq!(blocked_id(&s), Some("dialog"));
    assert_eq!(s.state.reports.len(), 2);
    assert!(s.state.reports[1].text.contains("needs approval"));
    fs::remove_file(mailbox.join("dialog")).unwrap();
    s.tick().unwrap();
    assert_eq!(blocked_id(&s), Some("p1"));
    assert_eq!(s.state.reports.len(), 2);
}
/// Kitchen isn't told when a prompt is answered, so the first one's block hid every later prompt of
/// the turn: the cook waited on it, and whoever answered the first took the cook to be working.
#[test]
fn each_permission_prompt_of_a_turn_is_reported_and_its_reminder_is_not() {
    for dialog in [false, true] {
        let (_home, mut s) = active();
        let mailbox = s.home.join("agents/main-session/mailbox");
        fs::create_dir_all(&mailbox).unwrap();
        if dialog {
            fs::write(mailbox.join("dialog"), "1000").unwrap();
            s.tick().unwrap();
        }
        for asked in 1..=2 {
            ask_permission(&mut s);
            remind_permission(&mut s);
            s.tick().unwrap();
            let told = reports_saying(&s, "needs approval");
            assert_eq!(told, asked, "behind a dialog: {dialog}");
        }
        let shown = if dialog { "dialog" } else { "p1" };
        assert_eq!(blocked_id(&s), Some(shown));
    }
}
/// Names the tool a prompt asks for: Claude's `PermissionRequest` carries no message, and a turn can
/// raise several.
#[test]
fn a_permission_report_names_the_tool() {
    let (_home, mut s) = active();
    for tool in ["Bash", "WebFetch"] {
        s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"PermissionRequest","prompt_id":"p1","tool_name":tool}}), tool);
        assert_eq!(reports_saying(&s, &format!("needs approval: {tool}\n")), 1);
    }
}
/// Release forgets the turn's prompt, so a permission prompt it raised afterwards was dropped: the
/// cook waited for an answer with nobody told.
#[test]
fn a_released_turns_permission_prompt_is_reported_and_blocks_until_that_turn_ends() {
    // A failure can come without its turn's id.
    for (end, id) in [
        ("Stop", Some("p1")),
        ("StopFailure", Some("p1")),
        ("StopFailure", None),
        ("Interrupt", Some("p1")),
    ] {
        for dialog in [false, true] {
            let case = format!("{end} {id:?}, behind a dialog: {dialog}");
            let (_home, mut s) = active();
            let mailbox = s.home.join("agents/main-session/mailbox");
            s.command(&request(json!({"op":"release","name":"eng"})))
                .unwrap();
            ask_permission(&mut s);
            remind_permission(&mut s);
            assert_eq!(reports_saying(&s, "needs approval"), 1, "{case}");
            assert_eq!(blocked_id(&s), Some("p1"), "{case}");
            if dialog {
                fs::write(mailbox.join("dialog"), "1000").unwrap();
                s.tick().unwrap();
                assert_eq!(blocked_id(&s), Some("dialog"), "{case}");
                fs::remove_file(mailbox.join("dialog")).unwrap();
            }
            s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":end,"prompt_id":id,"last_assistant_message":"finished"}}), "end");
            s.tick().unwrap();
            assert_eq!(blocked_id(&s), None, "{case}");
            // One it left behind asks once more: no end is coming to lift a block.
            ask_permission(&mut s);
            assert_eq!(reports_saying(&s, "needs approval"), 2, "{case}");
            assert_eq!(blocked_id(&s), None, "{case}");
        }
    }
}
/// The released turn's end lifts its own prompt only: not a newer turn's, as a Codex cook can have,
/// nor a block of another kind.
#[test]
fn a_released_turns_end_leaves_other_blocks() {
    for newer in [Some("p2"), None] {
        let (_home, mut s) = active();
        s.command(&request(json!({"op":"release","name":"eng"})))
            .unwrap();
        s.state.agents.get_mut("eng").unwrap().prompt = newer.map(String::from);
        let kind = if newer.is_some() {
            BlockKind::Approval
        } else {
            BlockKind::Startup
        };
        s.state.block("eng", kind, "other".into(), "waits".into());
        s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p1","last_assistant_message":"finished"}}), "end");
        assert_eq!(reports_saying(&s, "finished"), 1);
        assert_eq!(blocked_id(&s), Some("other"), "newer: {newer:?}");
    }
}
/// Work a turn left in the background can ask after the turn ended. A block would have no turn whose
/// end lifts it, and would hold the queue for good.
#[test]
fn a_permission_prompt_from_a_turn_that_is_over_is_reported_without_a_block() {
    for newer in [false, true] {
        let (_home, mut s) = active();
        s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p1","last_assistant_message":"finished"}}), "end");
        if newer {
            typed(&mut s, "UserPromptSubmit");
        }
        for asked in 1..=2 {
            ask_permission(&mut s);
            remind_permission(&mut s);
            s.tick().unwrap();
            assert_eq!(
                reports_saying(&s, "needs approval"),
                asked,
                "newer: {newer}"
            );
            assert_eq!(blocked_id(&s), None, "newer: {newer}");
        }
    }
    let (_home, mut s) = active();
    let mut sous = s.state.agents.remove("eng").unwrap();
    sous.name = "sous".into();
    (sous.prompt, sous.busy) = (None, false);
    s.state.agents.insert("sous".into(), sous);
    ask_permission(&mut s);
    assert_eq!(s.state.reports.len(), 0, "the sous isn't told of its own");
}
/// A prompt the turn has outlived must not come back with the dialog's close.
#[test]
fn a_permission_prompt_behind_a_dialog_ends_with_its_turn() {
    let (_home, mut s) = active();
    let mailbox = s.home.join("agents/main-session/mailbox");
    fs::create_dir_all(&mailbox).unwrap();
    ask_permission(&mut s);
    fs::write(mailbox.join("dialog"), "1000").unwrap();
    s.tick().unwrap();
    s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Stop","prompt_id":"p1","last_assistant_message":"finished"}}), "end");
    s.tick().unwrap();
    assert_eq!(blocked_id(&s), Some("dialog"));
    fs::remove_file(mailbox.join("dialog")).unwrap();
    s.tick().unwrap();
    assert_eq!(blocked_id(&s), None);
}
/// A Stop's report says to type at the cook and press Enter, which could answer a dialog, so the
/// dialog shows while both hold the cook. Ticket t1 goes out only once both have ended.
#[test]
fn a_dialog_shows_over_a_stop_and_the_queue_waits_until_both_end() {
    for (first, second) in [("stopped", "dialog"), ("dialog", "stopped")] {
        for ends_first in ["stopped", "dialog"] {
            let case = format!("{first} first, {ends_first} ends first");
            let (_home, mut s) = active();
            let mailbox = idle_with_queued_ticket(&mut s);
            fs::write(mailbox.join(first), "1000").unwrap();
            s.tick().unwrap();
            assert_eq!(blocked_id(&s), Some(first), "{case}");
            fs::write(mailbox.join(second), "2000").unwrap();
            s.tick().unwrap();
            assert_eq!(blocked_id(&s), Some("dialog"), "{case}");
            // While the dialog is open nobody is newly told to type and press Enter.
            let told = if first == "stopped" { 2 } else { 1 };
            assert_eq!(s.state.reports.len(), told, "{case}");
            fs::remove_file(mailbox.join(ends_first)).unwrap();
            s.tick().unwrap();
            let last = if ends_first == "stopped" {
                "dialog"
            } else {
                "stopped"
            };
            assert_eq!(blocked_id(&s), Some(last), "{case}");
            assert!(!mailbox.join("t1.json").exists(), "{case}");
            // Each hold is reported once; a Stop that ended behind the dialog needs no report.
            let told = if (first, ends_first) == ("dialog", "stopped") {
                1
            } else {
                2
            };
            assert_eq!(s.state.reports.len(), told, "{case}");
            fs::remove_file(mailbox.join(last)).unwrap();
            s.tick().unwrap();
            assert_eq!(blocked_id(&s), None, "{case}");
            assert!(mailbox.join("t1.json").exists(), "{case}");
        }
    }
}
/// The supervisor polls many times a second and saves the whole state whenever a poll has news.
#[test]
fn a_dialog_with_another_block_behind_it_is_not_saved_again_on_every_poll() {
    for behind in ["stopped", "permission"] {
        let (_home, mut s) = active();
        let mailbox = s.home.join("agents/main-session/mailbox");
        fs::create_dir_all(&mailbox).unwrap();
        if behind == "stopped" {
            fs::write(mailbox.join("stopped"), "1000").unwrap();
        } else {
            ask_permission(&mut s);
        }
        s.tick().unwrap();
        fs::write(mailbox.join("dialog"), "2000").unwrap();
        s.tick().unwrap();
        let saved = s.home.join("state.json");
        fs::remove_file(&saved).unwrap();
        s.tick().unwrap();
        assert!(!saved.exists(), "{behind}");
    }
}
/// A ticket with no outcome for two minutes blocks its cook; a dialog that opens after that is
/// what someone must answer, and once it closes the ticket has its two minutes again.
#[test]
fn a_dialog_takes_over_from_an_unconfirmed_ticket() {
    let (_home, mut s, mailbox) = claimed_ticket("eng");
    backdate(&mailbox.join("t1.claimed"), 121);
    s.tick().unwrap();
    assert_eq!(blocked_kind(&mut s), "unconfirmed");
    fs::write(mailbox.join("dialog"), "1000").unwrap();
    s.tick().unwrap();
    assert_eq!(blocked_id(&s), Some("dialog"));
    fs::remove_file(mailbox.join("dialog")).unwrap();
    s.tick().unwrap();
    assert_eq!(blocked_id(&s), None);
    backdate(&mailbox.join("t1.claimed"), 121);
    s.tick().unwrap();
    assert_eq!(blocked_kind(&mut s), "unconfirmed");
}
/// A stall is reported as a cook to restart; a dialog in front of it is what someone must answer.
#[test]
fn a_dialog_during_a_stall_takes_over_until_it_closes() {
    let (_home, mut s, mailbox) = stalled();
    fs::write(mailbox.join("dialog"), "1000").unwrap();
    s.tick().unwrap();
    assert_eq!(s.state.agents["eng"].blocked.as_ref().unwrap().id, "dialog");
    assert_eq!(s.state.reports.len(), 2);
}
fn reports_saying(s: &Supervisor, words: &str) -> usize {
    let reports = s.state.reports.iter();
    reports.filter(|r| r.text.contains(words)).count()
}
/// A cook held by the usage-limit menu is one the sous moves to another account. When the move
/// failed behind that dialog, or behind any other block, nobody was told, and the cook later read
/// as free on its old account.
#[test]
fn a_restart_that_fails_is_reported_and_shown_whatever_already_blocks_the_cook() {
    for before in ["dialog", "stopped", "startup"] {
        for failure in [
            "logged out",
            "transcript is missing",
            "no longer exists",
            "did not exit",
        ] {
            let case = format!("{failure} behind {before}");
            let (_home, mut s, pid) = slow_relaunch(if failure == "logged out" {
                || Err(anyhow::anyhow!("logged out"))
            } else {
                || Ok(())
            });
            let mailbox = s.home.join("agents/main-session/mailbox");
            fs::create_dir_all(&mailbox).unwrap();
            if before == "startup" {
                // An earlier restart that failed.
                let why = "an earlier failure".into();
                s.state
                    .block("eng", BlockKind::Startup, "startup".into(), why);
            } else {
                fs::write(mailbox.join(before), "1000").unwrap();
            }
            s.drain_events().unwrap();
            assert_eq!(blocked_id(&s), Some(before), "{case}");
            let a = s.state.agents.get_mut("eng").unwrap();
            (a.account, a.moving) = (None, true);
            if failure == "transcript is missing" {
                a.transcript = None;
            }
            if failure == "no longer exists" {
                fs::remove_dir(&a.cwd).unwrap();
                // Looked for again on every tick, but told once.
                relaunch(&mut s);
            }
            relaunch(&mut s);
            if failure == "did not exit" {
                let waiting = s.relaunch.as_mut().expect("waits for its old Claude");
                waiting.since -= Duration::from_secs(13);
                relaunch(&mut s);
            }
            platform::kill(pid);
            // The dialog or Stop still holds the cook, and must not hide the failure again.
            s.drain_events().unwrap();
            s.drain_events().unwrap();
            assert_eq!(blocked_kind(&mut s), "startup", "{case}");
            let status = s.command(&request(json!({"op":"status"}))).unwrap();
            let reason = status["agents"][0]["blocked"]["reason"].as_str().unwrap();
            assert!(reason.contains(failure), "{case}: {reason}");
            assert_eq!(reports_saying(&s, failure), 1, "{case}");
            if before != "startup" {
                // Nor may its end make the cook read as free.
                fs::remove_file(mailbox.join(before)).unwrap();
                s.drain_events().unwrap();
                assert_eq!(blocked_kind(&mut s), "startup", "{case}");
            }
        }
    }
}
/// Claude tells kitchen when its session ends, and a ticket held behind a dialog or a Stop was never
/// posted to it. The exit then went unreported: the queue still seemed to wait for the dialog.
#[test]
fn a_cook_that_exits_while_its_queue_is_held_is_reported_once() {
    // The last closes its dialog in the moment it exits, as quitting from one may.
    for (hold, closes) in [("dialog", false), ("stopped", false), ("dialog", true)] {
        let (_home, mut s) = active();
        let mailbox = idle_with_queued_ticket(&mut s);
        let mut claude = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let process = platform::Process::capture(claude.id()).unwrap();
        s.state.agents.get_mut("eng").unwrap().handle = Handle::Terminal(process);
        fs::write(mailbox.join(hold), "1000").unwrap();
        s.tick().unwrap();
        assert_eq!(reports_saying(&s, "Claude exited"), 0, "{hold}");
        claude.kill().unwrap();
        claude.wait().unwrap();
        if closes {
            fs::remove_file(mailbox.join(hold)).unwrap();
        }
        s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"SessionEnd"}}), "end");
        for _check in 0..3 {
            s.last_liveness = None;
            s.tick().unwrap();
        }
        assert_eq!(reports_saying(&s, "1 queued ticket(s) wait"), 1, "{hold}");
        assert_eq!(blocked_id(&s), None, "{hold}");
        assert_eq!(s.state.tickets[0].status, "queued", "{hold}");
        // Nothing is left to save on later checks.
        let saved = s.home.join("state.json");
        fs::remove_file(&saved).unwrap();
        s.last_liveness = None;
        s.tick().unwrap();
        assert!(!saved.exists(), "{hold}");
    }
}
/// A process that has exited. It is ended only once its start time is read, which an exited one no longer has.
fn ended_process() -> platform::Process {
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let process = platform::Process::capture(child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    process
}
/// A Mac's restart ends every cook at once, and the sous took each report minutes after `kitchen
/// open --resume` had brought that cook back, so each looked like a new failure to check.
#[test]
fn an_exit_a_resume_has_fixed_is_not_told_to_the_sous() {
    // Whether the sous was sent the report before the cook was back, and had begun to read it.
    for (sent, claimed) in [(false, false), (true, false), (true, true)] {
        let case = format!("sent {sent}, claimed {claimed}");
        let (_home, mut s) = active();
        let cook_box = idle_with_queued_ticket(&mut s);
        fs::create_dir_all(&cook_box).unwrap();
        fs::write(cook_box.join("ready"), "").unwrap();
        let mut sous = s.state.agents["eng"].clone();
        (sous.name, sous.role) = ("sous".into(), "sous".into());
        (sous.execution, sous.ready) = ("sous-session".into(), sent);
        s.state.agents.insert("sous".into(), sous);
        let sous_box = s.home.join("agents/sous-session/mailbox");
        fs::create_dir_all(&sous_box).unwrap();
        fs::write(sous_box.join("ready"), "").unwrap();
        s.state.agents.get_mut("eng").unwrap().handle = Handle::Terminal(ended_process());
        s.last_liveness = None;
        s.tick().unwrap();
        assert_eq!(reports_saying(&s, "Claude exited"), 1, "{case}");
        let key = format!(
            "report-{}-{}",
            s.state.reports[0].id,
            s.state.agents["sous"].conversation()
        );
        let post = sous_box.join(format!("{key}.json"));
        assert_eq!(post.exists(), sent, "{case}");
        if claimed {
            fs::rename(&post, sous_box.join(format!("{key}.claimed"))).unwrap();
        }
        // The old session's own check-in, read late, brings nothing back.
        s.state.check_in("eng");
        s.last_liveness = Some(std::time::Instant::now());
        s.tick().unwrap();
        assert!(!s.state.reports[0].acknowledged, "{case}");
        s.state.agents.get_mut("eng").unwrap().ready = false;
        // Started again, but not back until it checks in: this start may fail too.
        let running = platform::Process::capture(std::process::id()).unwrap();
        let a = s.state.agents.get_mut("eng").unwrap();
        (a.execution, a.handle) = ("second-session".into(), Handle::Terminal(running));
        a.startup_deadline = Some(crate::pause::now() + 30);
        s.tick().unwrap();
        assert!(!s.state.reports[0].acknowledged, "{case}");
        assert_eq!(post.exists(), sent && !claimed, "{case}");
        s.state.check_in("eng");
        s.state.agents.get_mut("sous").unwrap().ready = true;
        s.tick().unwrap();
        assert!(!post.exists(), "{case}");
        assert_eq!(s.state.reports[0].acknowledged, !claimed, "{case}");
        if claimed {
            // Claude refused it after all, which is still taken in: the sous isn't left busy.
            let a = s.state.agents.get_mut("sous").unwrap();
            (a.busy, a.prompt) = (true, Some("p2".into()));
            fs::write(sous_box.join(format!("{key}.not_submitted")), "no").unwrap();
            s.tick().unwrap();
            assert!(!s.state.agents["sous"].busy, "{case}");
        }
        // Its next exit is news again.
        let a = s.state.agents.get_mut("eng").unwrap();
        a.handle = Handle::Terminal(ended_process());
        s.last_liveness = None;
        s.tick().unwrap();
        assert_eq!(s.state.reports.len(), 2, "{case}");
        assert!(!s.state.reports[1].acknowledged, "{case}");
    }
}
/// A move stops the cook's Claude itself and starts it again, so that exit is no news.
#[test]
fn a_cook_kitchen_is_restarting_is_not_reported_as_exited() {
    let (_home, mut s, pid) = slow_relaunch(|| Ok(()));
    let mailbox = s.home.join("agents/main-session/mailbox");
    fs::create_dir_all(&mailbox).unwrap();
    fs::write(mailbox.join("ready"), "test").unwrap();
    s.state.tickets[0].status = "queued".into();
    s.state.agents.get_mut("eng").unwrap().moving = true;
    relaunch(&mut s);
    // Gone by the time of the liveness check, just after the relaunch saw it still running.
    let running = platform::Process::capture(std::process::id()).unwrap();
    s.relaunch.as_mut().unwrap().process = Some(running);
    let mut gone = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let process = platform::Process::capture(gone.id()).unwrap();
    s.state.agents.get_mut("eng").unwrap().handle = Handle::Terminal(process);
    gone.kill().unwrap();
    gone.wait().unwrap();
    s.last_liveness = None;
    s.tick().unwrap();
    assert!(s.relaunch.is_some());
    assert_eq!(reports_saying(&s, "Claude exited"), 0);
    assert!(mailbox.exists());
    platform::kill(pid);
}
/// With nothing queued, a cook whose new Claude quit at once (a bad login, say) was missing from every
/// report, and whoever restarted or moved it took it to be back.
#[test]
fn a_cook_that_exits_before_it_checks_in_is_reported_once() {
    let (_home, mut s) = active();
    let mailbox = idle_with_queued_ticket(&mut s);
    fs::remove_file(mailbox.join("ready")).unwrap();
    s.state.tickets.clear();
    let mut claude = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let process = platform::Process::capture(claude.id()).unwrap();
    let a = s.state.agents.get_mut("eng").unwrap();
    a.handle = Handle::Terminal(process);
    (a.ready, a.startup_deadline) = (false, Some(crate::pause::now() + 30));
    s.last_liveness = None;
    s.tick().unwrap();
    assert_eq!(s.state.reports.len(), 0);
    claude.kill().unwrap();
    claude.wait().unwrap();
    for _check in 0..3 {
        s.last_liveness = None;
        s.tick().unwrap();
    }
    assert_eq!(reports_saying(&s, "kitchen open --resume restarts it"), 1);
    assert_eq!(s.state.reports.len(), 1);
}
/// Kitchen stopped the cook itself, and only the supervisor that did so knew to start it again: one
/// that took over in between, as an update has it do, left the cook down with nobody told.
#[test]
fn a_restart_cut_short_by_a_new_supervisor_is_finished_or_reported() {
    for resumable in [true, false] {
        let (home, mut s, pid) = slow_relaunch(|| Ok(()));
        s.state.tickets.clear();
        let a = s.state.agents.get_mut("eng").unwrap();
        (a.moving, a.ready) = (true, true);
        a.paused = Some("the old account's limit".into());
        relaunch(&mut s);
        assert!(s.relaunch.as_ref().is_some_and(|r| r.login.is_none()));
        platform::kill(pid);
        drop(s);
        let none = std::process::Command::new("true").spawn().unwrap();
        let mut s = Supervisor::new(home.path().into(), Box::new(SlowExit(none, false))).unwrap();
        // The check before the stop went with the old supervisor, so this one makes its own.
        s.login = || Ok(());
        s.open_mailboxes().unwrap();
        // Without kitchen's launch files the new Claude can't start.
        if resumable {
            claude::install(&s.home, &std::env::current_exe().unwrap()).unwrap();
        }
        let started = std::time::Instant::now();
        while s.state.agents["eng"].restarting && started.elapsed() < Duration::from_secs(20) {
            s.last_liveness = None;
            s.tick().unwrap();
        }
        s.last_liveness = None;
        s.tick().unwrap();
        let a = &s.state.agents["eng"];
        assert_eq!(reports_saying(&s, "Claude exited"), 0);
        if resumable {
            assert_ne!(a.execution, "main-session", "{:?}", a.blocked);
            assert!(a.blocked.is_none() && a.paused.is_none() && !a.moving);
            assert_eq!(s.state.reports.len(), 0);
        } else {
            assert_eq!(blocked_id(&s), Some("startup"));
            assert_eq!(s.state.reports.len(), 1);
        }
    }
}
/// A close that can't see the old Claude exit keeps the cook's record, and the supervisor a later
/// `kitchen open` starts took it for a restart to finish.
#[test]
fn a_close_during_a_restart_leaves_nothing_to_restart() {
    let (home, mut s, pid) = slow_relaunch(|| Ok(()));
    s.state.tickets.clear();
    s.state.agents.get_mut("eng").unwrap().moving = true;
    relaunch(&mut s);
    assert!(s.state.agents["eng"].restarting);
    let closed = s.command(&request(json!({"op":"close"}))).unwrap();
    assert_eq!(closed["stopped"], false, "{closed}");
    platform::kill(pid);
    drop(s);
    let none = std::process::Command::new("true").spawn().unwrap();
    let mut s = Supervisor::new(home.path().into(), Box::new(SlowExit(none, false))).unwrap();
    s.open_mailboxes().unwrap();
    claude::install(&s.home, &std::env::current_exe().unwrap()).unwrap();
    for _check in 0..20 {
        s.last_liveness = None;
        s.tick().unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    let a = &s.state.agents["eng"];
    assert_eq!(a.execution, "main-session", "nothing was started");
    assert!(!a.restarting);
}
/// A supervisor that dies as it stops the old Claude leaves it either running or marked as stopped.
#[test]
fn a_restart_is_saved_before_the_old_claude_is_stopped() {
    struct Checks(PathBuf, SlowExit);
    impl Host for Checks {
        fn process(&self, h: &str) -> Option<platform::Process> {
            self.1.process(h)
        }
        fn start(&mut self, launch: &crate::session::Launch) -> Result<String> {
            self.1.start(launch)
        }
        fn alive(&mut self, h: &str) -> bool {
            self.1.alive(h)
        }
        fn stop(&mut self, _: &str) -> Result<()> {
            assert!(load(&self.0)?.agents["eng"].restarting);
            bail!("the pane can't be closed")
        }
        fn view(&self, h: &str) -> String {
            self.1.view(h)
        }
        fn close(&mut self) -> Result<()> {
            Ok(())
        }
    }
    let (home, mut s, pid) = slow_relaunch(|| Ok(()));
    let claude = std::process::Command::new("sleep").arg("30").spawn();
    let claude = claude.unwrap();
    let running = claude.id();
    s.host = Box::new(Checks(home.path().into(), SlowExit(claude, false)));
    relaunch(&mut s);
    assert_eq!(reports_saying(&s, "the pane can't be closed"), 1);
    let saved = &load(home.path()).unwrap().agents["eng"];
    assert!(!saved.restarting);
    assert!(
        matches!(saved.handle, Handle::Hosted(_)),
        "it still runs where it was"
    );
    platform::kill(pid);
    platform::kill(running);
}
/// Behind a failed restart a dialog waits its turn, since the failure is what someone must act on;
/// it is reported once that is dealt with.
#[test]
fn a_dialog_that_opens_after_a_failed_restart_is_reported_once_the_cook_is_released() {
    let (_home, mut s) = active();
    let mailbox = idle_with_queued_ticket(&mut s);
    let why = "the restart failed".into();
    s.state
        .block("eng", BlockKind::Startup, "startup".into(), why);
    fs::write(mailbox.join("dialog"), "1000").unwrap();
    s.tick().unwrap();
    assert_eq!(blocked_kind(&mut s), "startup");
    s.command(&request(json!({"op":"release","name":"eng"})))
        .unwrap();
    s.tick().unwrap();
    assert_eq!(blocked_id(&s), Some("dialog"));
    assert_eq!(reports_saying(&s, "held by a Claude dialog"), 1);
    assert!(!mailbox.join("t1.json").exists());
}
/// A background task's turn runs while a Stop still holds the queue, a turn from before kitchen's
/// update runs behind a startup block, and someone may type at a cook whose ticket had no outcome.
/// A permission prompt in such a turn was dropped, so the turn waited with nobody told.
#[test]
fn a_permission_prompt_takes_over_from_any_other_block_and_that_returns_after_the_turn() {
    for before in ["stopped", "startup", "unconfirmed"] {
        let (_home, mut s, mailbox) = claimed_ticket("eng");
        match before {
            "stopped" => fs::write(mailbox.join("stopped"), "1000").unwrap(),
            "unconfirmed" => backdate(&mailbox.join("t1.claimed"), 121),
            _ => {}
        }
        typed(&mut s, "UserPromptSubmit");
        if before == "startup" {
            let why = "still in a turn it began before the update".into();
            s.state
                .block("eng", BlockKind::Startup, "startup".into(), why);
        }
        s.tick().unwrap();
        assert_eq!(blocked_kind(&mut s), before);
        typed(&mut s, "PermissionRequest");
        s.hook(&json!({"execution":"main-session","payload":{"session_id":"main-session","hook_event_name":"Notification","notification_type":"permission_prompt","prompt_id":"typed"}}), "reminder");
        s.tick().unwrap();
        assert_eq!(blocked_kind(&mut s), "approval", "{before}");
        assert_eq!(reports_saying(&s, "needs approval"), 1, "{before}");
        typed(&mut s, "Stop");
        s.tick().unwrap();
        let after = blocked_kind(&mut s);
        if before == "startup" {
            assert_eq!(after, Value::Null);
        } else {
            assert_eq!(after, before);
        }
    }
}
/// A Stop behind another block is reported at once, and the state isn't saved again on every poll
/// while it stays there.
#[test]
fn a_stop_behind_another_block_is_reported_once_and_shows_when_that_ends() {
    for before in ["approval", "startup", "unconfirmed"] {
        let (_home, mut s, mailbox) = claimed_ticket("eng");
        typed(&mut s, "UserPromptSubmit");
        match before {
            "approval" => typed(&mut s, "PermissionRequest"),
            "unconfirmed" => backdate(&mailbox.join("t1.claimed"), 121),
            _ => {
                let why = "the restart failed".into();
                s.state
                    .block("eng", BlockKind::Startup, "startup".into(), why);
            }
        }
        s.tick().unwrap();
        assert_eq!(blocked_kind(&mut s), before);
        fs::write(mailbox.join("stopped"), "1000").unwrap();
        s.tick().unwrap();
        assert_eq!(blocked_kind(&mut s), before);
        assert_eq!(reports_saying(&s, "was stopped (Esc"), 1, "{before}");
        let saved = s.home.join("state.json");
        fs::remove_file(&saved).unwrap();
        s.tick().unwrap();
        assert!(!saved.exists(), "{before}");
        typed(&mut s, "Stop");
        s.tick().unwrap();
        assert_eq!(blocked_kind(&mut s), "stopped", "{before}");
        assert_eq!(reports_saying(&s, "was stopped (Esc"), 1, "{before}");
    }
}
/// A ticket's two minutes can run out behind another block; it is reported once that ends.
#[test]
fn a_stall_or_a_lost_outcome_behind_a_stop_or_a_permission_prompt_is_reported_after_it() {
    for (held, kind) in [("t1.json", "unclaimed"), ("t1.claimed", "unconfirmed")] {
        for before in ["stopped", "approval"] {
            let case = format!("{kind} behind {before}");
            let (_home, mut s, mailbox) = claimed_ticket("eng");
            if held == "t1.json" {
                fs::rename(mailbox.join("t1.claimed"), mailbox.join(held)).unwrap();
            }
            if before == "stopped" {
                fs::write(mailbox.join("stopped"), "1000").unwrap();
            } else {
                typed(&mut s, "UserPromptSubmit");
                typed(&mut s, "PermissionRequest");
            }
            s.tick().unwrap();
            backdate(&mailbox.join(held), 121);
            s.tick().unwrap();
            assert_eq!(blocked_kind(&mut s), before, "{case}");
            assert_eq!(s.state.reports.len(), 1, "{case}");
            if before == "stopped" {
                fs::remove_file(mailbox.join("stopped")).unwrap();
                s.tick().unwrap();
                // The wait starts again when a Stop ends.
                backdate(&mailbox.join(held), 121);
            } else {
                typed(&mut s, "Stop");
            }
            s.tick().unwrap();
            s.tick().unwrap();
            assert_eq!(blocked_kind(&mut s), kind, "{case}");
            assert_eq!(reports_saying(&s, "two minutes"), 1, "{case}");
        }
    }
}
/// eng as an idle cook on the delivery mod, running on `from`, and a kitchen.json with both accounts.
fn movable(from: Option<&str>, login: fn() -> Result<()>) -> (TestHome, Supervisor, u32) {
    let (home, mut s, pid) = slow_relaunch(login);
    let mailbox = s.home.join("agents/main-session/mailbox");
    fs::create_dir_all(&mailbox).unwrap();
    fs::write(mailbox.join("ready"), "test").unwrap();
    let accounts = json!({"accounts": {"old": {"launcher": ["/usr/bin/env"]}, "new": {"launcher": ["/usr/bin/env"]}}});
    let global = home.root.path().join("kitchen.json");
    fs::write(&global, accounts.to_string()).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&global, fs::Permissions::from_mode(0o600)).unwrap();
    s.state.agents.get_mut("eng").unwrap().account = from.map(Into::into);
    (home, s, pid)
}
fn move_to(s: &mut Supervisor, account: Option<&str>) -> Result<Value> {
    s.command(&request(
        json!({"op":"move","name":"eng","account":account}),
    ))
}
/// A failed move left status naming an account the cook wasn't on, refused the same move as done
/// already, and told the sous about a restart on the delivery mod.
#[test]
fn a_move_that_fails_before_the_stop_leaves_the_cook_on_its_account_and_can_be_tried_again() {
    let to_own = (Some("old"), None, "to your own login");
    let to_new = (None, Some("new"), "to new");
    for (failure, (from, to, named)) in [
        ("logged out", to_own),
        ("transcript is missing", to_own),
        ("transcript is missing", to_new),
        ("no longer exists", to_own),
        ("no longer exists", to_new),
    ] {
        let case = format!("{failure} {named}");
        let (_home, mut s, pid) = movable(from, || Ok(()));
        move_to(&mut s, to).unwrap();
        let (transcript, cwd) = {
            let a = &s.state.agents["eng"];
            (a.transcript.clone().unwrap(), a.cwd.clone())
        };
        match failure {
            "logged out" => s.login = || Err(anyhow::anyhow!("logged out")),
            "transcript is missing" => fs::remove_file(&transcript).unwrap(),
            _ => fs::remove_dir(&cwd).unwrap(),
        }
        relaunch(&mut s);
        relaunch(&mut s);
        assert!(s.relaunch.is_none() && s.host.alive("pane"), "{case}");
        let a = &s.state.agents["eng"];
        assert_eq!(a.account.as_deref(), from, "{case}");
        assert!(!a.moving && !a.carry && a.moving_from.is_none(), "{case}");
        let status = s.command(&request(json!({"op":"status"}))).unwrap();
        let row = &status["agents"][0];
        assert_eq!(row["account"].as_str(), from, "{case}");
        let reason = row["blocked"]["reason"].as_str().unwrap();
        let says = format!("eng could not be moved {named}: ");
        assert!(
            reason.starts_with(&says) && reason.contains(failure),
            "{reason}"
        );
        assert!(!reason.contains("delivery mod"), "{reason}");
        assert_eq!(reports_saying(&s, &says), 1, "{case}");

        // The same move goes through once the cause is gone, and is told as the first was.
        s.login = || Ok(());
        fs::write(&transcript, "").unwrap();
        fs::create_dir_all(&cwd).unwrap();
        move_to(&mut s, to).unwrap();
        relaunch(&mut s);
        assert!(!s.host.alive("pane"), "{case}: stopped, to start again");
        assert_eq!(s.state.agents["eng"].account.as_deref(), to, "{case}");
        assert_eq!(reports_saying(&s, "eng moves from"), 2, "{case}");
        platform::kill(pid);
    }
}
/// Only a launcher that has Claude read the folder the conversation is copied to may stop the cook.
#[test]
fn a_move_runs_its_launcher_before_the_stop_and_goes_on_only_with_a_matching_config_folder() {
    let sh = |script: &str| json!(["/bin/sh", "-c", script, "sh"]);
    let refusals = [
        (sh("exit 3"), "didn't run the command it was given"),
        (
            json!(["/no/such/launcher"]),
            "didn't run the command it was given",
        ),
        (
            sh("unset CLAUDE_CONFIG_DIR; exec \"$@\""),
            "Set config_dir to ",
        ),
        (
            sh("CLAUDE_CONFIG_DIR= exec \"$@\""),
            "didn't run the command it was given",
        ),
        // What it prints may be a credential, so it is never taken for the folder.
        (sh("echo sk-secret"), "didn't run the command it was given"),
        (sh("echo signed in; exec \"$@\""), ""),
    ];
    for (launcher, refusal) in refusals {
        let (home, mut s, pid) = movable(None, || Ok(()));
        let accounts = json!({"accounts": {"new": {"launcher": launcher}}});
        fs::write(home.root.path().join("kitchen.json"), accounts.to_string()).unwrap();
        move_to(&mut s, Some("new")).unwrap();
        relaunch(&mut s);
        let a = &s.state.agents["eng"];
        if refusal.is_empty() {
            assert!(a.blocked.is_none(), "{launcher}: {:?}", a.blocked);
            assert!(!s.host.alive("pane"), "{launcher}: stopped, to start again");
        } else {
            assert_eq!(a.account, None, "{launcher}");
            let reason = &a.blocked.as_ref().unwrap().reason;
            assert!(
                reason.contains(refusal) && reason.contains("It still runs on your own login"),
                "{reason}"
            );
            assert!(!reason.contains("sk-secret"), "{reason}");
            assert!(s.host.alive("pane"), "{launcher}: not stopped");
        }
        platform::kill(pid);
    }
}
/// The first account's check let the cook be stopped for the second, which nothing had checked.
#[test]
fn a_move_changed_while_its_account_is_checked_goes_by_the_account_it_ends_on() {
    // None is a relaunch on the delivery mod that was already under way when the move was made.
    for (first, last, moves) in [
        (Some("new"), "bad", false),
        (None, "bad", false),
        (Some("bad"), "new", true),
    ] {
        let case = format!("{first:?} then {last}");
        let (home, mut s, pid) = movable(None, || Ok(()));
        let accounts = json!({"accounts": {
            "new": {"launcher": ["/usr/bin/env"]},
            "bad": {"launcher": ["/usr/bin/env", "CLAUDE_CONFIG_DIR=/tmp"]},
        }});
        fs::write(home.root.path().join("kitchen.json"), accounts.to_string()).unwrap();
        if first.is_some() {
            move_to(&mut s, first).unwrap();
        } else {
            fs::remove_dir_all(s.home.join("agents/main-session/mailbox")).unwrap();
        }
        s.relaunch_without_mod().unwrap();
        assert!(
            s.relaunch.as_ref().is_some_and(|r| r.login.is_some()),
            "{case}"
        );
        move_to(&mut s, Some(last)).unwrap();
        // The check under way, then the one for the account it ends on.
        relaunch(&mut s);
        relaunch(&mut s);
        let a = &s.state.agents["eng"];
        if moves {
            assert!(a.blocked.is_none(), "{case}: {:?}", a.blocked);
            assert_eq!(a.account.as_deref(), Some(last), "{case}");
            assert!(!s.host.alive("pane"), "{case}: stopped, to start again");
        } else {
            let reason = &a.blocked.as_ref().expect(&case).reason;
            assert!(reason.contains("Set config_dir to /tmp"), "{reason}");
            assert_eq!(a.account, None, "{case}");
            assert!(s.host.alive("pane"), "{case}: not stopped");
        }
        platform::kill(pid);
    }
}
#[test]
fn a_move_changed_before_it_started_falls_back_to_the_account_the_cook_runs_on() {
    let (_home, mut s, pid) = movable(Some("old"), || Err(anyhow::anyhow!("logged out")));
    for (to, says) in [
        (Some("new"), "eng moves from old to new "),
        (Some("old"), "eng moves to old "),
        (None, "eng moves from old to your own login "),
    ] {
        let told = move_to(&mut s, to).unwrap();
        assert_eq!(told["from"], "old");
        let told = told["message"].as_str().unwrap();
        assert_eq!(told, format!("{says}when its current turn ends."));
    }
    relaunch(&mut s);
    let a = &s.state.agents["eng"];
    assert!(a.blocked.is_some());
    assert_eq!(a.account.as_deref(), Some("old"));
    platform::kill(pid);
}
/// A Claude from before the delivery mod still takes no tickets when its move fails.
#[test]
fn a_failed_move_of_a_cook_without_the_mod_also_says_how_to_load_it() {
    let (_home, mut s, pid) = movable(Some("old"), || Err(anyhow::anyhow!("logged out")));
    fs::remove_dir_all(s.home.join("agents/main-session/mailbox")).unwrap();
    // The first failure makes its mailbox, but the mod still hasn't loaded.
    for _attempt in 0..2 {
        move_to(&mut s, None).unwrap();
        relaunch(&mut s);
        let reason = &s.state.agents["eng"].blocked.as_ref().unwrap().reason;
        assert!(reason.contains("could not be moved"), "{reason}");
        assert!(reason.contains("/reload-plugins"), "{reason}");
    }
    platform::kill(pid);
}
/// It was told twice: once as a move, and on the next tick as a restart on the delivery mod.
#[test]
fn a_failed_move_of_a_cook_without_the_mod_or_its_folder_is_told_once() {
    let (_home, mut s, pid) = movable(Some("old"), || Ok(()));
    fs::remove_dir_all(s.home.join("agents/main-session/mailbox")).unwrap();
    move_to(&mut s, None).unwrap();
    fs::remove_dir(&s.state.agents["eng"].cwd).unwrap();
    for _tick in 0..3 {
        relaunch(&mut s);
    }
    let reason = &s.state.agents["eng"].blocked.as_ref().unwrap().reason;
    assert!(reason.contains("could not be moved"), "{reason}");
    assert_eq!(reports_saying(&s, "no longer exists"), 1);
    platform::kill(pid);
}
/// Release ends the pause, which would send its next ticket to the account that is out of allowance.
#[test]
fn a_failed_move_of_a_cook_paused_on_a_limit_does_not_advise_release() {
    let (_home, mut s, pid) = movable(Some("old"), || Err(anyhow::anyhow!("logged out")));
    s.state.agents.get_mut("eng").unwrap().paused = Some("limit".into());
    move_to(&mut s, None).unwrap();
    relaunch(&mut s);
    let a = &s.state.agents["eng"];
    let reason = &a.blocked.as_ref().unwrap().reason;
    assert!(
        a.paused.is_some() && !reason.contains("release"),
        "{reason}"
    );
    assert!(reason.contains("run kitchen move again"), "{reason}");
    platform::kill(pid);
}
/// An older build saved no account to go back to, so the message must not name one.
#[test]
fn a_failed_move_saved_by_an_older_build_does_not_claim_to_know_the_account() {
    let (_home, mut s, pid) = movable(Some("old"), || Err(anyhow::anyhow!("logged out")));
    move_to(&mut s, None).unwrap();
    s.state.agents.get_mut("eng").unwrap().moving_from = None;
    // Then the same move again, and another: what it left behind still names no account it runs on.
    for next in [None, Some(None), Some(Some("new"))] {
        if let Some(to) = next {
            let told = move_to(&mut s, to).unwrap();
            assert!(told.get("from").is_none(), "{told}");
            let told = told["message"].as_str().unwrap();
            assert!(told.starts_with("eng moves to "), "{told}");
        }
        if next == Some(Some("new")) {
            let transcript = s.state.agents["eng"].transcript.clone().unwrap();
            fs::remove_file(transcript).unwrap();
        }
        relaunch(&mut s);
        let a = &s.state.agents["eng"];
        let reason = &a.blocked.as_ref().unwrap().reason;
        assert!(reason.contains("the account it had before"), "{reason}");
        let status = match a.account {
            Some(_) => "though status names new.",
            // Status has no account to show for a cook on your own login.
            None => "though status shows no account.",
        };
        assert!(reason.contains(status), "{reason}");
        assert!(!a.moving && a.moving_from.is_none());
        assert!(a.carry, "the next resume must still copy the conversation");
    }
    platform::kill(pid);
}
/// Its Claude has exited since, so there is no session to move and the move would only wait.
#[test]
fn a_failed_move_saved_by_an_older_build_is_not_tried_again_without_a_running_claude() {
    let (_home, mut s, pid) = movable(None, || Ok(()));
    s.state.agents.get_mut("eng").unwrap().carry = true;
    s.host.stop("pane").unwrap();
    let again = move_to(&mut s, None).unwrap_err().to_string();
    assert!(again.contains("already"), "{again}");
    assert!(!s.state.agents["eng"].moving);
    platform::kill(pid);
}
/// Release would interrupt the ticket.
#[test]
fn a_failed_move_of_a_cook_that_started_a_ticket_meanwhile_does_not_advise_release() {
    let (_home, mut s, pid) = movable(Some("old"), || Err(anyhow::anyhow!("logged out")));
    move_to(&mut s, None).unwrap();
    s.relaunch_without_mod().unwrap();
    assert!(s.relaunch.is_some(), "its login is being checked");
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.busy, a.active) = (true, Some("t1".into()));
    relaunch(&mut s);
    let a = &s.state.agents["eng"];
    let reason = &a.blocked.as_ref().unwrap().reason;
    assert!(
        a.active.is_some() && !reason.contains("release"),
        "{reason}"
    );
    assert!(reason.contains("run kitchen move again"), "{reason}");
    platform::kill(pid);
}
/// The old Claude takes seconds to exit, and would claim a ticket posted to it meanwhile.
#[test]
fn a_move_tried_again_posts_no_waiting_ticket_to_the_claude_it_stops() {
    let (_home, mut s, pid) = movable(Some("old"), || Err(anyhow::anyhow!("logged out")));
    s.state.agents.get_mut("eng").unwrap().ready = true;
    s.state.tickets[0].status = "queued".into();
    move_to(&mut s, None).unwrap();
    relaunch(&mut s);
    assert_eq!(blocked_id(&s), Some("startup"));
    s.login = || Ok(());
    move_to(&mut s, None).unwrap();
    while s.host.alive("pane") {
        s.tick().unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }
    s.tick().unwrap();
    assert!(s.relaunch.is_some(), "waits for its old Claude");
    assert_eq!(s.state.tickets[0].status, "queued");
    assert!(!s.home.join("agents/main-session/mailbox/t1.json").exists());
    platform::kill(pid);
}
/// Each turn's end posted the next ticket before the move could stop the cook, so a move off an
/// account near its limit waited for the whole queue.
#[test]
fn a_move_goes_before_the_tickets_waiting_behind_the_cooks_turn() {
    let (_home, mut s, pid) = movable(Some("old"), || {
        std::thread::sleep(Duration::from_millis(300));
        Ok(())
    });
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.ready, a.busy, a.prompt) = (true, true, Some("p9".into()));
    s.state.tickets[0].status = "queued".into();
    move_to(&mut s, None).unwrap();
    s.tick().unwrap();
    assert!(s.relaunch.is_none(), "it waits for the turn");
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.busy, a.prompt) = (false, None);
    let started = std::time::Instant::now();
    while s.host.alive("pane") && started.elapsed() < Duration::from_secs(5) {
        s.tick().unwrap();
        assert_eq!(s.state.tickets[0].status, "queued");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!s.host.alive("pane"), "stopped, to start again");
    // Its old Claude takes seconds to exit, and would claim a ticket posted meanwhile.
    s.tick().unwrap();
    assert!(s.relaunch.is_some(), "waits for its old Claude");
    assert_eq!(s.state.tickets[0].status, "queued");
    assert!(!s.home.join("agents/main-session/mailbox/t1.json").exists());
    platform::kill(pid);
}
/// Kitchen may never see a released turn end, and only the next prompt shows that it did: holding
/// that ticket would leave the move and the queue waiting for each other.
#[test]
fn a_move_that_waits_for_a_released_turn_holds_no_ticket() {
    let (_home, mut s, pid) = movable(Some("old"), || Ok(()));
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.ready, a.released) = (true, Some("p9".into()));
    s.state.tickets[0].status = "queued".into();
    move_to(&mut s, None).unwrap();
    s.tick().unwrap();
    assert_eq!(s.state.tickets[0].status, "delivering");
    assert!(s.state.agents["eng"].moving);
    platform::kill(pid);
}
/// The move starts it again, so an exit while its login is checked is no news either.
#[test]
fn a_cook_that_exits_as_its_move_begins_is_moved_and_not_reported() {
    let (_home, mut s, pid) = movable(Some("old"), || {
        std::thread::sleep(Duration::from_millis(300));
        Ok(())
    });
    claude::install(&s.home, &std::env::current_exe().unwrap()).unwrap();
    s.state.agents.get_mut("eng").unwrap().ready = true;
    s.state.tickets[0].status = "queued".into();
    move_to(&mut s, None).unwrap();
    s.tick().unwrap();
    assert!(s.relaunch.as_ref().is_some_and(|r| r.login.is_some()));
    platform::kill(pid);
    s.host.stop("pane").unwrap();
    let started = std::time::Instant::now();
    while s.state.agents["eng"].moving && started.elapsed() < Duration::from_secs(20) {
        s.last_liveness = None;
        s.tick().unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }
    let a = &s.state.agents["eng"];
    assert_ne!(a.execution, "main-session", "{:?}", a.blocked);
    assert!(a.blocked.is_none() && a.account.is_none());
    assert_eq!(reports_saying(&s, "Claude exited"), 0);
    assert_eq!(s.state.tickets[0].status, "queued");
}
/// The pause belongs to the account it leaves. It stayed when the move came while kitchen was
/// already restarting the cook, and when a failed move was finished by hand.
#[test]
fn a_move_clears_the_pause_however_the_cook_is_started_again() {
    for by_hand in [false, true] {
        let (_home, mut s, pid) = movable(Some("old"), || Ok(()));
        claude::install(&s.home, &std::env::current_exe().unwrap()).unwrap();
        s.state.tickets.clear();
        s.state.agents.get_mut("eng").unwrap().paused = Some("the old account's limit".into());
        if !by_hand {
            // From before the delivery mod, so kitchen restarts it on the mod.
            fs::remove_dir_all(s.home.join("agents/main-session/mailbox")).unwrap();
            relaunch(&mut s);
            assert!(s.state.agents["eng"].restarting);
        }
        let told = move_to(&mut s, None).unwrap();
        let told = told["message"].as_str().unwrap();
        if by_hand {
            relaunch(&mut s);
            s.relaunch.as_mut().unwrap().since -= Duration::from_secs(13);
            relaunch(&mut s);
            assert_eq!(blocked_id(&s), Some("startup"));
        } else {
            assert_eq!(
                told,
                "eng moves from old to your own login as kitchen restarts it."
            );
        }
        platform::kill(pid);
        let started = std::time::Instant::now();
        if by_hand {
            s.resume_agent("eng", None).unwrap();
        }
        while s.state.agents["eng"].restarting && started.elapsed() < Duration::from_secs(20) {
            s.tick().unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        let a = &s.state.agents["eng"];
        assert_ne!(a.execution, "main-session", "{:?}", a.blocked);
        assert_eq!(a.account, None);
        assert_eq!(a.paused, None, "by hand: {by_hand}");
    }
}
/// It promised to move when the turn ended, though kitchen had no session it could restart.
#[test]
fn a_move_kitchen_cannot_make_itself_says_what_starts_the_cook() {
    let (_home, mut s, pid) = movable(None, || Ok(()));
    move_to(&mut s, Some("new")).unwrap();
    relaunch(&mut s);
    s.relaunch.as_mut().unwrap().since -= Duration::from_secs(13);
    relaunch(&mut s);
    assert_eq!(blocked_id(&s), Some("startup"), "its stop failed");
    // Its Claude outlived the stop. It never ran on new.
    let told = move_to(&mut s, Some("old")).unwrap();
    assert_eq!(
        told["message"],
        "eng moves to old once its Claude has exited and kitchen open --resume starts it again."
    );
    let mut gone = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let process = platform::Process::capture(gone.id()).unwrap();
    s.state.agents.get_mut("eng").unwrap().handle = Handle::Terminal(process);
    gone.kill().unwrap();
    gone.wait().unwrap();
    move_to(&mut s, Some("new")).unwrap();
    let told = move_to(&mut s, Some("old")).unwrap();
    assert_eq!(
        told["message"],
        "eng has no running Claude to move. kitchen open --resume starts it on old with its conversation."
    );
    platform::kill(pid);
}
/// Once the old Claude is stopped the cook starts next on the account the move chose, so it stays
/// named and the conversation still has to be copied there.
#[test]
fn a_move_that_fails_after_the_stop_keeps_the_new_account_and_still_owes_the_copy() {
    let (_home, mut s, pid) = movable(None, || Ok(()));
    move_to(&mut s, Some("new")).unwrap();
    relaunch(&mut s);
    let waiting = s.relaunch.as_mut().expect("waits for its old Claude");
    waiting.since -= Duration::from_secs(13);
    relaunch(&mut s);
    let a = &s.state.agents["eng"];
    assert_eq!(a.account.as_deref(), Some("new"));
    assert!(!a.moving, "a failed move is not retried");
    assert!(a.moving_from.is_none());
    assert!(a.carry, "the next resume must still copy the conversation");
    let reason = &a.blocked.as_ref().unwrap().reason;
    assert!(reason.contains("move to new failed"), "{reason}");
    assert!(reason.contains("kitchen open --resume"), "{reason}");
    assert!(!reason.contains("delivery mod"), "{reason}");
    // With no session left to move, the same move again would only wait for good.
    let again = move_to(&mut s, Some("new")).unwrap_err().to_string();
    assert!(again.contains("already"), "{again}");
    platform::kill(pid);
}
/// The next supervisor finds the cook stopped, and what it can't finish is still told as a move.
#[test]
fn a_move_cut_short_by_a_new_supervisor_that_then_fails_is_told_as_a_failed_move() {
    let (_home, mut s, pid) = movable(Some("old"), || Ok(()));
    move_to(&mut s, None).unwrap();
    relaunch(&mut s);
    let a = &s.state.agents["eng"];
    assert!(a.restarting && a.moving, "stopped, to start again");
    // Only what is saved outlives the supervisor.
    s.relaunch = None;
    s.state = load(&s.home).unwrap();
    relaunch(&mut s);
    let waiting = s.relaunch.as_mut().expect("takes the restart up again");
    waiting.since -= Duration::from_secs(13);
    relaunch(&mut s);
    let a = &s.state.agents["eng"];
    let reason = &a.blocked.as_ref().unwrap().reason;
    assert!(reason.contains("move to your own login failed"), "{reason}");
    assert!(!a.moving && !a.restarting && a.moving_from.is_none());
    assert_eq!(a.account, None);
    assert!(a.carry, "the next resume must still copy the conversation");
    platform::kill(pid);
}
#[test]
fn pruning_archives_old_finished_work_and_keeps_status_since_cursors_right() {
    let (home, mut s) = active();
    let now = crate::pause::now();
    let old = now - crate::state::RETENTION_SECS - 1;
    for i in 0..300 {
        let mut done = s.state.tickets[0].clone();
        (done.id, done.status, done.queued_at) = (format!("old{i}"), "completed".into(), Some(old));
        done.text = "x".repeat(4000);
        s.state.tickets.push(done);
        s.state
            .report(&format!("old{i}"), "y".repeat(2000), "completed");
        let report = s.state.reports.last_mut().unwrap();
        (report.acknowledged, report.received_at) = (true, Some(old));
        s.state.tickets.last_mut().unwrap().finished_at = Some(old);
    }
    let mut recent = s.state.tickets[0].clone();
    (recent.id, recent.status, recent.queued_at) = ("recent".into(), "completed".into(), Some(now));
    s.state.tickets.push(recent);
    let full = s
        .command(&request(json!({"op":"status","full":true})))
        .unwrap();
    let cursor = full["cursor"].as_str().unwrap().to_owned();
    s.prune_state(now).unwrap();
    assert_eq!(
        ids(
            &s.command(&request(json!({"op":"status","full":true})))
                .unwrap(),
            "tickets"
        ),
        ["t1", "recent"]
    );
    let saved = fs::metadata(home.path().join("state.json")).unwrap().len();
    assert!(saved < 20_000, "state.json is {saved} bytes");
    let archive = fs::read_to_string(home.path().join("archive.jsonl")).unwrap();
    let lines: Vec<Value> = archive
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 600);
    assert_eq!(lines[0]["ticket"]["id"], "old0");
    assert_eq!(lines[0]["ticket"]["text"].as_str().unwrap().len(), 4000);
    assert!(lines.iter().filter(|l| l.get("report").is_some()).count() == 300);
    // Nothing kept changed, so a cursor from before the prune sees nothing new.
    let v = since(&mut s, &cursor).unwrap();
    assert_eq!((ids(&v, "tickets"), ids(&v, "reports")), (vec![], vec![]));
    s.state.report("t1", "done".into(), "completed");
    let v = since(&mut s, &cursor).unwrap();
    assert_eq!(ids(&v, "tickets"), ["t1"]);
    assert_eq!(v["reports"].as_array().unwrap().len(), 1);
    // A second prune with nothing old appends nothing.
    s.prune_state(now).unwrap();
    assert_eq!(
        fs::read_to_string(home.path().join("archive.jsonl")).unwrap(),
        archive
    );
}
#[test]
fn a_tick_keeps_old_finished_work_out_of_the_saved_state() {
    let (home, mut s) = active();
    for i in 0..200 {
        let mut done = s.state.tickets[0].clone();
        (done.id, done.status, done.queued_at) = (format!("old{i}"), "completed".into(), Some(0));
        done.text = "x".repeat(4000);
        s.state.tickets.push(done);
        s.state
            .report(&format!("old{i}"), "y".repeat(2000), "completed");
        let report = s.state.reports.last_mut().unwrap();
        (report.acknowledged, report.received_at) = (true, Some(0));
        s.state.tickets.last_mut().unwrap().finished_at = Some(0);
    }
    s.save().unwrap();
    s.tick().unwrap();
    let saved = fs::metadata(home.path().join("state.json")).unwrap().len();
    assert!(saved < 20_000, "state.json is {saved} bytes");
    assert_eq!(s.state.tickets.len(), 1);
}
#[test]
fn a_failed_archive_write_keeps_the_state_and_the_supervisor_running() {
    let (home, mut s) = active();
    let mut done = s.state.tickets[0].clone();
    (done.id, done.status, done.queued_at) = ("old".into(), "completed".into(), Some(0));
    s.state.tickets.push(done);
    fs::create_dir_all(home.path().join("archive.jsonl")).unwrap();
    s.tick().unwrap();
    assert_eq!(s.state.tickets.len(), 2);
}
#[test]
fn a_sous_ticket_finished_on_delivery_records_when() {
    let (_home, mut s) = active();
    s.state.tickets[0].cook = "sous".into();
    s.state
        .agents
        .insert("sous".into(), s.state.agents["eng"].clone());
    let a = s.state.agents.get_mut("sous").unwrap();
    (a.name, a.active) = ("sous".into(), Some("t1".into()));
    s.event(
        "sous",
        Lifecycle::Delivery {
            ticket: "t1".into(),
            taken: Taken::Accepted,
        },
    );
    assert_eq!(s.state.tickets[0].status, "completed");
    assert!(s.state.tickets[0].finished_at.is_some());
}
#[test]
fn transcript_says_where_an_agents_conversation_is_saved() {
    let (_home, mut s) = active();
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.session, a.transcript) = (Some("s1".into()), Some("/saved/s1.jsonl".into()));
    let source = s
        .command(&request(json!({"op":"transcript","name":"eng"})))
        .unwrap();
    assert_eq!(source["backend"], "claude", "{source}");
    assert_eq!(
        (&source["session"], &source["path"], &source["codex_home"]),
        (&json!("s1"), &json!("/saved/s1.jsonl"), &Value::Null)
    );
    s.state.agents.get_mut("eng").unwrap().backend = Backend::Codex;
    let source = s
        .command(&request(json!({"op":"transcript","name":"eng"})))
        .unwrap();
    assert!(source["codex_home"].is_string(), "{source}");
    assert!(
        s.command(&request(json!({"op":"transcript","name":"nobody"})))
            .is_err()
    );
}

/// A sous whose move to another login has started its new Claude, which hasn't said a word yet.
fn lead_starting_elsewhere() -> (TestHome, Supervisor) {
    let (home, mut s) = active();
    let mut a = s.state.agents.remove("eng").unwrap();
    (a.name, a.role) = ("sous".into(), "sous".into());
    (a.session, a.execution) = (Some("saved".into()), "moved".into());
    (a.ready, a.active, a.prompt) = (false, None, None);
    a.startup_deadline = Some(u64::MAX);
    a.transcript = Some("/nowhere/saved.jsonl".into());
    // Not this test's own process, which a failed move would stop.
    a.handle = Handle::Hosted("gone".into());
    s.host = Box::new(CountingHost(Default::default(), false));
    a.cutover = Some(LeadCutover {
        account: Some("work".into()),
        original_transcript: None,
        model: None,
        changes_model: false,
        phase: CutoverPhase::AwaitingSession,
        interrupted: false,
        failed_replacement: false,
        binding: None,
    });
    s.state.agents.insert("sous".into(), a);
    (home, s)
}
fn session_start(s: &mut Supervisor, session: &str, source: &str) {
    s.hook(&json!({"owned":true,"execution":"moved","payload":{"session_id":session,"hook_event_name":"SessionStart","source":source,"transcript_path":"/nowhere/copy.jsonl"}}), session);
}

#[test]
fn only_a_copy_that_a_moved_sous_starts_in_is_taken_for_its_conversation() {
    let phase = |s: &Supervisor| s.state.agents["sous"].cutover.as_ref().unwrap().phase;
    let (_home, mut s) = lead_starting_elsewhere();
    session_start(&mut s, "copy", "fork");
    assert_eq!(phase(&s), CutoverPhase::AwaitingMailbox);
    let lead = &s.state.agents["sous"];
    assert_eq!(lead.conversation(), "copy");
    assert_eq!(lead.session.as_deref(), Some("saved"));
    // What its later hooks say doesn't replace the original either.
    s.hook(&json!({"owned":true,"execution":"moved","payload":{"session_id":"copy","hook_event_name":"UserPromptSubmit","prompt_id":"p","prompt":"hi","transcript_path":"/nowhere/copy.jsonl"}}), "prompt");
    let lead = &s.state.agents["sous"];
    assert_eq!(lead.prompt.as_deref(), Some("p"));
    assert_eq!(
        lead.transcript.as_deref(),
        Some(Path::new("/nowhere/saved.jsonl"))
    );
    // It never checks in, so the original is what the sous goes back to, even once the copy's file
    // exists.
    let file = s.home.join("copy.jsonl");
    fs::write(&file, "").unwrap();
    let lead = s.state.agents.get_mut("sous").unwrap();
    lead.copy.as_mut().unwrap().transcript = file;
    s.drain_events().unwrap();
    s.fail_lead_cutover("It did not check in.".into());
    assert_eq!(s.state.agents["sous"].conversation(), "saved");

    // Neither an unrelated conversation nor a copy made once the sous was in its own.
    for starts in [
        &[("other", "startup")][..],
        &[("other", "resume")],
        &[("other", "clear")],
        &[("saved", "resume"), ("copy", "fork")],
        &[("copy", "fork"), ("copy-2", "fork")],
    ] {
        let (_home, mut s) = lead_starting_elsewhere();
        for (session, source) in starts {
            session_start(&mut s, session, source);
        }
        assert_eq!(phase(&s), CutoverPhase::Failed, "{starts:?}");
        assert_eq!(s.state.agents["sous"].conversation(), "saved", "{starts:?}");
    }
}

#[test]
fn a_copy_named_after_the_check_in_waits_for_its_file_too() {
    let (_home, mut s) = lead_starting_elsewhere();
    let lead = s.state.agents.get_mut("sous").unwrap();
    lead.cutover = None;
    s.event("sous", Lifecycle::CheckedIn);
    session_start(&mut s, "copy", "fork");
    let lead = &s.state.agents["sous"];
    assert_eq!(lead.conversation(), "copy");
    assert_eq!(lead.session.as_deref(), Some("saved"));
    assert_eq!(
        lead.transcript.as_deref(),
        Some(Path::new("/nowhere/saved.jsonl"))
    );
}

/// A Codex sous has no mailbox: a report it was handed, or may have been, is only in `sent_to`.
#[test]
fn an_exit_a_resume_has_fixed_is_dropped_only_before_a_codex_sous_gets_it() {
    for (sent_to, dropped) in [
        (None, true),
        (Some("sous-thread"), false),
        (Some("being handed over"), false),
        (Some("refused by Codex: no"), false),
    ] {
        let (_home, mut s) = active();
        let mut sous = s.state.agents["eng"].clone();
        (sous.name, sous.role) = ("sous".into(), "sous".into());
        (sous.backend, sous.session) = (Backend::Codex, Some("sous-thread".into()));
        s.state.agents.insert("sous".into(), sous);
        (s.state).untracked("eng", exit_key("main-session"), "exited".into(), "stalled");
        s.state.reports[0].sent_to = sent_to.map(String::from);
        s.state.agents.get_mut("eng").unwrap().execution = "second-session".into();
        s.drop_fixed_exits().unwrap();
        assert_eq!(s.state.reports[0].acknowledged, dropped, "{sent_to:?}");
    }
}

/// Until it checks in, a new Claude sous has a session and no transcript, which reads as a lost
/// conversation.
#[test]
fn a_recoverable_change_waits_for_a_sous_on_its_way_to_claude() {
    let (_home, mut s) = active();
    let mut sous = s.state.agents["eng"].clone();
    (sous.name, sous.role) = ("sous".into(), "sous".into());
    (sous.session, sous.transcript) = (Some("new-session".into()), None);
    let mut old = sous.clone();
    old.backend = Backend::Codex;
    s.state.agents.insert("sous".into(), sous);
    s.state.lead_switch = Some(crate::state::LeadSwitch {
        phase: crate::state::SwitchPhase::Starting,
        other: Box::new(old),
        interrupted: false,
        unstopped: false,
        process: None,
    });
    let error = s.can_change_safely().unwrap_err().to_string();
    assert!(error.contains("moving to another backend"), "{error}");
}
