use std::collections::{HashSet, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Seek};
use std::path::Path;

use super::schema::{PaneHistoryParams, ResponseResult, SuccessResponse};
use super::server::error_response_json;
use crate::persist::logbook::{self, Event};

pub(super) fn handle_history(id: String, params: &PaneHistoryParams, path: &Path) -> String {
    let limit = params.limit.unwrap_or(50);
    if limit > PaneHistoryParams::MAX_LIMIT {
        return error_response_json(
            id,
            "invalid_params",
            format!("limit must be at most {}", PaneHistoryParams::MAX_LIMIT),
        );
    }
    let events = match read_history(path, params, limit as usize) {
        Ok(events) => events,
        Err(error) => {
            tracing::warn!(%error, "could not read pane history");
            return error_response_json(id, "internal_error", "could not read pane history".into());
        }
    };
    serde_json::to_string(&SuccessResponse {
        id: id.clone(),
        result: ResponseResult::PaneHistory { events },
    })
    .unwrap_or_else(|error| error_response_json(id, "internal_error", error.to_string()))
}

fn read_history(
    path: &Path,
    params: &PaneHistoryParams,
    limit: usize,
) -> io::Result<Vec<serde_json::Value>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let Some(mut file) = logbook::open_for_read(path)? else {
        return Ok(Vec::new());
    };
    // Use the same file and length for both passes so later appends cannot
    // affect which events belong to the request.
    let length = file.metadata()?.len();
    let pane_id = params.pane_id.as_deref();
    let label = params.label.as_deref().map(str::to_lowercase);
    let session = params.agent_session.as_deref().map(str::to_lowercase);
    let matched = if label.is_some() || session.is_some() {
        let panes = matching_panes(
            BufReader::new((&mut file).take(length)),
            pane_id,
            label.as_deref(),
            session.as_deref(),
        )?;
        if panes.is_empty() {
            return Ok(Vec::new());
        }
        file.rewind()?;
        Some(panes)
    } else {
        None
    };

    let mut newest = VecDeque::with_capacity(limit);
    logbook::for_each_event_with_line(BufReader::new(file.take(length)), |event, line| {
        let pane = event_pane(&event);
        let selected = match &matched {
            Some(panes) => pane.is_some_and(|pane| panes.contains(pane)),
            None => pane_id.is_none_or(|id| pane == Some(id)),
        };
        if selected {
            if newest.len() == limit {
                newest.pop_front();
            }
            newest.push_back(line.to_vec());
        }
    })?;
    newest
        .into_iter()
        .map(|line| serde_json::from_slice(&line).map_err(io::Error::from))
        .collect()
}

fn matching_panes(
    reader: impl BufRead,
    pane_id: Option<&str>,
    label: Option<&str>,
    session: Option<&str>,
) -> io::Result<HashSet<String>> {
    let mut by_label = HashSet::new();
    let mut by_session = HashSet::new();
    logbook::for_each_event_with_line(reader, |event, _| {
        let Some(pane) = event_pane(&event) else {
            return;
        };
        if pane_id.is_some_and(|id| id != pane) {
            return;
        }
        let (worn_label, session_value) = match &event {
            Event::LabelWorn { label, key, .. } => (label.as_deref(), Some(key.value.as_str())),
            Event::SessionReported { key, .. } | Event::TerminalRestored { key, .. } => {
                (None, Some(key.value.as_str()))
            }
            Event::PaneClosed { session, .. } => (None, session.as_ref().map(|s| s.id.as_str())),
            _ => return,
        };
        if contains(worn_label, label) {
            by_label.insert(pane.to_owned());
        }
        if contains(session_value, session) {
            by_session.insert(pane.to_owned());
        }
    })?;
    if label.is_none() {
        return Ok(by_session);
    }
    if session.is_some() {
        by_label.retain(|pane| by_session.contains(pane));
    }
    Ok(by_label)
}

fn event_pane(event: &Event) -> Option<&str> {
    match event {
        Event::LabelWorn { pane, .. }
        | Event::SessionReported { pane, .. }
        | Event::TerminalRestored { pane, .. }
        | Event::TerminalSeen { pane, .. }
        | Event::PaneMoved { pane, .. }
        | Event::PaneClosed { pane, .. }
        | Event::WouldClose { pane, .. }
        | Event::DebriefSent { pane, .. }
        | Event::DebriefProgress { pane, .. }
        | Event::DebriefOutcome { pane, .. } => Some(pane),
        Event::Parent { .. } => None,
    }
}

fn contains(value: Option<&str>, needle: Option<&str>) -> bool {
    value
        .zip(needle)
        .is_some_and(|(value, needle)| value.to_lowercase().contains(needle))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::{json, Value};

    use super::*;

    struct Logbook(PathBuf);

    impl Logbook {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(crate::terminal::TerminalId::alloc().as_str());
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> PathBuf {
            self.0.join("logbook.jsonl")
        }

        fn request(&self, params: PaneHistoryParams) -> Value {
            serde_json::from_str(&handle_history("history".into(), &params, &self.path())).unwrap()
        }
    }

    impl Drop for Logbook {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn pane_history_selects_panes_by_historical_labels_and_sessions() {
        let logbook = Logbook::new();
        let contents = r#"{"type":"session_reported","pane":"p1","terminal":"t1","key":{"agent":"claude","kind":"id","value":"work-a"},"cwd":"/project","at":0}
{"type":"label_worn","pane":"p1","key":{"agent":"claude","kind":"id","value":"work-a"},"label":"Build One","source":"person","at":1}
{"type":"label_worn","pane":"p2","key":{"agent":"claude","kind":"id","value":"work-b"},"label":"Build Two","source":"person","at":2}
{"type":"parent","child":{"agent":"claude","kind":"id","value":"work-b"},"parent":{"agent":"claude","kind":"id","value":"work-a"}}
{"type":"label_worn","pane":"p1","key":{"agent":"claude","kind":"id","value":"other"},"label":"Renamed","source":"editor","at":4}
{"type":"pane_closed","pane":"p3","session":{"agent":"claude","id":"resume-a"},"at":5}
{"type":"pane_closed","pane":"p1","session":null,"at":6}
{"type":"pane_closed","pane":"p4","at":"invalid"}
{"type":"would_close","pane":"p4","by":"api","reason":"idle","age_secs":60,"session":{"agent":"claude","id":"resume-a"},"at":8}
{"type":"terminal_restored","pane":"p5","terminal":"t5","key":{"agent":"claude","kind":"id","value":"restore-only"},"at":9}
{"type":"terminal_seen","pane":"p5","terminal":"t5","at":10}
{"type":"pane_closed","pane":"p5","at":11"#;
        std::fs::write(logbook.path(), contents).unwrap();
        let raw = |indices: &[usize]| -> Value {
            Value::Array(
                indices
                    .iter()
                    .map(|&i| serde_json::from_str(contents.lines().nth(i).unwrap()).unwrap())
                    .collect(),
            )
        };
        let cases = [
            (json!({}), raw(&[0, 1, 2, 3, 4, 5, 6, 8, 9, 10])),
            (json!({"pane_id": "p1"}), raw(&[0, 1, 4, 6])),
            (json!({"label": "bUiLd"}), raw(&[0, 1, 2, 4, 6])),
            (json!({"agent_session": "WoRK-A"}), raw(&[0, 1, 4, 6])),
            (json!({"agent_session": "WORK-B"}), raw(&[2])),
            (json!({"agent_session": "RESUME-A"}), raw(&[5])),
            (json!({"agent_session": "RESTORE-ONLY"}), raw(&[9, 10])),
            (
                json!({"label": "renamed", "agent_session": "work-a"}),
                raw(&[0, 1, 4, 6]),
            ),
            (
                json!({"pane_id": "p2", "label": "build", "agent_session": "work-a"}),
                raw(&[]),
            ),
            (
                json!({"pane_id": "p1", "label": "build", "agent_session": "work-a", "limit": 2}),
                raw(&[4, 6]),
            ),
            (json!({"label": "build", "limit": 3}), raw(&[2, 4, 6])),
            (json!({"limit": 0}), raw(&[])),
        ];
        for (params, events) in cases {
            assert_eq!(
                logbook.request(serde_json::from_value(params.clone()).unwrap()),
                json!({"id": "history", "result": {"type": "pane_history", "events": events}}),
                "{params}"
            );
        }
    }

    #[test]
    fn pane_history_defaults_to_the_newest_fifty_in_file_order() {
        let logbook = Logbook::new();
        let contents = (0..52)
            .rev()
            .map(|at| json!({"type": "pane_closed", "pane": "p1", "at": at}).to_string())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(logbook.path(), contents).unwrap();
        let response = logbook.request(PaneHistoryParams::default());
        let events = response["result"]["events"].as_array().unwrap();
        assert_eq!(events.len(), 50);
        assert_eq!(events[0]["at"], 49);
        assert_eq!(events[49]["at"], 0);
    }

    #[test]
    fn pane_history_missing_logbook_is_empty_and_oversize_limits_are_rejected() {
        let logbook = Logbook::new();
        assert_eq!(
            logbook.request(PaneHistoryParams::default()),
            json!({"id": "history", "result": {"type": "pane_history", "events": []}})
        );
        assert_eq!(
            logbook.request(PaneHistoryParams {
                limit: Some(501),
                ..Default::default()
            })["error"]["code"],
            "invalid_params"
        );
    }
}
