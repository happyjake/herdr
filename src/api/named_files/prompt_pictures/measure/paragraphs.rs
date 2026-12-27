use super::*;
use crate::api::schema::ReadFormat;

fn claude_index(words: &str, number: u32) -> Arc<Index> {
    let line = serde_json::json!({
        "type":"user",
        "imagePasteIds":[number],
        "message":{"role":"user","content":[
            {"type":"text","text":words},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":png()}}
        ]}
    });
    prompt_index(PromptTrailAgent::Claude, line)
}

fn prompt_index(agent: PromptTrailAgent, line: serde_json::Value) -> Arc<Index> {
    let home = FixtureHome::new();
    let path = home
        .write("session.jsonl", &format!("{line}\n"))
        .canonicalize()
        .unwrap();
    index_record(agent, path)
}

fn index_record(agent: PromptTrailAgent, path: std::path::PathBuf) -> Arc<Index> {
    let mut audit = Audit::new(None);
    let file = Record::open(&path, &mut audit).unwrap();
    let mut index = Arc::new(Index::new(agent, path, file.identity).unwrap());
    follow(file, &mut Cursor::default(), &mut audit, &mut index, || {
        true
    })
    .unwrap();
    index
}

const PARAGRAPHS: &str = "First line of the message, long enough to matter.\nSecond line follows directly.\n\nA third paragraph after a blank line.";
const DRAWN: &str = "❯ First line of the message, long enough to matter.\n  Second line follows directly.\n\n  A third paragraph after a blank line.\n\n  [Image #2]";

fn check_paragraphs(words: &str) {
    let index = claude_index(words, 2);
    let mut failures = Vec::new();
    for columns in [100, 60, 40] {
        let mut read = window(columns);
        let mut layouts = vec![DRAWN.to_owned()];
        if columns == 40 {
            layouts.push(DRAWN.replace("enough to matter.", "enough\n  to matter."));
        }
        for body in layouts {
            let label = body.lines().count() - 1;
            for format in [ReadFormat::Text, ReadFormat::Ansi] {
                read.format = format;
                let prompt = if format == ReadFormat::Ansi {
                    body.lines()
                        .map(|row| format!("\x1b[48;2;24;32;40m{row}\x1b[0m"))
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    body.clone()
                };
                let text = format!("{prompt}\n  ⎿  [Image #2]\n\n⏺ OK");
                let marks = labels::marks(&index, &text, &read);
                if marks.len() != 2 {
                    failures.push((columns, format, label, marks.len()));
                    continue;
                }
                assert_eq!(marks[0].id, marks[1].id);
                assert!(index.find(&marks[0].id).is_some());
                for (i, mark) in marks.iter().enumerate() {
                    assert_eq!(mark.parts[0].line, label + i);
                    assert_eq!(mark.parts[0].text, "[Image #2]");
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn an_expanded_paste_and_its_separate_picture_share_one_id() {
    check_paragraphs(&format!("\n\n<pasted_content id=\"135c\">\n{PARAGRAPHS}\n\n</pasted_content id=\"135c\">\n\n[Image #2]"));
}

#[test]
fn unwrapped_paragraphs_and_their_picture_share_one_id() {
    check_paragraphs(&format!("{PARAGRAPHS}\n\n[Image #2]"));
}

#[test]
fn a_slash_command_matches_the_command_as_drawn() {
    let index = claude_index("<command-message>review</command-message>\n<command-name>/review</command-name>\n<command-args>[Image #3] words</command-args>", 3);
    let marks = labels::marks(&index, "❯ /review [Image #3] words", &window(60));
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].parts[0].text, "[Image #3]");
}

#[test]
fn a_harness_wrap_can_leave_several_columns_unused() {
    let index = claude_index("Choose an appropriate rendering [Image #12]", 12);
    let first = "❯ Choose an appropriate rendering [Image";
    assert_eq!(first.chars().count(), 40);
    let marks = labels::marks(&index, &format!("{first}\n  #12]"), &window(44));
    assert_eq!(marks.len(), 1);
    assert_eq!(
        serde_json::to_value(&marks[0].parts).unwrap(),
        serde_json::json!([
            {"line":0,"start":34,"end":40,"text":"[Image"},
            {"line":1,"start":2,"end":6,"text":"#12]"}
        ])
    );
}

#[test]
fn a_marker_alone_can_start_a_multiline_prompt() {
    let index = claude_index("Choose [Image #2]", 2);
    let text = "❯\n  Choose [Image #2]\n  ⎿  [Image #2]";
    let marks = labels::marks(&index, text, &window(40));
    assert_eq!(marks.len(), 2);
    assert_eq!(marks[0].id, marks[1].id);
}

#[test]
fn a_single_rule_dialog_does_not_hide_the_first_turn() {
    let index = claude_index("Choose [Image #2]", 2);
    let text = format!(
        "❯ Choose [Image #2]\n{}\n  Allow this action?",
        "─".repeat(44)
    );
    let cache = window::Window::default();
    let mut read = window(44);
    assert_eq!(cache.marks(&index, &text, &read).len(), 1);
    read.truncated = true;
    assert!(cache.marks(&index, &text, &read).is_empty());
    read.has_more = Some(false);
    assert_eq!(cache.marks(&index, &text, &read).len(), 1);
    read.has_more = Some(true);
    assert!(cache.marks(&index, &text, &read).is_empty());
}

#[test]
fn a_dialog_after_a_matching_divider_keeps_the_sent_prompt() {
    let index = claude_index("Choose [Image #2]", 2);
    let rule = "─".repeat(44);
    let text = format!("⏺ Previous answer\n{rule}\n\n❯ Choose [Image #2]\n  ⎿  [Image #2]\n\n{rule}\n  Allow this action?\n  1. Allow\n  2. Cancel");
    assert_eq!(labels::marks(&index, &text, &window(44)).len(), 2);
}

#[test]
fn an_echo_after_blank_rows_still_shares_the_label() {
    let index = claude_index("Choose [Image #2]", 2);
    let text = "❯ Choose [Image #2]\n\n\n  ⎿  [Image #2]\n\n⏺ OK";
    let marks = labels::marks(&index, text, &window(40));
    assert_eq!(marks.len(), 2);
    assert_eq!(marks[0].id, marks[1].id);
}

#[test]
fn a_harness_reminder_is_not_a_picture_prompt() {
    let index = claude_index("<system-reminder> [Image #2]", 2);
    assert!(index.is_empty());
}

#[test]
fn a_padded_blank_row_cannot_wrap_into_a_new_prompt() {
    let home = FixtureHome::new();
    let (index, _, _, _) = record(&home, 4096, 2);
    let mut read = window(40);
    read.format = ReadFormat::Ansi;
    let pad = format!("\x1b[48;2;24;32;40m{}\x1b[0m", " ".repeat(40));
    let text = format!("{pad}\n❯ [Image #1] sample\n{pad}\n❯ [Image #2] sample");
    assert_eq!(labels::marks(&index, &text, &read).len(), 2);
}

fn codex_index() -> Arc<Index> {
    let line = serde_json::json!({
        "type": "response_item",
        "payload": {"type":"message","role":"user","content":[
            {"type":"input_text","text":"<image name=[Image #1] path=\"/sample/chart.png\">"},
            {"type":"input_image","image_url":format!("data:image/png;base64,{}", png())},
            {"type":"input_text","text":"</image>"},
            {"type":"input_text","text":format!("{PARAGRAPHS}\n\n[Image #1]")}
        ]}
    });
    prompt_index(PromptTrailAgent::Codex, line)
}

const CODEX_ANSWER: &str = "\n\n\n• OK\n\n  Worked for 2s • 3:45 PM\n\n";

fn codex_prompt() -> String {
    DRAWN.replace('❯', "›").replace("#2", "#1")
}

#[test]
fn codex_keeps_the_picture_paragraph_and_stops_at_the_answer() {
    let index = codex_index();
    for columns in [100, 60, 40] {
        let rule = "─".repeat(columns);
        let mut read = window(columns);
        let mut layouts = vec![codex_prompt()];
        if columns == 40 {
            layouts.push(codex_prompt().replace("enough to matter.", "enough\n  to matter."));
        }
        for body in layouts {
            let label = body.lines().count() - 1;
            for format in [ReadFormat::Text, ReadFormat::Ansi] {
                read.format = format;
                for border in [&rule[..], ""] {
                    let text = format!("{body}{CODEX_ANSWER}{border}\n› Ask Codex to do anything\n{border}\n  status row\n  status row");
                    let text = if format == ReadFormat::Ansi {
                        text.lines()
                            .map(|row| format!("\x1b[2m{row}\x1b[0m"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        text
                    };
                    let marks = labels::marks(&index, &text, &read);
                    assert_eq!(marks.len(), 1, "{columns} {format:?} {text}");
                    assert_eq!(
                        serde_json::to_value(&marks[0].parts).unwrap(),
                        serde_json::json!([
                            {"line":label, "start":2,"end":12,"text":"[Image #1]"}
                        ])
                    );
                    assert!(index.find(&marks[0].id).is_some());
                }
            }
        }
    }
}

#[test]
fn codex_recalled_text_inside_the_box_does_not_claim_the_sent_label() {
    let index = codex_index();
    let prompt = codex_prompt();
    let rule = "─".repeat(60);
    let text =
        format!("{prompt}{CODEX_ANSWER}{rule}\n{prompt}\n{rule}\n  status row\n  status row");
    let marks = labels::marks(&index, &text, &window(60));
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].parts[0].line, 5);
}

#[test]
fn codex_excludes_every_prompt_row_inside_a_ruled_composer() {
    let index = codex_index();
    let prompt = codex_prompt();
    let rule = "─".repeat(60);
    let text = format!("{rule}\n\n{prompt}\n\n› second draft line\n{rule}\n  status row");
    assert!(labels::marks(&index, &text, &window(60)).is_empty());
}

fn agy_index() -> Arc<Index> {
    let home = FixtureHome::new();
    let upload = home
        .write("session/.user_uploaded/plot.png", "")
        .canonicalize()
        .unwrap();
    std::fs::write(&upload, STANDARD.decode(png()).unwrap()).unwrap();
    let line = serde_json::json!({
        "type":"USER_INPUT", "source":"USER_EXPLICIT",
        "content":format!("<USER_REQUEST>\n{PARAGRAPHS}\n</USER_REQUEST>"),
        "media":[{"mime_type":"image/png","uri":upload}]
    });
    let path = home
        .write(
            "session/.system_generated/logs/transcript_full.jsonl",
            &format!("{line}\n"),
        )
        .canonicalize()
        .unwrap();
    index_record(PromptTrailAgent::Agy, path)
}

const AGY_PROMPT: &str = "> First line of the message, long enough to matter.\n  Second line follows directly.\n\n  A third paragraph after a blank line.";
const AGY_SUMMARY: &str = "  ▸ 📎 1 image(s) (1 KB)  (ctrl+o to expand)";

#[test]
fn agy_summary_ends_the_prompt_before_an_indented_answer() {
    let index = agy_index();
    for columns in [100, 60, 40] {
        let rule = "─".repeat(columns);
        let mut read = window(columns);
        let mut layouts = vec![format!("{AGY_PROMPT}\n{AGY_SUMMARY}")];
        if columns == 40 {
            layouts.push(
                layouts[0]
                    .replace("enough to matter.", "enough\n  to matter.")
                    .replace("to expand)", "to\n  expand)"),
            );
        }
        for body in layouts {
            let line = body.lines().position(|row| row.contains('📎')).unwrap();
            for format in [ReadFormat::Text, ReadFormat::Ansi] {
                read.format = format;
                for thought in ["▸ Thought for 8s, 320 tokens\n\n", ""] {
                    let text =
                        format!("{body}\n\n{thought}  OK\n\n{rule}\n>\n{rule}\n  status row");
                    let text = if format == ReadFormat::Ansi {
                        text.lines()
                            .map(|row| format!("\x1b[2m{row}\x1b[0m"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        text
                    };
                    let marks = labels::marks(&index, &text, &read);
                    assert_eq!(marks.len(), 1, "{columns} {format:?} {text}");
                    assert_eq!(
                        serde_json::to_value(&marks[0].parts).unwrap(),
                        serde_json::json!([
                            {"line":line,"start":4,"end":17,"text":"📎 1 image(s)"}
                        ])
                    );
                    let found = index.find(&marks[0].id).unwrap();
                    assert_eq!(found.group.index, 0);
                    assert_eq!(found.group.ids, [marks[0].id.clone()]);
                }
            }
        }
    }
}

#[test]
fn agy_draft_media_above_the_editor_stays_plain() {
    let index = agy_index();
    let rule = "─".repeat(60);
    let read = window(60);
    // Use a preceding prompt with the exact indexed words, so the control
    // would mark the same row if it were a sent attachment summary.
    let screen = |row: &str| format!("{AGY_PROMPT}\n{row}\n{rule}\n>\n{rule}\n  status row");
    assert_eq!(labels::marks(&index, &screen(AGY_SUMMARY), &read).len(), 1);
    for file in ["file", "📎 1 image(s)"] {
        let row = format!("  ▸ 📎 1 media attached ({file}, 1 KB, image/png)");
        assert!(
            labels::marks(&index, &screen(&row), &read).is_empty(),
            "{row}"
        );
    }
}
