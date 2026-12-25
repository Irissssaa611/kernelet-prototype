// SPDX-License-Identifier: MPL-2.0
#![cfg(feature = "host")]
mod support;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use typed_io::{abi::*, host::pipe::*};
struct Wake(AtomicUsize);
impl Notifier for Wake {
    fn notify(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}
#[test]
fn wrap_cancel_partial_close_and_reset() {
    let (mut p, mut c, control) = create_pipe(4096).unwrap();
    let mut r = p.try_reserve(4096).unwrap();
    assert_eq!(r.produce(&vec![7; 4000]), 4000);
    r.commit(4000).unwrap();
    let mut buf = vec![0; 3900];
    let mut r = c.try_reserve(3900).unwrap().unwrap();
    assert_eq!(r.consume(&mut buf), 3900);
    r.commit(3900).unwrap();
    assert!(buf.iter().all(|b| *b == 7));
    let mut r = p.try_reserve(200).unwrap();
    assert_eq!(r.len(), 96);
    r.produce(&[8; 96]);
    r.commit(50).unwrap();
    assert_eq!(c.readiness().bytes, 150);
    {
        let mut r = c.try_reserve(20).unwrap().unwrap();
        r.consume(&mut [0; 20]);
    }
    assert_eq!(c.readiness().bytes, 150);
    let mut r = p.try_reserve(10).unwrap();
    r.produce(&[1; 10]);
    control.close_producer();
    assert_eq!(r.commit(10), Err(EPIPE));
    let mut r = c.try_reserve(4096).unwrap().unwrap();
    let mut bytes = vec![0; r.len()];
    let n = r.consume(&mut bytes);
    r.commit(n).unwrap();
    assert_eq!(n, 150);
    assert!(c.try_reserve(1).unwrap().is_none());
    control.reset();
    assert!(matches!(c.try_reserve(1), Err(ECONNRESET)));
    eprintln!("PASS pipe wrap/cancel/partial/close/reset");
}
#[test]
fn interests_snapshot_rearm_and_forgotten_claim() {
    let (mut p, mut c, control) = create_pipe(4096).unwrap();
    let wake = Arc::new(Wake(AtomicUsize::new(0)));
    c.set_notifier(Some(wake.clone()));
    let mut r = p.try_reserve(1).unwrap();
    r.produce(&[9]);
    r.commit(1).unwrap();
    assert_eq!(wake.0.load(Ordering::Relaxed), 0);
    c.set_interest(PIPE_DATA_AVAILABLE).unwrap();
    assert_eq!(wake.0.load(Ordering::Relaxed), 1);
    assert!(!c.rearm());
    assert_eq!(c.take_events(), PIPE_DATA_AVAILABLE);
    assert!(c.rearm());
    assert_eq!(c.readiness().bytes, 1);
    assert!(c.rearm());
    let r = c.try_reserve(1).unwrap().unwrap();
    std::mem::forget(r);
    assert!(matches!(c.try_reserve(1), Err(EBUSY)));
    control.reset();
    assert_eq!(wake.0.load(Ordering::Relaxed), 2);
    eprintln!("PASS pipe interest/snapshot/rearm/forgotten-reservation");
}

fn produce(p: &mut Producer, n: usize) {
    let mut r = p.try_reserve(n).unwrap();
    assert_eq!(r.produce(&vec![1; n]), n);
    r.commit(n).unwrap();
}
fn consume(c: &mut Consumer, n: usize) {
    let mut r = c.try_reserve(n).unwrap().unwrap();
    assert_eq!(r.consume(&mut vec![0; n]), n);
    r.commit(n).unwrap();
}

#[test]
fn one_shot_thresholds_and_immediate_publication() {
    let (mut p, mut c, _) = create_pipe(4096).unwrap();
    let pw = Arc::new(Wake(AtomicUsize::new(0)));
    let cw = Arc::new(Wake(AtomicUsize::new(0)));
    p.set_notifier(Some(pw.clone()));
    c.set_notifier(Some(cw.clone()));
    produce(&mut p, 4096);
    assert_eq!(c.take_events(), 0);
    assert_eq!(cw.0.load(Ordering::Relaxed), 0);
    assert_eq!(p.request(4097), Err(EINVAL));
    p.request(2048).unwrap();
    consume(&mut c, 1024);
    assert_eq!(pw.0.load(Ordering::Relaxed), 0);
    consume(&mut c, 1024);
    assert_eq!(p.take_events_rearm(), PIPE_SPACE_AVAILABLE);
    assert_eq!(pw.0.load(Ordering::Relaxed), 1);
    consume(&mut c, 1024);
    assert_eq!(p.take_events_rearm(), 0);
    assert_eq!(pw.0.load(Ordering::Relaxed), 1);
    // An immediate request is consumed too, regardless of later commits.
    c.request(1024).unwrap();
    assert_eq!(c.take_events_rearm(), PIPE_DATA_AVAILABLE);
    assert_eq!(cw.0.load(Ordering::Relaxed), 1);
    produce(&mut p, 512);
    assert_eq!(c.take_events_rearm(), 0);
    c.request(1537).unwrap();
    produce(&mut p, 1);
    assert_eq!(c.take_events_rearm(), PIPE_DATA_AVAILABLE);
    assert_eq!(cw.0.load(Ordering::Relaxed), 2);
}

#[test]
fn poll_demand_cannot_be_overwritten_by_a_blocked_writer() {
    let (mut p, mut c, _) = create_pipe(4096).unwrap();
    produce(&mut p, 4096);
    for thresholds in [[2048, 1], [1, 2048]] {
        for n in thresholds {
            p.request(n).unwrap();
        }
        consume(&mut c, 1);
        assert_eq!(p.take_events_rearm(), PIPE_SPACE_AVAILABLE);
        produce(&mut p, 1);
    }
    p.request(2048).unwrap();
    p.request(0).unwrap();
    consume(&mut c, 2048);
    assert_eq!(p.take_events_rearm(), 0);
}

#[test]
fn terminal_events_survive_demand_and_consumption() {
    for requested in [false, true] {
        let (p, c, control) = create_pipe(4096).unwrap();
        if requested {
            c.request(4096).unwrap();
        }
        control.close_producer();
        assert_eq!(p.take_events_rearm(), PIPE_LOCAL_CLOSED);
        assert_eq!(c.take_events_rearm(), PIPE_PEER_CLOSED);
        assert_ne!(c.readiness().flags & 1, 0);
        // Close between a failed attempt and registration still wakes the task.
        c.request(1).unwrap();
        assert_eq!(c.take_events_rearm(), PIPE_PEER_CLOSED);
        control.reset();
        assert_eq!(p.take_events_rearm(), PIPE_RESET);
        assert_eq!(c.take_events_rearm(), PIPE_RESET);
        assert_ne!(c.readiness().flags & 2, 0);
        c.request(1).unwrap();
        assert_ne!(c.take_events_rearm() & PIPE_RESET, 0);
    }
}

#[test]
fn request_during_active_reservation_waits_for_release() {
    let (mut p, c, control) = create_pipe(4096).unwrap();
    let r = p.try_reserve(10).unwrap();
    // Models another metadata observer waiting on this role's busy reservation.
    control.request_producer(1).unwrap();
    drop(r);
    assert_eq!(p.take_events_rearm(), PIPE_SPACE_AVAILABLE);
    produce(&mut p, 1);
    assert_eq!(c.take_events_rearm(), 0);
}

#[test]
fn publication_registration_and_event_drain_race() {
    use std::sync::Barrier;
    for _ in 0..128 {
        let (mut p, c, _) = create_pipe(4096).unwrap();
        let wake = Arc::new(Wake(AtomicUsize::new(0)));
        c.set_notifier(Some(wake.clone()));
        // Observe empty before racing the peer, as a failed read would do.
        assert_eq!(c.readiness().bytes, 0);
        let barrier = Barrier::new(3);
        let drained = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                c.request(1).unwrap();
            });
            scope.spawn(|| {
                barrier.wait();
                produce(&mut p, 1);
            });
            scope.spawn(|| {
                barrier.wait();
                drained.store(c.take_events_rearm() as usize, Ordering::Relaxed);
            });
        });
        assert_eq!(wake.0.load(Ordering::Relaxed), 1);
        assert_eq!(
            drained.load(Ordering::Relaxed) as u32 | c.take_events_rearm(),
            PIPE_DATA_AVAILABLE
        );
        // Rearming the route must not resurrect consumed ordinary demand.
        produce(&mut p, 1);
        assert_eq!(wake.0.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn terminal_transition_racing_request_and_callback_is_not_lost() {
    use std::sync::Barrier;
    for reset in [false, true] {
        for _ in 0..32 {
            let (_p, c, control) = create_pipe(4096).unwrap();
            let barrier = Barrier::new(3);
            let drained = AtomicUsize::new(0);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    c.request(4096).unwrap();
                });
                scope.spawn(|| {
                    barrier.wait();
                    if reset {
                        control.reset();
                    } else {
                        control.close_producer();
                    }
                });
                scope.spawn(|| {
                    barrier.wait();
                    drained.store(c.take_events_rearm() as usize, Ordering::Relaxed);
                });
            });
            let expected = if reset { PIPE_RESET } else { PIPE_PEER_CLOSED };
            assert_ne!(
                drained.load(Ordering::Relaxed) as u32 | c.take_events_rearm(),
                0
            );
            assert_eq!(c.readiness().flags, if reset { 2 } else { 1 });
            c.request(1).unwrap();
            assert_eq!(c.take_events_rearm(), expected);
        }
    }
}
