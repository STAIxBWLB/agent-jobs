use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub pid: u32,
    pub start: String,
}

impl Identity {
    pub fn read(pid: u32) -> Option<Self> {
        Some(Self {
            pid,
            start: start(pid)?,
        })
    }

    pub fn possibly_live(&self) -> bool {
        if self.pid == 0 || self.pid > i32::MAX as u32 || self.start.trim().is_empty() {
            return true;
        }
        if let Some(current) = start(self.pid) {
            return self.start == current;
        }
        #[cfg(unix)]
        if let Ok(pid) = i32::try_from(self.pid)
            && pid > 0
        {
            // SAFETY: signal zero tests existence and sends no signal.
            let result = unsafe { libc::kill(pid, 0) };
            return result == 0
                || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
        }
        true
    }
}

#[cfg(target_os = "macos")]
fn start(pid: u32) -> Option<String> {
    use std::mem::MaybeUninit;
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: the buffer has the exact size and alignment for PROC_PIDTBSDINFO.
    let n = unsafe {
        libc::proc_pidinfo(
            pid.try_into().ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    // SAFETY: the kernel returned a complete proc_bsdinfo.
    let info = unsafe { info.assume_init() };
    Some(format!(
        "{}:{}",
        info.pbi_start_tvsec, info.pbi_start_tvusec
    ))
}

#[cfg(target_os = "linux")]
fn start(pid: u32) -> Option<String> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let ticks = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?;
    Some(format!("{}:{ticks}", boot.trim()))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn start(_: u32) -> Option<String> {
    None
}
