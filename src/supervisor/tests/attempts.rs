use super::*;
use crate::attempt::{EndedBy, Outcome, Reply, Standing};

const EXECUTION: &str = "main-session";

/// eng, idle and hosted, with t1 queued for it by this build; its mailbox.
fn waiting() -> (TestHome, Supervisor, PathBuf) {
    let (home, mut s) = active();
    let mailbox = idle_with_queued_ticket(&mut s);
    s.state.tickets[0].uid = Some("k/one".into());
    s.state.tickets[0].queued_at = Some(1_798_000_000);
    let a = s.state.agents.get_mut("eng").unwrap();
    a.handle = Handle::Hosted("pane".into());
    s.host = Box::new(CountingHost(Default::default(), true));
    (home, s, mailbox)
}
fn hook(s: &mut Supervisor, event: &str, turn: &str, text: &str) {
    let name = s.state.agents.keys().next().unwrap().clone();
    let execution = s.state.agents[&name].execution.clone();
    s.hook(&json!({"execution":execution,"payload":{"session_id":execution,"hook_event_name":event,"prompt_id":turn,"prompt":text,"last_assistant_message":text}}), &format!("{event}-{turn}"));
}
/// The mod claims the delivery `key` and its turn starts; returns the prompt it was given.
fn take(s: &mut Supervisor, mailbox: &Path, key: &str, turn: &str) -> String {
    let post = mailbox.join(format!("{key}.json"));
    let posted: Value = serde_json::from_slice(&fs::read(&post).unwrap()).unwrap();
    fs::rename(post, mailbox.join(format!("{key}.claimed"))).unwrap();
    let text = posted["text"].as_str().unwrap().to_owned();
    hook(s, "UserPromptSubmit", turn, &text);
    fs::write(mailbox.join(format!("{key}.accepted")), "").unwrap();
    text
}
fn saved(s: &Supervisor) -> Supervisor {
    let mut next = Supervisor::new(
        s.home.clone(),
        Box::new(CountingHost(Default::default(), true)),
    )
    .unwrap();
    next.login = || Ok(());
    next
}
/// The supervisor is killed, with its agent if `agent_too`, and the next one starts.
fn killed(s: Supervisor, agent_too: bool) -> Supervisor {
    let mut next = saved(&s);
    drop(s);
    next.host = Box::new(CountingHost(Default::default(), !agent_too));
    next.sort_saved().unwrap();
    next.tick().unwrap();
    next
}
fn posts(mailbox: &Path) -> Vec<String> {
    let mut names: Vec<_> = (fs::read_dir(mailbox).into_iter().flatten().flatten())
        .map(|e| e.file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".json"))
        .collect();
    names.sort();
    names
}
fn resend(s: &mut Supervisor) -> Result<Value> {
    s.command(&request(json!({"op":"resend","ticket":"t1"})))
}
fn withdraw(s: &mut Supervisor) -> Result<Value> {
    s.command(&request(json!({"op":"withdraw","ticket":"t1"})))
}
fn outcomes(s: &Supervisor) -> Vec<Outcome> {
    (s.state.tickets[0].attempts.iter())
        .map(|a| a.outcome)
        .collect()
}
fn ended_by(s: &Supervisor) -> Vec<Option<EndedBy>> {
    (s.state.tickets[0].attempts.iter())
        .map(|a| a.ended_by)
        .collect()
}
fn answers(s: &Supervisor) -> Vec<(Option<u32>, &str)> {
    (s.state.reports.iter().filter(|r| r.outcome == "completed"))
        .map(|r| (r.attempt, r.text.as_str()))
        .collect()
}

#[test]
fn an_attempt_is_saved_before_the_runtime_is_called() {
    let (_home, mut s, mailbox) = waiting();
    // Nothing can be posted, so what is on disk was written before the post was tried.
    fs::write(mailbox.join("t1.json"), "").unwrap();
    s.tick().unwrap();
    let on_disk = load(&s.home).unwrap();
    let attempt = &on_disk.tickets[0].attempts[0];
    assert_eq!(attempt.outcome, Outcome::Prepared);
    assert_eq!(attempt.execution.as_deref(), Some(EXECUTION));
    assert!(attempt.prepared_at.is_some());
}

#[test]
fn a_supervisor_killed_at_each_point_leaves_the_ticket_as_its_record_proves() {
    // Before the attempt is saved: still waiting, and delivered once.
    let (_home, s, mailbox) = waiting();
    s.save().unwrap();
    let s = killed(s, false);
    assert_eq!(posts(&mailbox), ["t1.json"]);
    assert_eq!(outcomes(&s), [Outcome::Prepared]);

    // Saved, and the runtime never called: nothing proves that, so nothing is sent.
    let (_home, mut s, mailbox) = waiting();
    s.state.tickets[0].prepare(EXECUTION, 1);
    s.state.tickets[0].status = "delivering".into();
    s.state.agents.get_mut("eng").unwrap().active = Some("t1".into());
    s.save().unwrap();
    let s = killed(s, false);
    assert_eq!(standing(&s), Standing::Uncertain);
    assert!(posts(&mailbox).is_empty());

    // Posted and never claimed, with the agent gone: taking the post back proves it.
    let (_home, mut s, _) = waiting();
    s.tick().unwrap();
    let s = killed(s, true);
    assert_eq!(standing(&s), Standing::Waiting);
    assert_eq!(outcomes(&s), [Outcome::Withdrawn]);
    assert_eq!(ended_by(&s), [Some(EndedBy::Restart)]);

    // Taken, and killed before that was saved.
    let (_home, mut s, mailbox) = waiting();
    s.tick().unwrap();
    fs::rename(mailbox.join("t1.json"), mailbox.join("t1.claimed")).unwrap();
    let s = killed(s, true);
    assert_eq!(standing(&s), Standing::Uncertain);
    assert_eq!(s.state.reports[0].outcome, "interrupted");

    // Working when both went.
    let (_home, mut s, mailbox) = waiting();
    s.tick().unwrap();
    take(&mut s, &mailbox, "t1", "p2");
    s.tick().unwrap();
    assert_eq!(standing(&s), Standing::Running);
    let s = killed(s, true);
    assert_eq!(standing(&s), Standing::Uncertain);

    // Working, and only the supervisor went: left with its agent, whose answer finishes it.
    let (_home, mut s, mailbox) = waiting();
    s.tick().unwrap();
    take(&mut s, &mailbox, "t1", "p2");
    s.tick().unwrap();
    let mut s = killed(s, false);
    assert_eq!(standing(&s), Standing::Running);
    hook(&mut s, "Stop", "p2", "done");
    assert_eq!(standing(&s), Standing::Finished);
    assert_eq!(answers(&s), [(Some(1), "done")]);

    // Finished, with its event still waiting to be read.
    let (_home, mut s, mailbox) = waiting();
    s.tick().unwrap();
    take(&mut s, &mailbox, "t1", "p2");
    s.tick().unwrap();
    fs::write(s.home.join("events/1.json"), json!({"execution":EXECUTION,"payload":{"session_id":EXECUTION,"hook_event_name":"Stop","prompt_id":"p2","last_assistant_message":"done"}}).to_string()).unwrap();
    let s = killed(s, true);
    assert_eq!(standing(&s), Standing::Finished);
    assert_eq!(answers(&s), [(Some(1), "done")]);
}

#[test]
fn an_error_after_the_runtime_took_a_ticket_leaves_it_uncertain() {
    // `refused` is what an older mod wrote, for an error too.
    for file in ["unknown", "refused"] {
        let (_home, mut s, mailbox) = waiting();
        s.tick().unwrap();
        take(&mut s, &mailbox, "t1", "p2");
        fs::remove_file(mailbox.join("t1.accepted")).unwrap();
        fs::write(mailbox.join(format!("t1.{file}")), "Error: socket closed").unwrap();
        for _ in 0..3 {
            s.tick().unwrap();
        }
        assert_eq!(standing(&s), Standing::Uncertain, "{file}");
        assert_eq!(outcomes(&s), [Outcome::Unknown]);
        assert!(posts(&mailbox).is_empty());
        // It had run after all, and its answer is this ticket's.
        hook(&mut s, "Stop", "p2", "done");
        assert_eq!(standing(&s), Standing::Finished);
        assert_eq!(answers(&s), [(Some(1), "done")]);
        assert_eq!(s.state.tickets[0].status, "completed");
    }
}

#[test]
fn an_agy_answer_after_a_send_that_failed_is_kept_with_its_ticket() {
    let (_home, mut s, _) = waiting();
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.backend, a.session) = (Backend::Agy, Some("conversation".into()));
    // No agy server answers here, so the send fails.
    s.tick().unwrap();
    assert_eq!(standing(&s), Standing::Uncertain);
    // agy had taken it, and names the turn by the delivery.
    s.event("eng", Lifecycle::TurnStarted("t1".into()));
    s.event(
        "eng",
        Lifecycle::TurnFinished {
            id: "t1".into(),
            outcome: "completed".into(),
            text: "done".into(),
            silent: false,
            ended_by: None,
        },
    );
    assert_eq!(standing(&s), Standing::Finished);
    assert_eq!(answers(&s), [(Some(1), "done")]);
    assert!(resend(&mut s).is_err());
}

#[test]
fn a_ticket_kitchen_took_back_is_not_one_claude_refused() {
    let (_home, mut s, mailbox) = waiting();
    s.tick().unwrap();
    let a = s.state.agents.get_mut("eng").unwrap();
    assert!(requeue_unclaimed(&s.home, a, &mut s.state.tickets));
    s.state.agents.get_mut("eng").unwrap().busy = false;
    s.tick().unwrap();
    let refuse = |s: &mut Supervisor, key: &str| {
        let post = mailbox.join(format!("{key}.json"));
        fs::rename(post, mailbox.join(format!("{key}.claimed"))).unwrap();
        fs::write(mailbox.join(format!("{key}.not_submitted")), "dropped").unwrap();
        s.tick().unwrap();
    };
    refuse(&mut s, "t1-2");
    assert_eq!(posts(&mailbox), ["t1-3.json"]);
    refuse(&mut s, "t1-3");
    assert!(posts(&mailbox).is_empty());
    assert_eq!(standing(&s), Standing::Failed);
    let refused = &s.state.reports.last().unwrap().text;
    assert!(refused.starts_with("Claude refused the ticket twice"));
}

#[test]
fn a_withdrawal_that_fails_is_no_proof() {
    use std::os::unix::fs::PermissionsExt;
    let (_home, mut s, mailbox) = waiting();
    s.tick().unwrap();
    // The post stays where the mod could still claim it.
    fs::set_permissions(&mailbox, fs::Permissions::from_mode(0o500)).unwrap();
    s.settle("eng", "agent process exited");
    fs::set_permissions(&mailbox, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(posts(&mailbox), ["t1.json"]);
    assert_eq!(standing(&s), Standing::Uncertain);
    s.tick().unwrap();
    assert_eq!(posts(&mailbox), ["t1.json"]);
}

#[test]
fn a_ticket_sent_again_runs_once_more_and_its_answer_is_kept() {
    let (_home, mut s, mailbox) = waiting();
    let mut later = s.state.tickets[0].clone();
    (later.id, later.uid) = ("t2".into(), Some("k/two".into()));
    s.state.tickets.push(later);
    s.tick().unwrap();
    let first = take(&mut s, &mailbox, "t1", "p2");
    assert!(!first.contains("Sent again"), "{first}");
    s.tick().unwrap();
    let running = resend(&mut s).unwrap_err();
    assert!(running.to_string().contains("still with eng"), "{running}");
    s.state.agents.get_mut("eng").unwrap().paused = Some("hold t2".into());
    hook(&mut s, "Interrupt", "p2", "");
    assert_eq!(standing(&s), Standing::Uncertain);

    // It had waited in the queue before it was sent.
    s.state.tickets[0].attempts[0].prepared_at = Some(1_798_003_600);
    // Two presses, one more attempt, ahead of the ticket that was queued after it.
    for _ in 0..2 {
        assert_eq!(resend(&mut s).unwrap()["attempt"], 2);
    }
    assert_eq!(outcomes(&s), [Outcome::Interrupted, Outcome::Queued]);
    s.state.agents.get_mut("eng").unwrap().paused = None;
    s.tick().unwrap();
    assert_eq!(posts(&mailbox), ["t1-2.json"]);
    let again = take(&mut s, &mailbox, "t1-2", "p3");
    assert!(
        again.starts_with("Kitchen ticket t1\nFrom: sous\nSent again (attempt 2): an earlier attempt may have run in full or in part. It was first sent on 2026-12-23 05:26 UTC."),
        "{again}"
    );
    assert!(again.ends_with("\nwork"), "{again}");
    s.tick().unwrap();
    hook(&mut s, "Stop", "p3", "done");
    assert_eq!(answers(&s), [(Some(2), "done")]);
    let t = &s.state.tickets[0];
    assert_eq!(
        (
            t.id.as_str(),
            t.uid.as_deref(),
            t.queued_at,
            t.text.as_str()
        ),
        ("t1", Some("k/one"), Some(1_798_000_000), "work")
    );
    let finished = resend(&mut s).unwrap_err();
    assert!(finished.to_string().contains("has finished"), "{finished}");
}

/// t1's first turn runs on after its ticket was let go, and t1 was sent again.
fn sent_again_while_the_first_may_answer() -> (TestHome, Supervisor, PathBuf) {
    let (home, mut s, mailbox) = waiting();
    s.tick().unwrap();
    // Claimed, with no word since: kitchen stops waiting for it.
    fs::rename(mailbox.join("t1.json"), mailbox.join("t1.claimed")).unwrap();
    s.command(&request(json!({"op":"release","name":"eng"})))
        .unwrap();
    assert_eq!(standing(&s), Standing::Uncertain);
    s.state.agents.get_mut("eng").unwrap().paused = Some("not yet".into());
    resend(&mut s).unwrap();
    (home, s, mailbox)
}

#[test]
fn an_answer_that_comes_before_the_second_attempt_is_sent_cancels_it() {
    let (_home, mut s, mailbox) = sent_again_while_the_first_may_answer();
    hook(
        &mut s,
        "UserPromptSubmit",
        "p2",
        "Kitchen ticket t1\nFrom: sous\nwork",
    );
    hook(&mut s, "Stop", "p2", "late");
    assert_eq!(answers(&s), [(Some(1), "late")]);
    assert_eq!(outcomes(&s), [Outcome::Completed, Outcome::Dropped]);
    s.state.agents.get_mut("eng").unwrap().paused = None;
    s.tick().unwrap();
    assert!(posts(&mailbox).is_empty());
    assert_eq!(standing(&s), Standing::Finished);
}

#[test]
fn an_answer_that_comes_while_the_second_attempt_is_unclaimed_takes_it_back() {
    let (_home, mut s, mailbox) = sent_again_while_the_first_may_answer();
    s.state.agents.get_mut("eng").unwrap().paused = None;
    s.tick().unwrap();
    assert_eq!(posts(&mailbox), ["t1-2.json"]);
    hook(
        &mut s,
        "UserPromptSubmit",
        "p2",
        "Kitchen ticket t1\nFrom: sous\nwork",
    );
    hook(&mut s, "Stop", "p2", "late");
    s.tick().unwrap();
    s.tick().unwrap();
    assert!(posts(&mailbox).is_empty(), "{:?}", posts(&mailbox));
    assert_eq!(answers(&s), [(Some(1), "late")]);
    assert_eq!(s.state.tickets[0].status, "completed");
    let a = &s.state.agents["eng"];
    assert!(a.active.is_none() && !a.busy);
}

#[test]
fn two_attempts_that_both_answer_are_both_kept_and_said_to_have_run_twice() {
    let (_home, mut s, mailbox) = sent_again_while_the_first_may_answer();
    s.state.agents.get_mut("eng").unwrap().paused = None;
    s.tick().unwrap();
    hook(
        &mut s,
        "UserPromptSubmit",
        "p2",
        "Kitchen ticket t1\nFrom: sous\nwork",
    );
    let again = fs::read_to_string(mailbox.join("t1-2.json")).unwrap();
    fs::rename(mailbox.join("t1-2.json"), mailbox.join("t1-2.claimed")).unwrap();
    hook(&mut s, "Stop", "p2", "first");
    let again: Value = serde_json::from_str(&again).unwrap();
    hook(
        &mut s,
        "UserPromptSubmit",
        "p3",
        again["text"].as_str().unwrap(),
    );
    fs::write(mailbox.join("t1-2.accepted"), "").unwrap();
    s.tick().unwrap();
    hook(&mut s, "Stop", "p3", "second");
    let answers = answers(&s);
    assert_eq!(answers[0], (Some(1), "first"));
    assert_eq!(answers[1].0, Some(2));
    assert!(
        answers[1].1.starts_with("second\n\nAnother attempt"),
        "{answers:?}"
    );
    assert!(answers[1].1.contains("done twice"), "{answers:?}");
}

#[test]
fn a_ticket_an_archived_answer_belongs_to_is_never_sent() {
    let archived = |line: Value| {
        let (home, s, mailbox) = waiting();
        fs::write(s.home.join("archive.jsonl"), format!("{line}\n")).unwrap();
        s.save().unwrap();
        (home, killed(s, false), mailbox)
    };
    let report = |uid: Option<&str>| json!({"archived_at":1,"report":{"id":"r","cook":"eng","ticket":"t1","ticket_uid":uid,"text":"done","outcome":"completed","acknowledged":true,"sent_to":null}});
    let (_home, s, mailbox) = archived(report(Some("k/one")));
    assert_eq!(standing(&s), Standing::Finished);
    assert!(posts(&mailbox).is_empty() && s.state.reports.is_empty());
    // The same eight characters on another ticket's answer say nothing about this one.
    let (_home, _s, mailbox) = archived(report(Some("k/other")));
    assert_eq!(posts(&mailbox), ["t1.json"]);
}

type Archive<'a> = &'a dyn Fn(&Path);
#[test]
fn a_ticket_is_not_sent_when_the_archive_leaves_doubt() {
    let old = |archive: Archive, uid: Option<&str>| {
        let (home, mut s, mailbox) = waiting();
        s.state.tickets[0].uid = uid.map(Into::into);
        archive(&s.home.join("archive.jsonl"));
        s.save().unwrap();
        (home, killed(s, false), mailbox)
    };
    let line =
        r#"{"archived_at":1,"ticket":{"id":"t1","cook":"eng","text":"","status":"completed"}}"#;
    let clash = |path: &Path| fs::write(path, line).unwrap();
    let unreadable = |path: &Path| fs::create_dir(path).unwrap();
    // An archive that can't be read leaves the same doubt about a ticket with an identity.
    let cases: [(Archive, _); 3] = [
        (&clash, None),
        (&unreadable, None),
        (&unreadable, Some("k/one")),
    ];
    for (archive, uid) in cases {
        let (_home, mut s, mailbox) = old(archive, uid);
        assert_eq!(standing(&s), Standing::Uncertain);
        assert!(posts(&mailbox).is_empty());
        assert!(s.state.reports[0].text.contains("kitchen resend t1"));
        // Asked for by name, it goes, also when the supervisor restarts first.
        resend(&mut s).unwrap();
        s.save().unwrap();
        killed(s, false);
        assert_eq!(posts(&mailbox), ["t1-2.json"]);
    }
    let other = |path: &Path| fs::write(path, line.replace("t1", "t9")).unwrap();
    let (_home, s, mailbox) = old(&other, None);
    assert_eq!(posts(&mailbox), ["t1.json"]);
    assert_eq!(standing(&s), Standing::Running);
}

/// The sous's ticket t1, from the kitchen at /k/asker, taken in turn p2.
fn asked_by_a_peer() -> (TestHome, Supervisor) {
    let (home, mut s, _) = waiting();
    let mut sous = s.state.agents.remove("eng").unwrap();
    (sous.name, sous.execution) = ("sous".into(), "sous-session".into());
    s.state.agents.insert("sous".into(), sous);
    let t = &mut s.state.tickets[0];
    (t.cook, t.origin) = ("sous".into(), Some("/k/asker".into()));
    s.tick().unwrap();
    let mailbox = s.home.join("agents/sous-session/mailbox");
    take(&mut s, &mailbox, "t1", "p2");
    s.tick().unwrap();
    assert_eq!(s.state.tickets[0].status, "completed");
    (home, s)
}
fn replying(s: &mut Supervisor, to: &str, taken: bool) -> Value {
    let op = json!({"op":"replying","ticket":"t1","to":to,"taken":taken});
    s.command(&request(op)).unwrap()
}

#[test]
fn a_sous_ticket_is_finished_by_its_turn_or_by_a_reply_that_arrived() {
    // Its status says completed from the start of the turn, so that isn't what decides.
    let (_home, s) = asked_by_a_peer();
    assert_eq!(standing(&s), Standing::Running);
    let s = killed(s, true);
    assert_eq!(standing(&s), Standing::Uncertain);

    let (_home, mut s) = asked_by_a_peer();
    hook(&mut s, "Stop", "p2", "I will look into it");
    assert_eq!(standing(&s), Standing::Finished);

    // Cut off before the other kitchen had it, also once the turn is over.
    let (_home, mut s) = asked_by_a_peer();
    assert_eq!(replying(&mut s, "/k/someone-else", true)["known"], false);
    assert_eq!(replying(&mut s, "/k/asker", false)["known"], true);
    hook(&mut s, "Stop", "p2", "answered");
    let mut s = killed(s, true);
    assert_eq!(standing(&s), Standing::Uncertain);
    replying(&mut s, "/k/asker", true);
    assert_eq!(standing(&s), Standing::Finished);
    assert_eq!(s.state.tickets[0].attempts[0].reply, Some(Reply::Taken));
}

#[test]
fn a_ticket_is_not_given_to_anyone_else() {
    let (_home, mut s, _) = waiting();
    s.tick().unwrap();
    s.settle("eng", "gone");
    s.state.agents.remove("eng");
    s.state.tickets[0].status = "interrupted".into();
    s.state.tickets[0].settle(Outcome::Interrupted);
    let error = resend(&mut s).unwrap_err().to_string();
    assert!(
        error.contains("eng is no longer in this kitchen"),
        "{error}"
    );
}

#[test]
fn an_uncertain_ticket_waits_a_week_for_someone_to_decide() {
    let (_home, mut s, _) = waiting();
    s.tick().unwrap();
    s.state.tickets[0].settle(Outcome::Unknown);
    s.state.report("t1", "cut off".into(), "interrupted");
    s.state.reports.clear();
    s.state.agents.get_mut("eng").unwrap().active = None;
    let at = s.state.tickets[0].finished_at.unwrap();
    assert!(s.state.prune(at + 6 * 24 * 3600).tickets.is_empty());
    assert_eq!(s.state.prune(at + 8 * 24 * 3600).tickets.len(), 1);
}

#[test]
fn status_says_where_each_ticket_stands() {
    let (_home, mut s, _) = waiting();
    let status = s.command(&request(json!({"op":"status","full":true})));
    let status = status.unwrap();
    assert_eq!(status["tickets"][0]["standing"], "waiting");
    assert_eq!(status["tickets"][0]["uid"], "k/one");
}

#[test]
fn a_sous_turn_that_ended_before_its_acceptance_was_read_is_finished() {
    let (_home, mut s, _) = waiting();
    let mut sous = s.state.agents.remove("eng").unwrap();
    (sous.name, sous.execution) = ("sous".into(), "sous-session".into());
    s.state.agents.insert("sous".into(), sous);
    s.state.tickets[0].cook = "sous".into();
    s.tick().unwrap();
    let mailbox = s.home.join("agents/sous-session/mailbox");
    take(&mut s, &mailbox, "t1", "p2");
    hook(&mut s, "Stop", "p2", "done");
    assert_eq!(outcomes(&s), [Outcome::Completed]);
    s.tick().unwrap();
    assert_eq!(
        (standing(&s), outcomes(&s)),
        (Standing::Finished, vec![Outcome::Completed])
    );
}
#[test]
fn a_resend_proven_unsent_leaves_the_first_attempt_uncertain() {
    let (_home, mut s, mailbox) = waiting();
    s.tick().unwrap();
    take(&mut s, &mailbox, "t1", "p2");
    s.tick().unwrap();
    hook(&mut s, "Interrupt", "p2", "");
    assert_eq!(standing(&s), Standing::Uncertain);
    s.state.agents.get_mut("eng").unwrap().paused = None;
    resend(&mut s).unwrap();
    s.tick().unwrap();
    for key in ["t1-2", "t1-3"] {
        fs::rename(
            mailbox.join(format!("{key}.json")),
            mailbox.join(format!("{key}.claimed")),
        )
        .unwrap();
        fs::write(
            mailbox.join(format!("{key}.not_submitted")),
            "a prompt hook dropped it",
        )
        .unwrap();
        s.tick().unwrap();
    }
    assert_eq!(
        (standing(&s), outcomes(&s)),
        (
            Standing::Uncertain,
            vec![
                Outcome::Interrupted,
                Outcome::NotSubmitted,
                Outcome::NotSubmitted
            ]
        )
    );
}
#[test]
fn a_ticket_that_quotes_a_resent_one_is_still_answered() {
    let (_home, mut s, mailbox) = waiting();
    s.state.tickets[0].text = "look at this:\nSent again (attempt 5): an earlier attempt".into();
    s.tick().unwrap();
    take(&mut s, &mailbox, "t1", "p2");
    s.tick().unwrap();
    hook(&mut s, "Stop", "p2", "done");
    assert_eq!(
        (standing(&s), answers(&s)),
        (Standing::Finished, vec![(Some(1), "done")])
    );
}
#[test]
fn a_released_turn_holds_up_a_resend_until_the_cook_starts_another() {
    let (_home, mut s, mailbox) = waiting();
    s.tick().unwrap();
    take(&mut s, &mailbox, "t1", "p2");
    s.tick().unwrap();
    s.command(&request(json!({"op":"release","name":"eng"})))
        .unwrap();
    let refused = resend(&mut s).unwrap_err().to_string();
    assert!(refused.contains("give it another ticket"), "{refused}");
    let next = json!({"op":"ticket","name":"eng","text":"next"});
    let next = s.command(&request(next)).unwrap()["ticket"].clone();
    s.tick().unwrap();
    take(&mut s, &mailbox, next.as_str().unwrap(), "p3");
    assert_eq!(resend(&mut s).unwrap()["attempt"], 2);
}

#[test]
fn a_first_attempt_that_answers_after_the_second_also_says_it_ran_twice() {
    // A silent answer isn't told to anyone, but work done twice is.
    for late in ["first", "SILENT"] {
        let (_home, mut s, mailbox) = sent_again_while_the_first_may_answer();
        s.state.agents.get_mut("eng").unwrap().paused = None;
        s.tick().unwrap();
        take(&mut s, &mailbox, "t1-2", "p3");
        s.tick().unwrap();
        hook(&mut s, "Stop", "p3", "second");
        let first = "Kitchen ticket t1\nFrom: sous\nwork";
        hook(&mut s, "UserPromptSubmit", "p2", first);
        hook(&mut s, "Stop", "p2", late);
        let answers = answers(&s);
        assert_eq!(answers[0], (Some(2), "second"));
        assert_eq!(answers[1].0, Some(1));
        assert!(answers[1].1.contains("done twice"), "{answers:?}");
        assert!(!s.state.reports.last().unwrap().acknowledged);
    }
}
#[test]
fn an_attempt_is_read_only_from_the_line_kitchen_writes_it_on() {
    let read = |text: &str| {
        let event = json!({"execution":"s","payload":{"session_id":"s","hook_event_name":"UserPromptSubmit","prompt_id":"p","prompt":text}});
        match claude::decode(&event, "k").unwrap().kind {
            Lifecycle::Prompt { attempt, .. } => attempt,
            _ => unreachable!(),
        }
    };
    let note = "Sent again (attempt 2): an earlier attempt may have run";
    for reply in [
        "",
        "Reply when ready: kitchen ticket sous\n",
        "Notice: information only.",
    ] {
        let reply = if reply.starts_with("Notice") {
            format!("{}\n", claude::NOTICE)
        } else {
            reply.into()
        };
        let head = format!("Kitchen ticket t1\nFrom: sous\n{reply}");
        assert_eq!(read(&format!("{head}{note}\nwork")), Some(2), "{head}");
        assert_eq!(read(&format!("{head}look at:\n{note}")), None, "{head}");
    }
}
#[test]
fn a_released_turn_ends_with_its_session() {
    let released = |backend| {
        let (home, mut s, _) = waiting();
        s.state.tickets[0].prepare(EXECUTION, 1);
        s.state.tickets[0].accepted(Some("p2".into()));
        s.state.tickets[0].status = "delivered".into();
        let a = s.state.agents.get_mut("eng").unwrap();
        (a.backend, a.session) = (backend, Some("c1".into()));
        (a.active, a.prompt) = (Some("t1".into()), Some("p2".into()));
        s.free("eng", "released by the sous", EndedBy::Release);
        let refused = resend(&mut s).unwrap_err().to_string();
        assert!(refused.contains("may still be running"), "{refused}");
        (home, s)
    };
    // The process exits, checked in or not.
    for ready in [true, false] {
        let (_home, mut s) = released(Backend::Agy);
        let a = s.state.agents.get_mut("eng").unwrap();
        (a.ready, a.startup_deadline) = (ready, Some(crate::pause::now() + 30));
        s.host = Box::new(CountingHost(Default::default(), false));
        s.last_liveness = None;
        s.tick().unwrap();
        assert_eq!(resend(&mut s).unwrap()["attempt"], 2, "{ready}");
    }
    // Hermes runs under the supervisor, so a new one has no turn of the old one's.
    let (_home, mut s) = released(Backend::Hermes);
    s.sort_saved().unwrap();
    assert_eq!(resend(&mut s).unwrap()["attempt"], 2);
}

#[test]
fn a_hold_keeps_a_resent_ticket_back_and_names_one_already_posted() {
    let (_home, mut s, mailbox) = sent_again_while_the_first_may_answer();
    s.state.agents.get_mut("eng").unwrap().paused = None;
    let hold = |s: &mut Supervisor, op: &str| {
        let answer = s.command(&request(json!({"op":op,"id":"stop"}))).unwrap();
        answer["handed_over"].as_array().map(Vec::len)
    };
    assert_eq!(hold(&mut s, "hold"), Some(0));
    s.tick().unwrap();
    assert!(posts(&mailbox).is_empty());
    assert_eq!(outcomes(&s), [Outcome::Interrupted, Outcome::Queued]);
    hold(&mut s, "lift-hold");
    s.tick().unwrap();
    assert_eq!(posts(&mailbox), ["t1-2.json"]);
    // The hold takes back reports, never a ticket's post.
    assert_eq!(hold(&mut s, "hold"), Some(1));
    s.tick().unwrap();
    assert_eq!(posts(&mailbox), ["t1-2.json"]);
}

#[test]
fn a_ticket_ended_while_its_resend_waits_is_told_again() {
    let (_home, s, _) = waiting();
    fs::create_dir(s.home.join("archive.jsonl")).unwrap();
    s.save().unwrap();
    let mut s = killed(s, false);
    assert_eq!(s.state.reports.len(), 1);
    s.state.agents.get_mut("eng").unwrap().paused = Some("not yet".into());
    resend(&mut s).unwrap();
    s.interrupt("eng", "cook clocked out", EndedBy::ClockOut);
    assert_eq!(s.state.tickets[0].status, "interrupted");
    assert_eq!(standing(&s), Standing::Uncertain);
    assert_eq!(s.state.reports.len(), 2);
    assert_eq!(s.state.reports[1].text, "cook clocked out");
}
#[test]
fn a_restarted_cook_has_no_released_turn_left() {
    struct Restarts;
    impl Host for Restarts {
        fn start(&mut self, _: &crate::session::Launch) -> Result<String> {
            Ok("new".into())
        }
        fn alive(&mut self, handle: &str) -> bool {
            handle == "new"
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
    let (home, mut s, mailbox) = waiting();
    s.tick().unwrap();
    take(&mut s, &mailbox, "t1", "p2");
    s.tick().unwrap();
    s.command(&request(json!({"op":"release","name":"eng"})))
        .unwrap();
    resend(&mut s).unwrap_err();
    let transcript = home.root.path().join("saved.jsonl");
    fs::write(&transcript, "").unwrap();
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.session, a.transcript) = (Some("saved".into()), Some(transcript));
    let project = json!({"name":"test","cwd":s.home});
    fs::write(s.home.join("project.json"), project.to_string()).unwrap();
    claude::install(&s.home, &std::env::current_exe().unwrap()).unwrap();
    s.host = Box::new(Restarts);
    s.login = || Ok(());
    s.resume_agent("eng", None).unwrap();
    let a = s.state.agents.get_mut("eng").unwrap();
    assert_eq!(a.session.as_deref(), Some("saved"));
    (a.ready, a.startup_deadline) = (true, None);
    assert_eq!(resend(&mut s).unwrap()["attempt"], 2);
}

#[test]
fn a_withdrawn_ticket_never_goes_out_and_tells_nobody() {
    let (_home, mut s, mailbox) = waiting();
    let answer = json!({"withdrawn":"t1","cook":"eng"});
    assert_eq!(withdraw(&mut s).unwrap(), answer);
    // Asked again after a lost answer, it says the same and adds nothing.
    assert_eq!(withdraw(&mut s).unwrap(), answer);
    s.tick().unwrap();
    // The next supervisor doesn't send it either.
    let mut s = killed(s, false);
    assert!(posts(&mailbox).is_empty());
    assert_eq!(standing(&s), Standing::Failed);
    assert_eq!(outcomes(&s), [Outcome::Withdrawn]);
    assert!(s.state.reports.is_empty());
    assert_eq!(withdraw(&mut s).unwrap(), answer);

    // Only someone asking for it by name sends it, as a ticket that never ran.
    resend(&mut s).unwrap();
    s.tick().unwrap();
    let prompt = take(&mut s, &mailbox, "t1-2", "turn");
    assert!(!prompt.contains("Sent again"), "{prompt}");
}

#[test]
fn a_ticket_that_has_gone_out_is_not_withdrawn() {
    let (_home, mut s, mailbox) = waiting();
    let refused = |s: &mut Supervisor, why: &str| {
        let before = serde_json::to_value(&s.state).unwrap();
        let error = withdraw(s).unwrap_err().to_string();
        assert!(error.contains(why), "{error}");
        assert_eq!(serde_json::to_value(&s.state).unwrap(), before);
    };
    // Posted, whether its agent has claimed it or not.
    s.tick().unwrap();
    refused(&mut s, "already gone to eng");
    assert_eq!(posts(&mailbox), ["t1.json"]);
    // Shown as queued again while the post waits for a mod that stopped taking tickets.
    s.state.tickets[0].status = "queued".into();
    refused(&mut s, "already gone to eng");
    s.state.tickets[0].status = "delivering".into();
    take(&mut s, &mailbox, "t1", "turn");
    s.tick().unwrap();
    refused(&mut s, "already gone to eng");
    hook(&mut s, "Stop", "turn", "done");
    assert_eq!(answers(&s), [(Some(1), "done")]);
    refused(&mut s, "has finished");
    let unknown = s.command(&request(json!({"op":"withdraw","ticket":"t"})));
    assert!(unknown.unwrap_err().to_string().contains("unknown ticket"));
}

#[test]
fn withdrawing_a_resend_leaves_the_first_attempt_uncertain() {
    let (_home, mut s, mailbox) = waiting();
    s.tick().unwrap();
    take(&mut s, &mailbox, "t1", "turn");
    let mut s = killed(s, true);
    assert_eq!(standing(&s), Standing::Uncertain);
    resend(&mut s).unwrap();
    withdraw(&mut s).unwrap();
    assert_eq!(outcomes(&s), [Outcome::Interrupted, Outcome::Withdrawn]);
    assert_eq!(standing(&s), Standing::Uncertain);
}

#[test]
fn a_withdrawn_ticket_from_before_identities_is_known_never_to_have_run() {
    let (_home, mut s, _) = waiting();
    s.state.tickets[0].uid = None;
    withdraw(&mut s).unwrap();
    assert_eq!(standing(&s), Standing::Failed);
}

/// t1 with its cook: its turn started, or only claimed if not `started`.
fn taken(started: bool) -> (TestHome, Supervisor, PathBuf) {
    let (home, mut s, mailbox) = waiting();
    s.tick().unwrap();
    if started {
        take(&mut s, &mailbox, "t1", "p2");
        s.tick().unwrap();
    } else {
        fs::rename(mailbox.join("t1.json"), mailbox.join("t1.claimed")).unwrap();
    }
    (home, s, mailbox)
}
/// Leaves the hook `event` for turn p2 to be read by the next supervisor.
fn unread(s: &Supervisor, event: &str) {
    fs::write(s.home.join("events/1.json"), json!({"execution":EXECUTION,"payload":{"session_id":EXECUTION,"hook_event_name":event,"prompt_id":"p2","last_assistant_message":"done"}}).to_string()).unwrap();
}

#[test]
fn a_ticket_cut_off_with_its_supervisor_or_agent_says_restart() {
    for started in [true, false] {
        let (_home, s, _) = taken(started);
        let s = killed(s, true);
        assert_eq!(standing(&s), Standing::Uncertain);
        assert_eq!(ended_by(&s), [Some(EndedBy::Restart)], "{started}");
        let shown = serde_json::to_value(&load(&s.home).unwrap().tickets[0]).unwrap();
        assert_eq!(shown["attempts"][0]["ended_by"], "restart");
    }
    // Claude gave an error for it as it went, read while the agent is being settled or before.
    for read_first in [true, false] {
        let (_home, mut s, mailbox) = taken(false);
        fs::write(mailbox.join("t1.unknown"), "Error: socket closed").unwrap();
        if read_first {
            s = killed(s, true);
        } else {
            s.settle(
                "eng",
                "agent restarted; the interrupted turn was not resent",
            );
        }
        let said = &s.state.reports[0].text;
        assert!(said.contains("Claude gave an error"), "{said}");
        assert_eq!(ended_by(&s), [Some(EndedBy::Restart)], "{read_first}");
    }
    // Saved, and killed before anything was posted.
    let (_home, mut s, _) = waiting();
    s.state.tickets[0].prepare(EXECUTION, 1);
    s.state.tickets[0].status = "delivering".into();
    s.state.agents.get_mut("eng").unwrap().active = Some("t1".into());
    s.save().unwrap();
    assert_eq!(ended_by(&killed(s, false)), [Some(EndedBy::Restart)]);
}

#[test]
fn a_ticket_someone_stopped_never_says_restart_even_after_one() {
    // Esc, heard at once or only by the next supervisor.
    let (_home, mut s, _) = taken(true);
    hook(&mut s, "Interrupt", "p2", "");
    assert_eq!(ended_by(&s), [Some(EndedBy::Interrupt)]);
    s.save().unwrap();
    assert_eq!(ended_by(&killed(s, true)), [Some(EndedBy::Interrupt)]);
    let (_home, s, _) = taken(true);
    unread(&s, "Interrupt");
    assert_eq!(ended_by(&killed(s, true)), [Some(EndedBy::Interrupt)]);

    for started in [true, false] {
        let (_home, mut s, _) = taken(started);
        s.command(&request(json!({"op":"release","name":"eng"})))
            .unwrap();
        assert_eq!(ended_by(&s), [Some(EndedBy::Release)], "{started}");
        assert_eq!(ended_by(&killed(s, true)), [Some(EndedBy::Release)]);

        let (_home, mut s, _) = taken(started);
        s.command(&request(json!({"op":"clock-out","name":"eng"})))
            .unwrap();
        assert_eq!(ended_by(&s), [Some(EndedBy::ClockOut)], "{started}");
    }
    // Posted, and taken back before Claude claimed it.
    for (op, by) in [
        ("release", EndedBy::Release),
        ("clock-out", EndedBy::ClockOut),
    ] {
        let (_home, mut s, _) = waiting();
        s.tick().unwrap();
        s.command(&request(json!({"op":op,"name":"eng"}))).unwrap();
        assert_eq!(outcomes(&s), [Outcome::Withdrawn]);
        assert_eq!(ended_by(&s), [Some(by)]);
    }
}

#[test]
fn a_ticket_the_runtime_gave_an_error_for_says_delivery() {
    let (_home, mut s, mailbox) = taken(false);
    fs::write(mailbox.join("t1.unknown"), "Error: socket closed").unwrap();
    s.tick().unwrap();
    assert_eq!(standing(&s), Standing::Uncertain);
    assert_eq!(ended_by(&s), [Some(EndedBy::Delivery)]);
    // Refused, which kitchen reads only once its agent has gone.
    let (_home, mut s, mailbox) = taken(false);
    fs::write(mailbox.join("t1.not_submitted"), "dropped").unwrap();
    s.settle("eng", "agent process exited");
    assert_eq!(outcomes(&s), [Outcome::NotSubmitted]);
    assert_eq!(ended_by(&s), [Some(EndedBy::Delivery)]);
    // No agy server answers here, so the send fails.
    let (_home, mut s, _) = waiting();
    let a = s.state.agents.get_mut("eng").unwrap();
    (a.backend, a.session) = (Backend::Agy, Some("conversation".into()));
    s.tick().unwrap();
    assert_eq!(ended_by(&s), [Some(EndedBy::Delivery)]);
}

#[test]
fn a_turn_kitchen_stopped_itself_does_not_say_someone_did() {
    // A backend tells of such an end as it does of an Esc, and that is read before the agent goes.
    let (_home, mut s, _) = taken(true);
    s.state.cut_off("eng", EndedBy::ClockOut);
    hook(&mut s, "Interrupt", "p2", "");
    assert_eq!(ended_by(&s), [Some(EndedBy::ClockOut)]);
    // Codex can't tell later why a turn was cut off, so nothing is claimed.
    let (_home, mut s, _) = taken(true);
    let found = crate::codex::finished(&json!({"id":"p2","status":"interrupted","items":[]}));
    s.event("eng", found.unwrap());
    assert_eq!(standing(&s), Standing::Uncertain);
    assert_eq!(ended_by(&s), [None]);
}

#[test]
fn a_ticket_that_was_answered_or_failed_was_not_cut_off() {
    let (_home, s, _) = taken(true);
    unread(&s, "Stop");
    let s = killed(s, true);
    assert_eq!(standing(&s), Standing::Finished);
    assert_eq!(ended_by(&s), [None]);
    // Released, and answered after all.
    let (_home, mut s, _) = taken(true);
    s.command(&request(json!({"op":"release","name":"eng"})))
        .unwrap();
    hook(&mut s, "Stop", "p2", "late");
    assert_eq!(answers(&s), [(Some(1), "late")]);
    assert_eq!(ended_by(&s), [None]);
}

#[test]
fn a_ticket_from_before_causes_were_saved_has_none() {
    let (_home, mut s, _) = taken(true);
    hook(&mut s, "Interrupt", "p2", "");
    let mut old = crate::protocol::stamp_state(&s.state).unwrap();
    old["version"] = json!(18);
    let attempt = old["tickets"][0]["attempts"][0].as_object_mut().unwrap();
    attempt.remove("ended_by").unwrap();
    s.state = crate::protocol::read_state(old, "state file").unwrap();
    s.save().unwrap();
    let s = killed(s, true);
    assert_eq!(standing(&s), Standing::Uncertain);
    assert_eq!(ended_by(&s), [None]);
}

#[test]
fn a_press_that_names_the_attempt_it_saw_adds_only_one() {
    let (_home, s, mailbox) = taken(true);
    let mut s = killed(s, true);
    let after = |s: &mut Supervisor, n: u32| {
        let asked = json!({"op":"resend-after","ticket":"t1","after":n});
        s.command(&request(asked)).unwrap()
    };
    let queued = json!({"ticket":"t1","cook":"eng","status":"queued","attempt":2});
    assert_eq!(after(&mut s, 1), queued);
    assert_eq!(after(&mut s, 1), queued);

    // The second runs, and is cut off too, before the same press comes again.
    s.host = Box::new(CountingHost(Default::default(), true));
    fs::create_dir_all(&mailbox).unwrap();
    fs::write(mailbox.join("ready"), "").unwrap();
    s.state.agents.get_mut("eng").unwrap().ready = true;
    s.tick().unwrap();
    assert_eq!(after(&mut s, 1)["status"], "delivering");
    take(&mut s, &mailbox, "t1-2", "p3");
    s.tick().unwrap();
    let mut s = killed(s, true);
    assert_eq!(
        after(&mut s, 1),
        json!({"ticket":"t1","cook":"eng","status":"interrupted","attempt":2})
    );
    assert_eq!(standing(&s), Standing::Uncertain);
    assert_eq!(ended_by(&s), [Some(EndedBy::Restart); 2]);
    // One that saw the second adds a third.
    assert_eq!(after(&mut s, 2)["attempt"], 3);
}

#[test]
fn a_turn_that_could_not_be_stopped_is_still_open_to_another_cause() {
    struct WontStop;
    impl Host for WontStop {
        fn start(&mut self, _: &crate::session::Launch) -> Result<String> {
            unreachable!()
        }
        fn alive(&mut self, _: &str) -> bool {
            true
        }
        fn stop(&mut self, _: &str) -> Result<()> {
            bail!("would not stop")
        }
        fn view(&self, _: &str) -> String {
            String::new()
        }
        fn close(&mut self) -> Result<()> {
            Ok(())
        }
    }
    for backend in [Backend::Claude, Backend::Agy] {
        let (_home, mut s, _) = taken(true);
        s.host = Box::new(WontStop);
        s.state.agents.get_mut("eng").unwrap().backend = backend;
        let refused = s.command(&request(json!({"op":"clock-out","name":"eng"})));
        assert!(refused.unwrap_err().to_string().contains("would not stop"));
        assert_eq!(standing(&s), Standing::Running);
        hook(&mut s, "Interrupt", "p2", "");
        assert_eq!(ended_by(&s), [Some(EndedBy::Interrupt)], "{backend:?}");
    }
    // A suspend says so of an agent it stopped, and only of that.
    for (host, by) in [
        (Box::new(WontStop) as Box<dyn Host>, None),
        (
            Box::new(CountingHost(Default::default(), true)),
            Some(EndedBy::Restart),
        ),
    ] {
        let (_home, mut s, _) = taken(true);
        s.host = host;
        s.state.agents.get_mut("eng").unwrap().backend = Backend::Agy;
        s.command(&request(json!({"op":"suspend"}))).unwrap();
        s.state = load(&s.home).unwrap();
        assert_eq!(ended_by(&s), [by]);
    }
    // A sous that stays where it is because it could not be stopped for its move.
    let (_home, mut s, _) = taken(true);
    s.host = Box::new(WontStop);
    let mut sous = s.state.agents.remove("eng").unwrap();
    (sous.name, sous.role) = ("sous".into(), "sous".into());
    s.state.tickets[0].cook = "sous".into();
    let mut other = sous.clone();
    other.backend = Backend::Codex;
    s.state.agents.insert("sous".into(), sous);
    s.state.lead_switch = Some(crate::state::LeadSwitch {
        phase: crate::state::SwitchPhase::Stopping,
        other: Box::new(other),
        interrupted: false,
        unstopped: false,
        process: None,
    });
    s.step_lead_switch().unwrap();
    assert!(s.state.lead_switch.is_none(), "kept");
    hook(&mut s, "Interrupt", "p2", "");
    assert_eq!(ended_by(&s), [Some(EndedBy::Interrupt)]);
}
