// SPDX-License-Identifier: MPL-2.0

//! Queue-owned message encoding transactions and reply decode state.

use super::*;

/// A concrete encoding transaction. Dropping an uncommitted transaction rolls back.
#[derive(Default)]
pub struct EncodeCx<'a> {
    pub(super) queue: Option<&'a Inner>,
    pub(super) slot_head: Option<usize>,
    pub(super) remaining_slots: usize,
    pub(super) count: usize,
    pub(super) credit: Option<RequestTag>,
    pub(super) dry_run: bool,
    pub(super) is_settled: bool,
}

impl EncodeCx<'_> {
    pub(in crate::image) fn reserve(&mut self, segment: &USegment) -> Result<u32, TransferError> {
        let queue = self.queue.ok_or(TransferError::Unsupported)?;
        self.count += 1;
        if self.count > queue.options.buffer_slots as usize
            || segment.size() / PAGE_SIZE > queue.options.max_buffer_pages as usize
        {
            return Err(TransferError::Invalid);
        }
        if self.dry_run {
            return Ok(0);
        }
        let mut state = queue.state.lock();
        if self.remaining_slots == 0 {
            return Err(TransferError::Invalid);
        }
        let index = state.free_slots.pop().expect("reserved slot missing");
        state.reserved_slots -= 1;
        self.remaining_slots -= 1;
        state.slots[index] = Some(Slot {
            previous: self.slot_head,
            _segment: segment.clone(),
        });
        self.slot_head = Some(index);
        Ok(index as u32)
    }

    fn rollback(&mut self) {
        if self.is_settled || self.dry_run {
            return;
        }
        let Some(queue) = self.queue else {
            return;
        };
        // Visit only this transaction's slots, dropping retained frames after
        // each unlock because their final release can call the host allocator.
        while let Some(index) = self.slot_head {
            let slot = {
                let mut state = queue.state.lock();
                let slot = state.slots[index].take().unwrap();
                self.slot_head = slot.previous;
                state.free_slots.push(index);
                slot
            };
            drop(slot);
        }
        let mut state = queue.state.lock();
        state.reserved_slots -= self.remaining_slots;
        if let Some(index) = self.credit.take() {
            state.tags.remove(index.0);
        }
        // Slot exhaustion is detected before acquiring any resources. This
        // rollback can therefore wake only an independently blocked submitter.
        state.notify_capacity_available();
        self.is_settled = true;
    }
}

impl Drop for EncodeCx<'_> {
    fn drop(&mut self) {
        self.rollback();
    }
}

#[derive(Default)]
pub struct DecodeCx<'a> {
    pub(in crate::image) discard: bool,
    pub(super) lifetime: PhantomData<&'a ()>,
}
