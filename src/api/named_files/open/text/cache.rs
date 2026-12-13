use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    sync::{Arc, Mutex, PoisonError},
};

use crate::platform::named_file::Facts;

use super::{read_at, MAX_BYTES, SCAN_BLOCK};

const CACHED_VERSIONS: usize = 16;
const SAVED_CUTS: usize = 1024;

#[derive(Default)]
pub(in super::super) struct Cache(Mutex<VecDeque<(Facts, Arc<Pages>)>>);

impl Cache {
    pub(super) fn pages(&self, facts: Facts) -> Arc<Pages> {
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = entries
            .iter()
            .position(|(cached, _)| *cached == facts)
            .and_then(|index| entries.remove(index))
            .unwrap_or_else(|| {
                // A growing file can still be paged from the old end. Its
                // previous offsets can survive, but its counts are versioned.
                let cuts = entries
                    .iter()
                    .rev()
                    .find(|(older, _)| {
                        older.identity == facts.identity
                            && older.size < facts.size
                            && older.changed_ns <= facts.changed_ns
                    })
                    .map(|(_, pages)| Arc::clone(&pages.cuts))
                    .unwrap_or_default();
                (
                    facts,
                    Arc::new(Pages {
                        cuts,
                        ..Pages::default()
                    }),
                )
            });
        if entries.len() == CACHED_VERSIONS {
            entries.pop_front();
        }
        let pages = Arc::clone(&entry.1);
        entries.push_back(entry);
        pages
    }
}

#[derive(Default)]
pub(super) struct Pages {
    // LF counts in prefixes at successive SCAN_BLOCK boundaries.
    counts: Mutex<Vec<u64>>,
    cuts: Arc<Mutex<VecDeque<u64>>>,
}

impl Pages {
    pub(super) fn line_number(
        &self,
        file: &mut File,
        size: u64,
        at: u64,
    ) -> io::Result<Option<u64>> {
        if size > MAX_BYTES {
            return Ok(None);
        }
        let block = at as usize / SCAN_BLOCK;
        let within = at as usize % SCAN_BLOCK;
        let prefix = {
            let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
            if counts.is_empty() {
                counts.push(0);
            }
            if let Some(&count) = counts.get(block) {
                count
            } else {
                let mut count = counts[counts.len() - 1];
                file.seek(SeekFrom::Start(((counts.len() - 1) * SCAN_BLOCK) as u64))?;
                let mut bytes = vec![0; SCAN_BLOCK];
                for _ in counts.len()..=block {
                    file.read_exact(&mut bytes)?;
                    count += newline_count(&bytes);
                    counts.push(count);
                }
                count
            }
        };
        let count = if within == 0 {
            prefix
        } else {
            prefix + newline_count(&read_at(file, at - within as u64, within)?)
        };
        Ok(Some(count + 1))
    }

    pub(super) fn has_cut(&self, at: u64) -> bool {
        self.cuts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&at)
    }

    pub(super) fn remember_cuts(&self, start: Option<u64>, end: Option<u64>) {
        if start.is_none() && end.is_none() {
            return;
        }
        let mut cuts = self.cuts.lock().unwrap_or_else(PoisonError::into_inner);
        for at in start.into_iter().chain(end) {
            if let Some(index) = cuts.iter().position(|&saved| saved == at) {
                cuts.remove(index);
            } else if cuts.len() == SAVED_CUTS {
                cuts.pop_front();
            }
            cuts.push_back(at);
        }
    }
}

fn newline_count(bytes: &[u8]) -> u64 {
    bytes.iter().filter(|&&byte| byte == b'\n').count() as u64
}
