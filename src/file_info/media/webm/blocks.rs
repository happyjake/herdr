//! Walk block headers and lace descriptors, seeking over the coded frames.

use std::collections::HashMap;

use super::super::shown::{Clock, Shown};
use super::ebml::{max_vint, Element, Reader, CRC, VOID};
use super::visibility::VideoCodec;
use super::Malformed;

pub(super) const MAX_BLOCKS: usize = 20_000;
const MAX_LACE_HEADER: u64 = 4096;

pub(super) struct Walk {
    pub(super) tracks: HashMap<u64, Vec<Sample>>,
    pub(super) video_codecs: HashMap<u64, VideoCodec>,
    pub(super) complete: bool,
    remaining: usize,
}

impl Default for Walk {
    fn default() -> Self {
        Self {
            tracks: HashMap::new(),
            video_codecs: HashMap::new(),
            complete: true,
            remaining: MAX_BLOCKS,
        }
    }
}

pub(super) struct Cluster {
    pub(super) timestamp: Option<u64>,
    pub(super) blocks: Option<u64>,
    /// A child of the Segment that follows this Cluster, or the Segment end.
    pub(super) end: Option<u64>,
}

impl Walk {
    pub(super) fn cluster(&mut self, reader: &mut Reader<'_>, element: Element) -> Cluster {
        let mut cursor = element.children();
        let mut timestamp = None;
        let mut count = 0;
        let mut pending = Vec::new();
        let mut complete = element.complete() || element.declared.is_none();
        let mut end = element.declared.map(|_| element.end);

        loop {
            match reader.next(&mut cursor) {
                Ok(None) => {
                    end = Some(cursor.end);
                    break;
                }
                Ok(Some(child)) => match child.id {
                    0xe7 => timestamp = child.uint(reader),
                    0xa3 | 0xa0 => {
                        let Some(remaining) = self.remaining.checked_sub(1) else {
                            complete = false;
                            break;
                        };
                        self.remaining = remaining;
                        count += 1;
                        let block = if child.id == 0xa3 {
                            block_head(reader, child, &mut self.video_codecs)
                        } else {
                            block_group(reader, child, &mut self.video_codecs)
                        };
                        match block {
                            Ok(block) => pending.push(block),
                            Err(_) => complete = false,
                        }
                    }
                    // Position, PrevSize, SilentTracks, EncryptedBlock and global elements.
                    0xa7 | 0xab | 0x5854 | VOID | CRC if child.complete() => {}
                    0xaf => complete = false,
                    _ if element.declared.is_none() => {
                        end = Some(child.at);
                        break;
                    }
                    _ if child.complete() => {}
                    _ => {
                        complete = false;
                        break;
                    }
                },
                Err(_) => {
                    complete = false;
                    break;
                }
            }
        }

        if !pending.is_empty() && timestamp.is_none() {
            complete = false;
        }
        if let Some(timestamp) = timestamp {
            for mut sample in pending {
                sample.ticks += i128::from(timestamp);
                self.tracks.entry(sample.track).or_default().push(sample);
            }
        }
        self.complete &= complete;
        Cluster {
            timestamp,
            blocks: complete.then_some(count),
            end,
        }
    }
}

#[derive(Debug)]
pub(super) struct Sample {
    track: u64,
    ticks: i128,
    frames: u16,
    pub(super) shown: Option<bool>,
    bytes: u64,
    duration: Option<u64>,
    padding_ns: u64,
}

fn block_group(
    reader: &mut Reader<'_>,
    element: Element,
    video_codecs: &mut HashMap<u64, VideoCodec>,
) -> Result<Sample, Malformed> {
    if !element.complete() {
        return Err(Malformed);
    }
    let mut fields = element.children();
    let (mut block, mut duration, mut padding_ns) = (None, None, 0);
    while let Some(field) = reader.next(&mut fields)? {
        if !field.complete() {
            return Err(Malformed);
        }
        match field.id {
            0xa1 if block.is_none() => block = Some(block_head(reader, field, video_codecs)?),
            0xa1 => return Err(Malformed),
            0x9b => duration = field.uint(reader).filter(|&ticks| ticks > 0),
            0x75a2 => {
                padding_ns = field
                    .signed(reader)
                    .and_then(|ns| u64::try_from(ns).ok())
                    .unwrap_or_default()
            }
            _ => {}
        }
    }
    let mut block = block.ok_or(Malformed)?;
    block.duration = duration;
    block.padding_ns = padding_ns;
    Ok(block)
}

fn block_head(
    reader: &mut Reader<'_>,
    element: Element,
    video_codecs: &mut HashMap<u64, VideoCodec>,
) -> Result<Sample, Malformed> {
    if !element.complete() {
        return Err(Malformed);
    }
    let mut at = element.data;
    let first = reader.read(at, 4, element.end)?;
    let (track, time_high, time_low, flags) = match first.as_slice() {
        [number @ 0x81..=0xff, high, low, flags] => {
            at += 4;
            (u64::from(number & 0x7f), *high, *low, *flags)
        }
        _ => {
            let (number, _) = reader.vint(&mut at, element.end)?;
            let timing = reader.read(at, 3, element.end)?;
            let [high, low, flags] = timing.as_slice() else {
                return Err(Malformed);
            };
            at += 3;
            (number, *high, *low, *flags)
        }
    };
    if track == 0 {
        return Err(Malformed);
    }
    let ticks = i128::from(i16::from_be_bytes([time_high, time_low]));
    let codec = video_codecs.get_mut(&track);
    let mut sizes = Vec::new();
    let lacing = flags & 0x06;
    let frames = if lacing == 0 {
        1
    } else {
        let extra = reader
            .read(at, 1, element.end)?
            .first()
            .copied()
            .ok_or(Malformed)?;
        at += 1;
        if extra == 0 {
            return Err(Malformed);
        }
        lace_sizes(
            reader,
            &mut at,
            element.end,
            lacing,
            extra,
            codec.is_some().then_some(&mut sizes),
        )?;
        u16::from(extra) + 1
    };
    Ok(Sample {
        track,
        ticks,
        frames,
        shown: codec.and_then(|codec| codec.shows(reader, at, element.end, &sizes)),
        bytes: element.end - at,
        duration: None,
        padding_ns: 0,
    })
}

fn lace_sizes(
    reader: &mut Reader<'_>,
    at: &mut u64,
    end: u64,
    lacing: u8,
    extra: u8,
    mut sizes: Option<&mut Vec<u64>>,
) -> Result<(), Malformed> {
    let head_end = at.saturating_add(MAX_LACE_HEADER).min(end);
    let mut sum = 0u64;
    match lacing {
        0x02 => {
            for _ in 0..extra {
                let mut size = 0;
                loop {
                    let byte = reader
                        .read(*at, 1, head_end)?
                        .first()
                        .copied()
                        .ok_or(Malformed)?;
                    *at += 1;
                    size += u64::from(byte);
                    if byte != 255 {
                        break;
                    }
                }
                sum += size;
                if let Some(sizes) = sizes.as_mut() {
                    sizes.push(size);
                }
            }
        }
        0x04 if (end - *at).is_multiple_of(u64::from(extra) + 1) => {
            if let Some(sizes) = sizes {
                sizes.resize(usize::from(extra), (end - *at) / (u64::from(extra) + 1));
            }
        }
        0x04 => return Err(Malformed),
        0x06 => {
            let (size, _) = reader.vint(at, head_end)?;
            sum = size;
            if let Some(sizes) = sizes.as_mut() {
                sizes.push(size);
            }
            let mut size = i64::try_from(size).map_err(|_| Malformed)?;
            for _ in 1..extra {
                let (coded, width) = reader.vint(at, head_end)?;
                let delta = coded as i64 - (max_vint(width) >> 1) as i64;
                size = size.checked_add(delta).ok_or(Malformed)?;
                let bytes = u64::try_from(size).map_err(|_| Malformed)?;
                sum = sum.checked_add(bytes).ok_or(Malformed)?;
                if let Some(sizes) = sizes.as_mut() {
                    sizes.push(bytes);
                }
            }
        }
        _ => return Err(Malformed),
    }
    if sum > end - *at {
        return Err(Malformed);
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Timing {
    pub(super) length_ns: Option<i128>,
    pub(super) end_ns: Option<i128>,
    pub(super) shown: Option<Shown>,
}

struct Span {
    start: i128,
    step: u64,
    frames: u16,
    length: Option<u64>,
    padding_ns: u64,
}

impl Span {
    fn of(sample: &Sample, scale: u64, default_ns: Option<u64>, delay: u64) -> Option<Self> {
        let start = sample
            .ticks
            .checked_mul(i128::from(scale))?
            .checked_sub(i128::from(delay))?;
        let frames = u64::from(sample.frames);
        let length = sample
            .duration
            .and_then(|ticks| ticks.checked_mul(scale))
            .or_else(|| default_ns.and_then(|ns| ns.checked_mul(frames)));
        let step = if frames > 1 { length? / frames } else { 0 };
        Some(Self {
            start,
            step,
            frames: sample.frames,
            length,
            padding_ns: sample.padding_ns,
        })
    }

    fn last(&self) -> Option<i128> {
        self.start
            .checked_add(i128::from(self.step) * i128::from(self.frames - 1))
    }

    fn end(&self, inferred_frame_ns: Option<u64>) -> Option<i128> {
        let length = self.length.or(inferred_frame_ns)?;
        self.start
            .checked_add(i128::from(length.saturating_sub(self.padding_ns)))
    }

    fn skip(&mut self, frames: u16) -> Option<()> {
        let advance = self.step.checked_mul(u64::from(frames))?;
        self.frames = self.frames.checked_sub(frames)?;
        self.start = self.start.checked_add(i128::from(advance))?;
        self.length = Some(self.length?.checked_sub(advance)?);
        Some(())
    }
}

fn clip_picture_preroll(spans: Vec<Span>) -> Option<Vec<Span>> {
    let mut visible = Vec::with_capacity(spans.len());
    let mut spans = spans.into_iter().peekable();
    while let Some(mut span) = spans.next() {
        if span.start >= 0 {
            visible.push(span);
            continue;
        }

        if span.length.is_none() {
            // In the absence of a duration, the following picture replaces
            // this one. At EOF there is no such boundary to use.
            span.length = Some(distance(spans.peek()?.start, span.start)?);
        }
        let end = span.end(None)?;
        if end <= 0 {
            continue;
        }
        if span.frames > 1 {
            let before_zero = span
                .start
                .checked_neg()?
                .checked_div(i128::from(span.step))?;
            span.skip(u16::try_from(before_zero.min(i128::from(span.frames - 1))).ok()?)?;
        }
        if span.start < 0 {
            let first_end = if span.frames == 1 {
                end
            } else {
                span.start.checked_add(i128::from(span.step))?.min(end)
            };
            visible.push(Span {
                start: 0,
                step: 0,
                frames: 1,
                length: Some(u64::try_from(first_end).ok()?),
                padding_ns: 0,
            });
            if first_end == end {
                continue;
            }
            span.skip(1)?;
        }
        visible.push(span);
    }
    Some(visible)
}

pub(super) fn totals(samples: &[Sample], check_visibility: bool) -> (Option<u64>, Option<u64>) {
    let frames = samples.iter().try_fold(0, |sum, sample| {
        let shown = if check_visibility {
            sample.shown?
        } else {
            true
        };
        Some(sum + if shown { u64::from(sample.frames) } else { 0 })
    });
    let bytes = samples
        .iter()
        .try_fold(0u64, |sum, sample| sum.checked_add(sample.bytes));
    (frames, bytes)
}

pub(super) fn timing(
    mut samples: Vec<Sample>,
    frames: u64,
    scale: u64,
    default_ns: Option<u64>,
    delay: u64,
    picture: bool,
) -> Option<Timing> {
    if picture {
        samples.retain(|sample| sample.shown != Some(false));
    }
    samples.sort_by_key(|sample| sample.ticks);
    let mut spans = samples
        .iter()
        .map(|sample| Span::of(sample, scale, default_ns, delay))
        .collect::<Option<Vec<_>>>()?;
    let trimmed = picture && spans.first().is_some_and(|span| span.start < 0);
    let adjusted_frames = if trimmed {
        spans = clip_picture_preroll(spans)?;
        Some(spans.iter().map(|span| u64::from(span.frames)).sum())
    } else {
        None
    };
    let frames = adjusted_frames.unwrap_or(frames);
    if adjusted_frames == Some(0) {
        return Some(Timing {
            shown: Some(Shown::counted(0)),
            ..Timing::default()
        });
    }
    let first = spans.first()?.start;
    let last = spans.last()?.last()?;
    let width = distance(last, first)?;
    let gaps = frames.checked_sub(1)?;
    let mut clock = Clock::default();
    let mut index = 0u64;
    for span in &spans {
        let last = span.last()?;
        clock.observe(index, distance(span.start, first)?, scale);
        if span.frames > 1 {
            index += u64::from(span.frames - 1);
            clock.observe(index, distance(last, first)?, scale);
        }
        index += 1;
    }

    let even = clock.even();
    let inferred_ns = (even && width > 0 && gaps > 0)
        .then(|| (u128::from(width) + u128::from(gaps) / 2) / u128::from(gaps))
        .and_then(|ns| u64::try_from(ns).ok());
    let end_ns = spans.last()?.end(inferred_ns).map(|end| {
        spans
            .iter()
            .filter_map(|span| span.end(inferred_ns))
            .fold(end, i128::max)
    });
    let length_ns = end_ns.and_then(|end| end.checked_sub(first));

    let shown = if picture {
        let starts = spans.iter().flat_map(|span| {
            (0..span.frames).filter_map(|index| {
                u64::try_from(span.start + i128::from(span.step) * i128::from(index)).ok()
            })
        });
        Shown::from_starts(
            starts,
            end_ns.and_then(|end| u64::try_from(end).ok()),
            scale,
        )
    } else {
        None
    };
    Some(Timing {
        length_ns,
        end_ns,
        shown,
    })
}

fn distance(after: i128, before: i128) -> Option<u64> {
    u64::try_from(after.checked_sub(before)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_info::Source;

    #[test]
    fn all_three_lacings_count_frames_and_exclude_the_descriptors() {
        for (flags, lace) in [
            (2, &[2, 2, 3][..]),
            (4, &[2][..]),
            (6, &[2, 0x83, 0xbf][..]),
        ] {
            let mut data = vec![0x81, 0xff, 0xfe, flags];
            data.extend_from_slice(lace);
            data.extend_from_slice(&[1; 9]);
            let end = data.len() as u64;
            let mut source = Source::new(std::io::Cursor::new(data)).unwrap();
            let mut reader = Reader::new(&mut source);
            let element = Element {
                id: 0xa3,
                at: 0,
                data: 0,
                end,
                declared: Some(end),
            };
            let sample = block_head(&mut reader, element, &mut HashMap::new()).unwrap();
            assert_eq!((sample.frames, sample.bytes, sample.ticks), (3, 9, -2));
        }
    }

    #[test]
    fn rounded_thirtieths_are_even_in_presentation_order() {
        let samples = [0, 100, 33, 67, 133, 167, 200].map(|ticks| Sample {
            track: 1,
            ticks,
            frames: 1,
            shown: None,
            bytes: 1,
            duration: None,
            padding_ns: 0,
        });
        let timing = timing(samples.into(), 7, 1_000_000, None, 0, true).unwrap();
        let shown = timing.shown.unwrap();
        assert_eq!(shown.rate(), super::super::super::Rate::even(30, 1));
        assert_eq!(timing.end_ns, Some(233_333_333));
        assert!(shown.times_us().is_empty());
    }
    fn picture_from_starts(
        timestamps_ms: &[i128],
        codec_delay: u64,
    ) -> crate::file_info::media::Picture {
        use super::super::track::Entry;
        use super::super::Segment;
        use crate::file_info::media::{Codec, Kind, Media, Picture, Track};

        let mut segment = Segment::default();
        segment.tracks.push(Entry {
            number: Some(1),
            uid: None,
            default_ns: Some(40_000_000),
            delay_ns: codec_delay,
            visibility: None,
            track: Track::new(Kind::Video(Picture::default()), Codec::named("VP8")),
        });
        segment.walk.tracks.insert(
            1,
            timestamps_ms
                .iter()
                .map(|&ticks| Sample {
                    track: 1,
                    ticks,
                    frames: 1,
                    shown: Some(true),
                    bytes: 12,
                    duration: None,
                    padding_ns: 0,
                })
                .collect(),
        );
        let mut media = Media::default();
        segment.finish(&mut media, true);
        let Kind::Video(picture) = media.tracks.pop().unwrap().kind else {
            panic!("expected a picture track");
        };
        picture
    }

    #[test]
    fn codec_delay_does_not_move_picture_starts() {
        let picture = picture_from_starts(&[0, 40, 200], 500_000);
        let shown = picture.shown.unwrap();
        assert_eq!(shown.frames(), Some(3));
        assert_eq!(shown.times_us(), &[0, 40_000, 200_000]);
    }

    #[test]
    fn picture_preroll_keeps_only_the_frame_crossing_zero() {
        let picture = picture_from_starts(&[-80, -20, 40, 200], 0);
        let shown = picture.shown.unwrap();
        assert_eq!(shown.frames(), Some(3));
        assert_eq!(shown.times_us(), &[0, 40_000, 200_000]);
    }
}
