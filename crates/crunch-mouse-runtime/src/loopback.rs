//! Small bounded HTTP response reader shared by CDP discovery and the local app bridge.
use std::io::{self, BufRead, BufReader, Read};
use std::net::TcpStream;
use std::time::{Duration, Instant};

const HEADER_BYTES: usize = 16 * 1024;

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid local response / ローカル応答が不正です",
    )
}

struct Deadline(TcpStream, Instant);

impl Read for Deadline {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let remaining = self.1.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.0.set_read_timeout(Some(remaining))?;
        self.0.read(buffer)
    }
}

pub(crate) fn read_response(
    stream: TcpStream,
    limit: usize,
    timeout: Duration,
) -> io::Result<(u16, Vec<u8>)> {
    let reader = Deadline(stream, Instant::now() + timeout);
    parse_response(BufReader::new(reader), limit)
}

fn line(input: &mut impl BufRead, budget: &mut usize) -> io::Result<String> {
    let mut bytes = Vec::new();
    let n = input.take(*budget as u64).read_until(b'\n', &mut bytes)?;
    *budget -= n;
    if !bytes.ends_with(b"\r\n") {
        return Err(invalid());
    }
    bytes.truncate(n - 2);
    String::from_utf8(bytes).map_err(|_| invalid())
}

fn parse_response(mut input: impl BufRead, limit: usize) -> io::Result<(u16, Vec<u8>)> {
    let mut budget = HEADER_BYTES;
    let header = line(&mut input, &mut budget)?;
    let mut status = header.split_ascii_whitespace();
    if !matches!(status.next(), Some("HTTP/1.1" | "HTTP/1.0")) {
        return Err(invalid());
    }
    let code = status
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(invalid)?;
    let mut length = None;
    let mut chunked = false;
    loop {
        let field = line(&mut input, &mut budget)?;
        if field.is_empty() {
            break;
        }
        let (name, value) = field.split_once(':').ok_or_else(invalid)?;
        if name.eq_ignore_ascii_case("content-length") {
            if length.is_some() || chunked {
                return Err(invalid());
            }
            length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n <= limit)
                    .ok_or_else(invalid)?,
            );
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if length.is_some() || chunked || !value.trim().eq_ignore_ascii_case("chunked") {
                return Err(invalid());
            }
            chunked = true;
        }
    }
    let mut body = Vec::new();
    if chunked {
        // Chunk sizes count bytes. A multibyte character may straddle any two chunks.
        let mut framing = HEADER_BYTES;
        loop {
            let size = line(&mut input, &mut framing)?;
            let count = usize::from_str_radix(size.split(';').next().unwrap_or("").trim(), 16)
                .map_err(|_| invalid())?;
            if count == 0 {
                while !line(&mut input, &mut framing)?.is_empty() {}
                break;
            }
            let offset = body.len();
            let end = offset
                .checked_add(count)
                .filter(|n| *n <= limit)
                .ok_or_else(invalid)?;
            body.resize(end, 0);
            input.read_exact(&mut body[offset..])?;
            if !line(&mut input, &mut framing)?.is_empty() {
                return Err(invalid());
            }
        }
    } else if let Some(len) = length {
        body.resize(len, 0);
        input.read_exact(&mut body)?;
    } else {
        input.take(limit as u64 + 1).read_to_end(&mut body)?;
        if body.len() > limit {
            return Err(invalid());
        }
    }
    Ok((code, body))
}

#[test]
fn loopback_reader_requires_complete_bounded_messages() {
    let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n\xe3\r\n2\r\n\x81\x82\r\n0\r\n\r\n";
    assert_eq!(parse_response(&chunked[..], 3).unwrap().1, "あ".as_bytes());
    assert!(parse_response(&chunked[..], 2).is_err());
    assert!(parse_response(&chunked[..chunked.len() - 1], 3).is_err());
    for bytes in [
        &b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n{}"[..],
        &b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n{}"[..],
        &b"HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\n\r\n"[..],
    ] {
        assert!(parse_response(bytes, 10).is_err());
    }
}
