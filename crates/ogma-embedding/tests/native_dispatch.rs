//! End-to-end VM tests for the optional native F64 call path.
//!
//! These tests use a Rust callback in place of a linked object symbol. The
//! host-side shared-library integration is exercised by ogma-host on Linux.
use ogma_compiler::compile_to_bytecode;
use ogma_embedding::{
    CancellationToken, Engine, EngineConfig, ExecutionCompletion, ExecutionInterruption,
    ExecutionRequest, NATIVE_F64_ENTRY_CANCELLED, NATIVE_F64_ENTRY_RETURNED,
    NativeF64ExecutionContext, NativeF64FunctionDescriptor,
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
    use ogma_core_ir::FunctionDocument;
    use ogma_cranelift_candidate::{NativeCompilationDecision, NativeObject, compile_function};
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
        ogma_embedding::NativeF64PollCallback,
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
            NativeF64ExecutionContext::poll_callback()(
                forwarder.inner,
                completed_work_units,
                will_continue,
            )
        };
        if status == NATIVE_F64_ENTRY_RETURNED {
            let next = forwarder.poll_count.get().saturating_add(1);
            forwarder.poll_count.set(next);
            if forwarder.cancel_after == Some(next) {
                if let Some(cancellation) = &forwarder.cancellation {
                    cancellation.cancel();
                }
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
        portable_artifacts: Vec<Vec<u8>>,
        function_id: String,
        program_id: String,
    }

    fn compile_and_link_loop(limit: f64) -> CompiledLoop {
        let source_text = format!(
            "function loop_carried_number(start, limit, step) {{ return 999.0; }}\nglobalThis.result = loop_carried_number(0.0, {limit}, 1.0);\n"
        );
        let allocator = Allocator::default();
        let source = SourceFile::new(
            "linked-native-loop",
            "memory:///linked-native-loop.js",
            None,
            source_text.as_str(),
        )
        .expect("valid linked loop source");
        let parsed = parse(&allocator, &source, ParseRequestOptions::default())
            .expect("linked loop source parses");
        let mut core_ir = ogma_compiler::compile(&parsed)
            .expect("production frontend produces caller and function Core IR");
        let function_index = core_ir
            .functions
            .iter()
            .position(|function| function.function.name == "loop_carried_number")
            .expect("production Core IR contains loop_carried_number");
        let function_id = core_ir.functions[function_index].function.id.clone();
        let function_environment = core_ir.functions[function_index]
            .function
            .environment
            .id
            .clone();
        let program_id = core_ir
            .functions
            .iter()
            .find(|function| function.function.name == "<program>")
            .expect("production Core IR contains Program entry")
            .function
            .id
            .clone();

        // Replace only the helper's canonical Core IR body with the already-verified
        // loop-carried SSA fixture. The caller and stable function identity still come
        // from the production JS/TS frontend/compiler pipeline.
        let mut loop_document: FunctionDocument = serde_json::from_str(include_str!(
            "../../../tests/core-ir/fixtures/positive-loop-carried-values.json"
        ))
        .expect("decode canonical loop-carried Core IR fixture");
        loop_document.function.id.clone_from(&function_id);
        loop_document.function.name = "loop_carried_number".to_owned();
        loop_document.function.environment.id = function_environment;
        core_ir.functions[function_index] = loop_document.clone();
        let portable = ogma_compiler::bytecode::compile_functions(&core_ir.functions)
            .expect("emit caller and replaced loop body as portable OGMB");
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
        assert!(object.signature.starts_with("ogma.native-f64-poll:"));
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
            portable_artifacts,
            function_id,
            program_id,
        }
    }

    #[test]
    fn linked_core_ir_loop_polls_the_runtime_and_returns_through_the_hybrid_dispatch_abi() {
        let compiled = compile_and_link_loop(3.0);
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
            .expect("load production caller OGMB and canonical portable fallback");

        let polls = Rc::new(Cell::new(0_u32));
        let callback_polls = Rc::clone(&polls);
        let entry = compiled.entry;
        context
            .register_native_f64_polling_function(
                NativeF64FunctionDescriptor::new(
                    compiled.function_id.clone(),
                    "loop_carried_number",
                    3,
                    u64::from(compiled.work_units),
                ),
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
            .expect("linked native loop returns normally");
        assert!(matches!(report.completion, ExecutionCompletion::Return(_)));
        assert_eq!(read_number_global(&mut context, "result"), 3.0);
        assert_eq!(
            polls.get(),
            10,
            "entry, all CFG blocks/back-edges, and final return must poll"
        );
        assert_eq!(context.root_snapshot().native_frames, 0);
        assert!(context.native_frame_snapshots().is_empty());
    }

    #[test]
    fn linked_core_ir_loop_surfaces_fuel_exhaustion_from_a_back_edge() {
        let compiled = compile_and_link_loop(1_000_000.0);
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
            .register_native_f64_polling_function(
                NativeF64FunctionDescriptor::new(
                    compiled.function_id.clone(),
                    "loop_carried_number",
                    3,
                    u64::from(compiled.work_units),
                ),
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
            polls.get() >= 4,
            "native loop must execute repeated polled blocks"
        );
        assert_eq!(context.root_snapshot().native_frames, 0);
        assert!(context.native_frame_snapshots().is_empty());
    }

    #[test]
    fn linked_core_ir_loop_propagates_cancellation_after_a_deterministic_back_edge() {
        let compiled = compile_and_link_loop(1_000_000.0);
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
            .register_native_f64_polling_function(
                NativeF64FunctionDescriptor::new(
                    compiled.function_id.clone(),
                    "loop_carried_number",
                    3,
                    u64::from(compiled.work_units),
                ),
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
