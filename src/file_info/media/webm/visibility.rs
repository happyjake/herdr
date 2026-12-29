//! Display flags in WebM's VP8, VP9 and AV1 coded frame headers.

use super::ebml::Reader;

pub(super) const MAX_HEAD_READS: usize = 9;
const MAX_HEAD_BYTES: u64 = 128;

#[derive(Clone, Copy, Debug)]
pub(super) enum VideoCodec {
    Vp8,
    Vp9,
    Av1(Option<bool>),
}

impl VideoCodec {
    pub(super) fn new(id: &str, private: &[u8]) -> Option<Self> {
        match id {
            "V_VP8" => Some(Self::Vp8),
            "V_VP9" => Some(Self::Vp9),
            "V_AV1" => Some(Self::Av1(av1_configuration(private))),
            _ => None,
        }
    }

    /// Whether all frames in this block agree about being displayed. A
    /// partial or mixed result cannot supply starts for the whole lace.
    pub(super) fn shows(
        &mut self,
        reader: &mut Reader<'_>,
        at: u64,
        end: u64,
        sizes: &[u64],
    ) -> Option<bool> {
        let mut head = Head {
            reader,
            reads: MAX_HEAD_READS,
            bytes: MAX_HEAD_BYTES,
        };
        let shown = self.laced(&mut head, at, end, sizes);
        if let (None, Self::Av1(reduced)) = (shown, self) {
            // An uninspected packet may have changed the sequence header.
            *reduced = None;
        }
        shown
    }

    fn laced(
        &mut self,
        head: &mut Head<'_, '_>,
        mut at: u64,
        end: u64,
        sizes: &[u64],
    ) -> Option<bool> {
        let mut shown = None;
        for size in sizes.iter().copied().map(Some).chain([None]) {
            let packet_end = match size {
                Some(size) => at.checked_add(size)?,
                None => end,
            };
            if packet_end > end || packet_end <= at {
                return None;
            }
            let show = match self {
                Self::Vp8 => {
                    (packet_end - at >= 3).then_some(())?;
                    head.byte(at, packet_end).map(|tag| tag & 0x10 != 0)
                }
                Self::Vp9 => vp9(head, at, packet_end),
                Self::Av1(reduced) => av1(head, at, packet_end, reduced),
            }?;
            if shown.is_some_and(|previous| previous != show) {
                return None;
            }
            shown = Some(show);
            at = packet_end;
        }
        shown
    }
}

struct Head<'a, 'source> {
    reader: &'a mut Reader<'source>,
    reads: usize,
    bytes: u64,
}

impl Head<'_, '_> {
    fn read(&mut self, at: u64, len: u64, end: u64) -> Option<Vec<u8>> {
        self.reads = self.reads.checked_sub(1)?;
        self.bytes = self.bytes.checked_sub(len)?;
        self.reader.read_frame_head(at, len, end).ok()
    }

    fn byte(&mut self, at: u64, end: u64) -> Option<u8> {
        self.read(at, 1, end)?.first().copied()
    }
}

fn vp9_frame(header: u8) -> Option<bool> {
    if header >> 6 != 2 {
        return None;
    }
    let profile = (header >> 4) & 3;
    if profile == 3 {
        // This profile has an extra reserved zero before the display flags.
        (header & 0x08 == 0).then_some(header & 0x05 != 0)
    } else {
        Some(header & 0x0a != 0)
    }
}

fn vp9(head: &mut Head<'_, '_>, start: u64, end: u64) -> Option<bool> {
    if vp9_frame(head.byte(start, end)?)? {
        return Some(true);
    }
    // A superframe has a duplicated marker and up to eight four-byte sizes.
    let len = (end - start).min(34);
    let suffix = head.read(end - len, len, end)?;
    let (&marker, before) = suffix.split_last()?;
    if marker & 0xe0 != 0xc0 {
        return Some(false);
    }
    let width = usize::from((marker >> 3) & 3) + 1;
    let frames = usize::from(marker & 7) + 1;
    let Some((_, index)) = before
        .len()
        .checked_sub(width * frames + 1)
        .and_then(|start| before.get(start..))
        .and_then(<[u8]>::split_first)
        .filter(|(first, _)| **first == marker)
    else {
        return Some(false);
    };
    let sizes = index.chunks_exact(width).map(|bytes| {
        bytes
            .iter()
            .rev()
            .fold(0u64, |size, &byte| (size << 8) | u64::from(byte))
    });
    let data_end = end - (index.len() as u64 + 2);
    if sizes.clone().any(|size| size == 0) || sizes.clone().sum::<u64>() != data_end - start {
        return None;
    }
    let mut at = start;
    for (frame, size) in sizes.enumerate() {
        if frame > 0 && vp9_frame(head.byte(at, at + size)?)? {
            return Some(true);
        }
        at += size;
    }
    Some(false)
}

struct Obu {
    kind: u8,
    head: usize,
    size: u64,
}

impl Obu {
    fn read(bytes: &[u8], available: u64) -> Option<Self> {
        let header = *bytes.first()?;
        if header & 0x81 != 0 {
            return None;
        }
        let mut head = 1 + usize::from(header & 4 != 0);
        let size = if header & 2 != 0 {
            let mut length = 0u64;
            let mut ended = false;
            for (i, &byte) in bytes.get(head..)?.iter().take(8).enumerate() {
                length |= u64::from(byte & 127) << (i * 7);
                head += 1;
                if byte & 128 == 0 {
                    ended = true;
                    break;
                }
            }
            ended.then_some(length)?
        } else {
            available.checked_sub(head as u64)?
        };
        if size > available.checked_sub(head as u64)? {
            return None;
        }
        Some(Self {
            kind: (header >> 3) & 15,
            head,
            size,
        })
    }
}

fn av1_configuration(private: &[u8]) -> Option<bool> {
    let [0x81, _, _, _, config @ ..] = private else {
        return None;
    };
    let mut obus = config;
    for _ in 0..MAX_HEAD_READS {
        let obu = Obu::read(obus, obus.len() as u64)?;
        let end = obu.head.checked_add(usize::try_from(obu.size).ok()?)?;
        if obu.kind == 1 {
            return obus.get(obu.head..end)?.first().map(|&byte| byte & 8 != 0);
        }
        obus = obus.get(end..)?;
    }
    None
}

fn av1(head: &mut Head<'_, '_>, mut at: u64, end: u64, reduced: &mut Option<bool>) -> Option<bool> {
    let mut unresolved = false;
    while at < end {
        // OBU byte, extension byte, up to eight LEB128 bytes and one
        // payload byte. Everything after that byte is skipped by size.
        let bytes = head.read(at, (end - at).min(11), end)?;
        let obu = Obu::read(&bytes, end - at)?;
        match obu.kind {
            1 => {
                let first = obu_payload_byte(&obu, &bytes)?;
                *reduced = Some(first & 8 != 0);
            }
            3 | 6 => {
                let first = obu_payload_byte(&obu, &bytes)?;
                match *reduced {
                    // A reduced still-picture header elides both flags.
                    Some(true) => return Some(true),
                    Some(false) if first & 0x90 != 0 => return Some(true),
                    Some(false) => {}
                    None => unresolved = true,
                }
            }
            _ => {}
        }
        at += obu.head as u64 + obu.size;
    }
    (!unresolved).then_some(false)
}

fn obu_payload_byte(obu: &Obu, bytes: &[u8]) -> Option<u8> {
    (obu.size > 0).then_some(())?;
    bytes.get(obu.head).copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_info::Source;
    use std::io::Cursor;

    fn inspect(codec: &mut VideoCodec, packet: &'static [u8]) -> Option<bool> {
        let mut source = Source::new(Cursor::new(packet)).unwrap();
        codec.shows(&mut Reader::new(&mut source), 0, packet.len() as u64, &[])
    }

    #[test]
    fn vp9_tests_both_display_flags_and_reads_the_superframe_index() {
        let mut codec = VideoCodec::Vp9;
        for (head, shown) in [
            (0x80, false),
            (0x82, true),
            (0x88, true),
            (0xb1, true),
            (0xb4, true),
        ] {
            assert_eq!(vp9_frame(head), Some(shown));
        }
        // Two two-byte frames and their one-byte sizes.
        assert_eq!(
            inspect(&mut codec, &[0x80, 0, 0x88, 0, 0xc1, 2, 2, 0xc1]),
            Some(true)
        );
        assert_eq!(
            inspect(&mut codec, &[0x80, 0, 0x80, 0, 0xc1, 2, 2, 0xc1]),
            Some(false)
        );
        assert_eq!(
            inspect(&mut codec, &[0x80, 0, 0x88, 0, 0xc1, 3, 2, 0xc1]),
            None
        );
        assert_eq!(inspect(&mut codec, &[0x80, 0, 0xc1]), Some(false));
    }

    #[test]
    fn av1_uses_frame_and_show_existing_headers_with_the_active_sequence() {
        let mut codec = VideoCodec::Av1(None);
        assert_eq!(inspect(&mut codec, &[0x1a, 1, 0x10]), None);
        // A sequence header and a temporal delimiter followed by a hidden frame.
        assert_eq!(
            inspect(&mut codec, &[0x0a, 1, 0, 0x12, 0, 0x32, 1, 0]),
            Some(false)
        );
        assert_eq!(inspect(&mut codec, &[0x1a, 1, 0x10]), Some(true));
        assert_eq!(inspect(&mut codec, &[0x32, 1, 0x80]), Some(true));
        assert_eq!(inspect(&mut codec, &[0x12, 0, 0x7a, 1, 0]), Some(false));
        let mut still = VideoCodec::new("V_AV1", &[0x81, 0, 0, 0, 0x0a, 1, 0x18]).unwrap();
        assert_eq!(inspect(&mut still, &[0x32, 1, 0]), Some(true));
    }

    #[test]
    fn av1_omits_a_result_when_the_temporal_unit_exceeds_the_probe_budget() {
        let mut codec = VideoCodec::Av1(Some(false));
        assert_eq!(
            inspect(
                &mut codec,
                &[
                    0x12, 0, 0x12, 0, 0x12, 0, 0x12, 0, 0x12, 0, 0x12, 0, 0x12, 0, 0x12, 0, 0x12,
                    0, 0x32, 1, 0x10,
                ],
            ),
            None
        );
    }
}
