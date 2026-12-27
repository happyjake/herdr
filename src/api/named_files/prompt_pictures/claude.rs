use std::path::Path;

use serde::Deserialize;
use serde_json::value::RawValue;

use super::super::written::millis;
use super::parsed::{ParsedPicture, ParsedPrompt, ParsedSource};
use crate::prompt_trail::claude_prompt_text;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Line<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    timestamp: Option<&'a str>,
    is_meta: Option<bool>,
    is_sidechain: Option<bool>,
    is_compact_summary: Option<bool>,
    origin: Option<Origin<'a>>,
    message: Option<Message<'a>>,
    image_paste_ids: Option<Vec<u32>>,
    attachment: Option<Queued<'a>>,
}

#[derive(Deserialize)]
struct Origin<'a> {
    kind: &'a str,
}

#[derive(Deserialize)]
struct Message<'a> {
    role: Option<&'a str>,
    #[serde(borrow)]
    content: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Queued<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    command_mode: &'a str,
    origin: Origin<'a>,
    is_meta: Option<bool>,
    #[serde(borrow)]
    prompt: &'a RawValue,
    image_paste_ids: Option<Vec<u32>>,
    timestamp: Option<&'a str>,
}

#[derive(Deserialize)]
struct Block<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    text: Option<String>,
    #[serde(borrow)]
    source: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Source<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    media_type: &'a str,
    // Borrowing a string also rejects every JSON escape.
    data: &'a str,
}

pub(crate) fn parse_line(line: &[u8], line_offset: u64, _record: &Path) -> Option<ParsedPrompt> {
    let row: Line = serde_json::from_slice(line).ok()?;
    if row.is_meta == Some(true)
        || row.is_sidechain == Some(true)
        || row.is_compact_summary == Some(true)
        || row.origin.is_some_and(|o| o.kind != "human")
    {
        return None;
    }
    let (content, ids, at) = match row.kind {
        "user" => {
            let message = row.message?;
            if message.role.is_some_and(|role| role != "user") {
                return None;
            }
            (message.content, row.image_paste_ids, row.timestamp)
        }
        "attachment" => {
            let q = row.attachment?;
            if q.kind != "queued_command"
                || q.command_mode != "prompt"
                || q.origin.kind != "human"
                || q.is_meta == Some(true)
            {
                return None;
            }
            (q.prompt, q.image_paste_ids, row.timestamp.or(q.timestamp))
        }
        _ => return None,
    };
    let mut prompt = ParsedPrompt {
        upload_count: 0,
        text: String::new(),
        time_ms: at.and_then(millis),
        pictures: Vec::new(),
    };
    if content.get().starts_with('"') {
        let text: String = serde_json::from_str(content.get()).ok()?;
        prompt.text = claude_prompt_text(&text)?;
        return Some(prompt);
    }
    let blocks: Vec<Block> = serde_json::from_str(content.get()).ok()?;
    let ids = ids.unwrap_or_default();
    let mut images = 0;
    for block in blocks {
        match block.kind {
            "tool_result" => return None,
            "text" => {
                if !prompt.text.is_empty() {
                    prompt.text.push('\n')
                }
                prompt.text.push_str(&block.text?);
            }
            "image" => {
                let number = ids.get(images).copied();
                images += 1;
                let Some(number) = number else { continue };
                let Some(source) = block
                    .source
                    .and_then(|raw| serde_json::from_str::<Source>(raw.get()).ok())
                else {
                    continue;
                };
                if source.kind != "base64" || !source.media_type.starts_with("image/") {
                    continue;
                }
                let relative = source.data.as_ptr() as usize - line.as_ptr() as usize;
                prompt.pictures.push(ParsedPicture {
                    number: Some(number),
                    media_type: source.media_type.into(),
                    source: ParsedSource::Inline {
                        offset: line_offset.checked_add(relative as u64)?,
                        len: source.data.len() as u64,
                    },
                });
            }
            _ => {}
        }
    }
    if images != ids.len() {
        prompt.pictures.clear()
    }
    if !prompt.text.is_empty() {
        prompt.text = claude_prompt_text(&prompt.text)?;
    }
    Some(prompt)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_skipped_block_does_not_renumber_the_next_slice() {
        let line = br#"{"type":"user","imagePasteIds":[8,11],"message":{"role":"user","content":[
            {"type":"text","text":"sketch"},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"ab\/c"}},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"YWJj"}}
        ]}}"#;
        let prompt = parse_line(line, 99, Path::new("sample.jsonl")).unwrap();
        assert_eq!(prompt.text, "sketch");
        assert_eq!(prompt.pictures.len(), 1);
        assert_eq!(prompt.pictures[0].number, Some(11));
        let ParsedSource::Inline { offset, len } = prompt.pictures[0].source else {
            panic!()
        };
        assert_eq!(
            &line[(offset - 99) as usize..(offset - 99 + len) as usize],
            b"YWJj"
        );
    }

    #[test]
    fn summaries_and_sidechains_are_not_prompts() {
        let mut accepted = Vec::new();
        for flag in ["isSidechain", "isCompactSummary"] {
            let mut row = serde_json::json!({"type":"user","imagePasteIds":[4],"message":{"role":"user",
                "content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":"YWJj"}}]}});
            row[flag] = true.into();
            if parse_line(row.to_string().as_bytes(), 0, Path::new("sample.jsonl")).is_some() {
                accepted.push(flag);
            }
        }
        assert!(accepted.is_empty(), "{accepted:?}");
    }

    #[test]
    fn only_direct_images_on_human_prompts_are_candidates() {
        use serde_json::json;
        let image = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"YWJj"}});
        let mut row =
            json!({"type":"user","message":{"role":"user","content":[image]},"imagePasteIds":[4]});
        let count = |row: &serde_json::Value| {
            parse_line(row.to_string().as_bytes(), 0, Path::new("sample.jsonl"))
                .map_or(0, |p| p.pictures.len())
        };
        assert_eq!(count(&row), 1);
        row["type"] = "api-request-blob".into();
        assert_eq!(count(&row), 0);
        row["type"] = "user".into();
        row["isMeta"] = true.into();
        assert_eq!(count(&row), 0);
        row["isMeta"] = false.into();
        row["message"]["content"] = json!([{"type":"tool_result","content":[image]}]);
        assert_eq!(count(&row), 0);
        row["message"]["content"] = json!([image, image]);
        assert_eq!(count(&row), 0);
    }
}
