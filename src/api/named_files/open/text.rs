mod cache;

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use crate::api::schema::{PaneFileEdge, PaneFilePlace, PaneFileText};
use crate::platform::named_file::{self, Facts};

use super::MAX_BYTES;
pub(super) use cache::Cache;
use cache::Pages;

const CONTEXT_LINES: usize = 200;
const SCAN_BLOCK: usize = 64 * 1024;

#[derive(Clone, Copy)]
struct Line {
    byte: u64,
    number: u64,
}

impl Line {
    const START: Self = Self { byte: 0, number: 1 };
}

pub(super) fn window(
    file: &mut File,
    facts: Facts,
    budget: usize,
    place: Option<PaneFilePlace>,
    cache: &Cache,
) -> io::Result<Option<PaneFileText>> {
    let pages = cache.pages(facts);
    let window = page(file, facts.size, budget, place, &pages)?;
    if let Some(window) = &window {
        // Most reply edges are line starts already. Keep the other edges
        // so a subsequent request can continue from a cut within a line.
        let start_cut = (window.start_byte > 0
            && read_at(file, window.start_byte - 1, 1).is_ok_and(|bytes| bytes != b"\n"))
        .then_some(window.start_byte);
        let end_cut = (!window.content.is_empty() && !window.content.ends_with('\n'))
            .then_some(window.end_byte);
        pages.remember_cuts(start_cut, end_cut);
    }
    Ok(window)
}

fn page(
    file: &mut File,
    size: u64,
    budget: usize,
    place: Option<PaneFilePlace>,
    pages: &Pages,
) -> io::Result<Option<PaneFileText>> {
    match place {
        None | Some(PaneFilePlace::Edge(PaneFileEdge::Start)) => {
            forward(file, size, budget, Line::START)
        }
        Some(PaneFilePlace::Edge(PaneFileEdge::End)) => backward(file, size, budget, size, pages),
        Some(PaneFilePlace::FromByte { from_byte }) => {
            let byte = snap(file, size, from_byte, Direction::Forward, pages)?;
            let number = pages.line_number(file, size, byte)?.unwrap_or(1);
            forward(file, size, budget, Line { byte, number })
        }
        Some(PaneFilePlace::BeforeByte { before_byte }) => {
            let end = snap(file, size, before_byte, Direction::Backward, pages)?;
            backward(file, size, budget, end, pages)
        }
        Some(PaneFilePlace::Line { line }) => {
            let line = line.get();
            let first = forward(file, size, budget, Line::START)?;
            if first
                .as_ref()
                .is_some_and(|window| line <= window.content.lines().count().max(1) as u64)
            {
                return Ok(first);
            }
            let Some((context, target)) = locate_line(file, size, budget, line)? else {
                return backward(file, size, budget, size, pages);
            };
            let window = forward(file, size, budget, context)?;
            if window
                .as_ref()
                .is_some_and(|part| part.end_byte <= target.byte)
            {
                // A long target line can crowd out its context.
                forward(file, size, budget, target)
            } else {
                Ok(window)
            }
        }
    }
}

enum Direction {
    Forward,
    Backward,
}

fn snap(
    file: &mut File,
    size: u64,
    at: u64,
    direction: Direction,
    pages: &Pages,
) -> io::Result<u64> {
    let at = at.min(size);
    if at == 0 || at == size {
        return Ok(at);
    }
    let mut edge = [0; 2];
    named_file::read_exact_at(file, &mut edge, at - 1)?;
    if edge[0] == b'\n' || (edge[1] & 0xc0 != 0x80 && edge != *b"\r\n" && pages.has_cut(at)) {
        return Ok(at);
    }
    match direction {
        Direction::Forward => {
            let line = scan(file, at, size, |offset, bytes| {
                let lf = bytes.iter().position(|&byte| byte == b'\n')?;
                Some(offset + lf as u64 + 1)
            })?;
            Ok(line.unwrap_or(size))
        }
        Direction::Backward => {
            let mut end = at;
            let mut buffer = vec![0; SCAN_BLOCK];
            while end > 0 {
                let start = end.saturating_sub(SCAN_BLOCK as u64);
                let bytes = &mut buffer[..(end - start) as usize];
                named_file::read_exact_at(file, bytes, start)?;
                if let Some(lf) = bytes.iter().rposition(|&byte| byte == b'\n') {
                    return Ok(start + lf as u64 + 1);
                }
                end = start;
            }
            Ok(0)
        }
    }
}

fn locate_line(
    file: &mut File,
    size: u64,
    budget: usize,
    wanted: u64,
) -> io::Result<Option<(Line, Line)>> {
    if wanted <= 1 {
        return Ok(Some((Line::START, Line::START)));
    }
    let end = size.min(MAX_BYTES);
    let mut history = std::collections::VecDeque::from([(Line::START, 0u64)]);
    let mut number = 1;
    let mut escaped = 0;
    scan(file, 0, end, |offset, bytes| {
        for (index, &byte) in bytes.iter().enumerate() {
            escaped += escape_cost(byte) as u64;
            if byte != b'\n' {
                continue;
            }
            let byte = offset + index as u64 + 1;
            if byte == size {
                break;
            }
            number += 1;
            let line = Line { byte, number };
            if number == wanted {
                let context = history
                    .iter()
                    .find(|(_, cost)| escaped - cost < (budget / 2) as u64)
                    .map_or(line, |(line, _)| *line);
                return Some((context, line));
            }
            if history.len() == CONTEXT_LINES {
                history.pop_front();
            }
            history.push_back((line, escaped));
        }
        None
    })
}

fn forward(
    file: &mut File,
    size: u64,
    budget: usize,
    start: Line,
) -> io::Result<Option<PaneFileText>> {
    let mut bytes = read_at(
        file,
        start.byte,
        (size - start.byte).min(budget as u64) as usize,
    )?;
    let mut remaining = budget;
    let fit = bytes
        .iter()
        .take_while(|&&byte| {
            let cost = escape_cost(byte);
            if let Some(left) = remaining.checked_sub(cost) {
                remaining = left;
                true
            } else {
                false
            }
        })
        .count();
    // The extra escaped byte for CR leaves room to inspect its successor
    // in the raw buffer. If the delimiter did not fit, leave it whole.
    let fit = if fit > 0 && bytes.get(fit - 1..=fit) == Some(b"\r\n") {
        fit - 1
    } else {
        fit
    };
    bytes.truncate(fit);
    if start.byte + (fit as u64) < size && bytes.last() != Some(&b'\n') {
        if let Some(last_line_end) = bytes.iter().rposition(|byte| *byte == b'\n') {
            bytes.truncate(last_line_end + 1);
        }
    }
    Ok(make_window(
        bytes,
        start.byte,
        size,
        (size <= MAX_BYTES).then_some(start.number),
    ))
}

fn backward(
    file: &mut File,
    size: u64,
    budget: usize,
    end: u64,
    pages: &Pages,
) -> io::Result<Option<PaneFileText>> {
    // One extra byte tells whether the longest suffix already starts a line.
    let len = end.min(budget as u64 + 1) as usize;
    let offset = end - len as u64;
    let mut bytes = read_at(file, offset, len)?;
    let mut remaining = budget;
    let fit = bytes
        .iter()
        .rev()
        .take_while(|&&byte| {
            let cost = escape_cost(byte);
            if let Some(left) = remaining.checked_sub(cost) {
                remaining = left;
                true
            } else {
                false
            }
        })
        .count();
    let mut start = bytes.len() - fit;
    if start > 0 && bytes.get(start - 1..=start) == Some(b"\r\n") {
        // The reverse budget fit the LF without its CR. Leave both in the
        // omitted prefix rather than beginning the suffix with half a pair.
        start += 1;
    } else if start > 0 && bytes[start - 1] != b'\n' {
        // A terminal newline belongs to the last line. Keep part of an
        // oversize final line even when it is terminated by a newline.
        if let Some(newline) = bytes
            .get(start..bytes.len().saturating_sub(1))
            .and_then(|suffix| suffix.iter().position(|byte| *byte == b'\n'))
        {
            start += newline + 1;
        }
    }
    if offset + start as u64 > 0 && bytes.get(start.wrapping_sub(1)) != Some(&b'\n') {
        // The suffix may start inside a UTF-8 code point.
        let skipped = bytes[start..]
            .iter()
            .take_while(|&&byte| byte & 0xc0 == 0x80)
            .count();
        if skipped > 3 {
            return Ok(None);
        }
        start += skipped;
    }
    bytes.drain(..start);
    let from = offset + start as u64;
    let first_line = pages.line_number(file, size, from)?;
    Ok(make_window(bytes, from, size, first_line))
}

fn make_window(
    mut bytes: Vec<u8>,
    start: u64,
    size: u64,
    first_line: Option<u64>,
) -> Option<PaneFileText> {
    let cut = start + (bytes.len() as u64) < size;
    bytes.truncate(valid_utf8_prefix(&bytes, cut)?);
    let end = start + bytes.len() as u64;
    Some(PaneFileText {
        content: String::from_utf8(bytes).ok()?,
        start_byte: start,
        end_byte: end,
        first_line,
        more_before: start > 0,
        more_after: end < size,
    })
}

pub(super) fn valid_utf8_prefix(bytes: &[u8], cut: bool) -> Option<usize> {
    if bytes.contains(&0) {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => Some(bytes.len()),
        Err(error) if cut && error.error_len().is_none() => Some(error.valid_up_to()),
        Err(_) => None,
    }
}

pub(super) fn read_at(file: &mut File, at: u64, len: usize) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(at))?;
    let mut bytes = vec![0; len];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn scan<T>(
    file: &mut File,
    mut offset: u64,
    end: u64,
    mut visit: impl FnMut(u64, &[u8]) -> Option<T>,
) -> io::Result<Option<T>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0; SCAN_BLOCK];
    while offset < end {
        let len = (end - offset).min(buf.len() as u64) as usize;
        let block = &mut buf[..len];
        file.read_exact(block)?;
        if let Some(result) = visit(offset, block) {
            return Ok(Some(result));
        }
        offset += len as u64;
    }
    Ok(None)
}

// serde_json writes strings as UTF-8, escaping these ASCII bytes.
fn escape_cost(byte: u8) -> usize {
    match byte {
        b'"' | b'\\' | b'\t' | b'\r' | b'\n' | 0x08 | 0x0c => 2,
        0x00..=0x1f => 6,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn named_file_windows_keep_crlf_pairs_at_both_boundaries() {
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let path = std::env::temp_dir().join(format!(
            "named-file-window-{:016x}",
            u64::from_ne_bytes(random)
        ));
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let contents = b"abcdef\r\nabcdefghij\r\n";
        file.write_all(contents).unwrap();
        let size = contents.len() as u64;

        let pages = Pages::default();
        let start = page(&mut file, size, 8, None, &pages).unwrap().unwrap();
        assert_eq!(start.content, "abcdef");
        assert_eq!(start.end_byte, 6);
        assert!(start.more_after);

        let end_place = Some(PaneFilePlace::Edge(PaneFileEdge::End));
        let end = page(&mut file, size, 8, end_place, &pages)
            .unwrap()
            .unwrap();
        assert_eq!(end.content, "ghij\r\n");
        assert_eq!(end.first_line, Some(2));
        assert_eq!(end.end_byte, size);
        assert!(end.more_before && !end.more_after);

        // For a suffix whose budget fits the final LF alone, leave both
        // bytes behind rather than returning a split line ending.
        let end = page(&mut file, size, 2, end_place, &pages)
            .unwrap()
            .unwrap();
        assert_eq!(end.content, "");
        assert_eq!(end.start_byte, size);
        drop(file);
        std::fs::remove_file(path).unwrap();
    }
}
