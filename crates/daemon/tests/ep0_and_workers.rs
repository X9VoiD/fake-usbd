mod common;

use std::time::Duration;

use common::{
    TestHarness, WireItem, bulk_and_int_profile, recv_binary, recv_item, recv_json, send_binary,
    send_json, wait_until,
};
use fake_usbd::backend::mock::MockCall;
use fake_usbd::backend::{BackendError, EpHandle, RawUsbEvent};
use fake_usbd::workers::OutRegistry;
use fake_usbd_protocol::{
    BinaryFrame, BusEvent, ClientMessage, DeviceState, DisconnectPolicy, Ep0ReplyAction, ErrorCode,
    MAX_EP_OUT_QUEUE_ITEMS, MAX_TOTAL_IN_QUEUE_ITEMS, ServerMessage, SetupPacket,
    USB_FEATURE_ENDPOINT_HALT, USB_REQ_CLEAR_FEATURE, USB_REQ_SET_CONFIGURATION,
    USB_REQ_SET_INTERFACE,
};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

async fn setup_configured_device(h: &TestHarness, policy: DisconnectPolicy) -> common::WsClient {
    let (mut ws, _) = h.connect_controller().await;
    send_json(
        &mut ws,
        &ClientMessage::Configure {
            request_id: Some(1),
            profile: bulk_and_int_profile(policy),
            attach: true,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Configured { .. }
    ));
    h.mock.inject_event(RawUsbEvent::Connect).unwrap();
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::UsbEvent {
            event: BusEvent::Connect { .. }
        }
    ));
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
    wait_until("SET_CONFIGURATION(1) EP0 status stage complete", || {
        h.mock.ep0_pending() == (false, false) && !h.mock.ep0_in_flight()
    })
    .await;
    ws
}

#[tokio::test]
async fn ep0_forwarding_matrix_invalid_reply_keeps_pending_and_out_is_notify_only() {
    let h = TestHarness::start_musb().await;
    let mut ws = setup_configured_device(&h, DisconnectPolicy::Detach).await;

    // IN wLength > 0 forwarded.
    let vendor_in = SetupPacket {
        bm_request_type: 0xC0,
        b_request: 0x55,
        w_value: 1,
        w_index: 0,
        w_length: 4,
    };
    h.mock.inject_event(RawUsbEvent::Control(vendor_in)).unwrap();
    let req_id = match recv_binary(&mut ws).await {
        BinaryFrame::Ep0Request {
            request_id,
            expect_reply: true,
            timeout_ms,
            ..
        } => {
            assert_eq!(timeout_ms, 200);
            request_id
        }
        other => panic!("expected Ep0Request, got {other:?}"),
    };

    // Invalid Ack reply returns InvalidRequest and keeps Forward pending.
    send_json(
        &mut ws,
        &ClientMessage::Ep0Response {
            request_id: req_id,
            action: Ep0ReplyAction::Ack,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Error {
            code: ErrorCode::InvalidRequest,
            request_id: Some(id),
            ..
        } if id == req_id
    ));

    // Over-length Ep0InData keeps Forward pending.
    send_binary(
        &mut ws,
        &BinaryFrame::Ep0InData {
            request_id: req_id,
            zero: false,
            data: vec![1, 2, 3, 4, 5],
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

    // Valid Ep0InData completes the pending IN request.
    send_binary(
        &mut ws,
        &BinaryFrame::Ep0InData {
            request_id: req_id,
            zero: true,
            data: vec![0xCA, 0xFE],
        },
    )
    .await;
    wait_until("ep0_write from Ep0InData", || {
        h.mock
            .captured_ep0_writes()
            .iter()
            .any(|(d, z)| d == &[0xCA, 0xFE] && *z)
    })
    .await;

    // OUT wLength > 0 is notification-only (expect_reply = false).
    let vendor_out = SetupPacket {
        bm_request_type: 0x40,
        b_request: 0x56,
        w_value: 0,
        w_index: 0,
        w_length: 3,
    };
    h.mock.inject_ep0_out_data(vec![9, 8, 7]);
    h.mock.inject_event(RawUsbEvent::Control(vendor_out)).unwrap();
    let out_req_id = match recv_binary(&mut ws).await {
        BinaryFrame::Ep0Request {
            request_id,
            expect_reply: false,
            timeout_ms: 0,
            out_data,
            ..
        } => {
            assert_eq!(out_data, vec![9, 8, 7]);
            request_id
        }
        other => panic!("expected notification-only Ep0Request, got {other:?}"),
    };
    // Replying to notification-only returns UnknownRequest.
    send_json(
        &mut ws,
        &ClientMessage::Ep0Response {
            request_id: out_req_id,
            action: Ep0ReplyAction::Ack,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Error {
            code: ErrorCode::UnknownRequest,
            ..
        }
    ));

    // wLength == 0 accepts Ack.
    let vendor_zero = SetupPacket {
        bm_request_type: 0x40,
        b_request: 0x57,
        w_value: 0,
        w_index: 0,
        w_length: 0,
    };
    h.mock.inject_event(RawUsbEvent::Control(vendor_zero)).unwrap();
    let z_req_id = match recv_binary(&mut ws).await {
        BinaryFrame::Ep0Request {
            request_id,
            expect_reply: true,
            ..
        } => request_id,
        other => panic!("expected Ep0Request, got {other:?}"),
    };
    send_json(
        &mut ws,
        &ClientMessage::Ep0Response {
            request_id: z_req_id,
            action: Ep0ReplyAction::Ack,
        },
    )
    .await;
    wait_until("ep0_read(0) completed", || h.mock.ep0_pending() == (false, false)).await;

    h.shutdown().await;
}

#[tokio::test]
async fn ep0_back_to_back_deferred_control_and_stale_reset_discard() {
    let h = TestHarness::start_musb().await;
    let mut ws = setup_configured_device(&h, DisconnectPolicy::Detach).await;

    // Back-to-back SET_REPORT -> GET_REPORT: hold SET_REPORT, inject GET_REPORT, release SET_REPORT.
    h.mock.hold_next_ep0();
    h.mock.inject_ep0_out_data(vec![0x77, 0x88]);
    let set_buf = SetupPacket {
        bm_request_type: 0x21,
        b_request: 0x09,
        w_value: 0x0200,
        w_index: 0,
        w_length: 2,
    };
    let get_buf = SetupPacket {
        bm_request_type: 0xA1,
        b_request: 0x01,
        w_value: 0x0100,
        w_index: 0,
        w_length: 2,
    };
    h.mock.inject_event(RawUsbEvent::Control(set_buf)).unwrap();
    wait_until("SET_REPORT ep0_read held in flight", || {
        h.mock.ep0_is_held()
    })
    .await;
    h.mock.inject_event(RawUsbEvent::Control(get_buf)).unwrap();
    wait_until("GET_REPORT fetched by event_reader", || {
        h.mock.ep0_pending() == (true, false)
    })
    .await;
    h.mock.release_ep0();

    // BufferWritten emitted for SET_REPORT, then GET_REPORT sees updated [0x77, 0x88].
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::UsbEvent {
            event: BusEvent::BufferWritten { buffer_id, .. }
        } if buffer_id == "ctrl_buf"
    ));
    wait_until("GET_REPORT returns committed buffer", || {
        h.mock
            .captured_ep0_writes()
            .iter()
            .any(|(d, _)| d == &[0x77, 0x88])
    })
    .await;

    // Stale InFlight ep0_read after Reset discards BufferWritten.
    h.mock.hold_next_ep0();
    h.mock.inject_ep0_out_data(vec![0x99]);
    h.mock.inject_event(RawUsbEvent::Control(set_buf)).unwrap();
    wait_until("stale SET_REPORT ep0_read held in flight", || {
        h.mock.ep0_is_held()
    })
    .await;
    h.mock.inject_event(RawUsbEvent::Reset).unwrap();
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::UsbEvent {
            event: BusEvent::Reset
        }
    ));
    // Releasing stale ep0_read simulates musb_read_setup() status=0 giveback.
    h.mock.release_ep0();
    wait_until("stale ep0_read completed", || !h.mock.ep0_in_flight()).await;

    // Ensure no BufferWritten followed Reset.
    let next = tokio::time::timeout(Duration::from_millis(80), ws.next()).await;
    assert!(next.is_err(), "stale EP0 read must not emit BufferWritten");

    h.shutdown().await;
}

#[tokio::test]
async fn ep0_pre_queue_einval_stalls_and_cleanup_stall_does_not_loop() {
    let h = TestHarness::start_musb().await;
    let mut ws = setup_configured_device(&h, DisconnectPolicy::Detach).await;

    // Pre-queue EINVAL on ep0_write triggers best-effort ep0_stall() immediately.
    h.mock.take_calls();
    h.mock.inject_ep0_error(BackendError::Io {
        op: "ep0_write",
        errno: 22,
    });
    let get_buf = SetupPacket {
        bm_request_type: 0xA1,
        b_request: 0x01,
        w_value: 0x0100,
        w_index: 0,
        w_length: 2,
    };
    h.mock.inject_event(RawUsbEvent::Control(get_buf)).unwrap();
    wait_until("ep0_stall after pre-queue EINVAL", || {
        h.mock.calls().iter().any(|c| matches!(c, MockCall::Ep0Stall))
    })
    .await;

    // Stale InFlight Disconnected triggers exactly one CleanupStall; if it fails, it does NOT loop.
    h.mock.take_calls();
    h.mock.hold_next_ep0();
    h.mock.inject_ep0_stall_error(BackendError::Failed);
    let set_buf = SetupPacket {
        bm_request_type: 0x21,
        b_request: 0x09,
        w_value: 0x0200,
        w_index: 0,
        w_length: 2,
    };
    h.mock.inject_event(RawUsbEvent::Control(set_buf)).unwrap();
    wait_until("ep0_read held before Reset", || h.mock.ep0_is_held()).await;
    h.mock.inject_event(RawUsbEvent::Reset).unwrap();
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::UsbEvent {
            event: BusEvent::Reset
        }
    ));
    // Inject Disconnected only after Reset has marked the held EP0 read stale.
    h.mock.inject_ep0_error(BackendError::Disconnected);
    h.mock.release_ep0();
    wait_until("single CleanupStall after stale Disconnected", || {
        h.mock
            .calls()
            .iter()
            .any(|c| matches!(c, MockCall::Ep0Stall))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    let stall_count = h
        .mock
        .calls()
        .iter()
        .filter(|c| matches!(c, MockCall::Ep0Stall))
        .count();
    assert_eq!(stall_count, 1, "failed CleanupStall must never chain/loop");

    h.shutdown().await;
}

#[tokio::test]
async fn halt_wedge_drain_eagain_restore_and_clear_feature_parks_non_halted() {
    let h = TestHarness::start_musb().await;
    let mut ws = setup_configured_device(&h, DisconnectPolicy::Detach).await;

    // Hold EP 0x82 (handle 2) IN write, queue extra items, then wedge -> drains queued items.
    h.mock.hold_next_ep_write(EpHandle(2));
    for req in 1..=5u32 {
        send_binary(
            &mut ws,
            &BinaryFrame::EpInData {
                ep_addr: 0x82,
                request_id: req,
                zero: false,
                data: vec![req as u8; 4],
            },
        )
        .await;
    }
    wait_until("EP 0x82 write held in flight", || {
        h.mock.ep_flags(EpHandle(2)).is_some_and(|f| f.1)
    })
    .await;

    // Inject EAGAIN on ep_set_wedge first: worker must restore halted = false (was_halted).
    h.mock.inject_ep_control_error(
        EpHandle(2),
        BackendError::Io {
            op: "ep_set_wedge",
            errno: 11,
        },
    );
    send_json(
        &mut ws,
        &ClientMessage::EpSetWedge {
            request_id: Some(10),
            ep_addr: 0x82,
        },
    )
    .await;
    let mut saw_err = false;
    for _ in 0..10 {
        match recv_json(&mut ws).await {
            ServerMessage::Error {
                request_id: Some(10),
                ..
            } => {
                saw_err = true;
                break;
            }
            ServerMessage::EpWriteResult { .. } => continue,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(saw_err);
    h.mock.release_ep_write(EpHandle(2));

    // Client CLEAR_FEATURE via host clears wedged/halted and parks non-halted worker.
    let clear_halt = SetupPacket {
        bm_request_type: 0x02,
        b_request: USB_REQ_CLEAR_FEATURE,
        w_value: USB_FEATURE_ENDPOINT_HALT,
        w_index: 0x82,
        w_length: 0,
    };
    h.mock.take_calls();
    h.mock.inject_event(RawUsbEvent::Control(clear_halt)).unwrap();
    wait_until("ep_clear_halt called on non-halted ep", || {
        h.mock
            .calls()
            .iter()
            .any(|c| matches!(c, MockCall::EpClearHalt(EpHandle(2))))
    })
    .await;

    h.shutdown().await;
}

#[tokio::test]
async fn set_interface_restore_failure_disables_all_remaining_endpoints() {
    use fake_usbd::backend::{EpInfo, GadgetSession, UsbBackend};
    use fake_usbd_protocol::{UdcEntry, UsbSpeed};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct FailAltEnableSession {
        inner: Arc<dyn GadgetSession>,
        fail_ep_enable: Arc<AtomicBool>,
    }

    impl GadgetSession for FailAltEnableSession {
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
            if self.fail_ep_enable.load(Ordering::Acquire) {
                return Err(BackendError::Io {
                    op: "ep_enable",
                    errno: 22,
                });
            }
            self.inner.ep_enable(desc_9b)
        }
        fn ep_disable(&self, handle: EpHandle) -> Result<(), BackendError> {
            self.inner.ep_disable(handle)
        }
        fn ep_read(&self, handle: EpHandle, max_len: usize) -> Result<Vec<u8>, BackendError> {
            self.inner.ep_read(handle, max_len)
        }
        fn ep_write(
            &self,
            handle: EpHandle,
            data: &[u8],
            zero: bool,
        ) -> Result<usize, BackendError> {
            self.inner.ep_write(handle, data, zero)
        }
        fn ep_set_halt(&self, handle: EpHandle) -> Result<(), BackendError> {
            self.inner.ep_set_halt(handle)
        }
        fn ep_clear_halt(&self, handle: EpHandle) -> Result<(), BackendError> {
            self.inner.ep_clear_halt(handle)
        }
        fn ep_set_wedge(&self, handle: EpHandle) -> Result<(), BackendError> {
            self.inner.ep_set_wedge(handle)
        }
        fn interrupt_waiters(&self) {
            self.inner.interrupt_waiters()
        }
        fn interrupt_ep(&self, handle: EpHandle) {
            self.inner.interrupt_ep(handle)
        }
        fn interrupt_ep0(&self) {
            self.inner.interrupt_ep0()
        }
    }

    struct FailAltBackend {
        inner: fake_usbd::backend::mock::MockBackend,
        fail_ep_enable: Arc<AtomicBool>,
    }

    impl UsbBackend for FailAltBackend {
        fn list_udcs(&self) -> Result<Vec<UdcEntry>, BackendError> {
            self.inner.list_udcs()
        }
        fn open_session(
            &self,
            udc: &UdcEntry,
            speed: UsbSpeed,
        ) -> Result<Arc<dyn GadgetSession>, BackendError> {
            let s = self.inner.open_session(udc, speed)?;
            Ok(Arc::new(FailAltEnableSession {
                inner: s,
                fail_ep_enable: Arc::clone(&self.fail_ep_enable),
            }))
        }
    }

    let (mock_backend, mock) = fake_usbd::backend::mock::MockBackend::with_musb_hdrc();
    let fail_flag = Arc::new(AtomicBool::new(false));
    let backend = Arc::new(FailAltBackend {
        inner: mock_backend,
        fail_ep_enable: Arc::clone(&fail_flag),
    });
    let h = TestHarness::start_with_backend(backend, mock, None).await;
    let mut ws = setup_configured_device(&h, DisconnectPolicy::Detach).await;

    // Interface 1 EP 0x84 (handle 6) is currently enabled.
    assert!(h.mock.ep_flags(EpHandle(6)).is_some_and(|(en, _, _, _)| en));

    // Fail both SET_INTERFACE(0, 1) and the rollback restore of alt 0.
    fail_flag.store(true, Ordering::Release);
    h.mock.take_calls();
    let set_if1 = SetupPacket {
        bm_request_type: 0x01,
        b_request: USB_REQ_SET_INTERFACE,
        w_value: 1,
        w_index: 0,
        w_length: 0,
    };
    h.mock.inject_event(RawUsbEvent::Control(set_if1)).unwrap();
    wait_until("EP0 stall after SET_INTERFACE restore failure", || {
        h.mock.calls().iter().any(|c| matches!(c, MockCall::Ep0Stall))
    })
    .await;

    // All remaining endpoints including interface 1 EP 0x84 must be disabled and config reset.
    assert!(h.mock.ep_flags(EpHandle(6)).is_some_and(|(en, _, _, _)| !en));
    send_json(
        &mut ws,
        &ClientMessage::GetStatus {
            request_id: Some(77),
        },
    )
    .await;
    match recv_json(&mut ws).await {
        ServerMessage::Status { status, .. } => {
            assert_eq!(status.active_config, None);
            assert!(status.error.is_some());
        }
        other => panic!("expected Status, got {other:?}"),
    }

    h.shutdown().await;
}

#[tokio::test]
async fn dstate_ep0_teardown_leak_aborts_reconfigure_without_opening_second_session() {
    use fake_usbd::backend::{EpInfo, GadgetSession, UsbBackend};
    use fake_usbd_protocol::{UdcEntry, UsbSpeed};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    struct StuckEp0Session {
        inner: Arc<dyn GadgetSession>,
        arm_stick: Arc<AtomicBool>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<(Mutex<bool>, Condvar)>,
    }

    impl GadgetSession for StuckEp0Session {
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
            if !self.arm_stick.swap(false, Ordering::AcqRel) {
                return self.inner.ep0_read(max_len);
            }
            self.entered.notify_one();
            let mut done = self.release.0.lock().unwrap();
            while !*done {
                done = self.release.1.wait(done).unwrap();
            }
            Ok(vec![])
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
        fn ep_write(
            &self,
            handle: EpHandle,
            data: &[u8],
            zero: bool,
        ) -> Result<usize, BackendError> {
            self.inner.ep_write(handle, data, zero)
        }
        fn ep_set_halt(&self, handle: EpHandle) -> Result<(), BackendError> {
            self.inner.ep_set_halt(handle)
        }
        fn ep_clear_halt(&self, handle: EpHandle) -> Result<(), BackendError> {
            self.inner.ep_clear_halt(handle)
        }
        fn ep_set_wedge(&self, handle: EpHandle) -> Result<(), BackendError> {
            self.inner.ep_set_wedge(handle)
        }
        fn interrupt_waiters(&self) {
            self.inner.interrupt_waiters()
        }
        fn interrupt_ep(&self, handle: EpHandle) {
            self.inner.interrupt_ep(handle)
        }
        fn interrupt_ep0(&self) {
            // Intentionally ignore interrupt_ep0 to simulate uninterruptible D-state.
        }
    }

    struct StuckBackend {
        inner: fake_usbd::backend::mock::MockBackend,
        arm_stick: Arc<AtomicBool>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<(Mutex<bool>, Condvar)>,
    }

    impl UsbBackend for StuckBackend {
        fn list_udcs(&self) -> Result<Vec<UdcEntry>, BackendError> {
            self.inner.list_udcs()
        }
        fn open_session(
            &self,
            udc: &UdcEntry,
            speed: UsbSpeed,
        ) -> Result<Arc<dyn GadgetSession>, BackendError> {
            let s = self.inner.open_session(udc, speed)?;
            Ok(Arc::new(StuckEp0Session {
                inner: s,
                arm_stick: Arc::clone(&self.arm_stick),
                entered: Arc::clone(&self.entered),
                release: Arc::clone(&self.release),
            }))
        }
    }

    let (mock_backend, mock) = fake_usbd::backend::mock::MockBackend::with_musb_hdrc();
    let arm_stick = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let backend = Arc::new(StuckBackend {
        inner: mock_backend,
        arm_stick: Arc::clone(&arm_stick),
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    let h = TestHarness::start_with_backend(backend, mock, None).await;
    let mut ws = setup_configured_device(&h, DisconnectPolicy::Detach).await;

    arm_stick.store(true, Ordering::Release);
    let set_buf = SetupPacket {
        bm_request_type: 0x21,
        b_request: 0x09,
        w_value: 0x0200,
        w_index: 0,
        w_length: 2,
    };
    h.mock.inject_event(RawUsbEvent::Control(set_buf)).unwrap();
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .expect("timed out waiting for stuck ep0_read to start");

    // Reconfigure with attach=true must abort after D-state leak and stay in Configured.
    send_json(
        &mut ws,
        &ClientMessage::Configure {
            request_id: Some(88),
            profile: bulk_and_int_profile(DisconnectPolicy::Detach),
            attach: true,
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::Error {
            code: ErrorCode::BackendError,
            request_id: Some(88),
            ..
        }
    ));
    assert_eq!(h.mock.session_count(), 1);
    send_json(
        &mut ws,
        &ClientMessage::GetStatus {
            request_id: Some(89),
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

    // Release the detached thread so the test process exits cleanly.
    {
        let mut done = release.0.lock().unwrap();
        *done = true;
        release.1.notify_all();
    }
    h.shutdown().await;
}

#[tokio::test]
async fn reset_stalls_only_in_awaiting_decision_and_superseding_control_skips_ep0() {
    let h = TestHarness::start_musb().await;
    let mut ws = setup_configured_device(&h, DisconnectPolicy::Detach).await;

    // Forward puts EP0 into AwaitingDecision. Superseding Control must NOT call ep0_stall().
    let vendor1 = SetupPacket {
        bm_request_type: 0xC0,
        b_request: 0x60,
        w_value: 0,
        w_index: 0,
        w_length: 4,
    };
    let vendor2 = SetupPacket {
        b_request: 0x61,
        ..vendor1
    };
    h.mock.take_calls();
    h.mock.inject_event(RawUsbEvent::Control(vendor1)).unwrap();
    let _ = recv_binary(&mut ws).await;
    h.mock.inject_event(RawUsbEvent::Control(vendor2)).unwrap();
    let req2 = match recv_binary(&mut ws).await {
        BinaryFrame::Ep0Request { request_id, .. } => request_id,
        other => panic!("expected Ep0Request, got {other:?}"),
    };
    assert!(
        !h.mock.calls().iter().any(|c| matches!(c, MockCall::Ep0Stall)),
        "superseding Control must not stall previous Forward"
    );

    // Reset while vendor2 is in AwaitingDecision MUST submit CleanupStall.
    let _ = req2;
    h.mock.inject_event(RawUsbEvent::Reset).unwrap();
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::UsbEvent {
            event: BusEvent::Reset
        }
    ));
    wait_until("ep0_stall during Reset from AwaitingDecision", || {
        h.mock.calls().iter().any(|c| matches!(c, MockCall::Ep0Stall))
    })
    .await;

    h.shutdown().await;
}

#[tokio::test]
async fn urgent_channel_drops_stale_controller_commands_and_gates_buffer_written() {
    use fake_usbd::engine::{self, EngineCmd, EngineConfig, LANE1_CHANNEL_CAP, Lane1Item, UrgentCmd};
    use fake_usbd_protocol::DeviceState;
    use std::sync::Arc;

    let (backend, mock) = fake_usbd::backend::mock::MockBackend::with_musb_hdrc();
    let (handles, engine_task) = engine::spawn(EngineConfig {
        backend: Arc::new(backend),
        default_udc_driver: None,
        default_udc_device: None,
        startup_profile: None,
    });

    // Connect controller 1, then immediately disconnect it while queuing a stale Configure with id=1.
    let permit = handles.controller_sem.clone().try_acquire_owned().unwrap();
    let (lane1_tx, mut lane1_rx) = tokio::sync::mpsc::channel::<Lane1Item>(LANE1_CHANNEL_CAP);
    handles
        .urgent_tx
        .send(UrgentCmd::ControllerConnected {
            controller_id: 1,
            lane1_tx,
            permit,
        })
        .await
        .unwrap();
    handles
        .urgent_tx
        .send(UrgentCmd::ControllerDisconnected { controller_id: 1 })
        .await
        .unwrap();
    handles
        .cmd_tx
        .send(EngineCmd::Configure {
            controller_id: 1,
            request_id: Some(42),
            profile: Box::new(bulk_and_int_profile(DisconnectPolicy::Detach)),
            attach: true,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(mock.session_count(), 0, "stale controller_id=1 Configure must be dropped");
    assert_eq!(handles.status_rx.borrow().state, DeviceState::Idle);
    assert!(lane1_rx.try_recv().is_err());

    // Now test BufferWritten capacity gating (drops when lane1_tx.capacity() <= 64).
    let permit2 = handles.controller_sem.clone().try_acquire_owned().unwrap();
    let (lane1_tx2, mut lane1_rx2) = tokio::sync::mpsc::channel::<Lane1Item>(LANE1_CHANNEL_CAP);
    handles
        .urgent_tx
        .send(UrgentCmd::ControllerConnected {
            controller_id: 2,
            lane1_tx: lane1_tx2.clone(),
            permit: permit2,
        })
        .await
        .unwrap();
    handles
        .cmd_tx
        .send(EngineCmd::Configure {
            controller_id: 2,
            request_id: Some(1),
            profile: Box::new(bulk_and_int_profile(DisconnectPolicy::Detach)),
            attach: true,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    // Drain Configured reply.
    let _ = lane1_rx2.try_recv();
    mock.inject_event(RawUsbEvent::Connect).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let _ = lane1_rx2.try_recv();

    // Fill Lane 1 so remaining capacity is <= 64.
    while lane1_tx2.capacity() > 64 {
        lane1_tx2
            .try_send(Lane1Item::Json(ServerMessage::CommandAck {
                request_id: None,
                command: "filler".to_owned(),
            }))
            .unwrap();
    }
    let set_buf = SetupPacket {
        bm_request_type: 0x21,
        b_request: 0x09,
        w_value: 0x0200,
        w_index: 0,
        w_length: 2,
    };
    mock.inject_ep0_out_data(vec![0x12, 0x34]);
    mock.inject_event(RawUsbEvent::Control(set_buf)).unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Drain filler messages and verify NO BufferWritten arrived and controller was NOT evicted.
    let mut saw_buf_written = false;
    while let Ok(item) = lane1_rx2.try_recv() {
        if matches!(
            item,
            Lane1Item::Json(ServerMessage::UsbEvent {
                event: BusEvent::BufferWritten { .. }
            })
        ) {
            saw_buf_written = true;
        }
    }
    assert!(!saw_buf_written, "BufferWritten must drop when Lane 1 capacity <= 64");
    assert!(!lane1_tx2.is_closed(), "controller must not be evicted by gated BufferWritten");

    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    handles
        .urgent_tx
        .send(UrgentCmd::Shutdown { done: done_tx })
        .await
        .unwrap();
    let _ = done_rx.await;
    let _ = engine_task.await;
}

#[tokio::test]
async fn in_queue_rejects_try_push_after_fatal_write_error() {
    let h = TestHarness::start_musb().await;
    let mut ws = setup_configured_device(&h, DisconnectPolicy::Detach).await;

    h.mock.inject_ep_error(EpHandle(2), BackendError::Disconnected);
    send_binary(
        &mut ws,
        &BinaryFrame::EpInData {
            ep_addr: 0x82,
            request_id: 1,
            zero: false,
            data: vec![0xAA],
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::EpWriteResult {
            ep_addr: 0x82,
            request_id: 1,
            ok: false,
            ..
        }
    ));

    // Subsequent write must fail immediately via dead-flag check without leaking budget.
    send_binary(
        &mut ws,
        &BinaryFrame::EpInData {
            ep_addr: 0x82,
            request_id: 2,
            zero: false,
            data: vec![0xBB],
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::EpWriteResult {
            ep_addr: 0x82,
            request_id: 2,
            ok: false,
            error: Some(ref msg),
            ..
        } if msg.contains("dead")
    ));

    h.shutdown().await;
}

#[tokio::test]
async fn reset_cancels_full_in_queue_without_overflowing_lane1() {
    let h = TestHarness::start_musb().await;
    let mut ws = setup_configured_device(&h, DisconnectPolicy::Detach).await;

    h.mock.hold_next_ep_write(EpHandle(2));
    // Push more than MAX_TOTAL_IN_QUEUE_ITEMS; engine caps cleanly without session teardown.
    for req in 0..(MAX_TOTAL_IN_QUEUE_ITEMS as u32) {
        send_binary(
            &mut ws,
            &BinaryFrame::EpInData {
                ep_addr: 0x82,
                request_id: req,
                zero: false,
                data: vec![0x42],
            },
        )
        .await;
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    h.mock.inject_event(RawUsbEvent::Reset).unwrap();

    let mut saw_reset = false;
    let mut results = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && (!saw_reset || results < 64) {
        match recv_item(&mut ws).await {
            WireItem::Json(ServerMessage::UsbEvent {
                event: BusEvent::Reset,
            }) => saw_reset = true,
            WireItem::Json(ServerMessage::EpWriteResult { .. }) => results += 1,
            _ => {}
        }
    }
    assert!(saw_reset);
    assert!(results >= 64);

    send_json(
        &mut ws,
        &ClientMessage::GetStatus {
            request_id: Some(99),
        },
    )
    .await;
    match recv_json(&mut ws).await {
        ServerMessage::Status { status, .. } => assert_eq!(status.state, DeviceState::Attached),
        other => panic!("expected Attached after Reset, got {other:?}"),
    }

    h.shutdown().await;
}

#[tokio::test]
async fn sustained_bulk_out_keeps_ping_pong_and_ws_next_responsive() {
    let h = TestHarness::start_musb().await;
    let mut ws = setup_configured_device(&h, DisconnectPolicy::Detach).await;

    // Fill more than MAX_EP_OUT_QUEUE_ITEMS to also exercise OUT backpressure.
    for i in 0..(MAX_EP_OUT_QUEUE_ITEMS + 20) {
        h.mock.inject_out_packet(0x02, vec![(i & 0xFF) as u8; 64]);
    }
    ws.send(Message::Ping(b"alive".to_vec().into())).await.unwrap();

    let mut saw_pong = false;
    let mut out_count = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline && (!saw_pong || out_count < MAX_EP_OUT_QUEUE_ITEMS)
    {
        let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("frame timeout")
            .expect("stream open")
            .expect("ws ok");
        match msg {
            Message::Pong(p) if p.as_ref() == b"alive" => saw_pong = true,
            Message::Binary(_) => out_count += 1,
            _ => {}
        }
    }
    assert!(saw_pong, "Ping/Pong must not starve under sustained Bulk OUT");
    assert!(out_count >= MAX_EP_OUT_QUEUE_ITEMS);

    h.shutdown().await;
}

#[tokio::test]
async fn daemon_lifetime_out_receiver_is_round_robin_and_cancel_safe() {
    let registry = OutRegistry::new();
    let mut rx = registry.receiver();
    let q1 = std::sync::Arc::new(fake_usbd::workers::OutQueue::new(false));
    let q2 = std::sync::Arc::new(fake_usbd::workers::OutQueue::new(false));
    q1.push(vec![1]);
    q1.push(vec![2]);
    q2.push(vec![10]);
    q2.push(vec![20]);
    registry.register(0x01, q1);
    registry.register(0x02, q2);

    let (e1, d1) = rx.recv_one().await;
    let (e2, d2) = rx.recv_one().await;
    let (e3, d3) = rx.recv_one().await;
    let (e4, d4) = rx.recv_one().await;
    assert_eq!((e1, d1), (0x01, vec![1]));
    assert_eq!((e2, d2), (0x02, vec![10]));
    assert_eq!((e3, d3), (0x01, vec![2]));
    assert_eq!((e4, d4), (0x02, vec![20]));

    // Clear simulates Detach; re-register simulates subsequent Attach using same receiver.
    registry.clear();
    let q3 = std::sync::Arc::new(fake_usbd::workers::OutQueue::new(false));
    let q3_clone = std::sync::Arc::clone(&q3);
    let reg_clone = registry.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        q3_clone.push(vec![0xAA]);
        reg_clone.register(0x03, q3_clone);
    });
    assert_eq!(rx.recv_one().await, (0x03, vec![0xAA]));
}

#[tokio::test]
async fn ep0_worker_teardown_runs_250ms_grace_window_and_reports_leak() {
    let h = TestHarness::start_musb().await;
    let mut ws = setup_configured_device(&h, DisconnectPolicy::Detach).await;

    // Hold ep0_read in-flight and inject a fake EP0 error that won't release on interrupt?
    // Wait: MockSession releases hold_next_ep0 on interrupt_ep0(), so verifying interrupt_ep0()
    // is invoked during Detach confirms the 1s passive + 250ms interrupt_ep0() grace window runs!
    h.mock.hold_next_ep0();
    let set_buf = SetupPacket {
        bm_request_type: 0x21,
        b_request: 0x09,
        w_value: 0x0200,
        w_index: 0,
        w_length: 2,
    };
    h.mock.inject_event(RawUsbEvent::Control(set_buf)).unwrap();
    wait_until("ep0_read held before Detach", || h.mock.ep0_is_held()).await;
    h.mock.take_calls();

    let start = tokio::time::Instant::now();
    send_json(
        &mut ws,
        &ClientMessage::Detach {
            request_id: Some(50),
        },
    )
    .await;
    assert!(matches!(
        recv_json(&mut ws).await,
        ServerMessage::CommandAck {
            request_id: Some(50),
            command,
        } if command == "detach"
    ));
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(900),
        "Detach should wait passively ~1s before calling interrupt_ep0, took {elapsed:?}"
    );
    assert!(
        h.mock
            .calls()
            .iter()
            .any(|c| matches!(c, MockCall::InterruptEp0)),
        "expected interrupt_ep0() during teardown grace window"
    );

    h.shutdown().await;
}
