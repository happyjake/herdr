use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use crate::api::schema::{EventData, EventEnvelope, EventPrivacy, WorkspaceInfo};

#[derive(Clone, Default)]
pub struct EventHub {
    inner: Arc<Mutex<EventHubState>>,
    public_only: bool,
}

#[derive(Clone, Default)]
struct History {
    sequence: u64,
    events: VecDeque<(u64, EventEnvelope)>,
}

impl History {
    fn push(&mut self, event: EventEnvelope) {
        self.sequence += 1;
        if self.events.len() == EventHub::MAX_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back((self.sequence, event));
    }
}

#[derive(Default)]
struct EventHubState {
    all: History,
    public: Option<PublicHistory>,
    private_workspaces: HashMap<String, (String, usize)>,
}

// The public ring shares the ordinary tail of the complete ring. A private
// burst cannot evict public events, and ordinary traffic after close is
// stored only once.
struct PublicHistory {
    prefix: History,
    tail_start: u64,
}

impl EventHubState {
    fn sequence(&self, public: bool) -> u64 {
        match &self.public {
            Some(view) if public => view.prefix.sequence + (self.all.sequence - view.tail_start),
            _ => self.all.sequence,
        }
    }

    fn after(&self, sequence: u64, public: bool) -> Vec<(u64, EventEnvelope)> {
        let oldest = sequence.max(
            self.sequence(public)
                .saturating_sub(EventHub::MAX_EVENTS as u64),
        );
        if let Some(view) = self.public.as_ref().filter(|_| public) {
            let offset = view.tail_start - view.prefix.sequence;
            return view
                .prefix
                .events
                .iter()
                .filter(|(s, _)| *s > oldest)
                .cloned()
                .chain(
                    self.all
                        .events
                        .iter()
                        .filter(|(s, _)| *s > view.tail_start && *s - offset > oldest)
                        .map(|(s, e)| (*s - offset, e.clone())),
                )
                .collect();
        }
        self.all
            .events
            .iter()
            .filter(|(s, _)| *s > oldest)
            .cloned()
            .collect()
    }

    fn fork_public_tail(&mut self) -> &mut History {
        let view = self.public.get_or_insert_with(|| PublicHistory {
            prefix: self.all.clone(),
            tail_start: self.all.sequence,
        });
        let pending = self.all.sequence - view.tail_start;
        if pending >= EventHub::MAX_EVENTS as u64 {
            view.prefix.events.clear();
            view.prefix.sequence += pending - EventHub::MAX_EVENTS as u64;
        }
        for (_, event) in self
            .all
            .events
            .iter()
            .rev()
            .take(pending.min(EventHub::MAX_EVENTS as u64) as usize)
            .rev()
        {
            view.prefix.push(event.clone());
        }
        view.tail_start = self.all.sequence + 1;
        &mut view.prefix
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EventHistoryError {
    Lost,
    Unavailable,
}

impl EventHub {
    const MAX_EVENTS: usize = 512;

    pub(super) fn has_private_workspaces(&self) -> bool {
        self.inner
            .lock()
            .is_ok_and(|state| !state.private_workspaces.is_empty())
    }

    /// Scoped uploads name a canonical pane, whose workspace owns its privacy.
    pub(super) fn private_upload_target(&self, pane: &str) -> bool {
        pane.rsplit_once(":p").is_some_and(|(workspace, _)| {
            self.inner.lock().map_or(true, |state| {
                state.private_workspaces.contains_key(workspace)
            })
        })
    }

    pub(super) fn for_caller(&self, caller: &super::Caller) -> Self {
        Self {
            inner: self.inner.clone(),
            public_only: !caller.sees_private(),
        }
    }

    pub(crate) fn public_hook_event(
        &self,
        mut event: EventEnvelope,
        completion: Option<(u64, u64)>,
    ) -> Option<EventEnvelope> {
        let state = self.inner.lock().ok()?;
        if !state.private_workspaces.is_empty() {
            stamp(&mut event.data, &state.private_workspaces);
        }
        if let Some((_, seq)) = completion {
            set_completion(&mut event.data, seq);
        }
        match public_event(&event, &state.private_workspaces) {
            PublicEvent::Same => Some(event),
            PublicEvent::Projected(event) => Some(*event),
            PublicEvent::Hidden => None,
        }
    }

    pub(crate) fn register_private(&self, workspace: &str, instance: &str, number: usize) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .private_workspaces
            .insert(workspace.to_owned(), (instance.to_owned(), number));
    }

    pub(crate) fn sync_private_order(&self, workspaces: &[crate::workspace::Workspace]) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.private_workspaces.retain(|id, (_, number)| {
            if let Some(index) = workspaces.iter().position(|ws| ws.id == *id) {
                *number = index + 1;
                true
            } else {
                false
            }
        });
    }

    pub fn push(&self, event: EventEnvelope) {
        self.enqueue(event, None, None, false);
    }

    pub(crate) fn push_projected(
        &self,
        event: EventEnvelope,
        completion: Option<(u64, u64)>,
        public_facts: Option<&dyn Fn(&mut EventData)>,
    ) {
        self.enqueue(event, completion, public_facts, true);
    }

    fn enqueue(
        &self,
        mut event: EventEnvelope,
        completion: Option<(u64, u64)>,
        public_facts: Option<&dyn Fn(&mut EventData)>,
        local: bool,
    ) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        if local && !state.private_workspaces.is_empty() {
            stamp(&mut event.data, &state.private_workspaces);
        }
        if let Some((all, _)) = completion {
            set_completion(&mut event.data, all);
        }
        let mut public = if local {
            public_event(&event, &state.private_workspaces)
        } else {
            static EMPTY: std::sync::LazyLock<HashMap<String, (String, usize)>> =
                std::sync::LazyLock::new(HashMap::new);
            public_event(&event, &EMPTY)
        };
        if completion.is_some() || public_facts.is_some() {
            if matches!(public, PublicEvent::Same) {
                public = PublicEvent::Projected(Box::new(event.clone()));
            }
            if let PublicEvent::Projected(copy) = &mut public {
                if let Some((_, sequence)) = completion {
                    set_completion(&mut copy.data, sequence);
                }
                if let Some(project) = public_facts {
                    project(&mut copy.data);
                }
            }
        }
        match public {
            PublicEvent::Same => {}
            PublicEvent::Hidden => {
                state.fork_public_tail();
            }
            PublicEvent::Projected(copy) => state.fork_public_tail().push(*copy),
        }
        if local {
            match &event.data {
                EventData::WorkspaceMoved { workspaces, .. }
                | EventData::WorkspaceReordered { workspaces, .. } => {
                    for ws in workspaces {
                        if let Some((_, number)) =
                            state.private_workspaces.get_mut(&ws.workspace_id)
                        {
                            *number = ws.number;
                        }
                    }
                }
                EventData::WorkspaceClosed {
                    workspace_id,
                    workspace,
                    ..
                } => {
                    state.private_workspaces.remove(workspace_id);
                    if let Some(ws) = workspace.as_ref().filter(|ws| !ws.private) {
                        for (_, number) in state.private_workspaces.values_mut() {
                            if *number > ws.number {
                                *number -= 1;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        state.all.push(event);
        let sequence = state.all.sequence;
        if let Some(view) = &mut state.public {
            if sequence - view.tail_start == Self::MAX_EVENTS as u64 {
                view.prefix.events = VecDeque::new();
            }
        }
    }

    pub fn events_after(&self, sequence: u64) -> Vec<(u64, EventEnvelope)> {
        self.inner
            .lock()
            .map(|state| state.after(sequence, self.public_only))
            .unwrap_or_default()
    }

    pub(super) fn events_after_checked(
        &self,
        sequence: u64,
    ) -> Result<Vec<(u64, EventEnvelope)>, EventHistoryError> {
        let state = self
            .inner
            .lock()
            .map_err(|_| EventHistoryError::Unavailable)?;
        if sequence
            < state
                .sequence(self.public_only)
                .saturating_sub(Self::MAX_EVENTS as u64)
        {
            return Err(EventHistoryError::Lost);
        }
        Ok(state.after(sequence, self.public_only))
    }

    pub fn current_sequence(&self) -> u64 {
        self.inner
            .lock()
            .map(|state| state.sequence(self.public_only))
            .unwrap_or_default()
    }
}

fn set_completion(data: &mut EventData, sequence: u64) {
    match data {
        EventData::PaneCreated { pane } | EventData::PaneUpdated { pane } => {
            pane.completion_seq = Some(sequence)
        }
        EventData::PaneMoved { pane, .. } => pane.completion_seq = Some(sequence),
        EventData::PaneAgentStatusChanged { completion_seq, .. } => {
            *completion_seq = Some(sequence)
        }
        _ => {}
    }
}

fn stamp(data: &mut EventData, private: &HashMap<String, (String, usize)>) {
    use EventData::*;
    if let WorkspaceReordered {
        workspace_ids,
        privacy,
        ..
    } = data
    {
        privacy.private |=
            !workspace_ids.is_empty() && workspace_ids.iter().all(|id| private.contains_key(id));
        return;
    }
    let (ws, privacy, pane) = match data {
        WorktreeRemoved {
            workspace_id,
            privacy,
            ..
        } => (workspace_id, privacy, false),
        WorkspaceClosed {
            workspace_id,
            privacy,
            ..
        }
        | WorkspaceRenamed {
            workspace_id,
            privacy,
            ..
        }
        | WorkspaceMoved {
            workspace_id,
            privacy,
            ..
        }
        | WorkspaceFocused {
            workspace_id,
            privacy,
        }
        | TabClosed {
            workspace_id,
            privacy,
            ..
        }
        | TabRenamed {
            workspace_id,
            privacy,
            ..
        }
        | TabMoved {
            workspace_id,
            privacy,
            ..
        }
        | TabFocused {
            workspace_id,
            privacy,
            ..
        } => (workspace_id, privacy, false),
        PaneClosed {
            workspace_id,
            privacy,
            ..
        }
        | PaneFocused {
            workspace_id,
            privacy,
            ..
        }
        | PaneOutputChanged {
            workspace_id,
            privacy,
            ..
        }
        | PaneExited {
            workspace_id,
            privacy,
            ..
        }
        | PaneAgentDetected {
            workspace_id,
            privacy,
            ..
        }
        | PaneAgentStatusChanged {
            workspace_id,
            privacy,
            ..
        } => (workspace_id, privacy, true),
        _ => return,
    };
    if let Some((instance, _)) = private.get(ws) {
        *privacy = EventPrivacy {
            private: true,
            private_instance: pane.then(|| instance.clone()),
        };
    }
}

enum PublicEvent {
    Same,
    Hidden,
    Projected(Box<EventEnvelope>),
}

fn public_event(event: &EventEnvelope, private: &HashMap<String, (String, usize)>) -> PublicEvent {
    use EventData::*;
    let hidden = match &event.data {
        WorkspaceCreated { workspace }
        | WorkspaceUpdated { workspace }
        | WorkspaceMetadataUpdated { workspace }
        | WorktreeCreated { workspace, .. }
        | WorktreeOpened { workspace, .. } => workspace.private,
        WorkspaceClosed {
            workspace, privacy, ..
        } => privacy.private || workspace.as_ref().is_some_and(|ws| ws.private),
        WorkspaceRenamed { privacy, .. }
        | WorkspaceMoved { privacy, .. }
        | WorkspaceFocused { privacy, .. }
        | TabClosed { privacy, .. }
        | TabRenamed { privacy, .. }
        | TabMoved { privacy, .. }
        | TabFocused { privacy, .. }
        | PaneClosed { privacy, .. }
        | PaneFocused { privacy, .. }
        | PaneOutputChanged { privacy, .. }
        | PaneExited { privacy, .. }
        | PaneAgentDetected { privacy, .. }
        | PaneAgentStatusChanged { privacy, .. } => privacy.private,
        TabCreated { tab } => tab.private,
        PaneCreated { pane } | PaneUpdated { pane } => pane.private,
        PaneMoved { pane, .. } => pane.private,
        LayoutUpdated { layout } => layout.privacy.private,
        WorktreeRemoved {
            workspace, privacy, ..
        } => privacy.private || workspace.as_ref().is_some_and(|w| w.private),
        WorkspaceReordered {
            privacy,
            workspace_ids,
            workspaces,
            ..
        } => {
            privacy.private
                || !workspace_ids.is_empty()
                    && workspace_ids.iter().all(|id| {
                        workspaces
                            .iter()
                            .any(|ws| ws.private && &ws.workspace_id == id)
                    })
        }
    };
    if hidden {
        return PublicEvent::Hidden;
    }
    let mixed = matches!(&event.data, WorkspaceReordered{workspaces,..}|WorkspaceMoved{workspaces,..} if workspaces.iter().any(|ws|ws.private));
    if private.is_empty() && !mixed {
        return PublicEvent::Same;
    }
    let renumber = |ws: &mut WorkspaceInfo| {
        ws.number = ws
            .number
            .saturating_sub(private.values().filter(|(_, n)| *n < ws.number).count());
    };
    let mut copy;
    match &event.data {
        WorkspaceCreated { .. }
        | WorkspaceUpdated { .. }
        | WorkspaceMetadataUpdated { .. }
        | WorkspaceClosed { .. }
        | WorktreeCreated { .. }
        | WorktreeOpened { .. }
        | WorktreeRemoved { .. }
        | WorkspaceReordered { .. }
        | WorkspaceMoved { .. } => copy = event.clone(),
        _ => return PublicEvent::Same,
    }
    match &mut copy.data {
        WorkspaceCreated { workspace }
        | WorkspaceUpdated { workspace }
        | WorkspaceMetadataUpdated { workspace }
        | WorktreeCreated { workspace, .. }
        | WorktreeOpened { workspace, .. } => renumber(workspace),
        WorkspaceClosed {
            workspace: Some(ws),
            ..
        }
        | WorktreeRemoved {
            workspace: Some(ws),
            ..
        } => renumber(ws),
        WorkspaceMoved {
            workspace_id,
            workspaces,
            insert_index,
            ..
        } => {
            if let Some(position) = workspaces
                .iter()
                .position(|ws| ws.workspace_id == *workspace_id)
            {
                let visible_before = workspaces[..position]
                    .iter()
                    .filter(|ws| !ws.private)
                    .count();
                *insert_index = visible_before + usize::from(position + 1 == *insert_index);
            }
            project_order(workspaces);
        }
        WorkspaceReordered {
            workspace_ids,
            before_workspace_id,
            workspaces,
            ..
        } => {
            let hidden = |id: &str| {
                workspaces
                    .iter()
                    .any(|ws| ws.workspace_id == id && ws.private)
            };
            workspace_ids.retain(|id| !hidden(id));
            if before_workspace_id.as_ref().is_some_and(|id| hidden(id)) {
                *before_workspace_id = workspaces
                    .iter()
                    .skip_while(|ws| Some(&ws.workspace_id) != before_workspace_id.as_ref())
                    .find(|ws| !ws.private)
                    .map(|ws| ws.workspace_id.clone());
            }
            project_order(workspaces);
        }
        _ => {}
    }
    PublicEvent::Projected(Box::new(copy))
}

fn project_order(workspaces: &mut Vec<WorkspaceInfo>) {
    workspaces.retain(|ws| !ws.private);
    for (i, ws) in workspaces.iter_mut().enumerate() {
        ws.number = i + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::{EventData, EventEnvelope, EventKind};

    fn event() -> EventEnvelope {
        EventEnvelope {
            event: EventKind::WorkspaceFocused,
            data: EventData::WorkspaceFocused {
                privacy: Default::default(),
                workspace_id: "workspace_1".into(),
            },
        }
    }

    #[test]
    fn checked_history_distinguishes_retained_boundary_from_lost_events() {
        let hub = EventHub::default();
        assert!(hub.events_after_checked(0).unwrap().is_empty());
        for _ in 0..EventHub::MAX_EVENTS {
            hub.push(event());
        }
        assert_eq!(
            hub.events_after_checked(0).unwrap().len(),
            EventHub::MAX_EVENTS
        );
        hub.push(event());
        assert_eq!(hub.events_after_checked(0), Err(EventHistoryError::Lost));
        let retained = hub.events_after_checked(1).unwrap();
        assert_eq!(retained.len(), EventHub::MAX_EVENTS);
        assert_eq!(retained.first().unwrap().0, 2);
        assert_eq!(retained.last().unwrap().0, hub.current_sequence());
        assert!(hub
            .events_after_checked(hub.current_sequence())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn retained_and_relayed_private_closes_do_not_consume_public_history() {
        let source = EventHub::default();
        let public = source.for_caller(&super::super::Caller::Local(None));
        source.push(event());
        source.register_private("hidden", "instance", 2);
        let initial = public.current_sequence();
        let close = || EventEnvelope {
            event: EventKind::PaneClosed,
            data: EventData::PaneClosed {
                workspace_id: "hidden".into(),
                pane_id: "hidden:p1".into(),
                privacy: Default::default(),
            },
        };
        for _ in 0..EventHub::MAX_EVENTS + 1 {
            source.push_projected(close(), None, None);
        }
        source.push_projected(
            EventEnvelope {
                event: EventKind::WorkspaceClosed,
                data: EventData::WorkspaceClosed {
                    workspace_id: "hidden".into(),
                    workspace: None,
                    privacy: Default::default(),
                },
            },
            None,
            None,
        );
        source.push(event());
        assert_eq!(
            public.events_after_checked(initial).unwrap(),
            vec![(initial + 1, event())]
        );
        assert_eq!(public.events_after(0).len(), 2);
        let relay = EventHub::default();
        relay.register_private("hidden", "different-origin", 1);
        for (_, original) in source.events_after(0) {
            let json = serde_json::to_value(&original).unwrap();
            if original.event == EventKind::PaneClosed {
                assert_eq!(json["data"]["private"], true);
                assert_eq!(json["data"]["private_instance"], "instance");
            }
            relay.push(serde_json::from_value(json).unwrap());
        }
        assert_eq!(relay.events_after(0).len(), EventHub::MAX_EVENTS);
        let replay = serde_json::to_value(&relay.events_after(0)[0].1).unwrap();
        assert_eq!(replay["data"]["private_instance"], "instance");
        assert_eq!(
            relay
                .for_caller(&super::super::Caller::Device { private: false })
                .events_after(0),
            vec![(1, event())]
        );
        let before = public.current_sequence();
        for _ in 0..EventHub::MAX_EVENTS + 4 {
            source.push(event());
        }
        source.register_private("hidden", "next-instance", 2);
        source.push_projected(close(), None, None);
        assert_eq!(
            public.events_after_checked(before),
            Err(EventHistoryError::Lost)
        );
        let tail = public.events_after_checked(before + 4).unwrap();
        assert_eq!(tail.len(), EventHub::MAX_EVENTS);
        assert!(tail.iter().all(|(_, e)| e == &event()));
    }

    #[test]
    fn a_relay_projects_an_order_that_names_both_kinds_of_workspace() {
        use serde_json::json;
        let ws = |id: &str, number: usize, private: bool| {
            json!({
                "workspace_id":id,"number":number,"private":private,"label":"fixture",
                "focused":false,"pane_count":1,"tab_count":1,"active_tab_id":format!("{id}:t1"),"agent_status":"unknown"
            })
        };
        let event = serde_json::from_value(json!({
            "event":"workspace_reordered","data":{"type":"workspace_reordered",
            "workspace_ids":["w2","w1"],"before_workspace_id":"w3",
            "workspaces":[ws("w2",1,true),ws("w1",2,false),ws("w3",3,true),ws("w4",4,false)]}
        }))
        .unwrap();
        let relay = EventHub::default();
        relay.push(event);
        let public = relay.for_caller(&super::super::Caller::Local(None));
        let answer = serde_json::to_value(&public.events_after(0)[0].1).unwrap();
        assert_eq!(answer["data"]["workspace_ids"], json!(["w1"]));
        assert_eq!(answer["data"]["before_workspace_id"], "w4");
        let order = &answer["data"]["workspaces"];
        assert_eq!(order.as_array().unwrap().len(), 2);
        assert_eq!(order[0]["number"], 1);
        assert_eq!(order[1]["number"], 2);
    }

    #[test]
    fn checked_history_reports_unavailable_instead_of_empty_after_poison() {
        let hub = EventHub::default();
        assert!(std::panic::catch_unwind(|| {
            let _guard = hub.inner.lock().unwrap();
            panic!("poison the test event history");
        })
        .is_err());
        assert_eq!(
            hub.events_after_checked(0),
            Err(EventHistoryError::Unavailable)
        );
    }
}
