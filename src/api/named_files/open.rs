//! Connection-thread access to files already listed by the server.

pub(crate) mod archive;
mod bytes;
mod chunk;
mod content;
mod copies;
mod entries;
mod head;
mod image;
mod info;
mod media;
mod model;
mod prompt_picture;
mod raster;
mod svg;
mod text;
mod ticket;
mod trace;

pub(in crate::api) use bytes::handle_bytes;
pub(super) use bytes::READ_BYTES;
pub(in crate::api) use chunk::handle_chunk;
pub(super) use copies::MAX_ENTRY_BYTES;
pub(in crate::api) use entries::{handle_entries, is_entry, unsupported_entry};
pub(super) use entries::{EntryIds, FoundEntry, MAX_DEPTH};
pub(in crate::api) use info::handle_info;
pub(crate) use media::sniff_media_format;
pub(in crate::api) use ticket::{
    handle_ticket, handle_ticket_drop, open_ticket, TicketRead, TicketReadError, TICKET_TTL_MS,
};

use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use sha2::{Digest as _, Sha256};
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::api::credentials::CredentialContext;
use crate::api::schema::{
    Method, PaneFileArchive, PaneFileArchiveFormat, PaneFileImage, PaneFileInfo, PaneFileKind,
    PaneFileListing, PaneFileOpenParams, PaneFileOriginal, PaneFilePlace, PaneFileSingle,
    PaneFileStatParams, PaneFileText, PanePictureMediaType, Request, ResponseResult,
    SuccessResponse,
};
use crate::api::server::{
    dispatch_to_app_with_timeout, error_response_json, MAX_INITIAL_REQUEST_BYTES,
};
use crate::api::ApiRequestSender;
use crate::file_info::{
    compressed::{is_single, Compressed},
    helper,
    package::has_manifest,
};
use crate::platform::named_file::{self, Facts};

use super::policy::{content_allows, JudgedFile, Policy, Refusal};
use super::policy_cache::PolicySnapshot;
use super::{FileLookup, Listing, SharedNamedFiles};
use content::{Body, OnDisk, OpenedFile, Revision};
pub(crate) use trace::LookupAudit;
use trace::{OpenFacts, Trace};

pub(super) const MAX_BYTES: u64 = crate::api::attachment::MAX_UPLOAD_BYTES;
pub(in crate::api) const CHUNK_BYTES: usize = crate::api::attachment::MAX_ATTACHMENT_BYTES;
const FILE_READS: usize = 4;
const SNIFF_BYTES: usize = crate::file_info::HEAD_BYTES;

pub(super) struct OpenState {
    pub(super) max_bytes: u64,
    readers: Semaphore,
    external_readers: Semaphore,
    version_key: OnceLock<Option<[u8; 32]>>,
    text_windows: text::Cache,
    trace: OnceLock<Trace>,
    tickets: ticket::Tickets,
    infos: info::Cache,
    copies: copies::Copies,
    #[cfg(test)]
    picture_renders: std::sync::atomic::AtomicUsize,
}

impl Default for OpenState {
    fn default() -> Self {
        #[cfg(debug_assertions)]
        let max_bytes = std::env::var("HERDR_TEST_NAMED_FILE_MAX_BYTES")
            .ok()
            .and_then(|limit| limit.parse::<u64>().ok())
            .filter(|limit| (1..=MAX_BYTES).contains(limit))
            .unwrap_or(MAX_BYTES);
        #[cfg(not(debug_assertions))]
        let max_bytes = MAX_BYTES;
        Self {
            max_bytes,
            readers: Semaphore::new(FILE_READS),
            external_readers: Semaphore::new(FILE_READS - 1),
            version_key: OnceLock::new(),
            text_windows: text::Cache::default(),
            trace: OnceLock::new(),
            tickets: ticket::Tickets::default(),
            infos: info::Cache::default(),
            copies: copies::Copies::default(),
            #[cfg(test)]
            picture_renders: Default::default(),
        }
    }
}

/// Whether a request may hand over any of a file's content. One that may has
/// the content judged first, where the secret rules ask for it.
#[derive(Clone, Copy)]
enum Content<'a> {
    /// At the version the request names, if it names one.
    Read(Option<&'a str>),
    Unread,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Failure {
    Off,
    Unknown,
    Gone,
    Refused,
    Busy,
    Changed,
    TooLarge,
    BadOffset,
    BadLinkWindow,
    BadTicketParams,
    TicketRefused,
    TicketUnknown,
    InfoUnavailable,
    EntryRead,
    EntryUnknown,
    EntryRefused,
    EntryTooLarge,
    EntryTooDeep,
    IsAFolder,
    NotAFolder,
    ArchiveTooLarge,
    /// As too large to a client, but it may be read in time at the next try.
    ArchiveTimeout,
    ArchiveMalformed,
    Helper(helper::Refusal),
}

impl Failure {
    /// What a helper's refusal says when it was reading an archive.
    fn reading_archive(refusal: helper::Refusal) -> Self {
        use helper::Refusal::*;

        match refusal {
            Timeout => Self::ArchiveTimeout,
            TooLarge => Self::ArchiveTooLarge,
            Malformed | Crashed => Self::ArchiveMalformed,
            EntryTooLarge => Self::EntryTooLarge,
            Busy | Encrypted | Unavailable => Self::Helper(refusal),
        }
    }

    pub(super) fn code(self) -> &'static str {
        match self {
            Self::Off => "named_files_off",
            Self::Unknown => "file_unknown",
            Self::Gone => "file_gone",
            Self::Refused => "file_refused",
            Self::Busy => "file_busy",
            Self::Changed => "file_changed",
            Self::TooLarge => "file_too_large",
            Self::BadOffset => "invalid_params",
            Self::BadLinkWindow => "invalid_params",
            Self::BadTicketParams => "invalid_params",
            Self::TicketRefused => "ticket_refused",
            Self::TicketUnknown => "ticket_unknown",
            Self::InfoUnavailable => "info_unavailable",
            Self::EntryRead | Self::IsAFolder | Self::NotAFolder => "invalid_params",
            Self::EntryUnknown => "entry_unknown",
            Self::EntryRefused => "entry_refused",
            Self::EntryTooLarge => helper::Refusal::EntryTooLarge.code(),
            Self::EntryTooDeep => "entry_too_deep",
            Self::ArchiveTooLarge | Self::ArchiveTimeout => "archive_too_large",
            Self::ArchiveMalformed => "archive_malformed",
            Self::Helper(refusal) => refusal.code(),
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Off => "named files are disabled",
            Self::Unknown => "the file id is unknown for this pane",
            Self::Gone => "the file is no longer there",
            Self::Refused => "the server does not hand over that file",
            Self::Busy => "the server is at its limit of file reads",
            Self::Changed => "the file version has changed",
            Self::TooLarge => "the file exceeds the export ceiling",
            Self::BadOffset => "offset must be a chunk boundary or the end of the file",
            Self::BadLinkWindow => "provide the byte range of one text preview window",
            Self::BadTicketParams => "provide exactly one of version and ticket",
            Self::TicketRefused => "the file kind does not support tickets",
            Self::TicketUnknown => "the file ticket is unknown or expired",
            Self::InfoUnavailable => "no format reader takes this file",
            Self::EntryRead => "this method does not read an archive entry",
            Self::EntryUnknown => "the entry id is unknown for this archive",
            Self::EntryRefused => "the server does not hand over that entry",
            Self::EntryTooLarge => helper::Refusal::EntryTooLarge.message(),
            Self::EntryTooDeep => "the archive sits inside too many others",
            Self::IsAFolder => "a folder's id is good as dir alone",
            Self::NotAFolder => "dir must be the id of a folder",
            Self::ArchiveTooLarge | Self::ArchiveTimeout => {
                "the archive could not be read within the server's limits"
            }
            Self::ArchiveMalformed => "the file does not read as an archive",
            Self::Helper(refusal) => refusal.message(),
        }
    }

    pub(super) fn response(self, id: String) -> String {
        error_response_json(id, self.code(), self.message().into())
    }
}

pub(in crate::api) fn handle_open(
    id: String,
    params: PaneFileOpenParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
    credential: &CredentialContext,
) -> String {
    if !params.file_id.starts_with("pp_")
        && params.place == Some(PaneFilePlace::ConflictingSelectors)
    {
        return error_response_json(
            id,
            "invalid_params",
            "a place object must have exactly one of line, from_byte, and before_byte".into(),
        );
    }
    let deadline = Instant::now() + Duration::from_millis(240);
    let state = &shared.access;
    let mut facts = OpenFacts::default();
    let listed = lookup(api_tx, &params.pane_id, &params.file_id, &mut facts);
    let response = if !shared.enabled() {
        Err(Failure::Off)
    } else if params.file_id.starts_with("pp_") {
        prompt_picture::open_before(deadline, &id, &params, shared, listed, &mut facts)
    } else {
        state.open(&id, &params, shared, || listed, &mut facts)
    };
    state.trace_made_copy(&params.pane_id, &params.file_id, credential, &mut facts);
    let outcome = response
        .as_ref()
        .err()
        .map_or("ok", |failure| failure.code());
    state.trace.get_or_init(Trace::for_server).open(
        &params.pane_id,
        &params.file_id,
        outcome,
        credential,
        facts,
    );
    match response {
        Ok(response) => response,
        Err(failure) => error_response_json(id, failure.code(), failure.message().into()),
    }
}

fn lookup(
    api_tx: &ApiRequestSender,
    pane_id: &str,
    file_id: &str,
    facts: &mut OpenFacts,
) -> Result<Option<FileLookup>, Failure> {
    let audit = LookupAudit::default();
    facts.pending = Some(audit.clone());
    if super::links::is_link(file_id) {
        return super::changes::lookup_link_source(
            pane_id,
            file_id,
            api_tx,
            &mut facts.private,
            Some(audit),
        );
    }
    let found = Arc::new(OnceLock::new());
    let response = dispatch_to_app_with_timeout(
        Request {
            id: String::new(),
            method: Method::InternalNamedFile {
                pane_id: pane_id.into(),
                file_id: file_id.into(),
                found: found.clone(),
                audit,
            },
        },
        api_tx,
        Some(if file_id.starts_with("pp_") {
            Duration::from_millis(200)
        } else {
            Duration::from_secs(2)
        }),
    );
    // An unset record is a miss only after the app acknowledges the lookup.
    match serde_json::from_str::<SuccessResponse>(&response) {
        Ok(SuccessResponse {
            result: ResponseResult::Ok {},
            ..
        }) => {}
        _ => return Err(Failure::Busy),
    }
    let (is_private, found) = found.get().cloned().ok_or(Failure::Busy)?;
    facts.private = Some(is_private);
    if !is_entry(file_id) {
        return Ok(found);
    }
    let found = found.ok_or(Failure::EntryUnknown)?;
    let archive = found.entry.as_ref().map(|entry| entry.key.file_id());
    match archive.filter(|id| super::links::is_link(id)) {
        // An archive a file link led to is judged by where the pane is now.
        Some(link) => Ok(super::changes::lookup_link_source(
            pane_id, link, api_tx, &mut None, None,
        )?
        .filter(|link| link.pane.ptr_eq(&found.pane))
        .map(|link| FileLookup {
            entry: found.entry.clone(),
            ..link
        })),
        None => Ok(Some(found)),
    }
}

pub(in crate::api) fn handle_stat(
    id: String,
    params: PaneFileStatParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
    credential: &CredentialContext,
) -> String {
    let state = &shared.access;
    let mut trace = OpenFacts::default();
    let listed = lookup(api_tx, &params.pane_id, &params.file_id, &mut trace);
    let admitted = state.admit_file(
        shared,
        || listed,
        || state.admit(),
        Content::Unread,
        &mut trace,
    );
    let reply = admitted.and_then(|file| {
        let facts = file.disk.facts;
        let (size, modified_ms) = match &file.listed.entry {
            // What the archive says. Its copy is neither made nor kept for this.
            Some(entry) => {
                // Only a single compressed file may be of a size nobody knows.
                if entry.size.is_none() && !is_single(entry.key.container()) {
                    return Err(Failure::EntryTooLarge);
                }
                (entry.size, entry.modified_ms.unwrap_or(facts.modified_ms))
            }
            None => (Some(facts.size), facts.modified_ms),
        };
        encode_result(
            &id,
            ResponseResult::PaneFileStat {
                version: state.version(facts)?,
                size,
                modified_ms,
            },
        )
    });
    match reply {
        Ok(response) => response,
        Err(failure) => {
            state.trace.get_or_init(Trace::for_server).open(
                &params.pane_id,
                &params.file_id,
                failure.code(),
                credential,
                trace,
            );
            error_response_json(id, failure.code(), failure.message().into())
        }
    }
}

impl FileLookup {
    pub(super) fn listing(&self, base: &Arc<Listing>) -> Result<(Arc<Listing>, bool), Failure> {
        if matches!(self.scope, super::FileScope::PromptPicture(_)) {
            return Ok((base.clone(), false));
        }
        let snapshot = base.policy.get().ok_or(Failure::Busy)?;
        let external = !snapshot.policy.file_in_area(&self.file);
        let listing = match &self.context {
            Some(context) if external => {
                context.external_file_listing(base).ok_or(Failure::Busy)?
            }
            Some(context) => context.listing(base),
            None => base.clone(),
        };
        Ok((listing, external))
    }
}

impl OpenState {
    pub(super) fn read_links_window(
        &self,
        params: &crate::api::schema::PaneFileLinksParams,
        source: FileLookup,
        shared: &SharedNamedFiles,
        snapshot: &super::policy_cache::PolicySnapshot,
        len: usize,
    ) -> Result<super::links::Window, Failure> {
        self.with_file(
            shared,
            || Ok(Some(source)),
            Some(&params.version),
            &mut OpenFacts::default(),
            |path, policy, mut opened, _, _| {
                if policy != &snapshot.policy {
                    return Err(Failure::Refused);
                }
                if params.end_byte > opened.size {
                    return Err(Failure::BadLinkWindow);
                }
                let prefix = opened.sniff_prefix()?;
                if !matches!(sniff(&prefix, opened.size), Sniffed::Text) {
                    return Err(Failure::BadLinkWindow);
                }
                let bytes = text::read_at(&mut opened.content, params.start_byte, len);
                self.check_version(&opened.disk, &params.version)?;
                let bytes = bytes.map_err(|_| Failure::Refused)?;
                if bytes.contains(&0) {
                    return Err(Failure::BadLinkWindow);
                }
                let content = String::from_utf8(bytes).map_err(|_| Failure::BadLinkWindow)?;
                Ok(super::links::Window {
                    path: path.to_owned(),
                    content,
                    markdown: text_media_type(path) == "text/markdown",
                })
            },
        )
    }

    pub(super) fn working_version(&self, policy: &Policy, path: &Path) -> Option<String> {
        let judged = policy.judge_open(path).ok()?;
        self.version(judged.facts).ok()
    }

    fn external_slot(&self, external: bool) -> Result<Option<SemaphorePermit<'_>>, Failure> {
        external
            .then(|| {
                self.external_readers
                    .try_acquire()
                    .map_err(|_| Failure::Busy)
            })
            .transpose()
    }

    fn admit(&self) -> Result<SemaphorePermit<'_>, Failure> {
        self.readers.try_acquire().map_err(|_| Failure::Busy)
    }

    fn open(
        &self,
        id: &str,
        params: &PaneFileOpenParams,
        shared: &SharedNamedFiles,
        lookup: impl FnOnce() -> Result<Option<FileLookup>, Failure>,
        trace: &mut OpenFacts,
    ) -> Result<String, Failure> {
        let (response, folder, listing, pane) = self.with_file(
            shared,
            lookup,
            None,
            trace,
            |path, policy, opened, trace, listed| {
                let (listing, _) = listed.listing(&shared.current())?;
                let mut file = self.file_info(path, policy, &opened)?;
                if let Some(picture) = &opened.disk.picture {
                    file.path.clear();
                    file.prompt_picture = Some(Box::new(picture.group.clone()));
                    let response =
                        self.preview(id, params, path, policy, opened, trace, file, &listed)?;
                    return Ok((response, None, listing, listed.pane));
                }
                let disk = &opened.disk.path;
                file.checkout = listing
                    .policy
                    .get()
                    .and_then(|snapshot| {
                        listed
                            .pane
                            .upgrade()?
                            .tree
                            .file_checkout(snapshot.generation, disk)
                    })
                    .map(|mut checkout| {
                        if let Some(entry) = &opened.entry {
                            checkout.path = checkout.path.map(|path| entry.behind(path));
                        }
                        Box::new(checkout)
                    });
                let folder = disk.parent().map(Path::to_path_buf);
                let response =
                    self.preview(id, params, path, policy, opened, trace, file, &listed)?;
                Ok((response, folder, listing, listed.pane))
            },
        )?;
        let issue_base = if cfg!(unix) {
            folder.and_then(|folder| {
                let pane = pane.upgrade()?;
                super::changes::wait_for_issue_base(shared, &listing, &pane, &folder)
            })
        } else {
            None
        };
        Ok(add_issue_base(response, issue_base))
    }

    fn with_file<T>(
        &self,
        shared: &SharedNamedFiles,
        lookup: impl FnOnce() -> Result<Option<FileLookup>, Failure>,
        version: Option<&str>,
        trace: &mut OpenFacts,
        read: impl FnOnce(&Path, &Policy, OpenedFile, &mut OpenFacts, FileLookup) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        self.with_admitted_file(
            shared,
            lookup,
            || self.admit(),
            Content::Read(version),
            trace,
            read,
        )
    }

    /// Hand a judged file to `read`, with an entry's bytes in memory when the
    /// id names one. `admit` is asked again after those were made, as making
    /// them holds none of the file reads.
    fn with_admitted_file<'a, T>(
        &'a self,
        shared: &SharedNamedFiles,
        lookup: impl FnOnce() -> Result<Option<FileLookup>, Failure>,
        mut admit: impl FnMut() -> Result<SemaphorePermit<'a>, Failure>,
        content: Content<'_>,
        trace: &mut OpenFacts,
        read: impl FnOnce(&Path, &Policy, OpenedFile, &mut OpenFacts, FileLookup) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        // The methods that run a helper of their own count from here too.
        let deadline = Instant::now() + helper::TIME_LIMIT;
        let AdmittedFile {
            mut permit,
            external: _external,
            snapshot,
            disk,
            listed,
        } = self.admit_file(shared, lookup, &mut admit, content, trace)?;
        if let Some(picture) = &disk.picture {
            let (path, copy) = self.read_picture(&disk, picture, content)?;
            let opened = OpenedFile {
                content: Body::Entry(Cursor::new(copy)),
                entry: None,
                size: disk.facts.size,
                modified_ms: disk.facts.modified_ms,
                disk,
            };
            return read(&path, &snapshot.policy, opened, trace, listed);
        }
        let Some(found) = &listed.entry else {
            let path = disk.path.clone();
            let opened = OpenedFile {
                entry: None,
                content: Body::File(disk.file.clone()),
                size: disk.facts.size,
                modified_ms: disk.facts.modified_ms,
                disk,
            };
            return read(&path, &snapshot.policy, opened, trace, listed);
        };
        drop(permit);
        let copy = self.copy_of(&disk, found, deadline, trace)?;
        permit = admit()?;
        let size = copy.as_ref().len() as u64;
        trace.size = Some(size);
        if found.size != Some(size) {
            if let Some(pane) = listed.pane.upgrade() {
                let mut ids = pane
                    .entry_ids
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                ids.resize(&found.key, size);
            }
        }
        let opened = OpenedFile {
            entry: Some(found.key.clone()),
            content: Body::Entry(Cursor::new(copy)),
            size,
            modified_ms: found.modified_ms.unwrap_or(disk.facts.modified_ms),
            disk,
        };
        let result = read(
            &found.key.path(),
            &snapshot.policy,
            opened,
            trace,
            listed.clone(),
        );
        drop(permit);
        result
    }

    /// Judge the file an id names and open it. For an archive's entry that is
    /// the file on disk, and the entry is judged in it.
    fn admit_file<'a>(
        &'a self,
        shared: &SharedNamedFiles,
        lookup: impl FnOnce() -> Result<Option<FileLookup>, Failure>,
        admit: impl FnOnce() -> Result<SemaphorePermit<'a>, Failure>,
        content: Content<'_>,
        trace: &mut OpenFacts,
    ) -> Result<AdmittedFile<'a>, Failure> {
        if !shared.enabled() {
            return Err(Failure::Off);
        }
        let listed = lookup()?.ok_or(Failure::Unknown)?;
        trace.archive_id = listed
            .entry
            .as_ref()
            .map(|entry| entry.key.file_id().to_owned());
        let current = shared.current();
        if !current.config.enabled {
            return Err(Failure::Off);
        }
        let deadline = Instant::now() + super::reach::FILE_HOLD;
        let (current, external) = listed.listing(&current)?;
        let snapshot = current.policy.get();
        // Resolve the pane before spending a file slot on a sleeping mount.
        let external = self.external_slot(external)?;
        let permit = admit()?;
        let latest = shared.current();
        if !latest.config.enabled {
            return Err(Failure::Off);
        }
        if !current.current_under(&latest) {
            return Err(Failure::Refused);
        }
        let snapshot = snapshot.ok_or(Failure::Refused)?;
        let policy = &snapshot.policy;
        if let super::FileScope::PromptPicture(picture) = &listed.scope {
            let disk = self.admit_picture(picture, content)?;
            trace.size = Some(disk.facts.size);
            return Ok(AdmittedFile {
                permit,
                external,
                snapshot,
                disk,
                listed,
            });
        }
        let judged = if listed.scope == super::FileScope::Link {
            let pane = listed
                .pane
                .upgrade()
                .filter(|pane| !pane.is_retired())
                .ok_or(Failure::Unknown)?;
            let context = listed.context.as_ref().ok_or(Failure::Unknown)?;
            let checks = super::changes::repository::Checks::until(deadline);
            let link = super::changes::reached_link(&pane, context, &listed.file.canonical, policy);
            if checks.incomplete() {
                return Err(Failure::Busy);
            }
            link.ok_or(Failure::Refused)?;
            super::links::judge_file(&listed.file, policy)?
        } else {
            Self::judge_file(&listed, policy, trace)?
        };
        trace.path = Some(judged.canonical.clone());
        trace.size = Some(judged.facts.size);
        let disk = open_judged(&judged)?;
        trace.size = Some(disk.facts.size);
        if matches!(content, Content::Read(_))
            && !content_allows(&listed.file.spelling, &judged.canonical, &disk.file)
                .map_err(|_| Failure::Refused)?
        {
            return Err(Failure::Refused);
        }
        if let Some(entry) = &listed.entry {
            trace.size = entry.size;
        }
        // A stale request learns that before anything else about an entry, and
        // before a copy is made for it.
        let version = self.version(disk.facts)?;
        let of_id = listed.entry.as_ref().map(|entry| entry.key.version());
        let of_request = match content {
            Content::Read(version) => version,
            Content::Unread => None,
        };
        if [of_id, of_request]
            .iter()
            .flatten()
            .any(|named| *named != version)
        {
            return Err(Failure::Changed);
        }
        if let Some(entry) = &listed.entry {
            entry.key.judge(policy)?;
        }
        Ok(AdmittedFile {
            permit,
            external,
            snapshot,
            disk,
            listed,
        })
    }

    fn judge_file(
        listed: &FileLookup,
        policy: &Policy,
        trace: &mut OpenFacts,
    ) -> Result<JudgedFile, Failure> {
        if let super::FileScope::Flat(folder) = &listed.scope {
            if !super::changes::flat_file_allowed(
                policy,
                folder,
                listed.context.as_ref(),
                &listed.file,
            ) {
                return Err(Failure::Refused);
            }
        }
        let wrong_place = |path: &Path| {
            listed.scope == super::FileScope::WrittenOutside && path != listed.file.canonical
        };
        let judgment = match listed.scope {
            super::FileScope::Named => policy.judge_named_open(&listed.file.spelling),
            super::FileScope::WrittenOutside => policy.judge_open(&listed.file.spelling),
            _ => {
                if !policy.allows_file_alias(&listed.file) {
                    return Err(Failure::Refused);
                }
                policy.judge_open_exact(&listed.file.canonical)
            }
        };
        match judgment {
            Ok(judged) if wrong_place(&judged.canonical) => Err(Failure::Unknown),
            Ok(judged) => Ok(judged),
            Err(rejected) => {
                if rejected.canonical.as_deref().is_some_and(wrong_place) {
                    return Err(Failure::Unknown);
                }
                trace.path = rejected.canonical;
                Err(match rejected.reason {
                    Refusal::Gone => Failure::Gone,
                    Refusal::Refused => Failure::Refused,
                })
            }
        }
    }

    fn preview(
        &self,
        id: &str,
        params: &PaneFileOpenParams,
        path: &Path,
        policy: &Policy,
        mut opened: OpenedFile,
        trace: &mut OpenFacts,
        mut file: PaneFileInfo,
        listed: &FileLookup,
    ) -> Result<String, Failure> {
        let prefix = opened.sniff_prefix()?;

        let level_two = params.preview == Some(2);
        let kind = if opened.disk.picture.is_some() {
            media::sniff_level_two(&prefix, path, &opened)
        } else if params.accepts("info") || params.accepts("entries") {
            media::sniff_accepted(&prefix, path, &opened)
        } else if level_two {
            media::sniff_level_two(&prefix, path, &opened)
        } else {
            sniff(&prefix, file.size)
        };
        let accepts_model = params.accepts("model");
        let binary_model = accepts_model
            .then(|| model::binary(path, &prefix, file.size, &mut opened.content))
            .flatten();
        let kind = match (kind, binary_model) {
            (Sniffed::Text, _) => Sniffed::Text,
            (_, Some(media_type)) => Sniffed::Container(PaneFileKind::Model, media_type),
            (kind, None) => kind,
        };
        let listing = params.accepts("entries").then_some(PaneFileListing::Open);
        let kind = if listing.is_some() {
            kind.with_packages(path, &prefix, &opened)
        } else {
            kind
        };
        if params.accepts("info") {
            // A package is one only with the entry its info is read from.
            let format = kind.format(path, &prefix, opened.size).filter(|format| {
                has_manifest(format, &mut opened.content, opened.size) == Some(true)
            });
            if let Some(format) = format {
                file.format = Some(format.name.into());
                file.info_first = format.info_first && matches!(kind, Sniffed::Text);
            }
        }
        let kind = match kind {
            // Listed only for a client that lists.
            Sniffed::Listed(..) if listing.is_none() => Sniffed::Other("application/octet-stream"),
            kind => kind,
        };
        // No listing is promised for an archive that has none this deep.
        let entry = opened.entry.as_ref();
        let too_deep = entry.is_some_and(|entry| entry.as_archive().too_deep());
        match kind {
            Sniffed::Image(format) => {
                trace.kind = Some(PaneFileKind::Image);
                return image::preview(
                    id,
                    file,
                    opened.content,
                    &prefix,
                    format,
                    params.width_px,
                    self.max_bytes,
                );
            }
            Sniffed::Archive(format) => {
                let (reply, kind) =
                    archive::preview(id, file, opened.content, &prefix, format, listing)?;
                trace.kind = Some(kind);
                if kind == PaneFileKind::Archive && listing.is_some() && too_deep {
                    return Err(Failure::EntryTooDeep);
                }
                return Ok(reply);
            }
            Sniffed::Listed(_, media_type) => {
                file.kind = PaneFileKind::Archive;
                file.media_type = media_type.into();
                trace.kind = Some(file.kind);
                if too_deep {
                    return Err(Failure::EntryTooDeep);
                }
                let details = Details {
                    listing: Some(PaneFileListing::Names),
                    ..Details::default()
                };
                return encode_with(id, file, None, None, details);
            }
            Sniffed::Compressed(compressed) => {
                file.kind = PaneFileKind::Archive;
                file.media_type = compressed.packing.media_type.into();
                trace.kind = Some(file.kind);
                let details = if compressed.tar {
                    if too_deep {
                        return Err(Failure::EntryTooDeep);
                    }
                    Details {
                        listing,
                        ..Details::default()
                    }
                } else {
                    let archive = entries::ArchiveKey::of(&opened, &params.file_id, &file.version);
                    let pane = listed.pane.upgrade().ok_or(Failure::Unknown)?;
                    let single = entries::single(&pane, policy, archive, &compressed)?;
                    Details {
                        listing: listing.filter(|_| single.is_none()),
                        single,
                        ..Details::default()
                    }
                };
                return encode_with(id, file, None, None, details);
            }
            Sniffed::Raster(format) => {
                file.media_type = format.media_type().into();
                if let Some(budget) = picture_budget(id, &file, None) {
                    if let Some(image) = raster::preview(
                        opened.content,
                        file.size,
                        self.max_bytes,
                        format,
                        params.width_px.unwrap_or(1024),
                        budget,
                    )? {
                        file.kind = PaneFileKind::Image;
                        trace.kind = Some(file.kind);
                        return encode(id, file, None, Some(image));
                    }
                }
            }
            Sniffed::Other(media_type) => file.media_type = media_type.into(),
            Sniffed::Container(kind, media_type) => {
                file.kind = kind;
                file.media_type = media_type.into();
            }
            Sniffed::Text => {
                let head_b64 = level_two.then(|| head::encode(&prefix));
                if accepts_model {
                    file.model = model::text(path, &prefix, file.size).map(str::to_owned);
                }
                let mut preview = TextPreview::read(
                    id,
                    path,
                    file,
                    &mut opened,
                    prefix,
                    params.place,
                    &self.text_windows,
                )?;
                // Bytes past the sniffed ones can still turn out not to be text.
                if let (TextPreview::Window(file, None), Some(media_type)) =
                    (&mut preview, binary_model)
                {
                    file.kind = PaneFileKind::Model;
                    file.media_type = media_type.into();
                }
                trace.kind = Some(preview.kind());
                return preview.encode(id, head_b64);
            }
        }
        trace.kind = Some(file.kind);
        let head_b64 =
            (level_two && file.kind == PaneFileKind::Other).then(|| head::encode(&prefix));
        encode_with(
            id,
            file,
            None,
            None,
            Details {
                head_b64,
                ..Details::default()
            },
        )
    }

    fn file_info(
        &self,
        path: &Path,
        policy: &Policy,
        opened: &OpenedFile,
    ) -> Result<PaneFileInfo, Failure> {
        let disk = policy.display_path(&opened.disk.path);
        let (name, path) = match &opened.entry {
            Some(entry) => (entry.name(), entry.behind(disk)),
            None => {
                let name = path.file_name().ok_or(Failure::Refused)?;
                (name.to_string_lossy().into_owned(), disk)
            }
        };
        Ok(PaneFileInfo {
            prompt_picture: None,
            checkout: None,
            name,
            path,
            size: opened.size,
            modified_ms: opened.modified_ms,
            version: self.version(opened.disk.facts)?,
            kind: PaneFileKind::Other,
            media_type: "application/octet-stream".into(),
            exportable: opened.size <= self.max_bytes,
            format: None,
            info_first: false,
            model: None,
        })
    }

    pub(super) fn version(&self, facts: Facts) -> Result<String, Failure> {
        let key = self
            .version_key
            .get_or_init(|| {
                let mut key = [0; 32];
                getrandom::fill(&mut key).ok().map(|()| key)
            })
            .as_ref()
            .ok_or(Failure::Refused)?;
        Ok(version_for(key, facts))
    }
}

enum TextPreview {
    Svg(String),
    Window(Box<PaneFileInfo>, Option<PaneFileText>),
}

impl TextPreview {
    fn read(
        id: &str,
        path: &Path,
        mut file: PaneFileInfo,
        opened: &mut OpenedFile,
        prefix: Vec<u8>,
        place: Option<PaneFilePlace>,
        cache: &text::Cache,
    ) -> Result<Self, Failure> {
        if let Some(reply) = whole_svg(id, &file, &mut opened.content, prefix)? {
            return Ok(Self::Svg(reply));
        }
        file.kind = PaneFileKind::Text;
        file.media_type = text_media_type(path).into();
        let budget = content_budget(id, &file)?;
        let revision = opened.revision();
        let window = text::window(
            &mut opened.content,
            &revision,
            opened.size,
            budget,
            place,
            cache,
        )
        .map_err(|_| Failure::Refused)?;
        if window.is_none() {
            file.format = None;
            file.info_first = false;
            file.model = None;
            file.kind = PaneFileKind::Other;
            file.media_type = "application/octet-stream".into();
        }
        Ok(Self::Window(Box::new(file), window))
    }

    fn kind(&self) -> PaneFileKind {
        match self {
            Self::Svg(_) => PaneFileKind::Svg,
            Self::Window(file, _) => file.kind,
        }
    }

    fn encode(self, id: &str, head_b64: Option<String>) -> Result<String, Failure> {
        match self {
            Self::Svg(reply) => Ok(reply),
            Self::Window(file, window) => {
                let head_b64 = head_b64.filter(|_| file.kind == PaneFileKind::Other);
                encode_with(
                    id,
                    *file,
                    window,
                    None,
                    Details {
                        head_b64,
                        ..Details::default()
                    },
                )
            }
        }
    }
}

// A same-size rewrite in place within one filesystem clock tick keeps its version.
fn version_for(key: &[u8; 32], facts: Facts) -> String {
    let mut hash = Sha256::new();
    hash.update(key);
    hash.update(facts.identity.device.to_le_bytes());
    hash.update(facts.identity.inode.to_le_bytes());
    hash.update(facts.size.to_le_bytes());
    hash.update(facts.changed_ns.to_le_bytes());
    format!("v_{}", URL_SAFE_NO_PAD.encode(&hash.finalize()[..16]))
}

/// A file on disk that may be read, and its turn among the file reads.
struct AdmittedFile<'a> {
    permit: SemaphorePermit<'a>,
    external: Option<SemaphorePermit<'a>>,
    snapshot: Arc<PolicySnapshot>,
    disk: OnDisk,
    listed: FileLookup,
}

fn open_judged(judged: &JudgedFile) -> Result<OnDisk, Failure> {
    let file = named_file::open_read(&judged.canonical).map_err(|_| Failure::Refused)?;
    let facts = named_file::descriptor_facts(&file).map_err(|_| Failure::Refused)?;
    if facts.identity != judged.facts.identity {
        return Err(Failure::Refused);
    }
    Ok(OnDisk {
        picture: None,
        path: judged.canonical.clone(),
        file: Arc::new(file),
        facts,
    })
}

enum Sniffed {
    Text,
    Raster(raster::Format),
    Image(image::Format),
    Archive(PaneFileArchiveFormat),
    /// An archive whose entries do not open, by its container and media type.
    Listed(&'static str, &'static str),
    /// A tar or a single file under a packing that only a client which lists
    /// entries is told of. A gzipped tar is an `Archive`.
    Compressed(Compressed),
    Other(&'static str),
    Container(PaneFileKind, &'static str),
}

impl Sniffed {
    /// The same kind, with what only a client that lists entries is told is
    /// an archive: the packages that are zips, compressed files, and those
    /// listed by name alone.
    fn with_packages(self, path: &Path, prefix: &[u8], opened: &OpenedFile) -> Self {
        let gzipped = matches!(self, Self::Archive(PaneFileArchiveFormat::TarGz));
        if !gzipped && !matches!(self, Self::Other(_)) {
            return self;
        }
        match opened.compressed(path, prefix) {
            Some(file) if !(gzipped && file.tar) => return Self::Compressed(file),
            _ if gzipped => return self,
            _ => {}
        }
        if media::starts_zip(prefix) && media::has_extension(path, &["apk", "jar", "ipa"]) {
            return Self::Archive(PaneFileArchiveFormat::Zip);
        }
        media::listed(prefix, path, opened).map_or(self, |(container, media_type)| {
            Self::Listed(container, media_type)
        })
    }

    /// The format whose info stands for a file of this kind. The kinds a
    /// client draws itself have none.
    fn format(
        &self,
        path: &Path,
        prefix: &[u8],
        size: u64,
    ) -> Option<&'static crate::file_info::Format> {
        let name = path.file_name()?.to_string_lossy();
        match self {
            Self::Text => crate::file_info::recognize(&name, prefix, size),
            Self::Other(_) => {
                crate::file_info::recognize(&name, prefix, size).filter(|format| !format.is_text())
            }
            Self::Listed("dmg", _) => crate::file_info::disk_image(),
            Self::Archive(_) | Self::Listed(..) => {
                crate::file_info::recognize_archive(&name, prefix)
            }
            Self::Container(_, media_type) => crate::file_info::recognize_media(media_type),
            Self::Compressed(_) | Self::Raster(_) | Self::Image(_) => None,
        }
    }
}

fn accepts_text(bytes: &[u8], size: u64) -> bool {
    text::valid_utf8_prefix(bytes, (bytes.len() as u64) < size).is_some()
}

/// Whether a whole file is text to its last byte, as a file of kind `text` is.
pub(super) fn is_text(whole: &[u8]) -> bool {
    matches!(sniff(whole, whole.len() as u64), Sniffed::Text)
}

/// Whether the file is a Keynote deck: a zip whose index names the document
/// that Apple's office apps keep. Leaves the file's cursor at its start.
pub(super) fn is_keynote_deck(mut file: &std::fs::File) -> std::io::Result<bool> {
    use std::io::Seek as _;

    let size = crate::platform::named_file::descriptor_facts(file)?.size;
    let deck = archive::zip_holds(file, &[], size, b"Index/Document.iwa");
    file.rewind()?;
    Ok(deck)
}

fn sniff(bytes: &[u8], size: u64) -> Sniffed {
    if let Some(format) = raster::Format::sniff(bytes) {
        return Sniffed::Raster(format);
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Sniffed::Other("image/webp");
    }
    if bytes.starts_with(b"%PDF-") {
        return Sniffed::Other("application/pdf");
    }
    if accepts_text(bytes, size) {
        Sniffed::Text
    } else {
        Sniffed::Other("application/octet-stream")
    }
}

/// Render a preview from a held Git blob or a bounded region of a large blob.
pub(super) fn commit_preview(
    id: &str,
    path: &Path,
    mut file: PaneFileInfo,
    params: &PaneFileOpenParams,
    prefix: &[u8],
    start: u64,
    before_lines: u64,
    data: impl AsRef<[u8]> + Send + 'static,
) -> Result<String, &'static str> {
    let result = (|| {
        let level_two = params.preview == Some(2);
        let len = data.as_ref().len() as u64;
        let whole = start == 0 && len == file.size;
        let kind = if level_two {
            media::sniff_source(prefix, path, file.size, |buf, at| {
                let offset = usize::try_from(at.checked_sub(start)?).ok()?;
                buf.copy_from_slice(data.as_ref().get(offset..offset.checked_add(buf.len())?)?);
                Some(())
            })
        } else {
            sniff(prefix, file.size)
        };
        let mut data = Cursor::new(data);
        match kind {
            Sniffed::Text => {
                if whole {
                    if let Some(svg) = whole_svg(id, &file, &mut data, prefix.to_vec())? {
                        return Ok(svg);
                    }
                }
                file.kind = PaneFileKind::Text;
                file.media_type = text_media_type(path).into();
                let place = match params.place {
                    Some(PaneFilePlace::Line { line }) => {
                        std::num::NonZeroU64::new(line.get().saturating_sub(before_lines).max(1))
                            .map(|line| PaneFilePlace::Line { line })
                    }
                    Some(PaneFilePlace::FromByte { from_byte }) => Some(PaneFilePlace::FromByte {
                        from_byte: from_byte.saturating_sub(start),
                    }),
                    Some(PaneFilePlace::BeforeByte { before_byte }) => {
                        Some(PaneFilePlace::BeforeByte {
                            before_byte: before_byte.saturating_sub(start),
                        })
                    }
                    place => place,
                };
                let budget = content_budget(id, &file)?;
                let window = text::commit_window(&mut data, len, budget, place)
                    .map_err(|_| Failure::Refused)?
                    .map(|mut window| {
                        window.start_byte += start;
                        window.end_byte += start;
                        window.first_line = window.first_line.map(|line| line + before_lines);
                        window.more_before = window.start_byte > 0;
                        window.more_after = window.end_byte < file.size;
                        window
                    });
                if window.is_some() {
                    return encode(id, file, window, None);
                }
                file.kind = PaneFileKind::Other;
                file.media_type = "application/octet-stream".into();
            }
            Sniffed::Image(format) if whole => {
                return image::preview(id, file, data, prefix, format, params.width_px, MAX_BYTES);
            }
            Sniffed::Archive(format) if whole => {
                return archive::preview(id, file, data, prefix, format, None)
                    .map(|(response, _)| response);
            }
            Sniffed::Raster(format) => {
                file.media_type = format.media_type().into();
                if let Some(budget) = picture_budget(id, &file, None).filter(|_| whole) {
                    if let Some(image) = raster::preview(
                        data,
                        file.size,
                        MAX_BYTES,
                        format,
                        params.width_px.unwrap_or(1024),
                        budget,
                    )? {
                        file.kind = PaneFileKind::Image;
                        return encode(id, file, None, Some(image));
                    }
                }
            }
            Sniffed::Image(format) => file.media_type = format.media_type().into(),
            Sniffed::Archive(_) | Sniffed::Listed(..) | Sniffed::Compressed(_) => {}
            Sniffed::Other(media_type) => file.media_type = media_type.into(),
            Sniffed::Container(kind, media_type) => {
                file.kind = kind;
                file.media_type = media_type.into();
            }
        }
        let head_b64 =
            (level_two && file.kind == PaneFileKind::Other).then(|| head::encode(prefix));
        encode_with(
            id,
            file,
            None,
            None,
            Details {
                head_b64,
                ..Details::default()
            },
        )
    })();
    result.map_err(Failure::code)
}

fn text_media_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("md" | "markdown") => "text/markdown",
        Some("htm" | "html") => "text/html",
        _ => "text/plain",
    }
}

fn content_budget(id: &str, file: &PaneFileInfo) -> Result<usize, Failure> {
    let maximum_envelope = PaneFileText {
        content: String::new(),
        start_byte: u64::MAX,
        end_byte: u64::MAX,
        first_line: (file.size <= MAX_BYTES).then_some(u64::MAX),
        more_before: false,
        more_after: false,
    };
    let overhead = encode(id, file.clone(), Some(maximum_envelope), None)?.len();
    // Also leave room for the line feed on the local socket.
    MAX_INITIAL_REQUEST_BYTES
        .checked_sub(overhead + 2)
        .filter(|budget| *budget >= 6)
        .ok_or(Failure::Refused)
}

fn whole_svg(
    id: &str,
    file: &PaneFileInfo,
    descriptor: &mut (impl std::io::Read + std::io::Seek),
    prefix: Vec<u8>,
) -> Result<Option<String>, Failure> {
    if file.size >= MAX_INITIAL_REQUEST_BYTES as u64 || !svg::could_have_root(&prefix) {
        return Ok(None);
    }
    let bytes = if file.size == prefix.len() as u64 {
        prefix
    } else {
        text::read_at(descriptor, 0, file.size as usize).map_err(|_| Failure::Refused)?
    };
    if !svg::has_root(&bytes) || bytes.contains(&0) {
        return Ok(None);
    }
    let Ok(content) = String::from_utf8(bytes) else {
        return Ok(None);
    };
    let mut file = file.clone();
    file.format = None;
    file.info_first = false;
    file.kind = PaneFileKind::Svg;
    file.media_type = "image/svg+xml".into();
    Ok(encode(
        id,
        file.clone(),
        Some(PaneFileText {
            content,
            start_byte: 0,
            end_byte: file.size,
            first_line: Some(1),
            more_before: false,
            more_after: false,
        }),
        None,
    )
    .ok())
}

fn picture_budget(
    id: &str,
    file: &PaneFileInfo,
    original: Option<&PaneFileOriginal>,
) -> Option<usize> {
    let mut file = file.clone();
    file.kind = PaneFileKind::Image;
    file.media_type = "image/jpeg".into();
    let empty = PaneFileImage {
        media_type: PanePictureMediaType::Jpeg,
        px: [u32::MAX; 2],
        source_px: [u32::MAX; 2],
        data_b64: String::new(),
    };
    let overhead = encode_with(
        id,
        file,
        None,
        Some(empty),
        Details {
            original: original.cloned().map(|mut original| {
                original.px = Some([u32::MAX; 2]);
                original
            }),
            ..Details::default()
        },
    )
    .ok()?
    .len();
    let raw = MAX_INITIAL_REQUEST_BYTES.checked_sub(overhead + 2)? / 4 * 3;
    Some(raw.min(crate::picture_resize::MAX_ENCODED_BYTES))
}

fn encode(
    id: &str,
    file: PaneFileInfo,
    text: Option<PaneFileText>,
    image: Option<PaneFileImage>,
) -> Result<String, Failure> {
    encode_with(id, file, text, image, Details::default())
}

#[derive(Default)]
struct Details {
    original: Option<PaneFileOriginal>,
    archive: Option<PaneFileArchive>,
    listing: Option<PaneFileListing>,
    single: Option<PaneFileSingle>,
    head_b64: Option<String>,
}

fn encode_with(
    id: &str,
    mut file: PaneFileInfo,
    text: Option<PaneFileText>,
    image: Option<PaneFileImage>,
    Details {
        original,
        archive,
        listing,
        single,
        head_b64,
    }: Details,
) -> Result<String, Failure> {
    encode_result(
        id,
        ResponseResult::PaneFile {
            checkout: file.checkout.take().map(|checkout| *checkout),
            prompt_picture: file.prompt_picture.take().map(|group| *group),
            issue_base: None,
            file,
            text,
            image,
            original,
            archive,
            listing,
            single,
            head_b64,
        },
    )
}

fn encode_result(id: &str, result: ResponseResult) -> Result<String, Failure> {
    encode_reply(&SuccessResponse {
        id: id.into(),
        result,
    })
}

fn encode_reply(reply: &impl serde::Serialize) -> Result<String, Failure> {
    let reply = serde_json::to_string(reply).map_err(|_| Failure::Refused)?;
    (reply.len() < MAX_INITIAL_REQUEST_BYTES)
        .then_some(reply)
        .ok_or(Failure::Refused)
}

/// Add checkout metadata to an encoded preview without decoding its content.
pub(super) fn add_issue_base(mut reply: String, issue_base: Option<String>) -> String {
    const FIELD: &str = ",\"issue_base\":";
    let encoded = issue_base.and_then(|base| serde_json::to_string(&base).ok());
    if let Some(encoded) = encoded.filter(|encoded| {
        reply.ends_with("}}")
            && reply.len() + FIELD.len() + encoded.len() < MAX_INITIAL_REQUEST_BYTES
    }) {
        reply.truncate(reply.len() - 2);
        reply.push_str(FIELD);
        reply.push_str(&encoded);
        reply.push_str("}}");
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_file_open_and_chunk_report_a_pending_lookup_as_busy() {
        use crate::api::schema::{ErrorResponse, PaneFileChunkParams};

        let (dir, _) = fixture();
        let shared = SharedNamedFiles::default();
        let trace = Trace::new(&dir, 64 * 1024);
        assert!(shared.access.trace.set(trace).is_ok());
        let registry = crate::api::SharedCredentialRegistry::open(dir.join("credentials.json"));
        let credentials = CredentialContext::local_socket(registry);
        // The app keeps its request channel open but hasn't serviced either
        // lookup. Neither connection has a completed pane-table answer.
        let (api_tx, mut pending) = crate::api::request_channel();
        let replies = std::thread::scope(|scope| {
            let open = |pane: &'static str| {
                handle_open(
                    "open".into(),
                    PaneFileOpenParams {
                        pane_id: pane.into(),
                        file_id: "f_pending".into(),
                        place: None,
                        width_px: None,
                        preview: None,
                        accept: Vec::new(),
                    },
                    &api_tx,
                    &shared,
                    &credentials,
                )
            };
            let ordinary = scope.spawn(move || open("w1:p1"));
            let private = scope.spawn(move || open("w2:p1"));
            let chunk = scope.spawn(|| {
                handle_chunk(
                    "chunk".into(),
                    PaneFileChunkParams {
                        pane_id: "w1:p1".into(),
                        file_id: "f_pending".into(),
                        version: "v_current".into(),
                        offset: CHUNK_BYTES as u64,
                    },
                    &api_tx,
                    &shared,
                    &credentials,
                )
            });
            [
                ordinary.join().unwrap(),
                private.join().unwrap(),
                chunk.join().unwrap(),
            ]
        });
        for raw in replies {
            let failure: ErrorResponse = serde_json::from_str(&raw).unwrap();
            assert_eq!(failure.error.code, "file_busy");
        }
        assert!(!dir.join("named-files.log").exists());
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = crate::app::App::new(
            &Default::default(),
            crate::app::AppPolicy::TEST,
            None,
            rx,
            Default::default(),
        );
        let mut ordinary = crate::workspace::Workspace::test_new("ordinary");
        ordinary.id = "w1".into();
        let mut private = crate::workspace::Workspace::test_new("private");
        private.id = "w2".into();
        private.mark_private_for_test();
        app.state.workspaces = vec![ordinary, private];
        app.state.ensure_test_terminals();
        let mut requests: Vec<_> = (0..3).map(|_| pending.try_recv().unwrap()).collect();
        requests.sort_by_key(|message| matches!(&message.request.method, Method::InternalNamedFile { pane_id, .. } if pane_id == "w1:p1"));
        for message in requests {
            app.handle_api_request(message.request);
        }
        let until = Instant::now() + Duration::from_secs(2);
        let lines = loop {
            let log = std::fs::read_to_string(dir.join("named-files.log")).unwrap_or_default();
            if log.lines().count() == 2 {
                break log;
            }
            assert!(
                Instant::now() < until,
                "ordinary audit rows did not follow lookup completion"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let lines: Vec<serde_json::Value> = lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(lines.iter().any(|line| line["event"] == "open"));
        assert!(lines.iter().any(|line| line["event"] == "export"));
        for line in lines {
            assert_eq!(line["outcome"], "file_busy");
            assert_eq!(line["pane_id"], "w1:p1");
            assert_eq!(line["local"], true);
            assert!(line.get("path").is_none());
            assert!(line.get("file_id").is_none());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_closed_pane_keeps_its_audit_rows_until_a_private_pane_was_held() {
        let (_app_tx, app_rx) = crate::api::request_channel();
        let mut app = crate::app::App::new(
            &Default::default(),
            crate::app::AppPolicy::TEST,
            None,
            app_rx,
            Default::default(),
        );
        for held in [false, true] {
            if held {
                crate::api::private_panes::PrivatePane::test_new();
            }
            for file_id in ["f_closed", "fl_closed"] {
                let (api_tx, mut requests) = crate::api::request_channel();
                let private = std::thread::scope(|scope| {
                    let lookup = scope.spawn(|| {
                        let mut facts = OpenFacts::default();
                        let found = lookup(&api_tx, "w9:p9", file_id, &mut facts);
                        assert!(found.unwrap().is_none());
                        facts.private
                    });
                    let message = requests.blocking_recv().unwrap();
                    let answer = app.handle_api_request(message.request);
                    message.respond_to.send(answer).unwrap();
                    lookup.join().unwrap()
                });
                assert_eq!(private, Some(held), "{file_id}");
            }
        }
    }

    pub(super) fn fixture() -> (std::path::PathBuf, std::path::PathBuf) {
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("named-open-{:016x}", u64::from_ne_bytes(random)));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("report.txt");
        std::fs::write(&path, "fixture").unwrap();
        (dir, path)
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn named_file_open_refuses_a_descriptor_with_the_wrong_identity() {
        let (dir, path) = fixture();
        let actual = named_file::inspect(&path).unwrap();
        let mut judged = JudgedFile {
            canonical: path,
            facts: actual,
        };
        assert_eq!(
            open_judged(&judged).unwrap().facts.identity,
            actual.identity
        );
        judged.facts.identity.inode ^= 1;
        assert_eq!(open_judged(&judged).unwrap_err(), Failure::Refused);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn named_file_open_does_not_follow_links_in_the_checked_path() {
        let (dir, path) = fixture();
        let sub = dir.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("inside.txt"), "fixture").unwrap();
        std::os::unix::fs::symlink(&path, dir.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(sub, dir.join("linked-dir")).unwrap();
        assert!(named_file::open_read(&dir.join("link.txt")).is_err());
        assert!(named_file::open_read(&dir.join("linked-dir/inside.txt")).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn named_file_inspection_refuses_a_replaced_parent() {
        use std::os::unix::fs::symlink;

        let (dir, _) = fixture();
        let parent = dir.join("parent");
        let replacement = dir.join("replacement");
        std::fs::create_dir(&parent).unwrap();
        std::fs::create_dir(&replacement).unwrap();
        std::fs::write(parent.join("report.txt"), b"fixture").unwrap();
        std::fs::write(replacement.join("report.txt"), b"different contents").unwrap();

        let checked = parent.join("report.txt").canonicalize().unwrap();
        let facts = named_file::inspect(&checked).unwrap();
        assert_eq!(facts.size, 7);
        assert_eq!(
            facts,
            named_file::descriptor_facts(&named_file::open_read(&checked).unwrap()).unwrap()
        );
        let judged = JudgedFile {
            canonical: checked.clone(),
            facts,
        };
        assert_eq!(open_judged(&judged).unwrap().facts, facts);
        std::fs::rename(&parent, dir.join("previous-parent")).unwrap();
        let missing = named_file::inspect(&checked);
        symlink(replacement, parent).unwrap();
        let inspected = named_file::inspect(&checked);
        assert_eq!(open_judged(&judged).unwrap_err(), Failure::Refused);
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(missing.unwrap_err().kind(), std::io::ErrorKind::NotFound);
        assert_eq!(
            inspected.unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn pane_authority_reserves_one_reader_for_the_server_area() {
        let (dir, path) = fixture();
        let area = dir.join("inside");
        std::fs::create_dir(&area).unwrap();
        let local = area.join("file.txt");
        std::fs::write(&local, "ok").unwrap();
        let shared = SharedNamedFiles::default();
        shared.current().policy.publish(
            Policy::new(Some(area), [], &[], &[], []).with_roots(std::slice::from_ref(&dir)),
        );
        let state = &shared.access;
        let read = |path: &Path| {
            state.admit_file(
                &shared,
                || {
                    Ok(Some(FileLookup {
                        file: super::super::ListedFile {
                            canonical: path.to_owned(),
                            spelling: path.to_owned(),
                        },
                        pane: Default::default(),
                        scope: super::super::FileScope::Named,
                        context: None,
                        entry: None,
                    }))
                },
                || state.admit(),
                Content::Read(None),
                &mut OpenFacts::default(),
            )
        };
        let held: Vec<_> = (1..FILE_READS).map(|_| read(&path).unwrap()).collect();
        assert!(matches!(read(&path), Err(Failure::Busy)));
        assert!(read(&local).is_ok());
        drop(held);
        assert!(read(&path).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn named_file_open_admits_only_four_simultaneous_reads() {
        let state = OpenState::default();
        let claimed: Vec<_> = (0..4).map(|_| state.admit().unwrap()).collect();
        assert_eq!(
            state
                .with_file::<()>(
                    &SharedNamedFiles::default(),
                    || Ok(Some(FileLookup {
                        file: super::super::ListedFile {
                            canonical: "placeholder".into(),
                            spelling: "placeholder".into(),
                        },
                        pane: std::sync::Weak::new(),
                        scope: super::super::FileScope::Named,
                        context: None,
                        entry: None,
                    })),
                    None,
                    &mut OpenFacts::default(),
                    |_, _, _, _, _| panic!("a fifth reader reached the file"),
                )
                .unwrap_err(),
            Failure::Busy
        );
        drop(claimed);
        assert!(state.admit().is_ok());
    }

    #[test]
    fn named_file_open_reads_the_end_of_a_file_once_and_only_to_tell_an_image() {
        use std::io::Write as _;

        let (dir, path) = fixture();
        let shared = SharedNamedFiles::default();
        shared.start_policy_worker();
        shared.wait_for_reloaded_policy();
        // An image starts as it likes, and this download stopped before its
        // end.
        let bytes = [&[0x79, 0, 0xff, 0xfe][..], &[7; 20_000]].concat();
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        gzip.write_all(b"words").unwrap();
        let gzip = gzip.finish().unwrap();
        let pane = Arc::default();
        let reads = |name: &str, accept: &[&str]| {
            let path = path.with_file_name(name);
            let (bytes, kind) = match name {
                "a.txt.gz" => (&gzip, r#""kind":"archive""#),
                _ => (&bytes, r#""kind":"other""#),
            };
            std::fs::write(&path, bytes).unwrap();
            let params = PaneFileOpenParams {
                pane_id: "w1:p1".into(),
                file_id: "f_image".into(),
                place: None,
                width_px: None,
                preview: Some(2),
                accept: accept.iter().map(|&word| word.into()).collect(),
            };
            let lookup = || {
                Ok(Some(FileLookup {
                    file: super::super::ListedFile {
                        canonical: path.clone(),
                        spelling: path.clone(),
                    },
                    pane: Arc::downgrade(&pane),
                    scope: super::super::FileScope::Named,
                    context: None,
                    entry: None,
                }))
            };
            content::READS.take();
            let mut trace = OpenFacts::default();
            let reply = shared
                .access
                .open("open", &params, &shared, lookup, &mut trace)
                .unwrap();
            assert!(reply.contains(kind), "{reply}");
            let mut reads = content::READS.take();
            reads.retain(|&(at, _)| at != 0);
            reads
        };
        let end = (bytes.len() as u64 - 512, 512);
        for accept in [&["info", "entries"][..], &["info"], &["entries"]] {
            assert_eq!(reads("stopped.dmg", accept), [end], "{accept:?}");
        }
        assert_eq!(reads("stopped.dmg", &[]), []);
        assert_eq!(reads("stopped.dmg", &["model"]), []);
        assert_eq!(reads("stopped.bin", &["info", "entries"]), []);
        // The size at the end of a gzip is that of its last member alone.
        assert_eq!(reads("a.txt.gz", &["info", "entries"]), []);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn named_file_judgement_uses_policy_published_during_admission() {
        let (dir, path) = fixture();
        let shared = SharedNamedFiles::default();
        shared.start_policy_worker();
        shared.wait_for_reloaded_policy();
        let state = &shared.access;
        let lookup = || {
            Ok(Some(FileLookup {
                file: super::super::ListedFile {
                    canonical: path.clone(),
                    spelling: path.clone(),
                },
                pane: std::sync::Weak::new(),
                scope: super::super::FileScope::Named,
                context: None,
                entry: None,
            }))
        };
        let mut trace = OpenFacts::default();
        state
            .with_file(&shared, lookup, None, &mut trace, |_, _, _, _, _| Ok(()))
            .unwrap();
        let result = state.with_admitted_file(
            &shared,
            lookup,
            || {
                let config = crate::config::NamedFilesConfig {
                    extra_secrets: vec!["report.txt".into()],
                    ..Default::default()
                };
                shared.apply_reloaded_config(&config);
                shared.wait_for_reloaded_policy();
                state.admit()
            },
            Content::Read(None),
            &mut trace,
            |_, _, _, _, _| Ok(()),
        );
        assert_eq!(result, Err(Failure::Refused));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn named_file_version_is_stable_and_covers_identity_size_and_change_time() {
        let (dir, path) = fixture();
        let state = OpenState::default();
        let facts = named_file::inspect(&path).unwrap();
        let version = state.version(facts).unwrap();
        assert_eq!(version, state.version(facts).unwrap());
        let mut changed = facts;
        changed.identity.inode ^= 1;
        assert_ne!(version, state.version(changed).unwrap());
        let mut changed = facts;
        changed.size += 1;
        assert_ne!(version, state.version(changed).unwrap());
        let mut changed = facts;
        changed.changed_ns += 1;
        assert_ne!(version, state.version(changed).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
