use std::{
    collections::VecDeque,
    io::{self, Read, Seek, SeekFrom},
    sync::{Arc, Mutex, PoisonError},
};

use super::super::Revision;
use super::{read_at, MAX_BYTES, SCAN_BLOCK};

const CACHED_VERSIONS: usize = 16;

#[derive(Default)]
pub(in super::super) struct Cache(Mutex<VecDeque<(Revision, Arc<Pages>)>>);

impl Cache {
    pub(super) fn pages(&self, revision: &Revision) -> Arc<Pages> {
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // Identity, size, and change time define the revisions a file version
        // can distinguish. Each version starts with fresh checkpoints.
        let entry = entries
            .iter()
            .position(|(cached, _)| cached == revision)
            .and_then(|index| entries.remove(index))
            .unwrap_or_else(|| (revision.clone(), Arc::new(Pages::default())));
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
}

impl Pages {
    pub(super) fn line_number(
        &self,
        file: &mut (impl Read + Seek),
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
}

fn newline_count(bytes: &[u8]) -> u64 {
    bytes.iter().filter(|&&byte| byte == b'\n').count() as u64
}
