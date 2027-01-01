//! Process and descriptor operations for a command that receives password values.

use super::ChildPipe;
use crate::password_request::{Password, SecretBytes};
use std::{
    ffi::{CStr, CString, OsString},
    fs::File,
    io::{self, IsTerminal as _, Write as _},
    os::{
        fd::{AsRawFd, OwnedFd, RawFd},
        unix::{
            ffi::OsStrExt as _,
            process::{CommandExt as _, ExitStatusExt as _},
        },
    },
    path::Path,
    process::{Child, Command, Stdio},
    ptr,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

#[cfg(target_os = "linux")]
unsafe extern "C" {
    static mut environ: *mut *mut libc::c_char;
}

pub(crate) fn is_executable(path: &Path) -> io::Result<()> {
    if !path.metadata()?.is_file() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: path is a valid C string.
    if unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

struct Exec {
    path: CString,
    _args: Vec<CString>,
    _env: Vec<SecretBytes>,
    argv: Vec<*const libc::c_char>,
    shell_argv: Vec<*const libc::c_char>,
    envp: Vec<*const libc::c_char>,
}

// SAFETY: The vectors point into owned allocations whose addresses stay stable
// when Exec moves. The allocation contents and pointers are immutable until drop.
unsafe impl Send for Exec {}
unsafe impl Sync for Exec {}

impl Exec {
    fn new(path: &Path, argv: &[OsString], values: &[(Vec<String>, Password)]) -> io::Result<Self> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        let args = argv
            .iter()
            .map(|arg| CString::new(arg.as_bytes()))
            .collect::<Result<Vec<_>, _>>()?;
        if args.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }

        let mut environment = inherited_environment(values)?;
        for (names, value) in values {
            for name in names {
                environment.push(env_entry(name.as_bytes(), value.bytes())?);
            }
        }
        let argv: Vec<_> = args
            .iter()
            .map(|arg| arg.as_ptr())
            .chain([ptr::null()])
            .collect();
        let shell_argv = [c"/bin/sh".as_ptr(), path.as_ptr()]
            .into_iter()
            .chain(argv[1..].iter().copied())
            .collect();
        let envp = environment
            .iter()
            .map(|entry| entry.bytes().as_ptr().cast())
            .chain([ptr::null()])
            .collect();
        Ok(Self {
            path,
            _args: args,
            _env: environment,
            argv,
            shell_argv,
            envp,
        })
    }

    fn start(&self) -> io::Result<()> {
        // SAFETY: pre_exec runs in the child. Both calls are async-signal-safe,
        // and Exec owns the dynamic strings in the NUL-terminated arrays.
        unsafe {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            libc::execve(self.path.as_ptr(), self.argv.as_ptr(), self.envp.as_ptr());
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ENOEXEC) {
                return Err(error);
            }
            // As with execvp, an executable without a recognized format is
            // passed to the shell with its path and the remaining arguments.
            libc::execve(
                c"/bin/sh".as_ptr(),
                self.shell_argv.as_ptr(),
                self.envp.as_ptr(),
            );
        }
        Err(io::Error::last_os_error())
    }
}

fn inherited_environment(values: &[(Vec<String>, Password)]) -> io::Result<Vec<SecretBytes>> {
    let mut entries = Vec::new();
    // SAFETY: The standalone command reads the C environment before spawning
    // its program. It has no concurrent environment writers. Each entry and
    // the array are NUL-terminated by the process environment.
    unsafe {
        #[cfg(target_os = "macos")]
        let mut cursor = *libc::_NSGetEnviron();
        #[cfg(target_os = "linux")]
        let mut cursor = environ;
        while !cursor.is_null() && !(*cursor).is_null() {
            let entry = CStr::from_ptr(*cursor);
            let overridden = values.iter().flat_map(|(names, _)| names).any(|name| {
                entry
                    .to_bytes()
                    .strip_prefix(name.as_bytes())
                    .is_some_and(|rest| rest.starts_with(b"="))
            });
            if !overridden {
                let raw = entry.to_bytes_with_nul();
                let mut copy = SecretBytes::with_capacity(raw.len());
                copy.write_all(raw)?;
                entries.push(copy);
            }
            cursor = cursor.add(1);
        }
    }
    Ok(entries)
}

fn env_entry(name: &[u8], value: &[u8]) -> io::Result<SecretBytes> {
    if name.is_empty() || name.contains(&b'=') || name.contains(&0) || value.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut entry = SecretBytes::with_capacity(name.len() + value.len() + 2);
    entry.write_all(name)?;
    entry.write_all(b"=")?;
    entry.write_all(value)?;
    entry.write_all(b"\0")?;
    Ok(entry)
}

pub(crate) struct Session {
    child: Child,
    signals: Signals,
    reaped: bool,
    bounded_cleanup: bool,
}

pub(crate) enum Input {
    /// Inherit redirected stdin and give a program started at a terminal EOF.
    Caller,
    // Available to callers starting a tool with no input from the terminal.
    #[allow(dead_code)]
    Null,
    /// Give the program a private input pipe.
    Pipe,
}

impl Session {
    pub(crate) fn spawn(
        path: &Path,
        argv: &[OsString],
        cwd: &Path,
        values: &[(Vec<String>, Password)],
        input: Input,
    ) -> io::Result<(Self, [File; 2], Option<ChildPipe>)> {
        let exec = Exec::new(path, argv, values)?;
        let signals = Signals::install()?;
        // Keep credentials out of Command, which keeps its own unwiped
        // environment copies. It still sets up the standard descriptors,
        // working directory and exec error reporting.
        let mut command = Command::new(path);
        command
            .current_dir(cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match input {
            Input::Caller if !io::stdin().is_terminal() => {}
            Input::Caller | Input::Null => {
                command.stdin(Stdio::null());
            }
            Input::Pipe => {
                command.stdin(Stdio::piped());
            }
        }
        // SAFETY: Exec::start only executes async-signal-safe calls in the child.
        unsafe { command.pre_exec(move || exec.start()) };
        let child = command.spawn()?;
        drop(command);
        let mut session = Self {
            child,
            signals,
            reaped: false,
            bounded_cleanup: false,
        };
        let stdout = session
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing child stdout"))?;
        let stderr = session
            .child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("missing child stderr"))?;
        let input = session
            .child
            .stdin
            .take()
            .map(ChildPipe::new_writer)
            .transpose()?;
        Ok((
            session,
            [
                File::from(OwnedFd::from(stdout)),
                File::from(OwnedFd::from(stderr)),
            ],
            input,
        ))
    }

    pub(crate) fn forward_signals(&self) {
        if !self.reaped {
            self.signals.forward(self.child.id() as libc::pid_t);
        }
    }

    pub(crate) fn pending_stop_signal(&self) -> Option<i32> {
        let pending = PENDING_SIGNALS.load(Ordering::Relaxed);
        SIGNALS
            .into_iter()
            .find(|signal| pending & (1 << signal) != 0)
    }

    pub(crate) fn terminate_group(&mut self) -> io::Result<()> {
        self.bounded_cleanup = true;
        self.signal_group(libc::SIGTERM)
    }

    pub(crate) fn kill_group(&self) -> io::Result<()> {
        self.signal_group(libc::SIGKILL)
    }

    fn signal_group(&self, signal: libc::c_int) -> io::Result<()> {
        if self.reaped {
            return Ok(());
        }
        // SAFETY: The unreaped child still owns this group ID.
        if unsafe { libc::kill(-(self.child.id() as libc::pid_t), signal) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        if error.raw_os_error() == Some(libc::EPERM)
            && self.exited().is_ok_and(|exited| exited)
            && group_has_no_live_members(self.child.id())
        {
            // Darwin reports EPERM when the group contains only zombies.
            return Ok(());
        }
        Err(error)
    }

    pub(crate) fn exited(&self) -> io::Result<bool> {
        loop {
            // SAFETY: Zero is a valid initial siginfo_t. waitid writes the
            // result for our child and WNOWAIT keeps its PID reserved.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    self.child.id() as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if result == 0 {
                // SAFETY: For an exit notification si_pid is populated. With
                // no notification it is zero (we initialized the structure).
                return Ok(unsafe { info.si_pid() } != 0);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    pub(crate) fn wait(&mut self) -> io::Result<i32> {
        let status = self.child.wait()?;
        self.reaped = true;
        Ok(status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
    }
}

#[cfg(target_os = "macos")]
fn group_has_no_live_members(leader: u32) -> bool {
    // The leader created this session. A live member that we cannot place
    // in another group is enough to preserve the original signal error.
    super::macos::live_session_members(leader).is_ok_and(|members| {
        members.into_iter().all(|pid| {
            // SAFETY: getpgid only looks up the given PID.
            let group = unsafe { libc::getpgid(pid as libc::pid_t) };
            group > 0 && group as u32 != leader
        })
    })
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.reaped {
            let killed = self.kill_group().is_ok();
            if self.bounded_cleanup || !killed {
                let _ = self.child.try_wait();
            } else {
                let _ = self.child.wait();
            }
        }
    }
}

const SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
static PENDING_SIGNALS: AtomicU32 = AtomicU32::new(0);

extern "C" fn record_signal(signal: libc::c_int) {
    PENDING_SIGNALS.fetch_or(1 << signal, Ordering::Relaxed);
}

/// Process-wide signal dispositions, restored on drop.
pub(crate) struct Signals(Vec<(libc::c_int, libc::sigaction)>);

impl Signals {
    /// Keep an ended child until it is waited for. An inherited SIG_IGN or
    /// SA_NOCLDWAIT can discard its exit status and free its PID early.
    pub(crate) fn keep_ended_children() -> io::Result<Self> {
        let mut installed = Self(Vec::with_capacity(SIGNALS.len() + 1));
        // SAFETY: Both action structures are valid for sigaction.
        unsafe {
            let mut previous: libc::sigaction = std::mem::zeroed();
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(libc::SIGCHLD, &action, &mut previous) == -1 {
                return Err(io::Error::last_os_error());
            }
            installed.0.push((libc::SIGCHLD, previous));
        }
        Ok(installed)
    }

    fn install() -> io::Result<Self> {
        PENDING_SIGNALS.store(0, Ordering::Relaxed);
        // The leader's PID must stay reserved until wait so a delayed group
        // signal stays safe.
        let mut installed = Self::keep_ended_children()?;
        for signal in SIGNALS {
            // SAFETY: Both action structures are initialized, with a handler
            // that only sets a bit in a lock-free atomic.
            unsafe {
                let mut previous: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(signal, ptr::null(), &mut previous) == -1 {
                    return Err(io::Error::last_os_error());
                }
                if previous.sa_sigaction == libc::SIG_IGN {
                    continue;
                }
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction =
                    record_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
                libc::sigemptyset(&mut action.sa_mask);
                if libc::sigaction(signal, &action, ptr::null_mut()) == -1 {
                    return Err(io::Error::last_os_error());
                }
                installed.0.push((signal, previous));
            }
        }
        Ok(installed)
    }

    fn forward(&self, group: libc::pid_t) {
        let pending = PENDING_SIGNALS.swap(0, Ordering::Relaxed);
        for signal in SIGNALS {
            if pending & (1 << signal) != 0 {
                // SAFETY: The session leader owns this group ID until reaped.
                unsafe { libc::kill(-group, signal) };
            }
        }
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        for (signal, previous) in &self.0 {
            // SAFETY: Restores a disposition returned earlier by sigaction.
            unsafe { libc::sigaction(*signal, previous, ptr::null_mut()) };
        }
    }
}

const OUTPUT_FDS: [RawFd; 2] = [libc::STDOUT_FILENO, libc::STDERR_FILENO];

#[derive(Clone, Copy)]
pub(crate) enum Ready {
    Idle,
    Read,
    Write,
    Closed,
}

pub(crate) fn pipe_has_writer(pipe: &File) -> io::Result<bool> {
    let mut fd = [libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }];
    loop {
        match poll(&mut fd, Duration::ZERO) {
            Ok(()) => return Ok(fd[0].revents & libc::POLLHUP == 0),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn poll_output(
    streams: [(Option<&File>, bool); 2],
    timeout: Duration,
) -> io::Result<[Ready; 2]> {
    let pair = |(input, pending_output): (Option<&File>, bool), sink| {
        [
            libc::pollfd {
                fd: input
                    .filter(|_| !pending_output)
                    .map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if pending_output || input.is_some() {
                    sink
                } else {
                    -1
                },
                events: if pending_output { libc::POLLOUT } else { 0 },
                revents: 0,
            },
        ]
    };
    let [stdout, stderr] = streams;
    let [read_out, write_out] = pair(stdout, OUTPUT_FDS[0]);
    let [read_err, write_err] = pair(stderr, OUTPUT_FDS[1]);
    let mut fds = [read_out, write_out, read_err, write_err];
    if let Err(error) = poll(&mut fds, timeout) {
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
        return Ok([Ready::Idle; 2]);
    }
    // A write can invalidate another descriptor's readiness when stdout
    // and stderr refer to the same pipe.
    let mut write_ready = false;
    Ok(std::array::from_fn(|index| {
        let input = fds[2 * index].revents;
        let output = fds[2 * index + 1];
        // macOS also reports POLLNVAL for valid descriptors it cannot
        // poll, such as /dev/null. Let write decide whether these work.
        let unpollable = output.revents & libc::POLLNVAL != 0;
        // SAFETY: F_GETFD only queries this descriptor's flags.
        let invalid = unpollable && unsafe { libc::fcntl(output.fd, libc::F_GETFD) } == -1;
        if invalid || output.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
            Ready::Closed
        } else if !write_ready
            && (output.revents & libc::POLLOUT != 0
                || (unpollable && output.events & libc::POLLOUT != 0))
        {
            write_ready = true;
            Ready::Write
        } else if input != 0 {
            Ready::Read
        } else {
            Ready::Idle
        }
    }))
}

fn poll(fds: &mut [libc::pollfd], timeout: Duration) -> io::Result<()> {
    // SAFETY: poll borrows the descriptor array for this call only.
    let ready = unsafe {
        libc::poll(
            fds.as_mut_ptr(),
            fds.len() as libc::nfds_t,
            timeout.as_millis() as i32,
        )
    };
    if ready < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn write_output(stream: usize, output: &[u8]) -> io::Result<usize> {
    // Keep writes at or below the atomic pipe write limit after poll reports
    // space. Changing O_NONBLOCK would also change the caller's descriptor.
    let count = output.len().min(libc::PIPE_BUF);
    // SAFETY: output has at least count initialized bytes.
    let written = unsafe { libc::write(OUTPUT_FDS[stream], output.as_ptr().cast(), count) };
    if written < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(written as usize)
    }
}

pub(crate) fn try_write_output(stream: usize, output: &[u8]) -> io::Result<usize> {
    let fd = OUTPUT_FDS[stream];
    // SAFETY: fcntl returns an error if the inherited descriptor is invalid.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if flags & libc::O_NONBLOCK != 0 {
        return write_output(stream, output);
    }
    // A different writer may fill a pipe after poll. Scope nonblocking mode
    // to this write because the inherited descriptor can be shared.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let result = write_output(stream, output);
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags) } < 0 {
        return Err(io::Error::last_os_error());
    }
    result
}
