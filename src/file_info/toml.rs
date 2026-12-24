//! TOML files as one tree.

use serde_json::{Number, Value};
use toml::Value as Toml;

use super::tree::{self, Room};
use super::{Malformed, Source};
use crate::api::schema::FormatInfo;

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let text = tree::text(source)?;
    let table = tree::without_bom(&text)
        .parse::<toml::Table>()
        .map_err(|error| {
            // The parser stops at a depth of its own, past the tree's.
            if error.message().contains("recursion limit") {
                source.too_large()
            } else {
                Malformed
            }
        })?;
    let mut room = Room::new();
    let value = room.cut(value(Toml::Table(table))).unwrap_or_default();
    tree::info(source, "TOML".into(), value, &room)
}

/// The parser bounds how deep this goes.
fn value(toml: Toml) -> Value {
    match toml {
        Toml::Table(entries) => entries
            .into_iter()
            .map(|(key, entry)| (key, value(entry)))
            .collect(),
        Toml::Array(items) => items.into_iter().map(value).collect(),
        Toml::String(text) => text.into(),
        Toml::Boolean(value) => value.into(),
        Toml::Datetime(date) => date.to_string().into(),
        Toml::Integer(value) => {
            tree::integer(value.into()).unwrap_or_else(|| value.to_string().into())
        }
        // One that is not finite is spelled as TOML does: `inf`, `-inf`, `nan`.
        Toml::Float(value) => Number::from_f64(value).map_or_else(
            || value.to_string().to_ascii_lowercase().into(),
            Value::Number,
        ),
    }
}
