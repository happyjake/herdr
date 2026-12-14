use std::io::{self, PipeReader};
use std::os::fd::AsRawFd as _;
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command};

pub(crate) fn index_stat(metadata: &std::fs::Metadata) -> [u32; 6] {
    use std::os::unix::fs::MetadataExt as _;
    [
        metadata.ctime() as u32,
        metadata.ctime_nsec() as u32,
        metadata.mtime() as u32,
        metadata.mtime_nsec() as u32,
        metadata.ino() as u32,
        metadata.len() as u32,
    ]
}

pub(crate) fn executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    metadata.permissions().mode() & 0o100 != 0
}

pub(crate) fn configure(command: &mut Command, input: Option<&PipeReader>) {
    let fd = input.map(PipeReader::as_raw_fd);
    command.process_group(0);
    // SAFETY: Only async-signal-safe operations run in the forked child.
    unsafe {
        command.pre_exec(move || {
            libc::nice(10);
            if let Some(fd) = fd {
                let result = if fd == 3 {
                    libc::fcntl(fd, libc::F_SETFD, 0)
                } else {
                    libc::dup2(fd, 3)
                };
                if result == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

pub(crate) fn kill(child: &mut Child) {
    // SAFETY: configure creates a process group with this child as its leader.
    // The leader has not been reaped, so its PID cannot have been reused.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
    let _ = child.kill();
}
