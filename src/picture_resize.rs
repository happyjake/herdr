mod orientation;

use std::{borrow::Cow, io};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use tokio::sync::Semaphore;

use crate::api::schema::PanePictureMediaType;
use crate::ghostty::{KittyImageFormat, KittyPicturePixels};

pub(crate) use orientation::ExifOrientation;

pub(crate) const MAX_ENCODED_BYTES: usize = 768 * 1024;
const MAX_EDGE_PX: u32 = 4096;

pub(crate) static ENCODE_JOBS: Semaphore = Semaphore::const_new(2);

pub(crate) struct EncodedPicture {
    pub(crate) px: [u32; 2],
    pub(crate) media_type: PanePictureMediaType,
    pub(crate) data_b64: String,
}

pub(crate) fn width_bucket(width: u32) -> u32 {
    width.clamp(64, 2048).div_ceil(64) * 64
}

pub(crate) fn encode_picture(
    image: KittyPicturePixels<'_>,
    width_bucket: u32,
    max_encoded_bytes: usize,
) -> io::Result<EncodedPicture> {
    let [width, height] = image.image_px;
    let channels = match image.format {
        KittyImageFormat::Rgb => 3,
        KittyImageFormat::Rgba => 4,
        KittyImageFormat::Png => return Err(io::Error::other("expected decoded Kitty pixels")),
    };
    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(channels));
    if width == 0 || height == 0 || expected_len != Some(image.data.len()) {
        return Err(io::Error::other("invalid Kitty image dimensions"));
    }
    let opaque = channels == 3 || image.data.chunks_exact(4).all(|pixel| pixel[3] == 255);
    let output_width = width_bucket.min(width);
    let output_height = ((u64::from(height) * u64::from(output_width) + u64::from(width) / 2)
        / u64::from(width))
    .max(1) as u32;
    let mut px = [output_width, output_height];
    loop {
        if px[0].max(px[1]) <= MAX_EDGE_PX {
            let data = if px == image.image_px {
                Cow::Borrowed(image.data.as_ref())
            } else {
                Cow::Owned(area_average(
                    &image.data,
                    image.image_px,
                    px,
                    channels,
                    opaque,
                ))
            };
            let mut encoded = Vec::new();
            let media_type = if opaque {
                let color = if channels == 3 {
                    jpeg_encoder::ColorType::Rgb
                } else {
                    jpeg_encoder::ColorType::Rgba
                };
                jpeg_encoder::Encoder::new(&mut encoded, 85)
                    .encode(&data, px[0] as u16, px[1] as u16, color)
                    .map_err(io::Error::other)?;
                PanePictureMediaType::Jpeg
            } else {
                let mut encoder = png::Encoder::new(&mut encoded, px[0], px[1]);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                encoder.set_compression(png::Compression::Fast);
                encoder.write_header()?.write_image_data(&data)?;
                PanePictureMediaType::Png
            };
            if encoded.len() <= max_encoded_bytes {
                return Ok(EncodedPicture {
                    px,
                    media_type,
                    data_b64: STANDARD.encode(encoded),
                });
            }
        }
        if px == [1, 1] {
            return Err(io::Error::other("picture could not fit in the reply limit"));
        }
        px = px.map(|edge| (edge / 2).max(1));
    }
}

/// Integrate the exact source rectangle for each destination pixel.
/// Coordinates are in units of 1/dst_width and 1/dst_height source pixels.
/// Use premultiplied RGB while averaging transparent pixels.
pub(crate) fn area_average(
    data: &[u8],
    src: [u32; 2],
    dst: [u32; 2],
    channels: usize,
    opaque: bool,
) -> Vec<u8> {
    let [src_w, src_h] = src.map(u64::from);
    let [dst_w, dst_h] = dst.map(u64::from);
    let area = src_w * src_h;
    let color_channels = if channels <= 2 { 1 } else { 3 };
    let mut out = Vec::with_capacity((dst_w * dst_h) as usize * channels);
    for dy in 0..dst_h {
        let (top, bottom) = (dy * src_h, (dy + 1) * src_h);
        for dx in 0..dst_w {
            let (left, right) = (dx * src_w, (dx + 1) * src_w);
            let mut rgb = [0; 3];
            let mut alpha = 0;
            for sy in top / dst_h..bottom.div_ceil(dst_h) {
                let h = bottom.min((sy + 1) * dst_h) - top.max(sy * dst_h);
                for sx in left / dst_w..right.div_ceil(dst_w) {
                    let w = right.min((sx + 1) * dst_w) - left.max(sx * dst_w);
                    let index = (sy * src_w + sx) as usize * channels;
                    let pixel = &data[index..index + channels];
                    let weight = w
                        * h
                        * if opaque {
                            1
                        } else {
                            u64::from(pixel[color_channels])
                        };
                    alpha += weight;
                    for (sum, channel) in rgb.iter_mut().zip(&pixel[..color_channels]) {
                        *sum += u64::from(*channel) * weight;
                    }
                }
            }
            let divisor = alpha.max(1);
            out.extend(
                rgb[..color_channels]
                    .iter()
                    .map(|sum| ((sum + divisor / 2) / divisor) as u8),
            );
            if channels != color_channels {
                out.push(if opaque {
                    255
                } else {
                    ((alpha + area / 2) / area) as u8
                });
            }
        }
    }
    out
}
