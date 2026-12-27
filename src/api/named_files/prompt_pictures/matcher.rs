//! Whole-prompt identity. The same normalization is used on the follower
//! and the screen. No record text is retained or scanned by a read.
use std::collections::HashMap;

use sha2::{Digest, Sha256};

pub(super) type Key = [u8; 16];

fn ignored(c: char) -> bool {
    c.is_whitespace() || c.is_control()
}

pub(super) fn has_label(text: &str) -> bool {
    const PREFIX: &str = "[Image#";
    text.match_indices('[').any(|(at, _)| {
        text[at..]
            .chars()
            .filter(|&c| !ignored(c))
            .take(PREFIX.len())
            .eq(PREFIX.chars())
    })
}

pub(super) fn digest(secret: &[u8; 32], text: &str, uploads: usize) -> Key {
    let mut hash = Sha256::new();
    hash.update(secret);
    hash.update((uploads as u64).to_le_bytes());
    for part in text.split(ignored) {
        if !part.is_empty() {
            hash.update(part.as_bytes());
        }
    }
    hash.finalize()[..16].try_into().expect("SHA-256 prefix")
}

const MAX_TEXTS: usize = 65_536;

#[derive(Clone, Copy)]
struct Occurrences {
    count: u64,
    // Absolute one-based position in the picture queue. Zero means
    // the text was observed but no picture could be published.
    position: u64,
}

#[derive(Clone, Default)]
pub(super) struct Bindings(HashMap<Key, Occurrences>);

impl Bindings {
    // Only new texts need room. An existing text must become ambiguous
    // even when full, and eviction must never undo that decision.
    pub(super) fn observe(&mut self, key: Key, position: u64) -> bool {
        if let Some(entry) = self.0.get_mut(&key) {
            entry.count = entry.count.saturating_add(1);
        } else if self.0.len() < MAX_TEXTS {
            self.0.insert(key, Occurrences { count: 1, position });
        } else {
            return false;
        }
        true
    }

    pub(super) fn unique(&self, key: &Key) -> Option<u64> {
        let entry = self.0.get(key)?;
        (entry.count == 1).then_some(entry.position)
    }

    #[cfg(test)]
    pub(super) fn allocated_bytes(&self) -> usize {
        if self.0.is_empty() {
            return 0;
        }
        // Include spare buckets, one control byte per bucket and a
        // trailing control group. Allocator bookkeeping is external.
        self.0.capacity().next_power_of_two() * (size_of::<(Key, Occurrences)>() + 1) + 16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_map_refuses_new_texts_but_still_counts_repeats() {
        let mut bindings = Bindings::default();
        for n in 0..65_536u128 {
            assert!(bindings.observe(n.to_le_bytes(), n as u64 + 1));
        }
        let first = 0u128.to_le_bytes();
        let excess = 65_536u128.to_le_bytes();
        assert_eq!(bindings.unique(&first), Some(1));
        assert!(!bindings.observe(excess, 65_537));
        assert_eq!(bindings.unique(&excess), None);
        assert!(bindings.observe(first, 65_538));
        assert_eq!(bindings.unique(&first), None);
        assert_eq!(bindings.unique(&1u128.to_le_bytes()), Some(2));
        eprintln!(
            "65536 texts: {} allocated bytes plus {} inline",
            bindings.allocated_bytes(),
            size_of::<Bindings>()
        );
    }

    #[test]
    fn matches_a_prompt_by_its_words() {
        let key = [1; 32];
        let plain = digest(&key, "Trace the orbit", 2);
        assert_eq!(plain, digest(&key, "Trace\t the\r\nor\u{7}bit ", 2));
        assert_ne!(plain, digest(&key, "Trace the orbit", 1));
        assert_ne!(plain, digest(&[2; 32], "Trace the orbit", 2));
    }

    #[test]
    fn a_row_break_can_split_a_label_or_a_word() {
        let key = [2; 32];
        assert_eq!(
            digest(&key, "[Image #1] Find the comet", 0),
            digest(&key, "[Ima\n  ge #1] Find the co\n  met", 0)
        );
        assert_eq!(digest(&key, "sea shell", 1), digest(&key, "seashell", 1));
    }
}
