//! Fonts and font collections, plain and as WOFF and WOFF2.

mod specimen;
mod woff2;

use std::collections::{BTreeMap, HashMap};
use std::io::Read;

use ttf_parser::{name::Name, Face, PlatformId, RawFaceTables};

use super::{display, Malformed, Names, Source, READ_BUDGET};
use crate::api::schema::{FormatInfo, InfoPage, InfoPart, InfoRow};

const COLLECTION: &[u8] = b"ttcf";
const WOFF: &[u8] = b"wOFF";
const WOFF2: &[u8] = b"wOF2";
/// What a single font starts with: TrueType outlines, the same as older Apple
/// systems marked them, and CFF outlines.
const SINGLE: [&[u8]; 3] = [&[0, 1, 0, 0], b"true", b"OTTO"];

const MAX_FACES: u32 = 4096;
/// The longest a table other than the outlines gets.
const MAX_TABLE: u64 = 4 * 1024 * 1024;
/// The most outlines a picture is drawn from.
const MAX_OUTLINES: u64 = READ_BUDGET;

type Tag = [u8; 4];
type Tables = HashMap<Tag, Vec<u8>>;

/// The tables a font is read from. Those with the outlines come last, so that
/// they take only the reading the others leave.
const WANTED: [&Tag; 11] = [
    b"head", b"bhed", b"hhea", b"maxp", b"hmtx", b"name", b"cmap", b"loca", b"glyf", b"CFF ",
    b"CFF2",
];

fn is_outline(tag: &Tag) -> bool {
    [b"glyf", b"CFF ", b"CFF2"].contains(&tag)
}

pub(super) fn matches(head: &[u8]) -> bool {
    // A WOFF2 collection keeps its faces in a directory not read here.
    SINGLE.iter().any(|magic| head.starts_with(magic))
        || head.starts_with(COLLECTION)
        || head.starts_with(WOFF)
        || (head.starts_with(WOFF2) && head.get(4..8) != Some(COLLECTION))
}

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let magic = source.bytes(0, 4)?;
    let mut summary = Vec::new();
    let mut pages = BTreeMap::new();
    let (title, tables) = match magic.as_slice() {
        COLLECTION => {
            let (tables, faces) = collection(source)?;
            summary.push(InfoRow::new("Format", "OpenType collection"));
            let count = match faces.total {
                1 => "1 face".into(),
                count => format!("{count} faces"),
            };
            summary.push(InfoRow::new("Faces", count).to("faces"));
            let page = InfoPage {
                title: "Faces".into(),
                parts: vec![faces.into_list(None)],
            };
            pages.insert("faces".to_owned(), page);
            ("Font collection", tables)
        }
        WOFF => ("WOFF font", load(&woff_entries(source)?, source)?),
        WOFF2 => ("WOFF2 font", woff2::tables(source)?),
        b"OTTO" => ("OpenType font", load(&entries(source, 0)?, source)?),
        _ => ("TrueType font", load(&entries(source, 0)?, source)?),
    };

    let face = face(&tables)?;
    let name_table = tables.get(b"name").map_or(&[][..], Vec::as_slice);
    let names = parse_names(name_table)?;
    let scripts = specimen::scripts(&face);
    let rows = vec![
        InfoRow::new("Family", stated(&names.family)),
        InfoRow::new("Style", stated(&names.style)),
        InfoRow::new("Version", version(&names, &tables)),
        InfoRow::new("Glyphs", face.number_of_glyphs().to_string()),
        InfoRow::new(
            "Scripts",
            if scripts.is_empty() {
                "none recognized".into()
            } else {
                scripts.join(" · ")
            },
        ),
    ];
    let mut parts = if summary.is_empty() {
        let format = title.trim_end_matches(" font");
        summary.push(InfoRow::new("Format", format));
        summary.extend(rows);
        vec![InfoPart::Rows {
            title: None,
            rows: summary,
        }]
    } else {
        vec![
            InfoPart::Rows {
                title: None,
                rows: summary,
            },
            InfoPart::Rows {
                title: Some("First face".into()),
                rows,
            },
        ]
    };
    parts.extend(specimen::draw(&face, &names.full));
    Ok(FormatInfo {
        format: String::new(),
        title: title.into(),
        parts,
        pages,
    })
}

fn stated(name: &str) -> &str {
    if name.is_empty() {
        "not stated"
    } else {
        name
    }
}

/// Where one table lies in the file.
struct Entry {
    tag: Tag,
    offset: u64,
    /// Its length in the file, less than `len` when it is compressed.
    packed: u64,
    len: u64,
}

/// The first face's tables, and the names of all faces.
fn collection(source: &mut Source) -> Result<(Tables, Names), Malformed> {
    let count = word(&source.bytes(8, 4)?, 0)?;
    if !(1..=MAX_FACES).contains(&count) {
        return Err(Malformed);
    }
    let offsets = source.bytes(12, u64::from(count) * 4)?;
    let mut first = None;
    let mut faces = Names::default();
    for at in 0..count as usize {
        let entries = entries(source, word(&offsets, at * 4)?.into())?;
        let mut name = entries.iter().filter(|entry| &entry.tag == b"name");
        let name = match name.next() {
            Some(entry) => load_one(source, entry)?.unwrap_or_default(),
            None => Vec::new(),
        };
        faces.push(stated(&parse_names(&name)?.full).as_bytes());
        first.get_or_insert(entries);
    }
    // Last, so that its outlines take only what the names leave.
    let tables = load(&first.ok_or(Malformed)?, source)?;
    Ok((tables, faces))
}

/// The table directory of the face at `start`.
fn entries(source: &mut Source, start: u64) -> Result<Vec<Entry>, Malformed> {
    let header = source.bytes(start, 12)?;
    if !SINGLE.iter().any(|magic| header.starts_with(magic)) {
        return Err(Malformed);
    }
    let count = half(&header, 4)?;
    let directory = source.bytes(start + 12, u64::from(count) * 16)?;
    directory
        .chunks_exact(16)
        .map(|entry| {
            let len = word(entry, 12)?.into();
            Entry::new(source, entry, word(entry, 8)?, len, len)
        })
        .collect()
}

fn woff_entries(source: &mut Source) -> Result<Vec<Entry>, Malformed> {
    let header = source.bytes(0, 44)?;
    if u64::from(word(&header, 8)?) > source.size {
        return Err(Malformed);
    }
    let directory = source.bytes(44, u64::from(half(&header, 12)?) * 20)?;
    directory
        .chunks_exact(20)
        .map(|entry| {
            let (packed, len) = (word(entry, 8)?.into(), word(entry, 12)?.into());
            if packed > len {
                return Err(Malformed);
            }
            Entry::new(source, entry, word(entry, 4)?, packed, len)
        })
        .collect()
}

impl Entry {
    fn new(
        source: &Source,
        entry: &[u8],
        offset: u32,
        packed: u64,
        len: u64,
    ) -> Result<Self, Malformed> {
        let offset = u64::from(offset);
        if offset + packed > source.size {
            return Err(Malformed);
        }
        Ok(Self {
            tag: *entry.first_chunk().ok_or(Malformed)?,
            offset,
            packed,
            len,
        })
    }
}

fn load(entries: &[Entry], source: &mut Source) -> Result<Tables, Malformed> {
    let mut tables = Tables::new();
    for wanted in WANTED {
        if let Some(entry) = entries.iter().find(|entry| &entry.tag == wanted) {
            if let Some(table) = load_one(source, entry)? {
                tables.insert(entry.tag, table);
            }
        }
    }
    Ok(tables)
}

/// Whether a table of this length is held. Outlines may be passed over, and
/// their font has no picture then; the other tables never get this long.
fn is_held(tag: &Tag, len: u64) -> Result<bool, Malformed> {
    if is_outline(tag) {
        Ok(len <= MAX_OUTLINES)
    } else if len <= MAX_TABLE {
        Ok(true)
    } else {
        Err(Malformed)
    }
}

/// One table as it was before any compression, when it is held.
fn load_one(source: &mut Source, entry: &Entry) -> Result<Option<Vec<u8>>, Malformed> {
    let beyond = is_outline(&entry.tag) && entry.packed > source.left;
    if beyond || !is_held(&entry.tag, entry.len)? {
        return Ok(None);
    }
    let packed = read_long(source, entry.offset, entry.packed)?;
    if entry.packed == entry.len {
        return Ok(Some(packed));
    }
    let mut inflated = flate2::read::ZlibDecoder::new(packed.as_slice());
    Ok(Some(inflate(&mut inflated, entry.len)?))
}

/// The next `len` bytes of a decompressed stream.
fn inflate(stream: &mut impl Read, len: u64) -> Result<Vec<u8>, Malformed> {
    // Grows with what comes out, not with what the file claims.
    let mut table = Vec::new();
    stream.take(len).read_to_end(&mut table)?;
    if table.len() as u64 != len {
        return Err(Malformed);
    }
    Ok(table)
}

fn skip(stream: &mut impl Read, len: u64) -> Result<(), Malformed> {
    let passed = std::io::copy(&mut stream.take(len), &mut std::io::sink())?;
    if passed == len {
        Ok(())
    } else {
        Err(Malformed)
    }
}

/// A range that may be longer than one read of the source.
fn read_long(source: &mut Source, offset: u64, len: u64) -> Result<Vec<u8>, Malformed> {
    if offset.checked_add(len).ok_or(Malformed)? > source.size {
        return Err(Malformed);
    }
    let mut bytes = Vec::new();
    while (bytes.len() as u64) < len {
        let at = bytes.len() as u64;
        let piece = (len - at).min(super::MAX_READ_BYTES);
        bytes.append(&mut source.bytes(offset + at, piece)?);
    }
    Ok(bytes)
}

fn face(tables: &Tables) -> Result<Face<'_>, Malformed> {
    let table = |tag: &Tag| tables.get(tag).map(Vec::as_slice);
    // Apple's fonts of bitmaps alone have the same header under another name,
    // and no metrics.
    let (head, hhea) = match table(b"head") {
        Some(head) => (head, table(b"hhea").ok_or(Malformed)?),
        None => (table(b"bhed").ok_or(Malformed)?, &[0; 36][..]),
    };
    let raw = RawFaceTables {
        head,
        hhea,
        maxp: table(b"maxp").ok_or(Malformed)?,
        hmtx: table(b"hmtx"),
        cmap: table(b"cmap"),
        loca: table(b"loca"),
        glyf: table(b"glyf"),
        cff: table(b"CFF "),
        cff2: table(b"CFF2"),
        ..Default::default()
    };
    let has_characters = raw.cmap.is_some();
    let face = Face::from_raw_tables(raw).map_err(|_| Malformed)?;
    // A table that does not parse is left out without a word.
    if has_characters != face.tables().cmap.is_some() {
        return Err(Malformed);
    }
    Ok(face)
}

/// What a font calls itself. A name it does not state is empty.
#[derive(Default)]
struct FaceNames {
    family: String,
    style: String,
    full: String,
    version: String,
}

fn parse_names(table: &[u8]) -> Result<FaceNames, Malformed> {
    use ttf_parser::name_id::*;
    if table.is_empty() {
        return Ok(FaceNames::default());
    }
    let names = ttf_parser::name::Table::parse(table)
        .ok_or(Malformed)?
        .names;
    let find = |id| {
        names
            .into_iter()
            .filter(|name| name.name_id == id)
            .filter_map(|name| Some((preference(&name)?, name)))
            .min_by_key(|(preference, _)| *preference)
            .map(|(_, name)| text(&name))
            .unwrap_or_default()
    };
    // The first pair is held to four styles a family; the other is not.
    let (mut family, mut style) = (find(TYPOGRAPHIC_FAMILY), find(TYPOGRAPHIC_SUBFAMILY));
    if family.is_empty() {
        family = find(FAMILY);
    }
    if style.is_empty() {
        style = find(SUBFAMILY);
    }
    let mut full = find(FULL_NAME);
    if full.is_empty() {
        full = format!("{family} {style}").trim().to_owned();
    }
    Ok(FaceNames {
        family,
        style,
        full,
        version: find(VERSION),
    })
}

/// Which of a name's translations is shown: American English, other English,
/// one of no stated language, any other. None for an encoding not read here.
fn preference(name: &Name) -> Option<u8> {
    const ENGLISH: u16 = 0x09;
    match name.platform_id {
        PlatformId::Windows if !name.is_unicode() => None,
        PlatformId::Windows if name.language_id == 0x0409 => Some(0),
        PlatformId::Windows if name.language_id & 0x3ff == ENGLISH => Some(1),
        PlatformId::Unicode => Some(2),
        PlatformId::Macintosh if (name.encoding_id, name.language_id) == (0, 0) => Some(3),
        PlatformId::Windows => Some(4),
        _ => None,
    }
}

fn text(name: &Name) -> String {
    let text = if name.is_unicode() {
        let units: Vec<_> = name
            .name
            .chunks_exact(2)
            .map(|unit| u16::from_be_bytes([unit[0], unit[1]]))
            .collect();
        display(String::from_utf16_lossy(&units).as_bytes())
    } else {
        // Mac Roman, which is ASCII but for letters names seldom hold.
        display(name.name)
    };
    text.trim().to_owned()
}

/// The version as the font words it, or else as the number in its header.
fn version(names: &FaceNames, tables: &Tables) -> String {
    let stated = names.version.as_str();
    if stated.is_empty() {
        let head = tables.get(b"head").or(tables.get(b"bhed"));
        let revision = head.and_then(|head| word(head, 4).ok()).unwrap_or(0) as i32;
        return format!("{:.3}", f64::from(revision) / 65536.0);
    }
    match stated.split_at_checked(8) {
        Some((word, rest)) if word.eq_ignore_ascii_case("version ") => rest.trim().into(),
        _ => stated.into(),
    }
}

fn half(bytes: &[u8], at: usize) -> Result<u16, Malformed> {
    let bytes = bytes.get(at..).and_then(|rest| rest.first_chunk());
    Ok(u16::from_be_bytes(*bytes.ok_or(Malformed)?))
}

fn word(bytes: &[u8], at: usize) -> Result<u32, Malformed> {
    let bytes = bytes.get(at..).and_then(|rest| rest.first_chunk());
    Ok(u32::from_be_bytes(*bytes.ok_or(Malformed)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        let folder =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/file-info/font");
        std::fs::read(folder.join(name)).unwrap()
    }

    fn read_bytes(bytes: Vec<u8>) -> Result<FormatInfo, Malformed> {
        read(&mut Source::new(std::io::Cursor::new(bytes)).unwrap())
    }

    /// The picture's size and its pixels, one byte each.
    fn picture(info: &FormatInfo) -> Option<([u32; 2], Vec<u8>)> {
        use base64::Engine as _;
        info.parts.iter().find_map(|part| match part {
            InfoPart::Picture {
                media_type,
                b64,
                px,
                ..
            } => {
                assert_eq!(media_type, "image/png");
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .unwrap();
                assert!(bytes.len() <= 262_144, "{}", bytes.len());
                let mut reader = png::Decoder::new(bytes.as_slice()).read_info().unwrap();
                let mut pixels = vec![0; reader.output_buffer_size()];
                let frame = reader.next_frame(&mut pixels).unwrap();
                assert_eq!([frame.width, frame.height], *px);
                assert_eq!(pixels.len(), (px[0] * px[1]) as usize);
                Some((*px, pixels))
            }
            _ => None,
        })
    }

    /// The share of dark pixels, in thousandths.
    fn dark(pixels: &[u8]) -> usize {
        pixels.iter().filter(|&&pixel| pixel < 128).count() * 1000 / pixels.len()
    }

    #[test]
    fn a_specimen_is_drawn_from_each_kind_of_font() {
        for name in [
            "dots.ttf",
            "bars.otf",
            "dots.woff",
            "dots.woff2",
            "family.ttc",
            "greek.otf",
            "icons.ttf",
        ] {
            let info = read_bytes(fixture(name)).unwrap();
            let ([width, height], pixels) = picture(&info).unwrap_or_else(|| panic!("{name}"));
            assert_eq!(width, 640, "{name}");
            assert!((16..=128).contains(&height), "{name}: {height}");
            assert!(
                (50..500).contains(&dark(&pixels)),
                "{name}: {}",
                dark(&pixels)
            );
            // Nothing touches the edge, where it would be cut.
            let across = width as usize;
            assert!(pixels[..across].iter().all(|&pixel| pixel == 255), "{name}");
            assert!(pixels
                .chunks(across)
                .all(|row| row[0] == 255 && row[across - 1] == 255));
        }
    }

    #[test]
    fn one_font_draws_the_same_however_it_is_packed() {
        let plain = picture(&read_bytes(fixture("dots.ttf")).unwrap());
        assert!(plain.is_some());
        for name in ["dots.woff", "dots.woff2"] {
            let packed = picture(&read_bytes(fixture(name)).unwrap());
            assert!(packed == plain, "{name}");
        }
    }

    #[test]
    fn a_font_with_no_outlines_has_rows_and_no_picture() {
        let info = read_bytes(fixture("blank.ttf")).unwrap();
        assert_eq!(info.parts.len(), 1);
        // Outlines that make no sense are no reason to hide the rest.
        let mut font = fixture("bars.otf");
        let at = font.windows(4).position(|tag| tag == b"CFF ").unwrap();
        let start = word(&font, at + 8).unwrap() as usize;
        font[start..start + 64].fill(0xff);
        let info = read_bytes(font).unwrap();
        assert_eq!(info.parts.len(), 1);
    }

    #[test]
    fn a_font_of_bitmaps_alone_has_rows_and_no_picture() {
        let mut font = fixture("icons.ttf");
        for (tag, other) in [(b"head", b"bhed"), (b"hhea", b"none"), (b"glyf", b"bdat")] {
            let at = font.windows(4).position(|found| found == tag).unwrap();
            font[at..at + 4].copy_from_slice(other);
        }
        let info = read_bytes(font.clone()).unwrap();
        assert_eq!(info.parts.len(), 1);
        // Any other font must have its metrics.
        let at = font.windows(4).position(|found| found == b"bhed").unwrap();
        font[at..at + 4].copy_from_slice(b"head");
        assert_eq!(read_bytes(font), Err(Malformed));
    }

    #[test]
    fn outlines_past_the_reading_that_is_left_cost_only_the_picture() {
        let font = fixture("dots.ttf");
        let mut source = Source::new(std::io::Cursor::new(font)).unwrap();
        source.left = 3000;
        let info = read(&mut source).unwrap();
        assert_eq!(info.parts.len(), 1);
        assert!(!source.overdrawn);
    }

    #[test]
    fn a_woff2_collection_is_left_to_no_reader() {
        assert!(matches(b"wOF2\0\x01\0\0"));
        assert!(matches(b"wOF2OTTO"));
        assert!(!matches(b"wOF2ttcf"));
        assert!(!matches(b"text"));
    }

    #[test]
    fn a_version_drops_the_word_and_falls_back_to_the_header() {
        let version = |stated: &str| {
            let names = FaceNames {
                version: stated.into(),
                ..Default::default()
            };
            let head = vec![0, 1, 0, 0, 0, 2, 0x80, 0];
            version(&names, &Tables::from([(*b"head", head)]))
        };
        assert_eq!(version("Version 1.25; beta"), "1.25; beta");
        assert_eq!(version("14.0d1e2"), "14.0d1e2");
        assert_eq!(version(""), "2.500");
    }
}
