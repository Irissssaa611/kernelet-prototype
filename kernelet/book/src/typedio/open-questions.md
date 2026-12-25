# Open questions

These questions are not settled by the preceding chapters. Each states what is missing and what a resolution should provide.

1. **How is a device’s configuration specified?** A frontend obtains an attachment’s configuration from `Device::config()`, which returns a `P::Config` value that the host sends during [discovery](discovery-and-configuration.md). The design does not yet say how the host obtains that value. [Backend registration](backend-framework.md#registration-and-dispatch) is described as binding a device’s protocol and configuration to its handler, but the proposed `registry.attach` call takes only an attachment and a backend. Three sources are plausible:

   - The holder supplies the configuration when it attaches the device. The value would then arrive from userspace as bytes, which the host must validate before constructing a `P::Config`.
   - The backend supplies it at registration, as an additional argument to `attach`.
   - The Linux adapter derives it from the attached resource, as `BlockTarget` could for a disk’s capacity and logical-block size.

   A resolution should name one authoritative source for each configuration field and show the host API that accepts it. It should also explain how the configuration stays consistent with the limits that the host enforces on each request, such as a block attachment’s authorized range and read-only policy.

2. **Should a frontend be able to observe or demand the return of a buffer?** A backend may keep a [`KletBuf`](kernelet-buffers.md) after it has replied, and the kernelet releases a returned buffer inside `try_pop_completion` or `cancel` without telling the driver. Three needs are not yet met:

   - A reply does not prove that host access to the request’s buffers has ended. The block protocol makes that a rule for its backends, and the framework does not enforce it. The framework could enforce it for a protocol that asks, for example by reporting in each completion whether every buffer of the request has been returned.
   - A driver that lends buffers for a long time, such as a pool of receive buffers, may need to learn that a particular buffer has come back, so that it can reuse or free the storage. The queue could report returned buffers to the driver instead of releasing them silently.
   - A frontend cannot ask for a buffer back. A protocol can define a request for that purpose, but nothing happens if the backend does not comply.

   A resolution should say which of these the framework provides and which remain a matter for each protocol.

3. **How is the TypedIO core crate packaged in the image?** The design requires that [one source crate](protocols-and-messages.md), `typed_io`, define everything that a message may contain, and that both builds compile it. In the host the crate belongs to the host framework. In the image its resource types need trusted code: `KletBuf::new` accepts vOSTD’s `DmaStream`, and submission calls the service table. Two packagings are plausible:

   - `typed_io` is a second trusted crate that depends on vOSTD. This matches the dependency direction, but the image would then contain trusted code outside vOSTD, which needs the same build admission and audit as vOSTD itself.
   - vOSTD depends on a side-neutral `typed_io` and supplies the image-specific parts itself. vOSTD remains the only trusted crate, but a constructor such as `KletBuf::new` can then no longer be an inherent method of a type that `typed_io` defines; it would become a method of vOSTD’s DMA types instead.

   A resolution should name the crates, their dependency order, and the place of each `unsafe` block, and confirm that a protocol crate still depends on `typed_io` alone.

4. **How does a backend learn of order, cancellation, and kernelet death?** A backend has one entry point, `handle`, and an `AcceptedRequest` exposes only the caller and the message. Three behaviors that this design requires of backends need more than that:

   - The [block design](block.md) orders a flush after earlier accepted writes, independently of the order in which workers invoke `handle`. The backend therefore needs each request’s admission sequence, and a record for each request that ended before dispatch, so that the sequence has no gaps.
   - A frontend can cancel a request that a backend holds unstarted, such as a request waiting in the block sequencer.
   - When a kernelet dies, a backend must complete the requests and return the buffers that it holds for it. A held buffer keeps a lease, and one lease can keep a whole grant allocated. A backend that keeps buffers beyond their requests, such as a device that receives into buffers posted in advance, holds such leases at all times.

   No proposed API delivers these notices. Until one does, a held request or buffer keeps its storage, and the kernelet’s pending reference, with no defined trigger for release. Dropping an `AcceptedRequest` already completes it with an error, and dropping a `KletBuf` already returns it, so the missing piece is the notice, not the release. This question must be resolved before any device that holds requests or buffers is built. A resolution should add the missing accessors and notices to the backend API and show them in the block sequencer.

5. **What remains to specify about release in the kernelet?** [The life of a buffer](kernelet-buffers.md#the-life-of-a-buffer) says that vOSTD releases a returned buffer inside `try_pop_completion` or `cancel`, wherever the driver calls them, and defers a DMA object’s destructor that cannot run there. Two details are unspecified:

   - Which worker runs a deferred destructor, and how the release hands the object to that worker without allocating.
   - Who processes the return records that arrive after the driver has dropped its `Queue`. A backend may hold a buffer longer than the driver keeps the queue, and then nothing calls `try_pop_completion` any longer, so the storage would stay retained until the kernelet stops. One candidate is for vOSTD to keep its record of the queue after the handle is dropped and to process later returns itself when the host signals them.
