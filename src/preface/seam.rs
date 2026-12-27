//! Where a client's screen meets its pane's record.
//!
//! A client pages a pane's history with `recent_unwrapped` offset reads and
//! holds every line from its oldest page down to the bottom. It names that
//! oldest line by its offset and its text. The screen is read here the same
//! way, so the offset means the same line — every page from one state of
//! the terminal, so nothing printed between two pages can shift one — and
//! the text re-anchors it when the tail has grown since the client looked.
//!
//! From the anchor down, the record's prompts are matched against the
//! screen's prompt rows, newest first, the way the two have to line up: the
//! newest prompt on screen is one of the record's newest. A row counts as a
//! prompt only when it carries the harness's prompt marker, so an answer or
//! tool output that repeats a prompt's words is never taken for it. An
//! unmatched prompt row may stand for one record prompt drawn another way,
//! and a match may also step over one record prompt whose screen echo was
//! overwritten (at most two across a seam) when the matching row shows only
//! one remaining record prompt and no skipped prompt's words appear on any
//! held non-editor row. The oldest prompt that lines up is the first turn
//! the client holds; every turn older than it is the preface. A turn the
//! anchor cuts through — its prompt above the client's oldest line, some of
//! its answer below — is therefore quoted whole, and a few of its lines
//! show twice.
//!
//! With an anchor but no sent prompts or prompt words held, older record
//! turns precede the screen. The newest prompted turn is still withheld:
//! its answer may be visible or still running. The bottom input editor is
//! excluded from both prompt evidence and the search for prompt words.
//!
//! When the anchor or prompt evidence is ambiguous, there is no preface:
//! guessing could leave out a turn without counting it.

use super::{ReadTurns, Turn};
use crate::api::schema::{Preface, PrefaceReason, PrefaceTurn, TurnStart};

/// Lines one screen page holds: the most an offset read serves.
pub(crate) const PAGE_LINES: u32 = 1000;

/// Screen lines one preface reads at most.
pub(crate) const MAX_SCREEN_LINES: usize = 12_000;

/// How far above its offset the client's oldest line is looked for: the
/// tail may have grown by this much while the client paged.
const ANCHOR_ABOVE: usize = 500;

/// How far below it.
const ANCHOR_BELOW: usize = 50;

/// Record prompts that may sit between two that line up with the screen.
const LOOKBACK: usize = 16;

/// Record prompts with no row on screen that one seam may step over in all,
/// at most one at a single match.
const MAX_LOST_PROMPTS: usize = 2;

/// A row this long or longer that a prompt's first line begins with is
/// that line wrapped.
const WRAPPED_PREFIX_CHARS: usize = 20;

/// Prompted turns one preface carries at most.
pub(crate) const MAX_TURNS: u32 = 200;

/// Wake and task turns one preface carries at most, among the prompted
/// turns it keeps.
pub(crate) const MAX_WAKE_TASK_TURNS: usize = 50;

/// Recent unwrapped history from the bottom up, read from one state of the
/// terminal: its lines top first, and whether history remains above them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Span {
    pub text: String,
    pub has_more: bool,
}

/// Where the client's held screen begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Top<'a> {
    pub offset: Option<u64>,
    /// The client's first held lines, oldest first, from the one at
    /// `offset` down.
    pub lines: Option<&'a [String]>,
}

/// What marks a prompt row on one harness's screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PromptEvidence<'a> {
    /// What the harness draws at column 0 ahead of a prompt (see
    /// [`super::Reader::prompt_markers`]).
    pub markers: &'a [&'a str],
    /// The background the harness lays under a prompt (see
    /// [`super::Reader::prompt_background`]); when set, the screen is read
    /// with its styling and the background is the evidence.
    pub background: Option<[u8; 3]>,
    /// Whether this harness declares a ruled input editor.
    pub editor_box: bool,
}

/// A screen as far up as it was read: `rows[i]` is the line `i` lines up
/// from the bottom.
#[derive(Debug, Default)]
struct Screen {
    rows: Vec<String>,
    /// Whether the read reached the screen's top.
    top: bool,
    /// Whether `rows[i]` is a prompt row by its background; empty unless
    /// the harness sets a prompt apart by one.
    prompts: Vec<bool>,
    /// Input editor rows, bottom first, excluded from both prompt evidence
    /// and the fallback's search for ambiguous prompt words.
    editor: std::ops::Range<usize>,
}

/// The preface one request asks for.
///
/// `evidence` is what marks a prompt row on the harness's screen. `span`
/// reads the screen, styled when `evidence` names a background: asked for
/// more than a number of lines (or the whole screen, up to
/// [`MAX_SCREEN_LINES`]), it answers one span, or nothing when the screen
/// cannot be read that way.
pub(crate) fn preface(
    agent: &str,
    fallback_session_id: &str,
    read: &ReadTurns,
    top: Top<'_>,
    max_turns: u32,
    evidence: PromptEvidence<'_>,
    span: impl FnOnce(usize) -> Option<Span>,
) -> Result<Preface, PrefaceReason> {
    let turns = &read.turns.turns;
    if evidence.markers.is_empty() && evidence.background.is_none() {
        return Err(PrefaceReason::SeamNotFound);
    }
    let want = top.offset.map_or(MAX_SCREEN_LINES, |offset| {
        usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .saturating_add(ANCHOR_ABOVE)
            .min(MAX_SCREEN_LINES)
    });
    let screen = span(want)
        .map(|span| screen_of(span, evidence))
        .ok_or(PrefaceReason::SeamNotFound)?;
    let anchor = anchor(&screen, top).ok_or(PrefaceReason::SeamNotFound)?;
    let held: Vec<(&str, Option<String>)> = screen.rows[..=anchor]
        .iter()
        .enumerate()
        .filter(|(index, _)| !screen.editor.contains(index))
        .map(|(index, row)| {
            let prompt = match evidence.background {
                Some(_) => screen.prompts[index].then(|| crate::prompt_trail::clean(row)),
                None => prompt_row(row, evidence.markers),
            };
            (row.as_str(), prompt)
        })
        .collect();
    let seam = if held
        .iter()
        .any(|(_, prompt)| prompt.as_ref().is_some_and(|words| !words.is_empty()))
    {
        place_prompts(turns, &held)
    } else {
        place_without_prompts(turns, held.iter().map(|(row, _)| *row))
    }
    .ok_or(PrefaceReason::SeamNotFound)?;
    let (kept, omitted) = select(turns, seam, max_turns.min(MAX_TURNS));
    if kept.is_empty() && omitted == 0 {
        return Err(PrefaceReason::NothingAbove);
    }
    Ok(Preface {
        agent: agent.to_string(),
        session_id: read
            .turns
            .session_id
            .clone()
            .unwrap_or_else(|| fallback_session_id.to_string()),
        revision: read.revision.clone(),
        turns: kept.into_iter().map(wire_turn).collect(),
        omitted: u32::try_from(omitted).unwrap_or(u32::MAX),
    })
}

fn wire_turn(turn: &Turn) -> PrefaceTurn {
    PrefaceTurn {
        id: turn.id.clone(),
        at: turn.at,
        start: turn.start,
        prompt: turn.prompt.clone(),
        end: turn.end,
        answer: turn.answer.clone(),
        prompt_cut: turn.prompt_cut,
        answer_cut: turn.answer_cut,
    }
}

/// A span's lines, bottom first, split the way a client splits them; with
/// a prompt background, which of them are prompt rows by it.
fn screen_of(span: Span, evidence: PromptEvidence<'_>) -> Screen {
    let text = span.text.strip_suffix('\n').unwrap_or(&span.text);
    let lines: Vec<&str> = if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n').collect()
    };
    let mut prompts = evidence.background.map_or_else(Vec::new, |background| {
        prompt_rows_by_background(&lines, background)
    });
    prompts.reverse();
    let mut rows: Vec<String> = lines.into_iter().map(row).collect();
    rows.reverse();
    let editor = evidence
        .editor_box
        .then(|| bottom_input_box(&rows, evidence.markers, &prompts))
        .flatten()
        .unwrap_or(0..0);
    Screen {
        rows,
        top: !span.has_more,
        prompts,
        editor,
    }
}

/// A declared editor is the bottom-most pair of identical rule rows, at
/// least 20 columns wide, with one to six status rows below it and prompt
/// evidence inside. Status text is configurable; only rule rows and prompt
/// markers disqualify it.
pub(crate) fn bottom_input_box(
    rows: &[String],
    markers: &[&str],
    prompts: &[bool],
) -> Option<std::ops::Range<usize>> {
    let rule = |row: &str| !row.is_empty() && row.chars().all(|c| c == '─');
    let bottom = rows.iter().position(|row| rule(row))?;
    if !(1..=6).contains(&bottom)
        || rows[bottom].chars().count() < 20
        || rows[..bottom]
            .iter()
            .any(|row| prompt_row(row, markers).is_some())
    {
        return None;
    }
    let top = (bottom + 1..rows.len()).find(|&index| rule(&rows[index]))?;
    if top == bottom + 1 || rows[top] != rows[bottom] {
        return None;
    }
    let has_prompt = (bottom + 1..top).any(|index| {
        prompts.get(index).copied().unwrap_or(false) || prompt_row(&rows[index], markers).is_some()
    });
    if !has_prompt {
        return None;
    }
    Some(bottom + 1..top)
}

/// Which of a screen's styled lines, top first, are prompt rows by their
/// background: a row whose every visible cell is under `background`, and
/// the first such row of its block. A block is a run of rows in that
/// colour — text rows and the padding rows the harness draws around them —
/// so a prompt's later lines are no prompt rows of their own.
///
/// A block is known to start only below a row outside it. One that runs
/// into the top of what was read may have lost its start to eviction or a
/// handoff, so its first surviving row could be any line of the prompt,
/// and none of its rows stands for a prompt.
fn prompt_rows_by_background(lines: &[&str], background: [u8; 3]) -> Vec<bool> {
    let mut block_has_text = true;
    lines
        .iter()
        .map(|line| match shade(line, background) {
            Shade::Text { under: true } => !std::mem::replace(&mut block_has_text, true),
            Shade::Blank { coloured: true } => false,
            Shade::Text { under: false } | Shade::Blank { coloured: false } => {
                block_has_text = false;
                false
            }
        })
        .collect()
}

/// How one styled line sits against a background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shade {
    /// It shows text; `under` when every visible cell is in the background.
    Text { under: bool },
    /// It shows none; `coloured` when any of its cells is in the background.
    Blank { coloured: bool },
}

fn shade(line: &str, background: [u8; 3]) -> Shade {
    let mut current: Option<[u8; 3]> = None;
    let mut visible = false;
    let mut under = true;
    let mut coloured = false;
    let mut chars = line.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\u{1b}' {
            match chars.next() {
                Some('[') => {
                    let mut params = String::new();
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            if next == 'm' {
                                apply_sgr_background(&params, &mut current);
                            }
                            break;
                        }
                        params.push(next);
                    }
                }
                Some(']') => {
                    while let Some(next) = chars.next() {
                        if next == '\u{7}' {
                            break;
                        }
                        if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if character.is_control() {
            continue;
        }
        let in_background = current == Some(background);
        if character.is_whitespace() {
            coloured |= in_background;
        } else {
            visible = true;
            under &= in_background;
        }
    }
    if visible {
        Shade::Text { under }
    } else {
        Shade::Blank { coloured }
    }
}

/// Follow one SGR sequence's effect on the background: a truecolour one is
/// kept, and anything else that sets or resets it is no colour this
/// compares against. Colour arguments of the other attributes are stepped
/// over so they are never read as codes of their own.
fn apply_sgr_background(params: &str, current: &mut Option<[u8; 3]>) {
    let codes: Vec<&str> = params.split(';').collect();
    let mut index = 0;
    while index < codes.len() {
        let code = codes[index];
        index += 1;
        if code.contains(':') {
            let parts: Vec<&str> = code.split(':').collect();
            if parts[0] == "48" {
                *current = (parts.get(1) == Some(&"2") && parts.len() >= 5)
                    .then(|| rgb(&parts[parts.len() - 3..]))
                    .flatten();
            }
            continue;
        }
        match code {
            "" | "0" | "49" => *current = None,
            "38" | "48" | "58" => {
                let set = match codes.get(index) {
                    Some(&"2") => {
                        let colour = codes.get(index + 1..index + 4).and_then(rgb);
                        index += 4;
                        colour
                    }
                    Some(&"5") => {
                        index += 2;
                        None
                    }
                    _ => None,
                };
                if code == "48" {
                    *current = set;
                }
            }
            _ => {
                if matches!(code.parse::<u16>(), Ok(40..=47 | 100..=107)) {
                    *current = None;
                }
            }
        }
    }
}

fn rgb(parts: &[&str]) -> Option<[u8; 3]> {
    match parts {
        [r, g, b] => Some([r.parse().ok()?, g.parse().ok()?, b.parse().ok()?]),
        _ => None,
    }
}

/// One screen line as the two sides compare it: no styling, no carriage
/// returns, no trailing blanks.
fn row(line: &str) -> String {
    crate::pane::strip_ansi(line)
        .replace('\r', "")
        .trim_end()
        .to_string()
}

/// Where in the screen the client's oldest held line is now.
///
/// The client's first held lines are looked for as one run, top line
/// within a margin around its offset and each next line one row below, and
/// the run must be there exactly once. A run that repeats nearby — blank
/// lines, most often — names no one place: taking its nearest copy on a
/// screen that moved would hand the client turns it already holds, or take
/// from it turns it does not. The anchor is the run's first line.
fn anchor(screen: &Screen, top: Top<'_>) -> Option<usize> {
    let Some(offset) = top.offset else {
        return (screen.top && !screen.rows.is_empty()).then(|| screen.rows.len() - 1);
    };
    let wanted: Vec<String> = top.lines?.iter().map(|line| row(line)).collect();
    let below = wanted.len().checked_sub(1)?;
    let offset = usize::try_from(offset).ok()?;
    let low = offset.saturating_sub(ANCHOR_BELOW).max(below);
    let high = offset
        .saturating_add(ANCHOR_ABOVE)
        .min(screen.rows.len().checked_sub(1)?);
    let mut found = (low..=high).filter(|first| {
        wanted
            .iter()
            .enumerate()
            .all(|(step, line)| screen.rows[first - step] == *line)
    });
    let only = found.next()?;
    found.next().is_none().then_some(only)
}

/// With no sent prompts held, the newest prompted turn may account for the
/// visible answer. Keep that turn out of the preface. Prompt words without
/// the harness's evidence are ambiguous, so they still refuse the seam.
fn place_without_prompts<'a>(turns: &[Turn], held: impl Iterator<Item = &'a str>) -> Option<usize> {
    for line in held {
        if row_shows(
            line,
            turns
                .iter()
                .filter(|turn| turn.start == TurnStart::Prompt)
                .filter_map(|turn| turn.head.as_deref()),
        ) {
            return None;
        }
    }
    turns
        .iter()
        .rposition(|turn| turn.start == TurnStart::Prompt)
}

/// Whether a held row shows any of `heads`, as it stands or after a
/// leading non-alphanumeric glyph and space.
fn row_shows<'a>(line: &str, mut heads: impl Iterator<Item = &'a str>) -> bool {
    let cleaned = crate::prompt_trail::clean(line);
    let words = cleaned
        .chars()
        .next()
        .filter(|glyph| !glyph.is_alphanumeric())
        .and_then(|glyph| cleaned[glyph.len_utf8()..].strip_prefix(' '))
        .unwrap_or(&cleaned);
    heads.any(|head| shows(&cleaned, head) || shows(words, head))
}

#[cfg(test)]
fn place<'a>(
    turns: &[Turn],
    markers: &[&str],
    held_bottom_first: impl Iterator<Item = &'a str>,
) -> Option<usize> {
    let held: Vec<(&str, Option<String>)> = held_bottom_first
        .map(|line| (line, prompt_row(line, markers)))
        .collect();
    place_prompts(turns, &held)
}

/// The index of the oldest turn whose prompt the held rows show, when the
/// record's prompts line up with them beyond doubt.
///
/// Each held non-editor row, bottom first, carries its raw line and its
/// words as a prompt when it is a prompt row. Prompts are walked from the
/// newest back within [`LOOKBACK`], so a prompt that repeats is matched
/// where its neighbours say it is. A prompt row that matches no record
/// prompt is a prompt drawn some other way (a paste shown as a
/// placeholder, say), and each such row may account for one record prompt
/// that lines up with nothing (`lost = back - unaccounted <= 0`).
///
/// One record prompt beyond `unaccounted` (`lost == 1`) may also be stepped
/// over when its screen echo was overwritten, up to [`MAX_LOST_PROMPTS`]
/// across the seam, provided the matching row [`shows`] only one remaining
/// record prompt and no skipped prompt's head appears on any held
/// non-editor row. A match that would leave two or more prompts
/// unaccounted (`lost >= 2`) refuses the seam.
fn place_prompts(turns: &[Turn], held_bottom_first: &[(&str, Option<String>)]) -> Option<usize> {
    let prompted: Vec<usize> = turns
        .iter()
        .enumerate()
        .filter(|(_, turn)| turn.start == TurnStart::Prompt && turn.head.is_some())
        .map(|(index, _)| index)
        .collect();
    let mut remaining = prompted.len();
    let mut unaccounted = 0usize;
    let mut skips = 0usize;
    let mut seam = None;
    for (_, line) in held_bottom_first {
        if remaining == 0 {
            break;
        }
        let Some(line) = line.as_deref() else {
            continue;
        };
        if line.is_empty() {
            continue;
        }
        let matched = (0..LOOKBACK.min(remaining)).find(|back| {
            turns[prompted[remaining - 1 - back]]
                .head
                .as_deref()
                .is_some_and(|head| shows(line, head))
        });
        match matched {
            Some(back) if back <= unaccounted => {
                seam = Some(prompted[remaining - 1 - back]);
                remaining -= back + 1;
                unaccounted = 0;
            }
            Some(back) => {
                let lost = back - unaccounted;
                if lost > 1 || skips >= MAX_LOST_PROMPTS {
                    return None;
                }
                let matches = prompted[..remaining]
                    .iter()
                    .filter(|&&index| {
                        turns[index]
                            .head
                            .as_deref()
                            .is_some_and(|head| shows(line, head))
                    })
                    .count();
                if matches != 1 {
                    return None;
                }
                let skipped = &prompted[remaining - back..remaining];
                if held_bottom_first.iter().any(|(row, _)| {
                    row_shows(
                        row,
                        skipped
                            .iter()
                            .filter_map(|&index| turns[index].head.as_deref()),
                    )
                }) {
                    return None;
                }
                skips += 1;
                seam = Some(prompted[remaining - 1 - back]);
                remaining -= back + 1;
                unaccounted = 0;
            }
            None => unaccounted += 1,
        }
    }
    if seam.is_some() && skips > 0 {
        tracing::debug!(skips, "preface seam skipped lost prompt echo");
    }
    seam
}

/// A row's words as a prompt, when the row is one: it begins at column 0
/// with one of the harness's prompt markers, followed by a space or
/// nothing.
pub(crate) fn prompt_row(line: &str, markers: &[&str]) -> Option<String> {
    markers.iter().find_map(|marker| {
        let rest = line.strip_prefix(marker)?;
        (rest.is_empty() || rest.starts_with(' ')).then(|| crate::prompt_trail::clean(rest))
    })
}

/// Whether a row shows a prompt's first line: all of it, or the start of it
/// wrapped where the harness wrapped it.
fn shows(row: &str, head: &str) -> bool {
    row == head
        || (head.starts_with(row) && row.chars().count() >= WRAPPED_PREFIX_CHARS)
        || (row.starts_with(head) && head.chars().count() >= WRAPPED_PREFIX_CHARS)
}

/// The turns older than the seam a preface carries, oldest first, and how
/// many of them it leaves out.
///
/// The newest `max_turns` prompted turns are kept, with the wake and task
/// turns among them up to their own cap, newest first; everything older
/// is counted rather than sent. The seam is itself one of the record's
/// turns, so the newest turn — the one that may still be running — is
/// never older than it and never sent; an older turn the record left open
/// is kept as it is.
fn select(turns: &[Turn], seam: usize, max_turns: u32) -> (Vec<&Turn>, usize) {
    let span = &turns[..seam.min(turns.len())];
    let prompted: Vec<usize> = span
        .iter()
        .enumerate()
        .filter(|(_, turn)| turn.start == TurnStart::Prompt)
        .map(|(index, _)| index)
        .collect();
    let max_turns = usize::try_from(max_turns).unwrap_or(usize::MAX);
    let first = if max_turns == 0 {
        span.len()
    } else if prompted.is_empty() {
        0
    } else {
        prompted[prompted.len().saturating_sub(max_turns)]
    };
    let mut wake_or_task = 0;
    let mut kept: Vec<&Turn> = span[first..]
        .iter()
        .rev()
        .filter(|turn| {
            if turn.start == TurnStart::Prompt {
                return true;
            }
            wake_or_task += 1;
            wake_or_task <= MAX_WAKE_TASK_TURNS
        })
        .collect();
    kept.reverse();
    let omitted = span.len() - kept.len();
    (kept, omitted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::strip_ansi;

    #[test]
    fn styling_is_no_part_of_a_line() {
        assert_eq!(
            strip_ansi("\u{1b}[38;2;153;153;153m❯ \u{1b}[0mhello\u{1b}]8;;https://x\u{7}link\u{1b}]8;;\u{1b}\\"),
            "❯ hellolink"
        );
        assert_eq!(row("  text \u{1b}[0m  \r"), "  text");
    }

    #[test]
    fn a_wrapped_prompt_row_shows_its_prompt_but_a_short_one_must_be_whole() {
        let markers = ["\u{276f}", ">"];
        let prompt_row = |line: &str| prompt_row(line, &markers).expect("a prompt row");
        let head = "trace why the ferry timetable importer drops the last sailing of the day";
        assert!(shows(&prompt_row("❯ trace why the ferry timetable"), head));
        assert!(shows(
            &prompt_row(
                "> trace why the ferry timetable importer drops the last sailing of the day"
            ),
            head
        ));
        assert!(
            !shows(&prompt_row("❯ trace why"), head),
            "too short to be a wrapped row"
        );
        assert!(shows(&prompt_row("❯ yes"), "yes"));
        assert!(!shows(&prompt_row("❯ yes, and more"), "yes"));
    }

    #[test]
    fn only_a_row_with_the_marker_at_column_zero_is_a_prompt_row() {
        let markers = ["\u{276f}"];
        assert_eq!(
            prompt_row("❯ map  the piers", &markers).as_deref(),
            Some("map the piers")
        );
        assert_eq!(prompt_row("❯ ", &markers).as_deref(), Some(""));
        // A marker run into a word, an indented one, and none at all.
        assert_eq!(prompt_row("❯not a marker", &markers), None);
        assert_eq!(prompt_row("  ❯ map the piers", &markers), None);
        assert_eq!(prompt_row("map the piers", &markers), None);
        assert_eq!(prompt_row("⏺ map the piers", &markers), None);
    }

    fn turn(index: usize, start: TurnStart) -> Turn {
        let prompt = (start == TurnStart::Prompt).then(|| format!("prompt number {index}"));
        let mut turn = Turn::started(format!("t{index}"), index as u64, start, prompt);
        turn.answer("an answer");
        turn
    }

    #[test]
    fn wake_and_task_turns_ride_along_under_their_own_cap() {
        // Prompted turns at either end, and more wake and task turns than
        // the cap between them.
        let mut turns = vec![turn(0, TurnStart::Prompt)];
        turns.extend((1..=MAX_WAKE_TASK_TURNS + 10).map(|index| {
            turn(
                index,
                if index % 2 == 0 {
                    TurnStart::Wake
                } else {
                    TurnStart::Task
                },
            )
        }));
        let last_prompt = turns.len();
        turns.push(turn(last_prompt, TurnStart::Prompt));
        turns.push(turn(last_prompt + 1, TurnStart::Prompt));

        let (kept, omitted) = select(&turns, last_prompt + 1, MAX_TURNS);
        assert_eq!(omitted, 10);
        assert_eq!(kept.len(), MAX_WAKE_TASK_TURNS + 2);
        assert_eq!(
            kept[0].id, "t0",
            "a prompted turn is never dropped for the cap"
        );
        // The newest wake and task turns are the ones kept.
        assert_eq!(kept[1].id, "t11");
        assert_eq!(
            kept.last().map(|turn| turn.id.as_str()),
            Some(format!("t{last_prompt}").as_str())
        );

        // With no room for prompted turns, nothing is sent and everything is
        // counted.
        let (kept, omitted) = select(&turns, last_prompt + 1, 0);
        assert!(kept.is_empty());
        assert_eq!(omitted, last_prompt + 1);
    }

    #[test]
    fn a_repeated_prompt_is_placed_where_its_neighbours_say() {
        let turns: Vec<Turn> = ["continue", "map the piers", "continue", "continue"]
            .iter()
            .enumerate()
            .map(|(index, text)| {
                Turn::started(
                    format!("t{index}"),
                    index as u64,
                    TurnStart::Prompt,
                    Some(text.to_string()),
                )
            })
            .collect();
        // The screen shows the last two prompts only.
        let held = ["❯ continue", "  output", "❯ continue", "  output", "❯ "];
        assert_eq!(place(&turns, &MARKERS, held.iter().rev().copied()), Some(2));
        // And all four.
        let held = ["❯ continue", "❯ map the piers", "❯ continue", "❯ continue"];
        assert_eq!(place(&turns, &MARKERS, held.iter().rev().copied()), Some(0));
        // None of them.
        assert_eq!(
            place(&turns, &MARKERS, ["❯ something else"].into_iter()),
            None
        );
    }

    const MARKERS: [&str; 1] = ["\u{276f}"];

    fn prompted(texts: &[&str]) -> ReadTurns {
        let turns = texts
            .iter()
            .enumerate()
            .map(|(index, text)| {
                let mut turn = Turn::started(
                    format!("t{index}"),
                    index as u64,
                    TurnStart::Prompt,
                    Some(text.to_string()),
                );
                turn.answer(&format!("answer to {text}"));
                turn
            })
            .collect();
        ReadTurns {
            revision: "r".into(),
            turns: std::sync::Arc::new(super::super::RecordTurns {
                session_id: Some("s".into()),
                turns,
            }),
        }
    }

    fn preface_of(
        read: &ReadTurns,
        rows: &[&str],
        top: Top<'_>,
    ) -> Result<Vec<String>, PrefaceReason> {
        let text = rows.join("\n");
        preface(
            "claude",
            "s",
            read,
            top,
            MAX_TURNS,
            PromptEvidence {
                markers: &MARKERS,
                background: None,
                editor_box: true,
            },
            |_| {
                Some(Span {
                    text,
                    has_more: false,
                })
            },
        )
        .map(|preface| {
            preface
                .turns
                .into_iter()
                .filter_map(|turn| turn.prompt)
                .collect()
        })
    }

    fn run(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|line| line.to_string()).collect()
    }

    /// The client's oldest line repeats near its offset, and the screen has
    /// grown since: the copy now at the offset is not the client's. Alone it
    /// names no place; with the lines the client holds below it, it does.
    #[test]
    fn an_anchor_run_must_occur_once_near_its_offset() {
        let read = prompted(&["prompt A", "prompt B", "prompt C"]);
        let before = [
            "❯ prompt A",
            "⏺ answer A",
            "",
            "❯ prompt B",
            "⏺ answer B",
            "",
            "❯ prompt C",
            "⏺ answer C",
            "❯ ",
        ];
        // The client holds from the first blank row, offset 6, so it holds
        // prompt B and prompt C.
        assert_eq!(before.len() - 1 - 2, 6);
        // Three rows printed above the footer move the second blank row to
        // offset 6.
        let mut after = before[..8].to_vec();
        after.extend(["⏺ more", "⏺ more still", "⏺ and more"]);
        after.push("❯ ");
        assert_eq!(after[after.len() - 1 - 6], "");

        let blank = run(&[""]);
        let top = Top {
            offset: Some(6),
            lines: Some(&blank),
        };
        assert_eq!(
            preface_of(&read, &after, top),
            Err(PrefaceReason::SeamNotFound)
        );

        // The blank row and the prompt below it occur once.
        let held = run(&["", "❯ prompt B"]);
        let top = Top {
            offset: Some(6),
            lines: Some(&held),
        };
        assert_eq!(
            preface_of(&read, &after, top),
            Ok(vec!["prompt A".to_string()])
        );
        // Styling and trailing blanks are no part of either side.
        let styled = run(&["  \u{1b}[0m", "\u{1b}[1m❯ prompt B\u{1b}[0m  "]);
        let top = Top {
            offset: Some(6),
            lines: Some(&styled),
        };
        assert_eq!(
            preface_of(&read, &after, top),
            Ok(vec!["prompt A".to_string()])
        );

        // A run of nothing but blank rows that repeats still names no place.
        let mut blanks = after[..3].to_vec();
        blanks.extend([
            "",
            "❯ prompt B",
            "⏺ answer B",
            "",
            "",
            "❯ prompt C",
            "⏺ answer C",
            "❯ ",
        ]);
        let two_blank = run(&["", ""]);
        let top = Top {
            offset: Some(8),
            lines: Some(&two_blank),
        };
        // The client's pair sits at offset 8; the same pair sits at 4.
        assert_eq!(blanks.len() - 1 - 8, 2);
        assert_eq!(&blanks[2..4], &["", ""]);
        assert_eq!(&blanks[6..8], &["", ""]);
        assert_eq!(
            preface_of(&read, &blanks, top),
            Err(PrefaceReason::SeamNotFound)
        );

        // A line that appears once near its offset still anchors after the
        // same growth.
        let unique = run(&["⏺ answer A"]);
        let top = Top {
            offset: Some(7),
            lines: Some(&unique),
        };
        assert_eq!(
            preface_of(&read, &after, top),
            Ok(vec!["prompt A".to_string()])
        );
    }

    /// An answer that repeats a prompt's words is not the prompt.
    #[test]
    fn a_row_without_the_prompt_marker_never_stands_for_a_prompt() {
        let read = prompted(&["old work", "continue", "continue"]);
        let held = ["❯ continue", "⏺ Summary", "  continue", "❯ "];
        let top = Top {
            offset: None,
            lines: None,
        };
        // The client holds only the newest turn; both turns before it are
        // its preface, none left out.
        assert_eq!(
            preface_of(&read, &held, top),
            Ok(vec!["old work".to_string(), "continue".to_string()])
        );
    }

    /// A lost echo with the prompts around it lining up places the seam; a
    /// prompt drawn some other way still has a row standing for it.
    #[test]
    fn a_record_prompt_whose_echo_was_lost_is_stepped_over() {
        let read = prompted(&["map the piers", "chart the tides", "print the map"]);
        let top = Top {
            offset: None,
            lines: None,
        };
        // "chart the tides" is not on the screen at all: one lost echo is
        // stepped over.
        assert_eq!(
            preface_of(
                &read,
                &["❯ map the piers", "⏺ done", "❯ print the map", "❯ "],
                top
            ),
            Err(PrefaceReason::NothingAbove)
        );
        // Drawn some other way, it has a prompt row standing for it.
        assert_eq!(
            preface_of(
                &read,
                &[
                    "❯ map the piers",
                    "❯ [Pasted text #1 +4 lines]",
                    "❯ print the map",
                    "❯ "
                ],
                top
            ),
            Err(PrefaceReason::NothingAbove)
        );
    }

    #[test]
    fn one_lost_prompt_echo_still_places_the_seam() {
        let read = prompted(&["prompt A", "prompt B", "prompt C", "prompt D", "prompt E"]);
        let top = Top {
            offset: None,
            lines: None,
        };
        let rows = [
            "❯ prompt B",
            "⏺ answer B",
            "❯ prompt C",
            "⏺ answer C",
            "❯ prompt E",
            "⏺ answer E",
            "❯ ",
        ];
        let got = preface(
            "claude",
            "s",
            &read,
            top,
            MAX_TURNS,
            PromptEvidence {
                markers: &MARKERS,
                background: None,
                editor_box: true,
            },
            |_| {
                Some(Span {
                    text: rows.join("\n"),
                    has_more: false,
                })
            },
        )
        .expect("a preface");
        assert_eq!(got.omitted, 0);
        let prompts: Vec<_> = got
            .turns
            .into_iter()
            .filter_map(|turn| turn.prompt)
            .collect();
        assert_eq!(prompts, vec!["prompt A".to_string()]);
        assert!(!prompts.iter().any(|prompt| prompt == "prompt D"));
    }

    #[test]
    fn one_lost_prompt_echo_and_an_unmatched_prompt_row_combine() {
        let read = prompted(&["prompt Z", "prompt A", "prompt P", "prompt B", "prompt C"]);
        let top = Top {
            offset: None,
            lines: None,
        };
        assert_eq!(
            preface_of(
                &read,
                &["❯ prompt A", "❯ [Pasted text]", "❯ prompt C", "❯ ",],
                top
            ),
            Ok(vec!["prompt Z".to_string()])
        );
    }

    #[test]
    fn a_repeated_prompt_cannot_skip_a_lost_echo_but_places_without_skipping() {
        let read = prompted(&[
            "prompt A", "yes", "prompt B", "yes", "prompt C", "yes", "prompt D", "prompt E",
        ]);
        let top = Top {
            offset: None,
            lines: None,
        };
        assert_eq!(
            preface_of(&read, &["❯ yes", "❯ prompt E", "❯ "], top),
            Err(PrefaceReason::SeamNotFound)
        );
        assert_eq!(
            preface_of(&read, &["❯ yes", "❯ prompt D", "❯ prompt E", "❯ "], top),
            Ok(vec![
                "prompt A".to_string(),
                "yes".to_string(),
                "prompt B".to_string(),
                "yes".to_string(),
                "prompt C".to_string(),
            ])
        );
        // A repeat older than LOOKBACK still disqualifies a skip.
        let mut long_prompts = vec!["prompt A".to_string(), "yes".to_string()];
        long_prompts.extend((0..LOOKBACK + 2).map(|index| format!("distinct {index}")));
        long_prompts.extend(["yes", "prompt D", "prompt E"].map(str::to_string));
        let long_refs: Vec<&str> = long_prompts.iter().map(String::as_str).collect();
        let long_read = prompted(&long_refs);
        assert_eq!(
            preface_of(&long_read, &["❯ yes", "❯ prompt E", "❯ "], top),
            Err(PrefaceReason::SeamNotFound)
        );
    }

    #[test]
    fn a_skipping_prompt_row_whose_wrapped_prefix_matches_two_heads_places_no_seam() {
        let read = prompted(&[
            "prompt A",
            "deploy it when the app lands and tell me",
            "prompt B",
            "deploy it when the app lands",
            "prompt D",
            "prompt E",
        ]);
        let top = Top {
            offset: None,
            lines: None,
        };
        assert_eq!(
            preface_of(
                &read,
                &["❯ deploy it when the app lands", "❯ prompt E", "❯ ",],
                top
            ),
            Err(PrefaceReason::SeamNotFound)
        );
    }

    #[test]
    fn a_lost_prompt_echo_at_the_bottom_above_an_editor_box_still_places_the_seam() {
        let read = prompted(&["prompt A", "prompt B", "prompt C"]);
        let rule = "─".repeat(40);
        let top = Top {
            offset: None,
            lines: None,
        };
        assert_eq!(
            preface_of(
                &read,
                &[
                    "❯ prompt B",
                    "⏺ Starting build",
                    &rule,
                    "❯ ",
                    &rule,
                    "  ? for shortcuts",
                ],
                top
            ),
            Ok(vec!["prompt A".to_string()])
        );
    }

    #[test]
    fn two_adjacent_lost_prompt_echoes_place_no_seam() {
        let read = prompted(&["prompt A", "prompt B", "prompt C", "prompt D", "prompt E"]);
        let top = Top {
            offset: None,
            lines: None,
        };
        assert_eq!(
            preface_of(&read, &["❯ prompt B", "❯ prompt E", "❯ "], top),
            Err(PrefaceReason::SeamNotFound)
        );
    }

    #[test]
    fn at_most_two_single_lost_prompt_echoes_are_allowed_per_seam() {
        let read = prompted(&[
            "prompt A", "prompt B", "prompt C", "prompt D", "prompt E", "prompt F", "prompt G",
            "prompt H",
        ]);
        let top = Top {
            offset: None,
            lines: None,
        };
        // Two separate single losses (C and E lost) place the seam at B.
        assert_eq!(
            preface_of(
                &read,
                &[
                    "❯ prompt B",
                    "❯ prompt D",
                    "❯ prompt F",
                    "❯ prompt G",
                    "❯ prompt H",
                    "❯ ",
                ],
                top
            ),
            Ok(vec!["prompt A".to_string()])
        );
        // Three separate single losses (C, E, and G lost) refuse the seam.
        assert_eq!(
            preface_of(
                &read,
                &["❯ prompt B", "❯ prompt D", "❯ prompt F", "❯ prompt H", "❯ ",],
                top
            ),
            Err(PrefaceReason::SeamNotFound)
        );
    }

    #[test]
    fn a_lost_prompt_whose_words_appear_on_an_unmarked_row_places_no_seam() {
        let read = prompted(&["prompt A", "prompt B", "prompt C", "prompt D"]);
        let top = Top {
            offset: None,
            lines: None,
        };
        for unmarked in ["prompt C", "  prompt C", "⏺ prompt C"] {
            assert_eq!(
                preface_of(&read, &["❯ prompt B", unmarked, "❯ prompt D", "❯ "], top),
                Err(PrefaceReason::SeamNotFound),
                "{unmarked}"
            );
        }
    }

    #[test]
    fn a_placed_screen_without_prompt_rows_prefaces_all_but_the_newest_prompt() {
        let read = prompted(&["prompt one", "prompt two", "prompt three"]);
        let held = run(&["an unrelated answer"]);
        let top = Top {
            offset: Some(1),
            lines: Some(&held),
        };
        assert_eq!(
            preface_of(&read, &["an unrelated answer", "more output"], top),
            Ok(vec!["prompt one".into(), "prompt two".into()])
        );
        // Only the rows the client holds decide the seam.
        assert_eq!(
            preface_of(
                &read,
                &["prompt one", "an unrelated answer", "more output"],
                top
            ),
            Ok(vec!["prompt one".into(), "prompt two".into()])
        );
        assert_eq!(
            preface_of(&read, &["a different answer", "more output"], top),
            Err(PrefaceReason::SeamNotFound),
            "the anchor must still be placed"
        );
        assert_eq!(
            preface_of(&prompted(&[]), &["an unrelated answer", "more output"], top),
            Err(PrefaceReason::SeamNotFound),
            "the record needs a prompted turn"
        );
    }

    fn preface_for_agent(
        agent: crate::api::schema::PromptTrailAgent,
        read: &ReadTurns,
        rows: &[&str],
    ) -> Result<Vec<String>, PrefaceReason> {
        let reader = super::super::reader_for(agent).expect("a reader");
        preface(
            super::super::agent_name(agent),
            "s",
            read,
            Top {
                offset: None,
                lines: None,
            },
            MAX_TURNS,
            PromptEvidence {
                markers: reader.prompt_markers(),
                background: reader.prompt_background(),
                editor_box: reader.editor_box(),
            },
            |_| {
                Some(Span {
                    text: rows.join("\n"),
                    has_more: false,
                })
            },
        )
        .map(|preface| {
            preface
                .turns
                .into_iter()
                .filter_map(|turn| turn.prompt)
                .collect()
        })
    }

    #[test]
    fn literal_prompt_heads_keep_their_leading_glyph_without_background_evidence() {
        let read = prompted(&["- audit parser", "- watch deployment"]);
        assert_eq!(
            preface_for_agent(
                crate::api::schema::PromptTrailAgent::Pi,
                &read,
                &["- audit parser", "an answer", "- watch deployment"],
            ),
            Err(PrefaceReason::SeamNotFound)
        );
    }

    #[test]
    fn empty_marker_rows_do_not_block_a_resumed_screens_preface() {
        let read = prompted(&["prompt one", "prompt two", "prompt three"]);
        for (agent, editor) in [
            (crate::api::schema::PromptTrailAgent::Codex, "› "),
            (crate::api::schema::PromptTrailAgent::Claude, "❯ "),
        ] {
            assert_eq!(
                preface_for_agent(agent, &read, &["unrelated output", editor]),
                Ok(vec!["prompt one".into(), "prompt two".into()]),
                "{agent:?}",
            );
        }
    }

    #[test]
    fn claude_custom_status_lines_allow_an_empty_editor() {
        assert_claude_custom_status_editor("");
    }

    #[test]
    fn claude_custom_status_lines_allow_an_unsent_draft() {
        assert_claude_custom_status_editor("an unsent draft");
    }

    fn assert_claude_custom_status_editor(draft: &str) {
        let read = prompted(&["prompt one", "prompt two", "prompt three"]);
        let rule = "─".repeat(40);
        let editor = format!("❯ {draft}");
        assert_eq!(
            preface_for_agent(
                crate::api::schema::PromptTrailAgent::Claude,
                &read,
                &[
                    "unrelated output",
                    &rule,
                    &editor,
                    &rule,
                    "  workspace · main · 0% · model · $1.00",
                    "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
                ],
            ),
            Ok(vec!["prompt one".into(), "prompt two".into()]),
        );
    }

    #[test]
    fn other_harnesses_never_hide_prompt_text_between_rule_pairs() {
        let read = prompted(&["prompt one", "prompt two"]);
        for agent in [
            crate::api::schema::PromptTrailAgent::Codex,
            crate::api::schema::PromptTrailAgent::Pi,
        ] {
            for (width, footer) in [(10, false), (40, true)] {
                let rule = "─".repeat(width);
                let mut rows = vec![rule.as_str(), "❯ prompt one", rule.as_str()];
                if footer {
                    rows.push("  ? for shortcuts");
                }
                assert_eq!(
                    preface_for_agent(agent, &read, &rows),
                    Err(PrefaceReason::SeamNotFound),
                    "{agent:?}, width {width}"
                );
            }
        }
    }

    #[test]
    fn claude_does_not_hide_an_editor_with_seven_rows_below_it() {
        let read = prompted(&["prompt one", "prompt two", "prompt three"]);
        let rule = "─".repeat(40);
        let mut rows = vec![
            "unrelated output",
            rule.as_str(),
            "❯ an unsent draft",
            rule.as_str(),
        ];
        rows.extend(std::iter::repeat_n("  ? for shortcuts", 7));
        assert_eq!(
            preface_for_agent(crate::api::schema::PromptTrailAgent::Claude, &read, &rows),
            Err(PrefaceReason::SeamNotFound)
        );
    }

    #[test]
    fn declared_editor_boxes_require_width_and_footer_evidence() {
        let read = prompted(&["prompt one", "prompt two", "prompt three"]);
        for (width, footer, excluded) in [
            (20, vec!["custom status"], true),
            (20, vec!["custom status"; 6], true),
            (20, vec![], false),
            (19, vec!["custom status"], false),
            (40, vec!["❯ "], false),
        ] {
            let rule = "─".repeat(width);
            let mut rows = vec![
                "unrelated output",
                rule.as_str(),
                "❯ unsent draft",
                rule.as_str(),
            ];
            rows.extend(footer);
            let expected = if excluded {
                Ok(vec!["prompt one".into(), "prompt two".into()])
            } else {
                Err(PrefaceReason::SeamNotFound)
            };
            assert_eq!(
                preface_for_agent(crate::api::schema::PromptTrailAgent::Claude, &read, &rows),
                expected,
                "width {width}, rows {rows:?}",
            );
        }
    }

    #[test]
    fn prompt_words_without_prompt_evidence_still_refuse_the_seam() {
        let read = prompted(&[
            "prompt one",
            "a sufficiently long prompt whose wrapped head is still recognisable",
            "prompt three",
        ]);
        for row in [
            "prompt one",
            "  prompt   one",
            "  ⏺ prompt one",
            "  > prompt one",
            "  ⏺ a sufficiently long prompt whose",
        ] {
            assert_eq!(
                preface_of(
                    &read,
                    &[row, "an unrelated answer"],
                    Top {
                        offset: None,
                        lines: None
                    }
                ),
                Err(PrefaceReason::SeamNotFound),
                "{row}"
            );
        }
    }

    #[test]
    fn drafts_in_the_bottom_input_box_are_not_marker_prompts() {
        assert_editor_drafts_are_not_prompts(None);
    }

    #[test]
    fn drafts_in_the_bottom_input_box_are_not_background_prompts() {
        assert_editor_drafts_are_not_prompts(Some([20, 30, 40]));
    }

    fn assert_editor_drafts_are_not_prompts(background: Option<[u8; 3]>) {
        let read = prompted(&["prompt one", "prompt two", "prompt three"]);
        let rule = "─".repeat(40);
        for draft in [
            "an unsent draft",
            "prompt one",
            "an unsent draft whose soft wraps form a logical line longer than the input box",
        ] {
            let editor = match background {
                Some(_) => format!("\x1b[48;2;20;30;40m❯ {draft}\x1b[0m"),
                None => format!("❯ {draft}"),
            };
            let rows = [
                "unrelated answer",
                &rule,
                &editor,
                &rule,
                "  ? for shortcuts",
            ];
            let anchor_lines = run(&[&editor]);
            for top in [
                Top {
                    offset: None,
                    lines: None,
                },
                Top {
                    offset: Some(2),
                    lines: Some(&anchor_lines),
                },
            ] {
                let result = preface(
                    "claude",
                    "s",
                    &read,
                    top,
                    MAX_TURNS,
                    PromptEvidence {
                        markers: &MARKERS,
                        background,
                        editor_box: true,
                    },
                    |_| {
                        Some(Span {
                            text: rows.join("\n"),
                            has_more: false,
                        })
                    },
                )
                .map(|preface| {
                    preface
                        .turns
                        .into_iter()
                        .filter_map(|turn| turn.prompt)
                        .collect::<Vec<_>>()
                });
                assert_eq!(
                    result,
                    Ok(vec!["prompt one".into(), "prompt two".into()]),
                    "background {background:?}, draft {draft}"
                );
            }
        }
    }

    #[test]
    fn sent_prompt_rows_outside_the_bottom_input_box_still_refuse_an_unknown_prompt() {
        let read = prompted(&["prompt one", "prompt two", "prompt three"]);
        let rule = "─".repeat(40);
        let top = Top {
            offset: None,
            lines: None,
        };
        for rows in [
            vec!["❯ an unknown sent prompt", "an answer"],
            vec![
                &rule,
                "❯ an unknown sent prompt",
                &rule,
                "an answer",
                &rule,
                "❯ an unsent draft",
                &rule,
                "  ? for shortcuts",
            ],
            vec![&rule, "❯ an unknown sent prompt", "──", "  ? for shortcuts"],
        ] {
            assert_eq!(
                preface_of(&read, &rows, top),
                Err(PrefaceReason::SeamNotFound),
                "{rows:?}"
            );
        }
        // A declared editor may have arbitrary user-configured status text.
        assert_eq!(
            preface_of(
                &read,
                &[&rule, "❯ an unknown sent prompt", &rule, "output continues"],
                top
            ),
            Ok(vec!["prompt one".into(), "prompt two".into()])
        );
    }

    #[test]
    fn a_harness_that_declares_no_prompt_marker_places_no_seam() {
        let read = prompted(&["map the piers"]);
        assert_eq!(
            preface(
                "pi",
                "s",
                &read,
                Top {
                    offset: None,
                    lines: None
                },
                MAX_TURNS,
                PromptEvidence::default(),
                |_| { panic!("the screen is not read when it cannot be lined up") }
            ),
            Err(PrefaceReason::SeamNotFound)
        );
    }

    #[test]
    fn a_claude_pasted_prompt_matches_its_first_line_on_screen_at_lookback_zero() {
        let line = |text: &str, at: &str| {
            serde_json::json!({
                "type": "user",
                "uuid": at,
                "timestamp": at,
                "isSidechain": false,
                "message": { "role": "user", "content": text },
            })
            .to_string()
                + "\n"
        };
        let record = [
            line("chart the north pier", "2026-03-04T09:00:00Z"),
            line(
                "<pasted_content id=\"ec3c\">\nrebuild the tide table parser\nand verify the bounds\n</pasted_content id=\"ec3c\">",
                "2026-03-04T09:01:00Z",
            ),
        ]
        .concat();
        let turns = super::super::read_turns(
            record.as_bytes(),
            crate::api::schema::PromptTrailAgent::Claude,
        )
        .expect("a readable record");
        let read = ReadTurns {
            revision: "r".into(),
            turns: std::sync::Arc::new(turns),
        };
        // The screen shows only the newest prompt (the paste's first line),
        // with no unaccounted prompt row below it — so it must match at
        // lookback 0, placing the seam at turn 1 and quoting turn 0.
        assert_eq!(
            preface_for_agent(
                crate::api::schema::PromptTrailAgent::Claude,
                &read,
                &[
                    "❯ rebuild the tide table parser",
                    "  and verify the bounds",
                    "⏺ Working on the parser.",
                    "❯ ",
                ],
            ),
            Ok(vec!["chart the north pier".to_string()])
        );
    }
}
