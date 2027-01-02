use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket};
#[derive(Default)]
struct State {
    requests: Vec<Value>,
    ends_on_interrupt: Option<&'static str>,
    empty_completion_items: bool,
    rejected: Vec<String>,
    drop_answer: Option<String>,
    reject_text: Option<String>,
    stall: Option<(String, Duration)>,
    no_models: bool,
    hold_check_ins: bool,
    ignored: Option<String>,
    archived: Vec<String>,
    archived_error: Option<Value>,
    threads: HashMap<String, Vec<Value>>,
    released: Vec<String>,
    saved_at_turn_start: Option<Vec<u8>>,
    /// The threads with a command running. It outlives an interrupted turn, as in Codex.
    commands: Vec<String>,
    /// How often a command is still listed after Codex was asked to end it.
    slow_to_end: usize,
    /// The threads Codex unloaded, as it does with one left idle.
    unloaded: Vec<String>,
    unanswered: Vec<String>,
}
pub struct Server {
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Server {
    pub fn start(path: &Path) -> Self {
        let listener = UnixListener::bind(path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        state
            .lock()
            .unwrap()
            .threads
            .insert("unrelated-user-thread".into(), vec![]);
        let stop = Arc::new(AtomicBool::new(false));
        let s = state.clone();
        let stopped = stop.clone();
        let dir = path.parent().unwrap().to_path_buf();
        let worker = thread::spawn(move || {
            let mut connections = Vec::new();
            while !stopped.load(Ordering::Relaxed) {
                if let Ok((stream, _)) = listener.accept() {
                    let s = s.clone();
                    let stop = stopped.clone();
                    let dir = dir.clone();
                    connections.push(thread::spawn(move || serve(stream, s, stop, dir)));
                }
                thread::sleep(Duration::from_millis(5));
            }
            // A stopped server has closed every connection, as a daemon that exits does.
            for connection in connections {
                let _ = connection.join();
            }
        });
        Self {
            state,
            stop,
            worker: Some(worker),
        }
    }
    pub fn empty_completion_items(&self) {
        self.state.lock().unwrap().empty_completion_items = true;
    }
    /// Lists `model` from now on, as Codex does once a new model ships.
    pub fn release(&self, model: &str) {
        self.state.lock().unwrap().released.push(model.into());
    }
    pub fn complete_on_interrupt(&self) {
        self.state.lock().unwrap().ends_on_interrupt = Some("completed");
    }
    /// Ends a turn it is asked to interrupt, and says so, as Codex does.
    pub fn end_on_interrupt(&self) {
        self.state.lock().unwrap().ends_on_interrupt = Some("interrupted");
    }
    /// The threads where a command runs: one whose text has RUNS_COMMAND starts one.
    pub fn commands(&self) -> Vec<String> {
        self.state.lock().unwrap().commands.clone()
    }
    /// Leaves requests of these `methods` unanswered.
    pub fn leave_unanswered(&self, methods: &[&str]) {
        self.state.lock().unwrap().unanswered = methods.iter().map(|m| (*m).into()).collect();
    }
    pub fn unload(&self, thread: &str) {
        self.state.lock().unwrap().unloaded.push(thread.into());
    }
    pub fn slow_to_end(&self, lists: usize) {
        self.state.lock().unwrap().slow_to_end = lists;
    }
    pub fn saved_manual_turn(&self, thread: &str, text: &str) {
        let mut state = self.state.lock().unwrap();
        let turns = state.threads.get_mut(thread).unwrap();
        turns.push(json!({"id":format!("{thread}-manual-{}", turns.len()),"status":"completed","items":[{"type":"agentMessage","phase":"final_answer","text":text}]}));
    }
    /// Answers archiving an already archived thread with `error` instead of Codex's own.
    pub fn archived_error(&self, error: Value) {
        self.state.lock().unwrap().archived_error = Some(error);
    }
    /// Refuses every turn whose text contains `text`.
    pub fn reject_text(&self, text: &str) {
        self.state.lock().unwrap().reject_text = Some(text.into());
    }
    /// Answers nothing for a while from the next turn whose text contains `text`.
    pub fn stall(&self, text: &str, time: Duration) {
        self.state.lock().unwrap().stall = Some((text.into(), time));
    }
    /// Never answers a turn whose text contains `text`.
    pub fn ignore(&self, text: &str) {
        self.state.lock().unwrap().ignored = Some(text.into());
    }
    /// Whether the model list comes back empty.
    pub fn no_models(&self, none: bool) {
        self.state.lock().unwrap().no_models = none;
    }
    /// Whether windows wait with their check-in until this is off again.
    pub fn hold_check_ins(&self, hold: bool) {
        self.state.lock().unwrap().hold_check_ins = hold;
    }
    /// Starts the next turn whose text contains `text`, then drops the connection unanswered.
    pub fn drop_answer(&self, text: &str) {
        self.state.lock().unwrap().drop_answer = Some(text.into());
    }
    pub fn reject(&self, methods: &[&str]) {
        self.state.lock().unwrap().rejected = methods.iter().map(|m| m.to_string()).collect();
    }
    pub fn forget(&self, thread: &str, turn: &str) {
        self.state
            .lock()
            .unwrap()
            .threads
            .get_mut(thread)
            .unwrap()
            .retain(|t| t["id"] != turn);
    }
    /// The kitchen's `state.json` as it was when the last turn was asked for: what a supervisor
    /// that stopped during that request would leave behind.
    #[allow(dead_code)] // Only the supervisor's unit tests read it.
    pub fn saved_at_turn_start(&self) -> Option<Vec<u8>> {
        self.state.lock().unwrap().saved_at_turn_start.clone()
    }
    pub fn requests(&self) -> Vec<Value> {
        self.state.lock().unwrap().requests.clone()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap();
    }
}
fn send(ws: &mut WebSocket<UnixStream>, v: Value) {
    let _ = ws.send(Message::Text(v.to_string().into()));
}
fn serve(stream: UnixStream, state: Arc<Mutex<State>>, stop: Arc<AtomicBool>, dir: PathBuf) {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut ws = tungstenite::accept(stream).unwrap();
    ws.get_mut()
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let mut pending: Vec<(Instant, String, String)> = vec![];
    let mut connected = true;
    let mut checkins: Vec<(Instant, String)> = vec![];
    // Threads marked unread for a resume; each checks in once its UI process opens it.
    let mut opening: Vec<String> = vec![];
    while !stop.load(Ordering::Relaxed) {
        opening.retain(|tid| {
            if fs::remove_file(dir.join(format!("codex-ui-{tid}"))).is_err() {
                return true;
            }
            checkins.push((Instant::now(), tid.clone()));
            false
        });
        checkins.retain(|(at,tid)| {
            if Instant::now() < *at || state.lock().unwrap().hold_check_ins { return true; }
            send(&mut ws,json!({"method":"thread/readState/changed","params":{"threadId":tid,"readState":{"firstUnread":null,"revision":"ui-read"}}}));
            false
        });
        pending.retain(|(at,tid,id)| {
            if Instant::now()<*at {return true}
            let mut state=state.lock().unwrap();let empty=state.empty_completion_items;let turn=state.threads.get_mut(tid).unwrap().iter_mut().find(|t|t["id"]==*id).unwrap();
            // As when someone presses Esc in its window.
            let esc = turn["items"][0]["text"].as_str().unwrap_or_default().contains("PRESSED_ESC");
            turn["status"]=json!(if esc {"interrupted"} else {"completed"});
            if connected {
                send(&mut ws,json!({"method":"thread/tokenUsage/updated","params":{"threadId":tid,"turnId":id,"tokenUsage":{"last":{"inputTokens":100},"modelContextWindow":1000}}}));
                let mut summary = turn.clone(); if empty { summary["items"] = json!([]); }
                send(&mut ws,json!({"method":"turn/completed","params":{"threadId":tid,"turn":summary}}));
            }
            false
        });
        if !connected {
            if pending.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
            continue;
        }
        let request = match ws.read() {
            Ok(Message::Text(text)) => serde_json::from_str::<Value>(&text).unwrap(),
            Err(tungstenite::Error::Io(e))
                if [ErrorKind::WouldBlock, ErrorKind::TimedOut].contains(&e.kind()) =>
            {
                continue;
            }
            Ok(_) => continue,
            Err(_) => {
                connected = false;
                continue;
            }
        };
        if request.get("id").is_none() {
            continue;
        }
        let p = &request["params"];
        let method = request["method"].as_str().unwrap();
        let shared = &state;
        let mut state = shared.lock().unwrap();
        state.requests.push(request.clone());
        let text = p["input"][0]["text"].as_str().unwrap_or_default();
        let stalled = state.stall.take_if(|(t, _)| text.contains(t.as_str()));
        if let Some((_, time)) = stalled {
            drop(state);
            let started = Instant::now();
            while started.elapsed() < time && !stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(20));
            }
            state = shared.lock().unwrap();
        }
        if (state.ignored.as_ref()).is_some_and(|t| text.contains(t.as_str())) {
            continue;
        }
        if (state.reject_text.as_ref()).is_some_and(|t| text.contains(t.as_str())) {
            let error = json!({"code":-32602,"message":"Input exceeds the maximum length"});
            send(&mut ws, json!({"id":request["id"],"error":error}));
            continue;
        }
        if state.unanswered.iter().any(|m| m == method) {
            continue;
        }
        if method == "turn/start" {
            state.saved_at_turn_start = fs::read(dir.join("state.json")).ok();
        }
        if state.rejected.iter().any(|m| m == method) {
            send(
                &mut ws,
                json!({"id":request["id"],"error":{"code":-32000,"message":format!("rejected {method}")}}),
            );
            continue;
        }
        if method.starts_with("thread/backgroundTerminals/")
            && state.unloaded.iter().any(|t| p["threadId"] == **t)
        {
            let error = json!({"code":-32600,"message":format!("thread not found: {}", p["threadId"].as_str().unwrap())});
            send(&mut ws, json!({"id":request["id"],"error":error}));
            continue;
        }
        // Codex keeps no rollout of an archived thread, so archiving it again fails.
        if method == "thread/archive" {
            let tid = p["threadId"].as_str().unwrap().to_owned();
            if state.archived.contains(&tid) {
                let error = state.archived_error.clone().unwrap_or_else(
                    || json!({"code":-32600,"message":format!("no rollout found for thread id {tid}")}),
                );
                send(&mut ws, json!({"id":request["id"],"error":error}));
                continue;
            }
            state.commands.retain(|t| *t != tid);
            state.archived.push(tid);
        }
        let result = match method {
            "initialize" => json!({}),
            // Codex knows its built-in providers and those in its own config.
            "account/gatewayOAuth/read" => {
                let provider = p["modelProvider"].as_str().unwrap();
                let config = fs::read_to_string(dir.join(".codex/config.toml")).unwrap_or_default();
                if provider != "amazon-bedrock"
                    && !config.contains(&format!("[model_providers.{provider}]"))
                {
                    let error = json!({"code":-32600,"message":"no longer configured","data":{"type":"modelProviderNotConfigured","modelProvider":provider}});
                    send(&mut ws, json!({"id":request["id"],"error":error}));
                    continue;
                }
                json!({"providerId":provider})
            }
            "thread/start" => {
                let id = format!("thread-{}", state.threads.len());
                state.threads.insert(id.clone(), vec![]);
                json!({"thread":{"id":id}})
            }
            "turn/start" => {
                let tid = p["threadId"].as_str().unwrap();
                let turns = state.threads.get_mut(tid).unwrap();
                let id = format!("{tid}-turn-{}", turns.len());
                let text = p["input"][0]["text"].as_str().unwrap();
                let role = turns.is_empty();
                if text.contains("RUNS_COMMAND") {
                    state.commands.push(tid.into());
                }
                let turns = state.threads.get_mut(tid).unwrap();
                let turn = json!({"id":id,"status":if role{"completed"}else{"inProgress"},"items":[{"type":"agentMessage","phase":"final_answer","text":format!("DONE: {text}")}]});
                turns.push(turn.clone());
                if state
                    .drop_answer
                    .as_ref()
                    .is_some_and(|d| text.contains(d.as_str()))
                {
                    state.drop_answer = None;
                    let t = state.threads.get_mut(tid).unwrap().last_mut().unwrap();
                    t["status"] = json!("completed");
                    return;
                }
                send(
                    &mut ws,
                    json!({"method":"turn/started","params":{"threadId":tid,"turn":{"id":id}}}),
                );
                if role {
                    checkins.push((Instant::now() + Duration::from_millis(150), tid.into()));
                    send(
                        &mut ws,
                        json!({"method":"turn/completed","params":{"threadId":tid,"turn":turn}}),
                    );
                } else if text.contains("HUMAN_APPROVAL") {
                    send(
                        &mut ws,
                        json!({"method":"item/autoApprovalReview/completed","params":{"threadId":tid,"turnId":id,"status":"denied"}}),
                    );
                    send(
                        &mut ws,
                        json!({"id":"approval-1","method":"item/commandExecution/requestApproval","params":{"threadId":tid,"turnId":id,"command":"touch /outside SECRET_APPROVAL_SENTINEL","reason":"auto-review deferred to a person"}}),
                    );
                } else {
                    pending.push((
                        Instant::now()
                            + Duration::from_millis(if text.contains("sleep=5") {
                                5000
                            } else if text.contains("sleep=0.6") {
                                600
                            } else {
                                50
                            }),
                        tid.into(),
                        id,
                    ));
                }
                json!({"turn":turn})
            }
            // Two pages, not newest first, with no luna model, a lookalike and a hidden newer sol.
            "model/list" => {
                let page = |ids: &[&str]| {
                    ids.iter()
                        .map(|id| json!({"id":id,"hidden":false}))
                        .collect::<Vec<_>>()
                };
                let mut data = if p["cursor"].is_null() {
                    page(&["gpt-6.1-sol", "gpt-6.2-astra", "gpt-7-sol-preview"])
                } else {
                    page(&["gpt-6.2-sol", "gpt-6-sol", "gpt-6-astra"])
                };
                data.extend(
                    state
                        .released
                        .iter()
                        .map(|id| json!({"id":id,"hidden":false})),
                );
                if state.no_models {
                    data.clear();
                }
                if p["includeHidden"] == true {
                    data.push(json!({"id":"gpt-6.9-sol","hidden":true}));
                }
                json!({"data":data,"nextCursor":if p["cursor"].is_null() { Some("2") } else { None }})
            }
            "thread/resume" => json!({"thread":{"id":p["threadId"]}}),
            "thread/read" => json!({"readState":{"firstUnread":null,"revision":"already-read"}}),
            "thread/readState/update" => {
                assert_eq!(p["expectedRevision"], "already-read");
                assert_eq!(p["operation"]["type"], "unread");
                let tid = p["threadId"].as_str().unwrap();
                let _ = fs::remove_file(dir.join(format!("codex-ui-{tid}")));
                opening.push(tid.into());
                json!({"readState":{"firstUnread":{"type":"threadStart"},"revision":"unread"}})
            }
            "thread/turns/list" => {
                let mut turns = state.threads[p["threadId"].as_str().unwrap()].clone();
                if p["sortDirection"] != "asc" {
                    turns.reverse();
                }
                let start = p["cursor"]
                    .as_str()
                    .and_then(|c| c.parse::<usize>().ok())
                    .unwrap_or(0);
                let end = (start + 2).min(turns.len());
                json!({"data":turns[start..end],"nextCursor":if end < turns.len() { Some(end.to_string()) } else { None }})
            }
            "turn/interrupt" => {
                if let Some(status) = state.ends_on_interrupt {
                    let tid = p["threadId"].as_str().unwrap();
                    let id = p["turnId"].as_str().unwrap();
                    let turn = state
                        .threads
                        .get_mut(tid)
                        .unwrap()
                        .iter_mut()
                        .find(|t| t["id"] == id)
                        .unwrap();
                    turn["status"] = json!(status);
                    send(
                        &mut ws,
                        json!({"method":"turn/completed","params":{"threadId":tid,"turn":turn}}),
                    );
                    pending.retain(|(_, thread, turn)| thread != tid || turn != id);
                }
                json!({})
            }
            // Answered before the command has ended, which only the list tells.
            "thread/backgroundTerminals/clean" => {
                if state.slow_to_end == 0 {
                    state.commands.retain(|t| p["threadId"] != **t);
                }
                json!({})
            }
            "thread/backgroundTerminals/list" => {
                let running = state.commands.iter().filter(|t| p["threadId"] == ***t);
                let data: Vec<_> = running.map(|_| json!({"processId":"1"})).collect();
                if state.slow_to_end > 0 {
                    state.slow_to_end -= 1;
                    if state.slow_to_end == 0 {
                        state.commands.retain(|t| p["threadId"] != **t);
                    }
                }
                json!({"data":data,"nextCursor":null})
            }
            "thread/name/set" | "thread/archive" | "thread/settings/update" => json!({}),
            _ => panic!("unexpected method: {method}"),
        };
        send(&mut ws, json!({"id":request["id"],"result":result}));
    }
}

#[test]
fn handshake_allows_a_scheduled_client_to_resume() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("codex.sock");
    let _server = Server::start(&path);
    let stream = UnixStream::connect(path).unwrap();
    thread::sleep(Duration::from_millis(100));
    let (mut client, _) = tungstenite::client("ws://localhost/", stream).unwrap();
    client.close(None).unwrap();
}
