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
