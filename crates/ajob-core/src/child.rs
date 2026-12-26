use crate::{Job, Outcome, Program, Receipt};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

fn expand_tilde(home: &Path, value: &str) -> String {
    if value == "~" || value.starts_with("~/") {
        let rest = value[1..].trim_start_matches('/');
        if rest.is_empty() {
            return home.to_string_lossy().into_owned();
        }
        return home.join(rest).to_string_lossy().into_owned();
    }
    value.to_owned()
}

fn job_path(root: &Path, home: &Path, value: &str) -> PathBuf {
    root.join(expand_tilde(home, value))
}

fn job_arg(root: &Path, home: &Path, value: &str) -> String {
    if !value.starts_with('-')
        && !value.contains("://")
        && (value.contains('/') || value.starts_with('.'))
    {
        job_path(root, home, value).to_string_lossy().into_owned()
    } else {
        expand_tilde(home, value)
    }
}

#[cfg(unix)]
fn open_log(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    // Check the opened descriptor. Never follow a substituted leaf or block
    // on a FIFO, and never change permissions through a second hard link.
    let file = File::options()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(io::Error::other("expected a private regular log file"));
    }
    if metadata.mode() & 0o7777 != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_log(_: &Path) -> io::Result<File> {
    Err(io::ErrorKind::Unsupported.into())
}

// Resolve before changing the working directory or applying the payload's PATH.
pub(crate) fn tool_path(name: &str, scheduler: bool) -> io::Result<PathBuf> {
    let path = if scheduler {
        Some("/usr/bin:/bin".into())
    } else {
        std::env::var_os("PATH")
    };
    let home = std::env::home_dir()
        .filter(|p| p.is_absolute())
        .map(|p| p.join(".local/bin"));
    let dirs = path
        .iter()
        .flat_map(std::env::split_paths)
        .chain(home)
        .chain(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    for dir in dirs {
        let candidate = dir.join(name);
        let Ok(metadata) = candidate.metadata() else {
            continue;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o111 == 0 {
                continue;
            }
        }
        if metadata.is_file() {
            return std::path::absolute(candidate);
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

pub(crate) fn spawn(
    root: &Path,
    job: &Job,
    program: &Program,
    step: Option<&str>,
) -> io::Result<Child> {
    let home = std::env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("cannot resolve absolute home directory"))?;
    let logs = job_path(root, &home, &job.logs.dir);
    fs::create_dir_all(&logs)?;
    let (stdout, stderr) = if let Some(id) = step {
        let log = open_log(&logs.join(format!("{id}.log")))?;
        (log.try_clone()?, log)
    } else {
        (
            open_log(&logs.join("stdout.log"))?,
            open_log(&logs.join("stderr.log"))?,
        )
    };

    let payload = job_path(root, &home, &program.command);
    let mut command = if program.secret_env.is_empty() {
        Command::new(payload)
    } else {
        let mut wrapper = Command::new(tool_path("asuite", false)?);
        wrapper.args(["secrets", "exec"]);
        for (key, reference) in &program.secret_env {
            wrapper.arg("--env").arg(format!("{key}={reference}"));
        }
        wrapper.arg("--").arg(payload);
        wrapper
    };
    #[cfg(unix)]
    if job.needs_supervision() {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
        .current_dir(root)
        .args(program.args.iter().map(|arg| job_arg(root, &home, arg)))
        .env("HOME", &home)
        .envs(program.env.iter().map(|(key, value)| {
            let expanded = value
                .split(':')
                .map(|part| expand_tilde(&home, part))
                .collect::<Vec<_>>()
                .join(":");
            (key, expanded)
        }))
        .env("WORKSPACE_CONFIG", root.join("workspace.config.yaml"))
        .env_remove("MARU_SCHEDULED_JOB_ID")
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    if job.agent_id.is_some() || job.legacy_schedule_id.is_some() {
        command.env("MARU_SCHEDULED_JOB_ID", &job.id);
    }
    command.spawn()
}

pub(crate) fn validate_secrets(program: &Program) -> anyhow::Result<()> {
    let key = |s: &str| {
        let mut bytes = s.bytes();
        bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    for (name, reference) in &program.secret_env {
        let (id, valid_key) = reference
            .split_once('#')
            .map_or((reference.as_str(), true), |(id, field)| (id, key(field)));
        let segments = id.split('/');
        let valid_id = segments.clone().count() <= 4
            && segments.into_iter().all(|segment| {
                let mut bytes = segment.bytes();
                let base = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
                bytes.next().is_some_and(base)
                    && bytes.all(|b| base(b) || matches!(b, b'.' | b'_' | b'-'))
            });
        anyhow::ensure!(
            key(name) && !program.env.contains_key(name) && valid_key && valid_id,
            "invalid or conflicting secret binding"
        );
    }
    Ok(())
}

// One CLI invocation owns one timed run at a time, including sequential ticks.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

pub(crate) fn pending_signal() -> i32 {
    SIGNAL.load(Ordering::Relaxed)
}

#[cfg(unix)]
extern "C" fn handle_signal(signal: libc::c_int) {
    // Only save the first signal. The waiter owns the unreaped child.
    let _ = SIGNAL.compare_exchange(0, signal, Ordering::Relaxed, Ordering::Relaxed);
}

/// Report an error of a run that this process cannot return to its caller.
pub(crate) fn note(id: &str, error: &str) {
    use std::io::Write;
    let error = error.replace(char::is_control, " ");
    let _ = writeln!(io::stderr(), "ajob: {id}: {error}");
}

pub(crate) fn with_termination(
    id: &str,
    timed: bool,
    run: impl FnOnce() -> anyhow::Result<Receipt>,
) -> anyhow::Result<Receipt> {
    #[cfg(unix)]
    {
        let mut saved = Vec::new();
        let mut mask = None;
        let result = (|| {
            for sig in [libc::SIGCHLD, libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                // SAFETY: query the current disposition before changing it.
                // exec resets caught signals to default and preserves SIG_IGN.
                unsafe {
                    let mut old = std::mem::zeroed::<libc::sigaction>();
                    if libc::sigaction(sig, std::ptr::null(), &mut old) != 0 {
                        return Err(io::Error::last_os_error().into());
                    }
                    // A parent that ignored SIGCHLD would have the payload
                    // reaped before the waiter can see its exit.
                    let children = sig == libc::SIGCHLD;
                    if children != (old.sa_sigaction == libc::SIG_IGN) || !(children || timed) {
                        continue;
                    }
                    let mut action = std::mem::zeroed::<libc::sigaction>();
                    libc::sigemptyset(&mut action.sa_mask);
                    action.sa_sigaction = if children {
                        libc::SIG_DFL
                    } else {
                        handle_signal as *const () as libc::sighandler_t
                    };
                    action.sa_flags = libc::SA_RESTART;
                    if libc::sigaction(sig, &action, std::ptr::null_mut()) != 0 {
                        return Err(io::Error::last_os_error().into());
                    }
                    saved.push((sig, old));
                }
            }
            // The launcher can pass on a mask that blocks these signals. Then
            // no thread would see the signal that stops the run.
            mask = Some(unblock(saved.iter().map(|(sig, _)| *sig))?);
            run()
        })();
        // SAFETY: all waiters have joined and terminal publication was attempted.
        // Restore dispositions between jobs so an untimed job keeps the
        // default reaction to the signals that stop a run.
        unsafe {
            for (sig, old) in saved {
                libc::sigaction(sig, &old, std::ptr::null_mut());
            }
            let sig = pending_signal();
            if sig != 0 {
                if let Err(error) = &result {
                    // The signal ends this process before the caller can
                    // report the error, for example a result not stored.
                    note(id, &format!("{error:#}"));
                }
                libc::signal(sig, libc::SIG_DFL);
                libc::raise(sig);
            }
            if let Some(mask) = mask {
                libc::pthread_sigmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut());
            }
        }
        result
    }
    #[cfg(not(unix))]
    {
        let _ = (id, timed);
        run()
    }
}

/// Unblock the signals on this thread and return its previous mask. Threads
/// and children that this thread starts later inherit the new mask.
#[cfg(unix)]
fn unblock(signals: impl Iterator<Item = libc::c_int>) -> io::Result<libc::sigset_t> {
    // SAFETY: every call gets valid signal numbers and owned storage.
    unsafe {
        let mut set = std::mem::zeroed();
        let mut old = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in signals {
            libc::sigaddset(&mut set, sig);
        }
        match libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, &mut old) {
            0 => Ok(old),
            code => Err(io::Error::from_raw_os_error(code)),
        }
    }
}

/// Keeps the calling thread from taking the signals that stop a run, until it
/// is dropped. The kernel then runs the handler on the thread that waits for
/// the payload, before the system call that shows the exit returns there. So
/// a signal that the payload sent before its exit is always saved in time.
#[cfg(unix)]
pub(crate) struct SignalsToWaiter(libc::sigset_t);

#[cfg(unix)]
impl SignalsToWaiter {
    /// The waiter must already run, with these signals unblocked.
    pub(crate) fn new() -> Self {
        // SAFETY: every call gets valid signal numbers and owned storage.
        unsafe {
            let mut set = std::mem::zeroed();
            let mut old = std::mem::zeroed();
            let mut pending = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                let mut action = std::mem::zeroed::<libc::sigaction>();
                libc::sigaction(sig, std::ptr::null(), &mut action);
                if action.sa_sigaction == handle_signal as *const () as libc::sighandler_t {
                    libc::sigaddset(&mut set, sig);
                }
            }
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
            // macOS leaves a signal with the thread it was given to, even
            // when that thread blocks it. Save one that came just before.
            libc::sigpending(&mut pending);
            for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                if libc::sigismember(&set, sig) == 1
                    && libc::sigismember(&old, sig) == 0
                    && libc::sigismember(&pending, sig) == 1
                {
                    handle_signal(sig);
                }
            }
            Self(old)
        }
    }
}

#[cfg(unix)]
impl Drop for SignalsToWaiter {
    fn drop(&mut self) {
        // SAFETY: this restores the mask that `new` read on this thread.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, std::ptr::null_mut()) };
    }
}

pub fn wait(mut child: Child, seconds: Option<u64>) -> io::Result<(Outcome, Option<i32>)> {
    let Some(seconds) = seconds else {
        return Ok((Outcome::Exited, child.wait()?.code()));
    };
    wait_group(child, Instant::now(), Duration::from_secs(seconds))
}

// Leaves an exited child unreaped, so its process group can still be killed.
#[cfg(unix)]
fn has_exited(child: &mut Child) -> io::Result<bool> {
    // SAFETY: waitid only writes to the zeroed siginfo. si_signo stays 0
    // while the child runs.
    unsafe {
        let mut info = std::mem::zeroed::<libc::siginfo_t>();
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        if libc::waitid(libc::P_PID, child.id(), &mut info, flags) != 0 {
            let error = io::Error::last_os_error();
            // The caller of `wait_child` may already have collected the
            // status. The handle keeps it, and `wait` returns it again.
            if error.raw_os_error() == Some(libc::ECHILD) && matches!(child.try_wait(), Ok(Some(_)))
            {
                return Ok(true);
            }
            return Err(error);
        }
        Ok(info.si_signo != 0)
    }
}

#[cfg(not(unix))]
fn has_exited(child: &mut Child) -> io::Result<bool> {
    Ok(child.try_wait()?.is_some())
}

// A step shares the run's monotonic budget. Even an unbounded step needs
// the signal-aware group waiter.
pub(crate) fn wait_group(
    child: Child,
    start: Instant,
    limit: Duration,
) -> io::Result<(Outcome, Option<i32>)> {
    let left = || limit.saturating_sub(start.elapsed());
    wait_until(child, has_exited, left)
}

fn wait_until(
    mut child: Child,
    mut exited: impl FnMut(&mut Child) -> io::Result<bool>,
    left: impl Fn() -> Duration,
) -> io::Result<(Outcome, Option<i32>)> {
    let outcome = loop {
        // The one decision point: see the exit, then read the signal once.
        // A signal up to this read wins, a later one does not.
        let exited = exited(&mut child)?;
        if pending_signal() != 0 {
            break Outcome::Interrupted;
        }
        if exited {
            return Ok((Outcome::Exited, child.wait()?.code()));
        }
        let left = left();
        if left.is_zero() {
            break Outcome::TimedOut;
        }
        std::thread::sleep(left.min(Duration::from_millis(10)));
    };
    #[cfg(unix)]
    stop(&mut child, send_kill, KILL_LIMIT)?;
    #[cfg(not(unix))]
    stop(&mut child)?;
    Ok((outcome, None))
}

/// The error of a stop that may have left the payload running.
#[derive(Debug)]
struct Unstopped(io::Error);

impl std::fmt::Display for Unstopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot stop the payload: {}", self.0)
    }
}

impl std::error::Error for Unstopped {}

/// The outcome to record for a spawned child. A payload that could not be
/// stopped counts as interrupted: that holds the scheduled fire, and any other
/// run until the child is gone. The caller has to report the error with it.
pub(crate) fn recorded(
    result: io::Result<(Outcome, Option<i32>)>,
) -> ((Outcome, Option<i32>), anyhow::Result<()>) {
    match result {
        Ok(exit) => (exit, Ok(())),
        Err(error) if error.get_ref().is_some_and(|inner| inner.is::<Unstopped>()) => (
            (Outcome::Interrupted, None),
            Err(anyhow::anyhow!("{error}. The run counts as interrupted")),
        ),
        Err(_) => ((Outcome::Failed, None), Ok(())),
    }
}

/// How long to wait for a state that normally follows at once.
#[cfg(unix)]
const GRACE: Duration = Duration::from_millis(500);

/// How long a stop may take when the processes accepted SIGKILL. Releasing a
/// large memory image takes time, but a process stuck in the kernel never exits.
#[cfg(unix)]
const KILL_LIMIT: Duration = Duration::from_secs(10);

#[cfg(unix)]
fn by(end: Instant, mut done: impl FnMut() -> io::Result<bool>) -> io::Result<bool> {
    loop {
        if done()? {
            return Ok(true);
        }
        if Instant::now() >= end {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Send SIGKILL to a process, or to a group when the number is negative.
#[cfg(unix)]
fn send_kill(target: i32) -> io::Result<()> {
    // SAFETY: the caller names its unreaped child or the group of that child.
    match unsafe { libc::kill(target, libc::SIGKILL) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(unix)]
fn stop(
    child: &mut Child,
    kill: impl Fn(i32) -> io::Result<()>,
    limit: Duration,
) -> io::Result<()> {
    // The group leader is our unreaped child, so its PID cannot be reused.
    // Kill the entire payload group, including descendants ignoring TERM.
    let leader = i32::try_from(child.id()).map_err(io::Error::other)?;
    let group = kill(-leader);
    // The group accepts the signal when any member does, so ask the leader too.
    let direct = kill(leader);
    let unstopped = |answer: io::Result<()>| {
        let error = answer.err();
        io::Error::other(Unstopped(error.unwrap_or_else(|| {
            io::Error::other("a process is still running after SIGKILL")
        })))
    };
    // Both waits share one limit, because both signals are already sent.
    let limit = Instant::now() + limit;
    let end = |answer: &io::Result<()>| match answer {
        Ok(()) => limit,
        Err(_) => limit.min(Instant::now() + GRACE),
    };
    if !by(end(&direct), || Ok(child.try_wait()?.is_some()))? {
        return Err(unstopped(direct));
    }
    // macOS also returns EPERM when only an exiting leader remains, even before
    // it can be reaped. Whether a member is left decides, not the answer.
    if let Err(error) = &group
        && error.raw_os_error() != Some(libc::EPERM)
    {
        return group;
    }
    if !by(end(&group), || Ok(!has_live_member(leader)))? {
        return Err(unstopped(group));
    }
    Ok(())
}

/// Whether a process other than an unreaped one is left in the group. The
/// leader must be reaped. An unclear answer counts as a live member.
#[cfg(target_os = "macos")]
fn has_live_member(group: i32) -> bool {
    let mut pids = [0_i32; 64];
    let size = size_of_val(&pids) as libc::c_int;
    // SAFETY: the buffer is owned and `size` is its length in bytes. The call
    // returns 0 for an empty group and for an error, so errno is reset first.
    let (count, error) = unsafe {
        *libc::__error() = 0;
        let count = libc::proc_listpgrppids(group, pids.as_mut_ptr().cast(), size);
        (count, *libc::__error())
    };
    count > 0 || (error != 0 && error != libc::ESRCH)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn has_live_member(group: i32) -> bool {
    // SAFETY: signal 0 only checks the group.
    if unsafe { libc::kill(-group, 0) } != 0 {
        return io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
    }
    // Members that accepted the signal can stay unreaped for good, for example
    // in a container without an init process.
    lists_live_member(Path::new("/proc"), group)
}

/// Search a procfs for a member that is not a zombie. Only a process that has
/// ended since the listing may be missing.
#[cfg(all(unix, not(target_os = "macos")))]
fn lists_live_member(proc: &Path, group: i32) -> bool {
    // This mount option hides the processes of other users, unless it is off.
    // A procfs mounted elsewhere can have other options. The order of the lines
    // does not tell which mount on /proc is on top, but a covered one is the
    // parent of another. The first two fields are the mount and the parent ID.
    let hidden = |mounts: String| {
        let mounts: Vec<Vec<&str>> = mounts
            .lines()
            .map(|mount| mount.split(' ').collect())
            .filter(|mount: &Vec<_>| mount.get(4) == Some(&"/proc"))
            .collect();
        let mut visible = mounts
            .iter()
            .filter(|mount| !mounts.iter().any(|other| other[1] == mount[0]));
        let (Some(mount), None) = (visible.next(), visible.next()) else {
            return true;
        };
        mount
            .iter()
            .flat_map(|field| field.split(','))
            .filter_map(|option| option.strip_prefix("hidepid="))
            .any(|value| !matches!(value, "0" | "off"))
    };
    if fs::read_to_string(proc.join("self/mountinfo")).map_or(true, hidden) {
        return true;
    }
    let Ok(processes) = fs::read_dir(proc) else {
        return true;
    };
    for process in processes {
        let Ok(process) = process else {
            return true;
        };
        if !process.file_name().as_encoded_bytes()[0].is_ascii_digit() {
            continue;
        }
        let stat = match fs::read_to_string(process.path().join("stat")) {
            Ok(stat) => stat,
            Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => {
                continue;
            }
            Err(_) => return true,
        };
        // The name in parentheses can contain anything. The state, the parent
        // and the group follow it.
        let fields = stat.rsplit(')').next().unwrap_or_default();
        let mut fields = fields.split_whitespace();
        let state = fields.next();
        if fields.nth(1).and_then(|value| value.parse().ok()) == Some(group)
            && !matches!(state, Some("Z" | "X"))
        {
            return true;
        }
    }
    false
}

#[cfg(not(unix))]
fn stop(child: &mut Child) -> io::Result<()> {
    child.kill()?;
    child.wait()?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    fn sh(script: &str) -> Child {
        Command::new("/bin/sh")
            .args(["-c", script])
            .process_group(0)
            .spawn()
            .unwrap()
    }

    fn await_exit(child: &mut Child) {
        while !has_exited(child).unwrap() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn refuse(_: i32) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::EPERM))
    }

    #[test]
    fn payload_exiting_at_the_deadline_never_turns_into_an_error() {
        let mut child = sh("exit 0");
        await_exit(&mut child);
        // The payload exits after the last probe and before the kill.
        let result = wait_until(child, |_| Ok(false), || Duration::ZERO).unwrap();
        assert!(matches!(result, (Outcome::TimedOut, None)));
    }

    #[test]
    fn a_status_the_caller_collected_is_returned_again() {
        let mut child = sh("exit 7");
        while child.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let result = wait(child, Some(5)).unwrap();
        assert!(matches!(result, (Outcome::Exited, Some(7))));
    }

    #[test]
    fn a_payload_that_cannot_be_killed_is_an_error_and_holds_the_job() {
        // The group can accept a signal that its leader refuses, and a process
        // that is stuck in the kernel accepts one without exiting.
        for (group_refuses, leader_refuses) in [(true, true), (false, true), (false, false)] {
            let mut child = sh("exec /bin/sleep 30");
            let start = Instant::now();
            let kill = |target| {
                if (target < 0 && group_refuses) || (target > 0 && leader_refuses) {
                    return refuse(target);
                }
                Ok(())
            };
            let error = stop(&mut child, kill, GRACE).unwrap_err();
            let elapsed = start.elapsed();
            let running = child.try_wait().unwrap().is_none();
            child.kill().unwrap();
            child.wait().unwrap();
            assert!(running && elapsed < Duration::from_secs(5), "{elapsed:?}");
            assert!(error.to_string().starts_with("cannot stop the payload: "));
            let (exit, reason) = recorded(Err(error));
            assert!(matches!(exit, (Outcome::Interrupted, None)));
            let reason = reason.unwrap_err().to_string();
            assert!(reason.starts_with("cannot stop the payload: "), "{reason}");
        }
        let (exit, reason) = recorded(Err(io::Error::from_raw_os_error(libc::ESRCH)));
        assert!(matches!(exit, (Outcome::Failed, None)) && reason.is_ok());
    }

    #[test]
    fn a_member_that_refuses_the_signal_counts_as_interrupted() {
        // An unprivileged test cannot start a helper of another user, so the
        // group does not pass the signal on here while a helper still runs. The
        // system reports success when any other member accepted it.
        for group_refuses in [true, false] {
            let mut child = sh("/bin/sleep 30 & exit 0");
            await_exit(&mut child);
            let group = -i32::try_from(child.id()).unwrap();
            let kill = |target| match (target < 0, group_refuses) {
                (true, true) => refuse(target),
                (true, false) => Ok(()),
                (false, _) => send_kill(target),
            };
            let result = stop(&mut child, kill, GRACE);
            send_kill(group).unwrap();
            let (exit, _) = recorded(result.map(|()| (Outcome::Exited, None)));
            assert!(matches!(exit, (Outcome::Interrupted, None)));
        }
    }

    #[test]
    fn the_payload_and_its_group_share_one_limit() {
        // The leader ends by itself shortly before the limit.
        let mut child = sh("/bin/sleep 30 & exec /bin/sleep 1.5");
        let group = -i32::try_from(child.id()).unwrap();
        let start = Instant::now();
        let result = stop(&mut child, |_| Ok(()), Duration::from_secs(2));
        let elapsed = start.elapsed();
        send_kill(group).unwrap();
        assert!(
            result.is_err() && elapsed < Duration::from_secs(3),
            "{elapsed:?}"
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_procfs_that_hides_a_process_leaves_the_answer_unclear() {
        let zombie = "7 (a) b) Z 1 7 7 0";
        let check = |mounts: Option<&str>, stat: Option<&str>| {
            let temp = tempfile::tempdir().unwrap();
            let proc = temp.path();
            fs::create_dir_all(proc.join("self")).unwrap();
            fs::create_dir_all(proc.join("7")).unwrap();
            fs::create_dir_all(proc.join("8")).unwrap();
            fs::write(proc.join("7/stat"), zombie).unwrap();
            if let Some(mounts) = mounts {
                fs::write(proc.join("self/mountinfo"), mounts).unwrap();
            }
            match stat {
                Some("unreadable") => fs::create_dir(proc.join("8/stat")).unwrap(),
                Some(stat) => fs::write(proc.join("8/stat"), stat).unwrap(),
                None => {}
            }
            lists_live_member(proc, 7)
        };
        let plain = Some("22 28 0:21 / /proc rw - proc proc rw");
        let hidden = Some("22 28 0:21 / /proc rw - proc proc rw,hidepid=invisible");
        assert!(!check(plain, None));
        assert!(!check(plain, Some("8 (c) S 1 8 8 0")));
        assert!(check(plain, Some("8 (c) S 1 7 7 0")));
        assert!(check(plain, Some("unreadable")));
        assert!(check(hidden, None));
        assert!(!check(
            Some("22 28 0:21 / /proc rw - proc proc rw,hidepid=0"),
            None
        ));
        let off = "22 28 0:21 / /proc rw - proc proc rw,hidepid=off,gid=4\n";
        assert!(!check(Some(off), None));
        assert!(check(
            Some("22 28 0:21 / /proc rw - proc proc rw,gid=4,hidepid=2\n"),
            None
        ));
        let other = "40 28 0:40 / /other rw - proc proc rw,hidepid=2\n";
        assert!(!check(Some(&format!("{off}{other}")), None));
        assert!(!check(Some(&format!("{other}{off}")), None));
        // Each mount with parent 22 is on top of the first. A mount below
        // /proc covers nothing, and two mounts on one parent leave it open.
        let below = "50 41 0:50 / /proc/sys/fs/binfmt_misc rw - binfmt_misc none rw\n";
        let above = "41 22 0:41 / /proc rw - proc proc rw";
        let first = "22 28 0:21 / /proc rw - proc proc rw";
        let beside = "41 28 0:41 / /proc rw - proc proc rw";
        for (one, two, unclear) in [
            (format!("{first},hidepid=2\n"), format!("{above}\n"), false),
            (format!("{first}\n"), format!("{above},hidepid=2\n"), true),
            (format!("{first}\n"), format!("{beside}\n"), true),
        ] {
            for mounts in [format!("{one}{two}{below}"), format!("{below}{two}{one}")] {
                assert_eq!(check(Some(&mounts), None), unclear, "{mounts}");
            }
        }
        assert!(check(Some(other), None));
        assert!(check(None, None));
    }

    #[test]
    fn a_stopped_group_leaves_no_error() {
        let mut child = sh("trap '' TERM; /bin/sleep 30 & wait");
        stop(&mut child, send_kill, KILL_LIMIT).unwrap();
        assert!(!has_live_member(i32::try_from(child.id()).unwrap()));
    }

    #[test]
    fn stopping_a_group_whose_leader_exited_is_not_an_error() {
        let mut child = Command::new("/usr/bin/true")
            .process_group(0)
            .spawn()
            .unwrap();
        await_exit(&mut child);
        let group = i32::try_from(child.id()).unwrap();
        // The unreaped leader is what a timeout meets when the payload exits
        // at the deadline. macOS refuses the group, Linux does not.
        // SAFETY: signal 0 only checks the group of our unreaped child.
        let refused = unsafe { libc::kill(-group, 0) } != 0;
        assert_eq!(refused, cfg!(target_os = "macos"));
        stop(&mut child, send_kill, KILL_LIMIT).unwrap();
    }

    #[test]
    fn a_child_without_its_own_group_is_an_error() {
        let child = Command::new("/bin/sleep").arg("5").spawn().unwrap();
        let error = wait_group(child, Instant::now(), Duration::ZERO)
            .err()
            .unwrap();
        assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
    }
}
