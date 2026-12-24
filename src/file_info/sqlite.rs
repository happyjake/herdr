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
use columns::{Added, Columns};
use pages::{Database, Encoding};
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

pub(super) fn matches(head: &[u8]) -> bool {
    head.starts_with(pages::MAGIC)
}

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    read_within(source, COUNT_TIME)
}

fn read_within(source: &mut Source, count_time: Duration) -> Result<FormatInfo, Malformed> {
    let start = Instant::now();
    let mut database = Database::open(source, start + CHASE_TIME)?;
    let objects = objects(&mut database)?;
    let tables: Vec<_> = objects
        .iter()
        .filter(|object| object.kind == "table")
        .collect();
    let views: Vec<_> = objects
        .iter()
        .filter(|object| object.kind == "view")
        .collect();
    let shown = &tables[..tables.len().min(MAX_TABLES)];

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
            &objects,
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
        let value = if table.root == 0 {
            "virtual table".to_owned()
        } else {
            let now = Instant::now();
            let share = count_until.saturating_duration_since(now) / (shown.len() - at) as u32;
            let (counted, complete) = database.count(table.root, now + share)?;
            let count = counted.max(peek.rows.len() as u64);
            total = (count > peek.rows.len() as u64).then_some(count);
            let least = if complete { "" } else { "at least " };
            format!("{least}{}", quantity(count, "row"))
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
                cut: false,
            });
        }
        let key = format!("table-{}", at + 1);
        rows.push(InfoRow::new(title.clone(), value).to(&key));
        pages.insert(key, InfoPage { title, parts });
    }
    if tables.len() > shown.len() {
        let mut names = Names::default();
        for table in &tables[shown.len()..] {
            names.push(table.name.as_bytes());
        }
        let more = format!("{} more", tables.len() - shown.len());
        rows.push(InfoRow::new("Other tables", more).to("other-tables"));
        pages.insert(
            "other-tables".into(),
            InfoPage {
                title: "Other tables".into(),
                parts: vec![names.into_list(None)],
            },
        );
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
    facts.push(InfoRow::new("Tables", tables.len().to_string()));
    if !views.is_empty() {
        facts.push(InfoRow::new("Views", quantity(views.len() as u64, "view")).to("views"));
        let page = InfoPage {
            title: "Views".into(),
            parts: vec![schema(views.into_iter(), &mut room)],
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
}

fn objects(database: &mut Database) -> Result<Vec<Object>, Malformed> {
    let mut objects = Vec::new();
    database.rows(1, 0, |database, mut cell| {
        let fields = record::fields(database, &mut cell)?;
        let mut values = Vec::new();
        for field in fields.iter().take(5) {
            values.push(field.read(database, &mut cell, MAX_STATEMENT)?);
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
        let sql = match values.next() {
            Some(Value::Text(text, cut)) => text + if cut { "…" } else { ";" },
            _ => String::new(),
        };
        // Names SQLite keeps for its own tables.
        if !name.starts_with("sqlite_") {
            objects.push(Object {
                kind,
                name,
                table,
                root,
                sql,
            });
        }
        Ok(true)
    })?;
    Ok(objects)
}

/// What is shown of one table besides its count.
struct Peek {
    schema: InfoPart,
    columns: Vec<String>,
    all_columns: usize,
    rows: Vec<Vec<Option<InfoCell>>>,
}

impl Peek {
    /// Takes what it keeps from `room`, and leaves `reserve` of the read budget.
    fn read(
        database: &mut Database,
        table: &Object,
        objects: &[Object],
        reserve: u64,
        room: &mut usize,
    ) -> Result<Self, Malformed> {
        // The table's name stands on the first page and on its own.
        *room = room.saturating_sub(200 + 2 * encoded(&clip(&table.name, false)));
        // A virtual table's statement holds its module's words, not columns.
        let parsed = Columns::parse(if table.root == 0 { "" } else { &table.sql });
        let mut for_columns = *room / 4;
        let columns: Vec<_> = parsed
            .all
            .iter()
            .take(MAX_COLUMNS)
            .map(|column| clip(&column.name, false))
            .take_while(|name| take(&mut for_columns, encoded(name)))
            .collect();
        *room -= *room / 4 - for_columns;
        let own = objects
            .iter()
            .filter(|object| std::ptr::eq(*object, table))
            .chain(objects.iter().filter(|object| {
                matches!(object.kind.as_str(), "index" | "trigger")
                    && object.table.eq_ignore_ascii_case(&table.name)
            }));
        let mut for_schema = *room / 2;
        let schema = schema(own, &mut for_schema);
        *room -= *room / 2 - for_schema;

        let mut rows = Vec::new();
        if table.root != 0 {
            database.rows(table.root, reserve, |database, mut cell| {
                let by_key = cell.rowid.is_none();
                let fields = record::fields(database, &mut cell)?;
                let mut row: Vec<_> = parsed.all[..columns.len()]
                    .iter()
                    .map(|column| match &column.added {
                        _ if column.is_virtual => Some(InfoCell::Text("<computed>".into())),
                        Added::Null => None,
                        Added::Integer(number) => shown(Value::Integer(*number)),
                        Added::Real(number) => shown(Value::Real(*number)),
                        Added::Text(text) => shown(Value::Text(text.clone(), false)),
                    })
                    .collect();
                for (place, field) in parsed.stored(by_key).into_iter().zip(fields) {
                    let Some(shown_cell) = row.get_mut(place) else {
                        continue;
                    };
                    // Four bytes are the longest character in any encoding.
                    let value = field.read(database, &mut cell, 4 * MAX_CHARS as u64)?;
                    *shown_cell = match (value, cell.rowid) {
                        (Value::Null, Some(rowid)) if parsed.all[place].is_rowid => {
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
        }
        Ok(Self {
            schema,
            columns,
            all_columns: parsed.all.len(),
            rows,
        })
    }
}

/// The statements that made `objects`, a line of them each.
fn schema<'a>(objects: impl Iterator<Item = &'a Object>, room: &mut usize) -> InfoPart {
    let mut items = Vec::new();
    let mut total = 0;
    let lines = objects
        .flat_map(|object| object.sql.lines())
        .filter(|line| !line.trim().is_empty());
    for line in lines {
        total += 1;
        // Once a line did not fit, only count.
        if items.len() as u64 + 1 == total {
            let line = display(line.replace('\t', "  ").as_bytes());
            if take(room, encoded(&line)) {
                items.push(line);
            }
        }
    }
    InfoPart::List {
        title: Some("Schema".into()),
        total: (total > items.len() as u64).then_some(total),
        items,
        cut: false,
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

    #[test]
    fn a_count_that_runs_out_of_time_says_at_least() {
        let bytes = sqlite_fixture::with_rows(512, 10_000);
        for (time, value) in [
            (COUNT_TIME, "10000 rows"),
            (Duration::ZERO, "at least 50 rows"),
        ] {
            let info = read_bytes(bytes.clone(), time).unwrap();
            let InfoPart::Rows { rows, .. } = &info.parts[1] else {
                unreachable!()
            };
            assert_eq!(rows[0].value, value);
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
