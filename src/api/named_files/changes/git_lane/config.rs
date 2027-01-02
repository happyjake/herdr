//! Ask the same Git and use the same gitdir as the data commands. Includes
//! can depend on the current branch or on files outside the repository.
use super::*;
use crate::api::named_files::changes::repository;
use sha2::{Digest, Sha256};

#[derive(Debug, PartialEq, Eq)]
pub(in crate::api::named_files::changes) struct ExternalConfig {
    pub(in crate::api::named_files::changes) bare: bool,
    pub(in crate::api::named_files::changes) worktree: Option<PathBuf>,
    pub(in crate::api::named_files::changes) includes: bool,
    filters: HashSet<String>,
}

#[derive(PartialEq, Eq)]
struct Key {
    root: PathBuf,
    git_dir: PathBuf,
    common: PathBuf,
    contents: [u8; 32],
}

impl Key {
    fn read(root: &Path, git_dir: &Path, common: &Path) -> io::Result<Self> {
        let mut contents = Sha256::new();
        // Coarse filesystem timestamps are insufficient for an in-place edit.
        for file in [common.join("config"), git_dir.join("config.worktree")] {
            match file.symlink_metadata() {
                Ok(_) => {
                    let bytes = repository::read_metadata(&file)
                        .map_err(repository::DiscoveryError::metadata_error)?;
                    contents.update((bytes.len() as u64).to_le_bytes());
                    contents.update(bytes);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    contents.update(u64::MAX.to_le_bytes())
                }
                Err(error) => return Err(error),
            }
        }
        Ok(Self {
            root: root.into(),
            git_dir: git_dir.into(),
            common: common.into(),
            contents: contents.finalize().into(),
        })
    }
}

type Cache = VecDeque<(Key, Arc<ExternalConfig>)>;
static CACHE: Mutex<Cache> = Mutex::new(VecDeque::new());

pub(in crate::api::named_files::changes) fn external_config(
    root: &Path,
    git_dir: &Path,
    common: &Path,
) -> io::Result<Arc<ExternalConfig>> {
    let key = Key::read(root, git_dir, common)?;
    if let Some((_, value)) = CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        // Without includes or a core.worktree path, Git's answer is
        // identical across worktrees with the same two config inputs.
        .find(|(k, value)| {
            k == &key
                || (value.worktree.is_none()
                    && k.common == key.common
                    && k.contents == key.contents)
        })
    {
        return Ok(value.clone());
    }
    let deadline = Instant::now() + JOB_LIMIT;
    let check = || {
        if Instant::now() < deadline {
            Ok(())
        } else {
            Err(io::ErrorKind::TimedOut.into())
        }
    };
    let ask = |options| ask_config(config_command(&key), options, &check);
    let fields = ask(&["--list"])?;
    let mut includes = false;
    let mut bare_value = None;
    let mut has_worktree = false;
    let mut filters = HashSet::new();
    for field in fields.split(|&byte| byte == 0) {
        let mut parts = field.splitn(2, |&byte| byte == b'\n');
        let name = std::str::from_utf8(parts.next().unwrap_or_default())
            .map_err(|_| io::ErrorKind::InvalidData)?;
        includes |= name.starts_with("include.") || name.starts_with("includeif.");
        if name == "core.bare" {
            bare_value = Some(parts.next().unwrap_or_default());
        }
        has_worktree |= name == "core.worktree";
        record_filter(name, &mut filters)?;
    }
    // Git writes literal true/false for a normal checkout. Unusual
    // boolean spellings still need Git's conversion.
    let bare = match bare_value {
        None | Some(b"false") => false,
        Some(b"true") => true,
        Some(_) => match ask(&["--type=bool", "--get", "core.bare"])?.as_slice() {
            b"true" => true,
            b"false" => false,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        },
    };
    let worktree = if has_worktree {
        let path = ask(&["--path", "--get", "core.worktree"])?;
        Some(repository::disk_path(&path).map_err(|_| io::ErrorKind::InvalidData)?)
    } else {
        None
    };
    if key != Key::read(root, git_dir, common)? {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let config = Arc::new(ExternalConfig {
        bare,
        worktree,
        includes,
        filters,
    });
    if !includes {
        let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.len() == CHECKOUTS {
            cache.pop_front();
        }
        cache.push_back((key, config.clone()));
    }
    Ok(config)
}

type FilterCache = VecDeque<(Key, Arc<HashSet<String>>)>;
static LOCAL_FILTERS: Mutex<FilterCache> = Mutex::new(VecDeque::new());

pub(super) fn local_filters(
    root: &Path,
    git_dir: &Path,
    common: &Path,
    check: &dyn Fn() -> io::Result<()>,
) -> io::Result<Arc<HashSet<String>>> {
    let key = Key::read(root, git_dir, common)?;
    if let Some((_, filters)) = LOCAL_FILTERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(cached, _)| cached == &key)
    {
        return Ok(filters.clone());
    }

    let fields = ask_config(config_command(&key), &["--name-only", "--list"], check)?;
    let mut filters = HashSet::new();
    let mut includes = false;
    let mut has_config_includes = false;
    for field in fields.split(|&byte| byte == 0) {
        let name = std::str::from_utf8(field).map_err(|_| io::ErrorKind::InvalidData)?;
        includes |= name.starts_with("include.") || name.starts_with("includeif.");
        has_config_includes |= name.starts_with("includeif.hasconfig:");
        record_filter(name, &mut filters)?;
    }
    if has_config_includes {
        // Git can activate a repository include using a setting from user config.
        // Ask for names and scopes so only repository drivers are collected.
        let mut command = config_command(&key);
        use_user_config(&mut command);
        let scoped = ask_config(command, &["--show-scope", "--name-only", "--list"], check)?;
        let mut fields = scoped.split(|&byte| byte == 0);
        while let Some(scope) = fields.next() {
            let field = fields.next().ok_or(io::ErrorKind::InvalidData)?;
            if matches!(scope, b"local" | b"worktree") {
                let name = std::str::from_utf8(field).map_err(|_| io::ErrorKind::InvalidData)?;
                record_filter(name, &mut filters)?;
            }
        }
    }

    if key != Key::read(root, git_dir, common)? {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let filters = Arc::new(filters);
    if !includes {
        let mut cache = LOCAL_FILTERS.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.len() == CHECKOUTS {
            cache.pop_front();
        }
        cache.push_back((key, filters.clone()));
    }
    Ok(filters)
}

fn config_command(key: &Key) -> std::process::Command {
    let mut command = git_command();
    command
        .arg("-C")
        .arg(&key.root)
        .arg("--git-dir")
        .arg(&key.git_dir)
        .arg("--work-tree")
        .arg(&key.root)
        .args(["config", "--includes", "--null"])
        .env("GIT_COMMON_DIR", &key.common)
        .env("GIT_OBJECT_DIRECTORY", key.common.join("objects"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

fn ask_config(
    mut command: std::process::Command,
    options: &[&str],
    check: &dyn Fn() -> io::Result<()>,
) -> io::Result<Vec<u8>> {
    command.args(options);
    check()?;
    let mut output = run_child(command, Command::Layout, check, |_, pipe| {
        let mut data = Vec::new();
        pipe.take(256 * 1024 + 1).read_to_end(&mut data)?;
        if data.len() > 256 * 1024 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((data, false))
    })?
    .ok_or(io::ErrorKind::InvalidData)?;
    if output.pop() != Some(0) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(output)
}

fn record_filter(name: &str, filters: &mut HashSet<String>) -> io::Result<()> {
    if let Some((driver, _)) = name
        .strip_prefix("filter.")
        .and_then(|s| s.rsplit_once('.'))
    {
        if driver.is_empty() || driver.contains(['=', '\r', '\n']) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        filters.insert(driver.to_owned());
        if filters.len() > 256 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    Ok(())
}

pub(super) fn pin_filters(command: &mut std::process::Command, filters: &HashSet<String>) {
    for driver in filters {
        for setting in ["clean=", "smudge=", "process=", "required=false"] {
            command.arg("-c").arg(format!("filter.{driver}.{setting}"));
        }
    }
}

impl ExternalConfig {
    pub(super) fn pin(&self, command: &mut std::process::Command) {
        pin_filters(command, &self.filters);
        command.args([
            "-c",
            "submodule.recurse=false",
            "-c",
            "status.submoduleSummary=false",
            "-c",
            "log.showSignature=false",
            "-c",
            "credential.helper=",
            "-c",
            "protocol.allow=never",
        ]);
    }
}
