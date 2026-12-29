use std::path::{Component, Path, PathBuf};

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

#[derive(Clone)]
pub(super) enum Candidate {
    Found(ListedFile, bool),
    Missing(PathBuf),
    Refused,
}

pub(super) struct JudgedFile {
    pub(super) canonical: PathBuf,
    pub(super) facts: crate::platform::named_file::Facts,
}

/// What a `.pem` or a `.key` is refused by.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ContentRule {
    /// Its ending, whatever it holds.
    Ending,
    /// Its content, which the caller has to judge with [`content_allows`]. Every
    /// other rule still refuses it.
    Content,
}

pub(super) struct RejectedPath {
    pub(super) reason: Refusal,
    pub(super) canonical: Option<PathBuf>,
}

/// Loaded path forms and secret rules. Every open rechecks the stored
/// spelling and file identity against this policy.
#[derive(Clone)]
pub(crate) struct Policy {
    home: Option<PathBuf>,
    roots: Vec<Root>,
    reached: Vec<PathBuf>,
    pub(super) flat: Option<PathBuf>,
    git_storage: Vec<PathBuf>,
    withheld: Vec<PathBuf>,
    protected: Vec<Vec<String>>,
    agent_dirs: Vec<(Vec<String>, &'static [&'static str])>,
    extra_secrets: Option<Vec<regex::Regex>>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum AreaRoot {
    Home,
    Temp,
    Listed,
}

#[derive(Clone, PartialEq, Eq)]
struct Root {
    identity: Option<crate::platform::named_file::FileIdentity>,
    kind: AreaRoot,
    lexical: PathBuf,
    canonical: Option<PathBuf>,
}

/// Two policies are equal when they say the same: a routine refresh that
/// builds an equal policy keeps what was judged under the previous one.
impl PartialEq for Policy {
    fn eq(&self, other: &Self) -> bool {
        let same_secrets = match (&self.extra_secrets, &other.extra_secrets) {
            (Some(left), Some(right)) => {
                left.len() == right.len()
                    && left
                        .iter()
                        .zip(right)
                        .all(|(left, right)| left.as_str() == right.as_str())
            }
            (None, None) => true,
            _ => false,
        };
        same_secrets
            && self.home == other.home
            && self.roots == other.roots
            && self.reached == other.reached
            && self.flat == other.flat
            && self.git_storage == other.git_storage
            && self.withheld == other.withheld
            && self.protected == other.protected
            && self.agent_dirs == other.agent_dirs
    }
}

impl Root {
    fn new(spelling: PathBuf, kind: AreaRoot) -> Self {
        let path = PathSpelling::new(&spelling);
        let canonical = path.canonical().ok().filter(|root| root.is_dir());
        Self {
            kind,
            identity: canonical
                .as_deref()
                .and_then(crate::platform::named_file::directory_identity),
            lexical: path.lexical,
            canonical,
        }
    }

    fn forms(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.lexical.as_path()).chain(self.canonical.as_deref())
    }
}

// Treat .git as the same marker only when the filesystem resolves
// both names to the same entry. A case-sensitive sibling stays distinct.
fn git_marker_case(path: PathBuf) -> PathBuf {
    use crate::platform::named_file::{directory_identity, inspect};
    for marker in path.ancestors() {
        let Some(name) = marker.file_name() else {
            continue;
        };
        if name == ".git" || !name.eq_ignore_ascii_case(".git") {
            continue;
        }
        let usual = marker.with_file_name(".git");
        let identity = |path: &Path| {
            directory_identity(path).or_else(|| inspect(path).ok().map(|facts| facts.identity))
        };
        if identity(marker).is_some_and(|id| Some(id) == identity(&usual)) {
            if marker == path {
                return usual;
            }
            if let Ok(suffix) = path.strip_prefix(marker) {
                return usual.join(suffix);
            }
        }
    }
    path
}

impl Policy {
    pub(super) fn with_roots(&self, roots: &[PathBuf]) -> Self {
        let mut policy = self.clone();
        policy.reached = roots.to_vec();
        policy
    }

    pub(super) fn add_git_storage(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        for path in paths {
            if !self.in_area(&path) {
                self.git_storage.push(path);
            }
        }
    }

    pub(super) fn withhold(&mut self, roots: Vec<PathBuf>) {
        self.withheld = roots;
    }

    /// Bind mounts and volume aliases can survive canonicalization.
    /// Rebase at the nearest directory with an established server name.
    pub(super) fn first_name(&self, path: &Path) -> PathBuf {
        let path = git_marker_case(crate::platform::named_file::volume_path(path));
        for ancestor in path.ancestors() {
            if self
                .roots
                .iter()
                .any(|root| root.canonical.as_deref() == Some(ancestor))
            {
                break;
            }
            let Some(identity) = crate::platform::named_file::directory_identity(ancestor) else {
                continue;
            };
            if let Some(root) = self
                .roots
                .iter()
                .find(|root| root.identity == Some(identity))
            {
                if let (Some(original), Ok(suffix)) = (&root.canonical, path.strip_prefix(ancestor))
                {
                    if crate::platform::named_file::directory_identity(original) != Some(identity) {
                        continue;
                    }
                    if suffix.as_os_str().is_empty() {
                        return original.clone();
                    }
                    return original.join(suffix);
                }
            }
        }
        path
    }

    pub(super) fn is_home(&self, path: &Path) -> bool {
        self.home.is_some()
            && self.roots.first().is_some_and(|root| {
                root.forms().any(|form| form == path)
                    || root.identity.is_some_and(|id| {
                        Some(id) == crate::platform::named_file::directory_identity(path)
                    })
            })
    }

    pub(super) fn private_folder(&self, path: &Path) -> bool {
        self.is_secret_kind(path, false)
    }

    pub(super) fn in_area(&self, path: &Path) -> bool {
        self.roots
            .iter()
            .filter_map(|root| root.canonical.as_ref())
            .any(|root| path.starts_with(root))
    }

    pub(super) fn file_in_area(&self, file: &ListedFile) -> bool {
        if !self.in_area(&file.canonical) {
            return false;
        }
        if file.spelling == file.canonical {
            return true;
        }
        // The server's own root may itself have a different spelling.
        let path = PathSpelling::new(&file.spelling);
        self.roots
            .iter()
            .flat_map(Root::forms)
            .any(|root| path.lexical.starts_with(root))
    }

    pub(super) fn expand_path(&self, path: &str) -> Option<PathBuf> {
        expand(path, self.home.as_deref())
    }

    pub(crate) fn for_server(config: &crate::config::NamedFilesConfig) -> Self {
        use crate::api::agent_settings::{claude_config_dir, codex_config_dir, pi_agent_dir};

        let temp_roots = std::iter::once(std::env::temp_dir());
        #[cfg(unix)]
        let temp_roots = temp_roots.chain(["/tmp", "/private/tmp", "/var/tmp"].map(PathBuf::from));
        // Lets a test place a folder outside the allowed area inside its own
        // temporary tree, with its home folder as the only allowed root.
        #[cfg(debug_assertions)]
        let temp_roots = temp_roots
            .filter(|_| std::env::var_os("HERDR_TEST_NAMED_FILES_NO_TEMP_ROOTS").is_none());
        let home = crate::worktree::home_dir();
        let agent_dirs = [
            (
                claude_config_dir(home.as_deref(), std::env::var_os("CLAUDE_CONFIG_DIR")),
                CLAUDE_FILES,
            ),
            (
                codex_config_dir(home.as_deref(), std::env::var_os("CODEX_HOME")),
                CODEX_FILES,
            ),
            (pi_agent_dir(), PI_FILES),
            (crate::integration::antigravity_cli_dir().ok(), AGY_FILES),
        ];
        let mut policy = Self::new(
            home,
            temp_roots,
            &config.extra_roots,
            &config.extra_secrets,
            [
                crate::config::config_dir(),
                crate::config::config_path(),
                crate::config::state_dir(),
                crate::session::data_dir(),
            ],
        );
        policy.agent_dirs = agent_dirs
            .into_iter()
            .filter_map(|(path, files)| Some((absolute(path?)?, files)))
            .flat_map(|(path, files)| {
                path_forms(path).map(move |path| (fold_components(&path), files))
            })
            .collect();
        policy
    }

    pub(super) fn new(
        home: Option<PathBuf>,
        temp_roots: impl IntoIterator<Item = PathBuf>,
        extra_roots: &[String],
        extra_secrets: &[String],
        protected: impl IntoIterator<Item = PathBuf>,
    ) -> Self {
        let home = home.filter(|path| path.is_absolute());
        let home_root = home.clone().map(|root| Root::new(root, AreaRoot::Home));
        let roots = home_root
            .into_iter()
            .chain(
                temp_roots
                    .into_iter()
                    .filter(|root| root.is_absolute())
                    .map(|root| Root::new(root, AreaRoot::Temp)),
            )
            .chain(
                extra_roots
                    .iter()
                    .filter_map(|root| expand(root, home.as_deref()))
                    .filter(|root| root.is_absolute())
                    .map(|root| Root::new(root, AreaRoot::Listed)),
            )
            .collect();
        let protected = protected
            .into_iter()
            .filter_map(absolute)
            .flat_map(path_forms)
            .map(|path| fold_components(&path))
            .collect();
        Self {
            home,
            roots,
            reached: Vec::new(),
            flat: None,
            git_storage: Vec::new(),
            withheld: Vec::new(),
            protected,
            agent_dirs: Vec::new(),
            extra_secrets: extra_secrets
                .iter()
                .map(|glob| compile_glob(glob))
                .collect(),
        }
    }

    #[cfg(test)]
    pub(super) fn resolve(&self, path: &str, folders: &Folders) -> Option<ListedFile> {
        match self
            .read_candidate(path, folders, false, |spelling, folders| {
                Ok::<_, std::convert::Infallible>(self.check_named(spelling, folders))
            })
            .ok()?
        {
            Candidate::Found(file, _) => Some(file),
            _ => None,
        }
    }

    pub(super) fn read_candidate<E>(
        &self,
        path: &str,
        folders: &Folders,
        include_folders: bool,
        mut probe: impl FnMut(&Path, bool) -> Result<Result<(ListedFile, bool), Refusal>, E>,
    ) -> Result<Candidate, E> {
        let Some(expanded) = self.expand_path(path) else {
            return Ok(Candidate::Refused);
        };
        let trailing = path.ends_with('/') || cfg!(windows) && path.ends_with('\\');
        if trailing && !include_folders {
            return Ok(Candidate::Refused);
        }
        if expanded.is_absolute() {
            return Ok(match probe(&expanded, include_folders)? {
                Ok((file, folder)) if !trailing || folder => Candidate::Found(file, folder),
                _ => Candidate::Refused,
            });
        }
        if !matches!(
            expanded.components().next(),
            Some(Component::Normal(_) | Component::CurDir | Component::ParentDir)
        ) {
            return Ok(Candidate::Refused);
        }
        let pane = folders
            .pane
            .as_ref()
            .filter(|pane| folders.foreground.as_ref() != Some(*pane));
        for root in folders.foreground.iter().chain(pane) {
            match probe(&root.join(&expanded), include_folders)? {
                Ok((file, folder)) if !trailing || folder => {
                    return Ok(Candidate::Found(file, folder))
                }
                Ok(_) | Err(Refusal::Refused) => return Ok(Candidate::Refused),
                Err(Refusal::Gone) => {}
            }
        }
        Ok(if trailing {
            Candidate::Refused
        } else {
            Candidate::Missing(expanded)
        })
    }

    pub(super) fn read_fallback<E>(
        &self,
        relative: &Path,
        folders: &Folders,
        roots: &[PathBuf],
        mut probe: impl FnMut(&Path) -> Result<Result<(ListedFile, bool), Refusal>, E>,
    ) -> Result<Candidate, E> {
        for root in roots {
            if folders.foreground.as_ref() == Some(root) || folders.pane.as_ref() == Some(root) {
                continue;
            }
            if let Ok((place, false)) = probe(&root.join(relative))? {
                if place.canonical.starts_with(root) {
                    return Ok(Candidate::Found(place, false));
                }
            }
        }
        Ok(Candidate::Refused)
    }

    /// Judge a path that a pane printed. This reads a `.pem` or a `.key`,
    /// once every rule about its path has let it pass.
    pub(super) fn check_named(
        &self,
        spelling: &Path,
        include_folders: bool,
    ) -> Result<(ListedFile, bool), Refusal> {
        let (file, folder) = self.check_candidate(spelling, include_folders)?;
        if !folder && judged_by_content(&file.spelling, &file.canonical) {
            let allowed = crate::platform::named_file::open_read(&file.canonical)
                .and_then(|opened| content_allows(&file.spelling, &file.canonical, &opened))
                .map_err(refusal_for_io)?;
            if !allowed {
                return Err(Refusal::Refused);
            }
        }
        Ok((file, folder))
    }

    /// Judge a path alone. A `.pem` or a `.key` that passes here still needs
    /// its content judged.
    fn check_candidate(
        &self,
        spelling: &Path,
        include_folders: bool,
    ) -> Result<(ListedFile, bool), Refusal> {
        if !include_folders {
            return self
                .check_file(spelling, ContentRule::Content)
                .map(|file| (file, false));
        }
        let path = PathSpelling::new(spelling);
        let file_allowed = self.allows_file_lexical(spelling, &path.lexical, ContentRule::Content);
        if !file_allowed && !self.allows_lexical(spelling, &path.lexical, false) {
            return Err(Refusal::Refused);
        }
        let canonical = path.canonical().map_err(refusal_for_io)?;
        let resolved = ListedFile {
            canonical,
            spelling: spelling.to_owned(),
        };
        let kind = resolved
            .canonical
            .symlink_metadata()
            .map_err(refusal_for_io)?;
        if kind.is_file()
            && file_allowed
            && self.allows_canonical_file(&resolved.canonical, ContentRule::Content)
        {
            return Ok((resolved, false));
        }
        if kind.is_dir()
            && self.may_name_folder(&resolved.canonical)
            && self.flat_path_allowed(&resolved.canonical, true)
            && self.allows_folder(&resolved.canonical, spelling)
        {
            return Ok((
                ListedFile {
                    spelling: spelling.components().collect(),
                    ..resolved
                },
                true,
            ));
        }
        Err(Refusal::Refused)
    }

    pub(super) fn area_root(&self, canonical: &Path) -> Option<&AreaRoot> {
        self.roots
            .iter()
            .find(|root| root.forms().any(|path| canonical == path))
            .map(|root| &root.kind)
    }

    fn may_name_folder(&self, canonical: &Path) -> bool {
        canonical.parent().is_some() && self.area_root(canonical).is_none()
    }

    pub(super) fn named_folder(&self, file: &ListedFile) -> Result<PathBuf, Refusal> {
        let (current, directory) = self.check_candidate(&file.spelling, true)?;
        if directory && current.canonical == file.canonical {
            Ok(current.canonical)
        } else {
            Err(Refusal::Refused)
        }
    }

    pub(crate) fn check_absolute(&self, spelling: &Path) -> Result<ListedFile, Refusal> {
        self.check_file(spelling, ContentRule::Ending)
    }

    fn check_file(&self, spelling: &Path, rule: ContentRule) -> Result<ListedFile, Refusal> {
        let resolved = self
            .resolve_absolute(spelling, rule)
            .map_err(|rejected| rejected.reason)?;
        // Reject a final link if it appeared after canonicalization.
        if !resolved
            .canonical
            .symlink_metadata()
            .map_err(refusal_for_io)?
            .is_file()
        {
            return Err(Refusal::Refused);
        }
        Ok(resolved)
    }

    pub(super) fn judge_open(&self, spelling: &Path) -> Result<JudgedFile, RejectedPath> {
        self.judge_file(spelling, ContentRule::Ending)
    }

    /// Judge a file that a pane named, by its path alone. The caller judges
    /// what a `.pem` or a `.key` holds before it hands over any of it.
    pub(super) fn judge_named_open(&self, spelling: &Path) -> Result<JudgedFile, RejectedPath> {
        self.judge_file(spelling, ContentRule::Content)
    }

    fn judge_file(&self, spelling: &Path, rule: ContentRule) -> Result<JudgedFile, RejectedPath> {
        let resolved = self.resolve_absolute(spelling, rule)?;
        match crate::platform::named_file::inspect(&resolved.canonical) {
            Ok(facts) => Ok(JudgedFile {
                canonical: resolved.canonical,
                facts,
            }),
            Err(error) => Err(RejectedPath {
                reason: refusal_for_io(error),
                canonical: Some(resolved.canonical),
            }),
        }
    }

    pub(super) fn judge_open_exact(&self, path: &Path) -> Result<JudgedFile, RejectedPath> {
        if !self.allows_spelling(path)
            || !self.indexed_paths()(path, true)
            || !self.flat_path_allowed(path, false)
        {
            return Err(RejectedPath {
                reason: Refusal::Refused,
                canonical: None,
            });
        }
        crate::platform::named_file::inspect(path)
            .map(|facts| JudgedFile {
                canonical: path.to_owned(),
                facts,
            })
            .map_err(|error| RejectedPath {
                reason: refusal_for_io(error),
                canonical: None,
            })
    }

    pub(super) fn judge_listing(&self, spelling: &Path) -> Result<Option<JudgedFile>, Refusal> {
        match self.judge_open(spelling) {
            Ok(judged) => Ok(Some(judged)),
            Err(rejected)
                if matches!(rejected.reason, Refusal::Gone)
                    && crate::platform::named_file::is_missing_without_links(spelling)
                    && self.flat_path_allowed(spelling, false) =>
            {
                Ok(None)
            }
            Err(_) => Err(Refusal::Refused),
        }
    }

    /// Resolve a missing spelling already checked by `judge_listing`.
    pub(super) fn canonical_missing_file(&self, spelling: &Path) -> Option<PathBuf> {
        let canonical = canonical_missing_path(spelling)?;
        (self.allows_canonical(&canonical)
            && self.flat_path_allowed(&canonical, false)
            && crate::platform::named_file::is_missing_without_links(&canonical))
        .then_some(canonical)
    }

    pub(super) fn display_path(&self, canonical: &Path) -> String {
        let home = self
            .home
            .as_ref()
            .and_then(|_| self.roots.first())
            .and_then(|root| root.canonical.as_ref());
        match home.and_then(|home| canonical.strip_prefix(home).ok()) {
            Some(relative) => Path::new("~").join(relative).to_string_lossy().into_owned(),
            None => canonical.to_string_lossy().into_owned(),
        }
    }

    pub(super) fn display_spelling(&self, spelling: &Path) -> String {
        let path = PathSpelling::new(spelling).lexical;
        match self
            .home
            .as_ref()
            .and_then(|_| self.roots.first())
            .and_then(|root| root.forms().find_map(|home| path.strip_prefix(home).ok()))
        {
            Some(relative) => Path::new("~").join(relative).to_string_lossy().into_owned(),
            None => path.to_string_lossy().into_owned(),
        }
    }

    pub(super) fn allows_spelling(&self, spelling: &Path) -> bool {
        let path = PathSpelling::new(spelling);
        self.allows_lexical(spelling, &path.lexical, true)
    }

    pub(super) fn allows_folder(&self, canonical: &Path, spelling: &Path) -> bool {
        self.allows_lexical(spelling, &PathSpelling::new(spelling).lexical, false)
            && self.indexed_paths()(canonical, false)
    }

    /// Check an issued alias against the current policy and its expected
    /// target before the caller opens the canonical path without links.
    pub(super) fn allows_file_alias(&self, file: &ListedFile) -> bool {
        file.spelling == file.canonical
            || self
                .resolve_absolute(&file.spelling, ContentRule::Ending)
                .is_ok_and(|current| current.canonical == file.canonical)
    }

    // A bare repository is storage for Git only. No client path, even
    // the parent of a bare repository named .git, gains area membership.
    pub(super) fn judge_git_place(&self, spelling: &Path) -> Result<PathBuf, Refusal> {
        let normalized = self.git_spelling(spelling)?;
        let spelling = normalized.as_path();
        if !self.git_storage.is_empty() {
            let path = PathSpelling::new(spelling);
            for storage in &self.git_storage {
                let Ok(relative) = path.lexical.strip_prefix(storage) else {
                    continue;
                };
                if !(relative.as_os_str().is_empty()
                    || relative.starts_with("worktrees")
                    || relative == Path::new("objects")
                    || relative == Path::new("objects/info/alternates"))
                    || self.is_secret_kind(spelling, true)
                    || self.is_secret_kind(&path.lexical, true)
                    || git_marker_case(path.canonical().map_err(refusal_for_io)?) != path.lexical
                {
                    return Err(Refusal::Refused);
                }
                return Ok(path.lexical);
            }
        }
        self.judge_normalized(spelling)
    }

    fn git_spelling(&self, path: &Path) -> Result<PathBuf, Refusal> {
        if self.is_secret_kind(path, true) {
            return Err(Refusal::Refused);
        }
        let canonical = path.canonicalize().map_err(refusal_for_io)?;
        let original = self.first_name(&canonical);
        if original != canonical
            || (!self.holds_lexical(path, &PathSpelling::new(path).lexical)
                && self.first_name(path) == original)
        {
            return Ok(original);
        }
        Ok(path.to_owned())
    }

    pub(super) fn judge_place(&self, spelling: &Path) -> Result<PathBuf, Refusal> {
        self.judge_normalized(&self.git_spelling(spelling)?)
    }

    fn judge_normalized(&self, spelling: &Path) -> Result<PathBuf, Refusal> {
        let place = self
            .resolve_absolute(spelling, ContentRule::Ending)
            .map_err(|rejected| rejected.reason)?;
        if self.flat_only(&place.canonical) {
            return Err(Refusal::Refused);
        }
        Ok(git_marker_case(place.canonical))
    }

    fn allows_lexical(&self, spelling: &Path, lexical: &Path, file: bool) -> bool {
        self.holds_lexical(spelling, lexical)
            && !self.is_secret_shape(spelling, file, ContentRule::Ending, |_| false)
    }

    fn allows_file_lexical(&self, spelling: &Path, lexical: &Path, rule: ContentRule) -> bool {
        self.holds_lexical(spelling, lexical)
            && !self.is_secret_shape(spelling, true, rule, |_| false)
    }

    /// Whether a spelling lies in the allowed area.
    fn holds_lexical(&self, spelling: &Path, lexical: &Path) -> bool {
        spelling.is_absolute()
            && lexical.is_absolute()
            && self
                .roots
                .iter()
                .flat_map(Root::forms)
                .chain(self.reached.iter().map(PathBuf::as_path))
                .chain(self.flat.as_deref())
                .any(|root| ascii_prefix(lexical, root))
            && self.not_withheld(lexical)
    }

    fn resolve_absolute(
        &self,
        spelling: &Path,
        rule: ContentRule,
    ) -> Result<ListedFile, RejectedPath> {
        let path = PathSpelling::new(spelling);
        if !self.allows_file_lexical(spelling, &path.lexical, rule) {
            return Err(RejectedPath {
                reason: Refusal::Refused,
                canonical: None,
            });
        }
        let canonical = path.canonical().map_err(|error| RejectedPath {
            reason: refusal_for_io(error),
            canonical: None,
        })?;
        if !self.allows_canonical_file(&canonical, rule) {
            return Err(RejectedPath {
                reason: Refusal::Refused,
                canonical: Some(canonical),
            });
        }
        Ok(ListedFile {
            canonical,
            spelling: spelling.to_owned(),
        })
    }

    pub(super) fn allows_canonical(&self, canonical: &Path) -> bool {
        self.holds_canonical(canonical) && !self.is_secret_kind(canonical, true)
    }

    /// An index can retain an old spelling after a case-only rename.
    /// Resolve just the ambiguous store directory, once for adjacent paths.
    pub(super) fn indexed_paths(&self) -> impl FnMut(&Path, bool) -> bool + '_ {
        let mut last: Option<(PathBuf, bool)> = None;
        move |path, file| {
            self.holds_canonical(path)
                && !self.is_secret_shape(path, file, ContentRule::Ending, |folder| {
                    if let Some((_, value)) = last.as_ref().filter(|(name, _)| name == folder) {
                        return *value;
                    }
                    let protected = match folder.canonicalize() {
                        Ok(resolved) => library_name(&resolved),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            library_name(folder)
                        }
                        Err(_) => true,
                    };
                    last = Some((folder.to_owned(), protected));
                    protected
                })
        }
    }

    fn allows_canonical_file(&self, canonical: &Path, rule: ContentRule) -> bool {
        self.holds_canonical(canonical)
            && !self.is_secret_file(canonical, rule)
            && self.flat_path_allowed(canonical, false)
    }

    // Only a checkout or a configured root can authorize Git storage.
    // A live flat folder ends at each nested repository. Recheck markers
    // on individual names and ids, even when the file predates the repo.
    pub(super) fn flat_only(&self, path: &Path) -> bool {
        self.flat
            .as_ref()
            .is_some_and(|folder| path.starts_with(folder))
            && !self.in_area(path)
            && !self.reached.iter().any(|root| path.starts_with(root))
    }

    fn flat_path_allowed(&self, path: &Path, folder: bool) -> bool {
        !self.flat_only(path)
            || (if folder { Some(path) } else { path.parent() })
                .is_some_and(super::changes::outside_repositories)
    }

    fn not_withheld(&self, path: &Path) -> bool {
        if self.withheld.is_empty() || self.in_area(path) {
            return true;
        }
        self.withheld
            .iter()
            .filter(|root| path.starts_with(root))
            .all(|blocked| {
                self.reached.iter().any(|root| {
                    root != blocked && root.starts_with(blocked) && path.starts_with(root)
                })
            })
    }

    fn holds_canonical(&self, canonical: &Path) -> bool {
        (self.in_area(canonical)
            || self
                .reached
                .iter()
                .chain(&self.flat)
                .any(|root| canonical.starts_with(root)))
            && self.not_withheld(canonical)
    }

    /// Whether the secret rules refuse an archive entry, by its path inside
    /// the archive: its folders joined by `/`. Nothing is looked up on disk.
    /// Shapes anchored at the home folder are tried at the archive's top, and
    /// a refused folder refuses what it holds.
    pub(super) fn refuses_entry(&self, path: &str, dir: bool) -> bool {
        let top = self.home.as_deref().unwrap_or(Path::new("/"));
        let entry = top.join(path);
        self.is_secret_kind(&entry, !dir)
            || entry
                .ancestors()
                .skip(1)
                .take_while(|folder| *folder != top)
                .any(|folder| self.is_secret_kind(folder, false))
    }

    #[cfg(test)]
    fn is_secret(&self, path: &Path) -> bool {
        self.is_secret_kind(path, true)
    }

    pub(super) fn is_secret_kind(&self, path: &Path, file: bool) -> bool {
        self.is_secret_shape(path, file, ContentRule::Ending, library_name)
    }

    fn is_secret_file(&self, path: &Path, rule: ContentRule) -> bool {
        self.is_secret_shape(path, true, rule, library_name)
    }

    fn is_secret_shape(
        &self,
        path: &Path,
        file: bool,
        rule: ContentRule,
        mut is_library: impl FnMut(&Path) -> bool,
    ) -> bool {
        let Some(globs) = &self.extra_secrets else {
            return true;
        };
        let components = fold_components(path);
        let shapes: Vec<_> = components
            .iter()
            .map(|part| without_backups(part))
            .collect();
        let Some((&name, parents)) = shapes.split_last() else {
            return false;
        };
        self.protected.iter().any(|protected| {
            components.starts_with(protected)
                || shapes
                    .iter()
                    .take(protected.len())
                    .copied()
                    .eq(protected.iter().map(String::as_str))
        }) || file
            && (self.agent_dirs.iter().any(|(dir, names)| {
                (components.get(..parents.len()) == Some(dir) || parents == dir)
                    && names.contains(&name)
            }) || AGENT_PROJECT_FILES
                .iter()
                .any(|(dir, files)| parents.ends_with(dir) && files.contains(&name))
                || parents.contains(&".git") && matches!(name, "config" | "config.worktree"))
            || shapes.iter().enumerate().any(|(index, part)| {
                let file_name = file && index == parents.len();
                // The name as it is, not what a backup was made of.
                let by_content = file_name
                    && rule == ContentRule::Content
                    && components
                        .last()
                        .is_some_and(|name| content_test(name).is_some());
                secret_component(part, file_name, by_content)
            })
            || SECRET_TREES
                .iter()
                .any(|tree| shapes.windows(tree.len()).any(|parts| parts == *tree))
            || browser_store(if file { parents } else { &shapes })
            || shapes.iter().enumerate().any(|(index, part)| {
                if *part != "library" || !private_library_store(&shapes[index..]) {
                    return false;
                }
                // Preserve the home store rule for every spelling. Elsewhere
                // use disk case after resolution. A source tree such as
                // src/Library/Sharing still counts as a copied store.
                path.ancestors()
                    .nth(shapes.len() - index - 1)
                    .is_some_and(|library| {
                        library.parent().is_some_and(|parent| {
                            matches!(self.area_root(parent), Some(AreaRoot::Home))
                        }) || is_library(library)
                    })
            })
            || if file || globs.is_empty() {
                extra_secret(path, globs)
            } else {
                let plain: PathBuf = path.components().collect();
                extra_secret(&plain, globs) || extra_secret(&plain.join(""), globs)
            }
    }
}

/// The largest `.pem` whose content is judged. A larger one stays refused.
const MAX_PEM_BYTES: u64 = 1024 * 1024;
const CERTIFICATE_LABELS: &[&[u8]] = &[b"CERTIFICATE", b"TRUSTED CERTIFICATE", b"X509 CRL"];

/// Whether only its content can let this file pass. Either name of a link counts.
fn judged_by_content(spelling: &Path, canonical: &Path) -> bool {
    content_tests(spelling, canonical).next().is_some()
}

/// Whether what the file holds lets it pass, for each of its two names that
/// asks. A file that neither name asks about passes unread. A file that was read
/// has its cursor at its start.
pub(super) fn content_allows(
    spelling: &Path,
    canonical: &Path,
    file: &std::fs::File,
) -> std::io::Result<bool> {
    for test in content_tests(spelling, canonical) {
        let passes = match test {
            ContentTest::Certificates => holds_only_certificates(file)?,
            ContentTest::KeynoteDeck => super::open::is_keynote_deck(file)?,
        };
        if !passes {
            return Ok(false);
        }
    }
    Ok(true)
}

/// What a file has to hold where its ending alone is a secret's.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ContentTest {
    Certificates,
    /// Keynote's files end in `.key` too.
    KeynoteDeck,
}

/// The tests of a file's two names, each once.
fn content_tests(spelling: &Path, canonical: &Path) -> impl Iterator<Item = ContentTest> {
    let test = |path| content_test(fold_components(path).last()?);
    let (spelled, resolved) = (test(spelling), test(canonical));
    spelled
        .into_iter()
        .chain(resolved.filter(|_| resolved != spelled))
}

/// `name` in lowercase.
fn content_test(name: &str) -> Option<ContentTest> {
    if name.ends_with(".pem") {
        Some(ContentTest::Certificates)
    } else if name.ends_with(".key") {
        Some(ContentTest::KeynoteDeck)
    } else {
        None
    }
}

/// Whether the file is text, and every block in it a certificate or a list of
/// revoked ones. A block says nothing about the bytes beside it, so those have
/// to be text too. Reads the whole file, up to [`MAX_PEM_BYTES`], without
/// moving its cursor.
fn holds_only_certificates(file: &std::fs::File) -> std::io::Result<bool> {
    use crate::platform::named_file;

    let size = named_file::descriptor_facts(file)?.size;
    if size > MAX_PEM_BYTES {
        return Ok(false);
    }
    let mut text = vec![0; size as usize];
    if !text.is_empty() {
        named_file::read_exact_at(file, &mut text, 0)?;
    }
    if !super::open::is_text(&text) {
        return Ok(false);
    }
    let mut blocks = crate::file_info::pem::blocks(&text).peekable();
    Ok(blocks.peek().is_some()
        && blocks.all(|block| block.is_ok_and(|block| CERTIFICATE_LABELS.contains(&block.label))))
}

fn absolute(path: PathBuf) -> Option<PathBuf> {
    if path.is_absolute() {
        Some(path)
    } else {
        std::env::current_dir().ok().map(|cwd| cwd.join(path))
    }
}

// Keep lexical normalization separate from filesystem resolution. A
// symlink followed by ".." can name a different path in the two forms.
struct PathSpelling<'a> {
    original: &'a Path,
    lexical: PathBuf,
}

impl<'a> PathSpelling<'a> {
    fn new(original: &'a Path) -> Self {
        let mut lexical = PathBuf::new();
        for part in original.components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir => {
                    lexical.pop();
                }
                _ => lexical.push(part.as_os_str()),
            }
        }
        Self { original, lexical }
    }

    fn canonical(&self) -> std::io::Result<PathBuf> {
        self.original
            .canonicalize()
            .map(|path| crate::platform::named_file::volume_path(&path))
    }
}

fn ascii_prefix(path: &Path, root: &Path) -> bool {
    let mut parts = path.components();
    root.components().all(|prefix| {
        parts
            .next()
            .is_some_and(|part| part.as_os_str().eq_ignore_ascii_case(prefix.as_os_str()))
    })
}

fn path_forms(path: PathBuf) -> impl Iterator<Item = PathBuf> {
    let canonical = PathSpelling::new(&path)
        .canonical()
        .ok()
        .or_else(|| canonical_missing_path(&path));
    std::iter::once(path).chain(canonical)
}

// A protected directory can be absent at startup. Protect its spelling
// under a resolvable parent too, for example when the home has an OS alias.
// Only plain missing components can be appended to that parent's real path.
fn canonical_missing_path(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut parent = path;
    loop {
        missing.push(parent.file_name()?);
        parent = parent.parent()?;
        if let Ok(mut canonical) = PathSpelling::new(parent).canonical() {
            canonical.extend(missing.into_iter().rev());
            return Some(canonical);
        }
    }
}

fn fold_components(path: &Path) -> Vec<String> {
    path.components()
        .map(|part| part.as_os_str().to_string_lossy().to_lowercase())
        .collect()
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
    "authorized_keys",
    ".claude.json",
    ".mcp.json",
    ".zsh_sessions",
    ".bash_sessions",
    ".fish_sessions",
];

const SECRET_FILE_NAMES: &[&str] = &[".htpasswd", ".dockercfg", "kubeconfig", ".envrc"];

const SECRET_TREES: &[&[&str]] = &[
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
    &["library", "httpstorages"],
    &["library", "application support", "1password"],
    &["library", "application support", "bitwarden"],
    &["appdata", "local", "google", "chrome"],
    &["appdata", "local", "microsoft", "edge"],
    &["appdata", "roaming", "mozilla", "firefox"],
    &["appdata", "roaming", "thunderbird"],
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
    "p8",
    "pk8",
    "pkcs8",
    "pkcs12",
    "jceks",
    "ovpn",
];

const CLAUDE_FILES: &[&str] = &[
    ".claude.json",
    ".credentials.json",
    "credentials.json",
    "settings.json",
    "settings.local.json",
    "managed-settings.json",
    "managed-mcp.json",
    ".mcp.json",
    "mcp.json",
];
const CODEX_FILES: &[&str] = &[
    "auth.json",
    "config.toml",
    "config.local.toml",
    "mcp.json",
    "mcp_servers.json",
    "models.json",
    "providers.json",
];
const PI_FILES: &[&str] = &[
    "auth.json",
    "settings.json",
    "settings.local.json",
    "models.json",
    "providers.json",
    "mcp.json",
    "mcp-config.json",
];
const AGY_FILES: &[&str] = &[
    "oauth_creds.json",
    "google_accounts.json",
    "auth.json",
    "settings.json",
    "settings.local.json",
    "mcp_config.json",
    "mcp.json",
    "models.json",
    "providers.json",
];

const AGENT_PROJECT_FILES: &[(&[&str], &[&str])] = &[
    (&[".claude"], CLAUDE_FILES),
    (&[".codex"], CODEX_FILES),
    (&[".pi"], PI_FILES),
    (&[".pi", "agent"], PI_FILES),
    (&[".gemini"], AGY_FILES),
    (&[".gemini", "config"], AGY_FILES),
    (&[".gemini", "antigravity"], AGY_FILES),
    (&[".gemini", "antigravity-cli"], AGY_FILES),
    (&[".agent"], AGY_FILES),
    (&[".agents"], AGY_FILES),
];

fn browser_store(parents: &[&str]) -> bool {
    parents
        .windows(2)
        .any(|pair| pair[0] == "library" && browser_variant(pair[1], "safari"))
        || parents.windows(3).any(|parts| match parts {
            ["library", "application support", product] => {
                [
                    "chromium",
                    "firefox",
                    "microsoft edge",
                    "microsoftedge",
                    "brave browser",
                    "bravebrowser",
                    "vivaldi",
                    "thunderbird",
                    "arc",
                    "opera",
                ]
                .iter()
                .any(|base| browser_variant(product, base))
                    || product.starts_with("com.operasoftware.opera")
                    || matches!(
                        *product,
                        "bravesoftware" | "opera software" | "operagx" | "the browser company"
                    )
            }
            _ => false,
        })
        || parents.windows(4).any(|parts| match parts {
            ["library", "application support", "google", product] => {
                browser_variant(product, "chrome")
            }
            ["library", "application support", "mozilla", product] => {
                browser_variant(product, "firefox")
            }
            _ => false,
        })
}

fn browser_variant(name: &str, product: &str) -> bool {
    name.strip_prefix(product).is_some_and(|suffix| {
        suffix.is_empty()
            || suffix.starts_with([' ', '-', '.'])
            || matches!(
                suffix,
                "stable"
                    | "beta"
                    | "dev"
                    | "developer"
                    | "canary"
                    | "nightly"
                    | "snapshot"
                    | "preview"
                    | "technologypreview"
                    | "fortesting"
                    | "gx"
            )
    })
}

fn library_name(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "Library")
}

fn private_library_store(path: &[&str]) -> bool {
    match path {
        ["library", "containers" | "group containers" | "accounts" | "calendars" | "identityservices"
        | "sharing", ..] => true,
        ["library", "application support", "microsoft", "teams", ..] => true,
        ["library", "application support", app, ..] => matches!(
            *app,
            "addressbook"
                | "com.apple.tcc"
                | "slack"
                | "discord"
                | "zoom.us"
                | "signal"
                | "telegram desktop"
                | "com.openai.chat"
                | "chatgpt"
                | "claude"
                | "com.openai.codex"
                | "codex"
        ),
        _ => false,
    }
}

fn without_backups(mut part: &str) -> &str {
    loop {
        if let Some(base) = part.strip_suffix('~') {
            part = base;
        } else if let Some((base, suffix)) = part.rsplit_once('.') {
            if !base.is_empty()
                && (["bak", "old", "orig", "backup", "save", "tmp", "swp"]
                    .iter()
                    .any(|backup| suffix.eq_ignore_ascii_case(backup))
                    || !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()))
            {
                part = base;
            } else {
                return part;
            }
        } else {
            return part;
        }
    }
}

fn secret_component(part: &str, is_file_name: bool, by_content: bool) -> bool {
    let base = part.trim_start_matches('.');
    let (stem, extension) = part.rsplit_once('.').unwrap_or((part, ""));
    let token_extension = base.rsplit_once('.').map_or("", |(_, extension)| extension);
    let name = base.split('.').next().unwrap_or_default();
    if SECRET_COMPONENTS.contains(&part)
        || matches!(name, "credential" | "credentials" | "secret" | "secrets")
        || part == ".env"
        || part.starts_with(".env.")
            && !matches!(extension, "example" | "sample" | "template" | "dist")
        || SECRET_EXTENSIONS.contains(&extension) && !by_content
    {
        return true;
    }
    is_file_name
        && (SECRET_FILE_NAMES.contains(&part)
            || (!part.ends_with(".pub")
                && ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"]
                    .iter()
                    .any(|key| part.starts_with(key)))
            || matches!(extension, "env" | "tfvars" | "kubeconfig")
            || extension == "json" && stem.ends_with(".tfvars")
            || matches!(name, "token" | "tokens")
                && matches!(
                    token_extension,
                    "" | "json"
                        | "yaml"
                        | "yml"
                        | "toml"
                        | "ini"
                        | "txt"
                        | "env"
                        | "cfg"
                        | "conf"
                        | "xml"
                        | "csv"
                        | "db"
                        | "sqlite"
                ))
}

fn extra_secret(path: &Path, globs: &[regex::Regex]) -> bool {
    if globs.is_empty() {
        return false;
    }
    let matches = |text: &str| globs.iter().any(|glob| glob.is_match(text));
    let matches_path = |candidate: &Path| {
        let full_path = candidate.to_string_lossy();
        #[cfg(windows)]
        let full_path = full_path.replace('\\', "/");
        matches(&full_path)
    };
    if matches_path(path) || path.iter().any(|part| matches(&part.to_string_lossy())) {
        return true;
    }
    path.file_name().is_some_and(|name| {
        let name = name.to_string_lossy();
        let stripped = without_backups(&name);
        stripped.len() != name.len()
            && (matches(stripped) || matches_path(&path.with_file_name(stripped)))
    })
}

// Glob stars and question marks stop at a separator; a double star spans
// directories. Character classes follow shell glob syntax.
pub(crate) fn compile_glob(glob: &str) -> Option<regex::Regex> {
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
                loop {
                    let member = chars.next()?;
                    if member == ']' {
                        break;
                    }
                    if matches!(member, '\\' | '[' | '&' | '~') {
                        class.push('\\');
                    }
                    class.push(member);
                }
                pattern.push_str(&format!("[{class}]"));
            }
            '\\' => pattern.push_str(&regex::escape(&chars.next()?.to_string())),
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
