//! The helper process: this program run once more, for one request about one file.
//!
//! The child gets the open file as its standard input and never a path. It
//! answers on its standard output: a line naming its protocol, then the answer.
//! The parent bounds how long it waits and how much it reads, and kills a
//! child that overruns either.

use std::io::{self, Read as _, Write as _};
use std::process::{Child, Stdio};
use std::sync::{mpsc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::listing::{self, Container, EntryPath, Listing, Question};
use super::{cut_to_fit, drop_bad_pictures, formats, Format, Source, MAX_INFO_BYTES, MAX_ORIGINS};
use crate::api::named_files::archive::Stop;
use crate::api::schema::FormatInfo;

/// The hidden subcommand a child runs.
pub(crate) const COMMAND: &str = "file-helper";
/// How long a whole request may take, the wait for a turn included.
pub(crate) const TIME_LIMIT: Duration = Duration::from_secs(5);
/// How many helpers one process runs at once.
const HELPERS: usize = 2;
/// The most one entry's path takes with its facts: the longest, with each byte
/// of its text and its spelling escaped and its stored bytes as numbers.
const MAX_ENTRY_BYTES: usize = (6 + 6 + 4) * listing::MAX_PATH_BYTES + 512;
const MAX_LISTING_BYTES: usize = listing::MAX_ENTRIES * MAX_ENTRY_BYTES;
/// The answer's own JSON around the info has room in an entry's.
const MAX_ANSWER_BYTES: usize = MAX_INFO_BYTES + (MAX_ORIGINS + 1) * MAX_ENTRY_BYTES;

/// The shape of the conversation. Raise it whenever a request or an answer
/// below changes shape, [`FormatInfo`] included: a server may start a program
/// that was replaced under it, and must not misread its answer.
const PROTOCOL: u32 = 6;

/// What a child is asked, passed as one JSON argument.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Request {
    /// Read the file's info with the named format's reader.
    Info { format: String },
    /// List a folder of the archive, or search it by name.
    List {
        container: String,
        question: Question,
    },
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
    Malformed,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    Busy,
    Timeout,
    TooLarge,
    Malformed,
    Crashed,
    Unavailable,
    /// An archive hides its names behind a password.
    Encrypted,
}

impl Refusal {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Busy => "file_busy",
            Self::Timeout => "info_timeout",
            Self::TooLarge => "info_too_large",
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
            Self::Malformed => "the file does not read as its format",
            Self::Crashed => "the format reader stopped",
            Self::Unavailable => "the file helper is missing or is another program",
            Self::Encrypted => "the archive hides its names behind a password",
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
#[derive(Clone)]
pub(crate) struct Told {
    pub(crate) info: Result<FormatInfo, Refusal>,
    /// The entries of the archive that the info, or its refusal, came from.
    /// Who asks for a client has to judge them before it answers.
    pub(crate) origins: Vec<EntryPath>,
}

/// Read `file`'s info in a child process.
pub(crate) fn info(
    _turn: &Turn,
    format: &Format,
    file: std::fs::File,
    deadline: Instant,
) -> Result<Told, Refusal> {
    let request = Request::Info {
        format: format.name.into(),
    };
    let body = run(&request, file, deadline, MAX_ANSWER_BYTES)?;
    let answer: InfoAnswer = serde_json::from_slice(&body).map_err(|_| Refusal::Crashed)?;
    Ok(Told {
        info: match answer.outcome {
            InfoOutcome::Info(info) => Ok(info),
            InfoOutcome::Malformed => Err(Refusal::Malformed),
            InfoOutcome::TooLarge => Err(Refusal::TooLarge),
        },
        origins: answer.origins,
    })
}

/// List a part of the archive in `file` in a child process.
pub(crate) fn list(
    _turn: &Turn,
    container: &Container,
    question: Question,
    file: std::fs::File,
    deadline: Instant,
) -> Result<Listing, Refusal> {
    let request = Request::List {
        container: container.name.into(),
        question,
    };
    let body = run(&request, file, deadline, MAX_LISTING_BYTES)?;
    match serde_json::from_slice(&body) {
        Ok(ListAnswer::Listing(listing)) => Ok(listing),
        Ok(ListAnswer::TooLarge) => Err(Refusal::TooLarge),
        Ok(ListAnswer::Malformed) => Err(Refusal::Malformed),
        Ok(ListAnswer::Encrypted) => Err(Refusal::Encrypted),
        Err(_) => Err(Refusal::Crashed),
    }
}

/// Run one child to its end. Gives everything it wrote after its protocol line,
/// at most `max_bytes`; an answer cut short by a crash comes back as it is.
fn run(
    request: &Request,
    file: std::fs::File,
    deadline: Instant,
    max_bytes: usize,
) -> Result<Vec<u8>, Refusal> {
    let executable = crate::api::server_executable_path().ok_or(Refusal::Unavailable)?;
    let request = serde_json::to_string(request).map_err(|_| Refusal::Unavailable)?;
    let mut command = crate::noninteractive_process::command(executable);
    command
        .args([COMMAND, &request])
        .stdin(Stdio::from(file))
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::platform::git_job::configure(&mut command);
    // Whatever came after the turn was given may have used up the time.
    if Instant::now() >= deadline {
        return Err(Refusal::Timeout);
    }
    let mut child = KillOnDrop(command.spawn().map_err(|_| Refusal::Unavailable)?);
    let stdout = child.0.stdout.take().ok_or(Refusal::Unavailable)?;

    let protocol_line = protocol_line(PROTOCOL);
    let limit = protocol_line.len() + max_bytes;
    let (send, answer) = mpsc::channel();
    // Ends when the child does, which is no later than this function's return.
    crate::thread_spawn::spawn_named("herdr-file-helper", move || {
        let mut bytes = Vec::new();
        let read = stdout.take(limit as u64 + 1).read_to_end(&mut bytes);
        let _ = send.send(read.map(|_| bytes));
    })
    .map_err(|_| Refusal::Unavailable)?;
    let bytes = answer
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| Refusal::Timeout)?
        .map_err(|_| Refusal::Crashed)?;
    let body = bytes
        .strip_prefix(protocol_line.as_bytes())
        .ok_or(Refusal::Unavailable)?;
    if body.len() > max_bytes {
        return Err(Refusal::TooLarge);
    }
    Ok(body.to_vec())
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
    let mut stdout = io::stdout().lock();
    stdout.write_all(protocol_line(spoken_protocol()).as_bytes())?;
    stdout.flush()?;
    let [request] = args else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    match serde_json::from_str(request)? {
        Request::Info { format } => {
            let format = formats()
                .find(|known| known.name == format)
                .ok_or(io::ErrorKind::InvalidInput)?;
            let file = crate::platform::named_file::standard_input()?;
            let mut source = Source::new(file)?;
            let outcome = match (format.read)(&mut source) {
                _ if source.overdrawn => InfoOutcome::TooLarge,
                Ok(mut info) => {
                    info.format = format.name.into();
                    drop_bad_pictures(&mut info);
                    if cut_to_fit(&mut info, MAX_INFO_BYTES)? {
                        InfoOutcome::Info(info)
                    } else {
                        InfoOutcome::TooLarge
                    }
                }
                Err(super::Malformed) => InfoOutcome::Malformed,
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
            let file = crate::platform::named_file::standard_input()?;
            let answer = match container.list(Source::new(file)?, &question) {
                Ok(listing) => ListAnswer::Listing(listing),
                Err(Stop::Limit) => ListAnswer::TooLarge,
                Err(Stop::Invalid | Stop::Eof) => ListAnswer::Malformed,
                Err(Stop::Encrypted) => ListAnswer::Encrypted,
            };
            serde_json::to_writer(&mut stdout, &answer)?;
        }
    }
    stdout.flush()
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
