//! Formats only a debug build reads, for the ways a reader can fail.

use std::io::Write as _;
use std::time::Duration;

use super::{Format, Malformed, Source};
use crate::api::schema::{FormatInfo, InfoPart, InfoRow};

pub(super) const FORMATS: &[Format] = &[
    Format {
        name: "test-sleep",
        endings: &[],
        matches: |head| head.starts_with(b"\0herdr-test:sleep\n"),
        info_first: false,
        read: |_| loop {
            std::thread::sleep(Duration::from_secs(60));
        },
    },
    Format {
        name: "test-panic",
        endings: &[],
        matches: |head| head.starts_with(b"\0herdr-test:panic\n"),
        info_first: false,
        read: |_| panic!("the reader stops here"),
    },
    Format {
        name: "test-flood",
        endings: &[],
        matches: |head| head.starts_with(b"\0herdr-test:flood\n"),
        info_first: false,
        // Past the child's own checks, as a broken helper would.
        read: |_| {
            std::io::stdout().write_all(&vec![b'x'; 8 * 1024 * 1024])?;
            Ok(one_row(String::new()))
        },
    },
    // An answer that no cut makes small enough.
    Format {
        name: "test-large",
        endings: &[],
        matches: |head| head.starts_with(b"\0herdr-test:large\n"),
        info_first: false,
        read: |_| Ok(one_row("x".repeat(super::MAX_INFO_BYTES - 40))),
    },
    // Shows the file's bytes as they are a second after the reader started.
    Format {
        name: "test-late",
        endings: &[],
        matches: |head| head.starts_with(b"\0herdr-test:late\n"),
        info_first: false,
        read: |source| {
            std::thread::sleep(Duration::from_secs(1));
            text(source)
        },
    },
    Format {
        name: "test-text",
        endings: &[".herdr-test-text"],
        matches: |_| true,
        info_first: true,
        read: text,
    },
];

fn text(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let bytes = source.bytes(0, source.size)?;
    Ok(one_row(String::from_utf8_lossy(&bytes).into_owned()))
}

fn one_row(value: String) -> FormatInfo {
    FormatInfo {
        format: String::new(),
        title: "Test".into(),
        parts: vec![InfoPart::Rows {
            title: None,
            rows: vec![InfoRow::new("Bytes", value)],
        }],
        pages: Default::default(),
    }
}
