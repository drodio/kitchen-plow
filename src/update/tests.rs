//! Updates from a local release server, signed with a key made for each
//! test, into a stand-in executable.

use super::*;

#[allow(dead_code)]
mod release {
    include!("../../tests/support/release.rs");
}
use release::{Key, Releases};

/// A kitchen that cannot report its build.
const OLD: &[u8] = b"the old kitchen";
const NEW: &[u8] = b"the new kitchen";

/// A stand-in kitchen that reports build `build` from `--version`.
fn stand_in(build: u64) -> Vec<u8> {
    format!(
        "#!/bin/sh\necho kitchen {} \\({build}\\)\n",
        env!("CARGO_PKG_VERSION")
    )
    .into_bytes()
}

/// A release server, the key kitchen trusts, and an installed stand-in.
struct World {
    dir: tempfile::TempDir,
    releases: Releases,
}

impl World {
    fn new() -> World {
        let world = World {
            dir: tempfile::tempdir().unwrap(),
            releases: Releases::new(),
        };
        world.install(&stand_in(41));
        world
    }

    fn exe(&self) -> std::path::PathBuf {
        self.dir.path().join("kitchen")
    }

    /// Installs a stand-in for `build` and updates it.
    fn update(&self, build: u64) -> Result<Value> {
        self.install(&stand_in(build));
        self.update_installed()
    }

    fn install(&self, bytes: &[u8]) {
        release::write_executable(&self.exe(), bytes, "700");
    }

    fn update_installed(&self) -> Result<Value> {
        update(&self.source(), &self.exe())
    }

    fn source(&self) -> Source {
        Source {
            url: self.releases.url.clone(),
            key: PublicKey::from_base64(&self.releases.key.public()).unwrap(),
        }
    }

    fn installed(&self) -> Vec<u8> {
        fs::read(self.exe()).unwrap()
    }

    fn untouched(&self, build: u64) {
        assert_eq!(self.installed(), stand_in(build));
        assert_eq!(self.others(), Vec::<String>::new(), "no temp file is left");
    }

    /// Files beside the installed kitchen, other than the update lock.
    fn others(&self) -> Vec<String> {
        fs::read_dir(self.dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != "kitchen" && name != ".kitchen.update.lock")
            .collect()
    }
}

fn error(result: Result<Value>) -> String {
    format!("{:#}", result.expect_err("the update fails"))
}

#[test]
fn version_shows_the_build_number_or_local() {
    let cargo = env!("CARGO_PKG_VERSION");
    assert_eq!(version_of(Some("42")), format!("{cargo} (42)"));
    assert_eq!(version_of(None), format!("{cargo} (local)"));
}

#[test]
fn a_signed_manifest_verifies_and_a_tampered_one_fails() {
    let key = Key::new();
    let public = PublicKey::from_base64(&key.public()).unwrap();
    let manifest = br#"{"tag":"v0.1.0-42","build":42}"#;
    let signature = key.sign(manifest, "kitchen v0.1.0-42");
    verify(&public, manifest, &signature, None).unwrap();
    verify(&public, manifest, &signature, Some("kitchen v0.1.0-42")).unwrap();
    let tampered = br#"{"tag":"v0.1.0-99","build":99}"#;
    let refused = verify(&public, tampered, &signature, None).unwrap_err();
    assert!(refused.to_string().contains("not signed"), "{refused}");
    let other = Key::new().sign(manifest, "kitchen v0.1.0-42");
    assert!(verify(&public, manifest, &other, None).is_err());
    let comment = verify(&public, manifest, &signature, Some("kitchen v0.1.0-41"));
    assert!(comment.unwrap_err().to_string().contains("another release"));
    assert!(verify(&public, manifest, b"garbage", None).is_err());
}

#[test]
fn update_renames_a_newer_build_over_the_executable() {
    let world = World::new();
    let tag = world.releases.release(42, NEW);
    let before = fs::metadata(world.exe()).unwrap();
    let answer = world.update(41).unwrap();
    assert_eq!(
        answer,
        json!({"updated": true, "from": tag_of(41), "to": tag})
    );
    assert_eq!(world.installed(), NEW);
    let after = fs::metadata(world.exe()).unwrap();
    assert_eq!(after.permissions().mode() & 0o777, 0o755);
    use std::os::unix::fs::MetadataExt;
    assert_ne!(
        after.ino(),
        before.ino(),
        "renamed over, not written in place"
    );
    assert_eq!(world.others(), Vec::<String>::new(), "no temp file is left");
}

#[test]
fn equal_or_lower_build_is_up_to_date() {
    let world = World::new();
    world.releases.release(42, NEW);
    for current in [42, 43] {
        let answer = world.update(current).unwrap();
        assert_eq!(
            answer,
            json!({"updated": false, "from": tag_of(current), "to": tag_of(current)})
        );
        world.untouched(current);
    }
}

#[test]
fn release_signature_rejections() {
    let world = World::new();
    let other = Key::new();
    let tag = tag_of(42);
    let sums = format!("download/{tag}/SHA256SUMS");
    let latest = format!("download/{tag}/latest.json");
    for (path, key, signed_for, expected) in [
        (latest.as_str(), &other, tag.as_str(), "not signed"),
        (sums.as_str(), &other, tag.as_str(), "not signed"),
        (
            sums.as_str(),
            &world.releases.key,
            "v0.1.0-41",
            "another release",
        ),
    ] {
        world.releases.release(42, NEW);
        let bytes = world.releases.get(path);
        world.releases.put_signed(path, &bytes, key, signed_for);
        assert!(error(world.update(41)).contains(expected));
        world.untouched(41);
    }
}

/// An unsigned SHA256SUMS edit fails its signature; a swapped binary fails
/// its checksum.
#[test]
fn corrupted_release_files_leave_install_untouched() {
    let asset = asset().unwrap();
    let sums = format!("{:x}  {asset}\n", Sha256::digest(b"evil"));
    for (file, body, expected) in [
        ("SHA256SUMS", sums.as_bytes(), "not signed"),
        (asset, b"evil".as_slice(), "SHA256SUMS lists"),
    ] {
        let world = World::new();
        let tag = world.releases.release(42, NEW);
        world
            .releases
            .put(&format!("download/{tag}/{file}"), body.to_vec());
        assert!(error(world.update(41)).contains(expected));
        world.untouched(41);
    }
}

#[test]
fn a_release_without_this_platform_is_refused() {
    let world = World::new();
    let tag = world.releases.release(42, NEW);
    world.releases.put_signed(
        &format!("download/{tag}/SHA256SUMS"),
        b"0000  kitchen-other-platform\n",
        &world.releases.key,
        &tag,
    );
    assert!(error(world.update(41)).contains("has no kitchen-"));
    world.untouched(41);
}

#[test]
fn a_missing_release_fails_without_touching_the_install() {
    let world = World::new();
    let message = error(world.update(41));
    assert!(message.contains("could not download"), "{message}");
    world.untouched(41);
}

#[test]
fn the_asset_names_match_the_release_names() {
    assert_eq!(asset().unwrap(), release::asset());
}

#[test]
fn the_compiled_in_release_key_is_a_minisign_public_key() {
    PublicKey::from_base64(RELEASE_KEY).expect("RELEASE_KEY parses");
}

/// Two updates started from the same old build: the second waits for the
/// first, then finds the installed kitchen already newer than the release it
/// read, and leaves it in place.
#[test]
fn a_waiting_update_never_installs_an_older_build_over_a_newer_one() {
    let world = World::new();
    world.releases.release(42, NEW);
    world.install(&stand_in(41));
    let lock = fs::File::create(world.dir.path().join(".kitchen.update.lock")).unwrap();
    use std::os::unix::io::AsRawFd;
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    let waiting = std::thread::spawn({
        let (source, exe) = (world.source(), world.exe());
        move || update(&source, &exe).unwrap()
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        world.installed(),
        stand_in(41),
        "the update waits for the lock"
    );
    let newer = stand_in(43);
    let tmp = world.dir.path().join("newer");
    release::write_executable(&tmp, &newer, "755");
    fs::rename(&tmp, world.exe()).unwrap();
    drop(lock);
    let answer = waiting.join().unwrap();
    assert_eq!(
        answer,
        json!({"updated": false, "from": tag_of(43), "to": tag_of(43)})
    );
    assert_eq!(world.installed(), newer);
}

#[test]
fn an_installed_kitchen_that_cannot_report_its_build_is_not_replaced() {
    let world = World::new();
    world.releases.release(42, NEW);
    world.install(OLD);
    let message = error(world.update_installed());
    assert!(message.contains("cannot read the build"), "{message}");
    assert!(
        message.ends_with(
            "with curl -fsSL https://github.com/plow-pbc/kitchen/releases/latest/download/install.sh | sh"
        ),
        "{message}"
    );
    assert_eq!(world.installed(), OLD);
    assert_eq!(world.others(), Vec::<String>::new(), "no temp file is left");
}

/// A supervisor that holds its lock but doesn't answer status stays on the
/// old binary, so the update must say so rather than skip it.
#[test]
fn an_unresponsive_supervisor_is_reported_not_skipped() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("kitchens/stuck");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("project.json"),
        json!({"name":"stuck","cwd":root.path()}).to_string(),
    )
    .unwrap();
    let lock = fs::File::create(home.join("supervisor.lock")).unwrap();
    use std::os::unix::io::AsRawFd;
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    let Pass {
        restarted,
        not_restarted,
        warnings,
    } = restart_supervisors(root.path(), Path::new("/nonexistent")).unwrap();
    assert_eq!(not_restarted, ["stuck"]);
    assert_eq!(restarted, Vec::<String>::new());
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].starts_with("stuck: "), "{warnings:?}");
    assert!(warnings[0].contains("old build"), "{warnings:?}");
    let open = invocation(root.path(), Path::new("/nonexistent"));
    assert!(
        warnings[0].ends_with(&format!("then run {open} open in its folder")),
        "{warnings:?}"
    );
}

#[test]
fn an_update_names_a_kitchen_whose_status_stays_unavailable() {
    let home = tempfile::Builder::new()
        .prefix("no-status-")
        .tempdir_in("/tmp")
        .unwrap();
    let warnings = check_ins(home.path(), "demo", Duration::ZERO);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("demo: its supervisor gave no status, so kitchen couldn't check that its agents can take tickets: "),
        "{warnings:?}"
    );
}

/// The installer finds the latest release and its files the way GitHub serves them.
#[test]
fn the_installer_installs_the_latest_release() {
    let world = World::new();
    let tag = world.releases.release(42, NEW);
    let dest = world.dir.path().join("bin");
    let out = Command::new("sh")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/web/install.sh"))
        .env("KITCHEN_UPDATE_URL", &world.releases.url)
        .env("KITCHEN_INSTALL_DIR", &dest)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!(r#"{{"installed":true,"tag":"{tag}"}}"#)
    );
    assert_eq!(fs::read(dest.join("kitchen")).unwrap(), NEW);
}

/// A kitchens folder, or a kitchen in it, that can't be read is an error, not a root with no
/// kitchens to restart; files beside the kitchens are not kitchens.
#[test]
fn an_unreadable_kitchens_folder_fails_the_restart() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let restart = || {
        restart_supervisors(root.path(), Path::new("/nonexistent"))
            .map(|pass| (pass.restarted, pass.not_restarted, pass.warnings))
    };
    assert_eq!(restart().unwrap(), (vec![], vec![], vec![]));
    let kitchens = root.path().join("kitchens");
    fs::write(&kitchens, "").unwrap();
    let error = format!("{:#}", restart().unwrap_err());
    assert!(
        error.starts_with(&format!("cannot list kitchens in {}: ", kitchens.display())),
        "{error}"
    );
    fs::remove_file(&kitchens).unwrap();
    fs::create_dir_all(kitchens.join("locked")).unwrap();
    fs::write(kitchens.join("notes.txt"), "").unwrap();
    assert_eq!(restart().unwrap(), (vec![], vec![], vec![]));
    fs::set_permissions(kitchens.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    let error = restart().map(|_| ()).map_err(|err| format!("{err:#}"));
    fs::set_permissions(kitchens.join("locked"), fs::Permissions::from_mode(0o700)).unwrap();
    let marker = kitchens.join("locked/project.json");
    assert!(
        error
            .unwrap_err()
            .contains(&format!("cannot read {}: ", marker.display()))
    );
}
