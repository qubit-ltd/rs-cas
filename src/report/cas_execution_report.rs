// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Immutable observability report for a completed CAS execution.

use std::time::Duration;
use std::time::Instant;

use super::CasExecutionOutcome;
use crate::event::CasListenerFailure;
use crate::observability::ContentionThresholds;

/// Immutable report describing one completed CAS execution.
///
/// The report start instant is sampled before start listeners run. After the
/// retry flow determines its terminal outcome, the finish instant is sampled
/// before completion events and contention alerts are dispatched. Those
/// callbacks therefore do not contribute to `elapsed()`. Reports delivered to
/// completion and alert callbacks are snapshots captured before those callbacks
/// run. The report returned in the final outcome keeps the same timing samples
/// but can include diagnostics from completion and alert listener panics.
///
/// # Examples
///
/// ```
/// use qubit_atomic::AtomicRef;
/// use qubit_cas::CasDecision;
/// use qubit_cas::CasExecutor;
///
/// let state = AtomicRef::from_value(3usize);
/// let outcome = CasExecutor::<usize, ()>::builder().build().unwrap()
///     .execute(&state, |_: &usize| CasDecision::finish("available"));
/// let report = outcome.report();
/// assert_eq!(report.attempts_total(), 1);
/// assert_eq!(report.conflicts(), 0);
/// assert_eq!(report.conflict_ratio(), 0.0);
/// assert!(report.listener_failures().is_empty());
/// ```
#[derive(Debug, Clone)]
pub struct CasExecutionReport {
    /// Total attempts executed by the retry loop.
    attempts_total: u32,
    /// Number of compare-and-swap conflicts.
    conflicts: u32,
    /// Number of retryable business failures.
    retry_errors: u32,
    /// Number of aborting business failures.
    aborts: u32,
    /// Number of started async attempts interrupted by an attempt or flow
    /// deadline.
    timeouts: u32,
    /// `std::time::Instant` captured before start listeners run, even if no
    /// attempt starts.
    started_at: Instant,
    /// `std::time::Instant` captured after the retry flow determines its
    /// terminal outcome, before completion events and contention alerts run.
    finished_at: Instant,
    /// Configured maximum attempts.
    max_attempts: u32,
    /// Configured maximum cumulative attempt time.
    max_operation_elapsed: Option<Duration>,
    /// Configured maximum total retry-flow elapsed time.
    max_total_elapsed: Option<Duration>,
    /// Terminal outcome.
    outcome: CasExecutionOutcome,
    /// Listener panics from start, attempt, completion, and alert dispatch.
    listener_failures: Vec<CasListenerFailure>,
}

impl CasExecutionReport {
    /// Creates one report from its raw parts.
    ///
    /// This constructor is used internally by the report builder to produce the
    /// final immutable summary after a CAS execution completes.
    ///
    /// # Parameters
    /// - `attempts_total`: Total number of attempts executed by the retry loop
    ///   (zero when no operation was admitted).
    /// - `conflicts`: Number of compare-and-swap conflicts encountered.
    /// - `retry_errors`: Number of retryable business failures.
    /// - `aborts`: Number of business aborts.
    /// - `timeouts`: Number of started async attempts interrupted by an attempt
    ///   or flow deadline. Flow timeouts during backoff or before the first
    ///   attempt do not increment this count.
    /// - `started_at`: `std::time::Instant` captured before start listeners
    ///   run, even if no attempt starts.
    /// - `finished_at`: `std::time::Instant` captured after the retry flow
    ///   determines its terminal outcome, before completion events and
    ///   contention alerts run.
    /// - `max_attempts`: Configured maximum number of attempts.
    /// - `max_operation_elapsed`: Configured maximum cumulative attempt time,
    ///   if any.
    /// - `max_total_elapsed`: Configured maximum total retry-flow elapsed time,
    ///   if any.
    /// - `outcome`: The terminal [`CasExecutionOutcome`] of the execution.
    ///
    /// # Returns
    /// A fully populated [`CasExecutionReport`] value.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    #[inline]
    pub(crate) fn new(
        attempts_total: u32,
        conflicts: u32,
        retry_errors: u32,
        aborts: u32,
        timeouts: u32,
        started_at: Instant,
        finished_at: Instant,
        max_attempts: u32,
        max_operation_elapsed: Option<Duration>,
        max_total_elapsed: Option<Duration>,
        outcome: CasExecutionOutcome,
    ) -> Self {
        Self {
            attempts_total,
            conflicts,
            retry_errors,
            aborts,
            timeouts,
            started_at,
            finished_at,
            max_attempts,
            max_operation_elapsed,
            max_total_elapsed,
            outcome,
            listener_failures: Vec::new(),
        }
    }

    /// Returns total attempts executed by the retry loop.
    ///
    /// # Returns
    /// Count of admitted attempts, including the successful or terminal one.
    /// Zero means the flow ended before any operation started.
    #[must_use]
    #[inline]
    pub fn attempts_total(&self) -> u32 {
        self.attempts_total
    }

    /// Returns the number of compare-and-swap conflicts.
    ///
    /// # Returns
    /// Count of times a CAS operation failed due to state change by another
    /// writer.
    #[must_use]
    #[inline]
    pub fn conflicts(&self) -> u32 {
        self.conflicts
    }

    /// Returns the number of retryable business failures.
    ///
    /// # Returns
    /// Count of times the business operation returned
    /// [`CasDecision::Retry`](crate::CasDecision::Retry).
    #[must_use]
    #[inline]
    pub fn retry_errors(&self) -> u32 {
        self.retry_errors
    }

    /// Returns the number of aborting business failures.
    ///
    /// # Returns
    /// Count of times the business operation returned
    /// [`CasDecision::Abort`](crate::CasDecision::Abort).
    #[must_use]
    #[inline]
    pub fn aborts(&self) -> u32 {
        self.aborts
    }

    /// Returns the number of started async attempts interrupted by an attempt
    /// or flow deadline.
    ///
    /// # Returns
    /// Count of attempts interrupted by an attempt or flow deadline. Flow
    /// timeouts during backoff or before the first attempt do not increment
    /// this count.
    #[must_use]
    #[inline]
    pub fn timeouts(&self) -> u32 {
        self.timeouts
    }

    /// Returns the instant captured before start listeners run.
    ///
    /// # Returns
    /// [`Instant`] at the start of the CAS execution, including flows that end
    /// before any attempt starts.
    #[must_use]
    #[inline]
    pub fn started_at(&self) -> Instant {
        self.started_at
    }

    /// Returns the instant captured after the retry flow determined its
    /// terminal outcome and before completion events and contention alerts ran.
    ///
    /// # Returns
    /// [`Instant`] when the CAS flow terminated.
    #[must_use]
    #[inline]
    pub fn finished_at(&self) -> Instant {
        self.finished_at
    }

    /// Returns the elapsed duration for the execution.
    ///
    /// # Returns
    /// Difference between the `std::time::Instant` samples taken before start
    /// listeners and after the retry flow determined its terminal outcome.
    /// Completion events and contention alerts run after the finish sample, so
    /// their time is excluded even though their listener panic diagnostics can
    /// be added to the report returned in the final outcome. This elapsed time
    /// can differ from Tokio retry-flow elapsed time when Tokio time is paused
    /// or advanced.
    #[must_use]
    #[inline]
    pub fn elapsed(&self) -> Duration {
        self.finished_at.duration_since(self.started_at)
    }

    /// Returns the configured maximum attempts.
    ///
    /// # Returns
    /// The `max_attempts` value used by the retry policy.
    #[must_use]
    #[inline]
    pub fn max_attempts(&self) -> u32 {
        self.max_attempts
    }

    /// Returns the configured maximum cumulative attempt time budget.
    ///
    /// # Returns
    /// `Some(Duration)` if a budget was set, otherwise `None`.
    #[must_use]
    #[inline]
    pub fn max_operation_elapsed(&self) -> Option<Duration> {
        self.max_operation_elapsed
    }

    /// Returns the configured maximum total retry-flow elapsed-time budget.
    ///
    /// # Returns
    /// `Some(Duration)` if a budget was set, otherwise `None`.
    #[must_use]
    #[inline]
    pub fn max_total_elapsed(&self) -> Option<Duration> {
        self.max_total_elapsed
    }

    /// Returns the terminal outcome captured in this report.
    ///
    /// # Returns
    /// The [`CasExecutionOutcome`] classifying how the execution ended.
    #[must_use]
    #[inline]
    pub fn outcome(&self) -> CasExecutionOutcome {
        self.outcome
    }

    /// Returns listener panic diagnostics in dispatch order across all stages.
    /// An empty slice means no listener panic was retained.
    ///
    /// # Returns
    /// Borrowed ordered diagnostics; empty if none. The final outcome can
    /// include completion and alert panics recorded after the finish instant,
    /// while callback snapshots exclude them. These late diagnostics do not
    /// change the report's timing samples.
    #[must_use]
    #[inline]
    pub fn listener_failures(&self) -> &[CasListenerFailure] {
        &self.listener_failures
    }

    /// Returns conflicts divided by total attempts.
    ///
    /// # Returns
    /// The conflict ratio in range `[0.0, 1.0]`. Returns `0.0` if no attempts
    /// were made.
    #[inline]
    #[must_use]
    pub fn conflict_ratio(&self) -> f64 {
        if self.attempts_total == 0 {
            0.0
        } else {
            self.conflicts as f64 / self.attempts_total as f64
        }
    }

    /// Returns retryable business failures divided by total attempts.
    ///
    /// # Returns
    /// The retryable failure ratio in range `[0.0, 1.0]`. Returns `0.0` if no
    /// attempts were made.
    #[inline]
    #[must_use]
    pub fn retryable_failure_ratio(&self) -> f64 {
        if self.attempts_total == 0 {
            0.0
        } else {
            self.retry_errors as f64 / self.attempts_total as f64
        }
    }

    /// Returns whether the report crosses the configured contention threshold.
    ///
    /// # Parameters
    /// - `thresholds`: The [`ContentionThresholds`] to check against.
    ///
    /// # Returns
    /// `true` if `attempts_total`, `conflicts` and `conflict_ratio` all meet or
    /// exceed the thresholds (suitable for triggering alerts).
    #[inline]
    #[must_use]
    pub fn is_contention_hot(&self, thresholds: &ContentionThresholds) -> bool {
        self.attempts_total >= thresholds.min_attempts()
            && self.conflicts >= thresholds.min_conflicts()
            && self.conflict_ratio() >= thresholds.conflict_ratio()
    }

    /// Replaces diagnostics with the final ordered snapshot, including late
    /// hooks.
    ///
    /// # Parameters
    /// - `failures`: Owned diagnostics after completion and alert dispatch.
    ///
    /// # Returns
    /// This report with its diagnostic list replaced.
    #[must_use]
    #[inline]
    pub(crate) fn with_listener_failures(mut self, failures: Vec<CasListenerFailure>) -> Self {
        self.listener_failures = failures;
        self
    }
}
