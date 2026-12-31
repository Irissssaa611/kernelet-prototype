// SPDX-License-Identifier: MPL-2.0

//! Bounded reclamation of closed queues retained by the image registry.

use super::*;

pub(super) fn cleanup_closed() {
    if CLOSED_QUEUES.load(Ordering::Acquire) == 0 {
        return;
    }
    // Snapshot once per pass; no registry guard spans a host service.
    let queues: [Option<Arc<Inner>>; abi::MAX_QUEUES] = {
        let registry = REGISTRY.lock();
        core::array::from_fn(|index| {
            registry[index]
                .as_ref()
                .filter(|queue| queue.closed.load(Ordering::Acquire))
                .cloned()
        })
    };
    for (index, inner) in queues.into_iter().enumerate() {
        let Some(inner) = inner else {
            continue;
        };
        if inner.cleaning.swap(true, Ordering::Acquire) {
            continue;
        }
        if !inner.closed.load(Ordering::Acquire) {
            inner.cleaning.store(false, Ordering::Release);
            continue;
        }
        let id = inner.host_id();
        {
            // SAFETY: The operation contains only scalar handles and flags.
            unsafe { service(abi::TAKE_EVENTS, [id, abi::TAKE_EVENTS_DISARM, 0, 0]) }
        }
        .expect("TypedIO closed TAKE_EVENTS failed");
        let backlog = inner.state.lock().backlog.pop_front();
        let (completion, returned) = if let Some(backlog) = backlog {
            (Some(backlog), [const { None }; abi::RETURN_BATCH])
        } else {
            inner.pop()
        };
        let backlog_empty = inner.state.lock().backlog.is_empty();
        // SAFETY: The operation contains only scalar handles and flags.
        let retired = backlog_empty
            && match unsafe { service(abi::RETIRE_QUEUE, [id, 0, 0, 0]) } {
                Ok(_) => true,
                Err(TransportError(abi::EBUSY)) => false,
                Err(error) => panic!("TypedIO RETIRE failed: {:?}", error),
            };
        if !retired {
            {
                // SAFETY: The operation contains only scalar handles and flags.
                unsafe { service(abi::REARM, [id, abi::REARM_CHECK, 0, 0]) }
            }
            .expect("TypedIO closed REARM failed");
        }
        if retired {
            inner.closed.store(false, Ordering::Release);
        }
        drop(returned);
        if let Some(out) = completion {
            (inner.discard_reply_fn)(&out);
            inner.recycle(out);
        }
        if retired {
            // Serialize registry retirement across vCPUs before another cleanup pass.
            let removed = REGISTRY.lock()[index].take();
            CLOSED_QUEUES.fetch_sub(1, Ordering::Release);
            drop(removed);
        }
        inner.cleaning.store(false, Ordering::Release);
    }
}
