//! Ogg page headers and the packets that identify their logical streams.

use std::ops::Range;

use super::super::{display, Malformed, Source};
use super::shown::Shown;
use super::{
    xiph, Codec, Kind, Media, Outline, Picture, Pixels, Problem, Rate, Sound, Time, Track,
    UnreadTracks, MAX_TAGS, MAX_TRACKS,
};
use crate::api::schema::FormatInfo;

const CAPTURE: &[u8] = b"OggS";
const CONTINUED: u8 = 1;
const BOS: u8 = 2;
const EOS: u8 = 4;
const PAGE_HEAD: usize = 27;
const MAX_PAGE: u64 = PAGE_HEAD as u64 + 255 + 255 * 255;
const HEAD_PAGES: usize = 128;
const PACKET_LIMIT: usize = 512 * 1024;
const HEAD_BUDGET: usize = 4 * 1024 * 1024;
const COMMENT_TEXT_LIMIT: u64 = 4096;
const TAIL_STEP: u64 = 128 * 1024;
const TAIL_STEPS: usize = 16;
const LINK_PAGES: usize = 16_000;

#[derive(Clone, Copy)]
struct PageHead {
    flags: u8,
    serial: u32,
    sequence: u32,
    granule: Option<u64>,
    segments: u8,
}

impl PageHead {
    fn read(bytes: &[u8]) -> Option<Self> {
        if !bytes.starts_with(b"OggS\0") {
            return None;
        }
        let granule = le64(bytes, 6)?;
        Some(Self {
            flags: *bytes.get(5)?,
            serial: le32(bytes, 14)?,
            sequence: le32(bytes, 18)?,
            granule: (granule <= i64::MAX as u64).then_some(granule),
            segments: *bytes.get(26)?,
        })
    }

    fn page(self, at: u64, laces: &[u8]) -> Option<Page> {
        let body = at.checked_add(PAGE_HEAD as u64 + u64::from(self.segments))?;
        let size = laces.iter().map(|&lace| u64::from(lace)).sum();
        Some(Page {
            head: self,
            at,
            body,
            end: body.checked_add(size)?,
        })
    }
}

#[derive(Clone, Copy)]
struct Page {
    head: PageHead,
    at: u64,
    body: u64,
    end: u64,
}

impl Page {
    fn read(source: &mut Source, at: u64) -> Option<(Self, Vec<u8>)> {
        let head = PageHead::read(&source.bytes(at, PAGE_HEAD as u64).ok()?)?;
        let laces = source
            .bytes(at + PAGE_HEAD as u64, head.segments.into())
            .ok()?;
        Some((head.page(at, &laces)?, laces))
    }

    fn from_slice(bytes: &[u8], at: u64) -> Option<Self> {
        let head = PageHead::read(bytes)?;
        let laces = bytes.get(PAGE_HEAD..PAGE_HEAD + usize::from(head.segments))?;
        head.page(at, laces)
    }

    fn outline(&self, outline: &mut Outline, name: &str) {
        outline.enter(name, self.at, self.end - self.at);
        outline.fact("serial", self.head.serial);
        outline.fact("sequence", self.head.sequence);
        outline.fact("flags", u32::from(self.head.flags));
        if let Some(granule) = self.head.granule {
            outline.fact("granule", granule);
        }
    }
}

#[derive(Clone, Copy)]
enum Header {
    Identify,
    Opus,
    Vorbis,
    VorbisSetup,
    Flac(u16),
    Speex(u32),
    SpeexExtra(u32),
    Theora,
    TheoraSetup,
    Data,
    Done,
}

impl Header {
    fn comment_prefix(self) -> Option<&'static [u8]> {
        match self {
            Self::Opus => Some(b"OpusTags"),
            Self::Vorbis => Some(b"\x03vorbis"),
            _ => None,
        }
    }
}

struct Stream {
    serial: u32,
    ended: bool,
    stage: Header,
    packet: Vec<u8>,
    comment: Vec<Range<u64>>,
    track: Option<Track>,
    data_at: Option<u64>,
    has_data: bool,
    granule: Option<u64>,
    pre_skip: u16,
    theora_granule: Option<(u8, u64)>,
}

impl Stream {
    fn new(page: Page) -> Self {
        Self {
            serial: page.head.serial,
            ended: false,
            stage: Header::Identify,
            packet: Vec::new(),
            comment: Vec::new(),
            track: None,
            data_at: None,
            has_data: false,
            granule: None,
            pre_skip: 0,
            theora_granule: None,
        }
    }

    fn done(&self) -> bool {
        self.ended || matches!(self.stage, Header::Data | Header::Done)
    }

    fn packets(
        &mut self,
        source: &mut Source,
        page: Page,
        laces: &[u8],
        budget: &mut usize,
        media: &mut Media,
    ) {
        let mut at = page.body;
        let mut remaining = laces;
        let media_laces = matches!(self.stage, Header::Data).then_some(laces);
        if page.head.flags & CONTINUED == 0 {
            self.packet.clear();
            self.comment.clear();
        } else if self.packet.is_empty() && self.comment.is_empty() {
            // The beginning of this packet was on a missing page.
            let n = remaining
                .iter()
                .position(|&lace| lace < 255)
                .map_or(remaining.len(), |i| i + 1);
            let (skip, rest) = remaining.split_at(n);
            at += skip.iter().map(|&lace| u64::from(lace)).sum::<u64>();
            remaining = rest;
        }
        while !remaining.is_empty() && !self.done() {
            let end = remaining.iter().position(|&lace| lace < 255);
            let (piece, rest) = remaining.split_at(end.map_or(remaining.len(), |i| i + 1));
            let len: usize = piece.iter().map(|&lace| usize::from(lace)).sum();
            if self.stage.comment_prefix().is_some() {
                if !source.holds(at, len as u64) {
                    break;
                }
                // Keep the ranges, not the body of a packet that can carry
                // megabytes of cover art.
                self.comment.push(at..at + len as u64);
            } else {
                if len > *budget || len > PACKET_LIMIT - self.packet.len() {
                    self.packet.clear();
                    self.stage = Header::Done;
                    break;
                }
                let Ok(bytes) = source.bytes(at, len as u64) else {
                    break;
                };
                *budget -= len;
                self.packet.extend_from_slice(&bytes);
            }
            if end.is_some() {
                if self.stage.comment_prefix().is_some() {
                    self.read_comments(source, budget, media, Some((at, len as u64)));
                } else {
                    let packet = std::mem::take(&mut self.packet);
                    self.read_packet(&packet, at, len as u64, media);
                }
                if matches!(self.stage, Header::Data) {
                    self.data_at = Some(at + len as u64);
                }
            }
            at += len as u64;
            remaining = rest;
        }
        self.has_data |= matches!(self.stage, Header::Data)
            && page.end <= source.size
            && media_laces
                .unwrap_or(remaining)
                .iter()
                .any(|&lace| lace > 0);
    }

    fn read_comments(
        &mut self,
        source: &mut Source,
        budget: &mut usize,
        media: &mut Media,
        location: Option<(u64, u64)>,
    ) {
        let Some(prefix) = self.stage.comment_prefix() else {
            return;
        };
        let mut packet = CommentPacket::new(&mut self.comment);
        let identified = packet
            .read(source, budget, prefix.len() as u64)
            .is_some_and(|bytes| bytes == prefix);
        if identified {
            note_comments(media, packet.tags(source, budget).finish(), location);
        }
        if location.is_some() {
            self.stage = match (identified, self.stage) {
                (true, Header::Opus) => Header::Data,
                (true, Header::Vorbis) => Header::VorbisSetup,
                _ => Header::Done,
            };
        }
        self.comment.clear();
    }

    fn read_packet(&mut self, packet: &[u8], at: u64, size: u64, media: &mut Media) {
        let (comments, next) = match self.stage {
            Header::Identify => {
                self.identify(packet, at, size, media);
                return;
            }
            Header::Theora => (packet.strip_prefix(b"\x81theora"), Header::TheoraSetup),
            Header::VorbisSetup | Header::TheoraSetup => {
                let signature = if matches!(self.stage, Header::VorbisSetup) {
                    &b"\x05vorbis"[..]
                } else {
                    &b"\x82theora"[..]
                };
                self.stage = if packet.starts_with(signature) {
                    Header::Data
                } else {
                    Header::Done
                };
                return;
            }
            Header::Speex(extra) => (Some(packet), speex_extra(extra)),
            Header::SpeexExtra(left) => {
                self.stage = speex_extra(left - 1);
                return;
            }
            Header::Flac(left) => {
                let Some(([flags, high, mid, low], rest)) = packet.split_first_chunk::<4>() else {
                    self.stage = Header::Done;
                    return;
                };
                let len = u32::from_be_bytes([0, *high, *mid, *low]) as usize;
                let Some(block) = rest.get(..len) else {
                    self.stage = Header::Done;
                    return;
                };
                let next = if left == 1 || flags & 0x80 != 0 {
                    Header::Data
                } else {
                    Header::Flac(left - 1)
                };
                let comments = (flags & 0x7f == 4).then_some(block);
                (comments, next)
            }
            Header::Opus | Header::Vorbis | Header::Data | Header::Done => return,
        };
        self.stage = if comments.is_some() || matches!(self.stage, Header::Flac(_)) {
            next
        } else {
            Header::Done
        };
        if let Some(block) = comments {
            note_comments(media, xiph::comments(block), Some((at, size)));
        }
    }

    fn identify(&mut self, packet: &[u8], at: u64, size: u64, media: &mut Media) {
        if packet.is_empty() {
            self.stage = Header::Done;
            return;
        }
        let (stage, mut track) = identify(packet);
        self.stage = stage;
        media.structure.enter("Stream", at, size);
        media.structure.fact("codec", track.codec.name.as_str());
        media.structure.fact(
            "kind",
            match track.kind {
                Kind::Sound(_) => "sound",
                Kind::Video(_) => "picture",
                Kind::Other(kind) => kind,
            },
        );
        match stage {
            Header::Opus => {
                if let Some(head) = xiph::OpusHead::read(packet) {
                    self.pre_skip = head.pre_skip;
                    media.structure.fact("pre-skip", u32::from(head.pre_skip));
                    if head.source_rate > 0 {
                        media.structure.fact("source sample rate", head.source_rate);
                    }
                }
            }
            Header::Theora => {
                self.theora_granule = theora_clock(packet);
                if media.title != "Ogg video" {
                    media.problems.push(Problem::refused_format("Theora"));
                }
                media.title = "Ogg video".into();
            }
            Header::Vorbis => {
                track.bit_rate = xiph::VorbisHead::read(packet).and_then(|head| head.bit_rate);
            }
            _ => {}
        }

        if let Kind::Sound(sound) = &track.kind {
            if let Some(channels) = sound.channels {
                media.structure.fact("channels", u32::from(channels));
            }
            if let Some(rate) = sound.sample_rate {
                media.structure.fact("sample rate", rate);
            }
        }
        media.structure.leave();
        self.track = Some(track);
    }

    fn set_length(&self, track: &mut Track, granule: Option<u64>) {
        let Some(granule) = granule.filter(|&n| n > 0) else {
            return;
        };
        match &mut track.kind {
            Kind::Sound(sound) => {
                track.length = granule
                    .checked_sub(u64::from(self.pre_skip))
                    .zip(sound.sample_rate)
                    .and_then(|(samples, rate)| Time::new(samples, rate));
            }
            Kind::Video(picture) => {
                if let Some(((shift, first), rate)) = self
                    .theora_granule
                    .zip(picture.shown.as_ref().and_then(Shown::rate))
                {
                    let keyframe = granule >> shift;
                    let delta = granule & ((1 << shift) - 1);
                    let frames = keyframe + delta + first;
                    picture.shown = Some(Shown::theora(rate, Some(frames)));
                    track.length = frames
                        .checked_mul(u64::from(rate.per))
                        .and_then(|ticks| Time::new(ticks, rate.frames));
                }
            }
            Kind::Other(_) => {}
        }
    }
}

fn note_comments(
    media: &mut Media,
    (writer, tags): (Option<String>, Vec<(String, String)>),
    location: Option<(u64, u64)>,
) {
    if let Some((at, size)) = location {
        media.structure.enter("Comment header", at, size);
        if let Some(writer) = &writer {
            media.structure.fact("writer", writer.as_str());
        }
        media.structure.fact("tags", tags.len() as u64);
        media.structure.leave();
    }
    if media.writer.is_none() {
        media.writer = writer;
    }
    media
        .tags
        .extend(tags.into_iter().take(MAX_TAGS - media.tags.len()));
}

/// A comment packet whose bytes can span nonadjacent ranges of Ogg pages.
struct CommentPacket<'a> {
    ranges: &'a mut [Range<u64>],
    next: usize,
    left: u64,
}

impl<'a> CommentPacket<'a> {
    fn new(ranges: &'a mut [Range<u64>]) -> Self {
        let left = ranges.iter().map(|range| range.end - range.start).sum();
        Self {
            ranges,
            next: 0,
            left,
        }
    }

    fn advance(
        &mut self,
        mut count: u64,
        mut visit: impl FnMut(u64, u64) -> Option<()>,
    ) -> Option<()> {
        self.left = self.left.checked_sub(count)?;
        while count > 0 {
            let range = self.ranges.get_mut(self.next)?;
            let len = count.min(range.end - range.start);
            if len != 0 {
                visit(range.start, len)?;
                range.start += len;
                count -= len;
            }
            if range.is_empty() {
                self.next += 1;
            }
        }
        Some(())
    }

    fn read(&mut self, source: &mut Source, budget: &mut usize, len: u64) -> Option<Vec<u8>> {
        if len > self.left {
            return None;
        }
        let size = usize::try_from(len).ok()?;
        *budget = budget.checked_sub(size)?;
        let mut bytes = Vec::with_capacity(size);
        self.advance(len, |at, len| {
            bytes.extend(source.bytes(at, len).ok()?);
            Some(())
        })?;
        Some(bytes)
    }

    fn number(&mut self, source: &mut Source, budget: &mut usize) -> Option<u64> {
        le32(&self.read(source, budget, 4)?, 0).map(u64::from)
    }

    fn text(
        &mut self,
        source: &mut Source,
        budget: &mut usize,
        len: u64,
        mut prefix: Vec<u8>,
    ) -> Option<Vec<u8>> {
        let kept = len.min(COMMENT_TEXT_LIMIT);
        prefix.extend(self.read(source, budget, kept.checked_sub(prefix.len() as u64)?)?);
        self.advance(len - kept, |_, _| Some(()))?;
        if kept < len {
            if let Err(error) = std::str::from_utf8(&prefix) {
                if error.error_len().is_none() {
                    prefix.truncate(error.valid_up_to());
                }
            }
        }
        Some(prefix)
    }

    fn entry(&mut self, source: &mut Source, budget: &mut usize) -> Option<Option<Vec<u8>>> {
        const PICTURE: &[u8] = b"METADATA_BLOCK_PICTURE=";
        let len = self.number(source, budget)?;
        if len > self.left {
            return None;
        }
        let prefix = self.read(source, budget, len.min(PICTURE.len() as u64))?;
        if prefix.eq_ignore_ascii_case(PICTURE) {
            self.advance(len - prefix.len() as u64, |_, _| Some(()))?;
            Some(None)
        } else {
            Some(Some(self.text(source, budget, len, prefix)?))
        }
    }

    fn tags(&mut self, source: &mut Source, budget: &mut usize) -> xiph::CommentTags {
        let Some(vendor) = self
            .number(source, budget)
            .and_then(|len| self.text(source, budget, len, Vec::new()))
        else {
            return xiph::CommentTags::default();
        };
        let mut tags = xiph::CommentTags::new(&vendor);
        let count = self.number(source, budget).unwrap_or_default();
        for _ in 0..count.min(xiph::MAX_COMMENTS as u64) {
            match self.entry(source, budget) {
                Some(Some(text)) => tags.push(&text),
                Some(None) => {}
                None => break,
            }
        }
        tags
    }
}

fn identify(packet: &[u8]) -> (Header, Track) {
    let (stage, codec, sound) = if packet.starts_with(b"OpusHead") {
        let (codec, sound) = xiph::opus(packet);
        (Header::Opus, codec, sound)
    } else if packet.starts_with(b"\x01vorbis") {
        let (codec, sound) = xiph::vorbis(packet);
        (Header::Vorbis, codec, sound)
    } else if packet.starts_with(b"\x7fFLAC") {
        let count = packet
            .get(7..9)
            .and_then(|bytes| bytes.try_into().ok())
            .map_or(0, u16::from_be_bytes);
        let (streaminfo, last) = packet
            .strip_prefix(b"\x7fFLAC\x01\0")
            .and_then(|rest| rest.get(2..))
            .and_then(|rest| rest.strip_prefix(b"fLaC"))
            .and_then(|rest| match rest.split_first_chunk::<4>() {
                Some(([flags @ (0 | 0x80), 0, 0, 34], data)) => Some((data, *flags == 0x80)),
                _ => None,
            })
            .unwrap_or_default();
        let (codec, sound, _) = xiph::flac(streaminfo);
        let stage = match (last, count) {
            (true, _) => Header::Data,
            (false, 0) => Header::Flac(u16::MAX),
            (false, count) => Header::Flac(count),
        };
        (stage, codec, sound)
    } else if packet.starts_with(b"Speex   ") {
        let (codec, sound) = speex(packet);
        let extra = le32(packet, 68).unwrap_or(0);
        (Header::Speex(extra), codec, sound)
    } else if packet.starts_with(b"\x80theora") {
        let (codec, picture) = theora(packet);
        return (Header::Theora, Track::new(Kind::Video(picture), codec));
    } else {
        return (
            Header::Done,
            Track::new(Kind::Other("data"), Codec::named(packet_word(packet))),
        );
    };
    (stage, Track::new(Kind::Sound(sound), codec))
}

fn speex_extra(left: u32) -> Header {
    if left == 0 {
        Header::Data
    } else {
        Header::SpeexExtra(left)
    }
}

fn packet_word(packet: &[u8]) -> String {
    let prefix = packet.iter().take(16).copied();
    let skip = usize::from(packet.first().is_some_and(|byte| !byte.is_ascii_graphic()));
    let word: Vec<_> = prefix
        .clone()
        .skip(skip)
        .take_while(|&byte| byte.is_ascii_graphic())
        .collect();
    if word.is_empty() {
        prefix.map(|byte| format!("{byte:02x}")).collect()
    } else {
        display(&word)
    }
}

fn speex(packet: &[u8]) -> (Codec, Sound) {
    let mut codec = Codec::named("Speex");
    let Some(head) = packet.get(..80) else {
        return (codec, Sound::default());
    };
    codec.rfc6381 = Some("speex".into());
    let rate = le32(head, 36).filter(|&rate| rate > 0);
    let channels = le32(head, 48)
        .and_then(|n| u16::try_from(n).ok())
        .filter(|&n| n > 0);
    (
        codec,
        Sound {
            surround: false,
            channels,
            sample_rate: rate,
            bits: None,
        },
    )
}

fn theora(packet: &[u8]) -> (Codec, Picture) {
    let mut codec = Codec::named("Theora");
    let Some(head) = packet.get(..42) else {
        return (codec, Picture::default());
    };
    codec.rfc6381 = Some("theora".into());
    let mut picture = Picture::default();
    if let Some((width, height)) = be24(head, 14)
        .zip(be24(head, 17))
        .filter(|&(width, height)| width > 0 && height > 0)
    {
        picture.size = Some((width, height));
        let stored = be16(head, 10)
            .zip(be16(head, 12))
            .map(|(w, h)| (u32::from(w) * 16, u32::from(h) * 16));
        picture.stored =
            stored.filter(|&(w, h)| w >= width && h >= height && (w, h) != (width, height));
    }
    picture.shown = be32(head, 22)
        .zip(be32(head, 26))
        .and_then(|(frames, per)| Rate::even(frames, per))
        .map(|rate| Shown::theora(rate, None));
    codec.pixels = match be16(head, 40).map(|bits| (bits >> 3) & 3) {
        Some(0) => Some(Pixels {
            chroma: "4:2:0",
            bits: 8,
        }),
        Some(2) => Some(Pixels {
            chroma: "4:2:2",
            bits: 8,
        }),
        Some(3) => Some(Pixels {
            chroma: "4:4:4",
            bits: 8,
        }),
        _ => None,
    };
    (codec, picture)
}

fn theora_clock(packet: &[u8]) -> Option<(u8, u64)> {
    let shift = ((be16(packet, 40)? >> 5) & 31) as u8;
    let version = be24(packet, 7)?;
    // Before 3.2.1, the first frame had granule position zero.
    Some((shift, u64::from(version < 0x03_02_01)))
}

pub(in super::super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let mut media = Media {
        title: "Ogg sound".into(),
        ..Media::default()
    };
    let mut streams: Vec<Stream> = Vec::new();
    let mut at = 0;
    let mut beginning = true;
    let mut cut = false;
    let mut chain = None;
    let mut budget = HEAD_BUDGET;

    for _ in 0..HEAD_PAGES {
        if at == source.size {
            break;
        }
        let Some((page, laces)) = Page::read(source, at) else {
            let bytes = source.bytes(at, (source.size - at).min(MAX_PAGE))?;
            cut = cut_page(&bytes, at, source.size);
            break;
        };
        let bos = page.head.flags & BOS != 0;
        if bos {
            if !beginning || (!streams.is_empty() && streams.iter().all(|stream| stream.ended)) {
                chain = Some(page);
                break;
            }
            if !streams
                .iter()
                .any(|stream| stream.serial == page.head.serial)
            {
                if streams.len() == MAX_TRACKS {
                    media.unread_tracks = Some(UnreadTracks::Unknown);
                    break;
                }
                streams.push(Stream::new(page));
            }
        } else {
            beginning = false;
            if streams.iter().all(Stream::done) {
                break;
            }
        }
        let Some(stream) = streams
            .iter_mut()
            .find(|stream| stream.serial == page.head.serial)
        else {
            break;
        };
        let complete = page.end <= source.size;
        let name = if page.end >= source.size {
            "Last page"
        } else {
            "Page"
        };
        page.outline(&mut media.structure, name);
        stream.packets(source, page, &laces, &mut budget, &mut media);
        media.structure.leave();
        if !complete {
            cut = true;
            at = source.size;
            break;
        }

        stream.granule = page.head.granule.or(stream.granule);
        stream.ended = page.head.flags & EOS != 0;
        at = page.end;
        if !beginning && streams.iter().all(Stream::done) {
            break;
        }
    }

    if streams.iter().all(|stream| stream.track.is_none()) {
        return Err(Malformed);
    }
    for stream in &mut streams {
        if !stream.comment.is_empty() {
            stream.read_comments(source, &mut budget, &mut media, None);
        }
    }
    let tail = Tail::read(source, at, &streams, !beginning)?;
    let links = match chain.or(tail.chain) {
        Some(page) => Some(Some(page)),
        None if at == source.size || tail.payload.is_some() => Some(None),
        None if beginning => None,
        None => later_link(source, at, &streams),
    };
    let chain = links.flatten();
    if let Some(page) = chain {
        page.outline(&mut media.structure, "Chained stream");
        media.structure.leave();
    }
    if let Some(page) = tail
        .last
        .filter(|page| page.at >= at && chain.is_none_or(|chain| chain.at != page.at))
    {
        page.outline(&mut media.structure, "Last page");
        if chain.is_none()
            && !beginning
            && !streams
                .iter()
                .any(|stream| stream.serial == page.head.serial)
        {
            media.structure.fact("chain", "later stream");
        }
        media.structure.leave();
    }
    let cut = cut || tail.cut;
    if cut {
        media.problems.push(Problem::cut_short(
            "An Ogg page runs past the end of the file.",
        ));
    } else if (at == source.size || tail.payload == Some(0)) && chain.is_none() {
        let mut audio_or_video = streams
            .iter()
            .filter(|stream| {
                stream
                    .track
                    .as_ref()
                    .is_some_and(|track| !matches!(track.kind, Kind::Other(_)))
            })
            .peekable();
        if audio_or_video.peek().is_some() && audio_or_video.all(|stream| !stream.has_data) {
            media.problems.push(Problem::cut_short(
                "The Ogg file ends before its first media packet.",
            ));
        }
    }
    let complete_link = matches!(links, Some(None));
    let single_stream = streams.len() == 1 && complete_link && !cut;
    for (mut stream, granule) in streams.into_iter().zip(tail.granules) {
        if let Some(mut track) = stream.track.take() {
            if complete_link {
                stream.set_length(&mut track, granule.or(stream.granule));
            } else {
                track.length = None;
            }
            if single_stream {
                track.bytes = stream
                    .data_at
                    .zip(tail.payload)
                    .and_then(|(data, payload)| {
                        at.checked_sub(data)?
                            .checked_add(payload)
                            .filter(|&size| size > 0)
                    });
            }
            media.tracks.push(track);
        }
    }
    if media
        .tracks
        .iter()
        .all(|track| matches!(track.kind, Kind::Other(_)))
    {
        media.title = "Ogg stream".into();
    }
    media.into_info(source)
}

/// Check the unread span for a later link using only the page headers and
/// lacing tables. A link can reuse the serial of the first stream.
fn later_link(source: &mut Source, mut at: u64, streams: &[Stream]) -> Option<Option<Page>> {
    for _ in 0..LINK_PAGES {
        if at == source.size {
            return Some(None);
        }
        let (page, _) = Page::read(source, at)?;
        if page.end > source.size {
            return None;
        }
        if page.head.flags & BOS != 0 {
            return Some(Some(page));
        }
        if streams
            .iter()
            .all(|stream| stream.serial != page.head.serial)
        {
            return None;
        }
        at = page.end;
    }
    (at == source.size).then_some(None)
}

struct Tail {
    last: Option<Page>,
    chain: Option<Page>,
    granules: Vec<Option<u64>>,
    payload: Option<u64>,
    cut: bool,
}

impl Tail {
    fn read(
        source: &mut Source,
        front: u64,
        streams: &[Stream],
        initial_pages_seen: bool,
    ) -> Result<Self, Malformed> {
        let mut tail = Self {
            last: None,
            chain: None,
            granules: vec![None; streams.len()],
            payload: None,
            cut: false,
        };
        let mut end = source.size;
        let single_serial = match streams {
            [stream] => Some(stream.serial),
            _ => None,
        };
        let mut payload = 0;
        let mut contiguous_from = source.size;
        // Scan backwards in windows. A page that starts near the end of one
        // window gets enough overlap to read its laces and check its checksum.
        for _ in 0..TAIL_STEPS {
            if end <= front {
                break;
            }
            let start = end.saturating_sub(TAIL_STEP).max(front);
            let read_end = end.saturating_add(MAX_PAGE).min(source.size);
            let bytes = source.bytes(start, read_end - start)?;
            let mut before = ((end - start) as usize + CAPTURE.len() - 1).min(bytes.len());
            // Many overlapping capture words can describe long pages. Bound
            // the amount of checksum work even on such an input.
            let mut checksum_bytes = bytes.len() * 3;
            while let Some(index) = bytes[..before]
                .windows(CAPTURE.len())
                .rposition(|word| word == CAPTURE)
            {
                before = index + CAPTURE.len() - 1;
                let at = start + index as u64;
                let Some(page) = Page::from_slice(&bytes[index..], at) else {
                    continue;
                };
                let size = (page.end - page.at) as usize;
                let Some(raw) = bytes.get(index..index + size) else {
                    continue;
                };
                if size > checksum_bytes {
                    break;
                }
                checksum_bytes -= size;
                if !valid_checksum(raw) {
                    continue;
                }
                tail.note_last(page, &bytes, start, source.size);
                tail.note_stream(page, streams, initial_pages_seen);
                if page.end == contiguous_from
                    && single_serial == Some(page.head.serial)
                    && page.head.flags & BOS == 0
                {
                    contiguous_from = page.at;
                    payload += page.end - page.body;
                }
            }
            if tail.last.is_none() && start == front && cut_page(&bytes, start, source.size) {
                tail.cut = true;
                tail.last = Page::from_slice(&bytes, start);
            }
            end = start;
        }
        // Only a contiguous run from the first data page to EOF counts all
        // packet bytes. Beyond the window there is still a file-wide bit rate.
        tail.payload = (contiguous_from == front).then_some(payload);
        Ok(tail)
    }

    fn note_last(&mut self, page: Page, bytes: &[u8], start: u64, file_size: u64) {
        if self.last.is_some() {
            return;
        }
        self.last = Some(page);
        if let Some(suffix) = bytes.get((page.end - start) as usize..) {
            if cut_page(suffix, page.end, file_size) {
                self.cut = true;
                self.last = Page::from_slice(suffix, page.end).or(self.last);
            }
        }
    }

    fn note_stream(&mut self, page: Page, streams: &[Stream], initial_pages_seen: bool) {
        let bos = page.head.flags & BOS != 0;
        if bos && initial_pages_seen {
            // The front scan already took the consecutive beginning pages.
            // A later beginning page starts another link of a chained file.
            self.chain = Some(page);
        }
        if let Some(index) = streams
            .iter()
            .position(|stream| stream.serial == page.head.serial)
        {
            if bos {
                // A concatenated file may reuse a serial. Discard the later
                // link's granule before looking for the original stream's end.
                self.granules[index] = None;
            } else if self.granules[index].is_none() {
                self.granules[index] = page.head.granule.filter(|&n| n > 0);
            }
        }
    }
}

fn cut_page(bytes: &[u8], at: u64, file_size: u64) -> bool {
    if bytes.is_empty() {
        return false;
    }
    if bytes.len() < CAPTURE.len() {
        return CAPTURE.starts_with(bytes);
    }
    if !bytes.starts_with(CAPTURE) || bytes.get(4).is_some_and(|&version| version != 0) {
        return false;
    }
    let available = file_size - at;
    if available < PAGE_HEAD as u64 {
        return true;
    }
    let Some(head) = PageHead::read(bytes) else {
        return false;
    };
    if available < PAGE_HEAD as u64 + u64::from(head.segments) {
        return true;
    }
    Page::from_slice(bytes, at).is_some_and(|page| page.end > file_size)
}

// Ogg stores the checksum of a whole page with the checksum field zeroed.
const CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut index = 0;
    while index < table.len() {
        let mut value = (index as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            value = (value << 1)
                ^ if value & 0x8000_0000 == 0 {
                    0
                } else {
                    0x04c1_1db7
                };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
};

fn valid_checksum(page: &[u8]) -> bool {
    let mut crc = 0_u32;
    for (index, &byte) in page.iter().enumerate() {
        let byte = if (22..26).contains(&index) { 0 } else { byte };
        crc = (crc << 8) ^ CRC_TABLE[((crc >> 24) as u8 ^ byte) as usize];
    }
    le32(page, 22) == Some(crc)
}

fn le32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn le64(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

fn be16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn be24(bytes: &[u8], at: usize) -> Option<u32> {
    let [a, b, c] = bytes.get(at..at + 3)?.try_into().ok()?;
    Some(u32::from_be_bytes([0, a, b, c]))
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theora_granules_count_frames_from_the_keyframe() {
        let header = [
            0x80, b't', b'h', b'e', b'o', b'r', b'a', 3, 2, 1, 0, 4, 0, 3, 0, 0, 62, 0, 0, 46, 0,
            0, 0, 0, 0x75, 0x30, 0, 0, 3, 0xe9, 0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0xc0,
        ];
        let (_, mut track) = identify(&header);
        let page = PageHead {
            flags: BOS,
            serial: 1,
            sequence: 0,
            granule: Some(0),
            segments: 0,
        }
        .page(0, &[])
        .unwrap();
        let mut stream = Stream::new(page);
        stream.theora_granule = theora_clock(&header);
        stream.set_length(&mut track, Some(974));
        let Kind::Video(picture) = track.kind else {
            panic!("Theora must be a picture track");
        };
        assert_eq!(picture.size, Some((62, 46)));
        assert_eq!(picture.stored, Some((64, 48)));
        assert_eq!(
            picture.shown.as_ref().and_then(Shown::rate),
            Rate::even(30_000, 1001)
        );
        assert_eq!(picture.shown.as_ref().and_then(Shown::frames), Some(29));
        assert_eq!(track.length.map(Time::milliseconds), Some(968));
        assert_eq!(
            track.codec.pixels,
            Some(Pixels {
                chroma: "4:2:0",
                bits: 8
            })
        );
    }

    #[test]
    fn speex_carries_its_rates_and_channels_in_the_identification_packet() {
        let mut packet = [0; 80];
        packet[..8].copy_from_slice(b"Speex   ");
        packet[36..40].copy_from_slice(&16_000_u32.to_le_bytes());
        packet[48..52].copy_from_slice(&1_u32.to_le_bytes());
        let (_, track) = identify(&packet);
        assert_eq!(track.codec.name, "Speex");
        let Kind::Sound(sound) = track.kind else {
            panic!("Speex must be a sound track");
        };
        assert_eq!(sound.sample_rate, Some(16_000));
        assert_eq!(sound.channels, Some(1));
    }
    #[test]
    fn ogg_headers_without_a_sound_page_are_cut_short() {
        let bytes = include_bytes!("../../../tests/fixtures/file-info/ogg/voice.opus");
        let mut full = Source::new(std::io::Cursor::new(bytes)).unwrap();
        let (head, _) = Page::read(&mut full, 0).unwrap();
        let (comments, _) = Page::read(&mut full, head.end).unwrap();
        let mut cut = Source::new(std::io::Cursor::new(&bytes[..comments.end as usize])).unwrap();
        let reply = serde_json::to_value(read(&mut cut).unwrap()).unwrap();
        assert_eq!(reply["parts"][0]["rows"][0]["label"], "Cut short");
    }

    #[test]
    fn a_chained_ogg_does_not_use_its_first_link_as_the_file_length() {
        let bytes = include_bytes!("../../../tests/fixtures/file-info/ogg/chained.ogg");
        let mut source = Source::new(std::io::Cursor::new(bytes)).unwrap();
        let reply = serde_json::to_value(read(&mut source).unwrap()).unwrap();
        assert_eq!(reply["media"].get("duration_ms"), None);
        assert!(reply["parts"].as_array().unwrap().iter().all(|part| {
            part["rows"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["label"] != "Bit rate")
        }));
        assert!(reply["pages"]["structure"]["parts"][0]["value"]["Chained stream"].is_object());
    }
    fn page_for_test(
        flags: u8,
        granule: u64,
        serial: u32,
        sequence: u32,
        laces: &[u8],
        data: &[u8],
    ) -> Vec<u8> {
        let mut raw = b"OggS\0".to_vec();
        raw.push(flags);
        raw.extend(granule.to_le_bytes());
        raw.extend(serial.to_le_bytes());
        raw.extend(sequence.to_le_bytes());
        raw.extend([0; 4]);
        raw.push(u8::try_from(laces.len()).unwrap());
        raw.extend(laces);
        raw.extend(data);
        let crc = raw.iter().fold(0u32, |crc, &byte| {
            (crc << 8) ^ CRC_TABLE[usize::from((crc >> 24) as u8 ^ byte)]
        });
        raw[22..26].copy_from_slice(&crc.to_le_bytes());
        raw
    }

    #[test]
    fn a_long_ogg_cover_field_is_skipped_without_losing_tags_or_sound_bitrate() {
        let bytes = include_bytes!("../../../tests/fixtures/file-info/ogg/voice.opus");
        let mut original = Source::new(std::io::Cursor::new(bytes)).unwrap();
        let (head, _) = Page::read(&mut original, 0).unwrap();
        let (comments, _) = Page::read(&mut original, head.end).unwrap();
        let (audio, audio_laces) = Page::read(&mut original, comments.end).unwrap();
        let mut altered = bytes[..head.end as usize].to_vec();
        let mut packet = b"OpusTags\x06\0\0\0vendor\x04\0\0\0".to_vec();
        let mut cover = b"METADATA_BLOCK_PICTURE=".to_vec();
        cover.resize(620_000, b'A');
        for entry in [
            &b"TITLE=Signal"[..],
            &b"ARTIST=Test tone"[..],
            &cover,
            &b"ENCODER=Test encoder"[..],
        ] {
            packet.extend((entry.len() as u32).to_le_bytes());
            packet.extend(entry);
        }
        let mut sequence = 1;
        for chunk in packet.chunks(255 * 255) {
            let mut laces = vec![255; chunk.len() / 255];
            if chunk.len() < 255 * 255 {
                laces.push((chunk.len() % 255) as u8);
            }
            let flags = if sequence == 1 { 0 } else { CONTINUED };
            let granule = if chunk.len() == 255 * 255 {
                u64::MAX
            } else {
                0
            };
            altered.extend(page_for_test(
                flags,
                granule,
                head.head.serial,
                sequence,
                &laces,
                chunk,
            ));
            sequence += 1;
        }
        altered.extend(page_for_test(
            audio.head.flags,
            audio.head.granule.unwrap(),
            head.head.serial,
            sequence,
            &audio_laces,
            &bytes[audio.body as usize..audio.end as usize],
        ));
        let mut source = Source::new(std::io::Cursor::new(altered)).unwrap();
        let budget = source.left;
        let reply = serde_json::to_value(read(&mut source).unwrap()).unwrap();
        let parts = reply["parts"].as_array().unwrap();
        let row = |part, label| {
            parts.iter().find(|p| p["title"] == part)?["rows"]
                .as_array()?
                .iter()
                .find(|r| r["label"] == label)?["value"]
                .as_str()
        };
        assert_eq!(row("Tags", "Title"), Some("Signal"));
        assert_eq!(row("Tags", "Artist"), Some("Test tone"));
        assert_eq!(row("File", "Written by"), Some("Test encoder"));
        assert_eq!(row("Sound", "Bit rate"), Some("85 kbit/s"));
        assert!(
            budget - source.left < 64 * 1024,
            "read {} bytes",
            budget - source.left
        );
    }
}
