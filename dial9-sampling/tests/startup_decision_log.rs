//! The startup decision log names the pool, target and admission probability.
#![allow(clippy::unwrap_used, reason = "Test assertions fail immediately.")]

#[allow(dead_code)]
#[path = "../src/test_store.rs"]
mod test_store;

use dial9_sampling::{
    Sampling, StartupFailure, backend,
    backend::{PutRequest, SamplingStore, WriteCondition},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use test_store::MemoryStore;
use tracing_subscriber::layer::SubscriberExt;

/// Records every event's fields as `name -> Debug` strings.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<BTreeMap<String, String>>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Captured {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Fields(BTreeMap<String, String>);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name().into(), format!("{value:?}"));
            }
        }
        let mut fields = Fields(BTreeMap::new());
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
}

fn sampling(target: u32, if_failed: StartupFailure, az: &str) -> Sampling {
    // Added out of order: the logged pool is sorted.
    Sampling::builder()
        .add_dimension("environment", "test")
        .add_dimension("az", az)
        .num_target_profilers(target)
        .if_failed(if_failed)
        .startup_timeout(Duration::from_secs(30))
        .build()
}

fn startup_decision(
    sampling: Sampling,
    storage: impl Future<Output = std::io::Result<Arc<MemoryStore>>>,
) -> BTreeMap<String, String> {
    let captured = Captured::default();
    let subscriber = tracing_subscriber::registry().with(captured.clone());
    tracing::subscriber::with_default(subscriber, || {
        sampling
            .with_storage(storage)
            .start_application(|status| status.enabled)
    });
    let events = captured.0.lock().unwrap();
    events
        .iter()
        .find(|fields| {
            fields.get("message").map(String::as_str) == Some("sampling startup decision")
        })
        .cloned()
        .unwrap()
}

/// Gives the pool's roster a fresh population estimate for the previous minute.
fn publish_estimate(store: &MemoryStore, pool: &str, estimate: f64) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        let key = format!("v3/pools/{pool}roster.json");
        let object = store.get(key.clone()).await.unwrap().unwrap();
        let mut roster: serde_json::Value = serde_json::from_slice(object.body()).unwrap();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        roster["population"] = serde_json::json!({
            "window": now_ms / 60_000 - 1,
            "estimate": estimate,
            "computed_ms": now_ms,
        });
        store
            .put(
                PutRequest::builder()
                    .key(key)
                    .body(serde_json::to_vec(&roster).unwrap().into())
                    .condition(WriteCondition::matching(object.version().clone()))
                    .build(),
            )
            .await
            .unwrap();
    });
}

#[derive(Clone, Copy, Debug)]
enum Storage {
    Empty,
    Failing,
    /// A roster whose population estimate is 8.
    Estimated,
}

#[rstest::rstest]
// No roster yet: this process creates it and profiles unconditionally.
#[case::created_roster(1, StartupFailure::disabled(), Storage::Empty, &["CreatedRoster"], "1.0")]
// A fresh estimate of 8 processes with a target of 2.
#[case::roster(2, StartupFailure::disabled(), Storage::Estimated, &["Roster", "OutsideCutoff"], "0.25")]
// Storage failed: the decision used `target / assumed population`.
#[case::store_failure(1, StartupFailure::assume_population(4), Storage::Failing, &["StoreFailure"], "0.25")]
#[case::target_zero(0, StartupFailure::assume_population(4), Storage::Empty, &["TargetZero"], "0.0")]
// Rejected before any draw, although the fallback alone would admit a quarter.
#[case::invalid(1, StartupFailure::assume_population(4), Storage::Empty, &["InvalidConfiguration"], "0.0")]
fn startup_decision_log_names_pool_target_and_probability(
    #[case] target: u32,
    #[case] if_failed: StartupFailure,
    #[case] storage: Storage,
    #[case] reasons: &[&str],
    #[case] probability: &str,
) {
    let invalid = reasons == ["InvalidConfiguration"];
    // `/` is Hive-escaped in the pool; a blank value is invalid configuration.
    let (az, escaped) = if invalid {
        (" ", " ")
    } else {
        ("us/1", "us%2F1")
    };
    let pool = format!("az={escaped}/environment=test/");
    let store = Arc::new(MemoryStore::new());
    if let Storage::Estimated = storage {
        startup_decision(sampling(target, if_failed.clone(), az), {
            let store = store.clone();
            async move { Ok(store) }
        });
        publish_estimate(&store, &pool, 8.0);
    }
    let fields = startup_decision(sampling(target, if_failed, az), async move {
        match storage {
            Storage::Failing => Err(std::io::Error::other("storage unavailable")),
            Storage::Empty | Storage::Estimated => Ok(store),
        }
    });
    assert!(
        reasons
            .iter()
            .any(|reason| fields["reason"].starts_with(reason)),
        "{fields:?}"
    );
    assert_eq!(fields["probability"], probability, "{fields:?}");
    assert_eq!(
        fields["num_target_profilers"],
        target.to_string(),
        "{fields:?}"
    );
    assert_eq!(fields["pool"], pool, "{fields:?}");
}
