use crate::TracedFuture;
use dial9_core::handle::Dial9Handle;
use std::cell::Cell;

crate::primitives::thread_local! {
    /// Nest count for [`InstrumentedSpawnGuard`]. `on_task_spawn` treats
    /// any value `> 0` as an instrumented spawn.
    pub(super) static INSTRUMENTED_SPAWN: Cell<u32> = const { Cell::new(0) };
}

/// Futures larger than this many bytes are boxed before dial9 spawns them.
///
/// Spawning moves a future by value through several calls, into the task,
/// and tokio copies the whole task stage again when the task completes, so a
/// large future is copied several times per task. Boxing it first copies it
/// once, after which only a pointer moves. Below this size the extra
/// allocation costs about as much as it saves. tokio boxes futures above
/// 16 KiB in release builds (2 KiB in debug builds) for stack safety; this
/// threshold is lower because it is chosen for copy cost.
///
/// The docs of [`Dial9TokioHandle`], [`spawn`] and
/// [`Dial9TokioHandle::spawn_with`], and `tests/auto_box.rs`, state this as
/// 2 KiB; `auto_box_boxes_only_above_the_threshold` fails if it changes
/// without them.
pub(crate) const BOX_FUTURE_THRESHOLD: usize = 2048;

/// Evaluates `$spawn` with `$future` boxed when `$F` is larger than
/// [`BOX_FUTURE_THRESHOLD`], and as is otherwise.
///
/// The condition is a constant once `$F` is known, so each spawn of a given
/// future type compiles only the branch it takes.
macro_rules! auto_box {
    ($F:ty, $future:ident => $spawn:expr) => {
        if const {
            ::std::mem::size_of::<$F>() > $crate::telemetry::recorder::handle::BOX_FUTURE_THRESHOLD
        } {
            let $future = ::std::boxed::Box::pin($future);
            $spawn
        } else {
            $spawn
        }
    };
}
pub(super) use auto_box;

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
/// Futures larger than 2 KiB are boxed before they are spawned, so that
/// spawning copies them once instead of several times. Smaller futures are
/// stored in the task directly, as with [`tokio::spawn`].
/// [`spawn_with`](Self::spawn_with) never boxes, because it hands the
/// future to your spawn function by value.
///
/// Under `--cfg tokio_unstable` with tokio's `tracing` feature, tokio's spawn
/// spans (as shown by tokio-console) record the size of the future tokio
/// receives. For a boxed future that is the size of dial9's wrapper around
/// the box, a few hundred bytes, not the size of your future.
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
        auto_box!(F, future => self.spawn_as_is(future))
    }

    /// Inlined unboxed path, so a future that is not boxed is not passed by
    /// value through one more call.
    #[track_caller]
    #[inline(always)]
    fn spawn_as_is<F>(&self, future: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        match &self.traced {
            Some(traced) => {
                let _guard = InstrumentedSpawnGuard::enter();
                let future = TracedFuture::new(future, Some(traced.clone()));
                match &self.runtime {
                    Some(rt) => rt.spawn(future),
                    None => tokio::spawn(future),
                }
            }
            None => match &self.runtime {
                Some(rt) => rt.spawn(future),
                None => tokio::spawn(future),
            },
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
        auto_box!(F, future => self.spawn_local_as_is(future))
    }

    /// Inlined unboxed path, so a future that is not boxed is not passed by
    /// value through one more call.
    #[track_caller]
    #[inline(always)]
    fn spawn_local_as_is<F>(&self, future: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: std::future::Future + 'static,
        F::Output: 'static,
    {
        match &self.traced {
            Some(traced) => {
                let _guard = InstrumentedSpawnGuard::enter();
                tokio::task::spawn_local(TracedFuture::new(future, Some(traced.clone())))
            }
            None => tokio::task::spawn_local(future),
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
    /// Unlike [`spawn`](Self::spawn), this never boxes the future. For a
    /// future of several KiB, pass `Box::pin(future)` to avoid copying it
    /// several times on the way into the task.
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
        auto_box!(F, future => self.spawn_in_join_set_as_is(set, future))
    }

    /// Inlined unboxed path, so a future that is not boxed is not passed by
    /// value through one more call.
    #[track_caller]
    #[inline(always)]
    fn spawn_in_join_set_as_is<F, T>(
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
                set.spawn(TracedFuture::new(future, Some(traced.clone())))
            }
            None => set.spawn(future),
        }
    }
}

/// Spawn a traced task on the current tokio runtime.
///
/// Like [`tokio::spawn`], but wraps the future with wake-event tracking and,
/// when configured, task dump capture when called from a thread owned by a
/// dial9 runtime. On other threads, falls back to plain [`tokio::spawn`].
/// Futures larger than 2 KiB are boxed first, so spawning copies them once;
/// see [`Dial9TokioHandle`].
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
    auto_box!(F, future => runtime.spawn(TracedFuture::new_lazy(future)))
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
    auto_box!(F, future => set.spawn_local(TracedFuture::new_lazy(future)))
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
        auto_box!(F, future => runtime.spawn_local(TracedFuture::new_lazy(future)))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// What `auto_box!` hands to `$spawn`: the value itself, or a box of it.
    fn spawned_size<F>(future: F) -> usize {
        auto_box!(F, future => std::mem::size_of_val(&future))
    }

    #[test]
    fn auto_box_boxes_only_above_the_threshold() {
        let pointer = std::mem::size_of::<std::pin::Pin<Box<u8>>>();
        assert_eq!(spawned_size([0u8; 64]), 64);
        assert_eq!(
            spawned_size([0u8; BOX_FUTURE_THRESHOLD]),
            BOX_FUTURE_THRESHOLD
        );
        assert_eq!(spawned_size([0u8; BOX_FUTURE_THRESHOLD + 1]), pointer);
        assert_eq!(spawned_size([0u8; 32 * 1024]), pointer);
        assert_eq!(
            BOX_FUTURE_THRESHOLD, 2048,
            "update the \"2 KiB\" in the spawn docs and tests/auto_box.rs"
        );
    }
}
