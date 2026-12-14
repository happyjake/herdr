use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command};

pub(crate) fn executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    metadata.permissions().mode() & 0o100 != 0
}

pub(crate) fn configure(command: &mut Command) {
    command.process_group(0);
    // SAFETY: The child only changes its own scheduling priority before exec.
    unsafe {
        command.pre_exec(|| {
            libc::nice(10);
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
