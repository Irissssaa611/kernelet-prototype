# Vsock 协议

本页给出前端与 Host 后端共用的 vsock 协议类型声明，包括 `VsockConfig`、`VsockRequest` 和 `VsockReply`。这些类型由拟议的 vsock 协议模块定义。

TypedIO 框架提供通用接口。vsock 用 `Message` 声明可交换的类型，用 `Protocol` 关联配置、请求和回复类型，通过队列收发请求和完成结果，并通过字节管道端点传输应用数据。接口定义见 [Message 和 Protocol](message-and-protocol.md)、[队列](queue-api.md)和[字节管道](byte-pipes.md)。建连和传输方案见 [TypedIO-vsock 设计](../devices/vsock-zh.md)。

## 接口调用流程

下图以 A 发起 `SOCK_STREAM` 连接为例，跟踪设备发现、建连消息的提交与完成、端点交付，以及应用如何通过端点收发和半关闭。

![TypedIO-vsock 接口调用流程，从发现设备和预投 RX 到握手、双侧交付端点、管道收发及半关闭](vsock-interface-flow.svg)

## 设备配置

### `VsockProtocol`

```rust
/// 将 vsock 设备的配置、请求和回复类型绑定到 TypedIO 协议。
pub struct VsockProtocol;

impl Protocol for VsockProtocol {
    type Config = VsockConfig;
    type Request = VsockRequest;
    type Reply = VsockReply;

    const ID: ProtocolId = VSOCK_PROTOCOL_ID;
}

/// TypedIO 设备发现使用的 vsock 协议编号。
pub const VSOCK_PROTOCOL_ID: ProtocolId = ProtocolId(2);
```

前端调用 [`discover::<VsockProtocol>()`](device-discovery.md#discover) 发现有权使用的设备接入，从 [`Device::config()`](device-discovery.md#deviceconfig) 取得配置。发现时，框架比较配置、请求和回复各自的[结构摘要](message-and-protocol.md#schemadigest)。摘要包含嵌套字段的类型。

### `VsockConfig`

```rust
/// Host 为一个 vsock 设备接入提供的配置。
#[derive(Message)]
pub struct VsockConfig {
    /// 配给此 kernelet 设备接入的本地 CID。
    /// Host 在建立接入时拒绝 `0`、`1`、`2` 和 `VMADDR_CID_ANY`（`u32::MAX`）。
    pub cid: ContextId,

    /// 此设备接入可以同时持有的连接数上限。
    pub max_flows: u32,

    /// 单向管道的配置容量，单位为字节。
    /// 消息大小上限按建连时实际分配的管道容量确定。
    pub pipe_capacity: u32,

    /// 设备 TX 队列的请求深度上限。
    pub send_queue_depth: u32,

    /// 设备 RX 队列的请求深度上限。
    pub recv_queue_depth: u32,
}
```

每个设备接入有一对 TX/RX 消息队列，由该设备上的连接共享。前端分别打开两条队列并按实际授予的深度使用各队列。框架在打开时绑定队列角色，Host 根据框架记录的角色校验请求。TX 只接受 `SendControl`，RX 只接受 `ReceiveEvent`。在错误队列上提交的请求以错误结束，不进入 vsock 协议处理。通用打开流程见 [Device Discovery](device-discovery.md#deviceopen_queue)。

## 地址与连接标识

### `ContextId`

```rust
/// 用于 vsock 寻址的 32 位 CID，与应用地址的 `sockaddr_vm.svm_cid` 一致。
///
/// `VMADDR_CID_ANY`（`u32::MAX`）用于本地绑定时匹配任意 CID。
/// 设备配置及控制消息中的源、目的地址使用具体 CID。
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct ContextId(pub u32);
```

后端以 [`HostRequest::caller()`](backend-api.md#hostrequestcaller) 返回的设备接入身份为准，要求 `SendControl` 消息声明的源 CID 与该接入配置一致。随后用目的地址检查对端是否存在，以及发送方是否有权访问该 CID 和端口。

### `Port`

```rust
/// vsock 地址中的 32 位端口号，由本地 socket 层绑定或分配。
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Port(pub u32);
```

### `Address`

```rust
/// 用 CID 和端口标识一个通信端点。访问权限由后端检查。
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Address {
    /// 端点所在的通信上下文。
    pub cid: ContextId,

    /// 端点在该上下文内绑定的端口。
    pub port: Port,
}
```

### `Flow`

```rust
/// 一条控制消息或一次端点交付携带的有序地址对。
///
/// 对端回复时会交换两个地址。后端将两种顺序关联到同一条连接。
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Flow {
    /// 控制消息的发送方。对于 `Established`，这里是接收方的对端。
    pub source: Address,

    /// 控制消息或 `Established` 的接收方。
    pub destination: Address,
}
```

### `AttemptId`

```rust
/// 握手标识，用于区分同一地址对上的多次建连。
///
/// 在发起端的同一次设备接入生命周期内，同一地址对的每次建连取不同值。
/// 对端回复及该次建连的后续控制消息沿用此值。
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct AttemptId(pub u64);
```

前端和后端用地址对和 `AttemptId` 校验回复、重置及端点交付，拒绝已结束的旧尝试。设备接入代次由框架维护，用于识别失效的设备句柄。

## 队列请求与完成

### `VsockRequest`

```rust
/// 通过 `Queue<VsockProtocol>` 提交的 vsock 请求。
#[derive(Message)]
pub enum VsockRequest {
    /// 在 TX 队列提交一条控制消息。
    /// 后端校验并接纳消息后，以 `VsockReply::ControlSent` 完成该请求。
    SendControl(VsockControlMessage),

    /// 在 RX 队列预投一个接收请求。
    /// 请求占用 RX 独立额度，后端在有控制消息或端点可交付时完成它。
    ReceiveEvent,
}
```

两种请求都通过 [`Queue::try_submit(request, tag)`](queue-api.md#queuetry_submit) 提交。`tag` 是前端为本次队列请求选的 [`RequestTag`](queue-api.md#requesttag)，通过 [`Queue::try_pop_completion()`](queue-api.md#queuetry_pop_completion) 取回结果时，可从 `Completion.tag` 取到同一个值。前端先登记标签和关联的操作，再提交，因为完成结果可能比提交调用的返回更早到达。

例如，A 在 TX 使用 `RequestTag(42)` 提交 `SendControl(msg)`，其中 `msg` 是带有 `ConnectOffer` 的 `VsockControlMessage`。后端接纳后，用 `ControlSent` 完成 A 的 TX 请求，结果带回标签 `42`。后端用 `Event(Control(msg))` 完成 B 预投的 `ReceiveEvent`，B 从自己的 RX 取出 `msg`，根据目的地址检查本地监听者。建连成功后，A 从自己的 RX 取出 `Established`，用完成结果的标签找到这次 `ReceiveEvent`，用事件里的 `AttemptId` 核对管道端点属于哪次建连。

前端取走一个成功的 RX 结果后，在设备可用期间补投一个接收请求。后端在对端暂无接收请求时可以在额度内暂存待投递消息，处理该请求的 worker 可以继续处理其他请求。

### `VsockReply`

```rust
/// vsock 队列请求成功完成时返回的值。
#[derive(Message)]
pub enum VsockReply {
    /// 完成一个 TX 上的 `SendControl`。表示后端已接纳该消息。
    /// 建连结果由 RX 上的后续事件报告。
    ControlSent,

    /// 完成一个 RX 上的 `ReceiveEvent`，交付一个事件。
    Event(VsockEvent),
}
```

TX 和 RX 都使用 `Queue<VsockProtocol>`，所以两条队列的成功结果都使用 `Protocol::Reply` 指定的 `VsockReply`。TX 提交 `SendControl(msg)`，后端用 `ControlSent` 确认已接纳消息。RX 预投 `ReceiveEvent`，后端用 `Event(event)` 交付具体的 `VsockEvent`，例如 `Control(msg)` 或 `Established { … }`。

接口调用失败分三个阶段处理。`try_submit()` 拒绝请求时，前端按 [`SubmitError`](queue-api.md#submiterrorr) 处理并撤销本次提交的临时记录。请求已提交但处理失败时，前端从对应 `Completion.result` 取得错误。`ConnectOffer` 已获 `ControlSent` 后若握手失败，通过 RX 上的 `Reset` 通知仍在等待或持有预留资源的一端。取消队列请求的语义见 [`Queue::cancel()`](queue-api.md#queuecancel)，握手的取消由后端的连接尝试状态记录。

## 控制消息

### `VsockControlMessage`

```rust
/// 经设备消息队列传输的控制消息。前端用 `SendControl` 提交。
/// 后端投递给对端的控制消息由对端通过 `VsockEvent::Control` 接收。
/// 后端也可以为需要结束握手或清理连接的一端生成 `Reset`。
#[derive(Clone, Copy, Message)]
pub struct VsockControlMessage {
    /// 本条消息的源地址和目的地址。
    pub flow: Flow,

    /// 对应的连接尝试。回复沿用请求中的值。
    pub attempt: AttemptId,

    /// 请求建连、同意建连或终止操作。
    pub kind: VsockControlKind,
}
```

### `VsockControlKind`

```rust
/// 经设备消息队列传递的控制操作。
#[derive(Clone, Copy, Message)]
pub enum VsockControlKind {
    /// 请求目标地址上类型匹配的监听 socket 建立连接。
    ConnectOffer {
        /// 发起 socket 的类型。后端记录该值供后续建连检查。
        socket_type: VsockSocketType,
    },

    /// 监听端同意本次建连，并已保留一个待接收连接名额。
    /// 消息中的地址方向与 `ConnectOffer` 相反。
    ConnectAccept,

    /// 拒绝或中止对应的握手，或异常终止已建立的连接。
    Reset,
}
```

### `VsockSocketType`

```rust
/// 发起端在建连时选择的 socket 类型。
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub enum VsockSocketType {
    /// 对应 `SOCK_STREAM`，按有序字节流收发。
    Stream,

    /// 对应 `SOCK_SEQPACKET`，按有序消息收发并保留消息边界。
    SeqPacket,
}
```

监听端只在本地监听 socket 类型匹配且有可用名额时回复 `ConnectAccept`。后端在创建管道前确认该尝试仍有效，并以握手记录中的类型确定 `VsockDataMode`。

## 数据端点交付

### `VsockEvent`

```rust
/// 后端通过前端已提交的 RX 请求交付的事件。
#[derive(Message)]
pub enum VsockEvent {
    /// 向本地 socket 投递转来的建连请求或终止消息。
    Control(VsockControlMessage),

    /// 为本端交付已建立连接的读写端点。
    /// 任一端可观察到建连成功前，发给两端的交付都必须已提交。
    Established {
        /// `source` 是对端地址，`destination` 是本端地址。
        flow: Flow,

        /// 建立此连接的尝试标识。
        attempt: AttemptId,

        /// 与握手确认的 socket 类型对应的数据收发规则。
        data_mode: VsockDataMode,

        /// 本端写入、对端读取的管道写端。
        tx: Producer,

        /// 对端写入、本端读取的管道读端。
        rx: Consumer,
    },
}
```

`Established` 通过 [TypedIO 的资源转移机制](../protocol/transfer.md#what-crosses-the-boundary) 转移 `tx` 和 `rx` 的持有权。框架只交付没有未完成预留的端点。接收前端核对地址、连接尝试和 `data_mode`，再把端点安装到本地 socket。发起端随后完成 `connect()`，监听端随后将新连接放入等待 `accept()` 的队列。过期的交付由接收前端释放两个端点。

### `VsockDataMode`

```rust
/// 连接在两条单向管道上使用的数据组织方式。
#[derive(Clone, Copy, Message)]
pub enum VsockDataMode {
    /// 按字节传输，读写操作可以只传输部分字节。
    Stream,

    /// 按完整消息传输。消息长度、标志和正文存入本方向的同一条管道。
    ///
    /// 两个上限均为正值，并且上限加记录头须能放进相应方向的管道。
    SeqPacket {
        /// 本端单次可发送的最大正文长度，单位为字节。
        tx_max_payload: u32,

        /// 本端单次可接收的最大正文长度，单位为字节。
        rx_max_payload: u32,
    },
}
```

同一个方向的上限在发送端的 `tx_max_payload` 和接收端的 `rx_max_payload` 中相同。`SOCK_SEQPACKET` 写端在整条消息写完后一次提交，环尾前后的两段空间属于同一次提交。写入失败或提交前取消时，放弃整条记录。消息超过正文上限时返回 `EMSGSIZE`，当前空间暂时不足时，阻塞发送等待足够空间，非阻塞发送返回 `EAGAIN`。零长度发送返回 0，管道中没有新增记录。

读端校验正文长度为正值、未超过该方向的上限，并且整条记录已提交。普通接收一次消费一条消息，目标缓冲区过小时仅复制可容纳的前缀，丢弃该条剩余正文并通过 `recvmsg()` 报告 `MSG_TRUNC`。调用方传入 `MSG_TRUNC` 时返回正文原长。`MSG_PEEK` 保留当前读取位置，长度为零的接收也不消费数据。发送方指定的 `MSG_EOR` 随消息交付给接收方。无效记录按协议错误重置连接。

## 框架交互

Host 后端通过 [`HostRequest::<VsockProtocol>::try_finish_pair()`](backend-api.md#hostrequesttry_finish_pair) 一起发布两侧的 `Established`。它接收两组 `(待完成的 RX 请求, 对应的回复)`。后端先确认两个请求分别来自本次握手的两端，内容都是 `ReceiveEvent`，并将发布与本次握手的取消串行处理。

下面的 `a_rx` 和 `b_rx` 都是 `HostRequest<VsockProtocol>`。`reply_for_a` 和 `reply_for_b` 都是 `host::VsockReply::Event(Established { … })`，各自携带相同的 `AttemptId` 及该侧的管道端点。交付给 A 的 `flow` 方向是 B → A，交付给 B 的方向是 A → B。

```rust
let result = HostRequest::<VsockProtocol>::try_finish_pair(
    (a_rx, reply_for_a),
    (b_rx, reply_for_b),
);
```

`Ok(())` 表示两侧回复及端点交付已经提交，后端保留两个 `PipeControl` 管理连接。`Err(error)` 退回两个请求和两份回复，两端都收不到 `Established`。后端按返回原因完成因移除或取消而失效的请求，将仍有效的 `ReceiveEvent` 放回待接收列表，并释放未交付的端点和控制句柄。仍在等待且设备有效的一端可以通过待接收的 `ReceiveEvent` 收到 `Reset`，据此结束建连或释放 backlog 名额。

| 阶段或事件                 | 接口约束                                                                                                                                                   |
| --------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| 监听端回复 `ConnectAccept` | 后端再次核对活动握手，向框架申请两条单向管道。每侧取得本端 `Producer` 和 `Consumer`，后端为两条管道分别保留 `PipeControl`。                                                                       |
| 准备并提交 `Established`   | 取得两侧各一个已提交的 RX 接收请求。发布与握手取消、接收请求取消和设备移除有明确的生效顺序。提交时须同时验证两侧设备代次及接收请求仍有效。写入两条完成结果之后，任一结果才可被取出。两侧可先后安装端点。                                                 |
| 双侧提交前建连失败、取消或设备被移除    | 撤销双侧准备的交付并归还临时资源。仍有效的接收请求退回待接收列表，其余按通用规则完成。发起端结束等待，监听端释放已预留名额。迟到的同意或端点交付不可恢复旧连接。                                                                       |
| 双侧提交后取消或设备被移除         | 后端按已建立连接处理，重置两条管道。前端取出结果时须核对本地尝试是否仍有效，释放过期交付。                                                                                                          |
| 本地设备接入被移除             | 框架设置持久的 `QueueEvents::REMOVED` 并通过绑定的 VIRQ 通知。前端通过 `Queue::take_events()` 读取该标志，停止新请求，结束该接入上的 socket 等待，取走剩余完成结果并释放过期端点，随后解绑中断。该标志独立于消息队列容量。重新接入使用新代次。 |
| 正常半关闭                 | 使用相应管道的方向状态和通知。写端关闭前已提交的字节或完整消息可继续读出，排空后接收方才观察到 EOF。反向管道可以继续传输。                                                                                        |
| 已建立连接发生异常重置           | 后端重置两条管道，停止新的读写并丢弃未消费数据。已取得端点的前端须能从管道终止事件识别重置并结束等待，即使消息队列和数据缓冲区已满。框架在已有访问结束、访问权撤销后回收存储。                                                                |

队列的通用完成规则见 [Queue API](queue-api.md)，设备移除通知见 [队列事件](../request-pipeline/irq-and-draining.md#event-flags-and-draining)，管道关闭和重置的通用契约见 [`PipeControl`](byte-pipes.md#pipecontrol)。

**待补充的接口。** 通用队列规格需要定义如何传入和验证队列角色。管道规格需要定义跨环尾预留与提交、按所需空间登记通知及区分重置和方向关闭的事件。vsock 规格还需补齐记录头编码、`AttemptId` 在双方同时发起及设备接入替换时的分配和校验规则，以及重置事件对应的 socket 错误。
