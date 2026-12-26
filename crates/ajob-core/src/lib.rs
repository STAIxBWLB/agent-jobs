//! Workspace admission and reversible job migration. No platform or UI dependencies.
mod child;
mod health;
mod identity;
mod legacy;
mod model;
mod plan;
mod runner;
mod schedule;

pub use child::wait as wait_child;
pub use health::*;
pub use model::*;
pub use plan::*;
pub use runner::*;

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, TryLockError},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;

pub fn digest(value: &impl Serialize) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}

// Lock the existing directory itself. Even the first rejected confirmation must
// leave no lock file or state directory behind. Never rename this lock target.
pub struct Workspace {
    root: PathBuf,
    _lock: File,
    #[cfg(test)]
    interrupt_after: std::cell::Cell<usize>,
}

/// `Workspace::lock_within` ran out of time.
#[derive(Debug)]
pub struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("workspace busy")
    }
}

impl std::error::Error for Busy {}

impl Workspace {
    pub fn lock(root: &Path) -> Result<Self> {
        Self::open(root, |lock| {
            lock.lock().context("cannot lock the workspace")
        })
    }

    /// Like `lock`, but fails with `Busy` when another process keeps the lock
    /// for longer than `wait`.
    pub fn lock_within(root: &Path, wait: Duration) -> Result<Self> {
        let start = Instant::now();
        Self::open(root, |lock| {
            let mut left = wait;
            loop {
                match lock.try_lock() {
                    Ok(()) => return Ok(()),
                    Err(TryLockError::WouldBlock) => {}
                    Err(TryLockError::Error(error)) => {
                        return Err(error).context("cannot lock the workspace");
                    }
                }
                std::thread::sleep(left.min(Duration::from_millis(50)));
                left = wait.saturating_sub(start.elapsed());
                if left.is_zero() {
                    return Err(Busy.into());
                }
            }
        })
    }

    fn open(root: &Path, acquire: impl FnOnce(&File) -> Result<()>) -> Result<Self> {
        // The directory lock guarantees one runner per job. A plain `File::open`
        // cannot open a directory on Windows, so refuse there instead of
        // running unlocked.
        ensure!(!cfg!(windows), "workspaces are not supported on Windows");
        let root = root
            .canonicalize()
            .context("open the workspace directory")?;
        ensure!(root.is_dir(), "workspace must be a directory");
        let lock = File::open(&root)?;
        acquire(&lock)?;
        for name in [".ajob", ".maru", ".maru/jobs-state"] {
            ensure!(
                !root.join(name).is_symlink(),
                "refusing linked state directory {name}"
            );
        }
        Ok(Self {
            root,
            _lock: lock,
            #[cfg(test)]
            interrupt_after: std::cell::Cell::new(0),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn read(&self, name: &str) -> Result<Option<String>> {
        let path = self.root.join(name);
        ensure!(!path.is_symlink(), "refusing linked state file {name}");
        match fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).context(format!("cannot read {name}")),
        }
    }

    fn write(&self, name: &str, bytes: &[u8]) -> Result<()> {
        let path = self.root.join(name);
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut temp = NamedTempFile::new_in(dir)?;
        temp.write_all(bytes)?;
        temp.as_file().sync_all()?;
        temp.persist(&path)?;
        File::open(dir)?.sync_all()?;
        #[cfg(test)]
        if let Some(left) = self.interrupt_after.get().checked_sub(1) {
            self.interrupt_after.set(left);
            if left == 0 {
                std::panic::panic_any(name.to_owned());
            }
        }
        Ok(())
    }

    fn save(&self, name: &str, value: &impl Serialize) -> Result<()> {
        self.write(name, &serde_json::to_vec_pretty(value)?)
    }

    fn restore(&self, name: &str, original: Option<&str>) -> Result<()> {
        if let Some(text) = original {
            self.write(name, text.as_bytes())
        } else {
            match fs::remove_file(self.root.join(name)) {
                Ok(()) => Ok(File::open(self.root.join(name).parent().unwrap())?.sync_all()?),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_bounded_lock_tries_once_and_gives_up_in_time() {
        let temp = tempfile::tempdir().unwrap();
        let held = Workspace::lock(temp.path()).unwrap();
        for wait in [0, 10, 120].map(Duration::from_millis) {
            let start = Instant::now();
            let error = Workspace::lock_within(temp.path(), wait).err().unwrap();
            assert!(error.is::<Busy>() && start.elapsed() >= wait);
        }
        drop(held);
        Workspace::lock_within(temp.path(), Duration::ZERO).unwrap();
    }

    #[test]
    fn declarations_parse_without_a_workspace() {
        let jobs: Jobs =
            serde_json::from_str(include_str!("../../../tests/fixtures/jobs.json")).unwrap();
        let text = toml::to_string(&jobs).unwrap();
        let again: Jobs = toml::from_str(&text).unwrap();
        assert_eq!(digest(&again).unwrap(), digest(&jobs).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn a_workspace_is_refused_and_left_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("jobs.toml");
        fs::write(&file, "schema = 2").unwrap();
        for root in [temp.path().to_path_buf(), temp.path().join("missing")] {
            let error = Workspace::lock(&root).err().unwrap();
            assert_eq!(error.to_string(), "workspaces are not supported on Windows");
        }
        let names: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(names, [file.clone()]);
        assert_eq!(fs::read_to_string(file).unwrap(), "schema = 2");
    }
}
