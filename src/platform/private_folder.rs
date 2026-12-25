//! A shared directory lock keeps a live pane's scratch space through handoff.

use crate::platform::password_request::ProcessIdentity;
use std::sync::{mpsc, Arc};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use tokio::sync::watch;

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
    lock: Arc<File>,
    cleanup: mpsc::Sender<CleanupCommand>,
    pub(crate) done: watch::Receiver<bool>,
    leader: Option<ProcessIdentity>,
    imported_session: Option<u32>,
    remove_uploads: bool,
    pub(crate) child: Option<std::sync::Arc<super::private_process::Group>>,
    armed: bool,
}

struct Retired {
    child: Option<Arc<super::private_process::Group>>,
    leader: Option<ProcessIdentity>,
    session: Option<u32>,
    remove_uploads: bool,
}

enum CleanupCommand {
    Retire(Retired),
    PaneGone,
    Stop,
}

const PASSIVE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(target_os = "linux")]
const LEADER_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// A replacement may observe this session and remove this inode when empty.
/// This record conveys no authority to signal processes.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct RetiredDirectory {
    instance: String,
    directory_id: (u64, u64),
    session: u32,
    remove_uploads: bool,
}

impl RetiredDirectory {
    pub(crate) fn upload_scope(&self) -> Option<&str> {
        self.remove_uploads.then_some(self.instance.as_str())
    }
}

#[derive(Clone)]
pub(crate) struct PendingCleanup {
    pub(crate) done: watch::Receiver<bool>,
    control: mpsc::Sender<CleanupCommand>,
    held: std::sync::Weak<File>,
    instance: String,
    session: Option<u32>,
    uploads: Option<crate::api::attachment::scoped::Scope>,
}

impl PendingCleanup {
    pub(crate) fn stop_observing(&self) {
        let _ = self.control.send(CleanupCommand::Stop);
    }

    pub(crate) fn ongoing(&self) -> bool {
        self.held.strong_count() != 0
    }

    pub(crate) fn for_handoff(&self) -> io::Result<Option<RetiredDirectory>> {
        let (Some(held), Some(session)) = (self.held.upgrade(), self.session) else {
            return Ok(None);
        };
        // Retirement has already disabled new writes. Drain an upload that
        // acquired its permission before retirement before transferring the scope.
        if let Some(uploads) = &self.uploads {
            drop(uploads.lease());
        }
        let meta = held.metadata()?;
        Ok(Some(RetiredDirectory {
            instance: self.instance.clone(),
            directory_id: (meta.dev(), meta.ino()),
            session,
            remove_uploads: self.uploads.is_some(),
        }))
    }
}

pub(crate) async fn wait_for_cleanup(mut done: watch::Receiver<bool>) {
    let _ = done.wait_for(|done| *done).await;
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
        Ok((held.dev(), held.ino()))
    }

    pub(crate) fn receipt(&self) -> PendingCleanup {
        PendingCleanup {
            done: self.done.clone(),
            control: self.cleanup.clone(),
            held: Arc::downgrade(&self.lock),
            instance: self.name.clone(),
            session: self
                .imported_session
                .or_else(|| self.child.as_ref().map(|child| child.sid)),
            uploads: self.remove_uploads.then(|| self.uploads.clone()),
        }
    }

    pub(crate) fn prepare_retired(record: &RetiredDirectory) -> io::Result<Option<Self>> {
        Self::prepare_retired_in(&root(), record)
    }

    fn prepare_retired_in(root: &Path, record: &RetiredDirectory) -> io::Result<Option<Self>> {
        if !valid_instance(&record.instance)
            || record.session <= 1
            || record.session > i32::MAX as u32
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let path = root.join(&record.instance);
        match fs::symlink_metadata(&path) {
            Ok(meta) if (meta.dev(), meta.ino()) != record.directory_id => return Ok(None),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
            Ok(_) => (),
        }
        let mut folder = match Self::open_in(root, &record.instance, false) {
            Ok(folder) => folder,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        if folder.directory_id()? != record.directory_id {
            return Ok(None);
        }
        folder.imported_session = Some(record.session);
        folder.remove_uploads = record.remove_uploads;
        Ok(Some(folder))
    }

    pub(crate) fn leader_start(&self) -> Option<u64> {
        self.leader
            .or_else(|| self.child.as_ref()?.identity())
            .map(|id| id.start_time)
    }

    pub(crate) fn leader_ended(&self) -> bool {
        (self.imported_session.is_some() || self.child.is_some())
            && self
                .leader
                .or_else(|| self.child.as_ref()?.identity())
                .is_none_or(leader_ended)
    }

    /// Waits for the leader of an imported session to end.
    ///
    /// An imported leader is not a child of this server. Linux keeps its PTY
    /// open while a background job still holds it, so neither a wait status
    /// nor a hangup reports the exit.
    #[cfg(target_os = "linux")]
    pub(crate) fn imported_leader_exit(
        &self,
    ) -> Option<impl std::future::Future<Output = ()> + Send + 'static> {
        let leader = self.leader.filter(|_| self.imported_session.is_some())?;
        Some(async move {
            while !leader_ended(leader) {
                tokio::time::sleep(LEADER_POLL_INTERVAL).await;
            }
        })
    }

    pub(crate) fn adopt(
        name: &str,
        pid: u32,
        directory_id: (u64, u64),
        start: Option<u64>,
    ) -> io::Result<Option<Self>> {
        let record = RetiredDirectory {
            instance: name.to_owned(),
            directory_id,
            session: pid,
            remove_uploads: true,
        };
        let expected = start.map(|start_time| ProcessIdentity { pid, start_time });
        let Some(mut folder) = Self::prepare_retired(&record)? else {
            return if expected.is_none_or(leader_ended) {
                Ok(None)
            } else {
                Err(io::ErrorKind::InvalidData.into())
            };
        };
        if expected.is_none_or(leader_ended) {
            return Ok(Some(folder));
        }
        if read_identity(&folder.lock) != expected
            || !expected.is_some_and(ProcessIdentity::is_live)
        {
            if expected.is_none_or(leader_ended) {
                return Ok(Some(folder));
            }
            return Err(io::ErrorKind::InvalidData.into());
        }
        folder.leader = expected;
        Ok(Some(folder))
    }

    pub(crate) fn assume_ownership(&mut self) {
        self.armed = true;
    }

    pub(crate) fn begin_retirement(&mut self) -> bool {
        if !self.armed {
            return false;
        }
        self.armed = false;
        self.uploads.retire();
        let _ = self.cleanup.send(CleanupCommand::Retire(Retired {
            child: self.child.clone(),
            leader: self.leader,
            session: self.imported_session,
            remove_uploads: self.remove_uploads,
        }));
        true
    }

    fn open(name: &str, armed: bool) -> io::Result<Self> {
        Self::open_in(&root(), name, armed)
    }

    fn open_in(root: &Path, name: &str, armed: bool) -> io::Result<Self> {
        if !valid_instance(name) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let path = root.canonicalize()?.join(name);
        if path.to_str().is_none() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let lock = Arc::new(directory(&path)?);
        lock.try_lock_shared().map_err(io::Error::from)?;
        let held = lock.clone();
        let gate = directory(root)?;
        let uploads = crate::api::attachment::scoped::Scope::new(name);
        let (cleanup, commands) = mpsc::channel();
        let (finished, done) = watch::channel(false);
        let (instance, dir, scope) = (name.to_owned(), path.clone(), uploads.clone());
        crate::thread_spawn::spawn_named("private-pane-cleanup", move || {
            let Ok(CleanupCommand::Retire(retired)) = commands.recv() else {
                return;
            };
            scope.close();
            let waiting = if let Some(child) = retired.child {
                child
                    .end()
                    .err()
                    .filter(|error| error.kind() != io::ErrorKind::NotFound)
                    .map(|_| child.sid)
            } else {
                retired
                    .session
                    .filter(|sid| !end_imported_session(*sid, retired.leader))
            };
            if retired.remove_uploads {
                crate::api::attachment::scoped::remove(&instance);
            }
            if let Some(sid) = waiting {
                // The pane and uploads are retired. No further signal is
                // authorized while waiting for the last writer to disappear.
                finished.send_replace(true);
                if !wait_for_empty_session(sid, &commands) {
                    return;
                }
            }
            if gate.lock().is_ok() {
                remove_if_same_directory(&held, &dir);
            }
            finished.send_replace(true);
        })?;
        Ok(Self {
            name: name.into(),
            uploads,
            path,
            lock,
            cleanup,
            done,
            leader: None,
            imported_session: None,
            remove_uploads: true,
            child: None,
            armed,
        })
    }
}

pub(crate) fn record_leader(path: &Path, pid: u32) -> io::Result<ProcessIdentity> {
    let identity = ProcessIdentity::read(pid).ok_or(io::ErrorKind::NotFound)?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path.join("leader"))?;
    writeln!(file, "{} {}", identity.pid, identity.start_time)?;
    Ok(identity)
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

fn leader_ended(id: ProcessIdentity) -> bool {
    match ProcessIdentity::read(id.pid) {
        Some(current) => current != id,
        None => !super::process_exists(id.pid) || super::private_leader_zombie(id.pid),
    }
}

fn wait_for_empty_session(sid: u32, commands: &mpsc::Receiver<CleanupCommand>) -> bool {
    // Retirement can finish while the app still has to publish the normal exit.
    // The folder handle drops once the pane is removed. Only then start polling.
    if !matches!(commands.recv(), Ok(CleanupCommand::PaneGone)) {
        return false;
    }
    while matches!(
        commands.recv_timeout(PASSIVE_POLL_INTERVAL),
        Err(mpsc::RecvTimeoutError::Timeout)
    ) {
        if super::live_session_members(sid).is_ok_and(|jobs| jobs.is_empty()) {
            return matches!(commands.try_recv(), Err(mpsc::TryRecvError::Empty));
        }
    }
    false
}

fn end_imported_session(sid: u32, identity: Option<ProcessIdentity>) -> bool {
    let authorized = || {
        identity
            .is_some_and(|id| id.pid == sid && sid > 1 && sid <= i32::MAX as u32 && id.is_live())
    };
    while authorized() {
        if let Ok(jobs) = super::live_session_members(sid) {
            super::private_process::kill_jobs(sid, &jobs, authorized);
            if authorized()
                && unsafe { libc::killpg(sid as _, libc::SIGKILL) } < 0
                && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
            {
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // Closing the PTY can end the leader during enumeration or killpg. Decide
    // whether to defer cleanup from the writers that remain after that race.
    super::live_session_members(sid).is_ok_and(|jobs| jobs.is_empty())
}

impl Drop for Folder {
    fn drop(&mut self) {
        self.begin_retirement();
        let _ = self.cleanup.send(CleanupCommand::PaneGone);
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

pub(crate) fn sweep() -> Vec<PendingCleanup> {
    sweep_root(&root())
}

fn sweep_root(root: &Path) -> Vec<PendingCleanup> {
    let mut pending = Vec::new();
    let Ok(gate) = directory(root) else {
        return pending;
    };
    if gate.lock().is_err() {
        return pending;
    }
    let Ok(entries) = root.read_dir() else {
        return pending;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_str().is_some_and(valid_instance) {
            continue;
        }
        let path = entry.path();
        let Ok(lock) = directory(&path) else { continue };
        if lock.try_lock().is_ok() {
            if let Some(identity) = read_identity(&lock) {
                let sid = identity.pid;
                if !end_imported_session(sid, Some(identity)) {
                    let Ok(meta) = lock.metadata() else { continue };
                    let record = RetiredDirectory {
                        instance: entry.file_name().to_string_lossy().into_owned(),
                        directory_id: (meta.dev(), meta.ino()),
                        session: sid,
                        remove_uploads: false,
                    };
                    drop(lock);
                    if let Ok(Some(mut folder)) = Folder::prepare_retired_in(root, &record) {
                        folder.assume_ownership();
                        pending.push(folder.receipt());
                    }
                    continue;
                }
            }
            remove_if_same_directory(&lock, &path);
        }
    }
    pending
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

    fn passive_observer_with_live_job() -> (Folder, PendingCleanup, Group) {
        let mut source = Folder::create().unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "read line"])
            .stdin(std::process::Stdio::piped());
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            })
        };
        let mut job = Group(command.spawn().unwrap());
        let record = RetiredDirectory {
            instance: source.name.clone(),
            directory_id: source.directory_id().unwrap(),
            session: job.0.id(),
            remove_uploads: false,
        };
        let mut observer = Folder::prepare_retired(&record).unwrap().unwrap();
        commit_handoff(std::iter::once(&mut source), || Ok(())).unwrap();
        observer.assume_ownership();
        let receipt = observer.receipt();
        drop(source);
        assert!(observer.begin_retirement());
        let deadline = Instant::now() + Duration::from_secs(3);
        while !*receipt.done.borrow() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(job.0.try_wait().unwrap().is_none());
        (observer, receipt, job)
    }

    #[test]
    fn passive_cleanup_waits_for_a_slow_tick_before_rescanning() {
        let (observer, receipt, mut job) = passive_observer_with_live_job();
        let path = observer.path.clone();
        drop(job.0.stdin.take());
        job.0.wait().unwrap();
        let gone = Instant::now();
        drop(observer);
        let deadline = gone + Duration::from_secs(12);
        while path.exists() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            gone.elapsed() >= Duration::from_secs(1),
            "passive cleanup polled again in under one second"
        );
        drop(receipt);
    }

    #[test]
    fn stopping_a_passive_observer_releases_its_lock_while_the_job_lives() {
        let (observer, receipt, mut job) = passive_observer_with_live_job();
        let path = observer.path.clone();
        drop(observer);
        receipt.stop_observing();
        let deadline = Instant::now() + Duration::from_secs(2);
        while receipt.ongoing() {
            assert!(Instant::now() < deadline, "stop waited for the next scan");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(job.0.try_wait().unwrap().is_none());
        drop(job.0.stdin.take());
        job.0.wait().unwrap();
        assert!(path.is_dir());
        fs::remove_dir(path).unwrap();
    }

    #[test]
    fn retiring_a_private_folder_does_not_block_its_caller_on_directory_cleanup() {
        let folder = Folder::create().unwrap();
        let path = folder.path.clone();
        let gate = directory(&root()).unwrap();
        gate.lock().unwrap();
        let (send, recv) = std::sync::mpsc::channel();
        std::thread::scope(|threads| {
            threads.spawn(move || {
                drop(folder);
                send.send(()).unwrap();
            });
            let returned = recv.recv_timeout(Duration::from_millis(500));
            assert!(path.exists());
            gate.unlock().unwrap();
            assert!(returned.is_ok(), "caller blocked on the directory lock");
        });
        let until = Instant::now() + Duration::from_secs(2);
        while path.exists() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn private_folder_failed_adoption_preserves_the_replacement() {
        let owner = Folder::create().unwrap();
        let mut child = Group(
            Command::new("/bin/sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let identity = record_leader(&owner.path, child.0.id()).unwrap();
        let moved = owner.path.with_extension("moved");
        fs::rename(&owner.path, &moved).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&owner.path)
            .unwrap();
        let replacement = owner.path.clone();
        fs::copy(moved.join("leader"), replacement.join("leader")).unwrap();
        assert!(Folder::adopt(
            &owner.name,
            child.0.id(),
            owner.directory_id().unwrap(),
            Some(identity.start_time)
        )
        .is_err());
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        assert!(Folder::adopt(
            &owner.name,
            identity.pid,
            owner.directory_id().unwrap(),
            Some(identity.start_time)
        )
        .unwrap()
        .is_none());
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

    #[tokio::test]
    async fn committed_import_can_close_while_the_exporter_still_holds_its_directory() {
        let mut source = Folder::create().unwrap();
        let mut child = Group(
            Command::new("/bin/sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        let identity = record_leader(&source.path, pid).unwrap();
        let import = || {
            Folder::adopt(
                &source.name,
                pid,
                source.directory_id().unwrap(),
                Some(identity.start_time),
            )
            .unwrap()
            .expect("the live import retains its verified directory")
        };
        drop(import());
        assert!(source.path.is_dir());
        assert!(child.0.try_wait().unwrap().is_none());
        let mut imported = import();
        commit_handoff(std::iter::once(&mut source), || Ok(())).unwrap();
        imported.assume_ownership();
        let done = imported.done.clone();
        drop(imported);
        wait_for_cleanup(done).await;
        assert!(!source.path.exists());
        let until = Instant::now() + Duration::from_secs(2);
        while child.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[tokio::test]
    async fn private_uploads_end_when_the_pane_directory_has_disappeared() {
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
        let done = owner.done.clone();
        drop(owner);
        wait_for_cleanup(done).await;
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
