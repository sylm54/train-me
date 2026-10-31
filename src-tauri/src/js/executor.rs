//! `TmJobExecutor` — the per-run ECMAScript job queue.
//!
//! Modeled on boa's `SimpleJobExecutor` (`boa_engine::src/job.rs`), minus
//! the machinery this runtime does not need:
//!
//! - `PromiseJob` / `AsyncJob` / `GenericJob` drain to completion inside
//!   [`JobExecutor::run_jobs`]. `NativeAsyncJob` futures are polled inline
//!   with `futures_lite::future::block_on` — every async job this runtime
//!   ever queues is engine-internal (module-load continuations and
//!   dynamic-import continuations that call back into our loader, whose
//!   future completes without ever truly suspending: the loader reads
//!   files synchronously), so block-on cannot park the run thread.
//! - `TimeoutJob` / `IntervalJob` are dropped by explicit match arm: no
//!   host fn creates them (there is no engine-side `setTimeout` —
//!   `tm:ui.wait` is a host op on Rust-owned timing). The one
//!   engine-internal source is `Atomics.waitAsync` with a timeout, and
//!   a body WOULD be able to reach it — `SharedArrayBuffer` and
//!   `Atomics` are unconditionally registered builtins in a default boa
//!   context — so the worker closes the hazard at the source by
//!   overwriting both globals with `undefined` after Context build
//!   (see `js/worker.rs`): the call fails loudly at the call site
//!   instead of enqueueing a job this executor would drop (a promise
//!   that silently never settles). The drop arms remain as
//!   defense-in-depth for any future engine-internal source.
//! - `Job::FinalizationRegistryCleanupJob` is dropped **by explicit match
//!   arm, not an accidental `_ =>` catch-all** (the enum is
//!   `#[non_exhaustive]`). That job suspends awaiting an engine signal,
//!   so queueing-and-block_on-ing it would park the run thread forever
//!   (`boa_engine::src/job.rs:730-755`); the host hook is spec-optional,
//!   so `FinalizationRegistry` cleanup callbacks simply never fire.
//!
//! No cross-thread waker is needed: the `Context` (and therefore this
//! executor) is only ever touched from the run's own worker thread. The
//! worker loop's parking happens on its message channel — op completions
//! and webview invokes arrive as messages, and every job enqueue happens
//! while the worker is executing engine code or resolving a message, so
//! by the time the worker parks, the queues are quiescent.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use boa_engine::job::{
    GenericJob, Job, JobExecutor, NativeAsyncJob, PromiseJob,
};
use boa_engine::{Context, JsResult};
use futures_lite::future::block_on;

#[derive(Default)]
pub struct TmJobExecutor {
    promise_jobs: RefCell<VecDeque<PromiseJob>>,
    async_jobs: RefCell<VecDeque<NativeAsyncJob>>,
    generic_jobs: RefCell<VecDeque<GenericJob>>,
}

impl TmJobExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether every queue is empty (the worker's "nothing happened"
    /// signal).
    pub fn is_empty(&self) -> bool {
        self.promise_jobs.borrow().is_empty()
            && self.async_jobs.borrow().is_empty()
            && self.generic_jobs.borrow().is_empty()
    }
}

impl JobExecutor for TmJobExecutor {
    fn enqueue_job(self: Rc<Self>, job: Job, _context: &mut Context) {
        // Every arm is deliberate; see the module docs for the dropped
        // kinds. `Job` is `#[non_exhaustive]` — new variants must be
        // matched here explicitly, never swallowed.
        match job {
            Job::PromiseJob(job) => self.promise_jobs.borrow_mut().push_back(job),
            Job::AsyncJob(job) => self.async_jobs.borrow_mut().push_back(job),
            Job::GenericJob(job) => self.generic_jobs.borrow_mut().push_back(job),
            // No host surface creates timer jobs (see module docs).
            Job::TimeoutJob(_) => {}
            Job::IntervalJob(_) => {}
            // Spec-optional host hook; queueing it would park the run
            // thread forever (see module docs).
            Job::FinalizationRegistryCleanupJob(_) => {}
            // `Job` is `#[non_exhaustive]`: every variant boa ships today
            // is matched explicitly above; a future variant must be given
            // its own deliberate arm. Until then it is dropped here.
            _ => {}
        }
    }

    fn run_jobs(self: Rc<Self>, context: &mut Context) -> JsResult<()> {
        let cell = RefCell::new(context);
        loop {
            let mut ran = false;

            // Async jobs first (module loads settle here), one at a time:
            // each may enqueue promise jobs the loop below picks up. The
            // takes are bound to locals FIRST: a for-scrutinee temporary
            // (the RefMut) would live through the loop in edition 2021 and
            // panic when a running job enqueues onto the same queue.
            let async_batch = std::mem::take(&mut *self.async_jobs.borrow_mut());
            for job in async_batch {
                ran = true;
                block_on(job.call(&cell))?;
            }

            let promise_batch = std::mem::take(&mut *self.promise_jobs.borrow_mut());
            for job in promise_batch {
                ran = true;
                job.call(&mut cell.borrow_mut())?;
            }

            let generic_batch = std::mem::take(&mut *self.generic_jobs.borrow_mut());
            for job in generic_batch {
                ran = true;
                job.call(&mut cell.borrow_mut())?;
            }

            if !ran {
                break;
            }
            cell.borrow_mut().clear_kept_objects();
        }
        Ok(())
    }
}
