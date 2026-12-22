mod common;

use common::{
    TestHarness, WireItem, bulk_and_int_profile, recv_binary, recv_item, recv_json, recv_tap_until,
    send_binary, send_json, wait_until,
};
use fake_usbd::backend::mock::MockCall;
use fake_usbd::backend::{BackendError, EpHandle, RawUsbEvent, UdcEntry};
use fake_usbd_protocol::{
    BinaryFrame, BusEvent, ClientMessage, ClientRole, DeviceState, DisconnectPolicy, ErrorCode,
    HexBytes, ObserveFilter, ServerMessage, SetupPacket, TapPayload, USB_DT_DEVICE,
    USB_REQ_GET_DESCRIPTOR, USB_REQ_SET_CONFIGURATION,
};
use futures_util::SinkExt;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn full_lifecycle_enum_bulk_int_zlp_and_reset_preserves_resolved_endpoints() {
    let h = TestHarness::start_musb().await;
    let (mut ws, welcome) = h.connect_controller().await;
    assert!(matches!(
        welcome,
        ServerMessage::Welcome {
            role: ClientRole::Controller,
            ..
        }
    ));

    // Configure(attach=true) returns exactly one Configured.
    let profile = bulk_and_int_profile(DisconnectPolicy::Detach);
    send_json(
        &mut ws,
        &ClientMessage::Configure {
            request_id: Some(1),
            profile,
            attach: true,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Configured {
            request_id: Some(1),
            ..
        }
    ));

    // Inject Connect and verify resolved_endpoints use EpInfo.kernel_index lookup.
    h.mock.inject_event(RawUsbEvent::Connect).unwrap();
    let initial_eps = match recv_json(&mut ws).await {
        ServerMessage::UsbEvent {
            event: BusEvent::Connect { resolved_endpoints },
        } => resolved_endpoints,
        other => panic!("expected Connect event, got {other:?}"),
    };
    assert!(!initial_eps.is_empty());
    assert!(initial_eps.iter().any(|e| e.ep_addr == 0x81 && e.hw_name == "ep1in"));
    assert!(initial_eps.iter().any(|e| e.ep_addr == 0x02 && e.hw_name == "ep2out"));

    // GET_DESCRIPTOR(Device)
    let get_dev = SetupPacket {
        bm_request_type: 0x80,
        b_request: USB_REQ_GET_DESCRIPTOR,
        w_value: u16::from(USB_DT_DEVICE) << 8,
        w_index: 0,
        w_length: 18,
    };
    h.mock.inject_event(RawUsbEvent::Control(get_dev)).unwrap();
    wait_until("ep0 write for device descriptor", || {
        !h.mock.captured_ep0_writes().is_empty()
    })
    .await;
    assert_eq!(h.mock.captured_ep0_writes()[0].0.len(), 18);

    // Inject Unsupported on vbus_draw; SET_CONFIGURATION(1) must ignore it and call configure().
    h.mock.inject_vbus_draw_error(BackendError::Unsupported);
    let set_cfg1 = SetupPacket {
        bm_request_type: 0x00,
        b_request: USB_REQ_SET_CONFIGURATION,
        w_value: 1,
        w_index: 0,
        w_length: 0,
    };
    h.mock.inject_event(RawUsbEvent::Control(set_cfg1)).unwrap();
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::UsbEvent {
            event: BusEvent::SetConfiguration { value: 1 }
        }
    ));
    assert!(h.mock.calls().iter().any(|c| matches!(c, MockCall::Configure)));

    // Bulk OUT packet and 0-byte ZLP.
    h.mock.inject_out_packet(0x02, vec![0xDE, 0xAD, 0xBE, 0xEF]);
    h.mock.inject_out_packet(0x02, vec![]);
    let out1 = recv_binary(&mut ws).await;
    let out2 = recv_binary(&mut ws).await;
    assert_eq!(
        out1,
        BinaryFrame::EpOutData {
            ep_addr: 0x02,
            data: vec![0xDE, 0xAD, 0xBE, 0xEF]
        }
    );
    assert_eq!(
        out2,
        BinaryFrame::EpOutData {
            ep_addr: 0x02,
            data: vec![]
        }
    );

    // Interrupt OUT single packet.
    h.mock.inject_out_packet(0x01, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(
        recv_binary(&mut ws).await,
        BinaryFrame::EpOutData {
            ep_addr: 0x01,
            data: vec![1, 2, 3, 4, 5, 6, 7, 8]
        }
    );

    // IN write binary frame + EpWriteResult.
    send_binary(
        &mut ws,
        &BinaryFrame::EpInData {
            ep_addr: 0x81,
            request_id: 0,
            zero: true,
            data: vec![0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00],
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::EpWriteResult {
            ep_addr: 0x81,
            request_id: 0,
            ok: true,
            bytes_written: 8,
            error: None,
        }
    ));

    // Repeated SET_CONFIGURATION(1) succeeds.
    h.mock.inject_event(RawUsbEvent::Control(set_cfg1)).unwrap();
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::UsbEvent {
            event: BusEvent::SetConfiguration { value: 1 }
        }
    ));

    // Suspend / Resume transitions.
    h.mock.inject_event(RawUsbEvent::Suspend).unwrap();
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::UsbEvent {
            event: BusEvent::Suspend
        }
    ));
    send_json(
        &mut ws,
        &ClientMessage::GetStatus {
            request_id: Some(2),
        },
    )
    .await;
    match recv_json(&mut ws).await {
        ServerMessage::Status { status, .. } => assert_eq!(status.state, DeviceState::Suspended),
        other => panic!("expected Status, got {other:?}"),
    }
    h.mock.inject_event(RawUsbEvent::Resume).unwrap();
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::UsbEvent {
            event: BusEvent::Resume
        }
    ));

    // Reset and Disconnect preserve resolved_endpoints for cable replug without a second Connect.
    h.mock.inject_event(RawUsbEvent::Reset).unwrap();
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::UsbEvent {
            event: BusEvent::Reset
        }
    ));
    send_json(
        &mut ws,
        &ClientMessage::GetStatus {
            request_id: Some(3),
        },
    )
    .await;
    match recv_json(&mut ws).await {
        ServerMessage::Status { status, .. } => {
            assert_eq!(status.active_config, None);
            assert_eq!(status.resolved_endpoints, initial_eps);
        }
        other => panic!("expected Status, got {other:?}"),
    }

    h.mock.inject_event(RawUsbEvent::Disconnect).unwrap();
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::UsbEvent {
            event: BusEvent::Disconnect
        }
    ));

    // Re-enumerate directly with SET_CONFIGURATION(1) without injecting Connect again.
    h.mock.inject_event(RawUsbEvent::Control(set_cfg1)).unwrap();
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::UsbEvent {
            event: BusEvent::SetConfiguration { value: 1 }
        }
    ));

    // SET_CONFIGURATION(0) unconfigures.
    let set_cfg0 = SetupPacket {
        w_value: 0,
        ..set_cfg1
    };
    h.mock.inject_event(RawUsbEvent::Control(set_cfg0)).unwrap();
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::UsbEvent {
            event: BusEvent::SetConfiguration { value: 0 }
        }
    ));

    h.shutdown().await;
}

#[tokio::test]
async fn keep_attached_out_workers_inherit_client_detached_after_reset() {
    let profile = bulk_and_int_profile(DisconnectPolicy::KeepAttached);
    let h = TestHarness::start_with_startup_attach(profile).await;
    let (mut obs, _) = h
        .connect_observer_with_filter(ObserveFilter::default())
        .await;

    // No controller connected: Connect -> Reset -> SET_CONFIGURATION(1).
    h.mock.inject_event(RawUsbEvent::Connect).unwrap();
    let set_cfg1 = SetupPacket {
        bm_request_type: 0x00,
        b_request: USB_REQ_SET_CONFIGURATION,
        w_value: 1,
        w_index: 0,
        w_length: 0,
    };
    h.mock.inject_event(RawUsbEvent::Reset).unwrap();
    let _ = recv_tap_until(&mut obs, |r| {
        matches!(&r.payload, TapPayload::Bus { event: BusEvent::Reset })
    })
    .await;
    h.mock.inject_event(RawUsbEvent::Control(set_cfg1)).unwrap();
    wait_until("ep_enable after reset while detached", || {
        h.mock.ep_flags(EpHandle(3)).is_some_and(|(en, _, _, _)| en)
    })
    .await;

    // Inject OUT packet while detached: must stay parked (not dequeued to any client yet).
    h.mock.inject_out_packet(0x02, vec![1, 2, 3, 4]);
    wait_until("ep 0x02 OUT worker parked while detached", || {
        h.handles.out_rx.is_parked(0x02) == Some(true)
    })
    .await;
    assert!(
        !h.mock.calls().iter().any(|c| matches!(
            c,
            MockCall::EpRead {
                handle: EpHandle(3),
                ..
            }
        )),
        "detached OUT worker must not call ep_read before controller connects"
    );

    // Connect a controller now; it must immediately receive the retained OUT packet.
    let (mut ws, welcome) = h.connect_controller().await;
    assert!(matches!(
        welcome,
        ServerMessage::Welcome {
            role: ClientRole::Controller,
            ..
        }
    ));
    assert_eq!(
        recv_binary(&mut ws).await,
        BinaryFrame::EpOutData {
            ep_addr: 0x02,
            data: vec![1, 2, 3, 4]
        }
    );

    h.shutdown().await;
}

#[tokio::test]
async fn detach_idempotent_preserves_buffers_and_reconfig_validates_udc_first() {
    let h = TestHarness::start_musb().await;
    let (mut ws, _) = h.connect_controller().await;

    let profile = bulk_and_int_profile(DisconnectPolicy::Detach);
    send_json(
        &mut ws,
        &ClientMessage::Configure {
            request_id: Some(1),
            profile: profile.clone(),
            attach: false,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Configured {
            request_id: Some(1),
            ..
        }
    ));

    // Update buffer while Configured.
    send_json(
        &mut ws,
        &ClientMessage::UpdateBuffer {
            request_id: Some(2),
            buffer_id: "ctrl_buf".to_owned(),
            data: HexBytes(vec![0x11, 0x22, 0x33]),
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::CommandAck {
            request_id: Some(2),
            command,
        } if command == "update_buffer"
    ));

    // Detach is idempotent in Configured and preserves buffers.
    send_json(
        &mut ws,
        &ClientMessage::Detach {
            request_id: Some(3),
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::CommandAck {
            request_id: Some(3),
            command,
        } if command == "detach"
    ));

    // Attach preserves updated buffer.
    send_json(
        &mut ws,
        &ClientMessage::Attach {
            request_id: Some(4),
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::CommandAck {
            request_id: Some(4),
            command,
        } if command == "attach"
    ));
    h.mock.inject_event(RawUsbEvent::Connect).unwrap();
    let _ = recv_json(&mut ws).await;

    let get_buf = SetupPacket {
        bm_request_type: 0xA1,
        b_request: 0x01,
        w_value: 0x0100,
        w_index: 0,
        w_length: 8,
    };
    h.mock.inject_event(RawUsbEvent::Control(get_buf)).unwrap();
    wait_until("get_ctrl_buf ep0 write", || {
        h.mock
            .captured_ep0_writes()
            .iter()
            .any(|(d, _)| d == &[0x11, 0x22, 0x33])
    })
    .await;

    // Reconfigure with a nonexistent UDC must fail WITHOUT tearing down the live session.
    let mut bad_udc_profile = profile;
    bad_udc_profile.udc_device = Some("missing-udc.9".to_owned());
    send_json(
        &mut ws,
        &ClientMessage::Configure {
            request_id: Some(5),
            profile: bad_udc_profile,
            attach: true,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Error {
            code: ErrorCode::UdcNotFound,
            request_id: Some(5),
            ..
        }
    ));
    send_json(
        &mut ws,
        &ClientMessage::GetStatus {
            request_id: Some(6),
        },
    )
    .await;
    match recv_json(&mut ws).await {
        ServerMessage::Status { status, .. } => assert_eq!(status.state, DeviceState::Attached),
        other => panic!("expected Attached status, got {other:?}"),
    }
    assert_eq!(h.mock.session_count(), 1);

    h.shutdown().await;
}

#[tokio::test]
async fn observer_cap_binary_rejection_and_queries_during_controller_session() {
    let h = TestHarness::start_custom(
        vec![UdcEntry {
            driver_name: "musb-hdrc.1.auto".to_owned(),
            device_name: "musb-hdrc.1.auto".to_owned(),
        }],
        fake_usbd::backend::mock::MockBackend::musb_hdrc_eps(),
        None,
    )
    .await;

    let mut observers = Vec::new();
    for _ in 0..8 {
        let (ws, welcome) = h.connect_observer().await;
        assert!(matches!(
            welcome,
            ServerMessage::Welcome {
                role: ClientRole::Observer,
                ..
            }
        ));
        observers.push(ws);
    }

    // 9th observer rejected with Busy.
    let (mut ninth, resp) = h.connect_observer().await;
    assert!(matches!(
        resp,
        ServerMessage::Error {
            code: ErrorCode::Busy,
            ..
        }
    ));
    let _ = ninth.close(None).await;

    // Observer rejects binary frames and mutating commands.
    let obs = &mut observers[0];
    obs.send(Message::Binary(vec![1, 2, 3].into())).await.unwrap();
    assert!(matches!(
        recv_json(obs).await,
        ServerMessage::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));
    send_json(
        obs,
        &ClientMessage::Detach {
            request_id: Some(10),
        },
    )
    .await;
    assert!(matches!(
        recv_json(obs).await,
        ServerMessage::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));

    // Observer ListUdcs and GetStatus work while a controller is active.
    let (mut ctrl, _) = h.connect_controller().await;
    send_json(
        &mut ctrl,
        &ClientMessage::Configure {
            request_id: Some(1),
            profile: bulk_and_int_profile(DisconnectPolicy::Detach),
            attach: true,
        },
    )
    .await;
    send_json(
        obs,
        &ClientMessage::ListUdcs {
            request_id: Some(11),
        },
    )
    .await;
    assert!(matches!(
        recv_json(obs).await,
        ServerMessage::Udcs {
            request_id: Some(11),
            udcs,
        } if udcs.len() == 1
    ));
    send_json(
        obs,
        &ClientMessage::GetStatus {
            request_id: Some(12),
        },
    )
    .await;
    assert!(matches!(
        recv_json(obs).await,
        ServerMessage::Status {
            request_id: Some(12),
            ..
        }
    ));
    assert!(matches!(
        recv_item(&mut ctrl).await,
        WireItem::Json(ServerMessage::Configured {
            request_id: Some(1),
            ..
        })
    ));

    h.shutdown().await;
}

#[tokio::test]
async fn fatal_fetch_event_einval_auto_tears_down_to_configured() {
    let h = TestHarness::start_musb().await;
    let (mut ws, _) = h.connect_controller().await;

    send_json(
        &mut ws,
        &ClientMessage::Configure {
            request_id: Some(1),
            profile: bulk_and_int_profile(DisconnectPolicy::Detach),
            attach: true,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Configured { .. }
    ));

    // Inject EINVAL (STATE_DEV_FAILED) into fetch_event().
    h.mock.inject_fetch_error(BackendError::Io {
        op: "event_fetch",
        errno: 22,
    });
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Error {
            code: ErrorCode::BackendError,
            request_id: None,
            ..
        }
    ));

    send_json(
        &mut ws,
        &ClientMessage::GetStatus {
            request_id: Some(2),
        },
    )
    .await;
    match recv_json(&mut ws).await {
        ServerMessage::Status { status, .. } => {
            assert_eq!(status.state, DeviceState::Configured);
            assert!(status.error.is_some());
        }
        other => panic!("expected Configured status, got {other:?}"),
    }

    h.shutdown().await;
}
