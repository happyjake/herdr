use std::collections::{HashMap, VecDeque};
use std::{io, path::Path};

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

#[derive(Default)]
struct Matches {
    label: bool,
    session: bool,
    newest: VecDeque<(usize, Vec<u8>)>,
}

fn read_history(
    path: &Path,
    params: &PaneHistoryParams,
    limit: usize,
) -> io::Result<Vec<serde_json::Value>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let label = params.label.as_deref().map(str::to_lowercase);
    let session = params.agent_session.as_deref().map(str::to_lowercase);
    let historical_selectors = label.is_some() || session.is_some();
    let mut groups = HashMap::<Option<String>, Matches>::new();
    logbook::for_each_event_with_line(path, |index, event, line| {
        let (pane, worn_label, session_value) = match event {
            Event::LabelWorn {
                pane, label, key, ..
            } => (Some(pane), label, Some(key.value)),
            Event::SessionReported { pane, key, .. } => (Some(pane), None, Some(key.value)),
            Event::PaneClosed { pane, session, .. } => (Some(pane), None, session.map(|s| s.id)),
            Event::WouldClose { pane, .. }
            | Event::DebriefSent { pane, .. }
            | Event::DebriefProgress { pane, .. }
            | Event::DebriefOutcome { pane, .. } => (Some(pane), None, None),
            Event::Parent { .. } => (None, None, None),
        };
        if params
            .pane_id
            .as_deref()
            .is_some_and(|id| Some(id) != pane.as_deref())
            || (historical_selectors && pane.is_none())
        {
            return;
        }

        // A later event can qualify a pane's earlier events. Keep the newest
        // N per pane until historical selectors are resolved, or one tail
        // for the whole result when the pane membership is already known.
        let matches = groups
            .entry(pane.filter(|_| historical_selectors))
            .or_default();
        matches.label |= contains(worn_label.as_deref(), label.as_deref());
        matches.session |= contains(session_value.as_deref(), session.as_deref());
        if matches.newest.len() == limit {
            matches.newest.pop_front();
        }
        matches.newest.push_back((index, line.to_vec()));
    })?;

    let mut events: Vec<_> = groups
        .into_values()
        .filter(|matches| {
            (label.is_none() || matches.label) && (session.is_none() || matches.session)
        })
        .flat_map(|matches| matches.newest)
        .collect();
    events.sort_unstable_by_key(|(index, _)| *index);
    let skip = events.len().saturating_sub(limit);
    events
        .into_iter()
        .skip(skip)
        .map(|(_, line)| serde_json::from_slice(&line).map_err(io::Error::from))
        .collect()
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
{"type":"pane_closed","pane":"p5","at":9"#;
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
            (json!({}), raw(&[0, 1, 2, 3, 4, 5, 6, 8])),
            (json!({"pane_id": "p1"}), raw(&[0, 1, 4, 6])),
            (json!({"label": "bUiLd"}), raw(&[0, 1, 2, 4, 6])),
            (json!({"agent_session": "WoRK-A"}), raw(&[0, 1, 4, 6])),
            (json!({"agent_session": "WORK-B"}), raw(&[2])),
            (json!({"agent_session": "RESUME-A"}), raw(&[5])),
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
