//! The libraries an executable loads, as a row and the page it leads to.

use std::collections::HashSet;

use super::{display, Malformed, Source, MAX_INFO_BYTES};
use crate::api::schema::{FormatInfo, InfoPage, InfoPart, InfoRow};

/// The longest name read, as long as a path may be on the systems that load it.
const MAX_NAME_BYTES: u64 = 4096;

/// Names in the order they are first seen. Many entries may point at one long
/// name, so past what an info can hold they are only counted.
#[derive(Default)]
pub(super) struct Links {
    names: Vec<String>,
    seen: HashSet<String>,
    bytes: usize,
    uncounted: u64,
}

impl Links {
    pub(super) fn push(&mut self, name: String) {
        if self.bytes >= MAX_INFO_BYTES {
            self.uncounted += 1;
        } else if self.seen.insert(name.clone()) {
            self.bytes += name.len();
            self.names.push(name);
        }
    }

    pub(super) fn row(&self) -> InfoRow {
        match self.total() {
            0 => InfoRow::new("Links", "none"),
            1 => InfoRow::new("Links", "1 library").to("links"),
            count => InfoRow::new("Links", format!("{count} libraries")).to("links"),
        }
    }

    /// Add the page that [`Links::row`] leads to.
    pub(super) fn add_page(self, info: &mut FormatInfo) {
        let total = (self.uncounted > 0).then(|| self.total());
        if !self.names.is_empty() {
            info.pages.insert(
                "links".into(),
                InfoPage {
                    title: "Links".into(),
                    parts: vec![InfoPart::List {
                        title: None,
                        items: self.names,
                        total,
                    }],
                },
            );
        }
    }

    fn total(&self) -> u64 {
        self.names.len() as u64 + self.uncounted
    }
}

/// The text at `offset`, up to the zero byte that ends it.
pub(super) fn name(source: &mut Source, offset: u64) -> Result<String, Malformed> {
    let left = source.size.checked_sub(offset).ok_or(Malformed)?;
    let bytes = source.bytes(offset, left.min(MAX_NAME_BYTES))?;
    let end = bytes.iter().position(|&byte| byte == 0).ok_or(Malformed)?;
    Ok(display(&bytes[..end]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_past_what_an_info_holds_are_only_counted() {
        let mut links = Links::default();
        for index in 0..1000 {
            links.push(format!("{index:04}{}", "n".repeat(4000)));
        }
        assert_eq!(links.names.len(), 250);
        assert_eq!(links.row().value, "1000 libraries");
        let mut twice = Links::default();
        twice.push("a.dll".into());
        twice.push("a.dll".into());
        assert_eq!(twice.row().value, "1 library");
    }

    #[test]
    fn a_name_ends_inside_the_file() {
        let mut source = Source::new(std::io::Cursor::new(b"one\0two".to_vec())).unwrap();
        assert_eq!(name(&mut source, 0).as_deref(), Ok("one"));
        assert_eq!(name(&mut source, 4), Err(Malformed));
        assert_eq!(name(&mut source, 99), Err(Malformed));
    }
}
