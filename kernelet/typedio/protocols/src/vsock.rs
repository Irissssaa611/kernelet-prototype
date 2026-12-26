// SPDX-License-Identifier: MPL-2.0

//! Routed stream control. Established flows use two independent byte pipes.

use typed_io::Message;
#[cfg(any(feature = "host", feature = "image"))]
use typed_io::Protocol;
pub use typed_io::abi::{
    VSOCK_CONTROL_QUEUES, VSOCK_DEFAULT_MAX_FLOWS as DEFAULT_MAX_FLOWS, VSOCK_HOST_CID as HOST_CID,
};
#[cfg(any(feature = "host", feature = "image"))]
use typed_io::{Consumer, Producer};
pub const VSOCK_PROTOCOL_ID: u64 = 0x0056_534f_434b;
#[derive(Clone, Copy, Debug, Message)]
pub struct VsockConfig {
    pub cid: u32,
    pub max_flows: u32,
    pub pipe_capacity: u32,
    pub max_control_queues: u32,
    pub max_control_queue_depth: u32,
    /// Assigned by the router. Offers use `(attempt_epoch << 32) | sequence`,
    /// where `sequence` is strictly increasing, nonzero, and never wraps. This
    /// prevents late controls from matching a new attachment that reuses a CID.
    pub attempt_epoch: u32,
}

impl VsockConfig {
    pub fn new(cid: u32) -> Self {
        Self {
            cid,
            max_flows: DEFAULT_MAX_FLOWS,
            pipe_capacity: typed_io::abi::DEFAULT_PIPE_CAPACITY as u32,
            max_control_queues: VSOCK_CONTROL_QUEUES,
            max_control_queue_depth: typed_io::abi::MAX_DEPTH,
            attempt_epoch: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Message, PartialEq)]
pub struct ContextId(pub u32);
#[derive(Clone, Copy, Debug, Eq, Message, PartialEq)]
pub struct Port(pub u32);
#[derive(Clone, Copy, Debug, Eq, Message, PartialEq)]
pub struct AttemptId(pub u64);
#[derive(Clone, Copy, Debug, Eq, Message, PartialEq)]
pub struct Address {
    pub cid: ContextId,
    pub port: Port,
}

#[derive(Clone, Copy, Debug, Eq, Message, PartialEq)]
pub struct Flow {
    pub source: Address,
    pub destination: Address,
}

impl Flow {
    pub fn involves(self, cid: ContextId) -> bool {
        self.source.cid == cid || self.destination.cid == cid
    }

    pub fn same_connection(self, other: Self) -> bool {
        self == other || self == other.reverse()
    }

    pub fn reverse(self) -> Self {
        Self {
            source: self.destination,
            destination: self.source,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Message, PartialEq)]
pub enum ShutdownDirection {
    Send,
    Receive,
    Both,
}

#[derive(Clone, Copy, Debug, Eq, Message, PartialEq)]
pub enum VsockControlKind {
    ConnectOffer,
    ConnectAccept,
    Shutdown(ShutdownDirection),
    Reset,
    /// Refuses a pending offer with `Refused`, `BacklogFull`, or `NoResources`.
    ConnectReject(VsockError),
}

#[derive(Clone, Copy, Debug, Eq, Message, PartialEq)]
pub struct VsockControlMessage {
    pub flow: Flow,
    pub attempt: AttemptId,
    pub kind: VsockControlKind,
}

/// Errors are explicit replies/events; `ControlSent` only acknowledges a transition.
#[derive(Clone, Copy, Debug, Eq, Message, PartialEq)]
pub enum VsockError {
    Invalid,
    UnknownDestination,
    Refused,
    BacklogFull,
    Duplicate,
    NoResources,
    Reset,
}

#[cfg(any(feature = "host", feature = "image"))]
#[derive(Message)]
pub enum VsockRequest {
    SendControl(VsockControlMessage),
    ReceiveEvent,
}

#[cfg(any(feature = "host", feature = "image"))]
#[derive(Message)]
pub enum VsockReply {
    ControlSent,
    Event(VsockEvent),
    Error(VsockError),
}

#[cfg(any(feature = "host", feature = "image"))]
#[derive(Message)]
pub enum VsockEvent {
    Control(VsockControlMessage),
    Established {
        flow: Flow,
        attempt: AttemptId,
        tx: Producer,
        rx: Consumer,
    },
    /// Terminal setup failure; `flow.source` is peer, `flow.destination` is recipient.
    Failed {
        flow: Flow,
        attempt: AttemptId,
        error: VsockError,
    },
}

pub struct VsockProtocol;
#[cfg(any(feature = "host", feature = "image"))]
impl Protocol for VsockProtocol {
    type Config = VsockConfig;
    type Request = VsockRequest;
    type Reply = VsockReply;
    const ID: u64 = VSOCK_PROTOCOL_ID;
}
