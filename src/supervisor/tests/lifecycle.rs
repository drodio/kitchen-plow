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
