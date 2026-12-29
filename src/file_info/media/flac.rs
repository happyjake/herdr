//! A FLAC file: metadata blocks, then frames.

use super::super::{display, region::Region, Malformed, Source};
use super::{xiph, Kind, Media, Outline, Problem, Time, Track, MAX_TAGS};
use crate::api::schema::FormatInfo;

const MAX_BLOCKS: usize = 1024;
const COMMENT_BUDGET: u64 = 4 * 1024 * 1024;

pub(in super::super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let mut media = Media {
        title: "FLAC sound".into(),
        ..Media::default()
    };
    let mut track = None;
    let mut at = 4;
    let mut comment_bytes = COMMENT_BUDGET;
    for _ in 0..MAX_BLOCKS {
        if !source.holds(at, 4) {
            media.problems.push(Problem::cut_short(
                "A FLAC metadata header runs past the end of the file.",
            ));
            break;
        }
        let head = source.bytes(at, 4)?;
        let [flags, high, mid, low] = head.as_slice().try_into().map_err(|_| Malformed)?;
        let kind = flags & 0x7f;
        let len = u64::from(u32::from_be_bytes([0, high, mid, low]));
        let start = at + 4;
        let available = len.min(source.size - start);
        let region = Region::new(source, start, available)?;
        media.structure.enter(block_name(kind), at, len + 4);

        match kind {
            0 if track.is_none() && available >= 34 => {
                let (codec, sound, samples) = xiph::flac(&region.first(34)?.bytes(source)?);
                if let Some(rate) = sound.sample_rate {
                    media.structure.fact("sample rate", rate);
                }
                if let Some(channels) = sound.channels {
                    media.structure.fact("channels", u32::from(channels));
                }
                if let Some(bits) = sound.bits {
                    media.structure.fact("sample size", u32::from(bits));
                }
                if let Some(samples) = samples {
                    media.structure.fact("samples", samples);
                }
                let length = samples
                    .zip(sound.sample_rate)
                    .and_then(|(samples, rate)| Time::new(samples, rate));
                let mut found = Track::new(Kind::Sound(sound), codec);
                found.length = length;
                track = Some(found);
            }
            3 => media.structure.fact("seek points", available / 18),
            4 if comment_bytes > 0 => {
                let size = available.min(comment_bytes);
                comment_bytes -= size;
                let (writer, tags) = xiph::comments(&region.first(size)?.bytes(source)?);
                if media.writer.is_none() {
                    media.writer = writer;
                }
                media
                    .tags
                    .extend(tags.into_iter().take(MAX_TAGS - media.tags.len()));
            }
            6 => {
                // The image itself may be large. Only the metadata prefix is read.
                let _ = picture(source, region, &mut media.structure);
            }
            _ => {}
        }
        media.structure.leave();

        if len > available {
            media.problems.push(Problem::cut_short(
                "A FLAC metadata block runs past the end of the file.",
            ));
            break;
        }
        at = start + len;
        if flags & 0x80 != 0 {
            if at == source.size {
                media.problems.push(Problem::cut_short(
                    "The FLAC file ends before its first audio frame.",
                ));
            }
            if let Some(track) = &mut track {
                let bytes = source.size - at;
                track.bytes = (bytes > 0).then_some(bytes);
            }
            break;
        }
    }
    media.tracks.push(track.ok_or(Malformed)?);
    media.into_info(source)
}

fn block_name(kind: u8) -> &'static str {
    match kind {
        0 => "STREAMINFO",
        1 => "PADDING",
        2 => "APPLICATION",
        3 => "SEEKTABLE",
        4 => "VORBIS_COMMENT",
        5 => "CUESHEET",
        6 => "PICTURE",
        127 => "INVALID",
        _ => "Reserved block",
    }
}

fn picture(source: &mut Source, region: Region, outline: &mut Outline) -> Result<(), Malformed> {
    let head = region.first(8)?.bytes(source)?;
    let (kind, mime_len) = (word(&head, 0)?, u64::from(word(&head, 4)?));
    outline.fact("kind", picture_kind(kind));
    let rest = region.after(8)?;
    let mime = rest
        .first(mime_len)?
        .first(mime_len.min(256))?
        .bytes(source)?;
    outline.fact("type", display(&mime));
    let rest = rest.after(mime_len)?;
    let description_len = u64::from(word(&rest.first(4)?.bytes(source)?, 0)?);
    let dimensions = rest.after(4 + description_len)?.first(12)?.bytes(source)?;
    outline.fact("width", word(&dimensions, 0)?);
    outline.fact("height", word(&dimensions, 4)?);
    outline.fact("bits per pixel", word(&dimensions, 8)?);
    Ok(())
}

fn word(bytes: &[u8], offset: usize) -> Result<u32, Malformed> {
    let bytes = bytes.get(offset..offset + 4).ok_or(Malformed)?;
    Ok(u32::from_be_bytes(bytes.try_into().map_err(|_| Malformed)?))
}

fn picture_kind(kind: u32) -> String {
    let name = match kind {
        0 => "Other",
        1 => "File icon",
        2 => "Other file icon",
        3 => "Front cover",
        4 => "Back cover",
        5 => "Leaflet",
        6 => "Media",
        7 => "Lead artist",
        8 => "Artist",
        9 => "Conductor",
        10 => "Band",
        11 => "Composer",
        12 => "Lyricist",
        13 => "Recording location",
        14 => "During recording",
        15 => "During performance",
        16 => "Video capture",
        17 => "Bright coloured fish",
        18 => "Illustration",
        19 => "Band logo",
        20 => "Publisher logo",
        _ => return kind.to_string(),
    };
    name.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn complete_flac_metadata_without_frames_is_cut_short() {
        let bytes = include_bytes!("../../../tests/fixtures/file-info/flac/stereo.flac");
        let mut source = Source::new(Cursor::new(&bytes[..168])).unwrap();
        let reply = serde_json::to_value(read(&mut source).unwrap()).unwrap();
        assert_eq!(reply["parts"][0]["rows"][0]["label"], "Cut short");
    }
}
