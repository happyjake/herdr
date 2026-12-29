//! What Opus, Vorbis and FLAC say in their headers. Ogg, WebM, MP4 and a plain
//! FLAC file carry the same bytes, so all of them read these here.

use super::{Codec, Sound};

/// The `OpusHead` packet, its eight letters included.
pub(super) fn opus(_head: &[u8]) -> (Codec, Sound) {
    (Codec::named("Opus"), Sound::default())
}

/// The Vorbis identification header, its packet type and letters included.
pub(super) fn vorbis(_head: &[u8]) -> (Codec, Sound) {
    (Codec::named("Vorbis"), Sound::default())
}

/// The 34 bytes of FLAC's STREAMINFO block, and how many samples it states.
pub(super) fn flac(_streaminfo: &[u8]) -> (Codec, Sound, Option<u64>) {
    (Codec::named("FLAC"), Sound::default(), None)
}

/// A Vorbis comment block: who wrote it, and its tags in order.
pub(super) fn comments(_block: &[u8]) -> (Option<String>, Vec<(String, String)>) {
    (None, Vec::new())
}
