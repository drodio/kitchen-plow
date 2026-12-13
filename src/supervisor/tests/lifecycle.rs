use super::*;
struct FakeHost;
impl Host for FakeHost {
    fn start(&mut self, _: &crate::session::Launch) -> Result<String> {
        Ok("fake".into())
    }
    fn alive(&mut self, _: &str) -> bool {
        false
    }
    fn stop(&mut self, _: &str) -> Result<()> {
        Ok(())
    }
    fn view(&self, _: &str) -> String {
        "fake".into()
    }
    fn close(&mut self) -> Result<()> {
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
    s.host = Box::new(FakeHost);
    let path = home.path().join("codex.sock");
    let mock = codex_mock::Server::start(&path);
    s.codex = codex::Runtime::for_test(&path);
    (home, s, mock)
}

#[test]
fn lifecycle_history_replays_an_agent_added_and_removed_between_reads() {
    let (home, mut s, mock) = fixture();
    let before = s.command(&Request::Status { full: true }).unwrap();
    let cursor = before["cursor"].as_str().unwrap().to_owned();
    s.command(&request(
        json!({"op":"hire","backend":"codex","name":"flash","role":"_default","cwd":home.path()}),
    ))
    .unwrap();
    s.command(&request(json!({"op":"clock-out","name":"flash"})))
        .unwrap();
    assert!(!s.state.agents.contains_key("flash"));
    let delta = s
        .command(&Request::StatusChanges {
            since: Some(cursor),
            tickets: vec![],
        })
        .unwrap();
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
    let unchanged = s
        .command(&Request::StatusChanges {
            since: Some(delta["cursor"].as_str().unwrap().into()),
            tickets: vec![],
        })
        .unwrap();
    assert_eq!(unchanged["lifecycle"], json!([]));
    drop(s);
    drop(mock);
    let mut reopened = Supervisor::new(home.path().into(), Box::new(FakeHost)).unwrap();
    let replay = reopened.command(&Request::Status { full: true }).unwrap();
    assert_eq!(replay["lifecycle"], delta["lifecycle"]);
}

#[test]
fn rejected_bootstrap_does_not_create_a_source_hire() {
    let (home, mut s, mock) = fixture();
    mock.reject(&["turn/start"]);
    assert!(s.command(&request(json!({"op":"hire","backend":"codex","name":"failed","role":"_default","cwd":home.path()}))).is_err());
    assert!(!s.state.agents.contains_key("failed"));
    assert_eq!(
        s.command(&Request::Status { full: true }).unwrap()["lifecycle"],
        json!([])
    );
    let saved = load(home.path()).unwrap();
    assert!(saved.lifecycle.is_empty());
}

#[test]
fn resume_recovery_is_not_an_explicit_new_hire() {
    let (home, mut s, _mock) = fixture();
    s.command(&request(
        json!({"op":"hire","backend":"codex","name":"flash","role":"_default","cwd":home.path()}),
    ))
    .unwrap();
    let before = s.state.lifecycle.clone();
    s.fresh_after_resume_failure("flash", None, "fake missing saved session")
        .unwrap();
    assert_eq!(s.state.lifecycle, before);
    assert_eq!(load(home.path()).unwrap().lifecycle, before);
}

#[test]
fn ticket_scoped_status_omits_unrelated_lifecycle_history() {
    let (home, mut s, _mock) = fixture();
    s.command(&request(
        json!({"op":"hire","backend":"codex","name":"flash","role":"_default","cwd":home.path()}),
    ))
    .unwrap();
    s.state.tickets.push(
        serde_json::from_value(
            json!({"id":"probe","cook":"flash","text":"read","status":"completed"}),
        )
        .unwrap(),
    );
    let scoped = s
        .command(&Request::StatusChanges {
            since: None,
            tickets: vec!["probe".into()],
        })
        .unwrap();
    assert_eq!(scoped["tickets"].as_array().unwrap().len(), 1);
    assert_eq!(scoped["lifecycle"], json!([]));
}

#[test]
fn partial_cursor_returns_only_later_roster_changes() {
    let (home, mut s, _mock) = fixture();
    s.command(&request(
        json!({"op":"hire","backend":"codex","name":"flash","role":"_default","cwd":home.path()}),
    ))
    .unwrap();
    let first = s.command(&Request::Status { full: true }).unwrap();
    s.command(&request(json!({"op":"clock-out","name":"flash"})))
        .unwrap();
    let second = s
        .command(&Request::StatusChanges {
            since: Some(first["cursor"].as_str().unwrap().into()),
            tickets: vec![],
        })
        .unwrap();
    assert_eq!(second["lifecycle"].as_array().unwrap().len(), 1);
    assert_eq!(second["lifecycle"][0]["kind"], "clocked_out");
}

#[test]
fn replacement_records_the_old_roster_exit_before_the_new_hire() {
    let (home, mut s, _mock) = fixture();
    let add = request(
        json!({"op":"hire","backend":"codex","name":"flash","role":"_default","cwd":home.path()}),
    );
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
fn version_eight_state_without_history_loads_without_fabricated_events() {
    let (home, s, mock) = fixture();
    let mut old = serde_json::to_value(&s.state).unwrap();
    old["version"] = json!(8);
    old.as_object_mut().unwrap().remove("lifecycle");
    fs::write(
        home.path().join("state.json"),
        serde_json::to_vec(&old).unwrap(),
    )
    .unwrap();
    drop(s);
    drop(mock);
    let mut reopened = Supervisor::new(home.path().into(), Box::new(FakeHost)).unwrap();
    assert!(reopened.state.lifecycle.is_empty());
    assert_eq!(
        reopened.command(&Request::Status { full: true }).unwrap()["lifecycle"],
        json!([])
    );
}
