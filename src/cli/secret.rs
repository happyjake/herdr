use std::ffi::OsString;
use std::path::Path;

use crate::askpass::say;
use crate::secret::{
    client::{self, Ask, Failure, Kind, Target},
    run,
    save::{self, Plan, Refusal, SaveError},
};

use super::CommandOutcome;

pub(super) const RUN_USAGE: &str =
    "herdr secret run (--key|--password|--code) NAME [--for TEXT] … -- PROGRAM [ARG…]";
pub(super) const SAVE_USAGE: &str =
    "herdr secret save (--key|--password) NAME [--for TEXT] --file FILE";

pub(super) const HELP: &str = "Examples
  herdr secret run --key API_KEY --for 'service setup' -- setup-tool --check
  herdr secret save --key API_KEY --for 'local development' --file .env

Place secret immediately after herdr. Run it inside a pane on the local server.
The person answers on a connected device. Allow 10 minutes per value plus time
for the program to run.
Keep values out of chat and shell arguments. The answer must be 1 to 1,000
UTF-8 bytes on a single line, with no NUL character.

NAME starts with an ASCII letter or underscore and contains up to 64 ASCII
letters, digits or underscores. --for is optional, takes 1 to 200 characters
and describes the preceding name. Programs, arguments and paths must be UTF-8.

Run requests 1 to 5 distinct names in order and starts PROGRAM only after
every answer. The program gets the values as environment variables and runs
without a terminal. Standard input from a terminal is replaced by empty input.
Herdr never prints the value and masks exact copies of it in both output
streams. The program can store or transmit it.

Save requests one key or password and writes one assignment inside the
current Git project (or the current folder outside Git). Use .env, .env.*,
*.env, .dev.vars or .dev.vars.*. Example, sample, template and dist files
are refused. In Git the file must be ignored and untracked. A changed file
needs a new answer, with up to three requests in all. The saved value is
readable by anyone who can read the file.

Status lines go to stderr. Run returns the program's exit code (128 + signal
number if signalled). Save returns 0 after writing. Herdr uses these exit codes
on failure.
  2  Wrong use or a refusal before asking.
  3  Not every value was given, or the server could not be asked.
     Values already given are dropped. The program did not start or the file
     was not written.
  4  An answer was given and herdr could not run the program or save the file.
Herdr's own failure line distinguishes these from a program exiting 2, 3 or 4.";

struct Request<'a> {
    kind: Kind,
    name: &'a str,
    purpose: Option<&'a str>,
}

enum Invocation<'a> {
    Run(Vec<Request<'a>>, &'a [String]),
    Save(Request<'a>, &'a str),
}

fn valid_name(name: &str) -> bool {
    name.len() <= 64
        && matches!(name.as_bytes(), [first, rest @ ..]
            if (first.is_ascii_alphabetic() || *first == b'_')
                && rest.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_'))
}

fn parse(args: &[String]) -> Result<Invocation<'_>, &'static str> {
    let saving = match args.first().map(String::as_str) {
        Some("run") => false,
        Some("save") => true,
        _ => return Err("choose run or save"),
    };
    let mut args = args[1..].iter();
    let mut requests: Vec<Request<'_>> = Vec::new();
    let mut file = None;
    while let Some(arg) = args.next() {
        if !saving && arg == "--" {
            if args.len() == 0 {
                return Err("give a program after --");
            }
            if requests.is_empty() {
                return Err("give at least one name to run");
            }
            return Ok(Invocation::Run(requests, args.as_slice()));
        }
        let (flag, attached) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(flag, value)| (flag, Some(value)));
        let kind = match flag {
            "--key" => Kind::Key,
            "--password" => Kind::Password,
            "--code" if !saving => Kind::Code,
            "--code" => return Err("a code can only be used with run"),
            "--file" if saving => {
                if file.is_some() {
                    return Err("give --file only once");
                }
                file = Some(
                    attached
                        .or_else(|| args.next().map(String::as_str))
                        .filter(|file| !file.is_empty())
                        .ok_or("give a path after --file")?,
                );
                continue;
            }
            "--for" => {
                let Some(request) = requests.last_mut() else {
                    return Err("--for must follow a name");
                };
                if request.purpose.is_some() {
                    return Err("give --for only once per name");
                }
                let purpose = attached
                    .or_else(|| args.next().map(String::as_str))
                    .ok_or("give text after --for")?;
                if !(1..=200).contains(&purpose.chars().count()) {
                    return Err("--for text must be 1 to 200 characters");
                }
                request.purpose = Some(purpose);
                continue;
            }
            _ if saving => return Err("save accepts --key, --password, --for and --file"),
            _ => return Err("run accepts --key, --password and --code with --for before --"),
        };
        let name = attached
            .or_else(|| args.next().map(String::as_str))
            .ok_or("give a name after --key, --password or --code")?;
        if !valid_name(name) {
            return Err("a name must start with an ASCII letter or underscore and contain up to 64 ASCII letters, digits or underscores");
        }
        if saving && !requests.is_empty() {
            return Err("save takes exactly one name");
        }
        if requests.iter().any(|request| request.name == name) {
            return Err("each name can be used only once");
        }
        if requests.len() == 5 {
            return Err("run takes at most five names");
        }
        requests.push(Request {
            kind,
            name,
            purpose: None,
        });
    }
    if !saving {
        return Err("give -- followed by a program");
    }
    let request = requests.pop().ok_or("give one name to save")?;
    let file = file.ok_or("give --file followed by a path")?;
    Ok(Invocation::Save(request, file))
}

pub(crate) fn usage_error(message: &str) -> i32 {
    say(&format!("herdr: {message}"));
    say(&format!("herdr: usage: {RUN_USAGE}"));
    say(&format!("herdr:        {SAVE_USAGE}"));
    2
}

pub(crate) fn maybe_run(args: &[String]) -> Option<std::io::Result<CommandOutcome>> {
    let (_, words) = args.split_first()?;
    if command_after_launch_options(words) != Some("secret") {
        return None;
    }
    if words[0] != "secret" {
        return Some(Ok(CommandOutcome::Handled(usage_error(
            "secret must be herdr's first argument",
        ))));
    }

    Some(
        super::spec::print_requested_help(args)
            .map(|help| CommandOutcome::Handled(if help { 0 } else { execute(&words[1..]) })),
    )
}

fn command_after_launch_options(words: &[String]) -> Option<&str> {
    let mut words = words.iter().map(String::as_str);
    while let Some(word) = words.next() {
        match word {
            "--session" | "--remote" | "--remote-keybindings" | "--machine" => {
                words.next();
            }
            "--" => return words.next(),
            option if option.starts_with('-') => {}
            _ => return Some(word),
        }
    }
    None
}

fn execute(args: &[String]) -> i32 {
    let invocation = match parse(args) {
        Ok(parsed) => parsed,
        Err(message) => return usage_error(message),
    };
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => return refuse(&format!("the current folder could not be read: {error}")),
    };
    if cwd.to_str().is_none() {
        return refuse("the current folder is not UTF-8");
    }
    match invocation {
        Invocation::Run(requests, argv) => run(requests, argv, &cwd),
        Invocation::Save(request, file) => save(request, file, &cwd),
    }
}

fn refuse(message: &str) -> i32 {
    say(&format!("herdr: {message}"));
    2
}

fn run(requests: Vec<Request<'_>>, argv: &[String], cwd: &Path) -> i32 {
    let program = display(&argv[0]);
    let argv: Vec<_> = argv.iter().map(OsString::from).collect();
    let path = match run::resolve(&argv[0], cwd) {
        Ok(path) => path,
        Err(error) => return refuse(&format!("{program} could not be resolved: {error}")),
    };
    if path.to_str().is_none() {
        return refuse("the resolved program path is not UTF-8");
    }
    let steps = requests.len() as u8;
    let mut values = Vec::with_capacity(requests.len());
    for (index, request) in requests.into_iter().enumerate() {
        let Request {
            kind,
            name,
            purpose,
        } = request;
        let value = match client::ask(&Ask {
            kind,
            name,
            purpose,
            step: (steps > 1).then_some((index as u8 + 1, steps)),
            target: Target::Run {
                path: &path,
                argv: &argv,
                cwd,
            },
        }) {
            Ok(value) => value,
            Err(failure) => return ask_failed(failure, &format!("{program} was not started")),
        };
        say(&format!("herdr: {name} was received"));
        values.push((name.to_owned(), value));
    }
    match run::run(&path, &argv, cwd, values) {
        Ok(status) => status,
        Err(error) => {
            say(&format!("herdr: could not run {program}: {error}"));
            4
        }
    }
}

fn save(request: Request<'_>, file: &str, cwd: &Path) -> i32 {
    let Request {
        kind,
        name,
        purpose,
    } = request;
    let label = display(file);
    let plan_file = || -> Result<Plan, String> {
        let plan = save::plan(Path::new(file), name, cwd).map_err(|error| error.to_string())?;
        if plan.project.to_str().is_none() {
            return Err("the project path is not UTF-8".into());
        }
        Ok(plan)
    };
    let mut plan = match plan_file() {
        Ok(plan) => plan,
        Err(reason) => return refuse(&format!("cannot save in {label}: {reason}")),
    };
    let mut retries = 2;
    loop {
        let value = match client::ask(&Ask {
            kind,
            name,
            purpose,
            step: None,
            target: Target::Save {
                file: &plan.file,
                project: &plan.project,
                replaces: plan.replaces,
                creates: plan.creates,
            },
        }) {
            Ok(value) => value,
            Err(failure) => return ask_failed(failure, "nothing was saved"),
        };
        let result = save::commit(&plan, name, &value);
        drop(value);
        match result {
            Ok(()) => {
                let action = if plan.replaces { "replaced" } else { "saved" };
                say(&format!("herdr: {action} {name} in {label}"));
                return 0;
            }
            Err(SaveError::Changed) if retries > 0 => {
                retries -= 1;
                plan = match plan_file() {
                    Ok(plan) => plan,
                    Err(reason) => {
                        say(&format!("herdr: {label} changed and cannot be saved: {reason}; nothing was saved"));
                        return 4;
                    }
                };
                say(&format!(
                    "herdr: {label} changed, so {name} is asked for again"
                ));
            }
            Err(SaveError::Changed) => {
                say(&format!("herdr: {label} changed again; nothing was saved"));
                return 4;
            }
            Err(SaveError::Refused(Refusal::IncompatibleValue)) => {
                say("herdr: the value cannot be saved on one line that a shell and Node read the same way; nothing was saved");
                return 4;
            }
            Err(error) => {
                say(&format!(
                    "herdr: could not save {name} in {label}: {error}; nothing was saved"
                ));
                return 4;
            }
        }
    }
}

fn ask_failed(failure: Failure, consequence: &str) -> i32 {
    let (reason, exit) = match failure {
        Failure::Declined => (format!("the person said no; {consequence}"), 3),
        Failure::Expired => (format!("nobody answered; {consequence}"), 3),
        Failure::PaneClosed => (format!("the pane was closed; {consequence}"), 3),
        Failure::Unavailable => (
            format!("the herdr server could not be asked; {consequence}"),
            3,
        ),
        Failure::Unplaced => (
            "this command belongs to no pane herdr knows, so nobody was asked".into(),
            2,
        ),
        Failure::OldServer => (
            "this herdr server is older than herdr secret; it needs an update".into(),
            2,
        ),
        Failure::Caller => (
            "this herdr is not the one the server runs, so nobody was asked".into(),
            2,
        ),
    };
    say(&format!("herdr: {reason}"));
    exit
}

fn display(text: &str) -> String {
    let mut display = String::new();
    for ch in text.chars() {
        if ch.is_control() {
            display.extend(ch.escape_debug());
        } else {
            display.push(ch);
        }
    }
    display
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_five_names_and_counts_purpose_in_characters() {
        let name = format!("_{}", "A".repeat(63));
        let purpose = "é".repeat(200);
        let args = [
            "run",
            "--key",
            "A",
            "--key",
            "B",
            "--key",
            "C",
            "--code",
            "D",
            "--password",
            &name,
            "--for",
            &purpose,
            "--",
            "program",
            "--key=ARG",
        ]
        .map(str::to_owned);
        let Ok(Invocation::Run(requests, argv)) = parse(&args) else {
            panic!("the boundary values should parse");
        };
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[4].name, name);
        assert_eq!(requests[4].purpose, Some(purpose.as_str()));
        assert_eq!(argv, ["program", "--key=ARG"]);
    }

    #[test]
    fn refuses_misplaced_or_duplicate_options_and_invalid_names_and_sizes() {
        let long_name = "A".repeat(65);
        let long_purpose = "é".repeat(201);
        for args in [
            &["run", "--", "program"][..],
            &["run", "--key", "A", "--"],
            &["run", "--key", "A", "program"],
            &["run", "--key", "9A", "--", "program"],
            &["run", "--key", "É", "--", "program"],
            &["run", "--key", &long_name, "--", "program"],
            &["run", "--key", "A", "--for", "", "--", "program"],
            &["run", "--key", "A", "--for", &long_purpose, "--", "program"],
            &[
                "run", "--key", "A", "--key", "B", "--key", "C", "--key", "D", "--key", "E",
                "--key", "F", "--", "program",
            ],
            &["run", "--for", "text", "--key", "A", "--", "program"],
            &[
                "run", "--key", "A", "--for", "text", "--for", "more", "--", "program",
            ],
            &["save", "--code", "A", "--file", ".env"],
            &["save", "--key", "A", "--password", "B", "--file", ".env"],
            &["save", "--key", "A"],
            &[
                "save",
                "--key",
                "A",
                "--file",
                ".env",
                "--file",
                ".env.local",
            ],
            &["save", "--file", ".env"],
        ] {
            let words: Vec<_> = args.iter().map(|word| (*word).to_owned()).collect();
            assert!(parse(&words).is_err(), "{args:?}");
        }
    }
}
