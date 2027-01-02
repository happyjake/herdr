use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use interprocess::local_socket::traits::{ListenerExt as _, Stream as _};
use tracing::{debug, error, info, warn};

#[cfg(all(test, unix))]
use std::fs;

use crate::api::schema::{
    ErrorBody, ErrorResponse, Method, Request, ResponseResult, ServerCapabilities, SuccessResponse,
};
use crate::api::subscriptions::ActiveSubscription;
use crate::api::wait::{prompt_agent, wait_for_agent, wait_for_event, wait_for_output};
use crate::api::{request_changes_ui, socket_path, ApiRequestSender, EventHub};
use crate::ipc::{
    bind_local_listener, is_connection_closed_error, local_stream_peer_closed,
    poll_local_stream_read, remove_socket_file_if_owned, set_local_stream_polling,
    socket_file_identity, LocalStream, LocalStreamRead, SocketFileIdentity,
};
use crate::password_request::{wipe, SecretBytes};
use crate::server::shutdown::{ServerStop, ShutdownReason};

mod password_requests;
pub(super) use password_requests::parse_websocket_request;
#[cfg(test)]
mod subscription_socket_tests;

const SOCKET_PERMISSION_MODE: u32 = 0o600;
pub(super) const CONNECTION_POLL_INTERVAL: Duration = Duration::from_millis(100);
pub(super) const APP_RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const INITIAL_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const MAX_INITIAL_REQUEST_BYTES: usize = 1024 * 1024;
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);

/// One accepted API client connection, independent of how its bytes travel.
///
/// The Unix socket frames messages as JSON lines; the WebSocket transport
/// frames them as one JSON message per text frame. Everything above framing
/// (request dispatch, subscription streaming, wait loops) is shared through
/// this trait.
pub(super) trait ApiTransport {
    fn caller(&self) -> &super::Caller {
        &super::Caller::Local(None)
    }
    fn serve_launcher(
        &mut self,
        request: Request,
        launcher: &super::private_panes::SharedLauncher,
        api: &ApiRequestSender,
        credentials: &super::credentials::CredentialContext,
        stop: Option<&ServerStop>,
    ) -> io::Result<()>
    where
        Self: Sized,
    {
        let id = request.id.clone();
        let method = api_method_name(&request.method);
        let changes_ui = request_changes_ui(&request);
        let reply = launcher.serve(request, self, api, credentials, stop)?;
        write_and_log_response(self, &reply, &id, method, changes_ui)
    }

    /// Write one JSON API message to the client.
    fn write_message(&mut self, message: &str) -> std::io::Result<()>;

    /// Non-blocking pump, called between stream ticks: service whatever the
    /// client sent while a stream was running and report whether the peer is
    /// still there.
    ///
    /// What "whatever the client sent" means is the transport's call. The
    /// Unix socket cannot multiplex — its stream *is* the connection — so any
    /// readable payload counts as the client forfeiting it. A WebSocket is a
    /// message channel, so it answers interleaved requests in place and keeps
    /// the stream alive.
    fn pump_inbound(&mut self) -> std::io::Result<PeerState>;

    fn can_publish_private_spawn(&mut self) -> std::io::Result<bool> {
        // Local requests carry their socket hangup check through to publication.
        Ok(true)
    }

    /// Optional local-process diagnostics for a direct stop request.
    /// Remote transports have no local process identity to report.
    fn peer_description(&self) -> Option<String> {
        None
    }

    /// A subscription served on this connection fell behind the event
    /// history and was told so with `events_lost`. Its stream is over; the
    /// Unix socket ends with it, and a transport that multiplexes decides
    /// what else ends.
    fn note_events_lost(&mut self) {}
}

/// Whether a connection's peer is still around after a [`ApiTransport::pump_inbound`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PeerState {
    Alive,
    Gone,
}

impl ApiTransport for LocalStream {
    fn peer_description(&self) -> Option<String> {
        crate::platform::local_stream_peer_description(self)
    }

    fn write_message(&mut self, message: &str) -> std::io::Result<()> {
        write_text_line(self, message)
    }

    fn pump_inbound(&mut self) -> std::io::Result<PeerState> {
        if local_stream_peer_closed(self)? {
            Ok(PeerState::Gone)
        } else {
            Ok(PeerState::Alive)
        }
    }
}

pub struct ServerHandle {
    _thread: std::thread::JoinHandle<()>,
    path: PathBuf,
    identity: SocketFileIdentity,
    running: Arc<AtomicBool>,
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);

        if let Err(err) = self.remove_socket_file_if_owned() {
            if err.kind() != std::io::ErrorKind::NotFound {
                warn!(path = %self.path.display(), err = %err, "failed to remove api socket on shutdown");
            }
        }
    }
}

impl ServerHandle {
    pub(crate) fn remove_socket_file_if_owned(&self) -> std::io::Result<()> {
        remove_socket_file_if_owned(&self.path, &self.identity)
    }
}

pub(crate) fn start_server_with_stop_control(
    api_tx: ApiRequestSender,
    event_hub: EventHub,
    server_stop: ServerStop,
    server_name: crate::api::SharedServerName,
    server_reach: crate::api::SharedServerReach,
    advertised_endpoint: crate::api::SharedAdvertisedEndpoint,
    live: crate::api::ApiLiveState,
) -> std::io::Result<ServerHandle> {
    start_server_inner(
        api_tx,
        event_hub,
        crate::api::credentials::process_registry(),
        Some(crate::api::server_capabilities()),
        Some(server_stop),
        server_name,
        server_reach,
        advertised_endpoint,
        live,
    )
}

fn start_server_inner(
    api_tx: ApiRequestSender,
    event_hub: EventHub,
    credentials: crate::api::SharedCredentialRegistry,
    mut capabilities: Option<ServerCapabilities>,
    server_stop: Option<ServerStop>,
    server_name: crate::api::SharedServerName,
    server_reach: crate::api::SharedServerReach,
    advertised_endpoint: crate::api::SharedAdvertisedEndpoint,
    live: crate::api::ApiLiveState,
) -> std::io::Result<ServerHandle> {
    let path = socket_path();
    prepare_socket_path(&path)?;

    let listener = bind_local_listener(&path)?;
    restrict_socket_permissions(&path)?;
    let identity = socket_file_identity(&path)?;
    info!(path = %path.display(), "api server listening");
    crate::api::attachment::spawn_ttl_sweeper();

    #[cfg(unix)]
    let ssh_agents = match crate::platform::ssh_agent::SshAgentRegistry::new(
        crate::platform::ssh_agent::socket_path(),
        std::env::var_os("SSH_AUTH_SOCK").map(PathBuf::from),
    ) {
        Ok(registry) => Some(registry),
        Err(error) => {
            warn!(%error, "SSH agent refresh unavailable; retaining inherited pane environment");
            None
        }
    };

    if let Some(capabilities) = capabilities.as_mut() {
        capabilities.ssh_agent_registration = {
            #[cfg(unix)]
            {
                ssh_agents.is_some()
            }
            #[cfg(not(unix))]
            {
                false
            }
        };
    }

    let running = Arc::new(AtomicBool::new(true));
    let listener_running = Arc::clone(&running);
    let spawned = crate::thread_spawn::spawn_named("herdr-api-accept", move || {
        run_accept_loop(
            listener.incoming(),
            &listener_running,
            ACCEPT_ERROR_BACKOFF,
            |stream| {
                let api_tx = api_tx.clone();
                let event_hub = event_hub.clone();
                let capabilities = capabilities.clone();
                let server_stop = server_stop.clone();
                let server_name = server_name.clone();
                let server_reach = server_reach.clone();
                let advertised_endpoint = advertised_endpoint.clone();
                let live = live.clone();
                // Local socket ownership grants managing authority unless the
                // request explicitly selects a registry credential.
                let credentials =
                    crate::api::credentials::CredentialContext::local_socket(credentials.clone());
                let connection_running = Arc::clone(&listener_running);
                #[cfg(unix)]
                let ssh_agents = ssh_agents.clone();
                spawn_connection_handler(move || {
                    if let Err(err) = handle_connection_with_stop(
                        stream,
                        &api_tx,
                        &event_hub,
                        &connection_running,
                        capabilities,
                        server_stop.as_ref(),
                        #[cfg(unix)]
                        ssh_agents.as_ref(),
                        &server_name,
                        &server_reach,
                        &advertised_endpoint,
                        &live,
                        &credentials,
                    ) {
                        warn!(err = %err, "api connection failed");
                    }
                });
            },
        );
        debug!("api server thread exiting");
    });
    let thread = match spawned {
        Ok(thread) => thread,
        Err(err) => {
            // No ServerHandle owns the socket yet, so its Drop cleanup won't run.
            let _ = remove_socket_file_if_owned(&path, &identity);
            return Err(err);
        }
    };

    Ok(ServerHandle {
        _thread: thread,
        path,
        identity,
        running,
    })
}

/// Starts one connection's worker. When the OS refuses a thread, only this
/// connection is dropped; the accept loop keeps serving.
fn spawn_connection_handler(work: impl FnOnce() + Send + 'static) {
    if let Err(err) = crate::thread_spawn::spawn_named("herdr-api-conn", work) {
        warn!(err = %err, "failed to spawn api connection thread; dropping connection");
    }
}

fn run_accept_loop<S>(
    incoming: impl IntoIterator<Item = io::Result<S>>,
    running: &AtomicBool,
    error_backoff: Duration,
    mut handle: impl FnMut(S),
) {
    let mut consecutive_errors = 0_u64;
    for stream in incoming {
        match stream {
            Ok(stream) => {
                if consecutive_errors > 0 {
                    info!(consecutive_errors, "api listener accept recovered");
                    consecutive_errors = 0;
                }
                handle(stream);
            }
            Err(err) => {
                if !running.load(Ordering::Relaxed) {
                    break;
                }
                // Accept errors such as ECONNABORTED or EMFILE are transient;
                // exiting would leave the socket file with no listener.
                if consecutive_errors == 0 {
                    error!(err = %err, "api listener accept failed; retrying");
                }
                consecutive_errors = consecutive_errors.saturating_add(1);
                std::thread::sleep(error_backoff);
                if !running.load(Ordering::Relaxed) {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod accept_loop_tests {
    use super::*;

    fn accept_error() -> io::Result<u32> {
        Err(io::Error::other("transient accept failure"))
    }

    #[test]
    fn keeps_serving_after_repeated_errors() {
        let running = AtomicBool::new(true);
        let mut handled = Vec::new();

        run_accept_loop(
            [Ok(1), accept_error(), accept_error(), Ok(2)],
            &running,
            Duration::ZERO,
            |stream| handled.push(stream),
        );

        assert_eq!(handled, vec![1, 2]);
    }

    #[test]
    fn keeps_serving_after_connection_thread_spawn_fails() {
        let running = AtomicBool::new(true);
        let (tx, rx) = std::sync::mpsc::channel();

        crate::thread_spawn::test_hook::fail_next_spawns(1);
        run_accept_loop([Ok(1), Ok(2)], &running, Duration::ZERO, |stream| {
            let tx = tx.clone();
            spawn_connection_handler(move || tx.send(stream).unwrap());
        });
        drop(tx);

        assert_eq!(rx.iter().collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn exits_when_shutdown_happens_while_errors_continue() {
        let running = AtomicBool::new(true);
        let mut attempts = 0;
        let incoming = std::iter::from_fn(|| {
            attempts += 1;
            if attempts == 3 {
                running.store(false, Ordering::Relaxed);
            }
            Some(accept_error())
        });

        run_accept_loop(incoming, &running, Duration::ZERO, |_| {
            panic!("no connection should be handled")
        });

        assert_eq!(attempts, 3);
    }
}

fn known_request_error(
    line: &str,
    id: Option<&str>,
    caller: &super::Caller,
) -> Option<ErrorResponse> {
    #[derive(serde::Deserialize)]
    struct RequestMethod {
        method: String,
    }

    let envelope = serde_json::from_str::<RequestMethod>(line).ok()?;
    let method = envelope.method.as_str();
    if let Some(message) = super::private_panes::invalid_request_message(method) {
        if !caller.sees_private() {
            return Some(super::private_panes::unavailable_error(
                id.unwrap_or_default().into(),
            ));
        }
        return Some(ErrorResponse {
            id: id.unwrap_or_default().into(),
            error: ErrorBody {
                code: "invalid_request".into(),
                message: message.into(),
            },
        });
    }
    let id = id?;
    if !matches!(
        method,
        "pane.graphics.info" | "pane.graphics.set" | "pane.graphics.clear" | "pane.graphics.stream"
    ) {
        return None;
    }

    Some(ErrorResponse {
        id: id.into(),
        error: ErrorBody {
            code: "unknown_method".into(),
            message: format!("unknown method: {method}"),
        },
    })
}

fn prepare_socket_path(path: &Path) -> std::io::Result<()> {
    crate::ipc::prepare_socket_path(path, |path| {
        format!(
            "herdr is already running (socket busy at {})",
            path.display()
        )
    })
}

fn restrict_socket_permissions(path: &Path) -> std::io::Result<()> {
    crate::ipc::restrict_socket_permissions(path, SOCKET_PERMISSION_MODE)
}

#[cfg(test)]
fn handle_connection(
    stream: LocalStream,
    api_tx: &ApiRequestSender,
    event_hub: &EventHub,
    running: &Arc<AtomicBool>,
    capabilities: Option<ServerCapabilities>,
) -> std::io::Result<()> {
    handle_connection_with_stop(
        stream,
        api_tx,
        event_hub,
        running,
        capabilities,
        None,
        #[cfg(unix)]
        None,
        &crate::api::SharedServerName::new("test".to_string()),
        &crate::api::SharedServerReach::from_config(&crate::config::WebSocketApiConfig::default()),
        &crate::api::SharedAdvertisedEndpoint::from_config(
            &crate::config::WebSocketApiConfig::default(),
        ),
        &crate::api::ApiLiveState::default(),
        &crate::api::credentials::CredentialContext::local_socket(
            crate::api::credentials::SharedCredentialRegistry::open(
                crate::api::credentials::test_registry_path("socket"),
            ),
        ),
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_connection_with_stop(
    mut stream: LocalStream,
    api_tx: &ApiRequestSender,
    event_hub: &EventHub,
    running: &Arc<AtomicBool>,
    capabilities: Option<ServerCapabilities>,
    server_stop: Option<&ServerStop>,
    #[cfg(unix)] ssh_agents: Option<&crate::platform::ssh_agent::SshAgentRegistry>,
    server_name: &crate::api::SharedServerName,
    server_reach: &crate::api::SharedServerReach,
    advertised_endpoint: &crate::api::SharedAdvertisedEndpoint,
    live: &crate::api::ApiLiveState,
    credentials: &crate::api::credentials::CredentialContext,
) -> std::io::Result<()> {
    if let Err(err) = stream.set_send_timeout(Some(STREAM_WRITE_TIMEOUT)) {
        debug!(err = %err, "api connection write timeout unavailable");
    }

    let Some(line) = read_initial_request_line(&mut stream)? else {
        return Ok(());
    };

    let Some(mut request) = password_requests::parse_local_request(&mut stream, line, api_tx)?
    else {
        return Ok(());
    };
    if refuse_request(
        &mut stream,
        &mut request,
        server_reach,
        event_hub,
        credentials,
    )? {
        return Ok(());
    }
    let scoped = attach_request_peer(&mut request.method, &stream)
        .map(|peer| api_tx.for_caller(super::Caller::Local(Some(Arc::new(peer)))));
    let api_tx = scoped.as_ref().unwrap_or(api_tx);

    // An SSH agent registration lives exactly as long as this local
    // connection, so it needs the owned local stream and stays outside the
    // transport-generic dispatch core.
    match request.method {
        #[cfg(unix)]
        Method::ServerSshAgentRegister(params) => {
            serve_ssh_agent_registration(stream, request.id, params, running, ssh_agents)
        }
        method_body => handle_parsed_request(
            Request {
                id: request.id,
                method: method_body,
            },
            &mut stream,
            api_tx,
            event_hub,
            running,
            capabilities,
            server_stop,
            server_name,
            server_reach,
            advertised_endpoint,
            live,
            credentials,
        ),
    }
}

/// Pane lookup, agent lifecycle reports and create attribution depend on where the sender
/// runs. Read the sender while it is connected:
/// it may exit as soon as it has its answer.
fn attach_request_peer(method: &mut Method, stream: &LocalStream) -> Option<super::RequestPeer> {
    // The first child can report as soon as it starts, before the app publishes its workspace.
    let private_report = method.operation().privacy
        == super::schema::operations::Privacy::OwnReport
        && super::private_panes::live();
    let slot = match method {
        Method::TabCreate(params) => Some(&mut params.peer),
        Method::PaneSplit(params) => Some(&mut params.peer),
        Method::PaneCurrent(params) => Some(&mut params.peer),
        Method::WorkspaceCreate(params) => Some(&mut params.peer),
        Method::WorktreeCreate(params) => Some(&mut params.peer),
        Method::PaneReportAgent(params) => Some(&mut params.peer),
        Method::PaneReportAgentSession(params) => Some(&mut params.peer),
        _ if private_report => None,
        _ => return None,
    };
    let peer = crate::ipc::local_stream_peer_pid(stream).and_then(|pid| {
        crate::platform::process_placement(pid)
            .map(|placement| crate::api::RequestPeer { pid, placement })
    });
    if let Some(slot) = slot {
        if !private_report {
            *slot = peer;
            return None;
        }
        *slot = peer.clone();
    }
    peer
}

#[cfg(unix)]
fn serve_ssh_agent_registration(
    mut stream: LocalStream,
    request_id: String,
    params: crate::api::schema::ServerSshAgentRegisterParams,
    running: &Arc<AtomicBool>,
    ssh_agents: Option<&crate::platform::ssh_agent::SshAgentRegistry>,
) -> std::io::Result<()> {
    crate::logging::api_request_started(&request_id, "server.ssh_agent.register", false);
    let lease = ssh_agents
        .ok_or_else(|| io::Error::other("SSH agent registration is unavailable"))
        .and_then(|registry| registry.register(PathBuf::from(params.socket_path)));
    let lease = match lease {
        Ok(lease) => lease,
        Err(error) => {
            return write_message_allow_disconnect(
                &mut stream,
                &error_response_json(
                    request_id,
                    if error.kind() == io::ErrorKind::InvalidInput {
                        "invalid_ssh_agent"
                    } else {
                        "ssh_agent_unavailable"
                    },
                    error.to_string(),
                ),
            )
        }
    };
    write_json_message(
        &mut stream,
        &SuccessResponse {
            id: request_id,
            result: ResponseResult::Ok {},
        },
    )?;
    set_local_stream_polling(&mut stream, true)?;
    let mut byte = [0];
    while running.load(Ordering::Relaxed) {
        match poll_local_stream_read(&mut stream, &mut byte)? {
            LocalStreamRead::Pending => {
                // SSH can unlink an inherited socket after its bridge's lease closes.
                lease.refresh()?;
                std::thread::sleep(CONNECTION_POLL_INTERVAL);
            }
            _ => break,
        }
    }
    Ok(())
}

/// Parse one API request from raw message text. Empty text is skipped
/// silently; malformed JSON gets an `invalid_request` error message written
/// to the client. Both yield `Ok(None)` — how the connection continues
/// afterwards is the transport's call.
fn parse_api_request<T: ApiTransport>(
    transport: &mut T,
    text: &str,
) -> std::io::Result<Option<Request>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }

    match serde_json::from_str::<Request>(text) {
        Ok(request) => Ok(Some(request)),
        Err(request_error) => {
            // Recover correlation without relaxing typed request validation or accepting
            // ambiguous duplicate IDs. Invalid JSON and non-string IDs stay uncorrelated.
            #[derive(serde::Deserialize)]
            struct RequestId {
                id: String,
            }
            let id = if text.starts_with('{') {
                serde_json::from_str::<RequestId>(text)
                    .ok()
                    .map(|request| request.id)
            } else {
                None
            };
            let response = known_request_error(text, id.as_deref(), transport.caller())
                .unwrap_or_else(|| ErrorResponse {
                    id: id.unwrap_or_default(),
                    error: ErrorBody {
                        code: "invalid_request".into(),
                        message: format!("invalid request: {request_error}"),
                    },
                });
            write_json_message_allow_disconnect(transport, &response)?;
            Ok(None)
        }
    }
}

/// Resolve all targets before checking visibility or scheduling any operation.
pub(super) fn refuse_request<T: ApiTransport>(
    transport: &mut T,
    request: &mut Request,
    reach: &crate::api::SharedServerReach,
    hub: &EventHub,
    credentials: &crate::api::credentials::CredentialContext,
) -> std::io::Result<bool> {
    let refusal = if let Err(error) = super::pane_refs::resolve(&mut request.method, Some(reach)) {
        error_response_json(request.id.clone(), &error.code, error.message)
    } else if transport.caller().sees_private() {
        return Ok(false);
    } else if super::private_panes::is_launcher_request(&request.method) {
        super::private_panes::unavailable(request.id.clone())
    } else {
        let target = match &request.method {
            Method::AttachmentBegin(params) => params.for_pane.as_deref(),
            Method::AttachmentCreate(params) => params.for_pane.as_deref(),
            _ => None,
        };
        if !target.is_some_and(|pane| hub.private_upload_target(pane)) {
            return Ok(false);
        }
        error_response_json(
            request.id.clone(),
            "pane_not_found",
            "Pane not found.".into(),
        )
    };
    let method = api_method_name(&request.method);
    let changes_ui = request_changes_ui(request);
    crate::logging::api_request_started(&request.id, method, changes_ui);
    let revoked = credentials.revocation_refusal(&request.id);
    write_and_log_response(
        transport,
        revoked.as_deref().unwrap_or(&refusal),
        &request.id,
        method,
        changes_ui,
    )?;
    if revoked.is_some() {
        return Err(std::io::ErrorKind::ConnectionAborted.into());
    }
    Ok(true)
}

// Both transports pass their shared declaration slots explicitly so hello
// metadata uses the same live values on ordinary and multiplexed requests.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_parsed_request<T: ApiTransport>(
    request: Request,
    transport: &mut T,
    api_tx: &ApiRequestSender,
    event_hub: &EventHub,
    running: &Arc<AtomicBool>,
    capabilities: Option<ServerCapabilities>,
    server_stop: Option<&ServerStop>,
    server_name: &crate::api::SharedServerName,
    server_reach: &crate::api::SharedServerReach,
    advertised_endpoint: &crate::api::SharedAdvertisedEndpoint,
    live: &crate::api::ApiLiveState,
    credentials: &crate::api::credentials::CredentialContext,
) -> std::io::Result<()> {
    let request_id = request.id.clone();
    let method = api_method_name(&request.method);
    let changes_ui = request_changes_ui(&request);
    crate::logging::api_request_started(&request_id, method, changes_ui);

    // A credential revoked while this connection was open loses its access
    // here, on its very next request, rather than at its next handshake.
    if let Some(refusal) = credentials.revocation_refusal(&request_id) {
        return write_and_log_response(transport, &refusal, &request_id, method, changes_ui);
    }

    match request.method {
        Method::ServerSshAgentRegister(_) => {
            // Served at the connection layer for the local socket, where the
            // registration lasts as long as the connection; other transports
            // cannot hold that lease.
            write_and_log_response(
                transport,
                &ssh_agent_unsupported_response(&request_id),
                &request_id,
                method,
                changes_ui,
            )
        }
        Method::EventsSubscribe(params) => {
            let result = stream_subscriptions(
                transport,
                request_id.clone(),
                params,
                api_tx,
                &event_hub.for_caller(&api_tx.caller),
                running,
            );
            match &result {
                Ok(()) => crate::logging::api_request_completed(
                    &request_id,
                    method,
                    "stream_closed",
                    changes_ui,
                ),
                Err(err) => {
                    crate::logging::api_request_failed(&request_id, method, &err.to_string())
                }
            }
            result
        }
        Method::EventsWait(params) => {
            let response = wait_for_event(
                request_id.clone(),
                params,
                transport,
                api_tx,
                &event_hub.for_caller(&api_tx.caller),
                running,
            )?;
            finish_wait_response(transport, response, &request_id, method, changes_ui)
        }
        Method::AgentPrompt(params) => {
            if params.has_expectations()
                && capabilities
                    .as_ref()
                    .is_some_and(|caps| !caps.agent_prompt_expectations)
            {
                let response = error_response_json(
                    request_id.clone(),
                    "protocol_mismatch",
                    "server does not support conditional agent prompt expectations (missing capability agent_prompt_expectations)".into(),
                );
                return write_and_log_response(
                    transport,
                    &response,
                    &request_id,
                    method,
                    changes_ui,
                );
            }
            let response = prompt_agent(
                request_id.clone(),
                params,
                transport,
                api_tx,
                &event_hub.for_caller(&api_tx.caller),
                running,
            )?;
            finish_wait_response(transport, response, &request_id, method, changes_ui)
        }
        Method::AgentWait(params) => {
            let response = wait_for_agent(
                request_id.clone(),
                params,
                transport,
                api_tx,
                &event_hub.for_caller(&api_tx.caller),
                running,
            )?;
            finish_wait_response(transport, response, &request_id, method, changes_ui)
        }
        Method::PaneWaitForOutput(params) => {
            let response = wait_for_output(request_id.clone(), params, transport, api_tx, running)?;
            finish_wait_response(transport, response, &request_id, method, changes_ui)
        }
        method_body => serve_simple_request(
            Request {
                id: request_id,
                method: method_body,
            },
            transport,
            api_tx,
            capabilities,
            server_stop,
            server_name,
            server_reach,
            advertised_endpoint,
            live,
            credentials,
        ),
    }
}

/// Write one response and record how it went. Every non-streaming answer ends
/// here, so a request is never logged as completed without being written.
pub(super) fn write_and_log_response<T: ApiTransport>(
    transport: &mut T,
    response: &str,
    request_id: &str,
    method: &'static str,
    changes_ui: bool,
) -> std::io::Result<()> {
    let result = write_message_allow_disconnect(transport, response);
    match &result {
        Ok(()) => crate::logging::api_request_completed(
            request_id,
            method,
            api_response_outcome(response),
            changes_ui,
        ),
        Err(err) => crate::logging::api_request_failed(request_id, method, &err.to_string()),
    }
    result
}

fn ssh_agent_unsupported_response(request_id: &str) -> String {
    error_response_json(
        request_id.to_string(),
        "unsupported_transport",
        "server.ssh_agent.register requires a dedicated local socket connection".into(),
    )
}

/// Dispatch one non-streaming request and write its response.
fn serve_simple_request<T: ApiTransport>(
    request: Request,
    transport: &mut T,
    api_tx: &ApiRequestSender,
    capabilities: Option<ServerCapabilities>,
    server_stop: Option<&ServerStop>,
    server_name: &crate::api::SharedServerName,
    server_reach: &crate::api::SharedServerReach,
    advertised_endpoint: &crate::api::SharedAdvertisedEndpoint,
    live: &crate::api::ApiLiveState,
    credentials: &crate::api::credentials::CredentialContext,
) -> std::io::Result<()> {
    let request_id = request.id.clone();
    let method = api_method_name(&request.method);
    let changes_ui = request_changes_ui(&request);
    if super::private_panes::is_launcher_request(&request.method) {
        return transport.serve_launcher(
            request,
            &live.private_launcher,
            api_tx,
            credentials,
            server_stop,
        );
    }
    let (response_write_tx, response_write_rx) = std::sync::mpsc::channel();
    let stop_caller = matches!(&request.method, Method::ServerStop(_))
        .then(|| transport.peer_description())
        .flatten();
    let response = handle_request(
        request,
        api_tx,
        capabilities,
        server_stop,
        stop_caller,
        Some(response_write_rx),
        server_name,
        server_reach,
        advertised_endpoint,
        live,
        credentials,
    );
    let result = write_and_log_response(transport, &response, &request_id, method, changes_ui);
    let _ = response_write_tx.send(());
    result
}

/// Serve a request that arrived while this connection was already streaming.
///
/// Only transports that can multiplex call this. The connection thread is
/// committed to the stream it is already running, so a request that would
/// start a second stream is refused out loud rather than queued or dropped —
/// silence is what made a swallowed request indistinguishable from a healthy
/// idle connection.
pub(super) fn serve_interleaved_request<T: ApiTransport>(
    transport: &mut T,
    request: Request,
    api_tx: &ApiRequestSender,
    capabilities: Option<ServerCapabilities>,
    server_stop: Option<&ServerStop>,
    server_name: &crate::api::SharedServerName,
    server_reach: &crate::api::SharedServerReach,
    advertised_endpoint: &crate::api::SharedAdvertisedEndpoint,
    live: &crate::api::ApiLiveState,
    credentials: &crate::api::credentials::CredentialContext,
) -> std::io::Result<()> {
    let request_id = request.id.clone();
    let method = api_method_name(&request.method);
    let changes_ui = request_changes_ui(&request);
    crate::logging::api_request_started(&request_id, method, changes_ui);

    if let Some(refusal) = credentials.revocation_refusal(&request_id) {
        return write_and_log_response(transport, &refusal, &request_id, method, changes_ui);
    }

    // A transport that multiplexes is by definition not a dedicated local
    // socket, so this answer matches what the same request gets between
    // requests rather than inventing a timing-dependent second one.
    if matches!(request.method, Method::ServerSshAgentRegister(_)) {
        let response = ssh_agent_unsupported_response(&request_id);
        return write_and_log_response(transport, &response, &request_id, method, changes_ui);
    }

    if method_starts_a_stream(&request.method) {
        let response = error_response_json(
            request_id.clone(),
            "stream_busy",
            format!(
                "{method} needs its own connection; this connection is already serving a stream"
            ),
        );
        return write_and_log_response(transport, &response, &request_id, method, changes_ui);
    }

    serve_simple_request(
        request,
        transport,
        api_tx,
        capabilities,
        server_stop,
        server_name,
        server_reach,
        advertised_endpoint,
        live,
        credentials,
    )
}

/// Methods that take over the connection until the client goes away, and so
/// cannot be served alongside a stream that is already running on it.
fn method_starts_a_stream(method: &Method) -> bool {
    matches!(
        method,
        Method::EventsSubscribe(_)
            | Method::EventsWait(_)
            | Method::AgentPrompt(_)
            | Method::AgentWait(_)
            | Method::PaneWaitForOutput(_)
    )
}

fn finish_wait_response<T: ApiTransport>(
    transport: &mut T,
    response: Option<String>,
    request_id: &str,
    method: &'static str,
    changes_ui: bool,
) -> std::io::Result<()> {
    let Some(response) = response else {
        crate::logging::api_request_completed(
            request_id,
            method,
            "client_disconnected",
            changes_ui,
        );
        return Ok(());
    };
    let result = write_message_allow_disconnect(transport, &response);
    match &result {
        Ok(()) => crate::logging::api_request_completed(
            request_id,
            method,
            api_response_outcome(&response),
            changes_ui,
        ),
        Err(err) => crate::logging::api_request_failed(request_id, method, &err.to_string()),
    }
    result
}

fn handle_request(
    request: Request,
    api_tx: &ApiRequestSender,
    capabilities: Option<ServerCapabilities>,
    server_stop: Option<&ServerStop>,
    stop_caller: Option<String>,
    response_write_complete: Option<std::sync::mpsc::Receiver<()>>,
    server_name: &crate::api::SharedServerName,
    server_reach: &crate::api::SharedServerReach,
    advertised_endpoint: &crate::api::SharedAdvertisedEndpoint,
    live: &crate::api::ApiLiveState,
    credentials: &crate::api::credentials::CredentialContext,
) -> String {
    // Declarations and runtime facts are read per request, so config
    // reloads and the running process are reflected on every transport.
    if matches!(&request.method, Method::Ping(_)) {
        let mut capabilities = capabilities;
        if let Some(capabilities) = capabilities.as_mut() {
            capabilities.private_panes = live.private_launcher.config().program().is_some();
            if !live.named_files.enabled() {
                capabilities.named_files = None;
            } else if let Some(named_files) = &mut capabilities.named_files {
                named_files.max_bytes = live.named_files.max_export_bytes();
                named_files.ticket_ttl_ms = live.named_files.ticket_ttl_ms();
            }
        }
        return serde_json::to_string(&SuccessResponse {
            id: request.id,
            result: ResponseResult::Pong {
                version: crate::build_info::version(),
                protocol: crate::protocol::PROTOCOL_VERSION,
                build_committed_at: crate::build_info::committed_at(),
                capabilities,
                name: Some(server_name.current()),
                reach: server_reach.current(),
                advertised_endpoint: advertised_endpoint.current(),
                session: crate::session::active_name_for_api_socket(),
                exe: crate::api::server_executable::path_for_pong(),
                auto_close: live.auto_close.current_for(&api_tx.caller),
            },
        })
        .unwrap_or_else(|_| {
            r#"{"id":"","error":{"code":"internal_error","message":"failed to encode response"}}"#
                .to_string()
        });
    }

    if matches!(&request.method, Method::ClientShellSurfaceSet(_)) {
        return error_response_json(
            request.id,
            "connection_local_only",
            "client_shell.surface.set is only available through a client shell endpoint".into(),
        );
    }

    if matches!(&request.method, Method::AgentPrompt(params) if params.has_expectations())
        && capabilities
            .as_ref()
            .is_some_and(|caps| !caps.agent_prompt_expectations)
    {
        return error_response_json(
            request.id,
            "protocol_mismatch",
            "server does not support conditional agent prompt expectations (missing capability agent_prompt_expectations)".into(),
        );
    }

    if matches!(&request.method, Method::ServerStop(_)) {
        if let Some(server_stop) = server_stop {
            server_stop.request(ShutdownReason::ApiStop {
                caller: stop_caller,
            });
            return serde_json::to_string(&SuccessResponse {
                id: request.id,
                result: ResponseResult::Ok {},
            })
            .unwrap_or_else(|_| "{}".to_string());
        }
    } else if server_stop.is_some_and(ServerStop::is_requested) {
        return error_response_json(
            request.id,
            "server_unavailable",
            "server is shutting down".into(),
        );
    }

    let unsupported = match &request.method {
        Method::PaneFileStat(params) => Some((&params.pane_id, &params.file_id)),
        Method::PaneFileBytes(params) => Some((&params.pane_id, &params.file_id)),
        Method::PaneFileInfo(params) => Some((&params.pane_id, &params.file_id)),
        Method::PaneFileEntries(params) => Some((&params.pane_id, &params.file_id)),
        Method::PaneFileTicket(params) => Some((&params.pane_id, &params.file_id)),
        Method::PaneFileRelated(params) => Some((&params.pane_id, &params.file_id)),
        Method::PaneFileHistory(params) => Some((&params.pane_id, &params.file_id)),
        Method::PaneLineChange(params) => Some((&params.pane_id, &params.file_id)),
        Method::PaneNameFind(params) => Some((&params.pane_id, &params.file_id)),
        _ => None,
    };
    let never_an_entry = match &request.method {
        Method::PaneFileLinks(params) => Some(&params.file_id),
        Method::PaneFileRelated(params) => Some(&params.file_id),
        Method::PaneFileHistory(params) => Some(&params.file_id),
        Method::PaneLineChange(params) => Some(&params.file_id),
        Method::PaneCommitChange(params) => Some(&params.file_id),
        Method::PaneNameFind(params) => Some(&params.file_id),
        _ => None,
    };
    if never_an_entry.is_some_and(|id| super::named_files::is_entry(id)) {
        return super::named_files::unsupported_entry(request.id, &live.named_files);
    }
    if let Some((pane, file)) =
        unsupported.filter(|(_, file)| super::named_files::is_commit_file(file))
    {
        return super::named_files::unsupported_commit_file(
            request.id,
            pane.clone(),
            file.clone(),
            api_tx,
            &live.named_files,
        );
    }
    match request.method {
        method if super::attachment::scoped::requires_pane(&method) => {
            super::attachment::scoped::serve(
                Request {
                    id: request.id,
                    method,
                },
                api_tx,
            )
        }
        Method::PasswordRequestRecord(params) => {
            password_requests::read_record(request.id, params, &live.password_request_record)
        }
        Method::PaneRead(params)
            if (cfg!(unix) || params.named_files) && live.named_files.enabled() =>
        {
            super::named_files::handle_read(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneFiles(params) => {
            super::named_files::handle_files(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneChanges(params) => {
            super::named_files::handle_changes(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneChangeOpen(params) => {
            super::named_files::handle_change_open(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneChangeHunks(params) => {
            super::named_files::handle_change_hunks(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneCheckouts(params) => {
            super::named_files::handle_checkouts(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneWork(params) => {
            super::named_files::handle_work(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneWorkSearch(params) => {
            super::named_files::handle_work_search(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneCommits(params) => {
            super::named_files::handle_commits(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneNamedCommits(params) => {
            super::named_files::handle_named_commits(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneCommitCard(params) => {
            super::named_files::handle_commit_card(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneCommitFiles(params) => {
            super::named_files::handle_commit_files(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneCommitChange(params) => {
            super::named_files::handle_commit_change(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneLineChange(params) => {
            super::named_files::handle_line_change(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneFileHistory(params) => {
            super::named_files::handle_file_history(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneNameFind(params) => {
            super::named_files::handle_name_find(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneFileLinks(params) => {
            super::named_files::links::handle(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneFileOpen(params) if super::named_files::is_commit_file(&params.file_id) => {
            super::named_files::handle_commit_open(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneFileOpen(params) => super::named_files::handle_open(
            request.id,
            params,
            api_tx,
            &live.named_files,
            credentials,
        ),
        Method::PaneFileStat(params) => super::named_files::handle_stat(
            request.id,
            params,
            api_tx,
            &live.named_files,
            credentials,
        ),
        Method::PaneFileChunk(params) if super::named_files::is_commit_file(&params.file_id) => {
            super::named_files::handle_commit_chunk(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneFileChunk(params) => super::named_files::handle_chunk(
            request.id,
            params,
            api_tx,
            &live.named_files,
            credentials,
        ),
        Method::PaneFileBytes(params) => super::named_files::handle_bytes(
            request.id,
            params,
            api_tx,
            &live.named_files,
            credentials,
        ),
        Method::PaneFileInfo(params) => super::named_files::handle_info(
            request.id,
            params,
            api_tx,
            &live.named_files,
            credentials,
        ),
        Method::PaneFileEntries(params) => super::named_files::handle_entries(
            request.id,
            params,
            api_tx,
            &live.named_files,
            credentials,
        ),
        Method::PaneFileTicket(params) => super::named_files::handle_ticket(
            request.id,
            params,
            api_tx,
            &live.named_files,
            credentials,
        ),
        Method::PaneFileTicketDrop(params) => {
            super::named_files::handle_ticket_drop(request.id, params, &live.named_files)
        }
        Method::PaneFileSearch(params) => {
            super::named_files::handle_search(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneTree(params) => {
            super::named_files::handle_tree(request.id, params, api_tx, &live.named_files)
        }
        Method::PaneFileRelated(params) => {
            super::named_files::handle_related(request.id, params, api_tx, &live.named_files)
        }
        Method::ServerReloadConfig(params) => {
            let response = dispatch_to_app(
                Request {
                    id: request.id,
                    method: Method::ServerReloadConfig(params),
                },
                api_tx,
                None,
                response_write_complete,
                None,
            );
            live.named_files.wait_for_reloaded_policy();
            response
        }
        // Pure file I/O on the connection thread: no app state involved, so
        // the method behaves identically over every transport and mode.
        Method::AttachmentCreate(params) => {
            crate::api::attachment::handle_create(request.id, &params)
        }
        // The place lookup reads dotfiles, walks session directories, and
        // shells out to tmux. Served here, on the connection thread, so the
        // app thread is only ever asked for the live pane directories it
        // already holds in memory.
        Method::ServerLookupPlace(params) => {
            crate::api::place_lookup::handle_lookup(request.id, &params, api_tx)
        }
        Method::ServerSearchSessions(params) => {
            crate::api::search_sessions::handle_search(request.id, &params, api_tx)
        }
        Method::PaneHistory(params) => super::pane_history::handle_history(
            request.id,
            &params,
            &crate::persist::logbook::path(),
        ),
        Method::ServerAgentSettings(_) => crate::api::agent_settings::handle_settings(request.id),
        // A trail opens a session record, walks it and parses it. Served
        // here for the same reason, with the app asked only for the pane's
        // own identity and the session it reports.
        Method::PanePromptTrail(params) => {
            crate::api::prompt_trail::handle_prompt_trail(request.id, &params, api_tx)
        }
        Method::PaneTurnIndex(params) => {
            crate::api::prompt_trail::handle_turn_index(request.id, &params, api_tx)
        }
        Method::PanePreface(params) => {
            crate::api::prompt_trail::handle_preface(request.id, &params, api_tx)
        }
        Method::AttachmentBegin(params) => {
            crate::api::attachment::handle_begin(request.id, &params)
        }
        Method::AttachmentAppend(params) => {
            crate::api::attachment::handle_append(request.id, &params)
        }
        Method::AttachmentCommit(params) => {
            crate::api::attachment::handle_commit(request.id, &params)
        }
        // The credential registry is runtime state beside the session, not
        // app state, so it is served here on the connection thread — the one
        // place both transports pass through, which is what makes the verbs
        // identical over the Unix socket and the WebSocket.
        Method::CredentialMint(params) => credentials.serve_mint(request.id, &params),
        Method::CredentialList(params) => {
            credentials.serve_list(request.id, params.acting_token.as_deref())
        }
        Method::CredentialRevoke(params) => credentials.serve_revoke(request.id, &params),
        Method::CredentialRevokeAll(params) => {
            credentials.serve_revoke_all(request.id, params.acting_token.as_deref())
        }
        method => dispatch_to_app(
            Request {
                id: request.id,
                method,
            },
            api_tx,
            None,
            response_write_complete,
            None,
        ),
    }
}

/// The wire name of a method, for tests that need to say which request a
/// fake app was handed.
#[cfg(test)]
pub(super) fn api_method_name_for_test(method: &Method) -> &'static str {
    api_method_name(method)
}

pub(crate) fn api_method_name(method: &Method) -> &'static str {
    method.operation().name
}

fn api_response_outcome(response: &str) -> &'static str {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(response) else {
        return "error";
    };

    match value
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(|code| code.as_str())
    {
        Some("timeout") => "timeout",
        Some(_) => "error",
        None => "ok",
    }
}

fn read_initial_request_line(stream: &mut LocalStream) -> std::io::Result<Option<SecretBytes>> {
    read_initial_request_line_with_timeout(stream, INITIAL_REQUEST_TIMEOUT)
}

fn read_initial_request_line_with_timeout(
    stream: &mut LocalStream,
    timeout: Duration,
) -> std::io::Result<Option<SecretBytes>> {
    read_initial_request_line_with_limits(stream, timeout, MAX_INITIAL_REQUEST_BYTES)
}

fn read_initial_request_line_with_limits(
    stream: &mut LocalStream,
    timeout: Duration,
    max_bytes: usize,
) -> std::io::Result<Option<SecretBytes>> {
    set_local_stream_polling(stream, true)?;
    let deadline = Instant::now() + timeout;
    let mut bytes = SecretBytes::default();
    let mut byte = [0u8; 1];

    let result = loop {
        let read = match poll_local_stream_read(stream, &mut byte) {
            Ok(read) => read,
            Err(err) => break Err(err),
        };
        match read {
            LocalStreamRead::Closed => break Ok(None),
            LocalStreamRead::Data => {
                let saved = bytes.write_all(&byte);
                let newline = byte[0] == b'\n';
                wipe(&mut byte);
                if let Err(err) = saved {
                    break Err(err);
                }
                if newline {
                    break if std::str::from_utf8(bytes.bytes()).is_ok() {
                        Ok(Some(bytes))
                    } else {
                        Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid API text encoding",
                        ))
                    };
                }
                if bytes.bytes().len() > max_bytes {
                    break Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "api request line is too large",
                    ));
                }
            }
            LocalStreamRead::Pending => {
                if Instant::now() >= deadline {
                    break Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out reading api request",
                    ));
                }
                std::thread::sleep(CONNECTION_POLL_INTERVAL);
            }
        }
    };
    set_local_stream_polling(stream, false)?;
    result
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use interprocess::local_socket::traits::Listener as _;
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc::{self, Receiver};

    fn local_stream_pair(name: &str) -> (LocalStream, LocalStream, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "herdr-api-{name}-{}-{}.sock",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let listener = crate::ipc::bind_local_listener(&path).unwrap();
        let client = crate::ipc::connect_local_stream(&path).unwrap();
        let server = listener.accept().unwrap();
        (client, server, path)
    }

    fn spawn_connection(
        server: LocalStream,
    ) -> (Receiver<std::io::Result<()>>, std::thread::JoinHandle<()>) {
        let (done_tx, done_rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let (api_tx, _api_rx) = crate::api::request_channel();
            let result = handle_connection(
                server,
                &api_tx,
                &EventHub::default(),
                &Arc::new(AtomicBool::new(true)),
                None,
            );
            done_tx.send(result).unwrap();
        });
        (done_rx, thread)
    }

    #[test]
    fn windows_delayed_partial_initial_request_returns_pong() {
        let (mut client, server, path) = local_stream_pair("delayed-request");
        let (done_rx, server_thread) = spawn_connection(server);

        std::thread::sleep(Duration::from_millis(300));
        assert!(
            done_rx.try_recv().is_err(),
            "idle connected client must not be treated as closed"
        );

        client
            .write_all(br#"{"id":"delayed","method":"ping","params":{}}"#)
            .unwrap();
        client.flush().unwrap();
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            done_rx.try_recv().is_err(),
            "partial request must wait for its newline"
        );
        client.write_all(b"\n").unwrap();
        client.flush().unwrap();

        let mut response = String::new();
        BufReader::new(&mut client)
            .read_line(&mut response)
            .unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["id"], "delayed");
        assert_eq!(response["result"]["type"], "pong");

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        server_thread.join().unwrap();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn windows_disconnected_initial_request_returns_promptly() {
        let (client, server, path) = local_stream_pair("disconnected-request");
        let (done_rx, server_thread) = spawn_connection(server);

        drop(client);

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("disconnected connection handler must finish promptly")
            .unwrap();
        server_thread.join().unwrap();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn windows_idle_initial_request_honors_timeout() {
        let (_client, mut server, path) = local_stream_pair("request-timeout");

        let err = read_initial_request_line_with_timeout(&mut server, Duration::from_millis(50))
            .unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn windows_initial_request_enforces_size_limit() {
        let (mut client, mut server, path) = local_stream_pair("request-size-limit");
        client.write_all(b"12345").unwrap();
        client.flush().unwrap();

        let err = read_initial_request_line_with_limits(&mut server, Duration::from_secs(1), 4)
            .unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "api request line is too large");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn windows_initial_request_rejects_invalid_utf8() {
        let (mut client, mut server, path) = local_stream_pair("request-invalid-utf8");
        client.write_all(&[0xff, b'\n']).unwrap();
        client.flush().unwrap();

        let err = read_initial_request_line_with_timeout(&mut server, Duration::from_secs(1))
            .unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let _ = std::fs::remove_file(path);
    }
}

fn stream_subscriptions<T: ApiTransport>(
    transport: &mut T,
    request_id: String,
    params: crate::api::schema::EventsSubscribeParams,
    api_tx: &ApiRequestSender,
    event_hub: &EventHub,
    running: &Arc<AtomicBool>,
) -> std::io::Result<()> {
    // Every subscription starts from the live sequence.
    // `params.live_only` remains an accepted request field: clients that
    // opted out of ring replay when replay existed now get this default,
    // and the flag must keep parsing so their subscribes keep working.
    let event_start_sequence = event_hub.current_sequence();
    let mut subscriptions = Vec::with_capacity(params.subscriptions.len());
    let _ = params.live_only;
    for (index, subscription) in params.subscriptions.into_iter().enumerate() {
        let active = match ActiveSubscription::new(
            subscription,
            &request_id,
            index,
            api_tx,
            event_hub,
            event_start_sequence,
        ) {
            Ok(active) => active,
            Err(mut response) => {
                response.id = request_id;
                if let Err(err) = write_json_message(transport, &response) {
                    if is_connection_closed_error(&err) {
                        return Ok(());
                    }
                    return Err(err);
                }
                return Ok(());
            }
        };
        subscriptions.push(active);
    }

    if let Err(err) = write_json_message(
        transport,
        &SuccessResponse {
            id: request_id.clone(),
            result: ResponseResult::SubscriptionStarted {},
        },
    ) {
        if is_connection_closed_error(&err) {
            return Ok(());
        }
        return Err(err);
    }

    loop {
        if should_stop_connection(transport, running)? {
            return Ok(());
        }

        for subscription in &mut subscriptions {
            let events = match subscription.poll_batch(api_tx, event_hub) {
                Ok(events) => events,
                Err(error) => {
                    write_json_message_allow_disconnect(
                        transport,
                        &ErrorResponse {
                            id: request_id,
                            error,
                        },
                    )?;
                    transport.note_events_lost();
                    return Ok(());
                }
            };
            for event in events {
                if should_stop_connection(transport, running)? {
                    return Ok(());
                }
                if let Err(err) = write_json_message(transport, &event) {
                    if is_connection_closed_error(&err) {
                        return Ok(());
                    }
                    return Err(err);
                }
            }
        }
        std::thread::sleep(CONNECTION_POLL_INTERVAL);
    }
}

fn write_text_line(stream: &mut LocalStream, value: &str) -> std::io::Result<()> {
    stream.write_all(value.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()
}

fn write_message_allow_disconnect<T: ApiTransport>(
    transport: &mut T,
    value: &str,
) -> std::io::Result<()> {
    match transport.write_message(value) {
        Err(err) if is_connection_closed_error(&err) => Ok(()),
        result => result,
    }
}

fn write_json_message<T: ApiTransport, V: serde::Serialize>(
    transport: &mut T,
    value: &V,
) -> std::io::Result<()> {
    let encoded = serde_json::to_string(value)
        .map_err(|err| std::io::Error::other(format!("failed to encode json: {err}")))?;
    transport.write_message(&encoded)
}

fn write_json_message_allow_disconnect<T: ApiTransport, V: serde::Serialize>(
    transport: &mut T,
    value: &V,
) -> std::io::Result<()> {
    let encoded = serde_json::to_string(value)
        .map_err(|err| std::io::Error::other(format!("failed to encode json: {err}")))?;
    write_message_allow_disconnect(transport, &encoded)
}

/// One tick of a streaming loop's connection housekeeping.
///
/// Not a pure predicate: this also services whatever the client sent while
/// the stream was running, which on a multiplexing transport means answering
/// interleaved requests. The name is kept for its call sites, which read as
/// the stop check they gate.
pub(super) fn should_stop_connection<T: ApiTransport>(
    transport: &mut T,
    running: &Arc<AtomicBool>,
) -> std::io::Result<bool> {
    if !running.load(Ordering::Relaxed) {
        return Ok(true);
    }

    Ok(transport.pump_inbound()? == PeerState::Gone)
}

pub(super) fn dispatch_to_app_with_timeout(
    request: Request,
    api_tx: &ApiRequestSender,
    timeout: Option<Duration>,
) -> String {
    dispatch_to_app(request, api_tx, timeout, None, None)
}

pub(super) fn dispatch_to_app_with_caller_timeout(
    request: Request,
    api_tx: &ApiRequestSender,
    timeout: Option<Duration>,
) -> String {
    dispatch_to_app(
        request,
        api_tx,
        timeout,
        None,
        Some(("timeout", "timed out waiting for agent status")),
    )
}

fn dispatch_to_app(
    request: Request,
    api_tx: &ApiRequestSender,
    timeout: Option<Duration>,
    response_write_complete: Option<std::sync::mpsc::Receiver<()>>,
    timeout_response: Option<(&str, &str)>,
) -> String {
    let request_id = request.id.clone();
    let (respond_to, response_rx) = std::sync::mpsc::channel();
    if let Err(err) = api_tx.dispatch(request, respond_to, response_write_complete) {
        return error_response_json(
            request_id,
            "server_unavailable",
            format!("failed to dispatch request: {err}"),
        );
    }

    let response = match timeout {
        Some(timeout) => response_rx.recv_timeout(timeout).map_err(|err| match err {
            std::sync::mpsc::RecvTimeoutError::Timeout => std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "timed out waiting for app response after {} ms",
                    timeout.as_millis()
                ),
            ),
            std::sync::mpsc::RecvTimeoutError::Disconnected => std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "app response channel closed",
            ),
        }),
        None => response_rx
            .recv()
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::BrokenPipe, err)),
    };

    match response {
        Ok(response) => response,
        Err(err) => {
            if err.kind() == std::io::ErrorKind::TimedOut {
                if let Some((code, message)) = timeout_response {
                    return error_response_json(request_id, code, message.into());
                }
            }
            error_response_json(
                request_id,
                "server_unavailable",
                format!("request handling failed: {err}"),
            )
        }
    }
}

#[cfg(test)]
#[test]
fn caller_timeout_dispatch_uses_timeout_error() {
    let (tx, _rx) = crate::api::request_channel();
    let response = dispatch_to_app_with_caller_timeout(
        Request {
            id: "prompt-timeout".into(),
            method: Method::AgentPrompt(crate::api::schema::AgentPromptParams {
                preserve_activity: false,
                target: "reviewer".into(),
                text: "review this".into(),
                expect_terminal: None,
                expect_agent: None,
                expect_session: None,
                if_status: Vec::new(),
                wait: None,
            }),
        },
        &tx,
        Some(Duration::ZERO),
    );
    let error: ErrorResponse = serde_json::from_str(&response).unwrap();
    assert_eq!(error.error.code, "timeout");
}

pub(super) fn error_response_json(id: String, code: &str, message: String) -> String {
    serde_json::to_string(&ErrorResponse {
        id,
        error: ErrorBody {
            code: code.into(),
            message,
        },
    })
    .unwrap_or_else(|_| {
        r#"{"id":"","error":{"code":"internal_error","message":"failed to encode error response"}}"#
            .to_string()
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use interprocess::local_socket::traits::Listener as _;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::{Mutex, OnceLock};

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    fn undeclared_server_reach() -> crate::api::SharedServerReach {
        crate::api::SharedServerReach::from_config(&crate::config::WebSocketApiConfig::default())
    }

    fn undeclared_advertised_endpoint() -> crate::api::SharedAdvertisedEndpoint {
        crate::api::SharedAdvertisedEndpoint::from_config(
            &crate::config::WebSocketApiConfig::default(),
        )
    }

    /// A local-socket caller against a registry of its own, so credential
    /// state never leaks between tests or into the developer's session dir.
    fn test_credentials() -> crate::api::credentials::CredentialContext {
        crate::api::credentials::CredentialContext::local_socket(
            crate::api::credentials::SharedCredentialRegistry::open(
                crate::api::credentials::test_registry_path("socket"),
            ),
        )
    }

    fn unique_test_path(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // sun_path caps unix socket paths at ~104 bytes and the macOS temp
        // dir already spends half of that, so keep the unique suffix to the
        // sub-second nanos instead of the full 19-digit timestamp.
        let suffix = nanos % 1_000_000_000;
        std::env::temp_dir().join(format!("herdr-{name}-{}-{suffix}", std::process::id()))
    }

    fn read_line(stream: &mut LocalStream) -> String {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        line
    }

    fn local_stream_pair(name: &str) -> (LocalStream, LocalStream, PathBuf) {
        let path = unique_test_path(name);
        let listener = crate::ipc::bind_local_listener(&path).unwrap();
        let client = crate::ipc::connect_local_stream(&path).unwrap();
        let server = listener.accept().unwrap();
        (client, server, path)
    }

    #[test]
    fn ssh_agent_registration_lasts_only_for_the_api_connection() {
        let directory = unique_test_path("agent-lease");
        fs::create_dir(&directory).unwrap();
        let agent = directory.join("upstream");
        let _agent = UnixListener::bind(&agent).unwrap();
        let stable = directory.join("stable");
        let registry =
            crate::platform::ssh_agent::SshAgentRegistry::new(stable.clone(), None).unwrap();
        let (mut client, server, api_path) = local_stream_pair("agent-api");
        let (tx, _rx) = crate::api::request_channel();
        let worker_registry = registry.clone();
        let worker = std::thread::spawn(move || {
            handle_connection_with_stop(
                server,
                &tx,
                &EventHub::default(),
                &Arc::new(AtomicBool::new(true)),
                None,
                None,
                Some(&worker_registry),
                &crate::api::SharedServerName::new("test".to_string()),
                &crate::api::SharedServerReach::from_config(
                    &crate::config::WebSocketApiConfig::default(),
                ),
                &undeclared_advertised_endpoint(),
                &crate::api::ApiLiveState::default(),
                &test_credentials(),
            )
            .unwrap();
        });
        write_json_message(
            &mut client,
            &Request {
                id: "agent-lease".into(),
                method: Method::ServerSshAgentRegister(
                    crate::api::schema::ServerSshAgentRegisterParams {
                        socket_path: agent.to_string_lossy().into_owned(),
                    },
                ),
            },
        )
        .unwrap();
        let response: SuccessResponse = serde_json::from_str(&read_line(&mut client)).unwrap();
        assert!(matches!(response.result, ResponseResult::Ok {}));
        assert_eq!(fs::read_link(&stable).unwrap(), agent);
        drop(client);
        worker.join().unwrap();
        assert!(!stable.exists());
        drop(registry);
        fs::remove_file(api_path).unwrap();
        fs::remove_dir_all(directory).unwrap();
    }

    /// The websocket transport learned to serve requests that arrive while a
    /// stream runs. The Unix socket must not: its stream *is* the connection,
    /// there is no framing to multiplex over, so a client that keeps writing
    /// after starting a stream still forfeits it.
    #[test]
    fn unix_stream_still_forfeits_the_connection_on_payload_during_a_stream() {
        let (mut client, mut server, path) = local_stream_pair("pump-forfeit");

        assert_eq!(server.pump_inbound().unwrap(), PeerState::Alive);

        client
            .write_all(b"{\"id\":\"late\",\"method\":\"ping\"}\n")
            .unwrap();
        client.flush().unwrap();

        let mut forfeited = false;
        for _ in 0..50 {
            if server.pump_inbound().unwrap() == PeerState::Gone {
                forfeited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(forfeited, "payload mid-stream must end the unix connection");

        let _ = std::fs::remove_file(path);
    }

    fn pane_info(
        pane_id: &str,
        agent_status: crate::api::schema::AgentStatus,
    ) -> crate::api::schema::PaneInfo {
        crate::api::schema::PaneInfo {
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
            pane_id: pane_id.into(),
            terminal_id: "term_1".into(),
            workspace_id: "ws_1".into(),
            tab_id: "tab_1".into(),
            focused: true,
            cwd: None,
            foreground_cwd: None,
            restore_error: None,
            label: None,
            agent: Some("pi".into()),
            title: None,
            terminal_title: None,
            terminal_title_stripped: None,
            display_agent: None,
            agent_status,
            state_labels: HashMap::new(),
            tokens: HashMap::new(),
            agent_session: None,
            scroll: None,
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

    fn spawn_pane_get_responder(
        agent_status: crate::api::schema::AgentStatus,
    ) -> (ApiRequestSender, std::thread::JoinHandle<()>) {
        let (api_tx, mut api_rx) = crate::api::request_channel();
        let responder = std::thread::spawn(move || {
            while let Some(msg) = api_rx.blocking_recv() {
                match msg.request.method {
                    Method::PaneGet(_) => msg
                        .respond_to
                        .send(
                            serde_json::to_string(&SuccessResponse {
                                id: msg.request.id,
                                result: ResponseResult::PaneInfo {
                                    pane: pane_info("pane_1", agent_status),
                                },
                            })
                            .unwrap(),
                        )
                        .unwrap(),
                    Method::EventsWait(_) => msg
                        .respond_to
                        .send(error_response_json(
                            msg.request.id,
                            "unexpected_dispatch",
                            "events.wait should be handled by the api server".into(),
                        ))
                        .unwrap(),
                    other => panic!("unexpected request: {other:?}"),
                }
            }
        });
        (api_tx, responder)
    }

    fn workspace_created_event(workspace_id: &str) -> crate::api::schema::EventEnvelope {
        crate::api::schema::EventEnvelope {
            event: crate::api::schema::EventKind::WorkspaceCreated,
            data: crate::api::schema::EventData::WorkspaceCreated {
                workspace: crate::api::schema::WorkspaceInfo {
                    private: false,
                    workspace_id: workspace_id.into(),
                    number: 1,
                    label: workspace_id.into(),
                    focused: false,
                    pane_count: 0,
                    tab_count: 0,
                    active_tab_id: String::new(),
                    agent_status: crate::api::schema::AgentStatus::Unknown,
                    worktree: None,
                    tokens: Default::default(),
                },
            },
        }
    }

    fn layout_updated_event(tab_id: &str) -> crate::api::schema::EventEnvelope {
        crate::api::schema::EventEnvelope {
            event: crate::api::schema::EventKind::LayoutUpdated,
            data: crate::api::schema::EventData::LayoutUpdated {
                layout: crate::api::schema::PaneLayoutSnapshot {
                    privacy: Default::default(),
                    workspace_id: "ws_1".into(),
                    tab_id: tab_id.into(),
                    zoomed: false,
                    area: crate::api::schema::PaneLayoutRect {
                        x: 0,
                        y: 0,
                        width: 80,
                        height: 24,
                    },
                    focused_pane_id: "pane_1".into(),
                    panes: Vec::new(),
                    splits: Vec::new(),
                },
            },
        }
    }

    #[test]
    fn api_accept_thread_spawn_failure_removes_bound_socket() {
        let _guard = env_lock().lock().unwrap();
        let dir = unique_test_path("api-accept-spawn-failure");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("herdr.sock");
        std::env::set_var(crate::api::SOCKET_PATH_ENV_VAR, &path);
        let (api_tx, _api_rx) = crate::api::request_channel();

        crate::thread_spawn::test_hook::fail_next_spawns(1);
        let result = start_server_inner(
            api_tx,
            EventHub::default(),
            crate::api::SharedCredentialRegistry::open(dir.join("credentials.json")),
            None,
            None,
            crate::api::SharedServerName::new("test".into()),
            undeclared_server_reach(),
            undeclared_advertised_endpoint(),
            crate::api::ApiLiveState::default(),
        );
        std::env::remove_var(crate::api::SOCKET_PATH_ENV_VAR);

        assert!(result.is_err());
        assert!(!path.exists(), "bound socket must be removed");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn socket_path_prefers_explicit_env_override() {
        let _guard = env_lock().lock().unwrap();
        let unique = format!("/tmp/herdr-test-{}.sock", std::process::id());
        std::env::remove_var(crate::session::SESSION_ENV_VAR);
        crate::session::clear_explicit_session_for_test();
        std::env::set_var(crate::api::SOCKET_PATH_ENV_VAR, &unique);
        assert_eq!(socket_path(), PathBuf::from(&unique));
        std::env::remove_var(crate::api::SOCKET_PATH_ENV_VAR);
    }

    #[test]
    fn socket_path_defaults_to_config_dir_even_when_xdg_runtime_dir_is_set() {
        let _guard = env_lock().lock().unwrap();
        let config_home = unique_test_path("socket-default-config-home");
        let runtime_dir = unique_test_path("socket-default-runtime");
        std::env::remove_var(crate::api::SOCKET_PATH_ENV_VAR);
        std::env::remove_var(crate::session::SESSION_ENV_VAR);
        crate::session::clear_explicit_session_for_test();
        std::env::set_var("XDG_CONFIG_HOME", &config_home);
        std::env::set_var("XDG_RUNTIME_DIR", &runtime_dir);

        let expected = config_home
            .join(crate::config::app_dir_name())
            .join("herdr.sock");
        assert_eq!(socket_path(), expected);

        std::env::remove_var("XDG_CONFIG_HOME");
        std::env::remove_var("XDG_RUNTIME_DIR");
    }

    #[test]
    fn socket_path_uses_named_session_dir() {
        let _guard = env_lock().lock().unwrap();
        let config_home = unique_test_path("socket-named-config-home");
        std::env::remove_var(crate::api::SOCKET_PATH_ENV_VAR);
        crate::session::clear_explicit_session_for_test();
        std::env::set_var(crate::session::SESSION_ENV_VAR, "work");
        std::env::set_var("XDG_CONFIG_HOME", &config_home);

        let expected = config_home
            .join(crate::config::app_dir_name())
            .join("sessions")
            .join("work")
            .join("herdr.sock");
        assert_eq!(socket_path(), expected);

        std::env::remove_var(crate::session::SESSION_ENV_VAR);
        std::env::remove_var("XDG_CONFIG_HOME");
    }

    #[test]
    fn restrict_socket_permissions_sets_user_only_mode() {
        let dir = unique_test_path("socket-perms");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("api.sock");
        let _listener = UnixListener::bind(&path).unwrap();

        restrict_socket_permissions(&path).unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, SOCKET_PERMISSION_MODE);

        drop(_listener);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn api_response_outcome_uses_top_level_error_shape() {
        let ok_with_error_text = r#"{"id":"req","result":{"read":{"text":"user said \"error\": \"timeout\"","revision":1}}}"#;
        assert_eq!(api_response_outcome(ok_with_error_text), "ok");

        let timeout = r#"{"id":"req","error":{"code":"timeout","message":"timed out waiting for output match"}}"#;
        assert_eq!(api_response_outcome(timeout), "timeout");

        let generic_error =
            r#"{"id":"req","error":{"code":"server_unavailable","message":"boom"}}"#;
        assert_eq!(api_response_outcome(generic_error), "error");
    }

    #[test]
    fn removed_pane_graphics_methods_return_unknown_method_without_stream_upgrade() {
        for method in [
            "pane.graphics.info",
            "pane.graphics.set",
            "pane.graphics.clear",
            "pane.graphics.stream",
        ] {
            let (mut client, server, _path) = local_stream_pair("removed-pane-graphics");
            let (api_tx, mut api_rx) = crate::api::request_channel();
            writeln!(
                client,
                "{{\"id\":\"removed\",\"method\":\"{method}\",\"params\":{{}}}}"
            )
            .unwrap();
            client.flush().unwrap();

            handle_connection(
                server,
                &api_tx,
                &EventHub::default(),
                &Arc::new(AtomicBool::new(true)),
                None,
            )
            .unwrap();

            let response = read_line(&mut client);
            let response: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert_eq!(response["id"], "removed", "{method}");
            assert_eq!(response["error"]["code"], "unknown_method", "{method}");
            assert!(response["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(method)));
            assert!(response.get("result").is_none(), "{method}");
            assert!(api_rx.try_recv().is_err(), "{method} reached the app");
        }
    }

    #[test]
    fn unrelated_unknown_method_retains_standard_invalid_request_response() {
        let (mut client, server, _path) = local_stream_pair("unknown-api-request");
        let (api_tx, mut api_rx) = crate::api::request_channel();
        client
            .write_all(b"{\"id\":\"unknown\",\"method\":\"nope\",\"params\":{}}\n")
            .unwrap();
        client.flush().unwrap();

        handle_connection(
            server,
            &api_tx,
            &EventHub::default(),
            &Arc::new(AtomicBool::new(true)),
            None,
        )
        .unwrap();

        let response = read_line(&mut client);
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["id"], "unknown");
        assert_eq!(response["error"]["code"], "invalid_request");
        assert!(api_rx.try_recv().is_err());
    }

    #[test]
    fn ordinary_api_request_still_uses_normal_connection_path() {
        let (mut client, server, _path) = local_stream_pair("ordinary-api-request");
        let (api_tx, _api_rx) = crate::api::request_channel();
        client
            .write_all(b"{\"id\":\"ordinary\",\"method\":\"ping\",\"params\":{}}\n")
            .unwrap();
        client.flush().unwrap();

        handle_connection(
            server,
            &api_tx,
            &EventHub::default(),
            &Arc::new(AtomicBool::new(true)),
            None,
        )
        .unwrap();

        let response = read_line(&mut client);
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["id"], "ordinary");
        assert_eq!(response["result"]["type"], "pong");
    }

    fn caller_of_metadata_report(name: &str) -> crate::api::Caller {
        let (mut client, server, path) = local_stream_pair(name);
        let (api_tx, mut api_rx) = crate::api::request_channel();
        client
            .write_all(b"{\"id\":\"report\",\"method\":\"pane.report_metadata\",\"params\":{\"pane_id\":\"w1:p1\",\"source\":\"test\"}}\n")
            .unwrap();
        let connection = std::thread::spawn(move || {
            handle_connection(
                server,
                &api_tx,
                &EventHub::default(),
                &Arc::new(AtomicBool::new(true)),
                None,
            )
            .unwrap();
        });
        let message = api_rx.blocking_recv().expect("report queued at startup");
        let caller = message.caller;
        message
            .respond_to
            .send(r#"{"id":"report","result":{"type":"ok"}}"#.into())
            .unwrap();
        connection.join().unwrap();
        fs::remove_file(path).unwrap();
        caller
    }

    #[test]
    fn a_report_carries_its_sender_only_while_a_private_pane_is_live() {
        use crate::api::Caller;

        assert!(matches!(
            caller_of_metadata_report("report-before"),
            Caller::Local(None)
        ));
        // The first child can report before its workspace is registered.
        let private = super::super::private_panes::PrivatePane::test_new();
        let copy = private.clone();
        drop(private);
        assert!(matches!(
            caller_of_metadata_report("report-during"),
            Caller::Local(Some(peer)) if peer.pid == std::process::id()
        ));
        drop(copy);
        assert!(matches!(
            caller_of_metadata_report("report-after"),
            Caller::Local(None)
        ));
        assert!(super::super::private_panes::held());
    }

    #[test]
    fn ping_request_returns_pong_with_the_declared_server_name() {
        let (tx, _rx) = crate::api::request_channel();
        let response = handle_request(
            Request {
                id: "req_1".into(),
                method: Method::Ping(crate::api::schema::PingParams::default()),
            },
            &tx,
            Some(ServerCapabilities {
                password_requests: false,
                secret_requests: false,
                sign_in_requests: false,
                password_keep: false,
                password_prompts: false,
                input_activity: false,
                live_handoff: true,
                detached_server_daemon: true,
                endpoint_protocol_generation: Some(
                    crate::protocol::endpoint::ENDPOINT_PROTOCOL_GENERATION,
                ),
                surface_interest: true,
                health_check: true,
                ssh_agent_registration: false,
                send_affirm: true,
                stream_multiplex: true,
                credential_registry: true,
                named_files: None,
                private_panes: false,
                file_attachments: Some(crate::api::attachment::file_attachments_capability()),
                agent_report_cancelled: false,
                agent_prompt_expectations: false,
                pane_name_keep_verdicts: false,
                turn_index: false,
                agent_settings: false,
                preface: false,
                read_continuity: false,
                read_alternate_screen: false,
                wait_for_output_new_only: false,
                claimed_starters: false,
                pane_pictures: false,
            }),
            None,
            None,
            None,
            &crate::api::SharedServerName::new("test-server".to_string()),
            &undeclared_server_reach(),
            &undeclared_advertised_endpoint(),
            &crate::api::ApiLiveState::default(),
            &test_credentials(),
        );

        let parsed: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed.id, "req_1");
        match parsed.result {
            ResponseResult::Pong { name, .. } => assert_eq!(name.as_deref(), Some("test-server")),
            other => panic!("expected pong, got {other:?}"),
        }
    }

    #[test]
    fn pong_reflects_a_renamed_server_without_restarting_anything() {
        let (tx, _rx) = crate::api::request_channel();
        let server_name = crate::api::SharedServerName::new("before".to_string());
        let server_reach = undeclared_server_reach();
        let advertised_endpoint = undeclared_advertised_endpoint();
        let ping = |id: &str| {
            handle_request(
                Request {
                    id: id.into(),
                    method: Method::Ping(crate::api::schema::PingParams::default()),
                },
                &tx,
                None,
                None,
                None,
                None,
                &server_name,
                &server_reach,
                &advertised_endpoint,
                &crate::api::ApiLiveState::default(),
                &test_credentials(),
            )
        };

        assert!(ping("req_before").contains(r#""name":"before""#));

        // The same reload path token rotation uses (see app config reload).
        let changed = server_name.apply_reloaded_config(&crate::config::WebSocketApiConfig {
            name: Some("after".to_string()),
            ..crate::config::WebSocketApiConfig::default()
        });
        assert!(changed);

        assert!(ping("req_after").contains(r#""name":"after""#));
    }

    #[test]
    fn server_stop_control_bypasses_app_channel() {
        let (tx, mut rx) = crate::api::request_channel();
        let stop = ServerStop::default();
        let server_name = crate::api::SharedServerName::new("test".to_string());
        let server_reach = undeclared_server_reach();
        let advertised_endpoint = undeclared_advertised_endpoint();
        let credentials = test_credentials();
        let response = handle_request(
            Request {
                id: "priority_stop".into(),
                method: Method::ServerStop(crate::api::schema::EmptyParams::default()),
            },
            &tx,
            None,
            Some(&stop),
            Some("pid 42 (herdr)".into()),
            None,
            &server_name,
            &server_reach,
            &advertised_endpoint,
            &crate::api::ApiLiveState::default(),
            &credentials,
        );

        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["id"], "priority_stop");
        assert_eq!(response["result"]["type"], "ok");
        assert!(stop.is_requested());
        assert_eq!(
            stop.take_reason(),
            Some(ShutdownReason::ApiStop {
                caller: Some("pid 42 (herdr)".into())
            })
        );

        let rejected = handle_request(
            Request {
                id: "after_stop".into(),
                method: Method::WorkspaceList(crate::api::schema::EmptyParams::default()),
            },
            &tx,
            None,
            Some(&stop),
            None,
            None,
            &server_name,
            &server_reach,
            &advertised_endpoint,
            &crate::api::ApiLiveState::default(),
            &credentials,
        );
        let rejected: serde_json::Value = serde_json::from_str(&rejected).unwrap();
        assert_eq!(rejected["error"]["code"], "server_unavailable");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn pong_publishes_the_advertised_endpoint_only_once_one_is_declared() {
        let (tx, _rx) = crate::api::request_channel();
        let server_name = crate::api::SharedServerName::new("test-server".to_string());
        let server_reach = undeclared_server_reach();
        let advertised_endpoint = undeclared_advertised_endpoint();
        let ping = |id: &str| {
            handle_request(
                Request {
                    id: id.into(),
                    method: Method::Ping(crate::api::schema::PingParams::default()),
                },
                &tx,
                None,
                None,
                None,
                None,
                &server_name,
                &server_reach,
                &advertised_endpoint,
                &crate::api::ApiLiveState::default(),
                &test_credentials(),
            )
        };

        // Nothing declared: the field is absent from the message, rather than
        // present and empty or synthesized from wherever the request arrived.
        let undeclared = ping("req_undeclared");
        assert!(
            !undeclared.contains("advertised_endpoint"),
            "a server that declares no endpoint must publish no field: {undeclared}"
        );

        // Declared: exactly the canonical form a pairing payload carries, so
        // a client reading either one dials the same url.
        let changed =
            advertised_endpoint.apply_reloaded_config(&crate::config::WebSocketApiConfig {
                advertised_endpoint: Some("  WSS://a-host.example.net:8443/  ".to_string()),
                ..crate::config::WebSocketApiConfig::default()
            });
        assert!(changed);

        let declared = ping("req_declared");
        assert!(
            declared.contains(r#""advertised_endpoint":"wss://a-host.example.net:8443""#),
            "{declared}"
        );

        // The addition is additive: the fields a client already reads keep
        // their names, their values, and the protocol version.
        assert!(declared.contains(r#""type":"pong""#), "{declared}");
        assert!(declared.contains(r#""name":"test-server""#), "{declared}");
        assert!(
            declared.contains(&format!(
                r#""protocol":{}"#,
                crate::protocol::PROTOCOL_VERSION
            )),
            "{declared}"
        );

        // Withdrawn again by the same reload path, and the field goes with it.
        assert!(advertised_endpoint
            .apply_reloaded_config(&crate::config::WebSocketApiConfig::default()));
        let withdrawn = ping("req_withdrawn");
        assert!(!withdrawn.contains("advertised_endpoint"), "{withdrawn}");
    }

    #[test]
    fn pane_history_is_answered_from_the_session_logbook_on_the_connection_thread() {
        use crate::api::schema::PaneHistoryParams;
        use serde_json::{json, Value};

        let _env = env_lock().lock().unwrap();
        let _config = crate::config::test_config_env_lock().lock().unwrap();
        let dir = unique_test_path("pane-history");
        let session = "history-test";
        let data = dir
            .join(crate::config::app_dir_name())
            .join("sessions")
            .join(session);
        fs::create_dir_all(&data).unwrap();
        let event = json!({"type":"pane_closed","pane":"p1","at":42,"session":null});
        fs::write(data.join("logbook.jsonl"), format!("{event}\n")).unwrap();

        let overrides = [
            ("XDG_CONFIG_HOME", dir.as_os_str()),
            (
                crate::session::SESSION_ENV_VAR,
                std::ffi::OsStr::new(session),
            ),
        ];
        let previous = overrides.map(|(name, value)| {
            let previous = std::env::var_os(name);
            std::env::set_var(name, value);
            (name, previous)
        });
        // There is no app receiver to answer either request.
        let (tx, _) = crate::api::request_channel();
        let credentials = crate::api::credentials::CredentialContext::local_socket(
            crate::api::credentials::SharedCredentialRegistry::open(dir.join("credentials.json")),
        );
        let request = |limit| {
            handle_request(
                Request {
                    id: "history".into(),
                    method: Method::PaneHistory(PaneHistoryParams {
                        pane_id: Some("p1".into()),
                        limit,
                        ..Default::default()
                    }),
                },
                &tx,
                None,
                None,
                None,
                None,
                &crate::api::SharedServerName::new("test".into()),
                &undeclared_server_reach(),
                &undeclared_advertised_endpoint(),
                &crate::api::ApiLiveState::default(),
                &credentials,
            )
        };
        let history = request(Some(1));
        let invalid = request(Some(501));
        for (name, value) in previous {
            if let Some(value) = value {
                std::env::set_var(name, value);
            } else {
                std::env::remove_var(name);
            }
        }
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&history).unwrap(),
            json!({"id":"history","result":{"type":"pane_history","events":[event]}})
        );
        let error: ErrorResponse = serde_json::from_str(&invalid).unwrap();
        assert_eq!(error.id, "history");
        assert_eq!(error.error.code, "invalid_params");
        assert!(error.error.message.contains("500"));
    }

    #[test]
    fn scoped_upload_workers_only_ask_the_app_to_resolve_the_owner() {
        let (tx, mut rx) = crate::api::request_channel();
        let (_unused, app_rx) = crate::api::request_channel();
        let mut app = crate::app::App::new(
            &Default::default(),
            crate::app::AppPolicy::TEST,
            None,
            app_rx,
            Default::default(),
        );
        let mut workspace = crate::workspace::Workspace::test_new("upload");
        workspace.id = "w1".into();
        app.state.workspaces = vec![workspace];
        app.state.ensure_test_terminals();
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || handle_request(
                serde_json::from_value(serde_json::json!({"id":"upload","method":"attachment.create","params":{"for_pane":"w1:p1","bytes_b64":"eA==","name":"payload"}})).unwrap(),
                &tx, None, None, None, None, &crate::api::SharedServerName::new("server".into()),
                &undeclared_server_reach(), &undeclared_advertised_endpoint(), &Default::default(), &test_credentials(),
            ));
            let message = rx.blocking_recv().unwrap();
            assert!(matches!(
                message.request.method,
                Method::InternalAttachmentOwner { .. }
            ));
            let answer = app.handle_api_request(message.request);
            message.respond_to.send(answer).unwrap();
            let reply: serde_json::Value = serde_json::from_str(&worker.join().unwrap()).unwrap();
            let path = PathBuf::from(reply["result"]["path"].as_str().unwrap());
            assert_eq!(fs::read(&path).unwrap(), b"x");
            fs::remove_file(path).unwrap();
        });
    }

    #[cfg(unix)]
    #[test]
    fn close_cancels_a_resolved_upload_before_the_worker_writes() {
        let (tx, mut rx) = crate::api::request_channel();
        let (_app_tx, app_rx) = crate::api::request_channel();
        let mut app = crate::app::App::new(
            &Default::default(),
            crate::app::AppPolicy::TEST,
            None,
            app_rx,
            Default::default(),
        );
        let mut workspace = crate::workspace::Workspace::test_new("upload");
        workspace.mark_private_for_test();
        let pane = workspace.tabs[0].root_pane;
        let folder = crate::platform::private_folder::Folder::create().unwrap();
        let name = folder.name.clone();
        app.state.workspaces = vec![workspace];
        app.state.ensure_test_terminals();
        app.private_folders.insert(pane, folder);
        let target = app.public_pane_id(0, pane).unwrap();
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || super::super::attachment::scoped::serve(
                serde_json::from_value(serde_json::json!({"id":"upload","method":"attachment.create","params":{"for_pane":target,"bytes_b64":"eA==","name":"payload"}})).unwrap(), &tx
            ));
            let lookup = rx.blocking_recv().unwrap();
            let answer = app.handle_api_request(lookup.request);
            app.private_folders.remove(&pane);
            lookup.respond_to.send(answer).unwrap();
            let error: ErrorResponse = serde_json::from_str(&worker.join().unwrap()).unwrap();
            assert_eq!(error.error.code, "pane_not_found");
        });
        let root =
            std::env::temp_dir().join(format!("herdr-attachments-{}", unsafe { libc::geteuid() }));
        assert!(!root.join(format!("pane-{name}")).exists());
    }

    #[test]
    fn attachment_create_is_answered_in_process_with_distinct_error_codes() {
        use base64::Engine as _;

        // The channel receiver is dropped up front: if attachment.create ever
        // dispatched to the app, handle_request would fail, so these
        // assertions also pin that the method is served on the connection
        // thread — identically for every transport and server mode.
        let (tx, _) = crate::api::request_channel();
        let server_name = crate::api::SharedServerName::new("test".to_string());
        let server_reach = undeclared_server_reach();
        let advertised_endpoint = undeclared_advertised_endpoint();
        let create = |id: &str, bytes_b64: String| {
            handle_request(
                Request {
                    id: id.into(),
                    method: Method::AttachmentCreate(crate::api::schema::AttachmentCreateParams {
                        for_pane: None,
                        bytes_b64,
                        name: None,
                    }),
                },
                &tx,
                None,
                None,
                None,
                None,
                &server_name,
                &server_reach,
                &advertised_endpoint,
                &crate::api::ApiLiveState::default(),
                &test_credentials(),
            )
        };
        let error_code = |response: &str| {
            serde_json::from_str::<ErrorResponse>(response)
                .map(|parsed| parsed.error.code)
                .unwrap_or_else(|_| panic!("expected error response, got: {response}"))
        };

        let mut oversize = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        oversize.resize(crate::api::attachment::MAX_ATTACHMENT_BYTES + 1, 0);
        let encoded = base64::engine::general_purpose::STANDARD.encode(&oversize);
        assert_eq!(
            error_code(&create("req_big", encoded)),
            "attachment_too_large"
        );

        let text = base64::engine::general_purpose::STANDARD.encode(b"not an image");
        assert_eq!(
            error_code(&create("req_text", text)),
            "attachment_unsupported_format"
        );

        assert_eq!(
            error_code(&create("req_bad_b64", "%%%".into())),
            "invalid_params"
        );

        let png = base64::engine::general_purpose::STANDARD
            .encode([0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3]);
        let response = create("req_ok", png);
        let parsed: SuccessResponse = serde_json::from_str(&response)
            .unwrap_or_else(|_| panic!("expected success response, got: {response}"));
        match parsed.result {
            ResponseResult::AttachmentCreated { path, expires_at } => {
                let path = PathBuf::from(path);
                assert!(path.is_file(), "success response must name a readable file");
                assert!(expires_at > 0);
                let _ = fs::remove_file(path);
            }
            other => panic!("expected attachment_created, got {other:?}"),
        }
    }

    #[test]
    fn request_dispatches_to_app_channel() {
        let (tx, mut rx) = crate::api::request_channel();
        let request = Request {
            id: "req_2".into(),
            method: Method::WorkspaceList(crate::api::schema::EmptyParams::default()),
        };

        let request_for_thread = request.clone();
        let thread = std::thread::spawn(move || {
            handle_request(
                request_for_thread,
                &tx,
                None,
                None,
                None,
                None,
                &crate::api::SharedServerName::new("test".to_string()),
                &undeclared_server_reach(),
                &undeclared_advertised_endpoint(),
                &crate::api::ApiLiveState::default(),
                &test_credentials(),
            )
        });

        let msg = rx.blocking_recv().unwrap();
        assert_eq!(msg.request.id, "req_2");
        msg.respond_to
            .send(
                serde_json::to_string(&SuccessResponse {
                    id: "req_2".into(),
                    result: ResponseResult::Ok {},
                })
                .unwrap(),
            )
            .unwrap();

        let response = thread.join().unwrap();
        let parsed: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed.id, "req_2");
    }

    #[test]
    fn dispatched_request_reports_response_write_completion() {
        let (api_tx, mut api_rx) = crate::api::request_channel();
        let (mut client, server, _path) = local_stream_pair("write-ack");
        client
            .write_all(br#"{"id":"req_write","method":"workspace.list","params":{}}"#)
            .unwrap();
        client.write_all(b"\n").unwrap();
        client.flush().unwrap();

        let running = Arc::new(AtomicBool::new(true));
        let server_running = Arc::clone(&running);
        let event_hub = EventHub::default();
        let server_thread = std::thread::spawn(move || {
            handle_connection(server, &api_tx, &event_hub, &server_running, None)
        });

        let msg = api_rx.blocking_recv().unwrap();
        let response_write_complete = msg
            .response_write_complete
            .expect("socket-dispatched requests include write completion");
        msg.respond_to
            .send(
                serde_json::to_string(&SuccessResponse {
                    id: msg.request.id,
                    result: ResponseResult::Ok {},
                })
                .unwrap(),
            )
            .unwrap();

        response_write_complete
            .recv_timeout(Duration::from_secs(1))
            .expect("response write completion");
        let response: SuccessResponse = serde_json::from_str(&read_line(&mut client)).unwrap();
        assert_eq!(response.id, "req_write");
        server_thread.join().unwrap().unwrap();
    }

    #[test]
    fn events_wait_agent_status_returns_initial_match() {
        let (api_tx, responder) =
            spawn_pane_get_responder(crate::api::schema::AgentStatus::Blocked);

        let (mut client, server, _path) = local_stream_pair("api-events-wait-initial");
        client
            .write_all(br#"{"id":"wait_1","method":"events.wait","params":{"match_event":{"event":"pane_agent_status_changed","pane_id":"pane_1","agent_status":"blocked"},"timeout_ms":1000}}"#)
            .unwrap();
        client.write_all(b"\n").unwrap();
        client.flush().unwrap();

        let running = Arc::new(AtomicBool::new(true));
        let event_hub = EventHub::default();
        handle_connection(server, &api_tx, &event_hub, &running, None).unwrap();

        let response: serde_json::Value = serde_json::from_str(&read_line(&mut client)).unwrap();
        assert_eq!(response["id"], "wait_1");
        assert_eq!(response["result"]["type"], "wait_matched");
        assert_eq!(
            response["result"]["event"]["data"]["agent_status"],
            "blocked"
        );
        drop(api_tx);
        responder.join().unwrap();
    }

    #[test]
    fn events_wait_agent_status_times_out_server_side() {
        let (api_tx, responder) =
            spawn_pane_get_responder(crate::api::schema::AgentStatus::Unknown);

        let (mut client, server, _path) = local_stream_pair("api-events-wait-timeout");
        client
            .write_all(br#"{"id":"wait_2","method":"events.wait","params":{"match_event":{"event":"pane_agent_status_changed","pane_id":"pane_1","agent_status":"blocked"},"timeout_ms":30}}"#)
            .unwrap();
        client.write_all(b"\n").unwrap();
        client.flush().unwrap();

        let running = Arc::new(AtomicBool::new(true));
        let event_hub = EventHub::default();
        handle_connection(server, &api_tx, &event_hub, &running, None).unwrap();

        let response: serde_json::Value = serde_json::from_str(&read_line(&mut client)).unwrap();
        assert_eq!(response["id"], "wait_2");
        assert_eq!(response["error"]["code"], "timeout");
        assert_eq!(
            response["error"]["message"],
            "timed out waiting for event match"
        );
        drop(api_tx);
        responder.join().unwrap();
    }

    #[test]
    fn events_wait_agent_status_returns_not_found_when_pane_closes() {
        let event_hub = EventHub::default();
        let responder_event_hub = event_hub.clone();
        let (api_tx, mut api_rx) = crate::api::request_channel();
        let responder = std::thread::spawn(move || {
            let mut pane_get_count = 0;
            while let Some(msg) = api_rx.blocking_recv() {
                let Method::PaneGet(_) = msg.request.method else {
                    panic!("unexpected request: {:?}", msg.request.method);
                };
                pane_get_count += 1;
                let response = if pane_get_count == 1 {
                    serde_json::to_string(&SuccessResponse {
                        id: msg.request.id,
                        result: ResponseResult::PaneInfo {
                            pane: pane_info("pane_1", crate::api::schema::AgentStatus::Unknown),
                        },
                    })
                    .unwrap()
                } else {
                    if pane_get_count == 2 {
                        responder_event_hub.push(crate::api::schema::EventEnvelope {
                            event: crate::api::schema::EventKind::PaneClosed,
                            data: crate::api::schema::EventData::PaneClosed {
                                privacy: Default::default(),
                                pane_id: "pane_1".into(),
                                workspace_id: "ws_1".into(),
                            },
                        });
                    }
                    error_response_json(
                        msg.request.id,
                        "pane_not_found",
                        "pane pane_1 not found".into(),
                    )
                };
                msg.respond_to.send(response).unwrap();
            }
        });

        let (mut client, server, _path) = local_stream_pair("wait-close");
        client
            .write_all(br#"{"id":"wait_close","method":"events.wait","params":{"match_event":{"event":"pane_agent_status_changed","pane_id":"pane_1","agent_status":"done"},"timeout_ms":500}}"#)
            .unwrap();
        client.write_all(b"\n").unwrap();
        client.flush().unwrap();

        let running = Arc::new(AtomicBool::new(true));
        handle_connection(server, &api_tx, &event_hub, &running, None).unwrap();

        let response: serde_json::Value = serde_json::from_str(&read_line(&mut client)).unwrap();
        assert_eq!(response["id"], "wait_close");
        assert_eq!(response["error"]["code"], "pane_not_found");
        assert_eq!(response["error"]["message"], "pane pane_1 not found");
        drop(api_tx);
        responder.join().unwrap();
    }

    #[test]
    fn wait_for_output_new_matches_after_existing_lines_scroll() {
        let (mut client, server, path) = local_stream_pair("wait-new");
        let (api_tx, mut api_rx) = crate::api::request_channel();
        let responder = std::thread::spawn(move || {
            for (revision, text) in [
                "first\nMARKER\nlast",
                "first\nMARKER\nlast",
                "MARKER\nlast\necho MARKER",
                "last\necho MARKER\nMARKER",
            ]
            .into_iter()
            .enumerate()
            {
                let msg = api_rx.blocking_recv().expect("wait should keep polling");
                let Method::PaneRead(params) = msg.request.method else {
                    panic!("expected a pane read")
                };
                assert_eq!(params.lines, Some(3));
                let read = serde_json::json!({
                    "pane_id": params.pane_id, "workspace_id": "w1", "tab_id": "t1",
                    "source": params.source, "format": params.format, "text": text,
                    "revision": revision, "truncated": true
                });
                msg.respond_to
                    .send(
                        serde_json::json!({
                            "id": msg.request.id, "result": {"type": "pane_read", "read": read}
                        })
                        .to_string(),
                    )
                    .unwrap();
            }
        });
        writeln!(
            client,
            "{}",
            serde_json::json!({
                "id": "wait", "method": "pane.wait_for_output", "params": {
                    "pane_id": "p1", "source": "recent", "lines": 3, "new_only": true,
                    "match": {"type": "regex", "value": "^MARKER$"}, "timeout_ms": 5000
                }
            })
        )
        .unwrap();
        handle_connection(
            server,
            &api_tx,
            &EventHub::default(),
            &Arc::new(AtomicBool::new(true)),
            None,
        )
        .unwrap();
        drop(api_tx);
        responder.join().unwrap();
        let response: serde_json::Value = serde_json::from_str(&read_line(&mut client)).unwrap();
        assert_eq!(response["result"]["matched_line"], "MARKER");
        assert_eq!(response["result"]["revision"], 3);
        assert_eq!(
            response["result"]["read"]["text"],
            "last\necho MARKER\nMARKER"
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn wait_for_output_stops_when_client_disconnects() {
        let (api_tx, mut api_rx) = crate::api::request_channel();
        let (first_read_tx, first_read_rx) = std::sync::mpsc::channel();
        let responder = std::thread::spawn(move || {
            let mut notified = false;
            while let Some(msg) = api_rx.blocking_recv() {
                assert!(matches!(msg.request.method, Method::PaneRead(_)));
                if !notified {
                    first_read_tx.send(()).unwrap();
                    notified = true;
                }
                msg.respond_to
                    .send(
                        serde_json::to_string(&SuccessResponse {
                            id: msg.request.id,
                            result: ResponseResult::PaneRead {
                                read: crate::api::schema::PaneReadResult {
                                    privacy: Default::default(),
                                    cols: None,
                                    pane_id: "pane_1".into(),
                                    workspace_id: "ws_1".into(),
                                    tab_id: "tab_1".into(),
                                    source: crate::api::schema::ReadSource::RecentUnwrapped,
                                    format: crate::api::schema::ReadFormat::Text,
                                    text: String::new(),
                                    files: None,
                                    commits: None,
                                    folders: None,
                                    prompt_pictures: None,
                                    issue_base: None,
                                    revision: 0,
                                    truncated: false,
                                    effective_offset: None,
                                    has_more: None,
                                    alternate_screen: None,
                                    continuity: None,
                                    continued: None,
                                    pictures: None,
                                    cell_px: None,
                                },
                            },
                        })
                        .unwrap(),
                    )
                    .unwrap();
            }
        });

        let (mut client, server, _path) = local_stream_pair("api-wait-disconnect");
        client
            .write_all(br#"{"id":"req_wait","method":"pane.wait_for_output","params":{"pane_id":"pane_1","source":"recent","match":{"type":"substring","value":"never"}}}"#)
            .unwrap();
        client.write_all(b"\n").unwrap();
        client.flush().unwrap();

        let running = Arc::new(AtomicBool::new(true));
        let server_running = Arc::clone(&running);
        let event_hub = EventHub::default();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let server_thread = std::thread::spawn(move || {
            let result = handle_connection(server, &api_tx, &event_hub, &server_running, None);
            done_tx.send(result).unwrap();
        });

        first_read_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(client);

        let result = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(result.is_ok());

        server_thread.join().unwrap();
        drop(running);
        responder.join().unwrap();
    }

    #[test]
    fn invalid_requests_preserve_only_unambiguous_string_ids() {
        let cases = [
            (
                r#"{"id":"mine","method":"pane.report_agent","params":{"pane_id":"w1:p1","status":"working","source":"x"}}"#,
                "mine",
            ),
            (r#"{"id":"escaped\"id","method":"unknown"}"#, "escaped\"id"),
            (r#"{"method":"unknown","params":{"id":"nested"}}"#, ""),
            (r#"{"id":123,"method":"unknown"}"#, ""),
            (
                r#"{"id":"first","id":"second","method":"ping","params":{}}"#,
                "",
            ),
            (r#"{"id":"truncated","method":"ping""#, ""),
            (r#"["not-an-object"]"#, ""),
        ];
        for (request, expected_id) in cases {
            let (api_tx, mut api_rx) = crate::api::request_channel();
            let (mut client, server, path) = local_stream_pair("invalid-request-id");
            writeln!(client, "{request}").unwrap();
            let running = Arc::new(AtomicBool::new(true));
            handle_connection(server, &api_tx, &EventHub::default(), &running, None).unwrap();

            let mut response = String::new();
            BufReader::new(client)
                .read_to_string(&mut response)
                .unwrap();
            let response: ErrorResponse = serde_json::from_str(&response).unwrap();
            assert_eq!(response.id, expected_id, "{request}");
            assert_eq!(response.error.code, "invalid_request");
            assert!(response.error.message.starts_with("invalid request: "));
            assert!(
                api_rx.try_recv().is_err(),
                "invalid requests must not dispatch"
            );
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn subscription_setup_errors_preserve_request_id_and_reject_entire_stream() {
        let (api_tx, mut api_rx) = crate::api::request_channel();
        let event_hub = EventHub::default();
        let responder_event_hub = event_hub.clone();
        let responder = std::thread::spawn(move || {
            let msg = api_rx.blocking_recv().unwrap();
            let Method::PaneGet(params) = msg.request.method else {
                panic!("unexpected request: {:?}", msg.request.method);
            };
            assert_eq!(params.pane_id, "w999:p9");
            responder_event_hub.push(crate::api::schema::EventEnvelope {
                event: crate::api::schema::EventKind::PaneClosed,
                data: crate::api::schema::EventData::PaneClosed {
                    privacy: Default::default(),
                    pane_id: "w999:p9".into(),
                    workspace_id: "w999".into(),
                },
            });
            msg.respond_to
                .send(error_response_json(
                    msg.request.id,
                    "pane_not_found",
                    "pane w999:p9 not found".into(),
                ))
                .unwrap();
            assert!(
                api_rx.blocking_recv().is_none(),
                "rejection must not start polling"
            );
        });
        let (mut client, server, path) = local_stream_pair("subscription-error-id");
        let request = r#"{"id":"panefold:events","method":"events.subscribe","params":{"subscriptions":[{"type":"workspace.created"},{"type":"pane.closed"},{"type":"pane.agent_status_changed","pane_id":"w999:p9"}]}}"#;
        writeln!(client, "{request}").unwrap();
        let running = Arc::new(AtomicBool::new(true));
        handle_connection(server, &api_tx, &event_hub, &running, None).unwrap();
        drop(api_tx);
        responder.join().unwrap();

        let mut response = String::new();
        BufReader::new(client)
            .read_to_string(&mut response)
            .unwrap();
        let response: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(response.id, "panefold:events");
        assert_eq!(response.error.code, "pane_not_found");
        assert_eq!(response.error.message, "pane w999:p9 not found");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn subscriptions_stop_when_client_disconnects() {
        let (api_tx, _api_rx) = crate::api::request_channel();
        let (mut client, server, _path) = local_stream_pair("api-sub-disconnect");
        client
            .write_all(
                br#"{"id":"sub_1","method":"events.subscribe","params":{"subscriptions":[{"type":"workspace.created"}]}}"#,
            )
            .unwrap();
        client.write_all(b"\n").unwrap();
        client.flush().unwrap();

        let running = Arc::new(AtomicBool::new(true));
        let server_running = Arc::clone(&running);
        let event_hub = EventHub::default();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let server_thread = std::thread::spawn(move || {
            let result = handle_connection(server, &api_tx, &event_hub, &server_running, None);
            done_tx.send(result).unwrap();
        });

        let ack = read_line(&mut client);
        let ack: serde_json::Value = serde_json::from_str(&ack).unwrap();
        assert_eq!(ack["result"]["type"], "subscription_started");
        assert_eq!(ack["id"], "sub_1");

        drop(client);

        let result = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(result.is_ok());
        server_thread.join().unwrap();
    }

    #[test]
    fn live_only_subscribe_skips_ring_replay_and_streams_post_subscribe_events() {
        let (api_tx, _api_rx) = crate::api::request_channel();
        let (mut client, server, _path) = local_stream_pair("api-sub-live-only");
        client
            .set_recv_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .write_all(
                br#"{"id":"sub_live","method":"events.subscribe","params":{"subscriptions":[{"type":"workspace.created"}],"live_only":true}}"#,
            )
            .unwrap();
        client.write_all(b"\n").unwrap();
        client.flush().unwrap();

        let running = Arc::new(AtomicBool::new(true));
        let server_running = Arc::clone(&running);
        let event_hub = EventHub::default();
        event_hub.push(workspace_created_event("ring-before-subscribe"));
        let server_event_hub = event_hub.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let server_thread = std::thread::spawn(move || {
            let result =
                handle_connection(server, &api_tx, &server_event_hub, &server_running, None);
            done_tx.send(result).unwrap();
        });

        let mut reader = BufReader::new(&mut client);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let ack: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ack["result"]["type"], "subscription_started");

        event_hub.push(workspace_created_event("live-after-subscribe"));
        line.clear();
        reader.read_line(&mut line).unwrap();
        let event: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(event["event"], "workspace_created");
        assert_eq!(
            event["data"]["workspace"]["workspace_id"],
            "live-after-subscribe"
        );

        drop(reader);
        drop(client);
        let result = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(result.is_ok());
        server_thread.join().unwrap();
    }

    #[test]
    fn live_only_subscribe_skips_ring_replay_for_layout_updated() {
        let (api_tx, _api_rx) = crate::api::request_channel();
        let (mut client, server, _path) = local_stream_pair("api-sub-live-only-layout");
        client
            .set_recv_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .write_all(
                br#"{"id":"sub_live_layout","method":"events.subscribe","params":{"subscriptions":[{"type":"layout.updated"}],"live_only":true}}"#,
            )
            .unwrap();
        client.write_all(b"\n").unwrap();
        client.flush().unwrap();

        let running = Arc::new(AtomicBool::new(true));
        let server_running = Arc::clone(&running);
        let event_hub = EventHub::default();
        event_hub.push(layout_updated_event("tab-ring-before-subscribe"));
        let server_event_hub = event_hub.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let server_thread = std::thread::spawn(move || {
            let result =
                handle_connection(server, &api_tx, &server_event_hub, &server_running, None);
            done_tx.send(result).unwrap();
        });

        let mut reader = BufReader::new(&mut client);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let ack: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ack["result"]["type"], "subscription_started");

        event_hub.push(layout_updated_event("tab-live-after-subscribe"));
        line.clear();
        reader.read_line(&mut line).unwrap();
        let event: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(event["event"], "layout_updated");
        assert_eq!(
            event["data"]["layout"]["tab_id"],
            "tab-live-after-subscribe"
        );

        drop(reader);
        drop(client);
        let result = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(result.is_ok());
        server_thread.join().unwrap();
    }

    #[test]
    fn subscriptions_stop_when_server_shuts_down() {
        let (api_tx, _api_rx) = crate::api::request_channel();
        let (mut client, server, _path) = local_stream_pair("api-sub-shutdown");
        client
            .write_all(
                br#"{"id":"sub_2","method":"events.subscribe","params":{"subscriptions":[{"type":"workspace.created"}]}}"#,
            )
            .unwrap();
        client.write_all(b"\n").unwrap();
        client.flush().unwrap();

        let running = Arc::new(AtomicBool::new(true));
        let server_running = Arc::clone(&running);
        let event_hub = EventHub::default();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let server_thread = std::thread::spawn(move || {
            let result = handle_connection(server, &api_tx, &event_hub, &server_running, None);
            done_tx.send(result).unwrap();
        });

        let ack = read_line(&mut client);
        let ack: serde_json::Value = serde_json::from_str(&ack).unwrap();
        assert_eq!(ack["result"]["type"], "subscription_started");

        running.store(false, Ordering::Relaxed);

        let result = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(result.is_ok());
        server_thread.join().unwrap();
    }

    /// A preface carries a pane's prompts and answers to the client that
    /// asked, and to nowhere else: not a word of either reaches the API's
    /// tracing, at any level, on any thread the request ran on.
    #[test]
    fn preface_bodies_never_reach_api_tracing() {
        #[derive(Clone, Default)]
        struct Captured(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Captured {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let captured = Captured::default();
        let writer = captured.clone();
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish(),
        )
        .expect("this test owns its process's tracing");

        // The request reads records filed under the operator's home, so the
        // test gives the process one of its own.
        const SESSION: &str = "0f6e0c2a-5b1d-4c8e-9a7f-3e2d1c0b9a88";
        let home = unique_test_path("preface-home");
        let record = home.join(format!(
            ".claude/projects/-invented-harbour/{SESSION}.jsonl"
        ));
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        fs::write(
            &record,
            include_str!("../preface/fixtures/claude-record.jsonl"),
        )
        .unwrap();
        std::env::set_var("HOME", &home);

        let screen = [
            "\u{276f} also keep the old pier names",
            "\u{23fa} Chunked by pier, and the old pier names are kept.",
            "\u{276f} ship the pier map",
            "  with the legend",
            "\u{23fa} Section 1. The pier map ships with its legend.",
            "\u{276f} and print it for the harbour office",
            "\u{276f} ",
        ]
        .join("\n");
        let (api_tx, mut api_rx) = crate::api::request_channel();
        let responder = std::thread::spawn(move || {
            while let Some(msg) = api_rx.blocking_recv() {
                let result = match msg.request.method {
                    Method::PaneGet(_) => {
                        let mut pane = pane_info("pane_1", crate::api::schema::AgentStatus::Idle);
                        pane.agent_session = Some(crate::api::schema::AgentSessionInfo {
                            source: "herdr:claude".into(),
                            agent: "claude".into(),
                            kind: crate::agent_resume::AgentSessionRefKind::Id,
                            value: SESSION.into(),
                            record_path: None,
                        });
                        ResponseResult::PaneInfo { pane }
                    }
                    Method::PaneRead(params) => ResponseResult::PaneRead {
                        read: crate::api::schema::PaneReadResult {
                            privacy: Default::default(),
                            cols: None,
                            pane_id: params.pane_id,
                            workspace_id: "ws_1".into(),
                            tab_id: "tab_1".into(),
                            source: params.source,
                            format: params.format,
                            text: screen.clone(),
                            files: None,
                            commits: None,
                            folders: None,
                            prompt_pictures: None,
                            issue_base: None,
                            revision: 0,
                            truncated: false,
                            effective_offset: Some(0),
                            has_more: Some(false),
                            alternate_screen: None,
                            continuity: None,
                            continued: None,
                            pictures: None,
                            cell_px: None,
                        },
                    },
                    other => panic!("unexpected request: {other:?}"),
                };
                msg.respond_to
                    .send(
                        serde_json::to_string(&SuccessResponse {
                            id: msg.request.id,
                            result,
                        })
                        .unwrap(),
                    )
                    .unwrap();
            }
        });

        let (mut client, server, _path) = local_stream_pair("preface-tracing");
        client
            .write_all(br#"{"id":"req_preface","method":"pane.preface","params":{"pane_id":"pane_1","top_offset":null,"top_lines":null,"max_turns":50}}"#)
            .unwrap();
        client.write_all(b"\n").unwrap();
        client.flush().unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let event_hub = EventHub::default();
        let connection = std::thread::spawn(move || {
            handle_connection(server, &api_tx, &event_hub, &running, None)
        });
        let response: SuccessResponse = serde_json::from_str(&read_line(&mut client)).unwrap();
        drop(client);
        connection.join().unwrap().unwrap();
        responder.join().unwrap();

        let ResponseResult::Preface {
            preface: Some(preface),
            ..
        } = response.result
        else {
            panic!("expected a preface, got {:?}", response.result);
        };
        let bodies: Vec<String> = preface
            .turns
            .iter()
            .flat_map(|turn| [turn.prompt.clone(), turn.answer.clone()])
            .flatten()
            .collect();
        assert_eq!(
            bodies.len(),
            6,
            "the preface served its prompts and answers"
        );

        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        // The capture saw this very request, so its silence about the
        // bodies is evidence rather than an empty instrument.
        assert!(
            log.contains("pane.preface"),
            "the request was traced: {log}"
        );
        assert!(log.contains("api.preface"), "the outcome was traced: {log}");
        for body in &bodies {
            for line in body.lines().filter(|line| line.len() >= 12) {
                let probe: String = line.chars().take(24).collect();
                assert!(!log.contains(&probe), "a body reached tracing: {probe:?}");
            }
        }
        let _ = fs::remove_dir_all(&home);
    }
}
