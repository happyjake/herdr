//! Fragment runs may supply values per sample or by default for the whole run.

use std::collections::HashMap;

use super::super::shown::MAX_STARTS;
use super::super::{Kind, Time};
use super::atom::{u32_at, u64_at};
use super::timing::{self, Sample};
use super::track::{sample_bit_rate, MovieTrack};
use super::{Atom, Reader};

#[derive(Default)]
pub(super) struct Fragments {
    defaults: HashMap<u32, Defaults>,
    tracks: Vec<Fragment>,
    fragmented: bool,
    stopped: bool,
}

#[derive(Clone, Copy, Default)]
struct Defaults {
    duration: Option<u32>,
    size: Option<u32>,
}

impl Defaults {
    fn or(self, defaults: Self) -> Self {
        Self {
            duration: self.duration.or(defaults.duration),
            size: self.size.or(defaults.size),
        }
    }
}

struct Fragment {
    header: Header,
    start: Option<u64>,
    runs: Vec<Run>,
}

struct Header {
    track: u32,
    defaults: Defaults,
    base: Option<u64>,
}

struct Run {
    atom: Atom,
    flags: u32,
    count: u32,
    at: u64,
    width: u64,
    data_offset: Option<i32>,
}

impl Fragments {
    pub(super) fn is_fragmented(&self) -> bool {
        self.fragmented
    }

    pub(super) fn read_defaults(&mut self, reader: &mut Reader<'_>, atom: Atom) {
        self.fragmented = true;
        for child in reader.children(atom, 0).atoms {
            reader.enter(child);
            if &child.tag == b"trex" {
                if let Some((id, defaults)) = trex(reader, child) {
                    reader.outline.fact("track", id);
                    self.defaults.insert(id, defaults);
                }
            }
            reader.leave();
        }
    }

    pub(super) fn read(&mut self, reader: &mut Reader<'_>, atom: Atom) {
        self.fragmented = true;
        let children = reader.children(atom, 0);
        self.stopped |= !children.complete;
        let mut first = true;
        for child in children.atoms {
            reader.enter(child);
            if &child.tag == b"traf" {
                if let Some(fragment) = fragment(reader, child, atom.start, first) {
                    self.tracks.push(fragment);
                } else {
                    self.stopped = true;
                }
                first = false;
            }
            reader.leave();
        }
    }

    /// Returns whether an indexed run ends outside the file.
    pub(super) fn apply(
        self,
        reader: &mut Reader<'_>,
        tracks: &mut [MovieTrack],
        complete: bool,
        movie_scale: u32,
    ) -> bool {
        let mut past_end = false;
        for track in tracks {
            let decode_ticks = track
                .decode_ticks
                .or_else(|| (track.samples == Some(0)).then_some(0));
            let mut assembled = Assembled {
                samples: track.initial.take(),
                bytes: track
                    .sample_bytes
                    .or_else(|| (track.samples == Some(0)).then_some(0)),
                coded_ticks: decode_ticks,
                next: decode_ticks,
                decode_end: decode_ticks,
                past_end: false,
            };
            let mut exhausted = self.stopped || !complete || track.id.is_none();
            if !exhausted {
                for fragment in self
                    .tracks
                    .iter()
                    .filter(|fragment| Some(fragment.header.track) == track.id)
                {
                    let trex = self
                        .defaults
                        .get(&fragment.header.track)
                        .copied()
                        .unwrap_or_default();
                    if assembled.append(reader, fragment, trex).is_none() {
                        exhausted = true;
                        break;
                    }
                }
            }
            past_end |= assembled.past_end;
            exhausted |= assembled.past_end;
            track.track.bit_rate = if exhausted {
                None
            } else {
                sample_bit_rate(assembled.bytes, assembled.coded_ticks, track.scale)
            };
            let edits = track.edits.as_ref();
            let edit_length = edits
                .filter(|edits| !edits.open_ended())
                .and_then(|edits| edits.length(movie_scale));
            track.track.length = if exhausted {
                None
            } else {
                edit_length.or_else(|| {
                    let end = Time::new(assembled.decode_end?, track.scale)?;
                    match edits.filter(|edits| edits.open_ended()) {
                        Some(edits) => edits.open_fragment_length(movie_scale, end),
                        None => Some(end),
                    }
                })
            };
            if let Kind::Video(picture) = &mut track.track.kind {
                if !exhausted && (!track.edit_list_seen || track.edits.is_some()) {
                    picture.shown = assembled.samples.and_then(|samples| {
                        timing::shown(samples, track.scale, movie_scale, edits, true)
                    });
                    if let Some(end) = picture
                        .shown
                        .as_ref()
                        .and_then(super::super::shown::Shown::end_ns)
                    {
                        // Composition offsets can outlast the decode clock.
                        track.track.length = edit_length.or_else(|| timing::ns_time(end));
                    }
                }
            }
        }
        past_end
    }
}

struct Assembled {
    samples: Option<Vec<Sample>>,
    bytes: Option<u64>,
    coded_ticks: Option<u64>,
    next: Option<u64>,
    decode_end: Option<u64>,
    past_end: bool,
}

impl Assembled {
    fn append(
        &mut self,
        reader: &mut Reader<'_>,
        fragment: &Fragment,
        defaults: Defaults,
    ) -> Option<()> {
        self.next = fragment.start.or(self.next);
        let defaults = fragment.header.defaults.or(defaults);
        let mut data_end = fragment.header.base;
        for run in &fragment.runs {
            let start = match run.data_offset {
                Some(offset) => fragment
                    .header
                    .base
                    .and_then(|base| base.checked_add_signed(i64::from(offset))),
                None => data_end,
            };
            let bytes = self.append_run(reader, run, defaults)?;
            data_end = start
                .zip(bytes)
                .and_then(|(start, bytes)| start.checked_add(bytes));
            self.past_end |= start.is_some_and(|start| start > reader.source.size)
                || data_end.is_some_and(|end| end > reader.source.size);
            self.bytes = add(self.bytes, bytes);
        }
        self.decode_end = self
            .decode_end
            .zip(self.next)
            .map(|(end, next)| end.max(next));
        Some(())
    }

    fn append_run(
        &mut self,
        reader: &mut Reader<'_>,
        run: &Run,
        defaults: Defaults,
    ) -> Option<Option<u64>> {
        if self
            .samples
            .as_ref()
            .is_some_and(|samples| run.count as usize > MAX_STARTS - samples.len())
        {
            self.samples = None;
        }
        if run.width == 0 && self.samples.is_none() {
            let count = u64::from(run.count);
            let ticks = defaults
                .duration
                .map(|duration| count * u64::from(duration));
            self.next = add(self.next, ticks);
            self.coded_ticks = add(self.coded_ticks, ticks);
            return Some(defaults.size.map(|size| count * u64::from(size)));
        }
        let data = reader.entries(run.atom, run.at, run.count, run.width)?;
        let mut bytes = Some(0u64);
        for i in 0..run.count as usize {
            let at = i * run.width as usize;
            let mut entry = data.get(at..at + run.width as usize)?;
            let duration = if run.flags & 0x100 != 0 {
                Some(take_word(&mut entry)?)
            } else {
                defaults.duration
            };
            let size = if run.flags & 0x200 != 0 {
                Some(take_word(&mut entry)?)
            } else {
                defaults.size
            };
            if run.flags & 0x400 != 0 {
                take_word(&mut entry)?;
            }
            let offset = if run.flags & 0x800 == 0 {
                0
            } else {
                let offset = take_word(&mut entry)?;
                if run.flags >> 24 == 0 {
                    i64::from(offset)
                } else {
                    i64::from(offset as i32)
                }
            };
            let sample = self
                .next
                .and_then(|next| i64::try_from(next).ok()?.checked_add(offset))
                .zip(duration)
                .map(|(start, duration)| Sample { start, duration });
            match (sample, &mut self.samples) {
                (Some(sample), Some(samples)) => samples.push(sample),
                (None, _) => self.samples = None,
                _ => {}
            }
            let ticks = duration.map(u64::from);
            self.next = add(self.next, ticks);
            self.coded_ticks = add(self.coded_ticks, ticks);
            bytes = add(bytes, size.map(u64::from));
        }
        Some(bytes)
    }
}

fn add(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    a?.checked_add(b?)
}

fn take_word(entry: &mut &[u8]) -> Option<u32> {
    let (word, rest) = entry.split_first_chunk::<4>()?;
    *entry = rest;
    Some(u32::from_be_bytes(*word))
}

fn trex(reader: &mut Reader<'_>, atom: Atom) -> Option<(u32, Defaults)> {
    let bytes = reader.bytes(atom, 0, 24)?;
    Some((
        u32_at(&bytes, 4)?,
        Defaults {
            duration: u32_at(&bytes, 12).filter(|&duration| duration > 0),
            size: u32_at(&bytes, 16).filter(|&size| size > 0),
        },
    ))
}

fn fragment(reader: &mut Reader<'_>, atom: Atom, moof: u64, first: bool) -> Option<Fragment> {
    let children = reader.children(atom, 0);
    let mut header = None;
    let mut start = None;
    let mut runs = Vec::new();
    let mut damaged = !children.complete;
    for child in children.atoms {
        reader.enter(child);
        match &child.tag {
            b"tfhd" => {
                header = tfhd(reader, child, moof, first);
                if let Some(header) = &header {
                    reader.outline.fact("track", header.track);
                }
            }
            b"tfdt" => {
                start = tfdt(reader, child);
                if let Some(start) = start {
                    reader.outline.fact("decode start", start);
                } else {
                    damaged = true;
                }
            }
            b"trun" => {
                if let Some(run) = trun(reader, child) {
                    reader.outline.fact("samples", run.count);
                    runs.push(run);
                } else {
                    damaged = true;
                }
            }
            _ => {}
        }
        reader.leave();
    }
    let header = header?;
    if damaged {
        return None;
    }
    reader.outline.fact("track", header.track);
    Some(Fragment {
        header,
        start,
        runs,
    })
}

fn tfdt(reader: &mut Reader<'_>, atom: Atom) -> Option<u64> {
    let bytes = reader.prefix(atom, 12)?;
    match bytes.first()? {
        0 => u32_at(&bytes, 4).map(u64::from),
        1 => u64_at(&bytes, 4),
        _ => None,
    }
}

fn tfhd(reader: &mut Reader<'_>, atom: Atom, moof: u64, first: bool) -> Option<Header> {
    let bytes = reader.prefix(atom, 32)?;
    let flags = u32_at(&bytes, 0)?;
    let track = u32_at(&bytes, 4)?;
    let base = if flags & 1 != 0 {
        Some(u64_at(&bytes, 8)?)
    } else {
        (first || flags & 0x020000 != 0).then_some(moof)
    };
    let mut at = 8 + if flags & 1 != 0 { 8 } else { 0 } + if flags & 2 != 0 { 4 } else { 0 };
    let mut defaults = Defaults::default();
    if flags & 8 != 0 {
        defaults.duration = Some(u32_at(&bytes, at)?);
        at += 4;
    }
    if flags & 16 != 0 {
        defaults.size = Some(u32_at(&bytes, at)?);
        at += 4;
    }
    if flags & 32 != 0 {
        at += 4;
    }
    (at <= bytes.len()).then_some(Header {
        track,
        defaults,
        base,
    })
}

fn trun(reader: &mut Reader<'_>, atom: Atom) -> Option<Run> {
    let head = reader.prefix(atom, 12)?;
    let flags = u32_at(&head, 0)?;
    if flags >> 24 > 1 {
        return None;
    }
    let count = u32_at(&head, 4)?;
    let at = 8 + u64::from((flags & 5).count_ones()) * 4;
    let width = u64::from((flags & 0xf00).count_ones()) * 4;
    let data_offset = if flags & 1 != 0 {
        Some(u32_at(&head, 8)? as i32)
    } else {
        None
    };
    (at.checked_add(u64::from(count) * width)? <= atom.len()).then_some(Run {
        atom,
        flags,
        count,
        at,
        width,
        data_offset,
    })
}
