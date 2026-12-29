//! What the readers of videos and sound files share. A reader fills in a
//! [`Media`] with the facts its container gives, and [`Media::into_info`] says
//! them the same way for every container.

mod codecs;
pub(super) mod flac;
pub(super) mod iso;
pub(super) mod mpeg;
pub(super) mod ogg;
mod outline;
mod shown;
pub(super) mod wav;
pub(super) mod webm;
mod xiph;

use super::tree::{self, Encoding};
use super::{Malformed, Source};
use crate::api::schema::{FormatInfo, InfoCell, InfoPage, InfoPart, InfoRow, MediaFacts};

pub(super) use outline::Outline;

/// The most tracks a table shows.
const MAX_TRACKS: usize = 64;
/// The most of a file's own tags shown.
const MAX_TAGS: usize = 32;
/// The longest text of a tag or a writer shown.
const MAX_TEXT_CHARS: usize = 300;

/// A length in the units its container counts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Time {
    pub(super) ticks: u64,
    pub(super) per_second: u32,
}

impl Time {
    pub(super) fn new(ticks: u64, per_second: u32) -> Option<Self> {
        (ticks > 0 && per_second > 0).then_some(Self { ticks, per_second })
    }

    /// Rounded to the nearest one.
    pub(super) fn milliseconds(self) -> u64 {
        let per_second = u128::from(self.per_second);
        let ms = (u128::from(self.ticks) * 1000 + per_second / 2) / per_second;
        u64::try_from(ms).unwrap_or(u64::MAX)
    }

    /// `0:12.480`, or with hours `1:02:03.004`.
    fn words(self) -> String {
        let ms = self.milliseconds();
        let (hours, minutes) = (ms / 3_600_000, ms / 60_000 % 60);
        let (seconds, rest) = (ms / 1000 % 60, ms % 1000);
        if hours > 0 {
            format!("{hours}:{minutes:02}:{seconds:02}.{rest:03}")
        } else {
            format!("{minutes}:{seconds:02}.{rest:03}")
        }
    }
}

/// How a codec is written down in the file, and what that says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Codec {
    /// `H.264`, `AAC`. The container's own word when nobody knows it.
    pub(super) name: String,
    /// `High, level 4.0`, `LC`.
    pub(super) profile: Option<String>,
    /// The word the container names it by: `avc1`, `V_VP9`.
    pub(super) tag: Option<String>,
    /// The RFC 6381 word a player is asked with: `avc1.640028`.
    pub(super) rfc6381: Option<String>,
    pub(super) pixels: Option<Pixels>,
    /// The colour the codec's own configuration gives, for a container that gives none.
    pub(super) colour: Option<Colour>,
}

impl Codec {
    pub(super) fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    fn words(&self) -> String {
        match &self.profile {
            Some(profile) => format!("{}, {profile}", self.name),
            None => self.name.clone(),
        }
    }
}

/// How a picture's colours are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Pixels {
    /// `4:2:0`, `4:2:2`, `4:4:4`, or `4:0:0` for grey.
    pub(super) chroma: &'static str,
    pub(super) bits: u8,
}

/// The code points of ITU-T H.273, as containers and codecs carry them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Colour {
    pub(super) primaries: u16,
    pub(super) transfer: u16,
    pub(super) matrix: u16,
    /// None when the file does not say.
    pub(super) full_range: Option<bool>,
}

impl Colour {
    /// None when every part says "unspecified".
    fn words(self, pixels: Option<Pixels>) -> Option<String> {
        let primaries = match self.primaries {
            1 => Some("BT.709"),
            5 => Some("BT.601 (PAL)"),
            6 | 7 => Some("BT.601 (NTSC)"),
            9 => Some("BT.2020"),
            11 => Some("DCI-P3"),
            12 => Some("Display P3"),
            _ => None,
        };
        let transfer = match self.transfer {
            13 => Some("sRGB curve"),
            8 => Some("linear"),
            16 if self.primaries == 9 && pixels.is_some_and(|pixels| pixels.bits >= 10) => {
                Some("HDR10 (PQ)")
            }
            16 => Some("PQ"),
            18 => Some("HLG"),
            _ => None,
        };
        let range = self
            .full_range
            .map(|full| if full { "full range" } else { "limited range" });
        let words: Vec<_> = [primaries, transfer].into_iter().flatten().collect();
        if words.is_empty() && self.full_range != Some(true) {
            return None;
        }
        Some(
            words
                .into_iter()
                .chain(range)
                .collect::<Vec<_>>()
                .join(", "),
        )
    }
}

/// How many frames a second takes: `frames` in `per` seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Rate {
    pub(super) frames: u32,
    pub(super) per: u32,
    /// The slowest and the fastest rate between two frames, for a track whose
    /// frames do not come evenly.
    pub(super) uneven: Option<(Hundredths, Hundredths)>,
}

/// A rate in hundredths of a frame a second.
pub(super) type Hundredths = u32;

impl Rate {
    pub(super) fn even(frames: u32, per: u32) -> Option<Self> {
        (frames > 0 && per > 0).then_some(Self {
            frames,
            per,
            uneven: None,
        })
    }

    fn hundredths(self) -> u64 {
        (u64::from(self.frames) * 100 + u64::from(self.per) / 2) / u64::from(self.per)
    }

    /// The usual rate to give a file in place of an uneven one, so that no
    /// frame is lost: the next at or above the average.
    fn usual(self) -> String {
        let average = self.hundredths();
        [24, 25, 30, 60, 120]
            .into_iter()
            .find(|usual| average <= usual * 102)
            .map_or_else(|| hundredths(average), |usual| usual.to_string())
    }

    fn words(self) -> String {
        let average = hundredths(self.hundredths());
        match self.uneven {
            Some((least, most)) => format!(
                "uneven, {} to {} fps, {average} on average",
                hundredths(least.into()),
                hundredths(most.into()),
            ),
            None => format!("{average} fps, steady"),
        }
    }
}

/// `30`, `29.97`, `12.5`.
fn hundredths(value: u64) -> String {
    match (value / 100, value % 100) {
        (whole, 0) => whole.to_string(),
        (whole, rest) if rest % 10 == 0 => format!("{whole}.{}", rest / 10),
        (whole, rest) => format!("{whole}.{rest:02}"),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Picture {
    /// As a player shows it before any turn: width and height in pixels.
    pub(super) size: Option<(u32, u32)>,
    /// The size the frames are kept in, where that is another one.
    pub(super) stored: Option<(u32, u32)>,
    /// How far a player turns it clockwise: 0, 90, 180 or 270.
    pub(super) turned: u16,
    /// Whether the display transform reflects the image.
    pub(super) mirrored: bool,
    shown: Option<shown::Shown>,
    /// What the container says. The codec's own is used where this is none.
    pub(super) colour: Option<Colour>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Sound {
    pub(super) channels: Option<u16>,
    /// The header identifies a 5.1 or 7.1 speaker arrangement.
    pub(super) surround: bool,
    pub(super) sample_rate: Option<u32>,
    /// For a sound that is kept in samples of a fixed size.
    pub(super) bits: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Kind {
    Video(Picture),
    Sound(Sound),
    /// `subtitles`, `time code`, `data`.
    Other(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Track {
    pub(super) kind: Kind,
    pub(super) codec: Codec,
    pub(super) length: Option<Time>,
    /// How many bytes its frames take, where the container knows.
    pub(super) bytes: Option<u64>,
    /// The bit rate the file states, for a container that does not count bytes.
    pub(super) bit_rate: Option<u64>,
    /// The file's own word. `und` and an empty one are none.
    pub(super) language: Option<String>,
}

impl Track {
    pub(super) fn new(kind: Kind, codec: Codec) -> Self {
        Self {
            kind,
            codec,
            length: None,
            bytes: None,
            bit_rate: None,
            language: None,
        }
    }

    /// Bits a second: counted where that is possible, else as stated.
    fn bits_a_second(&self) -> Option<u64> {
        self.bytes
            .zip(self.length)
            .and_then(|(bytes, length)| rate_of(bytes, length))
            .or(self.bit_rate)
    }
}

/// Something that keeps the file from playing well, and what mends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Problem {
    label: String,
    why: String,
    /// What follows the input in the command that mends it.
    fix: Option<String>,
}

const COPY_TRACKS: &str = r#"-map "0:v?" -map "0:a?" -map "0:s?""#;

impl Problem {
    fn copy_repair(quicktime: bool) -> (String, &'static str) {
        let (extension, data) = if quicktime {
            ("mov", r#" -map "0:d?""#)
        } else {
            ("mp4", "")
        };
        (
            format!("{COPY_TRACKS}{data} -c copy -write_tmcd 0"),
            extension,
        )
    }

    /// The index stands behind the frames.
    pub(super) fn index_at_the_end(quicktime: bool) -> Self {
        let (command, extension) = Self::copy_repair(quicktime);
        Self {
            label: "Index at the end".into(),
            why: "A player has to reach the end of the file before it can start.".into(),
            fix: Some(format!("{command} -movflags +faststart out.{extension}")),
        }
    }

    /// HEVC under the tag `hev1`.
    pub(super) fn refused_tag(video_indexes: &[usize], quicktime: bool) -> Self {
        use std::fmt::Write as _;

        let (mut command, extension) = Self::copy_repair(quicktime);
        for index in video_indexes {
            let _ = write!(command, " -tag:v:{index} hvc1");
        }
        let _ = write!(command, " out.{extension}");
        Self {
            label: "Tagged hev1".into(),
            why: "Safari and the iPhone play HEVC only under the tag hvc1.".into(),
            fix: Some(command),
        }
    }

    pub(super) fn uneven_frames(rate: Rate) -> Self {
        Self {
            label: "Uneven frame rate".into(),
            why: format!("The frame rate is {}.", rate.words()),
            fix: Some(format!("-fps_mode cfr -r {} out.mp4", rate.usual())),
        }
    }

    /// A pixel format of H.264 that phones have no decoder for.
    pub(super) fn refused_pixels(codec: &str, pixels: Pixels) -> Self {
        let depth = if codec == "HEVC" { "8 or 10" } else { "8" };
        Self {
            label: format!("{} pixels", pixels.words()),
            why: format!("Phones and Safari play {codec} only in 4:2:0 with {depth} bits."),
            fix: Some("-pix_fmt yuv420p out.mp4".into()),
        }
    }

    /// A codec or container with limited playback support.
    pub(super) fn refused_format(what: &str) -> Self {
        Self {
            label: what.into(),
            why: match what {
                "Matroska" => "iPhones and Safari do not play it.",
                name if name.starts_with("ProRes") => {
                    "Android phones and most browsers do not play it."
                }
                "MPEG-4 Visual" | "H.263" | "MPEG-1" | "MPEG-2" => "Browsers do not play it.",
                _ => "Phones do not play it.",
            }
            .into(),
            fix: Some("-pix_fmt yuv420p -movflags +faststart out.mp4".into()),
        }
    }

    /// The file stops before the end it names itself.
    pub(super) fn cut_short(why: impl Into<String>) -> Self {
        Self {
            label: "Cut short".into(),
            why: why.into(),
            fix: None,
        }
    }

    /// The row of a problem in a file that is usually named `in.{extension}`.
    fn row(self, extension: &str) -> InfoRow {
        let value = match self.fix {
            Some(fix) => format!("{}\nffmpeg -i in.{extension} {fix}", self.why),
            None => self.why,
        };
        InfoRow::new(self.label, value)
    }
}

impl Pixels {
    fn words(self) -> String {
        format!("{}, {} bits", self.chroma, self.bits)
    }
}

/// Tracks whose headers could not all be read.
#[derive(Debug)]
enum UnreadTracks {
    Counted(u64),
    Unknown,
}

/// What one file holds.
#[derive(Debug, Default)]
pub(super) struct Media {
    /// `MP4 video`, `MP3 sound`.
    pub(super) title: String,
    pub(super) problems: Vec<Problem>,
    /// The container's own word for the whole file. The longest track's otherwise.
    pub(super) length: Option<Time>,
    /// In the order of the file.
    pub(super) tracks: Vec<Track>,
    unread_tracks: Option<UnreadTracks>,
    /// `isom`, `webm`, `matroska`.
    pub(super) brand: Option<String>,
    pub(super) writer: Option<String>,
    /// As the file gives it, `2026-12-29 10:13 UTC`.
    pub(super) created: Option<String>,
    /// Title, artist and what else the file says of itself.
    pub(super) tags: Vec<(String, String)>,
    pub(super) structure: Outline,
}

impl Media {
    pub(super) fn into_info(self, source: &mut Source) -> Result<FormatInfo, Malformed> {
        let length = self
            .length
            .or_else(|| longest(self.tracks.iter().filter_map(|track| track.length)));
        self.into_info_with_length(source, length)
    }

    /// Containers with their own timeline can keep per-track lengths even
    /// when the end of the file's timeline is unknown.
    fn into_info_with_length(
        mut self,
        source: &mut Source,
        length: Option<Time>,
    ) -> Result<FormatInfo, Malformed> {
        let facts = self.facts(length);
        let mut parts = Vec::new();
        if !self.problems.is_empty() {
            let extension = match self.title.split(' ').next() {
                Some("QuickTime") => "mov",
                Some("Matroska") => "mkv",
                Some("WebM") => "webm",
                Some("Ogg") => "ogg",
                _ => "mp4",
            };
            let rows = std::mem::take(&mut self.problems);
            parts.push(rows_part(
                "Problems",
                rows.into_iter().map(|problem| problem.row(extension)),
            ));
        }
        let video = self.first(|kind| matches!(kind, Kind::Video(_)));
        let sound = self.first(|kind| matches!(kind, Kind::Sound(_)));
        if let Some(track) = video {
            let mut rows = picture_rows(track, length);
            if sound.is_none() && self.unread_tracks.is_none() {
                rows.push(InfoRow::new("Sound", "none"));
            }
            parts.push(rows_part("Picture", rows));
        }
        if let Some(track) = sound {
            let length = length.filter(|_| video.is_none());
            parts.push(rows_part("Sound", sound_rows(track, length)));
        }
        let shown = usize::from(video.is_some()) + usize::from(sound.is_some());
        if self.tracks.len() > shown || self.unread_tracks.is_some() {
            parts.push(self.track_table());
        }
        if !self.tags.is_empty() {
            let tags = self.tags.iter().take(MAX_TAGS);
            parts.push(rows_part(
                "Tags",
                tags.map(|(label, value)| InfoRow::new(clip(label), clip(value))),
            ));
        }
        parts.push(rows_part("File", self.file_rows(source.size, length)));

        let count = self.structure.len();
        let structure = structure_part(source, self.structure)?;
        if let Some(InfoPart::Rows { rows, .. }) = parts.last_mut() {
            let words = if count == 1 {
                "1 part".into()
            } else {
                format!("{count} parts")
            };
            rows.push(InfoRow::new("Structure", words).to("structure"));
        }
        let page = InfoPage {
            title: "Structure".into(),
            parts: vec![structure],
        };
        Ok(FormatInfo {
            format: String::new(),
            title: self.title,
            parts,
            pages: [("structure".to_owned(), page)].into(),
            media: Some(facts),
        })
    }

    fn first(&self, wanted: impl Fn(&Kind) -> bool) -> Option<&Track> {
        self.tracks.iter().find(|track| wanted(&track.kind))
    }

    /// What a player needs to know as numbers.
    fn facts(&self, length: Option<Time>) -> MediaFacts {
        let picture = self.tracks.iter().find_map(|track| match &track.kind {
            Kind::Video(picture) => Some(picture),
            _ => None,
        });
        // One unnamed codec leaves the list out: half a list would pass a check
        // that the whole file fails.
        let codecs: Option<Vec<_>> = self
            .tracks
            .iter()
            .filter(|track| !matches!(track.kind, Kind::Other(_)))
            .map(|track| track.codec.rfc6381.as_deref())
            .collect();
        let shown = picture.and_then(|picture| picture.shown.as_ref());
        let rate = shown.and_then(shown::Shown::rate);
        MediaFacts {
            codecs: codecs
                .filter(|_| self.unread_tracks.is_none())
                .filter(|codecs| !codecs.is_empty())
                .map(|codecs| codecs.join(",")),
            duration_ms: length.map(Time::milliseconds),
            frames: shown.and_then(shown::Shown::frames),
            frame_rate: rate.map(|rate| [rate.frames, rate.per]),
            uneven: shown.is_some_and(shown::Shown::uneven),
            frame_times_us: shown.map_or_else(Vec::new, |shown| shown.times_us().to_vec()),
            first_frame_us: shown.and_then(shown::Shown::first_frame_us),
            turned: picture
                .map(|picture| picture.turned)
                .filter(|&turned| turned != 0),
            sound: self.first(|kind| matches!(kind, Kind::Sound(_))).is_some(),
        }
    }

    fn track_table(&self) -> InfoPart {
        // A null in a table is a value; what a track does not state is empty.
        let text = |text: &str| Some(InfoCell::Text(clip(text)));
        let rows = self.tracks.iter().take(MAX_TRACKS).map(|track| {
            let kind = match track.kind {
                Kind::Video(_) => "picture",
                Kind::Sound(_) => "sound",
                Kind::Other(kind) => kind,
            };
            vec![
                text(kind),
                text(&track.codec.words()),
                text(&track.length.map(Time::words).unwrap_or_default()),
                text(track.language.as_deref().unwrap_or_default()),
            ]
        });
        let (total, cut) = match self.unread_tracks {
            Some(UnreadTracks::Counted(total)) => (Some(total), false),
            Some(UnreadTracks::Unknown) => (None, true),
            None => (
                (self.tracks.len() > MAX_TRACKS).then_some(self.tracks.len() as u64),
                false,
            ),
        };
        InfoPart::Table {
            title: Some("Tracks".into()),
            columns: ["Kind", "Codec", "Length", "Language"]
                .map(Into::into)
                .into(),
            rows: rows.collect(),
            total,
            cut,
        }
    }

    fn file_rows(&self, size: u64, length: Option<Time>) -> Vec<InfoRow> {
        let mut rows = Vec::new();
        if let Some(brand) = &self.brand {
            rows.push(InfoRow::new("Container", clip(brand)));
        }
        if let Some(rate) = length.and_then(|length| rate_of(size, length)) {
            rows.push(InfoRow::new("Bit rate", bit_rate(rate)));
        }
        if let Some(writer) = &self.writer {
            rows.push(InfoRow::new("Written by", clip(writer)));
        }
        if let Some(created) = &self.created {
            rows.push(InfoRow::new("Created", clip(created)));
        }
        rows
    }
}

fn longest(lengths: impl Iterator<Item = Time>) -> Option<Time> {
    lengths.max_by_key(|length| length.milliseconds())
}

fn rows_part(title: &str, rows: impl IntoIterator<Item = InfoRow>) -> InfoPart {
    InfoPart::Rows {
        title: Some(title.into()),
        rows: rows.into_iter().collect(),
    }
}

fn picture_rows(track: &Track, length: Option<Time>) -> Vec<InfoRow> {
    let Kind::Video(picture) = &track.kind else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    if let Some((width, height)) = picture.size {
        let (width, height) = match picture.turned {
            90 | 270 => (height, width),
            _ => (width, height),
        };
        let shape = shape(width, height);
        rows.push(InfoRow::new(
            "Size",
            format!("{width} × {height} · {shape}"),
        ));
    }
    if let Some((width, height)) = picture.stored {
        rows.push(InfoRow::new("Stored as", format!("{width} × {height}")));
    }
    if picture.mirrored {
        rows.push(InfoRow::new("Turned", "mirrored"));
    } else if picture.turned != 0 {
        rows.push(InfoRow::new(
            "Turned",
            format!("{}° clockwise", picture.turned),
        ));
    }
    let length = length.map(Time::words);
    let frames = picture
        .shown
        .as_ref()
        .and_then(shown::Shown::frames)
        .map(|frames| match frames {
            1 => "1 frame".into(),
            _ => format!("{} frames", thousands(frames)),
        });
    let lasts: Vec<_> = [length, frames].into_iter().flatten().collect();
    if !lasts.is_empty() {
        rows.push(InfoRow::new("Length", lasts.join(" · ")));
    }
    if let Some(rate) = picture.shown.as_ref().and_then(shown::Shown::rate) {
        rows.push(InfoRow::new("Frame rate", rate.words()));
    }
    codec_rows(&mut rows, track);
    if let Some(pixels) = track.codec.pixels {
        rows.push(InfoRow::new("Pixel format", pixels.words()));
    }
    let words = |colour: Colour| colour.words(track.codec.pixels);
    let colour = picture.colour.and_then(words);
    if let Some(colour) = colour.or_else(|| track.codec.colour.and_then(words)) {
        rows.push(InfoRow::new("Colour", colour));
    }
    rows
}

fn sound_rows(track: &Track, length: Option<Time>) -> Vec<InfoRow> {
    let Kind::Sound(sound) = &track.kind else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    if let Some(length) = length {
        rows.push(InfoRow::new("Length", length.words()));
    }
    codec_rows(&mut rows, track);
    if let Some(channels) = sound.channels {
        let words = match channels {
            1 => "mono".into(),
            2 => "stereo".into(),
            6 if sound.surround => "5.1".into(),
            8 if sound.surround => "7.1".into(),
            count => format!("{count} channels"),
        };
        rows.push(InfoRow::new("Channels", words));
    }
    if let Some(rate) = sound.sample_rate {
        let words = match (rate / 1000, rate % 1000) {
            (kilo, 0) => format!("{kilo} kHz"),
            (kilo, rest) => format!("{kilo}.{} kHz", format!("{rest:03}").trim_end_matches('0')),
        };
        rows.push(InfoRow::new("Sample rate", words));
    }
    if let Some(bits) = sound.bits {
        rows.push(InfoRow::new("Sample size", format!("{bits} bits")));
    }
    if let Some(language) = &track.language {
        rows.push(InfoRow::new("Language", clip(language)));
    }
    rows
}

fn codec_rows(rows: &mut Vec<InfoRow>, track: &Track) {
    rows.push(InfoRow::new("Codec", clip(&track.codec.words())));
    if let Some(tag) = &track.codec.tag {
        rows.push(InfoRow::new("Codec tag", clip(tag)).mono());
    }
    if let Some(rate) = track.bits_a_second() {
        rows.push(InfoRow::new("Bit rate", bit_rate(rate)));
    }
}

fn structure_part(source: &mut Source, structure: Outline) -> Result<InfoPart, Malformed> {
    let (node, cut) = structure.into_node();
    // A tree beside other parts is printed as a value by the command.
    let asked = source.tree_encoding;
    if asked == Encoding::Raw {
        source.tree_encoding = Encoding::Legacy;
    }
    let info = tree::info(source, String::new(), node, Some(cut));
    source.tree_encoding = asked;
    info?.parts.pop().ok_or(Malformed)
}

/// Bits a second.
fn rate_of(bytes: u64, length: Time) -> Option<u64> {
    let bits = u128::from(bytes) * 8 * u128::from(length.per_second);
    u64::try_from(bits / u128::from(length.ticks.max(1))).ok()
}

/// `96 kbit/s`, `5.2 Mbit/s`.
fn bit_rate(bits: u64) -> String {
    match bits {
        0..1000 => format!("{bits} bit/s"),
        1000..1_000_000 => format!("{} kbit/s", (bits + 500) / 1000),
        _ => format!(
            "{} Mbit/s",
            hundredths(bits.saturating_add(50_000) / 100_000 * 10)
        ),
    }
}

/// Shapes with a name. A picture less than a pixel away from one has it.
const SHAPES: [(u32, u32); 7] = [(16, 9), (9, 16), (4, 3), (3, 4), (3, 2), (2, 3), (1, 1)];

/// `16:9`, or `1.85:1` where whole numbers say little.
fn shape(width: u32, height: u32) -> String {
    let (mut a, mut b) = (width, height);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let divisor = a.max(1);
    let (wide, high) = (width / divisor, height / divisor);
    if wide.max(high) <= 21 {
        return format!("{wide}:{high}");
    }
    let near = |&&(wide, high): &&(u32, u32)| {
        let (across, down) = (
            u64::from(width) * u64::from(high),
            u64::from(height) * u64::from(wide),
        );
        across.abs_diff(down) <= u64::from(wide.max(high))
    };
    if let Some((wide, high)) = SHAPES.iter().find(near) {
        return format!("{wide}:{high}");
    }
    let (long, short) = (
        u64::from(width.max(height)),
        u64::from(width.min(height).max(1)),
    );
    let ratio = hundredths((long * 100 + short / 2) / short);
    if width >= height {
        format!("{ratio}:1")
    } else {
        format!("1:{ratio}")
    }
}

fn thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// Text of the file, on one line and not longer than a row can use.
fn clip(text: &str) -> String {
    let shown = super::display(text.as_bytes());
    match shown.char_indices().nth(MAX_TEXT_CHARS) {
        Some((end, _)) => format!("{}…", &shown[..end]),
        None => shown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_length_is_said_to_the_millisecond() {
        let words = |ticks, per_second| Time::new(ticks, per_second).unwrap().words();
        assert_eq!(words(12_480, 1000), "0:12.480");
        assert_eq!(words(1, 3), "0:00.333");
        assert_eq!(words(3_723_004, 1000), "1:02:03.004");
        assert_eq!(Time::new(0, 1000), None);
        assert_eq!(Time::new(1, 0), None);
    }

    #[test]
    fn rates_shapes_and_counts_are_said_shortly() {
        assert_eq!(
            Rate::even(30_000, 1001).unwrap().words(),
            "29.97 fps, steady"
        );
        assert_eq!(Rate::even(30, 1).unwrap().words(), "30 fps, steady");
        let uneven = Rate {
            uneven: Some((1200, 6000)),
            ..Rate::even(25, 2).unwrap()
        };
        assert_eq!(uneven.words(), "uneven, 12 to 60 fps, 12.5 on average");
        assert_eq!(uneven.usual(), "24");
        assert_eq!(Rate::even(17_580, 527).unwrap().usual(), "60");
        assert_eq!(Rate::even(12_500, 499).unwrap().usual(), "25");
        assert_eq!(Rate::even(240, 1).unwrap().usual(), "240");
        assert_eq!(shape(1920, 1080), "16:9");
        assert_eq!(shape(1080, 1920), "9:16");
        assert_eq!(shape(427, 240), "16:9");
        assert_eq!(shape(480, 854), "9:16");
        assert_eq!(shape(1998, 1080), "1.85:1");
        assert_eq!(shape(886, 1920), "1:2.17");
        assert_eq!(bit_rate(95_600), "96 kbit/s");
        assert_eq!(bit_rate(5_230_000), "5.2 Mbit/s");
        assert_eq!(thousands(1_234_567), "1,234,567");
    }

    #[test]
    fn a_codec_nobody_can_name_leaves_the_list_out() {
        let named = |word: Option<&str>| Codec {
            rfc6381: word.map(Into::into),
            ..Codec::named("X")
        };
        let mut media = Media {
            tracks: vec![
                Track::new(Kind::Video(Picture::default()), named(Some("avc1.640028"))),
                Track::new(Kind::Sound(Sound::default()), named(Some("mp4a.40.2"))),
                Track::new(Kind::Other("subtitles"), named(None)),
            ],
            ..Media::default()
        };
        let facts = media.facts(None);
        assert_eq!(facts.codecs.as_deref(), Some("avc1.640028,mp4a.40.2"));
        assert!(facts.sound);
        media.tracks[1].codec.rfc6381 = None;
        assert_eq!(media.facts(None).codecs, None);
    }
}

#[cfg(test)]
mod presentation_tests {
    use super::*;

    fn row(rows: &[InfoRow], label: &str) -> Option<String> {
        rows.iter()
            .find(|row| row.label == label)
            .map(|row| row.value.clone())
    }

    #[test]
    fn colour_names_only_what_the_transfer_primaries_and_depth_establish() {
        for (primaries, transfer, full_range, bits, expected) in [
            (
                12,
                16,
                Some(false),
                8,
                Some("Display P3, PQ, limited range"),
            ),
            (9, 16, Some(false), 8, Some("BT.2020, PQ, limited range")),
            (
                9,
                16,
                Some(false),
                10,
                Some("BT.2020, HDR10 (PQ), limited range"),
            ),
            (9, 18, Some(false), 10, Some("BT.2020, HLG, limited range")),
            (2, 2, Some(true), 8, Some("full range")),
            (2, 2, Some(false), 8, None),
        ] {
            let mut codec = Codec::named("Example");
            codec.pixels = Some(Pixels {
                chroma: "4:2:0",
                bits,
            });
            let picture = Picture {
                colour: Some(Colour {
                    primaries,
                    transfer,
                    matrix: 2,
                    full_range,
                }),
                ..Picture::default()
            };
            let track = Track::new(Kind::Video(picture), codec);
            assert_eq!(
                row(&picture_rows(&track, None), "Colour").as_deref(),
                expected
            );
        }
    }

    #[test]
    fn channel_counts_without_speaker_positions_do_not_claim_surround() {
        for (channels, expected) in [(6, "6 channels"), (8, "8 channels")] {
            let sound = Sound {
                channels: Some(channels),
                ..Sound::default()
            };
            let track = Track::new(Kind::Sound(sound), Codec::named("PCM"));
            assert_eq!(
                row(&sound_rows(&track, None), "Channels").as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn track_cells_clean_control_characters_and_clip_long_text() {
        let mut track = Track::new(Kind::Other("subtitles"), Codec::named("a\nb"));
        let language = format!("a\t{}", "b".repeat(400));
        track.language = Some(language.clone());
        let media = Media {
            tracks: vec![track],
            ..Media::default()
        };
        let InfoPart::Table { rows, .. } = media.track_table() else {
            unreachable!()
        };
        assert_eq!(rows[0][1], Some(InfoCell::Text("a�b".into())));
        assert_eq!(rows[0][3], Some(InfoCell::Text(clip(&language))));
    }

    #[test]
    fn a_track_that_states_no_length_or_language_leaves_those_cells_empty() {
        let media = Media {
            tracks: vec![Track::new(Kind::Other("data"), Codec::named("mebx"))],
            ..Media::default()
        };
        let InfoPart::Table { rows, .. } = media.track_table() else {
            unreachable!()
        };
        let empty = Some(InfoCell::Text(String::new()));
        assert_eq!(rows[0][2..], [empty.clone(), empty]);
    }

    #[test]
    fn playback_problems_name_the_affected_players() {
        for (name, expected) in [
            ("Matroska", "iPhones and Safari do not play it."),
            (
                "ProRes 422 HQ",
                "Android phones and most browsers do not play it.",
            ),
            ("MPEG-4 Visual", "Browsers do not play it."),
            ("H.263", "Browsers do not play it."),
            ("MPEG-1", "Browsers do not play it."),
            ("MPEG-2", "Browsers do not play it."),
        ] {
            assert_eq!(Problem::refused_format(name).why, expected);
        }
    }

    #[test]
    fn copy_repairs_map_picture_sound_and_subtitles() {
        for problem in [
            Problem::index_at_the_end(false),
            Problem::refused_tag(&[0, 2], false),
        ] {
            let command = problem.fix.unwrap();
            assert!(
                command.contains(r#"-map "0:v?" -map "0:a?" -map "0:s?""#),
                "{command}"
            );
        }
    }
}
