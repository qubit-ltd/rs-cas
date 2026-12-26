# Qubit CAS Design

This document describes qubit-cas 0.13. [中文版](design.zh_CN.md).

## Responsibilities

`CasDecision` represents update, finish, retry, and abort. `CasExecutor` adapts
those decisions to the single Retry/TokioRetry control engine. The builder owns
validated settings; the executor caches a result-only retry configuration in a
shared OnceLock. Cloning configuration never requires T or E to implement Clone.

`CasDecision`, `CasAttemptFailure`, `CasSuccess`, `CasError`, and `CasOutcome`
also clone their `Arc<T>` snapshots by sharing them. Their `Clone` implementations
therefore require only a cloned owned output or business error, never `T: Clone`.

The CAS adapter owns atomic snapshot publication and CAS-specific termination.
The retry dependency owns admission, backoff, clocks, and timeout precedence.
There is no separate immediate loop and no duplicate backoff-dispatch flag.

## Publication invariants

Update linearizes at successful compare_exchange. On success it returns the old
snapshot; on failure it returns the observed snapshot. Returned previous/current snapshots
and output belong to that successful attempt. Conflicting attempts discard their
output and reload state before recomputing. A same-value replacement remains an
Update. Finish linearizes at its snapshot read and does not revalidate it.

The comparison is identity-based: `AtomicRef::compare_exchange` uses `Arc::ptr_eq`,
not equality of `T`. Equal values in distinct allocations are distinct snapshots
and conflict. An `update_arc` caller must derive its replacement from the current
observation. A historical `Arc` is not an A-B-A detector, because a prior
allocation can be published again after an intervening update. Identity CAS does
not cover mutations behind `Mutex`, `Cell`, atomics, or other interior mutability
inside `T`; applications needing those mutations in this contract must model them
in immutable, versioned snapshots.

The snapshot is not promised to remain globally current after return. Operations
must be replayable. External effects require separate idempotency or placement
after success; CAS does not provide a transaction across resources.
`CasSuccess::current()` is the snapshot an `Updated` result published or a
`Finished` result observed. It may already have been replaced globally before
the caller receives the result.

## Execution and observation

Result-only calls skip report construction and hook dispatch. Rich execution
creates a per-execution report and retry observers. Both use the same decision
projection, retry classifier, and terminal mapper. Hooks are per call and never
run while holding the report mutex. Listener panics are caught with unwinding
enabled and appended to the final returned report. The listener's panic payload
is described before it is dropped inside a second unwind boundary; if that drop
panics, its second payload is intentionally forgotten so no listener failure can
change an already determined CAS result. This exceptional leak is limited to a
payload whose destructor violates the no-panic convention. Operation panics
propagate, and `panic = "abort"` builds cannot isolate any panic.

Finished-event and alert reports are snapshots taken before their callbacks.
The final returned report additionally includes failures from those callbacks.
No global event order is imposed across executions. CAS completion event and
warning hook failures are included in the final report's `listener_failures()`.
Retry completion callback failures are exposed by `CasError::completion_diagnostics()`;
current CAS public entry points do not register that retry callback.

Alerts are registered only by `on_contention_alert`, which replaces thresholds
and callback together. `RetryScheduled` follows accepted scheduling and selected
backoff; it does not guarantee another attempt starts. Attempt exhaustion and
scheduling-time budget rejection emit no such event.

`CasRetryObserver` belongs to `executor/cas_executor/internal`; report accumulation
belongs to `report/internal`. This keeps private implementation discoverable
without widening executor helper visibility.

## Budget and cancellation boundaries

Operation and total elapsed budgets participate in admission before the first
and every later attempt. Either `Some(Duration::ZERO)` may stop execution before
work starts, while a success from an already admitted operation is retained.
Attempt time includes CAS adapter work. Flow timeout is an independent
cooperative async deadline spanning attempts and backoff, excluding
the complete cost of start/finish hooks. Retry-flow elapsed time and its deadline
use Tokio runtime cooperative monotonic time. Report elapsed time is the difference
between two `std::time::Instant` samples, so it can differ when Tokio time is
paused or advanced. Synchronous execution ignores hard
attempt and flow timeouts. Blocking operation code cannot be forcibly interrupted.

Async operations borrow a stack-owned Mutex snapshot slot only when a timeout
is configured. No guard crosses await. Without timeouts, the slot is not locked
and no extra snapshot reference is retained for diagnostics. Finalization receives
an owned optional Arc rather than the slot. Dropping the future drops its
in-flight operation without rolling back committed or external effects.

Within an admitted attempt, a ready operation wins when both the operation and
its timeout timer are ready in the same poll, even if the operation previously
yielded. The deadline is therefore not a strict state-publication cutoff. If
the timeout is selected first, the in-flight operation future is dropped and
its uncommitted decision is not published. This precedence applies to the
operation result selected for an admitted attempt; it does not change retry
controller precedence after a failed attempt.

Attempt timer registration precedes admission. An attempt-scope deadline can
therefore stop the flow before work starts. The zero-timeout case produces
`AttemptTimeout`, zero attempts, no snapshot, and no `AttemptFailed` or
`RetryScheduled`, even when `retry_on_timeout()` is configured. Only a timeout
of a started attempt enters the retry decision. Started attempt timeouts retain
that attempt's original snapshot; backoff timeouts retain the last failure.
Finalization never loads a new value to attach to an older failure.

## Error boundary

CasErrorKind is a compact classification, CasTermination states why execution
ended, and last_failure retains the last business/CAS attempt. These are
independent: termination selects the public error category, while `error()` and
the failure snapshot expose the business error only if that failure is still
the execution's last failure. For example, a retryable business error followed
by operation-budget exhaustion remains `OperationBudgetExceeded` and retains
that error when no later failure supersedes it. Likewise, if a Retry is recorded
and the flow deadline expires during backoff or before the next attempt is
admitted, the result is `FlowTimeout` and retains that Retry failure and its
snapshot. `qubit-retry` records a failure in `record_failure`; rs-cas maps each
attempt failure in `CasError::map_attempt_failure`, so a later admitted attempt
that the flow deadline interrupts records that attempt's timeout as the last
failure. That result is still `FlowTimeout`, its last failure and snapshot come
from the timed-out attempt, and `error()` is `None`. Explicit Abort selects the
`Aborted` termination and `Abort` category even if a soft continuation budget
has expired during the admitted attempt. The retry adapter classifies Abort as
an immediate terminal decision, so the controller does not reach another
continuation-budget check. CasDiagnostic retains a CAS-owned category and full
infrastructure text.
CAS completion event and warning hook failures are read from the final report's
`listener_failures()`; retry completion callback failures are read from
`CasError::completion_diagnostics()`. Current CAS public entry points do not
register that retry callback. Message text is not a stable parsing protocol.
Public APIs do not require retry types and provide no From<RetryError>
compatibility bridge.

The default business error for `CasExecutor<T>` and `CasBuilder<T>` is
`CasBoxError`, a newtype around `BoxError` that implements `Error` and returns
the wrapped error as its source. `CasError<T, CasBoxError>` consequently retains
the ordinary source chain. Concrete errors are wrapped explicitly with
`CasBoxError::new(Box::new(error))`. No blanket `From<E>` exists: it would overlap
with the standard `From<T> for T` implementation.

## Presets and downstream use

ContentionBackoff is fixed exponential backoff with jitter, not an adaptive
controller. Strategy setters replace attempts, soft budgets, and backoff, but
preserve async timeout configuration. Subsequent setters override individual
fields. A plain builder defaults to five attempts; LatencyFirst is a different
preset with 100 attempts and explicit time budgets.

The standard qubit-state-machine 0.12 builder accepts a configured CasExecutor.
Its success callback runs only after a committed transition. The fast variant
and qubit-progress retain their separate qubit-fast-cas implementation.

## Performance and validation

Warm result-only finish bookkeeping avoids heap allocation. Owned Update still
allocates the replacement Arc; report construction, deadlines, and user work can
add allocations. Allocation tests distinguish constructor, first-use cache,
warm execution, owned/preallocated updates, and async timeout configurations.

The contention benchmark measures 1/2/4/8 writers, all three presets, successful
throughput, conflict counts, failed calls, and p50/p95/p99 latency including failed
calls. It runs five rounds: each round starts from independent state and rotates
presets in a fixed order. Each measured metric is summarized as min/median/max.
It does not hide exhausted calls behind unbounded retries. Absolute latency is
machine-specific and not enforced as a shared-CI timing threshold.

The observability-overhead benchmark interleaves six variants over nine measured rounds, rotating their starting order each round. It reports median throughput and its min/max range; timings remain machine-dependent.

See the [user guide](user_guide.md).

Installed configuration is read through six CAS getters: `max_attempts()` and
`max_retries()` report attempt counts; `max_operation_elapsed()` and
`max_total_elapsed()` report soft admission budgets; `attempt_timeout()` and
`flow_timeout()` report hard cooperative deadlines for async execution. The
soft budgets apply before the first and every later attempt, while an admitted
attempt can still complete successfully after a budget expires. Reads allocate
nothing and do not initialize OnceLock. Public signatures do not expose
RetryPolicy.
AtomicRef, Function/Consumer, and default CasBoxError remain intentional public boundaries.

CI is configured by `.github/workflows/ci.yml`, which runs on pushes to `main`,
pull requests, and manual dispatch, and delegates to the reusable
`qubit-ltd/rs-infra-ci` workflow. The current default task table is listed in
the [CI configuration](../.infra/ci/ci.toml); it does not include packaging.
The task table declares `coverage-cfg-clippy`, while the separate
`[local].coverage_cfg_clippy` switch is `false`. The other relevant local
switch, `[local].verify_package`, is also `false`.
