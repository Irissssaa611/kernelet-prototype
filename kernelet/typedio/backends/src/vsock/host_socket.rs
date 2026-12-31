// SPDX-License-Identifier: MPL-2.0

//! Host socket state and router-facing socket operations.

use alloc::{collections::VecDeque, sync::Arc};

use typed_io::{abi, host::pipe::Notifier};
use typed_io_protocols::{
    vsock as protocol,
    vsock::{
        Address, AttemptId, ContextId, Flow, Port, ShutdownDirection, VsockControlKind,
        VsockControlMessage, VsockError,
    },
};

use super::{Connected, Router};

pub(super) enum SocketState {
    Idle,
    Listening {
        backlog: usize,
        pending: VecDeque<Arc<Connected>>,
    },
    Connecting {
        flow: Flow,
        attempt: AttemptId,
    },
    Connected(Arc<Connected>),
    Failed(i32),
}
pub(super) struct HostSocket {
    pub(super) id: u64,
    pub(super) port: u32,
    pub(super) notifier: Arc<dyn Notifier>,
    pub(super) state: SocketState,
    pub(super) waiting: bool,
    pub(super) polled: bool,
}

impl HostSocket {
    pub(super) fn notify_waiter(&mut self) {
        if core::mem::take(&mut self.waiting) {
            self.notifier.notify();
        }
    }
}

impl Router {
    pub fn open(&self, notifier: Arc<dyn Notifier>) -> Result<u64, i32> {
        let mut state = self.state.lock();
        if state.sockets.len() == super::MAX_HOST_SOCKETS {
            return Err(abi::ENOSPC);
        }
        let id = state.ids.alloc_socket_id()?;
        state.sockets.push(HostSocket {
            id,
            port: 0,
            notifier,
            state: SocketState::Idle,
            waiting: false,
            polled: false,
        });
        Ok(id)
    }

    pub fn bind(&self, id: u64, port: u32) -> Result<(), i32> {
        let mut state = self.state.lock();
        let index = state.socket_index(id)?;
        if state.sockets[index].port != 0
            || !matches!(state.sockets[index].state, SocketState::Idle)
        {
            return Err(abi::EINVAL);
        }
        let port = if port == 0 {
            state.alloc_ephemeral_port()?
        } else {
            port
        };
        if port == u32::MAX || state.sockets.iter().any(|socket| socket.port == port) {
            return Err(abi::EADDRINUSE);
        }
        state.sockets[index].port = port;
        Ok(())
    }

    pub fn listen(&self, id: u64, backlog: u32) -> Result<(), i32> {
        if backlog == 0 || backlog > super::MAX_BACKLOG {
            return Err(abi::EINVAL);
        }
        let pending = super::try_deque_with_capacity(backlog as usize)?;
        let mut state = self.state.lock();
        let index = state.socket_index(id)?;
        if state.sockets[index].port == 0
            || !matches!(state.sockets[index].state, SocketState::Idle)
        {
            return Err(abi::EINVAL);
        }
        state.sockets[index].state = SocketState::Listening {
            backlog: backlog as usize,
            pending,
        };
        Ok(())
    }

    pub fn connect(&self, id: u64, peer: Address) -> Result<(), i32> {
        let mut state = self.state.lock();
        let index = state.socket_index(id)?;
        if !matches!(state.sockets[index].state, SocketState::Idle) {
            return Err(abi::EALREADY);
        }
        if state.sockets[index].port == 0 {
            state.sockets[index].port = state.alloc_ephemeral_port()?;
        }
        let flow = Flow {
            source: Address {
                cid: ContextId(protocol::HOST_CID),
                port: Port(state.sockets[index].port),
            },
            destination: peer,
        };
        let attempt = AttemptId(state.ids.alloc_host_attempt()?);
        state.sockets[index].state = SocketState::Connecting { flow, attempt };
        if let Err(error) = state.control(VsockControlMessage {
            flow,
            attempt,
            kind: VsockControlKind::ConnectOffer,
        }) {
            state.sockets[index].state = SocketState::Failed(super::errno(error));
            return Err(super::errno(error));
        }
        if matches!(state.sockets[index].state, SocketState::Connected(_)) {
            Ok(())
        } else {
            Err(abi::EINPROGRESS)
        }
    }

    pub fn status(&self, id: u64) -> Result<(), i32> {
        let mut state = self.state.lock();
        let index = state.socket_index(id)?;
        let socket = &mut state.sockets[index];
        match &socket.state {
            SocketState::Connected(_) => Ok(()),
            SocketState::Failed(error) => Err(*error),
            SocketState::Connecting { .. } => {
                socket.waiting = true;
                Err(abi::EINPROGRESS)
            }
            _ => Err(abi::ENOTCONN),
        }
    }

    pub fn connected(&self, id: u64) -> Result<Arc<Connected>, i32> {
        let state = self.state.lock();
        match &state.sockets[state.socket_index(id)?].state {
            SocketState::Connected(connected) => Ok(connected.clone()),
            SocketState::Failed(error) => Err(*error),
            _ => Err(abi::ENOTCONN),
        }
    }

    pub fn accept(&self, id: u64, notifier: Arc<dyn Notifier>) -> Result<(u64, Address), i32> {
        let mut state = self.state.lock();
        let index = state.socket_index(id)?;
        if state.sockets.len() == super::MAX_HOST_SOCKETS {
            return Err(abi::ENOSPC);
        }
        let SocketState::Listening { pending, .. } = &mut state.sockets[index].state else {
            return Err(abi::EINVAL);
        };
        if pending.is_empty() {
            state.sockets[index].waiting = true;
            return Err(abi::EAGAIN);
        }
        let new_id = state.ids.alloc_socket_id()?;
        let SocketState::Listening { pending, .. } = &mut state.sockets[index].state else {
            unreachable!();
        };
        let connected = pending.pop_front().unwrap();
        // Accept consumes the listener's edge without necessarily seeing abi::EAGAIN.
        // The router lock serializes this one-shot request with new connections.
        if state.sockets[index].polled {
            state.sockets[index].waiting = true;
            if matches!(&state.sockets[index].state, SocketState::Listening { pending, .. } if !pending.is_empty())
            {
                state.sockets[index].notify_waiter();
            }
        }
        connected.tx.lock().set_notifier(Some(notifier.clone()));
        connected.rx.lock().set_notifier(Some(notifier.clone()));
        let peer = connected.peer;
        let port = connected.local.port.0;
        state.sockets.push(HostSocket {
            id: new_id,
            port,
            notifier,
            state: SocketState::Connected(connected),
            waiting: false,
            polled: false,
        });
        Ok((new_id, peer))
    }

    pub fn local_address(&self, id: u64) -> Result<Address, i32> {
        let state = self.state.lock();
        let socket = &state.sockets[state.socket_index(id)?];
        Ok(Address {
            cid: ContextId(protocol::HOST_CID),
            port: Port(socket.port),
        })
    }

    pub fn peer_address(&self, id: u64) -> Result<Address, i32> {
        Ok(self.connected(id)?.peer)
    }

    pub fn shutdown(&self, id: u64, how: ShutdownDirection) -> Result<(), i32> {
        self.connected(id)?.shutdown(how);
        Ok(())
    }

    pub fn poll(&self, id: u64) -> u32 {
        let mut state = self.state.lock();
        let Ok(index) = state.socket_index(id) else {
            return abi::POLLERR | abi::POLLHUP;
        };
        state.sockets[index].polled = true;
        match &state.sockets[index].state {
            SocketState::Connected(connected) => connected.poll(),
            SocketState::Failed(_) => abi::POLLOUT | abi::POLLERR | abi::POLLHUP,
            SocketState::Listening { pending, .. } if !pending.is_empty() => {
                abi::POLLIN | abi::POLLRDNORM
            }
            _ => {
                state.sockets[index].waiting = true;
                0
            }
        }
    }

    pub fn close(&self, id: u64) {
        let mut state = self.state.lock();
        let Ok(index) = state.socket_index(id) else {
            return;
        };
        let socket = state.sockets.swap_remove(index);
        match socket.state {
            SocketState::Connected(connected) => {
                connected.shutdown(ShutdownDirection::Both);
            }
            SocketState::Connecting { flow, attempt } => {
                state.reset(flow, attempt, VsockError::Reset);
            }
            SocketState::Listening { pending, .. } => {
                for connected in pending {
                    connected.reset();
                }
            }
            _ => {}
        }
        state.reap();
    }
}
