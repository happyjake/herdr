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

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) mod local {
    use super::{SecretRequestInfo, SecretRunInfo, SecretSaveInfo};
    use crate::api::schema::{
        PasswordRequestRunParams, PasswordRequestSaveParams, PasswordRequestSecretParams,
        SecretKind,
    };
    use crate::password_request::{
        keep, requester::escape_text, Judgment, RequestFacts, Requester,
    };
    use crate::platform::password_request::ProcessIdentity;
    use std::path::{Component, Path};

    pub(crate) struct Claim {
        kind: SecretKind,
        name: String,
        purpose: Option<String>,
        step: Option<u8>,
        steps: Option<u8>,
        target: Target,
    }

    enum Target {
        Run(PasswordRequestRunParams),
        Save(PasswordRequestSaveParams),
    }

    impl Claim {
        pub(crate) fn validate(prompt: &str, params: PasswordRequestSecretParams) -> Option<Self> {
            let PasswordRequestSecretParams {
                kind,
                name,
                purpose,
                step,
                steps,
                run,
                save,
            } = params;
            if !prompt.is_empty()
                || !valid_name(&name)
                || purpose
                    .as_ref()
                    .is_some_and(|text| !(1..=200).contains(&text.chars().count()))
            {
                return None;
            }
            let target = match (run, save) {
                (Some(run), None) => {
                    let valid_steps = match (step, steps) {
                        (None, None) => true,
                        (Some(step), Some(steps @ 2..=5)) => (1..=steps).contains(&step),
                        _ => false,
                    };
                    if !valid_path(&run.path)
                        || !valid_path(&run.cwd)
                        || run.argv.is_empty()
                        || run.argv.iter().any(|arg| arg.contains('\0'))
                        || !valid_steps
                    {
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
                kind,
                name,
                purpose,
                step,
                steps,
                target,
            })
        }

        pub(crate) fn judgment(self, peer: ProcessIdentity, executable: &Path) -> Judgment {
            let (directory, grace) = match &self.target {
                Target::Run(run) => (&run.cwd, true),
                Target::Save(save) => (&save.project, false),
            };
            let project =
                keep::project_folder(Path::new(directory)).filter(|path| path.to_str().is_some());
            let keep = project
                .as_deref()
                .and_then(Path::to_str)
                .filter(|_| self.kind != SecretKind::Code)
                .map(|project| keep::identity(&["secret", &self.name, project], grace));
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
            let mut secret = SecretRequestInfo {
                name: self.name,
                purpose: self.purpose.as_deref().map(display),
                step: self.step,
                steps: self.steps,
                run: None,
                save: None,
            };
            let command = match self.target {
                Target::Run(run) => {
                    secret.run = Some(SecretRunInfo {
                        path: display(&abbreviate(Path::new(&run.path))),
                        cwd: display(&abbreviate(Path::new(&run.cwd))),
                        project: project.as_deref().map(|path| display(&abbreviate(path))),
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
                    asks: match self.kind {
                        SecretKind::Key => "key",
                        SecretKind::Password => "password",
                        SecretKind::Code => "code",
                    }
                    .into(),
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
