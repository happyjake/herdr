//! Replaces exact copies of the given values in a stream of bytes.

use std::io::Write as _;

use crate::password_request::{wipe, SecretBytes};

const REPLACEMENT: &[u8] = "••••".as_bytes();

pub(crate) struct Mask {
    values: Vec<Value>,
    pending: Box<[u8]>,
    pending_len: usize,
    seen: u64,
}

struct Value {
    bytes: Vec<u8>,
    starts_at: u64,
}

impl Mask {
    pub fn new(values: &[&[u8]]) -> Self {
        let mut values: Vec<_> = values
            .iter()
            .filter(|value| !value.is_empty())
            .map(|value| Value {
                bytes: value.to_vec(),
                starts_at: 0,
            })
            .collect();
        values.sort_unstable_by_key(|value| std::cmp::Reverse(value.bytes.len()));
        let pending_capacity = values.first().map_or(0, |value| value.bytes.len() - 1);
        Self {
            values,
            pending: vec![0; pending_capacity].into_boxed_slice(),
            pending_len: 0,
            seen: 0,
        }
    }

    /// Add a value at the next byte of this stream. Any earlier pending bytes
    /// can still complete a match for an older value.
    pub fn add(&mut self, bytes: &[u8]) {
        if bytes.is_empty() || self.values.iter().any(|value| value.bytes == bytes) {
            return;
        }
        let capacity = bytes.len() - 1;
        if capacity > self.pending.len() {
            let mut pending = vec![0; capacity].into_boxed_slice();
            pending[..self.pending_len].copy_from_slice(&self.pending[..self.pending_len]);
            wipe(&mut self.pending);
            self.pending = pending;
        }
        let index = self
            .values
            .partition_point(|value| value.bytes.len() >= bytes.len());
        self.values.insert(
            index,
            Value {
                bytes: bytes.to_vec(),
                starts_at: self.seen,
            },
        );
    }

    pub fn push(&mut self, input: &[u8], out: &mut Vec<u8>) {
        let start = self.seen - self.pending_len as u64;
        self.seen += input.len() as u64;
        if self.values.is_empty() {
            out.extend_from_slice(input);
            return;
        }
        let mut combined;
        let input = if self.pending_len == 0 {
            input
        } else {
            combined = SecretBytes::with_capacity(self.pending_len + input.len());
            // Writing to SecretBytes only extends its in-memory buffer.
            let _ = combined.write_all(&self.pending[..self.pending_len]);
            let _ = combined.write_all(input);
            wipe(&mut self.pending[..self.pending_len]);
            combined.bytes()
        };
        let remaining = filter(&self.values, input, start, false, out);
        self.pending_len = remaining.len();
        self.pending[..self.pending_len].copy_from_slice(remaining);
    }

    pub fn finish(&mut self, out: &mut Vec<u8>) {
        let start = self.seen - self.pending_len as u64;
        filter(
            &self.values,
            &self.pending[..self.pending_len],
            start,
            true,
            out,
        );
        wipe(&mut self.pending[..self.pending_len]);
        self.pending_len = 0;
    }
}

fn filter<'a>(
    values: &[Value],
    mut input: &'a [u8],
    mut position: u64,
    at_eof: bool,
    out: &mut Vec<u8>,
) -> &'a [u8] {
    'scan: while let Some((&first, rest)) = input.split_first() {
        for value in values {
            if position < value.starts_at {
                continue;
            }
            if input.starts_with(&value.bytes) {
                out.extend_from_slice(REPLACEMENT);
                input = &input[value.bytes.len()..];
                position += value.bytes.len() as u64;
                continue 'scan;
            }
            // A longer match may still take precedence at this position.
            if !at_eof && value.bytes.starts_with(input) {
                return input;
            }
        }
        out.push(first);
        input = rest;
        position += 1;
    }
    input
}

impl Drop for Mask {
    fn drop(&mut self) {
        for value in &mut self.values {
            wipe(&mut value.bytes);
        }
        wipe(&mut self.pending);
    }
}

#[cfg(test)]
mod tests {
    use super::Mask;

    #[test]
    fn masks_a_match_after_a_repeated_prefix_and_prefers_the_longest() {
        let mut mask = Mask::new(&[b"aab", b"aabc", b"abc"]);
        let mut output = Vec::new();
        mask.push(b"!aaa", &mut output);
        assert_eq!(output, b"!a");
        mask.push(b"b", &mut output);
        assert_eq!(output, b"!a");
        mask.push(b"c?", &mut output);
        mask.finish(&mut output);
        assert_eq!(output, "!a••••?".as_bytes());
    }

    #[test]
    fn finishes_a_shorter_match_and_releases_an_unmatched_suffix() {
        let mut mask = Mask::new(&[b"ab", b"abc", b"abcx"]);
        let mut output = Vec::new();
        mask.push(b"abc!ab", &mut output);
        assert_eq!(output, "••••!".as_bytes());
        mask.finish(&mut output);
        assert_eq!(output, "••••!••••".as_bytes());
        mask.push(b"safe:a", &mut output);
        assert_eq!(output, "••••!••••safe:".as_bytes());
        mask.finish(&mut output);
        assert_eq!(output, "••••!••••safe:a".as_bytes());
    }

    #[test]
    fn masks_new_values_from_registration_and_keeps_earlier_matches() {
        let mut mask = Mask::new(&[b"prefix-unrelated", b"old-value"]);
        let mut output = Vec::new();
        mask.push(b"prefix", &mut output);
        assert!(output.is_empty());

        mask.add(b"prefix");
        mask.add(b"new-secret-longer-than-old");
        mask.push(b"|prefix|old-", &mut output);
        mask.push(b"value|new-secret-", &mut output);
        mask.push(b"longer-than-old", &mut output);
        mask.finish(&mut output);
        assert_eq!(output, "prefix|••••|••••|••••".as_bytes());
    }

    #[test]
    fn matches_whole_text_replacement_at_arbitrary_boundaries() {
        fn whole_text(mut input: &[u8], values: &[&[u8]]) -> Vec<u8> {
            let mut expected = Vec::new();
            while !input.is_empty() {
                let longest = values
                    .iter()
                    .filter(|value| input.starts_with(value))
                    .map(|value| value.len())
                    .max();
                if let Some(len) = longest {
                    expected.extend_from_slice("••••".as_bytes());
                    input = &input[len..];
                } else {
                    expected.push(input[0]);
                    input = &input[1..];
                }
            }
            expected
        }

        let mut seed = 19_u32;
        let mut random = |limit| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) as usize % limit
        };
        let alphabet = [b'a', b'b', b'c', 0, 255];
        for _ in 0..256 {
            let input: Vec<_> = (0..random(64))
                .map(|_| alphabet[random(alphabet.len())])
                .collect();
            let values: Vec<Vec<u8>> = (0..random(6))
                .map(|_| {
                    (0..1 + random(7))
                        .map(|_| alphabet[random(alphabet.len())])
                        .collect()
                })
                .collect();
            let values: Vec<_> = values.iter().map(Vec::as_slice).collect();
            let expected = whole_text(&input, &values);
            for split in 0..=input.len() {
                let mut mask = Mask::new(&values);
                let mut output = Vec::new();
                mask.push(&input[..split], &mut output);
                for byte in input[split..].chunks(1) {
                    mask.push(byte, &mut output);
                }
                mask.finish(&mut output);
                assert_eq!(
                    output, expected,
                    "input {input:?}, values {values:?}, split {split}"
                );
            }
        }
    }
}
