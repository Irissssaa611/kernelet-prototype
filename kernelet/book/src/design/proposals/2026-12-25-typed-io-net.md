# 2026-12-25 TypedIO Net

## Overview

We propose TypedIO-net, a virtual Ethernet device for Asterinas running inside a kernelet. Once the network is configured, clients on the Linux host can use ordinary TCP sockets to access services in the kernelet. Applications continue to use IP addresses and ports as before. Each endpoint's network stack manages its side of the connection.

The device has two components. A frontend driver in the kernelet exchanges Ethernet frames with Asterinas. A backend service in Linux exchanges those frames through a virtual network interface on the host. TypedIO is the common framework through which kernelet drivers access Linux services. It carries requests and replies and manages access to buffers.

## Background and motivation

### The kernelet currently has only a loopback interface

Suppose a web service in a kernelet listens on port 8080 on all local IPv4 addresses. A client in the same kernelet can reach it at `127.0.0.1:8080`. Using the same address on the Linux host connects to port 8080 on the host itself.

<div class="background">

**Network interfaces: loopback.** A network interface is where traffic enters or leaves a network stack. The loopback interface `lo` sends outgoing traffic back to the same stack. The Linux host and the kernelet have separate network stacks, so `127.0.0.1` refers to a different system on each side.

</div>

To give the host access to the service, suppose we assign `192.168.10.1` to the host and `192.168.10.2` to the kernelet on the same link. The host can then connect to `192.168.10.2:8080`. The kernelet currently has only a loopback interface and lacks the network device it needs to join this link.

### How native Asterinas brings up a network device

VirtIO-net is one of the virtual Ethernet devices that native Asterinas supports. Once the system discovers the device, the driver registers it with the kernel. The network stack reads the device's Ethernet address, creates an Ethernet interface, and registers receive and transmit callbacks. The driver transfers frames. The network stack selects routes, parses protocols, and maintains connections.

A kernelet runs in an isolated environment provided by the Linux host. To reuse the existing network stack, we need a driver that implements the same network device interface and can pass frames to Linux.

<div class="background">

**Sockets: address families.** An application selects an address family when it creates a socket. `AF_INET` uses an IPv4 address and a port. `AF_VSOCK` uses an instance identifier and a port. Even when the port numbers match, the two addresses identify different communication endpoints.

</div>

The TypedIO-vsock proposal serves applications that use `AF_VSOCK`. The web service and client in this example use `AF_INET`. To keep the existing applications and TCP/IP stack, we need to connect to Linux below the network stack.

## Device model

### One network device serves one Ethernet interface

In the proposed model, each TypedIO-net device provides one endpoint for sending and receiving Ethernet frames. The network stack can send data from many connections through the same device. It can also use the device to send control frames that belong to no connection.

<div class="background">

**Ethernet: frames and addresses.** An Ethernet frame consists of a header and a payload. A standard Ethernet header contains the destination MAC address, the source MAC address, and a type field. A MAC address identifies an Ethernet endpoint on the link. The type field tells the receiver how to interpret the payload. The same device can receive frames carrying IPv4 packets and frames carrying Address Resolution Protocol (ARP) requests.

</div>

In the web service example, each of the three identifiers serves a different purpose.

| Identifier | Example | Purpose |
| --- | --- | --- |
| TCP port | `8080` | Identifies the service that receives the data |
| IPv4 address | `192.168.10.2` | Assigned to the kernelet's network interface for addressing at the IP layer |
| MAC address | `02:00:00:00:00:02` | Identifies the kernelet's Ethernet interface for frame delivery on the same link |

The device reports its MAC address to Asterinas. The respective protocol layers manage IP addresses, routes, and listening ports.

### Frame boundaries and lengths

**Each successful receive delivers one frame to the network stack. Each transmit takes one frame from the stack.** The sender's TCP implementation can split the bytes an application writes into multiple segments. By the time the device takes over, the network stack has already determined the boundaries of each frame.

![Ethernet frames carrying an ARP request and TCP data|580](typedio-net-frames.svg)

<div class="background">

**Ethernet: address resolution.** The host broadcasts an ARP request for the MAC address associated with the next hop's IPv4 address. In this example, the kernelet is the next hop. Asterinas recognizes that the requested IP address belongs to a local interface and replies with that interface's MAC address.

</div>

The receiver starts reading at the destination MAC address. The frame length counts only the bytes delivered and excludes unused space at the end of the buffer. The backend writes only complete frames within the agreed length limits into the receive buffer. If a frame read from TAP is oversized or truncated, the backend discards it and keeps the receive request pending for the next frame.

<div class="background">

**Ethernet: maximum transmission unit (MTU).** The MTU specifies the maximum payload length of an Ethernet frame and thus limits the size of an IP packet. The device also needs room for the Ethernet header. For example, a 1500-byte IP packet with a standard 14-byte Ethernet header occupies 1514 bytes at the driver interface.

</div>

### Device configuration and capabilities

**The host supplies both required fields of `NetConfig`, the MAC address and the MTU.** The frontend uses these values to create the Ethernet interface and determine how much space to reserve for each incoming frame. For example, the host assigns the kernelet the MAC address `02:00:00:00:00:02` and an MTU of 1500 bytes. Asterinas uses this address in ARP replies, and the driver must be able to send and receive standard Ethernet frames up to 1514 bytes long.

<div class="background">

**Virtual network devices: configuration and feature negotiation.** Configuration describes the properties of a particular device. For optional features, the driver and device must agree on which side performs each operation. For example, with transmit checksum offload enabled, the driver can hand the device a packet with a partially computed checksum and indicate where the device should finish the calculation. If the two sides disagree about this feature, the receiver may get a packet with an incorrect checksum.

</div>

A VirtIO device first advertises its features. The driver selects the ones to enable, and the device confirms whether it accepts the selection. For example, after negotiating `VIRTIO_NET_F_MTU`, the driver reads the MTU supplied by the device. The native Asterinas driver declares support only for `MAC` and `STATUS`, so it uses the default frame length limit of 1514 bytes.

In TypedIO-net, the host manages address assignment and supplies an MTU that both the transmit and receive paths support. The frontend therefore has no need to generate an address or guess the length limit.

An attachment binds a network device to the kernelet that the host authorizes to use it. `NetConfig` remains constant for the lifetime of that attachment.

```rust
#[derive(Message)]
pub struct NetConfig {
    pub mac: [u8; 6],
    // Maximum Ethernet payload in bytes in either direction, excluding
    // the standard 14-byte Ethernet header.
    // The device may support a lower limit than the protocol can represent.
    // For example, an mtu of 1500 requires both sides to support 1514-byte frames.
    pub mtu: u16,
}
```

**Length calculation.** The driver computes the maximum frame length using an integer wider than `u16` to avoid overflow when adding 14 bytes. In Asterinas, `EtherIface::mtu()` currently returns the driver's frame length limit directly. Userspace queries see the same value. During integration, verify that the interface reports an IP MTU of 1500 while the driver can still send and receive 1514-byte frames.

**Reconfiguration.** Before changing the address or MTU, the host stops admitting requests on the old attachment and waits for outstanding accesses to end. If an external change to TAP invalidates the current agreement, the backend should stop delivering frames under the old configuration and trigger removal. Once the host reattaches the device, the frontend must rediscover it and prepare its resources again.

### Operations visible to the network stack

The frontend will implement the existing Asterinas `AnyNetworkDevice` interface. It defines the operations a network driver must provide to the stack, including sending and receiving frames and retrieving the MAC address. The directions below are from the kernelet's perspective.

| Operation | Behavior visible to the network stack |
| --- | --- |
| Receive (RX) | `receive()` returns an `RxPacket<LinkLayer>` starting at the Ethernet header. If no frame is ready, it immediately returns `NotReady`, ending this receive pass |
| Transmit (TX) | `send()` sends a `TxPacket<LinkLayer>`. It may return `Busy` if transmit resources are scarce |
| Resume transmission | The network stack calls `can_send()` to check whether it can resume sending |

A successful return from `send()` means only that the driver has accepted the frame. The driver can reuse the associated memory only after the backend has finished accessing the frame data. Higher-layer protocols determine whether the peer received the data. TCP, for example, uses acknowledgment numbers to determine which bytes have arrived.

On receive, the driver hands a complete frame to the network stack. If the stack reads directly from the receive buffer, the driver must wait for the stack to release it before using it for the next frame.

## System architecture

### The frontend, the backend, and the host

The Linux host runs both the kernelet and the backend service for its network device. The diagram groups the components by where they run.

![TypedIO-net frontend and backend on a Linux host|628](typedio-net-architecture.svg)

<div class="background">

**Linux: TAP interfaces.** A TAP interface appears to the Linux network stack as a virtual Ethernet device. The backend attached to TAP can read the frames the stack sends through that device. In the other direction, when the backend writes a frame to TAP, Linux passes it to the network stack as an incoming frame.

</div>

We propose using TAP on the host because both TAP and the Asterinas network device interface operate on complete Ethernet frames. The backend must disable TAP's packet information header and virtual network header so that the frontend starts reading each frame at the destination MAC address.

### Device startup and data transfer

The frontend follows the TypedIO-vsock startup sequence. It discovers the device, reads the configuration, opens the queues, and sets up completion notifications. The host connects the network backend to the designated TAP interface. Once the frontend has confirmed that it can send and receive the largest frame the configuration permits, it registers the device with Asterinas.

The following example uses one transmit queue (TX) and one receive queue (RX). **The frontend submits requests to both queues. The difference is which side supplies the frame.**

| Queue | Frontend submission | Backend action | Frontend action on completion |
| --- | --- | --- | --- |
| TX | Submit one frame from the network stack | Write the frame to TAP. If TAP is temporarily unwritable, wait and retry | Confirm that backend access has ended and reclaim transmit resources |
| RX | Post receive requests in advance, one per frame | Read one frame from TAP and complete one request | Deliver the complete frame to the stack and replenish the receive queue |

### Access rights and device removal

The host framework checks which instance issued each request and which device that instance may access. If the request references a buffer, the framework also validates the memory range and access direction. For example, receiving a frame requires granting the backend write access only to the receive range for that request. The grant excludes the rest of the page containing the buffer.

On device removal, the framework stops accepting new requests. The network backend clears pending operations and ends its access to buffers in flight. The framework can release the memory references held by a request only after it has confirmed that the last access has ended. Even if the kernelet exits unexpectedly, the host framework and network backend must be able to finish cleanup without waiting for the frontend to run.

## Detailed design

### Transmit buffers and completion timing

Suppose the web service in the kernelet is returning a web page to the host. Asterinas encapsulates part of the response in an Ethernet frame and calls `device.send()` to hand it to the frontend. The frame is still in the kernelet's memory. To write it to TAP, the host backend first needs read access to that memory.

#### Preparing and reusing transmit buffers

The network stack can build frames in ordinary memory. The host backend can read only memory that the framework authorizes it to access. The frontend therefore allocates and registers a pool of transmit buffers at device startup and copies each outgoing frame into one of them.

<div class="background">

**Memory registration and DMA synchronization.** Registration identifies memory that the framework can make accessible to the host. Each request submission grants the backend read access to a specific range. After writing each new frame, the frontend must call `sync_to_device()` to make the new data visible to the backend.

</div>

Asterinas may call `send()` in softirq context, where the driver cannot sleep. The frontend has already registered the memory at device startup. Both DMA synchronization and queue submission are non-sleeping, so the frontend can submit the request directly from `send()`.

Consider how the frontend sends one frame using transmit buffer T.

1. **Preparation.** `send()` takes T from the free pool, copies the entire frame into it, and synchronizes the range it wrote. It can release the original packet once the copy finishes. If no buffer is free, it returns `Busy`.
2. **Submission.** Another vCPU may retrieve the completion before submission returns. The frontend therefore records T under the request tag before calling `try_submit()` on the TX queue. Once the queue accepts the request, `send()` returns success. If submission fails, the frontend removes the entry and returns T to the pool. If the queue is temporarily full, the driver returns `Busy`.
3. **Reclamation.** While the request is in flight, the framework keeps the underlying memory alive. The frontend marks T as busy so that another frame cannot overwrite it. Once the frontend retrieves the final completion, it uses the tag to find T and return it to the free pool.

The frontend can skip the copy if the original packet's memory is already registered and the frontend can guarantee that the frame contents remain unchanged until completion. In that case, the frontend must retain the original packet until it retrieves the final completion.

#### TX completion and TAP write retries

TypedIO-net adopts the transmit completion semantics of VirtIO-net. **Once the frontend retrieves the TX completion, it can reuse the transmit buffer.** The frontend does not need to know whether TAP accepted the frame.

After writing the entire frame to TAP, the backend ends its access to T and completes the request. If the write fails with a non-retryable error, the backend discards the frame, records the drop, and completes the request in the same way.

If TAP is temporarily unwritable, the backend keeps the current request pending and retries the same frame once TAP becomes writable. T and the corresponding TX queue slot remain occupied while the backend waits.

The backend must continue processing RX requests while it waits for TAP to become writable. If cancellation takes effect or the device is removed, the backend should stop retrying and end its access to T. The framework then completes the request through the cancellation or removal path without waiting for TAP to become writable again.

### Receive frame delivery and buffer reuse

The frontend can reuse a transmit buffer immediately after transmit completion. At receive completion, the Asterinas network stack is just about to read the frame. **If the stack uses the receive buffer directly, the frontend must wait for the stack to release it before receiving another frame into it.**

The native VirtIO-net driver uses this delivery model. It supplies the device with free buffers in advance. When the stack calls `receive()`, the driver retrieves the buffer containing the frame, adds another free buffer to the receive queue, and hands the frame to the stack.

<div class="background">

**Asterinas: from receive buffer to packet.** The driver holds a receive buffer in an `RxBuffer`. Once a frame arrives, the driver marks the range containing valid data and converts the `RxBuffer` into an `RxPacket` for the network stack. Ownership of the same memory passes from one object to the other without copying the frame data.

</div>

#### From TAP to the network stack

TypedIO-net adopts this delivery model. The frontend submits a registered, writable buffer with each receive request. The backend writes the frame into the buffer and needs to return only the frame length on success. This reuses the memory authorization mechanism for TypedIO-block reads and lets the stack read the incoming frame directly.

Suppose the MTU is 1500 bytes and the frontend posts a 4096-byte receive buffer R for a 42-byte ARP request from the host. **The maximum frame length is 1514 bytes. The backend must discard a 2000-byte frame even though it would fit in R.**

![Receiving an ARP request in buffer R|760](typedio-net-rx.svg)

1. **The frontend posts a receive request.** The frontend records R under the request tag before calling `try_submit()` on the RX queue. Submission should reject a request whose receive range is smaller than the maximum frame length. If submission fails, the frontend removes the entry and reclaims R.
2. **The backend checks frame length and completeness.** The backend reads a frame from TAP into temporary host-private memory. It calls `HostBuffer::copy_to_guest()` to write into R only if the frame is complete and its length falls between the Ethernet header length and the maximum frame length, inclusive (14 to 1514 bytes here). Otherwise, the backend discards the frame and continues waiting for the next one.
3. **The framework checks write access and bounds.** Before copying, `copy_to_guest()` checks that the request still permits writes and that all the data fits within the authorized range (4096 bytes here) starting at the specified offset. If the copy would exceed that range, the framework returns `InvalidArgs` without writing any bytes. If a memory access fault occurs during the copy, the backend must fail the request even if it has already written some of the data. Once the copy succeeds and the backend ends its access, the framework publishes a completion reporting a frame length of 42 bytes in this example.
4. **The frontend validates the completion.** The frontend finds R by tag. If the request failed, the frontend reclaims R without delivering any data. On success, it checks that the reported length falls within the agreed frame length limits and does not exceed the length submitted for R. If the length is invalid, the frontend reclaims R to avoid constructing a packet with an incorrect length. Once the checks pass, the frontend calls `sync_from_device()` to synchronize all 4096 bytes. Its `receive()` method then returns an `RxPacket<LinkLayer>` to the Asterinas network stack with only the first 42 bytes readable.
5. **The buffer returns to the pool.** Once the Asterinas network stack releases the packet, R returns to the free pool and the frontend can post it again. If the request is canceled, the frontend must still retrieve the final completion and confirm that backend access has ended before reclaiming R.

<div class="background">

**TAP: detecting oversized frames.** An ordinary read returns at most as many bytes as the destination can hold. If the backend reads at most 1514 bytes, it cannot distinguish a frame of exactly 1514 bytes from an oversized frame truncated to 1514 bytes. With the extra TAP headers disabled, the backend can allow one extra byte in the read. Reading 1515 bytes in this example proves that the original frame was oversized.

</div>

This approach saves the frontend a copy from R into a separate packet. On the host, `HostBuffer` still limits the range the backend can write. Letting TAP write directly into R would also require guarantees that Linux writes only within the authorized range and ends all access to R before the request completes.

#### Replenishing the receive queue

**Retrieving the completion frees a queue slot even though the network stack may still hold R.** The frontend can fill that slot with another free buffer. If none is available, the frontend should deliver the frame it has already received without waiting for a replacement.

Suppose the receive pool contains just 64 buffers and the frontend has posted all of them. If the frontend follows the native VirtIO-net driver and allocates a replacement before retrieving a completed packet, the lack of a replacement will prevent it from delivering even the first frame. The native buffer pool can grow. A fixed pool of registered buffers must wait for an existing buffer to return.

While the device is running, the frontend should post a new receive request whenever a buffer returns. If a frame is already waiting in TAP, the backend should try to read it as soon as it receives the new request. Reception can then resume even if no more frames arrive.

#### Requirements for reusing the Asterinas receive buffer pool

The Asterinas `DmaPool` can divide a page into several independently allocated segments. A `DmaSegment` holds each allocation. Once released, the segment can be assigned to another packet. Retaining a reference to the entire page keeps the page alive, but the pool can still reuse individual segments within it.

Direct delivery requires retaining the segment allocation and associating it with a memory range registered with TypedIO. The `RxBuffer` holds the segment while the request is in flight. The `RxPacket` takes ownership on delivery. The pool must remain alive until the last segment returns, even if the device has already been removed.

The range synchronized by `RxBuffer::finish_dma()` also needs to change. It currently synchronizes only the valid data, just 42 bytes in this example. For TypedIO, the driver must track the submitted length and the frame length separately. The submitted length determines the range to synchronize. The frame length limits the range the network stack can read.

**Validation pending.** At the same queue depth and memory budget, compare direct delivery with copying the frame and immediately returning R. Measure CPU cost per packet, tail latency, and the drop rate under bursty traffic. In particular, check whether returning a single buffer after the receive pool runs dry allows a waiting frame to reach the stack.

### Determining and reporting link state

Suppose the host administrator temporarily disables `tap0`. The frontend needs to pause transmission and resume when the administrator re-enables the interface. The frontend must learn that the link has recovered even if no frames pass through it in the meantime.

#### How the backend determines link state

The TypedIO-net link connects the kernelet's virtual Ethernet device to the host's TAP interface. **An `Up` link can carry frames in both directions.** The host and kernelet may still be able to communicate over TAP even if the host's external physical network adapter loses its connection.

<div class="background">

**Linux: administrative state and carrier.** The administrative state indicates whether the administrator has enabled the interface. Carrier indicates whether the driver reports that the underlying connection is available. Software controls carrier on TAP. A single TAP interface can have multiple queues, so the interface state alone cannot tell the backend whether its own queue is available.

</div>

While the device is attached, the backend reports `Up` when all three conditions hold. Otherwise, it reports `Down`.

- The administrator has enabled the TAP interface (`IFF_UP`).
- The TAP driver reports carrier (`netif_carrier_ok()`).
- The backend's TAP queue is attached and enabled.

The backend subscribes to state changes before reading the initial state to avoid missing changes during initialization. It rechecks all three conditions whenever the interface, carrier, or queue state changes.

#### Watching for link changes in the frontend

A VirtIO-net driver can reread the link state when it receives a configuration change notification. In TypedIO, `Device::config()` returns a fixed snapshot taken at attachment time. To track the state at runtime, **the frontend watches for link changes through TypedIO's request and completion mechanism.**

Each time the frontend submits `WatchLink`, it includes the last state it observed. On the first watch, or if the state differs, the backend immediately returns the current state in `LinkStatus`. If the states match, the backend holds the request until the state changes and then completes it.

Suppose the link is initially up and the host administrator disables and then re-enables `tap0`.

| Event | How the backend handles the watch | What the frontend does on completion |
| --- | --- | --- |
| Device startup | The first request has no previous state (`None`). Return `Up` immediately | Allow transmission and submit another watch with `Up` |
| Administrator disables `tap0` | Complete the pending request with `Down` | Pause new transmissions, continue processing requests in flight, and submit another watch with `Down` |
| Administrator re-enables `tap0` | Return `Up` after checking that all three conditions hold | Wake the network stack when transmit capacity is available and submit another watch with `Up` |

If the administrator restores `tap0` before the frontend submits its next watch, the last state supplied by the frontend is `Down` and the current state is already `Up`. The backend therefore returns `Up` immediately. The frontend learns the eventual stable state even if several rapid transitions coalesce.

```rust
/// Describes the virtual Ethernet link for this attachment.
#[derive(Message)]
pub enum LinkState {
    Down,
    Up,
}

/// The watch operation in NetRequest. Pass None on the first request
/// and Some(previous_result) on subsequent requests.
/// The request carries no frame buffer. The backend releases the worker
/// thread while it holds the request.
#[derive(Message)]
pub struct WatchLink {
    pub last_seen: Option<LinkState>,
}

/// A successful NetReply reporting the state the backend observed
/// when it completed the comparison.
/// Cancellation and removal use framework errors and events.
/// Neither is encoded as Down.
#[derive(Message)]
pub struct LinkStatus {
    pub current: LinkState,
}
```

The frontend keeps transmission paused until it first receives `Up`. Asterinas uses `LOWER_UP` to indicate that the underlying link is available. It currently sets this flag unconditionally when initializing the Ethernet interface. To integrate TypedIO-net, the interface layer must set or clear `LOWER_UP` as the link state changes while preserving the administrator's setting for the interface. The frontend permits transmission only when the interface is enabled and the link is up.

#### Full queues and device removal

**The frontend must be able to keep watching even when the transmit and receive queues are full.** For example, if RX requests waiting for frames occupy every queue slot, the frontend cannot submit a watch. No frames may arrive while the link is down. The queue design must keep one slot available for the watch. We can reserve a slot in a shared queue or use a separate queue with a depth of 1. The layout remains open.

The backend holds the same lock while comparing states and registering a pending watch so that it cannot miss a link recovery between the two steps. After registering the watch, it rechecks the cancellation and removal flags under the lock. On a state change, cancellation, or removal, the backend takes the request under the lock and completes it outside the lock, ensuring that each request completes exactly once.

When the administrator unregisters `tap0`, the framework sends `REMOVED` to tell the frontend that the attachment has ended. The backend unsubscribes from events and clears pending requests. The frontend stops watching and ignores late `Up` replies from the old attachment. Even if the host later creates an interface with the same name, it requires a new attachment.

**Validation.** Exhaust transmit and receive capacity, stop injecting traffic, and disable and re-enable `tap0`. Check that the frontend detects recovery without any new frames arriving. Then unregister the interface while a watch is pending. Check that the request completes exactly once and the old interface remains disabled.
