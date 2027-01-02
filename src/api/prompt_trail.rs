//! Serving `pane.prompt_trail`, `pane.turn_index` and `pane.preface`
//! through one bounded read.
//!
//! Reading a session record means opening a file, walking it and parsing
//! it, which is not work the app thread — driving PTYs, rendering, and
//! every other queued request — should be doing on a client's behalf. So
//! the request is answered here on the connection thread, exactly as the
//! place lookup is. The only thing the app is asked for is the pane's own
//! identity and the session it reports, which it already holds in memory,
//! through the `pane.get` it already answers.
//!
//! One deadline covers the whole request: the wait for a turn, the ask to
//! the app, and the read. Inside it the ask carries its own shorter bound,
//! so a silent app spends that rather than the request. Two reads run at a
//! time per server, and the turn is held by the blocking task rather than by
//! the request waiting on it. One job makes inline picture copies at a
//! time, with a separate permit and a blocking slot of its own. The text
//! trail is ready before picture work starts, within the same deadline.
//!
//! A pane with no trail is not a failure. No session, a harness this does
//! not read, a record that is not on this desk or cannot be read within
//! its bounds: each is answered as a trail of `null` with the reason, and
//! the client reads the pane's screen instead. Only an unknown pane and an
//! unreachable app are errors.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tokio::runtime::Runtime;
use tokio::sync::Semaphore;

use crate::api::schema::{
    AgentSessionInfo, ErrorResponse, Method, PanePrefaceParams, PanePromptTrailParams,
    PaneReadParams, PaneTarget, Preface, PrefaceReason, PromptTrail, PromptTrailAgent,
    PromptTrailReason, ReadFormat, ReadSource, Request, ResponseResult, SuccessResponse,
    TrailPicture, TurnIndex,
};
use crate::api::ApiRequestSender;
use crate::prompt_trail::TrailWithPictureSources;

/// How long a whole trail request may take before it gives up.
const TRAIL_DEADLINE: Duration = Duration::from_secs(5);

/// Trail reads allowed to run at once in this process.
const CONCURRENT_TRAILS: usize = 2;
const CONCURRENT_PICTURE_JOBS: usize = 1;

static PICTURE_JOBS: Semaphore = Semaphore::const_new(CONCURRENT_PICTURE_JOBS);

/// How long the app gets to name the pane. Shorter than the whole
/// request's deadline, so a silent app is the inner bound rather than the
/// thing that spends the request.
const PANE_TIMEOUT: Duration = Duration::from_secs(2);

/// Where one trail is to be read from.
///
/// Production fills this from the running server and the real home; a test
/// hands over a fixture, which is what keeps the tests off the machine's
/// own desk.
pub(super) struct Sources<T: RecordOutput = PromptTrail> {
    /// Asks the app which pane this is and what session it reports, as the
    /// raw response the app answered with. Held as something still to do,
    /// not something already done, because asking the app blocks and every
    /// part of a request belongs inside the same deadline and the same
    /// turn.
    pub pane: Box<dyn FnOnce() -> String + Send>,
    /// Home directory the records are filed under.
    pub home: Option<PathBuf>,
    /// Reads one record into a trail. Production walks the file; a test
    /// hands over a reader it controls, so a read that outlives the
    /// deadline can be staged without a record the size of the bound.
    pub record: RecordReader<T>,
}

/// Which pane a request turned out to be about.
///
/// Published out of the read as soon as the app names it, so a read that
/// then outruns the deadline can still answer for that pane rather than
/// failing the request. A pane with an unreadable record is an ordinary
/// answer; a request that never learned which pane it was about is not.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PaneIdentity {
    pane_id: String,
    terminal_id: String,
}

type SeenPane = Arc<std::sync::Mutex<Option<PaneIdentity>>>;

/// Reads one record into a trail.
type RecordReader<T = PromptTrail> = Box<
    dyn FnOnce(&std::path::Path, PromptTrailAgent) -> Result<T, <T as RecordOutput>::Reason> + Send,
>;

/// What one request has to say, before it is encoded.
enum Answer<T: RecordOutput = PromptTrail> {
    /// The pane, and its trail or the reason it has none.
    Trail {
        pane_id: String,
        terminal_id: String,
        trail: Option<T>,
        reason: Option<T::Reason>,
    },
    /// The request could not be answered at all: an unknown pane, or an
    /// app that never spoke.
    Refused { code: String, message: String },
}

/// Answer `pane.prompt_trail` for one request.
pub(super) fn handle_prompt_trail(
    request_id: String,
    params: &PanePromptTrailParams,
    api_tx: &ApiRequestSender,
) -> String {
    if params.pane_id.trim().is_empty() {
        return crate::api::server::error_response_json(
            request_id,
            "invalid_params",
            "pane_id must not be empty".into(),
        );
    }

    let api_tx = api_tx.clone();
    let pane_id = params.pane_id.clone();
    let pane = Box::new(move || ask_for_pane(&pane_id, &api_tx));
    let home = crate::worktree::home_dir();
    if params.pictures {
        respond_with_pictures(
            request_id,
            Sources {
                pane,
                home,
                record: Box::new(crate::prompt_trail::read_for_pictures),
            },
            TRAIL_DEADLINE,
        )
    } else {
        respond(
            request_id,
            Sources {
                pane,
                home,
                record: Box::new(crate::prompt_trail::read),
            },
        )
    }
}

fn respond<T: RecordOutput>(request_id: String, sources: Sources<T>) -> String {
    encode(request_id, blocking_trail(TRAIL_DEADLINE, sources))
}

fn respond_with_pictures(
    request_id: String,
    sources: Sources<TrailWithPictureSources>,
    timeout: Duration,
) -> String {
    let deadline = Instant::now() + timeout;
    let mut answer = blocking_trail(timeout, sources);
    if let Answer::Trail {
        trail: Some(read), ..
    } = &mut answer
    {
        let sources = std::mem::take(&mut read.sources);
        if let (Some(runtime), Some(pictures)) = (
            runtime().filter(|_| !sources.is_empty()),
            read.trail.pictures.as_mut(),
        ) {
            runtime.block_on(collect_pictures(deadline, sources.copies(), pictures));
        }
    }
    encode(request_id, answer)
}

async fn collect_pictures(
    deadline: Instant,
    copies: impl Iterator<Item = TrailPicture> + Send + 'static,
    pictures: &mut Vec<TrailPicture>,
) {
    // Keep copies delivered before the deadline even if a later one stalls.
    let _ = tokio::time::timeout_at(deadline.into(), async {
        let Ok(permit) = PICTURE_JOBS.acquire().await else {
            return;
        };
        if Instant::now() >= deadline {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            for picture in copies {
                if tx.send(picture).is_err() {
                    break;
                }
            }
        });
        while let Some(picture) = rx.recv().await {
            pictures.push(picture);
        }
    })
    .await;
}

fn encode<T: RecordOutput>(request_id: String, answer: Answer<T>) -> String {
    let result = match answer {
        Answer::Trail {
            pane_id,
            terminal_id,
            trail,
            reason,
        } => T::response(pane_id, terminal_id, trail, reason),
        Answer::Refused { code, message } => {
            return crate::api::server::error_response_json(request_id, &code, message)
        }
    };
    serde_json::to_string(&SuccessResponse {
        id: request_id.clone(),
        result,
    })
    .unwrap_or_else(|_| {
        crate::api::server::error_response_json(
            request_id,
            "internal_error",
            "failed to encode response".into(),
        )
    })
}

/// Ask the app which pane this is. This is the only part of a trail the
/// app thread ever runs, and it reads state already in memory.
fn ask_for_pane(pane_id: &str, api_tx: &ApiRequestSender) -> String {
    crate::api::server::dispatch_to_app_with_timeout(
        Request {
            id: "internal:prompt_trail:pane".into(),
            method: Method::PaneGet(PaneTarget {
                pane_id: pane_id.to_string(),
            }),
        },
        api_tx,
        Some(PANE_TIMEOUT),
    )
}

/// The runtime the bounded part of a trail runs on.
///
/// The API server's connections are plain threads started before the app's
/// runtime exists, so a trail brings its own rather than borrowing one it
/// cannot be sure is there. It is built once, on the first trail a process
/// serves.
fn runtime() -> Option<&'static Runtime> {
    static RUNTIME: OnceLock<Option<Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(CONCURRENT_TRAILS)
                // Give every admitted read and picture job a blocking slot.
                .max_blocking_threads(CONCURRENT_TRAILS + CONCURRENT_PICTURE_JOBS)
                .thread_name("herdr-prompt-trail")
                .enable_all()
                .build()
                .ok()
        })
        .as_ref()
}

fn permits() -> &'static Arc<Semaphore> {
    static PERMITS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    PERMITS.get_or_init(|| Arc::new(Semaphore::new(CONCURRENT_TRAILS)))
}

/// Run one trail to completion from a blocking thread, whole.
///
/// The deadline starts here and covers everything: waiting for a turn,
/// asking the app, and reading the record.
fn blocking_trail<T: RecordOutput>(deadline: Duration, sources: Sources<T>) -> Answer<T> {
    let Some(runtime) = runtime() else {
        return unavailable("no runtime to read a prompt trail on");
    };
    let seen: SeenPane = Arc::new(std::sync::Mutex::new(None));
    runtime.block_on(within_deadline(
        deadline,
        trail(sources, Arc::clone(&seen)),
        &seen,
    ))
}

/// Hold one trail to its deadline.
///
/// What running out of time means depends on how far the request got. Once
/// the app has named the pane, a read still going is a record this server
/// could not read in the time it allows itself, which is one of the
/// ordinary reasons a pane has no trail. Before that, the request never
/// learned which pane it was about, and there is nothing to answer for.
async fn within_deadline<T: RecordOutput>(
    deadline: Duration,
    work: impl std::future::Future<Output = Answer<T>>,
    seen: &SeenPane,
) -> Answer<T> {
    match tokio::time::timeout(deadline, work).await {
        Ok(answer) => answer,
        Err(_) => match seen.lock().ok().and_then(|pane| pane.clone()) {
            Some(pane) => Answer::Trail {
                pane_id: pane.pane_id,
                terminal_id: pane.terminal_id,
                trail: None,
                reason: Some(PromptTrailReason::Unreadable.into()),
            },
            None => unavailable("timed out reading the prompt trail"),
        },
    }
}

fn unavailable<T: RecordOutput>(message: &str) -> Answer<T> {
    Answer::Refused {
        code: "server_unavailable".into(),
        message: message.into(),
    }
}

async fn trail<T: RecordOutput>(sources: Sources<T>, seen: SeenPane) -> Answer<T> {
    // A queue rather than a refusal: a caller that arrives third waits its
    // turn instead of adding to the load, and gives up when the deadline
    // above says so.
    let Ok(permit) = Arc::clone(permits()).acquire_owned().await else {
        return unavailable("no turn to read a prompt trail in");
    };
    read(permit, sources, seen).await
}

/// The blocking half of a trail: ask the app, find the record, read it.
///
/// The turn travels into the closure rather than staying with the request
/// that started it. A blocking task cannot be cancelled, so a request that
/// gives up at its deadline leaves this read running — and the place it
/// was counted in stays taken until the read itself is over, which is what
/// keeps the number of reads in flight at the bound instead of the number
/// of requests still waiting.
async fn read<T: RecordOutput>(
    permit: tokio::sync::OwnedSemaphorePermit,
    sources: Sources<T>,
    seen: SeenPane,
) -> Answer<T> {
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let Sources { pane, home, record } = sources;
        answer_from(&pane(), home.as_deref(), record, &seen)
    })
    .await
    .unwrap_or_else(|_| unavailable("the prompt trail read did not finish"))
}

/// Turn the app's answer about a pane into this request's answer.
fn answer_from<T: RecordOutput>(
    pane_response: &str,
    home: Option<&std::path::Path>,
    record: impl FnOnce(&std::path::Path, PromptTrailAgent) -> Result<T, T::Reason>,
    seen: &SeenPane,
) -> Answer<T> {
    let pane = match serde_json::from_str::<SuccessResponse>(pane_response) {
        Ok(response) => match response.result {
            ResponseResult::PaneInfo { pane } => pane,
            _ => return unavailable("the app answered something other than a pane"),
        },
        // The app's own refusal is this request's refusal, unchanged: an
        // unknown pane reads the same here as it does anywhere else.
        Err(_) => {
            return match serde_json::from_str::<ErrorResponse>(pane_response) {
                Ok(response) => Answer::Refused {
                    code: response.error.code,
                    message: response.error.message,
                },
                Err(_) => unavailable("the app answered nothing a pane could be read from"),
            }
        }
    };

    // Said before the record is opened, so a read that outruns the deadline
    // still has a pane to answer for.
    if let Ok(mut identity) = seen.lock() {
        *identity = Some(PaneIdentity {
            pane_id: pane.pane_id.clone(),
            terminal_id: pane.terminal_id.clone(),
        });
    }

    let (trail, reason) = match trail_for(pane.agent_session.as_ref(), home, record) {
        Ok(trail) => (Some(trail), None),
        Err(reason) => (None, Some(reason)),
    };
    Answer::Trail {
        pane_id: pane.pane_id,
        terminal_id: pane.terminal_id,
        trail,
        reason,
    }
}

/// The trail one pane's reported session leads to, or why there is none.
fn trail_for<T: RecordOutput>(
    session: Option<&AgentSessionInfo>,
    home: Option<&std::path::Path>,
    record: impl FnOnce(&std::path::Path, PromptTrailAgent) -> Result<T, T::Reason>,
) -> Result<T, T::Reason> {
    let session = session.ok_or(PromptTrailReason::NoSession)?;
    let agent = crate::prompt_trail::trail_agent(&session.agent)
        .ok_or(PromptTrailReason::UnsupportedAgent)?;
    if !T::supports(agent) {
        return Err(PromptTrailReason::UnsupportedAgent.into());
    }
    let path = crate::prompt_trail::record_path(
        home,
        agent,
        session.kind,
        &session.value,
        session.record_path.as_deref(),
    )
    .ok_or(PromptTrailReason::NoRecord)?;
    record(&path, agent)
}

/// Output-specific policy, sharing lookup, deadline, runtime and permits.
pub(super) trait RecordOutput: Send + 'static {
    /// Why a pane has none of this output: the prompt trail's reasons, or
    /// more of an output's own.
    type Reason: From<PromptTrailReason> + Send + 'static;
    fn supports(agent: PromptTrailAgent) -> bool;
    fn response(
        pane_id: String,
        terminal_id: String,
        value: Option<Self>,
        reason: Option<Self::Reason>,
    ) -> ResponseResult
    where
        Self: Sized;
}

impl RecordOutput for PromptTrail {
    type Reason = PromptTrailReason;
    fn supports(agent: PromptTrailAgent) -> bool {
        let _ = agent;
        true
    }
    fn response(
        pane_id: String,
        terminal_id: String,
        trail: Option<Self>,
        reason: Option<PromptTrailReason>,
    ) -> ResponseResult {
        ResponseResult::PromptTrail {
            pane_id,
            terminal_id,
            trail,
            reason,
        }
    }
}

impl RecordOutput for TrailWithPictureSources {
    type Reason = PromptTrailReason;
    fn supports(agent: PromptTrailAgent) -> bool {
        PromptTrail::supports(agent)
    }
    fn response(
        pane_id: String,
        terminal_id: String,
        read: Option<Self>,
        reason: Option<PromptTrailReason>,
    ) -> ResponseResult {
        PromptTrail::response(pane_id, terminal_id, read.map(|read| read.trail), reason)
    }
}

impl RecordOutput for TurnIndex {
    type Reason = PromptTrailReason;
    fn supports(agent: PromptTrailAgent) -> bool {
        matches!(agent, PromptTrailAgent::Pi | PromptTrailAgent::Agy)
    }
    fn response(
        pane_id: String,
        terminal_id: String,
        index: Option<Self>,
        reason: Option<PromptTrailReason>,
    ) -> ResponseResult {
        ResponseResult::TurnIndex {
            pane_id,
            terminal_id,
            index,
            reason,
        }
    }
}

pub(super) fn handle_turn_index(
    request_id: String,
    params: &PaneTarget,
    api_tx: &ApiRequestSender,
) -> String {
    if params.pane_id.trim().is_empty() {
        return crate::api::server::error_response_json(
            request_id,
            "invalid_params",
            "pane_id must not be empty".into(),
        );
    }
    let api_tx = api_tx.clone();
    let pane_id = params.pane_id.clone();
    respond(
        request_id,
        Sources {
            pane: Box::new(move || ask_for_pane(&pane_id, &api_tx)),
            home: crate::worktree::home_dir(),
            record: Box::new(crate::turn_index::read),
        },
    )
}

impl RecordOutput for Preface {
    type Reason = PrefaceReason;
    fn supports(agent: PromptTrailAgent) -> bool {
        crate::preface::reader_for(agent).is_some()
    }
    fn response(
        pane_id: String,
        terminal_id: String,
        preface: Option<Self>,
        reason: Option<PrefaceReason>,
    ) -> ResponseResult {
        crate::logging::api_preface_answered(
            reason.map(prefacereason_code),
            preface.as_ref().map_or(0, |preface| preface.turns.len()),
            preface.as_ref().map_or(0, |preface| preface.omitted),
        );
        ResponseResult::Preface {
            pane_id,
            terminal_id,
            preface,
            reason,
        }
    }
}

/// The wire name of a reason, which is all a log ever says about a preface
/// besides how many turns it carried.
fn prefacereason_code(reason: PrefaceReason) -> &'static str {
    match reason {
        PrefaceReason::NoSession => "no_session",
        PrefaceReason::UnsupportedAgent => "unsupported_agent",
        PrefaceReason::NoRecord => "no_record",
        PrefaceReason::Unreadable => "unreadable",
        PrefaceReason::SeamNotFound => "seam_not_found",
        PrefaceReason::NothingAbove => "nothing_above",
    }
}

/// Lines of the client's held screen a preface request may anchor with.
const MAX_TOP_LINES: usize = 64;

/// Answer `pane.preface` for one request.
pub(super) fn handle_preface(
    request_id: String,
    params: &PanePrefaceParams,
    api_tx: &ApiRequestSender,
) -> String {
    if params.pane_id.trim().is_empty() {
        return crate::api::server::error_response_json(
            request_id,
            "invalid_params",
            "pane_id must not be empty".into(),
        );
    }
    if params.top_offset.is_some() != params.top_lines.is_some() {
        return crate::api::server::error_response_json(
            request_id,
            "invalid_params",
            "top_offset and top_lines must both be set or both be null".into(),
        );
    }
    if params
        .top_lines
        .as_ref()
        .is_some_and(|lines| !(1..=MAX_TOP_LINES).contains(&lines.len()))
    {
        return crate::api::server::error_response_json(
            request_id,
            "invalid_params",
            format!("top_lines must hold 1 to {MAX_TOP_LINES} lines"),
        );
    }
    respond(
        request_id,
        preface_sources(params, api_tx, crate::worktree::home_dir()),
    )
}

/// Where one preface is read from: the app for the pane and its screen,
/// and the records filed under `home`.
fn preface_sources(
    params: &PanePrefaceParams,
    api_tx: &ApiRequestSender,
    home: Option<PathBuf>,
) -> Sources<Preface> {
    let pane_api_tx = api_tx.clone();
    let read_api_tx = api_tx.clone();
    let pane_id = params.pane_id.clone();
    let read_pane_id = params.pane_id.clone();
    let params = params.clone();
    Sources {
        pane: Box::new(move || ask_for_pane(&pane_id, &pane_api_tx)),
        home,
        record: Box::new(move |path, agent| {
            preface_from(path, agent, &params, |min_lines, styled| {
                ask_for_span(&read_pane_id, min_lines, styled, &read_api_tx)
            })
        }),
    }
}

/// The preface one record and one screen give.
fn preface_from(
    path: &std::path::Path,
    agent: PromptTrailAgent,
    params: &PanePrefaceParams,
    span: impl FnOnce(usize, bool) -> Option<crate::preface::seam::Span>,
) -> Result<Preface, PrefaceReason> {
    let read = crate::preface::read(path, agent)?;
    let evidence = crate::preface::reader_for(agent)
        .map(|reader| crate::preface::seam::PromptEvidence {
            markers: reader.prompt_markers(),
            background: reader.prompt_background(),
            editor_box: reader.editor_box(),
        })
        .unwrap_or_default();
    let fallback_session_id = match agent {
        PromptTrailAgent::Agy => crate::preface::agy::session_id(path),
        _ => None,
    };
    let fallback_session_id = fallback_session_id.as_deref().unwrap_or_else(|| {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
    });
    crate::preface::seam::preface(
        crate::preface::agent_name(agent),
        fallback_session_id,
        &read,
        crate::preface::seam::Top {
            offset: params.top_offset,
            lines: params.top_lines.as_deref(),
        },
        params.max_turns,
        evidence,
        |min_lines| span(min_lines, evidence.background.is_some()),
    )
}

/// Ask the app for the pane's recent history as one span: the offset pages
/// a client reads, read by the app from one state of the terminal. Anything
/// but such a read is no screen to place a seam on.
/// `styled` keeps the screen's styling, for a harness whose prompts are
/// told apart by it.
fn ask_for_span(
    pane_id: &str,
    min_lines: usize,
    styled: bool,
    api_tx: &ApiRequestSender,
) -> Option<crate::preface::seam::Span> {
    let response = crate::api::server::dispatch_to_app_with_timeout(
        Request {
            id: "internal:preface:read".into(),
            method: Method::PaneRead(PaneReadParams {
                pane_id: pane_id.to_string(),
                source: ReadSource::RecentUnwrapped,
                lines: Some(crate::preface::seam::PAGE_LINES),
                format: if styled {
                    ReadFormat::Ansi
                } else {
                    ReadFormat::Text
                },
                named_files: false,
                named_commits: false,
                named_folders: false,
                prompt_pictures: false,
                named_files_capture: None,
                strip_ansi: !styled,
                intent: crate::api::schema::ReadIntent::Passive,
                span: Some(crate::api::schema::ReadSpan {
                    min_lines,
                    max_lines: crate::preface::seam::MAX_SCREEN_LINES,
                }),
                offset_from_bottom: None,
                continuity: false,
                continue_from: None,
            }),
        },
        api_tx,
        Some(PANE_TIMEOUT),
    );
    match serde_json::from_str::<SuccessResponse>(&response)
        .ok()?
        .result
    {
        ResponseResult::PaneRead { read } => Some(crate::preface::seam::Span {
            text: read.text,
            has_more: read.has_more?,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_resume::AgentSessionRefKind;
    use crate::api::schema::{AgentStatus, PaneInfo, PromptTrailAgent, TurnEnd, TurnStart};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A throwaway home holding real records, so what a trail finds is
    /// answered by a filesystem rather than by a stub, and never by the
    /// desk the test is running on.
    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "herdr-api-prompt-trail-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("fixture home");
            Self { root }
        }

        fn write(&self, relative: &str, contents: &str) -> PathBuf {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("fixture parent");
            }
            std::fs::write(&path, contents).expect("fixture record");
            path
        }

        /// Sources answering with one already-made pane response.
        fn sources(&self, pane_response: String) -> Sources {
            self.sources_from(move || pane_response)
        }

        /// The same, with the app's answer produced by a closure the test
        /// controls, so a stalled or counted ask can be staged.
        fn sources_from(&self, pane: impl FnOnce() -> String + Send + 'static) -> Sources {
            Sources {
                pane: Box::new(pane),
                home: Some(self.root.clone()),
                record: Box::new(crate::prompt_trail::read),
            }
        }

        /// The same again, with the record read by a closure the test
        /// controls, so a read that outlives the deadline can be staged
        /// without a record the size of the bound.
        fn sources_reading(
            &self,
            pane_response: String,
            record: impl FnOnce(&std::path::Path, PromptTrailAgent) -> Result<PromptTrail, PromptTrailReason>
                + Send
                + 'static,
        ) -> Sources {
            Sources {
                pane: Box::new(move || pane_response),
                home: Some(self.root.clone()),
                record: Box::new(record),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn pane(session: Option<AgentSessionInfo>) -> PaneInfo {
        PaneInfo {
            private: false,
            private_instance: None,
            private_rig: None,
            password_requests: Vec::new(),
            password_graces: Vec::new(),
            far_shell: None,
            ended_agent: None,
            input_or_command_at: None,
            started_by: None,
            claimed_starter: None,
            pane_ref: None,
            pane_id: "wG4:p1".into(),
            terminal_id: "term_beacon".into(),
            workspace_id: "wG4".into(),
            tab_id: "wG4:t1".into(),
            focused: true,
            cwd: None,
            foreground_cwd: None,
            restore_error: None,
            label: None,
            agent: None,
            title: None,
            terminal_title: None,
            terminal_title_stripped: None,
            display_agent: None,
            agent_status: AgentStatus::Working,
            state_labels: HashMap::new(),
            tokens: HashMap::new(),
            agent_session: session,
            scroll: None,
            mouse_tracking: false,
            alternate_screen: false,
            completion_seq: None,
            agent_status_changed_at: None,
            pinned: false,
            flag: None,
            label_source: None,
            label_at: None,
            name_kept_through: None,
            revision: 4,
        }
    }

    fn session(agent: &str, kind: AgentSessionRefKind, value: &str) -> AgentSessionInfo {
        AgentSessionInfo {
            source: format!("herdr:{agent}"),
            agent: agent.into(),
            kind,
            value: value.into(),
            record_path: None,
        }
    }

    fn pane_response(pane: PaneInfo) -> String {
        serde_json::to_string(&SuccessResponse {
            id: "internal:prompt_trail:pane".into(),
            result: ResponseResult::PaneInfo { pane },
        })
        .expect("a pane response")
    }

    fn answered(response: &str) -> ResponseResult {
        serde_json::from_str::<SuccessResponse>(response)
            .unwrap_or_else(|_| panic!("expected a success response, got: {response}"))
            .result
    }

    fn reason_of(response: &str) -> Option<PromptTrailReason> {
        match answered(response) {
            ResponseResult::PromptTrail { trail, reason, .. } => {
                assert_eq!(trail, None, "a trail and a reason both answered");
                reason
            }
            other => panic!("expected a prompt trail, got: {other:?}"),
        }
    }

    fn trail_of(response: &str) -> PromptTrail {
        match answered(response) {
            ResponseResult::PromptTrail { trail, reason, .. } => {
                assert_eq!(reason, None, "a trail and a reason both answered");
                trail.expect("a trail")
            }
            other => panic!("expected a prompt trail, got: {other:?}"),
        }
    }

    const CLAUDE_SESSION: &str = "5f2a9c11-0b44-4d8e-9a10-6c3b7e5d1f22";

    fn claude_record() -> String {
        [
            serde_json::json!({
                "type": "user",
                "message": { "role": "user", "content": "why does the beacon relay drop frames" },
                "timestamp": "2026-03-04T09:15:00.120Z",
            }),
            serde_json::json!({
                "type": "user",
                "message": { "role": "user", "content": [{ "type": "tool_result", "content": "3" }] },
                "timestamp": "2026-03-04T09:16:00.000Z",
            }),
            serde_json::json!({
                "type": "ai-title",
                "aiTitle": "Beacon relay frame drops",
                "timestamp": "2026-03-04T09:17:00.000Z",
            }),
        ]
        .iter()
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n")
            + "\n"
    }

    #[test]
    fn a_blank_pane_id_never_reaches_the_app() {
        // The receiver is dropped, so any dispatch to the app would fail: a
        // refused request must be refused before it costs the app anything.
        let (tx, _) = crate::api::request_channel();
        for pane_id in ["", "   ", "\t\n"] {
            let response = handle_prompt_trail(
                "req_blank".into(),
                &PanePromptTrailParams {
                    pane_id: pane_id.into(),
                    pictures: false,
                },
                &tx,
            );
            let parsed: ErrorResponse = serde_json::from_str(&response)
                .unwrap_or_else(|_| panic!("expected an error response, got: {response}"));
            assert_eq!(parsed.error.code, "invalid_params");
        }
    }

    #[test]
    fn the_app_is_asked_which_pane_this_is_and_nothing_else() {
        let (tx, mut rx) = crate::api::request_channel();
        let responder = std::thread::spawn(move || {
            let mut methods = Vec::new();
            while let Some(message) = rx.blocking_recv() {
                methods.push(crate::api::server::api_method_name_for_test(
                    &message.request.method,
                ));
                let _ = message.respond_to.send(pane_response(pane(None)));
            }
            methods
        });

        let asked = ask_for_pane("wG4:p1", &tx.clone());
        drop(tx);
        let methods = responder.join().expect("responder");

        assert_eq!(methods, vec!["pane.get"]);
        assert!(
            matches!(answered(&asked), ResponseResult::PaneInfo { .. }),
            "the app answered: {asked}"
        );
    }

    #[test]
    fn a_pane_the_app_does_not_know_is_refused_in_its_own_words() {
        let fixture = Fixture::new();
        let refusal = crate::api::server::error_response_json(
            "internal:prompt_trail:pane".into(),
            "pane_not_found",
            "pane wG4:p9 not found".into(),
        );

        let response = respond("req_trail".into(), fixture.sources(refusal));

        let parsed: ErrorResponse = serde_json::from_str(&response)
            .unwrap_or_else(|_| panic!("expected an error response, got: {response}"));
        assert_eq!(parsed.id, "req_trail");
        assert_eq!(parsed.error.code, "pane_not_found");
        assert_eq!(parsed.error.message, "pane wG4:p9 not found");
    }

    #[test]
    fn a_pane_with_no_trail_says_why_rather_than_failing() {
        let fixture = Fixture::new();

        // A plain shell, or a pane whose harness never reported a session.
        assert_eq!(
            reason_of(&respond(
                "req_shell".into(),
                fixture.sources(pane_response(pane(None)))
            )),
            Some(PromptTrailReason::NoSession)
        );

        // A harness whose records this server does not read.
        assert_eq!(
            reason_of(&respond(
                "req_other".into(),
                fixture.sources(pane_response(pane(Some(session(
                    "droid",
                    AgentSessionRefKind::Id,
                    "droid-session"
                )))))
            )),
            Some(PromptTrailReason::UnsupportedAgent)
        );

        // A session whose record was never written here.
        assert_eq!(
            reason_of(&respond(
                "req_absent".into(),
                fixture.sources(pane_response(pane(Some(session(
                    "claude",
                    AgentSessionRefKind::Id,
                    CLAUDE_SESSION
                )))))
            )),
            Some(PromptTrailReason::NoRecord)
        );

        // A record that is there but past the bound this reads within.
        let oversize = fixture.write(
            &format!(".claude/projects/-invented-beacon/{CLAUDE_SESSION}.jsonl"),
            "",
        );
        std::fs::OpenOptions::new()
            .write(true)
            .open(&oversize)
            .expect("fixture record")
            .set_len(crate::prompt_trail::MAX_RECORD_BYTES + 1)
            .expect("a record past the bound");
        assert_eq!(
            reason_of(&respond(
                "req_huge".into(),
                fixture.sources(pane_response(pane(Some(session(
                    "claude",
                    AgentSessionRefKind::Id,
                    CLAUDE_SESSION
                )))))
            )),
            Some(PromptTrailReason::Unreadable)
        );
    }

    #[test]
    fn the_record_a_pane_reports_is_read_into_its_trail() {
        let fixture = Fixture::new();
        fixture.write(
            &format!(".claude/projects/-invented-beacon/{CLAUDE_SESSION}.jsonl"),
            &claude_record(),
        );

        let response = respond(
            "req_trail".into(),
            fixture.sources(pane_response(pane(Some(session(
                "claude",
                AgentSessionRefKind::Id,
                CLAUDE_SESSION,
            ))))),
        );

        let trail = trail_of(&response);
        assert_eq!(trail.agent, PromptTrailAgent::Claude);
        assert_eq!(trail.count, 1);
        assert_eq!(
            trail.first.as_ref().map(|first| first.text.as_str()),
            Some("why does the beacon relay drop frames")
        );
        assert_eq!(trail.title.as_deref(), Some("Beacon relay frame drops"));
        assert_eq!(trail.newest_at, Some(1772615700));

        match answered(&response) {
            ResponseResult::PromptTrail {
                pane_id,
                terminal_id,
                ..
            } => {
                assert_eq!(pane_id, "wG4:p1");
                assert_eq!(terminal_id, "term_beacon");
            }
            other => panic!("expected a prompt trail, got: {other:?}"),
        }
    }

    #[test]
    fn a_record_the_harness_named_is_read_from_where_it_said() {
        let fixture = Fixture::new();
        // The derivation would find this one, and must not be consulted.
        fixture.write(
            &format!(".claude/projects/-invented-beacon/{CLAUDE_SESSION}.jsonl"),
            &claude_record(),
        );
        let reported = fixture.write("elsewhere/moved.jsonl", &{
            serde_json::json!({
                "type": "user",
                "message": { "role": "user", "content": "read me from where the harness said" },
                "timestamp": "2026-03-04T09:15:00Z",
            })
            .to_string()
                + "\n"
        });

        let mut reported_session = session("claude", AgentSessionRefKind::Id, CLAUDE_SESSION);
        reported_session.record_path = reported.to_str().map(str::to_string);

        let trail = trail_of(&respond(
            "req_reported".into(),
            fixture.sources(pane_response(pane(Some(reported_session)))),
        ));

        assert_eq!(
            trail.first.as_ref().map(|first| first.text.as_str()),
            Some("read me from where the harness said")
        );
    }

    #[test]
    fn the_success_response_is_the_shape_a_client_reads() {
        let fixture = Fixture::new();

        let response = respond(
            "req_trail".into(),
            fixture.sources(pane_response(pane(None))),
        );

        assert_eq!(
            response,
            r#"{"id":"req_trail","result":{"type":"prompt_trail","pane_id":"wG4:p1","terminal_id":"term_beacon","trail":null,"reason":"no_session"}}"#
        );

        let mut record = (1..=4)
            .map(|index| {
                serde_json::json!({
                    "type": "user", "timestamp": "2026-03-04T09:15:00Z",
                    "message": {"role": "user", "content": format!("ask {index}")}
                })
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        record.push('\n');
        record.push_str(
            &serde_json::json!({
                "type": "user", "isCompactSummary": true, "timestamp": "2026-03-04T09:16:00Z",
                "message": {"role": "user", "content": "## Current Work\nRepair the parser."}
            })
            .to_string(),
        );
        let path = fixture.write("records/trail.jsonl", &record);
        let mut identity = session("claude", AgentSessionRefKind::Id, CLAUDE_SESSION);
        identity.record_path = Some(path.to_str().unwrap().into());
        let response = respond(
            "req_trail".into(),
            fixture.sources(pane_response(pane(Some(identity)))),
        );
        let json: serde_json::Value = serde_json::from_str(&response).unwrap();
        let trail = &json["result"]["trail"];
        assert_eq!(trail["count"], 4);
        assert_eq!(
            trail["earlier"],
            serde_json::json!([{"text": "ask 1", "at": 1772615700}])
        );
        assert_eq!(
            trail["recent"],
            serde_json::json!([
                {"text": "ask 2", "at": 1772615700},
                {"text": "ask 3", "at": 1772615700},
                {"text": "ask 4", "at": 1772615700}
            ])
        );
        assert_eq!(
            trail["summary"],
            serde_json::json!({
                "text": "Repair the parser.", "at": 1772615760, "kind": "current"
            })
        );
        assert_eq!(serde_json::to_value(trail_of(&response)).unwrap(), *trail);
    }

    fn record_with_picture(fixture: &Fixture) -> PathBuf {
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        let mut picture = Vec::new();
        jpeg_encoder::Encoder::new(&mut picture, 85)
            .encode(&[150, 60, 9], 1, 1, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        let line = serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": [
                {"type": "text", "text": "Compare the samples."},
                {"type": "image", "source": {
                    "type": "base64", "media_type": "image/jpeg", "data": STANDARD.encode(picture)
                }},
            ]},
        });
        fixture.write("records/trail.jsonl", &line.to_string())
    }

    fn pane_with_record(path: &std::path::Path) -> String {
        let mut identity = session("claude", AgentSessionRefKind::Id, CLAUDE_SESSION);
        identity.record_path = Some(path.to_str().unwrap().into());
        pane_response(pane(Some(identity)))
    }

    fn picture_sources(fixture: &Fixture, pane: String) -> Sources<TrailWithPictureSources> {
        Sources {
            pane: Box::new(move || pane),
            home: Some(fixture.root.clone()),
            record: Box::new(crate::prompt_trail::read_for_pictures),
        }
    }

    #[test]
    fn prompt_trail_serves_requested_pictures_in_the_wire_response() {
        let fixture = Fixture::new();
        let pane = pane_with_record(&record_with_picture(&fixture));
        let response = respond_with_pictures(
            "req_trail".into(),
            picture_sources(&fixture, pane),
            TRAIL_DEADLINE,
        );
        let trail = trail_of(&response);
        assert_eq!(trail.opening.unwrap().head, "Compare the samples.");
        let copies = trail.pictures.unwrap();
        assert_eq!(copies.len(), 1);
        assert_eq!([copies[0].width, copies[0].height], [1, 1]);
    }

    #[test]
    fn prompt_trail_keeps_the_next_picture_when_a_decoder_panics() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        use serde_json::json;

        let mut jpeg = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut jpeg, 85);
        encoder.set_progressive(true);
        encoder
            .encode(&[100; 64], 8, 8, jpeg_encoder::ColorType::Luma)
            .unwrap();
        let first_scan = jpeg
            .windows(2)
            .position(|bytes| bytes == [0xff, 0xda])
            .unwrap();
        // Put the Adobe colour transform after the frame header, where it
        // disagrees with the frame's one component.
        let adobe_ycck = *b"\xff\xee\x00\x0eAdobe\x00\x00\x64\x00\x00\x00\x02";
        jpeg.splice(first_scan..first_scan, adobe_ycck);

        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 5, 3);
        encoder.set_color(png::ColorType::Rgb);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[123; 45])
            .unwrap();

        let fixture = Fixture::new();
        let content = json!([
            {"type": "text", "text": "Compare the samples."},
            {"type": "image", "source": {"type": "base64", "data": STANDARD.encode(jpeg)}},
            {"type": "image", "source": {"type": "base64", "data": STANDARD.encode(png)}},
        ]);
        let path = fixture.write(
            "records/trail.jsonl",
            &json!({
                "type": "user", "message": {"role": "user", "content": content},
            })
            .to_string(),
        );
        let response = respond_with_pictures(
            "req_trail".into(),
            picture_sources(&fixture, pane_with_record(&path)),
            TRAIL_DEADLINE,
        );
        let trail = trail_of(&response);
        assert_eq!(trail.opening.unwrap().head, "Compare the samples.");
        let copies = trail.pictures.unwrap();
        assert_eq!(copies.len(), 1);
        assert_eq!([copies[0].width, copies[0].height], [5, 3]);
        assert!(PICTURE_JOBS.try_acquire().is_ok());
    }

    #[test]
    fn prompt_trail_picture_jobs_leave_both_record_reads_available() {
        use std::sync::mpsc::channel;

        let fixture = Fixture::new();
        let path = record_with_picture(&fixture);
        let pane = pane_with_record(&path);
        let pending =
            crate::prompt_trail::read_for_pictures(&path, PromptTrailAgent::Claude).unwrap();
        let (copy_started, copying) = channel();
        let (release_copy, held_copy) = channel();
        let first = std::thread::spawn(move || {
            let copy = std::iter::once_with(move || {
                copy_started.send(()).unwrap();
                held_copy.recv_timeout(Duration::from_secs(10)).unwrap();
                pending.sources.copies().next().unwrap()
            });
            let mut pictures = Vec::new();
            runtime().unwrap().block_on(collect_pictures(
                Instant::now() + Duration::from_secs(10),
                copy,
                &mut pictures,
            ));
            pictures
        });
        copying
            .recv_timeout(Duration::from_secs(2))
            .expect("copy job started");

        let (read_started, reading) = channel();
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let (release, held) = channel();
                let started = read_started.clone();
                let sources = fixture.sources_reading(pane.clone(), move |path, agent| {
                    started.send(()).unwrap();
                    held.recv_timeout(Duration::from_secs(5)).unwrap();
                    crate::prompt_trail::read(path, agent)
                });
                let request = std::thread::spawn(move || respond("req_text".into(), sources));
                (request, release)
            })
            .collect();
        for _ in &readers {
            reading
                .recv_timeout(Duration::from_secs(2))
                .expect("both record reads started");
        }
        for (_, release) in &readers {
            release.send(()).unwrap();
        }
        for (request, _) in readers {
            let trail = trail_of(&request.join().unwrap());
            assert_eq!(trail.opening.unwrap().head, "Compare the samples.");
            assert_eq!(trail.pictures, None);
        }

        let timeout = Duration::from_millis(300);
        let began = Instant::now();
        let response = respond_with_pictures(
            "req_waiting_picture".into(),
            picture_sources(&fixture, pane),
            timeout,
        );
        let trail = trail_of(&response);
        assert_eq!(trail.opening.unwrap().head, "Compare the samples.");
        assert_eq!(trail.pictures, Some(vec![]));
        assert!(began.elapsed() >= timeout);

        release_copy.send(()).unwrap();
        assert_eq!(first.join().unwrap().len(), 1);
    }

    #[test]
    fn prompt_trail_with_two_pictures_at_the_bound_fits_a_websocket_message() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        use std::io::Cursor;
        use tungstenite::protocol::{Message, Role, WebSocket, WebSocketConfig};

        let fixture = Fixture::new();
        let path = fixture.write(
            "record.jsonl",
            &serde_json::json!({
                "type": "user", "message": {"role": "user", "content": "🪶".repeat(4_301)}
            })
            .to_string(),
        );
        let mut trail = crate::prompt_trail::read(&path, PromptTrailAgent::Claude).unwrap();
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 85)
            .encode(&[100, 150, 200], 1, 1, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        // Legal JPEG comment segments bring the generated picture to exactly
        // the maximum base64 length, independently of the encoder's quality.
        let mut padding = 300_000 - jpeg.len();
        let body = jpeg.split_off(2);
        while padding > 0 {
            let len = padding.min(60_000);
            jpeg.extend_from_slice(&[0xff, 0xfe]);
            jpeg.extend_from_slice(&((len - 2) as u16).to_be_bytes());
            jpeg.resize(jpeg.len() + len - 4, b'x');
            padding -= len;
        }
        jpeg.extend(body);
        let data = STANDARD.encode(jpeg);
        assert_eq!(data.len(), 400_000);
        trail.pictures = Some(vec![
            TrailPicture {
                media_type: crate::api::schema::TrailPictureMediaType::Jpeg,
                data,
                width: 1,
                height: 1,
            };
            2
        ]);
        let response = encode(
            "req_trail".into(),
            Answer::Trail {
                pane_id: "wG4:p1".into(),
                terminal_id: "term_beacon".into(),
                trail: Some(trail.clone()),
                reason: None,
            },
        );
        let limit = crate::api::server::MAX_INITIAL_REQUEST_BYTES;
        assert!(response.len() + 1 < limit);
        let config = WebSocketConfig::default()
            .max_message_size(Some(limit))
            .max_frame_size(Some(limit));
        let mut server =
            WebSocket::from_raw_socket(Cursor::new(Vec::new()), Role::Server, Some(config));
        server.send(Message::text(response)).unwrap();
        let mut wire = server.into_inner();
        wire.set_position(0);
        let mut client = WebSocket::from_raw_socket(wire, Role::Client, Some(config));
        let message = client.read().unwrap();
        assert_eq!(trail_of(message.to_text().unwrap()), trail);
    }

    #[test]
    fn a_stalled_app_spends_the_deadline_and_no_more() {
        let fixture = Fixture::new();
        let (release, held) = std::sync::mpsc::channel::<()>();

        // The app never answers. The request gives up at its deadline
        // rather than waiting out the ask.
        let began = std::time::Instant::now();
        let answer = blocking_trail(
            Duration::from_millis(200),
            fixture.sources_from(move || {
                // Bounded for the same reason: a request that waits the app
                // out is a slow answer here, not a hung test.
                let _ = held.recv_timeout(Duration::from_secs(3));
                String::new()
            }),
        );
        let waited = began.elapsed();

        assert!(
            matches!(&answer, Answer::Refused { code, .. } if code == "server_unavailable"),
            "a stalled app was answered as a trail"
        );
        assert!(
            waited < Duration::from_secs(1),
            "a stalled app held the request for {waited:?}"
        );

        drop(release);
    }

    /// Once the app has named the pane, a record this server could not read
    /// in the time it allows itself is one of the ordinary reasons a pane
    /// has no trail — not a transport failure the client has to guess at.
    #[test]
    fn a_read_that_outlives_the_deadline_says_the_record_was_unreadable() {
        let fixture = Fixture::new();
        fixture.write(
            &format!(".claude/projects/-invented-beacon/{CLAUDE_SESSION}.jsonl"),
            &claude_record(),
        );
        let (release, held) = std::sync::mpsc::channel::<()>();

        let began = std::time::Instant::now();
        let answer = blocking_trail(
            Duration::from_millis(200),
            fixture.sources_reading(
                pane_response(pane(Some(session(
                    "claude",
                    AgentSessionRefKind::Id,
                    CLAUDE_SESSION,
                )))),
                move |_, _| {
                    // Bounded, so a regression that waits this read out is a
                    // slow answer here rather than a hung test.
                    let _ = held.recv_timeout(Duration::from_secs(3));
                    Err(PromptTrailReason::NoRecord)
                },
            ),
        );
        let waited = began.elapsed();

        match answer {
            Answer::Trail {
                pane_id,
                terminal_id,
                trail,
                reason,
            } => {
                assert_eq!(pane_id, "wG4:p1");
                assert_eq!(terminal_id, "term_beacon");
                assert_eq!(trail, None);
                assert_eq!(reason, Some(PromptTrailReason::Unreadable));
            }
            Answer::Refused { code, message } => {
                panic!("a read that ran long was refused as {code}: {message}")
            }
        }
        assert!(
            waited < Duration::from_secs(1),
            "the request waited {waited:?}, far past its own deadline"
        );

        drop(release);
    }

    #[test]
    fn a_read_that_outlives_its_request_keeps_its_turn() {
        let fixture = Fixture::new();
        let started = Arc::new(AtomicUsize::new(0));
        let finished = Arc::new(AtomicUsize::new(0));
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Arc::new(std::sync::Mutex::new(held));

        // Two requests whose reads will not finish until this test lets
        // them, each given a deadline it is bound to miss.
        let abandoned: Vec<_> = (0..CONCURRENT_TRAILS)
            .map(|_| {
                let started = Arc::clone(&started);
                let finished = Arc::clone(&finished);
                let held = Arc::clone(&held);
                let sources = fixture.sources_from(move || {
                    started.fetch_add(1, Ordering::SeqCst);
                    let _ = held
                        .lock()
                        .expect("gate")
                        .recv_timeout(Duration::from_secs(5));
                    finished.fetch_add(1, Ordering::SeqCst);
                    String::new()
                });
                std::thread::spawn(move || blocking_trail(Duration::from_millis(200), sources))
            })
            .collect();

        let waiting_until = std::time::Instant::now() + Duration::from_secs(10);
        while started.load(Ordering::SeqCst) < CONCURRENT_TRAILS {
            assert!(
                std::time::Instant::now() < waiting_until,
                "the stuck reads never started"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        for thread in abandoned {
            assert!(
                matches!(
                    thread.join().expect("abandoned request"),
                    Answer::Refused { .. }
                ),
                "an abandoned request answered a trail"
            );
        }

        // The turns belong to the reads, not to the requests that walked
        // away from them, so nothing is free while those reads run.
        assert_eq!(
            permits().available_permits(),
            0,
            "an abandoned request handed its turn back while its read was still running"
        );

        // A third request therefore finds no turn free, and no third read is
        // ever started.
        let counted = Arc::clone(&started);
        let began = std::time::Instant::now();
        let answer = blocking_trail(
            Duration::from_millis(200),
            fixture.sources_from(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                pane_response(pane(None))
            }),
        );
        let waited = began.elapsed();

        assert!(matches!(answer, Answer::Refused { .. }));
        assert!(
            waited < Duration::from_secs(1),
            "the third request waited {waited:?}, far past its own deadline"
        );
        assert_eq!(
            started.load(Ordering::SeqCst),
            CONCURRENT_TRAILS,
            "a third read started while two were still running"
        );

        for _ in 0..CONCURRENT_TRAILS {
            release.send(()).expect("release the stuck reads");
        }

        let freed_by = std::time::Instant::now() + Duration::from_secs(10);
        while finished.load(Ordering::SeqCst) < CONCURRENT_TRAILS
            || permits().available_permits() < CONCURRENT_TRAILS
        {
            assert!(
                std::time::Instant::now() < freed_by,
                "a finished read never gave its turn back"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            started.load(Ordering::SeqCst),
            CONCURRENT_TRAILS,
            "a third read ran after the two before it were released"
        );
    }

    #[test]
    fn only_two_trails_hold_the_gate_at_once() {
        let first = Arc::clone(permits())
            .try_acquire_owned()
            .expect("a first trail may start");
        let second = Arc::clone(permits())
            .try_acquire_owned()
            .expect("a second trail may start");
        assert!(
            Arc::clone(permits()).try_acquire_owned().is_err(),
            "a third trail must wait for one of the two in flight"
        );
        drop(first);
        assert!(
            Arc::clone(permits()).try_acquire_owned().is_ok(),
            "a freed permit lets the next trail through"
        );
        drop(second);
    }
    #[test]
    fn turn_index_handler_resolves_the_pane_and_reads_its_record() {
        let fixture = Fixture::new();
        let path = fixture.write("record.jsonl", concat!(
            "{\"type\":\"session\",\"id\":\"session\",\"version\":3}\n",
            "{\"type\":\"message\",\"id\":\"u\",\"parentId\":null,\"timestamp\":\"2026-03-04T09:15:00Z\",\"message\":{\"role\":\"user\",\"content\":\"Explain the relay\"}}\n"
        ));
        let (tx, mut rx) = crate::api::request_channel();
        let responder = std::thread::spawn(move || {
            let message = rx.blocking_recv().expect("pane request");
            assert!(matches!(message.request.method, Method::PaneGet(_)));
            message
                .respond_to
                .send(pane_response(pane(Some(session(
                    "pi",
                    AgentSessionRefKind::Path,
                    path.to_str().unwrap(),
                )))))
                .unwrap();
        });
        let response = handle_turn_index(
            "request".into(),
            &PaneTarget {
                pane_id: "wG4:p1".into(),
            },
            &tx,
        );
        drop(tx);
        responder.join().unwrap();
        let result = answered(&response);
        match result {
            ResponseResult::TurnIndex {
                pane_id,
                terminal_id,
                index,
                reason,
            } => {
                assert_eq!(pane_id, "wG4:p1");
                assert_eq!(terminal_id, "term_beacon");
                assert_eq!(reason, None);
                assert_eq!(
                    index.unwrap().turns[0].prompt.as_deref(),
                    Some("Explain the relay")
                );
            }
            other => panic!("expected turn index, got {other:?}"),
        }
    }
    fn index_sources(fixture: &Fixture, response: String) -> Sources<TurnIndex> {
        Sources {
            pane: Box::new(move || response),
            home: Some(fixture.root.clone()),
            record: Box::new(crate::turn_index::read),
        }
    }

    #[test]
    fn turn_index_handler_reuses_refusals_and_rejects_other_agents_before_lookup() {
        let fixture = Fixture::new();
        for (session, expected) in [
            (None, PromptTrailReason::NoSession),
            (
                Some(session("claude", AgentSessionRefKind::Id, "absent")),
                PromptTrailReason::UnsupportedAgent,
            ),
            (
                Some(session("codex", AgentSessionRefKind::Id, "absent")),
                PromptTrailReason::UnsupportedAgent,
            ),
            (
                Some(session(
                    "pi",
                    AgentSessionRefKind::Path,
                    fixture.root.join("absent.jsonl").to_str().unwrap(),
                )),
                PromptTrailReason::NoRecord,
            ),
        ] {
            let response = respond(
                "request".into(),
                index_sources(&fixture, pane_response(pane(session))),
            );
            match answered(&response) {
                ResponseResult::TurnIndex { index, reason, .. } => {
                    assert_eq!(index, None);
                    assert_eq!(reason, Some(expected));
                }
                other => panic!("expected turn index, got {other:?}"),
            }
        }
        let refusal = crate::api::server::error_response_json(
            "internal".into(),
            "pane_not_found",
            "unknown pane".into(),
        );
        let response = respond("request".into(), index_sources(&fixture, refusal));
        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "pane_not_found");
        assert_eq!(error.id, "request");
        let (tx, _) = crate::api::request_channel();
        let error: ErrorResponse = serde_json::from_str(&handle_turn_index(
            "blank".into(),
            &PaneTarget {
                pane_id: " ".into(),
            },
            &tx,
        ))
        .unwrap();
        assert_eq!(error.error.code, "invalid_params");
    }

    const AGY_CONVERSATION: &str = "5d0c7a52-agy-conversation";
    const AGY_LOGS: &str =
        ".gemini/antigravity-cli/brain/5d0c7a52-agy-conversation/.system_generated/logs";

    fn agy_session(record_path: Option<std::path::PathBuf>) -> AgentSessionInfo {
        let mut identity = session("agy", AgentSessionRefKind::Id, AGY_CONVERSATION);
        identity.source = "herdr:antigravity_cli".into();
        identity.record_path = record_path.map(|path| path.to_str().unwrap().into());
        identity
    }

    fn index_of(response: &str) -> TurnIndex {
        match answered(response) {
            ResponseResult::TurnIndex {
                pane_id,
                terminal_id,
                index,
                reason,
            } => {
                assert_eq!(pane_id, "wG4:p1");
                assert_eq!(terminal_id, "term_beacon");
                assert_eq!(reason, None);
                index.expect("an index")
            }
            other => panic!("expected turn index, got {other:?}"),
        }
    }

    #[test]
    fn turn_index_handler_answers_an_agy_pane_from_its_full_transcript() {
        let fixture = Fixture::new();
        let full = fixture.write(
            &format!("{AGY_LOGS}/transcript_full.jsonl"),
            include_str!("../../tests/fixtures/session-record/agy/transcript_full.jsonl"),
        );
        // The truncated sibling agy keeps beside it is never what is read.
        let truncated = fixture.write(
            &format!("{AGY_LOGS}/transcript.jsonl"),
            "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\
             \"status\":\"DONE\",\"created_at\":\"2026-03-04T09:15:00Z\",\
             \"content\":\"<USER_REQUEST>\\ntruncated copy\\n</USER_REQUEST>\"}\n",
        );
        for reported in [Some(full), Some(truncated), None] {
            let response = respond(
                "request".into(),
                index_sources(
                    &fixture,
                    pane_response(pane(Some(agy_session(reported.clone())))),
                ),
            );
            let index = index_of(&response);
            assert_eq!(index.agent, "agy", "reported {reported:?}");
            assert_eq!(index.session_id, AGY_CONVERSATION);
            assert_eq!(index.leaf_id.as_deref(), Some("27"));
            assert!(!index.partial);
            let heads: Vec<_> = index
                .turns
                .iter()
                .map(|turn| {
                    (
                        turn.id.as_str(),
                        turn.start,
                        turn.prompt.as_deref(),
                        turn.end,
                        turn.answer.as_deref(),
                        turn.answer_id.as_deref(),
                    )
                })
                .collect();
            assert_eq!(
                heads,
                [
                    (
                        "0",
                        TurnStart::Prompt,
                        Some("Explain the relay"),
                        TurnEnd::Answered,
                        Some("The relay waits for the build."),
                        Some("6"),
                    ),
                    (
                        "7",
                        TurnStart::Task,
                        None,
                        TurnEnd::Answered,
                        Some("## The build passed"),
                        Some("10"),
                    ),
                    (
                        "11",
                        TurnStart::Prompt,
                        Some("Rename the beacon"),
                        TurnEnd::Open,
                        None,
                        None,
                    ),
                    (
                        "12",
                        TurnStart::Prompt,
                        Some("Rename the beacon to lighthouse instead"),
                        TurnEnd::Answered,
                        Some("Renamed the beacon to lighthouse."),
                        Some("19"),
                    ),
                    (
                        "20",
                        TurnStart::Prompt,
                        Some("Ship the lighthouse"),
                        TurnEnd::Error,
                        None,
                        None,
                    ),
                    (
                        "25",
                        TurnStart::Prompt,
                        Some("Try shipping again"),
                        TurnEnd::Open,
                        None,
                        None,
                    ),
                ],
                "reported {reported:?}"
            );
            assert_eq!(index.turns[0].at, 1772615700);
        }
    }

    /// A transcript outside the fixture home, which a link inside it can
    /// lead to.
    #[cfg(unix)]
    fn outside_agy_transcript() -> (Fixture, PathBuf) {
        let outside = Fixture::new();
        let full = outside.write(
            "conversation/.system_generated/logs/transcript_full.jsonl",
            include_str!("../../tests/fixtures/session-record/agy/transcript_full.jsonl"),
        );
        (outside, full)
    }

    #[cfg(unix)]
    fn index_reason(fixture: &Fixture, identity: AgentSessionInfo) -> Option<PromptTrailReason> {
        let response = respond(
            "request".into(),
            index_sources(fixture, pane_response(pane(Some(identity)))),
        );
        match answered(&response) {
            ResponseResult::TurnIndex { index, reason, .. } => {
                assert_eq!(index, None, "a transcript outside home was read");
                reason
            }
            other => panic!("expected turn index, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn agy_full_sibling_linked_out_of_home_is_not_read() {
        let fixture = Fixture::new();
        let (_outside, outside_full) = outside_agy_transcript();
        let truncated = fixture.write(
            &format!("{AGY_LOGS}/transcript.jsonl"),
            "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\
             \"status\":\"DONE\",\"created_at\":\"2026-03-04T09:15:00Z\",\
             \"content\":\"<USER_REQUEST>\\ntruncated copy\\n</USER_REQUEST>\"}\n",
        );
        std::os::unix::fs::symlink(
            &outside_full,
            truncated.with_file_name("transcript_full.jsonl"),
        )
        .expect("a link out of home");
        assert_eq!(
            index_reason(&fixture, agy_session(Some(truncated))),
            Some(PromptTrailReason::NoRecord)
        );
    }

    #[cfg(unix)]
    #[test]
    fn agy_conversation_linked_out_of_home_is_not_read() {
        let fixture = Fixture::new();
        let (outside, _) = outside_agy_transcript();
        let brain = fixture.root.join(".gemini/antigravity-cli/brain");
        std::fs::create_dir_all(&brain).unwrap();
        std::os::unix::fs::symlink(
            outside.root.join("conversation"),
            brain.join(AGY_CONVERSATION),
        )
        .expect("a link out of home");
        assert_eq!(
            index_reason(&fixture, agy_session(None)),
            Some(PromptTrailReason::NoRecord)
        );
    }

    /// What both reads answer for an agy pane: the turn index's reason, and
    /// the preface's.
    fn agy_reasons(
        fixture: &Fixture,
        identity: AgentSessionInfo,
    ) -> (Option<PromptTrailReason>, PrefaceReason) {
        let response = respond(
            "request".into(),
            index_sources(fixture, pane_response(pane(Some(identity.clone())))),
        );
        let index = match answered(&response) {
            ResponseResult::TurnIndex { index, reason, .. } => {
                assert_eq!(index, None, "the truncated transcript was read");
                reason
            }
            other => panic!("expected turn index, got {other:?}"),
        };
        let (result, _) = ask_preface(
            fixture,
            pane(Some(identity)),
            FakeScreen::new(agy_screen_of(2..6, 3)),
            &preface_params(None, 50),
        );
        (index, preface_reason(result))
    }

    /// agy's truncated transcript in place of long texts, as agy writes it.
    const AGY_TRUNCATED: &str = "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\
        \"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-03-04T09:15:00Z\",\
        \"content\":\"<USER_REQUEST>\\nExplain the relay\\n</USER_REQUEST>\"}\n\
        {\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\
        \"status\":\"DONE\",\"created_at\":\"2026-03-04T09:15:05Z\",\
        \"content\":\"<truncated 1672 bytes>\"}\n";

    #[test]
    fn agy_truncated_transcript_without_its_full_sibling_is_no_record() {
        let fixture = Fixture::new();
        let truncated = fixture.write(&format!("{AGY_LOGS}/transcript.jsonl"), AGY_TRUNCATED);
        assert_eq!(
            agy_reasons(&fixture, agy_session(Some(truncated))),
            (Some(PromptTrailReason::NoRecord), PrefaceReason::NoRecord)
        );
    }

    #[cfg(unix)]
    #[test]
    fn agy_full_transcript_linked_to_the_truncated_one_is_no_record() {
        let fixture = Fixture::new();
        let truncated = fixture.write(&format!("{AGY_LOGS}/transcript.jsonl"), AGY_TRUNCATED);
        std::os::unix::fs::symlink(
            &truncated,
            truncated.with_file_name("transcript_full.jsonl"),
        )
        .expect("a link to the truncated transcript");
        for reported in [None, Some(truncated.clone())] {
            assert_eq!(
                agy_reasons(&fixture, agy_session(reported.clone())),
                (Some(PromptTrailReason::NoRecord), PrefaceReason::NoRecord),
                "reported {reported:?}"
            );
        }
    }

    #[test]
    fn agy_panes_have_a_turn_index_and_prompt_trail() {
        let fixture = Fixture::new();
        let response = respond(
            "request".into(),
            index_sources(&fixture, pane_response(pane(Some(agy_session(None))))),
        );
        assert!(matches!(
            answered(&response),
            ResponseResult::TurnIndex {
                index: None,
                reason: Some(PromptTrailReason::NoRecord),
                ..
            }
        ));
        for unsafe_id in ["../escape", "a/b", ""] {
            let mut identity = agy_session(None);
            identity.value = unsafe_id.into();
            let response = respond(
                "request".into(),
                index_sources(&fixture, pane_response(pane(Some(identity)))),
            );
            assert!(
                matches!(
                    answered(&response),
                    ResponseResult::TurnIndex {
                        reason: Some(PromptTrailReason::NoRecord),
                        ..
                    }
                ),
                "id {unsafe_id:?}"
            );
        }

        fixture.write(
            &format!("{AGY_LOGS}/transcript_full.jsonl"),
            include_str!("../../tests/fixtures/session-record/agy/transcript_full.jsonl"),
        );
        let response = respond(
            "request".into(),
            fixture.sources(pane_response(pane(Some(agy_session(None))))),
        );
        let trail = trail_of(&response);
        assert_eq!(trail.agent, PromptTrailAgent::Agy);
        assert_eq!(trail.count, 5);
        assert_eq!(trail.newest_at, Some(1772617200));
        assert_eq!(
            trail.first.as_ref().map(|p| (p.text.as_str(), p.at)),
            Some(("Explain the relay and why it waits", Some(1772615700)))
        );
        assert_eq!(
            trail
                .recent
                .iter()
                .map(|p| p.text.as_str())
                .collect::<Vec<_>>(),
            vec![
                "Rename the beacon to lighthouse instead",
                "Ship the lighthouse",
                "Try shipping again",
            ]
        );
        assert_eq!(trail.summary, None);

        let with_checkpoint = format!(
            "{}\n{}\n",
            serde_json::json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "created_at": "2026-03-04T09:15:00Z",
                "content": "<USER_REQUEST>\nBuild the lighthouse\n</USER_REQUEST>"
            }),
            serde_json::json!({
                "step_index": 1,
                "source": "SYSTEM",
                "type": "CHECKPOINT",
                "created_at": "2026-03-04T09:21:00Z",
                "content": "## Current Work\nTesting the checkpoint excerpt."
            })
        );
        fixture.write(
            &format!("{AGY_LOGS}/transcript_full.jsonl"),
            &with_checkpoint,
        );
        let response = respond(
            "request".into(),
            fixture.sources(pane_response(pane(Some(agy_session(None))))),
        );
        let trail = trail_of(&response);
        assert_eq!(trail.count, 1);
        assert_eq!(
            trail.summary,
            Some(crate::api::schema::TrailSummary {
                text: "Testing the checkpoint excerpt.".into(),
                at: Some(1772616060),
                kind: crate::api::schema::TrailSummaryKind::Current,
            })
        );
    }

    #[test]
    fn turn_index_handler_uses_reported_record_and_reports_unreadable() {
        let fixture = Fixture::new();
        let path = fixture.write(
            "reported.jsonl",
            "{\"type\":\"session\",\"id\":\"reported\"}\n",
        );
        let mut identity = session("pi", AgentSessionRefKind::Path, "absent.jsonl");
        identity.record_path = Some(path.to_str().unwrap().into());
        let response = respond(
            "request".into(),
            index_sources(&fixture, pane_response(pane(Some(identity.clone())))),
        );
        match answered(&response) {
            ResponseResult::TurnIndex { index, reason, .. } => {
                let index = index.unwrap();
                assert_eq!(index.session_id, "reported");
                assert_eq!(index.leaf_id, None);
                assert!(index.turns.is_empty());
                assert_eq!(reason, None);
            }
            other => panic!("expected turn index, got {other:?}"),
        }
        fixture.write("reported.jsonl", "not a record\n");
        let response = respond(
            "request".into(),
            index_sources(&fixture, pane_response(pane(Some(identity)))),
        );
        assert!(matches!(
            answered(&response),
            ResponseResult::TurnIndex {
                index: None,
                reason: Some(PromptTrailReason::Unreadable),
                ..
            }
        ));
    }

    #[test]
    fn turn_index_shares_prompt_trail_permits_and_deadline() {
        let fixture = Fixture::new();
        let first = permits().clone().try_acquire_owned().unwrap();
        let second = permits().clone().try_acquire_owned().unwrap();
        let sources = Sources::<TurnIndex> {
            pane: Box::new(|| panic!("a read started without a shared permit")),
            home: None,
            record: Box::new(|_, _| panic!("record read without a permit")),
        };
        let start = std::time::Instant::now();
        let answer = blocking_trail(Duration::from_millis(100), sources);
        assert!(matches!(answer, Answer::Refused { .. }));
        assert!(start.elapsed() < Duration::from_secs(1));
        drop(first);
        drop(second);
        let path = fixture.write("record.jsonl", "");
        let response = pane_response(pane(Some(session(
            "pi",
            AgentSessionRefKind::Path,
            path.to_str().unwrap(),
        ))));
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (finished, completion) = std::sync::mpsc::channel::<()>();
        let mut sources = index_sources(&fixture, response);
        sources.record = Box::new(move |_, _| {
            let _ = held.recv_timeout(Duration::from_secs(3));
            finished.send(()).unwrap();
            Err(PromptTrailReason::NoRecord)
        });
        let start = std::time::Instant::now();
        let response = encode(
            "request".into(),
            blocking_trail(Duration::from_millis(100), sources),
        );
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(matches!(
            answered(&response),
            ResponseResult::TurnIndex {
                index: None,
                reason: Some(PromptTrailReason::Unreadable),
                ..
            }
        ));
        assert_eq!(permits().available_permits(), 1);
        release.send(()).unwrap();
        completion.recv_timeout(Duration::from_secs(2)).unwrap();
    }

    /// Inspect a real record against captured plain recent_unwrapped text.
    /// PREFACE_AGENT selects claude, codex, pi, or agy; PREFACE_RECORD and
    /// PREFACE_SCREEN name the files. Optional PREFACE_TOP_OFFSET and
    /// PREFACE_TOP_LINES must be supplied together; the latter accepts a
    /// JSON string array or one anchor line per text-file line.
    /// Run this ignored test with output capture disabled. Its only output
    /// is a reason code or turn counts, never record or screen contents.
    #[test]
    #[ignore = "reads a record and captured screen named by the environment"]
    fn preface_captured_screen_outcome() {
        let outcome = (|| {
            let agent = match std::env::var("PREFACE_AGENT").as_deref() {
                Ok("claude") => PromptTrailAgent::Claude,
                Ok("codex") => PromptTrailAgent::Codex,
                Ok("pi") => PromptTrailAgent::Pi,
                Ok("agy") => PromptTrailAgent::Agy,
                _ => return Err(PrefaceReason::UnsupportedAgent),
            };
            let record = std::env::var_os("PREFACE_RECORD").ok_or(PrefaceReason::Unreadable)?;
            let screen = std::env::var_os("PREFACE_SCREEN").ok_or(PrefaceReason::Unreadable)?;
            let text = std::fs::read_to_string(PathBuf::from(screen))
                .map_err(|_| PrefaceReason::Unreadable)?;
            let top_offset = std::env::var_os("PREFACE_TOP_OFFSET")
                .map(|offset| {
                    offset
                        .to_str()
                        .and_then(|offset| offset.parse::<u64>().ok())
                        .ok_or(PrefaceReason::SeamNotFound)
                })
                .transpose()?;
            let top_lines = std::env::var_os("PREFACE_TOP_LINES")
                .map(|path| {
                    let text = std::fs::read_to_string(PathBuf::from(path))
                        .map_err(|_| PrefaceReason::Unreadable)?;
                    Ok::<_, PrefaceReason>(
                        serde_json::from_str::<Vec<String>>(&text)
                            .unwrap_or_else(|_| text.lines().map(str::to_string).collect()),
                    )
                })
                .transpose()?;
            if top_offset.is_some() != top_lines.is_some() {
                return Err(PrefaceReason::SeamNotFound);
            }
            let params = PanePrefaceParams {
                pane_id: "capture".into(),
                top_offset,
                top_lines,
                max_turns: crate::preface::seam::MAX_TURNS,
            };
            preface_from(&PathBuf::from(record), agent, &params, |_, _| {
                Some(crate::preface::seam::Span {
                    text,
                    has_more: false,
                })
            })
        })();
        match outcome {
            Ok(preface) => println!("turns={} omitted={}", preface.turns.len(), preface.omitted),
            Err(reason) => println!("{}", prefacereason_code(reason)),
        }
    }

    // ---- pane.preface ----

    const PREFACE_SESSION: &str = "0f6e0c2a-5b1d-4c8e-9a7f-3e2d1c0b9a88";

    /// A screen the fake app pages, the way `recent_unwrapped` offset
    /// reads page one: `rows` top first, and lines appended at the bottom
    /// once a given number of reads has been served.
    struct FakeScreen {
        rows: Vec<String>,
        grow: Option<(usize, Vec<String>)>,
    }

    impl FakeScreen {
        fn new(rows: Vec<String>) -> Self {
            Self { rows, grow: None }
        }

        /// The offset a client counts for the row at `index` from the top.
        fn offset_of(&self, index: usize) -> u64 {
            (self.rows.len() - 1 - index) as u64
        }

        /// The newest lines of the screen as one span, from its state now:
        /// styled for an ANSI read, as plain text otherwise.
        fn span(
            &self,
            span: crate::api::schema::ReadSpan,
            format: ReadFormat,
        ) -> crate::api::schema::PaneReadResult {
            let total = self.rows.len();
            let take = total.min(span.max_lines.min(span.min_lines.saturating_add(1)));
            let top = total - take;
            let rows = self.rows[top..].iter().map(|row| match format {
                ReadFormat::Ansi => row.clone(),
                _ => crate::pane::strip_ansi(row),
            });
            crate::api::schema::PaneReadResult {
                privacy: Default::default(),
                cols: None,
                pane_id: "wG4:p1".into(),
                workspace_id: "wG4".into(),
                tab_id: "wG4:t1".into(),
                source: ReadSource::RecentUnwrapped,
                format,
                text: rows.collect::<Vec<_>>().join("\n"),
                files: None,
                commits: None,
                folders: None,
                prompt_pictures: None,
                issue_base: None,
                revision: 0,
                truncated: top > 0,
                effective_offset: Some(0),
                has_more: Some(top > 0),
                alternate_screen: None,
                continuity: None,
                continued: None,
                pictures: None,
                cell_px: None,
            }
        }

        fn page(&self, offset: u64, lines: u32) -> crate::api::schema::PaneReadResult {
            let total = self.rows.len();
            let landed = usize::try_from(offset)
                .unwrap_or(usize::MAX)
                .min(total.saturating_sub(1));
            let bottom = total - landed;
            let top = bottom.saturating_sub(lines.min(1000) as usize);
            crate::api::schema::PaneReadResult {
                privacy: Default::default(),
                cols: None,
                pane_id: "wG4:p1".into(),
                workspace_id: "wG4".into(),
                tab_id: "wG4:t1".into(),
                source: ReadSource::RecentUnwrapped,
                format: ReadFormat::Text,
                text: self.rows[top..bottom].join("\n") + "\n",
                files: None,
                commits: None,
                folders: None,
                prompt_pictures: None,
                issue_base: None,
                revision: 0,
                truncated: top > 0,
                effective_offset: Some(landed as u64),
                has_more: Some(top > 0),
                alternate_screen: None,
                continuity: None,
                continued: None,
                pictures: None,
                cell_px: None,
            }
        }
    }

    /// An app that knows one pane and its screen, and says which methods it
    /// was asked.
    fn fake_app(
        pane: PaneInfo,
        screen: FakeScreen,
    ) -> (ApiRequestSender, std::thread::JoinHandle<Vec<String>>) {
        let (tx, mut rx) = crate::api::request_channel();
        let responder = std::thread::spawn(move || {
            let mut screen = screen;
            let mut asked = Vec::new();
            let mut reads = 0;
            while let Some(message) = rx.blocking_recv() {
                let response = match &message.request.method {
                    Method::PaneGet(_) => {
                        asked.push("pane.get".to_string());
                        pane_response(pane.clone())
                    }
                    Method::PaneRead(params) => {
                        assert_eq!(params.source, ReadSource::RecentUnwrapped);
                        assert_eq!(params.intent, crate::api::schema::ReadIntent::Passive);
                        let read = match params.span {
                            // One span is read from one state of the screen,
                            // as the app reads it under one hold of the
                            // terminal.
                            Some(span) => {
                                asked.push(match params.format {
                                    ReadFormat::Ansi => "pane.read:span:ansi".to_string(),
                                    _ => "pane.read:span".to_string(),
                                });
                                screen.span(span, params.format)
                            }
                            None => {
                                asked.push(format!(
                                    "pane.read@{}",
                                    params.offset_from_bottom.expect("an offset read")
                                ));
                                screen.page(
                                    params.offset_from_bottom.unwrap_or(0),
                                    params.lines.unwrap_or(80),
                                )
                            }
                        };
                        reads += 1;
                        if screen
                            .grow
                            .as_ref()
                            .is_some_and(|(after, _)| *after == reads)
                        {
                            let (_, grown) = screen.grow.take().expect("growth");
                            screen.rows.extend(grown);
                        }
                        serde_json::to_string(&SuccessResponse {
                            id: message.request.id.clone(),
                            result: ResponseResult::PaneRead { read },
                        })
                        .expect("a read response")
                    }
                    other => panic!(
                        "the preface asked the app for {}",
                        crate::api::server::api_method_name_for_test(other)
                    ),
                };
                let _ = message.respond_to.send(response);
            }
            asked
        });
        (tx, responder)
    }

    fn claude_pane() -> PaneInfo {
        pane(Some(session(
            "claude",
            AgentSessionRefKind::Id,
            PREFACE_SESSION,
        )))
    }

    fn planted_record(fixture: &Fixture) -> PathBuf {
        fixture.write(
            &format!(".claude/projects/-invented-harbour/{PREFACE_SESSION}.jsonl"),
            include_str!("../preface/fixtures/claude-record.jsonl"),
        )
    }

    /// Rows the way the harness draws a prompt: its glyph, the person's
    /// words wrapped at the harness's own width, continuation indented.
    fn prompt_rows(text: &str, width: usize) -> Vec<String> {
        let mut rows = Vec::new();
        for line in text.lines() {
            let mut row = String::new();
            for word in line.split(' ') {
                if !row.is_empty() && row.len() + 1 + word.len() > width {
                    rows.push(std::mem::take(&mut row));
                }
                if !row.is_empty() {
                    row.push(' ');
                }
                row.push_str(word);
            }
            rows.push(row);
        }
        rows.into_iter()
            .enumerate()
            .map(|(index, row)| {
                if index == 0 {
                    format!("\u{276f} {row}")
                } else {
                    format!("  {row}")
                }
            })
            .collect()
    }

    fn agent_rows(lines: &[&str]) -> Vec<String> {
        lines
            .iter()
            .enumerate()
            .map(|(index, line)| {
                if index == 0 {
                    format!("\u{23fa} {line}")
                } else {
                    format!("  {line}")
                }
            })
            .chain(std::iter::once(String::new()))
            .collect()
    }

    fn work_rows(tool: &str) -> Vec<String> {
        vec![
            format!("\u{23fa} {tool}(invented command)"),
            format!("  \u{23bf}  invented {tool} output"),
            String::new(),
        ]
    }

    /// The rows the fixture record's turn at `index` leaves on a screen.
    fn turn_rows(index: usize) -> Vec<String> {
        let blocks: Vec<Vec<String>> = match index {
            0 => vec![
                prompt_rows("trace why the ferry timetable importer drops the last sailing of the day\nkeep the fix small", 40),
                work_rows("Bash"),
                agent_rows(&["Checking the importer first."]),
                work_rows("Read"),
                agent_rows(&[
                    "The importer drops the last sailing because the window ends at midnight.",
                    "",
                    "| sailing | time |",
                    "|---|---|",
                    "| last | 23:40 |",
                ]),
                agent_rows(&["Fixed by making the window inclusive: https://example.invalid/pull/7"]),
            ],
            1 => vec![
                prompt_rows("/review the harbour schedule parser\nand its tests", 60),
                work_rows("Grep"),
                vec!["  \u{23bf}  Interrupted \u{b7} What should Claude do instead?".into()],
            ],
            2 => vec![
                prompt_rows("summarise the tide tables for the north pier", 60),
                vec!["  \u{23bf}  API Error: invented failure".into(), String::new()],
            ],
            3 => vec![agent_rows(&["The background export finished cleanly."])],
            4 => vec![prompt_rows("now chunk the timetable by pier", 60), work_rows("Edit")],
            5 => vec![
                prompt_rows("also keep the old pier names", 60),
                agent_rows(&["Chunked by pier, and the old pier names are kept."]),
            ],
            6 => vec![agent_rows(&["The export queue is empty."])],
            7 => vec![
                prompt_rows("ship the pier map\nwith the legend", 60),
                agent_rows(&["Section 1. The pier map ships with its legend.", "", "Section 2. And so on."]),
            ],
            8 => vec![prompt_rows("and print it for the harbour office", 60), work_rows("Bash")],
            _ => unreachable!(),
        };
        blocks.concat()
    }

    /// The harness's input box and footer, always at the bottom.
    fn footer_rows() -> Vec<String> {
        vec![
            "\u{2500}".repeat(40),
            "\u{276f} ".into(),
            "\u{2500}".repeat(40),
            "  \u{23f5}\u{23f5} auto mode on".into(),
        ]
    }

    /// A screen holding the rows of the given turns, under some rows of
    /// older tool output the screen kept and no turn to place them in.
    fn screen_of(turns: std::ops::Range<usize>, older_rows: usize) -> Vec<String> {
        (0..older_rows)
            .map(|row| format!("  older tool output {row}"))
            .chain(turns.flat_map(turn_rows))
            .chain(footer_rows())
            .collect()
    }

    fn preface_params(top: Option<(u64, &str)>, max_turns: u32) -> PanePrefaceParams {
        PanePrefaceParams {
            pane_id: "wG4:p1".into(),
            top_offset: top.map(|(offset, _)| offset),
            top_lines: top.map(|(_, line)| vec![line.to_string()]),
            max_turns,
        }
    }

    /// The run a client sends: its first held lines, from `held_from` down,
    /// up to as many as it anchors with.
    fn held_run(rows: &[String], held_from: usize) -> Vec<String> {
        rows[held_from..].iter().take(16).cloned().collect()
    }

    /// One `pane.preface` through the handler, against the fake app.
    fn ask_preface(
        fixture: &Fixture,
        pane: PaneInfo,
        screen: FakeScreen,
        params: &PanePrefaceParams,
    ) -> (ResponseResult, Vec<String>) {
        let (tx, responder) = fake_app(pane, screen);
        let response = respond(
            "req_preface".into(),
            preface_sources(params, &tx, Some(fixture.root.clone())),
        );
        drop(tx);
        let asked = responder.join().expect("the fake app");
        (answered(&response), asked)
    }

    fn preface_of(result: ResponseResult) -> Preface {
        match result {
            ResponseResult::Preface {
                pane_id,
                terminal_id,
                preface,
                reason,
            } => {
                assert_eq!(pane_id, "wG4:p1");
                assert_eq!(terminal_id, "term_beacon");
                assert_eq!(reason, None, "a preface and a reason both answered");
                preface.expect("a preface")
            }
            other => panic!("expected a preface, got: {other:?}"),
        }
    }

    fn preface_reason(result: ResponseResult) -> PrefaceReason {
        match result {
            ResponseResult::Preface {
                preface, reason, ..
            } => {
                assert_eq!(preface, None, "a preface and a reason both answered");
                reason.expect("a reason")
            }
            other => panic!("expected a preface, got: {other:?}"),
        }
    }

    fn prompts_of(preface: &Preface) -> Vec<Option<&str>> {
        preface
            .turns
            .iter()
            .map(|turn| turn.prompt.as_deref())
            .collect()
    }

    /// The row index on `rows` of the first one equal to `row`.
    fn row_index(rows: &[String], row: &str) -> usize {
        rows.iter()
            .position(|candidate| candidate == row)
            .unwrap_or_else(|| panic!("no row {row:?}"))
    }

    #[test]
    fn preface_quotes_every_turn_above_the_oldest_held_prompt_and_a_cut_turn_whole() {
        let fixture = Fixture::new();
        planted_record(&fixture);
        // The screen still has turns 2 to 8; the client holds it from a row
        // of turn 4's tool output down, so turn 4's prompt is above what it
        // holds and turn 5's is the oldest prompt it has.
        let rows = screen_of(2..9, 12);
        let held_from = row_index(&rows, "  \u{23bf}  invented Edit output");
        assert!(held_from > row_index(&rows, "\u{276f} now chunk the timetable by pier"));
        let screen = FakeScreen::new(rows.clone());
        let top = (screen.offset_of(held_from), rows[held_from].as_str());
        let (result, asked) = ask_preface(
            &fixture,
            claude_pane(),
            screen,
            &preface_params(Some(top), 50),
        );
        let preface = preface_of(result);

        assert_eq!(preface.agent, "claude");
        assert_eq!(preface.session_id, PREFACE_SESSION);
        assert!(!preface.revision.is_empty());
        assert_eq!(preface.omitted, 0);
        assert_eq!(
            prompts_of(&preface),
            vec![
                Some("trace why the ferry timetable importer drops the last sailing of the day\nkeep the fix small"),
                Some("/review the harbour schedule parser\nand its tests"),
                Some("summarise the tide tables for the north pier"),
                None,
                Some("now chunk the timetable by pier"),
            ]
        );
        let ends: Vec<_> = preface.turns.iter().map(|turn| turn.end).collect();
        assert_eq!(
            ends,
            vec![
                TurnEnd::Answered,
                TurnEnd::Aborted,
                TurnEnd::Error,
                TurnEnd::Answered,
                // Cut by the seam and quoted whole; the record left it open
                // when a prompt typed mid-run took over, and an older open
                // turn is kept.
                TurnEnd::Open,
            ]
        );
        assert_eq!(preface.turns[3].start, TurnStart::Task);
        assert!(preface.turns[0]
            .answer
            .as_deref()
            .is_some_and(|answer| answer.ends_with("https://example.invalid/pull/7")));
        assert!(preface.turns.windows(2).all(|pair| pair[0].at < pair[1].at));
        // The screen was read once, as one span from one state of it.
        assert_eq!(asked, vec!["pane.get", "pane.read:span"]);
    }

    #[test]
    fn preface_quotes_an_answered_turn_the_seam_cuts_with_its_prompt() {
        let fixture = Fixture::new();
        planted_record(&fixture);
        let rows = screen_of(0..9, 0);
        // The client's oldest line is the middle of turn 0's answer.
        let held_from = row_index(&rows, "  | sailing | time |");
        let screen = FakeScreen::new(rows.clone());
        let top = (screen.offset_of(held_from), rows[held_from].as_str());
        let preface = preface_of(
            ask_preface(
                &fixture,
                claude_pane(),
                screen,
                &preface_params(Some(top), 50),
            )
            .0,
        );
        assert_eq!(preface.turns.len(), 1);
        assert_eq!(
            preface.turns[0].prompt.as_deref(),
            Some("trace why the ferry timetable importer drops the last sailing of the day\nkeep the fix small")
        );
        assert!(preface.turns[0]
            .answer
            .as_deref()
            .is_some_and(|answer| answer.starts_with("The importer drops the last sailing")));
    }

    #[test]
    fn preface_re_anchors_a_top_offset_the_tail_has_grown_past() {
        let fixture = Fixture::new();
        planted_record(&fixture);
        let rows = screen_of(0..8, 0);
        // The client's oldest line is the last line of turn 0's answer, just
        // above turn 1's prompt: it holds turn 1 and everything after.
        let held_from = row_index(
            &rows,
            "\u{23fa} Fixed by making the window inclusive: https://example.invalid/pull/7",
        );
        let offset = FakeScreen::new(rows.clone()).offset_of(held_from);
        let run = held_run(&rows, held_from);
        assert_eq!(run.len(), 16);

        // Since the client read it, the agent printed more: every line the
        // client counted is now further from the bottom.
        let mut grown = rows.clone();
        let footer = grown.split_off(grown.len() - footer_rows().len());
        grown.extend(turn_rows(8));
        grown.extend((0..40).map(|row| format!("  newer tool output {row}")));
        grown.extend(footer);
        let preface = preface_of(
            ask_preface(
                &fixture,
                claude_pane(),
                FakeScreen::new(grown),
                &PanePrefaceParams {
                    top_lines: Some(run),
                    ..preface_params(Some((offset, "")), 50)
                },
            )
            .0,
        );
        // Read at the stale offset, the anchor would land below turn 1's
        // and turn 2's prompts and quote them as though the client had lost
        // them.
        assert_eq!(
            prompts_of(&preface),
            vec![Some("trace why the ferry timetable importer drops the last sailing of the day\nkeep the fix small")]
        );
    }

    #[test]
    fn preface_reads_a_screen_taller_than_a_page_as_one_span_from_one_state() {
        let fixture = Fixture::new();
        planted_record(&fixture);
        // Turns 0 and 1 above two and a half pages of tool output, and the
        // client's oldest line inside it, more than a page up.
        let rows: Vec<String> = (0..2)
            .flat_map(turn_rows)
            .chain((0..2_500).map(|row| format!("  older tool output {row}")))
            .chain((2..9).flat_map(turn_rows))
            .chain(footer_rows())
            .collect();
        let held_from = row_index(&rows, "  older tool output 1200");
        let mut screen = FakeScreen::new(rows.clone());
        let top = (screen.offset_of(held_from), rows[held_from].as_str());
        assert!(top.0 > u64::from(crate::preface::seam::PAGE_LINES));
        // The agent prints right after the first read; a second read would
        // see a screen that moved.
        screen.grow = Some((1, vec!["  a line printed mid-read".into()]));
        let (result, asked) = ask_preface(
            &fixture,
            claude_pane(),
            screen,
            &preface_params(Some(top), 50),
        );
        let preface = preface_of(result);
        assert_eq!(preface.turns.len(), 2);
        assert_eq!(
            preface.turns[1].prompt.as_deref(),
            Some("/review the harbour schedule parser\nand its tests")
        );
        assert_eq!(
            asked,
            vec!["pane.get", "pane.read:span"],
            "the screen is read once, from one state of it"
        );
    }

    fn claude_line(value: serde_json::Value) -> String {
        value.to_string() + "\n"
    }

    /// A record of typed prompts, each answered.
    fn answered_record(prompts: &[&str]) -> String {
        prompts
            .iter()
            .enumerate()
            .map(|(index, prompt)| {
                let at = format!("2026-03-04T09:{index:02}:00Z");
                claude_line(serde_json::json!({
                    "type": "user", "uuid": format!("u{index}"), "timestamp": at,
                    "sessionId": PREFACE_SESSION, "isSidechain": false,
                    "origin": { "kind": "human" },
                    "message": { "role": "user", "content": prompt },
                })) + &claude_line(serde_json::json!({
                    "type": "assistant", "timestamp": at, "isSidechain": false,
                    "message": { "id": format!("m{index}"), "role": "assistant",
                        "content": [{ "type": "text", "text": format!("answer {index}") }],
                        "stop_reason": "end_turn" },
                }))
            })
            .collect()
    }

    /// Pages read across a move can hold one prompt row twice when the line
    /// two pages share is blank either way. Read as one span, the screen
    /// holds it once, and the earlier turn that repeats its words stays in
    /// the preface.
    #[test]
    fn preface_never_loses_a_repeated_prompt_to_a_screen_that_moved_mid_read() {
        let fixture = Fixture::new();
        fixture.write(
            &format!(".claude/projects/-invented-harbour/{PREFACE_SESSION}.jsonl"),
            &answered_record(&["first task", "continue", "continue"]),
        );
        // Blank history with only the newest prompt on it, 998 lines up:
        // two lines printed after a first page would carry it into the
        // second page too.
        let mut rows: Vec<String> = vec![String::new(); 2_500];
        let total = rows.len() + 1;
        rows[total - 1 - 998] = "\u{276f} continue".into();
        rows.push("\u{276f} ".into());
        let mut screen = FakeScreen::new(rows);
        screen.grow = Some((1, vec![String::new(), String::new()]));
        let (result, asked) =
            ask_preface(&fixture, claude_pane(), screen, &preface_params(None, 50));
        let preface = preface_of(result);
        assert_eq!(
            prompts_of(&preface),
            vec![Some("first task"), Some("continue")]
        );
        assert_eq!(preface.omitted, 0);
        assert_eq!(asked, vec!["pane.get", "pane.read:span"]);
    }

    #[test]
    fn preface_with_no_top_offset_takes_the_screens_top_as_the_clients() {
        let fixture = Fixture::new();
        planted_record(&fixture);
        // A screen that forgot everything before turn 5.
        let (result, _) = ask_preface(
            &fixture,
            claude_pane(),
            FakeScreen::new(screen_of(5..9, 3)),
            &preface_params(None, 50),
        );
        let preface = preface_of(result);
        assert_eq!(preface.turns.len(), 5);
        assert_eq!(
            preface.turns[4].prompt.as_deref(),
            Some("now chunk the timetable by pier")
        );
    }

    #[test]
    fn preface_keeps_the_newest_max_turns_prompted_turns_and_counts_the_rest() {
        let fixture = Fixture::new();
        planted_record(&fixture);
        let (result, _) = ask_preface(
            &fixture,
            claude_pane(),
            FakeScreen::new(screen_of(5..9, 0)),
            &preface_params(None, 2),
        );
        let preface = preface_of(result);
        // The two newest prompted turns, and the task turn between them.
        assert_eq!(
            prompts_of(&preface),
            vec![
                Some("summarise the tide tables for the north pier"),
                None,
                Some("now chunk the timetable by pier"),
            ]
        );
        assert_eq!(preface.omitted, 2);
    }

    #[test]
    fn preface_with_nothing_above_the_screen_says_so() {
        let fixture = Fixture::new();
        planted_record(&fixture);
        let (result, _) = ask_preface(
            &fixture,
            claude_pane(),
            FakeScreen::new(screen_of(0..9, 0)),
            &preface_params(None, 50),
        );
        assert_eq!(preface_reason(result), PrefaceReason::NothingAbove);
    }

    #[test]
    fn preface_that_cannot_place_its_seam_answers_none_rather_than_a_guess() {
        let fixture = Fixture::new();
        planted_record(&fixture);

        // The client's oldest line is on no row of this screen.
        let (result, _) = ask_preface(
            &fixture,
            claude_pane(),
            FakeScreen::new(screen_of(3..9, 0)),
            &preface_params(Some((5, "a line this screen never showed")), 50),
        );
        assert_eq!(preface_reason(result), PrefaceReason::SeamNotFound);

        // The anchor is placed, and the held rows show neither prompts nor
        // prompt words. The record's older turns are above the held screen;
        // omit the newest prompted turn, which may own the visible answer.
        let rows: Vec<String> = (0..30)
            .map(|row| format!("  unrelated output {row}"))
            .collect();
        let screen = FakeScreen::new(rows.clone());
        let top = (screen.offset_of(4), rows[4].as_str());
        let (result, _) = ask_preface(
            &fixture,
            claude_pane(),
            screen,
            &preface_params(Some(top), 50),
        );
        let preface = preface_of(result);
        let prompted: Vec<_> = preface
            .turns
            .iter()
            .filter(|turn| turn.start == TurnStart::Prompt)
            .map(|turn| turn.id.clone())
            .collect();
        assert_eq!(
            prompted,
            [1, 20, 25, 35, 39, 57].map(|id| format!("00000000-0000-4000-8000-{id:012}"))
        );
        assert_eq!(
            preface.turns.len(),
            8,
            "wake and task turns still ride along"
        );
    }

    const CODEX_THREAD: &str = "00000000-0000-7000-8000-000000000000";

    fn codex_turn_id(n: u32) -> String {
        format!("00000000-0000-7000-8000-00000000000{n}")
    }

    /// A codex pane whose rollout is filed where codex files it.
    fn codex_preface_pane(fixture: &Fixture) -> PaneInfo {
        fixture.write(
            &format!(".codex/sessions/2026/03/04/rollout-2026-03-04T09-00-00-{CODEX_THREAD}.jsonl"),
            include_str!("../preface/fixtures/codex-record.jsonl"),
        );
        pane(Some(session(
            "codex",
            AgentSessionRefKind::Id,
            CODEX_THREAD,
        )))
    }

    /// The rows codex leaves for the fixture rollout's turns from the one
    /// that asked for the private helpers on: its prompt glyph, its
    /// bulleted messages, and its input box.
    fn codex_screen() -> Vec<String> {
        (0..6)
            .map(|row| format!("  older tool output {row}"))
            .chain(
                [
                    "\u{203a} Only rename the private ones.",
                    "",
                    "\u{2022} Ran invented command",
                    "  \u{2514} invented tool output",
                    "",
                    "\u{2022} Renamed the private helpers.",
                    "",
                    "\u{2022} Goal step finished.",
                    "",
                    "\u{203a} Continue with the tests.",
                    "",
                    "\u{2022} Tests added.",
                    "",
                    "\u{203a} Run the full check.",
                    "",
                    "\u{2022} Running it now.",
                    "",
                    "\u{203a} ",
                    "  invented model \u{b7} 100% context left",
                ]
                .map(String::from),
            )
            .collect()
    }

    #[test]
    fn preface_quotes_a_codex_panes_turns_above_the_oldest_held_prompt() {
        let fixture = Fixture::new();
        let rows = codex_screen();

        // Held from the older tool output down: the oldest prompt held is
        // the one asking for the private helpers, and every turn before it
        // is the preface.
        let held_from = row_index(&rows, "  older tool output 3");
        let screen = FakeScreen::new(rows.clone());
        let top = (screen.offset_of(held_from), rows[held_from].as_str());
        let (result, asked) = ask_preface(
            &fixture,
            codex_preface_pane(&fixture),
            screen,
            &PanePrefaceParams {
                top_lines: Some(held_run(&rows, held_from)),
                ..preface_params(Some(top), 50)
            },
        );
        let preface = preface_of(result);
        assert_eq!(preface.agent, "codex");
        assert_eq!(preface.session_id, CODEX_THREAD);
        assert_eq!(preface.omitted, 0);
        assert_eq!(
            preface
                .turns
                .iter()
                .map(|turn| (turn.id.clone(), turn.end))
                .collect::<Vec<_>>(),
            vec![
                (codex_turn_id(1), TurnEnd::Answered),
                (codex_turn_id(2), TurnEnd::Answered),
                (codex_turn_id(3), TurnEnd::Aborted),
            ]
        );
        assert_eq!(
            prompts_of(&preface),
            vec![
                Some("Summarize   the layout module\n\nand list its public functions."),
                Some("Compare these:\n[image]\nwhich one is wider?"),
                Some("Rename every helper."),
            ]
        );
        assert_eq!(
            preface.turns[1].answer.as_deref(),
            Some("The first one is wider.")
        );
        assert_eq!(asked, vec!["pane.get", "pane.read:span"]);

        // Held from inside that turn's answer: its prompt is above what is
        // held, so it is quoted whole, and so is the goal turn after it.
        let held_from = row_index(&rows, "\u{2022} Renamed the private helpers.");
        let screen = FakeScreen::new(rows.clone());
        let top = (screen.offset_of(held_from), rows[held_from].as_str());
        let (result, _) = ask_preface(
            &fixture,
            codex_preface_pane(&fixture),
            screen,
            &PanePrefaceParams {
                top_lines: Some(held_run(&rows, held_from)),
                ..preface_params(Some(top), 50)
            },
        );
        let preface = preface_of(result);
        assert_eq!(
            preface
                .turns
                .iter()
                .map(|turn| (turn.id.clone(), turn.start))
                .collect::<Vec<_>>(),
            vec![
                (codex_turn_id(1), TurnStart::Prompt),
                (codex_turn_id(2), TurnStart::Prompt),
                (codex_turn_id(3), TurnStart::Prompt),
                (codex_turn_id(4), TurnStart::Prompt),
                (codex_turn_id(6), TurnStart::Task),
            ]
        );
        assert_eq!(
            preface.turns[4].answer.as_deref(),
            Some("Goal step finished.")
        );
    }

    /// A pi pane whose session file is the one it reports.
    fn pi_preface_pane(fixture: &Fixture) -> PaneInfo {
        let path = fixture.write(
            ".pi/agent/sessions/--invented--/2026-03-04T09-00-00-000Z_session-1.jsonl",
            include_str!("../preface/fixtures/pi-record.jsonl"),
        );
        pane(Some(session(
            "pi",
            AgentSessionRefKind::Path,
            path.to_str().expect("a path"),
        )))
    }

    /// pi's prompt background as a capture of its screen writes it.
    const PI_PROMPT_BG: &str = "48;2;33;59;73";

    /// One row of a pi prompt block, the way pi draws it: a padded cell,
    /// then the person's words, every cell under the block's background.
    fn pi_prompt_row(text: &str, background: &str) -> String {
        format!(
            "\u{1b}[0m\u{1b}[{background}m \u{1b}[0m\u{1b}[38;2;222;224;225m\u{1b}[{background}m{text}  \u{1b}[0m"
        )
    }

    /// The full-width padding row pi draws above and below a prompt block.
    fn pi_padding_row(background: &str) -> String {
        format!("\u{1b}[0m\u{1b}[{background}m{}\u{1b}[0m", " ".repeat(40))
    }

    /// A prompt block: padding, the prompt's rows, padding.
    fn pi_prompt_block(lines: &[&str], background: &str) -> Vec<String> {
        std::iter::once(pi_padding_row(background))
            .chain(lines.iter().map(|line| pi_prompt_row(line, background)))
            .chain(std::iter::once(pi_padding_row(background)))
            .collect()
    }

    fn pi_answer_rows(text: &str) -> Vec<String> {
        vec![
            String::new(),
            format!("\u{1b}[0m\u{1b}[38;2;222;224;225m {text}\u{1b}[0m"),
            String::new(),
        ]
    }

    /// The rows pi leaves for the fixture record's turns from the one that
    /// added a test on, under some older tool output, with every prompt
    /// block drawn in `background`.
    ///
    /// How pi draws a skill invocation is in no capture; its block is drawn
    /// here as one that lines up with no record prompt, which may stand for
    /// one record prompt the screen shows no words of.
    fn pi_screen(background: &str) -> Vec<String> {
        let mut rows: Vec<String> = (0..6)
            .map(|row| format!("\u{1b}[0m\u{1b}[48;2;37;65;49m older tool output {row}\u{1b}[0m"))
            .collect();
        for (prompt, answer) in [
            (vec!["Add a test."], Some("Test added.")),
            (vec!["Ship it."], Some("Shipped.")),
            (
                vec!["[skill] neutral-skill", "Draw the module map."],
                Some("Map drawn."),
            ),
            (vec!["Watch the deploy."], None),
        ] {
            rows.extend(pi_prompt_block(&prompt, background));
            if let Some(answer) = answer {
                rows.extend(pi_answer_rows(answer));
            }
        }
        rows.extend([
            "\u{1b}[0m\u{1b}[48;2;37;65;49m $ true\u{1b}[0m".to_string(),
            String::new(),
            "\u{2500}".repeat(40),
            String::new(),
            "\u{2500}".repeat(40),
            " ~/invented (main)".to_string(),
        ]);
        rows
    }

    /// The pi fixture's turns before the one that added a test.
    const PI_TURNS_ABOVE: [(&str, TurnStart, TurnEnd); 5] = [
        ("u1", TurnStart::Prompt, TurnEnd::Answered),
        ("u2", TurnStart::Prompt, TurnEnd::Answered),
        ("w3", TurnStart::Wake, TurnEnd::Answered),
        ("u4", TurnStart::Prompt, TurnEnd::Aborted),
        ("u5", TurnStart::Prompt, TurnEnd::Error),
    ];

    fn turn_summary(preface: &Preface) -> Vec<(&str, TurnStart, TurnEnd)> {
        preface
            .turns
            .iter()
            .map(|turn| (turn.id.as_str(), turn.start, turn.end))
            .collect()
    }

    /// pi sets a prompt apart by its background alone, so the screen is
    /// read styled and a prompt row is the first text row of a block in
    /// pi's prompt colour.
    #[test]
    fn preface_quotes_a_pi_panes_turns_above_the_oldest_held_prompt_block() {
        let fixture = Fixture::new();
        let rows = pi_screen(PI_PROMPT_BG);
        let held_from = rows
            .iter()
            .position(|row| crate::pane::strip_ansi(row) == " older tool output 2")
            .expect("a held row");
        let screen = FakeScreen::new(rows.clone());
        let top = (screen.offset_of(held_from), "");
        let held_run: Vec<String> = held_run(&rows, held_from)
            .iter()
            .map(|row| crate::pane::strip_ansi(row))
            .collect();
        for params in [
            PanePrefaceParams {
                top_lines: Some(held_run.clone()),
                ..preface_params(Some(top), 50)
            },
            preface_params(None, 50),
        ] {
            let (result, asked) = ask_preface(
                &fixture,
                pi_preface_pane(&fixture),
                FakeScreen::new(rows.clone()),
                &params,
            );
            let preface = preface_of(result);
            assert_eq!(preface.agent, "pi");
            assert_eq!(preface.session_id, "session-1");
            assert_eq!(preface.omitted, 0);
            assert_eq!(turn_summary(&preface), PI_TURNS_ABOVE.to_vec());
            assert_eq!(
                prompts_of(&preface),
                vec![
                    Some("Explain   the relay\n\nin two lines."),
                    Some("Check the build."),
                    None,
                    Some("Rewrite the parser."),
                    Some("Try again."),
                ]
            );
            assert_eq!(
                preface.turns[2].answer.as_deref(),
                Some("Still waiting on the job.")
            );
            assert_eq!(asked, vec!["pane.get", "pane.read:span:ansi"]);
        }
    }

    /// Without pi's prompt colour under a prompt's words there is no
    /// evidence a row is a prompt, and the seam is refused rather than
    /// guessed: a screen whose styling is gone, prompts drawn in the tool
    /// colour or another theme's, or prompt words with only a foreground.
    #[test]
    fn preface_refuses_a_pi_seam_without_pi_prompt_colour() {
        let fixture = Fixture::new();
        let plain_prompts: Vec<String> = pi_screen(PI_PROMPT_BG)
            .iter()
            .map(|row| row.replace(&format!("\u{1b}[{PI_PROMPT_BG}m"), ""))
            .collect();
        for (case, rows) in [
            (
                "no styling",
                pi_screen(PI_PROMPT_BG)
                    .iter()
                    .map(|row| crate::pane::strip_ansi(row))
                    .collect(),
            ),
            ("tool colour", pi_screen("48;2;37;65;49")),
            ("light theme", pi_screen("48;2;225;234;245")),
            ("foreground only", plain_prompts),
        ] {
            assert!(
                rows.iter()
                    .any(|row| crate::pane::strip_ansi(row) == " Add a test.  "),
                "{case}: the prompt's words are still on the screen"
            );
            let (result, _) = ask_preface(
                &fixture,
                pi_preface_pane(&fixture),
                FakeScreen::new(rows),
                &preface_params(None, 50),
            );
            assert_eq!(
                preface_reason(result),
                PrefaceReason::SeamNotFound,
                "{case}"
            );
        }
    }

    /// Only a block's first row stands for its prompt. A later row of a
    /// prompt that repeats an older prompt's words is no prompt row, so the
    /// seam stays at the block that holds it.
    #[test]
    fn preface_places_a_pi_seam_on_a_prompt_blocks_first_row_only() {
        let fixture = Fixture::new();
        let message = |id: &str, parent: &str, at: &str, role: &str, text: &str| {
            serde_json::json!({
                "type": "message", "id": id, "parentId": parent, "timestamp": at,
                "message": {
                    "role": role,
                    "content": [{"type": "text", "text": text}],
                    "stopReason": "stop",
                },
            })
            .to_string()
        };
        let record = [
            r#"{"type":"session","version":3,"id":"session-2"}"#.to_string(),
            message("p1", "", "2026-03-04T09:00:00Z", "user", "Add a test."),
            message(
                "a1",
                "p1",
                "2026-03-04T09:00:01Z",
                "assistant",
                "Test added.",
            ),
            message(
                "p2",
                "a1",
                "2026-03-04T09:01:00Z",
                "user",
                "Ship it.\nAdd a test.",
            ),
            message("a2", "p2", "2026-03-04T09:01:01Z", "assistant", "Shipped."),
            message(
                "p3",
                "a2",
                "2026-03-04T09:02:00Z",
                "user",
                "Watch the deploy.",
            ),
        ]
        .join("\n")
        .replace(r#""parentId":"""#, r#""parentId":null"#);
        let path = fixture.write(
            ".pi/agent/sessions/--invented--/2026-03-04T09-00-00-000Z_session-2.jsonl",
            &record,
        );
        // The older turn's answer above the block, so the block's start is
        // on the screen.
        let mut rows = pi_answer_rows("Test added.");
        rows.extend(pi_prompt_block(&["Ship it.", "Add a test."], PI_PROMPT_BG));
        rows.extend(pi_answer_rows("Shipped."));
        rows.extend(pi_prompt_block(&["Watch the deploy."], PI_PROMPT_BG));
        let (result, _) = ask_preface(
            &fixture,
            pane(Some(session(
                "pi",
                AgentSessionRefKind::Path,
                path.to_str().expect("a path"),
            ))),
            FakeScreen::new(rows),
            &preface_params(None, 50),
        );
        let preface = preface_of(result);
        assert_eq!(
            turn_summary(&preface),
            vec![("p1", TurnStart::Prompt, TurnEnd::Answered)]
        );
    }

    /// A screen whose history begins inside a prompt block holds no start
    /// of that block: its first surviving row may be any line of the
    /// prompt. Taken for a prompt start, a later line that repeats the
    /// prompt's first would place the seam on that turn and leave it out of
    /// the preface unseen.
    #[test]
    fn preface_never_starts_a_pi_prompt_in_a_block_cut_by_the_screens_top() {
        let fixture = Fixture::new();
        let message = |id: &str, parent: &str, at: &str, role: &str, text: &str| {
            serde_json::json!({
                "type": "message", "id": id, "parentId": parent, "timestamp": at,
                "message": {
                    "role": role,
                    "content": [{"type": "text", "text": text}],
                    "stopReason": "stop",
                },
            })
            .to_string()
        };
        let record = [
            r#"{"type":"session","version":3,"id":"session-3"}"#.to_string(),
            message("p1", "", "2026-03-04T09:00:00Z", "user", "Add a test."),
            message(
                "a1",
                "p1",
                "2026-03-04T09:00:01Z",
                "assistant",
                "Test added.",
            ),
            message(
                "p2",
                "a1",
                "2026-03-04T09:01:00Z",
                "user",
                "Read these files\n\nfile-a.ts contains essential context\n\nRead these files",
            ),
            message(
                "a2",
                "p2",
                "2026-03-04T09:01:01Z",
                "assistant",
                "Read them.",
            ),
            message(
                "p3",
                "a2",
                "2026-03-04T09:02:00Z",
                "user",
                "Watch the deploy.",
            ),
        ]
        .join("\n")
        .replace(r#""parentId":"""#, r#""parentId":null"#);
        let path = fixture.write(
            ".pi/agent/sessions/--invented--/2026-03-04T09-00-00-000Z_session-3.jsonl",
            &record,
        );
        // History kept from the middle prompt's repeated last line on: the
        // rest of its block, its answer, and the newest prompt.
        let mut rows = vec![
            pi_prompt_row("Read these files", PI_PROMPT_BG),
            pi_padding_row(PI_PROMPT_BG),
        ];
        rows.extend(pi_answer_rows("Read them."));
        rows.extend(pi_prompt_block(&["Watch the deploy."], PI_PROMPT_BG));
        let (result, _) = ask_preface(
            &fixture,
            pane(Some(session(
                "pi",
                AgentSessionRefKind::Path,
                path.to_str().expect("a path"),
            ))),
            FakeScreen::new(rows),
            &preface_params(None, 50),
        );
        let preface = preface_of(result);
        assert_eq!(
            turn_summary(&preface),
            vec![
                ("p1", TurnStart::Prompt, TurnEnd::Answered),
                ("p2", TurnStart::Prompt, TurnEnd::Answered),
            ]
        );
    }

    /// The agy fixture transcript planted where the conversation id leads,
    /// beside a truncated copy that must never be what is read.
    fn planted_agy_transcript(fixture: &Fixture) -> PathBuf {
        fixture.write(
            &format!("{AGY_LOGS}/transcript_full.jsonl"),
            include_str!("../../tests/fixtures/session-record/agy/transcript_full.jsonl"),
        );
        fixture.write(
            &format!("{AGY_LOGS}/transcript.jsonl"),
            "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\
             \"status\":\"DONE\",\"created_at\":\"2026-03-04T09:15:00Z\",\
             \"content\":\"<USER_REQUEST>\\ntruncated copy\\n</USER_REQUEST>\"}\n",
        )
    }

    /// The rows the agy fixture's turn at `index` leaves on a screen, drawn
    /// the way agy draws them: the person's words after `>`, the agent's
    /// after a bullet.
    fn agy_turn_rows(index: usize) -> Vec<String> {
        let said = |line: &str| format!("\u{25cf} {line}");
        let rule = || "\u{2500}".repeat(40);
        let rows: Vec<String> = match index {
            0 => vec![
                rule(),
                "> Explain the relay".into(),
                "  and why it waits".into(),
                said("Viewed notes.md"),
                said("The relay waits for the build."),
                "  It resumes when the build finishes.".into(),
            ],
            1 => vec![said("Read build.log"), said("The build passed")],
            2 => vec![rule(), "> Rename the beacon".into()],
            3 => vec![
                rule(),
                "> Rename the beacon to lighthouse instead".into(),
                said("Ran make test"),
                said("Edited beacon.rs"),
                said("Renamed the beacon to lighthouse."),
            ],
            4 => vec![
                rule(),
                "> Ship the lighthouse".into(),
                said("Ran make ship"),
            ],
            5 => vec![rule(), "> Try shipping again".into(), said("Ran make ship")],
            _ => unreachable!(),
        };
        rows.into_iter()
            .chain(std::iter::once(String::new()))
            .collect()
    }

    fn agy_screen_of(turns: std::ops::Range<usize>, older_rows: usize) -> Vec<String> {
        (0..older_rows)
            .map(|row| format!("  older tool output {row}"))
            .chain(turns.flat_map(agy_turn_rows))
            .chain([
                "\u{2500}".repeat(40),
                ">".into(),
                "\u{2500}".repeat(40),
                "  ? for shortcuts".into(),
            ])
            .collect()
    }

    #[test]
    fn preface_answers_an_agy_pane_with_the_turns_above_the_seam() {
        let fixture = Fixture::new();
        let truncated = planted_agy_transcript(&fixture);
        // The screen still has turns 2 to 5; the client holds it from a row
        // of turn 3's work down, so turn 3 is cut by the seam and turn 4's
        // prompt is the oldest it holds.
        let rows = agy_screen_of(2..6, 6);
        let held_from = row_index(&rows, "\u{25cf} Edited beacon.rs");
        for reported in [None, Some(truncated)] {
            let screen = FakeScreen::new(rows.clone());
            let top = (screen.offset_of(held_from), rows[held_from].as_str());
            let (result, asked) = ask_preface(
                &fixture,
                pane(Some(agy_session(reported.clone()))),
                screen,
                &PanePrefaceParams {
                    top_lines: Some(held_run(&rows, held_from)),
                    ..preface_params(Some(top), 50)
                },
            );
            let preface = preface_of(result);
            assert_eq!(preface.agent, "agy");
            assert_eq!(preface.session_id, AGY_CONVERSATION);
            assert!(!preface.revision.is_empty());
            assert_eq!(preface.omitted, 0);
            let turns: Vec<_> = preface
                .turns
                .iter()
                .map(|turn| {
                    (
                        turn.id.as_str(),
                        turn.start,
                        turn.prompt.as_deref(),
                        turn.end,
                        turn.answer.as_deref(),
                    )
                })
                .collect();
            assert_eq!(
                turns,
                [
                    (
                        "0",
                        TurnStart::Prompt,
                        Some("Explain\t the relay\nand why it waits"),
                        TurnEnd::Answered,
                        Some("The relay waits for the build.\nIt resumes when the build finishes."),
                    ),
                    (
                        "7",
                        TurnStart::Task,
                        None,
                        TurnEnd::Answered,
                        Some("```\n\n## The build passed\n\n| step | result |\n| --- | --- |\n| relay | ok |"),
                    ),
                    (
                        "11",
                        TurnStart::Prompt,
                        Some("Rename the beacon"),
                        TurnEnd::Open,
                        None,
                    ),
                    // Cut by the seam and quoted whole.
                    (
                        "12",
                        TurnStart::Prompt,
                        Some("Rename the beacon to lighthouse instead"),
                        TurnEnd::Answered,
                        Some("Renamed the beacon to lighthouse."),
                    ),
                ],
                "reported {reported:?}"
            );
            assert_eq!(asked, vec!["pane.get", "pane.read:span"]);
        }
    }

    #[test]
    fn preface_for_an_agy_pane_holding_its_first_prompt_has_nothing_above() {
        let fixture = Fixture::new();
        planted_agy_transcript(&fixture);
        let (result, _) = ask_preface(
            &fixture,
            pane(Some(agy_session(None))),
            FakeScreen::new(agy_screen_of(0..6, 3)),
            &preface_params(None, 50),
        );
        assert_eq!(preface_reason(result), PrefaceReason::NothingAbove);

        // Unrelated rows show neither sent prompts nor their words. Every
        // older turn can be prefaced; the newest may own the visible answer.
        let rows: Vec<String> = (0..20).map(|row| format!("  unrelated {row}")).collect();
        let (result, _) = ask_preface(
            &fixture,
            pane(Some(agy_session(None))),
            FakeScreen::new(rows),
            &preface_params(None, 50),
        );
        assert_eq!(
            turn_summary(&preface_of(result)),
            vec![
                ("0", TurnStart::Prompt, TurnEnd::Answered),
                ("7", TurnStart::Task, TurnEnd::Answered),
                ("11", TurnStart::Prompt, TurnEnd::Open),
                ("12", TurnStart::Prompt, TurnEnd::Answered),
                ("20", TurnStart::Prompt, TurnEnd::Error),
            ]
        );

        // Rows repeating prompt words without the marker remain ambiguous.
        let rows: Vec<String> = agy_screen_of(0..6, 3)
            .into_iter()
            .map(|row| match row.strip_prefix("> ") {
                Some(words) => format!("\u{25cf} {words}"),
                None => row,
            })
            .collect();
        let (result, _) = ask_preface(
            &fixture,
            pane(Some(agy_session(None))),
            FakeScreen::new(rows),
            &preface_params(None, 50),
        );
        assert_eq!(preface_reason(result), PrefaceReason::SeamNotFound);
    }

    #[test]
    fn preface_reasons_reuse_the_prompt_trails_refusals() {
        let fixture = Fixture::new();
        let screen = || FakeScreen::new(screen_of(5..9, 0));

        assert_eq!(
            preface_reason(
                ask_preface(&fixture, pane(None), screen(), &preface_params(None, 50)).0
            ),
            PrefaceReason::NoSession
        );
        // A harness this server has no preface reader for.
        let (result, asked) = ask_preface(
            &fixture,
            pane(Some(session(
                "droid",
                AgentSessionRefKind::Id,
                "droid-session",
            ))),
            screen(),
            &preface_params(None, 50),
        );
        assert_eq!(preface_reason(result), PrefaceReason::UnsupportedAgent);
        assert_eq!(asked, vec!["pane.get"], "the screen is never read");
        assert_eq!(
            preface_reason(
                ask_preface(&fixture, claude_pane(), screen(), &preface_params(None, 50)).0
            ),
            PrefaceReason::NoRecord
        );
        for (agent, kind, value) in [
            ("codex", AgentSessionRefKind::Id, "0199f3c2b7d84a1e9c05"),
            ("pi", AgentSessionRefKind::Path, "/invented/pi.jsonl"),
        ] {
            let (result, _) = ask_preface(
                &fixture,
                pane(Some(session(agent, kind, value))),
                screen(),
                &preface_params(None, 50),
            );
            assert_eq!(preface_reason(result), PrefaceReason::NoRecord, "{agent}");
        }
        fixture.write(
            &format!(".claude/projects/-invented-harbour/{PREFACE_SESSION}.jsonl"),
            "not a record\n",
        );
        assert_eq!(
            preface_reason(
                ask_preface(&fixture, claude_pane(), screen(), &preface_params(None, 50)).0
            ),
            PrefaceReason::Unreadable
        );
    }

    #[test]
    fn preface_params_are_checked_before_the_app_is_asked() {
        // The receiver is dropped, so any dispatch to the app would fail.
        let (tx, _) = crate::api::request_channel();
        for params in [
            PanePrefaceParams {
                pane_id: " ".into(),
                ..preface_params(None, 50)
            },
            PanePrefaceParams {
                top_lines: Some(vec!["a line".into()]),
                ..preface_params(None, 50)
            },
            PanePrefaceParams {
                top_lines: None,
                ..preface_params(Some((3, "a line")), 50)
            },
            // A run is never empty, and holds at most 64 lines.
            PanePrefaceParams {
                top_lines: Some(Vec::new()),
                ..preface_params(Some((3, "a line")), 50)
            },
            PanePrefaceParams {
                top_lines: Some(vec!["a line".into(); MAX_TOP_LINES + 1]),
                ..preface_params(Some((3, "a line")), 50)
            },
        ] {
            let response = handle_preface("req".into(), &params, &tx);
            let parsed: ErrorResponse = serde_json::from_str(&response)
                .unwrap_or_else(|_| panic!("expected an error response, got: {response}"));
            assert_eq!(parsed.error.code, "invalid_params");
        }
    }

    #[test]
    fn preface_response_is_the_shape_a_client_reads() {
        let fixture = Fixture::new();
        let (tx, responder) = fake_app(pane(None), FakeScreen::new(Vec::new()));
        let response = respond(
            "req_preface".into(),
            preface_sources(&preface_params(None, 50), &tx, Some(fixture.root.clone())),
        );
        drop(tx);
        responder.join().unwrap();
        assert_eq!(
            response,
            r#"{"id":"req_preface","result":{"type":"preface","pane_id":"wG4:p1","terminal_id":"term_beacon","preface":null,"reason":"no_session"}}"#
        );
    }
}
