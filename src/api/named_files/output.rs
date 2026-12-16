use std::hash::{DefaultHasher, Hash, Hasher};

use crate::api::schema::{ReadFormat, ReadSource};

#[derive(Debug)]
pub(super) struct Window {
    source: ReadSource,
    format: ReadFormat,
    revision: u64,
    rows: Vec<u64>,
}

impl Window {
    pub(super) fn new(source: ReadSource, format: ReadFormat, revision: u64, text: &str) -> Self {
        let rows = text
            .split('\n')
            .map(|row| {
                let mut hash = DefaultHasher::new();
                row.hash(&mut hash);
                hash.finish()
            })
            .collect();
        Self {
            source,
            format,
            revision,
            rows,
        }
    }
}

/// Track what a pane has already shown across overlapping terminal reads.
/// Snapshots retain row fingerprints only, with one window per read view.
#[derive(Debug, Default)]
pub(super) struct Seen(Vec<Window>);

impl Seen {
    pub(super) fn observe(&mut self, next: Window) -> Vec<bool> {
        let Some(previous) = self
            .0
            .iter_mut()
            .find(|view| view.source == next.source && view.format == next.format)
        else {
            self.0.push(next);
            return Vec::new();
        };
        if next.revision <= previous.revision {
            if next.revision == previous.revision && next.rows.len() > previous.rows.len() {
                *previous = next;
            }
            return Vec::new();
        }
        let offset = previous_offset(&previous.rows, &next.rows);
        let new = next
            .rows
            .iter()
            .enumerate()
            .map(|(line, row)| previous.rows.get(offset + line) != Some(row))
            .collect();
        *previous = next;
        new
    }
}

/// Find where the longest prefix of the new read begins in the old read.
/// The prefix table handles repeated terminal rows in linear time.
fn previous_offset(previous: &[u64], next: &[u64]) -> usize {
    if next.is_empty() {
        return 0;
    }
    let mut prefix = vec![0; next.len()];
    for line in 1..next.len() {
        let mut matched = prefix[line - 1];
        while matched != 0 && next[matched] != next[line] {
            matched = prefix[matched - 1];
        }
        prefix[line] = matched + usize::from(next[matched] == next[line]);
    }

    let (mut matched, mut best, mut offset) = (0, 0, 0);
    for (line, row) in previous.iter().enumerate() {
        while matched != 0 && next[matched] != *row {
            matched = prefix[matched - 1];
        }
        if next[matched] == *row {
            matched += 1;
            if matched > best {
                best = matched;
                offset = line + 1 - matched;
            }
            if matched == next.len() {
                break;
            }
        }
    }
    offset
}
