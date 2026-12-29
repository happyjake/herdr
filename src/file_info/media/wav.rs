//! WAV: samples in RIFF chunks.

use super::super::{Malformed, Source};
use crate::api::schema::FormatInfo;

pub(in super::super) fn matches(head: &[u8]) -> bool {
    head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WAVE".as_slice())
}

pub(in super::super) fn read(_source: &mut Source) -> Result<FormatInfo, Malformed> {
    Err(Malformed)
}
