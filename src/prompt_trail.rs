//! Prompt trails — what a pane's session record says was asked of it.
//!
//! Every harness keeps its own file of one conversation on this desk. This
//! reads the few things in one that say what the work is: the first real
//! prompt, the last three, up to nine immediately earlier prompts, the
//! harness's own title, how many prompts there have been and when the
//! newest arrived. Human asks queued during Claude work count once, at
//! their attachment line. The newest Claude, pi, or agy compaction contributes
//! a separate, nonempty work or request excerpt when a section is recognized,
//! never a prompt or an unstructured fallback. Tool traffic,
//! results and other harness injections do not enter the trail.
//!
//! The read is bounded at every step rather than best-effort. The file is
//! never loaded whole: it is walked a line at a time, a line past its own
//! cap refuses the read, and a file past the record cap
//! is not opened at all. A line that is no JSON is skipped the way the
//! harness's own half-written last line has to be; a record whose lines
//! all say nothing is an empty trail, which is a different answer from no
//! record.
//!
//! Where a record lives is the session identity's business, not a search:
//! a path the harness itself reported wins, and otherwise the file is
//! derived from the id in the one layout that harness writes.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde_json::Value;

use crate::agent_resume::AgentSessionRefKind;
use crate::api::schema::{
    PromptTrail, PromptTrailAgent, PromptTrailReason, TrailOpening, TrailPrompt, TrailSummary,
    TrailSummaryKind,
};

mod pictures;
pub(crate) use pictures::first_scan_components;

use pictures::OpeningPictures;

/// Largest record this opens. A file past it is a record this server
/// declines to read rather than one it reads slowly.
pub(crate) const MAX_RECORD_BYTES: u64 = 64 * 1024 * 1024;

/// Longest single line this parses.
///
/// Generous on purpose: an image pasted into a prompt rides inside the
/// user's own line as base64 and runs to several megabytes, so a small
/// bound here would quietly drop real prompts. A line past even this is
/// not stepped over — the record is answered as unreadable, because a
/// record whose prompts this cannot read is not a record it can speak for.
pub(crate) const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Code points the first prompt is cut to.
const FIRST_PROMPT_CHARS: usize = 400;

const OPENING_HEAD_CHARS: usize = 4_000;
const OPENING_TAIL_CHARS: usize = 300;

/// Code points each recent prompt is cut to.
const RECENT_PROMPT_CHARS: usize = 240;

/// Recent prompts a trail carries.
const RECENT_PROMPTS: usize = 3;

/// Prompts retained across the earlier and recent windows.
const RETAINED_PROMPTS: usize = 12;

/// Code points in a summary excerpt, including its truncation marker.
const SUMMARY_CHARS: usize = 480;

/// Directories one search for a record walks before it gives up. The
/// layouts below are dated, so the bound cuts off old history rather than
/// the session anyone is asking about.
const MAX_RECORD_DIRS_SCANNED: usize = 2048;

/// Entries one search reads out of a single directory.
pub(crate) const MAX_RECORD_ENTRIES_SCANNED: usize = 4096;

/// A title the harness writes for every conversation, which therefore says
/// nothing about this one.
const CLAUDE_FALLBACK_TITLE: &str = "Claude Code";

/// Texts a claude record carries as a user turn that no person typed.
const CLAUDE_SKIPPED_PREFIXES: &[&str] = &[
    "<local-command-caveat>",
    "<local-command-stdout>",
    "<system-reminder>",
    "<bash-input>",
    "<bash-stdout>",
    "<bash-stderr>",
    "<task-notification>",
    "[Request interrupted",
    "This session is being continued",
];

/// The same for a codex record: its preamble, its context, and the turns
/// it writes about itself.
const CODEX_SKIPPED_PREFIXES: &[&str] = &[
    "# AGENTS.md instructions",
    "<environment_context>",
    "<user_instructions>",
    "<permissions",
    "<turn_aborted",
    "<collaboration_mode",
    "<subagent_notification",
    "<recommended_plugins>",
    "<codex_internal_context",
    "<skill>",
    "<user_action>",
];

/// The harness a session belongs to, when its records are ones this reads.
pub(crate) fn trail_agent(agent: &str) -> Option<PromptTrailAgent> {
    match agent {
        "claude" => Some(PromptTrailAgent::Claude),
        "codex" => Some(PromptTrailAgent::Codex),
        "pi" => Some(PromptTrailAgent::Pi),
        "agy" => Some(PromptTrailAgent::Agy),
        _ => None,
    }
}

/// The record file one session names, or nothing when this desk holds no
/// such file.
///
/// A path the harness reported beats a derived one: the harness knows
/// where it is writing, and a derivation is only ever a good guess about a
/// layout. It beats it only where it is credible, though — see
/// [`reported_record`] — and a path that is not falls back to the
/// derivation as though nothing had been reported.
pub(crate) fn record_path(
    home: Option<&Path>,
    agent: PromptTrailAgent,
    kind: AgentSessionRefKind,
    value: &str,
    reported: Option<&str>,
) -> Option<PathBuf> {
    let reported = reported.and_then(|reported| reported_record(home, reported));
    let reported = match agent {
        PromptTrailAgent::Agy => reported.and_then(|reported| agy_full_transcript(home, reported)),
        _ => reported,
    };
    if let Some(reported) = reported {
        return Some(reported);
    }

    match (agent, kind) {
        (PromptTrailAgent::Pi, AgentSessionRefKind::Path) => {
            let path = Path::new(value);
            path.is_file().then(|| path.to_path_buf())
        }
        (PromptTrailAgent::Claude, AgentSessionRefKind::Id) => claude_record(home?, value),
        (PromptTrailAgent::Codex, AgentSessionRefKind::Id) => codex_record(home?, value),
        (PromptTrailAgent::Agy, AgentSessionRefKind::Id) => agy_record(home?, value),
        _ => None,
    }
}

/// A path a harness reported, when it is one worth opening.
///
/// The report arrives over the same socket anything else does, and what
/// comes back out of a record is published as the words someone typed. So
/// a reported path is honoured only where it can be nothing but a session
/// record: a real file, of the one extension every harness here writes,
/// inside the operator's own home. Both sides are resolved first, so a
/// link pointing out of home is out of home, and a link to nowhere is
/// nothing.
///
/// Deliberately not pinned to the default directories. A harness whose
/// configuration directory has been moved reports a legitimate path that
/// no fixed root would recognise, and refusing it would cost a real trail
/// to catch what the home boundary already catches.
fn reported_record(home: Option<&Path>, reported: impl AsRef<Path>) -> Option<PathBuf> {
    let home = home?.canonicalize().ok()?;
    let path = reported.as_ref().canonicalize().ok()?;
    (path.starts_with(&home)
        && path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
        && std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()))
    .then_some(path)
}

/// What one read is allowed to spend. Held as a value rather than read
/// from the constants, so the bounds themselves can be exercised without a
/// fixture the size of the bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bounds {
    record_bytes: u64,
    line_bytes: usize,
}

impl Bounds {
    const DEFAULT: Self = Self {
        record_bytes: MAX_RECORD_BYTES,
        line_bytes: MAX_LINE_BYTES,
    };
}

/// Read one record into the trail it holds.
pub(crate) fn read(path: &Path, agent: PromptTrailAgent) -> Result<PromptTrail, PromptTrailReason> {
    read_record(path, agent, None)
}

pub(crate) struct TrailWithPictureSources {
    pub trail: PromptTrail,
    pub sources: OpeningPictures,
}

pub(crate) fn read_for_pictures(
    path: &Path,
    agent: PromptTrailAgent,
) -> Result<TrailWithPictureSources, PromptTrailReason> {
    let mut sources = OpeningPictures::default();
    let trail = read_record(path, agent, Some(&mut sources))?;
    Ok(TrailWithPictureSources { trail, sources })
}

fn read_record(
    path: &Path,
    agent: PromptTrailAgent,
    sources: Option<&mut OpeningPictures>,
) -> Result<PromptTrail, PromptTrailReason> {
    let metadata = std::fs::metadata(path).map_err(|_| PromptTrailReason::NoRecord)?;
    if !metadata.is_file() {
        return Err(PromptTrailReason::NoRecord);
    }
    // The cheap refusal: a file already past the bound is never opened. It
    // is not the whole of the bound, though — a record being written to can
    // pass it while this walks — so the read counts its own bytes too.
    if metadata.len() > MAX_RECORD_BYTES {
        return Err(PromptTrailReason::Unreadable);
    }
    let file = std::fs::File::open(path).map_err(|_| PromptTrailReason::Unreadable)?;
    read_lines_with_sources(
        std::io::BufReader::new(file),
        agent,
        Bounds::DEFAULT,
        sources.map(|sources| (sources, path)),
    )
}

#[cfg(test)]
fn read_lines(
    reader: impl BufRead,
    agent: PromptTrailAgent,
    bounds: Bounds,
) -> Result<PromptTrail, PromptTrailReason> {
    read_lines_with_sources(reader, agent, bounds, None)
}

fn read_lines_with_sources(
    mut reader: impl BufRead,
    agent: PromptTrailAgent,
    bounds: Bounds,
    mut sources: Option<(&mut OpeningPictures, &Path)>,
) -> Result<PromptTrail, PromptTrailReason> {
    let mut first: Option<TrailPrompt> = None;
    // Keep the whole first prompt for title comparison and the opening excerpt.
    let mut first_whole = String::new();
    let mut recent: Vec<TrailPrompt> = Vec::with_capacity(RETAINED_PROMPTS);
    let mut title: Option<String> = None;
    let mut newest_compaction: Option<(String, Option<u64>)> = None;
    let mut count: u32 = 0;
    let mut newest_at: Option<u64> = None;
    // Whether this record said anything at all, and whether any of it was
    // JSON. A file full of something else is not an empty conversation.
    let mut lines_read: u64 = 0;
    let mut lines_parsed: u64 = 0;

    let mut consumed: u64 = 0;
    let mut line = Vec::new();
    loop {
        match read_line_bounded(&mut reader, &mut line, &mut consumed, bounds.line_bytes) {
            Ok(LineRead::End) => break,
            // A line too big to hold is a prompt this cannot read, and a
            // trail that quietly left it out would be a wrong answer rather
            // than a partial one.
            Ok(LineRead::TooLong) => return Err(PromptTrailReason::Unreadable),
            Ok(LineRead::Line) => {}
            Err(_) => return Err(PromptTrailReason::Unreadable),
        }
        // A record that grew past the bound while this was walking it is
        // the same refusal as one that was already past it.
        if consumed > bounds.record_bytes {
            return Err(PromptTrailReason::Unreadable);
        }
        if line.iter().any(|byte| !byte.is_ascii_whitespace()) {
            lines_read += 1;
        }
        // A record's last line is often half written, and a harness may log
        // anything at all; neither is a record this cannot read.
        let Ok(mut parsed) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        lines_parsed += 1;

        if let Some(found) = claude_title(agent, &parsed) {
            title = Some(found);
        }

        let parse_timestamp = |key: &str| {
            parsed
                .get(key)
                .and_then(Value::as_str)
                .and_then(unix_seconds_from_rfc3339)
        };
        let at = parse_timestamp("timestamp").or_else(|| {
            (agent == PromptTrailAgent::Agy)
                .then(|| parse_timestamp("created_at"))
                .flatten()
        });
        if let Some(text) = compaction_text(agent, &parsed) {
            newest_compaction = Some((text, at));
        }
        let text = prompt_text(agent, &parsed).or_else(|| match agent {
            PromptTrailAgent::Claude => claude_queued_prompt(&parsed).map(|(_, text)| text),
            PromptTrailAgent::Agy if first.is_none() && agy_user_input(&parsed) => {
                pictures::agy_picture_uris(&parsed)
                    .next()
                    .map(|_| String::new())
            }
            _ => None,
        });
        let Some(text) = text else { continue };

        count = count.saturating_add(1);
        newest_at = at;
        if first.is_none() {
            if let Some((sources, path)) = sources.as_mut() {
                sources.start(agent, path, &mut parsed);
            }
            first = Some(TrailPrompt {
                text: cut(&text, FIRST_PROMPT_CHARS),
                at,
            });
            first_whole = text.clone();
        }
        if recent.len() == RETAINED_PROMPTS {
            recent.remove(0);
        }
        recent.push(TrailPrompt {
            text: cut(&text, RECENT_PROMPT_CHARS),
            at,
        });
    }

    // Something was in this file and none of it was JSON: whatever it is,
    // it is not a conversation this can read, and answering an empty trail
    // would say the pane was never asked anything.
    if lines_read > 0 && lines_parsed == 0 {
        return Err(PromptTrailReason::Unreadable);
    }

    // A title that is the harness's own name, or the first prompt said
    // again, tells a reader nothing the trail does not already carry.
    let title = judged_title(title, &first_whole);
    let opening = first.as_ref().map(|_| opening_excerpt(first_whole));
    let last_three = recent.split_off(recent.len().saturating_sub(RECENT_PROMPTS));

    Ok(PromptTrail {
        agent,
        first,
        opening,
        pictures: sources.map(|_| Vec::new()),
        earlier: recent,
        recent: last_three,
        summary: newest_compaction.and_then(|(text, at)| summary_excerpt(agent, &text, at)),
        title,
        count,
        newest_at,
    })
}

fn opening_excerpt(text: String) -> TrailOpening {
    let total = text.chars().count();
    let kept = OPENING_HEAD_CHARS + OPENING_TAIL_CHARS;
    if total <= kept {
        return TrailOpening {
            head: text,
            tail: None,
            omitted: 0,
        };
    }

    let head_end = text
        .char_indices()
        .nth(OPENING_HEAD_CHARS)
        .map_or(text.len(), |(index, _)| index);
    let tail_start = text
        .char_indices()
        .rev()
        .nth(OPENING_TAIL_CHARS - 1)
        .map_or(0, |(index, _)| index);
    TrailOpening {
        head: text[..head_end].trim_end().to_owned(),
        tail: Some(text[tail_start..].trim_start().to_owned()),
        omitted: total - kept,
    }
}

fn compaction_text(agent: PromptTrailAgent, line: &Value) -> Option<String> {
    let content = match agent {
        PromptTrailAgent::Claude
            if line.get("type").and_then(Value::as_str) == Some("user")
                && flag(line, "isCompactSummary") =>
        {
            line.pointer("/message/content").unwrap_or(&Value::Null)
        }
        PromptTrailAgent::Pi if line.get("type").and_then(Value::as_str) == Some("compaction") => {
            return Some(
                line.get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            );
        }
        PromptTrailAgent::Agy if line.get("type").and_then(Value::as_str) == Some("CHECKPOINT") => {
            return Some(
                line.get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            );
        }
        _ => return None,
    };
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => Some(join_text_blocks(blocks, "text")),
        _ => Some(String::new()),
    }
}

static SUMMARY_TITLE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)^(Current\s+Work|In\s+Progress|Progress\s+So\s+Far|Current\s+state|Primary\s+Request\s+and\s+Intent|Goal|Original\s+Request|All\s+user\s+messages|Files\s+and\s+Code\s+Sections|Key\s+Technical\s+Concepts)\b")
        .expect("valid summary title pattern")
});

static AGY_SUMMARY_TITLE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)^(Current\s+Work|In\s+Progress|Progress\s+So\s+Far|Current\s+state|Active\s+Context|Primary\s+Request\s+and\s+Intent|Goal|Original\s+Request|Task\s+Overview|All\s+user\s+messages|Files\s+and\s+Code\s+Sections|Key\s+Technical\s+Concepts|User\s+Requests|Conversation\s+Logs|Files\s+Already\s+Read|Code\s+Map)\b")
        .expect("valid agy summary title pattern")
});

#[derive(Clone, Copy, PartialEq, Eq)]
enum SummarySection {
    Current,
    Request,
    Omit,
}

#[derive(Clone, Copy)]
enum SummaryStyle<'a> {
    Numbered { number: &'a str, indent: usize },
    Hash(usize),
    Bold(usize),
    Plain,
}

impl SummaryStyle<'_> {
    /// Nested headings cannot end an excluded section.
    fn ends_exclusion(self, next: Self) -> bool {
        match (self, next) {
            (
                Self::Numbered { number, indent },
                Self::Numbered {
                    number: next_number,
                    indent: next_indent,
                },
            ) => next_indent <= indent && (next_number.len(), next_number) > (number.len(), number),
            (Self::Hash(depth), Self::Hash(next_depth)) => next_depth <= depth,
            (Self::Bold(indent), Self::Bold(next_indent)) => next_indent == indent,
            _ => false,
        }
    }
}

struct SummaryHeading<'a> {
    style: SummaryStyle<'a>,
    section: Option<SummarySection>,
    inline: &'a str,
}

/// Structural headings also end allowed bodies when their title is unknown.
fn summary_heading(is_agy: bool, line: &str) -> Option<SummaryHeading<'_>> {
    let indent = line.bytes().take_while(|byte| *byte == b' ').count();
    if indent > 3 {
        return None;
    }
    let mut rest = &line[indent..];
    let hashes = rest.bytes().take_while(|byte| *byte == b'#').count();
    if hashes > 0 {
        rest = rest[hashes..].trim_start();
    }
    let leading_bold = rest.starts_with("**");
    if leading_bold {
        rest = rest[2..].trim_start();
    }
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    // Canonical decimal strings compare without overflowing on long numbers.
    let number = (digits > 0 && rest[digits..].starts_with('.'))
        .then(|| rest[..digits].trim_start_matches('0'));
    if number.is_some() {
        rest = rest[digits + 1..].trim_start();
    }
    let bold = rest.starts_with("**");
    let whole_bold =
        (leading_bold || bold) && rest.trim_end_matches(':').trim_end().ends_with("**");
    let style = if hashes > 0 {
        SummaryStyle::Hash(hashes)
    } else if let Some(number) = number {
        SummaryStyle::Numbered { number, indent }
    } else if whole_bold {
        SummaryStyle::Bold(indent)
    } else {
        SummaryStyle::Plain
    };
    if bold {
        rest = rest[2..].trim_start();
    }
    let prefix_end = line
        .char_indices()
        .nth(160)
        .map_or(line.len(), |(index, _)| index);
    let titles = if is_agy {
        &*AGY_SUMMARY_TITLE
    } else {
        &*SUMMARY_TITLE
    };
    let title = line[..prefix_end]
        .get(line.len() - rest.len()..)
        .and_then(|prefix| titles.find(prefix))
        .filter(|title| {
            hashes > 0
                || number.is_some()
                || leading_bold
                || bold
                || plain_summary_title_suffix(&rest[title.end()..])
        });
    let section = title.map(
        |title| match clean(title.as_str()).to_ascii_lowercase().as_str() {
            "current work" | "in progress" | "progress so far" | "current state"
            | "active context" => SummarySection::Current,
            "primary request and intent" | "goal" | "original request" | "task overview" => {
                SummarySection::Request
            }
            _ => SummarySection::Omit,
        },
    );
    if section.is_none() && matches!(style, SummaryStyle::Plain) {
        return None;
    }
    if is_agy && hashes == 0 && section.is_none() && !whole_bold {
        return None;
    }
    Some(SummaryHeading {
        style,
        section,
        inline: title.map_or("", |title| summary_inline(&rest[title.end()..])),
    })
}

/// Unadorned title words need a colon, optionally after a parenthetical annotation.
fn plain_summary_title_suffix(text: &str) -> bool {
    let mut tail = text.trim_start();
    if let Some(annotation) = tail.strip_prefix('(') {
        let Some((_, after)) = annotation.split_once(')') else {
            return false;
        };
        tail = after.trim_start();
    }
    tail.starts_with(':')
}

/// An annotation describes the heading; prose after its punctuation is body text.
fn summary_inline(mut text: &str) -> &str {
    loop {
        text =
            text.trim_start_matches(|ch: char| ch.is_whitespace() || matches!(ch, ':' | '.' | '*'));
        let closing = match text.chars().next() {
            Some('(') => ')',
            Some('[') => ']',
            _ => return text,
        };
        let Some(end) = text.find(closing) else {
            return "";
        };
        text = &text[end + 1..];
    }
}

/// Only nonempty allowed sections outside excluded extents may be served.
fn summary_excerpt(agent: PromptTrailAgent, text: &str, at: Option<u64>) -> Option<TrailSummary> {
    #[cfg(test)]
    summary_tests::EXTRACTIONS.with(|count| count.set(count.get() + 1));

    let is_agy = agent == PromptTrailAgent::Agy;
    let cleaned = summary_prose(is_agy, text);
    let lines: Vec<_> = cleaned.lines().collect();
    let headings: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| summary_heading(is_agy, line).map(|heading| (index, heading)))
        .collect();
    let mut excluded: Option<SummaryStyle> = None;
    let mut request = None;
    for (position, (start, heading)) in headings.iter().enumerate() {
        if let Some(style) = excluded {
            if !style.ends_exclusion(heading.style) {
                continue;
            }
            excluded = None;
        }
        let kind = match heading.section {
            Some(SummarySection::Omit) => {
                excluded = Some(heading.style);
                continue;
            }
            Some(SummarySection::Current) => TrailSummaryKind::Current,
            Some(SummarySection::Request) if request.is_none() => TrailSummaryKind::Request,
            _ => continue,
        };
        let end = headings
            .get(position + 1)
            .map_or(lines.len(), |(index, _)| *index);
        let prose = std::iter::once(heading.inline)
            .chain(lines[start + 1..end].iter().copied())
            .map(|line| {
                let line = line.trim();
                let line = line
                    .strip_prefix("- ")
                    .or_else(|| line.strip_prefix("* "))
                    .or_else(|| line.strip_prefix("+ "))
                    .unwrap_or(line);
                line.replace("**", "")
            })
            .collect::<Vec<_>>()
            .join(" ");
        let text = clean(&prose);
        if text.is_empty() {
            continue;
        }
        let text = if text.chars().count() > SUMMARY_CHARS {
            cut(&text, SUMMARY_CHARS - 1)
        } else {
            text
        };
        let summary = TrailSummary { text, at, kind };
        if kind == TrailSummaryKind::Current {
            return Some(summary);
        }
        request = Some(summary);
    }
    request
}

/// Keep line breaks until sections have been selected. Fenced contents are
/// discarded here so headings inside code cannot select or terminate a section.
fn summary_prose(is_agy: bool, text: &str) -> String {
    let mut text = text.replace("\r\n", "\n");
    if is_agy {
        text = isolate_agy_summary(&text).to_string();
    }
    for tag in ["system-reminder", "modified-files", "read-files"] {
        text = without_summary_element(&text, tag);
    }
    text = text.replace("<summary>", "").replace("</summary>", "");
    text = text
        .lines()
        .filter(|line| !line.trim().eq_ignore_ascii_case("Summary:"))
        .collect::<Vec<_>>()
        .join("\n");
    let rest = text.trim_start();
    let mut preamble = rest.starts_with("This session is being continued");

    let mut prose = String::new();
    let mut fence: Option<(char, usize)> = None;
    for line in rest.lines() {
        let trimmed = line.trim();
        if preamble {
            if trimmed.is_empty() {
                preamble = false;
                continue;
            }
            if summary_heading(is_agy, line).is_none() {
                continue;
            }
            preamble = false;
        }
        let marker = trimmed.chars().next().unwrap_or(' ');
        let width = trimmed.chars().take_while(|ch| *ch == marker).count();
        if let Some((opened, length)) = fence {
            if marker == opened && width >= length && trimmed[width..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if matches!(marker, '`' | '~')
            && width >= 3
            && !trimmed[width..].contains(&trimmed[..width])
        {
            fence = Some((marker, width));
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("read the full transcript at:")
            || lower.starts_with("continue the conversation")
            || lower.starts_with("please continue the conversation")
        {
            continue;
        }
        prose.push_str(line);
        prose.push('\n');
    }
    prose
}

fn isolate_agy_summary(text: &str) -> &str {
    let mut offset = 0usize;
    let mut exact_open = None;
    let mut line_open = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if exact_open.is_none() && trimmed == "<summary>" {
            exact_open = Some(offset + line.len());
        } else if line_open.is_none() && line.trim_start().starts_with("<summary>") {
            let leading = line.len() - line.trim_start().len();
            line_open = Some(offset + leading + "<summary>".len());
        }
        if let Some(start) = exact_open {
            if trimmed == "</summary>" && offset >= start {
                return &text[start..offset];
            }
        }
        offset += line.len();
    }
    if let Some(start) = exact_open.or(line_open) {
        if let Some(end) = text[start..].find("</summary>") {
            return &text[start..start + end];
        }
    }
    text
}

fn without_summary_element(text: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut rest = text;
    let mut kept = String::new();
    while let Some(start) = rest.find(&open) {
        kept.push_str(&rest[..start]);
        kept.push('\n');
        rest = &rest[start + open.len()..];
        let Some(end) = rest.find(&close) else {
            return kept;
        };
        rest = &rest[end + close.len()..];
    }
    kept.push_str(rest);
    kept
}

/// A prompt on a line of its own. Queued attachments have a separate reader
/// because session search already reads those asks from prompt history.
pub(crate) fn prompt_text(agent: PromptTrailAgent, line: &Value) -> Option<String> {
    match agent {
        PromptTrailAgent::Claude => claude_prompt(line),
        PromptTrailAgent::Codex => codex_prompt(line),
        PromptTrailAgent::Pi => pi_prompt(line),
        PromptTrailAgent::Agy => agy_prompt(line),
    }
}

fn agy_user_input(line: &Value) -> bool {
    block_kind(line) == Some("USER_INPUT") && line["source"] == "USER_EXPLICIT"
}

fn agy_prompt(line: &Value) -> Option<String> {
    if !agy_user_input(line) {
        return None;
    }
    let content = line.get("content")?.as_str()?;
    let text = clean(crate::preface::agy::request_text(content));
    (!text.is_empty()).then_some(text)
}

fn claude_prompt(line: &Value) -> Option<String> {
    if line.get("type")?.as_str()? != "user" {
        return None;
    }
    // What the harness put in the person's mouth: a reminder it attached, a
    // summary it wrote when the conversation was compacted.
    if flag(line, "isMeta") || flag(line, "isCompactSummary") {
        return None;
    }
    let message = line.get("message")?;
    if message.get("role")?.as_str()? != "user" {
        return None;
    }

    claude_prompt_content(message.get("content")?)
}

/// A human ask queued while Claude was working, judged like a standalone
/// prompt. The trail uses the cleaned text; preface preserves the raw content.
/// Session search reads queued asks from prompt history instead.
pub(crate) fn claude_queued_prompt(line: &Value) -> Option<(&Value, String)> {
    let attachment = line.get("attachment")?;
    if line.get("type").and_then(Value::as_str) != Some("attachment")
        || flag(line, "isMeta")
        || attachment.get("type").and_then(Value::as_str) != Some("queued_command")
        || attachment.get("commandMode").and_then(Value::as_str) != Some("prompt")
        || flag(attachment, "isMeta")
        || attachment.pointer("/origin/kind").and_then(Value::as_str) != Some("human")
    {
        return None;
    }
    let content = attachment.get("prompt")?;
    Some((content, claude_prompt_content(content)?))
}

fn claude_prompt_content(content: &Value) -> Option<String> {
    let text = match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            // A turn carrying a tool's answer is the agent's traffic wearing
            // the person's role, whatever text rides beside it.
            if blocks
                .iter()
                .any(|block| block_kind(block) == Some("tool_result"))
            {
                return None;
            }
            join_text_blocks(blocks, "text")
        }
        _ => return None,
    };
    claude_prompt_text(&text)
}

/// Apply the same prompt rules to readers that borrow the image blocks
/// and have already joined just the text.
pub(crate) fn claude_prompt_text(text: &str) -> Option<String> {
    let text = strip_pasted_content_tags(text);
    let text = clean(&text);

    if text.starts_with("<command-message>") || text.starts_with("<command-name>") {
        return claude_command_prompt(&text);
    }
    if CLAUDE_SKIPPED_PREFIXES
        .iter()
        .any(|prefix| text.starts_with(prefix))
    {
        return None;
    }
    (!text.is_empty()).then_some(text)
}

/// A slash command, read back as it was typed.
///
/// A command with no words is the person working the harness rather than
/// asking it for anything, so it is no prompt at all.
fn claude_command_prompt(text: &str) -> Option<String> {
    let name = tag_contents(text, "command-name")?
        .trim()
        .trim_start_matches('/')
        .trim();
    let args = tag_contents(text, "command-args")
        .unwrap_or_default()
        .trim();
    if name.is_empty() || args.is_empty() {
        return None;
    }
    Some(format!("/{name} {args}"))
}

fn codex_prompt(line: &Value) -> Option<String> {
    if line.get("type")?.as_str()? != "response_item" {
        return None;
    }
    let payload = line.get("payload")?;
    if payload.get("type")?.as_str()? != "message" || payload.get("role")?.as_str()? != "user" {
        return None;
    }
    let text = clean(&join_text_blocks(
        payload.get("content")?.as_array()?,
        "input_text",
    ));
    if codex_injected(&text) {
        return None;
    }
    let text = clean(&replace_image_tags(&text));
    (!text.is_empty()).then_some(text)
}

/// Whether a codex user turn, cleaned, is one the harness wrote rather
/// than one a person typed.
pub(crate) fn codex_injected(text: &str) -> bool {
    CODEX_SKIPPED_PREFIXES
        .iter()
        .any(|prefix| text.starts_with(prefix))
}

fn pi_prompt(line: &Value) -> Option<String> {
    if line.get("type")?.as_str()? != "message" {
        return None;
    }
    let message = line.get("message")?;
    if message.get("role")?.as_str()? != "user" {
        return None;
    }
    let text = match message.get("content")? {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => join_text_blocks(blocks, "text"),
        _ => return None,
    };
    // Recover the invocation while the expansion's line breaks are intact,
    // before whitespace cleanup and either prompt-trail length limit.
    let text = clean(&crate::preface::pi::typed(&text));
    (!text.is_empty()).then_some(text)
}

/// The title a claude record carries, before it is judged.
pub(crate) fn claude_title(agent: PromptTrailAgent, line: &Value) -> Option<String> {
    if agent != PromptTrailAgent::Claude || line.get("type")?.as_str()? != "ai-title" {
        return None;
    }
    let title = clean(line.get("aiTitle")?.as_str()?);
    (!title.is_empty()).then_some(title)
}

/// Shared judgement for harness titles and session-index names.
pub(crate) fn judged_title(title: Option<String>, first: &str) -> Option<String> {
    title.map(|title| clean(&title)).filter(|title| {
        !title.is_empty()
            && !title.eq_ignore_ascii_case(CLAUDE_FALLBACK_TITLE)
            && !first.eq_ignore_ascii_case(title)
    })
}

fn flag(line: &Value, key: &str) -> bool {
    line.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn block_kind(block: &Value) -> Option<&str> {
    block.get("type").and_then(Value::as_str)
}

pub(crate) fn join_text_blocks(blocks: &[Value], kind: &str) -> String {
    blocks
        .iter()
        .filter(|block| block_kind(block) == Some(kind))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn tag_contents<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let start = text.find(&format!("<{tag}>"))? + tag.len() + 2;
    let end = text[start..].find(&format!("</{tag}>"))? + start;
    Some(&text[start..end])
}

const PASTED_CONTENT_OPEN: &str = "<pasted_content id=\"";
const PASTED_CONTENT_OPEN_END: &str = "\">";

/// Remove each well-formed `<pasted_content id="…">` wrapper line pair,
/// keeping what was pasted between them and whatever was typed around them.
pub(crate) fn strip_pasted_content_tags(text: &str) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let (line, line_end) = split_next_line(rest);
        let trimmed = line.strip_suffix('\r').unwrap_or(line);
        if let Some(id) = pasted_content_open_id(trimmed) {
            let after_open = &rest[line_end..];
            if let Some((inside, after_close)) = find_pasted_content_close(after_open, id) {
                stripped.push_str(inside);
                rest = after_close;
                continue;
            }
        }
        stripped.push_str(&rest[..line_end]);
        rest = &rest[line_end..];
    }
    stripped
}

fn split_next_line(text: &str) -> (&str, usize) {
    match text.find('\n') {
        Some(index) => (&text[..index], index + 1),
        None => (text, text.len()),
    }
}

fn pasted_content_open_id(line: &str) -> Option<&str> {
    let id = line
        .strip_prefix(PASTED_CONTENT_OPEN)?
        .strip_suffix(PASTED_CONTENT_OPEN_END)?;
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit())).then_some(id)
}

fn find_pasted_content_close<'a>(text: &'a str, id: &str) -> Option<(&'a str, &'a str)> {
    let close = format!("</pasted_content id=\"{id}\">");
    let mut offset = 0;
    while offset < text.len() {
        let (line, line_end) = split_next_line(&text[offset..]);
        let trimmed = line.strip_suffix('\r').unwrap_or(line);
        if trimmed == close {
            let after_close = &text[offset + line_end..];
            let inside = if after_close.is_empty() {
                text[..offset]
                    .strip_suffix("\r\n")
                    .or_else(|| text[..offset].strip_suffix('\n'))
                    .unwrap_or(&text[..offset])
            } else {
                &text[..offset]
            };
            return Some((inside, after_close));
        }
        offset += line_end;
    }
    None
}

/// How an attached image is written into a user turn.
const IMAGE_TAG_OPEN: &str = "<image";
const IMAGE_TAG_CLOSE: &str = "</image>";

/// An attached image reads as one, wherever in the text it was written.
///
/// The whole element goes — the opening tag, whatever it wrapped, and the
/// closing tag — because what it wrapped is the harness's own account of
/// the file rather than anything the person said. A tag left open keeps
/// the words after it, and a closing tag with no element around it is
/// dropped where it stands, so neither can surface in a prompt.
///
/// Each image is read on its own. One left open followed by a complete one
/// is two images with the person's words between them, never one image
/// reaching forward to a closing tag that was never its own.
pub(crate) fn replace_image_tags(text: &str) -> String {
    let mut replaced = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = next_image_tag(rest) {
        let after = &rest[start + IMAGE_TAG_OPEN.len()..];
        let Some(end) = after.find('>') else {
            break;
        };
        replaced.push_str(&rest[..start]);
        replaced.push_str("[image]");
        let inside = &after[end + 1..];
        rest = match element_end(inside) {
            Some(closed) => &inside[closed + IMAGE_TAG_CLOSE.len()..],
            None => inside,
        };
    }
    replaced.push_str(rest);
    // A closing tag is no opening one, so a remnant of an element whose
    // start never reached the record is swept up here.
    replaced.replace(IMAGE_TAG_CLOSE, "")
}

/// Where the next image tag opens. A word that merely begins the same way
/// is not a tag and is walked past.
fn next_image_tag(text: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(found) = text[from..].find(IMAGE_TAG_OPEN) {
        let start = from + found;
        let after = &text[start + IMAGE_TAG_OPEN.len()..];
        if matches!(after.chars().next(), Some('>') | Some(' ')) {
            return Some(start);
        }
        from = start + IMAGE_TAG_OPEN.len();
    }
    None
}

/// Where this element's own closing tag is, counting from just inside its
/// opening tag.
///
/// A closing tag is this element's only when it comes before the next one
/// opens. Past that it belongs to the image that opened in between, and
/// this tag was simply left open.
fn element_end(inside: &str) -> Option<usize> {
    let closed = inside.find(IMAGE_TAG_CLOSE)?;
    match next_image_tag(inside) {
        Some(next) if next < closed => None,
        _ => Some(closed),
    }
}

/// One prompt as a row of text: whitespace runs become one space, control
/// characters go, and what is left is trimmed.
pub(crate) fn clean(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut pending_space = false;
    for character in text.chars() {
        if character.is_whitespace() {
            pending_space = !cleaned.is_empty();
            continue;
        }
        if character.is_control() {
            continue;
        }
        if pending_space {
            cleaned.push(' ');
            pending_space = false;
        }
        cleaned.push(character);
    }
    cleaned
}

/// Cut to a length, at a word boundary when one is near enough the end
/// that keeping it still leaves most of the cut standing.
pub(crate) fn cut(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let head: String = text.chars().take(limit).collect();
    let kept = match head.rfind(' ') {
        Some(index) if head[..index].chars().count() * 2 >= limit => &head[..index],
        _ => head.as_str(),
    };
    format!("{}…", kept.trim_end())
}

pub(crate) enum LineRead {
    Line,
    TooLong,
    End,
}

/// Read one line, holding it to `line_bytes` and adding what it costs to
/// `consumed`.
///
/// `TooLong` ends the read rather than skipping a line: the reader is
/// deliberately left where it stands, unadvanced, because a record whose
/// prompts cannot be read is refused whole. Nothing may carry on past it.
pub(crate) fn read_line_bounded(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    consumed: &mut u64,
    line_bytes: usize,
) -> std::io::Result<LineRead> {
    line.clear();
    let mut read_anything = false;

    loop {
        let (ended, taken) = {
            let available = match reader.fill_buf() {
                Ok(available) => available,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            if available.is_empty() {
                break;
            }
            match available.iter().position(|byte| *byte == b'\n') {
                Some(index) => {
                    if line.len() + index > line_bytes {
                        return Ok(LineRead::TooLong);
                    }
                    line.extend_from_slice(&available[..index]);
                    (true, index + 1)
                }
                None => {
                    if line.len() + available.len() > line_bytes {
                        return Ok(LineRead::TooLong);
                    }
                    line.extend_from_slice(available);
                    (false, available.len())
                }
            }
        };
        reader.consume(taken);
        *consumed = consumed.saturating_add(taken as u64);
        read_anything = true;
        if ended {
            return Ok(LineRead::Line);
        }
    }

    if !read_anything {
        return Ok(LineRead::End);
    }
    Ok(LineRead::Line)
}

/// The claude record for one session id: a file of that name filed under
/// one of the project directories.
fn claude_record(home: &Path, id: &str) -> Option<PathBuf> {
    if !safe_file_stem(id) {
        return None;
    }
    let file = format!("{id}.jsonl");
    let projects = std::fs::read_dir(home.join(".claude").join("projects")).ok()?;
    for entry in projects.take(MAX_RECORD_ENTRIES_SCANNED).flatten() {
        let candidate = entry.path().join(&file);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// The agy transcript for one conversation id. agy keeps two transcripts
/// side by side; only `transcript_full.jsonl` holds every step whole.
fn agy_record(home: &Path, id: &str) -> Option<PathBuf> {
    if !safe_file_stem(id) {
        return None;
    }
    let path = home
        .join(".gemini")
        .join("antigravity-cli")
        .join("brain")
        .join(id)
        .join(AGY_TRANSCRIPT_DIR)
        .join(AGY_FULL_TRANSCRIPT);
    // A link anywhere along the derived path is held to the same home
    // boundary as a reported path, and must still lead to a whole
    // transcript.
    reported_record(Some(home), path).filter(|path| agy_full_name(path))
}

/// A reported agy transcript, moved from the truncated `transcript.jsonl`
/// to its whole sibling. The sibling is held to the home boundary again,
/// since it may be a link the report was not. The truncated transcript
/// replaces long texts with placeholders, so it is never read in the
/// sibling's place: a report with no whole transcript to move to, or one
/// that fails the boundary, discredits the report.
fn agy_full_transcript(home: Option<&Path>, reported: PathBuf) -> Option<PathBuf> {
    let full = if reported
        .file_name()
        .is_some_and(|name| name == "transcript.jsonl")
    {
        reported_record(home, reported.with_file_name(AGY_FULL_TRANSCRIPT))?
    } else {
        reported
    };
    agy_full_name(&full).then_some(full)
}

/// Whether a resolved record is agy's whole transcript by name, so a link
/// named for it that leads to the truncated one is not taken for it.
fn agy_full_name(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == AGY_FULL_TRANSCRIPT)
}

const AGY_FULL_TRANSCRIPT: &str = "transcript_full.jsonl";
const AGY_TRANSCRIPT_DIR: &str = ".system_generated/logs";

/// The upload directory of a conversation whose whole transcript was resolved.
pub(crate) fn agy_upload_dir(record: &Path) -> Option<PathBuf> {
    let logs = record.parent()?;
    if !logs.ends_with(AGY_TRANSCRIPT_DIR) {
        return None;
    }
    Some(logs.parent()?.parent()?.join(".user_uploaded"))
}

/// The codex record for one thread id: a rollout filed under the date it
/// was started, its name carrying the id.
fn codex_record(home: &Path, id: &str) -> Option<PathBuf> {
    if !safe_file_stem(id) {
        return None;
    }
    let mut scanned = 0;
    rollout_under(
        &home.join(".codex").join("sessions"),
        3,
        &format!("-{id}.jsonl"),
        &mut scanned,
    )
}

fn rollout_under(dir: &Path, depth: usize, suffix: &str, scanned: &mut usize) -> Option<PathBuf> {
    if *scanned >= MAX_RECORD_DIRS_SCANNED {
        return None;
    }
    *scanned += 1;
    let mut children: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .take(MAX_RECORD_ENTRIES_SCANNED)
        .flatten()
        .map(|entry| entry.path())
        .collect();

    if depth == 0 {
        return children.into_iter().find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(suffix))
        });
    }

    // The layout is dated, so the name sorts the way the clock does and the
    // newest buckets are the ones the bound above spends its walk on.
    children.sort_by(|left, right| right.file_name().cmp(&left.file_name()));
    children
        .into_iter()
        .filter(|path| path.is_dir())
        .find_map(|path| rollout_under(&path, depth - 1, suffix, scanned))
}

/// Whether an id may be spelled into a path. A session id is a name, never
/// a route to somewhere else on the disk.
fn safe_file_stem(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

/// Unix seconds for the times a harness writes, which are RFC 3339.
///
/// Written out rather than borrowed: the one shape that matters here is a
/// date, a time and an offset, and a time before the epoch is no time a
/// prompt was asked at.
pub(crate) fn unix_seconds_from_rfc3339(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let year: i64 = text.get(0..4)?.parse().ok()?;
    let month: i64 = text.get(5..7)?.parse().ok()?;
    let day: i64 = text.get(8..10)?.parse().ok()?;
    let hour: i64 = text.get(11..13)?.parse().ok()?;
    let minute: i64 = text.get(14..16)?.parse().ok()?;
    let second: i64 = text.get(17..19)?.parse().ok()?;
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }

    // The fraction of a second is stepped over: a trail dates prompts to
    // the second.
    let rest = text
        .get(19..)?
        .trim_start_matches(|character: char| character == '.' || character.is_ascii_digit());
    let offset_seconds = match rest.as_bytes().first() {
        None | Some(b'Z') | Some(b'z') => 0,
        Some(sign @ (b'+' | b'-')) => {
            let digits: String = rest[1..].chars().filter(char::is_ascii_digit).collect();
            if digits.len() < 4 {
                return None;
            }
            let hours: i64 = digits.get(0..2)?.parse().ok()?;
            let minutes: i64 = digits.get(2..4)?.parse().ok()?;
            let magnitude = hours * 3600 + minutes * 60;
            if *sign == b'+' {
                magnitude
            } else {
                -magnitude
            }
        }
        _ => return None,
    };

    let seconds = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second
        - offset_seconds;
    u64::try_from(seconds).ok()
}

/// Days from the unix epoch to a civil date, by the usual shifted-era
/// arithmetic: March-first years, so a leap day falls at the end of one.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A throwaway home holding real records in the layouts the harnesses
    /// write, so what is found is answered by a filesystem rather than by a
    /// stub. Nothing here names anything on the machine running the test.
    pub(crate) struct FixtureHome {
        root: PathBuf,
    }

    impl FixtureHome {
        pub(crate) fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "herdr-prompt-trail-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("fixture home");
            Self { root }
        }

        pub(crate) fn path(&self) -> &Path {
            &self.root
        }

        pub(crate) fn write(&self, relative: &str, contents: &str) -> PathBuf {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("fixture parent");
            }
            std::fs::write(&path, contents).expect("fixture record");
            path
        }
    }

    impl Drop for FixtureHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn lines(lines: &[serde_json::Value]) -> String {
        lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }

    fn claude_user(text: &str, at: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "user",
            "message": { "role": "user", "content": text },
            "timestamp": at,
        })
    }

    fn claude_record_lines() -> String {
        lines(&[
            claude_user(
                "why does the beacon relay drop every third frame",
                "2026-03-04T09:15:00.120Z",
            ),
            serde_json::json!({
                "type": "user",
                "isMeta": true,
                "message": { "role": "user", "content": "the messages below were generated by a hook" },
                "timestamp": "2026-03-04T09:15:01.000Z",
            }),
            serde_json::json!({
                "type": "assistant",
                "message": { "role": "assistant", "content": [{ "type": "text", "text": "looking" }] },
                "timestamp": "2026-03-04T09:15:02.000Z",
            }),
            serde_json::json!({
                "type": "user",
                "message": { "role": "user", "content": [
                    { "type": "tool_result", "content": "frames: 3" },
                    { "type": "text", "text": "still dropping" },
                ]},
                "timestamp": "2026-03-04T09:16:00.000Z",
            }),
            claude_user(
                "<local-command-stdout>relay frames: 3</local-command-stdout>",
                "2026-03-04T09:17:00.000Z",
            ),
            claude_user(
                "<command-message>model is running…</command-message>\n<command-name>/model</command-name>\n<command-args></command-args>",
                "2026-03-04T09:18:00.000Z",
            ),
            claude_user(
                "<command-message>deploy is running…</command-message>\n<command-name>/deploy</command-name>\n<command-args>beacon-relay staging</command-args>",
                "2026-03-04T09:19:00.000Z",
            ),
            serde_json::json!({
                "type": "ai-title",
                "aiTitle": "Claude Code",
                "timestamp": "2026-03-04T09:19:30.000Z",
            }),
            serde_json::json!({
                "type": "ai-title",
                "aiTitle": "Beacon relay frame drops",
                "timestamp": "2026-03-04T09:20:00.000Z",
            }),
            serde_json::json!({
                "type": "user",
                "message": { "role": "user", "content": [{ "type": "text", "text": "pin it to  the encoder\nthen" }] },
                "timestamp": "2026-03-04T09:40:12Z",
            }),
            // A half-written last line, which is what a live record looks
            // like while the harness is still writing it.
            serde_json::json!({ "type": "user", "message": { "role": "user" } }),
        ]) + "{\"type\":\"user\",\"mess"
    }

    fn codex_record_lines() -> String {
        lines(&[
            serde_json::json!({
                "timestamp": "2026-03-05T08:00:00.000Z",
                "type": "session_meta",
                "payload": { "id": "7c0de401", "cwd": "/invented/lantern" },
            }),
            serde_json::json!({
                "timestamp": "2026-03-05T08:00:01.000Z",
                "type": "response_item",
                "payload": { "type": "message", "role": "user", "content": [
                    { "type": "input_text", "text": "# AGENTS.md instructions\n\nkeep answers short" },
                ]},
            }),
            serde_json::json!({
                "timestamp": "2026-03-05T08:00:02.000Z",
                "type": "response_item",
                "payload": { "type": "message", "role": "user", "content": [
                    { "type": "input_text", "text": "<environment_context>cwd /invented/lantern</environment_context>" },
                ]},
            }),
            serde_json::json!({
                "timestamp": "2026-03-05T08:01:00.000Z",
                "type": "response_item",
                "payload": { "type": "message", "role": "user", "content": [
                    { "type": "input_text", "text": "rewrite the lantern parser so it streams" },
                ]},
            }),
            serde_json::json!({
                "timestamp": "2026-03-05T08:02:00.000Z",
                "type": "response_item",
                "payload": { "type": "message", "role": "assistant", "content": [
                    { "type": "output_text", "text": "on it" },
                ]},
            }),
            serde_json::json!({
                "timestamp": "2026-03-05T08:09:00.000Z",
                "type": "response_item",
                "payload": { "type": "message", "role": "user", "content": [
                    { "type": "input_text", "text": "here is the trace <image 1> and the log" },
                ]},
            }),
            serde_json::json!({
                "timestamp": "2026-03-05T08:12:00.000Z",
                "type": "response_item",
                "payload": { "type": "message", "role": "user", "content": [
                    { "type": "input_text", "text": "<image 1>harbour-form.png</image> how shall I fill in this form" },
                ]},
            }),
        ])
    }

    fn pi_record_lines() -> String {
        lines(&[
            serde_json::json!({
                "type": "message",
                "timestamp": "2026-03-06T11:00:00Z",
                "message": { "role": "user", "content": "start the tide gauge importer" },
            }),
            serde_json::json!({
                "type": "message",
                "timestamp": "2026-03-06T11:01:00Z",
                "message": { "role": "assistant", "content": [{ "type": "text", "text": "started" }] },
            }),
            serde_json::json!({
                "type": "message",
                "timestamp": "2026-03-06T11:05:00Z",
                "message": { "role": "user", "content": [
                    { "type": "thinking", "text": "not what was asked" },
                    { "type": "text", "text": "now chunk it by station" },
                ]},
            }),
        ])
    }

    fn texts(prompts: &[TrailPrompt]) -> Vec<&str> {
        prompts.iter().map(|prompt| prompt.text.as_str()).collect()
    }

    #[test]
    fn a_plain_title_inside_an_excluded_section_cannot_expose_its_body() {
        let mut compact = claude_user(
            "6. All user messages:\nCurrent Work\nsynthetic-secret\n7. Pending Tasks:\nCheck boundaries.",
            "2026-03-04T09:15:00Z",
        );
        compact["isCompactSummary"] = serde_json::json!(true);
        let record = lines(&[compact]);
        let trail =
            read_lines(record.as_bytes(), PromptTrailAgent::Claude, Bounds::DEFAULT).unwrap();
        assert_eq!(trail.summary, None);
    }

    #[test]
    fn codex_keeps_earlier_prompts_but_never_guesses_a_summary() {
        let mut entries: Vec<_> = (1..=5)
            .map(|index| {
                serde_json::json!({
                    "type": "response_item", "timestamp": "2026-03-04T09:15:00Z",
                    "payload": {"type": "message", "role": "user", "content": [
                        {"type": "input_text", "text": format!("ask {index}")}
                    ]}
                })
            })
            .collect();
        entries.push(serde_json::json!({"type": "compaction", "summary": "## Goal\nOther work."}));
        entries.push(serde_json::json!({"type": "user", "isCompactSummary": true,
            "message": {"role": "user", "content": "## Current Work\nOther work."}}));
        let record = lines(&entries);
        let trail =
            read_lines(record.as_bytes(), PromptTrailAgent::Codex, Bounds::DEFAULT).unwrap();
        assert_eq!(trail.count, 5);
        assert_eq!(texts(&trail.earlier), ["ask 1", "ask 2"]);
        assert_eq!(texts(&trail.recent), ["ask 3", "ask 4", "ask 5"]);
        assert_eq!(
            serde_json::to_value(trail).unwrap().get("summary"),
            Some(&Value::Null)
        );
    }

    #[test]
    fn earlier_prompts_use_the_recent_cut_and_keep_their_timestamps() {
        let record = lines(
            &(1..=4)
                .map(|index| claude_user(&"界".repeat(500), &format!("2026-03-04T09:0{index}:00Z")))
                .collect::<Vec<_>>(),
        );
        let trail =
            read_lines(record.as_bytes(), PromptTrailAgent::Claude, Bounds::DEFAULT).unwrap();
        assert_eq!(trail.earlier.len(), 1);
        assert_eq!(trail.earlier[0].text, format!("{}…", "界".repeat(240)));
        assert_eq!(trail.earlier[0].at, Some(1772614860));
        assert_eq!(trail.recent[0].text, trail.earlier[0].text);
        assert_eq!(trail.first.unwrap().text, format!("{}…", "界".repeat(400)));
        assert_eq!(trail.opening.unwrap().head, "界".repeat(500));
    }

    #[test]
    fn opening_serves_exactly_4300_code_points_whole() {
        let text = "🧭".repeat(4300);
        let record = lines(&[claude_user(&text, "undated")]);
        let trail =
            read_lines(record.as_bytes(), PromptTrailAgent::Claude, Bounds::DEFAULT).unwrap();

        assert_eq!(
            serde_json::to_value(trail).unwrap()["opening"],
            serde_json::json!({ "head": text, "tail": null, "omitted": 0 })
        );
    }

    #[test]
    fn opening_keeps_4000_head_and_300_tail_code_points_above_the_limit() {
        let head = "a".repeat(4000);
        let tail = "z".repeat(300);
        let record = lines(&[claude_user(&format!("{head}m{tail}"), "undated")]);
        let trail =
            read_lines(record.as_bytes(), PromptTrailAgent::Claude, Bounds::DEFAULT).unwrap();

        assert_eq!(
            serde_json::to_value(trail).unwrap()["opening"],
            serde_json::json!({ "head": head, "tail": tail, "omitted": 1 })
        );
    }

    #[test]
    fn opening_cuts_astral_characters_on_code_point_boundaries_and_trims_spaces() {
        let head = "🧭".repeat(3999);
        let middle = "🪸".repeat(17);
        let tail = "🌊".repeat(299);
        let record = lines(&[claude_user(&format!("{head}\n{middle}\t{tail}"), "undated")]);
        let trail =
            read_lines(record.as_bytes(), PromptTrailAgent::Claude, Bounds::DEFAULT).unwrap();

        assert_eq!(
            serde_json::to_value(trail).unwrap()["opening"],
            serde_json::json!({ "head": head, "tail": tail, "omitted": 17 })
        );
    }

    #[test]
    fn unknown_sections_do_not_select_headings_inside_code() {
        let mut compact = claude_user(
            "<system-reminder>hidden</system-reminder>\nThis session is being continued from earlier.\nMore preamble.\n \nSummary:\n<summary>## Who and what\nMaintain the parser.\n````markdown\n## Current Work\ncode-only work\n```\nstill code\n````\n## Notes\n- Check boundaries.\n</summary>",
            "undated",
        );
        compact["isCompactSummary"] = serde_json::json!(true);
        let record = lines(&[compact]);
        let trail =
            read_lines(record.as_bytes(), PromptTrailAgent::Claude, Bounds::DEFAULT).unwrap();
        assert_eq!(trail.summary, None);
    }

    #[test]
    fn pi_compactions_select_progress_or_goal_and_strip_modified_files() {
        for (text, kind, expected) in [
            ("## Goal\nTrace the parser.\n## Progress\n### Done\nStarted.\n### In Progress\n- Repair **streaming**.\n<modified-files>\nprivate-file\n</modified-files>\n### Blocked\nOther work.", TrailSummaryKind::Current, "Repair streaming."),
            ("## Goal\nTrace the parser.\n<modified-files>private-file</modified-files>", TrailSummaryKind::Request, "Trace the parser."),
            ("# Checkpoint\n## Original Request\nTrace the parser.\n## Progress So Far\nRepair streaming.\n## Context Needed to Continue\nOther work.", TrailSummaryKind::Current, "Repair streaming."),
        ] {
            let record = lines(&[
                serde_json::json!({"type": "compaction", "summary": "## Goal\nOld work.", "timestamp": "2026-03-04T09:14:00Z"}),
                serde_json::json!({"type": "compaction", "summary": text, "timestamp": "2026-03-04T09:15:00Z"}),
            ]);
            let trail = read_lines(record.as_bytes(), PromptTrailAgent::Pi, Bounds::DEFAULT).unwrap();
            assert_eq!(trail.count, 0);
            assert_eq!(trail.summary, Some(TrailSummary {
                text: expected.into(), at: Some(1772615700), kind,
            }));
        }
    }

    #[test]
    fn the_newest_compaction_wins_and_its_excerpt_fits_480_code_points() {
        for length in [479, 480, 481, 600] {
            let mut older = claude_user("## Current Work\nOld work.", "2026-03-04T09:16:00Z");
            older["isCompactSummary"] = serde_json::json!(true);
            let mut newest = claude_user("", "2026-03-04T09:15:00Z");
            newest["isCompactSummary"] = serde_json::json!(true);
            newest["message"]["content"] = serde_json::json!([
                {"type": "text", "text": format!("## Goal\n{}", "界".repeat(length))},
                {"type": "image", "text": "not summary text"}
            ]);
            let record = lines(&[
                older,
                newest,
                claude_user("next ask", "2026-03-04T09:17:00Z"),
            ]);
            let trail =
                read_lines(record.as_bytes(), PromptTrailAgent::Claude, Bounds::DEFAULT).unwrap();
            assert_eq!(trail.count, 1);
            let summary = trail.summary.unwrap();
            assert_eq!(summary.kind, TrailSummaryKind::Request);
            assert_eq!(summary.at, Some(1772615700), "newest means record order");
            assert!(summary.text.chars().count() <= 480);
            if length <= 480 {
                assert_eq!(summary.text, "界".repeat(length));
            } else {
                assert!(summary.text.starts_with(&"界".repeat(479)));
            }
        }
    }

    #[test]
    fn claude_summary_cleans_wrappers_and_prefers_work_then_request() {
        for (text, kind, expected) in [
            ("<system-reminder>hidden preamble</system-reminder>\nThis session is being continued from an earlier conversation.\nAnother preamble line.\n\nSummary:\n<summary>\n1. Primary Request and Intent:\nTrace the parser.\n8. Current Work:\n* Repair **streaming**.\n~~~rust\nhidden code\n~~~\n9. Next Step:\nOther work.\n</summary>", "current", "Repair streaming."),
            ("1. Primary Request and Intent:\nTrace the parser.\n2. Key Technical Concepts:\ninternal concepts\n3. Files and Code Sections:\ninternal files\n4. Errors and fixes:\nnone\n5. Problem Solving:\nanalysis\n6. All user messages:\nsynthetic-secret\n7. Pending Tasks:\nmore work", "request", "Trace the parser."),
            ("Summary:\n<summary>\n## Who and what\nMaintain **streaming**.\n## Notes\n- Check boundaries.\n6. **All user messages:**\nsynthetic-secret\n7. **Files and Code Sections:**\ninternal files\n8. **Key Technical Concepts:**\ninternal concepts\n</summary>", "none", ""),
            ("## Goal\nInitial goal.\n## Current state\nFirst work.\n## Current Work\nLater work.", "current", "First work."),
        ] {
            let mut compact = claude_user(text, "2026-03-04T09:15:00Z");
            compact["isCompactSummary"] = serde_json::json!(true);
            let record = lines(&[compact]);
            let trail = read_lines(record.as_bytes(), PromptTrailAgent::Claude, Bounds::DEFAULT).unwrap();
            assert_eq!(trail.count, 0);
            let wire = serde_json::to_value(trail).unwrap();
            assert_eq!(wire["summary"], if kind == "none" { Value::Null } else { serde_json::json!({
                "text": expected, "at": 1772615700, "kind": kind
            }) }, "{text}");
        }
    }

    #[test]
    fn claude_summary_selects_current_work_without_counting_a_prompt() {
        let mut compact = claude_user(
            "1. **Primary Request and Intent:**\nTrace the parser.\n\n6. **All user messages:**\nsynthetic-secret\n\n8. **Current Work:**\n- Repair **streaming**.\n```rust\nlet hidden = 1;\n```\n- Check boundaries.\n9. **Optional Next Step:**\nOther work.",
            "2026-03-04T09:15:00Z",
        );
        compact["isCompactSummary"] = serde_json::json!(true);
        let record = lines(&[compact]);
        let trail =
            read_lines(record.as_bytes(), PromptTrailAgent::Claude, Bounds::DEFAULT).unwrap();
        assert_eq!(trail.count, 0);
        assert_eq!(trail.newest_at, None);
        let wire = serde_json::to_value(trail).unwrap();
        assert_eq!(
            wire["summary"],
            serde_json::json!({
                "text": "Repair streaming. Check boundaries.", "at": 1772615700, "kind": "current"
            })
        );
    }

    #[test]
    fn earlier_prompts_immediately_precede_the_last_three() {
        for (count, earlier, recent) in [
            (
                14,
                vec![
                    "turn 3", "turn 4", "turn 5", "turn 6", "turn 7", "turn 8", "turn 9",
                    "turn 10", "turn 11",
                ],
                vec!["turn 12", "turn 13", "turn 14"],
            ),
            (
                5,
                vec!["turn 1", "turn 2"],
                vec!["turn 3", "turn 4", "turn 5"],
            ),
            (3, vec![], vec!["turn 1", "turn 2", "turn 3"]),
            (0, vec![], vec![]),
        ] {
            let record = lines(
                &(1..=count)
                    .map(|turn| claude_user(&format!("turn {turn}"), "2026-03-04T09:15:00Z"))
                    .collect::<Vec<_>>(),
            );
            let trail =
                read_lines(record.as_bytes(), PromptTrailAgent::Claude, Bounds::DEFAULT).unwrap();
            assert_eq!(trail.count, count);
            assert_eq!(texts(&trail.recent), recent);
            let wire = serde_json::to_value(&trail).unwrap();
            let actual: Vec<_> = wire["earlier"]
                .as_array()
                .expect("earlier is always serialized")
                .iter()
                .map(|prompt| prompt["text"].as_str().unwrap())
                .collect();
            assert_eq!(actual, earlier);
            assert_eq!(actual.len() + trail.recent.len(), count.min(12) as usize);
        }
    }

    #[test]
    fn queued_human_prompts_count_once_at_the_attachment_position() {
        let queued = serde_json::json!({
            "type": "attachment", "timestamp": "2026-03-04T09:16:00Z",
            "attachment": {"type": "queued_command", "commandMode": "prompt",
                "origin": {"kind": "human"}, "prompt": "inspect the buffer"}
        });
        let mut entries = vec![claude_user("start tracing", "2026-03-04T09:15:00Z")];
        let mut meta_line = queued.clone();
        meta_line["isMeta"] = serde_json::json!(true);
        entries.push(meta_line);
        for (key, value) in [
            ("origin", serde_json::json!({"kind": "task-notification"})),
            ("origin", serde_json::json!({"kind": "hook"})),
            ("origin", Value::Null),
            ("isMeta", serde_json::json!(true)),
            ("commandMode", serde_json::json!("task-notification")),
            ("commandMode", serde_json::json!("shell")),
            ("type", serde_json::json!("other")),
            (
                "prompt",
                serde_json::json!("<system-reminder>injected</system-reminder>"),
            ),
            ("prompt", serde_json::json!("  ")),
            (
                "prompt",
                serde_json::json!([{"type": "tool_result", "content": "done"}, {"type": "text", "text": "inspect the buffer"}]),
            ),
        ] {
            let mut ignored = queued.clone();
            ignored["attachment"][key] = value;
            entries.push(ignored);
        }
        entries.push(queued);
        entries.push(serde_json::json!({
            "type": "user", "timestamp": "2026-03-04T09:17:00Z",
            "message": {"role": "user", "content": [
                {"type": "tool_result", "content": "done"},
                {"type": "text", "text": "inspect the buffer"}
            ]}
        }));
        entries.push(serde_json::json!({
            "type": "attachment", "timestamp": "2026-03-04T09:18:00Z",
            "attachment": {"type": "queued_command", "commandMode": "prompt",
                "origin": {"kind": "human"}, "timestamp": "2026-03-04T09:20:00Z",
                "prompt": [{"type": "text", "text": "check\n the boundary"}, {"type": "image", "text": "not prompt text"}]}
        }));
        let record = lines(&entries);
        let trail =
            read_lines(record.as_bytes(), PromptTrailAgent::Claude, Bounds::DEFAULT).unwrap();
        assert_eq!(trail.count, 3);
        assert_eq!(
            texts(&trail.recent),
            ["start tracing", "inspect the buffer", "check the boundary"]
        );
        assert_eq!(trail.recent[1].at, Some(1772615760));
        assert_eq!(trail.newest_at, Some(1772615880));
        assert_eq!(trail.recent[2].at, trail.newest_at);
    }

    #[test]
    fn a_claude_record_reads_what_was_asked_and_nothing_else() {
        let home = FixtureHome::new();
        let record = home.write("records/claude.jsonl", &claude_record_lines());

        let trail = read(&record, PromptTrailAgent::Claude).expect("a readable record");

        assert_eq!(trail.agent, PromptTrailAgent::Claude);
        assert_eq!(trail.count, 3);
        assert_eq!(
            trail.first.as_ref().map(|first| first.text.as_str()),
            Some("why does the beacon relay drop every third frame")
        );
        // The tool result, the hook's own turn, the command output and the
        // bare slash command are all the harness talking, not the person.
        assert_eq!(
            texts(&trail.recent),
            vec![
                "why does the beacon relay drop every third frame",
                "/deploy beacon-relay staging",
                "pin it to the encoder then",
            ]
        );
        assert_eq!(trail.title.as_deref(), Some("Beacon relay frame drops"));
        assert_eq!(trail.newest_at, Some(1772617212));
        assert_eq!(
            trail.first.as_ref().and_then(|first| first.at),
            Some(1772615700)
        );
    }

    #[test]
    fn a_claude_title_that_says_nothing_new_is_no_title() {
        let home = FixtureHome::new();

        let only_the_harness = home.write(
            "records/harness.jsonl",
            &lines(&[
                claude_user("trace the ferry timetable import", "2026-03-04T09:15:00Z"),
                serde_json::json!({ "type": "ai-title", "aiTitle": "Claude Code" }),
            ]),
        );
        assert_eq!(
            read(&only_the_harness, PromptTrailAgent::Claude)
                .expect("a readable record")
                .title,
            None
        );

        let echoing_the_prompt = home.write(
            "records/echo.jsonl",
            &lines(&[
                claude_user("trace the ferry timetable import", "2026-03-04T09:15:00Z"),
                serde_json::json!({ "type": "ai-title", "aiTitle": "Trace The Ferry Timetable Import" }),
            ]),
        );
        assert_eq!(
            read(&echoing_the_prompt, PromptTrailAgent::Claude)
                .expect("a readable record")
                .title,
            None
        );

        let its_own = home.write(
            "records/own.jsonl",
            &lines(&[
                claude_user("trace the ferry timetable import", "2026-03-04T09:15:00Z"),
                serde_json::json!({ "type": "ai-title", "aiTitle": "Ferry timetable import" }),
            ]),
        );
        assert_eq!(
            read(&its_own, PromptTrailAgent::Claude)
                .expect("a readable record")
                .title
                .as_deref(),
            Some("Ferry timetable import")
        );
    }

    #[test]
    fn a_codex_record_skips_its_preamble_and_reads_an_image_as_one() {
        let home = FixtureHome::new();
        let record = home.write("records/rollout.jsonl", &codex_record_lines());

        let trail = read(&record, PromptTrailAgent::Codex).expect("a readable record");

        assert_eq!(trail.agent, PromptTrailAgent::Codex);
        assert_eq!(trail.count, 3);
        assert_eq!(
            trail.first.as_ref().map(|first| first.text.as_str()),
            Some("rewrite the lantern parser so it streams")
        );
        assert_eq!(
            serde_json::to_value(&trail).unwrap()["opening"],
            serde_json::json!({
                "head": "rewrite the lantern parser so it streams",
                "tail": null,
                "omitted": 0,
            })
        );
        assert_eq!(
            texts(&trail.recent),
            vec![
                "rewrite the lantern parser so it streams",
                "here is the trace [image] and the log",
                // The whole element reads as one image: what it wrapped is
                // the harness's account of the file, and a closing tag left
                // standing would be read as part of what was asked.
                "[image] how shall I fill in this form",
            ]
        );
        // The web already holds codex's own terminal title; the record's is
        // none of a trail's business.
        assert_eq!(trail.title, None);
        assert_eq!(trail.newest_at, Some(1772698320));
    }

    #[test]
    fn prompt_trail_excludes_injected_codex_turns() {
        let home = FixtureHome::new();
        let mut turns: Vec<_> = [
            "<subagent_notification>{\"agent_id\":\"child\",\"status\":{\"completed\":\"generated result\"}}</subagent_notification>",
            "<recommended_plugins>Generated plugin suggestions</recommended_plugins>",
            "<codex_internal_context source=\"goal\">Continue the task</codex_internal_context>",
            "<skill><name>example</name><path>/workspace/skill.md</path>Injected instructions</skill>",
            "<user_action><context>User initiated a review</context><action>review</action><results>Generated review</results></user_action>",
        ].into_iter().map(|text| serde_json::json!({"type": "response_item", "payload": {
            "type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]
        }})).collect();
        turns.push(serde_json::json!({"type": "response_item", "payload": {
            "type": "message", "role": "user", "content": [{"type": "input_text", "text": "The actual request"}]
        }}));
        let record = home.write("records/codex.jsonl", &lines(&turns));
        let trail = read(&record, PromptTrailAgent::Codex).unwrap();
        assert_eq!(trail.count, 1);
        assert_eq!(trail.first.unwrap().text, "The actual request");
        assert_eq!(texts(&trail.recent), vec!["The actual request"]);
    }

    #[test]
    fn prompt_trail_normalizes_both_claude_command_orders() {
        let home = FixtureHome::new();
        let record = home.write("records/claude.jsonl", &lines(&[
            claude_user("<local-command-caveat>Generated local-command warning</local-command-caveat>", "2026-03-04T09:00:00Z"),
            claude_user("<command-name>/inspect</command-name><command-message>inspect</command-message><command-args>the parser</command-args>", "2026-03-04T09:01:00Z"),
            claude_user("<command-message>inspect</command-message><command-name>/inspect</command-name><command-args>the cache</command-args>", "2026-03-04T09:02:00Z"),
        ]));
        let trail = read(&record, PromptTrailAgent::Claude).unwrap();
        assert_eq!(trail.count, 2);
        assert_eq!(trail.first.unwrap().text, "/inspect the parser");
        assert_eq!(trail.opening.unwrap().head, "/inspect the parser");
        assert_eq!(
            texts(&trail.recent),
            vec!["/inspect the parser", "/inspect the cache"]
        );
    }

    #[test]
    fn a_claude_paste_block_reads_as_the_pasted_text_without_its_wrapper() {
        let line = claude_user(
            "<pasted_content id=\"ec3c\">\nfirst line of the paste\nsecond line of the paste\n</pasted_content id=\"ec3c\">",
            "2026-03-04T09:00:00Z",
        );
        assert_eq!(
            prompt_text(PromptTrailAgent::Claude, &line).as_deref(),
            Some("first line of the paste second line of the paste")
        );
    }

    #[test]
    fn a_claude_paste_block_keeps_typed_text_before_and_after_it() {
        let raw = "check the harbor log\n<pasted_content id=\"a1b2\">\nline one\nline two\n</pasted_content id=\"a1b2\">\n[Image #2]";
        assert_eq!(
            strip_pasted_content_tags(raw),
            "check the harbor log\nline one\nline two\n[Image #2]"
        );
        let line = claude_user(raw, "2026-03-04T09:00:00Z");
        assert_eq!(
            prompt_text(PromptTrailAgent::Claude, &line).as_deref(),
            Some("check the harbor log line one line two [Image #2]")
        );
    }

    #[test]
    fn an_unpaired_or_inline_claude_paste_tag_is_left_untouched() {
        for raw in [
            "<pasted_content id=\"ec3c\">\nfirst line\n</pasted_content id=\"ffff\">",
            "<pasted_content id=\"ec3c\">\nfirst line with no closing tag",
            "words before <pasted_content id=\"ec3c\">\nfirst line\n</pasted_content id=\"ec3c\">",
        ] {
            assert_eq!(strip_pasted_content_tags(raw), raw, "{raw:?}");
            let line = claude_user(raw, "2026-03-04T09:00:00Z");
            assert_eq!(
                prompt_text(PromptTrailAgent::Claude, &line).as_deref(),
                Some(clean(raw).as_str()),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn an_outer_claude_paste_wrapper_keeps_inner_paste_tag_lines_verbatim() {
        let raw = "<pasted_content id=\"a1\">\nouter\n<pasted_content id=\"b2\">\ninner\n</pasted_content id=\"b2\">\n</pasted_content id=\"a1\">";
        assert_eq!(
            strip_pasted_content_tags(raw),
            "outer\n<pasted_content id=\"b2\">\ninner\n</pasted_content id=\"b2\">"
        );
        let line = claude_user(raw, "2026-03-04T09:00:00Z");
        assert_eq!(
            prompt_text(PromptTrailAgent::Claude, &line).as_deref(),
            Some("outer <pasted_content id=\"b2\"> inner </pasted_content id=\"b2\">")
        );
    }

    #[test]
    fn two_separate_top_level_claude_paste_blocks_are_both_unwrapped() {
        let raw = "<pasted_content id=\"a1\">\nfirst block\n</pasted_content id=\"a1\">\nbetween\n<pasted_content id=\"b2\">\nsecond block\n</pasted_content id=\"b2\">";
        assert_eq!(
            strip_pasted_content_tags(raw),
            "first block\nbetween\nsecond block"
        );
        let line = claude_user(raw, "2026-03-04T09:00:00Z");
        assert_eq!(
            prompt_text(PromptTrailAgent::Claude, &line).as_deref(),
            Some("first block between second block")
        );
    }

    #[test]
    fn an_image_element_reads_as_one_image_however_it_was_written() {
        // An element with the harness's own account of the file inside it.
        assert_eq!(
            replace_image_tags("<image 1>harbour-form.png</image> how shall I fill this in"),
            "[image] how shall I fill this in"
        );
        // A tag left open keeps the words after it.
        assert_eq!(
            replace_image_tags("here is the trace <image 1> and the log"),
            "here is the trace [image] and the log"
        );
        // A closing tag with no element around it is dropped where it
        // stands rather than surfacing as part of the prompt.
        assert_eq!(
            replace_image_tags("</image> how shall I fill this in"),
            " how shall I fill this in"
        );
        // One left open, then a complete one: two images, with the words
        // between them kept. The second element's closing tag was never
        // the first tag's to reach forward to.
        assert_eq!(
            replace_image_tags("<image 1> and see <image 2>photo</image> for comparison"),
            "[image] and see [image] for comparison"
        );
        // Two of them, and a word that merely begins the same way.
        assert_eq!(
            replace_image_tags("<image 1>a</image> and <image 2>b</image> of the images"),
            "[image] and [image] of the images"
        );
        assert_eq!(
            replace_image_tags("the imagery of the harbour"),
            "the imagery of the harbour"
        );
    }

    #[test]
    fn opening_reads_an_attached_image_as_a_placeholder() {
        let record = lines(&[serde_json::json!({
            "type": "response_item",
            "payload": { "type": "message", "role": "user", "content": [
                { "type": "input_text", "text": "Compare\n  <image 1>preview.png</image>\twith the original." },
            ]},
        })]);
        let trail =
            read_lines(record.as_bytes(), PromptTrailAgent::Codex, Bounds::DEFAULT).unwrap();

        assert_eq!(
            trail.opening.unwrap().head,
            "Compare [image] with the original."
        );
    }

    #[test]
    fn a_pi_record_reads_a_string_turn_and_a_block_turn_alike() {
        let home = FixtureHome::new();
        let record = home.write("records/pi.jsonl", &pi_record_lines());

        let trail = read(&record, PromptTrailAgent::Pi).expect("a readable record");

        assert_eq!(trail.agent, PromptTrailAgent::Pi);
        assert_eq!(trail.count, 2);
        assert_eq!(
            texts(&trail.recent),
            vec!["start the tide gauge importer", "now chunk it by station"]
        );
        assert_eq!(trail.title, None);
        assert_eq!(trail.newest_at, Some(1772795100));
    }

    #[test]
    fn a_pi_skill_invocation_survives_the_prompt_trail_cut() {
        // Same record envelope as preface/fixtures/pi-record.jsonl; the body
        // is synthetic so no installed skill's instructions are copied here.
        let expanded = format!(
            "<skill name=\"neutral-skill\" location=\"/skills/neutral-skill/SKILL.md\">\n{}\n</skill>\n\nDraw the module map.",
            "Synthetic instructions. ".repeat(40),
        );
        for content in [
            serde_json::json!(expanded),
            serde_json::json!([{ "type": "text", "text": expanded }]),
        ] {
            let record = lines(&[serde_json::json!({
                "type": "message",
                "timestamp": "2026-03-06T11:00:00Z",
                "message": { "role": "user", "content": content },
            })]);
            let trail = read_lines(record.as_bytes(), PromptTrailAgent::Pi, Bounds::DEFAULT)
                .expect("readable skill turn");
            assert_eq!(trail.count, 1);
            assert_eq!(
                trail.first.as_ref().unwrap().text,
                "/skill:neutral-skill Draw the module map."
            );
            assert_eq!(
                trail.opening.unwrap().head,
                "/skill:neutral-skill Draw the module map."
            );
            assert_eq!(
                texts(&trail.recent),
                ["/skill:neutral-skill Draw the module map."]
            );
        }
    }

    #[test]
    fn a_trail_keeps_only_the_last_three_prompts() {
        let home = FixtureHome::new();
        let record = home.write(
            "records/many.jsonl",
            &lines(
                &(1..=5)
                    .map(|turn| {
                        claude_user(
                            &format!("turn {turn}"),
                            &format!("2026-03-04T09:0{turn}:00Z"),
                        )
                    })
                    .collect::<Vec<_>>(),
            ),
        );

        let trail = read(&record, PromptTrailAgent::Claude).expect("a readable record");

        assert_eq!(trail.count, 5);
        assert_eq!(
            trail.first.as_ref().map(|first| first.text.as_str()),
            Some("turn 1")
        );
        assert_eq!(texts(&trail.recent), vec!["turn 3", "turn 4", "turn 5"]);
    }

    #[test]
    fn a_record_of_nothing_asked_is_an_empty_trail_and_not_a_missing_one() {
        let home = FixtureHome::new();
        let record = home.write(
            "records/quiet.jsonl",
            &lines(&[serde_json::json!({
                "type": "assistant",
                "message": { "role": "assistant", "content": [{ "type": "text", "text": "hello" }] },
            })]),
        );

        let trail = read(&record, PromptTrailAgent::Claude).expect("a readable record");

        assert_eq!(trail.count, 0);
        assert_eq!(trail.first, None);
        assert!(trail.recent.is_empty());
        assert_eq!(trail.newest_at, None);
        assert_eq!(
            serde_json::to_value(trail).unwrap().get("opening"),
            Some(&Value::Null)
        );
    }

    #[test]
    fn a_record_past_the_size_bound_is_unreadable_and_a_missing_one_is_absent() {
        let home = FixtureHome::new();

        let oversize = home.write("records/huge.jsonl", "");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&oversize)
            .expect("fixture record")
            .set_len(MAX_RECORD_BYTES + 1)
            .expect("a record past the bound");
        assert_eq!(
            read(&oversize, PromptTrailAgent::Claude),
            Err(PromptTrailReason::Unreadable)
        );

        assert_eq!(
            read(
                &home.path().join("records/never-written.jsonl"),
                PromptTrailAgent::Claude
            ),
            Err(PromptTrailReason::NoRecord)
        );
    }

    /// A prompt too big to hold is a prompt this cannot read, and a trail
    /// that quietly left it out would be a wrong answer rather than a
    /// partial one — so the whole record is refused instead.
    #[test]
    fn a_line_past_its_own_bound_refuses_the_record() {
        let small = Bounds {
            record_bytes: 1024 * 1024,
            line_bytes: 256,
        };
        let record = lines(&[
            claude_user("first, the short one", "2026-03-04T09:14:00Z"),
            claude_user(&"x".repeat(small.line_bytes), "2026-03-04T09:15:00Z"),
            claude_user("and the short one after it", "2026-03-04T09:16:00Z"),
        ]);

        assert_eq!(
            read_lines(record.as_bytes(), PromptTrailAgent::Claude, small),
            Err(PromptTrailReason::Unreadable)
        );

        // Everything inside the bound still reads.
        let within = lines(&[claude_user("first, the short one", "2026-03-04T09:14:00Z")]);
        assert_eq!(
            read_lines(within.as_bytes(), PromptTrailAgent::Claude, small)
                .expect("a readable record")
                .count,
            1
        );
    }

    /// The line bound is generous on purpose: a pasted image rides inside
    /// the user's own line as base64, and a bound that cut those off would
    /// drop real prompts rather than protect anything.
    #[test]
    fn the_line_bound_is_roomy_enough_for_a_prompt_carrying_an_image() {
        const {
            assert!(
                MAX_LINE_BYTES >= 8 * 1024 * 1024,
                "a prompt with an image pasted into it runs to several megabytes"
            );
            assert!(
                (MAX_LINE_BYTES as u64) < MAX_RECORD_BYTES,
                "one line must not be allowed to outgrow the whole record"
            );
        }
    }

    /// A file that is not a record at all must not read as a pane nobody
    /// ever asked anything.
    #[test]
    fn a_record_whose_lines_are_not_json_is_unreadable() {
        let home = FixtureHome::new();
        let record = home.write(
            "records/not-a-record.jsonl",
            "the ferry timetable\nand some more of it\n",
        );

        assert_eq!(
            read(&record, PromptTrailAgent::Claude),
            Err(PromptTrailReason::Unreadable)
        );

        // A record with one readable line among the noise is still a
        // record: a harness writes its own last line half finished.
        let half_written = home.write(
            "records/half-written.jsonl",
            &(lines(&[claude_user(
                "trace the ferry import",
                "2026-03-04T09:15:00Z",
            )]) + "{\"type\":\"user\",\"mess"),
        );
        assert_eq!(
            read(&half_written, PromptTrailAgent::Claude)
                .expect("a readable record")
                .count,
            1
        );

        // And an empty file is an empty trail, not an unreadable one.
        let empty = home.write("records/empty.jsonl", "");
        assert_eq!(
            read(&empty, PromptTrailAgent::Claude)
                .expect("a readable record")
                .count,
            0
        );
    }

    /// A record being written to can pass the bound while this is walking
    /// it, so the bound is on the bytes actually taken, not only on what a
    /// stat said before the read.
    #[test]
    fn a_record_that_grows_past_the_bound_mid_read_is_unreadable() {
        let bound = Bounds {
            record_bytes: 4096,
            line_bytes: 1024,
        };
        let mut record = lines(&[claude_user(
            "trace the ferry import",
            "2026-03-04T09:15:00Z",
        )]);
        while record.len() as u64 <= bound.record_bytes {
            record.push_str(&lines(&[claude_user(
                "and keep tracing it",
                "2026-03-04T09:16:00Z",
            )]));
        }

        assert_eq!(
            read_lines(record.as_bytes(), PromptTrailAgent::Claude, bound),
            Err(PromptTrailReason::Unreadable)
        );

        // The same record, well short of the bound, still reads.
        let within = &record[..bound.record_bytes as usize / 2];
        let within = &within[..within.rfind('\n').expect("a whole line") + 1];
        assert!(read_lines(within.as_bytes(), PromptTrailAgent::Claude, bound).is_ok());
    }

    #[test]
    fn a_claude_record_is_found_under_its_project_directory() {
        let home = FixtureHome::new();
        let id = "5f2a9c11-0b44-4d8e-9a10-6c3b7e5d1f22";
        assert_eq!(
            record_path(
                Some(home.path()),
                PromptTrailAgent::Claude,
                AgentSessionRefKind::Id,
                id,
                None
            ),
            None,
            "a record nobody has written is no record"
        );

        let written = home.write(&format!(".claude/projects/-invented-beacon/{id}.jsonl"), "");
        assert_eq!(
            record_path(
                Some(home.path()),
                PromptTrailAgent::Claude,
                AgentSessionRefKind::Id,
                id,
                None
            ),
            Some(written)
        );
    }

    #[test]
    fn a_path_the_harness_reported_beats_one_derived_from_the_id() {
        let home = FixtureHome::new();
        let id = "5f2a9c11-0b44-4d8e-9a10-6c3b7e5d1f22";
        home.write(&format!(".claude/projects/-invented-beacon/{id}.jsonl"), "");
        let reported = home.write("elsewhere/moved.jsonl", "");

        assert_eq!(
            record_path(
                Some(home.path()),
                PromptTrailAgent::Claude,
                AgentSessionRefKind::Id,
                id,
                reported.to_str(),
            ),
            // Resolved, because a reported path is only honoured once it
            // has been: it names the same file either way.
            Some(reported.canonicalize().expect("a real fixture record"))
        );

        // A reported path that is not there falls back to the derivation
        // rather than answering nothing.
        assert!(record_path(
            Some(home.path()),
            PromptTrailAgent::Claude,
            AgentSessionRefKind::Id,
            id,
            home.path().join("elsewhere/gone.jsonl").to_str(),
        )
        .is_some_and(|path| path.ends_with(format!("{id}.jsonl"))));
    }

    #[test]
    fn a_reported_path_is_honoured_only_where_it_can_only_be_a_record() {
        let home = FixtureHome::new();
        let id = "5f2a9c11-0b44-4d8e-9a10-6c3b7e5d1f22";
        let derived = home.write(&format!(".claude/projects/-invented-beacon/{id}.jsonl"), "");

        let reported = |path: Option<&Path>| {
            record_path(
                Some(home.path()),
                PromptTrailAgent::Claude,
                AgentSessionRefKind::Id,
                id,
                path.and_then(Path::to_str),
            )
        };

        // A record filed somewhere unusual inside home is still a record:
        // a harness whose configuration directory has moved reports one.
        let relocated = home.write("elsewhere/records/moved.jsonl", "");
        assert_eq!(
            reported(Some(&relocated)),
            Some(relocated.canonicalize().expect("a real fixture record"))
        );

        // Outside home it is not this server's to read.
        let outside = std::env::temp_dir().join(format!(
            "herdr-prompt-trail-outside-{}.jsonl",
            std::process::id()
        ));
        std::fs::write(&outside, "").expect("a file outside the fixture home");
        assert_eq!(
            reported(Some(&outside)),
            Some(derived.clone()),
            "a path outside home falls back to the derivation"
        );

        // Nor by way of a link that leads out of it.
        #[cfg(unix)]
        {
            let link = home.path().join("elsewhere/linked.jsonl");
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&outside, &link).expect("a link out of home");
            assert_eq!(
                reported(Some(&link)),
                Some(derived.clone()),
                "a link under home pointing outside it is still outside it"
            );

            let dangling = home.path().join("elsewhere/dangling.jsonl");
            let _ = std::fs::remove_file(&dangling);
            std::os::unix::fs::symlink(home.path().join("elsewhere/gone.jsonl"), &dangling)
                .expect("a link to nowhere");
            assert_eq!(reported(Some(&dangling)), Some(derived.clone()));
        }
        let _ = std::fs::remove_file(&outside);

        // Only the one extension every harness here writes.
        let wrong_kind = home.write("elsewhere/records/notes.txt", "");
        assert_eq!(reported(Some(&wrong_kind)), Some(derived.clone()));

        // And never a directory.
        let directory = home.path().join("elsewhere/records");
        assert_eq!(reported(Some(&directory)), Some(derived.clone()));

        // A desk with no home to measure against honours no reported path.
        assert_eq!(
            record_path(
                None,
                PromptTrailAgent::Claude,
                AgentSessionRefKind::Id,
                id,
                relocated.to_str(),
            ),
            None
        );
    }

    #[test]
    fn an_id_that_is_a_route_somewhere_else_names_no_record() {
        let home = FixtureHome::new();
        home.write(".claude/projects/-invented-beacon/secret.jsonl", "");

        for id in ["../secret", "-invented-beacon/secret", "a/../../secret", ""] {
            assert_eq!(
                record_path(
                    Some(home.path()),
                    PromptTrailAgent::Claude,
                    AgentSessionRefKind::Id,
                    id,
                    None
                ),
                None,
                "id {id:?} was spelled into a path"
            );
        }
    }

    #[test]
    fn a_codex_record_is_found_by_the_id_in_its_rollout_name() {
        let home = FixtureHome::new();
        let id = "0199f3c2b7d84a1e9c05";
        let written = home.write(
            &format!(".codex/sessions/2026/03/05/rollout-2026-03-05T08-00-00-{id}.jsonl"),
            "",
        );

        assert_eq!(
            record_path(
                Some(home.path()),
                PromptTrailAgent::Codex,
                AgentSessionRefKind::Id,
                id,
                None
            ),
            Some(written)
        );
        assert_eq!(
            record_path(
                Some(home.path()),
                PromptTrailAgent::Codex,
                AgentSessionRefKind::Id,
                "0199f3c2b7d84a1e9c06",
                None
            ),
            None
        );
    }

    #[test]
    fn a_pi_record_is_the_file_the_session_names() {
        let home = FixtureHome::new();
        let written = home.write(".pi/agent/sessions/tide-gauge.jsonl", "");

        assert_eq!(
            record_path(
                Some(home.path()),
                PromptTrailAgent::Pi,
                AgentSessionRefKind::Path,
                written.to_str().expect("a utf-8 fixture path"),
                None,
            ),
            Some(written)
        );
        assert_eq!(
            record_path(
                Some(home.path()),
                PromptTrailAgent::Pi,
                AgentSessionRefKind::Path,
                home.path()
                    .join(".pi/agent/sessions/gone.jsonl")
                    .to_str()
                    .expect("a utf-8 fixture path"),
                None,
            ),
            None
        );
    }

    #[test]
    fn only_the_harnesses_whose_records_this_reads_are_named() {
        assert_eq!(trail_agent("claude"), Some(PromptTrailAgent::Claude));
        assert_eq!(trail_agent("codex"), Some(PromptTrailAgent::Codex));
        assert_eq!(trail_agent("pi"), Some(PromptTrailAgent::Pi));
        assert_eq!(trail_agent("agy"), Some(PromptTrailAgent::Agy));
        for other in ["omp", "copilot", "droid", "", "Claude"] {
            assert_eq!(trail_agent(other), None, "agent {other:?}");
        }
    }

    #[test]
    fn a_prompt_is_one_row_of_text_however_it_was_written() {
        assert_eq!(clean("  one\n\ttwo   three \n"), "one two three");
        assert_eq!(clean("\u{7}bell\u{1b}[0m"), "bell[0m");
        assert_eq!(clean("   \n  "), "");
    }

    #[test]
    fn a_long_prompt_is_cut_at_a_word_and_says_that_it_was() {
        assert_eq!(cut("short enough", 40), "short enough");
        assert_eq!(cut("one two three four", 11), "one two…");
        // A single word with no boundary worth keeping is cut where the
        // limit falls rather than back to almost nothing.
        assert_eq!(cut("a bbbbbbbbbbbbbbbb", 8), "a bbbbbb…");
        assert_eq!(cut("ありがとう ございます", 6), "ありがとう…");
    }

    #[test]
    fn the_times_a_harness_writes_read_as_unix_seconds() {
        assert_eq!(unix_seconds_from_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            unix_seconds_from_rfc3339("2026-03-04T09:15:00.120Z"),
            Some(1772615700)
        );
        assert_eq!(
            unix_seconds_from_rfc3339("2026-03-04T09:15:00.120456789Z"),
            Some(1772615700)
        );
        // An offset is what it says: the same instant, spelled locally.
        assert_eq!(
            unix_seconds_from_rfc3339("2026-03-04T10:15:00+01:00"),
            Some(1772615700)
        );
        assert_eq!(
            unix_seconds_from_rfc3339("2026-03-04T04:15:00-05:00"),
            Some(1772615700)
        );
        // A leap day, which the shifted-era arithmetic is there for.
        assert_eq!(
            unix_seconds_from_rfc3339("2024-02-29T00:00:00Z"),
            Some(1709164800)
        );
        for nonsense in [
            "",
            "yesterday",
            "2026-03-04",
            "2026-03-04 09:15",
            "2026-13-04T09:15:00Z",
            "2026-03-04T25:15:00Z",
            "1969-12-31T23:59:59Z",
        ] {
            assert_eq!(
                unix_seconds_from_rfc3339(nonsense),
                None,
                "time {nonsense:?}"
            );
        }
    }

    #[test]
    fn agy_prompt_trail_reads_explicit_prompts_timestamps_and_checkpoints() {
        let lines = [
            serde_json::json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "created_at": "2026-03-04T09:15:00Z",
                "content": "<USER_REQUEST>\n  Explain\t the relay\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nignored\n</USER_SETTINGS_CHANGE>"
            }),
            serde_json::json!({
                "step_index": 1,
                "source": "USER_IMPLICIT",
                "type": "USER_INPUT",
                "created_at": "2026-03-04T09:16:00Z",
                "content": "<USER_REQUEST>\nImplicit input\n</USER_REQUEST>"
            }),
            serde_json::json!({
                "step_index": 2,
                "source": "SYSTEM",
                "type": "CHECKPOINT",
                "created_at": "2026-03-04T09:17:00Z",
                "content": "## Current Work\nWiring the relay."
            }),
            serde_json::json!({
                "step_index": 3,
                "source": "SYSTEM",
                "type": "CHECKPOINT",
                "created_at": "2026-03-04T09:18:00Z",
                "content": "   \n  "
            }),
            serde_json::json!({
                "step_index": 4,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "created_at": "2026-03-04T09:20:00Z",
                "content": "<USER_REQUEST>\n   \n</USER_REQUEST>"
            }),
            serde_json::json!({
                "step_index": 5,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "created_at": "2026-03-04T09:25:00Z",
                "content": "<USER_REQUEST>\nShip the relay\n</USER_REQUEST>"
            }),
        ];
        let record = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let trail = read_lines(record.as_bytes(), PromptTrailAgent::Agy, Bounds::DEFAULT).unwrap();
        assert_eq!(trail.agent, PromptTrailAgent::Agy);
        assert_eq!(trail.count, 2);
        assert_eq!(trail.newest_at, Some(1772616300));
        assert_eq!(
            trail.first,
            Some(TrailPrompt {
                text: "Explain the relay".into(),
                at: Some(1772615700),
            })
        );
        assert_eq!(trail.opening.unwrap().head, "Explain the relay");
        assert_eq!(
            trail.recent,
            vec![
                TrailPrompt {
                    text: "Explain the relay".into(),
                    at: Some(1772615700),
                },
                TrailPrompt {
                    text: "Ship the relay".into(),
                    at: Some(1772616300),
                },
            ]
        );
        assert!(trail.summary.is_none());
    }

    #[test]
    fn agy_falls_back_to_created_at_when_timestamp_is_null_or_unparseable() {
        let lines = [
            serde_json::json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "timestamp": Value::Null,
                "created_at": "2026-03-04T09:15:00Z",
                "content": "<USER_REQUEST>\nFirst ask\n</USER_REQUEST>"
            }),
            serde_json::json!({
                "step_index": 1,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "timestamp": "not-a-timestamp",
                "created_at": "2026-03-04T09:16:00Z",
                "content": "<USER_REQUEST>\nSecond ask\n</USER_REQUEST>"
            }),
        ];
        let record = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let trail = read_lines(record.as_bytes(), PromptTrailAgent::Agy, Bounds::DEFAULT).unwrap();
        assert_eq!(trail.count, 2);
        assert_eq!(trail.first.as_ref().and_then(|p| p.at), Some(1772615700));
        assert_eq!(trail.newest_at, Some(1772615760));
    }

    #[test]
    fn non_agy_agents_do_not_fall_back_to_created_at() {
        let claude_record = serde_json::json!({
            "type": "user",
            "created_at": "2026-03-04T09:15:00Z",
            "message": { "role": "user", "content": "ask claude" }
        })
        .to_string();
        let claude_trail = read_lines(
            claude_record.as_bytes(),
            PromptTrailAgent::Claude,
            Bounds::DEFAULT,
        )
        .unwrap();
        assert_eq!(claude_trail.count, 1);
        assert_eq!(claude_trail.first.as_ref().and_then(|p| p.at), None);
        assert_eq!(claude_trail.newest_at, None);

        let pi_record = serde_json::json!({
            "type": "message",
            "created_at": "2026-03-04T09:15:00Z",
            "message": { "role": "user", "content": "ask pi" }
        })
        .to_string();
        let pi_trail =
            read_lines(pi_record.as_bytes(), PromptTrailAgent::Pi, Bounds::DEFAULT).unwrap();
        assert_eq!(pi_trail.count, 1);
        assert_eq!(pi_trail.first.as_ref().and_then(|p| p.at), None);
        assert_eq!(pi_trail.newest_at, None);
    }

    #[test]
    fn agy_ignores_non_user_input_steps_even_with_user_explicit_source() {
        let lines = [
            serde_json::json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "SYSTEM_MESSAGE",
                "created_at": "2026-03-04T09:15:00Z",
                "content": "<USER_REQUEST>\nNot a user input step\n</USER_REQUEST>"
            }),
            serde_json::json!({
                "step_index": 1,
                "source": "USER_EXPLICIT",
                "type": "PLANNER_RESPONSE",
                "created_at": "2026-03-04T09:16:00Z",
                "content": "<USER_REQUEST>\nAlso not a user input step\n</USER_REQUEST>"
            }),
        ];
        let record = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let trail = read_lines(record.as_bytes(), PromptTrailAgent::Agy, Bounds::DEFAULT).unwrap();
        assert_eq!(trail.count, 0);
        assert_eq!(trail.first, None);
        assert!(trail.recent.is_empty());
    }

    #[test]
    fn agy_checkpoint_headings_extract_active_context_and_task_overview() {
        let checkpoint = [
            "# Resuming from a compaction",
            "",
            "# User Requests",
            "1. Wire the relay",
            "",
            "<summary>",
            "1. **Task Overview**",
            "Wire the relay and verify its tests.",
            "2. **Progress**",
            "Updated the reader.",
            "3. **Key Findings**",
            "Timestamps use created_at.",
            "4. **Errors & Fixes**",
            "None.",
            "5. **Active Context**",
            "Running the targeted test suite on the relay module.",
            "6. **Next Steps**",
            "Commit the branch.",
            "7. **Commitments & Constraints**",
            "Keep names generic.",
            "</summary>",
            "",
            "# Conversation Logs",
            "Step 0: ...",
        ]
        .join("\n");
        let record = serde_json::json!({
            "step_index": 1,
            "source": "SYSTEM",
            "type": "CHECKPOINT",
            "created_at": "2026-03-04T09:21:00Z",
            "content": checkpoint,
        })
        .to_string();
        let trail = read_lines(record.as_bytes(), PromptTrailAgent::Agy, Bounds::DEFAULT).unwrap();
        assert_eq!(
            trail.summary,
            Some(TrailSummary {
                text: "Running the targeted test suite on the relay module.".into(),
                at: Some(1772616060),
                kind: TrailSummaryKind::Current,
            })
        );

        let overview_only = [
            "# Resuming from a compaction",
            "",
            "# User Requests",
            "1. Wire the relay",
            "",
            "<summary>",
            "1. **Task Overview**",
            "Wire the relay and verify its tests.",
            "2. **Progress**",
            "Updated the reader.",
            "</summary>",
        ]
        .join("\n");
        let record = serde_json::json!({
            "step_index": 2,
            "source": "SYSTEM",
            "type": "CHECKPOINT",
            "created_at": "2026-03-04T09:22:00Z",
            "content": overview_only,
        })
        .to_string();
        let trail = read_lines(record.as_bytes(), PromptTrailAgent::Agy, Bounds::DEFAULT).unwrap();
        assert_eq!(
            trail.summary,
            Some(TrailSummary {
                text: "Wire the relay and verify its tests.".into(),
                at: Some(1772616120),
                kind: TrailSummaryKind::Request,
            })
        );
    }

    #[test]
    fn agy_empty_or_null_newest_checkpoint_clears_earlier_summary() {
        for empty_content in [
            Value::Null,
            serde_json::json!(""),
            serde_json::json!("   \n  "),
        ] {
            let record = lines(&[
                serde_json::json!({
                    "step_index": 0,
                    "source": "SYSTEM",
                    "type": "CHECKPOINT",
                    "created_at": "2026-03-04T09:15:00Z",
                    "content": "## Current Work\nEarlier work."
                }),
                serde_json::json!({
                    "step_index": 1,
                    "source": "SYSTEM",
                    "type": "CHECKPOINT",
                    "created_at": "2026-03-04T09:16:00Z",
                    "content": empty_content
                }),
            ]);
            let trail =
                read_lines(record.as_bytes(), PromptTrailAgent::Agy, Bounds::DEFAULT).unwrap();
            assert!(trail.summary.is_none(), "content {empty_content}");
        }
    }

    #[test]
    fn agy_checkpoint_isolates_summary_block_and_ignores_surrounding_sections() {
        let fenced_and_quoted = [
            "# Resuming from a compaction",
            "",
            "# User Requests",
            "1. Inspect `<summary>` handling",
            "```rust",
            "unclosed fence before summary",
            "## Current Work",
            "synthetic-secret from user requests",
            "",
            "<summary>",
            "1. **Task Overview**",
            "Wire the relay.",
            "5. **Active Context**",
            "Isolated summary body.",
            "</summary>",
            "",
            "# Conversation Logs",
            "## Current Work",
            "synthetic-secret from conversation logs",
            "# Files Already Read",
            "## Goal",
            "synthetic-secret from files read",
            "# Code Map",
            "## Goal",
            "synthetic-secret from code map",
        ]
        .join("\n");
        let record = serde_json::json!({
            "step_index": 0,
            "source": "SYSTEM",
            "type": "CHECKPOINT",
            "created_at": "2026-03-04T09:21:00Z",
            "content": fenced_and_quoted,
        })
        .to_string();
        let trail = read_lines(record.as_bytes(), PromptTrailAgent::Agy, Bounds::DEFAULT).unwrap();
        assert_eq!(
            trail.summary,
            Some(TrailSummary {
                text: "Isolated summary body.".into(),
                at: Some(1772616060),
                kind: TrailSummaryKind::Current,
            })
        );

        let without_summary_tags = [
            "# User Requests",
            "## Current Work",
            "synthetic-secret",
            "# Conversation Logs",
            "## Current Work",
            "synthetic-secret",
            "# Files Already Read",
            "## Goal",
            "synthetic-secret",
            "# Code Map",
            "## Goal",
            "synthetic-secret",
        ]
        .join("\n");
        let record = serde_json::json!({
            "step_index": 1,
            "source": "SYSTEM",
            "type": "CHECKPOINT",
            "created_at": "2026-03-04T09:22:00Z",
            "content": without_summary_tags,
        })
        .to_string();
        let trail = read_lines(record.as_bytes(), PromptTrailAgent::Agy, Bounds::DEFAULT).unwrap();
        assert_eq!(trail.summary, None);
    }

    #[test]
    fn agy_checkpoint_aliases_do_not_apply_to_claude_or_pi() {
        let text = "## Task Overview\nTask request.\n## Active Context\nAgy only.\n## Goal\nOriginal goal.";
        let claude_record = serde_json::json!({
            "type": "user",
            "isCompactSummary": true,
            "timestamp": "2026-03-04T09:15:00Z",
            "message": { "role": "user", "content": text }
        })
        .to_string();
        let claude_trail = read_lines(
            claude_record.as_bytes(),
            PromptTrailAgent::Claude,
            Bounds::DEFAULT,
        )
        .unwrap();
        assert_eq!(
            claude_trail.summary,
            Some(TrailSummary {
                text: "Original goal.".into(),
                at: Some(1772615700),
                kind: TrailSummaryKind::Request,
            })
        );

        let pi_record = serde_json::json!({
            "type": "compaction",
            "timestamp": "2026-03-04T09:15:00Z",
            "summary": text
        })
        .to_string();
        let pi_trail =
            read_lines(pi_record.as_bytes(), PromptTrailAgent::Pi, Bounds::DEFAULT).unwrap();
        assert_eq!(
            pi_trail.summary,
            Some(TrailSummary {
                text: "Original goal.".into(),
                at: Some(1772615700),
                kind: TrailSummaryKind::Request,
            })
        );
    }

    #[test]
    fn agy_checkpoint_preserves_numbered_prose_steps_within_a_section() {
        let checkpoint = [
            "<summary>",
            "5. **Active Context**",
            "1. Run the build",
            "2. Run the tests",
            "6. **Next Steps**",
            "Commit the branch.",
            "</summary>",
        ]
        .join("\n");
        let record = serde_json::json!({
            "step_index": 0,
            "source": "SYSTEM",
            "type": "CHECKPOINT",
            "created_at": "2026-03-04T09:21:00Z",
            "content": checkpoint,
        })
        .to_string();
        let trail = read_lines(record.as_bytes(), PromptTrailAgent::Agy, Bounds::DEFAULT).unwrap();
        assert_eq!(
            trail.summary,
            Some(TrailSummary {
                text: "1. Run the build 2. Run the tests".into(),
                at: Some(1772616060),
                kind: TrailSummaryKind::Current,
            })
        );
    }
}

#[cfg(test)]
#[path = "prompt_trail/summary_tests.rs"]
mod summary_tests;

#[cfg(test)]
mod picture_tests;
