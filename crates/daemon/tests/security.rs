use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fake_usbd::backend::mock::MockBackend;
use fake_usbd::engine::{self, EngineConfig};
use fake_usbd::server::{self, ServerConfig};
use fake_usbd_protocol::{
    ClientMessage, ClientRole, ErrorCode, MAX_PRE_AUTH_MESSAGE_BYTES, PROTOCOL_VERSION,
    ServerMessage,
};
use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

struct TestServer {
    addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server_task: tokio::task::JoinHandle<()>,
    engine_task: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn start(auth_token: Option<&str>) -> Self {
        let (backend, _mock) = MockBackend::with_musb_hdrc();
        let (handles, engine_task) = engine::spawn(EngineConfig {
            backend: Arc::new(backend),
            default_udc_driver: None,
            default_udc_device: None,
            startup_profile: None,
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let config = ServerConfig {
            auth_token: auth_token.map(str::to_owned),
            engine: handles,
        };
        let server_task = tokio::spawn(async move {
            let _ = server::serve(listener, config, async {
                let _ = shutdown_rx.await;
            })
            .await;
        });
        Self {
            addr,
            shutdown_tx: Some(shutdown_tx),
            server_task,
            engine_task,
        }
    }

    async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.server_task.await;
        let _ = self.engine_task.await;
    }

    fn url(&self) -> String {
        format!("ws://{}", self.addr)
    }
}

async fn connect_ws(addr: SocketAddr) -> WebSocketStream<MaybeTlsStream<TcpStream>> {
    let url = format!("ws://{addr}");
    let (ws, _) = connect_async(url).await.expect("ws connect");
    ws
}

async fn recv_json(ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>) -> ServerMessage {
    let timeout = Duration::from_secs(3);
    let msg = tokio::time::timeout(timeout, ws.next())
        .await
        .expect("timed out waiting for WS message")
        .expect("stream ended")
        .expect("WS error");
    match msg {
        Message::Text(text) => serde_json::from_str(&text).expect("parse ServerMessage"),
        other => panic!("expected text frame, got {other:?}"),
    }
}

async fn send_json(ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>, msg: &ClientMessage) {
    let json = serde_json::to_string(msg).expect("serialize ClientMessage");
    ws.send(Message::Text(json.into())).await.expect("send text");
}

#[tokio::test]
async fn origin_header_rejected_with_403_when_unauthenticated_but_allowed_with_token() {
    let srv_no_auth = TestServer::start(None).await;
    let mut req = srv_no_auth.url().into_client_request().unwrap();
    req.headers_mut()
        .insert("Origin", "http://evil.example".parse().unwrap());
    let err = connect_async(req).await.expect_err("expected HTTP 403");
    match err {
        WsError::Http(resp) => assert_eq!(resp.status(), StatusCode::FORBIDDEN),
        other => panic!("expected HTTP 403 error, got {other:?}"),
    }
    srv_no_auth.shutdown().await;

    let srv_auth = TestServer::start(Some("secret-token")).await;
    let mut req = srv_auth.url().into_client_request().unwrap();
    req.headers_mut()
        .insert("Origin", "http://app.example".parse().unwrap());
    let (mut ws, _) = connect_async(req).await.expect("origin allowed with auth");
    send_json(
        &mut ws,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: Some("secret-token".to_owned()),
            read_only: true,
            observe: None,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Welcome {
            auth_required: true,
            role: ClientRole::Observer,
            ..
        }
    ));
    srv_auth.shutdown().await;
}

#[tokio::test]
async fn auth_checked_before_version_and_empty_token_ignored_when_disabled() {
    let srv = TestServer::start(Some("good-token")).await;

    // Missing token + wrong version => AuthRequired
    let mut ws = connect_ws(srv.addr).await;
    send_json(
        &mut ws,
        &ClientMessage::Hello {
            protocol_version: 99,
            token: None,
            read_only: true,
            observe: None,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Error {
            code: ErrorCode::AuthRequired,
            ..
        }
    ));

    // Wrong token + wrong version => AuthFailed
    let mut ws = connect_ws(srv.addr).await;
    send_json(
        &mut ws,
        &ClientMessage::Hello {
            protocol_version: 99,
            token: Some("wrong-token".to_owned()),
            read_only: true,
            observe: None,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Error {
            code: ErrorCode::AuthFailed,
            ..
        }
    ));

    // Valid token + wrong version => VersionMismatch
    let mut ws = connect_ws(srv.addr).await;
    send_json(
        &mut ws,
        &ClientMessage::Hello {
            protocol_version: 99,
            token: Some("good-token".to_owned()),
            read_only: true,
            observe: None,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Error {
            code: ErrorCode::VersionMismatch,
            ..
        }
    ));
    srv.shutdown().await;

    // Auth disabled ignores Some("")
    let srv = TestServer::start(None).await;
    let mut ws = connect_ws(srv.addr).await;
    send_json(
        &mut ws,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: Some(String::new()),
            read_only: false,
            observe: None,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Welcome {
            auth_required: false,
            role: ClientRole::Controller,
            ..
        }
    ));
    // Duplicate Hello while active returns InvalidRequest and keeps session alive.
    send_json(
        &mut ws,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: None,
            read_only: false,
            observe: None,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));
    send_json(
        &mut ws,
        &ClientMessage::GetStatus {
            request_id: Some(1),
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Status {
            request_id: Some(1),
            ..
        }
    ));
    srv.shutdown().await;
}

#[tokio::test]
async fn pre_auth_rejects_oversized_text_binary_and_flushes_pings() {
    let srv = TestServer::start(None).await;

    // > 4 KiB text => PayloadTooLarge
    let mut ws = connect_ws(srv.addr).await;
    let huge = "a".repeat(MAX_PRE_AUTH_MESSAGE_BYTES + 1);
    ws.send(Message::Text(huge.into())).await.unwrap();
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Error {
            code: ErrorCode::PayloadTooLarge,
            ..
        }
    ));

    // Binary <= 4 KiB => InvalidRequest
    let mut ws = connect_ws(srv.addr).await;
    ws.send(Message::Binary(vec![1, 2, 3, 4].into()))
        .await
        .unwrap();
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));

    // Non-Hello valid JSON => AuthRequired
    let mut ws = connect_ws(srv.addr).await;
    send_json(
        &mut ws,
        &ClientMessage::GetStatus {
            request_id: Some(1),
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Error {
            code: ErrorCode::AuthRequired,
            ..
        }
    ));

    // Ping/Pong flushing during pre-auth Hello wait
    let mut ws = connect_ws(srv.addr).await;
    ws.send(Message::Ping(b"hi".to_vec().into())).await.unwrap();
    let pong = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .expect("pong timeout")
        .expect("stream open")
        .expect("ws ok");
    match pong {
        Message::Pong(data) => assert_eq!(data.as_ref(), b"hi"),
        other => panic!("expected Pong, got {other:?}"),
    }
    send_json(
        &mut ws,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: None,
            read_only: true,
            observe: None,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Welcome { .. }
    ));

    srv.shutdown().await;
}

#[tokio::test]
async fn pre_auth_per_ip_cap_drops_third_concurrent_connection() {
    let srv = TestServer::start(None).await;

    // Two raw TCP connections held before upgrading occupy both IP permits for 127.0.0.1.
    let _c1 = TcpStream::connect(srv.addr).await.unwrap();
    let _c2 = TcpStream::connect(srv.addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Third connection should be dropped immediately without an HTTP 101/503 reply.
    let res = tokio::time::timeout(Duration::from_secs(2), connect_async(srv.url())).await;
    assert!(res.expect("should fail fast").is_err());

    srv.shutdown().await;
}

#[tokio::test]
async fn pre_auth_deadline_closes_stalled_handshake_within_five_seconds() {
    let srv = TestServer::start(None).await;
    let start = Instant::now();
    let mut ws = connect_ws(srv.addr).await;

    let closed = tokio::time::timeout(Duration::from_secs(7), async {
        while let Some(msg) = ws.next().await {
            if matches!(msg, Ok(Message::Close(_)) | Err(_)) {
                return true;
            }
        }
        true
    })
    .await
    .expect("server must close idle pre-auth client");
    assert!(closed);
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_secs(4) && elapsed <= Duration::from_secs(7));

    srv.shutdown().await;
}
