//! Keep the leader waitable until the live processes in its session have exited.

use super::password_request::ProcessIdentity;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex, PoisonError, Weak};

pub(crate) struct Group {
    pub(super) sid: u32,
    owner: Mutex<WaitRight>,
    recorded: std::sync::OnceLock<ProcessIdentity>,
}

enum WaitRight {
    Owned,
    Reaped(ExitStatus),
    Released,
}

impl WaitRight {
    fn has_exited(&self, sid: u32) -> io::Result<bool> {
        match self {
            Self::Owned => exited(sid as libc::pid_t),
            Self::Reaped(_) => Ok(true),
            Self::Released => Err(io::ErrorKind::NotFound.into()),
        }
    }
}

impl Group {
    /// Takes the only wait right for a newly spawned process group leader.
    pub(crate) fn new(pid: u32) -> Self {
        Self {
            sid: pid,
            owner: Mutex::new(WaitRight::Owned),
            recorded: Default::default(),
        }
    }

    pub(crate) fn record_leader(&self, path: &std::path::Path) -> io::Result<()> {
        let identity = super::private_folder::record_leader(path, self.sid)?;
        let _ = self.recorded.set(identity);
        Ok(())
    }

    pub(super) fn identity(&self) -> Option<ProcessIdentity> {
        self.recorded.get().copied()
    }

    pub(crate) fn relinquish(&self) {
        *self.owner.lock().unwrap_or_else(PoisonError::into_inner) = WaitRight::Released;
    }

    pub(super) fn transfer<'a>(
        groups: impl Iterator<Item = &'a Group>,
        commit: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut owners: Vec<_> = groups
            .map(|group| {
                (
                    group.sid,
                    group.owner.lock().unwrap_or_else(PoisonError::into_inner),
                )
            })
            .collect();
        for (sid, owner) in &mut owners {
            if owner.has_exited(*sid)? {
                // Keep the status for the local watcher if commit rolls back.
                end_locked(*sid, owner)?;
            }
        }
        commit()?;
        for (_, mut owner) in owners {
            *owner = WaitRight::Released;
        }
        Ok(())
    }

    pub(crate) fn end(&self) -> io::Result<ExitStatus> {
        let mut owner = self.owner.lock().unwrap_or_else(PoisonError::into_inner);
        end_locked(self.sid, &mut owner)
    }

    pub(crate) fn finish_if_exited(&self) -> io::Result<Option<ExitStatus>> {
        let mut owner = self.owner.lock().unwrap_or_else(PoisonError::into_inner);
        if owner.has_exited(self.sid)? {
            end_locked(self.sid, &mut owner).map(Some)
        } else {
            Ok(None)
        }
    }

    pub(crate) fn has_exited(&self) -> io::Result<bool> {
        let owner = self.owner.lock().unwrap_or_else(PoisonError::into_inner);
        owner.has_exited(self.sid)
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let _ = end_locked(
            self.sid,
            self.owner.get_mut().unwrap_or_else(PoisonError::into_inner),
        );
    }
}

fn end_locked(sid: u32, owner: &mut WaitRight) -> io::Result<ExitStatus> {
    match *owner {
        WaitRight::Reaped(status) => return Ok(status),
        WaitRight::Released => return Err(io::ErrorKind::NotFound.into()),
        WaitRight::Owned => (),
    }
    let pid = libc::pid_t::try_from(sid)
        .ok()
        .filter(|pid| *pid > 1)
        .ok_or(io::ErrorKind::InvalidData)?;
    // Re-enumerate after stopping the leader: a job may have forked since
    // the first snapshot. The unreaped child reserves the session number.
    loop {
        let stopped = exited(pid)?;
        let jobs = super::live_session_members(pid as u32);
        if let Ok(jobs) = &jobs {
            kill_jobs(pid as u32, jobs, || true);
        }
        unsafe { libc::killpg(pid, libc::SIGKILL) };
        if stopped && jobs.is_ok_and(|jobs| jobs.iter().all(|&member| member == pid as u32)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let mut status = 0;
    loop {
        if unsafe { libc::waitpid(pid, &mut status, 0) } == pid {
            let status = ExitStatus::from_raw(status);
            *owner = WaitRight::Reaped(status);
            return Ok(status);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub(super) fn kill_jobs(sid: u32, jobs: &[u32], authorized: impl Fn() -> bool) {
    for &pid in jobs {
        if pid <= 1 || pid == sid {
            continue;
        }
        let Some(member) = ProcessIdentity::read(pid) else {
            continue;
        };
        if unsafe { libc::getsid(pid as _) } == sid as libc::pid_t
            && member.is_live()
            && authorized()
        {
            unsafe {
                libc::kill(pid as _, libc::SIGKILL);
            }
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn exited(pid: libc::pid_t) -> io::Result<bool> {
    // WNOHANG may leave the result untouched when there is no waitable exit.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        if unsafe {
            libc::waitid(
                libc::P_PID,
                pid as _,
                &mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            )
        } == 0
        {
            return Ok(unsafe { info.si_pid() } == pid);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn exited(_: libc::pid_t) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}

static LAUNCHERS: Mutex<Vec<Weak<Group>>> = Mutex::new(Vec::new());

pub(crate) fn track_launcher(group: &Arc<Group>) {
    static REGISTER: std::sync::Once = std::sync::Once::new();
    REGISTER.call_once(|| unsafe {
        libc::atexit(end_launchers);
    });
    let mut launchers = LAUNCHERS.lock().unwrap_or_else(PoisonError::into_inner);
    launchers.retain(|group| group.strong_count() > 0);
    launchers.push(Arc::downgrade(group));
}

extern "C" fn end_launchers() {
    let groups = std::mem::take(&mut *LAUNCHERS.lock().unwrap_or_else(PoisonError::into_inner));
    for group in groups.into_iter().filter_map(|group| group.upgrade()) {
        let _ = group.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    // The group under test reaps the child.
    #[allow(clippy::zombie_processes)]
    #[test]
    fn transfer_finishes_an_exited_session_before_commit_and_preserves_the_status_on_rollback() {
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 7"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let group = Group::new(pid);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !group.has_exited().unwrap() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let mut still_waitable = false;
        Group::transfer(std::iter::once(&group), || {
            still_waitable = exited(pid as libc::pid_t).is_ok();
            Err(io::ErrorKind::BrokenPipe.into())
        })
        .unwrap_err();
        assert_eq!(group.finish_if_exited().unwrap().unwrap().code(), Some(7));
        assert!(!still_waitable);
    }
}
