//! Find name: the lines of a checkout's tracked files that hold a name.
//!
//! One `git grep` reads the working text of the tracked files, the name as
//! fixed text. Files the policy refuses by name are left out of what git is
//! asked to search, as `:(top,exclude)` pathspecs worked out from the kept
//! path list and its name verdicts: a folder whose every tracked file is
//! refused is left out whole. The output is read as a stream: a window of
//! each line around the name and the best rows are held, and the read stops,
//! killing git, once the count passes its bound. Each file is judged on disk
//! once, at its first counted line: a refused one adds no row and no count
//! and does not spend the bound. The count speaks of the lines of files that
//! were allowed when they were read; each reply judges the files of its rows
//! again, the files it hands over to be opened.
use std::cmp::Ordering as Order;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use crate::api::schema::{ChangeCheckout, ChangeListReason, NameMatch, PaneNameFind};

use super::super::super::{
    policy::Policy, policy_cache::PolicySnapshot, Listing, SharedNamedFiles,
};
use super::super::checkout::{self, ms, Answer, Query, Work};
use super::super::git_lane::{path_from_git, Command, Git};
use super::super::repository::Repository;
use super::index::{self, Index};
use super::{ranking, read_record, Hold, PrepareError, Prepared, Publisher};

pub(super) const ROWS: usize = 200;
const KEPT_ROWS: usize = ROWS + ranking::SURPLUS;
const COUNT_LIMIT: usize = 10_000;
const TEXT_BYTES: usize = 240;
const NAME_BYTES: std::ops::RangeInclusive<usize> = 2..=128;
// The bytes of a line held on each side of where git found the name.
const WINDOW: usize = 4_096;
const READ_BUFFER: usize = 64 * 1024;
// The pathspec bytes that may leave files out of one search.
const EXCLUDE_BYTES: usize = 512 * 1024;
const ELLIPSIS: &str = "…";

const KEYWORDS: [&str; 20] = [
    "function",
    "fn",
    "def",
    "class",
    "struct",
    "enum",
    "trait",
    "interface",
    "type",
    "const",
    "let",
    "var",
    "static",
    "impl",
    "func",
    "fun",
    "object",
    "module",
    "mod",
    "macro_rules!",
];
const MODIFIERS: [&str; 7] = [
    "export",
    "pub",
    "async",
    "default",
    "public",
    "private",
    "protected",
];

/// True for a name Find name takes: 2 to 128 bytes of letters, digits, `_`
/// and `$`, with `-` and `.` anywhere but first.
pub(in crate::api::named_files::changes) fn valid_name(name: &str) -> bool {
    NAME_BYTES.contains(&name.len())
        && name.chars().enumerate().all(|(at, ch)| {
            ch.is_alphanumeric() || matches!(ch, '_' | '$') || (at > 0 && matches!(ch, '-' | '.'))
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api::named_files::changes) struct FindQuery {
    name: String,
    tapped: Option<PathBuf>,
    excludes: Arc<[PathBuf]>,
    stamp: index::Stamp,
}

pub(in crate::api::named_files::changes) struct Found {
    pub(super) rows: Vec<Row>,
    /// The lines counted, of files allowed when they were read.
    pub(super) total: usize,
    pub(super) capped: bool,
    pub(super) took_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Row {
    pub(super) definition: bool,
    pub(super) tapped: bool,
    pub(super) path: PathBuf,
    pub(super) line: u64,
    pub(super) text: String,
}

impl Row {
    fn order(&self, other: &Self) -> Order {
        other
            .definition
            .cmp(&self.definition)
            .then(other.tapped.cmp(&self.tapped))
            .then_with(|| {
                self.path
                    .as_os_str()
                    .as_encoded_bytes()
                    .cmp(other.path.as_os_str().as_encoded_bytes())
            })
            .then(self.line.cmp(&other.line))
    }
}

pub(super) enum Excluded {
    Paths(Arc<[PathBuf]>),
    /// More refused files than one search can leave out, or a path list cut
    /// at its bound: the search does not run.
    TooMany,
}

/// The pathspecs that leave every refused tracked file out of a search:
/// each refused file, or the highest folder whose tracked files are all
/// refused. With no refused file there are none.
pub(super) fn excluded(index: &Index, allowed: &[bool]) -> Excluded {
    if index.truncated {
        return Excluded::TooMany;
    }
    if allowed.iter().all(|allowed| *allowed) {
        return Excluded::Paths(Arc::from([]));
    }
    // refused[i] counts the refused entries before i, so a range's count is
    // one subtraction.
    let mut refused = Vec::with_capacity(allowed.len() + 1);
    refused.push(0_usize);
    for allowed in allowed {
        let last = refused.last().copied().unwrap_or_default();
        refused.push(last + usize::from(!allowed));
    }
    let bytes = |path: &Path| path.as_os_str().as_encoded_bytes().to_vec();
    let mut paths = Vec::new();
    let mut size = 0;
    let mut position = 0;
    while position < index.entries.len() {
        if allowed[position] {
            position += 1;
            continue;
        }
        let path = &index.entries[position].path;
        // The highest folder of this path whose tracked files are all refused.
        let mut chosen = (path.to_path_buf(), position + 1);
        for folder in path
            .ancestors()
            .skip(1)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            if folder.as_os_str().is_empty() {
                continue;
            }
            let mut prefix = bytes(folder);
            prefix.push(b'/');
            let start = index
                .entries
                .partition_point(|entry| entry.path.as_os_str().as_encoded_bytes() < &prefix[..]);
            let end = start
                + index.entries[start..].partition_point(|entry| {
                    entry
                        .path
                        .as_os_str()
                        .as_encoded_bytes()
                        .starts_with(&prefix)
                });
            if refused[end] - refused[start] == end - start {
                chosen = (folder.to_path_buf(), end);
                break;
            }
        }
        size += chosen.0.as_os_str().len() + 16;
        if size > EXCLUDE_BYTES {
            return Excluded::TooMany;
        }
        position = chosen.1.max(position + 1);
        paths.push(chosen.0);
    }
    Excluded::Paths(paths.into())
}

impl FindQuery {
    pub(super) fn new(
        name: &str,
        tapped: Option<&Path>,
        excludes: Arc<[PathBuf]>,
        stamp: index::Stamp,
    ) -> Self {
        Self {
            name: name.to_owned(),
            tapped: tapped.map(Path::to_path_buf),
            excludes,
            stamp,
        }
    }
}

/// The part of a find request that follows the kept path list.
pub(super) struct FindRequest<'a> {
    pub(super) prepared: &'a Prepared,
    pub(super) listing: &'a Arc<Listing>,
    pub(super) shared: &'a SharedNamedFiles,
    pub(super) checkout: ChangeCheckout,
    pub(super) policy: &'a Arc<PolicySnapshot>,
}

impl FindRequest<'_> {
    pub(super) fn finish(
        self,
        name: &str,
        index: &Index,
        allowed: &[bool],
        hold: Hold<'_>,
    ) -> Result<PaneNameFind, PrepareError> {
        let Self {
            prepared,
            listing,
            shared,
            checkout,
            policy,
        } = self;
        let Excluded::Paths(excludes) = excluded(index, allowed) else {
            return Err(PrepareError::NoCheckout(ChangeListReason::GitFailed));
        };
        let query = FindQuery::new(name, prepared.source.as_deref(), excludes, prepared.stamp);
        let submission = shared
            .changes
            .submit(Work {
                checkout_id: checkout.id.clone(),
                repo: prepared.repo.clone(),
                query: Query::Find(Box::new(query)),
                listing: listing.clone(),
                owner: Arc::downgrade(&prepared.table),
                access: shared.access.clone(),
            })
            .ok_or(PrepareError::Pending)?;
        let cached = submission.kept.is_some();
        let ready = submission
            .kept
            .or_else(|| {
                let flight = submission.flight?;
                hold.wait(|step| flight.wait(step))
            })
            .ok_or(PrepareError::Pending)?;
        let found = match ready.answer.as_ref() {
            Answer::Found(found) => found,
            Answer::GitFailed(_) => {
                return Err(PrepareError::NoCheckout(ChangeListReason::GitFailed))
            }
            Answer::RepositoryRefused => {
                return Err(PrepareError::NoCheckout(ChangeListReason::NoCheckout))
            }
            _ => return Err(PrepareError::Pending),
        };
        // Each file a row names is judged on disk once, at answer time: the
        // rows are what the reply hands over to be opened.
        let root = &prepared.repo.root;
        let mut verdicts: HashMap<&Path, bool> = HashMap::new();
        let rows: Vec<&Row> = found
            .rows
            .iter()
            .filter(|row| {
                *verdicts.entry(row.path.as_path()).or_insert_with(|| {
                    checkout::allowed(&policy.policy, &root.join(&row.path), false)
                })
            })
            .take(ROWS)
            .collect();
        if !prepared.is_current(shared, listing, policy) {
            return Err(PrepareError::Pending);
        }
        let published = Publisher::new(
            prepared,
            &policy.policy,
            rows.iter().map(|row| row.path.as_path()),
        );
        let matches = rows
            .into_iter()
            .filter_map(|row| {
                Some(NameMatch {
                    file: published.file(&row.path)?,
                    line: row.line,
                    text: row.text.clone(),
                    definition: row.definition,
                })
            })
            .collect();
        Ok(PaneNameFind {
            checkout: Some(checkout),
            matches,
            total: found.total,
            total_capped: found.capped,
            partial: false,
            age_ms: if cached {
                ms(ready.finished.elapsed())
            } else {
                0
            },
            took_ms: found.took_ms,
            retry_ms: None,
            reason: None,
        })
    }
}

/// Runs the one search of a find job.
pub(in crate::api::named_files::changes) fn read(
    git: &Git<'_>,
    repo: &Repository,
    policy: &Policy,
    query: &FindQuery,
    start: Instant,
) -> io::Result<Answer> {
    let mut args: Vec<OsString> = vec!["--".into(), (&query.name).into(), "--".into()];
    for path in query.excludes.iter() {
        let mut spec = OsString::from(":(top,exclude)");
        spec.push(path);
        args.push(spec);
    }
    let args: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
    let limit = count_limit();
    let found = git.run_until(&repo.root, Command::Grep, &args, None, |stdout| {
        Scan::new(query, limit, policy, &repo.root).read(stdout)
    })?;
    let mut found = found.unwrap_or_else(|| Found {
        rows: Vec::new(),
        total: 0,
        capped: false,
        took_ms: 0,
    });
    found.took_ms = ms(start.elapsed());
    tracing::debug!(
        total = found.total,
        capped = found.capped,
        took_ms = found.took_ms,
        "name search read"
    );
    Ok(Answer::Found(Box::new(found)))
}

struct Scan<'a> {
    name: &'a str,
    tapped: Option<&'a Path>,
    limit: usize,
    policy: &'a Policy,
    root: &'a Path,
    rows: Vec<Row>,
    /// The last file judged allowed and the last judged refused: git writes
    /// a file's lines together, so a file is judged once, at its first
    /// counted line.
    allowed: Option<PathBuf>,
    refused: Option<PathBuf>,
    total: usize,
}

impl<'a> Scan<'a> {
    fn new(query: &'a FindQuery, limit: usize, policy: &'a Policy, root: &'a Path) -> Self {
        Self {
            name: &query.name,
            tapped: query.tapped.as_deref(),
            limit,
            policy,
            root,
            rows: Vec::new(),
            allowed: None,
            refused: None,
            total: 0,
        }
    }

    /// Whether a line of `path` that holds the name counts: the file is
    /// judged on disk once, when its first such line is read.
    fn counts_line(&mut self, path: &Path) -> bool {
        if self.refused.as_deref() == Some(path) {
            return false;
        }
        if self.allowed.as_deref() == Some(path) {
            return true;
        }
        if checkout::allowed(self.policy, &self.root.join(path), false) {
            self.allowed = Some(path.to_path_buf());
            true
        } else {
            self.refused = Some(path.to_path_buf());
            false
        }
    }

    /// Reads git's records, `path NUL line NUL column NUL text LF`, holding
    /// one record's window and the best rows. Says it stopped early when the
    /// count passed its bound.
    fn read(mut self, stdout: impl Read) -> io::Result<(Found, bool)> {
        let mut input = BufReader::with_capacity(READ_BUFFER, stdout);
        let mut path = Vec::new();
        let mut field = Vec::new();
        let mut window = Vec::new();
        let mut stopped = false;
        while read_record(&mut input, &mut path)? {
            let path = path_from_git(&path).ok_or(io::ErrorKind::InvalidData)?;
            let line = number(&mut input, &mut field)?;
            let column = number(&mut input, &mut field)?;
            let (cut_start, cut_end) =
                read_window(&mut input, column, self.name.len(), &mut window)?;
            let text = String::from_utf8_lossy(&window);
            let Some(found) = Found::line(&text, self.name, cut_start) else {
                continue;
            };
            if !self.counts_line(&path) {
                continue;
            }
            if self.total == self.limit {
                stopped = true;
                break;
            }
            self.total += 1;
            let row = Row {
                definition: found.definition,
                tapped: self.tapped == Some(path.as_path()),
                path,
                line,
                text: cut(&text, found.at, self.name.len(), cut_start, cut_end),
            };
            self.keep(row);
        }
        self.rows.sort_by(Row::order);
        self.rows.truncate(KEPT_ROWS);
        Ok((
            Found {
                rows: self.rows,
                total: self.total,
                capped: stopped,
                took_ms: 0,
            },
            stopped,
        ))
    }

    fn keep(&mut self, row: Row) {
        self.rows.push(row);
        // Held rows stay within twice the kept bound.
        if self.rows.len() >= 2 * KEPT_ROWS {
            self.rows.sort_by(Row::order);
            self.rows.truncate(KEPT_ROWS);
        }
    }
}

fn number(input: &mut impl BufRead, field: &mut Vec<u8>) -> io::Result<u64> {
    field.clear();
    input.take(24).read_until(0, field)?;
    if field.pop() != Some(0) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    std::str::from_utf8(field)
        .ok()
        .and_then(|number| number.parse().ok())
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

/// Reads one line's text up to its line end, holding only the bytes within
/// `WINDOW` of where git found the name. Says whether bytes were dropped
/// before and after the window.
fn read_window(
    input: &mut impl BufRead,
    column: u64,
    name: usize,
    window: &mut Vec<u8>,
) -> io::Result<(bool, bool)> {
    window.clear();
    let at = usize::try_from(column.saturating_sub(1)).unwrap_or(usize::MAX);
    let low = at.saturating_sub(WINDOW);
    let high = at.saturating_add(name).saturating_add(WINDOW);
    let mut offset = 0_usize;
    let mut last = None;
    loop {
        let buffer = input.fill_buf()?;
        if buffer.is_empty() {
            break;
        }
        let (part, done) = match buffer.iter().position(|&byte| byte == b'\n') {
            Some(end) => (&buffer[..end], true),
            None => (buffer, false),
        };
        let start = low.saturating_sub(offset).min(part.len());
        let end = high.saturating_sub(offset).min(part.len());
        if start < end {
            window.extend_from_slice(&part[start..end]);
        }
        last = part.last().copied().or(last);
        offset += part.len();
        let used = part.len() + usize::from(done);
        input.consume(used);
        if done {
            break;
        }
    }
    // The CR of a CRLF line end is not text of the line.
    let length = if last == Some(b'\r') {
        if high >= offset {
            window.pop();
        }
        offset - 1
    } else {
        offset
    };
    Ok((low > 0, length > high))
}

struct LineFound {
    at: usize,
    definition: bool,
}

impl Found {
    /// The first whole-word place of `name` in `text`, and whether the line
    /// defines it. `None` when the name is not there as a whole word.
    fn line(text: &str, name: &str, cut_start: bool) -> Option<LineFound> {
        let mut first = None;
        let mut definition = !cut_start && starts_with_name(text, name);
        let mut from = 0;
        while let Some(place) = text[from..].find(name) {
            let at = from + place;
            // The next place can overlap this one.
            from = at + text[at..].chars().next().map_or(1, char::len_utf8);
            let before = text[..at].chars().next_back();
            let after = text[at + name.len()..].chars().next();
            if before.is_some_and(word_char) || after.is_some_and(word_char) {
                continue;
            }
            first.get_or_insert(at);
            if !definition && follows_keyword(&text[..at]) {
                definition = true;
            }
            if definition {
                break;
            }
        }
        first.map(|at| LineFound { at, definition })
    }
}

fn word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn blank(ch: char) -> bool {
    matches!(ch, ' ' | '\t')
}

/// True when `before` ends with a keyword and one or more spaces, the
/// keyword not part of a longer word.
fn follows_keyword(before: &str) -> bool {
    let trimmed = before.trim_end_matches(blank);
    if trimmed.len() == before.len() {
        return false;
    }
    KEYWORDS.iter().any(|keyword| {
        trimmed
            .strip_suffix(keyword)
            .is_some_and(|rest| !rest.chars().next_back().is_some_and(word_char))
    })
}

/// True when the line starts, after spaces and any modifiers each followed
/// by spaces, with the name followed by `(`, `:` or ` =`.
fn starts_with_name(text: &str, name: &str) -> bool {
    let mut rest = text.trim_start_matches(blank);
    loop {
        // A name can also be the start of a modifier.
        if rest.strip_prefix(name).is_some_and(|after| {
            after.starts_with('(') || after.starts_with(':') || after.starts_with(" =")
        }) {
            return true;
        }
        let Some(after) = MODIFIERS.iter().find_map(|modifier| {
            let after = rest.strip_prefix(modifier)?;
            after
                .starts_with(blank)
                .then(|| after.trim_start_matches(blank))
        }) else {
            return false;
        };
        rest = after;
    }
}

/// The line's text cut to `TEXT_BYTES` around the name at `at`, on
/// characters, with an ellipsis on each side where anything was dropped.
fn cut(text: &str, at: usize, name: usize, cut_start: bool, cut_end: bool) -> String {
    if !cut_start && !cut_end && text.len() <= TEXT_BYTES {
        return text.to_owned();
    }
    let room = TEXT_BYTES - 2 * ELLIPSIS.len();
    let before = (room - name) / 2;
    let mut start = at.saturating_sub(before);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let mut end = (start + room).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut cut = String::with_capacity(TEXT_BYTES);
    if cut_start || start > 0 {
        cut.push_str(ELLIPSIS);
    }
    cut.push_str(&text[start..end]);
    if cut_end || end < text.len() {
        cut.push_str(ELLIPSIS);
    }
    cut
}

fn count_limit() -> usize {
    #[cfg(debug_assertions)]
    if let Some(limit) = std::env::var_os("HERDR_TEST_FIND_COUNT_LIMIT")
        .and_then(|value| value.to_str()?.parse::<usize>().ok())
    {
        return limit.clamp(1, COUNT_LIMIT);
    }
    COUNT_LIMIT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_the_rule() {
        for name in [
            "ab",
            "$el",
            "a_b",
            "data-id",
            "x.y",
            "héllo",
            "_1",
            &"a".repeat(128),
        ] {
            assert!(valid_name(name), "{name}");
        }
        for name in [
            "",
            "a",
            "-x",
            ".x",
            "a b",
            "a/b",
            "a*b",
            "a\nb",
            "a:b",
            &"a".repeat(129),
        ] {
            assert!(!valid_name(name), "{name:?}");
        }
    }

    #[test]
    fn definitions_follow_a_keyword_or_start_a_line() {
        let defines = |line: &str| Found::line(line, "widget", false).map(|found| found.definition);
        for keyword in KEYWORDS {
            assert_eq!(
                defines(&format!("  {keyword}  widget")),
                Some(true),
                "{keyword}"
            );
            assert_eq!(
                defines(&format!("x{keyword} widget")),
                Some(false),
                "{keyword}"
            );
        }
        assert_eq!(defines("widget(1)"), Some(true));
        assert_eq!(defines("  export widget: n"), Some(true));
        assert_eq!(defines("pub async widget = 1"), Some(true));
        assert_eq!(defines("widget=1"), Some(false));
        assert_eq!(defines("export call widget("), Some(false));
        assert_eq!(defines("fnwidget"), None);
        assert_eq!(defines("my_widget"), None);
        assert_eq!(defines("é widgetá"), None);
    }

    #[test]
    fn a_name_that_starts_a_modifier_is_still_looked_for_after_it() {
        let defines = |line: &str, name| Found::line(line, name, false).unwrap().definition;
        assert!(defines("public pub: boolean", "pub"));
        assert!(defines("  private priv(n)", "priv"));
        assert!(defines("export async async(run)", "async"));
        assert!(defines("export: 1", "export"));
        assert!(!defines("public call pub(", "pub"));
    }

    #[test]
    fn a_whole_word_place_that_overlaps_another_place_is_found() {
        let at = |line: &str, name| Found::line(line, name, false).map(|found| found.at);
        assert_eq!(at("a$$$", "$$"), Some(2));
        assert_eq!(at("myitem-item-item", "item-item"), Some(7));
        assert_eq!(at("éa-éa-éa", "éa-éa"), Some(0));
        assert_eq!(at("xéa-éa-éa", "éa-éa"), Some(5));
        assert_eq!(at("a$$b", "$$"), None);
    }

    #[test]
    fn a_long_line_is_cut_on_characters_around_the_name() {
        let text = format!("{}name{}", "é".repeat(400), "é".repeat(400));
        let at = 800;
        let cut = cut(&text, at, 4, false, false);
        assert!(cut.len() <= TEXT_BYTES, "{}", cut.len());
        assert!(cut.contains("name") && cut.starts_with(ELLIPSIS) && cut.ends_with(ELLIPSIS));
        assert_eq!(super::cut("short name", 6, 4, false, false), "short name");
        assert_eq!(super::cut("name", 0, 4, false, true), "name…");
    }

    #[test]
    fn a_window_holds_the_bytes_around_the_name() {
        let mut line = vec![b'x'; 10_000];
        line.extend_from_slice(b"name");
        line.extend(vec![b'y'; 10_000]);
        line.extend_from_slice(b"\nnext");
        let mut input = io::Cursor::new(line);
        let mut window = Vec::new();
        let (start, end) = read_window(&mut input, 10_001, 4, &mut window).unwrap();
        assert!(start && end);
        assert_eq!(window.len(), 2 * WINDOW + 4);
        assert_eq!(&window[WINDOW..WINDOW + 4], b"name");
        let mut rest = String::new();
        input.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "next");
    }

    #[test]
    fn a_window_holds_no_cr_of_a_crlf_line_end() {
        let mut window = Vec::new();
        let mut input = io::Cursor::new(b"a name\r\nnext".to_vec());
        let cut = read_window(&mut input, 3, 4, &mut window).unwrap();
        assert_eq!((window.as_slice(), cut), (&b"a name"[..], (false, false)));
        // The CR just past the window's end is no cut.
        let mut line = b"name".to_vec();
        line.extend(vec![b'y'; WINDOW]);
        line.extend_from_slice(b"\r\n");
        let mut input = io::Cursor::new(line);
        let cut = read_window(&mut input, 1, 4, &mut window).unwrap();
        assert_eq!(cut, (false, false));
        assert_eq!(window.len(), WINDOW + 4);
        assert_eq!(window.last(), Some(&b'y'));
    }
}
