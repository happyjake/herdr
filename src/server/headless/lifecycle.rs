use super::*;

const LIVE_HANDOFF_RESPONSE_WRITE_TIMEOUT: Duration = Duration::from_secs(6);

pub(super) fn wait_for_live_handoff_response_write(
    response_write_complete: Option<std::sync::mpsc::Receiver<()>>,
) {
    let Some(response_write_complete) = response_write_complete else {
        return;
    };

    match response_write_complete.recv_timeout(LIVE_HANDOFF_RESPONSE_WRITE_TIMEOUT) {
        Ok(()) => {}
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            warn!("timed out waiting for live handoff response write; old server exiting");
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            warn!("live handoff response writer disconnected; old server exiting");
        }
    }
}

impl HeadlessServer {
    #[cfg(unix)]
    pub(super) fn perform_live_handoff(
        &mut self,
        params: crate::api::schema::ServerLiveHandoffParams,
    ) -> io::Result<()> {
        info!("starting live handoff");
        let import_exe = params.import_exe.as_deref().map(std::path::PathBuf::from);
        let mut private_panes = std::collections::BTreeMap::new();
        for ws in &self.app.state.workspaces {
            if let Some(private) = ws.private_pane() {
                let [tab] = ws.tabs.as_slice() else {
                    return Err(io::ErrorKind::InvalidData.into());
                };
                if tab.layout.pane_count() != 1 || tab.panes.len() != 1 {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let folder = self
                    .app
                    .private_folders
                    .get(&tab.root_pane)
                    .ok_or(io::ErrorKind::InvalidData)?;
                private_panes.insert(
                    ws.id.clone(),
                    (
                        private.rig.clone(),
                        private.instance.clone(),
                        folder.directory_id()?,
                        folder.leader_start(),
                    ),
                );
            }
        }
        let socket_path = crate::server::handoff::handoff_socket_path();
        let token = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let listener = match crate::server::handoff::bind_listener(&socket_path) {
            Ok(listener) => listener,
            Err(err) => {
                self.handoff_in_progress = false;
                return Err(err);
            }
        };

        let mut pane_by_terminal = HashMap::new();
        for ws in &self.app.state.workspaces {
            for tab in &ws.tabs {
                for (pane_id, pane) in &tab.panes {
                    pane_by_terminal.insert(pane.attached_terminal_id.clone(), pane_id.raw());
                }
            }
        }

        self.handoff_in_progress = true;
        self.app.end_password_requests_for_shutdown();
        if !self.app.password_requests.record.drain() {
            self.rollback_handoff_before_commit(&socket_path, &[]);
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "password request record did not finish before handoff",
            ));
        }
        self.disconnect_all_clients_for_handoff();
        let _ = reject_pending_client_connections(&self.client_listener);

        let mut paused_terminal_ids = Vec::new();
        let mut private_masters = HashMap::new();
        let mut exited_panes = Vec::new();
        for (terminal_id, &raw) in &pane_by_terminal {
            let pane = crate::layout::PaneId::from_raw(raw);
            let folder = self.app.private_folders.get(&pane);
            if folder.is_some_and(|folder| folder.leader_ended()) {
                exited_panes.push((terminal_id.clone(), pane));
                continue;
            }
            if let Some(runtime) = self.app.terminal_runtimes.get(terminal_id) {
                let paused = runtime
                    .pause_handoff_reader(Duration::from_secs(2))
                    .and_then(|()| {
                        paused_terminal_ids.push(terminal_id.clone());
                        if folder.is_some() {
                            use std::os::fd::{FromRawFd, OwnedFd};
                            let raw = runtime.duplicate_handoff_fd()?;
                            // The actor returns a new, owned descriptor.
                            private_masters
                                .insert(terminal_id.clone(), unsafe { OwnedFd::from_raw_fd(raw) });
                        }
                        Ok(())
                    });
                if let Err(err) = paused {
                    if folder.is_some_and(|folder| folder.leader_ended()) {
                        exited_panes.push((terminal_id.clone(), pane));
                        continue;
                    }
                    self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                    return Err(err);
                }
            }
        }
        for (terminal, pane) in exited_panes {
            pane_by_terminal.remove(&terminal);
            if let Some((ws, _)) = self.app.find_pane(pane) {
                private_panes.remove(&self.app.public_workspace_id(ws));
            }
            self.app.retire_exited_private_pane(pane);
        }

        // The replacement replays this file before accepting new reports.
        self.app.drain_logbook();
        let mut snapshot = crate::persist::capture(
            &self.app.state.workspaces,
            &self.app.state.terminals,
            &self.app.terminal_runtimes,
            self.app.state.active,
            self.app.state.selected,
        );

        for (index, ws) in self.app.state.workspaces.iter().enumerate() {
            if ws.is_private() {
                snapshot.workspaces.insert(
                    index,
                    crate::persist::capture_workspace(
                        ws,
                        &self.app.state.terminals,
                        &self.app.terminal_runtimes,
                    ),
                );
            }
        }
        snapshot.active = self.app.state.active;
        snapshot.selected = self.app.state.selected;
        // Divide the aggregate replay budget fairly so the one-line manifest
        // stays under the importer's frame limit even at max pane count.
        let replay_budget = crate::server::handoff::MAX_REPLAY_BYTES_PER_PANE
            .min(crate::server::handoff::MAX_REPLAY_BYTES_TOTAL / pane_by_terminal.len().max(1));
        let mut handoff_entries = Vec::new();
        for (terminal_id, runtime) in self.app.terminal_runtimes.iter() {
            let Some(pane_id) = pane_by_terminal.get(terminal_id).copied() else {
                continue;
            };
            let terminal = self.app.state.terminals.get(terminal_id);
            let mut handoff_runtime = runtime
                .handoff_runtime_state(pane_id, terminal.and_then(|t| t.effective_known_agent()));
            if let Some(terminal) = terminal {
                handoff_runtime.agent_state = terminal.handoff_agent_state();
                handoff_runtime.last_agent_state_change_seq = terminal.last_agent_state_change_seq;
                handoff_runtime.last_agent_completion_seq = terminal.last_agent_completion_seq;
                handoff_runtime.sequence_baseline = Some(terminal.handoff_sequence_baseline());
            }
            handoff_runtime.initial_history_ansi = runtime.handoff_history_ansi(replay_budget);
            handoff_entries.push((terminal_id.clone(), handoff_runtime));
        }

        let panes = handoff_entries
            .iter()
            .map(|(_, runtime)| runtime.clone())
            .collect();
        let mut manifest = crate::server::handoff::manifest_for(
            snapshot,
            panes,
            params.expected_protocol,
            params.expected_version,
            self.api_window_title.clone(),
            self.host_shutdown_intent.get(),
        );
        let retired = self
            .app
            .private_cleanups
            .iter()
            .map(|cleanup| cleanup.for_handoff())
            .collect::<io::Result<Vec<_>>>();
        match retired {
            Ok(records) => manifest.retired_private = records.into_iter().flatten().collect(),
            Err(err) => {
                self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                return Err(err);
            }
        }
        if !private_panes.is_empty() || !manifest.retired_private.is_empty() {
            manifest.version = crate::server::handoff::PRIVATE_HANDOFF_VERSION;
            manifest.private_panes = private_panes;
            manifest.last_public_workspace = self.app.state.last_public_workspace.clone();
        }
        manifest.next_agent_state_change_seq = self.app.state.next_agent_state_change_seq;
        manifest.private_state_changes = self.app.state.private_state_changes;
        if manifest.private_state_changes != 0 {
            for (idx, ws) in self.app.state.workspaces.iter().enumerate() {
                for &pane in ws.public_pane_numbers.keys() {
                    let Some(terminal) = ws
                        .terminal_id(pane)
                        .and_then(|id| self.app.state.terminals.get(id))
                    else {
                        continue;
                    };
                    if terminal.public_sequence_offsets != [0; 2] {
                        if let Some(id) = self.app.public_pane_id(idx, pane) {
                            manifest
                                .public_sequence_offsets
                                .insert(id, terminal.public_sequence_offsets);
                        }
                    }
                }
            }
        }
        let mut import_child = match crate::server::handoff::spawn_handoff_import(
            import_exe.as_deref(),
            &socket_path,
            &token,
        ) {
            Ok(child) => child,
            Err(err) => {
                self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                return Err(err);
            }
        };
        let child_pid = import_child.id();
        info!(pid = child_pid, socket = %socket_path.display(), "spawned handoff import server");

        let mut fds = Vec::new();
        let duplicate_result = (|| {
            for (terminal_id, _) in &handoff_entries {
                if let Some(master) = private_masters.remove(terminal_id) {
                    use std::os::fd::IntoRawFd;
                    fds.push(master.into_raw_fd());
                    continue;
                }
                let Some(runtime) = self.app.terminal_runtimes.get(terminal_id) else {
                    continue;
                };
                fds.push(runtime.duplicate_handoff_fd()?);
            }
            Ok::<(), io::Error>(())
        })();
        if let Err(err) = duplicate_result {
            for fd in fds {
                let _ = unsafe { libc::close(fd) };
            }
            crate::server::handoff::cleanup_failed_import_child(&mut import_child);
            self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
            return Err(err);
        }

        let (mut stream, replay_transport) = match crate::server::handoff::accept_and_validate_on(
            listener,
            &socket_path,
            &token,
            &manifest,
        ) {
            Ok(accepted) => accepted,
            Err(err) => {
                for fd in fds {
                    let _ = unsafe { libc::close(fd) };
                }
                crate::server::handoff::cleanup_failed_import_child(&mut import_child);
                self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                return Err(err);
            }
        };

        let send_result = match replay_transport {
            crate::server::handoff::ReplayTransport::InlineLegacy => {
                let inline_replay_bytes: usize = handoff_entries
                    .iter()
                    .map(|(_, runtime)| runtime.initial_history_ansi.as_deref().map_or(0, str::len))
                    .sum();
                let send_result =
                    crate::server::handoff::send_fds_and_wait_restored(&mut stream, &fds);
                if let Ok(fd_stats) = &send_result {
                    info!(
                        panes = handoff_entries.len(),
                        replay_bytes = inline_replay_bytes,
                        fd_retries = fd_stats.retries,
                        fd_waited_ms = fd_stats.waited.as_millis() as u64,
                        transport = "inline-legacy",
                        "live handoff replay exported"
                    );
                }
                send_result.map(|_| ())
            }
            crate::server::handoff::ReplayTransport::ReplayFrames => {
                // The manifest already carried a legacy-budget replay inline;
                // the importer that acknowledged frames replaces it with each
                // pane's budgeted scrollback. Pane readers stay paused for the
                // whole handoff, so rendering frame by frame here cannot
                // capture content past the snapshot. One pane's frame is
                // materialized at a time instead of every pane's at once, and
                // frames go before the descriptors so no plain bytes follow a
                // descriptor batch on the stream (see receive).
                // Count actual ANSI bytes one pane at a time. The second pass
                // renders the same paused terminals; no all-pane payload copy
                // or terminal-storage-to-ANSI expansion estimate is needed.
                let history_sizes: Vec<usize> = handoff_entries
                    .iter()
                    .map(|(terminal_id, _)| {
                        self.app
                            .terminal_runtimes
                            .get(terminal_id)
                            .and_then(|runtime| runtime.handoff_history_ansi(usize::MAX))
                            .map_or(0, |history| history.len())
                    })
                    .collect();
                let frame_budgets = crate::server::handoff::replay_frame_budgets(&history_sizes);
                let send_frames = (|| {
                    let mut replay_bytes = 0usize;
                    let mut panes_cut = 0usize;
                    let mut bytes_dropped = 0usize;
                    for (index, (terminal_id, _)) in handoff_entries.iter().enumerate() {
                        let history = self
                            .app
                            .terminal_runtimes
                            .get(terminal_id)
                            .and_then(|runtime| runtime.handoff_history_ansi(usize::MAX))
                            .unwrap_or_default();
                        let (history, dropped) = crate::server::handoff::budget_replay_frame(
                            history,
                            frame_budgets[index],
                        )?;
                        replay_bytes += history.len();
                        panes_cut += usize::from(dropped != 0);
                        bytes_dropped += dropped;
                        crate::server::handoff::send_replay_frame(
                            &mut stream,
                            index as u32,
                            Some(&history),
                        )?;
                    }
                    let deadline = std::time::Instant::now()
                        + crate::server::handoff::replay_restored_timeout(replay_bytes);
                    let fd_stats = crate::server::handoff::send_fds(&stream, &fds, deadline)?;
                    crate::server::handoff::wait_restored(
                        &mut stream,
                        deadline.saturating_duration_since(std::time::Instant::now()),
                    )?;
                    Ok::<_, io::Error>((replay_bytes, panes_cut, bytes_dropped, fd_stats))
                })();
                send_frames.map(|(replay_bytes, panes_cut, bytes_dropped, fd_stats)| {
                    info!(
                        panes = handoff_entries.len(),
                        replay_bytes,
                        panes_cut,
                        bytes_dropped,
                        fd_retries = fd_stats.retries,
                        fd_waited_ms = fd_stats.waited.as_millis() as u64,
                        transport = "frames",
                        "live handoff replay exported"
                    );
                })
            }
        };
        for fd in fds {
            let _ = unsafe { libc::close(fd) };
        }
        if let Err(err) = send_result {
            crate::server::handoff::cleanup_failed_import_child(&mut import_child);
            self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
            return Err(err);
        }

        if let Some(api_server) = &self.api_server {
            let _ = api_server.remove_socket_file_if_owned();
        } else {
            let _ = std::fs::remove_file(crate::api::socket_path());
        }
        let _ = remove_socket_file_if_owned(&self.client_socket_path, &self.client_socket_identity);
        // A TCP port, unlike a unix socket path, cannot be bound twice: drop
        // the websocket listener now so the replacement server can bind it.
        // Live websocket clients are disconnected here and reconnect to the
        // replacement server; restore_public_sockets_after_failed_handoff
        // rebinds on rollback. A reload rotates only the live listener's
        // token slot, which the drop clears, so carry the live token into
        // the stored config first or the rebind would revert to the token
        // the server started with.
        let mut websocket_api_config = self.websocket_api_config.clone();
        if let Some(server) = &self.websocket_server {
            websocket_api_config.token = Some(server.shared_token().current());
        }
        self.set_websocket_api(websocket_api_config, None);
        if let Err(err) = crate::server::handoff::wait_ready(&mut stream) {
            crate::server::handoff::cleanup_failed_import_child(&mut import_child);
            match self.wait_then_restore_public_sockets_after_failed_handoff() {
                Ok(()) => {
                    self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                }
                Err(restore_err) => {
                    self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                    return Err(io::Error::other(format!(
                        "handoff replacement server did not become ready: {err}; old server could not restore public sockets: {restore_err}"
                    )));
                }
            }
            return Err(io::Error::other(format!(
                "handoff replacement server did not become ready: {err}"
            )));
        }
        if let Err(err) = crate::platform::private_folder::commit_handoff(
            self.app.private_folders.values_mut(),
            || crate::server::handoff::report_committed(&mut stream),
        ) {
            crate::server::handoff::cleanup_failed_import_child(&mut import_child);
            match self.wait_then_restore_public_sockets_after_failed_handoff() {
                Ok(()) => {
                    self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                }
                Err(restore_err) => {
                    self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                    return Err(io::Error::other(format!(
                        "handoff replacement server was ready, but commit failed: {err}; old server could not restore public sockets: {restore_err}"
                    )));
                }
            }
            return Err(err);
        }

        for (terminal_id, runtime) in self.app.terminal_runtimes.drain_for_handoff() {
            if !pane_by_terminal.contains_key(&terminal_id) {
                continue;
            }
            debug!(terminal = %terminal_id, "preserving pane runtime for handoff");
            runtime.preserve_for_handoff();
        }
        crate::server::handoff::wait_owned_ack(&mut stream);

        Ok(())
    }

    pub(super) fn finish_live_handoff_shutdown(&mut self) {
        self.app.shutdown_logbook();
        self.shutting_down = true;
        self.app.state.should_quit = true;
        self.app.policy.persist_session = false;
        info!("live handoff completed; old server exiting");
    }

    #[cfg(not(unix))]
    pub(super) fn perform_live_handoff(
        &mut self,
        _params: crate::api::schema::ServerLiveHandoffParams,
    ) -> io::Result<()> {
        Err(io::Error::other("live handoff is only supported on Unix"))
    }

    /// Attach the optional WebSocket API listener started for this server,
    /// with the config used to start it so a failed live handoff can rebind.
    /// Also hands the listener's expected-token slot to the app so config
    /// reloads rotate the bearer token on the live listener.
    pub(crate) fn set_websocket_api(
        &mut self,
        config: crate::config::WebSocketApiConfig,
        server: Option<api::WebSocketServerHandle>,
    ) {
        self.app.set_websocket_api_token(
            server
                .as_ref()
                .map(api::WebSocketServerHandle::shared_token),
        );
        self.websocket_api_config = config;
        self.websocket_server = server;
    }

    #[cfg(unix)]
    fn restore_public_sockets_after_failed_handoff(&mut self) -> io::Result<()> {
        let api_tx = self
            .api_tx
            .clone()
            .ok_or_else(|| io::Error::other("cannot restore api socket without api sender"))?;
        // Keep the live declaration slots across the failed handoff so an
        // earlier reload survives the restored listeners.
        let server_name = self
            .app
            .server_name
            .clone()
            .unwrap_or_else(|| api::SharedServerName::from_config(&self.websocket_api_config));
        let server_reach = self
            .app
            .server_reach
            .clone()
            .unwrap_or_else(|| api::SharedServerReach::from_config(&self.websocket_api_config));
        let advertised_endpoint = self.app.advertised_endpoint.clone().unwrap_or_else(|| {
            api::SharedAdvertisedEndpoint::from_config(&self.websocket_api_config)
        });
        let api_server = api::start_server_with_stop_control(
            api_tx.clone(),
            self.app.event_hub.clone(),
            self.server_stop.clone(),
            server_name.clone(),
            server_reach.clone(),
            advertised_endpoint.clone(),
            api::ApiLiveState {
                private_launcher: self.app.private_launcher.clone(),
                auto_close: self.app.auto_close.status.clone(),
                named_files: self.app.named_files.clone(),
                password_request_record: self.app.password_requests.record.clone(),
            },
        )?;
        let websocket_server = api::start_websocket_server(
            &self.websocket_api_config,
            api_tx,
            self.app.event_hub.clone(),
            server_name,
            server_reach,
            advertised_endpoint,
            api::ApiLiveState {
                private_launcher: self.app.private_launcher.clone(),
                auto_close: self.app.auto_close.status.clone(),
                named_files: self.app.named_files.clone(),
                password_request_record: self.app.password_requests.record.clone(),
            },
        )?;

        let client_path = client_socket_path();
        prepare_socket_path(&client_path)?;
        let listener = bind_local_listener(&client_path)?;
        restrict_socket_permissions(&client_path)?;
        let client_socket_identity = socket_file_identity(&client_path)?;
        listener.set_nonblocking(ListenerNonblockingMode::Accept)?;

        self.api_server = Some(api_server);
        let websocket_api_config = self.websocket_api_config.clone();
        self.set_websocket_api(websocket_api_config, websocket_server);
        self.client_listener = listener;
        self.client_socket_path = client_path;
        self.client_socket_identity = client_socket_identity;
        Ok(())
    }

    #[cfg(unix)]
    fn wait_then_restore_public_sockets_after_failed_handoff(&mut self) -> io::Result<()> {
        let timeout = crate::server::handoff::COMMIT_TIMEOUT + Duration::from_secs(2);
        wait_for_old_public_sockets_to_close(timeout)?;
        self.restore_public_sockets_after_failed_handoff()
    }

    #[cfg(unix)]
    fn rollback_handoff_before_commit(
        &mut self,
        socket_path: &Path,
        paused_terminal_ids: &[crate::terminal::TerminalId],
    ) {
        for terminal_id in paused_terminal_ids {
            if let Some(runtime) = self.app.terminal_runtimes.get(terminal_id) {
                runtime.set_handoff_reader_paused(false);
            }
        }
        self.handoff_in_progress = false;
        let _ = std::fs::remove_file(socket_path);
    }

    /// Initiates graceful shutdown.
    pub(super) fn initiate_shutdown(&mut self) {
        if self.shutting_down {
            return;
        }
        let reason = if self.host_shutdown_requested.load(Ordering::Acquire) {
            ShutdownReason::HostShutdown
        } else {
            self.server_stop
                .take_reason()
                .unwrap_or(ShutdownReason::Unknown)
        };
        info!(%reason, "server shutdown initiated");
        self.shutting_down = true;

        // Clear client-local host graphics, then send ServerShutdown to all connected clients.
        self.app.end_password_requests_for_shutdown();
        let shutdown_msg = ServerMessage::ServerShutdown {
            reason: Some("server is shutting down".to_owned()),
        };
        self.send_to_all_clients(shutdown_msg);

        // Give client writer threads a moment to flush the shutdown message.
        // A short sleep ensures the message is written to the socket before
        // we close the connections.
        std::thread::sleep(Duration::from_millis(50));

        // Signal the main loop to exit.
        self.should_quit.store(true, Ordering::Release);
        self.app.state.should_quit = true;
    }

    /// Completes the shutdown sequence: send ServerShutdown to clients,
    /// close client connections, remove socket files, and clean up.
    pub(super) async fn complete_shutdown(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            for (_, folder) in self.app.private_folders.drain() {
                self.app.private_cleanups.push(folder.receipt());
            }
            for cleanup in &self.app.private_cleanups {
                cleanup.stop_observing();
            }
            // Release directory locks before the next startup sweep. A passive
            // observer wakes on Stop even if the session is still populated.
            for mut cleanup in self.app.private_cleanups.drain(..) {
                while cleanup.done.changed().await.is_ok() {}
            }
        }
        info!("completing server shutdown");
        self.reject_late_client_connections().await;

        // Send ServerShutdown to all remaining clients.
        if !self.clients.is_empty() {
            let shutdown_msg = ServerMessage::ServerShutdown {
                reason: Some("server is shutting down".to_owned()),
            };
            self.send_to_all_clients(shutdown_msg);

            // Give writer threads a moment to flush before closing.
            std::thread::sleep(Duration::from_millis(50));
        }

        // Reject only the requests already queued when shutdown reached cleanup.
        self.reject_queued_api_requests_for_shutdown();
        if !self.app.password_requests.record.drain() {
            warn!("password request record did not finish before shutdown");
        }

        // Close all client connections.
        let staged_files = self
            .clients
            .drain()
            .flat_map(|(_, client)| client.staged_clipboard_files)
            .collect::<Vec<_>>();
        crate::server::clipboard_image::remove_files(staged_files);

        // Remove socket files.
        self.cleanup_sockets()?;

        Ok(())
    }

    /// Removes socket files created by the server.
    pub(super) fn cleanup_sockets(&self) -> io::Result<()> {
        if let Err(err) =
            remove_socket_file_if_owned(&self.client_socket_path, &self.client_socket_identity)
        {
            if err.kind() != io::ErrorKind::NotFound {
                warn!(
                    path = %self.client_socket_path.display(),
                    err = %err,
                    "failed to remove client socket on shutdown"
                );
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
pub(super) fn wait_for_old_public_sockets_to_close(timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    let api_socket = api::socket_path();
    let client_socket = client_socket_path();
    while Instant::now() < deadline {
        let api_open = api_socket.exists() && crate::ipc::connect_local_stream(&api_socket).is_ok();
        let client_open =
            client_socket.exists() && crate::ipc::connect_local_stream(&client_socket).is_ok();
        if !api_open && !client_open {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "old server sockets did not close before handoff import bind",
    ))
}
