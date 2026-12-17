# Request Pipeline

This section follows a request from `try_submit` through host admission,
backend dispatch, completion publication, and the IRQ-driven loop that
returns results to the frontend.

Three pieces make up the pipeline, each belonging to a different side of the
boundary:

| Piece | Owner | Concern |
|---|---|---|
| Queue submission and completion | Frontend (safe Rust, through vOSTD APIs) | Submitting requests, matching completions to callers, cancelling work |
| Backend dispatch and handling | Backend (safe Rust, through host framework APIs) | Receiving typed requests, processing or forwarding them, publishing results |
| Interrupt delivery and draining | vOSTD + frontend | Getting notified when work completes, draining results without losing wakeups |

## Document map

| You want to… | Read |
|---|---|
| Understand the queue API: submission, tags, completions, cancellation | [Queue: submission and completion](queue-submission.md) |
| Understand how backends receive requests and publish results | [Backend dispatch](backend-dispatch.md) |
| Understand IRQ binding, the draining loop, and the rearm handshake | [Interrupts and draining](irq-and-draining.md) |

The [interface specification](../interface-spec/README.md) gives the exact signatures,
error variants, concurrency rules, and ordering contracts for every API
described here.