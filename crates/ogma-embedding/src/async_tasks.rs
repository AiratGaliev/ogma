//! Runtime-owned bridge from Rust futures to owner-thread Promise settlement.
//!
//! Futures and executor wakeups never carry a JavaScript value or heap handle.
//! The worker side can only publish an owned completion payload tagged with a
//! generation-checked task identity. Promise values, roots and host registries
//! remain in the Runtime's owner-thread task table.
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};

use ogma_runtime::{ExternalMemoryCharge, HostHandle, Value};

use crate::{HostCallContext, HostError, HostFunctionRegistry, ToOgmaValue};

const TASK_ACTIVE: u8 = 0;
const TASK_COMPLETED: u8 = 1;
const TASK_CANCELLED: u8 = 2;
const TASK_MAILBOX_FAILED: u8 = 3;

/// Generation-checked identity for one Runtime-owned asynchronous Rust task.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct AsyncTaskId {
    id: u64,
    generation: u64,
}

impl AsyncTaskId {
    /// Monotonically increasing task identifier.
    #[must_use]
    pub const fn id(self) -> u64 {
        self.id
    }

    /// Generation paired with the identifier to reject stale completions.
    #[must_use]
    pub const fn generation(self) -> u64 {
        self.generation
    }
}

/// Error returned when a host-provided asynchronous executor cannot accept a task.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AsyncTaskExecutorError {
    message: String,
}

impl AsyncTaskExecutorError {
    /// Creates an executor error with a host-readable diagnostic.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Returns the executor diagnostic.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for AsyncTaskExecutorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for AsyncTaskExecutorError {}

/// Future accepted by the host-selected executor for polling and cancellation.
pub type HostTaskFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Host-owned cancellation handle for one submitted asynchronous task.
///
/// Implementations must make `abort` safe to call from the Runtime owner
/// thread and must stop polling/drop the task future. A completion racing with
/// cancellation is discarded by the bridge's task generation/state checks.
pub trait AsyncTaskAbortHandle: Send + Sync {
    /// Requests cancellation and releases the executor's ownership of the future.
    fn abort(&self);
}

/// Host-selected executor. Ogma does not create worker threads or an event loop.
///
/// `spawn` takes ownership of the task future. On error it must not retain or
/// poll that future. `wake` is called after a completion is posted and must be
/// thread-safe, non-blocking, and must schedule a later owner-thread pump rather
/// than re-entering the Runtime from the completing thread.
pub trait AsyncTaskExecutor: Send + Sync + 'static {
    /// Submits a future and returns its cancellation handle.
    fn spawn(
        &self,
        task_id: AsyncTaskId,
        future: HostTaskFuture,
    ) -> Result<Box<dyn AsyncTaskAbortHandle>, AsyncTaskExecutorError>;

    /// Notifies the host that owner-thread Promise settlement can make progress.
    fn wake(&self);
}

/// Rust-owned payload converted into a JavaScript value on the Runtime owner thread.
///
/// The bridge transfers only this `Send` Rust payload from the executor. It does
/// not transfer a JavaScript `Value`, heap pointer, host handle, or callback
/// closure to a worker thread. Conversion occurs only during an explicit host pump.
pub struct AsyncHostValue {
    payload: Box<dyn AsyncHostPayload>,
}

trait AsyncHostPayload: Send {
    fn into_value(self: Box<Self>, context: &mut HostCallContext<'_>) -> Result<Value, HostError>;
}

impl<T> AsyncHostPayload for T
where
    T: ToOgmaValue + Send + 'static,
{
    fn into_value(self: Box<Self>, context: &mut HostCallContext<'_>) -> Result<Value, HostError> {
        (*self).to_ogma_value(context)
    }
}

impl AsyncHostValue {
    /// Creates a completion payload from a Rust-owned value supported by Ogma bindings.
    pub fn new<T>(value: T) -> Self
    where
        T: ToOgmaValue + Send + 'static,
    {
        Self {
            payload: Box::new(value),
        }
    }

    /// Creates a JavaScript String rejection payload without touching the Runtime.
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self::new(message.into())
    }

    pub(crate) fn into_value(self, context: &mut HostCallContext<'_>) -> Result<Value, HostError> {
        self.payload.into_value(context)
    }
}

/// Completion produced by a Rust future.
///
/// The payload is converted into a Runtime value later, on the owner thread.
pub enum AsyncHostCompletion {
    /// Fulfil the exported JavaScript Promise with the converted value.
    Fulfilled(AsyncHostValue),
    /// Reject the exported JavaScript Promise with the converted reason.
    Rejected(AsyncHostValue),
}

/// Promise and Rust future returned by an asynchronous host callback.
pub struct AsyncHostCall {
    promise: Value,
    future: Pin<Box<dyn Future<Output = AsyncHostCompletion> + Send + 'static>>,
}

impl AsyncHostCall {
    /// Pairs an already-created pending Promise with its Rust future.
    ///
    /// The Promise must belong to the active Runtime and should be created with
    /// `HostCallContext::create_pending_promise`.
    pub fn new<F>(promise: Value, future: F) -> Self
    where
        F: Future<Output = AsyncHostCompletion> + Send + 'static,
    {
        Self {
            promise,
            future: Box::pin(future),
        }
    }

    pub(crate) fn into_parts(
        self,
    ) -> (
        Value,
        Pin<Box<dyn Future<Output = AsyncHostCompletion> + Send + 'static>>,
    ) {
        (self.promise, self.future)
    }
}

struct CompletionEnvelope {
    task_id: AsyncTaskId,
    completion: AsyncHostCompletion,
}

#[derive(Default)]
struct CompletionMailbox {
    queue: VecDeque<CompletionEnvelope>,
    closed: bool,
}

struct AsyncTaskRecord {
    promise: HostHandle,
    host_functions: HostFunctionRegistry,
    abort: Option<Box<dyn AsyncTaskAbortHandle>>,
    state: Arc<AtomicU8>,
    accounting: ExternalMemoryCharge,
}

/// Owner-thread record transferred to the PromiseJobs FIFO when a future completes.
pub(super) struct CompletedAsyncTask {
    pub(super) task_id: AsyncTaskId,
    pub(super) promise: HostHandle,
    pub(super) completion: AsyncHostCompletion,
    pub(super) host_functions: HostFunctionRegistry,
    pub(super) accounting: ExternalMemoryCharge,
}

/// Task table shared by all Contexts of one Runtime.
pub(super) struct AsyncTaskRegistry {
    capacity: usize,
    next_id: u64,
    next_generation: u64,
    tasks: HashMap<AsyncTaskId, AsyncTaskRecord>,
    mailbox: Arc<Mutex<CompletionMailbox>>,
    executor: Option<Arc<dyn AsyncTaskExecutor>>,
    closed: bool,
}

impl AsyncTaskRegistry {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            next_id: 1,
            next_generation: 1,
            tasks: HashMap::new(),
            mailbox: Arc::new(Mutex::new(CompletionMailbox::default())),
            executor: None,
            closed: false,
        }
    }

    pub(super) fn is_at_capacity(&self) -> bool {
        self.tasks.len() >= self.capacity
    }

    pub(super) fn set_executor(&mut self, executor: Option<Arc<dyn AsyncTaskExecutor>>) {
        if !self.closed {
            self.executor = executor;
        }
    }

    pub(super) fn has_executor(&self) -> bool {
        !self.closed && self.executor.is_some()
    }

    pub(super) fn pending_count(&self) -> usize {
        self.tasks.len()
    }

    pub(super) fn contains(&self, task_id: AsyncTaskId) -> bool {
        self.tasks.contains_key(&task_id)
    }

    pub(super) fn host_function_registries(&self) -> impl Iterator<Item = &HostFunctionRegistry> {
        self.tasks.values().map(|task| &task.host_functions)
    }

    pub(super) fn register(
        &mut self,
        context: &mut HostCallContext<'_>,
        promise: Value,
        future: Pin<Box<dyn Future<Output = AsyncHostCompletion> + Send + 'static>>,
        host_functions: HostFunctionRegistry,
    ) -> Result<AsyncTaskId, HostError> {
        if self.closed || self.is_at_capacity() {
            return Err(HostError::CallbackFailed);
        }
        if !context.is_pending_promise(promise) {
            return Err(HostError::InvalidCompletion);
        }
        let executor = self.executor.clone().ok_or(HostError::CallbackFailed)?;
        self.tasks
            .try_reserve(1)
            .map_err(|_| HostError::Runtime(ogma_runtime::HeapError::AllocationFailed))?;

        let id = self.next_id;
        let generation = self.next_generation;
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or(HostError::CallbackFailed)?;
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .ok_or(HostError::CallbackFailed)?;
        let task_id = AsyncTaskId { id, generation };
        let root = context.retain_value(promise).map_err(HostError::Runtime)?;
        let accounting = match context.charge_external_memory(
            std::mem::size_of::<AsyncTaskRecord>() + std::mem::size_of::<CompletionEnvelope>(),
        ) {
            Ok(accounting) => accounting,
            Err(error) => {
                let _ = context.release_root(root);
                return Err(HostError::Runtime(error));
            }
        };
        let root = root.into_host_handle();
        let state = Arc::new(AtomicU8::new(TASK_ACTIVE));
        self.tasks.insert(
            task_id,
            AsyncTaskRecord {
                promise: root,
                host_functions,
                abort: None,
                state: Arc::clone(&state),
                accounting,
            },
        );

        let mailbox = Arc::clone(&self.mailbox);
        let wake_executor = Arc::clone(&executor);
        let guarded = CatchUnwindFuture {
            future: Box::pin(future),
        };
        let task = async move {
            let completion = match guarded.await {
                Ok(completion) => completion,
                Err(()) => AsyncHostCompletion::Rejected(AsyncHostValue::error(
                    "Error: asynchronous Rust task panicked",
                )),
            };
            post_completion(
                &mailbox,
                &state,
                CompletionEnvelope {
                    task_id,
                    completion,
                },
                &wake_executor,
            );
        };
        let spawned = catch_unwind(AssertUnwindSafe(|| executor.spawn(task_id, Box::pin(task))));
        match spawned {
            Ok(Ok(abort)) => {
                if let Some(record) = self.tasks.get_mut(&task_id) {
                    record.abort = Some(abort);
                }
            }
            Ok(Err(error)) => {
                let state = self
                    .tasks
                    .get(&task_id)
                    .expect("task record was inserted before spawn")
                    .state
                    .clone();
                post_completion(
                    &self.mailbox,
                    &state,
                    CompletionEnvelope {
                        task_id,
                        completion: AsyncHostCompletion::Rejected(AsyncHostValue::error(format!(
                            "Error: asynchronous task executor rejected the task: {error}"
                        ))),
                    },
                    &executor,
                );
            }
            Err(_) => {
                let state = self
                    .tasks
                    .get(&task_id)
                    .expect("task record was inserted before spawn")
                    .state
                    .clone();
                post_completion(
                    &self.mailbox,
                    &state,
                    CompletionEnvelope {
                        task_id,
                        completion: AsyncHostCompletion::Rejected(AsyncHostValue::error(
                            "Error: asynchronous task executor panicked while spawning",
                        )),
                    },
                    &executor,
                );
            }
        }
        Ok(task_id)
    }

    pub(super) fn take_completed(
        &mut self,
        maximum: usize,
    ) -> Result<Vec<CompletedAsyncTask>, ogma_runtime::HeapError> {
        let mut completed = Vec::new();
        completed
            .try_reserve(maximum)
            .map_err(|_| ogma_runtime::HeapError::AllocationFailed)?;
        if maximum == 0 {
            return Ok(completed);
        }
        let mut failed = Vec::new();
        failed
            .try_reserve(self.tasks.len())
            .map_err(|_| ogma_runtime::HeapError::AllocationFailed)?;

        while completed.len() < maximum {
            // Pop under the mailbox lock, but drop stale envelopes after the
            // guard has gone away: an owned payload may have user-defined Drop.
            let envelope = self
                .mailbox
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .queue
                .pop_front();
            let Some(envelope) = envelope else {
                break;
            };
            let Some(record) = self.tasks.remove(&envelope.task_id) else {
                drop(envelope);
                continue;
            };
            if record.state.load(Ordering::Acquire) != TASK_COMPLETED {
                drop(envelope);
                continue;
            }
            completed.push(CompletedAsyncTask {
                task_id: envelope.task_id,
                promise: record.promise,
                completion: envelope.completion,
                host_functions: record.host_functions,
                accounting: record.accounting,
            });
        }

        if completed.len() < maximum {
            failed.extend(self.tasks.iter().filter_map(|(task_id, record)| {
                (record.state.load(Ordering::Acquire) == TASK_MAILBOX_FAILED).then_some(*task_id)
            }));
            failed.sort_unstable_by_key(|task_id| (task_id.id, task_id.generation));
            for task_id in failed.into_iter().take(maximum - completed.len()) {
                if let Some(record) = self.tasks.remove(&task_id) {
                    completed.push(CompletedAsyncTask {
                        task_id,
                        promise: record.promise,
                        completion: AsyncHostCompletion::Rejected(AsyncHostValue::error(
                            "Error: asynchronous task completion could not be queued",
                        )),
                        host_functions: record.host_functions,
                        accounting: record.accounting,
                    });
                }
            }
        }
        Ok(completed)
    }

    pub(super) fn cancel(&mut self, task_id: AsyncTaskId) -> Option<CompletedAsyncTask> {
        let mut mailbox = self
            .mailbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let record = self.tasks.remove(&task_id)?;
        record.state.store(TASK_CANCELLED, Ordering::Release);
        let queued_completion = mailbox
            .queue
            .iter()
            .position(|entry| entry.task_id == task_id)
            .and_then(|index| mailbox.queue.remove(index));
        drop(mailbox);
        drop(queued_completion);
        if let Some(abort) = record.abort {
            let _ = catch_unwind(AssertUnwindSafe(|| abort.abort()));
        }
        Some(CompletedAsyncTask {
            task_id,
            promise: record.promise,
            completion: AsyncHostCompletion::Rejected(AsyncHostValue::error(
                "AbortError: asynchronous host task was cancelled",
            )),
            host_functions: record.host_functions,
            accounting: record.accounting,
        })
    }

    pub(super) fn cancel_all(
        &mut self,
    ) -> Vec<(HostHandle, ExternalMemoryCharge, HostFunctionRegistry)> {
        let (queued_completions, records) = {
            let mut mailbox = self
                .mailbox
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let queued_completions = std::mem::take(&mut mailbox.queue);
            let records = self
                .tasks
                .drain()
                .map(|(_, record)| record)
                .collect::<Vec<_>>();
            for record in &records {
                record.state.store(TASK_CANCELLED, Ordering::Release);
            }
            (queued_completions, records)
        };
        drop(queued_completions);
        let mut released = Vec::with_capacity(records.len());
        for record in records {
            if let Some(abort) = record.abort {
                let _ = catch_unwind(AssertUnwindSafe(|| abort.abort()));
            }
            released.push((record.promise, record.accounting, record.host_functions));
        }
        released
    }

    pub(super) fn shutdown(
        &mut self,
    ) -> Vec<(HostHandle, ExternalMemoryCharge, HostFunctionRegistry)> {
        let released = self.cancel_all();
        self.closed = true;
        let mut mailbox = self
            .mailbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mailbox.closed = true;
        mailbox.queue.clear();
        self.executor = None;
        released
    }
}

fn post_completion(
    mailbox: &Arc<Mutex<CompletionMailbox>>,
    state: &AtomicU8,
    envelope: CompletionEnvelope,
    executor: &Arc<dyn AsyncTaskExecutor>,
) {
    post_completion_with_reservation(mailbox, state, envelope, executor, |queue| {
        queue.try_reserve(1).is_ok()
    });
}

fn post_completion_with_reservation(
    mailbox: &Arc<Mutex<CompletionMailbox>>,
    state: &AtomicU8,
    envelope: CompletionEnvelope,
    executor: &Arc<dyn AsyncTaskExecutor>,
    reserve_slot: impl FnOnce(&mut VecDeque<CompletionEnvelope>) -> bool,
) {
    // A failed reservation is itself an owner-thread event: the next pump
    // converts TASK_MAILBOX_FAILED into a Promise rejection. Wake the host for
    // both a queued completion and this allocation-failure fallback.
    let notify_owner = {
        let mut mailbox = mailbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if mailbox.closed || state.load(Ordering::Acquire) != TASK_ACTIVE {
            false
        } else if !reserve_slot(&mut mailbox.queue) {
            state.store(TASK_MAILBOX_FAILED, Ordering::Release);
            true
        } else {
            state.store(TASK_COMPLETED, Ordering::Release);
            mailbox.queue.push_back(envelope);
            true
        }
    };
    if notify_owner {
        let _ = catch_unwind(AssertUnwindSafe(|| executor.wake()));
    }
}

struct CatchUnwindFuture<F> {
    future: Pin<Box<F>>,
}

impl<F> Unpin for CatchUnwindFuture<F> {}

impl<F: Future> Future for CatchUnwindFuture<F> {
    type Output = Result<F::Output, ()>;

    fn poll(self: Pin<&mut Self>, context: &mut TaskContext<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match catch_unwind(AssertUnwindSafe(|| this.future.as_mut().poll(context))) {
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(_) => Poll::Ready(Err(())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct WakeCountingExecutor {
        wakes: AtomicUsize,
    }

    impl AsyncTaskExecutor for WakeCountingExecutor {
        fn spawn(
            &self,
            _task_id: AsyncTaskId,
            _future: HostTaskFuture,
        ) -> Result<Box<dyn AsyncTaskAbortHandle>, AsyncTaskExecutorError> {
            Err(AsyncTaskExecutorError::new(
                "the post-completion unit test does not spawn tasks",
            ))
        }

        fn wake(&self) {
            self.wakes.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn mailbox_allocation_failure_wakes_owner_for_rejection_fallback() {
        let mailbox = Arc::new(Mutex::new(CompletionMailbox::default()));
        let state = AtomicU8::new(TASK_ACTIVE);
        let executor = Arc::new(WakeCountingExecutor {
            wakes: AtomicUsize::new(0),
        });
        let task_id = AsyncTaskId {
            id: 1,
            generation: 1,
        };

        post_completion_with_reservation(
            &mailbox,
            &state,
            CompletionEnvelope {
                task_id,
                completion: AsyncHostCompletion::Rejected(AsyncHostValue::error(
                    "mailbox allocation failed",
                )),
            },
            &(executor.clone() as Arc<dyn AsyncTaskExecutor>),
            |_| false,
        );

        assert_eq!(state.load(Ordering::Acquire), TASK_MAILBOX_FAILED);
        assert!(
            mailbox
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .queue
                .is_empty()
        );
        assert_eq!(executor.wakes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn cancelled_or_closed_tasks_do_not_wake_the_owner() {
        let mailbox = Arc::new(Mutex::new(CompletionMailbox {
            queue: VecDeque::new(),
            closed: true,
        }));
        let state = AtomicU8::new(TASK_CANCELLED);
        let executor = Arc::new(WakeCountingExecutor {
            wakes: AtomicUsize::new(0),
        });
        let task_id = AsyncTaskId {
            id: 1,
            generation: 1,
        };

        post_completion_with_reservation(
            &mailbox,
            &state,
            CompletionEnvelope {
                task_id,
                completion: AsyncHostCompletion::Rejected(AsyncHostValue::error("late completion")),
            },
            &(executor.clone() as Arc<dyn AsyncTaskExecutor>),
            |_| panic!("closed mailbox must not reserve a slot"),
        );

        assert_eq!(executor.wakes.load(Ordering::Relaxed), 0);
        assert_eq!(state.load(Ordering::Acquire), TASK_CANCELLED);
    }
}
