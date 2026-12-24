//! What the server can say about a file whose format it reads.
//!
//! [`FORMATS`] is the registry. A new format is a module beside this one, its
//! line in the table, and a folder of fixtures in `tests/fixtures/file-info`.
//! Readers run only in the helper process (see [`helper`]), so a parser that
//! crashes, loops or runs out of memory takes nothing else down.

pub(crate) mod helper;
mod macho;
#[cfg(debug_assertions)]
mod test_formats;

use std::io::{self, Read, Seek, SeekFrom};

use crate::api::schema::{FormatInfo, InfoPart};

/// How much of a file's start a format is recognized by.
pub(crate) const HEAD_BYTES: usize = 8192;
/// The most JSON one file's info may take.
const MAX_INFO_BYTES: usize = 1_000_000;
/// The most bytes [`Source::bytes`] reads at once, whatever length a file claims.
const MAX_READ_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) struct Format {
    /// The word clients see.
    pub(crate) name: &'static str,
    /// Lowercase name endings, dot included. Empty takes any name.
    endings: &'static [&'static str],
    /// Whether the first bytes, at most [`HEAD_BYTES`], confirm the format.
    matches: fn(&[u8]) -> bool,
    /// A text file of this format opens on its info, with the source second.
    pub(crate) info_first: bool,
    read: fn(&mut Source) -> Result<FormatInfo, Malformed>,
}

/// Every format this server reads. The first line that takes a file wins.
const FORMATS: &[Format] = &[Format {
    name: "macho",
    endings: &[],
    matches: macho::matches,
    info_first: false,
    read: macho::read,
}];

fn formats() -> impl Iterator<Item = &'static Format> {
    #[cfg(debug_assertions)]
    return FORMATS.iter().chain(test_formats::FORMATS);
    #[cfg(not(debug_assertions))]
    FORMATS.iter()
}

/// The format a file has, by its name's ending and then its first bytes.
pub(crate) fn recognize(name: &str, head: &[u8]) -> Option<&'static Format> {
    let name = name.to_ascii_lowercase();
    formats().find(|format| {
        (format.endings.is_empty() || format.endings.iter().any(|ending| name.ends_with(ending)))
            && (format.matches)(head)
    })
}

/// The file does not read as its format.
#[derive(Debug, PartialEq, Eq)]
struct Malformed;

impl From<io::Error> for Malformed {
    fn from(_: io::Error) -> Self {
        Self
    }
}

trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

/// The file a reader reads.
struct Source {
    inner: Box<dyn ReadSeek>,
    size: u64,
}

impl Source {
    fn new(mut inner: impl Read + Seek + 'static) -> io::Result<Self> {
        let size = inner.seek(SeekFrom::End(0))?;
        inner.rewind()?;
        Ok(Self {
            inner: Box::new(inner),
            size,
        })
    }

    /// Exactly `len` bytes at `offset`. A range outside the file, or one too
    /// long to hold, is malformed: such a length comes from the file itself.
    fn bytes(&mut self, offset: u64, len: u64) -> Result<Vec<u8>, Malformed> {
        let end = offset.checked_add(len).ok_or(Malformed)?;
        if end > self.size || len > MAX_READ_BYTES {
            return Err(Malformed);
        }
        self.inner.seek(SeekFrom::Start(offset))?;
        let mut bytes = vec![0; len as usize];
        self.inner.read_exact(&mut bytes)?;
        Ok(bytes)
    }
}

/// A name found in a file, as text that is safe to show on one line.
fn display(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .map(|ch| {
            let hidden = ch.is_control()
                || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
            if hidden {
                '\u{fffd}'
            } else {
                ch
            }
        })
        .collect()
}

/// Cut the longest lists and tables until the info fits, keeping their totals.
fn cut_to_fit(info: &mut FormatInfo, limit: usize) -> serde_json::Result<()> {
    loop {
        let len = serde_json::to_vec(info)?.len();
        if len <= limit {
            return Ok(());
        }
        // Room for the `total` a first cut adds.
        let excess = len - limit + 32;
        let parts = info
            .parts
            .iter_mut()
            .chain(info.pages.values_mut().flat_map(|page| &mut page.parts));
        let mut longest: Option<(usize, Vec<usize>, &mut InfoPart)> = None;
        for part in parts {
            let sizes: Vec<usize> = match &*part {
                InfoPart::List { items, .. } => encoded_sizes(items)?,
                InfoPart::Table { rows, .. } => encoded_sizes(rows)?,
                InfoPart::Rows { .. }
                | InfoPart::Tree { .. }
                | InfoPart::Picture { .. }
                | InfoPart::Unknown => continue,
            };
            let sum = sizes.iter().sum();
            if longest.as_ref().is_none_or(|(most, ..)| sum > *most) {
                longest = Some((sum, sizes, part));
            }
        }
        let Some((_, sizes, part)) = longest.filter(|(_, sizes, _)| !sizes.is_empty()) else {
            // Nothing is left to cut. The server refuses an answer this long.
            return Ok(());
        };
        let mut freed = 0;
        let mut keep = sizes.len();
        while keep > 0 && freed < excess {
            keep -= 1;
            freed += sizes[keep];
        }
        match part {
            InfoPart::List { items, total, .. } => {
                total.get_or_insert(items.len() as u64);
                items.truncate(keep);
            }
            InfoPart::Table { rows, total, .. } => {
                total.get_or_insert(rows.len() as u64);
                rows.truncate(keep);
            }
            InfoPart::Rows { .. }
            | InfoPart::Tree { .. }
            | InfoPart::Picture { .. }
            | InfoPart::Unknown => {}
        }
    }
}

/// The length of each item in a JSON array, its comma included.
fn encoded_sizes(items: &[impl serde::Serialize]) -> serde_json::Result<Vec<usize>> {
    items
        .iter()
        .map(|item| Ok(serde_json::to_vec(item)?.len() + 1))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::InfoPage;

    fn list(count: usize, total: Option<u64>) -> InfoPart {
        InfoPart::List {
            title: None,
            items: vec!["x".repeat(20); count],
            total,
        }
    }

    #[test]
    fn a_cut_takes_the_longest_list_and_keeps_a_known_total() {
        let mut info = FormatInfo {
            format: "test".into(),
            title: "Test".into(),
            parts: vec![list(3, None), list(100, Some(900))],
            pages: [(
                "more".to_owned(),
                InfoPage {
                    title: "More".into(),
                    parts: vec![list(200, None)],
                },
            )]
            .into(),
        };
        cut_to_fit(&mut info, 3000).unwrap();
        let len = serde_json::to_vec(&info).unwrap().len();
        assert!((2900..=3000).contains(&len), "{len}");
        assert_eq!(info.parts[0], list(3, None));
        let lengths = |part: &InfoPart| match part {
            InfoPart::List { items, total, .. } => (items.len(), *total),
            _ => unreachable!(),
        };
        assert_eq!(lengths(&info.parts[1]).1, Some(900));
        let (left, total) = lengths(&info.pages["more"].parts[0]);
        assert!(left < 200);
        assert_eq!(total, Some(200));
    }

    #[test]
    fn a_source_refuses_ranges_outside_the_file() {
        let mut source = Source::new(io::Cursor::new(b"0123456789".to_vec())).unwrap();
        assert_eq!(source.bytes(8, 2), Ok(b"89".to_vec()));
        assert_eq!(source.bytes(10, 0), Ok(Vec::new()));
        for (offset, len) in [(8, 3), (11, 0), (u64::MAX, 2), (0, u64::MAX)] {
            assert_eq!(source.bytes(offset, len), Err(Malformed), "{offset} {len}");
        }
    }

    #[test]
    fn names_are_shown_without_control_and_direction_characters() {
        assert_eq!(display(b"a\n\x1b[31m\xff"), "a\u{fffd}\u{fffd}[31m\u{fffd}");
        assert_eq!(display("a\u{202e}b é".as_bytes()), "a\u{fffd}b é");
    }

    #[test]
    fn every_format_has_its_own_name() {
        let mut names: Vec<_> = formats().map(|format| format.name).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count);
    }
}
