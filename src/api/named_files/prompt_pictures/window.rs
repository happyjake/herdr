//! A read may poll the same full window many times, even with continuity.
//! Keep just the last small window. A different index, placement or occupied
//! range requires a fresh scan, even when the terminal revision did not move.
use std::sync::{Arc, Mutex, PoisonError, Weak};

use super::{labels, Index};
use crate::api::schema::{PaneReadResult, PromptPictureMark, ReadFormat};

#[derive(Default)]
pub(super) struct Window(Mutex<Option<Last>>);

struct Last {
    // Arc::make_mut on the follower invalidates this weak identity on
    // every digest or count change, even if the picture table is shared.
    snapshot: Weak<Index>,
    effective_offset: u64,
    rows_above: bool,
    text: Box<str>,
    format: ReadFormat,
    cols: Option<u16>,
    occupied: Vec<(usize, usize, usize)>,
    marks: Vec<PromptPictureMark>,
}

fn occupied(read: &PaneReadResult) -> impl Iterator<Item = (usize, usize, usize)> + '_ {
    read.files
        .iter()
        .flatten()
        .chain(read.folders.iter().flatten())
        .flat_map(|m| &m.parts)
        .chain(read.commits.iter().flatten().flat_map(|m| &m.parts))
        .map(|part| (part.line, part.start, part.end))
}

impl Window {
    pub(super) fn marks(
        &self,
        index: &Arc<Index>,
        text: &str,
        read: &PaneReadResult,
    ) -> Vec<PromptPictureMark> {
        if !text.contains(if index.agent == super::PromptTrailAgent::Agy {
            '📎'
        } else {
            '['
        }) {
            return Vec::new();
        }
        let key = Arc::downgrade(index);
        let effective_offset = read.effective_offset.unwrap_or_default();
        let held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(last) = held.as_ref().filter(|last| {
            last.snapshot.ptr_eq(&key)
                && last.effective_offset == effective_offset
                && last.rows_above == labels::rows_above(read)
                && last.format == read.format
                && last.cols == read.cols
                && last.text.as_ref() == text
                && occupied(read).eq(last.occupied.iter().copied())
        }) {
            return last.marks.clone();
        }
        drop(held);
        #[cfg(test)]
        super::measure::SCANS.with(|n| n.set(n.get() + 1));
        let marks = labels::marks(index, text, read);
        if !marks.is_empty() && text.len() <= 64 * 1024 && occupied(read).take(513).count() <= 512 {
            *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Last {
                snapshot: key,
                effective_offset,
                rows_above: labels::rows_above(read),
                text: text.into(),
                format: read.format,
                cols: read.cols,
                occupied: occupied(read).collect(),
                marks: marks.clone(),
            });
        }
        marks
    }
}
