//! Apple disk images: how the image is packed and what is on it.
//!
//! The entries of its HFS+ and APFS volumes are listed as an archive's. The
//! info tells about every image, also one whose volumes cannot be listed.

mod apfs;
mod hfs;
mod image;
mod lzfse;
mod volume;

use std::collections::BTreeSet;

use super::listing::{MAX_FOLDERS, MAX_PATH_BYTES};
use super::{display, Malformed, Source, MAX_READ_BYTES};
use crate::api::named_files::archive::{Entry, Parsed, Sink, Stop};
use crate::api::schema::{FormatInfo, InfoCell, InfoPart, InfoRow};
use image::{Image, Packing};

pub(super) use image::{has_trailer, matches};

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    info(source).map_err(|stop| {
        source.overdrawn |= stop == Stop::Limit;
        Malformed
    })
}

/// Hand over what the volumes hold.
pub(super) fn walk<S: Sink>(mut source: Source, sink: &mut S) -> Parsed<bool> {
    if is_encrypted(&mut source)? {
        return Err(Stop::Encrypted);
    }
    let mut image = Image::open(&mut source)?;
    let mut catalogs = Vec::new();
    let room = volume::Room::new();
    for partition in 0..image.partitions.len() {
        match file_system(&mut image, partition)? {
            Some(FileSystem::Hfs) => catalogs.push(hfs::catalog(&mut image, partition, &room)?),
            Some(FileSystem::Apfs) => {
                catalogs.extend(apfs::catalogs(&mut image, partition, &room)?)
            }
            None => {}
        }
    }
    volume::push(catalogs, sink)?;
    Ok(false)
}

fn is_encrypted(source: &mut Source) -> Parsed<bool> {
    let len = source.size.min(image::ENCRYPTED.len() as u64);
    let head = source.bytes(0, len).map_err(|_| Stop::Invalid)?;
    Ok(head == image::ENCRYPTED)
}

#[derive(Clone, Copy)]
enum FileSystem {
    Hfs,
    Apfs,
}

fn file_system(image: &mut Image, partition: usize) -> Parsed<Option<FileSystem>> {
    const START: u64 = 1026;
    if image.partitions[partition].bytes < START {
        return Ok(None);
    }
    let start = image.read(partition, 0, START)?;
    Ok(if start[32..].starts_with(b"NXSB") {
        Some(FileSystem::Apfs)
    } else if matches!(&start[1024..], b"H+" | b"HX") {
        Some(FileSystem::Hfs)
    } else {
        None
    })
}

fn info(source: &mut Source) -> Parsed<FormatInfo> {
    let row = |label: &str, value: String| InfoRow {
        label: label.into(),
        value,
        to: None,
        mono: false,
    };
    let answer = |parts| FormatInfo {
        format: String::new(),
        title: "Disk image".into(),
        parts,
        pages: Default::default(),
        media: None,
    };
    if is_encrypted(source)? {
        let mut rows = vec![row("Encrypted", "yes".into())];
        rows.extend(image::cipher(source)?.map(|cipher| row("Cipher", cipher.into())));
        return Ok(answer(vec![InfoPart::Rows { title: None, rows }]));
    }

    let mut image = Image::open(source)?;
    let mut packings = BTreeSet::new();
    let size = image.sectors.checked_mul(image::SECTOR);
    let size = size.ok_or(Stop::Invalid)?;
    let (mut locked, mut readable) = (false, true);
    let (mut volumes, mut partitions) = (Vec::new(), Vec::new());
    for index in 0..image.partitions.len() {
        let partition = &image.partitions[index];
        packings.extend(partition.packings().filter_map(|packing| match packing {
            Packing::Zero | Packing::Raw => None,
            Packing::Zlib => Some("zlib"),
            Packing::Bzip2 => Some("bzip2"),
            Packing::Lzfse => Some("LZFSE"),
            Packing::Lzma => Some("LZMA"),
            Packing::Other => Some("unknown"),
        }));
        let (name, bytes) = (partition.name.clone(), partition.bytes);

        // What cannot be read of a volume is left out of an image's info, and
        // takes only the way to its contents.
        let system = match file_system(&mut image, index) {
            Ok(Some(FileSystem::Hfs)) => {
                match hfs::name(&mut image, index) {
                    Ok(name) => volumes.push(name),
                    Err(_) => readable = false,
                }
                Some("HFS+")
            }
            Ok(Some(FileSystem::Apfs)) => {
                match apfs::names(&mut image, index) {
                    Ok(names) => volumes.extend(names),
                    Err(Stop::Encrypted) => locked = true,
                    Err(_) => readable = false,
                }
                Some("APFS")
            }
            Ok(None) => None,
            Err(_) => {
                readable = false;
                None
            }
        };
        if is_map(&name) {
            continue;
        }
        partitions.push(vec![
            Some(InfoCell::Text(display(name.trim().as_bytes()))),
            system.map(|system| InfoCell::Text(system.into())),
            Some(InfoCell::Text(size_text(bytes))),
        ]);
    }

    let compression = if packings.is_empty() {
        "none".into()
    } else {
        packings.into_iter().collect::<Vec<_>>().join(", ")
    };
    let mut rows = vec![
        row("Compression", compression),
        row("Unpacked size", size_text(size)),
        row("Encrypted", if locked { "yes" } else { "no" }.into()),
    ];
    if readable && !locked && !volumes.is_empty() {
        let names: Vec<_> = volumes
            .iter()
            .map(|name| display(name.as_bytes()))
            .collect();
        rows.push(InfoRow {
            to: Some("@entries".into()),
            ..row("Contents", names.join(", "))
        });
    }
    let mut parts = vec![InfoPart::Rows { title: None, rows }];
    if !partitions.is_empty() {
        parts.push(InfoPart::Table {
            title: Some("Partitions".into()),
            columns: ["Name", "File system", "Size"].map(Into::into).into(),
            rows: partitions,
            total: None,
            cut: false,
        });
    }
    Ok(answer(parts))
}

/// Whether a table is for the partition map or for free space, by its name:
/// `disk image (Apple_HFS : 4)` ends in the type the image was made with.
fn is_map(name: &str) -> bool {
    let kind = name
        .rsplit_once('(')
        .and_then(|(_, kind)| kind.split_once(" :"))
        .map_or("", |(kind, _)| kind);
    matches!(
        kind,
        "MBR"
            | "DDM"
            | "Apple_partition_map"
            | "Apple_Free"
            | "Primary GPT Header"
            | "Primary GPT Table"
            | "Backup GPT Table"
            | "Backup GPT Header"
    )
}

fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["kB", "MB", "GB", "TB", "PB", "EB"];
    if bytes < 1000 {
        return format!("{bytes} bytes");
    }
    let mut tenths = u128::from(bytes) * 10;
    let mut unit = "";
    for larger in UNITS {
        tenths = (tenths + 500) / 1000;
        unit = larger;
        if tenths < 10_000 {
            break;
        }
    }
    format!("{}.{} {unit}", tenths / 10, tenths % 10)
}

fn field<const N: usize>(bytes: &[u8], at: usize) -> Parsed<[u8; N]> {
    bytes
        .get(at..)
        .and_then(<[u8]>::first_chunk)
        .copied()
        .ok_or(Stop::Invalid)
}

fn be16(bytes: &[u8], at: usize) -> Parsed<u16> {
    field(bytes, at).map(u16::from_be_bytes)
}

fn be32(bytes: &[u8], at: usize) -> Parsed<u32> {
    field(bytes, at).map(u32::from_be_bytes)
}

fn be64(bytes: &[u8], at: usize) -> Parsed<u64> {
    field(bytes, at).map(u64::from_be_bytes)
}

fn le16(bytes: &[u8], at: usize) -> Parsed<u16> {
    field(bytes, at).map(u16::from_le_bytes)
}

fn le32(bytes: &[u8], at: usize) -> Parsed<u32> {
    field(bytes, at).map(u32::from_le_bytes)
}

fn le64(bytes: &[u8], at: usize) -> Parsed<u64> {
    field(bytes, at).map(u64::from_le_bytes)
}

#[cfg(test)]
mod tests;
