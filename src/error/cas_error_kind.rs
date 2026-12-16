// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Classified kinds for terminal CAS errors.

/// Classified reason for a terminal CAS error.
///
/// # Examples
///
/// ```
/// use qubit_atomic::AtomicRef;
/// use qubit_cas::CasDecision;
/// use qubit_cas::CasExecutor;
/// use qubit_cas::CasErrorKind;
///
/// let state = AtomicRef::from_value(3usize);
/// let error = CasExecutor::<usize, &'static str>::builder().build().unwrap()
///     .execute_result(&state, |_: &usize| CasDecision::<usize, (), _>::abort("sold out"))
///     .unwrap_err();
/// assert_eq!(error.kind(), CasErrorKind::Abort);
/// assert_eq!(error.error(), Some(&"sold out"));
/// ```
#[must_use = "a CAS error kind describes why execution failed"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CasErrorKind {
    /// The operation explicitly aborted.
    Abort,
    /// Retry limits were exhausted by compare-and-swap conflicts.
    ConflictExhausted,
    /// Retry limits were exhausted by retryable business failures.
    RetryExhausted,
    /// The attempt-scope deadline expired, possibly before an attempt was
    /// admitted.
    ///
    /// A zero attempt timeout can produce this kind without starting the
    /// operation: [`crate::CasError::attempts`] is zero and there is no failure
    /// snapshot. The zero-attempt timeout contract is also checked by
    /// `test_zero_attempt_timeout_does_not_start_operation`.
    AttemptTimeout,
    /// The hard whole-flow timeout fired.
    FlowTimeout,
    /// The retry layer failed while scheduling or stopping retry work.
    RetryInfrastructure,
    /// The cumulative attempt elapsed-time budget expired.
    OperationBudgetExceeded,
    /// The monotonic total retry-flow elapsed-time budget expired.
    TotalBudgetExceeded,
}
