use std::borrow::Cow;
use std::io::{Read, Seek};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::api::schema::PaneFileImage;
use crate::ghostty::{KittyImageFormat, KittyPicturePixels};
use crate::picture_resize::{encode_picture, width_bucket, ENCODE_JOBS};
use zune_jpeg::zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};

use super::{text, Failure};

pub(super) const MAX_PIXELS: u64 = 64_000_000;
const MAX_WORKING_BYTES: u64 = 512 * 1024 * 1024;
const PNG_SCRATCH: u64 = 64 * 1024 * 1024;
const ENCODE_SCRATCH: u64 = 64 * 1024 * 1024;
static PANIC_LOGGED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
pub(super) enum Format {
    Png,
    Jpeg,
    Gif,
}

impl Format {
    pub(super) fn sniff(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if bytes.starts_with(b"\xff\xd8\xff") {
            Some(Self::Jpeg)
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some(Self::Gif)
        } else {
            None
        }
    }

    pub(super) fn media_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
        }
    }

    /// Check the fixed header without asking the image decoder to open it.
    pub(super) fn has_header(self, bytes: &[u8], file_size: u64) -> bool {
        match self {
            Self::Png => {
                bytes.get(8..16) == Some(b"\0\0\0\x0dIHDR")
                    && bytes.get(16..33).is_some_and(|header| {
                        header[..4] != [0; 4]
                            && header[4..8] != [0; 4]
                            && matches!(
                                (header[8], header[9]),
                                (1 | 2 | 4 | 8 | 16, 0) | (8 | 16, 2 | 4 | 6) | (1 | 2 | 4 | 8, 3)
                            )
                            && header[10] == 0
                            && header[11] == 0
                            && header[12] <= 1
                    })
            }
            Self::Gif => bytes.get(6..13).is_some_and(|screen| {
                let palette_bytes = if screen[4] & 0x80 != 0 {
                    3_u64 << ((screen[4] & 7) + 1)
                } else {
                    0
                };
                screen[..2] != [0; 2] && screen[2..4] != [0; 2] && 13 + palette_bytes <= file_size
            }),
            Self::Jpeg => {
                let Some(marker_offset) = bytes[2..]
                    .iter()
                    .position(|&byte| byte != 0xff)
                    .map(|offset| offset + 2)
                else {
                    return false;
                };
                let marker = bytes[marker_offset];
                (0xc0..=0xfe).contains(&marker)
                    && !(0xd0..=0xd9).contains(&marker)
                    && bytes
                        .get(marker_offset + 1..marker_offset + 3)
                        .is_some_and(|length| {
                            let length = u64::from(u16::from_be_bytes([length[0], length[1]]));
                            length >= 2 && marker_offset as u64 + 1 + length <= file_size
                        })
            }
        }
    }
}

pub(super) fn preview(
    mut file: impl Read + Seek + Send + 'static,
    size: u64,
    max_source_bytes: u64,
    format: Format,
    width: u32,
    budget: usize,
) -> Result<Option<PaneFileImage>, Failure> {
    if size > max_source_bytes {
        return Ok(None);
    }
    // Hold a Picture worker slot through both decoding and encoding. The
    // connection keeps its file-read slot until this worker returns.
    let permit = ENCODE_JOBS.try_acquire().map_err(|_| Failure::Busy)?;
    let worker = crate::thread_spawn::spawn_named("herdr-file-picture", move || {
        let _permit = permit;
        let bytes = text::read_at(&mut file, 0, usize::try_from(size).ok()?).ok()?;
        let pixels = match format {
            Format::Png => png_pixels(&bytes),
            Format::Jpeg => jpeg_pixels(&bytes),
            Format::Gif => gif_pixels(&bytes),
        }?;
        let source_px = pixels.image_px;
        drop(bytes);
        let picture = encode_picture(pixels, width_bucket(width), budget).ok()?;
        Some(PaneFileImage {
            media_type: picture.media_type,
            px: picture.px,
            source_px,
            data_b64: picture.data_b64,
        })
    })
    .map_err(|_| Failure::Refused)?;
    match worker.join() {
        Ok(image) => Ok(image),
        Err(_) => {
            if !PANIC_LOGGED.swap(true, Ordering::Relaxed) {
                tracing::warn!("named file image decoder or encoder panicked");
            }
            Ok(None)
        }
    }
}

fn decode_checked<T>(
    size: [u32; 2],
    working_bytes: u64,
    decode: impl FnOnce() -> Option<T>,
) -> Option<T> {
    let pixels = u64::from(size[0]) * u64::from(size[1]);
    if !(1..=MAX_PIXELS).contains(&pixels) || working_bytes > MAX_WORKING_BYTES {
        return None;
    }
    decode()
}

fn pixels([w, h]: [u32; 2]) -> u64 {
    u64::from(w) * u64::from(h)
}

fn frame(size: [u32; 2], channels: usize, data: Vec<u8>) -> KittyPicturePixels<'static> {
    KittyPicturePixels {
        image_px: size,
        format: if channels == 4 {
            KittyImageFormat::Rgba
        } else {
            KittyImageFormat::Rgb
        },
        data: Cow::Owned(data),
    }
}

fn png_pixels(bytes: &[u8]) -> Option<KittyPicturePixels<'static>> {
    let mut decoder = png::Decoder::new(bytes);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_limits(png::Limits {
        bytes: PNG_SCRATCH as usize,
    });
    let (w, h) = decoder.read_header_info().ok()?.size();
    let size = [w, h];
    decode_checked(
        size,
        pixels(size)
            .saturating_mul(4)
            .saturating_add(PNG_SCRATCH + ENCODE_SCRATCH + bytes.len() as u64),
        || {
            let mut reader = decoder.read_info().ok()?;
            if reader.info().animation_control.is_some() && reader.info().frame_control.is_none() {
                // The default image is a poster, outside the animation.
                reader.next_frame_info().ok()?;
            }
            if let Some(control) = reader.info().frame_control {
                if [control.width, control.height] != size
                    || control.x_offset != 0
                    || control.y_offset != 0
                {
                    return png_subframe(reader, size, control, bytes.len());
                }
            }
            let input_channels = reader.output_color_type().0.samples();
            let channels = if input_channels.is_multiple_of(2) {
                4
            } else {
                3
            };
            let count = usize::try_from(pixels(size)).ok()?;
            let mut data = vec![0; count.checked_mul(channels)?];
            let output = reader.next_frame(&mut data).ok()?;
            if [output.width, output.height] != size
                || output.buffer_size() != count.checked_mul(input_channels)?
            {
                return None;
            }
            if input_channels <= 2 {
                // Expand grayscale in the same allocation, from the end.
                for index in (0..count).rev() {
                    let gray = data[index * input_channels];
                    let alpha = if input_channels == 2 {
                        data[index * 2 + 1]
                    } else {
                        255
                    };
                    let start = index * channels;
                    data[start..start + 3].fill(gray);
                    if channels == 4 {
                        data[start + 3] = alpha;
                    }
                }
            }
            Some(frame(size, channels, data))
        },
    )
}

fn png_subframe(
    mut reader: png::Reader<impl Read>,
    canvas: [u32; 2],
    control: png::FrameControl,
    input_bytes: usize,
) -> Option<KittyPicturePixels<'static>> {
    let [w, h] = canvas;
    if control.width == 0
        || control.height == 0
        || control.x_offset.checked_add(control.width)? > w
        || control.y_offset.checked_add(control.height)? > h
    {
        return None;
    }
    let working = pixels(canvas) * 8 + PNG_SCRATCH + ENCODE_SCRATCH + input_bytes as u64;
    decode_checked(canvas, working, || {
        let interlaced = reader.info().interlaced;
        let mut raw = vec![0; reader.output_buffer_size()];
        let out = reader.next_frame(&mut raw).ok()?;
        if out.width != control.width || out.height != control.height {
            return None;
        }
        let channels = out.color_type.samples();
        let stride = if interlaced {
            w as usize * channels
        } else {
            out.line_size
        };
        let mut rgba = vec![0; pixels(canvas) as usize * 4];
        for row in 0..out.height as usize {
            let start =
                ((row + control.y_offset as usize) * w as usize + control.x_offset as usize) * 4;
            let end = start + out.width as usize * 4;
            let input = raw.get(row * stride..row * stride + out.line_size)?;
            for (source, target) in input
                .chunks_exact(channels)
                .zip(rgba[start..end].chunks_exact_mut(4))
            {
                let pixel = match source {
                    [gray] => [*gray, *gray, *gray, 255],
                    [gray, a] => [*gray, *gray, *gray, *a],
                    [r, g, b] => [*r, *g, *b, 255],
                    [r, g, b, a] => [*r, *g, *b, *a],
                    _ => return None,
                };
                target.copy_from_slice(&pixel);
            }
        }
        Some(frame(canvas, 4, rgba))
    })
}

fn jpeg_pixels(bytes: &[u8]) -> Option<KittyPicturePixels<'static>> {
    let options = DecoderOptions::new_safe()
        .set_max_width(u16::MAX.into())
        .set_max_height(u16::MAX.into())
        .set_strict_mode(true)
        .jpeg_set_out_colorspace(ColorSpace::RGB)
        .jpeg_set_max_scans(64);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    let size = [u32::from(info.width), u32::from(info.height)];
    // Progressive scans can keep up to four coefficient planes, plus output.
    // Account for padded MCUs even on very tall or very narrow files.
    let padded = size.map(|edge| edge.div_ceil(32) * 32);
    let surfaces = if info.sof.is_progressive() { 12 } else { 4 };
    let decoding = pixels(padded) * surfaces + ENCODE_SCRATCH + 2 * bytes.len() as u64;
    // Orient after releasing the decoder. That phase can hold two RGB buffers.
    let orienting = pixels(size) * 6 + bytes.len() as u64;
    let working = decoding.max(orienting);
    decode_checked(size, working, || {
        if !info.sof.is_progressive()
            && crate::prompt_trail::first_scan_components(bytes)? < info.components
        {
            return None;
        }
        let data = decoder.decode().ok()?;
        if data.len() as u64 != pixels(size) * 3 {
            return None;
        }
        drop(decoder);
        let (size, data) = super::image::jpeg_orientation(bytes).apply(size, data, 3);
        Some(frame(size, 3, data))
    })
}

fn gif_pixels(bytes: &[u8]) -> Option<KittyPicturePixels<'static>> {
    let size = [
        u32::from(u16::from_le_bytes(bytes.get(6..8)?.try_into().ok()?)),
        u32::from(u16::from_le_bytes(bytes.get(8..10)?.try_into().ok()?)),
    ];
    decode_checked(
        size,
        pixels(size) * 8 + ENCODE_SCRATCH + bytes.len() as u64,
        || {
            let mut options = gif::DecodeOptions::new();
            options.set_color_output(gif::ColorOutput::RGBA);
            options.set_memory_limit(gif::MemoryLimit::Bytes(NonZeroU64::new(MAX_PIXELS * 4)?));
            options.check_frame_consistency(true);
            let mut decoder = options.read_info(bytes).ok()?;
            if [u32::from(decoder.width()), u32::from(decoder.height())] != size {
                return None;
            }
            let first = decoder.read_next_frame().ok()??;
            let [width, height] = size.map(|edge| edge as usize);
            let [left, top, frame_width, frame_height] =
                [first.left, first.top, first.width, first.height].map(usize::from);
            if left + frame_width > width
                || top + frame_height > height
                || frame_width == 0
                || frame_height == 0
                || first.buffer.len() != frame_width * frame_height * 4
            {
                return None;
            }
            let mut data = vec![0; width * height * 4];
            for (row, source) in first.buffer.chunks_exact(frame_width * 4).enumerate() {
                let offset = ((top + row) * width + left) * 4;
                data[offset..offset + source.len()].copy_from_slice(source);
            }
            Some(frame(size, 4, data))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_raster_pixel_limit_stops_before_decoder_invocation() {
        assert_eq!(
            decode_checked([8000, 8000], MAX_PIXELS * 4, || Some(1)),
            Some(1)
        );
        assert_eq!(
            decode_checked([8001, 8000], 8001 * 8000 * 4, || Some(1)),
            None
        );
        assert_eq!(
            decode_checked([1, 1], MAX_WORKING_BYTES + 1, || Some(1)),
            None
        );
    }
}
