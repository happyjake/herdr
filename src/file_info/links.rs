//! The libraries an executable loads, as a row and the page it leads to.

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};

use super::Names;
use crate::api::schema::{FormatInfo, InfoPage, InfoRow};

/// Each library once, in the order they are first named.
#[derive(Default)]
pub(super) struct Links {
    pub(super) names: Names,
    /// A hash of each, which stays small where the names would not.
    seen: HashSet<u64>,
}

impl Links {
    pub(super) fn add(&mut self, name: &[u8]) {
        let mut hasher = DefaultHasher::new();
        name.hash(&mut hasher);
        if self.seen.insert(hasher.finish()) {
            self.names.push(name);
        }
    }

    pub(super) fn row(&self) -> InfoRow {
        match self.names.total {
            0 => InfoRow::new("Links", "none"),
            1 => InfoRow::new("Links", "1 library").to("links"),
            count => InfoRow::new("Links", format!("{count} libraries")).to("links"),
        }
    }

    /// Add the page that [`Links::row`] leads to.
    pub(super) fn add_page(self, info: &mut FormatInfo) {
        if self.names.total > 0 {
            info.pages.insert(
                "links".into(),
                InfoPage {
                    title: "Links".into(),
                    parts: vec![self.names.into_list(None)],
                },
            );
        }
    }
}
