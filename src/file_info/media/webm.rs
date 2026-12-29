//! WebM and Matroska metadata, read from their EBML container.

mod blocks;
mod ebml;
mod metadata;
mod track;
mod visibility;

use super::super::{Malformed, Source};
use super::shown::Shown;
use super::{Kind, Media, Problem, UnreadTracks, MAX_TRACKS};
use crate::api::schema::{FormatInfo, InfoPart};

use ebml::{
    Cursor, Element, Reader, ATTACHMENTS, CHAPTERS, CLUSTER, CRC, CUES, HEADER, INFO, SEEK_HEAD,
    SEGMENT, TAGS, TRACKS, VOID,
};
use metadata::{ns_time, Tags, DEFAULT_SCALE};

pub(in super::super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let size = source.size;
    let mut reader = Reader::new(source);
    let mut root = Cursor { at: 0, end: size };
    let header = reader
        .next(&mut root)?
        .filter(|element| element.id == HEADER)
        .ok_or(Malformed)?;
    let brand = doc_type(&mut reader, header);
    let matroska = brand.as_deref() == Some("matroska");
    let webm = brand.as_deref() == Some("webm");
    let mut media = Media {
        brand,
        ..Media::default()
    };
    media.structure.enter("EBML", header.at, header.size());
    if let Some(brand) = &media.brand {
        media.structure.fact("DocType", brand.as_str());
    }
    media.structure.leave();

    let segment = loop {
        let element = reader.next(&mut root)?.ok_or(Malformed)?;
        match element.id {
            SEGMENT => break element,
            VOID => {
                media.structure.enter("Void", element.at, element.size());
                media.structure.leave();
            }
            CRC => {}
            _ => return Err(Malformed),
        }
    };
    media.structure.enter("Segment", segment.at, segment.size());
    unknown_size(&mut media, segment);
    let mut segment_data = Segment::default();
    segment_data.read(&mut reader, segment, &mut media);
    media.structure.leave();
    if segment_data.tracks.is_empty() {
        return Err(Malformed);
    }
    let container = if matroska {
        "Matroska"
    } else if webm {
        "WebM"
    } else {
        "EBML"
    };
    let kind = if segment_data
        .tracks
        .iter()
        .any(|entry| matches!(entry.track.kind, Kind::Video(_)))
    {
        "video"
    } else {
        "sound"
    };
    media.title = format!("{container} {kind}");
    if matroska {
        media.problems.push(Problem::refused_format("Matroska"));
    }
    if reader.cut_short {
        media.problems.push(Problem::cut_short(
            "An EBML element extends past the end of the file.",
        ));
    }
    segment_data.finish(&mut media, webm);
    let has_length = media.length.is_some();
    let mut info = media.into_info(reader.source)?;
    if !has_length {
        // A per-track tag can describe a track even when the Segment has no
        // duration and we could not reach the end of its block stream.
        if let Some(facts) = &mut info.media {
            facts.duration_ms = None;
        }
        for part in &mut info.parts {
            if let InfoPart::Rows {
                title: Some(title),
                rows,
            } = part
            {
                match title.as_str() {
                    "Picture" | "Sound" => rows.retain(|row| row.label != "Length"),
                    "File" => rows.retain(|row| row.label != "Bit rate"),
                    _ => {}
                }
            }
        }
    }
    Ok(info)
}

fn doc_type(reader: &mut Reader<'_>, header: Element) -> Option<String> {
    let mut fields = header.children();
    while let Ok(Some(field)) = reader.next(&mut fields) {
        if field.id == 0x4282 {
            return field.text(reader);
        }
    }
    None
}

fn unknown_size(media: &mut Media, element: Element) {
    if element.declared.is_none() {
        media.structure.fact("Size field", "unknown");
    }
}

#[derive(Default)]
struct Segment {
    info: metadata::Info,
    tags: Tags,
    tracks: Vec<track::Entry>,
    track_entries: u64,
    walk: blocks::Walk,
}

impl Segment {
    fn read(&mut self, reader: &mut Reader<'_>, element: Element, media: &mut Media) {
        let mut fields = element.children();
        let mut cues = false;
        let ended = loop {
            let child = match reader.next(&mut fields) {
                Ok(Some(child)) => child,
                Ok(None) => break element.complete() || element.declared.is_none(),
                Err(_) => break false,
            };
            if matches!(child.id, HEADER | SEGMENT) && element.declared.is_none() {
                break true;
            }
            match child.id {
                CLUSTER => {
                    let cluster = self.walk.cluster(reader, child);
                    let size = if child.declared.is_none() {
                        cluster.end.unwrap_or(child.data) - child.at
                    } else {
                        child.size()
                    };
                    media.structure.enter("Cluster", child.at, size);
                    unknown_size(media, child);
                    if let Some(timestamp) = cluster.timestamp {
                        media.structure.fact("Timestamp", timestamp);
                    }
                    if let Some(count) = cluster.blocks {
                        media.structure.fact("Blocks", count);
                    }
                    media.structure.leave();
                    let Some(end) = cluster.end else { break false };
                    fields.at = end;
                }
                INFO => {
                    media.structure.enter("Info", child.at, child.size());
                    self.info.read(reader, child, media);
                    media.structure.leave();
                }
                TRACKS => {
                    media.structure.enter("Tracks", child.at, child.size());
                    self.tracks(reader, child, media);
                    media.structure.leave();
                }
                TAGS => {
                    media.structure.enter("Tags", child.at, child.size());
                    self.tags.read(reader, child, media);
                    media.structure.leave();
                }
                SEEK_HEAD | CUES | CHAPTERS | ATTACHMENTS | VOID => {
                    let name = match child.id {
                        SEEK_HEAD => "SeekHead",
                        CUES => "Cues",
                        CHAPTERS => "Chapters",
                        ATTACHMENTS => "Attachments",
                        _ => "Void",
                    };
                    cues |= child.id == CUES;
                    media.structure.enter(name, child.at, child.size());
                    media.structure.leave();
                }
                CRC => {}
                _ if element.declared.is_none() => break false,
                _ => {}
            }
            if child.declared.is_none() && child.id != CLUSTER {
                break false;
            }
        };
        if ended && !cues {
            media.structure.fact("Cues", "absent");
        }
        self.walk.complete &= ended && !reader.cut_short;
    }

    fn tracks(&mut self, reader: &mut Reader<'_>, element: Element, media: &mut Media) {
        let mut fields = element.children();
        while let Ok(Some(track)) = reader.next(&mut fields) {
            if track.id != 0xae {
                continue;
            }
            self.track_entries += 1;
            if let Some(entry) = (self.tracks.len() < MAX_TRACKS)
                .then(|| track::read(reader, track, &mut media.structure))
                .flatten()
            {
                if let Some((number, codec)) = entry.number.zip(entry.visibility) {
                    self.walk.video_codecs.insert(number, codec);
                }
                self.tracks.push(entry);
            }
        }
        if fields.at != fields.end || !element.complete() {
            media.unread_tracks = Some(UnreadTracks::Unknown);
        } else if self.track_entries > self.tracks.len() as u64
            && !matches!(media.unread_tracks, Some(UnreadTracks::Unknown))
        {
            media.unread_tracks = Some(UnreadTracks::Counted(self.track_entries));
        }
    }

    fn finish(mut self, media: &mut Media, webm: bool) {
        let scale = self.info.scale.unwrap_or(DEFAULT_SCALE);
        let mut end = Some(0i128);
        for mut entry in self.tracks {
            let stats = self.tags.stats(entry.uid);
            entry.track.length = stats.length;
            entry.track.bytes = stats.bytes;
            entry.track.bit_rate = stats.bit_rate;
            if let Kind::Video(picture) = &mut entry.track.kind {
                picture.shown = stats.frames.map(Shown::counted);
                if webm
                    && !matches!(
                        entry.track.codec.tag.as_deref(),
                        Some("V_VP8" | "V_VP9" | "V_AV1")
                    )
                {
                    let name = super::clip(&entry.track.codec.name);
                    media.problems.push(Problem::refused_format(&name));
                }
            }

            if let Some(samples) = entry
                .number
                .filter(|_| self.walk.complete)
                .and_then(|number| self.walk.tracks.remove(&number))
            {
                let (frames, bytes) = blocks::totals(&samples, entry.visibility.is_some());
                entry.track.bytes = bytes.or(entry.track.bytes);
                let picture = matches!(entry.track.kind, Kind::Video(_));
                let timing = frames
                    .and_then(|frames| {
                        blocks::timing(
                            samples,
                            frames,
                            scale,
                            entry.default_ns,
                            entry.delay_ns,
                            picture,
                        )
                    })
                    .unwrap_or_default();
                entry.track.length = entry.track.length.or_else(|| ns_time(timing.length_ns?));
                end = end.zip(timing.end_ns).map(|(end, next)| end.max(next));
                if let Kind::Video(picture) = &mut entry.track.kind {
                    picture.shown = timing.shown;
                    if let Some(rate) = picture
                        .shown
                        .as_ref()
                        .and_then(Shown::rate)
                        .filter(|rate| rate.uneven.is_some())
                    {
                        media.problems.push(Problem::uneven_frames(rate));
                    }
                }
            }
            media.tracks.push(entry.track);
        }
        media.length = self.info.length().or_else(|| {
            if self.walk.complete && self.walk.tracks.is_empty() {
                end.and_then(ns_time)
            } else {
                None
            }
        });
        self.info.finish(media);
    }
}
