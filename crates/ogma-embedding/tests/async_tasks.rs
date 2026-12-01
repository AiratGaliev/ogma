//! Integration coverage for the host-driven Rust Future -> Promise bridge.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context as TaskContext, Waker};

use ogma_compiler::compile_to_bytecode;
use ogma_embedding::{
    AsyncTaskAbortHandle, AsyncTaskExecutor, AsyncTaskExecutorError, AsyncTaskId, Engine,
    EngineConfig, ExecutionRequest, ExportFunctionDescriptor, ExportModuleDescriptor,
    HostCallCompletion, HostFunctionDescriptor, HostTaskFuture, JobPumpOutcome, JobQueueError,
    Value, ogma_export,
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

fn register_async_exports(
    context: &mut ogma_embedding::Context<'_>,
) -> Vec<ogma_embedding::HostFunctionSlot> {
    context
        .register_export_module(
            &ASYNC_MODULE,
            vec![
                __OGMA_BINDING_async_add(),
                __OGMA_BINDING_async_error(),
                __OGMA_BINDING_async_pending(),
                __OGMA_BINDING_async_panic(),
            ],
        )
        .expect("register async Rust exports")
}

fn make_number_recorder(
    context: &mut ogma_embedding::Context<'_>,
    id: u64,
    name: &str,
    events: Arc<Mutex<Vec<f64>>>,
) -> (ogma_embedding::PersistentHandle, Value) {
    let slot = context
        .register_host_function(
            HostFunctionDescriptor::new(id, name),
            move |_call, arguments| {
                let value = arguments
                    .first()
                    .and_then(|value| (*value).as_number())
                    .unwrap_or(f64::NAN);
                events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(value);
                Ok(HostCallCompletion::Normal(Value::undefined()))
            },
        )
        .expect("register Number recorder");
    make_callback(context, slot)
}

fn make_type_recorder(
    context: &mut ogma_embedding::Context<'_>,
    id: u64,
    name: &str,
    events: Arc<Mutex<Vec<ogma_embedding::ValueType>>>,
) -> (ogma_embedding::PersistentHandle, Value) {
    let slot = context
        .register_host_function(
            HostFunctionDescriptor::new(id, name),
            move |_call, arguments| {
                let value_type = arguments
                    .first()
                    .map_or(ogma_embedding::ValueType::Undefined, |value| {
                        (*value).value_type()
                    });
                events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(value_type);
                Ok(HostCallCompletion::Normal(Value::undefined()))
            },
        )
        .expect("register ValueType recorder");
    make_callback(context, slot)
}

#[test]
fn async_exports_generate_promise_types_and_complete_only_during_host_pump() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = register_async_exports(&mut context);

    let async_add = context
        .exported_functions()
        .into_iter()
        .find(|descriptor| descriptor.name == "async_add")
        .expect("async export metadata");
    assert!(async_add.signature.starts_with("async fn("));
    assert_ne!(async_add.effects & ogma_embedding::EFFECT_MAY_SUSPEND, 0);
    let declarations = context
        .generate_typescript_declarations()
        .expect("async exports generate TypeScript declarations");
    assert!(
        declarations.contains("Promise<"),
        "async declarations must expose Promise<T>:\n{declarations}"
    );
    assert!(
        declarations.contains("async_add"),
        "async function must appear in declarations:\n{declarations}"
    );

    let (mark_handle, mark_callback) =
        make_number_recorder(&mut context, 94_020, "test.mark", Arc::clone(&events));
    context
        .load_module(compile_module(
            r#"
            function start(callback, mark) {
                Promise.resolve(1).then(function() { mark(1); });
                Promise.resolve(callback(41)).then(function() { mark(2); });
                Promise.resolve(3).then(function() { mark(3); });
            }
            "#,
        ))
        .expect("load JS module");
    let (async_handle, callback) = make_callback(&mut context, slots[0]);
    let start = function_id(&context, "start");
    context
        .execute(
            &start,
            &[callback, mark_callback],
            ExecutionRequest::default(),
        )
        .expect("start async operation");
    assert_eq!(context.pending_async_tasks(), 1);
    assert_eq!(context.pending_promise_jobs(), 2);

    let first_turn = context
        .pump_promise_jobs(None)
        .expect("pump current PromiseJobs");
    assert_eq!(first_turn.outcome, JobPumpOutcome::PendingExternalWork);
    assert_eq!(first_turn.jobs_executed, 2);
    assert_eq!(
        *events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![1.0, 3.0]
    );

    let worker_executor = Arc::clone(&executor);
    std::thread::spawn(move || worker_executor.poll_all())
        .join()
        .expect("executor worker thread");
    assert_eq!(context.pending_async_tasks(), 1);
    let second_turn = context
        .pump_promise_jobs(None)
        .expect("settle async completion on owner thread");
    assert_eq!(second_turn.outcome, JobPumpOutcome::Progress);
    assert_eq!(second_turn.jobs_executed, 2);
    assert_eq!(
        *events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![1.0, 3.0, 2.0]
    );
    assert_eq!(context.pending_async_tasks(), 0);

    context
        .release(async_handle)
        .expect("release async Function");
    context
        .release(mark_handle)
        .expect("release marker Function");
    context.collect().expect("collect Promise records");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}

#[test]
fn async_completion_and_reaction_jobs_obey_the_existing_pump_budget() {
    let engine = Engine::new(EngineConfig {
        max_jobs_per_pump: 1,
        ..EngineConfig::default()
    })
    .expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = register_async_exports(&mut context);
    let (mark_handle, mark_callback) = make_number_recorder(
        &mut context,
        94_021,
        "test.budget-mark",
        Arc::clone(&events),
    );
    context
        .load_module(compile_module(
            r#"
            function start(callback, mark) {
                Promise.resolve(1).then(function() { mark(1); });
                Promise.resolve(callback(40)).then(function() { mark(2); });
                Promise.resolve(3).then(function() { mark(3); });
            }
            "#,
        ))
        .expect("load budget fixture");
    let (handle, callback) = make_callback(&mut context, slots[0]);
    let start = function_id(&context, "start");
    context
        .execute(
            &start,
            &[callback, mark_callback],
            ExecutionRequest::default(),
        )
        .expect("queue PromiseJobs and async Future");

    let first = context.pump_promise_jobs(None).expect("first bounded turn");
    assert_eq!(first.outcome, JobPumpOutcome::BudgetExhausted);
    assert_eq!(first.jobs_executed, 1);
    assert_eq!(
        *events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![1.0]
    );
    let second = context
        .pump_promise_jobs(None)
        .expect("second bounded turn");
    assert_eq!(context.pending_async_tasks(), 1);
    assert_eq!(executor.pending_count(), 1);
    assert_eq!(second.outcome, JobPumpOutcome::PendingExternalWork);
    assert_eq!(second.jobs_executed, 1);
    assert_eq!(
        *events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![1.0, 3.0]
    );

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
    assert_eq!(
        *events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![1.0, 3.0, 2.0]
    );

    context.release(handle).expect("release async Function");
    context
        .release(mark_handle)
        .expect("release marker Function");
    context.collect().expect("collect Promise records");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}

#[test]
fn async_result_errors_and_future_panics_reject_promises() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let types = Arc::new(Mutex::new(Vec::new()));
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = register_async_exports(&mut context);
    let (failure_handle, failure_callback) =
        make_type_recorder(&mut context, 94_022, "test.failure", Arc::clone(&types));
    context
        .load_module(compile_module(
            r#"
            function start(callback, onFailure) {
                Promise.resolve(callback()).catch(onFailure);
            }
            "#,
        ))
        .expect("load rejection fixture");

    let (error_handle, error_callback) = make_callback(&mut context, slots[1]);
    let start = function_id(&context, "start");
    context
        .execute(
            &start,
            &[error_callback, failure_callback],
            ExecutionRequest::default(),
        )
        .expect("start Result::Err future");
    executor.poll_all();
    let error_pump = context
        .pump_promise_jobs(None)
        .expect("pump rejected Promise");
    assert_eq!(error_pump.outcome, JobPumpOutcome::Progress);
    assert_eq!(
        *types
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![ogma_embedding::ValueType::String]
    );
    context
        .release(error_handle)
        .expect("release error callback");
    context.collect().expect("collect rejected Promise");

    let (panic_handle, panic_callback) = make_callback(&mut context, slots[3]);
    context
        .execute(
            &start,
            &[panic_callback, failure_callback],
            ExecutionRequest::default(),
        )
        .expect("start panicking future");
    executor.poll_all();
    let panic_pump = context
        .pump_promise_jobs(None)
        .expect("pump panicked future");
    assert_eq!(panic_pump.outcome, JobPumpOutcome::Progress);
    assert_eq!(
        *types
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![
            ogma_embedding::ValueType::String,
            ogma_embedding::ValueType::String
        ]
    );

    context
        .release(panic_handle)
        .expect("release panic callback");
    context
        .release(failure_handle)
        .expect("release failure handler");
    context.collect().expect("collect Promise records");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}

#[test]
fn cancellation_rejects_on_owner_thread_and_discards_late_completion() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let types = Arc::new(Mutex::new(Vec::new()));
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = register_async_exports(&mut context);
    let (failure_handle, failure_callback) =
        make_type_recorder(&mut context, 94_023, "test.cancelled", Arc::clone(&types));
    context
        .load_module(compile_module(
            r#"
            function start(callback, onFailure) {
                Promise.resolve(callback()).catch(onFailure);
            }
            "#,
        ))
        .expect("load cancellation fixture");
    let (handle, callback) = make_callback(&mut context, slots[2]);
    let start = function_id(&context, "start");
    context
        .execute(
            &start,
            &[callback, failure_callback],
            ExecutionRequest::default(),
        )
        .expect("start pending future");
    let idle = context
        .run_promise_jobs_until_idle(None)
        .expect("run-until-idle does not wait for a Rust Future");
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
        "cancelled task cannot publish a late completion"
    );
    let report = context
        .pump_promise_jobs(None)
        .expect("pump cancellation rejection");
    assert_eq!(report.outcome, JobPumpOutcome::Progress);
    assert_eq!(context.pending_async_tasks(), 0);
    assert_eq!(
        *types
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![ogma_embedding::ValueType::String]
    );

    context.release(handle).expect("release async callback");
    context
        .release(failure_handle)
        .expect("release failure handler");
    context
        .collect()
        .expect("collect cancelled Promise records");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}

#[test]
fn cancellation_wins_after_worker_completion_before_owner_pump() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let types = Arc::new(Mutex::new(Vec::new()));
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = register_async_exports(&mut context);
    let (failure_handle, failure_callback) =
        make_type_recorder(&mut context, 94_024, "test.cancel-race", Arc::clone(&types));
    context
        .load_module(compile_module(
            r#"
            function start(callback, onFailure) {
                Promise.resolve(callback(10)).catch(onFailure);
            }
            "#,
        ))
        .expect("load cancellation race fixture");
    let (handle, callback) = make_callback(&mut context, slots[0]);
    let start = function_id(&context, "start");
    context
        .execute(
            &start,
            &[callback, failure_callback],
            ExecutionRequest::default(),
        )
        .expect("start async operation");
    let task_id = executor.first_task_id();
    executor.poll_all();
    assert!(executor.wake_count.load(Ordering::Acquire) > 0);
    assert!(
        context
            .cancel_async_task(task_id)
            .expect("cancel completion in mailbox")
    );
    assert_eq!(context.pending_async_tasks(), 0);

    let report = context
        .pump_promise_jobs(None)
        .expect("pump cancellation rejection");
    assert_eq!(report.outcome, JobPumpOutcome::Progress);
    assert_eq!(
        *types
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![ogma_embedding::ValueType::String]
    );
    context.release(handle).expect("release async callback");
    context
        .release(failure_handle)
        .expect("release failure callback");
    context
        .collect()
        .expect("collect cancelled Promise records");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}

#[test]
fn executor_failure_and_shutdown_release_task_accounting() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = register_async_exports(&mut context);
    context
        .load_module(compile_module(
            "function start(callback) { Promise.resolve(callback()).catch(function() {}); }",
        ))
        .expect("load executor failure fixture");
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
        .expect("pump executor rejection");
    assert_eq!(context.pending_async_tasks(), 0);
    context.release(error_handle).expect("release callback");
    context.collect().expect("collect rejected Promise");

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
    context.collect().expect("collect shutdown Promise");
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
    context.collect().expect("collect released callback");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}

#[test]
fn async_host_callback_can_be_started_from_a_nested_promise_reaction() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = register_async_exports(&mut context);
    let (record_handle, record_callback) = make_number_recorder(
        &mut context,
        94_025,
        "test.nested-record",
        Arc::clone(&events),
    );
    context
        .load_module(compile_module(
            r#"
            function start(callback, record) {
                Promise.resolve(1).then(function() {
                    Promise.resolve(callback(40)).then(record);
                });
            }
            "#,
        ))
        .expect("load nested callback fixture");
    let (handle, callback) = make_callback(&mut context, slots[0]);
    let start = function_id(&context, "start");
    context
        .execute(
            &start,
            &[callback, record_callback],
            ExecutionRequest::default(),
        )
        .expect("queue outer Promise reaction");
    let first = context
        .pump_promise_jobs(None)
        .expect("dispatch outer Promise reaction");
    assert_eq!(first.outcome, JobPumpOutcome::PendingExternalWork);
    assert_eq!(first.jobs_executed, 1);
    assert_eq!(context.pending_async_tasks(), 1);
    assert!(
        events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    );

    executor.poll_all();
    let second = context
        .pump_promise_jobs(None)
        .expect("settle nested async call");
    assert_eq!(second.outcome, JobPumpOutcome::Progress);
    assert_eq!(second.jobs_executed, 2);
    assert_eq!(
        *events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![41.0]
    );
    context.release(handle).expect("release async callback");
    context
        .release(record_handle)
        .expect("release recorder callback");
    context.collect().expect("collect nested Promise records");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}

#[test]
fn cancellation_after_context_recreation_releases_old_staged_reactions() {
    let engine = Engine::new(EngineConfig {
        max_pending_jobs: 1,
        ..EngineConfig::default()
    })
    .expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let (async_handle, marker_handle) = {
        let mut context = runtime.create_context().expect("initial Context");
        context.set_async_task_executor(executor.clone());
        let slots = register_async_exports(&mut context);
        let (marker_handle, marker_callback) = make_number_recorder(
            &mut context,
            94_030,
            "test.old-context-marker",
            Arc::new(Mutex::new(Vec::new())),
        );
        let (async_handle, async_callback) = make_callback(&mut context, slots[2]);
        context
            .load_module(compile_module(
                "function start(callback, mark) { Promise.resolve(1).then(mark); callback(); }",
            ))
            .expect("load old-context cleanup fixture");
        let start = function_id(&context, "start");
        context
            .execute(
                &start,
                &[async_callback, marker_callback],
                ExecutionRequest::default(),
            )
            .expect("stage a Promise reaction and start an async task");
        assert_eq!(context.pending_async_tasks(), 1);
        assert_eq!(context.pending_promise_jobs(), 1);
        assert_eq!(executor.pending_count(), 1);
        (async_handle, marker_handle)
    };

    let mut resumed = runtime.create_context().expect("replacement Context");
    assert_eq!(
        resumed.pending_promise_jobs(),
        1,
        "staged reactions retained by an earlier Context count against the Runtime-wide bound"
    );
    let task_id = executor.first_task_id();
    assert!(matches!(
        resumed.cancel_async_task(task_id),
        Err(JobQueueError::QueueFull { capacity: 1 })
    ));
    assert_eq!(
        resumed.pending_async_tasks(),
        1,
        "backpressure does not cancel the task"
    );
    assert_eq!(
        executor.pending_count(),
        1,
        "the executor still owns the Future"
    );

    let cancelled = resumed
        .cancel_pending_promise_jobs()
        .expect("cancel task and old-context PromiseJobs");
    assert_eq!(
        cancelled, 2,
        "one task and one staged Promise reaction are released"
    );
    assert_eq!(resumed.pending_async_tasks(), 0);
    assert_eq!(resumed.pending_promise_jobs(), 0);
    assert_eq!(executor.pending_count(), 0, "old Future is aborted");
    resumed
        .release(async_handle)
        .expect("release old async Function root");
    resumed
        .release(marker_handle)
        .expect("release old marker Function root");
    resumed
        .collect()
        .expect("collect old-context Promise records");
    assert_eq!(
        resumed.heap_stats().external_memory_bytes,
        0,
        "staged reactions from a retained old registry must release their heap charges"
    );
}

#[test]
fn async_task_completion_survives_context_recreation() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let events = Arc::new(Mutex::new(Vec::new()));
    let (async_handle, record_handle) = {
        let mut context = runtime.create_context().expect("initial Context");
        context.set_async_task_executor(executor.clone());
        let slots = register_async_exports(&mut context);
        let (record_handle, record_callback) =
            make_number_recorder(&mut context, 94_010, "test.record", Arc::clone(&events));
        let (async_handle, async_callback) = make_callback(&mut context, slots[0]);
        context
            .load_module(compile_module(
                "function start(callback, record) { Promise.resolve(callback(40)).then(record); }",
            ))
            .expect("load first module");
        let start = function_id(&context, "start");
        context
            .execute(
                &start,
                &[async_callback, record_callback],
                ExecutionRequest::default(),
            )
            .expect("start async task before Context drop");
        assert_eq!(context.pending_async_tasks(), 1);
        (async_handle, record_handle)
    };

    executor.poll_all();
    assert!(
        events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty(),
        "worker completion does not execute JS"
    );
    let mut resumed = runtime.create_context().expect("replacement Context");
    let report = resumed
        .pump_promise_jobs(None)
        .expect("pump completion after Context recreation");
    assert_eq!(report.outcome, JobPumpOutcome::Progress);
    assert_eq!(report.jobs_executed, 2);
    assert_eq!(
        *events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![41.0]
    );
    resumed
        .release(async_handle)
        .expect("release async Function root");
    resumed
        .release(record_handle)
        .expect("release recorder root");
    resumed.collect().expect("collect retained Promise records");
    assert_eq!(resumed.heap_stats().external_memory_bytes, 0);
}

#[test]
fn pump_reports_budget_exhausted_when_future_completes_inside_final_callback() {
    let engine = Engine::new(EngineConfig {
        max_jobs_per_pump: 1,
        ..EngineConfig::default()
    })
    .expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = register_async_exports(&mut context);
    let events = Arc::new(Mutex::new(Vec::new()));
    let (record_handle, record_callback) = make_number_recorder(
        &mut context,
        94_031,
        "test.final-callback-record",
        Arc::clone(&events),
    );
    let poller_executor = Arc::clone(&executor);
    let poller_slot = context
        .register_host_function(
            HostFunctionDescriptor::new(94_027, "test.poll-executor"),
            move |_call, _arguments| {
                poller_executor.poll_all();
                Ok(HostCallCompletion::Normal(Value::undefined()))
            },
        )
        .expect("register executor poll callback");
    let (poller_handle, poller_callback) = make_callback(&mut context, poller_slot);
    context
        .load_module(compile_module(
            "function start(callback, poll, record) { Promise.resolve(callback(41)).then(record); Promise.resolve(1).then(poll); }",
        ))
        .expect("load final-callback race fixture");
    let (async_handle, async_callback) = make_callback(&mut context, slots[0]);
    let start = function_id(&context, "start");
    context
        .execute(
            &start,
            &[async_callback, poller_callback, record_callback],
            ExecutionRequest::default(),
        )
        .expect("start async task and queue executor poll callback");
    assert_eq!(context.pending_async_tasks(), 1);
    assert_eq!(context.pending_promise_jobs(), 1);

    let first = context
        .pump_promise_jobs(None)
        .expect("run final callback which completes the Future");
    assert_eq!(first.jobs_executed, 1);
    assert_eq!(
        first.outcome,
        JobPumpOutcome::BudgetExhausted,
        "the completion is already runnable and must not be reported as external work"
    );
    assert_eq!(context.pending_async_tasks(), 0);
    assert_eq!(context.pending_promise_jobs(), 1);

    let second = context
        .pump_promise_jobs(None)
        .expect("settle completion on the next bounded turn");
    assert_eq!(second.jobs_executed, 1);
    assert_eq!(second.outcome, JobPumpOutcome::BudgetExhausted);
    assert_eq!(context.pending_async_tasks(), 0);
    assert_eq!(context.pending_promise_jobs(), 1);

    let third = context
        .pump_promise_jobs(None)
        .expect("dispatch the Promise reaction on its own bounded turn");
    assert_eq!(third.jobs_executed, 1);
    assert_eq!(third.outcome, JobPumpOutcome::Progress);
    assert_eq!(context.pending_promise_jobs(), 0);
    assert_eq!(
        *events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![42.0]
    );

    context
        .release(async_handle)
        .expect("release async Function");
    context
        .release(poller_handle)
        .expect("release executor poller");
    context
        .release(record_handle)
        .expect("release Promise reaction recorder");
    context.collect().expect("collect settled Promise records");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}

#[test]
fn individual_cancellation_respects_the_bounded_promise_job_capacity() {
    let engine = Engine::new(EngineConfig {
        max_pending_jobs: 1,
        ..EngineConfig::default()
    })
    .expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let types = Arc::new(Mutex::new(Vec::new()));
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = register_async_exports(&mut context);
    let (failure_handle, failure_callback) = make_type_recorder(
        &mut context,
        94_028,
        "test.cancel-backpressure",
        Arc::clone(&types),
    );
    let (mark_handle, mark_callback) = make_number_recorder(
        &mut context,
        94_029,
        "test.cancel-backpressure-mark",
        Arc::new(Mutex::new(Vec::new())),
    );
    context
        .load_module(compile_module(
            r#"
            function start(callback, mark, onFailure) {
                Promise.resolve(1).then(function() { mark(1); });
                Promise.resolve(callback()).catch(onFailure);
            }
            "#,
        ))
        .expect("load cancellation backpressure fixture");
    let (async_handle, async_callback) = make_callback(&mut context, slots[2]);
    let start = function_id(&context, "start");
    context
        .execute(
            &start,
            &[async_callback, mark_callback, failure_callback],
            ExecutionRequest::default(),
        )
        .expect("queue one Promise reaction and start one async task");

    let task_id = executor.first_task_id();
    assert_eq!(context.pending_async_tasks(), 1);
    assert_eq!(context.pending_promise_jobs(), 1);
    assert!(matches!(
        context.cancel_async_task(task_id),
        Err(JobQueueError::QueueFull { capacity: 1 })
    ));
    assert_eq!(
        context.pending_async_tasks(),
        1,
        "failed cancellation is non-mutating"
    );
    assert_eq!(
        executor.pending_count(),
        1,
        "the Future remains owned by the executor"
    );
    assert_eq!(
        context.pending_promise_jobs(),
        1,
        "the PromiseJobs bound is preserved"
    );

    let first = context
        .pump_promise_jobs(None)
        .expect("drain the existing PromiseJob");
    assert_eq!(first.jobs_executed, 1);
    assert_eq!(first.outcome, JobPumpOutcome::PendingExternalWork);
    assert_eq!(context.pending_promise_jobs(), 0);

    assert!(
        context
            .cancel_async_task(task_id)
            .expect("retry cancellation after capacity frees")
    );
    assert_eq!(context.pending_async_tasks(), 0);
    assert_eq!(
        executor.pending_count(),
        0,
        "cancellation aborts the executor-owned Future"
    );
    assert_eq!(context.pending_promise_jobs(), 1);
    let cancelled = context
        .pump_promise_jobs(None)
        .expect("settle the cancellation rejection");
    assert_eq!(cancelled.outcome, JobPumpOutcome::Progress);
    assert_eq!(context.pending_promise_jobs(), 0);
    assert_eq!(
        *types
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![ogma_embedding::ValueType::String]
    );

    context
        .release(async_handle)
        .expect("release async callback");
    context
        .release(mark_handle)
        .expect("release marker callback");
    context
        .release(failure_handle)
        .expect("release rejection handler");
    context
        .collect()
        .expect("collect cancelled Promise records");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}

#[test]
fn one_async_promise_can_schedule_multiple_reactions_with_bounded_capacity() {
    let engine = Engine::new(EngineConfig {
        max_pending_jobs: 1,
        max_jobs_per_pump: 1,
        ..EngineConfig::default()
    })
    .expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let first_events = Arc::new(Mutex::new(Vec::new()));
    let second_events = Arc::new(Mutex::new(Vec::new()));
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = register_async_exports(&mut context);
    let (first_handle, first_callback) = make_number_recorder(
        &mut context,
        94_040,
        "test.multiple-reaction-first",
        Arc::clone(&first_events),
    );
    let (second_handle, second_callback) = make_number_recorder(
        &mut context,
        94_041,
        "test.multiple-reaction-second",
        Arc::clone(&second_events),
    );
    context
        .load_module(compile_module(
            r#"
            function start(callback) {
                return callback(40);
            }
            function subscribe(promise, first, second) {
                Promise.resolve(promise).then(first);
                Promise.resolve(promise).then(second);
            }
            "#,
        ))
        .expect("load multiple reaction fixture");
    let (async_handle, async_callback) = make_callback(&mut context, slots[0]);
    let start = function_id(&context, "start");
    let started = context
        .execute(&start, &[async_callback], ExecutionRequest::default())
        .expect("start one async operation");
    let promise = match started.completion {
        ogma_embedding::ExecutionCompletion::Return(value)
            if value.value_type() == ogma_embedding::ValueType::Object =>
        {
            value
        }
        completion => panic!("expected async export to return a Promise, got {completion:?}"),
    };
    let promise_handle = context.persist(promise).expect("persist async Promise");
    let subscribe = function_id(&context, "subscribe");
    let promise = context
        .resolve(promise_handle)
        .expect("resolve async Promise");
    context
        .execute(
            &subscribe,
            &[promise, first_callback, second_callback],
            ExecutionRequest::default(),
        )
        .expect("attach two reactions to the same pending async Promise");
    assert_eq!(context.pending_async_tasks(), 1);
    assert_eq!(context.pending_promise_jobs(), 0);

    executor.poll_all();
    let settlement = context
        .pump_promise_jobs(None)
        .expect("settle Promise and retain all registered reactions");
    assert_eq!(settlement.outcome, JobPumpOutcome::BudgetExhausted);
    assert_eq!(settlement.jobs_executed, 1);
    assert_eq!(context.pending_async_tasks(), 0);
    assert_eq!(context.pending_promise_jobs(), 1);
    assert!(
        first_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    );
    assert!(
        second_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    );

    let first_reaction = context
        .pump_promise_jobs(None)
        .expect("dispatch first registered reaction");
    assert_eq!(first_reaction.outcome, JobPumpOutcome::BudgetExhausted);
    assert_eq!(first_reaction.jobs_executed, 1);
    assert_eq!(
        *first_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![41.0]
    );
    assert!(
        second_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    );
    assert_eq!(context.pending_promise_jobs(), 1);

    let second_reaction = context
        .pump_promise_jobs(None)
        .expect("dispatch second registered reaction");
    assert_eq!(second_reaction.outcome, JobPumpOutcome::Progress);
    assert_eq!(second_reaction.jobs_executed, 1);
    assert_eq!(
        *second_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![41.0]
    );
    assert_eq!(context.pending_promise_jobs(), 0);

    context
        .release(promise_handle)
        .expect("release async Promise");
    context
        .release(async_handle)
        .expect("release async callback");
    context
        .release(first_handle)
        .expect("release first reaction callback");
    context
        .release(second_handle)
        .expect("release second reaction callback");
    context.collect().expect("collect all Promise records");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}

#[test]
fn child_promise_fulfillment_fanout_uses_one_bounded_batch() {
    let engine = Engine::new(EngineConfig {
        max_pending_jobs: 1,
        max_jobs_per_pump: 1,
        ..EngineConfig::default()
    })
    .expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let first_events = Arc::new(Mutex::new(Vec::new()));
    let second_events = Arc::new(Mutex::new(Vec::new()));
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = register_async_exports(&mut context);
    let (first_handle, first_callback) = make_number_recorder(
        &mut context,
        94_044,
        "test.child-fulfillment-first",
        Arc::clone(&first_events),
    );
    let (second_handle, second_callback) = make_number_recorder(
        &mut context,
        94_045,
        "test.child-fulfillment-second",
        Arc::clone(&second_events),
    );
    context
        .load_module(compile_module(
            r#"
            function start(callback, first, second) {
                const child = Promise.resolve(callback(40)).then(function(value) {
                    return value + 1;
                });
                child.then(first);
                child.then(second);
            }
            "#,
        ))
        .expect("load child fulfillment fanout fixture");
    let (async_handle, async_callback) = make_callback(&mut context, slots[0]);
    let start = function_id(&context, "start");
    context
        .execute(
            &start,
            &[async_callback, first_callback, second_callback],
            ExecutionRequest::default(),
        )
        .expect("start async Promise chain");
    assert_eq!(context.pending_async_tasks(), 1);
    assert_eq!(context.pending_promise_jobs(), 0);

    executor.poll_all();
    let settlement = context
        .pump_promise_jobs(None)
        .expect("settle async source Promise");
    assert_eq!(settlement.outcome, JobPumpOutcome::BudgetExhausted);
    assert_eq!(context.pending_promise_jobs(), 1);

    let child_settlement = context
        .pump_promise_jobs(None)
        .expect("settle child Promise and batch its two reactions");
    assert_eq!(child_settlement.outcome, JobPumpOutcome::BudgetExhausted);
    assert_eq!(child_settlement.jobs_executed, 1);
    assert_eq!(context.pending_promise_jobs(), 1);

    let first = context
        .pump_promise_jobs(None)
        .expect("dispatch first child-Promise reaction");
    assert_eq!(first.outcome, JobPumpOutcome::BudgetExhausted);
    assert_eq!(
        *first_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![41.0]
    );
    assert!(
        second_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    );

    let second = context
        .pump_promise_jobs(None)
        .expect("dispatch second child-Promise reaction");
    assert_eq!(second.outcome, JobPumpOutcome::Progress);
    assert_eq!(
        *second_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![41.0]
    );
    assert_eq!(context.pending_promise_jobs(), 0);

    context
        .release(async_handle)
        .expect("release async callback");
    context
        .release(first_handle)
        .expect("release first reaction callback");
    context
        .release(second_handle)
        .expect("release second reaction callback");
    context.collect().expect("collect child Promise chain");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}

#[test]
fn child_promise_rejection_fanout_uses_one_bounded_batch() {
    let engine = Engine::new(EngineConfig {
        max_pending_jobs: 1,
        max_jobs_per_pump: 1,
        ..EngineConfig::default()
    })
    .expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let first_events = Arc::new(Mutex::new(Vec::new()));
    let second_events = Arc::new(Mutex::new(Vec::new()));
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = register_async_exports(&mut context);
    let (first_handle, first_callback) = make_type_recorder(
        &mut context,
        94_046,
        "test.child-rejection-first",
        Arc::clone(&first_events),
    );
    let (second_handle, second_callback) = make_type_recorder(
        &mut context,
        94_047,
        "test.child-rejection-second",
        Arc::clone(&second_events),
    );
    context
        .load_module(compile_module(
            r#"
            function start(callback, first, second) {
                const child = Promise.resolve(callback()).then(
                    function(value) { return value; },
                    function(reason) { throw reason; }
                );
                child.catch(first);
                child.catch(second);
            }
            "#,
        ))
        .expect("load child rejection fanout fixture");
    let (async_handle, async_callback) = make_callback(&mut context, slots[1]);
    let start = function_id(&context, "start");
    context
        .execute(
            &start,
            &[async_callback, first_callback, second_callback],
            ExecutionRequest::default(),
        )
        .expect("start rejecting async Promise chain");
    assert_eq!(context.pending_async_tasks(), 1);
    assert_eq!(context.pending_promise_jobs(), 0);

    executor.poll_all();
    let settlement = context
        .pump_promise_jobs(None)
        .expect("reject async source Promise");
    assert_eq!(settlement.outcome, JobPumpOutcome::BudgetExhausted);
    assert_eq!(context.pending_promise_jobs(), 1);

    let child_settlement = context
        .pump_promise_jobs(None)
        .expect("reject child Promise and batch its two catch reactions");
    assert_eq!(child_settlement.outcome, JobPumpOutcome::BudgetExhausted);
    assert_eq!(child_settlement.jobs_executed, 1);
    assert_eq!(context.pending_promise_jobs(), 1);

    let first = context
        .pump_promise_jobs(None)
        .expect("dispatch first child-Promise catch");
    assert_eq!(first.outcome, JobPumpOutcome::BudgetExhausted);
    assert_eq!(
        *first_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![ogma_embedding::ValueType::String]
    );
    assert!(
        second_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    );

    let second = context
        .pump_promise_jobs(None)
        .expect("dispatch second child-Promise catch");
    assert_eq!(second.outcome, JobPumpOutcome::Progress);
    assert_eq!(
        *second_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![ogma_embedding::ValueType::String]
    );
    assert_eq!(context.pending_promise_jobs(), 0);

    context
        .release(async_handle)
        .expect("release async callback");
    context
        .release(first_handle)
        .expect("release first rejection callback");
    context
        .release(second_handle)
        .expect("release second rejection callback");
    context
        .collect()
        .expect("collect rejected child Promise chain");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}

#[test]
fn shutdown_releases_active_async_promise_reaction_batch() {
    let engine = Engine::new(EngineConfig {
        max_pending_jobs: 1,
        max_jobs_per_pump: 1,
        ..EngineConfig::default()
    })
    .expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let first_events = Arc::new(Mutex::new(Vec::new()));
    let second_events = Arc::new(Mutex::new(Vec::new()));
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = register_async_exports(&mut context);
    let (first_handle, first_callback) = make_number_recorder(
        &mut context,
        94_042,
        "test.shutdown-batch-first",
        Arc::clone(&first_events),
    );
    let (second_handle, second_callback) = make_number_recorder(
        &mut context,
        94_043,
        "test.shutdown-batch-second",
        Arc::clone(&second_events),
    );
    context
        .load_module(compile_module(
            r#"
            function start(callback) {
                return callback(40);
            }
            function subscribe(promise, first, second) {
                Promise.resolve(promise).then(first);
                Promise.resolve(promise).then(second);
            }
            "#,
        ))
        .expect("load shutdown batch fixture");
    let (async_handle, async_callback) = make_callback(&mut context, slots[0]);
    let start = function_id(&context, "start");
    let started = context
        .execute(&start, &[async_callback], ExecutionRequest::default())
        .expect("start async operation");
    let promise = match started.completion {
        ogma_embedding::ExecutionCompletion::Return(value)
            if value.value_type() == ogma_embedding::ValueType::Object =>
        {
            value
        }
        completion => panic!("expected async Promise, got {completion:?}"),
    };
    let promise_handle = context.persist(promise).expect("persist async Promise");
    let subscribe = function_id(&context, "subscribe");
    let promise = context
        .resolve(promise_handle)
        .expect("resolve async Promise");
    context
        .execute(
            &subscribe,
            &[promise, first_callback, second_callback],
            ExecutionRequest::default(),
        )
        .expect("subscribe two reactions");

    executor.poll_all();
    assert_eq!(
        context
            .pump_promise_jobs(None)
            .expect("settle async Promise")
            .outcome,
        JobPumpOutcome::BudgetExhausted
    );
    assert_eq!(
        context
            .pump_promise_jobs(None)
            .expect("dispatch first reaction")
            .outcome,
        JobPumpOutcome::BudgetExhausted
    );
    assert_eq!(
        *first_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![41.0]
    );
    assert!(
        second_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    );
    assert_eq!(context.pending_promise_jobs(), 1);

    context
        .shutdown_promise_jobs()
        .expect("shutdown releases active reaction batch");
    assert_eq!(context.pending_promise_jobs(), 0);
    assert_eq!(
        context.promise_job_state(),
        ogma_embedding::JobQueueState::Shutdown
    );
    context.release(promise_handle).expect("release Promise");
    context
        .release(async_handle)
        .expect("release async callback");
    context
        .release(first_handle)
        .expect("release first callback");
    context
        .release(second_handle)
        .expect("release second callback");
    context.collect().expect("collect shutdown batch roots");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}

#[test]
fn async_task_and_promise_job_capacities_are_bounded_independently() {
    let engine = Engine::new(EngineConfig {
        max_pending_jobs: 1,
        ..EngineConfig::default()
    })
    .expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let executor = Arc::new(ManualExecutor::default());
    let types = Arc::new(Mutex::new(Vec::new()));
    let mut context = runtime.create_context().expect("Context");
    context.set_async_task_executor(executor.clone());
    let slots = register_async_exports(&mut context);
    let (failure_handle, failure_callback) = make_type_recorder(
        &mut context,
        94_026,
        "test.backpressure",
        Arc::clone(&types),
    );
    context
        .load_module(compile_module(
            r#"
            function start(callback, onFailure) {
                callback(1);
                Promise.resolve(callback(2)).catch(onFailure);
            }
            "#,
        ))
        .expect("load backpressure fixture");
    let (handle, callback) = make_callback(&mut context, slots[0]);
    context.collect().expect("clear setup garbage");
    let retained_callback_bytes = context.heap_stats().external_memory_bytes;
    let start = function_id(&context, "start");
    context
        .execute(
            &start,
            &[callback, failure_callback],
            ExecutionRequest::default(),
        )
        .expect("invoke async callback twice");
    assert_eq!(context.pending_async_tasks(), 1);
    assert_eq!(
        context.pending_promise_jobs(),
        1,
        "catch reaction for the rejected async Promise is still bounded and schedulable"
    );
    assert_eq!(executor.pending_count(), 1);
    let report = context
        .pump_promise_jobs(None)
        .expect("pump backpressure rejection");
    assert_eq!(report.outcome, JobPumpOutcome::PendingExternalWork);
    assert_eq!(
        *types
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec![ogma_embedding::ValueType::String]
    );

    context
        .cancel_pending_promise_jobs()
        .expect("cancel remaining async work");
    assert_eq!(context.pending_async_tasks(), 0);
    context
        .collect()
        .expect("collect cancelled Promise records");
    assert_eq!(
        context.heap_stats().external_memory_bytes,
        retained_callback_bytes
    );
    context.release(handle).expect("release async callback");
    context
        .release(failure_handle)
        .expect("release failure handler");
    context.collect().expect("collect released callback roots");
    assert_eq!(context.heap_stats().external_memory_bytes, 0);
}
