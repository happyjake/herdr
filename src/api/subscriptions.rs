use regex::Regex;

use crate::api::event_hub::EventHistoryError;
use crate::api::schema::{
    ErrorBody, ErrorResponse, EventKind, Method, PaneAgentStatusChangedEvent,
    PaneOutputMatchedEvent, PaneScrollChangedEvent, PaneScrollInfo, Request, Subscription,
    SubscriptionEventData, SubscriptionEventEnvelope, SubscriptionEventKind,
};
use crate::api::server::{dispatch_to_app_with_timeout, APP_RESPONSE_TIMEOUT};
use crate::api::{ApiRequestSender, EventHub};

pub(super) fn output_match_read_source(
    source: &crate::api::schema::ReadSource,
) -> crate::api::schema::ReadSource {
    match source {
        crate::api::schema::ReadSource::Recent => crate::api::schema::ReadSource::RecentUnwrapped,
        other => *other,
    }
}

pub(super) fn match_output<'a>(
    mut lines: impl Iterator<Item = &'a str>,
    matcher: &crate::api::schema::OutputMatch,
    regex: Option<&Regex>,
) -> Option<String> {
    match matcher {
        crate::api::schema::OutputMatch::Substring { value } => lines
            .find(|line| line.contains(value))
            .map(|line| line.to_string()),
        crate::api::schema::OutputMatch::Regex { .. } => regex.and_then(|re| {
            lines
                .find(|line| re.is_match(line))
                .map(|line| line.to_string())
        }),
    }
}

pub(super) struct ActiveOutputMatchedSubscription {
    pane_id: String,
    source: crate::api::schema::ReadSource,
    lines: Option<u32>,
    matcher: crate::api::schema::OutputMatch,
    regex: Option<Regex>,
    strip_ansi: bool,
    currently_matching: bool,
    request_prefix: String,
}

pub(super) struct ActiveAgentStatusChangedSubscription {
    pane_id: String,
    status_filter: Option<crate::api::schema::AgentStatus>,
    last_status: Option<crate::api::schema::AgentStatus>,
    last_presentation: Option<PanePresentationSnapshot>,
    last_sequence: u64,
    /// The ring position sampled before the seeding probe read the pane.
    /// Entries at or below it landed before that read, so what they say about
    /// the kept presentation fields is older than what the subscription
    /// already knows. The sample is taken before the read rather than after it
    /// so that this stays true: an entry published while the probe was being
    /// answered is newer than the state it returned, and speaks for itself.
    probe_sequence: u64,
    initial_event: Option<PaneAgentStatusChangedEvent>,
    request_prefix: String,
}

pub(super) struct ActiveScrollChangedSubscription {
    pane_id: String,
    last_scroll: Option<PaneScrollInfo>,
    request_prefix: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PanePresentationSnapshot {
    title: Option<String>,
    display_agent: Option<String>,
    state_labels: std::collections::HashMap<String, String>,
    label: Option<String>,
    label_source: Option<crate::api::schema::LabelSource>,
    label_at: Option<u64>,
    name_kept_through: Option<String>,
    pinned: bool,
    flag: Option<crate::api::schema::PaneFlag>,
    password_requests: Vec<crate::password_request::PasswordRequestInfo>,
}

impl PanePresentationSnapshot {
    fn from(pane: &crate::api::schema::PaneInfo) -> Self {
        Self {
            title: pane.title.clone(),
            display_agent: pane.display_agent.clone(),
            state_labels: pane.state_labels.clone(),
            label: pane.label.clone(),
            label_source: pane.label_source,
            label_at: pane.label_at,
            name_kept_through: pane.name_kept_through.clone(),
            pinned: pane.pinned,
            flag: pane.flag.clone(),
            password_requests: pane.password_requests.clone(),
        }
    }

    fn from_event(
        title: &Option<String>,
        display_agent: &Option<String>,
        state_labels: &std::collections::HashMap<String, String>,
        kept: &KeptPresentation,
    ) -> Self {
        Self {
            title: title.clone(),
            display_agent: display_agent.clone(),
            state_labels: state_labels.clone(),
            label: kept.label.clone(),
            label_source: kept.label_source,
            label_at: kept.label_at,
            name_kept_through: kept.name_kept_through.clone(),
            pinned: kept.pinned,
            flag: kept.flag.clone(),
            password_requests: kept.password_requests.clone(),
        }
    }
}

/// The fields a pane keeps rather than derives, carried together through a
/// replay so a guard cannot put one of them back and let another through.
#[derive(Debug, Clone, PartialEq, Eq)]
struct KeptPresentation {
    label: Option<String>,
    label_source: Option<crate::api::schema::LabelSource>,
    label_at: Option<u64>,
    name_kept_through: Option<String>,
    pinned: bool,
    flag: Option<crate::api::schema::PaneFlag>,
    password_requests: Vec<crate::password_request::PasswordRequestInfo>,
}

pub(super) struct ActiveEventSubscription {
    event_kind: crate::api::schema::EventKind,
    last_sequence: u64,
}

pub(super) enum ActiveSubscription {
    Event(ActiveEventSubscription),
    OutputMatched(ActiveOutputMatchedSubscription),
    AgentStatusChanged(Box<ActiveAgentStatusChangedSubscription>),
    ScrollChanged(ActiveScrollChangedSubscription),
}

impl ActiveSubscription {
    pub(super) fn new(
        subscription: Subscription,
        request_id: &str,
        index: usize,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
        event_start_sequence: u64,
    ) -> Result<Self, ErrorResponse> {
        let event_subscription = |event_kind| {
            Self::Event(ActiveEventSubscription {
                event_kind,
                last_sequence: event_start_sequence,
            })
        };

        match subscription {
            Subscription::WorkspaceCreated {} => {
                Ok(event_subscription(EventKind::WorkspaceCreated))
            }
            Subscription::WorkspaceUpdated {} => {
                Ok(event_subscription(EventKind::WorkspaceUpdated))
            }
            Subscription::WorkspaceMetadataUpdated {} => {
                Ok(event_subscription(EventKind::WorkspaceMetadataUpdated))
            }
            Subscription::WorkspaceRenamed {} => {
                Ok(event_subscription(EventKind::WorkspaceRenamed))
            }
            Subscription::WorkspaceMoved {} => Ok(event_subscription(EventKind::WorkspaceMoved)),
            Subscription::WorkspaceReordered {} => {
                Ok(event_subscription(EventKind::WorkspaceReordered))
            }
            Subscription::WorkspaceClosed {} => Ok(event_subscription(EventKind::WorkspaceClosed)),
            Subscription::WorkspaceFocused {} => {
                Ok(event_subscription(EventKind::WorkspaceFocused))
            }
            Subscription::WorktreeCreated {} => Ok(event_subscription(EventKind::WorktreeCreated)),
            Subscription::WorktreeOpened {} => Ok(event_subscription(EventKind::WorktreeOpened)),
            Subscription::WorktreeRemoved {} => Ok(event_subscription(EventKind::WorktreeRemoved)),
            Subscription::TabCreated {} => Ok(event_subscription(EventKind::TabCreated)),
            Subscription::TabClosed {} => Ok(event_subscription(EventKind::TabClosed)),
            Subscription::TabFocused {} => Ok(event_subscription(EventKind::TabFocused)),
            Subscription::TabRenamed {} => Ok(event_subscription(EventKind::TabRenamed)),
            Subscription::TabMoved {} => Ok(event_subscription(EventKind::TabMoved)),
            Subscription::PaneCreated {} => Ok(event_subscription(EventKind::PaneCreated)),
            Subscription::PaneClosed {} => Ok(event_subscription(EventKind::PaneClosed)),
            Subscription::PaneUpdated {} => Ok(event_subscription(EventKind::PaneUpdated)),
            Subscription::PaneFocused {} => Ok(event_subscription(EventKind::PaneFocused)),
            Subscription::PaneMoved {} => Ok(event_subscription(EventKind::PaneMoved)),
            Subscription::PaneExited {} => Ok(event_subscription(EventKind::PaneExited)),
            Subscription::PaneAgentDetected {} => {
                Ok(event_subscription(EventKind::PaneAgentDetected))
            }
            Subscription::LayoutUpdated {} => Ok(event_subscription(EventKind::LayoutUpdated)),
            Subscription::PaneOutputMatched {
                pane_id,
                source,
                lines,
                r#match,
                strip_ansi,
            } => {
                let regex = match &r#match {
                    crate::api::schema::OutputMatch::Regex { value } => match Regex::new(value) {
                        Ok(regex) => Some(regex),
                        Err(err) => {
                            return Err(ErrorResponse {
                                id: request_id.to_string(),
                                error: ErrorBody {
                                    code: "invalid_regex".into(),
                                    message: err.to_string(),
                                },
                            });
                        }
                    },
                    crate::api::schema::OutputMatch::Substring { .. } => None,
                };

                let probe = pane_read(
                    format!("{request_id}:sub:{index}:probe"),
                    &pane_id,
                    source,
                    lines,
                    strip_ansi,
                    api_tx,
                );
                probe?;

                Ok(Self::OutputMatched(ActiveOutputMatchedSubscription {
                    pane_id,
                    source,
                    lines,
                    matcher: r#match,
                    regex,
                    strip_ansi,
                    currently_matching: false,
                    request_prefix: format!("{request_id}:sub:{index}"),
                }))
            }
            Subscription::PaneAgentStatusChanged {
                pane_id,
                agent_status,
            } => {
                // Sample the ring before the probe reads the pane, never after.
                // Entries at or below this sample were published before the
                // read, so the state the probe returns already accounts for
                // them. An entry published from here on may carry a kept field
                // the probe never saw, and the only safe reading of it is its
                // own: repeating truth the probe already had costs a subscriber
                // one redundant delivery, while substituting the probe's copy
                // over a newer one hides a change that nothing later repeats.
                let last_sequence = event_hub.current_sequence();
                let probe_sequence = last_sequence;
                let probe = pane_get(format!("{request_id}:sub:{index}:probe"), &pane_id, api_tx)?;
                let last_status = probe.agent_status;
                let last_presentation = PanePresentationSnapshot::from(&probe);
                let initial_event = agent_status
                    .is_some_and(|wanted| wanted == probe.agent_status)
                    .then_some(PaneAgentStatusChangedEvent {
                        privacy: crate::api::schema::EventPrivacy {
                            private: probe.private,
                            private_instance: probe.private_instance,
                        },
                        pane_id: probe.pane_id.clone(),
                        workspace_id: probe.workspace_id,
                        agent_status: probe.agent_status,
                        completion_seq: probe.completion_seq,
                        agent_status_changed_at: probe.agent_status_changed_at,
                        agent: probe.agent,
                        title: probe.title,
                        display_agent: probe.display_agent,
                        state_labels: probe.state_labels,
                        label: probe.label,
                        label_source: probe.label_source,
                        label_at: probe.label_at,
                        name_kept_through: probe.name_kept_through.clone(),
                        pinned: probe.pinned,
                        flag: probe.flag.clone(),
                        password_requests: probe.password_requests.clone(),
                    });

                Ok(Self::AgentStatusChanged(Box::new(
                    ActiveAgentStatusChangedSubscription {
                        pane_id: probe.pane_id,
                        status_filter: agent_status,
                        last_status: Some(last_status),
                        last_presentation: Some(last_presentation),
                        last_sequence,
                        probe_sequence,
                        initial_event,
                        request_prefix: format!("{request_id}:sub:{index}"),
                    },
                )))
            }
            Subscription::PaneScrollChanged { pane_id } => {
                let probe = pane_get(format!("{request_id}:sub:{index}:probe"), &pane_id, api_tx)?;

                Ok(Self::ScrollChanged(ActiveScrollChangedSubscription {
                    pane_id: probe.pane_id,
                    last_scroll: probe.scroll,
                    request_prefix: format!("{request_id}:sub:{index}"),
                }))
            }
        }
    }

    pub(super) fn poll(
        &mut self,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
    ) -> Option<serde_json::Value> {
        match self {
            Self::Event(subscription) => subscription.poll(event_hub),
            Self::OutputMatched(subscription) => {
                serde_json::to_value(subscription.poll(api_tx)?).ok()
            }
            Self::AgentStatusChanged(subscription) => {
                serde_json::to_value(subscription.poll(api_tx, event_hub)?).ok()
            }
            Self::ScrollChanged(subscription) => {
                serde_json::to_value(subscription.poll(api_tx)?).ok()
            }
        }
    }

    pub(super) fn poll_for_wait(
        &mut self,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
    ) -> Result<Option<serde_json::Value>, ErrorResponse> {
        match self {
            Self::AgentStatusChanged(subscription) => Ok(subscription
                .poll_result(api_tx, event_hub)?
                .and_then(|event| serde_json::to_value(event).ok())),
            _ => Ok(self.poll(api_tx, event_hub)),
        }
    }

    pub(super) fn poll_batch(
        &mut self,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
    ) -> Result<Vec<serde_json::Value>, ErrorBody> {
        match self {
            Self::Event(subscription) => {
                let events = subscription_events_after(event_hub, subscription.last_sequence)?;
                let mut matching = Vec::new();
                for (sequence, event) in events {
                    subscription.last_sequence = sequence;
                    if event.event == subscription.event_kind {
                        matching.push(serde_json::to_value(event).map_err(event_encoding_error)?);
                    }
                }
                Ok(matching)
            }
            Self::AgentStatusChanged(subscription) => {
                let events = subscription_events_after(event_hub, subscription.last_sequence)?;
                let mut matching = Vec::new();
                for (sequence, event) in events {
                    subscription.last_sequence = sequence;
                    if let Some(event) = subscription.event_from_history(sequence, event) {
                        matching.push(serde_json::to_value(event).map_err(event_encoding_error)?);
                    }
                }
                if matching.is_empty() {
                    if let Some(event) =
                        subscription.poll_snapshot(api_tx, event_hub).ok().flatten()
                    {
                        matching.push(serde_json::to_value(event).map_err(event_encoding_error)?);
                    }
                }
                Ok(matching)
            }
            // These subscriptions sample current state, not retained event history.
            // Keep their existing cadence even when a lifecycle batch was nonempty.
            Self::OutputMatched(_) | Self::ScrollChanged(_) => {
                Ok(self.poll(api_tx, event_hub).into_iter().collect())
            }
        }
    }
}

fn subscription_events_after(
    event_hub: &EventHub,
    sequence: u64,
) -> Result<Vec<(u64, crate::api::schema::EventEnvelope)>, ErrorBody> {
    event_hub.events_after_checked(sequence).map_err(|error| match error {
        EventHistoryError::Lost => ErrorBody {
            code: "events_lost".into(),
            message: "event subscription fell behind retained history; resubscribe and resync with session.snapshot".into(),
        },
        EventHistoryError::Unavailable => ErrorBody {
            code: "server_unavailable".into(),
            message: "event history is unavailable".into(),
        },
    })
}

fn event_encoding_error(error: serde_json::Error) -> ErrorBody {
    ErrorBody {
        code: "internal_error".into(),
        message: format!("failed to encode subscription event: {error}"),
    }
}

impl ActiveEventSubscription {
    fn poll(&mut self, event_hub: &EventHub) -> Option<serde_json::Value> {
        for (sequence, event) in event_hub.events_after(self.last_sequence) {
            self.last_sequence = sequence;
            if event.event == self.event_kind {
                return serde_json::to_value(event).ok();
            }
        }
        None
    }
}

impl ActiveOutputMatchedSubscription {
    fn poll(&mut self, api_tx: &ApiRequestSender) -> Option<SubscriptionEventEnvelope> {
        let read = pane_read(
            format!("{}:read", self.request_prefix),
            &self.pane_id,
            output_match_read_source(&self.source),
            self.lines,
            self.strip_ansi,
            api_tx,
        )
        .ok()?;

        let matched_line = match_output(read.text.lines(), &self.matcher, self.regex.as_ref());
        match matched_line {
            Some(matched_line) => {
                if self.currently_matching {
                    return None;
                }
                self.currently_matching = true;
                Some(SubscriptionEventEnvelope {
                    event: SubscriptionEventKind::PaneOutputMatched,
                    data: SubscriptionEventData::PaneOutputMatched(PaneOutputMatchedEvent {
                        privacy: read.privacy.clone(),
                        pane_id: read.pane_id.clone(),
                        matched_line,
                        read,
                    }),
                })
            }
            None => {
                self.currently_matching = false;
                None
            }
        }
    }
}

impl ActiveAgentStatusChangedSubscription {
    fn poll(
        &mut self,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
    ) -> Option<SubscriptionEventEnvelope> {
        self.poll_result(api_tx, event_hub).ok().flatten()
    }

    fn poll_result(
        &mut self,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
    ) -> Result<Option<SubscriptionEventEnvelope>, ErrorResponse> {
        for (sequence, event) in event_hub.events_after(self.last_sequence) {
            self.last_sequence = sequence;
            if let Some(event) = self.event_from_history(sequence, event) {
                return Ok(Some(event));
            }
        }

        self.poll_snapshot(api_tx, event_hub)
    }

    fn event_from_history(
        &mut self,
        sequence: u64,
        event: crate::api::schema::EventEnvelope,
    ) -> Option<SubscriptionEventEnvelope> {
        if event.event != EventKind::PaneAgentStatusChanged {
            return None;
        }
        let crate::api::schema::EventData::PaneAgentStatusChanged {
            privacy,
            pane_id,
            workspace_id,
            agent_status,
            completion_seq,
            agent_status_changed_at,
            agent,
            title,
            display_agent,
            state_labels,
            label,
            label_source,
            label_at,
            name_kept_through,
            pinned,
            flag,
            password_requests,
        } = event.data
        else {
            return None;
        };
        if pane_id != self.pane_id {
            return None;
        }
        // A setup-window entry landed before the seeding probe read the
        // pane, so what it says about the kept fields is older than what is
        // already known. Report the known label and pin and leave them
        // standing; the entry still speaks for every other field it
        // carries.
        let replayed = self
            .last_presentation
            .as_ref()
            .filter(|_| sequence <= self.probe_sequence);
        let kept = match replayed {
            Some(known) => KeptPresentation {
                label: known.label.clone(),
                label_source: known.label_source,
                label_at: known.label_at,
                name_kept_through: known.name_kept_through.clone(),
                pinned: known.pinned,
                flag: known.flag.clone(),
                password_requests: known.password_requests.clone(),
            },
            None => KeptPresentation {
                label,
                label_source,
                label_at,
                name_kept_through,
                pinned,
                flag,
                password_requests,
            },
        };
        self.last_status = Some(agent_status);
        self.last_presentation = Some(PanePresentationSnapshot::from_event(
            &title,
            &display_agent,
            &state_labels,
            &kept,
        ));
        self.initial_event = None;
        if self
            .status_filter
            .is_some_and(|wanted| wanted != agent_status)
        {
            return None;
        }

        Some(SubscriptionEventEnvelope {
            event: SubscriptionEventKind::PaneAgentStatusChanged,
            data: SubscriptionEventData::PaneAgentStatusChanged(PaneAgentStatusChangedEvent {
                privacy,
                pane_id,
                workspace_id,
                agent_status,
                completion_seq,
                // The date belongs to the entry's own status, not to the
                // kept fields, so a setup-window entry still speaks for it.
                agent_status_changed_at,
                agent,
                title,
                display_agent,
                state_labels,
                label: kept.label,
                label_source: kept.label_source,
                label_at: kept.label_at,
                name_kept_through: kept.name_kept_through.clone(),
                pinned: kept.pinned,
                flag: kept.flag.clone(),
                password_requests: kept.password_requests,
            }),
        })
    }

    fn poll_snapshot(
        &mut self,
        api_tx: &ApiRequestSender,
        event_hub: &EventHub,
    ) -> Result<Option<SubscriptionEventEnvelope>, ErrorResponse> {
        if event_hub.current_sequence() != self.last_sequence {
            return Ok(None);
        } else if let Some(event) = self.initial_event.take() {
            return Ok(Some(SubscriptionEventEnvelope {
                event: SubscriptionEventKind::PaneAgentStatusChanged,
                data: SubscriptionEventData::PaneAgentStatusChanged(event),
            }));
        }

        let before_snapshot_sequence = self.last_sequence;
        let pane = pane_get(
            format!("{}:pane", self.request_prefix),
            &self.pane_id,
            api_tx,
        );
        let after_snapshot_sequence = event_hub.current_sequence();
        if after_snapshot_sequence != before_snapshot_sequence {
            return Ok(None);
        }
        let pane = pane?;

        let event = self.event_from_snapshot(pane);
        if event.is_some() {
            self.last_sequence = after_snapshot_sequence;
        }
        Ok(event)
    }

    fn event_from_snapshot(
        &mut self,
        pane: crate::api::schema::PaneInfo,
    ) -> Option<SubscriptionEventEnvelope> {
        let current_status = pane.agent_status;
        let current_presentation = PanePresentationSnapshot::from(&pane);
        let previous_status = self.last_status.replace(current_status);
        let previous_presentation = self.last_presentation.replace(current_presentation.clone());
        let presentation_changed = previous_presentation
            .as_ref()
            .is_some_and(|previous| previous != &current_presentation);
        let status_changed = previous_status.is_some_and(|previous| previous != current_status);
        if !(status_changed || presentation_changed) {
            return None;
        }
        if self
            .status_filter
            .is_some_and(|wanted| wanted != current_status)
        {
            return None;
        }

        Some(SubscriptionEventEnvelope {
            event: SubscriptionEventKind::PaneAgentStatusChanged,
            data: SubscriptionEventData::PaneAgentStatusChanged(PaneAgentStatusChangedEvent {
                privacy: crate::api::schema::EventPrivacy {
                    private: pane.private,
                    private_instance: pane.private_instance,
                },
                pane_id: pane.pane_id,
                workspace_id: pane.workspace_id,
                agent_status: current_status,
                completion_seq: pane.completion_seq,
                agent_status_changed_at: pane.agent_status_changed_at,
                agent: pane.agent,
                title: pane.title,
                display_agent: pane.display_agent,
                state_labels: pane.state_labels,
                label: pane.label,
                label_source: pane.label_source,
                label_at: pane.label_at,
                name_kept_through: pane.name_kept_through.clone(),
                pinned: pane.pinned,
                flag: pane.flag.clone(),
                password_requests: pane.password_requests,
            }),
        })
    }
}

impl ActiveScrollChangedSubscription {
    fn poll(&mut self, api_tx: &ApiRequestSender) -> Option<SubscriptionEventEnvelope> {
        let pane = pane_get(
            format!("{}:pane", self.request_prefix),
            &self.pane_id,
            api_tx,
        )
        .ok()?;
        self.event_from_snapshot(pane)
    }

    fn event_from_snapshot(
        &mut self,
        pane: crate::api::schema::PaneInfo,
    ) -> Option<SubscriptionEventEnvelope> {
        let scroll = pane.scroll;
        if self.last_scroll == scroll {
            return None;
        }
        self.last_scroll = scroll;
        let scroll = scroll?;

        Some(SubscriptionEventEnvelope {
            event: SubscriptionEventKind::ScrollChanged,
            data: SubscriptionEventData::ScrollChanged(PaneScrollChangedEvent {
                privacy: crate::api::schema::EventPrivacy {
                    private: pane.private,
                    private_instance: pane.private_instance,
                },
                pane_id: pane.pane_id,
                workspace_id: pane.workspace_id,
                scroll,
            }),
        })
    }
}

fn pane_read(
    request_id: String,
    pane_id: &str,
    source: crate::api::schema::ReadSource,
    lines: Option<u32>,
    strip_ansi: bool,
    api_tx: &ApiRequestSender,
) -> Result<crate::api::schema::PaneReadResult, ErrorResponse> {
    let response = dispatch_to_app_with_timeout(
        Request {
            id: request_id.clone(),
            method: Method::PaneRead(crate::api::schema::PaneReadParams {
                pane_id: pane_id.to_string(),
                source,
                lines,
                format: crate::api::schema::ReadFormat::Text,
                named_files: false,
                named_commits: false,
                named_folders: false,
                prompt_pictures: false,
                named_files_capture: None,
                strip_ansi,
                intent: crate::api::schema::ReadIntent::Passive,
                span: None,
                offset_from_bottom: None,
                continuity: false,
                continue_from: None,
            }),
        },
        api_tx,
        Some(APP_RESPONSE_TIMEOUT),
    );
    let value: serde_json::Value = serde_json::from_str(&response).map_err(|_| ErrorResponse {
        id: request_id.clone(),
        error: ErrorBody {
            code: "internal_error".into(),
            message: "failed to decode pane read response".into(),
        },
    })?;
    if value.get("error").is_some() {
        return serde_json::from_value(value).map_err(|_| ErrorResponse {
            id: request_id,
            error: ErrorBody {
                code: "internal_error".into(),
                message: "failed to decode pane read error".into(),
            },
        });
    }
    serde_json::from_value(value["result"]["read"].clone()).map_err(|_| ErrorResponse {
        id: request_id,
        error: ErrorBody {
            code: "internal_error".into(),
            message: "failed to decode pane read result".into(),
        },
    })
}

fn pane_get(
    request_id: String,
    pane_id: &str,
    api_tx: &ApiRequestSender,
) -> Result<crate::api::schema::PaneInfo, ErrorResponse> {
    let response = dispatch_to_app_with_timeout(
        Request {
            id: request_id.clone(),
            method: Method::PaneGet(crate::api::schema::PaneTarget {
                pane_id: pane_id.to_string(),
            }),
        },
        api_tx,
        Some(APP_RESPONSE_TIMEOUT),
    );
    let value: serde_json::Value = serde_json::from_str(&response).map_err(|_| ErrorResponse {
        id: request_id.clone(),
        error: ErrorBody {
            code: "internal_error".into(),
            message: "failed to decode pane get response".into(),
        },
    })?;
    if value.get("error").is_some() {
        let response =
            serde_json::from_value::<ErrorResponse>(value).map_err(|_| ErrorResponse {
                id: request_id,
                error: ErrorBody {
                    code: "internal_error".into(),
                    message: "failed to decode pane get error".into(),
                },
            })?;
        return Err(response);
    }
    serde_json::from_value(value["result"]["pane"].clone()).map_err(|_| ErrorResponse {
        id: request_id,
        error: ErrorBody {
            code: "internal_error".into(),
            message: "failed to decode pane get result".into(),
        },
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::api::schema::{AgentStatus, EventData, EventEnvelope, EventKind, PaneInfo};

    fn presentation_event(title: Option<&str>) -> EventEnvelope {
        labelled_presentation_event(title, None)
    }

    fn labelled_presentation_event(title: Option<&str>, label: Option<&str>) -> EventEnvelope {
        kept_presentation_event(title, label, None, None, false)
    }

    fn pinned_presentation_event(pinned: bool) -> EventEnvelope {
        kept_presentation_event(None, None, None, None, pinned)
    }

    fn kept_presentation_event(
        title: Option<&str>,
        label: Option<&str>,
        label_source: Option<crate::api::schema::LabelSource>,
        label_at: Option<u64>,
        pinned: bool,
    ) -> EventEnvelope {
        EventEnvelope {
            event: EventKind::PaneAgentStatusChanged,
            data: EventData::PaneAgentStatusChanged {
                privacy: Default::default(),
                password_requests: Vec::new(),
                pane_id: "pane_1".into(),
                workspace_id: "workspace_1".into(),
                agent_status: AgentStatus::Working,
                completion_seq: None,
                agent_status_changed_at: None,
                agent: Some("pi".into()),
                title: title.map(str::to_string),
                display_agent: None,
                state_labels: HashMap::new(),
                label: label.map(str::to_string),
                label_source,
                label_at,
                name_kept_through: None,
                pinned,
                flag: None,
            },
        }
    }

    fn workspace_focused_event(workspace_id: &str) -> EventEnvelope {
        EventEnvelope {
            event: EventKind::WorkspaceFocused,
            data: EventData::WorkspaceFocused {
                privacy: Default::default(),
                workspace_id: workspace_id.into(),
            },
        }
    }

    fn pane_info_with_label(label: Option<&str>) -> PaneInfo {
        PaneInfo {
            label: label.map(str::to_string),
            ..pane_info_with_scroll(None)
        }
    }

    fn pane_info_with_pin(pinned: bool) -> PaneInfo {
        PaneInfo {
            pinned,
            ..pane_info_with_scroll(None)
        }
    }

    fn pane_info_with_scroll(scroll: Option<PaneScrollInfo>) -> PaneInfo {
        PaneInfo {
            private: false,
            private_instance: None,
            private_rig: None,
            password_requests: Vec::new(),
            password_graces: Vec::new(),
            far_shell: None,
            ended_agent: None,
            input_or_command_at: None,
            started_by: None,
            claimed_starter: None,
            pane_ref: None,
            pane_id: "pane_1".into(),
            terminal_id: "terminal_1".into(),
            workspace_id: "workspace_1".into(),
            tab_id: "tab_1".into(),
            focused: true,
            cwd: None,
            foreground_cwd: None,
            restore_error: None,
            label: None,
            agent: None,
            title: None,
            terminal_title: None,
            terminal_title_stripped: None,
            display_agent: None,
            agent_status: AgentStatus::Unknown,
            state_labels: HashMap::new(),
            tokens: HashMap::new(),
            agent_session: None,
            scroll,
            mouse_tracking: false,
            alternate_screen: false,
            completion_seq: None,
            agent_status_changed_at: Some(1_700_000_000),
            pinned: false,
            flag: None,
            label_source: None,
            label_at: None,
            name_kept_through: None,
            revision: 0,
        }
    }

    #[test]
    fn status_replay_keeps_the_probe_password_requests_until_a_newer_event() {
        let mut pane = pane_info_with_scroll(None);
        pane.password_requests = vec![serde_json::from_value(serde_json::json!({
            "id": "pr_fixture",
            "asks": "other",
            "checked": false,
            "unknown": ["program"],
            "requester": {"program": "fixture", "system": false},
            "prompt": "Test prompt",
            "asked_at": 1,
            "ends_at": 601,
        }))
        .unwrap()];
        let mut subscriber = ActiveAgentStatusChangedSubscription {
            pane_id: pane.pane_id.clone(),
            status_filter: None,
            last_status: Some(pane.agent_status),
            last_presentation: Some(PanePresentationSnapshot::from(&pane)),
            last_sequence: 3,
            probe_sequence: 4,
            initial_event: None,
            request_prefix: "password-request".into(),
        };
        let old = presentation_event(None);
        let replayed = subscriber.event_from_history(4, old.clone()).unwrap();
        let frame = serde_json::to_value(replayed).unwrap();
        assert_eq!(frame["data"]["password_requests"][0]["id"], "pr_fixture");
        let ended = subscriber.event_from_history(5, old).unwrap();
        let frame = serde_json::to_value(ended).unwrap();
        assert!(frame["data"].get("password_requests").is_none());
    }

    #[test]
    fn status_subscription_completion_seq_survives_initial_history_and_snapshot() {
        for completion_seq in [None, Some(42)] {
            let expected = serde_json::json!(completion_seq);
            let mut pane = pane_info_with_scroll(None);
            pane.agent_status = AgentStatus::Idle;
            pane.completion_seq = completion_seq;
            let event_hub = EventHub::default();
            let (api_tx, mut api_rx) = crate::api::request_channel();
            let probe = pane.clone();
            let responder = std::thread::spawn(move || {
                while let Some(message) = api_rx.blocking_recv() {
                    let response = serde_json::json!({
                        "id": message.request.id,
                        "result": { "type": "pane_info", "pane": probe },
                    });
                    message.respond_to.send(response.to_string()).unwrap();
                }
            });
            let mut subscription = ActiveSubscription::new(
                Subscription::PaneAgentStatusChanged {
                    pane_id: pane.pane_id.clone(),
                    agent_status: Some(AgentStatus::Idle),
                },
                "completion",
                0,
                &api_tx,
                &event_hub,
                0,
            )
            .unwrap();
            let initial = subscription.poll_batch(&api_tx, &event_hub).unwrap();
            drop(api_tx);
            responder.join().unwrap();
            assert_eq!(initial.len(), 1);
            assert_eq!(initial[0]["data"].get("completion_seq"), Some(&expected));

            let ActiveSubscription::AgentStatusChanged(mut subscription) = subscription else {
                panic!("agent status subscription");
            };
            let mut event = presentation_event(None);
            let EventData::PaneAgentStatusChanged {
                agent_status,
                completion_seq: value,
                ..
            } = &mut event.data
            else {
                panic!("status event");
            };
            *agent_status = AgentStatus::Idle;
            *value = completion_seq;
            for sequence in [0, 1] {
                let replay = subscription
                    .event_from_history(sequence, event.clone())
                    .unwrap();
                let json = serde_json::to_value(replay).unwrap();
                assert_eq!(json["data"].get("completion_seq"), Some(&expected));
            }
            subscription.last_status = Some(AgentStatus::Working);
            let snapshot = subscription.event_from_snapshot(pane).unwrap();
            let json = serde_json::to_value(snapshot).unwrap();
            assert_eq!(json["data"].get("completion_seq"), Some(&expected));
        }
    }

    /// Every way a status subscription delivers an event — the seeded
    /// initial event, a published entry (inside and after the setup window),
    /// and the snapshot fallback — carries the status's date, and omits the
    /// key only where the source had no date to give.
    #[test]
    fn status_subscription_carries_the_status_date_from_every_source() {
        const PROBED_AT: u64 = 1_700_000_000;
        const PUBLISHED_AT: u64 = 1_700_000_042;
        let mut pane = pane_info_with_scroll(None);
        pane.agent_status = AgentStatus::Idle;
        assert_eq!(pane.agent_status_changed_at, Some(PROBED_AT));
        let event_hub = EventHub::default();
        let (api_tx, mut api_rx) = crate::api::request_channel();
        let probe = pane.clone();
        let responder = std::thread::spawn(move || {
            while let Some(message) = api_rx.blocking_recv() {
                let response = serde_json::json!({
                    "id": message.request.id,
                    "result": { "type": "pane_info", "pane": probe },
                });
                message.respond_to.send(response.to_string()).unwrap();
            }
        });
        let mut subscription = ActiveSubscription::new(
            Subscription::PaneAgentStatusChanged {
                pane_id: pane.pane_id.clone(),
                agent_status: Some(AgentStatus::Idle),
            },
            "dated",
            0,
            &api_tx,
            &event_hub,
            0,
        )
        .unwrap();
        let initial = subscription.poll_batch(&api_tx, &event_hub).unwrap();
        drop(api_tx);
        responder.join().unwrap();
        assert_eq!(initial.len(), 1);
        assert_eq!(
            initial[0]["data"]["agent_status_changed_at"],
            serde_json::json!(PROBED_AT)
        );

        let ActiveSubscription::AgentStatusChanged(mut subscription) = subscription else {
            panic!("agent status subscription");
        };
        for (published, expected) in [
            (Some(PUBLISHED_AT), Some(serde_json::json!(PUBLISHED_AT))),
            (None, None),
        ] {
            let mut event = presentation_event(None);
            let EventData::PaneAgentStatusChanged {
                agent_status,
                agent_status_changed_at,
                ..
            } = &mut event.data
            else {
                panic!("status event");
            };
            *agent_status = AgentStatus::Idle;
            *agent_status_changed_at = published;
            for sequence in [0, 1] {
                let replay = subscription
                    .event_from_history(sequence, event.clone())
                    .unwrap();
                let json = serde_json::to_value(replay).unwrap();
                assert_eq!(
                    json["data"].get("agent_status_changed_at"),
                    expected.as_ref(),
                    "entry at sequence {sequence}: {json}"
                );
            }
        }
        subscription.last_status = Some(AgentStatus::Working);
        let snapshot = subscription.event_from_snapshot(pane).unwrap();
        let json = serde_json::to_value(snapshot).unwrap();
        assert_eq!(
            json["data"]["agent_status_changed_at"],
            serde_json::json!(PROBED_AT)
        );
    }

    #[test]
    fn lifecycle_subscription_skips_history_but_keeps_setup_window_events() {
        let event_hub = EventHub::default();
        event_hub.push(workspace_focused_event("before_subscription"));
        let event_start_sequence = event_hub.current_sequence();
        event_hub.push(workspace_focused_event("during_setup"));

        let (api_tx, _api_rx) = crate::api::request_channel();
        let mut subscription = ActiveSubscription::new(
            Subscription::WorkspaceFocused {},
            "test",
            0,
            &api_tx,
            &event_hub,
            event_start_sequence,
        )
        .expect("workspace focus subscription");

        let setup_event = subscription
            .poll(&api_tx, &event_hub)
            .expect("setup-window event");
        assert_eq!(setup_event["data"]["workspace_id"], "during_setup");
        assert!(subscription.poll(&api_tx, &event_hub).is_none());

        event_hub.push(workspace_focused_event("after_setup"));
        let live_event = subscription.poll(&api_tx, &event_hub).expect("live event");
        assert_eq!(live_event["data"]["workspace_id"], "after_setup");
    }

    #[test]
    fn workspace_metadata_subscription_uses_dedicated_event_kind() {
        let event_hub = EventHub::default();
        let (api_tx, _api_rx) = crate::api::request_channel();
        let subscription = ActiveSubscription::new(
            Subscription::WorkspaceMetadataUpdated {},
            "test",
            0,
            &api_tx,
            &event_hub,
            event_hub.current_sequence(),
        )
        .expect("workspace metadata subscription");

        assert!(matches!(
            subscription,
            ActiveSubscription::Event(ActiveEventSubscription {
                event_kind: EventKind::WorkspaceMetadataUpdated,
                ..
            })
        ));
    }

    #[test]
    fn lifecycle_batch_drains_in_order_and_advances_past_unmatched_events() {
        let event_hub = EventHub::default();
        event_hub.push(workspace_focused_event("old"));
        let start = event_hub.current_sequence();
        event_hub.push(workspace_focused_event("setup"));
        let (api_tx, _api_rx) = crate::api::request_channel();
        let mut subscription = ActiveSubscription::new(
            Subscription::WorkspaceFocused {},
            "batch",
            0,
            &api_tx,
            &event_hub,
            start,
        )
        .unwrap();
        event_hub.push(presentation_event(None));
        event_hub.push(workspace_focused_event("live"));
        let events = subscription.poll_batch(&api_tx, &event_hub).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["data"]["workspace_id"], "setup");
        assert_eq!(events[1]["data"]["workspace_id"], "live");
        assert!(subscription
            .poll_batch(&api_tx, &event_hub)
            .unwrap()
            .is_empty());
        let ActiveSubscription::Event(subscription) = subscription else {
            panic!("expected lifecycle subscription");
        };
        assert_eq!(subscription.last_sequence, event_hub.current_sequence());
    }

    #[test]
    fn agent_status_batch_preserves_transitions_filters_and_initial_state_ordering() {
        for filtered in [false, true] {
            let event_hub = EventHub::default();
            let mut subscription = ActiveSubscription::AgentStatusChanged(Box::new(
                ActiveAgentStatusChangedSubscription {
                    pane_id: "pane_1".into(),
                    status_filter: filtered.then_some(AgentStatus::Working),
                    last_status: Some(AgentStatus::Working),
                    last_presentation: None,
                    last_sequence: event_hub.current_sequence(),
                    probe_sequence: event_hub.current_sequence(),
                    initial_event: Some(PaneAgentStatusChangedEvent {
                        privacy: Default::default(),
                        password_requests: Vec::new(),
                        pane_id: "pane_1".into(),
                        workspace_id: "workspace_1".into(),
                        agent_status: AgentStatus::Working,
                        completion_seq: None,
                        agent_status_changed_at: None,
                        agent: Some("pi".into()),
                        title: Some("stale initial snapshot".into()),
                        display_agent: None,
                        state_labels: HashMap::new(),
                        label: None,
                        label_source: None,
                        label_at: None,
                        name_kept_through: None,
                        pinned: false,
                        flag: None,
                    }),
                    request_prefix: "batch".into(),
                },
            ));
            for (status, title) in [
                (AgentStatus::Working, "started"),
                (AgentStatus::Blocked, "approval"),
                (AgentStatus::Idle, "finished"),
                (AgentStatus::Working, "restarted"),
            ] {
                let mut event = presentation_event(Some(title));
                let EventData::PaneAgentStatusChanged { agent_status, .. } = &mut event.data else {
                    panic!("expected status data");
                };
                *agent_status = status;
                event_hub.push(event);
            }
            let (api_tx, _api_rx) = crate::api::request_channel();
            let events = subscription.poll_batch(&api_tx, &event_hub).unwrap();
            let titles = events
                .iter()
                .map(|event| event["data"]["title"].as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(
                titles,
                if filtered {
                    vec!["started", "restarted"]
                } else {
                    vec!["started", "approval", "finished", "restarted"]
                }
            );
            let ActiveSubscription::AgentStatusChanged(subscription) = subscription else {
                panic!("expected agent subscription");
            };
            assert_eq!(subscription.last_sequence, event_hub.current_sequence());
            assert!(subscription.initial_event.is_none());
        }
    }

    #[test]
    fn scroll_subscription_emits_when_scroll_snapshot_changes() {
        let at_bottom = PaneScrollInfo {
            offset_from_bottom: 0,
            max_offset_from_bottom: 40,
            viewport_rows: 20,
        };
        let scrolled_back = PaneScrollInfo {
            offset_from_bottom: 8,
            max_offset_from_bottom: 40,
            viewport_rows: 20,
        };
        let mut subscription = ActiveScrollChangedSubscription {
            pane_id: "pane_1".into(),
            last_scroll: Some(at_bottom),
            request_prefix: "test".into(),
        };

        assert!(subscription
            .event_from_snapshot(pane_info_with_scroll(Some(at_bottom)))
            .is_none());

        let event = subscription
            .event_from_snapshot(pane_info_with_scroll(Some(scrolled_back)))
            .expect("scroll event");
        assert_eq!(event.event, SubscriptionEventKind::ScrollChanged);
        let SubscriptionEventData::ScrollChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert_eq!(data.pane_id, "pane_1");
        assert_eq!(data.workspace_id, "workspace_1");
        assert_eq!(data.scroll, scrolled_back);
    }

    #[test]
    fn agent_status_subscription_replays_queued_metadata_set_and_expiry_events() {
        let event_hub = EventHub::default();
        let last_sequence = event_hub.current_sequence();
        event_hub.push(presentation_event(Some("short lived")));
        event_hub.push(presentation_event(None));
        let mut subscription = ActiveAgentStatusChangedSubscription {
            pane_id: "pane_1".into(),
            status_filter: None,
            last_status: Some(AgentStatus::Working),
            last_presentation: Some(PanePresentationSnapshot {
                password_requests: Vec::new(),
                title: None,
                display_agent: None,
                state_labels: HashMap::new(),
                label: None,
                pinned: false,
                flag: None,
                label_source: None,
                label_at: None,
                name_kept_through: None,
            }),
            last_sequence,
            probe_sequence: event_hub.current_sequence(),
            initial_event: None,
            request_prefix: "test".into(),
        };

        let set_event = subscription
            .poll(&crate::api::request_channel().0, &event_hub)
            .expect("set event");
        let SubscriptionEventData::PaneAgentStatusChanged(set_data) = set_event.data else {
            panic!("wrong event data");
        };
        assert_eq!(set_data.title.as_deref(), Some("short lived"));

        let expiry_event = subscription
            .poll(&crate::api::request_channel().0, &event_hub)
            .expect("expiry event");
        let SubscriptionEventData::PaneAgentStatusChanged(expiry_data) = expiry_event.data else {
            panic!("wrong event data");
        };
        assert_eq!(expiry_data.title, None);
    }

    #[test]
    fn agent_status_subscription_prefers_setup_window_events_over_initial_snapshot() {
        let event_hub = EventHub::default();
        let last_sequence = event_hub.current_sequence();
        event_hub.push(presentation_event(Some("short lived")));
        event_hub.push(presentation_event(None));
        let mut subscription = ActiveAgentStatusChangedSubscription {
            pane_id: "pane_1".into(),
            status_filter: Some(AgentStatus::Working),
            last_status: Some(AgentStatus::Working),
            last_presentation: Some(PanePresentationSnapshot {
                password_requests: Vec::new(),
                title: None,
                display_agent: None,
                state_labels: HashMap::new(),
                label: None,
                pinned: false,
                flag: None,
                label_source: None,
                label_at: None,
                name_kept_through: None,
            }),
            last_sequence,
            probe_sequence: event_hub.current_sequence(),
            initial_event: Some(PaneAgentStatusChangedEvent {
                privacy: Default::default(),
                password_requests: Vec::new(),
                pane_id: "pane_1".into(),
                workspace_id: "workspace_1".into(),
                agent_status: AgentStatus::Working,
                completion_seq: None,
                agent_status_changed_at: None,
                agent: Some("pi".into()),
                title: None,
                display_agent: None,
                state_labels: HashMap::new(),
                label: None,
                pinned: false,
                flag: None,
                label_source: None,
                label_at: None,
                name_kept_through: None,
            }),
            request_prefix: "test".into(),
        };

        let set_event = subscription
            .poll(&crate::api::request_channel().0, &event_hub)
            .expect("set event");
        let SubscriptionEventData::PaneAgentStatusChanged(set_data) = set_event.data else {
            panic!("wrong event data");
        };
        assert_eq!(set_data.title.as_deref(), Some("short lived"));

        let expiry_event = subscription
            .poll(&crate::api::request_channel().0, &event_hub)
            .expect("expiry event");
        let SubscriptionEventData::PaneAgentStatusChanged(expiry_data) = expiry_event.data else {
            panic!("wrong event data");
        };
        assert_eq!(expiry_data.title, None);
    }

    #[test]
    fn agent_status_event_always_carries_the_label_while_pane_info_omits_it() {
        let unset = PaneAgentStatusChangedEvent {
            privacy: Default::default(),
            password_requests: Vec::new(),
            pane_id: "pane_1".into(),
            workspace_id: "workspace_1".into(),
            agent_status: AgentStatus::Working,
            completion_seq: None,
            agent_status_changed_at: None,
            agent: Some("pi".into()),
            title: None,
            display_agent: None,
            state_labels: HashMap::new(),
            label: None,
            pinned: false,
            flag: None,
            label_source: None,
            label_at: None,
            name_kept_through: None,
        };
        let json = serde_json::to_value(&unset).expect("serialize event");
        assert!(
            json.get("label").is_some_and(serde_json::Value::is_null),
            "an unset label stays present and null: {json}"
        );
        assert!(
            json.get("title").is_none() && json.get("display_agent").is_none(),
            "the other optional presentation fields stay omitted when unset: {json}"
        );

        let set = PaneAgentStatusChangedEvent {
            privacy: Default::default(),
            label: Some("reviewer".into()),
            ..unset.clone()
        };
        assert_eq!(
            serde_json::to_value(&set).expect("serialize event")["label"],
            "reviewer"
        );

        let without_key = serde_json::json!({
            "pane_id": "pane_1",
            "workspace_id": "workspace_1",
            "agent_status": "working",
        });
        let decoded: PaneAgentStatusChangedEvent =
            serde_json::from_value(without_key).expect("decode a payload that predates the field");
        assert_eq!(decoded.label, None);

        let pane = serde_json::to_value(pane_info_with_label(None)).expect("serialize pane");
        assert!(
            pane.get("label").is_none(),
            "pane_info still omits an unset label: {pane}"
        );
        let pane =
            serde_json::to_value(pane_info_with_label(Some("reviewer"))).expect("serialize pane");
        assert_eq!(pane["label"], "reviewer");
    }

    #[test]
    fn agent_status_subscription_emits_when_only_the_manual_label_changes() {
        let mut subscription = ActiveAgentStatusChangedSubscription {
            pane_id: "pane_1".into(),
            status_filter: None,
            last_status: Some(AgentStatus::Unknown),
            last_presentation: Some(PanePresentationSnapshot::from(&pane_info_with_label(None))),
            last_sequence: 0,
            probe_sequence: 0,
            initial_event: None,
            request_prefix: "test".into(),
        };

        assert!(subscription
            .event_from_snapshot(pane_info_with_label(None))
            .is_none());

        let event = subscription
            .event_from_snapshot(pane_info_with_label(Some("reviewer")))
            .expect("label event");
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert_eq!(data.label.as_deref(), Some("reviewer"));
        assert_eq!(data.agent_status, AgentStatus::Unknown);

        assert!(
            subscription
                .event_from_snapshot(pane_info_with_label(Some("reviewer")))
                .is_none(),
            "the probe remembers the label it just reported"
        );

        let event = subscription
            .event_from_snapshot(pane_info_with_label(None))
            .expect("cleared label event");
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert_eq!(data.label, None);
    }

    #[test]
    fn agent_status_subscription_reports_the_probed_label_on_a_setup_window_entry() {
        let event_hub = EventHub::default();
        let last_sequence = event_hub.current_sequence();
        // Both entries land while the subscription is still being set up: a
        // status change on a pane that had no manual label, then the rename.
        event_hub.push(labelled_presentation_event(None, None));
        event_hub.push(labelled_presentation_event(None, Some("reviewer")));
        let mut subscription = ActiveAgentStatusChangedSubscription {
            pane_id: "pane_1".into(),
            status_filter: None,
            last_status: Some(AgentStatus::Working),
            // The probe ran after both entries, so it already saw the rename.
            last_presentation: Some(PanePresentationSnapshot::from(&pane_info_with_label(Some(
                "reviewer",
            )))),
            last_sequence,
            probe_sequence: event_hub.current_sequence(),
            initial_event: None,
            request_prefix: "test".into(),
        };

        for expected in ["reviewer", "reviewer"] {
            let event = subscription
                .poll(&crate::api::request_channel().0, &event_hub)
                .expect("setup-window delivery");
            let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
                panic!("wrong event data");
            };
            assert_eq!(
                data.label.as_deref(),
                Some(expected),
                "a setup-window entry reports the label the probe already found"
            );
        }

        let mut probed = pane_info_with_label(Some("reviewer"));
        probed.agent_status = AgentStatus::Working;
        assert!(
            subscription.event_from_snapshot(probed).is_none(),
            "a setup-window entry does not overwrite the remembered label"
        );

        // An entry published after the probe speaks for itself.
        event_hub.push(labelled_presentation_event(None, None));
        let event = subscription
            .poll(&crate::api::request_channel().0, &event_hub)
            .expect("live delivery");
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert_eq!(data.label, None);

        let mut cleared = pane_info_with_label(None);
        cleared.agent_status = AgentStatus::Working;
        assert!(
            subscription.event_from_snapshot(cleared).is_none(),
            "a live entry does update the remembered label"
        );
    }

    #[test]
    fn agent_status_subscription_forwards_and_remembers_a_published_label() {
        let event_hub = EventHub::default();
        let mut subscription = ActiveAgentStatusChangedSubscription {
            pane_id: "pane_1".into(),
            status_filter: None,
            last_status: Some(AgentStatus::Working),
            last_presentation: Some(PanePresentationSnapshot::from(&pane_info_with_label(None))),
            last_sequence: event_hub.current_sequence(),
            probe_sequence: event_hub.current_sequence(),
            initial_event: None,
            request_prefix: "test".into(),
        };

        event_hub.push(labelled_presentation_event(None, Some("reviewer")));

        let event = subscription
            .poll(&crate::api::request_channel().0, &event_hub)
            .expect("label event");
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert_eq!(data.label.as_deref(), Some("reviewer"));

        let mut same = pane_info_with_label(Some("reviewer"));
        same.agent_status = AgentStatus::Working;
        assert!(
            subscription.event_from_snapshot(same).is_none(),
            "a forwarded label seeds the snapshot, so the next probe sees no change"
        );
    }

    #[test]
    fn agent_status_event_and_pane_info_always_carry_the_pin() {
        let unpinned = PaneAgentStatusChangedEvent {
            privacy: Default::default(),
            password_requests: Vec::new(),
            pane_id: "pane_1".into(),
            workspace_id: "workspace_1".into(),
            agent_status: AgentStatus::Working,
            completion_seq: None,
            agent_status_changed_at: None,
            agent: Some("pi".into()),
            title: None,
            display_agent: None,
            state_labels: HashMap::new(),
            label: None,
            pinned: false,
            flag: None,
            label_source: None,
            label_at: None,
            name_kept_through: None,
        };
        let json = serde_json::to_value(&unpinned).expect("serialize event");
        assert_eq!(
            json["pinned"], false,
            "an unpinned pane still says so, so an absent key can only mean a \
             server that predates the pin: {json}"
        );

        let pinned = PaneAgentStatusChangedEvent {
            privacy: Default::default(),
            pinned: true,
            ..unpinned.clone()
        };
        assert_eq!(
            serde_json::to_value(&pinned).expect("serialize event")["pinned"],
            true
        );

        let without_key = serde_json::json!({
            "pane_id": "pane_1",
            "workspace_id": "workspace_1",
            "agent_status": "working",
        });
        let decoded: PaneAgentStatusChangedEvent =
            serde_json::from_value(without_key).expect("decode a payload that predates the field");
        assert!(!decoded.pinned);

        let pane = serde_json::to_value(pane_info_with_pin(false)).expect("serialize pane");
        assert_eq!(
            pane["pinned"], false,
            "pane_info carries the pin whether or not it is set: {pane}"
        );
        let pane = serde_json::to_value(pane_info_with_pin(true)).expect("serialize pane");
        assert_eq!(pane["pinned"], true);
    }

    #[test]
    fn agent_status_subscription_emits_when_only_the_pin_changes() {
        let mut subscription = ActiveAgentStatusChangedSubscription {
            pane_id: "pane_1".into(),
            status_filter: None,
            last_status: Some(AgentStatus::Unknown),
            last_presentation: Some(PanePresentationSnapshot::from(&pane_info_with_pin(false))),
            last_sequence: 0,
            probe_sequence: 0,
            initial_event: None,
            request_prefix: "test".into(),
        };

        assert!(subscription
            .event_from_snapshot(pane_info_with_pin(false))
            .is_none());

        let event = subscription
            .event_from_snapshot(pane_info_with_pin(true))
            .expect("pin event");
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert!(data.pinned);
        assert_eq!(data.agent_status, AgentStatus::Unknown);

        assert!(
            subscription
                .event_from_snapshot(pane_info_with_pin(true))
                .is_none(),
            "the probe remembers the pin it just reported"
        );

        let event = subscription
            .event_from_snapshot(pane_info_with_pin(false))
            .expect("unpin event");
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert!(!data.pinned);
    }

    fn pane_info_labelled_by(
        label: Option<&str>,
        label_source: Option<crate::api::schema::LabelSource>,
        label_at: Option<u64>,
    ) -> PaneInfo {
        PaneInfo {
            label: label.map(str::to_string),
            label_source,
            label_at,
            name_kept_through: None,
            ..pane_info_with_scroll(None)
        }
    }

    /// Whose a name is, and when it was written, are kept fields like the
    /// label itself: a change to either alone is news, even when the words
    /// have not moved.
    #[test]
    fn keep_verdict_provenance_survives_status_subscription_replay() {
        let mut pane = pane_info_labelled_by(Some("reviewer"), None, Some(1_700_000_000));
        pane.name_kept_through = Some("2026-10-28T01:02:03.456Z".into());
        let event_hub = EventHub::default();
        event_hub.push(kept_presentation_event(
            None,
            Some("reviewer"),
            None,
            Some(1_700_000_000),
            false,
        ));
        let mut subscription = ActiveAgentStatusChangedSubscription {
            pane_id: "pane_1".into(),
            status_filter: None,
            last_status: Some(AgentStatus::Working),
            last_presentation: Some(PanePresentationSnapshot::from(&pane)),
            last_sequence: 0,
            probe_sequence: event_hub.current_sequence(),
            initial_event: None,
            request_prefix: "test".into(),
        };
        let event = subscription
            .poll(&crate::api::request_channel().0, &event_hub)
            .unwrap();
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("status event")
        };
        assert_eq!(
            data.name_kept_through.as_deref(),
            Some("2026-10-28T01:02:03.456Z")
        );
        pane.name_kept_through = Some("2026-10-28T01:02:04Z".into());
        let event = subscription
            .event_from_snapshot(pane.clone())
            .expect("provenance alone is news");
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("status event")
        };
        assert_eq!(
            data.name_kept_through.as_deref(),
            Some("2026-10-28T01:02:04Z")
        );
        assert_eq!(data.label_at, Some(1_700_000_000));
        assert!(subscription.event_from_snapshot(pane).is_none());
    }

    #[test]
    fn a_change_of_only_whose_the_name_is_still_publishes() {
        let mut subscription = ActiveAgentStatusChangedSubscription {
            pane_id: "pane_1".into(),
            status_filter: None,
            last_status: Some(AgentStatus::Unknown),
            last_presentation: Some(PanePresentationSnapshot::from(&pane_info_labelled_by(
                Some("reviewer"),
                Some(crate::api::schema::LabelSource::Editor),
                Some(1_700_000_000),
            ))),
            last_sequence: 0,
            probe_sequence: 0,
            initial_event: None,
            request_prefix: "test".into(),
        };

        // The same words, now a person's.
        let event = subscription
            .event_from_snapshot(pane_info_labelled_by(
                Some("reviewer"),
                None,
                Some(1_700_000_000),
            ))
            .expect("a source change is a change");
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert_eq!(data.label.as_deref(), Some("reviewer"));
        assert_eq!(data.label_source, None);
        assert_eq!(data.label_at, Some(1_700_000_000));

        // The same words and the same hand, written again.
        let event = subscription
            .event_from_snapshot(pane_info_labelled_by(
                Some("reviewer"),
                None,
                Some(1_700_000_900),
            ))
            .expect("a restamp is a change");
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert_eq!(data.label_at, Some(1_700_000_900));

        // And nothing moving is still nothing to say.
        assert!(subscription
            .event_from_snapshot(pane_info_labelled_by(
                Some("reviewer"),
                None,
                Some(1_700_000_900)
            ))
            .is_none());
    }

    /// The replay guard puts back every kept field the probe already knew,
    /// not just the label and the pin.
    #[test]
    fn a_setup_window_entry_reports_all_the_kept_fields_the_probe_found() {
        let event_hub = EventHub::default();
        let last_sequence = event_hub.current_sequence();
        // An entry from before the probe, carrying an older provenance.
        event_hub.push(kept_presentation_event(
            None,
            Some("earlier name"),
            None,
            Some(1_700_000_000),
            false,
        ));
        let probed = pane_info_labelled_by(
            Some("reviewer"),
            Some(crate::api::schema::LabelSource::Editor),
            Some(1_700_000_900),
        );
        let mut subscription = ActiveAgentStatusChangedSubscription {
            pane_id: "pane_1".into(),
            status_filter: None,
            last_status: Some(AgentStatus::Working),
            last_presentation: Some(PanePresentationSnapshot::from(&probed)),
            last_sequence,
            probe_sequence: event_hub.current_sequence(),
            initial_event: None,
            request_prefix: "test".into(),
        };

        let event = subscription
            .poll(&crate::api::request_channel().0, &event_hub)
            .expect("setup-window delivery");
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert_eq!(data.label.as_deref(), Some("reviewer"));
        assert_eq!(
            data.label_source,
            Some(crate::api::schema::LabelSource::Editor),
            "a stale entry must not un-say whose the standing name is"
        );
        assert_eq!(data.label_at, Some(1_700_000_900));

        // An entry published after the probe speaks for itself, provenance
        // and all.
        event_hub.push(kept_presentation_event(
            None,
            Some("reviewer"),
            None,
            Some(1_700_001_500),
            false,
        ));
        let event = subscription
            .poll(&crate::api::request_channel().0, &event_hub)
            .expect("live delivery");
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert_eq!(data.label_source, None);
        assert_eq!(data.label_at, Some(1_700_001_500));
    }

    #[test]
    fn agent_status_subscription_reports_the_probed_pin_on_a_setup_window_entry() {
        let event_hub = EventHub::default();
        let last_sequence = event_hub.current_sequence();
        // Both entries land while the subscription is still being set up: a
        // status change on a pane nobody had pinned, then the pin.
        event_hub.push(pinned_presentation_event(false));
        event_hub.push(pinned_presentation_event(true));
        let mut subscription = ActiveAgentStatusChangedSubscription {
            pane_id: "pane_1".into(),
            status_filter: None,
            last_status: Some(AgentStatus::Working),
            // The probe ran after both entries, so it already saw the pin.
            last_presentation: Some(PanePresentationSnapshot::from(&pane_info_with_pin(true))),
            last_sequence,
            probe_sequence: event_hub.current_sequence(),
            initial_event: None,
            request_prefix: "test".into(),
        };

        for _ in 0..2 {
            let event = subscription
                .poll(&crate::api::request_channel().0, &event_hub)
                .expect("setup-window delivery");
            let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
                panic!("wrong event data");
            };
            assert!(
                data.pinned,
                "a setup-window entry reports the pin the probe already found"
            );
        }

        let mut probed = pane_info_with_pin(true);
        probed.agent_status = AgentStatus::Working;
        assert!(
            subscription.event_from_snapshot(probed).is_none(),
            "a setup-window entry does not overwrite the remembered pin"
        );

        // An entry published after the probe speaks for itself.
        event_hub.push(pinned_presentation_event(false));
        let event = subscription
            .poll(&crate::api::request_channel().0, &event_hub)
            .expect("live delivery");
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert!(!data.pinned);

        let mut unpinned = pane_info_with_pin(false);
        unpinned.agent_status = AgentStatus::Working;
        assert!(
            subscription.event_from_snapshot(unpinned).is_none(),
            "a live entry does update the remembered pin"
        );
    }

    /// A client that subscribes after the pin was already set learns it from
    /// the very first delivery, which is built from the setup probe.
    #[test]
    fn a_subscription_opened_after_a_pin_reports_it_in_its_first_delivery() {
        let event_hub = EventHub::default();
        let (api_tx, mut api_rx) = crate::api::request_channel();
        let mut pinned = pane_info_with_pin(true);
        pinned.agent_status = AgentStatus::Working;
        let responder = std::thread::spawn(move || loop {
            match api_rx.try_recv() {
                Ok(message) => {
                    let response = serde_json::json!({
                        "id": message.request.id,
                        "result": { "type": "pane_info", "pane": pinned },
                    });
                    let _ = message.respond_to.send(response.to_string());
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => std::thread::yield_now(),
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            }
        });

        let subscription = ActiveSubscription::new(
            Subscription::PaneAgentStatusChanged {
                pane_id: "pane_1".into(),
                agent_status: Some(AgentStatus::Working),
            },
            "test",
            0,
            &api_tx,
            &event_hub,
            event_hub.current_sequence(),
        )
        .expect("agent status subscription");
        drop(api_tx);
        responder.join().expect("responder thread");

        let ActiveSubscription::AgentStatusChanged(subscription) = subscription else {
            panic!("wrong subscription kind");
        };
        let initial = subscription.initial_event.expect("initial delivery");
        assert!(
            initial.pinned,
            "the first delivery carries the pin the probe found"
        );
        assert!(
            subscription
                .last_presentation
                .expect("seeded presentation")
                .pinned,
            "the seeded presentation carries it too, so an unpin fires as a change"
        );
    }

    /// A kept field changed while the seeding probe was being answered: the
    /// app read the pane, then the change landed and published, then setup
    /// sampled the ring. The published entry is newer than the state the probe
    /// returned, so it must reach the subscriber with its own label and pin.
    /// Substituting the probe's copy would hand the subscriber the old bits
    /// and leave them standing, because nothing later repeats a change that
    /// has already been published.
    #[test]
    fn a_kept_field_changed_while_the_probe_was_answered_is_not_read_as_a_replay() {
        let event_hub = EventHub::default();
        let (api_tx, mut api_rx) = crate::api::request_channel();
        // What the app had already read when the change landed.
        let mut before_the_change = pane_info_with_pin(false);
        before_the_change.agent_status = AgentStatus::Working;
        let published = event_hub.clone();
        let responder = std::thread::spawn(move || loop {
            match api_rx.try_recv() {
                Ok(message) => {
                    let response = serde_json::json!({
                        "id": message.request.id,
                        "result": { "type": "pane_info", "pane": before_the_change },
                    });
                    // The change lands and publishes after that read and
                    // before setup can sample the ring.
                    published.push(kept_presentation_event(
                        None,
                        Some("reviewer"),
                        None,
                        None,
                        true,
                    ));
                    let _ = message.respond_to.send(response.to_string());
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => std::thread::yield_now(),
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            }
        });

        let subscription = ActiveSubscription::new(
            Subscription::PaneAgentStatusChanged {
                pane_id: "pane_1".into(),
                agent_status: None,
            },
            "test",
            0,
            &api_tx,
            &event_hub,
            event_hub.current_sequence(),
        )
        .expect("agent status subscription");
        drop(api_tx);
        responder.join().expect("responder thread");

        let ActiveSubscription::AgentStatusChanged(mut subscription) = subscription else {
            panic!("wrong subscription kind");
        };
        let event = subscription
            .poll(&crate::api::request_channel().0, &event_hub)
            .expect("the published change is delivered");
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert!(
            data.pinned,
            "the delivered entry carries the pin it published, not the one the probe read"
        );
        assert_eq!(
            data.label.as_deref(),
            Some("reviewer"),
            "and the label it published, for the same reason"
        );

        let remembered = subscription
            .last_presentation
            .as_ref()
            .expect("remembered presentation");
        assert!(
            remembered.pinned && remembered.label.as_deref() == Some("reviewer"),
            "and the subscription remembers them, so the next probe sees no change to report"
        );
        assert_eq!(
            (remembered.label_source, remembered.label_at),
            (None, None),
            "including whose the name is and when it was written"
        );
    }

    #[test]
    fn agent_status_subscription_emits_setup_window_event_already_reflected_by_probe() {
        let event_hub = EventHub::default();
        let last_sequence = event_hub.current_sequence();
        event_hub.push(presentation_event(Some("short lived")));
        let mut subscription = ActiveAgentStatusChangedSubscription {
            pane_id: "pane_1".into(),
            status_filter: Some(AgentStatus::Working),
            last_status: Some(AgentStatus::Working),
            last_presentation: Some(PanePresentationSnapshot {
                password_requests: Vec::new(),
                title: Some("short lived".into()),
                display_agent: None,
                state_labels: HashMap::new(),
                label: None,
                pinned: false,
                flag: None,
                label_source: None,
                label_at: None,
                name_kept_through: None,
            }),
            last_sequence,
            probe_sequence: event_hub.current_sequence(),
            initial_event: Some(PaneAgentStatusChangedEvent {
                privacy: Default::default(),
                password_requests: Vec::new(),
                pane_id: "pane_1".into(),
                workspace_id: "workspace_1".into(),
                agent_status: AgentStatus::Working,
                completion_seq: None,
                agent_status_changed_at: None,
                agent: Some("pi".into()),
                title: Some("short lived".into()),
                display_agent: None,
                state_labels: HashMap::new(),
                label: None,
                pinned: false,
                flag: None,
                label_source: None,
                label_at: None,
                name_kept_through: None,
            }),
            request_prefix: "test".into(),
        };

        let event = subscription
            .poll(&crate::api::request_channel().0, &event_hub)
            .expect("setup-window event");
        let SubscriptionEventData::PaneAgentStatusChanged(data) = event.data else {
            panic!("wrong event data");
        };
        assert_eq!(data.title.as_deref(), Some("short lived"));
        assert!(subscription.initial_event.is_none());
    }
}
