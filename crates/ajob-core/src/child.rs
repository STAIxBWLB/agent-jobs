use crate::Job;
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

pub(crate) fn spawn(root: &Path, job: &Job) -> io::Result<Child> {
    let home = std::env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("cannot resolve absolute home directory"))?;
    let logs = job_path(root, &home, &job.logs.dir);
    fs::create_dir_all(&logs)?;
    let stdout = open_log(&logs.join("stdout.log"))?;
    let stderr = open_log(&logs.join("stderr.log"))?;

    let mut command = Command::new(job_path(root, &home, &job.program.command));
    command
        .current_dir(root)
        .args(job.program.args.iter().map(|arg| job_arg(root, &home, arg)))
        .env("HOME", &home)
        .envs(job.program.env.iter().map(|(key, value)| {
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
