//! Files packed whole by gzip, zstd, xz, or bzip2: a tar, or a single file,
//! which is an archive with one entry.
//!
//! A file is recognized here in the server, by its name and the bytes an open
//! has read. Only the helper unpacks one, see [`super::listing::packed`]. The
//! exception is the first block of a gzip, which the server has a decoder for.

use std::io::Read as _;

use flate2::bufread::MultiGzDecoder;

use super::listing::Facts;
use crate::api::named_files::archive::tar;

pub(crate) struct Packing {
    /// The word for a single file's container.
    pub(crate) single: &'static str,
    /// The word for a tar's.
    pub(crate) tar: &'static str,
    pub(crate) media_type: &'static str,
    ending: &'static str,
    tar_ending: &'static str,
    /// The ending that stands for both.
    short_ending: &'static str,
    starts: fn(&[u8]) -> bool,
}

const PACKINGS: &[Packing] = &[
    Packing {
        single: "gz",
        tar: "tar.gz",
        media_type: "application/gzip",
        ending: ".gz",
        tar_ending: ".tar.gz",
        short_ending: ".tgz",
        starts: |head| head.starts_with(b"\x1f\x8b\x08"),
    },
    Packing {
        single: "zst",
        tar: "tar.zst",
        media_type: "application/zstd",
        ending: ".zst",
        tar_ending: ".tar.zst",
        short_ending: ".tzst",
        // Some writers put a frame first that a decoder skips.
        starts: |head| {
            head.starts_with(b"\x28\xb5\x2f\xfd")
                || matches!(head, [0x50..=0x5f, 0x2a, 0x4d, 0x18, ..])
        },
    },
    Packing {
        single: "xz",
        tar: "tar.xz",
        media_type: "application/x-xz",
        ending: ".xz",
        tar_ending: ".tar.xz",
        short_ending: ".txz",
        starts: |head| head.starts_with(b"\xfd7zXZ\0"),
    },
    Packing {
        single: "bz2",
        tar: "tar.bz2",
        media_type: "application/x-bzip2",
        ending: ".bz2",
        tar_ending: ".tar.bz2",
        short_ending: ".tbz2",
        // The level, then the start of a block or of the end of the stream.
        starts: |head| {
            matches!(head, [b'B', b'Z', b'h', b'1'..=b'9', rest @ ..]
                if rest.starts_with(b"\x31\x41\x59\x26\x53\x59")
                    || rest.starts_with(b"\x17\x72\x45\x38\x50\x90"))
        },
    },
];

/// Whether this container is a single file's. It is no level of depth.
pub(crate) fn is_single(container: &str) -> bool {
    PACKINGS.iter().any(|packing| packing.single == container)
}

/// A file one of the packings made.
pub(crate) struct Compressed {
    pub(crate) packing: &'static Packing,
    /// It is named as a tar. Where the first bytes could not tell, the listing
    /// can still find a single file.
    pub(crate) tar: bool,
    /// The file's name less its ending.
    pub(crate) inside: String,
    /// The time of the file inside, which only a gzip keeps.
    pub(crate) modified_ms: Option<i64>,
}

impl Compressed {
    /// What is known of the file inside before it was unpacked. Its size is
    /// not: a gzip ends with that of its last member alone, less every whole
    /// 4 GiB.
    pub(crate) fn facts(&self) -> Facts {
        Facts {
            modified_ms: self.modified_ms,
            ..Facts::default()
        }
    }
}

/// What a file of `size` bytes is by its name's ending and its first bytes.
pub(crate) fn recognize(name: &str, head: &[u8], size: u64) -> Option<Compressed> {
    let packing = PACKINGS.iter().find(|packing| (packing.starts)(head))?;
    let lower = name.to_ascii_lowercase();
    let short = lower.ends_with(packing.short_ending);
    let ending = if short {
        packing.short_ending
    } else {
        packing.ending
    };
    let inside = &name[..lower.strip_suffix(ending)?.len()];
    if matches!(inside, "" | "." | "..") {
        return None;
    }
    let tar = (short || lower.ends_with(packing.tar_ending))
        && (packing.single != "gz" || gzip_holds_tar(head, size) != Some(false));
    Some(Compressed {
        packing,
        tar,
        inside: inside.to_owned(),
        modified_ms: (packing.single == "gz").then(|| gzip_time(head)).flatten(),
    })
}

/// Whether the first block of a file is one of a tar: a member's header, or
/// the zeros that end a tar without any.
pub(super) fn starts_tar(block: &[u8]) -> bool {
    tar::valid_header_prefix(block)
        || block.len() as u64 == tar::BLOCK && block.iter().all(|&byte| byte == 0)
}

/// Whether a gzip holds a tar, when its first bytes tell.
fn gzip_holds_tar(head: &[u8], size: u64) -> Option<bool> {
    let mut content = MultiGzDecoder::new(head).take(tar::BLOCK);
    let mut block = Vec::new();
    content.read_to_end(&mut block).ok()?;
    let ended = head.len() as u64 == size;
    (ended || block.len() as u64 == tar::BLOCK).then(|| starts_tar(&block))
}

/// When the file in a gzip was last changed. Its header says so at a fixed
/// place, and zero says that it is not known.
fn gzip_time(head: &[u8]) -> Option<i64> {
    let seconds = u32::from_le_bytes(*head.get(4..)?.first_chunk()?);
    (seconds != 0).then(|| i64::from(seconds) * 1000)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::GzBuilder::new()
            .filename("name.txt")
            .write(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn a_name_gives_the_ending_up_that_its_first_bytes_confirm() {
        let gzip = gzip(b"words");
        let inside = |name: &str, head: &[u8]| {
            recognize(name, head, head.len() as u64).map(|file| (file.inside, file.packing.single))
        };
        let is = |inside: &str, packing| Some((inside.to_owned(), packing));
        assert_eq!(inside("a.log.gz", &gzip), is("a.log", "gz"));
        assert_eq!(inside("A.LOG.GZ", &gzip), is("A.LOG", "gz"));
        assert_eq!(
            inside("\u{212a}.\u{e9}.gz", &gzip),
            is("\u{212a}.\u{e9}", "gz")
        );
        assert_eq!(inside(".env.gz", &gzip), is(".env", "gz"));
        assert_eq!(inside("a.zst", b"\x5f\x2a\x4d\x18"), is("a", "zst"));
        assert_eq!(
            inside("a.bz2", b"BZh1\x17\x72\x45\x38\x50\x90"),
            is("a", "bz2")
        );
        for name in [
            "a", "a.xz", "gz", ".gz", "..gz", "...gz", ".tgz", "a.gz.old",
        ] {
            assert_eq!(inside(name, &gzip), None, "{name}");
        }
    }
}
