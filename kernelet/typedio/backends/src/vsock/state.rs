// SPDX-License-Identifier: MPL-2.0

//! Flow admission, control transitions and event delivery.

use core::sync::atomic::Ordering;

use typed_io::{
    RequestError, abi,
    host::{Consumer, Producer, pipe},
};
use typed_io_protocols::{
    vsock as protocol,
    vsock::{
        AttemptId, ContextId, Flow, ShutdownDirection, VsockControlKind, VsockControlMessage,
        VsockError, VsockEvent, VsockReply,
    },
};

use super::{Connected, Connection, FlowPipes, SocketState, State};

impl State {
    fn has_flow_quota(&self, flow: Flow) -> bool {
        let Flow {
            source,
            destination,
        } = flow;
        ![source.cid.0, destination.cid.0].iter().any(|cid| {
            if *cid == protocol::HOST_CID {
                // Guest-facing host flows belong to their guest's
                // attachment budget. Reserve the host quota for
                // host-to-host connections only.
                return source.cid.0 == protocol::HOST_CID
                    && destination.cid.0 == protocol::HOST_CID
                    && self
                        .flows
                        .iter()
                        .filter(|connection| {
                            connection.flow.source.cid.0 == protocol::HOST_CID
                                && connection.flow.destination.cid.0 == protocol::HOST_CID
                        })
                        .count()
                        >= protocol::DEFAULT_MAX_FLOWS as usize;
            }
            let max = self
                .context_index(*cid)
                .map(|index| self.contexts[index].config.max_flows as usize)
                .unwrap_or(0);
            self.flows
                .iter()
                .filter(|connection| connection.flow.involves(ContextId(*cid)))
                .count()
                >= max
        })
    }

    pub(super) fn socket_index(&self, id: u64) -> Result<usize, i32> {
        self.sockets
            .iter()
            .position(|socket| socket.id == id)
            .ok_or(abi::ENOENT)
    }
    pub(super) fn alloc_ephemeral_port(&mut self) -> Result<u32, i32> {
        for _ in 0..super::MAX_HOST_SOCKETS + 1 {
            let port = self.ephemeral;
            self.ephemeral = if port == u32::MAX - 1 {
                super::EPHEMERAL_PORT_START
            } else {
                port + 1
            };
            if !self.sockets.iter().any(|socket| socket.port == port) {
                return Ok(port);
            }
        }
        Err(abi::ENOSPC)
    }
    pub(super) fn context_index(&self, cid: u32) -> Option<usize> {
        self.contexts.iter().position(|context| context.cid == cid)
    }
    pub(super) fn reap(&mut self) {
        self.flows.retain(|connection| {
            !connection
                .controls
                .as_ref()
                .is_some_and(|pipes| pipes.is_closed())
        });
    }

    fn has_admission_room(&self, cid: u32) -> bool {
        self.context_index(cid).is_none_or(|index| {
            let active = self
                .flows
                .iter()
                .filter(|connection| connection.flow.involves(ContextId(cid)))
                .count();
            // Each active flow reserves an additional terminal-event slot.
            self.contexts[index].events.len() + active + 2 <= super::EVENT_LIMIT
        })
    }

    fn has_event_room(&self, cid: u32) -> bool {
        cid == protocol::HOST_CID
            || self
                .context_index(cid)
                .is_some_and(|index| self.contexts[index].events.len() < super::EVENT_LIMIT)
    }

    fn emit(&mut self, cid: u32, event: VsockEvent) -> Result<(), VsockError> {
        if cid == protocol::HOST_CID {
            return self.host_event(event);
        }
        let index = self
            .context_index(cid)
            .ok_or(VsockError::UnknownDestination)?;
        let context = &mut self.contexts[index];
        loop {
            let receive = context.receives.lock().pop_front();
            let Some(receive) = receive else { break };
            if receive.is_cancelled() {
                receive.finish_error(RequestError::Cancelled);
                continue;
            }
            receive.finish(VsockReply::Event(event));
            return Ok(());
        }
        if context.events.len() == super::EVENT_LIMIT {
            return Err(VsockError::NoResources);
        }
        context.events.push_back(event);
        Ok(())
    }

    fn host_event(&mut self, event: VsockEvent) -> Result<(), VsockError> {
        match event {
            VsockEvent::Control(message) if message.kind == VsockControlKind::ConnectOffer => {
                self.host_offer(message)
            }
            VsockEvent::Established {
                flow,
                attempt,
                tx,
                rx,
            } => self.host_established(flow, attempt, tx, rx),
            VsockEvent::Failed {
                flow,
                attempt,
                error,
            } => self.host_failed(flow, attempt, error),
            _ => Ok(()),
        }
    }
    pub(super) fn reset(&mut self, flow: Flow, attempt: AttemptId, error: VsockError) {
        if let Some(index) = self
            .flows
            .iter()
            .position(|connection| connection.matches(flow, attempt))
        {
            let connection = self.flows.swap_remove(index);
            if let Some(controls) = connection.controls {
                controls.initiator_to_acceptor.reset();
                controls.acceptor_to_initiator.reset();
            }
            // Supersede undelivered offers/establishments, freeing event capacity.
            for context in &mut self.contexts {
                context
                    .events
                    .retain(|event| !event_matches(event, connection.flow, attempt));
            }
            let _ = self.emit(
                connection.flow.source.cid.0,
                VsockEvent::Failed {
                    flow: connection.flow.reverse(),
                    attempt,
                    error,
                },
            );
            let _ = self.emit(
                connection.flow.destination.cid.0,
                VsockEvent::Failed {
                    flow: connection.flow,
                    attempt,
                    error,
                },
            );
        }
    }

    fn establish(&mut self, flow: Flow, attempt: AttemptId) -> Result<(), VsockError> {
        let index = self
            .flows
            .iter()
            .position(|connection| {
                connection.flow == flow.reverse() && connection.attempt == attempt
            })
            .ok_or(VsockError::Invalid)?;
        if self.flows[index].controls.is_some() {
            return Err(VsockError::Duplicate);
        }
        if !self.has_event_room(flow.source.cid.0) || !self.has_event_room(flow.destination.cid.0) {
            return Err(VsockError::NoResources);
        }
        let cap = |cid| {
            self.context_index(cid)
                .map(|index| self.contexts[index].config.pipe_capacity as usize)
                .unwrap_or(abi::DEFAULT_PIPE_CAPACITY)
        };
        let capacity = cap(flow.source.cid.0).min(cap(flow.destination.cid.0));
        let (initiator_tx, acceptor_rx, forward) =
            pipe::create_pipe(capacity).map_err(|_| VsockError::NoResources)?;
        let (acceptor_tx, initiator_rx, reverse) =
            pipe::create_pipe(capacity).map_err(|_| VsockError::NoResources)?;
        self.flows[index].controls = Some(FlowPipes {
            initiator_to_acceptor: forward,
            acceptor_to_initiator: reverse,
        });
        // Stored orientation is initiator -> acceptor; flow is acceptor -> initiator.
        self.emit(
            flow.destination.cid.0,
            VsockEvent::Established {
                flow,
                attempt,
                tx: initiator_tx,
                rx: initiator_rx,
            },
        )?;
        self.emit(
            flow.source.cid.0,
            VsockEvent::Established {
                flow: flow.reverse(),
                attempt,
                tx: acceptor_tx,
                rx: acceptor_rx,
            },
        )
    }
    pub(super) fn control(&mut self, message: VsockControlMessage) -> Result<(), VsockError> {
        let Flow {
            source,
            destination,
        } = message.flow;
        if source.port.0 == 0
            || destination.port.0 == 0
            || source.port.0 == u32::MAX
            || destination.port.0 == u32::MAX
            || source == destination
            || message.attempt.0 == 0
        {
            return Err(VsockError::Invalid);
        }
        match message.kind {
            VsockControlKind::ConnectOffer => self.offer(message),
            VsockControlKind::ConnectAccept => self.accept_offer(message),
            VsockControlKind::Reset => {
                self.reset(message.flow, message.attempt, VsockError::Reset);
                Ok(())
            }
            VsockControlKind::ConnectReject(error) => self.reject_offer(message, error),
            VsockControlKind::Shutdown(how) => self.shutdown_flow(message, how),
        }
    }

    fn host_offer(&mut self, message: VsockControlMessage) -> Result<(), VsockError> {
        let index = self
            .sockets
            .iter()
            .position(|socket| {
                socket.port == message.flow.destination.port.0
                    && matches!(socket.state, SocketState::Listening { .. })
            })
            .ok_or(VsockError::Refused)?;
        if let SocketState::Listening { backlog, pending } = &self.sockets[index].state
            && pending.len() >= *backlog
        {
            return Err(VsockError::BacklogFull);
        }
        self.establish(message.flow.reverse(), message.attempt)
    }

    fn host_established(
        &mut self,
        flow: Flow,
        attempt: AttemptId,
        tx: Producer,
        rx: Consumer,
    ) -> Result<(), VsockError> {
        let connection = self
            .flows
            .iter()
            .find(|connection| connection.matches(flow, attempt))
            .ok_or(VsockError::Invalid)?;
        let controls = connection.controls.as_ref().ok_or(VsockError::Invalid)?;
        let controls = if connection.flow.source == flow.destination {
            controls.initiator_roles()
        } else {
            controls.acceptor_roles()
        };
        let index = self
            .sockets
            .iter()
            .position(|socket| {
                socket.port == flow.destination.port.0
                    && match socket.state {
                        SocketState::Connecting {
                            flow: connection,
                            attempt: pending_attempt,
                        } => connection == flow.reverse() && pending_attempt == attempt,
                        SocketState::Listening { .. } => true,
                        _ => false,
                    }
            })
            .ok_or(VsockError::Refused)?;
        let connected = Connected::new(
            flow.destination,
            flow.source,
            tx,
            rx,
            controls,
            self.sockets[index].notifier.clone(),
        )
        .map_err(|_| VsockError::NoResources)?;
        let polled = self.sockets[index].polled;
        match &mut self.sockets[index].state {
            SocketState::Listening { backlog, pending } => {
                if pending.len() >= *backlog {
                    return Err(VsockError::BacklogFull);
                }
                pending.push_back(connected);
            }
            state => {
                connected.polled.store(polled, Ordering::Relaxed);
                *state = SocketState::Connected(connected);
            }
        }
        self.sockets[index].notify_waiter();
        Ok(())
    }

    fn host_failed(
        &mut self,
        flow: Flow,
        attempt: AttemptId,
        error: VsockError,
    ) -> Result<(), VsockError> {
        for socket in &mut self.sockets {
            if let SocketState::Connecting {
                flow: pending_flow,
                attempt: pending_attempt,
            } = socket.state
                && pending_flow == flow.reverse()
                && pending_attempt == attempt
            {
                socket.state = SocketState::Failed(super::errno(error));
                socket.notify_waiter();
            }
        }
        Ok(())
    }

    fn offer(&mut self, message: VsockControlMessage) -> Result<(), VsockError> {
        let Flow {
            source,
            destination,
        } = message.flow;
        if let Some(index) = self.context_index(source.cid.0) {
            let context = &mut self.contexts[index];
            if message.attempt.0 >> 32 != context.config.attempt_epoch as u64
                || message.attempt.0 as u32 == 0
            {
                return Err(VsockError::Invalid);
            }
            if message.attempt.0 <= context.last_attempt {
                return Err(VsockError::Duplicate);
            }
            context.last_attempt = message.attempt.0;
        }
        self.reap();
        if destination.cid.0 != protocol::HOST_CID
            && self.context_index(destination.cid.0).is_none()
        {
            return Err(VsockError::UnknownDestination);
        }
        if self
            .flows
            .iter()
            .any(|connection| connection.flow.same_connection(message.flow))
        {
            return Err(VsockError::Duplicate);
        }
        if self.flows.len() == super::MAX_FLOWS || !self.has_flow_quota(message.flow) {
            return Err(VsockError::NoResources);
        }
        if !self.has_admission_room(source.cid.0) || !self.has_admission_room(destination.cid.0) {
            return Err(VsockError::NoResources);
        }
        self.flows.push(Connection {
            flow: message.flow,
            attempt: message.attempt,
            controls: None,
        });
        if let Err(error) = self.emit(destination.cid.0, VsockEvent::Control(message)) {
            self.reset(message.flow, message.attempt, error);
            return Err(error);
        }
        Ok(())
    }

    fn accept_offer(&mut self, message: VsockControlMessage) -> Result<(), VsockError> {
        let result = self.establish(message.flow, message.attempt);
        if let Err(error) = result
            && error != VsockError::Duplicate
        {
            self.reset(message.flow, message.attempt, error);
        }
        result
    }

    fn reject_offer(
        &mut self,
        message: VsockControlMessage,
        error: VsockError,
    ) -> Result<(), VsockError> {
        if !matches!(
            error,
            VsockError::Refused | VsockError::BacklogFull | VsockError::NoResources
        ) {
            return Err(VsockError::Invalid);
        }
        if !self.flows.iter().any(|connection| {
            connection.flow == message.flow.reverse()
                && connection.attempt == message.attempt
                && connection.controls.is_none()
        }) {
            return Err(VsockError::Invalid);
        }
        self.reset(message.flow, message.attempt, error);
        Ok(())
    }

    fn shutdown_flow(
        &mut self,
        message: VsockControlMessage,
        how: ShutdownDirection,
    ) -> Result<(), VsockError> {
        let connection = self
            .flows
            .iter()
            .find(|connection| connection.matches(message.flow, message.attempt))
            .ok_or(VsockError::Invalid)?;
        let controls = connection.controls.as_ref().ok_or(VsockError::Invalid)?;
        let roles = if connection.flow == message.flow {
            controls.initiator_roles()
        } else {
            controls.acceptor_roles()
        };
        roles.close(how);
        // Pipes carry durable terminal state even if control-event capacity is exhausted.
        self.reap();
        Ok(())
    }
}

fn event_matches(event: &VsockEvent, flow: Flow, attempt: AttemptId) -> bool {
    let (event_flow, event_attempt) = match event {
        VsockEvent::Control(message) => (message.flow, message.attempt),
        VsockEvent::Established { flow, attempt, .. }
        | VsockEvent::Failed { flow, attempt, .. } => (*flow, *attempt),
    };
    event_attempt == attempt && event_flow.same_connection(flow)
}
