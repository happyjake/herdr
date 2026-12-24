//! A Debian package: an `ar` archive of two tars. What it installs is listed
//! as it lies on the system, and its control files under `DEBIAN`, the folder
//! the package was built with.
//!
//! The names are only in the tars, so both are unpacked to their ends. Nothing
//! of their content is kept.

use std::cell::Cell;

use super::packed::{by_ending, ended, Part};
use super::{tar, File, Parsed, Stop, Tree, Under};

const START: &[u8] = b"!<arch>\n";
const HEADER: u64 = 60;
/// The length of the name a header starts with.
const NAME: usize = 16;

/// Whether a file starts as a package. Its first member tells it from any
/// other `ar` archive, such as a static library.
pub(crate) fn matches(head: &[u8]) -> bool {
    head.strip_prefix(START)
        .and_then(|header| header.get(..NAME))
        .is_some_and(|name| member(name) == b"debian-binary")
}

/// A member's name without what fills its field. Some writers end it in a
/// slash.
fn member(field: &[u8]) -> &[u8] {
    let name = field.trim_ascii_end();
    name.strip_suffix(b"/").unwrap_or(name)
}

pub(super) fn walk(mut file: File, tree: &mut Tree) -> Parsed<bool> {
    let mut at = START.len() as u64;
    loop {
        // Without the member that is installed the package ended early.
        let mut header = [0; HEADER as usize];
        file.read_at(at, &mut header)?;
        if header[58..] != *b"`\n" {
            return Err(Stop::Invalid);
        }
        let name = member(&header[..NAME]);
        let len = std::str::from_utf8(header[48..58].trim_ascii())
            .ok()
            .and_then(|len| len.parse::<u64>().ok())
            .ok_or(Stop::Invalid)?;
        let start = at + HEADER;
        let short = Cell::new(false);
        if let Some(ending) = name.strip_prefix(b"control.tar") {
            let mut control = Under::new(tree, "DEBIAN", b"DEBIAN");
            let walked = unpacked(&mut file, ending, start, len, &short)
                .and_then(|content| tar::walk(content, &mut control));
            if ended(walked, &short)? {
                return Ok(true);
            }
        } else if let Some(ending) = name.strip_prefix(b"data.tar") {
            let walked = unpacked(&mut file, ending, start, len, &short)
                .and_then(|content| tar::walk(content, tree));
            return ended(walked, &short);
        }
        at = start
            .checked_add(len)
            .and_then(|end| end.checked_next_multiple_of(2))
            .ok_or(Stop::Invalid)?;
    }
}

fn unpacked<'a>(
    file: &'a mut File,
    ending: &[u8],
    at: u64,
    len: u64,
    short: &'a Cell<bool>,
) -> Parsed<impl tar::Stream + 'a> {
    let content = by_ending(ending, Part::new(file, at, len, short)?)?;
    Ok(tar::Inflated::new(content, u64::MAX))
}
