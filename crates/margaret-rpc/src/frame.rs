//! Synchronous JSON-RPC framing over blocking `std::io`.
//!
//! For processes that don't need the async [`Peer`](crate::Peer) — a tool
//! server (one request at a time) or the TUI (a handful of fire-and-forget
//! requests plus inbound notifications) — this reads and writes newline-
//! delimited JSON-RPC frames directly, no runtime required. The wire format is
//! identical to the async peer's, so the two interoperate over a pipe.

use std::io::{BufRead, Write};

use serde_json::Value;

use crate::error::RpcError;
use crate::message::{Frame, Incoming, JSONRPC_VERSION, Outgoing, OutgoingResponse};

/// One classified inbound frame.
pub enum Inbound {
    /// A request expecting a response.
    Request {
        id: i64,
        method: String,
        params: Value,
    },
    /// A fire-and-forget notification.
    Notification { method: String, params: Value },
    /// A response to one of our requests.
    Response {
        id: i64,
        outcome: Result<Value, RpcError>,
    },
}

/// Read the next frame, skipping blank or malformed lines. `Ok(None)` on EOF.
pub fn read(reader: &mut impl BufRead) -> std::io::Result<Option<Inbound>> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None); // EOF
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(incoming) = serde_json::from_str::<Incoming>(trimmed) else {
            continue; // unparseable; nothing to respond to
        };
        match incoming.classify() {
            Some(Frame::Request { id, method, params }) => {
                return Ok(Some(Inbound::Request { id, method, params }));
            }
            Some(Frame::Notification { method, params }) => {
                return Ok(Some(Inbound::Notification { method, params }));
            }
            Some(Frame::Response { id, outcome }) => {
                return Ok(Some(Inbound::Response { id, outcome }));
            }
            None => continue,
        }
    }
}

fn write_line(writer: &mut impl Write, line: &str) -> std::io::Result<()> {
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

/// Write a request frame.
pub fn write_request(
    writer: &mut impl Write,
    id: i64,
    method: &str,
    params: Value,
) -> std::io::Result<()> {
    let line = serde_json::to_string(&Outgoing {
        jsonrpc: JSONRPC_VERSION,
        id: Some(id),
        method,
        params,
    })
    .expect("frame serializes");
    write_line(writer, &line)
}

/// Write a notification frame.
pub fn write_notification(
    writer: &mut impl Write,
    method: &str,
    params: Value,
) -> std::io::Result<()> {
    let line = serde_json::to_string(&Outgoing {
        jsonrpc: JSONRPC_VERSION,
        id: None,
        method,
        params,
    })
    .expect("frame serializes");
    write_line(writer, &line)
}

/// Write a response frame (success or error) for the given request id.
pub fn write_response(
    writer: &mut impl Write,
    id: i64,
    outcome: Result<Value, RpcError>,
) -> std::io::Result<()> {
    let response = match outcome {
        Ok(result) => OutgoingResponse::success(id, result),
        Err(error) => OutgoingResponse::failure(id, error),
    };
    let line = serde_json::to_string(&response).expect("frame serializes");
    write_line(writer, &line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;

    #[test]
    fn request_round_trips() {
        let mut buf = Vec::new();
        write_request(&mut buf, 7, "tools/call", json!({"name": "x"})).unwrap();
        match read(&mut Cursor::new(buf)).unwrap().unwrap() {
            Inbound::Request { id, method, params } => {
                assert_eq!(id, 7);
                assert_eq!(method, "tools/call");
                assert_eq!(params, json!({"name": "x"}));
            }
            _ => panic!("expected a request"),
        }
    }

    #[test]
    fn notification_round_trips() {
        let mut buf = Vec::new();
        write_notification(&mut buf, "session/messageDelta", json!({"text": "hi"})).unwrap();
        match read(&mut Cursor::new(buf)).unwrap().unwrap() {
            Inbound::Notification { method, params } => {
                assert_eq!(method, "session/messageDelta");
                assert_eq!(params, json!({"text": "hi"}));
            }
            _ => panic!("expected a notification"),
        }
    }

    #[test]
    fn response_round_trips_both_outcomes() {
        let mut buf = Vec::new();
        write_response(&mut buf, 1, Ok(json!("done"))).unwrap();
        write_response(&mut buf, 2, Err(RpcError::invalid_params("bad"))).unwrap();
        let mut cur = Cursor::new(buf);

        match read(&mut cur).unwrap().unwrap() {
            Inbound::Response { id, outcome } => {
                assert_eq!(id, 1);
                assert_eq!(outcome.unwrap(), json!("done"));
            }
            _ => panic!("expected a response"),
        }
        match read(&mut cur).unwrap().unwrap() {
            Inbound::Response { id, outcome } => {
                assert_eq!(id, 2);
                assert_eq!(outcome.unwrap_err().code, crate::codes::INVALID_PARAMS);
            }
            _ => panic!("expected a response"),
        }
    }

    #[test]
    fn blank_lines_are_skipped_and_eof_is_none() {
        let mut cur = Cursor::new(b"\n\n".to_vec());
        assert!(read(&mut cur).unwrap().is_none());
    }
}
