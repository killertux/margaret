//! Tool-protocol test: spawn the real `tool-fs` binary and drive it over stdio
//! using the **synchronous** `frame` client — `initialize`, `tools/list`,
//! `tools/call` — exactly as the TUI talks to the agent. No async runtime.

use std::io::BufReader;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use margaret_protocol::{
    InitializeParams, InitializeResult, PROTOCOL_VERSION, PeerInfo, methods,
    tools::{CallParams, CallResult, ListResult},
};
use margaret_rpc::frame;

/// A spawned tool server plus its stdio, with a request-id counter.
struct Server {
    child: Child,
    reader: BufReader<ChildStdout>,
    stdin: ChildStdin,
    next_id: i64,
}

impl Server {
    /// Spawn `tool-fs` and complete the `initialize` handshake.
    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_margaret-tool-fs"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn tool-fs");
        let reader = BufReader::new(child.stdout.take().unwrap());
        let stdin = child.stdin.take().unwrap();
        let mut server = Self {
            child,
            reader,
            stdin,
            next_id: 1,
        };

        let params = serde_json::to_value(InitializeParams {
            protocol_version: PROTOCOL_VERSION.to_string(),
            client_info: PeerInfo {
                name: "test".to_string(),
                version: "0.0.0".to_string(),
            },
            capabilities: Default::default(),
        })
        .unwrap();
        let init: InitializeResult =
            serde_json::from_value(server.request(methods::INITIALIZE, params)).unwrap();
        assert_eq!(init.server_info.name, "margaret-tool-fs");
        server
    }

    /// Send a request and block until its response, returning the result value.
    fn request(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let id = self.next_id;
        self.next_id += 1;
        frame::write_request(&mut self.stdin, id, method, params).expect("write request");
        loop {
            match frame::read(&mut self.reader)
                .expect("read")
                .expect("frame before EOF")
            {
                frame::Inbound::Response { id: rid, outcome } if rid == id => {
                    return outcome.expect("rpc error");
                }
                _ => continue,
            }
        }
    }

    fn list(&mut self) -> ListResult {
        serde_json::from_value(self.request(methods::tools::LIST, serde_json::json!({}))).unwrap()
    }

    fn call(&mut self, name: &str, arguments: serde_json::Value) -> CallResult {
        let params = serde_json::to_value(CallParams {
            name: name.to_string(),
            arguments,
        })
        .unwrap();
        serde_json::from_value(self.request(methods::tools::CALL, params)).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn rejects_a_mismatched_protocol_version() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_margaret-tool-fs"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn tool-fs");
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut stdin = child.stdin.take().unwrap();

    let params = serde_json::to_value(InitializeParams {
        protocol_version: "9.9.9".to_string(), // deliberately incompatible
        client_info: PeerInfo {
            name: "test".to_string(),
            version: "0.0.0".to_string(),
        },
        capabilities: Default::default(),
    })
    .unwrap();
    frame::write_request(&mut stdin, 1, methods::INITIALIZE, params).expect("write request");

    match frame::read(&mut reader).unwrap().unwrap() {
        frame::Inbound::Response { id, outcome } => {
            assert_eq!(id, 1);
            let err = outcome.expect_err("mismatched version must be rejected");
            assert_eq!(err.code, margaret_rpc::codes::INVALID_PARAMS);
        }
        _ => panic!("expected a response"),
    }

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn lists_tools_with_schemas() {
    let mut server = Server::start();
    let list = server.list();

    let names: Vec<&str> = list.tools.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains(&"read_file"));
    assert!(names.contains(&"write_file"));
    assert!(names.contains(&"edit_file"));
    assert!(names.contains(&"list_dir"));

    // The generated schema should describe the `path` argument.
    let read = list.tools.iter().find(|t| t.name == "read_file").unwrap();
    let props = read
        .input_schema
        .get("properties")
        .expect("schema has properties");
    assert!(
        props.get("path").is_some(),
        "read_file schema describes `path`"
    );
}

#[test]
fn write_read_edit_round_trip() {
    let mut server = Server::start();
    let path = std::env::temp_dir().join("margaret_tool_fs_roundtrip.txt");
    let path = path.to_string_lossy().into_owned();

    let wrote = server.call(
        "write_file",
        serde_json::json!({ "path": path, "contents": "hello" }),
    );
    assert!(!wrote.is_error, "write should succeed: {}", wrote.content);

    let read = server.call("read_file", serde_json::json!({ "path": path }));
    assert_eq!(read.content, "hello");

    let edited = server.call(
        "edit_file",
        serde_json::json!({ "path": path, "find": "hello", "replace": "goodbye" }),
    );
    assert!(!edited.is_error, "edit should succeed: {}", edited.content);

    let read = server.call("read_file", serde_json::json!({ "path": path }));
    assert_eq!(read.content, "goodbye");

    let _ = std::fs::remove_file(&path);
}

#[test]
fn tool_failure_is_a_value_not_a_transport_error() {
    let mut server = Server::start();
    let missing = server.call(
        "read_file",
        serde_json::json!({ "path": "/no/such/file/here.xyz" }),
    );
    assert!(
        missing.is_error,
        "reading a missing file should report is_error"
    );
    assert!(
        !missing.content.is_empty(),
        "error message should be populated"
    );
}
