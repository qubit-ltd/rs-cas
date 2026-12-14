// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Synchronous CAS execution entry points and attempt support.

use std::sync::Arc;
use std::sync::Mutex;

use qubit_atomic::AtomicRef;
use qubit_function::Function;
use qubit_retry::Retry;

use super::CasExecutor;
use crate::CasError;
use crate::CasHooks;
use crate::CasOutcome;
use crate::CasSuccess;
use crate::cas_decision::CasDecision;
use crate::error::CasAttemptFailure;
use crate::executor::cas_executor::decision::apply_decision;
use crate::executor::internal::AttemptSuccess;
use crate::report::CasReportBuilder;

impl<T, E> CasExecutor<T, E> {
    /// Executes one synchronous CAS operation.
    ///
    /// Synchronous execution ignores configured asynchronous timeouts.
    ///
    /// # Type Parameters
    /// - `R`: Output moved to the caller only after a successful attempt.
    /// - `O`: Borrowing operation that may be called again after a retry.
    ///
    /// # Parameters
    /// - `state`: Shared atomic state container.
    /// - `operation`: Pure operation that inspects the current state and
    ///   returns a CAS decision.
    ///
    /// # Returns
    /// A terminal result together with the execution report.
    ///
    /// # Panics
    /// Operation panics propagate. Panics if the internal report mutex has
    /// been poisoned.
    ///
    /// # Blocking
    /// Configured retry delays block the calling thread until execution ends.
    #[inline]
    pub fn execute<R, O>(&self, state: &AtomicRef<T>, operation: O) -> CasOutcome<T, R, E>
    where
        T: 'static,
        E: 'static,
        O: Function<T, CasDecision<T, R, E>>,
    {
        self.execute_with_hooks(state, operation, CasHooks::new())
    }

    /// Executes one synchronous CAS operation without constructing a report.
    ///
    /// This path preserves retry, success, and terminal error semantics while
    /// skipping report accumulation and lifecycle hook dispatch. Synchronous
    /// execution ignores configured asynchronous timeouts. Use
    /// [`Self::execute`] when the caller needs execution metrics.
    ///
    /// # Type Parameters
    /// - `R`: Output moved to the caller only after a successful attempt.
    /// - `O`: Borrowing operation that may be called again after a retry.
    ///
    /// # Parameters
    /// - `state`: Shared atomic state container.
    /// - `operation`: Pure operation that inspects the current state and
    ///   returns a CAS decision.
    ///
    /// # Returns
    /// The terminal CAS success or error without an execution report.
    ///
    /// # Errors
    /// Returns a business abort, exhausted retries or soft budgets, or a retry
    /// infrastructure failure. The error retains the last available failure
    /// snapshot.
    ///
    /// # Panics
    /// Operation panics propagate.
    ///
    /// # Blocking
    /// Configured retry delays block the calling thread until execution ends.
    pub fn execute_result<R, O>(&self, state: &AtomicRef<T>, operation: O) -> Result<CasSuccess<T, R>, CasError<T, E>>
    where
        T: 'static,
        E: 'static,
        O: Function<T, CasDecision<T, R, E>>,
    {
        let attempt = Retry::new(self.result_retry()).run(|| run_sync_attempt(state, &operation));
        match attempt {
            Ok(success) => {
                // This adapter registers no completion observers; only retry context is
                // projected.
                let (success, context, diagnostics) = success.into_parts();
                debug_assert!(diagnostics.is_empty(), "CAS installs no completion callbacks");
                Ok(super::finalization::enrich_success(success, context))
            }
            Err(error) => Err(CasError::new(error, None)),
        }
    }

    /// Executes one synchronous CAS operation with lifecycle hooks.
    ///
    /// Synchronous execution ignores configured asynchronous timeouts.
    /// Listener invocation panics are isolated in unwind builds and recorded
    /// in the execution report; they do not alter the CAS terminal result.
    /// Panic-payload cleanup is also isolated. Destructors for values owned by
    /// a callback run when its hook registration is dropped outside that
    /// isolation boundary, so a panic from such a destructor propagates after
    /// the execution has completed and any state update has been committed.
    ///
    /// # Type Parameters
    /// - `R`: Output moved to the caller only after a successful attempt.
    /// - `O`: Borrowing operation that may be called again after a retry.
    ///
    /// # Parameters
    /// - `state`: Shared atomic state container.
    /// - `operation`: Pure operation that inspects the current state and
    ///   returns a CAS decision.
    /// - `hooks`: Per-execution hook registrations.
    ///
    /// # Returns
    /// A terminal result together with the execution report.
    ///
    /// # Panics
    /// Operation panics propagate. Panics if the internal report mutex has
    /// been poisoned. A panic from dropping a callback-owned value also
    /// propagates after execution completes.
    ///
    /// # Blocking
    /// Configured retry delays block the calling thread until execution ends.
    pub fn execute_with_hooks<R, O>(&self, state: &AtomicRef<T>, operation: O, hooks: CasHooks) -> CasOutcome<T, R, E>
    where
        T: 'static,
        E: 'static,
        O: Function<T, CasDecision<T, R, E>>,
    {
        let report_builder = Arc::new(Mutex::new(CasReportBuilder::start()));
        self.emit_started(&hooks, &report_builder);
        let retry = self.build_retry(&hooks, Arc::clone(&report_builder));
        let attempt = Retry::new(&retry).run(|| run_sync_attempt(state, &operation));
        self.finish_execution(attempt, hooks, None, report_builder)
    }
}

/// Runs one synchronous attempt after loading its state snapshot.
///
/// # Type Parameters
/// - `T`: Shared state inspected by the operation.
/// - `R`: Output returned on successful completion.
/// - `E`: Business failure returned by the operation.
/// - `O`: Borrowing operation; it may be invoked again after a retry.
///
/// # Parameters
/// - `state`: Atomic slot loaded exactly once before invoking the operation.
/// - `operation`: Operation applied to the loaded snapshot.
///
/// # Returns
/// The successful update or no-write finish for this attempt.
///
/// # Errors
/// Returns a CAS conflict or an explicit Retry/Abort failure.
///
/// # Panics
/// An operation panic propagates without publishing its unfinished decision.
#[inline]
pub(super) fn run_sync_attempt<T, R, E, O>(
    state: &AtomicRef<T>,
    operation: &O,
) -> Result<AttemptSuccess<T, R>, CasAttemptFailure<T, E>>
where
    O: Function<T, CasDecision<T, R, E>>,
{
    let current = state.load();
    let decision = operation.apply(current.as_ref());
    apply_decision(state, current, decision)
}
