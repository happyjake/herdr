use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};
use std::io;
use std::ops::Range;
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
    visit_matches(index, allowed, terms, check, |path, rank| {
        total += 1;
        let found = Match {
            path,
            changed: changed.contains(path),
            rank,
        };
        keep_best(&mut best, SEARCH_LIMIT + SURPLUS, found);
        Ok(())
    })?;
    Ok((best.into_sorted_vec(), total))
}

fn visit_matches<'a>(
    index: &'a Index,
    allowed: &[bool],
    terms: &[String],
    check: impl Fn() -> io::Result<()>,
    mut visit: impl FnMut(&'a Path, u8) -> io::Result<()>,
) -> io::Result<()> {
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
        visit(&entry.path, rank)?;
    }
    Ok(())
}

/// The neutral leaders plus a packed lookup for paths a later change list
/// can promote. The lookup retains scores without pinning the tracked-path
/// index or its folded names. Keys are in the index's path byte order.
#[derive(Default)]
pub(super) struct NameRanks {
    leaders: Vec<(Box<Path>, u8)>,
    paths: Vec<u8>,
    scores: Vec<PathScore>,
}

struct PathScore {
    key: Range<u32>,
    rank: u8,
}

impl NameRanks {
    pub(super) fn read(
        index: &Index,
        allowed: &[bool],
        terms: &[String],
        check: impl Fn() -> io::Result<()>,
    ) -> io::Result<Self> {
        let mut answer = Self::default();
        let mut best = BinaryHeap::with_capacity(SEARCH_LIMIT + SURPLUS);
        visit_matches(index, allowed, terms, check, |path, rank| {
            let start = answer.paths.len();
            answer
                .paths
                .extend_from_slice(path.as_os_str().as_encoded_bytes());
            let end = u32::try_from(answer.paths.len()).map_err(|_| io::ErrorKind::InvalidData)?;
            answer.scores.push(PathScore {
                key: start as u32..end,
                rank,
            });
            keep_best(
                &mut best,
                SEARCH_LIMIT + SURPLUS,
                Match {
                    path,
                    rank,
                    changed: false,
                },
            );
            Ok(())
        })?;
        answer.leaders = best
            .into_sorted_vec()
            .into_iter()
            .map(|found| (found.path.to_path_buf().into_boxed_path(), found.rank))
            .collect();
        Ok(answer)
    }

    pub(super) fn total(&self) -> usize {
        self.scores.len()
    }

    fn score(&self, path: &Path) -> Option<u8> {
        let key = path.as_os_str().as_encoded_bytes();
        let position = self
            .scores
            .binary_search_by(|score| {
                self.paths[score.key.start as usize..score.key.end as usize].cmp(key)
            })
            .ok()?;
        Some(self.scores[position].rank)
    }

    pub(super) fn with_changes<'a>(&'a self, mut changed: HashSet<&'a Path>) -> Vec<Match<'a>> {
        let no_changes = changed.is_empty();
        let leaders = self.leaders.iter().map(|(path, rank)| Match {
            path,
            rank: *rank,
            changed: changed.remove(path.as_ref()),
        });
        if no_changes {
            return leaders.collect();
        }
        let mut best: BinaryHeap<_> = leaders.collect();
        for path in changed {
            if let Some(rank) = self.score(path) {
                keep_best(
                    &mut best,
                    SEARCH_LIMIT + SURPLUS,
                    Match {
                        path,
                        rank,
                        changed: true,
                    },
                );
            }
        }
        best.into_sorted_vec()
    }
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
                (
                    test == source_test,
                    std::cmp::Reverse(shared),
                    path.as_os_str(),
                ),
            );
        }
    }
    Ok(Neighbours {
        pair: pairs
            .into_sorted_vec()
            .into_iter()
            .map(|(_, _, path)| Path::new(path))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equally_near_pairs_follow_their_path_bytes() {
        let index = Index::for_test(
            &[
                "lib/widget.rs",
                "src-test/widget_test.rs",
                "src/widget_test.rs",
            ]
            .map(Path::new),
            false,
        );
        let near = neighbours(&index, &[true; 3], Path::new("lib/widget.rs"), || Ok(())).unwrap();
        assert_eq!(
            near.pair,
            ["src-test/widget_test.rs", "src/widget_test.rs"].map(Path::new)
        );
    }
}
