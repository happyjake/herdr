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

    pub(super) fn text(self) -> String {
        const BMP_STRING: u8 = 0x1e;
        if self.tag == BMP_STRING {
            let units: Vec<u16> = self
                .body
                .chunks_exact(2)
                .map(|unit| u16::from_be_bytes([unit[0], unit[1]]))
                .collect();
            return display(String::from_utf16_lossy(&units).as_bytes());
        }
        display(self.body)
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
    fn a_child_that_does_not_read_ends_the_children() {
        let element = Element::first(&[0x30, 4, 5, 0, 5, 9]).unwrap();
        let read: Vec<_> = element.each().map(|child| child.is_some()).collect();
        assert_eq!(read, [true, false]);
        assert!(element.children().is_none());
    }
}
