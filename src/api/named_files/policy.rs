use std::path::{Path, PathBuf};

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListedFile {
    pub canonical: PathBuf,
    pub spelling: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Folders {
    pub foreground: Option<PathBuf>,
    pub pane: Option<PathBuf>,
}

#[derive(Debug)]
pub(crate) enum Refusal {
    Gone,
    Refused,
}

/// The hand-over policy has no answer cache. Every open or export can
/// construct it afresh and check the stored spelling under the current rules.
pub(crate) struct Policy {
    home: Option<PathBuf>,
    roots: Vec<PathBuf>,
    protected: Vec<PathBuf>,
    extra_secrets: Vec<regex::Regex>,
}

impl Policy {
    pub(crate) fn for_server(config: &crate::config::NamedFilesConfig) -> Self {
        let temp_roots = std::iter::once(std::env::temp_dir());
        #[cfg(unix)]
        let temp_roots = temp_roots.chain(["/tmp", "/private/tmp", "/var/tmp"].map(PathBuf::from));
        Self::new(
            crate::worktree::home_dir(),
            temp_roots,
            &config.extra_roots,
            &config.extra_secrets,
            [
                crate::config::config_dir(),
                crate::config::config_path(),
                crate::config::state_dir(),
                crate::session::data_dir(),
            ],
        )
    }

    fn new(
        home: Option<PathBuf>,
        temp_roots: impl IntoIterator<Item = PathBuf>,
        extra_roots: &[String],
        extra_secrets: &[String],
        protected: impl IntoIterator<Item = PathBuf>,
    ) -> Self {
        let home = home.filter(|path| path.is_absolute());
        let roots = home
            .iter()
            .cloned()
            .chain(temp_roots)
            .chain(
                extra_roots
                    .iter()
                    .filter_map(|root| expand(root, home.as_deref())),
            )
            .filter(|root| root.is_absolute())
            .filter_map(|root| root.canonicalize().ok())
            .filter(|root| root.is_dir())
            .collect();
        let protected = protected
            .into_iter()
            .filter_map(|path| {
                if path.is_absolute() {
                    Some(path)
                } else {
                    std::env::current_dir().ok().map(|cwd| cwd.join(path))
                }
            })
            .flat_map(|path| [path.canonicalize().ok(), Some(path)])
            .flatten()
            .collect();
        Self {
            home,
            roots,
            protected,
            extra_secrets: extra_secrets
                .iter()
                .filter_map(|glob| compile_glob(glob))
                .collect(),
        }
    }

    pub(super) fn resolve(&self, path: &str, folders: &Folders) -> Option<ListedFile> {
        let expanded = expand(path, self.home.as_deref())?;
        if expanded.is_absolute() {
            return self.check_absolute(&expanded).ok();
        }
        // Avoid using a partial absolute path (for example C:foo on Windows)
        // as if it were relative to either of the pane's folders.
        if !matches!(
            expanded.components().next()?,
            std::path::Component::Normal(_)
                | std::path::Component::CurDir
                | std::path::Component::ParentDir
        ) {
            return None;
        }
        if let Some(foreground) = &folders.foreground {
            match self.check_absolute(&foreground.join(&expanded)) {
                Ok(file) => return Some(file),
                Err(Refusal::Refused) => return None,
                Err(Refusal::Gone) => {}
            }
        }
        let pane = folders.pane.as_ref()?;
        if folders.foreground.as_ref() == Some(pane) {
            return None;
        }
        self.check_absolute(&pane.join(expanded)).ok()
    }

    pub(crate) fn check_absolute(&self, spelling: &Path) -> Result<ListedFile, Refusal> {
        if !spelling.is_absolute() || self.is_secret(spelling) {
            return Err(Refusal::Refused);
        }
        let canonical = spelling.canonicalize().map_err(refusal_for_io)?;
        if !self.roots.iter().any(|root| canonical.starts_with(root)) || self.is_secret(&canonical)
        {
            return Err(Refusal::Refused);
        }
        // Reject a final symlink if it appeared between canonicalizing and
        // checking the file type. A future open still needs its own validation.
        if !canonical
            .symlink_metadata()
            .map_err(refusal_for_io)?
            .is_file()
        {
            return Err(Refusal::Refused);
        }
        Ok(ListedFile {
            canonical,
            spelling: spelling.to_path_buf(),
        })
    }

    fn is_secret(&self, path: &Path) -> bool {
        if self
            .protected
            .iter()
            .any(|protected| path.starts_with(protected))
        {
            return true;
        }
        let components: Vec<_> = path
            .iter()
            .map(|part| part.to_string_lossy().to_lowercase())
            .collect();
        components.iter().any(|part| secret_component(part))
            || SECRET_TREES
                .iter()
                .any(|tree| components.windows(tree.len()).any(|parts| parts == *tree))
            || extra_secret(path, &components, &self.extra_secrets)
    }
}

fn expand(path: &str, home: Option<&Path>) -> Option<PathBuf> {
    match path.strip_prefix("~/") {
        Some(tail) => {
            // Repeated separators after ~ still belong under the home.
            Some(home?.join(tail.trim_start_matches(|ch| ch == '/' || cfg!(windows) && ch == '\\')))
        }
        None => Some(PathBuf::from(path)),
    }
}

fn refusal_for_io(error: std::io::Error) -> Refusal {
    match error.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => Refusal::Gone,
        _ => Refusal::Refused,
    }
}

// Match components and contiguous subpaths anywhere in the path. Keep broad
// directories to stores that hold private data, and name specific files in
// directories that also hold ordinary work such as agent plans.
const SECRET_COMPONENTS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".gpg",
    ".aws",
    ".azure",
    ".oci",
    ".kube",
    ".docker",
    ".minikube",
    ".pulumi",
    ".password-store",
    ".thunderbird",
    ".mozilla",
    ".jfrog",
    ".terraform.d",
    ".netrc",
    "_netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".gitconfig",
    ".yarnrc",
    ".yarnrc.yml",
    ".boto",
    ".s3cfg",
    ".pgpass",
    ".my.cnf",
    ".zsh_history",
    ".bash_history",
    ".sh_history",
    ".ash_history",
    ".ksh_history",
    ".history",
    ".python_history",
    ".node_repl_history",
    ".mysql_history",
    ".psql_history",
    ".sqlite_history",
    ".lesshst",
    "fish_history",
    "consolehost_history.txt",
    ".vault-token",
    ".terraformrc",
    "terraform.tfstate",
    "terraform.tfstate.backup",
    "login data",
    "login data for account",
    "logins.json",
    "cookies.binarycookies",
    "application_default_credentials.json",
    "key3.db",
    "key4.db",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ecdsa_sk",
    "id_ed25519",
    "id_ed25519_sk",
    "identity",
    "authorized_keys",
];

const SECRET_TREES: &[&[&str]] = &[
    &[".git", "config"],
    &[".git", "config.worktree"],
    &[".config", "gcloud"],
    &[".config", "gh"],
    &[".config", "glab"],
    &[".config", "doctl"],
    &[".config", "rclone"],
    &[".config", "hub"],
    &[".config", "containers"],
    &[".config", "podman"],
    &[".config", "helm"],
    &[".config", "fish", "fish_variables"],
    &[".config", "pip", "pip.conf"],
    &[".config", "1password"],
    &[".config", "op"],
    &[".config", "bitwarden"],
    &[".config", "keepassxc"],
    &[".local", "share", "kwalletd"],
    &[".local", "share", "keyrings"],
    &[".config", "google-chrome"],
    &[".config", "chromium"],
    &[".config", "microsoft-edge"],
    &[".config", "bravesoftware"],
    &[".config", "vivaldi"],
    &["library", "keychains"],
    &["library", "cookies"],
    &["library", "messages"],
    &["library", "mail"],
    &["library", "safari"],
    &["library", "httpstorages"],
    &["library", "application support", "google", "chrome"],
    &["library", "application support", "chromium"],
    &["library", "application support", "firefox"],
    &["library", "application support", "microsoft edge"],
    &["library", "application support", "bravesoftware"],
    &["library", "application support", "vivaldi"],
    &["library", "application support", "1password"],
    &["library", "application support", "bitwarden"],
    &["library", "containers", "com.apple.mail"],
    &["library", "containers", "com.apple.safari"],
    &["library", "containers", "com.docker.docker"],
    &["appdata", "local", "google", "chrome"],
    &["appdata", "local", "microsoft", "edge"],
    &["appdata", "roaming", "mozilla", "firefox"],
    &["appdata", "roaming", "thunderbird"],
    &[".claude", ".credentials.json"],
    &[".claude", "credentials.json"],
    &[".codex", "auth.json"],
    &[".pi", "agent", "auth.json"],
    &[".gemini", "oauth_creds.json"],
    &[".gemini", "google_accounts.json"],
    &[".cargo", "credentials"],
    &[".cargo", "credentials.toml"],
    &[".bundle", "config"],
    &[".m2", "settings.xml"],
    &[".m2", "settings-security.xml"],
    &[".gradle", "gradle.properties"],
    &[".composer", "auth.json"],
    &[".config", "composer", "auth.json"],
    &["nuget", "nuget.config"],
    &[".config", "herdr"],
    &[".config", "herdr-dev"],
    &[".local", "state", "herdr"],
    &[".local", "state", "herdr-dev"],
    &["appdata", "roaming", "herdr"],
    &["appdata", "roaming", "herdr-dev"],
];

const SECRET_EXTENSIONS: &[&str] = &[
    "pem",
    "key",
    "p12",
    "pfx",
    "jks",
    "keystore",
    "kdbx",
    "keychain",
    "keychain-db",
    "keyring",
    "ppk",
    "pkcs8",
    "pkcs12",
    "jceks",
    "ovpn",
];

fn secret_component(part: &str) -> bool {
    if SECRET_COMPONENTS.contains(&part) || part == ".env" {
        return true;
    }
    if let Some(suffix) = part.strip_prefix(".env.") {
        let last = suffix.rsplit('.').next().unwrap_or_default();
        return !matches!(last, "example" | "sample" | "template" | "dist");
    }
    if let Some((_, extension)) = part.rsplit_once('.') {
        if SECRET_EXTENSIONS.contains(&extension) {
            return true;
        }
    }
    let name = part
        .trim_start_matches('.')
        .split('.')
        .next()
        .unwrap_or_default();
    matches!(
        name,
        "credential" | "credentials" | "secret" | "secrets" | "token" | "tokens"
    )
}

fn extra_secret(path: &Path, components: &[String], globs: &[regex::Regex]) -> bool {
    if globs.is_empty() {
        return false;
    }
    let path = path.to_string_lossy();
    #[cfg(windows)]
    let path = path.replace('\\', "/");
    globs
        .iter()
        .any(|glob| glob.is_match(&path) || components.iter().any(|part| glob.is_match(part)))
}

// Glob stars and question marks stop at a separator; a double star spans
// directories. Character classes follow shell glob syntax.
fn compile_glob(glob: &str) -> Option<regex::Regex> {
    let mut pattern = String::from(r"\A");
    let mut chars = glob.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '*' if chars.next_if_eq(&'*').is_some() => {
                if chars.next_if_eq(&'/').is_some() {
                    pattern.push_str("(?:.*/)?");
                } else {
                    pattern.push_str(".*");
                }
            }
            '*' => pattern.push_str("[^/]*"),
            '?' => pattern.push_str("[^/]"),
            '[' => {
                let mut class = String::new();
                if chars.next_if_eq(&'!').is_some() {
                    class.push('^');
                }
                for member in chars.by_ref().take_while(|member| *member != ']') {
                    if matches!(member, '\\' | '[' | '&' | '~') {
                        class.push('\\');
                    }
                    class.push(member);
                }
                pattern.push_str(&format!("[{class}]"));
            }
            '\\' => pattern.push_str(&regex::escape(&chars.next().unwrap_or('\\').to_string())),
            literal => pattern.push_str(&regex::escape(&literal.to_string())),
        }
    }
    pattern.push_str(r"\z");
    regex::RegexBuilder::new(&pattern)
        .case_insensitive(true)
        .dot_matches_new_line(true)
        .build()
        .ok()
}
