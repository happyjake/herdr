//! The columns a table's `CREATE TABLE` statement names, and which stored
//! value belongs to which.
//!
//! A value under the wrong column is worse than none. So this reads the
//! grammar SQLite does and gives up on anything it does not know, instead of
//! passing over it.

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
    /// How many bytes it has.
    Blob(u64),
    /// Computed, or written in a way this does not read.
    Expression,
}

pub(super) struct Columns {
    /// In the order the statement names them.
    pub(super) all: Vec<Column>,
    /// Rows are kept by the primary key, and have no number.
    pub(super) without_rowid: bool,
    /// The primary key's columns in its order, as places in `all`.
    key: Vec<usize>,
}

impl Columns {
    /// None when the order in which rows hold the columns is not certain.
    pub(super) fn parse(sql: &str) -> Option<Self> {
        let tokens = tokens(sql)?;
        let mut statement = Cursor(&tokens);
        statement.expect("create")?;
        statement.expect("table")?;
        statement.name()?;
        let mut body = Cursor(statement.parens()?);
        let mut without_rowid = false;
        let mut strict = false;
        loop {
            if statement.eat("without") {
                statement.expect("rowid")?;
                without_rowid = true;
            } else if statement.eat("strict") {
                strict = true;
            } else {
                break;
            }
            if !statement.eat(",") {
                break;
            }
        }
        statement.eat(";");
        if !statement.0.is_empty() {
            return None;
        }

        let mut table = Table::default();
        while !body.is_next(TABLE_CONSTRAINTS) {
            table.column(&mut body)?;
            if body.0.is_empty() {
                break;
            }
            body.expect(",")?;
        }
        while !body.0.is_empty() {
            table.constraint(&mut body)?;
            // The comma between these may be left out.
            body.eat(",");
        }

        let mut all: Vec<_> = table
            .columns
            .iter()
            .map(|column| Column {
                name: column.name.clone(),
                is_rowid: false,
                is_virtual: column.is_virtual,
                added: column.default.map_or(Added::Null, |default| {
                    let affinity = match column.declared.as_str() {
                        "any" if strict => Affinity::Blob,
                        declared => Affinity::of(declared),
                    };
                    added(default, affinity)
                }),
            })
            .collect();
        let mut key: Vec<(usize, bool)> = Vec::new();
        for part in table.key.iter().flatten() {
            let place = all
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(&part.name))?;
            if all[place].is_virtual {
                return None;
            }
            match key.iter().find(|(known, _)| *known == place) {
                None => key.push((place, part.collated)),
                // Stored once, unless the two are compared differently.
                Some((_, false)) if !part.collated => {}
                Some(_) => return None,
            }
        }
        if let (Some([only]), [(place, _)], false) = (table.key.as_deref(), &key[..], without_rowid)
        {
            all[*place].is_rowid =
                table.columns[*place].declared == "integer" && !only.descending_column;
        }
        Some(Self {
            all,
            without_rowid,
            key: key.into_iter().map(|(place, _)| place).collect(),
        })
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

/// What starts a constraint of the whole table, where a column could stand.
const TABLE_CONSTRAINTS: &[&str] = &["constraint", "primary", "unique", "check", "foreign"];

/// What ends a column's type.
const COLUMN_CONSTRAINTS: &[&str] = &[
    "constraint",
    "primary",
    "not",
    "null",
    "unique",
    "check",
    "default",
    "collate",
    "references",
    "as",
    "deferrable",
];

/// The statement's parts, before the options after them say what they mean.
#[derive(Default)]
struct Table<'t> {
    columns: Vec<Declared<'t>>,
    key: Option<Vec<KeyPart>>,
}

struct Declared<'t> {
    name: String,
    /// Its type, in lowercase.
    declared: String,
    is_virtual: bool,
    default: Option<&'t [Token]>,
}

struct KeyPart {
    name: String,
    collated: bool,
    /// SQLite keeps an old mistake: an integer key declared with its column
    /// as descending is no row number.
    descending_column: bool,
}

impl<'t> Table<'t> {
    fn column(&mut self, body: &mut Cursor<'t>) -> Option<()> {
        let name = body.name()?;
        let mut words = Vec::new();
        let mut quoted = Vec::new();
        while !body.is_next(COLUMN_CONSTRAINTS) {
            let is_word = body.0.first().is_some_and(|next| next.kind == Kind::Word);
            let Some(word) = body.name() else {
                break;
            };
            quoted.push(!is_word);
            words.push(word.to_ascii_lowercase());
        }
        // The two words SQLite drops from the end of a type are no part of
        // it, and it drops them only when they are bare.
        let is_generated = words.ends_with(&["generated".into(), "always".into()])
            && !quoted[quoted.len() - 2..].contains(&true);
        let named = words.len() - if is_generated { 2 } else { 0 };
        // SQLite takes the quotes off a type that is one quoted word. Among
        // others such a word is no keyword, and what the type means then
        // depends on where it stands.
        if named > 1 && quoted[..named].contains(&true) {
            return None;
        }
        if !words.is_empty() && body.is_next(&["("]) {
            body.parens()?;
            // `INTEGER(4)` is not `INTEGER`, for one.
            words.push("()".into());
        }
        if words.ends_with(&["generated".into(), "always".into()]) {
            words.truncate(words.len() - 2);
        }
        let mut column = Declared {
            name,
            declared: words.join(" "),
            is_virtual: false,
            default: None,
        };
        while !body.0.is_empty() && !body.is_next(&[","]) {
            self.column_constraint(body, &mut column)?;
        }
        self.columns.push(column);
        Some(())
    }

    fn column_constraint(
        &mut self,
        body: &mut Cursor<'t>,
        column: &mut Declared<'t>,
    ) -> Option<()> {
        if body.eat("constraint") {
            body.name()?;
        } else if body.eat("primary") {
            body.expect("key")?;
            let descending_column = body.eat("desc");
            if !descending_column {
                body.eat("asc");
            }
            body.conflict()?;
            body.eat("autoincrement");
            self.set_key(vec![KeyPart {
                name: column.name.clone(),
                collated: false,
                descending_column,
            }])?;
        } else if body.eat("null") || body.eat("unique") {
            body.conflict()?;
        } else if body.eat("not") {
            if body.eat("null") {
                body.conflict()?;
            } else {
                body.expect("deferrable")?;
                body.initially()?;
            }
        } else if body.eat("deferrable") {
            body.initially()?;
        } else if body.eat("check") {
            body.parens()?;
        } else if body.eat("collate") {
            body.name()?;
        } else if body.eat("references") {
            body.references()?;
        } else if body.eat("as") {
            body.parens()?;
            // Only the word right after the expression says how it is kept.
            column.is_virtual = !body.eat("stored");
            if column.is_virtual {
                body.eat("virtual");
            }
        } else if body.eat("default") {
            let start = body.0;
            if body.is_next(&["("]) {
                body.parens()?;
            } else {
                if !body.eat("-") {
                    body.eat("+");
                }
                body.next()?;
            }
            column.default = Some(&start[..start.len() - body.0.len()]);
        } else {
            return None;
        }
        Some(())
    }

    fn constraint(&mut self, body: &mut Cursor<'t>) -> Option<()> {
        if body.eat("constraint") {
            body.name()?;
        } else if body.eat("primary") {
            body.expect("key")?;
            let mut parts = Cursor(body.parens()?);
            let mut key = Vec::new();
            loop {
                let name = parts.name()?;
                let collated = parts.eat("collate");
                if collated {
                    parts.name()?;
                }
                if !parts.eat("desc") {
                    parts.eat("asc");
                }
                key.push(KeyPart {
                    name,
                    collated,
                    descending_column: false,
                });
                if !parts.eat(",") {
                    break;
                }
            }
            parts.eat("autoincrement");
            if !parts.0.is_empty() {
                return None;
            }
            self.set_key(key)?;
            body.conflict()?;
        } else if body.eat("unique") || body.eat("check") {
            body.parens()?;
            body.conflict()?;
        } else if body.eat("foreign") {
            body.expect("key")?;
            body.parens()?;
            body.expect("references")?;
            body.references()?;
            if body.eat("not") {
                body.expect("deferrable")?;
                body.initially()?;
            } else if body.eat("deferrable") {
                body.initially()?;
            }
        } else {
            return None;
        }
        Some(())
    }

    fn set_key(&mut self, key: Vec<KeyPart>) -> Option<()> {
        self.key.replace(key).is_none().then_some(())
    }
}

/// The tokens still to read.
struct Cursor<'t>(&'t [Token]);

impl<'t> Cursor<'t> {
    fn next(&mut self) -> Option<&'t Token> {
        let (first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(first)
    }

    fn is_next(&self, words: &[&str]) -> bool {
        let next = self.0.first();
        next.is_some_and(|next| words.iter().any(|word| next.is(word)))
    }

    fn eat(&mut self, word: &str) -> bool {
        let found = self.is_next(&[word]);
        if found {
            self.0 = &self.0[1..];
        }
        found
    }

    fn expect(&mut self, word: &str) -> Option<()> {
        self.eat(word).then_some(())
    }

    /// A name, which SQLite takes in any quotes and without.
    fn name(&mut self) -> Option<String> {
        let next = self.0.first()?;
        if !matches!(next.kind, Kind::Word | Kind::Name | Kind::Text) {
            return None;
        }
        self.0 = &self.0[1..];
        Some(next.text.clone())
    }

    /// What stands between a parenthesis and the one that closes it.
    fn parens(&mut self) -> Option<&'t [Token]> {
        self.expect("(")?;
        let start = self.0;
        let mut depth = 1;
        while depth > 0 {
            let token = self.next()?;
            if token.is("(") {
                depth += 1;
            } else if token.is(")") {
                depth -= 1;
            }
        }
        Some(&start[..start.len() - self.0.len() - 1])
    }

    /// `ON CONFLICT` and what to do then, if it stands here.
    fn conflict(&mut self) -> Option<()> {
        if self.eat("on") {
            self.expect("conflict")?;
            self.any_of(&["rollback", "abort", "fail", "ignore", "replace"])?;
        }
        Some(())
    }

    fn initially(&mut self) -> Option<()> {
        if self.eat("initially") {
            self.any_of(&["deferred", "immediate"])?;
        }
        Some(())
    }

    /// What follows the word `REFERENCES`.
    fn references(&mut self) -> Option<()> {
        self.name()?;
        if self.is_next(&["("]) {
            self.parens()?;
        }
        loop {
            if self.eat("match") {
                self.name()?;
            } else if self.eat("on") {
                self.any_of(&["delete", "update", "insert"])?;
                if self.eat("set") {
                    self.any_of(&["null", "default"])?;
                } else if self.eat("no") {
                    self.expect("action")?;
                } else {
                    self.any_of(&["cascade", "restrict"])?;
                }
            } else {
                return Some(());
            }
        }
    }

    fn any_of(&mut self, words: &[&str]) -> Option<()> {
        words.iter().any(|word| self.eat(word)).then_some(())
    }
}

/// What a column's type makes of the values put in it.
#[derive(Clone, Copy, PartialEq)]
enum Affinity {
    Text,
    /// A number, an integer where it is one.
    Numeric,
    Real,
    Blob,
}

impl Affinity {
    fn of(declared: &str) -> Self {
        let has = |parts: &[&str]| parts.iter().any(|part| declared.contains(part));
        if has(&["int"]) {
            Self::Numeric
        } else if has(&["char", "clob", "text"]) {
            Self::Text
        } else if declared.is_empty() || has(&["blob"]) {
            Self::Blob
        } else if has(&["real", "floa", "doub"]) {
            Self::Real
        } else {
            Self::Numeric
        }
    }

    fn integer(self, number: i64) -> Added {
        match self {
            Self::Text => Added::Text(number.to_string()),
            Self::Real => Added::Real(number as f64),
            Self::Numeric | Self::Blob => Added::Integer(number),
        }
    }

    fn text(self, text: String) -> Added {
        match self {
            Self::Text | Self::Blob => Added::Text(text),
            Self::Numeric | Self::Real => self.number(&text).unwrap_or(Added::Text(text)),
        }
    }

    /// A text that is a number as a whole, for a column of numbers.
    fn number(self, text: &str) -> Option<Added> {
        let text = text.trim_matches(|ch: char| ch.is_ascii_whitespace());
        // Rust reads some words as numbers too.
        if !text
            .chars()
            .all(|ch| ch.is_ascii_digit() || matches!(ch, '+' | '-' | '.' | 'e' | 'E'))
        {
            return None;
        }
        if let Ok(number) = text.parse() {
            return Some(self.integer(number));
        }
        let number: f64 = text.parse().ok()?;
        let whole = number as i64;
        let fits = number.abs() < i64::MAX as f64 && whole as f64 == number;
        Some(match self {
            Self::Numeric if fits => Added::Integer(whole),
            _ => Added::Real(number),
        })
    }
}

/// The value the tokens after `DEFAULT` give a column.
fn added(mut tokens: &[Token], affinity: Affinity) -> Added {
    let bare = !tokens.first().is_some_and(|token| token.is("("));
    while let [first, inner @ .., last] = tokens {
        if !first.is("(") || !last.is(")") {
            break;
        }
        tokens = inner;
    }
    let (sign, token) = match tokens {
        [token] => ("", token),
        [sign, token] if sign.is("-") && token.kind == Kind::Number => ("-", token),
        [sign, token] if sign.is("+") && token.kind == Kind::Number => ("", token),
        _ => return Added::Expression,
    };
    match token.kind {
        Kind::Number => literal(sign, &token.text, affinity),
        Kind::Blob => Added::Blob(token.text.len() as u64 / 2),
        Kind::Text => affinity.text(token.text.clone()),
        Kind::Word => match token.text.to_ascii_lowercase().as_str() {
            "null" => Added::Null,
            "true" => affinity.integer(1),
            "false" => affinity.integer(0),
            "current_time" | "current_date" | "current_timestamp" => Added::Expression,
            // SQLite takes any other word for a text.
            _ if bare => affinity.text(token.text.clone()),
            _ => Added::Expression,
        },
        Kind::Name if bare => affinity.text(token.text.clone()),
        Kind::Name | Kind::Mark => Added::Expression,
    }
}

fn literal(sign: &str, digits: &str, affinity: Affinity) -> Added {
    let digits = digits.replace('_', "").to_ascii_lowercase();
    if let Some(hex) = digits.strip_prefix("0x") {
        let Ok(number) = u64::from_str_radix(hex, 16) else {
            return Added::Expression;
        };
        let number = number as i64;
        return affinity.integer(if sign.is_empty() {
            number
        } else {
            number.wrapping_neg()
        });
    }
    let text = format!("{sign}{digits}");
    if let Ok(number) = text.parse() {
        return affinity.integer(number);
    }
    let Ok(number) = text.parse::<f64>() else {
        return Added::Expression;
    };
    let is_whole = digits.bytes().all(|byte| byte.is_ascii_digit());
    match affinity {
        Affinity::Text if is_whole => Added::Text(text),
        // How SQLite spells such a number depends on its version, but not for
        // one that is short.
        Affinity::Text => {
            let shown = format!("{number:?}");
            let short = shown.len() <= 15 && (1e-4..1e15).contains(&number.abs());
            if short && shown == text {
                Added::Text(shown)
            } else {
                Added::Expression
            }
        }
        Affinity::Blob => Added::Real(number),
        Affinity::Numeric | Affinity::Real => affinity.number(&text).unwrap_or(Added::Expression),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    /// A name in quotes, which is never a keyword.
    Name,
    Text,
    Number,
    /// Its digits, two a byte.
    Blob,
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
}

/// None when a quote or a comment has no end, or something is no token.
fn tokens(sql: &str) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut rest = sql;
    while let Some(ch) = rest.chars().next() {
        if ch.is_ascii_whitespace() {
            rest = &rest[1..];
            continue;
        }
        if rest.starts_with("--") {
            rest = rest.split_once('\n')?.1;
            continue;
        }
        if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.split_once("*/")?.1;
            continue;
        }
        let bytes = rest.as_bytes();
        let (kind, text, len) = match ch {
            '\'' => quoted(rest, '\'', Kind::Text)?,
            '"' | '`' => quoted(rest, ch, Kind::Name)?,
            '[' => quoted(rest, ']', Kind::Name)?,
            'x' | 'X' if bytes.get(1) == Some(&b'\'') => {
                let (kind, text, len) = quoted(&rest[1..], '\'', Kind::Blob)?;
                if text.len() % 2 != 0 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return None;
                }
                (kind, text, len + 1)
            }
            '0'..='9' | '.' if ch != '.' || bytes.get(1).is_some_and(u8::is_ascii_digit) => {
                let len = number_len(bytes);
                if rest[len..].starts_with(in_word) {
                    return None;
                }
                (Kind::Number, rest[..len].to_owned(), len)
            }
            _ if in_word(ch) => {
                let len = rest.find(|ch| !in_word(ch)).unwrap_or(rest.len());
                (Kind::Word, rest[..len].to_owned(), len)
            }
            _ => (Kind::Mark, ch.to_string(), ch.len_utf8()),
        };
        rest = &rest[len..];
        tokens.push(Token { kind, text });
    }
    Some(tokens)
}

fn in_word(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$') || !ch.is_ascii()
}

fn number_len(bytes: &[u8]) -> usize {
    let digits = |from: usize, is_digit: fn(&u8) -> bool| {
        let rest = bytes.get(from..).unwrap_or_default();
        from + rest
            .iter()
            .take_while(|byte| is_digit(byte) || **byte == b'_')
            .count()
    };
    if bytes[0] == b'0' && matches!(bytes.get(1), Some(b'x' | b'X')) {
        return digits(2, u8::is_ascii_hexdigit);
    }
    let mut end = digits(0, u8::is_ascii_digit);
    if bytes.get(end) == Some(&b'.') {
        end = digits(end + 1, u8::is_ascii_digit);
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let signed = matches!(bytes.get(end + 1), Some(b'+' | b'-'));
        let power = end + 1 + usize::from(signed);
        if bytes.get(power).is_some_and(u8::is_ascii_digit) {
            end = digits(power, u8::is_ascii_digit);
        }
    }
    end
}

/// The text up to `end`, which stands for itself when doubled, and the length
/// of it all.
fn quoted(sql: &str, end: char, kind: Kind) -> Option<(Kind, String, usize)> {
    let mut text = String::new();
    let mut chars = sql.char_indices().skip(1).peekable();
    while let Some((at, ch)) = chars.next() {
        if ch != end {
            text.push(ch);
        } else if end != ']' && chars.next_if(|&(_, next)| next == end).is_some() {
            text.push(end);
        } else {
            return Some((kind, text, at + 1));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(sql: &str) -> Vec<String> {
        let columns = Columns::parse(sql).map_or_else(Vec::new, |columns| columns.all);
        columns.into_iter().map(|column| column.name).collect()
    }

    fn rowid(sql: &str) -> Vec<bool> {
        let columns = Columns::parse(sql).unwrap().all;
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
        )
        .unwrap();
        assert_eq!(columns.stored(false), [0, 2, 3]);
        assert_eq!(columns.stored(true), [3, 0, 2]);
    }

    #[test]
    fn a_default_is_the_value_a_column_was_added_with() {
        let default = |rest: &str| {
            let sql = format!("CREATE TABLE t (a {rest})");
            Columns::parse(&sql).unwrap().all.remove(0).added
        };
        let text = |text: &str| Added::Text(text.into());
        assert_eq!(default("INT"), Added::Null);
        assert_eq!(default("INT DEFAULT NULL"), Added::Null);
        assert_eq!(default("INT DEFAULT -2.5e3"), Added::Integer(-2500));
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

    #[test]
    fn a_statement_that_is_not_understood_names_no_order() {
        for (sql, known) in [
            ("CREATE TABLE t (a, b, PRIMARY KEY (b)) WITHOUT ROWID", true),
            (
                "CREATE TABLE t (a, b, PRIMARY KEY ((b))) WITHOUT ROWID",
                false,
            ),
            (
                "CREATE TABLE t (a, b, PRIMARY KEY (c)) WITHOUT ROWID",
                false,
            ),
            (
                "CREATE TABLE t (a, b, PRIMARY KEY (b, b COLLATE nocase))",
                false,
            ),
            ("CREATE TABLE t (a PRIMARY KEY, b, PRIMARY KEY (b))", false),
            ("CREATE TABLE t (a, b AS (a), PRIMARY KEY (b))", false),
            ("CREATE TABLE t (a, b /* key */", false),
            ("CREATE TABLE t (a, b) WITHOUT", false),
            ("CREATE TABLE t (a, b) SORTED", false),
            ("CREATE TABLE t (a, b AS (a) KEPT)", false),
            ("CREATE TABLE t (a, b HIDDEN CHECK)", false),
            ("CREATE TABLE t (a, UNIQUE (a), b)", false),
            ("CREATE TABLE t (a, b 7)", false),
            ("CREATE TABLE t (a, b) STRICT, WITHOUT ROWID", true),
            (
                r#"CREATE TABLE t (a INTEGER "generated" "always" PRIMARY KEY)"#,
                false,
            ),
            ("CREATE TABLE t (a INTEGER 'generated' always)", false),
            ("CREATE TABLE t (a INTEGER [primary] PRIMARY KEY)", false),
            (r#"CREATE TABLE t (a "text" int DEFAULT 7)"#, false),
            (r#"CREATE TABLE t (a "integer" PRIMARY KEY)"#, true),
            ("CREATE TABLE t (a [text](3) DEFAULT 7)", true),
            ("CREATE TABLE t (a INTEGER generated always)", true),
            (
                r#"CREATE TABLE t (a INT, b "TEXT" GENERATED ALWAYS AS (a + 1) STORED)"#,
                true,
            ),
            (
                r#"CREATE TABLE t (a "text" int GENERATED ALWAYS AS (1) STORED)"#,
                false,
            ),
        ] {
            assert_eq!(Columns::parse(sql).is_some(), known, "{sql}");
        }
    }

    #[test]
    fn only_the_word_after_the_expression_keeps_a_computed_column() {
        for (rest, stored) in [
            ("AS (a)", false),
            ("AS (a) VIRTUAL", false),
            ("AS (a) CONSTRAINT stored CHECK (v > 0)", false),
            ("AS (a) REFERENCES stored", false),
            ("INT GENERATED ALWAYS AS (a) STORED NOT NULL", true),
        ] {
            let sql = format!("CREATE TABLE t (a, v {rest}, z)");
            let places: &[usize] = if stored { &[0, 1, 2] } else { &[0, 2] };
            assert_eq!(Columns::parse(&sql).unwrap().stored(false), places, "{sql}");
        }
    }

    #[test]
    fn a_default_is_decoded_whole_and_as_its_column_keeps_it() {
        use Added::*;
        let text = |text: &str| Text(text.into());
        // The values SQLite 3.55 gives for a row from before the column.
        for (rest, expected) in [
            ("BLOB DEFAULT x'00ab'", Blob(2)),
            ("REAL DEFAULT 1e-5", Real(1e-5)),
            ("INT DEFAULT '02'", Integer(2)),
            ("TEXT DEFAULT '02'", text("02")),
            ("DEFAULT '02'", text("02")),
            ("REAL DEFAULT '02'", Real(2.0)),
            ("INT DEFAULT 0xff", Integer(255)),
            ("TEXT DEFAULT -0xFF", text("-255")),
            ("INT DEFAULT 1e3", Integer(1000)),
            ("DEFAULT 1e3", Real(1000.0)),
            ("DEFAULT .5", Real(0.5)),
            ("TEXT DEFAULT 007", text("7")),
            ("INT DEFAULT 1_000", Integer(1000)),
            ("INT DEFAULT '0x10'", text("0x10")),
            ("INT DEFAULT 'inf'", text("inf")),
            ("INT DEFAULT ' 12 '", Integer(12)),
            ("INT DEFAULT -9223372036854775808", Integer(i64::MIN)),
            (
                "INT DEFAULT 9223372036854775808",
                Real(9223372036854775808.0),
            ),
            (
                "TEXT DEFAULT 9223372036854775808",
                text("9223372036854775808"),
            ),
            ("TEXT DEFAULT 1.5", text("1.5")),
            ("TEXT DEFAULT TRUE", text("1")),
            ("DEFAULT (false)", Integer(0)),
            ("DEFAULT word", text("word")),
            ("DEFAULT \"true\"", text("true")),
            ("INT DEFAULT +5 NOT NULL", Integer(5)),
            ("INT DEFAULT ((-5))", Integer(-5)),
            ("INT DEFAULT (1 + 1)", Expression),
            ("INT DEFAULT (1) CHECK (a > 0)", Integer(1)),
            ("INT DEFAULT ((1) + (1))", Expression),
            ("INT DEFAULT (cast('5' AS INT))", Expression),
            ("TEXT DEFAULT CURRENT_TIMESTAMP", Expression),
            ("TEXT DEFAULT (datetime('now'))", Expression),
        ] {
            let sql = format!("CREATE TABLE t (a {rest})");
            let added = Columns::parse(&sql).unwrap().all.remove(0).added;
            assert_eq!(added, expected, "{rest}");
        }
    }
}
