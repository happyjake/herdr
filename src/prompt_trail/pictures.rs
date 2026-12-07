use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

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
    entries: Vec<PictureSource>,
    claude_parent: Option<String>,
}

#[derive(Default)]
struct PictureSource {
    inline: Option<String>,
    path: Option<PathBuf>,
}

impl OpeningPictures {
    pub(super) fn start(&mut self, agent: PromptTrailAgent, line: &mut Value) {
        match agent {
            PromptTrailAgent::Claude => self.start_claude(line),
            PromptTrailAgent::Codex | PromptTrailAgent::Pi | PromptTrailAgent::Agy => {}
        }
    }

    fn start_claude(&mut self, line: &mut Value) {
        self.claude_parent = claude_id(line);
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
                    .map(|block| PictureSource {
                        inline: claude_inline(block),
                        path: None,
                    }),
            );
        }
    }

    /// Claude records source paths on a metadata user row after the prompt.
    /// Follow its parent chain through intervening attachment rows.
    pub(super) fn follow_record(&mut self, line: &Value) {
        let Some(parent) = self.claude_parent.as_deref() else {
            return;
        };
        if string(line, "parentUuid") != Some(parent) {
            return;
        }
        if super::block_kind(line) == Some("attachment") {
            self.claude_parent = claude_id(line);
            return;
        }
        self.end_opening();
        if let Some(paths) = claude_paths(line) {
            self.entries
                .resize_with(self.entries.len().max(paths.len()), PictureSource::default);
            for (entry, path) in self.entries.iter_mut().zip(paths) {
                entry.path = path.map(Path::to_owned);
            }
        }
    }

    pub(super) fn end_opening(&mut self) {
        self.claude_parent = None;
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn copies(self) -> impl Iterator<Item = TrailPicture> {
        self.entries.into_iter().filter_map(PictureSource::copy)
    }
}

fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}

fn claude_id(line: &Value) -> Option<String> {
    string(line, "uuid")
        .filter(|id| super::safe_file_stem(id))
        .map(str::to_owned)
}

fn claude_inline(block: &mut Value) -> Option<String> {
    let source = block.get_mut("source")?;
    if super::block_kind(source) != Some("base64")
        || !matches!(
            string(source, "media_type"),
            Some("image/png" | "image/jpeg")
        )
    {
        return None;
    }
    match source.get_mut("data")?.take() {
        Value::String(data) if data.len() <= MAX_SOURCE_BYTES.div_ceil(3) * 4 => Some(data),
        _ => None,
    }
}

fn claude_paths(line: &Value) -> Option<Vec<Option<&Path>>> {
    if super::block_kind(line) != Some("user")
        || !super::flag(line, "isMeta")
        || line.pointer("/message/role")?.as_str()? != "user"
    {
        return None;
    }
    line.pointer("/message/content")?
        .as_array()?
        .iter()
        .take(MAX_PICTURES)
        .map(|block| {
            if super::block_kind(block) != Some("text") {
                return None;
            }
            let text = string(block, "text")?.trim();
            let path = Path::new(text.strip_prefix("[Image: source: ")?.strip_suffix(']')?);
            Some(path.is_absolute().then_some(path))
        })
        .collect()
}

impl PictureSource {
    fn copy(self) -> Option<TrailPicture> {
        if let Some(image) = self
            .inline
            .and_then(|data| STANDARD.decode(data).ok())
            .and_then(|bytes| make_copy(&bytes))
        {
            return Some(image);
        }
        make_copy(&read_picture_file(&self.path?)?)
    }
}

fn read_picture_file(path: &Path) -> Option<Vec<u8>> {
    #[cfg(test)]
    FILE_ACCESSES.with(|count| count.set(count.get() + 1));
    let allowed =
        |metadata: fs::Metadata| metadata.is_file() && metadata.len() <= MAX_SOURCE_BYTES as u64;
    if !allowed(fs::metadata(path).ok()?) {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        // A regular file can be replaced with a FIFO between stat and open.
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    if !allowed(file.metadata().ok()?) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_SOURCE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= MAX_SOURCE_BYTES).then_some(bytes)
}

struct Pixels {
    size: [u32; 2],
    channels: usize,
    bytes: Vec<u8>,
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
    // The default image in an APNG can differ from its first animation frame.
    if reader.info().animation_control.is_some() {
        return None;
    }
    #[cfg(test)]
    PIXEL_DECODES.with(|count| count.set(count.get() + 1));
    let mut bytes = vec![0; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut bytes).ok()?;
    Some(Pixels {
        size: [frame.width, frame.height],
        channels: frame.color_type.samples(),
        bytes,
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
    #[cfg(test)]
    PIXEL_DECODES.with(|count| count.set(count.get() + 1));
    let channels = decoder.output_colorspace()?.num_components();
    let bytes = decoder.decode().ok()?;
    Some(Pixels {
        size,
        channels,
        bytes,
    })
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
    let [width, height] = size;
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
    pub(super) static FILE_ACCESSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static PIXEL_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
