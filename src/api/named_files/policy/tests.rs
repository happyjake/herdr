use super::*;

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
        "project/src/tokens.css",
        "project/tokens/theme.css",
        "project/identity/main.rs",
        "project/conf/config",
        "project/deploy/prod.env.example",
        "project/deploy/prod.env.sample",
        "project/deploy/prod.env.template",
        "project/deploy/prod.env.dist",
        "project/Library/Containers/example/docs.md",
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
    assert_eq!(
        policy
            .check_absolute(&base.join("outside/missing/../../home/project/report.md"))
            .unwrap()
            .canonical,
        report.canonicalize().unwrap()
    );

    let policy = Policy::new(Some(shortcut.clone()), [], &[], &[], []);
    for path in [shortcut.join("project/report.md"), report] {
        assert!(policy.check_absolute(&path).is_ok(), "{path:?}");
    }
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
    let folders = Folders {
        foreground: None,
        pane: Some(home.clone()),
    };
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
