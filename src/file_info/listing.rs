//! An archive's contents, told as folders.
//!
//! [`CONTAINERS`] is the registry. A container only hands over its entries in
//! their order, each with the path and facts the archive gives. [`Tree`] makes
//! the folders, the search and the bounds from them, the same for every
//! container. Like the format readers, this runs only in the helper process.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::Source;
use crate::api::named_files::archive::{
    self, exact, exact_time, tar, zip, Entry, Parsed, Sink, Stop,
};

/// The most entries one answer holds.
pub(crate) const MAX_ENTRIES: usize = 500;
/// The longest path an entry may have, as text.
pub(crate) const MAX_PATH_BYTES: usize = 4096;
/// How many folders deep an entry may sit.
const MAX_FOLDERS: usize = 128;
/// How much of a zip is read for its index.
const INDEX_BYTES: u64 = 64 * 1024 * 1024;
/// How much memory the paths of an archive may take, counted roughly.
const TREE_BYTES: usize = 64 * 1024 * 1024;
/// What an entry takes beside its path.
const NODE_BYTES: usize = 128;

pub(crate) struct Container {
    /// The word clients see.
    pub(crate) name: &'static str,
    /// Hand every entry to the tree, or say why the archive does not read.
    /// `Ok(true)` is a walk that ended early.
    walk: fn(Source, &mut Tree) -> Parsed<bool>,
}

/// Every container this server lists.
const CONTAINERS: &[Container] = &[
    Container {
        name: "zip",
        walk: |file, tree| zip::walk(within(file, INDEX_BYTES), tree),
    },
    // Without an index the time limit is the only bound.
    Container {
        name: "tar",
        walk: |file, tree| tar::walk(within(file, u64::MAX), tree),
    },
    Container {
        name: "tar.gz",
        walk: |file, tree| {
            let file = within(file, u64::MAX);
            tar::walk(tar::Inflated::gzip(file, u64::MAX), tree)
        },
    },
];

fn within(file: Source, limit: u64) -> archive::Source<'static, Box<dyn super::ReadSeek>> {
    archive::Source::new(file.inner, file.size, limit)
}

pub(crate) fn container(name: &str) -> Option<&'static Container> {
    CONTAINERS.iter().find(|container| container.name == name)
}

/// What to list of an archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Question {
    /// The folder at this path, empty for the top.
    Folder(String),
    /// Every entry whose own name holds this text.
    Search(String),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Listing {
    /// How many entries the archive's index gives.
    pub(crate) total: Option<u64>,
    /// Folders first, then files, each by name in byte order.
    pub(crate) entries: Vec<Listed>,
    pub(crate) more: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Listed {
    /// The whole path inside the archive, not yet cleaned for display.
    pub(crate) path: String,
    /// How many entries a folder holds itself. Absent for a file.
    pub(crate) children: Option<u64>,
    #[serde(flatten)]
    pub(crate) facts: Facts,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Facts {
    pub(crate) size: Option<u64>,
    pub(crate) packed: Option<u64>,
    pub(crate) modified_ms: Option<i64>,
}

impl Container {
    pub(super) fn list(&self, file: Source, question: &Question) -> Parsed<Listing> {
        let mut tree = Tree::new(TREE_BYTES);
        if (self.walk)(file, &mut tree)? {
            // A part of the list is never given as if it were the whole.
            return Err(Stop::Invalid);
        }
        Ok(tree.answer(question))
    }
}

/// An entry's folder and its own name.
pub(crate) fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// Every path of an archive, the folders it never listed included.
struct Tree {
    nodes: HashMap<String, Node>,
    total: Option<u64>,
    room: usize,
}

#[derive(Default)]
struct Node {
    dir: bool,
    children: u64,
    facts: Facts,
}

impl Node {
    /// A path that holds others is a folder, whatever its own entry says.
    fn is_folder(&self) -> bool {
        self.dir || self.children != 0
    }
}

impl Sink for Tree {
    // One more than fits, so that a longer name shows.
    const NAME_BYTES: usize = MAX_PATH_BYTES + 1;

    fn total(&mut self, count: u64) {
        self.total = Some(count);
    }

    fn push(&mut self, entry: Entry<'_>) -> Parsed<bool> {
        let name = if entry.backslashes {
            entry.name.replace('\\', "/")
        } else {
            entry.name.to_owned()
        };
        if name.len() > MAX_PATH_BYTES {
            return Err(Stop::Limit);
        }
        let path = resolve(&name)?;
        if path.is_empty() {
            // The archive's own top folder.
            return Ok(true);
        }
        self.add_parents(&path)?;
        let node = self.nodes.entry(path).or_default();
        node.dir = entry.dir || name.ends_with('/');
        node.facts = Facts {
            size: exact(entry.size),
            packed: entry.packed.and_then(exact),
            modified_ms: entry.modified_ms.and_then(exact_time),
        };
        Ok(true)
    }
}

/// The path as text, with `.` and `..` followed and never above the top.
fn resolve(name: &str) -> Parsed<String> {
    let mut parts = Vec::new();
    for part in name.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    if parts.len() > MAX_FOLDERS + 1 {
        return Err(Stop::Limit);
    }
    Ok(parts.join("/"))
}

impl Tree {
    fn new(room: usize) -> Self {
        Self {
            nodes: HashMap::new(),
            total: None,
            room,
        }
    }

    /// Count a new path in its folder, and make the folders it needs.
    fn add_parents(&mut self, path: &str) -> Parsed<()> {
        let mut path = path;
        let mut new = !self.nodes.contains_key(path);
        while new {
            self.room = self
                .room
                .checked_sub(path.len() + NODE_BYTES)
                .ok_or(Stop::Limit)?;
            let (folder, _) = split(path);
            if folder.is_empty() {
                break;
            }
            new = !self.nodes.contains_key(folder);
            self.nodes.entry(folder.to_owned()).or_default().children += 1;
            path = folder;
        }
        Ok(())
    }

    fn answer(self, question: &Question) -> Listing {
        let mut found: Vec<_> = match question {
            Question::Folder(folder) => self
                .nodes
                .iter()
                .filter(|(path, _)| split(path).0 == folder)
                .collect(),
            Question::Search(query) => {
                let exact = query.chars().any(char::is_uppercase);
                self.nodes
                    .iter()
                    .filter(|(path, _)| {
                        let name = split(path).1;
                        if exact {
                            name.contains(query)
                        } else {
                            name.to_lowercase().contains(query)
                        }
                    })
                    .collect()
            }
        };
        fn order<'a>((path, node): (&'a String, &Node)) -> (bool, &'a str, &'a str) {
            let (folder, name) = split(path);
            (!node.is_folder(), name, folder)
        }
        found.sort_unstable_by(|&a, &b| order(a).cmp(&order(b)));
        let more = found.len() > MAX_ENTRIES;
        found.truncate(MAX_ENTRIES);
        Listing {
            total: match question {
                Question::Folder(_) => self.total,
                Question::Search(_) => None,
            },
            entries: found
                .into_iter()
                .map(|(path, node)| Listed {
                    path: path.clone(),
                    children: node.is_folder().then_some(node.children),
                    facts: if node.is_folder() {
                        Facts::default()
                    } else {
                        node.facts.clone()
                    },
                })
                .collect(),
            more,
        }
    }
}
