//! A shared directory lock keeps a live pane's scratch space through handoff.

use crate::platform::password_request::ProcessIdentity;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

fn root() -> PathBuf {
    std::env::temp_dir().join(format!("herdr-private-{}", unsafe { libc::geteuid() }))
}

fn directory(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o777 != 0o700 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

fn valid_instance(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) struct Folder {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    lock: File,
    leader: Option<ProcessIdentity>,
}

impl Folder {
    pub(crate) fn create() -> io::Result<Self> {
        let root = root();
        match fs::DirBuilder::new().mode(0o700).create(&root) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
        let gate = directory(&root)?;
        gate.lock()?;
        let mut token = [0u8; 16];
        getrandom::fill(&mut token).map_err(io::Error::other)?;
        let name = format!("{:032x}", u128::from_be_bytes(token));
        let path = root.canonicalize()?.join(&name);
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Self::open(&name).inspect_err(|_| {
            let _ = fs::remove_dir(&path);
        })
    }

    pub(crate) fn adopt(name: &str, pid: u32) -> io::Result<Self> {
        let mut folder = Self::open(name)?;
        let identity = read_identity(&folder.path)
            .filter(|id| id.pid == pid && id.is_live())
            .ok_or(io::ErrorKind::InvalidData)?;
        folder.leader = Some(identity);
        Ok(folder)
    }

    fn open(name: &str) -> io::Result<Self> {
        if !valid_instance(name) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let path = root().canonicalize()?.join(name);
        if path.to_str().is_none() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let lock = directory(&path)?;
        lock.try_lock_shared().map_err(io::Error::from)?;
        Ok(Self {
            name: name.into(),
            path,
            lock,
            leader: None,
        })
    }

    pub(crate) fn record(&mut self, pid: u32) -> io::Result<()> {
        let identity = ProcessIdentity::read(pid).ok_or(io::ErrorKind::NotFound)?;
        self.leader = Some(identity);
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(self.path.join("leader"))?;
        writeln!(file, "{} {}", identity.pid, identity.start_time)
    }
}

fn read_identity(path: &Path) -> Option<ProcessIdentity> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path.join("leader"))
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(64).read_to_string(&mut text).ok()?;
    let (pid, start) = text.trim().split_once(' ')?;
    Some(ProcessIdentity {
        pid: pid.parse().ok()?,
        start_time: start.parse().ok()?,
    })
}

fn end_leader(identity: ProcessIdentity) {
    let pid = identity.pid;
    if pid > 1 && pid <= i32::MAX as u32 && identity.is_live() {
        // The PTY leader starts a new session and is its process group leader.
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let Ok(gate) = directory(&root()) else { return };
        if gate.lock().is_err() || self.lock.unlock().is_err() || self.lock.try_lock().is_err() {
            return;
        }
        if let Some(identity) = self.leader {
            end_leader(identity)
        }
        if !self.lock.metadata().is_ok_and(|held| {
            fs::symlink_metadata(&self.path)
                .is_ok_and(|now| now.ino() == held.ino() && now.dev() == held.dev())
        }) {
            return;
        }
        crate::api::attachment::scoped::remove(&self.name);
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn sweep() {
    let root = root();
    sweep_root(&root);
}

fn sweep_root(root: &Path) {
    let Ok(gate) = directory(&root) else { return };
    if gate.lock().is_err() {
        return;
    }
    let Ok(entries) = root.read_dir() else { return };
    for entry in entries.flatten() {
        if !entry.file_name().to_str().is_some_and(valid_instance) {
            continue;
        }
        let path = entry.path();
        let Ok(lock) = directory(&path) else { continue };
        if lock.try_lock().is_ok() {
            if let Some(identity) = read_identity(&path) {
                end_leader(identity)
            }
            let _ = fs::remove_dir_all(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    struct Group(Child);
    impl Drop for Group {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn startup_requires_a_matching_process_identity_and_an_unowned_folder() {
        let root = std::env::temp_dir().join(format!("sweep-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let cases = [(true, false), (false, false), (true, true)];
        for (i, (matches, owned)) in cases.into_iter().enumerate() {
            let dir = root.join(format!("{i:032x}"));
            fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            let mut child = Group(
                Command::new("/bin/sleep")
                    .arg("45")
                    .process_group(0)
                    .spawn()
                    .unwrap(),
            );
            let identity = ProcessIdentity::read(child.0.id()).unwrap();
            let start = if matches {
                identity.start_time
            } else {
                identity.start_time.wrapping_add(1)
            };
            fs::write(dir.join("leader"), format!("{} {start}", identity.pid)).unwrap();
            let lock = directory(&dir).unwrap();
            if owned {
                lock.lock_shared().unwrap()
            }
            sweep_root(&root);
            assert_eq!(dir.exists(), owned);
            if matches && !owned {
                let until = Instant::now() + Duration::from_secs(3);
                while child.0.try_wait().unwrap().is_none() {
                    assert!(Instant::now() < until, "orphan group survived startup");
                    std::thread::sleep(Duration::from_millis(10));
                }
            } else {
                assert!(child.0.try_wait().unwrap().is_none());
            }
        }
        fs::remove_dir_all(root).unwrap();
    }
}
