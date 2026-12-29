use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command};
use std::{io, path::Path};

pub(crate) fn executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    metadata.permissions().mode() & 0o100 != 0
}

pub(crate) fn drive_root(path: &Path) -> io::Result<bool> {
    let Some(parent) = path.parent() else {
        return Ok(true);
    };
    let folder = path.symlink_metadata()?;
    let above = parent.symlink_metadata()?;
    Ok(folder.dev() != above.dev() || folder.ino() == above.ino())
}

pub(crate) fn owns_paths(paths: &[&Path]) -> io::Result<bool> {
    // SAFETY: geteuid has no arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    let sudo_uid = (uid == 0)
        .then(|| std::env::var("SUDO_UID").ok()?.parse::<libc::uid_t>().ok())
        .flatten();
    for path in paths {
        let owner = path.symlink_metadata()?.uid();
        if owner != uid && Some(owner) != sudo_uid {
            return Ok(false);
        }
    }
    Ok(true)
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
