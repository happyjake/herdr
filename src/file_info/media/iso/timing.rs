use super::super::{Rate, Time, MAX_FRAME_TIMES};
use super::atom::{u32_at, u64_at};
use super::{Atom, Reader};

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
}

impl Tables {
    pub(super) fn read(&mut self, reader: &mut Reader<'_>, atom: Atom) {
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

    pub(super) fn rate(&self, scale: u32) -> Option<Rate> {
        let decode = self.decode.as_ref()?;
        if self
            .sizes
            .is_some_and(|sizes| sizes.frames != decode.frames)
        {
            return None;
        }
        decode.rate(scale)
    }

    pub(super) fn times(
        &self,
        reader: &mut Reader<'_>,
        scale: u32,
        movie_scale: u32,
        edits: Option<&Edits>,
    ) -> Option<Vec<u64>> {
        let decode = self.decode.as_ref()?;
        if scale == 0 || decode.frames == 0 || decode.frames > MAX_FRAME_TIMES as u64 {
            return None;
        }
        let mut pts = Vec::new();
        let mut next = 0_i64;
        for &(count, duration) in &decode.runs {
            for _ in 0..count {
                pts.push(next);
                next += i64::from(duration);
            }
        }
        if let Some(atom) = self.composition {
            composition(reader, atom, &mut pts)?;
        }
        pts.sort_unstable();
        match edits.filter(|_| movie_scale != 0) {
            Some(edits) => edits.presentation_times(&pts, scale, movie_scale),
            None => Some(
                pts.into_iter()
                    .filter_map(|pts| micros(i128::from(pts), i128::from(scale)))
                    .collect(),
            ),
        }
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
    last: u32,
    /// The shortest and longest intervals between frame starts. The last
    /// sample's length sets the end of the track, with no frame after it.
    intervals: Option<(u32, u32)>,
    runs: Vec<(u32, u32)>,
}

impl Decode {
    fn read(reader: &mut Reader<'_>, atom: Atom) -> Option<Self> {
        let count = u32_at(&reader.bytes(atom, 0, 8)?, 4)?;
        let bytes = reader.entries(atom, 8, count, 8)?;
        let mut decode = Self::default();
        let entries = bytes.as_chunks::<8>().0;
        for (index, entry) in entries.iter().enumerate() {
            let count = u32_at(entry, 0).filter(|&count| count != 0)?;
            let delta = u32_at(entry, 4)?;
            decode.frames = decode.frames.checked_add(u64::from(count))?;
            decode.ticks = decode
                .ticks
                .checked_add(u64::from(count) * u64::from(delta))?;
            if index + 1 < entries.len() || count > 1 {
                decode.intervals = Some(decode.intervals.map_or((delta, delta), |(min, max)| {
                    (min.min(delta), max.max(delta))
                }));
            }
            decode.last = delta;
            if decode.frames <= MAX_FRAME_TIMES as u64 {
                decode.runs.push((count, delta));
            }
        }
        reader.outline.fact("samples", decode.frames);
        reader.outline.fact("decode ticks", decode.ticks);
        Some(decode)
    }

    fn rate(&self, scale: u32) -> Option<Rate> {
        let Some((min, max)) = self.intervals else {
            return ratio(self.frames, scale, self.ticks);
        };
        // A one-tick spread is the rounding of fractional frame durations.
        if max - min <= 1 {
            if max.max(self.last) - min.min(self.last) <= 1 {
                return ratio(self.frames, scale, self.ticks);
            }
            return ratio(self.frames - 1, scale, self.ticks - u64::from(self.last));
        }
        let mut rate = ratio(self.frames, scale, self.ticks)?;
        let hundredths = |ticks| {
            let ticks = u64::from(ticks);
            u32::try_from((100 * u64::from(scale) + ticks / 2).checked_div(ticks)?).ok()
        };
        rate.uneven = Some((hundredths(max)?, hundredths(min)?));
        Some(rate)
    }
}

fn ratio(frames: u64, scale: u32, ticks: u64) -> Option<Rate> {
    let numerator = u128::from(frames) * u128::from(scale);
    let denominator = u128::from(ticks);
    let (mut a, mut b) = (numerator, denominator);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    Rate::even(
        u32::try_from(numerator.checked_div(a)?).ok()?,
        u32::try_from(denominator.checked_div(a)?).ok()?,
    )
}

fn composition(reader: &mut Reader<'_>, atom: Atom, pts: &mut [i64]) -> Option<()> {
    let head = reader.bytes(atom, 0, 8)?;
    let signed = match head.first()? {
        0 => false,
        1 => true,
        _ => return None,
    };
    let count = u32_at(&head, 4)?;
    if count as usize > pts.len() {
        return None;
    }
    let bytes = reader.entries(atom, 8, count, 8)?;
    let mut remaining = pts;
    for entry in bytes.as_chunks::<8>().0 {
        let count = u32_at(entry, 0)? as usize;
        let offset = u32_at(entry, 4)?;
        let offset = if signed {
            i64::from(offset as i32)
        } else {
            i64::from(offset)
        };
        let (frames, rest) = remaining.split_at_mut_checked(count)?;
        for pts in frames {
            *pts += offset;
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

    fn presentation_times(&self, pts: &[i64], scale: u32, movie_scale: u32) -> Option<Vec<u64>> {
        let mut leading = 0_i128;
        let movie_scale = i128::from(movie_scale);
        let scale = i128::from(scale);
        let mut times = Vec::new();
        for edit in &self.entries {
            let duration = i128::from(edit.duration);
            if edit.media_start == -1 {
                leading += duration;
                continue;
            }
            if edit.speed < 0 || edit.media_start < -1 {
                return None;
            }
            if edit.speed == 0 {
                if duration > 0 && pts.first().is_some_and(|&start| start <= edit.media_start) {
                    times.push(micros(leading, movie_scale)?);
                }
            } else {
                let first = pts.partition_point(|&pts| pts < edit.media_start);
                let factor = scale * i128::from(edit.speed);
                let denominator = factor * movie_scale;
                for &pts in pts.get(first..)? {
                    let relative =
                        (i128::from(pts) - i128::from(edit.media_start)) * 65_536 * movie_scale;
                    if relative >= duration * factor {
                        break;
                    }
                    times.push(micros(leading * factor + relative, denominator)?);
                    if times.len() > MAX_FRAME_TIMES {
                        return None;
                    }
                }
            }
            leading += duration;
        }
        (times.len() <= MAX_FRAME_TIMES).then_some(times)
    }
}

fn micros(ticks: i128, scale: i128) -> Option<u64> {
    let ticks = u128::try_from(ticks).ok()?;
    let scale = u128::try_from(scale).ok()?;
    let seconds = ticks.checked_div(scale)?;
    // Round the subsecond remainder so long edits do not overflow first.
    let micros = (ticks % scale)
        .checked_mul(1_000_000)?
        .checked_add(scale / 2)?
        / scale;
    u64::try_from(seconds.checked_mul(1_000_000)?.checked_add(micros)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_tick_of_rounding_stays_even() {
        let decode = Decode {
            frames: 3,
            ticks: 1001,
            last: 334,
            intervals: Some((333, 334)),
            runs: vec![],
        };
        assert_eq!(decode.rate(10_000), Rate::even(30_000, 1001));
    }

    #[test]
    fn the_last_frame_can_end_early_or_late_at_an_even_rate() {
        for last in [1, 2000] {
            let decode = Decode {
                frames: 3,
                ticks: 2000 + u64::from(last),
                last,
                intervals: Some((1000, 1000)),
                runs: vec![],
            };
            assert_eq!(decode.rate(30_000), Rate::even(30, 1));
        }
    }

    #[test]
    fn an_empty_edit_delays_a_picture_then_a_trim_starts_at_its_media_time() {
        let edits = Edits {
            entries: vec![
                Edit {
                    duration: 500,
                    media_start: -1,
                    speed: 65_536,
                },
                Edit {
                    duration: 1000,
                    media_start: 2000,
                    speed: 65_536,
                },
            ],
            duration: 1500,
        };
        assert_eq!(
            edits.presentation_times(&[1000, 2000, 2750, 3000, 4500], 2000, 1000),
            Some(vec![500_000, 875_000, 1_000_000])
        );
    }
}
