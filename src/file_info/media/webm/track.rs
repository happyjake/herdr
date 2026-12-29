//! Track entries and their codec configuration records.

use super::super::{
    clip, codecs, xiph, Codec, Colour, Kind, Outline, Picture, Pixels, Sound, Track,
};
use super::ebml::{Element, Reader};
use super::visibility::VideoCodec;

#[derive(Debug)]
pub(super) struct Entry {
    pub(super) number: Option<u64>,
    pub(super) uid: Option<u64>,
    pub(super) default_ns: Option<u64>,
    pub(super) delay_ns: u64,
    pub(super) visibility: Option<VideoCodec>,
    pub(super) track: Track,
}

pub(super) fn read(
    reader: &mut Reader<'_>,
    element: Element,
    outline: &mut Outline,
) -> Option<Entry> {
    let mut fields = element.children();
    let (mut number, mut uid, mut track_type, mut default_ns) = (None, None, None, None);
    let mut delay_ns = 0;
    let (mut id, mut name, mut language, mut bcp47) = (None, None, None, None);
    let (mut config, mut video, mut audio) = (None, None, None);
    while let Ok(Some(field)) = reader.next(&mut fields) {
        match field.id {
            0xd7 => number = field.uint(reader).filter(|&n| n > 0),
            0x73c5 => uid = field.uint(reader).filter(|&n| n > 0),
            0x83 => track_type = field.uint(reader),
            0x56aa => delay_ns = field.uint(reader).unwrap_or_default(),
            0x23e383 => default_ns = field.uint(reader).filter(|&ns| ns > 0),
            0x86 => id = field.text(reader),
            0x536e => name = field.text(reader),
            0x22b59c => language = field.text(reader),
            0x22b59d => bcp47 = field.text(reader),
            0x63a2 => config = field.private(reader),
            0xe0 => video = Some(field),
            0xe1 => audio = Some(field),
            _ => {}
        }
    }
    let id = id?;
    let kind = match track_type? {
        1 => "picture",
        2 => "sound",
        3 => "complex",
        16 => "logo",
        17 => "subtitles",
        18 => "buttons",
        32 => "control",
        33 => "metadata",
        _ => "data",
    };
    outline.enter("TrackEntry", element.at, element.size());
    outline.fact("Kind", kind);
    outline.fact("Codec", id.as_str());
    if let Some(number) = number {
        outline.fact("Number", number);
    }
    if let Some(uid) = uid {
        outline.fact("UID", uid);
    }
    if let Some(name) = name {
        outline.fact("Name", name);
    }
    if let Some(language) = &language {
        outline.fact("Language", language.as_str());
    }
    if let Some(bcp47) = &bcp47 {
        outline.fact("LanguageBCP47", bcp47.as_str());
    }
    if let Some(ns) = default_ns {
        outline.fact("Default duration (ns)", ns);
    }
    let config = config.as_deref().unwrap_or_default();
    let visibility = if kind == "picture" {
        VideoCodec::new(&id, config)
    } else {
        None
    };
    let (mut codec, codec_sound) = codec(&id, config);
    let kind = match kind {
        "picture" => Kind::Video(video.map_or_else(Picture::default, |video| {
            picture(reader, video, &mut codec, outline)
        })),
        "sound" => Kind::Sound(match audio {
            Some(audio) => sound(reader, audio, codec_sound, outline),
            None => codec_sound,
        }),
        other => Kind::Other(other),
    };
    outline.leave();
    let mut track = Track::new(kind, codec);
    track.language = bcp47
        .or(language)
        .filter(|lang| !lang.eq_ignore_ascii_case("und"))
        .map(|lang| clip(&lang));
    Some(Entry {
        number,
        uid,
        default_ns,
        delay_ns,
        visibility,
        track,
    })
}

fn codec(id: &str, config: &[u8]) -> (Codec, Sound) {
    let (mut codec, sound) = match id {
        "A_OPUS" => {
            let (codec, mut sound) = xiph::opus(config);
            // Opus timestamps and playback samples use a 48 kHz clock,
            // regardless of the encoder's input sampling frequency.
            sound.sample_rate = Some(48_000);
            (codec, sound)
        }
        "A_VORBIS" => xiph::vorbis(vorbis_head(config).unwrap_or_default()),
        "A_FLAC" => {
            let (codec, sound, _) = xiph::flac(flac_head(config).unwrap_or_default());
            (codec, sound)
        }
        _ => {
            let codec = match id {
                "V_VP8" => codecs::vp("VP8", id, config),
                "V_VP9" => vp9(config),
                "V_AV1" => codecs::av1(id, config),
                "V_MPEG4/ISO/AVC" => codecs::avc(id, config),
                "V_MPEGH/ISO/HEVC" => codecs::hevc(id, config),
                "A_AAC" => codecs::aac(id, config),
                extension if extension.starts_with("A_AAC/") => codecs::aac(id, config),
                "V_MPEG1" => Codec::named("MPEG-1 video"),
                "V_MPEG2" => Codec::named("MPEG-2 video"),
                "V_MPEG4/ISO/SP" | "V_MPEG4/ISO/ASP" | "V_MPEG4/ISO/AP" => {
                    Codec::named("MPEG-4 video")
                }
                "V_THEORA" => Codec::named("Theora"),
                "V_MJPEG" => Codec::named("Motion JPEG"),
                "A_PCM/INT/LIT" | "A_PCM/INT/BIG" | "A_PCM/FLOAT/IEEE" => Codec::named("PCM"),
                "A_AC3" => Codec::named("AC-3"),
                "A_EAC3" => Codec::named("E-AC-3"),
                "A_DTS" => Codec::named("DTS"),
                "A_TRUEHD" => Codec::named("TrueHD"),
                "A_ALAC" => Codec::named("ALAC"),
                "A_MPEG/L2" => Codec::named("MP2"),
                "A_MPEG/L3" => Codec::named("MP3"),
                "S_TEXT/UTF8" => Codec::named("UTF-8 subtitles"),
                "S_TEXT/ASS" => Codec::named("ASS"),
                "S_TEXT/SSA" => Codec::named("SSA"),
                "S_TEXT/WEBVTT" | "D_WEBVTT/SUBTITLES" => Codec::named("WebVTT"),
                "S_HDMV/PGS" => Codec::named("PGS"),
                _ => Codec::named(clip(id)),
            };
            (codec, Sound::default())
        }
    };
    if id == "V_VP8" && config.is_empty() {
        codec.rfc6381 = Some("vp8".into());
    }
    codec.tag = Some(id.to_owned());
    (codec, sound)
}

fn vp9(config: &[u8]) -> Codec {
    let mut codec = Codec {
        rfc6381: Some("vp9".into()),
        ..Codec::named("VP9")
    };
    let Some([profile, level, depth, chroma]) = vp9_features(config) else {
        return codec;
    };
    let profile = profile.filter(|&code| code <= 3);
    let level = level.filter(|&code| {
        matches!(
            code,
            10 | 11 | 20 | 21 | 30 | 31 | 40 | 41 | 50 | 51 | 52 | 60 | 61 | 62
        )
    });
    let depth = depth.filter(|&bits| matches!(bits, 8 | 10 | 12));
    codec.profile = match (profile, level) {
        (Some(p), Some(l)) => Some(format!("Profile {p}, level {}.{}", l / 10, l % 10)),
        (Some(p), None) => Some(format!("Profile {p}")),
        (None, Some(l)) => Some(format!("level {}.{}", l / 10, l % 10)),
        (None, None) => None,
    };
    if let (Some(profile), Some(level), Some(depth)) = (profile, level, depth) {
        codec.rfc6381 = Some(format!("vp09.{profile:02}.{level:02}.{depth:02}"));
    }
    let chroma = match chroma {
        Some(0 | 1) => Some("4:2:0"),
        Some(2) => Some("4:2:2"),
        Some(3) => Some("4:4:4"),
        _ => None,
    };
    codec.pixels = chroma
        .zip(depth)
        .map(|(chroma, bits)| Pixels { chroma, bits });
    codec
}

/// Matroska encodes VP9 features as an ID and a length followed by the value.
fn vp9_features(mut config: &[u8]) -> Option<[Option<u8>; 4]> {
    let mut features = [None; 4];
    while !config.is_empty() {
        let [id, len, rest @ ..] = config else {
            return None;
        };
        let (value, next) = rest.split_at_checked(usize::from(*len))?;
        if let Some(feature) = id
            .checked_sub(1)
            .and_then(|index| features.get_mut(usize::from(index)))
        {
            let &[value] = value else { return None };
            if feature
                .replace(value)
                .is_some_and(|previous| previous != value)
            {
                return None;
            }
        }
        config = next;
    }
    Some(features)
}

fn vorbis_head(config: &[u8]) -> Option<&[u8]> {
    let (2, mut data) = config.split_first()? else {
        return None;
    };
    let mut size = [0usize; 2];
    for length in &mut size {
        loop {
            let (&byte, tail) = data.split_first()?;
            data = tail;
            *length += usize::from(byte);
            if byte != 255 {
                break;
            }
        }
    }
    data.get(..size[0] + size[1])?;
    data.get(..size[0])
}

fn flac_head(config: &[u8]) -> Option<&[u8]> {
    let header = config.strip_prefix(b"fLaC")?;
    let [kind, 0, 0, 34, rest @ ..] = header else {
        return None;
    };
    (kind & 0x7f == 0).then(|| rest.get(..34)).flatten()
}

fn picture(
    reader: &mut Reader<'_>,
    element: Element,
    codec: &mut Codec,
    outline: &mut Outline,
) -> Picture {
    let mut fields = element.children();
    let (mut width, mut height, mut display_width, mut display_height) = (None, None, None, None);
    let (mut left, mut right, mut top, mut bottom, mut unit) = (0, 0, 0, 0, 0);
    let (mut colour, mut roll) = (None, None);
    while let Ok(Some(field)) = reader.next(&mut fields) {
        match field.id {
            0xb0 => width = dimension(field, reader),
            0xba => height = dimension(field, reader),
            0x54b0 => display_width = dimension(field, reader),
            0x54ba => display_height = dimension(field, reader),
            0x54b2 => unit = field.uint(reader).unwrap_or_default(),
            0x54cc => left = field.uint(reader).unwrap_or_default(),
            0x54dd => right = field.uint(reader).unwrap_or_default(),
            0x54bb => top = field.uint(reader).unwrap_or_default(),
            0x54aa => bottom = field.uint(reader).unwrap_or_default(),
            0x55b0 => colour = Some(field),
            0x7670 => roll = projection_roll(reader, field),
            _ => {}
        }
    }

    outline.enter("Video", element.at, element.size());
    for (label, value) in [("Pixel width", width), ("Pixel height", height)] {
        if let Some(value) = value {
            outline.fact(label, value);
        }
    }
    for (label, value) in [
        ("Crop left", left),
        ("Crop right", right),
        ("Crop top", top),
        ("Crop bottom", bottom),
    ] {
        if value != 0 {
            outline.fact(label, value);
        }
    }
    if let Some(w) = display_width {
        outline.fact("Display width", w);
    }
    if let Some(h) = display_height {
        outline.fact("Display height", h);
    }
    if display_width.is_some() || display_height.is_some() || unit != 0 {
        match unit {
            0 => outline.fact("Display unit", "pixels"),
            1 => outline.fact("Display unit", "centimetres"),
            2 => outline.fact("Display unit", "inches"),
            3 => outline.fact("Display unit", "aspect ratio"),
            _ => outline.fact("Display unit", unit),
        }
    }
    if let Some(roll) = roll {
        outline.fact("Projection roll (degrees)", roll.to_string());
    }
    let colour = colour.and_then(|element| read_colour(reader, element, codec, outline));
    outline.leave();

    let raw = width.zip(height);
    let cropped_width = width.and_then(|width| crop(width, left, right));
    let cropped_height = height.and_then(|height| crop(height, top, bottom));
    let size = match unit {
        0 => display_width
            .or(cropped_width)
            .zip(display_height.or(cropped_height)),
        3 => display_width
            .zip(display_height)
            .zip(height)
            .and_then(|((wide, high), height)| {
                let high = u64::from(high);
                let width = (u64::from(wide) * u64::from(height) + high / 2) / high;
                let width = u32::try_from(width).ok().filter(|&width| width > 0)?;
                Some((width, height))
            }),
        _ => cropped_width.zip(cropped_height),
    };
    let turned = roll
        .and_then(|roll| {
            let clockwise = (-roll).rem_euclid(360.0);
            [90u16, 180, 270]
                .into_iter()
                .find(|&turn| (f64::from(turn) - clockwise).abs() < 0.001)
        })
        .unwrap_or_default();
    Picture {
        size,
        stored: raw.filter(|&(width, height)| {
            raw != size || (matches!(turned, 90 | 270) && width != height)
        }),
        turned,
        colour,
        ..Picture::default()
    }
}

fn crop(size: u32, first: u64, last: u64) -> Option<u32> {
    let left = u64::from(size).checked_sub(first)?.checked_sub(last)?;
    u32::try_from(left).ok().filter(|&n| n > 0)
}

fn dimension(element: Element, reader: &mut Reader<'_>) -> Option<u32> {
    u32::try_from(element.uint(reader)?).ok().filter(|&n| n > 0)
}

fn projection_roll(reader: &mut Reader<'_>, element: Element) -> Option<f64> {
    let mut fields = element.children();
    while let Ok(Some(field)) = reader.next(&mut fields) {
        if field.id == 0x7675 {
            return field.float(reader);
        }
    }
    None
}

fn read_colour(
    reader: &mut Reader<'_>,
    element: Element,
    codec: &mut Codec,
    outline: &mut Outline,
) -> Option<Colour> {
    outline.enter("Colour", element.at, element.size());
    let mut fields = element.children();
    let (mut matrix, mut transfer, mut primaries, mut range) = (None, None, None, None);
    let (mut bits, mut horizontal, mut vertical) = (None, None, None);
    while let Ok(Some(field)) = reader.next(&mut fields) {
        let (label, value) = match field.id {
            0x55b1 => ("Matrix coefficients", &mut matrix),
            0x55b2 => ("Bits per channel", &mut bits),
            0x55b3 => ("Horizontal chroma subsampling", &mut horizontal),
            0x55b4 => ("Vertical chroma subsampling", &mut vertical),
            0x55b9 => ("Range", &mut range),
            0x55ba => ("Transfer characteristics", &mut transfer),
            0x55bb => ("Primaries", &mut primaries),
            _ => continue,
        };
        *value = field.uint(reader).and_then(|n| u16::try_from(n).ok());
        if let Some(value) = *value {
            outline.fact(label, u32::from(value));
        }
    }
    outline.leave();
    if let Some(bits) = bits
        .and_then(|bits| u8::try_from(bits).ok())
        .filter(|&bits| bits > 0)
    {
        if let Some(pixels) = &mut codec.pixels {
            pixels.bits = bits;
        } else if let Some(chroma) = match (horizontal, vertical) {
            (Some(0), Some(0)) => Some("4:4:4"),
            (Some(1), Some(0)) => Some("4:2:2"),
            (Some(1), Some(1)) => Some("4:2:0"),
            _ => None,
        } {
            codec.pixels = Some(Pixels { chroma, bits });
        }
    }
    let full_range = match range {
        Some(1) => Some(false),
        Some(2) => Some(true),
        _ => None,
    };
    (matrix.is_some() || transfer.is_some() || primaries.is_some() || full_range.is_some())
        .then_some(Colour {
            matrix: matrix.unwrap_or(2),
            transfer: transfer.unwrap_or(2),
            primaries: primaries.unwrap_or(2),
            full_range,
        })
}

fn sound(reader: &mut Reader<'_>, element: Element, codec: Sound, outline: &mut Outline) -> Sound {
    let mut fields = element.children();
    let (mut input, mut output, mut channels, mut bits) = (None, None, None, None);
    while let Ok(Some(field)) = reader.next(&mut fields) {
        match field.id {
            0xb5 => input = field.float(reader).filter(|&hz| hz > 0.0),
            0x78b5 => output = field.float(reader).filter(|&hz| hz > 0.0),
            0x9f => {
                channels = field
                    .uint(reader)
                    .and_then(|n| u16::try_from(n).ok())
                    .filter(|&n| n > 0)
            }
            0x6264 => {
                bits = field
                    .uint(reader)
                    .and_then(|n| u16::try_from(n).ok())
                    .filter(|&n| n > 0)
            }
            _ => {}
        }
    }
    outline.enter("Audio", element.at, element.size());
    for (name, value) in [("Channels", channels), ("Bit depth", bits)] {
        if let Some(value) = value {
            outline.fact(name, u32::from(value));
        }
    }
    for (name, value) in [
        ("Sampling frequency (Hz)", input),
        ("Output sampling frequency (Hz)", output),
    ] {
        if let Some(value) = value {
            outline.fact(name, value.to_string());
        }
    }
    outline.leave();
    let as_hz = |hz: f64| {
        let hz = hz.round();
        (hz >= 1.0 && hz <= f64::from(u32::MAX)).then_some(hz as u32)
    };
    let sample_rate = output
        .and_then(as_hz)
        .or(codec.sample_rate)
        .or_else(|| input.and_then(as_hz));
    Sound {
        channels: channels.or(codec.channels).or(Some(1)),
        sample_rate: sample_rate.or(Some(8000)),
        bits: bits.or(codec.bits),
        surround: codec.surround
            && channels.is_none_or(|channels| Some(channels) == codec.channels),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_info::Source;
    use std::io::Cursor;

    fn element(data: &[u8], id: u32) -> Element {
        let end = data.len() as u64;
        Element {
            id,
            at: 0,
            data: 0,
            end,
            declared: Some(end),
        }
    }

    #[test]
    fn aspect_ratio_uses_the_picture_height() {
        let data = b"\xb0\x81\xa0\xba\x81\x60\x54\xb0\x81\x14\x54\xba\x81\x09\x54\xb2\x81\x03";
        let mut source = Source::new(Cursor::new(data)).unwrap();
        let mut reader = Reader::new(&mut source);
        let picture = picture(
            &mut reader,
            element(data, 0xe0),
            &mut Codec::default(),
            &mut Outline::default(),
        );
        assert_eq!(picture.size, Some((213, 96)));
        assert_eq!(picture.stored, Some((160, 96)));
    }

    #[test]
    fn vp_tracks_name_the_codec_from_the_track_id_or_configuration() {
        assert_eq!(codec("V_VP8", &[]).0.rfc6381.as_deref(), Some("vp8"));
        assert_eq!(codec("V_VP9", &[]).0.rfc6381.as_deref(), Some("vp9"));
        let configuration = [1, 1, 2, 2, 1, 10, 3, 1, 10, 4, 1, 1];
        let codec = codec("V_VP9", &configuration).0;
        assert_eq!(codec.rfc6381.as_deref(), Some("vp09.02.10.10"));
        assert_eq!(codec.profile.as_deref(), Some("Profile 2, level 1.0"));
        assert_eq!(
            codec.pixels,
            Some(Pixels {
                chroma: "4:2:0",
                bits: 10
            })
        );
    }

    #[test]
    fn track_table_uses_clean_codec_and_language_text() {
        let mut data = b"\x83\x81\x11\x86\x85S_X\nY\x22\xb5\x9c\x41\x2d".to_vec();
        data.extend([b'a', b'\n']);
        data.extend([b'b'; 299]);
        let mut source = Source::new(Cursor::new(data.clone())).unwrap();
        let mut reader = Reader::new(&mut source);
        let entry = read(&mut reader, element(&data, 0xae), &mut Outline::default()).unwrap();
        let mut media = super::super::super::Media::default();
        media.tracks.push(entry.track);
        let reply = serde_json::to_value(media.into_info(&mut source).unwrap()).unwrap();
        let tracks = &reply["parts"][0]["rows"][0];
        assert_eq!(tracks[1], "S_X�Y");
        assert_eq!(tracks[3], format!("a�{}…", "b".repeat(298)));
    }
    #[test]
    fn turned_nonsquare_picture_reports_its_stored_dimensions() {
        for (width, roll, expected) in [
            (160, -90.0f32, Some((160, 96))),
            (160, 90.0, Some((160, 96))),
            (160, 180.0, None),
            (96, -90.0, None),
        ] {
            let mut data = vec![
                0xb0, 0x81, width, 0xba, 0x81, 96, 0x76, 0x70, 0x87, 0x76, 0x75, 0x84,
            ];
            data.extend(roll.to_be_bytes());
            let mut source = Source::new(Cursor::new(data.clone())).unwrap();
            let mut reader = Reader::new(&mut source);
            let picture = picture(
                &mut reader,
                element(&data, 0xe0),
                &mut Codec::default(),
                &mut Outline::default(),
            );
            assert_eq!(picture.stored, expected, "{width}, {roll}");
        }
    }
}
