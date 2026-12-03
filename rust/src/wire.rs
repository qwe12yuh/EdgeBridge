// SPDX-License-Identifier: MIT

use std::io::{self, BufRead, Write};

use serde::{Deserialize, Serialize};

use crate::clipboard::MAX_TEXT_BYTES;
use crate::input::{Edge, EdgeReport, Input};

// JSON escapes ASCII control characters into six bytes each.
const MAX_FRAME_BYTES: usize = 1024 + 6 * MAX_TEXT_BYTES;
pub const VERSION: u16 = 3;

/// Input messages are scoped to a connection and a single handoff lease.
/// This module only frames messages. A paired, authenticated transport must
/// be established before calling it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Frame {
    Hello {
        version: u16,
        receiver_edge: Edge,
        clipboard: bool,
    },
    Offer {
        lease: u64,
        position: u16,
    },
    Accepted {
        lease: u64,
    },
    Activated {
        lease: u64,
        clipboard: Option<String>,
    },
    Cancel {
        lease: u64,
    },
    Input {
        lease: u64,
        input: Input,
    },
    FileMove {
        lease: u64,
        dx: i32,
        dy: i32,
    },
    DragMotion {
        lease: u64,
        generation: u32,
        dx: i32,
        dy: i32,
    },
    EdgeContact {
        lease: u64,
        generation: u32,
        report: EdgeReport,
    },
    Applied {
        lease: u64,
    },
    Return {
        lease: u64,
        position: u16,
        clipboard: Option<String>,
    },
    Returned {
        lease: u64,
    },
    ReturnFile {
        lease: u64,
        position: u16,
    },
    ReturnedFile {
        lease: u64,
    },
    Ping {
        sequence: u64,
    },
    Pong {
        sequence: u64,
    },
}

pub fn write_frame(mut output: impl Write, frame: &Frame) -> io::Result<()> {
    check_text(frame)?;
    let mut bytes = serde_json::to_vec(frame).map_err(io::Error::other)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(invalid("frame too large"));
    }
    output.write_all(&bytes)?;
    output.flush()
}

pub fn read_frame(mut input: impl BufRead) -> io::Result<Option<Frame>> {
    let mut line = Vec::with_capacity(128);
    loop {
        let buffer = input.fill_buf()?;
        if buffer.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unterminated frame",
                ))
            };
        }
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(buffer.len(), |end| end + 1);
        if line.len() + take > MAX_FRAME_BYTES {
            return Err(invalid("frame too large"));
        }
        line.extend_from_slice(&buffer[..take]);
        input.consume(take);
        if newline.is_some() {
            let frame = serde_json::from_slice(&line).map_err(io::Error::other)?;
            check_text(&frame)?;
            return Ok(Some(frame));
        }
    }
}

fn check_text(frame: &Frame) -> io::Result<()> {
    if let Frame::Activated {
        clipboard: Some(text),
        ..
    }
    | Frame::Return {
        clipboard: Some(text),
        ..
    } = frame
        && text.len() > MAX_TEXT_BYTES
    {
        return Err(invalid("clipboard text exceeds limit"));
    }
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, Cursor};

    use super::*;
    use crate::input::Key;

    #[test]
    fn handles_fragmented_input_and_multiple_frames_in_one_buffer() {
        let events = [
            Frame::Hello {
                version: VERSION,
                receiver_edge: Edge::Left,
                clipboard: true,
            },
            Frame::Offer {
                lease: 1,
                position: 45,
            },
            Frame::Input {
                lease: 1,
                input: Input::Key {
                    key: Key(4),
                    down: true,
                },
            },
            Frame::Return {
                lease: 1,
                position: 55,
                clipboard: Some("跨屏复制".to_owned()),
            },
        ];
        let mut wire = Vec::new();
        for event in &events {
            write_frame(&mut wire, event).unwrap();
        }
        for capacity in [1, 8, 4096] {
            let mut reader = BufReader::with_capacity(capacity, Cursor::new(&wire));
            for event in &events {
                assert_eq!(read_frame(&mut reader).unwrap(), Some(event.clone()));
            }
            assert_eq!(read_frame(&mut reader).unwrap(), None);
        }
    }

    #[test]
    fn rejects_oversized_incomplete_and_unknown_messages() {
        let mut input = [b' '; MAX_FRAME_BYTES + 1];
        input[MAX_FRAME_BYTES] = b'\n';
        assert_eq!(
            read_frame(&input[..]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            read_frame(&b"{\"kind\":\"offer\"}"[..]).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert!(read_frame(&b"{\"kind\":\"unexpected\"}\n"[..]).is_err());
    }
}
