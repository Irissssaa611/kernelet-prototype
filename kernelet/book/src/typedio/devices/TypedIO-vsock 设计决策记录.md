# TypedIO-vsock 设计决策记录

本文记录 TypedIO-vsock 的关键设计决策及其依据。对于尚未确定的问题，通过分析现有实现、比较候选方案以及必要的实验进行论证。

## 1. Vsock 设备数量

### 1.1 VirtIO-vsock 的设备数量限制

Linux 的 VirtIO-vsock 前端驱动目前采用单设备管理方式，每个 Guest 只能使用一个 VirtIO-vsock 设备。该设备可以同时承载多个 socket 连接，因此单设备限制并不意味着 Guest 只能与一个服务进行通信。

然而，单设备限制也意味着 Guest 无法通过不同的 vsock 设备连接不同的后端，或利用设备之间的资源隔离满足不同通信场景的需求。

2024 年提出的 VirtIO-vsock 多设备支持 RFC 也讨论了这一问题。

### 1.2 多设备支持对通信模型的影响

假设 Host 上存在两个 vsock 设备实例，分别对应不同的 CID。

考虑以下两种部署方式：

- 两个 Kernelet 分别使用一个 vsock 设备。
    
- 一个 Kernelet 同时使用两个 vsock 设备。
    

对于能够根据目的 CID 选择设备实例的 Host 后端而言，两种部署方式并不存在本质区别。需要额外处理的是 Kernelet 前端如何选择用于建立连接的设备。

因此，没有必要仅因为现有 Linux VirtIO-vsock 前端存在单设备限制，就在 TypedIO-vsock 的协议设计中引入相同限制。

### 1.3 决策

**TypedIO-vsock 不主动引入每个 Kernelet 最多拥有一个 vsock 设备的限制。实际可使用的设备数量由前端、后端及部署环境的支持能力决定。**

该决策不要求初期实现必须支持多设备，也不预先确定多设备场景下的 CID 分配和设备选择接口。

## 2. 传输队列设计

### 2.1 VirtIO-vsock 的队列组织方式

VirtIO-vsock 为每个设备定义三个 Virtqueue：

|队列|方向|用途|
|---|---|---|
|TX|Guest → Host|发送连接控制消息及应用数据|
|RX|Host → Guest|接收连接控制消息及应用数据|
|Event|Host → Guest|接收 transport 级事件|

同一个设备上的所有 socket 连接共享 TX/RX 队列。连接建立、数据传输、流量控制和连接关闭均通过这两个队列完成。

由于不同连接的数据共用同一传输路径，VirtIO-vsock 需要在协议包中携带源 CID、目的 CID、源端口和目的端口等信息，以便接收方识别数据所属的连接。

此外，设备级 Virtqueue 的剩余容量不能直接反映某条连接的接收能力。因此，VirtIO-vsock 通过 `buf_alloc` 和 `fwd_cnt` 等字段维护连接级流量控制状态。

值得注意的是，VirtIO-vsock 并非没有连接级队列。

在 Linux 的 VirtIO-vsock 实现中，接收方从设备级 RX Virtqueue 获取数据包，根据包头查找对应的 socket，并通过 `virtio_transport_recv_enqueue()` 将数据加入该连接的接收队列 `rx_queue`。应用程序随后从连接级接收队列读取数据。

因此，VirtIO-vsock 实际上包含两层数据队列：

- 设备级传输队列，负责 Guest 与 Host 之间的数据交换。
    
- 连接级接收队列，负责保存对应 socket 尚未消费的数据。
    

设备级传输队列使多个连接能够复用有限的虚拟设备队列资源，避免为每条连接分别配置 Virtqueue。但与此同时，也引入了数据封装、连接查找、数据分发和连接级流量控制等处理过程。

### 2.2 数据缓冲区的归属

Kernelet 运行于 Linux 内核地址空间中。与传统虚拟机相比，Kernelet 与 Host 之间具备建立受控共享内存访问关系的条件。

在可信框架能够保证缓冲区访问权限、并发安全和生命周期的前提下，可以考虑直接使用共享缓冲区进行数据传输。

共享缓冲区存在两种组织方式：

1. 为每个 vsock 设备提供共享数据缓冲区，设备上的所有连接共用该缓冲区。
    
2. 为每条 socket 连接提供独立的逻辑共享缓冲区，通信双方直接访问对应连接的缓冲区。
    

#### 设备级共享缓冲区

假设同一个 vsock 设备上存在连接 A 和连接 B。

如果两条连接共用一个数据缓冲区，则接收方必须能够区分缓冲区中哪些数据属于连接 A，哪些数据属于连接 B。

因此，即使不再使用 VirtIO-vsock 的协议包头，也仍然需要通过连接编号、描述符或其他元数据标识数据所属的连接。

接收方获取数据后，需要将其分发给对应的 socket，或建立额外的索引，使各个 socket 能够独立访问自己的数据。

此外，设备级缓冲区的剩余空间无法直接表示某条连接的接收能力。若连接 A 的接收方长时间不读取数据，则需要额外的资源管理机制，限制连接 A 对共享缓冲资源的占用，避免影响连接 B。

设备级共享缓冲区的优势在于多个连接可以复用同一组传输资源，有利于提高内存利用率，并降低大量空闲连接的资源管理成本。

#### 连接级共享缓冲区

如果为连接 A 和连接 B 分别提供独立的逻辑共享缓冲区，则缓冲区与连接之间的对应关系在连接建立时确定。

此后，发送方可以直接向对应连接的缓冲区写入数据，接收方也可以直接从该缓冲区读取数据，而不必对每批数据重新进行连接识别和分发。

在共享缓冲区能够直接承担 socket 接收缓存职责的情况下，还可以合并 VirtIO-vsock 中的设备级传输队列和连接级接收队列，减少中间的数据处理环节。

连接级缓冲区还具有以下特点：

- 缓冲区的可用容量可以直接反映该缓冲区的接收能力，无须通过设备级队列容量推断连接级容量。
    
- 单条连接占用的缓冲资源可以独立限制，减少不同连接之间的缓冲资源干扰。
    
- 不同连接可以独立进行数据生产与消费，减少对同一设备级队列同步机制的竞争。
    

其主要代价是需要为每条连接管理独立的缓冲区、同步状态和生命周期。

如果为每条连接预分配固定大小的缓冲区，大量空闲连接可能造成较高的内存开销。例如，每个方向分配 64 KiB 缓冲区时，1000 条连接仅数据缓冲区就需要约 125 MiB 内存。

因此，连接级缓冲区应当是逻辑上的独立资源，而不必要求物理内存完全独占。底层仍然可以通过共享内存池、按需分配等方式复用内存资源。

#### 决策

**TypedIO-vsock 优先采用连接级共享数据缓冲区，而不是设备级共享数据缓冲区。**

该决策的主要目的是利用 Kernelet 与 Host 的共享地址空间特性，使连接级缓冲区能够同时承担数据传输和接收缓存的职责，减少设备级数据中转、连接识别和数据分发等操作。

该方案的实际收益取决于共享缓冲区与 socket 层的集成方式。如果 Host 后端仍然需要将数据转移至另一组 socket 接收缓冲区，则不能完全消除中间数据处理过程。

### 2.3 数据缓冲区的组织方式

在确定连接级数据缓冲区之后，需要进一步确定缓冲区内部的数据组织方式。

Vsock 可以提供 `SOCK_STREAM` 和 `SOCK_SEQPACKET` 两种通信语义。

`SOCK_STREAM` 提供可靠、有序的字节流，不保留应用程序每次发送操作的消息边界。`SOCK_SEQPACKET` 则在保证可靠性和顺序的同时保留消息边界。

例如，发送方连续执行：

```
send(fd, "Hello", 5, 0);
send(fd, "World", 5, 0);
```

对于 `SOCK_STREAM`，接收方可以一次读取 `HelloWorld`，也可以分多次读取。底层不需要记录这十个字节分别来自哪次发送操作。

对于 `SOCK_SEQPACKET`，接收方需要能够区分 `Hello` 和 `World` 两条消息，因此底层必须维护消息边界。

VirtIO-vsock 使用协议包传输数据，即使上层采用 `SOCK_STREAM`，底层仍然需要将字节流组织为带有包头的数据包。这是因为多个连接共用设备级传输队列，数据包需要携带连接标识及长度等信息。

TypedIO-vsock 采用连接级共享缓冲区后，不再需要通过数据包区分不同连接。因此，对于 `SOCK_STREAM`，可以直接将缓冲区组织为连续字节流。

一种可行的实现方式是字节环形队列。发送方维护数据生产位置，接收方维护数据消费位置，双方通过缓冲区状态确定可写入和可读取的数据量。

这里的字节管道并不是区别于 Queue 的另一种底层传输机制，而是对连续字节流读写语义的抽象。其底层可以使用环形队列，也可以采用其他能够提供相同语义的数据结构。

#### 决策

**对于** `**SOCK_STREAM**`**，连接级共享数据缓冲区应提供字节流读写语义，不要求保留每次发送操作的消息边界，也不要求为每批数据构造独立的协议包。**

具体采用连续内存环形队列还是描述符式缓冲区，需要结合内存管理方式及性能实验进一步确定。

如果后续需要支持 `SOCK_SEQPACKET`，则需要在数据缓冲区中额外维护消息边界。该决策不预先排除 `SOCK_SEQPACKET` 的支持。

### 2.4 连接建立与数据传输

VirtIO-vsock 的设备级 TX/RX 队列在设备初始化时创建，其生命周期独立于 socket 连接。

因此，在连接建立之前，通信双方已经拥有可用的传输路径，可以通过 TX/RX 队列交换连接请求及响应。连接建立之后，仍然可以使用同一对队列传输数据。

TypedIO-vsock 采用连接级共享数据缓冲区后，情况有所不同。

连接级缓冲区不仅用于存放数据，还需要建立缓冲区与通信双方 socket 之间的对应关系。通信双方必须完成连接协商、资源分配和访问权限确认，才能安全地使用该缓冲区。

即使发送方在连接建立之前提前分配数据缓冲区，也仍然需要通过某种机制使接收方发现该缓冲区，并建立相应的访问关系。

因此，连接级数据缓冲区的提前分配并不能消除建连阶段的资源协商需求。

一种可行的方式是为每个 vsock 设备提供预先存在的消息队列。通信双方通过该队列交换连接请求及响应，并在建连过程中完成连接级缓冲区的分配和绑定。

这样可以在确认目标端口、访问权限和资源额度之后，再决定是否分配连接级数据资源，避免为被拒绝的连接请求提前分配完整的数据缓冲区。

#### 决策

**TypedIO-vsock 采用设备级消息通道完成连接协商及连接资源绑定；连接建立后，应用数据通过连接级共享缓冲区传输。**

需要注意，建连必须具有独立于已建立连接的通信路径，但这并不意味着该路径在技术上必须采用独立的消息队列。如果 TypedIO 框架能够提供等价的资源协商接口，也可以利用该接口完成连接建立。

当前优先采用设备级消息队列作为这一通信路径。

### 2.5 连接状态与数据传输的顺序关系

连接建立与数据传输可以通过不同路径完成，但并非所有连接控制信息都适合通过设备级消息队列传输。

考虑以下场景：

```
send(fd, "Hello", 5, 0);
shutdown(fd, SHUT_WR);
```

发送方在发送数据后关闭写端。接收方应当能够读取已经发送的数据，并在数据全部消费之后观察到 EOF。

VirtIO-vsock 通过同一发送路径传输 `RW` 和 `SHUTDOWN` 协议包，并在接收端维护 socket 的关闭状态及接收队列，共同保证连接关闭语义。

如果 TypedIO-vsock 通过连接级缓冲区传输数据，却通过设备级消息队列传输关闭通知，则两种信息可能具有不同的处理进度。

例如，接收方可能先处理关闭通知，而此时连接缓冲区中仍存在尚未消费的数据。如果接收方直接返回 EOF，就会破坏字节流语义。

一种解决方式是为关闭消息记录最终的数据生产位置，接收方在消费完对应位置之前的数据后，再处理关闭语义。

另一种方式是直接利用连接级共享状态表达写端关闭。

对于后一种方式，发送方在发布最后一批数据之后，再发布写端关闭状态。接收方在观察到写端关闭状态后，仍然需要检查缓冲区中是否存在未消费的数据，只有在数据全部读取之后才返回 EOF。

这种方式不需要将正常半关闭封装为独立的协议包，但需要保证数据与状态之间的内存同步顺序，并在状态变化时通知可能处于等待状态的接收方。

异常连接重置与正常半关闭具有不同语义。异常重置不应依赖数据缓冲区存在可用写入空间，因此应当能够通过独立于数据容量的状态更新或通知机制完成。

#### 决策

**不统一要求所有连接控制信息通过设备级消息队列传输。对于与连接数据存在直接顺序依赖的状态，优先考虑使用连接级共享状态表达。**

正常半关闭优先通过连接级状态实现，并保证已发布的数据在 EOF 之前被正确消费。

异常重置应具备独立于数据缓冲区剩余容量的处理路径。具体的状态结构、同步方式及通知机制将在连接生命周期设计中进一步确定。

### 2.6 设备级事件

VirtIO-vsock 除 TX/RX 队列之外，还定义了独立的 Event Queue。目前该队列用于传输 `VIRTIO_VSOCK_EVENT_TRANSPORT_RESET` 事件。

该事件在支持虚拟机热迁移的早期 VirtIO-vsock RFC 中引入，其作用范围是整个 transport，而非某一条 socket 连接。

Linux 的 VirtIO-vsock 前端分别为 RX Queue 和 Event Queue 提供接收缓冲区，并使用独立的队列锁和处理任务。

因此，普通 RX Queue 的缓冲资源耗尽，不会直接消耗 Event Queue 的接收缓冲资源。

这一设计可能是为了避免 transport 级重置事件受到普通数据传输的缓冲资源限制。不过，现有历史资料尚未明确说明选择独立 Event Queue 的具体原因，因此这一解释仍然属于基于实现机制的推断。

TypedIO-vsock 采用连接级数据缓冲区后，设备级消息队列本身已经与普通应用数据的缓冲资源分离。因此，设备级事件不再必然需要额外的独立队列。

但如果设备级消息队列被大量连接请求占满，设备重置事件仍然可能受到影响。

#### 决策

**首版通过通用队列事件 `QueueEvents::REMOVED` 通知设备移除。** 框架把移除状态保存在队列事件标志中，因此在设备的 TX/RX 消息队列已满时，前端仍能收到通知。这个机制已覆盖首版的设备失效场景，无需专门的 Event Queue。应用通过新接入重新建立监听和连接。

VirtIO 借助独立的队列使设备级通知可以独立投递。TypedIO 复用同样的通知独立性，并使用框架已有的状态事件来实现。设备保持可用和已有监听继续工作的传输层重置，留到支持对应场景时确定。

### 2.7 总体队列架构

根据上述分析，TypedIO-vsock 采用以下逻辑资源组织方式：

|资源|归属|职责|
|---|---|---|
|消息 TX/RX 队列|设备级|连接协商、资源绑定等操作|
|数据 TX/RX 缓冲区|连接级|双向应用数据传输|
|缓冲区状态|连接级|数据生产、消费及流量控制|
|连接状态|连接级|半关闭、连接失效等状态管理|
|设备状态|设备级|设备有效性及重置管理|
![](data:image/svg+xml;charset=utf-8,%3Csvg%20font-family%3D%22-apple-system%2C%20%26quot%3Bsystem-ui%26quot%3B%2C%20%26quot%3BSegoe%20UI%26quot%3B%2C%20sans-serif%22%20font-weight%3D%22430%22%20data-d-component%3D%22svg%22%20fill%3D%22currentColor%22%20style%3D%22color%3Argb\(26%2C%2028%2C%2031\)%22%20viewBox%3D%220%200%20340%20355%22%20width%3D%22100%25%22%20xmlns%3D%22http%3A%2F%2Fwww.w3.org%2F2000%2Fsvg%22%3E%3Crect%20x%3D%225%22%20y%3D%225%22%20width%3D%22330%22%20height%3D%22345%22%20rx%3D%227%22%20stroke%3D%22%2394a3b8%22%20fill%3D%22none%22%2F%3E%3Ctext%20x%3D%22170%22%20y%3D%2224%22%20font-size%3D%2212%22%20font-weight%3D%22bold%22%20text-anchor%3D%22middle%22%20fill%3D%22currentColor%22%3ETypedIO-vsock%20Device%3C%2Ftext%3E%3Crect%20x%3D%2215%22%20y%3D%2236%22%20width%3D%22310%22%20height%3D%2234%22%20rx%3D%224%22%20stroke%3D%22%2394a3b8%22%20fill%3D%22%2364748b%22%20fill-opacity%3D%22.06%22%2F%3E%3Ctext%20x%3D%22170%22%20y%3D%2257%22%20font-size%3D%2212%22%20text-anchor%3D%22middle%22%20fill%3D%22currentColor%22%3EKernelet%20Frontend%3C%2Ftext%3E%3Crect%20x%3D%2215%22%20y%3D%2289%22%20width%3D%2296%22%20height%3D%22196%22%20rx%3D%225%22%20stroke%3D%22%23d97706%22%20fill%3D%22%23d97706%22%20fill-opacity%3D%22.04%22%2F%3E%3Ctext%20x%3D%2263%22%20y%3D%22108%22%20font-size%3D%2211%22%20font-weight%3D%22bold%22%20text-anchor%3D%22middle%22%20fill%3D%22%23d97706%22%3EDevice-level%3C%2Ftext%3E%3Crect%20x%3D%2223%22%20y%3D%22122%22%20width%3D%2280%22%20height%3D%2237%22%20rx%3D%224%22%20stroke%3D%22%23d97706%22%20fill%3D%22%23d97706%22%20fill-opacity%3D%22.08%22%2F%3E%3Ctext%20x%3D%2263%22%20y%3D%22144%22%20font-size%3D%2210%22%20text-anchor%3D%22middle%22%20fill%3D%22currentColor%22%3EMessage%20TX%3C%2Ftext%3E%3Crect%20x%3D%2223%22%20y%3D%22173%22%20width%3D%2280%22%20height%3D%2237%22%20rx%3D%224%22%20stroke%3D%22%23d97706%22%20fill%3D%22%23d97706%22%20fill-opacity%3D%22.08%22%2F%3E%3Ctext%20x%3D%2263%22%20y%3D%22195%22%20font-size%3D%2210%22%20text-anchor%3D%22middle%22%20fill%3D%22currentColor%22%3EMessage%20RX%3C%2Ftext%3E%3Crect%20x%3D%2223%22%20y%3D%22224%22%20width%3D%2280%22%20height%3D%2237%22%20rx%3D%224%22%20stroke%3D%22%23d97706%22%20fill%3D%22%23d97706%22%20fill-opacity%3D%22.08%22%2F%3E%3Ctext%20x%3D%2263%22%20y%3D%22246%22%20font-size%3D%2210%22%20text-anchor%3D%22middle%22%20fill%3D%22currentColor%22%3EDevice%20State%3C%2Ftext%3E%3Crect%20x%3D%22119%22%20y%3D%2289%22%20width%3D%22101%22%20height%3D%22196%22%20rx%3D%225%22%20stroke%3D%22%2316a34a%22%20fill%3D%22%2316a34a%22%20fill-opacity%3D%22.04%22%2F%3E%3Ctext%20x%3D%22169.5%22%20y%3D%22108%22%20font-size%3D%2211%22%20font-weight%3D%22bold%22%20text-anchor%3D%22middle%22%20fill%3D%22%2316a34a%22%3EConnection%20A%3C%2Ftext%3E%3Crect%20x%3D%22127%22%20y%3D%22122%22%20width%3D%2285%22%20height%3D%2237%22%20rx%3D%224%22%20stroke%3D%22%2316a34a%22%20fill%3D%22%2316a34a%22%20fill-opacity%3D%22.08%22%2F%3E%3Ctext%20x%3D%22169.5%22%20y%3D%22144%22%20font-size%3D%2210%22%20text-anchor%3D%22middle%22%20fill%3D%22currentColor%22%3ETX%20Buffer%3C%2Ftext%3E%3Crect%20x%3D%22127%22%20y%3D%22173%22%20width%3D%2285%22%20height%3D%2237%22%20rx%3D%224%22%20stroke%3D%22%2316a34a%22%20fill%3D%22%2316a34a%22%20fill-opacity%3D%22.08%22%2F%3E%3Ctext%20x%3D%22169.5%22%20y%3D%22195%22%20font-size%3D%2210%22%20text-anchor%3D%22middle%22%20fill%3D%22currentColor%22%3ERX%20Buffer%3C%2Ftext%3E%3Crect%20x%3D%22127%22%20y%3D%22224%22%20width%3D%2285%22%20height%3D%2237%22%20rx%3D%224%22%20stroke%3D%22%2316a34a%22%20fill%3D%22%2316a34a%22%20fill-opacity%3D%22.08%22%2F%3E%3Ctext%20x%3D%22169.5%22%20y%3D%22246%22%20font-size%3D%2210%22%20text-anchor%3D%22middle%22%20fill%3D%22currentColor%22%3EConn.%20State%3C%2Ftext%3E%3Crect%20x%3D%22224%22%20y%3D%2289%22%20width%3D%22101%22%20height%3D%22196%22%20rx%3D%225%22%20stroke%3D%22%2316a34a%22%20fill%3D%22%2316a34a%22%20fill-opacity%3D%22.04%22%2F%3E%3Ctext%20x%3D%22274.5%22%20y%3D%22108%22%20font-size%3D%2211%22%20font-weight%3D%22bold%22%20text-anchor%3D%22middle%22%20fill%3D%22%2316a34a%22%3EConnection%20B%3C%2Ftext%3E%3Crect%20x%3D%22232%22%20y%3D%22122%22%20width%3D%2285%22%20height%3D%2237%22%20rx%3D%224%22%20stroke%3D%22%2316a34a%22%20fill%3D%22%2316a34a%22%20fill-opacity%3D%22.08%22%2F%3E%3Ctext%20x%3D%22274.5%22%20y%3D%22144%22%20font-size%3D%2210%22%20text-anchor%3D%22middle%22%20fill%3D%22currentColor%22%3ETX%20Buffer%3C%2Ftext%3E%3Crect%20x%3D%22232%22%20y%3D%22173%22%20width%3D%2285%22%20height%3D%2237%22%20rx%3D%224%22%20stroke%3D%22%2316a34a%22%20fill%3D%22%2316a34a%22%20fill-opacity%3D%22.08%22%2F%3E%3Ctext%20x%3D%22274.5%22%20y%3D%22195%22%20font-size%3D%2210%22%20text-anchor%3D%22middle%22%20fill%3D%22currentColor%22%3ERX%20Buffer%3C%2Ftext%3E%3Crect%20x%3D%22232%22%20y%3D%22224%22%20width%3D%2285%22%20height%3D%2237%22%20rx%3D%224%22%20stroke%3D%22%2316a34a%22%20fill%3D%22%2316a34a%22%20fill-opacity%3D%22.08%22%2F%3E%3Ctext%20x%3D%22274.5%22%20y%3D%22246%22%20font-size%3D%2210%22%20text-anchor%3D%22middle%22%20fill%3D%22currentColor%22%3EConn.%20State%3C%2Ftext%3E%3Cpath%20d%3D%22M63%2070%20V89%20M63%20285%20V305%22%20stroke%3D%22%2394a3b8%22%2F%3E%3Cpath%20d%3D%22M169%2070%20V89%20M169%20285%20V305%22%20stroke%3D%22%2394a3b8%22%2F%3E%3Cpath%20d%3D%22M274%2070%20V89%20M274%20285%20V305%22%20stroke%3D%22%2394a3b8%22%2F%3E%3Crect%20x%3D%2215%22%20y%3D%22305%22%20width%3D%22310%22%20height%3D%2234%22%20rx%3D%224%22%20stroke%3D%22%2394a3b8%22%20fill%3D%22%2364748b%22%20fill-opacity%3D%22.06%22%2F%3E%3Ctext%20x%3D%22170%22%20y%3D%22326%22%20font-size%3D%2212%22%20text-anchor%3D%22middle%22%20fill%3D%22currentColor%22%3ELinux%20Host%20Backend%3C%2Ftext%3E%3C%2Fsvg%3E)
该架构并不是简单地将 VirtIO-vsock 的控制消息和数据包拆分至不同队列，而是根据 Kernelet 的架构特性，重新组织数据传输所需的资源。

设备级消息通道负责建立连接资源的访问关系；连接级共享缓冲区负责数据传输；连接级状态用于表达与数据生产、消费及连接生命周期直接相关的信息。

### 2.8 待验证的问题

上述决策主要依据现有协议、Linux 实现及 Kernelet 的架构特性作出。以下问题仍需通过接口分析和实验验证：

|验证内容|验证目标|
|---|---|
|TypedIO 共享缓冲区接口|确认动态资源分配、访问授权及生命周期管理的可行性|
|Linux AF_VSOCK 接入|确认连接级共享缓冲区能否直接承担 socket 接收缓存职责|
|不同队列组织方式的性能对比|验证连接级缓冲区能否降低数据处理及同步开销|
|多连接并发通信|验证连接间的缓冲资源隔离效果|
|大量空闲连接|评估连接级资源管理的内存开销|
|数据写入后立即半关闭|验证数据发布、状态更新及 EOF 顺序的正确性|
|缓冲区耗尽时的重置操作|验证连接及设备失效处理是否依赖普通数据资源|

性能实验应尽量统一缓冲区总容量、通知策略及线程配置，以区分队列组织方式与其他实现因素带来的性能差异。

## 3. 状态管理

### 3.1 VirtIO-vsock 的状态管理机制

VirtIO-vsock 涉及设备生命周期、Socket 连接生命周期、数据流量控制及资源管理等不同层次的信息。

在 Linux 实现中，Socket 连接状态由 `sk_state` 表示，错误信息由 `sk_err` 记录，通信双方的读写关闭状态分别通过 `sk_shutdown` 和 `peer_shutdown` 管理。

连接状态与错误信息分离，是因为不同的连接终止原因可能对应相同的连接状态，而错误信息的读取和清除不应改变连接状态。类似地，半关闭只影响特定方向的数据传输，不意味着整个连接已经终止。

此外，VirtIO-vsock 通过连接级接收队列保存尚未被应用消费的数据，并通过 `buf_alloc`、`fwd_cnt` 和 `tx_cnt` 等信息实现流量控制。这些信息描述的是数据缓冲区的容量和使用情况，而非连接所处的生命周期阶段。

因此，TypedIO-vsock 不应将上述信息统一纳入一个状态机，而应根据其作用范围和变化条件分别管理。

### 3.2 设备生命周期状态机

设备生命周期状态机描述一个 vsock 设备从初始化到停止服务的过程。

|状态|含义|
|---|---|
|Initializing|设备正在初始化，尚不能提供通信服务|
|Ready|设备能够处理连接请求和已有连接的数据传输|
|Quiescing|设备正在停止服务，不再接受新的连接请求，正在终止已有连接及回收资源|
|Removed|设备已完成卸载，相关通信资源不再可用|

正常生命周期为：

`Initializing → Ready → Quiescing → Removed`

设备初始化失败时，可以直接进入资源清理过程；设备或后端异常时，应停止接受新的连接请求，并使受影响的连接终止。

需要区分设备卸载与 transport 重置。VirtIO-vsock 的 TRANSPORT_RESET 可以使已有连接失效，而不必卸载整个设备。因此，transport 重置不应直接等价于设备生命周期结束。

TypedIO-vsock 是否需要支持设备保持有效时的 transport 重置，以及重置期间如何处理新的连接请求，取决于后续确定的设备恢复机制。

**决策：独立管理设备生命周期，不将设备属性、连接状态或 transport 重置事件直接作为设备生命周期状态。**

### 3.3 连接生命周期状态机

TypedIO-vsock 需要管理从发起连接请求到连接终止的完整过程。

|状态|含义|
|---|---|
|Connecting|正在进行建连协商，通信资源尚未完成绑定或确认|
|Established|建连完成，连接具备数据传输能力|
|Closing|正在完成连接终止过程，可能仍需处理剩余数据或等待必要的关闭确认|
|Closed|连接已经终止，不再进行新的数据传输|

正常连接的生命周期为：

`Connecting → Established → Closing → Closed`

建连失败时，连接可以由 Connecting 直接进入 Closed。已建立连接发生异常时，可以直接终止通信并进入 Closed，而不必完成正常关闭过程。

上述状态机描述单条连接的协议生命周期，不包含未发起连接的 Socket 和监听 Socket 的状态。监听 Socket 可以接受多个连接请求，其生命周期应独立管理。

**决策：使用独立的连接生命周期状态机统一描述连接建立、正常通信和连接终止过程，不分别设置连接建立状态和连接失效状态。**

### 3.4 双向关闭状态与错误信息

Vsock 支持全双工通信及半关闭。一方停止发送数据后，仍然可以接收对端的数据。因此，连接生命周期状态不足以完整描述连接的数据传输能力。

对于连接的每个端点，需要分别维护以下信息：

|信息|含义|
|---|---|
|SendClosed|该端点不再发送新的应用数据|
|ReceiveClosed|该端点不再接收应用数据|

双方端点的关闭信息共同决定两个数据传输方向是否仍然可用。

正常关闭发送方向时，应保证关闭前已成功提交的数据不会因关闭通知而丢失。对于 SOCK_STREAM，接收方应在消费完剩余数据后观察到 EOF；对于 SOCK_SEQPACKET，还需要保证消息边界语义。

错误信息独立于连接生命周期状态维护，用于描述建连失败、连接重置及其他需要向上层报告的异常。

**决策：将双向关闭信息和错误信息从连接生命周期状态机中分离，避免因半关闭方向及错误原因的组合而增加状态机复杂度。**

### 3.5 连接资源生命周期

连接终止与连接资源释放是两个不同的过程。

在 VirtIO-vsock 的 Linux 实现中，Socket 对象通过引用计数等机制管理生命周期。TypedIO-vsock 采用连接级共享缓冲区后，还需要保证通信双方不会访问已经释放或重新分配的共享资源。

例如，当 Host 终止一条连接时，Kernelet 中可能仍有线程正在访问该连接的数据缓冲区。此时连接已经无法继续通信，但缓冲区尚不能安全释放。

因此，共享资源的回收必须满足以下条件：

- 不再允许新的资源访问。
    
- 已经开始的资源访问得到安全处理。
    
- 不再存在可能访问该资源的有效引用或权限。
    

**决策：连接资源生命周期独立于连接协议生命周期管理。连接进入 Closed 不直接意味着共享资源可以释放。**

具体的引用管理、访问权限撤销及资源回收机制将在详细设计阶段确定。

### 3.6 数据缓冲区管理元数据

数据缓冲区管理元数据用于描述连接级数据缓冲区的容量、生产进度、消费进度以及数据组织方式。

VirtIO-vsock 通过 Credit 机制在通信双方之间交换缓冲区容量及消费进度。TypedIO-vsock 采用连接级共享缓冲区后，可以考虑直接共享必要的缓冲区管理信息，以减少独立的流量控制消息。

对于 SOCK_STREAM，缓冲区需要维护有序字节流及其生产和消费进度。对于 SOCK_SEQPACKET，除容量和生产消费进度外，还需要维护消息及记录边界。

**决策：将缓冲区管理元数据独立于连接生命周期状态机管理，同时支持 SOCK_STREAM 和 SOCK_SEQPACKET 所要求的数据组织语义。**

具体缓冲区结构、容量分配方式和流量控制机制不在本节确定。

### 3.7 信息分类与管理范围

综上，TypedIO-vsock 所需管理的信息可以划分为以下类别。

|信息类别|管理范围|主要内容|
|---|---|---|
|设备属性|设备级|CID、支持的 Socket 类型|
|设备生命周期状态|设备级|初始化、可用、停止服务、卸载|
|连接属性|连接级|本端地址、对端地址、Socket 类型|
|连接生命周期状态|连接级|建连、已建立、关闭中、已终止|
|双向关闭信息|连接端点级|发送关闭、接收关闭|
|Socket 错误信息|Socket 级|待报告的错误|
|缓冲区管理元数据|数据传输方向级|容量、生产进度、消费进度、数据边界|
|共享资源管理信息|资源级|所有权、访问权限、资源回收条件|

上述分类描述信息的逻辑归属，不规定其物理存储位置，也不要求所有信息均通过共享内存维护。

后续设计应根据安全边界、同步需求和 Linux AF_VSOCK 的接入方式，确定哪些信息由通信双方分别维护，哪些信息需要共享，以及哪些信息必须由可信框架管理。

### 参考资料

1. OASIS, Virtual I/O Device (VIRTIO) Version 1.3, Socket Device.  
    [https://docs.oasis-open.org/virtio/virtio/v1.3/virtio-v1.3.html](https://docs.oasis-open.org/virtio/virtio/v1.3/virtio-v1.3.html)
    
2. Linux, `net/vmw_vsock/virtio_transport.c`.  
    [https://github.com/torvalds/linux/blob/master/net/vmw_vsock/virtio_transport.c](https://github.com/torvalds/linux/blob/master/net/vmw_vsock/virtio_transport.c)
    
3. Linux, `net/vmw_vsock/virtio_transport_common.c`.  
    [https://github.com/torvalds/linux/blob/master/net/vmw_vsock/virtio_transport_common.c](https://github.com/torvalds/linux/blob/master/net/vmw_vsock/virtio_transport_common.c)
    
4. Linux, `drivers/vhost/vsock.c`.  
    [https://github.com/torvalds/linux/blob/master/drivers/vhost/vsock.c](https://github.com/torvalds/linux/blob/master/drivers/vhost/vsock.c)
    
5. Stefan Hajnoczi, RFC v5: Add virtio transport for AF_VSOCK, 2016.  
    [https://lists.openwall.net/netdev/2016/04/01/92](https://lists.openwall.net/netdev/2016/04/01/92)
    
6. Xuewei Niu, VirtIO-vsock multiple devices support RFC.  
    [https://lkml.rescloud.iu.edu/hypermail/linux/kernel/2405.2/01614.html](https://lkml.rescloud.iu.edu/hypermail/linux/kernel/2405.2/01614.html)
    
7. [VirtIO 1.3 — Socket Device](https://docs.oasis-open.org/virtio/virtio/v1.3/virtio-v1.3.html)
    
8. [Linux — virtio_transport_common.c](https://github.com/torvalds/linux/blob/master/net/vmw_vsock/virtio_transport_common.c)
    
9. [Linux — af_vsock.c](https://github.com/torvalds/linux/blob/master/net/vmw_vsock/af_vsock.c)