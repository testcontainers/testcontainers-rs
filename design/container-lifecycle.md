# Container ownership and cleanup

This describes the internal model, including builds without optional features.
The public cleanup contract is documented in
[cleanup configuration](../docs/features/configuration.md#container-cleanup).

## Ownership

```mermaid
flowchart TD
    H1[Container handle A] -->|Arc|R1[ContainerResource A]
    H2[Container handle B] -->|Arc|R2[ContainerResource B]
    R1 --> L1[NetworkLease A]
    R2 --> L2[NetworkLease B]
    L1 -->|Arc|N[Shared network metadata]
    L2 -->|Arc|N
    Cache[Network slot cache] -.->|Weak while live|N
    Reuse[Reuse index - optional feature] -->|Arc|R1
    Watchdog[Watchdog index - optional feature] -->|Arc|R1
```

Each container owns its leases. Sharing a resource through several handles does
not create extra network owners. Independent containers do acquire independent
leases, including when parallel tests happen to use the same network name.
The network cache holds a Weak reference while the network is live; it does not
choose one test or one container as the network owner.

There is no global container registry or shutdown admission check in a default
build. The reuse index retains live reusable resources after their handles disappear.
The watchdog index retains cleanup work only when that feature is enabled.

## Resource lifecycle

```mermaid
stateDiagram-v2
    [*] --> Live: Docker ID received
    Live --> Networks: DELETE confirmed or 404 - release reuse index
    Networks --> Networks: network deletion failed - retain retry descriptors
    Networks --> Complete: all leases released
    Complete --> [*]: release watchdog index
```

`Networks` means this container no longer exists. Another container may still
own a shared network; releasing this resource's lease then completes without
removing that network. Last-owner deletion retains a retry descriptor in both
the lease and its network slot until Docker confirms success or 404. A subsequent
network lookup finishes that deletion before creating a new network with the name.

`ContainerAsync::Drop` still invokes the existing async-drop bridge. `rm()` owns
an asynchronous cleanup task, so cancellation stops waiting rather than losing
cleanup. Its runtime must remain driven. Network metadata and snapshots have no
I/O in their destructors. `NetworkLease::Drop` is the fallback when preparation
is cancelled before the resource takes its leases.

## Synchronization

| Lock | Scope | Docker I/O while held? | Race it prevents |
| --- | --- | --- | --- |
| Resource state mutex | One container | No | Releasing leases twice or forgetting failed cleanup |
| Normal removal mutex | One container | Yes | Duplicate ordinary removal operations |
| Network cache mutex | Endpoint/name lookup and retirement | No | Replacing a slot while another owner or waiter uses it |
| Network slot mutex | One endpoint/name | Only initial discovery/creation | Last-owner release versus new ownership |
| Normal network deletion mutex | One deletion descriptor | Yes | Ordinary lookup/release joining the same DELETE |
| Reuse index mutex | Optional reuse metadata | No | Discovering the same in-process resource |
| Watchdog registry mutex | Optional admission, commit, selection | No | Startup commit versus shutdown selection |

Normal asynchronous locks do not cover the test body, exec calls, or log delivery.
Unrelated resources have independent operation locks. Slot retirement is O(1);
there is no full cache scan on network acquisition. Keys use the endpoint fixed
when Client connects, not repeated filesystem probing.

Watchdog bypasses the normal-operation mutexes: a suspended caller runtime must
not prevent recovery. Docker deletion by ID and local confirmation are idempotent.
It works on the same lease/removal descriptors, so it cannot release an ownership
twice or delete a network still owned by another resource.

## Optional watchdog lifecycle

```mermaid
flowchart LR
    Admit[Admit startup before create] --> Starting
    Starting -->|commit before shutdown|Ready
    Starting -->|shutdown wins|Rollback
    Shutdown[Close admission] --> Drain[Drain eligible resources and admitted starts]
    Drain -->|deadline or second interrupt|Force[Independent bounded force removal]
```

Admission tickets live through preparation, create, initialization, and rollback.
An ID returned after the first shutdown snapshot is added to the index before its
ticket is released. Initialized Always resources are excluded, except where an
explicit removal is already in progress. Pending network work remains indexed.

Graceful cleanup has a seven-second budget and force cleanup a further two seconds.
The reuse index stops retaining a resource once its Docker container is gone;
the cleanup task and optional watchdog index retain its remaining work.
Windows console close starts directly with force cleanup. These are best-effort
budgets, not a guarantee against SIGKILL, daemon failure, or a create whose ID is
never received. No normal-exit cleanup is installed.

## Tests

Public-runner fault tests and HTTP fixtures live under `testcontainers/tests`.
Children have isolated Docker configuration, without process-wide environment
mutation in parallel tests. Unit tests retain only checks of internal state and
controlled runtime scheduling; their private client adapter is test-only.
