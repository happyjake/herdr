//! An archive's contents, told as folders.
//!
//! [`CONTAINERS`] is the registry. A container only hands over its entries in
//! their order, each with the path and facts the archive gives. [`Tree`] makes
//! the folders, the search and the bounds from them, the same for every
//! container. Like the format readers, this runs only in the helper process.

pub(crate) mod deb;
mod fields;
pub(crate) mod packed;
pub(crate) mod pkg;
pub(crate) mod rar;
pub(crate) mod seven;

use std::borrow::Cow;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization as _;

use super::{dmg, Source};
use crate::api::named_files::archive::{
    self, exact, exact_time, tar, zip, Entry, Parsed, Sink, Stop,
};

/// The most entries one answer holds.
pub(crate) const MAX_ENTRIES: usize = 500;
/// The longest path an entry may have, as text.
pub(crate) const MAX_PATH_BYTES: usize = 4096;
/// How much of an entry's name a path is made from. One more than fits, so that
/// a longer name shows.
pub(super) const NAME_BYTES: usize = MAX_PATH_BYTES + 1;
/// How many folders deep an entry may sit.
pub(crate) const MAX_FOLDERS: usize = 128;
/// How much of a zip is read for its index.
pub(super) const INDEX_BYTES: u64 = 64 * 1024 * 1024;
/// How much memory the paths of an archive may take, counted roughly.
const TREE_BYTES: usize = 64 * 1024 * 1024;
/// What an entry takes beside its path.
const NODE_BYTES: usize = 128;

pub(crate) struct Container {
    /// The word clients see.
    pub(crate) name: &'static str,
    /// Hand every entry to the tree, or say why the archive does not read.
    /// `Ok(true)` and [`Stop::Eof`] are a walk that ended early: what it gave
    /// until then is listed as cut.
    walk: fn(Source, &mut Tree) -> Parsed<bool>,
}

/// Every container this server lists.
pub(super) const CONTAINERS: &[Container] = &[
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
            tar::walk(tar::Inflated::gzip(file, u64::MAX)?, tree)
        },
    },
    Container {
        name: "tar.zst",
        walk: |file, tree| packed::walk_tar(".zst", within(file, u64::MAX), tree),
    },
    Container {
        name: "tar.xz",
        walk: |file, tree| packed::walk_tar(".xz", within(file, u64::MAX), tree),
    },
    Container {
        name: "tar.bz2",
        walk: |file, tree| packed::walk_tar(".bz2", within(file, u64::MAX), tree),
    },
    // From here on the names are listed and no entry opens.
    Container {
        name: "7z",
        walk: |file, tree| seven::walk(within(file, u64::MAX), tree),
    },
    Container {
        name: "rar",
        walk: |file, tree| rar::walk(within(file, u64::MAX), tree),
    },
    Container {
        name: "pkg",
        walk: |file, tree| pkg::walk(within(file, u64::MAX), tree),
    },
    Container {
        name: "deb",
        walk: |file, tree| deb::walk(within(file, u64::MAX), tree),
    },
    // Reads within the budget of a whole run.
    Container {
        name: "dmg",
        walk: |file, tree| dmg::walk(file, tree),
    },
];

pub(super) type File = archive::Source<'static, Box<dyn super::ReadSeek>>;

pub(super) fn within(file: Source, limit: u64) -> File {
    archive::Source::new(file.inner, file.size, limit)
}

pub(crate) fn container(name: &str) -> Option<&'static Container> {
    CONTAINERS.iter().find(|container| container.name == name)
}

/// What to list of an archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Question {
    /// The folder at this path as [`EntryPath::bytes`] gives it, empty for
    /// the top.
    Folder(Vec<u8>),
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
    /// The archive ended before its own end, or cannot be read to it. All of
    /// this answer is made from the entries before that point.
    pub(crate) cut: bool,
    /// The file is named as a packed tar and holds a single file. Nothing is
    /// listed then, and [`single`] makes the answer.
    pub(crate) single: bool,
}

/// Where an entry is in its archive, with `.` and `..` followed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct EntryPath {
    /// The path as text, not yet cleaned for display.
    pub(crate) text: String,
    /// The path's bytes in the archive, when the text does not hold them.
    pub(crate) stored: Option<Vec<u8>>,
    /// The text before a `..` in it was followed.
    pub(crate) spelling: Option<String>,
}

impl EntryPath {
    /// What tells this entry from every other. Two entries can have one text.
    pub(crate) fn bytes(&self) -> &[u8] {
        self.stored.as_deref().unwrap_or(self.text.as_bytes())
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Listed {
    pub(crate) path: EntryPath,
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
        let cut = match (self.walk)(file, &mut tree) {
            Ok(cut) => cut,
            Err(Stop::Eof) => true,
            Err(stop) => return Err(stop),
        };
        if cut && !tree.read {
            return Err(Stop::Invalid);
        }
        Ok(tree.answer(question, cut))
    }
}

/// The listing of a single packed file: the file inside, by its name.
pub(crate) fn single(name: &str, facts: &Facts, question: &Question) -> Parsed<Listing> {
    let mut tree = Tree::new(TREE_BYTES);
    tree.push(Entry {
        name,
        stored: name.as_bytes(),
        backslashes: false,
        dir: false,
        // No number JSON readers keep whole, so none is shown.
        size: facts.size.unwrap_or(u64::MAX),
        packed: facts.packed,
        modified_ms: facts.modified_ms.map(i128::from),
    })?;
    Ok(tree.answer(question, false))
}

/// An entry's folder and its own name, as text.
pub(crate) fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// The folder in a path of stored bytes.
fn folder(path: &[u8]) -> &[u8] {
    let slash = path.iter().rposition(|&byte| byte == b'/');
    &path[..slash.unwrap_or(0)]
}

/// Every path of an archive by its stored bytes, the folders it never listed
/// included.
struct Tree {
    nodes: HashMap<Vec<u8>, Node>,
    /// Whether the archive gave any entry, its own top folder included.
    read: bool,
    /// The file turned out to be a single one, see [`Listing::single`].
    single: bool,
    total: Option<u64>,
    room: usize,
}

#[derive(Default)]
struct Node {
    dir: bool,
    children: u64,
    facts: Facts,
    /// The path as text, when the bytes are not that text.
    text: Option<Box<str>>,
    /// The path as the archive spells it, when it has a `..`.
    spelling: Option<Box<str>>,
}

impl Node {
    fn text<'a>(&'a self, path: &'a [u8]) -> &'a str {
        self.text
            .as_deref()
            .or_else(|| std::str::from_utf8(path).ok())
            .unwrap_or_default()
    }

    /// A path that holds others is a folder, whatever its own entry says.
    fn is_folder(&self) -> bool {
        self.dir || self.children != 0
    }
}

impl Sink for Tree {
    const NAME_BYTES: usize = NAME_BYTES;

    fn total(&mut self, count: u64) {
        self.total = Some(count);
    }

    fn push(&mut self, entry: Entry<'_>) -> Parsed<bool> {
        let Resolved {
            path,
            text,
            spelling,
            dir,
        } = resolve_entry(&entry)?;
        self.read = true;
        if path.is_empty() {
            // The archive's own top folder.
            return Ok(true);
        }
        self.add_parents(&path, &text)?;
        self.spend(spelling.as_ref().map_or(0, String::len))?;
        let other = other_text(&path, &text);
        let node = self.nodes.entry(path).or_default();
        node.text = other;
        node.spelling = spelling.map(String::into_boxed_str);
        node.dir = dir;
        node.facts = Facts {
            size: exact(entry.size),
            packed: entry.packed.and_then(exact),
            modified_ms: entry.modified_ms.and_then(exact_time),
        };
        Ok(true)
    }
}

/// A folder of the tree that takes the entries of an archive inside the
/// archive.
struct Under<'a> {
    tree: &'a mut Tree,
    text: &'a str,
    stored: &'a [u8],
    /// Whether any entry came.
    pushed: bool,
}

impl<'a> Under<'a> {
    fn new(tree: &'a mut Tree, text: &'a str, stored: &'a [u8]) -> Self {
        Self {
            tree,
            text,
            stored,
            pushed: false,
        }
    }
}

impl Sink for Under<'_> {
    const NAME_BYTES: usize = Tree::NAME_BYTES;

    fn push(&mut self, entry: Entry<'_>) -> Parsed<bool> {
        self.pushed = true;
        self.tree.push(Entry {
            name: &[self.text, entry.name].join("/"),
            stored: &[self.stored, entry.stored].join(&b'/'),
            ..entry
        })
    }
}

struct Resolved {
    path: Vec<u8>,
    text: String,
    spelling: Option<String>,
    dir: bool,
}

/// Where a listing puts this entry, for a reader that takes it from the same
/// walk. Its name has to come with [`NAME_BYTES`] of it.
pub(super) fn entry_path(entry: &Entry<'_>) -> Parsed<EntryPath> {
    let Resolved {
        path,
        text,
        spelling,
        ..
    } = resolve_entry(entry)?;
    Ok(EntryPath {
        stored: (path != text.as_bytes()).then_some(path),
        text,
        spelling,
    })
}

fn resolve_entry(entry: &Entry<'_>) -> Parsed<Resolved> {
    let (mut name, mut stored) = (Cow::Borrowed(entry.name), Cow::Borrowed(entry.stored));
    if entry.backslashes {
        name = Cow::Owned(name.replace('\\', "/"));
        for byte in stored.to_mut() {
            if *byte == b'\\' {
                *byte = b'/';
            }
        }
    }
    if name.len().max(stored.len()) > MAX_PATH_BYTES {
        return Err(Stop::Limit);
    }
    Ok(Resolved {
        dir: entry.dir || name.ends_with('/'),
        ..resolve(&stored, &name)?
    })
}

/// The path with `.` and `..` followed, never above the top. The bytes and
/// their text divide at the same places.
fn resolve(stored: &[u8], text: &str) -> Parsed<Resolved> {
    let spelled: Vec<_> = stored
        .split(|&byte| byte == b'/')
        .zip(text.split('/'))
        .filter(|(_, part)| !matches!(*part, "" | "."))
        .collect();
    if spelled.len() > MAX_FOLDERS + 1 {
        return Err(Stop::Limit);
    }
    let mut parts = Vec::new();
    for &(stored, text) in &spelled {
        if text == ".." {
            parts.pop();
        } else {
            parts.push((stored, text));
        }
    }
    let join = |parts: &[(&[u8], &str)]| {
        let text: Vec<_> = parts.iter().map(|part| part.1).collect();
        text.join("/")
    };
    let stored: Vec<_> = parts.iter().map(|part| part.0).collect();
    Ok(Resolved {
        path: stored.join(&b'/'),
        text: join(&parts),
        spelling: (parts.len() != spelled.len()).then(|| join(&spelled)),
        dir: false,
    })
}

/// Text with each accent in its letter. Macs store many names with the two
/// apart, and nobody types them so.
fn composed(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(text.nfc().collect())
    }
}

fn other_text(path: &[u8], text: &str) -> Option<Box<str>> {
    (path != text.as_bytes()).then(|| text.into())
}

impl Tree {
    fn new(room: usize) -> Self {
        Self {
            nodes: HashMap::new(),
            read: false,
            single: false,
            total: None,
            room,
        }
    }

    fn spend(&mut self, bytes: usize) -> Parsed<()> {
        self.room = self.room.checked_sub(bytes).ok_or(Stop::Limit)?;
        Ok(())
    }

    /// Count a new path in its folder, and make the folders it needs.
    fn add_parents(&mut self, path: &[u8], text: &str) -> Parsed<()> {
        let (mut path, mut text) = (path, text);
        let mut new = !self.nodes.contains_key(path);
        while new {
            let other = other_text(path, text).map_or(0, |text| text.len());
            self.spend(path.len() + NODE_BYTES + other)?;
            path = folder(path);
            text = split(text).0;
            if path.is_empty() {
                break;
            }
            new = !self.nodes.contains_key(path);
            let node = self.nodes.entry(path.to_owned()).or_insert_with(|| Node {
                text: other_text(path, text),
                ..Node::default()
            });
            node.children += 1;
        }
        Ok(())
    }

    fn answer(self, question: &Question, cut: bool) -> Listing {
        let nodes = self
            .nodes
            .iter()
            .map(|(path, node)| (path.as_slice(), node.text(path), node));
        let mut found: Vec<_> = match question {
            Question::Folder(at) => nodes.filter(|(path, ..)| folder(path) == at).collect(),
            Question::Search(query) => {
                let exact = query.chars().any(char::is_uppercase);
                let query = composed(query);
                nodes
                    .filter(|(_, text, _)| {
                        let name = split(text).1;
                        if exact {
                            composed(name).contains(&*query)
                        } else {
                            composed(&name.to_lowercase()).contains(&*query)
                        }
                    })
                    .collect()
            }
        };
        found.sort_unstable_by_key(|&(path, text, node)| {
            let (folder, name) = split(text);
            (!node.is_folder(), name, folder, path)
        });
        let more = found.len() > MAX_ENTRIES;
        found.truncate(MAX_ENTRIES);
        Listing {
            total: match question {
                Question::Folder(_) if !cut => self.total,
                _ => None,
            },
            entries: found
                .into_iter()
                .map(|(path, text, node)| Listed {
                    path: EntryPath {
                        text: text.to_owned(),
                        stored: node.text.is_some().then(|| path.to_owned()),
                        spelling: node.spelling.as_deref().map(str::to_owned),
                    },
                    children: node.is_folder().then_some(node.children),
                    facts: if node.is_folder() {
                        Facts::default()
                    } else {
                        node.facts.clone()
                    },
                })
                .collect(),
            more,
            cut,
            single: self.single,
        }
    }
}
