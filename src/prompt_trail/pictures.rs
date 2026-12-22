//! Picture copies from the opening prompt.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::Value;
use zune_jpeg::zune_core::{bytestream::ZCursor, options::DecoderOptions};

use crate::api::schema::{PromptTrailAgent, TrailPicture, TrailPictureMediaType};
use crate::picture_resize::{area_average, ExifOrientation};
use crate::platform::named_file;

const MAX_PICTURES: usize = 2;
const MAX_SOURCE_BYTES: usize = 20_000_000;
const MAX_SOURCE_PIXELS: u64 = 64_000_000;
const MAX_EDGE: u32 = 768;
const MAX_COPY_CHARS: usize = 400_000;
const JPEG_QUALITIES: [u8; 6] = [85, 75, 65, 55, 45, 35];

#[derive(Default)]
pub(crate) struct OpeningPictures {
    entries: Vec<PictureSource>,
}

enum PictureSource {
    Inline(String),
    Upload(PathBuf),
}

impl OpeningPictures {
    pub(super) fn start(&mut self, agent: PromptTrailAgent, path: &Path, line: &mut Value) {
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
            PromptTrailAgent::Agy => self.start_agy(path, line),
        }
    }

    fn start_agy(&mut self, record: &Path, line: &Value) {
        let Some(directory) = super::agy_upload_dir(record) else {
            return;
        };
        let prefix = directory.to_str();
        self.entries
            .extend(agy_picture_uris(line).take(MAX_PICTURES).filter_map(|uri| {
                // An absolute reference must start in this conversation's upload directory.
                let name = prefix
                    .and_then(|prefix| uri.strip_prefix(prefix))
                    .and_then(|suffix| suffix.strip_prefix(std::path::MAIN_SEPARATOR))
                    .unwrap_or(uri);
                if matches!(name, "" | "." | "..") || name.contains(['/', '\\', ':', '\0']) {
                    return None;
                }
                Some(PictureSource::Upload(directory.join(name)))
            }));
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
                    .filter(|data| data.len() <= MAX_SOURCE_BYTES.div_ceil(3) * 4)
                    .map(PictureSource::Inline),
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
                    .filter_map(claude_inline)
                    .map(PictureSource::Inline),
            );
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn copies(self) -> impl Iterator<Item = TrailPicture> {
        self.entries.into_iter().filter_map(|source| {
            // Keep a decoder panic confined to the picture it was copying.
            std::panic::catch_unwind(move || {
                let bytes = match source {
                    PictureSource::Inline(data) => STANDARD.decode(data).ok()?,
                    PictureSource::Upload(path) => read_upload(&path)?,
                };
                make_copy(&bytes)
            })
            .ok()
            .flatten()
        })
    }
}

pub(super) fn agy_picture_uris(line: &Value) -> impl Iterator<Item = &str> {
    line["media"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| {
            entry["mime_type"].as_str().is_none_or(|mime| {
                mime.split_once('/')
                    .is_some_and(|(kind, _)| kind.eq_ignore_ascii_case("image"))
            })
        })
        .filter_map(|entry| entry["uri"].as_str().filter(|uri| !uri.is_empty()))
}

fn read_upload(path: &Path) -> Option<Vec<u8>> {
    let max_bytes = MAX_SOURCE_BYTES as u64;
    if named_file::inspect(path).ok()?.size > max_bytes {
        return None;
    }
    let file = named_file::open_read(path).ok()?;
    if named_file::descriptor_facts(&file).ok()?.size > max_bytes {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes).ok()?;
    Some(bytes)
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
    orientation: ExifOrientation,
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
        orientation: ExifOrientation::default(),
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
        .and_then(|data| ExifOrientation::from_tiff(data))
        .unwrap_or_default();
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
    let ([width, height], data) = source.orientation.apply(size, data, source.channels);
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
