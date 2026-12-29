//! `herdr file`: read a file's info without a server.

use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::time::Instant;

use serde::Serialize;
use serde_json::value::RawValue;

use crate::api::schema::{FileInfoDiagnostic, FormatInfo, InfoCell, InfoPart, TreeContents};
use crate::file_info::{self, helper, TreeEncoding};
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
    match read(Path::new(path), json) {
        Ok(info) => {
            if json {
                println!("{}", json_info(info)?);
            } else {
                print!("{}", readable(&info));
            }
            Ok(0)
        }
        Err((code, message, diagnostic)) => {
            if json {
                let error = serde_json::json!({"error": {"code": code, "message": message}});
                println!("{error}");
            } else if let Some(data) = diagnostic {
                eprintln!("{message} (line {}: {})", data.line, data.reason);
            } else {
                eprintln!("{message}");
            }
            Ok(1)
        }
    }
}

fn json_info(info: FormatInfo) -> serde_json::Result<String> {
    let [InfoPart::Tree {
        title,
        contents: TreeContents::Text { text },
        cut,
    }] = info.parts.as_slice()
    else {
        return serde_json::to_string(&info);
    };
    // Tree readers produce one part. Insert the document directly so that a
    // JSON map never sorts its keys or drops a repeated one.
    #[derive(Serialize)]
    struct Tree<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: &'a Option<String>,
        value: &'a RawValue,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        cut: bool,
    }
    #[derive(Serialize)]
    struct Info<'a> {
        format: &'a str,
        title: &'a str,
        parts: [Tree<'a>; 1],
    }
    serde_json::to_string(&Info {
        format: &info.format,
        title: &info.title,
        parts: [Tree {
            kind: "tree",
            title,
            value: serde_json::from_str(text)?,
            cut: *cut,
        }],
    })
}

type ReadError = (&'static str, &'static str, Option<FileInfoDiagnostic>);

fn read(path: &Path, cli: bool) -> Result<FormatInfo, ReadError> {
    let deadline = Instant::now() + helper::TIME_LIMIT;
    let refused = |_| ("file_refused", "the file could not be read", None);
    let metadata = std::fs::metadata(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => ("file_gone", "there is no such file", None),
        _ => refused(error),
    })?;
    if !metadata.is_file() {
        return Err((
            "file_refused",
            "the path does not name a regular file",
            None,
        ));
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
        .or_else(|| {
            crate::api::named_files::sniff_media_format(&head, path, size, |buf, at| {
                read_at(buf, at).ok()
            })
        })
        .filter(|format| file_info::package::has_manifest(format, &file, size) != Some(false))
        .ok_or(("info_unavailable", "no format reader takes this file", None))?;
    let tree = if cli {
        TreeEncoding::Raw
    } else {
        TreeEncoding::Legacy
    };
    let told = helper::turn(deadline)
        .and_then(|turn| helper::info(&turn, format, helper::Input::File(file), deadline, tree))
        .map_err(|refusal| (refusal.code(), refusal.message(), None))?;
    told.info
        .map_err(|refusal| (refusal.code(), refusal.message(), told.diagnostic))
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
        InfoPart::Tree { contents, cut, .. } => {
            match contents {
                TreeContents::Value { value } => text.push_str(&format!("{value:#}\n")),
                TreeContents::Text { text: json } => text.push_str(&format!("{json}\n")),
            }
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
