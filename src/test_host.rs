//! Process-only host, compiled only for integration tests.
use crate::session::{Host, Launch};
use anyhow::Result;
use std::{
    collections::HashMap,
    process::{Child, Stdio},
};
#[derive(Default)]
pub struct ProcessHost {
    children: HashMap<String, Child>,
}
impl Host for ProcessHost {
    fn process(&self, handle: &str) -> Option<crate::platform::Process> {
        crate::platform::Process::capture(handle.parse().ok()?).ok()
    }
    fn start(&mut self, launch: &Launch) -> Result<String> {
        let child = launch
            .command()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let id = child.id().to_string();
        self.children.insert(id.clone(), child);
        Ok(id)
    }
    fn alive(&mut self, h: &str) -> bool {
        if let Some(c) = self.children.get_mut(h) {
            return matches!(c.try_wait(), Ok(None));
        }
        h.parse().is_ok_and(crate::platform::alive)
    }
    fn owns_hook(&self, h: &str, parent: u32) -> bool {
        h.parse()
            .is_ok_and(|pid| crate::platform::owned_hook(parent, pid))
    }
    fn stop(&mut self, h: &str) -> Result<()> {
        // As a real host does: the agent is told to go, and takes the time it needs.
        if std::env::var_os("KITCHEN_TEST_SLOW_STOP").is_some() {
            if let Ok(pid) = h.parse() {
                crate::platform::stop(pid);
            }
            return Ok(());
        }
        if let Some(mut c) = self.children.remove(h) {
            let _ = c.kill();
            c.wait()?;
        } else if let Ok(p) = h.parse() {
            crate::platform::stop(p);
        }
        Ok(())
    }
    fn attach(&self, h: &str) -> Result<Vec<String>> {
        if std::env::var_os("KITCHEN_TEST_ATTACH").is_none() {
            anyhow::bail!("UNSUPPORTED: host cannot attach");
        }
        Ok(vec!["echo".into(), format!("attached {h}")])
    }
    fn attach_kitchen(&self) -> Result<Vec<String>> {
        if std::env::var_os("KITCHEN_TEST_NO_SESSION").is_some() {
            anyhow::bail!("no agent in this kitchen is running in the background yet");
        }
        Ok(vec!["echo".into(), "whole test kitchen".into()])
    }
    fn view(&self, h: &str) -> String {
        format!("test process {h}")
    }
    fn close(&mut self) -> Result<()> {
        let ids: Vec<_> = self.children.keys().cloned().collect();
        for id in ids {
            self.stop(&id)?;
        }
        Ok(())
    }
}
