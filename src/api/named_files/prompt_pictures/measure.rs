use std::io::{BufWriter, Write};

use super::*;
use crate::prompt_trail::tests::FixtureHome;
use base64::{engine::general_purpose::STANDARD, Engine as _};

pub(in crate::api::named_files) const LARGE: u64 = 200_000_000;

fn png() -> String {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, 2, 2);
    encoder.set_color(png::ColorType::Rgb);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&[55; 12])
        .unwrap();
    STANDARD.encode(bytes)
}

fn record(home: &FixtureHome, size: u64, count: u32) -> (Arc<Index>, Duration, u64, usize) {
    record_with(home, size, count, png())
}

fn record_with(
    home: &FixtureHome,
    size: u64,
    count: u32,
    data: String,
) -> (Arc<Index>, Duration, u64, usize) {
    let mut tail = String::new();
    for number in 1..=count {
        let line = serde_json::json!({"type":"user","imagePasteIds":[number],"message":{"role":"user","content":[
            {"type":"text","text":format!("[Image #{number}] sample")},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":data}}
        ]}});
        tail.push_str(&line.to_string());
        tail.push('\n');
    }
    let mut padding = size as usize - tail.len();
    let offset = (padding + tail.rfind(&data).unwrap()) as u64;
    let path = home.path().canonicalize().unwrap().join("sample.jsonl");
    let mut file = BufWriter::new(std::fs::File::create(&path).unwrap());
    let answer = format!(
        "{{\"type\":\"assistant\",\"text\":\"{}\"}}\n",
        "x".repeat(65500)
    );
    while padding >= answer.len() + 3 {
        file.write_all(answer.as_bytes()).unwrap();
        padding -= answer.len();
    }
    writeln!(file, "{{}}{}", " ".repeat(padding - 3)).unwrap();
    file.write_all(tail.as_bytes()).unwrap();
    file.flush().unwrap();
    drop(file);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
    let started = Instant::now();
    let mut audit = Audit::new(None);
    let file = Record::open(&path, &mut audit).unwrap();
    let mut index = Arc::new(Index::new(PromptTrailAgent::Claude, path, file.identity).unwrap());
    follow(file, &mut Cursor::default(), &mut audit, &mut index, || {
        true
    })
    .unwrap();
    (index, started.elapsed(), offset, data.len())
}

pub(in crate::api::named_files) fn published_picture(
    home: &FixtureHome,
    pane: &Arc<super::super::PaneFiles>,
    large: bool,
) -> (Found, u64, usize) {
    let (index, _, offset, len) = if large {
        let mut seed = 7841u32;
        let pixels: Vec<u8> = (0..5120 * 2880)
            .map(|i| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                ((i % 5120) * 96 / 5120 + (i / 5120) * 30 / 2880) as u8 + (seed as u8 & 127)
            })
            .collect();
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 5120, 2880);
        encoder.set_color(png::ColorType::Grayscale);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&pixels)
            .unwrap();
        assert!(
            (8_000_000..=15_000_000).contains(&bytes.len()),
            "{} bytes",
            bytes.len()
        );
        record_with(home, LARGE, 1, STANDARD.encode(bytes))
    } else {
        record(home, 8192, 1)
    };
    let found = index.find(&index.prompts[0].pictures[0].id).unwrap();
    publish(pane, index);
    (found, offset, len)
}

pub(in crate::api::named_files) fn at_end(home: &FixtureHome, size: u64) -> (Found, u64, usize) {
    let (index, _, offset, len) = record(home, size, 1);
    (
        index.find(&index.prompts[0].pictures[0].id).unwrap(),
        offset,
        len,
    )
}

#[test]
#[ignore = "measures the first pass over a large synthetic record"]
fn prompt_picture_index_cost() {
    let home = FixtureHome::new();
    let (index, took, _, _) = record(&home, LARGE, 4096);
    assert_eq!(index.prompts.len(), 4096);
    eprintln!("prompt_picture_index_cost: {LARGE} bytes, 4096 pictures, {took:?}, {} bytes held (estimated)",index.held_bytes());
}

thread_local! {
    pub(super) static SCANS:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
}

fn publish(pane: &Arc<super::super::PaneFiles>, index: Arc<Index>) {
    let session = WrittenSession::new(crate::api::schema::AgentSessionInfo {
        agent: "claude".into(),
        source: "herdr:claude".into(),
        value: "sample".into(),
        kind: crate::agent_resume::AgentSessionRefKind::Id,
        record_path: Some(index.path.to_string_lossy().into_owned()),
    })
    .unwrap();
    pane.prompt_pictures.sync(Some(&session));
    let follower = pane.prompt_pictures.current().unwrap();
    let mut state = follower.state.lock().unwrap();
    state.index = Some(index);
    state.running = true;
}

fn ansi_window() -> PaneReadResult {
    serde_json::from_value(serde_json::json!({
        "pane_id":"p","workspace_id":"w","tab_id":"t","text":"","source":"recent",
        "revision":1,"truncated":false,"format":"ansi","cols":80
    }))
    .unwrap()
}

#[test]
fn repeated_windows_skip_rescanning_but_changed_inputs_do_not() {
    let home = FixtureHome::new();
    let (index, _, _, _) = record(&home, 4096, 1);
    let pane = Arc::default();
    publish(&pane, index);
    let mut read = ansi_window();
    let text = "❯ [Image #1] sample\n\n";
    SCANS.set(0);
    let first = pane.prompt_pictures.marks(text, &read);
    assert_eq!(first.len(), 1);
    assert_eq!(SCANS.get(), 1);
    assert_eq!(pane.prompt_pictures.marks(text, &read), first);
    assert_eq!(SCANS.get(), 1);
    read.effective_offset = Some(1);
    assert!(pane.prompt_pictures.marks(text, &read).is_empty());
    read.effective_offset = Some(0);
    assert_eq!(pane.prompt_pictures.marks(text, &read), first);
    read.files = Some(
        serde_json::from_value(
            serde_json::json!([{"id":"f","parts":[{"line":0,"start":3,"end":8,"text":"Image"}]}]),
        )
        .unwrap(),
    );
    assert!(pane.prompt_pictures.marks(text, &read).is_empty());
    read.files = None;
    assert!(pane.prompt_pictures.marks("❯ plain\n", &read).is_empty());
    assert_eq!(pane.prompt_pictures.marks(text, &read), first);
    let (other, _, _, _) = record(&home, 4096, 1);
    publish(&pane, other);
    assert_ne!(pane.prompt_pictures.marks(text, &read), first);
}

#[test]
#[ignore = "measures the full window scan"]
fn prompt_picture_mark_scan_cost() {
    let home = FixtureHome::new();
    let (index, _, _, _) = record(&home, 128 * 1024, 250);
    let pane = Arc::default();
    publish(&pane, index.clone());
    let read = ansi_window();
    for count in [0usize, 20, 128, 250] {
        let mut text = String::new();
        for row in 1..=250 {
            if row <= count {
                text.push_str(&format!("❯ \x1b[31m[Image #{row}]\x1b[0m sample\n"));
            } else {
                text.push_str("❯ sample prompt without attachments\n");
            }
            text.push_str("\n⏺ an ordinary answer without a label\n\n");
        }
        let measure = |run: &dyn Fn() -> Vec<PromptPictureMark>| {
            assert_eq!(run().len(), count.min(128));
            let start = Instant::now();
            for _ in 0..1000 {
                std::hint::black_box(run());
            }
            start.elapsed() / 1000
        };
        let scan = measure(&|| labels::marks(&index, std::hint::black_box(&text), &read));
        let poll = measure(&|| {
            pane.prompt_pictures
                .marks(std::hint::black_box(&text), &read)
        });
        eprintln!("1000 rows, {count} labels: scan {scan:?}, repeated read {poll:?}");
        if count == 20 {
            let plain = crate::pane::strip_ansi(&text);
            let no_ansi = measure(&|| labels::marks(&index, &plain, &read));
            let mut no_width = read.clone();
            no_width.cols = None;
            let no_width = measure(&|| labels::marks(&index, &plain, &no_width));
            let mut busy = read.clone();
            busy.files = Some(
                (0..128)
                    .map(|line| crate::api::schema::NamedFileMark {
                        id: "f".into(),
                        space_at_break: false,
                        at: None,
                        parts: vec![crate::api::schema::NamedFilePart {
                            line: line * 4 + 2,
                            start: 2,
                            end: 4,
                            text: "an".into(),
                        }],
                    })
                    .collect(),
            );
            let occupied = measure(&|| labels::marks(&index, &text, &busy));
            eprintln!("20 labels: plain {no_ansi:?}, plain without width {no_width:?}, 128 file marks {occupied:?}");
        }
    }
}

#[test]
fn oldest_prompt_drops_as_a_unit_and_remaining_ids_survive_an_append() {
    let home = FixtureHome::new();
    let (index, _, _, _) = record(&home, 2_000_000, 4097);
    assert_eq!(index.prompts.len(), 4096);
    let first = &index.prompts[0].pictures[0];
    assert_eq!(first.number, Some(2));
    assert_eq!(
        index.find(&first.id).unwrap().group.ids,
        [first.id.to_string()]
    );
    assert_eq!(index.prompts[4095].pictures[0].number, Some(4097));
}

#[test]
fn marks_keep_the_newest_rows_and_skip_overlaps() {
    let home = FixtureHome::new();
    let (index, _, _, _) = record(&home, 64 * 1024, 133);
    let read: PaneReadResult = serde_json::from_value(serde_json::json!({
        "pane_id":"p","workspace_id":"w","tab_id":"t","text":"","source":"recent",
        "revision":1,"truncated":false,"format":"text","cols":80,
        "files":[{"id":"f","parts":[{"line":129,"start":4,"end":9,"text":"mage "}]}],
        "commits":[{"id":"c","parts":[{"line":130,"start":2,"end":3,"text":"["}]}],
        "folders":[{"id":"d","parts":[{"line":131,"start":10,"end":11,"text":"1"}]}]
    }))
    .unwrap();
    let text: String = (1..=133)
        .map(|n| format!("❯ [Image #{n}] sample\n"))
        .collect();
    let marks = labels::marks(&index, &text, &read);
    assert_eq!(marks.len(), 128);
    assert_eq!(marks[0].parts[0].line, 2);
    assert_eq!(marks[126].parts[0].line, 128);
    assert_eq!(marks[127].parts[0].line, 132);
}

#[test]
fn upload_sources_are_limited_to_the_records_own_copies() {
    use super::parsed::{ParsedPicture, ParsedPrompt, ParsedSource};
    let home = FixtureHome::new();
    let path = home
        .write("session/.system_generated/logs/transcript_full.jsonl", "")
        .canonicalize()
        .unwrap();
    let inside = home
        .write("session/.user_uploaded/copy.png", "abc")
        .canonicalize()
        .unwrap();
    let outside = home
        .write("other/.user_uploaded/copy.png", "xyz")
        .canonicalize()
        .unwrap();
    let file = Record::open(&path, &mut Audit::new(None)).unwrap();
    let mut index = Index::new(PromptTrailAgent::Agy, path, file.identity).unwrap();
    let pictures = [outside, inside]
        .into_iter()
        .map(|path| ParsedPicture {
            number: None,
            media_type: "image/png".into(),
            source: ParsedSource::Upload { path },
        })
        .collect();
    index.push(
        ParsedPrompt {
            text: "sample".into(),
            upload_count: 2,
            time_ms: None,
            pictures,
        },
        b"",
        0,
    );
    assert!(index.is_empty());
}

fn window(cols: usize) -> PaneReadResult {
    serde_json::from_value(serde_json::json!({
        "pane_id":"p","workspace_id":"w","tab_id":"t","text":"","source":"recent",
        "revision":1,"truncated":false,"format":"text","cols":cols
    }))
    .unwrap()
}

#[test]
fn an_answer_row_after_a_full_width_prompt_is_not_marked() {
    let home = FixtureHome::new();
    let (index, _, _, _) = record(&home, 4096, 1);
    let prompt = "❯ [Image #1] sample";
    for marker in ["⏺", "●", "•"] {
        let text = format!("{prompt}\n{marker} [Image #1]");
        let marks = labels::marks(&index, &text, &window(prompt.chars().count()));
        assert_eq!(marks.len(), 1, "{text}");
        assert_eq!(marks[0].parts[0].line, 0);
    }
}

#[test]
fn a_label_wrapped_at_its_space_is_one_mark_of_two_parts() {
    let home = FixtureHome::new();
    let (index, _, _, _) = record(&home, 4096, 1);
    for first in ["[Image", "[Image "] {
        let text = format!("❯ {first}\n  #1] sample");
        let marks = labels::marks(&index, &text, &window(9));
        assert_eq!(marks.len(), 1, "{text}");
        assert_eq!(
            serde_json::to_value(&marks[0].parts).unwrap(),
            serde_json::json!([
                {"line":0,"start":2,"end":2+first.len(),"text":first},
                {"line":1,"start":2,"end":5,"text":"#1]"}
            ])
        );
    }
}

#[test]
fn a_wrapped_echo_belongs_to_its_prompt() {
    let home = FixtureHome::new();
    let (index, _, _, _) = record(&home, 4096, 1);
    let text = "❯ [Image #1]\n  sample\n  ⎿  [Image\n  #1]";
    let marks = labels::marks(&index, text, &window(12));
    assert_eq!(marks.len(), 2);
    assert_eq!(marks[1].id, marks[0].id);
    assert_eq!(marks[1].parts[1].text, "#1]");
}

#[test]
fn a_sent_prompt_after_a_rule_in_an_answer_is_marked() {
    let home = FixtureHome::new();
    let (index, _, _, _) = record(&home, 4096, 1);
    let rule = "─".repeat(32);
    for footer in ["", "\n⏺ Answer\n", &format!("\n⏺ Answer\n{rule}\nmore")] {
        let text =
            format!("⏺ Previous answer\n{rule}\n\n❯ [Image #1] sample\n  ⎿  [Image #1]{footer}");
        let marks = labels::marks(&index, &text, &window(32));
        assert_eq!(marks.len(), 2, "{text}");
        assert_eq!(marks[0].parts[0].line, 3);
        assert_eq!(marks[1].parts[0].line, 4);
    }
}

#[test]
fn a_draft_in_the_editor_box_is_not_marked() {
    use crate::api::schema::ReadFormat;
    let home = FixtureHome::new();
    let (index, _, _, _) = record(&home, 4096, 1);
    let rule = "─".repeat(32);
    let draft = "❯ [Image #1] sample";
    let mut read = window(32);
    let mut marked = Vec::new();
    for (format, pad) in [
        (ReadFormat::Text, " "),
        (ReadFormat::Ansi, "\x1b[2m  \x1b[0m"),
    ] {
        read.format = format;
        for (case, text) in [
            ("whole", format!("{rule}\n{pad}\n{draft}\n{rule}\nstatus")),
            ("top clipped", format!("{draft}\n{rule}\nstatus")),
            ("footer clipped", format!("{rule}\n{pad}\n{draft}\n{rule}")),
        ] {
            read.truncated = case != "whole";
            if !labels::marks(&index, &text, &read).is_empty() {
                marked.push((format, case));
            }
        }
    }
    assert!(marked.is_empty(), "{marked:?}");
}

fn push_picture(index: &mut Index, number: u32, text: &str, start: u64) -> String {
    use super::parsed::{ParsedPicture, ParsedPrompt, ParsedSource};
    index.push(
        ParsedPrompt {
            text: text.into(),
            upload_count: 0,
            time_ms: None,
            pictures: vec![ParsedPicture {
                number: Some(number),
                media_type: "image/png".into(),
                source: ParsedSource::Inline {
                    offset: start,
                    len: 4,
                },
            }],
        },
        b"YWJj",
        start,
    );
    index.prompts.back().unwrap().pictures[0].id.to_string()
}

#[test]
fn a_prompt_wrapped_before_a_wide_character_keeps_its_marks() {
    use crate::api::schema::ReadFormat;
    let home = FixtureHome::new();
    let (mut index, _, _, _) = record(&home, 4096, 1);
    let first = "❯ Identify the sample";
    let mut read = window(first.chars().count() + 1);
    for (i, wide) in ["星", "🙂"].iter().enumerate() {
        let id = push_picture(
            Arc::make_mut(&mut index),
            2,
            &format!("Identify the sample{wide} [Image #2]"),
            4096 + i as u64 * 4,
        );
        for format in [ReadFormat::Text, ReadFormat::Ansi] {
            read.format = format;
            let second = if format == ReadFormat::Ansi {
                format!("\x1b[1m{wide}\x1b[0m")
            } else {
                wide.to_string()
            };
            let text = format!("{first}\n{second} [Image #2]\n  ⎿  [Image #2]");
            let marks = labels::marks(&index, &text, &read);
            assert_eq!(marks.len(), 2, "{text}");
            assert_eq!(marks[0].id, id);
            assert_eq!(marks[1].id, id);
            assert_eq!(marks[0].parts[0].start, wide.encode_utf16().count() + 1);
        }
    }
}

#[test]
fn an_evicted_prompt_does_not_make_a_shared_number_unique() {
    let home = FixtureHome::new();
    let (mut index, _, _, _) = record(&home, 4096, 1);
    let index = Arc::make_mut(&mut index);
    let old = push_picture(index, 2, "[Image #2] old", 4096);
    let held = push_picture(index, 2, "[Image #2] held", 4100);
    for number in 3..=4096 {
        push_picture(
            index,
            number,
            &format!("[Image #{number}] filler"),
            4104 + u64::from(number) * 4,
        );
    }
    assert!(index.find(&old).is_some());
    let new = push_picture(index, 2, "[Image #2] new", 30000);
    assert!(index.find(&old).is_none());
    assert!(index.find(&held).is_some());
    let marks = labels::marks(
        index,
        "❯ [Image #2] old\n❯ [Image #2] held\n❯ [Image #2] new",
        &window(32),
    );
    assert_eq!(marks.len(), 2);
    assert_eq!(marks[0].id, held);
    assert_eq!(marks[1].id, new);
}

#[test]
fn worker_start_retries_after_a_spawn_failure() {
    crate::thread_spawn::test_hook::fail_next_spawns(1);
    assert!(lane().is_none());
    assert!(lane().is_some());
}

#[test]
fn text_only_append_keeps_the_published_picture_index() {
    let home = FixtureHome::new();
    let (mut index, _, _, _) = record(&home, 4096, 1);
    let mut cursor = Cursor::default();
    let pass = |index: &mut Arc<Index>, cursor: &mut Cursor| {
        let mut audit = Audit::new(None);
        let file = Record::open(&index.path, &mut audit).unwrap();
        follow(file, cursor, &mut audit, index, || true).unwrap();
    };
    let mut audit = Audit::new(None);
    let file = Record::open(&index.path, &mut audit).unwrap();
    index = Arc::new(Index::new(index.agent, (*index.path).clone(), file.identity).unwrap());
    pass(&mut index, &mut cursor);
    let published = index.clone();
    std::fs::OpenOptions::new()
        .append(true)
        .open(index.path.as_path())
        .unwrap()
        .write_all(b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"more\"}}\n")
        .unwrap();
    pass(&mut index, &mut cursor);
    assert!(Arc::ptr_eq(&index, &published));
}

// A matching literal label counts even without an inline attachment.
// An unavailable upload also counts, unlike an ordinary text-only step.
fn append_ambiguous_text(agent: PromptTrailAgent) {
    let home = FixtureHome::new();
    let path = home
        .write("session/.system_generated/logs/transcript_full.jsonl", "")
        .canonicalize()
        .unwrap();
    let (first, second, screen) = match agent {
        PromptTrailAgent::Claude => {
            let words = serde_json::json!({"type":"text","text":"[Image #1] Compare"});
            let picture = serde_json::json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":png()}});
            (
                serde_json::json!({"type":"user","imagePasteIds":[1],"message":{"role":"user","content":[words,picture]}}),
                serde_json::json!({"type":"user","message":{"role":"user","content":[words]}}),
                "❯ [Image #1] Compare\n  ⎿  [Image #1]\n\n",
            )
        }
        PromptTrailAgent::Codex => {
            let words = serde_json::json!({"type":"input_text","text":"[Image #1] Compare"});
            let message = |content: serde_json::Value| serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":content}});
            (
                message(serde_json::json!([
                    {"type":"input_text","text":"<image name=[Image #1]>"},
                    {"type":"input_image","image_url":format!("data:image/png;base64,{}",png())},
                    {"type":"input_text","text":"</image>"},words
                ])),
                message(serde_json::json!([{"type":"input_text","text":"[Image\n#1] Compare"}])),
                "› [Image #1] Compare\n\n› \n",
            )
        }
        PromptTrailAgent::Agy => {
            let upload = home
                .write("session/.user_uploaded/copy.png", "abc")
                .canonicalize()
                .unwrap();
            let words = serde_json::json!({"type":"USER_INPUT","source":"USER_EXPLICIT","content":"<USER_REQUEST>\nCompare\n</USER_REQUEST>"});
            let mut picture = words.clone();
            picture["media"] = serde_json::json!([{"mime_type":"image/png","uri":upload}]);
            let mut missing = words;
            missing["media"] = serde_json::json!([{"mime_type":"image/png","uri":upload.with_file_name("missing.png")}]);
            (picture, missing, "> Compare\n  ▸ 📎 1 image(s)\n\n")
        }
        _ => unreachable!(),
    };
    std::fs::write(&path, format!("{first}\n")).unwrap();
    let mut audit = Audit::new(None);
    let file = Record::open(&path, &mut audit).unwrap();
    let mut cursor = Cursor::default();
    let mut index = Arc::new(Index::new(agent, path.clone(), file.identity).unwrap());
    follow(file, &mut cursor, &mut audit, &mut index, || true).unwrap();
    let before = index.clone();
    let cache = super::window::Window::default();
    let read = ansi_window();
    SCANS.set(0);
    let marks = cache.marks(&index, screen, &read);
    assert_eq!(
        marks.len(),
        if agent == PromptTrailAgent::Claude {
            2
        } else {
            1
        }
    );
    assert_eq!(cache.marks(&index, screen, &read), marks);
    assert_eq!(SCANS.get(), 1);
    let mut output = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(output, "{second}").unwrap();
    drop(output);
    let file = Record::open(&path, &mut audit).unwrap();
    follow(file, &mut cursor, &mut audit, &mut index, || true).unwrap();
    assert!(index.shares_picture_index(&before));
    assert!(
        cache.marks(&index, screen, &read).is_empty(),
        "a repeated prompt is now ambiguous"
    );
    assert_eq!(index.prompts.len(), 1);
    assert_eq!(SCANS.get(), 2);
    assert_eq!(index.find(&marks[0].id), before.find(&marks[0].id));
    assert!(
        std::ptr::eq(
            &before.prompts[0].pictures[0],
            &index.prompts[0].pictures[0]
        ),
        "text-only append cloned an existing picture"
    );
}

#[test]
fn codex_repeated_window_loses_ambiguous_marks_without_copying_pictures() {
    append_ambiguous_text(PromptTrailAgent::Codex)
}

#[test]
fn agy_repeated_window_loses_ambiguous_marks_without_copying_pictures() {
    append_ambiguous_text(PromptTrailAgent::Agy)
}

#[test]
fn claude_repeated_window_loses_ambiguous_marks_without_copying_pictures() {
    append_ambiguous_text(PromptTrailAgent::Claude)
}

#[test]
fn cache_respects_marker_style_and_wrap_width() {
    let home = FixtureHome::new();
    let (index, _, _, _) = record(&home, 4096, 1);
    let cache = super::window::Window::default();
    let mut read = ansi_window();
    // A split inside a word still requires evidence of a terminal wrap.
    let text = "Output row 1\ntext ❯ [Image #1] sample\n\x1b[32m❯\x1b[0m [Ima\n  ge #1] sample\n\n";
    read.cols = Some(6);
    let first = cache.marks(&index, text, &read);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].parts[0].line, 2);
    assert_eq!(first[0].parts[1].line, 3);
    read.cols = Some(80);
    assert!(cache.marks(&index, text, &read).is_empty());
    read.cols = Some(6);
    read.format = crate::api::schema::ReadFormat::Text;
    assert!(cache.marks(&index, text, &read).is_empty());
}

mod binding;
mod paragraphs;
