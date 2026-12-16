// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Observation failures must not change the committed business outcome.

use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::panic::panic_any;
use std::sync::Arc;
use std::sync::Mutex;

use qubit_atomic::AtomicRef;
use qubit_atomic::atomic::primitive::AtomicUsize;
use qubit_cas::CasAlert;
use qubit_cas::CasDecision;
use qubit_cas::CasEvent;
use qubit_cas::CasExecutionOutcome;
use qubit_cas::CasExecutor;
use qubit_cas::CasHooks;
use qubit_cas::CasListenerKind;
use qubit_cas::ContentionThresholds;

/// Classifies events for targeted panic injection.
#[must_use]
#[inline]
fn event_kind(event: &CasEvent) -> CasListenerKind {
    match event {
        CasEvent::ExecutionStarted { .. } => CasListenerKind::ExecutionStarted,
        CasEvent::AttemptFailed { .. } => CasListenerKind::AttemptFailed,
        CasEvent::RetryScheduled { .. } => CasListenerKind::RetryScheduled,
        CasEvent::ExecutionFinished { .. } => CasListenerKind::ExecutionFinished,
    }
}

/// A listener panic payload whose cleanup raises a second panic payload.
#[derive(Debug)]
struct PanicOnDropPayload {
    drops: Arc<AtomicUsize>,
    second_drops: Arc<AtomicUsize>,
}

impl Drop for PanicOnDropPayload {
    fn drop(&mut self) {
        self.drops.fetch_add(1);
        panic_any(SecondPanicOnDropPayload {
            drops: Arc::clone(&self.second_drops),
        });
    }
}

/// A second panic payload whose cleanup also panics.
#[derive(Debug)]
struct SecondPanicOnDropPayload {
    drops: Arc<AtomicUsize>,
}

impl Drop for SecondPanicOnDropPayload {
    fn drop(&mut self) {
        self.drops.fetch_add(1);
        panic!("second listener panic payload dropped");
    }
}

/// A hook capture whose destructor marks the public-call boundary with a panic.
struct PanicOnDropCapture;

impl Drop for PanicOnDropCapture {
    fn drop(&mut self) {
        panic!("owned hook capture destructor failed");
    }
}

#[test]
fn test_each_listener_panic_is_retained_without_changing_success() {
    for kind in [
        CasListenerKind::ExecutionStarted,
        CasListenerKind::AttemptFailed,
        CasListenerKind::RetryScheduled,
        CasListenerKind::ExecutionFinished,
        CasListenerKind::ContentionAlert,
    ] {
        let state = AtomicRef::from_value(0usize);
        let counter = AtomicUsize::new(0);
        let executor = CasExecutor::<usize, ()>::builder()
            .max_attempts(2)
            .build()
            .expect("valid policy");
        let hooks = CasHooks::new()
            .on_event(move |event: &CasEvent| {
                if event_kind(event) == kind {
                    panic!("event failed");
                }
            })
            .on_contention_alert(ContentionThresholds::new(2, 1, 0.5), move |_: &CasAlert| {
                if kind == CasListenerKind::ContentionAlert {
                    panic!("alert failed");
                }
            });
        let outcome = executor.execute_with_hooks(
            &state,
            |current: &usize| {
                if counter.seq_cst().fetch_add(1) == 0 {
                    state.store(Arc::new(7));
                }
                CasDecision::update(*current + 1, ())
            },
            hooks,
        );
        assert!(
            outcome.result().is_ok(),
            "listener failure must preserve business success"
        );
        assert_eq!(*state.load(), 8);
        assert_eq!(outcome.report().conflicts(), 1);
        assert_eq!(outcome.report().listener_failures().len(), 1);
        assert_eq!(outcome.report().listener_failures()[0].kind(), kind);
    }
}

#[test]
fn test_all_listener_panics_preserve_order_and_finished_snapshot() {
    let state = AtomicRef::from_value(0usize);
    let counter = AtomicUsize::new(0);
    let finished_count = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&finished_count);
    let hooks = CasHooks::new().on_event(move |event: &CasEvent| {
        if let CasEvent::ExecutionFinished { report } = event {
            observed.store_seq_cst(report.listener_failures().len());
        }
        panic!("listener failed");
    });
    let outcome = CasExecutor::<usize, ()>::builder()
        .max_attempts(2)
        .build()
        .expect("valid policy")
        .execute_with_hooks(
            &state,
            |_: &usize| {
                if counter.seq_cst().fetch_add(1) == 0 {
                    CasDecision::retry(())
                } else {
                    CasDecision::finish(())
                }
            },
            hooks,
        );
    assert!(
        outcome.result().is_ok(),
        "listener failure must preserve business success"
    );
    assert_eq!(outcome.report().retry_errors(), 1);
    let kinds = outcome
        .report()
        .listener_failures()
        .iter()
        .map(|failure| failure.kind())
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        vec![
            CasListenerKind::ExecutionStarted,
            CasListenerKind::AttemptFailed,
            CasListenerKind::RetryScheduled,
            CasListenerKind::ExecutionFinished
        ]
    );
    assert_eq!(finished_count.load_seq_cst(), 3);
}

#[test]
fn test_operation_panic_propagates_and_listener_can_reenter() {
    let state = Arc::new(AtomicRef::from_value(0usize));
    let executor = CasExecutor::<usize, ()>::builder().build().expect("valid policy");
    let original = state.load();
    for path in 0..3 {
        let calls = AtomicUsize::new(0);
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = Arc::clone(&events);
        let hooks = CasHooks::new().on_event(move |event: &CasEvent| {
            observed.lock().expect("event log").push(event_kind(event));
        });
        let panic = catch_unwind(AssertUnwindSafe(|| match path {
            0 => {
                let _ = executor.execute_result(&state, |_: &usize| -> CasDecision<usize, (), ()> {
                    calls.fetch_add(1);
                    panic_any(String::from("sync-operation-panic"));
                });
            }
            1 => {
                let _ = executor.execute(&state, |_: &usize| -> CasDecision<usize, (), ()> {
                    calls.fetch_add(1);
                    panic_any(String::from("sync-operation-panic"));
                });
            }
            _ => {
                let _ = executor.execute_with_hooks(
                    &state,
                    |_: &usize| -> CasDecision<usize, (), ()> {
                        calls.fetch_add(1);
                        panic_any(String::from("sync-operation-panic"));
                    },
                    hooks,
                );
            }
        }));
        let payload = panic.expect_err("business operation panic must propagate");
        assert_eq!(
            payload.downcast_ref::<String>().map(String::as_str),
            Some("sync-operation-panic")
        );
        assert_eq!(calls.load_seq_cst(), 1);
        assert!(Arc::ptr_eq(&state.load(), &original));
        assert_eq!(
            *events.lock().expect("event log"),
            if path == 2 {
                vec![CasListenerKind::ExecutionStarted]
            } else {
                Vec::new()
            }
        );
    }
    assert_eq!(*state.load(), 0);
    let nested_executor = executor.clone();
    let nested_state = Arc::clone(&state);
    let started_count = Arc::new(AtomicUsize::new(0));
    let nested_succeeded = Arc::new(AtomicUsize::new(0));
    let started_observed = Arc::clone(&started_count);
    let nested_observed = Arc::clone(&nested_succeeded);
    let initial = state.load();
    let outer_calls = AtomicUsize::new(0);
    let hooks = CasHooks::new().on_event(move |event: &CasEvent| {
        if matches!(event, CasEvent::ExecutionStarted { .. }) {
            started_observed.fetch_add(1);
            let _nested_success = nested_executor
                .execute(&nested_state, |_: &usize| CasDecision::finish(()))
                .expect("nested execution");
            nested_observed.store(1);
        }
    });
    let outcome = executor.execute_with_hooks(
        &state,
        |_: &usize| {
            outer_calls.fetch_add(1);
            CasDecision::finish(())
        },
        hooks,
    );
    assert_eq!(started_count.load_seq_cst(), 1);
    assert_eq!(nested_succeeded.load_seq_cst(), 1);
    assert!(outcome.result().is_ok(), "outer execution must succeed");
    assert!(outcome.report().listener_failures().is_empty());
    assert_eq!(outer_calls.load_seq_cst(), 1);
    assert!(Arc::ptr_eq(
        outcome.result().as_ref().expect("outer success").current(),
        &initial
    ));
    assert!(Arc::ptr_eq(&state.load(), &initial));
}

#[cfg(panic = "unwind")]
#[test]
fn test_owned_hook_capture_drop_panic_propagates_after_sync_commit() {
    let state = AtomicRef::from_value(3usize);
    let invoked = Arc::new(AtomicUsize::new(0));
    let invoked_by_hook = Arc::clone(&invoked);
    let capture = PanicOnDropCapture;
    let hooks = CasHooks::new().on_event(move |event: &CasEvent| {
        let _capture = &capture;
        if matches!(event, CasEvent::ExecutionFinished { .. }) {
            invoked_by_hook.store(1);
        }
    });
    let executor = CasExecutor::<usize, ()>::builder().build().expect("executor");

    let panic = catch_unwind(AssertUnwindSafe(|| {
        executor.execute_with_hooks(&state, |current: &usize| CasDecision::update(*current + 1, ()), hooks)
    }))
    .expect_err("owned callback capture destructor panic must propagate");

    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"owned hook capture destructor failed")
    );
    assert_eq!(*state.load(), 4);
    assert_eq!(invoked.load_seq_cst(), 1);
}

#[cfg(all(panic = "unwind", feature = "tokio"))]
#[tokio::test]
async fn test_owned_hook_capture_drop_panic_propagates_after_async_commit() {
    let state = Arc::new(AtomicRef::from_value(3usize));
    let invoked = Arc::new(AtomicUsize::new(0));
    let invoked_by_hook = Arc::clone(&invoked);
    let capture = PanicOnDropCapture;
    let hooks = CasHooks::new().on_event(move |event: &CasEvent| {
        let _capture = &capture;
        if matches!(event, CasEvent::ExecutionFinished { .. }) {
            invoked_by_hook.store(1);
        }
    });
    let executor = CasExecutor::<usize, ()>::builder().build().expect("executor");
    let task_state = Arc::clone(&state);

    let task = tokio::spawn(async move {
        executor
            .execute_async_with_hooks(
                &task_state,
                |current: Arc<usize>| async move { CasDecision::update(*current + 1, ()) },
                hooks,
            )
            .await
    });
    let panic = task
        .await
        .expect_err("owned callback capture destructor panic must propagate");
    assert!(panic.is_panic());
    let panic = panic.into_panic();

    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"owned hook capture destructor failed")
    );
    assert_eq!(*state.load(), 4);
    assert_eq!(invoked.load_seq_cst(), 1);
}

#[cfg(all(panic = "unwind", feature = "tokio"))]
#[tokio::test]
async fn test_unpolled_async_future_drop_propagates_owned_hook_capture_panic() {
    let state = AtomicRef::from_value(3usize);
    let factory_calls = Arc::new(AtomicUsize::new(0));
    let listener_calls = Arc::new(AtomicUsize::new(0));
    let factory_calls_observed = Arc::clone(&factory_calls);
    let listener_calls_observed = Arc::clone(&listener_calls);
    let capture = PanicOnDropCapture;
    let hooks = CasHooks::new().on_event(move |_: &CasEvent| {
        let _capture = &capture;
        listener_calls_observed.fetch_add(1);
    });
    let executor = CasExecutor::<usize, ()>::builder().build().expect("executor");
    let future = executor.execute_async_with_hooks(
        &state,
        move |_: Arc<usize>| {
            factory_calls_observed.fetch_add(1);
            async { CasDecision::finish(()) }
        },
        hooks,
    );

    let panic = catch_unwind(AssertUnwindSafe(|| drop(future)));

    let panic = panic.expect_err("dropping the unpolled future must propagate the last capture drop");
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"owned hook capture destructor failed")
    );
    assert_eq!(factory_calls.load_seq_cst(), 0);
    assert_eq!(listener_calls.load_seq_cst(), 0);
    assert_eq!(*state.load(), 3);
}

#[test]
fn test_listener_owned_and_non_string_panics_remain_diagnostic_only() {
    for string_payload in [true, false] {
        let hooks = CasHooks::new().on_event(move |_: &CasEvent| {
            if string_payload {
                panic_any(String::from("owned listener panic"));
            } else {
                panic_any(17u32);
            }
        });
        let executor = CasExecutor::<usize, &'static str>::builder().build().expect("executor");
        let state = AtomicRef::from_value(3usize);
        let outcome = executor.execute_with_hooks(
            &state,
            |_: &usize| CasDecision::<usize, (), _>::abort("business"),
            hooks,
        );
        assert_eq!(outcome.report().aborts(), 1);
        assert_eq!(outcome.report().outcome(), CasExecutionOutcome::ErrorAbort);
        for failure in outcome.report().listener_failures() {
            let expected = if string_payload {
                "owned listener panic"
            } else {
                "non-string panic payload"
            };
            assert_eq!(failure.message(), expected);
            assert!(
                failure.to_string().contains(expected),
                "formatted listener failure must retain the panic diagnostic"
            );
        }
        assert_eq!(outcome.report().listener_failures().len(), 3);
        let failure = outcome
            .into_result()
            .expect_err("business abort")
            .into_last_failure()
            .expect("last failure");
        assert_eq!(failure.error(), Some(&"business"));
        assert_eq!(**failure.current(), 3);
    }
}

#[test]
fn test_execution_finished_payload_drop_panic_is_isolated() {
    let state = AtomicRef::from_value(3usize);
    let first_payload_drops = Arc::new(AtomicUsize::new(0));
    let second_payload_drops = Arc::new(AtomicUsize::new(0));
    let first_drops = Arc::clone(&first_payload_drops);
    let second_drops = Arc::clone(&second_payload_drops);
    let callback_report = Arc::new(Mutex::new(None));
    let observed_report = Arc::clone(&callback_report);
    let hooks = CasHooks::new().on_event(move |event: &CasEvent| {
        if let CasEvent::ExecutionFinished { report } = event {
            *observed_report.lock().expect("execution-finished report") =
                Some((report.started_at(), report.finished_at(), report.elapsed()));
            panic_any(PanicOnDropPayload {
                drops: Arc::clone(&first_drops),
                second_drops: Arc::clone(&second_drops),
            });
        }
    });
    let executor = CasExecutor::<usize, ()>::builder().build().expect("executor");
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        executor.execute_with_hooks(&state, |current: &usize| CasDecision::update(*current + 1, ()), hooks)
    }))
    .expect("execution-finished listener payload cleanup must be isolated");

    assert!(
        outcome.result().is_ok(),
        "listener failure must preserve business success"
    );
    assert_eq!(*state.load(), 4);
    assert_eq!(outcome.report().listener_failures().len(), 1);
    assert_eq!(
        outcome.report().listener_failures()[0].kind(),
        CasListenerKind::ExecutionFinished
    );
    assert_eq!(
        *callback_report.lock().expect("execution-finished report"),
        Some((
            outcome.report().started_at(),
            outcome.report().finished_at(),
            outcome.report().elapsed(),
        )),
        "execution-finished callback must observe the final report timestamps"
    );
    assert_eq!(first_payload_drops.load_seq_cst(), 1);
    assert_eq!(second_payload_drops.load_seq_cst(), 0);
}

#[test]
fn test_contention_alert_payload_drop_panic_is_isolated() {
    let state = AtomicRef::from_value(0usize);
    let counter = AtomicUsize::new(0);
    let first_payload_drops = Arc::new(AtomicUsize::new(0));
    let second_payload_drops = Arc::new(AtomicUsize::new(0));
    let first_drops = Arc::clone(&first_payload_drops);
    let second_drops = Arc::clone(&second_payload_drops);
    let callback_report = Arc::new(Mutex::new(None));
    let observed_report = Arc::clone(&callback_report);
    let hooks = CasHooks::new().on_contention_alert(ContentionThresholds::new(2, 1, 0.5), move |alert: &CasAlert| {
        let report = alert.report();
        *observed_report.lock().expect("contention-alert report") =
            Some((report.started_at(), report.finished_at(), report.elapsed()));
        panic_any(PanicOnDropPayload {
            drops: Arc::clone(&first_drops),
            second_drops: Arc::clone(&second_drops),
        })
    });
    let executor = CasExecutor::<usize, ()>::builder()
        .max_attempts(2)
        .build()
        .expect("executor");
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        executor.execute_with_hooks(
            &state,
            |current: &usize| {
                if counter.seq_cst().fetch_add(1) == 0 {
                    state.store(Arc::new(7));
                }
                CasDecision::update(*current + 1, ())
            },
            hooks,
        )
    }))
    .expect("contention-alert listener payload cleanup must be isolated");

    assert!(
        outcome.result().is_ok(),
        "listener failure must preserve business success"
    );
    assert_eq!(*state.load(), 8);
    assert_eq!(outcome.report().conflicts(), 1);
    assert_eq!(outcome.report().listener_failures().len(), 1);
    assert_eq!(
        outcome.report().listener_failures()[0].kind(),
        CasListenerKind::ContentionAlert
    );
    assert_eq!(
        *callback_report.lock().expect("contention-alert report"),
        Some((
            outcome.report().started_at(),
            outcome.report().finished_at(),
            outcome.report().elapsed(),
        )),
        "contention-alert callback must observe the final report timestamps"
    );
    assert_eq!(first_payload_drops.load_seq_cst(), 1);
    assert_eq!(second_payload_drops.load_seq_cst(), 0);
}
