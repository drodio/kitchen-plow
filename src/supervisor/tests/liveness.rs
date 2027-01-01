use super::*;
use std::os::unix::fs::PermissionsExt;

/// Stands in for tmux: logs each start's subcommand to `calls`, and answers from `panes`, a file of
/// `pane:pid:dead` lines. `list-panes` first prints `list-error`, if that file exists, and fails.
const TMUX: &str = r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
echo "$3" >> calls
case "$3" in
list-panes)
    if [ -e list-error ]; then cat list-error >&2; exit 1; fi
    cat panes ;;
display-message) grep "^$6:" panes || { echo "can't find pane: $6" >&2; exit 1; } ;;
esac
"#;

/// A kitchen of 22 running cooks, each with a ticket in its turn, on the tmux stand-in.
fn cooks() -> (TestHome, Supervisor) {
    let (home, mut s) = active();
    let tmux = home.path().join("tmux");
    fs::write(&tmux, TMUX).unwrap();
    fs::set_permissions(&tmux, fs::Permissions::from_mode(0o755)).unwrap();
    s.host = Box::new(crate::host::Multiplexer::with_program(home.path(), tmux).unwrap());
    let cook = s.state.agents.remove("eng").unwrap();
    let ticket = s.state.tickets.remove(0);
    let mut panes = String::new();
    for i in 1..=22 {
        let mut a = cook.clone();
        a.name = format!("cook-{i}");
        a.execution = format!("execution-{i}");
        a.handle = Handle::Hosted(format!("%{i}:{}", 1000 + i));
        a.active = Some(format!("ticket-{i}"));
        let mailbox = claude::mailbox(home.path(), &a);
        fs::create_dir_all(&mailbox).unwrap();
        fs::write(mailbox.join("ready"), "test").unwrap();
        let mut t = ticket.clone();
        t.id = format!("ticket-{i}");
        t.cook = a.name.clone();
        s.state.tickets.push(t);
        s.state.agents.insert(a.name.clone(), a);
        panes += &format!("%{i}:{}:0\n", 1000 + i);
    }
    fs::write(home.path().join("panes"), panes).unwrap();
    (home, s)
}
/// How many times tmux was started with each of the subcommands that tell who is alive, since the
/// last call.
fn checks(home: &TestHome) -> (usize, usize) {
    let path = home.path().join("calls");
    let calls = fs::read_to_string(&path).unwrap_or_default();
    let _ = fs::remove_file(path);
    let count = |name| calls.lines().filter(|c| *c == name).count();
    (count("list-panes"), count("display-message"))
}
fn exited(agents: &Value, state: impl Fn(&Value) -> (String, bool)) -> Vec<String> {
    let mut names: Vec<_> = (agents.as_array().unwrap().iter().map(state))
        .filter_map(|(name, exited)| exited.then_some(name))
        .collect();
    names.sort();
    names
}

#[test]
fn a_status_starts_tmux_once_to_see_who_is_alive() {
    let (home, mut s) = cooks();
    // One pane is gone, one holds an exited program, and one now runs another process.
    let panes = fs::read_to_string(home.path().join("panes")).unwrap();
    let panes = panes
        .replace("%3:1003:0\n", "")
        .replace("%4:1004:0", "%4:1004:1")
        .replace("%5:1005:0", "%5:2005:0");
    fs::write(home.path().join("panes"), panes).unwrap();
    let gone = ["cook-3", "cook-4", "cook-5"];
    let name = |a: &Value| a["name"].as_str().unwrap().to_owned();

    let v = s.command(&request(json!({"op":"status"}))).unwrap();
    assert_eq!(checks(&home), (1, 0), "status");
    let by_state = |a: &Value| (name(a), a["state"] == "exited");
    assert_eq!(exited(&v["agents"], by_state), gone);

    let v = s
        .command(&request(json!({"op":"status","full":true})))
        .unwrap();
    assert_eq!(checks(&home), (1, 0), "status --full");
    let by_alive = |a: &Value| (name(&a["agent"]), a["alive"] == false);
    assert_eq!(exited(&v["agents"], by_alive), gone);

    let v = s
        .command(&request(json!({"op":"status-metadata"})))
        .unwrap();
    assert_eq!(checks(&home), (1, 0), "status --metadata");
    assert_eq!(exited(&v["agents"], by_state), gone);
}

#[test]
fn a_tick_starts_tmux_once_to_see_who_is_alive() {
    let (home, mut s) = cooks();
    let panes = fs::read_to_string(home.path().join("panes")).unwrap();
    fs::write(
        home.path().join("panes"),
        panes.replace("%7:1007:0\n", "").replace("%9:1009:0\n", ""),
    )
    .unwrap();
    s.tick().unwrap();
    assert_eq!(checks(&home), (1, 0));
    let mut stopped: Vec<_> = (s.state.agents.values())
        .filter(|a| !a.ready)
        .map(|a| a.name.as_str())
        .collect();
    stopped.sort();
    assert_eq!(stopped, ["cook-7", "cook-9"]);
    s.tick().unwrap();
    assert_eq!(checks(&home), (0, 0), "checked again before the next beat");
}

#[test]
fn a_list_tmux_could_not_give_stops_no_cook() {
    let (home, mut s) = cooks();
    fs::write(home.path().join("list-error"), "server exited unexpectedly").unwrap();
    s.tick().unwrap();
    assert_eq!(checks(&home), (1, 22), "each cook is asked about instead");
    assert!(s.state.agents.values().all(|a| a.ready));
    assert!(s.state.reports.is_empty(), "{:?}", s.state.reports);
}

#[test]
fn no_cook_is_alive_once_the_tmux_server_is_gone() {
    for error in [
        "no server running on /tmp/host.sock",
        "error connecting to /tmp/host.sock (No such file or directory)",
    ] {
        let (home, mut s) = cooks();
        fs::write(home.path().join("list-error"), error).unwrap();
        let v = s.command(&request(json!({"op":"status"}))).unwrap();
        assert_eq!(checks(&home), (1, 0), "{error}");
        let by_state = |a: &Value| (a["name"].to_string(), a["state"] == "exited");
        assert_eq!(exited(&v["agents"], by_state).len(), 22, "{error}");
    }
}
