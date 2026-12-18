//! Public startup API and application lifecycle regressions.
#![allow(clippy::unwrap_used, reason = "Test assertions fail immediately.")]

use dial9_sampling::{Sampling, SamplingStartup, SamplingStatus, StartupFailure, backend};
// Fault injection is covered by the sampler's unit tests.
#[allow(dead_code)]
#[path = "../src/test_store.rs"]
mod test_store;
use std::{
    cell::Cell,
    panic::{AssertUnwindSafe, catch_unwind},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use test_store::MemoryStore;
use tokio::sync::oneshot;

fn policy() -> Sampling {
    Sampling::builder()
        .num_target_profilers(1)
        .if_failed(StartupFailure::assume_population(1))
        .build()
}

#[rstest::rstest]
#[case(1)]
#[case(2)]
#[case(usize::MAX)]
#[tokio::test(start_paused = true)]
async fn memory_backend_lists_bounded_sorted_prefix_pages(#[case] page_size: usize) {
    use backend::{ListRequest, PutRequest, SamplingStore};
    let store = MemoryStore::new();
    let expected = ["pool/0", "pool/1", "pool/é", "pool/雪"];
    for key in ["outside/0"].into_iter().chain(expected.into_iter().rev()) {
        store
            .put(PutRequest::builder().key(key).body("member".into()).build())
            .await
            .unwrap();
    }
    let mut continuation = None;
    let mut keys = Vec::new();
    loop {
        let page = store
            .list_sorted_page(
                ListRequest::builder()
                    .prefix("pool/")
                    .page_size(page_size)
                    .maybe_continuation(continuation)
                    .build(),
            )
            .await
            .unwrap();
        assert!(page.objects().len() <= page_size);
        keys.extend(page.objects().iter().map(|item| item.key().to_owned()));
        continuation = page.continuation().cloned();
        if continuation.is_none() {
            break;
        }
    }
    assert_eq!(keys, expected);
}

#[tokio::test(start_paused = true)]
async fn memory_backend_rejects_zero_list_bound() {
    use backend::{ListRequest, SamplingStore, StoreErrorKind};
    let error = MemoryStore::new()
        .list_sorted_page(ListRequest::builder().prefix("pool/").page_size(0).build())
        .await
        .unwrap_err();
    assert!(matches!(error.kind(), StoreErrorKind::Unsupported { .. }));
}

struct SignalDrop(Option<oneshot::Sender<()>>);

impl Drop for SignalDrop {
    fn drop(&mut self) {
        if self.0.take().unwrap().send(()).is_err() {
            tracing::debug!("test observer dropped before sampler task ended");
        }
    }
}

fn assert_task_stopped(ended: oneshot::Receiver<()>) {
    let verifier = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    verifier
        .block_on(async { tokio::time::timeout(Duration::from_secs(5), ended).await })
        .unwrap()
        .unwrap();
}

#[test]
fn unused_startup_never_polls_factory() {
    let polled = Cell::new(false);
    let startup: SamplingStartup<_> = policy().with_storage(async {
        polled.set(true);
        Ok(MemoryStore::new())
    });
    assert!(!polled.get());
    drop(startup);
    assert!(!polled.get());
}

#[test]
fn application_owns_its_runtime_while_sampler_survives_status_drop() {
    let store = Arc::new(MemoryStore::new());
    let factory_polled = Rc::new(Cell::new(false));
    let (ping, request) = oneshot::channel();
    let (reply, pong) = oneshot::channel();
    let policy = policy();
    let value = String::from("borrowed result");
    let result = policy
        .with_storage(async {
            factory_polled.set(true);
            assert_eq!(
                tokio::runtime::Handle::current().runtime_flavor(),
                tokio::runtime::RuntimeFlavor::MultiThread
            );
            tokio::spawn(async move {
                request.await.unwrap();
                reply.send(()).unwrap();
            });
            // A timer and spawned future are driven by the sampler's runtime.
            tokio::time::sleep(Duration::ZERO).await;
            Ok(store.clone())
        })
        .start_application(|SamplingStatus { enabled, .. }| {
            assert!(enabled);
            assert!(factory_polled.get());
            assert!(tokio::runtime::Handle::try_current().is_err());
            let app = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            app.block_on(async {
                ping.send(()).unwrap();
                pong.await.unwrap();
            });
            drop(app);
            &value
        });
    assert!(std::ptr::eq(result, &value));
}

#[derive(Debug)]
enum Exit {
    Success,
    Error,
    Panic,
}

struct ApplicationTeardown<'a> {
    backend_alive: &'a AtomicBool,
    retained: &'a AtomicBool,
}
impl Drop for ApplicationTeardown<'_> {
    fn drop(&mut self) {
        self.retained
            .store(self.backend_alive.load(Ordering::SeqCst), Ordering::SeqCst);
    }
}

struct BackendTaskLifetime(Arc<AtomicBool>);
impl Drop for BackendTaskLifetime {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[rstest::rstest]
#[case(Exit::Success)]
#[case(Exit::Error)]
#[case(Exit::Panic)]
fn cleanup_follows_application_teardown_on_return_error_and_unwind(#[case] exit: Exit) {
    let store = Arc::new(MemoryStore::new());
    let policy = policy();
    let retained = AtomicBool::new(false);
    let backend_alive = Arc::new(AtomicBool::new(true));
    let value = Rc::new(String::from("borrowed error or result"));
    let (dropped, ended) = oneshot::channel();
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        policy
            .with_storage(async {
                let notice = SignalDrop(Some(dropped));
                let lifetime = BackendTaskLifetime(backend_alive.clone());
                tokio::spawn(async move {
                    let _notice = notice;
                    let _lifetime = lifetime;
                    std::future::pending::<()>().await;
                });
                Ok(store.clone())
            })
            .start_application(|status| {
                let SamplingStatus { enabled, .. } = status;
                assert!(enabled);
                let _recorder = {
                    let recorder = dial9_core::recorder::recorder(
                        dial9_core::buffer::MemoryBuffer::new(1 << 20).unwrap(),
                    )
                    .build();
                    status.register_recorder(&recorder);
                    recorder
                };
                let _teardown = ApplicationTeardown {
                    backend_alive: &backend_alive,
                    retained: &retained,
                };
                match exit {
                    Exit::Success => Ok(&value),
                    Exit::Error => Err(&value),
                    Exit::Panic => panic!("application panic"),
                }
            })
    }));
    match exit {
        Exit::Success => assert!(std::ptr::eq(outcome.unwrap().unwrap(), &value)),
        Exit::Error => assert!(std::ptr::eq(outcome.unwrap().unwrap_err(), &value)),
        Exit::Panic => assert!(outcome.is_err()),
    }
    assert!(retained.load(Ordering::SeqCst));
    assert_task_stopped(ended);
    assert!(!backend_alive.load(Ordering::SeqCst));
}

#[test]
fn returned_status_retains_no_runtime() {
    let store = Arc::new(MemoryStore::new());
    let (dropped, ended) = oneshot::channel();
    let status = policy()
        .with_storage(async {
            let notice = SignalDrop(Some(dropped));
            tokio::spawn(async move {
                let _notice = notice;
                std::future::pending::<()>().await;
            });
            Ok(store.clone())
        })
        .start_application(|status| status);
    assert!(status.enabled);
    assert_task_stopped(ended);
}

#[test]
fn registration_disables_returned_recorder_before_runtime_cleanup() {
    let store = Arc::new(MemoryStore::new());
    let recorder = policy()
        .with_storage(async { Ok(store.clone()) })
        .start_application(|status| {
            assert!(status.enabled);
            let recorder = dial9_core::recorder::recorder(
                dial9_core::buffer::MemoryBuffer::new(1 << 20).unwrap(),
            )
            .build();
            status.register_recorder(&recorder);
            drop(status);
            assert!(recorder.handle().is_enabled());
            recorder
        });
    assert!(!recorder.handle().is_enabled());
    recorder.graceful_shutdown(Duration::ZERO);
}

#[rstest::rstest]
#[case(false)]
#[case(true)]
fn registration_rejects_disabled_or_ended_invocation(#[case] ended: bool) {
    let recorder =
        dial9_core::recorder::recorder(dial9_core::buffer::MemoryBuffer::new(1 << 20).unwrap())
            .build();
    let sampling = policy();
    if ended {
        let status = sampling
            .with_storage(async { Ok(MemoryStore::new()) })
            .start_application(|status| status);
        assert!(status.enabled);
        status.register_recorder(&recorder);
    } else {
        Sampling::builder()
            .num_target_profilers(0)
            .if_failed(StartupFailure::disabled())
            .build()
            .with_storage(async { Ok(MemoryStore::new()) })
            .start_application(|status| {
                assert!(!status.enabled);
                status.register_recorder(&recorder);
                assert!(!recorder.handle().is_enabled());
            });
    }
    assert!(!recorder.handle().is_enabled());
}

#[test]
fn panicking_factory_shuts_down_its_spawned_tasks_without_starting_application() {
    let (dropped, ended) = oneshot::channel();
    let application_called = Cell::new(false);
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        policy()
            .with_storage(async {
                let signal = SignalDrop(Some(dropped));
                tokio::spawn(async move {
                    let _signal = signal;
                    std::future::pending::<()>().await;
                });
                panic!("factory panic");
                #[allow(unreachable_code)]
                Ok(MemoryStore::new())
            })
            .start_application(|_| application_called.set(true))
    }));
    assert!(outcome.is_err());
    assert!(!application_called.get());
    assert_task_stopped(ended);
}

#[tokio::test]
async fn entered_runtime_is_rejected_before_polling_or_application() {
    let factory_called = Cell::new(false);
    let application_called = Cell::new(false);
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        policy()
            .with_storage(async {
                factory_called.set(true);
                Ok(MemoryStore::new())
            })
            .start_application(|_| application_called.set(true))
    }));
    assert!(outcome.is_err());
    assert!(!factory_called.get());
    assert!(!application_called.get());
}

#[rstest::rstest]
#[case(StartupFailure::disabled(), false)]
#[case(StartupFailure::assume_population(1), true)]
fn backend_error_still_starts_application_with_fallback(
    #[case] fallback: StartupFailure,
    #[case] expected: bool,
) {
    let enabled = Sampling::builder()
        .num_target_profilers(1)
        .if_failed(fallback)
        .build()
        .with_storage(async { Err::<MemoryStore, _>(std::io::Error::other("backend failed")) })
        .start_application(|SamplingStatus { enabled, .. }| {
            assert!(tokio::runtime::Handle::try_current().is_err());
            enabled
        });
    assert_eq!(enabled, expected);
}

#[rstest::rstest]
#[case(StartupFailure::assume_population(1), true)]
#[case(StartupFailure::disabled(), false)]
fn fallback_recorder_controls_and_cleanup(#[case] failure: StartupFailure, #[case] enabled: bool) {
    let (status, recorder) = Sampling::builder()
        .num_target_profilers(1)
        .startup_timeout(Duration::ZERO)
        .if_failed(failure)
        .build()
        .with_storage(async {
            panic!("zero budget must not poll the backend");
            #[allow(unreachable_code)]
            Ok(MemoryStore::new())
        })
        .start_application(|status| {
            assert_eq!(status.enabled, enabled);
            let recorder = dial9_core::recorder::recorder(
                dial9_core::buffer::MemoryBuffer::new(1 << 20).unwrap(),
            )
            .build();
            status.register_recorder(&recorder);
            assert_eq!(recorder.handle().is_enabled(), enabled);
            recorder.enable();
            assert!(recorder.handle().is_enabled());
            (status, recorder)
        });
    assert_eq!(
        status.enabled, enabled,
        "the public startup choice is frozen"
    );
    assert!(!recorder.handle().is_enabled());
    recorder.enable();
    assert!(recorder.handle().is_enabled());
}

#[rstest::rstest]
#[case(false, "1")]
#[case(true, "0")]
fn registered_recorder_emits_evaluated_weight_and_existing_trace_metadata(
    #[case] after_cleanup: bool,
    #[case] expected_weight: &str,
) {
    #[derive(dial9::format::TraceEvent)]
    struct SamplingMarker {
        #[traceevent(timestamp)]
        timestamp_ns: u64,
    }

    let path = std::env::temp_dir().join(format!("sampling-public-{}.bin", ulid::Ulid::new()));
    let sealed = path.with_extension("0.bin");
    let recorder = Sampling::builder()
        .add_dimension("environment", "customer/prod")
        .num_target_profilers(1)
        .startup_timeout(Duration::ZERO)
        .if_failed(StartupFailure::assume_population(1))
        .build()
        .with_storage(async { Ok(MemoryStore::new()) })
        .start_application(|status| {
            let recorder = dial9_core::recorder::recorder(
                dial9_core::buffer::DiskBuffer::single_file(&path).unwrap(),
            )
            .segment_metadata([("boot_id".into(), "existing-boot-id".into())])
            .build();
            status.register_recorder(&recorder);
            status.register_recorder(&recorder);
            assert!(recorder.handle().is_enabled(), "registration is idempotent");
            recorder.handle().record_event(SamplingMarker {
                timestamp_ns: dial9_core::clock::clock_monotonic_ns(),
            });
            if after_cleanup {
                Some(recorder)
            } else {
                recorder.graceful_shutdown(Duration::ZERO);
                None
            }
        });
    if let Some(recorder) = recorder {
        recorder.graceful_shutdown(Duration::ZERO);
    }
    let bytes = std::fs::read(&sealed).unwrap();
    std::fs::remove_file(sealed).unwrap();
    let mut metadata = std::collections::HashMap::new();
    let mut clock_syncs = 0;
    dial9::format::Decoder::new(&bytes)
        .unwrap()
        .for_each_event(|event| {
            if event.name == "SegmentMetadataEvent"
                && let Some(dial9::format::types::FieldValueRef::StringMap(entries)) =
                    event.fields.first()
            {
                metadata.extend(
                    entries
                        .iter()
                        .map(|(key, value)| (key.to_owned(), value.to_owned())),
                );
            } else if event.name == "ClockSyncEvent" {
                clock_syncs += 1;
            }
        })
        .unwrap();
    assert_eq!(metadata["dial9.sampling.weight"], expected_weight);
    assert_eq!(
        metadata["dial9.sampling.pool"],
        "environment=customer%2Fprod/"
    );
    assert_eq!(metadata["boot_id"], "existing-boot-id");
    assert_eq!(
        metadata
            .keys()
            .filter(|key| key.starts_with("dial9.sampling."))
            .count(),
        2
    );
    assert!(clock_syncs > 0);
}

#[test]
fn recorder_cannot_be_registered_to_two_live_sampling_invocations() {
    let sampling = policy();
    sampling
        .clone()
        .with_storage(async { Ok(MemoryStore::new()) })
        .start_application(|first| {
            let recorder = dial9_core::recorder::recorder(
                dial9_core::buffer::MemoryBuffer::new(1 << 20).unwrap(),
            )
            .build();
            first.register_recorder(&recorder);
            assert!(recorder.handle().is_enabled());
            sampling
                .with_storage(async { Ok(MemoryStore::new()) })
                .start_application(|second| {
                    second.register_recorder(&recorder);
                    assert!(!recorder.handle().is_enabled());
                });
            recorder.enable();
            assert!(
                recorder.handle().is_enabled(),
                "normal enable remains available"
            );
        });
}

#[rstest::rstest]
#[case("valid", 0, Duration::from_millis(1000))]
#[case("", 1, Duration::from_millis(1000))]
#[case("valid", 1, Duration::MAX)]
#[case("valid", 1, Duration::ZERO)]
fn zero_or_invalid_startup_does_not_poll_storage(
    #[case] dimension: &str,
    #[case] target: u32,
    #[case] timeout: Duration,
) {
    let enabled = Sampling::builder()
        .add_dimension("test", dimension)
        .num_target_profilers(target)
        .startup_timeout(timeout)
        .if_failed(StartupFailure::disabled())
        .build()
        .with_storage(async {
            panic!("preflight or exhausted budget must not initialize storage");
            #[allow(unreachable_code)]
            Ok(MemoryStore::new())
        })
        .start_application(|SamplingStatus { enabled, .. }| enabled);
    assert!(!enabled);
}

#[test]
fn cold_disabled_recorder_stays_off_when_a_later_invocation_is_enabled() {
    let store = Arc::new(MemoryStore::new());
    // A prior invocation creates the roster and keeps running as its leader, so
    // this cold start neither creates nor takes over the roster.
    policy()
        .with_storage(async { Ok(store.clone()) })
        .start_application(|SamplingStatus { enabled, .. }| {
            assert!(enabled);
            Sampling::builder()
                .num_target_profilers(1)
                .if_failed(StartupFailure::disabled())
                .build()
                .with_storage(async { Ok(store.clone()) })
                .start_application(|status| {
                    assert!(!status.enabled);
                    let recorder = dial9_core::recorder::recorder(
                        dial9_core::buffer::MemoryBuffer::new(1 << 20).unwrap(),
                    )
                    .build();
                    status.register_recorder(&recorder);
                    drop(status);
                    policy()
                        .with_storage(async { Ok(store.clone()) })
                        .start_application(|SamplingStatus { enabled, .. }| assert!(enabled));
                    assert!(!recorder.handle().is_enabled());
                });
        });
}

#[test]
fn a_disabled_start_after_the_leader_exits_takes_over_and_profiles() {
    let store = Arc::new(MemoryStore::new());
    // The creator exits, releasing its lease, before any estimate is published.
    policy()
        .with_storage(async { Ok(store.clone()) })
        .start_application(|SamplingStatus { enabled, .. }| assert!(enabled));
    let enabled = Sampling::builder()
        .num_target_profilers(1)
        .if_failed(StartupFailure::disabled())
        .build()
        .with_storage(async { Ok(store.clone()) })
        .start_application(|SamplingStatus { enabled, .. }| enabled);
    assert!(
        enabled,
        "a pool with no leader and no estimate must not stay unprofiled"
    );
}

#[test]
fn maintenance_termination_disables_registered_recorder_after_status_drop() {
    use backend::{
        ListPage, ListRequest, PutOutcome, PutRequest, SamplingStore, StoreFuture, StoredObject,
    };
    use std::sync::Mutex;

    #[derive(Debug)]
    struct EndMaintenance {
        inner: Arc<MemoryStore>,
        startup_put: AtomicBool,
        trigger: Mutex<Option<oneshot::Receiver<()>>>,
    }
    impl SamplingStore for EndMaintenance {
        fn get(&self, key: String) -> StoreFuture<'_, Option<StoredObject>> {
            self.inner.get(key)
        }
        fn put(&self, request: PutRequest) -> StoreFuture<'_, PutOutcome> {
            if self.startup_put.swap(false, Ordering::SeqCst) {
                return self.inner.put(request);
            }
            Box::pin(async move {
                let trigger = self.trigger.lock().unwrap().take().unwrap();
                trigger.await.unwrap();
                panic!("terminate the maintenance task after public registration")
            })
        }
        fn list_sorted_page(&self, request: ListRequest) -> StoreFuture<'_, ListPage> {
            self.inner.list_sorted_page(request)
        }
    }

    // Seed a released roster. Startup takes it over with one PUT, which passes
    // through, so the first intercepted PUT is the new leader's maintenance pass.
    let seeded = Arc::new(MemoryStore::new());
    policy()
        .with_storage(async { Ok(seeded.clone()) })
        .start_application(|SamplingStatus { enabled, .. }| assert!(enabled));
    let (trigger, end) = oneshot::channel();
    let recorder = policy()
        .with_storage(async {
            Ok(EndMaintenance {
                inner: seeded.clone(),
                startup_put: AtomicBool::new(true),
                trigger: Mutex::new(Some(end)),
            })
        })
        .start_application(|status| {
            assert!(status.enabled);
            let recorder = dial9_core::recorder::recorder(
                dial9_core::buffer::MemoryBuffer::new(1 << 20).unwrap(),
            )
            .build();
            status.register_recorder(&recorder);
            drop(status);
            assert!(recorder.handle().is_enabled());
            trigger.send(()).unwrap();
            let app = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            app.block_on(async {
                // Await the recorder's public state; the timeout is only a
                // watchdog, not an assumed maintenance or notification delay.
                tokio::time::timeout(Duration::from_secs(5), async {
                    while recorder.handle().is_enabled() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
            });
            recorder.enable();
            assert!(recorder.handle().is_enabled());
            recorder
        });
    assert!(
        !recorder.handle().is_enabled(),
        "application cleanup still disables"
    );
}

fn probability_policy(probability: f64) -> dial9_sampling::ProbabilitySampling {
    Sampling::builder()
        .add_dimension("environment", "customer/prod")
        .startup_probability(probability)
}

fn memory_recorder() -> dial9_core::recording::Recorder {
    dial9_core::recorder::recorder(dial9_core::buffer::MemoryBuffer::new(1 << 20).unwrap()).build()
}

/// The first of a fixed sequence of instance ids that `sampling` selects.
fn selected_source(sampling: &dial9_sampling::ProbabilitySampling) -> String {
    (0u64..)
        .map(|index| format!("i-{index:017x}"))
        .find(|source| {
            sampling
                .with_random_source(source)
                .start_application(|SamplingStatus { enabled, .. }| enabled)
        })
        .unwrap()
}

#[test]
fn probability_decision_is_deterministic_per_source() {
    let sampling = probability_policy(0.5);
    let decisions = |sampling: &dial9_sampling::ProbabilitySampling| {
        (0u64..200)
            .map(|index| {
                sampling
                    .with_random_source(format!("i-{index:017x}"))
                    .start_application(|SamplingStatus { enabled, .. }| enabled)
            })
            .collect::<Vec<_>>()
    };
    let first = decisions(&sampling);
    assert_eq!(first, decisions(&sampling.clone()));
    assert_eq!(first, decisions(&probability_policy(0.5)));
    assert!(first.contains(&true) && first.contains(&false));
}

#[rstest::rstest]
#[case(false, "4")]
#[case(true, "0")]
fn probability_weight_reaches_segment_metadata(
    #[case] after_cleanup: bool,
    #[case] expected_weight: &str,
) {
    #[derive(dial9::format::TraceEvent)]
    struct SamplingMarker {
        #[traceevent(timestamp)]
        timestamp_ns: u64,
    }

    let sampling = probability_policy(0.25);
    let source = selected_source(&sampling);
    let path = std::env::temp_dir().join(format!("sampling-probability-{}.bin", ulid::Ulid::new()));
    let sealed = path.with_extension("0.bin");
    let recorder = sampling
        .with_random_source(&source)
        .start_application(|status| {
            assert!(status.enabled);
            let recorder = dial9_core::recorder::recorder(
                dial9_core::buffer::DiskBuffer::single_file(&path).unwrap(),
            )
            .segment_metadata([("boot_id".into(), "existing-boot-id".into())])
            .build();
            status.register_recorder(&recorder);
            status.register_recorder(&recorder);
            assert!(recorder.handle().is_enabled(), "registration is idempotent");
            recorder.handle().record_event(SamplingMarker {
                timestamp_ns: dial9_core::clock::clock_monotonic_ns(),
            });
            if after_cleanup {
                Some(recorder)
            } else {
                recorder.graceful_shutdown(Duration::ZERO);
                None
            }
        });
    if let Some(recorder) = recorder {
        assert!(!recorder.handle().is_enabled(), "cleanup disables");
        recorder.graceful_shutdown(Duration::ZERO);
    }
    let bytes = std::fs::read(&sealed).unwrap();
    std::fs::remove_file(sealed).unwrap();
    let mut metadata = std::collections::HashMap::new();
    dial9::format::Decoder::new(&bytes)
        .unwrap()
        .for_each_event(|event| {
            if event.name == "SegmentMetadataEvent"
                && let Some(dial9::format::types::FieldValueRef::StringMap(entries)) =
                    event.fields.first()
            {
                metadata.extend(
                    entries
                        .iter()
                        .map(|(key, value)| (key.to_owned(), value.to_owned())),
                );
            }
        })
        .unwrap();
    assert_eq!(metadata["dial9.sampling.weight"], expected_weight);
    assert_eq!(
        metadata["dial9.sampling.pool"],
        "environment=customer%2Fprod/"
    );
    assert_eq!(metadata["boot_id"], "existing-boot-id");
    assert_eq!(
        metadata
            .keys()
            .filter(|key| key.starts_with("dial9.sampling."))
            .count(),
        2,
        "the metadata keys are the coordinated path's"
    );
}

#[rstest::rstest]
#[case::zero(0.0, "i-1")]
#[case::nan(f64::NAN, "i-1")]
#[case::negative(-0.5, "i-1")]
#[case::above_one(1.5, "i-1")]
#[case::infinite(f64::INFINITY, "i-1")]
#[case::vanishing(1e-20, "i-1")]
#[case::empty_source(0.5, "")]
#[case::blank_source(0.5, "\u{a0}")]
fn probability_zero_or_invalid_disables_registered_recorder(
    #[case] probability: f64,
    #[case] source: &str,
) {
    let recorder = memory_recorder();
    let enabled = probability_policy(probability)
        .with_random_source(source)
        .start_application(|status| {
            status.register_recorder(&recorder);
            // Before cleanup, which disables every registered recorder anyway.
            assert!(!recorder.handle().is_enabled());
            status.enabled
        });
    assert!(!enabled);
}

#[rstest::rstest]
#[case::empty("")]
#[case::blank(" \n")]
fn probability_one_runs_without_a_source(#[case] source: &str) {
    let recorder = memory_recorder();
    probability_policy(1.0)
        .with_random_source(source)
        .start_application(|status| {
            assert!(status.enabled);
            status.register_recorder(&recorder);
            assert!(recorder.handle().is_enabled());
        });
}

#[test]
fn probability_one_selects_every_source() {
    let sampling = probability_policy(1.0);
    for index in 0u64..200 {
        assert!(
            sampling
                .with_random_source(index.to_be_bytes())
                .start_application(|SamplingStatus { enabled, .. }| enabled)
        );
    }
}

#[test]
fn probability_registration_disables_returned_recorder() {
    let recorder = probability_policy(1.0)
        .with_random_source("i-1")
        .start_application(|status| {
            assert!(status.enabled);
            let recorder = memory_recorder();
            status.register_recorder(&recorder);
            drop(status);
            assert!(recorder.handle().is_enabled());
            recorder
        });
    assert!(!recorder.handle().is_enabled());
    recorder.graceful_shutdown(Duration::ZERO);
}

#[rstest::rstest]
#[case(Exit::Success)]
#[case(Exit::Error)]
#[case(Exit::Panic)]
fn probability_cleanup_disables_recorder_on_return_error_and_unwind(#[case] exit: Exit) {
    let recorder = memory_recorder();
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        probability_policy(1.0)
            .with_random_source("i-1")
            .start_application(|status| {
                assert!(status.enabled);
                status.register_recorder(&recorder);
                assert!(recorder.handle().is_enabled());
                match exit {
                    Exit::Success => Ok(()),
                    Exit::Error => Err(()),
                    Exit::Panic => panic!("application panic"),
                }
            })
    }));
    match exit {
        Exit::Success => outcome.unwrap().unwrap(),
        Exit::Error => outcome.unwrap().unwrap_err(),
        Exit::Panic => assert!(outcome.is_err()),
    }
    assert!(!recorder.handle().is_enabled());
}

#[test]
fn probability_status_outliving_its_invocation_disables_late_registration() {
    let status = probability_policy(1.0)
        .with_random_source("i-1")
        .start_application(|status| status);
    assert!(status.enabled, "the startup choice is frozen");
    let recorder = memory_recorder();
    status.register_recorder(&recorder);
    assert!(!recorder.handle().is_enabled());
}

#[tokio::test]
async fn probability_entered_runtime_is_rejected_before_application() {
    let application_called = Cell::new(false);
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        probability_policy(1.0)
            .with_random_source("i-1")
            .start_application(|_| application_called.set(true))
    }));
    assert!(outcome.is_err());
    assert!(!application_called.get());
}

#[test]
fn probability_recorder_cannot_join_a_live_coordinated_invocation() {
    policy()
        .with_storage(async { Ok(MemoryStore::new()) })
        .start_application(|coordinated| {
            let recorder = memory_recorder();
            coordinated.register_recorder(&recorder);
            assert!(recorder.handle().is_enabled());
            probability_policy(1.0)
                .with_random_source("i-1")
                .start_application(|probability| {
                    probability.register_recorder(&recorder);
                    assert!(
                        !recorder.handle().is_enabled(),
                        "a second weight source is refused"
                    );
                });
        });
}
