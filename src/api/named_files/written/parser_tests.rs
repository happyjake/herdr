use super::parser::{Reader, Seen};
use crate::api::schema::PromptTrailAgent::{self, Agy, Claude, Codex, Pi};
use std::path::{Path, PathBuf};

const MARKER: &str = "discarded_payload_marker";

fn feed(reader: &mut Reader, fixture: &str, seen: &mut Seen) -> Vec<(PathBuf, u64)> {
    let mut writes = Vec::new();
    for line in fixture.lines() {
        reader.line(
            line.as_bytes(),
            Some(Path::new("/home")),
            seen,
            |path, ms| {
                writes.push((path, ms));
            },
        );
    }
    writes
}

fn expected(rows: &[(&str, u64)]) -> Vec<(PathBuf, u64)> {
    rows.iter()
        .map(|(path, ms)| (PathBuf::from(path), *ms))
        .collect()
}

fn reads(agent: PromptTrailAgent, fixture: &str, rows: &[(&str, u64)]) {
    let mut reader = Reader::new(agent);
    let mut seen = Seen::default();
    let mut writes = feed(&mut reader, fixture, &mut seen);
    assert!(!format!("{reader:?} {writes:?} {seen:?}").contains(MARKER));
    writes.sort_unstable();
    let mut expected = expected(rows);
    expected.sort_unstable();
    assert!(writes == expected, "unexpected write facts");
}

#[test]
fn written_files_claude_pairs_assistant_calls_with_successful_user_results() {
    reads(
        Claude,
        include_str!("fixtures/claude.jsonl"),
        &[
            ("/written/created.txt", 1001),
            ("/written/edited.txt", 2002),
            ("/written/multiple.txt", 1003),
            ("/written/notebook.ipynb", 1004),
        ],
    );
}

#[test]
fn written_files_codex_uses_outcomes_in_each_patch_era() {
    for (fixture, rows) in [
        (include_str!("fixtures/codex-input-only.jsonl"), &[][..]),
        (
            include_str!("fixtures/codex-patch-end.jsonl"),
            &[("/written/end.txt", 1001)][..],
        ),
        (
            include_str!("fixtures/codex-items.jsonl"),
            &[
                ("/written/prior.txt", 1002),
                ("/written/moved.txt", 1002),
                ("/written/deleted.txt", 1002),
            ][..],
        ),
        (include_str!("fixtures/codex-script.jsonl"), &[][..]),
    ] {
        reads(Codex, fixture, rows);
    }
}

#[test]
fn written_files_codex_fork_replay_counts_each_event_id_once() {
    let mut seen = Seen::default();
    let mut parent = Reader::new(Codex);
    let mut child = Reader::new(Codex);
    let parent = feed(
        &mut parent,
        include_str!("fixtures/codex-patch-end.jsonl"),
        &mut seen,
    );
    let fork = feed(
        &mut child,
        include_str!("fixtures/codex-fork.jsonl"),
        &mut seen,
    );
    assert!(parent == expected(&[("/written/end.txt", 1001)]));
    assert!(fork == expected(&[("/written/fork.txt", 3001)]));
    assert_eq!(seen.len(), 2);
}

#[test]
fn written_files_pi_joins_paths_and_pairs_results_across_branches() {
    reads(
        Pi,
        include_str!("fixtures/pi.jsonl"),
        &[
            ("/working/relative.txt", 1001),
            ("/home/home.txt", 1002),
            ("/written/flat-edit.txt", 1003),
        ],
    );
}

#[test]
fn written_files_agy_extracts_planner_calls_for_both_tool_name_eras() {
    reads(
        Agy,
        include_str!("fixtures/agy-early.jsonl"),
        &[
            ("/written/replace.txt", 1000),
            ("/written/write-to.txt", 1000),
        ],
    );
    reads(
        Agy,
        include_str!("fixtures/agy.jsonl"),
        &[("/written/edit.txt", 2000), ("/written/write.txt", 2000)],
    );
}

#[test]
fn written_files_waiting_calls_evict_the_oldest() {
    let mut reader = Reader::new(Claude);
    let mut seen = Seen::default();
    for i in 0..257 {
        let call = format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"Write","id":"call-{i}","input":{{"file_path":"/written/x","content":"{MARKER}"}}}}]}}}}"#
        );
        assert!(feed(&mut reader, &call, &mut seen).is_empty());
    }
    let results = r#"{"type":"user","timestamp":"1970-01-01T00:00:01.000Z","message":{"content":[{"tool_use_id":"call-0","content":"discarded_payload_marker"},{"tool_use_id":"call-1","content":"discarded_payload_marker"},{"tool_use_id":"call-256","content":"discarded_payload_marker"}]}}"#;
    assert_eq!(feed(&mut reader, results, &mut seen).len(), 2);
}
