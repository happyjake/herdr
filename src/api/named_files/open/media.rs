use std::path::Path;

use crate::api::schema::PaneFileKind;

pub(super) fn preview(
    bytes: &[u8],
    path: &Path,
    file_size: u64,
) -> Option<(PaneFileKind, &'static str)> {
    use PaneFileKind::{Audio, Pdf, Video};

    if bytes.starts_with(b"%PDF-") {
        return Some((Pdf, "application/pdf"));
    }
    if let Some((kind, media_type)) = iso_media(bytes, file_size) {
        return (kind != PaneFileKind::Image).then_some((kind, media_type));
    }
    if bytes.starts_with(b"\x1a\x45\xdf\xa3") {
        let audio = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("weba"));
        return Some(if audio {
            (Audio, "audio/webm")
        } else {
            (Video, "video/webm")
        });
    }
    let media_type = if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE") {
        "audio/wav"
    } else if matches!(bytes, [b'O', b'g', b'g', b'S', 0, 0..=7, ..]) {
        "audio/ogg"
    } else if bytes.starts_with(b"fLaC") {
        "audio/flac"
    } else if let [0xff, flags, rate, frame_flags, ..] = *bytes {
        if flags & 0xf6 == 0xf0 && (rate >> 2) & 0x0f < 13 {
            "audio/aac"
        } else if flags & 0xe0 == 0xe0
            && flags & 0x18 != 0x08
            && flags & 0x06 != 0
            && rate & 0xf0 != 0xf0
            && rate & 0x0c != 0x0c
            && frame_flags & 0x03 != 0x02
        {
            "audio/mpeg"
        } else {
            return None;
        }
    } else if let [b'I', b'D', b'3', 2..=4, 0..=254, _, size @ ..] = bytes {
        if !size
            .get(..4)
            .is_some_and(|size| size.iter().all(|byte| byte & 0x80 == 0))
        {
            return None;
        }
        "audio/mpeg"
    } else {
        return None;
    };
    Some((Audio, media_type))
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
    if box_size < start as u64 + 4 || box_size > file_size {
        return None;
    }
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
    } else if has_brand(b"M4A ", b"M4B ") {
        (Audio, "audio/mp4")
    } else if major == b"qt  " {
        (Video, "video/quicktime")
    } else {
        (Video, "video/mp4")
    })
}

pub(super) fn ticket_kind(bytes: &[u8], path: &Path, size: u64) -> (PaneFileKind, &'static str) {
    use PaneFileKind::{Image, Other, Text};

    if let Some((kind, media_type)) = preview(bytes, path, size) {
        return (kind, media_type);
    }
    if let Some((Image, media_type)) = iso_media(bytes, size) {
        return (Image, media_type);
    }
    match super::sniff(bytes, size) {
        super::Sniffed::Raster(format) => (Image, format.media_type()),
        super::Sniffed::Other("image/webp") => (Image, "image/webp"),
        super::Sniffed::Other(media_type) => (Other, media_type),
        super::Sniffed::Text => (Text, super::text_media_type(path)),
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
