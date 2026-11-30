//! Integration coverage for the host-driven Rust Future -> Promise bridge.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context as TaskContext, Waker};

use ogma_compiler::compile_to_bytecode;
use ogma_embedding::{
    AsyncTaskAbortHandle, AsyncTaskExecutor, AsyncTaskExecutorError, AsyncTaskId, Engine,
    EngineConfig, ExecutionCompletion, ExecutionRequest, ExportFunctionDescriptor,
    ExportModuleDescriptor, HostCallCompletion, HostFunctionDescriptor, HostTaskFuture,
    JobPumpOutcome, Value, ogma_export,
};
use ogma_frontend::{ParseRequestOptions, SourceFile, parse};
use oxc_allocator::Allocator;

/// Resolves a number after the host executor polls the returned future.
#[ogma_export(id = 94_001)]
pub async fn async_add(value: i32) -> i32 {
    value + 1
}

/// Rejects with an owned String when the host executor polls the future.
#[ogma_export(id = 94_002)]
pub async fn async_error() -> Result<i32, String> {
    Err("async error".to_owned())
}

/// Remains pending until explicitly cancelled by the host.
#[ogma_export(id = 94_003)]
pub async fn async_pending() -> i32 {
    std::future::pending::<i32>().await
}

/// Panics while polled to verify panic-to-rejection conversion.
#[ogma_export(id = 94_004)]
pub async fn async_panic() -> i32 {
    panic!("async future panic");
}

static ASYNC_FUNCTIONS: &[&ExportFunctionDescriptor] = &[
    &__OGMA_EXPORT_async_add,
    &__OGMA_EXPORT_async_error,
    &__OGMA_EXPORT_async_pending,
    &__OGMA_EXPORT_async_panic,
];

static ASYNC_MODULE: ExportModuleDescriptor = ExportModuleDescriptor {
    metadata_abi_major: ogma_embedding::EXPORT_METADATA_ABI_MAJOR,
    metadata_abi_minor: ogma_embedding::EXPORT_METADATA_ABI_MINOR,
    runtime_abi_major: ogma_embedding::ABI_VERSION,
    runtime_abi_minor: ogma_embedding::ABI_MINOR,
    specifier: "ogma:test-async",
    version: "1.0.0",
    required_capabilities: 0,
    functions: ASYNC_FUNCTIONS,
    types: &[],
};

struct ManualTask {
    id: AsyncTaskId,
    future: HostTaskFuture,
}

#[derive(Default)]
struct ManualExecutor {
    tasks: Arc<Mutex<VecDeque<ManualTask>>>,
    wake_count: AtomicUsize,
    fail_next: AtomicBool,
}

struct ManualAbortHandle {
    tasks: Weak<Mutex<VecDeque<ManualTask>>>,
    id: AsyncTaskId,
}

impl AsyncTaskAbortHandle for ManualAbortHandle {
    fn abort(&self) {
        if let Some(tasks) = self.tasks.upgrade() {
            tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|task| task.id != self.id);
        }
    }
}

impl AsyncTaskExecutor for ManualExecutor {
    fn spawn(
        &self,
        task_id: AsyncTaskId,
        future: HostTaskFuture,
    ) -> Result<Box<dyn AsyncTaskAbortHandle>, AsyncTaskExecutorError> {
        if self.fail_next.swap(false, Ordering::AcqRel) {
            return Err(AsyncTaskExecutorError::new("test executor rejected task"));
        }
        self.tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(ManualTask {
                id: task_id,
                future,
            });
        Ok(Box::new(ManualAbortHandle {
            tasks: Arc::downgrade(&self.tasks),
            id: task_id,
        }))
    }

    fn wake(&self) {
        self.wake_count.fetch_add(1, Ordering::Relaxed);
    }
}

impl ManualExecutor {
    fn poll_all(&self) {
        let mut task_context = TaskContext::from_waker(Waker::noop());
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut pending = VecDeque::new();
        while let Some(mut task) = tasks.pop_front() {
            if task.future.as_mut().poll(&mut task_context).is_pending() {
                pending.push_back(task);
            }
        }
        *tasks = pending;
    }

    fn pending_count(&self) -> usize {
        self.tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    fn first_task_id(&self) -> AsyncTaskId {
        self.tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .front()
            .expect("executor has a pending task")
            .id
    }
}

fn compile_module(source_text: &str) -> Vec<Vec<u8>> {
    let allocator = Allocator::default();
    let source = SourceFile::new(
        "async-task-test",
        "memory:///async-task-test.js",
        None,
        source_text,
    )
    .expect("valid source");
    let parsed = parse(&allocator, &source, ParseRequestOptions::default()).expect("source parses");
    compile_to_bytecode(&parsed)
        .expect("source compiles to verified OGMB")
        .functions
        .into_iter()
        .map(|function| function.artifact.bytes)
        .collect()
}

fn function_id(context: &ogma_embedding::Context<'_>, name: &str) -> String {
    context
        .functions()
        .expect("module functions")
        .into_iter()
        .find(|function| function.name == name)
        .expect("function exists")
        .id
}

fn make_callback(
    context: &mut ogma_embedding::Context<'_>,
    slot: ogma_embedding::HostFunctionSlot,
) -> (ogma_embedding::PersistentHandle, ogma_embedding::Value) {
    let handle = context.create_host_function(slot).expect("host Function");
    let value = context.resolve(handle).expect("resolve host Function");
    (handle, value)
}

#[test]
fn async_future_completion_is_settled_only_by_host_pump_and_keeps_fifo_order() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = context
        .register_export_module(
            &ASYNC_MODULE,
            vec![
                __OGMA_BINDING_async_add(),
                __OGMA_BINDING_async_error(),
                __OGMA_BINDING_async_pending(),
                __OGMA_BINDING_async_panic(),
            ],
        )
        .expect("register async exports");
    let declarations = context
        .generate_typescript_declarations()
        .expect("async export metadata produces declarations");
    assert!(declarations.contains("export function async_add(value: number): Promise<number>;"));
    assert!(declarations.contains("export function async_error(): Promise<number>;"));
    context
        .load_module(compile_module(
            r#"
        let observed = 0;
        function markFirst() { observed = observed * 10 + 1; }
        function markAsync() { observed = observed * 10 + 2; }
        function markLast() { observed = observed * 10 + 3; }
        function start(callback) {
            Promise.resolve(1).then(markFirst);
            Promise.resolve(callback(41)).then(markAsync);
            Promise.resolve(3).then(markLast);
        }
        function read() { return observed; }
        "#,
        ))
        .expect("load JS module");
    let (handle, callback) = make_callback(&mut context, slots[0]);
    let start = function_id(&context, "start");
    context
        .execute(&start, &[callback], ExecutionRequest::default())
        .expect("start async operation");
    assert_eq!(context.pending_async_tasks(), 1);
    assert_eq!(context.pending_promise_jobs(), 2);

    let first_turn = context
        .pump_promise_jobs(None)
        .expect("pump current microtasks");
    assert_eq!(first_turn.outcome, JobPumpOutcome::PendingExternalWork);
    assert_eq!(first_turn.jobs_executed, 2);
    let read = function_id(&context, "read");
    let observed = context
        .execute(&read, &[], ExecutionRequest::default())
        .expect("read prefix");
    assert!(
        matches!(observed.completion, ExecutionCompletion::Return(value)
        if value.as_number() == Some(13.0))
    );

    // Polling happens outside Ogma; only the next explicit pump settles JS.
    let worker_executor = Arc::clone(&executor);
    std::thread::spawn(move || worker_executor.poll_all())
        .join()
        .expect("executor thread");
    assert_eq!(context.pending_async_tasks(), 1);
    let second_turn = context
        .pump_promise_jobs(None)
        .expect("pump async completion");
    assert_eq!(second_turn.outcome, JobPumpOutcome::Progress);
    assert_eq!(second_turn.jobs_executed, 2);
    assert_eq!(context.pending_async_tasks(), 0);
    let observed = context
        .execute(&read, &[], ExecutionRequest::default())
        .expect("read ordered result");
    assert!(
        matches!(observed.completion, ExecutionCompletion::Return(value)
        if value.as_number() == Some(132.0))
    );
    context.release(handle).expect("release host Function");
}

#[test]
fn async_completions_share_the_existing_pump_budget_and_fifo_order() {
    let engine = Engine::new(EngineConfig {
        max_jobs_per_pump: 1,
        ..EngineConfig::default()
    })
    .expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = context
        .register_export_module(
            &ASYNC_MODULE,
            vec![
                __OGMA_BINDING_async_add(),
                __OGMA_BINDING_async_error(),
                __OGMA_BINDING_async_pending(),
                __OGMA_BINDING_async_panic(),
            ],
        )
        .expect("register exports");
    context
        .load_module(compile_module(
            r#"
        let observed = 0;
        function markFirst() { observed = observed * 10 + 1; }
        function markAsync() { observed = observed * 10 + 2; }
        function markLast() { observed = observed * 10 + 3; }
        function start(callback) {
            Promise.resolve(1).then(markFirst);
            Promise.resolve(callback(40)).then(markAsync);
            Promise.resolve(3).then(markLast);
        }
        function read() { return observed; }
        "#,
        ))
        .expect("load budget fixture");
    let (handle, callback) = make_callback(&mut context, slots[0]);
    let start = function_id(&context, "start");
    context
        .execute(&start, &[callback], ExecutionRequest::default())
        .expect("queue PromiseJobs and async Future");

    let first = context.pump_promise_jobs(None).expect("first bounded turn");
    assert_eq!(first.outcome, JobPumpOutcome::BudgetExhausted);
    assert_eq!(first.jobs_executed, 1);
    let second = context
        .pump_promise_jobs(None)
        .expect("second bounded turn");
    assert_eq!(second.outcome, JobPumpOutcome::PendingExternalWork);
    assert_eq!(second.jobs_executed, 1);

    executor.poll_all();
    let third = context
        .pump_promise_jobs(None)
        .expect("settle completion within one budget unit");
    assert_eq!(third.outcome, JobPumpOutcome::BudgetExhausted);
    assert_eq!(third.jobs_executed, 1);
    let fourth = context
        .pump_promise_jobs(None)
        .expect("run queued reaction on the next turn");
    assert_eq!(fourth.outcome, JobPumpOutcome::Progress);
    assert_eq!(fourth.jobs_executed, 1);
    let read = function_id(&context, "read");
    let observed = context
        .execute(&read, &[], ExecutionRequest::default())
        .expect("read FIFO trace");
    assert!(
        matches!(observed.completion, ExecutionCompletion::Return(value)
        if value.as_number() == Some(132.0))
    );
    context
        .release(handle)
        .expect("release async Function root");
}

#[test]
fn async_rejection_and_panics_become_javascript_promise_rejections() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = context
        .register_export_module(
            &ASYNC_MODULE,
            vec![
                __OGMA_BINDING_async_add(),
                __OGMA_BINDING_async_error(),
                __OGMA_BINDING_async_pending(),
                __OGMA_BINDING_async_panic(),
            ],
        )
        .expect("register exports");
    context
        .load_module(compile_module(
            r#"
        let observed;
        function markFailure(reason) { observed = reason; }
        function startError(callback) { Promise.resolve(callback()).catch(markFailure); }
        function startPanic(callback) { Promise.resolve(callback()).catch(markFailure); }
        function read() { return observed; }
        "#,
        ))
        .expect("load source");
    let read = function_id(&context, "read");

    let (error_handle, error_callback) = make_callback(&mut context, slots[1]);
    let start_error = function_id(&context, "startError");
    context
        .execute(&start_error, &[error_callback], ExecutionRequest::default())
        .expect("start rejection");
    executor.poll_all();
    let error_pump = context
        .pump_promise_jobs(None)
        .expect("pump rejected Promise");
    assert_eq!(error_pump.outcome, JobPumpOutcome::Progress);
    let error_value = context
        .execute(&read, &[], ExecutionRequest::default())
        .expect("read rejection");
    assert!(
        matches!(error_value.completion, ExecutionCompletion::Return(value)
        if value.value_type() == ogma_embedding::ValueType::String)
    );
    context
        .release(error_handle)
        .expect("release error callback");

    let (panic_handle, panic_callback) = make_callback(&mut context, slots[3]);
    let start_panic = function_id(&context, "startPanic");
    context
        .execute(&start_panic, &[panic_callback], ExecutionRequest::default())
        .expect("start panicking future");
    executor.poll_all();
    let panic_pump = context
        .pump_promise_jobs(None)
        .expect("pump panicked future");
    assert_eq!(panic_pump.outcome, JobPumpOutcome::Progress);
    let panic_value = context
        .execute(&read, &[], ExecutionRequest::default())
        .expect("read panic rejection");
    assert!(
        matches!(panic_value.completion, ExecutionCompletion::Return(value)
        if value.value_type() == ogma_embedding::ValueType::String)
    );
    context
        .release(panic_handle)
        .expect("release panic callback");
}

#[test]
fn cancellation_invalidates_late_completion_and_rejects_on_owner_thread() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = context
        .register_export_module(
            &ASYNC_MODULE,
            vec![
                __OGMA_BINDING_async_add(),
                __OGMA_BINDING_async_error(),
                __OGMA_BINDING_async_pending(),
                __OGMA_BINDING_async_panic(),
            ],
        )
        .expect("register exports");
    context
        .load_module(compile_module(
            r#"
        let observed;
        function markFailure(reason) { observed = reason; }
        function start(callback) { Promise.resolve(callback()).catch(markFailure); }
        function read() { return observed; }
        "#,
        ))
        .expect("load source");
    let (handle, callback) = make_callback(&mut context, slots[0]);
    let start = function_id(&context, "start");
    context
        .execute(&start, &[callback], ExecutionRequest::default())
        .expect("start pending future");
    let idle = context
        .run_promise_jobs_until_idle(None)
        .expect("run-until-idle never waits for the unresolved Rust Future");
    assert_eq!(idle.outcome, JobPumpOutcome::PendingExternalWork);
    assert_eq!(idle.jobs_executed, 0);
    let task_id = executor.first_task_id();
    assert!(
        context
            .cancel_async_task(task_id)
            .expect("cancel async task")
    );
    assert_eq!(
        executor.pending_count(),
        0,
        "abort drops executor-owned future"
    );
    executor.poll_all();
    assert_eq!(
        executor.wake_count.load(Ordering::Relaxed),
        0,
        "cancelled task cannot wake late"
    );
    let report = context
        .pump_promise_jobs(None)
        .expect("pump cancellation rejection");
    assert_eq!(report.outcome, JobPumpOutcome::Progress);
    assert_eq!(context.pending_async_tasks(), 0);
    let read = function_id(&context, "read");
    let value = context
        .execute(&read, &[], ExecutionRequest::default())
        .expect("read cancellation reason");
    assert!(
        matches!(value.completion, ExecutionCompletion::Return(result)
        if result.value_type() == ogma_embedding::ValueType::String)
    );
    context.release(handle).expect("release callback");
}

#[test]
fn cancellation_wins_after_worker_completion_before_owner_pump() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = context
        .register_export_module(
            &ASYNC_MODULE,
            vec![
                __OGMA_BINDING_async_add(),
                __OGMA_BINDING_async_error(),
                __OGMA_BINDING_async_pending(),
                __OGMA_BINDING_async_panic(),
            ],
        )
        .expect("register exports");
    context
        .load_module(compile_module(
            r#"
        let observed;
        function markFailure(reason) { observed = reason; }
        function start(callback) { Promise.resolve(callback(10)).catch(markFailure); }
        function read() { return observed; }
        "#,
        ))
        .expect("load cancellation-race fixture");
    let (handle, callback) = make_callback(&mut context, slots[0]);
    let start = function_id(&context, "start");
    context
        .execute(&start, &[callback], ExecutionRequest::default())
        .expect("start async operation");
    let task_id = executor.first_task_id();
    executor.poll_all();
    assert!(executor.wake_count.load(Ordering::Acquire) > 0);
    assert!(
        context
            .cancel_async_task(task_id)
            .expect("cancel completion waiting in mailbox")
    );
    assert_eq!(context.pending_async_tasks(), 0);
    let report = context
        .pump_promise_jobs(None)
        .expect("pump cancellation rejection");
    assert_eq!(report.outcome, JobPumpOutcome::Progress);
    let read = function_id(&context, "read");
    let observed = context
        .execute(&read, &[], ExecutionRequest::default())
        .expect("read cancellation reason");
    assert!(
        matches!(observed.completion, ExecutionCompletion::Return(value)
        if value.value_type() == ogma_embedding::ValueType::String)
    );
    context.release(handle).expect("release callback root");
}

#[test]
fn executor_failure_and_shutdown_release_task_accounting() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = context
        .register_export_module(
            &ASYNC_MODULE,
            vec![
                __OGMA_BINDING_async_add(),
                __OGMA_BINDING_async_error(),
                __OGMA_BINDING_async_pending(),
                __OGMA_BINDING_async_panic(),
            ],
        )
        .expect("register exports");
    context
        .load_module(compile_module(
            "function start(callback) { Promise.resolve(callback()).catch(function() {}); }",
        ))
        .expect("load source");
    let (error_handle, error_callback) = make_callback(&mut context, slots[1]);
    executor.fail_next.store(true, Ordering::Release);
    let start = function_id(&context, "start");
    context
        .execute(&start, &[error_callback], ExecutionRequest::default())
        .expect("start rejected executor task");
    assert_eq!(context.pending_async_tasks(), 1);
    assert!(executor.wake_count.load(Ordering::Relaxed) > 0);
    context
        .pump_promise_jobs(None)
        .expect("pump spawn rejection");
    assert_eq!(context.pending_async_tasks(), 0);
    context.release(error_handle).expect("release callback");

    let (pending_handle, pending_callback) = make_callback(&mut context, slots[2]);
    let retained_callback_bytes = context.heap_stats().external_memory_bytes;
    context
        .execute(&start, &[pending_callback], ExecutionRequest::default())
        .expect("start pending task");
    assert_eq!(context.pending_async_tasks(), 1);
    context
        .shutdown_promise_jobs()
        .expect("shutdown closes async bridge");
    assert_eq!(context.pending_async_tasks(), 0);
    assert_eq!(
        context.heap_stats().external_memory_bytes,
        retained_callback_bytes
    );
    assert_eq!(
        context
            .pump_promise_jobs(None)
            .expect("pump after shutdown")
            .outcome,
        JobPumpOutcome::Shutdown
    );
    context
        .release(pending_handle)
        .expect("release pending callback");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}

#[test]
fn async_host_callback_can_be_started_from_a_nested_promise_reaction() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = context
        .register_export_module(
            &ASYNC_MODULE,
            vec![
                __OGMA_BINDING_async_add(),
                __OGMA_BINDING_async_error(),
                __OGMA_BINDING_async_pending(),
                __OGMA_BINDING_async_panic(),
            ],
        )
        .expect("register exports");
    context
        .load_module(compile_module(
            r#"
        let observed = 0;
        function start(callback) {
            Promise.resolve(1).then(function() {
                Promise.resolve(callback(40)).then(function(value) { observed = value; });
            });
        }
        function read() { return observed; }
        "#,
        ))
        .expect("load nested callback fixture");
    let (handle, callback) = make_callback(&mut context, slots[0]);
    let start = function_id(&context, "start");
    context
        .execute(&start, &[callback], ExecutionRequest::default())
        .expect("queue outer Promise reaction");
    let first = context
        .pump_promise_jobs(None)
        .expect("dispatch outer Promise reaction");
    assert_eq!(first.outcome, JobPumpOutcome::PendingExternalWork);
    assert_eq!(first.jobs_executed, 1);
    assert_eq!(context.pending_async_tasks(), 1);

    executor.poll_all();
    let second = context
        .pump_promise_jobs(None)
        .expect("settle nested async call");
    assert_eq!(second.outcome, JobPumpOutcome::Progress);
    assert_eq!(second.jobs_executed, 2);
    let read = function_id(&context, "read");
    let observed = context
        .execute(&read, &[], ExecutionRequest::default())
        .expect("read nested result");
    assert!(
        matches!(observed.completion, ExecutionCompletion::Return(value)
        if value.as_number() == Some(41.0))
    );
    context.release(handle).expect("release callback");
}

#[test]
fn async_task_completion_and_nested_host_callback_survive_context_recreation() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let recorded = Arc::new(AtomicUsize::new(0));
    let (async_handle, record_handle) =
        {
            let mut context = runtime.create_context().expect("initial Context");
            context.set_async_task_executor(executor.clone());
            let slots = context
                .register_export_module(
                    &ASYNC_MODULE,
                    vec![
                        __OGMA_BINDING_async_add(),
                        __OGMA_BINDING_async_error(),
                        __OGMA_BINDING_async_pending(),
                        __OGMA_BINDING_async_panic(),
                    ],
                )
                .expect("register exports");
            let recorded_value = Arc::clone(&recorded);
            let record_slot = context
                .register_host_function(
                    HostFunctionDescriptor::new(94_010, "test.record"),
                    move |_call, arguments| {
                        let value = arguments
                            .first()
                            .and_then(|value| value.as_number())
                            .unwrap_or_default();
                        recorded_value.store(value as usize, Ordering::Release);
                        Ok(HostCallCompletion::Normal(Value::undefined()))
                    },
                )
                .expect("register owner-thread result callback");
            let (async_handle, async_callback) = make_callback(&mut context, slots[0]);
            let (record_handle, record_callback) = make_callback(&mut context, record_slot);
            context.load_module(compile_module(
            "function start(callback, record) { Promise.resolve(callback(40)).then(record); }",
        )).expect("load module in initial Context");
            let start = function_id(&context, "start");
            context
                .execute(
                    &start,
                    &[async_callback, record_callback],
                    ExecutionRequest::default(),
                )
                .expect("start async operation before dropping Context");
            assert_eq!(context.pending_async_tasks(), 1);
            // The persistent handles and Runtime-owned task outlive this Context.
            (async_handle, record_handle)
        };

    executor.poll_all();
    assert_eq!(
        recorded.load(Ordering::Acquire),
        0,
        "foreign completion does not execute JavaScript"
    );
    let mut resumed = runtime.create_context().expect("replacement Context");
    let report = resumed
        .pump_promise_jobs(None)
        .expect("pump completion after Context recreation");
    assert_eq!(report.outcome, JobPumpOutcome::Progress);
    assert_eq!(
        report.jobs_executed, 2,
        "completion and its retained Promise reaction are dispatched"
    );
    assert_eq!(recorded.load(Ordering::Acquire), 41);
    resumed
        .release(async_handle)
        .expect("release async Function root");
    resumed
        .release(record_handle)
        .expect("release result callback root");
    assert_eq!(resumed.heap_stats().external_memory_bytes, 0);
}

#[test]
fn async_task_capacity_is_shared_with_the_existing_promise_job_queue() {
    let engine = Engine::new(EngineConfig {
        max_pending_jobs: 1,
        ..EngineConfig::default()
    })
    .expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = context
        .register_export_module(
            &ASYNC_MODULE,
            vec![
                __OGMA_BINDING_async_add(),
                __OGMA_BINDING_async_error(),
                __OGMA_BINDING_async_pending(),
                __OGMA_BINDING_async_panic(),
            ],
        )
        .expect("register exports");
    context.load_module(compile_module(
        "let observed; function markFailure(reason) { observed = reason; }          function start(callback) { callback(1); Promise.resolve(callback(2)).catch(markFailure); }          function read() { return observed; }",
    )).expect("load source");
    let (handle, callback) = make_callback(&mut context, slots[0]);
    let retained_callback_bytes = context.heap_stats().external_memory_bytes;
    let start = function_id(&context, "start");
    context
        .execute(&start, &[callback], ExecutionRequest::default())
        .expect("invoke async callback twice");
    assert_eq!(
        context.pending_async_tasks(),
        1,
        "second async call is rejected at the shared capacity limit"
    );
    assert_eq!(
        context.pending_promise_jobs(),
        1,
        "backpressure is surfaced as a rejected Promise"
    );
    assert_eq!(executor.pending_count(), 1);
    let backpressure = context
        .pump_promise_jobs(None)
        .expect("pump queue-full rejection");
    assert_eq!(backpressure.outcome, JobPumpOutcome::PendingExternalWork);
    let read = function_id(&context, "read");
    let observed = context
        .execute(&read, &[], ExecutionRequest::default())
        .expect("read backpressure result");
    assert!(
        matches!(observed.completion, ExecutionCompletion::Return(value)
        if value.value_type() == ogma_embedding::ValueType::String)
    );
    context
        .cancel_pending_promise_jobs()
        .expect("cancel all pending work");
    assert_eq!(context.pending_async_tasks(), 0);
    assert_eq!(
        context.heap_stats().external_memory_bytes,
        retained_callback_bytes
    );
    context.release(handle).expect("release callback");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}
