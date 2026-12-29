//! WAV: samples in RIFF chunks, with 64-bit sizes in RF64 and BW64.

use std::collections::{HashMap, VecDeque};

use super::super::{Malformed, Source};
use super::{Codec, Kind, Media, Problem, Sound, Time, Track};
use crate::api::schema::FormatInfo;

const MAX_CHUNKS: usize = 2_048;
const MAX_TEXT: u64 = 1_024;
const SIZE_SENTINEL: u64 = u32::MAX as u64;

fn wave_header(head: &[u8]) -> bool {
    matches!(head.get(..4), Some(b"RIFF" | b"RF64" | b"BW64")) && head.get(8..12) == Some(b"WAVE")
}

pub(in super::super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let head = source.bytes(0, 12)?;
    if !wave_header(&head) {
        return Err(Malformed);
    }
    let brand = String::from_utf8_lossy(head.get(..4).ok_or(Malformed)?);
    let wide = brand != "RIFF";
    let mut media = Media {
        title: "WAV sound".into(),
        brand: Some(brand.into_owned()),
        ..Media::default()
    };

    let riff_size = u64::from(le32(&head, 4).ok_or(Malformed)?);
    let mut declared_end =
        (!wide && riff_size >= 4 && riff_size != SIZE_SENTINEL).then_some(riff_size + 8);
    let mut end = declared_end.unwrap_or(source.size).min(source.size);
    let mut at = 12;
    let mut sizes = None::<WideSizes>;
    let mut format = None;
    let mut data = None::<u64>;
    let mut fact_samples = None;
    let mut info_chunks_left = MAX_CHUNKS;
    let mut problem = None;

    for _ in 0..MAX_CHUNKS {
        let Some((id, size)) = chunk(source, at, end) else {
            break;
        };
        let id = &id;
        // A chunk header fits, so the addition below is within the file.
        let start = at + 8;
        let finalized = declared_end == Some(source.size);
        let size = match (id, size) {
            (b"data", SIZE_SENTINEL) => sizes
                .as_mut()
                .and_then(|s| s.data.take())
                .or(finalized.then_some(SIZE_SENTINEL)),
            (_, SIZE_SENTINEL) => sizes
                .as_mut()
                .and_then(|s| s.chunks.get_mut(id)?.pop_front()),
            (_, size) => Some(size),
        };
        let unfinished = id == b"data" && !finalized && size.is_none_or(|size| size == 0);
        let named = if unfinished {
            source.size - start
        } else if let Some(size) = size {
            size
        } else {
            break;
        };
        let available = if unfinished { source.size } else { end } - start;
        let len = named.min(available);
        let name = String::from_utf8_lossy(id);
        media.structure.enter(name.trim_end(), at, len + 8);

        match id {
            b"ds64" if wide && sizes.is_none() => {
                if let Some(found) = WideSizes::read(source, start, len) {
                    if found.riff >= 4 {
                        declared_end = found.riff.checked_add(8);
                        end = declared_end.unwrap_or(u64::MAX).min(source.size);
                    }
                    media.structure.fact("RIFF bytes", found.riff);
                    if let Some(data) = found.data {
                        media.structure.fact("data bytes", data);
                    }
                    if let Some(samples) = found.samples {
                        media.structure.fact("samples", samples);
                    }
                    sizes = Some(found);
                }
            }
            b"fmt " if format.is_none() => {
                if let Some(found) = WaveFormat::read(source, start, len) {
                    found.outline(&mut media);
                    format = Some(found);
                }
            }
            b"data" => {
                data = Some(data.unwrap_or_default().saturating_add(len));
                media.structure.fact("bytes", len);
            }
            b"fact" if len >= 4 => {
                if let Some(samples) = le32(&source.bytes(start, 4)?, 0) {
                    media.structure.fact("samples", samples);
                    if samples > 0 && samples != u32::MAX {
                        fact_samples = Some(u64::from(samples));
                    }
                }
            }
            b"LIST" => list(source, start, len, &mut media, &mut info_chunks_left)?,
            b"bext" => bext(source, start, len, &mut media)?,
            b"cue " | b"smpl" => {
                let offset = if id == b"cue " { 0 } else { 28 };
                if len >= offset + 4 {
                    if let Some(count) = le32(&source.bytes(start + offset, 4)?, 0) {
                        media
                            .structure
                            .fact(if offset == 0 { "points" } else { "loops" }, count);
                    }
                }
            }
            _ => {}
        }
        media.structure.leave();

        if unfinished {
            problem = Some("The WAV data size was never finished.");
            break;
        }
        if named > available {
            problem = Some(if id == b"data" {
                "The WAV data chunk names more bytes than are present."
            } else {
                "A WAV chunk extends past the available RIFF data."
            });
            break;
        }
        // RIFF chunks start on even offsets. The padding byte is outside the size.
        let Some(next) = (start + len).checked_add(len & 1) else {
            break;
        };
        at = next;
    }

    if declared_end.is_some_and(|end| end > source.size) {
        problem.get_or_insert("The WAV container names more bytes than are present.");
    }
    if let Some(why) = problem {
        media.problems.push(Problem::cut_short(why));
    }

    let format = format.ok_or(Malformed)?;
    let samples = sizes.and_then(|s| s.samples).or(fact_samples);
    let mut track = Track::new(Kind::Sound(format.sound()), format.codec());
    track.bytes = data;
    track.length = data
        .and_then(|bytes| format.samples(bytes, samples, problem.is_none()))
        .and_then(|samples| Time::new(samples, format.rate));
    media.tracks.push(track);
    media.into_info(source)
}

fn chunk(source: &mut Source, at: u64, end: u64) -> Option<([u8; 4], u64)> {
    if end.checked_sub(at)? < 8 {
        return None;
    }
    let bytes = source.bytes(at, 8).ok()?;
    Some((*bytes.first_chunk()?, u64::from(le32(&bytes, 4)?)))
}

struct WideSizes {
    riff: u64,
    data: Option<u64>,
    samples: Option<u64>,
    chunks: HashMap<[u8; 4], VecDeque<u64>>,
}

impl WideSizes {
    fn read(source: &mut Source, at: u64, len: u64) -> Option<Self> {
        if len < 28 {
            return None;
        }
        let head = source.bytes(at, 28).ok()?;
        let riff = le64(&head, 0)?;
        let data = Some(le64(&head, 8)?);
        let samples = Some(le64(&head, 16)?).filter(|&value| value > 0);
        let count = u64::from(le32(&head, 24)?)
            .min((len - 28) / 12)
            .min(MAX_CHUNKS as u64);
        let entries = source.bytes(at + 28, count * 12).ok()?;
        let mut chunks = HashMap::<_, VecDeque<_>>::new();
        for entry in entries.chunks_exact(12) {
            let id: [u8; 4] = entry.first_chunk().copied()?;
            chunks.entry(id).or_default().push_back(le64(entry, 4)?);
        }
        Some(Self {
            riff,
            data,
            samples,
            chunks,
        })
    }
}

struct WaveFormat {
    tag: u16,
    subformat: Option<[u8; 16]>,
    channels: u16,
    rate: u32,
    align: u16,
    bits: u16,
    valid_bits: Option<u16>,
    channel_mask: Option<u32>,
    samples_per_block: Option<u16>,
}

impl WaveFormat {
    fn read(source: &mut Source, at: u64, len: u64) -> Option<Self> {
        if len < 16 {
            return None;
        }
        let bytes = source.bytes(at, len.min(40)).ok()?;
        let tag = le16(&bytes, 0)?;
        let bits = le16(&bytes, 14)?;
        let extension = le16(&bytes, 16).unwrap_or_default();
        let subformat = if tag == 0xfffe && extension >= 22 {
            bytes.get(24..40).and_then(|bytes| bytes.try_into().ok())
        } else {
            None
        };
        let valid_bits = subformat
            .and(le16(&bytes, 18))
            .filter(|&n| n > 0 && n <= bits);
        let samples_per_block = (matches!(tag, 0x0002 | 0x0011) && extension >= 2)
            .then(|| le16(&bytes, 18))
            .flatten()
            .filter(|&n| n > 0);
        Some(Self {
            tag,
            subformat,
            channels: le16(&bytes, 2)?,
            rate: le32(&bytes, 4)?,
            align: le16(&bytes, 12)?,
            bits,
            valid_bits,
            channel_mask: subformat.and_then(|_| le32(&bytes, 20)),
            samples_per_block,
        })
    }

    fn code(&self) -> Option<u16> {
        match self.subformat.as_ref() {
            Some([a, b, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]) => {
                Some(u16::from_le_bytes([*a, *b]))
            }
            _ if self.tag != 0xfffe => Some(self.tag),
            _ => None,
        }
    }

    fn codec(&self) -> Codec {
        let (name, rfc6381) = match self.code() {
            Some(1) => (Some("PCM"), Some("1")),
            Some(2) => (Some("ADPCM (Microsoft)"), None),
            Some(3) => (Some("IEEE float"), Some("3")),
            Some(6) => (Some("A-law"), None),
            Some(7) => (Some("mu-law"), None),
            Some(0x11) => (Some("ADPCM (IMA)"), None),
            Some(0x0055) => (Some("MP3"), None),
            Some(0x00ff) => (Some("AAC"), None),
            _ => (None, None),
        };
        let word = self.word();
        Codec {
            name: name.map_or_else(|| word.clone(), str::to_owned),
            tag: name.map(|_| word),
            rfc6381: rfc6381.map(str::to_owned),
            ..Codec::default()
        }
    }

    fn word(&self) -> String {
        if let Some(code) = self.code() {
            format!("0x{code:04x}")
        } else if let Some(guid) = &self.subformat {
            let [.., a, b, c, d, e, f, g, h] = *guid;
            let one = le32(guid, 0).unwrap_or_default();
            let two = le16(guid, 4).unwrap_or_default();
            let three = le16(guid, 6).unwrap_or_default();
            format!("{one:08x}-{two:04x}-{three:04x}-{a:02x}{b:02x}-{c:02x}{d:02x}{e:02x}{f:02x}{g:02x}{h:02x}")
        } else {
            format!("0x{:04x}", self.tag)
        }
    }

    fn sound(&self) -> Sound {
        Sound {
            channels: (self.channels != 0).then_some(self.channels),
            surround: matches!(
                (self.channels, self.channel_mask),
                (6, Some(0x3f | 0x60f)) | (8, Some(0xff | 0x63f))
            ),
            sample_rate: (self.rate != 0).then_some(self.rate),
            bits: if matches!(self.code(), Some(1 | 3 | 6 | 7)) {
                self.valid_bits.or(Some(self.bits)).filter(|&bits| bits > 0)
            } else {
                None
            },
        }
    }

    fn samples(&self, bytes: u64, stated: Option<u64>, complete: bool) -> Option<u64> {
        let blocks = bytes.checked_div(u64::from(self.align));
        match self.code() {
            Some(1 | 3 | 6 | 7) => blocks,
            Some(2 | 0x11) => {
                let decoded = blocks?.checked_mul(u64::from(self.samples_per_block?))?;
                Some(stated.map_or(decoded, |samples| samples.min(decoded)))
            }
            _ => stated.filter(|_| complete),
        }
    }

    fn outline(&self, media: &mut Media) {
        let outline = &mut media.structure;
        outline.fact("codec", self.codec().name);
        outline.fact("format", format!("0x{:04x}", self.tag));
        if self.subformat.is_some() {
            outline.fact("sub-format", self.word());
        }
        outline.fact("channels", u32::from(self.channels));
        outline.fact("sample rate", self.rate);
        outline.fact("bits", u32::from(self.bits));
        if let Some(bits) = self.valid_bits {
            outline.fact("valid bits", u32::from(bits));
        }
        outline.fact("block align", u32::from(self.align));
        if let Some(samples) = self.samples_per_block {
            outline.fact("samples per block", u32::from(samples));
        }
    }
}

fn list(
    source: &mut Source,
    start: u64,
    len: u64,
    media: &mut Media,
    chunks_left: &mut usize,
) -> Result<(), Malformed> {
    if len < 4 {
        return Ok(());
    }
    let kind = source.bytes(start, 4)?;
    media
        .structure
        .fact("kind", String::from_utf8_lossy(&kind).into_owned());
    if kind != b"INFO" {
        return Ok(());
    }
    let end = start + len;
    let mut at = start + 4;
    while *chunks_left > 0 {
        let Some((id, size)) = chunk(source, at, end) else {
            break;
        };
        let id = &id;
        *chunks_left -= 1;
        let start = at + 8;
        let len = size.min(end - start);
        media
            .structure
            .enter(&String::from_utf8_lossy(id), at, len + 8);
        if let Some(label) = match id {
            b"ISFT" => Some("Writer"),
            b"INAM" => Some("Title"),
            b"IART" => Some("Artist"),
            b"ICRD" => Some("Date"),
            b"ICMT" => Some("Comment"),
            b"ITRK" | b"IPRT" if !media.tags.iter().any(|(label, _)| label == "Track") => {
                Some("Track")
            }
            _ => None,
        } {
            let bytes = source.bytes(start, len.min(MAX_TEXT))?;
            if let Some(text) = text(&bytes) {
                media.structure.fact(label, text.as_str());
                if id == b"ISFT" {
                    media.writer = Some(text);
                } else if media.tags.len() < 32 {
                    media.tags.push((label.into(), text));
                }
            }
        }
        media.structure.leave();
        let Some(next) = (start + len).checked_add(len & 1) else {
            break;
        };
        at = next;
    }
    Ok(())
}

fn bext(source: &mut Source, start: u64, len: u64, media: &mut Media) -> Result<(), Malformed> {
    let bytes = source.bytes(start, len.min(338))?;
    for (label, range) in [
        ("Description", 0..256),
        ("Originator", 256..288),
        ("Date", 320..330),
    ] {
        if let Some(text) = bytes.get(range).and_then(text) {
            media.structure.fact(label, text.as_str());
            if label == "Date" {
                media.created = Some(text.clone());
            }
            if media.tags.len() < 32 {
                media.tags.push((label.into(), text));
            }
        }
    }
    Ok(())
}

fn text(bytes: &[u8]) -> Option<String> {
    let bytes = bytes.split(|&byte| byte == 0).next()?;
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().copied().map(char::from).collect(),
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn le16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

fn le32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

fn le64(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::io::Cursor;

    fn inspect(bytes: Vec<u8>) -> Value {
        let mut source = Source::new(Cursor::new(bytes)).unwrap();
        serde_json::to_value(read(&mut source).unwrap()).unwrap()
    }

    #[test]
    fn extensible_pcm_uses_valid_bits_and_the_container_block_alignment() {
        let mut bytes =
            include_bytes!("../../../tests/fixtures/file-info/wav/extensible.wav").to_vec();
        bytes[38..40].copy_from_slice(&20_u16.to_le_bytes());
        let reply = inspect(bytes);
        let rows = reply["parts"][0]["rows"].as_array().unwrap();
        assert!(rows
            .iter()
            .any(|row| row["label"] == "Sample size" && row["value"] == "20 bits"));
        assert_eq!(reply["media"]["duration_ms"], 75);
        assert_eq!(reply["media"]["codecs"], "1");
    }

    #[test]
    fn broadcast_metadata_and_optional_chunks_stay_in_the_outline() {
        let mut bytes = include_bytes!("../../../tests/fixtures/file-info/wav/stereo.wav").to_vec();
        let mut metadata = [0_u8; 602];
        metadata[..8].copy_from_slice(b"Test WAV");
        metadata[256..263].copy_from_slice(b"Encoder");
        metadata[320..330].copy_from_slice(b"2020-01-02");
        for (id, data) in [
            (b"bext", metadata.as_slice()),
            (b"cue ", &[0u8; 4][..]),
            (b"smpl", &[0u8; 36][..]),
            (b"id3 ", &b"ID3\x04\0\0\0\0\0\0"[..]),
        ] {
            bytes.extend(id);
            bytes.extend((data.len() as u32).to_le_bytes());
            bytes.extend(data);
        }
        let size = bytes.len() as u32 - 8;
        bytes[4..8].copy_from_slice(&size.to_le_bytes());
        let reply = inspect(bytes);
        let outline = &reply["pages"]["structure"]["parts"][0]["value"];
        assert_eq!(outline["bext"]["Description"], "Test WAV");
        assert_eq!(outline["bext"]["Originator"], "Encoder");
        assert_eq!(outline["bext"]["Date"], "2020-01-02");
        assert_eq!(outline["cue"]["points"], 0);
        assert_eq!(outline["smpl"]["loops"], 0);
        assert_eq!(outline["id3"]["size"], 18);
    }
    #[test]
    fn a_finalized_empty_wav_has_no_playback_warning() {
        let bytes = b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data\0\0\0\0";
        let reply = inspect(bytes.to_vec());
        assert_eq!(reply["parts"][0]["title"], "Sound");
        assert_eq!(
            reply["pages"]["structure"]["parts"][0]["value"]["data"]["bytes"],
            0
        );
    }

    #[test]
    fn wav_info_track_number_and_compressed_codec_names_are_visible() {
        for (code, name) in [(0x0055u16, "MP3"), (0x00ff, "AAC")] {
            let mut bytes = b"RIFF\x3c\0\0\0WAVEfmt \x10\0\0\0\0\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0LIST\x10\0\0\0INFOITRK\x04\0\0\x003/10data\0\0\0\0".to_vec();
            bytes[20..22].copy_from_slice(&code.to_le_bytes());
            let reply = inspect(bytes);
            let parts = reply["parts"].as_array().unwrap();
            let sound = parts.iter().find(|part| part["title"] == "Sound").unwrap();
            assert!(sound["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| { row["label"] == "Codec" && row["value"] == name }));
            let tags = parts.iter().find(|part| part["title"] == "Tags").unwrap();
            assert_eq!(
                tags["rows"][0],
                serde_json::json!({"label": "Track", "value": "3/10"})
            );
        }
    }

    #[test]
    fn wav_info_uses_the_first_track_number_across_both_tags() {
        for (first, second) in [
            (b"IPRT", None),
            (b"IPRT", Some(b"ITRK")),
            (b"ITRK", Some(b"IPRT")),
        ] {
            let mut bytes =
                b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0"
                    .to_vec();
            let mut info = b"INFO".to_vec();
            for (tag, track) in [(Some(first), b"3/10"), (second, b"7/10")] {
                if let Some(tag) = tag {
                    info.extend(tag);
                    info.extend(4u32.to_le_bytes());
                    info.extend(track);
                }
            }
            bytes.extend(b"LIST");
            bytes.extend((info.len() as u32).to_le_bytes());
            bytes.extend(info);
            bytes.extend(b"data\0\0\0\0");
            let size = bytes.len() as u32 - 8;
            bytes[4..8].copy_from_slice(&size.to_le_bytes());
            let reply = inspect(bytes);
            let tracks: Vec<_> = reply["parts"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|part| part["title"] == "Tags")
                .flat_map(|part| part["rows"].as_array().unwrap())
                .filter(|row| row["label"] == "Track")
                .map(|row| row["value"].as_str().unwrap())
                .collect();
            assert_eq!(tracks, ["3/10"]);
        }
    }
}
