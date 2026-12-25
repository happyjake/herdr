//! The parent retains the leader's wait status until its process group is closed.

use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex, PoisonError, Weak};

pub(crate) struct Group(Mutex<Option<libc::pid_t>>);

impl Group {
    /// Takes the only wait right for a newly spawned process group leader.
    pub(crate) fn new(pid: u32) -> Self {
        Self(Mutex::new(Some(pid as libc::pid_t)))
    }

    pub(crate) fn relinquish(&self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    }

    pub(super) fn transfer<'a>(
        groups: impl Iterator<Item = &'a Group>,
        commit: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let owners: Vec<_> = groups
            .map(|group| group.0.lock().unwrap_or_else(PoisonError::into_inner))
            .collect();
        commit()?;
        for mut owner in owners {
            owner.take();
        }
        Ok(())
    }

    pub(crate) fn end(&self) -> io::Result<ExitStatus> {
        let mut owner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        end_locked(&mut owner)
    }

    pub(crate) fn finish_if_exited(&self) -> io::Result<Option<ExitStatus>> {
        let mut owner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let pid = owner.ok_or(io::ErrorKind::NotFound)?;
        if exited(pid)? {
            end_locked(&mut owner).map(Some)
        } else {
            Ok(None)
        }
    }

    pub(crate) fn has_exited(&self) -> io::Result<bool> {
        let owner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        exited(owner.ok_or(io::ErrorKind::NotFound)?)
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let _ = end_locked(self.0.get_mut().unwrap_or_else(PoisonError::into_inner));
    }
}

fn end_locked(owner: &mut Option<libc::pid_t>) -> io::Result<ExitStatus> {
    let pid = owner
        .take()
        .filter(|pid| *pid > 1)
        .ok_or(io::ErrorKind::NotFound)?;
    // No other waiter reaps this child. Even a zombie still reserves its PID.
    unsafe { libc::killpg(pid, libc::SIGKILL) };
    let mut status = 0;
    loop {
        if unsafe { libc::waitpid(pid, &mut status, 0) } == pid {
            return Ok(ExitStatus::from_raw(status));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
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
