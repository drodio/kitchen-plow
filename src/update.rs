//! `kitchen update`: replaces this binary with the newest release.
//!
//! Releases are GitHub releases under `RELEASES`. The newest published one's
//! `latest.json`, signed, names it. Each release's files are in
//! `download/<tag>/`: a binary per platform, and `SHA256SUMS` signed with
//! the trusted comment `kitchen <tag>`. Both are checked against `RELEASE_KEY`
//! before anything is done with them. An update writes the new binary beside
//! this one and renames it over it, so the path that kitchens' links name
//! stays the same. Agents run that path straight away, so every running
//! supervisor is then restarted on the new binary; agents keep running.

use anyhow::{Context, Result, bail};
use minisign_verify::{PublicKey, Signature};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    os::unix::{fs::PermissionsExt, io::AsRawFd},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::LazyLock,
    time::{Duration, Instant},
};

const RELEASES: &str = "https://github.com/plow-pbc/kitchen/releases";
const INSTALL: &str =
    "curl -fsSL https://github.com/plow-pbc/kitchen/releases/latest/download/install.sh | sh";

/// The minisign public key (id 4A6D013116C5759E) that releases' `SHA256SUMS` and `latest.json` are
/// signed with: the base64 line of its public key file. Only the release
/// workflows load its secret half.
const RELEASE_KEY: &str = "RWSedcUWMQFtSqUudjZcwrlSNZhdpiJg41KYmGVXvc9oR1B8+ww7f4eF";

/// The newest published release's `latest.json`, under `RELEASES`.
const LATEST: &str = "latest/download/latest.json";

/// This build's number, set by the release workflow; none for a local build.
const BUILD: Option<&str> = option_env!("KITCHEN_BUILD_NUMBER");

static VERSION: LazyLock<String> = LazyLock::new(|| version_of(build().as_deref()));

/// `<cargo version> (<build>)`, or `<cargo version> (local)` for a local build.
pub fn version() -> &'static str {
    &VERSION
}

/// This build's number. Test-host builds take it from `KITCHEN_TEST_BUILD`,
/// so tests can run a stand-in release.
fn build() -> Option<String> {
    #[cfg(feature = "test-host")]
    if let Ok(build) = std::env::var("KITCHEN_TEST_BUILD") {
        return Some(build);
    }
    BUILD.map(str::to_owned)
}

fn version_of(build: Option<&str>) -> String {
    format!(
        "{} ({})",
        env!("CARGO_PKG_VERSION"),
        build.unwrap_or("local")
    )
}

fn tag_of(build: u64) -> String {
    format!("v{}-{build}", env!("CARGO_PKG_VERSION"))
}

#[derive(Deserialize, Debug, PartialEq)]
struct Release {
    tag: String,
    build: u64,
}

/// Where releases come from, and the key they must be signed with.
struct Source {
    url: String,
    key: PublicKey,
}

impl Source {
    fn releases() -> Result<Source> {
        let (url, key) = (RELEASES.to_owned(), RELEASE_KEY.to_owned());
        #[cfg(feature = "test-host")]
        let (url, key) = (
            std::env::var("KITCHEN_TEST_UPDATE_URL").unwrap_or(url),
            std::env::var("KITCHEN_TEST_RELEASE_KEY").unwrap_or(key),
        );
        Ok(Source {
            url,
            key: PublicKey::from_base64(&key)
                .ok()
                .context("this kitchen has no valid release key and cannot check releases")?,
        })
    }

    fn get(&self, path: &str) -> Result<Vec<u8>> {
        let url = format!("{}/{path}", self.url);
        let out = Command::new("curl")
            .args([
                "--fail",
                "--silent",
                "--show-error",
                "--location",
                "--max-time",
                "300",
            ])
            .arg(&url)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("could not download {url}: cannot run curl"))?;
        if !out.status.success() {
            bail!(
                "could not download {url}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(out.stdout)
    }

    /// `path`, once `path.minisig` signs it with the release key and, if
    /// given, carries the trusted comment `comment`.
    fn signed(&self, path: &str, comment: Option<&str>) -> Result<Vec<u8>> {
        let bytes = self.get(path)?;
        let signature = self.get(&format!("{path}.minisig"))?;
        verify(&self.key, &bytes, &signature, comment)
            .with_context(|| format!("{}/{path}", self.url))?;
        Ok(bytes)
    }
}

fn verify(key: &PublicKey, bytes: &[u8], signature: &[u8], comment: Option<&str>) -> Result<()> {
    let signature = std::str::from_utf8(signature)
        .ok()
        .and_then(|text| Signature::decode(text).ok())
        .context("has a signature that cannot be read")?;
    if key.verify(bytes, &signature, false).is_err() {
        bail!("is not signed with kitchen's release key");
    }
    if comment.is_some_and(|comment| signature.trusted_comment() != comment) {
        bail!("is signed for another release");
    }
    Ok(())
}

/// `kitchen update`: replaces the running executable, then restarts the
/// supervisors of the kitchens under `root`. With `restart_only`, the newly
/// installed binary runs only that restart, for the update that installed it.
pub fn run(root: &Path, restart_only: bool) -> Result<Value> {
    let exe = fs::canonicalize(std::env::current_exe()?)
        .context("cannot find this kitchen executable")?;
    if restart_only {
        return Ok(serde_json::to_value(restart_supervisors(root, &exe)?)?);
    }
    if build()
        .and_then(|build| build.parse::<u64>().ok())
        .is_none()
    {
        bail!(
            "this kitchen is a local build, not a release, so it cannot update itself; install a release with {INSTALL}"
        );
    }
    let mut result = update(&Source::releases()?, &exe)?;
    let pass = if result["updated"] == true {
        restart_from(root, &exe).with_context(|| {
            format!(
                "kitchen updated from {} to {}, but kitchens may still run the old build; run {} update --restart-supervisors to restart every running kitchen. {}",
                result["from"].as_str().unwrap_or_default(),
                result["to"].as_str().unwrap_or_default(),
                invocation(root, &exe),
                if_stopped(root, &exe)
            )
        })?
    } else {
        // An earlier update may have installed this build without restarting every kitchen.
        outdated_supervisors(root, &exe)?
    };
    result["restarted"] = json!(pass.restarted);
    result["finished"] = json!(pass.not_restarted.is_empty());
    if !pass.not_restarted.is_empty() {
        result["not_restarted"] = json!(pass.not_restarted);
    }
    if !pass.warnings.is_empty() {
        result["warnings"] = json!(pass.warnings);
    }
    Ok(result)
}

fn update(source: &Source, exe: &Path) -> Result<Value> {
    // Held from the check to the rename, so a concurrent update can't put an
    // older build over one that just landed. The build compared is the
    // installed binary's, which such an update may have replaced since this
    // process started.
    let _lock = lock(exe)?;
    let build = installed_build(exe)?;
    let latest = source.signed(LATEST, None)?;
    let latest: Release = serde_json::from_slice(&latest)
        .with_context(|| format!("{}/{LATEST} is not valid", source.url))?;
    let from = tag_of(build);
    if latest.build <= build {
        return Ok(json!({"updated":false,"from":from,"to":from}));
    }
    install(source, &latest, exe)?;
    Ok(json!({"updated":true,"from":from,"to":latest.tag}))
}

/// An exclusive lock on a file beside `exe`, released when dropped. The file
/// stays: removing it would let two updaters lock different files.
fn lock(exe: &Path) -> Result<fs::File> {
    let dir = exe.parent().unwrap_or(Path::new("."));
    let name = exe.file_name().unwrap_or_default().to_string_lossy();
    let path = dir.join(format!(".{name}.update.lock"));
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        bail!(
            "cannot lock {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }
    Ok(file)
}

/// The build number the binary at `exe` reports with `--version`.
fn installed_build(exe: &Path) -> Result<u64> {
    let out = Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok();
    out.filter(|out| out.status.success())
        .and_then(|out| {
            let version = String::from_utf8(out.stdout).ok()?;
            let build = version.split_whitespace().last()?;
            build.strip_prefix('(')?.strip_suffix(')')?.parse().ok()
        })
        .with_context(|| {
            format!(
                "cannot read the build of the installed kitchen from {} --version, so it was not replaced; reinstall a release with {INSTALL}",
                exe.display()
            )
        })
}

/// Downloads `release`'s binary for this platform, checks it against the
/// signed `SHA256SUMS`, and renames it over `exe`.
fn install(source: &Source, release: &Release, exe: &Path) -> Result<()> {
    let asset = asset()?;
    let folder = format!("download/{}", release.tag);
    let comment = format!("kitchen {}", release.tag);
    let sums = source.signed(&format!("{folder}/SHA256SUMS"), Some(&comment))?;
    let listed = String::from_utf8_lossy(&sums)
        .lines()
        .find_map(|line| {
            let (hash, file) = line.split_once("  ")?;
            (file == asset).then(|| hash.to_owned())
        })
        .with_context(|| format!("release {} has no {asset}", release.tag))?;
    let binary = source.get(&format!("{folder}/{asset}"))?;
    if format!("{:x}", Sha256::digest(&binary)) != listed {
        bail!(
            "the downloaded {asset} is not the one {}'s SHA256SUMS lists",
            release.tag
        );
    }
    let dir = exe.parent().unwrap_or(Path::new("."));
    let written = (|| -> std::io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(&binary)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))?;
        file.as_file().sync_all()?;
        file.persist(exe).map_err(|err| err.error)?;
        Ok(())
    })();
    written.with_context(|| format!("cannot replace {}", exe.display()))?;
    Ok(())
}

/// The release asset for this platform.
fn asset() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("kitchen-darwin-arm64"),
        ("macos", "x86_64") => Ok("kitchen-darwin-x86_64"),
        ("linux", "x86_64") => Ok("kitchen-linux-x86_64"),
        ("linux", "aarch64") => Ok("kitchen-linux-aarch64"),
        (os, arch) => bail!("kitchen has no release for {os} on {arch}"),
    }
}

/// A warning for each Claude agent of the kitchen at `home` that has not checked in on kitchen's
/// delivery mod, or one naming the kitchen if its supervisor gives no status within `window`.
fn check_ins(home: &Path, name: &str, window: Duration) -> Vec<String> {
    let deadline = Instant::now() + window;
    let status = loop {
        match crate::platform::request(home, &crate::protocol::Request::Status { full: false }) {
            Ok(status) => break status,
            Err(err) if Instant::now() >= deadline => {
                return vec![format!(
                    "{name}: its supervisor gave no status, so kitchen couldn't check that its agents can take tickets: {err:#}. See kitchen status"
                )];
            }
            Err(_) => std::thread::sleep(Duration::from_secs(1)),
        }
    };
    let rows = status["agents"].as_array().cloned().unwrap_or_default();
    let claude = rows.iter().filter(|row| row["backend"] == "claude");
    claude
        .filter_map(|row| crate::wait_for_delivery(home, row["name"].as_str()?).err())
        .map(|err| format!("{name}: {err:#}"))
        .collect()
}

/// What restarting the supervisors came to, by kitchen name.
#[derive(Default, Serialize, Deserialize)]
struct Pass {
    restarted: Vec<String>,
    /// Kitchens still on the old build, or left stopped. An update with any isn't finished.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    not_restarted: Vec<String>,
    warnings: Vec<String>,
}

/// Has the newly installed `exe` restart the supervisors, so it checks them in its own format,
/// which this older build may not read.
fn restart_from(root: &Path, exe: &Path) -> Result<Pass> {
    Command::new(exe)
        .args(["update", "--restart-supervisors"])
        .env("KITCHEN_HOME", root)
        .stdin(Stdio::null())
        .output()
        .map_err(anyhow::Error::from)
        .and_then(|out| {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !out.status.success() {
                bail!("{}: {}", out.status, stderr.trim());
            }
            serde_json::from_slice::<Pass>(&out.stdout)
                .with_context(|| format!("its answer is not valid: {}", stderr.trim()))
        })
        .with_context(|| format!("{} update --restart-supervisors failed", exe.display()))
}

/// `exe` as a shell command that acts on the kitchens under `root`.
fn invocation(root: &Path, exe: &Path) -> String {
    let quote = |path: &Path| crate::platform::quote(&path.to_string_lossy());
    format!("KITCHEN_HOME={} {}", quote(root), quote(exe))
}

fn if_stopped(root: &Path, exe: &Path) -> String {
    let open = invocation(root, exe);
    format!("If a kitchen stayed stopped, run {open} open --resume in its folder")
}

/// The running kitchens under `root` whose supervisor doesn't say it runs the build installed at
/// `exe`, with a warning for each. It restarts none.
fn outdated_supervisors(root: &Path, exe: &Path) -> Result<Pass> {
    let installed = installed_build(exe)?;
    let mut pass = Pass::default();
    for home in crate::project::homes(root)? {
        if !crate::platform::supervisor_running(&home) {
            continue;
        }
        let build = crate::platform::supervisor_build(&home);
        if (build.as_ref()).is_some_and(|build| build.ends_with(&format!("({installed})"))) {
            continue;
        }
        let name = kitchen_name(&home);
        let runs = build.map_or("didn't say which build it runs".into(), |build| {
            format!("runs kitchen {build}")
        });
        pass.warnings.push(format!(
            "{name}: its supervisor {runs}, and build {installed} is installed; run {} update --restart-supervisors to restart every running kitchen",
            invocation(root, exe)
        ));
        pass.not_restarted.push(name);
    }
    Ok(pass)
}

fn kitchen_name(home: &Path) -> String {
    crate::project::read(home)
        .map(|project| project.name)
        .unwrap_or_else(|_| home.display().to_string())
}

/// Stops each running supervisor under `root` and starts it again from
/// `exe`. Agents are left running; the new supervisor picks them up from
/// saved state. Every kitchen is restarted before any is checked, so a slow check doesn't leave
/// the rest on the old build. Warns about each that could not be restarted or checked.
fn restart_supervisors(root: &Path, exe: &Path) -> Result<Pass> {
    let (mut restarted, mut warnings) = (Vec::<(PathBuf, String)>::new(), Vec::new());
    let mut not_restarted = Vec::new();
    for home in crate::project::homes(root)? {
        let name = kitchen_name(&home);
        if !crate::platform::supervisor_running(&home) {
            continue;
        }
        // An older supervisor refuses requests in a newer format, so it is found, not asked.
        let pid = match crate::platform::supervisor_pids(&home)[..] {
            [pid] => pid,
            ref found => {
                warnings.push(format!(
                    "{name}: found {} processes that could be its supervisor, so it still runs the old build; stop the `kitchen supervisor` process whose KITCHEN_INSTANCE is {}, then run {} open in its folder",
                    found.len(),
                    home.display(),
                    invocation(root, exe)
                ));
                not_restarted.push(name);
                continue;
            }
        };
        // Ask it to exit, then kill it if it is still holding the lock. Each signal waits until
        // the pid is again proven to be this kitchen's only supervisor.
        let mut proven = true;
        for (signal, wait) in [
            (crate::platform::stop as fn(u32), 5),
            (crate::platform::kill, 2),
        ] {
            if crate::platform::supervisor_pids(&home) != [pid] {
                proven = false;
                break;
            }
            signal(pid);
            let deadline = Instant::now() + Duration::from_secs(wait);
            while crate::platform::supervisor_running(&home) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            if !crate::platform::supervisor_running(&home) {
                break;
            }
        }
        if !proven && crate::platform::supervisor_running(&home) {
            warnings.push(format!(
                "{name}: process {pid} stopped looking like its supervisor before it exited, so it was not killed and the kitchen still runs the old build; stop the `kitchen supervisor` process whose KITCHEN_INSTANCE is {}, then run {} open in its folder",
                home.display(),
                invocation(root, exe)
            ));
            not_restarted.push(name);
            continue;
        }
        if crate::platform::supervisor_running(&home) {
            warnings.push(format!("{name}: supervisor did not stop"));
            not_restarted.push(name);
            continue;
        }
        // An exiting supervisor frees its supervisor lock just before its lifecycle lock, and a
        // new one started in between would find the kitchen busy and exit.
        if let Err(err) = crate::platform::lock_kitchen(&home, Duration::from_secs(5)) {
            warnings.push(format!("{name}: {err:#}. {}", if_stopped(root, exe)));
            not_restarted.push(name);
            continue;
        }
        if let Err(err) = crate::ensure_supervisor(&home, exe, crate::supervisor::Start::Usual) {
            warnings.push(format!("{name}: {err:#}. {}", if_stopped(root, exe)));
            not_restarted.push(name);
            continue;
        }
        restarted.push((home, name));
    }
    for (home, name) in &restarted {
        warnings.extend(check_ins(home, name, Duration::from_secs(60)));
    }
    Ok(Pass {
        restarted: restarted.into_iter().map(|(_, name)| name).collect(),
        not_restarted,
        warnings,
    })
}

#[cfg(test)]
mod tests;
