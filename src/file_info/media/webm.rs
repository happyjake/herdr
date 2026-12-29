//! WebM and Matroska: EBML elements.

use super::super::{Malformed, Source};
use crate::api::schema::FormatInfo;

pub(in super::super) fn matches(head: &[u8]) -> bool {
    head.starts_with(b"\x1a\x45\xdf\xa3")
}

pub(in super::super) fn read(_source: &mut Source) -> Result<FormatInfo, Malformed> {
    Err(Malformed)
}
