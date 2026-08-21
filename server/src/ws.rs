//! A minimal WebSocket server (RFC 6455).
//! Only the parts the Claude Code CLI actually exercises are implemented.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;

use crate::hash::{base64, sha1};

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Upper bound for one assembled message, so an endless run of continuation
/// frames cannot make us buffer without limit.
const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;

/// Handshake limits. `read_line` has no ceiling of its own, so a peer that
/// never sends a newline — or never stops sending headers — would otherwise
/// make us allocate without end.
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADER_LINES: usize = 64;

pub const OP_TEXT: u8 = 0x1;
pub const OP_CLOSE: u8 = 0x8;
pub const OP_PING: u8 = 0x9;
pub const OP_PONG: u8 = 0xA;

/// The header the Claude Code CLI sends its auth token in.
pub const AUTH_HEADER: &str = "x-claude-code-ide-authorization";

#[derive(Debug)]
pub enum Incoming {
    Text(String),
    Ping(Vec<u8>),
    Pong,
    Close,
}

/// Read the HTTP upgrade request, verify the token, and reply with 101.
///
/// The path is not checked (claudecode.nvim does the same). We only listen on
/// loopback and a token is mandatory, so the path carries no security value.
pub fn accept(reader: &mut BufReader<TcpStream>, expected_token: &str) -> io::Result<()> {
    let request_line = match read_header_line(reader)? {
        Some(line) => line,
        None => {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before the request line",
            ))
        }
    };
    if !request_line.starts_with("GET ") {
        return reject(reader.get_mut(), "400 Bad Request", "only GET is accepted");
    }

    let mut key: Option<String> = None;
    let mut token: Option<String> = None;
    let mut protocol: Option<String> = None;
    let mut seen: Vec<String> = Vec::new();
    for _ in 0..MAX_HEADER_LINES {
        let Some(line) = read_header_line(reader)? else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed mid-headers",
            ));
        };
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_string();

        // Log everything except the token, so we can see what the CLI asks for.
        seen.push(if name == AUTH_HEADER {
            format!("{name}: <redacted>")
        } else {
            format!("{name}: {value}")
        });

        match name.as_str() {
            "sec-websocket-key" => key = Some(value),
            // A requested subprotocol MUST be echoed back or the ws client
            // closes the connection immediately after the upgrade.
            "sec-websocket-protocol" => {
                protocol = value.split(',').next().map(|p| p.trim().to_string())
            }
            _ if name == AUTH_HEADER => token = Some(value),
            _ => {}
        }
    }
    if seen.len() >= MAX_HEADER_LINES {
        return reject(reader.get_mut(), "431 Request Header Fields Too Large", "too many headers");
    }
    eprintln!("[ws] request {request_line} | {}", seen.join(" | "));

    let Some(key) = key else {
        return reject(
            reader.get_mut(),
            "400 Bad Request",
            "missing Sec-WebSocket-Key",
        );
    };
    match token {
        Some(t) if t == expected_token => {}
        Some(_) => return reject(reader.get_mut(), "401 Unauthorized", "token mismatch"),
        None => {
            return reject(
                reader.get_mut(),
                "401 Unauthorized",
                &format!("missing {AUTH_HEADER} header"),
            );
        }
    }

    let accept_key = base64(&sha1(format!("{key}{GUID}").as_bytes()));
    let mut response = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept_key}\r\n"
    );
    if let Some(protocol) = &protocol {
        response.push_str(&format!("Sec-WebSocket-Protocol: {protocol}\r\n"));
    }
    response.push_str("\r\n");
    eprintln!("[ws] replied 101 protocol={protocol:?}");
    reader.get_mut().write_all(response.as_bytes())?;
    reader.get_mut().flush()?;
    Ok(())
}

/// Read one CRLF-terminated header line, refusing absurdly long ones.
/// `Ok(None)` means the peer closed before sending anything more.
fn read_header_line(reader: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut buf: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if reader.read(&mut byte)? == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if byte[0] == b'\n' {
            break;
        }
        buf.push(byte[0]);
        if buf.len() > MAX_HEADER_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "header line exceeded the size limit",
            ));
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn reject(stream: &mut TcpStream, status: &str, reason: &str) -> io::Result<()> {
    let _ = stream.write_all(
        format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").as_bytes(),
    );
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        reason.to_string(),
    ))
}

/// Assemble fragments into one message. `Ok(None)` means the peer went away.
pub fn read_message(reader: &mut impl Read) -> io::Result<Option<Incoming>> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut message_op: Option<u8> = None;

    loop {
        let Some((fin, opcode, payload)) = read_frame(reader)? else {
            return Ok(None);
        };

        match opcode {
            OP_CLOSE => return Ok(Some(Incoming::Close)),
            OP_PING => return Ok(Some(Incoming::Ping(payload))),
            OP_PONG => return Ok(Some(Incoming::Pong)),
            0x0 => {
                // Continuation frame with no opening frame is a protocol error.
                if message_op.is_none() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "continuation frame without an opening frame",
                    ));
                }
                buffer.extend_from_slice(&payload);
            }
            op => {
                message_op = Some(op);
                buffer.extend_from_slice(&payload);
            }
        }

        if buffer.len() > MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "message exceeded the size limit",
            ));
        }

        if fin {
            break;
        }
    }

    match message_op {
        Some(OP_TEXT) => {
            let text = String::from_utf8(buffer)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(Some(Incoming::Text(text)))
        }
        // Binary frames are unused; drop them silently.
        _ => Ok(Some(Incoming::Pong)),
    }
}

fn read_frame(reader: &mut impl Read) -> io::Result<Option<(bool, u8, Vec<u8>)>> {
    let mut head = [0u8; 2];
    match reader.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }

    let fin = head[0] & 0x80 != 0;
    let opcode = head[0] & 0x0F;
    let masked = head[1] & 0x80 != 0;

    let len = match head[1] & 0x7F {
        126 => {
            let mut b = [0u8; 2];
            reader.read_exact(&mut b)?;
            u16::from_be_bytes(b) as usize
        }
        127 => {
            let mut b = [0u8; 8];
            reader.read_exact(&mut b)?;
            let len = u64::from_be_bytes(b);
            // Nothing legitimate sends a 64MB frame; treat it as corruption.
            if len > 64 * 1024 * 1024 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
            }
            len as usize
        }
        n => n as usize,
    };

    let mut mask = [0u8; 4];
    if masked {
        reader.read_exact(&mut mask)?;
    }

    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    if masked {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
    }

    Ok(Some((fin, opcode, payload)))
}

/// Server-to-client frames are never masked (RFC 6455 5.1).
pub fn write_frame(writer: &mut impl Write, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(payload.len() + 10);
    frame.push(0x80 | opcode);

    let len = payload.len();
    if len < 126 {
        frame.push(len as u8);
    } else if len <= u16::MAX as usize {
        frame.push(126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }

    frame.extend_from_slice(payload);
    writer.write_all(&frame)?;
    writer.flush()
}

pub fn write_text(writer: &mut impl Write, text: &str) -> io::Result<()> {
    write_frame(writer, OP_TEXT, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_short_frame() {
        let mut out = Vec::new();
        write_text(&mut out, "hello").unwrap();
        // Unmasked, 7-bit length.
        assert_eq!(out[0], 0x81);
        assert_eq!(out[1], 5);
        assert_eq!(&out[2..], b"hello");
    }

    #[test]
    fn reads_masked_client_frame() {
        // Clients must mask. Check that we unmask correctly.
        let mask = [0xAA, 0xBB, 0xCC, 0xDD];
        let payload = b"ping";
        let mut frame = vec![0x81, 0x80 | payload.len() as u8];
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }

        let mut cursor = std::io::Cursor::new(frame);
        match read_message(&mut cursor).unwrap().unwrap() {
            Incoming::Text(t) => assert_eq!(t, "ping"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn assembles_fragments() {
        let build = |fin: bool, opcode: u8, payload: &[u8]| {
            let mut f = vec![if fin { 0x80 | opcode } else { opcode }, payload.len() as u8];
            f.extend_from_slice(payload);
            f
        };
        let mut bytes = build(false, OP_TEXT, b"he");
        bytes.extend(build(true, 0x0, b"llo"));

        let mut cursor = std::io::Cursor::new(bytes);
        match read_message(&mut cursor).unwrap().unwrap() {
            Incoming::Text(t) => assert_eq!(t, "hello"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn header_line_has_a_ceiling() {
        // A peer that never sends a newline must not make us allocate forever.
        let flood = vec![b'a'; MAX_HEADER_LINE_BYTES + 10];
        let mut cursor = std::io::Cursor::new(flood);
        assert!(read_header_line(&mut cursor).is_err());
    }

    #[test]
    fn reads_header_lines_and_stops_at_eof() {
        let mut cursor = std::io::Cursor::new(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n".to_vec());
        assert_eq!(read_header_line(&mut cursor).unwrap().unwrap(), "GET / HTTP/1.1");
        assert_eq!(read_header_line(&mut cursor).unwrap().unwrap(), "Host: x");
        assert_eq!(read_header_line(&mut cursor).unwrap().unwrap(), "");
        assert!(read_header_line(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn eof_ends_stream() {
        let mut cursor = std::io::Cursor::new(Vec::new());
        assert!(read_message(&mut cursor).unwrap().is_none());
    }
}
