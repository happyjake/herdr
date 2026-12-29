//! MPEG sound frames, with ID3 tags and optional seek headers.

use super::super::{Malformed, Source};
use super::{rate_of, Codec, Kind, Media, Problem, Sound, Time, Track, MAX_TAGS};
use crate::api::schema::{FormatInfo, InfoPart, InfoRow};

const MAX_FRAMES: u64 = 50_000;
const MAX_FINAL_FRAMES: u64 = 16;
const MAX_TAG_FRAMES: usize = 256;
const MAX_TAG_PICTURES: usize = 8;
const MAX_TEXT: u64 = 4_096;
const MAX_PICTURE_HEADER: u64 = 1_024;
const MAX_OLD_UNSYNC_BYTES: u64 = 512 * 1024;

pub(in super::super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let mut media = Media::default();
    let mut tag_end = 0;
    let mut has_id3 = false;
    if source.size >= 10 {
        let head = source.bytes(0, 10)?;
        if let [b'I', b'D', b'3', version, _, flags, size @ ..] = head.as_slice() {
            let len = sync_safe(size).ok_or(Malformed)?;
            let end = 10 + len;
            tag_end = end
                + if *version == 4 && flags & 0x10 != 0 {
                    10
                } else {
                    0
                };
            if tag_end > source.size {
                return Err(Malformed);
            }
            has_id3 = true;
            id3(source, &mut media, *version, *flags, end, tag_end);
        }
    }

    let tail = Tail::read(source, tag_end);
    let end = tail.sound_end;
    let frame = frame_at(source, tag_end, end).ok_or(Malformed)?;
    let name = frame.name();
    media.title = format!("{name} sound");
    let available = end - tag_end;
    media.structure.enter(
        "First frame",
        tag_end,
        frame.size.unwrap_or(4).min(available),
    );
    media.structure.fact("codec", name);
    media.structure.fact("profile", frame.profile());
    media
        .structure
        .fact("channels", u32::from(frame.channels()));
    media.structure.fact("channel mode", frame.channel_mode());
    media.structure.fact("sample rate", frame.sample_rate);
    if let Some(rate) = frame.bit_rate {
        media.structure.fact("bit rate", rate);
    }
    media.structure.fact("samples", frame.samples);

    let index = Index::read(source, tag_end, available, frame);
    if let Some(index) = &index {
        index.outline(&mut media, tag_end);
        if media.writer.is_none() {
            media.writer.clone_from(&index.writer);
        }
    }
    media.structure.leave();

    let start = if index.is_some() {
        tag_end + frame.size.unwrap_or_default().min(available)
    } else {
        tag_end
    };
    let index_bytes = index
        .as_ref()
        .and_then(|index| index.bytes)
        .filter(|&bytes| bytes >= start - tag_end);
    let audio_end = end.min(tag_end.saturating_add(index_bytes.unwrap_or(available)));
    let audio_bytes = audio_end - start;

    let mut track = Track::new(
        Kind::Sound(Sound {
            channels: Some(frame.channels()),
            sample_rate: Some(frame.sample_rate),
            bits: None,
            surround: false,
        }),
        Codec {
            name: name.into(),
            profile: Some(frame.profile().into()),
            rfc6381: (frame.layer == 3).then(|| "mp3".into()),
            ..Codec::default()
        },
    );
    let declared_frames = index.as_ref().and_then(|index| index.frames);
    let mut walk = Walk::default();
    if declared_frames.is_none() && start < audio_end {
        walk = Walk::read(source, start, audio_end, frame);
    }
    let frames = declared_frames.or_else(|| walk.complete.then_some(walk.frames));
    let samples = frames.and_then(|frames| frames.checked_mul(u64::from(frame.samples)));
    let trim = index
        .as_ref()
        .map_or(0, |index| index.delay + index.padding);
    track.length = samples
        .and_then(|samples| samples.checked_sub(u64::from(trim)))
        .and_then(|samples| Time::new(samples, frame.sample_rate));
    let constant_rate = if index.as_ref().is_some_and(|index| index.name == "Info") {
        frame_at(source, start, audio_end)
            .filter(|audio| frame.same_timing(*audio))
            .and_then(|audio| audio.bit_rate)
    } else if walk.complete && !walk.variable {
        walk.first_rate
    } else {
        None
    };
    let coded_bytes = if declared_frames.is_some() {
        index_bytes.map(|bytes| bytes - (start - tag_end))
    } else {
        walk.complete.then_some(walk.bytes)
    };
    let coded_length = samples.and_then(|samples| Time::new(samples, frame.sample_rate));
    track.bit_rate = constant_rate
        .map(u64::from)
        .or_else(|| rate_of(coded_bytes?, coded_length?));
    let estimate = if walk.limit && track.length.is_none() {
        walk.estimate(audio_bytes, frame)
    } else {
        None
    };

    if index_bytes.is_some_and(|bytes| bytes > available) {
        media.problems.push(Problem::cut_short(
            "The MPEG seek header names more bytes than are present.",
        ));
    } else if walk.cut || frame.size.is_some_and(|size| size > available) {
        media.problems.push(Problem::cut_short(
            "An MPEG frame extends past the end of the sound data.",
        ));
    }

    media.structure.enter("Sound data", start, audio_bytes);
    if let Some(index) = &index {
        media.structure.fact("rate mode", index.rate_mode);
    } else if walk.variable {
        media.structure.fact("rate mode", "variable");
    } else if walk.complete {
        media.structure.fact("rate mode", "constant");
    }
    if let Some(frames) = frames {
        media.structure.fact("frames", frames);
    }
    media.structure.leave();

    tail.outline(&mut media, !has_id3);
    media.tracks.push(track);
    let mut info = media.into_info(source)?;
    if let Some(estimate) = estimate {
        for part in &mut info.parts {
            if let InfoPart::Rows {
                title: Some(title),
                rows,
            } = part
            {
                if title == "Sound" {
                    rows.insert(
                        0,
                        InfoRow::new("Length", format!("about {}", estimate.words())),
                    );
                    break;
                }
            }
        }
    }
    Ok(info)
}

#[derive(Clone, Copy)]
struct Frame {
    version: u8,
    layer: u8,
    mode: u8,
    crc: bool,
    sample_rate: u32,
    bit_rate: Option<u32>,
    samples: u32,
    size: Option<u64>,
}

impl Frame {
    fn parse(bytes: &[u8]) -> Option<Self> {
        const V1_I: [u16; 15] = [
            0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
        ];
        const V1_II: [u16; 15] = [
            0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
        ];
        const V1_III: [u16; 15] = [
            0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ];
        const V2_I: [u16; 15] = [
            0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
        ];
        const V2_II_III: [u16; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];

        let [0xff, flags, encoding, options, ..] = *bytes else {
            return None;
        };
        if flags & 0xe0 != 0xe0 || options & 3 == 2 {
            return None;
        }
        let version = (flags >> 3) & 3;
        let layer = 4 - ((flags >> 1) & 3);
        let divisor = match version {
            3 => 1,
            2 => 2,
            0 => 4,
            _ => return None,
        };
        let sample_rate =
            *[44_100, 48_000, 32_000].get(usize::from((encoding >> 2) & 3))? / divisor;
        let (rates, samples, slot_bytes) = match (version, layer) {
            (3, 1) => (&V1_I, 384, 4),
            (3, 2) => (&V1_II, 1152, 1),
            (3, 3) => (&V1_III, 1152, 1),
            (_, 1) => (&V2_I, 384, 4),
            (_, 2) => (&V2_II_III, 1152, 1),
            (_, 3) => (&V2_II_III, 576, 1),
            _ => return None,
        };
        let rate = u32::from(*rates.get(usize::from(encoding >> 4))?) * 1000;
        let bit_rate = (rate > 0).then_some(rate);
        let padding = u32::from((encoding >> 1) & 1);
        let size = bit_rate.map(|rate| {
            let slots = samples / 8 / slot_bytes * rate / sample_rate;
            u64::from((slots + padding) * slot_bytes)
        });
        Some(Self {
            version,
            layer,
            mode: options >> 6,
            crc: flags & 1 == 0,
            sample_rate,
            bit_rate,
            samples,
            size,
        })
    }

    fn name(self) -> &'static str {
        match self.layer {
            1 => "MP1",
            2 => "MP2",
            _ => "MP3",
        }
    }

    fn profile(self) -> &'static str {
        match self.version {
            3 => "MPEG-1",
            2 => "MPEG-2",
            _ => "MPEG-2.5",
        }
    }

    fn channels(self) -> u16 {
        if self.mode == 3 {
            1
        } else {
            2
        }
    }

    fn channel_mode(self) -> &'static str {
        match self.mode {
            0 => "stereo",
            1 => "joint stereo",
            2 => "dual channel",
            _ => "mono",
        }
    }

    fn same_timing(self, other: Self) -> bool {
        (self.version, self.layer, self.sample_rate)
            == (other.version, other.layer, other.sample_rate)
    }
}

fn frame_at(source: &mut Source, at: u64, end: u64) -> Option<Frame> {
    if end.checked_sub(at)? < 4 {
        return None;
    }
    Frame::parse(&source.bytes(at, 4).ok()?)
}

#[derive(Default)]
struct Walk {
    frames: u64,
    bytes: u64,
    uniform_size: Option<u64>,
    first_rate: Option<u32>,
    variable: bool,
    complete: bool,
    limit: bool,
    cut: bool,
}

impl Walk {
    fn read(source: &mut Source, mut at: u64, end: u64, first: Frame) -> Self {
        let mut walk = Self::default();
        for _ in 0..MAX_FRAMES {
            let Some(frame) = frame_at(source, at, end).filter(|frame| first.same_timing(*frame))
            else {
                return walk;
            };
            let Some(size) = frame.size else {
                return walk;
            };
            if size > end - at {
                walk.cut = true;
                return walk;
            }
            if walk.frames == 0 {
                walk.first_rate = frame.bit_rate;
                walk.uniform_size = Some(size);
            } else {
                walk.variable |= walk.first_rate != frame.bit_rate;
                if walk.uniform_size != Some(size) {
                    walk.uniform_size = None;
                }
            }
            walk.frames += 1;
            walk.bytes += size;
            at += size;
            if at == end {
                walk.complete = true;
                return walk;
            }
        }
        // An aligned small tail can still be verified header by header. A
        // change of rate can fit the same slots, so alignment alone is not
        // a frame count.
        if let Some(size) = walk.uniform_size.filter(|_| !walk.variable) {
            let remaining = end - at;
            let frames = remaining / size;
            if remaining.is_multiple_of(size)
                && frames <= MAX_FINAL_FRAMES
                && (0..frames).all(|i| {
                    frame_at(source, at + i * size, end).is_some_and(|tail| {
                        first.same_timing(tail)
                            && tail.size == Some(size)
                            && tail.bit_rate == walk.first_rate
                    })
                })
            {
                walk.frames += frames;
                walk.bytes += remaining;
                walk.complete = true;
                return walk;
            }
        }
        walk.limit = true;
        walk
    }

    fn estimate(&self, bytes: u64, frame: Frame) -> Option<Time> {
        let measured = u128::from(self.bytes);
        let samples = u128::from(self.frames) * u128::from(frame.samples);
        let estimated = (u128::from(bytes) * samples + measured / 2).checked_div(measured)?;
        Time::new(u64::try_from(estimated).ok()?, frame.sample_rate)
    }
}

struct Index {
    name: &'static str,
    at: u64,
    size: u64,
    rate_mode: &'static str,
    frames: Option<u64>,
    bytes: Option<u64>,
    quality: Option<u32>,
    toc_entries: Option<u32>,
    writer: Option<String>,
    delay: u32,
    padding: u32,
}

impl Index {
    fn read(source: &mut Source, start: u64, available: u64, frame: Frame) -> Option<Self> {
        if frame.layer != 3 {
            return None;
        }
        let size = frame.size?.min(available);
        let side_info = match (frame.version, frame.channels()) {
            (3, 1) => 17,
            (3, _) => 32,
            (_, 1) => 9,
            _ => 17,
        };
        let at = 4 + side_info;
        // LAME uses the usual marker position even with CRC. Also allow
        // encoders that place it after both side information and CRC.
        for at in [Some(at), frame.crc.then_some(at + 2)]
            .into_iter()
            .flatten()
        {
            if let Some(index) = Self::xing(source, start, at, size) {
                return Some(index);
            }
        }
        Self::vbri(source, start, size)
    }

    fn xing(source: &mut Source, start: u64, at: u64, end: u64) -> Option<Self> {
        let available = end.checked_sub(at)?;
        if available < 8 {
            return None;
        }
        let marker = source.bytes(start + at, 8).ok()?;
        let (name, rate_mode) = match marker.get(..4)? {
            b"Xing" => ("Xing", "variable"),
            b"Info" => ("Info", "constant"),
            _ => return None,
        };
        // Flags, frame and byte totals, a 100-byte TOC, quality and the
        // 36-byte LAME extension are the most this header can hold.
        let bytes = source
            .bytes(start + at + 8, (available - 8).min(148))
            .ok()?;
        let flags = be32(&marker, 4)?;
        let mut cursor = 0;
        let mut field = |flag| {
            if flags & flag == 0 {
                return None;
            }
            let value = be32(&bytes, cursor);
            cursor += 4;
            value
        };
        let frames = field(1).filter(|&n| n > 0).map(u64::from);
        let count = field(2).filter(|&n| n > 0).map(u64::from);
        let toc = if flags & 4 != 0 {
            let table = bytes.get(cursor..cursor + 100);
            cursor += 100;
            table.map(|_| 100)
        } else {
            None
        };
        let quality = if flags & 8 != 0 {
            let value = be32(&bytes, cursor);
            cursor += 4;
            value
        } else {
            None
        };
        let (writer, delay, padding, extension) =
            bytes.get(cursor..).and_then(encoder).unwrap_or_default();
        Some(Self {
            name,
            at,
            size: (8 + cursor as u64 + extension).min(available),
            rate_mode,
            frames,
            bytes: count,
            quality,
            toc_entries: toc,
            writer,
            delay,
            padding,
        })
    }

    fn vbri(source: &mut Source, start: u64, end: u64) -> Option<Self> {
        const AT: u64 = 36;
        let len = end.checked_sub(AT)?;
        if len < 18 {
            return None;
        }
        let bytes = source.bytes(start + AT, len.min(26)).ok()?;
        if !bytes.starts_with(b"VBRI") || be16(&bytes, 4)? != 1 {
            return None;
        }
        let toc_entries = be16(&bytes, 18).map(u32::from);
        let toc_size = u64::from(toc_entries.unwrap_or_default())
            * u64::from(be16(&bytes, 22).unwrap_or_default());
        Some(Self {
            name: "VBRI",
            at: AT,
            size: len.min(26 + toc_size),
            rate_mode: "variable",
            frames: be32(&bytes, 14).filter(|&n| n > 0).map(u64::from),
            bytes: be32(&bytes, 10).filter(|&n| n > 0).map(u64::from),
            quality: be16(&bytes, 8).map(u32::from),
            toc_entries,
            writer: None,
            delay: 0,
            padding: 0,
        })
    }

    fn outline(&self, media: &mut Media, start: u64) {
        let outline = &mut media.structure;
        outline.enter(self.name, start + self.at, self.size);
        outline.fact("rate mode", self.rate_mode);
        if let Some(frames) = self.frames {
            outline.fact("frames", frames);
        }
        if let Some(bytes) = self.bytes {
            outline.fact("bytes", bytes);
        }
        if let Some(quality) = self.quality {
            outline.fact("quality", quality);
        }
        if let Some(entries) = self.toc_entries {
            outline.fact("table entries", entries);
        }
        if let Some(writer) = &self.writer {
            outline.fact("encoder", writer.as_str());
        }
        if self.delay != 0 || self.padding != 0 {
            outline.fact("encoder delay", self.delay);
            outline.fact("encoder padding", self.padding);
        }
        outline.leave();
    }
}

/// LAME's extension is also written by Lavc and Lavf. The two trim counts
/// are 12-bit sample counts packed into three bytes.
fn encoder(bytes: &[u8]) -> Option<(Option<String>, u32, u32, u64)> {
    let word = bytes.get(..9)?;
    if ![b"LAME", b"Lavc", b"Lavf"]
        .iter()
        .any(|prefix| word.starts_with(*prefix))
    {
        return None;
    }
    let word = std::str::from_utf8(word.split(|&byte| byte == 0).next()?)
        .ok()?
        .trim_end();
    let writer = Some(word.to_owned());
    if let Some(&[a, b, c]) = bytes.get(21..).and_then(<[u8]>::first_chunk) {
        let delay = u32::from(a) << 4 | u32::from(b) >> 4;
        let padding = u32::from(b & 0xf) << 8 | u32::from(c);
        Some((writer, delay, padding, bytes.len().min(36) as u64))
    } else {
        Some((writer, 0, 0, 9))
    }
}

struct Tail {
    sound_end: u64,
    id3: Option<(u64, Vec<u8>)>,
    ape: Option<(u64, u64, u32, u32)>,
}

impl Tail {
    fn read(source: &mut Source, start: u64) -> Self {
        let mut end = source.size;
        let mut id3 = None;
        if end - start >= 128 {
            let at = end - 128;
            if source.bytes(at, 3).is_ok_and(|bytes| bytes == b"TAG") {
                if let Ok(bytes) = source.bytes(at, 128) {
                    id3 = Some((at, bytes));
                    end = at;
                }
            }
        }
        let ape = (end - start >= 32)
            .then(|| Self::ape(source, start, end))
            .flatten();
        if let Some((at, ..)) = ape {
            end = at;
        }
        Self {
            sound_end: end,
            id3,
            ape,
        }
    }

    fn ape(source: &mut Source, start: u64, end: u64) -> Option<(u64, u64, u32, u32)> {
        let footer = source.bytes(end - 32, 32).ok()?;
        if !footer.starts_with(b"APETAGEX") {
            return None;
        }
        let version = le32(&footer, 8)?;
        let bytes = u64::from(le32(&footer, 12)?);
        let items = le32(&footer, 16)?;
        if version != 2000 || !(32..=end - start).contains(&bytes) {
            return None;
        }
        let mut at = end - bytes;
        if le32(&footer, 20)? & 0x8000_0000 != 0
            && at - start >= 32
            && source
                .bytes(at - 32, 8)
                .is_ok_and(|head| head == b"APETAGEX")
        {
            at -= 32;
        }
        Some((at, end - at, version, items))
    }

    fn outline(self, media: &mut Media, use_id3: bool) {
        if let Some((at, size, version, items)) = self.ape {
            media.structure.enter("APEv2", at, size);
            media.structure.fact("version", version);
            media.structure.fact("items", items);
            media.structure.leave();
        }
        if let Some((at, bytes)) = self.id3 {
            let track = match bytes.get(125..127) {
                Some([0, number @ 1..=255]) => Some(*number),
                _ => None,
            };
            media.structure.enter("ID3v1", at, 128);
            media
                .structure
                .fact("version", if track.is_some() { "1.1" } else { "1.0" });
            media.structure.leave();
            if !use_id3 {
                return;
            }
            for (label, range) in [
                ("Title", 3..33),
                ("Artist", 33..63),
                ("Album", 63..93),
                ("Year", 93..97),
                ("Comment", 97..if track.is_some() { 125 } else { 127 }),
            ] {
                if let Some(bytes) = bytes.get(range).and_then(|b| b.split(|&b| b == 0).next()) {
                    add_tag(media, label, latin1(bytes));
                }
            }
            if let Some(track) = track {
                add_tag(media, "Track", track.to_string());
            }
            if let Some(name) = bytes.get(127).and_then(|&n| genre(n)) {
                add_tag(media, "Genre", name.into());
            }
        }
    }
}

fn be16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(*bytes.get(at..)?.first_chunk()?))
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(*bytes.get(at..)?.first_chunk()?))
}

fn le32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

fn sync_safe(bytes: &[u8]) -> Option<u64> {
    bytes.iter().try_fold(0, |value, &byte| {
        (byte < 128).then_some((value << 7) | u64::from(byte))
    })
}

/// Reads fields, counting physical offsets even when an ID3 encoder escaped
/// 0xff. ID3v2.2 and v2.3 apply escaping to the whole tag. In v2.4 the sizes
/// already count escaped bytes and the setting applies to each frame body.
struct TagCursor {
    at: u64,
    end: u64,
    unsync: bool,
}

impl TagCursor {
    fn raw(&mut self, source: &mut Source, len: u64) -> Option<Vec<u8>> {
        let end = self.at.checked_add(len)?;
        if end > self.end {
            return None;
        }
        let bytes = source.bytes(self.at, len).ok()?;
        self.at = end;
        Some(bytes)
    }

    fn take(&mut self, source: &mut Source, len: u64) -> Option<Vec<u8>> {
        if !self.unsync {
            return self.raw(source, len);
        }
        let mut bytes = Vec::new();
        let mut escaped = false;
        while bytes.len() < len as usize {
            for byte in self.raw(source, len - bytes.len() as u64)? {
                if escaped && byte == 0 {
                    escaped = false;
                } else {
                    bytes.push(byte);
                    escaped = byte == 0xff;
                }
            }
        }
        if escaped && self.at < self.end && source.bytes(self.at, 1).ok()?.as_slice() == [0] {
            self.at += 1;
        }
        Some(bytes)
    }

    fn skip(&mut self, source: &mut Source, len: u64) -> Option<()> {
        if self.unsync {
            // The physical distance is unknown without counting escapes.
            (len <= MAX_TEXT).then_some(())?;
            self.take(source, len)?;
        } else {
            self.at = self.at.checked_add(len).filter(|&end| end <= self.end)?;
        }
        Some(())
    }
}

fn id3(source: &mut Source, media: &mut Media, version: u8, flags: u8, end: u64, tag_end: u64) {
    media.structure.enter("ID3v2", 0, tag_end);
    media.structure.fact("version", format!("2.{version}"));
    id3_frames(source, media, version, flags, end);
    media.structure.leave();
}

fn id3_frames(
    source: &mut Source,
    media: &mut Media,
    version: u8,
    flags: u8,
    end: u64,
) -> Option<()> {
    let unsync = flags & 0x80 != 0;
    let mut cursor = TagCursor {
        at: 10,
        end,
        unsync: unsync && version < 4,
    };
    let header_len = match version {
        2 if flags & 0x40 == 0 => 6,
        3 | 4 => 10,
        _ => return None,
    };
    if version >= 3 && flags & 0x40 != 0 {
        let size = cursor.take(source, 4)?;
        let skip = if version == 3 {
            u64::from(be32(&size, 0)?)
        } else {
            sync_safe(&size)?.checked_sub(4)?
        };
        cursor.skip(source, skip)?;
    }

    let mut pictures_left = MAX_TAG_PICTURES;
    for _ in 0..MAX_TAG_FRAMES {
        let at = cursor.at;
        if cursor.unsync && at > MAX_OLD_UNSYNC_BYTES {
            break;
        }
        let header = cursor.take(source, header_len)?;
        let (id, size, settings) = match header.as_slice() {
            [id @ .., hi, mid, lo] if version == 2 => (
                id,
                (u64::from(*hi) << 16) | (u64::from(*mid) << 8) | u64::from(*lo),
                0,
            ),
            [_, _, _, _, size @ .., _, settings] => (
                header.get(..4)?,
                if version == 4 {
                    sync_safe(size)?
                } else {
                    u64::from(be32(size, 0)?)
                },
                *settings,
            ),
            _ => return None,
        };
        if !id.iter().copied().all(id_byte) || size > cursor.end - cursor.at {
            break;
        }
        let id = std::str::from_utf8(id).ok()?;
        let picture = matches!(id, "PIC" | "APIC");
        let compressed_or_encrypted = match version {
            3 => settings & 0xc0 != 0,
            4 => settings & 0x0c != 0,
            _ => false,
        };
        let prefix = match version {
            3 => u64::from(settings & 0x20 != 0),
            4 => u64::from(settings & 0x40 != 0) + 4 * u64::from(settings & 1 != 0),
            _ => 0,
        };
        media.structure.enter(id, at, header_len + size);
        let start = cursor.at;
        let mut body = TagCursor {
            at: start,
            end: if cursor.unsync {
                cursor.end
            } else {
                start + size
            },
            unsync: cursor.unsync || (version == 4 && (unsync || settings & 2 != 0)),
        };
        let content = size.checked_sub(prefix);
        let can_decode = !compressed_or_encrypted && content.is_some();
        if picture {
            if can_decode && pictures_left > 0 {
                pictures_left -= 1;
                if let Some(fact) = body
                    .take(source, prefix)
                    .and_then(|_| picture_header(source, &mut body, version, content?))
                {
                    media.structure.fact("type", fact.format);
                    media.structure.fact("kind", fact.kind);
                    let payload_size = if cursor.unsync {
                        // In v2.2 and v2.3 the frame reports its unescaped size.
                        size - prefix - fact.header_bytes
                    } else {
                        body.end - body.at
                    };
                    media.structure.fact("picture bytes", payload_size);
                }
            }
        } else if let Some(label) = tag_label(id).filter(|&label| {
            can_decode
                && (media.tags.len() < MAX_TAGS || (label == "Writer" && media.writer.is_none()))
        }) {
            let text = if cursor.unsync {
                body.take(source, size.min(MAX_TEXT))
            } else {
                body.raw(source, size.min(MAX_TEXT)).map(|bytes| {
                    if body.unsync {
                        unescape(bytes)
                    } else {
                        bytes
                    }
                })
            };
            if let Some(text) = text
                .as_deref()
                .and_then(|bytes| bytes.get(prefix as usize..))
                .and_then(|bytes| tag_text(label, bytes))
            {
                if label == "Writer" {
                    media.writer = Some(text);
                } else {
                    add_tag(media, label, text);
                }
            }
            if cursor.unsync && size <= MAX_TEXT {
                cursor.at = body.at;
                media.structure.leave();
                // A failed logical read leaves no reliable next frame.
                text.as_ref()?;
                continue;
            }
        }
        media.structure.leave();
        if cursor.unsync {
            // An escaped picture has no separately stored physical size.
            // The tag's own end is known, so audio is still reached by seek.
            if picture {
                break;
            }
            cursor.skip(source, size)?;
        } else {
            cursor.at += size;
        }
    }
    Some(())
}

fn unescape(mut bytes: Vec<u8>) -> Vec<u8> {
    let mut escaped = false;
    bytes.retain(|&byte| {
        let keep = !(escaped && byte == 0);
        escaped = byte == 0xff;
        keep
    });
    bytes
}

fn id_byte(byte: u8) -> bool {
    byte.is_ascii_uppercase() || byte.is_ascii_digit()
}

struct PictureHeader {
    format: String,
    kind: String,
    header_bytes: u64,
}

fn picture_header(
    source: &mut Source,
    cursor: &mut TagCursor,
    version: u8,
    len: u64,
) -> Option<PictureHeader> {
    let mut remaining = len.min(MAX_PICTURE_HEADER);
    let mut take = |len| {
        remaining = remaining.checked_sub(len)?;
        cursor.take(source, len)
    };
    let encoding = *take(1)?.first()?;
    let format = if version == 2 {
        String::from_utf8_lossy(&take(3)?).into_owned()
    } else {
        let mut mime = Vec::new();
        loop {
            let byte = *take(1)?.first()?;
            if byte == 0 {
                break;
            }
            mime.push(byte);
        }
        String::from_utf8_lossy(&mime).into_owned()
    };
    let kind = *take(1)?.first()?;
    let width = match encoding {
        0 | 3 => 1,
        1 | 2 => 2,
        _ => return None,
    };
    loop {
        if take(width)?.iter().all(|&byte| byte == 0) {
            break;
        }
    }
    let kind = [
        "Other",
        "File icon",
        "Other file icon",
        "Front cover",
        "Back cover",
        "Leaflet",
        "Media",
        "Lead artist",
        "Artist",
        "Conductor",
        "Band",
        "Composer",
        "Lyricist",
        "Recording location",
        "During recording",
        "During performance",
        "Video capture",
        "Bright coloured fish",
        "Illustration",
        "Band logo",
        "Publisher logo",
    ]
    .get(usize::from(kind))
    .map_or_else(|| kind.to_string(), |label| (*label).into());
    Some(PictureHeader {
        format,
        kind,
        header_bytes: len.min(MAX_PICTURE_HEADER) - remaining,
    })
}

fn tag_label(id: &str) -> Option<&'static str> {
    Some(match id {
        "TT2" | "TIT2" => "Title",
        "TP1" | "TPE1" => "Artist",
        "TAL" | "TALB" => "Album",
        "TYE" | "TYER" | "TDRC" => "Year",
        "TRK" | "TRCK" => "Track",
        "TPA" | "TPOS" => "Disc",
        "TCM" | "TCOM" => "Composer",
        "TCO" | "TCON" => "Genre",
        "COM" | "COMM" => "Comment",
        "TSS" | "TSSE" | "TEN" | "TENC" => "Writer",
        _ => return None,
    })
}

fn tag_text(label: &str, bytes: &[u8]) -> Option<String> {
    let (&encoding, mut bytes) = bytes.split_first()?;
    let comment = label == "Comment";
    if comment {
        bytes = bytes.get(3..)?;
    }
    let mut values = match encoding {
        0 | 3 => bytes
            .split(|&byte| byte == 0)
            .skip(usize::from(comment))
            .map(|value| {
                if encoding == 0 {
                    latin1(value)
                } else {
                    String::from_utf8_lossy(value).into_owned()
                }
            })
            .collect::<Vec<_>>(),
        1 | 2 => {
            let mut little = false;
            if encoding == 1 {
                // Detect the byte order once, then carry it between values.
                little = bytes.starts_with(&[0xff, 0xfe]);
            }
            let mut values = Vec::new();
            let mut start = 0;
            for (index, pair) in bytes.chunks_exact(2).enumerate() {
                if pair == [0, 0] {
                    let end = index * 2;
                    values.push(utf16(bytes.get(start..end)?, encoding, &mut little));
                    start = end + 2;
                }
            }
            values.push(utf16(bytes.get(start..)?, encoding, &mut little));
            if comment {
                values = values.into_iter().skip(1).collect();
            }
            values
        }
        _ => return None,
    };
    values.retain(|value| !value.trim().is_empty());
    if label == "Genre" {
        for value in &mut values {
            let id = value
                .strip_prefix('(')
                .and_then(|value| value.strip_suffix(')'))
                .unwrap_or(value);
            if let Some(name) = id.parse().ok().and_then(genre) {
                *value = name.into();
            }
        }
    }
    (!values.is_empty()).then(|| values.join(", "))
}

fn utf16(mut bytes: &[u8], encoding: u8, little: &mut bool) -> String {
    if encoding == 1 {
        match bytes {
            [0xff, 0xfe, rest @ ..] => {
                *little = true;
                bytes = rest;
            }
            [0xfe, 0xff, rest @ ..] => {
                *little = false;
                bytes = rest;
            }
            _ => {}
        }
    }
    let units = bytes.chunks_exact(2).filter_map(|pair| {
        let pair = *pair.first_chunk()?;
        Some(if *little {
            u16::from_le_bytes(pair)
        } else {
            u16::from_be_bytes(pair)
        })
    });
    char::decode_utf16(units)
        .map(|ch| ch.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

fn add_tag(media: &mut Media, name: &str, value: String) {
    let value = value.trim();
    if media.tags.len() < MAX_TAGS && !value.is_empty() {
        media.tags.push((name.into(), value.into()));
    }
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().copied().map(char::from).collect()
}

fn genre(id: u8) -> Option<&'static str> {
    concat!(
        "Blues|Classic Rock|Country|Dance|Disco|Funk|Grunge|Hip-Hop|Jazz|Metal|New Age|Oldies|Other|Pop|R&B|Rap|Reggae|Rock|Techno|Industrial|",
        "Alternative|Ska|Death Metal|Pranks|Soundtrack|Euro-Techno|Ambient|Trip-Hop|Vocal|Jazz+Funk|Fusion|Trance|Classical|Instrumental|Acid|House|Game|Sound Clip|Gospel|Noise|",
        "AlternRock|Bass|Soul|Punk|Space|Meditative|Instrumental Pop|Instrumental Rock|Ethnic|Gothic|Darkwave|Techno-Industrial|Electronic|Pop-Folk|Eurodance|Dream|Southern Rock|Comedy|Cult|Gangsta|",
        "Top 40|Christian Rap|Pop/Funk|Jungle|Native American|Cabaret|New Wave|Psychedelic|Rave|Showtunes|Trailer|Lo-Fi|Tribal|Acid Punk|Acid Jazz|Polka|Retro|Musical|Rock & Roll|Hard Rock|",
        "Folk|Folk-Rock|National Folk|Swing|Fast Fusion|Bebob|Latin|Revival|Celtic|Bluegrass|Avantgarde|Gothic Rock|Progressive Rock|Psychedelic Rock|Symphonic Rock|Slow Rock|Big Band|Chorus|Easy Listening|Acoustic|",
        "Humour|Speech|Chanson|Opera|Chamber Music|Sonata|Symphony|Booty Bass|Primus|Porn Groove|Satire|Slow Jam|Club|Tango|Samba|Folklore|Ballad|Power Ballad|Rhythmic Soul|Freestyle|",
        "Duet|Punk Rock|Drum Solo|A Cappella|Euro-House|Dance Hall|Goa|Drum & Bass|Club-House|Hardcore|Terror|Indie|BritPop|Negerpunk|Polsk Punk|Beat|Christian Gangsta Rap|Heavy Metal|Black Metal|Crossover|",
        "Contemporary Christian|Christian Rock|Merengue|Salsa|Thrash Metal|Anime|JPop|Synthpop",
    )
    .split('|')
    .nth(usize::from(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::io::Cursor;

    const PLAIN: &[u8] = include_bytes!("../../../tests/fixtures/file-info/mp3/plain.mp3");

    fn sync_bytes(size: usize) -> [u8; 4] {
        [21, 14, 7, 0].map(|shift| ((size >> shift) & 0x7f) as u8)
    }

    fn tagged(version: u8, flags: u8, tag: &[u8]) -> Vec<u8> {
        let mut bytes = b"ID3".to_vec();
        bytes.extend([version, 0, flags]);
        bytes.extend(sync_bytes(tag.len()));
        bytes.extend(tag);
        bytes.extend(PLAIN);
        bytes
    }

    fn inspect(bytes: Vec<u8>) -> Value {
        let mut source = Source::new(Cursor::new(bytes)).unwrap();
        serde_json::to_value(read(&mut source).unwrap()).unwrap()
    }

    #[test]
    fn id3v22_accepts_latin1_and_big_endian_utf16_values() {
        let bytes = tagged(2, 0, b"TT2\0\0\x05\0Caf\xe9TP1\0\0\x07\x02\0A\0\0\0B");
        let reply = inspect(bytes);
        let tags = &reply["parts"][1]["rows"];
        assert_eq!(tags[0]["value"], "Café");
        assert_eq!(tags[1]["value"], "A, B");
    }

    #[test]
    fn id3v23_unsynchronisation_preserves_the_next_frame_and_utf16_byte_order() {
        let bytes = tagged(
            3,
            0x80,
            b"TIT2\0\0\0\x04\0\0\0\xff\0\xe0!TPE1\0\0\0\x09\0\0\x01\xff\0\xfeA\0\0\0B\0",
        );
        let reply = inspect(bytes);
        let tags = &reply["parts"][1]["rows"];
        assert_eq!(tags[0]["value"], "ÿà!");
        assert_eq!(tags[1]["value"], "A, B");
    }

    #[test]
    fn id3v24_unsynchronisation_uses_the_stored_frame_size() {
        let bytes = tagged(
            4,
            0,
            b"TIT2\0\0\0\x05\0\x02\0\xff\0\xe0!TPE1\0\0\0\x06\0\0\x03A\0B\0C",
        );
        let reply = inspect(bytes);
        let tags = &reply["parts"][1]["rows"];
        assert_eq!(tags[0]["value"], "ÿà!");
        assert_eq!(tags[1]["value"], "A, B, C");
    }

    #[test]
    fn vbri_preserves_its_counts_and_an_ape_footer_stays_out_of_the_audio() {
        let mut bytes = PLAIN.to_vec();
        bytes[36..54].copy_from_slice(b"VBRI\0\x01\0\0\0\x42\0\0\x04\xe6\0\0\0\x07");
        bytes.extend(b"APETAGEX");
        bytes.extend(2000_u32.to_le_bytes());
        bytes.extend(32_u32.to_le_bytes());
        bytes.extend([0; 16]);
        let reply = inspect(bytes);
        let outline = &reply["pages"]["structure"]["parts"][0]["value"];
        assert_eq!(outline["First frame"]["VBRI"]["frames"], 7);
        assert_eq!(outline["First frame"]["VBRI"]["bytes"], 1254);
        assert_eq!(outline["APEv2"]["at"], 1254);
        assert_eq!(reply["media"]["duration_ms"], 183);
    }

    #[test]
    fn an_incomplete_walk_of_variable_rate_audio_has_no_length() {
        let mut bytes = Vec::new();
        bytes.extend([0xff, 0xfb, 0x18, 0xc4]);
        bytes.resize(144, 0);
        let mut next = vec![0; 180];
        next[..4].copy_from_slice(&[0xff, 0xfb, 0x28, 0xc4]);
        for _ in 0..MAX_FRAMES {
            bytes.extend_from_slice(&next);
        }
        let reply = inspect(bytes);
        assert_eq!(reply["media"].get("duration_ms"), None);
        let outline = &reply["pages"]["structure"]["parts"][0]["value"];
        assert_eq!(outline["Sound data"]["rate mode"], "variable");
    }
    fn sound_row<'a>(reply: &'a Value, label: &str) -> Option<&'a str> {
        reply["parts"]
            .as_array()?
            .iter()
            .find(|part| part["title"] == "Sound")?["rows"]
            .as_array()?
            .iter()
            .find(|row| row["label"] == label)?["value"]
            .as_str()
    }

    #[test]
    fn mp3_disc_number_and_composer_are_visible() {
        let reply = inspect(tagged(
            3,
            0,
            b"TPOS\0\0\0\x04\0\0\x031/2TCOM\0\0\0\x04\0\0\x03Foo",
        ));
        let tags = reply["parts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|part| part["title"] == "Tags")
            .unwrap();
        assert_eq!(
            tags["rows"],
            serde_json::json!([
                {"label": "Disc", "value": "1/2"},
                {"label": "Composer", "value": "Foo"},
            ])
        );
    }

    #[test]
    fn mp3_length_after_a_bounded_walk_is_an_estimate() {
        // A 48 kHz stream with 96-byte frames at 32 kbit/s and a final
        // 576-byte frame at 192 kbit/s. The tail also fits six 96-byte slots.
        let mut first = [0; 96];
        first[..4].copy_from_slice(&[0xff, 0xfb, 0x14, 0xc4]);
        let mut bytes = first.repeat(MAX_FRAMES as usize);
        let mut last = [0; 576];
        last[..4].copy_from_slice(&[0xff, 0xfb, 0xb4, 0xc4]);
        bytes.extend(last);
        let reply = inspect(bytes);
        assert_eq!(reply["media"].get("duration_ms"), None);
        assert!(sound_row(&reply, "Length").unwrap().starts_with("about "));
        assert_eq!(sound_row(&reply, "Bit rate"), None);
    }

    #[test]
    fn mp3_bitrate_uses_the_encoded_duration_before_gapless_trim() {
        let constant =
            inspect(include_bytes!("../../../tests/fixtures/file-info/mp3/constant.mp3").to_vec());
        assert_eq!(sound_row(&constant, "Bit rate"), Some("96 kbit/s"));
        let variable =
            inspect(include_bytes!("../../../tests/fixtures/file-info/mp3/variable.mp3").to_vec());
        // 1406 coded bytes in seven 1152-sample frames at 44.1 kHz.
        assert_eq!(sound_row(&variable, "Bit rate"), Some("62 kbit/s"));
    }

    #[test]
    fn mp3_does_not_read_discarded_tag_bodies() {
        let mut tag = Vec::new();
        for _ in 0..128 {
            tag.extend(b"TCON");
            tag.extend(sync_bytes(4096));
            tag.extend([0, 0, 3]);
            tag.extend(b"147\0".repeat(1023));
            tag.extend([0; 3]);
        }
        let mut source = Source::new(Cursor::new(tagged(4, 0, &tag))).unwrap();
        let before = source.left;
        let reply = read(&mut source).unwrap();
        assert_eq!(
            reply.parts.iter().find_map(|part| match part {
                crate::api::schema::InfoPart::Rows {
                    title: Some(title),
                    rows,
                } if title == "Tags" => Some(rows.len()),
                _ => None,
            }),
            Some(32)
        );
        assert!(
            before - source.left < 150_000,
            "read {} bytes",
            before - source.left
        );
    }

    #[test]
    fn mp3_bounds_picture_and_frame_header_work() {
        let picture = b"APIC\0\0\0\x0f\0\0\0image/png\0\x03A\0!";
        let empty = b"PRIV\0\0\0\0\0\0";
        let mut tag = picture.repeat(20);
        tag.extend(empty.repeat(1024));
        let reply = inspect(tagged(4, 0, &tag));
        let id3 = reply["pages"]["structure"]["parts"][0]["value"]["ID3v2"]
            .as_object()
            .unwrap();
        assert_eq!(id3["APIC"]["type"], "image/png");
        assert!(id3
            .get("APIC 9")
            .is_none_or(|pic| pic.get("type").is_none()));
        assert!(id3.len() <= 259);
    }
}
