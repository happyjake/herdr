use std::ffi::OsString;
use std::path::Path;

use crate::askpass::say;
use crate::secret::{
    client::{self, Ask, Failure, Kind, Target},
    run,
    save::{self, Plan, Refusal, SaveError},
    sign_in,
};

use super::CommandOutcome;

pub(super) const RUN_USAGE: &str =
    "herdr secret run (--key|--password|--code) NAME [--for TEXT] [--also NAME]… … [--preflight COMMAND] -- PROGRAM [ARG…]";
pub(super) const SAVE_USAGE: &str =
    "herdr secret save (--key|--password) NAME [--for TEXT] --file FILE";
pub(super) const SIGN_IN_USAGE: &str =
    "herdr secret sign-in [--for TEXT] [--code-back] -- PROGRAM [ARG…]";

pub(super) const HELP: &str = "Examples
  herdr secret run --key API_KEY --for 'service setup' -- setup-tool --check
  herdr secret run --password DB_PASSWORD --also PGPASSWORD -- migrate-tool
  herdr secret run --key API_KEY --preflight 'test -f config.json' -- setup-tool
  herdr secret save --key API_KEY --for 'local development' --file .env
  herdr secret sign-in --for 'publish the build' -- gh auth login --web

Place secret immediately after herdr. Run it inside a pane on the local server.
The person answers on a connected device. Allow 10 minutes per value plus time
for the program to run.
Keep values out of chat and shell arguments. The answer must be 1 to 1,000
UTF-8 bytes on a single line, with no NUL character.

NAME starts with an ASCII letter or underscore and contains up to 64 ASCII
letters, digits or underscores. --for is optional, takes 1 to 200 characters
and describes the preceding request. Programs, arguments and paths must be UTF-8.

Run requests 1 to 5 distinct names in order and starts PROGRAM only after
every answer. Each --also NAME gives the preceding request's value to the
program under another name without asking again. It can be repeated, before or
after --for. All names must differ, with at most 16 in all. The person sees
only the requested name.
The program gets the values as environment variables and runs without a
terminal. Standard input from a terminal is replaced by empty input.
--preflight COMMAND runs a shell command before anyone is asked, with empty
input, its output shown as is and none of the requested values. If it fails,
nobody is asked and herdr exits 2.
Herdr never prints the value and masks exact copies of it in both output
streams. The program can store or transmit it.

Save requests one key or password and writes one assignment inside the
current Git project (or the current folder outside Git). Use .env, .env.*,
*.env, .dev.vars or .dev.vars.*. Example, sample, template and dist files
are refused. In Git the file must be ignored and untracked. A changed file
needs a new answer, with up to three requests in all. The saved value is
readable by anyone who can read the file.

Sign-in runs the program without a terminal and shares the first valid HTTPS
link it prints with the person. Open the link on a connected device to sign in.
Allow 60 seconds for the link and 10 minutes for the request. Use --code-back
if the program needs a code pasted into its input. Herdr masks exact copies
of that code in later output. A refusal or timeout stops the program.

Status lines go to stderr. Run and sign-in return the program's exit code
(128 + signal number if signalled) when the program ends on its own.
Save returns 0 after writing. Herdr uses these exit codes on failure.
  2  Wrong use or a refusal before asking.
  3  Not every value was given, or the server could not be asked.
     Values already given are dropped. The program did not start or the file
     was not written. For sign-in, the sign-in was stopped.
  4  An answer was given and herdr could not run the program or save the file.
Herdr's own failure line distinguishes these from a program exiting 2, 3 or 4.";

const MAX_REQUESTS: usize = 5;
/// Counts the requested names and their `--also` names together.
const MAX_NAMES: usize = 16;
const PREFLIGHT_RUN_ONLY: &str = "--preflight can only be used with run";
const INVALID_NAME: &str = "a name must start with an ASCII letter or underscore and contain up to 64 ASCII letters, digits or underscores";

struct Request<'a> {
    kind: Kind,
    name: &'a str,
    purpose: Option<&'a str>,
    /// More variables that get the same value. The person is not asked again.
    also: Vec<&'a str>,
}

impl<'a> Request<'a> {
    fn names(&self) -> impl Iterator<Item = &'a str> + '_ {
        std::iter::once(self.name).chain(self.also.iter().copied())
    }
}

enum Invocation<'a> {
    Run {
        requests: Vec<Request<'a>>,
        preflight: Option<&'a str>,
        argv: &'a [String],
    },
    Save(Request<'a>, &'a str),
    SignIn {
        purpose: Option<&'a str>,
        code_back: bool,
        argv: &'a [String],
    },
}

fn valid_name(name: &str) -> bool {
    name.len() <= 64
        && matches!(name.as_bytes(), [first, rest @ ..]
            if (first.is_ascii_alphabetic() || *first == b'_')
                && rest.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_'))
}

fn check_new_name(requests: &[Request<'_>], name: &str) -> Result<(), &'static str> {
    if !valid_name(name) {
        return Err(INVALID_NAME);
    }
    if requests
        .iter()
        .flat_map(Request::names)
        .any(|used| used == name)
    {
        return Err("each name can be used only once");
    }
    if requests.iter().flat_map(Request::names).count() == MAX_NAMES {
        return Err("run takes at most 16 names, including --also names");
    }
    Ok(())
}

fn parse(args: &[String]) -> Result<Invocation<'_>, &'static str> {
    let saving = match args.first().map(String::as_str) {
        Some("run") => false,
        Some("save") => true,
        Some("sign-in") => return parse_sign_in(&args[1..]),
        _ => return Err("choose run, save or sign-in"),
    };
    let mut args = args[1..].iter();
    let mut requests: Vec<Request<'_>> = Vec::new();
    let mut file = None;
    let mut preflight = None;
    while let Some(arg) = args.next() {
        if !saving && arg == "--" {
            if args.len() == 0 {
                return Err("give a program after --");
            }
            if requests.is_empty() {
                return Err("give at least one name to run");
            }
            return Ok(Invocation::Run {
                requests,
                preflight,
                argv: args.as_slice(),
            });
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
                    return Err("--for must follow a request");
                };
                if request.purpose.is_some() {
                    return Err("give --for only once per request");
                }
                request.purpose = Some(parse_purpose(
                    attached.or_else(|| args.next().map(String::as_str)),
                )?);
                continue;
            }
            "--also" if saving => return Err("--also can only be used with run"),
            "--also" => {
                if requests.is_empty() {
                    return Err("--also must follow a request");
                }
                let name = attached
                    .or_else(|| args.next().map(String::as_str))
                    .ok_or("give a name after --also")?;
                check_new_name(&requests, name)?;
                if let Some(request) = requests.last_mut() {
                    request.also.push(name);
                }
                continue;
            }
            "--preflight" if saving => return Err(PREFLIGHT_RUN_ONLY),
            "--preflight" => {
                if preflight.is_some() {
                    return Err("give --preflight only once");
                }
                preflight = Some(
                    attached
                        .or_else(|| args.next().map(String::as_str))
                        .filter(|command| {
                            // A leading dash is a misplaced option, which the
                            // shell would also read as its own.
                            !command.trim().is_empty() && !command.starts_with('-')
                        })
                        .ok_or("give a command after --preflight")?,
                );
                continue;
            }
            _ if saving => return Err("save accepts --key, --password, --for and --file"),
            _ => {
                return Err(
                    "run accepts --key, --password and --code with --for and --also, and --preflight, before --",
                )
            }
        };
        let name = attached
            .or_else(|| args.next().map(String::as_str))
            .ok_or("give a name after --key, --password or --code")?;
        if saving && !requests.is_empty() {
            return Err("save takes exactly one name");
        }
        check_new_name(&requests, name)?;
        if requests.len() == MAX_REQUESTS {
            return Err("run takes at most five requested names");
        }
        requests.push(Request {
            kind,
            name,
            purpose: None,
            also: Vec::new(),
        });
    }
    if !saving {
        return Err("give -- followed by a program");
    }
    let request = requests.pop().ok_or("give one name to save")?;
    let file = file.ok_or("give --file followed by a path")?;
    Ok(Invocation::Save(request, file))
}

fn parse_purpose(text: Option<&str>) -> Result<&str, &'static str> {
    let text = text.ok_or("give text after --for")?;
    if !(1..=200).contains(&text.chars().count()) {
        return Err("--for text must be 1 to 200 characters");
    }
    Ok(text)
}

fn parse_sign_in(args: &[String]) -> Result<Invocation<'_>, &'static str> {
    let mut args = args.iter();
    let mut purpose = None;
    let mut code_back = false;
    while let Some(arg) = args.next() {
        let (flag, attached) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(flag, value)| (flag, Some(value)));
        match (flag, attached) {
            ("--", None) if args.len() > 0 => {
                return Ok(Invocation::SignIn {
                    purpose,
                    code_back,
                    argv: args.as_slice(),
                });
            }
            ("--", None) => return Err("give a program after --"),
            ("--for", _) if purpose.is_none() => {
                purpose = Some(parse_purpose(
                    attached.or_else(|| args.next().map(String::as_str)),
                )?);
            }
            ("--for", _) => return Err("give --for only once per request"),
            ("--code-back", None) if !code_back => code_back = true,
            ("--code-back", None) => return Err("give --code-back only once"),
            ("--preflight", _) => return Err(PREFLIGHT_RUN_ONLY),
            _ => return Err("sign-in accepts --for and --code-back before --"),
        }
    }
    Err("give -- followed by a program")
}

pub(crate) fn usage_error(message: &str) -> i32 {
    say(&format!("herdr: {message}"));
    say(&format!("herdr: usage: {RUN_USAGE}"));
    say(&format!("herdr:        {SAVE_USAGE}"));
    say(&format!("herdr:        {SIGN_IN_USAGE}"));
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
        Invocation::Run {
            requests,
            preflight,
            argv,
        } => run(requests, preflight, argv, &cwd),
        Invocation::Save(request, file) => save(request, file, &cwd),
        Invocation::SignIn {
            purpose,
            code_back,
            argv,
        } => sign_in(argv, &cwd, purpose, code_back),
    }
}

fn sign_in(argv: &[String], cwd: &Path, purpose: Option<&str>, code_back: bool) -> i32 {
    let program = display(&argv[0]);
    let path = match run::resolve(argv[0].as_ref(), cwd) {
        Ok(path) => path,
        Err(error) => return refuse(&format!("{program} could not be resolved: {error}")),
    };
    if path.to_str().is_none() {
        return refuse("the resolved program path is not UTF-8");
    }
    match sign_in::run(&path, argv, cwd, purpose, code_back) {
        Ok(status) => {
            say(&format!(
                "herdr: the sign-in program exited with status {status}"
            ));
            status
        }
        Err(sign_in::Stopped::NoLink) => {
            say("herdr: the program printed no link in 60 seconds, so nobody was asked; it was stopped");
            3
        }
        Err(sign_in::Stopped::Signal(signal)) => {
            say("herdr: stopped by a signal; the sign-in was stopped");
            128 + signal
        }
        Err(sign_in::Stopped::ServerEnded) => {
            say("herdr: the herdr server ended the request; the sign-in was stopped");
            3
        }
        Err(sign_in::Stopped::Request(failure)) => ask_failed(failure, "the sign-in was stopped"),
        Err(sign_in::Stopped::Start(error)) => refuse(&format!("could not run {program}: {error}")),
        Err(sign_in::Stopped::Program(error)) => {
            say(&format!(
                "herdr: could not continue {program}: {error}; the sign-in was stopped"
            ));
            3
        }
    }
}

fn refuse(message: &str) -> i32 {
    say(&format!("herdr: {message}"));
    2
}

fn run(requests: Vec<Request<'_>>, preflight: Option<&str>, argv: &[String], cwd: &Path) -> i32 {
    let program = display(&argv[0]);
    let argv: Vec<_> = argv.iter().map(OsString::from).collect();
    let path = match run::resolve(&argv[0], cwd) {
        Ok(path) => path,
        Err(error) => return refuse(&format!("{program} could not be resolved: {error}")),
    };
    if path.to_str().is_none() {
        return refuse("the resolved program path is not UTF-8");
    }
    if let Some(command) = preflight {
        match run::preflight(command, cwd) {
            Ok(status) if status.success() => {}
            Ok(status) => {
                return refuse(&format!(
                    "the preflight command failed ({status}), so nobody was asked"
                ))
            }
            Err(error) => {
                return refuse(&format!(
                    "could not run the preflight command: {error}; nobody was asked"
                ))
            }
        }
    }
    let steps = requests.len() as u8;
    let mut values = Vec::with_capacity(requests.len());
    for (index, request) in requests.into_iter().enumerate() {
        let names = request.names().map(str::to_owned).collect();
        let Request {
            kind,
            name,
            purpose,
            ..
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
        values.push((names, value));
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
        ..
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
    fn sign_in_accepts_a_purpose_and_code_back_before_the_program() {
        let purpose = "é".repeat(200);
        let args = words(&[
            "sign-in",
            "--code-back",
            "--for",
            &purpose,
            "--",
            "program",
            "--key=ARG",
        ]);
        let Ok(Invocation::SignIn {
            purpose: parsed,
            code_back,
            argv,
        }) = parse(&args)
        else {
            panic!("valid sign-in options should parse");
        };
        assert_eq!(parsed, Some(purpose.as_str()));
        assert!(code_back);
        assert_eq!(argv, ["program", "--key=ARG"]);
        assert!(parse(&words(&["sign-in", "--for=setup", "--", "program"])).is_ok());
    }

    #[test]
    fn sign_in_refuses_extra_options_and_requires_a_program() {
        let long = "é".repeat(201);
        for args in [
            &["sign-in"][..],
            &["sign-in", "program"],
            &["sign-in", "--"],
            &["sign-in", "--code-back=true", "--", "program"],
            &["sign-in", "--code-back", "--code-back", "--", "program"],
            &["sign-in", "--key", "NAME", "--", "program"],
            &["sign-in", "--for", "", "--", "program"],
            &["sign-in", "--for", &long, "--", "program"],
            &["sign-in", "--for=one", "--for=two", "--", "program"],
        ] {
            assert!(parse(&words(args)).is_err(), "{args:?}");
        }
    }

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
        let Ok(Invocation::Run { requests, argv, .. }) = parse(&args) else {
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

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|word| (*word).to_owned()).collect()
    }

    fn names(args: &[&str]) -> Vec<(String, Vec<String>, Option<String>)> {
        match parse(&words(args)) {
            Ok(Invocation::Run { requests, .. }) => requests
                .into_iter()
                .map(|request| {
                    (
                        request.name.to_owned(),
                        request.also.into_iter().map(str::to_owned).collect(),
                        request.purpose.map(str::to_owned),
                    )
                })
                .collect(),
            Ok(_) => panic!("{args:?} did not parse as run"),
            Err(message) => panic!("{args:?}: {message}"),
        }
    }

    fn refusal(args: &[&str]) -> &'static str {
        match parse(&words(args)) {
            Ok(_) => panic!("{args:?} should be refused"),
            Err(message) => message,
        }
    }

    #[test]
    fn also_names_join_the_preceding_request_on_either_side_of_its_purpose() {
        assert_eq!(
            names(&[
                "run",
                "--password",
                "A",
                "--also",
                "A1",
                "--for",
                "text",
                "--also=A2",
                "--key=B",
                "--code",
                "C",
                "--for=more",
                "--also",
                "C1",
                "--",
                "program",
                "--also",
                "ARG",
            ]),
            [
                (
                    "A".into(),
                    vec!["A1".into(), "A2".into()],
                    Some("text".into())
                ),
                ("B".into(), vec![], None),
                ("C".into(), vec!["C1".into()], Some("more".into())),
            ]
        );
    }

    #[test]
    fn also_names_count_toward_sixteen_names_but_not_five_requests() {
        let also: Vec<_> = (0..12).map(|index| format!("--also=N{index}")).collect();
        let args = |requests: &[&'static str], also: &[String]| {
            let mut args = vec!["run".to_owned()];
            args.extend(requests.iter().map(|name| format!("--key={name}")));
            args.extend_from_slice(also);
            args.extend(["--".to_owned(), "program".to_owned()]);
            args
        };
        let five = ["A", "B", "C", "D", "E"];
        assert!(parse(&args(&five, &also[..11])).is_ok());
        assert_eq!(
            parse(&args(&five, &also)).err(),
            Some("run takes at most 16 names, including --also names")
        );
        assert_eq!(
            parse(&args(&["A", "B", "C", "D", "E", "F"], &[])).err(),
            Some("run takes at most five requested names")
        );

        // A request can also be the name that passes the limit.
        let mut late: Vec<_> = (0..15).map(|index| format!("--also=N{index}")).collect();
        late.insert(0, "run".into());
        late.insert(1, "--key=A".into());
        late.extend(["--key=B".into(), "--".into(), "program".into()]);
        assert_eq!(
            parse(&late).err(),
            Some("run takes at most 16 names, including --also names")
        );
        late.remove(2);
        assert!(parse(&late).is_ok());
    }

    #[test]
    fn refuses_misplaced_invalid_and_repeated_also_names() {
        for args in [
            &["run", "--also", "B", "--key", "A", "--", "program"][..],
            &["run", "--also=B", "--", "program"],
        ] {
            assert_eq!(refusal(args), "--also must follow a request");
        }
        for args in [
            &["save", "--key", "A", "--also", "B", "--file", ".env"][..],
            &["save", "--also=B", "--key", "A", "--file", ".env"],
        ] {
            assert_eq!(refusal(args), "--also can only be used with run");
        }
        for name in ["9B", "É", "", "B=C", "--"] {
            assert_eq!(
                refusal(&["run", "--key", "A", "--also", name, "--", "program"]),
                INVALID_NAME
            );
        }
        assert_eq!(
            refusal(&["run", "--key", "A", "--also"]),
            "give a name after --also"
        );
        for args in [
            &["run", "--key", "A", "--also", "A", "--", "program"][..],
            &["run", "--key=A", "--also=B", "--also=B", "--", "program"],
            &["run", "--key=A", "--also=B", "--key=B", "--", "program"],
            &["run", "--key=A", "--key=B", "--also=A", "--", "program"],
            &[
                "run", "--key=A", "--also=C", "--key=B", "--also=C", "--", "program",
            ],
        ] {
            assert_eq!(refusal(args), "each name can be used only once");
        }
    }

    #[test]
    fn run_accepts_one_preflight_command_anywhere_before_the_program() {
        for args in [
            &[
                "run",
                "--preflight",
                "test A = A",
                "--key",
                "A",
                "--",
                "program",
            ][..],
            &["run", "--key=A", "--preflight=test A = A", "--", "program"],
        ] {
            let args = words(args);
            let Ok(Invocation::Run {
                requests,
                preflight,
                argv,
            }) = parse(&args)
            else {
                panic!("{args:?} should parse");
            };
            assert_eq!(requests.len(), 1);
            assert_eq!(preflight, Some("test A = A"));
            assert_eq!(argv, ["program"]);
        }
        let args = words(&["run", "--key=A", "--", "program", "--preflight", ""]);
        let Ok(Invocation::Run {
            preflight, argv, ..
        }) = parse(&args)
        else {
            panic!("program arguments should not be parsed");
        };
        assert_eq!(preflight, None);
        assert_eq!(argv, ["program", "--preflight", ""]);
    }

    #[test]
    fn refuses_empty_repeated_and_misplaced_preflight_commands() {
        for args in [
            &["run", "--key=A", "--preflight", "", "--", "program"][..],
            &["run", "--key=A", "--preflight=", "--", "program"],
            &["run", "--key=A", "--preflight", " \t\n", "--", "program"],
            &["run", "--key=A", "--preflight"],
            &["run", "--key=A", "--preflight", "--", "program"],
            &["run", "--preflight", "--key=A", "--", "program"],
            &["run", "--preflight", "--key", "A", "--", "program"],
            &[
                "run",
                "--key=A",
                "--preflight",
                "--password=B",
                "--",
                "program",
            ],
            &["run", "--key=A", "--preflight=-x", "--", "program"],
        ] {
            assert_eq!(refusal(args), "give a command after --preflight");
        }
        assert_eq!(
            refusal(&[
                "run",
                "--key=A",
                "--preflight=true",
                "--preflight",
                "true",
                "--",
                "program",
            ]),
            "give --preflight only once"
        );
        for args in [
            &["save", "--key=A", "--preflight", "true", "--file", ".env"][..],
            &["save", "--preflight=true", "--key=A", "--file", ".env"],
            &["sign-in", "--preflight", "true", "--", "program"],
            &["sign-in", "--preflight=true", "--", "program"],
        ] {
            assert_eq!(refusal(args), PREFLIGHT_RUN_ONLY);
        }
        assert_eq!(
            refusal(&["ask", "--preflight", "true"]),
            "choose run, save or sign-in"
        );
    }

    #[test]
    fn a_preflight_that_cannot_start_exits_two_before_asking() {
        const CHILD: &str = "SECRET_PREFLIGHT_SPAWN_TEST";
        if std::env::var_os(CHILD).is_some() {
            let request = Request {
                kind: Kind::Key,
                name: "A",
                purpose: None,
                also: Vec::new(),
            };
            let status = run(
                vec![request],
                Some("true"),
                &words(&["/bin/sh"]),
                Path::new("/missing"),
            );
            std::process::exit(status);
        }
        // Running the command changes process-wide signals, so use a child.
        // Its message tells this refusal from other refusals that exit 2.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--nocapture",
                "cli::secret::tests::a_preflight_that_cannot_start_exits_two_before_asking",
            ])
            .env(CHILD, "1")
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_CLIENT_SOCKET_PATH")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(
            stderr.contains("herdr: could not run the preflight command: "),
            "{stderr}"
        );
        assert!(stderr.ends_with("; nobody was asked\n"), "{stderr}");
        assert!(!stderr.contains("waiting for a person"), "{stderr}");
    }
}
