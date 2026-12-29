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
        "mp4v" => named("MPEG-4 Visual", tag),
        "jpeg" | "mjpa" | "mjpb" => named("Motion JPEG", tag),
        _ => named(tag, tag),
    }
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
        ".mp3" | "mp3 " => (with_word("MP3", &tag, "mp4a.6B"), false),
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
    let (channels, sample_rate, bits, ends) = match u16_at(&bytes, 8)? {
        0 => (
            u16_at(&bytes, 16)?,
            u32_at(&bytes, 24)? >> 16,
            u16_at(&bytes, 18)?,
            28,
        ),
        1 => {
            let bits = match &atom.tag {
                b"in24" => 24,
                b"in32" | b"fl32" => 32,
                b"fl64" => 64,
                _ => u16_at(&bytes, 18)?,
            };
            (u16_at(&bytes, 16)?, u32_at(&bytes, 24)? >> 16, bits, 44)
        }
        2 => {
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
        (b"esds", "mp4a") | (b"alac", "alac") | (b"dOps", "Opus") | (b"dfLa", "fLaC")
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
                    },
                );
            }
        }
        b"dOps" => {
            if let Some(head) = opus_head(&bytes) {
                let (_, mut parsed) = xiph::opus(&head);
                // Opus always plays at a 48 kHz timebase. The sample entry's rate
                // may describe the original input instead.
                parsed.sample_rate = Some(48_000);
                parsed.channels = head
                    .get(9)
                    .copied()
                    .filter(|&channels| channels != 0)
                    .map(u16::from);
                merge_sound(sound, parsed);
            }
        }
        b"dfLa" => {
            if let Some(streaminfo) = bytes
                .get(8..42)
                .filter(|_| u32_at(&bytes, 4).is_some_and(|header| header & 0x7fff_ffff == 34))
            {
                let (_, parsed, _) = xiph::flac(streaminfo);
                merge_sound(sound, parsed);
            }
        }
        _ => {}
    }
}

fn merge_sound(target: &mut Sound, parsed: Sound) {
    target.channels = parsed.channels.or(target.channels);
    target.sample_rate = parsed.sample_rate.or(target.sample_rate);
    target.bits = parsed.bits.or(target.bits);
}

fn opus_head(bytes: &[u8]) -> Option<Vec<u8>> {
    if *bytes.first()? != 0 || bytes.len() > 268 {
        return None;
    }
    let mut head = b"OpusHead".to_vec();
    head.extend([1, *bytes.get(1)?]);
    head.extend(u16_at(bytes, 2)?.to_le_bytes());
    head.extend(u32_at(bytes, 4)?.to_le_bytes());
    head.extend(u16_at(bytes, 8)?.to_le_bytes());
    head.extend(bytes.get(10..)?);
    Some(head)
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
