//! Protocol behavior against an in-memory peer playing the app-server.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use t3rs_provider_codex::app_server::client::ClientOptions;
use t3rs_provider_codex::app_server::protocol::{Protocol, ProtocolOptions};
use t3rs_provider_codex::app_server::{AppServerError, CodexAppServerClient, SpawnOptions};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::Notify;

struct Peer {
    lines: tokio::io::Lines<BufReader<DuplexStream>>,
    writer: DuplexStream,
}

impl Peer {
    async fn read(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(5), self.lines.next_line())
            .await
            .expect("peer read timed out")
            .unwrap()
            .expect("client closed its output");
        serde_json::from_str(&line).unwrap()
    }

    async fn write(&mut self, message: Value) {
        self.writer
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }
}

fn pipes() -> (DuplexStream, DuplexStream, Peer) {
    let (client_in, peer_out) = tokio::io::duplex(1 << 16);
    let (peer_in, client_out) = tokio::io::duplex(1 << 16);
    let peer = Peer {
        lines: BufReader::new(peer_in).lines(),
        writer: peer_out,
    };
    (client_in, client_out, peer)
}

#[tokio::test]
async fn routes_responses_to_their_requests() {
    let (input, output, mut peer) = pipes();
    let protocol = Arc::new(Protocol::start(input, output, ProtocolOptions::default()));
    let first = tokio::spawn({
        let protocol = Arc::clone(&protocol);
        async move { protocol.request("a", Some(json!({"x": 1}))).await }
    });
    let request_a = peer.read().await;
    assert_eq!(
        request_a,
        json!({"id": 1, "method": "a", "params": {"x": 1}})
    );
    let second = tokio::spawn({
        let protocol = Arc::clone(&protocol);
        async move { protocol.request("b", None).await }
    });
    let request_b = peer.read().await;
    assert_eq!(request_b, json!({"id": 2, "method": "b"}));

    // Answer out of order, with a blank line and CRLF framing mixed in.
    peer.writer
        .write_all(
            b"\n{\"id\":2,\"error\":{\"code\":-32600,\"message\":\"nope\",\"data\":[1]}}\r\n",
        )
        .await
        .unwrap();
    peer.write(json!({"id": 1, "result": {"ok": true}})).await;

    assert_eq!(first.await.unwrap().unwrap(), json!({"ok": true}));
    let error = second.await.unwrap().unwrap_err();
    let request_error = error.as_request_error().expect("request error");
    assert_eq!(request_error.code, -32600);
    assert_eq!(request_error.error_message, "nope");
    assert_eq!(request_error.data, Some(json!([1])));
    assert_eq!(request_error.method.as_deref(), Some("b"));
    assert_eq!(request_error.request_id.as_deref(), Some("2"));
}

#[tokio::test]
async fn end_of_input_fails_pending_and_later_requests() {
    let (input, output, mut peer) = pipes();
    let terminations = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&terminations);
    let protocol = Arc::new(Protocol::start(
        input,
        output,
        ProtocolOptions {
            on_termination: Some(Arc::new(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            })),
            ..ProtocolOptions::default()
        },
    ));
    let pending = tokio::spawn({
        let protocol = Arc::clone(&protocol);
        async move { protocol.request("slow", None).await }
    });
    peer.read().await;
    drop(peer.writer);
    assert!(matches!(
        pending.await.unwrap(),
        Err(AppServerError::InputStreamEnded)
    ));
    assert!(matches!(
        protocol.request("late", None).await,
        Err(AppServerError::InputStreamEnded)
    ));
    assert!(matches!(
        protocol.terminated().await,
        AppServerError::InputStreamEnded
    ));
    assert_eq!(terminations.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unroutable_and_oversized_messages_terminate() {
    let (input, output, mut peer) = pipes();
    let protocol = Protocol::start(input, output, ProtocolOptions::default());
    peer.write(json!({"id": true, "method": "x"})).await;
    match protocol.terminated().await {
        AppServerError::ProtocolParse(error) => {
            assert_eq!(error.present_fields, vec!["id", "method"]);
            assert_eq!(error.method.as_deref(), Some("x"));
        }
        other => panic!("unexpected {other:?}"),
    }

    let (input, output, mut peer) = pipes();
    let protocol = Protocol::start(
        input,
        output,
        ProtocolOptions {
            max_incoming_message_bytes: Some(16),
            ..ProtocolOptions::default()
        },
    );
    peer.writer.write_all(&[b'x'; 64]).await.unwrap();
    match protocol.terminated().await {
        AppServerError::Transport { cause, .. } => {
            assert_eq!(cause, "Incoming message exceeded 16 bytes.")
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn client_dispatches_requests_and_ordered_notifications() {
    let (input, output, mut peer) = pipes();
    let client = CodexAppServerClient::from_streams(input, output, ClientOptions::default());
    let seen = Arc::new(Mutex::new(Vec::<i64>::new()));
    let done = Arc::new(Notify::new());
    {
        let seen = Arc::clone(&seen);
        let done = Arc::clone(&done);
        client.handle_server_notification("tick", move |payload: Value| {
            let seen = Arc::clone(&seen);
            let done = Arc::clone(&done);
            async move {
                let n = payload["n"].as_i64().unwrap();
                // Later notifications must wait for earlier handlers.
                if n == 0 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                seen.lock().unwrap().push(n);
                if n == 2 {
                    done.notify_one();
                }
            }
        });
    }
    client.handle_server_request("echo", |payload: Value| async move {
        Ok::<_, AppServerError>(json!({ "echo": payload }))
    });
    client.handle_server_request("typed", |payload: (String,)| async move {
        Ok::<_, AppServerError>(payload.0)
    });
    client.handle_server_request("panics", |_: Value| async move {
        if true {
            panic!("handler bug");
        }
        Ok::<_, AppServerError>(Value::Null)
    });

    for n in 0..3 {
        peer.write(json!({"method": "tick", "params": {"n": n}}))
            .await;
    }
    done.notified().await;
    assert_eq!(*seen.lock().unwrap(), vec![0, 1, 2]);

    peer.write(json!({"id": "r1", "method": "echo", "params": {"a": 1}}))
        .await;
    assert_eq!(
        peer.read().await,
        json!({"id": "r1", "result": {"echo": {"a": 1}}})
    );
    peer.write(json!({"id": 7, "method": "missing"})).await;
    assert_eq!(
        peer.read().await,
        json!({"id": 7, "error": {"code": -32601, "message": "Method not found: missing"}})
    );
    peer.write(json!({"id": 8, "method": "typed", "params": {"bad": 1}}))
        .await;
    let invalid = peer.read().await;
    assert_eq!(invalid["error"]["code"], -32602);
    assert_eq!(
        invalid["error"]["message"],
        "Invalid payload for method 'typed' during 'decode-payload'"
    );
    peer.write(json!({"id": 9, "method": "panics"})).await;
    assert_eq!(
        peer.read().await,
        json!({"id": 9, "error": {"code": -32603, "message": "Internal error"}})
    );
}

#[tokio::test]
async fn resolved_server_requests_release_their_handler() {
    let (input, output, mut peer) = pipes();
    let client = CodexAppServerClient::from_streams(input, output, ClientOptions::default());
    let started = Arc::new(AtomicUsize::new(0));
    {
        let started = Arc::clone(&started);
        client.handle_server_request("wait", move |_: Value| {
            started.fetch_add(1, Ordering::SeqCst);
            async move {
                std::future::pending::<()>().await;
                Ok::<_, AppServerError>(Value::Null)
            }
        });
    }
    client.handle_server_request("ping", |_: Value| async move {
        Ok::<_, AppServerError>(json!("pong"))
    });
    // Fill every handler slot; the next request is refused as overloaded.
    for id in 0..32 {
        peer.write(json!({"id": id, "method": "wait"})).await;
    }
    peer.write(json!({"id": 100, "method": "ping"})).await;
    let refused = peer.read().await;
    assert_eq!(refused["id"], 100);
    assert_eq!(refused["error"]["code"], -32001);

    peer.write(json!({"method": "serverRequest/resolved", "params": {"requestId": 3}}))
        .await;
    peer.write(json!({"id": 101, "method": "ping"})).await;
    assert_eq!(peer.read().await, json!({"id": 101, "result": "pong"}));
    assert_eq!(started.load(Ordering::SeqCst), 32);
}

#[cfg(unix)]
#[tokio::test]
async fn spawned_process_exit_reports_code_and_stderr() {
    let mut client = CodexAppServerClient::spawn(
        &SpawnOptions {
            command: "sh".into(),
            args: vec![
                "-c".into(),
                "read line; echo 'error: config is broken' >&2; exit 3".into(),
            ],
            ..SpawnOptions::default()
        },
        ClientOptions::default(),
    )
    .unwrap();
    let error = client.request_value("initialize", None).await.unwrap_err();
    match &error {
        AppServerError::ProcessExited { code, stderr, .. } => {
            assert_eq!(*code, Some(3));
            assert_eq!(stderr.as_deref(), Some("error: config is broken"));
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(
        error.to_string(),
        "Codex App Server process exited with code 3: error: config is broken"
    );
    client.shutdown().await;

    let missing = CodexAppServerClient::spawn(
        &SpawnOptions {
            command: "/nonexistent/codex-binary".into(),
            args: vec!["app-server".into()],
            ..SpawnOptions::default()
        },
        ClientOptions::default(),
    );
    match missing {
        Err(error @ AppServerError::Spawn { .. }) => assert_eq!(
            error.to_string(),
            "Failed to spawn Codex App Server process for command: /nonexistent/codex-binary app-server"
        ),
        _ => panic!("expected spawn failure"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn spawned_process_round_trips_requests() {
    // A tiny shell app-server: answers every request with its own id.
    let script = r#"while IFS= read -r line; do id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p'); printf '{"id":%s,"result":{"userAgent":"codex/0.200.0"}}\n' "$id"; done"#;
    let mut client = CodexAppServerClient::spawn(
        &SpawnOptions {
            command: "sh".into(),
            args: vec!["-c".into(), script.into()],
            ..SpawnOptions::default()
        },
        ClientOptions::default(),
    )
    .unwrap();
    let response = client
        .request_value("initialize", Some(json!({})))
        .await
        .unwrap();
    assert_eq!(response, json!({"userAgent": "codex/0.200.0"}));
    client.shutdown().await;
    assert!(client.termination_failure().is_some());
}
