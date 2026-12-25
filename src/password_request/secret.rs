use std::io::{self, Write};

use serde::Serialize;
use serde_json::value::RawValue;

/// Bytes that can contain credentials. Reserve without leaving the previous
/// allocation intact, and wipe initialized bytes on every exit path.
#[derive(Default)]
pub(crate) struct SecretBytes(Vec<u8>);

pub(crate) fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: byte is exclusively borrowed and points to initialized memory.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
}

impl SecretBytes {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self(Vec::with_capacity(capacity))
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Write for SecretBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let needed = self.0.len() + bytes.len();
        if needed > self.0.capacity() {
            let mut next = Vec::with_capacity(needed.max(2 * self.0.capacity()));
            next.extend_from_slice(&self.0);
            wipe(&mut self.0);
            self.0 = next;
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        wipe(&mut self.0);
        #[cfg(test)]
        WIPED_ON_DROP.set(!self.0.is_empty() && self.0.iter().all(|byte| *byte == 0));
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static WIPED_ON_DROP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl std::fmt::Debug for SecretBytes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("[redacted]")
    }
}

pub(crate) struct Password(SecretBytes);

const MAX_PASSWORD_BYTES: usize = 1000;

impl Password {
    pub(crate) fn bytes(&self) -> &[u8] {
        self.0.bytes()
    }

    /// The envelope parser has already isolated one JSON value. Read the
    /// string directly into wiped storage, including when it has escapes.
    pub(crate) fn from_json(raw: &RawValue) -> Option<Self> {
        let mut text = raw.get().strip_prefix('"')?.strip_suffix('"')?;
        if text.is_empty() || text.len() > 6 * MAX_PASSWORD_BYTES {
            return None;
        }
        let mut password = SecretBytes::with_capacity(MAX_PASSWORD_BYTES);
        while !text.is_empty() {
            let (value, rest) = match text.strip_prefix('\\') {
                Some(escaped) => decode_escape(escaped)?,
                None => {
                    let value = text.chars().next()?;
                    (value, &text[value.len_utf8()..])
                }
            };
            if matches!(value, '\0' | '\r' | '\n')
                || password.bytes().len() + value.len_utf8() > MAX_PASSWORD_BYTES
            {
                return None;
            }
            let mut utf8 = [0; 4];
            let result = password.write_all(value.encode_utf8(&mut utf8).as_bytes());
            wipe(&mut utf8);
            result.ok()?;
            text = rest;
        }
        Some(Self(password))
    }

    pub(super) fn encode_reply(
        &self,
        id: &str,
        result: &crate::api::schema::ResponseResult,
    ) -> io::Result<SecretBytes> {
        #[derive(Serialize)]
        struct Reply<'a> {
            id: &'a str,
            result: Answered<'a>,
        }

        #[derive(Serialize)]
        struct Answered<'a> {
            #[serde(flatten)]
            end: &'a crate::api::schema::ResponseResult,
            password: &'a str,
        }

        let text = std::str::from_utf8(self.bytes()).map_err(io::Error::other)?;
        let mut output = SecretBytes::with_capacity(id.len() + 128 + 6 * text.len());
        serde_json::to_writer(
            &mut output,
            &Reply {
                id,
                result: Answered {
                    end: result,
                    password: text,
                },
            },
        )?;
        output.write_all(b"\n")?;
        Ok(output)
    }
}

fn decode_escape(text: &str) -> Option<(char, &str)> {
    let (escaped, rest) = text.split_at_checked(1)?;
    let value = match escaped {
        "u" => {
            let (hex, rest) = rest.split_at_checked(4)?;
            let first = u16::from_str_radix(hex, 16).ok()?;
            if (0xd800..=0xdbff).contains(&first) {
                let (hex, rest) = rest.strip_prefix("\\u")?.split_at_checked(4)?;
                let second = u16::from_str_radix(hex, 16).ok()?;
                if !(0xdc00..=0xdfff).contains(&second) {
                    return None;
                }
                let scalar =
                    0x10000 + (u32::from(first - 0xd800) << 10) + u32::from(second - 0xdc00);
                return Some((char::from_u32(scalar)?, rest));
            }
            return Some((char::from_u32(u32::from(first))?, rest));
        }
        "b" => '\u{8}',
        "f" => '\u{c}',
        "n" => '\n',
        "r" => '\r',
        "t" => '\t',
        "\"" => '"',
        "\\" => '\\',
        "/" => '/',
        _ => return None,
    };
    Some((value, rest))
}
