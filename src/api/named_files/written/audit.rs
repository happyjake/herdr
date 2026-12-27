//! Numeric observations for socket proofs and release measurements.
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) const WORKER: &str = "herdr-written";

pub(in crate::api::named_files) struct Audit {
    home: Option<PathBuf>,
    inspected: bool,
    paused: Duration,
    bytes: u64,
    header_reads: u64,
    header_bytes: u64,
    pace: Option<(PathBuf, Duration)>,
}

impl Audit {
    pub(in crate::api::named_files) fn new(home: Option<&Path>) -> Self {
        let home = home.filter(|_| std::env::var_os("HERDR_TEST_WRITTEN_AUDIT").is_some());
        let pace = home.map(|home| home.join("written-pace")).and_then(|path| {
            let ms = std::fs::read_to_string(&path)
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()?;
            Some((path, Duration::from_millis(ms.min(100))))
        });
        Self {
            home: home.map(Path::to_owned),
            inspected: false,
            paused: Duration::ZERO,
            bytes: 0,
            header_reads: 0,
            header_bytes: 0,
            pace,
        }
    }

    pub(super) fn open(&mut self, path: &Path, header: bool) -> io::Result<File> {
        let opened = crate::platform::named_file::open_read(path);
        if opened.is_ok() {
            let site = self.site();
            let kind = if header { "header" } else { "record" };
            self.note(format_args!("open {kind} {site}"));
            if let Some(home) = self.home.as_ref().filter(|_| !header) {
                let worker = std::thread::current().id();
                self.note(format_args!("reader {worker:?}"));
                let start = Instant::now();
                let gate = home.join("written-hold");
                let record_gate = path.with_extension("hold");
                if record_gate.exists() {
                    self.note(format_args!("gated record"));
                }
                while (gate.exists() || record_gate.exists())
                    && start.elapsed() < Duration::from_secs(20)
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                self.paused += start.elapsed();
                if cfg!(debug_assertions)
                    && std::fs::remove_file(path.with_extension("panic-after-open")).is_ok()
                {
                    self.note(format_args!("injected panic {worker:?}"));
                    panic!("injected record reader failure");
                }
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

    pub(super) fn read(&mut self, count: usize) {
        const MIB: u64 = 1024 * 1024;
        let previous = self.bytes;
        self.bytes += count as u64;
        if let Some((path, pace)) = &self.pace {
            if self.bytes / MIB > previous / MIB && path.is_file() {
                self.note(format_args!("progress {}", self.bytes));
                std::thread::sleep(*pace);
            }
        }
    }

    pub(super) fn read_header(&mut self, count: usize) {
        self.header_reads += 1;
        self.header_bytes += count as u64;
        self.read(count);
    }

    fn site(&self) -> &'static str {
        if std::thread::current()
            .name()
            .is_some_and(|name| matches!(name, WORKER | "herdr-prompt-pictures"))
        {
            "worker"
        } else {
            "request"
        }
    }

    pub(in crate::api::named_files) fn finish(&self, started: Instant) {
        if self.header_reads > 0 {
            self.note(format_args!(
                "header io {} {}",
                self.header_reads, self.header_bytes
            ));
        }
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
