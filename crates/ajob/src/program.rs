//! The program that a registration runs.
//!
//! Agent Suite keeps each version in `<home>/pkgs/ajob/<version>/ajob` and
//! removes old versions. Its launcher, `<home>/bin/ajob`, starts the current one.
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

const PACKAGES: &str = "/pkgs/ajob";

/// The Suite home, if `exe` is laid out as an executable of a Suite package.
fn home(exe: &Path) -> Option<&Path> {
    let package = exe.parent()?;
    let ajob = package.parent()?;
    let pkgs = ajob.parent()?;
    (exe.file_name()? == "ajob" && ajob.file_name()? == "ajob" && pkgs.file_name()? == "pkgs")
        .then(|| pkgs.parent())
        .flatten()
}

/// The running executable and, if the Suite installed it, the Suite home.
fn running() -> Result<(PathBuf, Option<PathBuf>)> {
    let exe = std::env::current_exe()?;
    let real = exe.canonicalize().context("resolve the ajob executable")?;
    let suite = home(&real)
        .filter(|_| real.with_file_name(".suite.json").is_file())
        .map(Path::to_owned);
    Ok((exe, suite))
}

/// The path that new registrations name.
pub fn registered() -> Result<PathBuf> {
    let (exe, suite) = running()?;
    let Some(suite) = suite else {
        return Ok(exe);
    };
    let launcher = suite.join("bin/ajob");
    ensure!(
        launcher.is_file(),
        "the Suite launcher {} is missing. Repair the Suite installation first",
        launcher.display()
    );
    Ok(launcher)
}

/// The versioned executables, with their versions, that the registration text
/// can name. ajob 0.4.0 and 0.5.0 wrote such a path. The caller must compare
/// the whole registration with one that it renders for the path.
pub fn pinned(contents: &str) -> Result<Vec<(PathBuf, String)>> {
    let (exe, Some(suite)) = running()? else {
        return Ok(vec![]);
    };
    // The Suite home and the workspace can hold the same text.
    let versions: BTreeSet<&str> = contents
        .match_indices(PACKAGES)
        .filter_map(|(at, _)| {
            contents[at + PACKAGES.len()..]
                .strip_prefix('/')?
                .split_once('/')
        })
        .map(|(version, _)| version)
        .collect();
    // macOS reports the path that started the process, so those versions may
    // have written a path to the same home through a link.
    let mut homes = vec![suite];
    homes.extend(
        home(&exe)
            .filter(|home| *home != homes[0])
            .map(Path::to_owned),
    );
    Ok(homes
        .iter()
        .flat_map(|home| {
            versions.iter().map(|version| {
                let exe = home.join("pkgs/ajob").join(version).join("ajob");
                (exe, (*version).to_owned())
            })
        })
        .collect())
}
