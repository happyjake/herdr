use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use serde::Deserialize;
use serde_json::value::RawValue;
use time::{Date, Month, OffsetDateTime};

use crate::api::schema::{AgentSessionInfo, PromptTrailAgent};
use crate::prompt_trail;

use super::audit::Audit;
use super::follow::{Counted, Cursor, Line, Lines, Record};
use super::parser::{Reader, Seen};

const PATH_LIMIT: usize = 4096;
const CHILD_LIMIT: usize = 64;
const DAYS: usize = 14;
const HEADERS: usize = 512;
const AGY_FULL: &str = "transcript_full.jsonl";

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Session(AgentSessionInfo);

impl Session {
    pub(crate) fn new(session: AgentSessionInfo) -> Option<Self> {
        prompt_trail::trail_agent(&session.agent).map(|_| Self(session))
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
}

impl Follower {
    fn new(agent: PromptTrailAgent, index: usize) -> Self {
        Self {
            index,
            reader: Reader::new(agent),
            cursor: Cursor::default(),
        }
    }
}

#[derive(Default)]
pub(super) struct Records {
    main: Option<PathBuf>,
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
    pub(super) fn has_main(&self) -> bool {
        self.main.is_some()
    }

    pub(super) fn read(
        &mut self,
        session: &Session,
        home: Option<&Path>,
        audit: &mut Audit,
        active: impl Fn() -> bool,
    ) -> io::Result<Option<ReadFacts>> {
        let session = &session.0;
        let agent = prompt_trail::trail_agent(&session.agent).ok_or(io::ErrorKind::InvalidInput)?;
        let main = self
            .main
            .as_ref()
            .filter(|path| path.is_file())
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
            });
        let Some(main) = main else {
            *self = Self::default();
            return Ok(None);
        };
        self.main = Some(main.clone());
        let mut paths = vec![main.clone()];
        if let Some(home) = home {
            let children = match agent {
                PromptTrailAgent::Claude => claude_children(&main),
                PromptTrailAgent::Codex => self.codex_children(home, &main, &session.value, audit),
                PromptTrailAgent::Agy => agy_children(home, &main, audit),
                PromptTrailAgent::Pi => Vec::new(),
            };
            let mut unique = HashSet::from([main]);
            paths.extend(
                children
                    .into_iter()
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
        self.followers.retain(|path, follower| {
            let held = paths.contains(path);
            if !held {
                self.seen.forget(follower.index);
                self.writes.forget(follower.index);
            }
            held
        });
        let now = Instant::now();
        for path in &paths {
            if !active() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let mut file = Record::open(path, audit)?;
            let follower = self.followers.entry(path.clone()).or_insert_with(|| {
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
            self.seen.select(record);
            file.read(&mut follower.cursor, audit, &active, |line, audit| {
                follower
                    .reader
                    .line(line, home, &mut self.seen, |path, ms| {
                        if agent == PromptTrailAgent::Agy {
                            audit.inspect();
                            if !path.is_file() {
                                return;
                            }
                        }
                        let fact = former
                            .as_ref()
                            .and_then(|former| former.get(&path))
                            .filter(|previous| previous.ms == ms)
                            .copied()
                            .unwrap_or(WriteFact { ms, observed: now });
                        self.writes.insert(path, record, fact);
                    });
            })?;
        }
        Ok(Some(ReadFacts {
            paths,
            writes: self.writes.newest().collect(),
        }))
    }

    fn codex_children(
        &mut self,
        home: &Path,
        main: &Path,
        id: &str,
        audit: &mut Audit,
    ) -> Vec<PathBuf> {
        let root = home.join(".codex/sessions");
        let first = main.parent().and_then(day_from_path);
        let today = OffsetDateTime::now_utc()
            .date()
            .max(first.unwrap_or(Date::MIN));
        let days = std::iter::successors(Some(today), |day| day.previous_day())
            .take(DAYS)
            .take_while(|day| first.is_none_or(|first| *day >= first));
        let mut paths = Vec::new();
        for day in days {
            let folder = root.join(format!(
                "{}/{:02}/{:02}",
                day.year(),
                u8::from(day.month()),
                day.day()
            ));
            paths.extend(regular_entries(&folder, |name| {
                name.starts_with("rollout-") && name.ends_with(".jsonl")
            }));
        }
        paths.sort_unstable_by(|(left, _), (right, _)| right.cmp(left));
        let present: HashSet<_> = paths.iter().map(|(path, _)| path.as_path()).collect();
        self.headers
            .retain(|path, _| present.contains(path.as_path()));
        let mut opened = 0;
        for (path, _) in &paths {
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
            if let Ok(header) = codex_header(&canonical, audit) {
                self.headers.insert(path.clone(), header);
            }
        }
        let mut ancestors = HashSet::from([id]);
        loop {
            let before = ancestors.len();
            for header in self.headers.values().filter_map(|header| header.0.as_ref()) {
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

fn claude_children(main: &Path) -> Vec<PathBuf> {
    let Some(stem) = main.file_stem() else {
        return Vec::new();
    };
    let folder = main.with_file_name(stem).join("subagents");
    newest(regular_entries(&folder, |name| {
        name.starts_with("agent-") && name.ends_with(".jsonl")
    }))
}

fn agy_children(home: &Path, main: &Path, audit: &mut Audit) -> Vec<PathBuf> {
    let Some(parent) = main.ancestors().nth(3) else {
        return Vec::new();
    };
    let mut pending = VecDeque::from([parent.to_path_buf()]);
    let mut visited = HashSet::from([parent.to_path_buf()]);
    let mut children = Vec::new();
    let brain = home.join(".gemini/antigravity-cli/brain");
    while let Some(parent) = pending.pop_front() {
        let folder = parent.join(".system_generated/subagents");
        for (path, _) in regular_entries(&folder, |name| name.ends_with(".json")) {
            let Ok(path) = path.canonicalize() else {
                continue;
            };
            if !path.starts_with(home) {
                continue;
            }
            let Ok(file) = audit.open(&path, true) else {
                continue;
            };
            let bounded = file.take(16 * 1024 * 1024);
            let Ok(metadata) = serde_json::from_reader::<_, AgyChild>(Counted::new(bounded, audit))
            else {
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
            pending.push_back(child);
        }
    }
    newest(children)
}

fn regular_entries(
    folder: &Path,
    keep: impl Fn(&str) -> bool,
) -> Vec<(PathBuf, Option<SystemTime>)> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            if !keep(entry.file_name().to_str()?) {
                return None;
            }
            let metadata = entry.metadata().ok()?;
            metadata
                .is_file()
                .then(|| (entry.path(), metadata.modified().ok()))
        })
        .collect()
}

fn newest(mut entries: Vec<(PathBuf, Option<SystemTime>)>) -> Vec<PathBuf> {
    entries.sort_unstable_by(|(left, lt), (right, rt)| (rt, right).cmp(&(lt, left)));
    entries.into_iter().map(|(path, _)| path).collect()
}

struct Header(Option<(String, String)>);

fn codex_header(path: &Path, audit: &mut Audit) -> io::Result<Header> {
    let file = audit.open(path, true)?;
    let mut lines = Lines::new(Counted::new(file, audit), false);
    let mut relation = None;
    // A fork can put the parent's session header immediately before its own.
    for _ in 0..2 {
        if lines.next()? == Line::End {
            return relation
                .map(|relation| Header(Some(relation)))
                .ok_or(io::ErrorKind::UnexpectedEof.into());
        }
        let Ok(line) = serde_json::from_slice::<MetaLine<'_>>(&lines.line) else {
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
            relation = Some((meta.id, parent));
        }
    }
    Ok(Header(relation))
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
