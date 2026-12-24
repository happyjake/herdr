//! The folders and entries of an archive, a folder or a search at a time.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileEntriesParams {
    pub pane_id: String,
    pub file_id: String,
    pub version: String,
    /// The id of the folder to list. Absent lists the archive's top folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Search the whole archive for entries whose own name holds this text.
    /// `dir` is ignored beside it, and an empty query is no query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
}

/// One file or folder inside an archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileEntry {
    /// Absent when the entry can neither be listed nor opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The entry's own name, cleaned for display.
    pub name: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dir: bool,
    /// How many files and folders a folder holds itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    /// The folders above a search match, joined by `/` and empty at the top.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// A file's size in bytes once inflated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// A file's size in bytes inside the archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_ms: Option<i64>,
    /// The server hands over nothing of an entry with this path.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secret: bool,
}

/// The file inside a single compressed one, which a client opens in its place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PaneFileSingle {
    /// Opens the file inside, like the id of an archive's entry.
    pub id: String,
    /// The compressed file's name less its ending.
    pub name: String,
    /// Its size in bytes once inflated, when the format tells it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// How a client reads an archive's contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneFileListing {
    /// List with `pane.file.entries`. Entries open.
    Open,
    /// List with `pane.file.entries`. Entries do not open.
    Names,
    /// A future word received by a client.
    #[serde(other, skip_serializing)]
    Unknown,
}

impl schemars::JsonSchema for PaneFileListing {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "PaneFileListing".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "description": "How a client reads an archive's contents. It lists them with `pane.file.entries`. With `open` entries open, and with `names` they do not. Clients accept future words.",
            "examples": ["open", "names"]
        })
    }
}
