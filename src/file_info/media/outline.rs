//! The parts a container is made of, as the tree behind the row "Structure".

use std::collections::HashMap;

use super::super::display;
use super::super::tree::Node;

/// The most parts kept. A long recording has one for every second or so.
const MAX_PARTS: usize = 2000;
/// The most facts kept of one part.
const MAX_FACTS: usize = 24;
/// The longest text of a fact.
const MAX_FACT_CHARS: usize = 120;
/// How deep parts may stand in each other.
const MAX_DEPTH: usize = 16;

/// Parts in the order of the file. [`Outline::enter`] a part, note its facts,
/// enter the parts inside it, then [`Outline::leave`] it.
#[derive(Debug, Default)]
pub(in super::super) struct Outline {
    done: Part,
    open: Vec<Part>,
    /// Parts entered beyond a limit and not left yet.
    skipped: usize,
    count: usize,
    cut: bool,
}

#[derive(Debug, Default)]
struct Part {
    name: String,
    entries: Vec<(String, Node)>,
    facts: usize,
    /// How often each name stands in here already.
    names: HashMap<String, usize>,
}

impl Part {
    fn add(&mut self, name: &str, node: Node) {
        let count = self.names.entry(name.to_owned()).or_default();
        *count += 1;
        let name = match *count {
            1 => name.to_owned(),
            count => format!("{name} {count}"),
        };
        self.entries.push((name, node));
    }
}

impl Outline {
    /// A part called `name` that begins at `at` and takes `size` bytes with its head.
    pub(in super::super) fn enter(&mut self, name: &str, at: u64, size: u64) {
        if self.skipped > 0 || self.count == MAX_PARTS || self.open.len() == MAX_DEPTH {
            self.skipped += 1;
            self.cut = true;
            return;
        }
        self.count += 1;
        let mut part = Part {
            name: shown(name),
            ..Part::default()
        };
        part.add("at", number(at));
        part.add("size", number(size));
        self.open.push(part);
    }

    /// A fact of the part entered last.
    pub(in super::super) fn fact(&mut self, name: &str, value: impl Into<Fact>) {
        if self.skipped > 0 {
            return;
        }
        let Some(part) = self.open.last_mut() else {
            return;
        };
        if part.facts == MAX_FACTS {
            self.cut = true;
            return;
        }
        part.facts += 1;
        part.add(&shown(name), value.into().0);
    }

    pub(in super::super) fn leave(&mut self) {
        if self.skipped > 0 {
            self.skipped -= 1;
            return;
        }
        if let Some(part) = self.open.pop() {
            let above = self.open.last_mut().unwrap_or(&mut self.done);
            above.add(&part.name, Node::Object(part.entries));
        }
    }

    /// The parts kept.
    pub(super) fn len(&self) -> usize {
        self.count
    }

    /// The tree, and whether something was left out of it.
    pub(super) fn into_node(mut self) -> (Node, bool) {
        self.skipped = 0;
        while !self.open.is_empty() {
            self.leave();
        }
        (Node::Object(self.done.entries), self.cut)
    }
}

/// The value of a fact: a number or a short text.
pub(in super::super) struct Fact(Node);

impl From<u64> for Fact {
    fn from(value: u64) -> Self {
        Self(number(value))
    }
}

impl From<u32> for Fact {
    fn from(value: u32) -> Self {
        Self(number(value.into()))
    }
}

impl From<&str> for Fact {
    fn from(value: &str) -> Self {
        Self(Node::string(shown(value)))
    }
}

impl From<String> for Fact {
    fn from(value: String) -> Self {
        value.as_str().into()
    }
}

/// A number that every JSON client holds exactly, or its digits as text.
fn number(value: u64) -> Node {
    super::super::tree::integer(value.into())
        .map_or_else(|| Node::string(value.to_string()), Node::Scalar)
}

fn shown(text: &str) -> String {
    let text = display(text.as_bytes());
    match text.char_indices().nth(MAX_FACT_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parts_keep_their_order_and_repeated_ones_are_counted() {
        let mut outline = Outline::default();
        outline.enter("moov", 32, 900);
        for at in [40, 140] {
            outline.enter("trak", at, 100);
            outline.fact("codec", "avc1");
            outline.leave();
        }
        outline.leave();
        outline.enter("mdat", 932, u64::MAX);
        let (node, cut) = outline.into_node();
        assert!(!cut);
        let Node::Object(entries) = &node else {
            unreachable!()
        };
        assert_eq!(entries[0].0, "moov");
        assert_eq!(
            node.legacy(),
            json!({
                "moov": {"at": 32, "size": 900,
                    "trak": {"at": 40, "size": 100, "codec": "avc1"},
                    "trak 2": {"at": 140, "size": 100, "codec": "avc1"}},
                "mdat": {"at": 932, "size": u64::MAX.to_string()},
            })
        );
    }

    #[test]
    fn what_passes_a_limit_is_left_out_with_all_that_stands_in_it() {
        let mut outline = Outline::default();
        for at in 0..MAX_PARTS as u64 + 5 {
            outline.enter("cluster", at, 1);
            outline.enter("block", at, 1);
            outline.fact("frames", 1_u32);
            outline.leave();
            outline.leave();
        }
        assert_eq!(outline.len(), MAX_PARTS);
        let (Node::Object(entries), cut) = outline.into_node() else {
            unreachable!()
        };
        assert!(cut);
        assert_eq!(entries.len(), MAX_PARTS / 2);

        let mut outline = Outline::default();
        for at in 0..100 {
            outline.enter("deep", at, 1);
        }
        assert_eq!(outline.len(), MAX_DEPTH);
        assert!(outline.into_node().1);
    }
}
