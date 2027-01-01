use super::*;
use crate::api::named_files::archive_fixtures as fixtures;
use crate::api::named_files::policy_cache::REFRESH_INTERVAL;

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let path = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("nf-{:016x}", u64::from_ne_bytes(random)));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn plant(root: &Path, name: &str) -> PathBuf {
    let path = root.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"fixture").unwrap();
    path
}

#[cfg(unix)]
#[test]
fn pane_authority_uses_directory_identity_for_area_aliases() {
    let temp = TestDir::new();
    let home = temp.path().join("home");
    let alias = temp.path().join("alternate");
    std::fs::create_dir(&home).unwrap();
    std::os::unix::fs::symlink(&home, &alias).unwrap();
    let rules = Policy::new(Some(home.clone()), [], &[], &[], []);
    assert!(rules.is_home(&alias));
    let checkout = home.join("project");
    std::fs::create_dir(&checkout).unwrap();
    assert_eq!(
        rules.judge_place(&alias.join("project")).ok(),
        Some(checkout)
    );
}

#[test]
fn named_file_open_policy_fails_closed_with_an_invalid_secret_glob() {
    let temp = TestDir::new();
    let path = plant(temp.path(), "report.md");
    let config = ["[abc".to_owned()];
    let policy = Policy::new(Some(temp.path().to_owned()), [], &[], &config, []);
    assert!(matches!(
        policy.judge_open(&path),
        Err(RejectedPath {
            reason: Refusal::Refused,
            ..
        })
    ));
}

#[test]
fn named_files_secret_shapes_follow_the_file_through_symlinks() {
    let temp = TestDir::new();
    let home = temp.path().join("home");
    std::fs::create_dir_all(home.join("project")).unwrap();
    let policy = Policy::new(Some(home.clone()), [], &[], &[], []);
    let folders = Folders {
        foreground: None,
        pane: Some(home.clone()),
    };
    let refused = [
        ".ssh/id_ed25519",
        ".ssh/config",
        ".gnupg/pubring.kbx",
        ".aws/credentials",
        ".kube/config",
        ".docker/config.json",
        ".config/gcloud/application_default_credentials.json",
        ".config/gh/hosts.yml",
        ".netrc",
        ".npmrc",
        ".pypirc",
        ".git-credentials",
        ".zsh_history",
        "Library/Keychains/login.keychain-db",
        "Library/Cookies/Cookies.binarycookies",
        "Library/Application Support/Google/Chrome/Default/Login Data",
        "Library/Application Support/Firefox/Profiles/x.default/logins.json",
        "Library/Messages/chat.db",
        "Library/Mail/V10/MailData/Envelope Index",
        ".claude/.credentials.json",
        ".codex/auth.json",
        ".config/herdr/config.toml",
        "project/.env",
        "project/.env.local",
        "project/.env.production",
        "project/certs/server.key",
        "project/certs/AuthKey_7X2.p8",
        "project/certs/platform.pk8",
        "project/certs/.pem",
        "project/deploy/prod.pem",
        "project/app.p12",
        "project/release.keystore",
        "project/secrets.yaml",
        "project/credentials.json",
        "project/id_rsa",
        "project/.git/config",
        "project/.SsH/shadow.txt",
        "project/backup.KDBX",
        "project/SECRETS.JSON",
        "project/.eNv.LOCAL",
        ".azure/azureProfile.json",
        ".config/op/config",
        ".config/containers/auth.json",
        ".local/share/keyrings/login.keyring",
        ".config/herdr-dev/sessions/work/state.json",
        ".local/state/herdr/session.json",
        ".config/BraveSoftware/Brave-Browser/Default/History",
        ".mozilla/firefox/profiles.ini",
        ".thunderbird/profile/abook.sqlite",
        ".gemini/oauth_creds.json",
        ".pi/agent/auth.json",
        ".bash_history",
        ".config/fish/fish_history",
        ".cargo/credentials.toml",
        ".bundle/config",
        ".jfrog/jfrog-cli.conf.v6",
        "project/tokens.json",
        "project/.token",
        "project/.tokens",
        "Library/SafariTechnologyPreview/History.db",
        "Library/Application Support/Google/ChromeCanary/Default/History",
        "Library/Application Support/ChromiumDev/Default/History",
        "Library/Application Support/FirefoxNightly/Profiles/test/prefs.js",
        "Library/Application Support/MicrosoftEdgeBeta/Default/Preferences",
        "Library/Application Support/BraveBrowserNightly/Default/Preferences",
        "Library/Application Support/VivaldiSnapshot/Default/Preferences",
        "Library/Application Support/ThunderbirdBeta/Profiles/test/prefs.js",
        "Library/Application Support/ArcCanary/Default/Preferences",
        "Library/Application Support/OperaDeveloper/Preferences",
        "Library/Application Support/Codex/conversations.db",
        "project/private.PFX",
        "project/store.jks",
        "Library/Application Support/Google/Chrome Beta/Default/Preferences",
        "Library/Application Support/Google/Chrome Canary/Default/History",
        "Library/Application Support/Chromium Dev/Default/Preferences",
        "Library/Application Support/Firefox Nightly/Profiles/test/prefs.js",
        "Library/Application Support/Microsoft Edge Dev/Default/Preferences",
        "Library/Application Support/BraveSoftware/Brave-Browser-Nightly/Default/Preferences",
        "Library/Application Support/Vivaldi Snapshot/Default/Preferences",
        "Library/Safari Technology Preview/History.db",
        "Library/Application Support/Thunderbird Beta/Profiles/test/prefs.js",
        "Library/Application Support/Arc Beta/User Data/Default/Preferences",
        "Library/Application Support/com.operasoftware.OperaGX/Preferences",
        ".zsh_sessions/session.history",
        ".bash_sessions/session.history",
        ".npmrc.bak.old",
        "project/.env.local.orig",
        "project/credentials.json.backup.32",
        "project/credentials.json.save",
        "project/certs/private.pem.tmp.swp~",
        "project/.git/modules/vendor/config",
        "project/.git/worktrees/other/config.worktree.old",
        "project/.git.bak/modules/vendor/config",
        "project/secrets/internal.ts",
        "project/.envrc",
        "project/deploy/prod.env.bak",
        "project/deploy/site.tfvars",
        "project/deploy/site.tfvars.json.tmp",
        "project/.htpasswd",
        "project/.dockercfg",
        "project/deploy/kubeconfig",
        "project/deploy/test.kubeconfig",
        "project/id_rsa_deploy",
        "project/id_dsa.archive",
        "project/id_ecdsa_build",
        "project/id_ed25519-build",
        "project/Library/Containers/example/docs.md",
        "volume/nested/copy/Library/Application Support/Signal/store.db",
        "Library/Containers/com.example.app/Data/Preferences.plist",
        "Library/Group Containers/group.example.app/Settings.plist",
        "Library/Accounts/Accounts.sqlite",
        "Library/Calendars/events.ics",
        "Library/IdentityServices/settings.plist",
        "Library/Sharing/shared.plist",
        "Library/Application Support/AddressBook/contacts.db",
        "Library/Application Support/com.apple.TCC/TCC.db",
        "Library/Application Support/Slack/Local Storage/cache.db",
        "Library/Application Support/discord/Session Storage/cache.db",
        "Library/Application Support/zoom.us/data.db",
        "Library/Application Support/Microsoft/Teams/data.db",
        "Library/Application Support/Signal/config.json",
        "Library/Application Support/Telegram Desktop/data.db",
        "Library/Application Support/com.openai.chat/conversations.db",
        "Library/Application Support/Claude/conversations.db",
        "Library/Application Support/com.openai.codex/store.db",
        "project/.claude/settings.local.json",
        "project/.mcp.json",
        "project/.codex/config.toml",
        "project/.pi/settings.json",
        "project/.gemini/settings.json",
    ];
    for (index, name) in refused.into_iter().enumerate() {
        let path = plant(&home, name);
        assert!(policy.resolve(name, &folders).is_none(), "{name}");
        #[cfg(unix)]
        {
            let alias = format!("project/link-{index}.txt");
            std::os::unix::fs::symlink(&path, home.join(&alias)).unwrap();
            assert!(
                policy.resolve(&alias, &folders).is_none(),
                "{alias} -> {name}"
            );
        }
        #[cfg(not(unix))]
        let _ = (index, path);
    }

    let allowed = [
        "project/README.md",
        "project/src/sync.ts",
        "project/.env.example",
        "project/.env.sample",
        "project/docs/keys.md",
        "project/src/token-count.ts",
        "project/src/auth/login.ts",
        "project/public/key-visual.png",
        ".claude/plans/plan.md",
        "Downloads/report.pdf",
        "project/.github/workflows/ci.yml",
        "project/package.json",
        "project/Cargo.lock",
        "project/notes/secret-santa.md",
        "project/.env.template",
        "project/.env.dist",
        "project/.ENV.DEVELOPMENT.EXAMPLE",
        "project/src/credentials-helper.ts",
        "project/src/secret-scan.ts",
        "project/cookies.md",
        "project/docs/mail/guide.md",
        "project/Library/Application Support/Example/default.txt",
        "project/docs/ssh-guide.md",
        "project/public/id_ed25519.pub",
        "project/public/id_rsa_deploy.pub.bak",
        "project/src/token.ts",
        "project/src/token.rs",
        "project/dev.env/README.md",
        "project/kubeconfig/examples/basic.yaml",
        "project/kube.kubeconfig/notes.txt",
        "project/id_rsa_tools/README.md",
        "project/release.tfvars/test.ts",
        "project/release.tfvars.json/test.ts",
        "project/examples/.htpasswd/notes.md",
        "project/examples/.dockercfg/notes.md",
        "project/examples/.envrc/notes.md",
        "project/src/tokens.css",
        "project/tokens/theme.css",
        "project/identity/main.rs",
        "project/conf/config",
        "project/deploy/prod.env.example",
        "project/deploy/prod.env.sample",
        "project/deploy/prod.env.template",
        "project/deploy/prod.env.dist",
        "Library/Logs/example/readme.md",
        "Library/LaunchAgents/example.plist",
        "project/.claude/skills/local/SKILL.md",
        "project/.pi/docs/reference.md",
    ];
    for name in allowed {
        let path = plant(&home, name);
        assert_eq!(
            policy.resolve(name, &folders).unwrap().canonical,
            path.canonicalize().unwrap(),
            "{name}"
        );
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("README.md", home.join("project/.env.backup")).unwrap();
        assert!(policy.resolve("project/.env.backup", &folders).is_none());
        std::os::unix::fs::symlink("README.md", home.join("project/readme-link.md")).unwrap();
        let listed = policy.resolve("project/readme-link.md", &folders).unwrap();
        assert_eq!(listed.spelling, home.join("project/readme-link.md"));
        assert_eq!(
            listed.canonical,
            home.join("project/README.md").canonicalize().unwrap()
        );
    }
}

#[cfg(unix)]
#[test]
fn named_files_requires_lexical_and_canonical_area_membership() {
    let temp = TestDir::new();
    let base = temp.path();
    let home = base.join("home");
    let report = plant(&home, "project/report.md");
    let outside = plant(base, "outside/report.md");
    let shortcut = base.join("shortcut");
    std::os::unix::fs::symlink(&home, &shortcut).unwrap();
    std::os::unix::fs::symlink(&outside, home.join("escape.md")).unwrap();
    let policy = Policy::new(Some(home.clone()), [], &[], &[], []);
    for path in [
        shortcut.join("project/report.md"),
        home.join("../missing.md"),
        base.join("outside/missing.md"),
        home.join("escape.md"),
    ] {
        assert!(
            matches!(policy.check_absolute(&path), Err(Refusal::Refused)),
            "{path:?}"
        );
    }
    assert!(matches!(
        policy.check_absolute(&home.join("missing.md")),
        Err(Refusal::Gone)
    ));
    assert_eq!(
        policy
            .check_absolute(&home.join("project/../project/./report.md"))
            .unwrap()
            .canonical,
        report.canonicalize().unwrap()
    );
    assert!(matches!(
        policy.check_absolute(&base.join("outside/missing/../../home/project/report.md")),
        Err(Refusal::Gone)
    ));

    let policy = Policy::new(Some(shortcut.clone()), [], &[], &[], []);
    for path in [shortcut.join("project/report.md"), report] {
        assert!(policy.check_absolute(&path).is_ok(), "{path:?}");
    }
}

#[cfg(unix)]
#[test]
fn named_files_judges_and_stores_the_original_spelling() {
    let temp = TestDir::new();
    let home = temp.path();
    let sibling = plant(home, "report.md");
    let target = plant(home, "alt/report.md");
    std::fs::create_dir(home.join("alt/dir")).unwrap();
    std::os::unix::fs::symlink(home.join("alt/dir"), home.join("link")).unwrap();
    let policy = Policy::new(Some(home.to_path_buf()), [], &[], &[], []);
    let spelling = home.join("link/../report.md");
    let file = policy.check_absolute(&spelling).unwrap();
    assert_eq!(file.spelling.as_os_str(), spelling.as_os_str());
    assert_eq!(file.canonical, target);
    assert_ne!(file.canonical, sibling);
    assert!(matches!(
        policy.check_absolute(&home.join("missing/../report.md")),
        Err(Refusal::Gone)
    ));
    assert!(matches!(
        policy.check_absolute(&home.join("../missing/never.md")),
        Err(Refusal::Refused)
    ));
    assert_eq!(
        policy
            .judge_open(&spelling)
            .unwrap_or_else(|_| panic!("the original spelling should open"))
            .canonical,
        target
    );
}

#[cfg(unix)]
fn linked_root(base: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let left = plant(base, "left/share/report.md")
        .parent()
        .unwrap()
        .to_owned();
    let right = plant(base, "right/share/report.md")
        .parent()
        .unwrap()
        .to_owned();
    std::fs::create_dir(base.join("right/deep")).unwrap();
    std::os::unix::fs::symlink(base.join("right/deep"), base.join("left/link")).unwrap();
    (base.join("left/link/../share"), left, right)
}

#[cfg(unix)]
#[test]
fn named_files_extra_root_follows_the_original_spelling() {
    let temp = TestDir::new();
    let (root, left, right) = linked_root(temp.path());
    let policy = Policy::new(None, [], &[root.to_string_lossy().into_owned()], &[], []);
    assert!(policy.check_absolute(&right.join("report.md")).is_ok());
    assert!(policy.check_absolute(&root.join("report.md")).is_ok());
    assert!(matches!(
        policy.check_absolute(&left.join("report.md")),
        Err(Refusal::Refused)
    ));
}

#[cfg(unix)]
#[test]
fn named_files_protected_root_follows_the_original_spelling() {
    let temp = TestDir::new();
    let (root, left, right) = linked_root(temp.path());
    let policy = Policy::new(Some(temp.path().to_owned()), [], &[], &[], [root]);
    assert!(matches!(
        policy.check_absolute(&right.join("report.md")),
        Err(Refusal::Refused)
    ));
    assert!(policy.check_absolute(&left.join("report.md")).is_ok());
}

#[test]
fn named_files_secret_globs_match_the_backup_stripped_name_and_path() {
    let temp = TestDir::new();
    let home = temp.path();
    let backup = plant(home, "project/custom.json.bak");
    let tree = plant(home, "vault/archive.json.old.2");
    let safe = plant(home, "project/custom-example.json.bak");
    let globs = [
        "custom.json".into(),
        // A backslash in a glob is an escape, so Windows paths use `/` there.
        format!("{}/vault/archive.json", home.display()).replace('\\', "/"),
    ];
    let policy = Policy::new(Some(home.to_path_buf()), [], &[], &globs, []);
    assert!(matches!(
        policy.check_absolute(&backup),
        Err(Refusal::Refused)
    ));
    assert!(matches!(
        policy.check_absolute(&tree),
        Err(Refusal::Refused)
    ));
    assert!(policy.check_absolute(&safe).is_ok());
}

#[test]
fn named_files_strips_backup_suffixes_only_from_the_filename_for_globs() {
    let temp = TestDir::new();
    let home = temp.path();
    let backup = plant(home, "release.2026/report.md.bak");
    let regular = plant(home, "release.2026/report.md");
    let unrelated = plant(home, "docs.2026/report.md.bak");
    let globs = [
        "**/release.2026/report.md".into(),
        "**/docs/report.md".into(),
    ];
    let policy = Policy::new(Some(home.to_path_buf()), [], &[], &globs, []);
    assert!(matches!(
        policy.check_absolute(&regular),
        Err(Refusal::Refused)
    ));
    assert!(matches!(
        policy.check_absolute(&backup),
        Err(Refusal::Refused)
    ));
    assert!(policy.check_absolute(&unrelated).is_ok());
}

#[test]
fn named_files_lexical_prefix_is_ascii_case_insensitive_and_component_scoped() {
    let temp = TestDir::new();
    let root = plant(temp.path(), "left/share/report.md")
        .parent()
        .unwrap()
        .to_owned();
    let policy = Policy::new(None, [root.clone()], &[], &[], []);
    let missing = temp.path().join("LEFT/share/missing.md");
    // NotFound from canonicalization proves that this spelling cleared
    // preflight on either a case-sensitive or insensitive volume.
    assert!(matches!(
        policy.check_absolute(&missing),
        Err(Refusal::Gone)
    ));
    assert!(matches!(
        policy.check_absolute(&temp.path().join("LEFT/share2/missing.md")),
        Err(Refusal::Refused)
    ));
}

#[test]
fn named_files_protected_paths_ignore_case_but_match_components() {
    let temp = TestDir::new();
    let home = temp.path();
    let actual = plant(home, "SERVER-DATA/settings.toml");
    let neighbor = plant(home, "server-data-sample/settings.toml");
    let private_config = plant(home, "CONFIG/CUSTOM.TOML");
    let policy = Policy::new(
        Some(home.to_path_buf()),
        [],
        &[],
        &[],
        [
            home.join("server-data"),
            home.join("config/custom.toml"),
            home.join("No-Existing-Directory"),
        ],
    );
    assert!(policy.is_secret(&actual));
    assert!(policy.is_secret(&private_config));
    assert!(matches!(
        policy.check_absolute(&home.join("no-existing-directory/missing.toml")),
        Err(Refusal::Refused)
    ));
    assert!(matches!(
        policy.check_absolute(&actual),
        Err(Refusal::Refused)
    ));
    assert!(matches!(
        policy.check_absolute(&private_config),
        Err(Refusal::Refused)
    ));
    assert!(policy.check_absolute(&neighbor).is_ok());
}

#[test]
fn named_files_resolves_foreground_then_pane_folder() {
    let temp = TestDir::new();
    let home = temp.path().to_path_buf();
    let fg = plant(&home, "foreground/report.md");
    let pane = plant(&home, "pane/report.md");
    let fallback = plant(&home, "pane/other.md");
    let policy = Policy::new(Some(home.clone()), [], &[], &[], []);
    let folders = Folders {
        foreground: Some(home.join("foreground")),
        pane: Some(home.join("pane")),
    };
    for (candidate, expected) in [
        ("report.md", &fg),
        ("./report.md", &fg),
        ("other.md", &fallback),
        ("~/pane/report.md", &pane),
        (pane.to_str().unwrap(), &pane),
    ] {
        let listed = policy.resolve(candidate, &folders).unwrap();
        assert_eq!(
            listed.canonical,
            expected.canonicalize().unwrap(),
            "{candidate}"
        );
    }
}

#[test]
fn named_files_checks_area_file_type_and_configured_shapes() {
    let temp = TestDir::new();
    let base = temp.path();
    let home = base.join("home");
    let scratch = plant(base, "scratch/shot.png");
    let tmp_log = plant(base, "tmp/out.log");
    let extra = plant(base, "outside/report.md");
    let outside = plant(base, "outside-neighbor/report.md");
    let blocked = plant(base, "outside/deep/vault/report.md");
    let database = plant(base, "home/project/DATA.SQLITE");
    let protected = plant(base, "home/server-data/settings.toml");
    let template = plant(base, "home/project/.env.local.example");
    let extras = vec![
        base.join("outside").display().to_string(),
        "~/project".to_owned(),
        "relative".to_owned(),
    ];
    let secrets = vec!["**/vault/**".to_owned(), "*.sqlite".to_owned()];
    let temp_roots = [base.join("tmp"), base.join("scratch")];
    let defaults = Policy::new(Some(home.clone()), temp_roots.clone(), &[], &[], []);
    assert!(defaults.check_absolute(&extra).is_err());
    let policy = Policy::new(
        Some(home.clone()),
        temp_roots,
        &extras,
        &secrets,
        [home.join("server-data")],
    );
    for path in [&scratch, &tmp_log, &extra, &template] {
        assert!(policy.check_absolute(path).is_ok(), "{path:?}");
    }
    for path in [
        &blocked,
        &database,
        &protected,
        &outside,
        base,
        &base.join("missing.md"),
    ] {
        assert!(policy.check_absolute(path).is_err(), "{path:?}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::net::UnixListener;
        let folders = Folders {
            foreground: None,
            pane: Some(home.clone()),
        };
        std::os::unix::fs::symlink(&outside, home.join("outside.md")).unwrap();
        std::os::unix::fs::symlink(&scratch, home.join("scratch.md")).unwrap();
        let fifo_path = home.join("pipe");
        let fifo = std::ffi::CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        // The fixture's temp directory can exceed the socket address length.
        let socket_path = base.join("s");
        let _socket = UnixListener::bind(&socket_path).unwrap();
        assert!(policy.check_absolute(Path::new("/etc/passwd")).is_err());
        let device_area = Policy::new(None, [PathBuf::from("/dev")], &[], &[], []);
        assert!(device_area.check_absolute(Path::new("/dev/null")).is_err());
        assert!(policy.check_absolute(&fifo_path).is_err());
        let socket_area = Policy::new(Some(base.to_path_buf()), [], &[], &[], []);
        assert!(socket_area.check_absolute(&socket_path).is_err());
        assert!(policy.resolve("outside.md", &folders).is_none());
        assert!(policy.resolve("scratch.md", &folders).is_some());
        std::os::unix::fs::symlink(base.join("outside"), home.join("extra")).unwrap();
        let policy = Policy::new(Some(home.clone()), [], &["~/extra".into()], &[], []);
        assert!(policy.check_absolute(&extra).is_ok());
    }
}

#[tokio::test]
async fn named_files_policy_cache_reuses_one_build_and_never_waits_for_a_pending_build() {
    use crate::{
        api::{
            named_files::{PaneFiles, ReadContext, SharedNamedFiles},
            schema::ReadFormat,
        },
        config::NamedFilesConfig,
        pane::PaneRuntime,
    };
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let temp = TestDir::new();
    let home = temp.path().to_owned();
    plant(&home, "report.md");
    plant(&home, "docs/guide.md");
    let rows = format!("report.md\n\n{:>60}\n  de.md", "docs/gui");
    let (pane, _input) = PaneRuntime::test_with_channel(60, 24);
    let table = Arc::new(PaneFiles::default());
    let context = || ReadContext {
        full_text: rows.clone(),
        revision: 0,
        reach: crate::api::named_files::PaneReach::new(
            Some(pane.process_probe()),
            Some(temp.path().into()),
            Vec::new(),
        ),
        table: Arc::downgrade(&table),
    };
    let config = NamedFilesConfig::default();
    let shared = SharedNamedFiles::new(config.clone());
    let (building, builds) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    shared
        .policy_worker
        .start_with(&shared.listing, Duration::from_secs(30), move |_| {
            building.send(()).unwrap();
            let _ = proceed.recv_timeout(Duration::from_secs(5));
            Policy::new(Some(home.clone()), [], &[], &[], [])
        });

    builds.recv_timeout(Duration::from_secs(5)).unwrap();
    let (answer, observed) = mpsc::channel();
    let reader = shared.clone();
    let pending = context();
    std::thread::spawn(move || {
        let listing = reader.current();
        answer
            .send((
                listing.policy.get().is_none(),
                listing
                    .list(
                        &pending.full_text,
                        ReadFormat::Text,
                        Some(60),
                        &pending,
                        None,
                        false,
                    )
                    .0,
            ))
            .unwrap();
    });
    let (pending_snapshot, pending_marks) = observed.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(pending_snapshot);
    assert!(pending_marks.is_empty());
    release.send(()).unwrap();
    shared.wait_for_reloaded_policy();
    let current = shared.current();
    let first = current.policy.get().unwrap();
    assert!(Arc::ptr_eq(&first, &current.policy.get().unwrap()));
    assert!(builds.try_recv().is_err());
    let (marks, _) = current.list(&rows, ReadFormat::Text, Some(60), &context(), None, false);
    assert_eq!(marks.len(), 2, "{marks:?}");
    assert_eq!(marks[0].parts.len(), 1);
    assert_eq!(marks[0].parts[0].text, "report.md");
    assert_eq!(marks[1].parts.len(), 2);
    assert_eq!(marks[1].parts[0].text, "docs/gui");
    assert_eq!(marks[1].parts[1].text, "de.md");
    {
        let answers = first.answers.lock().unwrap();
        for path in ["report.md", "docs/guide.md"] {
            assert!(answers.by_key.iter().any(|(key, answer)| {
                key.path.as_ref() == path && matches!(answer, super::Candidate::Found(_, _))
            }));
        }
    }

    shared.apply_reloaded_config(&config);
    assert!(Arc::ptr_eq(&current, &shared.current()));

    let changed = NamedFilesConfig {
        extra_secrets: vec!["other.txt".into()],
        ..config
    };
    shared.apply_reloaded_config(&changed);
    builds.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(shared.current().policy.get().is_none());
    release.send(()).unwrap();
    shared.wait_for_reloaded_policy();
    assert!(!Arc::ptr_eq(
        &first,
        &shared.current().policy.get().unwrap()
    ));
}

#[test]
fn named_files_policy_cache_refreshes_a_root_created_after_startup() {
    use crate::{api::named_files::SharedNamedFiles, config::NamedFilesConfig};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let temp = TestDir::new();
    let root = temp.path().join("new-root");
    let config = NamedFilesConfig {
        extra_roots: vec![root.to_string_lossy().into_owned()],
        ..NamedFilesConfig::default()
    };
    let shared = SharedNamedFiles::new(config);
    shared
        .policy_worker
        .start_with(&shared.listing, Duration::from_millis(50), |config| {
            Policy::new(None, [], &config.extra_roots, &[], [])
        });
    shared.wait_for_reloaded_policy();
    let listing = shared.current();
    let before = listing.policy.get().unwrap();
    let file = plant(&root, "report.md");
    assert!(before.policy.check_absolute(&file).is_err());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let policy = listing.policy.get().unwrap();
        if policy.policy.check_absolute(&file).is_ok() {
            assert!(!Arc::ptr_eq(&before, &policy));
            break;
        }
        assert!(Instant::now() < deadline, "new root was never refreshed");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn named_files_policy_cache_stays_available_across_slow_refreshes() {
    use crate::{api::named_files::SharedNamedFiles, config::NamedFilesConfig};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let shared = SharedNamedFiles::new(NamedFilesConfig::default());
    shared
        .policy_worker
        .start_with(&shared.listing, REFRESH_INTERVAL, |_| {
            std::thread::sleep(REFRESH_INTERVAL * 2);
            Policy::new(None, [], &[], &[], [])
        });
    shared.wait_for_reloaded_policy();
    let listing = shared.current();
    let mut current = listing.policy.get().expect("initial snapshot");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut replacements = 0;
    while replacements < 3 {
        let published = listing.policy.get().expect("refresh hid the last snapshot");
        if !Arc::ptr_eq(&current, &published) {
            replacements += 1;
            current = published;
        }
        assert!(
            Instant::now() < deadline,
            "worker did not refresh three times"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn named_files_policy_cache_serves_last_snapshot_during_a_stalled_refresh() {
    use crate::{api::named_files::SharedNamedFiles, config::NamedFilesConfig};
    use std::cell::Cell;
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    let temp = TestDir::new();
    let home = temp.path().to_owned();
    let file = plant(&home, "report.md");
    let shared = SharedNamedFiles::new(NamedFilesConfig::default());
    let (rebuilding, started) = mpsc::channel();
    let (release, proceed) = mpsc::channel::<()>();
    let built = Cell::new(false);
    shared
        .policy_worker
        .start_with(&shared.listing, REFRESH_INTERVAL, move |_| {
            if built.replace(true) {
                let _ = rebuilding.send(());
                // Leave this rebuild blocked for the lifetime of the test.
                let _ = proceed.recv();
            }
            Policy::new(Some(home.clone()), [], &[], &[], [])
        });
    shared.wait_for_reloaded_policy();
    let listing = shared.current();
    let initial = listing.policy.get().expect("initial snapshot");
    started.recv_timeout(Duration::from_secs(5)).unwrap();

    let deadline = Instant::now() + REFRESH_INTERVAL * 3;
    loop {
        let published = listing
            .policy
            .get()
            .expect("stalled refresh hid the policy");
        assert!(Arc::ptr_eq(&initial, &published));
        assert!(published.policy.check_absolute(&file).is_ok());
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // Dropping the worker before releasing the gate lets its thread exit.
    drop(shared);
    drop(release);
}

#[test]
fn archive_entries_are_judged_by_their_path_alone() {
    let home = Some(PathBuf::from("/home/owner"));
    let globs = ["**/a/plans".to_owned(), "*.sqlite".to_owned()];
    let policy = Policy::new(home, [], &[], &globs, []);
    for (path, dir, refused) in [
        ("app/.env", false, true),
        ("app/.env/readme.txt", false, true),
        ("app/env", false, false),
        ("cert.pem", false, true),
        ("talk.key", false, true),
        ("push.p8", false, true),
        ("Library/Containers", true, true),
        ("Library/Containers/a/b.txt", false, true),
        ("app/Library/Containers/a/b.txt", false, true),
        ("data/app.sqlite", false, true),
        ("a/plans", true, true),
        // The pattern stops at the folder, and the folder's lock does not.
        ("a/plans/next/one.txt", false, true),
        ("a/plan/next/one.txt", false, false),
    ] {
        assert_eq!(policy.refuses_entry(path, dir), refused, "{path}");
    }
    let homeless = Policy::new(None, [], &[], &[], []);
    assert!(homeless.refuses_entry(".ssh/config", false));
    assert!(!homeless.refuses_entry("ssh/config", false));
    let broken = Policy::new(None, [], &[], &["[abc".to_owned()], []);
    assert!(broken.refuses_entry("ssh/config", false));
}

#[test]
fn a_pem_is_judged_by_its_content_only_where_a_pane_named_it() {
    const CERTIFICATE: &str = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
    let temp = TestDir::new();
    let home = temp.path();
    let policy = Policy::new(Some(home.to_owned()), [], &[], &[], []);
    let certificate = plant(home, "certs/chain.pem");
    std::fs::write(&certificate, CERTIFICATE).unwrap();
    let key = plant(home, "certs/server.pem");
    std::fs::write(&key, CERTIFICATE.replace("CERTIFICATE", "PRIVATE KEY")).unwrap();

    for folders in [false, true] {
        assert!(policy.check_named(&certificate, folders).is_ok());
        assert!(policy.check_named(&key, folders).is_err());
    }
    // By its path alone an open lets both pass, and says that it did.
    for path in [&certificate, &key] {
        assert!(policy.judge_named_open(path).is_ok());
        assert!(judged_by_content(path, path));
    }
    assert!(!judged_by_content(
        &home.join("a.pem/b.crt"),
        Path::new("/a.pem.bak")
    ));

    // Whatever lists or reads without that judgment refuses every one.
    assert!(policy.check_absolute(&certificate).is_err());
    assert!(policy.judge_open(&certificate).is_err());
    assert!(policy.judge_open_exact(&certificate).is_err());
    assert!(policy.judge_listing(&certificate).is_err());
    assert!(!policy.allows_spelling(&certificate));
    assert!(!policy.allows_canonical(&certificate));
    // Joining `..` to a canonical Windows path resolves it at once, so the
    // second name there is one in another case.
    let alias = if cfg!(windows) {
        "CERTS/chain.pem"
    } else {
        "certs/../certs/chain.pem"
    };
    let file = ListedFile {
        canonical: certificate.clone(),
        spelling: home.join(alias),
    };
    assert_ne!(file.spelling, file.canonical);
    assert!(!policy.allows_file_alias(&file));
}

#[test]
fn a_file_is_read_once_for_each_test_its_two_names_ask_for() {
    let tests = |spelling: &str, canonical: &str| {
        content_tests(Path::new(spelling), Path::new(canonical)).count()
    };
    assert_eq!(tests("/a/chain.pem", "/a/chain.pem"), 1);
    assert_eq!(tests("/a/talk.key", "/b/other.KEY"), 1);
    assert_eq!(tests("/a/chain.pem", "/a/talk.key"), 2);
    assert_eq!(tests("/a/link", "/a/chain.pem"), 1);
    assert_eq!(tests("/a/notes.txt", "/a/notes.txt"), 0);
}

#[test]
fn a_key_is_let_through_only_as_the_keynote_deck_a_pane_named() {
    let temp = TestDir::new();
    let home = temp.path();
    let policy = Policy::new(Some(home.to_owned()), [], &[], &[], []);
    let write = |name: &str, content: &[u8]| {
        let path = plant(home, name);
        std::fs::write(&path, content).unwrap();
        path
    };
    let deck = fixtures::zip(&[b"Data/photo.jpg", b"Index/Document.iwa"], 0);
    let talk = write("talks/Talk.KEY", &deck);
    for folders in [false, true] {
        assert!(policy.check_named(&talk, folders).is_ok());
    }
    assert!(policy.judge_named_open(&talk).is_ok());

    let key = b"-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n";
    let other_zip = fixtures::zip(&[b"server.key"], 0);
    for (name, content) in [
        ("talks/server.key", &key[..]),
        ("talks/der.key", b"\x30\x82\x04\xa4\x02\x01\x00"),
        ("talks/empty.key", b""),
        ("talks/other.key", &other_zip),
        ("talks/cut.key", &deck[..deck.len() - 30]),
        // A backup, and names that are secret whatever their ending.
        ("talks/talk.key.bak", &deck),
        ("talks/secrets.key", &deck),
        ("talks/id_rsa.key", &deck),
        (".ssh/talk.key", &deck),
        // A `.pem` holds certificates, and no other secret ending is asked.
        ("talks/talk.pem", &deck),
        ("talks/talk.p8", &deck),
        ("talks/talk.p12", &deck),
    ] {
        let path = write(name, content);
        for folders in [false, true] {
            assert!(policy.check_named(&path, folders).is_err(), "{name}");
        }
    }

    // Each name of a link asks for what its own ending does.
    #[cfg(unix)]
    for (link, target, allowed) in [
        ("talks/latest.key", "Talk.KEY", true),
        ("talks/latest.zip", "Talk.KEY", true),
        ("talks/latest.pem", "Talk.KEY", false),
        ("talks/notes.txt", "server.key", false),
    ] {
        let link = home.join(link);
        std::os::unix::fs::symlink(target, &link).unwrap();
        assert_eq!(
            policy.check_named(&link, false).is_ok(),
            allowed,
            "{link:?}"
        );
    }

    // Whatever lists or reads without that judgment refuses a deck too.
    assert!(policy.check_absolute(&talk).is_err());
    assert!(policy.judge_open(&talk).is_err());
    assert!(policy.judge_listing(&talk).is_err());
    assert!(!policy.allows_canonical(&talk));
}

#[tokio::test]
async fn a_pem_not_reached_in_time_is_left_out_until_a_later_listing() {
    use crate::api::{
        named_files::{Clock, Listing, PaneFiles, ReadContext},
        schema::ReadFormat,
    };
    use std::cell::Cell;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    thread_local! {
        static NOW: Cell<Instant> = Cell::new(Instant::now());
    }
    // Each look at the clock finds 25 ms gone. Reading the pane's folders
    // takes one step, and so does each file: nine fit into 250 ms.
    fn ticking() -> Instant {
        NOW.set(NOW.get() + Duration::from_millis(25));
        NOW.get()
    }

    let certificate = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
    let temp = TestDir::new();
    let names: Vec<_> = (0..12).map(|index| format!("c{index:02}.pem")).collect();
    for (index, name) in names.iter().enumerate() {
        let key = certificate.replace("CERTIFICATE", "PRIVATE KEY");
        let text = [certificate, &key][..=index % 2].concat();
        std::fs::write(plant(temp.path(), name), text).unwrap();
    }
    let rows = names.join("\n\n");
    let (pane, _input) = crate::pane::PaneRuntime::test_with_channel(60, 24);
    let table = Arc::new(PaneFiles::default());
    let context = ReadContext {
        full_text: rows.clone(),
        revision: 0,
        reach: crate::api::named_files::PaneReach::new(
            Some(pane.process_probe()),
            Some(temp.path().into()),
            Vec::new(),
        ),
        table: Arc::downgrade(&table),
    };
    let listing = Listing {
        clock: Clock(ticking),
        ..Listing::default()
    };
    listing
        .policy
        .publish(Policy::new(Some(temp.path().to_owned()), [], &[], &[], []));
    let list = || {
        let (marks, _) = listing.list(&rows, ReadFormat::Text, Some(60), &context, None, false);
        let names = marks.iter().map(|mark| mark.parts[0].text.clone());
        names.collect::<Vec<_>>()
    };
    // The newest rows come first: c11 to c03 were reached, c02 to c00 were not.
    assert_eq!(list(), ["c04.pem", "c06.pem", "c08.pem", "c10.pem"]);
    assert_eq!(
        list(),
        ["c00.pem", "c02.pem", "c04.pem", "c06.pem", "c08.pem", "c10.pem"]
    );
}

#[test]
fn scoped_library_uses_disk_case_beyond_the_home_store() {
    let dir = TestDir::new();
    let home = dir.path();
    let policy = Policy::new(Some(home.to_owned()), [], &[], &[], []);
    for path in [
        "library/accounts/login.rb",
        "library/calendars/month.js",
        "library/containers/list.php",
    ] {
        let file = plant(home.join("app").as_path(), path);
        assert!(policy.check_absolute(&file).is_ok(), "{path}");
    }
    let own = plant(home, "library/accounts/login.rb");
    assert!(policy.check_absolute(&own).is_err());
    let copy = plant(home, "src/Library/Sharing/Share.swift");
    assert!(policy.check_absolute(&copy).is_err());
    let lower = home.join("src/library/Sharing/Share.swift");
    if lower.exists() {
        assert!(policy.check_absolute(&lower).is_err());
        assert!(policy.is_secret(&lower.canonicalize().unwrap()));
        let upper = home.join("app/Library/accounts/login.rb");
        assert!(policy.check_absolute(&upper).is_ok());
    }
}
