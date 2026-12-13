use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
};

pub fn user_command() -> Option<String> {
    let path = PathBuf::from(env::var_os("CLAUDE_CONFIG_DIR").unwrap_or_else(|| {
        PathBuf::from(env::var_os("HOME").unwrap_or_default())
            .join(".claude")
            .into_os_string()
    }))
    .join("settings.json");
    let settings: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    (settings["statusLine"]["type"] == "command")
        .then(|| settings["statusLine"]["command"].as_str().map(String::from))
        .flatten()
}

pub(crate) fn segment(state: &Value, name: &str) -> Result<String> {
    let kitchen = state["kitchen"]["name"]
        .as_str()
        .context("missing kitchen")?;
    let agents = state["agents"].as_array().context("missing agents")?;
    if name == "sous" {
        let cooks: Vec<_> = agents
            .iter()
            .filter(|a| a["agent"]["name"] != "sous" && a["alive"] == true)
            .collect();
        let busy = cooks.iter().filter(|a| a["agent"]["busy"] == true).count();
        let unread = state["reports"]
            .as_array()
            .context("missing reports")?
            .iter()
            .filter(|r| r["acknowledged"] != true)
            .count();
        let sous = agents.iter().find(|a| a["agent"]["name"] == "sous");
        let deaf = sous.is_some_and(|a| a["agent"]["blocked"] == true);
        Ok(format!(
            "{kitchen} | cooks {busy}/{} | unread {unread}{}",
            cooks.len(),
            if deaf {
                " | NOT RECEIVING TICKETS: see kitchen status"
            } else {
                ""
            }
        ))
    } else {
        let agent = &agents
            .iter()
            .find(|a| a["agent"]["name"] == name)
            .context("unknown cook")?["agent"];
        let role = agent["role"].as_str().context("missing role")?;
        let ticket = agent["active"].as_str().unwrap_or("idle");
        Ok(format!(
            "{kitchen}/{name} | {role} | {}",
            &ticket[..ticket.len().min(8)]
        ))
    }
}

pub fn run() -> Result<()> {
    if env::var_os("KITCHEN_STATUSLINE_RUNNING").is_some() {
        return Ok(());
    }
    let home = PathBuf::from(env::var("KITCHEN_INSTANCE")?);
    let name = env::var("KITCHEN_AGENT")?;
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input)?;
    if let Ok(payload) = serde_json::from_slice::<Value>(&input)
        && let Some(percent) = payload["context_window"]["used_percentage"].as_f64()
        && let Ok(execution) = env::var("KITCHEN_EXECUTION")
    {
        let mut usage = json!({"percent":percent});
        // Claude Code adds the plan's usage windows once the session has had a reply.
        if payload["rate_limits"].is_object() {
            usage["rate_limits"] = payload["rate_limits"].clone();
        }
        let _ = crate::platform::atomic(
            &home.join("agents").join(execution).join("context.json"),
            &serde_json::to_vec(&usage)?,
        );
    }
    let mut prefix = String::new();
    if let Ok(command) = env::var("KITCHEN_USER_STATUSLINE") {
        let mut child = Command::new("/bin/sh")
            .args(["-c", &command])
            .env("KITCHEN_STATUSLINE_RUNNING", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        child
            .stdin
            .take()
            .context("statusline stdin")?
            .write_all(&input)?;
        let output = child.wait_with_output()?;
        // Some statuslines end with a false optional-segment test after printing a valid line.
        if !output.status.success() && output.stdout.is_empty() {
            return Ok(());
        }
        prefix = String::from_utf8(output.stdout)?.trim_end().to_owned();
    }
    let suffix = crate::platform::request_timeout(
        &home,
        &crate::protocol::Request::Statusline,
        std::time::Duration::from_millis(200),
    )
    .and_then(|state| segment(&state, &name))
    .unwrap_or_default();
    let line = [prefix, suffix]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    if !line.is_empty() {
        println!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sous_and_cook_segments() {
        let state = json!({"kitchen":{"name":"demo"},"agents":[{"alive":true,"agent":{"name":"sous"}},{"alive":true,"agent":{"name":"eng","role":"eng","busy":true,"active":"12345678-rest"}},{"alive":false,"agent":{"name":"old","busy":true}}],"reports":[{"acknowledged":false},{"acknowledged":true}]});
        assert_eq!(
            segment(&state, "sous").unwrap(),
            "demo | cooks 1/1 | unread 1"
        );
        assert_eq!(segment(&state, "eng").unwrap(), "demo/eng | eng | 12345678");
    }
}
