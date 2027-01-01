use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
    pub percent: Option<f64>,
    /// Claude Code's status-line `rate_limits`, as given: the plan's usage windows for the
    /// account the agent runs under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limits: Option<serde_json::Value>,
}

pub fn read(home: &Path, execution: &str) -> Option<Usage> {
    serde_json::from_slice(
        &std::fs::read(home.join("agents").join(execution).join("context.json")).ok()?,
    )
    .ok()
}
