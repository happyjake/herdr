//! The elements that certificates and signed messages are made of.

use super::display;

/// One BER element. Signatures come in both the definite and the indefinite
/// form of BER, which DER parsers refuse.
#[derive(Clone, Copy)]
pub(super) struct Element<'a> {
    pub(super) tag: u8,
    pub(super) body: &'a [u8],
    /// The element with its tag and its length.
    pub(super) whole: &'a [u8],
}

impl<'a> Element<'a> {
    const MAX_DEPTH: usize = 32;
    /// A real message has a handful: its certificates, a name's parts.
    const MAX_CHILDREN: usize = 1024;

    pub(super) fn first(bytes: &'a [u8]) -> Option<Self> {
        Some(Self::next(bytes, Self::MAX_DEPTH)?.0)
    }

    fn next(bytes: &'a [u8], depth: usize) -> Option<(Self, &'a [u8])> {
        let [tag, length, rest @ ..] = bytes else {
            return None;
        };
        // No element here needs a tag number past 30.
        if tag & 0x1f == 0x1f {
            return None;
        }
        let (body, rest) = match length {
            0..=0x7f => rest.split_at_checked(usize::from(*length))?,
            0x80 => {
                let depth = depth.checked_sub(1)?;
                let mut left = rest;
                while !left.starts_with(&[0, 0]) {
                    left = Self::next(left, depth)?.1;
                }
                (&rest[..rest.len() - left.len()], &left[2..])
            }
            _ => {
                let (length, rest) = rest.split_at_checked(usize::from(length & 0x7f))?;
                let length = length.iter().try_fold(0_usize, |length, &byte| {
                    Some(length.checked_mul(256)? + usize::from(byte))
                })?;
                rest.split_at_checked(length)?
            }
        };
        let element = Self {
            tag: *tag,
            body,
            whole: &bytes[..bytes.len() - rest.len()],
        };
        Some((element, rest))
    }

    /// The elements in this one, however many. `None` stands for one that does
    /// not read, and is the last.
    pub(super) fn each(self) -> impl Iterator<Item = Option<Self>> {
        let mut rest = self.body;
        std::iter::from_fn(move || {
            if rest.is_empty() {
                return None;
            }
            let next = Self::next(rest, Self::MAX_DEPTH);
            rest = next.map_or(&[], |(_, after)| after);
            Some(next.map(|(child, _)| child))
        })
    }

    pub(super) fn children(self) -> Option<Vec<Self>> {
        let children: Vec<_> = self
            .each()
            .take(Self::MAX_CHILDREN + 1)
            .collect::<Option<_>>()?;
        (children.len() <= Self::MAX_CHILDREN).then_some(children)
    }

    /// A string by its kind. Where it ends inside a character or holds none,
    /// it shows a replacement mark.
    pub(super) fn text(self) -> String {
        const TELETEX_STRING: u8 = 0x14;
        const UNIVERSAL_STRING: u8 = 0x1c;
        const BMP_STRING: u8 = 0x1e;
        const MARK: char = char::REPLACEMENT_CHARACTER;

        let (mut text, whole): (String, bool) = match self.tag {
            // Latin-1 is what issuers wrote in it and what other tools show.
            TELETEX_STRING => (self.body.iter().copied().map(char::from).collect(), true),
            UNIVERSAL_STRING => {
                let units = self.body.chunks_exact(4);
                let whole = units.remainder().is_empty();
                let read = |unit: &[u8]| {
                    let code = unit
                        .iter()
                        .fold(0, |code, &byte| code << 8 | u32::from(byte));
                    char::from_u32(code).unwrap_or(MARK)
                };
                (units.map(read).collect(), whole)
            }
            BMP_STRING => {
                let units = self.body.chunks_exact(2);
                let whole = units.remainder().is_empty();
                let units = units.map(|unit| u16::from_be_bytes([unit[0], unit[1]]));
                let text = char::decode_utf16(units).map(|ch| ch.unwrap_or(MARK));
                (text.collect(), whole)
            }
            _ => return display(self.body),
        };
        if !whole {
            text.push(MARK);
        }
        display(text.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_element_has_a_bounded_number_of_children() {
        let count = |count: usize| {
            let mut bytes = vec![0x30, 0x82];
            bytes.extend((count as u16 * 2).to_be_bytes());
            bytes.extend([5, 0].repeat(count));
            let element = Element::first(&bytes)?;
            assert_eq!(element.whole, bytes);
            assert_eq!(element.each().filter(Option::is_some).count(), count);
            Some(element.children()?.len())
        };
        assert_eq!(count(1024), Some(1024));
        assert_eq!(count(1025), None);
    }

    #[test]
    fn a_string_is_read_by_its_kind() {
        let text = |tag: u8, body: &[u8]| {
            let mut bytes = vec![tag, body.len() as u8];
            bytes.extend(body);
            Element::first(&bytes).unwrap().text()
        };
        let wide = |text: &str| -> Vec<u8> {
            text.chars()
                .flat_map(|ch| u32::from(ch).to_be_bytes())
                .collect()
        };
        assert_eq!(text(0x0c, "Prüf".as_bytes()), "Prüf");
        assert_eq!(text(0x14, b"Pr\xfcf"), "Prüf");
        assert_eq!(text(0x1c, &wide("Prüf 𝄞")), "Prüf 𝄞");
        assert_eq!(text(0x1e, b"\0P\0r\0\xfc\xd8\x34\xdd\x1e"), "Prü𝄞");
        // No character, and an end inside one.
        assert_eq!(text(0x1c, &[0, 0, 0, 0x50, 0, 0x11, 0, 0]), "P\u{fffd}");
        assert_eq!(text(0x1c, &[0, 0, 0, 0x50, 0, 0]), "P\u{fffd}");
        assert_eq!(text(0x1e, b"\0P\0"), "P\u{fffd}");
    }

    #[test]
    fn a_child_that_does_not_read_ends_the_children() {
        let element = Element::first(&[0x30, 4, 5, 0, 5, 9]).unwrap();
        let read: Vec<_> = element.each().map(|child| child.is_some()).collect();
        assert_eq!(read, [true, false]);
        assert!(element.children().is_none());
    }
}
