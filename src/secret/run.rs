//! Drives a child process and masks credentials in its output.

use super::mask::Mask;
use crate::password_request::{wipe, Password, SecretBytes};
use crate::platform::secret_run::{self, Ready, Session};
use crate::platform::ChildPipe;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read as _, Write as _},
    path::{Component, Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::{Duration, Instant},
};

pub(crate) use secret_run::Input;

pub(crate) fn resolve(program: &OsStr, cwd: &Path) -> io::Result<PathBuf> {
    let candidate = |path: PathBuf| {
        let absolute = std::path::absolute(&path)?;
        let mut normalized = PathBuf::new();
        for component in absolute.components() {
            if component == Component::ParentDir {
                if normalized.parent().is_none() {
                    continue;
                }
                // A directory link can have a different parent from its
                // target. Resolve only the prefix needed to take that step.
                if !normalized
                    .symlink_metadata()
                    .is_ok_and(|meta| meta.is_dir())
                {
                    normalized = normalized
                        .canonicalize()
                        .ok()
                        .filter(|directory| directory.is_dir())
                        .ok_or(io::ErrorKind::NotFound)?;
                }
                normalized.pop();
            } else {
                normalized.push(component);
            }
        }
        // The original spelling must also open the executable. For example,
        // normalizing away a trailing '/.' must not make a file runnable.
        secret_run::is_executable(&path)?;
        Ok(normalized)
    };
    if program.is_empty() {
        return Err(io::ErrorKind::NotFound.into());
    }
    if program.as_encoded_bytes().contains(&b'/') {
        return candidate(cwd.join(program));
    }
    let path = env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
    let mut error = io::ErrorKind::NotFound.into();
    for dir in env::split_paths(&path) {
        match candidate(cwd.join(dir).join(program)) {
            Ok(path) => return Ok(path),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => error = err,
        }
    }
    Err(error)
}

/// Runs a shell command with empty input and the caller's output streams. It
/// runs before any value is requested, so it gets only the caller's environment.
pub(crate) fn preflight(command: &str, cwd: &Path) -> io::Result<ExitStatus> {
    let _signals = secret_run::Signals::keep_ended_children()?;
    crate::platform::shell_command(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .status()
}

/// argv includes the command name as the first word. The program gets each
/// value under all of its names.
pub(crate) fn run(
    path: &Path,
    argv: &[OsString],
    cwd: &Path,
    values: Vec<(Vec<String>, Password)>,
) -> io::Result<i32> {
    let mut process = Process::start(path, argv, cwd, values, Input::Caller)?;
    loop {
        if let Some(status) = process.poll(POLL_INTERVAL, |_, _| {})? {
            return Ok(status);
        }
    }
}

pub(super) const POLL_INTERVAL: Duration = Duration::from_millis(25);
const STOP_GRACE: Duration = Duration::from_millis(250);
const STOP_REAP_LIMIT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Output {
    Stdout,
    Stderr,
}

/// Owns one command and the CLI's process-wide signal handlers until dropped.
pub(crate) struct Process {
    session: Session,
    streams: [Stream; 2],
    input: Option<ChildPipe>,
    line_available: bool,
    line: Option<PendingLine>,
    exited: bool,
    drain_until: Option<Instant>,
    status: Option<i32>,
    stop: Stop,
}

struct PendingLine {
    bytes: SecretBytes,
    written: usize,
}

enum Stop {
    Running,
    Terminating(Instant),
    Killing(Instant),
    Failed(io::Error),
}

impl Process {
    pub(crate) fn start(
        path: &Path,
        argv: &[OsString],
        cwd: &Path,
        values: Vec<(Vec<String>, Password)>,
        input: Input,
    ) -> io::Result<Self> {
        let passwords: Vec<_> = values.iter().map(|(_, value)| value.bytes()).collect();
        let [stdout_mask, stderr_mask] = [Mask::new(&passwords), Mask::new(&passwords)];
        let (session, [stdout, stderr], input) = Session::spawn(path, argv, cwd, &values, input)?;
        Ok(Self {
            session,
            streams: [
                Stream::new(stdout, stdout_mask),
                Stream::new(stderr, stderr_mask),
            ],
            line_available: input.is_some(),
            input,
            line: None,
            exited: false,
            drain_until: None,
            status: None,
            stop: Stop::Running,
        })
    }

    /// Send TERM to the process group. Keep polling to escalate to KILL and
    /// reap the leader. Dropping the driver kills an unreaped group immediately.
    pub(crate) fn stop(&mut self) {
        if self.status.is_none() && matches!(self.stop, Stop::Running) {
            // Still try KILL after the grace period if TERM was refused.
            let _ = self.session.terminate_group();
            self.stop = Stop::Terminating(Instant::now() + STOP_GRACE);
            self.close_input();
        }
    }

    /// Whether the latest poll observed the leader exit, even during draining.
    pub(crate) fn has_exited(&self) -> bool {
        self.exited
    }

    /// Check the leader again before taking an action that requires it alive.
    pub(super) fn leader_exited(&self) -> io::Result<bool> {
        if self.has_exited() {
            Ok(true)
        } else {
            self.session.exited()
        }
    }

    pub(super) fn pending_stop_signal(&self) -> Option<i32> {
        self.session.pending_stop_signal()
    }

    pub(super) fn stderr_needs_newline(&self) -> bool {
        !self.streams[1].ends_with_newline
    }

    /// Mask this value in both streams from their next unread byte.
    pub(crate) fn add_mask(&mut self, value: &Password) {
        for stream in &mut self.streams {
            stream.mask.add(value.bytes());
        }
    }

    /// Mask the value in output and queue one line for piped stdin. Polling
    /// writes the line and closes stdin. A line for a program that has ended
    /// is dropped and its value is still masked in any remaining output.
    pub(crate) fn write_line(&mut self, value: &Password) -> io::Result<()> {
        if !self.line_available || (self.input.is_none() && !self.exited) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the program cannot take another line",
            ));
        }
        self.add_mask(value);
        self.line_available = false;
        if self.exited {
            return Ok(());
        }
        let mut bytes = SecretBytes::with_capacity(value.bytes().len() + 1);
        bytes.write_all(value.bytes())?;
        bytes.write_all(b"\n")?;
        self.line = Some(PendingLine { bytes, written: 0 });
        Ok(())
    }

    fn flush_input(&mut self) -> io::Result<()> {
        let (Some(input), Some(line)) = (&mut self.input, &mut self.line) else {
            return Ok(());
        };
        match input.write(&line.bytes.bytes()[line.written..]) {
            Ok(0) => Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => {
                line.written += count;
                if line.written == line.bytes.bytes().len() {
                    self.close_input();
                }
                Ok(())
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                Ok(())
            }
            Err(error) => {
                self.close_input();
                if error.kind() == io::ErrorKind::BrokenPipe {
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    fn close_input(&mut self) {
        self.input = None;
        self.line = None;
    }

    /// Drive signals, queued input and output for one poll interval. The watcher
    /// sees raw bytes before masking, in read order within each stream. The exit
    /// status follows output draining. An explicit stop makes draining best
    /// effort and returns an error if the group cannot be stopped.
    pub(crate) fn poll(
        &mut self,
        timeout: Duration,
        watch: impl FnMut(Output, &[u8]),
    ) -> io::Result<Option<i32>> {
        self.poll_inner(timeout, watch, true)
    }

    /// Leave the stop signal pending so the caller can close its request and
    /// stop the whole group before reaping the leader.
    pub(super) fn poll_cancellable(
        &mut self,
        timeout: Duration,
        watch: impl FnMut(Output, &[u8]),
    ) -> io::Result<Option<i32>> {
        self.poll_inner(timeout, watch, false)
    }

    fn poll_inner(
        &mut self,
        timeout: Duration,
        mut watch: impl FnMut(Output, &[u8]),
        forward_signals: bool,
    ) -> io::Result<Option<i32>> {
        if self.status.is_some() {
            return Ok(self.status);
        }
        if let Stop::Failed(error) = &self.stop {
            return Err(stop_error(error));
        }
        if forward_signals {
            self.session.forward_signals();
        } else if matches!(self.stop, Stop::Running) && self.pending_stop_signal().is_some() {
            return Ok(None);
        }
        let mut timeout = timeout.min(POLL_INTERVAL);
        if let Stop::Terminating(deadline) = self.stop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if let Err(error) = self.session.kill_group() {
                    return Err(self.fail_stop(error, &mut watch));
                }
                self.stop = Stop::Killing(Instant::now() + STOP_REAP_LIMIT);
            } else {
                timeout = timeout.min(remaining);
            }
        }
        if !self.has_exited() && self.session.exited()? {
            self.exited = true;
            self.drain_until = Some(Instant::now() + Duration::from_secs(2));
            self.close_input();
        }
        if let Stop::Killing(deadline) = self.stop {
            if self.exited {
                // Reap only after the group signal, even if the leader exited
                // during the grace period and its descendants closed the pipes.
                self.drain_stopped_output(&mut watch);
                self.status = Some(self.session.wait()?);
                return Ok(self.status);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(self.fail_stop(io::ErrorKind::TimedOut.into(), &mut watch));
            }
            timeout = timeout.min(remaining);
        }
        if matches!(self.stop, Stop::Running) {
            if self.exited && self.streams.iter().all(Stream::is_done) {
                if !forward_signals && self.pending_stop_signal().is_some() {
                    return Ok(None);
                }
                self.status = Some(self.session.wait()?);
                return Ok(self.status);
            }
            self.flush_input()?;
            if let Some(deadline) = self.drain_until {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    finish_ready_output(&mut self.streams)?;
                    self.drain_until = None;
                    return Ok(None);
                }
                timeout = timeout.min(remaining);
            }
        }
        self.pump_output(timeout, !matches!(self.stop, Stop::Running), &mut watch)?;
        Ok(None)
    }

    fn fail_stop(&mut self, cause: io::Error, watch: &mut impl FnMut(Output, &[u8])) -> io::Error {
        self.drain_stopped_output(watch);
        if self.exited {
            let _ = self.session.wait();
        }
        let error = stop_error(&cause);
        self.stop = Stop::Failed(cause);
        error
    }

    fn drain_stopped_output(&mut self, watch: &mut impl FnMut(Output, &[u8])) {
        let deadline = Instant::now() + POLL_INTERVAL;
        // Even a descendant outside the group may still write to these pipes.
        while Instant::now() < deadline
            && self
                .pump_output(Duration::ZERO, true, watch)
                .unwrap_or(false)
        {}
        for stream in &mut self.streams {
            stream.finish();
        }
        while Instant::now() < deadline
            && self
                .pump_output(Duration::ZERO, true, watch)
                .unwrap_or(false)
        {}
        for stream in &mut self.streams {
            stream.close();
        }
    }

    fn pump_output(
        &mut self,
        timeout: Duration,
        nonblocking: bool,
        watch: &mut impl FnMut(Output, &[u8]),
    ) -> io::Result<bool> {
        let ready = secret_run::poll_output(
            self.streams
                .each_ref()
                .map(|stream| (stream.pipe.as_ref(), !stream.output.is_empty())),
            timeout,
        )?;
        let mut progressed = false;
        for (index, (stream, ready)) in self.streams.iter_mut().zip(ready).enumerate() {
            match ready {
                Ready::Read => {
                    let source = [Output::Stdout, Output::Stderr][index];
                    stream.read(|bytes| watch(source, bytes))?;
                    progressed = true;
                }
                Ready::Write => {
                    progressed |= stream.write(index, nonblocking);
                }
                Ready::Closed => {
                    stream.close();
                    progressed = true;
                }
                Ready::Idle => {}
            }
        }
        Ok(progressed)
    }
}

fn stop_error(cause: &io::Error) -> io::Error {
    io::Error::new(cause.kind(), format!("could not stop the program: {cause}"))
}

fn finish_ready_output(streams: &mut [Stream; 2]) -> io::Result<()> {
    let mut cutoff = [false; 2];
    for (stream, cutoff) in streams.iter_mut().zip(&mut cutoff) {
        if let Some(pipe) = &stream.pipe {
            if secret_run::pipe_has_writer(pipe)? {
                stream.finish();
                *cutoff = true;
            }
        }
    }
    loop {
        let ready = secret_run::poll_output(
            std::array::from_fn(|index| (None, cutoff[index] && !streams[index].output.is_empty())),
            Duration::ZERO,
        )?;
        let mut tried_write = false;
        for (index, (stream, ready)) in streams.iter_mut().zip(ready).enumerate() {
            match ready {
                Ready::Write => {
                    tried_write = true;
                    if !stream.write(index, false) {
                        stream.close();
                    }
                }
                Ready::Closed => stream.close(),
                _ => {}
            }
        }
        if !tried_write {
            break;
        }
    }
    for (stream, cutoff) in streams.iter_mut().zip(cutoff) {
        if cutoff {
            stream.close();
        }
    }
    Ok(())
}

struct Stream {
    pipe: Option<File>,
    mask: Mask,
    output: Vec<u8>,
    written: usize,
    ends_with_newline: bool,
}

impl Stream {
    fn new(pipe: File, mask: Mask) -> Self {
        Self {
            pipe: Some(pipe),
            mask,
            output: Vec::new(),
            written: 0,
            ends_with_newline: true,
        }
    }

    fn is_done(&self) -> bool {
        self.pipe.is_none() && self.output.is_empty()
    }

    fn read(&mut self, watch: impl FnOnce(&[u8])) -> io::Result<()> {
        let Some(pipe) = &mut self.pipe else {
            return Ok(());
        };
        let mut buffer = [0; 4096];
        match pipe.read(&mut buffer) {
            Ok(0) => self.finish(),
            Ok(count) => {
                watch(&buffer[..count]);
                self.mask.push(&buffer[..count], &mut self.output);
                wipe(&mut buffer[..count]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn finish(&mut self) {
        self.pipe = None;
        self.mask.finish(&mut self.output);
    }

    fn write(&mut self, index: usize, nonblocking: bool) -> bool {
        let output = &self.output[self.written..];
        let result = if nonblocking {
            secret_run::try_write_output(index, output)
        } else {
            secret_run::write_output(index, output)
        };
        match result {
            Ok(count) if count > 0 => {
                self.written += count;
                self.ends_with_newline = self.output[self.written - 1] == b'\n';
                if self.written == self.output.len() {
                    self.output.clear();
                    self.written = 0;
                }
                true
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                false
            }
            // Closing only this pipe lets the program see an ordinary EPIPE
            // (or SIGPIPE) and handle it as it normally would.
            _ => {
                self.close();
                false
            }
        }
    }

    fn close(&mut self) {
        self.pipe = None;
        self.output.clear();
        self.written = 0;
    }
}

#[cfg(test)]
mod tests {
    mod input;

    use super::*;
    use std::{
        env, fs,
        io::{BufRead as _, BufReader},
        os::{
            fd::AsRawFd,
            unix::{
                ffi::OsStrExt as _,
                fs::{symlink, PermissionsExt as _},
                net::{UnixListener, UnixStream},
                process::CommandExt as _,
            },
        },
        process::{Child, Command, Stdio},
        sync::atomic::{AtomicI32, Ordering},
        thread,
    };

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let path = env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("secret-run-{:016x}", getrandom::u64().unwrap()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct Running(Child);

    impl Running {
        fn spawn(command: &mut Command) -> Self {
            Self(
                command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap(),
            )
        }

        fn wait(&mut self) -> i32 {
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                if let Some(status) = self.0.try_wait().unwrap() {
                    return status.code().expect("wrapper died by signal");
                }
                assert!(Instant::now() < deadline, "wrapper did not exit");
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }

    fn next_line<R: io::Read + AsRawFd>(reader: &mut BufReader<R>) -> String {
        if reader.buffer().is_empty() {
            let mut fd = libc::pollfd {
                fd: reader.get_ref().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: fd is borrowed from reader, which lives through poll.
            assert!(
                unsafe { libc::poll(&mut fd, 1, 5000) } > 0,
                "no output arrived"
            );
        }
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0, "unexpected EOF");
        line
    }

    fn expect_harness_start<R: io::Read + AsRawFd>(stdout: &mut BufReader<R>) {
        assert_eq!(next_line(stdout), "\n");
        assert_eq!(next_line(stdout), "running 1 test\n");
    }

    fn wrapper(script: &str, cwd: &Path) -> Command {
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "secret::run::tests::run_in_subprocess",
                "--nocapture",
            ])
            .env("SECRET_RUN_TEST_SCRIPT", script)
            .env("SECRET_RUN_TEST_CWD", cwd)
            .env("SECRET_RUN_TEST_INHERITED", "preserved")
            .env("FIRST_VALUE", "previous")
            .env("SECOND_VALUE", "previous")
            .env("SECRET_RUN_TEST_BINARY", env::current_exe().unwrap());
        command
    }

    fn wrapper_program(program: &OsStr, args: &[&str], cwd: &Path) -> Command {
        let mut command = wrapper("", cwd);
        command
            .env("SECRET_RUN_TEST_PROGRAM", program)
            .env("SECRET_RUN_TEST_ARGS", serde_json::to_string(args).unwrap());
        command
    }

    fn write_executable(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    // A process driver installs process-wide signal handlers.
    static SIGNAL_OWNER: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn watcher_sees_unmasked_output_in_order_on_each_stream() {
        let _signals = SIGNAL_OWNER.lock().unwrap_or_else(|err| err.into_inner());
        let raw = serde_json::value::to_raw_value("fixture-secret").unwrap();
        let values = vec![(vec!["VALUE".into()], Password::from_json(&raw).unwrap())];
        let argv = [
            "sh".into(),
            "-c".into(),
            r#"
                printf 'first %s\n' "$VALUE"
                printf 'second %s\n' "$VALUE" >&2
                printf 'third %s\n' "$VALUE"
                printf 'fourth %s\n' "$VALUE" >&2
                exit 37
            "#
            .into(),
        ];
        let mut process = Process::start(
            Path::new("/bin/sh"),
            &argv,
            Path::new("/"),
            values,
            Input::Null,
        )
        .unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            assert!(Instant::now() < deadline, "program did not exit");
            if let Some(status) = process
                .poll(Duration::from_millis(25), |source, bytes| match source {
                    Output::Stdout => stdout.extend_from_slice(bytes),
                    Output::Stderr => stderr.extend_from_slice(bytes),
                })
                .unwrap()
            {
                break status;
            }
        };
        assert_eq!(status, 37);
        assert_eq!(stdout, b"first fixture-secret\nthird fixture-secret\n");
        assert_eq!(stderr, b"second fixture-secret\nfourth fixture-secret\n");
    }

    #[test]
    fn stop_escalates_for_the_group_even_when_the_leader_exits_on_term() {
        let _signals = SIGNAL_OWNER.lock().unwrap_or_else(|err| err.into_inner());
        for leader_exits in ["stay", "exit"] {
            let scratch = Scratch::new();
            let socket = scratch.0.join("child.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let argv = vec![
                "sh".into(),
                "-c".into(),
                r#"
                    trap 'printf "leader received TERM\n"; if [ "$3" = exit ]; then exit 37; fi' TERM
                    ( SECRET_RUN_STOP_ROLE=ack
                      export SECRET_RUN_STOP_ROLE
                      SECRET_RUN_STOP_PROBE="$2" exec "$1" --exact secret::run::tests::stop_probe
                    ) >/dev/null 2>&1 &
                    ( trap '' TERM
                      SECRET_RUN_STOP_PROBE="$2" exec "$1" --exact secret::run::tests::stop_probe
                    ) >/dev/null 2>&1 &
                    while kill -0 "$!" 2>/dev/null; do wait "$!"; done
                    exit 38
                "#.into(),
                "probe".into(),
                env::current_exe().unwrap().into_os_string(),
                socket.into_os_string(),
                leader_exits.into(),
            ];
            let mut process = Process::start(
                Path::new("/bin/sh"),
                &argv,
                Path::new("/"),
                Vec::new(),
                Input::Null,
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut ignoring = None;
            let mut acknowledging = None;
            for _ in 0..2 {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(err)
                            if err.kind() == io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(err) => panic!("descendant did not start: {err}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                // Set the timeout while the peer is still connected.
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut role = [0];
                stream.read_exact(&mut role).unwrap();
                match role[0] {
                    b'i' => ignoring = Some(stream),
                    b'a' => acknowledging = Some(stream),
                    role => panic!("unexpected descendant role: {role}"),
                }
            }
            let mut descendant = ignoring.unwrap();
            let mut acknowledging = acknowledging.unwrap();

            process.stop();
            let mut acknowledgement = [0];
            acknowledging.read_exact(&mut acknowledgement).unwrap();
            assert_eq!(acknowledgement, *b"T");
            let mut seen = Vec::new();
            // Keep the escalation clock out of the signal-delivery assertions.
            // Observe TERM before making the next driver poll eligible for KILL.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !seen.ends_with(b"leader received TERM\n")
                || (leader_exits == "exit" && !process.session.exited().unwrap())
            {
                assert!(Instant::now() < deadline, "leader did not handle TERM");
                process
                    .pump_output(Duration::from_millis(25), true, &mut |_, bytes| {
                        seen.extend_from_slice(bytes);
                    })
                    .unwrap();
            }
            descendant.set_nonblocking(true).unwrap();
            assert_eq!(
                descendant.read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            descendant.set_nonblocking(false).unwrap();
            process.stop = Stop::Terminating(Instant::now());

            let deadline = Instant::now() + Duration::from_secs(5);
            let status = loop {
                assert!(Instant::now() < deadline, "leader did not exit");
                if let Some(status) = process
                    .poll(Duration::from_millis(25), |_, bytes| {
                        seen.extend_from_slice(bytes);
                    })
                    .unwrap()
                {
                    break status;
                }
            };
            assert_eq!(seen, b"leader received TERM\n");
            assert_eq!(
                status,
                if leader_exits == "exit" {
                    37
                } else {
                    128 + libc::SIGKILL
                }
            );
            // Only the descendant owns the other end of this connection.
            assert_eq!(
                descendant.read(&mut [0]).expect("descendant survived stop"),
                0
            );
        }
    }

    #[test]
    fn stop_probe() {
        let Some(path) = env::var_os("SECRET_RUN_STOP_PROBE") else {
            return;
        };
        let acknowledge = env::var_os("SECRET_RUN_STOP_ROLE").is_some();
        if acknowledge {
            // SAFETY: This fixture process handles TERM with a lock-free atomic.
            unsafe {
                libc::signal(
                    libc::SIGTERM,
                    probe_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
                );
            }
        }
        let mut stream = UnixStream::connect(path).unwrap();
        stream
            .write_all(if acknowledge { b"a" } else { b"i" })
            .unwrap();
        if acknowledge {
            stream
                .set_read_timeout(Some(Duration::from_millis(50)))
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(12);
            while Instant::now() < deadline {
                if PROBE_SIGNAL.load(Ordering::Relaxed) == libc::SIGTERM {
                    stream.write_all(b"T").unwrap();
                    return;
                }
                match stream.read(&mut [0]) {
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::Interrupted
                                | io::ErrorKind::WouldBlock
                                | io::ErrorKind::TimedOut
                        ) => {}
                    _ => return,
                }
            }
            return;
        }
        stream
            .set_read_timeout(Some(Duration::from_secs(12)))
            .unwrap();
        // Closing the test end also releases the fixture after a failed assertion.
        let _ = stream.read(&mut [0]);
    }

    #[test]
    fn run_in_subprocess() {
        let Some(script) = env::var_os("SECRET_RUN_TEST_SCRIPT") else {
            return;
        };
        if let Some(entry) = env::var_os("SECRET_RUN_TEST_RAW_ENV") {
            reexec_with_raw_environment(&entry);
        }
        if env::var_os("SECRET_RUN_TEST_EXPECT_TTY").is_some() {
            assert!(File::open("/dev/tty").is_ok());
            assert!(std::io::IsTerminal::is_terminal(&io::stdin()));
        }
        let cwd = PathBuf::from(env::var_os("SECRET_RUN_TEST_CWD").unwrap());
        let values = ["FIRST_VALUE", "SECOND_VALUE"]
            .into_iter()
            .map(|name| {
                let word = format!("test-{:016x}", getrandom::u64().unwrap());
                let raw = serde_json::value::to_raw_value(&word).unwrap();
                let mut names = vec![name.to_owned()];
                if name == "FIRST_VALUE" && env::var_os("SECRET_RUN_TEST_ALSO").is_some() {
                    names.extend(["ALSO_VALUE".to_owned(), "OTHER_ALSO_VALUE".to_owned()]);
                }
                (names, Password::from_json(&raw).unwrap())
            })
            .collect();
        let (program, argv) = if let Some(program) = env::var_os("SECRET_RUN_TEST_PROGRAM") {
            let args: Vec<String> =
                serde_json::from_str(&env::var("SECRET_RUN_TEST_ARGS").unwrap()).unwrap();
            let argv = std::iter::once(program.clone())
                .chain(args.into_iter().map(OsString::from))
                .collect::<Vec<_>>();
            (program, argv)
        } else {
            (
                "/bin/sh".into(),
                vec![
                    "sh".into(),
                    "-c".into(),
                    script,
                    "script".into(),
                    "an argument".into(),
                ],
            )
        };
        let path = resolve(&program, &cwd).unwrap();
        std::process::exit(run(&path, &argv, &cwd, values).unwrap());
    }

    fn reexec_with_raw_environment(entry: &OsStr) -> ! {
        use std::{ffi::CString, ptr};

        let path = CString::new(env::current_exe().unwrap().as_os_str().as_bytes()).unwrap();
        let args: Vec<_> = env::args_os()
            .map(|arg| CString::new(arg.as_bytes()).unwrap())
            .collect();
        let mut environment: Vec<_> = env::vars_os()
            .filter(|(name, _)| name != "SECRET_RUN_TEST_RAW_ENV")
            .map(|(name, value)| {
                let mut assignment = name.into_encoded_bytes();
                assignment.push(b'=');
                assignment.extend(value.as_bytes());
                CString::new(assignment).unwrap()
            })
            .collect();
        environment.push(CString::new(entry.as_bytes()).unwrap());
        let argv: Vec<_> = args
            .iter()
            .map(|arg| arg.as_ptr())
            .chain([ptr::null()])
            .collect();
        let envp: Vec<_> = environment
            .iter()
            .map(|entry| entry.as_ptr())
            .chain([ptr::null()])
            .collect();
        // SAFETY: The strings and null-terminated pointer arrays live through execve.
        unsafe { libc::execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr()) };
        panic!("re-executing fixture: {}", io::Error::last_os_error());
    }

    #[test]
    fn preserves_an_inherited_environment_entry_that_starts_with_equals() {
        let entry = format!("=entry={:016x}", getrandom::u64().unwrap());
        let mut command = wrapper_program(OsStr::new("/usr/bin/env"), &[], Path::new("/"));
        let fixture_env: Vec<_> = command
            .get_envs()
            .map(|(key, value)| (key.to_owned(), value.unwrap().to_owned()))
            .collect();
        command
            .env_clear()
            .envs(fixture_env)
            .envs(env::vars_os().filter(|(name, _)| {
                matches!(
                    name.to_str(),
                    Some(
                        "HTTPS_PROXY"
                            | "HTTP_PROXY"
                            | "ALL_PROXY"
                            | "https_proxy"
                            | "http_proxy"
                            | "all_proxy"
                            | "all"
                            | "NO_PROXY"
                            | "no_proxy"
                    )
                )
            }))
            .env("SECRET_RUN_TEST_RAW_ENV", &entry);
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "fixture exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.lines().any(|line| line == entry));
    }

    #[test]
    fn keeps_an_inherited_ignored_signal_ignored_in_the_program() {
        let mut command = wrapper("kill -HUP \"$$\"; exit 37", Path::new("/"));
        // SAFETY: The fixture changes only its own disposition before exec.
        unsafe {
            command.pre_exec(|| {
                if libc::signal(libc::SIGHUP, libc::SIG_IGN) == libc::SIG_ERR {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(37), "{output:?}");
    }

    #[test]
    fn preflight_keeps_its_exit_status_when_sigchld_is_ignored() {
        const CHILD: &str = "SECRET_PREFLIGHT_SIGCHLD_TEST";
        if env::var_os(CHILD).is_some() {
            // Set it here because macOS does not keep the automatic reaping
            // of an inherited disposition across exec.
            // SAFETY: Only this child test process changes its disposition.
            assert_ne!(
                unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) },
                libc::SIG_ERR
            );
            for code in [0, 7] {
                let status = preflight(&format!("exit {code}"), Path::new("/")).unwrap();
                assert_eq!(status.code(), Some(code));
            }
            // SAFETY: Reads this process's disposition into a valid structure.
            let restored = unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                assert_eq!(
                    libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut action),
                    0
                );
                action.sa_sigaction
            };
            assert_eq!(restored, libc::SIG_IGN);
            return;
        }
        // Signal dispositions are process-wide, so change them in a child.
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "secret::run::tests::preflight_keeps_its_exit_status_when_sigchld_is_ignored",
            ])
            .env(CHILD, "1");
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{output:?}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }

    #[test]
    fn preserves_the_exit_status_when_sigchld_was_ignored_at_launch() {
        let mut command = wrapper("exit 37", Path::new("/"));
        // SAFETY: Only the fixture wrapper inherits this disposition.
        unsafe {
            command.pre_exec(|| {
                if libc::signal(libc::SIGCHLD, libc::SIG_IGN) == libc::SIG_ERR {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut running = Running::spawn(&mut command);
        assert_eq!(running.wait(), 37);
    }

    #[test]
    fn passes_only_environment_values_and_preserves_cwd_arguments_and_exit() {
        let cwd = env::temp_dir().canonicalize().unwrap();
        let output = wrapper(
            r#"
                [ "$#" = 1 ] && [ "$1" = 'an argument' ] || exit 11
                [ "$SECRET_RUN_TEST_INHERITED" = preserved ] || exit 12
                [ "$(pwd -P)" = "$SECRET_RUN_TEST_CWD" ] || exit 13
                [ -n "$FIRST_VALUE" ] && [ -n "$SECOND_VALUE" ] || exit 14
                [ "$FIRST_VALUE" != previous ] && [ "$SECOND_VALUE" != previous ] || exit 15
                printf 'first=%s\n' "$FIRST_VALUE"
                printf 'second=%s\n' "$SECOND_VALUE" >&2
                exit 37
            "#,
            &cwd,
        )
        .output()
        .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(37), "{stdout}\n{stderr}");
        assert!(stdout.ends_with("first=••••\n"), "{stdout}");
        assert_eq!(stderr, "second=••••\n");
    }

    #[test]
    fn gives_every_name_of_a_value_the_same_bytes_and_masks_each_copy() {
        let output = wrapper(
            r#"
                [ -n "$FIRST_VALUE" ] && [ "$FIRST_VALUE" != previous ] || exit 11
                [ "$ALSO_VALUE" = "$FIRST_VALUE" ] || exit 12
                [ "$OTHER_ALSO_VALUE" = "$FIRST_VALUE" ] || exit 13
                [ -n "$SECOND_VALUE" ] && [ "$SECOND_VALUE" != "$FIRST_VALUE" ] || exit 14
                for value in "$FIRST_VALUE" "$ALSO_VALUE" "$OTHER_ALSO_VALUE" "$SECOND_VALUE"; do
                    printf 'out=%s\n' "$value"
                    printf 'err=%s\n' "$value" >&2
                done
                exit 37
            "#,
            Path::new("/"),
        )
        .env("SECRET_RUN_TEST_ALSO", "1")
        .env("ALSO_VALUE", "previous")
        .output()
        .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(37), "{stdout}\n{stderr}");
        assert!(stdout.ends_with(&"out=••••\n".repeat(4)), "{stdout}");
        assert_eq!(stderr, "err=••••\n".repeat(4));
    }

    #[test]
    fn replaces_every_inherited_entry_that_has_a_name_of_a_value() {
        // Run env itself: a shell would drop duplicate entries before printing.
        let output = wrapper_program(OsStr::new("/usr/bin/env"), &[], Path::new("/"))
            .env("SECRET_RUN_TEST_ALSO", "1")
            .env("ALSO_VALUE", "previous")
            .env("OTHER_ALSO_VALUE", "previous")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        for name in [
            "FIRST_VALUE",
            "ALSO_VALUE",
            "OTHER_ALSO_VALUE",
            "SECOND_VALUE",
        ] {
            let prefix = format!("{name}=");
            let entries: Vec<_> = stdout
                .lines()
                .filter_map(|line| line.strip_prefix(&prefix))
                .collect();
            assert_eq!(entries, ["••••"], "{name}");
        }
    }

    #[test]
    fn starts_the_selected_path_without_parent_components() {
        let scratch = Scratch::new();
        let target = scratch.0.join("target");
        write_executable(&target, "#!/bin/sh\nprintf '%s\\n' \"$0\"\n");
        let commands = scratch.0.join("commands");
        fs::create_dir(&commands).unwrap();
        symlink(&target, commands.join("runner")).unwrap();

        let output = wrapper_program(OsStr::new("runner"), &[], &scratch.0)
            .env("PATH", "./commands/../commands")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(stdout.lines().last(), commands.join("runner").to_str());

        let child_dir = commands.join("child");
        fs::create_dir(&child_dir).unwrap();
        symlink(&child_dir, scratch.0.join("hop")).unwrap();
        let through_link = OsStr::new("./hop/../runner");
        let expected = commands.join("runner");
        let resolved = resolve(through_link, &scratch.0).unwrap();
        assert!(!resolved
            .components()
            .any(|part| part == Component::ParentDir));
        assert_eq!(resolved, expected);
        let output = wrapper_program(through_link, &[], &scratch.0)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(stdout.lines().last(), expected.to_str());
    }

    #[test]
    fn resolves_the_parent_of_root_to_root() {
        let resolved = resolve(OsStr::new("/../bin/sh"), Path::new("/")).unwrap();
        assert!(!resolved
            .components()
            .any(|part| part == Component::ParentDir));
        assert_eq!(resolved, Path::new("/bin/sh"));
    }

    #[test]
    fn reports_not_found_when_a_link_before_parent_is_not_a_directory() {
        let scratch = Scratch::new();
        let target = scratch.0.join("runner");
        write_executable(&target, "#!/bin/sh\nexit 0\n");
        symlink(&target, scratch.0.join("hop")).unwrap();
        let error = resolve(OsStr::new("./hop/../runner"), &scratch.0).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn runs_python_with_its_virtual_environment_prefix() {
        let scratch = Scratch::new();
        let python = match resolve(OsStr::new("python3"), &scratch.0) {
            Ok(python) => python,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(error) => panic!("resolving python3: {error}"),
        };
        let setup = Command::new(python)
            .current_dir(&scratch.0)
            .args(["-m", "venv", "--without-pip", "--symlinks", "environment"])
            .env_remove("PYTHONHOME")
            .output()
            .unwrap();
        assert!(setup.status.success(), "{setup:?}");
        let output = wrapper_program(
            OsStr::new("./environment/bin/python"),
            &["-c", "import sys; print(sys.prefix)"],
            &scratch.0,
        )
        .env_remove("PYTHONHOME")
        .output()
        .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            stdout.lines().last(),
            scratch.0.join("environment").to_str()
        );
    }

    #[test]
    fn runs_an_executable_script_without_a_shebang_with_its_own_arguments() {
        let scratch = Scratch::new();
        let script = scratch.0.join("runner");
        write_executable(
            &script,
            r#"
                [ "$#" = 2 ] && [ "$1" = 'an argument' ] && [ "$2" = '-n' ] || exit 11
                [ "$(pwd -P)" = "$SECRET_RUN_TEST_CWD" ] || exit 12
                printf '%s=%s\n' "$0" "$FIRST_VALUE"
                exit 43
            "#,
        );
        let output = wrapper_program(OsStr::new("./runner"), &["an argument", "-n"], &scratch.0)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(43), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.ends_with(&format!("{}=••••\n", script.display())),
            "{stdout}"
        );
        assert!(output.stderr.is_empty(), "{output:?}");
    }

    #[test]
    fn streams_both_outputs_before_exit_and_passes_pipe_stdin() {
        let mut running = Running::spawn(&mut wrapper(
            r#"
                printf 'first=\n%s' "${FIRST_VALUE%%-*}"
                IFS= read -r line && [ "$line" = continue ] || exit 17
                printf -- '-%s\n' "${FIRST_VALUE#*-}"
                printf 'second=%s\n' "$SECOND_VALUE" >&2
                IFS= read -r line && [ "$line" = finish ] || exit 18
                exit 19
            "#,
            Path::new("/"),
        ));
        let mut stdout = BufReader::new(running.0.stdout.take().unwrap());
        let mut stderr = BufReader::new(running.0.stderr.take().unwrap());
        expect_harness_start(&mut stdout);
        assert_eq!(next_line(&mut stdout), "first=\n");
        let mut stdin = running.0.stdin.take().unwrap();
        writeln!(stdin, "continue").unwrap();
        assert_eq!(next_line(&mut stdout), "••••\n");
        assert_eq!(next_line(&mut stderr), "second=••••\n");
        assert!(running.0.try_wait().unwrap().is_none());
        writeln!(stdin, "finish").unwrap();
        assert_eq!(running.wait(), 19);
    }

    #[test]
    fn redirects_large_output_to_null_and_regular_files() {
        let scratch = Scratch::new();
        let file = scratch.0.join("output");
        let mut statuses = Vec::new();
        for (stdout_null, stderr_null) in
            [(true, false), (false, true), (true, true), (false, false)]
        {
            let mut command = wrapper(
                r#"
                    i=0
                    while [ "$i" -lt 128 ]; do
                        printf 'out=%01024d:%s\n' 0 "$FIRST_VALUE"
                        printf 'err=%01024d:%s\n' 0 "$SECOND_VALUE" >&2
                        i=$((i+1))
                    done
                    exit 37
                "#,
                &scratch.0,
            );
            if stdout_null {
                command.stdout(Stdio::null());
            } else if !stderr_null {
                command.stdout(File::create(&file).unwrap());
            }
            if stderr_null {
                command.stderr(Stdio::null());
            }
            let output = command.output().unwrap();
            statuses.push(output.status.code());
            if output.status.code() == Some(37) {
                if !stdout_null {
                    let stdout = if stderr_null {
                        String::from_utf8(output.stdout).unwrap()
                    } else {
                        fs::read_to_string(&file).unwrap()
                    };
                    assert_eq!(
                        stdout
                            .matches(&format!("out={}:••••\n", "0".repeat(1024)))
                            .count(),
                        128
                    );
                }
                if !stderr_null {
                    let stderr = String::from_utf8(output.stderr).unwrap();
                    assert_eq!(
                        stderr
                            .matches(&format!("err={}:••••\n", "0".repeat(1024)))
                            .count(),
                        128
                    );
                }
            }
        }
        assert_eq!(statuses, [Some(37); 4]);
    }

    #[test]
    fn detaches_the_controlling_terminal_and_empties_terminal_stdin() {
        use std::os::fd::{FromRawFd as _, OwnedFd};
        use std::ptr;

        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty writes two open descriptors on success, with
        // default settings and no device name buffer.
        let result = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        assert_eq!(result, 0);
        // SAFETY: Both fresh descriptors are now owned by this fixture.
        let (_master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        // SAFETY: The master stays in this process until the test ends.
        assert_eq!(
            unsafe { libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
        let mut command = wrapper(
            "( : </dev/tty ) 2>/dev/null && exit 11; [ -t 0 ] && exit 12; read -r line && exit 13; exit 19",
            Path::new("/"),
        );
        command
            .env("SECRET_RUN_TEST_EXPECT_TTY", "1")
            .stdin(Stdio::from(slave))
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // SAFETY: Set the child's session and controlling terminal using the
        // slave descriptor that Command has installed on its stdin.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut running = Running(command.spawn().unwrap());
        let status = running.wait();
        let mut stderr = String::new();
        running
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert_eq!(status, 19, "{stderr}");
    }

    #[test]
    fn downstream_closure_delivers_sigpipe_without_a_wrapper_diagnostic() {
        let mut running = Running::spawn(&mut wrapper("exec yes", Path::new("/")));
        let mut stdout = BufReader::new(running.0.stdout.take().unwrap());
        expect_harness_start(&mut stdout);
        assert_eq!(next_line(&mut stdout), "y\n");
        drop(stdout);
        assert_eq!(running.wait(), 128 + libc::SIGPIPE);
        let mut stderr = String::new();
        std::io::Read::read_to_string(&mut running.0.stderr.take().unwrap(), &mut stderr).unwrap();
        assert!(stderr.is_empty(), "{stderr}");
    }

    #[test]
    fn bounds_the_drain_when_a_grandchild_keeps_the_pipes_open() {
        let before = Instant::now();
        let mut running = Running::spawn(&mut wrapper(
            r#"
                exec 3<&0
                ( printf 'holding pipes\n'; IFS= read -r line <&3 ) &
                exit 27
            "#,
            Path::new("/"),
        ));
        let mut stdout = BufReader::new(running.0.stdout.take().unwrap());
        expect_harness_start(&mut stdout);
        assert_eq!(next_line(&mut stdout), "holding pipes\n");
        assert_eq!(running.wait(), 27);
        assert!(before.elapsed() >= Duration::from_secs(2));
        // The grandchild exits when its input writer goes away.
        drop(running.0.stdin.take());
    }

    #[test]
    fn finishes_both_masks_when_inherited_pipes_outlast_the_drain() {
        let mut running = Running::spawn(&mut wrapper(
            r#"
                exec 3<&0
                ( IFS= read -r line <&3 ) &
                printf 'stdout ready\nout=test'
                printf 'stderr ready\nerr=test' >&2
                exit 29
            "#,
            Path::new("/"),
        ));
        let mut stdout = BufReader::new(running.0.stdout.take().unwrap());
        let mut stderr = BufReader::new(running.0.stderr.take().unwrap());
        expect_harness_start(&mut stdout);
        assert_eq!(next_line(&mut stdout), "stdout ready\n");
        assert_eq!(next_line(&mut stderr), "stderr ready\n");
        assert_eq!(running.wait(), 29);
        drop(running.0.stdin.take());

        let mut tail_out = String::new();
        let mut tail_err = String::new();
        stdout.read_to_string(&mut tail_out).unwrap();
        stderr.read_to_string(&mut tail_err).unwrap();
        assert_eq!(
            (tail_out.as_str(), tail_err.as_str()),
            ("out=test", "err=test")
        );
    }

    fn fill_pipe(writer: &mut io::PipeWriter) -> usize {
        let fd = writer.as_raw_fd();
        // SAFETY: No other writer is active while this fixture fills the pipe.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let fill = vec![b'x'; libc::PIPE_BUF];
        let mut filled = 0;
        loop {
            match writer.write(&fill) {
                Ok(count) => {
                    assert_eq!(count, fill.len());
                    filled += count;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("filling pipe: {error}"),
            }
        }
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags) }, 0);
        filled
    }

    fn pipe_bytes(fd: libc::c_int) -> usize {
        let mut bytes: libc::c_int = 0;
        // SAFETY: FIONREAD writes one integer for this pipe descriptor.
        assert_eq!(unsafe { libc::ioctl(fd, libc::FIONREAD, &mut bytes) }, 0);
        bytes as usize
    }

    #[test]
    fn explicit_stop_discards_output_when_the_downstream_pipe_stays_full() {
        let (sink, mut writer) = io::pipe().unwrap();
        let mut running = Running(
            Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "secret::run::tests::blocked_output_probe",
                    "--nocapture",
                ])
                .env("SECRET_RUN_BLOCKED_OUTPUT_PROBE", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::from(writer.try_clone().unwrap()))
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut sink = BufReader::new(sink);
        expect_harness_start(&mut sink);
        let filled = fill_pipe(&mut writer);
        assert!(filled > 0);
        writeln!(running.0.stdin.as_mut().unwrap(), "start").unwrap();
        let status = running.wait();
        let mut stderr = String::new();
        running
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert_eq!(status, 37, "{stderr}");
        assert_eq!(pipe_bytes(sink.get_ref().as_raw_fd()), filled);
    }

    #[test]
    fn blocked_output_probe() {
        if env::var_os("SECRET_RUN_BLOCKED_OUTPUT_PROBE").is_none() {
            return;
        }
        let mut gate = String::new();
        io::stdin().read_line(&mut gate).unwrap();
        assert_eq!(gate, "start\n");
        let argv = [
            "sh".into(),
            "-c".into(),
            "printf '%04096d' 0; exit 37".into(),
        ];
        let mut process = Process::start(
            Path::new("/bin/sh"),
            &argv,
            Path::new("/"),
            Vec::new(),
            Input::Null,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut bytes_seen = 0;
        while bytes_seen == 0 || !process.has_exited() {
            assert!(
                Instant::now() < deadline,
                "tool did not exit with queued output"
            );
            assert!(process
                .poll(Duration::from_millis(25), |_, bytes| bytes_seen +=
                    bytes.len())
                .unwrap()
                .is_none());
        }
        process.stop();
        loop {
            if Instant::now() >= deadline {
                eprintln!("blocked output prevented stop");
                std::process::exit(1);
            }
            match process.poll(Duration::from_millis(25), |_, _| {}) {
                Ok(None) => {}
                Ok(Some(status)) => std::process::exit(status),
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(1);
                }
            }
        }
    }

    fn wait_for(mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn forwards_stop_when_joined_outputs_fill_the_last_writable_pipe_slot() {
        let scratch = Scratch::new();
        let (sink, mut writer) = io::pipe().unwrap();
        let mut command = wrapper(
            r#"
                trap ': > forwarded; exit 31' TERM
                IFS= read -r begin || exit 11
                printf '%04096d' 0
                printf '%04096d' 0 >&2
                : > queued
                IFS= read -r unused
                exit 32
            "#,
            &scratch.0,
        );
        let mut running = Running(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::from(writer.try_clone().unwrap()))
                .stderr(Stdio::from(writer.try_clone().unwrap()))
                .spawn()
                .unwrap(),
        );
        drop(command);
        let mut sink = BufReader::new(sink);
        expect_harness_start(&mut sink);
        let filled = fill_pipe(&mut writer);
        drop(writer);
        writeln!(running.0.stdin.as_mut().unwrap(), "begin").unwrap();
        assert!(wait_for(|| scratch.0.join("queued").exists()));
        // Let the wrapper read the two chunks before opening one slot in
        // their shared downstream pipe.
        thread::sleep(Duration::from_millis(50));
        assert!(sink.buffer().is_empty());
        sink.get_mut()
            .read_exact(&mut vec![0; libc::PIPE_BUF])
            .unwrap();
        assert!(wait_for(|| pipe_bytes(sink.get_ref().as_raw_fd()) == filled));
        // SAFETY: This PID belongs to the wrapper just spawned above.
        assert_eq!(
            unsafe { libc::kill(running.0.id() as libc::pid_t, libc::SIGTERM) },
            0
        );
        let forwarded = wait_for(|| scratch.0.join("forwarded").exists());
        // Release the writer even when the assertion is about to fail.
        drop(running.0.stdin.take());
        io::copy(&mut sink, &mut io::sink()).unwrap();
        running.wait();
        assert!(
            forwarded,
            "wrapper did not forward SIGTERM while output was blocked"
        );
    }

    #[test]
    fn drains_a_closed_stream_even_if_a_grandchild_keeps_the_other_open() {
        let (mut sink, mut writer) = io::pipe().unwrap();
        fill_pipe(&mut writer);
        sink.read_exact(&mut vec![0; libc::PIPE_BUF]).unwrap();
        let mut command = wrapper(
            r#"
                exec 3<&0
                ( exec >/dev/null; printf 'holding stderr\n' >&2; IFS= read -r unused <&3 ) &
                printf '%04096d\n' 0
                printf 'leader finished\n' >&2
                exit 31
            "#,
            Path::new("/"),
        );
        let mut running = Running(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::from(writer))
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        drop(command);
        let mut stderr = BufReader::new(running.0.stderr.take().unwrap());
        let mut seen = [next_line(&mut stderr), next_line(&mut stderr)];
        seen.sort_unstable();
        assert_eq!(seen, ["holding stderr\n", "leader finished\n"]);
        thread::sleep(Duration::from_millis(2300));
        let still_draining = running.0.try_wait().unwrap().is_none();
        let mut output = String::new();
        sink.read_to_string(&mut output).unwrap();
        assert_eq!(running.wait(), 31);
        drop(running.0.stdin.take());
        assert!(still_draining, "wrapper stopped draining the closed stream");
        assert!(output.ends_with(&format!("{}\n", "0".repeat(4096))));
    }

    #[test]
    fn preserves_output_under_backpressure_after_the_program_exits() {
        let (mut sink, mut writer) = io::pipe().unwrap();
        fill_pipe(&mut writer);
        sink.read_exact(&mut vec![0; libc::PIPE_BUF]).unwrap();

        let mut command = wrapper(
            "printf '%04096d\n' 0; printf 'wrote output\n' >&2; exit 31",
            Path::new("/"),
        );
        let mut running = Running(
            command
                .stdout(Stdio::from(writer))
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        drop(command);
        let mut stderr = BufReader::new(running.0.stderr.take().unwrap());
        assert_eq!(next_line(&mut stderr), "wrote output\n");
        thread::sleep(Duration::from_millis(2300));
        assert!(
            running.0.try_wait().unwrap().is_none(),
            "wrapper discarded queued output"
        );
        let mut output = String::new();
        sink.read_to_string(&mut output).unwrap();
        assert!(output.ends_with(&format!("{}\n", "0".repeat(4096))));
        assert_eq!(running.wait(), 31);
    }

    static PROBE_SIGNAL: AtomicI32 = AtomicI32::new(0);

    extern "C" fn probe_signal(signal: libc::c_int) {
        PROBE_SIGNAL.store(signal, Ordering::Relaxed);
    }

    fn write_probe_line(fd: libc::c_int, line: &str) {
        // Both processes share the pipes. A single write within PIPE_BUF
        // keeps each line intact.
        assert!(line.len() <= libc::PIPE_BUF);
        // SAFETY: The string is readable for the duration and size of the write.
        let written = unsafe { libc::write(fd, line.as_ptr().cast(), line.len()) };
        assert_eq!(written, line.len() as isize);
    }

    #[test]
    fn signal_probe() {
        let Ok(role) = env::var("SECRET_RUN_SIGNAL_PROBE") else {
            return;
        };
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: This fixture process receives signals via an atomic.
            unsafe {
                libc::signal(
                    signal,
                    probe_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
                )
            };
        }
        let mut descendant = (role == "leader").then(|| {
            Command::new(env::current_exe().unwrap())
                .args(["--exact", "secret::run::tests::signal_probe", "--nocapture"])
                .env("SECRET_RUN_SIGNAL_PROBE", "descendant")
                .spawn()
                .unwrap()
        });
        write_probe_line(libc::STDOUT_FILENO, &format!("ready {role}\n"));
        let deadline = Instant::now() + Duration::from_secs(5);
        let signal = loop {
            let signal = PROBE_SIGNAL.load(Ordering::Relaxed);
            if signal != 0 || Instant::now() >= deadline {
                break signal;
            }
            thread::sleep(Duration::from_millis(10));
        };
        write_probe_line(libc::STDERR_FILENO, &format!("{role} received {signal}\n"));
        if let Some(child) = &mut descendant {
            assert!(child.wait().unwrap().success());
            if signal != 0 {
                // SAFETY: Restore normal delivery in this fixture only and
                // let the signal determine the actual exit status.
                unsafe {
                    libc::signal(signal, libc::SIG_DFL);
                    libc::raise(signal);
                }
            }
        }
        std::process::exit(0);
    }

    #[test]
    fn forwards_int_term_and_hup_to_the_group_and_returns_signal_status() {
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            let mut running = Running::spawn(&mut wrapper(
                r#"
                    export SECRET_RUN_SIGNAL_PROBE=leader
                    exec "$SECRET_RUN_TEST_BINARY" --exact secret::run::tests::signal_probe --nocapture
                "#,
                Path::new("/"),
            ));
            let mut stdout = BufReader::new(running.0.stdout.take().unwrap());
            let mut stderr = BufReader::new(running.0.stderr.take().unwrap());
            let mut ready = Vec::new();
            for _ in 0..8 {
                let line = next_line(&mut stdout);
                if line.starts_with("ready ") {
                    ready.push(line);
                }
                if ready.len() == 2 {
                    break;
                }
            }
            ready.sort_unstable();
            assert_eq!(ready, ["ready descendant\n", "ready leader\n"]);
            // SAFETY: This is the monitored wrapper child started above.
            assert_eq!(
                unsafe { libc::kill(running.0.id() as libc::pid_t, signal) },
                0
            );
            let mut received = [next_line(&mut stderr), next_line(&mut stderr)];
            received.sort_unstable();
            assert_eq!(
                received,
                [
                    format!("descendant received {signal}\n"),
                    format!("leader received {signal}\n"),
                ]
            );
            assert_eq!(running.wait(), 128 + signal);
        }
    }
}
