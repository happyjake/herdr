use super::*;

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
    while !process.session.exited().unwrap() {
        assert!(Instant::now() < deadline, "program did not exit on TERM");
        thread::sleep(Duration::from_millis(5));
    }
    loop {
        assert!(Instant::now() < deadline, "program did not stop");
        if let Some(status) = process.poll(Duration::from_millis(25), |_, _| {}).unwrap() {
            assert_eq!(status, 128 + libc::SIGTERM);
            break;
        }
    }
}
