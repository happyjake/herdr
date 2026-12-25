//! Replaces exact copies of the given values in a stream of bytes.

use std::io::Write as _;

use crate::password_request::{wipe, SecretBytes};

const REPLACEMENT: &[u8] = "••••".as_bytes();

pub(crate) struct Mask {
    values: Vec<Vec<u8>>,
    pending: Box<[u8]>,
    pending_len: usize,
}

impl Mask {
    pub fn new(values: &[&[u8]]) -> Self {
        let mut values: Vec<_> = values
            .iter()
            .filter(|value| !value.is_empty())
            .map(|value| value.to_vec())
            .collect();
        values.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
        let pending_capacity = values.first().map_or(0, |value| value.len() - 1);
        Self {
            values,
            pending: vec![0; pending_capacity].into_boxed_slice(),
            pending_len: 0,
        }
    }

    pub fn push(&mut self, input: &[u8], out: &mut Vec<u8>) {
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
        let remaining = filter(&self.values, input, false, out);
        self.pending_len = remaining.len();
        self.pending[..self.pending_len].copy_from_slice(remaining);
    }

    pub fn finish(&mut self, out: &mut Vec<u8>) {
        filter(&self.values, &self.pending[..self.pending_len], true, out);
        wipe(&mut self.pending[..self.pending_len]);
        self.pending_len = 0;
    }
}

fn filter<'a>(
    values: &[Vec<u8>],
    mut input: &'a [u8],
    at_eof: bool,
    out: &mut Vec<u8>,
) -> &'a [u8] {
    'scan: while let Some((&first, rest)) = input.split_first() {
        for value in values {
            if input.starts_with(value) {
                out.extend_from_slice(REPLACEMENT);
                input = &input[value.len()..];
                continue 'scan;
            }
            // A longer match may still take precedence at this position.
            if !at_eof && value.starts_with(input) {
                return input;
            }
        }
        out.push(first);
        input = rest;
    }
    input
}

impl Drop for Mask {
    fn drop(&mut self) {
        for value in &mut self.values {
            wipe(value);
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
