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
use super::content::Body;
use super::{
    encode_result, helper, is_entry, lookup, media, Content, Failure, FoundEntry, OnDisk,
    OpenFacts, OpenState, SharedNamedFiles, TextPreview,
};

pub(in crate::api) const TICKET_TTL_MS: u64 = 600_000;
const TICKET_TTL: Duration = Duration::from_millis(TICKET_TTL_MS);
const MAX_TICKETS: usize = 64;
const MAX_HTTP_READS: usize = 8;

pub(super) struct Tickets {
    registry: Mutex<Registry>,
    reads: Semaphore,
    last_unknown: Mutex<Option<Instant>>,
    #[cfg(debug_assertions)]
    test_clock: Option<std::path::PathBuf>,
}

impl Default for Tickets {
    fn default() -> Self {
        Self {
            registry: Mutex::default(),
            reads: Semaphore::new(MAX_HTTP_READS),
            last_unknown: Mutex::default(),
            #[cfg(debug_assertions)]
            test_clock: std::env::var_os("HERDR_TEST_NAMED_FILE_CLOCK").map(Into::into),
        }
    }
}

#[derive(Default)]
struct Registry {
    entries: VecDeque<Entry>,
    generation: u64,
}

struct Binding {
    private: bool,
    pane_id: String,
    pane: Weak<PaneFiles>,
    file_id: String,
    version: String,
    media_type: &'static str,
    kind: PaneFileKind,
    credential: CredentialContext,
    lookup_api: Option<ApiRequestSender>,
}

impl Binding {
    fn live_pane(&self) -> Option<Arc<PaneFiles>> {
        self.pane.upgrade().filter(|pane| !pane.is_retired())
    }

    fn lookup(&self) -> Result<Option<FileLookup>, Failure> {
        let Some(pane) = self.live_pane() else {
            return Ok(None);
        };
        if let Some(api_tx) = &self.lookup_api {
            return Ok(lookup(
                api_tx,
                &self.pane_id,
                &self.file_id,
                &mut OpenFacts::default(),
            )?
            .filter(|found| found.pane.ptr_eq(&self.pane)));
        }
        match pane.lookup_for_open(&self.file_id) {
            None if is_entry(&self.file_id) => Err(Failure::EntryUnknown),
            found => Ok(found),
        }
    }
}

struct Entry {
    ticket: String,
    binding: Arc<Binding>,
    deadline: Duration,
}

impl Entry {
    fn live(&self, now: &Now) -> bool {
        now.tick < self.deadline && self.binding.live_pane().is_some()
    }
}

struct Now {
    epoch_ms: u64,
    tick: Duration,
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
    fn now(&self) -> Result<Now, Failure> {
        #[cfg(debug_assertions)]
        if let Some(clocks) = self
            .test_clock
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
        {
            let mut clocks = clocks.split_ascii_whitespace();
            if let Some(epoch_ms) = clocks.next().and_then(|ms| ms.parse().ok()) {
                let tick_ms = clocks
                    .next()
                    .and_then(|ms| ms.parse().ok())
                    .unwrap_or(epoch_ms);
                return Ok(Now {
                    epoch_ms,
                    tick: Duration::from_millis(tick_ms),
                });
            }
        }
        Ok(Now {
            epoch_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
            tick: crate::platform::suspend_inclusive_time().map_err(|_| Failure::Refused)?,
        })
    }

    fn generation(&self) -> u64 {
        self.registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .generation
    }

    fn invalidate(&self) {
        let mut registry = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
        registry.entries.clear();
        registry.generation += 1;
    }

    fn get(&self, ticket: &str) -> Option<Arc<Binding>> {
        let registry = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = registry
            .entries
            .iter()
            .find(|entry| entry.ticket == ticket)?;
        entry
            .live(&self.now().ok()?)
            .then(|| Arc::clone(&entry.binding))
    }

    fn check_live(&self, ticket: &str, binding: &Arc<Binding>) -> Result<(), Failure> {
        self.get(ticket)
            .filter(|current| Arc::ptr_eq(current, binding))
            .map(|_| ())
            .ok_or(Failure::TicketUnknown)
    }

    fn issue(&self, id: &str, generation: u64, binding: Binding) -> Result<String, Failure> {
        let mut registry = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
        if registry.generation != generation {
            return Err(Failure::Off);
        }
        let entries = &mut registry.entries;
        let now = self.now()?;
        let ticket = loop {
            let mut random = [0; 16];
            getrandom::fill(&mut random).map_err(|_| Failure::Refused)?;
            let ticket = format!("t_{}", URL_SAFE_NO_PAD.encode(random));
            if !entries.iter().any(|entry| entry.ticket == ticket) {
                break ticket;
            }
        };
        let reply = now.reply(id, &ticket)?;
        if binding.live_pane().is_none() {
            return Err(Failure::Unknown);
        }
        entries.retain(|entry| entry.live(&now));
        if entries.len() == MAX_TICKETS {
            entries.pop_front();
        }
        entries.push_back(Entry {
            ticket,
            binding: Arc::new(binding),
            deadline: now.tick.saturating_add(TICKET_TTL),
        });
        Ok(reply)
    }

    fn renew(&self, id: &str, ticket: &str, binding: &Arc<Binding>) -> Result<String, Failure> {
        let mut registry = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
        let now = self.now()?;
        let entry = registry
            .entries
            .iter_mut()
            .find(|entry| {
                entry.ticket == ticket && Arc::ptr_eq(&entry.binding, binding) && entry.live(&now)
            })
            .ok_or(Failure::TicketUnknown)?;
        let reply = now.reply(id, ticket)?;
        entry.deadline = now.tick.saturating_add(TICKET_TTL);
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
    let generation = state.tickets.generation();
    let result = match (shared.ticket_ttl_ms(), &params.version, &params.ticket) {
        (None, _, _) => Err(Failure::TicketRefused),
        (Some(_), Some(version), None) => {
            let listed = lookup(api_tx, &params.pane_id, &params.file_id, &mut trace);
            state.with_file(
                shared,
                || listed,
                Some(version),
                &mut trace,
                |path, policy, mut opened, trace, listed| {
                    let prefix = opened.sniff_prefix()?;
                    let (kind, media_type) = media::ticket_kind(&prefix, path, &opened);
                    trace.kind = Some(if kind == PaneFileKind::Text {
                        let file = state.file_info(path, policy, &opened)?;
                        TextPreview::read(
                            &id,
                            path,
                            file,
                            &mut opened,
                            prefix,
                            None,
                            &state.text_windows,
                        )?
                        .kind()
                    } else {
                        kind
                    });
                    state.check_version(&opened.disk, version)?;
                    if !matches!(
                        kind,
                        PaneFileKind::Audio | PaneFileKind::Video | PaneFileKind::Image
                    ) {
                        return Err(Failure::TicketRefused);
                    }
                    state.tickets.issue(
                        &id,
                        generation,
                        Binding {
                            private: trace.private.unwrap_or(true),
                            pane_id: params.pane_id.clone(),
                            pane: listed.pane,
                            file_id: params.file_id.clone(),
                            version: version.clone(),
                            media_type,
                            kind,
                            credential: credential.clone(),
                            lookup_api: (!matches!(
                                listed.scope,
                                super::super::FileScope::PromptPicture(_)
                            ))
                            .then(|| api_tx.clone()),
                        },
                    )
                },
            )
        }
        (Some(_), None, Some(ticket)) => {
            state.renew_ticket(&id, ticket, &params, shared, &mut trace, &api_tx.caller)
        }
        _ => Err(Failure::BadTicketParams),
    };
    state.trace_made_copy(&params.pane_id, &params.file_id, credential, &mut trace);
    if !matches!((&params.version, &params.ticket), (None, Some(_)))
        || result.is_err() && super::super::links::is_link(&params.file_id)
    {
        if trace.private.is_none() && trace.pending.is_none() {
            let _ = lookup(api_tx, &params.pane_id, &params.file_id, &mut trace);
        }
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
        .registry
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entries
        .retain(|entry| entry.ticket != params.ticket);
    encode_result(&id, ResponseResult::Ok {})
        .unwrap_or_else(|failure| error_response_json(id, failure.code(), failure.message().into()))
}

impl OpenState {
    pub(in crate::api::named_files) fn invalidate_tickets(&self) {
        self.tickets.invalidate();
    }

    fn renew_ticket(
        &self,
        id: &str,
        ticket: &str,
        params: &PaneFileTicketParams,
        shared: &SharedNamedFiles,
        trace: &mut OpenFacts,
        caller: &crate::api::Caller,
    ) -> Result<String, Failure> {
        let binding = self
            .tickets
            .get(ticket)
            .filter(|binding| {
                binding.pane_id == params.pane_id
                    && binding.file_id == params.file_id
                    && binding
                        .live_pane()
                        .is_some_and(|pane| !pane.private || caller.sees_private())
            })
            .ok_or(Failure::TicketUnknown)?;
        trace.kind = Some(binding.kind);
        trace.private = Some(binding.private);
        // It hands over no content, so it makes no copy of an entry.
        let admitted = self.admit_file(
            shared,
            || binding.lookup(),
            || self.admit(),
            Content::Read(Some(&binding.version)),
            trace,
        )?;
        self.check_version(&admitted.disk, &binding.version)?;
        self.tickets.renew(id, ticket, &binding)
    }

    pub(super) fn check_version(&self, disk: &OnDisk, version: &str) -> Result<(), Failure> {
        let facts = named_file::descriptor_facts(&disk.file).map_err(|_| Failure::Refused)?;
        let facts = if let Some(picture) = &disk.picture {
            super::prompt_picture::check_source(picture, facts)?;
            disk.facts
        } else {
            facts
        };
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

#[derive(Debug, PartialEq, Eq)]
pub(in crate::api) enum TicketReadError {
    NotFound,
    Busy,
}

impl From<Failure> for TicketReadError {
    fn from(failure: Failure) -> Self {
        match failure {
            // The entry could not be made in time: no helper, no memory, or the
            // making itself took too long. Its ticket still holds.
            Failure::Busy | Failure::Helper(helper::Refusal::Busy) | Failure::ArchiveTimeout => {
                Self::Busy
            }
            _ => Self::NotFound,
        }
    }
}

pub(in crate::api) struct TicketRead<'a> {
    state: &'a OpenState,
    external: bool,
    disk: OnDisk,
    /// The entry to read. No copy of it is held here, or a peer that takes its
    /// bytes slowly would keep the memory from every other entry.
    entry: Option<FoundEntry>,
    picture: Option<super::copies::EntryCopy>,
    size: u64,
    binding: Arc<Binding>,
    ticket: &'a str,
    trace: OpenFacts,
    _read: SemaphorePermit<'a>,
    response: Option<Arc<std::net::TcpStream>>,
}

pub(in crate::api) fn open_ticket<'a>(
    shared: &'a SharedNamedFiles,
    ticket: &'a str,
    peer: Option<SocketAddr>,
) -> Result<TicketRead<'a>, TicketReadError> {
    open_ticket_with_admission(shared, ticket, peer, || shared.access.wait_for_reader())
}

fn open_ticket_with_admission<'a>(
    shared: &'a SharedNamedFiles,
    ticket: &'a str,
    peer: Option<SocketAddr>,
    wait_for_reader: impl FnOnce() -> Result<SemaphorePermit<'a>, Failure>,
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
    let read = state
        .tickets
        .reads
        .try_acquire()
        .map_err(|_| TicketReadError::Busy)?;
    let mut trace = OpenFacts {
        kind: Some(binding.kind),
        private: Some(binding.private),
        ..OpenFacts::default()
    };
    let file = (|| {
        let mut slot = Some(wait_for_reader);
        state.tickets.check_live(ticket, &binding)?;
        state.with_admitted_file(
            shared,
            || binding.lookup(),
            || {
                let permit = slot
                    .take()
                    .map_or_else(|| state.wait_for_reader(), |wait| wait())?;
                state.tickets.check_live(ticket, &binding)?;
                Ok(permit)
            },
            Content::Read(Some(&binding.version)),
            &mut trace,
            |_, policy, opened, _, listed| {
                // Making a copy takes a while, and the ticket may be gone.
                state.tickets.check_live(ticket, &binding)?;
                let picture = match opened.content {
                    Body::Entry(copy) if opened.disk.picture.is_some() => Some(copy.into_inner()),
                    _ => None,
                };
                let external = picture.is_none() && !policy.in_area(&opened.disk.path);
                Ok((opened.disk, listed.entry, opened.size, picture, external))
            },
        )
    })();
    state.trace_made_copy(
        &binding.pane_id,
        &binding.file_id,
        &binding.credential,
        &mut trace,
    );
    match file {
        Ok((disk, entry, size, picture, external)) => Ok(TicketRead {
            external,
            picture,
            state,
            disk,
            entry,
            size,
            binding,
            ticket,
            trace,
            _read: read,
            response: None,
        }),
        Err(failure) => {
            state.trace_read_failure(&binding, failure, trace);
            Err(failure.into())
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
    /// A blocked HTTP write cannot reach the next slice's lifetime check.
    pub(in crate::api) fn bind_response(
        &mut self,
        stream: &std::net::TcpStream,
    ) -> Result<(), TicketReadError> {
        let pane = self.binding.live_pane().ok_or(TicketReadError::NotFound)?;
        if !pane.private {
            return Ok(());
        }
        let mut readers = pane
            .ticket_readers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if pane.is_retired() {
            return Err(TicketReadError::NotFound);
        }
        let socket = Arc::new(stream.try_clone().map_err(|_| TicketReadError::Busy)?);
        readers.retain(|r| r.strong_count() != 0);
        readers.push(Arc::downgrade(&socket));
        self.response = Some(socket);
        Ok(())
    }

    pub(in crate::api) fn size(&self) -> u64 {
        self.size
    }

    pub(in crate::api) fn media_type(&self) -> &str {
        media::http_type(self.binding.media_type)
    }

    pub(in crate::api) fn read_slice(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        let result = (|| {
            self.state.tickets.check_live(self.ticket, &self.binding)?;
            let content = self.content()?;
            let _external = self.state.external_slot(self.external)?;
            let _slot = self.state.wait_for_reader()?;
            self.state.tickets.check_live(self.ticket, &self.binding)?;
            let read = content.read_exact_at(bytes, offset);
            self.state
                .check_version(&self.disk, &self.binding.version)?;
            read.map_err(|_| Failure::Refused)
        })();
        result.map_err(|failure| {
            self.state
                .trace_read_failure(&self.binding, failure, std::mem::take(&mut self.trace));
            io::Error::other(failure.message())
        })
    }

    /// What the next slice is read from. For an entry that is the copy all
    /// reads share, which this keeps from being dropped as unread.
    fn content(&mut self) -> Result<Body, Failure> {
        if let Some(picture) = &self.picture {
            let listed = self.binding.lookup()?.ok_or(Failure::Unknown)?;
            let super::super::FileScope::PromptPicture(found) = listed.scope else {
                return Err(Failure::Unknown);
            };
            self.state
                .admit_picture(&found, Content::Read(Some(&self.binding.version)))?;
            return Ok(Body::Entry(io::Cursor::new(picture.clone())));
        }
        let Some(entry) = &self.entry else {
            return Ok(Body::File(self.disk.file.clone()));
        };
        // Each slice is a use of the id, so the pane keeps it while it plays.
        if let Some(pane) = self.binding.live_pane() {
            let mut ids = pane
                .entry_ids
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            ids.find(&self.binding.file_id);
        }
        let deadline = Instant::now() + helper::TIME_LIMIT;
        let copy = self
            .state
            .copy_of(&self.disk, entry, deadline, &mut self.trace);
        self.state.trace_made_copy(
            &self.binding.pane_id,
            &self.binding.file_id,
            &self.binding.credential,
            &mut self.trace,
        );
        Ok(Body::Entry(io::Cursor::new(copy?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registered_file(path: &std::path::Path) -> (Arc<PaneFiles>, String) {
        let pane = Arc::new(PaneFiles::default());
        let id = pane
            .ids
            .lock()
            .unwrap()
            .remember(
                Arc::new(super::super::super::ListedFile {
                    canonical: path.to_owned(),
                    spelling: path.to_owned(),
                }),
                path.file_name().unwrap().to_string_lossy().as_ref().into(),
                false,
                super::super::super::NamedAt::opened(),
            )
            .unwrap();
        (pane, id)
    }

    fn credential(dir: &std::path::Path) -> CredentialContext {
        CredentialContext::local_socket(crate::api::SharedCredentialRegistry::open(
            dir.join("credentials.json"),
        ))
    }

    fn ready_policy(shared: &SharedNamedFiles, dir: &std::path::Path) {
        assert!(shared
            .access
            .trace
            .set(super::super::Trace::new(dir, 64 * 1024))
            .is_ok());
        shared.start_policy_worker();
        shared.wait_for_reloaded_policy();
    }

    #[test]
    fn named_file_ticket_stops_when_a_retired_pane_table_is_still_held() {
        let (dir, path) = super::super::tests::fixture();
        let shared = SharedNamedFiles::default();
        ready_policy(&shared, &dir);
        let (pane, file_id) = registered_file(&path);
        let state = &shared.access;
        let binding = || Binding {
            private: false,
            pane_id: "pane".into(),
            pane: Arc::downgrade(&pane),
            file_id: file_id.clone(),
            version: state.version(named_file::inspect(&path).unwrap()).unwrap(),
            media_type: "audio/mpeg",
            kind: PaneFileKind::Audio,
            credential: credential(&dir),
            lookup_api: None,
        };
        let issued = state
            .tickets
            .issue("test", state.tickets.generation(), binding())
            .unwrap();
        let reply: serde_json::Value = serde_json::from_str(&issued).unwrap();
        let ticket = reply["result"]["ticket"].as_str().unwrap();
        let mut read = open_ticket(&shared, ticket, None).ok().unwrap();
        let mut byte = [0];
        read.read_slice(0, &mut byte).unwrap();
        assert_eq!(byte, *b"f");

        let pending_issue = binding();
        let outstanding_listing = Arc::clone(&pane);
        let mut app = crate::app::App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            tokio::sync::mpsc::unbounded_channel().1,
            crate::api::EventHub::default(),
        );
        app.retire_named_file_table_for_test(pane);
        assert_eq!(Arc::strong_count(&outstanding_listing), 1);
        let slice = read.read_slice(1, &mut byte);
        let renewal = state.renew_ticket(
            "renew",
            ticket,
            &PaneFileTicketParams {
                pane_id: "pane".into(),
                file_id,
                version: None,
                ticket: Some(ticket.into()),
            },
            &shared,
            &mut OpenFacts::default(),
            &crate::api::Caller::Desk,
        );
        let issue = state
            .tickets
            .issue("pending", state.tickets.generation(), pending_issue);
        assert!(slice.is_err(), "a retired pane still served the next byte");
        assert_eq!(renewal, Err(Failure::TicketUnknown));
        assert_eq!(issue, Err(Failure::Unknown));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prompt_picture_ticket_retries_with_room_and_rechecks_the_source() {
        use super::super::super::prompt_pictures::measure::published_picture;
        use super::super::content::READS;
        use crate::prompt_trail::tests::FixtureHome;
        let home = FixtureHome::new();
        let pane = Arc::default();
        let (found, offset, len) = published_picture(&home, &pane, false);
        let shared = SharedNamedFiles::default();
        shared.current().policy.publish(super::super::Policy::new(
            Some(home.path().to_owned()),
            [],
            &[],
            &[],
            [],
        ));
        let state = &shared.access;
        assert!(state
            .trace
            .set(super::super::Trace::new(home.path(), 64 * 1024))
            .is_ok());
        let version = state.version(found.facts).unwrap();
        let binding = Binding {
            private: false,
            pane_id: "p".into(),
            pane: Arc::downgrade(&pane),
            file_id: found.picture.id.to_string(),
            version: version.clone(),
            media_type: "image/png",
            kind: PaneFileKind::Image,
            credential: credential(home.path()),
            lookup_api: None,
        };
        let reply = state
            .tickets
            .issue("test", state.tickets.generation(), binding)
            .unwrap();
        let issued: serde_json::Value = serde_json::from_str(&reply).unwrap();
        let ticket = issued["result"]["ticket"].as_str().unwrap();
        let pressure = state.copies.room(Instant::now())(64 * 1024 * 1024).unwrap();
        assert!(matches!(
            open_ticket(&shared, ticket, None),
            Err(TicketReadError::Busy)
        ));
        drop(pressure);
        READS.take();
        let mut read = open_ticket(&shared, ticket, None).unwrap();
        let mut bytes = [0; 4];
        read.read_slice(0, &mut bytes).unwrap();
        assert_eq!(bytes, *b"\x89PNG");
        state
            .with_file(
                &shared,
                || Ok(pane.lookup_for_open(&found.picture.id)),
                Some(&version),
                &mut OpenFacts::default(),
                |_, _, opened, _, _| {
                    opened.content.read_exact_at(&mut bytes, 12).unwrap();
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(bytes, *b"IHDR");
        assert_eq!(
            READS
                .take()
                .into_iter()
                .filter(|(at, _)| *at == offset)
                .collect::<Vec<_>>(),
            [(offset, len)]
        );
        std::fs::rename(found.path.as_path(), home.path().join("old.jsonl")).unwrap();
        std::fs::write(found.path.as_path(), vec![0; 8192]).unwrap();
        assert!(read.read_slice(0, &mut bytes).is_err());
    }

    #[test]
    fn prompt_picture_copy_pressure_keeps_a_ticket_retryable() {
        assert_eq!(TicketReadError::from(Failure::Busy), TicketReadError::Busy);
        assert_eq!(
            TicketReadError::from(Failure::Gone),
            TicketReadError::NotFound
        );
    }

    #[test]
    fn a_ticket_that_waited_too_long_for_its_entry_still_holds() {
        for (refusal, answer) in [
            (helper::Refusal::Busy, TicketReadError::Busy),
            (helper::Refusal::Timeout, TicketReadError::Busy),
            (helper::Refusal::TooLarge, TicketReadError::NotFound),
            (helper::Refusal::Unavailable, TicketReadError::NotFound),
        ] {
            let failure = Failure::reading_archive(refusal);
            assert_eq!(TicketReadError::from(failure), answer);
        }
    }

    #[test]
    fn named_file_issue_crossing_disable_cannot_publish_a_ticket() {
        use crate::api::schema::Method;
        use std::sync::atomic::AtomicBool;

        let (dir, path) = super::super::tests::fixture();
        std::fs::write(&path, b"RIFF\x0c\0\0\0WAVEdata\0\0\0\0").unwrap();
        let shared = SharedNamedFiles::default();
        let listening = Arc::new(AtomicBool::new(true));
        shared.register_ticket_listener(&listening);
        ready_policy(&shared, &dir);
        let (pane, id) = registered_file(&path);
        let (api_tx, mut app) = crate::api::request_channel();
        let params = PaneFileTicketParams {
            pane_id: "pane".into(),
            file_id: id.clone(),
            ticket: None,
            version: Some(
                shared
                    .access
                    .version(named_file::inspect(&path).unwrap())
                    .unwrap(),
            ),
        };
        let credential = credential(&dir);
        std::thread::scope(|scope| {
            let shared = &shared;
            let issuing = scope
                .spawn(move || handle_ticket("test".into(), params, &api_tx, shared, &credential));
            let received = app.blocking_recv().unwrap();
            let Method::InternalNamedFile { found, .. } = received.request.method else {
                panic!("expected a pending file lookup");
            };
            shared.apply_reloaded_config(&crate::config::NamedFilesConfig {
                enabled: false,
                ..Default::default()
            });
            shared.apply_reloaded_config(&crate::config::NamedFilesConfig::default());
            shared.wait_for_reloaded_policy();
            found.set((false, pane.lookup_for_open(&id))).unwrap();
            received
                .respond_to
                .send(encode_result("", ResponseResult::Ok {}).unwrap())
                .unwrap();
            let reply: serde_json::Value = serde_json::from_str(&issuing.join().unwrap()).unwrap();
            assert_eq!(reply["error"]["code"], "named_files_off", "{reply}");
        });
        assert!(shared
            .access
            .tickets
            .registry
            .lock()
            .unwrap()
            .entries
            .is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn named_file_read_admission_revalidates_the_binding_after_waiting() {
        let (dir, path) = super::super::tests::fixture();
        let shared = SharedNamedFiles::default();
        ready_policy(&shared, &dir);
        let (pane, id) = registered_file(&path);
        let state = &shared.access;
        let binding = Binding {
            private: false,
            pane_id: "pane".into(),
            pane: Arc::downgrade(&pane),
            file_id: id,
            version: state.version(named_file::inspect(&path).unwrap()).unwrap(),
            media_type: "audio/mpeg",
            kind: PaneFileKind::Audio,
            credential: credential(&dir),
            lookup_api: None,
        };
        let reply = state
            .tickets
            .issue("test", state.tickets.generation(), binding)
            .unwrap();
        let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
        let ticket = reply["result"]["ticket"].as_str().unwrap();
        assert!(open_ticket(&shared, ticket, None).is_ok());
        let response = open_ticket_with_admission(&shared, ticket, None, || {
            state.tickets.registry.lock().unwrap().entries.clear();
            state.admit()
        });
        assert!(matches!(response, Err(TicketReadError::NotFound)));
        assert_eq!(state.tickets.reads.available_permits(), MAX_HTTP_READS);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(debug_assertions)]
    #[test]
    fn named_file_ticket_expires_when_the_suspend_clock_advances_alone() {
        let (dir, _) = super::super::tests::fixture();
        let clock = dir.join("clock");
        std::fs::write(&clock, "1000").unwrap();
        let tickets = Tickets {
            test_clock: Some(clock.clone()),
            ..Tickets::default()
        };
        let pane = Arc::new(PaneFiles::default());
        let reply = tickets
            .issue(
                "test",
                tickets.generation(),
                Binding {
                    private: false,
                    pane_id: "pane".into(),
                    pane: Arc::downgrade(&pane),
                    file_id: "file".into(),
                    version: "version".into(),
                    media_type: "audio/mpeg",
                    kind: PaneFileKind::Audio,
                    credential: CredentialContext::local_socket(
                        crate::api::SharedCredentialRegistry::open(dir.join("credentials.json")),
                    ),
                    lookup_api: None,
                },
            )
            .unwrap();
        let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
        let ticket = reply["result"]["ticket"].as_str().unwrap();
        assert_eq!(reply["result"]["expires_ms"], 601000);
        assert!(tickets.get(ticket).is_some());
        // Only the suspend-inclusive tick moved. The reported wall clock
        // and the real process's elapsed awake time cannot expire the ticket.
        std::fs::write(&clock, "1000 601000").unwrap();
        assert!(tickets.get(ticket).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
