use super::*;
/// A host whose `stop` fails for one handle, the way a stuck pane refuses to close, and whose
/// `close` fails for the handle "host".
struct FakeHost(Option<&'static str>);
impl Host for FakeHost {
    fn start(&mut self, _: &crate::session::Launch) -> Result<String> {
        Ok("fake".into())
    }
    fn alive(&mut self, _: &str) -> bool {
        false
    }
    fn stop(&mut self, handle: &str) -> Result<()> {
        match self.0 {
            Some(stuck) if stuck == handle => bail!("{handle} would not stop"),
            _ => Ok(()),
        }
    }
    fn view(&self, _: &str) -> String {
        "fake".into()
    }
    fn close(&mut self) -> Result<()> {
        if self.0 == Some("host") {
            bail!("the host would not close");
        }
        Ok(())
    }
}
fn fixture() -> (TestHome, Supervisor, codex_mock::Server) {
    let (home, mut s) = active();
    let mut chief = s.state.agents["eng"].clone();
    chief.name = "sous".into();
    chief.backend = Backend::Codex;
    chief.handle = Handle::Hosted("fake".into());
    s.state.agents.clear();
    s.state.agents.insert("sous".into(), chief);
    s.state.tickets.clear();
    fs::create_dir_all(home.path().join("plugin/roles")).unwrap();
    s.host = Box::new(FakeHost(None));
    let path = home.path().join("codex.sock");
    let mock = codex_mock::Server::start(&path);
    s.codex = codex::Runtime::for_test(&path);
    (home, s, mock)
}
fn hire(home: &TestHome, name: &str) -> Request {
    request(json!({"op":"hire","backend":"codex","name":name,"role":"_default","cwd":home.path()}))
}

#[test]
fn lifecycle_history_replays_an_agent_added_and_removed_between_reads() {
    let (home, mut s, mock) = fixture();
    let before = s.command(&Request::Status { full: true }).unwrap();
    let cursor = before["cursor"].as_str().unwrap().to_owned();
    s.command(&hire(&home, "flash")).unwrap();
    s.command(&request(json!({"op":"clock-out","name":"flash"})))
        .unwrap();
    assert!(!s.state.agents.contains_key("flash"));
    let delta = since(&mut s, &cursor).unwrap();
    let events = delta["lifecycle"]
        .as_array()
        .expect("durable lifecycle feed");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["kind"], "hired");
    assert_eq!(events[1]["kind"], "clocked_out");
    for event in events {
        assert_eq!(event["agent"], "flash");
        assert!(uuid::Uuid::parse_str(event["id"].as_str().unwrap()).is_ok());
        assert!(event["at"].as_u64().unwrap() > 0);
    }
    assert_ne!(events[0]["id"], events[1]["id"]);
    let unchanged = since(&mut s, delta["cursor"].as_str().unwrap()).unwrap();
    assert_eq!(unchanged["lifecycle"], json!([]));
    drop(s);
    drop(mock);
    let mut reopened = Supervisor::new(home.path().into(), Box::new(FakeHost(None))).unwrap();
    let replay = reopened.command(&Request::Status { full: true }).unwrap();
    assert_eq!(replay["lifecycle"], delta["lifecycle"]);
}

#[test]
fn rejected_bootstrap_does_not_create_a_source_hire() {
    let (home, mut s, mock) = fixture();
    mock.reject(&["turn/start"]);
    let error = s.command(&hire(&home, "failed")).unwrap_err();
    assert!(
        format!("{error:#}").contains("rejected turn/start"),
        "{error:#}"
    );
    assert!(!s.state.agents.contains_key("failed"));
    assert_eq!(
        s.command(&Request::Status { full: true }).unwrap()["lifecycle"],
        json!([])
    );
    let saved = load(home.path()).unwrap();
    assert!(saved.lifecycle.is_empty());
}

#[test]
fn a_supervisor_stopped_during_a_bootstrap_leaves_the_cook_with_its_hire() {
    let (home, mut s, mock) = fixture();
    s.command(&hire(&home, "flash")).unwrap();
    let hired = s.state.lifecycle.clone();
    assert_eq!(hired.len(), 1);
    let interrupted = mock.saved_at_turn_start().unwrap();
    drop(s);
    fs::write(home.path().join("state.json"), interrupted).unwrap();
    let saved = load(home.path()).unwrap();
    assert!(saved.agents.contains_key("flash"));
    assert_eq!(saved.lifecycle, hired);
}

#[test]
fn resume_recovery_is_not_an_explicit_new_hire() {
    let (home, mut s, _mock) = fixture();
    s.command(&hire(&home, "flash")).unwrap();
    let before = s.state.lifecycle.clone();
    s.fresh_after_resume_failure("flash", None, "fake missing saved session")
        .unwrap();
    assert_eq!(s.state.lifecycle, before);
    assert_eq!(load(home.path()).unwrap().lifecycle, before);
}

#[test]
fn partial_cursor_returns_only_later_roster_changes() {
    let (home, mut s, _mock) = fixture();
    s.command(&hire(&home, "flash")).unwrap();
    let first = s.command(&Request::Status { full: true }).unwrap();
    s.command(&request(json!({"op":"clock-out","name":"flash"})))
        .unwrap();
    let second = since(&mut s, first["cursor"].as_str().unwrap()).unwrap();
    assert_eq!(second["lifecycle"].as_array().unwrap().len(), 1);
    assert_eq!(second["lifecycle"][0]["kind"], "clocked_out");
}

#[test]
fn replacement_records_the_old_roster_exit_before_the_new_hire() {
    let (home, mut s, _mock) = fixture();
    let add = hire(&home, "flash");
    s.command(&add).unwrap();
    let old = s.state.agents.get_mut("flash").unwrap();
    old.prompt = None;
    old.handle = Handle::Hosted("stopped-fake".into());
    s.command(&add).unwrap();
    assert_eq!(s.state.lifecycle.len(), 3);
    assert_eq!(s.state.lifecycle[1].reason, "replaced");
    assert_eq!(
        s.state.lifecycle[1].execution,
        s.state.lifecycle[0].execution
    );
    assert_eq!(s.state.lifecycle[2].kind, LifecycleKind::Hired);
    assert_ne!(
        s.state.lifecycle[2].execution,
        s.state.lifecycle[0].execution
    );
}

#[test]
fn version_eleven_state_without_history_loads_without_fabricated_events() {
    let (home, s) = active();
    let mut old = serde_json::to_value(&s.state).unwrap();
    old["version"] = json!(11);
    old.as_object_mut().unwrap().remove("lifecycle");
    fs::write(
        home.path().join("state.json"),
        serde_json::to_vec(&old).unwrap(),
    )
    .unwrap();
    drop(s);
    let mut reopened = Supervisor::new(home.path().into(), Box::new(FakeHost(None))).unwrap();
    assert!(reopened.state.lifecycle.is_empty());
    assert_eq!(
        reopened.command(&Request::Status { full: true }).unwrap()["lifecycle"],
        json!([])
    );
}

#[test]
fn close_that_keeps_a_stuck_cook_records_the_departures_it_finished() {
    let (home, mut s, _mock) = fixture();
    s.command(&hire(&home, "flash")).unwrap();
    let mut stuck = s.state.agents["flash"].clone();
    stuck.name = "stuck".into();
    stuck.backend = Backend::Claude;
    stuck.handle = Handle::Hosted("stuck".into());
    s.state.agents.insert("stuck".into(), stuck);
    s.state.agents.get_mut("sous").unwrap().backend = Backend::Claude;
    s.host = Box::new(FakeHost(Some("stuck")));
    let closed = s.command(&request(json!({"op":"close"}))).unwrap();
    assert_eq!(closed["stopped"], false, "{closed}");
    let saved = load(home.path()).unwrap();
    assert_eq!(saved.agents.keys().collect::<Vec<_>>(), ["stuck"]);
    let last = saved.lifecycle.last().unwrap();
    assert_eq!(
        (last.agent.as_str(), &last.kind, last.reason.as_str()),
        ("flash", &LifecycleKind::ClockedOut, "clocked_out")
    );
}

/// The only kitchen `kitchen ls` finds beside `home`.
fn listed(home: &TestHome) -> Value {
    crate::project::list(home.root.path()).unwrap()["kitchens"][0].clone()
}

#[test]
fn a_close_that_keeps_its_kitchen_lists_it_as_closed() {
    let (home, mut s, _mock) = fixture();
    let sous = s.state.agents.get_mut("sous").unwrap();
    sous.backend = Backend::Claude;
    sous.handle = Handle::Hosted("stuck".into());
    s.host = Box::new(FakeHost(Some("stuck")));
    s.opened(json!({})).unwrap();
    assert_eq!(listed(&home)["lifecycle"], "running");
    let closed = s.command(&request(json!({"op":"close"}))).unwrap();
    assert_eq!(closed["deleted"], false, "{closed}");
    assert_eq!(listed(&home)["lifecycle"], "closed");
}

#[test]
fn a_suspend_or_close_cut_off_partway_is_not_listed_as_running() {
    for (op, lifecycle) in [("suspend", "suspended"), ("close", "closed")] {
        let (home, mut s, _mock) = fixture();
        s.host = Box::new(FakeHost(Some("host")));
        s.opened(json!({})).unwrap();
        s.command(&request(json!({"op":op}))).unwrap_err();
        assert_eq!(listed(&home)["lifecycle"], lifecycle, "{op}");
    }
}

#[test]
fn only_a_sous_with_a_saved_conversation_is_listed_as_resumable() {
    let (home, mut s, _mock) = fixture();
    let transcript = home.root.path().join("sous.jsonl");
    let sous = s.state.agents.get_mut("sous").unwrap();
    sous.backend = Backend::Claude;
    sous.session = Some("saved".into());
    sous.transcript = Some(transcript.clone());
    s.save().unwrap();
    assert_eq!(listed(&home)["resumable"], false, "its file is missing");
    std::fs::write(&transcript, "{}\n").unwrap();
    assert_eq!(listed(&home)["resumable"], true);
    // Codex keeps its own conversations, so there is no file to look for.
    std::fs::remove_file(&transcript).unwrap();
    s.state.agents.get_mut("sous").unwrap().backend = Backend::Codex;
    s.save().unwrap();
    assert_eq!(listed(&home)["resumable"], true);
    s.state.agents.get_mut("sous").unwrap().session = None;
    s.save().unwrap();
    assert_eq!(listed(&home)["resumable"], false);
    s.state.agents.clear();
    s.save().unwrap();
    assert_eq!(listed(&home)["resumable"], false);
}
