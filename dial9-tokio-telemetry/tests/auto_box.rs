//! Futures above and below dial9's 2 KiB box threshold run through every
//! spawn entry point that boxes, stay instrumented, and keep the caller as
//! their spawn site.

mod common;

use common::{capture_processor, decode_all, small_mem_writer};
use dial9_tokio_telemetry::telemetry::{
    Dial9HandleTokioExt, Dial9TokioHandle, JoinSetExt, RecorderPipelineExt, TaskId,
    TokioAttachOptions, block_on, block_on_local, recorder, spawn, spawn_in, spawn_local,
    spawn_local_in,
};
use serde::Deserialize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::{JoinSet, LocalSet};

/// dial9's `BOX_FUTURE_THRESHOLD`, which is crate-private. Its unit test fails
/// if it changes, as a reminder to update this.
const THRESHOLD: usize = 2048;
const SMALL: usize = 64;
const LARGE: usize = 8192;

#[derive(Debug, Deserialize)]
#[allow(
    clippy::enum_variant_names,
    reason = "variants are named after the trace event types"
)]
#[serde(tag = "event")]
enum Event {
    PollStartEvent {
        task_id: u64,
        spawn_loc: String,
    },
    WakeEventEvent {
        woken_task_id: u64,
    },
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug)]
enum Api {
    Spawn,
    HandleSpawn,
    SpawnIn,
    BlockOn,
    JoinSet,
    JoinSetOn,
    SpawnLocal,
    SpawnLocalIn,
    HandleSpawnLocal,
    BlockOnLocal,
}

/// Holds `N` bytes across a yield, so the future is at least `N` bytes and
/// is polled, and woken, more than once.
async fn sized<const N: usize>(id: Arc<Mutex<Option<TaskId>>>) -> usize {
    let buf = std::hint::black_box([1u8; N]);
    *id.lock().unwrap() = tokio::task::try_id().map(TaskId::from);
    tokio::task::yield_now().await;
    std::hint::black_box(&buf).len()
}

/// Spawns a `sized::<N>` future through `api` and returns its output and task id.
///
/// `rt` is a current-thread runtime attached to `rec`. `BlockOnLocal` builds
/// its own `LocalRuntime` from `rec`, because only that can drive it.
fn run<const N: usize>(
    api: Api,
    rt: &tokio::runtime::Runtime,
    rec: &dial9_core::recording::Recorder,
) -> (usize, TaskId) {
    let id = Arc::new(Mutex::new(None));
    let future = sized::<N>(id.clone());
    let output = match api {
        Api::Spawn => rt.block_on(async { spawn(future).await.unwrap() }),
        Api::HandleSpawn => {
            rt.block_on(async { Dial9TokioHandle::current().spawn(future).await.unwrap() })
        }
        Api::SpawnIn => rt.block_on(spawn_in(rt.handle(), future)).unwrap(),
        Api::BlockOn => block_on(rt, future),
        Api::JoinSet => rt.block_on(async {
            let mut set = JoinSet::new();
            set.spawn_traced(future);
            set.join_next().await.unwrap().unwrap()
        }),
        Api::JoinSetOn => {
            let mut set = JoinSet::new();
            set.spawn_traced_on(future, rt.handle());
            rt.block_on(set.join_next()).unwrap().unwrap()
        }
        Api::SpawnLocal => {
            let set = LocalSet::new();
            rt.block_on(set.run_until(async { spawn_local(future).await.unwrap() }))
        }
        Api::SpawnLocalIn => {
            let set = LocalSet::new();
            let join = spawn_local_in(&set, future);
            rt.block_on(set.run_until(join)).unwrap()
        }
        Api::HandleSpawnLocal => {
            let set = LocalSet::new();
            rt.block_on(set.run_until(async {
                Dial9TokioHandle::current()
                    .spawn_local(future)
                    .await
                    .unwrap()
            }))
        }
        Api::BlockOnLocal => {
            let mut builder = tokio::runtime::Builder::new_current_thread();
            builder.enable_all();
            let local = rec
                .handle()
                .attach_tokio_local_runtime(
                    builder,
                    TokioAttachOptions::builder()
                        .task_tracking_enabled(true)
                        .build(),
                )
                .expect("build local runtime");
            block_on_local(&local, future)
        }
    };
    let id = id.lock().unwrap().expect("the task ran, so it has an id");
    (output, id)
}

#[rstest::rstest]
fn futures_on_both_sides_of_the_threshold_are_instrumented(
    #[values(
        Api::Spawn,
        Api::HandleSpawn,
        Api::SpawnIn,
        Api::BlockOn,
        Api::JoinSet,
        Api::JoinSetOn,
        Api::SpawnLocal,
        Api::SpawnLocalIn,
        Api::HandleSpawnLocal,
        Api::BlockOnLocal
    )]
    api: Api,
    #[values(false, true)] large: bool,
) {
    let unused = || Arc::new(Mutex::new(None));
    assert!(size_of_val(&sized::<SMALL>(unused())) < THRESHOLD);
    assert!(size_of_val(&sized::<LARGE>(unused())) > THRESHOLD);

    let (capture, batches) = capture_processor();
    let rec = recorder(small_mem_writer())
        .with_custom_pipeline(|p| p.pipe(capture))
        .build();
    let rt = common::attach_current_thread(
        &rec,
        TokioAttachOptions::builder()
            .task_tracking_enabled(true)
            .build(),
    );
    let (output, id) = if large {
        run::<LARGE>(api, &rt, &rec)
    } else {
        run::<SMALL>(api, &rt, &rec)
    };
    assert_eq!(output, if large { LARGE } else { SMALL });
    drop(rt);
    rec.graceful_shutdown(Duration::from_secs(5));

    let batches = batches.lock().unwrap();
    let events: Vec<Event> = decode_all(&batches);
    let id = id.to_u64();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::WakeEventEvent { woken_task_id } if *woken_task_id == id)),
        "no wake event for task {id}, so it was not instrumented"
    );
    // Under tokio_unstable, poll events come from tokio's task hooks, and dial9
    // records none for LocalSet tasks, boxed or not.
    if cfg!(tokio_unstable)
        && matches!(
            api,
            Api::SpawnLocal | Api::SpawnLocalIn | Api::HandleSpawnLocal
        )
    {
        return;
    }
    let spawn_locs: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::PollStartEvent { task_id, spawn_loc } if *task_id == id => Some(spawn_loc),
            _ => None,
        })
        .collect();
    assert!(!spawn_locs.is_empty(), "no poll events for task {id}");
    assert!(
        spawn_locs.iter().all(|loc| loc.contains("auto_box.rs")),
        "the spawn site should be this file, got {spawn_locs:?}"
    );
}
