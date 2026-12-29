//! Open a sign-in request for a tool's link while the tool is still running.

use std::cell::OnceCell;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::api::schema::PasswordRequestSignInParams;
use crate::askpass::{Call, RequestEnd};

use super::client::{self, Failure};
use super::run::{Input, Process, POLL_INTERVAL};
use super::sign_in_output::Transcript;

const LINK_TIMEOUT: Duration = Duration::from_secs(60);
const QUIET: Duration = Duration::from_secs(1);
const MAX_SETTLE: Duration = Duration::from_secs(3);

pub(crate) enum Stopped {
    NoLink,
    Request(Failure),
    Start(io::Error),
    Program(io::Error),
}

pub(crate) fn run(
    path: &Path,
    argv: &[String],
    cwd: &Path,
    purpose: Option<&str>,
    code_back: bool,
) -> Result<i32, Stopped> {
    let socket = client::sign_in_socket().map_err(Stopped::Request)?;
    let (Some(path_text), Some(cwd_text)) = (path.to_str(), cwd.to_str()) else {
        return Err(Stopped::Start(io::Error::new(
            io::ErrorKind::InvalidInput,
            "program and directory paths must be UTF-8",
        )));
    };
    let input = if code_back {
        Input::Pipe
    } else {
        Input::Caller
    };
    let os_argv: Vec<_> = argv.iter().map(OsString::from).collect();
    let mut process =
        Process::start(path, &os_argv, cwd, Vec::new(), input).map_err(Stopped::Start)?;

    let started = Instant::now();
    let link_deadline = started + link_timeout();
    let mut last_output = started;
    let mut first_link = None;
    let mut transcript = Some(Transcript::default());
    let call = OnceCell::new();
    let mut request = None;
    let mut stopped = None;

    loop {
        let polled = process.poll(POLL_INTERVAL, |source, bytes| {
            if let Some(transcript) = &mut transcript {
                last_output = Instant::now();
                transcript.push(source, bytes);
            }
        });
        match polled {
            Ok(Some(status)) => return stopped.map_or(Ok(status), Err),
            Ok(None) => {}
            Err(error) => return Err(stopped.unwrap_or(Stopped::Program(error))),
        }
        if process.has_exited() {
            // Release the held request as soon as the leader exits, even
            // when there is still output to forward from its pipes.
            request = None;
            transcript = None;
            continue;
        }

        let outcome = if let Some(capture) = &transcript {
            let now = Instant::now();
            if capture.has_link() {
                let found = *first_link.get_or_insert(now);
                if now.duration_since(last_output) < QUIET && now.duration_since(found) < MAX_SETTLE
                {
                    continue;
                }
                let Some((link, words)) = capture.request_text() else {
                    continue;
                };
                let opened = Call::start(None).map_err(Failure::from).and_then(|new| {
                    client::open_sign_in(
                        call.get_or_init(|| new),
                        &socket,
                        purpose,
                        PasswordRequestSignInParams {
                            path: path_text.to_owned(),
                            argv: argv.to_vec(),
                            cwd: cwd_text.to_owned(),
                            link: link.to_owned(),
                            words,
                            code_back,
                        },
                    )
                });
                transcript = None;
                match opened {
                    Ok(opened) => {
                        request = Some(opened);
                        None
                    }
                    Err(failure) => Some(Stopped::Request(failure)),
                }
            } else {
                first_link = None;
                (now >= link_deadline).then_some(Stopped::NoLink)
            }
        } else if let Some(held) = &mut request {
            match held.poll() {
                Ok(None) => None,
                Ok(Some(end)) => {
                    request = None;
                    match end {
                        RequestEnd::Answered(code) if code_back => {
                            process.write_line(&code).err().map(Stopped::Program)
                        }
                        RequestEnd::Declined => Some(Stopped::Request(Failure::Declined)),
                        RequestEnd::Expired => Some(Stopped::Request(Failure::Expired)),
                        RequestEnd::PaneClosed => Some(Stopped::Request(Failure::PaneClosed)),
                        RequestEnd::ServerEnded | RequestEnd::Answered(_) => {
                            Some(Stopped::Request(Failure::Unavailable))
                        }
                    }
                }
                Err(failure) => Some(Stopped::Request(failure)),
            }
        } else {
            None
        };
        if let Some(reason) = outcome {
            stopped = Some(reason);
            request = None;
            transcript = None;
            process.stop();
        }
    }
}

fn link_timeout() -> Duration {
    if cfg!(debug_assertions) {
        let seconds = std::env::var("HERDR_TEST_SIGN_IN_LINK_SECS")
            .ok()
            .and_then(|text| text.parse().ok());
        if let Some(seconds @ 1..=59) = seconds {
            return Duration::from_secs(seconds);
        }
    }
    LINK_TIMEOUT
}
