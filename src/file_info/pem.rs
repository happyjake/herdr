//! PEM: text with blocks in it, each named by the label on its first line.
//!
//! The secret rules read labels with this in the server, so it takes nothing
//! for granted: a marker that is not where a block needs it ends the reading.

const BEGIN: &[u8] = b"-----BEGIN";
const END: &[u8] = b"-----END";
const DASHES: &[u8] = b"-----";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Block<'a> {
    pub(crate) label: &'a [u8],
    /// What stands between the first line and the last.
    pub(crate) body: &'a [u8],
}

/// A marker outside its place: in the middle of a line, without its label, or
/// without the other marker of its block.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Misplaced;

/// The blocks of a text in their order. Lines between them may say anything.
pub(crate) fn blocks(text: &[u8]) -> Blocks<'_> {
    Blocks { rest: text }
}

pub(crate) struct Blocks<'a> {
    rest: &'a [u8],
}

enum Line<'a> {
    Begin(&'a [u8]),
    End(&'a [u8]),
    Other,
}

impl<'a> Blocks<'a> {
    /// The next line's meaning, or `None` at the end of the text.
    fn line(&mut self) -> Option<Result<Line<'a>, Misplaced>> {
        if self.rest.is_empty() {
            return None;
        }
        let end = self.rest.iter().position(|&byte| byte == b'\n');
        let (line, rest) = match end {
            Some(end) => (&self.rest[..end], &self.rest[end + 1..]),
            None => (self.rest, &[][..]),
        };
        self.rest = rest;
        Some(meaning(line.trim_ascii_end()))
    }

    fn block(&mut self) -> Option<Result<Block<'a>, Misplaced>> {
        let label = loop {
            match self.line()? {
                Ok(Line::Begin(label)) => break label,
                Ok(Line::Other) => {}
                Ok(Line::End(_)) | Err(Misplaced) => return Some(Err(Misplaced)),
            }
        };
        let start = self.rest;
        loop {
            let len = start.len() - self.rest.len();
            match self.line() {
                Some(Ok(Line::Other)) => {}
                Some(Ok(Line::End(end))) if end == label => {
                    let body = &start[..len];
                    return Some(Ok(Block { label, body }));
                }
                _ => return Some(Err(Misplaced)),
            }
        }
    }
}

impl<'a> Iterator for Blocks<'a> {
    type Item = Result<Block<'a>, Misplaced>;

    fn next(&mut self) -> Option<Self::Item> {
        let block = self.block();
        if matches!(block, Some(Err(_))) {
            self.rest = &[];
        }
        block
    }
}

fn meaning(line: &[u8]) -> Result<Line<'_>, Misplaced> {
    let label = |marker: &[u8]| {
        line.strip_prefix(marker)?
            .strip_prefix(b" ")?
            .strip_suffix(DASHES)
    };
    if let Some(label) = label(BEGIN) {
        return Ok(Line::Begin(label));
    }
    if let Some(label) = label(END) {
        return Ok(Line::End(label));
    }
    // Most lines have no dash at all.
    let holds = |marker: &[u8]| line.windows(marker.len()).any(|part| part == marker);
    if line.contains(&b'-') && (holds(BEGIN) || holds(END)) {
        return Err(Misplaced);
    }
    Ok(Line::Other)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(text: &str) -> Option<Vec<String>> {
        blocks(text.as_bytes())
            .map(|block| {
                let label = block.ok()?.label.to_vec();
                String::from_utf8(label).ok()
            })
            .collect()
    }

    #[test]
    fn blocks_are_named_by_their_labels() {
        let text = "words - and -- dashes\n-----BEGIN A B-----\nQUJD\nREVG\n-----END A B-----\n\
            between\r\n-----BEGIN C-----\r\n-----END C-----";
        let found: Vec<_> = blocks(text.as_bytes()).collect();
        let block = |label, body| Ok(Block { label, body });
        assert_eq!(found, [block(b"A B", b"QUJD\nREVG\n"), block(b"C", b"")]);
        assert_eq!(labels(""), Some(vec![]));
        assert_eq!(labels("no block\n"), Some(vec![]));
    }

    #[test]
    fn a_marker_outside_its_place_ends_the_reading() {
        let good = "-----BEGIN A-----\nQUJD\n-----END A-----\n";
        assert_eq!(labels(good), Some(vec!["A".into()]));
        for bad in [
            "-----BEGIN A-----\nQUJD\n",
            "-----BEGIN A-----\n-----BEGIN B-----\n-----END B-----\n-----END A-----\n",
            "-----BEGIN A-----\n-----END B-----\n",
            "-----END A-----\n",
            "words -----BEGIN A-----\n-----END A-----\n",
            " -----BEGIN A-----\n-----END A-----\n",
            "words\r-----BEGIN A-----\r-----END A-----\r",
            "-----BEGIN A----- words\n-----END A-----\n",
            "-----BEGINNING\n",
            "-----BEGIN\n",
        ] {
            assert_eq!(labels(bad), None, "{bad}");
            assert_eq!(labels(&format!("{good}{bad}")), None, "{bad}");
        }
    }
}
