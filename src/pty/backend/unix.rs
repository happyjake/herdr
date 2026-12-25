use std::os::fd::{FromRawFd, OwnedFd};

use portable_pty::{native_pty_system, Child, CommandBuilder, PtySize};

use crate::pty::fd;

pub(crate) struct SpawnedPty {
    pub master_fd: OwnedFd,
    pub child: Box<dyn Child + Send + Sync>,
}

fn map_openpty_error<E>(err: &E) -> std::io::Error
where
    E: std::fmt::Display + AsRef<dyn std::error::Error + 'static>,
{
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err.as_ref());
    while let Some(current) = source {
        if let Some(io_err) = current.downcast_ref::<std::io::Error>() {
            return crate::platform::format_openpty_error(io_err);
        }
        source = current.source();
    }
    std::io::Error::other(err.to_string())
}

pub(crate) fn spawn_with_portable_pty(
    size: PtySize,
    cmd: CommandBuilder,
) -> std::io::Result<SpawnedPty> {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(size)
        .map_err(|err| map_openpty_error(&err))?;
    let master_fd = pair
        .master
        .as_raw_fd()
        .ok_or_else(|| std::io::Error::other("pty master fd is unavailable"))?;
    let actor_fd = fd::duplicate_cloexec_fd(master_fd)?;
    let actor_fd = unsafe { OwnedFd::from_raw_fd(actor_fd) };
    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    drop(pair);

    Ok(SpawnedPty {
        master_fd: actor_fd,
        child,
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    fn pty_fd_test_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn parent_pty_fd_targets() -> Vec<String> {
        let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
            return Vec::new();
        };
        let mut targets: Vec<String> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| std::fs::read_link(entry.path()).ok())
            .map(|target| target.to_string_lossy().into_owned())
            .filter(|target| target.starts_with("/dev/pts/") || target == "/dev/ptmx")
            .collect();
        targets.sort();
        targets
    }

    fn parent_pty_fd_count() -> usize {
        parent_pty_fd_targets().len()
    }

    #[test]
    fn portable_pty_setup_leaves_one_parent_pty_fd() {
        let _guard = pty_fd_test_lock().lock().expect("pty fd test lock");
        let before = parent_pty_fd_count();
        let mut cmd = CommandBuilder::new("/bin/cat");
        cmd.env(crate::HERDR_ENV_VAR, crate::HERDR_ENV_VALUE);

        let mut spawned = spawn_with_portable_pty(crate::pty::window_size(24, 80, 8, 16), cmd)
            .expect("portable pty setup succeeds");
        let after_spawn = parent_pty_fd_count();

        assert_eq!(
            after_spawn,
            before + 1,
            "portable-pty setup should leave only the Herdr-owned master fd in the parent: {:?}",
            parent_pty_fd_targets()
        );

        let _ = spawned.child.kill();
        let _ = spawned.child.wait();
        drop(spawned.master_fd);
    }
}

#[cfg(test)]
mod pty_error_tests {
    use super::*;

    #[derive(Debug)]
    struct TestOpenPtyError {
        message: String,
        source: Option<std::io::Error>,
    }

    impl std::fmt::Display for TestOpenPtyError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.message)
        }
    }

    impl std::error::Error for TestOpenPtyError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.source
                .as_ref()
                .map(|err| err as &(dyn std::error::Error + 'static))
        }
    }

    impl AsRef<dyn std::error::Error + 'static> for TestOpenPtyError {
        fn as_ref(&self) -> &(dyn std::error::Error + 'static) {
            self
        }
    }

    #[test]
    fn openpty_error_preserves_os_cause_for_limit_and_non_limit_errors() {
        if let Some(limit_io_err) = crate::platform::pty_limit_sample_error_for_test() {
            let expected_suffix = format!("({limit_io_err})");
            let limit_err = TestOpenPtyError {
                message: "failed to openpty".to_string(),
                source: Some(limit_io_err),
            };
            let mapped_limit = map_openpty_error(&limit_err).to_string();
            assert!(
                mapped_limit.starts_with("no pseudo-terminals left")
                    && mapped_limit.ends_with(&expected_suffix),
                "unexpected limit message: {mapped_limit}"
            );
        }

        let other_io_err = std::io::Error::from_raw_os_error(libc::EACCES);
        let expected_other = format!("failed to openpty: {other_io_err:?}");
        let other_err = TestOpenPtyError {
            message: "failed to openpty".to_string(),
            source: Some(other_io_err),
        };
        assert_eq!(map_openpty_error(&other_err).to_string(), expected_other);

        let non_os_err = TestOpenPtyError {
            message: "fcntl to set CLOEXEC failed: broken".to_string(),
            source: None,
        };
        assert_eq!(
            map_openpty_error(&non_os_err).to_string(),
            "fcntl to set CLOEXEC failed: broken"
        );
    }
}
