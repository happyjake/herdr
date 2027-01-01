use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::super::written::millis;
use super::parsed::{ParsedPicture, ParsedPrompt, ParsedSource};

#[derive(Deserialize)]
struct Step<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    source: &'a str,
    content: String,
    created_at: Option<&'a str>,
    #[serde(default)]
    media: Vec<Media>,
}

#[derive(Deserialize)]
struct Media {
    mime_type: String,
    uri: Option<String>,
}

pub(crate) fn parse_line(line: &[u8], _line_offset: u64, record: &Path) -> Option<ParsedPrompt> {
    let step: Step<'_> = serde_json::from_slice(line).ok()?;
    if step.kind != "USER_INPUT" || step.source != "USER_EXPLICIT" {
        return None;
    }
    let text = crate::preface::agy::request_text(&step.content).to_owned();
    let mut upload_count = 0;
    let pictures = step
        .media
        .into_iter()
        .filter_map(|media| {
            let (kind, subtype) = media.mime_type.split_once('/')?;
            if !kind.eq_ignore_ascii_case("image") || subtype.is_empty() {
                return None;
            }
            upload_count += 1;
            let path = upload_path(record, media.uri.as_deref()?)?;
            Some(ParsedPicture {
                number: None,
                media_type: media.mime_type,
                source: ParsedSource::Upload { path },
            })
        })
        .collect();
    Some(ParsedPrompt {
        upload_count,
        text,
        time_ms: step.created_at.and_then(millis),
        pictures,
    })
}

fn upload_path(record: &Path, uri: &str) -> Option<PathBuf> {
    if !record.is_absolute() {
        return None;
    }
    let directory = crate::prompt_trail::agy_upload_dir(record)?;
    let spelling = directory.to_str()?;
    // A canonical record path on Windows starts with `\\?\`, and agy's may not.
    let name = uri
        .strip_prefix(spelling)
        .or_else(|| uri.strip_prefix(spelling.strip_prefix(r"\\?\")?))?
        .strip_prefix(std::path::is_separator)?;
    if matches!(name, "" | "." | "..") || name.contains(['/', '\\', ':', '\0']) {
        return None;
    }
    Some(directory.join(name))
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn accepts_only_a_file_directly_under_the_records_uploads() {
        let record =
            Path::new(r"\\?\C:\records\alpha\.system_generated\logs\transcript_full.jsonl");
        let own = PathBuf::from(r"\\?\C:\records\alpha\.user_uploaded\chart.png");
        for uri in [
            r"\\?\C:\records\alpha\.user_uploaded\chart.png",
            r"C:\records\alpha\.user_uploaded\chart.png",
            r"C:\records\alpha\.user_uploaded/chart.png",
        ] {
            assert_eq!(upload_path(record, uri).as_ref(), Some(&own), "{uri}");
        }
        for uri in [
            r"C:\records\beta\.user_uploaded\chart.png",
            r"C:\records\alpha\.user_uploaded-more\chart.png",
            r"C:\records\alpha\.user_uploaded\..\other.png",
            r"C:\records\alpha\.user_uploaded\sub\file.png",
            r"C:\records\alpha\.user_uploaded\chart.png:stream",
            r"C:\records\alpha\.user_uploaded\..",
            r"C:\records\alpha\.user_uploaded\",
        ] {
            assert_eq!(upload_path(record, uri), None, "{uri}");
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;

    const RECORD: &str = "/records/alpha/.system_generated/logs/transcript_full.jsonl";

    fn input(paths: &[&str]) -> Vec<u8> {
        let media: Vec<_> = paths
            .iter()
            .map(|uri| json!({"mime_type":"image/png", "uri":uri}))
            .collect();
        serde_json::to_vec(&json!({
            "type": "USER_INPUT",
            "source": "USER_EXPLICIT",
            "created_at": "1970-01-01T01:01:02+01:00",
            "content": "<USER_REQUEST>\nTrace the orbit\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nHidden",
            "media": media,
        })).unwrap()
    }

    #[test]
    fn unwraps_the_request_and_only_accepts_the_records_own_copy() {
        let copy = "/records/alpha/.user_uploaded/chart.png";
        let line = input(&[copy]);
        let prompt = parse_line(&line, 0, Path::new(RECORD)).unwrap();
        assert_eq!(prompt.text, "Trace the orbit");
        assert_eq!(prompt.time_ms, Some(62_000));
        assert_eq!(prompt.pictures.len(), 1);
        let picture = &prompt.pictures[0];
        assert_eq!(picture.number, None);
        assert_eq!(picture.media_type, "image/png");
        assert!(
            matches!(&picture.source, ParsedSource::Upload { path } if path == Path::new(copy))
        );

        let other = RECORD.replace("alpha", "beta");
        assert!(parse_line(&line, 0, Path::new(&other))
            .unwrap()
            .pictures
            .is_empty());
    }

    #[test]
    fn keeps_only_image_files_directly_under_uploads_in_order() {
        let first = "/records/alpha/.user_uploaded/right.png";
        let last = "/records/alpha/.user_uploaded/left.png";
        let mut line: serde_json::Value = serde_json::from_slice(&input(&[
            first,
            "/records/alpha/.user_uploaded/note.txt",
            "/records/alpha/.user_uploaded/../other.png",
            "/records/alpha/.user_uploaded/sub/file.png",
            "/records/alpha/.user_uploaded-more/chart.png",
            "/records/alpha/.user_uploaded/..",
            last,
        ]))
        .unwrap();
        line["media"][1]["mime_type"] = json!("text/plain");
        let prompt = parse_line(&serde_json::to_vec(&line).unwrap(), 0, Path::new(RECORD)).unwrap();
        let paths: Vec<_> = prompt
            .pictures
            .iter()
            .map(|picture| match &picture.source {
                ParsedSource::Upload { path } => path.as_path(),
                _ => panic!("expected upload"),
            })
            .collect();
        assert_eq!(paths, [Path::new(first), Path::new(last)]);
    }

    #[test]
    fn keeps_explicit_text_without_media_and_ignores_other_steps() {
        let line = r#"{"source":"USER_EXPLICIT","type":"USER_INPUT","content":"<USER_REQUEST>\nNext chart\n</USER_REQUEST>"}"#;
        let read = |s: &str| parse_line(s.as_bytes(), 0, Path::new(RECORD));
        let prompt = read(line).unwrap();
        assert_eq!(prompt.text, "Next chart");
        assert!(prompt.pictures.is_empty());
        assert!(read(&line.replace("USER_EXPLICIT", "SYSTEM")).is_none());
        assert!(read(&line.replace("USER_INPUT", "PLANNER_RESPONSE")).is_none());
        assert!(read("{").is_none());
    }
}
