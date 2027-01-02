//! Shared mechanics for user scheduler commands and private unit files.
use ajob_core::{Outcome, Unit, wait_child};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs,
    io::{ErrorKind, Read, Write},
    os::{
        fd::OwnedFd,
        unix::{fs::PermissionsExt, net::UnixStream, process::CommandExt},
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};

const CALL_LIMIT: Duration = Duration::from_secs(5);

/// When a reader with a limited time ends its queries. The process that stops
/// such a reader does not know the scheduler command that it started.
pub static DEADLINE: OnceLock<Instant> = OnceLock::new();

pub fn home() -> Result<PathBuf> {
    env::home_dir()
        .filter(|p| p.is_absolute())
        .context("missing absolute home directory")
}

/// The absolute entries of `PATH`. A relative one would run a program of the
/// workspace whenever that is the current directory. `None` when nothing is
/// left, because an empty `PATH` also means the current directory.
fn search_path() -> Option<OsString> {
    let path = env::var_os("PATH")?;
    let dirs = env::split_paths(&path).filter(|dir| dir.is_absolute());
    env::join_paths(dirs).ok().filter(|path| !path.is_empty())
}

// Capture diagnostics without a blocking read on an inherited pipe. Host
// command stdout is never parsed to decide whether launchd loaded a unit.
pub fn call(program: &str, args: &[&str], negative: &[i32]) -> Result<bool> {
    run(program, args, negative, Stdio::null())
}

/// The first 8 KiB that a command prints. Enough for one property.
pub fn read(program: &str, args: &[&str]) -> Result<String> {
    let (mut output, writer) = UnixStream::pair()?;
    run(program, args, &[], OwnedFd::from(writer).into())?;
    output.set_nonblocking(true)?;
    let mut bytes = [0; 8192];
    let n = output.read(&mut bytes).unwrap_or(0);
    Ok(String::from_utf8_lossy(&bytes[..n]).into_owned())
}

fn run(program: &str, args: &[&str], negative: &[i32], stdout: Stdio) -> Result<bool> {
    let command = format!("{program} {}", args.join(" "));
    let (mut errors, writer) = UnixStream::pair()?;
    let path = search_path()
        .with_context(|| format!("cannot start {command}: PATH has no absolute directory"))?;
    // The system searches this PATH and passes over files it cannot run.
    let child = Command::new(program)
        .args(args)
        .env("PATH", path)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(OwnedFd::from(writer))
        .spawn()
        .with_context(|| format!("cannot start {command}"))?;
    let limit = DEADLINE.get().map_or(CALL_LIMIT, |at| {
        CALL_LIMIT.min(at.saturating_duration_since(Instant::now()))
    });
    let (outcome, status) =
        wait_child(child, Some(limit)).with_context(|| format!("waiting for {command}"))?;
    if status == Some(0) {
        return Ok(true);
    }
    if status.is_some_and(|code| negative.contains(&code)) {
        return Ok(false);
    }
    errors.set_nonblocking(true)?;
    let mut bytes = [0; 8192];
    let n = errors.read(&mut bytes).unwrap_or(0);
    let reason = match (outcome, status) {
        (Outcome::TimedOut, _) => format!("timed out after {}s", limit.as_secs()),
        (_, Some(code)) => format!("exit status {code}"),
        _ => "killed by signal".into(),
    };
    bail!(
        "{command}: {reason}: {}",
        String::from_utf8_lossy(&bytes[..n]).trim()
    );
}

pub fn files(dir: &Path, unit: &Unit) -> Result<BTreeMap<PathBuf, Option<bool>>> {
    ensure!(
        dir.is_absolute() && !dir.components().any(|c| c == Component::ParentDir),
        "invalid scheduler directory"
    );
    ensure!(
        unit.label.starts_with(|c: char| c.is_ascii_alphanumeric())
            && unit
                .label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')),
        "invalid scheduler label"
    );
    let mut result = BTreeMap::new();
    let suffix = if unit.timer.is_some() {
        "service"
    } else {
        "plist"
    };
    for (suffix, contents) in [
        (suffix, Some(unit.contents.as_str())),
        ("timer", unit.timer.as_deref()),
    ] {
        if let Some(text) = contents {
            let file = dir.join(format!("{}.{suffix}", unit.label));
            result.insert(file.clone(), matches_file(&file, text)?);
        }
    }
    Ok(result)
}

fn matches_file(path: &Path, expected: &str) -> Result<Option<bool>> {
    for parent in path.ancestors().skip(1) {
        ensure!(
            !parent.is_symlink(),
            "refusing symlink {}",
            parent.display()
        );
    }
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
        Ok(m) => {
            ensure!(!m.is_symlink(), "refusing symlink {}", path.display());
            Ok(Some(
                m.is_file()
                    && m.permissions().mode() & 0o022 == 0
                    && m.len() == expected.len() as u64
                    && fs::read(path)? == expected.as_bytes(),
            ))
        }
    }
}

pub fn write(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().context("missing scheduler directory")?;
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .with_context(|| format!("refusing to overwrite {}", path.display()))?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

pub fn delete(path: &Path, text: &str) -> Result<()> {
    match matches_file(path, text)? {
        None => Ok(()),
        Some(false) => bail!("refusing to remove foreign file {}", path.display()),
        Some(true) => {
            fs::remove_file(path)?;
            fs::File::open(path.parent().unwrap())?.sync_all()?;
            Ok(())
        }
    }
}
