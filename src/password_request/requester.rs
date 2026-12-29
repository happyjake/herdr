use super::{keep, PasswordKeepInfo, RequestFacts, Requester};
use crate::platform::password_request::{
    CommandLine, HelperUser, RequesterFacts, SYSTEM_SSH, SYSTEM_SUDO,
};
use std::path::Path;

pub(crate) fn judge(
    facts: &RequesterFacts,
    prompt: &str,
) -> (RequestFacts, Option<PasswordKeepInfo>, String) {
    judge_for(facts, prompt, false)
}

pub(super) fn judge_terminal(
    facts: &RequesterFacts,
) -> (RequestFacts, Option<PasswordKeepInfo>, String) {
    judge_for(facts, "", true)
}

fn judge_for(
    facts: &RequesterFacts,
    prompt: &str,
    terminal: bool,
) -> (RequestFacts, Option<PasswordKeepInfo>, String) {
    let path = facts.path.as_deref();
    let sudo = (facts.root_owned && path == Some(Path::new(SYSTEM_SUDO)))
        || (path.is_none() && facts.root_sudo_without_path && facts.name == "sudo");
    let ssh = facts.root_owned && path == Some(Path::new(SYSTEM_SSH));
    let command = facts.command.as_ref().map(command_text);
    let mut judgment = RequestFacts {
        checked: true,
        unknown: Vec::new(),
        asks: "other".into(),
        requester: Requester {
            program: path.and_then(Path::file_name).map_or_else(
                || facts.name.clone(),
                |name| name.to_string_lossy().into_owned(),
            ),
            path: path.map(|path| path.to_string_lossy().into_owned()),
            system: sudo || ssh,
            account: None,
            host: None,
            key: None,
        },
        command: None,
        command_cut: false,
        far: false,
        secret: None,
    };
    let mut key_path = None;
    if !terminal && !facts.own_helper {
        judgment.unknown.push("caller".into());
    } else if sudo {
        if command.is_none() {
            judgment.unknown.push("command".into());
        } else if let Some(user) = &facts.helper_user {
            if terminal
                || matches!(prompt, "Password:" | "Password: ")
                || prompt == format!("[sudo] password for {}: ", user.name)
            {
                judgment.asks = "password".into();
            }
            judgment.requester.account = Some(user.name.clone());
        } else {
            judgment.unknown.push("account".into());
        }
    } else if ssh {
        let destination = match &facts.command {
            Some(CommandLine::Words(argv)) => plain_ssh_destination(argv),
            _ => None,
        };
        if destination.is_none() {
            judgment.unknown.push("options".into());
        }
        if facts.command.is_none() {
            judgment.unknown.push("command".into());
        }
        if !terminal && !facts.ssh_mark {
            judgment.unknown.push("mark".into());
        }
        if let Some((user, host)) = destination.filter(|_| judgment.unknown.is_empty()) {
            if terminal {
                judgment.requester.host = Some(host.into());
                judgment.requester.account = user.map(str::to_owned);
            } else {
                key_path = judge_ssh_prompt(&mut judgment, user, host, prompt);
            }
        }
    } else {
        judgment.unknown.push("program".into());
    }
    judgment.checked = judgment.unknown.is_empty();
    let keep = if judgment.checked && !judgment.far {
        match (sudo, ssh, judgment.asks.as_str()) {
            (true, _, "password") => judgment
                .requester
                .account
                .as_deref()
                .map(|account| keep::identity(&["sudo", account], true)),
            (_, true, "password") => judgment.requester.host.as_deref().map(|host| {
                let account = judgment.requester.account.as_deref().unwrap_or_default();
                keep::identity(&["ssh", account, host], true)
            }),
            (_, true, "passphrase") => {
                key_path.map(|path| keep::identity(&["ssh-key", path], true))
            }
            _ => None,
        }
    } else {
        None
    };
    judgment.requester.key = key_path.map(|path| abbreviate_key(path, facts.helper_user.as_ref()));
    if let Some(command) = command {
        let (display, cut) = escape_text(&command, 4096, str::len);
        judgment.command = Some(display);
        judgment.command_cut = cut;
    }
    let (prompt, prompt_cut) = display_prompt(prompt);
    let keep = keep.filter(|_| !judgment.command_cut && !prompt_cut);
    (judgment, keep, prompt)
}

pub(super) fn command_text(line: &CommandLine) -> String {
    match line {
        CommandLine::Words(words) => words.join(" "),
        CommandLine::Display(display) => display.clone(),
    }
}

fn plain_ssh_destination(argv: &[String]) -> Option<(Option<&str>, &str)> {
    let mut args = argv.get(1..)?.iter().peekable();
    let mut user = None;
    let terminated = read_ssh_options(&mut args, &mut user)?;
    let destination = args.next()?.as_str();
    if destination.starts_with("ssh://") {
        return None;
    }
    let host = if let Some((destination_user, host)) = destination.rsplit_once('@') {
        user.get_or_insert(plain_identity(destination_user)?);
        host
    } else {
        destination
    };
    let host = plain_identity(host)?;
    if !terminated {
        read_ssh_options(&mut args, &mut user)?;
    }
    Some((user, host))
}

fn read_ssh_options<'a>(
    args: &mut std::iter::Peekable<std::slice::Iter<'a, String>>,
    user: &mut Option<&'a str>,
) -> Option<bool> {
    let mut last_consumed_was_separator = false;
    while let Some(word) = args
        .peek()
        .filter(|arg| arg.starts_with('-') && arg.len() > 1)
    {
        let flags = word.strip_prefix('-')?;
        args.next();
        if flags == "-" {
            return Some(true);
        }
        last_consumed_was_separator = false;
        for (offset, flag) in flags.char_indices() {
            match flag {
                '4' | '6' | 'A' | 'a' | 'C' | 'f' | 'K' | 'k' | 'N' | 'n' | 'q' | 's' | 'T'
                | 't' | 'v' | 'X' | 'x' | 'Y' | 'y' => continue,
                'D' | 'E' | 'e' | 'i' | 'L' | 'l' | 'R' | 'o' => {}
                _ => return None,
            }
            let glued = &flags[offset + 1..];
            let value = if glued.is_empty() {
                let value = args.next()?.as_str();
                last_consumed_was_separator = value == "--";
                value
            } else {
                glued
            };
            if value.is_empty() || value.contains(['\'', '"', '\\', '\n', '\r']) {
                return None;
            }
            match flag {
                'l' => {
                    user.get_or_insert(plain_identity(value)?);
                }
                'o' => read_ssh_config_option(value, user)?,
                'D' | 'i' | 'L' | 'R' if value.contains(['$', '%']) => return None,
                _ => {}
            }
            // A flag with a value consumes the rest of its word.
            break;
        }
    }
    // OpenSSH also sees a separately supplied final option value of "--"
    // as a terminator when it looks back at the last consumed word.
    Some(last_consumed_was_separator)
}

fn read_ssh_config_option<'a>(option: &'a str, user: &mut Option<&'a str>) -> Option<()> {
    let option = option.trim_ascii_start();
    let split = option.find(|ch: char| ch == '=' || ch.is_ascii_whitespace())?;
    let name = &option[..split];
    let value = option[split..].trim_ascii_start();
    let value = value.strip_prefix('=').unwrap_or(value).trim_ascii();
    if value.is_empty() {
        return None;
    }
    match name.to_ascii_lowercase().as_str() {
        "user" => {
            user.get_or_insert(plain_identity(value)?);
        }
        "identityfile" => {
            if value.contains(['$', '%']) || value.bytes().any(|byte| byte.is_ascii_whitespace()) {
                return None;
            }
        }
        "sendenv" => {}
        "setenv" => {
            if value.contains(['$', '%']) {
                return None;
            }
        }
        "batchmode"
        | "connectionattempts"
        | "connecttimeout"
        | "compression"
        | "identitiesonly"
        | "kbdinteractiveauthentication"
        | "loglevel"
        | "numberofpasswordprompts"
        | "passwordauthentication"
        | "preferredauthentications"
        | "pubkeyauthentication"
        | "requesttty"
        | "serveralivecountmax"
        | "serveraliveinterval"
        | "tcpkeepalive" => {
            if value.bytes().any(|byte| byte.is_ascii_whitespace()) {
                return None;
            }
        }
        _ => return None,
    }
    Some(())
}

fn plain_identity(value: &str) -> Option<&str> {
    (!value.is_empty()
        && !value.starts_with('-')
        && !value.contains(['\'', '"', '\\', '$', '%', '/', '(', ')'])
        && !value
            .chars()
            .any(|ch| ch.is_whitespace() || needs_escape(ch)))
    .then_some(value)
}

fn judge_ssh_prompt<'a>(
    judgment: &mut RequestFacts,
    user: Option<&str>,
    host: &str,
    prompt: &'a str,
) -> Option<&'a str> {
    judgment.requester.host = Some(host.to_owned());
    judgment.requester.account = user.map(str::to_owned);
    judgment.far = prompt
        .strip_prefix('(')
        .and_then(|text| text.split_once(") "))
        .and_then(|(who, _)| who.rsplit_once('@'))
        .is_some_and(|(user, host)| !user.is_empty() && !host.is_empty());
    if judgment.far {
        return None;
    }
    if let Some(identity) = prompt.strip_suffix("'s password: ") {
        // The prompt can use a host-key alias containing an @. Use the
        // command's account as the separator when it supplies one.
        let account = if let Some(user) = user {
            identity
                .strip_prefix(user)
                .and_then(|rest| rest.strip_prefix('@'))
                .and_then(plain_identity)
                .map(|_| Some(user))
        } else {
            identity.split_once('@').and_then(|(account, host)| {
                let account = plain_identity(account)?;
                let host = plain_identity(host)?;
                Some((!host.contains('@')).then_some(account))
            })
        };
        if let Some(account) = account {
            judgment.asks = "password".into();
            judgment.requester.account = account.map(str::to_owned);
        }
    } else if let Some(path) = prompt
        .strip_prefix("Enter passphrase for key '")
        .and_then(|text| text.strip_suffix("': "))
        .filter(|path| !path.is_empty())
    {
        judgment.asks = "passphrase".into();
        if path.len() < 100 && path.starts_with('/') && !path.chars().any(needs_escape) {
            return Some(path);
        }
    }
    None
}

fn abbreviate_key(path: &str, helper: Option<&HelperUser>) -> String {
    let under_home = helper
        .and_then(|helper| helper.home.to_str())
        .and_then(|home| path.strip_prefix(home.trim_end_matches('/')))
        .filter(|relative| relative.is_empty() || relative.starts_with('/'));
    match under_home {
        Some(relative) => format!("~{relative}"),
        None => path.to_owned(),
    }
}

pub(super) fn needs_escape(ch: char) -> bool {
    ch.is_control()
        || matches!(ch,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

fn display_prompt(prompt: &str) -> (String, bool) {
    escape_text(prompt, 400, |value| value.chars().count())
}

pub(super) fn escape_text(
    text: &str,
    mut room: usize,
    width: impl Fn(&str) -> usize,
) -> (String, bool) {
    let mut escaped = String::new();
    for ch in text.chars() {
        let mut utf8 = [0; 4];
        let unicode_escape;
        let piece = match ch {
            '\n' => r"\n",
            '\r' => r"\r",
            '\t' => r"\t",
            ch if needs_escape(ch) => {
                unicode_escape = ch.escape_unicode().to_string();
                &unicode_escape
            }
            ch => ch.encode_utf8(&mut utf8),
        };
        let Some(remaining) = room.checked_sub(width(piece)) else {
            return (escaped, true);
        };
        escaped.push_str(piece);
        room = remaining;
    }
    (escaped, false)
}

#[cfg(test)]
#[path = "requester_tests.rs"]
mod tests;
