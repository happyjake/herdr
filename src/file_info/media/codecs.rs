//! Codec configuration records shared by the MP4 and WebM readers.

use super::{Codec, Colour, Pixels, Sound};

/// `avcC`: H.264.
pub(super) fn avc(tag: &str, config: &[u8]) -> Codec {
    let mut codec = tagged("H.264", tag);
    let Some(&[1, idc, constraints, level]) = config.first_chunk::<4>() else {
        return codec;
    };
    let word = if tag == "avc3" { tag } else { "avc1" };
    codec.rfc6381 = Some(format!("{word}.{idc:02x}{constraints:02x}{level:02x}"));
    let profile = match idc {
        66 if constraints & 0x40 != 0 => "Constrained Baseline",
        66 => "Baseline",
        77 => "Main",
        88 => "Extended",
        100 => "High",
        110 if constraints & 0x10 != 0 => "High 10 Intra",
        110 => "High 10",
        122 if constraints & 0x10 != 0 => "High 4:2:2 Intra",
        122 => "High 4:2:2",
        244 if constraints & 0x10 != 0 => "High 4:4:4 Intra",
        244 => "High 4:4:4 Predictive",
        44 => "CAVLC 4:4:4 Intra",
        _ => "",
    };
    if !profile.is_empty() {
        let level = if level == 9
            || (level == 11 && matches!(idc, 66 | 77 | 88) && constraints & 0x10 != 0)
        {
            "1b".into()
        } else {
            format!("{}.{}", level / 10, level % 10)
        };
        codec.profile = Some(format!("{profile}, level {level}"));
    }
    if let Some(rbsp) = avc_sps(config).and_then(|nal| nal.get(1..)).map(unescape) {
        let mut bits = Bits::new(&rbsp);
        codec.pixels = avc_pixels(&mut bits);
        codec.colour = avc_vui(&mut bits);
    }
    codec
}

fn avc_sps(config: &[u8]) -> Option<&[u8]> {
    let count = *config.get(5)? & 31;
    let mut bytes = config.get(6..)?;
    for _ in 0..count {
        let nal = take_nal(&mut bytes)?;
        if nal.first().is_some_and(|header| header & 31 == 7) {
            return Some(nal);
        }
    }
    None
}

fn avc_pixels(bits: &mut Bits<'_>) -> Option<Pixels> {
    let profile = bits.read(8)?;
    bits.skip(16)?;
    bits.ue()?;
    if matches!(
        profile,
        44 | 83 | 86 | 100 | 110 | 118 | 122 | 128 | 134 | 135 | 138 | 139 | 144 | 244
    ) {
        let chroma = bits.ue()?;
        if chroma == 3 {
            bits.skip(1)?;
        }
        let depth = bits.ue()?.checked_add(8)?;
        let chroma_depth = bits.ue()?.checked_add(8)?;
        bits.skip(1)?;
        if bits.flag()? {
            for index in 0..if chroma == 3 { 12 } else { 8 } {
                if bits.flag()? {
                    let mut scale = 8_i64;
                    for _ in 0..if index < 6 { 16 } else { 64 } {
                        if scale != 0 {
                            scale = (scale + bits.se()?).rem_euclid(256);
                        }
                    }
                }
            }
        }
        pixels(chroma, depth.max(chroma_depth))
    } else if matches!(profile, 66 | 77 | 88) {
        pixels(1, 8)
    } else {
        None
    }
}

fn avc_vui(bits: &mut Bits<'_>) -> Option<Colour> {
    bits.ue()?; // log2_max_frame_num_minus4
    match bits.ue()? {
        0 => {
            bits.ue()?;
        }
        1 => {
            bits.skip(1)?;
            bits.se()?;
            bits.se()?;
            let cycle = bits.ue()?;
            if cycle > 255 {
                return None;
            }
            for _ in 0..cycle {
                bits.se()?;
            }
        }
        _ => {}
    }
    bits.ue()?;
    bits.skip(1)?;
    bits.ue()?;
    bits.ue()?;
    if !bits.flag()? {
        bits.skip(1)?;
    }
    bits.skip(1)?;
    if bits.flag()? {
        for _ in 0..4 {
            bits.ue()?;
        }
    }
    bits.flag()?.then(|| vui_colour(bits)).flatten()
}

/// `hvcC`: HEVC.
pub(super) fn hevc(tag: &str, config: &[u8]) -> Codec {
    let mut codec = tagged("HEVC", tag);
    let Some(head) = config.first_chunk::<23>().filter(|head| head[0] == 1) else {
        return codec;
    };
    let profile_idc = head[1] & 31;
    let tier = if head[1] & 32 != 0 { "High" } else { "Main" };
    let level = head[12];
    let profile = match profile_idc {
        1 => Some("Main"),
        2 => Some("Main 10"),
        3 => Some("Main Still Picture"),
        4 => Some("Rext"),
        _ => None,
    };
    codec.profile = profile.map(|profile| {
        format!(
            "{profile}, level {}.{}, {tier} tier",
            level / 30,
            level % 30 / 3
        )
    });
    let space = ["", "A", "B", "C"][usize::from(head[1] >> 6)];
    let compat = u32::from_be_bytes([head[2], head[3], head[4], head[5]]).reverse_bits();
    let word = if tag == "hev1" { tag } else { "hvc1" };
    let tier = if head[1] & 32 != 0 { 'H' } else { 'L' };
    let mut rfc = format!("{word}.{space}{profile_idc}.{compat:X}.{tier}{level}");
    if let Some(last) = head[6..12].iter().rposition(|&byte| byte != 0) {
        for byte in &head[6..=6 + last] {
            use std::fmt::Write as _;
            let _ = write!(rfc, ".{byte:02X}");
        }
    }
    codec.rfc6381 = Some(rfc);
    codec.pixels = pixels(
        u32::from(head[16] & 3),
        8 + u32::from((head[17] & 7).max(head[18] & 7)),
    );
    codec.colour =
        hevc_sps(config).and_then(|nal| hevc_vui(&mut Bits::new(&unescape(nal.get(2..)?))));
    codec
}

fn take_nal<'a>(bytes: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = u16::from_be_bytes(*bytes.first_chunk()?);
    let (nal, rest) = bytes.get(2..)?.split_at_checked(usize::from(len))?;
    *bytes = rest;
    Some(nal)
}

fn hevc_sps(config: &[u8]) -> Option<&[u8]> {
    let count = *config.get(22)?;
    let mut bytes = config.get(23..)?;
    for _ in 0..count {
        let [tag, hi, lo] = *bytes.first_chunk()?;
        bytes = bytes.get(3..)?;
        for _ in 0..u16::from_be_bytes([hi, lo]) {
            let nal = take_nal(&mut bytes)?;
            if tag & 63 == 33 && nal.first().is_some_and(|header| (header >> 1) & 63 == 33) {
                return Some(nal);
            }
        }
    }
    None
}

fn hevc_vui(bits: &mut Bits<'_>) -> Option<Colour> {
    bits.skip(4)?;
    let layers = bits.read(3)? as usize;
    bits.skip(1 + 96)?;
    let mut layer_flags = [(false, false); 7];
    for flags in layer_flags.iter_mut().take(layers) {
        *flags = (bits.flag()?, bits.flag()?);
    }
    if layers != 0 {
        bits.skip((8 - layers) * 2)?;
    }
    for (profile, level) in layer_flags.into_iter().take(layers) {
        bits.skip(usize::from(profile) * 88 + usize::from(level) * 8)?;
    }
    bits.ue()?;
    if bits.ue()? == 3 {
        bits.skip(1)?;
    }
    bits.ue()?;
    bits.ue()?;
    if bits.flag()? {
        for _ in 0..4 {
            bits.ue()?;
        }
    }
    bits.ue()?;
    bits.ue()?;
    let poc_bits = bits.ue()?.checked_add(4)?;
    if poc_bits > 16 {
        return None;
    }
    let order_from = if bits.flag()? { 0 } else { layers };
    for _ in order_from..=layers {
        for _ in 0..3 {
            bits.ue()?;
        }
    }
    for _ in 0..6 {
        bits.ue()?;
    }
    if bits.flag()? && bits.flag()? {
        hevc_scaling_list(bits)?;
    }
    bits.skip(2)?;
    if bits.flag()? {
        bits.skip(8)?;
        bits.ue()?;
        bits.ue()?;
        bits.skip(1)?;
    }
    hevc_reference_sets(bits)?;
    if bits.flag()? {
        let count = bits.ue()?;
        if count > 32 {
            return None;
        }
        bits.skip((poc_bits as usize + 1) * count as usize)?;
    }
    bits.skip(2)?;
    bits.flag()?.then(|| vui_colour(bits)).flatten()
}

fn hevc_scaling_list(bits: &mut Bits<'_>) -> Option<()> {
    for size in 0..4 {
        for _ in 0..if size == 3 { 2 } else { 6 } {
            if bits.flag()? {
                if size > 1 {
                    bits.se()?;
                }
                for _ in 0..if size == 0 { 16 } else { 64 } {
                    bits.se()?;
                }
            } else {
                bits.ue()?;
            }
        }
    }
    Some(())
}

fn hevc_reference_sets(bits: &mut Bits<'_>) -> Option<()> {
    let count = bits.ue()?;
    if count > 64 {
        return None;
    }
    let mut previous = 0;
    for index in 0..count {
        if index != 0 && bits.flag()? {
            bits.skip(1)?;
            bits.ue()?;
            let mut used = 0;
            for _ in 0..=previous {
                used += u32::from(bits.flag()? || bits.flag()?);
            }
            previous = used;
        } else {
            previous = bits.ue()?.checked_add(bits.ue()?)?;
            if previous > 64 {
                return None;
            }
            for _ in 0..previous {
                bits.ue()?;
                bits.skip(1)?;
            }
        }
    }
    Some(())
}

fn vui_colour(bits: &mut Bits<'_>) -> Option<Colour> {
    if bits.flag()? && bits.read(8)? == 255 {
        bits.skip(32)?;
    }
    if bits.flag()? {
        bits.skip(1)?;
    }
    if !bits.flag()? {
        return None;
    }
    bits.skip(3)?;
    let full_range = Some(bits.flag()?);
    if bits.flag()? {
        let mut colour = colour_description(bits)?;
        colour.full_range = full_range;
        return Some(colour);
    }
    Some(Colour {
        primaries: 2,
        transfer: 2,
        matrix: 2,
        full_range,
    })
}

fn colour_description(bits: &mut Bits<'_>) -> Option<Colour> {
    Some(Colour {
        primaries: bits.read(8)? as u16,
        transfer: bits.read(8)? as u16,
        matrix: bits.read(8)? as u16,
        full_range: None,
    })
}

/// `av1C`: AV1.
pub(super) fn av1(tag: &str, config: &[u8]) -> Codec {
    let mut codec = tagged("AV1", tag);
    let Some(&[0x81, seq, flags, _]) = config.first_chunk::<4>() else {
        return codec;
    };
    let profile = seq >> 5;
    let level = seq & 31;
    let tier = if flags & 128 != 0 { 'H' } else { 'M' };
    let depth = if flags & 64 == 0 {
        8
    } else if flags & 32 == 0 {
        10
    } else {
        12
    };
    codec.rfc6381 = Some(format!("av01.{profile}.{level:02}{tier}.{depth:02}"));
    codec.profile = ["Main", "High", "Professional"]
        .get(usize::from(profile))
        .map(|profile| {
            let tier = if tier == 'H' { "High" } else { "Main" };
            format!(
                "{profile}, level {}.{}, {tier} tier",
                2 + level / 4,
                level % 4
            )
        });
    let chroma = if flags & 16 != 0 {
        0
    } else {
        match flags & 12 {
            12 => 1,
            8 => 2,
            0 => 3,
            _ => 4,
        }
    };
    codec.pixels = pixels(chroma, depth);
    codec.colour = config
        .get(4..)
        .and_then(sequence_header)
        .and_then(|header| av1_colour(&mut Bits::new(header)));
    codec
}

fn sequence_header(mut obus: &[u8]) -> Option<&[u8]> {
    while let Some((&header, rest)) = obus.split_first() {
        obus = rest.get(usize::from(header & 4 != 0)..)?;
        let len = if header & 2 != 0 {
            obu_length(&mut obus)?
        } else {
            obus.len()
        };
        let (obu, rest) = obus.split_at_checked(len)?;
        if (header >> 3) & 15 == 1 {
            return Some(obu);
        }
        obus = rest;
    }
    None
}

fn obu_length(bytes: &mut &[u8]) -> Option<usize> {
    let mut len = 0_u64;
    for shift in (0..56).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        len |= u64::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return usize::try_from(len).ok();
        }
    }
    None
}

fn av1_colour(bits: &mut Bits<'_>) -> Option<Colour> {
    let profile = bits.read(3)?;
    bits.skip(1)?;
    let reduced = bits.flag()?;
    if reduced {
        bits.skip(5)?;
    } else {
        av1_operating_points(bits)?;
    }
    let width = bits.read(4)? as usize + 1;
    let height = bits.read(4)? as usize + 1;
    bits.skip(width + height)?;
    if !reduced && bits.flag()? {
        bits.skip(7)?;
    }
    bits.skip(3)?;
    if !reduced {
        bits.skip(4)?;
        let order_hint = bits.flag()?;
        if order_hint {
            bits.skip(2)?;
        }
        let screen_content = bits.flag()? || bits.flag()?;
        if screen_content && !bits.flag()? {
            bits.skip(1)?;
        }
        if order_hint {
            bits.skip(3)?;
        }
    }
    bits.skip(3)?;
    let high = bits.flag()?;
    if profile == 2 && high {
        bits.skip(1)?;
    }
    let mono = profile != 1 && bits.flag()?;
    let mut colour = if bits.flag()? {
        colour_description(bits)?
    } else {
        Colour {
            primaries: 2,
            transfer: 2,
            matrix: 2,
            full_range: None,
        }
    };
    let rgb = !mono && (colour.primaries, colour.transfer, colour.matrix) == (1, 13, 0);
    colour.full_range = Some(rgb || bits.flag()?);
    Some(colour)
}

fn av1_operating_points(bits: &mut Bits<'_>) -> Option<()> {
    let mut delay = None;
    if bits.flag()? {
        bits.skip(64)?;
        if bits.flag()? {
            bits.ue()?;
        }
        if bits.flag()? {
            delay = Some(bits.read(5)? as usize + 1);
            bits.skip(42)?;
        }
    }
    let initial_delay = bits.flag()?;
    for _ in 0..=bits.read(5)? {
        bits.skip(12)?;
        if bits.read(5)? > 7 {
            bits.skip(1)?;
        }
        if let Some(delay) = delay {
            if bits.flag()? {
                bits.skip(2 * delay + 1)?;
            }
        }
        if initial_delay && bits.flag()? {
            bits.skip(4)?;
        }
    }
    Some(())
}

/// `vpcC` without its version and flags. WebM often carries no record.
pub(super) fn vp(name: &str, tag: &str, config: &[u8]) -> Codec {
    let mut codec = tagged(name, tag);
    let Some(&[profile, level, flags, primaries, transfer, matrix, _, _]) =
        config.first_chunk::<8>()
    else {
        return codec;
    };
    let word = if name == "VP9" { "vp09" } else { "vp08" };
    let depth = flags >> 4;
    let chroma = (flags >> 1) & 7;
    let full = flags & 1;
    if !matches!(depth, 8 | 10 | 12) || chroma > 3 {
        return codec;
    }
    if level != 0 {
        codec.rfc6381 = Some(format!("{word}.{profile:02}.{level:02}.{depth:02}.{chroma:02}.{primaries:02}.{transfer:02}.{matrix:02}.{full:02}"));
    }
    codec.profile = Some(if level == 0 {
        format!("Profile {profile}")
    } else {
        format!("Profile {profile}, level {}.{}", level / 10, level % 10)
    });
    codec.pixels = pixels(u32::from(chroma.max(1)), u32::from(depth));
    codec.colour = Some(Colour {
        primaries: primaries.into(),
        transfer: transfer.into(),
        matrix: matrix.into(),
        full_range: Some(full != 0),
    });
    codec
}

/// The AudioSpecificConfig of AAC.
pub(super) fn aac(tag: &str, config: &[u8]) -> Codec {
    let mut codec = tagged("AAC", tag);
    let Some(object) = aac_object(config).filter(|&object| object != 0) else {
        return codec;
    };
    codec.rfc6381 = Some(format!("mp4a.40.{object}"));
    let parsed = AudioConfig::read(config);
    codec.profile = match (
        object,
        parsed.as_ref().is_some_and(|config| config.sbr),
        parsed.is_some_and(|config| config.ps),
    ) {
        (29, _, _) | (_, true, true) => Some("HE-AACv2"),
        (5, _, _) | (_, true, false) => Some("HE-AAC"),
        (1, _, _) => Some("Main"),
        (2, _, _) => Some("LC"),
        (3, _, _) => Some("SSR"),
        (4, _, _) => Some("LTP"),
        _ => None,
    }
    .map(str::to_owned);
    codec
}

pub(super) fn aac_object(config: &[u8]) -> Option<u32> {
    object_type(&mut Bits::new(config))
}

pub(super) fn aac_sound(config: &[u8]) -> Sound {
    AudioConfig::read(config).map_or_else(Sound::default, |config| Sound {
        channels: config.channels.map(|channels| {
            if config.ps && channels == 1 {
                2
            } else {
                channels
            }
        }),
        sample_rate: config.rate,
        bits: None,
        surround: config.surround,
    })
}

struct AudioConfig {
    rate: Option<u32>,
    channels: Option<u16>,
    surround: bool,
    sbr: bool,
    ps: bool,
}

impl AudioConfig {
    fn read(config: &[u8]) -> Option<Self> {
        let mut bits = Bits::new(config);
        let mut object = object_type(&mut bits)?;
        let mut rate = frequency(&mut bits)?;
        let mut channel_code = bits.read(4)?;
        let mut sbr = matches!(object, 5 | 29);
        let mut ps = object == 29;
        let explicit = sbr;
        if explicit {
            rate = frequency(&mut bits)?;
            object = object_type(&mut bits)?;
            if object == 22 {
                channel_code = bits.read(4)?;
            }
        }
        let mut channels = match channel_code {
            1..=6 => Some(channel_code as u16),
            7 | 12 | 14 => Some(8),
            11 => Some(7),
            _ => None,
        };
        if let Some(pce_channels) = ga_config(&mut bits, object, channel_code) {
            channels = pce_channels.or(channels);
            if !explicit && bits.read(11) == Some(0x2b7) && object_type(&mut bits) == Some(5) {
                sbr = bits.flag().unwrap_or(false);
                if sbr {
                    rate = frequency(&mut bits).flatten().or(rate);
                    if bits.read(11) == Some(0x548) {
                        ps = bits.flag().unwrap_or(false);
                    }
                }
            }
        }
        Some(Self {
            rate,
            channels,
            surround: matches!(channel_code, 6 | 7 | 12 | 14),
            sbr,
            ps,
        })
    }
}

fn object_type(bits: &mut Bits<'_>) -> Option<u32> {
    match bits.read(5)? {
        31 => Some(32 + bits.read(6)?),
        object => Some(object),
    }
}

fn frequency(bits: &mut Bits<'_>) -> Option<Option<u32>> {
    let rates = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    match bits.read(4)? {
        15 => Some(Some(bits.read(24)?).filter(|&rate| rate != 0)),
        index => Some(rates.get(index as usize).copied()),
    }
}

fn ga_config(bits: &mut Bits<'_>, object: u32, channel_code: u32) -> Option<Option<u16>> {
    if !matches!(object, 1..=4 | 6 | 7 | 17 | 19..=23) {
        return None;
    }
    bits.skip(1)?;
    if bits.flag()? {
        bits.skip(14)?;
    }
    let extension = bits.flag()?;
    let pce = if channel_code == 0 {
        Some(program_channels(bits)?)
    } else {
        None
    };
    if matches!(object, 6 | 20) {
        bits.skip(3)?;
    }
    if extension {
        if object == 22 {
            bits.skip(16)?;
        }
        if matches!(object, 17 | 19 | 20 | 23) {
            bits.skip(3)?;
        }
        bits.skip(1)?;
    }
    if matches!(object, 17 | 19..=23) && bits.read(2)? > 1 {
        return None;
    }
    Some(pce)
}

fn program_channels(bits: &mut Bits<'_>) -> Option<u16> {
    bits.skip(10)?;
    let elements = bits.read(4)? + bits.read(4)? + bits.read(4)?;
    let lfe = bits.read(2)?;
    let associated = bits.read(3)?;
    let coupling = bits.read(4)?;
    for count in [4, 4, 3] {
        if bits.flag()? {
            bits.skip(count)?;
        }
    }
    let mut channels = lfe as u16;
    for _ in 0..elements {
        channels += 1 + u16::from(bits.flag()?);
        bits.skip(4)?;
    }
    bits.skip((4 * (lfe + associated) + 5 * coupling) as usize)?;
    bits.skip((8 - bits.at % 8) % 8)?;
    let comment = bits.read(8)? as usize;
    bits.skip(8 * comment)?;
    Some(channels)
}

fn pixels(chroma: u32, depth: u32) -> Option<Pixels> {
    Some(Pixels {
        chroma: ["4:0:0", "4:2:0", "4:2:2", "4:4:4"].get(chroma as usize)?,
        bits: u8::try_from(depth).ok()?,
    })
}

fn tagged(name: &str, tag: &str) -> Codec {
    Codec {
        tag: Some(tag.into()),
        ..Codec::named(name)
    }
}

/// Remove the emulation-prevention byte following two zero bytes in a NAL unit.
fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut zeroes = 0;
    nal.iter()
        .copied()
        .filter(|&byte| {
            if zeroes == 2 && byte == 3 {
                zeroes = 0;
                return false;
            }
            zeroes = if byte == 0 { (zeroes + 1).min(2) } else { 0 };
            true
        })
        .collect()
}

struct Bits<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Bits<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        let at = self.at.checked_add(count)?;
        if at > self.bytes.len().saturating_mul(8) {
            return None;
        }
        self.at = at;
        Some(())
    }

    fn read(&mut self, count: usize) -> Option<u32> {
        if count > 32 {
            return None;
        }
        let start = self.at;
        self.skip(count)?;
        let mut value = 0;
        for at in start..self.at {
            let byte = self.bytes.get(at / 8)?;
            value = (value << 1) | u32::from((byte >> (7 - at % 8)) & 1);
        }
        Some(value)
    }

    fn flag(&mut self) -> Option<bool> {
        self.read(1).map(|bit| bit != 0)
    }

    fn ue(&mut self) -> Option<u32> {
        for zeros in 0..32 {
            if self.flag()? {
                return Some((1 << zeros) - 1 + self.read(zeros)?);
            }
        }
        None
    }

    fn se(&mut self) -> Option<i64> {
        let value = i64::from(self.ue()?);
        Some(if value % 2 == 0 {
            -(value / 2)
        } else {
            value / 2 + 1
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unspecified_vp_level_has_no_codec_word() {
        let codec = vp("VP9", "vp09", &[0, 0, 0x82, 1, 1, 1, 0, 0]);
        assert_eq!(codec.rfc6381, None);
        assert_eq!(codec.profile.as_deref(), Some("Profile 0"));
        assert_eq!(codec.pixels, pixels(1, 8));
    }

    #[test]
    fn hevc_reverses_compatibility_bits_and_keeps_significant_constraints() {
        let mut config = [0; 23];
        config[..13].copy_from_slice(&[1, 1, 0x60, 0, 0, 0, 0xb0, 0, 0, 0, 0, 0, 93]);
        let codec = hevc("hvc1", &config);
        assert_eq!(codec.rfc6381.as_deref(), Some("hvc1.1.6.L93.B0"));
        assert_eq!(codec.profile.as_deref(), Some("Main, level 3.1, Main tier"));
    }

    #[test]
    fn av1_configuration_says_profile_level_and_bit_depth() {
        let codec = av1("av01", &[0x81, 8, 12, 0]);
        assert_eq!(codec.rfc6381.as_deref(), Some("av01.0.08M.08"));
        assert_eq!(codec.pixels, pixels(1, 8));
    }

    #[test]
    fn aac_uses_the_extension_rate_and_stereo_for_parametric_stereo() {
        let config = [0xeb, 0x8a, 0x08, 0x00]; // AOT 29, 22050 Hz, mono, 44100 Hz, AOT 2.
        let codec = aac("mp4a", &config);
        assert_eq!(codec.profile.as_deref(), Some("HE-AACv2"));
        assert_eq!(codec.rfc6381.as_deref(), Some("mp4a.40.29"));
        assert_eq!(aac_sound(&config).sample_rate, Some(44_100));
        assert_eq!(aac_sound(&config).channels, Some(2));
    }
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn avc_constraint_set_three_names_high_intra_profiles() {
        for (id, profile) in [
            (110, "High 10 Intra, level 1.0"),
            (122, "High 4:2:2 Intra, level 1.0"),
            (244, "High 4:4:4 Intra, level 1.0"),
        ] {
            assert_eq!(
                avc("avc1", &[1, id, 0x10, 10]).profile.as_deref(),
                Some(profile)
            );
        }
    }
}
