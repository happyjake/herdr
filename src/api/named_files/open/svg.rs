fn without_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

// Avoid reading the rest of a text file whose prefix already rules out XML.
pub(super) fn could_have_root(prefix: &[u8]) -> bool {
    matches!(
        without_bom(prefix).trim_ascii_start().first(),
        None | Some(b'<')
    )
}

// Inspect the root in a document bounded by the reply size, without
// expanding entities, rendering, or rewriting the source.
pub(super) fn has_root(bytes: &[u8]) -> bool {
    let mut rest = without_bom(bytes);
    loop {
        rest = rest.trim_ascii_start();
        if let Some(instruction) = rest.strip_prefix(b"<?") {
            let Some(tail) = after(instruction, b"?>") else {
                return false;
            };
            rest = tail;
        } else if let Some(comment) = rest.strip_prefix(b"<!--") {
            let Some(tail) = after(comment, b"-->") else {
                return false;
            };
            rest = tail;
        } else if let Some(doctype) = rest
            .strip_prefix(b"<!DOCTYPE")
            .filter(|tail| tail.first().is_some_and(|byte| byte.is_ascii_whitespace()))
        {
            let Some(tail) = after_doctype(doctype) else {
                return false;
            };
            rest = tail;
        } else {
            return rest.strip_prefix(b"<svg").is_some_and(|tail| {
                tail.first()
                    .is_some_and(|byte| byte.is_ascii_whitespace() || matches!(byte, b'>' | b'/'))
            });
        }
    }
}

fn after<'a>(text: &'a [u8], end: &[u8]) -> Option<&'a [u8]> {
    let at = text.windows(end.len()).position(|part| part == end)?;
    Some(&text[at + end.len()..])
}

fn after_doctype(mut text: &[u8]) -> Option<&[u8]> {
    let mut brackets = 0u32;
    while let Some((&byte, tail)) = text.split_first() {
        text = match byte {
            b'>' if brackets == 0 => return Some(tail),
            b'[' => {
                brackets += 1;
                tail
            }
            b']' => {
                brackets = brackets.checked_sub(1)?;
                tail
            }
            b'\'' | b'"' => after(tail, &[byte])?,
            b'<' if tail.starts_with(b"!--") => after(&tail[3..], b"-->")?,
            _ => tail,
        };
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_requires_a_root_and_handles_a_bounded_prolog() {
        for prefix in [
            &b"<svg/>"[..],
            b"\xef\xbb\xbf<?xml version='1.0'?>\n<!-- comment -->\n<svg xmlns='example'>",
            b"<!DOCTYPE svg [<!ENTITY x '>'><!-- ]> -->]><svg>",
            b"<?xml-stylesheet x?><svg>",
        ] {
            assert!(has_root(prefix));
        }
        for prefix in [
            &b"The documentation mentions <svg/>"[..],
            b"<svgish/>",
            b"<html><svg/></html>",
            b"<!-- <svg>",
            b"<?xml-stylesheet x<svg>",
            b"<!DOCTYPE svg [<!ENTITY x '>'><svg>",
        ] {
            assert!(!has_root(prefix));
        }
    }
}
