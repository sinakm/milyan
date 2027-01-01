//! The wire format: what each message looks like as JSON.

use milyan_toolbox_protocol::{Bytes, Op, Outcome, PROTOCOL_VERSION, Request, Response};
use serde_json::json;

#[test]
fn exec_request_has_a_stable_shape() {
    let request = Request {
        id: 7,
        op: Op::Exec {
            argv: vec!["sh".into(), "-c".into(), "ls".into()],
            cwd: Some("/work".into()),
            env: vec![("LANG".into(), "C".into())],
            timeout_ms: Some(30_000),
        },
    };
    assert_eq!(
        serde_json::to_value(&request).expect("serialises"),
        json!({
            "id": 7,
            "op": {
                "type": "exec",
                "argv": ["sh", "-c", "ls"],
                "cwd": "/work",
                "env": [["LANG", "C"]],
                "timeoutMs": 30000
            }
        })
    );
}

#[test]
fn every_request_survives_a_round_trip() {
    let ops = [
        Op::Hello,
        Op::Read {
            path: "src/main.rs".into(),
        },
        Op::Write {
            path: "a.bin".into(),
            content: Bytes(vec![0, 159, 255, b'\n']),
        },
        Op::Exec {
            argv: vec!["true".into()],
            cwd: None,
            env: vec![],
            timeout_ms: None,
        },
        Op::StopAll,
    ];
    for (id, op) in ops.into_iter().enumerate() {
        let request = Request { id: id as u64, op };
        let line = serde_json::to_string(&request).expect("serialises");
        assert!(!line.contains('\n'), "one message is one line");
        let back: Request = serde_json::from_str(&line).expect("parses");
        assert_eq!(back, request);
    }
}

#[test]
fn every_response_survives_a_round_trip() {
    let outcomes = [
        Outcome::Hello {
            protocol_version: PROTOCOL_VERSION,
        },
        Outcome::File {
            content: Bytes(b"line one\nline two".to_vec()),
        },
        Outcome::Written,
        Outcome::TooLarge,
        Outcome::Stopped,
        Outcome::Exec {
            exit_code: 1,
            stdout: String::new(),
            stderr: "boom".into(),
            timed_out: false,
        },
        Outcome::Failed {
            message: "no such file".into(),
        },
    ];
    for (id, outcome) in outcomes.into_iter().enumerate() {
        let response = Response {
            id: id as u64,
            outcome,
        };
        let line = serde_json::to_string(&response).expect("serialises");
        assert!(!line.contains('\n'), "one message is one line");
        let back: Response = serde_json::from_str(&line).expect("parses");
        assert_eq!(back, response);
    }
}

#[test]
fn unknown_operation_is_refused() {
    let err = serde_json::from_str::<Request>(r#"{"id":1,"op":{"type":"format_disk"}}"#);
    assert!(err.is_err());
}

#[test]
fn unknown_field_is_refused() {
    let err = serde_json::from_str::<Request>(
        r#"{"id":1,"op":{"type":"read","path":"a.txt","followSymlinks":true}}"#,
    );
    assert!(err.is_err());
}

#[test]
fn file_contents_travel_as_base64() {
    let request = Request {
        id: 1,
        op: Op::Write {
            path: "a.txt".into(),
            content: Bytes(b"hi\n".to_vec()),
        },
    };
    assert_eq!(
        serde_json::to_value(&request).expect("serialises"),
        json!({"id": 1, "op": {"type": "write", "path": "a.txt", "content": "aGkK"}})
    );
    let bad = serde_json::from_str::<Request>(
        r#"{"id":1,"op":{"type":"write","path":"a.txt","content":"not base64!"}}"#,
    );
    assert!(bad.is_err());
}
