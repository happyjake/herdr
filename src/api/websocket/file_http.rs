use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use tungstenite::http::Uri;

use crate::api::named_files::{
    open_ticket, SharedNamedFiles, TicketRead, TicketReadError, CHUNK_BYTES,
};

use super::WsTcpStream;

const MAX_HTTP_HEAD: usize = 16 * 1024;
const STALLED_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) enum Route {
    File(Request),
    WebSocket(Vec<u8>),
}

pub(super) struct Request {
    method: String,
    ticket: String,
    range: Option<String>,
}

pub(super) fn route(stream: &mut WsTcpStream) -> io::Result<Route> {
    let mut reader = BufReader::new(stream);
    let mut preface = Vec::new();
    if let Some(request) = file_request(&mut reader, &mut preface)? {
        return Ok(Route::File(request));
    }
    // Replay the lines inspected and any bytes the buffered read fetched
    // beyond them. Tungstenite owns the original request on every WS path.
    preface.extend_from_slice(reader.buffer());
    Ok(Route::WebSocket(preface))
}

fn file_target(line: &[u8]) -> Option<(&str, String)> {
    let line = std::str::from_utf8(line).ok()?;
    let mut words = line.split(' ');
    let (Some(method), Some(target), Some("HTTP/1.1" | "HTTP/1.0"), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return None;
    };
    let uri: Uri = target.parse().ok()?;
    let (_, ticket) = uri.path().rsplit_once("/file/")?;
    if ticket.is_empty()
        || !ticket
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    {
        return None;
    }
    Some((method, ticket.to_owned()))
}

fn file_request(reader: &mut impl BufRead, preface: &mut Vec<u8>) -> io::Result<Option<Request>> {
    let Some((method, ticket)) = next_line(reader, preface)?.and_then(file_target) else {
        return Ok(None);
    };
    let method = method.to_owned();
    let mut range = None;
    let mut repeated_range = false;
    let mut websocket_upgrade = false;
    let mut websocket_key = false;
    while let Some(line) = next_line(reader, preface)? {
        if line.is_empty() {
            if method == "GET" && websocket_upgrade && websocket_key {
                return Ok(None);
            }
            return Ok(Some(Request {
                method,
                ticket,
                range: if repeated_range { None } else { range },
            }));
        }
        let Some(colon) = line.iter().position(|&byte| byte == b':') else {
            return Ok(None);
        };
        let (header, value) = (&line[..colon], &line[colon + 1..]);
        if header.eq_ignore_ascii_case(b"upgrade")
            && value
                .split(|&byte| byte == b',')
                .any(|value| value.trim_ascii().eq_ignore_ascii_case(b"websocket"))
        {
            websocket_upgrade = true;
        }
        if header.eq_ignore_ascii_case(b"sec-websocket-key") && !value.trim_ascii().is_empty() {
            websocket_key = true;
        }
        if header.eq_ignore_ascii_case(b"range") {
            repeated_range |= range.is_some();
            range = Some(String::from_utf8_lossy(value.trim_ascii()).into_owned());
        }
    }
    Ok(None)
}

fn next_line<'a>(
    reader: &mut impl BufRead,
    preface: &'a mut Vec<u8>,
) -> io::Result<Option<&'a [u8]>> {
    let start = preface.len();
    reader
        .take((MAX_HTTP_HEAD - start) as u64)
        .read_until(b'\n', preface)?;
    Ok(preface[start..].strip_suffix(b"\r\n"))
}

pub(super) fn serve(
    stream: TcpStream,
    request: Request,
    shared: &SharedNamedFiles,
    peer: Option<SocketAddr>,
) -> io::Result<()> {
    let mut writer = ProgressWriter::new(stream, stalled_write_timeout())?;
    if !matches!(request.method.as_str(), "GET" | "HEAD") {
        return empty(
            &mut writer,
            "405 Method Not Allowed",
            "Allow: GET, HEAD\r\n",
        );
    }
    let mut read = match open_ticket(shared, &request.ticket, peer).and_then(|mut read| {
        read.bind_response(&writer.stream)?;
        Ok(read)
    }) {
        Ok(read) => read,
        Err(TicketReadError::NotFound) => return empty(&mut writer, "404 Not Found", ""),
        Err(TicketReadError::Busy) => {
            return empty(&mut writer, "503 Service Unavailable", "Retry-After: 1\r\n");
        }
    };
    let size = read.size();
    let (status, start, length, content_range) = match byte_range(request.range.as_deref(), size) {
        ByteRange::Whole => ("200 OK", 0, size, String::new()),
        ByteRange::Partial { start, end } => (
            "206 Partial Content",
            start,
            end - start + 1,
            format!("Content-Range: bytes {start}-{end}/{size}\r\n"),
        ),
        ByteRange::Unsatisfiable => {
            return empty(
                &mut writer,
                "416 Range Not Satisfiable",
                &format!("Content-Range: bytes */{size}\r\n"),
            );
        }
    };
    writer.last_progress = Instant::now();
    let media_type = read.media_type();
    writer.write_all(
        format!(
            "HTTP/1.1 {status}\r\n\
         Content-Length: {length}\r\n\
         {content_range}\
         Accept-Ranges: bytes\r\n\
         Content-Type: {media_type}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: sandbox; default-src 'none'\r\n\
         Cross-Origin-Resource-Policy: cross-origin\r\n\
         Connection: close\r\n\r\n"
        )
        .as_bytes(),
    )?;
    if request.method == "GET" {
        send_body(&mut writer, &mut read, start, length)?;
    }
    Ok(())
}

fn empty(writer: &mut ProgressWriter, status: &str, extra: &str) -> io::Result<()> {
    writer.last_progress = Instant::now();
    writer.write_all(
        format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n{extra}Connection: close\r\n\r\n")
            .as_bytes(),
    )
}

fn send_body(
    writer: &mut ProgressWriter,
    read: &mut TicketRead<'_>,
    start: u64,
    mut length: u64,
) -> io::Result<()> {
    let mut bytes = vec![0; length.min(CHUNK_BYTES as u64) as usize];
    let mut offset = start;
    while length != 0 {
        let count = length.min(CHUNK_BYTES as u64) as usize;
        read.read_slice(offset, &mut bytes[..count])?;
        // The file-read permit has already been returned. A write can
        // block on the peer without consuming a file-read slot.
        writer.write_all(&bytes[..count])?;
        offset += count as u64;
        length -= count as u64;
    }
    Ok(())
}

struct ProgressWriter {
    stream: TcpStream,
    timeout: Duration,
    last_progress: Instant,
}

impl ProgressWriter {
    fn new(stream: TcpStream, timeout: Duration) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            timeout,
            last_progress: Instant::now(),
        })
    }

    fn write_all(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let remaining = self
                .timeout
                .checked_sub(self.last_progress.elapsed())
                .filter(|duration| !duration.is_zero())
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::TimedOut, "file reader stopped taking bytes")
                })?;
            match self.stream.write(bytes) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => {
                    bytes = &bytes[written..];
                    self.last_progress = Instant::now();
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    crate::platform::wait_tcp_writable(&self.stream, remaining)?;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

fn stalled_write_timeout() -> Duration {
    #[cfg(debug_assertions)]
    if let Ok(ms) = std::env::var("HERDR_TEST_NAMED_FILE_WRITE_TIMEOUT_MS") {
        if let Ok(ms) = ms.parse::<u64>() {
            let timeout = Duration::from_millis(ms);
            if !timeout.is_zero() && timeout <= STALLED_WRITE_TIMEOUT {
                return timeout;
            }
        }
    }
    STALLED_WRITE_TIMEOUT
}

enum ByteRange {
    Whole,
    Partial { start: u64, end: u64 },
    Unsatisfiable,
}

fn byte_range(header: Option<&str>, size: u64) -> ByteRange {
    fn number(value: &str) -> Option<u64> {
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        Some(value.parse().unwrap_or(u64::MAX))
    }

    let Some((unit, range)) = header.and_then(|value| value.split_once('=')) else {
        return ByteRange::Whole;
    };
    if !unit.eq_ignore_ascii_case("bytes") || range.contains(',') {
        return ByteRange::Whole;
    }
    let Some((first, last)) = range.split_once('-') else {
        return ByteRange::Whole;
    };
    if first.is_empty() {
        return match number(last) {
            Some(0) => ByteRange::Unsatisfiable,
            Some(_) if size == 0 => ByteRange::Unsatisfiable,
            Some(suffix) => ByteRange::Partial {
                start: size.saturating_sub(suffix),
                end: size - 1,
            },
            None => ByteRange::Whole,
        };
    }
    let Some(start) = number(first) else {
        return ByteRange::Whole;
    };
    let end = if last.is_empty() {
        u64::MAX
    } else {
        match number(last) {
            Some(end) if end >= start => end,
            _ => return ByteRange::Whole,
        }
    };
    if start >= size {
        ByteRange::Unsatisfiable
    } else {
        ByteRange::Partial {
            start,
            end: end.min(size - 1),
        }
    }
}
