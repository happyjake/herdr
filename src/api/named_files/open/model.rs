//! 3D models, named by a file's ending and confirmed by its bytes.

use std::io::{Read, Seek};
use std::path::Path;

use super::archive;

/// What one line of a Wavefront OBJ file may start with.
const OBJ_KEYWORDS: &[&str] = &[
    "v",
    "vt",
    "vn",
    "vp",
    "p",
    "l",
    "f",
    "g",
    "s",
    "o",
    "mg",
    "usemtl",
    "mtllib",
    "usemap",
    "maplib",
    "cstype",
    "deg",
    "bmat",
    "step",
    "curv",
    "curv2",
    "surf",
    "parm",
    "trim",
    "hole",
    "scrv",
    "sp",
    "end",
    "con",
    "bevel",
    "c_interp",
    "d_interp",
    "lod",
    "shadow_obj",
    "trace_obj",
    "ctech",
    "stech",
    "call",
    "csh",
    "bsp",
    "bzp",
    "cdc",
    "cdp",
    "res",
];

/// The media type of a model whose bytes are not text.
pub(super) fn binary(
    path: &Path,
    prefix: &[u8],
    size: u64,
    file: impl Read + Seek,
) -> Option<&'static str> {
    match ending(path)?.as_str() {
        "stl" => {
            let count = u32::from_le_bytes(prefix.get(80..84)?.try_into().ok()?);
            (size == 84 + 50 * u64::from(count)).then_some("model/stl")
        }
        "ply" => starts_ply(prefix).then_some("model/ply"),
        "glb" => prefix
            .starts_with(b"glTF\x02\0\0\0")
            .then_some("model/gltf-binary"),
        "3mf" => (prefix.starts_with(b"PK\x03\x04")
            && archive::zip_holds(file, prefix, size, b"3D/3dmodel.model"))
        .then_some("model/3mf"),
        _ => None,
    }
}

/// The media type of a model whose sniffed bytes are text.
pub(super) fn text(path: &Path, prefix: &[u8], size: u64) -> Option<&'static str> {
    match ending(path)?.as_str() {
        "stl" => {
            let rest = prefix.trim_ascii_start().strip_prefix(b"solid")?;
            // A word that ends with the sniffed bytes can go on in the file.
            let whole = match rest.first() {
                Some(byte) => byte.is_ascii_whitespace(),
                None => prefix.len() as u64 == size,
            };
            whole.then_some("model/stl")
        }
        "ply" => starts_ply(prefix).then_some("model/ply"),
        "obj" => is_obj(prefix, (prefix.len() as u64) < size).then_some("model/obj"),
        "gltf" => words(prefix)
            .next()
            .is_some_and(|word| word.starts_with(b"{"))
            .then_some("model/gltf+json"),
        _ => None,
    }
}

fn ending(path: &Path) -> Option<String> {
    Some(path.extension()?.to_str()?.to_ascii_lowercase())
}

fn words(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(u8::is_ascii_whitespace)
        .filter(|word| !word.is_empty())
}

fn starts_ply(prefix: &[u8]) -> bool {
    matches!(prefix, [b'p', b'l', b'y', b'\r' | b'\n', ..])
}

fn is_obj(prefix: &[u8], cut: bool) -> bool {
    // The last line of a cut window is not whole and says nothing.
    let whole = if cut {
        let end = prefix.iter().rposition(|&byte| byte == b'\n');
        &prefix[..end.unwrap_or(0)]
    } else {
        prefix
    };
    let mut found = false;
    for line in whole.split(|&byte| byte == b'\n') {
        let Some(word) = words(line).next() else {
            continue;
        };
        if word.starts_with(b"#") {
            continue;
        }
        if !OBJ_KEYWORDS
            .iter()
            .any(|keyword| keyword.as_bytes() == word)
        {
            return false;
        }
        found = true;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obj_lines_are_judged_whole_and_by_their_first_word() {
        for (content, cut, expected) in [
            ("  v 0 0 0\r\n\t\r\n  # note\r\n", false, true),
            ("v 0 0 0\nwords", true, true),
            ("v 0 0 0\nwords", false, false),
            ("v 0 0 0", true, false),
            ("V 0 0 0", false, false),
            ("vertex 0", false, false),
            ("# v 0 0 0\n", false, false),
            ("", false, false),
        ] {
            assert_eq!(is_obj(content.as_bytes(), cut), expected, "{content:?}");
        }
    }

    #[test]
    fn a_text_model_is_known_by_its_first_word() {
        for (name, content, expected) in [
            ("a.stl", " \n solid\n", Some("model/stl")),
            ("a.stl", "solidly", None),
            ("a.PLY", "ply\r\nformat ascii 1.0", Some("model/ply")),
            ("a.ply", "ply format", None),
            ("a.gltf", "\r\n\t{}", Some("model/gltf+json")),
            ("a.gltf", " \n", None),
            ("a.json", "{}", None),
            ("obj", "v 0 0 0", None),
        ] {
            let size = content.len() as u64;
            let found = text(Path::new(name), content.as_bytes(), size);
            assert_eq!(found, expected, "{name}: {content:?}");
        }
    }

    #[test]
    fn a_first_word_that_the_window_cuts_is_not_confirmed() {
        for (content, rest, expected) in [
            (" solid", 0, Some("model/stl")),
            (" solid", 1, None),
            (" solid\n", 1, Some("model/stl")),
        ] {
            let size = content.len() as u64 + rest;
            let found = text(Path::new("a.stl"), content.as_bytes(), size);
            assert_eq!(found, expected, "{content:?} and {rest} more");
        }
    }
}
