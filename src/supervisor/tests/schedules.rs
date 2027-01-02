use super::*;

const DUE: u64 = 1_800_000_000;
const HOUR: u64 = 3600;

fn add(s: &mut Supervisor, args: Value) -> Result<Value> {
    let mut op = json!({"op":"schedule-add","name":"standup","to":"eng","text":"hello"});
    op.as_object_mut()
        .unwrap()
        .extend(args.as_object().unwrap().clone());
    s.command(&request(op))
}
/// An hourly schedule to `to`, due at `DUE`.
fn hourly(s: &mut Supervisor, to: &str) {
    s.state.schedules.push(Schedule {
        name: "standup".into(),
        when: schedule::When::Every(HOUR),
        to: to.into(),
        text: "hello".into(),
        next_run: DUE,
        last_ticket: None,
        last_skip: None,
        failures: 0,
        counted: None,
        paused: None,
        command: None,
    });
}
fn reload(home: &TestHome) -> Supervisor {
    let host = Box::new(crate::host::Multiplexer::new(home.path()).unwrap());
    Supervisor::new(home.path().into(), host).unwrap()
}
fn scheduled(s: &Supervisor) -> Vec<&Ticket> {
    let from = |t: &&Ticket| t.from.as_deref() == Some("schedule:standup");
    s.state.tickets.iter().filter(from).collect()
}
fn notices(s: &Supervisor) -> Vec<&Ticket> {
    scheduled(s).into_iter().filter(|t| t.notice).collect()
}
fn runs(s: &Supervisor) -> Vec<&Ticket> {
    scheduled(s).into_iter().filter(|t| !t.notice).collect()
}
fn ls(s: &mut Supervisor) -> Value {
    s.command(&request(json!({"op":"schedule-ls"}))).unwrap()["schedules"].clone()
}
/// Fires the schedule at its due time and ends the run's ticket with `outcome`.
fn run_ending(s: &mut Supervisor, outcome: &str) {
    let due = s.state.schedules[0].next_run;
    s.fire_schedules(due).unwrap();
    let id = s.state.schedules[0].last_ticket.clone().unwrap();
    s.state.report(&id, format!("it {outcome}"), outcome);
    s.fire_schedules(due + 1).unwrap();
}

#[test]
fn add_ls_rm_and_resume_round_trip() {
    let (home, mut s) = active();
    let added = add(&mut s, json!({"every":"1h"})).unwrap()["schedule"].clone();
    let listed = ls(&mut s);
    assert_eq!(listed, json!([added]));
    let keys: Vec<_> = added.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        [
            "failures",
            "last_skip",
            "last_ticket",
            "name",
            "next_run",
            "paused",
            "to",
            "when"
        ]
    );
    assert_eq!(
        (
            &added["name"],
            &added["when"],
            &added["to"],
            &added["failures"]
        ),
        (
            &json!("standup"),
            &json!("every 1h"),
            &json!("eng"),
            &json!(0)
        )
    );
    assert_eq!(
        (&added["last_ticket"], &added["last_skip"], &added["paused"]),
        (&Value::Null, &Value::Null, &Value::Null)
    );
    let next = s.state.schedules[0].next_run;
    assert_eq!(added["next_run"], schedule::local(next));
    assert!(next.abs_diff(crate::pause::now() + HOUR) <= 5, "{next}");
    // status lists the same entries, brief and full.
    for full in [false, true] {
        let status = s
            .command(&request(json!({"op":"status","full":full})))
            .unwrap();
        assert_eq!(status["schedules"], listed, "full={full}");
    }
    add(
        &mut s,
        json!({"name":"weekly","at":"09:30","days":"mon-fri","to":"eng"}),
    )
    .unwrap();
    assert_eq!(ls(&mut s)[1]["when"], "mon-fri at 09:30");

    // Schedules are saved with the kitchen and survive a supervisor restart.
    let mut restarted = reload(&home);
    assert_eq!(ls(&mut restarted), ls(&mut s));
    let saved: Value =
        serde_json::from_slice(&fs::read(home.path().join("state.json")).unwrap()).unwrap();
    assert_eq!(saved["version"], json!(protocol::STATE_VERSION));

    // A paused schedule resumes with no failures and a next run counted from now.
    let paused = &mut restarted.state.schedules[0];
    (paused.paused, paused.failures, paused.next_run) =
        (Some("three unsuccessful cook runs".into()), 3, 5);
    assert_eq!(ls(&mut restarted)[0]["next_run"], Value::Null);
    let resumed = restarted
        .command(&request(json!({"op":"schedule-resume","name":"standup"})))
        .unwrap()["schedule"]
        .clone();
    assert_eq!(
        (&resumed["paused"], &resumed["failures"]),
        (&Value::Null, &json!(0))
    );
    assert!(restarted.state.schedules[0].next_run > crate::pause::now());

    let removed = restarted
        .command(&request(json!({"op":"schedule-rm","name":"standup"})))
        .unwrap();
    assert_eq!(removed, json!({"removed":"standup"}));
    assert_eq!(ls(&mut restarted).as_array().unwrap().len(), 1);
    assert_eq!(reload(&home).state.schedules.len(), 1);
}

#[test]
fn add_rm_and_resume_refuse_what_they_cant_do() {
    let (_home, mut s) = active();
    let refused = |s: &mut Supervisor, args: Value| format!("{:#}", add(s, args).unwrap_err());
    assert!(
        refused(&mut s, json!({"every":"1h","to":"nobody"}))
            == "No agent named nobody in this kitchen. Run `kitchen status` to find a name for `--to`."
    );
    assert_eq!(
        refused(&mut s, json!({})),
        "give exactly one of --every and --at"
    );
    assert_eq!(
        refused(&mut s, json!({"every":"1h","at":"09:00"})),
        "give exactly one of --every and --at"
    );
    assert_eq!(
        refused(&mut s, json!({"every":"30s"})),
        "--every takes a number and a unit m, h or d, such as 30m, 2h or 1d"
    );
    assert_eq!(
        refused(&mut s, json!({"every":"0m"})),
        "--every must be at least 1m"
    );
    assert!(refused(&mut s, json!({"at":"9am"})).starts_with("--at takes"));
    assert!(refused(&mut s, json!({"at":"09:00","days":"weekdays"})).starts_with("--days takes"));
    for name in ["", "two words", "a:b", "line\nbreak", "-x", "--help"] {
        assert_eq!(
            refused(&mut s, json!({"name":name,"every":"1h"})),
            "a schedule name takes letters, digits, '.', '_' and '-', not starting with '-'"
        );
    }
    // An interval too long to overflow or to give a run time `ls` can't show is refused before
    // anything is saved.
    for every in [
        "36501d",
        "10000000000h",
        "1000000000000d",
        "4611686018427387904m",
    ] {
        assert_eq!(
            refused(&mut s, json!({"every":every})),
            "--every is at most 36500d, about 100 years"
        );
    }
    assert!(s.state.schedules.is_empty());
    add(&mut s, json!({"every":"1h"})).unwrap();
    assert_eq!(
        refused(&mut s, json!({"every":"2h"})),
        "Schedule standup already exists. Use a different name, or run `kitchen schedule rm -- standup` before adding a replacement."
    );
    assert_eq!(s.state.schedules.len(), 1);
    for op in ["schedule-rm", "schedule-resume"] {
        let error = s
            .command(&request(json!({"op":op,"name":"other"})))
            .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "unknown schedule other; kitchen schedule ls lists them"
        );
    }
    // Resume refuses a target that still doesn't exist, and leaves the pause.
    s.state.schedules[0].to = "gone".into();
    s.state.schedules[0].paused = Some("gone is no longer in this kitchen".into());
    let error = s
        .command(&request(json!({"op":"schedule-resume","name":"standup"})))
        .unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        "Could not resume schedule standup because gone is no longer in this kitchen."
    );
    assert!(s.state.schedules[0].paused.is_some());
}

#[test]
fn a_due_schedule_queues_one_ticket_and_counts_from_its_due_time() {
    let (home, mut s) = active();
    hourly(&mut s, "eng");
    s.fire_schedules(DUE - 1).unwrap();
    assert!(scheduled(&s).is_empty());
    s.fire_schedules(DUE + 2).unwrap();
    let [t] = runs(&s)[..] else {
        panic!("{:?}", s.state.tickets)
    };
    assert_eq!(
        (t.cook.as_str(), t.text.as_str(), t.status.as_str()),
        ("eng", "Scheduled run: standup\nhello", "queued")
    );
    assert_eq!(s.state.schedules[0].next_run, DUE + HOUR);
    assert_eq!(
        s.state.schedules[0].last_ticket.as_deref(),
        Some(t.id.as_str())
    );
    s.fire_schedules(DUE + 3).unwrap();
    assert_eq!(runs(&s).len(), 1);
    // The ticket and the schedule's new state were saved in the same write: a supervisor that
    // restarts right after the firing has both, and doesn't fire again.
    let mut restarted = reload(&home);
    assert_eq!(runs(&restarted).len(), 1);
    assert_eq!(restarted.state.schedules[0].next_run, DUE + HOUR);
    restarted.fire_schedules(DUE + 3).unwrap();
    assert_eq!(runs(&restarted).len(), 1);
}

#[test]
fn a_firing_is_skipped_while_the_last_run_waits() {
    let (_home, mut s) = active();
    hourly(&mut s, "eng");
    s.fire_schedules(DUE).unwrap();
    let first = runs(&s)[0].id.clone();
    for (state, at) in [
        ("queued", DUE + HOUR),
        ("delivering", DUE + 2 * HOUR),
        ("delivered", DUE + 3 * HOUR),
    ] {
        s.state
            .tickets
            .iter_mut()
            .find(|t| t.id == first)
            .unwrap()
            .status = state.into();
        s.fire_schedules(at).unwrap();
        assert_eq!(runs(&s).len(), 1, "{state}");
        let entry = &ls(&mut s)[0];
        assert_eq!(
            entry["last_skip"],
            json!({"at": schedule::local(at), "reason": "previous ticket unfinished"})
        );
        assert_eq!(entry["last_ticket"], json!({"id": first, "state": state}));
        assert_eq!(s.state.schedules[0].next_run, at + HOUR);
    }
    s.state.report(&first, "done".into(), "completed");
    s.fire_schedules(DUE + 4 * HOUR).unwrap();
    assert_eq!(runs(&s).len(), 2);
}

#[test]
fn a_long_gap_fires_once_then_keeps_the_cadence_from_now() {
    let (_home, mut s) = active();
    hourly(&mut s, "eng");
    let woke = DUE + 50 * HOUR + 17;
    s.fire_schedules(woke).unwrap();
    assert_eq!(runs(&s).len(), 1);
    assert_eq!(s.state.schedules[0].next_run, woke + HOUR);
    let id = runs(&s)[0].id.clone();
    s.state.report(&id, "done".into(), "completed");
    s.fire_schedules(woke + 1).unwrap();
    assert_eq!(runs(&s).len(), 1);
}

#[test]
fn a_kitchen_reopened_after_a_suspend_fires_once() {
    // Suspend stops the supervisor, so nothing fires until open starts a new one.
    let (home, mut s) = active();
    hourly(&mut s, "eng");
    s.state.suspended = true;
    s.save().unwrap();
    let mut s = reload(&home);
    s.opened(json!({})).unwrap();
    s.fire_schedules(DUE + 5 * HOUR).unwrap();
    s.fire_schedules(DUE + 5 * HOUR + 1).unwrap();
    assert_eq!(runs(&s).len(), 1);
    assert_eq!(s.state.schedules[0].next_run, DUE + 6 * HOUR);
}

#[test]
fn a_missing_target_pauses_with_one_notice_that_waits_for_a_stopped_sous() {
    let (_home, mut s) = active();
    let calls = std::rc::Rc::new(std::cell::Cell::new(0));
    s.host = Box::new(CountingHost(calls, false, None));
    s.state.agents.insert("sous".into(), serde_json::from_value(json!({"name":"sous","role":"sous","cwd":"/w","execution":"sous-session","handle":{"Hosted":"gone"},"ready":false,"busy":false})).unwrap());
    hourly(&mut s, "gone");
    s.fire_schedules(DUE).unwrap();
    s.fire_schedules(DUE + 2 * HOUR).unwrap();
    let [notice] = notices(&s)[..] else {
        panic!("{:?}", s.state.tickets)
    };
    assert_eq!(
        (
            notice.cook.as_str(),
            notice.status.as_str(),
            notice.text.as_str()
        ),
        (
            "sous",
            "queued",
            "Schedule standup paused because gone is no longer in this kitchen. Add the agent again before running `kitchen schedule resume -- standup`, or remove the schedule with `kitchen schedule rm -- standup`."
        )
    );
    assert!(runs(&s).is_empty());
    assert_eq!(ls(&mut s)[0]["paused"], "gone is no longer in this kitchen");
}

#[test]
fn a_stopped_target_is_skipped_without_a_failure_or_notice() {
    let (_home, mut s) = active();
    let calls = std::rc::Rc::new(std::cell::Cell::new(0));
    s.host = Box::new(CountingHost(calls, false, None));
    s.state.agents.get_mut("eng").unwrap().handle = Handle::Hosted("stopped".into());
    hourly(&mut s, "eng");
    s.fire_schedules(DUE).unwrap();
    assert!(scheduled(&s).is_empty());
    let entry = &ls(&mut s)[0];
    assert_eq!(entry["last_skip"]["reason"], "target stopped");
    assert_eq!(
        (&entry["failures"], &entry["paused"]),
        (&json!(0), &Value::Null)
    );
    assert_eq!(s.state.schedules[0].next_run, DUE + HOUR);

    // One that crashed is about to be restored, so its run waits for it.
    s.state.agents.get_mut("eng").unwrap().crashed = Some(DUE);
    s.fire_schedules(DUE + HOUR).unwrap();
    assert_eq!(scheduled(&s).len(), 1);
}

#[test]
fn three_failed_cook_runs_in_a_row_pause_with_one_notice() {
    let (home, mut s) = active();
    hourly(&mut s, "eng");
    run_ending(&mut s, "failed");
    run_ending(&mut s, "interrupted");
    run_ending(&mut s, "paused");
    assert_eq!(s.state.schedules[0].failures, 2);
    // A restart doesn't count the last run again.
    let mut s = reload(&home);
    s.fire_schedules(DUE + 2 * HOUR + 2).unwrap();
    assert_eq!(s.state.schedules[0].failures, 2);
    assert!(notices(&s).is_empty());
    run_ending(&mut s, "failed");
    let last = runs(&s).last().unwrap().id.clone();
    let [notice] = notices(&s)[..] else {
        panic!("{:?}", s.state.tickets)
    };
    assert_eq!(
        notice.text,
        format!(
            "Schedule standup paused after three unsuccessful cook runs without a completed run between them. Check ticket {last}. After fixing the cause, run `kitchen schedule resume -- standup`."
        )
    );
    assert_eq!(
        s.state.schedules[0].paused,
        Some(format!(
            "three unsuccessful cook runs without a completed run between them; the last ticket {last} ended failed"
        ))
    );
    s.fire_schedules(DUE + 9 * HOUR).unwrap();
    assert_eq!((runs(&s).len(), notices(&s).len()), (4, 1));
}

#[test]
fn a_completed_run_resets_the_failure_streak_and_sous_runs_never_count() {
    let (_home, mut s) = active();
    hourly(&mut s, "eng");
    run_ending(&mut s, "failed");
    run_ending(&mut s, "failed");
    run_ending(&mut s, "interrupted");
    assert_eq!(s.state.schedules[0].failures, 2);
    run_ending(&mut s, "completed");
    assert_eq!(s.state.schedules[0].failures, 0);

    let (_home, mut s) = active();
    s.state.agents.insert("sous".into(), serde_json::from_value(json!({"name":"sous","role":"sous","cwd":"/w","execution":"sous-session","handle":{"Terminal":platform::Process::capture(std::process::id()).unwrap()},"ready":true,"busy":false})).unwrap());
    hourly(&mut s, "sous");
    for _ in 0..4 {
        run_ending(&mut s, "failed");
    }
    assert_eq!((runs(&s).len(), s.state.schedules[0].failures), (4, 0));
    assert!(notices(&s).is_empty());
}

/// Adds an hourly command schedule `standup` to `eng` with `args`, and returns when it is due.
fn command(s: &mut Supervisor, mut args: Value) -> u64 {
    args["every"] = json!("1h");
    args["text"] = Value::Null;
    add(s, args).unwrap();
    s.state.schedules[0].next_run
}
/// Waits up to ten seconds for `done`, and fails with `what` if it never is.
fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(10), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}
/// Fires the schedules at `at` until no command is left running.
fn settle(s: &mut Supervisor, at: u64) {
    eventually("the run never ended", || {
        s.fire_schedules(at).unwrap();
        s.runs.is_empty()
    });
}
/// Runs `sleep 60` in the background, writes its pid to `pid`, then runs `then`. Returns the
/// command and a check that the sleep has gone.
fn sleeper(pid: PathBuf, then: &str) -> (String, impl Fn() -> bool) {
    let run = format!("sleep 60 & echo $! > {}; {then}", pid.display());
    let gone = move || {
        let pid = fs::read_to_string(&pid).unwrap().trim().parse().unwrap();
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) != 0 }
    };
    (run, gone)
}

#[test]
fn a_command_that_succeeds_sends_nothing_and_ls_shows_its_result() {
    let (_home, mut s) = active();
    let due = command(&mut s, json!({"run":"echo fine"}));
    settle(&mut s, due);
    assert!(scheduled(&s).is_empty());
    let entry = &ls(&mut s)[0];
    assert_eq!(
        (&entry["command"]["run"], &entry["command"]["timeout"]),
        (&json!("echo fine"), &json!(600))
    );
    assert_eq!(entry["command"]["last_run"]["result"], "exit 0");
    assert_eq!(entry["command"]["running"], false);
    assert_eq!(
        (&entry["failures"], &entry["paused"]),
        (&json!(0), &Value::Null)
    );
}

#[test]
fn a_failed_command_tickets_its_target_with_the_result_and_a_capped_tail() {
    let (_home, mut s) = active();
    let due = command(&mut s, json!({"run":"TOKEN=hunter2; seq 1 30; exit 3"}));
    settle(&mut s, due);
    let [t] = runs(&s)[..] else {
        panic!("{:?}", s.state.tickets)
    };
    assert_eq!((t.cook.as_str(), t.status.as_str()), ("eng", "queued"));
    let lines: Vec<_> = (11..=30).map(|n| n.to_string()).collect();
    let expected = format!("Last output:\n{}", lines.join("\n"));
    // The command itself may hold a credential, so only its output reaches the ticket.
    assert!(
        t.text
            .starts_with("Scheduled command failed: standup\nFolder: ")
    );
    assert!(!t.text.contains("hunter2"), "{}", t.text);
    assert!(
        t.text.contains("\nResult: exit 3 after ") && t.text.ends_with(&expected),
        "{}",
        t.text
    );
    assert_eq!(s.state.schedules[0].failures, 1);
    // One long line is cut to the byte limit.
    s.state.schedules[0].command.as_mut().unwrap().run =
        "head -c 9000 /dev/zero | tr '\\0' x; exit 1".into();
    settle(&mut s, due + HOUR);
    let (_, output) = runs(&s)[1].text.split_once("Last output:\n").unwrap();
    assert_eq!(output, "x".repeat(4096));
}

#[test]
fn a_command_past_its_timeout_is_killed_with_its_process_group() {
    let (home, mut s) = active();
    let (run, gone) = sleeper(home.path().join("pid"), "wait");
    let due = command(&mut s, json!({"run":run,"timeout":"1s"}));
    settle(&mut s, due);
    let text = &runs(&s)[0].text;
    assert!(text.contains("\nResult: timed out after 1s\n"), "{text}");
    eventually("the background sleep outlived the timeout", gone);
}

#[test]
fn what_a_command_leaves_running_is_killed_when_its_run_ends() {
    let (home, mut s) = active();
    let (run, gone) = sleeper(home.path().join("pid"), "exit 1");
    let due = command(&mut s, json!({"run":run}));
    settle(&mut s, due);
    let text = &runs(&s)[0].text;
    assert!(text.contains("\nResult: exit 1 after "), "{text}");
    eventually("the background sleep outlived its run", gone);
}

#[test]
fn a_running_command_skips_its_next_firing_and_rm_kills_it_unseen() {
    let (home, mut s) = active();
    let pid = home.path().join("pid");
    let (run, gone) = sleeper(pid.clone(), "wait");
    let due = command(&mut s, json!({"run":run}));
    s.fire_schedules(due).unwrap();
    assert!(ls(&mut s)[0]["command"]["running"] == true);
    eventually("the command never started", || pid.exists());
    s.fire_schedules(due + HOUR).unwrap();
    let skip = s.state.schedules[0].last_skip.as_ref().unwrap();
    assert_eq!(skip.reason, "previous run still running");
    s.command(&request(json!({"op":"schedule-rm","name":"standup"})))
        .unwrap();
    eventually("rm left the run going", gone);
    // A schedule added again under the name never sees the killed run's result.
    let due = command(&mut s, json!({"run":"sleep 60"}));
    s.fire_schedules(due - 1).unwrap();
    assert!(scheduled(&s).is_empty());
    assert!(
        s.state.schedules[0]
            .command
            .as_ref()
            .unwrap()
            .last
            .is_none()
    );
}

#[test]
fn three_commands_that_cannot_start_pause_with_one_notice() {
    let (home, mut s) = active();
    let due = command(
        &mut s,
        json!({"run":"true","cwd":home.path().join("missing")}),
    );
    for n in 0..3 {
        settle(&mut s, due + n * HOUR);
    }
    let failed = runs(&s);
    assert_eq!(failed.len(), 3);
    assert!(
        failed[0].text.contains("\nResult: could not start: "),
        "{}",
        failed[0].text
    );
    let [notice] = notices(&s)[..] else {
        panic!("{:?}", s.state.tickets)
    };
    assert_eq!(
        notice.text,
        format!(
            "Schedule standup paused after three failed runs in a row. Check ticket {}. After fixing the cause, run `kitchen schedule resume -- standup`.",
            crate::state::short(&failed[2].id)
        )
    );
    let paused = s.state.schedules[0].paused.as_deref().unwrap();
    assert!(paused.starts_with("three failed runs in a row; the last could not start"));
    settle(&mut s, due + 9 * HOUR);
    assert_eq!(scheduled(&s).len(), 4);
}

#[test]
fn add_refuses_both_payloads_or_neither_and_a_bad_timeout() {
    let (_home, mut s) = active();
    let refused = |s: &mut Supervisor, args: Value| format!("{:#}", add(s, args).unwrap_err());
    let both = "give exactly one of a ticket text and --run";
    assert_eq!(refused(&mut s, json!({"every":"1h","run":"true"})), both);
    assert_eq!(refused(&mut s, json!({"every":"1h","text":null})), both);
    for timeout in ["5", "0s", "1d", "1.5m"] {
        let args = json!({"every":"1h","text":null,"run":"true","timeout":timeout});
        assert!(refused(&mut s, args).starts_with("--timeout takes"));
    }
    assert!(s.state.schedules.is_empty());
}
