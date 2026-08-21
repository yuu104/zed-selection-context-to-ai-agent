//! Codex's IPC framing: a little-endian u32 byte count, then UTF-8 JSON.
//!
//! The protocol allows frames up to 256MB. We refuse anything far smaller,
//! because nothing we exchange is large and an unbounded read is a way to take
//! the machine down.

use std::io::{self, Read, Write};

use serde_json::Value;

pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

pub fn write_frame(writer: &mut impl Write, value: &Value) -> io::Result<()> {
    let body = value.to_string();
    let len: u32 = body
        .len()
        .try_into()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame exceeds u32"))?;

    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(body.as_bytes());
    writer.write_all(&frame)?;
    writer.flush()
}

/// `Ok(None)` means the peer closed cleanly.
pub fn read_frame(reader: &mut impl Read) -> io::Result<Option<Value>> {
    let mut head = [0u8; 4];
    match reader.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }

    let len = u32::from_le_bytes(head) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {len} bytes is over the limit"),
        ));
    }

    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn length_prefix_is_little_endian() {
        let mut out = Vec::new();
        write_frame(&mut out, &json!({ "a": 1 })).unwrap();
        let body = json!({ "a": 1 }).to_string();
        assert_eq!(&out[0..4], &(body.len() as u32).to_le_bytes());
        assert_eq!(&out[4..], body.as_bytes());
    }

    #[test]
    fn roundtrip() {
        let value = json!({ "type": "request", "method": "ide-context" });
        let mut out = Vec::new();
        write_frame(&mut out, &value).unwrap();

        let mut cursor = io::Cursor::new(out);
        assert_eq!(read_frame(&mut cursor).unwrap().unwrap(), value);
        assert!(read_frame(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn counts_bytes_not_characters() {
        // A multi-byte payload must be framed by its UTF-8 length.
        let value = json!({ "text": "あいう" });
        let mut out = Vec::new();
        write_frame(&mut out, &value).unwrap();
        let len = u32::from_le_bytes(out[0..4].try_into().unwrap()) as usize;
        assert_eq!(len, out.len() - 4);

        let mut cursor = io::Cursor::new(out);
        assert_eq!(read_frame(&mut cursor).unwrap().unwrap(), value);
    }

    #[test]
    fn oversized_frame_is_refused_without_allocating() {
        let mut bytes = ((MAX_FRAME_BYTES + 1) as u32).to_le_bytes().to_vec();
        bytes.extend_from_slice(b"{}");
        let mut cursor = io::Cursor::new(bytes);
        assert!(read_frame(&mut cursor).is_err());
    }

    #[test]
    fn truncated_body_is_an_error_not_a_silent_empty() {
        let mut bytes = 100u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(b"{}");
        let mut cursor = io::Cursor::new(bytes);
        assert!(read_frame(&mut cursor).is_err());
    }

    #[test]
    fn malformed_json_is_an_error() {
        let body = b"{not json";
        let mut bytes = (body.len() as u32).to_le_bytes().to_vec();
        bytes.extend_from_slice(body);
        let mut cursor = io::Cursor::new(bytes);
        assert!(read_frame(&mut cursor).is_err());
    }
}
