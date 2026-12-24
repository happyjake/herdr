//! The columns a table's `CREATE TABLE` statement names.

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Column {
    pub(super) name: String,
    /// The column is another name for the row number, and stored as null.
    pub(super) is_rowid: bool,
    /// Computed on every read, so no row holds it.
    pub(super) is_virtual: bool,
    /// What a row written before the column was added has in it.
    pub(super) added: Added,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Added {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    /// A name in quotes, which is never a keyword.
    Name,
    Text,
    Mark,
}

#[derive(Debug, Clone)]
struct Token {
    kind: Kind,
    text: String,
}

impl Token {
    fn is(&self, word: &str) -> bool {
        matches!(self.kind, Kind::Word | Kind::Mark) && self.text.eq_ignore_ascii_case(word)
    }

    fn is_any(&self, words: &[&str]) -> bool {
        words.iter().any(|word| self.is(word))
    }
}

pub(super) struct Columns {
    /// In the order the statement names them.
    pub(super) all: Vec<Column>,
    /// The primary key's columns in its order, as places in `all`.
    key: Vec<usize>,
}

impl Columns {
    /// Nothing when the statement does not read as one that names columns.
    pub(super) fn parse(sql: &str) -> Self {
        let tokens = tokens(sql);
        let mut all = Vec::new();
        let mut key = Vec::new();
        let mut integer_keys = Vec::new();
        for definition in definitions(&tokens) {
            let Some(first) = definition.first() else {
                continue;
            };
            if first.is_any(&["constraint", "primary", "unique", "check", "foreign"]) {
                if let Some(at) = primary_key(definition) {
                    key = key_names(&definition[at + 2..]);
                }
                continue;
            }
            let rest = &definition[1..];
            let declared = rest
                .iter()
                .position(|token| token.is_any(CONSTRAINTS))
                .unwrap_or(rest.len());
            let (declared, constraints) = rest.split_at(declared);
            let mut descending = false;
            if let Some(at) = primary_key(constraints) {
                key = vec![first.text.clone()];
                // SQLite keeps an old mistake: such a key is no row number.
                descending = constraints
                    .get(at + 2)
                    .is_some_and(|token| token.is("desc"));
            }
            if matches!(declared, [only] if only.text.eq_ignore_ascii_case("integer"))
                && !descending
            {
                integer_keys.push(all.len());
            }
            all.push(Column {
                name: first.text.clone(),
                is_rowid: false,
                is_virtual: is_virtual(constraints),
                added: added(declared, constraints),
            });
        }
        let mut places: Vec<usize> = Vec::new();
        for name in key {
            let place = all
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(&name));
            places.extend(place.filter(|place| !places.contains(place)));
        }
        if let [only] = places[..] {
            all[only].is_rowid = integer_keys.contains(&only);
        }
        Self { all, key: places }
    }

    /// The columns, as places in `all`, in the order a row holds their values.
    pub(super) fn stored(&self, by_key: bool) -> Vec<usize> {
        let key: &[usize] = if by_key { &self.key } else { &[] };
        let rest = (0..self.all.len()).filter(|place| !key.contains(place));
        key.iter()
            .copied()
            .chain(rest)
            .filter(|&place| !self.all[place].is_virtual)
            .collect()
    }
}

const CONSTRAINTS: &[&str] = &[
    "constraint",
    "primary",
    "not",
    "null",
    "unique",
    "check",
    "default",
    "collate",
    "references",
    "generated",
    "as",
];

/// The parts between the commas of the statement's first parentheses.
fn definitions(tokens: &[Token]) -> Vec<&[Token]> {
    let Some(open) = tokens.iter().position(|token| token.is("(")) else {
        return Vec::new();
    };
    let tokens = &tokens[open + 1..];
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0;
    for (at, token) in tokens.iter().enumerate() {
        if token.is("(") {
            depth += 1;
        } else if token.is(")") && depth > 0 {
            depth -= 1;
        } else if depth == 0 && (token.is(",") || token.is(")")) {
            parts.push(&tokens[start..at]);
            start = at + 1;
            if token.is(")") {
                return parts;
            }
        }
    }
    parts
}

/// The tokens outside any parentheses, with their places.
fn outside(tokens: &[Token]) -> impl Iterator<Item = (usize, &Token)> {
    let mut depth = 0_usize;
    tokens.iter().enumerate().filter(move |(_, token)| {
        if token.is("(") {
            depth += 1;
        } else if token.is(")") {
            depth = depth.saturating_sub(1);
        }
        depth == 0
    })
}

fn primary_key(tokens: &[Token]) -> Option<usize> {
    outside(tokens)
        .find(|(at, token)| {
            token.is("primary") && tokens.get(at + 1).is_some_and(|token| token.is("key"))
        })
        .map(|(at, _)| at)
}

/// The names in `(a, b COLLATE nocase DESC)`.
fn key_names(tokens: &[Token]) -> Vec<String> {
    definitions(tokens)
        .into_iter()
        .filter_map(|part| Some(part.first()?.text.clone()))
        .collect()
}

fn is_virtual(constraints: &[Token]) -> bool {
    let generated = outside(constraints).any(|(at, token)| {
        token.is("as") && constraints.get(at + 1).is_some_and(|token| token.is("("))
    });
    generated && !outside(constraints).any(|(_, token)| token.is("stored"))
}

fn added(declared: &[Token], constraints: &[Token]) -> Added {
    // `ON DELETE SET DEFAULT` names no value.
    let Some((at, _)) = outside(constraints).find(|(at, token)| {
        token.is("default")
            && !at
                .checked_sub(1)
                .is_some_and(|at| constraints[at].is("set"))
    }) else {
        return Added::Null;
    };
    let mut value = &constraints[at + 1..];
    while value.first().is_some_and(|token| token.is("(")) {
        value = &value[1..];
    }
    let negative = value.first().is_some_and(|token| token.is("-"));
    if negative || value.first().is_some_and(|token| token.is("+")) {
        value = &value[1..];
    }
    let Some(token) = value.first() else {
        return Added::Null;
    };
    if token.kind != Kind::Word {
        return Added::Text(token.text.clone());
    }
    if token.is("null") {
        return Added::Null;
    }
    let of_text = declared.iter().any(|token| {
        let name = token.text.to_ascii_lowercase();
        ["char", "clob", "text"]
            .iter()
            .any(|part| name.contains(part))
    });
    let sign = if negative { "-" } else { "" };
    let text = match token.text.to_ascii_lowercase().as_str() {
        "true" => "1".to_owned(),
        "false" => "0".to_owned(),
        _ => format!("{sign}{}", token.text),
    };
    if of_text {
        return Added::Text(text);
    }
    let integer = text.parse().map(Added::Integer);
    let number = integer.or_else(|_| text.parse().map(Added::Real));
    number.unwrap_or(Added::Text(text))
}

fn tokens(sql: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut rest = sql;
    while let Some(ch) = rest.chars().next() {
        let (kind, text, len) = match ch {
            _ if rest.starts_with("--") => {
                rest = rest.split_once('\n').map_or("", |(_, after)| after);
                continue;
            }
            _ if rest.starts_with("/*") => {
                rest = rest[2..].split_once("*/").map_or("", |(_, after)| after);
                continue;
            }
            '\'' | '"' | '`' | '[' => {
                let (text, len) = quoted(rest, if ch == '[' { ']' } else { ch });
                let kind = if ch == '\'' { Kind::Text } else { Kind::Name };
                (kind, text, len)
            }
            _ if in_word(ch) => {
                let len = rest.find(|ch| !in_word(ch)).unwrap_or(rest.len());
                (Kind::Word, rest[..len].to_owned(), len)
            }
            _ => (Kind::Mark, ch.to_string(), ch.len_utf8()),
        };
        rest = &rest[len..];
        if !ch.is_ascii_whitespace() {
            tokens.push(Token { kind, text });
        }
    }
    tokens
}

/// Letters, digits and what a number may hold besides.
fn in_word(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$' | '.') || !ch.is_ascii()
}

/// The text up to `end`, which stands for itself when doubled, and the length
/// of it all.
fn quoted(sql: &str, end: char) -> (String, usize) {
    let mut text = String::new();
    let mut chars = sql.char_indices().skip(1).peekable();
    while let Some((at, ch)) = chars.next() {
        if ch != end {
            text.push(ch);
        } else if end != ']' && chars.next_if(|&(_, next)| next == end).is_some() {
            text.push(end);
        } else {
            return (text, at + 1);
        }
    }
    (text, sql.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(sql: &str) -> Vec<String> {
        let columns = Columns::parse(sql).all;
        columns.into_iter().map(|column| column.name).collect()
    }

    fn rowid(sql: &str) -> Vec<bool> {
        let columns = Columns::parse(sql).all;
        columns.iter().map(|column| column.is_rowid).collect()
    }

    #[test]
    fn columns_are_named_whatever_their_quotes_types_and_constraints() {
        assert_eq!(
            names(
                r#"CREATE TABLE "a (b" (x, "y, z" DECIMAL(10, 2), [p q] TEXT DEFAULT ('a,b'),
                `r``s` INT CHECK (r IN (1, 2)), größe, -- one, two
                /* three, */ check_in INT, "check" INT,
                CONSTRAINT k UNIQUE (x), CHECK (x > 0), FOREIGN KEY (x) REFERENCES t (y))"#
            ),
            ["x", "y, z", "p q", "r`s", "größe", "check_in", "check"]
        );
        for sql in ["", "CREATE TABLE t", "CREATE TABLE t ('", "/*", "--", "(,)"] {
            assert!(names(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn only_a_single_integer_key_is_the_row_number() {
        for sql in [
            "CREATE TABLE t (a INTEGER PRIMARY KEY)",
            "CREATE TABLE t (a \"integer\" NOT NULL PRIMARY KEY ASC)",
            "CREATE TABLE t (a INTEGER, PRIMARY KEY (A DESC))",
            "CREATE TABLE t (a integer, CONSTRAINT k PRIMARY KEY (a) ON CONFLICT FAIL)",
        ] {
            assert_eq!(rowid(sql), [true], "{sql}");
        }
        for sql in [
            "CREATE TABLE t (a INT PRIMARY KEY)",
            "CREATE TABLE t (a INTEGER)",
            "CREATE TABLE t (a INTEGER PRIMARY KEY DESC)",
            "CREATE TABLE t (a INTEGER(4) PRIMARY KEY)",
        ] {
            assert_eq!(rowid(sql), [false], "{sql}");
        }
        assert_eq!(
            rowid("CREATE TABLE t (a INTEGER, b INTEGER, PRIMARY KEY (a, b))"),
            [false, false]
        );
    }

    #[test]
    fn values_are_stored_by_key_and_without_virtual_columns() {
        let columns = Columns::parse(
            "CREATE TABLE t (a, b AS (a + 1), c GENERATED ALWAYS AS (a) STORED, d, PRIMARY KEY (d, a, D))",
        );
        assert_eq!(columns.stored(false), [0, 2, 3]);
        assert_eq!(columns.stored(true), [3, 0, 2]);
    }

    #[test]
    fn a_default_is_the_value_a_column_was_added_with() {
        let default = |rest: &str| {
            let sql = format!("CREATE TABLE t (a {rest})");
            Columns::parse(&sql).all.remove(0).added
        };
        let text = |text: &str| Added::Text(text.into());
        assert_eq!(default("INT"), Added::Null);
        assert_eq!(default("INT DEFAULT NULL"), Added::Null);
        assert_eq!(default("INT DEFAULT -2.5e3"), Added::Real(-2500.0));
        assert_eq!(default("INT NOT NULL DEFAULT (7)"), Added::Integer(7));
        assert_eq!(default("BOOLEAN DEFAULT true"), Added::Integer(1));
        assert_eq!(default("TEXT DEFAULT 7"), text("7"));
        assert_eq!(default("TEXT DEFAULT 'it''s'"), text("it's"));
        assert_eq!(default("TEXT DEFAULT \"new\""), text("new"));
        assert_eq!(
            default("REFERENCES b (c) ON DELETE SET DEFAULT"),
            Added::Null
        );
    }
}
