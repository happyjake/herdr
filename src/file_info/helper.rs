//! The helper process: this program run once more, for one request about one file.
//!
//! The child gets the open file as its standard input and never a path, or the
//! bytes of a file that is only in memory. It answers on its standard output: a
//! line naming its protocol, then the answer.
//! The parent bounds how long it waits and how much it reads, and kills a
//! child that overruns either.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, Read as _, Write as _};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::entry::{self, Step, Unread};
use super::listing::{self, Container, EntryPath, Listing, Question};
use super::{
    cut_to_fit, drop_bad_pictures, formats, Format, Source, TreeEncoding, MAX_INFO_BYTES,
    MAX_ORIGINS,
};
use crate::api::named_files::archive::Stop;
use crate::api::schema::{FileInfoDiagnostic, FormatInfo, InfoPart, TreeContents};

/// The hidden subcommand a child runs.
pub(crate) const COMMAND: &str = "file-helper";
/// How long a whole request may take, the wait for a turn included.
pub(crate) const TIME_LIMIT: Duration = Duration::from_secs(5);
/// The stack a child reads a file on. The TOML parser recurses to its own limit
/// before it refuses a deep file, and the 1 MiB main thread of a Windows
/// program ends sooner than that.
const READER_STACK_BYTES: usize = 8 * 1024 * 1024;
/// How many helpers one process runs at once.
const HELPERS: usize = 2;
/// The most one entry's path takes with its facts: the longest, with each byte
/// of its text and its spelling escaped and its stored bytes as numbers.
const MAX_ENTRY_BYTES: usize = (6 + 6 + 4) * listing::MAX_PATH_BYTES + 512;
const MAX_LISTING_BYTES: usize = listing::MAX_ENTRIES * MAX_ENTRY_BYTES;
/// The CLI document is escaped for the helper pipe and printed raw.
const MAX_ANSWER_BYTES: usize = MAX_INFO_BYTES + (MAX_ORIGINS + 1) * MAX_ENTRY_BYTES;

/// The shape of the conversation. Raise it whenever a request or an answer
/// below changes shape, [`FormatInfo`] included: a server may start a program
/// that was replaced under it, and must not misread its answer.
const PROTOCOL: u32 = 11;

/// The longest line before an entry's bytes.
const MAX_ENTRY_LINE: u64 = 64;

/// The file a child reads.
pub(crate) enum Input {
    File(File),
    /// The bytes of one that is not on disk.
    Bytes(Box<dyn AsRef<[u8]> + Send + Sync>),
}

/// The one argument of a child, as JSON.
#[derive(Debug, Serialize, Deserialize)]
struct Call {
    /// How many bytes the file has that comes through a pipe. Absent when
    /// standard input is the file itself.
    piped: Option<u64>,
    request: Request,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Request {
    /// Read the file's info with the named format's reader.
    Info { format: String, tree: TreeEncoding },
    /// List a folder of the archive, or search it by name.
    List {
        container: String,
        question: Question,
    },
    /// Hand over the entry the last of these steps leads to.
    Entry { steps: Vec<Step>, most: u64 },
}

#[derive(Serialize, Deserialize)]
struct InfoAnswer {
    origins: Vec<EntryPath>,
    outcome: InfoOutcome,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum InfoOutcome {
    Info(FormatInfo),
    Malformed(Option<FileInfoDiagnostic>),
    TooLarge,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ListAnswer {
    Listing(Listing),
    TooLarge,
    Malformed,
    Encrypted,
}

/// What comes before an entry's bytes, on a line of its own.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EntryAnswer {
    /// This many bytes follow.
    Bytes(u64),
    EntryTooLarge,
    Encrypted,
    TooLarge,
    Malformed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    Busy,
    Timeout,
    TooLarge,
    /// The entry itself is over the limit, not the reading of its archive.
    EntryTooLarge,
    /// An archive's names, or one of its entries, are behind a password.
    Encrypted,
    Malformed,
    Crashed,
    Unavailable,
}

impl Refusal {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Busy => "file_busy",
            Self::Timeout => "info_timeout",
            Self::TooLarge => "info_too_large",
            Self::EntryTooLarge => "entry_too_large",
            Self::Malformed => "info_malformed",
            Self::Crashed => "info_crashed",
            Self::Unavailable => "helper_unavailable",
            Self::Encrypted => "archive_encrypted",
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Busy => "the server is at its limit of format readers",
            Self::Timeout => "the file took too long to read",
            Self::TooLarge => "the file takes too much reading, or its info is too large",
            Self::EntryTooLarge => "the entry is too large to open inside its archive",
            Self::Malformed => "the file does not read as its format",
            Self::Crashed => "the format reader stopped",
            Self::Unavailable => "the file helper is missing or is another program",
            Self::Encrypted => "the archive's names or the entry are behind a password",
        }
    }
}

/// Wait for one of the turns to run a child. The turn ends when it is dropped.
pub(crate) fn turn(deadline: Instant) -> Result<Turn, Refusal> {
    let turn = TURNS.take(deadline).ok_or(Refusal::Busy)?;
    if Instant::now() >= deadline {
        return Err(Refusal::Timeout);
    }
    Ok(turn)
}

/// What a child made of a file.
pub(crate) struct Told {
    pub(crate) info: Result<FormatInfo, Refusal>,
    pub(crate) diagnostic: Option<FileInfoDiagnostic>,
    /// The entries of the archive that the info, or its refusal, came from.
    /// Who asks for a client has to judge them before it answers.
    pub(crate) origins: Vec<EntryPath>,
}

/// Read `file`'s info in a child process.
pub(crate) fn info(
    _turn: &Turn,
    format: &Format,
    input: Input,
    deadline: Instant,
    tree: TreeEncoding,
) -> Result<Told, Refusal> {
    let request = Request::Info {
        format: format.name.into(),
        tree,
    };
    let limit = MAX_ANSWER_BYTES + usize::from(tree == TreeEncoding::Raw) * MAX_INFO_BYTES;
    let body = run(request, input, deadline, answer(limit))?;
    let answer: InfoAnswer = serde_json::from_slice(&body).map_err(|_| Refusal::Crashed)?;
    let (info, diagnostic) = match answer.outcome {
        InfoOutcome::Info(info) => (Ok(info), None),
        InfoOutcome::Malformed(diagnostic) => (Err(Refusal::Malformed), diagnostic),
        InfoOutcome::TooLarge => (Err(Refusal::TooLarge), None),
    };
    Ok(Told {
        info,
        diagnostic,
        origins: answer.origins,
    })
}

/// List a part of the archive in `file` in a child process.
pub(crate) fn list(
    _turn: &Turn,
    container: &Container,
    question: &Question,
    input: Input,
    deadline: Instant,
) -> Result<Listing, Refusal> {
    let request = Request::List {
        container: container.name.into(),
        question: question.clone(),
    };
    let body = run(request, input, deadline, answer(MAX_LISTING_BYTES))?;
    match serde_json::from_slice(&body) {
        Ok(ListAnswer::Listing(listing)) => Ok(listing),
        Ok(ListAnswer::TooLarge) => Err(Refusal::TooLarge),
        Ok(ListAnswer::Malformed) => Err(Refusal::Malformed),
        Ok(ListAnswer::Encrypted) => Err(Refusal::Encrypted),
        Err(_) => Err(Refusal::Crashed),
    }
}

/// Take the entry the steps lead to out of the archive in `input`, in a child
/// process. `room` is asked for room for its exact size, at most `most` bytes,
/// before any of it is kept here. Without room the server is busy, also when
/// the time ends while it is asked: by then the archive was read.
pub(crate) fn entry<R: Send + 'static>(
    _turn: &Turn,
    steps: Vec<Step>,
    most: u64,
    input: Input,
    deadline: Instant,
    room: impl FnOnce(u64) -> Option<R> + Send + 'static,
) -> Result<(Vec<u8>, R), Refusal> {
    let was_read = Arc::new(AtomicBool::new(false));
    let taken = was_read.clone();
    run(
        Request::Entry { steps, most },
        input,
        deadline,
        move |output| {
            let mut line = Vec::new();
            output
                .take(MAX_ENTRY_LINE)
                .read_until(b'\n', &mut line)
                .map_err(|_| Refusal::Crashed)?;
            let size = match serde_json::from_slice(&line) {
                Ok(EntryAnswer::Bytes(size)) if size <= most => size,
                Ok(EntryAnswer::Bytes(_)) | Err(_) => return Err(Refusal::Crashed),
                Ok(EntryAnswer::EntryTooLarge) => return Err(Refusal::EntryTooLarge),
                Ok(EntryAnswer::Encrypted) => return Err(Refusal::Encrypted),
                Ok(EntryAnswer::TooLarge) => return Err(Refusal::TooLarge),
                Ok(EntryAnswer::Malformed) => return Err(Refusal::Malformed),
            };
            taken.store(true, Ordering::Release);
            let room = room(size).ok_or(Refusal::Busy)?;
            let mut bytes = vec![0; size as usize];
            output
                .read_exact(&mut bytes)
                .map_err(|_| Refusal::Crashed)?;
            Ok((bytes, room))
        },
    )
    .map_err(|refusal| match refusal {
        Refusal::Timeout if was_read.load(Ordering::Acquire) => Refusal::Busy,
        refusal => refusal,
    })
}

/// Everything a child writes, at most `max_bytes`. An answer cut short by a
/// crash comes back as it is.
fn answer(
    max_bytes: usize,
) -> impl FnOnce(&mut dyn BufRead) -> Result<Vec<u8>, Refusal> + Send + 'static {
    move |output| {
        let mut body = Vec::new();
        output
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|_| Refusal::Crashed)?;
        if body.len() > max_bytes {
            return Err(Refusal::TooLarge);
        }
        Ok(body)
    }
}

/// Run one child. `read` gets what it writes after its protocol line, on a
/// thread of its own, and the child ends no later than this function returns.
fn run<T: Send + 'static>(
    request: Request,
    input: Input,
    deadline: Instant,
    read: impl FnOnce(&mut dyn BufRead) -> Result<T, Refusal> + Send + 'static,
) -> Result<T, Refusal> {
    let executable = crate::api::server_executable_path().ok_or(Refusal::Unavailable)?;
    let (stdin, bytes) = match input {
        Input::File(file) => (Stdio::from(file), None),
        Input::Bytes(bytes) => (Stdio::piped(), Some(bytes)),
    };
    let call = Call {
        piped: bytes.as_ref().map(|bytes| (**bytes).as_ref().len() as u64),
        request,
    };
    let call = serde_json::to_string(&call).map_err(|_| Refusal::Unavailable)?;
    let mut command = crate::noninteractive_process::command(executable);
    command
        .args([COMMAND, &call])
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::platform::git_job::configure(&mut command);
    // Whatever came after the turn was given may have used up the time.
    if Instant::now() >= deadline {
        return Err(Refusal::Timeout);
    }
    let mut child = KillOnDrop(command.spawn().map_err(|_| Refusal::Unavailable)?);
    let stdout = child.0.stdout.take().ok_or(Refusal::Unavailable)?;
    // Both threads end when the child does.
    if let Some(bytes) = bytes {
        let mut stdin = child.0.stdin.take().ok_or(Refusal::Unavailable)?;
        crate::thread_spawn::spawn_named("herdr-file-helper-input", move || {
            // A child that stopped reading says why itself.
            let _ = stdin.write_all((*bytes).as_ref());
        })
        .map_err(|_| Refusal::Unavailable)?;
    }
    let (send, answer) = mpsc::channel();
    crate::thread_spawn::spawn_named("herdr-file-helper", move || {
        let mut output = BufReader::new(stdout);
        let expected = protocol_line(PROTOCOL);
        let mut line = Vec::new();
        let spoken = (&mut output)
            .take(expected.len() as u64)
            .read_to_end(&mut line);
        let _ = send.send(match spoken {
            Err(_) => Err(Refusal::Crashed),
            Ok(_) if line != expected.as_bytes() => Err(Refusal::Unavailable),
            Ok(_) => read(&mut output),
        });
    })
    .map_err(|_| Refusal::Unavailable)?;
    match answer.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(answer) => answer,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(Refusal::Timeout),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(Refusal::Crashed),
    }
}

fn protocol_line(protocol: u32) -> String {
    format!("herdr file helper {protocol}\n")
}

/// The number a child says. A debug build can be told to say another one.
fn spoken_protocol() -> u32 {
    #[cfg(debug_assertions)]
    if let Some(protocol) = std::env::var("HERDR_TEST_FILE_HELPER_PROTOCOL")
        .ok()
        .and_then(|protocol| protocol.parse().ok())
    {
        return protocol;
    }
    PROTOCOL
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        crate::platform::git_job::kill(&mut self.0);
        let _ = self.0.wait();
    }
}

static TURNS: Turns = Turns {
    free: Mutex::new(HELPERS),
    freed: Condvar::new(),
};

struct Turns {
    free: Mutex<usize>,
    freed: Condvar,
}

pub(crate) struct Turn(&'static Turns);

impl Turns {
    fn take(&'static self, deadline: Instant) -> Option<Turn> {
        let free = self.free.lock().unwrap_or_else(PoisonError::into_inner);
        let left = deadline.saturating_duration_since(Instant::now());
        let (mut free, _) = self
            .freed
            .wait_timeout_while(free, left, |free| *free == 0)
            .unwrap_or_else(PoisonError::into_inner);
        *free = free.checked_sub(1)?;
        Some(Turn(self))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        self.0.freed.notify_one();
    }
}

/// The child's side: answer the one request in `args` about standard input.
pub(crate) fn run_child(args: &[String]) -> io::Result<()> {
    // Outlives no parent that died before it could kill this process.
    crate::thread_spawn::spawn_named("herdr-file-helper-limit", || {
        std::thread::sleep(TIME_LIMIT * 2);
        std::process::exit(1);
    })?;
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("herdr-file-helper-reader".into())
            .stack_size(READER_STACK_BYTES)
            .spawn_scoped(scope, || answer_call(args))?
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

fn answer_call(args: &[String]) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(protocol_line(spoken_protocol()).as_bytes())?;
    stdout.flush()?;
    let [call] = args else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let Call { piped, request } = serde_json::from_str(call)?;
    let mut source = source(piped)?;
    match request {
        Request::Info { format, tree } => {
            source.tree_encoding = tree;
            let format = formats()
                .find(|known| known.name == format)
                .ok_or(io::ErrorKind::InvalidInput)?;
            let outcome = match (format.read)(&mut source) {
                _ if source.overdrawn => InfoOutcome::TooLarge,
                Ok(mut info) => {
                    info.format = format.name.into();
                    drop_bad_pictures(&mut info);
                    let raw_tree = tree == TreeEncoding::Raw
                        && matches!(
                            info.parts.as_slice(),
                            [InfoPart::Tree {
                                contents: TreeContents::Text { .. },
                                ..
                            }]
                        );
                    if raw_tree || cut_to_fit(&mut info, MAX_INFO_BYTES)? {
                        InfoOutcome::Info(info)
                    } else {
                        InfoOutcome::TooLarge
                    }
                }
                Err(error) => InfoOutcome::Malformed(error.diagnostic.map(|data| *data)),
            };
            let answer = InfoAnswer {
                origins: source.origins,
                outcome,
            };
            serde_json::to_writer(&mut stdout, &answer)?;
        }
        Request::List {
            container,
            question,
        } => {
            let container = listing::container(&container).ok_or(io::ErrorKind::InvalidInput)?;
            let answer = match container.list(source, &question) {
                Ok(listing) => ListAnswer::Listing(listing),
                Err(Stop::Limit) => ListAnswer::TooLarge,
                Err(Stop::Invalid | Stop::Eof) => ListAnswer::Malformed,
                Err(Stop::Encrypted) => ListAnswer::Encrypted,
            };
            serde_json::to_writer(&mut stdout, &answer)?;
        }
        Request::Entry { steps, most } => {
            let (answer, bytes) = match entry::read(source, &steps, most) {
                Ok(bytes) => (EntryAnswer::Bytes(bytes.len() as u64), bytes),
                Err(unread) => {
                    let answer = match unread {
                        Unread::TooLarge => EntryAnswer::EntryTooLarge,
                        Unread::Archive(Stop::Encrypted) => EntryAnswer::Encrypted,
                        Unread::Archive(Stop::Limit) => EntryAnswer::TooLarge,
                        Unread::Archive(Stop::Invalid | Stop::Eof) => EntryAnswer::Malformed,
                    };
                    (answer, Vec::new())
                }
            };
            serde_json::to_writer(&mut stdout, &answer)?;
            stdout.write_all(b"\n")?;
            stdout.write_all(&bytes)?;
        }
    }
    stdout.flush()
}

/// The file on standard input, read into memory first when it is a pipe.
fn source(piped: Option<u64>) -> io::Result<Source> {
    let mut input = crate::platform::named_file::standard_input()?;
    let Some(size) = piped else {
        return Source::new(input);
    };
    let mut bytes = Vec::new();
    input.read_to_end(&mut bytes)?;
    if bytes.len() as u64 != size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Source::new(Cursor::new(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_with_no_time_left_is_a_timeout() {
        assert_eq!(turn(Instant::now()).err(), Some(Refusal::Timeout));
        assert!(turn(Instant::now() + TIME_LIMIT).is_ok());
    }
}
