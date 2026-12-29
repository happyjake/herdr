use super::*;

/// Run the headless server. This is the entry point called from main.rs.
pub fn run_server(args: &[String]) -> io::Result<()> {
    let launcher_warning = crate::platform::leave_launcher_job();
    crate::platform::ignore_server_hangup();
    let handoff_import = args.get(2).map(String::as_str) == Some("--handoff-import");
    // A handoff importer defers stop signals only once the handoff commits:
    // until then a stop ends it at once and the old server rolls back.
    if !handoff_import {
        crate::platform::defer_server_stop_signals();
    }
    let process_context = crate::platform::prepare_server_process(handoff_import);
    init_logging();
    if !handoff_import {
        crate::platform::watch_deferred_server_stop();
    }
    if let Some(warning) = launcher_warning {
        warn!("{warning}");
    }
    match process_context {
        Ok(true) => info!("server using persistent user service context"),
        Ok(false) => {}
        Err(err) => {
            warn!(%err, "could not select persistent user service context; retaining inherited context")
        }
    }
    crate::platform::raise_server_nofile_limit();

    if handoff_import {
        let socket_path = args
            .get(3)
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing handoff socket"))?;
        let token = args
            .get(4)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing handoff token"))?;
        return run_handoff_import_server(&socket_path, token);
    }

    let loaded_config = config::Config::load();
    #[cfg(windows)]
    if loaded_config.config.server.allow_unelevated_clients {
        crate::platform::allow_unelevated_clients();
    }
    #[cfg(unix)]
    let recovered = crate::platform::private_folder::sweep();
    #[cfg(not(unix))]
    crate::platform::private_folder::sweep();
    let (api_tx, api_rx) = crate::api::request_channel();
    let event_hub = api::EventHub::default();
    let server_stop = crate::server::shutdown::ServerStop::default();

    // The server declarations are shared by both API transports so their
    // pongs match, and by the app so config reloads update the live server.
    let server_name = api::SharedServerName::from_config(&loaded_config.config.websocket_api);
    let server_reach = api::SharedServerReach::from_config(&loaded_config.config.websocket_api);
    let advertised_endpoint =
        api::SharedAdvertisedEndpoint::from_config(&loaded_config.config.websocket_api);

    let live = api::ApiLiveState {
        private_launcher: loaded_config.config.private_panes.clone().into(),
        auto_close: crate::app::auto_close::SharedStatus::from_config(
            &loaded_config.config.auto_close,
        ),
        named_files: api::named_files::SharedNamedFiles::new(
            loaded_config.config.named_files.clone(),
        ),
        password_request_record: crate::password_request::Record::for_server(),
    };
    live.named_files.start_policy_worker();

    // Start the JSON API socket server.
    let _api_server = match api::start_server_with_stop_control(
        api_tx.clone(),
        event_hub.clone(),
        server_stop.clone(),
        server_name.clone(),
        server_reach.clone(),
        advertised_endpoint.clone(),
        live.clone(),
    ) {
        Ok(server) => server,
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
            eprintln!("error: herdr server is already running");
            eprintln!("api socket: {}", api::socket_path().display());
            std::process::exit(1);
        }
        Err(err) => return Err(err),
    };

    // Reserve the first block even when there is no layout to restore.
    crate::persist::workspace_ids::initialize();

    // Start the optional WebSocket API listener. Off unless configured; an
    // explicitly configured listener that cannot start is a startup error.
    let ws_server = match api::start_websocket_server(
        &loaded_config.config.websocket_api,
        api_tx.clone(),
        event_hub.clone(),
        server_name.clone(),
        server_reach.clone(),
        advertised_endpoint.clone(),
        live.clone(),
    ) {
        Ok(server) => server,
        Err(err) => {
            eprintln!("error: failed to start websocket api listener: {err}");
            std::process::exit(1);
        }
    };

    #[cfg(unix)]
    refresh_askpass();

    // agy and pi list their models by running a command; start now so the
    // first agent settings answer already holds both lists. pi lists from
    // the shell a new pane runs, as the agents it lists for do.
    api::warm_agy_models();
    api::warm_pi_models(pane_shell_launch(&loaded_config.config));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(io::Error::other)?;

    let result = rt.block_on(async {
        // Create the App (with AppState, event channels, etc.).
        let mut app = app::App::try_new(
            &loaded_config.config,
            app::AppPolicy::PRODUCTION,
            config::config_diagnostic_summary(&loaded_config.diagnostics),
            api_rx,
            event_hub,
        )?;
        #[cfg(unix)]
        app.private_cleanups.extend(recovered);
        app.attach_auto_close_status(live.auto_close.clone());
        app.private_launcher = live.private_launcher;
        app.named_files = live.named_files;
        app.password_requests.record = live.password_request_record;
        app.set_server_name(Some(server_name));
        app.set_server_reach(Some(server_reach));
        app.set_advertised_endpoint(Some(advertised_endpoint));
        seed_startup_workspace_if_empty(&mut app);

        // Create the headless server.
        let mut server = match HeadlessServer::new(
            app,
            &loaded_config.diagnostics,
            Some(api_tx.clone()),
            Some(_api_server),
            server_stop,
        ) {
            Ok(server) => server,
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                eprintln!("error: herdr server is already running");
                eprintln!("client socket: {}", client_socket_path().display());
                std::process::exit(1);
            }
            Err(err) => return Err(err),
        };
        server.set_websocket_api(loaded_config.config.websocket_api.clone(), ws_server);

        info!(
            api_socket = %api::socket_path().display(),
            client_socket = %client_socket_path().display(),
            "herdr server started"
        );
        print_ready_message(&api::socket_path(), &client_socket_path());
        server.app.run_plugin_startup_hooks();
        wait_at_test_startup_barrier();

        server.run().await
    });

    rt.shutdown_timeout(Duration::from_millis(100));
    crate::logging::shutdown("server");
    result
}

fn seed_startup_workspace_if_empty(app: &mut app::App) {
    let Some(cwd) = take_startup_cwd() else {
        return;
    };

    if !app.state.workspaces.is_empty() {
        info!(
            cwd = %cwd.display(),
            "restored session already has workspaces; ignoring startup cwd"
        );
        return;
    }

    match app.create_workspace_with_options(cwd.clone(), true) {
        Ok(_) => {
            info!(cwd = %cwd.display(), "created startup workspace");
        }
        Err(err) => {
            warn!(cwd = %cwd.display(), err = %err, "failed to create startup workspace");
            app.state.mode = app::Mode::Navigate;
        }
    }
}

fn take_startup_cwd() -> Option<PathBuf> {
    let cwd = std::env::var_os(crate::server::autodetect::STARTUP_CWD_ENV_VAR)?;
    std::env::remove_var(crate::server::autodetect::STARTUP_CWD_ENV_VAR);
    (!cwd.is_empty()).then(|| PathBuf::from(cwd))
}

fn pane_shell_launch(config: &config::Config) -> crate::pane::PaneShellLaunch {
    crate::pane::PaneShellConfig::new(&config.terminal.default_shell, config.terminal.shell_mode)
        .launch()
}

#[cfg(unix)]
fn run_handoff_import_server(socket_path: &Path, token: &str) -> io::Result<()> {
    let loaded_config = config::Config::load();
    let mut received = crate::server::handoff::receive(socket_path, token)?;
    crate::server::handoff::honor_legacy_alternate_screen_panes(&mut received.manifest);
    crate::server::handoff::log_import_result(received.manifest.panes.len());

    let (api_tx, api_rx) = crate::api::request_channel();
    let event_hub = api::EventHub::default();
    let server_stop = crate::server::shutdown::ServerStop::default();

    let mut imports = HashMap::new();
    for (pane, fd) in received.manifest.panes.into_iter().zip(received.fds) {
        let pane_id = pane.pane_id;
        imports.insert(
            pane_id,
            crate::handoff_runtime::ImportedHandoffRuntime {
                master_fd: fd,
                state: pane,
            },
        );
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(io::Error::other)?;

    let result = rt.block_on(async {
        let (mut app, missing_directories) = app::App::new_from_handoff(
            &loaded_config.config,
            config::config_diagnostic_summary(&loaded_config.diagnostics),
            api_rx,
            event_hub.clone(),
            &received.manifest.snapshot,
            &received.manifest.private_panes,
            &mut imports,
            received.manifest.next_agent_state_change_seq,
        )?;
        app.state.last_public_workspace = received.manifest.last_public_workspace.clone();
        app.state.private_state_changes = received.manifest.private_state_changes;
        for (id, offsets) in &received.manifest.public_sequence_offsets {
            if let Some((idx, pane)) = app.parse_pane_id(id) {
                if let Some(terminal) = app
                    .state
                    .terminal_id_for_pane(idx, pane)
                    .and_then(|id| app.state.terminals.get_mut(&id))
                {
                    terminal.public_sequence_offsets = *offsets;
                }
            }
        }
        let mut retired = Vec::new();
        let mut retired_uploads = Vec::new();
        for record in &received.manifest.retired_private {
            if let Some(folder) = crate::platform::private_folder::Folder::prepare_retired(record)?
            {
                retired.push(folder);
            } else if let Some(name) = record.upload_scope() {
                retired_uploads.push(name.to_owned());
            }
        }
        crate::server::handoff::report_restored(&mut received.stream)?;
        if std::env::var("HERDR_TEST_HANDOFF_IMPORT_FAIL").as_deref() == Ok("after_restored") {
            return Err(io::Error::other(
                "test handoff import failure after restored",
            ));
        }
        wait_for_old_public_sockets_to_close(Duration::from_secs(5))?;

        let server_name = api::SharedServerName::from_config(&loaded_config.config.websocket_api);
        let server_reach = api::SharedServerReach::from_config(&loaded_config.config.websocket_api);
        let advertised_endpoint =
            api::SharedAdvertisedEndpoint::from_config(&loaded_config.config.websocket_api);
        let live = api::ApiLiveState {
            auto_close: app.auto_close.status.clone(),
            private_launcher: app.private_launcher.clone(),
            named_files: app.named_files.clone(),
            password_request_record: crate::password_request::Record::for_server(),
        };
        live.named_files.start_policy_worker();
        app.password_requests.record = live.password_request_record.clone();
        app.set_server_name(Some(server_name.clone()));
        app.set_server_reach(Some(server_reach.clone()));
        app.set_advertised_endpoint(Some(advertised_endpoint.clone()));
        let api_server = api::start_server_with_stop_control(
            api_tx.clone(),
            event_hub.clone(),
            server_stop.clone(),
            server_name.clone(),
            server_reach.clone(),
            advertised_endpoint.clone(),
            live.clone(),
        )?;
        api::warm_agy_models();
        api::warm_pi_models(pane_shell_launch(&loaded_config.config));
        // The old server released the websocket port with its socket files;
        // bind it here so a committed handoff keeps the listener alive.
        // Failure fails the handoff and the old server restores its sockets.
        let ws_server = api::start_websocket_server(
            &loaded_config.config.websocket_api,
            api_tx.clone(),
            event_hub.clone(),
            server_name,
            server_reach,
            advertised_endpoint,
            live.clone(),
        )?;
        let mut server = HeadlessServer::new(
            app,
            &loaded_config.diagnostics,
            Some(api_tx.clone()),
            Some(api_server),
            server_stop,
        )?;
        // Carried across before any client attaches, so the first title sent is
        // the override rather than the configured one it replaced.
        server.api_window_title = received.manifest.api_window_title.take();
        // A restart announced before the handoff still commits after it.
        server
            .host_shutdown_intent
            .set(received.manifest.host_shutdown_intent);
        server.set_websocket_api(loaded_config.config.websocket_api.clone(), ws_server);
        crate::server::handoff::report_ready(&mut received.stream)?;
        crate::server::handoff::wait_committed(&mut received.stream)?;
        // This server now owns the session: a stop must take the shutdown path.
        crate::platform::defer_server_stop_signals();
        crate::platform::watch_deferred_server_stop();
        server.app.assume_handoff_ownership();
        for (pane, name) in missing_directories {
            server.app.retire_exited_private_pane(pane);
            retired_uploads.push(name);
        }
        if !retired_uploads.is_empty() {
            tokio::task::spawn_blocking(move || {
                for instance in retired_uploads {
                    crate::api::attachment::scoped::remove(&instance);
                }
            })
            .await
            .map_err(io::Error::other)?;
        }
        for mut folder in retired {
            folder.assume_ownership();
            server.app.private_cleanups.push(folder.receipt());
        }
        server.app.wait_for_private_cleanups().await;
        refresh_askpass();
        server.app.unpause_handoff_readers();
        if let Err(err) = crate::server::handoff::report_owned(&mut received.stream) {
            warn!(err = %err, "failed to report handoff ownership; continuing as owner");
        }
        server.app.wait_for_logbook_replay();
        info!("handoff import server started");
        print_ready_message(&api::socket_path(), &client_socket_path());
        server.app.run_plugin_startup_hooks();
        wait_at_test_startup_barrier();
        server.run().await
    });

    rt.shutdown_timeout(Duration::from_millis(100));
    crate::logging::shutdown("server");
    result
}

#[cfg(unix)]
fn refresh_askpass() {
    if let Err(err) = crate::askpass::install() {
        warn!(%err, "could not install the password helper");
    }
}

#[cfg(not(unix))]
fn run_handoff_import_server(_socket_path: &Path, _token: &str) -> io::Result<()> {
    Err(io::Error::other("live handoff is only supported on Unix"))
}

/// Test hook: holds startup just before the event loop takes over stop
/// signals, so a test can deliver one while the server is still starting.
/// Writes `<pid>.entered` in the named directory and waits, bounded, for
/// `<pid>.release` there.
#[cfg(debug_assertions)]
fn wait_at_test_startup_barrier() {
    let Some(dir) = std::env::var_os("HERDR_TEST_STARTUP_BARRIER") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let pid = std::process::id();
    if let Err(err) = std::fs::write(dir.join(format!("{pid}.entered")), []) {
        warn!(%err, "test startup barrier could not record its arrival");
        return;
    }
    let release = dir.join(format!("{pid}.release"));
    let deadline = Instant::now() + Duration::from_secs(60);
    while !release.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(not(debug_assertions))]
fn wait_at_test_startup_barrier() {}

fn print_ready_message(api_socket: &Path, client_socket: &Path) {
    let message = format!(
        "herdr server running; you can use any herdr CLI command in another terminal.\n\
         api socket: {}\n\
         client socket: {}\n\
         logs: {}\n\
         did you mean to open the Herdr TUI? run `herdr`; you do not need `herdr server`.\n",
        api_socket.display(),
        client_socket.display(),
        crate::session::data_dir()
            .join("herdr-server.log")
            .display()
    );
    // The launching terminal may already be gone; the server keeps running.
    let _ = io::Write::write_all(&mut io::stderr(), message.as_bytes());
}

/// Initialize logging for the server process.
fn init_logging() {
    crate::logging::init_file_logging("herdr-server.log");
}
