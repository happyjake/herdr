//! 7z: a start that points to a header at the end, which names every file.
//!
//! The header is most often packed with LZMA itself, and only it is unpacked.
//! It is encrypted when the archive hides its names.

use std::cell::Cell;
use std::io::Read;

use lzma_rust2::{Lzma2Reader, LzmaReader};

use super::fields::{utf16, windows_time, Fields};
use super::packed::Part;
use super::{Entry, File, Parsed, Sink as _, Stop, Tree, NODE_BYTES, TREE_BYTES};

const MAGIC: &[u8] = b"7z\xbc\xaf\x27\x1c";
const START: u64 = 32;
/// The largest header, packed and unpacked.
const MAX_HEADER: u64 = 32 * 1024 * 1024;
/// The most files, streams or folders of streams. The tree holds no more.
const MAX_ITEMS: u64 = (TREE_BYTES / NODE_BYTES) as u64;
/// How many times a header may be packed.
const MAX_PACKED: usize = 4;
/// The most coders of a folder, and streams of a coder, by the format's rule.
const MAX_CODERS: u64 = 32;

const LZMA: &[u8] = &[3, 1, 1];
const LZMA2: &[u8] = &[0x21];
const COPY: &[u8] = &[0];
const AES: &[u8] = &[6, 0xf1, 7, 1];

/// Whether a file starts as a 7z and is long enough to hold its header.
pub(crate) fn matches(head: &[u8], size: u64) -> bool {
    head.starts_with(MAGIC) && header_place(head).is_ok_and(|(at, len)| len <= size - at.min(size))
}

/// Where the header is, by the first bytes of the file.
fn header_place(start: &[u8]) -> Parsed<(u64, u64)> {
    let mut fields = Fields(start);
    // The magic, the version, and the checksum of what follows.
    fields.take(12)?;
    let (at, len) = (fields.u64()?, fields.u64()?);
    Ok((at.checked_add(START).ok_or(Stop::Invalid)?, len))
}

pub(super) fn walk(mut file: File, tree: &mut Tree) -> Parsed<bool> {
    let mut start = [0; START as usize];
    file.read_at(0, &mut start)?;
    let (at, len) = header_place(&start)?;
    if len == 0 {
        // An archive of nothing has no header.
        tree.total(0);
        return Ok(false);
    }
    if at.checked_add(len).is_none_or(|end| end > file.size()) {
        return Err(Stop::Invalid);
    }
    if len > MAX_HEADER {
        return Err(Stop::Limit);
    }
    let mut header = vec![0; len as usize];
    file.read_at(at, &mut header)?;
    for _ in 0..MAX_PACKED {
        let mut fields = Fields(&header);
        match fields.u8()? {
            0x01 => {
                list(fields, tree)?;
                return Ok(false);
            }
            0x17 => header = unpack(&mut file, fields)?,
            _ => return Err(Stop::Invalid),
        }
    }
    Err(Stop::Invalid)
}

/// The header inside a packed one.
fn unpack(file: &mut File, mut fields: Fields<'_>) -> Parsed<Vec<u8>> {
    let streams = Streams::read(&mut fields)?;
    let [folder] = streams.folders[..] else {
        return Err(Stop::Invalid);
    };
    if streams.coders.iter().any(|(id, _)| *id == AES) {
        return Err(Stop::Encrypted);
    }
    let [(id, properties)] = streams.coders[..] else {
        return Err(Stop::Invalid);
    };
    if folder.size > MAX_HEADER {
        return Err(Stop::Limit);
    }
    let at = START.checked_add(streams.packed_at).ok_or(Stop::Invalid)?;
    let short = Cell::new(false);
    let part = Part::new(file, at, streams.packed, &short)?;
    // The decoders look back no further than the header's own start.
    let window = (folder.size as u32).max(4096);
    let mut content: Box<dyn Read> = match (id, properties) {
        (LZMA, [properties, _, _, _, _]) => Box::new(LzmaReader::new_with_props(
            part,
            folder.size,
            *properties,
            window,
            None,
        )?),
        (LZMA2, _) => Box::new(Lzma2Reader::new(part, window, None)),
        (COPY, _) => Box::new(part),
        _ => return Err(Stop::Invalid),
    };
    let mut header = vec![0; folder.size as usize];
    match content.read_exact(&mut header).map_err(Stop::from) {
        Ok(()) => Ok(header),
        Err(Stop::Limit) => Err(Stop::Limit),
        // The start of the file told a header that is whole.
        Err(_) => Err(Stop::Invalid),
    }
}

/// The sections read so far. One that came again could add what is kept of it
/// each time, so a small header would keep any amount.
#[derive(Default)]
struct Seen(Vec<u8>);

impl Seen {
    fn has(&self, section: u8) -> bool {
        self.0.contains(&section)
    }

    fn first(&mut self, section: u8) -> Parsed<u8> {
        if self.has(section) {
            return Err(Stop::Invalid);
        }
        self.0.push(section);
        Ok(section)
    }
}

/// Files packed together.
#[derive(Clone, Copy)]
struct Folder {
    /// How many streams its coders give, and which of them is the content.
    outputs: u64,
    main: u64,
    size: u64,
    has_checksum: bool,
    files: u64,
}

#[derive(Default)]
struct Streams<'a> {
    packed_at: u64,
    /// The length of the first packed stream.
    packed: u64,
    folders: Vec<Folder>,
    /// The first folder's coders: each its method and properties.
    coders: Vec<(&'a [u8], &'a [u8])>,
    /// The size of every file that has content.
    sizes: Vec<u64>,
}

impl<'a> Streams<'a> {
    fn read(fields: &mut Fields<'a>) -> Parsed<Self> {
        let mut streams = Self::default();
        let mut seen = Seen::default();
        loop {
            match seen.first(fields.u8()?)? {
                0x00 => break,
                0x06 => streams.packs(fields)?,
                0x07 => streams.folders(fields)?,
                0x08 => streams.files(fields)?,
                _ => return Err(Stop::Invalid),
            }
        }
        if !seen.has(0x08) {
            streams.sizes = streams.folders.iter().map(|folder| folder.size).collect();
        }
        Ok(streams)
    }

    fn packs(&mut self, fields: &mut Fields<'a>) -> Parsed<()> {
        self.packed_at = number(fields)?;
        let count = items(fields)?;
        loop {
            match fields.u8()? {
                0x00 => return Ok(()),
                0x09 => {
                    for n in 0..count {
                        let size = number(fields)?;
                        if n == 0 {
                            self.packed = size;
                        }
                    }
                }
                0x0a => {
                    checksums(fields, count)?;
                }
                _ => return Err(Stop::Invalid),
            }
        }
    }

    fn folders(&mut self, fields: &mut Fields<'a>) -> Parsed<()> {
        if fields.u8()? != 0x0b {
            return Err(Stop::Invalid);
        }
        let count = items(fields)?;
        inside(fields)?;
        for n in 0..count {
            let (folder, coders) = folder(fields)?;
            self.folders.push(folder);
            if n == 0 {
                self.coders = coders;
            }
        }
        if fields.u8()? != 0x0c {
            return Err(Stop::Invalid);
        }
        for folder in &mut self.folders {
            for output in 0..folder.outputs {
                let size = number(fields)?;
                if output == folder.main {
                    folder.size = size;
                }
            }
        }
        loop {
            match fields.u8()? {
                0x00 => return Ok(()),
                0x0a => {
                    let defined = checksums(fields, count)?;
                    for (n, folder) in self.folders.iter_mut().enumerate() {
                        folder.has_checksum = defined.has(n);
                    }
                }
                _ => return Err(Stop::Invalid),
            }
        }
    }

    /// How the content of the folders divides into files.
    fn files(&mut self, fields: &mut Fields<'a>) -> Parsed<()> {
        let mut kind = fields.u8()?;
        if kind == 0x0d {
            let mut left = MAX_ITEMS;
            for folder in &mut self.folders {
                folder.files = number(fields)?;
                left = left.checked_sub(folder.files).ok_or(Stop::Limit)?;
            }
            kind = fields.u8()?;
        }
        let written = kind == 0x09;
        for folder in &self.folders {
            let mut left = folder.size;
            for _ in 1..folder.files {
                if !written {
                    return Err(Stop::Invalid);
                }
                let size = number(fields)?;
                left = left.checked_sub(size).ok_or(Stop::Invalid)?;
                self.sizes.push(size);
            }
            // The last file has what is left.
            if folder.files != 0 {
                self.sizes.push(left);
            }
        }
        if written {
            kind = fields.u8()?;
        }
        loop {
            match kind {
                0x00 => return Ok(()),
                0x0a => {
                    // A folder of one file can have had its checksum already.
                    let known = |folder: &&Folder| folder.files != 1 || !folder.has_checksum;
                    let unknown = self.folders.iter().filter(known);
                    checksums(fields, unknown.map(|folder| folder.files).sum())?;
                }
                _ => return Err(Stop::Invalid),
            }
            kind = fields.u8()?;
        }
    }
}

type Coders<'a> = Vec<(&'a [u8], &'a [u8])>;

fn folder<'a>(fields: &mut Fields<'a>) -> Parsed<(Folder, Coders<'a>)> {
    let few = |count: u64| (count <= MAX_CODERS).then_some(count).ok_or(Stop::Invalid);
    let mut coders = Vec::new();
    let (mut inputs, mut outputs) = (0, 0);
    for _ in 0..few(number(fields)?)? {
        let flags = fields.u8()?;
        if flags & 0xc0 != 0 {
            return Err(Stop::Invalid);
        }
        let id = fields.take(u64::from(flags & 0x0f))?;
        let (more_in, more_out) = if flags & 0x10 != 0 {
            (few(number(fields)?)?, few(number(fields)?)?)
        } else {
            (1, 1)
        };
        inputs += more_in;
        outputs += more_out;
        let mut properties = &[][..];
        if flags & 0x20 != 0 {
            let len = number(fields)?;
            properties = fields.take(len)?;
        }
        coders.push((id, properties));
    }
    // Every output but the content is the input of another coder.
    let bound = outputs.checked_sub(1).ok_or(Stop::Invalid)?;
    let mut is_bound = vec![false; outputs as usize];
    for _ in 0..bound {
        let _input = number(fields)?;
        let output = usize::try_from(number(fields)?).map_err(|_| Stop::Invalid)?;
        *is_bound.get_mut(output).ok_or(Stop::Invalid)? = true;
    }
    let main = is_bound.iter().position(|bound| !bound);
    let packed = inputs.checked_sub(bound).ok_or(Stop::Invalid)?;
    if packed > 1 {
        for _ in 0..packed {
            number(fields)?;
        }
    }
    let folder = Folder {
        outputs,
        main: main.ok_or(Stop::Invalid)? as u64,
        size: 0,
        has_checksum: false,
        files: 1,
    };
    Ok((folder, coders))
}

/// Give the tree every file of the header.
fn list(mut fields: Fields<'_>, tree: &mut Tree) -> Parsed<()> {
    let mut streams = Streams::default();
    let mut seen = Seen::default();
    loop {
        match seen.first(fields.u8()?)? {
            0x00 => {
                // Streams alone, with no file.
                tree.total(0);
                return Ok(());
            }
            0x02 => {
                while fields.u8()? != 0 {
                    let len = number(&mut fields)?;
                    fields.take(len)?;
                }
            }
            // Streams the header itself would need, then those of the files.
            0x03 => {
                Streams::read(&mut fields)?;
            }
            0x04 => streams = Streams::read(&mut fields)?,
            0x05 => break,
            _ => return Err(Stop::Invalid),
        }
    }
    let count = items(&mut fields)?;
    let mut names = Fields(&[]);
    let (mut no_content, mut no_folder) = (Bits::NONE, Bits::NONE);
    let mut times = (Bits::NONE, Fields(&[]));
    loop {
        let kind = number(&mut fields)?;
        if kind == 0 {
            break;
        }
        let len = number(&mut fields)?;
        let mut property = Fields(fields.take(len)?);
        match kind {
            0x0e => no_content = Bits::Some(property.0),
            // One bit for each file without content.
            0x0f => no_folder = Bits::Some(property.0),
            0x11 => {
                inside(&mut property)?;
                names = property;
            }
            0x14 => {
                let defined = Bits::read(&mut property, count)?;
                inside(&mut property)?;
                times = (defined, property);
            }
            _ => {}
        }
    }
    tree.total(count);
    let mut sizes = streams.sizes.iter();
    let mut without_content = 0;
    for n in 0..count as usize {
        let mut name = Vec::new();
        loop {
            match names.u16()? {
                0 => break,
                unit => name.push(unit),
            }
        }
        if name.is_empty() {
            return Err(Stop::Invalid);
        }
        let modified_ms = if times.0.has(n) {
            Some(windows_time(times.1.u64()?))
        } else {
            None
        };
        let (mut dir, mut size) = (false, 0);
        if no_content.has(n) {
            dir = !no_folder.has(without_content);
            without_content += 1;
        } else {
            size = *sizes.next().ok_or(Stop::Invalid)?;
        }
        let (name, stored) = utf16(name);
        tree.push(Entry {
            name: &name,
            stored: &stored,
            backslashes: false,
            dir,
            size,
            // Files are packed together, so none has a length of its own.
            packed: None,
            modified_ms,
        })?;
    }
    Ok(())
}

/// One bit for each of a number of things, the highest of a byte first.
#[derive(Clone, Copy)]
enum Bits<'a> {
    All,
    Some(&'a [u8]),
}

impl<'a> Bits<'a> {
    const NONE: Self = Self::Some(&[]);

    /// A byte that can stand for all bits set, or the bits after it.
    fn read(fields: &mut Fields<'a>, count: u64) -> Parsed<Self> {
        if fields.u8()? != 0 {
            return Ok(Self::All);
        }
        fields.take(count.div_ceil(8)).map(Self::Some)
    }

    fn has(self, n: usize) -> bool {
        match self {
            Self::All => true,
            Self::Some(bits) => bits
                .get(n / 8)
                .is_some_and(|byte| byte & (0x80 >> (n % 8)) != 0),
        }
    }
}

/// Pass the checksums of `count` streams, and tell which streams have one.
fn checksums<'a>(fields: &mut Fields<'a>, count: u64) -> Parsed<Bits<'a>> {
    let defined = Bits::read(fields, count)?;
    let written = match defined {
        Bits::All => count,
        Bits::Some(_) => (0..count as usize).filter(|&n| defined.has(n)).count() as u64,
    };
    fields.take(written * 4)?;
    Ok(defined)
}

/// The byte before data that says whether it is here or in a stream of its
/// own. No known program writes the latter.
fn inside(fields: &mut Fields<'_>) -> Parsed<()> {
    match fields.u8()? {
        0 => Ok(()),
        _ => Err(Stop::Invalid),
    }
}

/// A number of things the archive holds.
fn items(fields: &mut Fields<'_>) -> Parsed<u64> {
    let count = number(fields)?;
    if count > MAX_ITEMS {
        return Err(Stop::Limit);
    }
    Ok(count)
}

/// A number whose first byte tells, by its highest bits, how many follow. The
/// bits that are left are the number's highest.
fn number(fields: &mut Fields<'_>) -> Parsed<u64> {
    let first = fields.u8()?;
    let more = first.leading_ones();
    let mut number = 0;
    for (n, &byte) in fields.take(more.into())?.iter().enumerate() {
        number |= u64::from(byte) << (8 * n);
    }
    if more < 7 {
        number |= u64::from(first & (0x7f >> more)) << (8 * more);
    }
    Ok(number)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::super::{within, Question};
    use super::*;

    /// An archive that is this header alone.
    fn archive(header: &[u8]) -> Vec<u8> {
        let mut bytes = [MAGIC, &[0, 4, 0, 0, 0, 0]].concat();
        bytes.extend(0_u64.to_le_bytes());
        bytes.extend((header.len() as u64).to_le_bytes());
        bytes.extend([0; 4]);
        bytes.extend(header);
        bytes
    }

    fn names(header: &[u8]) -> Parsed<Vec<String>> {
        let source = super::super::Source::new(Cursor::new(archive(header))).unwrap();
        let mut tree = Tree::new(TREE_BYTES);
        walk(within(source, u64::MAX), &mut tree)?;
        let listing = tree.answer(&Question::Folder(Vec::new()), false);
        Ok(listing
            .entries
            .iter()
            .map(|entry| format!("{} {:?}", entry.path.text, entry.facts.size))
            .collect())
    }

    /// Two files without content, the second a folder.
    const TWO: &[u8] = b"\x01\x05\x02\x0e\x01\xc0\x0f\x01\x80\x11\x09\0a\0\0\0b\0\0\0\0\0";

    #[test]
    fn a_number_has_up_to_eight_more_bytes() {
        let read = |bytes: &[u8]| number(&mut Fields(bytes));
        assert_eq!(read(&[0x7f]), Ok(127));
        assert_eq!(read(&[0x81, 2]), Ok(0x102));
        assert_eq!(read(&[0xfe, 1, 0, 0, 0, 0, 0, 1]), Ok(1 << 48 | 1));
        assert_eq!(read(&[0xff, 1, 0, 0, 0, 0, 0, 0, 2]), Ok(2 << 56 | 1));
        assert_eq!(read(&[0x81]), Err(Stop::Invalid));
    }

    #[test]
    fn a_header_lists_files_without_content() {
        assert_eq!(names(TWO), Ok(vec!["b None".into(), "a Some(0)".into()]));
        assert_eq!(names(b""), Ok(Vec::new()));
        assert_eq!(names(b"\x01\0"), Ok(Vec::new()));
        // Every shorter header lacks something.
        for end in 1..TWO.len() - 1 {
            assert_eq!(names(&TWO[..end]), Err(Stop::Invalid), "{end}");
        }
    }

    #[test]
    fn a_header_that_names_too_much_is_refused_before_it_is_held() {
        let count = |count: u64| {
            let mut header = vec![1, 5, 0xff];
            header.extend(count.to_le_bytes());
            header.extend([0; 2]);
            names(&header)
        };
        // Within the bound the names are missing.
        assert_eq!(count(MAX_ITEMS), Err(Stop::Invalid));
        assert_eq!(count(MAX_ITEMS + 1), Err(Stop::Limit));
        assert_eq!(count(u64::MAX), Err(Stop::Limit));
        // One folder of streams that says how many files it holds.
        let files = |count: u64| {
            let mut header = b"\x01\x04\x07\x0b\x01\0\x01\x01\0\x0c\x05\0\x08\x0d\xff".to_vec();
            header.extend(count.to_le_bytes());
            header.extend([0; 4]);
            names(&header)
        };
        assert_eq!(files(MAX_ITEMS), Err(Stop::Invalid));
        assert_eq!(files(MAX_ITEMS + 1), Err(Stop::Limit));
    }

    #[test]
    fn a_packed_header_is_bounded_in_size_and_in_layers() {
        // Its packed stream is the packed header itself, so it never ends.
        let copied = |size: &[u8]| {
            let mut header = b"\x17\x06".to_vec();
            header.extend([0, 1, 9, 18, 0]);
            header.extend(b"\x07\x0b\x01\0\x01\x01\0\x0c");
            header.extend(size);
            header.extend(b"\0\0");
            header
        };
        let circle = copied(&[18]);
        assert_eq!(names(&circle), Err(Stop::Invalid));
        // 32 MiB, then a byte more.
        let [fits, past] = [0, 1].map(|low| copied(&[0xe2, low, 0, 0]));
        assert_eq!(names(&fits), Err(Stop::Invalid));
        assert_eq!(names(&past), Err(Stop::Limit));
    }

    #[test]
    fn a_section_of_a_header_comes_once() {
        // Each section is valid wherever it is, a second folder of streams
        // with the sizes of both included. Only its repetition is refused.
        let packed = &b"\x06\0\0\0"[..];
        let folders = &b"\x07\x0b\x01\0\x01\x01\0\x0c\x05\0"[..];
        let again = &b"\x07\x0b\x01\0\x01\x01\0\x0c\x05\x05\0"[..];
        let files = &b"\x08\0"[..];
        let file = b"\x05\x01\x11\x05\0a\0\0\0\0\0";
        let streams = |sections: &[&[u8]]| [b"\x04", &sections.concat()[..], b"\0"].concat();
        let list = |sections: &[&[u8]]| names(&[b"\x01", &sections.concat()[..], file].concat());

        let whole = streams(&[packed, folders, files]);
        let (properties, additional) = (&b"\x02\0"[..], &b"\x03\0"[..]);
        let once = Ok(vec!["a Some(5)".to_owned()]);
        assert_eq!(list(&[properties, additional, &whole]), once);
        for sections in [
            [packed, packed, folders, files],
            [packed, folders, again, files],
            [packed, folders, files, files],
        ] {
            assert_eq!(list(&[&streams(&sections)]), Err(Stop::Invalid));
        }
        for section in [properties, additional, &whole] {
            assert_eq!(list(&[section, section, &whole]), Err(Stop::Invalid));
        }
    }

    #[test]
    fn a_file_needs_the_content_it_is_said_to_have() {
        // Neither file is without content, and no stream holds any.
        let header = b"\x01\x05\x02\x11\x09\0a\0\0\0b\0\0\0\0\0";
        assert_eq!(names(header), Err(Stop::Invalid));
        // One folder of five bytes: three for the first file, two are left.
        let header = [
            &b"\x01\x04\x07\x0b\x01\0\x01\x01\0\x0c\x05\0\x08\x0d\x02\x09\x03\0\0"[..],
            &header[1..],
        ]
        .concat();
        assert_eq!(
            names(&header),
            Ok(vec!["a Some(3)".into(), "b Some(2)".into()])
        );
        let mut larger = header.clone();
        larger[16] = 6;
        assert_eq!(names(&larger), Err(Stop::Invalid));
    }
}
