// SPDX-License-Identifier: MPL-2.0

//! Guest attachment request dispatch and teardown.

use alloc::{collections::VecDeque, sync::Arc};

use typed_io::{
    RequestError,
    host::{AcceptedRequest, Backend, Caller, Completer, SpinLock},
};
use typed_io_protocols::vsock::{ContextId, VsockError, VsockProtocol, VsockReply, VsockRequest};

use super::Router;

pub(super) struct VsockBackend {
    pub(super) router: Arc<Router>,
    pub(super) cid: u32,
    pub(super) generation: u64,
    pub(super) receives: Arc<SpinLock<VecDeque<Completer<VsockProtocol>>>>,
}

impl Backend<VsockProtocol> for VsockBackend {
    fn handle(&self, request: AcceptedRequest<VsockProtocol>) {
        let caller = request.caller();
        let (message, done) = request.into_parts();
        let mut state = self.router.state.lock();
        let Some(index) = state.context_index(self.cid) else {
            done.finish_error(RequestError::Cancelled);
            return;
        };
        let context = &mut state.contexts[index];
        if context.generation != self.generation
            || context.caller.is_some_and(|values| values != caller)
        {
            done.finish(VsockReply::Error(VsockError::Invalid));
            return;
        }
        context.caller = Some(caller);
        match message {
            VsockRequest::ReceiveEvent => {
                let mut receives = context.receives.lock();
                // Serialize insertion with cancellation's scan. If the callback
                // ran before dispatch reached us, the flag still prevents retention.
                if done.is_cancelled() {
                    drop(receives);
                    done.finish_error(RequestError::Cancelled);
                    return;
                }
                if let Some(event) = context.events.pop_front() {
                    drop(receives);
                    done.finish(VsockReply::Event(event));
                } else if receives.len() < super::EVENT_LIMIT {
                    receives.push_back(done);
                } else {
                    drop(receives);
                    done.finish(VsockReply::Error(VsockError::NoResources));
                }
            }
            VsockRequest::SendControl(message) => {
                let result = if message.flow.source.cid.0 != self.cid {
                    Err(VsockError::Invalid)
                } else {
                    state.control(message)
                };
                done.finish(result.map_or_else(VsockReply::Error, |()| VsockReply::ControlSent));
            }
        }
    }

    fn cancelled(&self) {
        // Bounded by super::EVENT_LIMIT, with no sleeping router lock or allocation.
        // Remove one cancelled credit at a time; completion drops/encodes outside
        // the receive lock. No temporary vector or IRQ-time allocation is needed.
        for _ in 0..super::EVENT_LIMIT {
            let cancelled = {
                let mut receives = self.receives.lock();
                receives
                    .iter()
                    .position(Completer::is_cancelled)
                    .and_then(|index| receives.remove(index))
            };
            let Some(cancelled) = cancelled else { break };
            cancelled.finish_error(RequestError::Cancelled);
        }
    }

    fn detached(&self, _: Caller) {
        self.remove();
    }
}

impl VsockBackend {
    fn remove(&self) {
        let mut state = self.router.state.lock();
        let Some(index) = state.context_index(self.cid) else {
            return;
        };
        if state.contexts[index].generation != self.generation {
            return;
        }
        let context = state.contexts.swap_remove(index);
        loop {
            let receive = context.receives.lock().pop_front();
            let Some(receive) = receive else { break };
            receive.finish_error(RequestError::Cancelled);
        }
        while let Some(connection) = state
            .flows
            .iter()
            .find(|connection| connection.flow.involves(ContextId(self.cid)))
        {
            let (flow, attempt) = (connection.flow, connection.attempt);
            state.reset(flow, attempt, VsockError::Reset);
        }
    }
}

impl Drop for VsockBackend {
    fn drop(&mut self) {
        self.remove();
    }
}
