//! MP3: frames in a row, with tags before and behind them.

use super::super::{Malformed, Source};
use crate::api::schema::FormatInfo;

pub(in super::super) fn matches(head: &[u8]) -> bool {
    head.starts_with(b"ID3") || matches!(head, [0xff, second, ..] if second & 0xe0 == 0xe0)
}

pub(in super::super) fn read(_source: &mut Source) -> Result<FormatInfo, Malformed> {
    Err(Malformed)
}
