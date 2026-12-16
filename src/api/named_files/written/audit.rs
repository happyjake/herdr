//! Numeric observations for socket proofs and release measurements.
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) const WORKER: &str = "herdr-written";

pub(super) struct Audit {
    home: Option<PathBuf>,
    inspected: bool,
    paused: Duration,
    pub(super) bytes: u64,
}

impl Audit {
    pub(super) fn new(home: Option<&Path>) -> Self {
        Self {
            home: home
                .filter(|_| std::env::var_os("HERDR_TEST_WRITTEN_AUDIT").is_some())
                .map(Path::to_owned),
            inspected: false,
            paused: Duration::ZERO,
            bytes: 0,
        }
    }

    pub(super) fn open(&mut self, path: &Path, header: bool) -> io::Result<File> {
        let opened = crate::platform::named_file::open_read(path);
        if opened.is_ok() {
            let site = self.site();
            let kind = if header { "header" } else { "record" };
            self.note(format_args!("open {kind} {site}"));
            if let Some(home) = self.home.as_ref().filter(|_| !header) {
                let start = Instant::now();
                let gate = home.join("written-hold");
                while gate.exists() && start.elapsed() < Duration::from_secs(20) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                self.paused += start.elapsed();
            }
        }
        opened
    }

    pub(super) fn inspect(&mut self) {
        if !self.inspected {
            self.inspected = true;
            self.note(format_args!("inspect file {}", self.site()));
        }
    }

    fn site(&self) -> &'static str {
        if std::thread::current().name() == Some(WORKER) {
            "worker"
        } else {
            "request"
        }
    }

    pub(super) fn finish(&self, started: Instant) {
        self.note(format_args!(
            "end {} {}",
            self.bytes,
            started.elapsed().saturating_sub(self.paused).as_micros()
        ));
    }

    fn note(&self, event: std::fmt::Arguments<'_>) {
        if let Some(home) = &self.home {
            if let Ok(mut file) = OpenOptions::new()
                .append(true)
                .create(true)
                .open(home.join("written-audit"))
            {
                let _ = file.write_all(format!("{event}\n").as_bytes());
            }
        }
    }
}
