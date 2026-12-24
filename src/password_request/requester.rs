use crate::platform::password_request::{
    CommandLine, HelperUser, RequesterFacts, SYSTEM_SSH, SYSTEM_SUDO,
};
use std::{
    ffi::{OsStr, OsString},
    path::Path,
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Asks {
    Password,
    Passphrase,
    Other,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unknown {
    Caller,
    Program,
    Options,
    Mark,
    Command,
    Account,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Requester {
    pub(crate) program: String,
    pub(crate) path: Option<String>,
    pub(crate) system: bool,
    pub(crate) account: Option<String>,
    pub(crate) host: Option<String>,
    pub(crate) key: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Judgment {
    pub(crate) checked: bool,
    pub(crate) unknown: Vec<Unknown>,
    pub(crate) asks: Asks,
    pub(crate) requester: Requester,
    pub(crate) command: Option<String>,
    pub(crate) command_cut: bool,
    pub(crate) prompt: String,
    pub(crate) far: bool,
}

pub(crate) fn judge(facts: &RequesterFacts, prompt: &str) -> Judgment {
    let path = facts.path.as_deref();
    let sudo = (facts.root_owned && path == Some(Path::new(SYSTEM_SUDO)))
        || (path.is_none() && facts.root_sudo_without_path && facts.name == "sudo");
    let ssh = facts.root_owned && path == Some(Path::new(SYSTEM_SSH));
    let command = facts.command.as_ref().map(|line| match line {
        CommandLine::Words(words) => words.join(OsStr::new(" ")).to_string_lossy().into_owned(),
        CommandLine::Display(display) => display.clone(),
    });
    let (command, command_cut) = match command {
        Some(command) => {
            let (display, cut) = escape_text(&command, 4096, str::len);
            (Some(display), cut)
        }
        None => (None, false),
    };
    let mut judgment = Judgment {
        checked: true,
        unknown: Vec::new(),
        asks: Asks::Other,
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
        command,
        command_cut,
        prompt: escape_text(prompt, 400, |value| value.chars().count()).0,
        far: false,
    };
    if !facts.own_helper {
        judgment.unknown.push(Unknown::Caller);
    } else if sudo {
        if judgment.command.is_none() {
            judgment.unknown.push(Unknown::Command);
        } else if let Some(user) = &facts.helper_user {
            if matches!(prompt, "Password:" | "Password: ")
                || prompt == format!("[sudo] password for {}: ", user.name)
            {
                judgment.asks = Asks::Password;
            }
            judgment.requester.account = Some(user.name.clone());
        } else {
            judgment.unknown.push(Unknown::Account);
        }
    } else if ssh {
        let destination = match &facts.command {
            Some(CommandLine::Words(argv)) => plain_ssh_destination(argv),
            _ => None,
        };
        if destination.is_none() {
            judgment.unknown.push(Unknown::Options);
        }
        if facts.command.is_none() {
            judgment.unknown.push(Unknown::Command);
        }
        if !facts.ssh_mark {
            judgment.unknown.push(Unknown::Mark);
        }
        if let Some((user, host)) = destination.filter(|_| judgment.unknown.is_empty()) {
            judge_ssh_prompt(
                &mut judgment,
                user,
                host,
                facts.helper_user.as_ref(),
                prompt,
            );
        }
    } else {
        judgment.unknown.push(Unknown::Program);
    }
    judgment.checked = judgment.unknown.is_empty();
    judgment
}

fn plain_ssh_destination(argv: &[OsString]) -> Option<(Option<&str>, &str)> {
    let mut args = argv.get(1..)?.iter().peekable();
    let mut user = None;
    let terminated = read_ssh_options(&mut args, &mut user)?;
    let destination = args.next()?.to_str()?;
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
    args: &mut std::iter::Peekable<std::slice::Iter<'a, OsString>>,
    user: &mut Option<&'a str>,
) -> Option<bool> {
    let mut last_consumed_was_separator = false;
    while let Some(word) = args.peek().filter(|arg| {
        let bytes = arg.as_encoded_bytes();
        bytes.starts_with(b"-") && bytes.len() > 1
    }) {
        let flags = word.to_str()?.strip_prefix('-')?;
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
                let value = args.next()?.to_str()?;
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
                'i' | 'L' | 'R' if value.contains(['$', '%']) => return None,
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
        "sendenv" | "setenv" => {}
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

fn judge_ssh_prompt(
    judgment: &mut Judgment,
    user: Option<&str>,
    host: &str,
    helper: Option<&HelperUser>,
    prompt: &str,
) {
    judgment.requester.host = Some(host.to_owned());
    judgment.requester.account = user.map(str::to_owned);
    judgment.far = prompt
        .strip_prefix('(')
        .and_then(|text| text.split_once(") "))
        .and_then(|(who, _)| who.rsplit_once('@'))
        .is_some_and(|(user, host)| !user.is_empty() && !host.is_empty());
    if judgment.far {
        return;
    }
    if let Some(prompt_user) = prompt
        .strip_suffix("'s password: ")
        .and_then(|who| who.rsplit_once('@'))
        .and_then(|(account, host)| {
            // A canonical hostname or host-key name may differ from the CLI host.
            plain_identity(host)?;
            plain_identity(account)
        })
    {
        if user.is_none_or(|user| user == prompt_user) {
            judgment.asks = Asks::Password;
            judgment.requester.account = Some(prompt_user.to_owned());
        }
    } else if let Some(path) = prompt
        .strip_prefix("Enter passphrase for key '")
        .and_then(|text| text.strip_suffix("': "))
        .filter(|path| !path.is_empty())
    {
        judgment.asks = Asks::Passphrase;
        if path.len() < 100 && path.starts_with('/') {
            let under_home = helper
                .and_then(|helper| helper.home.to_str())
                .and_then(|home| path.strip_prefix(home.trim_end_matches('/')))
                .filter(|relative| relative.is_empty() || relative.starts_with('/'));
            judgment.requester.key = Some(match under_home {
                Some(relative) => format!("~{relative}"),
                None => path.to_owned(),
            });
        }
    }
}

fn needs_escape(ch: char) -> bool {
    ch.is_control()
        || matches!(ch,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

fn escape_text(text: &str, mut room: usize, width: impl Fn(&str) -> usize) -> (String, bool) {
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
