//! Open a sign-in request for a tool's link while the tool is still running.

use std::cell::OnceCell;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::api::schema::PasswordRequestSignInParams;
use crate::askpass::{say, Call, RequestEnd};

use super::client::{self, Failure};
use super::run::{Input, Process, POLL_INTERVAL};
use super::sign_in_output::Transcript;

const LINK_TIMEOUT: Duration = Duration::from_secs(60);
const QUIET: Duration = Duration::from_secs(1);
const MAX_SETTLE: Duration = Duration::from_secs(3);

pub(crate) enum Stopped {
    NoLink,
    Signal(i32),
    ServerEnded,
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

    let result = loop {
        let polled = process.poll_cancellable(POLL_INTERVAL, |source, bytes| {
            if let Some(transcript) = &mut transcript {
                last_output = Instant::now();
                transcript.push(source, bytes);
            }
        });
        let signal = process.pending_stop_signal().map(Stopped::Signal);
        match polled {
            Ok(Some(status)) => break stopped.or(signal).map_or(Ok(status), Err),
            Ok(None) => {}
            Err(error) => break Err(stopped.or(signal).unwrap_or(Stopped::Program(error))),
        }
        if stopped.is_some() {
            continue;
        }
        let outcome = if signal.is_some() {
            signal
        } else if process.has_exited() {
            // Release the held request as soon as the leader exits, even
            // when there is still output to forward from its pipes.
            request = None;
            transcript = None;
            continue;
        } else if let Some(capture) = &transcript {
            let now = Instant::now();
            let claim = if capture.has_link() {
                let found = *first_link.get_or_insert(now);
                if !ready_to_open(now, last_output, found) {
                    continue;
                }
                let Some((link, words)) = capture.request_text() else {
                    continue;
                };
                Some(PasswordRequestSignInParams {
                    path: path_text.to_owned(),
                    argv: argv.to_vec(),
                    cwd: cwd_text.to_owned(),
                    link: link.to_owned(),
                    words,
                    code_back,
                })
            } else {
                first_link = None;
                if now < link_deadline {
                    continue;
                }
                None
            };
            // The output poll can finish after the tool has exited. Sample
            // again before asking or stopping it for a missing link.
            match process.leader_exited() {
                Ok(true) => {
                    transcript = None;
                    continue;
                }
                Ok(false) => {}
                Err(error) => break Err(Stopped::Program(error)),
            }
            if let Some(sign_in) = claim {
                let opened = Call::start(None).map_err(Failure::from).and_then(|new| {
                    client::open_sign_in(call.get_or_init(|| new), &socket, purpose, sign_in)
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
                Some(Stopped::NoLink)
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
                        RequestEnd::ServerEnded => Some(Stopped::ServerEnded),
                        RequestEnd::Answered(_) => Some(Stopped::Request(Failure::Unavailable)),
                    }
                }
                Err(failure) => Some(Stopped::Request(failure)),
            }
        } else {
            None
        };
        if let Some(reason) = process
            .pending_stop_signal()
            .map(Stopped::Signal)
            .or(outcome)
        {
            stopped = Some(reason);
            request = None;
            transcript = None;
            process.stop();
        }
    };
    let needs_newline = process.stderr_needs_newline();
    // Close the held socket before a diagnostic write can block.
    drop(request);
    drop(process);
    if needs_newline {
        say("");
    }
    result
}

fn ready_to_open(now: Instant, last_output: Instant, link_first_seen: Instant) -> bool {
    now.duration_since(last_output) >= QUIET || now.duration_since(link_first_seen) >= MAX_SETTLE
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_link_timeout_is_sixty_seconds_by_default() {
        assert!(std::env::var_os("HERDR_TEST_SIGN_IN_LINK_SECS").is_none());
        assert_eq!(link_timeout(), Duration::from_secs(60));
    }

    #[test]
    fn sign_in_settlement_waits_for_one_full_second_of_quiet() {
        let link = Instant::now();
        let last_output = link + Duration::from_millis(500);
        assert!(!ready_to_open(
            last_output + Duration::from_millis(999),
            last_output,
            link,
        ));
        assert!(ready_to_open(
            last_output + Duration::from_secs(1),
            last_output,
            link,
        ));
    }

    #[test]
    fn sign_in_settlement_opens_at_three_seconds_during_output() {
        let link = Instant::now();
        let last_output = link + Duration::from_millis(2900);
        assert!(!ready_to_open(
            link + Duration::from_millis(2999),
            last_output,
            link
        ));
        assert!(ready_to_open(
            link + Duration::from_secs(3),
            last_output,
            link
        ));
    }
}
