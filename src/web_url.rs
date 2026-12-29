use std::ops::Range;

pub(crate) fn safe_web_url(url: &str) -> Option<&str> {
    (url.starts_with("http://") || url.starts_with("https://")).then_some(url)
}

/// Find the same visible URL spans for terminal selection and program output.
pub(crate) fn web_url_ranges(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut rest = text;
    std::iter::from_fn(move || {
        let start = rest
            .match_indices("http")
            .map(|(offset, _)| offset)
            .find(|&offset| safe_web_url(&rest[offset..]).is_some())?;
        let tail = &rest[start..];
        let raw_end = tail.find(char::is_whitespace).unwrap_or(tail.len());
        let url = &tail[..raw_end];
        let start = text.len() - tail.len();
        rest = &tail[raw_end..];
        Some(start..start + trim_url_edges(url).len())
    })
}

fn trim_url_edges(mut url: &str) -> &str {
    while let Some(last) = url.chars().next_back() {
        let prefix = &url[..url.len() - last.len_utf8()];
        let trim = match last {
            '"' | '\'' | '`' | '.' | ',' | ';' | ':' | '!' | '?' | '>' => true,
            ')' => !trailing_url_closer_is_balanced(prefix, '(', ')'),
            ']' => !trailing_url_closer_is_balanced(prefix, '[', ']'),
            '}' => !trailing_url_closer_is_balanced(prefix, '{', '}'),
            _ => false,
        };
        if !trim {
            break;
        }
        url = prefix;
    }
    url
}

fn trailing_url_closer_is_balanced(prefix: &str, open: char, close: char) -> bool {
    let mut balance = 0i32;
    for ch in prefix.chars() {
        if ch == open {
            balance += 1;
        } else if ch == close {
            balance -= 1;
        }
    }
    balance > 0
}
