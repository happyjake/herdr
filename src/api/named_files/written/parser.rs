//! Typed projections of the write tools. Borrowed raw values let the
//! discriminator select a shape before any of its fields are decoded.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::api::schema::PromptTrailAgent;

const WAITING: usize = 256;

#[derive(Default)]
#[cfg_attr(test, derive(Debug))]
pub(super) struct Seen {
    records: HashMap<[u8; 32], usize>,
    record: usize,
}

impl Seen {
    pub(super) fn select(&mut self, record: usize) {
        self.record = record;
    }

    pub(super) fn forget(&mut self, record: usize) {
        self.records.retain(|_, source| *source != record);
    }

    fn insert(&mut self, id: &str) -> bool {
        match self.records.entry(Sha256::digest(id.as_bytes()).into()) {
            std::collections::hash_map::Entry::Occupied(_) => false,
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(self.record);
                true
            }
        }
    }

    #[cfg(all(test, unix))]
    pub(super) fn len(&self) -> usize {
        self.records.len()
    }
}

#[cfg_attr(test, derive(Debug))]
pub(super) struct Reader {
    agent: PromptTrailAgent,
    waiting: VecDeque<(String, PathBuf)>,
    cwd: Option<PathBuf>,
}

impl Reader {
    pub(super) fn new(agent: PromptTrailAgent) -> Self {
        Self {
            agent,
            waiting: VecDeque::new(),
            cwd: None,
        }
    }

    pub(super) fn line(
        &mut self,
        line: &[u8],
        home: Option<&Path>,
        seen: &mut Seen,
        mut write: impl FnMut(PathBuf, u64),
    ) {
        let Ok(line) = serde_json::from_slice::<RecordLine<'_>>(line) else {
            return;
        };
        match self.agent {
            PromptTrailAgent::Claude => self.claude(line, &mut write),
            PromptTrailAgent::Codex => codex(line, seen, &mut write),
            PromptTrailAgent::Pi => self.pi(line, home, &mut write),
            PromptTrailAgent::Agy => agy(line, &mut write),
        }
    }

    fn wait(&mut self, id: String, path: PathBuf) {
        while self.waiting.len() >= WAITING {
            self.waiting.pop_front();
        }
        self.waiting.push_back((id, path));
    }

    fn result(
        &mut self,
        id: &str,
        success: bool,
        at: Option<&str>,
        write: &mut impl FnMut(PathBuf, u64),
    ) {
        if let Some(index) = self.waiting.iter().position(|(waiting, _)| waiting == id) {
            if let Some((_, path)) = self.waiting.remove(index) {
                if let Some(ms) = at.filter(|_| success).and_then(millis) {
                    write(path, ms);
                }
            }
        }
    }

    fn claude(&mut self, line: RecordLine<'_>, write: &mut impl FnMut(PathBuf, u64)) {
        if !matches!(line.kind, "assistant" | "user") {
            return;
        }
        let Some(content) = line.message.and_then(parse::<Content>) else {
            return;
        };
        for block in content.content {
            if line.kind == "assistant" {
                let Some(call) = parse::<ClaudeCall>(block) else {
                    continue;
                };
                if call.kind != "tool_use" {
                    continue;
                }
                let path = match call.name {
                    "Write" | "Edit" | "MultiEdit" => {
                        parse::<ClaudeFile>(call.input).map(|input| input.file_path)
                    }
                    "NotebookEdit" => {
                        parse::<ClaudeNotebook>(call.input).map(|input| input.notebook_path)
                    }
                    _ => None,
                };
                if let Some(path) = path.filter(|path| path.is_absolute()) {
                    self.wait(call.id, path);
                }
            } else if let Some(result) = parse::<ClaudeResult>(block) {
                self.result(&result.tool_use_id, !result.is_error, line.timestamp, write);
            }
        }
    }

    fn pi(
        &mut self,
        line: RecordLine<'_>,
        home: Option<&Path>,
        write: &mut impl FnMut(PathBuf, u64),
    ) {
        if line.kind == "session" {
            self.cwd = line
                .cwd
                .and_then(parse::<PathBuf>)
                .filter(|cwd| cwd.is_absolute());
        }
        if line.kind != "message" {
            return;
        }
        let Some(message) = line.message else { return };
        match parse::<Role>(message).map(|tag| tag.role) {
            Some("assistant") => {
                let Some(content) = parse::<Content>(message) else {
                    return;
                };
                for block in content.content {
                    let Some(call) = parse::<PiCall>(block) else {
                        continue;
                    };
                    if call.kind != "toolCall" || !matches!(call.name, "write" | "edit") {
                        continue;
                    }
                    let Some(input) = parse::<PiInput>(call.arguments) else {
                        continue;
                    };
                    let path = input.path;
                    if path.as_os_str().is_empty() {
                        continue;
                    }
                    let resolved = if path.is_absolute() {
                        Some(path)
                    } else if let Ok(relative) = path.strip_prefix("~") {
                        home.map(|home| home.join(relative))
                    } else {
                        self.cwd.as_ref().map(|cwd| cwd.join(path))
                    };
                    if let Some(resolved) = resolved {
                        self.wait(call.id, resolved);
                    }
                }
            }
            Some("toolResult") => {
                if let Some(result) = parse::<PiResult>(message) {
                    self.result(
                        &result.tool_call_id,
                        !result.is_error,
                        line.timestamp,
                        write,
                    );
                }
            }
            _ => {}
        }
    }
}

fn codex(line: RecordLine<'_>, seen: &mut Seen, write: &mut impl FnMut(PathBuf, u64)) {
    if line.kind != "event_msg" {
        return;
    }
    let (Some(payload), Some(ms)) = (line.payload, line.timestamp.and_then(millis)) else {
        return;
    };
    let (id, changes) = match parse::<Kind>(payload).map(|tag| tag.kind) {
        Some("patch_apply_end") => {
            let Some(event) = parse::<CodexPatch>(payload).filter(|event| event.success) else {
                return;
            };
            (event.call_id, event.changes)
        }
        Some("item_completed") => {
            let Some(event) = parse::<CodexItem>(payload)
                .map(|event| event.item)
                .filter(|item| item.kind == "FileChange" && item.status == "completed")
            else {
                return;
            };
            (event.id, event.changes)
        }
        _ => return,
    };
    if !seen.insert(&id) {
        return;
    }
    for (path, entry) in changes {
        if !path.is_absolute() {
            continue;
        }
        let Some(kind) = parse::<Kind>(entry).map(|tag| tag.kind) else {
            continue;
        };
        if matches!(kind, "add" | "update" | "delete") {
            write(path, ms);
            if kind == "update" {
                if let Some(moved) = parse::<CodexMove>(entry)
                    .and_then(|entry| entry.move_path)
                    .filter(|path| path.is_absolute())
                {
                    write(moved, ms);
                }
            }
        }
    }
}

fn agy(line: RecordLine<'_>, write: &mut impl FnMut(PathBuf, u64)) {
    if line.kind != "PLANNER_RESPONSE" {
        return;
    }
    let Some(ms) = line.created_at.and_then(millis) else {
        return;
    };
    let Some(calls) = line.tool_calls.and_then(parse::<Vec<&RawValue>>) else {
        return;
    };
    for call in calls {
        let Some(call) = parse::<AgyCall>(call) else {
            continue;
        };
        let path = match call.name {
            "edit_file" | "write_file" => parse::<AgyPath>(call.args).map(|args| args.path),
            "replace_file_content" | "write_to_file" => {
                parse::<AgyTarget>(call.args).map(|args| args.target_file)
            }
            _ => None,
        };
        if let Some(path) = path.filter(|path| path.is_absolute()) {
            write(path, ms);
        }
    }
}

fn parse<'a, T: Deserialize<'a>>(value: &'a RawValue) -> Option<T> {
    serde_json::from_str(value.get()).ok()
}

pub(in crate::api::named_files) fn millis(text: &str) -> Option<u64> {
    (OffsetDateTime::parse(text, &Rfc3339)
        .ok()?
        .unix_timestamp_nanos()
        / 1_000_000)
        .try_into()
        .ok()
}

#[derive(Deserialize)]
struct RecordLine<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    timestamp: Option<&'a str>,
    created_at: Option<&'a str>,
    #[serde(borrow)]
    message: Option<&'a RawValue>,
    #[serde(borrow)]
    payload: Option<&'a RawValue>,
    #[serde(borrow)]
    cwd: Option<&'a RawValue>,
    #[serde(borrow)]
    tool_calls: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Kind<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
}

#[derive(Deserialize)]
struct Content<'a> {
    #[serde(borrow)]
    content: Vec<&'a RawValue>,
}

#[derive(Deserialize)]
struct ClaudeCall<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    name: &'a str,
    id: String,
    #[serde(borrow)]
    input: &'a RawValue,
}

#[derive(Deserialize)]
struct ClaudeFile {
    file_path: PathBuf,
}

#[derive(Deserialize)]
struct ClaudeNotebook {
    notebook_path: PathBuf,
}

#[derive(Deserialize)]
struct ClaudeResult {
    tool_use_id: String,
    #[serde(default)]
    is_error: bool,
}

#[derive(Deserialize)]
struct CodexPatch<'a> {
    call_id: String,
    success: bool,
    #[serde(borrow)]
    changes: HashMap<PathBuf, &'a RawValue>,
}

#[derive(Deserialize)]
struct CodexItem<'a> {
    #[serde(borrow)]
    item: CodexChange<'a>,
}

#[derive(Deserialize)]
struct CodexChange<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    id: String,
    status: &'a str,
    #[serde(borrow)]
    changes: HashMap<PathBuf, &'a RawValue>,
}

#[derive(Deserialize)]
struct CodexMove {
    move_path: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Role<'a> {
    role: &'a str,
}

#[derive(Deserialize)]
struct PiCall<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    name: &'a str,
    id: String,
    #[serde(borrow)]
    arguments: &'a RawValue,
}

#[derive(Deserialize)]
struct PiInput {
    path: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiResult {
    tool_call_id: String,
    is_error: bool,
}

#[derive(Deserialize)]
struct AgyCall<'a> {
    name: &'a str,
    #[serde(borrow)]
    args: &'a RawValue,
}

#[derive(Deserialize)]
struct AgyPath {
    #[serde(rename = "Path")]
    path: PathBuf,
}

#[derive(Deserialize)]
struct AgyTarget {
    #[serde(rename = "TargetFile")]
    target_file: PathBuf,
}
