//! The login an agent was hired on, saved with it so every later launch uses that one, whichever
//! shell started the supervisor. Kitchen never opens a credentials file for it: the runtime says who
//! is signed in, and only a keyed hash of the answer is kept.

use anyhow::{Context, Result, bail};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Binding {
    /// The kitchen.json account it is for; none is the user's own login. Once a move names another
    /// account, this binding no longer applies and the next launch saves a new one.
    pub account: Option<String>,
    pub folder: Folder,
    /// The keyed hash of the account's launcher, whose arguments may hold a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher: Option<String>,
    /// Who was signed in; absent when neither the runtime nor kitchen.json could say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub who: Option<Who>,
    /// Whether it was hired with an endpoint of the user's own (`ENDPOINT_VARS`), which it keeps.
    #[serde(default)]
    pub endpoint: bool,
}

/// A runtime's configuration folder. Claude looks for its login elsewhere when
/// `CLAUDE_CONFIG_DIR` names even its default folder, so an unset variable is kept as unset.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Folder {
    /// The variable's value, or none when it was unset.
    pub set: Option<PathBuf>,
    pub path: PathBuf,
}
impl Folder {
    pub fn named(path: PathBuf) -> Self {
        Self {
            set: Some(path.clone()),
            path,
        }
    }
}

/// Who was signed in, as a keyed hash.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Who {
    /// Reported by the runtime.
    Reported(String),
    /// The account's `identity` in kitchen.json, for a login the runtime can't name.
    Declared(String),
}

/// The user's own login, as the sous was hired or confirmed on it. A supervisor started from any
/// shell goes back to it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OwnLogin {
    pub claude: Folder,
    /// Whether the login is kept in that folder rather than passed in the environment.
    pub in_folder: bool,
    /// Whether the user's own shell set an endpoint.
    #[serde(default)]
    pub endpoint: bool,
    pub codex_home: PathBuf,
}

/// Why an agent was not started on its saved login. The code is for programs.
#[derive(Debug)]
pub struct Refusal {
    pub code: &'static str,
    pub text: String,
}
impl Refusal {
    pub fn mismatch(text: String) -> anyhow::Error {
        Self::error("binding_mismatch", text)
    }
    pub fn unknown(text: String) -> anyhow::Error {
        Self::error("binding_unknown", text)
    }
    pub fn signed_out(text: String) -> anyhow::Error {
        Self::error("not_signed_in", text)
    }
    pub fn error(code: &'static str, text: String) -> anyhow::Error {
        Self { code, text }.into()
    }
}
impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.text)
    }
}
impl std::error::Error for Refusal {}

/// The variables that sign Claude in without its folder. An agent whose login is in its folder is
/// started without them.
pub const LOGIN_VARS: &[&str] = &[
    "CLAUDE_CODE_OAUTH_*",
    "CLAUDE_CODE_USE_*",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
];
/// The variables that choose where Claude sends its login, whichever one that is.
pub const ENDPOINT_VARS: &[&str] = &["ANTHROPIC_BASE_URL", "ANTHROPIC_CUSTOM_HEADERS"];

/// Whether this process was given an endpoint of the user's own.
pub fn has_endpoint() -> bool {
    ENDPOINT_VARS.iter().any(|v| env::var_os(v).is_some())
}

/// Hashes `parts` with this kitchen's own random key. Only a hash that is about to be saved may
/// `create` the key: without it, nothing saved can be compared.
pub fn keyed(home: &Path, parts: &[&str], create: bool) -> Result<String> {
    let path = home.join("binding.key");
    let key = match fs::read(&path) {
        Ok(key) => key,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            let mut key = Vec::new();
            for _ in 0..2 {
                key.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
            }
            // Its temporary file is private to the user, and it keeps that mode.
            let mut file = tempfile::NamedTempFile::new_in(home)?;
            file.write_all(&key)?;
            file.as_file().sync_all()?;
            file.persist_noclobber(&path)
                .with_context(|| format!("saving {}", path.display()))?;
            key
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    if key.len() != 32 {
        bail!("{} is damaged", path.display());
    }
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(&key).expect("any key length works");
    mac.update(&serde_json::to_vec(parts)?);
    let hash = mac.finalize().into_bytes();
    Ok(hash.iter().map(|b| format!("{b:02x}")).collect())
}

/// Puts a starting supervisor back on the kitchen's own login, whoever's shell it was started
/// from. A kitchen without a saved one keeps the login of that shell.
///
/// # Safety
/// No other thread may exist yet.
pub unsafe fn restore_environment(home: &Path) {
    // A state file that can't be read stops the supervisor a moment later, with the reason.
    let Some(own) = crate::supervisor::load(home).ok().and_then(|s| s.own_login) else {
        return;
    };
    // SAFETY: the caller is still single-threaded.
    unsafe {
        match &own.claude.set {
            Some(folder) => env::set_var("CLAUDE_CONFIG_DIR", folder),
            None => env::remove_var("CLAUDE_CONFIG_DIR"),
        }
        env::set_var("CODEX_HOME", &own.codex_home);
        if own.in_folder {
            for (name, _) in env::vars_os() {
                let foreign =
                    |n| listed(LOGIN_VARS, n) || !own.endpoint && listed(ENDPOINT_VARS, n);
                if name.to_str().is_some_and(foreign) {
                    env::remove_var(name);
                }
            }
        }
    }
}
fn listed(vars: &[&str], name: &str) -> bool {
    vars.iter().any(|v| match v.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == *v,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hash_needs_this_kitchens_key_and_keeps_its_parts_apart() {
        use std::os::unix::fs::PermissionsExt;
        let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let parts = ["sam@example.com", "org-1"];
        assert!(keyed(one.path(), &parts, false).is_err(), "no key yet");
        let hash = keyed(one.path(), &parts, true).unwrap();
        assert_eq!(hash.len(), 64);
        assert_eq!(keyed(one.path(), &parts, false).unwrap(), hash);
        assert_ne!(keyed(two.path(), &parts, true).unwrap(), hash);
        let joined = ["sam@example.comorg-1", ""];
        assert_ne!(keyed(one.path(), &joined, false).unwrap(), hash);
        let key = one.path().join("binding.key");
        let mode = fs::metadata(&key).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        fs::write(&key, "").unwrap();
        assert!(keyed(one.path(), &parts, true).is_err(), "never replaced");
    }

    #[test]
    fn only_variables_that_sign_claude_in_are_dropped() {
        for name in [
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
        ] {
            assert!(listed(LOGIN_VARS, name), "{name}");
        }
        for name in [
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_MODEL",
            "AWS_PROFILE",
            "CLAUDE_CONFIG_DIR",
            "PATH",
        ] {
            assert!(!listed(LOGIN_VARS, name), "{name}");
        }
    }
}
