pub(crate) fn stdout_is_pipe() -> bool {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fstat writes the stat structure on success.
    unsafe {
        libc::fstat(libc::STDOUT_FILENO, stat.as_mut_ptr()) == 0
            && stat.assume_init().st_mode & libc::S_IFMT == libc::S_IFIFO
    }
}

pub(crate) fn try_write_stderr(bytes: &[u8]) {
    let fd = libc::STDERR_FILENO;
    // SAFETY: fcntl and write handle an unavailable descriptor by returning
    // an error. The buffer stays readable for the duration of the write.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return;
        }
        let change = flags & libc::O_NONBLOCK == 0;
        if change && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return;
        }
        libc::write(fd, bytes.as_ptr().cast(), bytes.len());
        if change {
            // Other processes can share the inherited descriptor's flags.
            libc::fcntl(fd, libc::F_SETFL, flags);
        }
    }
}

pub(crate) fn exit_blocked_helper() -> ! {
    // SAFETY: This is the one-shot helper process. It must exit without
    // draining stdio or waiting for the thread that holds its output lock.
    unsafe { libc::_exit(1) }
}

fn parent_pid() -> u32 {
    // SAFETY: getppid takes no arguments and returns this process's parent.
    unsafe { libc::getppid() as u32 }
}

fn is_ssh(pid: u32, kernel_name_is_ssh: impl FnOnce() -> bool) -> bool {
    // The kernel's short name can be the symlink used to start SSH.
    match super::password_request::executable_path(pid)
        .as_deref()
        .and_then(std::path::Path::file_name)
    {
        Some(name) => name == "ssh",
        None => kernel_name_is_ssh(),
    }
}

pub(crate) struct Caller {
    pid: u32,
    name: Option<String>,
    ssh_start: Option<u64>,
}

impl Caller {
    pub(crate) fn capture() -> Self {
        let pid = parent_pid();
        let name = super::process_name_and_parent(pid).map(|(name, _)| name);
        let ssh_start = is_ssh(pid, || name.as_deref() == Some("ssh"))
            .then(|| super::process_start_token(pid))
            .flatten();
        Self {
            pid,
            name,
            ssh_start,
        }
    }

    pub(crate) fn is_git(&self) -> bool {
        self.name
            .as_deref()
            .is_some_and(|name| name == "git" || name.starts_with("git-"))
    }

    pub(crate) fn is_still_parent(&self) -> bool {
        // The kernel reparents us when the caller exits, even before it is
        // reaped. This also works for callers whose process metadata is private.
        self.pid > 1 && parent_pid() == self.pid
    }

    pub(crate) fn terminate_ssh(&self) {
        if let Some(start) = self.ssh_start {
            if self.is_still_parent()
                && super::process_start_token(self.pid) == Some(start)
                && is_ssh(self.pid, || {
                    super::process_name_and_parent(self.pid).is_some_and(|(name, _)| name == "ssh")
                })
                && self.is_still_parent()
            {
                super::signal_processes(&[self.pid], super::Signal::Terminate);
            }
        }
    }
}
