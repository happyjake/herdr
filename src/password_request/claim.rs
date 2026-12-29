use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SecretRequestInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<SecretRunInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub save: Option<SecretSaveInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sign_in: Option<SecretSignInInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SecretRunInfo {
    pub path: String,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SecretSaveInfo {
    /// File path relative to the project directory.
    pub file: String,
    pub project: String,
    pub replaces: bool,
    pub creates: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SecretSignInInfo {
    pub site: String,
    pub link: String,
    pub words: String,
    pub code_back: bool,
    #[serde(flatten)]
    pub program: SecretRunInfo,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) mod local {
    use super::{SecretRequestInfo, SecretRunInfo, SecretSaveInfo, SecretSignInInfo};
    use crate::api::schema::{
        PasswordRequestRunParams, PasswordRequestSaveParams, PasswordRequestSecretInput,
        PasswordRequestSecretParams, PasswordRequestSignInClaim, PasswordRequestSignInParams,
        SecretKind,
    };
    use crate::password_request::{
        keep,
        requester::{escape_text, needs_escape},
        Judgment, RequestFacts, Requester,
    };
    use crate::platform::password_request::ProcessIdentity;
    use crate::web_url::safe_web_url;
    use std::cell::Cell;
    use std::path::{Component, Path};

    pub(crate) const SIGN_IN_WORD_CHARS: usize = 2000;
    pub(crate) const SIGN_IN_WORD_LINES: usize = 20;

    pub(crate) fn valid_sign_in_word_char(ch: char) -> bool {
        ch == '\n' || !needs_escape(ch)
    }

    pub(crate) struct Claim {
        asks: &'static str,
        name: String,
        purpose: Option<String>,
        step: Option<u8>,
        steps: Option<u8>,
        target: Target,
    }

    enum Target {
        Run(PasswordRequestRunParams),
        Save(PasswordRequestSaveParams),
        SignIn {
            run: PasswordRequestRunParams,
            link: String,
            words: String,
            code_back: bool,
        },
    }

    impl Claim {
        pub(crate) fn validate(prompt: &str, params: PasswordRequestSecretInput) -> Option<Self> {
            if !prompt.is_empty() {
                return None;
            }
            match params {
                PasswordRequestSecretInput::Password(params) => Self::validate_password(params),
                PasswordRequestSecretInput::SignIn(params) => Self::validate_sign_in(params),
            }
        }

        fn validate_password(params: PasswordRequestSecretParams) -> Option<Self> {
            let PasswordRequestSecretParams {
                kind,
                name,
                purpose,
                step,
                steps,
                run,
                save,
            } = params;
            if !valid_name(&name) || !valid_purpose(purpose.as_deref()) {
                return None;
            }
            let target = match (run, save) {
                (Some(run), None) => {
                    let valid_steps = match (step, steps) {
                        (None, None) => true,
                        (Some(step), Some(steps @ 2..=5)) => (1..=steps).contains(&step),
                        _ => false,
                    };
                    if !valid_run(&run) || !valid_steps {
                        return None;
                    }
                    Target::Run(run)
                }
                (None, Some(mut save))
                    if kind != SecretKind::Code && step.is_none() && steps.is_none() =>
                {
                    if !valid_path(&save.file)
                        || !valid_path(&save.project)
                        || (save.replaces && save.creates)
                    {
                        return None;
                    }
                    let relative = Path::new(&save.file).strip_prefix(&save.project).ok()?;
                    if relative.as_os_str().is_empty()
                        || relative
                            .components()
                            .any(|part| !matches!(part, Component::Normal(_)))
                    {
                        return None;
                    }
                    save.file = relative.to_str()?.to_owned();
                    Target::Save(save)
                }
                _ => return None,
            };
            Some(Self {
                asks: match kind {
                    SecretKind::Key => "key",
                    SecretKind::Password => "password",
                    SecretKind::Code => "code",
                },
                name,
                purpose,
                step,
                steps,
                target,
            })
        }

        fn validate_sign_in(params: PasswordRequestSignInClaim) -> Option<Self> {
            let PasswordRequestSignInParams {
                path,
                argv,
                cwd,
                link,
                words,
                code_back,
            } = params.sign_in;
            let run = PasswordRequestRunParams { path, argv, cwd };
            if !valid_purpose(params.purpose.as_deref())
                || !valid_run(&run)
                || words.chars().count() > SIGN_IN_WORD_CHARS
                || words.split('\n').count() > SIGN_IN_WORD_LINES
                || !words.chars().all(valid_sign_in_word_char)
            {
                return None;
            }
            Some(Self {
                asks: "sign-in",
                name: sign_in_site(&link)?,
                purpose: params.purpose,
                step: None,
                steps: None,
                target: Target::SignIn {
                    run,
                    link,
                    words,
                    code_back,
                },
            })
        }

        pub(crate) fn judgment(self, peer: ProcessIdentity, executable: &Path) -> Judgment {
            let (directory, keep_grace) = match &self.target {
                Target::Run(run) => (&run.cwd, Some(true)),
                Target::Save(save) => (&save.project, Some(false)),
                Target::SignIn { run, .. } => (&run.cwd, None),
            };
            let project =
                keep::project_folder(Path::new(directory)).filter(|path| path.to_str().is_some());
            let keep = project
                .as_deref()
                .and_then(Path::to_str)
                .filter(|_| self.asks != "code")
                .zip(keep_grace)
                .map(|(project, grace)| keep::identity(&["secret", &self.name, project], grace));
            let home = crate::worktree::home_dir();
            let canonical_home = home.as_ref().and_then(|path| path.canonicalize().ok());
            let abbreviate = |text: &Path| {
                let relative = home
                    .as_deref()
                    .and_then(|home| text.strip_prefix(home).ok())
                    .or_else(|| text.strip_prefix(canonical_home.as_deref()?).ok());
                match relative {
                    Some(relative) if relative.as_os_str().is_empty() => "~".into(),
                    Some(relative) => format!("~/{}", relative.display()),
                    None => text.to_string_lossy().into_owned(),
                }
            };
            let run_info = |run: &PasswordRequestRunParams| SecretRunInfo {
                path: display(&abbreviate(Path::new(&run.path))),
                cwd: display(&abbreviate(Path::new(&run.cwd))),
                project: project.as_deref().map(|path| display(&abbreviate(path))),
            };
            let mut secret = SecretRequestInfo {
                name: self.name,
                purpose: self.purpose.as_deref().map(display),
                step: self.step,
                steps: self.steps,
                run: None,
                save: None,
                sign_in: None,
            };
            let command = match self.target {
                Target::Run(run) => {
                    secret.run = Some(run_info(&run));
                    run.argv.join(" ")
                }
                Target::SignIn {
                    run,
                    link,
                    words,
                    code_back,
                } => {
                    secret.sign_in = Some(SecretSignInInfo {
                        site: secret.name.clone(),
                        link,
                        words,
                        code_back,
                        program: run_info(&run),
                    });
                    run.argv.join(" ")
                }
                Target::Save(save) => {
                    let project = Path::new(&save.project);
                    secret.save = Some(SecretSaveInfo {
                        file: display(&save.file),
                        project: display(&abbreviate(project)),
                        replaces: save.replaces,
                        creates: save.creates,
                    });
                    let suffix = if save.replaces {
                        " (replaces the one there)"
                    } else if save.creates {
                        " (a new file)"
                    } else {
                        ""
                    };
                    let file = abbreviate(&project.join(&save.file));
                    format!("save {} in {file}{suffix}", secret.name)
                }
            };
            let (command, command_cut) = escape_text(&command, 4096, str::len);
            Judgment {
                caller: peer,
                keep: keep.filter(|_| !command_cut),
                facts: RequestFacts {
                    asks: self.asks.into(),
                    checked: true,
                    unknown: Vec::new(),
                    requester: Requester {
                        program: "herdr".into(),
                        path: Some(display(&abbreviate(executable))),
                        system: false,
                        account: None,
                        host: None,
                        key: None,
                    },
                    command: Some(command),
                    command_cut,
                    far: false,
                    secret: Some(secret),
                },
                prompt: String::new(),
                prompt_digest: None,
            }
        }
    }

    pub(crate) fn sign_in_site(link: &str) -> Option<String> {
        let authority = safe_web_url(link)?
            .strip_prefix("https://")?
            .split(['/', '?', '#'])
            .next()?;
        // Require an authority even if the URL parser would accept extra
        // slashes or normalize away empty user information.
        if authority.is_empty()
            || authority.contains('@')
            || authority.ends_with(':')
            || link.chars().count() > 2000
            || link
                .chars()
                .any(|ch| ch == '\\' || needs_escape(ch) || ch.is_whitespace())
        {
            return None;
        }
        let invalid = Cell::new(false);
        let url = url::Url::options()
            .syntax_violation_callback(Some(&|violation| match violation {
                url::SyntaxViolation::NonUrlCodePoint | url::SyntaxViolation::PercentDecode => {}
                _ => invalid.set(true),
            }))
            .parse(link)
            .ok()?;
        if invalid.get() {
            return None;
        }
        let host = url.host_str()?;
        Some(match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        })
    }

    fn valid_purpose(purpose: Option<&str>) -> bool {
        purpose.is_none_or(|text| (1..=200).contains(&text.chars().count()))
    }

    fn valid_run(run: &PasswordRequestRunParams) -> bool {
        valid_path(&run.path)
            && valid_path(&run.cwd)
            && !run.argv.is_empty()
            && !run.argv.iter().any(|arg| arg.contains('\0'))
    }

    fn valid_name(name: &str) -> bool {
        name.len() <= 64
            && matches!(name.as_bytes(), [first, rest @ ..]
                if (first.is_ascii_alphabetic() || *first == b'_')
                    && rest.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_'))
    }

    fn valid_path(text: &str) -> bool {
        let path = Path::new(text);
        text.len() <= 4096
            && path.is_absolute()
            && !text.contains('\0')
            && !path.components().any(|part| part == Component::ParentDir)
    }

    fn display(text: &str) -> String {
        escape_text(text, usize::MAX, str::len).0
    }
}
