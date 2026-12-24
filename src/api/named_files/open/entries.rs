//! An archive's folders and entries, listed by a helper process.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

use crate::api::credentials::CredentialContext;
use crate::api::schema::{PaneFileEntriesParams, PaneFileEntry, PaneFileKind, ResponseResult};
use crate::api::server::MAX_INITIAL_REQUEST_BYTES;
use crate::api::ApiRequestSender;
use crate::file_info::listing::{self, Container, EntryPath, Listing, Question};
use crate::file_info::{display, helper};

use super::super::policy::Policy;
use super::super::MAX_PANE_FILES;
use super::{
    encode_result, lookup, media, Failure, FileLookup, OpenFacts, OpenState, OpenedFile,
    SharedNamedFiles, Sniffed, Trace,
};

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

/// The answer of a method that takes a file's id and not yet an entry's.
pub(in crate::api) fn unsupported_entry(id: String, shared: &SharedNamedFiles) -> String {
    let failure = if shared.enabled() {
        Failure::EntryRead
    } else {
        Failure::Off
    };
    failure.response(id)
}

/// One entry of one archive at one version.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct EntryKey {
    /// The archive, by the id it was listed with.
    file_id: String,
    version: String,
    /// The entry's path inside the archive.
    path: EntryPath,
    dir: bool,
}

/// The entry ids a pane was given. The one listed or read longest ago goes
/// first.
#[derive(Debug, Default)]
pub(in crate::api::named_files) struct EntryIds {
    by_id: HashMap<String, (Arc<EntryKey>, u64)>,
    by_entry: HashMap<Arc<EntryKey>, String>,
    oldest: BTreeMap<u64, String>,
    sequence: u64,
}

impl EntryIds {
    fn remember(&mut self, entry: EntryKey) -> Option<String> {
        if let Some(id) = self.by_entry.get(&entry).cloned() {
            self.touch(&id);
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
        let entry = Arc::new(entry);
        self.sequence += 1;
        self.by_entry.insert(entry.clone(), id.clone());
        self.by_id.insert(id.clone(), (entry, self.sequence));
        self.oldest.insert(self.sequence, id.clone());
        if self.by_id.len() > MAX_PANE_FILES {
            if let Some((entry, _)) = self
                .oldest
                .pop_first()
                .and_then(|(_, id)| self.by_id.remove(&id))
            {
                self.by_entry.remove(&entry);
            }
        }
        Some(id)
    }

    fn touch(&mut self, id: &str) -> Option<Arc<EntryKey>> {
        let (entry, used) = self.by_id.get_mut(id)?;
        self.oldest.remove(used);
        self.sequence += 1;
        *used = self.sequence;
        self.oldest.insert(self.sequence, id.to_owned());
        Some(entry.clone())
    }

    /// The path of the folder `id` names in this archive.
    fn folder(&mut self, id: &str, file_id: &str, version: &str) -> Result<EntryPath, Failure> {
        let entry = self
            .touch(id)
            .filter(|entry| entry.file_id == file_id)
            .ok_or(Failure::EntryUnknown)?;
        if entry.version != version {
            return Err(Failure::Changed);
        }
        if !entry.dir {
            return Err(Failure::NotAFolder);
        }
        Ok(entry.path.clone())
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
    let response = state.entries(
        &id,
        &params,
        shared,
        || lookup(api_tx, &params.pane_id, &params.file_id),
        started + helper::TIME_LIMIT,
        &mut facts,
    );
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
        let (opened, container, opens, question, pane, policy) = self.with_file(
            shared,
            lookup,
            trace,
            |path, _, mut opened, trace, listed| {
                if self.version(opened.facts)? != params.version {
                    return Err(Failure::Changed);
                }
                let pane = listed.pane.upgrade().ok_or(Failure::Unknown)?;
                let policy = shared.current().policy.get().ok_or(Failure::Refused)?;
                let question = question(params, &pane.entry_ids, &policy.policy);
                let prefix = opened.sniff_prefix()?;
                let kind = media::sniff_level_two(&prefix, path, &opened);
                let kind = kind.with_packages(path, &prefix, opened.facts.size);
                let container = match kind {
                    Sniffed::Archive(format) => listing::container(format.name()),
                    Sniffed::Listed(container, _) => listing::container(container),
                    _ => None,
                };
                let opens = !matches!(kind, Sniffed::Listed(..));
                if let Some(container) = container {
                    trace.kind = Some(PaneFileKind::Archive);
                    trace.container = Some(container.name);
                }
                // A folder's id is judged before the bytes: at another version
                // the file may be no archive any more.
                let question = question?;
                let container = container.ok_or(Failure::ArchiveMalformed)?;
                Ok((opened, container, opens, question, pane, policy))
            },
        )?;
        let searched = matches!(question, Question::Search(_));
        let listing = self.list(&opened, container, question, deadline);
        // A write during the read explains any failure of it.
        self.check_version(&opened, &params.version)?;
        let Listing {
            total,
            entries,
            mut more,
            cut,
        } = listing?;

        let answer = |entries, more| ResponseResult::PaneFileEntries {
            container: container.name.into(),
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
            shown.push((entry, listed.path));
        }
        trace.count = Some(shown.len() as u64);
        let mut ids = pane
            .entry_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entries = shown
            .into_iter()
            .map(|(mut entry, path)| {
                if !entry.secret && (entry.dir || opens) {
                    entry.id = Some(
                        ids.remember(EntryKey {
                            file_id: params.file_id.clone(),
                            version: params.version.clone(),
                            path,
                            dir: entry.dir,
                        })
                        .ok_or(Failure::Refused)?,
                    );
                }
                Ok(entry)
            })
            .collect::<Result<_, _>>()?;
        drop(ids);
        encode_result(id, answer(entries, more))
    }

    fn list(
        &self,
        opened: &OpenedFile,
        container: &Container,
        question: Question,
        deadline: Instant,
    ) -> Result<Listing, Failure> {
        let file = opened.file.try_clone().map_err(|_| Failure::Refused)?;
        let listing = helper::turn(deadline)
            .and_then(|turn| helper::list(&turn, container, question, file, deadline));
        listing.map_err(|refusal| match refusal {
            helper::Refusal::Timeout | helper::Refusal::TooLarge => Failure::ArchiveTooLarge,
            helper::Refusal::Malformed | helper::Refusal::Crashed => Failure::ArchiveMalformed,
            helper::Refusal::Busy | helper::Refusal::Unavailable | helper::Refusal::Encrypted => {
                Failure::Helper(refusal)
            }
        })
    }
}

/// What the request asks of the archive.
fn question(
    params: &PaneFileEntriesParams,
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
    let folder = ids.lock().unwrap_or_else(PoisonError::into_inner).folder(
        dir,
        &params.file_id,
        &params.version,
    )?;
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

    fn entry(path: String) -> EntryKey {
        EntryKey {
            file_id: "f_archive".into(),
            version: "v_1".into(),
            path: at(path),
            dir: true,
        }
    }

    #[test]
    fn the_entry_id_used_longest_ago_goes_first() {
        let mut ids = EntryIds::default();
        let given: Vec<_> = (0..MAX_PANE_FILES)
            .map(|n| ids.remember(entry(n.to_string())).unwrap())
            .collect();
        assert!(given.iter().all(|id| id.len() == ID_BYTES));
        let folder = |ids: &mut EntryIds, id: &str| ids.folder(id, "f_archive", "v_1");
        assert_eq!(folder(&mut ids, &given[0]), Ok(at("0".into())));
        assert_eq!(ids.remember(entry("1".into())).as_ref(), Some(&given[1]));

        ids.remember(entry("new".into())).unwrap();
        assert_eq!(folder(&mut ids, &given[2]), Err(Failure::EntryUnknown));
        for kept in [0, 1, 3] {
            assert_eq!(folder(&mut ids, &given[kept]), Ok(at(kept.to_string())));
        }
        assert_eq!(ids.by_id.len(), MAX_PANE_FILES);
        assert_eq!(ids.by_entry.len(), MAX_PANE_FILES);
        assert_eq!(ids.oldest.len(), MAX_PANE_FILES);
        assert_ne!(ids.remember(entry("2".into())).as_ref(), Some(&given[2]));
    }
}
