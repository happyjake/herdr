//! `herdr file`: read a file's info without a server.

use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::time::Instant;

use crate::api::schema::{FormatInfo, InfoCell, InfoPart};
use crate::file_info::{self, helper};
use crate::platform::named_file;

const USAGE: &str = "usage: herdr file info <path> [--json]";

pub(super) fn run_file_command(args: &[String]) -> std::io::Result<i32> {
    let (path, json) = match args {
        [command, path] if command == "info" && !path.starts_with('-') => (path, false),
        [command, path, flag]
            if command == "info" && flag == "--json" && !path.starts_with('-') =>
        {
            (path, true)
        }
        [command, flag, path]
            if command == "info" && flag == "--json" && !path.starts_with('-') =>
        {
            (path, true)
        }
        _ => {
            eprintln!("{USAGE}");
            return Ok(2);
        }
    };
    match read(Path::new(path)) {
        Ok(info) => {
            if json {
                println!("{}", serde_json::to_string(&info)?);
            } else {
                print!("{}", readable(&info));
            }
            Ok(0)
        }
        Err((code, message)) => {
            if json {
                let error = serde_json::json!({"error": {"code": code, "message": message}});
                println!("{error}");
            } else {
                eprintln!("{message}");
            }
            Ok(1)
        }
    }
}

fn read(path: &Path) -> Result<FormatInfo, (&'static str, &'static str)> {
    let deadline = Instant::now() + helper::TIME_LIMIT;
    let refused = |_| ("file_refused", "the file could not be read");
    let metadata = std::fs::metadata(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => ("file_gone", "there is no such file"),
        _ => refused(error),
    })?;
    if !metadata.is_file() {
        return Err(("file_refused", "the path does not name a regular file"));
    }
    let mut file = File::open(path).map_err(refused)?;
    let mut head = Vec::new();
    file.by_ref()
        .take(file_info::HEAD_BYTES as u64)
        .read_to_end(&mut head)
        .map_err(refused)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let size = metadata.len();
    let read_at = |bytes: &mut [u8], at| named_file::read_exact_at(&file, bytes, at);
    let format = file_info::recognize_disk_image(&name, &head, size, read_at)
        .or_else(|| file_info::recognize(&name, &head, size))
        .filter(|format| file_info::package::has_manifest(format, &file, size) != Some(false))
        .ok_or(("info_unavailable", "no format reader takes this file"))?;
    helper::turn(deadline)
        .and_then(|turn| helper::info(&turn, format, helper::Input::File(file), deadline)?.info)
        .map_err(|refusal| (refusal.code(), refusal.message()))
}

fn readable(info: &FormatInfo) -> String {
    let mut text = format!("{}\n", info.title);
    for part in &info.parts {
        push_part(&mut text, part);
    }
    for page in info.pages.values() {
        text.push_str(&format!("\n{}\n", page.title));
        for (index, part) in page.parts.iter().enumerate() {
            // The page's own heading stands over its first part.
            if index > 0 || title(part).is_some() {
                push_part(&mut text, part);
            } else {
                push_body(&mut text, part);
            }
        }
    }
    // Text from the file must not reach the terminal as control sequences.
    text.retain(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'));
    text
}

fn title(part: &InfoPart) -> Option<&str> {
    match part {
        InfoPart::Rows { title, .. }
        | InfoPart::List { title, .. }
        | InfoPart::Tree { title, .. }
        | InfoPart::Table { title, .. } => title.as_deref(),
        InfoPart::Picture { .. } | InfoPart::Unknown => None,
    }
}

fn push_part(text: &mut String, part: &InfoPart) {
    text.push('\n');
    if let Some(title) = title(part) {
        text.push_str(title);
        text.push('\n');
    }
    push_body(text, part);
}

fn push_body(text: &mut String, part: &InfoPart) {
    let more = |shown: usize, total: &Option<u64>, cut: bool| match total {
        Some(total) => format!("  ({shown} of {total})\n"),
        None if cut => format!("  ({shown} shown, and more left out)\n"),
        None => String::new(),
    };
    match part {
        InfoPart::Rows { rows, .. } => {
            let width = rows
                .iter()
                .map(|row| row.label.chars().count())
                .max()
                .unwrap_or(0);
            for row in rows {
                text.push_str(&format!("  {:width$}  {}\n", row.label, row.value));
            }
        }
        InfoPart::List {
            items, total, cut, ..
        } => {
            for item in items {
                text.push_str(&format!("  {item}\n"));
            }
            text.push_str(&more(items.len(), total, *cut));
        }
        InfoPart::Tree { value, cut, .. } => {
            text.push_str(&format!("{value:#}\n"));
            if *cut {
                text.push_str("  (cut)\n");
            }
        }
        InfoPart::Table {
            columns,
            rows,
            total,
            cut,
            ..
        } => {
            text.push_str(&format!("  {}\n", columns.join("\t")));
            for row in rows {
                let cells: Vec<_> = row
                    .iter()
                    .map(|cell| match cell {
                        Some(InfoCell::Text(text)) => text.clone(),
                        Some(InfoCell::Number(number)) => number.to_string(),
                        None => String::new(),
                    })
                    .collect();
                text.push_str(&format!("  {}\n", cells.join("\t")));
            }
            text.push_str(&more(rows.len(), total, *cut));
        }
        InfoPart::Picture { px, alt, .. } => {
            text.push_str(&format!("  [picture, {} × {}: {alt}]\n", px[0], px[1]));
        }
        InfoPart::Unknown => {}
    }
}
