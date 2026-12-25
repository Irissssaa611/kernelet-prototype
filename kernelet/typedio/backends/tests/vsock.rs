// SPDX-License-Identifier: MPL-2.0
#[path = "../../core/tests/support/mod.rs"]
mod support;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use typed_io::{
    EncodeCx, Message,
    abi::*,
    host::{Instance, Registry, pipe::Notifier},
    wire_bytes, wire_from_bytes,
};
use typed_io_backends::vsock::Router;
use typed_io_protocols::vsock::*;
struct Wake(AtomicUsize);
impl Notifier for Wake {
    fn notify(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}
fn wake() -> Arc<dyn Notifier> {
    Arc::new(Wake(AtomicUsize::new(0)))
}
fn address(cid: u32, port: u32) -> Address {
    Address {
        cid: ContextId(cid),
        port: Port(port),
    }
}
#[test]
fn host_stream_backlog_nonblock_half_close_and_poll() {
    let r = Router::new().unwrap();
    let server = r.open(wake()).unwrap();
    r.bind(server, 8000).unwrap();
    r.listen(server, 1).unwrap();
    assert!(matches!(r.accept(server, wake()), Err(EAGAIN)));
    let client = r.open(wake()).unwrap();
    r.connect(client, address(2, 8000)).unwrap();
    let refused = r.open(wake()).unwrap();
    assert_eq!(r.connect(refused, address(2, 8000)), Err(111));
    r.close(refused);
    let (peer, name) = r.accept(server, wake()).unwrap();
    assert_eq!(name.cid.0, 2);
    let tx = r.connected(client).unwrap();
    let rx = r.connected(peer).unwrap();
    let bytes = vec![0x52u8; 65536];
    let mut out = vec![0u8; 65536];
    assert_eq!(rx.read(out.as_mut_ptr() as u64, out.len()), Err(EAGAIN));
    let mut filled = 0;
    loop {
        match tx.write(bytes.as_ptr() as u64, bytes.len()) {
            Ok(n) => filled += n,
            Err(EAGAIN) => break,
            other => panic!("unexpected write: {other:?}"),
        }
    }
    assert_eq!(filled, DEFAULT_PIPE_CAPACITY);
    assert_eq!(tx.poll() & 4, 0);
    for _ in 0..filled / bytes.len() {
        assert_eq!(rx.read(out.as_mut_ptr() as u64, out.len()), Ok(out.len()));
        assert!(out == bytes, "stream bytes differ");
    }
    assert_ne!(tx.poll() & 4, 0);
    assert_eq!(tx.write(bytes.as_ptr() as u64, 3), Ok(3));
    r.shutdown(client, ShutdownDirection::Send).unwrap();
    assert_eq!(tx.write(bytes.as_ptr() as u64, 1), Err(EPIPE));
    assert_eq!(rx.read(out.as_mut_ptr() as u64, 10), Ok(3));
    assert_eq!(rx.read(out.as_mut_ptr() as u64, 10), Ok(0));
    assert_ne!(rx.poll() & 0x2000, 0);
    r.close(client);
    assert_eq!(rx.write(bytes.as_ptr() as u64, 1), Err(EPIPE));
    r.close(peer);
    r.close(server);
    eprintln!("PASS vsock host backlog/nonblock/throughput/half-close/poll");
}
static ROUTER: std::sync::Mutex<Option<Arc<Router>>> = std::sync::Mutex::new(None);
fn factory(id: u32, _: u32, cid: u64) -> Result<typed_io::host::Attachment, i32> {
    ROUTER
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .attachment(id, VsockConfig::new(cid as u32))
}
fn open_queue(i: &Arc<Instance>) -> u64 {
    let o = QueueOptions {
        depth: 16,
        buffer_slots: 0,
        max_buffer_pages: 1,
        reserved: 0,
        digests: Digests {
            config: VsockConfig::DIGEST,
            request: VsockRequest::DIGEST,
            reply: VsockReply::DIGEST,
        },
    };
    let q = i.service(0, OPEN_QUEUE, [0, &o as *const _ as u64, 0, 0]);
    assert!(q > 0, "open: {q}");
    q as u64
}
fn submit(i: &Arc<Instance>, q: u64, r: VsockRequest, tag: u64) {
    let w = r.encode(&mut EncodeCx::default()).unwrap();
    let bytes = wire_bytes::<VsockRequest>(&w);
    let result = i.service(
        0,
        SUBMIT,
        [q, bytes.as_ptr() as u64, bytes.len() as u64, tag],
    );
    assert!(result > 0, "submit: {result}");
}
fn pop(i: &Arc<Instance>, q: u64) -> PopOut {
    let mut out = PopOut::default();
    assert_eq!(i.service(0, POP, [q, &mut out as *mut _ as u64, 0, 0]), 1);
    assert_eq!(out.error, 0);
    out
}
#[test]
fn image_handshake_transfer_service_and_detach_reset() {
    let router = Router::new().unwrap();
    *ROUTER.lock().unwrap() = Some(router.clone());
    let mock = Box::new(support::MockHost::new());
    // SAFETY: MockHost lives through detach and every test service.
    let instance = unsafe { Instance::new(&*mock as *const _ as usize) }.unwrap();
    let mut registry = Registry::new().unwrap();
    registry.register(4, factory).unwrap();
    registry.attach(&instance, 4, 0, 3).unwrap();
    assert!(matches!(router.attachment(9, VsockConfig::new(3)), Err(98)));
    let mut config_bytes = [0u8; core::mem::size_of::<<VsockConfig as Message>::Wire>()];
    assert_eq!(
        instance.service(
            0,
            GET_CONFIG,
            [
                0,
                config_bytes.as_mut_ptr() as u64,
                config_bytes.len() as u64,
                0
            ]
        ),
        0
    );
    let config = wire_from_bytes::<VsockConfig>(&config_bytes).unwrap();
    let epoch = (u32::from_le_bytes(config.v0_f5) as u64) << 32;
    let listener = router.open(wake()).unwrap();
    router.bind(listener, 8000).unwrap();
    router.listen(listener, 2).unwrap();
    let send = open_queue(&instance);
    let receive = open_queue(&instance);
    submit(&instance, receive, VsockRequest::ReceiveEvent, 1);
    let flow = Flow {
        source: address(3, 5000),
        destination: address(2, 8000),
    };
    submit(
        &instance,
        send,
        VsockRequest::SendControl(VsockControlMessage {
            flow,
            attempt: AttemptId(epoch | 1),
            kind: VsockControlKind::ConnectOffer,
        }),
        2,
    );
    let sent = pop(&instance, send);
    assert_eq!(u32::from_le_bytes(sent.reply[..4].try_into().unwrap()), 0);
    let event = pop(&instance, receive);
    let w = wire_from_bytes::<VsockReply>(&event.reply[..event.reply_len as usize]).unwrap();
    // Derived enum wire fields are stable, public plain data. Established tx/rx
    // are the last two eight-byte fields in the nested event variant.
    let tx = u64::from_le_bytes(w.v1_f0.v1_f2);
    let rx = u64::from_le_bytes(w.v1_f0.v1_f3);
    assert_ne!(tx & PIPE_SOURCE, 0);
    assert_ne!(rx & PIPE_SOURCE, 0);
    let (peer, _) = router.accept(listener, wake()).unwrap();
    let host = router.connected(peer).unwrap();
    let mut reservation = PipeReservation::default();
    assert_eq!(
        instance.service(
            0,
            PIPE_RESERVE,
            [tx, 4, &mut reservation as *mut _ as u64, 0]
        ),
        1
    );
    // SAFETY: The reservation grants four exclusively writable host bytes.
    unsafe { std::ptr::copy_nonoverlapping(b"test".as_ptr(), reservation.address as *mut u8, 4) };
    assert_eq!(
        instance.service(0, PIPE_COMMIT, [tx, reservation.token, 4, 0]),
        0
    );
    let mut out = [0; 4];
    assert_eq!(host.read(out.as_mut_ptr() as u64, 4), Ok(4));
    assert_eq!(&out, b"test");
    assert_eq!(
        instance.service(0, PIPE_COMMIT, [tx, reservation.token, 4, 0]),
        -(EINVAL as i64)
    );
    let mut copied = PipeCopy {
        address: b"fast".as_ptr() as u64,
        len: 4,
        flags: 1,
        ..Default::default()
    };
    assert_eq!(
        instance.service(0, PIPE_COPY, [tx, &mut copied as *mut _ as u64, 0, 0]),
        0
    );
    assert_eq!(
        (copied.bytes, copied.fault, copied.status),
        (4, u64::MAX, 0)
    );
    assert_eq!(host.read(out.as_mut_ptr() as u64, 4), Ok(4));
    assert_eq!(&out, b"fast");
    assert_eq!(host.write(b"peek".as_ptr() as u64, 4), Ok(4));
    let mut copied = PipeCopy {
        address: out.as_mut_ptr() as u64,
        len: 4,
        flags: 2,
        ..Default::default()
    };
    assert_eq!(
        instance.service(0, PIPE_COPY, [rx, &mut copied as *mut _ as u64, 0, 0]),
        0
    );
    assert_eq!(&out, b"peek");
    assert_eq!(copied.bytes, 4);
    let mut copied = PipeCopy {
        address: out.as_mut_ptr() as u64,
        len: 4,
        ..Default::default()
    };
    assert_eq!(
        instance.service(0, PIPE_COPY, [rx, &mut copied as *mut _ as u64, 0, 0]),
        0
    );
    assert_eq!(copied.bytes, 4);
    assert_eq!(&out, b"peek");
    let mut copied = PipeCopy {
        address: 0,
        len: 4,
        flags: 1,
        ..Default::default()
    };
    assert_eq!(
        instance.service(0, PIPE_COPY, [tx, &mut copied as *mut _ as u64, 0, 0]),
        0
    );
    assert_eq!((copied.bytes, copied.fault), (0, 0));
    // A fault finalizes its claim; a subsequent reservation must succeed.
    assert_eq!(
        instance.service(
            0,
            PIPE_RESERVE,
            [tx, 4, &mut reservation as *mut _ as u64, 0]
        ),
        1
    );
    assert_eq!(
        instance.service(0, PIPE_CANCEL, [tx, reservation.token, 0, 0]),
        0
    );
    check_image_notifications(&instance, &host, rx, &mock);
    eprintln!("PASS combined pipe copy, peek, fault cancellation and progress");
    // A second attachment accepts an explicitly routed offer.
    let mock_b = Box::new(support::MockHost::new());
    // SAFETY: This mock outlives the second instance and its service calls.
    let instance_b = unsafe { Instance::new(&*mock_b as *const _ as usize) }.unwrap();
    registry.attach(&instance_b, 4, 0, 4).unwrap();
    let send_b = open_queue(&instance_b);
    let receive_b = open_queue(&instance_b);
    let cross = Flow {
        source: address(3, 5001),
        destination: address(4, 8001),
    };
    submit(&instance_b, receive_b, VsockRequest::ReceiveEvent, 1);
    submit(
        &instance,
        send,
        VsockRequest::SendControl(VsockControlMessage {
            flow: cross,
            attempt: AttemptId(epoch | 2),
            kind: VsockControlKind::ConnectOffer,
        }),
        3,
    );
    pop(&instance, send);
    let offer = pop(&instance_b, receive_b);
    let offer = wire_from_bytes::<VsockReply>(&offer.reply[..offer.reply_len as usize]).unwrap();
    assert_eq!(u32::from_le_bytes(offer.v1_f0.tag), 0);
    submit(
        &instance_b,
        send_b,
        VsockRequest::SendControl(VsockControlMessage {
            flow: cross.reverse(),
            attempt: AttemptId(epoch | 2),
            kind: VsockControlKind::ConnectAccept,
        }),
        2,
    );
    pop(&instance_b, send_b);
    submit(&instance, receive, VsockRequest::ReceiveEvent, 4);
    submit(&instance_b, receive_b, VsockRequest::ReceiveEvent, 3);
    let a = pop(&instance, receive);
    let b = pop(&instance_b, receive_b);
    let a = wire_from_bytes::<VsockReply>(&a.reply[..a.reply_len as usize]).unwrap();
    let b = wire_from_bytes::<VsockReply>(&b.reply[..b.reply_len as usize]).unwrap();
    let a_tx = u64::from_le_bytes(a.v1_f0.v1_f2);
    let b_rx = u64::from_le_bytes(b.v1_f0.v1_f3);
    let mut claim = PipeReservation::default();
    assert_eq!(
        instance.service(0, PIPE_RESERVE, [a_tx, 3, &mut claim as *mut _ as u64, 0]),
        1
    );
    // SAFETY: The producer reservation exclusively grants these three bytes.
    unsafe { std::ptr::copy_nonoverlapping(b"abc".as_ptr(), claim.address as *mut u8, 3) };
    assert_eq!(
        instance.service(0, PIPE_COMMIT, [a_tx, claim.token, 3, 0]),
        0
    );
    assert_eq!(
        instance_b.service(0, PIPE_RESERVE, [b_rx, 3, &mut claim as *mut _ as u64, 0]),
        1
    );
    let mut cross_bytes = [0u8; 3];
    // SAFETY: The consumer reservation retains this published range until commit.
    unsafe {
        std::ptr::copy_nonoverlapping(claim.address as *const u8, cross_bytes.as_mut_ptr(), 3)
    };
    assert_eq!(&cross_bytes, b"abc");
    assert_eq!(
        instance_b.service(0, PIPE_COMMIT, [b_rx, claim.token, 3, 0]),
        0
    );
    instance_b.detach();
    let mut readiness = PipeReadiness::default();
    assert_eq!(
        instance.service(
            0,
            PIPE_READINESS,
            [a_tx, &mut readiness as *mut _ as u64, 0, 0]
        ),
        0
    );
    assert_ne!(readiness.flags & 2, 0);
    eprintln!("PASS vsock kernelet-to-kernelet handshake/data/detach");
    submit(&instance, receive, VsockRequest::ReceiveEvent, 5);
    pop(&instance, receive); // Failed event from detaching CID 4.
    let abandoned = Flow {
        source: address(3, 5002),
        destination: address(2, 8000),
    };
    submit(
        &instance,
        send,
        VsockRequest::SendControl(VsockControlMessage {
            flow: abandoned,
            attempt: AttemptId(epoch | 3),
            kind: VsockControlKind::ConnectOffer,
        }),
        6,
    );
    pop(&instance, send);
    submit(&instance, receive, VsockRequest::ReceiveEvent, 7);
    assert_eq!(
        instance.service(
            0,
            PIPE_READINESS,
            [PIPE_SOURCE + 4, &mut readiness as *mut _ as u64, 0, 0]
        ),
        -(ENOENT as i64)
    );
    let (abandoned_peer, _) = router.accept(listener, wake()).unwrap();
    let abandoned_host = router.connected(abandoned_peer).unwrap();
    assert_eq!(instance.service(0, CLOSE_QUEUE, [receive, 0, 0, 0]), 0);
    assert_eq!(
        abandoned_host.read(out.as_mut_ptr() as u64, 4),
        Err(ECONNRESET)
    );
    assert_eq!(
        instance.service(
            0,
            PIPE_READINESS,
            [PIPE_SOURCE + 4, &mut readiness as *mut _ as u64, 0, 0]
        ),
        -(ENOENT as i64)
    );
    router.close(abandoned_peer);
    eprintln!("PASS vsock provisional-endpoints/closed-queue-transfer-abort");
    let mut copied = PipeCopy {
        address: b"last".as_ptr() as u64,
        len: 4,
        flags: 1,
        ..Default::default()
    };
    assert_eq!(
        instance.service(0, PIPE_COPY, [tx, &mut copied as *mut _ as u64, 0, 0]),
        0
    );
    assert_eq!(copied.bytes, 4);
    assert_eq!(instance.service(0, BIND_IRQ, [tx, 42, 0, 0]), 0);
    assert_eq!(
        instance.service(
            0,
            PIPE_SET_INTEREST,
            [tx, PIPE_SPACE_AVAILABLE as u64, 1, 0]
        ),
        0
    );
    assert!(instance.service(0, TAKE_EVENTS, [tx, 0, 0, 0]) >= 0);
    assert_eq!(instance.service(0, REARM, [tx, 0, 0, 0]), 1);
    assert_eq!(instance.service(0, PIPE_CLOSE, [tx, 0, 0, 0]), 0);
    let notifications = mock.notification_count();
    assert_eq!(host.read(out.as_mut_ptr() as u64, 4), Ok(4));
    assert_eq!(&out, b"last");
    assert_eq!(mock.notification_count(), notifications);
    eprintln!("PASS pipe retirement clears IRQ route before peer drains buffered data");
    instance.detach();
    assert_eq!(host.read(out.as_mut_ptr() as u64, 4), Err(ECONNRESET));
    assert_ne!(host.poll() & 8, 0);
    router.close(peer);
    router.close(listener);
    *ROUTER.lock().unwrap() = None;
    eprintln!("PASS vsock image handshake/endpoint-transfer/pipe-services/detach-reset");
}

#[test]
fn host_notifications_are_demand_driven_in_both_directions() {
    let r = Router::new().unwrap();
    let listener_wake = Arc::new(Wake(AtomicUsize::new(0)));
    let a_wake = Arc::new(Wake(AtomicUsize::new(0)));
    let b_wake = Arc::new(Wake(AtomicUsize::new(0)));
    let listener = r.open(listener_wake.clone()).unwrap();
    r.bind(listener, 9000).unwrap();
    r.listen(listener, 4).unwrap();
    let a_id = r.open(a_wake.clone()).unwrap();
    r.connect(a_id, address(2, 9000)).unwrap();
    assert_eq!(listener_wake.0.load(Ordering::Relaxed), 0);
    assert_eq!(a_wake.0.load(Ordering::Relaxed), 0);
    let (b_id, _) = r.accept(listener, b_wake.clone()).unwrap();
    let a = r.connected(a_id).unwrap();
    let b = r.connected(b_id).unwrap();
    let mut out = [0u8; 4];
    for _ in 0..8 {
        assert_eq!(a.write(b"ping".as_ptr() as u64, 4), Ok(4));
        assert_eq!(b.read(out.as_mut_ptr() as u64, 4), Ok(4));
        assert_eq!(b.write(b"pong".as_ptr() as u64, 4), Ok(4));
        assert_eq!(a.read(out.as_mut_ptr() as u64, 4), Ok(4));
    }
    assert_eq!(a_wake.0.load(Ordering::Relaxed), 0);
    assert_eq!(b_wake.0.load(Ordering::Relaxed), 0);
    // A poller and blocked reader share demand, without duplicating publication.
    assert_eq!(b.poll() & 1, 0);
    b.request(1, false).unwrap();
    assert_eq!(a.write(b"data".as_ptr() as u64, 4), Ok(4));
    assert_eq!(b_wake.0.load(Ordering::Relaxed), 1);
    assert_eq!(b.read(out.as_mut_ptr() as u64, 4), Ok(4));
    assert_eq!(b.read(out.as_mut_ptr() as u64, 4), Err(EAGAIN));
    // Peer publication before demand registration must notify immediately.
    assert_eq!(a.write(b"race".as_ptr() as u64, 4), Ok(4));
    assert_eq!(b_wake.0.load(Ordering::Relaxed), 1);
    b.request(1, false).unwrap();
    assert_eq!(b_wake.0.load(Ordering::Relaxed), 2);
    assert_eq!(b.read(out.as_mut_ptr() as u64, 4), Ok(4));
    assert_eq!(b.poll() & 1, 0); // Level poll installs the next request.
    a.request(1, false).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| assert_eq!(a.write(b"abcd".as_ptr() as u64, 4), Ok(4)));
        scope.spawn(|| assert_eq!(b.write(b"efgh".as_ptr() as u64, 4), Ok(4)));
    });
    assert_eq!(a_wake.0.load(Ordering::Relaxed), 1);
    assert_eq!(b_wake.0.load(Ordering::Relaxed), 3);
    r.close(a_id);
    r.close(b_id);
    r.close(listener);
}

#[test]
fn host_writer_threshold_and_listener_poll_are_one_shot() {
    let r = Router::new().unwrap();
    let listener_wake = Arc::new(Wake(AtomicUsize::new(0)));
    let writer_wake = Arc::new(Wake(AtomicUsize::new(0)));
    let listener = r.open(listener_wake.clone()).unwrap();
    r.bind(listener, 9001).unwrap();
    r.listen(listener, 4).unwrap();
    assert_eq!(r.poll(listener), 0);
    let a_id = r.open(writer_wake.clone()).unwrap();
    r.connect(a_id, address(2, 9001)).unwrap();
    assert_eq!(listener_wake.0.load(Ordering::Relaxed), 1);
    let (b_id, _) = r.accept(listener, wake()).unwrap();
    let a = r.connected(a_id).unwrap();
    let b = r.connected(b_id).unwrap();
    let bytes = vec![42; DEFAULT_PIPE_CAPACITY];
    let mut out = vec![0; DEFAULT_PIPE_CAPACITY / 4];
    assert_eq!(a.write(bytes.as_ptr() as u64, bytes.len()), Ok(bytes.len()));
    assert_eq!(a.write(bytes.as_ptr() as u64, 1), Err(EAGAIN));
    a.request(bytes.len(), true).unwrap(); // Capped at half the ring.
    a.request(1, false).unwrap(); // A second task waits on the opposite role.
    assert_eq!(b.write(b"reply".as_ptr() as u64, 5), Ok(5));
    assert_eq!(writer_wake.0.load(Ordering::Relaxed), 1);
    assert_eq!(b.read(out.as_mut_ptr() as u64, out.len()), Ok(out.len()));
    assert_eq!(writer_wake.0.load(Ordering::Relaxed), 1);
    assert_eq!(b.read(out.as_mut_ptr() as u64, out.len()), Ok(out.len()));
    assert_eq!(writer_wake.0.load(Ordering::Relaxed), 2);
    assert_eq!(b.read(out.as_mut_ptr() as u64, out.len()), Ok(out.len()));
    assert_eq!(writer_wake.0.load(Ordering::Relaxed), 2);
    // No new control notification until accept or poll reports not ready.
    let c_id = r.open(wake()).unwrap();
    r.connect(c_id, address(2, 9001)).unwrap();
    assert_eq!(listener_wake.0.load(Ordering::Relaxed), 1);
    let (d_id, _) = r.accept(listener, wake()).unwrap();
    assert!(matches!(r.accept(listener, wake()), Err(EAGAIN)));
    let e_id = r.open(wake()).unwrap();
    r.connect(e_id, address(2, 9001)).unwrap();
    assert_eq!(listener_wake.0.load(Ordering::Relaxed), 2);
    let (f_id, _) = r.accept(listener, wake()).unwrap();
    for id in [a_id, b_id, c_id, d_id, e_id, f_id, listener] {
        r.close(id);
    }
}

fn check_image_notifications(
    instance: &Arc<Instance>,
    host: &typed_io_backends::vsock::Connected,
    rx: u64,
    mock: &support::MockHost,
) {
    assert_eq!(instance.service(0, BIND_IRQ, [rx, 41, 0, 0]), 0);
    assert_eq!(instance.service(0, TAKE_EVENTS, [rx, 1, 0, 0]), 0);
    for (mask, threshold) in [
        (PIPE_DATA_AVAILABLE, 0),
        (PIPE_SPACE_AVAILABLE, 1),
        (PIPE_DATA_AVAILABLE, u64::MAX),
    ] {
        assert_eq!(
            instance.service(0, PIPE_SET_INTEREST, [rx, mask as u64, threshold, 0]),
            -(EINVAL as i64)
        );
    }
    let baseline = mock.notification_count();
    assert_eq!(host.write(b"a".as_ptr() as u64, 1), Ok(1));
    assert_eq!(mock.notification_count(), baseline);
    assert_eq!(
        instance.service(0, PIPE_SET_INTEREST, [rx, PIPE_DATA_AVAILABLE as u64, 2, 0]),
        0
    );
    assert_eq!(mock.notification_count(), baseline);
    assert_eq!(host.write(b"b".as_ptr() as u64, 1), Ok(1));
    assert_eq!(mock.notification_count(), baseline + 1);
    assert_eq!(
        instance.service(0, TAKE_EVENTS, [rx, 1, 0, 0]),
        PIPE_DATA_AVAILABLE as i64
    );
    assert_eq!(host.write(b"c".as_ptr() as u64, 1), Ok(1));
    assert_eq!(mock.notification_count(), baseline + 1);
    let mut out = [0; 3];
    let mut copy = PipeCopy {
        address: out.as_mut_ptr() as u64,
        len: 3,
        ..Default::default()
    };
    assert_eq!(
        instance.service(0, PIPE_COPY, [rx, &mut copy as *mut _ as u64, 0, 0]),
        0
    );
    assert_eq!(&out, b"abc");
    for _ in 0..32 {
        let barrier = std::sync::Barrier::new(3);
        let drained = AtomicUsize::new(0);
        let baseline = mock.notification_count();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                assert_eq!(
                    instance.service(0, PIPE_SET_INTEREST, [rx, PIPE_DATA_AVAILABLE as u64, 1, 0]),
                    0
                );
            });
            scope.spawn(|| {
                barrier.wait();
                assert_eq!(host.write(b"x".as_ptr() as u64, 1), Ok(1));
            });
            scope.spawn(|| {
                barrier.wait();
                drained.store(
                    instance.service(1, TAKE_EVENTS, [rx, 1, 0, 0]) as usize,
                    Ordering::Relaxed,
                );
            });
        });
        assert_eq!(mock.notification_count(), baseline + 1);
        assert_eq!(
            drained.load(Ordering::Relaxed) as i64
                | instance.service(0, TAKE_EVENTS, [rx, 1, 0, 0]),
            PIPE_DATA_AVAILABLE as i64
        );
        let mut copy = PipeCopy {
            address: out.as_mut_ptr() as u64,
            len: 1,
            ..Default::default()
        };
        assert_eq!(
            instance.service(0, PIPE_COPY, [rx, &mut copy as *mut _ as u64, 0, 0]),
            0
        );
        assert_eq!(copy.bytes, 1);
    }
}
