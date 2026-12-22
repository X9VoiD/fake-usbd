mod common;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::{
    TestHarness, WsClient, bulk_and_int_profile, recv_binary, recv_json, recv_tap_raw,
    recv_tap_until, send_binary, send_json, wait_until,
};
use fake_usbd::backend::mock::{MockBackend, MockCall, MockController};
use fake_usbd::backend::{
    BackendError, EpHandle, EpInfo, GadgetSession, RawUsbEvent, UdcEntry, UsbBackend,
};
use fake_usbd::clock::Clock;
use fake_usbd::engine::{self, CMD_CHANNEL_CAP, EngineConfig};
use fake_usbd::server::{self, OBSERVER_MAX_TOTAL, ServerConfig};
use fake_usbd::tap::{TAP_MAX_SUBSCRIBERS, TAP_QUEUE_CAP};
use fake_usbd_protocol::{
    BinaryFrame, BusEvent, ClientMessage, ClientRole, CommandTapDetail, DisconnectPolicy,
    Ep0Outcome, Ep0ReplyAction, Ep0ReplyKind, Ep0SetupAction, Ep0Source, ErrorCode, HexBytes,
    MAX_TAP_PAYLOAD_BYTES, MAX_TAP_STRING_BYTES, ObserveCategory, ObserveFilter, PROTOCOL_VERSION,
    ServerMessage, TapPayload, USB_DIR_IN, USB_REQ_GET_DESCRIPTOR,
    USB_REQ_SET_CONFIGURATION, UsbSpeed,
};
use futures_util::StreamExt;
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

async fn assert_no_tap_for(ws: &mut WsClient, dur: Duration) {
    let res = tokio::time::timeout(dur, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    let parsed: ServerMessage = serde_json::from_str(&text).expect("parse JSON");
                    if matches!(parsed, ServerMessage::Tap { .. }) {
                        return Some(parsed);
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(other)) => panic!("unexpected non-text frame while waiting: {other:?}"),
                Some(Err(err)) => panic!("unexpected websocket error while waiting: {err}"),
                None => panic!("observer stream closed unexpectedly while waiting"),
            }
        }
    })
    .await;
    if let Ok(Some(msg)) = res {
        panic!("unexpected tap message received by plain observer: {msg:?}");
    }
}

async fn start_auth_server(token: &str) -> (std::net::SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>) {
    let (backend, _mock) = MockBackend::with_musb_hdrc();
    let (handles, engine_task) = engine::spawn(EngineConfig {
        backend: Arc::new(backend),
        default_udc_driver: None,
        default_udc_device: None,
        startup_profile: None,
        clock: Clock::real(),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let config = ServerConfig {
        auth_token: Some(token.to_owned()),
        engine: handles,
        clock: Clock::real(),
        pre_auth_active: None,
    };
    let server_task = tokio::spawn(async move {
        let _ = server::serve(listener, config, async {
            let _ = shutdown_rx.await;
        })
        .await;
    });
    (addr, shutdown_tx, server_task, engine_task)
}

async fn attach_and_configure_device(
    ctrl: &mut WsClient,
    mock: &MockController,
    policy: DisconnectPolicy,
) {
    send_json(
        ctrl,
        &ClientMessage::Configure {
            request_id: Some(1),
            profile: bulk_and_int_profile(policy),
            attach: true,
        },
    )
    .await;
    assert!(matches!(
        recv_json(ctrl).await,
        ServerMessage::Configured {
            request_id: Some(1),
            ..
        }
    ));

    mock.inject_event(RawUsbEvent::Connect).unwrap();
    assert!(matches!(
        recv_json(ctrl).await,
        ServerMessage::UsbEvent {
            event: BusEvent::Connect { .. }
        }
    ));

    mock.inject_event(RawUsbEvent::Control(MockController::control_setup(
        0x00,
        USB_REQ_SET_CONFIGURATION,
        1,
        0,
        0,
    )))
    .unwrap();
    assert!(matches!(
        recv_json(ctrl).await,
        ServerMessage::UsbEvent {
            event: BusEvent::SetConfiguration { value: 1 }
        }
    ));
    wait_until("ep_enable for config 1", || {
        mock.calls()
            .iter()
            .filter(|c| matches!(c, MockCall::EpEnable { .. }))
            .count()
            >= 4
    })
    .await;
    wait_until("SET_CONFIGURATION(1) EP0 status stage complete", || {
        mock.ep0_pending() == (false, false) && !mock.ep0_in_flight()
    })
    .await;
}

fn find_ep_handle(mock: &MockController, ep_addr: u8) -> fake_usbd::backend::EpHandle {
    mock.calls()
        .into_iter()
        .find_map(|call| match call {
            MockCall::EpEnable { desc_9b, handle } if desc_9b[2] == ep_addr => Some(handle),
            _ => None,
        })
        .expect("endpoint handle enabled")
}

#[tokio::test]
async fn auth_checked_before_observe_and_controller_observe_rejected() {
    let secret = "super-secret-tap-token";
    let (addr, shutdown_tx, server_task, engine_task) = start_auth_server(secret).await;
    let url = format!("ws://{addr}");

    // Missing token + controller observe => AuthRequired
    let (mut ws, _) = connect_async(&url).await.unwrap();
    send_json(
        &mut ws,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: None,
            read_only: false,
            observe: Some(ObserveFilter::default()),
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

    // Wrong token + controller observe => AuthFailed
    let (mut ws, _) = connect_async(&url).await.unwrap();
    send_json(
        &mut ws,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: Some("bad-token".to_owned()),
            read_only: false,
            observe: Some(ObserveFilter::default()),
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

    // Valid token + wrong version + controller observe => VersionMismatch
    let (mut ws, _) = connect_async(&url).await.unwrap();
    send_json(
        &mut ws,
        &ClientMessage::Hello {
            protocol_version: 99,
            token: Some(secret.to_owned()),
            read_only: false,
            observe: Some(ObserveFilter::default()),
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

    // Valid token + valid version + read_only: false + observe: Some(_) => InvalidRequest
    let (mut ws, _) = connect_async(&url).await.unwrap();
    send_json(
        &mut ws,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: Some(secret.to_owned()),
            read_only: false,
            observe: Some(ObserveFilter::default()),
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

    // Valid observer connects, verifies hello/token never appear in tap stream.
    let (mut obs, _) = connect_async(&url).await.unwrap();
    send_json(
        &mut obs,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: Some(secret.to_owned()),
            read_only: true,
            observe: Some(ObserveFilter::default()),
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut obs).await,
        ServerMessage::Welcome {
            role: ClientRole::Observer,
            ..
        }
    ));

    let (mut ctrl, _) = connect_async(&url).await.unwrap();
    send_json(
        &mut ctrl,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: Some(secret.to_owned()),
            read_only: false,
            observe: None,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ctrl).await,
        ServerMessage::Welcome {
            role: ClientRole::Controller,
            ..
        }
    ));

    send_json(
        &mut ctrl,
        &ClientMessage::Detach {
            request_id: Some(7),
        },
    )
    .await;
    let (raw, rec) = recv_tap_raw(&mut obs).await;
    assert!(!raw.contains(secret));
    assert!(!raw.contains("\"hello\""));
    assert!(matches!(
        rec.payload,
        TapPayload::Command {
            ref command,
            request_id: Some(7),
            ..
        } if command == "detach"
    ));

    let _ = shutdown_tx.send(());
    let _ = server_task.await;
    let _ = engine_task.await;
}

#[tokio::test]
async fn tap_subscriber_cap_reserves_two_plain_observer_slots() {
    assert_eq!(TAP_MAX_SUBSCRIBERS, 6);
    assert_eq!(OBSERVER_MAX_TOTAL, 8);

    let harness = TestHarness::start_musb().await;
    let mut tap_clients = Vec::new();
    for _ in 0..TAP_MAX_SUBSCRIBERS {
        let (ws, welcome) = harness
            .connect_observer_with_filter(ObserveFilter::default())
            .await;
        assert!(matches!(
            welcome,
            ServerMessage::Welcome {
                role: ClientRole::Observer,
                ..
            }
        ));
        tap_clients.push(ws);
    }
    assert_eq!(harness.handles.tap.subscriber_count(), TAP_MAX_SUBSCRIBERS);

    // 7th tapping observer fails with Busy.
    let (mut extra_tap, _) = connect_async(format!("ws://{}", harness.addr))
        .await
        .unwrap();
    send_json(
        &mut extra_tap,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: None,
            read_only: true,
            observe: Some(ObserveFilter::default()),
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut extra_tap).await,
        ServerMessage::Error {
            code: ErrorCode::Busy,
            ..
        }
    ));

    // Remaining 2 slots stay open for plain observers.
    let (mut plain1, w1) = harness.connect_observer().await;
    let (mut plain2, w2) = harness.connect_observer().await;
    assert!(matches!(w1, ServerMessage::Welcome { .. }));
    assert!(matches!(w2, ServerMessage::Welcome { .. }));

    send_json(
        &mut plain1,
        &ClientMessage::GetStatus {
            request_id: Some(11),
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut plain1).await,
        ServerMessage::Status {
            request_id: Some(11),
            ..
        }
    ));
    send_json(
        &mut plain2,
        &ClientMessage::ListUdcs {
            request_id: Some(12),
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut plain2).await,
        ServerMessage::Udcs {
            request_id: Some(12),
            ..
        }
    ));

    // 9th total observer fails with Busy.
    let (mut ninth, _) = connect_async(format!("ws://{}", harness.addr))
        .await
        .unwrap();
    send_json(
        &mut ninth,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: None,
            read_only: true,
            observe: None,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ninth).await,
        ServerMessage::Error {
            code: ErrorCode::Busy,
            ..
        }
    ));

    // Dropping one tap subscriber releases its slot.
    drop(tap_clients.pop());
    wait_until("subscriber count drops to 5", || {
        harness.handles.tap.subscriber_count() == TAP_MAX_SUBSCRIBERS - 1
    })
    .await;
    let (ws_new, welcome) = harness
        .connect_observer_with_filter(ObserveFilter::default())
        .await;
    assert!(matches!(welcome, ServerMessage::Welcome { .. }));
    tap_clients.push(ws_new);

    drop(tap_clients);
    drop(plain1);
    drop(plain2);
    wait_until("subscriber count returns to 0", || {
        harness.handles.tap.subscriber_count() == 0
    })
    .await;

    harness.shutdown().await;
}

#[tokio::test]
async fn plain_observer_gets_no_tap_and_tapping_observer_keeps_readonly_rpc() {
    let harness = TestHarness::start_musb().await;
    let (mut plain, _) = harness.connect_observer().await;
    let (mut tap, _) = harness
        .connect_observer_with_filter(ObserveFilter::default())
        .await;
    let (mut ctrl, _) = harness.connect_controller().await;

    // Observing client can call get_status and list_udcs, but mutating commands fail.
    send_json(
        &mut tap,
        &ClientMessage::GetStatus {
            request_id: Some(1),
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut tap).await,
        ServerMessage::Status {
            request_id: Some(1),
            ..
        }
    ));
    send_json(
        &mut tap,
        &ClientMessage::ListUdcs {
            request_id: Some(2),
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut tap).await,
        ServerMessage::Udcs {
            request_id: Some(2),
            ..
        }
    ));
    send_json(
        &mut tap,
        &ClientMessage::Detach {
            request_id: Some(3),
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut tap).await,
        ServerMessage::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));

    // Trigger control traffic; tap sees it, plain observer receives zero tap frames.
    send_json(
        &mut ctrl,
        &ClientMessage::Detach {
            request_id: Some(10),
        },
    )
    .await;
    let _ = recv_json(&mut ctrl).await;
    let _ = recv_tap_until(&mut tap, |r| {
        matches!(
            &r.payload,
            TapPayload::CommandResult { command, request_id: Some(10), ok: true, .. }
                if command == "detach"
        )
    })
    .await;
    assert_no_tap_for(&mut plain, Duration::from_millis(120)).await;

    // ListUdcs / GetStatus on controller never emit Command tap records.
    send_json(
        &mut ctrl,
        &ClientMessage::GetStatus {
            request_id: Some(11),
        },
    )
    .await;
    let _ = recv_json(&mut ctrl).await;
    send_json(
        &mut ctrl,
        &ClientMessage::ListUdcs {
            request_id: Some(12),
        },
    )
    .await;
    let _ = recv_json(&mut ctrl).await;
    // Emit a synchronous sentinel directly into the tap after both replies returned;
    // any unexpected Command tap record from GetStatus/ListUdcs must precede it.
    harness.handles.tap.emit_ep_out(0x02, &[]);
    let (_, sentinel) = recv_tap_raw(&mut tap).await;
    assert!(
        matches!(&sentinel.payload, TapPayload::EpOutData { ep_addr: 0x02, .. }),
        "GetStatus/ListUdcs must not emit Command tap records, got {:?}",
        sentinel.payload
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn captures_ep0_builtin_forward_reply_fallback_stale_and_deferred_dropped() {
    let harness = TestHarness::start_musb().await;
    let (mut obs, _) = harness
        .connect_observer_with_filter(ObserveFilter::default())
        .await;
    let (mut ctrl, _) = harness.connect_controller().await;
    attach_and_configure_device(&mut ctrl, &harness.mock, DisconnectPolicy::KeepAttached).await;

    // Built-in GET_DESCRIPTOR (device)
    let get_desc = MockController::control_setup(USB_DIR_IN, USB_REQ_GET_DESCRIPTOR, 0x0100, 0, 18);
    harness
        .mock
        .inject_event(RawUsbEvent::Control(get_desc))
        .unwrap();
    let setup_rec = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::Ep0Setup { setup, source: Ep0Source::Builtin, action: Ep0SetupAction::WriteIn, .. }
                if *setup == get_desc
        )
    })
    .await;
    let TapPayload::Ep0Setup { tx_id: desc_tx, .. } = setup_rec.payload else {
        unreachable!();
    };
    let complete_rec = recv_tap_until(&mut obs, |r| {
        matches!(&r.payload, TapPayload::Ep0Complete { tx_id, .. } if *tx_id == desc_tx)
    })
    .await;
    match complete_rec.payload {
        TapPayload::Ep0Complete {
            outcome: Ep0Outcome::Written,
            data,
            data_len,
            truncated,
            ..
        } => {
            assert_eq!(data_len, 18);
            assert_eq!(data.len(), 18);
            assert!(!truncated);
        }
        other => panic!("expected Written Ep0Complete, got {other:?}"),
    }

    // Forwarded vendor IN request: rejected Ack, then accepted Ep0InData.
    let fwd_in = MockController::control_setup(0xC0, 0x42, 0x0001, 0, 4);
    harness
        .mock
        .inject_event(RawUsbEvent::Control(fwd_in))
        .unwrap();
    let req_id = match recv_binary(&mut ctrl).await {
        BinaryFrame::Ep0Request {
            request_id,
            expect_reply: true,
            ..
        } => request_id,
        other => panic!("expected Ep0Request, got {other:?}"),
    };
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::Ep0Forwarded { request_id, expect_reply: true, .. } if *request_id == req_id
        )
    })
    .await;

    // Uncorrelated reply rejected
    send_json(
        &mut ctrl,
        &ClientMessage::Ep0Response {
            request_id: req_id + 999,
            action: Ep0ReplyAction::Stall,
        },
    )
    .await;
    let _ = recv_json(&mut ctrl).await;
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::Ep0Reply {
                tx_id: None,
                ep_addr: None,
                action: Ep0ReplyKind::Stall,
                accepted: false,
                ..
            }
        )
    })
    .await;

    // Ack on IN request with wLength > 0 rejected
    send_json(
        &mut ctrl,
        &ClientMessage::Ep0Response {
            request_id: req_id,
            action: Ep0ReplyAction::Ack,
        },
    )
    .await;
    let _ = recv_json(&mut ctrl).await;
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::Ep0Reply {
                tx_id: Some(_),
                request_id,
                ep_addr: Some(0x80),
                action: Ep0ReplyKind::Ack,
                accepted: false,
                ..
            } if *request_id == req_id
        )
    })
    .await;

    // Valid Ep0InData accepted and written
    send_binary(
        &mut ctrl,
        &BinaryFrame::Ep0InData {
            request_id: req_id,
            zero: false,
            data: vec![1, 2, 3, 4],
        },
    )
    .await;
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::Ep0Reply {
                request_id,
                action: Ep0ReplyKind::InData,
                accepted: true,
                data_len: 4,
                ..
            } if *request_id == req_id
        )
    })
    .await;
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::Ep0Complete {
                setup,
                outcome: Ep0Outcome::Written,
                data_len: 4,
                ..
            } if *setup == fwd_in
        )
    })
    .await;

    // Forward timeout fallback -> Ep0Source::Fallback + Ep0Outcome::Stalled
    let fwd_timeout = MockController::control_setup(0xC0, 0x43, 0, 0, 2);
    harness
        .mock
        .inject_event(RawUsbEvent::Control(fwd_timeout))
        .unwrap();
    let _ = recv_binary(&mut ctrl).await;
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::Ep0Setup {
                setup,
                source: Ep0Source::Fallback,
                action: Ep0SetupAction::Stall,
                ..
            } if *setup == fwd_timeout
        )
    })
    .await;
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::Ep0Complete {
                setup,
                outcome: Ep0Outcome::Stalled,
                ..
            } if *setup == fwd_timeout
        )
    })
    .await;

    // Ep0 error completion
    harness
        .mock
        .inject_ep0_error(BackendError::Io {
            op: "ep0_write",
            errno: 5,
        });
    harness
        .mock
        .inject_event(RawUsbEvent::Control(get_desc))
        .unwrap();
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::Ep0Complete {
                outcome: Ep0Outcome::Error,
                error: Some(_),
                ..
            }
        )
    })
    .await;

    // Held EP0 + two subsequent setups -> first deferred setup emits DeferredDropped + Stale,
    // and Reset marks primary held EP0 as Stale.
    harness.mock.hold_next_ep0();
    let held_setup = MockController::control_setup(USB_DIR_IN, USB_REQ_GET_DESCRIPTOR, 0x0100, 0, 18);
    let dropped_setup = MockController::control_setup(0x80, 0x06, 0x0200, 0, 9);
    let latest_setup = MockController::control_setup(0x80, 0x06, 0x0300, 0, 4);
    harness
        .mock
        .inject_event(RawUsbEvent::Control(held_setup))
        .unwrap();
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(&r.payload, TapPayload::Ep0Setup { setup, .. } if *setup == held_setup)
    })
    .await;
    wait_until("held EP0 write in flight", || harness.mock.ep0_is_held()).await;
    harness
        .mock
        .inject_event(RawUsbEvent::Control(dropped_setup))
        .unwrap();
    harness
        .mock
        .inject_event(RawUsbEvent::Control(latest_setup))
        .unwrap();
    let dd_rec = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::Ep0Setup {
                setup,
                source: Ep0Source::Unrouted,
                action: Ep0SetupAction::DeferredDropped,
                ..
            } if *setup == dropped_setup
        )
    })
    .await;
    let TapPayload::Ep0Setup { tx_id: dd_tx, .. } = dd_rec.payload else {
        unreachable!();
    };
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::Ep0Complete { tx_id, outcome: Ep0Outcome::Stale, .. } if *tx_id == dd_tx
        )
    })
    .await;

    let vbus_zeros_before = harness
        .mock
        .calls()
        .iter()
        .filter(|c| matches!(c, MockCall::VbusDraw(0)))
        .count();
    harness.mock.inject_event(RawUsbEvent::Reset).unwrap();
    wait_until("reset processed and EP0 marked stale", || {
        harness
            .mock
            .calls()
            .iter()
            .filter(|c| matches!(c, MockCall::VbusDraw(0)))
            .count()
            > vbus_zeros_before
    })
    .await;
    assert!(harness.mock.release_ep0());
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::Ep0Complete {
                setup,
                outcome: Ep0Outcome::Stale,
                ..
            } if *setup == held_setup
        )
    })
    .await;

    harness.shutdown().await;
}

#[tokio::test]
async fn captures_buffer_written_while_detached_and_in_flight_out_after_disconnect() {
    let harness = TestHarness::start_musb().await;
    let (mut obs, _) = harness
        .connect_observer_with_filter(ObserveFilter::default())
        .await;
    let (mut ctrl, _) = harness.connect_controller().await;
    attach_and_configure_device(&mut ctrl, &harness.mock, DisconnectPolicy::KeepAttached).await;
    let ep02 = find_ep_handle(&harness.mock, 0x02);
    wait_until("ep_read on 0x02 in flight", || {
        harness.mock.ep_flags(ep02).is_some_and(|f| f.1)
    })
    .await;

    // Disconnect controller under KeepAttached.
    drop(ctrl);
    wait_until("controller disconnect processed", || {
        harness.handles.controller_sem.available_permits() == 1
    })
    .await;

    // In-flight ep_read on 0x02 completes while controller is detached -> EpOutData still captured.
    harness
        .mock
        .inject_out_packet(0x02, vec![0xDE, 0xAD, 0xBE, 0xEF]);
    let out_rec = recv_tap_until(&mut obs, |r| {
        matches!(&r.payload, TapPayload::EpOutData { ep_addr: 0x02, data_len: 4, .. })
    })
    .await;
    match out_rec.payload {
        TapPayload::EpOutData { data, .. } => assert_eq!(data.0, vec![0xDE, 0xAD, 0xBE, 0xEF]),
        other => panic!("expected EpOutData, got {other:?}"),
    }

    // A second OUT packet injected while still detached must not be read (worker stays parked
    // under keep_attached to preserve NAK backpressure).
    let ep_reads_before = harness
        .mock
        .calls()
        .iter()
        .filter(|c| matches!(c, MockCall::EpRead { handle, .. } if *handle == ep02))
        .count();
    harness
        .mock
        .inject_out_packet(0x02, vec![0xCA, 0xFE, 0xBA, 0xBE]);
    wait_until("ep 0x02 OUT worker parked while detached", || {
        harness.handles.out_rx.is_parked(0x02) == Some(true)
    })
    .await;
    let ep_reads_after = harness
        .mock
        .calls()
        .iter()
        .filter(|c| matches!(c, MockCall::EpRead { handle, .. } if *handle == ep02))
        .count();
    assert_eq!(ep_reads_after, ep_reads_before);

    // Control OUT buffer write with notify_on_write: true while detached -> BusEvent::BufferWritten captured.
    let set_buf = MockController::control_setup(0x21, 0x09, 0x0200, 0, 4);
    harness.mock.inject_ep0_out_data(vec![0x11, 0x22, 0x33, 0x44]);
    harness
        .mock
        .inject_event(RawUsbEvent::Control(set_buf))
        .unwrap();
    let _ = recv_tap_until(&mut obs, |r| {
        assert!(
            !matches!(&r.payload, TapPayload::EpOutData { ep_addr: 0x02, .. }),
            "detached OUT worker must not read second packet before BufferWritten"
        );
        matches!(
            &r.payload,
            TapPayload::Bus {
                event: BusEvent::BufferWritten { buffer_id, total_len: 4, truncated: false, .. }
            } if buffer_id == "ctrl_buf"
        )
    })
    .await;

    harness.shutdown().await;
}

#[tokio::test]
async fn captures_ep_in_success_reject_reset_and_detach_cancellation() {
    let harness = TestHarness::start_musb().await;
    let (mut obs, _) = harness
        .connect_observer_with_filter(ObserveFilter::default())
        .await;
    let (mut ctrl, _) = harness.connect_controller().await;
    attach_and_configure_device(&mut ctrl, &harness.mock, DisconnectPolicy::Detach).await;

    let ep81 = find_ep_handle(&harness.mock, 0x81);

    // Pre-queue rejection (invalid endpoint 0x01)
    send_binary(
        &mut ctrl,
        &BinaryFrame::EpInData {
            ep_addr: 0x01,
            request_id: 1,
            zero: false,
            data: vec![0xAA],
        },
    )
    .await;
    let _ = recv_json(&mut ctrl).await;
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::EpInComplete { ep_addr: 0x01, request_id: 1, ok: false, bytes_written: 0, .. }
        )
    })
    .await;

    // Success write
    send_binary(
        &mut ctrl,
        &BinaryFrame::EpInData {
            ep_addr: 0x81,
            request_id: 2,
            zero: false,
            data: vec![1, 2, 3],
        },
    )
    .await;
    let _ = recv_json(&mut ctrl).await;
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::EpInSubmit { ep_addr: 0x81, request_id: 2, data_len: 3, .. }
        )
    })
    .await;
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::EpInComplete { ep_addr: 0x81, request_id: 2, ok: true, bytes_written: 3, .. }
        )
    })
    .await;

    // Reset cancellation of queued job
    harness.mock.hold_next_ep_write(ep81);
    send_binary(
        &mut ctrl,
        &BinaryFrame::EpInData {
            ep_addr: 0x81,
            request_id: 3,
            zero: false,
            data: vec![0x10],
        },
    )
    .await;
    wait_until("request 3 in flight", || {
        harness.mock.ep_flags(ep81).is_some_and(|f| f.1)
    })
    .await;
    send_binary(
        &mut ctrl,
        &BinaryFrame::EpInData {
            ep_addr: 0x81,
            request_id: 4,
            zero: false,
            data: vec![0x20],
        },
    )
    .await;
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(&r.payload, TapPayload::EpInSubmit { request_id: 4, .. })
    })
    .await;
    harness.mock.inject_event(RawUsbEvent::Reset).unwrap();
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::EpInComplete {
                request_id: 4,
                ok: false,
                error: Some(err),
                ..
            } if err.contains("USB reset")
        )
    })
    .await;
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(&r.payload, TapPayload::Bus { event: BusEvent::Reset })
    })
    .await;

    // Reconfigure SET_CONFIGURATION=1, then hold write + queue job + explicit detach.
    harness
        .mock
        .inject_event(RawUsbEvent::Control(MockController::control_setup(
            0x00,
            USB_REQ_SET_CONFIGURATION,
            1,
            0,
            0,
        )))
        .unwrap();
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::Bus {
                event: BusEvent::SetConfiguration { value: 1 }
            }
        )
    })
    .await;
    harness.mock.hold_next_ep_write(ep81);
    send_binary(
        &mut ctrl,
        &BinaryFrame::EpInData {
            ep_addr: 0x81,
            request_id: 5,
            zero: false,
            data: vec![0x30],
        },
    )
    .await;
    wait_until("request 5 in flight", || {
        harness.mock.ep_flags(ep81).is_some_and(|f| f.1)
    })
    .await;
    send_binary(
        &mut ctrl,
        &BinaryFrame::EpInData {
            ep_addr: 0x81,
            request_id: 6,
            zero: false,
            data: vec![0x40],
        },
    )
    .await;
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(&r.payload, TapPayload::EpInSubmit { request_id: 6, .. })
    })
    .await;

    send_json(
        &mut ctrl,
        &ClientMessage::Detach {
            request_id: Some(77),
        },
    )
    .await;
    let mut saw_req5 = false;
    let mut saw_req6 = false;
    while !(saw_req5 && saw_req6) {
        let rec = recv_tap_until(&mut obs, |r| {
            matches!(
                &r.payload,
                TapPayload::EpInComplete {
                    request_id: 5 | 6,
                    ok: false,
                    ..
                }
            )
        })
        .await;
        match rec.payload {
            TapPayload::EpInComplete { request_id: 5, .. } => saw_req5 = true,
            TapPayload::EpInComplete {
                request_id: 6,
                error: Some(err),
                ..
            } => {
                assert_eq!(err, "cancelled by detach");
                saw_req6 = true;
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }

    harness.shutdown().await;
}

struct HaltBlockingSession {
    inner: Arc<dyn GadgetSession>,
    halt_entered: Arc<Notify>,
    halt_release: Arc<Notify>,
    arm_halt_block: Arc<AtomicBool>,
}

impl GadgetSession for HaltBlockingSession {
    fn eps_info(&self) -> Result<Vec<EpInfo>, BackendError> {
        self.inner.eps_info()
    }
    fn configure(&self) -> Result<(), BackendError> {
        self.inner.configure()
    }
    fn vbus_draw(&self, units_2ma: u8) -> Result<(), BackendError> {
        self.inner.vbus_draw(units_2ma)
    }
    fn fetch_event(&self) -> Result<RawUsbEvent, BackendError> {
        self.inner.fetch_event()
    }
    fn ep0_write(&self, data: &[u8], zero: bool) -> Result<usize, BackendError> {
        self.inner.ep0_write(data, zero)
    }
    fn ep0_read(&self, max_len: usize) -> Result<Vec<u8>, BackendError> {
        self.inner.ep0_read(max_len)
    }
    fn ep0_stall(&self) -> Result<(), BackendError> {
        self.inner.ep0_stall()
    }
    fn ep_enable(&self, desc_9b: &[u8; 9]) -> Result<EpHandle, BackendError> {
        self.inner.ep_enable(desc_9b)
    }
    fn ep_disable(&self, handle: EpHandle) -> Result<(), BackendError> {
        self.inner.ep_disable(handle)
    }
    fn ep_read(&self, handle: EpHandle, max_len: usize) -> Result<Vec<u8>, BackendError> {
        self.inner.ep_read(handle, max_len)
    }
    fn ep_write(&self, handle: EpHandle, data: &[u8], zero: bool) -> Result<usize, BackendError> {
        self.inner.ep_write(handle, data, zero)
    }
    fn ep_set_halt(&self, handle: EpHandle) -> Result<(), BackendError> {
        if self.arm_halt_block.swap(false, Ordering::SeqCst) {
            self.halt_entered.notify_one();
            tokio::runtime::Handle::current().block_on(self.halt_release.notified());
        }
        self.inner.ep_set_halt(handle)
    }
    fn ep_clear_halt(&self, handle: EpHandle) -> Result<(), BackendError> {
        self.inner.ep_clear_halt(handle)
    }
    fn ep_set_wedge(&self, handle: EpHandle) -> Result<(), BackendError> {
        self.inner.ep_set_wedge(handle)
    }
    fn interrupt_waiters(&self) {
        self.inner.interrupt_waiters();
    }
    fn interrupt_ep(&self, handle: EpHandle) {
        self.inner.interrupt_ep(handle);
    }
    fn interrupt_ep0(&self) {
        self.inner.interrupt_ep0();
    }
}

struct HaltBlockingBackend {
    inner: MockBackend,
    halt_entered: Arc<Notify>,
    halt_release: Arc<Notify>,
    arm_halt_block: Arc<AtomicBool>,
}

impl UsbBackend for HaltBlockingBackend {
    fn list_udcs(&self) -> Result<Vec<UdcEntry>, BackendError> {
        self.inner.list_udcs()
    }
    fn open_session(
        &self,
        udc: &UdcEntry,
        speed: UsbSpeed,
    ) -> Result<Arc<dyn GadgetSession>, BackendError> {
        let inner = self.inner.open_session(udc, speed)?;
        Ok(Arc::new(HaltBlockingSession {
            inner,
            halt_entered: Arc::clone(&self.halt_entered),
            halt_release: Arc::clone(&self.halt_release),
            arm_halt_block: Arc::clone(&self.arm_halt_block),
        }))
    }
}

#[tokio::test]
async fn cmd_tx_full_emits_ep_in_and_mutating_command_busy_only() {
    let (mock_backend, mock_ctrl) = MockBackend::with_musb_hdrc();
    let halt_entered = Arc::new(Notify::new());
    let halt_release = Arc::new(Notify::new());
    let backend = Arc::new(HaltBlockingBackend {
        inner: mock_backend,
        halt_entered: Arc::clone(&halt_entered),
        halt_release: Arc::clone(&halt_release),
        arm_halt_block: Arc::new(AtomicBool::new(true)),
    });
    let harness = TestHarness::start_with_backend(backend, mock_ctrl, None).await;
    let (mut obs, _) = harness
        .connect_observer_with_filter(ObserveFilter::default())
        .await;
    let (mut ctrl, _) = harness.connect_controller().await;
    attach_and_configure_device(&mut ctrl, &harness.mock, DisconnectPolicy::Detach).await;

    // Trigger session_op whose ep_set_halt blocks so engine pauses draining cmd_rx.
    send_json(
        &mut ctrl,
        &ClientMessage::EpSetHalt {
            request_id: Some(101),
            ep_addr: 0x81,
        },
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), halt_entered.notified())
        .await
        .expect("ep_set_halt entered blocking gate");

    // Fill cmd_tx to capacity using dummy GetStatus commands.
    let mut filled = 0usize;
    while filled < CMD_CHANNEL_CAP {
        match harness.handles.cmd_tx.try_send(engine::EngineCmd::GetStatus {
            controller_id: 999,
            request_id: None,
        }) {
            Ok(()) => filled += 1,
            Err(_) => break,
        }
    }
    assert_eq!(filled, CMD_CHANNEL_CAP);

    // Send EpInData while cmd_tx is full.
    send_binary(
        &mut ctrl,
        &BinaryFrame::EpInData {
            ep_addr: 0x81,
            request_id: 200,
            zero: false,
            data: vec![0xCA, 0xFE],
        },
    )
    .await;
    let _ = recv_json(&mut ctrl).await;
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::EpInSubmit { ep_addr: 0x81, request_id: 200, data_len: 2, .. }
        )
    })
    .await;
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::EpInComplete {
                ep_addr: 0x81,
                request_id: 200,
                ok: false,
                bytes_written: 0,
                error: Some(err),
            } if err == "daemon command queue full"
        )
    })
    .await;

    // Send GetStatus while full -> no Command tap emitted.
    send_json(
        &mut ctrl,
        &ClientMessage::GetStatus {
            request_id: Some(201),
        },
    )
    .await;
    let _ = recv_json(&mut ctrl).await;

    // Send mutating UpdateBuffer while full -> next tap record is Command (GetStatus emitted none).
    send_json(
        &mut ctrl,
        &ClientMessage::UpdateBuffer {
            request_id: Some(202),
            buffer_id: "ctrl_buf".to_owned(),
            data: HexBytes(vec![0x55]),
        },
    )
    .await;
    let _ = recv_json(&mut ctrl).await;
    let (_, next_cmd) = recv_tap_raw(&mut obs).await;
    assert!(
        matches!(
            &next_cmd.payload,
            TapPayload::Command {
                command,
                request_id: Some(202),
                detail: CommandTapDetail::UpdateBuffer { buffer_id, data_len: 1, .. },
            } if command == "update_buffer" && buffer_id == "ctrl_buf"
        ),
        "GetStatus must not emit Command tap while queue full, got {:?}",
        next_cmd.payload
    );
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::CommandResult {
                command,
                request_id: Some(202),
                ok: false,
                error_code: Some(ErrorCode::Busy),
                ..
            } if command == "update_buffer"
        )
    })
    .await;

    halt_release.notify_one();
    harness.shutdown().await;
}

struct GatedBackend {
    inner: MockBackend,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    gate_armed: Arc<AtomicBool>,
}

impl UsbBackend for GatedBackend {
    fn list_udcs(&self) -> Result<Vec<UdcEntry>, BackendError> {
        if self.gate_armed.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            let rt = tokio::runtime::Handle::current();
            rt.block_on(self.release.notified());
        }
        self.inner.list_udcs()
    }

    fn open_session(
        &self,
        udc: &UdcEntry,
        speed: UsbSpeed,
    ) -> Result<Arc<dyn GadgetSession>, BackendError> {
        self.inner.open_session(udc, speed)
    }
}

#[tokio::test]
async fn cancelled_mid_attach_emits_terminal_command_result() {
    let (mock_backend, mock_ctrl) = MockBackend::with_musb_hdrc();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let gate_armed = Arc::new(AtomicBool::new(true));
    let gated = Arc::new(GatedBackend {
        inner: mock_backend,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        gate_armed,
    });
    let harness = TestHarness::start_with_backend(gated, mock_ctrl, None).await;
    let (mut obs, _) = harness
        .connect_observer_with_filter(ObserveFilter::default())
        .await;
    let (mut ctrl, _) = harness.connect_controller().await;

    send_json(
        &mut ctrl,
        &ClientMessage::Configure {
            request_id: Some(50),
            profile: bulk_and_int_profile(DisconnectPolicy::Detach),
            attach: true,
        },
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("precheck list_udcs entered");

    // Disconnect controller while PrecheckConfigure is still running.
    drop(ctrl);
    wait_until("controller disconnect processed", || {
        !harness.handles.is_controller_connected()
    })
    .await;
    release.notify_one();

    let rec = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::CommandResult {
                command,
                request_id: Some(50),
                ok: false,
                error_code: None,
                message: Some(msg),
                ..
            } if command == "configure" && msg == "cancelled by controller disconnect"
        )
    })
    .await;
    assert!(rec.seq >= 1);

    harness.shutdown().await;
}

#[tokio::test]
async fn oversized_rejected_payloads_and_strings_stay_within_ws_limit() {
    let harness = TestHarness::start_musb().await;
    let (mut obs, _) = harness
        .connect_observer_with_filter(ObserveFilter::default())
        .await;
    let (mut ctrl, _) = harness.connect_controller().await;
    attach_and_configure_device(&mut ctrl, &harness.mock, DisconnectPolicy::Detach).await;

    // Oversized UpdateBuffer (~400 KiB raw -> ~800 KiB hex text frame < MAX_WS_MESSAGE_BYTES)
    let huge_buf_id = "b".repeat(MAX_TAP_STRING_BYTES + 200);
    let buf_len = 400_000usize;
    send_json(
        &mut ctrl,
        &ClientMessage::UpdateBuffer {
            request_id: Some(10),
            buffer_id: huge_buf_id,
            data: HexBytes(vec![0xAB; buf_len]),
        },
    )
    .await;
    let _ = recv_json(&mut ctrl).await;
    let rec = recv_tap_until(&mut obs, |r| {
        matches!(
            &r.payload,
            TapPayload::Command {
                command,
                request_id: Some(10),
                ..
            } if command == "update_buffer"
        )
    })
    .await;
    match rec.payload {
        TapPayload::Command {
            detail:
                CommandTapDetail::UpdateBuffer {
                    buffer_id,
                    data,
                    data_len,
                    truncated,
                },
            ..
        } => {
            assert_eq!(buffer_id.len(), MAX_TAP_STRING_BYTES);
            assert_eq!(data.len(), MAX_TAP_PAYLOAD_BYTES);
            assert_eq!(data_len, buf_len as u32);
            assert!(truncated);
        }
        other => panic!("expected UpdateBuffer command tap, got {other:?}"),
    }

    // Oversized EpInData (~900 KiB binary frame)
    let huge_in_len = 900_000usize;
    send_binary(
        &mut ctrl,
        &BinaryFrame::EpInData {
            ep_addr: 0x81,
            request_id: 11,
            zero: false,
            data: vec![0xCD; huge_in_len],
        },
    )
    .await;
    let _ = recv_json(&mut ctrl).await;
    let rec = recv_tap_until(&mut obs, |r| {
        matches!(&r.payload, TapPayload::EpInSubmit { request_id: 11, .. })
    })
    .await;
    match rec.payload {
        TapPayload::EpInSubmit {
            data,
            data_len,
            truncated,
            ..
        } => {
            assert_eq!(data.len(), MAX_TAP_PAYLOAD_BYTES);
            assert_eq!(data_len, huge_in_len as u32);
            assert!(truncated);
        }
        other => panic!("expected EpInSubmit, got {other:?}"),
    }

    // Oversized Ep0InData (~900 KiB binary frame)
    send_binary(
        &mut ctrl,
        &BinaryFrame::Ep0InData {
            request_id: 999,
            zero: false,
            data: vec![0xEF; huge_in_len],
        },
    )
    .await;
    let _ = recv_json(&mut ctrl).await;
    let rec = recv_tap_until(&mut obs, |r| {
        matches!(&r.payload, TapPayload::Ep0Reply { request_id: 999, .. })
    })
    .await;
    match rec.payload {
        TapPayload::Ep0Reply {
            data,
            data_len,
            truncated,
            accepted: false,
            ..
        } => {
            assert_eq!(data.len(), MAX_TAP_PAYLOAD_BYTES);
            assert_eq!(data_len, huge_in_len as u32);
            assert!(truncated);
        }
        other => panic!("expected rejected Ep0Reply, got {other:?}"),
    }

    // Observer connection stayed healthy throughout.
    send_json(
        &mut obs,
        &ClientMessage::GetStatus {
            request_id: Some(77),
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut obs).await,
        ServerMessage::Status {
            request_id: Some(77),
            ..
        }
    ));
    harness.shutdown().await;
}

#[tokio::test]
async fn simultaneous_observers_get_independent_filtered_streams() {
    let harness = TestHarness::start_musb().await;
    let (mut obs_out, _) = harness
        .connect_observer_with_filter(ObserveFilter {
            categories: Some(BTreeSet::from([ObserveCategory::EpOut])),
            ..ObserveFilter::default()
        })
        .await;
    let (mut obs_meta, _) = harness
        .connect_observer_with_filter(ObserveFilter {
            categories: Some(BTreeSet::from([ObserveCategory::Ep0])),
            include_payload: false,
            ..ObserveFilter::default()
        })
        .await;
    let (mut ctrl, _) = harness.connect_controller().await;
    attach_and_configure_device(&mut ctrl, &harness.mock, DisconnectPolicy::Detach).await;

    let get_desc = MockController::control_setup(USB_DIR_IN, USB_REQ_GET_DESCRIPTOR, 0x0100, 0, 18);
    harness
        .mock
        .inject_event(RawUsbEvent::Control(get_desc))
        .unwrap();
    harness.mock.inject_out_packet(0x02, vec![1, 2, 3, 4]);

    let (_, out_rec) = recv_tap_raw(&mut obs_out).await;
    assert!(
        matches!(&out_rec.payload, TapPayload::EpOutData { ep_addr: 0x02, .. }),
        "obs_out must receive only EpOutData without cross-leaks, got {:?}",
        out_rec.payload
    );

    // obs_meta only subscribed to Ep0 with include_payload: false; verify every record is Ep0
    // until the GET_DESCRIPTOR completion arrives.
    let mut saw_get_desc_complete = false;
    while !saw_get_desc_complete {
        let (_, rec) = recv_tap_raw(&mut obs_meta).await;
        match rec.payload {
            TapPayload::Ep0Setup { .. }
            | TapPayload::Ep0Forwarded { .. }
            | TapPayload::Ep0Reply { .. } => {}
            TapPayload::Ep0Complete {
                setup,
                outcome: Ep0Outcome::Written,
                data,
                data_len,
                truncated,
                ..
            } if setup == get_desc => {
                assert!(data.is_empty());
                assert_eq!(data_len, 18);
                assert!(truncated);
                saw_get_desc_complete = true;
            }
            TapPayload::Ep0Complete { .. } => {}
            other => panic!("obs_meta received non-Ep0 record: {other:?}"),
        }
    }

    // Emit category-matching sentinels so any cross-leaked record would arrive first.
    harness.handles.tap.emit_ep_out(0x04, &[0xFE]);
    let (_, out_sentinel) = recv_tap_raw(&mut obs_out).await;
    assert!(
        matches!(&out_sentinel.payload, TapPayload::EpOutData { ep_addr: 0x04, .. }),
        "obs_out received cross-leaked record before sentinel: {:?}",
        out_sentinel.payload
    );

    let sentinel_setup = MockController::control_setup(USB_DIR_IN, USB_REQ_GET_DESCRIPTOR, 0x0200, 0, 9);
    harness.handles.tap.emit_ep0_setup(
        9_999,
        sentinel_setup,
        Ep0Source::Builtin,
        Ep0SetupAction::WriteIn,
    );
    let (_, meta_sentinel) = recv_tap_raw(&mut obs_meta).await;
    assert!(
        matches!(&meta_sentinel.payload, TapPayload::Ep0Setup { tx_id: 9_999, .. }),
        "obs_meta received cross-leaked record before sentinel: {:?}",
        meta_sentinel.payload
    );

    drop(obs_out);
    drop(obs_meta);
    wait_until("subscriber count back to 0", || {
        harness.handles.tap.subscriber_count() == 0
    })
    .await;

    harness.shutdown().await;
}

#[tokio::test]
async fn slow_observer_overflow_emits_dropped_without_stalling_healthy_or_burning_seq() {
    let harness = TestHarness::start_musb().await;
    let (mut healthy, _) = harness
        .connect_observer_with_filter(ObserveFilter::default())
        .await;
    let (mut slow, _) = harness
        .connect_observer_with_filter(ObserveFilter::default())
        .await;

    let total = TAP_QUEUE_CAP + 40;
    let payload = vec![0x5A; 8 * 1024];

    // Emit and drain healthy in batches of 128 (128 * (8192 + 256) < TAP_QUEUE_MAX_BYTES)
    // so healthy never overflows its tap queue. Deterministic queue-overflow coverage
    // lives in tap.rs unit tests because the slow observer reads over a live loopback TCP socket.
    const BATCH_SIZE: usize = 128;
    let mut healthy_seqs = Vec::with_capacity(total);
    let mut emitted = 0usize;
    while emitted < total {
        let count = (total - emitted).min(BATCH_SIZE);
        for _ in 0..count {
            harness.handles.tap.emit_ep_out(0x02, &payload);
        }
        for _ in 0..count {
            let (_, rec) = recv_tap_raw(&mut healthy).await;
            assert!(matches!(rec.payload, TapPayload::EpOutData { .. }));
            healthy_seqs.push(rec.seq);
        }
        emitted += count;
    }

    // Healthy observer saw contiguous global sequence numbers with zero drops.
    let expected: Vec<u64> = (1..=(total as u64)).collect();
    assert_eq!(healthy_seqs, expected);

    // Emit one sentinel packet after overflow and verify slow sees Dropped(seq=0) and matching sentinel seq.
    let sentinel_seq = (total + 1) as u64;
    harness.handles.tap.emit_ep_out(0x02, &[0x99]);
    let (_, healthy_sentinel) = recv_tap_raw(&mut healthy).await;
    assert_eq!(healthy_sentinel.seq, sentinel_seq);

    let mut saw_dropped = false;
    let mut saw_sentinel = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let (_, rec) = recv_tap_raw(&mut slow).await;
        if let TapPayload::Dropped { count } = rec.payload {
            assert_eq!(rec.seq, 0);
            assert!(count > 0);
            saw_dropped = true;
        } else if rec.seq == sentinel_seq {
            saw_sentinel = true;
            break;
        }
    }
    assert!(saw_dropped, "slow observer must observe a dropped notice");
    assert!(saw_sentinel, "slow observer must resume at the global sentinel seq");

    harness.shutdown().await;
}
