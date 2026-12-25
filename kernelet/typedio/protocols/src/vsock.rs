// SPDX-License-Identifier: MPL-2.0
//! Routed stream control. Established flows use two independent byte pipes.
//! Enable the endpoint-bearing definitions for `image` alongside its Producer/
//! Consumer implementation; the host ABI and all control types are shared now.
use typed_io::Message;
#[cfg(feature = "host")]
use typed_io::Protocol;
#[cfg(feature = "host")]
use typed_io::{Consumer, Producer};

pub const HOST_CID: u32 = 2;
pub const DEFAULT_MAX_FLOWS: u32 = 128;
#[derive(Clone, Copy, Debug, Message)]
pub struct VsockConfig {
    pub cid: u32,
    pub max_flows: u32,
    pub pipe_capacity: u32,
    pub max_control_queues: u32,
    pub max_control_queue_depth: u32,
    /// Assigned by the router. Offers use (attempt_epoch << 32) | sequence,
    /// where sequence is strictly increasing, nonzero, and never wraps. This
    /// prevents late controls from matching a new attachment that reuses a CID.
    pub attempt_epoch: u32,
}
impl VsockConfig {
    pub fn new(cid: u32) -> Self {
        Self {
            cid,
            max_flows: DEFAULT_MAX_FLOWS,
            pipe_capacity: 1024 * 1024,
            max_control_queues: 2,
            max_control_queue_depth: 256,
            attempt_epoch: 0,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Message)]
pub struct ContextId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Message)]
pub struct Port(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Message)]
pub struct AttemptId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Message)]
pub struct Address {
    pub cid: ContextId,
    pub port: Port,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Message)]
pub struct Flow {
    pub source: Address,
    pub destination: Address,
}
impl Flow {
    pub fn reverse(self) -> Self {
        Self {
            source: self.destination,
            destination: self.source,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Message)]
pub enum ShutdownDirection {
    Send,
    Receive,
    Both,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Message)]
pub enum VsockControlKind {
    ConnectOffer,
    ConnectAccept,
    Shutdown(ShutdownDirection),
    Reset,
    /// Refuses a pending offer with Refused, BacklogFull, or NoResources.
    ConnectReject(VsockError),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Message)]
pub struct VsockControlMessage {
    pub flow: Flow,
    pub attempt: AttemptId,
    pub kind: VsockControlKind,
}
/// Errors are explicit replies/events; ControlSent only acknowledges a transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Message)]
pub enum VsockError {
    Invalid,
    UnknownDestination,
    Refused,
    BacklogFull,
    Duplicate,
    NoResources,
    Reset,
}
#[cfg(feature = "host")]
#[derive(Message)]
pub enum VsockRequest {
    SendControl(VsockControlMessage),
    ReceiveEvent,
}
#[cfg(feature = "host")]
#[derive(Message)]
pub enum VsockReply {
    ControlSent,
    Event(VsockEvent),
    Error(VsockError),
}
#[cfg(feature = "host")]
#[derive(Message)]
pub enum VsockEvent {
    Control(VsockControlMessage),
    Established {
        flow: Flow,
        attempt: AttemptId,
        tx: Producer,
        rx: Consumer,
    },
    /// Terminal setup failure; flow.source is peer, destination is recipient.
    Failed {
        flow: Flow,
        attempt: AttemptId,
        error: VsockError,
    },
}
pub struct VsockProtocol;
#[cfg(feature = "host")]
impl Protocol for VsockProtocol {
    type Config = VsockConfig;
    type Request = VsockRequest;
    type Reply = VsockReply;
    const ID: u64 = 0x0056534f434b;
}
