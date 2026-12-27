use std::collections::HashSet;
use std::path::Path;

use serde::Deserialize;
use serde_json::value::RawValue;

use super::super::written::millis;
use super::parsed::{ParsedPicture, ParsedPrompt, ParsedSource};

#[derive(Deserialize)]
struct Line<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    timestamp: Option<&'a str>,
    #[serde(borrow)]
    payload: Message<'a>,
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    role: &'a str,
    #[serde(borrow)]
    content: Vec<Block<'a>>,
}

#[derive(Deserialize)]
struct Block<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    text: Option<String>,
    #[serde(borrow)]
    image_url: Option<&'a RawValue>,
}

pub(crate) fn parse_line(line: &[u8], line_offset: u64, _record: &Path) -> Option<ParsedPrompt> {
    let item: Line<'_> = serde_json::from_slice(line).ok()?;
    let mut message = item.payload;
    if item.kind != "response_item" || message.kind != "message" || message.role != "user" {
        return None;
    }

    let words = message.content.pop()?;
    if words.kind != "input_text" {
        return None;
    }
    let text = words.text?;
    let cleaned = crate::prompt_trail::clean(&text);
    if cleaned.is_empty()
        || crate::prompt_trail::codex_injected(&cleaned)
        || cleaned.starts_with("<send_user_message_question_reply")
    {
        return None;
    }
    let (wrappers, trailing) = message.content.as_chunks::<3>();
    if !trailing.is_empty() {
        return None;
    }
    let mut numbers = HashSet::new();
    let mut pictures = Vec::new();
    for [open, image, close] in wrappers {
        if open.kind != "input_text"
            || image.kind != "input_image"
            || close.kind != "input_text"
            || close.text.as_deref() != Some("</image>")
        {
            return None;
        }
        let tag = open
            .text
            .as_deref()?
            .strip_prefix("<image name=[Image #")?
            .strip_suffix('>')?;
        let (digits, attributes) = tag.split_once(']')?;
        if !attributes.is_empty() && !attributes.starts_with(" path=") {
            return None;
        }
        let number = digits.parse::<u32>().ok()?;
        if number == 0 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        // A conflicting label leaves the prompt useful only as a neighbour.
        if !numbers.insert(number) {
            pictures.clear();
            break;
        }
        if let Some(picture) = picture(image.image_url?, number, line, line_offset) {
            pictures.push(picture);
        }
    }
    Some(ParsedPrompt {
        upload_count: 0,
        text,
        time_ms: item.timestamp.and_then(millis),
        pictures,
    })
}

fn picture(raw: &RawValue, number: u32, line: &[u8], line_offset: u64) -> Option<ParsedPicture> {
    // Keep the original spelling: the open will read this span straight from the record.
    let url = raw.get().strip_prefix("\"data:")?.strip_suffix('"')?;
    let (media_type, data) = url.split_once(";base64,")?;
    let subtype = media_type.strip_prefix("image/")?;
    if subtype.is_empty()
        || !subtype
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
    {
        return None;
    }
    if data.is_empty() || data.contains('\\') {
        return None;
    }
    let start = (data.as_ptr() as usize).checked_sub(line.as_ptr() as usize)?;
    let offset = line_offset.checked_add(start as u64)?;
    Some(ParsedPicture {
        number: Some(number),
        media_type: media_type.to_owned(),
        source: ParsedSource::Inline {
            offset,
            len: data.len() as u64,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u64 = 500;

    fn parse(line: &str) -> Option<ParsedPrompt> {
        parse_line(line.as_bytes(), START, Path::new("rollout.jsonl"))
    }

    fn data<'a>(line: &'a str, picture: &ParsedPicture) -> &'a str {
        let ParsedSource::Inline { offset, len } = picture.source else {
            panic!("expected inline bytes");
        };
        let start = (offset - START) as usize;
        &line[start..start + len as usize]
    }

    #[test]
    fn reads_a_numbered_picture_and_keeps_the_typed_label() {
        let line = r#"{"timestamp":"1970-01-01T00:00:05.678Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<image name=[Image #7] path=\"/sample/星.png\">"},{"type":"input_image","image_url":"data:image/png;base64,YWJj"},{"type":"input_text","text":"</image>"},{"type":"input_text","text":"[Image #7]  Find the comet"}]}}"#;
        let prompt = parse(line).unwrap();
        assert_eq!(prompt.text, "[Image #7]  Find the comet");
        assert_eq!(prompt.time_ms, Some(5678));
        assert_eq!(prompt.pictures.len(), 1);
        let picture = &prompt.pictures[0];
        assert_eq!(picture.number, Some(7));
        assert_eq!(picture.media_type, "image/png");
        assert_eq!(data(line, picture), "YWJj");
    }

    fn message(content: &str) -> String {
        format!(
            r#"{{"type":"response_item","payload":{{"type":"message","role":"user","content":[{content}]}}}}"#
        )
    }

    fn wrapped(number: u32, url: &str) -> String {
        format!(
            r#"{{"type":"input_text","text":"<image name=[Image #{number}]>"}},{{"type":"input_image","image_url":"{url}"}},{{"type":"input_text","text":"</image>"}}"#
        )
    }

    #[test]
    fn keeps_picture_order_and_each_absolute_byte_range() {
        let line = message(&format!(
            r#"{},{},{{"type":"input_text","text":"[Image #3] [Image #1] Compare"}}"#,
            wrapped(3, "data:image/jpeg;base64,eHl6"),
            wrapped(1, "data:image/webp;base64,QUJDRA=="),
        ));
        let prompt = parse(&line).unwrap();
        assert_eq!(prompt.text, "[Image #3] [Image #1] Compare");
        assert_eq!(prompt.pictures.len(), 2);
        let first = &prompt.pictures[0];
        let second = &prompt.pictures[1];
        assert_eq!((first.number, data(&line, first)), (Some(3), "eHl6"));
        assert_eq!((second.number, data(&line, second)), (Some(1), "QUJDRA=="));
        assert_eq!(second.media_type, "image/webp");
    }

    #[test]
    fn keeps_text_only_neighbours() {
        let line = message(r#"{"type":"input_text","text":"Next\nchart"}"#);
        let prompt = parse(&line).unwrap();
        assert_eq!(prompt.text, "Next\nchart");
        assert_eq!(prompt.time_ms, None);
        assert!(prompt.pictures.is_empty());
    }

    #[test]
    fn skips_non_image_and_escaped_data_without_renumbering() {
        let line = message(&format!(
            r#"{},{},{},{{"type":"input_text","text":"Inspect the samples"}}"#,
            wrapped(1, "data:text/plain;base64,Zm9v"),
            wrapped(2, r"data:image/png;base64,\/w=="),
            wrapped(3, "data:image/png;base64,Zg=="),
        ));
        let prompt = parse(&line).unwrap();
        assert_eq!(prompt.pictures.len(), 1);
        assert_eq!(prompt.pictures[0].number, Some(3));
        assert_eq!(data(&line, &prompt.pictures[0]), "Zg==");
    }

    #[test]
    fn ignores_events_other_roles_injected_context_and_malformed_lines() {
        let line = message(r#"{"type":"input_text","text":"Count stars"}"#);
        assert!(parse(r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"local_image","path":"/sample/a.png"}]}}}"#).is_none());
        assert!(parse(&line.replace("response_item", "event_msg")).is_none());
        assert!(parse(&line.replace("user", "assistant")).is_none());
        assert!(parse(&line[..line.len() - 1]).is_none());
        assert!(parse(&line.replace("Count stars", "<environment_context>")).is_none());
        assert!(
            parse(&line.replace("Count stars", "<send_user_message_question_reply>")).is_none()
        );
    }

    #[test]
    fn conflicting_numbers_in_one_message_cannot_name_a_picture() {
        let line = message(&format!(
            r#"{},{},{{"type":"input_text","text":"[Image #1] Which moon?"}}"#,
            wrapped(1, "data:image/png;base64,YQ=="),
            wrapped(1, "data:image/png;base64,Yg=="),
        ));
        assert!(parse(&line).unwrap().pictures.is_empty());
    }
}
