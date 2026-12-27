use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;
use serde_json::value::RawValue;
use time::{Date, Month, OffsetDateTime};

use crate::api::schema::{AgentSessionInfo, PromptTrailAgent};
use crate::platform::named_file::descriptor_facts;
use crate::prompt_trail::{self, MAX_RECORD_ENTRIES_SCANNED};

use super::audit::Audit;
use super::follow::{Counted, Cursor, Record};
use super::parser::{Reader, Seen};

const PATH_LIMIT: usize = 4096;
const CHILD_LIMIT: usize = 64;
const DAYS: usize = 14;
const HEADERS: usize = 512;
const HEADER_LINE_LIMIT: usize = 64 * 1024;
const AGY_FULL: &str = "transcript_full.jsonl";
const AGY_METADATA_LIMIT: u64 = 1024 * 1024;
const AGY_PENDING: usize = 256;
const AGY_RETRY_FOR: Duration = Duration::from_secs(60);

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Session(pub(in crate::api::named_files) AgentSessionInfo);

impl Session {
    pub(crate) fn new(session: AgentSessionInfo) -> Option<Self> {
        prompt_trail::trail_agent(&session.agent).map(|_| Self(session))
    }

    pub(in crate::api::named_files) fn same_conversation(&self, other: &Self) -> bool {
        self.0.source == other.0.source
            && self.0.agent == other.0.agent
            && self.0.kind == other.0.kind
            && self.0.value == other.0.value
    }
}

#[derive(Clone, Copy)]
pub(super) struct WriteFact {
    pub(super) ms: u64,
    pub(super) observed: Instant,
}

#[derive(Default)]
struct Writes {
    // Keep one entry per path across the pane. A shared path has one
    // timestamp per record so replacing a child can expose a parent's write.
    paths: HashMap<PathBuf, Vec<(usize, WriteFact)>>,
    ordered: BTreeSet<(u64, PathBuf)>,
}

impl Writes {
    fn insert(&mut self, path: PathBuf, record: usize, fact: WriteFact) {
        let sources = self.paths.entry(path.clone()).or_default();
        if let Some(old) = newest_fact(sources) {
            self.ordered.remove(&(old.ms, path.clone()));
        }
        if let Some((_, old)) = sources.iter_mut().find(|(source, _)| *source == record) {
            old.ms = old.ms.max(fact.ms);
            old.observed = old.observed.max(fact.observed);
        } else {
            sources.push((record, fact));
        }
        if let Some(current) = newest_fact(sources) {
            self.ordered.insert((current.ms, path));
        }
        if self.ordered.len() > PATH_LIMIT {
            if let Some((_, oldest)) = self.ordered.pop_first() {
                self.paths.remove(&oldest);
            }
        }
    }

    fn forget(&mut self, record: usize) -> HashMap<PathBuf, WriteFact> {
        let mut former = HashMap::new();
        self.paths.retain(|path, sources| {
            let Some(index) = sources.iter().position(|(source, _)| *source == record) else {
                return true;
            };
            if let Some(previous) = newest_fact(sources) {
                self.ordered.remove(&(previous.ms, path.clone()));
            }
            former.insert(path.clone(), sources.swap_remove(index).1);
            if let Some(remaining) = newest_fact(sources) {
                self.ordered.insert((remaining.ms, path.clone()));
                true
            } else {
                false
            }
        });
        former
    }

    fn newest(&self) -> impl Iterator<Item = (PathBuf, WriteFact)> + '_ {
        self.ordered
            .iter()
            .rev()
            .filter_map(|(_, path)| Some((path.clone(), newest_fact(&self.paths[path])?)))
    }
}

fn newest_fact(sources: &[(usize, WriteFact)]) -> Option<WriteFact> {
    let mut facts = sources.iter().map(|(_, fact)| *fact);
    let first = facts.next()?;
    Some(facts.fold(first, |held, next| WriteFact {
        ms: held.ms.max(next.ms),
        observed: held.observed.max(next.observed),
    }))
}

struct Follower {
    index: usize,
    reader: Reader,
    cursor: Cursor,
    pending: VecDeque<PendingWrite>,
}

struct PendingWrite {
    path: PathBuf,
    ms: u64,
    read_at: Instant,
}

impl Follower {
    fn new(agent: PromptTrailAgent, index: usize) -> Self {
        Self {
            index,
            reader: Reader::new(agent),
            cursor: Cursor::default(),
            pending: VecDeque::new(),
        }
    }

    fn retry_pending(&mut self, writes: &mut Writes, audit: &mut Audit, active: impl Fn() -> bool) {
        let now = Instant::now();
        self.pending.retain(|pending| {
            if !active() {
                return true;
            }
            if now.duration_since(pending.read_at) >= AGY_RETRY_FOR {
                return false;
            }
            audit.inspect();
            if pending.path.is_file() {
                writes.insert(
                    pending.path.clone(),
                    self.index,
                    WriteFact {
                        ms: pending.ms,
                        observed: now,
                    },
                );
                false
            } else {
                true
            }
        });
    }
}

#[derive(Default)]
pub(super) struct Records {
    main: Option<PathBuf>,
    record_hint: Option<String>,
    followers: HashMap<PathBuf, Follower>,
    seen: Seen,
    writes: Writes,
    next_index: usize,
    headers: HashMap<PathBuf, Header>,
}

pub(super) struct ReadFacts {
    pub(super) paths: Vec<PathBuf>,
    pub(super) writes: Vec<(PathBuf, WriteFact)>,
}

impl Records {
    pub(super) fn locate(&self, session: &Session, home: Option<&Path>) -> Option<PathBuf> {
        let session = &session.0;
        let agent = prompt_trail::trail_agent(&session.agent)?;
        self.main
            .as_ref()
            .filter(|path| self.record_hint == session.record_path && path.is_file())
            .cloned()
            .or_else(|| {
                let path = prompt_trail::record_path(
                    home,
                    agent,
                    session.kind,
                    &session.value,
                    session.record_path.as_deref(),
                )?;
                let canonical = path.canonicalize().ok()?;
                // The same local record boundary applies to derived records and
                // children. A path-valued report must name a regular JSONL file.
                if !canonical.starts_with(home?) || canonical.extension()? != "jsonl" {
                    return None;
                }
                Some(canonical)
            })
    }

    pub(super) fn select(&mut self, session: &Session, main: Option<PathBuf>) -> Option<Self> {
        let previous = (self.main != main).then(|| {
            std::mem::replace(
                self,
                Self {
                    main,
                    ..Self::default()
                },
            )
        });
        self.record_hint.clone_from(&session.0.record_path);
        previous
    }

    pub(super) fn read(
        &mut self,
        session: &Session,
        home: Option<&Path>,
        audit: &mut Audit,
        active: impl Fn() -> bool,
    ) -> io::Result<Option<ReadFacts>> {
        let Some(main) = self.main.clone() else {
            return Ok(None);
        };
        let session = &session.0;
        let agent = prompt_trail::trail_agent(&session.agent).ok_or(io::ErrorKind::InvalidInput)?;
        let mut paths = vec![main.clone()];
        if let Some(home) = home {
            let children = match agent {
                PromptTrailAgent::Claude => claude_children(&main, &active),
                PromptTrailAgent::Codex => {
                    self.codex_children(home, &main, &session.value, audit, &active)
                }
                PromptTrailAgent::Agy => agy_children(home, &main, audit, &active),
                PromptTrailAgent::Pi => Vec::new(),
            };
            let mut unique = HashSet::from([main]);
            paths.extend(
                children
                    .into_iter()
                    .take_while(|_| active())
                    .filter_map(|path| {
                        let path = path.canonicalize().ok()?;
                        if !path.starts_with(home)
                            || (agent == PromptTrailAgent::Agy && path.file_name()? != AGY_FULL)
                        {
                            return None;
                        }
                        unique.insert(path.clone()).then_some(path)
                    })
                    .take(CHILD_LIMIT),
            );
        }
        if !active() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.followers.retain(|path, follower| {
            let held = paths.contains(path);
            if !held {
                self.seen.forget(follower.index);
                self.writes.forget(follower.index);
            }
            held
        });
        let mut readable = Vec::new();
        for path in &paths {
            if !active() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let result = catch_unwind(AssertUnwindSafe(|| {
                self.read_follower(path, agent, home, audit, &active)
            }));
            if matches!(result, Ok(Ok(()))) {
                readable.push(path.clone());
            } else if let Some(follower) = self.followers.remove(path) {
                self.seen.forget(follower.index);
                self.writes.forget(follower.index);
            }
        }
        Ok(Some(ReadFacts {
            paths: readable,
            writes: self.writes.newest().collect(),
        }))
    }

    fn read_follower(
        &mut self,
        path: &Path,
        agent: PromptTrailAgent,
        home: Option<&Path>,
        audit: &mut Audit,
        active: impl Fn() -> bool,
    ) -> io::Result<()> {
        let mut file = Record::open(path, audit)?;
        let follower = self.followers.entry(path.to_owned()).or_insert_with(|| {
            self.next_index += 1;
            Follower::new(agent, self.next_index)
        });
        let record = follower.index;
        let former = if follower.cursor.is_new() || file.continues(&follower.cursor, audit)? {
            None
        } else {
            self.seen.forget(record);
            *follower = Follower::new(agent, record);
            Some(self.writes.forget(record))
        };
        // A failed stream cannot evict another record's paths by emitting
        // writes before the error. Admit only writes from a completed read.
        let mut read_writes = Writes::default();
        follower.retry_pending(&mut read_writes, audit, &active);
        self.seen.select(record);
        let now = Instant::now();
        file.read(
            &mut follower.cursor,
            audit,
            active,
            16 * 1024 * 1024,
            |line, _, audit| {
                follower
                    .reader
                    .line(line, home, &mut self.seen, |path, ms| {
                        if agent == PromptTrailAgent::Agy {
                            audit.inspect();
                            if !path.is_file() {
                                if follower.pending.len() == AGY_PENDING {
                                    follower.pending.pop_front();
                                }
                                follower.pending.push_back(PendingWrite {
                                    path,
                                    ms,
                                    read_at: Instant::now(),
                                });
                                return;
                            }
                        }
                        let fact = former
                            .as_ref()
                            .and_then(|former| former.get(&path))
                            .filter(|previous| previous.ms == ms)
                            .copied()
                            .unwrap_or(WriteFact { ms, observed: now });
                        read_writes.insert(path, record, fact);
                    });
            },
        )?;
        for (path, fact) in read_writes.newest() {
            self.writes.insert(path, record, fact);
        }
        Ok(())
    }

    fn codex_children(
        &mut self,
        home: &Path,
        main: &Path,
        id: &str,
        audit: &mut Audit,
        active: impl Fn() -> bool,
    ) -> Vec<PathBuf> {
        let root = home.join(".codex/sessions");
        let first = main.parent().and_then(day_from_path);
        let today = crate::platform::local_datetime()
            .map(|local| local.date())
            .unwrap_or_else(|| OffsetDateTime::now_utc().date())
            .max(first.unwrap_or(Date::MIN));
        let days = std::iter::successors(Some(today), |day| day.previous_day())
            .take(DAYS)
            .take_while(|day| first.is_none_or(|first| *day >= first));
        let mut paths = Vec::new();
        for day in days {
            if !active() {
                return Vec::new();
            }
            let folder = root.join(format!(
                "{}/{:02}/{:02}",
                day.year(),
                u8::from(day.month()),
                day.day()
            ));
            paths.extend(regular_entries(
                &folder,
                |name| name.starts_with("rollout-") && name.ends_with(".jsonl"),
                &active,
            ));
        }
        paths.sort_unstable_by(|(left, _), (right, _)| right.cmp(left));
        let present: HashSet<_> = paths.iter().map(|(path, _)| path.as_path()).collect();
        self.headers
            .retain(|path, _| present.contains(path.as_path()));
        let mut opened = 0;
        for (path, _) in &paths {
            if !active() {
                return Vec::new();
            }
            if opened == HEADERS {
                break;
            }
            if path == main || self.headers.contains_key(path) {
                continue;
            }
            let Ok(canonical) = path.canonicalize() else {
                continue;
            };
            if !canonical.starts_with(home) {
                continue;
            }
            opened += 1;
            if let Ok(header) = codex_header(&canonical, audit, &active) {
                self.headers.insert(path.clone(), header);
            }
        }
        let mut ancestors = HashSet::from([id]);
        loop {
            let before = ancestors.len();
            for header in self.headers.values().filter_map(|header| header.0.as_ref()) {
                if !active() {
                    return Vec::new();
                }
                if ancestors.contains(header.1.as_str()) {
                    ancestors.insert(header.0.as_str());
                }
            }
            if before == ancestors.len() {
                break;
            }
        }
        paths
            .into_iter()
            .take_while(|_| active())
            .filter_map(|(path, _)| {
                let (child, parent) = self.headers.get(&path)?.0.as_ref()?;
                (child != id && ancestors.contains(parent.as_str())).then_some(path)
            })
            .collect()
    }
}

fn day_from_path(path: &Path) -> Option<Date> {
    let day = path.file_name()?.to_str()?.parse().ok()?;
    let month: u8 = path.parent()?.file_name()?.to_str()?.parse().ok()?;
    let year = path
        .parent()?
        .parent()?
        .file_name()?
        .to_str()?
        .parse()
        .ok()?;
    Date::from_calendar_date(year, Month::try_from(month).ok()?, day).ok()
}

fn claude_children(main: &Path, active: impl Fn() -> bool) -> Vec<PathBuf> {
    let Some(stem) = main.file_stem() else {
        return Vec::new();
    };
    let folder = main.with_file_name(stem).join("subagents");
    newest(regular_entries(
        &folder,
        |name| name.starts_with("agent-") && name.ends_with(".jsonl"),
        active,
    ))
}

fn agy_children(
    home: &Path,
    main: &Path,
    audit: &mut Audit,
    active: impl Fn() -> bool,
) -> Vec<PathBuf> {
    let Some(parent) = main.ancestors().nth(3) else {
        return Vec::new();
    };
    let mut pending = BTreeSet::new();
    queue_agy_metadata(parent, &mut pending, CHILD_LIMIT, &active);
    let mut visited = HashSet::from([parent.to_path_buf()]);
    let mut children = Vec::new();
    let brain = home.join(".gemini/antigravity-cli/brain");
    for remaining in (0..CHILD_LIMIT).rev() {
        if !active() {
            break;
        }
        let Some((_, path)) = pending.pop_last() else {
            break;
        };
        let Ok(path) = path.canonicalize() else {
            continue;
        };
        if !path.starts_with(home) {
            continue;
        }
        let Ok((file, size)) = open_metadata(&path, audit) else {
            continue;
        };
        if size > AGY_METADATA_LIMIT {
            continue;
        }
        let buffered = BufReader::new(Counted::header(file, audit).take(size));
        let Ok(metadata) = serde_json::from_reader::<_, AgyChild>(buffered) else {
            continue;
        };
        if !crate::agent_resume::valid_agy_conversation_id(&metadata.conversation_id) {
            continue;
        }
        let child = brain.join(metadata.conversation_id);
        if !visited.insert(child.clone()) {
            continue;
        }
        let full = child.join(".system_generated/logs").join(AGY_FULL);
        if let Ok(file) = full.symlink_metadata() {
            if file.is_file() {
                children.push((full, file.modified().ok()));
            }
        }
        queue_agy_metadata(&child, &mut pending, remaining, &active);
    }
    newest(children)
}

fn queue_agy_metadata(
    parent: &Path,
    pending: &mut BTreeSet<(Option<SystemTime>, PathBuf)>,
    remaining: usize,
    active: impl Fn() -> bool,
) {
    if remaining == 0 {
        return;
    }
    let folder = parent.join(".system_generated/subagents");
    for (path, modified) in regular_entries(&folder, |name| name.ends_with(".json"), active) {
        pending.insert((modified, path));
        if pending.len() > remaining {
            pending.pop_first();
        }
    }
}

fn regular_entries(
    folder: &Path,
    keep: impl Fn(&str) -> bool,
    active: impl Fn() -> bool,
) -> Vec<(PathBuf, Option<SystemTime>)> {
    if !active() {
        return Vec::new();
    }
    let Ok(mut entries) =
        fs::read_dir(folder).map(|entries| entries.take(MAX_RECORD_ENTRIES_SCANNED))
    else {
        return Vec::new();
    };
    let mut regular = Vec::new();
    while active() {
        let Some(entry) = entries.next() else { break };
        let Ok(entry) = entry else { continue };
        if !entry.file_name().to_str().is_some_and(&keep) {
            continue;
        }
        if let Ok(metadata) = entry.metadata() {
            if metadata.is_file() {
                regular.push((entry.path(), metadata.modified().ok()));
            }
        }
    }
    regular
}

fn newest(mut entries: Vec<(PathBuf, Option<SystemTime>)>) -> Vec<PathBuf> {
    entries.sort_unstable_by(|(left, lt), (right, rt)| (rt, right).cmp(&(lt, left)));
    entries.into_iter().map(|(path, _)| path).collect()
}

struct Header(Option<(String, String)>);

fn open_metadata(path: &Path, audit: &mut Audit) -> io::Result<(File, u64)> {
    let file = audit.open(path, true)?;
    let size = descriptor_facts(&file)?.size;
    Ok((file, size))
}

fn codex_header(path: &Path, audit: &mut Audit, active: impl Fn() -> bool) -> io::Result<Header> {
    let (file, _) = open_metadata(path, audit)?;
    let mut reader = Counted::header(file, audit);
    // A fork can put the parent's session header immediately before its own.
    for _ in 0..2 {
        let Some(line) = read_header_line(&mut reader, &active)? else {
            break;
        };
        let Ok(line) = serde_json::from_slice::<MetaLine<'_>>(&line) else {
            break;
        };
        if line.kind != "session_meta" {
            break;
        }
        let Some(payload) = line.payload else { break };
        let Ok(meta) = serde_json::from_str::<Meta>(payload.get()) else {
            continue;
        };
        let parent = meta.parent_thread_id.or_else(|| {
            let source = serde_json::from_str::<MetaSource>(meta.source?.get()).ok()?;
            Some(source.subagent.thread_spawn.parent_thread_id)
        });
        if let Some(parent) = parent {
            return Ok(Header(Some((meta.id, parent))));
        }
    }
    Ok(Header(None))
}

fn read_header_line(
    reader: &mut impl Read,
    active: impl Fn() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    // Read through the newline without prefetching a message from this rollout.
    let mut line = Vec::new();
    let mut byte = [0];
    while active() {
        reader.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            return Ok(Some(line));
        }
        if line.len() == HEADER_LINE_LIMIT {
            return Ok(None);
        }
        line.push(byte[0]);
    }
    Err(io::ErrorKind::Interrupted.into())
}

#[derive(Deserialize)]
struct MetaLine<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(borrow)]
    payload: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Meta<'a> {
    id: String,
    parent_thread_id: Option<String>,
    #[serde(borrow)]
    source: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct MetaSource {
    subagent: Subagent,
}
#[derive(Deserialize)]
struct Subagent {
    thread_spawn: Parent,
}
#[derive(Deserialize)]
struct Parent {
    parent_thread_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgyChild {
    conversation_id: String,
}
