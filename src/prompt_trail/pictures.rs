//! Picture copies from inline image blocks in the opening prompt.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::Value;
use zune_jpeg::zune_core::{bytestream::ZCursor, options::DecoderOptions};

use crate::api::schema::{PromptTrailAgent, TrailPicture, TrailPictureMediaType};
use crate::picture_resize::area_average;

const MAX_PICTURES: usize = 2;
const MAX_SOURCE_BYTES: usize = 20_000_000;
const MAX_SOURCE_PIXELS: u64 = 64_000_000;
const MAX_EDGE: u32 = 768;
const MAX_COPY_CHARS: usize = 400_000;
const JPEG_QUALITIES: [u8; 6] = [85, 75, 65, 55, 45, 35];

#[derive(Default)]
pub(crate) struct OpeningPictures {
    entries: Vec<String>,
}

impl OpeningPictures {
    pub(super) fn start(&mut self, agent: PromptTrailAgent, line: &mut Value) {
        match agent {
            PromptTrailAgent::Claude => self.start_claude(line),
            PromptTrailAgent::Codex => self.start_inline(
                line.pointer_mut("/payload/content"),
                "input_image",
                codex_inline,
            ),
            PromptTrailAgent::Pi => {
                self.start_inline(line.pointer_mut("/message/content"), "image", pi_inline)
            }
            PromptTrailAgent::Agy => {
                // The transcript's media entries hold paths instead of inline picture data.
            }
        }
    }

    fn start_inline(
        &mut self,
        content: Option<&mut Value>,
        kind: &str,
        extract: fn(&mut Value) -> Option<String>,
    ) {
        if let Some(blocks) = content.and_then(Value::as_array_mut) {
            self.entries.extend(
                blocks
                    .iter_mut()
                    .filter(|block| super::block_kind(block) == Some(kind))
                    .take(MAX_PICTURES)
                    .filter_map(extract)
                    .filter(|data| data.len() <= MAX_SOURCE_BYTES.div_ceil(3) * 4),
            );
        }
    }

    fn start_claude(&mut self, line: &mut Value) {
        let content = match super::block_kind(line) {
            Some("user") => line.pointer_mut("/message/content"),
            Some("attachment") => line.pointer_mut("/attachment/prompt"),
            _ => None,
        };
        if let Some(blocks) = content.and_then(Value::as_array_mut) {
            self.entries.extend(
                blocks
                    .iter_mut()
                    .filter(|block| super::block_kind(block) == Some("image"))
                    .take(MAX_PICTURES)
                    .filter_map(claude_inline),
            );
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn copies(self) -> impl Iterator<Item = TrailPicture> {
        self.entries.into_iter().filter_map(|data| {
            // Keep a decoder panic confined to the picture it was copying.
            std::panic::catch_unwind(move || make_copy(&STANDARD.decode(data).ok()?))
                .ok()
                .flatten()
        })
    }
}

fn claude_inline(block: &mut Value) -> Option<String> {
    let source = block.get_mut("source")?;
    if super::block_kind(source) != Some("base64") {
        return None;
    }
    match source.get_mut("data")?.take() {
        Value::String(data) if data.len() <= MAX_SOURCE_BYTES.div_ceil(3) * 4 => Some(data),
        _ => None,
    }
}

fn codex_inline(block: &mut Value) -> Option<String> {
    let Value::String(mut url) = block.get_mut("image_url")?.take() else {
        return None;
    };
    let (header, _) = url.split_once(',')?;
    header.strip_prefix("data:")?.strip_suffix(";base64")?;
    url.replace_range(..=header.len(), "");
    Some(url)
}

fn pi_inline(block: &mut Value) -> Option<String> {
    match block.get_mut("data")?.take() {
        Value::String(data) => Some(data),
        _ => None,
    }
}

struct Pixels {
    size: [u32; 2],
    channels: usize,
    bytes: Vec<u8>,
    orientation: u16,
}

fn allowed_size([width, height]: [u32; 2]) -> bool {
    let pixels = u64::from(width) * u64::from(height);
    (1..=MAX_SOURCE_PIXELS).contains(&pixels)
}

fn decode_png(bytes: &[u8]) -> Option<Pixels> {
    let mut decoder = png::Decoder::new(bytes);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_ignore_text_chunk(true);
    let (width, height) = decoder.read_header_info().ok()?.size();
    if !allowed_size([width, height]) {
        return None;
    }
    let mut reader = decoder.read_info().ok()?;
    // Frame control can override the decoded dimensions even without animation.
    let info = reader.info();
    if info.animation_control.is_some() || info.frame_control.is_some() {
        return None;
    }
    #[cfg(test)]
    PIXEL_DECODES.with(|count| count.set(count.get() + 1));
    let mut bytes = vec![0; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut bytes).ok()?;
    if (frame.width, frame.height) != (width, height) {
        return None;
    }
    Some(Pixels {
        size: [width, height],
        channels: frame.color_type.samples(),
        bytes,
        orientation: 1,
    })
}

fn decode_jpeg(bytes: &[u8]) -> Option<Pixels> {
    let options = DecoderOptions::new_safe()
        .set_max_width(u16::MAX.into())
        .set_max_height(u16::MAX.into())
        .set_strict_mode(true);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    let size = [u32::from(info.width), u32::from(info.height)];
    if !allowed_size(size) {
        return None;
    }
    // The decoder can return incorrect colours for separate sequential scans.
    if !info.sof.is_progressive() && first_scan_components(bytes)? < info.components {
        return None;
    }
    let orientation = decoder
        .exif()
        .and_then(|data| exif_orientation(data))
        .unwrap_or(1);
    #[cfg(test)]
    PIXEL_DECODES.with(|count| count.set(count.get() + 1));
    let channels = decoder.output_colorspace()?.num_components();
    let bytes = decoder.decode().ok()?;
    Some(Pixels {
        size,
        channels,
        bytes,
        orientation,
    })
}

pub(crate) fn first_scan_components(bytes: &[u8]) -> Option<u8> {
    let mut remaining = bytes.strip_prefix(b"\xff\xd8")?;
    loop {
        let markers = remaining.strip_prefix(b"\xff")?;
        let code = markers.iter().position(|byte| *byte != 0xff)?;
        let (&marker, tail) = markers[code..].split_first()?;
        match marker {
            0x01 => {
                remaining = tail;
                continue;
            }
            0x00 | 0xd0..=0xd9 => return None,
            _ => {}
        }
        let len = u16::from_be_bytes(tail.get(..2)?.try_into().ok()?) as usize;
        let (segment, rest) = tail.split_at_checked(len)?;
        if len < 2 {
            return None;
        }
        if marker == 0xda {
            return segment.get(2).copied();
        }
        remaining = rest;
    }
}

/// Orientation is a single SHORT stored inline in the first TIFF directory.
fn exif_orientation(data: &[u8]) -> Option<u16> {
    let little = match data.get(..4)? {
        b"II\x2a\x00" => true,
        b"MM\x00\x2a" => false,
        _ => return None,
    };
    let short = if little {
        u16::from_le_bytes
    } else {
        u16::from_be_bytes
    };
    let long = if little {
        u32::from_le_bytes
    } else {
        u32::from_be_bytes
    };
    let offset = long(data.get(4..8)?.try_into().ok()?) as usize;
    if offset < 8 {
        return None;
    }
    let directory = data.get(offset..)?;
    let count = short(directory.get(..2)?.try_into().ok()?) as usize;
    let entries_end = 2 + count * 12;
    directory.get(entries_end..entries_end + 4)?;
    for entry in directory[2..entries_end].chunks_exact(12) {
        if short(entry[..2].try_into().ok()?) != 0x0112 {
            continue;
        }
        if short(entry[2..4].try_into().ok()?) != 3 || long(entry[4..8].try_into().ok()?) != 1 {
            return None;
        }
        let value = short(entry[8..10].try_into().ok()?);
        return (1..=8).contains(&value).then_some(value);
    }
    None
}

fn make_copy(bytes: &[u8]) -> Option<TrailPicture> {
    if bytes.len() > MAX_SOURCE_BYTES {
        return None;
    }
    let source = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        decode_png(bytes)?
    } else if bytes.starts_with(b"\xff\xd8") {
        decode_jpeg(bytes)?
    } else {
        return None;
    };
    let long = source.size[0].max(source.size[1]);
    let size = if long <= MAX_EDGE {
        source.size
    } else {
        source.size.map(|edge| {
            ((u64::from(edge) * u64::from(MAX_EDGE) + u64::from(long / 2)) / u64::from(long)).max(1)
                as u32
        })
    };
    let has_alpha = matches!(source.channels, 2 | 4);
    let resized = if size == source.size {
        source.bytes
    } else {
        area_average(
            &source.bytes,
            source.size,
            size,
            source.channels,
            !has_alpha,
        )
    };
    let data = if has_alpha {
        flatten_white(&resized, source.channels)
    } else {
        resized
    };
    let color = if source.channels <= 2 {
        jpeg_encoder::ColorType::Luma
    } else {
        jpeg_encoder::ColorType::Rgb
    };
    let ([width, height], data) = orient_copy(size, data, source.channels, source.orientation);
    let mut encoded = Vec::new();
    for quality in JPEG_QUALITIES {
        encoded.clear();
        jpeg_encoder::Encoder::new(&mut encoded, quality)
            .encode(&data, width as u16, height as u16, color)
            .ok()?;
        if encoded.len() <= MAX_COPY_CHARS / 4 * 3 {
            return Some(TrailPicture {
                media_type: TrailPictureMediaType::Jpeg,
                data: STANDARD.encode(encoded),
                width,
                height,
            });
        }
    }
    None
}

fn orient_copy(
    [width, height]: [u32; 2],
    data: Vec<u8>,
    channels: usize,
    orientation: u16,
) -> ([u32; 2], Vec<u8>) {
    if orientation == 1 {
        return ([width, height], data);
    }
    let size = if orientation >= 5 {
        [height, width]
    } else {
        [width, height]
    };
    let [out_w, out_h] = size;
    let mut oriented = Vec::with_capacity(data.len());
    for y in 0..out_h {
        for x in 0..out_w {
            let (src_x, src_y) = match orientation {
                2 => (width - 1 - x, y),
                3 => (width - 1 - x, height - 1 - y),
                4 => (x, height - 1 - y),
                5 => (y, x),
                6 => (y, height - 1 - x),
                7 => (width - 1 - y, height - 1 - x),
                8 => (width - 1 - y, x),
                _ => (x, y),
            };
            let start = (src_y * width + src_x) as usize * channels;
            oriented.extend_from_slice(&data[start..start + channels]);
        }
    }
    (size, oriented)
}

fn flatten_white(bytes: &[u8], channels: usize) -> Vec<u8> {
    let mut flattened = Vec::with_capacity(bytes.len() / channels * (channels - 1));
    for pixel in bytes.chunks_exact(channels) {
        let alpha = u16::from(pixel[channels - 1]);
        flattened.extend(pixel[..channels - 1].iter().map(|&channel| {
            ((u16::from(channel) * alpha + 255 * (255 - alpha) + 127) / 255) as u8
        }));
    }
    flattened
}

#[cfg(test)]
thread_local! {
    pub(super) static PIXEL_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
