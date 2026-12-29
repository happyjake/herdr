//! Fragment runs can use a value per sample or a default for the whole run.

use std::collections::HashMap;

use super::super::{Kind, Time};
use super::atom::{u32_at, u64_at};
use super::track::MovieTrack;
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

struct Fragment {
    track: u32,
    start: Option<u64>,
    defaults: Defaults,
    runs: Run,
}

#[derive(Default)]
struct Run {
    samples: u64,
    duration: Quantity,
    bytes: Quantity,
}

#[derive(Default)]
struct Quantity {
    explicit: u64,
    /// Samples that use tfhd or trex instead of a per-sample value.
    defaults: u64,
}

impl Quantity {
    fn total(&self, default: Option<u32>) -> Option<u64> {
        if self.defaults == 0 {
            return Some(self.explicit);
        }
        self.explicit
            .checked_add(self.defaults.checked_mul(u64::from(default?))?)
    }

    fn add(&mut self, other: Self) -> Option<()> {
        self.explicit = self.explicit.checked_add(other.explicit)?;
        self.defaults = self.defaults.checked_add(other.defaults)?;
        Some(())
    }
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
        for child in children.atoms {
            reader.enter(child);
            if &child.tag == b"traf" {
                if let Some(fragment) = fragment(reader, child) {
                    self.tracks.push(fragment);
                } else {
                    self.stopped = true;
                }
            }
            reader.leave();
        }
    }

    pub(super) fn apply(self, tracks: &mut [MovieTrack], complete: bool) {
        for track in tracks {
            let mut samples = track.samples;
            let mut bytes = track.track.bytes;
            let mut end = Some(track.media_duration.unwrap_or(0));
            let mut next = end;
            for fragment in self
                .tracks
                .iter()
                .filter(|fragment| Some(fragment.track) == track.id)
            {
                let defaults = self
                    .defaults
                    .get(&fragment.track)
                    .copied()
                    .unwrap_or_default();
                samples = samples.and_then(|samples| samples.checked_add(fragment.runs.samples));
                bytes = bytes
                    .zip(
                        fragment
                            .runs
                            .bytes
                            .total(fragment.defaults.size.or(defaults.size)),
                    )
                    .and_then(|(before, added)| before.checked_add(added));
                let duration = fragment
                    .runs
                    .duration
                    .total(fragment.defaults.duration.or(defaults.duration));
                next = fragment
                    .start
                    .or(next)
                    .zip(duration)
                    .and_then(|(start, length)| start.checked_add(length));
                end = end.zip(next).map(|(end, next)| end.max(next));
            }
            let exhausted = self.stopped || !complete || track.id.is_none();
            track.track.bytes = if exhausted { None } else { bytes };
            if let Kind::Video(picture) = &mut track.track.kind {
                picture.frames = if exhausted { None } else { samples };
                picture.rate = None;
                picture.times.clear();
            }
            if !track.edited {
                track.track.length = if exhausted {
                    None
                } else {
                    end.and_then(|end| Time::new(end, track.scale))
                };
            }
        }
    }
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

fn fragment(reader: &mut Reader<'_>, atom: Atom) -> Option<Fragment> {
    let children = reader.children(atom, 0);
    let mut header = None;
    let mut start = None;
    let mut runs = Some(Run::default());
    for child in children.atoms {
        reader.enter(child);
        match &child.tag {
            b"tfhd" => {
                header = tfhd(reader, child);
                if let Some((track, _)) = header {
                    reader.outline.fact("track", track);
                }
            }
            b"tfdt" => {
                start = tfdt(reader, child);
                if let Some(start) = start {
                    reader.outline.fact("decode start", start);
                }
            }
            b"trun" => {
                let run = trun(reader, child);
                if let Some(run) = &run {
                    reader.outline.fact("samples", run.samples);
                }
                runs = runs.zip(run).and_then(|(mut total, run)| {
                    total.samples = total.samples.checked_add(run.samples)?;
                    total.duration.add(run.duration)?;
                    total.bytes.add(run.bytes)?;
                    Some(total)
                });
            }
            _ => {}
        }
        reader.leave();
    }
    let (track, defaults) = header?;
    if !children.complete {
        return None;
    }
    reader.outline.fact("track", track);
    Some(Fragment {
        track,
        start,
        defaults,
        runs: runs?,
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

fn tfhd(reader: &mut Reader<'_>, atom: Atom) -> Option<(u32, Defaults)> {
    let bytes = reader.prefix(atom, 32)?;
    let flags = u32_at(&bytes, 0)?;
    let track = u32_at(&bytes, 4)?;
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
    (at <= bytes.len()).then_some((track, defaults))
}

fn trun(reader: &mut Reader<'_>, atom: Atom) -> Option<Run> {
    let head = reader.bytes(atom, 0, 8)?;
    let flags = u32_at(&head, 0)?;
    let count = u32_at(&head, 4)?;
    let at = 8 + u64::from((flags & 5).count_ones()) * 4;
    let width = u64::from((flags & 0xf00).count_ones()) * 4;
    let mut run = Run {
        samples: count.into(),
        ..Run::default()
    };
    if flags & 0x100 == 0 {
        run.duration.defaults = count.into();
    }
    if flags & 0x200 == 0 {
        run.bytes.defaults = count.into();
    }
    if at.checked_add(u64::from(count) * width)? > atom.len() {
        return None;
    }
    if count == 0 || flags & 0x300 == 0 {
        return Some(run);
    }
    for entry in reader
        .entries(atom, at, count, width)?
        .chunks_exact(width as usize)
    {
        let mut at = 0;
        if flags & 0x100 != 0 {
            run.duration.explicit += u64::from(u32_at(entry, 0)?);
            at += 4;
        }
        if flags & 0x200 != 0 {
            run.bytes.explicit += u64::from(u32_at(entry, at)?);
        }
    }
    Some(run)
}
