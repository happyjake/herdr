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
        let (mut old_start, forward_match) = prefix_in(&previous.rows, &next.rows);
        let mut new_start = 0;
        let extra_rows = next.rows.len().saturating_sub(previous.rows.len());
        if extra_rows > 0 {
            let (start, reverse_match) = prefix_in(&next.rows, &previous.rows);
            if start <= extra_rows && reverse_match > forward_match {
                old_start = 0;
                new_start = start;
            }
        }
        // Rows exposed above the old window were already printed.
        let mut new = Vec::with_capacity(next.rows.len());
        new.resize(new_start, false);
        new.extend(
            next.rows[new_start..]
                .iter()
                .enumerate()
                .map(|(line, row)| previous.rows.get(old_start + line) != Some(row)),
        );
        *previous = next;
        new
    }
}

/// Find the offset and length of the longest prefix of `pattern` in `rows`.
/// The prefix table handles repeated terminal rows in linear time.
fn prefix_in(rows: &[u64], pattern: &[u64]) -> (usize, usize) {
    if pattern.is_empty() {
        return (0, 0);
    }
    let mut prefix = vec![0; pattern.len()];
    for line in 1..pattern.len() {
        let mut matched = prefix[line - 1];
        while matched != 0 && pattern[matched] != pattern[line] {
            matched = prefix[matched - 1];
        }
        prefix[line] = matched + usize::from(pattern[matched] == pattern[line]);
    }

    let (mut matched, mut best, mut offset) = (0, 0, 0);
    for (line, row) in rows.iter().enumerate() {
        while matched != 0 && pattern[matched] != *row {
            matched = prefix[matched - 1];
        }
        if pattern[matched] == *row {
            matched += 1;
            if matched > best {
                best = matched;
                offset = line + 1 - matched;
            }
            if matched == pattern.len() {
                break;
            }
        }
    }
    (offset, best)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wider_output_window_does_not_count_exposed_history_as_new() {
        for (previous, next, expected) in [
            (
                "old tail\nold bottom",
                "older row\nold tail\nold bottom\nnew row",
                &[false, false, false, true][..],
            ),
            (
                "old tail\nold bottom\nediting",
                "old tail\nearlier edit\nold tail\nold bottom\nedited\nnew row",
                &[false, false, false, false, true, true],
            ),
            (
                "first\nsecond\nthird",
                "second\nthird\nfourth\nfifth",
                &[false, false, true, true],
            ),
            (
                "first\nsecond\nthird",
                "new output\nmore output\nfirst\nsecond",
                &[true, true, true, true],
            ),
        ] {
            let mut seen = Seen::default();
            let window =
                |revision, text| Window::new(ReadSource::Recent, ReadFormat::Text, revision, text);
            assert!(seen.observe(window(1, previous)).is_empty());
            assert_eq!(
                seen.observe(window(2, next)),
                expected,
                "{previous:?} -> {next:?}"
            );
        }
    }
}
