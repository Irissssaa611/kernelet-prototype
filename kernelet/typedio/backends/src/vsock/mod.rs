// SPDX-License-Identifier: MPL-2.0

//! Bounded CID router and host socket state.
//! All control runs in process context.
//! Lock order: router -> posted receives -> queue metadata, or router -> pipe
//! metadata. Cancellation takes only posted receives -> queue metadata; it never
//! takes the sleeping router lock. Data copies only lock their direction.

use alloc::{collections::VecDeque, sync::Arc, vec::Vec};

use typed_io::{
    abi,
    host::{
        Attachment, Caller, Completer, Mutex, SpinLock, try_deque_with_capacity,
        try_vec_with_capacity,
    },
};
use typed_io_protocols::{
    vsock as protocol,
    vsock::{AttemptId, Flow, VsockConfig, VsockError, VsockEvent, VsockProtocol},
};

mod backend;
mod connected;
mod host_socket;
mod state;
use backend::VsockBackend;
pub use connected::Connected;
use connected::FlowPipes;
use host_socket::{HostSocket, SocketState};

const MAX_CONTEXTS: usize = 64;
const MAX_HOST_SOCKETS: usize = 256;
const MAX_FLOWS: usize = (MAX_CONTEXTS + 1) * protocol::DEFAULT_MAX_FLOWS as usize;
const EVENT_LIMIT: usize = 256;
const MAX_BACKLOG: u32 = 128;
// IANA dynamic/private port range.
const EPHEMERAL_PORT_START: u32 = 49152;

fn errno(error: VsockError) -> i32 {
    match error {
        VsockError::UnknownDestination => abi::EHOSTUNREACH,
        VsockError::Refused | VsockError::BacklogFull => abi::ECONNREFUSED,
        VsockError::Duplicate => abi::EALREADY,
        VsockError::NoResources => abi::ENOSPC,
        VsockError::Reset => abi::ECONNRESET,
        VsockError::Invalid => abi::EINVAL,
    }
}

struct Context {
    cid: u32,
    generation: u64,
    last_attempt: u64,
    caller: Option<Caller>,
    config: VsockConfig,
    events: VecDeque<VsockEvent>,
    receives: Arc<SpinLock<VecDeque<Completer<VsockProtocol>>>>,
}

struct Connection {
    flow: Flow,
    attempt: AttemptId,
    controls: Option<FlowPipes>,
}

struct IdAllocator {
    next_socket_id: u64,
    next_host_attempt: u64,
    next_epoch: u32,
}

impl IdAllocator {
    fn alloc_socket_id(&mut self) -> Result<u64, i32> {
        let id = self.next_socket_id;
        if id > i64::MAX as u64 {
            return Err(abi::EOVERFLOW);
        }
        self.next_socket_id += 1;
        Ok(id)
    }

    fn alloc_host_attempt(&mut self) -> Result<u64, i32> {
        let attempt = self.next_host_attempt;
        self.next_host_attempt = attempt.checked_add(1).ok_or(abi::EOVERFLOW)?;
        Ok(attempt)
    }

    /// Returns the epoch of a new attachment.
    ///
    /// One counter serves all CIDs, so successive attachments that reuse a CID
    /// get different epochs and a delayed control cannot match the new one.
    /// The counter advances only on attachment and needs no storage that would
    /// outlive the attachments. It skips zero and wraps: an epoch can repeat
    /// only after 2^32 - 1 attachments, when no control of its earlier user
    /// can still be pending.
    fn alloc_epoch(&mut self) -> u32 {
        let epoch = self.next_epoch;
        self.next_epoch = match epoch.wrapping_add(1) {
            0 => 1,
            next => next,
        };
        epoch
    }
}

struct State {
    ids: IdAllocator,
    ephemeral: u32,
    contexts: Vec<Context>,
    flows: Vec<Connection>,
    sockets: Vec<HostSocket>,
}

pub struct Router {
    state: Mutex<State>,
}

impl Router {
    pub fn new() -> Result<Arc<Self>, i32> {
        Arc::try_new(Self {
            state: Mutex::new(State {
                ids: IdAllocator {
                    next_socket_id: 1,
                    next_host_attempt: 1,
                    next_epoch: 1,
                },
                ephemeral: EPHEMERAL_PORT_START,
                contexts: try_vec_with_capacity(MAX_CONTEXTS)?,
                flows: try_vec_with_capacity(MAX_FLOWS)?,
                sockets: try_vec_with_capacity(MAX_HOST_SOCKETS)?,
            })?,
        })
        .map_err(|_| abi::ENOMEM)
    }

    pub fn attachment(
        self: &Arc<Self>,
        id: u32,
        mut config: VsockConfig,
    ) -> Result<Attachment, i32> {
        if config.cid < abi::VSOCK_FIRST_GUEST_CID
            || config.cid == abi::VSOCK_CID_ANY
            || config.max_flows == 0
            || config.max_flows > protocol::DEFAULT_MAX_FLOWS
            || !(abi::PAGE_SIZE..=abi::MAX_PIPE_CAPACITY).contains(&(config.pipe_capacity as usize))
            || !config.pipe_capacity.is_power_of_two()
            || config.max_control_queues != protocol::VSOCK_CONTROL_QUEUES
            || config.max_control_queue_depth == 0
            || config.max_control_queue_depth > abi::MAX_DEPTH
        {
            return Err(abi::EINVAL);
        }
        let events = try_deque_with_capacity(EVENT_LIMIT)?;
        let receives = Arc::try_new(SpinLock::new(try_deque_with_capacity(EVENT_LIMIT)?)?)
            .map_err(|_| abi::ENOMEM)?;
        let generation = {
            let mut state = self.state.lock();
            if state
                .contexts
                .iter()
                .any(|context| context.cid == config.cid)
            {
                return Err(abi::EADDRINUSE);
            }
            if state.contexts.len() == MAX_CONTEXTS {
                return Err(abi::ENOSPC);
            }
            config.attempt_epoch = state.ids.alloc_epoch();
            let generation = u64::from(config.attempt_epoch);
            state.contexts.push(Context {
                cid: config.cid,
                generation,
                last_attempt: 0,
                caller: None,
                config,
                events,
                receives: receives.clone(),
            });
            generation
        };
        Attachment::new::<VsockProtocol, _>(
            id,
            VsockBackend {
                router: self.clone(),
                cid: config.cid,
                generation,
                receives,
            },
            config,
            protocol::VSOCK_CONTROL_QUEUES as usize,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhausted_id_spaces_do_not_block_other_attachments() {
        let mut ids = IdAllocator {
            next_socket_id: i64::MAX as u64 + 1,
            next_host_attempt: u64::MAX,
            next_epoch: u32::MAX,
        };
        assert_eq!(ids.alloc_socket_id(), Err(abi::EOVERFLOW));
        assert_eq!(ids.alloc_host_attempt(), Err(abi::EOVERFLOW));
        assert_eq!(ids.alloc_epoch(), u32::MAX);
        assert_eq!(ids.alloc_epoch(), 1);
        assert_eq!(ids.alloc_epoch(), 2);
    }
}
