use crate::protocol::Request;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::symlink,
        io::AsRawFd,
        net::{UnixListener, UnixStream},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

/// The absolute path of `name` as the first executable in PATH, found once per process. A program
/// spawned by bare name is searched for again on every spawn, and on macOS that search
/// (posix_spawnp) creates and discards a process for each PATH entry tried before the right one.
pub fn program(name: &'static str) -> Result<PathBuf> {
    static FOUND: std::sync::Mutex<std::collections::BTreeMap<&str, PathBuf>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    let mut found = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(path) = found.get(name) {
        return Ok(path.clone());
    }
    let search = std::env::var_os("PATH").unwrap_or_default();
    let path = find_program(name, &search).with_context(|| {
        format!(
            "{name} not found in PATH; install it or add its folder to PATH using an absolute path"
        )
    })?;
    found.insert(name, path.clone());
    Ok(path)
}
/// The first file `name` in the absolute folders of `search` that this user may execute.
fn find_program(name: &str, search: &std::ffi::OsStr) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    std::env::split_paths(search)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|path| {
            let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
                return false;
            };
            // SAFETY: access only reads the NUL-terminated path, which outlives the call.
            fs::metadata(path).is_ok_and(|m| m.is_file())
                && unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } == 0
        })
}

// kill reads 0 as our own process group and negative values as other groups or every process,
// so only a positive pid names a single process.
fn signal_target(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0)
}
pub fn alive(pid: u32) -> bool {
    signal_target(pid).is_some_and(|pid| {
        // SAFETY: kill takes plain integers and touches no memory; signal 0 only checks the pid.
        unsafe { libc::kill(pid, 0) == 0 }
    })
}
pub fn stop(pid: u32) {
    if let Some(pid) = signal_target(pid) {
        // SAFETY: kill takes plain integers and touches no memory; failure is only returned.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
}
pub fn kill(pid: u32) {
    if let Some(pid) = signal_target(pid) {
        // SAFETY: kill takes plain integers and touches no memory; failure is only returned.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}
pub fn exec(mut command: Command) -> Result<()> {
    Err(command.exec().into())
}
/// Tells the terminal, by OSC 7577 Program Resume, that restarting it means running `argv` in
/// `cwd`. The report names this process, so it must stay the parent of the program it starts.
/// Without a controlling terminal there is nothing to tell.
pub fn report_resume(token: &str, argv: &[String], cwd: &Path) -> Result<()> {
    let Ok(mut tty) = OpenOptions::new().write(true).open("/dev/tty") else {
        return Ok(());
    };
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let report = resume_report(token, std::process::id(), time, argv, cwd);
    Ok(tty.write_all(report.as_bytes())?)
}
fn resume_report(token: &str, pid: u32, time: u64, argv: &[String], cwd: &Path) -> String {
    use sha2::{Digest, Sha256};
    let argv: Vec<String> = argv.iter().map(|a| base64(a.as_bytes())).collect();
    let cwd = base64(cwd.as_os_str().as_encoded_bytes());
    let body = format!("pid={pid}:time={time}:argv={}:cwd={cwd}", argv.join(","));
    let mac = Sha256::digest(format!("{body}:{token}"));
    let mac: String = mac.iter().map(|b| format!("{b:02x}")).collect();
    format!("\x1b]7577;{body}:mac={mac}\x1b\\")
}
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = (chunk.iter().enumerate()).fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            out.push(match i <= chunk.len() {
                true => ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char,
                false => '=',
            });
        }
    }
    out
}

static SIGNALS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
extern "C" fn queue_signal(signal: libc::c_int) {
    let byte = signal as u8;
    // SAFETY: write is async-signal-safe and reads one byte of the handler's own stack. A full
    // pipe drops the byte, but then a wakeup is already queued.
    unsafe {
        libc::write(
            SIGNALS.load(std::sync::atomic::Ordering::Relaxed),
            (&raw const byte).cast(),
            1,
        )
    };
}
/// Runs `command` with `input` on its stdin and collects its stdout; its stderr is discarded.
pub fn output_with_input(command: &mut Command, input: &[u8]) -> Result<std::process::Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    child.stdin.take().unwrap().write_all(input)?;
    Ok(child.wait_with_output()?)
}
/// Runs `command` as a child on this terminal and ends this process the way the child ended.
/// The child shares this process group, so the terminal's own signals (Ctrl-C, Ctrl-\, resizes)
/// reach it directly and this process only outlives them; TERM and HUP sent to this process
/// alone, such as the supervisor's stop, are passed on. When the child stops, as on Ctrl-Z, this
/// process stops too, so the shell sees the job stop and fg resumes it.
pub fn run_child(mut command: Command) -> Result<()> {
    const FORWARDED: [libc::c_int; 2] = [libc::SIGTERM, libc::SIGHUP];
    let mut pipe = [0; 2];
    // SAFETY: pipe writes two descriptors into `pipe`; fcntl only changes their flags.
    unsafe {
        if libc::pipe(pipe.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        for fd in pipe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        libc::fcntl(pipe[1], libc::F_SETFL, libc::O_NONBLOCK);
    }
    SIGNALS.store(pipe[1], std::sync::atomic::Ordering::Relaxed);
    // Handlers go in before the child exists, so no signal or exit is missed; exec resets them
    // to the default in the child.
    for signal in FORWARDED
        .into_iter()
        .chain([libc::SIGINT, libc::SIGQUIT, libc::SIGCHLD])
    {
        // SAFETY: the handler only writes to the pipe; sa_mask and sa_flags stay zero.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = queue_signal as *const () as libc::sighandler_t;
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
    }
    let pid = command.spawn()?.id() as libc::pid_t;
    let status = loop {
        let mut status = 0;
        // SAFETY: waitpid writes only to `status`.
        match unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG | libc::WUNTRACED) } {
            0 => {}
            -1 => return Err(std::io::Error::last_os_error().into()),
            _ if libc::WIFSTOPPED(status) => {
                // SAFETY: kill takes plain integers; the child is unreaped, so its pid is ours.
                unsafe {
                    libc::kill(std::process::id() as libc::pid_t, libc::SIGSTOP);
                    libc::kill(pid, libc::SIGCONT);
                }
                continue;
            }
            _ => break status,
        }
        let mut byte = 0u8;
        // SAFETY: read writes at most one byte into `byte`.
        let read = unsafe { libc::read(pipe[0], (&raw mut byte).cast(), 1) };
        if read == 1 && FORWARDED.contains(&(byte as libc::c_int)) {
            // SAFETY: as above.
            unsafe { libc::kill(pid, byte as libc::c_int) };
        } else if read < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
    };
    if libc::WIFSIGNALED(status) {
        // SAFETY: restoring the default action and raising the signal touch no memory of ours.
        unsafe {
            libc::signal(libc::WTERMSIG(status), libc::SIG_DFL);
            libc::raise(libc::WTERMSIG(status));
        }
        std::process::exit(128 + libc::WTERMSIG(status));
    }
    std::process::exit(libc::WEXITSTATUS(status));
}
pub fn detach(command: &mut Command) {
    // The supervisor must outlive the shell that opened the kitchen.
    // SAFETY: the hook runs in the forked child before exec, so it may only make
    // async-signal-safe calls. setsid and reading errno are; nothing allocates or takes a lock.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}
/// The home folder the user database records for this process's user, independent of `$HOME`.
pub fn account_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buffer = vec![0 as libc::c_char; 16 * 1024];
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found = std::ptr::null_mut();
    // SAFETY: every pointer refers to live storage of the size passed alongside it.
    let status = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            &mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    if status != 0 || found.is_null() || entry.pw_dir.is_null() {
        return None;
    }
    // SAFETY: getpwuid_r succeeded, so pw_dir points to a NUL-terminated string inside `buffer`.
    let dir = unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) };
    let dir = PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes()));
    dir.is_absolute().then_some(dir)
}

pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
pub fn link(binary: &Path, path: &Path) -> Result<()> {
    if path.exists() || path.is_symlink() {
        fs::remove_file(path)?;
    }
    symlink(binary, path)?;
    Ok(())
}
pub fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    fs::write(&tmp, bytes)?;
    fs::rename(tmp, path)?;
    Ok(())
}
pub fn request(home: &Path, request: &Request) -> Result<Value> {
    request_timeout(home, request, Duration::from_secs(20))
}
pub fn request_timeout(home: &Path, request: &Request, timeout: Duration) -> Result<Value> {
    crate::protocol::decode_response(&exchange(home, request, timeout)?)
}
/// Whether a supervisor answers on `home`'s socket, whatever its format version. A supervisor
/// newer than this binary answers with a line this binary refuses to read, but it is running.
pub fn answers(home: &Path) -> bool {
    exchange(home, &Request::Wake, Duration::from_secs(5)).is_ok_and(|line| !line.is_empty())
}
fn exchange(home: &Path, request: &Request, timeout: Duration) -> Result<String> {
    let mut stream = match UnixStream::connect(crate::runtime::socket_path(home, "control.sock")?) {
        Ok(stream) => stream,
        // No socket, or one left by a supervisor that died: the kitchen is simply not open.
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            bail!(not_open(home))
        }
        Err(error) => return Err(anyhow::Error::new(error).context(not_open(home))),
    };
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout.min(Duration::from_secs(5))))?;
    serde_json::to_writer(&mut stream, &crate::protocol::stamp(request)?)?;
    stream.write_all(b"\n")?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    Ok(line)
}
/// Why a request found no supervisor; `--kitchen` can target another kitchen, so it names the
/// one that is down.
fn not_open(home: &Path) -> String {
    // A kitchen that stopped without closing still has its agents saved.
    let saved = fs::read(home.join("state.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .and_then(|value| crate::protocol::read_state(value, "state file").ok())
        .is_some_and(|state| !state.agents.is_empty());
    let open = if saved { "open --resume" } else { "open" };
    match &crate::project::read(home) {
        // A removed worktree is reopened by its NAME from the tree it came from.
        Ok(project)
            if !project.cwd.exists()
                && let Some(source) = &project.source
                && let Some(name) = crate::project::worktree_name(source, &project.cwd) =>
        {
            format!(
                "supervisor unavailable: kitchen {} is not open; run kitchen {open} {name} in {}",
                project.name,
                source.display()
            )
        }
        Ok(project) => format!(
            "supervisor unavailable: kitchen {} is not open; run kitchen {open} in {}",
            project.name,
            project.cwd.display()
        ),
        Err(_) => format!(
            "supervisor unavailable: kitchen {} is not open; run kitchen open",
            home.display()
        ),
    }
}

// The lock owns the endpoint's whole lifetime, including stale-file removal.
pub struct Endpoint {
    pub listener: UnixListener,
    path: PathBuf,
    _lock: File,
    _kitchen_lock: KitchenLock,
}
impl Endpoint {
    /// The lock's descriptor, for a test stand-in that hands the lock to another program.
    #[cfg(feature = "test-host")]
    pub fn lock_fd(&self) -> std::os::fd::RawFd {
        self._lock.as_raw_fd()
    }
    /// Binds the control socket for kitchen `home`, whose lifecycle lock the caller holds.
    pub fn bind(home: &Path, kitchen_lock: KitchenLock) -> Result<Self> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(home.join("supervisor.lock"))?;
        if !try_lock(&lock) {
            bail!("supervisor already running");
        }
        let path = crate::runtime::socket_path(home, "control.sock")?;
        if path.exists() {
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            path,
            _lock: lock,
            _kitchen_lock: kitchen_lock,
        })
    }
}
/// A kitchen's lifecycle lock, held while a supervisor runs, while open writes the kitchen's
/// files, and while close deletes them, so none of these overlap. Its file lives outside the
/// kitchen folder to outlast the folder's deletion, and its descriptor closes on exec.
pub struct KitchenLock(File);
impl Drop for KitchenLock {
    fn drop(&mut self) {
        unlock(&self.0);
    }
}
/// Takes kitchen `home`'s lifecycle lock, waiting up to `wait` for its holder to finish.
pub fn lock_kitchen(home: &Path, wait: Duration) -> Result<KitchenLock> {
    let file = kitchen_lock(home)?;
    let deadline = std::time::Instant::now() + wait;
    while !try_lock(&file) {
        if std::time::Instant::now() >= deadline {
            bail!(
                "kitchen {} is busy: its supervisor is running, or another kitchen open or close is using it",
                home.display()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(KitchenLock(file))
}
/// The lock file for kitchen `home`, at `<root>/locks/<id>.lock`. Lock files are left in place:
/// removing one would let two processes lock different files of the same name.
fn kitchen_lock(home: &Path) -> Result<File> {
    let id = home.file_name().context("invalid kitchen home")?;
    let locks = home
        .parent()
        .and_then(Path::parent)
        .context("invalid kitchen home")?
        .join("locks");
    fs::create_dir_all(&locks)?;
    let mut name = id.to_owned();
    name.push(".lock");
    Ok(OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(locks.join(name))?)
}
/// Takes `file`'s exclusive lock without waiting.
fn try_lock(file: &File) -> bool {
    // SAFETY: the descriptor belongs to `file`, which outlives the call.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}
/// Releases `file`'s lock now. Closing alone may not: a child forked meanwhile shares the lock
/// until it execs.
fn unlock(file: &File) {
    // SAFETY: the descriptor belongs to `file`, which outlives the call.
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}
/// Takes `home`'s supervisor lock, the one supervisors of every build hold until they exit, or
/// returns None while one holds it.
pub fn lock_supervisor(home: &Path) -> Result<Option<KitchenLock>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join("supervisor.lock"))?;
    Ok(try_lock(&file).then_some(KitchenLock(file)))
}
/// Whether a supervisor holds `home`'s lock; it holds it until it exits.
pub fn supervisor_running(home: &Path) -> bool {
    let Ok(lock) = File::open(home.join("supervisor.lock")) else {
        return false;
    };
    let free = try_lock(&lock);
    unlock(&lock);
    !free
}
/// The processes that are provably `home`'s supervisor: a `kitchen supervisor` command whose
/// KITCHEN_INSTANCE is `home`, as kitchen starts every supervisor. Nothing in the lock file or the
/// list of processes holding it open is trusted, since either can name an unrelated process.
pub fn supervisor_pids(home: &Path) -> Vec<u32> {
    let Ok(home) = fs::canonicalize(home) else {
        return Vec::new();
    };
    processes()
        .into_iter()
        .filter(|(pid, argv, env)| {
            *pid != std::process::id()
                && is_supervisor_command(argv)
                && instances(env).any(|instance| instance == home)
        })
        .map(|(pid, _, _)| pid)
        .collect()
}
/// The canonical KITCHEN_INSTANCE folders in `env`, whose variables are separated by
/// ENV_SEPARATOR. Where that is a space a value may contain it too, so the value is the longest
/// text up to a separator that names an existing folder.
fn instances(env: &str) -> impl Iterator<Item = PathBuf> + '_ {
    const NAME: &str = "KITCHEN_INSTANCE=";
    env.match_indices(NAME)
        .filter(move |(at, _)| *at == 0 || env[..*at].ends_with(ENV_SEPARATOR))
        .filter_map(move |(at, _)| {
            let rest = &env[at + NAME.len()..];
            let ends = rest.match_indices(ENV_SEPARATOR).map(|(end, _)| end);
            ends.chain(std::iter::once(rest.len()))
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .find_map(|end| fs::canonicalize(&rest[..end]).ok())
        })
}
/// Names a kitchen binary runs under: installed, or as downloaded from a release (release.yml).
const PROGRAM_NAMES: &[&str] = &[
    "kitchen",
    "kitchen-darwin-arm64",
    "kitchen-darwin-x86_64",
    "kitchen-linux-x86_64",
    "kitchen-linux-aarch64",
];
fn is_supervisor_command(argv: &[String]) -> bool {
    matches!(argv, [program, command] if command == "supervisor"
        && Path::new(program).file_name().is_some_and(|name| PROGRAM_NAMES.iter().any(|n| name == *n)))
}
#[cfg(target_os = "linux")]
const ENV_SEPARATOR: char = '\0';
#[cfg(not(target_os = "linux"))]
const ENV_SEPARATOR: char = ' ';
/// Every visible process as its pid, argv and environment text.
#[cfg(target_os = "linux")]
fn processes() -> Vec<(u32, Vec<String>, String)> {
    let split = |bytes: Vec<u8>| -> Vec<String> {
        bytes
            .split(|b| *b == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect()
    };
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse().ok()?;
            let argv = split(fs::read(entry.path().join("cmdline")).ok()?);
            let env = String::from_utf8_lossy(&fs::read(entry.path().join("environ")).ok()?)
                .trim_end_matches('\0')
                .to_owned();
            Some((pid, argv, env))
        })
        .collect()
}
/// Every visible process as its pid, argv and environment text. ps joins argv with spaces, so
/// only a command ending in ` supervisor` is split back out; its program path may hold spaces.
#[cfg(not(target_os = "linux"))]
fn processes() -> Vec<(u32, Vec<String>, String)> {
    let ps = |args: &[&str]| {
        Command::new("ps")
            .args(args)
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
            .unwrap_or_default()
    };
    ps(&["-axww", "-o", "pid=,args="])
        .lines()
        .filter_map(|line| {
            let (pid, args) = line.trim_start().split_once(' ')?;
            let pid: u32 = pid.parse().ok()?;
            let program = args.trim_end().strip_suffix(" supervisor")?;
            // With -E, ps appends the environment to the same args, separated by spaces.
            let full = ps(&["-E", "-ww", "-o", "args=", "-p", &pid.to_string()]);
            let env = full.trim_end().strip_prefix(args.trim_end())?.trim_start();
            Some((
                pid,
                vec![program.to_owned(), "supervisor".to_owned()],
                env.to_owned(),
            ))
        })
        .collect()
}
impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        // A concurrently spawning child can hold an inherited descriptor until exec.
        unlock(&self._lock);
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Process {
    pub pid: u32,
    pub started: u64,
}
impl Process {
    pub fn capture(pid: u32) -> Result<Self> {
        Ok(Self {
            pid,
            started: process_start(pid).context("process start time unavailable")?,
        })
    }
    pub fn alive(&self) -> bool {
        process_start(self.pid) == Some(self.started) && alive(self.pid)
    }
    pub fn stop(&self) {
        if self.alive() {
            stop(self.pid);
        }
    }
}
#[cfg(target_os = "macos")]
fn process_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: `info` provides exactly `size` writable bytes, and the kernel writes at most `size`.
    let read = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return None;
    }
    // SAFETY: the kernel reported writing all `size` bytes, and every bit pattern is valid for
    // proc_bsdinfo's integer and byte-array fields.
    Some(unsafe { info.assume_init() })
}
#[cfg(target_os = "macos")]
fn process_start(pid: u32) -> Option<u64> {
    let info = process_info(pid)?;
    (info.pbi_status != libc::SZOMB)
        .then_some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}
#[cfg(target_os = "linux")]
fn process_start(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    if stat.rsplit_once(')')?.1.split_whitespace().next() == Some("Z") {
        return None;
    }
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

static TERMINATING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn request_termination(_: libc::c_int) {
    TERMINATING.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub fn watch_termination() -> Result<()> {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler is an `extern "C" fn(c_int)` that only stores to an atomic, which
        // is async-signal-safe.
        if unsafe {
            libc::signal(
                signal,
                request_termination as *const () as libc::sighandler_t,
            )
        } == libc::SIG_ERR
        {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}

pub fn termination_requested() -> bool {
    TERMINATING.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn parent_pid() -> u32 {
    // SAFETY: getppid takes no arguments, touches no memory we own, and cannot fail.
    unsafe { libc::getppid() as u32 }
}

/// The process that owns a foreground sous's hooks. kitchen open runs the sous's Claude as its
/// child, so for a terminal process running kitchen, that is its child above `parent`.
pub fn sous_process(parent: u32, terminal: u32) -> Option<u32> {
    let running = |pid| process_path(pid).map(installed_path);
    match running(terminal).is_some_and(|p| Some(p) == running(std::process::id())) {
        true => child_toward(parent, terminal),
        false => Some(terminal),
    }
}
/// Where a running executable was installed. Once kitchen update renames a new build over it,
/// Linux names the old one `PATH (deleted)`; macOS keeps naming it PATH.
fn installed_path(path: PathBuf) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    match bytes.strip_suffix(b" (deleted)") {
        Some(installed) => PathBuf::from(std::ffi::OsStr::from_bytes(installed)),
        None => path,
    }
}
// A nested agent shares the launch environment but is the closest matching executable.
pub fn owned_hook(mut parent: u32, owner: u32) -> bool {
    let Some(executable) = process_path(owner) else {
        return false;
    };
    while parent > 1 {
        if process_path(parent).as_ref() == Some(&executable) {
            return parent == owner;
        }
        let Some(next) = process_parent(parent) else {
            return false;
        };
        if next == parent {
            return false;
        }
        parent = next;
    }
    false
}
/// The ancestor of `pid`, or `pid` itself, whose parent is `ancestor`.
fn child_toward(mut pid: u32, ancestor: u32) -> Option<u32> {
    while pid > 1 {
        let next = process_parent(pid)?;
        if next == ancestor {
            return Some(pid);
        }
        if next == pid {
            return None;
        }
        pid = next;
    }
    None
}
#[cfg(target_os = "macos")]
fn process_path(pid: u32) -> Option<PathBuf> {
    let mut bytes = vec![0u8; 4096];
    // SAFETY: the pointer and length describe `bytes`, which outlives the call; the kernel writes
    // at most that many bytes.
    let n =
        unsafe { libc::proc_pidpath(pid as i32, bytes.as_mut_ptr().cast(), bytes.len() as u32) };
    if n <= 0 {
        return None;
    }
    bytes.truncate(bytes.iter().position(|b| *b == 0).unwrap_or(n as usize));
    use std::os::unix::ffi::OsStringExt;
    Some(std::ffi::OsString::from_vec(bytes).into())
}
#[cfg(target_os = "macos")]
pub fn process_parent(pid: u32) -> Option<u32> {
    Some(process_info(pid)?.pbi_ppid)
}
#[cfg(target_os = "linux")]
fn process_path(pid: u32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/exe")).ok()
}
#[cfg(target_os = "linux")]
pub fn process_parent(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

pub type CodexSocket = tungstenite::WebSocket<UnixStream>;
pub fn codex_socket(path: &Path) -> Result<CodexSocket> {
    crate::runtime::validate(path)?;
    let stream = UnixStream::connect(path)
        .context("Codex control socket unavailable; check codex app-server daemon start")?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let (socket, _) =
        tungstenite::client("ws://localhost/", stream).map_err(|error| match error {
            tungstenite::HandshakeError::Failure(error) => anyhow::Error::new(error),
            error => anyhow::Error::new(error),
        })?;
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_program_is_the_first_executable_in_an_absolute_path_folder() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let folder = |name: &str, mode: Option<u32>| {
            let dir = root.path().join(name);
            fs::create_dir(&dir).unwrap();
            if let Some(mode) = mode {
                fs::write(dir.join("tool"), "").unwrap();
                fs::set_permissions(dir.join("tool"), fs::Permissions::from_mode(mode)).unwrap();
            }
            dir
        };
        // 0o611 lets others execute the file but not its owner, this user.
        let (empty, plain, others, first, second) = (
            folder("empty", None),
            folder("plain", Some(0o644)),
            folder("others", Some(0o611)),
            folder("first", Some(0o755)),
            folder("second", Some(0o755)),
        );
        fs::create_dir(first.join("dir-not-file")).unwrap();
        let search =
            std::env::join_paths([Path::new("first"), &empty, &plain, &others, &first, &second])
                .unwrap();
        let found = find_program("tool", &search).unwrap();
        assert!(found.is_absolute());
        assert_eq!(found, first.join("tool"));
        assert_eq!(find_program("dir-not-file", &search), None);
        assert_eq!(find_program("absent", &search), None);
    }
    #[test]
    fn a_missing_program_names_itself_but_not_the_path_searched() {
        let error = program("kitchen-no-such-program").unwrap_err().to_string();
        assert_eq!(
            error,
            "kitchen-no-such-program not found in PATH; install it or add its folder to PATH using an absolute path"
        );
        assert!(program("sh").unwrap().is_absolute());
        assert_eq!(program("sh").unwrap(), program("sh").unwrap());
    }
    #[test]
    fn a_kitchen_replaced_by_an_update_still_names_its_install_path() {
        let path = |p: &str| PathBuf::from(p);
        let replaced = installed_path(path("/home/u/.local/bin/kitchen (deleted)"));
        assert_eq!(replaced, path("/home/u/.local/bin/kitchen"));
        assert_eq!(
            installed_path(path("/usr/bin/kitchen")),
            path("/usr/bin/kitchen")
        );
    }
    #[test]
    fn the_resume_report_is_signed_as_osc_7577_specifies() {
        let argv = ["/bin/kitchen", "open", "--resume"].map(String::from);
        let report = resume_report("tok", 42, 1700000000, &argv, Path::new("/w/proj"));
        let body =
            "pid=42:time=1700000000:argv=L2Jpbi9raXRjaGVu,b3Blbg==,LS1yZXN1bWU=:cwd=L3cvcHJvag==";
        let mac = "91070c3c0915109a55bb150353fa6e886c07490f2825ed1c7834c61a2be7a1c6";
        assert_eq!(report, format!("\x1b]7577;{body}:mac={mac}\x1b\\"));
        assert_eq!(base64(b"f"), "Zg==");
    }
    #[test]
    fn instance_values_are_whole_canonical_folders() {
        let root = tempfile::tempdir().unwrap();
        let short = root.path().join("foo");
        let spaced = root.path().join("foo bar");
        fs::create_dir(&short).unwrap();
        fs::create_dir(&spaced).unwrap();
        let canonical = |p: &Path| fs::canonicalize(p).unwrap();
        let sep = ENV_SEPARATOR;
        let env = format!("A=1{sep}KITCHEN_INSTANCE={}{sep}B=2", spaced.display());
        assert_eq!(instances(&env).collect::<Vec<_>>(), [canonical(&spaced)]);
        let env = format!("KITCHEN_INSTANCE={}", short.display());
        assert_eq!(instances(&env).collect::<Vec<_>>(), [canonical(&short)]);
        assert_eq!(instances("XKITCHEN_INSTANCE=/").count(), 0);
    }
    #[test]
    fn only_a_kitchen_supervisor_command_counts() {
        let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert!(is_supervisor_command(&argv(&[
            "/opt/my tools/kitchen",
            "supervisor"
        ])));
        assert!(is_supervisor_command(&argv(&["kitchen", "supervisor"])));
        for asset in [
            "kitchen-darwin-arm64",
            "kitchen-darwin-x86_64",
            "kitchen-linux-x86_64",
            "kitchen-linux-aarch64",
        ] {
            let program = format!("/Users/me/Downloads/{asset}");
            assert!(
                is_supervisor_command(&argv(&[&program, "supervisor"])),
                "{asset}"
            );
        }
        for other in [
            &["python3", "decoy.py", "supervisor"][..],
            &["/usr/bin/python3", "supervisor"],
            &["kitchen", "hook"],
            &["kitchen-old", "supervisor"],
            &["kitchen-linux-arm64", "supervisor"],
            &["kitchen-darwin-arm64", "hook"],
        ] {
            assert!(!is_supervisor_command(&argv(other)), "{other:?}");
        }
    }
    #[test]
    fn the_kitchen_lock_outlasts_the_kitchen_folder_and_excludes_a_second_holder() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("kitchens/k1");
        fs::create_dir_all(&home).unwrap();
        let held = lock_kitchen(&home, Duration::ZERO).unwrap();
        let error = lock_kitchen(&home, Duration::from_millis(100))
            .err()
            .unwrap();
        assert!(error.to_string().contains("is busy"), "{error}");
        fs::remove_dir_all(&home).unwrap();
        assert!(root.path().join("locks/k1.lock").exists());
        assert!(lock_kitchen(&home, Duration::ZERO).is_err());
        drop(held);
        let again = lock_kitchen(&home, Duration::ZERO).unwrap();
        drop(again);
    }
    #[test]
    fn endpoint_lock_and_stale_cleanup() {
        let root = tempfile::tempdir().unwrap();
        // The lifecycle lock lives in <root>/locks, so the kitchen sits at <root>/kitchens/<id>.
        let home = tempfile::TempDir::new_in({
            let kitchens = root.path().join("kitchens");
            fs::create_dir_all(&kitchens).unwrap();
            kitchens
        })
        .unwrap();
        let lock = || lock_kitchen(home.path(), Duration::ZERO).unwrap();
        let first = Endpoint::bind(home.path(), lock()).unwrap();
        // A second supervisor is refused at the lifecycle lock, before it touches the folder.
        assert!(lock_kitchen(home.path(), Duration::ZERO).is_err());
        assert!(
            UnixStream::connect(crate::runtime::socket_path(home.path(), "control.sock").unwrap())
                .is_ok()
        );
        let inherited = first._lock.try_clone().unwrap();
        drop(first);
        assert!(
            !crate::runtime::socket_path(home.path(), "control.sock")
                .unwrap()
                .exists()
        );
        let stale =
            UnixListener::bind(crate::runtime::socket_path(home.path(), "control.sock").unwrap())
                .unwrap();
        drop(stale);
        let restarted = Endpoint::bind(home.path(), lock()).unwrap();
        drop(inherited);
        drop(restarted);
        assert!(
            !crate::runtime::socket_path(home.path(), "control.sock")
                .unwrap()
                .exists()
        );
    }
    #[test]
    fn owning_process_rejects_nested_clone() {
        if let Ok(owner) = std::env::var("KITCHEN_TEST_OWNER") {
            assert!(!owned_hook(std::process::id(), owner.parse().unwrap()));
            return;
        }
        assert!(owned_hook(std::process::id(), std::process::id()));
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "platform::tests::owning_process_rejects_nested_clone",
            ])
            .env("KITCHEN_TEST_OWNER", std::process::id().to_string())
            .status()
            .unwrap();
        assert!(status.success());
    }
    #[test]
    fn pids_that_name_a_group_or_every_process_are_never_signalled() {
        // kill(0, _) targets our own group and kill(-1, _) every process we may signal, so both
        // would report alive here if they reached kill.
        for pid in [0, 1 << 31, u32::MAX] {
            assert!(!alive(pid), "{pid}");
            assert_eq!(signal_target(pid), None, "{pid}");
        }
        assert_eq!(signal_target(1), Some(1));
        assert_eq!(signal_target(i32::MAX as u32), Some(i32::MAX));
    }
    #[test]
    fn mismatched_process_start_cannot_signal_live_pid() {
        let current = Process::capture(std::process::id()).unwrap();
        assert!(current.alive());
        let wrong = Process {
            pid: current.pid,
            started: current.started + 1,
        };
        assert!(!wrong.alive());
        wrong.stop();
        assert!(current.alive());
    }
}
