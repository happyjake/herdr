//! Platform-specific process and filesystem operations.
//!
//! Centralizes OS-dependent behavior behind a clean boundary so core
//! modules don't scatter `#[cfg]` branches through product logic.

#[cfg(unix)]
pub(crate) mod askpass;
pub(crate) mod named_file;
#[cfg(unix)]
pub(crate) mod private_folder;
#[cfg(unix)]
pub(crate) mod private_process;
#[cfg(not(unix))]
pub(crate) mod private_folder {
    use std::{io, path::PathBuf};
    pub(crate) struct Folder {
        pub(crate) name: String,
        pub(crate) uploads: crate::api::attachment::scoped::Scope,
        pub(crate) path: PathBuf,
    }
    impl Folder {
        pub(crate) fn create() -> io::Result<Self> {
            Err(io::ErrorKind::Unsupported.into())
        }
    }
    pub(crate) fn sweep() {}
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) mod secret_run;

pub(crate) mod password_request {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    use std::path::PathBuf;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) const SYSTEM_SUDO: &str = "/usr/bin/sudo";
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) const SYSTEM_SSH: &str = "/usr/bin/ssh";

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) struct RequesterFacts {
        pub(crate) own_helper: bool,
        pub(crate) name: String,
        pub(crate) path: Option<PathBuf>,
        pub(crate) root_owned: bool,
        pub(crate) root_sudo_without_path: bool,
        pub(crate) command: Option<CommandLine>,
        pub(crate) helper_user: Option<HelperUser>,
        pub(crate) ssh_mark: bool,
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) enum CommandLine {
        Words(Vec<String>),
        // macOS can obtain joined text from ps when exact arguments are private.
        #[cfg_attr(target_os = "linux", allow(dead_code))]
        Display(String),
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct TerminalObservation {
        pub foreground: ProcessIdentity,
        pub mode: TerminalInputMode,
        pub ssh: bool,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum TerminalInputMode {
        #[cfg(any(target_os = "macos", target_os = "linux", test))]
        Echoing,
        HiddenLine,
        Noncanonical,
    }

    impl TerminalObservation {
        pub(crate) fn far_shell(self) -> bool {
            self.ssh && self.mode == TerminalInputMode::Noncanonical
        }
    }

    #[derive(Clone, Copy)]
    pub(crate) struct PasswordDestination {
        pub shell: ProcessIdentity,
        pub foreground: ProcessIdentity,
        pub hidden: bool,
    }

    impl PasswordDestination {
        pub(crate) fn matches(self, sample: TerminalObservation) -> bool {
            self.foreground == sample.foreground
                && if self.hidden {
                    sample.mode == TerminalInputMode::HiddenLine
                } else {
                    sample.far_shell()
                }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn observe_terminal(fd: std::os::fd::RawFd) -> Option<TerminalObservation> {
        let pid = super::foreground_process_group_id_for_tty_fd(fd)?;
        let (foreground, ssh) = native::os::terminal_leader(pid)?;
        let mode = super::unix_common::terminal_password_input_mode(fd)?;
        Some(TerminalObservation {
            foreground,
            mode,
            ssh,
        })
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) struct HelperUser {
        pub(crate) name: String,
        pub(crate) home: PathBuf,
    }

    #[cfg(any(target_os = "linux", all(target_os = "macos", test)))]
    pub(in crate::platform) fn linux_sudo_without_executable(
        name: &str,
        effective_uid: u32,
        parent_uid: Option<u32>,
        executable_error: Option<std::io::ErrorKind>,
    ) -> bool {
        executable_error == Some(std::io::ErrorKind::PermissionDenied)
            && name == "sudo"
            && effective_uid == 0
            && parent_uid.is_some_and(|uid| uid != 0)
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub(crate) struct ProcessIdentity {
        pub(crate) pid: u32,
        pub(crate) start_time: u64,
    }

    impl ProcessIdentity {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        pub(crate) fn read(pid: u32) -> Option<Self> {
            native::os::live_identity(pid)
        }

        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        pub(crate) fn read(_pid: u32) -> Option<Self> {
            None
        }

        pub(crate) fn is_live(self) -> bool {
            Self::read(self.pid) == Some(self)
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    mod native {
        use super::{HelperUser, ProcessIdentity, RequesterFacts, SYSTEM_SSH};
        #[cfg(target_os = "linux")]
        pub(super) use crate::platform::linux::password_request as os;
        #[cfg(target_os = "macos")]
        pub(super) use crate::platform::macos::password_request as os;
        use crate::platform::ExecutableFileIdentity;
        use std::{
            collections::HashMap,
            ffi::{CStr, OsStr},
            fs,
            io::Read,
            os::unix::{ffi::OsStrExt, fs::MetadataExt},
            path::{Path, PathBuf},
            sync::{Arc, LazyLock, Mutex},
        };

        pub(in crate::platform) struct Process {
            pub(in crate::platform) identity: ProcessIdentity,
            pub(in crate::platform) parent: u32,
            pub(in crate::platform) name: String,
            pub(in crate::platform) real_uid: libc::uid_t,
            #[cfg(target_os = "linux")]
            pub(in crate::platform) effective_uid: libc::uid_t,
        }

        pub(in crate::platform) struct Executable {
            path: PathBuf,
            read_path: PathBuf,
            metadata: Option<fs::Metadata>,
        }

        impl Executable {
            pub(in crate::platform) fn new(path: PathBuf, read_path: PathBuf) -> Self {
                let metadata = fs::metadata(&read_path).ok().filter(fs::Metadata::is_file);
                Self {
                    path,
                    read_path,
                    metadata,
                }
            }

            fn identity(&self) -> Option<ExecutableFileIdentity> {
                let metadata = self.metadata.as_ref()?;
                Some(ExecutableFileIdentity::new(metadata.dev(), metadata.ino()))
            }

            fn is_own_helper(
                &self,
                server: Option<ExecutableFileIdentity>,
                helper_path: Option<&Path>,
            ) -> bool {
                self.identity().is_some_and(|running| {
                    Some(running) == server
                        || helper_path
                            .and_then(|path| crate::platform::executable_file_identity(path).ok())
                            == Some(running)
                })
            }

            fn root_owned(&self) -> bool {
                self.metadata
                    .as_ref()
                    .is_some_and(|meta| meta.uid() == 0 && meta.mode() & 0o022 == 0)
            }
        }

        pub(in crate::platform) fn executable_path(pid: u32) -> Option<PathBuf> {
            os::executable(pid).ok().map(|exe| exe.path)
        }

        pub(crate) fn read_own_peer_executable(
            peer: ProcessIdentity,
            server: Option<ExecutableFileIdentity>,
            helper_path: Option<&Path>,
        ) -> Option<PathBuf> {
            let exe = os::executable(peer.pid).ok()?;
            (exe.is_own_helper(server, helper_path) && peer.is_live()).then_some(exe.path)
        }

        /// Read on the connection worker. Process and account reads can block.
        /// The peer identity must come from the local socket's peer PID.
        pub(crate) fn read_requester_facts(
            peer_identity: ProcessIdentity,
            server: Option<ExecutableFileIdentity>,
            helper_path: Option<&Path>,
        ) -> Option<(ProcessIdentity, RequesterFacts)> {
            let peer = os::process(peer_identity.pid)?;
            if peer.identity != peer_identity {
                return None;
            }
            let peer_exe = os::executable(peer_identity.pid);
            let own_helper = peer_exe
                .as_ref()
                .is_ok_and(|exe| exe.is_own_helper(server, helper_path));
            let helper_user = own_helper.then(|| lookup_user(peer.real_uid)).flatten();
            let (caller, executable) = if own_helper {
                let parent = os::process(peer.parent)?;
                (parent, os::executable(peer.parent))
            } else {
                (peer, peer_exe)
            };
            let identity = caller.identity;
            let facts = read_process_facts(caller, executable, own_helper, helper_user)?;
            (!own_helper || peer_identity.is_live()).then_some((identity, facts))
        }

        pub(crate) fn read_terminal_requester(identity: ProcessIdentity) -> Option<RequesterFacts> {
            let caller = os::process(identity.pid)?;
            if caller.identity != identity {
                return None;
            }
            // The real uid belongs to the invoking user of setuid sudo.
            let user = (caller.name == "sudo")
                .then(|| lookup_user(caller.real_uid))
                .flatten();
            read_process_facts(caller, os::executable(identity.pid), false, user)
        }

        pub(crate) fn read_terminal_command(
            identity: ProcessIdentity,
        ) -> Option<super::CommandLine> {
            let command = os::command(identity.pid, "ssh")?;
            (os::terminal_leader(identity.pid) == Some((identity, true))).then_some(command)
        }

        fn read_process_facts(
            caller: Process,
            executable: std::io::Result<Executable>,
            own_helper: bool,
            helper_user: Option<HelperUser>,
        ) -> Option<RequesterFacts> {
            let pid = caller.identity.pid;
            let command = os::command(pid, &caller.name);
            #[cfg(target_os = "linux")]
            let root_sudo_without_path = os::root_sudo_without_path(&caller, &executable);
            #[cfg(target_os = "macos")]
            let root_sudo_without_path = false;
            let executable = executable.ok();
            let root_owned = executable.as_ref().is_some_and(Executable::root_owned);
            let ssh_mark = own_helper
                && root_owned
                && executable
                    .as_ref()
                    .is_some_and(|exe| exe.path == Path::new(SYSTEM_SSH) && cached_ssh_mark(exe));
            if !caller.identity.is_live() {
                return None;
            }
            let facts = RequesterFacts {
                own_helper,
                name: caller.name,
                path: executable.map(|exe| exe.path),
                root_owned,
                root_sudo_without_path,
                command,
                helper_user,
                ssh_mark,
            };
            Some(facts)
        }

        fn lookup_user(uid: libc::uid_t) -> Option<HelperUser> {
            let mut size = 1024;
            loop {
                let mut buf = vec![0; size];
                let mut user = std::mem::MaybeUninit::<libc::passwd>::uninit();
                let mut result = std::ptr::null_mut();
                // SAFETY: All pointers refer to writable storage. Successful
                // lookups return strings backed by buf, copied before it drops.
                let error = unsafe {
                    libc::getpwuid_r(
                        uid,
                        user.as_mut_ptr(),
                        buf.as_mut_ptr(),
                        buf.len(),
                        &mut result,
                    )
                };
                if error == libc::ERANGE && size < 1024 * 1024 {
                    size *= 2;
                    continue;
                }
                if error != 0 || result.is_null() {
                    return None;
                }
                // SAFETY: A successful non-null result initializes user.
                let user = unsafe { user.assume_init() };
                if user.pw_name.is_null() || user.pw_dir.is_null() {
                    return None;
                }
                // SAFETY: The lookup supplies NUL-terminated name and home strings.
                let (name, home) =
                    unsafe { (CStr::from_ptr(user.pw_name), CStr::from_ptr(user.pw_dir)) };
                return Some(HelperUser {
                    name: name.to_str().ok()?.to_owned(),
                    home: OsStr::from_bytes(home.to_bytes()).into(),
                });
            }
        }

        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        struct FileStamp {
            dev: u64,
            ino: u64,
            ctime: i64,
            ctime_nsec: i64,
        }

        impl From<&fs::Metadata> for FileStamp {
            fn from(meta: &fs::Metadata) -> Self {
                Self {
                    dev: meta.dev(),
                    ino: meta.ino(),
                    ctime: meta.ctime(),
                    ctime_nsec: meta.ctime_nsec(),
                }
            }
        }

        type MarkCache = Mutex<HashMap<FileStamp, Arc<Mutex<Option<bool>>>>>;
        static SSH_MARKS: LazyLock<MarkCache> = LazyLock::new(Mutex::default);

        pub(in crate::platform) fn cached_ssh_mark(exe: &Executable) -> bool {
            let Some(stamp) = exe.metadata.as_ref().map(FileStamp::from) else {
                return false;
            };
            let mark = SSH_MARKS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(stamp)
                .or_default()
                .clone();
            // Serialize scans of this identity and release the map lock before
            // file I/O. A failed read leaves the result unset for the next call.
            let mut mark = mark
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(found) = *mark {
                return found;
            }
            let Ok(found) = read_ssh_mark(&exe.read_path, stamp) else {
                return false;
            };
            *mark = Some(found);
            found
        }

        fn read_ssh_mark(path: &Path, stamp: FileStamp) -> std::io::Result<bool> {
            let mut file = fs::File::open(path)?;
            if FileStamp::from(&file.metadata()?) != stamp {
                return Err(std::io::Error::other(
                    "SSH executable changed before its mark was read",
                ));
            }
            let mark = b"(%s@%s) %s\0";
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(bytes.windows(mark.len()).any(|candidate| candidate == mark))
        }
    }

    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    pub(in crate::platform) use native::cached_ssh_mark;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(in crate::platform) use native::executable_path;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) use native::{
        read_own_peer_executable, read_requester_facts, read_terminal_command,
        read_terminal_requester,
    };
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(in crate::platform) use native::{Executable, Process};

    #[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
    pub(in crate::platform) fn executable_path(_pid: u32) -> Option<std::path::PathBuf> {
        None
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn parent(pid: u32) -> Option<u32> {
        native::os::parent(pid)
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[path = "../password_request/process_tests.rs"]
mod password_request_process_tests;

#[cfg(target_os = "macos")]
pub(crate) fn lower_background_thread_priority() {
    // SAFETY: This only changes the current thread's QoS.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0);
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn lower_background_thread_priority() {
    // SAFETY: On Linux a nice value belongs to the calling thread.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn lower_background_thread_priority() {}
#[cfg(unix)]
pub(crate) mod ssh_agent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// Native adapters construct only the event classifications their OS can report.
#[allow(dead_code)]
pub(crate) enum HostPowerEvent {
    Suspend,
    AutomaticResume,
    InteractiveResume,
    UnclassifiedResume,
}

pub(crate) struct HostPowerMonitor {
    events: tokio::sync::mpsc::UnboundedReceiver<HostPowerEvent>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl HostPowerMonitor {
    pub(crate) fn start(enabled: bool) -> Self {
        let (sender, events) = tokio::sync::mpsc::unbounded_channel();
        let task = if enabled {
            monitor_host_power(sender)
        } else {
            None
        };
        Self { events, task }
    }

    pub(crate) fn try_recv(&mut self) -> Option<HostPowerEvent> {
        self.events.try_recv().ok()
    }

    pub(crate) async fn recv(&mut self) -> HostPowerEvent {
        match self.events.recv().await {
            Some(event) => event,
            None => std::future::pending().await,
        }
    }
}

impl Drop for HostPowerMonitor {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn monitor_host_power(
    _sender: tokio::sync::mpsc::UnboundedSender<HostPowerEvent>,
) -> Option<tokio::task::JoinHandle<()>> {
    None
}

// The Linux procfs policy has no OS calls; keep its snapshot contract testable
// on other build hosts with injected process observations.
#[cfg(any(target_os = "linux", test))]
#[path = "linux/session_snapshot.rs"]
mod linux_session_snapshot;

pub(crate) struct HostShutdownMonitor {
    task: Option<tokio::task::JoinHandle<()>>,
}

impl HostShutdownMonitor {
    pub(crate) fn start(
        requested: std::sync::Arc<std::sync::atomic::AtomicBool>,
        intent: HostShutdownIntentCell,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let task = monitor_host_shutdown(requested, intent, wake);
        Self { task }
    }
}

impl Drop for HostShutdownMonitor {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// A restart or shutdown the host announced but has not committed to yet.
///
/// Live handoff carries it so a replacement server still recognizes the
/// commit point. The value is captured when the old server builds its handoff
/// manifest; announcements or cancellations that arrive after that and before
/// the replacement starts its monitor reach only the old server. Each handoff
/// phase may take up to 30 seconds, so that window can last tens of seconds.
/// Only macOS reports an intent; the timestamp is in its boot-wide monotonic
/// clock, which is shared by the old and new server processes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct HostShutdownIntent {
    announced_at_ns: u64,
}

/// The pending host shutdown intent shared by the server and its monitor.
// Windows has no live handoff and no announcement to record, so nothing reads it there.
#[cfg_attr(windows, allow(dead_code))]
#[derive(Debug, Clone, Default)]
pub(crate) struct HostShutdownIntentCell(
    std::sync::Arc<std::sync::Mutex<Option<HostShutdownIntent>>>,
);

// Windows has no live handoff and no announcement to record, so nothing reads it there.
#[cfg_attr(windows, allow(dead_code))]
impl HostShutdownIntentCell {
    pub(crate) fn get(&self) -> Option<HostShutdownIntent> {
        *self.lock()
    }

    pub(crate) fn set(&self, intent: Option<HostShutdownIntent>) {
        *self.lock() = intent;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<HostShutdownIntent>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn monitor_host_shutdown(
    _requested: std::sync::Arc<std::sync::atomic::AtomicBool>,
    _intent: HostShutdownIntentCell,
    _wake: impl Fn() + Send + Sync + 'static,
) -> Option<tokio::task::JoinHandle<()>> {
    None
}

#[cfg(not(windows))]
pub(crate) fn host_shutdown_in_progress() -> bool {
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForegroundProcess {
    pub pid: u32,
    pub name: String,
    pub argv0: Option<String>,
    pub argv: Option<Vec<String>>,
    pub cmdline: Option<String>,
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn hook_report_process(_pid: u32) -> Option<(u32, ForegroundProcess)> {
    None
}

/// One living process in a session-search snapshot. Start time uses UTC
/// `ps lstart` text, matching the Claude running-session registry.
#[derive(Clone)]
pub(crate) struct SessionProcess {
    pub pid: u32,
    pub started_at: String,
    pub argv: Vec<String>,
    pub cwd: Option<std::path::PathBuf>,
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn session_process_snapshot_from_output(
    output: &str,
    mut argv: impl FnMut(u32) -> Option<Vec<String>>,
) -> Vec<SessionProcess> {
    let mut processes = Vec::new();
    for line in output.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(pid) = fields
            .next()
            .and_then(|pid| pid.parse().ok())
            .filter(|pid| *pid > 0)
        else {
            continue;
        };
        let Some(state) = fields.next().and_then(|state| state.chars().next()) else {
            continue;
        };
        if matches!(state, 'Z' | 'X' | 'x') {
            continue;
        }
        let start: Vec<_> = fields.collect();
        if start.len() != 5 {
            continue;
        }
        processes.push(SessionProcess {
            pid,
            started_at: start.join(" "),
            argv: argv(pid).unwrap_or_default(),
            cwd: None,
        });
    }
    processes.sort_by_key(|process| process.pid);
    processes
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn session_process_snapshot() -> std::io::Result<Vec<SessionProcess>> {
    Ok(Vec::new())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForegroundJob {
    pub process_group_id: u32,
    pub processes: Vec<ForegroundProcess>,
}

/// A request from outside the process to stop the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServerQuitSignal {
    #[cfg(unix)]
    Interrupt,
    #[cfg(unix)]
    Terminate,
    #[cfg(not(unix))]
    ConsoleControl,
}

impl std::fmt::Display for ServerQuitSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            #[cfg(unix)]
            Self::Interrupt => "SIGINT",
            #[cfg(unix)]
            Self::Terminate => "SIGTERM",
            #[cfg(not(unix))]
            Self::ConsoleControl => "console control event",
        })
    }
}

#[cfg(not(unix))]
pub(crate) fn spawn_server_signal_monitor(
    on_quit: impl Fn(ServerQuitSignal) + Send + Sync + 'static,
) {
    if let Err(err) = ctrlc::set_handler(move || on_quit(ServerQuitSignal::ConsoleControl)) {
        tracing::warn!(%err, "failed to install server stop handler");
    }
}

#[cfg(not(unix))]
pub(crate) fn ignore_server_hangup() {}

#[cfg(not(unix))]
pub(crate) fn defer_server_stop_signals() {}

#[cfg(not(unix))]
pub(crate) fn watch_deferred_server_stop() {}

#[cfg(not(unix))]
pub(crate) fn take_deferred_server_stop() -> Option<ServerQuitSignal> {
    None
}

#[cfg(not(unix))]
pub(crate) fn local_stream_peer_description(_stream: &crate::ipc::LocalStream) -> Option<String> {
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Hangup,
    Terminate,
    Kill,
}

/// Why a pane runtime ended, before application persistence policy is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildExitReason {
    Exited,
    Interrupted,
    /// Imported runtimes have no child wait handle in the replacement server.
    #[cfg(unix)]
    Handoff,
    WaitFailed,
}

impl ChildExitReason {
    pub(crate) fn requires_session_checkpoint(self) -> bool {
        match self {
            Self::Interrupted => true,
            #[cfg(unix)]
            Self::Handoff => true,
            _ => false,
        }
    }
}

#[cfg(unix)]
pub(crate) use unix_common::{
    classify_child_exit, poll_fd_readable, read_fd, shared_ssh_control_path,
};

#[cfg(not(any(unix, windows)))]
pub(crate) fn classify_child_exit(_status: &portable_pty::ExitStatus) -> ChildExitReason {
    ChildExitReason::Exited
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn launch_executable() -> std::io::Result<std::path::PathBuf> {
    std::env::current_exe()
}

pub(crate) fn detached_custom_command_process(command: &str) -> std::process::Command {
    let mut process = detached_custom_command_process_platform(command);
    configure_background_command(&mut process);
    process
}

pub(crate) fn pane_custom_command_pty_builder(command: &str) -> portable_pty::CommandBuilder {
    pane_custom_command_pty_builder_platform(command)
}

pub(crate) fn apply_pane_runtime_marker(command: &mut portable_pty::CommandBuilder) {
    apply_pane_runtime_marker_platform(command);
}

pub(crate) fn prepare_paste_text_for_pty(text: String) -> String {
    prepare_paste_text_for_pty_platform(text)
}

pub(crate) fn plugin_runtime_path(path: &std::path::Path) -> std::path::PathBuf {
    plugin_runtime_path_platform(path)
}

pub(crate) fn normalize_cwd_for_launch(path: &std::path::Path) -> std::path::PathBuf {
    normalize_cwd_for_launch_platform(path)
}

#[cfg(not(windows))]
pub(crate) fn normalize_pi_settings_shell_path(path: &std::path::Path) -> std::path::PathBuf {
    path.to_path_buf()
}

#[cfg(not(windows))]
pub(crate) fn path_cannot_exist(_error: &std::io::Error) -> bool {
    false
}

#[cfg(not(windows))]
pub(crate) fn pi_settings_file_url_path(
    host: Option<&str>,
    path: String,
) -> Option<std::path::PathBuf> {
    // The WHATWG parser has already normalized localhost to an empty host.
    host.is_none().then(|| std::path::PathBuf::from(path))
}

#[cfg(not(windows))]
fn normalize_cwd_for_launch_platform(path: &std::path::Path) -> std::path::PathBuf {
    path.to_path_buf()
}

#[cfg(not(windows))]
fn plugin_runtime_path_platform(path: &std::path::Path) -> std::path::PathBuf {
    path.to_path_buf()
}

#[cfg(not(windows))]
fn prepare_paste_text_for_pty_platform(text: String) -> String {
    text
}

#[cfg(not(windows))]
pub(crate) fn terminal_title_for_presentation(title: &str) -> &str {
    title
}

#[cfg(not(windows))]
fn apply_pane_runtime_marker_platform(_command: &mut portable_pty::CommandBuilder) {}

pub(crate) fn configure_background_command(command: &mut std::process::Command) {
    configure_background_command_platform(command);
}

#[cfg(unix)]
#[path = "git_job_unix.rs"]
pub(crate) mod git_job;

#[cfg(not(unix))]
pub(crate) mod git_job {
    pub(crate) fn configure(_: &mut std::process::Command) {}

    pub(crate) fn kill(child: &mut std::process::Child) {
        let _ = child.kill();
    }

    pub(crate) fn executable(_: &std::fs::Metadata) -> bool {
        false
    }

    pub(crate) fn drive_root(_: &std::path::Path) -> std::io::Result<bool> {
        Ok(true)
    }

    /// No ownership check exists here, so no checkout counts as owned.
    pub(crate) fn owns_paths(_: &[&std::path::Path]) -> std::io::Result<bool> {
        Ok(false)
    }
}

#[cfg(not(windows))]
fn configure_background_command_platform(_command: &mut std::process::Command) {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlatformCapabilities {
    pub(crate) live_handoff: bool,
    pub(crate) direct_terminal_attach: bool,
    pub(crate) preserve_legacy_doubled_escape_input: bool,
}

pub(crate) const fn capabilities() -> PlatformCapabilities {
    PlatformCapabilities {
        live_handoff: cfg!(unix),
        direct_terminal_attach: cfg!(unix),
        preserve_legacy_doubled_escape_input: cfg!(target_os = "macos"),
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PtyLimitStatus {
    pub(crate) in_use: Option<u64>,
    pub(crate) max: Option<u64>,
    pub(crate) tuning_target: &'static str,
}

#[cfg(unix)]
impl PtyLimitStatus {
    pub(crate) fn format_exhausted_message(self, os_error: &std::io::Error) -> String {
        let summary = match (self.in_use, self.max) {
            (Some(in_use), Some(max)) if in_use < max => format!(
                "no pseudo-terminals left: {in_use} of {max} in use system-wide, so a lower limit applies here; close panes or raise the devpts mount's max"
            ),
            (Some(in_use), Some(max)) => format!(
                "no pseudo-terminals left: {in_use} of {max} in use; close panes or raise {}",
                self.tuning_target
            ),
            (None, Some(max)) => format!(
                "no pseudo-terminals left: limit is {max}; close panes or raise {}",
                self.tuning_target
            ),
            (Some(in_use), None) => format!(
                "no pseudo-terminals left: {in_use} in use; close panes or raise {}",
                self.tuning_target
            ),
            (None, None) => format!(
                "no pseudo-terminals left; close panes or raise {}",
                self.tuning_target
            ),
        };
        format!("{summary} ({os_error})")
    }
}

#[cfg(unix)]
pub(crate) fn is_pty_limit_error(err: &std::io::Error) -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::is_pty_limit_error(err)
    }
    #[cfg(target_os = "linux")]
    {
        linux::is_pty_limit_error(err)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = err;
        false
    }
}

#[cfg(unix)]
pub(crate) fn pty_limit_status() -> Option<PtyLimitStatus> {
    #[cfg(target_os = "macos")]
    {
        Some(macos::pty_limit_status())
    }
    #[cfg(target_os = "linux")]
    {
        Some(linux::pty_limit_status())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

#[cfg(unix)]
pub(crate) fn format_openpty_error(err: &std::io::Error) -> std::io::Error {
    if is_pty_limit_error(err) {
        if let Some(status) = pty_limit_status() {
            return std::io::Error::new(err.kind(), status.format_exhausted_message(err));
        }
    }
    std::io::Error::new(err.kind(), format!("failed to openpty: {err:?}"))
}

#[cfg(all(unix, test))]
pub(crate) fn pty_limit_sample_error_for_test() -> Option<std::io::Error> {
    #[cfg(target_os = "macos")]
    {
        macos::pty_limit_sample_error_for_test()
    }
    #[cfg(target_os = "linux")]
    {
        linux::pty_limit_sample_error_for_test()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// The byte the host terminal sends for Backspace according to the tty's erase
/// setting (e.g. `^H` for MobaXterm and PuTTY-style terminals), when known.
pub(crate) fn terminal_erase_byte() -> Option<u8> {
    #[cfg(unix)]
    return unix_common::terminal_erase_byte();
    #[cfg(not(unix))]
    None
}

/// Error kind marker for a terminal that momentarily has no usable grid.
///
/// A window drag can sample a zero-sized grid before the terminal settles, so
/// this is distinct from a real terminal failure. Startup still rejects it; the
/// resize watcher treats it as a transient sample instead of a dead terminal.
#[derive(Debug)]
pub(crate) struct ZeroSizedGridError;

impl std::fmt::Display for ZeroSizedGridError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("terminal reported a zero-sized grid")
    }
}

impl std::error::Error for ZeroSizedGridError {}

pub(crate) fn zero_sized_terminal_grid_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, ZeroSizedGridError)
}

/// Whether an error only means the terminal has no usable size yet, so a
/// resizing terminal should keep its last known geometry instead of detaching.
pub(crate) fn is_transient_terminal_grid_error(err: &std::io::Error) -> bool {
    err.get_ref()
        .is_some_and(|inner| inner.is::<ZeroSizedGridError>())
}

pub(crate) fn terminal_grid_size() -> std::io::Result<(u16, u16)> {
    #[cfg(unix)]
    let (cols, rows) = unix_common::read_terminal_grid_size()?;
    #[cfg(windows)]
    let (cols, rows) = windows::read_terminal_grid_size()?;
    #[cfg(not(any(unix, windows)))]
    let (cols, rows) = fallback::read_terminal_grid_size()?;

    if cols == 0 || rows == 0 {
        return Err(zero_sized_terminal_grid_error());
    }
    Ok((cols, rows))
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn launch_server_daemon_command(command: &mut std::process::Command) -> std::io::Result<u32> {
    command.spawn().map(|child| child.id())
}

/// Starts the daemon through launchd, so quitting the terminal app that
/// started it does not take the server down (herdr#4920). Over SSH, or when
/// launchd cannot carry the command exactly, it spawns a detached child.
/// Returns the child's pid, or 0 when launchd started it.
#[cfg(target_os = "macos")]
pub fn launch_server_daemon_command(command: &mut std::process::Command) -> std::io::Result<u32> {
    match macos::spawn_launchd_job(command) {
        Ok(_label) => Ok(0),
        Err(err) => {
            tracing::info!(%err, "starting the server directly instead of through launchd");
            command.spawn().map(|child| child.id())
        }
    }
}

/// First step of a server process; see `launch_server_daemon_command`.
/// Returns a warning to log once logging is initialized.
#[cfg(target_os = "macos")]
pub(crate) fn leave_launcher_job() -> Option<String> {
    macos::leave_launchd_job()
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn leave_launcher_job() -> Option<String> {
    None
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn prepare_server_process(_handoff_import: bool) -> std::io::Result<bool> {
    Ok(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExecutableFileIdentity {
    volume: u64,
    file: u64,
}

impl ExecutableFileIdentity {
    const fn new(volume: u64, file: u64) -> Self {
        Self { volume, file }
    }
}

pub(crate) fn executable_file_identity(
    path: &std::path::Path,
) -> std::io::Result<ExecutableFileIdentity> {
    executable_file_identity_platform(path)
}

/// File status change time in nanoseconds from the platform's epoch.
/// Unlike modification time, ordinary file timestamp setters cannot restore it.
pub(crate) fn file_change_time(path: &std::path::Path) -> std::io::Result<i128> {
    file_change_time_platform(path)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn detach_server_daemon_command(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;

    #[cfg(target_os = "macos")]
    macos::configure_server_daemon_context(command);

    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn current_process_is_detached_server_daemon() -> bool {
    unsafe { libc::getsid(0) == libc::getpid() }
}

/// Raised by the SIGWINCH handler, consumed by the host resize watcher.
#[cfg(unix)]
static TERMINAL_RESIZE_SIGNALLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn record_terminal_resize_signal(_signal: libc::c_int) {
    TERMINAL_RESIZE_SIGNALLED.store(true, std::sync::atomic::Ordering::Release);
}

/// Records SIGWINCH events that size polling can miss.
#[cfg(unix)]
pub(crate) fn watch_terminal_resize_signal() {
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction =
        record_terminal_resize_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // Keep blocking stdin and socket reads from failing with EINTR.
    action.sa_flags = libc::SA_RESTART;
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGWINCH, &action, std::ptr::null_mut());
    }
}

#[cfg(not(unix))]
pub(crate) fn watch_terminal_resize_signal() {}

/// Returns whether a terminal size change was signalled since the last call.
#[cfg(unix)]
pub(crate) fn take_terminal_resize_signal() -> bool {
    TERMINAL_RESIZE_SIGNALLED.swap(false, std::sync::atomic::Ordering::AcqRel)
}

/// Windows relies on size polling.
#[cfg(not(unix))]
pub(crate) fn take_terminal_resize_signal() -> bool {
    false
}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardCommand {
    pub program: &'static str,
    pub args: &'static [&'static str],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardImage {
    pub bytes: Vec<u8>,
    pub extension: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LimitedRead {
    Empty,
    Complete(Vec<u8>),
    Oversized,
}

pub(crate) fn read_limited_reader(
    mut reader: impl std::io::Read,
    max_bytes: usize,
) -> std::io::Result<LimitedRead> {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 8192];

    while bytes.len() < max_bytes {
        let remaining = max_bytes - bytes.len();
        let read_len = remaining.min(buffer.len());
        let bytes_read = match reader.read(&mut buffer[..read_len]) {
            Ok(bytes_read) => bytes_read,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if bytes_read == 0 {
            return if bytes.is_empty() {
                Ok(LimitedRead::Empty)
            } else {
                Ok(LimitedRead::Complete(bytes))
            };
        }
        bytes.extend_from_slice(&buffer[..bytes_read]);
    }

    let mut sentinel = [0_u8; 1];
    loop {
        return match reader.read(&mut sentinel) {
            Ok(0) if bytes.is_empty() => Ok(LimitedRead::Empty),
            Ok(0) => Ok(LimitedRead::Complete(bytes)),
            Ok(_) => Ok(LimitedRead::Oversized),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => Err(err),
        };
    }
}

/// Bytes still writable by this user on the volume holding `path`, which
/// must already exist. Used to refuse an upload before its first byte
/// rather than after filling the volume it lands on.
#[cfg(unix)]
// The block-count and block-size fields are 32 bits wide on some Unixes and
// 64 on others, so the widening casts below are load-bearing on one target
// and redundant on the next.
#[allow(clippy::unnecessary_cast)]
pub(crate) fn available_bytes_on_volume(path: &std::path::Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;

    let raw = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path contains an interior NUL byte",
        )
    })?;
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(raw.as_ptr(), &mut stats) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // Block counts are expressed in fragments; f_bsize is the documented
    // stand-in when a filesystem reports no fragment size.
    let block_bytes = if stats.f_frsize > 0 {
        stats.f_frsize as u64
    } else {
        stats.f_bsize as u64
    };
    Ok((stats.f_bavail as u64).saturating_mul(block_bytes))
}

#[cfg(windows)]
pub(crate) fn available_bytes_on_volume(path: &std::path::Path) -> std::io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path contains an interior NUL byte",
        ));
    }
    wide.push(0);

    let mut available: u64 = 0;
    let queried = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if queried == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn available_bytes_on_volume(_path: &std::path::Path) -> std::io::Result<u64> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "this platform reports no free-space figure",
    ))
}

#[derive(Debug, Clone)]
pub(crate) struct RemoteSshConfigPaths {
    pub(crate) user_config: Option<std::path::PathBuf>,
    pub(crate) system_config: Option<std::path::PathBuf>,
    pub(crate) multiplexing: bool,
}

pub(crate) const REMOTE_BRIDGE_IDLE_TIMEOUT_SUPPORTED: bool =
    cfg!(any(target_os = "linux", target_os = "macos"));

#[cfg(unix)]
mod remote_bridge;
#[cfg(all(test, unix))]
mod remote_bridge_tests;
#[cfg(unix)]
mod unix_common;
/// Other Unix platforms keep their existing input admission policy.
/// Their _PC_MAX_CANON values need not describe the actual queue capacity.
#[cfg(all(unix, not(target_os = "macos")))]
#[derive(Clone, Default)]
pub(crate) struct PtyInputGuard;

#[cfg(all(unix, not(target_os = "macos")))]
impl PtyInputGuard {
    pub(crate) fn new(_master: &std::sync::Arc<std::fs::File>) -> Self {
        Self
    }

    pub(crate) fn validate(&self, _bytes: &[u8]) -> std::io::Result<()> {
        Ok(())
    }
}
#[cfg(unix)]
pub(crate) mod unix_image_files;
#[cfg(unix)]
pub(crate) use unix_common::{
    begin_cli_output, defer_server_stop_signals, end_cli_output, forward_remote_bridge_stdio,
    ignore_server_hangup, local_stream_peer_description, spawn_server_signal_monitor,
    suspend_inclusive_time, take_deferred_server_stop, wait_tcp_writable,
    watch_deferred_server_stop, ChildPipe, RemoteBridgeWake,
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) use unix_common::shell_command;

mod client_state;
pub(crate) use client_state::{create_private_state_file, replace_file, sync_parent_directory};

#[cfg(not(unix))]
pub(crate) fn begin_cli_output() {}

#[cfg(not(unix))]
pub(crate) fn end_cli_output() {}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::*;

#[cfg(not(windows))]
pub(crate) use process_cwd as pane_process_cwd;

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod fallback;
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub use fallback::*;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn available_pane_shell_from_job(child_pid: u32, job: ForegroundJob) -> Option<String> {
    if job.process_group_id != child_pid
        || job.processes.iter().any(|process| process.pid != child_pid)
    {
        return None;
    }
    job.processes
        .into_iter()
        .find(|process| process.pid == child_pid)
        .map(|process| process.name)
        .filter(|name| is_pane_shell_process_name(name))
}

fn normalized_process_name(name: &str) -> String {
    name.rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .trim_start_matches('-')
        .trim_end_matches(".exe")
        .to_ascii_lowercase()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn is_powershell_process_name(name: &str) -> bool {
    matches!(
        normalized_process_name(name).as_str(),
        "pwsh" | "powershell"
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn interactive_unix_shell_command(
    argv: &[String],
    shell_name: &str,
    quote_posix_arg: fn(&str) -> String,
) -> Option<String> {
    let quote = if is_powershell_process_name(shell_name) {
        quote_powershell_arg
    } else {
        quote_posix_arg
    };
    let mut parts = argv.iter();
    let mut command = quote(parts.next()?);
    for part in parts {
        command.push(' ');
        command.push_str(&quote(part));
    }
    Some(command)
}

pub(crate) fn quote_powershell_arg(value: &str) -> String {
    if !value.is_empty()
        && !value.starts_with('-')
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'_' | b'-' | b'.' | b'/' | b':' | b'+' | b'=')
        })
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "''"))
}

pub(crate) fn quote_windows_command_line_arg(value: &str) -> String {
    if !value.is_empty()
        && !value
            .chars()
            .any(|ch| matches!(ch, ' ' | '\t' | '\n' | '\x0b' | '"'))
    {
        return value.to_string();
    }

    let mut quoted = String::from("\"");
    let mut backslashes = 0;
    for ch in value.chars() {
        if ch == '\\' {
            backslashes += 1;
            continue;
        }
        if ch == '"' {
            quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
        } else {
            quoted.push_str(&"\\".repeat(backslashes));
        }
        backslashes = 0;
        quoted.push(ch);
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}

pub(crate) fn is_pane_shell_process_name(name: &str) -> bool {
    let normalized = normalized_process_name(name);
    matches!(
        normalized.as_str(),
        "sh" | "bash"
            | "dash"
            | "zsh"
            | "fish"
            | "ksh"
            | "mksh"
            | "csh"
            | "tcsh"
            | "elvish"
            | "xonsh"
            | "nu"
            | "pwsh"
            | "powershell"
            | "cmd"
    )
}

/// Cwd of the pane's effective shell: the direct child, or the nested
/// shell the user is actually driving. A `cd` typed in a nested shell
/// never moves the direct child, so probing only `child_pid` would serve
/// the spawn directory forever. The driven shell is found on the
/// foreground ancestry — the ppid chain from the PTY's foreground
/// process-group leader up to the child — never by scanning the process
/// table: background jobs and an agent's own tool shells sit outside
/// that chain, and the bounded climb stays cheap on hot paths (snapshot
/// assembly and label rendering call this per pane).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn pane_shell_cwd(
    child_pid: u32,
    foreground_process_group: Option<u32>,
) -> Option<std::path::PathBuf> {
    if child_pid == 0 {
        return process_cwd(child_pid);
    }
    // A pane whose direct child is not a shell (an agent launched as the
    // pane command) keeps plain child probing — its tool shells must not
    // be mistaken for a user-driven shell.
    let Some((_, child_name)) = process_parent_and_name(child_pid) else {
        return process_cwd(child_pid);
    };
    if !is_pane_shell_process_name(&child_name) {
        return process_cwd(child_pid);
    }
    let Some(mut current) = foreground_process_group.and_then(live_foreground_group_member) else {
        return process_cwd(child_pid);
    };
    for _ in 0..MAX_FOREGROUND_ANCESTRY {
        if current == child_pid {
            break;
        }
        let Some((ppid, name)) = process_parent_and_name(current) else {
            break;
        };
        if is_pane_shell_process_name(&name) {
            // First shell met climbing from the foreground is the one the
            // user is driving.
            if let Some(cwd) = process_cwd(current) {
                return Some(cwd);
            }
            break;
        }
        if ppid <= 1 {
            break;
        }
        current = ppid;
    }
    process_cwd(child_pid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn pane_shell_cwd(
    child_pid: u32,
    _foreground_process_group: Option<u32>,
) -> Option<std::path::PathBuf> {
    pane_process_cwd(child_pid)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_FOREGROUND_ANCESTRY: usize = 16;

/// Where a process sits: its controlling terminal and its parent chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessPlacement {
    /// Controlling terminal device; `None` when the process has none.
    pub tty: Option<u64>,
    /// The process, then each parent up to init; `None` when a link in the
    /// chain could not be read (a parent exited mid-climb, say).
    pub ancestry: Option<Vec<u32>>,
    /// The nearest process in `ancestry` that is an agent's shared daemon
    /// (codex's app-server), if any. A daemon serves every pane its clients
    /// run in, but carries the environment of the one pane that started it,
    /// so whatever runs under it cannot be placed in a pane by its parents.
    pub shared_daemon: Option<u32>,
}

/// An agent process that serves sessions for clients in any pane: codex's
/// app-server (`codex app-server …`, the managed daemon and its
/// `pid-update-loop` keeper alike). An app-server embedded in a TUI runs in
/// the TUI's own process and never shows up as a separate process.
#[cfg(unix)]
pub fn is_shared_agent_daemon_argv(argv: &[String]) -> bool {
    let Some(program) = argv.first() else {
        return false;
    };
    let name = std::path::Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program);
    name.starts_with("codex") && argv.iter().skip(1).any(|arg| arg == "app-server")
}

/// Placement of a live process, or `None` when it cannot be read.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn process_placement(pid: u32) -> Option<ProcessPlacement> {
    let (parent, tty) = process_parent_and_tty(pid)?;
    let ancestry = process_ancestry(pid, parent);
    let shared_daemon = ancestry.as_ref().and_then(|chain| {
        chain.iter().copied().find(|&link| {
            link > 1 && process_argv(link).is_some_and(|argv| is_shared_agent_daemon_argv(&argv))
        })
    });
    Some(ProcessPlacement {
        tty,
        ancestry,
        shared_daemon,
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn process_ancestry(pid: u32, parent: u32) -> Option<Vec<u32>> {
    let mut chain = vec![pid];
    let mut current = parent;
    for _ in 0..MAX_PROCESS_ANCESTRY {
        chain.push(current);
        if current <= 1 {
            return Some(chain);
        }
        current = process_parent_and_tty(current)?.0;
    }
    None
}

/// Request placement requires positive descent and never borrows a tty from
/// an unrelated process. Keep the legacy placement reader independent.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn password_request_ancestry(pid: u32) -> Option<Vec<u32>> {
    let mut chain = Vec::new();
    let mut current = pid;
    for _ in 0..MAX_PROCESS_ANCESTRY {
        if current <= 1 || current == std::process::id() {
            return Some(chain);
        }
        if process_argv(current).is_some_and(|argv| is_shared_agent_daemon_argv(&argv)) {
            return None;
        }
        chain.push(current);
        current = password_request::parent(current)?;
    }
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_placement(_pid: u32) -> Option<ProcessPlacement> {
    None
}

/// Controlling terminal device of a live process (outer `None`: unreadable;
/// inner `None`: no controlling terminal).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn process_tty(pid: u32) -> Option<Option<u64>> {
    process_parent_and_tty(pid).map(|(_, tty)| tty)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_tty(_pid: u32) -> Option<Option<u64>> {
    None
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_PROCESS_ANCESTRY: usize = 64;

/// A process group outlives its leader (a pipeline whose first command
/// exited still holds the terminal), so the group id is not always a live
/// pid. Leader first — the cheap, common case — then any live member.
/// Member enumeration scans the machine, and a dead-leader pipeline can
/// hold the terminal for hours of repeated cwd calls, so the member that
/// answered is remembered per group and revalidated with one getpgid per
/// call — membership is checked, never trusted, so a died member costs
/// exactly one fresh enumeration. (A recycled pid landing in the same
/// group could fool the check; that coincidence only risks reading a
/// wrong cwd until the next call.)
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn live_foreground_group_member(foreground_process_group: u32) -> Option<u32> {
    if process_parent_and_name(foreground_process_group).is_some() {
        return Some(foreground_process_group);
    }
    let cache = dead_leader_member_cache();
    if let Ok(mut members) = cache.lock() {
        if let Some(&member) = members.get(&foreground_process_group) {
            let pgid = unsafe { libc::getpgid(member as libc::pid_t) };
            if pgid == foreground_process_group as libc::pid_t {
                return Some(member);
            }
            members.remove(&foreground_process_group);
        }
    }
    let found = process_group_member_pids(foreground_process_group)
        .into_iter()
        .find(|pid| process_parent_and_name(*pid).is_some());
    if let Ok(mut members) = cache.lock() {
        if members.len() > 64 {
            members.clear();
        }
        match found {
            Some(member) => {
                members.insert(foreground_process_group, member);
            }
            None => {
                members.remove(&foreground_process_group);
            }
        }
    }
    found
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn dead_leader_member_cache() -> &'static std::sync::Mutex<std::collections::HashMap<u32, u32>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<u32, u32>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_agent_hint(_pid: u32) -> Option<crate::detect::Agent> {
    None
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn parse_agent_env_hint(environ: &[u8]) -> Option<crate::detect::Agent> {
    for record in environ.split(|&byte| byte == 0) {
        let Some(value) = record.strip_prefix(b"HERDR_AGENT=") else {
            continue;
        };
        return crate::detect::parse_agent_label(std::str::from_utf8(value).ok()?);
    }
    None
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[derive(Debug)]
pub(crate) struct InputSourceRestore;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(crate) fn switch_to_ascii_input_source() -> Option<InputSourceRestore> {
    None
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(crate) fn pump_input_source_runloop() {}

/// Switches the host keyboard input source while prefix mode is active.
///
/// `App` drives this through a trait so the prefix-mode transitions can be
/// tested with a fake, without touching the real macOS APIs or leaking a
/// platform-specific restore type into `App`.
pub(crate) trait PrefixInputSource {
    /// Switch to an ASCII-capable input source for prefix commands. No-op if
    /// the current source is already ASCII-capable, the platform is
    /// unsupported, or the switch fails. Calling it again before `restore`
    /// keeps the source saved by the first call.
    fn switch_to_ascii(&mut self);

    /// Restore whatever `switch_to_ascii` saved. No-op if nothing was switched.
    fn restore(&mut self);
}

/// Production [`PrefixInputSource`] backed by the per-platform API.
#[derive(Default)]
pub(crate) struct RealPrefixInputSource {
    restore: Option<InputSourceRestore>,
}

impl PrefixInputSource for RealPrefixInputSource {
    fn switch_to_ascii(&mut self) {
        if self.restore.is_none() {
            // Drain pending input-source-change notifications so the read below is fresh (see
            // `pump_input_source_runloop`); a no-op on non-macOS.
            pump_input_source_runloop();
            self.restore = switch_to_ascii_input_source();
        }
    }

    fn restore(&mut self) {
        let _ = self.restore.take();
    }
}

#[cfg(all(test, any(unix, windows)))]
#[test]
fn child_exit_classification_only_checkpoints_interruptions() {
    for code in [0, 1, 130, 255, 0xC0000005] {
        let reason = classify_child_exit(&portable_pty::ExitStatus::with_exit_code(code));
        assert_eq!(reason, ChildExitReason::Exited, "exit code {code:#x}");
        assert!(!reason.requires_session_checkpoint());
    }
    #[cfg(windows)]
    let status = portable_pty::ExitStatus::with_exit_code(0xC000013A);
    #[cfg(not(windows))]
    let status = portable_pty::ExitStatus::with_signal("Terminated: 15");
    assert_eq!(classify_child_exit(&status), ChildExitReason::Interrupted);
    assert!(classify_child_exit(&status).requires_session_checkpoint());
    #[cfg(unix)]
    assert!(ChildExitReason::Handoff.requires_session_checkpoint());
    assert!(!ChildExitReason::WaitFailed.requires_session_checkpoint());
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn live_pane_process_group_rejects_processes_outside_the_pane_session() {
        use std::os::unix::process::CommandExt;

        let mut detached = std::process::Command::new("sleep");
        detached.arg("30");
        // SAFETY: setsid is async-signal-safe and touches only the child.
        unsafe {
            detached.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut detached = detached.spawn().expect("spawn detached");
        let token = process_start_token(detached.id()).expect("start token");
        let mut gone = std::process::Command::new("true").spawn().expect("spawn");
        let gone_pid = gone.id();
        gone.wait().expect("reap");

        assert_eq!(
            live_pane_process_group(std::process::id(), detached.id(), token),
            None,
            "a live process in another terminal session"
        );
        assert_eq!(
            live_pane_process_group(gone_pid, detached.id(), token),
            None,
            "a pane shell that is gone"
        );
        let _ = detached.kill();
        let _ = detached.wait();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn live_pane_process_group_follows_the_agent_process_not_its_job() {
        use std::os::unix::process::CommandExt;

        let shell_pid = std::process::id();
        let mut wrapper = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("spawn wrapper");
        let job = wrapper.id();
        let mut agent = std::process::Command::new("sleep")
            .arg("30")
            .process_group(job as i32)
            .spawn()
            .expect("spawn agent");
        let agent_pid = agent.id();
        let token = process_start_token(agent_pid).expect("agent start token");
        let wrapper_token = process_start_token(job).expect("wrapper start token");

        assert_eq!(
            live_pane_process_group(shell_pid, agent_pid, token),
            Some(job)
        );
        assert_eq!(
            live_pane_process_group(shell_pid, agent_pid, token + 1),
            None,
            "a reused pid has a different start token"
        );
        unsafe {
            libc::kill(agent_pid as libc::pid_t, libc::SIGSTOP);
        }
        assert_eq!(
            live_pane_process_group(shell_pid, agent_pid, token),
            Some(job)
        );

        unsafe {
            libc::kill(agent_pid as libc::pid_t, libc::SIGKILL);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while live_pane_process_group(shell_pid, agent_pid, token).is_some()
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            live_pane_process_group(shell_pid, agent_pid, token),
            None,
            "an unreaped agent must not count as alive while its wrapper lives"
        );
        assert_eq!(
            live_pane_process_group(shell_pid, job, wrapper_token),
            Some(job)
        );
        agent.wait().expect("reap agent");
        assert_eq!(live_pane_process_group(shell_pid, agent_pid, token), None);
        let _ = wrapper.kill();
        let _ = wrapper.wait();
    }

    #[test]
    fn terminal_resize_signal_is_recorded_once_per_delivery() {
        watch_terminal_resize_signal();
        assert!(!take_terminal_resize_signal());

        unsafe {
            libc::raise(libc::SIGWINCH);
        }

        assert!(take_terminal_resize_signal());
        assert!(!take_terminal_resize_signal());
    }

    #[test]
    fn pane_shell_process_names_reject_exec_replacement_programs() {
        for shell in ["bash", "-zsh", "/bin/fish", "pwsh", "powershell.exe"] {
            assert!(is_pane_shell_process_name(shell), "{shell}");
        }
        for program in ["vim", "nvim", "cargo", "test-runner", "opencode"] {
            assert!(!is_pane_shell_process_name(program), "{program}");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn unique_cd_target(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "herdr-pane-shell-cwd-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    // Fixtures run in their own process group and group-kill it on Drop,
    // so a panicking assertion cannot leak nested shells or sleeps
    // (nextest reports leaked descendants as leaky tests).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    struct Fixture {
        child: Option<std::process::Child>,
        pid: u32,
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    impl Fixture {
        fn pid(&self) -> u32 {
            self.pid
        }

        /// Reap the root process (the group leader) while keeping the
        /// group-kill on Drop — for tests that need a dead leader.
        fn reap_root(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.wait();
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    impl Drop for Fixture {
        fn drop(&mut self) {
            unsafe {
                libc::kill(-(self.pid as i32), libc::SIGKILL);
            }
            if let Some(mut child) = self.child.take() {
                let _ = child.wait();
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn spawn_fixture(program: &str, args: &[&str], cwd: Option<&std::path::Path>) -> Fixture {
        use std::os::unix::process::CommandExt as _;
        let mut cmd = std::process::Command::new(program);
        cmd.args(args).process_group(0);
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        let spawned = cmd.spawn().unwrap();
        let pid = spawned.id();
        Fixture {
            child: Some(spawned),
            pid,
        }
    }

    // Matcher-based on purpose: macOS /bin/sh reports kernel comm "bash",
    // so exact-name matching never finds it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn wait_for_descendant(parent: u32, matches: fn(&str) -> bool) -> Option<u32> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while std::time::Instant::now() < deadline {
            for pid in session_processes(parent) {
                if pid == parent {
                    continue;
                }
                if let Some((ppid, comm)) = process_parent_and_name(pid) {
                    if ppid == parent && matches(&comm) {
                        return Some(pid);
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        None
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn poll_pane_shell_cwd_until(
        pid: u32,
        foreground: Option<u32>,
        expect: &std::path::Path,
    ) -> Option<std::path::PathBuf> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let mut last = None;
        while std::time::Instant::now() < deadline {
            last = pane_shell_cwd(pid, foreground);
            if last.as_deref() == Some(expect) {
                return last;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        last
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn pane_shell_cwd_follows_a_cd_in_the_direct_child_shell() {
        let target = unique_cd_target("direct");
        let child = spawn_fixture(
            "/bin/sh",
            &["-c", &format!("cd \"{}\" && sleep 30; :", target.display())],
            None,
        );
        let seen = poll_pane_shell_cwd_until(child.pid(), Some(child.pid()), &target);
        drop(child);
        let _ = std::fs::remove_dir_all(&target);
        assert_eq!(seen.as_deref(), Some(target.as_path()));
    }

    // The shape behind stale pane cwds: the pane's direct child stays where
    // it spawned while the user cd's inside a nested shell launched from it
    // and then runs a program there. The foreground process is that
    // program; the driven shell is its parent.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn pane_shell_cwd_follows_a_cd_in_a_nested_shell() {
        let target = unique_cd_target("nested");
        let child = spawn_fixture(
            "/bin/sh",
            &[
                "-c",
                &format!("/bin/sh -c 'cd \"{}\" && sleep 30; :'; :", target.display()),
            ],
            None,
        );
        let inner = wait_for_descendant(child.pid(), is_pane_shell_process_name)
            .expect("nested shell appears");
        let foreground =
            wait_for_descendant(inner, |comm| comm == "sleep").expect("program appears");
        let seen = poll_pane_shell_cwd_until(child.pid(), Some(foreground), &target);
        drop(child);
        let _ = std::fs::remove_dir_all(&target);
        assert_eq!(seen.as_deref(), Some(target.as_path()));
    }

    // A pane whose direct child is not a shell (an agent launched as the
    // pane command) must keep plain child probing: the agent's own tool
    // shell working elsewhere is not a user-driven shell.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn pane_shell_cwd_ignores_tool_shells_under_a_non_shell_child() {
        let target = unique_cd_target("toolshell");
        let child = spawn_fixture(
            "/usr/bin/find",
            &[
                ".",
                "-maxdepth",
                "0",
                "-exec",
                "/bin/sh",
                "-c",
                &format!("cd \"{}\" && sleep 30; :", target.display()),
                ";",
            ],
            None,
        );
        let tool_shell = wait_for_descendant(child.pid(), is_pane_shell_process_name)
            .expect("tool shell appears");
        // Give the tool shell time to reach the target before asserting the
        // guard holds anyway.
        let _ = poll_pane_shell_cwd_until(tool_shell, Some(tool_shell), &target);
        let seen = pane_shell_cwd(child.pid(), Some(tool_shell));
        let direct = process_cwd(child.pid());
        drop(child);
        let _ = std::fs::remove_dir_all(&target);
        assert_ne!(seen.as_deref(), Some(target.as_path()));
        assert_eq!(seen, direct);
    }

    // A backgrounded shell job is not the driven shell: while the user sits
    // at the pane shell's prompt, a `(cd elsewhere; ...) &` child must not
    // hijack the served cwd.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn pane_shell_cwd_ignores_background_shell_jobs() {
        let home = unique_cd_target("bgjob-home");
        let target = unique_cd_target("bgjob-target");
        let child = spawn_fixture(
            "/bin/sh",
            &[
                "-c",
                &format!(
                    "/bin/sh -c 'cd \"{}\" && sleep 30; :' & sleep 30; :",
                    target.display()
                ),
            ],
            Some(&home),
        );
        let background = wait_for_descendant(child.pid(), is_pane_shell_process_name)
            .expect("background job appears");
        let _ = poll_pane_shell_cwd_until(background, Some(background), &target);
        let seen = pane_shell_cwd(child.pid(), Some(child.pid()));
        drop(child);
        let _ = std::fs::remove_dir_all(&target);
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(seen.as_deref(), Some(home.as_path()));
    }

    // A pipeline whose first command exited leaves a foreground group
    // whose leader pid is gone while members still hold the terminal.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn live_foreground_group_member_survives_a_dead_leader() {
        let mut fixture = spawn_fixture("/bin/sh", &["-c", "sleep 30 & :"], None);
        let leader = fixture.pid();
        fixture.reap_root();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while process_parent_and_name(leader).is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            process_parent_and_name(leader).is_none(),
            "group leader must be gone"
        );
        let member = live_foreground_group_member(leader).expect("a live member is found");
        assert_ne!(member, leader);
        assert_eq!(
            unsafe { libc::getpgid(member as libc::pid_t) },
            leader as libc::pid_t
        );
        // The remembered member is revalidated, never trusted: once it dies
        // the resolver must not serve it again.
        unsafe {
            libc::kill(member as libc::pid_t, libc::SIGKILL);
        }
        let gone = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while process_parent_and_name(member).is_some() && std::time::Instant::now() < gone {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            process_parent_and_name(member).is_none(),
            "member must be gone"
        );
        assert_ne!(live_foreground_group_member(leader), Some(member));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn process_placement_climbs_from_a_child_through_its_starter_to_init() {
        let fixture = spawn_fixture("/bin/sleep", &["30"], None);
        let placement = process_placement(fixture.pid()).expect("a live child is placed");

        let ancestry = placement.ancestry.expect("every parent is readable");
        assert_eq!(&ancestry[..2], &[fixture.pid(), std::process::id()]);
        assert!(*ancestry.last().unwrap() <= 1, "{ancestry:?}");
        assert_eq!(
            Some(placement.tty),
            process_tty(std::process::id()),
            "a child shares its starter's controlling terminal"
        );
    }

    #[test]
    fn codex_app_server_processes_are_shared_daemons() {
        let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        let bin = "/Users/u/.codex/packages/app-server-daemon/releases/0.167.0-aarch64-apple-darwin/bin/codex";
        assert!(is_shared_agent_daemon_argv(&argv(&[
            bin,
            "app-server",
            "daemon",
            "pid-update-loop"
        ])));
        assert!(is_shared_agent_daemon_argv(&argv(&[
            bin,
            "app-server",
            "--listen",
            "unix://",
            "--managed-daemon"
        ])));
        assert!(!is_shared_agent_daemon_argv(&argv(&[
            bin, "resume", "01a167f0"
        ])));
        assert!(!is_shared_agent_daemon_argv(&argv(&["codex"])));
        assert!(!is_shared_agent_daemon_argv(&argv(&[
            "/x/bin/codex-code-mode-host"
        ])));
        assert!(!is_shared_agent_daemon_argv(&argv(&[
            "/bin/sh",
            "-c",
            "echo app-server"
        ])));
        assert!(!is_shared_agent_daemon_argv(&[]));
    }

    /// A live process named codex with an app-server argument is found in a
    /// placement's parents; an ordinary child is not under one.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn process_placement_names_a_shared_daemon_among_the_parents() {
        let daemon = spawn_fixture(
            "/usr/bin/perl",
            &[
                "-e",
                "exec {'/bin/sh'} 'codex', '-c', 'sleep 30; :', 'app-server'",
            ],
            None,
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let child = loop {
            let child = process_group_member_pids(daemon.pid())
                .into_iter()
                .find(|&pid| pid != daemon.pid());
            if let Some(child) = child {
                break child;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the daemon's child never started"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        };

        let under = process_placement(child).expect("the daemon's child is placed");
        assert_eq!(under.shared_daemon, Some(daemon.pid()), "{under:?}");
        let plain = spawn_fixture("/bin/sleep", &["30"], None);
        let ordinary = process_placement(plain.pid()).expect("a live child is placed");
        assert_eq!(ordinary.shared_daemon, None, "{ordinary:?}");
    }

    /// A process left running by a parent that exited is adopted elsewhere,
    /// so its parents no longer lead back to the process that started it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn process_placement_of_an_orphan_no_longer_leads_to_its_starter() {
        let mut fixture = spawn_fixture("/bin/sh", &["-c", "sleep 30 & :"], None);
        let leader = fixture.pid();
        fixture.reap_root();
        let orphan = live_foreground_group_member(leader).expect("the background job survives");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while process_parent_and_tty(orphan).is_some_and(|(ppid, _)| ppid == leader)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }

        let ancestry = process_placement(orphan)
            .and_then(|placement| placement.ancestry)
            .expect("an adopted process is placed");
        assert_eq!(ancestry[0], orphan);
        assert!(!ancestry.contains(&leader), "{ancestry:?}");
        assert!(!ancestry.contains(&std::process::id()), "{ancestry:?}");
    }

    #[test]
    fn detached_custom_command_preserves_unix_login_shell_flag() {
        let cmd = detached_custom_command_process("echo hello");
        assert_eq!(cmd.get_program(), std::ffi::OsStr::new("/bin/sh"));
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [
                std::ffi::OsStr::new("-lc"),
                std::ffi::OsStr::new("echo hello")
            ]
        );
    }

    #[test]
    fn pane_custom_command_builder_preserves_unix_shell_flag() {
        let expected: Vec<std::ffi::OsString> =
            vec!["/bin/sh".into(), "-c".into(), "echo hello".into()];
        assert_eq!(
            pane_custom_command_pty_builder("echo hello").get_argv(),
            &expected
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn parse_agent_env_hint_accepts_known_agents() {
        assert_eq!(
            parse_agent_env_hint(b"PATH=/bin\0HERDR_AGENT=claude\0TERM=xterm\0"),
            Some(crate::detect::Agent::Claude)
        );
        assert_eq!(
            parse_agent_env_hint(b"HERDR_AGENT=codex"),
            Some(crate::detect::Agent::Codex)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn parse_agent_env_hint_ignores_missing_or_unknown_agents() {
        assert_eq!(parse_agent_env_hint(b"PATH=/bin\0TERM=xterm\0"), None);
        assert_eq!(parse_agent_env_hint(b"HERDR_AGENT=not-an-agent\0"), None);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn interactive_shell_command_quotes_for_posix_and_powershell() {
        let argv = vec![
            "pi".into(),
            String::new(),
            "two words".into(),
            "a'b".into(),
            "$HOME".into(),
            "semi;colon".into(),
            "@options".into(),
        ];
        assert_eq!(
            interactive_shell_command(&argv, "bash").as_deref(),
            Some("pi '' 'two words' 'a'\\''b' '$HOME' 'semi;colon' @options")
        );
        assert_eq!(
            interactive_shell_command(&argv, "pwsh").as_deref(),
            Some("pi '' 'two words' 'a''b' '$HOME' 'semi;colon' '@options'")
        );
    }

    #[test]
    fn read_limited_reader_returns_complete_data_under_limit() {
        let input = std::io::Cursor::new(b"image".to_vec());
        assert_eq!(
            read_limited_reader(input, 16).expect("limited read"),
            LimitedRead::Complete(b"image".to_vec())
        );
    }

    #[test]
    fn read_limited_reader_returns_empty_for_empty_input() {
        let input = std::io::Cursor::new(Vec::<u8>::new());
        assert_eq!(
            read_limited_reader(input, 16).expect("limited read"),
            LimitedRead::Empty
        );
    }

    #[test]
    fn read_limited_reader_accepts_data_exactly_at_limit() {
        let input = std::io::Cursor::new(b"four".to_vec());
        assert_eq!(
            read_limited_reader(input, 4).expect("limited read"),
            LimitedRead::Complete(b"four".to_vec())
        );
    }

    #[test]
    fn read_limited_reader_rejects_data_over_limit() {
        let input = std::io::Cursor::new(b"oversized".to_vec());
        assert_eq!(
            read_limited_reader(input, 4).expect("limited read"),
            LimitedRead::Oversized
        );
    }

    #[test]
    fn read_limited_reader_retries_interrupted_reads() {
        struct InterruptedOnce {
            interrupted: bool,
            inner: std::io::Cursor<Vec<u8>>,
        }

        impl std::io::Read for InterruptedOnce {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                self.inner.read(buffer)
            }
        }

        let input = InterruptedOnce {
            interrupted: false,
            inner: std::io::Cursor::new(b"image".to_vec()),
        };
        assert_eq!(
            read_limited_reader(input, 16).expect("limited read"),
            LimitedRead::Complete(b"image".to_vec())
        );
    }

    #[test]
    fn pty_limit_status_formats_with_both_numbers_at_limit() {
        let os_err = std::io::Error::from_raw_os_error(libc::ENXIO);
        let status = PtyLimitStatus {
            in_use: Some(511),
            max: Some(511),
            tuning_target: "kern.tty.ptmx_max",
        };
        assert_eq!(
            status.format_exhausted_message(&os_err),
            format!(
                "no pseudo-terminals left: 511 of 511 in use; close panes or raise kern.tty.ptmx_max ({os_err})"
            )
        );
    }

    #[test]
    fn pty_limit_status_formats_with_in_use_below_limit() {
        let os_err = std::io::Error::from_raw_os_error(libc::ENOSPC);
        let status = PtyLimitStatus {
            in_use: Some(12),
            max: Some(4096),
            tuning_target: "/proc/sys/kernel/pty/max",
        };
        assert_eq!(
            status.format_exhausted_message(&os_err),
            format!(
                "no pseudo-terminals left: 12 of 4096 in use system-wide, so a lower limit applies here; close panes or raise the devpts mount's max ({os_err})"
            )
        );
    }

    #[test]
    fn pty_limit_status_omits_unreadable_numbers() {
        let os_err = std::io::Error::from_raw_os_error(libc::ENXIO);
        let only_max = PtyLimitStatus {
            in_use: None,
            max: Some(511),
            tuning_target: "kern.tty.ptmx_max",
        };
        assert_eq!(
            only_max.format_exhausted_message(&os_err),
            format!(
                "no pseudo-terminals left: limit is 511; close panes or raise kern.tty.ptmx_max ({os_err})"
            )
        );

        let only_in_use = PtyLimitStatus {
            in_use: Some(4096),
            max: None,
            tuning_target: "/proc/sys/kernel/pty/max",
        };
        assert_eq!(
            only_in_use.format_exhausted_message(&os_err),
            format!(
                "no pseudo-terminals left: 4096 in use; close panes or raise /proc/sys/kernel/pty/max ({os_err})"
            )
        );

        let neither = PtyLimitStatus {
            in_use: None,
            max: None,
            tuning_target: "kern.tty.ptmx_max",
        };
        assert_eq!(
            neither.format_exhausted_message(&os_err),
            format!("no pseudo-terminals left; close panes or raise kern.tty.ptmx_max ({os_err})")
        );
    }

    #[test]
    fn format_openpty_error_keeps_non_limit_os_errors_unchanged() {
        let err = std::io::Error::from_raw_os_error(libc::EACCES);
        let formatted = format_openpty_error(&err);
        assert_eq!(formatted.to_string(), format!("failed to openpty: {err:?}"));

        let fd_limit = std::io::Error::from_raw_os_error(libc::EMFILE);
        let formatted_fd = format_openpty_error(&fd_limit);
        assert_eq!(
            formatted_fd.to_string(),
            format!("failed to openpty: {fd_limit:?}")
        );
    }
}

#[cfg(not(unix))]
pub(crate) fn shared_ssh_control_path(
    _namespace: &std::path::Path,
    _target: &str,
) -> std::io::Result<std::path::PathBuf> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "interactive SSH recovery requires Unix OpenSSH multiplexing",
    ))
}
