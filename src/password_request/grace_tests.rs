use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use super::*;

fn record_pane() -> Option<RecordPane> {
    Some(RecordPane {
        pane_id: "w1:p1".into(),
        pane_label: None,
        agent: None,
    })
}

fn ask(
    requests: &mut Requests,
    terminal: &TerminalId,
    caller: ProcessIdentity,
    shell: ProcessIdentity,
    keep_id: &str,
    prompt_digest: Option<[u8; 32]>,
) -> (BufReader<UnixStream>, String) {
    ask_from(
        requests,
        terminal,
        caller,
        shell,
        keep_id,
        prompt_digest,
        record_pane(),
    )
}

fn ask_from(
    requests: &mut Requests,
    terminal: &TerminalId,
    caller: ProcessIdentity,
    shell: ProcessIdentity,
    keep_id: &str,
    prompt_digest: Option<[u8; 32]>,
    record_pane: Option<RecordPane>,
) -> (BufReader<UnixStream>, String) {
    let (stream, helper) = UnixStream::pair().unwrap();
    stream.set_nonblocking(true).unwrap();
    helper
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut judgment = judge_requester(caller, None, "Fixture").unwrap();
    judgment.keep = Some(PasswordKeepInfo {
        id: keep_id.into(),
        grace: true,
    });
    judgment.prompt_digest = prompt_digest;
    requests
        .open(
            Ask {
                stream: LocalStream::UdSocket(stream.into()),
                peer: caller,
                ancestry: vec![caller.pid, shell.pid],
                judgment,
            },
            "ask",
            terminal.clone(),
            shell.pid,
            record_pane,
        )
        .unwrap();
    let mut helper = BufReader::new(helper);
    let opened = read_reply(&mut helper);
    assert_eq!(opened["result"]["type"], "password_request_opened");
    let id = opened["result"]["request_id"].as_str().unwrap().into();
    (helper, id)
}

fn read_reply(helper: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    helper.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn answer(requests: &mut Requests, id: &str, marker: &str) {
    let index = requests
        .open
        .iter()
        .position(|ask| ask.info.id == id)
        .unwrap();
    let json = serde_json::value::to_raw_value(marker).unwrap();
    assert_eq!(
        requests.finish(
            index,
            Outcome::Answered,
            Some(Answer {
                password: Password::from_json(&json).unwrap(),
                with: Some(PasswordAnswerSource::Typed),
                grace: true,
            }),
            Some(EndedBy::Managing),
            |_, _| false,
        ),
        Outcome::Answered
    );
}

fn assert_delivered(mut helper: BufReader<UnixStream>, id: &str, marker: &str) {
    let reply = read_reply(&mut helper);
    assert_eq!(reply["result"]["type"], "password_request_ended");
    assert_eq!(reply["result"]["request_id"], id);
    assert_eq!(reply["result"]["outcome"], json!("answered"));
    assert!(reply["result"]["password"] == marker);
    assert_eq!(helper.read_line(&mut String::new()).unwrap(), 0);
}

#[test]
fn a_grace_crosses_the_helper_and_terminal_and_stops_on_repeat() {
    let shell = ProcessIdentity::read(std::process::id()).unwrap();
    let terminal = TerminalId::alloc();
    let mut requests = Requests::default();
    let original = new_id("fixture").unwrap();
    let replacement = new_id("fixture").unwrap();
    let keep_id = "match";
    let (helper, helper_id) = ask(&mut requests, &terminal, shell, shell, keep_id, None);
    answer(&mut requests, &helper_id, &original);
    assert_delivered(helper, &helper_id, &original);

    let terminal_judgment = || {
        let mut judgment = judge_requester(shell, None, "").unwrap();
        judgment.keep = Some(PasswordKeepInfo {
            id: keep_id.into(),
            grace: true,
        });
        judgment
    };
    let mut delivered = false;
    let disposition = requests
        .open_prompt(
            terminal.clone(),
            shell,
            terminal_judgment(),
            record_pane(),
            |target, password| {
                assert_eq!(target.foreground, shell);
                assert!(target.hidden && password.bytes() == original.as_bytes());
                delivered = true;
                true
            },
        )
        .unwrap();
    assert!(matches!(disposition, AskDisposition::Replied));
    assert!(delivered && requests.open.is_empty());

    let disposition = requests
        .open_prompt(
            terminal.clone(),
            shell,
            terminal_judgment(),
            record_pane(),
            |_, _| panic!("a repeated prompt must never use a grace"),
        )
        .unwrap();
    assert!(matches!(disposition, AskDisposition::Pending));
    assert!(requests.open[0].info.again);
    assert_eq!(requests.grace_count(&terminal), 0);

    let json = serde_json::value::to_raw_value(&replacement).unwrap();
    let outcome = requests.finish(
        0,
        Outcome::Answered,
        Some(Answer {
            password: Password::from_json(&json).unwrap(),
            with: Some(PasswordAnswerSource::Typed),
            grace: true,
        }),
        Some(EndedBy::Managing),
        |_, password| password.bytes() == replacement.as_bytes(),
    );
    assert_eq!(outcome, Outcome::Answered);
    assert_eq!(requests.grace_count(&terminal), 1);
    let (helper, id) = ask(&mut requests, &terminal, shell, shell, keep_id, None);
    assert_delivered(helper, &id, &replacement);
}

#[test]
fn a_pane_without_a_record_has_no_kept_password_and_no_grace() {
    let shell = ProcessIdentity::read(std::process::id()).unwrap();
    let marker = new_id("fixture").unwrap();
    for recorded in [true, false] {
        let pane = || record_pane().filter(|_| recorded);
        let terminal = TerminalId::alloc();
        let mut requests = Requests::default();
        let (helper, id) = ask_from(
            &mut requests,
            &terminal,
            shell,
            shell,
            "match",
            None,
            pane(),
        );
        assert_eq!(requests.open[0].info.keep.is_some(), recorded);
        answer(&mut requests, &id, &marker);
        assert_delivered(helper, &id, &marker);
        assert_eq!(requests.grace_count(&terminal), usize::from(recorded));

        let mut judgment = judge_requester(shell, None, "").unwrap();
        judgment.keep = Some(PasswordKeepInfo {
            id: "match".into(),
            grace: true,
        });
        let disposition = requests
            .open_prompt(terminal.clone(), shell, judgment, pane(), |_, _| recorded)
            .unwrap();
        assert_eq!(matches!(disposition, AskDisposition::Replied), recorded);
        if !recorded {
            assert!(requests.open[0].info.keep.is_none());
            let json = serde_json::value::to_raw_value(&marker).unwrap();
            let answer = Answer {
                password: Password::from_json(&json).unwrap(),
                with: Some(PasswordAnswerSource::Typed),
                grace: true,
            };
            assert_eq!(
                requests.finish(0, Outcome::Answered, Some(answer), None, |_, _| true),
                Outcome::Answered
            );
            assert_eq!(requests.grace_count(&terminal), 0);
        }
    }
}

#[test]
fn a_repeated_prompt_withdraws_the_grace_before_opening() {
    let shell = ProcessIdentity::read(std::process::id()).unwrap();
    let mut second_caller = Command::new("/bin/sh")
        .args(["-c", "read line"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let caller = ProcessIdentity::read(second_caller.id()).unwrap();
    let terminal = TerminalId::alloc();
    let mut requests = Requests::default();
    let marker = format!("fixture-{}", std::process::id());
    let digest = Some([42; 32]);
    let (first, first_id) = ask(&mut requests, &terminal, shell, shell, "match", digest);
    answer(&mut requests, &first_id, &marker);
    assert_delivered(first, &first_id, &marker);

    let (reuse, reuse_id) = ask(&mut requests, &terminal, caller, shell, "match", digest);
    let was_open = !requests.open.is_empty();
    if !was_open {
        assert_delivered(reuse, &reuse_id, &marker);
    }
    let (_retry, retry_id) = ask(&mut requests, &terminal, caller, shell, "match", digest);
    drop(second_caller.stdin.take());
    second_caller.wait().unwrap();
    assert!(!was_open);
    assert_eq!(requests.open.len(), 1);
    assert_eq!(requests.open[0].info.id, retry_id);
    assert!(requests.open[0].info.again);
    assert!(requests.graces_for_terminal(terminal.as_str()).is_empty());
}

#[test]
fn grace_expiry_uses_the_suspend_inclusive_clock_and_checks_shell_identity() {
    let shell = ProcessIdentity::read(std::process::id()).unwrap();
    let terminal = TerminalId::alloc();
    let mut requests = Requests::default();
    let marker = format!("fixture-{}", std::process::id());
    let (first, first_id) = ask(&mut requests, &terminal, shell, shell, "match", None);
    answer(&mut requests, &first_id, &marker);
    assert_delivered(first, &first_id, &marker);
    let now = Instant::now();
    assert!(requests.poll_due(now));
    let (reuse, reuse_id) = ask(&mut requests, &terminal, shell, shell, "match", None);
    assert_delivered(reuse, &reuse_id, &marker);

    SIMULATED_SUSPEND.set(Duration::from_secs(601));
    let not_polled = !requests.poll_due(now);
    let (_expired, expired_id) = ask(&mut requests, &terminal, shell, shell, "match", None);
    SIMULATED_SUSPEND.set(Duration::ZERO);
    assert!(not_polled);
    assert_eq!(requests.open[0].info.id, expired_id);
    assert!(requests.graces_for_terminal(terminal.as_str()).is_empty());

    answer(&mut requests, &expired_id, &marker);
    assert_eq!(requests.grace_count(&terminal), 1);
    assert!(requests.reap_graces(|_| Some(shell.pid)).is_empty());
    SIMULATED_SUSPEND.set(Duration::from_secs(601));
    let visible = requests.graces_for_terminal(terminal.as_str());
    secret::WIPED_ON_DROP.set(false);
    let expired = requests.reap_graces(|_| Some(shell.pid));
    SIMULATED_SUSPEND.set(Duration::ZERO);
    assert!(visible.is_empty());
    assert_eq!(expired.as_slice(), std::slice::from_ref(&terminal));
    assert!(secret::WIPED_ON_DROP.get());
    assert_eq!(requests.grace_count(&terminal), 0);

    let (_new, id) = ask(&mut requests, &terminal, shell, shell, "match", None);
    answer(&mut requests, &id, &marker);
    assert_eq!(requests.grace_count(&terminal), 1);
    assert_eq!(
        requests.reap_graces(|_| Some(shell.pid + 1)).as_slice(),
        std::slice::from_ref(&terminal)
    );
    assert_eq!(requests.grace_count(&terminal), 0);
}

#[tokio::test]
async fn an_idle_grace_is_wiped_and_withdrawn_by_the_scheduled_poll() {
    use crate::api::schema::{EventData, EventKind};
    use crate::api::EventHub;
    use crate::app::{App, AppPolicy};
    use crate::terminal::TerminalRuntime;
    use crate::workspace::Workspace;
    use std::sync::atomic::Ordering;

    let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let events = EventHub::default();
    let mut app = App::new(
        &crate::config::Config::default(),
        AppPolicy::TEST,
        None,
        rx,
        events.clone(),
    );
    app.state.workspaces = vec![Workspace::test_new("request")];
    app.state.ensure_test_terminals();
    let pane = app.state.workspaces[0].tabs[0].root_pane;
    let terminal = app.state.workspaces[0].terminal_id(pane).unwrap().clone();
    let shell = ProcessIdentity::read(std::process::id()).unwrap();
    let runtime = TerminalRuntime::test_with_screen_bytes(80, 24, b"");
    runtime
        .child_pid_handle()
        .store(shell.pid, Ordering::Relaxed);
    app.terminal_runtimes.insert(terminal.clone(), runtime);
    let marker = format!("fixture-{}", std::process::id());
    let (helper, id) = ask(
        &mut app.password_requests,
        &terminal,
        shell,
        shell,
        "match",
        None,
    );
    answer(&mut app.password_requests, &id, &marker);
    assert_delivered(helper, &id, &marker);

    let sequence = events.current_sequence();
    let now = Instant::now();
    assert!(app.password_request_poll_due(now));
    app.poll_password_requests(now, &[]);
    assert_eq!(app.password_requests.grace_count(&terminal), 1);
    assert!(events.events_after(sequence).is_empty());

    SIMULATED_SUSPEND.set(Duration::from_secs(601));
    secret::WIPED_ON_DROP.set(false);
    let next_poll = now + Duration::from_millis(250);
    assert!(app.password_request_poll_due(next_poll));
    app.poll_password_requests(next_poll, &[]);
    SIMULATED_SUSPEND.set(Duration::ZERO);
    assert!(
        secret::WIPED_ON_DROP.get(),
        "poll must wipe the expired grace"
    );
    assert_eq!(app.password_requests.grace_count(&terminal), 0);

    let updates = events.events_after(sequence);
    let [(_, event)] = updates.as_slice() else {
        panic!("expected one withdrawal event, got {}", updates.len());
    };
    assert_eq!(event.event, EventKind::PaneUpdated);
    let EventData::PaneUpdated { pane } = &event.data else {
        panic!("expected a pane update");
    };
    assert_eq!(pane.terminal_id, terminal.as_str());
    assert!(pane.password_graces.is_empty());
}

#[test]
fn grace_capacity_does_not_prevent_delivery_or_replacement() {
    let shell = ProcessIdentity::read(std::process::id()).unwrap();
    let terminal = TerminalId::alloc();
    let mut requests = Requests::default();
    let marker = format!("fixture-{}", std::process::id());
    let (replacement, replacement_id) = ask(&mut requests, &terminal, shell, shell, "0", None);
    for index in 0..=MAX_PER_PANE {
        let (helper, id) = ask(
            &mut requests,
            &terminal,
            shell,
            shell,
            &index.to_string(),
            None,
        );
        answer(&mut requests, &id, &marker);
        assert_delivered(helper, &id, &marker);
    }
    let before = requests.graces_for_terminal(terminal.as_str());
    assert_eq!(before.len(), MAX_PER_PANE);
    let new_marker = format!("{marker}-new");
    answer(&mut requests, &replacement_id, &new_marker);
    assert_delivered(replacement, &replacement_id, &new_marker);
    let after = requests.graces_for_terminal(terminal.as_str());
    assert_eq!(after.len(), MAX_PER_PANE);
    assert_eq!(before[1..], after[..MAX_PER_PANE - 1]);
    assert_ne!(before[0].id, after[MAX_PER_PANE - 1].id);
    let (helper, id) = ask(&mut requests, &terminal, shell, shell, "0", None);
    assert_delivered(helper, &id, &new_marker);
}
