// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Async decision, deadline, cancellation and future ownership contracts.
#![cfg(feature = "tokio")]

use std::future::Future;
use std::future::pending;
use std::future::poll_fn;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::panic::panic_any;
use std::pin::pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use std::time::Duration;

use qubit_atomic::AtomicRef;
use qubit_atomic::atomic::primitive::AtomicBool;
use qubit_atomic::atomic::primitive::AtomicUsize;
use qubit_cas::CasAttemptFailureKind;
use qubit_cas::CasDecision;
use qubit_cas::CasError;
use qubit_cas::CasErrorKind;
use qubit_cas::CasEvent;
use qubit_cas::CasExecutionOutcome;
use qubit_cas::CasExecutionReport;
use qubit_cas::CasExecutor;
use qubit_cas::CasHooks;
use qubit_cas::CasLimitKind;
use qubit_cas::CasSuccess;
use qubit_cas::CasTermination;
use qubit_cas::CasTimeoutScope;
use tokio::runtime::Builder as RuntimeBuilder;
use tokio::test as async_test;
use tokio::time::advance;
use tokio::time::sleep;

type ExecutionResult = Result<CasSuccess<usize, usize>, CasError<usize, &'static str>>;

#[test]
fn test_async_paths_require_entered_tokio_runtime() {
    for path in 0..3 {
        let state = AtomicRef::from_value(7usize);
        let executor = CasExecutor::builder().build().expect("valid policy");
        let calls = AtomicUsize::new(0);
        let mut future = pin!(run_path(path, &executor, &state, |_| {
            calls.seq_cst().fetch_add(1);
            async { CasDecision::finish(17) }
        }));
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);

        let panic = catch_unwind(AssertUnwindSafe(|| {
            let _ = future.as_mut().poll(&mut context);
        }));

        assert!(panic.is_err(), "facade {path} must require an entered Tokio runtime");
        assert_eq!(calls.load_seq_cst(), 0, "facade {path} started operation");
        assert_eq!(*state.load(), 7, "facade {path} changed state");
    }
}

/// Runs a script through one of the three async facades.
async fn run_path<O, F>(
    path: u8,
    executor: &CasExecutor<usize, &'static str>,
    state: &AtomicRef<usize>,
    operation: O,
) -> (ExecutionResult, Option<CasExecutionReport>)
where
    O: Fn(Arc<usize>) -> F,
    F: Future<Output = CasDecision<usize, usize, &'static str>>,
{
    match path {
        0 => (executor.execute_async_result(state, operation).await, None),
        1 => {
            let (result, report) = executor.execute_async(state, operation).await.into_parts();
            (result, Some(report))
        }
        2 => {
            let (result, report) = executor
                .execute_async_with_hooks(state, operation, CasHooks::new().on_event(|_: &CasEvent| {}))
                .await
                .into_parts();
            (result, Some(report))
        }
        _ => panic!("invalid facade"),
    }
}

#[async_test]
async fn test_async_paths_agree_on_decisions() {
    for path in 0..3 {
        for scenario in 0..6 {
            let state = AtomicRef::from_value(0usize);
            let state_ref = &state;
            let counter = AtomicUsize::new(0);
            let counter_ref = &counter;
            let limit = if scenario == 5 { 3 } else { 2 };
            let executor = CasExecutor::builder()
                .max_attempts(limit)
                .build()
                .expect("valid policy");
            let (result, report) = run_path(path, &executor, &state, |current| async move {
                let attempt = counter_ref.seq_cst().fetch_add(1);
                match scenario {
                    0 => CasDecision::update(*current + 1, 17),
                    1 => CasDecision::finish(17),
                    2 => CasDecision::abort("stop"),
                    3 => CasDecision::retry("again"),
                    4 => {
                        state_ref.store(Arc::new(*current + 1));
                        CasDecision::update(*current + 1, 0)
                    }
                    _ => match attempt {
                        0 => {
                            state_ref.store(Arc::new(7));
                            CasDecision::update(1, 0)
                        }
                        1 => CasDecision::retry("again"),
                        _ => CasDecision::finish(17),
                    },
                }
            })
            .await;
            if matches!(scenario, 0 | 1 | 5) {
                let ok = result.expect("successful script");
                assert_eq!(*ok.output(), 17);
                assert_eq!(ok.is_updated(), scenario == 0);
                assert_eq!(ok.attempts(), if scenario == 5 { 3 } else { 1 });
                assert_eq!(
                    **ok.current(),
                    match scenario {
                        0 => 1,
                        5 => 7,
                        _ => 0,
                    }
                );
                if let Some(report) = report {
                    assert_eq!(report.attempts_total(), ok.attempts());
                    assert_eq!(report.conflicts(), u32::from(scenario == 5));
                    assert_eq!(report.retry_errors(), u32::from(scenario == 5));
                }
            } else {
                let error = result.expect_err("failure script");
                assert_eq!(
                    error.kind(),
                    match scenario {
                        2 => CasErrorKind::Abort,
                        3 => CasErrorKind::RetryExhausted,
                        _ => CasErrorKind::ConflictExhausted,
                    }
                );
                assert_eq!(error.attempts(), if scenario == 2 { 1 } else { 2 });
                assert_eq!(
                    error.termination(),
                    if scenario == 2 {
                        CasTermination::Aborted
                    } else {
                        CasTermination::LimitExceeded(CasLimitKind::Attempts)
                    }
                );
                assert_eq!(
                    error.error().copied(),
                    match scenario {
                        2 => Some("stop"),
                        3 => Some("again"),
                        _ => None,
                    }
                );
                assert_eq!(**error.current().expect("snapshot"), if scenario == 4 { 2 } else { 0 });
            }
        }
    }
}

#[async_test(start_paused = true)]
async fn test_attempt_timeout_action_and_retained_snapshot() {
    for path in 0..3 {
        for retry in [false, true] {
            let state = AtomicRef::from_value(7usize);
            let builder = CasExecutor::builder()
                .max_attempts(2)
                .attempt_timeout(Some(Duration::from_millis(10)));
            let executor = if retry {
                builder.retry_on_timeout()
            } else {
                builder.abort_on_timeout()
            }
            .build()
            .expect("valid timeouts");
            let execution = run_path(path, &executor, &state, |_| async { pending().await });
            let (result, report) = tokio::time::timeout(Duration::from_secs(5), execution)
                .await
                .unwrap_or_else(|_| panic!("async facade {path}, Attempt scope, retry={retry}, pending operation exceeded the outer wait bound"));
            let error = result.expect_err("pending operation times out");
            assert_eq!(error.kind(), CasErrorKind::AttemptTimeout);
            assert_eq!(error.attempts(), if retry { 2 } else { 1 });
            assert_eq!(
                error.termination(),
                if retry {
                    CasTermination::LimitExceeded(CasLimitKind::Attempts)
                } else {
                    CasTermination::TimedOut(CasTimeoutScope::Attempt)
                }
            );
            assert_eq!(**error.current().expect("original snapshot"), 7);
            assert_eq!(*state.load(), 7);
            if let Some(report) = report {
                assert_eq!(report.timeouts(), error.attempts());
            }
        }
    }
}

#[async_test(start_paused = true)]
async fn test_retried_timeout_snapshot_tracks_last_attempt_and_report() {
    for path in 0..2 {
        let state = AtomicRef::from_value(1usize);
        let a = state.load();
        let b = Arc::new(2usize);
        let c = Arc::new(3usize);
        let state_ref = &state;
        let b_for_operation = Arc::clone(&b);
        let c_for_operation = Arc::clone(&c);
        let calls = AtomicUsize::new(0);
        let calls_ref = &calls;
        let snapshots = std::sync::Mutex::new(Vec::new());
        let snapshots_ref = &snapshots;
        let executor = CasExecutor::builder()
            .max_attempts(2)
            .attempt_timeout(Some(Duration::from_millis(10)))
            .retry_on_timeout()
            .build()
            .expect("valid retrying timeout policy");
        let execution = run_path(path, &executor, &state, move |current| {
            let attempt = calls_ref.seq_cst().fetch_add(1);
            let state = state_ref;
            let b = Arc::clone(&b_for_operation);
            let c = Arc::clone(&c_for_operation);
            snapshots_ref.lock().expect("snapshot log").push(current);
            async move {
                state.store(if attempt == 0 { b } else { c });
                pending::<CasDecision<usize, usize, &'static str>>().await
            }
        });
        tokio::pin!(execution);
        for _ in 0..32 {
            if calls.load_seq_cst() >= 1 {
                break;
            }
            tokio::select! {
                biased;
                result = &mut execution => panic!("attempt should remain pending, got {result:?}"),
                _ = tokio::task::yield_now() => {}
            }
        }
        assert!(calls.load_seq_cst() >= 1, "first attempt did not start after 32 polls");
        assert!(Arc::ptr_eq(&snapshots.lock().expect("snapshot log")[0], &a));
        assert!(Arc::ptr_eq(&state.load(), &b));
        advance(Duration::from_millis(10)).await;
        for _ in 0..32 {
            if calls.load_seq_cst() >= 2 {
                break;
            }
            tokio::select! {
                biased;
                result = &mut execution => panic!("retry should remain pending, got {result:?}"),
                _ = tokio::task::yield_now() => {}
            }
        }
        assert!(calls.load_seq_cst() >= 2, "second attempt did not start after 32 polls");
        assert!(Arc::ptr_eq(&snapshots.lock().expect("snapshot log")[1], &b));
        assert!(Arc::ptr_eq(&state.load(), &c));
        advance(Duration::from_millis(10)).await;
        let mut completed = None;
        for _ in 0..32 {
            tokio::select! {
                biased;
                result = &mut execution => {
                    completed = Some(result);
                    break;
                }
                _ = tokio::task::yield_now() => {}
            }
        }
        let (result, report) = completed.expect("execution did not finish after the second deadline within 32 polls");
        let error = result.expect_err("both attempts time out");
        assert_eq!(error.kind(), CasErrorKind::AttemptTimeout);
        assert_eq!(error.attempts(), 2);
        assert!(Arc::ptr_eq(error.current().expect("last timeout snapshot"), &b));
        assert!(Arc::ptr_eq(&state.load(), &c));
        assert_eq!(calls.load_seq_cst(), 2);
        if let Some(report) = report {
            assert_eq!(report.attempts_total(), 2);
            assert_eq!(report.timeouts(), 2);
        }
        assert_eq!(*a, 1);
    }
}

#[test]
fn test_timer_failure_public_entries_preserve_phase_context() {
    for path in 0..2 {
        let runtime = RuntimeBuilder::new_current_thread()
            .build()
            .expect("runtime without time driver");

        let state = AtomicRef::from_value(7usize);
        let calls = AtomicUsize::new(0);
        let calls_ref = &calls;
        let executor = CasExecutor::builder()
            .max_attempts(2)
            .attempt_timeout(Some(Duration::from_secs(3600)))
            .fixed_delay(Duration::from_millis(10))
            .build()
            .expect("valid timeout and backoff");
        let (result, report) = runtime.block_on(run_path(path, &executor, &state, |_| {
            calls_ref.seq_cst().fetch_add(1);
            async { CasDecision::finish(17) }
        }));
        let error = result.expect_err("attempt timer registration fails");
        assert_eq!(error.kind(), CasErrorKind::RetryInfrastructure);
        assert_eq!(error.termination(), CasTermination::RetryInfrastructure);
        assert_eq!(error.attempts(), 0);
        assert!(error.current().is_none());
        assert_eq!(calls.load_seq_cst(), 0);
        assert_eq!(*state.load(), 7);
        let diagnostic = error.diagnostic().expect("timer diagnostic");
        assert_eq!(diagnostic.kind(), qubit_cas::CasDiagnosticKind::Timer);
        if let Some(report) = report {
            assert_eq!(report.attempts_total(), 0);
            assert_eq!(report.timeouts(), 0);
            assert_eq!(report.outcome(), CasExecutionOutcome::ErrorRetryInfrastructure);
        }

        let state = AtomicRef::from_value(11usize);
        let original = state.load();
        let calls = AtomicUsize::new(0);
        let calls_ref = &calls;
        let executor = CasExecutor::builder()
            .max_attempts(2)
            .fixed_delay(Duration::from_millis(10))
            .build()
            .expect("valid nonzero backoff");
        let (result, report) = runtime.block_on(run_path(path, &executor, &state, |_| {
            calls_ref.seq_cst().fetch_add(1);
            async { CasDecision::retry("original failure") }
        }));
        let error = result.expect_err("backoff timer registration fails");
        assert_eq!(error.kind(), CasErrorKind::RetryInfrastructure);
        assert_eq!(error.termination(), CasTermination::RetryInfrastructure);
        assert_eq!(error.attempts(), 1);
        assert_eq!(error.error().copied(), Some("original failure"));
        assert!(Arc::ptr_eq(error.current().expect("original snapshot"), &original));
        assert_eq!(calls.load_seq_cst(), 1);
        assert!(Arc::ptr_eq(&state.load(), &original));
        let diagnostic = error.diagnostic().expect("timer diagnostic");
        assert_eq!(diagnostic.kind(), qubit_cas::CasDiagnosticKind::Timer);
        if let Some(report) = report {
            assert_eq!(report.attempts_total(), 1);
            assert_eq!(report.retry_errors(), 1);
            assert_eq!(report.timeouts(), 0);
            assert_eq!(report.outcome(), CasExecutionOutcome::ErrorRetryInfrastructure);
        }
    }
}

#[async_test(start_paused = true)]
async fn test_flow_timeout_during_attempt_and_backoff_preserves_precedence() {
    for path in 0..3 {
        for in_backoff in [false, true] {
            for with_attempt_timeout in [false, true] {
                let state = AtomicRef::from_value(7usize);
                let mut builder = CasExecutor::builder()
                    .max_attempts(3)
                    .flow_timeout(Some(Duration::from_millis(10)))
                    .fixed_delay(Duration::from_secs(1));
                if with_attempt_timeout {
                    builder = builder.attempt_timeout(Some(Duration::from_secs(1)));
                }
                let executor = builder.build().expect("valid timeouts");
                let execution = run_path(path, &executor, &state, |_| async move {
                    if in_backoff {
                        CasDecision::retry("before backoff")
                    } else {
                        pending().await
                    }
                });
                let (result, report) = tokio::time::timeout(Duration::from_secs(5), execution)
                    .await
                    .unwrap_or_else(|_| panic!("async facade {path}, Flow scope, in_backoff={in_backoff}, with_attempt_timeout={with_attempt_timeout} exceeded the outer wait bound"));
                let error = result.expect_err("flow deadline");
                assert_eq!(error.kind(), CasErrorKind::FlowTimeout);
                assert_eq!(error.termination(), CasTermination::TimedOut(CasTimeoutScope::Flow));
                assert_eq!(error.attempts(), 1);
                assert_eq!(**error.current().expect("retained snapshot"), 7);
                assert_eq!(
                    error.error().copied(),
                    if in_backoff { Some("before backoff") } else { None }
                );
                assert_eq!(*state.load(), 7);
                if let Some(report) = report {
                    assert_eq!(report.attempts_total(), 1);
                    assert_eq!(report.timeouts(), u32::from(!in_backoff));
                }
            }
        }
    }
}

#[async_test(start_paused = true)]
async fn test_flow_timeout_after_retry_replaces_last_failure() {
    for path in 0..3 {
        let state = AtomicRef::from_value(1usize);
        let a = state.load();
        let b = Arc::new(2usize);
        let c = Arc::new(3usize);
        assert!(!Arc::ptr_eq(&a, &b));
        assert!(!Arc::ptr_eq(&b, &c));
        assert!(!Arc::ptr_eq(&a, &c));
        let state_ref = &state;
        let b_for_operation = Arc::clone(&b);
        let c_for_operation = Arc::clone(&c);
        let calls = AtomicUsize::new(0);
        let calls_ref = &calls;
        let snapshots = std::sync::Mutex::new(Vec::new());
        let snapshots_ref = &snapshots;
        let executor = CasExecutor::builder()
            .max_attempts(2)
            .no_delay()
            .flow_timeout(Some(Duration::from_millis(10)))
            .build()
            .expect("valid flow timeout policy");
        let execution = run_path(path, &executor, &state, move |current| {
            let attempt = calls_ref.seq_cst().fetch_add(1);
            let state = state_ref;
            let b = Arc::clone(&b_for_operation);
            let c = Arc::clone(&c_for_operation);
            snapshots_ref
                .lock()
                .expect("snapshot log")
                .push(Arc::clone(&current));
            async move {
                if attempt == 0 {
                    state.store(b);
                    CasDecision::retry("business retry")
                } else {
                    state.store(c);
                    pending::<CasDecision<usize, usize, &'static str>>().await
                }
            }
        });
        let (result, report) = tokio::time::timeout(Duration::from_secs(5), execution)
            .await
            .unwrap_or_else(|_| {
                panic!("async facade {path}, Flow scope, exceeded the outer wait bound")
            });

        let error = result.expect_err("flow deadline during the second attempt");
        assert_eq!(error.kind(), CasErrorKind::FlowTimeout);
        assert_eq!(error.termination(), CasTermination::TimedOut(CasTimeoutScope::Flow));
        assert_eq!(error.attempts(), 2);
        assert_eq!(
            error.last_failure().expect("last attempt failure").kind(),
            CasAttemptFailureKind::Timeout
        );
        assert!(error.error().is_none());
        assert!(Arc::ptr_eq(error.current().expect("retained snapshot"), &b));
        assert!(Arc::ptr_eq(&state.load(), &c));
        let snapshots = snapshots.lock().expect("snapshot log");
        assert_eq!(calls.load_seq_cst(), 2, "facade {path} must run both attempts");
        assert_eq!(snapshots.len(), 2);
        assert!(Arc::ptr_eq(&snapshots[0], &a));
        assert!(Arc::ptr_eq(&snapshots[1], &b));
        if let Some(report) = report {
            assert_eq!(report.attempts_total(), 2);
            assert_eq!(report.retry_errors(), 1);
            assert_eq!(report.timeouts(), 1);
        }
    }
}

#[async_test(start_paused = true)]
async fn test_ready_update_wins_when_timeout_is_also_ready() {
    for path in 0..3 {
        for flow in [false, true] {
            for operation_ms in [10, 20] {
                let state = AtomicRef::from_value(0usize);
                let builder = CasExecutor::<usize, &'static str>::builder().max_attempts(1).no_delay();
                let executor = if flow {
                    builder.flow_timeout(Some(Duration::from_millis(10)))
                } else {
                    builder.attempt_timeout(Some(Duration::from_millis(10)))
                }
                .build()
                .expect("valid timeout");
                let mut execution = Box::pin(run_path(path, &executor, &state, |current| async move {
                    sleep(Duration::from_millis(operation_ms)).await;
                    CasDecision::update(*current + 1, *current)
                }));
                poll_fn(|cx| {
                    assert!(execution.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                assert_eq!(*state.load(), 0);
                advance(Duration::from_millis(30)).await;
                let (result, report) = execution.await;
                let success = result.expect("ready operation wins the same-poll selection");
                assert!(success.is_updated());
                assert_eq!(success.attempts(), 1);
                assert_eq!(**success.previous().expect("update has previous"), 0);
                assert_eq!(**success.current(), 1);
                assert_eq!(*success.output(), 0);
                assert!(Arc::ptr_eq(success.current(), &state.load()));
                if let Some(report) = report {
                    assert_eq!(report.attempts_total(), 1);
                    assert_eq!(report.timeouts(), 0);
                    assert_eq!(report.conflicts(), 0);
                    assert_eq!(report.outcome(), CasExecutionOutcome::SuccessUpdated);
                    assert!(report.listener_failures().is_empty());
                }
            }
        }
    }
}

#[async_test(start_paused = true)]
async fn test_zero_flow_timeout_does_not_start_operation() {
    for path in 0..3 {
        let state = AtomicRef::from_value(7usize);
        let original = state.load();
        let calls = AtomicUsize::new(0);
        let calls_ref = &calls;
        let executor = CasExecutor::<usize, &'static str>::builder()
            .flow_timeout(Some(Duration::ZERO))
            .build()
            .expect("zero deadline");
        let (result, report, events) = match path {
            0 => (
                executor
                    .execute_async_result(&state, |_| {
                        calls_ref.seq_cst().fetch_add(1);
                        async {
                            if std::hint::black_box(false) {
                                CasDecision::finish(17)
                            } else {
                                panic!("operation future must not be polled")
                            }
                        }
                    })
                    .await,
                None,
                None,
            ),
            1 => {
                let outcome = executor
                    .execute_async(&state, |_| {
                        calls_ref.seq_cst().fetch_add(1);
                        async {
                            if std::hint::black_box(false) {
                                CasDecision::finish(17)
                            } else {
                                panic!("operation future must not be polled")
                            }
                        }
                    })
                    .await;
                let (result, report) = outcome.into_parts();
                (result, Some(report), None)
            }
            _ => {
                let events = Arc::new(std::sync::Mutex::new(Vec::new()));
                let observed = Arc::clone(&events);
                let hooks = CasHooks::new().on_event(move |event: &CasEvent| {
                    observed.lock().expect("event log").push(match event {
                        CasEvent::ExecutionStarted { .. } => "started",
                        CasEvent::ExecutionFinished { .. } => "finished",
                        CasEvent::AttemptFailed { .. } => "failed",
                        CasEvent::RetryScheduled { .. } => "scheduled",
                    });
                });
                let outcome = executor
                    .execute_async_with_hooks(
                        &state,
                        |_| {
                            calls_ref.seq_cst().fetch_add(1);
                            async {
                                if std::hint::black_box(false) {
                                    CasDecision::finish(17)
                                } else {
                                    panic!("operation future must not be polled")
                                }
                            }
                        },
                        hooks,
                    )
                    .await;
                let (result, report) = outcome.into_parts();
                (result, Some(report), Some(events))
            }
        };
        let error = result.expect_err("zero flow budget");
        assert_eq!(error.kind(), CasErrorKind::FlowTimeout);
        assert_eq!(error.termination(), CasTermination::TimedOut(CasTimeoutScope::Flow));
        assert_eq!(error.attempts(), 0);
        assert!(error.current().is_none());
        assert_eq!(
            calls.load_seq_cst(),
            0,
            "facade {path} must not call the operation factory"
        );
        assert!(Arc::ptr_eq(&state.load(), &original));
        if let Some(report) = report {
            assert_eq!(report.attempts_total(), 0);
            assert_eq!(report.timeouts(), 0);
            assert_eq!(report.outcome(), CasExecutionOutcome::ErrorFlowTimeout);
        }
        if let Some(events) = events {
            assert_eq!(*events.lock().expect("event log"), vec!["started", "finished"]);
        }
    }
}

#[async_test(start_paused = true)]
async fn test_zero_attempt_timeout_does_not_start_operation() {
    for path in 0..3 {
        let state = AtomicRef::from_value(7usize);
        let original = state.load();
        let calls = AtomicUsize::new(0);
        let calls_ref = &calls;
        let executor = CasExecutor::<usize, &'static str>::builder()
            .max_attempts(2)
            .attempt_timeout(Some(Duration::ZERO))
            .retry_on_timeout()
            .build()
            .expect("zero attempt deadline");
        let (result, report, events) = match path {
            0 => (
                executor
                    .execute_async_result(&state, |_| {
                        calls_ref.seq_cst().fetch_add(1);
                        async {
                            if std::hint::black_box(false) {
                                CasDecision::finish(17)
                            } else {
                                panic!("operation future must not be polled")
                            }
                        }
                    })
                    .await,
                None,
                None,
            ),
            1 => {
                let outcome = executor
                    .execute_async(&state, |_| {
                        calls_ref.seq_cst().fetch_add(1);
                        async {
                            if std::hint::black_box(false) {
                                CasDecision::finish(17)
                            } else {
                                panic!("operation future must not be polled")
                            }
                        }
                    })
                    .await;
                let (result, report) = outcome.into_parts();
                (result, Some(report), None)
            }
            _ => {
                let events = Arc::new(std::sync::Mutex::new(Vec::new()));
                let observed = Arc::clone(&events);
                let hooks = CasHooks::new().on_event(move |event: &CasEvent| {
                    observed.lock().expect("event log").push(match event {
                        CasEvent::ExecutionStarted { .. } => "started",
                        CasEvent::ExecutionFinished { .. } => "finished",
                        CasEvent::AttemptFailed { .. } => "failed",
                        CasEvent::RetryScheduled { .. } => "scheduled",
                    });
                });
                let outcome = executor
                    .execute_async_with_hooks(
                        &state,
                        |_| {
                            calls_ref.seq_cst().fetch_add(1);
                            async {
                                if std::hint::black_box(false) {
                                    CasDecision::finish(17)
                                } else {
                                    panic!("operation future must not be polled")
                                }
                            }
                        },
                        hooks,
                    )
                    .await;
                let (result, report) = outcome.into_parts();
                (result, Some(report), Some(events))
            }
        };
        let error = result.expect_err("zero attempt budget");
        assert_eq!(error.kind(), CasErrorKind::AttemptTimeout);
        assert_eq!(error.termination(), CasTermination::TimedOut(CasTimeoutScope::Attempt));
        assert_eq!(error.attempts(), 0);
        assert!(error.current().is_none());
        assert_eq!(
            calls.load_seq_cst(),
            0,
            "facade {path} must not call the operation factory"
        );
        assert!(Arc::ptr_eq(&state.load(), &original));
        if let Some(report) = report {
            assert_eq!(report.attempts_total(), 0);
            assert_eq!(report.timeouts(), 0);
            assert_eq!(report.outcome(), CasExecutionOutcome::ErrorAttemptTimeout);
        }
        if let Some(events) = events {
            assert_eq!(*events.lock().expect("event log"), vec!["started", "finished"]);
        }
    }
}

#[async_test(start_paused = true)]
async fn test_async_soft_budgets_do_not_cancel_admitted_success() {
    for path in 0..3 {
        for operation_budget in [false, true] {
            for decision in 0..3 {
                let state = AtomicRef::from_value(0usize);
                let builder = CasExecutor::builder().max_attempts(3);
                let executor = if operation_budget {
                    builder.max_operation_elapsed(Some(Duration::from_millis(5)))
                } else {
                    builder.max_total_elapsed(Some(Duration::from_millis(5)))
                }
                .build()
                .expect("valid budget");
                let (result, _) = run_path(path, &executor, &state, |_| async move {
                    sleep(Duration::from_millis(10)).await;
                    match decision {
                        0 => CasDecision::finish(1),
                        1 => CasDecision::update(1, 1),
                        _ => CasDecision::retry("late"),
                    }
                })
                .await;
                if decision < 2 {
                    let ok = result.expect("admitted success remains successful");
                    assert_eq!(ok.attempts(), 1);
                    assert_eq!(ok.is_updated(), decision == 1);
                } else {
                    let error = result.expect_err("budget prevents retry");
                    assert_eq!(error.attempts(), 1);
                    assert_eq!(
                        error.kind(),
                        if operation_budget {
                            CasErrorKind::OperationBudgetExceeded
                        } else {
                            CasErrorKind::TotalBudgetExceeded
                        }
                    );
                }
            }
        }
    }
}

#[async_test(start_paused = true)]
async fn test_soft_total_budget_prevents_retry_after_backoff() {
    for path in 0..3 {
        let state = AtomicRef::from_value(0usize);
        let executor = CasExecutor::builder()
            .max_attempts(3)
            .max_total_elapsed(Some(Duration::from_millis(5)))
            .fixed_delay(Duration::from_millis(10))
            .build()
            .expect("valid budget");
        let (result, _) = run_path(path, &executor, &state, |_| async { CasDecision::retry("again") }).await;
        let error = result.expect_err("total budget prevents next attempt");
        assert_eq!(error.kind(), CasErrorKind::TotalBudgetExceeded);
        assert_eq!(error.attempts(), 1);
    }
}

/// Marks cancellation of an operation that was already polled.
struct CancelGuard<'a> {
    dropped: &'a AtomicBool,
}
impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        self.dropped.store_seq_cst(true);
    }
}

#[async_test]
async fn test_cancellation_drops_in_flight_operation_without_commit_or_finished_event() {
    for path in 0..3 {
        let state = AtomicRef::from_value(0usize);
        let executor = CasExecutor::builder().build().expect("valid policy");
        let dropped = AtomicBool::new(false);
        let finished = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&finished);
        let hooks = CasHooks::new().on_event(move |event: &CasEvent| {
            if matches!(event, CasEvent::ExecutionFinished { .. }) {
                seen.seq_cst().fetch_add(1);
            }
        });
        let operation = |_: Arc<usize>| async {
            let _guard = CancelGuard { dropped: &dropped };
            pending::<CasDecision<usize, usize, &'static str>>().await
        };
        let mut future = Box::pin(async {
            match path {
                0 => {
                    let _ = executor.execute_async_result(&state, operation).await;
                }
                1 => {
                    let _ = executor.execute_async(&state, operation).await;
                }
                _ => {
                    let _ = executor.execute_async_with_hooks(&state, operation, hooks).await;
                }
            }
        });
        poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        drop(future);
        assert!(dropped.load_seq_cst());
        assert_eq!(*state.load(), 0);
        assert_eq!(finished.load_seq_cst(), 0);
    }
}

/// Verifies that ordinary async operations remain transferable to a runtime
/// worker.
fn require_send<T: Send>(_: T) {}

#[test]
fn test_async_futures_remain_send() {
    let state = AtomicRef::from_value(0usize);
    let executor = CasExecutor::<usize, ()>::builder().build().expect("valid policy");
    require_send(executor.execute_async_result(&state, |_| async { CasDecision::finish(()) }));
    require_send(executor.execute_async(&state, |_| async { CasDecision::finish(()) }));
    require_send(executor.execute_async_with_hooks(&state, |_| async { CasDecision::finish(()) }, CasHooks::new()));
}

#[async_test]
async fn test_async_snapshot_is_loaded_when_future_is_polled() {
    let state = AtomicRef::from_value(0usize);
    let executor = CasExecutor::<usize, ()>::builder().build().expect("valid policy");
    let future = executor.execute_async_result(&state, |current| async move { CasDecision::finish(*current) });
    state.store(Arc::new(9));
    assert_eq!(*future.await.expect("finish").output(), 9);
}

#[test]
fn test_async_operation_panics_propagate() {
    let runtime = RuntimeBuilder::new_current_thread().build().expect("runtime");
    for path in 0..3 {
        for factory_panics in [true, false] {
            let state = AtomicRef::from_value(7usize);
            let original = state.load();
            let executor = CasExecutor::builder().build().expect("executor");
            let calls = AtomicUsize::new(0);
            let calls_ref = &calls;
            let panic = catch_unwind(AssertUnwindSafe(|| {
                runtime.block_on(run_path(path, &executor, &state, |_| {
                    calls_ref.seq_cst().fetch_add(1);
                    if factory_panics {
                        panic_any(String::from("factory-panic-payload"));
                    }
                    async {
                        if std::hint::black_box(false) {
                            CasDecision::finish(17)
                        } else {
                            panic_any(73_u32)
                        }
                    }
                }))
            }));
            let payload = panic.expect_err("operation panic must propagate");
            if factory_panics {
                assert_eq!(
                    payload.downcast_ref::<String>().map(String::as_str),
                    Some("factory-panic-payload")
                );
            } else {
                assert_eq!(payload.downcast_ref::<u32>(), Some(&73));
            }
            assert_eq!(calls.load_seq_cst(), 1);
            assert!(Arc::ptr_eq(&state.load(), &original));
        }
    }
    for factory_panics in [true, false] {
        let state = AtomicRef::from_value(7usize);
        let original = state.load();
        let executor = CasExecutor::<usize, &'static str>::builder().build().expect("executor");
        let calls = AtomicUsize::new(0);
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = Arc::clone(&events);
        let hooks = CasHooks::new().on_event(move |event: &CasEvent| {
            observed.lock().expect("event log").push(match event {
                CasEvent::ExecutionStarted { .. } => "started",
                CasEvent::ExecutionFinished { .. } => "finished",
                CasEvent::AttemptFailed { .. } => "failed",
                CasEvent::RetryScheduled { .. } => "scheduled",
            });
        });
        let panic = catch_unwind(AssertUnwindSafe(|| {
            runtime.block_on(executor.execute_async_with_hooks(
                &state,
                |_| {
                    calls.seq_cst().fetch_add(1);
                    if factory_panics {
                        panic_any(String::from("hooked-factory-panic-payload"));
                    }
                    async {
                        if std::hint::black_box(false) {
                            CasDecision::finish(17)
                        } else {
                            panic_any(String::from("hooked-operation-panic"))
                        }
                    }
                },
                hooks,
            ))
        }));
        let payload = panic.expect_err("hooked operation panic must propagate");
        assert_eq!(
            payload.downcast_ref::<String>().map(String::as_str),
            Some(if factory_panics {
                "hooked-factory-panic-payload"
            } else {
                "hooked-operation-panic"
            })
        );
        assert_eq!(calls.load_seq_cst(), 1);
        assert!(Arc::ptr_eq(&state.load(), &original));
        assert_eq!(*events.lock().expect("event log"), vec!["started"]);
    }
}

#[async_test(start_paused = true)]
async fn test_timeout_reports_attempt_snapshot_after_external_write() {
    for path in 0..3 {
        let state = AtomicRef::from_value(7usize);
        let executor = CasExecutor::builder()
            .attempt_timeout(Some(Duration::from_millis(10)))
            .abort_on_timeout()
            .build()
            .expect("executor");
        let execution = run_path(path, &executor, &state, |_| async {
            state.store(Arc::new(9));
            pending().await
        });
        let (result, _) = tokio::time::timeout(Duration::from_secs(5), execution)
            .await
            .unwrap_or_else(|_| {
                panic!("async facade {path}, Attempt scope, pending operation exceeded the outer wait bound")
            });
        let error = result.expect_err("deadline");
        assert_eq!(error.kind(), CasErrorKind::AttemptTimeout);
        assert_eq!(**error.current().expect("attempt snapshot"), 7);
        assert_eq!(*state.load(), 9);
    }
}

#[async_test]
async fn test_async_zero_operation_budget_does_not_start_operation() {
    for path in 0..3 {
        let state = AtomicRef::from_value(0usize);
        let original = state.load();
        let calls = AtomicUsize::new(0);
        let calls_ref = &calls;
        let executor = CasExecutor::<usize, &'static str>::builder()
            .max_operation_elapsed(Some(Duration::ZERO))
            .build()
            .expect("zero operation budget prohibits admission");
        let execution = run_path(path, &executor, &state, move |_| {
            calls_ref.seq_cst().fetch_add(1);
            async { CasDecision::finish(1) }
        });
        assert_eq!(calls.load_seq_cst(), 0, "facade {path} created the operation future");
        let (result, report) = execution.await;
        let error = result.expect_err("zero operation budget stops before the first attempt");
        assert_eq!(calls.load_seq_cst(), 0, "facade {path} invoked the operation");
        assert_eq!(error.kind(), CasErrorKind::OperationBudgetExceeded);
        assert_eq!(
            error.termination(),
            CasTermination::LimitExceeded(CasLimitKind::OperationElapsed)
        );
        assert_eq!(error.attempts(), 0);
        assert!(error.current().is_none());
        assert!(error.error().is_none());
        assert!(Arc::ptr_eq(&state.load(), &original));
        if let Some(report) = report {
            assert_eq!(report.attempts_total(), 0);
            assert_eq!(report.outcome(), CasExecutionOutcome::ErrorOperationBudgetExceeded);
        }
    }
}

#[async_test]
async fn test_async_identity_contract() {
    for path in 0..3 {
        for restore_original in [false, true] {
            let state = AtomicRef::from_value(3usize);
            let original = state.load();
            let replacement = Arc::new(3usize);
            let calls = AtomicUsize::new(0);
            let executor = CasExecutor::builder()
                .max_attempts(1)
                .no_delay()
                .build()
                .expect("valid policy");
            let state_ref = &state;
            let original_ref = &original;
            let replacement_ref = &replacement;
            let calls_ref = &calls;
            let (result, report) = run_path(path, &executor, &state, |current| async move {
                calls_ref.seq_cst().fetch_add(1);
                if restore_original {
                    state_ref.store(Arc::new(9));
                    state_ref.store(Arc::clone(original_ref));
                } else {
                    state_ref.store(Arc::clone(replacement_ref));
                }
                CasDecision::update(*current + 1, 17)
            })
            .await;
            assert_eq!(calls.load_seq_cst(), 1);
            if restore_original {
                let success = result.expect("restored allocation admits CAS");
                assert!(Arc::ptr_eq(success.previous().expect("update"), &original));
                assert!(Arc::ptr_eq(success.current(), &state.load()));
                assert_eq!(**success.current(), 4);
                assert_eq!(*success.output(), 17);
            } else {
                let error = result.expect_err("equal values have different identities");
                assert_eq!(error.kind(), CasErrorKind::ConflictExhausted);
                assert_eq!(error.attempts(), 1);
                assert!(Arc::ptr_eq(error.current().expect("conflict snapshot"), &replacement));
                assert!(Arc::ptr_eq(&state.load(), &replacement));
                assert_eq!(*state.load(), 3);
            }
            if let Some(report) = report {
                assert_eq!(report.attempts_total(), 1);
                assert_eq!(report.conflicts(), u32::from(!restore_original));
                assert_eq!(report.retry_errors(), 0);
            }
        }
    }
}
