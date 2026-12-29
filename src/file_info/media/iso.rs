//! MP4, QuickTime and M4A. Walk the boxes by offset and leave media data alone.

mod atom;
mod fragments;
mod metadata;
mod sample;
mod timing;
mod track;

use super::super::{Malformed, Source};
use super::{Kind, Media, Outline, Problem, Time};
use crate::api::schema::FormatInfo;
use atom::{tag_word, u32_at, u64_at, word, Atom, Reader, Tag};
use fragments::Fragments;
use track::MovieTrack;

const MAX_TOP_BOXES: usize = 8192;

pub(in super::super) fn matches(head: &[u8]) -> bool {
    // Old QuickTime files can begin with an index or a wide atom before mdat.
    let mut at = 0;
    for _ in 0..32 {
        let Some(bytes) = head.get(at..) else { break };
        match word(bytes, 4).as_ref() {
            Some(b"ftyp") => return true,
            Some(b"moov") => {
                return matches!(word(bytes, 12).as_ref(), Some(b"mvhd" | b"trak" | b"cmov"))
            }
            Some(b"wide") if u32_at(bytes, 0) == Some(8) && word(bytes, 12) == Some(*b"mdat") => {
                return true
            }
            Some(b"free" | b"skip" | b"wide" | b"mdat") => {
                let Some(size) = u32_at(bytes, 0).filter(|&size| size >= 8) else {
                    break;
                };
                let Some(next) = at.checked_add(size as usize) else {
                    break;
                };
                at = next;
            }
            _ => break,
        }
    }
    false
}

#[derive(Default)]
struct Movie {
    tracks: Vec<MovieTrack>,
    scale: u32,
    fragments: Fragments,
}

pub(in super::super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let mut reader = Reader::new(source);
    let top = reader.boxes(0, reader.source.size, MAX_TOP_BOXES);
    let mut media = Media::default();
    let mut movie = Movie::default();
    let mut brand = None;
    let mut moov_at = None;
    let mut mdat_at = None;
    let mut short = None;

    for atom in top.atoms {
        reader.enter(atom);
        if !atom.complete() {
            short = Some(atom.tag);
        }
        match &atom.tag {
            b"ftyp" => brand = file_type(&mut reader, atom, &mut media).or(brand),
            b"mdat" => {
                mdat_at.get_or_insert(atom.start);
            }
            b"moov" if moov_at.is_none() => {
                moov_at = Some(atom.start);
                movie.read(&mut reader, atom, &mut media);
            }
            b"moof" => movie.fragments.read(&mut reader, atom),
            b"udta" | b"meta" => metadata::read(&mut reader, atom, &mut media),
            _ => {}
        }
        reader.leave();
    }

    if moov_at.is_none() {
        if brand.is_none() || top.limited {
            return Err(Malformed);
        }
        media.problems.push(Problem::cut_short(
            "The index (moov) is missing. Nothing can play this file.",
        ));
    } else if movie.tracks.is_empty() {
        return Err(Malformed);
    } else {
        if let Some(tag) = short {
            media.problems.push(Problem::cut_short(format!(
                "The {} box ends past the end of the file.",
                tag_word(&tag)
            )));
        }
        if movie.fragments.is_fragmented() {
            media.length = None;
            movie.fragments.apply(&mut movie.tracks, top.complete);
        } else if mdat_at
            .zip(moov_at)
            .is_some_and(|(data, index)| data < index)
        {
            media.problems.push(Problem::index_at_the_end());
        }
    }

    for track in movie.tracks {
        track.note_problems(&mut media.problems);
        media.tracks.push(track.track);
    }
    let has_video = media
        .tracks
        .iter()
        .any(|track| matches!(track.kind, Kind::Video(_)));
    let has_sound = media
        .tracks
        .iter()
        .any(|track| matches!(track.kind, Kind::Sound(_)));
    media.title = match (brand.as_ref(), has_video, has_sound) {
        (Some(b"M4A " | b"M4B " | b"M4P "), false, _) => "M4A sound",
        (Some(b"qt  "), _, _) | (None, true, _) => "QuickTime video",
        (_, false, true) => "MP4 sound",
        _ => "MP4 video",
    }
    .into();
    media.structure = reader.outline;
    media.into_info(source)
}

fn file_type(reader: &mut Reader<'_>, atom: Atom, media: &mut Media) -> Option<Tag> {
    let bytes = reader.prefix(atom, 8 + 4 * 16)?;
    let brand = word(&bytes, 0)?;
    let name = tag_word(&brand).trim_end().to_owned();
    let mut compatible = Vec::new();
    for tag in bytes.get(8..)?.chunks_exact(4) {
        if tag != brand {
            let tag = tag_word(&word(tag, 0)?).trim_end().to_owned();
            if !tag.is_empty() && !compatible.contains(&tag) {
                compatible.push(tag);
            }
        }
    }
    reader.outline.fact("brand", name.as_str());
    media.brand = Some(if compatible.is_empty() {
        name
    } else {
        let compatible = compatible.join(", ");
        reader.outline.fact("compatible", compatible.as_str());
        format!("{name} ({compatible})")
    });
    Some(brand)
}

impl Movie {
    fn read(&mut self, reader: &mut Reader<'_>, atom: Atom, media: &mut Media) {
        let children = reader.children(atom, 0);
        // An edit's duration uses the movie timescale even if mvhd follows trak.
        let head = children
            .atoms
            .iter()
            .find(|child| &child.tag == b"mvhd")
            .and_then(|&child| reader.prefix(child, 32))
            .and_then(|head| clock(&head, true));
        if let Some(clock) = head {
            self.scale = clock.scale;
            media.length = clock.length;
            media.created = created(clock.created);
        }
        for child in children.atoms {
            reader.enter(child);
            match &child.tag {
                b"mvhd" => note_clock(reader, head),
                b"trak" if self.tracks.len() < super::MAX_TRACKS => {
                    if let Some(track) = track::read(reader, child, self.scale) {
                        self.tracks.push(track);
                    }
                }
                b"mvex" => self.fragments.read_defaults(reader, child),
                b"udta" | b"meta" => metadata::read(reader, child, media),
                _ => {}
            }
            reader.leave();
        }
    }
}

#[derive(Clone, Copy)]
struct Clock {
    scale: u32,
    length: Option<Time>,
    created: u64,
    language_at: usize,
}

fn clock(head: &[u8], movie: bool) -> Option<Clock> {
    let (created, scale_at, duration, language_at) = match head.first()? {
        0 => (
            u32_at(head, 4)?.into(),
            12,
            u64::from(u32_at(head, 16)?),
            20,
        ),
        1 => (u64_at(head, 4)?, 20, u64_at(head, 24)?, 32),
        _ => return None,
    };
    let scale = u32_at(head, scale_at)?;
    let unknown = if head.first() == Some(&0) {
        u64::from(u32::MAX)
    } else {
        u64::MAX
    };
    let length = (duration != unknown)
        .then(|| Time::new(duration, scale))
        .flatten();
    Some(Clock {
        scale,
        length,
        created: if movie { created } else { 0 },
        language_at,
    })
}

fn note_clock(reader: &mut Reader<'_>, clock: Option<Clock>) {
    if let Some(clock) = clock {
        reader.outline.fact("timescale", clock.scale);
        if let Some(length) = clock.length {
            reader.outline.fact("duration", length.ticks);
        }
    }
}

fn created(seconds: u64) -> Option<String> {
    if seconds == 0 {
        return None;
    }
    let unix = i64::try_from(i128::from(seconds) - 2_082_844_800).ok()?;
    let date = time::OffsetDateTime::from_unix_timestamp(unix).ok()?;
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02} UTC",
        date.year(),
        u8::from(date.month()),
        date.day(),
        date.hour(),
        date.minute()
    ))
}
