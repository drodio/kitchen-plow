//! An agent's conversation as plain turns, for `kitchen transcript`: what was said to it and what
//! it said, read from the file its CLI saves. Tool calls, their output, thinking and text the CLI
//! adds by itself are left out. The supervisor only says where the file is (`Source`): these files
//! reach hundreds of megabytes, so the command reads them itself.
use crate::session::Backend;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

/// Most turns in one answer; `more` says the rest wait behind its cursor.
const MAX_TURNS: usize = 500;

/// Where an agent's conversation is saved, as the supervisor answers `Request::Transcript`.
#[derive(Debug, Serialize, Deserialize)]
pub struct Source {
    pub agent: String,
    pub backend: Backend,
    pub session: Option<String>,
    /// The saved file, for Claude.
    pub path: Option<PathBuf>,
    /// The CODEX_HOME whose `sessions` folder holds the file, for Codex.
    pub codex_home: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Serialize)]
struct Turn {
    /// `user` for what was said to the agent (a person's words, tickets, reports), else `assistant`.
    role: &'static str,
    text: String,
    /// As the CLI saved it: RFC 3339, UTC.
    time: String,
}

/// The turns after `since`, and the cursor to pass next time. Without `since` there are none, only
/// the cursor for now. A cursor from another conversation reads the current one from its start, but
/// for what was said before the first read: that can be an older conversation put back. A cursor from
/// a version that kept no time can't tell, so on another conversation it starts at the end.
pub fn read(source: &Source, since: Option<&str>) -> Result<Value> {
    match source.backend {
        Backend::Agy => bail!("UNSUPPORTED: kitchen can't read an agy cook's conversation"),
        Backend::Hermes => bail!("UNSUPPORTED: kitchen can't read a Hermes cook's conversation"),
        Backend::Claude | Backend::Codex => {}
    }
    let now = Utc::now().timestamp_millis();
    let since = since.map(Cursor::parse).transpose()?;
    let answer = |turns: Vec<Turn>, cursor: Option<String>, more: bool| json!({"agent": source.agent, "turns": turns, "cursor": cursor, "more": more});
    // Nothing is saved until the first turn. The cursor given still stands.
    let kept = since.as_ref().map(Cursor::to_string);
    let begin = |session: &str| {
        let first = Some(now);
        Cursor {
            session,
            first,
            offset: 0,
        }
        .to_string()
    };
    let Some(session) = source.session.as_deref() else {
        // No session is named `-`, so whichever starts is read from its start.
        let start = kept.unwrap_or_else(|| begin("-"));
        return Ok(answer(vec![], Some(start), false));
    };
    let Some(path) = saved(source, session)? else {
        // From the start, once there is a file.
        return Ok(answer(
            vec![],
            Some(kept.unwrap_or_else(|| begin(session))),
            false,
        ));
    };
    let mut file = File::open(&path).with_context(|| path.display().to_string())?;
    let end = last_line_end(&mut file)?;
    let (first, start) = match since {
        // A file shorter than the cursor was replaced; what it holds may have been read before.
        Some(c) if c.session == session => (c.first, c.offset.min(end)),
        Some(Cursor {
            first: Some(first), ..
        }) => (Some(first), 0),
        // The first read, or a cursor that can't say what came before it.
        _ => (Some(now), end),
    };
    let (turns, offset, more) = turns(&mut file, source.backend, start, end, first)?;
    let cursor = Cursor {
        session,
        first,
        offset,
    };
    Ok(answer(turns, Some(cursor.to_string()), more))
}

/// The last `count` turns as (role, text), oldest first, from the end of a file that may be huge.
pub fn recent(source: &Source, count: usize) -> Result<Vec<(&'static str, String)>> {
    const TAIL: u64 = 8 * 1024 * 1024;
    let session = source.session.as_deref().context("no conversation")?;
    let path = saved(source, session)?.context("its saved conversation is missing")?;
    let mut file = File::open(&path).with_context(|| path.display().to_string())?;
    let end = last_line_end(&mut file)?;
    let (mut at, mut more, mut last) = (end.saturating_sub(TAIL), true, Vec::new());
    while more {
        let read;
        (read, at, more) = turns(&mut file, source.backend, at, end, None)?;
        last.extend(read.into_iter().map(|t| (t.role, t.text)));
        last.drain(..last.len().saturating_sub(count));
    }
    Ok(last)
}

/// `SESSION@FIRST:OFFSET`, or `SESSION:OFFSET` as older versions wrote it.
struct Cursor<'a> {
    session: &'a str,
    /// When the first read was, in Unix milliseconds. Every later cursor carries it on.
    first: Option<i64>,
    offset: u64,
}

impl<'a> Cursor<'a> {
    fn parse(cursor: &'a str) -> Result<Self> {
        let parts = || {
            let (session, offset) = cursor.rsplit_once(':')?;
            let (session, first) = match session.rsplit_once('@') {
                Some((session, first)) => (session, Some(first.parse().ok()?)),
                None => (session, None),
            };
            Some(Self {
                session,
                first,
                offset: offset.parse().ok()?,
            })
        };
        parts()
            .filter(|c| !c.session.is_empty())
            .context("--since takes the cursor from an earlier kitchen transcript")
    }
}

impl std::fmt::Display for Cursor<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.session)?;
        if let Some(first) = self.first {
            write!(f, "@{first}")?;
        }
        write!(f, ":{}", self.offset)
    }
}

fn saved(source: &Source, session: &str) -> Result<Option<PathBuf>> {
    match source.backend {
        Backend::Claude => Ok(source.path.clone().filter(|p| p.is_file())),
        _ => {
            let home = source.codex_home.as_ref().context("no CODEX_HOME")?;
            Ok(find(
                &home.join("sessions"),
                &format!("-{session}.jsonl"),
                3,
            ))
        }
    }
}

/// The file under `dir` whose name ends in `suffix`; Codex keeps them in year/month/day folders.
fn find(dir: &Path, suffix: &str, depth: u8) -> Option<PathBuf> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    entries.into_iter().rev().find_map(|p| {
        if p.is_dir() {
            return depth.checked_sub(1).and_then(|d| find(&p, suffix, d));
        }
        p.file_name()?.to_str()?.ends_with(suffix).then_some(p)
    })
}

/// Just past the last whole line: the CLI may be writing the next one.
fn last_line_end(file: &mut File) -> Result<u64> {
    let mut end = file.metadata()?.len();
    let mut block = vec![0; 64 * 1024];
    while end > 0 {
        let start = end.saturating_sub(block.len() as u64);
        let part = &mut block[..(end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(part)?;
        if let Some(i) = part.iter().rposition(|b| *b == b'\n') {
            return Ok(start + i as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

/// The turns between two offsets, where reading stopped, and whether more are left before `end`.
/// Those said before `first`, or at no readable time, are left out: each turn is checked, because
/// Claude Code doesn't save its lines in order of time.
fn turns(
    file: &mut File,
    backend: Backend,
    start: u64,
    end: u64,
    first: Option<i64>,
) -> Result<(Vec<Turn>, u64, bool)> {
    file.seek(SeekFrom::Start(start))?;
    let mut lines = BufReader::new(file.take(end - start));
    let (mut turns, mut at, mut line) = (Vec::new(), start, Vec::new());
    while turns.len() < MAX_TURNS {
        line.clear();
        let read = lines.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        at += read as u64;
        // One that doesn't parse, such as the rest of a line a wrong offset cut, holds no turn.
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let said = match backend {
            Backend::Claude => claude(&record),
            _ => codex(&record),
        };
        let Some((role, text)) = said else { continue };
        let text = text.trim().to_owned();
        let time = record["timestamp"].as_str().unwrap_or_default().to_owned();
        let wanted = first.is_none_or(|first| {
            DateTime::parse_from_rfc3339(&time).is_ok_and(|t| t.timestamp_millis() >= first)
        });
        if wanted && !text.is_empty() {
            turns.push(Turn { role, text, time });
        }
    }
    Ok((turns, at, at < end))
}

/// The text blocks of a message, each through `clean`, or None when it carries a tool's output.
fn text_of(content: &Value, clean: impl Fn(&str) -> String) -> Option<String> {
    if let Some(text) = content.as_str() {
        return Some(clean(text));
    }
    let blocks = content.as_array()?;
    if blocks.iter().any(|b| b["type"] == "tool_result") {
        return None;
    }
    let text: Vec<_> = blocks
        .iter()
        .filter(|b| {
            b["type"]
                .as_str()
                .is_some_and(|t| t.eq_ignore_ascii_case("text"))
        })
        .filter_map(|b| b["text"].as_str())
        .map(clean)
        .collect();
    Some(text.join("\n\n"))
}

/// How a record begins that Claude Code writes as a prompt though nobody said it: a `!` command and
/// its output, a slash command's output, an interruption. Nothing else marks these.
const NOT_SAID: [&str; 8] = [
    "<local-command-stdout>",
    "<local-command-stderr>",
    "<local-command-caveat>",
    "<bash-input>",
    "<bash-stdout>",
    "<bash-stderr>",
    "<task-notification>",
    "[Request interrupted by user",
];

/// A slash command's record as it was typed, or None when it had no words beside its name.
fn typed_command(text: &str) -> Option<String> {
    let tag = |name: &str| {
        let (open, close) = (format!("<{name}>"), format!("</{name}>"));
        let from = text.find(&open)? + open.len();
        Some(text[from..from + text[from..].find(&close)?].trim())
    };
    let args = tag("command-args").filter(|a| !a.is_empty())?;
    Some(format!("{} {args}", tag("command-name")?))
}

fn claude(record: &Value) -> Option<(&'static str, String)> {
    let is = |key: &str| record[key] == true;
    // A subagent's own conversation, and what Claude Code writes for the model alone.
    if is("isSidechain") || is("isMeta") || is("isCompactSummary") || is("isApiErrorMessage") {
        return None;
    }
    let said = |content: &Value, origin: &Value| {
        // Typed by a person, or delivered by kitchen. Any other source (a background task's
        // notice, a subagent, another plugin) isn't either; older versions name none.
        let spoken = origin.is_null()
            || origin["kind"] == "human"
            || (origin["kind"] == "plugin" && origin["name"] == "kitchen");
        let text = text_of(content, without_reminders).filter(|_| spoken)?;
        let begins = |start: &str| text.trim_start().starts_with(start);
        if begins("<command-name>") || begins("<command-message>") {
            return Some(("user", typed_command(&text)?));
        }
        (!NOT_SAID.iter().any(|s| begins(s))).then_some(("user", text))
    };
    match record["type"].as_str()? {
        "assistant" => Some((
            "assistant",
            text_of(&record["message"]["content"], str::to_owned)?,
        )),
        "user" if record["toolUseResult"].is_null() => {
            said(&record["message"]["content"], &record["origin"])
        }
        // A prompt that arrived during a turn is saved only as this.
        "attachment" => {
            let queued = &record["attachment"];
            let prompt = queued["type"] == "queued_command"
                && queued["commandMode"] == "prompt"
                && queued["isMeta"] != true;
            prompt.then(|| said(&queued["prompt"], &queued["origin"]))?
        }
        _ => None,
    }
}

/// Codex saves each finished item; its other records repeat them beside tool calls and context.
fn codex(record: &Value) -> Option<(&'static str, String)> {
    let payload = &record["payload"];
    if record["type"] != "event_msg" || payload["type"] != "item_completed" {
        return None;
    }
    let role = match payload["item"]["type"].as_str()? {
        "UserMessage" => "user",
        "AgentMessage" => "assistant",
        _ => return None,
    };
    Some((role, text_of(&payload["item"]["content"], str::to_owned)?))
}

/// A text block without the `<system-reminder>` blocks Claude Code puts in prompts. A person's own
/// words between two such tags go too: nothing tells them apart, and leaving out is the safer miss.
fn without_reminders(text: &str) -> String {
    const CLOSE: &str = "</system-reminder>";
    let (mut out, mut rest) = (String::new(), text);
    while let Some(i) = rest.find("<system-reminder>") {
        let Some(j) = rest[i..].find(CLOSE) else {
            break;
        };
        out.push_str(&rest[..i]);
        rest = &rest[i + j + CLOSE.len()..];
    }
    out + rest
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const T: &str = "2026-01-02T03:04:05.678Z";

    fn claude_source(path: &Path, session: &str) -> Source {
        Source {
            agent: "eng".into(),
            backend: Backend::Claude,
            session: Some(session.into()),
            path: Some(path.into()),
            codex_home: None,
        }
    }
    fn append(path: &Path, records: &[Value]) {
        let mut f = File::options()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for r in records {
            writeln!(f, "{r}").unwrap();
        }
    }
    fn said(answer: &Value) -> Vec<(String, String)> {
        let turn = |t: &Value| {
            (
                t["role"].as_str().unwrap().into(),
                t["text"].as_str().unwrap().into(),
            )
        };
        answer["turns"]
            .as_array()
            .unwrap()
            .iter()
            .map(turn)
            .collect()
    }
    fn pairs(turns: &[(&str, &str)]) -> Vec<(String, String)> {
        turns
            .iter()
            .map(|(r, t)| (r.to_string(), t.to_string()))
            .collect()
    }
    fn user(content: Value, extra: Value) -> Value {
        let mut r =
            json!({"type":"user","timestamp":T,"message":{"role":"user","content":content}});
        r.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        r
    }
    fn queued(mut attachment: Value) -> Value {
        attachment["type"] = "queued_command".into();
        json!({"type":"attachment","timestamp":T,"attachment":attachment})
    }
    /// What the agent said `seconds` from now.
    fn said_at(text: &str, seconds: i64) -> Value {
        let time = Utc::now() + chrono::Duration::seconds(seconds);
        let mut r = assistant(json!([{"type":"text","text":text}]));
        r["timestamp"] = time
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            .into();
        r
    }
    fn assistant(content: Value) -> Value {
        json!({"type":"assistant","timestamp":T,"message":{"role":"assistant","content":content}})
    }

    #[test]
    fn claude_turns_are_only_what_was_said() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s1.jsonl");
        let kitchen = json!({"origin":{"kind":"plugin","name":"kitchen"}});
        append(
            &path,
            &[
                user(json!("Typed"), json!({"origin":{"kind":"human"}})),
                user(
                    json!("Kitchen ticket 1\nFix it<system-reminder>HIDDEN</system-reminder>"),
                    kitchen,
                ),
                user(
                    json!([{"type":"text","text":"From an older version"}]),
                    json!({}),
                ),
                assistant(json!([{"type":"thinking","thinking":"HIDDEN"}])),
                assistant(
                    json!([{"type":"text","text":"On it."},{"type":"tool_use","name":"Bash","input":{"command":"HIDDEN"}}]),
                ),
                user(
                    json!([{"type":"tool_result","content":"HIDDEN"},{"type":"text","text":"HIDDEN"}]),
                    json!({}),
                ),
                user(
                    json!("HIDDEN"),
                    json!({"toolUseResult":{"stdout":"HIDDEN"}}),
                ),
                user(json!("HIDDEN"), json!({"isMeta":true})),
                user(json!("HIDDEN"), json!({"isCompactSummary":true})),
                user(json!("HIDDEN"), json!({"isSidechain":true})),
                user(
                    json!("HIDDEN"),
                    json!({"origin":{"kind":"task-notification"}}),
                ),
                user(
                    json!("HIDDEN"),
                    json!({"origin":{"kind":"plugin","name":"other"}}),
                ),
                user(
                    json!("<system-reminder>HIDDEN</system-reminder>"),
                    json!({}),
                ),
                user(json!("<command-name>/x</command-name>HIDDEN"), json!({})),
                user(
                    json!("<local-command-stdout>HIDDEN</local-command-stdout>"),
                    json!({}),
                ),
                user(json!("<bash-input>HIDDEN</bash-input>"), json!({})),
                user(json!("<bash-stdout>HIDDEN</bash-stdout>"), json!({})),
                user(
                    json!([{"type":"text","text":"[Request interrupted by user for tool use]HIDDEN"}]),
                    json!({}),
                ),
                queued(
                    json!({"commandMode":"prompt","prompt":"Typed mid-turn","origin":{"kind":"human"}}),
                ),
                queued(
                    json!({"commandMode":"prompt","prompt":"HIDDEN","origin":{"kind":"peer","name":"Explore"},"isMeta":true}),
                ),
                queued(
                    json!({"commandMode":"task-notification","prompt":"HIDDEN","origin":{"kind":"task-notification"}}),
                ),
                assistant(json!([{"type":"text","text":"It adds a <system-reminder> tag."}])),
                json!({"type":"attachment","timestamp":T,"message":{"content":"HIDDEN"}}),
                json!({"type":"api-request-blob","message":{"content":"HIDDEN"}}),
                user(
                    json!(
                        "<command-name>/model</command-name><command-message>HIDDEN</command-message><command-args></command-args>"
                    ),
                    json!({}),
                ),
                user(
                    json!(
                        "<command-message>HIDDEN</command-message><command-name>/fix</command-name><command-args>the login bug</command-args>"
                    ),
                    json!({"origin":{"kind":"human"}}),
                ),
                user(
                    json!([{"type":"text","text":"The <system-reminder> tag"},{"type":"text","text":"<system-reminder>HIDDEN <system-reminder> HIDDEN</system-reminder>"}]),
                    json!({}),
                ),
                queued(
                    json!({"commandMode":"prompt","prompt":"HIDDEN","origin":{"kind":"peer","name":"Explore"}}),
                ),
                queued(json!({"commandMode":"prompt","prompt":"HIDDEN","isMeta":true})),
                queued(
                    json!({"commandMode":"prompt","prompt":"Kitchen report 2","origin":{"kind":"plugin","name":"kitchen"}}),
                ),
                assistant(json!([{"type":"text","text":"Done."}])),
            ],
        );
        let answer = read(&claude_source(&path, "s1"), Some("s1:0")).unwrap();
        assert_eq!(
            said(&answer),
            pairs(&[
                ("user", "Typed"),
                ("user", "Kitchen ticket 1\nFix it"),
                ("user", "From an older version"),
                ("assistant", "On it."),
                ("user", "Typed mid-turn"),
                ("assistant", "It adds a <system-reminder> tag."),
                ("user", "/fix the login bug"),
                ("user", "The <system-reminder> tag"),
                ("user", "Kitchen report 2"),
                ("assistant", "Done."),
            ])
        );
        assert_eq!(answer["turns"][0]["time"], T);
        assert!(!answer.to_string().contains("HIDDEN"), "{answer}");
    }

    #[test]
    fn codex_turns_come_from_its_finished_messages() {
        let dir = tempfile::tempdir().unwrap();
        let day = dir.path().join("sessions/2026/01/02");
        std::fs::create_dir_all(&day).unwrap();
        let item = |item: Value| json!({"timestamp":T,"type":"event_msg","payload":{"type":"item_completed","item":item}});
        append(
            &day.join("rollout-2026-01-02T03-04-05-t1.jsonl"),
            &[
                json!({"type":"session_meta","payload":{"base_instructions":"HIDDEN"}}),
                json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"HIDDEN"}]}}),
                item(json!({"type":"UserMessage","content":[{"type":"text","text":"Fix it"}]})),
                item(json!({"type":"Reasoning","summary_text":["HIDDEN"]})),
                item(json!({"type":"CommandExecution","aggregated_output":"HIDDEN"})),
                json!({"type":"event_msg","payload":{"type":"agent_message","message":"HIDDEN"}}),
                item(json!({"type":"AgentMessage","content":[{"type":"Text","text":"Done."}]})),
            ],
        );
        append(
            &day.join("rollout-2026-01-02T03-04-06-t2.jsonl"),
            &[item(
                json!({"type":"AgentMessage","content":[{"type":"text","text":"HIDDEN"}]}),
            )],
        );
        let source = Source {
            agent: "cx".into(),
            backend: Backend::Codex,
            session: Some("t1".into()),
            path: None,
            codex_home: Some(dir.path().into()),
        };
        let answer = read(&source, Some("t1:0")).unwrap();
        assert_eq!(
            said(&answer),
            pairs(&[("user", "Fix it"), ("assistant", "Done.")])
        );
        assert!(!answer.to_string().contains("HIDDEN"), "{answer}");
    }

    #[test]
    fn a_cursor_resumes_without_repeating_or_losing_a_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s1.jsonl");
        let one = |t: &str| said_at(t, 60);
        let source = claude_source(&path, "s1");
        // No session yet, then no file: either way the first turn isn't lost.
        let mut unstarted = claude_source(&path, "s1");
        unstarted.session = None;
        let unstarted = read(&unstarted, None).unwrap();
        let none = read(&source, None).unwrap();
        append(&path, &[one("before")]);
        assert_eq!(
            said(&read(&source, none["cursor"].as_str()).unwrap()),
            pairs(&[("assistant", "before")])
        );
        assert_eq!(
            said(&read(&source, unstarted["cursor"].as_str()).unwrap()),
            pairs(&[("assistant", "before")])
        );
        let first = read(&source, None).unwrap();
        assert_eq!(said(&first), []);
        let since = first["cursor"].as_str().unwrap();
        assert_eq!(said(&read(&source, Some(since)).unwrap()), []);

        // A line still being written waits for its end.
        let line = one("whole").to_string();
        let mut f = File::options().append(true).open(&path).unwrap();
        write!(f, "{}", &line[..20]).unwrap();
        let half = read(&source, Some(since)).unwrap();
        assert_eq!((said(&half), &half["cursor"]), (vec![], &first["cursor"]));
        writeln!(f, "{}", &line[20..]).unwrap();
        let next = read(&source, half["cursor"].as_str()).unwrap();
        assert_eq!(said(&next), pairs(&[("assistant", "whole")]));
        assert_eq!(said(&read(&source, next["cursor"].as_str()).unwrap()), []);

        // A new conversation is read from its start; a replaced, shorter file repeats nothing.
        let fresh = dir.path().join("s2.jsonl");
        append(&fresh, &[one("cleared")]);
        let cleared = read(&claude_source(&fresh, "s2"), next["cursor"].as_str()).unwrap();
        assert_eq!(said(&cleared), pairs(&[("assistant", "cleared")]));
        assert_eq!(said(&read(&source, Some("s1:999999")).unwrap()), []);
        assert!(read(&source, Some("nonsense")).is_err());
    }

    #[test]
    fn a_long_conversation_comes_in_parts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s1.jsonl");
        let all: Vec<_> = (0..MAX_TURNS + 3)
            .map(|i| assistant(json!([{"type":"text","text":format!("{i}")}])))
            .collect();
        append(&path, &all);
        let source = claude_source(&path, "s1");
        let first = read(&source, Some("s1:0")).unwrap();
        let rest = read(&source, first["cursor"].as_str()).unwrap();
        assert_eq!(
            (said(&first).len(), &first["more"]),
            (MAX_TURNS, &json!(true))
        );
        assert_eq!(
            (said(&rest)[0].1.as_str(), said(&rest).len(), &rest["more"]),
            ("500", 3, &json!(false))
        );
    }

    #[test]
    fn an_older_conversation_put_back_gives_nothing_said_before_the_first_read() {
        let dir = tempfile::tempdir().unwrap();
        let (old, now) = (dir.path().join("old.jsonl"), dir.path().join("now.jsonl"));
        // More than one answer holds of new turns, and an earlier one saved among them.
        let mut lines = vec![said_at("HIDDEN", -120), said_at("HIDDEN", -60)];
        lines.extend((0..MAX_TURNS + 1).map(|i| said_at(&format!("{i}"), 60)));
        lines.insert(MAX_TURNS + 2, said_at("HIDDEN", -60));
        let mut untimed = said_at("HIDDEN", 60);
        untimed["timestamp"] = Value::Null;
        lines.push(untimed);
        append(&old, &lines);
        append(&now, &[said_at("HIDDEN", -60)]);

        let mut unstarted = claude_source(&now, "now");
        unstarted.session = None;
        let unsaved = claude_source(&dir.path().join("none.jsonl"), "unsaved");
        // The first read finds no session, no saved file, or a conversation under way.
        for source in [&unstarted, &unsaved, &claude_source(&now, "now")] {
            let first = read(source, None).unwrap();
            assert_eq!(said(&first), []);
            // An answer with nothing saved yet keeps the time of the first read.
            let mut cursor = first["cursor"].clone();
            for source in [&unstarted, &unsaved] {
                let next = read(source, cursor.as_str()).unwrap();
                assert_eq!(next["cursor"], cursor);
                cursor = next["cursor"].clone();
            }
            let back = claude_source(&old, "old");
            let part = read(&back, cursor.as_str()).unwrap();
            let rest = read(&back, part["cursor"].as_str()).unwrap();
            assert_eq!(
                (said(&part).len(), &part["more"]),
                (MAX_TURNS, &json!(true))
            );
            assert_eq!(said(&rest), pairs(&[("assistant", "500")]));
            assert!(!format!("{part}{rest}").contains("HIDDEN"));
        }
    }

    #[test]
    fn a_cursor_without_a_time_starts_over_on_another_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s2.jsonl");
        append(&path, &[said_at("HIDDEN", -60)]);
        let source = claude_source(&path, "s2");
        // `-:0` was given when there was no session yet.
        let unstarted = read(&source, Some("-:0")).unwrap();
        assert_eq!(said(&unstarted), []);
        let first = read(&source, Some("s1:0")).unwrap();
        assert_eq!((said(&first), &first["more"]), (vec![], &json!(false)));
        append(&path, &[said_at("next", 60)]);
        let next = read(&source, first["cursor"].as_str()).unwrap();
        assert_eq!(said(&next), pairs(&[("assistant", "next")]));
    }

    #[test]
    fn agy_and_hermes_cooks_are_refused() {
        for (backend, name) in [(Backend::Agy, "an agy"), (Backend::Hermes, "a Hermes")] {
            let mut source = claude_source(Path::new("x"), "s1");
            source.backend = backend;
            let error = read(&source, None).unwrap_err().to_string();
            assert_eq!(
                error,
                format!("UNSUPPORTED: kitchen can't read {name} cook's conversation")
            );
        }
    }
}
