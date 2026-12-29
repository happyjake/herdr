//! MP4, QuickTime and M4A: boxes in boxes.

use super::super::{Malformed, Source};
use crate::api::schema::FormatInfo;

pub(in super::super) fn matches(head: &[u8]) -> bool {
    head.get(4..8) == Some(b"ftyp".as_slice())
}

pub(in super::super) fn read(_source: &mut Source) -> Result<FormatInfo, Malformed> {
    Err(Malformed)
}
