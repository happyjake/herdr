use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::api::credentials::CredentialContext;
use crate::api::schema::{
    PaneFileKind, PaneFileTicketDropParams, PaneFileTicketParams, ResponseResult,
};
use crate::api::server::error_response_json;
use crate::api::ApiRequestSender;
use crate::platform::named_file;

use super::super::{FileLookup, PaneFiles};
use super::{
    encode_result, lookup, media, Failure, OpenFacts, OpenState, OpenedFile, SharedNamedFiles,
};

pub(in crate::api) const TICKET_TTL_MS: u64 = 600_000;
const TICKET_TTL: Duration = Duration::from_millis(TICKET_TTL_MS);
const MAX_TICKETS: usize = 64;
const MAX_HTTP_READS: usize = 8;

pub(super) struct Tickets {
    entries: Mutex<VecDeque<Entry>>,
    reads: Semaphore,
    last_unknown: Mutex<Option<Instant>>,
    started: Instant,
    #[cfg(debug_assertions)]
    test_clock: Option<std::path::PathBuf>,
}

impl Default for Tickets {
    fn default() -> Self {
        Self {
            entries: Mutex::default(),
            reads: Semaphore::new(MAX_HTTP_READS),
            last_unknown: Mutex::default(),
            started: Instant::now(),
            #[cfg(debug_assertions)]
            test_clock: std::env::var_os("HERDR_TEST_NAMED_FILE_CLOCK").map(Into::into),
        }
    }
}

struct Binding {
    pane_id: String,
    pane: Weak<PaneFiles>,
    file_id: String,
    version: String,
    media_type: &'static str,
    kind: PaneFileKind,
    credential: CredentialContext,
}

impl Binding {
    fn lookup(&self) -> Option<FileLookup> {
        self.pane.upgrade()?.lookup_for_open(&self.file_id)
    }
}

struct Entry {
    ticket: String,
    binding: Arc<Binding>,
    deadline: Duration,
}

struct Now {
    epoch_ms: u64,
    elapsed: Duration,
}

impl Now {
    fn reply(&self, id: &str, ticket: &str) -> Result<String, Failure> {
        encode_result(
            id,
            ResponseResult::PaneFileTicket {
                ticket: ticket.into(),
                path: format!("/file/{ticket}"),
                expires_ms: self.epoch_ms.saturating_add(TICKET_TTL_MS),
            },
        )
    }
}

impl Tickets {
    fn now(&self) -> Now {
        #[cfg(debug_assertions)]
        if let Some(ms) = self
            .test_clock
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| text.trim().parse().ok())
        {
            return Now {
                epoch_ms: ms,
                elapsed: Duration::from_millis(ms),
            };
        }
        Now {
            epoch_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
            elapsed: self.started.elapsed(),
        }
    }

    fn get(&self, ticket: &str) -> Option<Arc<Binding>> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = entries.iter().find(|entry| entry.ticket == ticket)?;
        (entry.binding.pane.strong_count() != 0 && self.now().elapsed < entry.deadline)
            .then(|| Arc::clone(&entry.binding))
    }

    fn issue(&self, id: &str, binding: Binding) -> Result<String, Failure> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let now = self.now();
        let ticket = loop {
            let mut random = [0; 16];
            getrandom::fill(&mut random).map_err(|_| Failure::Refused)?;
            let ticket = format!("t_{}", URL_SAFE_NO_PAD.encode(random));
            if !entries.iter().any(|entry| entry.ticket == ticket) {
                break ticket;
            }
        };
        let reply = now.reply(id, &ticket)?;
        entries
            .retain(|entry| now.elapsed < entry.deadline && entry.binding.pane.strong_count() != 0);
        if entries.len() == MAX_TICKETS {
            entries.pop_front();
        }
        entries.push_back(Entry {
            ticket,
            binding: Arc::new(binding),
            deadline: now.elapsed.saturating_add(TICKET_TTL),
        });
        Ok(reply)
    }

    fn renew(&self, id: &str, ticket: &str, binding: &Arc<Binding>) -> Result<String, Failure> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let now = self.now();
        let entry = entries
            .iter_mut()
            .find(|entry| {
                entry.ticket == ticket
                    && Arc::ptr_eq(&entry.binding, binding)
                    && now.elapsed < entry.deadline
            })
            .ok_or(Failure::TicketUnknown)?;
        let reply = now.reply(id, ticket)?;
        entry.deadline = now.elapsed.saturating_add(TICKET_TTL);
        Ok(reply)
    }

    fn record_unknown(&self) -> bool {
        let now = Instant::now();
        let mut last = self
            .last_unknown
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if last.is_some_and(|last| now.duration_since(last) < Duration::from_secs(1)) {
            return false;
        }
        *last = Some(now);
        true
    }
}

pub(in crate::api) fn handle_ticket(
    id: String,
    params: PaneFileTicketParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
    credential: &CredentialContext,
) -> String {
    let state = &shared.access;
    let mut trace = OpenFacts::default();
    let result = match (&params.version, &params.ticket) {
        (Some(version), None) => state.with_file(
            shared,
            || lookup(api_tx, &params.pane_id, &params.file_id),
            &mut trace,
            |path, _, mut opened, trace, listed| {
                if state.version(opened.facts)? != *version {
                    return Err(Failure::Changed);
                }
                let prefix = opened.sniff_prefix()?;
                let (kind, media_type) = media::ticket_kind(&prefix, path, opened.facts.size);
                trace.kind = Some(kind);
                state.check_version(&opened, version)?;
                if !matches!(
                    kind,
                    PaneFileKind::Audio | PaneFileKind::Video | PaneFileKind::Image
                ) {
                    return Err(Failure::TicketRefused);
                }
                state.tickets.issue(
                    &id,
                    Binding {
                        pane_id: params.pane_id.clone(),
                        pane: listed.pane,
                        file_id: params.file_id.clone(),
                        version: version.clone(),
                        media_type,
                        kind,
                        credential: credential.clone(),
                    },
                )
            },
        ),
        (None, Some(ticket)) => state.renew_ticket(&id, ticket, &params, shared, &mut trace),
        _ => Err(Failure::BadTicketParams),
    };
    if !matches!((&params.version, &params.ticket), (None, Some(_))) {
        state.trace.get_or_init(super::Trace::for_server).record(
            "ticket",
            &params.pane_id,
            &params.file_id,
            result.as_ref().err().map_or("ok", |failure| failure.code()),
            credential,
            trace,
        );
    }
    result
        .unwrap_or_else(|failure| error_response_json(id, failure.code(), failure.message().into()))
}

pub(in crate::api) fn handle_ticket_drop(
    id: String,
    params: PaneFileTicketDropParams,
    shared: &SharedNamedFiles,
) -> String {
    shared
        .access
        .tickets
        .entries
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|entry| entry.ticket != params.ticket);
    encode_result(&id, ResponseResult::Ok {})
        .unwrap_or_else(|failure| error_response_json(id, failure.code(), failure.message().into()))
}

impl OpenState {
    fn renew_ticket(
        &self,
        id: &str,
        ticket: &str,
        params: &PaneFileTicketParams,
        shared: &SharedNamedFiles,
        trace: &mut OpenFacts,
    ) -> Result<String, Failure> {
        let binding = self
            .tickets
            .get(ticket)
            .filter(|binding| {
                binding.pane_id == params.pane_id && binding.file_id == params.file_id
            })
            .ok_or(Failure::TicketUnknown)?;
        trace.kind = Some(binding.kind);
        self.with_file(
            shared,
            || Ok(binding.lookup()),
            trace,
            |_, _, opened, _, _| self.check_version(&opened, &binding.version),
        )?;
        self.tickets.renew(id, ticket, &binding)
    }

    fn check_version(&self, opened: &OpenedFile, version: &str) -> Result<(), Failure> {
        let facts = named_file::descriptor_facts(&opened.file).map_err(|_| Failure::Refused)?;
        (self.version(facts)? == version)
            .then_some(())
            .ok_or(Failure::Changed)
    }

    fn wait_for_reader(&self) -> Result<SemaphorePermit<'_>, Failure> {
        // The connection runs on a blocking thread. The runtime only drives
        // semaphore acquisition; file reads and network writes stay synchronous.
        static RUNTIME: OnceLock<Option<tokio::runtime::Runtime>> = OnceLock::new();
        let runtime = RUNTIME
            .get_or_init(|| tokio::runtime::Builder::new_current_thread().build().ok())
            .as_ref()
            .ok_or(Failure::Busy)?;
        runtime
            .block_on(self.readers.acquire())
            .map_err(|_| Failure::Busy)
    }
}

pub(in crate::api) enum TicketReadError {
    NotFound,
    Busy,
}

pub(in crate::api) struct TicketRead<'a> {
    state: &'a OpenState,
    opened: OpenedFile,
    binding: Arc<Binding>,
    trace: OpenFacts,
    _read: SemaphorePermit<'a>,
}

pub(in crate::api) fn open_ticket<'a>(
    shared: &'a SharedNamedFiles,
    ticket: &str,
    peer: Option<SocketAddr>,
) -> Result<TicketRead<'a>, TicketReadError> {
    let state = &shared.access;
    let Some(binding) = state.tickets.get(ticket) else {
        if state.tickets.record_unknown() {
            state
                .trace
                .get_or_init(super::Trace::for_server)
                .unknown_ticket(peer);
        }
        return Err(TicketReadError::NotFound);
    };
    let mut trace = OpenFacts {
        kind: Some(binding.kind),
        ..OpenFacts::default()
    };
    let file = state.with_admitted_file(
        shared,
        || Ok(binding.lookup()),
        || state.wait_for_reader(),
        &mut trace,
        |_, _, opened, _, _| {
            if state.version(opened.facts)? != binding.version {
                return Err(Failure::Changed);
            }
            Ok(opened)
        },
    );
    match file {
        Ok(opened) => Ok(TicketRead {
            state,
            opened,
            binding,
            trace,
            _read: state
                .tickets
                .reads
                .try_acquire()
                .map_err(|_| TicketReadError::Busy)?,
        }),
        Err(failure) => {
            state.trace_read_failure(&binding, failure, trace);
            Err(TicketReadError::NotFound)
        }
    }
}

impl OpenState {
    fn trace_read_failure(&self, binding: &Binding, failure: Failure, trace: OpenFacts) {
        self.trace.get_or_init(super::Trace::for_server).record(
            "read",
            &binding.pane_id,
            &binding.file_id,
            failure.code(),
            &binding.credential,
            trace,
        );
    }
}

impl TicketRead<'_> {
    pub(in crate::api) fn size(&self) -> u64 {
        self.opened.facts.size
    }

    pub(in crate::api) fn media_type(&self) -> &str {
        media::http_type(self.binding.media_type)
    }

    pub(in crate::api) fn read_slice(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        let result = (|| {
            let _slot = self.state.wait_for_reader()?;
            let read = named_file::read_exact_at(&self.opened.file, bytes, offset);
            self.state
                .check_version(&self.opened, &self.binding.version)?;
            read.map_err(|_| Failure::Refused)
        })();
        result.map_err(|failure| {
            self.state
                .trace_read_failure(&self.binding, failure, std::mem::take(&mut self.trace));
            io::Error::other(failure.message())
        })
    }
}
