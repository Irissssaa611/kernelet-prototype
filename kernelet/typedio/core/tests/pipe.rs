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
        support::assert_unlocked();
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn wrap_cancel_partial_close_and_reset() {
    let (mut producer, mut consumer, control) = create_pipe(4096).unwrap();
    let mut reservation = producer.try_reserve(4096).unwrap();
    assert_eq!(reservation.produce(&vec![7; 4000]), 4000);
    reservation.commit(4000).unwrap();
    let mut buf = vec![0; 3900];
    let mut reservation = consumer.try_reserve(3900).unwrap().unwrap();
    assert_eq!(reservation.consume(&mut buf), 3900);
    reservation.commit(3900).unwrap();
    assert!(buf.iter().all(|b| *b == 7));
    let mut reservation = producer.try_reserve(200).unwrap();
    assert_eq!(reservation.len(), 96);
    reservation.produce(&[8; 96]);
    reservation.commit(50).unwrap();
    assert_eq!(consumer.readiness().bytes, 150);
    {
        let mut reservation = consumer.try_reserve(20).unwrap().unwrap();
        reservation.consume(&mut [0; 20]);
    }
    assert_eq!(consumer.readiness().bytes, 150);
    let mut reservation = producer.try_reserve(10).unwrap();
    reservation.produce(&[1; 10]);
    control.close_producer();
    assert_eq!(reservation.commit(10), Err(EPIPE));
    let mut reservation = consumer.try_reserve(4096).unwrap().unwrap();
    let mut bytes = vec![0; reservation.len()];
    let n = reservation.consume(&mut bytes);
    reservation.commit(n).unwrap();
    assert_eq!(n, 150);
    assert!(consumer.try_reserve(1).unwrap().is_none());
    control.reset();
    assert!(matches!(consumer.try_reserve(1), Err(ECONNRESET)));
    eprintln!("PASS pipe wrap/cancel/partial/close/reset");
}

#[test]
fn request_snapshot_rearm_and_forgotten_claim() {
    let (mut producer, mut consumer, control) = create_pipe(4096).unwrap();
    let wake = Arc::new(Wake(AtomicUsize::new(0)));
    consumer.set_notifier(Some(wake.clone()));
    let mut reservation = producer.try_reserve(1).unwrap();
    reservation.produce(&[9]);
    reservation.commit(1).unwrap();
    assert_eq!(wake.0.load(Ordering::Relaxed), 0);
    consumer.request(1).unwrap();
    assert_eq!(wake.0.load(Ordering::Relaxed), 1);
    assert!(!consumer.rearm());
    assert_eq!(consumer.take_events(), PIPE_DATA_AVAILABLE);
    assert!(consumer.rearm());
    assert_eq!(consumer.readiness().bytes, 1);
    assert!(consumer.rearm());
    let reservation = consumer.try_reserve(1).unwrap().unwrap();
    std::mem::forget(reservation);
    assert!(matches!(consumer.try_reserve(1), Err(EBUSY)));
    control.reset();
    assert_eq!(wake.0.load(Ordering::Relaxed), 2);
    eprintln!("PASS pipe interest/snapshot/rearm/forgotten-reservation");
}

fn produce(producer: &mut Producer, n: usize) {
    let mut reservation = producer.try_reserve(n).unwrap();
    assert_eq!(reservation.produce(&vec![1; n]), n);
    reservation.commit(n).unwrap();
}

fn consume(consumer: &mut Consumer, n: usize) {
    let mut reservation = consumer.try_reserve(n).unwrap().unwrap();
    assert_eq!(reservation.consume(&mut vec![0; n]), n);
    reservation.commit(n).unwrap();
}

#[test]
fn one_shot_thresholds_and_immediate_publication() {
    let (mut producer, mut consumer, _) = create_pipe(4096).unwrap();
    let pw = Arc::new(Wake(AtomicUsize::new(0)));
    let cw = Arc::new(Wake(AtomicUsize::new(0)));
    producer.set_notifier(Some(pw.clone()));
    consumer.set_notifier(Some(cw.clone()));
    produce(&mut producer, 4096);
    assert_eq!(consumer.take_events(), 0);
    assert_eq!(cw.0.load(Ordering::Relaxed), 0);
    assert_eq!(producer.request(4097), Err(EINVAL));
    producer.request(2048).unwrap();
    consume(&mut consumer, 1024);
    assert_eq!(pw.0.load(Ordering::Relaxed), 0);
    consume(&mut consumer, 1024);
    assert_eq!(producer.take_events_rearm(), PIPE_SPACE_AVAILABLE);
    assert_eq!(pw.0.load(Ordering::Relaxed), 1);
    consume(&mut consumer, 1024);
    assert_eq!(producer.take_events_rearm(), 0);
    assert_eq!(pw.0.load(Ordering::Relaxed), 1);
    // An immediate request is consumed too, regardless of later commits.
    consumer.request(1024).unwrap();
    assert_eq!(consumer.take_events_rearm(), PIPE_DATA_AVAILABLE);
    assert_eq!(cw.0.load(Ordering::Relaxed), 1);
    produce(&mut producer, 512);
    assert_eq!(consumer.take_events_rearm(), 0);
    consumer.request(1537).unwrap();
    produce(&mut producer, 1);
    assert_eq!(consumer.take_events_rearm(), PIPE_DATA_AVAILABLE);
    assert_eq!(cw.0.load(Ordering::Relaxed), 2);
}

#[test]
fn poll_demand_cannot_be_overwritten_by_a_blocked_writer() {
    let (mut producer, mut consumer, _) = create_pipe(4096).unwrap();
    produce(&mut producer, 4096);
    for thresholds in [[2048, 1], [1, 2048]] {
        for n in thresholds {
            producer.request(n).unwrap();
        }
        consume(&mut consumer, 1);
        assert_eq!(producer.take_events_rearm(), PIPE_SPACE_AVAILABLE);
        produce(&mut producer, 1);
    }
    producer.request(2048).unwrap();
    producer.request(0).unwrap();
    consume(&mut consumer, 2048);
    assert_eq!(producer.take_events_rearm(), 0);
}

#[test]
fn terminal_events_survive_demand_and_consumption() {
    for requested in [false, true] {
        let (producer, consumer, control) = create_pipe(4096).unwrap();
        if requested {
            consumer.request(4096).unwrap();
        }
        control.close_producer();
        assert_eq!(producer.take_events_rearm(), PIPE_LOCAL_CLOSED);
        assert_eq!(consumer.take_events_rearm(), PIPE_PEER_CLOSED);
        assert_ne!(consumer.readiness().flags & 1, 0);
        // Close between a failed attempt and registration still wakes the task.
        consumer.request(1).unwrap();
        assert_eq!(consumer.take_events_rearm(), PIPE_PEER_CLOSED);
        control.reset();
        assert_eq!(producer.take_events_rearm(), PIPE_RESET);
        assert_eq!(consumer.take_events_rearm(), PIPE_RESET);
        assert_ne!(consumer.readiness().flags & 2, 0);
        consumer.request(1).unwrap();
        assert_ne!(consumer.take_events_rearm() & PIPE_RESET, 0);
    }
}

#[test]
fn request_during_active_reservation_waits_for_release() {
    let (mut producer, consumer, control) = create_pipe(4096).unwrap();
    let reservation = producer.try_reserve(10).unwrap();
    // Models another metadata observer waiting on this role's busy reservation.
    control.request_producer(1).unwrap();
    drop(reservation);
    assert_eq!(producer.take_events_rearm(), PIPE_SPACE_AVAILABLE);
    produce(&mut producer, 1);
    assert_eq!(consumer.take_events_rearm(), 0);
}

#[test]
fn publication_registration_and_event_drain_race() {
    use std::sync::Barrier;
    for _ in 0..128 {
        let (mut producer, consumer, _) = create_pipe(4096).unwrap();
        let wake = Arc::new(Wake(AtomicUsize::new(0)));
        consumer.set_notifier(Some(wake.clone()));
        // Observe empty before racing the peer, as a failed read would do.
        assert_eq!(consumer.readiness().bytes, 0);
        let barrier = Barrier::new(3);
        let drained = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                consumer.request(1).unwrap();
            });
            scope.spawn(|| {
                barrier.wait();
                produce(&mut producer, 1);
            });
            scope.spawn(|| {
                barrier.wait();
                drained.store(consumer.take_events_rearm() as usize, Ordering::Relaxed);
            });
        });
        assert_eq!(wake.0.load(Ordering::Relaxed), 1);
        assert_eq!(
            drained.load(Ordering::Relaxed) as u32 | consumer.take_events_rearm(),
            PIPE_DATA_AVAILABLE
        );
        // Rearming the route must not resurrect consumed ordinary demand.
        produce(&mut producer, 1);
        assert_eq!(wake.0.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn terminal_transition_racing_request_and_callback_is_not_lost() {
    use std::sync::Barrier;
    for reset in [false, true] {
        for _ in 0..32 {
            let (_p, consumer, control) = create_pipe(4096).unwrap();
            let barrier = Barrier::new(3);
            let drained = AtomicUsize::new(0);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    consumer.request(4096).unwrap();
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
                    drained.store(consumer.take_events_rearm() as usize, Ordering::Relaxed);
                });
            });
            let expected = if reset { PIPE_RESET } else { PIPE_PEER_CLOSED };
            assert_ne!(
                drained.load(Ordering::Relaxed) as u32 | consumer.take_events_rearm(),
                0
            );
            assert_eq!(consumer.readiness().flags, if reset { 2 } else { 1 });
            consumer.request(1).unwrap();
            assert_eq!(consumer.take_events_rearm(), expected);
        }
    }
}
