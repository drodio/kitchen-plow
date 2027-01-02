use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Serialize, Deserialize)]
pub struct Project {
    pub name: String,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wiki: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub created_worktree: bool,
}

impl Project {
    /// Where the kitchen's config lives: a worktree kitchen's untracked files are in its source.
    pub fn config_folder(&self) -> &Path {
        self.source.as_deref().unwrap_or(&self.cwd)
    }
}

/// The kitchen root holding the kitchen at `instance`, `<root>/kitchens/<id>`.
pub fn kitchen_root(instance: &Path) -> Option<&Path> {
    instance.parent().and_then(Path::parent)
}

pub fn read(home: &Path) -> Result<Project> {
    Ok(serde_json::from_slice(&fs::read(
        home.join("project.json"),
    )?)?)
}

/// The calling agent's own kitchen: `KITCHEN_INSTANCE`, canonical, when it names a saved kitchen
/// under `root`. A stale or foreign marker is None, so the caller is treated as a shell.
pub fn agent_instance(root: &Path) -> Result<Option<PathBuf>> {
    let kitchens = match fs::canonicalize(root.join("kitchens")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        kitchens => kitchens?,
    };
    Ok(std::env::var_os("KITCHEN_INSTANCE")
        .and_then(|instance| fs::canonicalize(instance).ok())
        .filter(|instance| instance.parent() == Some(kitchens.as_path()) && read(instance).is_ok()))
}

/// How `resolve` picks a kitchen when none is named.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    /// The agent's own kitchen, else the nearest saved kitchen at or above the folder.
    Find,
    /// The kitchen saved for exactly this folder, created if there is none.
    Open,
    /// The kitchen saved for exactly this folder, refused if there is none.
    Resume,
}

/// Finds the kitchen for `cwd` as `lookup` says. Returns the kitchen and whether it is new.
pub fn resolve(
    root: &Path,
    name: Option<&str>,
    cwd: &Path,
    lookup: Lookup,
) -> Result<(PathBuf, bool)> {
    if let Some(name) = name {
        return select(root, name, cwd).map(|home| (home, false));
    }
    let kitchens = root.join("kitchens");
    let cwd = fs::canonicalize(cwd)?;
    // Opening uses exactly this folder, even inside an agent, so nested kitchens can exist.
    if lookup != Lookup::Find {
        if let Some(home) = saved_home(&kitchens, &cwd)? {
            return Ok((home, false));
        }
        if lookup == Lookup::Resume {
            bail!(
                "No saved kitchen in this folder to resume. Run kitchen open here to start a new one, or pass --kitchen NAME to resume another (kitchen ls lists them)."
            );
        }
        let home = kitchens.join(key(&cwd));
        let source = cwd.clone();
        return Ok((add(&home, cwd, source, false)?, true));
    }
    if let Some(home) = nearest(root, &cwd)? {
        return Ok((home, false));
    }
    if git(&cwd, &["rev-parse", "--show-toplevel"]).is_some() {
        bail!(
            "No kitchen for this folder or any folder above it in this checkout. Run kitchen open in the folder whose kitchen you want, or pass --kitchen NAME."
        )
    }
    bail!(
        "No kitchen for this folder. Run kitchen open in the folder whose kitchen you want, or pass --kitchen NAME."
    )
}

/// The kitchen an agent runs in, else the nearest saved kitchen at or above `cwd`: inside git up
/// to the checkout's top folder, outside git only this folder's own.
pub fn nearest(root: &Path, cwd: &Path) -> Result<Option<PathBuf>> {
    let kitchens = root.join("kitchens");
    if let Some(instance) = agent_instance(root)? {
        return Ok(Some(instance));
    }
    let cwd = fs::canonicalize(cwd)?;
    let top = git(&cwd, &["rev-parse", "--show-toplevel"]).map(PathBuf::from);
    for parent in cwd.ancestors() {
        if let Some(home) = saved_home(&kitchens, parent)? {
            return Ok(Some(home));
        }
        if top.as_deref().is_none_or(|top| top == parent) {
            break;
        }
    }
    Ok(None)
}

/// Opens the kitchen of worktree `name` beside the current one, adding the worktree when it is missing.
pub fn open_worktree(root: &Path, cwd: &Path, name: &str) -> Result<(PathBuf, bool)> {
    if matches!(name, "" | "." | "..") || name.contains('/') {
        bail!("worktree name '{name}' must be one folder name");
    }
    let source = git(cwd, &["rev-parse", "--show-toplevel"])
        .map(PathBuf::from)
        .context("kitchen open NAME needs a git work tree; run it inside one")?;
    let target =
        worktree_folder(&source, name).context("cannot find this work tree's repository")?;
    let created = if target.exists() {
        check_worktree_of(&source, &target)?;
        false
    } else {
        let branch = format!("refs/heads/{name}");
        let exists = git(&source, &["rev-parse", "--verify", "--quiet", &branch]).is_some();
        if exists {
            add_worktree(&source, &[target.as_os_str(), name.as_ref()])?;
        } else {
            add_worktree(&source, &["-b".as_ref(), name.as_ref(), target.as_os_str()])?;
        }
        true
    };
    let target = fs::canonicalize(&target)?;
    let kitchens = root.join("kitchens");
    if let Some(home) = saved_home(&kitchens, &target)? {
        if created {
            let _lock = lock_for_open(&home)?;
            let mut project = read(&home)?;
            project.created_worktree = true;
            save(&home, &project)?;
        }
        return Ok((home, false));
    }
    let home = kitchens.join(key(&target));
    Ok((add(&home, target, source, created)?, true))
}

/// Refuses `target`, a folder that exists, unless it is a worktree of `source`'s repository.
fn check_worktree_of(source: &Path, target: &Path) -> Result<()> {
    let target = fs::canonicalize(target)?;
    if git(&target, &["rev-parse", "--show-toplevel"]).map(PathBuf::from) != Some(target.clone())
        || common_dir(&target) != common_dir(source)
    {
        bail!(
            "{} exists but isn't a worktree of this repo; pick another name",
            target.display()
        );
    }
    Ok(())
}

fn add_worktree(source: &Path, args: &[&std::ffi::OsStr]) -> Result<()> {
    let mut add = git_command();
    add.arg("-C").arg(source).args(["worktree", "add"]);
    let out = add.args(args).stdin(Stdio::null()).output()?;
    if !out.status.success() {
        bail!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Adds cook `name`'s own worktree of `folder`'s repository, where `kitchen open NAME` would put
/// one. Returns it and the folder inside it that matches `folder`. It is on no branch, so the cook
/// starts at the current commit whatever branches earlier cooks left behind.
pub fn add_cook_worktree(folder: &Path, name: &str) -> Result<(PathBuf, PathBuf)> {
    if name.contains('/') {
        bail!("invalid agent name; use letters, digits, underscore or hyphen");
    }
    let folder = fs::canonicalize(folder)?;
    let source = git(&folder, &["rev-parse", "--show-toplevel"])
        .map(PathBuf::from)
        .context("--worktree needs a git work tree, and this kitchen's folder isn't in one")?;
    if git(&source, &["rev-parse", "--show-superproject-working-tree"]).is_some() {
        bail!("--worktree doesn't work in a Git submodule; add a worktree yourself and pass --cwd");
    }
    let inside = folder.strip_prefix(&source)?;
    let target =
        worktree_folder(&source, name).context("cannot find this work tree's repository")?;
    if target.exists() {
        check_worktree_of(&source, &target)?;
        bail!(
            "{} already exists. To use it, hire {name} with --cwd {}; for a new one, pick another name or remove it with git worktree remove.",
            target.display(),
            target.join(inside).display()
        );
    }
    if git(&source, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_none() {
        bail!("--worktree needs a commit to start from, and this repository has none yet");
    }
    let committed = format!("HEAD:{}", inside.to_string_lossy());
    if git(&source, &["rev-parse", "--verify", "--quiet", &committed]).is_none() {
        bail!(
            "{} isn't in the current commit, so a new worktree wouldn't have it; commit it first",
            inside.display()
        );
    }
    add_worktree(&source, &["--detach".as_ref(), target.as_os_str()])?;
    let target = fs::canonicalize(target)?;
    let cwd = target.join(inside);
    Ok((target, cwd))
}

/// The folder `kitchen open NAME` run in `dir` uses: NAME beside the checkout when the shared repo
/// is bare (e.g. `.bare`), else CLONE-NAME beside the clone.
fn worktree_folder(dir: &Path, name: &str) -> Option<PathBuf> {
    let shared = git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    if git(Path::new(&shared), &["rev-parse", "--is-bare-repository"])? == "true" {
        let top = git(dir, &["rev-parse", "--show-toplevel"])?;
        return Some(Path::new(&top).parent()?.join(name));
    }
    let clone = Path::new(&shared).parent()?;
    Some(clone.with_file_name(format!("{}-{name}", clone.file_name()?.to_string_lossy())))
}

/// The NAME that `kitchen open NAME` run in `source` maps to `folder`: what follows the folder of
/// an empty NAME.
pub fn worktree_name(source: &Path, folder: &Path) -> Option<String> {
    let stem = worktree_folder(source, "")?;
    let name = folder.to_str()?.strip_prefix(stem.to_str()?)?;
    Some(name.to_owned())
}

/// Holds kitchen `home`'s lifecycle lock while an open writes its files, waiting for a close or
/// another open to finish. A running supervisor holds the lock itself and keeps a close from
/// deleting the kitchen, so then there is nothing to take.
pub fn lock_for_open(home: &Path) -> Result<Option<crate::platform::KitchenLock>> {
    if let Ok(lock) = crate::platform::lock_kitchen(home, std::time::Duration::ZERO) {
        return Ok(Some(lock));
    }
    if crate::platform::answers(home) {
        return Ok(None);
    }
    crate::platform::lock_kitchen(home, std::time::Duration::from_secs(10)).map(Some)
}

fn add(home: &Path, cwd: PathBuf, source: PathBuf, created_worktree: bool) -> Result<PathBuf> {
    let _lock = lock_for_open(home)?;
    fs::create_dir_all(home)?;
    let repo = repo(&cwd);
    let prefix = repo.as_ref().map(|r| r.prefix.as_str());
    let folder_name = |dir: &Path| -> Result<String> {
        let folder = dir.file_name().context("project folder has no name")?;
        Ok(name(&folder.to_string_lossy(), prefix))
    };
    // Below a checkout's top folder, the kitchen is named after the top folder's kitchen and the
    // path inside it, so web/admin in myapp is myapp-web-admin. A saved top-folder
    // kitchen supplies that name and its wiki, so a renamed origin or a legacy wiki id still
    // lines up; only without one are they worked out here.
    let top = git(&cwd, &["rev-parse", "--show-toplevel"]).map(PathBuf::from);
    let inside = top
        .as_deref()
        .and_then(|top| Some((top, cwd.strip_prefix(top).ok()?)))
        .filter(|(_, inside)| !inside.as_os_str().is_empty());
    let saved_top = match (inside, home.parent()) {
        (Some((top, _)), Some(kitchens)) => saved_home(kitchens, top)?
            .map(|top_home| read(&top_home).map(|project| (wiki_id(&project), project.name)))
            .transpose()?,
        _ => None,
    };
    let (kitchen_name, wiki) = match inside {
        Some((top, inside)) => {
            let inside: Vec<_> = inside.iter().map(|part| part.to_string_lossy()).collect();
            let (wiki, base) = match saved_top {
                Some(saved) => saved,
                None => (
                    repo.as_ref().map_or_else(|| key(top), |r| r.wiki.clone()),
                    folder_name(top)?,
                ),
            };
            (format!("{base}-{}", inside.join("-")), wiki)
        }
        None => (
            folder_name(&cwd)?,
            repo.as_ref().map_or_else(|| key(&cwd), |r| r.wiki.clone()),
        ),
    };
    let project = Project {
        name: kitchen_name,
        wiki: Some(wiki),
        cwd,
        source: Some(source),
        created_worktree,
    };
    save(home, &project)?;
    Ok(home.to_owned())
}

fn save(home: &Path, project: &Project) -> Result<()> {
    crate::platform::atomic(&home.join("project.json"), &serde_json::to_vec(project)?)
}

/// The kitchen whose ID is exactly `id`; names never match, so it can't pick a namesake.
pub fn by_id(root: &Path, id: &str) -> Result<PathBuf> {
    let home = root.join("kitchens").join(id);
    if matches!(id, "" | "." | "..") || id.contains('/') || !home.join("project.json").exists() {
        bail!("unknown kitchen id: {id}; kitchen ls lists them");
    }
    Ok(home)
}

fn select(root: &Path, name: &str, cwd: &Path) -> Result<PathBuf> {
    let mut all = Vec::new();
    for home in homes(root)? {
        all.push((read(&home)?, home));
    }
    let worktree = worktree_folder(cwd, name);
    for rule in 0..3 {
        let mut matches: Vec<_> = all
            .iter()
            .filter(|(project, path)| match rule {
                0 => project.name == name,
                1 => path.file_name().is_some_and(|id| id == name),
                _ => worktree.as_ref() == Some(&project.cwd),
            })
            .collect();
        match matches.len() {
            0 => continue,
            1 => return Ok(matches.remove(0).1.clone()),
            _ => bail!(
                "ambiguous kitchen name: {name}; select it with --kitchen-id and its ID from kitchen ls"
            ),
        }
    }
    bail!("unknown kitchen: {name}; run kitchen open from that project folder first")
}

pub struct Repo {
    /// Prefix for kitchen names: the `origin` name, else the name of the folder holding the git directory.
    pub prefix: String,
    /// Wiki name: the `origin` name, else that folder's name plus a short hash of its path, so namesakes differ.
    pub wiki: String,
}

/// The repo a project folder belongs to. None outside git, including plain folders nested in a `.bare` root.
pub fn repo(cwd: &Path) -> Option<Repo> {
    let common = fs::canonicalize(git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?)
    .ok()?;
    let holder = common.parent()?;
    if git(cwd, &["rev-parse", "--show-toplevel"]).is_none()
        && fs::canonicalize(cwd).ok()?.as_path() != holder
    {
        return None;
    }
    origin(cwd)
        .map(|name| Repo {
            prefix: name.clone(),
            wiki: name,
        })
        .or_else(|| {
            let prefix = holder.file_name()?.to_string_lossy().into_owned();
            Some(Repo {
                wiki: format!("{prefix}-{}", &key(holder)[..8]),
                prefix,
            })
        })
}

/// Every checked-out work tree of the repository `cwd` belongs to, canonicalized: the main
/// checkout (unless the repository is bare) and each linked worktree. Git's list can be stale (a
/// moved worktree leaves its old path behind, and something else may now sit there), so an entry
/// counts only when its folder is itself the top of a checkout whose git common directory is
/// this same repository's.
pub fn worktrees(cwd: &Path) -> Vec<PathBuf> {
    let Some(common) = common_dir(cwd) else {
        return Vec::new();
    };
    let Ok(out) = git_command()
        .arg("--git-dir")
        .arg(&common)
        .args(["worktree", "list", "--porcelain", "-z"])
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut found = Vec::new();
    // Each record is NUL-separated lines ending in an empty line; the first names the folder.
    for record in text.split("\0\0") {
        let mut lines = record.split('\0');
        let Some(path) = lines.next().and_then(|l| l.strip_prefix("worktree ")) else {
            continue;
        };
        if lines.any(|l| l == "bare" || l.starts_with("prunable")) {
            continue;
        }
        let Ok(path) = fs::canonicalize(path) else {
            continue;
        };
        let top = git(&path, &["rev-parse", "--show-toplevel"])
            .and_then(|top| fs::canonicalize(top).ok());
        if top.as_ref() == Some(&path)
            && common_dir(&path).as_ref() == Some(&common)
            && !found.contains(&path)
        {
            found.push(path);
        }
    }
    found
}

fn common_dir(dir: &Path) -> Option<PathBuf> {
    git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .and_then(|dir| fs::canonicalize(dir).ok())
}

fn origin(cwd: &Path) -> Option<String> {
    git(cwd, &["config", "--get", "remote.origin.url"])
        .and_then(|url| {
            url.trim_end_matches('/')
                .trim_end_matches(".git")
                .rsplit(['/', ':'])
                .next()
                .map(str::to_owned)
        })
        .filter(|name| !name.is_empty() && name != "." && name != "..")
}

fn name(folder: &str, repo: Option<&str>) -> String {
    match repo {
        Some(repo) if folder != repo && !folder.starts_with(&format!("{repo}-")) => {
            format!("{repo}-{folder}")
        }
        _ => folder.into(),
    }
}

fn key(path: impl AsRef<Path>) -> String {
    crate::runtime::path_id(path.as_ref())
}

fn saved_home(kitchens: &Path, cwd: &Path) -> Result<Option<PathBuf>> {
    let home = kitchens.join(key(cwd));
    if home.join("project.json").exists() {
        return Ok(Some(home));
    }
    // Saved project paths let older directory IDs keep their state and sockets.
    let entries = match fs::read_dir(kitchens) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        entries => entries?,
    };
    for entry in entries {
        let home = entry?.path();
        if home.join("project.json").exists() && read(&home)?.cwd == cwd {
            return Ok(Some(home));
        }
    }
    Ok(None)
}

/// A git command that ignores any repository named by the environment, so it is about the folder
/// it is given.
fn git_command() -> Command {
    let mut git = Command::new("git");
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"] {
        git.env_remove(name);
    }
    git
}

/// Runs git in `cwd`, whatever repository the environment names.
fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = git_command()
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && !text.is_empty()).then_some(text)
}

/// The kitchen's wiki name. Kitchens saved before wiki names were stored keep the name they always
/// had.
fn wiki_id(project: &Project) -> String {
    project.wiki.clone().unwrap_or_else(|| {
        let cwd = &project.cwd;
        origin(cwd).unwrap_or_else(|| {
            key(git(cwd, &["rev-parse", "--show-toplevel"]).map_or(cwd.clone(), PathBuf::from))
        })
    })
}

/// Where the kitchen's wiki lives: `<root>/wiki/<id>`, for an id that is one plain folder name.
/// An older kitchen's wiki inside its own folder moves there, so that destination must not lead
/// out through a symlink.
fn wiki_path(home: &Path, id: &str) -> Result<PathBuf> {
    let one_name = !id.contains('/')
        && matches!(
            Path::new(id).components().collect::<Vec<_>>()[..],
            [std::path::Component::Normal(_)]
        );
    if !one_name {
        bail!("its wiki id {id:?} isn't a single folder name");
    }
    let wikis = kitchen_root(home)
        .context("invalid kitchen home")?
        .join("wiki");
    let path = wikis.join(id);
    let is_link = |p: &Path| fs::symlink_metadata(p).is_ok_and(|meta| meta.is_symlink());
    if home.join("wiki").is_dir() && (is_link(&wikis) || is_link(&path)) {
        bail!(
            "its old wiki would move through the symlink {}",
            if is_link(&wikis) { &wikis } else { &path }.display()
        );
    }
    Ok(path)
}

/// The kitchen's wiki folder as it is on disk now, without creating or moving it.
pub fn wiki_folder(home: &Path) -> Result<PathBuf> {
    let shared = wiki_path(home, &wiki_id(&read(home)?))?;
    let inside = home.join("wiki");
    if !shared.exists() && inside.is_dir() {
        return Ok(inside);
    }
    Ok(shared)
}

/// The kitchen's wiki folder, and whether this call created it.
pub fn wiki(home: &Path) -> Result<(PathBuf, bool)> {
    let mut project = read(home)?;
    let id = wiki_id(&project);
    let path = wiki_path(home, &id)?;
    if project.wiki.is_none() {
        project.wiki = Some(id);
        save(home, &project)?;
    }
    fs::create_dir_all(path.parent().unwrap())?;
    if !path.exists() && home.join("wiki").is_dir() {
        fs::rename(home.join("wiki"), &path)?;
        crate::platform::link(&path, &home.join("wiki"))?;
    }
    let created = !path.exists();
    fs::create_dir_all(&path)?;
    Ok((path, created))
}

/// Runs `<source>/.kitchen/<script>.sh` in the project folder; a failure becomes a warning.
pub fn script(home: &Path, script: &str) -> Option<String> {
    let project = read(home).ok()?;
    let source = project.config_folder();
    let path = source.join(".kitchen").join(format!("{script}.sh"));
    if !path.is_file() || !project.cwd.is_dir() {
        return None;
    }
    let status = Command::new("bash")
        .arg(&path)
        .current_dir(&project.cwd)
        .env("KITCHEN_NAME", &project.name)
        .env("KITCHEN_SOURCE", source)
        .stdin(Stdio::null())
        .stdout(std::io::stderr())
        .status();
    match status {
        Ok(status) if status.success() => None,
        Ok(status) => Some(format!("{} exited with {status}", path.display())),
        Err(error) => Some(format!("{} could not run: {error}", path.display())),
    }
}

/// Removes a worktree kitchen created, unless an agent is still running or it holds work found nowhere else.
/// Never touches the branch.
pub fn remove_worktree(home: &Path, stopped: bool) -> Result<Option<serde_json::Value>> {
    let mut project = read(home)?;
    if !project.created_worktree || !project.cwd.exists() {
        return Ok(None);
    }
    let cwd = project.cwd.clone();
    let kept = |reason: String| {
        Ok(Some(
            serde_json::json!({"path":cwd,"removed":false,"reason":reason}),
        ))
    };
    if !stopped {
        return kept(
            "kept: an agent is still running; stop it, then run git worktree remove".into(),
        );
    }
    let on_nothing = |cwd: &Path| {
        let on = [
            "for-each-ref",
            "--contains",
            "HEAD",
            "refs/heads",
            "refs/tags",
        ];
        let lost = git(cwd, &["symbolic-ref", "-q", "HEAD"]).is_none() && git(cwd, &on).is_none();
        Ok(lost.then(|| "kept: its detached HEAD is on no branch or tag; create a branch for it, then run git worktree remove".into()))
    };
    if let Some(reason) = discard(home, &cwd, on_nothing)? {
        return kept(reason);
    }
    project.created_worktree = false;
    save(home, &project)?;
    Ok(Some(serde_json::json!({"path":cwd,"removed":true})))
}

/// Removes the worktree `add_cook_worktree` made for a cook that has left. Returns why it was kept,
/// if it was: it holds work that is nowhere else, or commits only its own branch has.
pub fn remove_cook_worktree(home: &Path, cwd: &Path) -> Result<Option<String>> {
    discard(home, cwd, |cwd| {
        // The full ref: a tag of the same name would change the short one.
        let head = git(cwd, &["symbolic-ref", "-q", "HEAD"]);
        let branch = head.as_deref().and_then(|r| r.strip_prefix("refs/heads/"));
        let mut list = git_command();
        list.arg("-C")
            .arg(cwd)
            .args(["rev-list", "--count", "HEAD", "--not", "--remotes"]);
        if let Some(branch) = branch {
            list.arg(format!("--exclude={branch}"));
        }
        let out = list.arg("--branches").stdin(Stdio::null()).output()?;
        let count = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !out.status.success() {
            bail!(
                "git rev-list failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok((count != "0").then(|| {
            let on = branch.map_or("no branch".into(), |b| format!("branch {b} only"));
            format!("kept: it has {count} commit(s) on {on}, not pushed or merged; share them, then run git worktree remove")
        }))
    })
}

/// Removes worktree `cwd` of kitchen `home`, or returns why it is kept. `unshared` says whether its
/// commits are reason enough. Never touches a branch.
fn discard(
    home: &Path,
    cwd: &Path,
    unshared: impl Fn(&Path) -> Result<Option<String>>,
) -> Result<Option<String>> {
    // Another kitchen saved in a folder inside this worktree, or with a cook there, would lose it.
    let canonical_home = fs::canonicalize(home)?;
    for entry in fs::read_dir(home.parent().context("invalid kitchen home")?)? {
        let other = entry?.path();
        if fs::canonicalize(&other).ok().as_ref() == Some(&canonical_home)
            || !other.join("project.json").exists()
        {
            continue;
        }
        let nested = read(&other)?;
        if nested.cwd.starts_with(cwd) {
            return Ok(Some(format!(
                "kept: kitchen {} is saved in {} inside it; run git worktree remove when that kitchen is no longer needed",
                nested.name,
                nested.cwd.display()
            )));
        }
        let agents = match crate::supervisor::load(&other) {
            Ok(state) => state.agents,
            Err(error) => {
                return Ok(Some(format!(
                    "kept: can't tell whether kitchen {} works in it: {error:#}",
                    nested.name
                )));
            }
        };
        if let Some(a) = agents.values().find(|a| a.cwd.starts_with(cwd)) {
            return Ok(Some(format!(
                "kept: {} of kitchen {} works in it",
                a.name, nested.name
            )));
        }
    }
    let status = git_command()
        .arg("-C")
        .arg(cwd)
        .args([
            "status",
            "--porcelain",
            "--ignored",
            "--untracked-files=normal",
        ])
        .stdin(Stdio::null())
        .output()?;
    let listing = String::from_utf8_lossy(&status.stdout);
    let paths: Vec<_> = listing
        .lines()
        .map(|line| line.get(3..).unwrap_or(line))
        .collect();
    if !status.status.success() || !paths.is_empty() {
        let more = if paths.len() > 3 {
            format!(" and {} more", paths.len() - 3)
        } else {
            String::new()
        };
        return Ok(Some(format!(
            "kept: it has uncommitted, untracked or ignored files ({}{more}); commit or delete them, then run git worktree remove",
            paths[..paths.len().min(3)].join(", ")
        )));
    }
    if let Some(reason) = unshared(cwd)? {
        return Ok(Some(reason));
    }
    let common = git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .context("cannot find the worktree's repository")?;
    let out = git_command()
        .arg("--git-dir")
        .arg(common)
        .args(["worktree", "remove"])
        .arg(cwd)
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Ok(Some(format!(
            "kept: git worktree remove failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(None)
}

/// Refuses a kitchen record that close must not act on. The kitchens folder must be a real
/// folder directly in the canonical kitchen root, and the record a real folder directly in it, so
/// a symlink at either level can't point close at a folder elsewhere. Returns that folder's path
/// under the canonical root, the only path close deletes.
pub fn check_deletable(root: &Path, home: &Path) -> Result<PathBuf> {
    let real_dir = |path: &Path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
    let root = fs::canonicalize(root)?;
    let kitchens = root.join("kitchens");
    let entry = home
        .file_name()
        .filter(|id| !matches!(id.to_str(), Some("." | "..")))
        .map(|id| kitchens.join(id));
    let confined = real_dir(&kitchens)
        && entry.as_deref().is_some_and(real_dir)
        && home
            .parent()
            .map(fs::canonicalize)
            .transpose()
            .ok()
            .flatten()
            == Some(kitchens.clone());
    let Some(entry) = entry.filter(|_| confined) else {
        bail!(
            "Refused: {} isn't a kitchen folder in {}, so close won't stop or delete it. Remove it by hand if it is stale.",
            home.display(),
            kitchens.display()
        );
    };
    // Checked before close stops or deletes anything.
    wiki_path(&entry, &wiki_id(&read(&entry)?)).context("Refused")?;
    Ok(entry)
}

/// Deletes a closed kitchen's folder so the kitchen leaves `kitchen ls`, and returns how many
/// reports were still unread. Close calls it while holding the kitchen's
/// lifecycle lock. The project wiki lives outside the folder and is kept; one still inside an
/// older kitchen's folder is moved out first, and a kitchen whose inside wiki can't be moved is
/// kept.
pub fn forget(home: &Path) -> Result<usize> {
    let root = kitchen_root(home).context("invalid kitchen home")?;
    let home = check_deletable(root, home)?;
    let inside = home.join("wiki");
    if fs::symlink_metadata(&inside).is_ok_and(|meta| meta.is_dir()) {
        let (shared, _) = wiki(&home)?;
        if fs::symlink_metadata(&inside).is_ok_and(|meta| meta.is_dir()) {
            let (inside, shared) = (inside.display(), shared.display());
            bail!(
                "it has an old wiki at {inside}, and the project wiki already exists at {shared}. Move anything you need from {inside} into {shared}, then delete {inside}"
            );
        }
    }
    let unread = match fs::read(home.join("state.json")) {
        Ok(bytes) => crate::protocol::read_state(serde_json::from_slice(&bytes)?, "state file")?
            .reports
            .iter()
            .filter(|r| !r.acknowledged)
            .count(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error.into()),
    };
    // Checked again here, the last moment before deleting. Renaming the folder away first takes
    // the kitchen and its supervisor.lock off their paths at once, so a close interrupted while
    // deleting leaves no half-deleted kitchen, and nothing can lock a new file at that path while
    // the old one is still locked. Close deletes only the tombstone it renames here; one left by
    // a close interrupted after the rename stays in the deleting folder.
    let home = check_deletable(root, &home)?;
    let deleting = fs::canonicalize(root)?.join("deleting");
    fs::create_dir_all(&deleting)?;
    if !fs::symlink_metadata(&deleting).is_ok_and(|meta| meta.is_dir()) {
        bail!("{} isn't a real folder", deleting.display());
    }
    let id = home
        .file_name()
        .context("invalid kitchen home")?
        .to_string_lossy();
    let tombstone = deleting.join(format!("{id}-{}", std::process::id()));
    // Renaming onto an existing empty folder would replace it.
    if fs::symlink_metadata(&tombstone).is_ok() {
        bail!("{} already exists", tombstone.display());
    }
    fs::rename(&home, &tombstone)?;
    fs::remove_dir_all(tombstone)?;
    Ok(unread)
}

/// The homes of the kitchens under `root`, sorted; none if it has no kitchens folder.
pub fn homes(root: &Path) -> Result<Vec<PathBuf>> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    let kitchens = root.join("kitchens");
    let context = || format!("cannot list kitchens in {}", kitchens.display());
    let entries = match fs::read_dir(&kitchens) {
        Err(err) if err.kind() == NotFound => return Ok(Vec::new()),
        entries => entries.with_context(context)?,
    };
    let mut homes = Vec::new();
    for entry in entries {
        let home = entry.with_context(context)?.path();
        let marker = home.join("project.json");
        match fs::metadata(&marker) {
            Ok(_) => homes.push(home),
            Err(err) if matches!(err.kind(), NotFound | NotADirectory) => {}
            Err(err) => Err(err)
                .with_context(|| format!("cannot read {}", marker.display()))
                .with_context(context)?,
        }
    }
    homes.sort();
    Ok(homes)
}

pub fn list(root: &Path) -> Result<serde_json::Value> {
    let mut kitchens = Vec::new();
    for home in homes(root)? {
        let project = read(&home)?;
        // A supervisor holds its lock for as long as it runs, even while too busy to answer.
        let running = crate::platform::supervisor_running(&home);
        let id = home.file_name().map(|id| id.to_string_lossy().into_owned());
        // Only where the host has a session to show, as status says: a sous opened in the
        // foreground with no cook hired has none.
        let attachable = running
            && crate::supervisor::host(&home).is_ok_and(|host| host.attach_kitchen().is_ok());
        let attach = id
            .as_ref()
            .filter(|_| attachable)
            .map(|id| format!("kitchen attach --kitchen-id={}", crate::platform::quote(id)));
        kitchens.push(serde_json::json!({"id":id,"name":project.name,"cwd":project.cwd,"running":running,"attach_command":attach}));
    }
    Ok(serde_json::json!({"kitchens":kitchens}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_id_is_stable() {
        assert_eq!(key(Path::new("/example/kitchen")), "1c69126c541d6a37");
    }

    #[test]
    fn saved_directory_is_reused_when_its_id_differs() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project");
        fs::create_dir(&cwd).unwrap();
        let saved = root.path().join("kitchens/legacy-id");
        fs::create_dir_all(&saved).unwrap();
        let project = Project {
            name: "project".into(),
            cwd: fs::canonicalize(&cwd).unwrap(),
            wiki: None,
            source: None,
            created_worktree: false,
        };
        fs::write(
            saved.join("project.json"),
            serde_json::to_vec(&project).unwrap(),
        )
        .unwrap();
        for lookup in [Lookup::Find, Lookup::Open, Lookup::Resume] {
            assert_eq!(
                resolve(root.path(), None, &cwd, lookup).unwrap(),
                (saved.clone(), false)
            );
        }
        assert_eq!(
            fs::read_dir(root.path().join("kitchens")).unwrap().count(),
            1
        );
    }

    fn sh(dir: &Path, args: &[&str]) {
        let out = Command::new(args[0])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(&args[1..])
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A `.bare` layout at `dir` with the given origin and worktrees.
    fn bare(dir: &Path, origin: Option<&str>, worktrees: &[&str]) {
        let seed = dir.with_extension("seed");
        fs::create_dir_all(&seed).unwrap();
        sh(&seed, &["git", "init", "-q", "-b", "main"]);
        sh(
            &seed,
            &[
                "git",
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "seed",
            ],
        );
        fs::create_dir_all(dir).unwrap();
        sh(
            dir,
            &[
                "git",
                "clone",
                "-q",
                "--bare",
                seed.to_str().unwrap(),
                ".bare",
            ],
        );
        fs::write(dir.join(".git"), "gitdir: ./.bare\n").unwrap();
        sh(dir, &["git", "remote", "remove", "origin"]);
        if let Some(origin) = origin {
            sh(dir, &["git", "remote", "add", "origin", origin]);
        }
        for w in worktrees {
            if *w == "main" {
                sh(dir, &["git", "worktree", "add", "-q", "main", "main"]);
            } else {
                sh(dir, &["git", "worktree", "add", "-q", "-b", w, w, "main"]);
            }
        }
        fs::remove_dir_all(seed).unwrap();
    }

    fn plain_repo(dir: &Path, origin: Option<&str>) {
        fs::create_dir_all(dir).unwrap();
        sh(dir, &["git", "init", "-q"]);
        if let Some(origin) = origin {
            sh(dir, &["git", "remote", "add", "origin", origin]);
        }
    }

    fn scratch() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn opened(root: &Path, cwd: &Path) -> Project {
        let (home, created) = resolve(&root.join("home"), None, cwd, Lookup::Open).unwrap();
        assert!(created);
        read(&home).unwrap()
    }

    #[test]
    fn subfolder_kitchens_are_named_by_their_path() {
        let root = scratch();
        let r = root.path();
        let monorepo = r.join("monorepo");
        fs::create_dir_all(monorepo.join("web/admin")).unwrap();
        plain_repo(&monorepo, Some("git@github.com:team/monorepo.git"));
        assert_eq!(opened(r, &monorepo.join("web")).name, "monorepo-web");
        assert_eq!(
            opened(r, &monorepo.join("web/admin")).name,
            "monorepo-web-admin"
        );
        assert_eq!(opened(r, &monorepo).name, "monorepo");
        bare(
            &r.join("tool-cli"),
            Some("git@github.com:example/tool-cli.git"),
            &["gui"],
        );
        // A clone in a folder named differently from its origin.
        let clone = r.join("mono-clone");
        fs::create_dir_all(clone.join("web")).unwrap();
        plain_repo(&clone, Some("git@github.com:team/monorepo.git"));
        let top = opened(r, &clone).name;
        assert_eq!(top, "monorepo-mono-clone");
        assert_eq!(opened(r, &clone.join("web")).name, format!("{top}-web"));
        let web = r.join("tool-cli/gui/web");
        fs::create_dir(&web).unwrap();
        assert_eq!(opened(r, &web).name, "tool-cli-gui-web");
    }

    #[test]
    fn kitchen_names_follow_the_repo() {
        let root = scratch();
        let r = root.path();
        bare(
            &r.join("tool-cli"),
            Some("git@github.com:example/tool-cli.git"),
            &["main", "gui"],
        );
        bare(
            &r.join("chat"),
            Some("https://github.com/example/chat.git"),
            &["main", "chat-sms"],
        );
        bare(
            &r.join("kitchen"),
            Some("git@github.com:example/kitchen.git"),
            &["main"],
        );
        plain_repo(&r.join("desk"), Some("git@github.com:example/desk.git"));
        fs::create_dir(r.join("notes")).unwrap();
        for (folder, name, wiki) in [
            ("tool-cli/main", "tool-cli-main", "tool-cli"),
            ("tool-cli/gui", "tool-cli-gui", "tool-cli"),
            ("chat/chat-sms", "chat-sms", "chat"),
            ("desk", "desk", "desk"),
            ("kitchen/main", "kitchen-main", "kitchen"),
            ("kitchen", "kitchen", "kitchen"),
        ] {
            let project = opened(r, &r.join(folder));
            assert_eq!(
                (project.name.as_str(), project.wiki.as_deref()),
                (name, Some(wiki)),
                "{folder}"
            );
        }
        let notes = opened(r, &r.join("notes"));
        assert_eq!(notes.name, "notes");
        assert_eq!(
            notes.wiki,
            Some(key(fs::canonicalize(r.join("notes")).unwrap()))
        );
    }

    #[test]
    fn remote_less_worktrees_share_one_wiki_and_namesakes_do_not() {
        let root = scratch();
        let r = root.path();
        bare(&r.join("proj"), None, &["main", "gui"]);
        let main = opened(r, &r.join("proj/main"));
        let gui = opened(r, &r.join("proj/gui"));
        let id = format!(
            "proj-{}",
            &key(fs::canonicalize(r.join("proj")).unwrap())[..8]
        );
        assert_eq!(main.wiki.as_deref(), Some(id.as_str()));
        assert_eq!(gui.wiki, main.wiki);
        assert_eq!(
            (main.name.as_str(), gui.name.as_str()),
            ("proj-main", "proj-gui")
        );
        plain_repo(&r.join("a/app"), None);
        plain_repo(&r.join("b/app"), None);
        let (a, b) = (opened(r, &r.join("a/app")), opened(r, &r.join("b/app")));
        assert_eq!((a.name.as_str(), b.name.as_str()), ("app", "app"));
        assert_ne!(a.wiki, b.wiki);
        assert!(a.wiki.unwrap().starts_with("app-"));
        let home = r.join("home");
        let ambiguous = resolve(&home, Some("app"), r, Lookup::Find).unwrap_err();
        assert!(ambiguous.to_string().contains("ambiguous kitchen name"));
        assert_eq!(
            resolve(&home, Some("gui"), &r.join("proj/main"), Lookup::Find)
                .unwrap()
                .0,
            resolve(&home, None, &r.join("proj/gui"), Lookup::Find)
                .unwrap()
                .0
        );
    }

    #[test]
    fn sibling_worktree_kitchen_resolves_by_short_name() {
        let root = scratch();
        let r = root.path();
        bare(
            &r.join("tool-cli"),
            Some("git@github.com:example/tool-cli.git"),
            &["main", "gui"],
        );
        let home = r.join("home");
        let (gui, _) = resolve(&home, None, &r.join("tool-cli/gui"), Lookup::Open).unwrap();
        resolve(&home, None, &r.join("tool-cli/main"), Lookup::Open).unwrap();
        for name in [
            "gui",
            "tool-cli-gui",
            gui.file_name().unwrap().to_str().unwrap(),
        ] {
            assert_eq!(
                resolve(&home, Some(name), &r.join("tool-cli/main"), Lookup::Find)
                    .unwrap()
                    .0,
                gui
            );
        }
        assert!(resolve(&home, Some("gui"), &r.join("notes"), Lookup::Find).is_err());
    }

    #[test]
    fn close_keeps_a_created_worktree_while_an_agent_runs() {
        let root = scratch();
        let r = root.path();
        bare(&r.join("proj"), None, &["main"]);
        let home = r.join("home");
        let (kitchen, _) = open_worktree(&home, &r.join("proj/main"), "gui").unwrap();
        assert!(read(&kitchen).unwrap().created_worktree);
        let kept = remove_worktree(&kitchen, false).unwrap().unwrap();
        assert_eq!(kept["removed"], false);
        assert!(kept["reason"].as_str().unwrap().contains("still running"));
        assert!(r.join("proj/gui").is_dir());
        assert_eq!(
            remove_worktree(&kitchen, true).unwrap().unwrap()["removed"],
            true
        );
        assert!(!read(&kitchen).unwrap().created_worktree);
    }

    #[test]
    fn close_keeps_a_created_worktree_holding_a_nested_kitchen() {
        let root = scratch();
        let r = root.path();
        bare(&r.join("proj"), None, &["main"]);
        let home = r.join("home");
        let (kitchen, _) = open_worktree(&home, &r.join("proj/main"), "gui").unwrap();
        let cos = r.join("proj/gui/cos");
        fs::create_dir(&cos).unwrap();
        let (nested, created) = resolve(&home, None, &cos, Lookup::Open).unwrap();
        assert!(created);
        let kept = remove_worktree(&kitchen, true).unwrap().unwrap();
        assert_eq!(kept["removed"], false);
        let reason = kept["reason"].as_str().unwrap();
        assert!(
            reason.starts_with("kept: kitchen proj-gui-cos is saved in"),
            "{reason}"
        );
        assert!(r.join("proj/gui").is_dir());
        fs::remove_dir_all(nested).unwrap();
        assert_eq!(
            remove_worktree(&kitchen, true).unwrap().unwrap()["removed"],
            true
        );
    }

    #[test]
    fn a_saved_top_kitchen_supplies_its_subfolders_name_and_wiki() {
        let root = scratch();
        let r = root.path();
        let home = r.join("home");
        // The origin is renamed after the top kitchen was saved.
        let repo = r.join("app");
        fs::create_dir_all(repo.join("web")).unwrap();
        plain_repo(&repo, Some("git@github.com:team/monorepo.git"));
        let top = opened(r, &repo);
        assert_eq!(top.name, "monorepo-app");
        sh(
            &repo,
            &[
                "git",
                "remote",
                "set-url",
                "origin",
                "git@github.com:team/renamed.git",
            ],
        );
        let web = opened(r, &repo.join("web"));
        assert_eq!(web.name, "monorepo-app-web");
        assert_eq!(web.wiki, top.wiki);
        // A legacy top kitchen without an origin or a saved wiki name keeps its path-based wiki.
        let legacy = r.join("legacy");
        fs::create_dir_all(legacy.join("web")).unwrap();
        plain_repo(&legacy, None);
        let legacy = fs::canonicalize(legacy).unwrap();
        let old = home.join("kitchens/old");
        fs::create_dir_all(&old).unwrap();
        fs::write(
            old.join("project.json"),
            serde_json::to_vec(&serde_json::json!({"name":"legacy","cwd":legacy})).unwrap(),
        )
        .unwrap();
        let child = opened(r, &legacy.join("web"));
        assert_eq!(child.name, "legacy-web");
        assert_eq!(child.wiki, Some(key(&legacy)));
        assert_eq!(
            wiki(&old).unwrap().0,
            wiki(
                &resolve(&home, None, &legacy.join("web"), Lookup::Find)
                    .unwrap()
                    .0
            )
            .unwrap()
            .0
        );
    }

    #[test]
    fn saved_kitchen_without_a_wiki_name_keeps_its_old_wiki() {
        let root = scratch();
        let r = root.path();
        bare(&r.join("proj"), None, &["main", "gui"]);
        let gui = fs::canonicalize(r.join("proj/gui")).unwrap();
        let home = r.join("home/kitchens/old");
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join("project.json"),
            serde_json::to_vec(&serde_json::json!({"name":"gui","cwd":gui})).unwrap(),
        )
        .unwrap();
        let (path, _) = wiki(&home).unwrap();
        assert_eq!(path, r.join("home/wiki").join(key(&gui)));
        assert_eq!(read(&home).unwrap().wiki, Some(key(&gui)));
        bare(
            &r.join("named"),
            Some("git@github.com:o/named.git"),
            &["main"],
        );
        let main = fs::canonicalize(r.join("named/main")).unwrap();
        fs::write(
            home.join("project.json"),
            serde_json::to_vec(&serde_json::json!({"name":"main","cwd":main})).unwrap(),
        )
        .unwrap();
        assert_eq!(wiki(&home).unwrap().0, r.join("home/wiki/named"));
    }
}
