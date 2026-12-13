use crate::platform::named_file;

use super::OpenedFile;

const MAX_ID3_SKIP: u64 = 64 * 1024;
const MAX_FRAME_HEADER: usize = 15;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Mpeg {
        version: u8,
        layer: u8,
        sample_rate: u32,
    },
    Adts {
        profile: u8,
        sample_rate_index: u8,
        channel_configuration: u8,
    },
}

struct Frame {
    format: Format,
    length: Option<u64>,
}

pub(super) fn media_type(prefix: &[u8], opened: &OpenedFile) -> Option<&'static str> {
    let offset = if prefix.starts_with(b"ID3") {
        let end = id3_tag_end(prefix)?;
        if end > opened.facts.size {
            return None;
        }
        // Bound how far a preview skips tag data. An in-bounds tag beyond
        // this limit still identifies the file as MPEG audio.
        if end > MAX_ID3_SKIP {
            return Some("audio/mpeg");
        }
        end
    } else if prefix.first() == Some(&0xff) {
        0
    } else {
        return None;
    };
    let first = frame_at(prefix, opened, offset)?;
    let second = frame_at(prefix, opened, offset + first.length?)?;
    (first.format == second.format).then_some(match first.format {
        Format::Mpeg { .. } => "audio/mpeg",
        Format::Adts { .. } => "audio/aac",
    })
}

fn id3_tag_end(bytes: &[u8]) -> Option<u64> {
    let [b'I', b'D', b'3', version @ 0..=254, 0..=254, flags, a @ 0..=127, b @ 0..=127, c @ 0..=127, d @ 0..=127, ..] =
        *bytes
    else {
        return None;
    };
    let size = [a, b, c, d]
        .into_iter()
        .fold(0, |size, byte| (size << 7) | u64::from(byte));
    let footer = if version == 4 && flags & 0x10 != 0 {
        10
    } else {
        0
    };
    Some(10 + size + footer)
}

fn frame_at(prefix: &[u8], opened: &OpenedFile, offset: u64) -> Option<Frame> {
    let length = opened
        .facts
        .size
        .checked_sub(offset)?
        .min(MAX_FRAME_HEADER as u64) as usize;
    if length < 4 {
        return None;
    }
    if let Some(bytes) = usize::try_from(offset)
        .ok()
        .and_then(|start| prefix.get(start..))
        .and_then(|bytes| bytes.get(..length))
    {
        return frame(bytes);
    }
    let mut header = [0; MAX_FRAME_HEADER];
    let bytes = &mut header[..length];
    named_file::read_exact_at(&opened.file, bytes, offset).ok()?;
    frame(bytes)
}

fn frame(bytes: &[u8]) -> Option<Frame> {
    let [0xff, flags, ..] = *bytes else {
        return None;
    };
    if flags & 0xf6 == 0xf0 {
        adts_frame(bytes)
    } else if flags & 0xe0 == 0xe0 {
        mpeg_frame(bytes)
    } else {
        None
    }
}

fn adts_frame(bytes: &[u8]) -> Option<Frame> {
    let [_, flags, profile_rate, layout, length_high, length_low, blocks, ..] = *bytes else {
        return None;
    };
    let sample_rate_index = (profile_rate >> 2) & 0x0f;
    let crc_bytes = if flags & 1 == 0 {
        2 * (usize::from(blocks & 3) + 1)
    } else {
        0
    };
    let header_len = 7 + crc_bytes;
    let length =
        (u64::from(layout & 3) << 11) | (u64::from(length_high) << 3) | u64::from(length_low >> 5);
    if sample_rate_index >= 13 || bytes.len() < header_len || length < header_len as u64 {
        return None;
    }
    Some(Frame {
        format: Format::Adts {
            profile: profile_rate >> 6,
            sample_rate_index,
            channel_configuration: ((profile_rate & 1) << 2) | (layout >> 6),
        },
        length: Some(length),
    })
}

fn mpeg_frame(bytes: &[u8]) -> Option<Frame> {
    const V1_LAYER_I: [u16; 15] = [
        0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
    ];
    const V1_LAYER_II: [u16; 15] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
    ];
    const V1_LAYER_III: [u16; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    const V2_LAYER_I: [u16; 15] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
    ];
    const V2_LAYER_II_III: [u16; 15] =
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];

    let [_, flags, encoding, options, ..] = *bytes else {
        return None;
    };
    if options & 3 == 2 {
        return None;
    }
    // The version and layer values use the MPEG header's two-bit codes.
    let version = (flags >> 3) & 3;
    let layer = (flags >> 1) & 3;
    let divisor = match version {
        3 => 1,
        2 => 2,
        0 => 4,
        _ => return None,
    };
    let sample_rate = *[44_100, 48_000, 32_000].get(usize::from((encoding >> 2) & 3))? / divisor;
    let (bitrates, samples_per_slot, slot_bytes) = match (version, layer) {
        (3, 3) => (&V1_LAYER_I, 12, 4),
        (3, 2) => (&V1_LAYER_II, 144, 1),
        (3, 1) => (&V1_LAYER_III, 144, 1),
        (_, 3) => (&V2_LAYER_I, 12, 4),
        (_, 2) => (&V2_LAYER_II_III, 144, 1),
        (_, 1) => (&V2_LAYER_II_III, 72, 1),
        _ => return None,
    };
    let bitrate = u32::from(*bitrates.get(usize::from(encoding >> 4))?) * 1000;
    let padding = u32::from((encoding >> 1) & 1);
    // A free-format header can confirm the stream parameters, but cannot
    // tell us where to look for the next frame.
    let length = (bitrate != 0).then_some(u64::from(
        (samples_per_slot * bitrate / sample_rate + padding) * slot_bytes,
    ));
    Some(Frame {
        format: Format::Mpeg {
            version,
            layer,
            sample_rate,
        },
        length,
    })
}
