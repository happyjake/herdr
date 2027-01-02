//! TOML files as one tree.

use serde_json::Number;
use toml_edit::{ImDocument, Item, Table, Value as Toml};

use super::tree::{self, Encoding, Node};
use super::{Malformed, Source};
use crate::api::schema::FormatInfo;

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let text = tree::text(source)?;
    let text = tree::without_bom(&text);
    let document = ImDocument::parse(text).map_err(|error| {
        let message = error.message();
        if message == "recursion limit exceeded" || message.ends_with("\nrecursion limit exceeded")
        {
            return source.too_large();
        }
        let reason = if message
            .strip_prefix("invalid table header\n")
            .is_some_and(|detail| detail.starts_with("duplicate key "))
        {
            "this table is already defined"
        } else if message.starts_with("duplicate key ") {
            "this key is already defined"
        } else if message.starts_with("dotted key") {
            "a dotted key can only extend a table"
        } else if message == "value is out of range" {
            "the number is out of range"
        } else if message.starts_with("invalid table header") {
            "expected a complete table header"
        } else if message.starts_with("expected `=`") {
            "expected an equals sign after the key"
        } else {
            "expected valid TOML syntax"
        };
        match error.span() {
            Some(span) => tree::location(text, span.start, reason),
            None => Malformed,
        }
    })?;
    let (_, node) = table(document.as_table(), text, source.tree_encoding);
    tree::info(source, "TOML".into(), node, None)
}

/// A table key takes its first place even when the parser later replaces the
/// implicit table's key with the one from an explicit header.
fn table(table: &Table, text: &str, encoding: Encoding) -> (usize, Node) {
    let mut entries: Vec<_> = table
        .iter()
        .map(|(key, item)| {
            let at = table
                .key(key)
                .and_then(toml_edit::Key::span)
                .map_or(usize::MAX, |span| span.start);
            let (at, node) = match item {
                Item::Table(child) => {
                    let (first_child, node) = self::table(child, text, encoding);
                    (at.min(first_child), node)
                }
                Item::ArrayOfTables(tables) => (
                    at,
                    Node::Array(
                        tables
                            .iter()
                            .map(|child| self::table(child, text, encoding).1)
                            .collect(),
                    ),
                ),
                Item::Value(entry) => (at, value(entry, text, encoding)),
                Item::None => (at, Node::default()),
            };
            (at, (key.to_owned(), node))
        })
        .collect();
    if encoding != Encoding::Legacy {
        entries.sort_by_key(|(at, _)| *at);
    }
    let first = entries.first().map_or(usize::MAX, |(at, _)| *at);
    (
        first,
        Node::Object(entries.into_iter().map(|(_, pair)| pair).collect()),
    )
}

fn value(toml: &Toml, text: &str, encoding: Encoding) -> Node {
    let spelling = || {
        toml.span()
            .and_then(|span| text.get(span))
            .unwrap_or_default()
    };
    match toml {
        Toml::InlineTable(entries) => Node::Object(
            entries
                .iter()
                .map(|(key, entry)| (key.to_owned(), value(entry, text, encoding)))
                .collect(),
        ),
        Toml::Array(items) => Node::Array(
            items
                .iter()
                .map(|item| value(item, text, encoding))
                .collect(),
        ),
        Toml::String(text) => Node::string(text.value().clone()),
        Toml::Boolean(value) => Node::Scalar((*value.value()).into()),
        Toml::Datetime(date) => Node::string(date.value().to_string()),
        Toml::Integer(number) => encoding.integer((*number.value()).into(), spelling()),
        Toml::Float(value) => {
            let value = *value.value();
            Number::from_f64(value).map_or_else(
                || Node::string(value.to_string().to_ascii_lowercase()),
                |number| encoding.number(number, spelling()),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_integers_use_decimal_without_toml_separators() {
        let input = br"
values = [
    +9_007_199_254_740_993,
    -9_007_199_254_740_993,
    0x20_0000_0000_0001,
    0o40_0000_0000_0000_0001,
    0b10_0000_0000_0000_0000_0000_0000_0000_0000_0000_0000_0000_0000_0001,
    9223372036854775807,
]";
        tree::tests::assert_tree_encodings(
            read,
            input,
            r#"{"values":[9007199254740993,-9007199254740993,9007199254740993,9007199254740993,9007199254740993,9223372036854775807]}"#,
            r#"{"values":["9007199254740993","-9007199254740993","9007199254740993","9007199254740993","9007199254740993","9223372036854775807"]}"#,
        );
    }
}
