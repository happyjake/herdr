//! What Opus, Vorbis and FLAC say in their headers, shared across containers.

use super::{Codec, Sound, MAX_TAGS, MAX_TEXT_CHARS};

const OPUS_RATE: u32 = 48_000;
const STREAMINFO_BYTES: usize = 34;
pub(super) const MAX_COMMENTS: usize = 4096;

pub(super) struct OpusHead {
    channels: u8,
    surround: bool,
    pub(super) pre_skip: u16,
    pub(super) source_rate: u32,
}

impl OpusHead {
    pub(super) fn read(head: &[u8]) -> Option<Self> {
        let body = head.strip_prefix(b"OpusHead")?;
        if *body.first()? > 15 {
            return None;
        }
        Self::fields(body, u16::from_le_bytes, u32::from_le_bytes)
    }

    fn read_mp4(body: &[u8]) -> Option<Self> {
        if *body.first()? != 0 {
            return None;
        }
        Self::fields(body, u16::from_be_bytes, u32::from_be_bytes)
    }

    fn fields(
        body: &[u8],
        u16_from: fn([u8; 2]) -> u16,
        u32_from: fn([u8; 4]) -> u32,
    ) -> Option<Self> {
        let [_, channels, skip_a, skip_b, rate_a, rate_b, rate_c, rate_d, _, _, mapping, ..] =
            *body
        else {
            return None;
        };
        if channels == 0 || (mapping != 0 && body.len() < 13 + usize::from(channels)) {
            return None;
        }
        Some(Self {
            channels,
            surround: mapping == 1 && matches!(channels, 6 | 8),
            pre_skip: u16_from([skip_a, skip_b]),
            source_rate: u32_from([rate_a, rate_b, rate_c, rate_d]),
        })
    }

    fn audio(head: Option<Self>) -> (Codec, Sound) {
        let Some(head) = head else {
            return (Codec::named("Opus"), Sound::default());
        };
        (
            named("Opus", "opus"),
            Sound {
                channels: Some(head.channels.into()),
                surround: head.surround,
                sample_rate: Some(OPUS_RATE),
                bits: None,
            },
        )
    }
}

/// The `OpusHead` packet, its eight letters included.
pub(super) fn opus(head: &[u8]) -> (Codec, Sound) {
    OpusHead::audio(OpusHead::read(head))
}

/// The body of a `dOps` box.
pub(super) fn opus_mp4(head: &[u8]) -> (Codec, Sound) {
    OpusHead::audio(OpusHead::read_mp4(head))
}

pub(super) struct VorbisHead {
    channels: u8,
    sample_rate: u32,
    pub(super) bit_rate: Option<u64>,
}

impl VorbisHead {
    pub(super) fn read(head: &[u8]) -> Option<Self> {
        let body = head.strip_prefix(b"\x01vorbis\0\0\0\0")?.get(..19)?;
        let channels = *body.first()?;
        let sample_rate = u32::from_le_bytes(body.get(1..5)?.try_into().ok()?);
        let nominal = i32::from_le_bytes(body.get(9..13)?.try_into().ok()?);
        Some(Self {
            channels,
            sample_rate,
            bit_rate: u64::try_from(nominal).ok().filter(|&rate| rate > 0),
        })
    }
}

/// The Vorbis identification header, its packet type and letters included.
pub(super) fn vorbis(head: &[u8]) -> (Codec, Sound) {
    let Some(head) = VorbisHead::read(head) else {
        return (Codec::named("Vorbis"), Sound::default());
    };
    (
        named("Vorbis", "vorbis"),
        Sound {
            channels: (head.channels > 0).then_some(head.channels.into()),
            surround: matches!(head.channels, 6 | 8),
            sample_rate: (head.sample_rate > 0).then_some(head.sample_rate),
            bits: None,
        },
    )
}

/// The 34 bytes of FLAC's STREAMINFO block, and how many samples it states.
pub(super) fn flac(streaminfo: &[u8]) -> (Codec, Sound, Option<u64>) {
    let packed = streaminfo
        .get(..STREAMINFO_BYTES)
        .and_then(|block| block.get(10..18))
        .and_then(|bytes| bytes.try_into().ok());
    let Some(packed) = packed.map(u64::from_be_bytes) else {
        return (Codec::named("FLAC"), Sound::default(), None);
    };
    let rate = (packed >> 44) as u32;
    let samples = packed & ((1 << 36) - 1);
    (
        named("FLAC", "flac"),
        Sound {
            channels: Some(((packed >> 41) as u16 & 7) + 1),
            surround: matches!((packed >> 41) & 7, 5 | 7),
            sample_rate: (rate > 0).then_some(rate),
            bits: Some(((packed >> 36) as u16 & 31) + 1),
        },
        (samples > 0).then_some(samples),
    )
}

/// The body of a `dfLa` FullBox, or its metadata blocks after version and flags.
pub(super) fn flac_mp4(body: &[u8]) -> (Codec, Sound, Option<u64>) {
    let blocks = body.strip_prefix(&[0; 4]).unwrap_or(body);
    match blocks.split_first_chunk::<4>() {
        Some(([0 | 0x80, 0, 0, 34], rest)) => flac(rest),
        _ => flac(&[]),
    }
}

fn named(name: &str, rfc6381: &str) -> Codec {
    Codec {
        rfc6381: Some(rfc6381.into()),
        ..Codec::named(name)
    }
}

/// A Vorbis comment block: who wrote it, and its tags in order.
pub(super) fn comments(mut block: &[u8]) -> (Option<String>, Vec<(String, String)>) {
    let Some(vendor) = take_string(&mut block) else {
        return (None, Vec::new());
    };
    let mut tags = CommentTags::new(vendor);
    if let Some(count) = take_u32(&mut block) {
        // A length word has to fit for each entry, including an empty one.
        let count = (count as usize).min(block.len() / 4).min(MAX_COMMENTS);
        for _ in 0..count {
            let Some(entry) = take_string(&mut block) else {
                break;
            };
            tags.push(entry);
        }
    }
    tags.finish()
}

#[derive(Default)]
pub(super) struct CommentTags {
    vendor: Option<String>,
    writer: Option<String>,
    tags: Vec<(String, String)>,
}

impl CommentTags {
    pub(super) fn new(vendor: &[u8]) -> Self {
        Self {
            vendor: std::str::from_utf8(vendor)
                .ok()
                .filter(|text| !text.is_empty())
                .map(clip),
            ..Self::default()
        }
    }

    pub(super) fn push(&mut self, entry: &[u8]) {
        let Some((key, value)) = std::str::from_utf8(entry)
            .ok()
            .and_then(|s| s.split_once('='))
        else {
            return;
        };
        if key.is_empty() || key.eq_ignore_ascii_case("METADATA_BLOCK_PICTURE") {
            return;
        }
        if key.eq_ignore_ascii_case("ENCODER") {
            if self.writer.is_none() && !value.is_empty() {
                self.writer = Some(clip(value));
            }
        } else if self.tags.len() < MAX_TAGS {
            self.tags.push((clip(tag_name(key)), clip(value)));
        }
    }

    pub(super) fn finish(self) -> (Option<String>, Vec<(String, String)>) {
        (self.writer.or(self.vendor), self.tags)
    }
}

fn take_string<'a>(block: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = take_u32(block)? as usize;
    let (text, rest) = block.split_at_checked(len)?;
    *block = rest;
    Some(text)
}

fn take_u32(block: &mut &[u8]) -> Option<u32> {
    let (bytes, rest) = block.split_first_chunk::<4>()?;
    *block = rest;
    Some(u32::from_le_bytes(*bytes))
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_TEXT_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.into(),
    }
}

fn tag_name(key: &str) -> &str {
    const NAMES: &[(&str, &str)] = &[
        ("TITLE", "Title"),
        ("ARTIST", "Artist"),
        ("ALBUM", "Album"),
        ("ALBUMARTIST", "Album artist"),
        ("DATE", "Date"),
        ("TRACKNUMBER", "Track"),
        ("TRACK", "Track"),
        ("TRACKTOTAL", "Total tracks"),
        ("DISCNUMBER", "Disc"),
        ("DISCTOTAL", "Total discs"),
        ("GENRE", "Genre"),
        ("COMMENT", "Comment"),
        ("DESCRIPTION", "Comment"),
        ("COMPOSER", "Composer"),
        ("COPYRIGHT", "Copyright"),
        ("LANGUAGE", "Language"),
    ];
    NAMES
        .iter()
        .find_map(|(name, plain)| key.eq_ignore_ascii_case(name).then_some(*plain))
        .unwrap_or(key)
}
#[cfg(test)]
mod tests {
    use super::*;

    const OPUS: &[u8] = b"OpusHead\x01\x02\x38\x01\x44\xac\x00\x00\x00\x00\x00";
    const DOPS: &[u8] = b"\x00\x02\x01\x38\x00\x00\xac\x44\x00\x00\x00";
    const VORBIS: &[u8] =
        b"\x01vorbis\0\0\0\0\x02\x44\xac\0\0\0\0\0\0\x80\xb5\x01\0\0\0\0\0\xb8\x01";
    const STREAMINFO: &[u8] = &[
        0x10, 0, 0x10, 0, 0, 0, 0, 0, 0, 0, 0x0b, 0xb8, 0x03, 0x70, 0, 0, 0x5d, 0xc0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ];

    #[test]
    fn opus_decodes_at_48_khz_in_both_containers() {
        let (codec, sound) = opus(OPUS);
        assert_eq!(codec.rfc6381.as_deref(), Some("opus"));
        assert_eq!(sound.channels, Some(2));
        assert_eq!(sound.sample_rate, Some(48_000));
        assert_eq!(opus_mp4(DOPS), (codec, sound));
        for header in [OpusHead::read(OPUS), OpusHead::read_mp4(DOPS)] {
            let header = header.unwrap();
            assert_eq!(header.pre_skip, 312);
            assert_eq!(header.source_rate, 44_100);
        }
    }

    #[test]
    fn vorbis_reports_its_identification_facts() {
        let (codec, sound) = vorbis(VORBIS);
        assert_eq!(codec.rfc6381.as_deref(), Some("vorbis"));
        assert_eq!(sound.channels, Some(2));
        assert_eq!(sound.sample_rate, Some(44_100));
        assert_eq!(VorbisHead::read(VORBIS).unwrap().bit_rate, Some(112_000));
    }

    #[test]
    fn flac_reports_its_sample_format_and_count() {
        let (codec, sound, samples) = flac(STREAMINFO);
        assert_eq!(codec.rfc6381.as_deref(), Some("flac"));
        assert_eq!(sound.channels, Some(2));
        assert_eq!(sound.sample_rate, Some(48_000));
        assert_eq!(sound.bits, Some(24));
        assert_eq!(samples, Some(24_000));
        let mut dfla = vec![0, 0, 0, 0, 0x80, 0, 0, 34];
        dfla.extend(STREAMINFO);
        assert_eq!(
            flac_mp4(&dfla[4..]),
            (codec.clone(), sound.clone(), samples)
        );
        assert_eq!(flac_mp4(&dfla), (codec, sound, samples));
        for len in 0..dfla.len() {
            assert_eq!(
                flac_mp4(&dfla[..len]),
                (Codec::named("FLAC"), Sound::default(), None)
            );
        }
    }

    #[test]
    fn short_headers_report_only_the_codec_name() {
        for len in 0..DOPS.len() {
            assert_eq!(
                opus_mp4(&DOPS[..len]),
                (Codec::named("Opus"), Sound::default())
            );
        }
        for len in 0..OPUS.len() {
            assert_eq!(opus(&OPUS[..len]), (Codec::named("Opus"), Sound::default()));
        }
        for len in 0..VORBIS.len() {
            assert_eq!(
                vorbis(&VORBIS[..len]),
                (Codec::named("Vorbis"), Sound::default())
            );
        }
        for len in 0..STREAMINFO.len() {
            assert_eq!(
                flac(&STREAMINFO[..len]),
                (Codec::named("FLAC"), Sound::default(), None)
            );
        }
    }

    #[test]
    fn comments_prefer_the_encoder_and_keep_tags_in_order() {
        let mut block = Vec::new();
        block.extend(6_u32.to_le_bytes());
        block.extend(b"vendor");
        block.extend(6_u32.to_le_bytes());
        for entry in [
            "tITLE=First",
            "METADATA_BLOCK_PICTURE=ignored",
            "ARTIST=Second",
            "ENCODER=Writer",
            "MiXeD=Third=3",
            "DESCRIPTION=Fourth",
        ] {
            block.extend((entry.len() as u32).to_le_bytes());
            block.extend(entry.as_bytes());
        }
        assert_eq!(
            comments(&block),
            (
                Some("Writer".into()),
                vec![
                    ("Title".into(), "First".into()),
                    ("Artist".into(), "Second".into()),
                    ("MiXeD".into(), "Third=3".into()),
                    ("Comment".into(), "Fourth".into())
                ]
            )
        );
        block.pop();
        assert_eq!(comments(&block).1.len(), 3);
        assert_eq!(comments(&block[..10]), (Some("vendor".into()), Vec::new()));
    }
}
