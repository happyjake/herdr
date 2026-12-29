//! What the codecs of pictures, and AAC, say in their configuration records.
//! MP4 keeps a record in a box of its own and WebM keeps the same bytes as the
//! track's private data, so both containers read it here.

use super::Codec;

/// `avcC`: H.264.
pub(super) fn avc(tag: &str, _config: &[u8]) -> Codec {
    tagged("H.264", tag)
}

/// `hvcC`: HEVC.
pub(super) fn hevc(tag: &str, _config: &[u8]) -> Codec {
    tagged("HEVC", tag)
}

/// `av1C`: AV1.
pub(super) fn av1(tag: &str, _config: &[u8]) -> Codec {
    tagged("AV1", tag)
}

/// `vpcC` without its version and flags: VP8 and VP9. WebM often has none.
pub(super) fn vp(name: &str, tag: &str, _config: &[u8]) -> Codec {
    tagged(name, tag)
}

/// The AudioSpecificConfig of AAC.
pub(super) fn aac(tag: &str, _config: &[u8]) -> Codec {
    tagged("AAC", tag)
}

fn tagged(name: &str, tag: &str) -> Codec {
    Codec {
        tag: Some(tag.into()),
        ..Codec::named(name)
    }
}
