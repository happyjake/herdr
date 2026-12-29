mod audio;

use std::path::Path;

use crate::api::schema::{PaneFileArchiveFormat, PaneFileKind};

use super::{accepts_text, archive, image, raster, text_media_type, OpenedFile, Sniffed};

/// The same media classification the file-open path uses.
pub(crate) fn sniff_media_format(
    bytes: &[u8],
    path: &Path,
    size: u64,
    read_at: impl FnMut(&mut [u8], u64) -> Option<()>,
) -> Option<&'static crate::file_info::Format> {
    match sniff_source(bytes, path, size, read_at) {
        Sniffed::Container(_, media_type) => crate::file_info::recognize_media(media_type),
        _ => None,
    }
}

pub(super) fn sniff_level_two(bytes: &[u8], path: &Path, opened: &OpenedFile) -> Sniffed {
    sniff_source(bytes, path, opened.size, |buf, at| {
        opened.content.read_exact_at(buf, at).ok()
    })
}

/// The kind of a file for a client that draws infos or lists entries. Whether
/// it is a disk image comes first, as one can start with the bytes of any kind.
pub(super) fn sniff_accepted(bytes: &[u8], path: &Path, opened: &OpenedFile) -> Sniffed {
    if opened.is_disk_image(path, bytes) {
        return Sniffed::Listed("dmg", "application/x-apple-diskimage");
    }
    sniff_level_two(bytes, path, opened)
}

pub(super) fn sniff_source(
    bytes: &[u8],
    path: &Path,
    size: u64,
    read_at: impl FnMut(&mut [u8], u64) -> Option<()>,
) -> Sniffed {
    const OTHER: Sniffed = Sniffed::Other("application/octet-stream");

    if matches!(
        bytes.strip_prefix(b"%PDF-"),
        Some([b'0'..=b'9', b'.', b'0'..=b'9', b'\r' | b'\n', ..])
    ) {
        return Sniffed::Container(PaneFileKind::Pdf, "application/pdf");
    }
    if accepts_text(bytes, size) {
        return Sniffed::Text;
    }
    // The first bytes of a tar are a member name. Validate the header before
    // looking for an image or media signature that could occur in that name.
    if bytes.get(257..262) == Some(b"ustar") && archive::valid_tar_header(bytes) {
        return Sniffed::Archive(PaneFileArchiveFormat::Tar);
    }
    if starts_zip(bytes) {
        const PACKAGES: &[&str] = &["docx", "xlsx", "pptx", "jar", "apk", "ipa", "epub"];
        return if has_extension(path, PACKAGES) {
            OTHER
        } else {
            Sniffed::Archive(PaneFileArchiveFormat::Zip)
        };
    }
    if bytes.starts_with(b"\x1f\x8b")
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                let name = name.to_ascii_lowercase();
                name.ends_with(".tar.gz") || name.ends_with(".tgz")
            })
    {
        return Sniffed::Archive(PaneFileArchiveFormat::TarGz);
    }
    if let Some(format) =
        raster::Format::sniff(bytes).filter(|format| format.has_header(bytes, size))
    {
        return Sniffed::Image(image::Format::Raster(format));
    }
    match container(bytes, path, size, read_at) {
        Some((PaneFileKind::Image, "image/webp")) => Sniffed::Image(image::Format::Webp),
        Some((PaneFileKind::Image, "image/avif")) => Sniffed::Image(image::Format::Avif),
        Some((kind, media_type)) => Sniffed::Container(kind, media_type),
        None => OTHER,
    }
}

pub(super) fn starts_zip(bytes: &[u8]) -> bool {
    bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06")
}

/// The container and media type of an archive that is listed and whose entries
/// do not open. A disk image is told before, by [`sniff_accepted`].
pub(super) fn listed(
    bytes: &[u8],
    path: &Path,
    opened: &OpenedFile,
) -> Option<(&'static str, &'static str)> {
    use crate::file_info::listing::{deb, pkg, rar, seven};

    if seven::matches(bytes, opened.size) {
        Some(("7z", "application/x-7z-compressed"))
    } else if rar::matches(bytes) {
        Some(("rar", "application/vnd.rar"))
    } else if deb::matches(bytes) {
        Some(("deb", "application/vnd.debian.binary-package"))
    } else if pkg::matches(bytes) && has_extension(path, &["pkg", "mpkg"]) {
        Some(("pkg", "application/x-xar"))
    } else {
        None
    }
}

pub(super) fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension().is_some_and(|extension| {
        extensions
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

fn container(
    bytes: &[u8],
    path: &Path,
    file_size: u64,
    mut read_at: impl FnMut(&mut [u8], u64) -> Option<()>,
) -> Option<(PaneFileKind, &'static str)> {
    use PaneFileKind::{Audio, Image, Video};

    if let Some(media) =
        iso_media(bytes, file_size).or_else(|| legacy_quicktime(bytes, file_size, &mut read_at))
    {
        return Some(media);
    }
    if has_ebml_header(bytes, file_size) {
        let audio = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("weba"));
        return Some(if audio {
            (Audio, "audio/webm")
        } else {
            (Video, "video/webm")
        });
    }
    if matches!(bytes.get(..4), Some(b"RIFF" | b"RF64" | b"BW64"))
        && bytes.get(8..12) == Some(b"WAVE")
    {
        return has_wave_header(bytes, file_size).then_some((Audio, "audio/wav"));
    }
    if bytes.starts_with(b"RIFF") {
        let (format, chunk, length) = riff_first_chunk(bytes, file_size)?;
        return (format == b"WEBP" && has_webp_header(bytes, chunk, length))
            .then_some((Image, "image/webp"));
    }

    let media_type = if has_ogg_header(bytes, file_size) {
        "audio/ogg"
    } else if matches!(
        bytes.get(..8),
        Some([b'f', b'L', b'a', b'C', 0 | 0x80, 0, 0, 34])
    ) && file_size >= 42
    {
        "audio/flac"
    } else {
        audio::media_type(bytes, file_size, read_at)?
    };
    Some((Audio, media_type))
}

fn has_ogg_header(bytes: &[u8], file_size: u64) -> bool {
    let [b'O', b'g', b'g', b'S', 0, 0..=7, ..] = bytes else {
        return false;
    };
    let Some(end) = bytes.get(26).map(|count| 27 + usize::from(*count)) else {
        return false;
    };
    bytes.get(27..end).is_some_and(|segments| {
        let payload = segments.iter().map(|&count| u64::from(count)).sum::<u64>();
        end as u64 + payload <= file_size
    })
}

fn has_webp_header(bytes: &[u8], chunk: &[u8; 4], length: u64) -> bool {
    match (chunk, length) {
        (b"VP8 ", 10..) => bytes.get(23..26) == Some(b"\x9d\x01\x2a"),
        (b"VP8L", 5..) => matches!(bytes.get(20..25), Some([0x2f, _, _, _, 0..=31])),
        (b"VP8X", 10) => bytes
            .get(20..24)
            .is_some_and(|header| header[0] & 0xc1 == 0 && header[1..] == [0; 3]),
        _ => false,
    }
}

fn has_wave_header(bytes: &[u8], file_size: u64) -> bool {
    let Some(head) = bytes.first_chunk::<20>() else {
        return false;
    };
    let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
    let chunk_size = u64::from(u32::from_le_bytes([head[16], head[17], head[18], head[19]]));
    let chunk = &head[12..16];
    if &head[..4] != b"RIFF" {
        return size == u32::MAX
            && chunk == b"ds64"
            && chunk_size >= 28
            && 20 + chunk_size <= file_size;
    }
    let end = match size {
        0 | u32::MAX => file_size,
        size => (u64::from(size) + 8).min(file_size),
    };
    chunk.iter().all(|byte| (b' '..=b'~').contains(byte))
        && (chunk != b"fmt " || chunk_size >= 16)
        && 20 + chunk_size + chunk_size % 2 <= end
}

fn riff_first_chunk(bytes: &[u8], file_size: u64) -> Option<(&[u8; 4], &[u8; 4], u64)> {
    let riff_end = u64::from(u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?)) + 8;
    let format = bytes.get(8..12)?.try_into().ok()?;
    let chunk: &[u8; 4] = bytes.get(12..16)?.try_into().ok()?;
    let length = u64::from(u32::from_le_bytes(bytes.get(16..20)?.try_into().ok()?));
    (chunk.iter().all(|byte| (b' '..=b'~').contains(byte))
        && riff_end <= file_size
        && 20 + length + length % 2 <= riff_end)
        .then_some((format, chunk, length))
}

fn has_ebml_header(bytes: &[u8], file_size: u64) -> bool {
    let Some(encoded_size) = bytes.strip_prefix(b"\x1a\x45\xdf\xa3") else {
        return false;
    };
    let Some(&first) = encoded_size.first().filter(|&&byte| byte != 0) else {
        return false;
    };
    let length = first.leading_zeros() as usize + 1;
    let Some(size) = encoded_size.get(..length) else {
        return false;
    };
    let value = size[1..]
        .iter()
        .fold(u64::from(first & (0x7f >> (length - 1))), |value, &byte| {
            (value << 8) | u64::from(byte)
        });
    value != 0 && value != (1_u64 << (7 * length)) - 1 && 4 + length as u64 + value <= file_size
}

fn iso_media(bytes: &[u8], file_size: u64) -> Option<(PaneFileKind, &'static str)> {
    use PaneFileKind::{Audio, Image, Video};

    if bytes.get(4..8)? != b"ftyp" {
        return None;
    }
    let size = u32::from_be_bytes(bytes[..4].try_into().ok()?);
    let (start, box_size) = match size {
        0 => (8, file_size),
        1 => {
            let extended = u64::from_be_bytes(bytes.get(8..16)?.try_into().ok()?);
            (16, extended)
        }
        size => (8, u64::from(size)),
    };
    if box_size < start as u64 + 8 || box_size > file_size || box_size % 4 != 0 {
        return None;
    }
    // A long list of brands is judged on the part in the bytes at hand.
    let end = box_size.min(bytes.len() as u64) as usize;
    let brands = bytes.get(start..end)?;
    let major = brands.get(..4)?;
    if !major.iter().all(|byte| (b' '..=b'~').contains(byte)) {
        return None;
    }
    let has_brand = |a: &[u8; 4], b: &[u8; 4]| {
        major == a
            || major == b
            || brands.get(8..).is_some_and(|compatible| {
                compatible
                    .chunks_exact(4)
                    .any(|brand| brand == a || brand == b)
            })
    };
    Some(if has_brand(b"avif", b"avis") {
        (Image, "image/avif")
    } else if [
        (b"heic", b"heix"),
        (b"hevc", b"hevx"),
        (b"heim", b"heis"),
        (b"hevm", b"hevs"),
        (b"mif1", b"msf1"),
    ]
    .into_iter()
    .any(|(a, b)| has_brand(a, b))
    {
        return None;
    } else if has_brand(b"M4A ", b"M4B ") {
        (Audio, "audio/mp4")
    } else if major == b"qt  " {
        (Video, "video/quicktime")
    } else {
        (Video, "video/mp4")
    })
}

fn legacy_quicktime(
    bytes: &[u8],
    file_size: u64,
    read_at: &mut impl FnMut(&mut [u8], u64) -> Option<()>,
) -> Option<(PaneFileKind, &'static str)> {
    let mut header_at = |at: u64| {
        if at.checked_add(8)? > file_size {
            return None;
        }
        if let Ok(start) = usize::try_from(at) {
            if let Some(head) = bytes.get(start..).and_then(<[u8]>::first_chunk::<8>) {
                return Some(*head);
            }
        }
        let mut head = [0; 8];
        read_at(&mut head, at)?;
        Some(head)
    };
    let mut at = 0;
    for _ in 0..32 {
        let [a, b, c, d, tag @ ..] = header_at(at)?;
        if &tag == b"ftyp" {
            return iso_media(bytes.get(usize::try_from(at).ok()?..)?, file_size - at);
        }
        let (size, header_len) = match u32::from_be_bytes([a, b, c, d]) {
            1 => (u64::from_be_bytes(header_at(at + 8)?), 16),
            size => (u64::from(size), 8),
        };
        let end = at.checked_add(size)?;
        if size < header_len || end > file_size {
            return None;
        }
        match &tag {
            b"moov" => {
                if size - header_len < 8 {
                    return None;
                }
                let [a, b, c, d, child @ ..] = header_at(at + header_len)?;
                let length = u64::from(u32::from_be_bytes([a, b, c, d]));
                return ((8..=size - header_len).contains(&length)
                    && matches!(&child, b"mvhd" | b"trak" | b"cmov"))
                .then_some((PaneFileKind::Video, "video/quicktime"));
            }
            b"free" | b"skip" | b"wide" | b"mdat" => at = end,
            _ => return None,
        }
    }
    None
}

pub(super) fn ticket_kind(
    bytes: &[u8],
    path: &Path,
    opened: &OpenedFile,
) -> (PaneFileKind, &'static str) {
    use PaneFileKind::{Image, Other, Text};

    match sniff_level_two(bytes, path, opened) {
        Sniffed::Raster(format) => (Image, format.media_type()),
        Sniffed::Image(format) => (Image, format.media_type()),
        Sniffed::Archive(format) => (PaneFileKind::Archive, format.media_type()),
        Sniffed::Listed(_, media_type) => (PaneFileKind::Archive, media_type),
        Sniffed::Compressed(file) => (PaneFileKind::Archive, file.packing.media_type),
        Sniffed::Other(media_type) => (Other, media_type),
        Sniffed::Text => (Text, text_media_type(path)),
        Sniffed::Container(kind, media_type) => (kind, media_type),
    }
}

pub(super) fn http_type(media_type: &str) -> &str {
    if media_type.starts_with("audio/")
        || media_type.starts_with("video/")
        || matches!(
            media_type,
            "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/avif"
        )
    {
        media_type
    } else {
        "application/octet-stream"
    }
}

#[cfg(test)]
mod tests {
    use super::http_type;

    #[test]
    fn named_file_ticket_http_content_type_falls_back_for_unlisted_types() {
        for media_type in [
            "image/bmp",
            "image/svg+xml",
            "text/plain",
            "application/pdf",
        ] {
            assert_eq!(http_type(media_type), "application/octet-stream");
        }
        for media_type in [
            "image/png",
            "image/jpeg",
            "image/gif",
            "image/webp",
            "image/avif",
            "audio/mpeg",
            "video/mp4",
        ] {
            assert_eq!(http_type(media_type), media_type);
        }
    }
}
