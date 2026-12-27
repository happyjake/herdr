use super::*;

#[test]
fn neither_a_prefix_nor_an_extension_names_the_picture() {
    let home = FixtureHome::new();
    let (mut index, _, _, _) = record(&home, 4096, 1);
    push_picture(
        Arc::make_mut(&mut index),
        2,
        "[Image #2] Describe the planets",
        4096,
    );
    for text in [
        "❯ [Image #2] Describe the planet",
        "❯ [Image #2] Describe the planets again",
    ] {
        assert!(
            labels::marks(&index, text, &window(80)).is_empty(),
            "{text}"
        );
    }
}

#[test]
fn a_neighbour_cannot_identify_a_repeat_after_a_lost_echo() {
    let home = FixtureHome::new();
    let (mut index, _, _, _) = record(&home, 4096, 1);
    for start in [4096, 4100] {
        push_picture(Arc::make_mut(&mut index), 2, "[Image #2] again", start);
    }
    let marks = labels::marks(
        &index,
        "❯ [Image #1] sample\n❯ [Image #2] again",
        &window(80),
    );
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].parts[0].line, 0);
}

#[test]
fn a_codex_composer_can_recall_an_indexed_prompt() {
    let home = FixtureHome::new();
    let (mut index, _, _, _) = record(&home, 4096, 2);
    Arc::make_mut(&mut index).agent = PromptTrailAgent::Codex;
    let marks = labels::marks(
        &index,
        "› [Image #2] sample\n• Answer\n\n› [Image #1] sample",
        &window(80),
    );
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].parts[0].line, 0);
}

#[test]
fn a_claude_editor_with_a_decorated_lower_border_stays_plain() {
    let home = FixtureHome::new();
    let (index, _, _, _) = record(&home, 4096, 1);
    let text = "──────────────────────────────\n❯ [Image #1] sample\n──────────────────── ↓8── 6% ──\n  status";
    assert!(labels::marks(&index, text, &window(32)).is_empty());
}

#[test]
fn an_indented_bullet_belongs_to_the_whole_prompt() {
    let home = FixtureHome::new();
    let (mut index, _, _, _) = record(&home, 4096, 1);
    let id = push_picture(
        Arc::make_mut(&mut index),
        1,
        "[Image #1] sample\n• detail",
        4096,
    );
    let marks = labels::marks(&index, "❯ [Image #1] sample\n  • detail", &window(80));
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].id, id);
}

#[test]
fn a_blank_line_before_indented_text_keeps_the_whole_prompt() {
    let home = FixtureHome::new();
    let (mut index, _, _, _) = record(&home, 4096, 1);
    let text = "❯ [Image #1] sample\n\n  more text";
    assert!(labels::marks(&index, text, &window(80)).is_empty());
    let id = push_picture(
        Arc::make_mut(&mut index),
        1,
        "[Image #1] sample\n\nmore text",
        4096,
    );
    let marks = labels::marks(&index, text, &window(80));
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].id, id);
}

#[test]
fn a_marker_on_a_wrap_boundary_disqualifies_both_blocks() {
    let home = FixtureHome::new();
    let (index, _, _, _) = record(&home, 4096, 2);
    let text = "❯ [Image #1] sample\n❯ [Image #2] sample";
    assert!(labels::marks(&index, text, &window(19)).is_empty());
}

#[test]
fn a_prompt_of_201_characters_at_40_columns_is_marked() {
    let home = FixtureHome::new();
    let (mut index, _, _, _) = record(&home, 4096, 1);
    let words = format!("[Image #2] {}", "x".repeat(190));
    assert_eq!(words.len(), 201);
    let id = push_picture(Arc::make_mut(&mut index), 2, &words, 4096);
    let mut text = format!("❯ {}", &words[..38]);
    for row in words.as_bytes()[38..].chunks(40) {
        text.push('\n');
        text.push_str(std::str::from_utf8(row).unwrap());
    }
    let marks = labels::marks(&index, &text, &window(40));
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].id, id);
}

#[test]
fn an_evicted_text_does_not_become_unique_again() {
    let home = FixtureHome::new();
    let (mut index, _, _, _) = record(&home, 2_000_000, 5000);
    push_picture(Arc::make_mut(&mut index), 1, "[Image #1] sample", 2_000_000);
    let marks = labels::marks(
        &index,
        "❯ [Image #1] sample\n❯ [Image #5000] sample",
        &window(80),
    );
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].parts[0].line, 1);
}

#[test]
fn a_trimmed_space_can_wrap_before_an_ordinary_word() {
    let home = FixtureHome::new();
    let (mut index, _, _, _) = record(&home, 4096, 1);
    push_picture(
        Arc::make_mut(&mut index),
        2,
        "A sample prompt with [Image #2]",
        4096,
    );
    let text = "❯ A sample prompt\nwith [Image #2]";
    assert_eq!(labels::marks(&index, text, &window(18)).len(), 1);
}

enum Uploads {
    AfterText,
    Missing,
    Outside,
    Oversized,
    DifferentCounts,
}

fn inspect_uploads(case: Uploads) -> Arc<Index> {
    let home = FixtureHome::new();
    let path = home
        .write("session/.system_generated/logs/transcript_full.jsonl", "")
        .canonicalize()
        .unwrap();
    let first = home
        .write("session/.user_uploaded/first.png", "one")
        .canonicalize()
        .unwrap();
    let second = home
        .write(
            if matches!(case, Uploads::Outside) {
                "other/.user_uploaded/second.png"
            } else {
                "session/.user_uploaded/second.png"
            },
            "two",
        )
        .canonicalize()
        .unwrap();
    if matches!(case, Uploads::Missing) {
        std::fs::remove_file(&second).unwrap();
    } else if matches!(case, Uploads::Oversized) {
        std::fs::File::create(&second)
            .unwrap()
            .set_len(MAX_SIZE + 1)
            .unwrap();
    }
    let mut row = serde_json::json!({"type":"USER_INPUT","source":"USER_EXPLICIT","content":"<USER_REQUEST>\nInspect\n</USER_REQUEST>"});
    let mut file = std::fs::File::create(&path).unwrap();
    if matches!(case, Uploads::AfterText) {
        writeln!(file, "{row}").unwrap();
    } else if matches!(case, Uploads::DifferentCounts) {
        row["media"] = serde_json::json!([{"mime_type":"image/png","uri":first}]);
        writeln!(file, "{row}").unwrap();
    }
    row["media"] = serde_json::json!([{"mime_type":"image/png","uri":first},{"mime_type":"image/png","uri":second}]);
    writeln!(file, "{row}").unwrap();
    drop(file);
    let mut audit = Audit::new(None);
    let file = Record::open(&path, &mut audit).unwrap();
    let mut index = Arc::new(Index::new(PromptTrailAgent::Agy, path, file.identity).unwrap());
    follow(file, &mut Cursor::default(), &mut audit, &mut index, || {
        true
    })
    .unwrap();
    index
}

#[test]
fn an_agy_text_only_request_does_not_hide_a_later_pair() {
    let index = inspect_uploads(Uploads::AfterText);
    let marks = labels::marks(&index, "> Inspect\n  ▸ 📎 2 image(s)", &window(80));
    assert_eq!(marks.len(), 1);
    assert_eq!(index.find(&marks[0].id).unwrap().group.ids.len(), 2);
}

#[test]
fn an_agy_request_with_a_missing_upload_stays_plain() {
    let index = inspect_uploads(Uploads::Missing);
    for count in [2, 1] {
        assert!(labels::marks(
            &index,
            &format!("> Inspect\n  ▸ 📎 {count} image(s)"),
            &window(80)
        )
        .is_empty());
    }
}

#[test]
fn an_agy_request_with_an_outside_upload_stays_plain() {
    let index = inspect_uploads(Uploads::Outside);
    assert!(labels::marks(&index, "> Inspect\n  ▸ 📎 1 image(s)", &window(80)).is_empty());
}

#[test]
fn an_oversized_upload_prevents_publishing_the_entire_group() {
    let index = inspect_uploads(Uploads::Oversized);
    assert!(index.is_empty());
}

#[test]
fn the_original_upload_count_distinguishes_two_identical_requests() {
    let index = inspect_uploads(Uploads::DifferentCounts);
    let marks = labels::marks(
        &index,
        "> Inspect\n  ▸ 📎 1 image(s)\n> Inspect\n  ▸ 📎 2 image(s)",
        &window(80),
    );
    assert_eq!(marks.len(), 2);
    for (i, mark) in marks.iter().enumerate() {
        assert_eq!(index.find(&mark.id).unwrap().group.ids.len(), i + 1);
    }
}

#[test]
fn repeated_numbers_belong_to_their_own_prompts() {
    let home = FixtureHome::new();
    let (mut index, _, _, _) = record(&home, 4096, 1);
    let second = push_picture(Arc::make_mut(&mut index), 1, "[Image #1] Find dust", 4096);
    let marks = labels::marks(
        &index,
        "❯ [Image #1]  sample\n❯ [Image #1] Find dust",
        &window(80),
    );
    assert_eq!(marks.len(), 2);
    assert_eq!(marks[0].id, index.prompts[0].pictures[0].id.as_ref());
    assert_eq!(marks[1].id, second);
}

#[test]
fn matches_wrapped_text_but_rejects_cuts_and_absent_prompts() {
    let home = FixtureHome::new();
    let (mut index, _, _, _) = record(&home, 4096, 1);
    push_picture(
        Arc::make_mut(&mut index),
        1,
        "[Image #1] Highlight the smallest moon",
        4096,
    );
    let marks = |text| labels::marks(&index, text, &window(80));
    assert_eq!(
        marks("❯ [Image #1] Highlight\n  the smallest moon").len(),
        1
    );
    for text in [
        "❯ [Image #1] Highlight the smallest",
        "❯ [Image #1]",
        "❯ Scan again",
        "❯ ",
    ] {
        assert!(marks(text).is_empty(), "{text}");
    }
}

#[test]
fn identical_words_stay_unmatched_even_with_neighbours() {
    let home = FixtureHome::new();
    let (mut index, _, _, _) = record(&home, 4096, 1);
    for (start, text) in [(4096, "again"), (4100, "change scale"), (4104, "again")] {
        push_picture(
            Arc::make_mut(&mut index),
            2,
            &format!("[Image #2] {text}"),
            start,
        );
    }
    for text in [
        "❯ [Image #2] again",
        "❯ [Image #2] again\n❯ [Image #2] again",
    ] {
        assert!(labels::marks(&index, text, &window(80)).is_empty());
    }
    for text in [
        "❯ [Image #2] again\n❯ [Image #2] change scale\n❯ [Image #2] again",
        "❯ Missing\n❯ [Image #2] change scale\n❯ [Image #2] again",
    ] {
        let marks = labels::marks(&index, text, &window(80));
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].parts[0].line, 1);
    }
}

#[test]
fn two_blocks_cannot_claim_the_same_prompt() {
    let home = FixtureHome::new();
    let (index, _, _, _) = record(&home, 4096, 1);
    assert!(labels::marks(
        &index,
        "❯ [Image #1] sample\n❯ [Image #1] sam ple",
        &window(80)
    )
    .is_empty());
}

#[test]
fn codex_response_markers_end_a_full_row() {
    let home = FixtureHome::new();
    let (mut index, _, _, _) = record(&home, 4096, 1);
    Arc::make_mut(&mut index).agent = PromptTrailAgent::Codex;
    for marker in ["•", "■", "✗", "✓"] {
        let text = format!("› [Image #1] sample\n{marker} [Image #1]\n\n› ");
        let marks = labels::marks(&index, &text, &window(19));
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].parts[0].line, 0);
    }
}

#[test]
fn a_marker_after_full_width_output_may_still_be_output() {
    let home = FixtureHome::new();
    let (index, _, _, _) = record(&home, 4096, 1);
    let mut read = ansi_window();
    read.cols = Some(24);
    for (width, expected) in [(23, 1), (24, 0)] {
        let text = format!("\x1b[32m{}\x1b[0m\n❯ [Image #1] sample", "x".repeat(width));
        assert_eq!(
            labels::marks(&index, &text, &read).len(),
            expected,
            "{width}"
        );
    }
}

#[test]
fn a_blank_line_can_precede_the_upload_summary() {
    let index = inspect_uploads(Uploads::AfterText);
    let marks = labels::marks(&index, "> Inspect\n\n  ▸ 📎 2 image(s)", &window(80));
    assert_eq!(marks.len(), 1);
}
