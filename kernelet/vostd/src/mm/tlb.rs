// SPDX-License-Identifier: MPL-2.0

//! Synchronous Linux TLB invalidations.
//!
//! Each cursor merges its pending invalidations into a single covering
//! range. Linux chooses the shootdown strategy and waits for all CPUs
//! that may cache translations from the target address space.

use core::ops::Range;

use super::{PAGE_SIZE, Vaddr};
use crate::cpu::PinCurrentCpu;

/// Encodes either a full address-space invalidation or an aligned range.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TlbFlushOpKind {
    All,
    Range(Range<Vaddr>),
}

/// A TLB flush operation: one page, a run of pages, or everything.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TlbFlushOp(TlbFlushOpKind);

impl TlbFlushOp {
    /// Flushes every TLB entry of the space.
    pub const fn for_all() -> Self {
        TlbFlushOp(TlbFlushOpKind::All)
    }

    /// Flushes one page.
    pub const fn for_single(addr: Vaddr) -> Self {
        let start = addr & !(PAGE_SIZE - 1);
        assert!(start < super::MAX_USERSPACE_VADDR);
        TlbFlushOp(TlbFlushOpKind::Range(start..start + PAGE_SIZE))
    }

    /// Flushes a range of pages.
    pub const fn for_range(range: Range<Vaddr>) -> Self {
        assert!(
            range.start.is_multiple_of(PAGE_SIZE),
            "range start must be page-aligned"
        );
        assert!(
            range.end.is_multiple_of(PAGE_SIZE),
            "range end must be page-aligned"
        );
        assert!(range.start < range.end, "range must not be empty");
        TlbFlushOp(TlbFlushOpKind::Range(range))
    }

    /// Invalidates the active space via the host, including any remote aliases.
    pub fn perform_on_current(&self) {
        super::backend::Backend::flush_current(&self.0);
    }
}

/// What a flusher flushes through: the space's host side.
pub(crate) trait FlushTarget {
    fn flush(&self, op: &TlbFlushOpKind);
}

/// A TLB flusher, dedicated to one cursor.
pub struct TlbFlusher<'a, G: PinCurrentCpu> {
    target: &'a dyn FlushTarget,
    pending: Option<TlbFlushOpKind>,
    _pin_current: G,
}

impl<'a, G: PinCurrentCpu> TlbFlusher<'a, G> {
    pub(crate) fn new(target: &'a dyn FlushTarget, pin_current_guard: G) -> Self {
        Self {
            target,
            pending: None,
            _pin_current: pin_current_guard,
        }
    }

    /// Issues a TLB flush operation, to be performed at the next dispatch.
    pub fn issue_tlb_flush(&mut self, op: TlbFlushOp) {
        self.pending = Some(match (self.pending.take(), op.0) {
            (_, TlbFlushOpKind::All) | (Some(TlbFlushOpKind::All), _) => TlbFlushOpKind::All,
            (Some(TlbFlushOpKind::Range(mut r)), TlbFlushOpKind::Range(o)) => {
                r.start = r.start.min(o.start);
                r.end = r.end.max(o.end);
                TlbFlushOpKind::Range(r)
            }
            (None, r @ TlbFlushOpKind::Range(_)) => r,
        });
    }

    /// Synchronously invalidates all pending translations.
    pub fn dispatch_tlb_flush(&mut self) {
        let Some(op) = self.pending.take() else {
            return;
        };
        self.target.flush(&op);
    }

    /// Dispatched flushes have already completed on return from the host.
    pub fn sync_tlb_flush(&mut self) {}
}

impl<G: PinCurrentCpu> Drop for TlbFlusher<'_, G> {
    /// Flush any remaining translations before the cursor unlocks its range.
    fn drop(&mut self) {
        self.dispatch_tlb_flush();
    }
}
