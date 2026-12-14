use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};
use std::io;
use std::path::Path;

use super::index::{Entry, Index};

pub(super) const SEARCH_LIMIT: usize = 50;
pub(super) const PAIR_LIMIT: usize = 8;
pub(super) const FOLDER_LIMIT: usize = 30;
/// Candidates kept beyond each list's limit, so a path that the on-disk
/// judgment refuses at answer time leaves room for the next one in order.
pub(super) const SURPLUS: usize = 16;

pub(super) struct Match<'a> {
    pub(super) path: &'a Path,
    pub(super) changed: bool,
    rank: u8,
}

impl PartialEq for Match<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Match<'_> {}

impl PartialOrd for Match<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Match<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rank
            .cmp(&other.rank)
            .then_with(|| other.changed.cmp(&self.changed))
            .then_with(|| {
                self.path
                    .as_os_str()
                    .len()
                    .cmp(&other.path.as_os_str().len())
            })
            .then_with(|| self.path.as_os_str().cmp(other.path.as_os_str()))
    }
}

pub(super) fn search<'a>(
    index: &'a Index,
    allowed: &[bool],
    terms: &[String],
    changed: &HashSet<&Path>,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<(Vec<Match<'a>>, usize)> {
    let mut best = BinaryHeap::with_capacity(SEARCH_LIMIT + SURPLUS);
    let mut total = 0;
    for (position, (entry, &allowed)) in index.entries.iter().zip(allowed).enumerate() {
        if position % 128 == 0 {
            check()?;
        }
        if !allowed {
            continue;
        }
        let Some(rank) = rank(entry, terms) else {
            continue;
        };
        total += 1;
        let found = Match {
            path: &entry.path,
            changed: changed.contains(entry.path.as_ref()),
            rank,
        };
        keep_best(&mut best, SEARCH_LIMIT + SURPLUS, found);
    }
    Ok((best.into_sorted_vec(), total))
}

fn keep_best<T: Ord>(best: &mut BinaryHeap<T>, limit: usize, candidate: T) {
    if best.len() < limit {
        best.push(candidate);
    } else if let Some(mut worst) = best.peek_mut() {
        if candidate < *worst {
            *worst = candidate;
        }
    }
}

fn rank(entry: &Entry, terms: &[String]) -> Option<u8> {
    let name = entry.folded.rsplit('/').next()?;
    let mut worst = 0;
    for term in terms {
        let rank = if term.contains('/') {
            if entry.folded.contains(term) {
                5
            } else if subsequence(&entry.folded, term) {
                7
            } else {
                return None;
            }
        } else if name == term {
            1
        } else if name.starts_with(term) {
            2
        } else if name.contains(term) {
            let original = entry.path.file_name()?.to_string_lossy();
            if word_start(&original, name, term) {
                3
            } else {
                4
            }
        } else if entry.folded.contains(term) {
            5
        } else if subsequence(name, term) {
            6
        } else if subsequence(&entry.folded, term) {
            7
        } else {
            return None;
        };
        worst = worst.max(rank);
    }
    Some(worst)
}

fn word_start(original: &str, folded: &str, term: &str) -> bool {
    let mut previous = None::<char>;
    let mut offset = 0;
    for current in original.chars() {
        if previous.is_some_and(|prev| {
            matches!(prev, '-' | '_' | '.' | ' ') || (prev.is_lowercase() && current.is_uppercase())
        }) && folded
            .get(offset..)
            .is_some_and(|suffix| suffix.starts_with(term))
        {
            return true;
        }
        previous = Some(current);
        offset += current.to_lowercase().map(char::len_utf8).sum::<usize>();
    }
    false
}

fn subsequence(text: &str, term: &str) -> bool {
    if term.is_ascii() {
        let mut text = text.bytes();
        return term.bytes().all(|wanted| text.any(|byte| byte == wanted));
    }
    let mut text = text.chars();
    term.chars()
        .all(|wanted| text.any(|character| character == wanted))
}

pub(super) struct Neighbours<'a> {
    pub(super) pair: Vec<&'a Path>,
    pub(super) folder: Vec<&'a Path>,
    pub(super) folder_total: usize,
}

pub(super) fn neighbours<'a>(
    index: &'a Index,
    allowed: &[bool],
    source: &Path,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<Neighbours<'a>> {
    let source_name = source.file_name().unwrap_or_default().to_string_lossy();
    let (word, source_test) = pair_word(&source_name);
    let word = word.to_lowercase();
    let mut pairs = BinaryHeap::with_capacity(PAIR_LIMIT + SURPLUS);
    let mut folder = Vec::new();
    let mut folder_total = 0;
    for (position, (entry, &allowed)) in index.entries.iter().zip(allowed).enumerate() {
        if position % 128 == 0 {
            check()?;
        }
        let path = entry.path.as_ref();
        if !allowed || path == source {
            continue;
        }
        if path.parent() == source.parent() {
            folder_total += 1;
            if folder.len() < FOLDER_LIMIT + SURPLUS {
                folder.push(path);
            }
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let (candidate, test) = pair_word(&name);
        let same = if candidate.is_ascii() {
            candidate.eq_ignore_ascii_case(&word)
        } else {
            candidate.to_lowercase() == word
        };
        if !word.is_empty() && same {
            let shared = path
                .parent()
                .zip(source.parent())
                .map_or(0, |(path, source)| {
                    path.components()
                        .zip(source.components())
                        .take_while(|(left, right)| left == right)
                        .count()
                });
            keep_best(
                &mut pairs,
                PAIR_LIMIT + SURPLUS,
                (test == source_test, std::cmp::Reverse(shared), path),
            );
        }
    }
    Ok(Neighbours {
        pair: pairs
            .into_sorted_vec()
            .into_iter()
            .map(|(_, _, path)| path)
            .collect(),
        folder,
        folder_total,
    })
}

fn pair_word(name: &str) -> (&str, bool) {
    let mut parts = name.split('.');
    let stem = parts.next().unwrap_or_default();
    let marked_extension =
        parts.any(|part| part.eq_ignore_ascii_case("test") || part.eq_ignore_ascii_case("spec"));
    if let Some(word) = stem.strip_prefix("test_") {
        return (word, true);
    }
    for suffix in ["_test", "-test", "Tests", "Test"] {
        if let Some(word) = stem.strip_suffix(suffix) {
            return (word, true);
        }
    }
    (stem, marked_extension)
}
