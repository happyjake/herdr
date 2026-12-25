//! A shared directory lock keeps a live pane's scratch space through handoff.

use crate::platform::password_request::ProcessIdentity;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::fd::{AsRawFd, FromRawFd},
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
    pub(crate) uploads: crate::api::attachment::scoped::Scope,
    pub(crate) path: PathBuf,
    lock: File,
    gate: File,
    leader: Option<ProcessIdentity>,
    pub(crate) child: Option<std::sync::Arc<super::private_process::Group>>,
    armed: bool,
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
        Self::open(&name, true).inspect_err(|_| {
            let _ = fs::remove_dir(&path);
        })
    }

    pub(crate) fn directory_id(&self) -> io::Result<(u64, u64)> {
        let held = self.lock.metadata()?;
        Ok((held.dev() as u64, held.ino()))
    }

    pub(crate) fn adopt(name: &str, pid: u32, directory_id: (u64, u64)) -> io::Result<Self> {
        let mut folder = Self::open(name, false)?;
        if folder.directory_id()? != directory_id {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let identity = read_identity(&folder.lock)
            .filter(|id| id.pid == pid && id.is_live())
            .ok_or(io::ErrorKind::InvalidData)?;
        folder.leader = Some(identity);
        Ok(folder)
    }

    pub(crate) fn assume_ownership(&mut self) {
        self.armed = true;
    }

    fn open(name: &str, armed: bool) -> io::Result<Self> {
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
            uploads: crate::api::attachment::scoped::Scope::new(name),
            path,
            lock,
            gate: directory(&root())?,
            leader: None,
            child: None,
            armed,
        })
    }
}

pub(crate) fn record_leader(path: &Path, pid: u32) -> io::Result<()> {
    let identity = ProcessIdentity::read(pid).ok_or(io::ErrorKind::NotFound)?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path.join("leader"))?;
    writeln!(file, "{} {}", identity.pid, identity.start_time)
}

fn read_identity(directory: &File) -> Option<ProcessIdentity> {
    // Read from the directory whose inode and lock were checked.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            c"leader".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return None;
    }
    // A successful openat returned this owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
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

fn remove_if_same_directory(lock: &File, path: &Path) {
    if lock.metadata().is_ok_and(|held| {
        fs::symlink_metadata(path)
            .is_ok_and(|now| now.ino() == held.ino() && now.dev() == held.dev())
    }) {
        let _ = fs::remove_dir_all(path);
    }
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
        if !self.armed {
            return;
        }
        self.uploads.close();
        if self.gate.lock().is_err() {
            return;
        }
        if let Some(identity) = self.leader {
            end_leader(identity)
        }
        if let Some(child) = &self.child {
            let _ = child.end();
        }
        crate::api::attachment::scoped::remove(&self.name);
        remove_if_same_directory(&self.lock, &self.path);
    }
}

pub(crate) fn commit_handoff<'a>(
    folders: impl Iterator<Item = &'a mut Folder>,
    commit: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let mut folders: Vec<_> = folders.collect();
    {
        let uploads: Vec<_> = folders
            .iter()
            .map(|folder| folder.uploads.lease())
            .collect();
        // Hold the local wait rights and drain storage before the replacement
        // can serve its first request. A failed commit releases both to retry.
        super::private_process::Group::transfer(
            folders.iter().filter_map(|f| f.child.as_deref()),
            commit,
        )?;
        for mut closed in uploads {
            *closed = true;
        }
    }
    for folder in &mut folders {
        folder.armed = false;
    }
    Ok(())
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
            if let Some(identity) = read_identity(&lock) {
                end_leader(identity)
            }
            remove_if_same_directory(&lock, &path);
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
    fn private_folder_failed_adoption_preserves_the_replacement() {
        let owner = Folder::create().unwrap();
        let child = Group(
            Command::new("/bin/sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        record_leader(&owner.path, child.0.id()).unwrap();
        let moved = owner.path.with_extension("moved");
        fs::rename(&owner.path, &moved).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&owner.path)
            .unwrap();
        let replacement = owner.path.clone();
        fs::copy(moved.join("leader"), replacement.join("leader")).unwrap();
        assert!(Folder::adopt(&owner.name, child.0.id(), owner.directory_id().unwrap()).is_err());
        drop(owner);
        fs::remove_dir_all(moved).unwrap();
        assert!(replacement.exists());
        fs::remove_dir_all(replacement).unwrap();
    }

    #[test]
    fn private_handoff_drains_uploads_and_releases_old_permissions_only_on_commit() {
        use std::sync::mpsc::{channel, RecvTimeoutError};
        let mut folder = Folder::create().unwrap();
        let uploads = folder.uploads.clone();
        let active_write = uploads.lease();
        let (started, entering) = channel();
        let (sent, committed) = channel();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                started.send(()).unwrap();
                commit_handoff(std::iter::once(&mut folder), || {
                    sent.send(()).unwrap();
                    Err(io::ErrorKind::BrokenPipe.into())
                })
                .unwrap_err();
            });
            entering.recv().unwrap();
            let before_release = committed.recv_timeout(Duration::from_millis(100));
            drop(active_write);
            worker.join().unwrap();
            assert!(matches!(before_release, Err(RecvTimeoutError::Timeout)));
            committed.recv().unwrap();
        });
        assert!(!*uploads.lease());
        let path = folder.path.clone();
        assert!(path.is_dir());
        commit_handoff(std::iter::once(&mut folder), || Ok(())).unwrap();
        assert!(*uploads.lease());
        drop(folder);
        assert!(path.is_dir());
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn committed_import_can_close_while_the_exporter_still_holds_its_directory() {
        let mut source = Folder::create().unwrap();
        let mut child = Group(
            Command::new("/bin/sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        record_leader(&source.path, pid).unwrap();
        let import = || Folder::adopt(&source.name, pid, source.directory_id().unwrap()).unwrap();
        drop(import());
        assert!(source.path.is_dir());
        assert!(child.0.try_wait().unwrap().is_none());
        let mut imported = import();
        commit_handoff(std::iter::once(&mut source), || Ok(())).unwrap();
        imported.assume_ownership();
        drop(imported);
        assert!(!source.path.exists());
        let until = Instant::now() + Duration::from_secs(2);
        while child.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn private_uploads_end_when_the_pane_directory_has_disappeared() {
        let owner = Folder::create().unwrap();
        let uploads = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("herdr-attachments-{}", unsafe { libc::geteuid() }));
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&uploads)
            .unwrap();
        let scope = uploads.join(format!("pane-{}", owner.name));
        fs::DirBuilder::new().mode(0o700).create(&scope).unwrap();
        fs::write(scope.join("attachment"), b"fixture").unwrap();
        fs::remove_dir(&owner.path).unwrap();
        drop(owner);
        assert!(!scope.exists());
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
