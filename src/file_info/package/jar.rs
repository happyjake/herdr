//! Java archives that say what they are in a manifest.

use super::{content, contents, display, info, walk, Found, Malformed, Source};
use crate::api::schema::{FormatInfo, InfoRow};

/// The rows, each with the names its value may have, the best one first.
const ROWS: &[(&str, &[&str])] = &[
    (
        "Name",
        &["Implementation-Title", "Bundle-Name", "Specification-Title"],
    ),
    (
        "Version",
        &[
            "Implementation-Version",
            "Bundle-Version",
            "Specification-Version",
        ],
    ),
    ("Main class", &["Main-Class"]),
    ("Module", &["Automatic-Module-Name"]),
    ("Created by", &["Created-By"]),
];

pub(super) fn is_manifest(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"META-INF/MANIFEST.MF")
}

pub(in crate::file_info) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let mut manifest = None;
    let total = walk(source, |entry, place| {
        if is_manifest(entry.stored) {
            manifest = Some(Found::new(entry, place)?);
        }
        Ok(())
    })?;
    let manifest = content(source, manifest.ok_or(Malformed)?)?;
    let mut rows = rows(&manifest);
    rows.push(contents(total));
    Ok(info("Java archive", rows))
}

/// The manifest's own section, which ends at the first empty line. A value
/// goes on in the next line when that starts with a space.
fn rows(manifest: &[u8]) -> Vec<InfoRow> {
    let mut values: Vec<Option<Vec<u8>>> = vec![None; ROWS.iter().map(|row| row.1.len()).sum()];
    let names = || ROWS.iter().flat_map(|row| row.1);
    let mut current = None;
    for line in manifest.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            break;
        }
        if let Some(more) = line.strip_prefix(b" ") {
            if let Some(value) = current.and_then(|at: usize| values[at].as_mut()) {
                value.extend(more);
            }
            continue;
        }
        let colon = line.iter().position(|&byte| byte == b':');
        let (name, value) = line.split_at(colon.unwrap_or(line.len()));
        current = names().position(|known| name.eq_ignore_ascii_case(known.as_bytes()));
        if let Some(at) = current {
            let value = value.strip_prefix(b":").unwrap_or(value);
            values[at] = Some(value.strip_prefix(b" ").unwrap_or(value).to_owned());
        }
    }
    let mut values = values.into_iter();
    ROWS.iter()
        .filter_map(|(label, names)| {
            // Every value is taken, so that the next row starts at its own.
            let best = values.by_ref().take(names.len()).fold(None, Option::or)?;
            Some(InfoRow::new(*label, display(&best)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(manifest: &str) -> Vec<String> {
        rows(manifest.as_bytes())
            .iter()
            .map(|row| format!("{}: {}", row.label, row.value))
            .collect()
    }

    #[test]
    fn the_best_name_of_each_row_is_told_from_the_first_section() {
        let manifest = "Manifest-Version: 1.0\r\n\
            Specification-Version: 1\r\n\
            Bundle-Version: 2.0.1\r\n\
            main-class: com.example.\r\n Main\r\n\
            Unknown: a\r\n b\r\n\
            Created-By:\r\n\
            \r\n\
            Name: com/example/\r\n\
            Implementation-Title: Another\r\n";
        assert_eq!(
            told(manifest),
            [
                "Version: 2.0.1",
                "Main class: com.example.Main",
                "Created by: ",
            ]
        );
        assert!(told("").is_empty());
        assert!(told(" goes on from nothing").is_empty());
    }
}
