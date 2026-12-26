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
        }
        result
    }
    #[cfg(not(unix))]
    {
        let _ = (id, timed);
        run()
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
            return Err(io::Error::last_os_error());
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
    mut child: Child,
    start: Instant,
    limit: Duration,
) -> io::Result<(Outcome, Option<i32>)> {
    let outcome = loop {
        // The one decision point: see the exit, then read the signal once.
        // A signal up to this read wins, a later one does not.
        let exited = has_exited(&mut child)?;
        if pending_signal() != 0 {
            break Outcome::Interrupted;
        }
        if exited {
            return Ok((Outcome::Exited, child.wait()?.code()));
        }
        let left = limit.saturating_sub(start.elapsed());
        if left.is_zero() {
            break Outcome::TimedOut;
        }
        std::thread::sleep(left.min(Duration::from_millis(10)));
    };
    stop(&mut child)?;
    Ok((outcome, None))
}

#[cfg(unix)]
fn stop(child: &mut Child) -> io::Result<()> {
    // The group leader is our unreaped child, so its PID cannot be reused.
    // Kill the entire payload group, including descendants ignoring TERM.
    let group = i32::try_from(child.id()).map_err(io::Error::other)?;
    // SAFETY: process_group(0) made this child leader of a distinct group.
    let killed = match unsafe { libc::kill(-group, libc::SIGKILL) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    };
    if let Err(error) = killed {
        // macOS also returns EPERM when only an exiting leader remains, even
        // before it can be reaped. A signal to that leader succeeds. Any
        // other error is a group we did not stop, and so is EPERM elsewhere.
        let leader = child.kill();
        child.wait()?;
        if cfg!(target_os = "macos") && error.raw_os_error() == Some(libc::EPERM) && leader.is_ok()
        {
            return Ok(());
        }
        return Err(error);
    }
    child.wait()?;
    Ok(())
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

    #[test]
    fn payload_exiting_at_the_deadline_never_turns_into_an_error() {
        let mut timed_out = 0;
        for _ in 0..50 {
            let mut child = Command::new("/usr/bin/true")
                .process_group(0)
                .spawn()
                .unwrap();
            // On macOS the group refuses signals as soon as its leader starts
            // to exit, which is before the leader can be reaped.
            let group = i32::try_from(child.id()).unwrap();
            // SAFETY: signal 0 only checks the group of our unreaped child.
            while unsafe { libc::kill(-group, 0) } == 0 && !has_exited(&mut child).unwrap() {
                std::hint::spin_loop();
            }
            let result = wait_group(child, Instant::now(), Duration::ZERO).unwrap();
            match result {
                (Outcome::TimedOut, None) => timed_out += 1,
                (Outcome::Exited, Some(0)) => {}
                _ => panic!("neither a timeout nor a clean exit"),
            }
        }
        // Only macOS shows a leader that exits but cannot be reaped yet, and
        // that window is what this test is about.
        assert_eq!(timed_out > 0, cfg!(target_os = "macos"));
    }

    #[test]
    fn stopping_a_group_whose_leader_exited_is_not_an_error() {
        let mut child = Command::new("/usr/bin/true")
            .process_group(0)
            .spawn()
            .unwrap();
        while !has_exited(&mut child).unwrap() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let group = i32::try_from(child.id()).unwrap();
        // The unreaped leader is what a timeout meets when the payload exits
        // at the deadline. macOS refuses the group, Linux does not.
        // SAFETY: signal 0 only checks the group of our unreaped child.
        let refused = unsafe { libc::kill(-group, 0) } != 0;
        assert_eq!(refused, cfg!(target_os = "macos"));
        stop(&mut child).unwrap();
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
