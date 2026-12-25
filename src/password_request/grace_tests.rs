use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use super::*;

fn ask(
    requests: &mut Requests,
    terminal: &TerminalId,
    caller: ProcessIdentity,
    shell: ProcessIdentity,
    keep_id: &str,
    prompt_digest: Option<[u8; 32]>,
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
            RecordPane {
                pane_id: "w1:p1".into(),
                pane_label: None,
                agent: None,
            },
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
                with: PasswordAnswerSource::Typed,
                grace: true,
            }),
            Some(EndedBy::Managing),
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
