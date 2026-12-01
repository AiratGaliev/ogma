//! Runtime-owned, host-driven ECMAScript job queue.
//!
//! This is the scheduling substrate for PromiseJobs. It deliberately does not
//! implement Promise objects or Node-specific queues; those remain separate
//! language/compatibility layers.

use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Instant;

use ogma_runtime::{ExternalMemoryCharge, HeapError, HostHandle};

use crate::{
    AsyncHostCompletion, AsyncHostValue, AsyncTaskId, ConfigurationError, Context,
    ExecutableModule, ExecutionCompletion, ExecutionInterruption, ExecutionRequest,
    HostCallContext, HostError, HostFunctionRegistry, InterpreterError, PersistentCompletion,
    PersistentHandle, Value,
};

#[derive(Default)]
pub(super) struct JobScheduler {
    pub(super) queue: VecDeque<PendingJob>,
    pub(super) active_promise_reaction_batch: Option<ActivePromiseReactionBatch>,
    pub(super) state: JobQueueState,
    pub(super) pumping: bool,
}

pub(super) struct ActivePromiseReactionBatch {
    pub(super) reactions: VecDeque<super::QueuedPromiseReaction>,
    pub(super) host_functions: HostFunctionRegistry,
    pub(super) accounting: ExternalMemoryCharge,
}

pub(super) struct PendingJob {
    pub(super) module: Option<Rc<ExecutableModule>>,
    pub(super) callback: Option<HostHandle>,
    pub(super) arguments: Vec<HostHandle>,
    pub(super) promise_child: Option<HostHandle>,
    pub(super) promise_rejected: bool,
    pub(super) async_task_id: Option<AsyncTaskId>,
    pub(super) async_promise: Option<HostHandle>,
    pub(super) async_completion: Option<AsyncHostCompletion>,
    pub(super) promise_reaction_batch: Option<VecDeque<super::QueuedPromiseReaction>>,
    pub(super) host_functions: HostFunctionRegistry,
    pub(super) accounting: ExternalMemoryCharge,
}

/// Lifecycle state of the Runtime's ECMAScript job queue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JobQueueState {
    /// New jobs are accepted and the host may pump queued jobs.
    #[default]
    Running,
    /// Jobs are retained, but no queued callback is dispatched.
    Paused,
    /// The queue is terminal; pending roots have been released.
    Shutdown,
}

/// Observable outcome of one bounded job-pump call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobPumpOutcome {
    /// At least one callback ran and the queue is now empty.
    Progress,
    /// No callback was runnable.
    Idle,
    /// The per-pump work budget was consumed while jobs remain.
    BudgetExhausted,
    /// The queue is paused.
    Paused,
    /// The queue has been shut down.
    Shutdown,
    /// A callback completed with a JavaScript Throw completion.
    JobThrew,
    /// A callback reached an execution cancellation/deadline/fuel boundary.
    Interrupted,
    /// No PromiseJob is runnable, but Rust futures are still awaiting host executor completion.
    PendingExternalWork,
}

/// Result of one host-driven bounded job-pump call.
#[derive(Clone, Debug)]
pub struct JobPumpReport {
    /// Observable pump outcome.
    pub outcome: JobPumpOutcome,
    /// Number of PromiseJob callbacks dispatched during this pump call.
    pub jobs_executed: usize,
    /// A thrown completion, promoted to a persistent Runtime root.
    ///
    /// The caller owns this handle and must release it through Context::release.
    pub completion: Option<PersistentCompletion>,
    /// Execution interruption, when a callback did not complete normally.
    pub interruption: Option<ExecutionInterruption>,
}

/// Failure to enqueue, pump or manage the Runtime job queue.
#[derive(Debug)]
pub enum JobQueueError {
    /// The configured pending-job capacity has been reached.
    QueueFull {
        /// Configured maximum pending jobs.
        capacity: usize,
    },
    /// The queue has entered terminal shutdown.
    ShuttingDown,
    /// A Context must load a verified module before it can enqueue callbacks.
    ModuleNotLoaded,
    /// The callback is neither a module function nor a live function in this Context's host registry.
    InvalidCallback,
    /// A queue/root allocation could not be reserved.
    AllocationFailed,
    /// A callback exceeds the supported argument limit.
    TooManyArguments {
        /// Actual callback argument count.
        count: usize,
        /// Maximum accepted arguments.
        maximum: usize,
    },
    /// A pump budget must be positive.
    InvalidPumpBudget,
    /// The relative time budget cannot be represented as a monotonic deadline.
    TimeBudgetOutOfRange,
    /// A pump call was re-entered for the same Runtime.
    ReentrantPump,
    /// A heap/root operation failed.
    Heap(HeapError),
    /// The interpreter rejected a callback execution.
    Interpreter(InterpreterError),
    /// Runtime execution options were invalid.
    Configuration(ConfigurationError),
}

impl std::fmt::Display for JobQueueError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for JobQueueError {}

impl From<HeapError> for JobQueueError {
    fn from(error: HeapError) -> Self {
        Self::Heap(error)
    }
}

impl From<InterpreterError> for JobQueueError {
    fn from(error: InterpreterError) -> Self {
        Self::Interpreter(error)
    }
}

impl Context<'_> {
    /// Enqueues a callable Function value as a FIFO Runtime job.
    ///
    /// The callback and arguments are promoted to persistent roots before the
    /// job becomes visible in the queue. A verified module dispatcher or the
    /// callback's generation-checked host token remains available to the job,
    /// so dropping this Context does not invalidate accepted callbacks while
    /// the parent Runtime remains alive.
    pub fn enqueue_promise_job(
        &mut self,
        callback: crate::Value,
        arguments: &[crate::Value],
    ) -> Result<(), JobQueueError> {
        if self.runtime.jobs.state == JobQueueState::Shutdown {
            return Err(JobQueueError::ShuttingDown);
        }
        let capacity = self.runtime.config.max_pending_jobs;
        if self.pending_promise_jobs() >= capacity {
            return Err(JobQueueError::QueueFull { capacity });
        }
        if arguments.len() > crate::MAX_HOST_ARGUMENTS {
            return Err(JobQueueError::TooManyArguments {
                count: arguments.len(),
                maximum: crate::MAX_HOST_ARGUMENTS,
            });
        }

        if self.loaded_modules.is_empty() {
            return Err(JobQueueError::ModuleNotLoaded);
        }
        let module = if let Some(token) = self.runtime.heap.host_function_token(callback)? {
            self.host_functions
                .snapshot_token(token)
                .map_err(|_| JobQueueError::InvalidCallback)?;
            self.loaded_modules
                .last()
                .map(|entry| Rc::clone(&entry.executable))
                .ok_or(JobQueueError::ModuleNotLoaded)?
        } else {
            let mut owner = None;
            for candidate in self.loaded_modules.iter().rev() {
                if candidate
                    .executable
                    .contains_callable(&self.runtime.heap, callback)?
                {
                    owner = Some(Rc::clone(&candidate.executable));
                    break;
                }
            }
            owner.ok_or(JobQueueError::InvalidCallback)?
        };

        self.runtime
            .jobs
            .queue
            .try_reserve(1)
            .map_err(|_| JobQueueError::AllocationFailed)?;
        let mut argument_roots = Vec::new();
        argument_roots
            .try_reserve_exact(arguments.len())
            .map_err(|_| JobQueueError::AllocationFailed)?;

        let accounted_bytes = std::mem::size_of::<PendingJob>()
            .checked_add(
                argument_roots
                    .capacity()
                    .checked_mul(std::mem::size_of::<HostHandle>())
                    .ok_or(JobQueueError::AllocationFailed)?,
            )
            .ok_or(JobQueueError::AllocationFailed)?;
        let accounting = self.runtime.heap.charge_external_memory(accounted_bytes)?;
        let callback_root = match self.runtime.heap.retain_host_value(callback) {
            Ok(root) => root,
            Err(error) => {
                let _ = self.runtime.heap.release_external_memory(accounting);
                return Err(JobQueueError::Heap(error));
            }
        };
        for argument in arguments {
            match self.runtime.heap.retain_host_value(*argument) {
                Ok(root) => argument_roots.push(root),
                Err(error) => {
                    for root in argument_roots.drain(..) {
                        let _ = self.runtime.heap.release_host_handle(root);
                    }
                    let _ = self.runtime.heap.release_host_handle(callback_root);
                    let _ = self.runtime.heap.release_external_memory(accounting);
                    return Err(JobQueueError::Heap(error));
                }
            }
        }

        self.runtime.jobs.queue.push_back(PendingJob {
            module: Some(module),
            callback: Some(callback_root),
            arguments: argument_roots,
            promise_child: None,
            promise_rejected: false,
            async_task_id: None,
            async_promise: None,
            async_completion: None,
            promise_reaction_batch: None,
            host_functions: self.host_functions.clone(),
            accounting,
        });
        Ok(())
    }

    /// Dispatches up to max_jobs callbacks on the Runtime owner thread.
    ///
    /// None uses EngineConfig.max_jobs_per_pump. Budget exhaustion is reported
    /// distinctly from Idle, and remaining jobs retain FIFO order.
    pub fn pump_promise_jobs(
        &mut self,
        max_jobs: Option<usize>,
    ) -> Result<JobPumpReport, JobQueueError> {
        self.pump_promise_jobs_with_request(max_jobs, ExecutionRequest::default())
    }

    /// Dispatches queued callbacks with host-supplied cancellation and time limits.
    ///
    /// Cancellation is observed by the existing interpreter at its normal
    /// safepoints. A job that completes as Interrupted is removed and its
    /// retained roots are released; later FIFO jobs remain queued.
    pub fn pump_promise_jobs_with_request(
        &mut self,
        max_jobs: Option<usize>,
        request: ExecutionRequest,
    ) -> Result<JobPumpReport, JobQueueError> {
        let configured_budget = self.runtime.config.max_jobs_per_pump;
        let budget = max_jobs.unwrap_or(configured_budget);
        if budget == 0 || budget > configured_budget {
            return Err(JobQueueError::InvalidPumpBudget);
        }
        match self.runtime.jobs.state {
            JobQueueState::Paused => {
                return Ok(JobPumpReport::new(JobPumpOutcome::Paused, 0));
            }
            JobQueueState::Shutdown => {
                return Ok(JobPumpReport::new(JobPumpOutcome::Shutdown, 0));
            }
            JobQueueState::Running => {}
        }
        if self.runtime.jobs.pumping {
            return Err(JobQueueError::ReentrantPump);
        }
        let request = normalize_execution_request(request)?;
        request
            .options(&self.runtime.config)
            .map_err(JobQueueError::Configuration)?;

        self.runtime.jobs.pumping = true;
        let result = self.pump_promise_jobs_inner(budget, &request);
        self.runtime.jobs.pumping = false;
        result
    }

    /// Repeatedly pumps bounded turns until the queue is idle or total work is exhausted.
    ///
    /// Each turn is capped by EngineConfig.max_jobs_per_pump. None uses the
    /// configured pending-job capacity as the total-work budget.
    pub fn run_promise_jobs_until_idle(
        &mut self,
        total_budget: Option<usize>,
    ) -> Result<JobPumpReport, JobQueueError> {
        self.run_promise_jobs_until_idle_with_request(total_budget, ExecutionRequest::default())
    }

    /// Drains bounded turns while applying the same cancellation/deadline policy to each job.
    pub fn run_promise_jobs_until_idle_with_request(
        &mut self,
        total_budget: Option<usize>,
        request: ExecutionRequest,
    ) -> Result<JobPumpReport, JobQueueError> {
        let total_budget = match total_budget {
            Some(0) => return Err(JobQueueError::InvalidPumpBudget),
            Some(budget) => budget,
            None => self.runtime.config.max_pending_jobs.max(1),
        };
        let request = normalize_execution_request(request)?;
        request
            .options(&self.runtime.config)
            .map_err(JobQueueError::Configuration)?;

        let mut jobs_executed = 0;
        while jobs_executed < total_budget {
            let turn_budget =
                (total_budget - jobs_executed).min(self.runtime.config.max_jobs_per_pump);
            let mut turn =
                self.pump_promise_jobs_with_request(Some(turn_budget), request.clone())?;
            jobs_executed += turn.jobs_executed;
            turn.jobs_executed = jobs_executed;
            if turn.outcome != JobPumpOutcome::BudgetExhausted {
                return Ok(turn);
            }
        }

        // A Future may complete while the final callback of this bounded
        // turn is executing. Transfer such completions before deciding whether
        // the host has runnable work or is genuinely waiting on external work.
        self.flush_async_task_completions()?;
        let outcome = if self.pending_promise_jobs() == 0 {
            if self.pending_async_tasks() > 0 {
                JobPumpOutcome::PendingExternalWork
            } else {
                JobPumpOutcome::Progress
            }
        } else {
            JobPumpOutcome::BudgetExhausted
        };
        Ok(JobPumpReport::new(outcome, jobs_executed))
    }

    fn flush_async_task_completions(&mut self) -> Result<usize, JobQueueError> {
        let active_batch_slots =
            usize::from(self.runtime.jobs.active_promise_reaction_batch.is_some());
        let remaining = self
            .runtime
            .config
            .max_pending_jobs
            .saturating_sub(self.runtime.jobs.queue.len())
            .saturating_sub(self.pending_promise_reactions_across_registries())
            .saturating_sub(active_batch_slots);
        if remaining == 0 {
            return Ok(0);
        }
        self.runtime
            .jobs
            .queue
            .try_reserve(remaining)
            .map_err(|_| JobQueueError::AllocationFailed)?;
        let completed = self
            .runtime
            .async_tasks
            .borrow_mut()
            .take_completed(remaining)
            .map_err(JobQueueError::Heap)?;
        if completed.is_empty() {
            return Ok(0);
        }
        let count = completed.len();
        for task in completed {
            self.runtime.jobs.queue.push_back(PendingJob {
                module: None,
                callback: None,
                arguments: Vec::new(),
                promise_child: None,
                promise_rejected: false,
                async_task_id: Some(task.task_id),
                async_promise: Some(task.promise),
                async_completion: Some(task.completion),
                promise_reaction_batch: None,
                host_functions: task.host_functions,
                accounting: task.accounting,
            });
        }
        Ok(count)
    }

    /// Retains a Promise settlement's reactions as one bounded FIFO continuation.
    ///
    /// The executing job's queue slot is reused for the continuation. Older
    /// staged reactions are flushed first while that slot remains reserved.
    /// An active batch is extended only when no older FIFO entry or staged
    /// reaction could be overtaken.
    fn enqueue_settled_promise_reaction_batch(
        &mut self,
        mut job: PendingJob,
        registry: &HostFunctionRegistry,
        reactions: Vec<ogma_runtime::PromiseReaction>,
    ) -> Result<(), JobQueueError> {
        let batch = match registry.queue_promise_reaction_batch(&mut self.runtime.heap, reactions) {
            Ok(batch) => batch,
            Err(error) => {
                let _ = release_job_roots(&mut self.runtime.heap, job);
                return Err(map_promise_reaction_error(error));
            }
        };
        if batch.is_empty() {
            return release_job_roots(&mut self.runtime.heap, job)
                .map_err(JobQueueError::Heap);
        }

        let can_extend_active_batch = self
            .runtime
            .jobs
            .active_promise_reaction_batch
            .as_ref()
            .is_some_and(|active| {
                active.host_functions.registry_id() == registry.registry_id()
            })
            && self.runtime.jobs.queue.is_empty()
            && self.pending_promise_reactions_across_registries() == 0;
        if can_extend_active_batch {
            let active = self
                .runtime
                .jobs
                .active_promise_reaction_batch
                .as_mut()
                .expect("active batch was checked above");
            active.reactions.extend(batch);
            return release_job_roots(&mut self.runtime.heap, job)
                .map_err(JobQueueError::Heap);
        }

        if let Err(error) = self.flush_pending_promise_reactions_with_reserved_slots(1) {
            for reaction in batch {
                let _ = super::release_queued_promise_reaction(&mut self.runtime.heap, reaction);
            }
            let _ = release_job_roots(&mut self.runtime.heap, job);
            return Err(error);
        }
        let capacity = self.runtime.config.max_pending_jobs;
        if self.pending_promise_jobs() >= capacity {
            for reaction in batch {
                let _ = super::release_queued_promise_reaction(&mut self.runtime.heap, reaction);
            }
            release_job_roots(&mut self.runtime.heap, job).map_err(JobQueueError::Heap)?;
            return Err(JobQueueError::QueueFull { capacity });
        }

        if let Err(error) =
            release_job_roots_preserving_accounting(&mut self.runtime.heap, &mut job)
        {
            for reaction in batch {
                let _ = super::release_queued_promise_reaction(&mut self.runtime.heap, reaction);
            }
            let _ = self.runtime.heap.release_external_memory(job.accounting);
            return Err(JobQueueError::Heap(error));
        }
        job.module = None;
        job.async_task_id = None;
        job.async_completion = None;
        job.promise_reaction_batch = Some(batch);
        job.host_functions = registry.clone();
        self.runtime.jobs.queue.push_back(job);
        Ok(())
    }

    /// Cancels one Rust future. Its Promise rejection is delivered by the next explicit pump.
    ///
    /// Returns `QueueFull` without cancelling the task when the bounded PromiseJobs
    /// queue (including staged reactions) has no capacity for the rejection job.
    pub fn cancel_async_task(&mut self, task_id: AsyncTaskId) -> Result<bool, JobQueueError> {
        if let Some(job) = self
            .runtime
            .jobs
            .queue
            .iter_mut()
            .find(|job| job.async_task_id == Some(task_id))
        {
            job.async_completion = Some(AsyncHostCompletion::Rejected(AsyncHostValue::error(
                "AbortError: asynchronous host task was cancelled",
            )));
            job.async_task_id = None;
            return Ok(true);
        }
        if !self.runtime.async_tasks.borrow().contains(task_id) {
            return Ok(false);
        }
        let capacity = self.runtime.config.max_pending_jobs;
        if self.pending_promise_jobs() >= capacity {
            return Err(JobQueueError::QueueFull { capacity });
        }
        self.runtime
            .jobs
            .queue
            .try_reserve(1)
            .map_err(|_| JobQueueError::AllocationFailed)?;
        let Some(task) = self.runtime.async_tasks.borrow_mut().cancel(task_id) else {
            return Ok(false);
        };
        self.runtime.jobs.queue.push_back(PendingJob {
            module: None,
            callback: None,
            arguments: Vec::new(),
            promise_child: None,
            promise_rejected: false,
            async_task_id: Some(task.task_id),
            async_promise: Some(task.promise),
            async_completion: Some(task.completion),
            promise_reaction_batch: None,
            host_functions: task.host_functions,
            accounting: task.accounting,
        });
        Ok(true)
    }

    fn take_active_promise_reaction_job(&mut self) -> Result<Option<PendingJob>, JobQueueError> {
        let Some(mut batch) = self.runtime.jobs.active_promise_reaction_batch.take() else {
            return Ok(None);
        };
        let Some(reaction) = batch.reactions.pop_front() else {
            self.runtime
                .heap
                .release_external_memory(batch.accounting)
                .map_err(JobQueueError::Heap)?;
            return Ok(None);
        };
        let host_functions = batch.host_functions.clone();
        if batch.reactions.is_empty() {
            if let Err(error) = self.runtime.heap.release_external_memory(batch.accounting) {
                let _ = super::release_queued_promise_reaction(&mut self.runtime.heap, reaction);
                return Err(JobQueueError::Heap(error));
            }
        } else {
            self.runtime.jobs.active_promise_reaction_batch = Some(batch);
        }
        self.promise_reaction_to_pending_job(&host_functions, reaction)
            .map(Some)
    }

    fn pump_promise_jobs_inner(
        &mut self,
        budget: usize,
        request: &ExecutionRequest,
    ) -> Result<JobPumpReport, JobQueueError> {
        let mut jobs_executed = 0;
        while jobs_executed < budget {
            let mut job = if self.runtime.jobs.active_promise_reaction_batch.is_some() {
                // Finish the remaining reactions of the current settlement
                // before dispatching any later FIFO entries.
                self.take_active_promise_reaction_job()?
                    .expect("active Promise reaction batch contains work")
            } else {
                // Older staged reactions enter the FIFO before newly observed
                // executor completions and before the next queued job.
                self.flush_pending_promise_reactions()?;
                self.flush_async_task_completions()?;
                let Some(mut queued) = self.runtime.jobs.queue.pop_front() else {
                    let outcome = if self.pending_async_tasks() > 0 {
                        JobPumpOutcome::PendingExternalWork
                    } else if jobs_executed == 0 {
                        JobPumpOutcome::Idle
                    } else {
                        JobPumpOutcome::Progress
                    };
                    return Ok(JobPumpReport::new(outcome, jobs_executed));
                };
                if let Some(reactions) = queued.promise_reaction_batch.take() {
                    if reactions.is_empty() {
                        release_job_roots(&mut self.runtime.heap, queued)?;
                        continue;
                    }
                    self.runtime.jobs.active_promise_reaction_batch =
                        Some(ActivePromiseReactionBatch {
                            reactions,
                            host_functions: queued.host_functions.clone(),
                            accounting: queued.accounting,
                        });
                    self.take_active_promise_reaction_job()?
                        .expect("new Promise reaction batch contains work")
                } else {
                    queued
                }
            };
            let job_host_functions = job.host_functions.clone();

            if let Some(completion) = job.async_completion.take() {
                let host = job.host_functions.clone();
                // The completion job has already been removed from the FIFO.
                // Recompute capacity now, otherwise its own queue slot would
                // incorrectly consume the last PromiseJobs slot while settling
                // reactions attached to the pending Promise.
                self.refresh_promise_reaction_capacity(&host);
                let Some(promise_root) = job.async_promise else {
                    let _ = release_job_roots(&mut self.runtime.heap, job);
                    return Err(JobQueueError::Interpreter(
                        InterpreterError::InvalidMetadata(
                            "asynchronous Promise completion is missing its Promise root"
                                .to_owned(),
                        ),
                    ));
                };
                let promise = match self.runtime.heap.resolve_host_handle(promise_root) {
                    Ok(promise) => promise,
                    Err(error) => {
                        let _ = release_job_roots(&mut self.runtime.heap, job);
                        return Err(JobQueueError::Heap(error));
                    }
                };
                let (value_root, rejected) =
                    match materialize_async_completion(&mut self.runtime.heap, completion) {
                        Ok(result) => result,
                        Err(error) => {
                            let _ = release_job_roots(&mut self.runtime.heap, job);
                            return Err(error);
                        }
                    };
                let value = match self.runtime.heap.resolve_host_handle(value_root) {
                    Ok(value) => value,
                    Err(error) => {
                        let _ = self.runtime.heap.release_host_handle(value_root);
                        let _ = release_job_roots(&mut self.runtime.heap, job);
                        return Err(JobQueueError::Heap(error));
                    }
                };
                let state = if rejected {
                    ogma_runtime::PromiseState::Rejected(value)
                } else {
                    ogma_runtime::PromiseState::Fulfilled(value)
                };
                let reactions = match self.runtime.heap.settle_promise(promise, state) {
                    Ok(reactions) => reactions,
                    Err(error) => {
                        let _ = self.runtime.heap.release_host_handle(value_root);
                        let _ = release_job_roots(&mut self.runtime.heap, job);
                        return Err(JobQueueError::Heap(error));
                    }
                };
                if let Err(error) = self.runtime.heap.release_host_handle(value_root) {
                    let _ = release_job_roots(&mut self.runtime.heap, job);
                    return Err(JobQueueError::Heap(error));
                }
                let batch =
                    match host.queue_promise_reaction_batch(&mut self.runtime.heap, reactions) {
                        Ok(batch) => batch,
                        Err(error) => {
                            let _ = release_job_roots(&mut self.runtime.heap, job);
                            return Err(map_promise_reaction_error(error));
                        }
                    };
                if batch.is_empty() {
                    release_job_roots(&mut self.runtime.heap, job)?;
                    jobs_executed += 1;
                    self.flush_pending_promise_reactions_for(&host)?;
                    continue;
                }
                job.promise_reaction_batch = Some(batch);
                if let Err(error) = self.flush_pending_promise_reactions_with_reserved_slots(1) {
                    let _ = release_job_roots(&mut self.runtime.heap, job);
                    return Err(error);
                }
                let Some(promise_root) = job.async_promise.take() else {
                    let _ = release_job_roots(&mut self.runtime.heap, job);
                    return Err(JobQueueError::Interpreter(
                        InterpreterError::InvalidMetadata(
                            "asynchronous Promise completion lost its Promise root".to_owned(),
                        ),
                    ));
                };
                if let Err(error) = self.runtime.heap.release_host_handle(promise_root) {
                    let _ = release_job_roots(&mut self.runtime.heap, job);
                    return Err(JobQueueError::Heap(error));
                }
                job.async_task_id = None;
                if self.runtime.jobs.queue.try_reserve(1).is_err() {
                    let _ = release_job_roots(&mut self.runtime.heap, job);
                    return Err(JobQueueError::AllocationFailed);
                }
                self.runtime.jobs.queue.push_back(job);
                jobs_executed += 1;
                continue;
            }

            let arguments = match job
                .arguments
                .iter()
                .map(|root| self.runtime.heap.resolve_host_handle(*root))
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(arguments) => arguments,
                Err(error) => {
                    let _ = release_job_roots(&mut self.runtime.heap, job);
                    return Err(JobQueueError::Heap(error));
                }
            };

            let options = request
                .options(&self.runtime.config)
                .map_err(JobQueueError::Configuration)?;
            self.refresh_promise_reaction_capacity(&job_host_functions);
            let mut host = job_host_functions.clone();

            let (completion, instructions_executed) = if let Some(callback_root) = job.callback {
                let callback = match self.runtime.heap.resolve_host_handle(callback_root) {
                    Ok(value) => value,
                    Err(error) => {
                        let _ = release_job_roots(&mut self.runtime.heap, job);
                        return Err(JobQueueError::Heap(error));
                    }
                };
                let Some(module) = job.module.as_ref() else {
                    let _ = release_job_roots(&mut self.runtime.heap, job);
                    return Err(JobQueueError::Interpreter(
                        InterpreterError::InvalidMetadata(
                            "callable PromiseJob is missing its executable module".to_owned(),
                        ),
                    ));
                };
                let execution = match module.execute_callable(
                    &mut self.runtime.heap,
                    callback,
                    &arguments,
                    &mut host,
                    options,
                ) {
                    Ok(report) => report,
                    Err(error) => {
                        let _ = release_job_roots(&mut self.runtime.heap, job);
                        self.flush_pending_promise_reactions_for(&job_host_functions)?;
                        return Err(JobQueueError::Interpreter(error));
                    }
                };
                (execution.completion, execution.instructions_executed)
            } else {
                if job.promise_child.is_none() || arguments.len() != 1 {
                    let _ = release_job_roots(&mut self.runtime.heap, job);
                    return Err(JobQueueError::Interpreter(
                        InterpreterError::InvalidMetadata(
                            "Promise reaction job must have one argument and a child Promise"
                                .to_owned(),
                        ),
                    ));
                }
                let value = arguments[0];
                let completion = if job.promise_rejected {
                    ExecutionCompletion::Throw(value)
                } else {
                    ExecutionCompletion::Return(value)
                };
                (completion, 0)
            };

            if let Some(child_root) = job.promise_child {
                let child = match self.runtime.heap.resolve_host_handle(child_root) {
                    Ok(value) => value,
                    Err(error) => {
                        let _ = release_job_roots(&mut self.runtime.heap, job);
                        return Err(JobQueueError::Heap(error));
                    }
                };
                let mut interrupted = None;
                let reactions = match completion {
                    ExecutionCompletion::Return(value) => {
                        if self.runtime.heap.is_promise(value) {
                            self.runtime.heap.promise_forward_to(value, child)
                        } else {
                            self.runtime.heap.settle_promise(
                                child,
                                ogma_runtime::PromiseState::Fulfilled(value),
                            )
                        }
                    }
                    ExecutionCompletion::Throw(reason) => self.runtime.heap.settle_promise(
                        child,
                        ogma_runtime::PromiseState::Rejected(reason),
                    ),
                    ExecutionCompletion::Interrupted(reason) => {
                        if instructions_executed == 0 && job.callback.is_some() {
                            self.runtime.jobs.queue.push_front(job);
                            return Ok(JobPumpReport {
                                outcome: JobPumpOutcome::Interrupted,
                                jobs_executed,
                                completion: None,
                                interruption: Some(reason),
                            });
                        }
                        interrupted = Some(reason);
                        self.runtime.heap.settle_promise(
                            child,
                            ogma_runtime::PromiseState::Rejected(Value::undefined()),
                        )
                    }
                };
                let reactions = match reactions {
                    Ok(reactions) => reactions,
                    Err(error) => {
                        let _ = release_job_roots(&mut self.runtime.heap, job);
                        return Err(JobQueueError::Heap(error));
                    }
                };
                self.enqueue_settled_promise_reaction_batch(
                    job,
                    &job_host_functions,
                    reactions,
                )?;
                jobs_executed += 1;
                self.flush_pending_promise_reactions_for(&job_host_functions)?;
                if let Some(reason) = interrupted {
                    return Ok(JobPumpReport {
                        outcome: JobPumpOutcome::Interrupted,
                        jobs_executed,
                        completion: None,
                        interruption: Some(reason),
                    });
                }
                continue;
            }

            match completion {
                ExecutionCompletion::Return(_) => {
                    release_job_roots(&mut self.runtime.heap, job)?;
                    jobs_executed += 1;
                }
                ExecutionCompletion::Throw(value) => {
                    let persistent = match self.runtime.heap.retain_host_value(value) {
                        Ok(handle) => PersistentHandle(handle),
                        Err(error) => {
                            let _ = release_job_roots(&mut self.runtime.heap, job);
                            return Err(JobQueueError::Heap(error));
                        }
                    };
                    release_job_roots(&mut self.runtime.heap, job)?;
                    jobs_executed += 1;
                    self.flush_pending_promise_reactions_for(&job_host_functions)?;
                    return Ok(JobPumpReport {
                        outcome: JobPumpOutcome::JobThrew,
                        jobs_executed,
                        completion: Some(PersistentCompletion::Throw(persistent)),
                        interruption: None,
                    });
                }
                ExecutionCompletion::Interrupted(reason) => {
                    if instructions_executed == 0 {
                        self.runtime.jobs.queue.push_front(job);
                        return Ok(JobPumpReport {
                            outcome: JobPumpOutcome::Interrupted,
                            jobs_executed,
                            completion: None,
                            interruption: Some(reason),
                        });
                    }
                    release_job_roots(&mut self.runtime.heap, job)?;
                    jobs_executed += 1;
                    self.flush_pending_promise_reactions_for(&job_host_functions)?;
                    return Ok(JobPumpReport {
                        outcome: JobPumpOutcome::Interrupted,
                        jobs_executed,
                        completion: None,
                        interruption: Some(reason),
                    });
                }
            }
            self.flush_pending_promise_reactions_for(&job_host_functions)?;
        }

        // A Future may complete during the last callback of this bounded turn.
        // Transfer it now so the host is told to pump again instead of waiting
        // for a wake that has already been delivered.
        if self.runtime.jobs.active_promise_reaction_batch.is_none() {
            self.flush_async_task_completions()?;
        }
        let outcome = if self.pending_promise_jobs() == 0 {
            if self.pending_async_tasks() > 0 {
                JobPumpOutcome::PendingExternalWork
            } else {
                JobPumpOutcome::Progress
            }
        } else {
            JobPumpOutcome::BudgetExhausted
        };
        Ok(JobPumpReport::new(outcome, jobs_executed))
    }

    /// Pauses dispatch while retaining pending jobs and their Runtime roots.
    pub fn pause_promise_jobs(&mut self) {
        if self.runtime.jobs.state == JobQueueState::Running {
            self.runtime.jobs.state = JobQueueState::Paused;
        }
    }

    /// Resumes a paused queue; a shut-down queue cannot be restarted.
    pub fn resume_promise_jobs(&mut self) {
        if self.runtime.jobs.state == JobQueueState::Paused {
            self.runtime.jobs.state = JobQueueState::Running;
        }
    }

    /// Cancels all pending jobs and releases their callback/argument/task roots.
    pub fn cancel_pending_promise_jobs(&mut self) -> Result<usize, JobQueueError> {
        let mut cancelled = 0;
        let mut first_error = None;
        for (root, accounting, host_functions) in self.runtime.async_tasks.borrow_mut().cancel_all()
        {
            match host_functions.cancel_promise_reactions(&mut self.runtime.heap) {
                Ok(reactions) => cancelled += reactions,
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
            if let Err(error) = self.runtime.heap.release_host_handle(root) {
                first_error.get_or_insert(error);
            }
            if let Err(error) = self.runtime.heap.release_external_memory(accounting) {
                first_error.get_or_insert(error);
            }
            cancelled += 1;
        }
        if let Some(batch) = self.runtime.jobs.active_promise_reaction_batch.take() {
            match batch
                .host_functions
                .cancel_promise_reactions(&mut self.runtime.heap)
            {
                Ok(reactions) => cancelled += reactions,
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
            for reaction in batch.reactions {
                if let Err(error) =
                    super::release_queued_promise_reaction(&mut self.runtime.heap, reaction)
                {
                    first_error.get_or_insert(error);
                }
            }
            if let Err(error) = self.runtime.heap.release_external_memory(batch.accounting) {
                first_error.get_or_insert(error);
            }
            cancelled += 1;
        }
        while let Some(job) = self.runtime.jobs.queue.pop_front() {
            match job
                .host_functions
                .cancel_promise_reactions(&mut self.runtime.heap)
            {
                Ok(reactions) => cancelled += reactions,
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
            if let Err(error) = release_job_roots(&mut self.runtime.heap, job) {
                first_error.get_or_insert(error);
            }
            cancelled += 1;
        }
        match self
            .host_functions
            .cancel_promise_reactions(&mut self.runtime.heap)
        {
            Ok(reactions) => cancelled += reactions,
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(cancelled), |error| Err(JobQueueError::Heap(error)))
    }

    /// Irreversibly shuts down the queue and releases every pending job root.
    pub fn shutdown_promise_jobs(&mut self) -> Result<(), JobQueueError> {
        if self.runtime.jobs.pumping {
            return Err(JobQueueError::ReentrantPump);
        }
        self.runtime.jobs.state = JobQueueState::Shutdown;
        let mut first_error = None;
        for (root, accounting, host_functions) in self.runtime.async_tasks.borrow_mut().shutdown() {
            if let Err(error) = host_functions.cancel_promise_reactions(&mut self.runtime.heap) {
                first_error.get_or_insert(JobQueueError::Heap(error));
            }
            if let Err(error) = self.runtime.heap.release_host_handle(root) {
                first_error.get_or_insert(JobQueueError::Heap(error));
            }
            if let Err(error) = self.runtime.heap.release_external_memory(accounting) {
                first_error.get_or_insert(JobQueueError::Heap(error));
            }
        }
        if let Err(error) = self.cancel_pending_promise_jobs() {
            first_error.get_or_insert(error);
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Returns queued jobs, staged reactions and any active settlement continuation.
    #[must_use]
    pub fn pending_promise_jobs(&self) -> usize {
        self.runtime
            .jobs
            .queue
            .len()
            .saturating_add(
                if self.runtime.jobs.active_promise_reaction_batch.is_some() {
                    1
                } else {
                    0
                },
            )
            .saturating_add(self.pending_promise_reactions_across_registries())
    }

    /// Returns the current job-queue lifecycle state.
    #[must_use]
    pub const fn promise_job_state(&self) -> JobQueueState {
        self.runtime.jobs.state
    }
}

impl JobPumpReport {
    fn new(outcome: JobPumpOutcome, jobs_executed: usize) -> Self {
        Self {
            outcome,
            jobs_executed,
            completion: None,
            interruption: None,
        }
    }
}

fn normalize_execution_request(
    mut request: ExecutionRequest,
) -> Result<ExecutionRequest, JobQueueError> {
    if let Some(time_budget) = request.time_budget.take() {
        let budget_deadline = Instant::now()
            .checked_add(time_budget)
            .ok_or(JobQueueError::TimeBudgetOutOfRange)?;
        request.deadline = Some(
            request
                .deadline
                .map_or(budget_deadline, |deadline| deadline.min(budget_deadline)),
        );
    }
    Ok(request)
}

fn map_promise_reaction_error(error: crate::HostError) -> JobQueueError {
    match error {
        crate::HostError::Runtime(error) => JobQueueError::Heap(error),
        crate::HostError::Denied => JobQueueError::Interpreter(
            InterpreterError::HostCapabilityDenied("PromiseJob enqueue".to_owned()),
        ),
        crate::HostError::WrongRuntime => {
            JobQueueError::Interpreter(InterpreterError::HostRuntimeMismatch)
        }
        crate::HostError::Throw(_) | crate::HostError::InvalidCompletion => {
            JobQueueError::Interpreter(InterpreterError::InvalidHostCompletion)
        }
        crate::HostError::Panicked => {
            JobQueueError::Interpreter(InterpreterError::HostCallbackPanicked)
        }
        crate::HostError::CallbackFailed => {
            JobQueueError::Interpreter(InterpreterError::HostCallbackFailed)
        }
    }
}

fn materialize_async_completion(
    heap: &mut crate::Heap,
    completion: AsyncHostCompletion,
) -> Result<(HostHandle, bool), JobQueueError> {
    let (payload, initially_rejected) = match completion {
        AsyncHostCompletion::Fulfilled(payload) => (payload, false),
        AsyncHostCompletion::Rejected(payload) => (payload, true),
    };
    let converted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        HostCallContext::with_completion_context(heap, |context| {
            let (value, rejected) = match payload.into_value(context) {
                Ok(value) => (value, initially_rejected),
                Err(HostError::Throw(value)) => (value, true),
                Err(error) => (
                    context
                        .create_string(&format!(
                            "Error: asynchronous result conversion failed: {error:?}"
                        ))
                        .map_err(HostError::Runtime)?,
                    true,
                ),
            };
            let root = context.retain_value(value).map_err(HostError::Runtime)?;
            Ok::<_, HostError>((root.into_host_handle(), rejected))
        })
    }));
    match converted {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(error)) => materialize_async_rejection(
            heap,
            format!("Error: asynchronous result conversion failed: {error:?}"),
        ),
        Err(_) => materialize_async_rejection(
            heap,
            "Error: asynchronous host completion conversion panicked".to_owned(),
        ),
    }
}

fn materialize_async_rejection(
    heap: &mut crate::Heap,
    message: String,
) -> Result<(HostHandle, bool), JobQueueError> {
    HostCallContext::with_completion_context(heap, |context| {
        let value = context
            .create_string(&message)
            .map_err(JobQueueError::Heap)?;
        let root = context.retain_value(value).map_err(JobQueueError::Heap)?;
        Ok((root.into_host_handle(), true))
    })
}

fn release_job_roots_preserving_accounting(
    heap: &mut crate::Heap,
    job: &mut PendingJob,
) -> Result<(), HeapError> {
    let mut first_error = None;
    for root in std::mem::take(&mut job.arguments) {
        if let Err(error) = heap.release_host_handle(root) {
            first_error.get_or_insert(error);
        }
    }
    if let Some(root) = job.callback.take()
        && let Err(error) = heap.release_host_handle(root)
    {
        first_error.get_or_insert(error);
    }
    if let Some(root) = job.promise_child.take()
        && let Err(error) = heap.release_host_handle(root)
    {
        first_error.get_or_insert(error);
    }
    if let Some(root) = job.async_promise.take()
        && let Err(error) = heap.release_host_handle(root)
    {
        first_error.get_or_insert(error);
    }
    if let Some(batch) = job.promise_reaction_batch.take() {
        for reaction in batch {
            if let Err(error) = super::release_queued_promise_reaction(heap, reaction) {
                first_error.get_or_insert(error);
            }
        }
    }
    job.module = None;
    job.async_task_id = None;
    job.async_completion = None;
    first_error.map_or(Ok(()), Err)
}

fn release_job_roots(heap: &mut crate::Heap, mut job: PendingJob) -> Result<(), HeapError> {
    let roots = release_job_roots_preserving_accounting(heap, &mut job);
    let accounting = heap.release_external_memory(job.accounting);
    match (roots, accounting) {
        (Err(error), _) | (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}


    let mut first_error = None;
    for root in job.arguments {
        if let Err(error) = heap.release_host_handle(root) {
            first_error.get_or_insert(error);
        }
    }
    if let Some(root) = job.callback
        && let Err(error) = heap.release_host_handle(root)
    {
        first_error.get_or_insert(error);
    }
    if let Some(root) = job.promise_child
        && let Err(error) = heap.release_host_handle(root)
    {
        first_error.get_or_insert(error);
    }
    if let Some(root) = job.async_promise
        && let Err(error) = heap.release_host_handle(root)
    {
        first_error.get_or_insert(error);
    }
    if let Some(batch) = job.promise_reaction_batch {
        for reaction in batch {
            if let Err(error) = super::release_queued_promise_reaction(heap, reaction) {
                first_error.get_or_insert(error);
            }
        }
    }
    if let Err(error) = heap.release_external_memory(job.accounting) {
        first_error.get_or_insert(error);
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Engine, EngineConfig, ExecutionCompletion};
    use ogma_compiler::compile_to_bytecode;
    use ogma_frontend::{ParseRequestOptions, SourceFile, parse};
    use oxc_allocator::Allocator;

    fn compile_source(source_text: &str) -> Vec<Vec<u8>> {
        let allocator = Allocator::default();
        let source = SourceFile::new("job-test", "memory:///job-test.js", None, source_text)
            .expect("valid source");
        let parsed =
            parse(&allocator, &source, ParseRequestOptions::default()).expect("source parses");
        compile_to_bytecode(&parsed)
            .expect("source compiles")
            .functions
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect()
    }

    fn load_callback(context: &mut crate::Context<'_>, source: &str) -> crate::Value {
        context
            .load_module(compile_source(source))
            .expect("load OGMB");
        let factory = context
            .functions()
            .expect("function metadata")
            .into_iter()
            .find(|function| function.name == "factory")
            .expect("factory entry");
        let report = context
            .execute(&factory.id, &[], ExecutionRequest::default())
            .expect("execute factory");
        match report.completion {
            ExecutionCompletion::Return(value)
                if value.value_type() == ogma_runtime::ValueType::Function =>
            {
                value
            }
            completion => panic!("expected callback function, got {completion:?}"),
        }
    }

    #[test]
    fn reentrant_job_pump_is_rejected_without_consuming_work() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");

        context.runtime.jobs.pumping = true;
        assert!(matches!(
            context.pump_promise_jobs(None),
            Err(JobQueueError::ReentrantPump)
        ));
        assert_eq!(context.pending_promise_jobs(), 0);
        context.runtime.jobs.pumping = false;

        assert_eq!(
            context
                .pump_promise_jobs(None)
                .expect("pump after re-entry")
                .outcome,
            JobPumpOutcome::Idle
        );
    }

    #[test]
    fn queue_is_bounded_and_releases_roots_on_cancellation() {
        let engine = Engine::new(EngineConfig {
            max_pending_jobs: 1,
            ..EngineConfig::default()
        })
        .expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let callback = load_callback(
            &mut context,
            "function factory() { return function() { return 1; }; }",
        );

        context.enqueue_promise_job(callback, &[]).expect("enqueue");
        assert!(matches!(
            context.enqueue_promise_job(callback, &[]),
            Err(JobQueueError::QueueFull { capacity: 1 })
        ));
        assert!(context.heap_stats().external_memory_bytes > 0);
        let live_before_cancel = context.heap_stats().live_objects;
        assert_eq!(context.cancel_pending_promise_jobs().expect("cancel"), 1);
        assert_eq!(context.pending_promise_jobs(), 0);
        assert_eq!(context.heap_stats().external_memory_bytes, 0);
        context.collect().expect("collect after releasing roots");
        assert!(context.heap_stats().live_objects < live_before_cancel);
    }

    #[test]
    fn runtime_pending_job_capacity_includes_staged_promise_reactions() {
        let engine = Engine::new(EngineConfig {
            max_pending_jobs: 2,
            ..EngineConfig::default()
        })
        .expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compile_source(
                "function factory() { return function() { return 1; }; } \
                 function schedule() { \
                     Promise.resolve(0).then(function() {}); \
                     Promise.resolve(0).then(function() {}); \
                 }",
            ))
            .expect("load producer module");
        let functions = context.functions().expect("function metadata");
        let factory = functions
            .iter()
            .find(|function| function.name == "factory")
            .expect("factory");
        let schedule = functions
            .iter()
            .find(|function| function.name == "schedule")
            .expect("schedule");
        let callback = match context
            .execute(&factory.id, &[], ExecutionRequest::default())
            .expect("create generic callback")
            .completion
        {
            ExecutionCompletion::Return(value)
                if value.value_type() == ogma_runtime::ValueType::Function =>
            {
                value
            }
            completion => panic!("expected callback function, got {completion:?}"),
        };

        context
            .enqueue_promise_job(callback, &[])
            .expect("occupy one Runtime queue slot");
        let result = context.execute(&schedule.id, &[], ExecutionRequest::default());
        assert!(matches!(
            result,
            Err(crate::ContextError::Interpreter(
                InterpreterError::HostCallbackFailed
            ))
        ));
        assert_eq!(
            context.pending_promise_jobs(),
            2,
            "Runtime FIFO and staged reactions must share the configured capacity"
        );
        assert!(matches!(
            context.enqueue_promise_job(callback, &[]),
            Err(JobQueueError::QueueFull { capacity: 2 })
        ));
    }

    #[test]
    fn enqueue_rejects_oversized_argument_vectors_before_rooting() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let callback = load_callback(
            &mut context,
            "function factory() { return function() { return 1; }; }",
        );
        let arguments = vec![crate::Value::undefined(); crate::MAX_HOST_ARGUMENTS + 1];

        assert!(matches!(
            context.enqueue_promise_job(callback, &arguments),
            Err(JobQueueError::TooManyArguments {
                count,
                maximum
            }) if count == crate::MAX_HOST_ARGUMENTS + 1
                && maximum == crate::MAX_HOST_ARGUMENTS
        ));
        assert_eq!(context.pending_promise_jobs(), 0);
        assert_eq!(context.heap_stats().external_memory_bytes, 0);
    }

    #[test]
    fn pump_preserves_fifo_budget_and_roots_callbacks_across_collection() {
        let engine = Engine::new(EngineConfig {
            max_jobs_per_pump: 1,
            ..EngineConfig::default()
        })
        .expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let callback = load_callback(
            &mut context,
            "function factory() { return function() { return 1; }; }",
        );
        context.enqueue_promise_job(callback, &[]).expect("first");
        context.enqueue_promise_job(callback, &[]).expect("second");
        assert!(matches!(
            context.pump_promise_jobs(Some(2)),
            Err(JobQueueError::InvalidPumpBudget)
        ));
        assert_eq!(context.pending_promise_jobs(), 2);
        context.collect().expect("queued callback roots survive GC");

        let first = context.pump_promise_jobs(None).expect("first pump");
        assert_eq!(first.outcome, JobPumpOutcome::BudgetExhausted);
        assert_eq!(first.jobs_executed, 1);
        assert_eq!(context.pending_promise_jobs(), 1);

        let second = context.pump_promise_jobs(None).expect("second pump");
        assert_eq!(second.outcome, JobPumpOutcome::Progress);
        assert_eq!(second.jobs_executed, 1);
        assert_eq!(context.pending_promise_jobs(), 0);

        assert_eq!(
            context.pump_promise_jobs(None).expect("idle pump").outcome,
            JobPumpOutcome::Idle
        );
    }

    #[test]
    fn run_until_idle_respects_total_budget_across_bounded_turns() {
        let engine = Engine::new(EngineConfig {
            max_jobs_per_pump: 1,
            ..EngineConfig::default()
        })
        .expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let callback = load_callback(
            &mut context,
            "function factory() { return function() { return 1; }; }",
        );
        context.enqueue_promise_job(callback, &[]).expect("first");
        context.enqueue_promise_job(callback, &[]).expect("second");

        let report = context
            .run_promise_jobs_until_idle(Some(2))
            .expect("drain queue");
        assert_eq!(report.outcome, JobPumpOutcome::Progress);
        assert_eq!(report.jobs_executed, 2);
        assert_eq!(context.pending_promise_jobs(), 0);
    }

    #[test]
    fn pause_resume_and_shutdown_have_distinct_terminal_behavior() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let callback = load_callback(
            &mut context,
            "function factory() { return function() { return 1; }; }",
        );
        context.enqueue_promise_job(callback, &[]).expect("enqueue");

        context.pause_promise_jobs();
        assert_eq!(
            context.pump_promise_jobs(None).unwrap().outcome,
            JobPumpOutcome::Paused
        );
        assert_eq!(context.pending_promise_jobs(), 1);
        context.resume_promise_jobs();
        assert_eq!(
            context.pump_promise_jobs(None).unwrap().outcome,
            JobPumpOutcome::Progress
        );

        context
            .enqueue_promise_job(callback, &[])
            .expect("enqueue again");
        context.shutdown_promise_jobs().expect("shutdown");
        assert_eq!(context.promise_job_state(), JobQueueState::Shutdown);
        assert_eq!(context.pending_promise_jobs(), 0);
        assert_eq!(context.heap_stats().external_memory_bytes, 0);
        assert!(matches!(
            context.enqueue_promise_job(callback, &[]),
            Err(JobQueueError::ShuttingDown)
        ));
        assert_eq!(
            context.pump_promise_jobs(None).unwrap().outcome,
            JobPumpOutcome::Shutdown
        );
    }

    #[test]
    fn queued_job_keeps_its_module_and_registry_after_context_recreation() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut first = runtime.create_context().expect("first Context");
        let callback = load_callback(
            &mut first,
            "function factory() { return function() { return 7; }; }",
        );
        first.enqueue_promise_job(callback, &[]).expect("enqueue");
        drop(first);

        let mut second = runtime.create_context().expect("second Context");
        let report = second
            .pump_promise_jobs(None)
            .expect("job uses its originating module");
        assert_eq!(report.outcome, JobPumpOutcome::Progress);
        assert_eq!(report.jobs_executed, 1);
        assert!(report.completion.is_none());
        assert_eq!(second.pending_promise_jobs(), 0);
        assert_eq!(second.heap_stats().external_memory_bytes, 0);
    }

    #[test]
    fn callbacks_from_earlier_loaded_modules_remain_schedulable() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let callback = load_callback(
            &mut context,
            "function factory() { return function() { return 7; }; }",
        );
        assert_eq!(context.loaded_module_count(), 1);

        context
            .load_module(compile_source("function unrelated() { return 9; }"))
            .expect("load a second verified module");
        assert_eq!(context.loaded_module_count(), 2);

        context
            .enqueue_promise_job(callback, &[])
            .expect("callback owner is the first loaded module");
        let report = context
            .pump_promise_jobs(None)
            .expect("dispatch callback from first module");
        assert_eq!(report.outcome, JobPumpOutcome::Progress);
        assert_eq!(report.jobs_executed, 1);
        assert_eq!(context.pending_promise_jobs(), 0);
        assert_eq!(context.heap_stats().external_memory_bytes, 0);
    }

    #[test]
    fn module_registry_limit_rejects_extra_modules_without_replacing_active_module() {
        let engine = Engine::new(EngineConfig {
            max_loaded_modules: 1,
            ..EngineConfig::default()
        })
        .expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let _callback = load_callback(
            &mut context,
            "function factory() { return function() { return 7; }; }",
        );
        assert_eq!(context.loaded_module_count(), 1);
        let error = context
            .load_module(compile_source("function unrelated() { return 9; }"))
            .expect_err("module capacity is enforced");
        assert!(matches!(
            error,
            crate::InterpreterError::ModuleLimitExceeded { limit: 1 }
        ));
        assert_eq!(context.loaded_module_count(), 1);
        assert!(
            context
                .functions()
                .expect("active module remains available")
                .iter()
                .any(|function| function.name == "factory")
        );
    }

    #[test]
    fn pump_observes_cancellation_at_interpreter_entry_and_releases_the_job() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let callback = load_callback(
            &mut context,
            "function factory() { return function() { return 1; }; }",
        );
        context.enqueue_promise_job(callback, &[]).expect("enqueue");

        let cancellation = crate::CancellationToken::new();
        cancellation.cancel();
        let report = context
            .pump_promise_jobs_with_request(
                None,
                ExecutionRequest {
                    cancellation: Some(cancellation),
                    ..ExecutionRequest::default()
                },
            )
            .expect("cancellation is an execution completion");
        assert_eq!(report.outcome, JobPumpOutcome::Interrupted);
        assert_eq!(
            report.interruption,
            Some(crate::ExecutionInterruption::Cancelled)
        );
        assert_eq!(report.jobs_executed, 0);
        assert_eq!(context.pending_promise_jobs(), 1);
        assert!(context.heap_stats().external_memory_bytes > 0);

        let resumed = context.pump_promise_jobs(None).expect("resume pending job");
        assert_eq!(resumed.outcome, JobPumpOutcome::Progress);
        assert_eq!(resumed.jobs_executed, 1);
        assert_eq!(context.pending_promise_jobs(), 0);
        assert_eq!(context.heap_stats().external_memory_bytes, 0);
    }

    #[test]
    fn invalid_execution_request_does_not_consume_a_queued_job() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let callback = load_callback(
            &mut context,
            "function factory() { return function() { return 1; }; }",
        );
        context.enqueue_promise_job(callback, &[]).expect("enqueue");

        let error = context
            .pump_promise_jobs_with_request(
                None,
                ExecutionRequest {
                    instruction_budget: Some(0),
                    ..ExecutionRequest::default()
                },
            )
            .expect_err("zero fuel must be rejected before queue mutation");
        assert!(matches!(
            error,
            JobQueueError::Configuration(crate::ConfigurationError::InvalidExecutionFuel)
        ));
        assert_eq!(context.pending_promise_jobs(), 1);
        assert!(context.heap_stats().external_memory_bytes > 0);
    }

    #[test]
    fn unrepresentable_time_budget_does_not_consume_a_queued_job() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let callback = load_callback(
            &mut context,
            "function factory() { return function() { return 1; }; }",
        );
        context.enqueue_promise_job(callback, &[]).expect("enqueue");

        assert!(matches!(
            context.pump_promise_jobs_with_request(
                None,
                ExecutionRequest {
                    time_budget: Some(std::time::Duration::MAX),
                    ..ExecutionRequest::default()
                },
            ),
            Err(JobQueueError::TimeBudgetOutOfRange)
        ));
        assert_eq!(context.pending_promise_jobs(), 1);
        assert!(context.heap_stats().external_memory_bytes > 0);
    }

    #[test]
    fn zero_time_budget_keeps_the_unstarted_job_for_a_later_pump() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let callback = load_callback(
            &mut context,
            "function factory() { return function() { return 1; }; }",
        );
        context.enqueue_promise_job(callback, &[]).expect("enqueue");

        let report = context
            .run_promise_jobs_until_idle_with_request(
                Some(1),
                ExecutionRequest {
                    time_budget: Some(std::time::Duration::ZERO),
                    ..ExecutionRequest::default()
                },
            )
            .expect("deadline is a normal interruption");
        assert_eq!(report.outcome, JobPumpOutcome::Interrupted);
        assert_eq!(report.jobs_executed, 0);
        assert_eq!(context.pending_promise_jobs(), 1);

        let resumed = context.pump_promise_jobs(None).expect("resume pending job");
        assert_eq!(resumed.outcome, JobPumpOutcome::Progress);
        assert_eq!(resumed.jobs_executed, 1);
    }

    #[test]
    fn queued_callable_from_another_module_is_rejected_even_when_ids_overlap() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut first = runtime.create_context().expect("first Context");
        let foreign_callback = load_callback(
            &mut first,
            "function factory() { return function() { return 1; }; }",
        );
        let mut second = runtime.create_context().expect("second Context");
        second
            .load_module(compile_source(
                "function factory() { return function() { return 2; }; }",
            ))
            .expect("load a distinct module");

        assert!(matches!(
            second.enqueue_promise_job(foreign_callback, &[]),
            Err(JobQueueError::InvalidCallback)
        ));
        assert_eq!(second.pending_promise_jobs(), 0);
    }

    #[test]
    fn thrown_job_completion_is_persisted_for_host_observation() {
        let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        let callback = load_callback(
            &mut context,
            "function factory() { return function() { throw 99; }; }",
        );
        context.enqueue_promise_job(callback, &[]).expect("enqueue");

        let report = context.pump_promise_jobs(None).expect("pump");
        assert_eq!(report.outcome, JobPumpOutcome::JobThrew);
        let Some(PersistentCompletion::Throw(handle)) = report.completion else {
            panic!("thrown job must expose a persistent Throw completion");
        };
        assert_eq!(context.resolve(handle).unwrap().as_number(), Some(99.0));
        context.release(handle).expect("release exception root");
    }
}
