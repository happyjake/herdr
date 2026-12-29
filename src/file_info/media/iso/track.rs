use std::collections::HashSet;

use super::super::shown::Shown;
use super::super::{rate_of, Codec, Kind, Picture, Problem, Sound, Time, Track};
use super::atom::{tag_word, u16_at, u32_at, u64_at, word, Tag};
use super::timing::{self, Edits, Sample, Tables};
use super::{clock, note_clock, sample, Atom, Reader};

#[derive(Default)]
struct Header {
    id: Option<u32>,
    duration: Option<Time>,
    size: Option<(u32, u32)>,
    transform: Transform,
}

pub(super) struct MovieTrack {
    pub(super) track: Track,
    pub(super) id: Option<u32>,
    pub(super) scale: u32,
    pub(super) samples: Option<u64>,
    pub(super) sample_bytes: Option<u64>,
    pub(super) decode_ticks: Option<u64>,
    pub(super) initial: Option<Vec<Sample>>,
    pub(super) edits: Option<Edits>,
    pub(super) edit_list_seen: bool,
    pub(super) past_end: bool,
    pub(super) final_decode_interval: Option<Time>,
}

pub(super) fn read(
    reader: &mut Reader<'_>,
    atom: Atom,
    movie_scale: u32,
    fragmented: bool,
    chapters: &HashSet<u32>,
) -> Option<MovieTrack> {
    let mut header = Header::default();
    let mut media = None;
    let mut edits = None;
    let mut edit_list_seen = false;
    for child in reader.children(atom, 0).atoms {
        reader.enter(child);
        match &child.tag {
            b"tkhd" => header = track_header(reader, child, movie_scale).unwrap_or_default(),
            b"mdia" => media = media_header(reader, child),
            b"edts" => {
                for edit in reader.children(child, 0).atoms {
                    reader.enter(edit);
                    if &edit.tag == b"elst" {
                        edit_list_seen = true;
                        edits = Edits::read(reader, edit);
                    }
                    reader.leave();
                }
            }
            _ => {}
        }
        reader.leave();
    }
    let MediaTrack {
        mut track,
        tables,
        scale,
        aspect,
    } = media?;
    let edit_length = edits.as_ref().and_then(|edits| edits.length(movie_scale));
    track.length = edit_length.or(track.length).or(header.duration);
    let samples = tables.sizes.map(|sizes| sizes.frames);
    let sample_bytes = tables.sizes.and_then(|sizes| sizes.bytes);
    let decode_ticks = tables.decode_ticks();
    let past_end = tables.index.past_end(reader);
    if matches!(track.kind, Kind::Other("subtitles"))
        && header.id.is_some_and(|id| chapters.contains(&id))
    {
        track.kind = Kind::Other("chapters");
    }
    track.bit_rate = sample_bit_rate(sample_bytes, decode_ticks, scale);
    let mut initial = None;
    if let Kind::Video(picture) = &mut track.kind {
        let stored = picture.size;
        let size = display_size(stored, header.size, aspect);
        let swapped = match header.transform {
            Transform::Turn(turned) => {
                picture.turned = turned;
                picture.size = size;
                matches!(turned, 90 | 270)
            }
            Transform::Mirror(swap) => {
                picture.mirrored = true;
                picture.size = if swap {
                    size.map(|(w, h)| (h, w))
                } else {
                    size
                };
                swap
            }
        };
        picture.stored = stored
            .filter(|&(width, height)| picture.size != stored || (swapped && width != height));
        if !past_end && (!edit_list_seen || edits.is_some()) {
            match tables.samples(reader) {
                decoded if fragmented => initial = decoded,
                Some(decoded) => {
                    picture.shown =
                        timing::shown(decoded, scale, movie_scale, edits.as_ref(), false)
                }
                None if !edit_list_seen => {
                    picture.shown = tables.count_without_composition().map(Shown::counted)
                }
                None => {}
            }
        }
    }
    if let Some(id) = header.id {
        reader.outline.fact("track", id);
    }
    reader.outline.fact("kind", kind_name(&track.kind));
    reader.outline.fact(
        "codec",
        track.codec.tag.as_deref().unwrap_or(&track.codec.name),
    );
    if let Some(bytes) = sample_bytes {
        reader.outline.fact("sample bytes", bytes);
    }
    if let Some(language) = &track.language {
        reader.outline.fact("language", language.as_str());
    }
    if let Some(length) = track.length {
        reader.outline.fact("length ms", length.milliseconds());
    }
    Some(MovieTrack {
        track,
        id: header.id,
        scale,
        samples,
        sample_bytes,
        decode_ticks,
        initial,
        final_decode_interval: if fragmented || edit_list_seen {
            None
        } else {
            tables
                .final_decode_delta()
                .and_then(|delta| Time::new(delta.into(), scale))
        },
        edits,
        edit_list_seen,
        past_end,
    })
}

impl MovieTrack {
    pub(super) fn note_problems(&self, problems: &mut Vec<Problem>) {
        let track = &self.track;
        let Kind::Video(picture) = &track.kind else {
            return;
        };
        let name = track.codec.name.as_str();
        let tag = track.codec.tag.as_deref();
        if let Some(pixels) = track.codec.pixels.filter(|pixels| match name {
            "H.264" => pixels.chroma != "4:2:0" || pixels.bits != 8,
            "HEVC" => pixels.chroma != "4:2:0" || !matches!(pixels.bits, 8 | 10),
            _ => false,
        }) {
            problems.push(Problem::refused_pixels(name, pixels));
        }
        if let Some(rate) = picture
            .shown
            .as_ref()
            .and_then(Shown::rate)
            .filter(|rate| rate.uneven.is_some())
        {
            problems.push(Problem::uneven_frames(rate));
        }
        if matches!(name, "MPEG-4 Visual" | "H.263" | "MPEG-1" | "MPEG-2")
            || name.starts_with("ProRes")
            || matches!(
                tag,
                Some(
                    "rle "
                        | "SVQ1"
                        | "SVQ3"
                        | "dvc "
                        | "dvcp"
                        | "dvpp"
                        | "dv5n"
                        | "dv5p"
                        | "cfhd"
                        | "FFV1"
                        | "ffv1"
                        | "v210"
                        | "2vuy"
                        | "raw "
                )
            )
        {
            problems.push(Problem::refused_format(name));
        }
    }
}

pub(super) fn chapter_references(reader: &mut Reader<'_>, atom: Atom, tracks: &mut HashSet<u32>) {
    for refs in reader
        .children(atom, 0)
        .atoms
        .into_iter()
        .filter(|child| &child.tag == b"tref")
    {
        for chap in reader
            .children(refs, 0)
            .atoms
            .into_iter()
            .filter(|child| &child.tag == b"chap")
        {
            if chap.len() > 4096 {
                continue;
            }
            if let Some(bytes) = reader.bytes(chap, 0, chap.len()) {
                for &id in bytes.as_chunks::<4>().0 {
                    if tracks.len() < 4096 {
                        tracks.insert(u32::from_be_bytes(id));
                    }
                }
            }
        }
    }
}

pub(super) fn sample_bit_rate(bytes: Option<u64>, ticks: Option<u64>, scale: u32) -> Option<u64> {
    rate_of(bytes?, Time::new(ticks?, scale)?)
}

struct MediaTrack {
    track: Track,
    tables: Tables,
    scale: u32,
    aspect: Option<(u32, u32)>,
}

fn media_header(reader: &mut Reader<'_>, atom: Atom) -> Option<MediaTrack> {
    let children = reader.children(atom, 0).atoms;
    let handler = children
        .iter()
        .find(|child| &child.tag == b"hdlr")
        .and_then(|&child| word(&reader.bytes(child, 8, 4)?, 0));
    let mut kind = kind(handler.as_ref());
    let mut clock_value = None;
    let mut lang = None;
    let mut codec = None;
    let mut aspect = None;
    let mut tables = Tables::default();
    for child in children {
        reader.enter(child);
        match &child.tag {
            b"mdhd" => {
                if let Some(bytes) = reader.prefix(child, 36) {
                    clock_value = clock(&bytes, false);
                    lang = clock_value
                        .and_then(|value| u16_at(&bytes, value.language_at))
                        .and_then(language);
                    note_clock(reader, clock_value);
                }
            }
            b"hdlr" => {
                if let Some(handler) = handler {
                    reader.outline.fact("handler", tag_word(&handler));
                }
            }
            b"minf" => {
                for part in reader.children(child, 0).atoms {
                    reader.enter(part);
                    if &part.tag == b"stbl" {
                        let boxes = reader.children(part, 0).atoms;
                        let description = boxes
                            .iter()
                            .find(|table| &table.tag == b"stsc")
                            .and_then(|&table| first_description(reader, table))
                            .unwrap_or(1);
                        for table in boxes {
                            reader.enter(table);
                            if &table.tag == b"stsd" {
                                if let Some(entry) =
                                    sample::read(reader, table, description, &mut kind)
                                {
                                    codec = Some(entry.codec);
                                    aspect = entry.aspect;
                                }
                            } else {
                                tables.read(reader, table);
                            }
                            reader.leave();
                        }
                    }
                    reader.leave();
                }
            }
            _ => {}
        }
        reader.leave();
    }
    let length = clock_value.and_then(|clock| clock.length);
    let scale = clock_value.map_or(0, |clock| clock.scale);
    // An intact handler or sample entry identifies the track even if another header is lost.
    if handler.is_none() && codec.is_none() {
        return None;
    }
    let codec = codec.unwrap_or_else(|| Codec::named("Unknown codec"));
    let mut track = Track::new(kind, codec);
    track.length = length;
    track.language = lang;
    Some(MediaTrack {
        track,
        tables,
        scale,
        aspect,
    })
}

fn first_description(reader: &mut Reader<'_>, atom: Atom) -> Option<u32> {
    let bytes = reader.bytes(atom, 0, 20)?;
    if u32_at(&bytes, 4)? == 0 || u32_at(&bytes, 8)? != 1 {
        return None;
    }
    u32_at(&bytes, 16).filter(|&index| index != 0)
}

fn kind(handler: Option<&Tag>) -> Kind {
    match handler {
        Some(b"vide") => Kind::Video(Picture::default()),
        Some(b"soun") => Kind::Sound(Sound::default()),
        Some(b"text" | b"sbtl" | b"subt" | b"clcp") => Kind::Other("subtitles"),
        Some(b"tmcd") => Kind::Other("time code"),
        Some(b"hint") => Kind::Other("hint"),
        _ => Kind::Other("data"),
    }
}

fn kind_name(kind: &Kind) -> &'static str {
    match kind {
        Kind::Video(_) => "picture",
        Kind::Sound(_) => "sound",
        Kind::Other(kind) => kind,
    }
}

fn track_header(reader: &mut Reader<'_>, atom: Atom, movie_scale: u32) -> Option<Header> {
    let bytes = reader.prefix(atom, 96)?;
    let (id_at, duration, matrix_at) = match bytes.first()? {
        0 => (12, u64::from(u32_at(&bytes, 20)?), 40),
        1 => (20, u64_at(&bytes, 28)?, 52),
        _ => return None,
    };
    let unknown = if id_at == 12 {
        u64::from(u32::MAX)
    } else {
        u64::MAX
    };
    let width = u32_at(&bytes, matrix_at + 36);
    let height = u32_at(&bytes, matrix_at + 40);
    let size = width
        .zip(height)
        .map(|(w, h)| (fixed_pixels(w), fixed_pixels(h)))
        .filter(|&(w, h)| w != 0 && h != 0);
    let transform = orientation(bytes.get(matrix_at..).unwrap_or_default()).unwrap_or_default();
    match transform {
        Transform::Turn(0) => {}
        Transform::Turn(degrees) => reader.outline.fact("clockwise turn", u32::from(degrees)),
        Transform::Mirror(_) => reader.outline.fact("orientation", "mirrored"),
    }
    let id = u32_at(&bytes, id_at).filter(|&id| id != 0);
    Some(Header {
        id,
        duration: (duration != unknown)
            .then(|| Time::new(duration, movie_scale))
            .flatten(),
        size,
        transform,
    })
}

fn fixed_pixels(value: u32) -> u32 {
    (value >> 16) + u32::from((value & 0xffff) >= 0x8000)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Transform {
    Turn(u16),
    Mirror(bool),
}

impl Default for Transform {
    fn default() -> Self {
        Self::Turn(0)
    }
}

fn orientation(matrix: &[u8]) -> Option<Transform> {
    let a = u32_at(matrix, 0)? as i32;
    let b = u32_at(matrix, 4)? as i32;
    let c = u32_at(matrix, 12)? as i32;
    let d = u32_at(matrix, 16)? as i32;
    match (a.signum(), b.signum(), c.signum(), d.signum()) {
        (1, 0, 0, 1) => Some(Transform::Turn(0)),
        (0, 1, -1, 0) => Some(Transform::Turn(90)),
        (-1, 0, 0, -1) => Some(Transform::Turn(180)),
        (0, -1, 1, 0) => Some(Transform::Turn(270)),
        (1, 0, 0, -1) | (-1, 0, 0, 1) => Some(Transform::Mirror(false)),
        (0, 1, 1, 0) | (0, -1, -1, 0) => Some(Transform::Mirror(true)),
        _ => None,
    }
}

fn display_size(
    stored: Option<(u32, u32)>,
    header: Option<(u32, u32)>,
    aspect: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    if header.is_some() && header != stored {
        return header;
    }
    let (width, height) = stored?;
    if let Some((horizontal, vertical)) = aspect.filter(|&(_, vertical)| vertical != 0) {
        let width = u64::from(width) * u64::from(horizontal);
        let vertical = u64::from(vertical);
        if let Some(width) = u32::try_from((width + vertical / 2) / vertical)
            .ok()
            .filter(|&width| width != 0)
        {
            return Some((width, height));
        }
    }
    stored
}

fn language(code: u16) -> Option<String> {
    if code < 0x400 {
        // QuickTime's original Macintosh language IDs.
        let original = [
            "eng", "fra", "deu", "ita", "nld", "swe", "spa", "dan", "por", "nor", "heb", "jpn",
            "ara", "fin", "ell", "isl", "mlt", "tur", "hrv", "zho", "urd", "hin", "tha", "kor",
            "lit", "pol", "hun", "est", "lav", "sme", "fao", "fas", "rus", "zho", "nld", "gle",
            "sqi", "ron", "ces", "slk", "slv", "yid", "srp", "mkd", "bul", "ukr", "bel", "uzb",
            "kaz", "aze", "aze", "hye", "kat", "mol", "kir", "tgk", "tuk", "mon", "mon", "pus",
            "kur", "kas", "snd", "bod", "nep", "san", "mar", "ben", "asm", "guj", "pan", "ori",
            "mal", "kan", "tam", "tel", "sin", "mya", "khm", "lao", "vie", "ind", "tgl", "msa",
            "msa", "amh", "tir", "orm", "som", "swa", "kin", "run", "nya", "mlg", "epo",
        ];
        let later = [
            "cym", "eus", "cat", "lat", "que", "grn", "aym", "tat", "uig", "dzo", "jav", "sun",
            "glg", "afr", "bre", "iku", "gla", "glv", "gle", "ton", "ell", "kal", "aze",
        ];
        return original
            .get(usize::from(code))
            .or_else(|| later.get(usize::from(code.checked_sub(128)?)))
            .map(|word| (*word).into());
    }
    let letters = [code >> 10, (code >> 5) & 31, code & 31];
    if letters.iter().any(|&letter| !(1..=26).contains(&letter)) {
        return None;
    }
    let word: String = letters
        .into_iter()
        .map(|letter| char::from(letter as u8 + b'a' - 1))
        .collect();
    (word != "und").then_some(word)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reflected_matrices_can_swap_axes_without_a_clockwise_turn() {
        for (a, b, c, d, swapped) in [
            (1i32, 0, 0, -1, false),
            (-1, 0, 0, 1, false),
            (0, 1, 1, 0, true),
            (0, -1, -1, 0, true),
        ] {
            let matrix = [a, b, 0, c, d].map(i32::to_be_bytes).concat();
            assert_eq!(orientation(&matrix), Some(Transform::Mirror(swapped)));
        }
    }

    #[test]
    fn sample_bitrate_does_not_take_playback_duration() {
        assert_eq!(
            sample_bit_rate(Some(56_000), Some(48_000), 48_000),
            Some(448_000)
        );
        assert_eq!(sample_bit_rate(Some(56_000), None, 48_000), None);
    }
}
