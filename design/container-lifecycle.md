# Container ownership and cleanup

This describes the internal model. User-facing behavior is documented in
[cleanup configuration](../docs/features/configuration.md#container-cleanup).

## Responsibilities

```mermaid
flowchart TD
    Preparation[Startup preparation guard] -->|until attachment use|Prepared[Unattempted network leases]
    Prepared -->|primary after ID, others before CONNECT|Resource
    Handle[ContainerAsync handle] -->|Arc|Resource[ContainerResource]
    Startup[Created-container guard] -->|Arc until initialized|Resource
    Reuse[ReusableResources - optional feature] -->|Arc across handle drops|Resource
    Watchdog[Watchdog registry - optional feature] -->|Arc for signal cleanup|Resource
    Task[Owned cleanup or reconciliation task] -->|Arc until work finishes|Resource
    Resource --> LeaseA[Network lease A]
    Other[Another container resource] --> LeaseB[Network lease B]
    LeaseA -->|Arc|Network[Shared network metadata]
    LeaseB -->|Arc|Network
    Cache[Network name cache] -.->|Weak|Network
```

`ContainerResource` owns one Docker ID, its client, cleanup policy and network
leases. It knows how to remove that container and release ownership. It does not
register itself globally, find reusable containers, drain logs, or manage runtimes.
Its constructor has no registry side effects. Existing-container adoption registers
that resource before gathering leases, and publishes each lease immediately.
Cancellation preserves leases already acquired for this borrowed container; a later acquisition
fills missing leases without duplicating existing ownership.

`ContainerAsync` holds the image and log-consumer task. Its cleanup orchestration
drains logs, runs resource cleanup and updates the optional indexes. The startup
guards cover preparation and initialization failures. Resource and network metadata
have passive destructors; only the orchestration guards invoke cleanup.
The preparation guard keeps unattempted network leases across container creation.
The resource receives primary ownership after Docker returns its ID, then each
additional lease before its CONNECT request. Attempted connections remain possible
dependencies even on an error. If container deletion fails, rollback can still
release unattempted leases without deleting networks the container may use.

`ReusableResources` retains resources by endpoint/ID and indexes their requested
names. The existing reuse name lock covers lookup and startup; reconciliation is
independent of that lock.
The canonical name is inspected without historical cleanup on its critical path.
After a newly created or adopted replacement has its Docker ID and network ownership,
or when explicit
removal begins, storage schedules an owned reconciliation task for each retained
resource on the caller's runtime. Each endpoint/ID has at most one check in
flight. Its guard resets that resource's scheduling state on completion or
cancellation. A stalled historical ID does not delay checks or network release
for other IDs; shared networks still use their normal ownership gates. No
separate runtime or persistent retry queue is involved.

Slow historical inspection cannot delay the requested CREATE or DELETE. Ownership
of an old ID is released only after Docker confirms absence. An externally renamed
live container keeps its leases. Reconciliation is scoped to the requested name,
not a global scan, and its runtime must remain driven for it to finish.

The watchdog registry contains only optional signal-time policy and startup
coordination. Default builds have no container registry or shutdown admission.

## Normal cleanup

```mermaid
flowchart LR
    Live[Container present - owns networks] -->|DELETE succeeds or returns 404|Absent[Container confirmed absent]
    Live -->|DELETE fails|Live
    Absent --> Release[Release each lease once]
    Release --> Shared[Other owners remain - keep network]
    Release --> Last[Last owner - attempt network DELETE]
    Last --> Done[Attempt ends on success or error]
```

Each container owns an independent lease. Cloning a resource or taking a watchdog
snapshot does not add network owners. The cache's Weak reference lets parallel
tests find the same managed network without assigning one test ownership of it.

If a container DELETE loses its response, cleanup inspects that exact ID once.
Only an inspection returning 404 confirms absence and permits network release.
A live container or failed inspection preserves ownership and the original error;
explicit Docker error responses remain errors without this recovery check.

Network deletion is best effort. A failure is returned by `rm()` and logged by
Drop cleanup. It is not retained as retry work, and a later start does not inherit
that error: it inspects Docker and can use a surviving network as external.
A lease records whether a container still retains the network. Releasing it can
precede Docker's deletion acknowledgement. `rm()` awaits and reports the network
DELETEs its cleanup initiates. An automatic attempt that already released that
lease can finish later and logs its own errors; explicit removal does not join
or replay that earlier attempt.
Deletion of an older network generation uses its ID without holding the current
generation's name gate. A current-generation deletion keeps its name gate and
ID aliases until the attempt settles, so name, full-ID and prefix lookups cannot
adopt that network mid-deletion. Starts using this same network may wait;
unrelated networks remain independent. External networks, volumes and bind mounts
are never adopted for deletion.

Cancelling an `rm()` waiter does not cancel its owned cleanup task. That task's
runtime must remain running. Drop uses the existing async-drop bridge. A busy
network name gate is handed off to a task on the caller's runtime rather than
waiting for work on its blocked thread. That runtime must resume for deferred
network cleanup to finish. All new tasks use existing Tokio runtimes; no separate
runtime or worker thread is added.

## Synchronization

| Lock | Scope | Purpose |
| --- | --- | --- |
| Resource operation mutex | One container; normal acquisition/removal | Readiness and restart cannot race STOP, log draining or DELETE |
| Resource state mutex | One container; short metadata changes, no I/O | Publish adopted leases versus confirmed container absence |
| Network lease state mutex | One lease; no I/O | Release that owner's strong reference once |
| Network name gate | One endpoint/name; covers ownership acquisition/create/delete | Prevent acquisition from racing last-owner deletion |
| Network cache mutex | Short lookup/retirement; no I/O | Share a stable name gate; retire idle slots without scans |
| Reuse storage mutex | Optional short index operations; no I/O | Retain/get/forget reusable ownership |
| Watchdog registry mutex | Optional short metadata operations; no I/O | Order startup commit, explicit removal intent and shutdown |

Unrelated networks and containers have independent operation locks. No global
mutex spans Docker I/O, test execution, or log delivery. Endpoint identity is
fixed when the client connects. Modifier and reuse ownership lookups inspect
Docker's resolved network ID, including for externally owned networks; they
require the corresponding Docker API permission. Exact local names wait for
their name gate before inspection, including pending creation. ID and prefix
selectors are inspected first; only Docker's returned ID or exact name selects
their gate, avoiding contention through unrelated ID prefixes.
An ownership lookup returns no lease only for an inspected, externally owned
network. A missing selector is an error, so container creation cannot silently
resolve it to a network created later.

## Optional watchdog

Startup admission precedes creation. Registration follows receipt of the Docker
ID, and policy commits after readiness/hooks. Shutdown closes admission, while
already-admitted starts remain accounted for until startup or rollback finishes.
Explicit `rm()` records removal intent before spawning its task, including for an
initialized `Always` container. Each operation retains its own request guard until
its task finishes; a failed removal cannot change the policy of a later reuse.
The final idle decision closes further watchdog handoffs under the registry lock.

The watcher polls independent cleanup attempts and new registrations concurrently.
A stalled request cannot prevent another resource or network receiving an attempt.
It rechecks policy before STOP and DELETE, and issues DELETE independently of
normal-operation locks. For networks,
it tries the name gate without waiting; a busy gate is skipped and logged rather
than bypassing ownership synchronization on a suspended caller runtime.

There is one attempt per resource in each phase: seven seconds for graceful
cleanup, then two seconds for force cleanup after the deadline or second interrupt.
Windows console close starts directly with force cleanup. These are best-effort
budgets, not guarantees against a stalled daemon, busy networks, lost create IDs,
or SIGKILL. No normal-exit cleanup is installed.
