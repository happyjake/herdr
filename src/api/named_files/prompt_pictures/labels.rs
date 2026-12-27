//! Locate labels in the full window, retaining terminal row boundaries.
use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;
use unicode_width::UnicodeWidthStr;

use super::super::plain_row;
use super::index::Index;
use crate::api::schema::{
    NamedFilePart, PaneReadResult, PromptPictureMark, PromptTrailAgent, ReadFormat,
};
use crate::preface;

const MARKS: usize = 128;
static NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[Image #([1-9][0-9]{0,9})\]").expect("image label"));
static CLIP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"📎 ([1-9][0-9]?) image\(s\)").expect("attachment count"));

#[derive(Default)]
struct Block {
    text: String,
    labels: Vec<Label>,
    incomplete: bool,
}
struct Label {
    number: u32,
    parts: Vec<NamedFilePart>,
}

pub(super) fn rows_above(read: &PaneReadResult) -> bool {
    read.has_more.unwrap_or(read.truncated)
}

pub(super) fn marks(index: &Index, text: &str, read: &PaneReadResult) -> Vec<PromptPictureMark> {
    if read.effective_offset.unwrap_or_default() != 0 {
        return Vec::new();
    }
    let screen = blocks(text, index.agent, read.format, read.cols, rows_above(read));
    if screen.iter().all(|block| block.labels.is_empty()) {
        return Vec::new();
    }
    let mut claims = HashMap::new();
    let mut matched = vec![None; screen.len()];
    for (i, block) in screen.iter().enumerate() {
        let Some(label) = block.labels.first() else {
            continue;
        };
        let count = if index.agent == PromptTrailAgent::Agy {
            label.number as usize
        } else {
            0
        };
        let key = index.key(&block.text, count);
        if let Some(earlier) = claims.insert(key, i) {
            matched[earlier] = None;
        } else if !block.incomplete {
            matched[i] = index.matching(&key);
        }
    }
    let mut marks = Vec::new();
    let occupied = read
        .files
        .iter()
        .flatten()
        .chain(read.folders.iter().flatten())
        .flat_map(|mark| &mark.parts)
        .chain(read.commits.iter().flatten().flat_map(|mark| &mark.parts));
    'blocks: for (block, prompt) in screen.into_iter().zip(matched).rev() {
        let Some(prompt) = prompt else { continue };
        let pictures = &prompt.pictures;
        for label in block.labels.into_iter().rev() {
            let picture = match index.agent {
                PromptTrailAgent::Claude | PromptTrailAgent::Codex => {
                    let mut numbered = pictures
                        .iter()
                        .filter(|pic| pic.number == Some(label.number));
                    let first = numbered.next();
                    first.filter(|_| numbered.next().is_none())
                }
                PromptTrailAgent::Agy if pictures.len() == label.number as usize => {
                    pictures.first()
                }
                _ => None,
            };
            let Some(picture) = picture else {
                continue;
            };
            if occupied.clone().any(|other| {
                label.parts.iter().any(|part| {
                    part.line == other.line && part.start < other.end && other.start < part.end
                })
            }) {
                continue;
            }
            marks.push(PromptPictureMark {
                id: picture.id.to_string(),
                parts: label.parts,
            });
            if marks.len() == MARKS {
                break 'blocks;
            }
        }
    }
    marks.reverse();
    marks
}

fn answer_row(row: &str, agent: PromptTrailAgent) -> bool {
    row.starts_with(['⏺', '●', '•'])
        || (agent == PromptTrailAgent::Codex
            && crate::detect::manifest::codex_block_marker_line(row))
}

const BORDER: &str = "────────────────────";

// Look only at the bottom pair of rules. A divider elsewhere in the
// transcript tells us nothing about the next prompt.
fn editor_top(
    text: &str,
    format: ReadFormat,
    marker: &str,
    agent: PromptTrailAgent,
    rows_above: bool,
) -> Option<usize> {
    if !text.contains('─') {
        return None;
    }
    let mut rows = text.lines().rev();
    let mut tail: Vec<String> = Vec::new();
    let mut bottom = None;
    while let Some(raw) = rows.next() {
        let row = plain_row(raw, format, &mut crate::pane::strip_ansi);
        let row = row.trim_end();
        // A Claude status line can continue the lower rule with text.
        let row = if agent == PromptTrailAgent::Claude && row.starts_with(BORDER) {
            BORDER
        } else {
            row
        };
        if row.starts_with("────") && row.chars().all(|c| c == '─') {
            if let Some(end) = bottom {
                // A window can end right at the lower border, before the footer.
                if end == 0 && tail[0] == row {
                    return Some(rows.count());
                }
                tail.push(row.to_owned());
                return preface::seam::bottom_input_box(&tail, &[marker], &[])
                    .map(|_| rows.count());
            }
            if row.chars().count() < 20 {
                return None;
            }
            // A numbered choice list below a divider is a dialog, even
            // when a previous answer ended with another matching rule.
            if tail.windows(2).any(|pair| {
                pair[1].trim_start().starts_with("1. ") && pair[0].trim_start().starts_with("2. ")
            }) {
                return None;
            }
            bottom = Some(tail.len());
        } else if bottom.is_some() && answer_row(row, agent) {
            // Two dividers in answers can surround a real turn.
            return None;
        } else if bottom.is_none()
            && (tail.len() >= 6 || preface::seam::prompt_row(row, &[marker]).is_some())
        {
            return None;
        }
        tail.push(row.to_owned());
    }

    // With the top border clipped, only the draft (possibly padded)
    // can precede the bottom border. Never hide earlier transcript rows.
    if !rows_above {
        return None;
    }
    let body = &tail[bottom? + 1..];
    let first = body.iter().rev().find(|row| !row.is_empty())?;
    preface::seam::prompt_row(first, &[marker])?;
    body.iter()
        .all(|row| !row.trim_start().starts_with('⎿'))
        .then_some(0)
}

fn blocks(
    text: &str,
    agent: PromptTrailAgent,
    format: ReadFormat,
    cols: Option<u16>,
    rows_above: bool,
) -> Vec<Block> {
    let marker = match agent {
        PromptTrailAgent::Claude => preface::claude::PROMPT_MARKER,
        PromptTrailAgent::Codex => preface::codex::PROMPT_MARKER,
        PromptTrailAgent::Agy => preface::agy::PROMPT_MARKER,
        PromptTrailAgent::Pi => return Vec::new(),
    };
    let clip = agent == PromptTrailAgent::Agy;
    if !text.contains(if clip { '📎' } else { '[' }) {
        return Vec::new();
    }
    // Search once across the window. Preserve the complete first candidate
    // row, including any styling or text preceding the marker.
    let Some(initial) = marker.chars().next() else {
        return Vec::new();
    };
    let Some(first) = text.find(initial) else {
        return Vec::new();
    };
    let start = text[..first].rfind('\n').map_or(0, |at| at + 1);
    let first_line = text.as_bytes()[..start]
        .iter()
        .filter(|&&b| b == b'\n')
        .count();
    let mut blocks = Vec::new();
    let mut active: Option<&mut Block> = None;
    let mut wrapped = false;
    let mut previous = text[..start].lines().next_back();
    let editor = editor_top(text, format, marker, agent, rows_above);
    let mut rows = (first_line..editor.unwrap_or(usize::MAX))
        .zip(text[start..].lines())
        .peekable();
    while let Some((line, raw)) = rows.next() {
        let preceding = previous.replace(raw);
        // Only a marker at column zero can start a block. Avoid a
        // substring search on every short output row between prompts.
        if active.is_none()
            && !raw.starts_with(marker)
            && !(format == ReadFormat::Ansi && raw.starts_with('\x1b') && raw.contains(initial))
        {
            continue;
        }
        let row = plain_row(raw, format, &mut crate::pane::strip_ansi);
        if row.trim().is_empty() {
            // A paragraph break allows another indented row, but gives
            // no wrap evidence for a row at column zero.
            wrapped = false;
            continue;
        }
        let start = row
            .strip_prefix(marker)
            .filter(|rest| rest.is_empty() || rest.starts_with(' '));
        if start.is_some() {
            // Only inspect the preceding output row at a candidate start.
            // Exact width matters: a longer logical row is already unwrapped.
            let ambiguous = preceding.zip(cols).is_some_and(|(prior, cols)| {
                if prior.len() < usize::from(cols) {
                    return false;
                }
                let prior = plain_row(prior, format, &mut crate::pane::strip_ansi);
                !prior.trim().is_empty() && prior.width() == usize::from(cols)
            });
            if let Some(previous) = active.take() {
                previous.incomplete |= ambiguous;
            }
            blocks.push(Block {
                incomplete: ambiguous,
                ..Block::default()
            });
            active = blocks.last_mut();
        } else if answer_row(&row, agent)
            || row.starts_with(BORDER)
            || (!wrapped && !row.starts_with(' '))
        {
            active = None;
        }
        let Some(block) = active.as_deref_mut() else {
            continue;
        };
        // A terminal can drop a final space or move a two-cell grapheme
        // down whole. Both leave a row one column short.
        wrapped = cols.is_some_and(|cols| row.width() + 1 >= usize::from(cols));
        // The attachment summary ends the request. Neither it nor any
        // expanded file rows below it belong to the words being matched.
        let summary = clip
            && start.is_none()
            && row
                .split_once('📎')
                .is_some_and(|(prefix, _)| matches!(prefix.trim(), "" | "▸" | "▾"));
        // Claude repeats the labels underneath the prompt. Collect them
        // against that same prompt without adding them to its text.
        let echo = agent == PromptTrailAgent::Claude && row.trim_start().starts_with('⎿');
        if !echo && !summary {
            if start.is_none() {
                block.text.push('\n');
            }
            block.text.push_str(start.unwrap_or(&row).trim());
        }
        if !summary && (clip || !row.contains('[')) {
            continue;
        }
        // The harness can wrap at the label's space before the terminal
        // edge. Only a complete label spanning the rows proves the join.
        let next = rows
            .peek()
            .filter(|_| wrapped || row.trim_end().ends_with("[Image"))
            .map(|(_, row)| plain_row(row, format, &mut crate::pane::strip_ansi));
        collect_labels(block, line, &row, next.as_deref(), clip);
        if block
            .labels
            .last()
            .and_then(|label| label.parts.get(1))
            .is_some_and(|part| part.line == line + 1)
        {
            if echo {
                // The second part finishes this echo, not the prompt text.
                previous = rows.next().map(|(_, raw)| raw);
                wrapped = false;
            } else {
                wrapped = true;
            }
        }
        if summary {
            active = None;
        }
    }
    // Older Codex layouts have no ruled box. Only then is the last
    // prompt marker our evidence for the composer.
    if agent == PromptTrailAgent::Codex && editor.is_none() {
        if let Some(last) = blocks.last_mut() {
            last.incomplete = true;
        }
    }
    blocks
}

fn collect_labels(block: &mut Block, line: usize, row: &str, next: Option<&str>, clip: bool) {
    let pattern = if clip { &*CLIP } else { &*NUMBER };
    let mut joined = String::new();
    let mut indent = 0;
    let mut gap = 0;
    let source = if let Some(next) = next {
        let rest = next.trim_start();
        indent = next[..next.len() - rest.len()].encode_utf16().count();
        joined.push_str(row);
        // Restore a terminal's discarded trailing space only for matching.
        // The wire parts must still be literal slices of the two rows.
        if row.ends_with("[Image") && rest.starts_with('#') {
            joined.push(' ');
            gap = 1;
        }
        joined.push_str(&rest[..rest.floor_char_boundary(32)]);
        &joined
    } else {
        row
    };
    let mut last = 0;
    let mut units = 0;
    for capture in pattern.captures_iter(source) {
        let Some(label) = capture.get(0) else {
            continue;
        };
        if label.start() >= row.len() {
            break;
        }
        // Only the leading paperclip can introduce a sent summary.
        // A draft attachment's filename can itself contain a label.
        if clip && row.find('📎') != Some(label.start()) {
            break;
        }
        let Ok(number) = capture[1].parse() else {
            continue;
        };
        units += row[last..label.start()].encode_utf16().count();
        let end = label.end().min(row.len());
        let text = &row[label.start()..end];
        let start = units;
        units += text.encode_utf16().count();
        last = end;
        let mut parts = vec![NamedFilePart {
            line,
            start,
            end: units,
            text: text.into(),
        }];
        if label.end() > end {
            let text = &source[end + gap..label.end()];
            parts.push(NamedFilePart {
                line: line + 1,
                start: indent,
                end: indent + text.encode_utf16().count(),
                text: text.into(),
            });
        }
        block.labels.push(Label { number, parts });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PromptTrailAgent::{Agy, Claude, Codex};

    #[test]
    fn short_output_rows_preserve_absolute_positions_of_styled_prompts() {
        let prefix = "Output row 1\r\n".repeat(998);
        let screen = blocks(
            &format!("{prefix}\x1b[32m❯\x1b[0m [Image #1] words\nready"),
            Claude,
            ReadFormat::Ansi,
            Some(80),
            false,
        );
        assert_eq!(screen.len(), 1);
        assert_eq!(screen[0].labels[0].parts[0].line, 998);

        let rule = "─".repeat(30);
        let draft = format!("{prefix}{rule}\n❯ [Image #1] words\n{rule}\nfooter");
        assert!(blocks(&draft, Claude, ReadFormat::Text, Some(30), false).is_empty());
    }

    #[test]
    fn ansi_and_wrapped_labels_keep_their_utf16_positions() {
        let screen = blocks(
            "❯ 🙂 \x1b[1m[Ima\x1b[0m\nge #14] more\n\nquoted [Image #14]",
            Claude,
            ReadFormat::Ansi,
            Some(9),
            false,
        );
        let label = &screen[0].labels[0];
        assert_eq!(label.number, 14);
        assert_eq!(label.parts.len(), 2);
        let parts = &label.parts;
        assert_eq!(
            (
                parts[0].line,
                parts[0].start,
                parts[0].end,
                parts[0].text.as_str()
            ),
            (0, 5, 9, "[Ima")
        );
        assert_eq!(
            (
                parts[1].line,
                parts[1].start,
                parts[1].end,
                parts[1].text.as_str()
            ),
            (1, 0, 7, "ge #14]")
        );
    }

    #[test]
    fn matcher_text_keeps_breaks_inside_labels_and_words() {
        let screen = blocks(
            "› look [Ima\nge #5] comp\nare",
            Codex,
            ReadFormat::Text,
            Some(11),
            false,
        );
        assert_eq!(screen[0].text, "look [Ima\nge #5] comp\nare");
        assert_eq!(screen[0].labels[0].parts.len(), 2);

        let screen = blocks(
            "> sample\n  ▸ 📎 2 image(s)",
            Agy,
            ReadFormat::Text,
            None,
            false,
        );
        assert_eq!(screen[0].text, "sample");
    }

    #[test]
    fn a_literal_prompt_marker_disambiguates_the_upload() {
        let screen = blocks(
            "> > Sample\n  ▸ 📎 1 image(s)",
            Agy,
            ReadFormat::Text,
            None,
            false,
        );
        assert_eq!(screen[0].text, "> Sample");
    }

    #[test]
    fn markers_at_column_zero_delimit_all_sent_blocks() {
        let screen = blocks(
            "  › [Image #2]\n› words\n\n› [Image #1] more\n\nquoted [Image #3]",
            Codex,
            ReadFormat::Text,
            None,
            false,
        );
        assert_eq!(screen.len(), 2);
        assert_eq!(screen[0].text, "words");
        assert_eq!(screen[1].labels.len(), 1);
        assert_eq!(screen[1].labels[0].number, 1);
        let screen = blocks(
            "> words\n  ▸ 📎 3 image(s) (preview)\n  1. a.png · image/png\n\n",
            Agy,
            ReadFormat::Text,
            None,
            false,
        );
        assert_eq!(screen[0].labels.len(), 1);
        let label = &screen[0].labels[0];
        assert_eq!(label.number, 3);
        assert_eq!(label.parts[0].text, "📎 3 image(s)");
    }

    #[test]
    fn a_multiline_draft_inside_the_bottom_rules_stays_plain() {
        let screen=blocks("❯ [Image #1]\n\n──────────────────────\n\n❯ [Image #2]\n  ⎿ [Image #2]\n──────────────────────\nfooter",Claude,ReadFormat::Text,None,false);
        assert_eq!(screen.len(), 1);
        assert_eq!(screen[0].labels[0].number, 1);
    }
}
