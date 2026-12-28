//! What a format reader found in a file, in one vocabulary for every format.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileInfoParams {
    pub pane_id: String,
    pub file_id: String,
    pub version: String,
    /// Return a tree as JSON text in file order.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tree_text: bool,
}

/// A known location in a file that the format reader could not read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FileInfoDiagnostic {
    /// One-based line number.
    #[schemars(range(min = 1))]
    pub line: usize,
    /// One-based character column, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "usize", range(min = 1))]
    pub column: Option<usize>,
    /// A plain-English reason supplied by the reader, without source text.
    #[schemars(length(max = 160))]
    pub reason: String,
}

/// The info of one file. Clients draw the parts and need not know the format.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FormatInfo {
    /// The format's short name. Clients treat it as an opaque word.
    pub format: String,
    pub title: String,
    pub parts: Vec<InfoPart>,
    /// Further pages, by the key a row's `to` names.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pages: BTreeMap<String, InfoPage>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InfoPage {
    pub title: String,
    pub parts: Vec<InfoPart>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InfoPart {
    Rows {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        rows: Vec<InfoRow>,
    },
    List {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        items: Vec<String>,
        /// How many items there are, when the list was cut.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total: Option<u64>,
        /// Items were left out, and how many is not known.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cut: bool,
    },
    Tree {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(flatten)]
        contents: TreeContents,
        /// The reader stopped early.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cut: bool,
    },
    Table {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        columns: Vec<String>,
        rows: Vec<Vec<Option<InfoCell>>>,
        /// How many rows there are, when the table was cut.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total: Option<u64>,
        /// Rows were left out, and how many is not known.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cut: bool,
    },
    Picture {
        media_type: String,
        b64: String,
        px: [u32; 2],
        alt: String,
    },
    /// A future part received by a client.
    #[serde(other, skip_serializing)]
    #[schemars(skip)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
#[schemars(transform = exclusive_tree_contents)]
pub enum TreeContents {
    /// One JSON document in file order, nested at most 64 deep.
    Text { text: String },
    /// Any JSON, nested at most 64 deep.
    Value { value: serde_json::Value },
}

fn exclusive_tree_contents(schema: &mut schemars::Schema) {
    // Serde tries the two forms in order. The wire sends exactly one of them.
    if let Some(variants) = schema.remove("anyOf") {
        schema.insert("oneOf".into(), variants);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InfoRow {
    pub label: String,
    pub value: String,
    /// The key of the page this row leads to, or `@entries` for the archive's contents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Draw the value in the fixed-width face.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mono: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum InfoCell {
    Text(String),
    Number(serde_json::Number),
}

impl InfoRow {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            to: None,
            mono: false,
        }
    }

    pub fn to(mut self, page: &str) -> Self {
        self.to = Some(page.into());
        self
    }

    pub fn mono(mut self) -> Self {
        self.mono = true;
        self
    }
}
