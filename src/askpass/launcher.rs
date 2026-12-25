//! The same binary also provides the Linux ssh and sudo command launchers.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, Metadata, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

pub(super) const DIRECTORY: &str = "askpass-bin";
const PROGRAMS: [&str; 2] = ["ssh", "sudo"];
const HELPER_LINK: &str = "../herdr-askpass";
const DEFAULT_PATH: &str = "/bin:/usr/bin";
static INSTALLED: OnceLock<PathBuf> = OnceLock::new();

pub(super) fn install(dir: &Path) -> io::Result<()> {
    for program in PROGRAMS {
        super::install_link(&dir.join(program), Path::new(HELPER_LINK))?;
    }
    INSTALLED.get_or_init(|| dir.to_owned());
    Ok(())
}

pub(crate) fn apply_pane_path(cmd: &mut portable_pty::CommandBuilder) {
    let Some(dir) = INSTALLED.get() else {
        return;
    };
    let path = cmd.get_env("PATH").unwrap_or(OsStr::new(DEFAULT_PATH));
    if let Ok(path) = env::join_paths(std::iter::once(dir.clone()).chain(env::split_paths(path))) {
        cmd.env("PATH", path);
    }
}

pub(super) fn dispatch(
    invocation: &OsStr,
    name: &OsStr,
    args: impl Iterator<Item = OsString>,
) -> Option<i32> {
    let program = PROGRAMS.into_iter().find(|program| name == *program)?;
    let args: Vec<_> = args.collect();
    let path = env::var_os("PATH");
    let path = path.as_deref().unwrap_or(OsStr::new(DEFAULT_PATH));
    let needs_display = env::var_os("DISPLAY").is_none_or(|value| value.is_empty())
        && OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .is_err();
    let executable = env::current_exe().and_then(fs::metadata).ok();
    let mut denied = None;

    for dir in env::split_paths(path) {
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            &dir
        };
        let path = dir.join(program);
        if is_launcher(&path, executable.as_ref()) {
            continue;
        }
        let mut cmd = Command::new(&path);
        cmd.arg0(invocation).args(&args);
        if needs_display {
            cmd.env("DISPLAY", "herdr");
        }
        let err = cmd.exec();
        match err.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP) => {}
            Some(libc::EACCES) => denied = Some(err),
            _ => {
                super::say(&format!("{program}: {err}"));
                return Some(126);
            }
        }
    }
    if let Some(err) = denied {
        super::say(&format!("{program}: {err}"));
        Some(126)
    } else {
        super::say(&format!("{program}: command not found"));
        Some(127)
    }
}

fn is_launcher(path: &Path, executable: Option<&Metadata>) -> bool {
    let mut path = path.to_owned();
    // Recognize the installed link before following it to the binary. This
    // also skips launchers belonging to sessions running a different build.
    for _ in 0..40 {
        match fs::read_link(&path) {
            Ok(target) if target == Path::new(HELPER_LINK) => return true,
            Ok(target) => path.set_file_name(target),
            Err(_) => {
                return executable
                    .zip(fs::metadata(path).ok())
                    .is_some_and(|(own, found)| {
                        own.dev() == found.dev() && own.ino() == found.ino()
                    });
            }
        }
    }
    // A symlink loop is not a runnable candidate.
    true
}
