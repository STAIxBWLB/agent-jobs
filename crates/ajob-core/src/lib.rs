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
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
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

impl Workspace {
    pub fn lock(root: &Path) -> Result<Self> {
        let root = root
            .canonicalize()
            .context("open the workspace directory")?;
        ensure!(root.is_dir(), "workspace must be a directory");
        let lock = File::open(&root)?;
        lock.lock().context("cannot lock the workspace")?;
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
