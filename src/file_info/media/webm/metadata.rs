//! Segment metadata and statistics carried in Matroska tags.

use std::collections::HashMap;

use super::super::{Media, Time, MAX_TAGS, MAX_TRACKS};
use super::ebml::{Element, Reader};

pub(super) const DEFAULT_SCALE: u64 = 1_000_000;
pub(super) const NS_PER_SECOND: u32 = 1_000_000_000;

pub(super) fn ns_time(ns: i128) -> Option<Time> {
    Time::new(u64::try_from(ns).ok()?, NS_PER_SECOND)
}

#[derive(Default)]
pub(super) struct Info {
    pub(super) scale: Option<u64>,
    pub(super) duration: Option<f64>,
    writer: Option<String>,
    muxer: Option<String>,
    created: Option<String>,
    title: Option<String>,
}

impl Info {
    pub(super) fn read(&mut self, reader: &mut Reader<'_>, element: Element, media: &mut Media) {
        let mut fields = element.children();
        while let Ok(Some(field)) = reader.next(&mut fields) {
            match field.id {
                0x2ad7b1 => self.scale = field.uint(reader).filter(|&ns| ns > 0).or(self.scale),
                0x4489 => {
                    self.duration = field
                        .float(reader)
                        .filter(|&ticks| ticks > 0.0)
                        .or(self.duration)
                }
                0x5741 => self.writer = field.text(reader).or(self.writer.take()),
                0x4d80 => self.muxer = field.text(reader).or(self.muxer.take()),
                0x4461 => {
                    self.created = field.signed(reader).and_then(date).or(self.created.take())
                }
                0x7ba9 => self.title = field.text(reader).or(self.title.take()),
                _ => {}
            }
        }
        media
            .structure
            .fact("Timestamp scale (ns)", self.scale.unwrap_or(DEFAULT_SCALE));
        if let Some(length) = self.length() {
            media.structure.fact("Duration", length.words());
        }
        media.writer = match (&self.writer, &self.muxer) {
            (Some(writer), Some(muxer)) if writer != muxer => {
                Some(format!("{writer} (muxed by {muxer})"))
            }
            _ => self.writer.clone().or_else(|| self.muxer.clone()),
        };
        media.created.clone_from(&self.created);
    }

    pub(super) fn length(&self) -> Option<Time> {
        let ns = (self.duration? * self.scale.unwrap_or(DEFAULT_SCALE) as f64).round();
        (ns >= 1.0 && ns < u64::MAX as f64)
            .then(|| Time::new(ns as u64, NS_PER_SECOND))
            .flatten()
    }

    pub(super) fn finish(self, media: &mut Media) {
        if let Some(title) = self.title {
            media.tags.retain(|(name, _)| name != "Title");
            media.tags.insert(0, ("Title".into(), title));
            media.tags.truncate(MAX_TAGS);
        }
        // ffmpeg writes the same value as WritingApp and a global ENCODER tag.
        media
            .tags
            .retain(|(name, value)| name != "Encoder" || Some(value) != self.writer.as_ref());
    }
}

fn date(offset_ns: i64) -> Option<String> {
    let jan_2001 = 978_307_200 * i128::from(NS_PER_SECOND);
    let date =
        time::OffsetDateTime::from_unix_timestamp_nanos(jan_2001 + i128::from(offset_ns)).ok()?;
    Some(format!(
        "{} {:02}:{:02}:{:02} UTC",
        date.date(),
        date.hour(),
        date.minute(),
        date.second()
    ))
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TrackStats {
    pub(super) frames: Option<u64>,
    pub(super) bytes: Option<u64>,
    pub(super) bit_rate: Option<u64>,
    pub(super) length: Option<Time>,
}

#[derive(Default)]
pub(super) struct Tags(HashMap<u64, TrackStats>);

impl Tags {
    pub(super) fn read(&mut self, reader: &mut Reader<'_>, element: Element, media: &mut Media) {
        let mut tags = element.children();
        let mut total = 0u64;
        while let Ok(Some(tag)) = reader.next(&mut tags) {
            if tag.id == 0x7373 {
                total += 1;
                self.tag(reader, tag, media);
            }
        }
        media.structure.fact("Tags", total);
    }

    fn tag(&mut self, reader: &mut Reader<'_>, element: Element, media: &mut Media) {
        let mut fields = element.children();
        let mut targets = Targets::default();
        let mut tags = Vec::new();
        while let Ok(Some(field)) = reader.next(&mut fields) {
            match field.id {
                0x63c0 => targets.read(reader, field),
                0x67c8 => simple_tags(reader, field, &mut tags, 0),
                _ => {}
            }
        }

        if !targets.track_target && !targets.non_track {
            for (name, value) in tags {
                if media.tags.len() == MAX_TAGS {
                    break;
                }
                if is_stat(&name) || name.starts_with("_STATISTICS_") {
                    continue;
                }
                media.tags.push((tag_label(&name).into(), value));
            }
        } else if !targets.tracks.is_empty() && !targets.non_track {
            let stated = TrackStats::read(&tags);
            if stated.is_empty() {
                return;
            }
            media.structure.enter("Tag", element.at, element.size());
            for uid in targets.tracks {
                media.structure.fact("Track UID", uid);
                if self.0.len() < MAX_TRACKS || self.0.contains_key(&uid) {
                    self.0.entry(uid).or_default().include(stated);
                }
            }
            if let Some(length) = stated.length {
                media.structure.fact("Duration", length.words());
            }
            for (label, value) in [
                ("Frames", stated.frames),
                ("Bytes", stated.bytes),
                ("Bits per second", stated.bit_rate),
            ] {
                if let Some(value) = value {
                    media.structure.fact(label, value);
                }
            }
            media.structure.leave();
        }
    }

    pub(super) fn stats(&self, uid: Option<u64>) -> TrackStats {
        let mut stats = uid
            .and_then(|uid| self.0.get(&uid))
            .copied()
            .unwrap_or_default();
        if let Some(&all) = self.0.get(&0) {
            stats.include(all);
        }
        stats
    }
}

impl TrackStats {
    fn read(tags: &[(String, String)]) -> Self {
        let mut stats = Self::default();
        for (name, value) in tags {
            match name.as_str() {
                "NUMBER_OF_FRAMES" => {
                    stats.frames = stats.frames.or_else(|| value.trim().parse().ok())
                }
                "NUMBER_OF_BYTES" => {
                    stats.bytes = stats.bytes.or_else(|| value.trim().parse().ok())
                }
                "BPS" => stats.bit_rate = stats.bit_rate.or_else(|| value.trim().parse().ok()),
                "DURATION" => stats.length = stats.length.or_else(|| tag_duration(value)),
                _ => {}
            }
        }
        stats
    }

    fn is_empty(self) -> bool {
        self.frames.is_none()
            && self.bytes.is_none()
            && self.bit_rate.is_none()
            && self.length.is_none()
    }

    fn include(&mut self, other: Self) {
        self.frames = self.frames.or(other.frames);
        self.bytes = self.bytes.or(other.bytes);
        self.bit_rate = self.bit_rate.or(other.bit_rate);
        self.length = self.length.or(other.length);
    }
}

#[derive(Default)]
struct Targets {
    tracks: Vec<u64>,
    track_target: bool,
    non_track: bool,
}

impl Targets {
    fn read(&mut self, reader: &mut Reader<'_>, element: Element) {
        let mut fields = element.children();
        while let Ok(Some(field)) = reader.next(&mut fields) {
            match field.id {
                0x63c5 => {
                    // A zero TrackUID applies to all tracks, not to the whole file.
                    self.track_target = true;
                    if self.tracks.len() < MAX_TRACKS {
                        self.tracks.extend(field.uint(reader));
                    }
                }
                0x63c4 | 0x63c6 | 0x63c9 => self.non_track = true,
                _ => {}
            }
        }
    }
}

fn simple_tags(
    reader: &mut Reader<'_>,
    element: Element,
    tags: &mut Vec<(String, String)>,
    depth: u8,
) {
    if depth == 4 || tags.len() >= MAX_TAGS {
        return;
    }
    let mut fields = element.children();
    let (mut name, mut value) = (None, None);
    let mut nested = Vec::new();
    while let Ok(Some(field)) = reader.next(&mut fields) {
        match field.id {
            0x45a3 => name = field.text(reader),
            0x4487 => value = field.text(reader),
            0x67c8 if nested.len() < MAX_TAGS => nested.push(field),
            _ => {}
        }
    }
    if let Some(pair) = name.zip(value) {
        tags.push(pair);
    }
    for field in nested {
        simple_tags(reader, field, tags, depth + 1);
    }
}

fn is_stat(name: &str) -> bool {
    matches!(
        name,
        "NUMBER_OF_FRAMES" | "NUMBER_OF_BYTES" | "BPS" | "DURATION"
    )
}

fn tag_label(name: &str) -> &str {
    match name {
        "TITLE" => "Title",
        "ARTIST" => "Artist",
        "ALBUM" => "Album",
        "COMPOSER" => "Composer",
        "COMMENT" => "Comment",
        "COPYRIGHT" => "Copyright",
        "DATE_RELEASED" => "Released",
        "DESCRIPTION" => "Description",
        "ENCODER" => "Encoder",
        "GENRE" => "Genre",
        _ => name,
    }
}

fn tag_duration(value: &str) -> Option<Time> {
    let (hours, rest) = value.trim().split_once(':')?;
    let (minutes, seconds) = rest.split_once(':')?;
    let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let hours = hours.parse::<u64>().ok()?;
    let minutes = minutes.parse::<u64>().ok().filter(|&n| n < 60)?;
    let seconds = seconds.parse::<u64>().ok().filter(|&n| n < 60)?;
    if fraction.len() > 9 {
        return None;
    }
    let subsecond = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u32>().ok()? * 10u32.pow(9 - fraction.len() as u32)
    };
    let whole = hours
        .checked_mul(3600)?
        .checked_add(minutes * 60 + seconds)?;
    let ns = whole
        .checked_mul(u64::from(NS_PER_SECOND))?
        .checked_add(u64::from(subsecond))?;
    Time::new(ns, NS_PER_SECOND)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_are_read_as_nanoseconds() {
        assert_eq!(
            tag_duration("01:02:03.004000001"),
            Time::new(3_723_004_000_001, NS_PER_SECOND)
        );
        assert_eq!(
            tag_duration("00:00:00.9"),
            Time::new(900_000_000, NS_PER_SECOND)
        );
        assert_eq!(tag_duration("00:00:99.2"), None);
        assert_eq!(tag_duration("999999999999999999:59:59"), None);
    }
}
