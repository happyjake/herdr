use super::super::shown::{Shown, MAX_STARTS};
use super::super::Time;
use super::atom::{u32_at, u64_at};
use super::{Atom, Reader};

const NS_PER_SECOND: u64 = 1_000_000_000;

#[derive(Clone, Copy)]
pub(super) struct Sample {
    pub(super) start: i64,
    pub(super) duration: u32,
}

#[derive(Clone, Copy)]
pub(super) struct Sizes {
    pub(super) frames: u64,
    pub(super) bytes: Option<u64>,
}

#[derive(Default)]
pub(super) struct Tables {
    pub(super) sizes: Option<Sizes>,
    decode: Option<Decode>,
    composition: Option<Atom>,
    pub(super) index: super::index::Index,
}

impl Tables {
    pub(super) fn read(&mut self, reader: &mut Reader<'_>, atom: Atom) {
        self.index.note(atom);
        match &atom.tag {
            b"stsz" | b"stz2" => {
                self.sizes = sizes(reader, atom);
                if let Some(sizes) = self.sizes {
                    reader.outline.fact("samples", sizes.frames);
                    if let Some(bytes) = sizes.bytes {
                        reader.outline.fact("sample bytes", bytes);
                    }
                }
            }
            b"stts" => self.decode = Decode::read(reader, atom),
            b"ctts" => self.composition = Some(atom),
            _ => {}
        }
    }

    pub(super) fn count_without_composition(&self) -> Option<u64> {
        if self.composition.is_some() {
            return None;
        }
        self.sizes.map(|size| size.frames)
    }

    pub(super) fn decode_ticks(&self) -> Option<u64> {
        self.decode.as_ref().map(|decode| decode.ticks)
    }

    pub(super) fn samples(&self, reader: &mut Reader<'_>) -> Option<Vec<Sample>> {
        let decode = self.decode.as_ref()?;
        if decode.frames > MAX_STARTS as u64
            || self
                .sizes
                .is_some_and(|sizes| sizes.frames != decode.frames)
        {
            return None;
        }
        let mut samples = Vec::with_capacity(usize::try_from(decode.frames).ok()?);
        let mut next = 0_i64;
        for &(count, duration) in &decode.runs {
            for _ in 0..count {
                samples.push(Sample {
                    start: next,
                    duration,
                });
                next = next.checked_add(i64::from(duration))?;
            }
        }
        if let Some(atom) = self.composition {
            composition(reader, atom, &mut samples)?;
        }
        Some(samples)
    }
}

fn sizes(reader: &mut Reader<'_>, atom: Atom) -> Option<Sizes> {
    let head = reader.bytes(atom, 0, 12)?;
    let count = u32_at(&head, 8)?;
    let frames = u64::from(count);
    let bits = if &atom.tag == b"stsz" {
        let fixed = u64::from(u32_at(&head, 4)?);
        if fixed != 0 {
            return Some(Sizes {
                frames,
                bytes: Some(frames * fixed),
            });
        }
        32
    } else {
        let bits = *head.get(7)?;
        if !matches!(bits, 4 | 8 | 16) {
            return None;
        }
        bits
    };
    let len = (frames * u64::from(bits)).div_ceil(8);
    if len > atom.len() - 12 {
        return None;
    }
    // A complete size table still gives a sample count when its total would
    // take more than one budgeted read.
    let bytes = reader
        .bytes(atom, 12, len)
        .map(|bytes| total_bytes(&bytes, bits, count));
    Some(Sizes { frames, bytes })
}

fn total_bytes(bytes: &[u8], bits: u8, count: u32) -> u64 {
    match bits {
        4 => bytes
            .iter()
            .flat_map(|&byte| [byte >> 4, byte & 15])
            .take(count as usize)
            .map(u64::from)
            .sum(),
        8 => bytes.iter().copied().map(u64::from).sum(),
        16 => bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&size| u64::from(u16::from_be_bytes(size)))
            .sum(),
        _ => bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&size| u64::from(u32::from_be_bytes(size)))
            .sum(),
    }
}

#[derive(Default)]
struct Decode {
    frames: u64,
    ticks: u64,
    runs: Vec<(u32, u32)>,
}

impl Decode {
    fn read(reader: &mut Reader<'_>, atom: Atom) -> Option<Self> {
        let count = u32_at(&reader.bytes(atom, 0, 8)?, 4)?;
        let bytes = reader.entries(atom, 8, count, 8)?;
        let mut decode = Self::default();
        for entry in bytes.as_chunks::<8>().0 {
            let count = u32_at(entry, 0).filter(|&count| count != 0)?;
            let delta = u32_at(entry, 4)?;
            decode.frames = decode.frames.checked_add(u64::from(count))?;
            decode.ticks = decode
                .ticks
                .checked_add(u64::from(count) * u64::from(delta))?;
            if decode.frames <= MAX_STARTS as u64 {
                decode.runs.push((count, delta));
            }
        }
        reader.outline.fact("samples", decode.frames);
        reader.outline.fact("decode ticks", decode.ticks);
        Some(decode)
    }
}

fn composition(reader: &mut Reader<'_>, atom: Atom, samples: &mut [Sample]) -> Option<()> {
    let head = reader.bytes(atom, 0, 8)?;
    if *head.first()? > 1 {
        return None;
    }
    let count = u32_at(&head, 4)?;
    if count as usize > samples.len() {
        return None;
    }
    let bytes = reader.entries(atom, 8, count, 8)?;
    let mut remaining = samples;
    for entry in bytes.as_chunks::<8>().0 {
        let count = u32_at(entry, 0)? as usize;
        // QuickTime also writes negative offsets into version zero tables.
        let offset = i64::from(u32_at(entry, 4)? as i32);
        let (frames, rest) = remaining.split_at_mut_checked(count)?;
        for sample in frames {
            sample.start = sample.start.checked_add(offset)?;
        }
        remaining = rest;
    }
    remaining.is_empty().then_some(())
}

struct Edit {
    duration: u64,
    media_start: i64,
    /// The playback rate in 16.16 fixed point.
    speed: i32,
}

impl Edit {
    fn open_fragment(&self) -> bool {
        self.duration == 0 && self.media_start >= 0
    }
}

pub(super) struct Edits {
    entries: Vec<Edit>,
    duration: u64,
}

impl Edits {
    pub(super) fn read(reader: &mut Reader<'_>, atom: Atom) -> Option<Self> {
        let head = reader.bytes(atom, 0, 8)?;
        let wide = match head.first()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let width = if wide { 20 } else { 12 };
        let count = u32_at(&head, 4)?;
        if count > 4096 {
            return None;
        }
        let bytes = reader.entries(atom, 8, count, width)?;
        let mut entries = Vec::new();
        let mut duration = 0_u64;
        for entry in bytes.chunks_exact(width as usize) {
            let (ticks, media_start, speed_at) = if wide {
                (u64_at(entry, 0)?, u64_at(entry, 8)? as i64, 16)
            } else {
                (
                    u64::from(u32_at(entry, 0)?),
                    i64::from(u32_at(entry, 4)? as i32),
                    8,
                )
            };
            duration = duration.checked_add(ticks)?;
            entries.push(Edit {
                duration: ticks,
                media_start,
                speed: u32_at(entry, speed_at)? as i32,
            });
        }
        reader.outline.fact("edits", count);
        reader.outline.fact("movie ticks", duration);
        Some(Self { entries, duration })
    }

    pub(super) fn length(&self, scale: u32) -> Option<Time> {
        Time::new(self.duration, scale)
    }

    pub(super) fn open_ended(&self) -> bool {
        self.entries.iter().any(Edit::open_fragment)
    }

    /// For an open edit, count the earlier edits and the media remaining
    /// between its in-point and the end of the fragments.
    pub(super) fn open_fragment_length(&self, movie_scale: u32, decode_end: Time) -> Option<Time> {
        let index = self.entries.iter().position(Edit::open_fragment)?;
        let (leading, remaining) = self.entries.split_at_checked(index)?;
        let edit = remaining.first()?;
        let lead = leading
            .iter()
            .try_fold(0u64, |sum, edit| sum.checked_add(edit.duration))?;
        let lead_ns = nanos(i128::from(lead), i128::from(movie_scale))?;
        let tail = (i128::from(decode_end.ticks) - i128::from(edit.media_start)) * 65_536;
        let tail_ns = nanos(
            tail,
            i128::from(decode_end.per_second) * i128::from(edit.speed),
        )?;
        ns_time(lead_ns.checked_add(tail_ns)?)
    }
}

pub(super) fn ns_time(ns: u64) -> Option<Time> {
    Time::new(ns, NS_PER_SECOND as u32)
}

pub(super) fn time_ns(time: Time) -> Option<u64> {
    nanos(i128::from(time.ticks), i128::from(time.per_second))
}

/// The playback clock can finish before the movie header's rounded length.
/// An ordinary edit can cut its media or add a leading delay. More elaborate
/// lists have their own playback clock, given by their segment durations.
pub(super) fn playback_limit(
    decode_ticks: u64,
    scale: u32,
    movie_scale: u32,
    edits: Option<&Edits>,
) -> Option<u64> {
    let decoded = nanos(i128::from(decode_ticks), i128::from(scale))?;
    let Some(edits) = edits.filter(|edits| !edits.entries.is_empty()) else {
        return Some(decoded);
    };
    let length = time_ns(edits.length(movie_scale)?)?;
    let (last, leading) = edits.entries.split_last()?;
    if last.media_start >= 0
        && last.speed == 65_536
        && leading.iter().all(|edit| edit.media_start == -1)
    {
        let lead = nanos(
            i128::from(edits.duration - last.duration),
            i128::from(movie_scale),
        )?;
        Some(length.min(decoded.checked_add(lead)?))
    } else {
        Some(length)
    }
}

fn nanos(ticks: i128, scale: i128) -> Option<u64> {
    let ticks = u128::try_from(ticks).ok()?;
    let scale = u128::try_from(scale).ok()?;
    let seconds = ticks.checked_div(scale)?;
    let ns = (ticks % scale)
        .checked_mul(u128::from(NS_PER_SECOND))?
        .checked_add(scale / 2)?
        / scale;
    u64::try_from(
        seconds
            .checked_mul(u128::from(NS_PER_SECOND))?
            .checked_add(ns)?,
    )
    .ok()
}

pub(super) fn shown(
    mut samples: Vec<Sample>,
    scale: u32,
    movie_scale: u32,
    edits: Option<&Edits>,
    fragmented: bool,
) -> Option<Shown> {
    if scale == 0 {
        return None;
    }
    samples.sort_unstable_by_key(|sample| sample.start);
    if let Some(edits) = edits.filter(|edits| !edits.entries.is_empty()) {
        return edited(&samples, scale, movie_scale, edits, fragmented);
    }

    let first = samples.partition_point(|sample| sample.start < 0);
    let visible = samples.get(first..)?;
    let Some(last) = visible.last() else {
        return Some(Shown::counted(0));
    };
    let scale = i128::from(scale);
    let end = nanos(i128::from(last.start) + i128::from(last.duration), scale);
    // The latest conversion has the largest value. If it fits, all starts fit.
    nanos(i128::from(last.start), scale)?;
    Shown::from_starts(
        visible
            .iter()
            .filter_map(|sample| nanos(i128::from(sample.start), scale)),
        end,
        NS_PER_SECOND.div_ceil(u64::try_from(scale).ok()?),
    )
}

fn edited(
    samples: &[Sample],
    scale: u32,
    movie_scale: u32,
    edits: &Edits,
    fragmented: bool,
) -> Option<Shown> {
    if movie_scale == 0 {
        return None;
    }
    let mut leading = 0_i128;
    let movie_scale = i128::from(movie_scale);
    let scale = i128::from(scale);
    let mut starts = Vec::new();
    let mut end = None;
    let mut tick_ns = 0;

    for edit in &edits.entries {
        let duration = i128::from(edit.duration);
        let leading_ns = nanos(leading, movie_scale)?;
        let stop = nanos(leading + duration, movie_scale)?;
        if edit.media_start == -1 {
            leading += duration;
            continue;
        }
        if edit.speed < 0 || edit.media_start < -1 {
            return None;
        }
        let open = fragmented && edit.open_fragment();
        if edit.speed == 0 {
            let at = samples.partition_point(|sample| sample.start <= edit.media_start);
            if duration > 0 && at != 0 {
                starts.push(leading_ns);
                end = Some(stop);
            }
        } else {
            let first = samples.partition_point(|sample| sample.start < edit.media_start);
            let visible = samples.get(first..)?;
            let speed = i128::from(edit.speed);
            let scaled = scale * speed;
            let ns_per_tick =
                (u128::from(NS_PER_SECOND) * 65_536).div_ceil(u128::try_from(scaled).ok()?);
            tick_ns = tick_ns.max(u64::try_from(ns_per_tick).ok()?);
            if let Some(first) = visible.first() {
                let origin = if open { edit.media_start } else { first.start };
                for sample in visible {
                    let media = i128::from(sample.start);
                    let since_edit = (media - i128::from(edit.media_start)) * 65_536;
                    if !open && since_edit * movie_scale >= duration * scaled {
                        break;
                    }
                    // A finite cut starts on the first picture it keeps. An
                    // open edit preserves time before a late fragment.
                    let relative = (media - i128::from(origin)) * 65_536;
                    let start = leading_ns.checked_add(nanos(relative, scaled)?)?;
                    let finish = leading_ns.checked_add(nanos(
                        relative + i128::from(sample.duration) * 65_536,
                        scaled,
                    )?)?;
                    if starts.len() == MAX_STARTS {
                        return None;
                    }
                    starts.push(start);
                    end = Some(if open { finish } else { finish.min(stop) });
                }
            }
        }
        if open {
            break;
        }
        leading += duration;
    }
    if starts.is_empty() {
        Some(Shown::counted(0))
    } else {
        Shown::from_starts(starts, end, tick_ns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(starts: &[i64]) -> Vec<Sample> {
        starts
            .iter()
            .map(|&start| Sample {
                start,
                duration: 100,
            })
            .collect()
    }

    #[test]
    fn trimmed_interframe_edit_counts_only_the_reanchored_pictures() {
        let edits = Edits {
            entries: vec![Edit {
                duration: 650,
                media_start: 350,
                speed: 65_536,
            }],
            duration: 650,
        };
        let shown = shown(
            samples(&[0, 100, 200, 300, 500, 600, 800, 900]),
            1000,
            1000,
            Some(&edits),
            false,
        )
        .unwrap();
        assert_eq!(shown.frames(), Some(4));
        assert_eq!(shown.times_us(), &[0, 100_000, 300_000, 400_000]);
        assert_eq!(shown.end_ns(), Some(500_000_000));
    }

    #[test]
    fn presentation_order_and_gaps_are_used_even_when_decode_order_differs() {
        let shown = shown(samples(&[0, 300, 100, 500, 200]), 1000, 1000, None, false).unwrap();
        assert_eq!(shown.times_us(), &[0, 100_000, 200_000, 300_000, 500_000]);
        assert_eq!(shown.end_ns(), Some(600_000_000));
    }

    #[test]
    fn an_empty_edit_delays_a_steady_picture() {
        let edits = Edits {
            entries: vec![
                Edit {
                    duration: 500,
                    media_start: -1,
                    speed: 65_536,
                },
                Edit {
                    duration: 250,
                    media_start: 2000,
                    speed: 65_536,
                },
            ],
            duration: 750,
        };
        let shown = shown(
            samples(&[1000, 2000, 2200, 2400, 2600]),
            2000,
            1000,
            Some(&edits),
            false,
        )
        .unwrap();
        assert_eq!(shown.frames(), Some(3));
        assert_eq!(shown.first_frame_us(), Some(500_000));
        assert_eq!(shown.end_ns(), Some(750_000_000));
    }
}
