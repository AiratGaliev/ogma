//! End-to-end VM tests for the optional native F64 call path.
//!
//! These tests use a Rust callback in place of a linked object symbol. The
//! host-side shared-library integration is exercised by ogma-host on Linux.
use ogma_compiler::compile_to_bytecode;
use ogma_embedding::{
    CancellationToken, Engine, EngineConfig, ExecutionCompletion, ExecutionInterruption,
    ExecutionRequest, NATIVE_F64_ENTRY_CANCELLED, NATIVE_F64_ENTRY_POLL_FAILED,
    NATIVE_F64_ENTRY_RETURNED, NativeF64ExecutionContext, NativeF64FunctionDescriptor,
};
#[cfg(any(debug_assertions, feature = "debugger"))]
use ogma_embedding::{
    CodeGeneration, DebuggerEvent, NativeDebugFunction, NativeDebugRange, NativeDebugSafepoint,
    SourceLocation, SourcePosition, StoppedEvent,
};
use ogma_frontend::{
    ParseGoal, ParseMode, ParseRequestOptions, SourceFile, parse, parse_typescript,
};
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

fn compile_typescript_module(source_text: &str) -> Vec<Vec<u8>> {
    let allocator = Allocator::default();
    let source = SourceFile::new(
        "native-typescript-dispatch-integration",
        "memory:///native-typescript-dispatch-integration.ts",
        None,
        source_text,
    )
    .expect("valid TypeScript source");
    let parsed = parse_typescript(
        &allocator,
        &source,
        ParseRequestOptions {
            goal: ParseGoal::Module,
            mode: ParseMode::Sloppy,
        },
        false,
    )
    .expect("TypeScript source parses");
    compile_to_bytecode(&parsed)
        .expect("TypeScript source compiles to verified OGMB")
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
fn free_identifier_native_dispatch_from_class_method_preserves_callable_identity() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .load_module(compile_module(
            r#"
function brickBreakerPaddleRawVelocity(direction) {
    return direction * 8.0;
}
class BrickBreakerGame {
    updatePaddle(direction) {
        return brickBreakerPaddleRawVelocity(direction);
    }
}
function runGame() {
    const game = new BrickBreakerGame();
    return game.updatePaddle(-1.0);
}
globalThis.result = runGame();
"#,
        ))
        .expect("verified Brick Breaker method module");

    let native_id = function_id(&context, "brickBreakerPaddleRawVelocity");
    let program_id = function_id(&context, "<program>");
    let invocations = Rc::new(Cell::new(0_u32));
    let callback_invocations = Rc::clone(&invocations);
    context
        .register_native_f64_function(
            NativeF64FunctionDescriptor::new(native_id, "brickBreakerPaddleRawVelocity", 1, 2),
            move |arguments| {
                callback_invocations.set(callback_invocations.get() + 1);
                // A deliberately different result proves that the VM actually entered
                // the native dispatcher rather than taking the portable OGMB fallback.
                arguments[0] * 80.0
            },
        )
        .expect("register extracted Brick Breaker native leaf");

    let report = context
        .execute(&program_id, &[], ExecutionRequest::default())
        .expect("class method calls the global native F64 leaf");
    assert!(matches!(report.completion, ExecutionCompletion::Return(_)));
    assert_eq!(read_number_global(&mut context, "result"), -80.0);
    assert_eq!(
        invocations.get(),
        1,
        "a free identifier call inside a class method must use the registered native entry"
    );
    assert_eq!(context.root_snapshot().native_frames, 0);
    assert!(context.native_frame_snapshots().is_empty());
}

#[test]
fn typescript_free_identifier_native_dispatch_from_class_method_preserves_callable_identity() {
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .load_module(compile_typescript_module(
            r#"
function brickBreakerPaddleRawVelocity(direction: number): number {
    return direction * 8.0;
}
class BrickBreakerGame {
    private paddleId = 42;
    private updatePaddle(runtime: any): number {
        const gamepad = runtime.input.gamepad;
        const left = runtime.input.isDown("A")
            || runtime.input.isDown("ArrowLeft")
            || gamepad.isDown("DPadLeft");
        const right = runtime.input.isDown("D")
            || runtime.input.isDown("ArrowRight")
            || gamepad.isDown("DPadRight");
        const digitalDirection = Number(right) - Number(left);
        const direction = Math.max(-1, Math.min(1, digitalDirection + gamepad.leftStickX()));
        const x = runtime.entities.getPositionX(this.paddleId) ?? 0;
        let velocity = brickBreakerPaddleRawVelocity(direction);
        if ((x <= -3.95 && velocity < 0) || (x >= 3.95 && velocity > 0)) {
            velocity = 0;
        }
        runtime.physics.setLinearVelocity(this.paddleId, velocity, 0);
        return velocity;
    }
    public update(runtime: any): number {
        return this.updatePaddle(runtime);
    }
}
function runGame(): number {
    const runtime = {
        input: {
            isDown: function(key: string): boolean { return key === "A"; },
            gamepad: {
                isDown: function(_key: string): boolean { return false; },
                leftStickX: function(): number { return 0; },
            },
        },
        entities: {
            getPositionX: function(_entityId: number): number { return 0; },
        },
        physics: {
            setLinearVelocity: function(_id: number, velocity: number, _y: number): number {
                return velocity;
            },
        },
    };
    const game = new BrickBreakerGame();
    return game.update(runtime);
}
globalThis.result = runGame();
"#,
        ))
        .expect("verified production-TypeScript module");

    let native_id = function_id(&context, "brickBreakerPaddleRawVelocity");
    let program_id = function_id(&context, "<program>");
    let invocations = Rc::new(Cell::new(0_u32));
    let callback_invocations = Rc::clone(&invocations);
    context
        .register_native_f64_function(
            NativeF64FunctionDescriptor::new(native_id, "brickBreakerPaddleRawVelocity", 1, 2),
            move |arguments| {
                callback_invocations.set(callback_invocations.get() + 1);
                arguments[0] * 80.0
            },
        )
        .expect("register extracted Brick Breaker native leaf");

    let report = context
        .execute(&program_id, &[], ExecutionRequest::default())
        .expect("TypeScript class method calls the global native F64 leaf");
    assert!(matches!(report.completion, ExecutionCompletion::Return(_)));
    assert_eq!(read_number_global(&mut context, "result"), -80.0);
    assert_eq!(invocations.get(), 1);
    assert_eq!(context.root_snapshot().native_frames, 0);
    assert!(context.native_frame_snapshots().is_empty());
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

#[test]
fn polling_native_f64_dispatch_charges_each_block_and_requires_a_final_poll() {
    let engine = Engine::new(EngineConfig {
        instruction_budget: 100,
        interrupt_poll_interval: 2,
        ..EngineConfig::default()
    })
    .expect("Engine with a two-unit native poll window");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .load_module(compile_module(
            "function nativeAdd(left, right) { return left + right; } globalThis.result = nativeAdd(20, 22);",
        ))
        .expect("verified OGMB module");

    let native_id = function_id(&context, "nativeAdd");
    let program_id = function_id(&context, "<program>");
    let calls = Rc::new(Cell::new(0_u32));
    let callback_calls = Rc::clone(&calls);
    context
        .register_native_f64_polling_function(
            NativeF64FunctionDescriptor::new(native_id, "nativeAdd", 2, 2),
            move |native, arguments| {
                callback_calls.set(callback_calls.get() + 1);
                let user_data = unsafe { native.as_opaque_ptr() };
                let poll = NativeF64ExecutionContext::poll_callback();
                assert_eq!(unsafe { poll(user_data, 0, 1) }, NATIVE_F64_ENTRY_RETURNED);
                assert_eq!(unsafe { poll(user_data, 2, 1) }, NATIVE_F64_ENTRY_RETURNED);
                assert_eq!(unsafe { poll(user_data, 1, 0) }, NATIVE_F64_ENTRY_RETURNED);
                native.finish_entry(NATIVE_F64_ENTRY_RETURNED, arguments[0] + arguments[1])
            },
        )
        .expect("register polling-aware native F64 entry");

    let report = context
        .execute(&program_id, &[], ExecutionRequest::default())
        .expect("polling-aware native entry completes");
    assert!(matches!(report.completion, ExecutionCompletion::Return(_)));
    assert_eq!(read_number_global(&mut context, "result"), 42.0);
    assert_eq!(calls.get(), 1);
    assert_eq!(context.root_snapshot().native_frames, 0);
    assert!(context.native_frame_snapshots().is_empty());
}

#[test]
fn debug_polling_native_f64_dispatch_publishes_verified_safepoint_ids() {
    let engine = Engine::new(EngineConfig {
        instruction_budget: 100,
        interrupt_poll_interval: 4,
        ..EngineConfig::default()
    })
    .expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .load_module(compile_module(
            "function nativeAdd(left, right) { return left + right; } globalThis.result = nativeAdd(20, 22);",
        ))
        .expect("verified OGMB module");

    let native_id = function_id(&context, "nativeAdd");
    let program_id = function_id(&context, "<program>");
    let seen = Rc::new(Cell::new(0_u32));
    let observed = Rc::clone(&seen);
    context
        .register_native_f64_debug_polling_function(
            NativeF64FunctionDescriptor::new(native_id, "nativeAdd", 2, 4)
                .with_safepoint_ids(0, vec![0, 3, 7]),
            move |native, arguments| {
                observed.set(observed.get() + 1);
                let user_data = unsafe { native.as_opaque_ptr() };
                let poll = NativeF64ExecutionContext::debug_poll_callback();
                assert_eq!(
                    unsafe { poll(user_data, 0, 0, 1) },
                    NATIVE_F64_ENTRY_RETURNED
                );
                assert_eq!(
                    unsafe { poll(user_data, 3, 2, 1) },
                    NATIVE_F64_ENTRY_RETURNED
                );
                assert_eq!(
                    unsafe { poll(user_data, 7, 1, 0) },
                    NATIVE_F64_ENTRY_RETURNED
                );
                native.finish_entry(NATIVE_F64_ENTRY_RETURNED, arguments[0] + arguments[1])
            },
        )
        .expect("register native F64 v2 debug poll entry");

    let report = context
        .execute(&program_id, &[], ExecutionRequest::default())
        .expect("v2 debug-polling native entry completes");
    assert!(matches!(report.completion, ExecutionCompletion::Return(_)));
    assert_eq!(read_number_global(&mut context, "result"), 42.0);
    assert_eq!(seen.get(), 1);
    assert_eq!(context.root_snapshot().native_frames, 0);
    assert!(context.native_frame_snapshots().is_empty());
}

#[cfg(any(debug_assertions, feature = "debugger"))]
#[test]
fn debug_polling_native_f64_dispatch_stops_at_registered_native_source_offset() {
    use std::thread;
    use std::time::Duration;

    let engine = Engine::new(EngineConfig {
        instruction_budget: 100,
        interrupt_poll_interval: 4,
        ..EngineConfig::default()
    })
    .expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .load_module(compile_module(
            r#"
function nativeAdd(left, right) {
    return left + right;
}
globalThis.result = nativeAdd(20, 22);
"#,
        ))
        .expect("verified OGMB module");

    let native_id = function_id(&context, "nativeAdd");
    let program_id = function_id(&context, "<program>");
    let descriptor = NativeF64FunctionDescriptor::new(native_id, "nativeAdd", 2, 4)
        .with_safepoint_ids(0, vec![0, 3, 7]);
    let debug_function_id = descriptor.native_function_identity();
    let native_invocations = Rc::new(Cell::new(0_u32));
    let callback_invocations = Rc::clone(&native_invocations);

    let (mut debugger, handle) = context
        .create_debugger_session()
        .expect("create DebuggerSession for native F64 entry");
    let source_file = debugger
        .source_files()
        .expect("verified OGMB source files")
        .into_iter()
        .find(|source| source.path.ends_with("native-dispatch-integration.js"))
        .expect("native F64 entry source file");

    let code_generation = CodeGeneration {
        id: "native_f64_v2_codegen".to_owned(),
        version: "2.0.0".to_owned(),
    };
    let native_debug_function = NativeDebugFunction {
        function_id: debug_function_id,
        function_name: "nativeAdd".to_owned(),
        code_generation: code_generation.clone(),
        backend: "test-native-f64-poll".to_owned(),
        target_triple: "test-host".to_owned(),
        source_files: vec![source_file.clone()],
        source_ranges: vec![
            NativeDebugRange {
                start_offset: 0,
                end_offset: 8,
                location: SourceLocation {
                    origin: "user".to_owned(),
                    source_id: Some(source_file.source_id.clone()),
                    source_path: Some(source_file.path.clone()),
                    source_language: Some(source_file.language.clone()),
                    source_sha256: source_file.sha256.clone(),
                    start: Some(SourcePosition { line: 2, column: 1 }),
                    end: Some(SourcePosition {
                        line: 2,
                        column: 28,
                    }),
                    reason: None,
                    scope_id: Some("native_f64_entry".to_owned()),
                    binding_ids: Vec::new(),
                    inline_chain: Vec::new(),
                },
            },
            NativeDebugRange {
                start_offset: 8,
                end_offset: 20,
                location: SourceLocation {
                    origin: "user".to_owned(),
                    source_id: Some(source_file.source_id.clone()),
                    source_path: Some(source_file.path.clone()),
                    source_language: Some(source_file.language.clone()),
                    source_sha256: source_file.sha256.clone(),
                    start: Some(SourcePosition { line: 3, column: 1 }),
                    end: Some(SourcePosition {
                        line: 3,
                        column: 24,
                    }),
                    reason: None,
                    scope_id: Some("native_f64_block".to_owned()),
                    binding_ids: Vec::new(),
                    inline_chain: Vec::new(),
                },
            },
            NativeDebugRange {
                start_offset: 20,
                end_offset: 32,
                location: SourceLocation {
                    origin: "user".to_owned(),
                    source_id: Some(source_file.source_id.clone()),
                    source_path: Some(source_file.path.clone()),
                    source_language: Some(source_file.language.clone()),
                    source_sha256: source_file.sha256.clone(),
                    start: Some(SourcePosition { line: 5, column: 1 }),
                    end: Some(SourcePosition {
                        line: 5,
                        column: 42,
                    }),
                    reason: None,
                    scope_id: Some("native_f64_return".to_owned()),
                    binding_ids: Vec::new(),
                    inline_chain: Vec::new(),
                },
            },
        ],
        safepoints: vec![
            NativeDebugSafepoint {
                safepoint_id: 0,
                native_offset: 4,
                expected_live_slots: Vec::new(),
            },
            NativeDebugSafepoint {
                safepoint_id: 3,
                native_offset: 12,
                expected_live_slots: Vec::new(),
            },
            NativeDebugSafepoint {
                safepoint_id: 7,
                native_offset: 28,
                expected_live_slots: Vec::new(),
            },
        ],
        bindings: Vec::new(),
        separate_postmortem_symbols: false,
    };
    let descriptor = descriptor.with_native_debug_function(native_debug_function);
    context
        .register_native_f64_debug_polling_function(descriptor, move |native, arguments| {
            callback_invocations.set(callback_invocations.get() + 1);
            assert!(
                native.debugger_attached(),
                "VM must retain DebuggerSession in HostCallContext"
            );
            let user_data = unsafe { native.as_opaque_ptr() };
            let poll = NativeF64ExecutionContext::debug_poll_callback();
            assert_eq!(
                unsafe { poll(user_data, 0, 0, 1) },
                NATIVE_F64_ENTRY_RETURNED
            );
            assert_eq!(
                unsafe { poll(user_data, 3, 2, 1) },
                NATIVE_F64_ENTRY_RETURNED
            );
            assert_eq!(
                unsafe { poll(user_data, 7, 1, 0) },
                NATIVE_F64_ENTRY_RETURNED
            );
            native.finish_entry(NATIVE_F64_ENTRY_RETURNED, arguments[0] + arguments[1])
        })
        .expect("register native F64 v2 entry with automatic OGM-69 pre-activation metadata");
    let breakpoint = debugger
        .set_breakpoint(
            source_file.source_id.clone(),
            3,
            None,
            source_file.sha256.clone(),
            None,
        )
        .expect("register native source breakpoint across portable/native generations");
    assert!(breakpoint.verified, "{breakpoint:?}");
    assert!(
        breakpoint.code_generation.is_none(),
        "a source breakpoint without an explicit generation remains a wildcard across interpreter/native code"
    );

    let controller = handle.clone();
    let control = thread::spawn(move || {
        let event = controller
            .recv_event_timeout(Duration::from_secs(5))
            .expect("native F64 breakpoint event channel")
            .unwrap_or_else(|| {
                panic!(
                    "safepoint ID 3 did not stop; registered native capabilities: {:?}",
                    controller.native_capabilities()
                )
            });
        assert!(matches!(
            event,
            DebuggerEvent::Stopped(StoppedEvent {
                reason,
                frame_id,
                location: Some(_),
                ..
            }) if reason == "breakpoint" && frame_id.starts_with("native-frame-")
        ));
        let stack = controller
            .get_stack()
            .expect("native F64 pause exposes its mixed stack");
        assert_eq!(stack.len(), 2);
        assert_eq!(stack[0].backend, "test-native-f64-poll");
        assert_eq!(stack[1].backend, "interpreter");
        controller.resume().expect("resume native F64 execution");
    });

    let report = context
        .execute_debugged(&program_id, &[], ExecutionRequest::default(), &mut debugger)
        .expect("debugger resumes the native F64 entry");
    assert_eq!(
        native_invocations.get(),
        1,
        "debug execution must select the verified native v2 entry"
    );
    control.join().expect("native F64 debug controller joins");
    assert!(matches!(report.completion, ExecutionCompletion::Return(_)));
    assert_eq!(read_number_global(&mut context, "result"), 42.0);
    assert_eq!(context.root_snapshot().native_frames, 0);
    assert!(context.native_frame_snapshots().is_empty());
}

#[cfg(any(debug_assertions, feature = "debugger"))]
#[test]
fn debug_polling_native_f64_without_ogm69_metadata_falls_back_to_portable_execution() {
    let engine = Engine::new(EngineConfig {
        instruction_budget: 100,
        interrupt_poll_interval: 4,
        ..EngineConfig::default()
    })
    .expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .load_module(compile_module(
            "function nativeAdd(left, right) { return left + right; } globalThis.result = nativeAdd(20, 22);",
        ))
        .expect("verified OGMB module");

    let native_id = function_id(&context, "nativeAdd");
    let program_id = function_id(&context, "<program>");
    let native_invocations = Rc::new(Cell::new(0_u32));
    let callback_invocations = Rc::clone(&native_invocations);
    context
        .register_native_f64_debug_polling_function(
            NativeF64FunctionDescriptor::new(native_id, "nativeAdd", 2, 4)
                .with_safepoint_ids(0, vec![0, 3, 7]),
            move |native, arguments| {
                callback_invocations.set(callback_invocations.get() + 1);
                let user_data = unsafe { native.as_opaque_ptr() };
                let poll = NativeF64ExecutionContext::debug_poll_callback();
                assert_eq!(
                    unsafe { poll(user_data, 0, 0, 1) },
                    NATIVE_F64_ENTRY_RETURNED
                );
                assert_eq!(
                    unsafe { poll(user_data, 3, 2, 1) },
                    NATIVE_F64_ENTRY_RETURNED
                );
                assert_eq!(
                    unsafe { poll(user_data, 7, 1, 0) },
                    NATIVE_F64_ENTRY_RETURNED
                );
                native.finish_entry(NATIVE_F64_ENTRY_RETURNED, arguments[0] + arguments[1])
            },
        )
        .expect("register v2 entry without native source metadata");

    let (mut debugger, handle) = context
        .create_debugger_session()
        .expect("create DebuggerSession");
    let report = context
        .execute_debugged(&program_id, &[], ExecutionRequest::default(), &mut debugger)
        .expect("unmapped native debug metadata keeps the call portable");
    assert!(matches!(report.completion, ExecutionCompletion::Return(_)));
    assert_eq!(
        native_invocations.get(),
        0,
        "native entry must not execute without OGM-69 maps"
    );
    assert_eq!(read_number_global(&mut context, "result"), 42.0);
    assert!(handle.native_capabilities().is_empty());
    assert_eq!(context.root_snapshot().native_frames, 0);
    assert!(context.native_frame_snapshots().is_empty());
}

#[test]
fn debug_polling_native_f64_dispatch_rejects_unmapped_safepoint_and_unwinds_frame() {
    let engine = Engine::new(EngineConfig {
        instruction_budget: 100,
        interrupt_poll_interval: 4,
        ..EngineConfig::default()
    })
    .expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .load_module(compile_module(
            "function nativeBroken() { return 11; } globalThis.result = nativeBroken();",
        ))
        .expect("verified OGMB module");

    let native_id = function_id(&context, "nativeBroken");
    let program_id = function_id(&context, "<program>");
    context
        .register_native_f64_debug_polling_function(
            NativeF64FunctionDescriptor::new(native_id, "nativeBroken", 0, 4)
                .with_safepoint_ids(0, vec![0, 3]),
            move |native, _arguments| {
                let user_data = unsafe { native.as_opaque_ptr() };
                let poll = NativeF64ExecutionContext::debug_poll_callback();
                assert_eq!(
                    unsafe { poll(user_data, 0, 0, 1) },
                    NATIVE_F64_ENTRY_RETURNED
                );
                assert_eq!(
                    unsafe { poll(user_data, 7, 1, 1) },
                    NATIVE_F64_ENTRY_POLL_FAILED,
                    "the generated entry cannot publish a map absent from its descriptor"
                );
                native.finish_entry(NATIVE_F64_ENTRY_POLL_FAILED, 0.0)
            },
        )
        .expect("register native F64 v2 debug poll entry");

    assert!(
        context
            .execute(&program_id, &[], ExecutionRequest::default())
            .is_err(),
        "a native object with an unmapped safepoint must fail closed"
    );
    assert_eq!(context.root_snapshot().native_frames, 0);
    assert!(context.native_frame_snapshots().is_empty());
}

#[test]
fn polling_native_f64_dispatch_rejects_success_without_a_final_poll_and_unwinds_frame() {
    let engine = Engine::new(EngineConfig {
        instruction_budget: 100,
        interrupt_poll_interval: 2,
        ..EngineConfig::default()
    })
    .expect("Engine with a two-unit native poll window");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .load_module(compile_module(
            "function nativeBroken() { return 11; } globalThis.result = nativeBroken();",
        ))
        .expect("verified OGMB module");

    let native_id = function_id(&context, "nativeBroken");
    let program_id = function_id(&context, "<program>");
    context
        .register_native_f64_polling_function(
            NativeF64FunctionDescriptor::new(native_id, "nativeBroken", 0, 2),
            move |native, _arguments| {
                let user_data = unsafe { native.as_opaque_ptr() };
                let poll = NativeF64ExecutionContext::poll_callback();
                assert_eq!(unsafe { poll(user_data, 0, 1) }, NATIVE_F64_ENTRY_RETURNED);
                // A generated entry that skips its final will_continue=0 poll must not
                // be allowed to return a successful result to the interpreter.
                native.finish_entry(NATIVE_F64_ENTRY_RETURNED, 42.0)
            },
        )
        .expect("register polling-aware native F64 entry");

    let result = context.execute(&program_id, &[], ExecutionRequest::default());
    assert!(result.is_err(), "missing final poll must fail closed");
    assert_eq!(context.root_snapshot().native_frames, 0);
    assert!(context.native_frame_snapshots().is_empty());
}

#[test]
fn polling_native_f64_dispatch_propagates_cancellation_from_inside_the_native_entry() {
    let cancellation = CancellationToken::new();
    let engine = Engine::new(EngineConfig {
        instruction_budget: 100,
        interrupt_poll_interval: 2,
        ..EngineConfig::default()
    })
    .expect("Engine with a two-unit native poll window");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    context
        .load_module(compile_module(
            "function nativeLoop() { return 11; } globalThis.result = nativeLoop();",
        ))
        .expect("verified OGMB module");

    let native_id = function_id(&context, "nativeLoop");
    let program_id = function_id(&context, "<program>");
    let request_cancellation = cancellation.clone();
    context
        .register_native_f64_polling_function(
            NativeF64FunctionDescriptor::new(native_id, "nativeLoop", 0, 2),
            move |native, _arguments| {
                let user_data = unsafe { native.as_opaque_ptr() };
                let poll = NativeF64ExecutionContext::poll_callback();
                assert_eq!(unsafe { poll(user_data, 0, 1) }, NATIVE_F64_ENTRY_RETURNED);
                request_cancellation.cancel();
                let status = unsafe { poll(user_data, 2, 1) };
                assert_eq!(status, NATIVE_F64_ENTRY_CANCELLED);
                native.finish_entry(status, 0.0)
            },
        )
        .expect("register polling-aware native F64 entry");

    let report = context
        .execute(
            &program_id,
            &[],
            ExecutionRequest {
                cancellation: Some(cancellation),
                ..ExecutionRequest::default()
            },
        )
        .expect("native interruption is a completion, not a host error");
    assert!(matches!(
        report.completion,
        ExecutionCompletion::Interrupted(ExecutionInterruption::Cancelled)
    ));
    assert_eq!(context.root_snapshot().native_frames, 0);
    assert!(context.native_frame_snapshots().is_empty());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linked_polling_codegen_tests {
    use super::*;
    use libloading::Library;
    use ogma_cranelift_candidate::{NativeCompilationDecision, compile_function};
    use ogma_frontend::parse_typescript;
    use std::ffi::c_void;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_LINKED_TEST: AtomicU64 = AtomicU64::new(1);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "ogma-linked-native-poll-{}-{}",
                std::process::id(),
                NEXT_LINKED_TEST.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("create linked native test directory");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    type PollingEntry = unsafe extern "C" fn(
        *mut c_void,
        ogma_embedding::NativeF64DebugPollCallback,
        *mut f64,
        f64,
        f64,
        f64,
    ) -> u32;

    struct PollForwarder {
        inner: *mut c_void,
        poll_count: Rc<Cell<u32>>,
        cancel_after: Option<u32>,
        cancellation: Option<CancellationToken>,
    }

    unsafe extern "C" fn forward_runtime_poll(
        user_data: *mut c_void,
        safepoint_id: u32,
        completed_work_units: u64,
        will_continue: u32,
    ) -> u32 {
        if user_data.is_null() {
            return ogma_embedding::NATIVE_F64_ENTRY_POLL_FAILED;
        }
        // SAFETY: generated code receives this stack-scoped PollForwarder and
        // invokes the callback synchronously before the host callback returns.
        let forwarder = unsafe { &mut *user_data.cast::<PollForwarder>() };
        let status = unsafe {
            NativeF64ExecutionContext::debug_poll_callback()(
                forwarder.inner,
                safepoint_id,
                completed_work_units,
                will_continue,
            )
        };
        if status == NATIVE_F64_ENTRY_RETURNED {
            let next = forwarder.poll_count.get().saturating_add(1);
            forwarder.poll_count.set(next);
            if forwarder.cancel_after == Some(next)
                && let Some(cancellation) = &forwarder.cancellation
            {
                cancellation.cancel();
            }
        }
        status
    }

    struct CompiledLoop {
        // Keep the shared object mapped for as long as the entry function pointer exists.
        _library: Library,
        _directory: TestDirectory,
        entry: PollingEntry,
        work_units: u32,
        entry_safepoint_id: u32,
        safepoint_ids: Vec<u32>,
        portable_artifacts: Vec<Vec<u8>>,
        function_id: String,
        program_id: String,
    }

    fn compile_and_link_typescript_loop(limit: f64) -> CompiledLoop {
        let loop_source =
            include_str!("../../../benchmarks/backend-codegen/sources/ogm62-independent-loop.ts")
                .replace("index < 5", &format!("index < {limit}"));
        let source_text = format!(
            "{loop_source}\nglobalThis.result = sumFiveMapped(0.5, 1.0, 0.0);\nglobalThis.fallbackResult = sumFiveMapped(\"0.5\", 1.0, 0.0);\n"
        );
        let allocator = Allocator::default();
        let source = SourceFile::new(
            "linked-native-loop",
            "memory:///linked-native-loop.ts",
            None,
            source_text.as_str(),
        )
        .expect("valid linked loop source");
        let parsed = parse_typescript(&allocator, &source, ParseRequestOptions::default(), false)
            .expect("linked TypeScript loop source parses");
        let core_ir = ogma_compiler::compile(&parsed)
            .expect("production frontend produces caller and function Core IR");
        let function_index = core_ir
            .functions
            .iter()
            .position(|function| function.function.name == "sumFiveMapped")
            .expect("production Core IR contains sumFiveMapped");
        let function_id = core_ir.functions[function_index].function.id.clone();
        let program_id = core_ir
            .functions
            .iter()
            .find(|function| function.function.name == "<program>")
            .expect("production Core IR contains Program entry")
            .function
            .id
            .clone();
        let loop_document = core_ir.functions[function_index].clone();
        let portable = ogma_compiler::bytecode::compile_functions(&core_ir.functions)
            .expect("compile the production TypeScript caller and helper as portable OGMB");
        let portable_artifacts = portable
            .into_iter()
            .map(|function| function.artifact.bytes)
            .collect::<Vec<_>>();

        let directory = TestDirectory::new();
        let native_directory = directory.path().join("native");
        let NativeCompilationDecision::Native(object) =
            compile_function(&loop_document, &native_directory)
                .expect("compile polling-aware Core IR loop with Cranelift")
        else {
            panic!("bounded loop must be native eligible after per-block poll emission");
        };
        assert!(object.signature.starts_with("ogma.native-f64-debug-poll:"));
        let object_path = native_directory.join(format!("{}.o", object.object_id));
        let library_path = directory.path().join("libogma-native-loop.so");
        let link = Command::new("cc")
            .args(["-shared", "-Wl,--no-undefined", "-o"])
            .arg(&library_path)
            .arg(&object_path)
            .output()
            .expect("invoke native linker");
        assert!(
            link.status.success(),
            "generated Cranelift loop object must link: {}",
            String::from_utf8_lossy(&link.stderr)
        );
        // SAFETY: the just-linked object exports the exact versioned symbol/signature
        // that NativeObject records; the Library remains alive through VM execution.
        let library =
            unsafe { Library::new(&library_path) }.expect("load linked Cranelift loop library");
        // SAFETY: symbol name and function type come from the same NativeObject.
        let entry = unsafe {
            *library
                .get::<PollingEntry>(object.symbol.as_bytes())
                .expect("load polling-aware native function symbol")
        };

        CompiledLoop {
            _library: library,
            _directory: directory,
            entry,
            work_units: object.work_units,
            entry_safepoint_id: object.entry_safepoint_id,
            safepoint_ids: object.safepoint_ids,
            portable_artifacts,
            function_id,
            program_id,
        }
    }

    #[test]
    fn linked_typescript_loop_polls_and_matches_portable_number_guard_fallback() {
        let compiled = compile_and_link_typescript_loop(3.0);
        let engine = Engine::new(EngineConfig {
            instruction_budget: 1_000,
            interrupt_poll_interval: 64,
            ..EngineConfig::default()
        })
        .expect("Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compiled.portable_artifacts.clone())
            .expect("load production TypeScript caller and portable fallback OGMB");

        let polls = Rc::new(Cell::new(0_u32));
        let callback_polls = Rc::clone(&polls);
        let native_invocations = Rc::new(Cell::new(0_u32));
        let callback_invocations = Rc::clone(&native_invocations);
        let entry = compiled.entry;
        context
            .register_native_f64_debug_polling_function(
                NativeF64FunctionDescriptor::new(
                    compiled.function_id.clone(),
                    "sumFiveMapped",
                    3,
                    u64::from(compiled.work_units),
                )
                .with_safepoint_ids(compiled.entry_safepoint_id, compiled.safepoint_ids.clone()),
                move |native, arguments| {
                    callback_invocations.set(callback_invocations.get() + 1);
                    let mut result = 0.0_f64;
                    let mut forwarder = PollForwarder {
                        inner: unsafe { native.as_opaque_ptr() },
                        poll_count: Rc::clone(&callback_polls),
                        cancel_after: None,
                        cancellation: None,
                    };
                    let status = unsafe {
                        entry(
                            (&mut forwarder as *mut PollForwarder).cast(),
                            forward_runtime_poll,
                            &mut result,
                            arguments[0],
                            arguments[1],
                            arguments[2],
                        )
                    };
                    native.finish_entry(status, result)
                },
            )
            .expect("register linked polling-aware loop symbol");

        let report = context
            .execute(&compiled.program_id, &[], ExecutionRequest::default())
            .expect("linked native loop returns normally");
        assert!(matches!(report.completion, ExecutionCompletion::Return(_)));
        assert_eq!(read_number_global(&mut context, "result"), 1.5);
        assert_eq!(read_number_global(&mut context, "fallbackResult"), 1.5);
        assert!(
            polls.get() >= 8,
            "entry, loop blocks/back-edges and final return must poll"
        );
        assert_eq!(
            native_invocations.get(),
            1,
            "String input must miss the Number guard and execute portable OGMB"
        );
        assert_eq!(context.root_snapshot().native_frames, 0);
        assert!(context.native_frame_snapshots().is_empty());
    }

    #[test]
    fn linked_typescript_loop_surfaces_fuel_exhaustion_from_a_back_edge() {
        let compiled = compile_and_link_typescript_loop(1_000_000.0);
        let engine = Engine::new(EngineConfig {
            instruction_budget: 40,
            interrupt_poll_interval: 64,
            ..EngineConfig::default()
        })
        .expect("Engine with a bounded instruction budget");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compiled.portable_artifacts.clone())
            .expect("load portable caller");

        let polls = Rc::new(Cell::new(0_u32));
        let callback_polls = Rc::clone(&polls);
        let entry = compiled.entry;
        context
            .register_native_f64_debug_polling_function(
                NativeF64FunctionDescriptor::new(
                    compiled.function_id.clone(),
                    "sumFiveMapped",
                    3,
                    u64::from(compiled.work_units),
                )
                .with_safepoint_ids(compiled.entry_safepoint_id, compiled.safepoint_ids.clone()),
                move |native, arguments| {
                    let mut result = 0.0_f64;
                    let mut forwarder = PollForwarder {
                        inner: unsafe { native.as_opaque_ptr() },
                        poll_count: Rc::clone(&callback_polls),
                        cancel_after: None,
                        cancellation: None,
                    };
                    let status = unsafe {
                        entry(
                            (&mut forwarder as *mut PollForwarder).cast(),
                            forward_runtime_poll,
                            &mut result,
                            arguments[0],
                            arguments[1],
                            arguments[2],
                        )
                    };
                    native.finish_entry(status, result)
                },
            )
            .expect("register linked polling-aware loop symbol");

        let report = context
            .execute(&compiled.program_id, &[], ExecutionRequest::default())
            .expect("native fuel interruption is a Runtime completion");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::FuelExhausted)
        ));
        assert!(
            polls.get() >= 2,
            "entry and a repeated native loop poll must run before fuel exhaustion"
        );
        assert_eq!(context.root_snapshot().native_frames, 0);
        assert!(context.native_frame_snapshots().is_empty());
    }

    #[test]
    fn linked_typescript_loop_propagates_cancellation_after_a_deterministic_back_edge() {
        let compiled = compile_and_link_typescript_loop(1_000_000.0);
        let cancellation = CancellationToken::new();
        let engine = Engine::new(EngineConfig {
            instruction_budget: 1_000,
            interrupt_poll_interval: 64,
            ..EngineConfig::default()
        })
        .expect("Engine");
        let mut runtime = engine.create_runtime().expect("Runtime");
        let mut context = runtime.create_context().expect("Context");
        context
            .load_module(compiled.portable_artifacts.clone())
            .expect("load portable caller");

        let polls = Rc::new(Cell::new(0_u32));
        let callback_polls = Rc::clone(&polls);
        let callback_cancellation = cancellation.clone();
        let entry = compiled.entry;
        context
            .register_native_f64_debug_polling_function(
                NativeF64FunctionDescriptor::new(
                    compiled.function_id.clone(),
                    "sumFiveMapped",
                    3,
                    u64::from(compiled.work_units),
                )
                .with_safepoint_ids(compiled.entry_safepoint_id, compiled.safepoint_ids.clone()),
                move |native, arguments| {
                    let mut result = 0.0_f64;
                    let mut forwarder = PollForwarder {
                        inner: unsafe { native.as_opaque_ptr() },
                        poll_count: Rc::clone(&callback_polls),
                        cancel_after: Some(4),
                        cancellation: Some(callback_cancellation.clone()),
                    };
                    let status = unsafe {
                        entry(
                            (&mut forwarder as *mut PollForwarder).cast(),
                            forward_runtime_poll,
                            &mut result,
                            arguments[0],
                            arguments[1],
                            arguments[2],
                        )
                    };
                    native.finish_entry(status, result)
                },
            )
            .expect("register linked polling-aware loop symbol");

        let report = context
            .execute(
                &compiled.program_id,
                &[],
                ExecutionRequest {
                    cancellation: Some(cancellation),
                    ..ExecutionRequest::default()
                },
            )
            .expect("native cancellation is a Runtime completion");
        assert!(matches!(
            report.completion,
            ExecutionCompletion::Interrupted(ExecutionInterruption::Cancelled)
        ));
        assert_eq!(
            polls.get(),
            4,
            "cancellation is requested after the fourth successful poll"
        );
        assert_eq!(context.root_snapshot().native_frames, 0);
        assert!(context.native_frame_snapshots().is_empty());
    }
}
