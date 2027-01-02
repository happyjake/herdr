use crate::api::schema::{ClaimedPaneStarter, ErrorBody, PaneStartedBy};
use crate::api::{PeerInPane, RequestPeer};
use crate::app::started_by::StarterLink;
use crate::app::App;

impl App {
    pub(super) fn starter_for_create(
        &self,
        claimed_starter: Option<String>,
        caller_pane_id: Option<&str>,
        peer: Option<&RequestPeer>,
    ) -> Result<Option<StarterLink>, ErrorBody> {
        let verified = || self.verified_pane_starter(caller_pane_id, peer);
        let Some(pane_ref) = claimed_starter else {
            return Ok(verified());
        };
        let Some((reach, _)) = crate::api::pane_refs::parse_qualified(&pane_ref) else {
            return Err(ErrorBody {
                code: "invalid_pane_ref".into(),
                message: "claimed starter must be a pane reference such as alpha/w1:p1".into(),
            });
        };
        if let Some(link) = verified() {
            return Ok(Some(link));
        }
        if self
            .server_reach
            .as_ref()
            .and_then(|server| server.with_pane_reach(|local| local == reach))
            == Some(true)
        {
            return Err(ErrorBody {
                code: "starter_on_this_server".into(),
                message: "claimed starter names a pane on this server".into(),
            });
        }
        Ok(Some(StarterLink {
            started_by: None,
            label: None,
            claimed_starter: Some(ClaimedPaneStarter { pane_ref }),
        }))
    }

    pub(super) fn set_workspace_root_starter(&mut self, ws_idx: usize, link: Option<StarterLink>) {
        let ws = &self.state.workspaces[ws_idx];
        let root = ws.tabs[ws.active_tab].root_pane;
        if let Some(pane) = ws.pane_state(root) {
            if let Some(terminal) = self.state.terminals.get_mut(&pane.attached_terminal_id) {
                StarterLink::attach(link, terminal);
            }
        }
    }

    /// A caller's environment is a claim, not authority. Only positively
    /// placed local peers in an agent pane can attribute a new terminal.
    pub(super) fn verified_pane_starter(
        &self,
        caller_pane_id: Option<&str>,
        peer: Option<&RequestPeer>,
    ) -> Option<StarterLink> {
        let caller_pane_id = caller_pane_id?;
        let (ws_idx, pane_id) = self.verified_caller_pane(Some(caller_pane_id), peer?)?;
        let pane = self
            .state
            .workspaces
            .get(ws_idx)
            .filter(|w| !w.is_private())?
            .pane_state(pane_id)?;
        let terminal = self.state.terminals.get(&pane.attached_terminal_id)?;
        terminal.effective_agent_label()?;
        Some(StarterLink {
            started_by: Some(PaneStartedBy::Pane {
                pane_id: self.public_pane_id(ws_idx, pane_id)?,
            }),
            label: self.state.starter_label(ws_idx, pane_id),
            claimed_starter: None,
        })
    }

    pub(super) fn verified_caller_pane(
        &self,
        claim: Option<&str>,
        peer: &RequestPeer,
    ) -> Option<(usize, crate::layout::PaneId)> {
        claim
            .and_then(|id| self.parse_pane_id(id))
            .filter(|&(ws_idx, pane_id)| self.pane_contains_peer(ws_idx, pane_id, peer))
            .or_else(|| self.pane_containing_peer(peer))
    }

    fn pane_containing_peer(&self, peer: &RequestPeer) -> Option<(usize, crate::layout::PaneId)> {
        self.state
            .workspaces
            .iter()
            .enumerate()
            .flat_map(|(ws_idx, ws)| {
                ws.tabs
                    .iter()
                    .flat_map(|tab| tab.layout.pane_ids())
                    .map(move |pane_id| (ws_idx, pane_id))
            })
            .find(|&(ws_idx, pane_id)| self.pane_contains_peer(ws_idx, pane_id, peer))
    }

    fn pane_contains_peer(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        peer: &RequestPeer,
    ) -> bool {
        let Some((runtime, _)) = self.lookup_runtime(ws_idx, pane_id) else {
            return false;
        };
        let Some(shell_pid) = runtime.child_pid() else {
            return false;
        };
        let parents = peer.placement.ancestry.as_deref().unwrap_or_default();
        if let Some(daemon) = peer.placement.shared_daemon {
            // A shared daemon can retain a pane's terminal after reparenting.
            // Only a shell between the caller and the daemon identifies its pane.
            return parents
                .iter()
                .position(|&pid| pid == daemon)
                .is_some_and(|daemon_at| parents[..daemon_at].contains(&shell_pid));
        }
        if parents.contains(&shell_pid) {
            return true;
        }
        let pane_tty = peer
            .placement
            .tty
            .and_then(|_| crate::platform::process_tty(shell_pid).flatten());
        peer.in_pane(shell_pid, pane_tty) == PeerInPane::Inside
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use serde_json::{json, Value};

    use crate::api::schema::{EventData, Method, PaneStartedBy, Request};
    use crate::api::RequestPeer;
    use crate::app::started_by::StarterLink;
    use crate::app::{App, AppPolicy};
    use crate::config::Config;
    use crate::detect::Agent;
    use crate::layout::PaneId;
    use crate::platform::ProcessPlacement;
    use crate::terminal::TerminalRuntime;
    use crate::workspace::Workspace;

    fn attach_runtime(app: &mut App, ws_idx: usize, pane_id: PaneId, shell_pid: u32) {
        let terminal_id = app.state.workspaces[ws_idx]
            .pane_state(pane_id)
            .unwrap()
            .attached_terminal_id
            .clone();
        let runtime = TerminalRuntime::test_with_screen_bytes(80, 24, b"");
        runtime
            .child_pid_handle()
            .store(shell_pid, Ordering::Relaxed);
        app.terminal_runtimes.insert(terminal_id, runtime);
    }

    fn peer_descending_from(shell_pid: u32) -> RequestPeer {
        RequestPeer {
            pid: 9000,
            placement: ProcessPlacement {
                tty: None,
                ancestry: Some(vec![9000, 8000, shell_pid, 1]),
                shared_daemon: None,
            },
        }
    }

    fn caller_under_agent_daemon() -> (App, String, RequestPeer) {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let workspace = Workspace::test_new("agent");
        let pane = workspace.tabs[0].root_pane;
        app.state.workspaces.push(workspace);
        app.state.ensure_test_terminals();
        attach_runtime(&mut app, 0, pane, 500);
        let terminal = app.state.workspaces[0].terminal_id(pane).unwrap();
        app.state
            .terminals
            .get_mut(terminal)
            .unwrap()
            .detected_agent = Some(Agent::Codex);
        let claim = app.public_pane_id(0, pane).unwrap();
        let mut peer = peer_descending_from(500);
        peer.placement.shared_daemon = Some(8000);
        (app, claim, peer)
    }

    #[tokio::test]
    async fn tab_and_workspace_create_validate_claims_before_attributing_a_starter() {
        for method in ["tab.create", "workspace.create"] {
            let (mut app, caller, mut peer) = caller_under_agent_daemon();
            peer.placement.shared_daemon = None;
            let config = crate::config::WebSocketApiConfig {
                reach: Some("beta".into()),
                ..Default::default()
            };
            app.set_server_reach(Some(crate::api::SharedServerReach::from_config(&config)));
            let workspace_id = app.state.workspaces[0].id.clone();
            let mut create = |claim: &str, verified: bool| -> Value {
                let mut params = json!({
                    "cwd": std::env::temp_dir(), "caller_pane_id": caller, "claimed_starter": claim
                });
                if method == "tab.create" {
                    params["workspace_id"] = json!(workspace_id);
                }
                let mut req: Request = serde_json::from_value(json!({
                    "id": "create", "method": method, "params": params
                }))
                .unwrap();
                match &mut req.method {
                    Method::TabCreate(params) => params.peer = verified.then(|| peer.clone()),
                    Method::WorkspaceCreate(params) => params.peer = verified.then(|| peer.clone()),
                    _ => unreachable!(),
                }
                serde_json::from_str(&app.handle_api_request(req)).unwrap()
            };

            assert_eq!(create("w1:p1", true)["error"]["code"], "invalid_pane_ref");
            assert_eq!(
                create("beta/w1:p1", false)["error"]["code"],
                "starter_on_this_server"
            );
            let verified = create("beta/w1:p1", true);
            let pane = &verified["result"]["root_pane"];
            assert_eq!(pane["started_by"], json!({"pane_id": caller}));
            assert_eq!(pane.get("claimed_starter"), Some(&Value::Null));

            let claimed = create("alpha/w1:p1", false);
            let pane = &claimed["result"]["root_pane"];
            assert_eq!(pane["claimed_starter"], json!({"pane_ref": "alpha/w1:p1"}));
            assert_eq!(pane.get("started_by"), Some(&Value::Null));
            assert_eq!(app.state.terminals.len(), 3);
            let snapshot = crate::persist::capture(
                &app.state.workspaces,
                &app.state.terminals,
                &app.terminal_runtimes,
                app.state.active,
                app.state.selected,
            );
            assert!(snapshot.workspaces.iter().any(|workspace| {
                workspace.tabs.iter().any(|tab| {
                    tab.panes.values().any(|pane| {
                        pane.claimed_starter
                            .as_ref()
                            .is_some_and(|claim| claim.pane_ref == "alpha/w1:p1")
                    })
                })
            }));
        }
    }

    #[tokio::test]
    async fn a_first_resume_publishes_the_cleared_claim_even_without_a_verified_starter() {
        // The receiving server has no reach declaration.
        let (mut app, _, _) = caller_under_agent_daemon();
        let mut request = |method: &str, params: Value| -> Value {
            let req = serde_json::from_value(
                json!({"id": "request", "method": method, "params": params}),
            )
            .unwrap();
            serde_json::from_str(&app.handle_api_request(req)).unwrap()
        };
        let response = request(
            "workspace.create",
            json!({
                "cwd": std::env::temp_dir(), "claimed_starter": "alpha/w1:p1"
            }),
        );
        let pane = &response["result"]["root_pane"];
        let pane_id = pane["pane_id"].as_str().unwrap();
        assert_eq!(pane["claimed_starter"], json!({"pane_ref": "alpha/w1:p1"}));
        assert_eq!(pane.get("started_by"), Some(&Value::Null));
        let response = request(
            "pane.report_agent_session",
            json!({
                "pane_id": pane_id, "source": "herdr:codex", "agent": "codex", "seq": 1,
                "agent_session_id": "01a167f0-50cf-7711-b047-9a9bd2ff73f7", "session_start_source": "resume"
            }),
        );
        assert_eq!(response["result"]["type"], "ok");
        assert!(app.event_hub.events_after(0).iter().any(|(_, event)| {
            matches!(&event.data, EventData::PaneUpdated { pane }
                if pane.pane_id == pane_id && pane.claimed_starter.is_none())
        }));
    }

    fn current_placement(app: &mut App, claim: &str, peer: &RequestPeer) -> (String, bool) {
        use crate::api::schema::{PaneCurrentParams, ResponseResult, SuccessResponse};
        let response = app.handle_pane_current(
            "current".into(),
            PaneCurrentParams {
                caller_pane_id: Some(claim.to_owned()),
                peer: Some(peer.clone()),
            },
        );
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneCurrent {
            pane,
            caller_placed,
        } = success.result
        else {
            panic!("expected pane current response");
        };
        (pane.pane_id, caller_placed)
    }

    #[tokio::test]
    async fn pane_current_uses_the_inherited_hint_for_a_shared_daemon_caller() {
        let (mut app, claim, peer) = caller_under_agent_daemon();
        assert_eq!(current_placement(&mut app, &claim, &peer), (claim, false));
    }

    #[tokio::test]
    async fn a_shared_daemon_caller_cannot_attribute_a_starter_to_its_host_pane() {
        let (app, claim, mut peer) = caller_under_agent_daemon();
        assert_eq!(app.verified_pane_starter(Some(&claim), Some(&peer)), None);

        peer.placement.shared_daemon = None;
        assert!(app
            .verified_pane_starter(Some(&claim), Some(&peer))
            .is_some());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn caller_on_reparented_daemons_terminal() -> (App, String, RequestPeer) {
        let (mut app, host, _) = caller_under_agent_daemon();
        let pane = app.state.workspaces[0].tabs[0].root_pane;
        let terminal = app.state.workspaces[0].terminal_id(pane).unwrap().clone();
        let runtime = TerminalRuntime::spawn_argv_command(
            pane,
            24,
            80,
            std::env::temp_dir(),
            &["/bin/cat".into()],
            &Default::default(),
            crate::pane::AgentDetection::Disabled,
            0,
            Default::default(),
            None,
            app.event_tx.clone(),
            app.render_notify.clone(),
            app.render_dirty.clone(),
        )
        .unwrap();
        let host_pid = runtime.child_pid().unwrap();
        let tool = host_pid + 1;
        let daemon = host_pid + 2;
        let peer = RequestPeer {
            pid: tool,
            placement: ProcessPlacement {
                tty: Some(crate::platform::process_tty(host_pid).flatten().unwrap()),
                ancestry: Some(vec![tool, daemon, 1]),
                shared_daemon: Some(daemon),
            },
        };
        app.terminal_runtimes.insert(terminal, runtime);
        (app, host, peer)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn reparented_daemon_terminal_cannot_place_or_attribute_its_caller() {
        let (mut app, host, mut peer) = caller_on_reparented_daemons_terminal();
        let placement = current_placement(&mut app, &host, &peer);
        let starter = app.verified_pane_starter(Some(&host), Some(&peer));
        assert_eq!((placement, starter), ((host.clone(), false), None));

        peer.placement.shared_daemon = None;
        assert_eq!(current_placement(&mut app, &host, &peer), (host, true));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn shell_nearer_than_shared_daemon_places_caller_despite_inherited_terminal() {
        let (mut app, host, mut peer) = caller_on_reparented_daemons_terminal();
        let ws = &mut app.state.workspaces[0];
        let tab = ws.test_add_tab(Some("caller"));
        let pane = ws.tabs[tab].root_pane;
        app.state.ensure_test_terminals();
        let shell = peer.pid + 2;
        attach_runtime(&mut app, 0, pane, shell);
        let terminal = app.state.workspaces[0].terminal_id(pane).unwrap();
        app.state
            .terminals
            .get_mut(terminal)
            .unwrap()
            .detected_agent = Some(Agent::Pi);
        let actual = app.public_pane_id(0, pane).unwrap();
        peer.placement.ancestry.as_mut().unwrap().insert(1, shell);

        assert_eq!(
            current_placement(&mut app, &host, &peer),
            (actual.clone(), true)
        );
        let starter = app.verified_pane_starter(Some(&host), Some(&peer)).unwrap();
        assert_eq!(
            starter.started_by,
            Some(PaneStartedBy::Pane { pane_id: actual })
        );
    }

    #[tokio::test]
    async fn verified_pane_starter_uses_the_privacy_of_the_callers_agent_pane() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let mut private = Workspace::test_new("private");
        private.mark_private_for_test();
        let private_pane = private.tabs[0].root_pane;
        let ordinary = Workspace::test_new("ordinary");
        let ordinary_pane = ordinary.tabs[0].root_pane;
        app.state.workspaces = vec![private, ordinary];
        app.state.ensure_test_terminals();
        for (index, pane, shell) in [(0, private_pane, 100), (1, ordinary_pane, 200)] {
            attach_runtime(&mut app, index, pane, shell);
            let terminal = app.state.workspaces[index].terminal_id(pane).unwrap();
            app.state
                .terminals
                .get_mut(terminal)
                .unwrap()
                .detected_agent = Some(Agent::Pi);
        }

        let private_id = app.public_pane_id(0, private_pane).unwrap();
        let ordinary_id = app.public_pane_id(1, ordinary_pane).unwrap();
        let starters = |caller: &RequestPeer| {
            [&private_id, &ordinary_id].map(|claim| {
                app.verified_pane_starter(Some(claim), Some(caller))
                    .and_then(|link| link.started_by)
            })
        };
        let ordinary_starter = Some(PaneStartedBy::Pane {
            pane_id: ordinary_id.clone(),
        });
        assert_eq!(
            starters(&peer_descending_from(200)),
            [ordinary_starter.clone(), ordinary_starter]
        );
        assert_eq!(starters(&peer_descending_from(100)), [None, None]);
    }

    #[tokio::test]
    async fn verified_pane_starter_derives_agent_pane_from_peer_when_claimed_pane_fails() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let mut ws = Workspace::test_new("starters");
        ws.test_add_tab(Some("caller"));
        ws.test_add_tab(Some("plain"));
        let pane_b = ws.tabs[0].root_pane;
        let pane_a = ws.tabs[1].root_pane;
        let pane_plain = ws.tabs[2].root_pane;
        app.state.workspaces = vec![ws];
        app.state.ensure_test_terminals();

        attach_runtime(&mut app, 0, pane_b, 100);
        attach_runtime(&mut app, 0, pane_a, 200);
        attach_runtime(&mut app, 0, pane_plain, 300);

        let term_b = app.state.workspaces[0]
            .terminal_id(pane_b)
            .cloned()
            .unwrap();
        let term_a = app.state.workspaces[0]
            .terminal_id(pane_a)
            .cloned()
            .unwrap();
        app.state.terminals.get_mut(&term_b).unwrap().detected_agent = Some(Agent::Pi);
        app.state.terminals.get_mut(&term_a).unwrap().detected_agent = Some(Agent::Codex);

        let public_b = app.public_pane_id(0, pane_b).unwrap();
        let public_a = app.public_pane_id(0, pane_a).unwrap();
        let expected_a = Some(StarterLink {
            started_by: Some(PaneStartedBy::Pane {
                pane_id: public_a.clone(),
            }),
            label: Some("caller".into()),
            claimed_starter: None,
        });

        // Claim matches peer inside agent pane A.
        assert_eq!(
            app.verified_pane_starter(Some(&public_a), Some(&peer_descending_from(200))),
            expected_a
        );
        // Stale claim names another live agent pane B while peer runs in agent pane A.
        assert_eq!(
            app.verified_pane_starter(Some(&public_b), Some(&peer_descending_from(200))),
            expected_a
        );
        // Stale claim names a closed pane while peer runs in agent pane A.
        assert_eq!(
            app.verified_pane_starter(Some("w99:p1"), Some(&peer_descending_from(200))),
            expected_a
        );
        // Stale claim names live agent pane B while peer runs in a plain-shell pane.
        assert_eq!(
            app.verified_pane_starter(Some(&public_b), Some(&peer_descending_from(300))),
            None
        );
        // Forged claim from outside every pane.
        assert_eq!(
            app.verified_pane_starter(Some(&public_b), Some(&peer_descending_from(999))),
            None
        );
        // Unclaimed caller_pane_id (such as --machine routing) never attributes a local pane.
        assert_eq!(
            app.verified_pane_starter(None, Some(&peer_descending_from(200))),
            None
        );
    }
}
