//! External Rust consumer smoke tests for the production embedding API.
//!
//! These tests compile JavaScript and TypeScript to verified OGMB artifacts,
//! execute them through the public Engine/Runtime/Context API, and exercise
//! generated and manually registered Rust host callbacks.

use ogma_compiler::compile_to_bytecode;
use ogma_embedding::{
    Engine, EngineConfig, ExecutionCompletion, ExecutionRequest, ExportFunctionDescriptor,
    ExportModuleDescriptor, HostCallCompletion, HostFunctionDescriptor, PersistentCompletion,
    Value, ogma_export,
};
use ogma_frontend::{ParseRequestOptions, SourceFile, parse, parse_typescript};
use ogma_interpreter::{ExecutableModule, HostError, InstructionLocation, NoHost};
use oxc_allocator::Allocator;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

fn compile_module(source_text: &str) -> Vec<Vec<u8>> {
    let allocator = Allocator::default();
    let source = SourceFile::new(
        "rust-consumer-smoke",
        "memory:///rust-consumer-smoke.js",
        None,
        source_text,
    )
    .expect("valid source");
    let parsed = parse(&allocator, &source, ParseRequestOptions::default()).expect("source parses");
    compile_to_bytecode(&parsed)
        .expect("source compiles to verified M1 OGMB")
        .functions
        .into_iter()
        .map(|function| function.artifact.bytes)
        .collect()
}

fn compile_typescript_module(source_text: &str) -> Vec<Vec<u8>> {
    let allocator = Allocator::default();
    let source = SourceFile::new(
        "rust-typescript-binding-consumer",
        "memory:///rust-typescript-binding-consumer.ts",
        None,
        source_text,
    )
    .expect("valid TypeScript source");
    let parsed = parse_typescript(&allocator, &source, ParseRequestOptions::default(), false)
        .expect("TypeScript source parses and type-only syntax is erased");
    compile_to_bytecode(&parsed)
        .expect("TypeScript consumer compiles to verified M1 OGMB")
        .functions
        .into_iter()
        .map(|function| function.artifact.bytes)
        .collect()
}

/// Rust function exposed through an automatically generated host adapter.
#[ogma_export(id = 9_001)]
pub fn typed_add(left: f64, right: f64) -> f64 {
    left + right
}

/// Optional argument/result mapping exposed through an automatically generated host adapter.
#[ogma_export(id = 9_002)]
pub fn typed_maybe(value: Option<i32>) -> Option<i32> {
    value
}

/// Fallible String conversion exposed through an automatically generated host adapter.
#[ogma_export(id = 9_003)]
pub fn typed_parse(value: String) -> Result<i32, String> {
    value
        .parse()
        .map_err(|_| "typed_parse expected an integer".to_owned())
}

static TYPED_FUNCTIONS: &[&ExportFunctionDescriptor] = &[
    &__OGMA_EXPORT_typed_add,
    &__OGMA_EXPORT_typed_maybe,
    &__OGMA_EXPORT_typed_parse,
];

static TYPED_MODULE: ExportModuleDescriptor = ExportModuleDescriptor {
    metadata_abi_major: ogma_embedding::EXPORT_METADATA_ABI_MAJOR,
    metadata_abi_minor: ogma_embedding::EXPORT_METADATA_ABI_MINOR,
    runtime_abi_major: ogma_embedding::ABI_VERSION,
    runtime_abi_minor: ogma_embedding::ABI_MINOR,
    specifier: "ogma:typed",
    version: "1.0.0",
    required_capabilities: 0,
    functions: TYPED_FUNCTIONS,
    types: &[],
};

#[test]
fn generated_typed_adapters_round_trip_through_typescript_and_the_interpreter() {
    let engine = Engine::new(EngineConfig::default()).expect("valid Engine");
    let mut runtime = engine.create_runtime().expect("owner-thread Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .load_module(compile_typescript_module(
            r#"
function invokeAdd(callback: any): number {
    return callback(19, 23);
}
function invokeMaybeNone(callback: any): number | undefined {
    return callback(undefined);
}
function invokeMaybeSome(callback: any): number | undefined {
    return callback(41);
}
function invokeMaybeNull(callback: any): number | undefined {
    return callback(null);
}
function invokeMaybeFractional(callback: any): number | undefined {
    return callback(1.5);
}
function invokeParse(callback: any): number {
    return callback("42");
}
function invokeParseError(callback: any): number {
    return callback("not-an-integer");
}
function invokeWrongType(callback: any): number {
    return callback("not-a-number", 23);
}
function invokeWrongArity(callback: any): number {
    return callback(19);
}
"#,
        ))
        .expect("TypeScript consumer module verifies and loads");

    let functions = context.functions().expect("consumer function metadata");
    let find_function = |name: &str| {
        functions
            .iter()
            .find(|function| function.name == name)
            .unwrap_or_else(|| panic!("consumer function {name} is present"))
            .id
            .clone()
    };
    let invoke_add = find_function("invokeAdd");
    let invoke_maybe_none = find_function("invokeMaybeNone");
    let invoke_maybe_some = find_function("invokeMaybeSome");
    let invoke_maybe_null = find_function("invokeMaybeNull");
    let invoke_maybe_fractional = find_function("invokeMaybeFractional");
    let invoke_parse = find_function("invokeParse");
    let invoke_parse_error = find_function("invokeParseError");
    let invoke_wrong_type = find_function("invokeWrongType");
    let invoke_wrong_arity = find_function("invokeWrongArity");

    let slots = context
        .register_export_module(
            &TYPED_MODULE,
            vec![
                __OGMA_BINDING_typed_add(),
                __OGMA_BINDING_typed_maybe(),
                __OGMA_BINDING_typed_parse(),
            ],
        )
        .expect("generated typed factories register the matching static module");

    let add = context
        .create_host_function(slots[0])
        .expect("typed_add becomes a persistent JavaScript Function");
    let maybe = context
        .create_host_function(slots[1])
        .expect("typed_maybe becomes a persistent JavaScript Function");
    let parse = context
        .create_host_function(slots[2])
        .expect("typed_parse becomes a persistent JavaScript Function");

    let add_value = context.resolve(add).expect("resolve add callback");
    let report = context
        .execute(&invoke_add, &[add_value], ExecutionRequest::default())
        .expect("TypeScript invokes the generated Rust adapter");
    assert!(matches!(
        report.completion,
        ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
    ));

    let maybe_value = context.resolve(maybe).expect("resolve maybe callback");
    let report = context
        .execute(
            &invoke_maybe_none,
            &[maybe_value],
            ExecutionRequest::default(),
        )
        .expect("undefined maps to None and back");
    assert!(matches!(
        report.completion,
        ExecutionCompletion::Return(value) if value.is_undefined()
    ));

    let maybe_value = context.resolve(maybe).expect("resolve maybe callback");
    let report = context
        .execute(
            &invoke_maybe_some,
            &[maybe_value],
            ExecutionRequest::default(),
        )
        .expect("Some(i32) maps through a checked Number");
    assert!(matches!(
        report.completion,
        ExecutionCompletion::Return(value) if value.as_number() == Some(41.0)
    ));

    let maybe_value = context.resolve(maybe).expect("resolve maybe callback");
    let report = context
        .execute(
            &invoke_maybe_null,
            &[maybe_value],
            ExecutionRequest::default(),
        )
        .expect("null is not collapsed into None");
    assert!(matches!(report.completion, ExecutionCompletion::Throw(_)));

    let maybe_value = context.resolve(maybe).expect("resolve maybe callback");
    let report = context
        .execute(
            &invoke_maybe_fractional,
            &[maybe_value],
            ExecutionRequest::default(),
        )
        .expect("fractional Number is rejected for i32");
    assert!(matches!(report.completion, ExecutionCompletion::Throw(_)));

    let parse_value = context.resolve(parse).expect("resolve parse callback");
    let report = context
        .execute(&invoke_parse, &[parse_value], ExecutionRequest::default())
        .expect("owned String converts and Rust Result::Ok returns a Number");
    assert!(matches!(
        report.completion,
        ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
    ));

    let parse_value = context.resolve(parse).expect("resolve parse callback");
    let report = context
        .execute(
            &invoke_parse_error,
            &[parse_value],
            ExecutionRequest::default(),
        )
        .expect("Rust Result::Err propagates as a JavaScript throw");
    assert!(matches!(report.completion, ExecutionCompletion::Throw(_)));

    let add_value = context.resolve(add).expect("resolve add callback");
    let report = context
        .execute(
            &invoke_wrong_type,
            &[add_value],
            ExecutionRequest::default(),
        )
        .expect("wrong JavaScript value fails closed");
    assert!(matches!(report.completion, ExecutionCompletion::Throw(_)));

    let add_value = context.resolve(add).expect("resolve add callback");
    let report = context
        .execute(
            &invoke_wrong_arity,
            &[add_value],
            ExecutionRequest::default(),
        )
        .expect("wrong arity fails closed");
    assert!(matches!(report.completion, ExecutionCompletion::Throw(_)));

    context.release(add).expect("release add function root");
    context.release(maybe).expect("release maybe function root");
    context.release(parse).expect("release parse function root");
    for slot in slots {
        context
            .unregister_host_function(slot)
            .expect("unregister generated binding");
    }
}

#[test]
fn external_rust_consumer_creates_runtime_executes_and_releases_persistent_results() {
    let engine = Engine::new(EngineConfig::default()).expect("validated engine");
    let mut runtime = engine.create_runtime().expect("owner-thread Runtime");
    let runtime_id = runtime.id();
    let mut context = runtime.create_context().expect("scoped Context");
    context
        .load_module(compile_module("function add(a, b) { return a + b; }"))
        .expect("verified module");
    let add_id = context
        .functions()
        .expect("verified function metadata")
        .into_iter()
        .find(|function| function.name == "add")
        .expect("compiled add function")
        .id;

    let report = context
        .execute_persistent(
            &add_id,
            &[Value::number(19.0), Value::number(23.0)],
            ExecutionRequest::default(),
        )
        .expect("real interpreter execution");
    let PersistentCompletion::Return(result) = report.completion else {
        panic!("expected normal Return completion");
    };
    assert_eq!(
        context
            .resolve(result)
            .expect("persistent Runtime value")
            .as_number(),
        Some(42.0)
    );
    context.collect().expect("explicit GC");
    assert_eq!(
        context
            .resolve(result)
            .expect("value survives explicit GC")
            .as_number(),
        Some(42.0)
    );
    context.release(result).expect("release Runtime root");
    assert!(context.resolve(result).is_err());
    drop(context);

    let next_context = runtime.create_context().expect("Context can be recreated");
    drop(next_context);
    assert_eq!(runtime.id(), runtime_id);
}

#[test]
fn external_rust_consumer_registers_a_host_callback_and_observes_throw() {
    let engine = Engine::new(EngineConfig::default()).expect("validated engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/core-ir/fixtures/positive-host-call.json"
    ))
    .expect("Core IR fixture JSON");
    let document: ogma_core_ir::FunctionDocument =
        serde_json::from_value(fixture).expect("Core IR schema");
    let module = ogma_compiler::bytecode::compile_functions(&[document])
        .expect("Core IR compiles to OGMB")
        .into_iter()
        .map(|function| function.artifact.bytes)
        .collect::<Vec<_>>();
    context
        .load_module(module)
        .expect("verified host-call OGMB");
    context
        .register_host_function(
            HostFunctionDescriptor::new(1, "benchmark.host.echo"),
            |_call, _arguments| Ok(HostCallCompletion::Throw(Value::number(73.0))),
        )
        .expect("register Rust host callback");
    let report = context
        .execute(
            "fn_host_call",
            &[Value::number(1.0)],
            ExecutionRequest::default(),
        )
        .expect("host call completes as JS Throw");
    assert!(matches!(
        report.completion,
        ExecutionCompletion::Throw(value) if value.as_number() == Some(73.0)
    ));
}

#[test]
fn external_rust_consumer_calls_registered_host_function_from_javascript_and_jobs() {
    let engine = Engine::new(EngineConfig::default()).expect("validated engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .load_module(compile_module(
            "function invoke(receiver, callback, value) { receiver.callback = callback; return receiver.callback(value); } function schedule(callback) { return Promise.resolve(21).then(callback); } function scheduleWithCatch(callback, onRejected) { return Promise.resolve(21).then(callback).catch(onRejected); }",
        ))
        .expect("source compiles to verified OGMB");
    let functions = context.functions().expect("function metadata");
    let invoke_id = functions
        .iter()
        .find(|function| function.name == "invoke")
        .expect("invoke function")
        .id
        .clone();
    let schedule_id = functions
        .iter()
        .find(|function| function.name == "schedule")
        .expect("schedule function")
        .id
        .clone();
    let schedule_with_catch_id = functions
        .iter()
        .find(|function| function.name == "scheduleWithCatch")
        .expect("scheduleWithCatch function")
        .id
        .clone();

    let nested_module = Rc::new(
        ExecutableModule::load(compile_module(
            "function double(value) { return value + value; }",
        ))
        .expect("nested callback target is a verified OGMB module"),
    );
    let nested_function_id = nested_module
        .functions()
        .into_iter()
        .find(|function| function.name == "double")
        .expect("nested function")
        .id;
    let callback_module = Rc::clone(&nested_module);
    let callback_function_id = nested_function_id.clone();
    const REQUIRED_CAPABILITIES: u64 = 1 << 1;
    context.set_capabilities(REQUIRED_CAPABILITIES);
    let calls = Rc::new(Cell::new(0));
    let callback_calls = Rc::clone(&calls);
    let method_receivers = Rc::new(Cell::new(0));
    let observed_method_receivers = Rc::clone(&method_receivers);
    let undefined_receivers = Rc::new(Cell::new(0));
    let observed_undefined_receivers = Rc::clone(&undefined_receivers);
    let slot = context
        .register_host_function(
            HostFunctionDescriptor::new(91, "consumer.double")
                .requiring_capabilities(REQUIRED_CAPABILITIES),
            move |call, arguments| {
                if call.this_value().is_undefined() {
                    observed_undefined_receivers.set(observed_undefined_receivers.get() + 1);
                } else {
                    observed_method_receivers.set(observed_method_receivers.get() + 1);
                }
                call.collect().map_err(|_| HostError::CallbackFailed)?;
                callback_calls.set(callback_calls.get() + 1);
                let mut nested_host = NoHost;
                match call
                    .execute_nested(
                        &callback_module,
                        &callback_function_id,
                        arguments,
                        &mut nested_host,
                    )
                    .map_err(|_| HostError::CallbackFailed)?
                {
                    ExecutionCompletion::Return(value) => Ok(HostCallCompletion::Normal(value)),
                    ExecutionCompletion::Throw(value) => Ok(HostCallCompletion::Throw(value)),
                    ExecutionCompletion::Interrupted(reason) => {
                        Ok(HostCallCompletion::Interrupted(reason))
                    }
                }
            },
        )
        .expect("register Rust callback");
    let callback_handle = context
        .create_host_function(slot)
        .expect("create persistent JS Function value");
    let receiver = context.create_object().expect("create JS method receiver");
    let receiver_handle = context.persist(receiver).expect("persist method receiver");

    context.collect().expect("host Function value survives GC");
    let callback = context
        .resolve(callback_handle)
        .expect("callback root survives GC");
    let receiver = context
        .resolve(receiver_handle)
        .expect("method receiver root survives GC");
    let direct = context
        .execute(
            &invoke_id,
            &[receiver, callback, Value::number(21.0)],
            ExecutionRequest::default(),
        )
        .expect("ordinary JavaScript Call dispatches to Rust");
    assert!(matches!(
        direct.completion,
        ExecutionCompletion::Return(value) if value.as_number() == Some(42.0)
    ));
    assert_eq!(calls.get(), 1);
    assert_eq!(
        method_receivers.get(),
        1,
        "method calls preserve their receiver"
    );
    assert_eq!(undefined_receivers.get(), 0);

    let scheduled = context
        .execute(&schedule_id, &[callback], ExecutionRequest::default())
        .expect("Promise.resolve(...).then(hostFunction) executes");
    assert!(matches!(
        scheduled.completion,
        ExecutionCompletion::Return(_)
    ));
    assert_eq!(context.pending_promise_jobs(), 1);
    context.collect().expect("queued host callback survives GC");
    let pump = context
        .pump_promise_jobs(None)
        .expect("pump host PromiseJob");
    assert_eq!(pump.outcome, ogma_embedding::JobPumpOutcome::Progress);
    assert_eq!(pump.jobs_executed, 1);
    assert_eq!(context.pending_promise_jobs(), 0);
    assert_eq!(calls.get(), 2);
    assert_eq!(method_receivers.get(), 1);
    assert_eq!(
        undefined_receivers.get(),
        1,
        "PromiseJobs use an undefined receiver"
    );

    context.set_capabilities(0);
    let receiver = context
        .resolve(receiver_handle)
        .expect("method receiver remains rooted");
    let callback = context
        .resolve(callback_handle)
        .expect("host callback remains rooted");
    let denied = context
        .execute(
            &invoke_id,
            &[receiver, callback, Value::number(3.0)],
            ExecutionRequest::default(),
        )
        .expect("capability denial is a JavaScript throw completion");
    assert!(matches!(denied.completion, ExecutionCompletion::Throw(_)));
    assert_eq!(calls.get(), 2, "denied capabilities must not invoke Rust");
    context.set_capabilities(REQUIRED_CAPABILITIES);

    let rejection_calls = Rc::new(Cell::new(0));
    let observed_rejection_calls = Rc::clone(&rejection_calls);
    let rejection_slot = context
        .register_host_function(
            HostFunctionDescriptor::new(92, "consumer.catch")
                .requiring_capabilities(REQUIRED_CAPABILITIES),
            move |_call, _arguments| {
                observed_rejection_calls.set(observed_rejection_calls.get() + 1);
                Ok(HostCallCompletion::Normal(Value::number(88.0)))
            },
        )
        .expect("register Promise rejection handler");
    let rejection_handle = context
        .create_host_function(rejection_slot)
        .expect("create Promise rejection handler Function value");
    let rejection_handler = context
        .resolve(rejection_handle)
        .expect("resolve rejection handler");
    let queued_before_unregister = context
        .execute(
            &schedule_with_catch_id,
            &[callback, rejection_handler],
            ExecutionRequest::default(),
        )
        .expect("queue a host callback with a rejection handler before unregister");
    assert!(matches!(
        queued_before_unregister.completion,
        ExecutionCompletion::Return(_)
    ));
    assert_eq!(context.pending_promise_jobs(), 1);

    context
        .unregister_host_function(slot)
        .expect("unregister invalidates old host Function token");
    let receiver = context
        .resolve(receiver_handle)
        .expect("method receiver remains rooted after GC");
    let stale = context
        .execute(
            &invoke_id,
            &[receiver, callback, Value::number(3.0)],
            ExecutionRequest::default(),
        )
        .expect("stale JS Function produces a JavaScript Throw completion");
    assert!(matches!(stale.completion, ExecutionCompletion::Throw(_)));
    assert_eq!(
        calls.get(),
        2,
        "stale function must not reach a recycled slot"
    );

    let replacement_calls = Rc::new(Cell::new(0));
    let observed_replacement_calls = Rc::clone(&replacement_calls);
    let replacement_slot = context
        .register_host_function(
            HostFunctionDescriptor::new(91, "consumer.double"),
            move |_call, _arguments| {
                observed_replacement_calls.set(observed_replacement_calls.get() + 1);
                Ok(HostCallCompletion::Normal(Value::number(99.0)))
            },
        )
        .expect("re-register same stable ID and name in a new generation");
    let replacement_handle = context
        .create_host_function(replacement_slot)
        .expect("create replacement function");
    let stale_job_pump = context
        .pump_promise_jobs(None)
        .expect("stale PromiseJob is rejected without aborting the pump");
    assert_eq!(
        stale_job_pump.outcome,
        ogma_embedding::JobPumpOutcome::Progress
    );
    assert_eq!(stale_job_pump.jobs_executed, 2);
    assert_eq!(context.pending_promise_jobs(), 0);
    assert_eq!(
        replacement_calls.get(),
        0,
        "queued callback from an older generation must not invoke the replacement"
    );
    assert_eq!(
        rejection_calls.get(),
        1,
        "the stale callback rejects its Promise and runs the registered catch handler"
    );
    let replacement = context
        .resolve(replacement_handle)
        .expect("replacement value");
    let receiver = context
        .resolve(receiver_handle)
        .expect("method receiver is still rooted");
    let fresh = context
        .execute(
            &invoke_id,
            &[receiver, replacement, Value::number(3.0)],
            ExecutionRequest::default(),
        )
        .expect("replacement function is callable");
    assert!(matches!(
        fresh.completion,
        ExecutionCompletion::Return(value) if value.as_number() == Some(99.0)
    ));
    assert_eq!(replacement_calls.get(), 1);

    context
        .release(callback_handle)
        .expect("release old callback root");
    context
        .release(receiver_handle)
        .expect("release method receiver root");
    context
        .release(replacement_handle)
        .expect("release replacement root");
    context
        .release(rejection_handle)
        .expect("release rejection handler root");
    context
        .unregister_host_function(replacement_slot)
        .expect("unregister replacement");
    context
        .unregister_host_function(rejection_slot)
        .expect("unregister rejection handler");
}

#[test]
fn public_rust_binding_callback_receives_typescript_source_identity() {
    let engine = Engine::new(EngineConfig::default()).expect("validated Engine");
    let mut runtime = engine.create_runtime().expect("owner-thread Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .load_module(compile_typescript_module(
            "function run(callback, value: number) { return callback(value); }",
        ))
        .expect("TypeScript module compiles and loads");
    let run_id = context
        .functions()
        .expect("verified function metadata")
        .into_iter()
        .find(|function| function.name == "run")
        .expect("run function")
        .id;
    let observed_site = Rc::new(RefCell::new(None::<InstructionLocation>));
    let callback_site = Rc::clone(&observed_site);
    let slot = context
        .register_host_function(
            HostFunctionDescriptor::new(9_099, "consumer.source-aware"),
            move |call, arguments| {
                *callback_site.borrow_mut() = call.call_site().cloned();
                Ok(HostCallCompletion::Normal(
                    arguments.first().copied().unwrap_or(Value::undefined()),
                ))
            },
        )
        .expect("register source-aware Rust callback");
    let callback = context
        .create_host_function(slot)
        .expect("create JS host function");
    let callback = context.resolve(callback).expect("resolve JS host function");
    let report = context
        .execute(
            &run_id,
            &[callback, Value::number(41.0)],
            ExecutionRequest::default(),
        )
        .expect("TypeScript invokes the Rust callback through the public embedding API");
    assert!(matches!(
        report.completion,
        ExecutionCompletion::Return(value) if value.as_number() == Some(41.0)
    ));

    let call_site = observed_site
        .borrow()
        .clone()
        .expect("public Rust callback receives its VM call-site snapshot");
    assert_eq!(
        call_site
            .source
            .as_ref()
            .and_then(|source| source["origin"].as_str()),
        Some("user")
    );
    let source_file = call_site
        .source_file
        .expect("call-site snapshot carries the source-file descriptor");
    assert_eq!(source_file["path"], "rust-typescript-binding-consumer.ts");
    assert_eq!(source_file["language"], "typescript");
    assert_eq!(source_file["sha256"].as_str().map(str::len), Some(64));
    context
        .unregister_host_function(slot)
        .expect("unregister source-aware callback");
}
