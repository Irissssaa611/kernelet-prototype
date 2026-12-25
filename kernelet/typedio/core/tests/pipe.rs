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
