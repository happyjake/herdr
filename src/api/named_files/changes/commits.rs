//! The newest commits of a checkout's default branch, and one commit's card.
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use crate::api::schema::{
    ChangeCheckout, ChangeListReason, CommitCard, CommitCardResult, LandedCommit, PaneCommit,
    PaneCommitCardParams, PaneCommits, PaneCommitsParams, ResponseResult,
};
use crate::api::ApiRequestSender;
use crate::platform::named_file::Facts;

use super::super::{Listing, SharedNamedFiles};
use super::checkout::{ms, required, Answer, Query, Work};
use super::git_lane::{Command, Git, Ready, Submission};
use super::repository::Repository;
use super::search::{history::Head, index, Hold};
use super::{
    checkout_id, chosen_checkout, failure, lookup_pane, remaining, reply, Context, PrepareError,
    HOLD, RETRY_MS,
};

const LANDED: usize = 30;
const SUBJECT_CHARS: usize = 200;
const MESSAGE_BYTES: usize = 65_536;
pub(super) const ORIGIN_URL_BYTES: usize = 4 * 1024;
const COMMITS_PER_PANE: usize = 2_048;
const KEPT_PER_REPOSITORY: usize = 512;
const KEPT_REPOSITORIES: usize = 64;
const PATHS_THEN: usize = 4_096;

// Commit ids are unique across panes, so one pane's id is unknown to another.
static NEXT_COMMIT: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
pub(super) struct CommitEntry {
    pub(super) root: PathBuf,
    pub(super) checked_repo: Repository,
    pub(super) oid: String,
    short: String,
    subject: String,
    pub(super) at: i64,
    pub(super) files: Option<(Option<ObjectStamp>, Arc<super::commit_files::Files>)>,
    used: u64,
}

/// The commit ids a pane was given, least recently used out first.
#[derive(Debug, Default)]
pub(in crate::api::named_files) struct CommitTable {
    ids: HashMap<String, CommitEntry>,
    by_commit: HashMap<(PathBuf, String), String>,
    named_by_repository: HashMap<(PathBuf, String), String>,
    pinned_names: HashSet<String>,
    // The path a file of a checkout had in a commit, as the line or history
    // answer that gave the commit's id read it: (id, checkout, today's path).
    paths_then: HashMap<(String, PathBuf, PathBuf), PathBuf>,
    sequence: u64,
}

/// A commit the table gives an id to, with the path a file had in it.
pub(super) struct Given<'a> {
    pub(super) commit: &'a Commit,
    pub(super) path_then: Option<(&'a Path, &'a Path)>,
}

impl CommitTable {
    fn publish(&mut self, repo: &Repository, commits: &[Commit]) -> Vec<String> {
        let given: Vec<_> = commits
            .iter()
            .map(|commit| Given {
                commit,
                path_then: None,
            })
            .collect();
        self.give(repo, &given, true)
    }

    /// Gives each commit its id. `display` replaces the short name and
    /// subject a held id shows; otherwise a held id keeps them.
    pub(super) fn give(
        &mut self,
        repo: &Repository,
        commits: &[Given<'_>],
        display: bool,
    ) -> Vec<String> {
        let root = &repo.root;
        let mut paths = Vec::new();
        let mut given = Vec::with_capacity(commits.len());
        for Given { commit, path_then } in commits {
            self.sequence += 1;
            let key = (root.to_path_buf(), commit.oid.clone());
            let id = if let Some(id) = self.known_id(repo, &commit.oid) {
                id.clone()
            } else {
                let id = format!("k_{:x}", NEXT_COMMIT.fetch_add(1, Ordering::Relaxed));
                self.by_commit.insert(key, id.clone());
                id
            };
            let used = self.sequence;
            self.ids
                .entry(id.clone())
                .and_modify(|entry| {
                    entry.used = used;
                    if entry.root == *root && entry.checked_repo != *repo {
                        entry.checked_repo = repo.clone();
                        entry.files = None;
                    }
                    if display {
                        entry.short.clone_from(&commit.short);
                        entry.subject.clone_from(&commit.subject);
                        entry.at = commit.at;
                    }
                })
                .or_insert_with(|| CommitEntry {
                    root: root.to_path_buf(),
                    checked_repo: repo.clone(),
                    oid: commit.oid.clone(),
                    short: commit.short.clone(),
                    subject: commit.subject.clone(),
                    at: commit.at,
                    files: None,
                    used,
                });
            if let Some((today, then)) = path_then {
                let key = (id.clone(), root.to_path_buf(), today.to_path_buf());
                paths.push((key, then.to_path_buf()));
            }
            given.push(id);
        }
        // The table is emptied before an answer's paths, never among them,
        // and only for paths it does not hold yet.
        let held = |key| self.paths_then.contains_key(key);
        let new = paths.iter().filter(|(key, _)| !held(key)).count();
        if self.paths_then.len() + new > PATHS_THEN {
            self.paths_then.clear();
        }
        self.paths_then.extend(paths);
        self.evict(&given.iter().map(String::as_str).collect());
        given
    }

    /// The path the file at `today` of the checkout at `root` had in the
    /// commit `id`, when an answer that gave this pane the id read it.
    pub(super) fn path_then(&self, id: &str, root: &Path, today: &Path) -> Option<PathBuf> {
        self.paths_then
            .get(&(id.to_owned(), root.to_path_buf(), today.to_path_buf()))
            .cloned()
    }

    /// The short name and subject this pane was shown for a commit.
    pub(super) fn display(&self, id: &str) -> Option<(String, String, i64)> {
        let entry = self.ids.get(id)?;
        Some((entry.short.clone(), entry.subject.clone(), entry.at))
    }

    fn evict(&mut self, spared: &HashSet<&str>) {
        let excess = self.ids.len().saturating_sub(COMMITS_PER_PANE);
        if excess == 0 {
            return;
        }
        let mut oldest: Vec<_> = self
            .ids
            .iter()
            .filter(|(id, _)| !spared.contains(id.as_str()) && !self.pinned_names.contains(*id))
            .map(|(id, entry)| (entry.used, id.clone()))
            .collect();
        oldest.sort_unstable();
        let mut evicted = HashSet::new();
        for (_, id) in oldest.into_iter().take(excess) {
            if let Some(entry) = self.ids.remove(&id) {
                self.by_commit.remove(&(entry.root, entry.oid));
            }
            evicted.insert(id);
        }
        self.named_by_repository
            .retain(|_, id| !evicted.contains(id));
        if !self.paths_then.is_empty() {
            self.paths_then.retain(|(id, ..), _| !evicted.contains(id));
        }
    }

    pub(super) fn lookup(&mut self, id: &str) -> Option<CommitEntry> {
        self.sequence += 1;
        let entry = self.ids.get_mut(id)?;
        entry.used = self.sequence;
        Some(entry.clone())
    }

    pub(super) fn remember_named(&mut self, id: &str) {
        if let Some(entry) = self.ids.get(id) {
            self.named_by_repository.insert(
                (entry.checked_repo.common_dir.clone(), entry.oid.clone()),
                id.to_owned(),
            );
            self.pinned_names.insert(id.to_owned());
        }
    }

    pub(super) fn unpin_named(&mut self, id: &str) {
        self.pinned_names.remove(id);
    }

    pub(super) fn keep_files(
        &mut self,
        repo: &Repository,
        oid: &str,
        stamp: Option<ObjectStamp>,
        files: Arc<super::commit_files::Files>,
    ) {
        let Some(id) = self.known_id(repo, oid).cloned() else {
            return;
        };
        if let Some(entry) = self.ids.get_mut(&id) {
            entry.files = Some((stamp, files));
        }
    }

    fn known_id(&self, repo: &Repository, oid: &str) -> Option<&String> {
        self.named_by_repository
            .get(&(repo.common_dir.clone(), oid.to_owned()))
            .or_else(|| self.by_commit.get(&(repo.root.clone(), oid.to_owned())))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Commit {
    pub(super) oid: String,
    pub(super) short: String,
    pub(super) subject: String,
    pub(super) at: i64,
}

pub(super) struct Landed {
    commits: Vec<Commit>,
    more: bool,
    took_ms: u64,
}

/// Reads the newest commits of `branch` at `tip`, first parents only.
pub(super) fn landed(
    git: &Git<'_>,
    repo: &Repository,
    branch: &str,
    tip: &Head,
) -> io::Result<Answer> {
    let start = Instant::now();
    let revision = tip.revision(branch);
    let args = [OsStr::new(&revision), OsStr::new("--")];
    let output = required(git, &repo.root, Command::Landed, &args, None)?;
    let mut commits = parse_log(&output)?;
    let more = commits.len() > LANDED;
    commits.truncate(LANDED);
    Ok(Answer::Landed(Box::new(Landed {
        commits,
        more,
        took_ms: ms(start.elapsed()),
    })))
}

fn parse_log(output: &[u8]) -> io::Result<Vec<Commit>> {
    let mut commits = Vec::new();
    for record in output.split(|&byte| byte == 0) {
        let record = record.strip_prefix(b"\n").unwrap_or(record);
        if record.is_empty() {
            continue;
        }
        let mut fields = record.splitn(4, |&byte| byte == 0x1f);
        let mut next = || fields.next().ok_or_else(super::checkout::invalid);
        let oid = super::checkout::oid(next()?)?.to_owned();
        let short = String::from_utf8_lossy(next()?).into_owned();
        let at = std::str::from_utf8(next()?)
            .ok()
            .and_then(|at| at.parse().ok())
            .ok_or_else(super::checkout::invalid)?;
        let subject = cut_subject(&String::from_utf8_lossy(next()?));
        commits.push(Commit {
            oid,
            short,
            subject,
            at,
        });
    }
    Ok(commits)
}

pub(super) fn cut_subject(subject: &str) -> String {
    if subject.chars().count() <= SUBJECT_CHARS {
        return subject.to_owned();
    }
    let mut cut: String = subject.chars().take(SUBJECT_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// What a card still needs from git.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api::named_files::changes) struct CardQuery {
    oid: String,
    message: bool,
    landed: Option<String>,
    // The inputs the parts read hold for, so the job keeps them when it ends.
    stamp: Option<ObjectStamp>,
    tip: Head,
}

#[derive(Clone)]
pub(in crate::api::named_files::changes) struct CardParts {
    message: Option<Message>,
    landed: Option<bool>,
}

#[derive(Clone)]
struct Message {
    text: String,
    truncated: bool,
}

/// Reads the message and its relationship to the default branch.
pub(super) fn card(git: &Git<'_>, repo: &Repository, query: &CardQuery) -> io::Result<Answer> {
    let root = &repo.root;
    let message = if query.message {
        let args = [OsStr::new(&query.oid)];
        match required(git, root, Command::Message, &args, None) {
            Ok(bytes) => Some(message(&bytes)),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return Ok(Answer::CommitGone)
            }
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    let landed = match &query.landed {
        Some(branch) => {
            let revision = query.tip.revision(branch);
            let args = [OsStr::new(&query.oid), OsStr::new(&revision)];
            match git.output(root, Command::IsAncestor, &args, None) {
                Ok(answer) => Some(answer.is_some()),
                // The commit is gone, or the branch moved on mid-read.
                Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                    return Ok(Answer::CommitGone)
                }
                Err(error) => return Err(error),
            }
        }
        None => None,
    };
    Ok(Answer::Card(Box::new(CardParts { message, landed })))
}

/// The message of a commit object: the text after its header, with bytes
/// that are not UTF-8 replaced, cut to the byte bound at a line end (at the
/// last whole character when no line end lies inside it).
fn message(object: &[u8]) -> Message {
    let body = object
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .map_or(&[][..], |at| &object[at + 2..]);
    // Replacing never shortens the text: what lies past the bound's last
    // character is never needed.
    let read = &body[..body.len().min(MESSAGE_BYTES + 4)];
    let text = String::from_utf8_lossy(read);
    if text.len() <= MESSAGE_BYTES {
        return Message {
            text: text.into_owned(),
            truncated: false,
        };
    }
    let mut end = MESSAGE_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let end = text[..end].rfind('\n').map_or(end, |at| at + 1);
    Message {
        text: text[..end].to_owned(),
        truncated: true,
    }
}

/// The owner and name of a GitHub issue tracker.
pub(super) struct IssueRepository(String);

impl IssueRepository {
    pub(super) fn base(&self) -> String {
        format!("https://github.com/{}/issues/", self.0)
    }
}

/// Resolve the GitHub repository named by an origin URL.
pub(super) fn issue_repository(url: &str) -> Option<IssueRepository> {
    if url.len() > ORIGIN_URL_BYTES
        || url.bytes().any(|byte| byte.is_ascii_control())
        || url.chars().any(char::is_whitespace)
    {
        return None;
    }
    let path = if let Some((scheme, rest)) = url.split_once("://") {
        if !["https", "http", "git", "ssh", "git+ssh", "ssh+git"]
            .iter()
            .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
        {
            return None;
        }
        let (authority, suffix) = rest.split_at(rest.find(['/', '?', '#'])?);
        let path = suffix.strip_prefix('/')?;
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let host = match host.rsplit_once(':') {
            Some((host, port))
                if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                host
            }
            Some(_) => return None,
            None => host,
        };
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        path
    } else {
        // The scp-like form: [user@]github.com:owner/name
        let (authority, path) = url.split_once(':')?;
        if authority.contains(['/', '?', '#']) {
            return None;
        }
        let host = match authority.split_once('@') {
            Some((user, host)) if !user.is_empty() && !host.contains('@') => host,
            Some(_) => return None,
            None => authority,
        };
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        path
    };
    let path = path.strip_suffix('/').unwrap_or(path);
    let (owner, name) = path.split_once('/')?;
    github_repository(owner, name)
}

fn github_repository(owner: &str, name: &str) -> Option<IssueRepository> {
    let name = name.strip_suffix(".git").unwrap_or(name);
    (owner.len() <= 39 && name.len() <= 100 && github_segment(owner) && github_segment(name))
        .then(|| IssueRepository(format!("{owner}/{name}")))
}

fn github_segment(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

pub(super) fn configured_issue_repository(value: &str) -> Option<IssueRepository> {
    let (owner, name) = value.trim().split_once('/')?;
    if owner.starts_with(['.', '-']) {
        return None;
    }
    github_repository(owner, name)
}

/// The card answers the server keeps, each with the inputs it holds for.
#[derive(Default)]
pub(in crate::api::named_files::changes) struct Cards {
    repositories: Mutex<HashMap<PathBuf, Kept>>,
}

#[derive(Default)]
struct Kept {
    messages: HashMap<String, (ObjectStamp, Message)>,
    landed: HashMap<(String, String), bool>,
}

/// The files a commit's object is read from: its loose file and the packs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ObjectStamp(Option<Facts>, Option<(std::time::SystemTime, u64)>);

impl ObjectStamp {
    pub(super) fn read(repo: &Repository, oid: &str) -> Option<Self> {
        let (folder, file) = oid.split_at_checked(2)?;
        let loose = index::facts(&repo.objects.join(folder).join(file)).ok()?;
        let packs = repo.objects.join("pack").symlink_metadata().ok();
        let packs = packs.map(|meta| Some((meta.modified().ok()?, meta.len())));
        Some(Self(loose, packs.flatten()))
    }
}

struct Needed {
    query: CardQuery,
    have: CardParts,
}

impl Cards {
    fn needed(&self, repo: &Repository, oid: &str, branch: Option<&str>, tip: &Head) -> Needed {
        let stamp = ObjectStamp::read(repo, oid);
        let repositories = self
            .repositories
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let kept = repositories.get(&repo.common_dir);
        let message = kept
            .and_then(|kept| kept.messages.get(oid))
            .filter(|(kept, _)| stamp.as_ref() == Some(kept))
            .map(|(_, message)| message.clone());
        let landed = match (branch, tip) {
            (None, _) => Some(false),
            (Some(_), Head::Object(tip)) => kept
                .and_then(|kept| kept.landed.get(&(oid.to_owned(), tip.clone())))
                .copied(),
            // A tip the ref store cannot witness is read again each time.
            (Some(_), _) => None,
        };
        Needed {
            query: CardQuery {
                oid: oid.to_owned(),
                message: message.is_none(),
                landed: landed
                    .is_none()
                    .then(|| branch.map(str::to_owned))
                    .flatten(),
                stamp,
                tip: tip.clone(),
            },
            have: CardParts { message, landed },
        }
    }

    /// Keeps what a card job read, when the job ends.
    pub(super) fn keep(&self, repo: &Repository, query: &CardQuery, parts: &CardParts) {
        let mut repositories = self
            .repositories
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let kept = Self::repository(&mut repositories, repo);
        if let (Some(message), Some(stamp)) = (&parts.message, &query.stamp) {
            if kept.messages.len() >= KEPT_PER_REPOSITORY {
                kept.messages.clear();
            }
            kept.messages
                .insert(query.oid.clone(), (stamp.clone(), message.clone()));
        }
        if let (Some(landed), Some(_), Head::Object(tip)) =
            (parts.landed, &query.landed, &query.tip)
        {
            if kept.landed.len() >= KEPT_PER_REPOSITORY {
                kept.landed.clear();
            }
            kept.landed.insert((query.oid.clone(), tip.clone()), landed);
        }
    }

    fn repository<'a>(
        repositories: &'a mut HashMap<PathBuf, Kept>,
        repo: &Repository,
    ) -> &'a mut Kept {
        if !repositories.contains_key(&repo.common_dir) && repositories.len() >= KEPT_REPOSITORIES {
            repositories.clear();
        }
        repositories.entry(repo.common_dir.clone()).or_default()
    }
}

/// Why a checkout's facts were not learned.
pub(super) enum NoFacts {
    /// Not within the hold: asked again, they can be.
    Pending,
    GitFailed(u64),
    RepositoryRefused,
}

/// The checkout's facts from a request for them, waited for within the hold.
/// A job that already read them is not waited for to its end.
pub(super) fn facts_of(submission: &Submission, hold: Hold<'_>) -> Result<ChangeCheckout, NoFacts> {
    let told = |ready: &Ready| match ready.answer.as_ref() {
        Answer::Identified(checkout) => Ok((**checkout).clone()),
        Answer::Listed(report) => Ok(report.checkout.clone()),
        Answer::GitFailed(took) => Err(NoFacts::GitFailed(*took)),
        Answer::RepositoryRefused => Err(NoFacts::RepositoryRefused),
        _ => Err(NoFacts::Pending),
    };
    if let Some(kept) = &submission.kept {
        return told(kept);
    }
    let Some(flight) = &submission.flight else {
        return Err(NoFacts::Pending);
    };
    hold.wait(|step| {
        match (
            flight.wait(step).map(|ready| told(&ready)),
            flight.checkout(),
        ) {
            // Facts read before git failed still hold. A refusal ends them.
            (None | Some(Err(NoFacts::GitFailed(_))), Some(checkout)) => Some(Ok(checkout.clone())),
            // A work list reads more than this checkout, so its failure is
            // not this one's. The next request asks for the facts alone.
            (Some(Err(_)), _) if flight.is_work_list() => Some(Err(NoFacts::Pending)),
            (told, _) => told,
        }
    })
    .unwrap_or(Err(NoFacts::Pending))
}

/// Learns the checkout's facts, kept or by a job waited for within the hold.
pub(super) fn checkout_facts(
    shared: &SharedNamedFiles,
    listing: &Arc<Listing>,
    context: &Context,
    repo: &Repository,
    deadline: Instant,
) -> Result<ChangeCheckout, NoFacts> {
    if let Some(checkout) = shared.changes.known_checkout(repo) {
        return Ok(checkout);
    }
    let submission = shared.changes.submit(Work {
        checkout_id: checkout_id(&repo.root),
        repo: repo.clone(),
        query: Query::Identify,
        listing: listing.clone(),
        owner: context.table.clone(),
        access: shared.access.clone(),
    });
    let hold = Hold {
        deadline,
        cancelled: &|| false,
    };
    submission.map_or(Err(NoFacts::Pending), |submission| {
        facts_of(&submission, hold)
    })
}

pub(super) fn wait(submission: Option<Submission>, deadline: Instant) -> Option<(Ready, bool)> {
    let submission = submission?;
    if let Some(kept) = submission.kept {
        return Some((kept, true));
    }
    submission
        .flight?
        .wait(remaining(deadline))
        .map(|ready| (ready, false))
}

fn pending_commits(id: String, checkout: Option<ChangeCheckout>) -> String {
    reply(
        id,
        ResponseResult::PaneCommits(PaneCommits {
            checkout,
            landed: None,
            more: None,
            partial: true,
            age_ms: 0,
            took_ms: 0,
            retry_ms: Some(RETRY_MS),
            reason: None,
        }),
    )
}

fn no_commits(id: String, reason: ChangeListReason) -> String {
    reply(
        id,
        ResponseResult::PaneCommits(PaneCommits {
            checkout: None,
            landed: Some(Vec::new()),
            more: Some(false),
            partial: false,
            age_ms: 0,
            took_ms: 0,
            retry_ms: None,
            reason: Some(reason),
        }),
    )
}

pub(in crate::api) fn handle_commits(
    id: String,
    params: PaneCommitsParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let deadline = Instant::now() + HOLD;
    let listing = shared.current();
    if !listing.config.enabled {
        return failure(id, "named_files_off");
    }
    let resolver = {
        let listing = listing.clone();
        let api_tx = api_tx.clone();
        let id = id.clone();
        move || {
            let context = lookup_pane(id, params.pane_id, &api_tx)?;
            let table = context
                .table
                .upgrade()
                .filter(|table| !table.is_retired())
                .ok_or(PrepareError::Error("pane_not_found"))?;
            let policy = listing.policy.get().ok_or(PrepareError::Pending)?;
            let (repo, _) = chosen_checkout(
                &context,
                &table,
                params.checkout_id.as_deref(),
                &policy.policy,
            )?;
            Ok((context, table, repo))
        }
    };
    let Some(receiver) = shared.changes.resolve(resolver) else {
        return failure(id, "changes_busy");
    };
    let (context, table, repo) = match receiver.recv_timeout(remaining(deadline)) {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(PrepareError::NoCheckout(reason))) => return no_commits(id, reason),
        Ok(Err(PrepareError::RepositoryRefused)) => {
            return no_commits(id, ChangeListReason::NoCheckout)
        }
        Ok(Err(PrepareError::Api(response))) => return response,
        Ok(Err(PrepareError::Error(code))) => return failure(id, code),
        Ok(Err(PrepareError::Pending)) | Err(_) => return pending_commits(id, None),
    };
    let checkout = match checkout_facts(shared, &listing, &context, &repo, deadline) {
        Ok(checkout) => checkout,
        Err(NoFacts::Pending) => return pending_commits(id, None),
        Err(NoFacts::GitFailed(_)) => return no_commits(id, ChangeListReason::GitFailed),
        Err(NoFacts::RepositoryRefused) => return no_commits(id, ChangeListReason::NoCheckout),
    };
    let Some(branch) = checkout.default_branch.clone() else {
        return reply(
            id,
            ResponseResult::PaneCommits(PaneCommits {
                checkout: Some(checkout),
                landed: Some(Vec::new()),
                more: Some(false),
                partial: false,
                age_ms: 0,
                took_ms: 0,
                retry_ms: None,
                reason: None,
            }),
        );
    };
    let Ok(tip) = Head::branch(&repo, &branch) else {
        return no_commits(id, ChangeListReason::GitFailed);
    };
    let submission = shared.changes.submit(Work {
        checkout_id: checkout_id(&repo.root),
        repo: repo.clone(),
        query: Query::Landed { branch, tip },
        listing: listing.clone(),
        owner: context.table.clone(),
        access: shared.access.clone(),
    });
    let Some((ready, cached)) = wait(submission, deadline) else {
        return pending_commits(id, Some(checkout));
    };
    if table.is_retired() {
        return failure(id, "pane_not_found");
    }
    if !shared.current().config.enabled {
        return failure(id, "named_files_off");
    }
    match ready.answer.as_ref() {
        Answer::Landed(landed) => {
            let ids = table
                .commits
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .publish(&repo, &landed.commits);
            let commits = landed
                .commits
                .iter()
                .zip(ids)
                .map(|(commit, id)| LandedCommit {
                    id,
                    short: commit.short.clone(),
                    subject: commit.subject.clone(),
                    at: commit.at,
                })
                .collect();
            reply(
                id,
                ResponseResult::PaneCommits(PaneCommits {
                    checkout: Some(checkout),
                    landed: Some(commits),
                    more: Some(landed.more),
                    partial: false,
                    age_ms: if cached {
                        ms(ready.finished.elapsed())
                    } else {
                        0
                    },
                    took_ms: landed.took_ms,
                    retry_ms: None,
                    reason: None,
                }),
            )
        }
        Answer::GitFailed(_) => no_commits(id, ChangeListReason::GitFailed),
        Answer::RepositoryRefused => no_commits(id, ChangeListReason::NoCheckout),
        _ => pending_commits(id, Some(checkout)),
    }
}

fn pending_card(id: String, commit: String) -> String {
    reply(
        id,
        ResponseResult::PaneCommit(PaneCommit {
            id: commit,
            result: CommitCardResult::Pending {
                pending: true,
                retry_ms: RETRY_MS,
            },
        }),
    )
}

pub(in crate::api) fn handle_commit_card(
    id: String,
    params: PaneCommitCardParams,
    api_tx: &ApiRequestSender,
    shared: &SharedNamedFiles,
) -> String {
    let deadline = Instant::now() + HOLD;
    let listing = shared.current();
    if !listing.config.enabled {
        return failure(id, "named_files_off");
    }
    let commit = params.id.clone();
    let resolver = {
        let listing = listing.clone();
        let api_tx = api_tx.clone();
        let id = id.clone();
        move || {
            let context = lookup_pane(id, params.pane_id, &api_tx)?;
            let table = context
                .table
                .upgrade()
                .filter(|table| !table.is_retired())
                .ok_or(PrepareError::Error("pane_not_found"))?;
            let entry = table
                .commits
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .lookup(&params.id)
                .ok_or(PrepareError::Error("commit_unknown"))?;
            let policy = listing.policy.get().ok_or(PrepareError::Pending)?;
            let repo =
                super::named_commits::reached_commit(&table, &context, &entry, &policy.policy)
                    .ok_or(PrepareError::Error("commit_unknown"))?;
            Ok((context, table, entry, repo))
        }
    };
    let Some(receiver) = shared.changes.resolve(resolver) else {
        return failure(id, "changes_busy");
    };
    let (context, table, entry, repo) = match receiver.recv_timeout(remaining(deadline)) {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(PrepareError::Api(response))) => return response,
        Ok(Err(PrepareError::Error(code))) => return failure(id, code),
        Ok(Err(_)) | Err(_) => return pending_card(id, commit),
    };
    let checkout = match checkout_facts(shared, &listing, &context, &repo, deadline) {
        Ok(checkout) => checkout,
        Err(NoFacts::Pending) => return pending_card(id, commit),
        Err(NoFacts::GitFailed(_)) => return failure(id, "git_failed"),
        Err(NoFacts::RepositoryRefused) => return failure(id, "commit_gone"),
    };
    let branch = checkout.default_branch.as_deref();
    let tip = match branch.map(|branch| Head::branch(&repo, branch)) {
        Some(Ok(tip)) => tip,
        Some(Err(_)) => return failure(id, "git_failed"),
        None => Head::Unborn,
    };
    let needed = shared.changes.cards.needed(&repo, &entry.oid, branch, &tip);
    let mut parts = needed.have.clone();
    let needs_git = needed.query.message || needed.query.landed.is_some();
    let submission = needs_git
        .then(|| {
            shared.changes.submit(Work {
                checkout_id: checkout_id(&repo.root),
                repo: repo.clone(),
                query: Query::Card(Box::new(needed.query.clone())),
                listing: listing.clone(),
                owner: context.table.clone(),
                access: shared.access.clone(),
            })
        })
        .flatten();
    let tracker = shared.changes.trackers.lookup(&listing, &repo.root, true);
    if needs_git {
        let Some((ready, _)) = wait(submission, deadline) else {
            return pending_card(id, commit);
        };
        match ready.answer.as_ref() {
            // The job kept what it read when it ended.
            Answer::Card(read) => {
                parts.message = parts.message.or_else(|| read.message.clone());
                parts.landed = parts.landed.or(read.landed);
            }
            Answer::CommitGone => return failure(id, "commit_gone"),
            Answer::GitFailed(_) => return failure(id, "git_failed"),
            Answer::RepositoryRefused => return failure(id, "commit_gone"),
            _ => return pending_card(id, commit),
        }
    }
    let (Some(message), Some(landed)) = (parts.message, parts.landed) else {
        return pending_card(id, commit);
    };
    let issue_base = tracker.wait(&listing);
    if table.is_retired() {
        return failure(id, "pane_not_found");
    }
    if !Arc::ptr_eq(&listing, &shared.current()) {
        return if shared.enabled() {
            pending_card(id, commit)
        } else {
            failure(id, "named_files_off")
        };
    }
    reply(
        id,
        ResponseResult::PaneCommit(PaneCommit {
            id: commit,
            result: CommitCardResult::Ready(Box::new(CommitCard {
                short: entry.short,
                subject: entry.subject,
                message: message.text,
                truncated: message.truncated,
                at: entry.at,
                landed,
                issue_base,
            })),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_issue_tracker_accepts_one_owner_and_name() {
        let base = |value: &str| configured_issue_repository(value).map(|repo| repo.base());
        assert_eq!(
            base(" \tExample-Owner_1/Example.name.git\n "),
            Some("https://github.com/Example-Owner_1/Example.name/issues/".into())
        );
        for invalid in [
            "",
            "  ",
            "Owner",
            "/Name",
            "Owner/",
            "Owner/Name/Extra",
            "Owner/Name\nOther/Repo",
            "https://github.com/Owner/Name",
            "./Name",
            "../Name",
            ".Owner/Name",
            "-Owner/Name",
            "Owner/.",
            "Owner/..",
            "Owner/.git",
            "Owner/..git",
            "Owner /Name",
            "Owner/Náme",
            "Owner/Name?query",
        ] {
            assert_eq!(base(invalid), None, "{invalid:?}");
        }
        let owner = "a".repeat(39);
        let name = "b".repeat(100);
        assert_eq!(
            base(&format!("{owner}/{name}.git")),
            Some(format!("https://github.com/{owner}/{name}/issues/"))
        );
        assert_eq!(base(&format!("a{owner}/{name}")), None);
        assert_eq!(base(&format!("{owner}/b{name}.git")), None);
    }

    #[test]
    fn issue_base_is_built_from_a_github_origin_only() {
        let base = |url| issue_repository(url).map(|repo| repo.base());
        let expected = Some("https://github.com/o/n/issues/".to_owned());
        for url in [
            "https://github.com/o/n.git",
            "https://github.com/o/n",
            "https://github.com/o/n/",
            "https://user:token@github.com/o/n.git",
            "https://GitHub.com:443/o/n",
            "http://github.com/o/n",
            "git://github.com/o/n.git",
            "ssh://git@github.com/o/n.git",
            "ssh://git@github.com:22/o/n.git",
            "git+ssh://git@github.com/o/n.git",
            "git@github.com:o/n.git",
            "github.com:o/n",
        ] {
            assert_eq!(base(url), expected, "{url}");
        }
        for url in [
            "https://gitlab.com/o/n.git",
            "https://github.com.evil.example/o/n",
            "https://evil.example/github.com/o/n",
            "https://github.com/o/n/extra",
            "https://github.com/o",
            "https://github.com/o/n?x=1",
            "https://github.com/../n",
            "/srv/git/n.git",
            "file:///srv/github.com/o/n",
            "git@github.com:o/n/x.git",
            "",
        ] {
            assert_eq!(base(url), None, "{url}");
        }
    }

    #[test]
    fn subjects_are_cut_to_two_hundred_characters() {
        assert_eq!(cut_subject("short"), "short");
        let exact = "é".repeat(200);
        assert_eq!(cut_subject(&exact), exact);
        let cut = cut_subject(&"é".repeat(201));
        assert_eq!(cut.chars().count(), 200);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn messages_are_cut_at_a_line_end_within_the_bound() {
        let mut object = b"tree x\ncommitter a <b> 1 +0000\n\n".to_vec();
        object.extend(b"line\n".repeat(20_000));
        let cut = message(&object);
        assert!(cut.truncated && cut.text.len() <= MESSAGE_BYTES);
        assert!(cut.text.ends_with('\n'));
        let mut invalid = b"tree x\n\n".to_vec();
        invalid.extend([0xff; 30_000]);
        invalid.push(b'\n');
        let cut = message(&invalid);
        assert!(cut.text.len() <= MESSAGE_BYTES);
        let whole = message(b"tree x\n\nsubject\n\nbody\n");
        assert_eq!(whole.text, "subject\n\nbody\n");
        assert!(!whole.truncated);
    }

    #[test]
    fn replaced_bytes_are_cut_on_a_character_and_say_the_message_was_cut() {
        // No line end inside the bound: the cut falls on the last whole
        // replacement character.
        let mut no_line = b"tree x\n\n".to_vec();
        no_line.extend([0xff; 30_000]);
        no_line.push(b'\n');
        let cut = message(&no_line);
        assert!(cut.truncated);
        assert_eq!(cut.text.len(), MESSAGE_BYTES - MESSAGE_BYTES % 3);
        assert!(cut.text.chars().all(|ch| ch == char::REPLACEMENT_CHARACTER));
        // The text ends inside a character and holds an early line end.
        let mut subject = b"tree x\n\nSubject\n\n".to_vec();
        subject.extend([0xff; 30_000]);
        let cut = message(&subject);
        assert!(cut.truncated);
        assert_eq!(cut.text, "Subject\n\n");
        // Text that only grows past the bound by replacement is cut too.
        let mut grown = b"tree x\n\n".to_vec();
        grown.extend(b"line\n".repeat(13_000));
        grown.extend([0xff; 400]);
        grown.extend(b"\r\n");
        assert!(grown.len() - 8 <= MESSAGE_BYTES);
        let cut = message(&grown);
        assert!(cut.truncated && cut.text.len() <= MESSAGE_BYTES);
        assert!(cut.text.ends_with('\n'));
    }

    #[test]
    fn a_message_of_exactly_the_bound_is_whole() {
        let mut object = b"tree x\n\n".to_vec();
        let body = "é".repeat(MESSAGE_BYTES / 2);
        object.extend(body.as_bytes());
        assert_eq!(body.len(), MESSAGE_BYTES);
        let whole = message(&object);
        assert!(!whole.truncated);
        assert_eq!(whole.text, body);
    }

    #[test]
    fn the_commit_table_is_bounded_and_spares_the_ids_just_given() {
        let mut table = CommitTable::default();
        let commits = |range: std::ops::Range<usize>| -> Vec<Commit> {
            range
                .map(|n| Commit {
                    oid: format!("{n:040x}"),
                    short: String::new(),
                    subject: String::new(),
                    at: 0,
                })
                .collect()
        };
        let repo = Repository::for_test(Path::new("checkout"));
        let first = table.publish(&repo, &commits(0..COMMITS_PER_PANE));
        // Using an old id keeps it.
        assert!(table.lookup(&first[0]).is_some());
        let again = table.publish(&repo, &commits(COMMITS_PER_PANE..COMMITS_PER_PANE + 2));
        assert_eq!(table.ids.len(), COMMITS_PER_PANE);
        assert!(table.lookup(&first[0]).is_some());
        assert!(table.lookup(&first[1]).is_none() && table.lookup(&first[2]).is_none());
        assert!(again.iter().all(|id| table.lookup(id).is_some()));
        // The same commit keeps its id.
        let same = table.publish(&repo, &commits(COMMITS_PER_PANE..COMMITS_PER_PANE + 1));
        assert_eq!(same[0], again[0]);
    }

    #[test]
    fn the_paths_of_one_answer_are_kept_together_when_the_table_is_full() {
        let mut table = CommitTable::default();
        let repo = Repository::for_test(Path::new("checkout"));
        let commits: Vec<_> = (0..COMMITS_PER_PANE)
            .map(|n| Commit {
                oid: format!("{n:040x}"),
                short: String::new(),
                subject: String::new(),
                at: 0,
            })
            .collect();
        let give = |table: &mut CommitTable, today: &str, count: usize| {
            let given: Vec<_> = commits[..count]
                .iter()
                .map(|commit| Given {
                    commit,
                    path_then: Some((Path::new(today), Path::new("then"))),
                })
                .collect();
            table.give(&repo, &given, true)
        };
        give(&mut table, "first", COMMITS_PER_PANE);
        give(&mut table, "second", COMMITS_PER_PANE - 5);
        // The same answer again needs no room.
        let kept = give(&mut table, "second", 50);
        let first = table.path_then(&kept[0], &repo.root, Path::new("first"));
        assert_eq!(first, Some(PathBuf::from("then")));
        assert_eq!(table.paths_then.len(), PATHS_THEN - 5);
        let ids = give(&mut table, "third", 50);
        assert!(table.paths_then.len() <= PATHS_THEN);
        for id in &ids {
            assert_eq!(
                table.path_then(id, &repo.root, Path::new("third")),
                Some(PathBuf::from("then"))
            );
        }
    }

    #[test]
    fn log_records_parse_into_commits() {
        let oid = "a".repeat(40);
        let output = format!("{oid}\x1fabc1234\x1f17\x1fsubject one\0\n{oid}\x1fabc\x1f18\x1f\0");
        let commits = parse_log(output.as_bytes()).unwrap();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].subject, "subject one");
        assert_eq!(commits[1].at, 18);
        assert!(parse_log(b"zz\x1fa\x1f1\x1fs\0").is_err());
    }
}
