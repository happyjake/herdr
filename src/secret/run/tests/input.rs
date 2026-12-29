use super::*;

#[test]
fn closed_child_stdin_does_not_abort_poll_or_kill_the_program() {
    let _signals = SIGNAL_OWNER.lock().unwrap_or_else(|err| err.into_inner());
    let scratch = Scratch::new();
    let gate = scratch.0.join("finish");
    let argv = [
        "sh".into(),
        "-c".into(),
        r#"
            exec 0<&-
            printf 'stdin closed\n' >&2
            i=0
            while [ ! -e "$1" ]; do
                [ "$i" -lt 200 ] || exit 19
                sleep .025
                i=$((i+1))
            done
            printf 'finished\n'
            exit 37
        "#
        .into(),
        "probe".into(),
        gate.clone().into_os_string(),
    ];
    let mut process = Process::start(
        Path::new("/bin/sh"),
        &argv,
        Path::new("/"),
        Vec::new(),
        Input::Pipe,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut ready = Vec::new();
    while !ready.ends_with(b"stdin closed\n") {
        assert!(Instant::now() < deadline, "program did not close stdin");
        assert_eq!(
            process
                .poll(Duration::from_millis(25), |_, bytes| ready
                    .extend_from_slice(bytes))
                .unwrap(),
            None
        );
    }
    let raw = serde_json::value::to_raw_value("fixture-code").unwrap();
    process
        .write_line(&Password::from_json(&raw).unwrap())
        .unwrap();

    // The tool cannot exit until the write to its closed stdin has been attempted.
    assert_eq!(
        process
            .poll(Duration::from_millis(25), |_, _| {})
            .expect("closed stdin pipe must not fail poll"),
        None
    );
    fs::write(gate, b"").unwrap();

    let mut stdout = Vec::new();
    let status = loop {
        assert!(Instant::now() < deadline, "program did not finish");
        if let Some(status) = process
            .poll(Duration::from_millis(25), |stream, bytes| {
                if stream == Output::Stdout {
                    stdout.extend_from_slice(bytes);
                }
            })
            .expect("closed stdin pipe must not fail poll")
        {
            break status;
        }
    };
    assert_eq!(status, 37);
    assert_eq!(stdout, b"finished\n");
}

#[test]
fn write_line_during_post_exit_drain_does_not_fail_like_invalid_use() {
    let _signals = SIGNAL_OWNER.lock().unwrap_or_else(|err| err.into_inner());
    let raw = serde_json::value::to_raw_value("fixture-code").unwrap();
    let code = Password::from_json(&raw).unwrap();
    for (input, expected) in [
        (Input::Pipe, Ok(())),
        (Input::Null, Err(io::ErrorKind::InvalidInput)),
    ] {
        let argv = ["sh".into(), "-c".into(), "printf 'done\n'; exit 0".into()];
        let mut process = Process::start(
            Path::new("/bin/sh"),
            &argv,
            Path::new("/"),
            Vec::new(),
            input,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !process.session.exited().unwrap() {
            assert!(Instant::now() < deadline, "program did not exit");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            process.poll(Duration::from_millis(25), |_, _| {}).unwrap(),
            None
        );
        assert!(process.has_exited());

        assert_eq!(
            process.write_line(&code).map_err(|err| err.kind()),
            expected
        );
        assert_eq!(
            process.write_line(&code).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        loop {
            assert!(Instant::now() < deadline, "output did not drain");
            if let Some(status) = process.poll(Duration::from_millis(25), |_, _| {}).unwrap() {
                assert_eq!(status, 0);
                break;
            }
        }
    }
}

#[test]
fn writes_one_line_and_masks_the_split_echo_on_both_streams() {
    let scratch = Scratch::new();
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "secret::run::tests::input::line_probe",
            "--nocapture",
        ])
        .env("SECRET_RUN_INPUT_GATE", scratch.0.join("continue"));
    let mut running = Running::spawn(&mut command);
    let status = running.wait();
    let mut stdout = String::new();
    let mut stderr = String::new();
    running
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    running
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status, 37, "{stdout}\n{stderr}");
    assert!(
        stdout.ends_with("before=fixture-code\nafter=••••\n"),
        "{stdout}"
    );
    assert_eq!(stderr, "echo=••••\n");
}

#[test]
fn line_probe() {
    let Some(gate) = env::var_os("SECRET_RUN_INPUT_GATE") else {
        return;
    };
    let gate = PathBuf::from(gate);
    let argv = [
        "sh".into(),
        "-c".into(),
        r#"
            printf 'before=fixture-code\n'
            IFS= read -r line && [ "$line" = fixture-code ] || exit 17
            if IFS= read -r extra; then exit 18; fi
            printf 'after=%s-' "${line%-*}"
            i=0
            while [ ! -e "$1" ]; do
                [ "$i" -lt 200 ] || exit 19
                sleep .025
                i=$((i+1))
            done
            printf '%s\n' "${line##*-}"
            printf 'echo=%s\n' "$line" >&2
            exit 37
        "#
        .into(),
        "probe".into(),
        gate.clone().into_os_string(),
    ];
    let raw = serde_json::value::to_raw_value("fixture-code").unwrap();
    let code = Password::from_json(&raw).unwrap();
    let mut process = Process::start(
        Path::new("/bin/sh"),
        &argv,
        Path::new("/"),
        Vec::new(),
        Input::Pipe,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut written = false;
    let mut split = false;
    let mut stdout = Vec::new();
    loop {
        assert!(Instant::now() < deadline, "line probe did not finish");
        if let Some(status) = process
            .poll(Duration::from_millis(25), |stream, bytes| {
                if stream == Output::Stdout {
                    stdout.extend_from_slice(bytes);
                }
            })
            .unwrap()
        {
            assert!(written && split);
            std::process::exit(status);
        }
        if !written && stdout.ends_with(b"before=fixture-code\n") {
            process.write_line(&code).unwrap();
            assert!(process.write_line(&code).is_err());
            written = true;
        }
        if !split && stdout.ends_with(b"after=fixture-") {
            // The tool writes the rest only after the driver has read this prefix.
            fs::write(&gate, b"").unwrap();
            split = true;
        }
    }
}

#[test]
fn a_program_that_never_reads_the_line_can_still_be_polled_and_stopped() {
    let _signals = SIGNAL_OWNER.lock().unwrap_or_else(|err| err.into_inner());
    let argv = [
        "sh".into(),
        "-c".into(),
        "printf 'running\n'; exec sleep 8".into(),
    ];
    let mut process = Process::start(
        Path::new("/bin/sh"),
        &argv,
        Path::new("/"),
        Vec::new(),
        Input::Pipe,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    // A real input pipe has room for the entire line at startup. Fill it to
    // force backpressure before asking the runner to deliver the line.
    let input = process.input.as_mut().unwrap();
    for bytes in [&[0; 512][..], &[0][..]] {
        loop {
            assert!(Instant::now() < deadline, "stdin did not fill");
            match input.write(bytes) {
                Ok(count) => assert_eq!(count, bytes.len()),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("could not fill stdin: {error}"),
            }
        }
    }
    let raw = serde_json::value::to_raw_value(&"x".repeat(1000)).unwrap();
    process
        .write_line(&Password::from_json(&raw).unwrap())
        .unwrap();
    let mut seen = Vec::new();
    while !seen.ends_with(b"running\n") {
        assert!(
            Instant::now() < deadline,
            "program output was not forwarded"
        );
        assert!(process
            .poll(Duration::from_millis(25), |_, bytes| seen
                .extend_from_slice(bytes))
            .unwrap()
            .is_none());
    }
    process.stop();
    loop {
        assert!(Instant::now() < deadline, "program did not stop");
        if let Some(status) = process.poll(Duration::from_millis(25), |_, _| {}).unwrap() {
            assert!(
                [128 + libc::SIGTERM, 128 + libc::SIGKILL].contains(&status),
                "stop returned {status}"
            );
            break;
        }
    }
}
