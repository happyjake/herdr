use super::super::{codecs, xiph, Codec, Colour, Kind, Pixels, Sound};
use super::atom::{tag_word, u16_at, u32_at, u64_at};
use super::{Atom, Reader};

const CONFIG_BYTES: u64 = 64 * 1024;

pub(super) struct Entry {
    pub(super) codec: Codec,
    pub(super) aspect: Option<(u32, u32)>,
}

pub(super) fn read(
    reader: &mut Reader<'_>,
    atom: Atom,
    description: u32,
    kind: &mut Kind,
) -> Option<Entry> {
    let count = u32_at(&reader.bytes(atom, 0, 8)?, 4)?;
    let children = reader.boxes(atom.body + 8, atom.end, (count as usize).min(256));
    let mut entry = None;
    for (index, child) in children.atoms.into_iter().enumerate() {
        reader.enter(child);
        if index + 1 == description as usize {
            entry = Some(match kind {
                Kind::Video(picture) => {
                    let (entry, size, colour) = video(reader, child);
                    picture.size = size;
                    picture.colour = colour;
                    entry
                }
                Kind::Sound(sound) => {
                    let (codec, parsed) = audio(reader, child);
                    *sound = parsed;
                    Entry {
                        codec,
                        aspect: None,
                    }
                }
                Kind::Other(_) => Entry {
                    codec: named(&tag_word(&child.tag), &tag_word(&child.tag)),
                    aspect: None,
                },
            });
        }
        reader.leave();
    }
    entry
}

fn video(reader: &mut Reader<'_>, atom: Atom) -> (Entry, Option<(u32, u32)>, Option<Colour>) {
    let tag = tag_word(&atom.tag);
    let mut codec = video_codec(&tag, &[]);
    let mut size = None;
    let mut colour = None;
    let mut aspect = None;
    if let Some(bytes) = reader.bytes(atom, 24, 4) {
        size = dimensions(&bytes);
        if let Some((width, height)) = size {
            reader.outline.fact("width", width);
            reader.outline.fact("height", height);
        }
    }
    for child in reader.children(atom, 78).atoms {
        reader.enter(child);
        match &child.tag {
            b"avcC" | b"hvcC" | b"av1C" | b"vpcC" => {
                if let Some(bytes) = reader.bytes(child, 0, child.len().min(CONFIG_BYTES)) {
                    let config = match (&child.tag, atom.tag.as_ref()) {
                        (b"avcC", b"avc1" | b"avc3")
                        | (b"hvcC", b"hvc1" | b"hev1")
                        | (b"av1C", b"av01") => Some(bytes.as_slice()),
                        (b"vpcC", b"vp08" | b"vp09") if bytes.first() == Some(&1) => bytes.get(4..),
                        _ => None,
                    };
                    if let Some(config) = config {
                        codec = video_codec(&tag, config);
                    }
                }
            }
            b"esds" if &atom.tag == b"mp4v" => {
                if let Some(config) = reader.prefix(child, CONFIG_BYTES) {
                    if let Some(description) = config.get(4..).and_then(decoder_description) {
                        codec = mpeg_video(description);
                    }
                }
            }
            b"pasp" => {
                aspect = reader.bytes(child, 0, 8).and_then(|bytes| {
                    let (x, y) = (u32_at(&bytes, 0)?, u32_at(&bytes, 4)?);
                    (x != 0 && y != 0).then_some((x, y))
                });
            }
            b"colr" => {
                colour = reader
                    .prefix(child, 11)
                    .and_then(|bytes| container_colour(&bytes))
            }
            _ => {}
        }
        reader.leave();
    }
    (Entry { codec, aspect }, size, colour)
}

fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let (width, height) = (u32::from(u16_at(bytes, 0)?), u32::from(u16_at(bytes, 2)?));
    (width != 0 && height != 0).then_some((width, height))
}

fn container_colour(bytes: &[u8]) -> Option<Colour> {
    let full_range = match bytes.get(..4)? {
        b"nclx" => Some(bytes.get(10)? & 0x80 != 0),
        b"nclc" => None,
        _ => return None,
    };
    Some(Colour {
        primaries: u16_at(bytes, 4)?,
        transfer: u16_at(bytes, 6)?,
        matrix: u16_at(bytes, 8)?,
        full_range,
    })
}

fn video_codec(tag: &str, config: &[u8]) -> Codec {
    match tag {
        "avc1" | "avc3" => codecs::avc(tag, config),
        "hvc1" | "hev1" => codecs::hevc(tag, config),
        "av01" => codecs::av1(tag, config),
        "vp08" => codecs::vp("VP8", tag, config),
        "vp09" => codecs::vp("VP9", tag, config),
        "apco" | "apcs" | "apcn" | "apch" | "ap4h" | "ap4x" | "aprn" | "aprh" => prores(tag),
        "s263" | "h263" => named("H.263", tag),
        "jpeg" | "mjpa" | "mjpb" => named("Motion JPEG", tag),
        _ => named(tag, tag),
    }
}

fn mpeg_video(config: DecoderDescription<'_>) -> Codec {
    let name = match config.object {
        0x20 => "MPEG-4 Visual",
        0x60..=0x65 => "MPEG-2",
        0x6a => "MPEG-1",
        0x6c => "MJPEG",
        0x6d => "PNG",
        _ => return named("mp4v", "mp4v"),
    };
    let mut codec = named(name, "mp4v");
    if config.object != 0x20 {
        codec.rfc6381 = Some(format!("mp4v.{:02X}", config.object));
    } else if let Some(indication) = config.data.and_then(|data| {
        data.windows(5)
            .find(|bytes| bytes.starts_with(b"\0\0\x01\xb0"))
            .map(|bytes| bytes[4])
            .filter(|&code| !matches!(code, 0 | 0xff))
    }) {
        codec.rfc6381 = Some(format!("mp4v.20.{indication}"));
        codec.profile = mpeg4_profile(indication);
    }
    codec
}

fn mpeg4_profile(indication: u8) -> Option<String> {
    let profile = match indication {
        1..=6 | 8 | 9 => "Simple Profile",
        0x10..=0x12 => "Simple Scalable Profile",
        0x21..=0x22 => "Core Profile",
        0x32..=0x34 => "Main Profile",
        0x42 => "N-bit Profile",
        0x51 => "Scalable Texture Profile",
        0x61..=0x62 => "Simple Face Animation Profile",
        0x63..=0x64 => "Simple FBA Profile",
        0x71..=0x72 => "Basic Animated Texture Profile",
        0x81..=0x82 => "Hybrid Profile",
        0x91..=0x94 => "Advanced Real Time Simple Profile",
        0xa1..=0xa3 => "Core Scalable Profile",
        0xb1..=0xb4 => "Advanced Coding Efficiency Profile",
        0xc1..=0xc2 => "Advanced Core Profile",
        0xd1..=0xd3 => "Advanced Scalable Texture Profile",
        0xe1..=0xe4 => "Simple Studio Profile",
        0xe5..=0xe8 => "Core Studio Profile",
        0xf0..=0xf5 | 0xf7 => "Advanced Simple Profile",
        0xf8..=0xfd => "Fine Granularity Scalable Profile",
        _ => return None,
    };
    let level = match indication {
        4 => "4a".into(),
        8 => "0".into(),
        9 => "0b".into(),
        0xe5..=0xe8 => (indication - 0xe4).to_string(),
        0xf7 => "3b".into(),
        0xf8..=0xfd => (indication - 0xf8).to_string(),
        _ => (indication & 15).to_string(),
    };
    Some(format!("{profile}, level {level}"))
}

fn prores(tag: &str) -> Codec {
    let name = match tag {
        "apco" => "ProRes 422 Proxy",
        "apcs" => "ProRes 422 LT",
        "apcn" => "ProRes 422",
        "apch" => "ProRes 422 HQ",
        "ap4h" => "ProRes 4444",
        "ap4x" => "ProRes 4444 XQ",
        "aprn" => "ProRes RAW",
        _ => "ProRes RAW HQ",
    };
    let mut codec = named(name, tag);
    if matches!(tag, "apco" | "apcs" | "apcn" | "apch") {
        codec.pixels = Some(Pixels {
            chroma: "4:2:2",
            bits: 10,
        });
    }
    codec
}

fn audio(reader: &mut Reader<'_>, atom: Atom) -> (Codec, Sound) {
    let tag = tag_word(&atom.tag);
    let (mut codec, pcm) = match tag.as_str() {
        "sowt" | "twos" | "lpcm" | "in24" | "in32" | "fl32" | "fl64" | "raw " => {
            (named("PCM", &tag), true)
        }
        "alac" => (with_word("ALAC", &tag, "alac"), false),
        ".mp3" | "mp3 " => (named("MP3", &tag), false),
        "ipcm" | "fpcm" => (named(&tag, &tag), true),
        "Opus" => (with_word("Opus", &tag, "Opus"), false),
        "fLaC" => (with_word("FLAC", &tag, "fLaC"), false),
        "ac-3" => (with_word("AC-3", &tag, "ac-3"), false),
        "ec-3" => (with_word("E-AC-3", &tag, "ec-3"), false),
        _ => (named(&tag, &tag), false),
    };
    let (mut sound, header_size) = audio_header(reader, atom, pcm).unwrap_or_default();
    if header_size != 0 {
        for child in reader.children(atom, header_size).atoms {
            reader.enter(child);
            if &child.tag == b"wave" {
                for extension in reader.children(child, 0).atoms {
                    reader.enter(extension);
                    audio_config(reader, extension, &tag, &mut codec, &mut sound);
                    reader.leave();
                }
            } else {
                audio_config(reader, child, &tag, &mut codec, &mut sound);
            }
            reader.leave();
        }
    }
    if let Some(channels) = sound.channels {
        reader.outline.fact("channels", u32::from(channels));
    }
    if let Some(rate) = sound.sample_rate {
        reader.outline.fact("sample rate", rate);
    }
    (codec, sound)
}

fn audio_header(reader: &mut Reader<'_>, atom: Atom, pcm: bool) -> Option<(Sound, u64)> {
    let bytes = reader.prefix(atom, 64)?;
    // The ISO PCM version 1 entry puts its boxes immediately after the
    // sample rate. QuickTime's version 1 entry has four more fields.
    let (channels, sample_rate, bits, ends) = match (u16_at(&bytes, 8)?, &atom.tag) {
        (0, _) | (1, b"ipcm" | b"fpcm") => (
            u16_at(&bytes, 16)?,
            u32_at(&bytes, 24)? >> 16,
            u16_at(&bytes, 18)?,
            28,
        ),
        (1, _) => {
            let bits = match &atom.tag {
                b"in24" => 24,
                b"in32" | b"fl32" => 32,
                b"fl64" => 64,
                _ => u16_at(&bytes, 18)?,
            };
            (u16_at(&bytes, 16)?, u32_at(&bytes, 24)? >> 16, bits, 44)
        }
        (2, _) => {
            let rate = f64::from_bits(u64_at(&bytes, 32)?);
            let rate = if rate >= 1.0 && rate <= f64::from(u32::MAX) && rate.fract() == 0.0 {
                rate as u32
            } else {
                0
            };
            let channels = u16::try_from(u32_at(&bytes, 40)?).unwrap_or(0);
            let bits = u16::try_from(u32_at(&bytes, 48)?).unwrap_or(0);
            (channels, rate, bits, 64)
        }
        _ => return None,
    };
    Some((
        Sound {
            channels: (channels != 0).then_some(channels),
            sample_rate: (sample_rate != 0).then_some(sample_rate),
            bits: (pcm && bits != 0).then_some(bits),
            ..Sound::default()
        },
        ends,
    ))
}

fn audio_config(
    reader: &mut Reader<'_>,
    atom: Atom,
    tag: &str,
    codec: &mut Codec,
    sound: &mut Sound,
) {
    if !matches!(
        (&atom.tag, tag),
        (b"esds", "mp4a")
            | (b"alac", "alac")
            | (b"dOps", "Opus")
            | (b"dfLa", "fLaC")
            | (b"dac3", "ac-3")
            | (b"srat" | b"pcmC", "ipcm" | "fpcm")
    ) {
        return;
    }
    let Some(bytes) = reader.prefix(atom, CONFIG_BYTES) else {
        return;
    };
    match &atom.tag {
        b"esds" => {
            if let Some(config) = bytes.get(4..).and_then(decoder_description) {
                let data = config.data.unwrap_or_default();
                *codec = match config.object {
                    0x40 if codecs::aac_object(data) == Some(34) => {
                        with_word("MP3", tag, "mp4a.40.34")
                    }
                    0x40 => {
                        merge_sound(sound, codecs::aac_sound(data));
                        codecs::aac(tag, data)
                    }
                    0x66..=0x68 => {
                        merge_sound(sound, codecs::aac_sound(data));
                        let mut codec = codecs::aac(tag, data);
                        codec.rfc6381 = Some(format!("mp4a.{:02X}", config.object));
                        codec.profile = match config.object {
                            0x66 => Some("Main".into()),
                            0x67 => Some("LC".into()),
                            _ => Some("SSR".into()),
                        };
                        codec
                    }
                    0x69 => with_word("MP3", tag, "mp4a.69"),
                    0x6b => with_word("MP3", tag, "mp4a.6B"),
                    0xdd => {
                        if let Some(head) = vorbis_identification(data) {
                            let (_, parsed) = xiph::vorbis(head);
                            merge_sound(sound, parsed);
                        }
                        with_word("Vorbis", tag, "mp4a.DD")
                    }
                    _ => named(tag, tag),
                };
            }
        }
        b"alac" => {
            let config = if bytes.len() >= 28 {
                bytes.get(4..)
            } else {
                Some(bytes.as_slice())
            };
            if let Some(config) = config {
                merge_sound(
                    sound,
                    Sound {
                        bits: config
                            .get(5)
                            .copied()
                            .filter(|&bits| bits != 0)
                            .map(u16::from),
                        channels: config
                            .get(9)
                            .copied()
                            .filter(|&channels| channels != 0)
                            .map(u16::from),
                        sample_rate: u32_at(config, 20).filter(|&rate| rate != 0),
                        ..Sound::default()
                    },
                );
            }
        }
        b"srat" if bytes.first() == Some(&0) => {
            sound.sample_rate = u32_at(&bytes, 4).filter(|&hz| hz > 0).or(sound.sample_rate);
        }
        b"pcmC" if bytes.first() == Some(&0) => {
            sound.bits = bytes
                .get(5)
                .copied()
                .filter(|&bits| bits > 0)
                .map(u16::from)
                .or(sound.bits);
        }
        b"dac3" => {
            if let Some(&[_, mode, _]) = bytes.first_chunk::<3>() {
                let acmod = usize::from((mode >> 3) & 7);
                let lfe = mode & 4 != 0;
                sound.channels = Some([2, 1, 2, 3, 3, 4, 4, 5][acmod] + u16::from(lfe));
                sound.surround = acmod == 7 && lfe;
            }
        }
        b"dOps" => {
            let (_, parsed) = xiph::opus_mp4(&bytes);
            merge_sound(sound, parsed);
        }
        b"dfLa" => {
            let (_, parsed, _) = xiph::flac_mp4(&bytes);
            merge_sound(sound, parsed);
        }
        _ => {}
    }
}

fn merge_sound(target: &mut Sound, parsed: Sound) {
    if let Some(channels) = parsed.channels {
        target.channels = Some(channels);
        target.surround = parsed.surround;
    }
    target.sample_rate = parsed.sample_rate.or(target.sample_rate);
    target.bits = parsed.bits.or(target.bits);
}

fn vorbis_identification(bytes: &[u8]) -> Option<&[u8]> {
    // The leading 2 marks three packets. The first two sizes precede all
    // three packets, with each 255 byte extending the size to the next byte.
    let mut bytes = bytes.strip_prefix(&[2])?;
    let mut sizes = [0; 2];
    for size in &mut sizes {
        let last = bytes.iter().position(|&byte| byte != 255)?;
        let (length, rest) = bytes.split_at_checked(last + 1)?;
        *size = length.iter().copied().map(usize::from).sum();
        bytes = rest;
    }
    let [identification, _comment] = sizes;
    bytes.get(..identification)
}

struct DecoderDescription<'a> {
    object: u8,
    data: Option<&'a [u8]>,
}

fn decoder_description(mut bytes: &[u8]) -> Option<DecoderDescription<'_>> {
    // ES_Descriptor wraps DecoderConfigDescriptor, which wraps
    // DecoderSpecificInfo. Skip unrelated descriptors by their own lengths.
    for _ in 0..2 {
        let (tag, body) = descriptor(&mut bytes)?;
        if tag == 3 {
            let flags = *body.get(2)?;
            let mut at = 3 + if flags & 0x80 != 0 { 2 } else { 0 };
            if flags & 0x40 != 0 {
                at += 1 + usize::from(*body.get(at)?);
            }
            if flags & 0x20 != 0 {
                at += 2;
            }
            bytes = body.get(at..)?;
        } else if tag == 4 {
            let object = *body.first()?;
            let mut bytes = body.get(13..)?;
            let data = std::iter::from_fn(|| descriptor(&mut bytes))
                .find_map(|(tag, body)| (tag == 5).then_some(body));
            return Some(DecoderDescription { object, data });
        } else {
            return None;
        }
    }
    None
}

fn descriptor<'a>(bytes: &mut &'a [u8]) -> Option<(u8, &'a [u8])> {
    let (&tag, mut left) = bytes.split_first()?;
    let mut length = 0;
    for _ in 0..4 {
        let (&byte, rest) = left.split_first()?;
        left = rest;
        length = (length << 7) | usize::from(byte & 127);
        if byte & 128 == 0 {
            let (body, following) = left.split_at_checked(length)?;
            *bytes = following;
            return Some((tag, body));
        }
    }
    None
}

fn named(name: &str, tag: &str) -> Codec {
    Codec {
        tag: Some(tag.into()),
        ..Codec::named(name)
    }
}

fn with_word(name: &str, tag: &str, word: &str) -> Codec {
    Codec {
        rfc6381: Some(word.into()),
        ..named(name, tag)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::file_info::Source;

    fn entry(tag: &[u8; 4], body: &[u8], children: &[(&[u8; 4], &[u8])]) -> Source {
        let mut bytes = body.to_vec();
        for &(tag, body) in children {
            bytes.extend_from_slice(&(body.len() as u32 + 8).to_be_bytes());
            bytes.extend_from_slice(tag);
            bytes.extend_from_slice(body);
        }
        let mut entry = (bytes.len() as u32 + 8).to_be_bytes().to_vec();
        entry.extend_from_slice(tag);
        entry.extend(bytes);
        Source::new(Cursor::new(entry)).unwrap()
    }

    #[test]
    fn mp4v_identifies_the_codec_from_the_decoder_descriptor() {
        for (object, name, word, profile) in [
            (
                0x20,
                "MPEG-4 Visual",
                "mp4v.20.1",
                Some("Simple Profile, level 1"),
            ),
            (0x61, "MPEG-2", "mp4v.61", None),
            (0x6a, "MPEG-1", "mp4v.6A", None),
            (0x6c, "MJPEG", "mp4v.6C", None),
            (0x6d, "PNG", "mp4v.6D", None),
        ] {
            let mut esds = vec![0; 4];
            let data = [5, 5, 0, 0, 1, 0xb0, 1];
            esds.extend([4, 13 + data.len() as u8, object, 0x11]);
            esds.extend([0; 11]);
            esds.extend(data);
            let mut source = entry(b"mp4v", &[0; 78], &[(b"esds", &esds)]);
            let end = source.size;
            let mut reader = Reader::new(&mut source);
            let atom = reader.boxes(0, end, 1).atoms[0];
            let codec = video(&mut reader, atom).0.codec;
            assert_eq!(codec.name, name);
            assert_eq!(codec.rfc6381.as_deref(), Some(word));
            assert_eq!(codec.profile.as_deref(), profile);
        }
    }

    #[test]
    fn quicktime_mp3_does_not_claim_an_mp4a_descriptor() {
        let mut source = entry(b".mp3", &[0; 28], &[]);
        let end = source.size;
        let mut reader = Reader::new(&mut source);
        let atom = reader.boxes(0, end, 1).atoms[0];
        let codec = audio(&mut reader, atom).0;
        assert_eq!(codec.tag.as_deref(), Some(".mp3"));
        assert_eq!(codec.rfc6381, None);
    }

    #[test]
    fn explicit_pcm_boxes_override_sample_entry_fields() {
        let mut body = [0; 28];
        body[8..10].copy_from_slice(&1_u16.to_be_bytes());
        body[16..18].copy_from_slice(&1_u16.to_be_bytes());
        body[18..20].copy_from_slice(&16_u16.to_be_bytes());
        body[24..28].copy_from_slice(&(48_000_u32 << 16).to_be_bytes());
        for (tag, bits) in [(b"ipcm", 24), (b"fpcm", 32)] {
            let rate = 96_000_u32.to_be_bytes();
            let srat = [0, 0, 0, 0, rate[0], rate[1], rate[2], rate[3]];
            let mut source = entry(
                tag,
                &body,
                &[(b"srat", &srat), (b"pcmC", &[0, 0, 0, 0, 1, bits])],
            );
            let end = source.size;
            let mut reader = Reader::new(&mut source);
            let atom = reader.boxes(0, end, 1).atoms[0];
            let sound = audio(&mut reader, atom).1;
            assert_eq!(sound.sample_rate, Some(96_000));
            assert_eq!(sound.bits, Some(u16::from(bits)));
        }
    }
}
