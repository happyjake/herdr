use base64::{engine::general_purpose::STANDARD, Engine as _};

const HEAD_BYTES: usize = 256;

pub(super) fn encode(prefix: &[u8]) -> String {
    STANDARD.encode(&prefix[..prefix.len().min(HEAD_BYTES)])
}
