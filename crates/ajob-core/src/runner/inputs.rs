//! A partial walk is never evidence of unchanged inputs. Validation checks
//! containment without requiring inputs to exist before the first run.
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

pub(crate) fn validate(paths: &[String]) -> Result<()> {
    ensure!(!paths.is_empty(), "empty skipUnchanged paths");
    // Every snapshot validates every declaration. Never inspect mutable
    // inputs here, even the links leading to the declared path.
    for name in paths {
        let relative = Path::new(name);
        ensure!(
            !name.is_empty()
                && relative
                    .components()
                    .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
            "skipUnchanged requires workspace-relative paths"
        );
    }
    Ok(())
}

// Only selected installations and the step computing its fingerprint
// depend on the current links. Missing inputs are allowed at install time.
pub(crate) fn check_links(root: &Path, paths: &[String]) -> Result<()> {
    for name in paths {
        let relative = Path::new(name);
        // Check intermediate links too, including a missing leaf below a link.
        let mut current = root.to_owned();
        for part in relative.components() {
            current.push(part);
            check_link(root, &current)?;
        }
    }
    Ok(())
}

pub(super) fn fingerprint(
    root: &Path,
    paths: &[String],
    cancelled: impl Fn() -> bool,
) -> Result<String> {
    let mut files = BTreeMap::new();
    let mut buffer = [0; 32 * 1024];
    let complete = walk(root, paths, &cancelled, |relative, resolved| {
        let mut options = fs::File::options();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let mut file = options.open(resolved)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::other("input changed type"));
        }
        let mut content = Sha256::new();
        let mut size = 0u64;
        loop {
            if cancelled() {
                return Err(io::Error::other("fingerprint interrupted"));
            }
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            content.update(&buffer[..n]);
            size += n as u64;
        }
        if size != meta.len() || file.metadata()?.len() != size {
            return Err(io::Error::other("input changed size"));
        }
        files.insert(relative.to_owned(), (size, content.finalize()));
        Ok(())
    })?;
    ensure!(complete, "incomplete input fingerprint");
    let mut hash = Sha256::new();
    for (name, (size, content)) in files {
        let bytes = name.as_os_str().as_encoded_bytes();
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
        hash.update(size.to_le_bytes());
        hash.update(content);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn walk(
    root: &Path,
    paths: &[String],
    cancelled: &impl Fn() -> bool,
    mut visit: impl FnMut(&Path, &Path) -> io::Result<()>,
) -> Result<bool> {
    let mut complete = true;
    let mut ancestors = BTreeSet::new();
    check_links(root, paths)?;
    for name in paths {
        let relative = Path::new(name);
        complete &= scan(root, relative, &mut ancestors, cancelled, &mut visit)?;
    }
    Ok(complete)
}

fn check_link(root: &Path, path: &Path) -> Result<()> {
    if path.is_symlink() {
        let Ok(target) = fs::read_link(path) else {
            return Ok(());
        };
        let target = path.parent().unwrap().join(target);
        let resolved = target.canonicalize().unwrap_or_else(|_| target.clone());
        // A dangling link is not a fingerprint. Reject a possible escape
        // even when the destination cannot yet be canonicalized.
        ensure!(
            resolved.starts_with(root) && !resolved.components().any(|c| c == Component::ParentDir),
            "skipUnchanged link outside workspace"
        );
    }
    Ok(())
}

fn scan(
    root: &Path,
    relative: &Path,
    ancestors: &mut BTreeSet<PathBuf>,
    cancelled: &impl Fn() -> bool,
    visit: &mut impl FnMut(&Path, &Path) -> io::Result<()>,
) -> Result<bool> {
    ensure!(!cancelled(), "fingerprint interrupted");
    let path = root.join(relative);
    check_link(root, &path)?;
    let Ok(resolved) = path.canonicalize() else {
        return Ok(false);
    };
    ensure!(
        resolved.starts_with(root),
        "skipUnchanged link outside workspace"
    );
    let Ok(meta) = resolved.metadata() else {
        return Ok(false);
    };
    if meta.is_file() {
        return Ok(visit(relative, &resolved).is_ok());
    }
    if !meta.is_dir() || !ancestors.insert(resolved.clone()) {
        return Ok(false);
    }
    let mut complete = true;
    if let Ok(entries) = fs::read_dir(&resolved) {
        for entry in entries {
            match entry {
                Ok(e) => {
                    complete &= scan(
                        root,
                        &relative.join(e.file_name()),
                        ancestors,
                        cancelled,
                        visit,
                    )?
                }
                Err(_) => complete = false,
            }
        }
    } else {
        complete = false;
    }
    ancestors.remove(&resolved);
    Ok(complete)
}
