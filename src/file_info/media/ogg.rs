//! Ogg: pages of Opus, Vorbis and others.

use super::super::{Malformed, Source};
use crate::api::schema::FormatInfo;

pub(in super::super) fn matches(head: &[u8]) -> bool {
    head.starts_with(b"OggS")
}

pub(in super::super) fn read(_source: &mut Source) -> Result<FormatInfo, Malformed> {
    Err(Malformed)
}
