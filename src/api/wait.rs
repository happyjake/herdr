use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use regex::Regex;

use crate::api::schema::{
    ErrorBody, ErrorResponse, EventData, EventEnvelope, EventKind, EventMatch, EventsWaitParams,
    Method, Request, ResponseResult, Subscription, SubscriptionEventData,
    SubscriptionEventEnvelope, SuccessResponse,
};
use crate::api::server::{
    dispatch_to_app_with_caller_timeout, dispatch_to_app_with_timeout, should_stop_connection,
    ApiTransport, APP_RESPONSE_TIMEOUT, CONNECTION_POLL_INTERVAL,
};
use crate::api::subscriptions::ActiveSubscription;
use crate::api::subscriptions::{match_output, output_match_read_source};
use crate::api::{ApiRequestSender, EventHub};

const AGENT_PROMPT_EFFECT_TIMEOUT_MS: u64 = 5_000;

/// Text snapshots have no row identity. Scrolling a window full of identical
/// lines can leave its text unchanged. Clipping a soft-wrapped line at the top
/// of the window can make its visible tail appear as a distinct line.
struct OutputBaseline {
    lines: Vec<String>,
}

impl OutputBaseline {
    fn new(text: &str) -> Self {
        Self {
            lines: text.lines().map(str::to_owned).collect(),
        }
    }

    fn new_lines<'a>(&mut self, text: &'a str) -> Vec<&'a str> {
        let current: Vec<_> = text.lines().collect();
        let prefix = self
            .lines
            .iter()
            .map(String::as_str)
            .zip(current.iter().copied())
            .take_while(|(old, new)| old == new)
            .count();
        let suffix = self.lines[prefix..]
            .iter()
            .rev()
            .map(String::as_str)
            .zip(current[prefix..].iter().rev().copied())
            .take_while(|(old, new)| old == new)
            .count();
        let old_end = self.lines.len() - suffix;
        let middle = &current[prefix..current.len() - suffix];
        let old = &self.lines[prefix..old_end];
        let overlap = if prefix == 0 && suffix == 0 {
            longest_suffix_prefix_overlap(old, middle)
        } else {
            0
        };
        let candidates = if overlap > 0 {
            middle[overlap..].to_vec()
        } else {
            middle
                .iter()
                .zip(align_output_lines(old, middle))
                .filter_map(|(&line, old)| old.is_none().then_some(line))
                .collect()
        };
        self.lines.splice(
            prefix..old_end,
            middle.iter().map(|line| (*line).to_owned()),
        );
        candidates
    }
}

/// The KMP prefix table lets a partial match resume at its longest matching
/// border. After scanning the old lines, the match ends at their last row.
fn longest_suffix_prefix_overlap(old: &[String], current: &[&str]) -> usize {
    if old.is_empty() || current.is_empty() {
        return 0;
    }
    let advance = |mut matched: usize, line: &str, prefixes: &[usize]| {
        while current.get(matched) != Some(&line) {
            if matched == 0 {
                return 0;
            }
            matched = prefixes[matched - 1];
        }
        matched + 1
    };
    let mut prefixes = vec![0; current.len()];
    for i in 1..current.len() {
        prefixes[i] = advance(prefixes[i - 1], current[i], &prefixes);
    }
    old.iter()
        .fold(0, |matched, line| advance(matched, line, &prefixes))
}

/// For each current line, return the index of its aligned baseline line.
fn align_output_lines(old: &[String], current: &[&str]) -> Vec<Option<usize>> {
    const MAX_LCS_CELLS: usize = 250_000;
    let mut aligned = vec![None; current.len()];
    if old.is_empty() || current.is_empty() {
        return aligned;
    }
    if old.len().saturating_mul(current.len()) > MAX_LCS_CELLS {
        // For large changes, consume one old occurrence per equal line. This
        // conservatively treats reordered lines as existing output in linear time.
        let mut positions = std::collections::HashMap::<&str, Vec<usize>>::new();
        for (i, line) in old.iter().enumerate().rev() {
            positions.entry(line.as_str()).or_default().push(i);
        }
        for (aligned, line) in aligned.iter_mut().zip(current) {
            *aligned = positions.get_mut(line).and_then(Vec::pop);
        }
        return aligned;
    }

    // lengths[i, j] is the longest common subsequence of the two suffixes.
    let stride = current.len() + 1;
    let mut lengths = vec![0u32; (old.len() + 1) * stride];
    for i in (0..old.len()).rev() {
        for j in (0..current.len()).rev() {
            let cell = i * stride + j;
            lengths[cell] = if old[i] == current[j] {
                1 + lengths[cell + stride + 1]
            } else {
                lengths[cell + stride].max(lengths[cell + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < old.len() && j < current.len() {
        let cell = i * stride + j;
        if old[i] == current[j] {
            aligned[j] = Some(i);
            i += 1;
            j += 1;
        } else if lengths[cell + stride] >= lengths[cell + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    aligned
}

pub(super) fn wait_for_output<T: ApiTransport>(
    request_id: String,
    params: crate::api::schema::PaneWaitForOutputParams,
    transport: &mut T,
    api_tx: &ApiRequestSender,
    running: &Arc<AtomicBool>,
) -> std::io::Result<Option<String>> {
    crate::logging::api_wait_started(&request_id, &params.pane_id, params.timeout_ms);
    let deadline = params
        .timeout_ms
        .map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms));

    let regex = match &params.r#match {
        crate::api::schema::OutputMatch::Regex { value } => match Regex::new(value) {
            Ok(regex) => Some(regex),
            Err(err) => {
                return Ok(Some(
                    serde_json::to_string(&ErrorResponse {
                        id: request_id,
                        error: ErrorBody {
                            code: "invalid_regex".into(),
                            message: err.to_string(),
                        },
                    })
                    .unwrap(),
                ));
            }
        },
        crate::api::schema::OutputMatch::Substring { .. } => None,
    };

    let mut baseline: Option<OutputBaseline> = None;
    loop {
        // Pumping a WebSocket can dispatch queued pane input. Take the first
        // new-only snapshot before allowing that input to change the pane.
        let stop = if params.new_only && baseline.is_none() {
            !running.load(std::sync::atomic::Ordering::Relaxed)
        } else {
            should_stop_connection(transport, running)?
        };
        if stop {
            break;
        }

        let read_request = Request {
            id: format!("{request_id}:read"),
            method: Method::PaneRead(crate::api::schema::PaneReadParams {
                pane_id: params.pane_id.clone(),
                source: output_match_read_source(&params.source),
                lines: params.lines,
                format: crate::api::schema::ReadFormat::Text,
                named_files: false,
                named_commits: false,
                named_folders: false,
                prompt_pictures: false,
                named_files_capture: None,
                strip_ansi: params.strip_ansi,
                intent: crate::api::schema::ReadIntent::Passive,
                span: None,
                offset_from_bottom: None,
                continuity: false,
                continue_from: None,
            }),
        };
        let response =
            dispatch_to_app_with_timeout(read_request, api_tx, Some(APP_RESPONSE_TIMEOUT));
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&response) else {
            return Ok(Some(response));
        };
        if value.get("error").is_some() {
            let mut value = value;
            value["id"] = serde_json::Value::String(request_id.clone());
            return Ok(Some(serde_json::to_string(&value).unwrap()));
        }

        let read_value = value["result"]["read"].clone();
        let Ok(read) = serde_json::from_value::<crate::api::schema::PaneReadResult>(read_value)
        else {
            return Ok(Some(
                serde_json::to_string(&ErrorResponse {
                    id: request_id,
                    error: ErrorBody {
                        code: "internal_error".into(),
                        message: "failed to decode pane read result".into(),
                    },
                })
                .unwrap(),
            ));
        };

        let matched_line = if !params.new_only {
            match_output(read.text.lines(), &params.r#match, regex.as_ref())
        } else if let Some(previous) = &mut baseline {
            match_output(
                previous.new_lines(&read.text).into_iter(),
                &params.r#match,
                regex.as_ref(),
            )
        } else {
            baseline = Some(OutputBaseline::new(&read.text));
            if should_stop_connection(transport, running)? {
                break;
            }
            None
        };
        if matched_line.is_some() {
            let revision = read.revision;
            crate::logging::api_wait_completed(&request_id, &params.pane_id, "matched");
            return Ok(Some(
                serde_json::to_string(&SuccessResponse {
                    id: request_id,
                    result: ResponseResult::OutputMatched {
                        pane_id: read.pane_id.clone(),
                        revision,
                        matched_line,
                        read,
                    },
                })
                .unwrap(),
            ));
        }

        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            crate::logging::api_wait_timed_out(&request_id, &params.pane_id);
            return Ok(Some(
                serde_json::to_string(&ErrorResponse {
                    id: request_id,
                    error: ErrorBody {
                        code: "timeout".into(),
                        message: "timed out waiting for output match".into(),
                    },
                })
                .unwrap(),
            ));
        }

        std::thread::sleep(CONNECTION_POLL_INTERVAL);
    }
    crate::logging::api_wait_completed(&request_id, &params.pane_id, "client_disconnected");
    Ok(None)
}

pub(super) fn wait_for_agent<T: ApiTransport>(
    request_id: String,
    params: crate::api::schema::AgentWaitParams,
    transport: &mut T,
    api_tx: &ApiRequestSender,
    event_hub: &EventHub,
    running: &Arc<AtomicBool>,
) -> std::io::Result<Option<String>> {
    let last_event_sequence = event_hub.current_sequence();
    let initial = match agent_get(&request_id, &params.target, api_tx) {
        Ok(agent) => agent,
        Err(response) => {
            return serde_json::to_string(&response)
                .map(Some)
                .map_err(std::io::Error::other);
        }
    };
    let until = agent_wait_statuses(params.until);
    if agent_wait_matches(&initial, &until, None) {
        return agent_wait_success(request_id, initial).map(Some);
    }

    match wait_for_resolved_agent(
        request_id.clone(),
        ResolvedAgentWait {
            target: params.target,
            until,
            timeout_ms: params.timeout_ms,
            initial,
            last_event_sequence,
            after_state_change_seq: None,
            accept_transient_status: true,
            timeout_kind: AgentWaitTimeoutKind::Status,
        },
        transport,
        api_tx,
        event_hub,
        running,
    )? {
        Some(AgentWaitOutcome::Matched(agent)) => agent_wait_success(request_id, *agent).map(Some),
        Some(AgentWaitOutcome::Response(response)) => Ok(Some(response)),
        None => Ok(None),
    }
}

pub(super) fn prompt_agent<T: ApiTransport>(
    request_id: String,
    mut params: crate::api::schema::AgentPromptParams,
    transport: &mut T,
    api_tx: &ApiRequestSender,
    event_hub: &EventHub,
    running: &Arc<AtomicBool>,
) -> std::io::Result<Option<String>> {
    let Some(wait) = params.wait.clone() else {
        return Ok(Some(dispatch_to_app_with_timeout(
            Request {
                id: request_id,
                method: Method::AgentPrompt(params),
            },
            api_tx,
            None,
        )));
    };

    let wait_started = std::time::Instant::now();
    let has_identity_expectations = params.expect_terminal.is_some()
        || params.expect_agent.is_some()
        || params.expect_session.is_some();
    let before_prompt = match agent_get_for_prompt(
        &request_id,
        &params.target,
        api_tx,
        wait.timeout_ms,
        wait_started,
    ) {
        Ok(agent) => Some(agent),
        Err(response) if has_identity_expectations && response.error.code == "agent_not_found" => {
            None
        }
        Err(response) => {
            return serde_json::to_string(&response)
                .map(Some)
                .map_err(std::io::Error::other);
        }
    };
    let prompt_started_working = before_prompt
        .as_ref()
        .is_some_and(|agent| agent.agent_status == crate::api::schema::AgentStatus::Working);
    let target = params.target.clone();
    if let Some(prompt_wait) = params.wait.as_mut() {
        prompt_wait.submission_deadline = wait
            .timeout_ms
            .map(|timeout_ms| wait_started + std::time::Duration::from_millis(timeout_ms));
    }
    let last_event_sequence = event_hub.current_sequence();
    let prompt_request = Request {
        id: request_id.clone(),
        method: Method::AgentPrompt(params),
    };
    #[cfg(windows)]
    let prompt_response = dispatch_to_app_with_caller_timeout(
        prompt_request,
        api_tx,
        remaining_timeout_ms(wait.timeout_ms, wait_started).map(std::time::Duration::from_millis),
    );
    #[cfg(not(windows))]
    let prompt_response = dispatch_to_app_with_timeout(prompt_request, api_tx, None);
    let Ok(prompted) = agent_from_response(&request_id, &prompt_response) else {
        return Ok(Some(prompt_response));
    };
    if let Some(before_prompt) = before_prompt.as_ref() {
        if !agent_wait_identity_matches(
            &prompted,
            &before_prompt.terminal_id,
            before_prompt.name.as_deref().filter(|name| *name == target),
            before_prompt.agent.as_deref(),
        ) {
            return agent_wait_not_running(request_id).map(Some);
        }
    }

    let prompt_activity_observed = prompt_started_working
        || matches!(
            prompted.agent_status,
            crate::api::schema::AgentStatus::Working | crate::api::schema::AgentStatus::Blocked
        );
    let prompt_state_change_seq = prompted.state_change_seq;
    let until = agent_wait_statuses(wait.until);
    let mut initial = prompted;

    if !prompt_activity_observed {
        let remaining_timeout_ms = remaining_timeout_ms(wait.timeout_ms, wait_started);
        let (effect_timeout_ms, timeout_kind) = match remaining_timeout_ms {
            Some(timeout_ms) if timeout_ms <= AGENT_PROMPT_EFFECT_TIMEOUT_MS => {
                (timeout_ms, AgentWaitTimeoutKind::Status)
            }
            _ => (
                AGENT_PROMPT_EFFECT_TIMEOUT_MS,
                AgentWaitTimeoutKind::PromptStalled {
                    timeout_ms: AGENT_PROMPT_EFFECT_TIMEOUT_MS,
                },
            ),
        };
        let Some(outcome) = wait_for_resolved_agent(
            request_id.clone(),
            ResolvedAgentWait {
                target: target.clone(),
                until: prompt_activity_statuses(),
                timeout_ms: Some(effect_timeout_ms),
                initial,
                last_event_sequence,
                after_state_change_seq: Some(prompt_state_change_seq),
                accept_transient_status: true,
                timeout_kind,
            },
            transport,
            api_tx,
            event_hub,
            running,
        )?
        else {
            return Ok(None);
        };
        initial = match outcome {
            AgentWaitOutcome::Matched(agent) => *agent,
            AgentWaitOutcome::Response(response) => return Ok(Some(response)),
        };
    }
    if agent_wait_matches(&initial, &until, None) {
        return agent_prompt_success(request_id, initial).map(Some);
    }

    let Some(outcome) = wait_for_resolved_agent(
        request_id.clone(),
        ResolvedAgentWait {
            target,
            until,
            timeout_ms: remaining_timeout_ms(wait.timeout_ms, wait_started),
            initial,
            // Replay from before submission so terminal lifecycle events consumed by
            // the activity gate still terminate this settled-state wait.
            last_event_sequence,
            after_state_change_seq: None,
            accept_transient_status: false,
            timeout_kind: AgentWaitTimeoutKind::Status,
        },
        transport,
        api_tx,
        event_hub,
        running,
    )?
    else {
        return Ok(None);
    };
    let agent = match outcome {
        AgentWaitOutcome::Matched(agent) => *agent,
        AgentWaitOutcome::Response(response) => return Ok(Some(response)),
    };
    agent_prompt_success(request_id, agent).map(Some)
}

fn remaining_timeout_ms(total_ms: Option<u64>, started: std::time::Instant) -> Option<u64> {
    total_ms.map(|total_ms| {
        let elapsed_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        total_ms.saturating_sub(elapsed_ms)
    })
}

fn agent_prompt_success(
    request_id: String,
    agent: crate::api::schema::AgentInfo,
) -> std::io::Result<String> {
    serde_json::to_string(&SuccessResponse {
        id: request_id,
        result: ResponseResult::AgentPrompted { agent },
    })
    .map_err(std::io::Error::other)
}

struct ResolvedAgentWait {
    target: String,
    until: Vec<crate::api::schema::AgentStatus>,
    timeout_ms: Option<u64>,
    initial: crate::api::schema::AgentInfo,
    last_event_sequence: u64,
    after_state_change_seq: Option<u64>,
    accept_transient_status: bool,
    timeout_kind: AgentWaitTimeoutKind,
}

#[derive(Clone, Copy)]
enum AgentWaitTimeoutKind {
    Status,
    PromptStalled { timeout_ms: u64 },
}

enum AgentWaitOutcome {
    Matched(Box<crate::api::schema::AgentInfo>),
    Response(String),
}

fn wait_for_resolved_agent<T: ApiTransport>(
    request_id: String,
    wait: ResolvedAgentWait,
    transport: &mut T,
    api_tx: &ApiRequestSender,
    event_hub: &EventHub,
    running: &Arc<AtomicBool>,
) -> std::io::Result<Option<AgentWaitOutcome>> {
    let deadline = wait
        .timeout_ms
        .map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms));
    let expected_terminal_id = wait.initial.terminal_id.clone();
    let expected_name = wait
        .initial
        .name
        .as_ref()
        .filter(|name| name.as_str() == wait.target)
        .cloned();
    let expected_agent = wait.initial.agent.clone();
    let pane_id = wait.initial.pane_id.clone();
    let mut last_event_sequence = wait.last_event_sequence;

    loop {
        if should_stop_connection(transport, running)? {
            return Ok(None);
        }

        let mut should_probe = false;
        let mut matched_event_status = None;
        for (sequence, event) in event_hub.events_after(last_event_sequence) {
            last_event_sequence = sequence;
            match event.data {
                EventData::PaneAgentDetected {
                    pane_id: event_pane,
                    agent,
                    released,
                    final_status,
                    ..
                } if event_pane == pane_id => {
                    if released {
                        if let Some(status) = final_status
                            .filter(|status| wait.until.contains(status))
                            .or(matched_event_status)
                        {
                            let mut matched = wait.initial.clone();
                            matched.agent_status = status;
                            return Ok(Some(AgentWaitOutcome::Matched(Box::new(matched))));
                        }
                        return agent_wait_not_running(request_id)
                            .map(AgentWaitOutcome::Response)
                            .map(Some);
                    }
                    if agent.is_some() && expected_agent.is_some() && agent != expected_agent {
                        return agent_wait_not_running(request_id)
                            .map(AgentWaitOutcome::Response)
                            .map(Some);
                    }
                    should_probe = true;
                }
                EventData::PaneAgentStatusChanged {
                    pane_id: event_pane,
                    agent_status,
                    ..
                } if event_pane == pane_id => {
                    if wait.accept_transient_status && wait.until.contains(&agent_status) {
                        matched_event_status = Some(agent_status);
                    }
                    should_probe = true;
                }
                EventData::PaneUpdated { pane } if pane.pane_id == pane_id => should_probe = true,
                EventData::PaneMoved {
                    previous_pane_id, ..
                } if previous_pane_id == pane_id => {
                    return agent_wait_not_running(request_id)
                        .map(AgentWaitOutcome::Response)
                        .map(Some);
                }
                EventData::PaneClosed {
                    pane_id: event_pane,
                    ..
                }
                | EventData::PaneExited {
                    pane_id: event_pane,
                    ..
                } if event_pane == pane_id => {
                    return agent_wait_not_running(request_id)
                        .map(AgentWaitOutcome::Response)
                        .map(Some);
                }
                _ => {}
            }
        }

        if should_probe {
            let current = match agent_get(&request_id, &wait.target, api_tx) {
                Ok(agent) => agent,
                Err(response) => {
                    return agent_wait_probe_error(response)
                        .map(AgentWaitOutcome::Response)
                        .map(Some);
                }
            };
            if !agent_wait_identity_matches(
                &current,
                &expected_terminal_id,
                expected_name.as_deref(),
                expected_agent.as_deref(),
            ) {
                return agent_wait_not_running(request_id)
                    .map(AgentWaitOutcome::Response)
                    .map(Some);
            }
            if let Some(status) = matched_event_status {
                let mut matched = current;
                matched.agent_status = status;
                return Ok(Some(AgentWaitOutcome::Matched(Box::new(matched))));
            }
            if agent_wait_matches(&current, &wait.until, wait.after_state_change_seq) {
                return Ok(Some(AgentWaitOutcome::Matched(Box::new(current))));
            }
        }

        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            let current = match agent_get(&request_id, &wait.target, api_tx) {
                Ok(agent) => agent,
                Err(response) => {
                    return agent_wait_probe_error(response)
                        .map(AgentWaitOutcome::Response)
                        .map(Some);
                }
            };
            if !agent_wait_identity_matches(
                &current,
                &expected_terminal_id,
                expected_name.as_deref(),
                expected_agent.as_deref(),
            ) {
                return agent_wait_not_running(request_id)
                    .map(AgentWaitOutcome::Response)
                    .map(Some);
            }
            if agent_wait_matches(&current, &wait.until, wait.after_state_change_seq) {
                return Ok(Some(AgentWaitOutcome::Matched(Box::new(current))));
            }
            return agent_wait_timeout(request_id, wait.timeout_kind, &current)
                .map(AgentWaitOutcome::Response)
                .map(Some);
        }
        std::thread::sleep(CONNECTION_POLL_INTERVAL);
    }
}

fn prompt_activity_statuses() -> Vec<crate::api::schema::AgentStatus> {
    vec![
        crate::api::schema::AgentStatus::Working,
        crate::api::schema::AgentStatus::Blocked,
    ]
}

fn agent_wait_statuses(
    until: Vec<crate::api::schema::AgentStatus>,
) -> Vec<crate::api::schema::AgentStatus> {
    if until.is_empty() {
        vec![
            crate::api::schema::AgentStatus::Idle,
            crate::api::schema::AgentStatus::Done,
            crate::api::schema::AgentStatus::Blocked,
        ]
    } else {
        until
    }
}

fn agent_wait_identity_matches(
    agent: &crate::api::schema::AgentInfo,
    expected_terminal_id: &str,
    expected_name: Option<&str>,
    expected_agent: Option<&str>,
) -> bool {
    agent.terminal_id == expected_terminal_id
        && expected_name.is_none_or(|name| agent.name.as_deref() == Some(name))
        && match (expected_agent, agent.agent.as_deref()) {
            (Some(expected), Some(current)) => expected == current,
            (Some(_), None) => agent.name.is_some(),
            (None, _) => true,
        }
}

fn agent_wait_matches(
    agent: &crate::api::schema::AgentInfo,
    until: &[crate::api::schema::AgentStatus],
    after_state_change_seq: Option<u64>,
) -> bool {
    until.contains(&agent.agent_status)
        && after_state_change_seq.is_none_or(|baseline| agent.state_change_seq > baseline)
}

fn agent_get(
    request_id: &str,
    target: &str,
    api_tx: &ApiRequestSender,
) -> Result<crate::api::schema::AgentInfo, ErrorResponse> {
    let response = dispatch_to_app_with_timeout(
        Request {
            id: format!("{request_id}:agent"),
            method: Method::AgentGet(crate::api::schema::AgentTarget {
                target: target.to_string(),
            }),
        },
        api_tx,
        Some(APP_RESPONSE_TIMEOUT),
    );
    agent_from_response(request_id, &response)
}

fn agent_get_for_prompt(
    request_id: &str,
    target: &str,
    api_tx: &ApiRequestSender,
    total_timeout_ms: Option<u64>,
    started: std::time::Instant,
) -> Result<crate::api::schema::AgentInfo, ErrorResponse> {
    let request = Request {
        id: format!("{request_id}:agent"),
        method: Method::AgentGet(crate::api::schema::AgentTarget {
            target: target.to_string(),
        }),
    };
    let remaining_ms = remaining_timeout_ms(total_timeout_ms, started);
    let response = match remaining_ms {
        Some(timeout_ms) if timeout_ms <= APP_RESPONSE_TIMEOUT.as_millis() as u64 => {
            dispatch_to_app_with_caller_timeout(
                request,
                api_tx,
                Some(std::time::Duration::from_millis(timeout_ms)),
            )
        }
        _ => dispatch_to_app_with_timeout(request, api_tx, Some(APP_RESPONSE_TIMEOUT)),
    };
    agent_from_response(request_id, &response)
}

fn agent_from_response(
    request_id: &str,
    response: &str,
) -> Result<crate::api::schema::AgentInfo, ErrorResponse> {
    let value: serde_json::Value = serde_json::from_str(response).map_err(|_| ErrorResponse {
        id: request_id.into(),
        error: ErrorBody {
            code: "internal_error".into(),
            message: "failed to decode agent response".into(),
        },
    })?;
    if value.get("error").is_some() {
        let error = serde_json::from_value(value["error"].clone()).map_err(|_| ErrorResponse {
            id: request_id.into(),
            error: ErrorBody {
                code: "internal_error".into(),
                message: "failed to decode agent error".into(),
            },
        })?;
        return Err(ErrorResponse {
            id: request_id.into(),
            error,
        });
    }
    serde_json::from_value(value["result"]["agent"].clone()).map_err(|_| ErrorResponse {
        id: request_id.into(),
        error: ErrorBody {
            code: "internal_error".into(),
            message: "failed to decode agent result".into(),
        },
    })
}

fn agent_wait_success(
    request_id: String,
    agent: crate::api::schema::AgentInfo,
) -> std::io::Result<String> {
    serde_json::to_string(&SuccessResponse {
        id: request_id,
        result: ResponseResult::AgentInfo { agent },
    })
    .map_err(std::io::Error::other)
}

fn agent_wait_timeout(
    request_id: String,
    kind: AgentWaitTimeoutKind,
    current: &crate::api::schema::AgentInfo,
) -> std::io::Result<String> {
    let (code, message) = match kind {
        AgentWaitTimeoutKind::Status => {
            ("timeout", "timed out waiting for agent status".to_string())
        }
        AgentWaitTimeoutKind::PromptStalled { timeout_ms } => {
            let status = format!("{:?}", current.agent_status).to_ascii_lowercase();
            (
                "agent_prompt_stalled",
                format!(
                    "agent prompt produced no observed working or blocked state within {timeout_ms} ms; current status is {status}"
                ),
            )
        }
    };
    serde_json::to_string(&ErrorResponse {
        id: request_id,
        error: ErrorBody {
            code: code.into(),
            message,
        },
    })
    .map_err(std::io::Error::other)
}

fn agent_wait_not_running(request_id: String) -> std::io::Result<String> {
    serde_json::to_string(&ErrorResponse {
        id: request_id,
        error: ErrorBody {
            code: "agent_not_running".into(),
            message: "agent is no longer running in the target pane".into(),
        },
    })
    .map_err(std::io::Error::other)
}

fn agent_wait_probe_error(response: ErrorResponse) -> std::io::Result<String> {
    if response.error.code == "agent_not_found" {
        return agent_wait_not_running(response.id);
    }
    serde_json::to_string(&response).map_err(std::io::Error::other)
}

pub(super) fn wait_for_event<T: ApiTransport>(
    request_id: String,
    params: EventsWaitParams,
    transport: &mut T,
    api_tx: &ApiRequestSender,
    event_hub: &EventHub,
    running: &Arc<AtomicBool>,
) -> std::io::Result<Option<String>> {
    let deadline = params
        .timeout_ms
        .map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms));

    let subscription = match event_match_subscription(&request_id, params.match_event) {
        Ok(subscription) => subscription,
        Err(response) => return Ok(Some(serde_json::to_string(&response).unwrap())),
    };
    let mut active = match ActiveSubscription::new(
        subscription,
        &request_id,
        0,
        api_tx,
        event_hub,
        event_hub.current_sequence(),
    ) {
        Ok(active) => active,
        Err(response) => return Ok(Some(serde_json::to_string(&response).unwrap())),
    };

    loop {
        if should_stop_connection(transport, running)? {
            return Ok(None);
        }

        match active.poll_for_wait(api_tx, event_hub) {
            Ok(Some(event)) => return Ok(Some(wait_matched_response(&request_id, event))),
            Ok(None) => {}
            Err(mut response) if response.error.code == "pane_not_found" => {
                response.id = request_id;
                return serde_json::to_string(&response)
                    .map(Some)
                    .map_err(std::io::Error::other);
            }
            Err(_) => {}
        }

        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Ok(Some(
                serde_json::to_string(&ErrorResponse {
                    id: request_id,
                    error: ErrorBody {
                        code: "timeout".into(),
                        message: "timed out waiting for event match".into(),
                    },
                })
                .unwrap(),
            ));
        }

        std::thread::sleep(CONNECTION_POLL_INTERVAL);
    }
}

fn event_match_subscription(
    request_id: &str,
    match_event: EventMatch,
) -> Result<Subscription, ErrorResponse> {
    match match_event {
        EventMatch::PaneAgentStatusChanged {
            pane_id,
            agent_status,
        } => Ok(Subscription::PaneAgentStatusChanged {
            pane_id,
            agent_status: Some(agent_status),
        }),
        _ => Err(ErrorResponse {
            id: request_id.into(),
            error: ErrorBody {
                code: "unsupported_event_wait_match".into(),
                message: "events.wait currently supports pane agent status matches".into(),
            },
        }),
    }
}

fn wait_matched_response(request_id: &str, event: serde_json::Value) -> String {
    let Ok(event) = serde_json::from_value::<SubscriptionEventEnvelope>(event) else {
        return serde_json::to_string(&ErrorResponse {
            id: request_id.into(),
            error: ErrorBody {
                code: "internal_error".into(),
                message: "failed to decode matched event".into(),
            },
        })
        .unwrap();
    };

    let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
        return serde_json::to_string(&ErrorResponse {
            id: request_id.into(),
            error: ErrorBody {
                code: "unsupported_event_wait_match".into(),
                message: "events.wait currently supports pane agent status matches".into(),
            },
        })
        .unwrap();
    };

    serde_json::to_string(&SuccessResponse {
        id: request_id.into(),
        result: ResponseResult::WaitMatched {
            event: EventEnvelope {
                event: EventKind::PaneAgentStatusChanged,
                data: EventData::PaneAgentStatusChanged {
                    privacy: data.privacy,
                    password_requests: data.password_requests,
                    pane_id: data.pane_id,
                    workspace_id: data.workspace_id,
                    agent_status: data.agent_status,
                    completion_seq: data.completion_seq,
                    agent_status_changed_at: data.agent_status_changed_at,
                    agent: data.agent,
                    title: data.title,
                    display_agent: data.display_agent,
                    state_labels: data.state_labels,
                    label: data.label,
                    label_source: data.label_source,
                    label_at: data.label_at,
                    name_kept_through: data.name_kept_through,
                    pinned: data.pinned,
                    flag: data.flag,
                },
            },
        },
    })
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_output_returns_only_unaligned_lines() {
        for (initial, current, expected) in [
            ("", "", vec![]),
            ("", "new\n", vec!["new"]),
            ("old\n", "", vec![]),
            ("old\r\n\r\n", "old\n\n", vec![]),
            ("old\n", "old\n\n", vec![""]),
            ("MARKER\n$ ", "MARKER\n$ sleep 60", vec!["$ sleep 60"]),
            ("NOT READY\nstatus", "READY\nstatus", vec!["READY"]),
            (
                "0123456789MARKER\nbusy",
                "MARKER\nbusy\nnext",
                vec!["MARKER", "next"],
            ),
            ("0123456789MARKER\nbusy", "MARKER\nbusy", vec!["MARKER"]),
            ("MARKER\nok\ntick", "tick\nMARKER\nok", vec!["MARKER", "ok"]),
            ("Q\nA\nB\nA\nB\nA", "A\nB\nA\nC", vec!["C"]),
            ("MARKER\nbusy", "MARKER\nbusy\nMARKER", vec!["MARKER"]),
            ("A\nB", "A\nB\nC", vec!["C"]),
            ("A\nB\nC", "B\nC", vec![]),
            ("A\nB\nC", "B\nC\nD", vec!["D"]),
            ("A\nB", "X\nY", vec!["X", "Y"]),
            ("A\nB\nA\nB", "A\nB\nA\nB\nA", vec!["A"]),
            ("A\nB\nA\nB", "A\nB\nC", vec!["C"]),
            ("A\nA", "A\nA\nA", vec!["A"]),
            ("A\nA\nA", "A\nA\nA", vec![]),
        ] {
            let mut baseline = OutputBaseline::new(initial);
            let tail = baseline.new_lines(current);
            assert_eq!(tail, expected, "{initial:?} -> {current:?}");
        }
    }

    #[test]
    fn wait_output_preserves_unchanged_lines_between_interior_edits() {
        let mut baseline = OutputBaseline::new("header\n0%\nMARKER\nok\n50%\nfooter");
        assert_eq!(
            baseline.new_lines("header\n50%\nMARKER\nok\n100%\nfooter"),
            ["50%", "100%"]
        );
    }

    #[test]
    fn wait_output_matches_a_marker_that_disappeared_and_returned() {
        let mut baseline = OutputBaseline::new("MARKER");
        let marker = crate::api::schema::OutputMatch::Substring {
            value: "MARKER".into(),
        };
        assert_eq!(
            match_output(baseline.new_lines("busy").into_iter(), &marker, None),
            None
        );
        assert_eq!(baseline.new_lines("MARKER"), ["MARKER"]);
    }

    #[test]
    fn wait_output_bounds_alignment_on_large_scrolled_snapshots() {
        let common: Vec<_> = (0..1000).map(|n| format!("row {n}")).collect();
        let common = common.join("\n");
        let mut baseline = OutputBaseline::new(&format!("longMARKER\n{common}"));
        assert_eq!(
            baseline.new_lines(&format!("MARKER\n{common}\nnew")),
            ["MARKER", "new"]
        );
    }

    #[test]
    fn wait_output_detects_a_repeated_line_after_a_large_window_scrolls() {
        let mut rows: Vec<_> = (0..501).map(|n| format!("R{n}")).collect();
        let mut baseline = OutputBaseline::new(&rows.join("\n"));
        rows.rotate_left(1);
        assert_eq!(baseline.new_lines(&rows.join("\n")), ["R0"]);
    }

    #[test]
    fn matched_wait_preserves_password_requests() {
        let requests = serde_json::json!([{
            "id": "pr_fixture",
            "asks": "other",
            "checked": false,
            "requester": {"program": "fixture", "system": false},
            "prompt": "Fixture",
            "asked_at": 1,
            "ends_at": 601,
        }]);
        let event = serde_json::json!({
            "event": "pane.agent_status_changed",
            "data": {
                "pane_id": "pane_1",
                "workspace_id": "workspace_1",
                "agent_status": "idle",
                "password_requests": requests,
            },
        });
        let reply: serde_json::Value =
            serde_json::from_str(&wait_matched_response("wait", event)).unwrap();
        assert_eq!(
            reply["result"]["event"]["data"]["password_requests"],
            requests
        );
    }

    #[test]
    fn matched_wait_preserves_completion_seq() {
        for completion_seq in [serde_json::Value::Null, serde_json::json!(42)] {
            let event = serde_json::json!({
                "event": "pane.agent_status_changed",
                "data": {
                    "pane_id": "pane_1",
                    "workspace_id": "workspace_1",
                    "agent_status": "idle",
                    "completion_seq": completion_seq,
                },
            });
            let response: serde_json::Value =
                serde_json::from_str(&wait_matched_response("wait", event)).unwrap();
            assert_eq!(
                response["result"]["event"]["data"].get("completion_seq"),
                Some(&completion_seq)
            );
        }
    }

    /// A matched wait hands on every kept field the event carried, the
    /// label's provenance included: a client that waits instead of
    /// subscribing must not learn less about the pane.
    #[test]
    fn a_matched_wait_carries_the_labels_provenance_through() {
        let matched = serde_json::json!({
            "event": "pane.agent_status_changed",
            "data": {
                "pane_id": "wG4:p1",
                "workspace_id": "wG4",
                "agent_status": "working",
                "label": "beacon relay",
                "label_source": "editor",
                "label_at": 1_700_000_000u64,
                "pinned": true,
            },
        });

        let response: serde_json::Value =
            serde_json::from_str(&wait_matched_response("req_wait", matched)).unwrap();

        let data = &response["result"]["event"]["data"];
        assert_eq!(data["label"], "beacon relay");
        assert_eq!(data["label_source"], "editor");
        assert_eq!(data["label_at"], 1_700_000_000u64);
        assert_eq!(data["pinned"], true);
    }

    #[test]
    fn agent_wait_probe_only_translates_agent_disappearance() {
        let disappeared = agent_wait_probe_error(ErrorResponse {
            id: "wait".into(),
            error: ErrorBody {
                code: "agent_not_found".into(),
                message: "missing".into(),
            },
        })
        .unwrap();
        let disappeared: ErrorResponse = serde_json::from_str(&disappeared).unwrap();
        assert_eq!(disappeared.id, "wait");
        assert_eq!(disappeared.error.code, "agent_not_running");

        let unavailable = agent_wait_probe_error(ErrorResponse {
            id: "wait".into(),
            error: ErrorBody {
                code: "server_unavailable".into(),
                message: "timed out waiting for app response".into(),
            },
        })
        .unwrap();
        let unavailable: ErrorResponse = serde_json::from_str(&unavailable).unwrap();
        assert_eq!(unavailable.id, "wait");
        assert_eq!(unavailable.error.code, "server_unavailable");
    }
}
