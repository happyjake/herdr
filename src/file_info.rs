//! What the server can say about a file whose format it reads.
//!
//! [`FORMATS`] is the registry. A new format is a module beside this one, its
//! line in the table, and a folder of fixtures in `tests/fixtures/file-info`.
//! Readers run only in the helper process (see [`helper`]), so a parser that
//! crashes, loops or runs out of memory takes nothing else down.

mod ber;
mod class;
pub(crate) mod compressed;
mod dex;
mod dmg;
mod elf;
pub(crate) mod entry;
mod font;
pub(crate) mod helper;
mod links;
pub(crate) mod listing;
mod macho;
mod media;
mod mobileprovision;
pub(crate) mod package;
mod pe;
pub(crate) mod pem;
mod plist;
mod region;
mod sqlite;
#[cfg(debug_assertions)]
mod test_formats;
mod toml;
mod tree;
pub(crate) use tree::Encoding as TreeEncoding;
mod wasm;
mod x509;
mod xml;
mod yaml;

use std::io::{self, Read, Seek, SeekFrom};

use base64::Engine as _;
use serde::Serialize;

use crate::api::named_files::archive::tar;
use crate::api::schema::{FileInfoDiagnostic, FormatInfo, InfoPart};

use listing::EntryPath;

/// How much of a file's start a format is recognized by.
pub(crate) const HEAD_BYTES: usize = 8192;
/// The most JSON one file's info may take.
const MAX_INFO_BYTES: usize = 1_000_000;
/// The largest file of a [`PARSED`] format.
const MAX_PARSED_BYTES: u64 = 1024 * 1024;
/// The most bytes [`Source::bytes`] reads at once, whatever length a file claims.
const MAX_READ_BYTES: u64 = 16 * 1024 * 1024;
/// The most bytes [`Source::bytes`] hands out in one run, all reads together.
/// This bounds what a reader can hold, whatever counts and offsets a file claims.
const READ_BUDGET: u64 = 64 * 1024 * 1024;
/// The most entries of an archive one info may be read from.
const MAX_ORIGINS: usize = 32;
const MAX_PICTURE_BYTES: usize = 262_144;
const MAX_PICTURE_PIXELS: u64 = 4_194_304;

pub(crate) struct Format {
    /// The word clients see.
    pub(crate) name: &'static str,
    /// Lowercase name endings, dot included. Empty takes any name.
    endings: &'static [&'static str],
    /// Whether the first bytes, at most [`HEAD_BYTES`], confirm the format.
    matches: Option<fn(&[u8]) -> bool>,
    /// A text file of this format opens on its info, with the source second.
    pub(crate) info_first: bool,
    /// The format is an archive's. An archive's first bytes can be the name of
    /// a file in it, so only such a format may stand for one.
    container: bool,
    read: fn(&mut Source) -> Result<FormatInfo, Malformed>,
}

/// Every format this server reads. The first line that takes a file wins.
const FORMATS: &[Format] = &[
    Format {
        name: "macho",
        endings: &[],
        matches: Some(macho::matches),
        info_first: false,
        container: false,
        read: macho::read,
    },
    Format {
        name: "elf",
        endings: &[],
        matches: Some(elf::matches),
        info_first: false,
        container: false,
        read: elf::read,
    },
    Format {
        name: "pe",
        endings: &[],
        matches: Some(pe::matches),
        info_first: false,
        container: false,
        read: pe::read,
    },
    // Before any format that takes XML in general.
    Format {
        name: "plist",
        endings: &[],
        matches: Some(plist::matches),
        info_first: false,
        container: false,
        read: plist::read,
    },
    Format {
        name: "class",
        endings: &[],
        matches: Some(class::matches),
        info_first: false,
        container: false,
        read: class::read,
    },
    Format {
        name: "dex",
        endings: &[],
        matches: Some(dex::matches),
        info_first: false,
        container: false,
        read: dex::read,
    },
    Format {
        name: "wasm",
        endings: &[],
        matches: Some(wasm::matches),
        info_first: false,
        container: false,
        read: wasm::read,
    },
    Format {
        name: "font",
        endings: &[".ttf", ".otf", ".ttc", ".woff", ".woff2"],
        matches: Some(font::matches),
        info_first: false,
        container: false,
        read: font::read,
    },
    Format {
        name: "sqlite",
        endings: &[],
        matches: Some(sqlite::matches),
        info_first: false,
        container: false,
        read: sqlite::read,
    },
    Format {
        name: "x509",
        endings: &[".cer", ".crt", ".der", ".pem"],
        matches: Some(x509::matches),
        info_first: true,
        container: false,
        read: x509::read,
    },
    Format {
        name: "mobileprovision",
        endings: &[".mobileprovision", ".provisionprofile"],
        matches: Some(mobileprovision::matches),
        info_first: false,
        container: false,
        read: mobileprovision::read,
    },
    Format {
        name: "apk",
        endings: &[".apk"],
        matches: Some(package::matches),
        info_first: false,
        container: true,
        read: package::apk::read,
    },
    Format {
        name: "ipa",
        endings: &[".ipa"],
        matches: Some(package::matches),
        info_first: false,
        container: true,
        read: package::ipa::read,
    },
    Format {
        name: "jar",
        endings: &[".jar"],
        matches: Some(package::matches),
        info_first: false,
        container: true,
        read: package::jar::read,
    },
    Format {
        name: "dmg",
        endings: &[".dmg"],
        matches: Some(dmg::matches),
        info_first: false,
        container: true,
        read: dmg::read,
    },
    Format {
        name: "mp4",
        endings: &[],
        matches: None,
        info_first: false,
        container: false,
        read: media::iso::read,
    },
    Format {
        name: "webm",
        endings: &[],
        matches: None,
        info_first: false,
        container: false,
        read: media::webm::read,
    },
    Format {
        name: "mp3",
        endings: &[],
        matches: None,
        info_first: false,
        container: false,
        read: media::mpeg::read,
    },
    Format {
        name: "wav",
        endings: &[],
        matches: None,
        info_first: false,
        container: false,
        read: media::wav::read,
    },
    Format {
        name: "ogg",
        endings: &[],
        matches: None,
        info_first: false,
        container: false,
        read: media::ogg::read,
    },
    Format {
        name: "flac",
        endings: &[],
        matches: None,
        info_first: false,
        container: false,
        read: media::flac::read,
    },
];

/// Text formats, read whole and so only up to [`MAX_PARSED_BYTES`]. A name and
/// a first look are all that names them, so they are tried after [`FORMATS`].
const PARSED: &[Format] = &[
    Format {
        name: "yaml",
        endings: &[".yaml", ".yml"],
        matches: Some(tree::matches),
        info_first: false,
        container: false,
        read: yaml::read,
    },
    Format {
        name: "toml",
        endings: &[".toml"],
        matches: Some(tree::matches),
        info_first: false,
        container: false,
        read: toml::read,
    },
    Format {
        name: "xml",
        endings: &[".xml"],
        matches: Some(xml::matches),
        info_first: false,
        container: false,
        read: xml::read,
    },
];

impl Format {
    /// Whether only a text file has this format.
    pub(crate) fn is_text(&self) -> bool {
        PARSED.iter().any(|parsed| parsed.name == self.name)
    }

    /// Whether a name in lowercase has an ending this format wants.
    fn takes(&self, name: &str) -> bool {
        self.endings.is_empty() || self.endings.iter().any(|ending| name.ends_with(ending))
    }

    /// The largest file that has this format. A larger one could not be read.
    fn max_bytes(&self) -> u64 {
        match self.name {
            "x509" => x509::MAX_BYTES,
            _ if self.is_text() => MAX_PARSED_BYTES,
            _ => u64::MAX,
        }
    }
}

fn formats() -> impl Iterator<Item = &'static Format> {
    #[cfg(debug_assertions)]
    return FORMATS.iter().chain(PARSED).chain(test_formats::FORMATS);
    #[cfg(not(debug_assertions))]
    FORMATS.iter().chain(PARSED)
}

/// The format a file of `size` bytes has, by its name's ending and then its
/// first bytes. The whole file can still turn out not to read as it.
pub(crate) fn recognize(name: &str, head: &[u8], size: u64) -> Option<&'static Format> {
    if tar::valid_header_prefix(head) {
        return recognize_archive(name, head);
    }
    let formats = formats().filter(|format| size <= format.max_bytes());
    recognize_among(formats, name, head)
}

/// The format of a file already known to be an archive.
pub(crate) fn recognize_archive(name: &str, head: &[u8]) -> Option<&'static Format> {
    recognize_among(formats().filter(|format| format.container), name, head)
}

/// The disk image format, for a file that is one: its name says so, and either
/// its last bytes or the start of an encrypted image do too.
pub(crate) fn recognize_disk_image(
    name: &str,
    head: &[u8],
    size: u64,
    read_at: impl FnOnce(&mut [u8], u64) -> io::Result<()>,
) -> Option<&'static Format> {
    let format = disk_image()?;
    let named = format.takes(&name.to_ascii_lowercase());
    (named
        && (format.matches.is_some_and(|matches| matches(head)) || dmg::has_trailer(size, read_at)))
    .then_some(format)
}

/// The format of a video or a sound file, by the media type its bytes gave it.
pub(crate) fn recognize_media(media_type: &str) -> Option<&'static Format> {
    let name = match media_type {
        "video/mp4" | "video/quicktime" | "audio/mp4" => "mp4",
        "video/webm" | "audio/webm" => "webm",
        "audio/mpeg" => "mp3",
        "audio/wav" => "wav",
        "audio/ogg" => "ogg",
        "audio/flac" => "flac",
        _ => return None,
    };
    FORMATS.iter().find(|format| format.name == name)
}

pub(crate) fn disk_image() -> Option<&'static Format> {
    FORMATS.iter().find(|format| format.name == "dmg")
}

fn recognize_among(
    mut formats: impl Iterator<Item = &'static Format>,
    name: &str,
    head: &[u8],
) -> Option<&'static Format> {
    let name = name.to_ascii_lowercase();
    formats
        .find(|format| format.takes(&name) && format.matches.is_some_and(|matches| matches(head)))
}

/// The file does not read as its format.
#[derive(Debug, PartialEq, Eq)]
struct Malformed {
    diagnostic: Option<Box<FileInfoDiagnostic>>,
}

#[allow(non_upper_case_globals)] // The unlocated refusal used by binary readers.
const Malformed: Malformed = Malformed { diagnostic: None };

impl From<io::Error> for Malformed {
    fn from(_: io::Error) -> Self {
        Malformed
    }
}

trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

/// The file a reader reads.
struct Source {
    inner: Box<dyn ReadSeek>,
    size: u64,
    /// What is left of [`READ_BUDGET`].
    left: u64,
    /// The reader asked for more than one read or the whole run may take. The
    /// run then ends as too large, whatever the reader made of the refusal.
    overdrawn: bool,
    /// The entries of the archive that this run told something of. Only the
    /// server knows which entries are locked, so it gets to see these.
    origins: Vec<EntryPath>,
    tree_encoding: TreeEncoding,
}

impl Source {
    fn new(mut inner: impl Read + Seek + 'static) -> io::Result<Self> {
        let size = inner.seek(SeekFrom::End(0))?;
        inner.rewind()?;
        Ok(Self {
            inner: Box::new(inner),
            size,
            left: READ_BUDGET,
            overdrawn: false,
            origins: Vec::new(),
            tree_encoding: TreeEncoding::Legacy,
        })
    }

    /// Note an entry before anything in it, or its name, goes into the info.
    fn tells_of(&mut self, entry: EntryPath) -> Result<(), Malformed> {
        if self.origins.len() == MAX_ORIGINS {
            return Err(self.too_large());
        }
        self.origins.push(entry);
        Ok(())
    }

    /// Whether a range the file names lies inside it.
    fn holds(&self, offset: u64, len: u64) -> bool {
        offset.checked_add(len).is_some_and(|end| end <= self.size)
    }

    /// Exactly `len` bytes at `offset`. A range outside the file is malformed.
    /// One longer than [`MAX_READ_BYTES`] ends the run as too large, and so do
    /// reads that pass [`READ_BUDGET`] together, repeated ones counted again.
    fn bytes(&mut self, offset: u64, len: u64) -> Result<Vec<u8>, Malformed> {
        let end = offset.checked_add(len).ok_or(Malformed)?;
        if end > self.size {
            return Err(Malformed);
        }
        match self.left.checked_sub(len) {
            Some(left) if len <= MAX_READ_BYTES => self.left = left,
            _ => {
                self.overdrawn = true;
                return Err(Malformed);
            }
        }
        self.inner.seek(SeekFrom::Start(offset))?;
        let mut bytes = vec![0; len as usize];
        self.inner.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    /// The refusal of a file that reads as its format but holds more than an
    /// info can say. The run ends as if it had read too much.
    fn too_large(&mut self) -> Malformed {
        self.overdrawn = true;
        Malformed
    }
}

/// A name found in a file, as text that is safe to show on one line.
pub(crate) fn display(bytes: &[u8]) -> String {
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

/// Names on their way into a list. It keeps no more than one info can carry
/// and counts the rest, so a file cannot make it grow.
#[derive(Default)]
struct Names {
    kept: Vec<String>,
    kept_bytes: usize,
    total: u64,
}

impl Names {
    fn push(&mut self, name: &[u8]) {
        // Each name's quotes and comma count too, so empty names add up.
        self.kept_bytes = self.kept_bytes.saturating_add(name.len() + 3);
        if self.kept_bytes <= MAX_INFO_BYTES {
            self.kept.push(display(name));
        }
        self.total += 1;
    }

    fn into_list(self, title: Option<String>) -> InfoPart {
        InfoPart::List {
            title,
            total: (self.total > self.kept.len() as u64).then_some(self.total),
            items: self.kept,
            cut: false,
        }
    }
}

/// Leave out the pictures a client would refuse to draw.
fn drop_bad_pictures(info: &mut FormatInfo) {
    let pages = info.pages.values_mut().map(|page| &mut page.parts);
    for parts in std::iter::once(&mut info.parts).chain(pages) {
        parts.retain(|part| match part {
            InfoPart::Picture {
                media_type,
                b64,
                px,
                ..
            } => media_type == "image/png" && is_small_png(b64, *px),
            _ => true,
        });
    }
}

/// Whether `b64` is a PNG within the limits whose own header says `px`.
fn is_small_png(b64: &str, px: [u32; 2]) -> bool {
    // The signature, then the length and name of the header chunk.
    const START: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR";
    if b64.len() > MAX_PICTURE_BYTES.div_ceil(3) * 4 {
        return false;
    }
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else {
        return false;
    };
    let [width, height] = px;
    let size = [width.to_be_bytes(), height.to_be_bytes()].concat();
    bytes.len() <= MAX_PICTURE_BYTES
        && bytes
            .strip_prefix(START)
            .is_some_and(|rest| rest.starts_with(&size))
        && (1..=MAX_PICTURE_PIXELS).contains(&(u64::from(width) * u64::from(height)))
}

/// An info as a reply carries it, with the reply's `type` beside its fields.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Sent<'a> {
    PaneFileInfo(&'a FormatInfo),
}

/// Cut the longest lists and tables until the info, as it is sent, fits, and
/// keep their totals. False when nothing is left to cut and it still does not.
fn cut_to_fit(info: &mut FormatInfo, limit: usize) -> serde_json::Result<bool> {
    loop {
        let len = serde_json::to_vec(&Sent::PaneFileInfo(info))?.len();
        if len <= limit {
            return Ok(true);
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
            return Ok(false);
        };
        let mut freed = 0;
        let mut keep = sizes.len();
        while keep > 0 && freed < excess {
            keep -= 1;
            freed += sizes[keep];
        }
        match part {
            // The length of a part that is cut already is not its total.
            InfoPart::List {
                items, total, cut, ..
            } => {
                if !*cut {
                    total.get_or_insert(items.len() as u64);
                }
                items.truncate(keep);
            }
            InfoPart::Table {
                rows, total, cut, ..
            } => {
                if !*cut {
                    total.get_or_insert(rows.len() as u64);
                }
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
fn encoded_sizes(items: &[impl Serialize]) -> serde_json::Result<Vec<usize>> {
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
            cut: false,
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
            media: None,
        };
        assert!(cut_to_fit(&mut info, 3000).unwrap());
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
    fn a_part_that_was_cut_before_gets_no_total() {
        let mut info = FormatInfo {
            format: "test".into(),
            title: "Test".into(),
            parts: vec![
                InfoPart::List {
                    title: None,
                    items: vec!["x".repeat(20); 100],
                    total: None,
                    cut: true,
                },
                InfoPart::Table {
                    title: None,
                    columns: vec!["a".into()],
                    rows: vec![vec![None]; 1000],
                    total: None,
                    cut: true,
                },
            ],
            pages: Default::default(),
            media: None,
        };
        assert!(cut_to_fit(&mut info, 1000).unwrap());
        let InfoPart::List {
            items, total, cut, ..
        } = &info.parts[0]
        else {
            unreachable!()
        };
        assert!(items.len() < 100);
        assert_eq!((*total, *cut), (None, true));
        let InfoPart::Table {
            rows, total, cut, ..
        } = &info.parts[1]
        else {
            unreachable!()
        };
        assert!(rows.len() < 1000);
        assert_eq!((*total, *cut), (None, true));
    }

    #[test]
    fn an_info_is_measured_as_it_is_sent() {
        let whole = FormatInfo {
            format: "test".into(),
            title: "Test".into(),
            parts: vec![list(100, None)],
            pages: Default::default(),
            media: None,
        };
        let sent = |info: &FormatInfo| {
            let result = crate::api::schema::ResponseResult::PaneFileInfo(info.clone());
            serde_json::to_vec(&result).unwrap().len()
        };
        let len = sent(&whole);
        let mut info = whole.clone();
        assert!(cut_to_fit(&mut info, len).unwrap());
        assert_eq!(info, whole);
        for limit in len - 40..len {
            let mut info = whole.clone();
            assert!(cut_to_fit(&mut info, limit).unwrap());
            assert!(sent(&info) <= limit, "{limit}");
        }
        // Nothing in it can be cut.
        let mut info = FormatInfo {
            parts: Vec::new(),
            ..whole
        };
        let len = sent(&info);
        assert!(cut_to_fit(&mut info, len).unwrap());
        assert!(!cut_to_fit(&mut info, len - 1).unwrap());
    }

    #[test]
    fn a_tar_is_no_file_that_its_first_member_is_named_like() {
        let mut block = [0; 512];
        block[..8].copy_from_slice(b"dex\n035\0");
        assert_eq!(recognize("a", &block, 1024).unwrap().name, "dex");
        block[148..156].fill(b' ');
        let sum: u32 = block.iter().map(|&byte| u32::from(byte)).sum();
        block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        assert!(recognize("a.tar", &block, 1024).is_none());
        assert!(recognize("a", &block, 1024).is_none());

        // Bytes that add up to nothing beside an empty sum are no tar.
        let mut block = [0; 512];
        block[..8].copy_from_slice(b"\0asm\x01\0\0\0");
        let sum: i32 = block.iter().map(|&byte| i32::from(byte as i8)).sum();
        for at in 0..256 + sum {
            block[200 + at as usize % 300] = block[200 + at as usize % 300].wrapping_sub(1);
        }
        assert_eq!(recognize("a", &block, 1024).unwrap().name, "wasm");
        // Old writers added signed bytes, which can make nothing: the writer says so.
        block[148..156].copy_from_slice(b"000000\0 ");
        assert!(recognize("a", &block, 1024).is_none());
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
    fn a_source_hands_out_a_bounded_number_of_bytes() {
        const PIECE: u64 = 1024 * 1024;
        let piece = io::Cursor::new(vec![0; PIECE as usize]);
        let mut source = Source::new(piece).unwrap();
        for _ in 0..64 {
            assert!(source.bytes(0, PIECE).is_ok());
        }
        assert!(!source.overdrawn);
        assert_eq!(source.bytes(0, 1), Err(Malformed));
        assert!(source.overdrawn);
    }

    #[test]
    fn names_are_kept_only_as_far_as_an_info_can_carry_them() {
        let list = |name: &[u8], count: usize| {
            let mut names = Names::default();
            (0..count).for_each(|_| names.push(name));
            match names.into_list(None) {
                InfoPart::List { items, total, .. } => (items.len(), total),
                _ => unreachable!(),
            }
        };
        assert_eq!(list(b"name", 3), (3, None));
        assert_eq!(list(&[b'n'; 997], 1000), (1000, None));
        assert_eq!(list(&[b'n'; 997], 1500), (1000, Some(1500)));
        assert_eq!(list(b"", 400_000), (333_333, Some(400_000)));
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
