//! What a volume's catalog holds, and the paths made from it. Both file
//! systems name an entry by its folder's number, in no useful order.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::{Entry, Parsed, Sink, Stop, MAX_FOLDERS, MAX_PATH_BYTES};

/// The size of a file whose catalog does not tell it.
pub(super) const UNKNOWN: u64 = u64::MAX;
/// What an entry takes beside its name.
const ENTRY_BYTES: usize = 96;

/// How much memory the names of all volumes may take together, counted roughly.
#[derive(Clone)]
pub(super) struct Room(Rc<Cell<usize>>);

impl Room {
    pub(super) fn new() -> Self {
        Self(Rc::new(Cell::new(64 * 1024 * 1024)))
    }

    fn spend(&self, bytes: usize) -> Parsed<()> {
        let left = self.0.get().checked_sub(bytes).ok_or(Stop::Limit)?;
        self.0.set(left);
        Ok(())
    }
}

pub(super) struct Catalog {
    pub(super) name: String,
    /// The number of the volume's top folder.
    root: u64,
    folders: HashMap<u64, (u64, Name)>,
    files: Vec<File>,
    facts: HashMap<u64, Facts>,
    /// Folders the file system keeps for itself.
    hidden: HashSet<u64>,
    room: Room,
}

struct File {
    folder: u64,
    name: Name,
    /// The number its facts are under.
    number: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Facts {
    pub(super) size: u64,
    pub(super) modified_ms: i128,
}

/// A name with no `/` in it.
#[derive(Clone, Default)]
pub(super) struct Name {
    text: String,
    /// The bytes it was read from, when they are not that text.
    stored: Option<Vec<u8>>,
}

impl Name {
    pub(super) fn from_utf8(bytes: &[u8]) -> Self {
        // A `/` can only be damage here.
        let bytes: Vec<_> = bytes
            .iter()
            .map(|&byte| if byte == b'/' { b':' } else { byte })
            .collect();
        match String::from_utf8(bytes) {
            Ok(text) => Self { text, stored: None },
            Err(error) => Self {
                text: String::from_utf8_lossy(error.as_bytes()).into_owned(),
                stored: Some(error.into_bytes()),
            },
        }
    }

    /// HFS+ takes a `/` in a name, and every system shows it as `:`.
    pub(super) fn from_utf16(units: impl Iterator<Item = u16>) -> Self {
        let (mut text, mut stored, mut lossy) = (String::new(), Vec::new(), false);
        for unit in char::decode_utf16(units) {
            match unit {
                Ok(ch) => {
                    let ch = if ch == '/' { ':' } else { ch };
                    text.push(ch);
                    stored.extend(ch.encode_utf8(&mut [0; 4]).as_bytes());
                }
                Err(error) => {
                    let unit = error.unpaired_surrogate();
                    text.push(char::REPLACEMENT_CHARACTER);
                    // How UTF-8 would spell it. No text has these bytes.
                    let [high, low] = [unit >> 6, unit].map(|bits| 0x80 | (bits & 0x3f) as u8);
                    stored.extend([0xed, high, low]);
                    lossy = true;
                }
            }
        }
        Self {
            text,
            stored: lossy.then_some(stored),
        }
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    fn bytes(&self) -> &[u8] {
        self.stored.as_deref().unwrap_or(self.text.as_bytes())
    }

    fn len(&self) -> usize {
        self.text.len() + self.stored.as_ref().map_or(0, Vec::len)
    }
}

/// A folder's path with a `/` at its end, or nothing for the top.
#[derive(Clone, Default)]
struct Path {
    text: String,
    stored: Vec<u8>,
}

impl Path {
    fn join(&self, name: &Name) -> Parsed<Self> {
        if self.text.len().max(self.stored.len()) + name.len() > 2 * MAX_PATH_BYTES {
            return Err(Stop::Limit);
        }
        Ok(Self {
            text: format!("{}{}", self.text, name.text),
            stored: [&self.stored, name.bytes()].concat(),
        })
    }

    fn folder(mut self) -> Self {
        self.text.push('/');
        self.stored.push(b'/');
        self
    }
}

impl Catalog {
    pub(super) fn new(root: u64, room: &Room) -> Self {
        Self {
            name: String::new(),
            root,
            folders: HashMap::new(),
            files: Vec::new(),
            facts: HashMap::new(),
            hidden: HashSet::new(),
            room: room.clone(),
        }
    }

    pub(super) fn folder(&mut self, number: u64, parent: u64, name: Name) -> Parsed<()> {
        self.room.spend(name.len() + ENTRY_BYTES)?;
        self.folders.insert(number, (parent, name));
        Ok(())
    }

    pub(super) fn file(&mut self, number: u64, folder: u64, name: Name) -> Parsed<()> {
        self.room.spend(name.len() + ENTRY_BYTES)?;
        self.files.push(File {
            folder,
            name,
            number,
        });
        Ok(())
    }

    /// What is known of the files with this number.
    pub(super) fn facts(&mut self, number: u64, facts: Facts) -> Parsed<()> {
        self.room.spend(ENTRY_BYTES)?;
        self.facts.insert(number, facts);
        Ok(())
    }

    /// Leave out a folder and everything in it.
    pub(super) fn hide(&mut self, folder: u64) {
        self.hidden.insert(folder);
    }

    /// The path of a folder, or `None` for one that is not shown.
    fn path(
        &self,
        folder: u64,
        top: &Path,
        known: &mut HashMap<u64, Option<Rc<Path>>>,
    ) -> Parsed<Option<Rc<Path>>> {
        let mut way = Vec::new();
        let mut at = folder;
        let mut path = loop {
            if let Some(path) = known.get(&at) {
                break path.clone();
            }
            if at == self.root {
                break Some(Rc::new(top.clone()));
            }
            if self.hidden.contains(&at) {
                break None;
            }
            if way.len() > MAX_FOLDERS {
                let circle = way.iter().collect::<HashSet<_>>().len() < way.len();
                return Err(if circle { Stop::Invalid } else { Stop::Limit });
            }
            way.push(at);
            at = self.folders.get(&at).ok_or(Stop::Invalid)?.0;
        };
        for at in way.into_iter().rev() {
            if let Some(parent) = path {
                path = Some(Rc::new(parent.join(&self.folders[&at].1)?.folder()));
            }
            known.insert(at, path.clone());
        }
        Ok(path)
    }

    fn push<S: Sink>(&self, top: &Path, sink: &mut S) -> Parsed<u64> {
        let mut known = HashMap::new();
        let mut count = 0;
        let folders = self.folders.iter().map(|(&number, (parent, name))| {
            let shown = number != self.root && !self.hidden.contains(&number);
            (*parent, name, shown, None)
        });
        let files = self
            .files
            .iter()
            .map(|file| (file.folder, &file.name, true, Some(file.number)));
        for (folder, name, shown, file) in folders.chain(files) {
            if !shown {
                continue;
            }
            let Some(path) = self.path(folder, top, &mut known)? else {
                continue;
            };
            let path = path.join(name)?;
            let facts = file.and_then(|number| self.facts.get(&number));
            sink.push(Entry {
                name: &path.text,
                stored: &path.stored,
                backslashes: false,
                dir: file.is_none(),
                size: facts.map_or(UNKNOWN, |facts| facts.size),
                packed: None,
                modified_ms: facts.map(|facts| facts.modified_ms),
            })?;
            count += 1;
        }
        Ok(count)
    }
}

/// Hand over the volumes' entries. More than one volume are folders at the top.
pub(super) fn push<S: Sink>(catalogs: Vec<Catalog>, sink: &mut S) -> Parsed<()> {
    if catalogs.is_empty() {
        return Err(Stop::Invalid);
    }
    let mut count = 0;
    for (index, catalog) in catalogs.iter().enumerate() {
        let top = if catalogs.len() == 1 {
            Path::default()
        } else {
            // Volumes may share a name.
            let same = |other: &&Catalog| other.name == catalog.name;
            let name = match catalogs[..index].iter().filter(same).count() {
                0 => catalog.name.clone(),
                before => format!("{} ({})", catalog.name, before + 1),
            };
            let top = Path::default().join(&Name::from_utf8(name.as_bytes()))?;
            sink.push(Entry {
                name: &top.text,
                stored: &top.stored,
                backslashes: false,
                dir: true,
                size: UNKNOWN,
                packed: None,
                modified_ms: None,
            })?;
            count += 1;
            top.folder()
        };
        count += catalog.push(&top, sink)?;
    }
    sink.total(count);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Paths(Vec<String>);

    impl Sink for Paths {
        const NAME_BYTES: usize = 0;

        fn push(&mut self, entry: Entry<'_>) -> Parsed<bool> {
            let slash = if entry.dir { "/" } else { "" };
            self.0.push(format!("{}{slash}", entry.name));
            Ok(true)
        }
    }

    fn paths(catalogs: Vec<Catalog>) -> Parsed<Vec<String>> {
        let mut paths = Paths(Vec::new());
        push(catalogs, &mut paths)?;
        paths.0.sort();
        Ok(paths.0)
    }

    fn name(text: &str) -> Name {
        Name::from_utf8(text.as_bytes())
    }

    /// Folders one in the other, the innermost first.
    fn nested(depth: u64) -> Catalog {
        let mut catalog = Catalog::new(2, &Room::new());
        for number in (3..3 + depth).rev() {
            catalog.folder(number, number - 1, name("d")).unwrap();
        }
        catalog
    }

    #[test]
    fn folders_are_found_in_any_order_and_hidden_ones_left_out() {
        let mut catalog = nested(2);
        catalog.file(9, 4, name("file")).unwrap();
        catalog.folder(5, 2, name("kept back")).unwrap();
        catalog.folder(6, 5, name("inside")).unwrap();
        catalog.file(9, 6, name("file")).unwrap();
        catalog.hide(5);
        assert_eq!(paths(vec![catalog]).unwrap(), ["d/", "d/d/", "d/d/file"]);
    }

    #[test]
    fn a_folder_in_itself_or_in_none_is_damage() {
        let mut circle = nested(0);
        circle.folder(3, 4, name("a")).unwrap();
        circle.folder(4, 3, name("b")).unwrap();
        assert_eq!(paths(vec![circle]), Err(Stop::Invalid));
        let mut lost = nested(0);
        lost.file(3, 7, name("file")).unwrap();
        assert_eq!(paths(vec![lost]), Err(Stop::Invalid));
    }

    #[test]
    fn a_catalog_holds_a_bounded_number_of_names() {
        let mut catalog = nested(0);
        catalog.room.0.set(2 * (ENTRY_BYTES + 4));
        catalog.file(3, 2, name("file")).unwrap();
        catalog.folder(4, 2, name("fold")).unwrap();
        assert_eq!(catalog.file(5, 2, name("")), Err(Stop::Limit));
    }

    #[test]
    fn several_volumes_are_folders_at_the_top() {
        let volume = |label: &str| {
            let mut catalog = nested(1);
            catalog.name = label.into();
            catalog
        };
        assert_eq!(
            paths(vec![volume("a/b"), volume("Data"), volume("a/b")]).unwrap(),
            [
                "Data/",
                "Data/d/",
                "a:b (2)/",
                "a:b (2)/d/",
                "a:b/",
                "a:b/d/"
            ]
        );
    }

    #[test]
    fn a_name_that_is_no_text_keeps_its_own_bytes() {
        let first = Name::from_utf16([0x61, 0xd800, 0x2f].into_iter());
        let second = Name::from_utf16([0x61, 0xd801, 0x2f].into_iter());
        assert_eq!(first.text(), "a\u{fffd}:");
        assert_eq!(first.text(), second.text());
        assert_ne!(first.bytes(), second.bytes());
        assert!(!first.bytes().contains(&b'/'));
    }
}
