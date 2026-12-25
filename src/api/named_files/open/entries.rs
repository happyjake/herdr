//! An archive's folders and entries, listed by a helper process.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

use crate::api::credentials::CredentialContext;
use crate::api::schema::{
    PaneFileEntriesParams, PaneFileEntry, PaneFileKind, PaneFileSingle, ResponseResult,
};
use crate::api::server::MAX_INITIAL_REQUEST_BYTES;
use crate::api::ApiRequestSender;
use crate::file_info::compressed::{self, Compressed};
use crate::file_info::entry::Step;
use crate::file_info::listing::{self, EntryPath, Listing, Question};
use crate::file_info::{display, helper};

use super::super::policy::Policy;
use super::super::{PaneFiles, MAX_PANE_FILES};
use super::{
    encode_result, lookup, media, Failure, FileLookup, OpenFacts, OpenState, OpenedFile,
    SharedNamedFiles, Sniffed, Trace,
};

/// How many archives deep an entry may sit. The file on disk is the first.
pub(in crate::api::named_files) const MAX_DEPTH: usize = 3;
/// How many single compressed files the way to an entry may lead through. They
/// are no levels of depth, and nobody packs a file this often.
const MAX_SINGLES: usize = 8;

const ID_PREFIX: &str = "fe_";
const ID_BYTES: usize = ID_PREFIX.len() + 22;
/// The most of a reply its entries take. Only very long names reach it.
const REPLY_ENTRY_BYTES: usize = 384 * 1024;
/// Longer than any entry's name in lowercase, so a cut query still matches
/// what the whole one does: nothing.
const MAX_QUERY_BYTES: usize = 4 * listing::MAX_PATH_BYTES;

pub(in crate::api) fn is_entry(id: &str) -> bool {
    id.starts_with(ID_PREFIX)
}

/// The answer of a method that takes a file's id and never an entry's.
pub(in crate::api) fn unsupported_entry(id: String, shared: &SharedNamedFiles) -> String {
    let failure = if shared.enabled() {
        Failure::EntryRead
    } else {
        Failure::Off
    };
    failure.response(id)
}

/// An archive at one version: a named file, or an entry of one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct ArchiveKey {
    /// The file on disk, by the id it was listed with.
    file_id: String,
    version: String,
    /// The way from that file to this archive, empty when it is that file.
    inside: Vec<Place>,
}

/// An entry's place in the archive before it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Place {
    /// The archive's container.
    container: &'static str,
    path: EntryPath,
}

/// One entry of one archive.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(in crate::api::named_files) struct EntryKey {
    archive: Arc<ArchiveKey>,
    place: Place,
    dir: bool,
}

impl ArchiveKey {
    /// An opened file as an archive.
    pub(super) fn of(opened: &OpenedFile, file_id: &str, version: &str) -> Self {
        match &opened.entry {
            Some(entry) => entry.as_archive(),
            None => Self {
                file_id: file_id.into(),
                version: version.into(),
                inside: Vec::new(),
            },
        }
    }

    /// The single files this archive sits in, which are no levels.
    fn singles(&self) -> usize {
        let single = |place: &&Place| compressed::is_single(place.container);
        self.inside.iter().filter(single).count()
    }

    /// Whether this archive sits deeper than one may be opened. One that is a
    /// single file itself has [`MAX_SINGLES`] instead.
    pub(super) fn too_deep(&self) -> bool {
        // The file on disk is the first.
        self.inside.len() - self.singles() + 1 > MAX_DEPTH
    }
}

/// The file in a single compressed one, with an id that opens it. None when
/// its listing has it locked, which is then all there is to show.
pub(super) fn single(
    pane: &PaneFiles,
    policy: &Policy,
    archive: ArchiveKey,
    compressed: &Compressed,
) -> Result<Option<PaneFileSingle>, Failure> {
    if archive.singles() >= MAX_SINGLES {
        return Err(Failure::EntryTooDeep);
    }
    let top = Question::Folder(Vec::new());
    let listed = listing::single(&compressed.inside, &compressed.facts(), &top)
        .map_err(|_| Failure::ArchiveMalformed)?
        .entries
        .pop()
        .ok_or(Failure::ArchiveMalformed)?;
    let PaneFileEntry { name, secret, .. } = describe(&listed, policy, false);
    if secret {
        return Ok(None);
    }
    let entry = EntryKey {
        archive: Arc::new(archive),
        place: Place {
            container: compressed.packing.single,
            path: listed.path,
        },
        dir: false,
    };
    let mut ids = pane
        .entry_ids
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let id = ids.remember(entry, &listed.facts).ok_or(Failure::Refused)?;
    // Known once the entry was read.
    let size = ids.find(&id).and_then(|entry| entry.size);
    Ok(Some(PaneFileSingle { id, name, size }))
}

impl EntryKey {
    /// The id of the file on disk.
    pub(in crate::api::named_files) fn file_id(&self) -> &str {
        &self.archive.file_id
    }

    /// The container of the archive that holds the entry.
    pub(super) fn container(&self) -> &'static str {
        self.place.container
    }

    /// The entries on the way to this one, itself the last.
    fn places(&self) -> impl Iterator<Item = &Place> {
        self.archive.inside.iter().chain([&self.place])
    }

    pub(super) fn steps(&self) -> Vec<Step> {
        self.places()
            .map(|place| Step {
                container: place.container.into(),
                path: place.path.bytes().to_owned(),
            })
            .collect()
    }

    /// The entry as an archive of its own.
    pub(super) fn as_archive(&self) -> ArchiveKey {
        ArchiveKey {
            inside: self.places().cloned().collect(),
            ..(*self.archive).clone()
        }
    }

    /// The path whose name and ending tell the entry's kind.
    pub(super) fn path(&self) -> PathBuf {
        PathBuf::from(&self.place.path.text)
    }

    /// The entry's own name, cleaned for display.
    pub(super) fn name(&self) -> String {
        display(listing::split(&self.place.path.text).1.as_bytes())
    }

    /// The path of the file on disk with the way to the entry behind it.
    pub(super) fn behind(&self, path: String) -> String {
        self.places().fold(path, |path, place| {
            path + " \u{203a} " + &display(place.path.text.as_bytes())
        })
    }

    /// The version of the file on disk that lists the entry.
    pub(super) fn version(&self) -> &str {
        &self.archive.version
    }

    /// Judge the entry again, at the version it was listed at. Every read does.
    pub(super) fn judge(&self, policy: &Policy) -> Result<(), Failure> {
        let secret = is_secret(policy, &self.place.path, self.dir)
            || self
                .archive
                .inside
                .iter()
                .any(|place| is_secret(policy, &place.path, false));
        if secret {
            return Err(Failure::EntryRefused);
        }
        if self.dir {
            return Err(Failure::IsAFolder);
        }
        Ok(())
    }
}

/// An entry an id names, with what its archive says about it.
#[derive(Debug, Clone)]
pub(in crate::api::named_files) struct FoundEntry {
    pub(in crate::api::named_files) key: Arc<EntryKey>,
    /// The size once inflated, when the archive tells it.
    pub(super) size: Option<u64>,
    pub(super) modified_ms: Option<i64>,
}

/// The entry ids a pane was given. The one listed or read longest ago goes
/// first.
#[derive(Debug, Default)]
pub(in crate::api::named_files) struct EntryIds {
    by_id: HashMap<String, (FoundEntry, u64)>,
    by_entry: HashMap<Arc<EntryKey>, String>,
    oldest: BTreeMap<u64, String>,
    sequence: u64,
}

impl EntryIds {
    fn remember(&mut self, entry: EntryKey, facts: &listing::Facts) -> Option<String> {
        if let Some(id) = self.by_entry.get(&entry).cloned() {
            self.find(&id);
            return Some(id);
        }
        let id = loop {
            let mut random = [0; 16];
            getrandom::fill(&mut random).ok()?;
            let id = format!("{ID_PREFIX}{}", URL_SAFE_NO_PAD.encode(random));
            if !self.by_id.contains_key(&id) {
                break id;
            }
        };
        let entry = FoundEntry {
            key: Arc::new(entry),
            size: facts.size,
            modified_ms: facts.modified_ms,
        };
        self.sequence += 1;
        self.by_entry.insert(entry.key.clone(), id.clone());
        self.by_id.insert(id.clone(), (entry, self.sequence));
        self.oldest.insert(self.sequence, id.clone());
        if self.by_id.len() > MAX_PANE_FILES {
            if let Some((entry, _)) = self
                .oldest
                .pop_first()
                .and_then(|(_, id)| self.by_id.remove(&id))
            {
                self.by_entry.remove(&entry.key);
            }
        }
        Some(id)
    }

    /// The entry an id names. Asking for it is a use of the id.
    pub(in crate::api::named_files) fn find(&mut self, id: &str) -> Option<FoundEntry> {
        let (entry, used) = self.by_id.get_mut(id)?;
        self.oldest.remove(used);
        self.sequence += 1;
        *used = self.sequence;
        self.oldest.insert(self.sequence, id.to_owned());
        Some(entry.clone())
    }

    /// Correct the size of an entry whose bytes are not as many as its
    /// archive says, so that a stat gives what an open gave.
    pub(super) fn resize(&mut self, key: &EntryKey, size: u64) {
        let id = self.by_entry.get(key);
        if let Some((entry, _)) = id.and_then(|id| self.by_id.get_mut(id)) {
            entry.size = Some(size);
        }
    }

    /// The path of the folder `id` names in this archive.
    fn folder(&mut self, id: &str, archive: &ArchiveKey) -> Result<EntryPath, Failure> {
        let entry = self
            .find(id)
            .map(|entry| entry.key)
            .filter(|entry| {
                entry.archive.file_id == archive.file_id && entry.archive.inside == archive.inside
            })
            .ok_or(Failure::EntryUnknown)?;
        if entry.archive.version != archive.version {
            return Err(Failure::Changed);
        }
        if !entry.dir {
            return Err(Failure::NotAFolder);
        }
        Ok(entry.place.path.clone())
    }
}

pub(in crate::api) fn handle_entries(
    id: String,
    params: PaneFileEntriesParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
    credential: &CredentialContext,
) -> String {
    let started = Instant::now();
    let state = &shared.access;
    let mut facts = OpenFacts::default();
    let listed = lookup(api_tx, &params.pane_id, &params.file_id, &mut facts.private);
    let response = state.entries(
        &id,
        &params,
        shared,
        || listed,
        started + helper::TIME_LIMIT,
        &mut facts,
    );
    state.trace_made_copy(&params.pane_id, &params.file_id, credential, &mut facts);
    facts.ms = Some(started.elapsed().as_millis() as u64);
    state.trace.get_or_init(Trace::for_server).record(
        "entries",
        &params.pane_id,
        &params.file_id,
        response
            .as_ref()
            .err()
            .map_or("ok", |failure| failure.code()),
        credential,
        facts,
    );
    response.unwrap_or_else(|failure| failure.response(id))
}

impl OpenState {
    fn entries(
        &self,
        id: &str,
        params: &PaneFileEntriesParams,
        shared: &SharedNamedFiles,
        lookup: impl FnOnce() -> Result<Option<FileLookup>, Failure>,
        deadline: Instant,
        trace: &mut OpenFacts,
    ) -> Result<String, Failure> {
        // The file-read slot is given back here, before the helper's own wait.
        let (opened, archive, contents, opens, question, pane, policy) = self.with_file(
            shared,
            lookup,
            Some(&params.version),
            trace,
            |path, _, mut opened, trace, listed| {
                let archive = ArchiveKey::of(&opened, &params.file_id, &params.version);
                let pane = listed.pane.upgrade().ok_or(Failure::Unknown)?;
                let policy = shared.current().policy.get().ok_or(Failure::Refused)?;
                let question = question(params, &archive, &pane.entry_ids, &policy.policy);
                let prefix = opened.sniff_prefix()?;
                let kind = media::sniff_accepted(&prefix, path, &opened);
                let kind = kind.with_packages(path, &prefix, &opened);
                let container = match &kind {
                    Sniffed::Archive(format) => listing::container(format.name()),
                    Sniffed::Listed(container, _) => listing::container(container),
                    Sniffed::Compressed(file) if file.tar => listing::container(file.packing.tar),
                    _ => None,
                };
                let opens = !matches!(kind, Sniffed::Listed(..));
                let single = match kind {
                    Sniffed::Compressed(file) => Some(file),
                    _ => None,
                };
                let name = match (container, &single) {
                    (Some(container), _) => Some(container.name),
                    (None, single) => single.as_ref().map(|file| file.packing.single),
                };
                if name.is_some() {
                    trace.kind = Some(PaneFileKind::Archive);
                    trace.container = name;
                }
                // A folder's id is judged before the bytes: at another version
                // the file may be no archive any more.
                let question = question?;
                let too_deep = match (container, &single) {
                    (Some(_), _) => archive.too_deep(),
                    (None, Some(_)) => archive.singles() >= MAX_SINGLES,
                    (None, None) => return Err(Failure::ArchiveMalformed),
                };
                if too_deep {
                    return Err(Failure::EntryTooDeep);
                }
                let contents = (container, single);
                Ok((opened, archive, contents, opens, question, pane, policy))
            },
        )?;
        let searched = matches!(question, Question::Search(_));
        let (container, single) = contents;
        let mut listing = None;
        if let Some(container) = container {
            let input = opened.input()?;
            let listed = helper::turn(deadline)
                .and_then(|turn| helper::list(&turn, container, &question, input, deadline))
                .map_err(Failure::reading_archive);
            // A write during the read explains any failure of it.
            self.check_version(&opened.disk, &params.version)?;
            listing = Some((container.name, listed?)).filter(|(_, listed)| !listed.single);
        }
        // The one entry of a file that holds no tar needs no helper.
        let (container, listing) = match (listing, single) {
            (Some(listing), _) => listing,
            // One named as a tar is known for a single file only now.
            (None, Some(_)) if archive.singles() >= MAX_SINGLES => {
                return Err(Failure::EntryTooDeep)
            }
            (None, Some(file)) => (
                file.packing.single,
                listing::single(&file.inside, &file.facts(), &question)
                    .map_err(|_| Failure::ArchiveMalformed)?,
            ),
            (None, None) => return Err(Failure::ArchiveMalformed),
        };
        trace.container = Some(container);
        let Listing {
            total,
            entries,
            mut more,
            cut,
            single: _,
        } = listing;

        let answer = |entries, more| ResponseResult::PaneFileEntries {
            container: container.into(),
            total,
            entries,
            more,
            cut,
        };
        // The line feed of the local socket and the last brace need room too.
        let envelope = encode_result(id, answer(Vec::new(), false))?.len() + 2;
        let mut room = REPLY_ENTRY_BYTES.min(MAX_INITIAL_REQUEST_BYTES.saturating_sub(envelope));
        let mut shown = Vec::new();
        for listed in entries {
            let entry = describe(&listed, &policy.policy, searched);
            // Its comma, and the id it is about to get.
            let bytes = serde_json::to_vec(&entry)
                .map_err(|_| Failure::Refused)?
                .len()
                + 1
                + r#""id":"","#.len()
                + ID_BYTES;
            let Some(left) = room.checked_sub(bytes) else {
                more = true;
                break;
            };
            room = left;
            shown.push((entry, listed));
        }
        trace.count = Some(shown.len() as u64);
        let mut ids = pane
            .entry_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let archive = Arc::new(archive);
        let entries = shown
            .into_iter()
            .map(|(mut entry, listed)| {
                if !entry.secret && (entry.dir || opens) {
                    entry.id = Some(
                        ids.remember(
                            EntryKey {
                                archive: archive.clone(),
                                place: Place {
                                    container,
                                    path: listed.path,
                                },
                                dir: entry.dir,
                            },
                            &listed.facts,
                        )
                        .ok_or(Failure::Refused)?,
                    );
                }
                if compressed::is_single(container) {
                    // Known once the entry was read.
                    let held = entry.id.as_deref().and_then(|id| ids.find(id));
                    entry.size = held.and_then(|held| held.size);
                }
                Ok(entry)
            })
            .collect::<Result<_, _>>()?;
        drop(ids);
        encode_result(id, answer(entries, more))
    }
}

/// What the request asks of the archive.
fn question(
    params: &PaneFileEntriesParams,
    archive: &ArchiveKey,
    ids: &Mutex<EntryIds>,
    policy: &Policy,
) -> Result<Question, Failure> {
    if let Some(query) = params.query.as_deref().filter(|query| !query.is_empty()) {
        let end = query.floor_char_boundary(MAX_QUERY_BYTES);
        return Ok(Question::Search(query[..end].to_owned()));
    }
    let Some(dir) = &params.dir else {
        return Ok(Question::Folder(Vec::new()));
    };
    let folder = ids
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .folder(dir, archive)?;
    if is_secret(policy, &folder, true) {
        return Err(Failure::EntryRefused);
    }
    Ok(Question::Folder(folder.bytes().to_owned()))
}

/// Whether the secret rules refuse the entry where it is, or by a folder its
/// stored path passes on the way there. Backslashes are tried as separators
/// too, whatever wrote the archive: many writers on Windows leave them in.
pub(super) fn is_secret(policy: &Policy, path: &EntryPath, dir: bool) -> bool {
    let stored = path.spelling.as_deref().unwrap_or(&path.text);
    policy.refuses_entry(&path.text, dir)
        || path.spelling.is_some() && policy.refuses_entry(stored, dir)
        || stored.contains('\\') && is_secret_on_windows(policy, stored, dir)
}

fn is_secret_on_windows(policy: &Policy, stored: &str, dir: bool) -> bool {
    let spelled: Vec<_> = stored
        .split(['/', '\\'])
        .filter(|part| !matches!(*part, "" | "."))
        .collect();
    // The listing bounds the folders it splits itself. A path with more of
    // them in this reading is refused unjudged, as that work grows fast.
    if spelled.len() > listing::MAX_FOLDERS + 1 {
        return true;
    }
    let mut resolved = Vec::new();
    for &part in &spelled {
        if part == ".." {
            resolved.pop();
        } else {
            resolved.push(part);
        }
    }
    policy.refuses_entry(&spelled.join("/"), dir)
        || resolved.len() != spelled.len() && policy.refuses_entry(&resolved.join("/"), dir)
}

/// An entry as clients see it, still without its id.
fn describe(listed: &listing::Listed, policy: &Policy, searched: bool) -> PaneFileEntry {
    let (folder, name) = listing::split(&listed.path.text);
    let dir = listed.children.is_some();
    PaneFileEntry {
        id: None,
        name: display(name.as_bytes()),
        dir,
        count: listed.children,
        path: searched.then(|| display(folder.as_bytes())),
        size: listed.facts.size,
        packed: listed.facts.packed,
        modified_ms: listed.facts.modified_ms,
        secret: is_secret(policy, &listed.path, dir),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: String) -> EntryPath {
        EntryPath {
            text,
            stored: None,
            spelling: None,
        }
    }

    fn archive() -> ArchiveKey {
        ArchiveKey {
            file_id: "f_archive".into(),
            version: "v_1".into(),
            inside: Vec::new(),
        }
    }

    fn entry(path: String) -> EntryKey {
        EntryKey {
            archive: Arc::new(archive()),
            place: Place {
                container: "zip",
                path: at(path),
            },
            dir: true,
        }
    }

    fn remember(ids: &mut EntryIds, path: String) -> Option<String> {
        ids.remember(entry(path), &listing::Facts::default())
    }

    #[test]
    fn the_entry_id_used_longest_ago_goes_first() {
        let mut ids = EntryIds::default();
        let given: Vec<_> = (0..MAX_PANE_FILES)
            .map(|n| remember(&mut ids, n.to_string()).unwrap())
            .collect();
        assert!(given.iter().all(|id| id.len() == ID_BYTES));
        let folder = |ids: &mut EntryIds, id: &str| ids.folder(id, &archive());
        assert_eq!(folder(&mut ids, &given[0]), Ok(at("0".into())));
        assert_eq!(remember(&mut ids, "1".into()).as_ref(), Some(&given[1]));

        remember(&mut ids, "new".into()).unwrap();
        assert_eq!(folder(&mut ids, &given[2]), Err(Failure::EntryUnknown));
        for kept in [0, 1, 3] {
            assert_eq!(folder(&mut ids, &given[kept]), Ok(at(kept.to_string())));
        }
        assert_eq!(ids.by_id.len(), MAX_PANE_FILES);
        assert_eq!(ids.by_entry.len(), MAX_PANE_FILES);
        assert_eq!(ids.oldest.len(), MAX_PANE_FILES);
        assert_ne!(remember(&mut ids, "2".into()).as_ref(), Some(&given[2]));
    }

    #[test]
    fn a_pem_is_refused_by_its_name_whatever_id_leads_to_it() {
        let policy = Policy::new(None, [], &[], &[], []);
        let key = |path: &str| EntryKey {
            dir: false,
            ..entry(path.into())
        };
        for (path, expected) in [
            ("certs/chain.pem", Err(Failure::EntryRefused)),
            ("certs/chain.crt", Ok(())),
        ] {
            assert_eq!(key(path).judge(&policy), expected, "{path}");
        }
        let inside = EntryKey {
            archive: Arc::new(key("chain.pem").as_archive()),
            ..key("a.txt")
        };
        assert_eq!(inside.judge(&policy), Err(Failure::EntryRefused));
    }
}
