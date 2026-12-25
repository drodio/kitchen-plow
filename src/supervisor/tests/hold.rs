use super::*;

/// An idle, ready cook with one queued ticket, and its mailbox.
fn waiting() -> (TestHome, Supervisor, PathBuf) {
    let (home, mut s) = active();
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.busy, a.active, a.prompt, a.ticket_prompt) = (false, None, None, None);
    s.state.tickets[0].status = "queued".into();
    let mailbox = home.path().join("agents/main-session/mailbox");
    (home, s, mailbox)
}
fn hold(s: &mut Supervisor, id: &str) -> Value {
    s.command(&request(json!({"op":"hold","id":id}))).unwrap()
}

/// `name`'s turn `prompt` starts, with t1 if `ticket`, and its mod says it was taken.
fn turn(s: &mut Supervisor, name: &str, prompt: &str, ticket: bool) {
    let tickets = if ticket { vec!["t1"] } else { vec![] };
    let (prompt, attempt) = (Some(prompt), None);
    s.event(
        name,
        Lifecycle::Prompt {
            prompt,
            tickets,
            attempt,
        },
    );
    if ticket {
        let (ticket, taken) = ("t1".into(), Taken::Accepted);
        s.event(name, Lifecycle::Delivery { ticket, taken });
    }
}
fn end(s: &mut Supervisor, name: &str, prompt: &str) {
    let (text, silent) = ("done".into(), false);
    s.event(
        name,
        Lifecycle::Finished {
            prompt,
            text,
            silent,
        },
    );
}

#[test]
fn a_ticket_posted_but_not_yet_taken_counts_as_handed_over() {
    let (_home, mut s, mailbox) = waiting();
    s.tick().unwrap();
    assert!(mailbox.join("t1.json").exists());
    assert_eq!(hold(&mut s, "stop")["handed_over"][0]["ticket"], "t1");
    // A stalled one is queued again, yet its mod can still take it.
    s.state.tickets[0].status = "queued".into();
    assert_eq!(hold(&mut s, "stop")["handed_over"][0]["ticket"], "t1");
}

#[test]
fn a_hold_file_that_cannot_be_read_holds() {
    let (home, mut s, mailbox) = waiting();
    fs::write(home.path().join("hold.json"), "{").unwrap();
    s.tick().unwrap();
    assert!(!mailbox.join("t1.json").exists());
    let status = s.command(&request(json!({"op":"status"}))).unwrap();
    assert_eq!(status["delivery"]["delivering"], false);
    assert_eq!(status["delivery"]["holds"], Value::Null);
    // Neither command may guess what it said.
    for op in ["hold", "lift-hold"] {
        let e = s.command(&request(json!({"op":op,"id":"stop"})));
        assert!(e.is_err(), "{op}");
    }
    assert_eq!(fs::read(home.path().join("hold.json")).unwrap(), b"{");
}

#[test]
fn a_hold_keeps_reports_from_the_sous_until_it_is_lifted() {
    let (home, mut s, _) = waiting();
    s.state.tickets.clear();
    s.state.agents.insert("sous".into(), serde_json::from_value(json!({"name":"sous","role":"sous","cwd":home.path(),"execution":"sous-session","handle":{"Terminal":platform::Process::capture(std::process::id()).unwrap()},"socket":null,"ready":true,"busy":false})).unwrap());
    s.state
        .untracked("eng", "k".into(), "news".into(), "completed");
    let mailbox = home.path().join("agents/sous-session/mailbox");
    let posts = || {
        let names = fs::read_dir(&mailbox).unwrap().map(|e| e.unwrap().path());
        names
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .count()
    };
    hold(&mut s, "stop");
    s.tick().unwrap();
    assert_eq!(posts(), 0);
    s.command(&request(json!({"op":"lift-hold","id":"stop"})))
        .unwrap();
    s.tick().unwrap();
    assert_eq!(posts(), 1);
}

#[test]
fn a_hold_takes_back_a_report_the_sous_has_not_taken() {
    for running in [true, false] {
        let (home, mut s, _) = waiting();
        s.state.tickets.clear();
        s.state.agents.insert("sous".into(), serde_json::from_value(json!({"name":"sous","role":"sous","cwd":home.path(),"execution":"sous-session","handle":{"Terminal":platform::Process::capture(std::process::id()).unwrap()},"socket":null,"ready":true,"busy":true})).unwrap());
        for (key, text) in [("k1", "taken"), ("k2", "waiting"), ("k3", "read")] {
            s.state
                .untracked("eng", key.into(), text.into(), "completed");
        }
        s.tick().unwrap();
        // Read with `kitchen reports`, which leaves its post waiting.
        s.state.reports[2].acknowledged = true;
        let mailbox = home.path().join("agents/sous-session/mailbox");
        let ids: Vec<_> = s.state.reports.iter().map(|r| r.id.clone()).collect();
        let post = |i: usize, end: &str| {
            let id = &ids[i];
            mailbox.join(format!("report-{id}-sous-session.{end}"))
        };
        let (claimed, unclaimed) = (post(0, "claimed"), post(1, "json"));
        fs::rename(post(0, "json"), &claimed).unwrap();
        assert!(unclaimed.exists());

        if running {
            hold(&mut s, "stop");
        } else {
            s.save().unwrap();
            let request = request(json!({"op":"hold","id":"stop"}));
            hold_stopped(home.path(), &request).unwrap();
        }
        assert!(!unclaimed.exists(), "running: {running}");
        assert!(!post(2, "json").exists(), "running: {running}");
        assert!(claimed.exists(), "one already taken is left alone");
        s.tick().unwrap();
        assert!(!unclaimed.exists());

        s.command(&request(json!({"op":"lift-hold","id":"stop"})))
            .unwrap();
        s.tick().unwrap();
        assert!(unclaimed.exists(), "it goes out after the hold");
        assert!(!post(2, "json").exists(), "a read one doesn't");
    }
}

#[test]
fn a_hold_that_cannot_take_a_report_back_is_not_confirmed() {
    let (home, mut s, _) = waiting();
    let mut sous = s.state.agents["eng"].clone();
    (sous.name, sous.execution) = ("sous".into(), "sous-session".into());
    s.state.agents.insert("sous".into(), sous);
    // A folder in the report's place can't be removed as a file, whoever runs the test.
    let post = home
        .path()
        .join("agents/sous-session/mailbox/report-r1-sous-session.json");
    fs::create_dir_all(&post).unwrap();
    let ask = request(json!({"op":"hold","id":"stop"}));
    let e = format!("{:#}", s.command(&ask).unwrap_err());
    assert!(e.contains("the hold is saved, but"), "{e}");
    // Nothing goes out meanwhile, and asking again confirms it once the report is gone.
    assert!(!crate::hold::delivering(home.path(), &s.state));
    fs::remove_dir(&post).unwrap();
    assert_eq!(hold(&mut s, "stop")["held"], "stop");
}

#[test]
fn asking_again_names_a_ticket_that_has_finished_since() {
    let (_home, mut s, _) = waiting();
    s.tick().unwrap();
    assert_eq!(hold(&mut s, "stop")["handed_over"][0]["ticket"], "t1");
    turn(&mut s, "eng", "p1", true);
    end(&mut s, "eng", "p1");
    assert_eq!(s.state.tickets[0].status, "completed");
    assert_eq!(hold(&mut s, "stop")["handed_over"][0]["ticket"], "t1");
    // Another stop's hold is its own, and by then nothing was out.
    assert_eq!(hold(&mut s, "later")["handed_over"], json!([]));
}

#[test]
fn a_hold_names_the_ticket_the_sous_is_working_on_until_that_turn_ends() {
    let (_home, mut s, _) = waiting();
    s.state.tickets[0].cook = "sous".into();
    let mut sous = s.state.agents.remove("eng").unwrap();
    sous.name = "sous".into();
    s.state.agents.insert("sous".into(), sous);
    s.tick().unwrap();
    turn(&mut s, "sous", "p1", true);
    assert_eq!(s.state.tickets[0].status, "completed");
    assert_eq!(hold(&mut s, "during")["handed_over"][0]["ticket"], "t1");

    end(&mut s, "sous", "p1");
    assert_eq!(hold(&mut s, "after")["handed_over"], json!([]));
    // A turn someone typed isn't that ticket's.
    turn(&mut s, "sous", "p2", false);
    assert_eq!(hold(&mut s, "typed")["handed_over"], json!([]));
}

#[test]
fn a_hold_names_a_released_ticket_until_its_turn_ends() {
    let (_home, mut s, _) = waiting();
    s.tick().unwrap();
    turn(&mut s, "eng", "p1", true);
    s.command(&request(json!({"op":"release","name":"eng"})))
        .unwrap();
    assert_eq!(s.state.tickets[0].status, "interrupted");
    assert_eq!(hold(&mut s, "during")["handed_over"][0]["ticket"], "t1");
    end(&mut s, "eng", "p1");
    assert_eq!(hold(&mut s, "after")["handed_over"], json!([]));
}

#[test]
fn a_hold_starts_no_scheduled_run_and_one_runs_after_it() {
    let (home, mut s, _) = waiting();
    s.state.tickets.clear();
    let ran = home.path().join("ran");
    s.command(&request(json!({"op":"schedule-add","name":"job","every":"1h","to":"eng","run":format!("echo x >> '{}'", ran.display())}))).unwrap();
    s.command(&request(
        json!({"op":"schedule-add","name":"standup","every":"1h","to":"eng","text":"hello"}),
    ))
    .unwrap();
    let due = s.state.schedules[0].next_run + 5 * 3600;
    hold(&mut s, "stop");
    s.fire_schedules(due).unwrap();
    assert!(s.runs.is_empty());
    assert!(s.state.tickets.is_empty());
    s.command(&request(json!({"op":"lift-hold","id":"stop"})))
        .unwrap();
    s.fire_schedules(due).unwrap();
    assert_eq!(s.runs.len(), 1);
    assert_eq!(s.state.tickets.len(), 1);
}
