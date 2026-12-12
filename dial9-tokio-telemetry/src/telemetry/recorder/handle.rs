use crate::TracedFuture;
use dial9_core::handle::Dial9Handle;
use std::cell::Cell;
use std::marker::PhantomData;

crate::primitives::thread_local! {
    /// Nest count for [`InstrumentedSpawnGuard`]. `on_task_spawn` treats
    /// any value `> 0` as an instrumented spawn.
    pub(super) static INSTRUMENTED_SPAWN: Cell<u32> = const { Cell::new(0) };
}

/// tokio's private `BOX_FUTURE_THRESHOLD` in release builds: tokio boxes a
/// spawned future larger than this before turning it into a task. A debug
/// build of tokio boxes above 2048 bytes; mirroring only the release value
/// means a mismatch can cost the copies this saves, never add an allocation.
/// Re-check it when upgrading tokio: if tokio raised it, `spawn_large_future`
/// would fail, but if tokio lowered it, futures in between would silently
/// lose the boxing again.
const TOKIO_BOX_FUTURE_THRESHOLD: usize = 16384;

/// Whether a release build of tokio would box a spawned `T`. A per-type
/// constant, so the check in [`box_if_large!`] folds away at compile time.
pub(super) struct ExceedsBoxThreshold<T>(PhantomData<T>);

impl<T> ExceedsBoxThreshold<T> {
    pub(super) const YES: bool = size_of::<T>() > TOKIO_BOX_FUTURE_THRESHOLD;
}

/// Evaluate `$body` with `$future` boxed first when tokio would box the `$T`
/// that `$body` spawns.
///
/// When tokio boxes a [`TracedFuture`], the whole future is copied several
/// times on the spawning stack and again at its first poll, and each poll
/// reserves stack for two copies of it. Boxed first, the wrapper is small:
/// tokio stores it inline, so the future is copied once and allocated once, as
/// with `tokio::spawn`. Untraced spawns box first too, so in optimized builds
/// a large future does not take up the spawn helper's frame either. A macro
/// rather than a closure, so the `#[track_caller]` spawn location still
/// resolves to the caller.
macro_rules! box_if_large {
    ($T:ty, $future:ident => $body:expr) => {
        if $crate::telemetry::recorder::handle::ExceedsBoxThreshold::<$T>::YES {
            let $future = Box::pin($future);
            $body
        } else {
            $body
        }
    };
}
pub(super) use box_if_large;

/// The [`Dial9Handle`] to instrument with when a dial9-traced runtime drives
/// this thread, otherwise `None`.
pub(crate) fn traced_runtime_handle() -> Option<Dial9Handle> {
    if !super::runtime_context::thread_is_traced() {
        return None;
    }
    Dial9Handle::try_current_thread().filter(Dial9Handle::is_connected)
}

/// Tokio handle for spawning instrumented tasks.
///
/// Spawned futures are wrapped with wake-event tracking and, when configured,
/// task dump capture while telemetry is live on this handle. Otherwise they
/// spawn plainly. Obtain one for the current runtime with
/// [`current`](Self::current). To spawn onto a specific runtime from any thread,
/// use [`spawn_in`].
///
/// This handle only spawns. For recording and control, use [`Dial9Handle`].
#[derive(Clone)]
pub struct Dial9TokioHandle {
    /// `None` spawns on the current runtime (`tokio::spawn`), `Some` targets a
    /// specific runtime and works from any thread.
    runtime: Option<tokio::runtime::Handle>,
    traced: Option<Dial9Handle>,
}

impl std::fmt::Debug for Dial9TokioHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dial9TokioHandle")
            .field("enabled", &self.traced.is_some())
            .finish_non_exhaustive()
    }
}

impl Dial9TokioHandle {
    /// Handle that spawns on the **current** tokio runtime (like `tokio::spawn`).
    ///
    /// Wraps spawned futures with Dial9 instrumentation when the current thread
    /// is owned by a live dial9 runtime, otherwise spawns plainly.
    pub fn current() -> Self {
        Self {
            runtime: None,
            traced: traced_runtime_handle(),
        }
    }

    /// Inert handle: [`spawn`](Self::spawn) falls back to [`tokio::spawn`]
    /// without Dial9 instrumentation.
    pub fn disabled() -> Self {
        Self {
            runtime: None,
            traced: None,
        }
    }

    /// Handle bound to a specific runtime, so it spawns from any thread.
    #[cfg(test)]
    pub(crate) fn for_runtime(
        runtime: tokio::runtime::Handle,
        traced: Option<Dial9Handle>,
    ) -> Self {
        Self {
            runtime: Some(runtime),
            traced,
        }
    }

    /// Spawn an instrumented future.
    ///
    /// On an enabled handle the future is wrapped with wake-event tracking and,
    /// when configured, task dump capture. The task runs on this handle's
    /// runtime, the current one for [`current`](Self::current), or the specific
    /// runtime the handle was built for.
    ///
    /// # Panics
    ///
    /// For a [`current`](Self::current)-runtime handle, panics if called outside
    /// a tokio runtime context (same as [`tokio::spawn`]).
    #[track_caller]
    pub fn spawn<F>(&self, future: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        match &self.traced {
            Some(traced) => {
                let _guard = InstrumentedSpawnGuard::enter();
                box_if_large!(TracedFuture<F>, future => {
                    let future = TracedFuture::new(future, Some(traced.clone()));
                    match &self.runtime {
                        Some(rt) => rt.spawn(future),
                        None => tokio::spawn(future),
                    }
                })
            }
            None => box_if_large!(F, future => match &self.runtime {
                Some(rt) => rt.spawn(future),
                None => tokio::spawn(future),
            }),
        }
    }

    /// [`spawn`](Self::spawn) without the `Send` bounds.
    ///
    /// The task is spawned on the calling thread's
    /// [`LocalSet`](tokio::task::LocalSet) or
    /// [`LocalRuntime`](tokio::runtime::LocalRuntime), even if this handle was
    /// built for a different runtime: a `tokio::runtime::Handle` cannot spawn
    /// local tasks. To target a specific `LocalSet`, use [`spawn_local_in`].
    ///
    /// # Panics
    ///
    /// Panics if called outside a `LocalSet` or `LocalRuntime` context (same
    /// as [`tokio::task::spawn_local`]).
    #[track_caller]
    pub fn spawn_local<F>(&self, future: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: std::future::Future + 'static,
        F::Output: 'static,
    {
        match &self.traced {
            Some(traced) => {
                let _guard = InstrumentedSpawnGuard::enter();
                box_if_large!(TracedFuture<F>, future => {
                    tokio::task::spawn_local(TracedFuture::new(future, Some(traced.clone())))
                })
            }
            None => box_if_large!(F, future => tokio::task::spawn_local(future)),
        }
    }

    /// Spawn an instrumented future through a user-supplied spawn function.
    ///
    /// `spawn_fn` must synchronously perform a real Tokio spawn (or an
    /// equivalent operation) before returning; do not defer the future or run
    /// it with `block_on`. To record the resulting task as instrumented, spawn
    /// on a dial9-traced runtime with task tracking enabled. The closure's
    /// return value is forwarded back to the caller, so you can keep the
    /// [`tokio::task::JoinHandle`], [`tokio::task::AbortHandle`], or whatever
    /// the spawn function returns.
    ///
    /// For [`tokio::task::JoinSet`], prefer
    /// [`JoinSetExt::spawn_traced`](crate::telemetry::JoinSetExt::spawn_traced).
    ///
    /// `spawn_fn` receives the whole `TracedFuture<F>`, so a future larger than
    /// tokio's box threshold (16 KiB in release builds) is copied through the
    /// stack before tokio boxes it, unlike with [`spawn`](Self::spawn). Pass
    /// such a future as `Box::pin(future)`.
    ///
    /// # Examples
    ///
    /// Spawn while retaining the task's [`tokio::task::AbortHandle`]:
    ///
    /// ```rust,no_run
    /// # use dial9_tokio_telemetry::telemetry::Dial9TokioHandle;
    /// # async fn work() {}
    /// # async fn demo() {
    /// let handle = Dial9TokioHandle::current();
    /// let abort_handle = handle.spawn_with(work(), |f| tokio::spawn(f).abort_handle());
    /// # }
    /// ```
    ///
    /// The recorded spawn location is the `spawn_fn` call site under
    /// `--cfg tokio_unstable`, and this method's call site without it. An
    /// inline closure like the one above puts both at the same line.
    ///
    /// [`TracedFuture<F>`]: crate::telemetry::TracedFuture
    #[track_caller]
    pub fn spawn_with<F, S>(
        &self,
        future: F,
        spawn_fn: impl FnOnce(crate::telemetry::TracedFuture<F>) -> S,
    ) -> S
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let future = crate::telemetry::TracedFuture::new(future, self.traced.clone());
        match self.traced {
            Some(_) => {
                let _guard = InstrumentedSpawnGuard::enter();
                spawn_fn(future)
            }
            None => spawn_fn(future),
        }
    }

    #[track_caller]
    pub(super) fn spawn_in_join_set<F, T>(
        &self,
        set: &mut tokio::task::JoinSet<T>,
        future: F,
    ) -> tokio::task::AbortHandle
    where
        F: std::future::Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        match &self.traced {
            Some(traced) => {
                let _guard = InstrumentedSpawnGuard::enter();
                box_if_large!(TracedFuture<F>, future => set.spawn(TracedFuture::new(future, Some(traced.clone()))))
            }
            None => box_if_large!(F, future => set.spawn(future)),
        }
    }
}

/// Spawn a traced task on the current tokio runtime.
///
/// Like [`tokio::spawn`], but wraps the future with wake-event tracking and,
/// when configured, task dump capture when called from a thread owned by a
/// dial9 runtime. On other threads, falls back to plain [`tokio::spawn`].
///
/// Equivalent to [`Dial9TokioHandle::current().spawn(future)`](Dial9TokioHandle::spawn).
///
/// # Panics
///
/// Panics if called from outside a tokio runtime context (same
/// as [`tokio::spawn`]).
#[track_caller]
pub fn spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    Dial9TokioHandle::current().spawn(future)
}

/// Spawn a traced task onto a specific runtime, from any thread.
///
/// Like [`tokio::runtime::Handle::spawn`], but the task's polls are instrumented
/// when `runtime` is dial9-traced. Unlike [`spawn`], the calling thread need not
/// belong to a dial9 runtime: instrumentation resolves on the target runtime's
/// worker at the task's first poll. Spawning into an untraced runtime records
/// nothing, the same as [`spawn`] on an untraced runtime.
#[track_caller]
pub fn spawn_in<F>(
    runtime: &tokio::runtime::Handle,
    future: F,
) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    // The spawn hook fires synchronously on this thread, so the guard marks the
    // task instrumented; the future resolves its handle lazily at first poll.
    let _guard = InstrumentedSpawnGuard::enter();
    box_if_large!(TracedFuture<F>, future => runtime.spawn(TracedFuture::new_lazy(future)))
}

/// Run `future` to completion on `runtime`, instrumented.
///
/// [`Runtime::block_on`](tokio::runtime::Runtime::block_on) polls the future on
/// the calling thread, outside any task, so its polls and wakes are not
/// recorded. This spawns it through [`spawn_in`] instead and waits, so the root
/// future shows up in the trace like any other task.
///
/// # Panics
///
/// Resumes the future's panic on the calling thread, matching
/// [`Runtime::block_on`](tokio::runtime::Runtime::block_on).
#[track_caller]
pub fn block_on<F>(runtime: &tokio::runtime::Runtime, future: F) -> F::Output
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    let join = spawn_in(runtime.handle(), future);
    runtime.block_on(async move {
        match join.await {
            Ok(output) => output,
            Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
            Err(_) => unreachable!("task cannot be cancelled inside block_on"),
        }
    })
}

/// [`spawn`] without the `Send` bounds.
///
/// The task is spawned on the calling thread's
/// [`LocalSet`](tokio::task::LocalSet) or
/// [`LocalRuntime`](tokio::runtime::LocalRuntime). To target a specific
/// `LocalSet`, use [`spawn_local_in`].
///
/// # Panics
///
/// Panics if called outside a `LocalSet` or `LocalRuntime` context (same as
/// [`tokio::task::spawn_local`]).
#[track_caller]
pub fn spawn_local<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + 'static,
    F::Output: 'static,
{
    Dial9TokioHandle::current().spawn_local(future)
}

/// [`spawn_in`] for a [`tokio::task::LocalSet`]: spawn a traced `!Send` task
/// onto `set`, from inside or outside its context.
///
/// Like [`LocalSet::spawn_local`](tokio::task::LocalSet::spawn_local), but
/// the task's polls are instrumented when the runtime driving `set` is
/// dial9-traced. Instrumentation resolves at the task's first poll, so this
/// never panics.
#[track_caller]
pub fn spawn_local_in<F>(
    set: &tokio::task::LocalSet,
    future: F,
) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + 'static,
    F::Output: 'static,
{
    let _guard = InstrumentedSpawnGuard::enter();
    box_if_large!(TracedFuture<F>, future => set.spawn_local(TracedFuture::new_lazy(future)))
}

/// [`block_on`] for a [`tokio::runtime::LocalRuntime`]: runs `future` as a
/// traced task so its polls are recorded.
///
/// # Panics
///
/// Resumes the future's panic on the calling thread.
#[track_caller]
pub fn block_on_local<F>(runtime: &tokio::runtime::LocalRuntime, future: F) -> F::Output
where
    F: std::future::Future + 'static,
    F::Output: 'static,
{
    let join = {
        let _guard = InstrumentedSpawnGuard::enter();
        box_if_large!(TracedFuture<F>, future => runtime.spawn_local(TracedFuture::new_lazy(future)))
    };
    runtime.block_on(async move {
        match join.await {
            Ok(output) => output,
            Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
            Err(_) => unreachable!("task cannot be cancelled inside block_on_local"),
        }
    })
}

/// RAII guard that increments `INSTRUMENTED_SPAWN` on creation and
/// decrements it on drop, even if the protected closure panics.
pub(super) struct InstrumentedSpawnGuard;

impl InstrumentedSpawnGuard {
    pub(super) fn enter() -> Self {
        INSTRUMENTED_SPAWN.with(|c| c.set(c.get().saturating_add(1)));
        Self
    }
}

impl Drop for InstrumentedSpawnGuard {
    fn drop(&mut self) {
        INSTRUMENTED_SPAWN.with(|c| c.set(c.get().saturating_sub(1)));
    }
}
