mod avif;

use std::io::{Cursor, Read, Seek, SeekFrom};

use crate::api::schema::{PaneFileInfo, PaneFileKind, PaneFileOriginal};
use crate::picture_resize::ExifOrientation;

use super::{encode_with, picture_budget, raster, Details, Failure};

// GIF data is walked in sub-blocks. Keep even the metadata walk bounded.
const HEADER_SCAN_BYTES: u64 = 64 * 1024 * 1024;

pub(super) fn preview(
    id: &str,
    mut file: PaneFileInfo,
    mut source: impl Read + Seek + Send + 'static,
    prefix: &[u8],
    format: Format,
    width: Option<u32>,
    max_bytes: u64,
) -> Result<String, Failure> {
    file.kind = PaneFileKind::Image;
    file.media_type = format.media_type().into();
    let mut original = format.describe(&mut source, prefix, file.size);
    let mut image = None;
    if let Format::Raster(format) = format {
        if original
            .px
            .is_none_or(|[w, h]| u64::from(w) * u64::from(h) <= raster::MAX_PIXELS)
        {
            if let Some(budget) = picture_budget(id, &file, Some(&original)) {
                image = raster::preview(
                    source,
                    file.size,
                    max_bytes,
                    format,
                    width.unwrap_or(1024),
                    budget,
                )?;
            }
        }
    }
    if let Some(image) = &image {
        original.px = Some(image.source_px);
    }
    encode_with(
        id,
        file,
        None,
        image,
        Details {
            original: Some(original),
            ..Details::default()
        },
    )
}

#[derive(Clone, Copy)]
pub(super) enum Format {
    Raster(raster::Format),
    Webp,
    Avif,
}

impl Format {
    pub(super) fn media_type(self) -> &'static str {
        match self {
            Self::Raster(format) => format.media_type(),
            Self::Webp => "image/webp",
            Self::Avif => "image/avif",
        }
    }

    fn describe(self, source: impl Read + Seek, prefix: &[u8], size: u64) -> PaneFileOriginal {
        let (px, animated) = match self {
            Self::Raster(format) => {
                let mut header = Header::new(source, size);
                match format {
                    raster::Format::Png => png(&mut header),
                    raster::Format::Jpeg => {
                        let (px, orientation) = jpeg(&mut header);
                        px.map(|px| (orientation.dimensions(px), false))
                    }
                    raster::Format::Gif => gif(&mut header),
                }
            }
            Self::Webp => webp(prefix, size),
            Self::Avif => avif::dimensions(source, prefix, size).map(|px| (px, false)),
        }
        .map_or((None, false), |(px, animated)| (Some(px), animated));
        PaneFileOriginal {
            media_type: self.media_type().into(),
            size,
            px,
            animated: animated.then_some(true),
        }
    }
}

struct Header<R> {
    reader: R,
    buffer: [u8; 8192],
    buffered_at: u64,
    buffered: usize,
    at: u64,
    end: u64,
}

impl<R: Read + Seek> Header<R> {
    fn new(reader: R, size: u64) -> Self {
        Self {
            reader,
            buffer: [0; 8192],
            buffered_at: 0,
            buffered: 0,
            at: 0,
            end: size.min(HEADER_SCAN_BYTES),
        }
    }

    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let next = self.at.checked_add(N as u64)?;
        if next > self.end {
            return None;
        }
        if next > self.buffered_at + self.buffered as u64 {
            self.buffered_at = self.at;
            self.buffered = (self.end - self.at).min(self.buffer.len() as u64) as usize;
            self.reader.seek(SeekFrom::Start(self.at)).ok()?;
            self.reader
                .read_exact(&mut self.buffer[..self.buffered])
                .ok()?;
        }
        let start = (self.at - self.buffered_at) as usize;
        let bytes = self.buffer.get(start..start + N)?.try_into().ok()?;
        self.at = next;
        Some(bytes)
    }

    fn skip(&mut self, count: u64) -> Option<()> {
        let next = self.at.checked_add(count)?;
        if next > self.end {
            return None;
        }
        self.at = next;
        Some(())
    }

    fn take_segment(&mut self, len: u16) -> Option<Vec<u8>> {
        let at = self.at;
        self.skip(u64::from(len))?;
        let mut bytes = vec![0; usize::from(len)];
        self.reader.seek(SeekFrom::Start(at)).ok()?;
        self.reader.read_exact(&mut bytes).ok()?;
        Some(bytes)
    }
}

fn dimensions(w: u32, h: u32) -> Option<[u32; 2]> {
    (w != 0 && h != 0).then_some([w, h])
}

fn png(header: &mut Header<impl Read + Seek>) -> Option<([u32; 2], bool)> {
    header.skip(8)?;
    if header.take::<8>()? != *b"\0\0\0\x0dIHDR" {
        return None;
    }
    let w = u32::from_be_bytes(header.take()?);
    let h = u32::from_be_bytes(header.take()?);
    header.take::<9>()?;
    let px = dimensions(w, h)?;
    let animated = png_animation(header).unwrap_or(false);
    Some((px, animated))
}

fn png_animation(header: &mut Header<impl Read + Seek>) -> Option<bool> {
    loop {
        let len = u32::from_be_bytes(header.take()?);
        match &header.take::<4>()? {
            b"IDAT" | b"IEND" => return Some(false),
            b"acTL" if len == 8 => {
                let frames = u32::from_be_bytes(header.take()?);
                header.take::<8>()?;
                return Some(frames > 1);
            }
            _ => header.skip(u64::from(len) + 4)?,
        }
    }
}

pub(super) fn jpeg_orientation(bytes: &[u8]) -> ExifOrientation {
    jpeg(&mut Header::new(Cursor::new(bytes), bytes.len() as u64)).1
}

fn jpeg(header: &mut Header<impl Read + Seek>) -> (Option<[u32; 2]>, ExifOrientation) {
    let mut px = None;
    let mut orientation = None;
    // A missing or malformed later segment leaves any frame size already read.
    let _ = jpeg_metadata(header, &mut px, &mut orientation);
    (px, orientation.unwrap_or_default())
}

fn jpeg_metadata(
    header: &mut Header<impl Read + Seek>,
    px: &mut Option<[u32; 2]>,
    orientation: &mut Option<ExifOrientation>,
) -> Option<()> {
    header.skip(2)?;
    loop {
        if header.take::<1>()? != [0xff] {
            return None;
        }
        let [mut marker] = header.take()?;
        while marker == 0xff {
            [marker] = header.take()?;
        }
        if matches!(marker, 0x00 | 0xd0..=0xda) {
            return None;
        }
        if marker == 0x01 {
            continue;
        }
        let payload = u16::from_be_bytes(header.take()?).checked_sub(2)?;
        if marker == 0xe1 && payload >= 6 && orientation.is_none() {
            let signature = header.take::<6>()?;
            if signature == *b"Exif\0\0" {
                let data = header.take_segment(payload - 6)?;
                *orientation = Some(ExifOrientation::from_tiff(&data).unwrap_or_default());
            } else {
                header.skip(u64::from(payload - 6))?;
            }
        } else if px.is_none()
            && matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf)
        {
            if payload < 6 {
                return None;
            }
            let [_precision, h1, h2, w1, w2, components] = header.take()?;
            if components == 0 || payload != 6 + 3 * u16::from(components) {
                return None;
            }
            header.skip(u64::from(payload - 6))?;
            *px = Some(dimensions(
                u16::from_be_bytes([w1, w2]).into(),
                u16::from_be_bytes([h1, h2]).into(),
            )?);
        } else {
            header.skip(payload.into())?;
        }
        if px.is_some() && orientation.is_some() {
            return Some(());
        }
    }
}

fn gif(header: &mut Header<impl Read + Seek>) -> Option<([u32; 2], bool)> {
    header.skip(6)?;
    let [w1, w2, h1, h2, packed, _, _] = header.take()?;
    let px = dimensions(
        u16::from_le_bytes([w1, w2]).into(),
        u16::from_le_bytes([h1, h2]).into(),
    )?;
    Some((px, gif_animation(header, packed).unwrap_or(false)))
}

fn gif_palette_bytes(packed: u8) -> u64 {
    if packed & 0x80 != 0 {
        3 * (2 << (packed & 7))
    } else {
        0
    }
}

fn gif_animation(header: &mut Header<impl Read + Seek>, screen: u8) -> Option<bool> {
    header.skip(gif_palette_bytes(screen))?;
    let mut frame = false;
    loop {
        match header.take::<1>()?[0] {
            0x3b => return Some(false),
            0x21 => header.skip(1)?,
            0x2c => {
                let descriptor = header.take::<9>()?;
                header.skip(gif_palette_bytes(descriptor[8]))?;
                header.take::<1>()?;
                if frame {
                    return Some(true);
                }
                frame = true;
            }
            _ => return None,
        }
        loop {
            let [count] = header.take()?;
            if count == 0 {
                break;
            }
            header.skip(count.into())?;
        }
    }
}

fn webp(bytes: &[u8], size: u64) -> Option<([u32; 2], bool)> {
    let end = u64::from(u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?)) + 8;
    if end > size {
        return None;
    }
    let mut at = 12usize;
    while (at as u64).checked_add(8)? <= end {
        let chunk = bytes.get(at..at + 8)?;
        let len = u32::from_le_bytes(chunk[4..].try_into().ok()?);
        let data = at + 8;
        let next = (data as u64) + u64::from(len) + u64::from(len % 2);
        if next > end {
            return None;
        }
        let (w, h, animated) = match &chunk[..4] {
            b"VP8X" if len == 10 => {
                let [flags, _, _, _, a, b, c, d, e, f] = *bytes.get(data..data + 10)? else {
                    return None;
                };
                (
                    1 + u32::from_le_bytes([a, b, c, 0]),
                    1 + u32::from_le_bytes([d, e, f, 0]),
                    flags & 2 != 0,
                )
            }
            b"VP8L" if len >= 5 => {
                if bytes.get(data) != Some(&0x2f) {
                    return None;
                }
                let bits = u32::from_le_bytes(bytes.get(data + 1..data + 5)?.try_into().ok()?);
                if bits >> 29 != 0 {
                    return None;
                }
                (1 + (bits & 0x3fff), 1 + ((bits >> 14) & 0x3fff), false)
            }
            b"VP8 " if len >= 10 => {
                let frame = bytes.get(data..data + 10)?;
                if frame[0] & 1 != 0 || frame[3..6] != [0x9d, 1, 0x2a] {
                    return None;
                }
                (
                    u32::from(u16::from_le_bytes([frame[6], frame[7]]) & 0x3fff),
                    u32::from(u16::from_le_bytes([frame[8], frame[9]]) & 0x3fff),
                    false,
                )
            }
            b"VP8X" | b"VP8L" | b"VP8 " => return None,
            _ => {
                at = usize::try_from(next).ok()?;
                continue;
            }
        };
        return Some((dimensions(w, h)?, animated));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn describe(bytes: &[u8], format: Format) -> (Option<[u32; 2]>, bool) {
        let original = format.describe(Cursor::new(bytes), bytes, bytes.len() as u64);
        assert_ne!(original.animated, Some(false));
        (original.px, original.animated == Some(true))
    }

    #[test]
    fn named_image_webp_reads_all_three_headers_and_checks_truncation() {
        let mut lossy = vec![0; 10];
        lossy[3..10].copy_from_slice(&[0x9d, 1, 0x2a, 23, 0, 19, 0]);
        let packed = (22u32 | 18 << 14).to_le_bytes();
        let lossless = [&[0x2f][..], &packed].concat();
        let still = [0, 0, 0, 0, 22, 0, 0, 18, 0, 0];
        let animated = [2, 0, 0, 0, 22, 0, 0, 18, 0, 0];
        for (kind, data, animated) in [
            (b"VP8 ", lossy.as_slice(), false),
            (b"VP8L", lossless.as_slice(), false),
            (b"VP8X", &still, false),
            (b"VP8X", &animated, true),
        ] {
            let padding = data.len() % 2;
            let mut bytes = b"RIFF".to_vec();
            bytes.extend((12 + data.len() as u32 + padding as u32).to_le_bytes());
            bytes.extend(b"WEBP");
            bytes.extend(kind);
            bytes.extend((data.len() as u32).to_le_bytes());
            bytes.extend(data);
            bytes.resize(bytes.len() + padding, 0);
            assert_eq!(describe(&bytes, Format::Webp), (Some([23, 19]), animated));
            for len in 0..bytes.len() {
                assert_eq!(
                    describe(&bytes[..len], Format::Webp),
                    (None, false),
                    "cut at {len}"
                );
            }
            bytes[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
            assert_eq!(describe(&bytes, Format::Webp), (None, false));
        }
    }

    #[test]
    fn named_image_jpeg_reads_large_dimensions_only_from_a_complete_frame_header() {
        let mut jpeg =
            b"\xff\xd8\xff\xe0\0\x04JF\xff\xc0\0\x0b\x08\xea\x60\xea\x60\x01\x01\x11\0".to_vec();
        let format = Format::Raster(raster::Format::Jpeg);
        assert_eq!(describe(&jpeg, format), (Some([60_000, 60_000]), false));
        for len in 0..jpeg.len() {
            assert_eq!(
                describe(&jpeg[..len], format),
                (None, false),
                "cut at {len}"
            );
        }
        jpeg[4..6].copy_from_slice(&0xffffu16.to_be_bytes());
        assert_eq!(describe(&jpeg, format), (None, false));
    }

    #[test]
    fn named_image_png_reads_animation_only_from_a_complete_control_chunk() {
        let mut bytes =
            b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x04\0\0\0\x03\x08\x02\0\0\0".to_vec();
        bytes.extend([0; 4]); // The metadata reader skips CRCs.
        bytes.extend(b"\0\0\0\x08acTL\0\0\0\x02\0\0\0\0\0\0\0\0");
        let format = Format::Raster(raster::Format::Png);
        assert_eq!(describe(&bytes, format), (Some([4, 3]), true));
        for len in 0..bytes.len() {
            assert_eq!(
                describe(&bytes[..len], format),
                ((len >= 33).then_some([4, 3]), false),
                "cut at {len}"
            );
        }
        bytes[33..37].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(describe(&bytes, format), (Some([4, 3]), false));
    }

    #[test]
    fn named_image_metadata_bounds_the_walk_and_read_ahead() {
        struct BoundaryReader;

        impl Read for BoundaryReader {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                assert_eq!(bytes.len(), 4, "read ahead past the metadata limit");
                bytes.copy_from_slice(b"last");
                Ok(4)
            }
        }

        impl Seek for BoundaryReader {
            fn seek(&mut self, at: SeekFrom) -> std::io::Result<u64> {
                assert_eq!(at, SeekFrom::Start(HEADER_SCAN_BYTES - 4));
                Ok(HEADER_SCAN_BYTES - 4)
            }
        }

        let mut header = Header::new(BoundaryReader, HEADER_SCAN_BYTES + 4);
        header.skip(HEADER_SCAN_BYTES - 4).unwrap();
        assert_eq!(header.take::<4>(), Some(*b"last"));
        assert_eq!(header.take::<1>(), None);
        assert_eq!(header.skip(1), None);
    }

    #[test]
    fn named_image_gif_counts_frames_without_decoding_their_data() {
        let mut bytes = b"GIF89a\x04\0\x03\0\0\0\0".to_vec();
        // The comment includes a false image separator.
        bytes.extend(b"\x21\xfe\x01\x2c\0");
        let frame = b"\x2c\0\0\0\0\x04\0\x03\0\0\x02";
        bytes.extend(frame);
        bytes.extend(b"\x01\xff\0"); // Deliberately invalid LZW payload.
        let single = bytes.len();
        bytes.extend(frame);
        let format = Format::Raster(raster::Format::Gif);
        assert_eq!(describe(&bytes, format), (Some([4, 3]), true));
        for len in 0..bytes.len() {
            assert_eq!(
                describe(&bytes[..len], format),
                ((len >= 13).then_some([4, 3]), false),
                "cut at {len}"
            );
        }
        bytes.truncate(single);
        bytes.push(0x3b);
        assert_eq!(describe(&bytes, format), (Some([4, 3]), false));
    }

    #[test]
    fn named_image_avif_checks_box_sizes_and_keeps_dimensions_optional() {
        let mut bytes = avif_fixture(Some(7), Some(&[1]), &[[23, 19]]);
        assert_eq!(describe(&bytes, Format::Avif), (Some([23, 19]), false));
        for len in 0..bytes.len() {
            assert_eq!(
                describe(&bytes[..len], Format::Avif),
                (None, false),
                "cut at {len}"
            );
        }
        bytes[20..24].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(describe(&bytes, Format::Avif), (None, false));
    }

    #[test]
    fn named_image_avif_keeps_agreeing_dimensions() {
        let bytes = avif_fixture(
            Some(7),
            Some(&[1, 2]),
            &[[10_000, 10_000], [10_000, 10_000]],
        );
        assert_eq!(
            describe(&bytes, Format::Avif),
            (Some([10_000, 10_000]), false)
        );
        let bytes = avif_fixture(Some(7), Some(&[1, 2]), &[[10_000, 10_000], [10_000, 9_999]]);
        assert_eq!(describe(&bytes, Format::Avif), (None, false));
    }

    #[test]
    fn named_image_avif_requires_a_primary_item_and_valid_associations() {
        let properties = [[8, 6], [640, 480]];
        for (primary, associations) in [
            (None, Some(&[2][..])),
            (Some(9), Some(&[2][..])),
            (Some(7), None),
            (Some(7), Some(&[2, 3][..])),
        ] {
            let bytes = avif_fixture(primary, associations, &properties);
            assert_eq!(describe(&bytes, Format::Avif), (None, false));
        }
        let bytes = avif_fixture(Some(7), Some(&[0, 0x82]), &properties);
        assert_eq!(describe(&bytes, Format::Avif), (Some([640, 480]), false));
    }

    #[test]
    fn named_image_avif_reads_wide_primary_ids_and_property_indices() {
        let bytes = [
            b"\0\0\0\x14ftypavif\0\0\0\0avif".as_slice(),
            b"\0\0\0\x57meta\0\0\0\0",
            b"\0\0\0\x10pitm\x01\0\0\0\0\x01\0\x01",
            b"\0\0\0\x3biprp\0\0\0\x1cipco\0\0\0\x14ispe\0\0\0\0\0\0\0\x17\0\0\0\x13",
            b"\0\0\0\x17ipma\x01\0\0\x01\0\0\0\x01\0\x01\0\x01\x01\x80\x01",
        ]
        .concat();
        assert_eq!(describe(&bytes, Format::Avif), (Some([23, 19]), false));
    }

    fn avif_fixture(
        primary: Option<u16>,
        associations: Option<&[u8]>,
        properties: &[[u32; 2]],
    ) -> Vec<u8> {
        fn iso_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
            [&((8 + body.len()) as u32).to_be_bytes()[..], kind, body].concat()
        }
        let mut bytes = iso_box(b"ftyp", b"avif\0\0\0\0avif");
        let mut ipco = Vec::new();
        for &[width, height] in properties {
            ipco.extend(iso_box(
                b"ispe",
                &[&[0; 4][..], &width.to_be_bytes(), &height.to_be_bytes()].concat(),
            ));
        }
        let mut iprp = iso_box(b"ipco", &ipco);
        if let Some(associations) = associations {
            let mut ipma = b"\0\0\0\0\0\0\0\x01\0\x07".to_vec();
            ipma.push(associations.len() as u8);
            ipma.extend(associations);
            iprp.extend(iso_box(b"ipma", &ipma));
        }
        let mut meta = vec![0; 4];
        if let Some(primary) = primary {
            meta.extend(iso_box(
                b"pitm",
                &[&[0; 4][..], &primary.to_be_bytes()].concat(),
            ));
        }
        meta.extend(iso_box(b"iprp", &iprp));
        bytes.extend(iso_box(b"meta", &meta));
        bytes
    }
}
