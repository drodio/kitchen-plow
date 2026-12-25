//! `.kitchen.json` in the kitchen folder, over `kitchen.json` in the kitchen root: extra Claude
//! configuration for the sous and for the cooks, and agy and Codex configuration for the cooks,
//! layered on what each CLI already gives the folder. Without either file kitchen adds nothing
//! about an agent's tools.

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

pub const FILE: &str = ".kitchen.json";
/// The file in the kitchen root that every kitchen's agents get, under their folder's own.
pub const GLOBAL: &str = "kitchen.json";

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct File {
    sous: Role,
    pub cooks: Role,
    /// Named accounts a Claude or Codex cook can be hired under with `kitchen hire --account NAME`. Only
    /// the global file, which is the user's own and private, may name them, since a launcher
    /// runs a command.
    accounts: std::collections::BTreeMap<String, Account>,
}

/// A named login: Codex uses `codex_home`; Claude uses `launcher`, a command started with its own
/// command line as its arguments. It selects the account, for example by setting
/// `CLAUDE_CONFIG_DIR` or reading a token from a password manager, and then runs that command
/// line, so no credential passes through kitchen. It must `exec` that command line, so the
/// cook's process is Claude itself and Claude's hooks are matched to the cook.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Account {
    launcher: Vec<String>,
    /// The folder Claude reads when the account keeps its own login and conversation files.
    config_dir: Option<PathBuf>,
    /// Who the launcher signs in, for a login Claude can't name, such as a token. Any text that
    /// changes whenever the login behind the launcher does.
    identity: Option<String>,
    /// Codex owns the login and daemon in this folder; kitchen never reads its credentials.
    codex_home: Option<PathBuf>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Role {
    claude: Block,
    agy: Block,
    pub codex: Codex,
}

/// A Claude or agy block: `settings` is that CLI's own settings format.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Block {
    pub settings: Map<String, Value>,
    /// Folders, each one plugin loaded without installing it: relative to the file's folder as
    /// written, absolute once read.
    pub plugin_dirs: Vec<PathBuf>,
    /// Servers in the `.mcp.json` server format.
    pub mcp_servers: Map<String, Value>,
}

/// A Codex block: Codex's own `config`, `.mcp.json`-format servers, and command variables.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Codex {
    pub config: Map<String, Value>,
    pub mcp_servers: Map<String, Value>,
    pub env: std::collections::BTreeMap<String, String>,
}

/// The global file and the kitchen folder's file, as `(global, folder)` paths.
pub fn paths(home: &Path) -> Result<(PathBuf, PathBuf)> {
    let root = crate::project::kitchen_root(home).context("invalid kitchen home")?;
    let project = crate::project::read(home)?;
    Ok((root.join(GLOBAL), project.config_folder().join(FILE)))
}

/// The kitchen folder's file laid over the global one: settings and Codex config merge, plugin
/// folders add up, and a server named in both files is the folder's alone.
pub fn read(home: &Path) -> Result<File> {
    let (global, folder) = paths(home)?;
    let mut file = load(&global, true)?;
    file.layer(load(&folder, false)?);
    Ok(file)
}

/// Whether the user owns what `meta` describes and no one else has the `others` mode bits on it.
fn yours(meta: &std::fs::Metadata, others: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid takes no arguments, touches no memory we own, and cannot fail.
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & others == 0
}

/// Reads one file, with its plugin folders made absolute and its Codex `env` in its `config`.
/// Every kitchen's agents get the global file's servers and plugins, so it must be the user's own
/// and private to them, and its plugin folders must be ones no one else can change.
fn load(path: &Path, private: bool) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    // Without blocking, so a FIFO at the path can't hold the command up before it is refused, and
    // for the global file without following a symlink to some other file.
    let flags = libc::O_NONBLOCK | if private { libc::O_NOFOLLOW } else { 0 };
    let opened = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
    {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(File::default()),
        Err(e) if private && e.raw_os_error() == Some(libc::ELOOP) => bail!(
            "{}: use a regular file for kitchen.json. Check this path for symbolic links.",
            path.display()
        ),
        opened => opened.with_context(|| path.display().to_string())?,
    };
    let meta = opened.metadata()?;
    if !meta.is_file() {
        bail!("{}: not a regular file", path.display());
    }
    if private && !yours(&meta, 0o077) {
        bail!(
            "{}: you must own this file and block group and other access (chmod 600 fixes permissions)",
            path.display()
        );
    }
    let text = std::io::read_to_string(opened).with_context(|| path.display().to_string())?;
    // A type error quotes the rejected value, which may be a secret, so only its place is given.
    let mut file: File = serde_json::from_str(&text).map_err(|e| match e.classify() {
        serde_json::error::Category::Data => anyhow!(
            "{}: invalid type or shape at line {} column {}",
            path.display(),
            e.line(),
            e.column()
        ),
        _ => anyhow!("{}: {e}", path.display()),
    })?;
    if !private && !file.accounts.is_empty() {
        bail!(
            "{}: name accounts in the global {GLOBAL}, not in a kitchen folder's file",
            path.display()
        );
    }
    let folder = path.parent().context("kitchen.json has no folder")?;
    for account in file.accounts.values_mut() {
        if let Some(dir) = &mut account.codex_home
            && !dir.as_os_str().is_empty()
        {
            *dir = folder.join(&*dir);
        }
    }
    let dirs = [
        &mut file.sous.claude.plugin_dirs,
        &mut file.cooks.claude.plugin_dirs,
        &mut file.cooks.agy.plugin_dirs,
    ];
    let mut relative = false;
    for dir in dirs.into_iter().flatten() {
        relative |= dir.is_relative();
        *dir = folder.join(&*dir);
    }
    // This covers the root's ownership and mode bits; the plugin folders themselves are the
    // user's to keep where no other account can write.
    if private && relative && !yours(&std::fs::metadata(folder)?, 0o022) {
        bail!(
            "{}: other users can change this folder, so {GLOBAL} can't load plugin folders relative to it; make it yours and not group- or other-writable, or give absolute paths",
            folder.display()
        );
    }
    // Every spelling of Codex's variable table, and then the file's `env`, goes into one
    // `shell_environment_policy.set`, so the folder's file wins over the global one for a variable
    // whichever way each file sets it.
    let codex = &mut file.cooks.codex;
    const SET: &str = "shell_environment_policy.set";
    let mut set = Map::new();
    // A whole table that isn't one is refused by its place, without its value.
    let table = |value: Value, key: &str| match value {
        Value::Object(table) => Ok(table),
        _ => Err(anyhow!(
            "{}: cooks.codex.config.{key} must be an object",
            path.display()
        )),
    };
    if let Some(Value::Object(policy)) = codex.config.get_mut("shell_environment_policy")
        && let Some(nested) = policy.remove("set")
    {
        set.extend(table(nested, "shell_environment_policy.set")?);
    }
    codex.config.retain(|key, value| {
        let Some(name) = key.strip_prefix("shell_environment_policy.set.") else {
            return true;
        };
        set.insert(name.to_owned(), std::mem::take(value));
        false
    });
    if let Some(flat) = codex.config.remove(SET) {
        set.extend(table(flat, "\"shell_environment_policy.set\"")?);
    }
    set.extend(
        std::mem::take(&mut codex.env)
            .into_iter()
            .map(|(k, v)| (k, Value::String(v))),
    );
    if !set.is_empty() {
        codex.config.insert(SET.into(), Value::Object(set));
    }
    Ok(file)
}

/// Lays `top`'s keys over `base`'s with `merge`.
fn merge_map(base: &mut Map<String, Value>, top: Map<String, Value>) {
    for (key, value) in top {
        merge(base.entry(key).or_insert(Value::Null), value);
    }
}

/// The server a dotted Codex config key such as `mcp_servers.NAME.url` sets.
fn dotted_server(key: &str) -> Option<&str> {
    key.strip_prefix("mcp_servers.")?.split('.').next()
}

impl File {
    /// Lays the blocks agents use, the sous's Claude block and the cooks' three, over this one's.
    fn layer(&mut self, top: File) {
        self.sous.claude.layer(top.sous.claude);
        self.cooks.claude.layer(top.cooks.claude);
        // agy copies plugins into one workspace by folder name, so a folder plugin replaces a
        // global one of its folder name.
        let agy = &top.cooks.agy.plugin_dirs;
        (self.cooks.agy.plugin_dirs)
            .retain(|dir| !agy.iter().any(|d| d.file_name() == dir.file_name()));
        self.cooks.agy.layer(top.cooks.agy);
        let (codex, top) = (&mut self.cooks.codex, top.cooks.codex);
        // A server the folder defines, in `mcpServers` or in raw `config` under either of
        // Codex's spellings, replaces the global one whole: none of its fields, such as
        // credential headers, carry over.
        let mut ours: std::collections::BTreeSet<_> = top.mcp_servers.keys().cloned().collect();
        for (key, value) in &top.config {
            if let Some(name) = dotted_server(key) {
                ours.insert(name.to_owned());
            } else if let ("mcp_servers", Value::Object(nested)) = (key.as_str(), value) {
                ours.extend(nested.keys().cloned());
            }
        }
        codex.mcp_servers.retain(|name, _| !ours.contains(name));
        (codex.config).retain(|key, _| !dotted_server(key).is_some_and(|name| ours.contains(name)));
        if let Some(Value::Object(nested)) = codex.config.get_mut("mcp_servers") {
            nested.retain(|name, _| !ours.contains(name));
        }
        merge_map(&mut codex.config, top.config);
        codex.mcp_servers.extend(top.mcp_servers);
    }
}

impl Block {
    fn layer(&mut self, top: Block) {
        merge_map(&mut self.settings, top.settings);
        self.plugin_dirs.extend(top.plugin_dirs);
        self.mcp_servers.extend(top.mcp_servers);
    }

    /// Writes the block's servers to `path` as an `.mcp.json`-shaped file, if it has any.
    pub fn write_mcp_config(&self, path: PathBuf) -> Result<Option<PathBuf>> {
        if self.mcp_servers.is_empty() {
            return Ok(None);
        }
        let config = serde_json::json!({"mcpServers": self.mcp_servers});
        std::fs::write(&path, serde_json::to_vec_pretty(&config)?)?;
        Ok(Some(path))
    }
}

impl File {
    /// The Claude block for the sous or for a cook.
    pub fn claude(&self, sous: bool) -> &Block {
        if sous {
            &self.sous.claude
        } else {
            &self.cooks.claude
        }
    }

    /// The launcher of account `name`, the command a cook hired under it starts through.
    pub fn launcher(&self, name: &str) -> Result<&[String]> {
        match self.accounts.get(name).map(|a| a.launcher.as_slice()) {
            Some([]) => bail!("account {name} in kitchen.json has no launcher command"),
            Some(launcher) => Ok(launcher),
            None => {
                let known: Vec<_> = self.accounts.keys().map(String::as_str).collect();
                bail!(
                    "no account {name} in kitchen.json; accounts there: {}",
                    if known.is_empty() {
                        "none".into()
                    } else {
                        known.join(", ")
                    }
                )
            }
        }
    }

    /// The `identity` account `name` gives its login.
    pub fn identity(&self, name: &str) -> Option<&str> {
        self.accounts.get(name)?.identity.as_deref()
    }

    pub fn account_config_dir(&self, home: &Path, name: &str) -> Result<PathBuf> {
        self.launcher(name)?;
        if let Some(path) = &self.accounts[name].config_dir {
            if !path.is_absolute() {
                bail!("account {name} in kitchen.json needs an existing absolute config_dir");
            }
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(path)
                .with_context(|| format!("read config_dir for account {name} in kitchen.json"))?;
            if !meta.is_dir() || !yours(&meta, 0o022) || meta.mode() & 0o200 == 0 {
                bail!(
                    "the config_dir for account {name} must be an owner-writable folder that no one else can write"
                );
            }
            return Ok(path.clone());
        }
        let config = home.join("accounts").join(name);
        std::fs::create_dir_all(&config)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o700))?;
        Ok(config)
    }

    /// The login and app-server folder of a named Codex account.
    pub fn codex_home(&self, name: &str) -> Result<PathBuf> {
        let Some(account) = self.accounts.get(name) else {
            let known = self.accounts.keys().cloned().collect::<Vec<_>>();
            bail!(
                "no account {name} in kitchen.json; accounts there: {}",
                if known.is_empty() {
                    "none".into()
                } else {
                    known.join(", ")
                }
            );
        };
        let path = account
            .codex_home
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
            .with_context(|| format!("account {name} in kitchen.json has no codex_home"))?;
        let path = std::fs::canonicalize(path).with_context(|| {
            format!("Codex account {name}: codex_home must be an existing folder")
        })?;
        if !path.is_dir() {
            bail!("Codex account {name}: codex_home must be an existing folder");
        }
        Ok(path)
    }

    /// The agy block for a cook.
    pub fn agy(&self) -> &Block {
        &self.cooks.agy
    }
}

/// Lays `top` over `base`: objects merge key by key, lists keep the entries of both, and any
/// other value in `top` wins.
pub fn merge(base: &mut Value, top: Value) {
    match (base, top) {
        (Value::Object(base), Value::Object(top)) => merge_map(base, top),
        (Value::Array(base), Value::Array(top)) => {
            for value in top {
                if !base.contains(&value) {
                    base.push(value);
                }
            }
        }
        (base, top) => *base = top,
    }
}
