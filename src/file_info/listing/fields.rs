//! The fields of a header that is held in memory. A field past the header's
//! end is damage: whoever read the header had all of it.

use crate::api::named_files::archive::{Parsed, Stop};

/// 1970 as Windows counts time, in milliseconds from 1601.
const UNIX_EPOCH_MS: i128 = 11_644_473_600_000;

#[derive(Clone, Copy)]
pub(super) struct Fields<'a>(pub(super) &'a [u8]);

impl<'a> Fields<'a> {
    pub(super) fn take(&mut self, len: u64) -> Parsed<&'a [u8]> {
        let len = usize::try_from(len).map_err(|_| Stop::Invalid)?;
        let (taken, rest) = self.0.split_at_checked(len).ok_or(Stop::Invalid)?;
        self.0 = rest;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Parsed<[u8; N]> {
        let (taken, rest) = self.0.split_first_chunk().ok_or(Stop::Invalid)?;
        self.0 = rest;
        Ok(*taken)
    }

    pub(super) fn u8(&mut self) -> Parsed<u8> {
        self.array().map(|[byte]| byte)
    }

    pub(super) fn u16(&mut self) -> Parsed<u16> {
        self.array().map(u16::from_le_bytes)
    }

    pub(super) fn u32(&mut self) -> Parsed<u32> {
        self.array().map(u32::from_le_bytes)
    }

    pub(super) fn u64(&mut self) -> Parsed<u64> {
        self.array().map(u64::from_le_bytes)
    }
}

/// A Windows time, in steps of 100 nanoseconds, as milliseconds from 1970.
pub(super) fn windows_time(time: u64) -> i128 {
    i128::from(time / 10_000) - UNIX_EPOCH_MS
}

/// UTF-16 as text, and as bytes that also keep apart what is no text: a lone
/// half of a pair is written as UTF-8 would write its number.
pub(super) fn utf16(units: impl IntoIterator<Item = u16>) -> (String, Vec<u8>) {
    let (mut text, mut stored) = (String::new(), Vec::new());
    for ch in char::decode_utf16(units) {
        match ch {
            Ok(ch) => {
                text.push(ch);
                stored.extend(ch.encode_utf8(&mut [0; 4]).bytes());
            }
            Err(half) => {
                let half = half.unpaired_surrogate();
                text.push(char::REPLACEMENT_CHARACTER);
                stored.extend([
                    0xe0 | (half >> 12) as u8,
                    0x80 | (half >> 6 & 0x3f) as u8,
                    0x80 | (half & 0x3f) as u8,
                ]);
            }
        }
    }
    (text, stored)
}
