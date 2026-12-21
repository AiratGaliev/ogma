//! End-to-end VM tests for the optional native F64 call path.
//!
//! These tests use a Rust callback in place of a linked object symbol. The
//! host-side shared-library integration is exercised by ogma-host on Linux.
use ogma_compiler::compile_to_bytecode;
use ogma_embedding::{
    Engine, EngineConfig, ExecutionCompletion, ExecutionRequest, NativeF64FunctionDescriptor,
};
use ogma_frontend::{ParseRequestOptions, SourceFile, parse};
use oxc_allocator::Allocator;
use std::cell::Cell;
use std::rc::Rc;

fn compile_module(source_text: &str) -> Vec<Vec<u8>> {
    let allocator = Allocator::default();
    let source = SourceFile::new(
        "native-dispatch-integration",
        "memory:///native-dispatch-integration.js",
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
        .expect("function metadata")
        .into_iter()
        .find(|function| function.name == name)
        .unwrap_or_else(|| panic!("missing function {name}"))
        .id
}

fn read_number_global(context: &mut ogma_embedding::Context<'_>, name: &str) -> f64 {
    let global = context.global_this().expect("globalThis");
    context
        .get_property(global, name)
        .expect("read global property")
        .as_number()
        .unwrap_or_else(|| panic!("global {name} is not a Number"))
}

#[test]
fn native_f64_dispatch_is_transparent_and_guard_misses_keep_portable_ogmb() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .load_module(compile_module(
            r#"
function nativeBranch() { return 11; }
globalThis.nativeDirect = nativeBranch();
globalThis.nativeWrongArity = nativeBranch(5);
const receiver = { nativeBranch: nativeBranch };
globalThis.nativeMethod = receiver.nativeBranch();
"#,
        ))
        .expect("verified OGMB module");

    let native_id = function_id(&context, "nativeBranch");
    let program_id = function_id(&context, "<program>");
    let invocations = Rc::new(Cell::new(0_u32));
    let callback_invocations = Rc::clone(&invocations);
    context
        .register_native_f64_function(
            NativeF64FunctionDescriptor::new(native_id, "nativeBranch", 0, 2),
            move |arguments| {
                assert!(arguments.is_empty());
                callback_invocations.set(callback_invocations.get() + 1);
                42.0
            },
        )
        .expect("register native F64 entry");

    let report = context
        .execute(&program_id, &[], ExecutionRequest::default())
        .expect("Program executes direct, arity-mismatch and method calls");
    assert!(matches!(report.completion, ExecutionCompletion::Return(_)));
    assert_eq!(read_number_global(&mut context, "nativeDirect"), 42.0);
    assert_eq!(read_number_global(&mut context, "nativeWrongArity"), 11.0);
    assert_eq!(read_number_global(&mut context, "nativeMethod"), 11.0);
    assert_eq!(
        invocations.get(),
        1,
        "only the receiver-free, exact-arity call may enter native code"
    );
    assert_eq!(
        context.root_snapshot().native_frames,
        0,
        "native GC frame must be removed after dispatch and every guard miss"
    );
    assert!(
        context.native_frame_snapshots().is_empty(),
        "no native shadow-root snapshot may survive a completed call"
    );
}

#[test]
fn native_dispatch_falls_back_when_runtime_poll_window_is_stricter_than_object_bound() {
    let engine = Engine::new(EngineConfig {
        interrupt_poll_interval: 1,
        ..EngineConfig::default()
    })
    .expect("Engine with a one-unit poll window");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .load_module(compile_module(
            "function nativeBranch() { return 11; } globalThis.result = nativeBranch();",
        ))
        .expect("verified OGMB module");

    let native_id = function_id(&context, "nativeBranch");
    let program_id = function_id(&context, "<program>");
    let invocations = Rc::new(Cell::new(0_u32));
    let callback_invocations = Rc::clone(&invocations);
    context
        .register_native_f64_function(
            NativeF64FunctionDescriptor::new(native_id, "nativeBranch", 0, 2),
            move |_arguments| {
                callback_invocations.set(callback_invocations.get() + 1);
                42.0
            },
        )
        .expect("register native entry with a valid object-level bound");

    let report = context
        .execute(&program_id, &[], ExecutionRequest::default())
        .expect("native entry above Runtime poll window falls back");
    assert!(matches!(report.completion, ExecutionCompletion::Return(_)));
    assert_eq!(read_number_global(&mut context, "result"), 11.0);
    assert_eq!(
        invocations.get(),
        0,
        "native code must not be entered when its proven work bound exceeds Runtime poll interval"
    );
    assert_eq!(context.root_snapshot().native_frames, 0);
}
