//! SQLite databases: the tables, how many rows each has, and the first of them.
//!
//! Only the file itself is read, by its published format and without a lock.
//! SQLite's own library would open it by path and may leave files beside it.

mod columns;
mod pages;
mod record;

use std::time::{Duration, Instant};

use serde::Serialize;

use super::{display, Malformed, Names, Source, MAX_INFO_BYTES};
use crate::api::schema::{FormatInfo, InfoCell, InfoPage, InfoPart, InfoRow};
use columns::{Added, Column, Columns};
use pages::{Cell, Database, Encoding};
use record::Value;

/// How long after its start a read still follows a long row to a later value.
const CHASE_TIME: Duration = Duration::from_secs(1);
/// How long after its start a read still counts rows. The wait for a turn
/// comes out of the same five seconds, so this leaves room for it.
const COUNT_TIME: Duration = Duration::from_millis(2500);
/// What reading first rows leaves of the read budget for counting.
const COUNT_BUDGET: u64 = 8 * 1024 * 1024;

/// How many tables get a page of their own.
const MAX_TABLES: usize = 200;
const MAX_COLUMNS: usize = 100;
const MAX_ROWS: usize = 50;
/// How much of a text or a name is shown.
const MAX_CHARS: usize = 200;
/// How much of one statement is read.
const MAX_STATEMENT: u64 = 1024 * 1024;
/// How much memory the schema may take. It is far more than one info shows,
/// for the statements that only name a table's columns.
const MAX_SCHEMA: usize = 8 * 1024 * 1024;

pub(super) fn matches(head: &[u8]) -> bool {
    head.starts_with(pages::MAGIC)
}

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    read_within(source, COUNT_TIME)
}

fn read_within(source: &mut Source, count_time: Duration) -> Result<FormatInfo, Malformed> {
    let start = Instant::now();
    let mut database = Database::open(source, start + CHASE_TIME)?;
    let schema = Schema::read(&mut database)?;
    let shown = &schema.tables;

    // First what is quick to read of every table, then the counts.
    let mut room = MAX_INFO_BYTES * 9 / 10;
    let mut peeks = Vec::new();
    for (at, table) in shown.iter().enumerate() {
        let left = shown.len() - at;
        let mut share = room / left;
        room -= share;
        let budget = database.source.left;
        let reserve = budget - budget.saturating_sub(COUNT_BUDGET) / left as u64;
        peeks.push(Peek::read(
            &mut database,
            table,
            &schema,
            reserve,
            &mut share,
        )?);
        room += share;
    }

    let count_until = start + count_time;
    let mut rows = Vec::new();
    let mut pages = std::collections::BTreeMap::new();
    for (at, (table, peek)) in shown.iter().zip(peeks).enumerate() {
        let title = clip(&table.name, false);
        let mut parts = Vec::new();
        let mut facts = Vec::new();
        let mut total = None;
        let mut cut = false;
        let value = if table.root == 0 {
            "virtual table".to_owned()
        } else {
            let seen = peek.rows.len() as u64;
            let (count, complete) = if peek.is_all {
                (seen, true)
            } else {
                let now = Instant::now();
                let share = count_until.saturating_duration_since(now) / (shown.len() - at) as u32;
                database.count(table.root, now + share)?
            };
            total = (complete && count > seen).then_some(count);
            cut = !complete;
            at_least(complete, quantity(count.max(seen), "row"))
        };
        facts.push(InfoRow::new("Rows", value.clone()));
        if peek.columns.len() < peek.all_columns {
            facts.push(InfoRow::new(
                "Columns",
                format!("{}, {} shown", peek.all_columns, peek.columns.len()),
            ));
        }
        parts.push(InfoPart::Rows {
            title: None,
            rows: facts,
        });
        parts.push(peek.schema);
        if !peek.columns.is_empty() {
            parts.push(InfoPart::Table {
                title: Some("First rows".into()),
                columns: peek.columns,
                rows: peek.rows,
                total,
                cut,
            });
        }
        let key = format!("table-{}", at + 1);
        rows.push(InfoRow::new(title.clone(), value).to(&key));
        pages.insert(key, InfoPage { title, parts });
    }
    let others = schema.other_tables.total;
    if others > 0 {
        let more = at_least(schema.complete, format!("{others} more"));
        rows.push(InfoRow::new("Other tables", more).to("other-tables"));
        let mut names = schema.other_tables.into_list(None);
        if let (InfoPart::List { total, cut, .. }, false) = (&mut names, schema.complete) {
            (*total, *cut) = (None, true);
        }
        pages.insert(
            "other-tables".into(),
            InfoPage {
                title: "Other tables".into(),
                parts: vec![names],
            },
        );
    } else if !schema.complete {
        rows.push(InfoRow::new("Other tables", "not all were read"));
    }

    let mut facts = vec![
        InfoRow::new("Page size", quantity(database.page_size, "byte")),
        InfoRow::new(
            "Encoding",
            match database.encoding {
                Encoding::Utf8 => "UTF-8",
                Encoding::Utf16Le => "UTF-16 little-endian",
                Encoding::Utf16Be => "UTF-16 big-endian",
            },
        ),
        InfoRow::new("User version", database.user_version.to_string()),
    ];
    if database.wal {
        facts.push(InfoRow::new(
            "Journal",
            "WAL mode: recent changes may not be shown",
        ));
    }
    let tables = schema.tables.len() as u64 + others;
    facts.push(InfoRow::new(
        "Tables",
        at_least(schema.complete, tables.to_string()),
    ));
    if schema.view_count > 0 {
        let views = at_least(schema.complete, quantity(schema.view_count, "view"));
        facts.push(InfoRow::new("Views", views).to("views"));
        let page = InfoPage {
            title: "Views".into(),
            parts: vec![statements(
                schema.views.iter(),
                schema.views_cut || !schema.complete,
                &mut room,
            )],
        };
        pages.insert("views".into(), page);
    }
    let mut parts = vec![InfoPart::Rows {
        title: None,
        rows: facts,
    }];
    if !rows.is_empty() {
        parts.push(InfoPart::Rows {
            title: Some("Tables".into()),
            rows,
        });
    }
    Ok(FormatInfo {
        format: String::new(),
        title: "SQLite database".into(),
        parts,
        pages,
        media: None,
    })
}

/// One line of the schema: a table, an index, a view or a trigger.
struct Object {
    kind: String,
    name: String,
    /// The table it belongs to.
    table: String,
    /// The first page of its tree. None for a view, a trigger and a virtual table.
    root: u32,
    sql: String,
    /// `sql` is not the whole statement.
    is_cut: bool,
}

/// What is kept of the schema.
#[derive(Default)]
struct Schema {
    /// The first [`MAX_TABLES`].
    tables: Vec<Object>,
    other_tables: Names,
    views: Vec<Object>,
    view_count: u64,
    /// Views were left out of `views`.
    views_cut: bool,
    /// The indexes and triggers.
    rest: Vec<Object>,
    rest_cut: bool,
    /// Every record was read.
    complete: bool,
}

impl Schema {
    fn read(database: &mut Database) -> Result<Self, Malformed> {
        let mut schema = Self::default();
        let mut room = MAX_SCHEMA;
        let mut reached = true;
        let ended = database.rows(1, COUNT_BUDGET, |database, mut cell| {
            match object(database, &mut cell)? {
                Some(object) => schema.keep(object, &mut room),
                None => reached = false,
            }
            Ok(true)
        })?;
        schema.complete = ended && reached;
        Ok(schema)
    }

    /// Keep `object` if `room` has place for it, and count it in any case.
    fn keep(&mut self, mut object: Object, room: &mut usize) {
        // Names SQLite keeps for its own tables.
        if object.name.starts_with("sqlite_") {
            return;
        }
        if object.kind == "table" && self.tables.len() == MAX_TABLES {
            self.other_tables.push(object.name.as_bytes());
            return;
        }
        let texts = [&object.kind, &object.name, &object.table, &object.sql];
        let size =
            std::mem::size_of::<Object>() + texts.map(|text| text.capacity()).iter().sum::<usize>();
        match object.kind.as_str() {
            "table" => {
                // There are few of these, and each needs its row.
                if !take(room, size) {
                    object.name = clip(&object.name, false);
                    object.table = String::new();
                    object.sql = "…".into();
                    object.is_cut = true;
                }
                self.tables.push(object);
            }
            "view" => {
                self.view_count += 1;
                if take(room, size) {
                    self.views.push(object);
                } else {
                    self.views_cut = true;
                }
            }
            "index" | "trigger" => {
                if take(room, size) {
                    self.rest.push(object);
                } else {
                    self.rest_cut = true;
                }
            }
            _ => {}
        }
    }
}

/// One record of the schema. None when it was not reached in time.
fn object(database: &mut Database, cell: &mut Cell) -> Result<Option<Object>, Malformed> {
    let Some(fields) = record::fields(database, cell)? else {
        return Ok(None);
    };
    let mut values = Vec::new();
    for field in fields.iter().take(5) {
        values.push(field.read(database, cell, MAX_STATEMENT)?);
    }
    if values
        .iter()
        .take(4)
        .any(|value| matches!(value, Value::Unreached))
    {
        return Ok(None);
    }
    let mut values = values.into_iter();
    let mut text = || match values.next() {
        Some(Value::Text(text, cut)) => text + if cut { "…" } else { "" },
        _ => String::new(),
    };
    let (kind, name, table) = (text(), text(), text());
    let root = match values.next() {
        Some(Value::Integer(root)) => u32::try_from(root).map_err(|_| Malformed)?,
        _ => 0,
    };
    let (sql, is_cut) = match values.next() {
        Some(Value::Text(text, true)) => (text + "…", true),
        Some(Value::Text(text, false)) => (text + ";", false),
        Some(Value::Unreached) => ("…".to_owned(), true),
        _ => (String::new(), false),
    };
    Ok(Some(Object {
        kind,
        name,
        table,
        root,
        sql,
        is_cut,
    }))
}

/// What is shown of one table besides its count.
struct Peek {
    schema: InfoPart,
    columns: Vec<String>,
    all_columns: usize,
    rows: Vec<Vec<Option<InfoCell>>>,
    /// The table has no rows besides these.
    is_all: bool,
}

impl Peek {
    /// Takes what it keeps from `room`, and leaves `reserve` of the read budget.
    fn read(
        database: &mut Database,
        table: &Object,
        all: &Schema,
        reserve: u64,
        room: &mut usize,
    ) -> Result<Self, Malformed> {
        // The table's name stands on the first page and on its own.
        *room = room.saturating_sub(200 + 2 * encoded(&clip(&table.name, false)));
        // A virtual table's statement holds its module's words, not columns.
        let parsed = (table.root != 0 && !table.is_cut)
            .then(|| Columns::parse(&table.sql))
            .flatten();
        let known: &[Column] = parsed.as_ref().map_or(&[], |parsed| &parsed.all);
        let mut for_columns = *room / 4;
        let mut columns: Vec<_> = known
            .iter()
            .take(MAX_COLUMNS)
            .map(|column| clip(&column.name, false))
            .take_while(|name| take(&mut for_columns, encoded(name)))
            .collect();
        *room -= *room / 4 - for_columns;
        let own = all
            .rest
            .iter()
            .filter(|object| object.table.eq_ignore_ascii_case(&table.name));
        let own = std::iter::once(table).chain(own);
        let is_cut = all.rest_cut || !all.complete;
        let mut for_schema = *room / 2;
        let schema = statements(own, is_cut, &mut for_schema);
        *room -= *room / 2 - for_schema;

        let mut rows = Vec::new();
        let mut is_all = false;
        if let Some(parsed) = &parsed {
            let stored = parsed.stored(parsed.without_rowid);
            let mut understood = true;
            is_all = database.rows(table.root, reserve, |database, mut cell| {
                let fields = record::fields(database, &mut cell)?;
                // The rows themselves can show that the statement was misread.
                understood = cell.rowid.is_none() == parsed.without_rowid
                    && fields
                        .as_ref()
                        .is_none_or(|fields| fields.len() <= stored.len());
                if !understood {
                    return Ok(false);
                }
                let mut row: Vec<_> = known[..columns.len()].iter().map(unstored).collect();
                for (at, &place) in stored.iter().enumerate() {
                    let Some(shown_cell) = row.get_mut(place) else {
                        continue;
                    };
                    let value = match &fields {
                        // Four bytes are the longest character in any encoding.
                        Some(fields) => match fields.get(at) {
                            Some(field) => field.read(database, &mut cell, 4 * MAX_CHARS as u64)?,
                            None => continue,
                        },
                        None => Value::Unreached,
                    };
                    *shown_cell = match (value, cell.rowid) {
                        (Value::Null, Some(rowid)) if known[place].is_rowid => {
                            shown(Value::Integer(rowid))
                        }
                        (value, _) => shown(value),
                    };
                }
                if !take(room, encoded(&row)) {
                    return Ok(false);
                }
                rows.push(row);
                Ok(rows.len() < MAX_ROWS)
            })?;
            if !understood {
                rows.clear();
                columns.clear();
            }
        }
        Ok(Self {
            schema,
            all_columns: if columns.is_empty() { 0 } else { known.len() },
            columns,
            rows,
            is_all,
        })
    }
}

/// What a row shows for a column that it holds no value for.
fn unstored(column: &Column) -> Option<InfoCell> {
    if column.is_virtual {
        return Some(InfoCell::Text("<computed>".into()));
    }
    shown(match &column.added {
        Added::Null => Value::Null,
        Added::Integer(number) => Value::Integer(*number),
        Added::Real(number) => Value::Real(*number),
        Added::Text(text) => Value::Text(text.clone(), false),
        Added::Blob(len) => Value::Blob(*len),
        Added::Expression => return Some(InfoCell::Text("<default>".into())),
    })
}

/// The statements that made `objects`, a line of them each. `cut` says that
/// there are more objects.
fn statements<'a>(
    objects: impl Iterator<Item = &'a Object>,
    mut cut: bool,
    room: &mut usize,
) -> InfoPart {
    let mut items = Vec::new();
    let mut total = 0;
    for object in objects {
        cut |= object.is_cut;
        for line in object.sql.lines().filter(|line| !line.trim().is_empty()) {
            total += 1;
            // Once a line did not fit, only count.
            if items.len() as u64 + 1 == total {
                let line = display(line.replace('\t', "  ").as_bytes());
                if take(room, encoded(&line)) {
                    items.push(line);
                }
            }
        }
    }
    InfoPart::List {
        title: Some("Schema".into()),
        total: (!cut && total > items.len() as u64).then_some(total),
        items,
        cut,
    }
}

fn shown(value: Value) -> Option<InfoCell> {
    let text = match value {
        Value::Null => return None,
        // Past 2^53 a client's numbers skip some, so the digits go as text.
        Value::Integer(number) if number.unsigned_abs() <= 1 << 53 => {
            return Some(InfoCell::Number(number.into()))
        }
        Value::Integer(number) => number.to_string(),
        Value::Real(number) => match serde_json::Number::from_f64(number) {
            Some(number) => return Some(InfoCell::Number(number)),
            // SQLite reads what is not a number as null.
            None if number.is_nan() => return None,
            None if number > 0.0 => "Infinity".into(),
            None => "-Infinity".into(),
        },
        Value::Text(text, cut) => clip(&text, cut),
        Value::Blob(len) => format!("<blob, {len} bytes>"),
        Value::Unreached => "…".into(),
    };
    Some(InfoCell::Text(text))
}

/// A text's start on one line. `cut` says that `text` is not all of it.
fn clip(text: &str, cut: bool) -> String {
    let end = text.char_indices().nth(MAX_CHARS).map(|(at, _)| at);
    let mut start = display(
        text[..end.unwrap_or(text.len())]
            .replace("\r\n", " ")
            .replace(['\n', '\r', '\t'], " ")
            .as_bytes(),
    );
    if cut || end.is_some() {
        start.push('…');
    }
    start
}

fn at_least(complete: bool, quantity: String) -> String {
    if complete {
        quantity
    } else {
        format!("at least {quantity}")
    }
}

fn quantity(count: u64, what: &str) -> String {
    format!("{count} {what}{}", if count == 1 { "" } else { "s" })
}

/// What a value takes in the reply, its comma included.
fn encoded(value: &impl Serialize) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len().saturating_add(1))
}

/// Take `len` from `room`, if it is there.
fn take(room: &mut usize, len: usize) -> bool {
    match room.checked_sub(len) {
        Some(left) => {
            *room = left;
            true
        }
        None => false,
    }
}

#[cfg(test)]
#[path = "../../tests/support/sqlite_fixture.rs"]
mod sqlite_fixture;

#[cfg(test)]
mod tests {
    use super::*;

    fn read_bytes(bytes: Vec<u8>, count_time: Duration) -> Result<FormatInfo, Malformed> {
        read_within(
            &mut Source::new(std::io::Cursor::new(bytes)).unwrap(),
            count_time,
        )
    }

    fn read_part(bytes: Vec<u8>, budget: u64) -> FormatInfo {
        let mut source = Source::new(std::io::Cursor::new(bytes)).unwrap();
        source.left = budget;
        read_within(&mut source, COUNT_TIME).unwrap()
    }

    fn value<'i>(info: &'i FormatInfo, part: usize, label: &str) -> &'i str {
        let InfoPart::Rows { rows, .. } = &info.parts[part] else {
            unreachable!()
        };
        let row = rows.iter().find(|row| row.label == label);
        &row.unwrap_or_else(|| panic!("{label}: {rows:?}")).value
    }

    /// The `total` and the `cut` of a page's part.
    fn left_out(info: &FormatInfo, page: &str, part: usize) -> (Option<u64>, bool) {
        match &info.pages[page].parts[part] {
            InfoPart::List { total, cut, .. } | InfoPart::Table { total, cut, .. } => {
                (*total, *cut)
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_count_that_runs_out_of_time_says_at_least() {
        let bytes = sqlite_fixture::with_rows(512, 10_000);
        for (time, expected, rest) in [
            (COUNT_TIME, "10000 rows", (Some(10_000), false)),
            (Duration::ZERO, "at least 50 rows", (None, true)),
        ] {
            let info = read_bytes(bytes.clone(), time).unwrap();
            assert_eq!(value(&info, 1, "numbers"), expected);
            assert_eq!(left_out(&info, "table-1", 2), rest);
        }
        // Rows that were all shown need no counting.
        let few = read_bytes(sqlite_fixture::with_rows(512, 10), Duration::ZERO).unwrap();
        assert_eq!(value(&few, 1, "numbers"), "10 rows");
        assert_eq!(left_out(&few, "table-1", 2), (None, false));
    }

    #[test]
    fn a_schema_that_is_not_read_to_its_end_says_so() {
        let names: Vec<_> = (0..400).map(|at| format!("t{at}")).collect();
        let mut objects = Vec::new();
        for name in &names {
            objects.push(("view", name.as_str(), "CREATE VIEW v AS SELECT 1"));
            objects.push(("table", name, "CREATE VIRTUAL TABLE t USING m"));
        }
        let bytes = sqlite_fixture::with_schema(4096, &objects);
        let whole = read_part(bytes.clone(), super::super::READ_BUDGET);
        assert_eq!(value(&whole, 0, "Tables"), "400");
        assert_eq!(value(&whole, 0, "Views"), "400 views");
        assert_eq!(value(&whole, 1, "Other tables"), "200 more");
        assert_eq!(left_out(&whole, "views", 0), (None, false));

        // The header, the root and all but the last few pages.
        let budget = |pages: u64| COUNT_BUDGET + 100 + 4096 * pages;
        let most = read_part(bytes.clone(), budget(bytes.len() as u64 / 4096 - 3));
        for (part, label) in [(0, "Tables"), (0, "Views"), (1, "Other tables")] {
            let text = value(&most, part, label);
            assert!(text.starts_with("at least "), "{label}: {text}");
        }
        for page in ["views", "other-tables"] {
            assert_eq!(left_out(&most, page, 0), (None, true), "{page}");
        }
        // An index of the table may stand in what was not read.
        assert_eq!(left_out(&most, "table-1", 1), (None, true));

        let few = read_part(bytes, budget(3));
        assert_eq!(value(&few, 1, "Other tables"), "not all were read");
    }

    #[test]
    fn the_schema_is_kept_only_as_far_as_its_room_goes() {
        const COUNT: usize = 100_000;
        let mut objects = vec![("table", "t", "CREATE VIRTUAL TABLE t USING m")];
        objects.resize(1 + COUNT, ("index", "t", "x"));
        let bytes = sqlite_fixture::with_schema(65536, &objects);
        let mut source = Source::new(std::io::Cursor::new(bytes.clone())).unwrap();
        let mut database = Database::open(&mut source, Instant::now() + CHASE_TIME).unwrap();
        let schema = Schema::read(&mut database).unwrap();
        assert!(schema.complete && schema.rest_cut);
        let kept = schema.rest.len() * std::mem::size_of::<Object>();
        assert!((MAX_SCHEMA / 2..=MAX_SCHEMA).contains(&kept), "{kept}");
        let info = read_bytes(bytes, COUNT_TIME).unwrap();
        assert_eq!(left_out(&info, "table-1", 1), (None, true));
    }

    #[test]
    fn a_row_whose_header_is_not_reached_in_time_is_shown_as_such() {
        let names: Vec<_> = (0..1200).map(|at| format!("c{at}")).collect();
        let sql = format!("CREATE TABLE t ({})", names.join(", "));
        // A header's own length in two bytes, then a null for each column.
        let mut row = vec![0; 1202];
        row[..2].copy_from_slice(&[0x89, 0x32]);
        let bytes = sqlite_fixture::with_table(512, &sql, false, &[row]);
        let mut source = Source::new(std::io::Cursor::new(bytes)).unwrap();
        let mut database = Database::open(&mut source, Instant::now() + CHASE_TIME).unwrap();
        let schema = Schema::read(&mut database).unwrap();
        for (late, cell) in [(false, None), (true, Some(InfoCell::Text("…".into())))] {
            if late {
                database.chase_until = Instant::now();
            }
            let mut room = MAX_INFO_BYTES;
            let table = &schema.tables[0];
            let peek = Peek::read(&mut database, table, &schema, 0, &mut room).unwrap();
            assert_eq!(peek.rows, [vec![cell; MAX_COLUMNS]]);
        }
    }

    #[test]
    fn a_statement_that_was_cut_gives_no_first_rows() {
        for (len, shown) in [(1000, true), (MAX_STATEMENT as usize, false)] {
            let comment = "x".repeat(len);
            let sql =
                format!("CREATE TABLE t (a, b, /* {comment} */ PRIMARY KEY (b)) WITHOUT ROWID");
            // Its key first: a text of one letter each.
            let bytes = sqlite_fixture::with_table(4096, &sql, true, &[b"\x03\x0f\x0fBA".into()]);
            let info = read_bytes(bytes, COUNT_TIME).unwrap();
            assert_eq!(value(&info, 1, "t"), "1 row");
            let parts = &info.pages["table-1"].parts;
            assert!(matches!(parts[1], InfoPart::List { .. }));
            assert_eq!(parts.len(), if shown { 3 } else { 2 });
            if let Some(InfoPart::Table { rows, .. }) = parts.get(2) {
                let text = |text: &str| Some(InfoCell::Text(text.into()));
                assert_eq!(rows[0], [text("A"), text("B")]);
            }
        }
    }

    #[test]
    fn rows_that_contradict_the_statement_are_not_shown() {
        let row = b"\x03\x0f\x0fBA".to_vec();
        for (sql, without_rowid, parts) in [
            ("CREATE TABLE t (a, b)", false, 3),
            ("CREATE TABLE t (a)", false, 2),
            ("CREATE TABLE t (a, b)", true, 2),
        ] {
            let bytes =
                sqlite_fixture::with_table(512, sql, without_rowid, std::slice::from_ref(&row));
            let info = read_bytes(bytes, COUNT_TIME).unwrap();
            assert_eq!(value(&info, 1, "t"), "1 row", "{sql}");
            assert_eq!(info.pages["table-1"].parts.len(), parts, "{sql}");
        }
    }

    #[test]
    fn a_tree_that_goes_too_deep_is_malformed() {
        for (levels, fine) in [(20, true), (21, false)] {
            let mut source =
                Source::new(std::io::Cursor::new(sqlite_fixture::nested(levels))).unwrap();
            let far = Instant::now() + Duration::from_secs(60);
            let mut database = Database::open(&mut source, far).unwrap();
            assert_eq!(database.count(2, far).is_ok(), fine, "{levels}");
            let walked = database.rows(2, 0, |_, _| Ok(true));
            assert_eq!(walked.is_ok(), fine, "{levels}");
        }
    }

    #[test]
    fn any_damage_to_a_database_ends_in_an_answer() {
        let fixture = include_bytes!("../../tests/fixtures/file-info/sqlite/notes.db");
        for at in (0..fixture.len()).step_by(7) {
            for byte in [0, !fixture[at]] {
                let mut bytes = fixture.to_vec();
                bytes[at] = byte;
                let _ = read_bytes(bytes, COUNT_TIME);
            }
        }
        // The header says how many pages there are, so every cut shows.
        for len in (0..fixture.len()).step_by(97) {
            let cut = read_bytes(fixture[..len].to_vec(), COUNT_TIME);
            assert_eq!(cut, Err(Malformed), "cut at {len}");
        }
    }
}
