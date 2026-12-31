# 2026-12-25 TypedIO Net

- Status: Draft
- Author(s): Irissssaa611
- Discussion: Transmit completion, receive buffer reuse and link state notifications.
- Affected chapters: [TypedIO](2026-11-08-typed-io.md), [vOSTD](../what-vostd-adds-on-top.md) and [stopping a kernelet](../stopping-a-kernelet.md)
- Implementation or experiments: We reviewed the Asterinas network stack and VirtIO-net driver. Kernel tests and performance measurements are still pending.

> This draft predates the current [TypedIO implementation](../../typedio/README.md). Its queue and buffer examples use the earlier proposed interfaces.

## Summary

We propose TypedIO-net, a virtual Ethernet device for Asterinas running inside a kernelet. Once the network is configured, clients on the Linux host can use ordinary TCP sockets to access services in the kernelet. Applications continue to use IP addresses and ports as before. Each endpoint's network stack manages its side of the connection.

The device has two components. A frontend driver in the kernelet exchanges Ethernet frames with Asterinas. A backend service in Linux exchanges those frames through a virtual network interface on the host. TypedIO is the common framework through which kernelet drivers access Linux services. It carries requests and replies and manages access to buffers.

The frontend posts receive requests in advance and watches for link changes asynchronously. The frame delivery and transmit completion rules below are still open for discussion.

## Problem and motivation

### Loopback in kernelets

Suppose a web service in a kernelet listens on port 8080 on all local IPv4 addresses. A client in the same kernelet can reach it at `127.0.0.1:8080`. Using the same address on the Linux host connects to port 8080 on the host itself.

<div class="background">

**Network interfaces: loopback.** A network interface is where traffic enters or leaves a network stack. The loopback interface `lo` sends outgoing traffic back to the same stack. The Linux host and the kernelet have separate network stacks, so `127.0.0.1` refers to a different system on each side.

</div>

To give the host access to the service, suppose we assign `192.168.10.1` to the host and `192.168.10.2` to the kernelet on the same link. The host can then connect to `192.168.10.2:8080`. The kernelet currently has only a loopback interface and lacks the network device it needs to join this link.

### Network drivers in Asterinas

VirtIO-net is one of the virtual Ethernet devices that native Asterinas supports. Once the system discovers the device, the driver registers it with the kernel. The network stack reads the device's Ethernet address, creates an Ethernet interface, and registers receive and transmit callbacks. The driver transfers frames. The network stack selects routes, parses protocols, and maintains connections.

A kernelet runs in an isolated environment provided by the Linux host. To reuse the existing network stack, we need a driver that implements the same network device interface and can pass frames to Linux.

<div class="background">

**Sockets: address families.** An application selects an address family when it creates a socket. `AF_INET` uses an IPv4 address and a port. `AF_VSOCK` uses an instance identifier and a port. Even when the port numbers match, the two addresses identify different communication endpoints.

</div>

The TypedIO-vsock proposal serves applications that use `AF_VSOCK`. The web service and client in this example use `AF_INET`. To keep the existing applications and TCP/IP stack, we need to connect to Linux below the network stack.

## System architecture

### Frontend and backend

The Linux host runs both the kernelet and the backend service for its network device. The diagram groups the components by where they run.

![TypedIO-net frontend and backend on a Linux host|628](typedio-net-architecture.svg)

<div class="background">

**Linux: TAP interfaces.** A TAP interface appears to the Linux network stack as a virtual Ethernet device. The backend attached to TAP can read the frames the stack sends through that device. In the other direction, when the backend writes a frame to TAP, Linux passes it to the network stack as an incoming frame.

</div>

We propose using TAP on the host because both TAP and the Asterinas network device interface operate on complete Ethernet frames. The backend must disable TAP's packet information header and virtual network header so that the frontend starts reading each frame at the destination MAC address.

### Device startup and queues

The frontend follows the TypedIO-vsock startup sequence. It discovers the device, reads the configuration, opens the queues, and sets up completion notifications. The host connects the network backend to the designated TAP interface. Once the frontend has confirmed that it can send and receive the largest frame the configuration permits, it registers the device with Asterinas.

The frontend submits transmit requests to the TX queue. It uses the RX queue for both frame reception and link watches, represented by separate variants of `NetRequest`. The backend can complete requests as they become ready, so a request waiting for a frame cannot delay a link notification.

| Queue | Frontend submission | Backend action | Frontend action on completion |
| --- | --- | --- | --- |
| TX | Submit one frame from the network stack | Write the frame to TAP. If TAP is temporarily unwritable, wait and retry | Confirm that backend access has ended and reclaim transmit resources |
| RX | Post receive requests in advance, one per frame | Read one frame from TAP and complete one request | Deliver the complete frame to the stack and replenish the receive queue |
| RX | Submit a `WatchLink` request without a frame buffer | Return `LinkStatus` on the first watch or when the state changes | Update the link state and submit another watch |

### Access rights and device removal

The host framework checks which instance issued each request and which device that instance may access. If the request references a buffer, the framework also validates the memory range and access direction. For example, receiving a frame requires granting the backend write access only to the receive range for that request. The grant excludes the rest of the page containing the buffer.

On device removal, the framework stops accepting new requests. The network backend clears pending operations and ends its access to buffers in flight. The framework can release the memory references held by a request only after it has confirmed that the last access has ended. Even if the kernelet exits unexpectedly, the host framework and network backend must be able to finish cleanup without waiting for the frontend to run.

## Device model

### Ethernet interfaces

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

### Network driver operations

The frontend will implement the existing Asterinas `AnyNetworkDevice` interface. It defines the operations a network driver must provide to the stack, including sending and receiving frames and retrieving the MAC address. The directions below are from the kernelet's perspective.

| Operation | Behavior visible to the network stack |
| --- | --- |
| Receive (RX) | `receive()` returns an `RxPacket<LinkLayer>` starting at the Ethernet header. If no frame is ready, it immediately returns `NotReady`, ending this receive pass |
| Allocate a transmit buffer | `alloc_tx_buffer()` returns a `FreshTxPacket` in which the stack can build a frame |
| Transmit (TX) | `send()` sends a `TxPacket<LinkLayer>`. It may return `Busy` if transmit resources are scarce |
| Resume transmission | The network stack calls `can_send()` to check whether it can resume sending |

A successful return from `send()` means only that the driver has accepted the frame. The driver can reuse the associated memory only after the backend has finished accessing the frame data. Higher-layer protocols determine whether the peer received the data. TCP, for example, uses acknowledgment numbers to determine which bytes have arrived.

On receive, the driver hands a complete frame to the network stack. If the stack reads directly from the receive buffer, the driver must wait for the stack to release it before using it for the next frame.

## Detailed design

### Frame transmission

Suppose the web service in the kernelet is returning a web page to the host. Asterinas encapsulates part of the response in an Ethernet frame and calls `device.send()` to hand it to the frontend. The frame is still in the kernelet's memory. To write it to TAP, the host backend first needs read access to that memory.

#### Transmit buffer reuse

**The frontend follows the VirtIO-net pool allocation model so the stack can build frames directly in preregistered buffers.** In the web server example, the Asterinas stack calls `alloc_tx_buffer()` to obtain a buffer T, writes the TCP payload and prepends each protocol header in turn. By the time the frontend receives the complete frame, the data is already in T. The frontend can submit it without copying the frame.

The current Ethernet path also uses this allocator for UDP packets, ICMP errors and ARP replies. If the stack needs to resolve the destination MAC address before sending an IP packet, it resets the packet and reuses its buffer for the ARP request.

VirtIO-net calls `FreshTxPacket::alloc_from_pool()` to obtain a buffer from a `DmaPool`. When the pool runs dry, it allocates and maps another page. TypedIO also requires the frontend to register the memory with the host. These operations may sleep, so the frontend cannot perform them in softirq context. It maps and registers the pool's pages before enabling the device and allocates only from registered pages at runtime. If the pool runs dry, `alloc_tx_buffer()` returns an allocation error.

Given the segment held by a packet, the pool must expose the registered DMA stream and the segment’s offset within the page. Registration identifies the memory to the framework. Each submission grants the backend read access to that frame. The frontend sends the frame in T in three steps.

1. **Prepare.** `send()` uses the start offset and length of the frame in T to locate its range in the registered page. It calls `sync_to_device()` to make the latest writes visible to the backend. The submitted range starts at the destination MAC address and excludes unused space before and after the frame.
2. **Submit.** The frontend records the packet that owns T under the request tag before calling `try_submit()` on the TX queue. Another vCPU may retrieve the completion before that call returns. Once the queue accepts the request, `send()` returns success. If submission fails, the frontend removes the entry and releases the packet. It returns `Busy` if the queue is temporarily full.
3. **Reclaim.** Keeping the registered page alive does not prevent the pool from assigning T to another packet. The frontend retains the `DmaSegment` for T until it retrieves the final completion. It then uses the tag to find and release the packet, returning T to the pool. The pool must stay alive until the last segment returns, even after device removal.

`AnyNetworkDevice::send()` also accepts packets allocated elsewhere. If the frontend cannot grant the backend direct access to the original packet, it copies the frame into a free registered buffer, releases the original packet and follows the steps above. If no buffer is available for the copy, `send()` returns `Busy`.

#### TX completion and retries

TypedIO-net adopts the transmit completion semantics of VirtIO-net. **Once the frontend retrieves the TX completion, it can reuse the transmit buffer.** The frontend does not need to know whether TAP accepted the frame.

After writing the entire frame to TAP, the backend ends its access to T and completes the request. If the write fails with a non-retryable error, the backend discards the frame, records the drop, and completes the request in the same way.

If TAP is temporarily unwritable, the backend keeps the current request pending and retries the same frame once TAP becomes writable. T and the corresponding TX queue slot remain occupied while the backend waits.

The backend must continue processing RX requests while it waits for TAP to become writable. If cancellation takes effect or the device is removed, the backend should stop retrying and end its access to T. The framework then completes the request through the cancellation or removal path without waiting for TAP to become writable again.

### Frame reception

Like the Asterinas VirtIO-net driver, the frontend converts the `RxBuffer` holding a received frame into an `RxPacket` and hands it to the stack without copying the frame. The difference is **how the frontend delivers a frame and replenishes the queue when the pool has no free buffers**.

#### RX queue replenishment

The Asterinas VirtIO-net driver allocates a replacement buffer in `receive()` before retrieving a completed packet. Its pool can grow on demand. TypedIO mapping and registration may sleep, so the proposed frontend cannot grow its pool in softirq context. It uses only buffers registered before device startup.

Suppose the RX queue has 64 slots. The frontend reserves one for a link watch and posts all 63 buffers in the receive pool to the remaining slots. The first frame arrives in buffer R. If the frontend had to allocate a replacement before retrieving R, it could never deliver that first frame. The stack would have no packet to release and hence no buffer to return.

**The frontend therefore delivers a received frame without waiting for a replacement buffer.** Retrieving the completion frees a queue slot. The stack takes ownership of R with the packet. If another buffer is free, the frontend posts it immediately. Otherwise, when the stack releases a packet, the frontend posts the returned buffer as long as it has a receive credit.

The backend should try to read from TAP as soon as it receives a new request. Returning a single buffer can then deliver a frame already waiting in TAP, even if no further frames arrive.

#### From TAP to the network stack

Suppose the MTU is 1500 bytes and the frontend posts a 4096-byte receive buffer R for a 42-byte ARP request from the host. **The maximum frame length is 1514 bytes. The backend must discard a 2000-byte frame even though it would fit in R.**

![Receiving an ARP request in buffer R|760](typedio-net-rx.svg)

The frontend records R under the request tag before submitting the writable range. The range must accommodate the maximum frame length. If submission fails, the frontend removes the entry and reclaims R.

The backend first reads the frame into private host memory. It calls `HostBuffer::copy_to_guest()` only for complete frames between 14 and 1514 bytes inclusive. Otherwise it discards the frame and keeps the request pending. The framework checks write permission and bounds before copying. An out-of-bounds copy returns `InvalidArgs` without writing any bytes. A memory fault during the copy must fail the request even if some bytes have already been written.

The frontend uses the tag in the final completion to retrieve R. It reclaims R without delivering data if the request failed or was cancelled, or if the reported frame length falls outside the agreed limits or exceeds the submitted length. Even after cancellation, the frontend must wait for the final completion before reusing R.

Asterinas currently synchronizes only the valid data in `RxBuffer::finish_dma()`. TypedIO requires the frontend to track **the submitted length and the actual frame length** separately. Here the frontend calls `sync_from_device()` on all 4096 submitted bytes, but the packet it hands to the stack exposes only the first 42 bytes.

<div class="background">

**TAP: detecting oversized frames.** An ordinary read returns at most as many bytes as the destination can hold. If the backend reads at most 1514 bytes, it cannot distinguish a frame of exactly 1514 bytes from an oversized frame truncated to 1514 bytes. With the extra TAP headers disabled, the backend can allow one extra byte in the read. Reading 1515 bytes in this example proves that the original frame was oversized.

</div>

This approach saves the frontend a copy from R into a separate packet. On the host, `HostBuffer` still limits the range the backend can write. Letting TAP write directly into R would also require guarantees that Linux writes only within the authorized range and ends all access to R before the request completes.

#### Receive buffer ownership

The Asterinas `DmaPool` can divide a page into several independently allocated segments. A `DmaSegment` holds each allocation. Once released, the segment can be assigned to another packet. Retaining a reference to the entire page keeps the page alive, but the pool can still reuse individual segments within it.

Direct delivery requires retaining the segment allocation and associating it with a memory range registered with TypedIO. The `RxBuffer` holds the segment while the request is in flight. The `RxPacket` takes ownership on delivery. The pool must remain alive until the last segment returns, even if the device has already been removed.

**Validation pending.** At the same queue depth and memory budget, compare direct delivery with copying the frame and immediately returning R. Measure CPU cost per packet, tail latency, and the drop rate under bursty traffic. In particular, check whether returning a single buffer after the receive pool runs dry allows a waiting frame to reach the stack.

### Link state

Suppose the host administrator temporarily disables `tap0`. The frontend needs to pause transmission and resume when the administrator re-enables the interface. The frontend must learn that the link has recovered even if no frames pass through it in the meantime.

#### Link availability

The TypedIO-net link connects the kernelet's virtual Ethernet device to the host's TAP interface. **An `Up` link can carry frames in both directions.** The host and kernelet may still be able to communicate over TAP even if the host's external physical network adapter loses its connection.

<div class="background">

**Linux: administrative state and carrier.** The administrative state indicates whether the administrator has enabled the interface. Carrier indicates whether the driver reports that the underlying connection is available. Software controls carrier on TAP. A single TAP interface can have multiple queues, so the interface state alone cannot tell the backend whether its own queue is available.

</div>

While the device is attached, the backend reports `Up` when all three conditions hold. Otherwise, it reports `Down`.

- The administrator has enabled the TAP interface (`IFF_UP`).
- The TAP driver reports carrier (`netif_carrier_ok()`).
- The backend's TAP queue is attached and enabled.

The backend subscribes to state changes before reading the initial state to avoid missing changes during initialization. It rechecks all three conditions whenever the interface, carrier, or queue state changes.

#### Link change notifications

A VirtIO-net driver can reread the link state after a configuration change notification. TypedIO's `Device::config()` returns only the snapshot taken at attachment time, so **the frontend submits `WatchLink` requests to track link changes**.

Each time the frontend submits `WatchLink`, it includes the last state it observed. On the first watch, or if the state differs, the backend immediately returns the current state in `LinkStatus`. If the states match, the backend holds the request until the state changes and then completes it.

The frontend pauses transmission until it first receives `Up`. It updates `LOWER_UP` as the link changes and preserves the administrator's `UP` setting. Both flags must be set for the frontend to transmit.

Suppose the kernelet's Ethernet interface stays enabled throughout. The link is initially up, and the host administrator disables and then re-enables `tap0`.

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

#### Full queues and device removal

**The frontend reserves one RX submission credit for `WatchLink`.** After retrieving a `Down` reply, the frontend must submit another watch. If new frame requests take every available slot first, the frontend may have to wait for a frame before it can submit the watch. Without incoming traffic, it could miss the recovery indefinitely.

The frontend reads the granted depth `D` from `Queue::depth()`. If `D` is less than 2, the frontend leaves the device disabled because the queue cannot accept a frame request and a watch at the same time. Otherwise, it reserves one entry in its pending request table for the watch and uses the remaining `D - 1` entries for frame requests. All vCPUs claim free entries under the same lock before calling `try_submit()`. The frontend releases the entry if submission fails or when it retrieves the completion. If a watch submission returns `WouldBlock`, the frontend retries on `CAPACITY_AVAILABLE`.

When the next watch arrives, the backend checks whether the link is still `Down` before registering the watch. If the link recovers between those steps, the recovery handler could find no pending request, leaving the new watch waiting indefinitely. The backend therefore uses the same lock for state updates, comparisons and watch registration. After registering a watch, it rechecks cancellation and device removal under the lock. A state change, cancellation and removal may race. Only the handler that removes the request under the lock may complete it. It releases the lock before doing so. Each request therefore completes exactly once.

The frontend keeps watching while the administrator temporarily disables `tap0`. If the administrator unregisters it, the framework signals `REMOVED` to end the attachment. The backend unsubscribes from events and clears pending requests. The frontend stops watching and ignores late `Up` replies from the old attachment. A new interface with the same name requires a new attachment.

**Validation.** Set the RX queue depth to 2, submit one frame request and one watch, and stop injecting traffic. Disable `tap0`. After the frontend retrieves `Down`, try posting a second frame request and verify that it cannot consume the watch credit. Re-enable `tap0` and check that the frontend receives `Up` without any new frames. Finally, unregister the interface while a watch is pending. Verify that the request completes exactly once and the old interface stays disabled.
