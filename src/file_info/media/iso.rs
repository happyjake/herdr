//! MP4, QuickTime and M4A. Walk the boxes by offset and leave media data alone.

mod atom;
mod fragments;
mod index;
mod metadata;
mod sample;
mod timing;
mod track;

#[cfg(test)]
mod tests;

use std::collections::HashSet;

use super::super::{Malformed, Source};
use super::{Kind, Media, Outline, Problem, Time, UnreadTracks};
use crate::api::schema::FormatInfo;
use atom::{tag_word, u32_at, u64_at, word, Atom, Reader, Tag};
use fragments::Fragments;
use track::MovieTrack;

const MAX_TOP_BOXES: usize = 8192;

#[derive(Default)]
struct Movie {
    tracks: Vec<MovieTrack>,
    scale: u32,
    fragments: Fragments,
}

pub(in super::super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let mut reader = Reader::new(source);
    let top = reader.boxes(0, reader.source.size, MAX_TOP_BOXES);
    let has_fragments = top.atoms.iter().any(|atom| &atom.tag == b"moof");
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
                movie.read(&mut reader, atom, &mut media, has_fragments);
            }
            b"moof" => movie.fragments.read(&mut reader, atom),
            b"udta" | b"meta" => metadata::read(&mut reader, atom, &mut media),
            _ => {}
        }
        reader.leave();
    }

    let fragmented = movie.fragments.is_fragmented();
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
        let mut indexed_past_end = movie.tracks.iter().any(|track| track.past_end);
        if fragmented {
            indexed_past_end |=
                movie
                    .fragments
                    .apply(&mut reader, &mut movie.tracks, top.complete, movie.scale);
        } else if mdat_at
            .zip(moov_at)
            .is_some_and(|(data, index)| data < index)
        {
            media.problems.push(Problem::index_at_the_end());
        }
        let indexed_without_data = top.complete
            && mdat_at.is_none()
            && movie
                .tracks
                .iter()
                .any(|track| track.sample_bytes.is_some_and(|bytes| bytes > 0));
        if indexed_without_data {
            for track in &mut movie.tracks {
                if let Kind::Video(picture) = &mut track.track.kind {
                    picture.shown = None;
                }
            }
        }
        if short.is_none() && (indexed_past_end || indexed_without_data) {
            media.problems.push(Problem::cut_short(
                "The index names samples past the end of the file.",
            ));
        }
    }

    let last = movie
        .tracks
        .iter()
        .filter_map(|track| {
            let Kind::Video(picture) = &track.track.kind else {
                return None;
            };
            let shown = picture.shown.as_ref()?;
            let last = shown.last_ns()?;
            // Without an edit, a reordered last picture can carry a gap
            // between earlier decode times. The final decode interval is
            // the closing frame interval when the header gives no usable end.
            let end = track
                .final_decode_interval
                .and_then(timing::time_ns)
                .and_then(|interval| last.checked_add(interval))
                .or_else(|| shown.end_ns());
            Some((last, end))
        })
        .max();
    let length = media.length.or_else(|| {
        movie
            .tracks
            .iter()
            .filter_map(|track| track.track.length)
            .max_by_key(|length| length.milliseconds())
    });
    if let (Some((last, end)), Some(length)) = (last, length.and_then(timing::time_ns)) {
        if length <= last {
            media.length = end.and_then(timing::ns_time);
            if media.length.is_none() {
                for track in &mut movie.tracks {
                    if track
                        .track
                        .length
                        .and_then(timing::time_ns)
                        .is_some_and(|end| end <= last)
                    {
                        track.track.length = None;
                    }
                }
            }
        }
    }

    let mut video_indexes = Vec::new();
    let mut video_index = 0;
    for track in &movie.tracks {
        if matches!(track.track.kind, Kind::Video(_)) {
            if track.track.codec.name == "HEVC" && track.track.codec.tag.as_deref() == Some("hev1")
            {
                video_indexes.push(video_index);
            }
            video_index += 1;
        }
    }
    if !video_indexes.is_empty() {
        media.problems.push(Problem::refused_tag(&video_indexes));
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
        (Some(b"qt  ") | None, false, true) => "QuickTime sound",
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
    fn read(
        &mut self,
        reader: &mut Reader<'_>,
        atom: Atom,
        media: &mut Media,
        has_fragments: bool,
    ) {
        let children = reader.children(atom, 0);
        let count = children
            .atoms
            .iter()
            .filter(|child| &child.tag == b"trak")
            .count();
        let complete = children.complete;
        let fragmented = has_fragments || children.atoms.iter().any(|child| &child.tag == b"mvex");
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
        let mut chapters = HashSet::new();
        for &track in children.atoms.iter().filter(|child| &child.tag == b"trak") {
            track::chapter_references(reader, track, &mut chapters);
        }
        for child in children.atoms {
            reader.enter(child);
            match &child.tag {
                b"mvhd" => note_clock(reader, head),
                b"trak" => {
                    if let Some(track) =
                        track::read(reader, child, self.scale, fragmented, &chapters)
                    {
                        self.tracks.push(track);
                    }
                }
                b"mvex" => self.fragments.read_defaults(reader, child),
                b"udta" | b"meta" => metadata::read(reader, child, media),
                _ => {}
            }
            reader.leave();
        }
        if !complete {
            media.unread_tracks = Some(UnreadTracks::Unknown);
        } else if self.tracks.len() < count {
            media.unread_tracks = Some(UnreadTracks::Counted(count as u64));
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
