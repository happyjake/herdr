//! The compiled XML of an Android manifest.

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};

use super::super::macho::Fields;
use super::super::Names;
use super::{display, Malformed};

const DOCUMENT: u16 = 0x0003;
const STRING_POOL: u16 = 0x0001;
const RESOURCE_IDS: u16 = 0x0180;
const START_ELEMENT: u16 = 0x0102;
const END_ELEMENT: u16 = 0x0103;

/// The ids of the attributes read here. A tool may drop their names, so the id
/// is what Android goes by.
const NAME: u32 = 0x0101_0003;
const MIN_SDK: u32 = 0x0101_020c;
const VERSION_CODE: u32 = 0x0101_021b;
const VERSION_NAME: u32 = 0x0101_021c;
const TARGET_SDK: u32 = 0x0101_0270;
const VERSION_CODE_MAJOR: u32 = 0x0101_0576;

/// The longest text shown whole. Many elements may name one long text.
const MAX_TEXT_BYTES: usize = 1024;

#[derive(Default)]
pub(super) struct Manifest {
    pub(super) app_id: Option<String>,
    pub(super) version_name: Option<String>,
    pub(super) version_code: Option<String>,
    pub(super) min_sdk: Option<String>,
    pub(super) target_sdk: Option<String>,
    pub(super) permissions: Names,
}

impl Manifest {
    pub(super) fn read(bytes: &[u8]) -> Result<Self, Malformed> {
        let document = Chunk::first(bytes)?;
        if document.kind != DOCUMENT {
            return Err(Malformed);
        }
        let mut manifest = Self::default();
        let mut permissions = HashSet::new();
        let mut pool: Option<Pool> = None;
        let mut ids: &[u8] = &[];
        let mut depth = 0_u32;
        let mut rest = document.body()?;
        while !rest.is_empty() {
            let chunk = Chunk::first(rest)?;
            rest = &rest[chunk.bytes.len()..];
            match chunk.kind {
                STRING_POOL if pool.is_none() => pool = Some(Pool::new(chunk)?),
                RESOURCE_IDS => ids = chunk.body()?,
                START_ELEMENT => {
                    let names = Pool {
                        ids,
                        ..pool.ok_or(Malformed)?
                    };
                    let element = Element { chunk, names };
                    depth += 1;
                    match depth {
                        1 if element.name()? == "manifest" => manifest.head(&element)?,
                        1 => return Err(Malformed),
                        2 => manifest.child(&element, &mut permissions)?,
                        _ => {}
                    }
                }
                END_ELEMENT => depth = depth.checked_sub(1).ok_or(Malformed)?,
                _ => {}
            }
        }
        // Cut short, it could lack any of what is told here.
        if depth != 0 || pool.is_none() {
            return Err(Malformed);
        }
        Ok(manifest)
    }

    fn head(&mut self, element: &Element) -> Result<(), Malformed> {
        let mut code = None;
        let mut major = 0;
        element.attributes(|key, value| {
            match key {
                Key::Id(VERSION_NAME) => self.version_name = Some(value.text(element.names)?),
                Key::Id(VERSION_CODE) => code = Some(value),
                Key::Id(VERSION_CODE_MAJOR) => major = value.number().unwrap_or(0),
                Key::Name(name) if name == "package" => {
                    self.app_id = Some(value.text(element.names)?);
                }
                _ => {}
            }
            Ok(())
        })?;
        self.version_code = match code {
            None => None,
            Some(code) => Some(match code.number() {
                Some(code) => (u64::from(major) << 32 | u64::from(code)).to_string(),
                None => code.text(element.names)?,
            }),
        };
        Ok(())
    }

    fn child(
        &mut self,
        element: &Element,
        permissions: &mut HashSet<u64>,
    ) -> Result<(), Malformed> {
        match element.name()?.as_str() {
            "uses-sdk" => element.attributes(|key, value| {
                match key {
                    Key::Id(MIN_SDK) => self.min_sdk = Some(value.text(element.names)?),
                    Key::Id(TARGET_SDK) => self.target_sdk = Some(value.text(element.names)?),
                    _ => {}
                }
                Ok(())
            }),
            "uses-permission" | "uses-permission-sdk-23" | "uses-permission-sdk-m" => element
                .attributes(|key, value| {
                    if key == Key::Id(NAME) {
                        let name = value.text(element.names)?;
                        // A hash of each stays small where the names would not.
                        let mut hasher = DefaultHasher::new();
                        name.hash(&mut hasher);
                        if permissions.insert(hasher.finish()) {
                            self.permissions.push(name.as_bytes());
                        }
                    }
                    Ok(())
                }),
            _ => Ok(()),
        }
    }
}

/// A piece of the document, its header included.
#[derive(Clone, Copy)]
struct Chunk<'a> {
    kind: u16,
    header: usize,
    bytes: &'a [u8],
}

impl<'a> Chunk<'a> {
    fn first(bytes: &'a [u8]) -> Result<Self, Malformed> {
        let fields = Fields::little(bytes);
        let header = usize::from(fields.u16(2)?);
        let size = fields.u32(4)? as usize;
        if header < 8 || header > size {
            return Err(Malformed);
        }
        Ok(Self {
            kind: fields.u16(0)?,
            header,
            bytes: bytes.get(..size).ok_or(Malformed)?,
        })
    }

    fn body(self) -> Result<&'a [u8], Malformed> {
        self.bytes.get(self.header..).ok_or(Malformed)
    }
}

/// The document's texts.
#[derive(Clone, Copy)]
struct Pool<'a> {
    /// Where each text starts in `texts`.
    offsets: &'a [u8],
    /// The part of the pool that holds the texts and nothing else.
    texts: &'a [u8],
    utf8: bool,
    /// The attribute id of each of the pool's first texts.
    ids: &'a [u8],
}

impl<'a> Pool<'a> {
    fn new(pool: Chunk<'a>) -> Result<Self, Malformed> {
        const HEADER_BYTES: usize = 28;
        const IS_UTF8: u32 = 1 << 8;

        if pool.header < HEADER_BYTES {
            return Err(Malformed);
        }
        let fields = Fields::little(pool.bytes);
        let (count, styles) = (fields.u32(8)? as usize, fields.u32(12)? as usize);
        let start = fields.u32(20)? as usize;
        // Without styles, where they start is not a place in the pool.
        let end = match styles {
            0 => pool.bytes.len(),
            _ => fields.u32(24)? as usize,
        };
        // An offset for each text, then one for each style, then the texts.
        let tables = pool.bytes.get(pool.header..start).ok_or(Malformed)?;
        if count
            .checked_add(styles)
            .is_none_or(|entries| entries > tables.len() / 4)
        {
            return Err(Malformed);
        }
        Ok(Self {
            offsets: &tables[..count * 4],
            texts: pool.bytes.get(start..end).ok_or(Malformed)?,
            utf8: fields.u32(16)? & IS_UTF8 != 0,
            ids: &[],
        })
    }

    /// A text of the pool, cleaned for display and cut when it is very long.
    fn text(self, index: u32) -> Result<String, Malformed> {
        let at = (index as usize).checked_mul(4).ok_or(Malformed)?;
        let start = Fields::little(self.offsets).u32(at)? as usize;
        let rest = self.texts.get(start..).ok_or(Malformed)?;
        let (text, cut) = if self.utf8 {
            // The length in characters, then in bytes.
            let (_, rest) = short_length(rest)?;
            let (len, rest) = short_length(rest)?;
            let text = rest.get(..len).ok_or(Malformed)?;
            (display(&text[..len.min(MAX_TEXT_BYTES)]), len)
        } else {
            let (len, rest) = long_length(rest)?;
            let len = len.checked_mul(2).ok_or(Malformed)?;
            let units: Vec<u16> = rest.get(..len).ok_or(Malformed)?[..len.min(MAX_TEXT_BYTES)]
                .chunks_exact(2)
                .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
                .collect();
            (display(String::from_utf16_lossy(&units).as_bytes()), len)
        };
        Ok(if cut > MAX_TEXT_BYTES {
            text + "…"
        } else {
            text
        })
    }

    fn id(self, index: u32) -> Option<u32> {
        let at = (index as usize).checked_mul(4)?;
        Fields::little(self.ids).u32(at).ok().filter(|&id| id != 0)
    }
}

/// One byte, or two when the first has its high bit.
fn short_length(bytes: &[u8]) -> Result<(usize, &[u8]), Malformed> {
    match bytes {
        [len @ ..=0x7f, rest @ ..] => Ok((usize::from(*len), rest)),
        [high, low, rest @ ..] => Ok((usize::from(high & 0x7f) << 8 | usize::from(*low), rest)),
        _ => Err(Malformed),
    }
}

/// The same in units of two bytes.
fn long_length(bytes: &[u8]) -> Result<(usize, &[u8]), Malformed> {
    let fields = Fields::little(bytes);
    let first = usize::from(fields.u16(0)?);
    if first & 0x8000 == 0 {
        return Ok((first, &bytes[2..]));
    }
    let len = (first & 0x7fff) << 16 | usize::from(fields.u16(2)?);
    Ok((len, &bytes[4..]))
}

struct Element<'a> {
    chunk: Chunk<'a>,
    names: Pool<'a>,
}

#[derive(PartialEq, Eq)]
enum Key {
    Id(u32),
    /// The name of an attribute that has no id and no namespace.
    Name(String),
}

impl Element<'_> {
    fn name(&self) -> Result<String, Malformed> {
        self.names.text(Fields::little(self.chunk.body()?).u32(4)?)
    }

    fn attributes(
        &self,
        mut each: impl FnMut(Key, Value) -> Result<(), Malformed>,
    ) -> Result<(), Malformed> {
        const ATTRIBUTE_BYTES: usize = 20;
        const NO_NAMESPACE: u32 = u32::MAX;

        let body = self.chunk.body()?;
        let fields = Fields::little(body);
        let start = usize::from(fields.u16(8)?);
        let size = usize::from(fields.u16(10)?);
        let count = usize::from(fields.u16(12)?);
        if count > 0 && size < ATTRIBUTE_BYTES {
            return Err(Malformed);
        }
        let table = body.get(start..start + size * count).ok_or(Malformed)?;
        for attribute in table.chunks_exact(size.max(1)) {
            let attribute = Fields::little(attribute);
            let name = attribute.u32(4)?;
            let key = match self.names.id(name) {
                Some(id) => Key::Id(id),
                None if attribute.u32(0)? == NO_NAMESPACE => Key::Name(self.names.text(name)?),
                None => continue,
            };
            let value = Value {
                kind: (attribute.u16(14)? >> 8) as u8,
                data: attribute.u32(16)?,
            };
            each(key, value)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Value {
    kind: u8,
    data: u32,
}

impl Value {
    const REFERENCE: u8 = 0x01;
    const STRING: u8 = 0x03;
    const DYNAMIC_REFERENCE: u8 = 0x07;
    const DECIMAL: u8 = 0x10;
    const HEXADECIMAL: u8 = 0x11;

    fn number(self) -> Option<u32> {
        [Self::DECIMAL, Self::HEXADECIMAL]
            .contains(&self.kind)
            .then_some(self.data)
    }

    /// The value as text. A reference stays the id of what it refers to.
    fn text(self, names: Pool) -> Result<String, Malformed> {
        Ok(match self.kind {
            Self::STRING => names.text(self.data)?,
            Self::DECIMAL | Self::HEXADECIMAL => (self.data as i32).to_string(),
            Self::REFERENCE | Self::DYNAMIC_REFERENCE => format!("@0x{:08x}", self.data),
            _ => format!("0x{:08x}", self.data),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_TEXT: u32 = u32::MAX;

    fn chunk(kind: u16, header: &[u8], body: &[u8]) -> Vec<u8> {
        let mut bytes = kind.to_le_bytes().to_vec();
        bytes.extend((header.len() as u16 + 8).to_le_bytes());
        bytes.extend((header.len() as u32 + body.len() as u32 + 8).to_le_bytes());
        [&bytes, header, body].concat()
    }

    /// A text as a pool holds it.
    fn stored(text: &str, utf8: bool) -> Vec<u8> {
        let mut data = Vec::new();
        if utf8 {
            for len in [text.chars().count(), text.len()] {
                if len > 0x7f {
                    data.push((len >> 8) as u8 | 0x80);
                }
                data.push(len as u8);
            }
            data.extend(text.as_bytes());
            data.push(0);
        } else {
            let units: Vec<u16> = text.encode_utf16().collect();
            if units.len() > 0x7fff {
                data.extend(((units.len() >> 16) as u16 | 0x8000).to_le_bytes());
            }
            data.extend((units.len() as u16).to_le_bytes());
            data.extend(units.iter().flat_map(|unit| unit.to_le_bytes()));
            data.extend([0, 0]);
        }
        data
    }

    fn pool(texts: &[&str], utf8: bool) -> Vec<u8> {
        let (mut table, mut data) = (Vec::new(), Vec::new());
        for text in texts {
            table.extend((data.len() as u32).to_le_bytes());
            data.extend(stored(text, utf8));
        }
        let flags = if utf8 { 1 << 8 } else { 0 };
        let start = 28 + table.len() as u32;
        let header: Vec<u8> = [texts.len() as u32, 0, flags, start, 0]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        chunk(STRING_POOL, &header, &[table, data].concat())
    }

    /// An attribute's name, the type of its value, and the value.
    type Attribute = (u32, u8, u32);

    fn start(name: u32, attributes: &[Attribute]) -> Vec<u8> {
        let mut body = [NO_TEXT, name].map(u32::to_le_bytes).concat();
        for number in [20, 20, attributes.len() as u16, 0, 0, 0] {
            body.extend(number.to_le_bytes());
        }
        for (name, kind, data) in attributes {
            body.extend([NO_TEXT, *name, NO_TEXT].map(u32::to_le_bytes).concat());
            body.extend([8, 0, 0, *kind]);
            body.extend(data.to_le_bytes());
        }
        chunk(START_ELEMENT, &[0; 8], &body)
    }

    fn end() -> Vec<u8> {
        chunk(END_ELEMENT, &[0; 8], &[0xff; 8])
    }

    fn document(chunks: &[Vec<u8>]) -> Vec<u8> {
        chunk(DOCUMENT, &[], &chunks.concat())
    }

    /// The first six texts are the names of attributes, which have ids.
    const IDS: [u32; 6] = [
        VERSION_CODE,
        VERSION_NAME,
        MIN_SDK,
        TARGET_SDK,
        NAME,
        VERSION_CODE_MAJOR,
    ];

    fn sample(texts: &[&str], utf8: bool, head: &[Attribute], inside: &[Vec<u8>]) -> Vec<u8> {
        document(&[
            pool(texts, utf8),
            chunk(RESOURCE_IDS, &[], &IDS.map(u32::to_le_bytes).concat()),
            start(6, head),
            inside.concat(),
            end(),
        ])
    }

    /// The names of the attributes are left out, as some tools do.
    const TEXTS: [&str; 12] = [
        "",
        "",
        "",
        "",
        "",
        "",
        "manifest",
        "package",
        "com.example.é",
        "uses-sdk",
        "uses-permission",
        "a.b.CAMERA",
    ];

    #[test]
    fn a_manifest_reads_in_both_encodings_by_the_ids_of_its_attributes() {
        for utf8 in [false, true] {
            let head = [(0, 0x10, 7), (5, 0x10, 2), (1, 1, 0x7f0b_0001), (7, 3, 8)];
            let inside = [
                start(9, &[(2, 0x10, 24), (3, 3, 11)]),
                end(),
                start(10, &[(4, 3, 11)]),
                // Not a child of the manifest.
                start(10, &[(4, 3, 8)]),
                end(),
                end(),
                start(10, &[(4, 3, 11)]),
                end(),
            ];
            let manifest = Manifest::read(&sample(&TEXTS, utf8, &head, &inside))
                .ok()
                .unwrap();
            assert_eq!(manifest.app_id.as_deref(), Some("com.example.é"));
            assert_eq!(manifest.version_name.as_deref(), Some("@0x7f0b0001"));
            // The high half of a long version code is an attribute of its own.
            assert_eq!(manifest.version_code.as_deref(), Some("8589934599"));
            assert_eq!(manifest.min_sdk.as_deref(), Some("24"));
            assert_eq!(manifest.target_sdk.as_deref(), Some("a.b.CAMERA"));
            assert_eq!(manifest.permissions.kept, ["a.b.CAMERA"]);
        }
    }

    #[test]
    fn a_text_lies_whole_where_the_pool_keeps_its_texts() {
        for utf8 in [false, true] {
            let flags = if utf8 { 1 << 8 } else { 0 };
            let texts = [stored("one", utf8), stored("two", utf8)].concat();
            let len = texts.len() as u32;
            // Two texts, then the styles, which hold what reads as a text.
            let read = |header: [u32; 5], second: u32, texts: &[u8]| {
                let header = header.map(u32::to_le_bytes).concat();
                let table = [0, second, 0].map(u32::to_le_bytes).concat();
                let styles = [stored("bad", utf8), vec![0; 8]].concat();
                let bytes = chunk(STRING_POOL, &header, &[&table, texts, &styles].concat());
                Pool::new(Chunk::first(&bytes)?)?.text(1)
            };
            let (start, end) = (40, 40 + len);
            let styled = |start, end| [2, 1, flags, start, end];
            let good = Ok("two".to_owned());
            assert_eq!(read(styled(start, end), len / 2, &texts), good);
            // Without styles, where they would start says nothing.
            for ignored in [0, 41, u32::MAX] {
                let header = [2, 0, flags, start, ignored];
                assert_eq!(read(header, len / 2, &texts), good);
            }

            // It starts in the styles, or before them and ends in them.
            assert_eq!(read(styled(start, end), len, &texts), Err(Malformed));
            let mut long = texts.clone();
            // Its terminator is one more than its length says.
            long[texts.len() / 2..][..2].copy_from_slice(&[5, if utf8 { 5 } else { 0 }]);
            assert_eq!(read(styled(start, end), len / 2, &long), Err(Malformed));
            let short = styled(start, end - 3);
            assert_eq!(read(short, len / 2, &texts), Err(Malformed));
            // The table of the styles goes on where the texts are to start.
            for early in [28, 36, 39] {
                let second = start + len / 2 - early;
                let header = styled(early, end);
                assert_eq!(read(header, second, &texts), Err(Malformed), "{early}");
            }
            // The styles start before the texts, and after the pool.
            for wrong in [start - 1, end + 100] {
                let header = styled(start, wrong);
                assert_eq!(read(header, len / 2, &texts), Err(Malformed), "{wrong}");
            }
        }
    }

    #[test]
    fn a_pool_has_a_header_with_every_field() {
        // The last field of it is where the table would be.
        let header = [1, 0, 1 << 8, 28].map(u32::to_le_bytes).concat();
        let body = [&[0; 4][..], &stored("one", true)].concat();
        let bytes = chunk(STRING_POOL, &header, &body);
        let pool = Chunk::first(&bytes).and_then(Pool::new);
        assert_eq!(pool.and_then(|pool| pool.text(0)), Err(Malformed));
    }

    #[test]
    fn the_app_id_is_the_package_without_a_namespace() {
        let head = [(7, 3, 8), (7, 3, 11)];
        let mut bytes = sample(&TEXTS, true, &head, &[]);
        let app_id = |bytes: &[u8]| Manifest::read(bytes).ok().unwrap().app_id;
        assert_eq!(app_id(&bytes).as_deref(), Some("a.b.CAMERA"));
        // The second one gets a namespace, whatever its text.
        let second = bytes.len() - end().len() - 20;
        assert_eq!(bytes[second..second + 4], NO_TEXT.to_le_bytes());
        bytes[second..second + 4].copy_from_slice(&9_u32.to_le_bytes());
        assert_eq!(app_id(&bytes).as_deref(), Some("com.example.é"));
    }

    #[test]
    fn a_long_text_is_cut() {
        for (len, utf8) in [(1024, true), (1025, true), (512, false), (40_000, false)] {
            let long = "x".repeat(len);
            let mut texts = TEXTS;
            texts[8] = &long;
            let manifest = Manifest::read(&sample(&texts, utf8, &[(7, 3, 8)], &[]))
                .ok()
                .unwrap();
            let kept = if utf8 { 1024 } else { 512 };
            let more = if len > kept { "…" } else { "" };
            assert_eq!(manifest.app_id.unwrap(), "x".repeat(kept) + more, "{len}");
        }
    }

    #[test]
    fn a_manifest_that_is_cut_or_names_what_it_lacks_is_malformed() {
        let ids = || chunk(RESOURCE_IDS, &[], &[]);
        for (what, bytes) in [
            (
                "not a manifest",
                document(&[pool(&TEXTS, true), start(9, &[]), end()]),
            ),
            (
                "an element left open",
                document(&[pool(&TEXTS, true), start(6, &[])]),
            ),
            (
                "an end too many",
                document(&[pool(&TEXTS, true), start(6, &[]), end(), end()]),
            ),
            ("no texts", document(&[ids()])),
            (
                "a text past the last",
                sample(&TEXTS, true, &[(7, 3, 12)], &[]),
            ),
            ("another kind of file", pool(&TEXTS, true)),
            ("nothing", Vec::new()),
        ] {
            assert!(Manifest::read(&bytes).is_err(), "{what}");
        }
    }

    #[test]
    fn a_damaged_manifest_never_panics() {
        let head = [(0, 0x10, 7), (7, 3, 8)];
        for utf8 in [false, true] {
            let whole = sample(&TEXTS, utf8, &head, &[start(10, &[(4, 3, 11)]), end()]);
            assert!(Manifest::read(&whole).is_ok());
            for len in 0..whole.len() {
                assert!(Manifest::read(&whole[..len]).is_err(), "{len}");
            }
            for at in 0..whole.len() {
                for byte in [0, 0x7f, 0x80, 0xff] {
                    let mut damaged = whole.clone();
                    damaged[at] = byte;
                    let _ = Manifest::read(&damaged);
                }
            }
        }
    }
}
