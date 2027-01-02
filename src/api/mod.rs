mod advertised_endpoint;
mod agent_settings;
mod agy_models;
pub(crate) mod attachment;
pub mod client;
pub(crate) mod credentials;
mod event_hub;
mod listing_cache;
pub(crate) mod named_files;
mod pane_history;
pub(crate) mod pane_refs;
mod pi_models;
mod place_lookup;
mod prompt_trail;
pub mod schema;
mod search_sessions;
mod server;
mod server_executable;
mod server_name;
mod server_reach;
mod status;
mod subscriptions;
mod wait;
mod websocket;

pub use advertised_endpoint::SharedAdvertisedEndpoint;
pub(crate) use advertised_endpoint::{declared_advertised_endpoint, normalize_advertised_endpoint};
pub(crate) use agy_models::warm as warm_agy_models;
pub use credentials::SharedCredentialRegistry;
pub use event_hub::EventHub;
pub(crate) use pi_models::warm as warm_pi_models;
pub(crate) use search_sessions::handle_active_session_snapshot;
pub use server::ServerHandle;
pub(crate) use server::{api_method_name, start_server_with_stop_control};
pub(crate) use server_executable::{
    initialize as initialize_server_executable, path_for_pong as server_executable_path,
};
pub(crate) use server_name::resolve_server_name;
pub use server_name::SharedServerName;
pub use server_reach::SharedServerReach;
pub use status::{read_runtime_status_at, RuntimeStatus};
#[cfg(test)]
pub(crate) use websocket::start_websocket_server_with_capabilities;
pub(crate) use websocket::valid_token_chars as valid_websocket_token_chars;
pub use websocket::{start_websocket_server, SharedWebSocketToken, WebSocketServerHandle};

use std::path::PathBuf;

use tokio::sync::mpsc;

use crate::api::schema::Request;

pub const SOCKET_PATH_ENV_VAR: &str = "HERDR_SOCKET_PATH";

/// What this build's API declares it can do, for every listener and every
/// server mode.
///
/// One constructor on purpose: the pong payload is contracted to be
/// identical across transports, and a mode that assembled its own set would
/// under-declare a capability the same binary in fact has — which a client
/// reads as "this server is too old" and acts on.
pub fn server_capabilities() -> crate::api::schema::ServerCapabilities {
    crate::api::schema::ServerCapabilities {
        live_handoff: crate::platform::capabilities().live_handoff,
        password_requests: crate::password_request::SUPPORTED,
        secret_requests: crate::password_request::SUPPORTED,
        sign_in_requests: crate::password_request::SUPPORTED,
        password_keep: crate::password_request::SUPPORTED,
        password_prompts: crate::password_request::SUPPORTED,
        detached_server_daemon: crate::platform::current_process_is_detached_server_daemon(),
        endpoint_protocol_generation: Some(crate::protocol::endpoint::ENDPOINT_PROTOCOL_GENERATION),
        surface_interest: true,
        health_check: true,
        // Only a unix socket whose agent registry opened can offer it; that
        // listener raises it for itself.
        ssh_agent_registration: false,
        input_activity: true,
        send_affirm: true,
        stream_multiplex: true,
        credential_registry: true,
        private_panes: false,
        file_attachments: Some(attachment::file_attachments_capability()),
        named_files: Some(named_files::capability()),
        agent_report_cancelled: true,
        agent_prompt_expectations: true,
        pane_name_keep_verdicts: true,
        turn_index: true,
        agent_settings: true,
        preface: true,
        read_continuity: true,
        read_alternate_screen: true,
        wait_for_output_new_only: true,
        claimed_starters: true,
        pane_pictures: true,
    }
}

/// Live runtime state shared by both API transports.
#[derive(Clone, Default)]
pub struct ApiLiveState {
    pub(crate) private_launcher: private_panes::SharedLauncher,
    pub(crate) auto_close: crate::app::auto_close::SharedStatus,
    pub(crate) named_files: named_files::SharedNamedFiles,
    pub(crate) password_request_record: crate::password_request::Record,
}

pub(crate) fn request_changes_ui(request: &Request) -> bool {
    request.method.operation().changes_ui
}

pub struct ApiRequestMessage {
    pub(crate) caller: Caller,
    pub request: Request,
    pub respond_to: std::sync::mpsc::Sender<String>,
    pub response_write_complete: Option<std::sync::mpsc::Receiver<()>>,
}

/// The process that sent a request over the local socket, read by the
/// server while the connection was open. Never taken from the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestPeer {
    pub pid: u32,
    pub placement: crate::platform::ProcessPlacement,
}

/// Whether a request's sender runs inside a given pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerInPane {
    Inside,
    Outside,
    Unknown,
    /// The sender runs under an agent's shared daemon that itself runs in
    /// the pane. The daemon serves clients in every pane, so the sender may
    /// speak for any of them: its place cannot be told.
    UnderSharedDaemon,
}

impl RequestPeer {
    /// A sender with a controlling terminal is in the pane whose terminal
    /// that is. A sender without one (a hook started detached) is in the
    /// pane whose shell it descends from.
    /// A sender below an agent's shared daemon is never placed by its
    /// parents: the daemon inherited the pane of the client that started it.
    pub fn in_pane(&self, pane_shell_pid: u32, pane_tty: Option<u64>) -> PeerInPane {
        if let (Some(daemon), Some(chain)) =
            (self.placement.shared_daemon, &self.placement.ancestry)
        {
            let daemon_at = chain.iter().position(|&link| link == daemon);
            let shell_at = chain.iter().position(|&link| link == pane_shell_pid);
            if let (Some(daemon_at), Some(shell_at)) = (daemon_at, shell_at) {
                if daemon_at < shell_at {
                    return PeerInPane::UnderSharedDaemon;
                }
            }
        }
        if let (Some(peer_tty), Some(pane_tty)) = (self.placement.tty, pane_tty) {
            return if peer_tty == pane_tty {
                PeerInPane::Inside
            } else {
                PeerInPane::Outside
            };
        }
        match &self.placement.ancestry {
            Some(chain) if chain.contains(&pane_shell_pid) => PeerInPane::Inside,
            Some(_) => PeerInPane::Outside,
            None => PeerInPane::Unknown,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Caller {
    Desk,
    Device { private: bool },
    Local(Option<std::sync::Arc<RequestPeer>>),
}

impl Caller {
    pub(crate) fn sees_private(&self) -> bool {
        matches!(self, Self::Desk | Self::Device { private: true })
    }
}

#[derive(Clone, Debug)]
pub struct ApiRequestSender {
    sender: mpsc::UnboundedSender<ApiRequestMessage>,
    pub(crate) caller: Caller,
}

pub(crate) fn request_channel() -> (ApiRequestSender, mpsc::UnboundedReceiver<ApiRequestMessage>) {
    let (sender, receiver) = mpsc::unbounded_channel();
    (
        ApiRequestSender {
            sender,
            caller: Caller::Local(None),
        },
        receiver,
    )
}

impl ApiRequestSender {
    fn for_caller(&self, caller: Caller) -> Self {
        Self {
            sender: self.sender.clone(),
            caller,
        }
    }

    fn dispatch(
        &self,
        request: Request,
        respond_to: std::sync::mpsc::Sender<String>,
        response_write_complete: Option<std::sync::mpsc::Receiver<()>>,
    ) -> Result<(), mpsc::error::SendError<()>> {
        self.sender
            .send(ApiRequestMessage {
                caller: self.caller.clone(),
                request,
                respond_to,
                response_write_complete,
            })
            .map_err(|_| mpsc::error::SendError(()))
    }
}

pub fn socket_path() -> PathBuf {
    crate::session::active_api_socket_path()
}

#[cfg(test)]
mod tests {
    /// One capability set for every server mode: monolithic mode used to
    /// declare nothing, so a client read the same binary as a server too old
    /// for features it in fact had.
    #[test]
    fn declared_capabilities_cover_the_additive_features() {
        let capabilities = super::server_capabilities();

        assert!(capabilities.credential_registry);
        assert!(capabilities.send_affirm);
        assert!(capabilities.input_activity);
        assert!(capabilities.stream_multiplex);
        assert!(capabilities.agent_report_cancelled);
        assert!(capabilities.agent_prompt_expectations);
        assert!(capabilities.turn_index);
        assert!(capabilities.agent_settings);
        assert!(capabilities.preface);
        assert!(capabilities.read_continuity);
        assert!(capabilities.read_alternate_screen);
        assert_eq!(
            capabilities.named_files,
            Some(super::named_files::capability())
        );
    }

    const PANE_SHELL: u32 = 500;
    const PANE_TTY: u64 = 0x1000_0003;

    fn peer(tty: Option<u64>, ancestry: Option<&[u32]>) -> super::RequestPeer {
        super::RequestPeer {
            pid: 900,
            placement: crate::platform::ProcessPlacement {
                tty,
                ancestry: ancestry.map(<[u32]>::to_vec),
                shared_daemon: None,
            },
        }
    }

    #[test]
    fn a_sender_on_the_pane_terminal_is_inside_the_pane() {
        let sender = peer(Some(PANE_TTY), Some(&[900, 1]));

        assert_eq!(
            sender.in_pane(PANE_SHELL, Some(PANE_TTY)),
            super::PeerInPane::Inside
        );
    }

    /// An agent started from the pane's agent in a detached multiplexer
    /// session runs on that session's terminal and descends from its daemon.
    #[test]
    fn a_sender_on_another_terminal_is_outside_the_pane() {
        let sender = peer(Some(0x1000_0007), Some(&[900, 800, 1]));

        assert_eq!(
            sender.in_pane(PANE_SHELL, Some(PANE_TTY)),
            super::PeerInPane::Outside
        );
    }

    /// A hook started detached has no terminal; its parents still lead back
    /// to the pane's shell through the agent that ran it.
    #[test]
    fn a_sender_without_a_terminal_is_placed_by_its_parents() {
        let hook = peer(None, Some(&[900, 700, 600, PANE_SHELL, 1]));
        let daemon_child = peer(None, Some(&[900, 800, 1]));

        assert_eq!(
            hook.in_pane(PANE_SHELL, Some(PANE_TTY)),
            super::PeerInPane::Inside
        );
        assert_eq!(
            daemon_child.in_pane(PANE_SHELL, Some(PANE_TTY)),
            super::PeerInPane::Outside
        );
    }

    #[test]
    fn a_pane_whose_terminal_is_unknown_places_the_sender_by_its_parents() {
        let inside = peer(Some(PANE_TTY), Some(&[900, PANE_SHELL, 1]));
        let outside = peer(Some(PANE_TTY), Some(&[900, 800, 1]));

        assert_eq!(inside.in_pane(PANE_SHELL, None), super::PeerInPane::Inside);
        assert_eq!(
            outside.in_pane(PANE_SHELL, None),
            super::PeerInPane::Outside
        );
    }

    /// A hook run by an agent's shared daemon descends from the pane whose
    /// agent started the daemon, but the daemon serves every pane (#805).
    #[test]
    fn a_sender_under_a_shared_daemon_in_the_pane_cannot_be_placed() {
        let mut hook = peer(None, Some(&[900, 800, 700, PANE_SHELL, 1]));
        hook.placement.shared_daemon = Some(800);
        let mut daemon_above_the_pane = peer(None, Some(&[900, 700, PANE_SHELL, 800, 1]));
        daemon_above_the_pane.placement.shared_daemon = Some(800);
        let mut on_the_terminal = peer(Some(PANE_TTY), Some(&[900, 800, PANE_SHELL, 1]));
        on_the_terminal.placement.shared_daemon = Some(800);

        assert_eq!(
            hook.in_pane(PANE_SHELL, Some(PANE_TTY)),
            super::PeerInPane::UnderSharedDaemon
        );
        assert_eq!(
            on_the_terminal.in_pane(PANE_SHELL, Some(PANE_TTY)),
            super::PeerInPane::UnderSharedDaemon
        );
        assert_eq!(
            daemon_above_the_pane.in_pane(PANE_SHELL, Some(PANE_TTY)),
            super::PeerInPane::Inside
        );
    }

    #[test]
    fn a_sender_whose_parents_cannot_be_read_is_unknown() {
        let sender = peer(None, None);

        assert_eq!(
            sender.in_pane(PANE_SHELL, Some(PANE_TTY)),
            super::PeerInPane::Unknown
        );
    }
}
pub(crate) mod private_panes;
