//! Formats only a debug build reads, for the ways a reader can fail.

use std::io::Write as _;
use std::time::Duration;

use base64::Engine as _;

use super::{Format, Malformed, Source};
use crate::api::schema::{FormatInfo, InfoPart, InfoRow};

pub(super) const FORMATS: &[Format] = &[
    Format {
        name: "test-sleep",
        endings: &[],
        matches: Some(|head| head.starts_with(b"\0herdr-test:sleep\n")),
        info_first: false,
        container: false,
        read: |_| loop {
            std::thread::sleep(Duration::from_secs(60));
        },
    },
    Format {
        name: "test-panic",
        endings: &[],
        matches: Some(|head| head.starts_with(b"\0herdr-test:panic\n")),
        info_first: false,
        container: false,
        read: |_| panic!("the reader stops here"),
    },
    Format {
        name: "test-flood",
        endings: &[],
        matches: Some(|head| head.starts_with(b"\0herdr-test:flood\n")),
        info_first: false,
        container: false,
        // Past the child's own checks, as a broken helper would.
        read: |_| {
            std::io::stdout().write_all(&vec![b'x'; 8 * 1024 * 1024])?;
            Ok(one_row(String::new()))
        },
    },
    // An answer that no cut makes small enough. As it is sent it is one byte
    // over the limit, and the helper's own answer around it is still under the
    // server's, so only the helper's check can refuse it.
    Format {
        name: "test-large",
        endings: &[],
        matches: Some(|head| head.starts_with(b"\0herdr-test:large\n")),
        info_first: false,
        container: false,
        read: |_| Ok(one_row("x".repeat(super::MAX_INFO_BYTES - 125))),
    },
    // Pictures inside the rules and outside them, told apart by their `alt`.
    Format {
        name: "test-pictures",
        endings: &[],
        matches: Some(|head| head.starts_with(b"\0herdr-test:pictures\n")),
        info_first: false,
        container: false,
        read: |_| Ok(pictures()),
    },
    // Shows the file's bytes as they are a second after the reader started.
    Format {
        name: "test-late",
        endings: &[],
        matches: Some(|head| head.starts_with(b"\0herdr-test:late\n")),
        info_first: false,
        container: false,
        read: |source| {
            std::thread::sleep(Duration::from_secs(1));
            text(source)
        },
    },
    Format {
        name: "test-text",
        endings: &[".herdr-test-text"],
        matches: Some(|_| true),
        info_first: true,
        container: false,
        read: text,
    },
];

fn text(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let bytes = source.bytes(0, source.size)?;
    Ok(one_row(String::from_utf8_lossy(&bytes).into_owned()))
}

fn pictures() -> FormatInfo {
    let png = |width: u32, height: u32, len: usize| {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes.resize(len, 0);
        bytes
    };
    let picture = |alt: &str, media_type: &str, px: [u32; 2], bytes: &[u8]| InfoPart::Picture {
        media_type: media_type.into(),
        b64: base64::engine::general_purpose::STANDARD.encode(bytes),
        px,
        alt: alt.into(),
    };
    const PNG: &str = "image/png";
    let mut info = one_row("kept".into());
    info.parts.extend([
        picture("good", PNG, [8, 4], &png(8, 4, 64)),
        picture("largest", PNG, [2048, 2048], &png(2048, 2048, 262_144)),
        picture("bytes", PNG, [8, 4], &png(8, 4, 262_145)),
        picture("pixels", PNG, [2048, 2049], &png(2048, 2049, 64)),
        picture("overflow", PNG, [1 << 31, 2], &png(1 << 31, 2, 64)),
        picture("empty", PNG, [0, 4], &png(0, 4, 64)),
        picture("size", PNG, [4, 8], &png(8, 4, 64)),
        picture("type", "image/jpeg", [8, 4], &png(8, 4, 64)),
        picture(
            "other bytes",
            PNG,
            [8, 4],
            b"GIF89a, and enough more to hold a header",
        ),
        picture("short", PNG, [8, 4], &png(8, 4, 64)[..20]),
        InfoPart::Picture {
            media_type: PNG.into(),
            b64: "not base64!".into(),
            px: [8, 4],
            alt: "text".into(),
        },
    ]);
    info.pages.insert(
        "more".into(),
        crate::api::schema::InfoPage {
            title: "More".into(),
            parts: vec![
                picture("size", PNG, [4, 8], &png(8, 4, 64)),
                picture("good", PNG, [8, 4], &png(8, 4, 64)),
            ],
        },
    );
    info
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
        media: None,
    }
}
