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
        support::assert_unlocked();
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

// The generated records are deliberately accessed only here: native host
// decoding cannot materialize guest endpoint handles into host Producer/Consumer.
fn config_epoch(config: &<VsockConfig as Message>::Wire) -> u64 {
    u64::from(u32::from_le_bytes(config.v0_f5)) << 32
}

fn established_endpoints(reply: &<VsockReply as Message>::Wire) -> (u64, u64) {
    assert_eq!(u32::from_le_bytes(reply.tag), 1, "expected Event reply");
    assert_eq!(
        u32::from_le_bytes(reply.v1_f0.tag),
        1,
        "expected Established event"
    );
    (
        u64::from_le_bytes(reply.v1_f0.v1_f2),
        u64::from_le_bytes(reply.v1_f0.v1_f3),
    )
}

fn assert_control_event(reply: &<VsockReply as Message>::Wire) {
    assert_eq!(u32::from_le_bytes(reply.tag), 1, "expected Event reply");
    assert_eq!(
        u32::from_le_bytes(reply.v1_f0.tag),
        0,
        "expected Control event"
    );
}

#[test]
fn host_stream_backlog_nonblock_half_close_and_poll() {
    let r = Router::new().unwrap();
    let server = r.open(wake()).unwrap();
    r.bind(server, 8000).unwrap();
    r.listen(server, 1).unwrap();
    assert!(matches!(r.accept(server, wake()), Err(EAGAIN)));
    let client = r.open(wake()).unwrap();
    r.connect(client, address(HOST_CID, 8000)).unwrap();
    let refused = r.open(wake()).unwrap();
    assert_eq!(
        r.connect(refused, address(HOST_CID, 8000)),
        Err(ECONNREFUSED)
    );
    r.close(refused);
    let (peer, name) = r.accept(server, wake()).unwrap();
    assert_eq!(name.cid.0, HOST_CID);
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
    assert_eq!(tx.poll() & POLLOUT, 0);
    for _ in 0..filled / bytes.len() {
        assert_eq!(rx.read(out.as_mut_ptr() as u64, out.len()), Ok(out.len()));
        assert!(out == bytes, "stream bytes differ");
    }
    assert_ne!(tx.poll() & POLLOUT, 0);
    assert_eq!(tx.write(bytes.as_ptr() as u64, 3), Ok(3));
    r.shutdown(client, ShutdownDirection::Send).unwrap();
    assert_eq!(tx.write(bytes.as_ptr() as u64, 1), Err(EPIPE));
    assert_eq!(rx.read(out.as_mut_ptr() as u64, 10), Ok(3));
    assert_eq!(rx.read(out.as_mut_ptr() as u64, 10), Ok(0));
    assert_ne!(rx.poll() & POLLRDHUP, 0);
    r.close(client);
    assert_eq!(rx.write(bytes.as_ptr() as u64, 1), Err(EPIPE));
    r.close(peer);
    r.close(server);
    eprintln!("PASS vsock host backlog/nonblock/throughput/half-close/poll");
}

static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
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
    let _test = TEST_LOCK.lock().unwrap();
    let router = Router::new().unwrap();
    *ROUTER.lock().unwrap() = Some(router.clone());
    let mock = Box::new(support::MockHost::new());
    // SAFETY: MockHost lives through detach and every test service.
    let instance = unsafe { Instance::new(&*mock as *const _ as usize) }.unwrap();
    let mut registry = Registry::new().unwrap();
    registry.register(DEVICE_VSOCK, factory).unwrap();
    registry.attach(&instance, DEVICE_VSOCK, 0, 3).unwrap();
    assert!(matches!(
        router.attachment(9, VsockConfig::new(3)),
        Err(EADDRINUSE)
    ));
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
    let epoch = config_epoch(&config);
    let listener = router.open(wake()).unwrap();
    router.bind(listener, 8000).unwrap();
    router.listen(listener, 2).unwrap();
    let send = open_queue(&instance);
    let receive = open_queue(&instance);
    submit(&instance, receive, VsockRequest::ReceiveEvent, 1);
    let flow = Flow {
        source: address(3, 5000),
        destination: address(HOST_CID, 8000),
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
    let (tx, rx) = established_endpoints(&w);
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
        flags: PIPE_COPY_PRODUCE,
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
        flags: PIPE_COPY_PEEK,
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
        flags: PIPE_COPY_PRODUCE,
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
    registry.attach(&instance_b, DEVICE_VSOCK, 0, 4).unwrap();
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
    assert_control_event(&offer);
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
    let a_tx = established_endpoints(&a).0;
    let b_rx = established_endpoints(&b).1;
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
    assert_ne!(readiness.flags & READY_RESET, 0);
    eprintln!("PASS vsock kernelet-to-kernelet handshake/data/detach");
    submit(&instance, receive, VsockRequest::ReceiveEvent, 5);
    pop(&instance, receive); // Failed event from detaching CID 4.
    let abandoned = Flow {
        source: address(3, 5002),
        destination: address(HOST_CID, 8000),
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
    let unpublished_endpoint = PIPE_SOURCE + 4;
    assert_eq!(
        instance.service(
            0,
            PIPE_READINESS,
            [unpublished_endpoint, &mut readiness as *mut _ as u64, 0, 0]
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
            [unpublished_endpoint, &mut readiness as *mut _ as u64, 0, 0]
        ),
        -(ENOENT as i64)
    );
    router.close(abandoned_peer);
    eprintln!("PASS vsock provisional-endpoints/closed-queue-transfer-abort");
    let mut copied = PipeCopy {
        address: b"last".as_ptr() as u64,
        len: 4,
        flags: PIPE_COPY_PRODUCE,
        ..Default::default()
    };
    assert_eq!(
        instance.service(0, PIPE_COPY, [tx, &mut copied as *mut _ as u64, 0, 0]),
        0
    );
    assert_eq!(copied.bytes, 4);
    assert_eq!(instance.service(0, BIND_IRQ, [tx, 42, 0, 0]), 0);
    assert_eq!(
        instance.service(0, PIPE_REQUEST, [tx, PIPE_SPACE_AVAILABLE as u64, 1, 0]),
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
    assert_ne!(host.poll() & POLLERR, 0);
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
    r.connect(a_id, address(HOST_CID, 9000)).unwrap();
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
    assert_eq!(b.poll() & POLLIN, 0);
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
    assert_eq!(b.poll() & POLLIN, 0); // Level poll installs the next request.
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
    r.connect(a_id, address(HOST_CID, 9001)).unwrap();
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
    // A successful accept on a polled listener requests the next connection edge.
    let c_id = r.open(wake()).unwrap();
    r.connect(c_id, address(HOST_CID, 9001)).unwrap();
    assert_eq!(listener_wake.0.load(Ordering::Relaxed), 2);
    let (d_id, _) = r.accept(listener, wake()).unwrap();
    assert!(matches!(r.accept(listener, wake()), Err(EAGAIN)));
    let e_id = r.open(wake()).unwrap();
    r.connect(e_id, address(HOST_CID, 9001)).unwrap();
    assert_eq!(listener_wake.0.load(Ordering::Relaxed), 3);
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
            instance.service(0, PIPE_REQUEST, [rx, mask as u64, threshold, 0]),
            -(EINVAL as i64)
        );
    }
    let baseline = mock.notification_count();
    assert_eq!(host.write(b"a".as_ptr() as u64, 1), Ok(1));
    assert_eq!(mock.notification_count(), baseline);
    assert_eq!(
        instance.service(0, PIPE_REQUEST, [rx, PIPE_DATA_AVAILABLE as u64, 2, 0]),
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
                    instance.service(0, PIPE_REQUEST, [rx, PIPE_DATA_AVAILABLE as u64, 1, 0]),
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

#[test]
fn short_io_requests_only_after_poll_and_listener_accept_rearms() {
    let r = Router::new().unwrap();
    let listener_wake = Arc::new(Wake(AtomicUsize::new(0)));
    let listener = r.open(listener_wake.clone()).unwrap();
    r.bind(listener, 8000).unwrap();
    r.listen(listener, 2).unwrap();
    // Register while already readable: accept must request the next edge too.
    let client_wake = Arc::new(Wake(AtomicUsize::new(0)));
    let client = r.open(client_wake.clone()).unwrap();
    r.connect(client, address(HOST_CID, 8000)).unwrap();
    assert_eq!(r.poll(listener), (POLLIN | POLLRDNORM));
    let (peer, _) = r.accept(listener, wake()).unwrap();
    let next = r.open(wake()).unwrap();
    let before = listener_wake.0.load(Ordering::Relaxed);
    r.connect(next, address(HOST_CID, 8000)).unwrap();
    assert_eq!(listener_wake.0.load(Ordering::Relaxed), before + 1);
    let (next_peer, _) = r.accept(listener, wake()).unwrap();
    r.close(next);
    r.close(next_peer);

    let c = r.connected(client).unwrap();
    let p = r.connected(peer).unwrap();
    let bytes = vec![0x53; DEFAULT_PIPE_CAPACITY + 1];
    let mut out = vec![0; bytes.len()];
    // Never-polled sockets install no requests on either short I/O path.
    p.write(bytes.as_ptr() as u64, 1).unwrap();
    assert_eq!(c.read(out.as_mut_ptr() as u64, 2), Ok(1));
    let before = client_wake.0.load(Ordering::Relaxed);
    p.write(bytes.as_ptr() as u64, 1).unwrap();
    assert_eq!(client_wake.0.load(Ordering::Relaxed), before);
    assert_eq!(c.read(out.as_mut_ptr() as u64, 1), Ok(1));
    assert_eq!(
        c.write(bytes.as_ptr() as u64, bytes.len()),
        Ok(DEFAULT_PIPE_CAPACITY)
    );
    assert_eq!(
        p.read(out.as_mut_ptr() as u64, out.len()),
        Ok(DEFAULT_PIPE_CAPACITY)
    );
    assert_eq!(client_wake.0.load(Ordering::Relaxed), before);

    // Poll while readable, consume a short read, then publish new data.
    p.write(bytes.as_ptr() as u64, 1).unwrap();
    assert_eq!(r.poll(client), (POLLIN | POLLRDNORM | POLLOUT | POLLWRNORM));
    assert_eq!(c.read(out.as_mut_ptr() as u64, 2), Ok(1));
    let before = client_wake.0.load(Ordering::Relaxed);
    p.write(bytes.as_ptr() as u64, 1).unwrap();
    assert_eq!(client_wake.0.load(Ordering::Relaxed), before + 1);
    p.write(bytes.as_ptr() as u64, 1).unwrap();
    assert_eq!(
        client_wake.0.load(Ordering::Relaxed),
        before + 1,
        "one shot"
    );
    // Explicitly request after the peer already satisfied readiness.
    c.request(1, false).unwrap();
    assert_eq!(client_wake.0.load(Ordering::Relaxed), before + 2);

    assert_eq!(
        c.write(bytes.as_ptr() as u64, bytes.len()),
        Ok(DEFAULT_PIPE_CAPACITY)
    );
    let before = client_wake.0.load(Ordering::Relaxed);
    assert_eq!(p.read(out.as_mut_ptr() as u64, 1), Ok(1));
    assert_eq!(
        client_wake.0.load(Ordering::Relaxed),
        before + 1,
        "poll threshold is one byte"
    );
    assert_eq!(p.read(out.as_mut_ptr() as u64, 1), Ok(1));
    assert_eq!(
        client_wake.0.load(Ordering::Relaxed),
        before + 1,
        "one shot"
    );
    c.request(1, true).unwrap();
    assert_eq!(client_wake.0.load(Ordering::Relaxed), before + 2);
    assert_eq!(
        p.read(out.as_mut_ptr() as u64, out.len()),
        Ok(DEFAULT_PIPE_CAPACITY - 2)
    );
    // A short contiguous claim can leave space across the wrap. Its automatic
    // request must report immediately, just like peer progress racing the call.
    assert_eq!(c.write(bytes.as_ptr() as u64, 1), Ok(1));
    assert_eq!(p.read(out.as_mut_ptr() as u64, 1), Ok(1));
    let before = client_wake.0.load(Ordering::Relaxed);
    assert_eq!(
        c.write(bytes.as_ptr() as u64, bytes.len()),
        Ok(DEFAULT_PIPE_CAPACITY - 1)
    );
    assert_eq!(client_wake.0.load(Ordering::Relaxed), before + 1);
    r.close(client);
    r.close(peer);
    r.close(listener);
}

#[test]
fn poll_reports_all_shutdown_combinations_and_reset() {
    for bits in 0..16 {
        let r = Router::new().unwrap();
        let listener = r.open(wake()).unwrap();
        r.bind(listener, 8000).unwrap();
        r.listen(listener, 1).unwrap();
        let client = r.open(wake()).unwrap();
        r.connect(client, address(HOST_CID, 8000)).unwrap();
        let (peer, _) = r.accept(listener, wake()).unwrap();
        let c = r.connected(client).unwrap();
        // Full TX makes OUT depend solely on terminal state.
        let bytes = vec![0; DEFAULT_PIPE_CAPACITY];
        assert_eq!(c.write(bytes.as_ptr() as u64, bytes.len()), Ok(bytes.len()));
        for (bit, id, how) in [
            (1, client, ShutdownDirection::Send),
            (2, peer, ShutdownDirection::Receive),
            (4, client, ShutdownDirection::Receive),
            (8, peer, ShutdownDirection::Send),
        ] {
            if bits & bit != 0 {
                r.shutdown(id, how).unwrap();
            }
        }
        let tx_closed = bits & 3 != 0;
        let rx_closed = bits & 12 != 0;
        let expected = if tx_closed { POLLOUT | POLLWRNORM } else { 0 }
            | if rx_closed {
                POLLIN | POLLRDNORM | POLLRDHUP
            } else {
                0
            }
            | if tx_closed && rx_closed { POLLHUP } else { 0 };
        assert_eq!(c.poll(), expected, "shutdown bits {bits}");
        if tx_closed {
            assert_eq!(c.write(bytes.as_ptr() as u64, 1), Err(EPIPE));
        }
        c.reset();
        assert_eq!(
            c.poll() & (POLLIN | POLLRDNORM | POLLOUT | POLLWRNORM | POLLERR | POLLHUP),
            (POLLIN | POLLRDNORM | POLLOUT | POLLWRNORM | POLLERR | POLLHUP),
            "reset reports IN/OUT/ERR/HUP"
        );
        r.close(client);
        r.close(peer);
        r.close(listener);
    }
}

#[test]
fn cancelled_receives_complete_without_control_traffic_and_release_queue_quota() {
    let _test = TEST_LOCK.lock().unwrap();
    let router = Router::new().unwrap();
    *ROUTER.lock().unwrap() = Some(router);
    let mock = Box::new(support::MockHost::new());
    // SAFETY: The mock outlives all services and detach.
    let instance = unsafe { Instance::new(&*mock as *const _ as usize) }.unwrap();
    let mut registry = Registry::new().unwrap();
    registry.register(DEVICE_VSOCK, factory).unwrap();
    registry.attach(&instance, DEVICE_VSOCK, 0, 3).unwrap();
    let other = open_queue(&instance);
    submit(&instance, other, VsockRequest::ReceiveEvent, 1);
    for _ in 0..4 {
        let q = open_queue(&instance);
        for tag in 1..=16 {
            submit(&instance, q, VsockRequest::ReceiveEvent, tag);
        }
        assert_eq!(instance.service(0, CANCEL, [q, 1, 0, 0]), 0);
        let mut out = PopOut::default();
        assert_eq!(
            instance.service(0, POP, [q, &mut out as *mut _ as u64, 0, 0]),
            1
        );
        assert_eq!(out.request, 1);
        assert_eq!(out.error, typed_io::RequestError::Cancelled as u32);
        assert_eq!(instance.service(0, CLOSE_QUEUE, [q, 0, 0, 0]), 0);
        for sequence in 2..=16 {
            assert_eq!(
                instance.service(0, POP, [q, &mut out as *mut _ as u64, 0, 0]),
                1
            );
            assert_eq!(out.request, sequence);
            assert_eq!(out.error, typed_io::RequestError::Cancelled as u32);
        }
        assert_eq!(instance.service(0, RETIRE_QUEUE, [q, 0, 0, 0]), 0);
        assert_eq!(
            instance.service(0, POP, [other, &mut out as *mut _ as u64, 0, 0]),
            0
        );
    }
    // Force the callback to run before dispatch can retain its completer.
    // Cancellation must still be observed on insertion; closure rejects admission.
    for op in [CANCEL, CLOSE_QUEUE] {
        let q = open_queue(&instance);
        let (entered, resume) = mock.pause_next_copy();
        let result = std::thread::scope(|scope| {
            let submitted = scope.spawn(|| {
                let wire = VsockRequest::ReceiveEvent
                    .encode(&mut EncodeCx::default())
                    .unwrap();
                let bytes = wire_bytes::<VsockRequest>(&wire);
                instance.service(0, SUBMIT, [q, bytes.as_ptr() as u64, bytes.len() as u64, 1])
            });
            entered.wait();
            let result = instance.service(0, op, [q, u64::from(op == CANCEL), 0, 0]);
            resume.wait();
            assert_eq!(result, 0);
            submitted.join().unwrap()
        });
        if op == CANCEL {
            assert_eq!(result, 1);
            let mut out = PopOut::default();
            assert_eq!(
                instance.service(0, POP, [q, &mut out as *mut _ as u64, 0, 0]),
                1
            );
            assert_eq!(out.error, typed_io::RequestError::Cancelled as u32);
            assert_eq!(instance.service(0, CLOSE_QUEUE, [q, 0, 0, 0]), 0);
        } else {
            assert_eq!(result, -(ESHUTDOWN as i64));
        }
        assert_eq!(instance.service(0, RETIRE_QUEUE, [q, 0, 0, 0]), 0);
    }
    instance.detach();
}

#[test]
fn guest_host_flows_do_not_share_the_hosts_loopback_quota() {
    let router = Router::new().unwrap();
    let first = router.attachment(0, VsockConfig::new(3)).unwrap();
    let second = router.attachment(1, VsockConfig::new(4)).unwrap();
    // Saturate one attachment, then admit another guest and host loopback.
    // Guest/host flows must not consume the host's own flow quota.
    let mut clients = Vec::new();
    for (cid, count) in [(3, DEFAULT_MAX_FLOWS), (4, 32)] {
        for _ in 0..count {
            let client = router.open(wake()).unwrap();
            assert_eq!(router.connect(client, address(cid, 8000)), Err(EINPROGRESS));
            clients.push(client);
        }
    }
    let excess = router.open(wake()).unwrap();
    assert_eq!(router.connect(excess, address(3, 8000)), Err(ENOSPC));
    router.close(excess);
    let listener = router.open(wake()).unwrap();
    router.bind(listener, 8000).unwrap();
    router.listen(listener, 1).unwrap();
    let client = router.open(wake()).unwrap();
    router.connect(client, address(HOST_CID, 8000)).unwrap();
    let (peer, _) = router.accept(listener, wake()).unwrap();
    for socket in clients.into_iter().chain([listener, client, peer]) {
        router.close(socket);
    }
    drop((first, second));
}

#[test]
fn empty_accept_does_not_allocate_socket_ids() {
    let router = Router::new().unwrap();
    let listener = router.open(wake()).unwrap();
    router.bind(listener, 8000).unwrap();
    router.listen(listener, 1).unwrap();
    for _ in 0..1000 {
        assert!(matches!(router.accept(listener, wake()), Err(EAGAIN)));
    }
    let client = router.open(wake()).unwrap();
    assert_eq!(client, listener + 1);
    router.close(client);
    router.close(listener);
}

#[test]
fn peer_observing_eof_cannot_write_during_full_shutdown() {
    // Guard the receive-before-send close order while shutdown is still running.
    // Reusing a listener keeps each iteration focused on a fresh pair of pipes.
    let router = Router::new().unwrap();
    let listener = router.open(wake()).unwrap();
    router.bind(listener, 8000).unwrap();
    router.listen(listener, 1).unwrap();
    for _ in 0..512 {
        let client = router.open(wake()).unwrap();
        router.connect(client, address(HOST_CID, 8000)).unwrap();
        let (peer_id, _) = router.accept(listener, wake()).unwrap();
        let peer = router.connected(peer_id).unwrap();
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let closing = scope.spawn(|| {
                start.wait();
                router.shutdown(client, ShutdownDirection::Both).unwrap();
            });
            start.wait();
            let mut byte = 0u8;
            loop {
                match peer.read(&mut byte as *mut _ as u64, 1) {
                    Ok(0) => break,
                    Err(EAGAIN) => std::thread::yield_now(),
                    result => panic!("unexpected read during shutdown: {result:?}"),
                }
            }
            assert_eq!(peer.write(&byte as *const _ as u64, 1), Err(EPIPE));
            closing.join().unwrap();
        });
        router.close(client);
        router.close(peer_id);
    }
    router.close(listener);
}
