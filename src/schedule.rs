//! Recurring tickets and commands: when a schedule runs, how its next run is found, and a
//! command's run. The supervisor fires them (`Supervisor::fire_schedules`).
use anyhow::{Context, Result, bail};
use chrono::{Datelike, Duration, NaiveTime, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum When {
    /// A fixed interval in seconds.
    Every(u64),
    /// A local wall-clock time on the weekdays in `days`, bit 0 Monday to bit 6 Sunday.
    At { hour: u32, minute: u32, days: u8 },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Skip {
    pub at: u64,
    pub reason: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Schedule {
    pub name: String,
    pub when: When,
    pub to: String,
    pub text: String,
    /// Unix seconds when it is next due.
    pub next_run: u64,
    pub last_ticket: Option<String>,
    pub last_skip: Option<Skip>,
    /// Failed cook runs in a row.
    pub failures: u32,
    /// The last ticket whose result `failures` has taken in, so a restart doesn't count it again.
    pub counted: Option<String>,
    pub paused: Option<String>,
    /// A command run in place of the ticket; only a failed run tickets `to`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Command>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Command {
    pub run: String,
    pub cwd: PathBuf,
    /// Seconds a run may take before its process group is killed.
    pub timeout: u64,
    pub last: Option<Ran>,
}
/// A command's last result.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Ran {
    pub at: u64,
    /// `exit 0` for a run that succeeded.
    pub result: String,
    pub seconds: u64,
    #[serde(skip)]
    pub tail: String,
}
/// After this many failed cook runs in a row a schedule pauses.
pub const FAILURES: u32 = 3;
const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
const ALL: u8 = 0b111_1111;
/// The longest `--every`, which keeps every run time a date `schedule ls` can show.
const MAX_EVERY: u64 = 36500 * 86400;

impl When {
    /// Reads `--every`, or `--at` with `--days`, refusing both or neither.
    pub fn parse(every: Option<&str>, at: Option<&str>, days: Option<&str>) -> Result<Self> {
        match (every, at) {
            (Some(every), None) if days.is_none() => {
                let unit = match every.chars().last() {
                    Some('m') => 60,
                    Some('h') => 3600,
                    Some('d') => 86400,
                    _ => {
                        bail!("--every takes a number and a unit m, h or d, such as 30m, 2h or 1d")
                    }
                };
                // The unit is one ASCII byte, so the number is everything before it.
                let n: u64 = every[..every.len() - 1]
                    .parse()
                    .context("--every takes a whole number, such as 30m")?;
                if n == 0 {
                    bail!("--every must be at least 1m");
                }
                match n.checked_mul(unit) {
                    Some(interval) if interval <= MAX_EVERY => Ok(When::Every(interval)),
                    _ => bail!("--every is at most 36500d, about 100 years"),
                }
            }
            (Some(_), None) => bail!("--days goes with --at, not --every"),
            (None, Some(at)) => {
                let digits = at
                    .bytes()
                    .enumerate()
                    .all(|(i, b)| (i == 2) == (b == b':') && (i == 2 || b.is_ascii_digit()));
                let time = NaiveTime::parse_from_str(at, "%H:%M")
                    .ok()
                    .filter(|_| at.len() == 5 && digits)
                    .context("--at takes a 24-hour local time HH:MM, such as 09:00")?;
                let days = match days.unwrap_or("daily") {
                    "daily" => ALL,
                    list => list
                        .split(',')
                        .try_fold(0, |set, part| anyhow::Ok(set | days_in(part)?))?,
                };
                use chrono::Timelike;
                Ok(When::At {
                    hour: time.hour(),
                    minute: time.minute(),
                    days,
                })
            }
            _ => bail!("give exactly one of --every and --at"),
        }
    }
    /// The form `schedule ls` shows, such as `every 30m` or `mon-fri at 09:00`.
    pub fn human(&self) -> String {
        match self {
            When::Every(s) if s % 86400 == 0 => format!("every {}d", s / 86400),
            When::Every(s) if s % 3600 == 0 => format!("every {}h", s / 3600),
            When::Every(s) => format!("every {}m", s / 60),
            When::At { hour, minute, days } => {
                let days = match *days {
                    ALL => "daily".to_owned(),
                    0b001_1111 => "mon-fri".to_owned(),
                    set => DAYS
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| set & (1 << i) != 0)
                        .map(|(_, d)| *d)
                        .collect::<Vec<_>>()
                        .join(","),
                };
                format!("{days} at {hour:02}:{minute:02}")
            }
        }
    }
}
/// Reads `--timeout`: a whole number of seconds, minutes or hours, such as 90s or 2m.
fn timeout(value: &str) -> Result<u64> {
    let units = [("s", 1), ("m", 60), ("h", 3600)];
    let (n, unit) = units
        .iter()
        .find_map(|(u, f)| Some((value.strip_suffix(u)?.parse::<u32>().ok()?, *f)))
        .filter(|(n, _)| *n > 0)
        .context("--timeout takes a whole number and a unit s, m or h, such as 90s or 2m")?;
    Ok(u64::from(n) * unit)
}
/// One day, or a range such as `mon-fri`, as a set of weekday bits.
fn days_in(part: &str) -> Result<u8> {
    let day = |name: &str| {
        DAYS.iter().position(|d| *d == name).with_context(|| {
            format!("--days takes daily or days such as mon-fri or sat,sun, not {part:?}")
        })
    };
    let (first, last) = match part.split_once('-') {
        Some((a, b)) => (day(a)?, day(b)?),
        None => (day(part)?, day(part)?),
    };
    Ok((0..7)
        .map(|i| (first + i) % 7)
        .take((last + 7 - first) % 7 + 1)
        .fold(0, |set, d| set | 1 << d))
}

/// The run after one due at `due` and fired at `now`; a new or resumed schedule is due now. A
/// late `--every` run counts its interval from now, so a long gap fires once rather than catching up.
pub fn next_run(when: &When, due: u64, now: u64) -> u64 {
    match when {
        When::Every(interval) if due + interval > now => due + interval,
        When::Every(interval) => now + interval,
        When::At { .. } => next_at(&chrono::Local, when, now),
    }
}
/// The first matching local time strictly after `now` in `tz`. A time the clock skips forward
/// over runs at the first instant after the gap; a time the clock repeats runs at its first
/// occurrence only.
pub fn next_at<Tz: TimeZone>(tz: &Tz, when: &When, now: u64) -> u64 {
    let When::At { hour, minute, days } = *when else {
        unreachable!("next_at is for --at schedules")
    };
    let today = tz.timestamp_opt(now as i64, 0).unwrap().date_naive();
    let time = NaiveTime::from_hms_opt(hour, minute, 0).unwrap();
    for day in (0..=8).map(|n| today + Duration::days(n)) {
        if days & (1 << day.weekday().num_days_from_monday()) == 0 {
            continue;
        }
        let wall = day.and_time(time);
        // A gap is at most a few hours, so the first wall-clock minute that exists ends it.
        let first = (0..=24 * 60)
            .find_map(|m| {
                tz.from_local_datetime(&(wall + Duration::minutes(m)))
                    .earliest()
            })
            .expect("a local day has a valid minute");
        let at = first.timestamp() as u64;
        if at > now {
            return at;
        }
    }
    unreachable!("a weekday set that isn't empty matches within eight days")
}

/// How much of a failed run's output its ticket carries.
const TAIL_LINES: usize = 20;
const TAIL_BYTES: u64 = 4096;
/// A command schedule's run in progress, in its own process group. The run owns the group: when
/// it ends, or is dropped unfinished, whatever is left in it is killed and the shell reaped.
pub struct Run {
    child: std::process::Child,
    output: std::fs::File,
    at: u64,
    started: std::time::Instant,
    timeout: u64,
    reaped: bool,
}
impl Run {
    pub fn start(command: &Command, now: u64) -> std::io::Result<Run> {
        use std::os::unix::process::CommandExt;
        let output = tempfile::tempfile()?;
        let sh =
            crate::platform::program("sh").map_err(|e| std::io::Error::other(format!("{e:#}")))?;
        let mut sh = std::process::Command::new(sh);
        sh.args(["-c", &command.run])
            .current_dir(&command.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(output.try_clone()?)
            .stderr(output.try_clone()?)
            .process_group(0);
        // Without the supervisor's KITCHEN_INSTANCE the command is an outside caller, so its
        // `kitchen ticket sous` finds the kitchen from its folder like a shell's would.
        for name in crate::session::inherited_vars() {
            sh.env_remove(name);
        }
        sh.env_remove("KITCHEN_INSTANCE");
        Ok(Run {
            child: sh.spawn()?,
            output,
            at: now,
            started: std::time::Instant::now(),
            timeout: command.timeout,
            reaped: false,
        })
    }
    /// The result once the run has exited, or has overrun its timeout and been killed.
    pub fn finished(&mut self) -> Option<Ran> {
        use std::os::unix::process::ExitStatusExt;
        let seconds = self.started.elapsed().as_secs();
        let exited = self.exited();
        if !exited && seconds < self.timeout {
            return None;
        }
        // Whatever the shell left running in its group goes with it.
        let result = match self.kill() {
            Ok(_) if !exited => "timed out".to_owned(),
            Ok(s) => match (s.code(), s.signal()) {
                (Some(code), _) => format!("exit {code}"),
                (_, signal) => format!("killed by signal {}", signal.unwrap_or_default()),
            },
            Err(e) => format!("could not be waited for: {e}"),
        };
        Some(Ran {
            at: self.at,
            result,
            seconds,
            tail: tail(&mut self.output),
        })
    }
    /// Whether the shell has exited, leaving it unreaped so its group id stays its own.
    fn exited(&self) -> bool {
        // SAFETY: waitid only fills `info`; WNOWAIT leaves the shell to be reaped by `kill`.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
            libc::waitid(libc::P_PID, self.child.id(), &mut info, flags) != 0 || info.si_pid() != 0
        }
    }
    /// Kills the run's whole process group, then reaps the shell.
    fn kill(&mut self) -> std::io::Result<std::process::ExitStatus> {
        // SAFETY: kill only sends a signal. The shell is not reaped yet, so the group id is still
        // the one made at spawn.
        unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
        self.reaped = true;
        self.child.wait()
    }
}
impl Drop for Run {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.kill();
        }
    }
}
/// The end of a run's combined output: its last lines, within a byte limit.
fn tail(output: &mut std::fs::File) -> String {
    let start = output
        .seek(SeekFrom::End(0))
        .unwrap_or(0)
        .saturating_sub(TAIL_BYTES);
    let mut bytes = Vec::new();
    let _ = output
        .seek(SeekFrom::Start(start))
        .and_then(|_| output.read_to_end(&mut bytes));
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<_> = text.trim_end().lines().collect();
    lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n")
}

/// A local time as `schedule ls` shows it, such as `2026-12-03T09:00:00-08:00`.
pub fn local(at: u64) -> String {
    let at = chrono::Local.timestamp_opt(at as i64, 0).unwrap();
    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}
impl Schedule {
    /// A schedule from `kitchen schedule add`, first due one run after `now`.
    pub fn new(add: &crate::protocol::ScheduleAdd, now: u64, folder: PathBuf) -> Result<Self> {
        let when = When::parse(add.every.as_deref(), add.at.as_deref(), add.days.as_deref())?;
        let command = match (&add.text, &add.run) {
            (Some(_), None) => None,
            (None, Some(run)) => Some(Command {
                run: run.clone(),
                cwd: add.cwd.clone().unwrap_or(folder),
                timeout: add.timeout.as_deref().map_or(Ok(600), timeout)?,
                last: None,
            }),
            _ => bail!("give exactly one of a ticket text and --run"),
        };
        let name = &add.name;
        if name.is_empty()
            || name.starts_with('-')
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        {
            bail!("a schedule name takes letters, digits, '.', '_' and '-', not starting with '-'");
        }
        Ok(Schedule {
            name: name.clone(),
            next_run: next_run(&when, now, now),
            when,
            to: add.to.clone(),
            text: add.text.clone().unwrap_or_default(),
            last_ticket: None,
            last_skip: None,
            failures: 0,
            counted: None,
            paused: None,
            command,
        })
    }
    /// The schedule as `schedule ls` shows it; `running` says whether its command is running.
    pub fn public(&self, tickets: &[crate::state::Ticket], running: bool) -> Value {
        let last = self.last_ticket.as_ref().map(|id| {
            let state = tickets
                .iter()
                .find(|t| t.id == *id)
                .map(|t| t.status.as_str());
            json!({"id": crate::state::short(id), "state": state})
        });
        let skip = self
            .last_skip
            .as_ref()
            .map(|s| json!({"at": local(s.at), "reason": s.reason}));
        let mut entry = json!({"name": self.name, "when": self.when.human(), "to": self.to,
            "next_run": self.paused.is_none().then(|| local(self.next_run)),
            "last_ticket": last, "last_skip": skip, "failures": self.failures, "paused": self.paused});
        if let Some(c) = &self.command {
            let last = (c.last.as_ref())
                .map(|r| json!({"at": local(r.at), "result": r.result, "seconds": r.seconds}));
            entry["command"] = json!({"run": c.run, "cwd": c.cwd, "timeout": c.timeout,
                "running": running, "last_run": last});
        }
        entry
    }
}

#[cfg(test)]
mod tests;
