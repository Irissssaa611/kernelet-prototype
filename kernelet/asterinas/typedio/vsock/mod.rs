// SPDX-License-Identifier: MPL-2.0

//! AF_VSOCK stream sockets over TypedIO control queues and host byte pipes.

mod connected;
mod transport;

use alloc::collections::VecDeque;
use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use connected::{Connected, Direction};
pub(crate) use transport::init;
use transport::{Binding, Driver};
use typed_io_protocols::vsock::*;

use crate::{
    events::IoEvents,
    fs::file::{FileCommon, FileLike},
    net::socket::{
        Socket, new_socket_common,
        options::{Error as SocketError, SocketOption, macros::sock_option_mut},
        private::SocketPrivate,
        util::{
            MessageHeader, RecvFlags, RecvOutput, SendFlags, SockShutdownCmd, SocketAddr,
            options::{
                GetSocketLevelOption, SetSocketLevelOption, SocketOptionSet, SocketTimeouts,
            },
        },
        vsock::{
            VsockSocketAddr,
            addr::{EPHEMERAL_PORT_START, VMADDR_CID_ANY, VMADDR_PORT_ANY},
        },
    },
    prelude::*,
    process::signal::{PollHandle, Pollable, Pollee},
    util::{MultiRead, MultiWrite, net::SockType},
};

pub(crate) struct VsockStreamSocket {
    core: Arc<Core>,
    options: Mutex<SocketOptionSet>,
    timeouts: SocketTimeouts,
    common: FileCommon,
}

struct Core {
    // Never acquire this mutex from pipe IRQ callbacks. Clone Connected before
    // doing I/O, leaving send and receive independently serialized.
    state: Mutex<State>,
    // Sticky across connection establishment; short I/O renews poll demand only.
    polled: Arc<AtomicBool>,
    pollee: Pollee,
    driver: Arc<Driver>,
}

struct State {
    binding: Option<Arc<Binding>>,
    phase: Phase,
    error: Option<Errno>,
}

enum Phase {
    Idle,
    Connecting,
    Connected(Arc<Connected>),
    Listening {
        backlog: usize,
        pending: VecDeque<Arc<Core>>,
    },
    Failed,
}

impl Core {
    fn new(driver: Arc<Driver>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                binding: None,
                phase: Phase::Idle,
                error: None,
            }),
            polled: Arc::new(AtomicBool::new(false)),
            pollee: Pollee::new(),
            driver,
        })
    }

    fn connected(&self) -> Result<Arc<Connected>> {
        let state = self.state.lock();
        match &state.phase {
            Phase::Connected(connection) => Ok(connection.clone()),
            _ => Err(errno!(ENOTCONN, "the vsock socket is not connected")),
        }
    }

    fn fail(&self, error: Errno) {
        let mut state = self.state.lock();
        if matches!(state.phase, Phase::Connecting) {
            state.phase = Phase::Failed;
            state.error = Some(error);
        }
        drop(state);
        self.pollee
            .notify(IoEvents::OUT | IoEvents::ERR | IoEvents::HUP);
    }

    fn events(&self) -> IoEvents {
        let state = self.state.lock();
        let mut events = if state.error.is_some() {
            IoEvents::ERR
        } else {
            IoEvents::empty()
        };
        match &state.phase {
            Phase::Idle => events |= IoEvents::OUT | IoEvents::HUP,
            Phase::Connecting => (),
            Phase::Failed => events |= IoEvents::OUT | IoEvents::HUP,
            Phase::Connected(connection) => events |= connection.events(),
            Phase::Listening { pending, .. } => {
                if pending
                    .iter()
                    .any(|s| matches!(s.state.lock().phase, Phase::Connected(_)))
                {
                    events |= IoEvents::IN;
                }
            }
        }
        events
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        // Let the control worker reap attempts whose socket has gone away.
        self.driver.wake_worker();
    }
}

impl VsockStreamSocket {
    pub(crate) fn new(nonblocking: bool) -> Result<Arc<Self>> {
        let driver = transport::driver()
            .ok_or_else(|| errno!(EAFNOSUPPORT, "no TypedIO vsock attachment"))?;
        Ok(Self::from_core(Core::new(driver.clone()), nonblocking))
    }

    fn from_core(core: Arc<Core>, nonblocking: bool) -> Arc<Self> {
        let options = SocketOptionSet::new_vsock_stream(core.driver.pipe_capacity());
        Arc::new(Self {
            core,
            options: Mutex::new(options),
            timeouts: SocketTimeouts::new(),
            common: new_socket_common(nonblocking),
        })
    }

    fn bind_locked(&self, state: &mut State, port: u32) -> Result<()> {
        state.binding = Some(self.core.driver.bind(port)?);
        Ok(())
    }

    fn check_connect(&self) -> Result<()> {
        let mut state = self.core.state.lock();
        match state.phase {
            Phase::Connected(_) => Ok(()),
            Phase::Connecting => Err(errno!(EAGAIN, "vsock connection is pending")),
            _ => {
                let code = state.error.take().unwrap_or(Errno::ECONNABORTED);
                self.core.pollee.invalidate();
                Err(Error::new(code))
            }
        }
    }

    fn try_accept(&self, nonblocking: bool) -> Result<(Arc<dyn FileLike>, SocketAddr)> {
        let mut state = self.core.state.lock();
        let Phase::Listening { pending, .. } = &mut state.phase else {
            return Err(errno!(EINVAL, "the vsock socket is not listening"));
        };
        pending.retain(|connection| !matches!(connection.state.lock().phase, Phase::Failed));
        let index = pending
            .iter()
            .position(|connection| matches!(connection.state.lock().phase, Phase::Connected(_)))
            .ok_or_else(|| errno!(EAGAIN, "no vsock connection ready to accept"))?;
        let core = pending.remove(index).unwrap();
        let peer = core.connected()?.peer;
        self.core.pollee.invalidate();
        Ok((Self::from_core(core, nonblocking), peer.into()))
    }
}

impl Pollable for VsockStreamSocket {
    fn poll(&self, mask: IoEvents, poller: Option<&mut PollHandle>) -> IoEvents {
        if poller.is_some() {
            self.core.polled.store(true, Ordering::Relaxed);
        }
        self.core
            .pollee
            .poll_with(mask, poller, || self.core.events())
    }
}

impl SocketPrivate for VsockStreamSocket {
    fn is_nonblocking(&self) -> bool {
        self.common.is_nonblocking()
    }
}

impl Socket for VsockStreamSocket {
    fn bind(&self, address: SocketAddr) -> Result<()> {
        let address = VsockSocketAddr::try_from(address)?;
        if address.cid != VMADDR_CID_ANY && address.cid != self.core.driver.cid() {
            return Err(errno!(EADDRNOTAVAIL, "vsock CID is not local"));
        }
        if address.port != 0
            && let Ok(port) = u16::try_from(address.port)
        {
            crate::net::socket::util::check_port_privilege(port)?;
        }
        let mut state = self.core.state.lock();
        if state.binding.is_some() || !matches!(state.phase, Phase::Idle) {
            return Err(errno!(EINVAL, "the vsock socket is already bound"));
        }
        self.bind_locked(&mut state, address.port)
    }

    fn listen(&self, backlog: usize) -> Result<()> {
        let mut state = self.core.state.lock();
        let backlog = backlog.clamp(1, self.core.driver.max_flows());
        match &mut state.phase {
            Phase::Idle => (),
            Phase::Listening {
                backlog: current, ..
            } => {
                *current = backlog;
                return Ok(());
            }
            _ => return Err(errno!(EINVAL, "the vsock socket is connected")),
        }
        if state.binding.is_none() {
            self.bind_locked(&mut state, VMADDR_PORT_ANY)?;
        }
        self.core
            .driver
            .listen(state.binding.as_ref().unwrap().port, &self.core);
        state.phase = Phase::Listening {
            backlog,
            pending: VecDeque::with_capacity(backlog),
        };
        self.core.pollee.invalidate();
        Ok(())
    }

    fn connect(&self, address: SocketAddr) -> Result<()> {
        let peer = VsockSocketAddr::try_from(address)?;
        if peer.port == 0 || peer.port == VMADDR_PORT_ANY || peer.cid == VMADDR_CID_ANY {
            return Err(errno!(EINVAL, "invalid vsock peer address"));
        }
        {
            let mut state = self.core.state.lock();
            match state.phase {
                Phase::Idle | Phase::Failed => (),
                Phase::Connecting => {
                    return Err(errno!(EALREADY, "vsock connection already pending"));
                }
                Phase::Connected(_) => {
                    return Err(errno!(EISCONN, "the vsock socket is connected"));
                }
                Phase::Listening { .. } => {
                    return Err(errno!(EINVAL, "the vsock socket is listening"));
                }
            }
            if state.binding.is_none() {
                self.bind_locked(&mut state, VMADDR_PORT_ANY)?;
            }
            let local = Address {
                cid: ContextId(self.core.driver.cid()),
                port: Port(state.binding.as_ref().unwrap().port),
            };
            self.core.driver.connect(
                &self.core,
                Flow {
                    source: local,
                    destination: Address {
                        cid: ContextId(peer.cid),
                        port: Port(peer.port),
                    },
                },
            )?;
            state.phase = Phase::Connecting;
            state.error = None;
            self.core.pollee.invalidate();
        }
        if self.is_nonblocking() {
            return Err(errno!(EINPROGRESS, "vsock connection started"));
        }
        // The control worker also expires nonblocking attempts after CONNECT_TIMEOUT.
        self.wait_events(IoEvents::OUT, self.timeouts.send_timeout().as_ref(), || {
            self.check_connect()
        })
        .map_err(|e| {
            if e.error() == Errno::ETIME {
                errno!(EINPROGRESS, "vsock connect send timeout expired")
            } else {
                e
            }
        })
    }

    fn accept(&self, nonblocking: bool) -> Result<(Arc<dyn FileLike>, SocketAddr)> {
        self.block_on(IoEvents::IN, self.timeouts.recv_timeout(), || {
            self.try_accept(nonblocking)
        })
    }

    fn shutdown(&self, cmd: SockShutdownCmd) -> Result<()> {
        self.core.connected()?.shutdown(cmd)
    }

    fn addr(&self) -> Result<SocketAddr> {
        let state = self.core.state.lock();
        Ok(VsockSocketAddr {
            cid: self.core.driver.cid(),
            port: state.binding.as_ref().map_or(u32::MAX, |b| b.port),
        }
        .into())
    }

    fn peer_addr(&self) -> Result<SocketAddr> {
        Ok(self.core.connected()?.peer.into())
    }

    fn get_option(&self, option: &mut dyn SocketOption) -> Result<()> {
        sock_option_mut!(match option {
            error @ SocketError => {
                let mut state = self.core.state.lock();
                let code = state.error.take().or_else(|| match &state.phase {
                    Phase::Connected(connection) => connection.take_error(),
                    _ => None,
                });
                error.set(code.map(Error::new));
                self.core.pollee.invalidate();
                return Ok(());
            }
            _ => (),
        });
        self.options.lock().get_option(option, self)
    }

    fn set_option(&self, option: &dyn SocketOption) -> Result<()> {
        self.options.lock().set_option(option, self).map(|_| ())
    }

    fn sendmsg(
        &self,
        reader: &mut dyn MultiRead,
        header: MessageHeader,
        flags: SendFlags,
    ) -> Result<usize> {
        if header.addr.is_some() {
            return Err(errno!(EISCONN, "vsock stream already has a destination"));
        }
        if !header.control_messages.is_empty() {
            return Err(errno!(EOPNOTSUPP, "vsock ancillary data is unsupported"));
        }
        let connection = self.core.connected()?;
        connection.wait_io(
            Direction::Send {
                remaining_bytes: reader.sum_lens(),
            },
            self.is_nonblocking() || flags.contains(SendFlags::MSG_DONTWAIT),
            self.timeouts.send_timeout(),
            || connection.send(reader),
        )
    }

    fn recvmsg(
        &self,
        writer: &mut dyn MultiWrite,
        flags: RecvFlags,
    ) -> Result<(RecvOutput, MessageHeader)> {
        let connection = self.core.connected()?;
        let peek = flags.contains(RecvFlags::MSG_PEEK);
        let n = connection.wait_io(
            Direction::Receive,
            self.is_nonblocking() || flags.contains(RecvFlags::MSG_DONTWAIT),
            self.timeouts.recv_timeout(),
            || connection.recv(writer, peek),
        )?;
        Ok((
            RecvOutput::new_for_stream(n),
            MessageHeader::new(None, Vec::new()),
        ))
    }

    fn common(&self) -> &FileCommon {
        &self.common
    }
}

impl GetSocketLevelOption for VsockStreamSocket {
    fn socket_type(&self) -> SockType {
        SockType::SOCK_STREAM
    }

    fn socket_protocol(&self) -> Option<i32> {
        Some(0)
    }

    fn is_listening(&self) -> bool {
        matches!(self.core.state.lock().phase, Phase::Listening { .. })
    }

    fn socket_timeouts(&self) -> Option<&SocketTimeouts> {
        Some(&self.timeouts)
    }
}

impl SetSocketLevelOption for VsockStreamSocket {
    fn socket_timeouts(&self) -> Option<&SocketTimeouts> {
        Some(&self.timeouts)
    }
}
