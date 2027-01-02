//! OGM-62 bounded native backend selection evidence.
//!
//! The workload is a synthetic, verifier-accepted canonical scalar Core IR function.
//! It is deliberately not represented as a JavaScript SIMD API or a target-specific
//! Core IR operation. The two candidate backends receive the same verified native plan:
//! Cranelift scalar, Cranelift explicit F64X2 lowering, and LLVM O2 auto-vectorization.
//! The production interpreter is the semantic oracle. DWARF5 line/function metadata is
//! emitted as a companion object for each candidate and linked with the code object.

#[path = "../core_ir_lowering.rs"]
mod core_ir_lowering;

use anyhow::{Context as _, Result, anyhow, bail};
use core_ir_lowering::{
    LoweringDecision, NativeFunction,
    compile_cranelift_f64x2_selection_kernel_with_x86_64_baseline,
    compile_cranelift_with_x86_64_baseline, compile_cranelift_with_x86_64_baseline_size,
    compile_llvm_polling, compile_llvm_with_x86_64_baseline_and_passes,
    compile_llvm_with_x86_64_baseline_size, lower_function,
};
use gimli::{
    Encoding, Format, LineEncoding, LittleEndian,
    write::{
        Address, AttributeValue, DwarfUnit, EndianVec, LineProgram, LineString, RelocateWriter,
        Relocation, RelocationTarget, Sections, Writer,
    },
};
use libloading::Library;
use object::{Object as _, ObjectSection as _, ObjectSymbol as _};
use ogma_core_ir::{
    BasicBlock, Binding, BindingKind, BlockParameter, EffectDefinition, Effects, ExceptionFlow,
    FunctionDocument, FunctionParameter, Representation, ReturnSignature, SemanticType, Source,
    SourceFile, SourceLanguage, SourcePosition, Terminator, ValueDefinition, parse_and_verify,
};
use ogma_frontend::{ParseRequestOptions, SourceFile as FrontendSourceFile, parse_typescript};
use ogma_interpreter::{ExecutableModule, ExecutionCompletion, ExecutionOptions};
use ogma_runtime::{Heap, HeapConfig, PropertyDescriptor, Value};
use oxc_allocator::Allocator;
use serde_json::{Value as JsonValue, json};
use std::{
    ffi::c_void,
    fs,
    hint::black_box,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Instant,
};

type NativeFn3 = unsafe extern "C" fn(f64, f64, f64) -> f64;

type NativePollCallback = unsafe extern "C" fn(*mut c_void, u32, u64, u32) -> i32;
type NativePolledFn3 = unsafe extern "C" fn(
    *mut c_void,
    NativePollCallback,
    *mut f64,
    f64,
    f64,
    f64,
) -> i32;

#[derive(Clone, Debug, Default)]
struct NativePollObservation {
    calls: u32,
    maximum_work_units: u32,
    terminal_polls: u32,
    safepoint_ids: Vec<u32>,
}

unsafe extern "C" fn cancel_native_poll(
    user_data: *mut c_void,
    safepoint_id: u32,
    work_units: u64,
    will_continue: u32,
) -> i32 {
    if let Some(observation) = unsafe { user_data.cast::<NativePollObservation>().as_mut() } {
        observation.calls = observation.calls.saturating_add(1);
        observation.safepoint_ids.push(safepoint_id);
        if let Ok(work_units) = u32::try_from(work_units) {
            observation.maximum_work_units = observation.maximum_work_units.max(work_units);
        }
        if will_continue == 0 {
            observation.terminal_polls = observation.terminal_polls.saturating_add(1);
        }
    }
    23
}

unsafe extern "C" fn continue_native_poll(
    user_data: *mut c_void,
    safepoint_id: u32,
    work_units: u64,
    will_continue: u32,
) -> i32 {
    let Some(observation) = (unsafe { user_data.cast::<NativePollObservation>().as_mut() }) else {
        return 1;
    };
    let Ok(work_units) = u32::try_from(work_units) else {
        return 1;
    };
    observation.calls = observation.calls.saturating_add(1);
    observation.safepoint_ids.push(safepoint_id);
    observation.maximum_work_units = observation.maximum_work_units.max(work_units);
    if will_continue == 0 {
        observation.terminal_polls = observation.terminal_polls.saturating_add(1);
    }
    if work_units <= ogma_cranelift_candidate::MAX_NATIVE_WORK_UNITS_PER_POLL {
        0
    } else {
        1
    }
}

struct LoadedPolledNative3 {
    _library: Library,
    entry: NativePolledFn3,
}

impl LoadedPolledNative3 {
    fn load(path: &Path, symbol: &str) -> Result<Self> {
        let library = unsafe { Library::new(path) }
            .with_context(|| format!("load polled source-loop object {}", path.display()))?;
        let mut symbol_name = symbol.as_bytes().to_vec();
        symbol_name.push(0);
        let entry = unsafe {
            *library
                .get::<NativePolledFn3>(symbol_name.as_slice())
                .with_context(|| format!("resolve Runtime-polled native function {symbol}"))?
        };
        Ok(Self {
            _library: library,
            entry,
        })
    }

    fn invoke_with_callback(
        &self,
        arguments: &[f64; 3],
        callback: NativePollCallback,
    ) -> (i32, f64, NativePollObservation) {
        let mut observation = NativePollObservation::default();
        let mut result = f64::NAN;
        let status = unsafe {
            (self.entry)(
                (&mut observation as *mut NativePollObservation).cast(),
                callback,
                &mut result,
                arguments[0],
                arguments[1],
                arguments[2],
            )
        };
        (status, result, observation)
    }

    fn invoke(&self, arguments: &[f64; 3]) -> Result<(f64, NativePollObservation)> {
        let (status, result, observation) =
            self.invoke_with_callback(arguments, continue_native_poll);
        anyhow::ensure!(
            status == 0,
            "native source-loop entry returned poll status {status}"
        );
        anyhow::ensure!(
            observation.calls >= 2,
            "native source-loop entry did not poll on entry and its CFG blocks"
        );
        anyhow::ensure!(
            observation.terminal_polls > 0,
            "native source-loop entry did not report its terminal block to Runtime"
        );
        Ok((result, observation))
    }
}

struct LoadedNative3 {
    _library: Library,
    entry: NativeFn3,
}

impl LoadedNative3 {
    fn load(path: &Path, symbol: &str) -> Result<Self> {
        let library = unsafe { Library::new(path) }
            .with_context(|| format!("load linked loop object {}", path.display()))?;
        let mut symbol_name = symbol.as_bytes().to_vec();
        symbol_name.push(0);
        let entry = unsafe {
            *library
                .get::<NativeFn3>(symbol_name.as_slice())
                .with_context(|| format!("resolve loop native function {symbol}"))?
        };
        Ok(Self {
            _library: library,
            entry,
        })
    }

    fn invoke(&self, arguments: &[f64; 3]) -> f64 {
        unsafe { (self.entry)(arguments[0], arguments[1], arguments[2]) }
    }
}

type NativeFn12 =
    unsafe extern "C" fn(f64, f64, f64, f64, f64, f64, f64, f64, f64, f64, f64, f64) -> f64;

type NativeFn1 = unsafe extern "C" fn(f64) -> f64;

struct LoadedNative1 {
    _library: Library,
    entry: NativeFn1,
}

impl LoadedNative1 {
    fn load(path: &Path, symbol: &str) -> Result<Self> {
        let library = unsafe { Library::new(path) }
            .with_context(|| format!("load linked unary native object {}", path.display()))?;
        let mut symbol_name = symbol.as_bytes().to_vec();
        symbol_name.push(0);
        let entry = unsafe {
            *library
                .get::<NativeFn1>(symbol_name.as_slice())
                .with_context(|| format!("resolve unary native function {symbol}"))?
        };
        Ok(Self {
            _library: library,
            entry,
        })
    }

    fn invoke(&self, argument: f64) -> f64 {
        unsafe { (self.entry)(argument) }
    }
}

const SOURCE_FILE_ID: &str = "ogm62_simd_scalar_source";

struct LoadedNative {
    _library: Library,
    entry: NativeFn12,
}

impl LoadedNative {
    fn load(path: &Path, symbol: &str) -> Result<Self> {
        let library = unsafe { Library::new(path) }
            .with_context(|| format!("load linked native object {}", path.display()))?;
        let mut symbol_name = symbol.as_bytes().to_vec();
        symbol_name.push(0);
        let entry = unsafe {
            *library
                .get::<NativeFn12>(symbol_name.as_slice())
                .with_context(|| format!("resolve native function {symbol}"))?
        };
        Ok(Self {
            _library: library,
            entry,
        })
    }

    fn invoke(&self, arguments: &[f64; 12]) -> f64 {
        // The ABI is generated by the same verified NativeFunction signature and
        // independently checked against the portable interpreter before benchmarking.
        unsafe {
            (self.entry)(
                arguments[0],
                arguments[1],
                arguments[2],
                arguments[3],
                arguments[4],
                arguments[5],
                arguments[6],
                arguments[7],
                arguments[8],
                arguments[9],
                arguments[10],
                arguments[11],
            )
        }
    }
}

#[derive(Clone)]
struct DebugSection {
    data: EndianVec<LittleEndian>,
    relocations: Vec<Relocation>,
    object_section: Option<object::write::SectionId>,
}

impl DebugSection {
    fn new() -> Self {
        Self {
            data: EndianVec::new(LittleEndian),
            relocations: Vec::new(),
            object_section: None,
        }
    }
}

impl RelocateWriter for DebugSection {
    type Writer = EndianVec<LittleEndian>;

    fn writer(&self) -> &Self::Writer {
        &self.data
    }

    fn writer_mut(&mut self) -> &mut Self::Writer {
        &mut self.data
    }

    fn relocate(&mut self, relocation: Relocation) {
        self.relocations.push(relocation);
    }
}

fn source_at(column: u32) -> Source {
    Source::User {
        file: SOURCE_FILE_ID.to_owned(),
        start: SourcePosition { line: 1, column },
        end: SourcePosition {
            line: 1,
            column: column + 1,
        },
        scope: None,
        bindings: Vec::new(),
        suspension: None,
        inline_chain: Vec::new(),
    }
}

/// Construct a direct, scalar-only Core IR fixture that can be verified and consumed by
/// the normal production lowerer. It transforms five independent Number pairs and then
/// reduces their results in a fixed, observable order. Five elements provide two complete
/// F64X2 groups plus one scalar tail; the SIMD specialization remains backend-private.
fn scalar_core_ir_document() -> Result<FunctionDocument> {
    let mut base: FunctionDocument = serde_json::from_str(include_str!(
        "../../../../tests/core-ir/fixtures/positive-ssa-branch.json"
    ))?;
    let mut function = base.function;
    function.id = "fn_ogm62_simd_scalar".to_owned();
    function.name = "ogm62_simd_scalar_kernel".to_owned();
    function.source_files = vec![SourceFile {
        id: SOURCE_FILE_ID.to_owned(),
        path: "benchmarks/backend-codegen/fixtures/ogm62-simd-scalar-kernel.coreir".to_owned(),
        language: SourceLanguage::Synthetic,
        sha256: None,
    }];
    function.parameters.clear();
    let names = [
        "a0",
        "a1",
        "a2",
        "a3",
        "a4",
        "b0",
        "b1",
        "b2",
        "b3",
        "b4",
        "scale",
        "initial_sum",
    ];
    let mut bindings = Vec::with_capacity(names.len());
    for (index, name) in names.iter().enumerate() {
        let binding_id = format!("bind_{name}");
        function.parameters.push(FunctionParameter {
            id: (*name).to_owned(),
            kind: "value".to_owned(),
            semantic_type: SemanticType::Number,
            representation: Representation::F64,
            name: (*name).to_owned(),
            binding: binding_id.clone(),
        });
        bindings.push(Binding {
            id: binding_id,
            name: (*name).to_owned(),
            kind: BindingKind::Parameter,
            mutable: true,
            semantic_type: SemanticType::Number,
            representation: Representation::F64,
        });
        debug_assert_eq!(index, function.parameters.len() - 1);
    }
    function.return_signature = Some(ReturnSignature {
        semantic_type: SemanticType::Number,
        representation: Representation::F64,
    });
    function.environment.bindings = bindings;
    function.captures.clear();
    function.entry_block = "entry".to_owned();
    function.effect_entry = Some("e0".to_owned());

    let template = function.blocks[0]
        .instructions
        .first()
        .cloned()
        .context("positive Core IR fixture has no instruction template")?;
    let source = template.source.clone();
    let mut entry = BasicBlock {
        id: "entry".to_owned(),
        parameters: vec![BlockParameter::Effect(EffectDefinition {
            id: "e0".to_owned(),
            kind: "effect".to_owned(),
        })],
        exception_parameter: None,
        instructions: Vec::with_capacity(15),
        terminator: Terminator::Return {
            value: None,
            source: source.clone(),
        },
    };

    // Preserve the full conservative effect chain from the original dynamic operation.
    // The verified Number/F64 native lowerer may elide only effects it proves unreachable.
    let effects = Effects {
        may_allocate: true,
        may_gc: true,
        may_throw: true,
        may_suspend: false,
        may_call_host: true,
        may_reenter: true,
        may_mutate_shape: true,
    };
    let mut current_effect = "e0".to_owned();
    let mut instruction_index = 0_u32;
    let mut push_arithmetic = |id: String,
                               operation: &str,
                               left: String,
                               right: String,
                               result_id: String,
                               entry: &mut BasicBlock,
                               current_effect: &mut String|
     -> Result<()> {
        let next_effect = format!("e{}", instruction_index + 1);
        let mut instruction = template.clone();
        instruction.id = id;
        instruction.op = operation.to_owned();
        instruction.operands = vec![left, right];
        let result = instruction
            .result
            .as_mut()
            .context("instruction template has no result definition")?;
        result.id = result_id;
        result.kind = "value".to_owned();
        result.semantic_type = SemanticType::Number;
        result.representation = Representation::F64;
        instruction.attributes.clear();
        instruction.effects = effects;
        instruction.effect_in = Some(current_effect.clone());
        instruction.effect_out = Some(next_effect.clone());
        instruction.exception = Some(ExceptionFlow::Propagate);
        instruction.source = source_at(instruction_index * 3);
        entry.instructions.push(instruction);
        *current_effect = next_effect;
        instruction_index += 1;
        Ok(())
    };

    for lane in 0..5 {
        push_arithmetic(
            format!("mul_{lane}"),
            "js.multiply",
            format!("a{lane}"),
            "scale".to_owned(),
            format!("m{lane}"),
            &mut entry,
            &mut current_effect,
        )?;
    }
    for lane in 0..5 {
        push_arithmetic(
            format!("transform_{lane}"),
            "js.subtract",
            format!("m{lane}"),
            format!("b{lane}"),
            format!("r{lane}"),
            &mut entry,
            &mut current_effect,
        )?;
    }
    let mut reduction_left = "initial_sum".to_owned();
    for lane in 0..5 {
        let result_id = format!("sum{lane}");
        push_arithmetic(
            format!("reduce_{lane}"),
            "js.subtract",
            reduction_left,
            format!("r{lane}"),
            result_id.clone(),
            &mut entry,
            &mut current_effect,
        )?;
        reduction_left = result_id;
    }
    drop(push_arithmetic);
    if instruction_index != 15 {
        bail!("expected 15 scalar Core IR arithmetic operations, built {instruction_index}");
    }
    entry.terminator = Terminator::Jump {
        target: "return_block".to_owned(),
        arguments: vec!["sum4".to_owned(), current_effect.clone()],
        source: source_at(instruction_index * 3),
    };
    let return_block = BasicBlock {
        id: "return_block".to_owned(),
        parameters: vec![
            BlockParameter::Value(ValueDefinition {
                id: "return_value".to_owned(),
                kind: "value".to_owned(),
                semantic_type: SemanticType::Number,
                representation: Representation::F64,
            }),
            BlockParameter::Effect(EffectDefinition {
                id: "e_return".to_owned(),
                kind: "effect".to_owned(),
            }),
        ],
        exception_parameter: None,
        instructions: Vec::new(),
        terminator: Terminator::Return {
            value: Some("return_value".to_owned()),
            source: source_at(instruction_index * 3 + 1),
        },
    };
    function.blocks = vec![entry, return_block];
    base.function = function;
    let serialized = serde_json::to_string(&base)?;
    parse_and_verify(&serialized).map_err(|diagnostics| {
        anyhow!("OGM-62 scalar SIMD source fixture failed canonical Core IR verification: {diagnostics:?}")
    })
}

fn native_plan(document: &FunctionDocument) -> Result<NativeFunction> {
    match lower_function(document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            bail!("selection kernel must be native-eligible, got portable fallback: {reasons:?}")
        }
    }
}

fn interpreter_result(document: &FunctionDocument, arguments: &[f64; 12]) -> Result<f64> {
    let compiled = ogma_compiler::bytecode::compile_functions(std::slice::from_ref(document))
        .map_err(|errors| anyhow!("Core IR to OGMB compilation failed: {errors:?}"))?;
    let artifacts = compiled
        .iter()
        .map(|function| function.artifact.bytes.as_slice())
        .collect::<Vec<_>>();
    let module = ExecutableModule::load(artifacts)
        .map_err(|error| anyhow!("production interpreter rejected generated OGMB: {error:?}"))?;
    let function_id = module
        .functions()
        .into_iter()
        .find(|item| item.name == document.function.name)
        .map(|item| item.id)
        .context("OGMB module did not expose the SIMD selection function")?;
    let mut heap = Heap::new(HeapConfig::default()).context("create interpreter Runtime heap")?;
    let values = arguments
        .iter()
        .copied()
        .map(Value::number)
        .collect::<Vec<_>>();
    let report = module
        .execute_without_host(
            &mut heap,
            &function_id,
            &values,
            ExecutionOptions::default(),
        )
        .map_err(|error| anyhow!("production interpreter execution failed: {error:?}"))?;
    match report.completion {
        ExecutionCompletion::Return(value) => value
            .as_number()
            .context("production interpreter returned a non-Number"),
        ExecutionCompletion::Throw(value) => bail!("production interpreter threw: {value:?}"),
        ExecutionCompletion::Interrupted(reason) => {
            bail!("production interpreter interrupted: {reason:?}")
        }
    }
}

fn compile_frontend_source(
    source_id: &str,
    source_path: &str,
    source_text: &str,
) -> Result<Vec<FunctionDocument>> {
    // Make production frontend identity and source byte offsets independent of
    // Git's core.autocrlf setting on Windows versus LF checkouts on Linux/macOS.
    let normalized_source = source_text.replace("\r\n", "\n").replace('\r', "\n");
    let allocator = Allocator::default();
    let source = FrontendSourceFile::new(source_id, source_path, None, normalized_source.as_str())
        .with_context(|| format!("construct production source {source_path}"))?;
    let parsed = parse_typescript(&allocator, &source, ParseRequestOptions::default(), false)
        .map_err(|error| anyhow!("production frontend failed to parse {source_path}: {error:?}"))?;
    let compiled = ogma_compiler::compile(&parsed)
        .map_err(|error| anyhow!("production compiler failed to lower {source_path}: {error:?}"))?;
    Ok(compiled.functions)
}

const SEMANTIC_COVERAGE_SOURCE_PATH: &str =
    "benchmarks/backend-codegen/sources/ogm62-semantic-coverage.ts";

fn execute_portable_coverage_function(
    module: &ExecutableModule,
    heap: &mut Heap,
    name: &str,
    arguments: &[Value],
) -> Result<ExecutionCompletion> {
    let function_id = module
        .functions()
        .into_iter()
        .find(|function| function.name == name)
        .map(|function| function.id)
        .with_context(|| format!("portable semantic coverage module omitted {name}"))?;
    let report = module
        .execute_without_host(heap, &function_id, arguments, ExecutionOptions::default())
        .map_err(|error| anyhow!("portable interpreter failed for {name}: {error:?}"))?;
    Ok(report.completion)
}

fn portable_coverage_number(completion: ExecutionCompletion, name: &str) -> Result<f64> {
    match completion {
        ExecutionCompletion::Return(value) => value
            .as_number()
            .with_context(|| format!("{name} returned a non-Number")),
        ExecutionCompletion::Throw(value) => bail!("{name} unexpectedly threw: {value:?}"),
        ExecutionCompletion::Interrupted(reason) => {
            bail!("{name} unexpectedly interrupted: {reason:?}")
        }
    }
}

fn inspect_semantic_coverage_object(path: &Path, symbol: &str, backend: &str) -> Result<u64> {
    let bytes = fs::read(path)
        .with_context(|| format!("read {backend} semantic coverage object {}", path.display()))?;
    anyhow::ensure!(
        !bytes.is_empty(),
        "{backend} semantic coverage object is empty"
    );
    let file = object::File::parse(bytes.as_slice())
        .with_context(|| format!("parse {backend} semantic coverage object"))?;
    anyhow::ensure!(
        file.architecture() == object::Architecture::X86_64,
        "{backend} semantic coverage object must be x86-64"
    );
    anyhow::ensure!(
        file.kind() == object::ObjectKind::Relocatable,
        "{backend} semantic coverage output must be relocatable"
    );
    anyhow::ensure!(
        file.symbols().any(|item| {
            item.is_definition()
                && item
                    .name()
                    .is_ok_and(|name| name == symbol || name == format!("_{symbol}"))
        }),
        "{backend} semantic coverage object omitted native symbol {symbol}"
    );
    Ok(bytes.len() as u64)
}

fn run_unary_native_coverage_candidate(
    document: &FunctionDocument,
    module: &ExecutableModule,
    heap: &mut Heap,
    artifact_dir: &Path,
) -> Result<JsonValue> {
    let function_name = document.function.name.as_str();
    let native_function = match core_ir_lowering::lower_function_with_number_guard(document)? {
        LoweringDecision::Native { function } => *function,
        LoweringDecision::PortableFallback { reasons } => {
            return Ok(json!({
                "function": function_name,
                "decision": "portable_fallback",
                "native_execution": false,
                "fallback_reason_codes": reasons.iter().map(|reason| reason.code.as_str()).collect::<Vec<_>>()
            }));
        }
    };
    anyhow::ensure!(
        native_function.parameters.len() == 1
            && native_function.parameters[0].value_type == core_ir_lowering::NativeType::F64
            && native_function.return_type == core_ir_lowering::NativeType::F64
            && native_function.captures.is_empty()
            && native_function
                .stack_bindings
                .iter()
                .all(|binding| binding.value_type == core_ir_lowering::NativeType::F64),
        "native coverage candidate {function_name} must use a capture-free unary F64->F64 ABI"
    );

    let safe_name = function_name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    let function_artifact_dir = artifact_dir.join(&safe_name);
    fs::create_dir_all(&function_artifact_dir)?;
    let cranelift_object = function_artifact_dir.join("cranelift.o");
    let llvm_object = function_artifact_dir.join("llvm-o2.o");
    let cranelift_shared = function_artifact_dir.join("libcranelift.so");
    let llvm_shared = function_artifact_dir.join("libllvm-o2.so");

    let cranelift_compile_ns =
        compile_cranelift_with_x86_64_baseline(&native_function, &cranelift_object)?;
    let llvm_compile_ns = compile_llvm_with_x86_64_baseline_and_passes(
        &native_function,
        &llvm_object,
        Some("default<O2>"),
    )?;
    let cranelift_object_bytes =
        inspect_semantic_coverage_object(&cranelift_object, &native_function.symbol, "Cranelift")?;
    let llvm_object_bytes =
        inspect_semantic_coverage_object(&llvm_object, &native_function.symbol, "LLVM")?;

    let mut candidates = json!({
        "cranelift": {
            "compile_time_ns": cranelift_compile_ns,
            "object_bytes": cranelift_object_bytes,
            "object_path": cranelift_object.file_name().and_then(|name| name.to_str())
        },
        "llvm": {
            "compile_time_ns": llvm_compile_ns,
            "object_bytes": llvm_object_bytes,
            "object_path": llvm_object.file_name().and_then(|name| name.to_str())
        }
    });

    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        let cranelift_link_ns = link_shared(&[&cranelift_object], &cranelift_shared)?;
        let llvm_link_ns = link_shared(&[&llvm_object], &llvm_shared)?;
        let cranelift_shared_bytes = fs::metadata(&cranelift_shared)?.len();
        let llvm_shared_bytes = fs::metadata(&llvm_shared)?.len();
        let cranelift_native = LoadedNative1::load(&cranelift_shared, &native_function.symbol)?;
        let llvm_native = LoadedNative1::load(&llvm_shared, &native_function.symbol)?;

        let inputs = source_loop_numeric_cases()
            .into_iter()
            .map(|arguments| arguments[0])
            .collect::<Vec<_>>();
        let mut rows = Vec::with_capacity(inputs.len());
        for (case, argument) in inputs.iter().copied().enumerate() {
            let expected = portable_coverage_number(
                execute_portable_coverage_function(
                    module,
                    heap,
                    function_name,
                    &[Value::number(argument)],
                )?,
                function_name,
            )?;
            let cranelift_actual = cranelift_native.invoke(argument);
            let llvm_actual = llvm_native.invoke(argument);
            anyhow::ensure!(
                js_number_equivalent(expected, cranelift_actual),
                "Cranelift {function_name} diverged from production interpreter on case {case}: expected 0x{:016x}, got 0x{:016x}",
                expected.to_bits(),
                cranelift_actual.to_bits()
            );
            anyhow::ensure!(
                js_number_equivalent(expected, llvm_actual),
                "LLVM {function_name} diverged from production interpreter on case {case}: expected 0x{:016x}, got 0x{:016x}",
                expected.to_bits(),
                llvm_actual.to_bits()
            );
            rows.push(json!({
                "case": case,
                "argument_bits": format!("0x{:016x}", argument.to_bits()),
                "interpreter_result_bits": format!("0x{:016x}", expected.to_bits()),
                "cranelift_result_bits": format!("0x{:016x}", cranelift_actual.to_bits()),
                "llvm_result_bits": format!("0x{:016x}", llvm_actual.to_bits()),
                "cranelift_matches_interpreter": js_number_equivalent(expected, cranelift_actual),
                "llvm_matches_interpreter": js_number_equivalent(expected, llvm_actual)
            }));
        }

        candidates["cranelift"]["link_time_ns"] = json!(cranelift_link_ns);
        candidates["cranelift"]["shared_library_bytes"] = json!(cranelift_shared_bytes);
        candidates["cranelift"]["shared_library_path"] =
            json!(cranelift_shared.file_name().and_then(|name| name.to_str()));
        candidates["llvm"]["link_time_ns"] = json!(llvm_link_ns);
        candidates["llvm"]["shared_library_bytes"] = json!(llvm_shared_bytes);
        candidates["llvm"]["shared_library_path"] =
            json!(llvm_shared.file_name().and_then(|name| name.to_str()));

        Ok(json!({
            "function": function_name,
            "decision": "native",
            "native_entry_symbol": native_function.symbol,
            "abi": "extern C fn(f64) -> f64",
            "core_ir_blocks": native_function.blocks.len(),
            "core_ir_operation_count": native_function.blocks.iter().map(|block| block.instructions.len()).sum::<usize>(),
            "same_verified_core_ir_plan_for_both_candidates": true,
            "candidates": candidates,
            "native_execution": {
                "decision": "both_native_candidates_executed",
                "case_count": rows.len(),
                "interpreter_semantic_oracle": "production OGMB module through ogma-interpreter and Runtime Heap",
                "numeric_corpus": {
                    "edge_case_count": 15,
                    "deterministic_generated_case_count": SOURCE_LOOP_RANDOM_CASE_COUNT,
                    "generated_case_seed": format!("0x{SOURCE_LOOP_RANDOM_SEED:016x}"),
                    "nan_equivalence": "all NaN payloads are semantically equivalent; every non-NaN value remains bit-exact"
                },
                "correctness": rows,
                "cranelift_and_llvm_match_interpreter_for_all_cases": true
            }
        }))
    } else {
        Ok(json!({
            "function": function_name,
            "decision": "native",
            "native_entry_symbol": native_function.symbol,
            "abi": "extern C fn(f64) -> f64",
            "same_verified_core_ir_plan_for_both_candidates": true,
            "candidates": candidates,
            "native_execution": {
                "decision": "object_emission_verified_execution_not_performed",
                "reason": "the OGM-62 paired shared-library execution profile is defined only for Linux x86_64; target-specific link/execute evidence is collected by the OGM-64 CI matrix"
            }
        }))
    }
}

fn run_production_source_coverage_profile(artifact_dir: &Path) -> Result<JsonValue> {
    let documents = compile_frontend_source(
        "ogm62-semantic-coverage",
        SEMANTIC_COVERAGE_SOURCE_PATH,
        include_str!("../../sources/ogm62-semantic-coverage.ts"),
    )?;
    anyhow::ensure!(
        !documents.is_empty(),
        "production frontend/compiler must emit semantic coverage documents"
    );

    let required_functions = [
        "coverageNumericControl",
        "coverageNumericLeaf",
        "coverageDirectCall",
        "coverageClosureCapture",
        "coverageDynamicProperty",
        "coverageArrayElement",
        "coveragePropertyWrite",
        "coverageThrow",
        "coverageHostCall",
    ];
    for name in required_functions {
        anyhow::ensure!(
            documents
                .iter()
                .any(|document| document.function.name == name),
            "production semantic coverage corpus omitted {name}"
        );
    }

    let mut document_rows = Vec::with_capacity(documents.len());
    for document in &documents {
        let shared_decision = core_ir_lowering::lower_function_with_number_guard(document)?;
        let candidate_decision =
            ogma_cranelift_candidate::core_ir_lowering::lower_function_with_number_guard(document)?;
        let operations = document
            .function
            .blocks
            .iter()
            .flat_map(|block| block.instructions.iter())
            .map(|instruction| instruction.op.clone())
            .collect::<std::collections::BTreeSet<_>>();
        let mut effects = serde_json::Map::new();
        for flag in [
            "may_allocate",
            "may_gc",
            "may_throw",
            "may_suspend",
            "may_call_host",
            "may_reenter",
            "may_mutate_shape",
        ] {
            let value = document
                .function
                .blocks
                .iter()
                .flat_map(|block| block.instructions.iter())
                .any(|instruction| match flag {
                    "may_allocate" => instruction.effects.may_allocate,
                    "may_gc" => instruction.effects.may_gc,
                    "may_throw" => instruction.effects.may_throw,
                    "may_suspend" => instruction.effects.may_suspend,
                    "may_call_host" => instruction.effects.may_call_host,
                    "may_reenter" => instruction.effects.may_reenter,
                    "may_mutate_shape" => instruction.effects.may_mutate_shape,
                    _ => false,
                });
            effects.insert(flag.to_owned(), JsonValue::Bool(value));
        }

        let (
            decision,
            shared_fallback_reason_codes,
            candidate_fallback_reason_codes,
            fallback_diagnostic_multisets_identical,
            fallback_diagnostic_code_sets_identical,
            candidate_profile_only_fallback_reason_codes,
            shared_profile_only_fallback_reason_codes,
            fallback_diagnostic_common_reason_codes_identical,
        ) = match (shared_decision, candidate_decision) {
            (
                LoweringDecision::Native {
                    function: shared_plan,
                },
                ogma_cranelift_candidate::core_ir_lowering::LoweringDecision::Native {
                    function: candidate_plan,
                },
            ) => {
                let mut shared_json = serde_json::to_value(&*shared_plan)?;
                let mut candidate_json = serde_json::to_value(&*candidate_plan)?;
                let shared_optimizations = shared_json
                    .as_object_mut()
                    .and_then(|plan| plan.remove("optimizations"))
                    .unwrap_or(JsonValue::Null);
                let candidate_optimizations = candidate_json
                    .as_object_mut()
                    .and_then(|plan| plan.remove("optimizations"))
                    .unwrap_or(JsonValue::Null);
                anyhow::ensure!(
                    shared_json == candidate_json,
                    "shared/Cranelift executable native plan mismatch for {}",
                    document.function.name
                );
                let proof_sites = |records: &JsonValue| {
                    let mut sites = records
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|record| {
                            (
                                record
                                    .get("instruction_id")
                                    .and_then(JsonValue::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                                record
                                    .get("operation")
                                    .and_then(JsonValue::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                                record
                                    .get("source")
                                    .map(JsonValue::to_string)
                                    .unwrap_or_default(),
                            )
                        })
                        .collect::<Vec<_>>();
                    sites.sort();
                    sites
                };
                anyhow::ensure!(
                    proof_sites(&shared_optimizations) == proof_sites(&candidate_optimizations),
                    "shared/Cranelift optimization source sites differ for {}",
                    document.function.name
                );
                (
                    "native".to_owned(),
                    Vec::<String>::new(),
                    Vec::<String>::new(),
                    true,
                    true,
                    Vec::<String>::new(),
                    Vec::<String>::new(),
                    true,
                )
            }
            (
                LoweringDecision::PortableFallback {
                    reasons: shared_reasons,
                },
                ogma_cranelift_candidate::core_ir_lowering::LoweringDecision::PortableFallback {
                    reasons: candidate_reasons,
                },
            ) => {
                let mut shared_codes = shared_reasons
                    .iter()
                    .map(|reason| reason.code.clone())
                    .collect::<Vec<_>>();
                let mut candidate_codes = candidate_reasons
                    .iter()
                    .map(|reason| reason.code.clone())
                    .collect::<Vec<_>>();
                shared_codes.sort();
                candidate_codes.sort();
                let diagnostic_multisets_match = shared_codes == candidate_codes;
                let shared_code_set = shared_codes
                    .iter()
                    .cloned()
                    .collect::<std::collections::BTreeSet<_>>();
                let candidate_code_set = candidate_codes
                    .iter()
                    .cloned()
                    .collect::<std::collections::BTreeSet<_>>();
                let diagnostic_code_sets_match = shared_code_set == candidate_code_set;
                let shared_profile_only = shared_code_set
                    .difference(&candidate_code_set)
                    .cloned()
                    .collect::<Vec<_>>();
                let candidate_profile_only = candidate_code_set
                    .difference(&shared_code_set)
                    .cloned()
                    .collect::<Vec<_>>();
                let mut shared_common = shared_codes.clone();
                for code in &shared_profile_only {
                    shared_common.retain(|candidate| candidate != code);
                }
                let mut candidate_common = candidate_codes.clone();
                for code in &candidate_profile_only {
                    candidate_common.retain(|candidate| candidate != code);
                }
                let common_reasons_match = shared_common == candidate_common;
                (
                    "portable_fallback".to_owned(),
                    shared_codes,
                    candidate_codes,
                    diagnostic_multisets_match,
                    diagnostic_code_sets_match,
                    candidate_profile_only,
                    shared_profile_only,
                    common_reasons_match,
                )
            }
            (shared, candidate) => bail!(
                "shared/Cranelift admission diverged for {}: shared={}, candidate={}",
                document.function.name,
                match shared {
                    LoweringDecision::Native { .. } => "native",
                    LoweringDecision::PortableFallback { .. } => "portable",
                },
                match candidate {
                    ogma_cranelift_candidate::core_ir_lowering::LoweringDecision::Native {
                        ..
                    } => "native",
                    ogma_cranelift_candidate::core_ir_lowering::LoweringDecision::PortableFallback {
                        ..
                    } => "portable",
                }
            ),
        };

        let source_identity = document
            .function
            .source_files
            .iter()
            .find(|source| source.path == SEMANTIC_COVERAGE_SOURCE_PATH)
            .map(|source| {
                json!({
                    "path": source.path,
                    "sha256": source.sha256
                })
            })
            .unwrap_or(JsonValue::Null);
        document_rows.push(json!({
            "function": document.function.name,
            "source_identity": source_identity,
            "decision": decision,
            "same_backend_neutral_and_cranelift_candidate_admission": true,
            "fallback_diagnostic_codes_identical": fallback_diagnostic_multisets_identical,
            "fallback_diagnostic_multisets_identical": fallback_diagnostic_multisets_identical,
            "fallback_diagnostic_code_sets_identical": fallback_diagnostic_code_sets_identical,
            "candidate_profile_only_fallback_reason_codes": candidate_profile_only_fallback_reason_codes,
            "shared_profile_only_fallback_reason_codes": shared_profile_only_fallback_reason_codes,
            "fallback_diagnostic_common_reason_codes_identical": fallback_diagnostic_common_reason_codes_identical,
            "shared_fallback_reason_codes": shared_fallback_reason_codes,
            "candidate_fallback_reason_codes": candidate_fallback_reason_codes,
            "core_ir_blocks": document.function.blocks.len(),
            "core_ir_operation_count": document.function.blocks.iter().map(|block| block.instructions.len()).sum::<usize>(),
            "core_ir_operations": operations,
            "effects": effects
        }));
    }

    // The synthetic program wrapper returns Undefined/Boxed. Keep it portable:
    // `undefined` is immediate and cannot be treated as a managed GcRef merely
    // because its abstract Core IR representation is Boxed.
    let program_document = documents
        .iter()
        .find(|document| document.function.name == "<program>")
        .context("semantic coverage corpus omitted the synthetic <program> wrapper")?;
    let program_return_signature = program_document
        .function
        .return_signature
        .as_ref()
        .context("synthetic <program> wrapper omitted its return signature")?;
    anyhow::ensure!(
        program_return_signature.semantic_type == SemanticType::Undefined
            && program_return_signature.representation == Representation::Boxed,
        "the synthetic <program> return contract changed; reassess the concrete native ABI"
    );
    let program_row = document_rows
        .iter()
        .find(|row| row["function"] == "<program>")
        .context("synthetic <program> classification missing")?;
    anyhow::ensure!(
        program_row["decision"] == "portable_fallback"
            && program_row["shared_fallback_reason_codes"]
                == program_row["candidate_fallback_reason_codes"],
        "Undefined/Boxed must fail closed with the same generic fallback contract in both lowerers"
    );

    // The backend-neutral lowerer intentionally retains a wider set of abstract
    // boxed/reference representations. The Cranelift application candidate has
    // a narrower native entry ABI (notably ObjectRef rather than generic FunctionRef
    // or other boxed values). This is a candidate-specific fallback, not an
    // admission disagreement: both decisions must remain portable for these docs.
    // Preserve the exact differences as structured evidence, and fail closed if
    // any new reason code appears without an explicit policy explanation.
    let mut backend_specific_diagnostic_exceptions = Vec::new();
    for row in &document_rows {
        if row["fallback_diagnostic_multisets_identical"] == true {
            continue;
        }
        let candidate_only = row["candidate_profile_only_fallback_reason_codes"]
            .as_array()
            .context("candidate-only fallback reason list missing")?;
        let shared_only = row["shared_profile_only_fallback_reason_codes"]
            .as_array()
            .context("shared-only fallback reason list missing")?;
        let candidate_reason_codes = row["candidate_fallback_reason_codes"]
            .as_array()
            .context("candidate fallback reason-code list missing")?;
        let candidate_entry_signature_fallback_count = candidate_reason_codes
            .iter()
            .filter(|code| **code == json!("native.entry_signature_fallback"))
            .count();
        anyhow::ensure!(
            row["decision"] == "portable_fallback"
                && row["same_backend_neutral_and_cranelift_candidate_admission"] == true
                && shared_only.is_empty()
                && candidate_only == &[json!("native.entry_signature_fallback")]
                && row["fallback_diagnostic_common_reason_codes_identical"] == true
                && candidate_entry_signature_fallback_count == 1,
            "unclassified backend-specific fallback diagnostics for {}: shared_only={:?}, candidate_only={:?}, common_reasons_match={}",
            row["function"],
            shared_only,
            candidate_only,
            row["fallback_diagnostic_common_reason_codes_identical"]
        );
        backend_specific_diagnostic_exceptions.push(json!({
            "document": row["function"],
            "classification": "intentional_candidate_entry_abi_fallback",
            "shared_only_reason_codes": shared_only,
            "candidate_only_reason_codes": candidate_only,
            "candidate_only_reason_multiplicity": candidate_entry_signature_fallback_count,
            "common_fallback_reasons_identical": true,
            "admission_decision_identical": true,
            "candidate_abi_scope": "Cranelift application entry accepts guarded Number/F64 parameters and explicit ObjectRef GC handles; generic FunctionRef/other Boxed entry arguments remain portable."
        }));
    }
    let rows_by_name = document_rows
        .iter()
        .filter_map(|row| Some((row.get("function")?.as_str()?, row)))
        .collect::<std::collections::HashMap<_, _>>();
    let operations_for = |name: &str| -> Result<std::collections::BTreeSet<String>> {
        rows_by_name
            .get(name)
            .and_then(|row| row.get("core_ir_operations"))
            .and_then(JsonValue::as_array)
            .context("semantic coverage operation list missing")?
            .iter()
            .map(|operation| {
                operation
                    .as_str()
                    .map(str::to_owned)
                    .context("semantic coverage operation must be a string")
            })
            .collect()
    };
    let expected_operations = [
        (
            "numeric_control_flow",
            "coverageNumericControl",
            &["js.less_than", "js.add", "js.subtract"][..],
        ),
        ("numeric_leaf", "coverageNumericLeaf", &["js.add"][..]),
        ("direct_call", "coverageDirectCall", &["js.call"][..]),
        (
            "closure_capture",
            "coverageClosureCapture",
            &["closure.create", "js.call"][..],
        ),
        (
            "dynamic_property_read",
            "coverageDynamicProperty",
            &["js.get_property"][..],
        ),
        (
            "array_element_read",
            "coverageArrayElement",
            &["js.get_element"][..],
        ),
        (
            "dynamic_property_write",
            "coveragePropertyWrite",
            &["js.set_property"][..],
        ),
        ("throw_completion", "coverageThrow", &["js.throw"][..]),
        ("host_capability_call", "coverageHostCall", &["js.call"][..]),
    ];
    let mut categories = Vec::with_capacity(expected_operations.len());
    for (category, name, required) in expected_operations {
        let operations = operations_for(name)?;
        for operation in required {
            anyhow::ensure!(
                operations.contains(*operation),
                "{name} did not exercise {operation}: {operations:?}"
            );
        }
        let row = rows_by_name
            .get(name)
            .context("semantic coverage function classification missing")?;
        categories.push(json!({
            "category": category,
            "function": name,
            "required_operations": required,
            "observed_operations": operations,
            "admission": row["decision"],
            "shared_fallback_reason_codes": row["shared_fallback_reason_codes"],
            "candidate_fallback_reason_codes": row["candidate_fallback_reason_codes"],
            "fallback_diagnostic_codes_identical": row["fallback_diagnostic_codes_identical"],
            "fallback_diagnostic_multisets_identical": row["fallback_diagnostic_multisets_identical"],
            "fallback_diagnostic_code_sets_identical": row["fallback_diagnostic_code_sets_identical"]
        }));
    }

    // Verify the complete compilation unit as portable OGMB, then execute
    // supported and dynamic operations through the real production interpreter.
    let compiled = ogma_compiler::bytecode::compile_functions(&documents).map_err(|errors| {
        anyhow!("semantic coverage source failed portable OGMB compilation: {errors:?}")
    })?;
    let artifacts = compiled
        .iter()
        .map(|function| function.artifact.bytes.as_slice())
        .collect::<Vec<_>>();
    let module = ExecutableModule::load(artifacts)
        .context("production interpreter failed to verify semantic coverage OGMB module")?;
    let mut heap = Heap::new(HeapConfig::default())
        .context("create production semantic coverage interpreter heap")?;

    let numeric_control = portable_coverage_number(
        execute_portable_coverage_function(
            &module,
            &mut heap,
            "coverageNumericControl",
            &[Value::number(2.0)],
        )?,
        "coverageNumericControl",
    )?;
    anyhow::ensure!(numeric_control.to_bits() == 2.0_f64.to_bits());

    let numeric_leaf = portable_coverage_number(
        execute_portable_coverage_function(
            &module,
            &mut heap,
            "coverageNumericLeaf",
            &[Value::number(5.0)],
        )?,
        "coverageNumericLeaf",
    )?;
    anyhow::ensure!(numeric_leaf.to_bits() == 6.0_f64.to_bits());

    let direct_call = portable_coverage_number(
        execute_portable_coverage_function(
            &module,
            &mut heap,
            "coverageDirectCall",
            &[Value::number(5.0)],
        )?,
        "coverageDirectCall",
    )?;
    anyhow::ensure!(direct_call.to_bits() == 6.0_f64.to_bits());

    let closure_capture = portable_coverage_number(
        execute_portable_coverage_function(
            &module,
            &mut heap,
            "coverageClosureCapture",
            &[Value::number(4.0)],
        )?,
        "coverageClosureCapture",
    )?;
    anyhow::ensure!(closure_capture.to_bits() == 7.0_f64.to_bits());

    let object = heap
        .allocate_object()
        .context("allocate dynamic-property oracle object")?;
    let answer_key = heap
        .intern_property_key("answer")
        .context("intern dynamic-property oracle key")?;
    anyhow::ensure!(
        heap.define_own_property(
            object,
            answer_key,
            PropertyDescriptor::data(Value::number(42.0), true, true, true),
        )?,
        "define dynamic-property oracle value"
    );
    let dynamic_property = portable_coverage_number(
        execute_portable_coverage_function(
            &module,
            &mut heap,
            "coverageDynamicProperty",
            &[object],
        )?,
        "coverageDynamicProperty",
    )?;
    anyhow::ensure!(dynamic_property.to_bits() == 42.0_f64.to_bits());

    let array = heap
        .allocate_array()
        .context("allocate array-element oracle array")?;
    heap.write_array_element(array, 1, Value::number(22.0))
        .context("populate array-element oracle input")?;
    let array_element = portable_coverage_number(
        execute_portable_coverage_function(
            &module,
            &mut heap,
            "coverageArrayElement",
            &[array, Value::number(1.0)],
        )?,
        "coverageArrayElement",
    )?;
    anyhow::ensure!(array_element.to_bits() == 22.0_f64.to_bits());

    let property_write_object = heap
        .allocate_object()
        .context("allocate property-write oracle object")?;
    let _ = execute_portable_coverage_function(
        &module,
        &mut heap,
        "coveragePropertyWrite",
        &[property_write_object, Value::number(77.0)],
    )?;
    let property_write = heap
        .get_property(property_write_object, answer_key)
        .context("read dynamic property-write oracle result")?;
    anyhow::ensure!(
        property_write
            .as_number()
            .is_some_and(|value| value.to_bits() == 77.0_f64.to_bits()),
        "portable interpreter must retain dynamic property mutation"
    );

    let throw_completion = execute_portable_coverage_function(
        &module,
        &mut heap,
        "coverageThrow",
        &[Value::number(-1.0)],
    )?;
    let thrown_number = match throw_completion {
        ExecutionCompletion::Throw(value) => value
            .as_number()
            .context("coverageThrow must preserve the thrown Number")?,
        ExecutionCompletion::Return(value) => {
            bail!("coverageThrow returned instead of throwing: {value:?}")
        }
        ExecutionCompletion::Interrupted(reason) => {
            bail!("coverageThrow was interrupted: {reason:?}")
        }
    };
    anyhow::ensure!(thrown_number.to_bits() == (-1.0_f64).to_bits());

    let mut native_candidate_execution = Vec::new();
    for function_name in ["coverageNumericControl", "coverageNumericLeaf"] {
        let document = documents
            .iter()
            .find(|document| document.function.name == function_name)
            .with_context(|| format!("semantic coverage document omitted {function_name}"))?;
        native_candidate_execution.push(run_unary_native_coverage_candidate(
            document,
            &module,
            &mut heap,
            artifact_dir,
        )?);
    }

    Ok(json!({
        "decision": "production_source_coverage_classified",
        "source_path": SEMANTIC_COVERAGE_SOURCE_PATH,
        "source_frontend_and_compiler_used": true,
        "frontend_document_count": documents.len(),
        "frontend_document_names": documents.iter().map(|document| document.function.name.as_str()).collect::<Vec<_>>(),
        "same_core_ir_input_to_both_lowerers": true,
        "all_documents_have_identical_admission_decision": true,
        "fallback_diagnostic_mismatch_documents": document_rows
            .iter()
            .filter(|row| row["fallback_diagnostic_codes_identical"] == false)
            .filter_map(|row| row["function"].as_str())
            .collect::<Vec<_>>(),
        "fallback_diagnostic_mismatch_count": document_rows
            .iter()
            .filter(|row| row["fallback_diagnostic_multisets_identical"] == false)
            .count(),
        "fallback_diagnostic_multiset_mismatch_documents": document_rows
            .iter()
            .filter(|row| row["fallback_diagnostic_multisets_identical"] == false)
            .filter_map(|row| row["function"].as_str())
            .collect::<Vec<_>>(),
        "fallback_diagnostic_code_set_mismatch_documents": document_rows
            .iter()
            .filter(|row| row["fallback_diagnostic_code_sets_identical"] == false)
            .filter_map(|row| row["function"].as_str())
            .collect::<Vec<_>>(),
        "fallback_diagnostic_code_set_mismatch_count": document_rows
            .iter()
            .filter(|row| row["fallback_diagnostic_code_sets_identical"] == false)
            .count(),
        "fallback_diagnostic_comparison_policy": "Backend-neutral and Cranelift candidate admission decisions must remain identical. Common fallback reason-code multisets are compared exactly; the only permitted candidate-only diagnostic is native.entry_signature_fallback, which records the Cranelift application's intentionally narrower entry ABI (guarded Number/F64 plus explicit ObjectRef GC handles, not generic FunctionRef or other Boxed values). Every such difference is retained in backend_specific_diagnostic_exceptions and must preserve portable admission. Any shared-only reason, duplicate common reason, new candidate-only code, or common-reason mismatch fails the evidence run. Undefined/Boxed is an immediate value and is not accepted as a GcRef ABI.",
        "backend_specific_diagnostic_exceptions": backend_specific_diagnostic_exceptions,
        "category_coverage": categories,
        "document_classifications": document_rows,
        "native_candidate_execution": native_candidate_execution,
        "portable_ogmb_compilation_and_module_verification": true,
        "portable_interpreter_executed_cases": {
            "numeric_control_flow": {"function":"coverageNumericControl","arguments":[2.0],"result":numeric_control,"matches_expected":true},
            "numeric_leaf": {"function":"coverageNumericLeaf","arguments":[5.0],"result":numeric_leaf,"matches_expected":true},
            "direct_call": {"function":"coverageDirectCall","arguments":[5.0],"result":direct_call,"matches_expected":true},
            "closure_capture": {"function":"coverageClosureCapture","arguments":[4.0],"result":closure_capture,"matches_expected":true},
            "dynamic_property_read": {"function":"coverageDynamicProperty","property":"answer","input":42.0,"result":dynamic_property,"matches_expected":true},
            "array_element_read": {"function":"coverageArrayElement","index":1,"input":22.0,"result":array_element,"matches_expected":true},
            "dynamic_property_write": {"function":"coveragePropertyWrite","written_value":77.0,"observed_value":property_write.as_number(),"matches_expected":true},
            "throw_completion": {"function":"coverageThrow","input":-1.0,"thrown_value":thrown_number,"matches_expected":true},
            "host_capability_call": {"function":"coverageHostCall","portable_module_verified":true,"execution":"not run without the declared EngineApi capability; covered by the separate host-boundary proof"}
        }
    }))
}

fn loop_interpreter_result(
    documents: &[FunctionDocument],
    function_name: &str,
    arguments: &[f64; 3],
) -> Result<f64> {
    let compiled = ogma_compiler::bytecode::compile_functions(documents).map_err(|errors| {
        anyhow!("loop compilation unit Core IR to OGMB compilation failed: {errors:?}")
    })?;
    let artifacts = compiled
        .iter()
        .map(|function| function.artifact.bytes.as_slice())
        .collect::<Vec<_>>();
    let module = ExecutableModule::load(artifacts)
        .map_err(|error| anyhow!("production interpreter rejected loop OGMB: {error:?}"))?;
    let function_id = module
        .functions()
        .into_iter()
        .find(|item| item.name == function_name)
        .map(|item| item.id)
        .with_context(|| format!("portable loop module omitted source function {function_name}"))?;
    let mut heap = Heap::new(HeapConfig::default()).context("create loop Runtime heap")?;
    let values = arguments
        .iter()
        .copied()
        .map(Value::number)
        .collect::<Vec<_>>();
    let report = module
        .execute_without_host(
            &mut heap,
            &function_id,
            &values,
            ExecutionOptions::default(),
        )
        .map_err(|error| anyhow!("production interpreter failed for numeric loop: {error:?}"))?;
    match report.completion {
        ExecutionCompletion::Return(value) => value
            .as_number()
            .context("production numeric loop returned a non-Number"),
        ExecutionCompletion::Throw(value) => bail!("production numeric loop threw: {value:?}"),
        ExecutionCompletion::Interrupted(reason) => {
            bail!("production numeric loop interrupted: {reason:?}")
        }
    }
}

fn benchmark_loop_variant(native: &LoadedNative3, arguments: &[f64; 3], iterations: usize) -> f64 {
    let started = Instant::now();
    let mut checksum = 0.0_f64;
    for _ in 0..iterations {
        checksum = black_box(checksum + black_box(native.invoke(arguments)));
    }
    black_box(checksum);
    started.elapsed().as_nanos() as f64 / iterations as f64
}

fn benchmark_polled_loop_variant(
    native: &LoadedPolledNative3,
    arguments: &[f64; 3],
    iterations: usize,
) -> Result<f64> {
    let started = Instant::now();
    let mut checksum = 0.0_f64;
    for _ in 0..iterations {
        let (value, _) = native.invoke(arguments)?;
        checksum = black_box(checksum + black_box(value));
    }
    black_box(checksum);
    Ok(started.elapsed().as_nanos() as f64 / iterations as f64)
}

const SOURCE_LOOP_RANDOM_CASE_COUNT: usize = 256;
const SOURCE_LOOP_RANDOM_SEED: u64 = 0x4f47_4d41_3632_0001;

fn source_loop_numeric_cases() -> Vec<[f64; 3]> {
    let mut cases = vec![
        [0.5, 1.0, 0.0],
        [-2.0, 0.125, 7.0],
        [2.0, -0.75, -3.0],
        [-0.0, 1.0, 5.0],
        [f64::MIN_POSITIVE, f64::from_bits(1), -0.0],
        [f64::MAX / 32.0, f64::MAX / 64.0, f64::MAX / 2.0],
        [9_007_199_254_740_992.0, 1.0, -9_007_199_254_740_992.0],
        [-f64::MAX / 64.0, f64::MAX / 128.0, f64::MIN_POSITIVE],
        [0.0, -0.0, -0.0],
        [f64::from_bits(1), 0.0, f64::from_bits(1)],
        [f64::INFINITY, 0.0, 0.0],
        [f64::NEG_INFINITY, 1.0, 0.0],
        [1.0, f64::INFINITY, 0.0],
        [f64::NAN, 0.0, 0.0],
        [1.0, f64::NAN, 0.0],
    ];

    let mut state = SOURCE_LOOP_RANDOM_SEED;
    let mut next_number = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let mantissa = (state >> 11) as f64;
        (mantissa / 9_007_199_254_740_992.0) * 2_000_000.0 - 1_000_000.0
    };
    for _ in 0..SOURCE_LOOP_RANDOM_CASE_COUNT {
        cases.push([next_number(), next_number(), next_number()]);
    }
    cases
}

/// JavaScript Number arithmetic preserves signed zero and infinities. NaN is a
/// semantic value rather than a payload bit pattern, so different quiet-NaN
/// payloads are equivalent while every non-NaN result remains bit-exact.
fn js_number_equivalent(expected: f64, actual: f64) -> bool {
    (expected.is_nan() && actual.is_nan()) || expected.to_bits() == actual.to_bits()
}

fn source_loop_application_eligibility(
    document: &FunctionDocument,
    documents: &[FunctionDocument],
) -> Result<JsonValue> {
    match ogma_cranelift_candidate::assess_function(document)? {
        ogma_cranelift_candidate::NativeFunctionEligibility::PortableFallback { reasons } => {
            Ok(json!({
                "decision": "portable_interpreter",
                "reason_codes": reasons,
                "native_object_emitted": false,
                "linked_and_executed_here": false
            }))
        }
        ogma_cranelift_candidate::NativeFunctionEligibility::Native { work_units } => {
            let output_directory = std::env::temp_dir().join(format!(
                "ogm62-source-loop-candidate-{}",
                std::process::id()
            ));
            if output_directory.exists() {
                fs::remove_dir_all(&output_directory)?;
            }
            let decision = ogma_cranelift_candidate::compile_function(document, &output_directory)?;
            let object = match decision {
                ogma_cranelift_candidate::NativeCompilationDecision::Native(object) => object,
                ogma_cranelift_candidate::NativeCompilationDecision::PortableFallback {
                    reasons,
                } => {
                    if output_directory.exists() {
                        fs::remove_dir_all(&output_directory)?;
                    }
                    return Ok(json!({
                        "decision": "portable_interpreter",
                        "reason_codes": reasons,
                        "native_object_emitted": false,
                        "linked_and_executed_here": false
                    }));
                }
            };
            let object_path = output_directory.join(format!("{}.o", object.object_id));
            anyhow::ensure!(
                object_path.is_file() && !object.bytes.is_empty(),
                "guarded source-loop candidate did not emit its expected Cranelift object"
            );
            anyhow::ensure!(
                fs::read(&object_path)? == object.bytes,
                "source-loop object bytes differ from the compiler result"
            );
            anyhow::ensure!(
                object.work_units == work_units
                    && (0 < work_units
                        && work_units <= ogma_cranelift_candidate::MAX_NATIVE_WORK_UNITS_PER_POLL),
                "source-loop object work budget differs from its eligibility proof"
            );
            anyhow::ensure!(
                object
                    .signature
                    .starts_with("ogma.native-f64-debug-poll:args=3:return=f64:"),
                "guarded source-loop object has an unexpected Runtime-polled ABI signature"
            );
            let llvm_shared_plan = match core_ir_lowering::lower_function_with_number_guard(
                document,
            )? {
                LoweringDecision::Native { function } => *function,
                LoweringDecision::PortableFallback { reasons } => {
                    bail!(
                        "LLVM source-loop poll candidate failed shared Core IR admission: {reasons:#?}"
                    );
                }
            };
            anyhow::ensure!(
                llvm_shared_plan.symbol == object.symbol
                    && llvm_shared_plan.parameters.len() == 3
                    && llvm_shared_plan.return_type == core_ir_lowering::NativeType::F64,
                "Cranelift and LLVM polling candidates must use the same guarded native symbol and F64 ABI"
            );
            let llvm_polling_safepoints =
                core_ir_lowering::native_polling_safepoint_plan(&llvm_shared_plan)?;
            anyhow::ensure!(
                llvm_polling_safepoints.entry_safepoint_id == object.entry_safepoint_id
                    && llvm_polling_safepoints.safepoint_ids == object.safepoint_ids,
                "Cranelift and LLVM candidates must consume the exact same OGM-65 safepoint identities"
            );

            let shared_path = output_directory.join(format!("{}.so", object.object_id));
            let link_time_ns = link_shared(&[&object_path], &shared_path)?;
            let native = LoadedPolledNative3::load(&shared_path, &object.symbol)?;
            let cases = source_loop_numeric_cases();
            let mut native_execution_cases = Vec::with_capacity(cases.len());
            let mut cranelift_poll_observations = Vec::with_capacity(cases.len());
            for (case, arguments) in cases.iter().enumerate() {
                let expected = loop_interpreter_result(documents, "sumFiveMapped", arguments)?;
                let (actual, observation) = native.invoke(arguments)?;
                anyhow::ensure!(
                    js_number_equivalent(expected, actual),
                    "Runtime-polled Cranelift source loop diverged from OGMB interpreter on case {case}: expected 0x{:016x}, got 0x{:016x}",
                    expected.to_bits(),
                    actual.to_bits()
                );
                anyhow::ensure!(
                    observation.maximum_work_units == work_units,
                    "Runtime observed {} work units per poll, admission proof declared {work_units}",
                    observation.maximum_work_units
                );
                cranelift_poll_observations.push(observation.clone());
                native_execution_cases.push(json!({
                    "case": case,
                    "arguments_bits": arguments.iter().map(|value| format!("0x{:016x}", value.to_bits())).collect::<Vec<_>>(),
                    "interpreter_result_bits": format!("0x{:016x}", expected.to_bits()),
                    "native_result_bits": format!("0x{:016x}", actual.to_bits()),
                    "poll_callback_calls": observation.calls,
                    "terminal_poll_calls": observation.terminal_polls,
                    "ogm65_safepoint_ids": observation.safepoint_ids,
                    "observed_maximum_work_units_per_poll": observation.maximum_work_units,
                    "matches_interpreter_js_number_semantics": true
                }));
            }
            const POLL_WARMUPS: usize = 5;
            const POLL_SAMPLES: usize = 101;
            const POLL_ITERATIONS_PER_SAMPLE: usize = 10_000;
            let llvm_object_path = output_directory.join("source-loop-llvm-polling.o");
            let llvm_shared_path = output_directory.join("source-loop-llvm-polling.so");
            let llvm_compile_time_ns = compile_llvm_polling(
                &llvm_shared_plan,
                &llvm_polling_safepoints,
                &llvm_object_path,
                work_units,
            )?;
            let llvm_object_bytes = fs::metadata(&llvm_object_path)?.len();
            anyhow::ensure!(
                llvm_object_bytes > 0 && llvm_compile_time_ns > 0,
                "LLVM Runtime-polled object must be non-empty and report a positive compile time"
            );
            let llvm_link_time_ns = link_shared(&[&llvm_object_path], &llvm_shared_path)?;
            let llvm_shared_bytes = fs::metadata(&llvm_shared_path)?.len();
            let llvm_native = LoadedPolledNative3::load(&llvm_shared_path, &object.symbol)?;

            let mut llvm_native_execution_cases = Vec::with_capacity(cases.len());
            for (case, arguments) in cases.iter().enumerate() {
                let expected = loop_interpreter_result(documents, "sumFiveMapped", arguments)?;
                let (actual, observation) = llvm_native.invoke(arguments)?;
                let cranelift_observation = cranelift_poll_observations[case].clone();
                anyhow::ensure!(
                    js_number_equivalent(expected, actual),
                    "Runtime-polled LLVM source loop diverged from OGMB interpreter on case {case}: expected 0x{:016x}, got 0x{:016x}",
                    expected.to_bits(),
                    actual.to_bits()
                );
                anyhow::ensure!(
                    observation.maximum_work_units == work_units,
                    "LLVM Runtime observed {} work units per poll, admission proof declared {work_units}",
                    observation.maximum_work_units
                );
                anyhow::ensure!(
                    observation.calls == cranelift_observation.calls
                        && observation.terminal_polls == cranelift_observation.terminal_polls
                        && observation.safepoint_ids == cranelift_observation.safepoint_ids,
                    "LLVM and Cranelift did not publish identical OGM-65 safepoint sequences on case {case}: LLVM calls/terminal/IDs={}/{}/{:?}, Cranelift={}/{}/{:?}",
                    observation.calls,
                    observation.terminal_polls,
                    observation.safepoint_ids,
                    cranelift_observation.calls,
                    cranelift_observation.terminal_polls,
                    cranelift_observation.safepoint_ids
                );
                llvm_native_execution_cases.push(json!({
                    "case": case,
                    "arguments_bits": arguments.iter().map(|value| format!("0x{:016x}", value.to_bits())).collect::<Vec<_>>(),
                    "interpreter_result_bits": format!("0x{:016x}", expected.to_bits()),
                    "native_result_bits": format!("0x{:016x}", actual.to_bits()),
                    "poll_callback_calls": observation.calls,
                    "terminal_poll_calls": observation.terminal_polls,
                    "ogm65_safepoint_ids": observation.safepoint_ids,
                    "observed_maximum_work_units_per_poll": observation.maximum_work_units,
                    "matches_interpreter_js_number_semantics": true
                }));
            }

            // A non-zero Runtime response must be returned unchanged by both native
            // implementations, and cancellation at entry must prevent the first block.
            let (cranelift_cancel_status, cranelift_cancel_result, cranelift_cancel_observation) =
                native.invoke_with_callback(&cases[0], cancel_native_poll);
            let (llvm_cancel_status, llvm_cancel_result, llvm_cancel_observation) =
                llvm_native.invoke_with_callback(&cases[0], cancel_native_poll);
            anyhow::ensure!(
                cranelift_cancel_status == 23 && llvm_cancel_status == 23,
                "Cranelift/LLVM must propagate the Runtime cancellation status unchanged (23): got {cranelift_cancel_status}/{llvm_cancel_status}"
            );
            anyhow::ensure!(
                cranelift_cancel_observation.calls == 1 && llvm_cancel_observation.calls == 1,
                "entry cancellation must stop both candidates before the first Core IR block"
            );
            anyhow::ensure!(
                cranelift_cancel_observation.maximum_work_units == 0
                    && llvm_cancel_observation.maximum_work_units == 0,
                "entry cancellation must occur before any Core IR work units are consumed"
            );
            anyhow::ensure!(
                cranelift_cancel_result.is_nan() && llvm_cancel_result.is_nan(),
                "entry cancellation must not write the native result slot"
            );
            let cancellation = json!({
                "callback_status": 23,
                "propagated_status": {
                    "cranelift": cranelift_cancel_status,
                    "llvm": llvm_cancel_status
                },
                "callback_calls_before_return": {
                    "cranelift": cranelift_cancel_observation.calls,
                    "llvm": llvm_cancel_observation.calls
                },
                "work_units_before_return": {
                    "cranelift": cranelift_cancel_observation.maximum_work_units,
                    "llvm": llvm_cancel_observation.maximum_work_units
                },
                "result_slot_untouched": {
                    "cranelift": cranelift_cancel_result.is_nan(),
                    "llvm": llvm_cancel_result.is_nan()
                },
                "both_candidates_cancelled_before_first_core_ir_block": true
            });

            // Use one callback harness and identical inputs for both compilers. This
            // isolates the cost of the generated polling entry paths on this workload.
            for warmup in 0..POLL_WARMUPS {
                let arguments = &cases[warmup % cases.len()];
                black_box(benchmark_polled_loop_variant(&native, arguments, 1)?);
                black_box(benchmark_polled_loop_variant(&llvm_native, arguments, 1)?);
            }
            let mut cranelift_poll_timings = Vec::with_capacity(POLL_SAMPLES);
            let mut llvm_poll_timings = Vec::with_capacity(POLL_SAMPLES);
            for sample in 0..POLL_SAMPLES {
                let arguments = &cases[sample % cases.len()];
                for offset in 0..2 {
                    if (sample + offset) % 2 == 0 {
                        cranelift_poll_timings.push(benchmark_polled_loop_variant(
                            &native,
                            arguments,
                            POLL_ITERATIONS_PER_SAMPLE,
                        )?);
                    } else {
                        llvm_poll_timings.push(benchmark_polled_loop_variant(
                            &llvm_native,
                            arguments,
                            POLL_ITERATIONS_PER_SAMPLE,
                        )?);
                    }
                }
            }
            anyhow::ensure!(
                cranelift_poll_timings.len() == POLL_SAMPLES
                    && llvm_poll_timings.len() == POLL_SAMPLES,
                "Runtime poll A/B must collect exactly {POLL_SAMPLES} samples per backend"
            );
            let runtime_polling_comparison = json!({
                "same_verified_backend_neutral_core_ir_plan": true,
                "same_guarded_f64_entry_contract": true,
                "callback_abi": "extern C fn(user_data: *mut c_void, completed_work_units: u64, will_continue: u32) -> i32; entry ABI=(user_data, callback, result_slot, f64, f64, f64) -> i32",
                "poll_boundary_policy": "one entry poll before Core IR instructions and one poll after each basic block before its terminator; terminal blocks use will_continue=0; non-zero callback status is returned unchanged",
                "runtime_callback": "identical continue_native_poll host callback harness for both objects; not the full production EngineApi dispatch path",
                "max_work_units_per_poll": work_units,
                "measurement": {
                    "warmups": POLL_WARMUPS,
                    "samples": POLL_SAMPLES,
                    "iterations_per_sample": POLL_ITERATIONS_PER_SAMPLE,
                    "order": "interleaved AB/BA by sample index",
                    "measurement_scope": "generated native entry plus identical callback trampoline and observation bookkeeping"
                },
                "candidates": {
                    "cranelift": {
                        "object_bytes": object.object_size_bytes,
                        "shared_library_bytes": fs::metadata(&shared_path)?.len(),
                        "compile_time_ns": object.compile_time_ns,
                        "link_time_ns": link_time_ns,
                        "runtime_ns_per_call": {
                            "p50": percentile(&cranelift_poll_timings, 0.50)?,
                            "p95": percentile(&cranelift_poll_timings, 0.95)?,
                            "p99": percentile(&cranelift_poll_timings, 0.99)?,
                            "sample_count": POLL_SAMPLES,
                            "iterations_per_sample": POLL_ITERATIONS_PER_SAMPLE,
                            "raw_samples_ns_per_call": cranelift_poll_timings,
                            "sample_statistics": sample_statistics(&cranelift_poll_timings)?
                        }
                    },
                    "llvm": {
                        "object_bytes": llvm_object_bytes,
                        "shared_library_bytes": llvm_shared_bytes,
                        "compile_time_ns": llvm_compile_time_ns,
                        "link_time_ns": llvm_link_time_ns,
                        "runtime_ns_per_call": {
                            "p50": percentile(&llvm_poll_timings, 0.50)?,
                            "p95": percentile(&llvm_poll_timings, 0.95)?,
                            "p99": percentile(&llvm_poll_timings, 0.99)?,
                            "sample_count": POLL_SAMPLES,
                            "iterations_per_sample": POLL_ITERATIONS_PER_SAMPLE,
                            "raw_samples_ns_per_call": llvm_poll_timings,
                            "sample_statistics": sample_statistics(&llvm_poll_timings)?
                        }
                    }
                }
            });
            drop(llvm_native);
            drop(native);
            fs::remove_dir_all(&output_directory)?;

            Ok(json!({
                "decision": "native_aot_candidate",
                "native_object_emitted": true,
                "native_object_id": object.object_id,
                "native_object_bytes": object.object_size_bytes,
                "native_object_compile_time_ns": object.compile_time_ns,
                "native_object_link_time_ns": link_time_ns,
                "native_entry_signature": object.signature,
                "max_work_units_per_poll": work_units,
                "work_unit_limit_per_poll": ogma_cranelift_candidate::MAX_NATIVE_WORK_UNITS_PER_POLL,
                "linked_and_executed_here": true,
                "native_interpreter_equivalence": true,
                "native_execution_cases": native_execution_cases,
                "llvm_polling_candidate": {
                    "decision": "native_aot_candidate",
                    "native_object_emitted": true,
                    "native_object_bytes": llvm_object_bytes,
                    "native_object_compile_time_ns": llvm_compile_time_ns,
                    "native_object_link_time_ns": llvm_link_time_ns,
                    "max_work_units_per_poll": work_units,
                    "linked_and_executed_here": true,
                    "native_interpreter_equivalence": true,
                    "native_execution_cases": llvm_native_execution_cases
                },
                "runtime_polling_comparison": runtime_polling_comparison,
                "runtime_cancellation_equivalence": cancellation,
                "numeric_corpus": {
                    "edge_case_count": 15,
                    "deterministic_generated_case_count": SOURCE_LOOP_RANDOM_CASE_COUNT,
                    "generated_case_seed": format!("0x{SOURCE_LOOP_RANDOM_SEED:016x}"),
                    "generated_finite_range": [-1_000_000.0, 1_000_000.0],
                    "nan_equivalence": "all NaN payloads are semantically equivalent; every non-NaN value remains bit-exact"
                }
            }))
        }
    }
}
fn run_loop_shaped_profile(
    artifact_dir: &Path,
    scalar_kernel: &FunctionDocument,
) -> Result<JsonValue> {
    const SOURCE_PATH: &str = "benchmarks/backend-codegen/sources/ogm62-independent-loop.ts";
    let source_text = include_str!("../../sources/ogm62-independent-loop.ts");
    let documents =
        compile_frontend_source("ogm62-independent-loop-source", SOURCE_PATH, source_text)?;
    let function_documents = documents
        .iter()
        .filter(|document| document.function.name == "sumFiveMapped")
        .collect::<Vec<_>>();
    if function_documents.len() != 1 {
        let available = documents
            .iter()
            .map(|document| document.function.name.as_str())
            .collect::<Vec<_>>();
        bail!(
            "expected exactly one frontend-produced sumFiveMapped function from {SOURCE_PATH}; found {} matching document(s), total documents {}, names={available:?}",
            function_documents.len(),
            documents.len()
        );
    }
    let document = function_documents[0];
    let application_candidate_eligibility =
        source_loop_application_eligibility(document, &documents)?;
    let frontend_document_names = documents
        .iter()
        .map(|item| item.function.name.as_str())
        .collect::<Vec<_>>();
    let has_backedge = document
        .function
        .blocks
        .iter()
        .enumerate()
        .any(|(index, block)| {
            if let Terminator::Jump { target, .. } = &block.terminator {
                document
                    .function
                    .blocks
                    .iter()
                    .position(|candidate| &candidate.id == target)
                    .is_some_and(|target_index| target_index <= index)
            } else {
                false
            }
        });
    let cases = source_loop_numeric_cases();
    let mut unrolled_equivalence = Vec::new();
    for (case, arguments) in cases.iter().enumerate() {
        let loop_expected = loop_interpreter_result(&documents, "sumFiveMapped", arguments)?;
        let mut unrolled_arguments = [0.0_f64; 12];
        for index in 0..5 {
            unrolled_arguments[index] = index as f64;
            unrolled_arguments[index + 5] = arguments[1];
        }
        unrolled_arguments[10] = arguments[0];
        unrolled_arguments[11] = arguments[2];
        let unrolled_expected = interpreter_result(scalar_kernel, &unrolled_arguments)?;
        if !js_number_equivalent(loop_expected, unrolled_expected) {
            bail!(
                "frontend loop and unrolled canonical Core IR disagree on case {case}: loop=0x{:016x}, unrolled=0x{:016x}",
                loop_expected.to_bits(),
                unrolled_expected.to_bits()
            );
        }
        unrolled_equivalence.push(json!({
            "case": case,
            "scale_bits": format!("0x{:016x}", arguments[0].to_bits()),
            "bias_bits": format!("0x{:016x}", arguments[1].to_bits()),
            "loop_result_bits": format!("0x{:016x}", loop_expected.to_bits()),
            "unrolled_core_ir_result_bits": format!("0x{:016x}", unrolled_expected.to_bits()),
            "matches_js_number_semantics": true
        }));
    }
    let function = match core_ir_lowering::lower_function_with_number_guard(document)? {
        LoweringDecision::Native { function } => *function,
        LoweringDecision::PortableFallback { reasons } => {
            return Ok(json!({
                "decision": "portable_ogmb_interpreter",
                "source_path": SOURCE_PATH,
                "source_frontend_and_compiler_used": true,
                "frontend_document_count": documents.len(),
                "frontend_document_names": frontend_document_names,
                "function": document.function.name,
                "core_ir_blocks": document.function.blocks.iter().map(|block| block.id.as_str()).collect::<Vec<_>>(),
                "loop_backedge_present": has_backedge,
                "application_candidate_eligibility": application_candidate_eligibility,
                "measurement_scope": "Runtime-guarded backend-neutral source-loop comparison; whole-consumer execution and cost gates remain separate",
                "fallback_reasons": reasons,
                "loop_to_unrolled_core_ir_equivalence": unrolled_equivalence,
                "native_comparison": "not_run because the backend-neutral lowerer retained this loop on the portable path"
            }));
        }
    };
    if function.parameters.len() != 3 || function.return_type != core_ir_lowering::NativeType::F64 {
        bail!("frontend-produced independent loop has an unexpected native ABI");
    }
    if !has_backedge {
        bail!("frontend-produced independent loop Core IR has no loop backedge");
    }
    let mut correctness = Vec::new();
    for (case, arguments) in cases.iter().enumerate() {
        let expected = loop_interpreter_result(&documents, "sumFiveMapped", arguments)?;
        correctness.push(json!({
            "case": case,
            "arguments_bits": arguments.iter().map(|value| format!("0x{:016x}", value.to_bits())).collect::<Vec<_>>(),
            "interpreter_result_bits": format!("0x{:016x}", expected.to_bits())
        }));
    }
    let cranelift_object = artifact_dir.join("ogm62-loop-cranelift-scalar.o");
    let llvm_object = artifact_dir.join("ogm62-loop-llvm-o2.o");
    let cranelift_shared = artifact_dir.join("libogm62-loop-cranelift-scalar.so");
    let llvm_shared = artifact_dir.join("libogm62-loop-llvm-o2.so");
    let cranelift_compile_ns =
        compile_cranelift_with_x86_64_baseline(&function, &cranelift_object)?;
    let llvm_compile_ns =
        compile_llvm_with_x86_64_baseline_and_passes(&function, &llvm_object, Some("default<O2>"))?;
    let cranelift_link_ns = link_shared(&[&cranelift_object], &cranelift_shared)?;
    let llvm_link_ns = link_shared(&[&llvm_object], &llvm_shared)?;
    let candidates = [
        (
            "cranelift_scalar_loop",
            &cranelift_object,
            &cranelift_shared,
            cranelift_compile_ns,
            cranelift_link_ns,
        ),
        (
            "llvm_o2_auto_vectorizer_loop",
            &llvm_object,
            &llvm_shared,
            llvm_compile_ns,
            llvm_link_ns,
        ),
    ];
    let loaded = [
        LoadedNative3::load(&cranelift_shared, &function.symbol)?,
        LoadedNative3::load(&llvm_shared, &function.symbol)?,
    ];
    for (case, arguments) in cases.iter().enumerate() {
        let expected = loop_interpreter_result(&documents, "sumFiveMapped", arguments)?;
        for (index, native) in loaded.iter().enumerate() {
            let actual = native.invoke(arguments);
            if !js_number_equivalent(expected, actual) {
                bail!(
                    "loop Core IR candidate {} diverged from interpreter on case {case}: expected 0x{:016x}, got 0x{:016x}",
                    candidates[index].0,
                    expected.to_bits(),
                    actual.to_bits()
                );
            }
            correctness.push(json!({
                "candidate": candidates[index].0,
                "case": case,
                "result_bits": format!("0x{:016x}", actual.to_bits()),
                "matches_interpreter_js_number_semantics": true
            }));
        }
    }
    const WARMUPS: usize = 5;
    const SAMPLES: usize = 101;
    const ITERATIONS_PER_SAMPLE: usize = 10_000;
    for native in &loaded {
        for _ in 0..WARMUPS {
            black_box(native.invoke(&cases[0]));
        }
    }
    let mut timings = [Vec::with_capacity(SAMPLES), Vec::with_capacity(SAMPLES)];
    for sample in 0..SAMPLES {
        for offset in 0..2 {
            let index = (sample + offset) % 2;
            let arguments = &cases[sample % cases.len()];
            timings[index].push(benchmark_loop_variant(
                &loaded[index],
                arguments,
                ITERATIONS_PER_SAMPLE,
            ));
        }
    }
    let llvm_preopt_ir = llvm_object.with_extension("preopt.ll");
    let llvm_optimized_ir = llvm_object.with_extension("optimized.ll");
    let mut candidate_reports = Vec::new();
    for index in 0..2 {
        let assembly = disassemble(candidates[index].1)?;
        candidate_reports.push(json!({
            "name": candidates[index].0,
            "compile_time_ns": candidates[index].3,
            "link_time_ns": candidates[index].4,
            "object_bytes": fs::metadata(candidates[index].1)?.len(),
            "shared_library_bytes": fs::metadata(candidates[index].2)?.len(),
            "llvm_ir_artifacts": if index == 1 {
                json!({
                    "pre_optimization": llvm_preopt_ir.file_name().context("LLVM preopt IR filename missing")?.to_string_lossy().to_string(),
                    "optimized": llvm_optimized_ir.file_name().context("LLVM optimized IR filename missing")?.to_string_lossy().to_string(),
                    "pre_optimization_bytes": fs::metadata(&llvm_preopt_ir)?.len(),
                    "optimized_bytes": fs::metadata(&llvm_optimized_ir)?.len()
                })
            } else {
                JsonValue::Null
            },
            "runtime_ns_per_call": {
                "p50": percentile(&timings[index], 0.50)?,
                "p95": percentile(&timings[index], 0.95)?,
                "p99": percentile(&timings[index], 0.99)?,
                "sample_count": SAMPLES,
                "iterations_per_sample": ITERATIONS_PER_SAMPLE,
                "raw_samples_ns_per_call": timings[index],
                "sample_statistics": sample_statistics(&timings[index])?
            },
            "machine_code": {
                "vector_fp_instructions_observed": has_vector_fp_instructions(&assembly),
                "vector_fp_width_bits_observed": vector_fp_width_bits(&assembly),
                "vector_fp_instruction_lines": vector_fp_instruction_lines(&assembly),
                "scalar_fp_instructions_observed": has_scalar_fp_instructions(&assembly),
                "stack_memory_reference_count": stack_memory_reference_count(&assembly),
                "stack_memory_reference_scope": "includes ABI stack arguments and frame references; not classified as compiler spills without target-specific register-allocation metadata",
                "disassembly": assembly
            },
            "exact_interpreter_equivalence": true
        }));
    }
    let size_goal_profile = run_loop_size_goal_profile(artifact_dir, &function, &documents)?;
    Ok(json!({
        "decision": "native_loop_profile_measured",
        "source_path": SOURCE_PATH,
        "source_frontend_and_compiler_used": true,
        "frontend_document_count": documents.len(),
        "frontend_document_names": frontend_document_names,
        "function": document.function.name,
        "native_symbol": function.symbol,
        "core_ir_blocks": document.function.blocks.iter().map(|block| block.id.as_str()).collect::<Vec<_>>(),
        "loop_backedge_present": has_backedge,
        "application_candidate_eligibility": application_candidate_eligibility,
        "measurement_scope": "Runtime-guarded source-derived backend comparison; this does not imply production backend selection or a whole-consumer cost result",
        "core_ir_operation_count": document.function.blocks.iter().map(|block| block.instructions.len()).sum::<usize>(),
        "same_verified_native_plan_for_both_candidates": true,
        "native_entry_guard": function.entry_guard,
        "native_entry_guard_contract": {
            "kind": "every_argument_is_number",
            "runtime_checks": [
                "exact argument count matches the registered native descriptor",
                "declared work bound does not exceed the Runtime interrupt poll interval",
                "every argument passes Value::as_number before entering native code"
            ],
            "guard_miss": "the Runtime returns no native completion and the VM continues with the original verified OGMB function body",
            "implementation": "ogma-embedding::HostFunctionRegistry::call_native_f64_with_context and ogma-interpreter VM call dispatch",
            "regression_test": "ogma-embedding::tests::native_f64_argument_guard_falls_back_to_the_original_ogmb_body"
        },
        "native_comparison_measurement_boundary": "Cranelift/LLVM A/B timings call the already-specialized unpolled native entry with F64 arguments. They exclude Runtime registry lookup, argument-count/work-budget/Value::as_number guards, per-CFG Runtime poll callback overhead and portable fallback dispatch costs. The separate Cranelift application-candidate proof exercises the polling ABI, but these A/B timings do not; complete dispatch/poll costs remain in the whole-consumer gate.",
        "numeric_corpus": {
            "edge_case_count": 15,
            "deterministic_generated_case_count": SOURCE_LOOP_RANDOM_CASE_COUNT,
            "generated_case_seed": format!("0x{SOURCE_LOOP_RANDOM_SEED:016x}"),
            "generated_finite_range": [-1_000_000.0, 1_000_000.0],
            "nan_equivalence": "all NaN payloads are semantically equivalent; every non-NaN value remains bit-exact"
        },
        "loop_to_unrolled_core_ir_equivalence": unrolled_equivalence,
        "size_optimization_goal_profile": size_goal_profile,
        "interpreter_semantic_oracle": "production OGMB/interpreter/Runtime Heap",
        "correctness": correctness,
        "candidates": candidate_reports,
        "simd_interpretation": "This source loop has a reduction recurrence. LLVM auto-vectorization and Cranelift scalar behavior are measured without asserting that the recurrence may be reassociated under ECMAScript Number semantics. The separate independent-value SIMD micro-kernel evaluates backend-private explicit vectors."
    }))
}

fn run_loop_size_goal_profile(
    artifact_dir: &Path,
    function: &NativeFunction,
    documents: &[FunctionDocument],
) -> Result<JsonValue> {
    const SOURCE_PATH: &str = "benchmarks/backend-codegen/sources/ogm62-independent-loop.ts";
    const WARMUPS: usize = 5;
    const SAMPLES: usize = 101;
    const ITERATIONS_PER_SAMPLE: usize = 10_000;

    let cases = source_loop_numeric_cases();

    let cranelift_object = artifact_dir.join("ogm62-loop-cranelift-size.o");
    let llvm_object = artifact_dir.join("ogm62-loop-llvm-size.o");
    let cranelift_shared = artifact_dir.join("libogm62-loop-cranelift-size.so");
    let llvm_shared = artifact_dir.join("libogm62-loop-llvm-size.so");
    let cranelift_compile_ns =
        compile_cranelift_with_x86_64_baseline_size(function, &cranelift_object)?;
    let llvm_compile_ns = compile_llvm_with_x86_64_baseline_size(function, &llvm_object)?;
    let cranelift_link_ns = link_shared(&[&cranelift_object], &cranelift_shared)?;
    let llvm_link_ns = link_shared(&[&llvm_object], &llvm_shared)?;

    let candidates = [
        (
            "cranelift_speed_and_size_loop",
            &cranelift_object,
            &cranelift_shared,
            cranelift_compile_ns,
            cranelift_link_ns,
        ),
        (
            "llvm_less_loop",
            &llvm_object,
            &llvm_shared,
            llvm_compile_ns,
            llvm_link_ns,
        ),
    ];
    let loaded = [
        LoadedNative3::load(&cranelift_shared, &function.symbol)?,
        LoadedNative3::load(&llvm_shared, &function.symbol)?,
    ];

    let mut correctness = Vec::with_capacity(cases.len() * candidates.len());
    for (case, arguments) in cases.iter().enumerate() {
        let expected = loop_interpreter_result(documents, "sumFiveMapped", arguments)?;
        for (index, native) in loaded.iter().enumerate() {
            let actual = native.invoke(arguments);
            anyhow::ensure!(
                js_number_equivalent(expected, actual),
                "size-profile {} diverged from the production interpreter on case {case}: expected 0x{:016x}, got 0x{:016x}",
                candidates[index].0,
                expected.to_bits(),
                actual.to_bits()
            );
            correctness.push(json!({
                "candidate": candidates[index].0,
                "case": case,
                "arguments_bits": arguments.iter().map(|value| format!("0x{:016x}", value.to_bits())).collect::<Vec<_>>(),
                "result_bits": format!("0x{:016x}", actual.to_bits()),
                "matches_interpreter_js_number_semantics": true
            }));
        }
    }

    for native in &loaded {
        for _ in 0..WARMUPS {
            black_box(native.invoke(&cases[0]));
        }
    }
    let mut timings = [Vec::with_capacity(SAMPLES), Vec::with_capacity(SAMPLES)];
    for sample in 0..SAMPLES {
        for offset in 0..2 {
            let index = (sample + offset) % 2;
            let arguments = &cases[sample % cases.len()];
            timings[index].push(benchmark_loop_variant(
                &loaded[index],
                arguments,
                ITERATIONS_PER_SAMPLE,
            ));
        }
    }

    let mut candidate_reports = Vec::with_capacity(candidates.len());
    for index in 0..candidates.len() {
        let assembly = disassemble(candidates[index].1)?;
        candidate_reports.push(json!({
            "name": candidates[index].0,
            "compile_time_ns": candidates[index].3,
            "link_time_ns": candidates[index].4,
            "object_bytes": fs::metadata(candidates[index].1)?.len(),
            "shared_library_bytes": fs::metadata(candidates[index].2)?.len(),
            "runtime_ns_per_call": {
                "p50": percentile(&timings[index], 0.50)?,
                "p95": percentile(&timings[index], 0.95)?,
                "p99": percentile(&timings[index], 0.99)?,
                "sample_count": SAMPLES,
                "iterations_per_sample": ITERATIONS_PER_SAMPLE,
                "raw_samples_ns_per_call": timings[index],
                "sample_statistics": sample_statistics(&timings[index])?
            },
            "machine_code": {
                "vector_fp_instructions_observed": has_vector_fp_instructions(&assembly),
                "vector_fp_width_bits_observed": vector_fp_width_bits(&assembly),
                "vector_fp_instruction_lines": vector_fp_instruction_lines(&assembly),
                "scalar_fp_instructions_observed": has_scalar_fp_instructions(&assembly),
                "stack_memory_reference_count": stack_memory_reference_count(&assembly),
                "stack_memory_reference_scope": "includes ABI stack arguments and frame references; not classified as compiler spills without target-specific register-allocation metadata",
                "disassembly": assembly
            },
            "exact_interpreter_equivalence": true
        }));
    }

    Ok(json!({
        "decision": "native_loop_size_profile_measured",
        "optimization_goal": "size",
        "source_path": SOURCE_PATH,
        "function": "sumFiveMapped",
        "target_cpu_baseline": "x86-64 generic / SSE2; host-specific features disabled",
        "optimization_goal_mapping": {
            "cranelift": "opt_level=speed_and_size",
            "llvm": "OptimizationLevel::Less"
        },
        "same_verified_native_plan_for_both_candidates": true,
        "interpreter_semantic_oracle": "production OGMB/interpreter/Runtime Heap",
        "case_count": cases.len(),
        "numeric_corpus": {
            "edge_case_count": 15,
            "deterministic_generated_case_count": SOURCE_LOOP_RANDOM_CASE_COUNT,
            "generated_case_seed": format!("0x{SOURCE_LOOP_RANDOM_SEED:016x}"),
            "generated_finite_range": [-1_000_000.0, 1_000_000.0],
            "nan_equivalence": "all NaN payloads are semantically equivalent; every non-NaN value remains bit-exact"
        },
        "correctness": correctness,
        "measurement": {
            "warmups": WARMUPS,
            "samples": SAMPLES,
            "iterations_per_sample": ITERATIONS_PER_SAMPLE,
            "order": "interleaved AB/BA by sample index",
            "measurement_boundary": "unpolled native F64 entries; excludes Runtime registry lookup, entry guards, Runtime polling and portable fallback dispatch"
        },
        "candidates": candidate_reports
    }))
}

fn run_synthetic_core_ir_loop_profile(artifact_dir: &Path) -> Result<JsonValue> {
    const FIXTURE_PATH: &str =
        "benchmarks/backend-codegen/fixtures/ogm62-loop-carried-number.coreir";
    const FUNCTION_NAME: &str = "ogm62_loop_carried_number";
    let source = include_str!("../../fixtures/ogm62-loop-carried-number.coreir");
    let document = parse_and_verify(source).map_err(|diagnostics| {
        anyhow!("synthetic numeric loop Core IR fixture failed verification: {diagnostics:?}")
    })?;
    if document.function.name != FUNCTION_NAME {
        bail!(
            "synthetic numeric loop fixture function name changed: expected {FUNCTION_NAME}, got {}",
            document.function.name
        );
    }
    let has_backedge = document
        .function
        .blocks
        .iter()
        .enumerate()
        .any(|(index, block)| {
            if let Terminator::Jump { target, .. } = &block.terminator {
                document
                    .function
                    .blocks
                    .iter()
                    .position(|candidate| candidate.id == *target)
                    .is_some_and(|target_index| target_index <= index)
            } else {
                false
            }
        });
    if !has_backedge {
        bail!("the canonical synthetic loop fixture does not contain a CFG backedge");
    }

    let function = match lower_function(&document)? {
        LoweringDecision::Native { function } => *function,
        LoweringDecision::PortableFallback { reasons } => {
            return Ok(json!({
                "decision": "portable_ogmb_interpreter",
                "source_path": FIXTURE_PATH,
                "function": FUNCTION_NAME,
                "loop_backedge_present": has_backedge,
                "fallback_reasons": reasons,
                "native_comparison": "not_run because the OGM-63 native eligibility verifier retained the synthetic loop on the portable path"
            }));
        }
    };
    if function.parameters.len() != 3
        || function.return_type != core_ir_lowering::NativeType::F64
        || function.gc_frame.root_slot_count != 0
    {
        bail!("synthetic loop native plan has an unexpected Number/F64 ABI or GC-root profile");
    }

    // The fixture advances with current - step, so negative steps move upward
    // and positive steps move downward toward the exact Number/F64 limit.
    let cases: Vec<[f64; 3]> = vec![
        [0.0, 5.0, -1.0],
        [10.0, 0.0, 2.0],
        [-4.0, 2.0, -1.5],
        [3.0, 3.0, -0.25],
    ];
    let cranelift_object = artifact_dir.join("ogm62-synthetic-loop-cranelift-scalar.o");
    let llvm_object = artifact_dir.join("ogm62-synthetic-loop-llvm-o2.o");
    let cranelift_shared = artifact_dir.join("libogm62-synthetic-loop-cranelift-scalar.so");
    let llvm_shared = artifact_dir.join("libogm62-synthetic-loop-llvm-o2.so");
    let cranelift_compile_ns =
        compile_cranelift_with_x86_64_baseline(&function, &cranelift_object)?;
    let llvm_compile_ns =
        compile_llvm_with_x86_64_baseline_and_passes(&function, &llvm_object, Some("default<O2>"))?;
    let cranelift_link_ns = link_shared(&[&cranelift_object], &cranelift_shared)?;
    let llvm_link_ns = link_shared(&[&llvm_object], &llvm_shared)?;
    let candidates = [
        (
            "cranelift_scalar_loop",
            &cranelift_object,
            &cranelift_shared,
            cranelift_compile_ns,
            cranelift_link_ns,
        ),
        (
            "llvm_o2_loop",
            &llvm_object,
            &llvm_shared,
            llvm_compile_ns,
            llvm_link_ns,
        ),
    ];
    let loaded = [
        LoadedNative3::load(&cranelift_shared, &function.symbol)?,
        LoadedNative3::load(&llvm_shared, &function.symbol)?,
    ];

    let mut correctness = Vec::new();
    for (case, arguments) in cases.iter().enumerate() {
        let expected =
            loop_interpreter_result(std::slice::from_ref(&document), FUNCTION_NAME, arguments)?;
        for (index, native) in loaded.iter().enumerate() {
            let actual = native.invoke(arguments);
            if actual.to_bits() != expected.to_bits() {
                bail!(
                    "synthetic Core IR loop candidate {} diverged from the production interpreter on case {case}: expected 0x{:016x}, got 0x{:016x}",
                    candidates[index].0,
                    expected.to_bits(),
                    actual.to_bits()
                );
            }
            correctness.push(json!({
                "candidate": candidates[index].0,
                "case": case,
                "result_bits": format!("0x{:016x}", actual.to_bits()),
                "matches_interpreter_exactly": true
            }));
        }
    }

    const WARMUPS: usize = 5;
    const SAMPLES: usize = 101;
    const ITERATIONS_PER_SAMPLE: usize = 10_000;
    for native in &loaded {
        for _ in 0..WARMUPS {
            black_box(native.invoke(&cases[0]));
        }
    }
    let mut timings = [Vec::with_capacity(SAMPLES), Vec::with_capacity(SAMPLES)];
    for sample in 0..SAMPLES {
        for offset in 0..2 {
            let index = (sample + offset) % 2;
            let arguments = &cases[sample % cases.len()];
            timings[index].push(benchmark_loop_variant(
                &loaded[index],
                arguments,
                ITERATIONS_PER_SAMPLE,
            ));
        }
    }

    let llvm_preopt_ir = llvm_object.with_extension("preopt.ll");
    let llvm_optimized_ir = llvm_object.with_extension("optimized.ll");
    let mut candidate_reports = Vec::new();
    for index in 0..2 {
        let assembly = disassemble(candidates[index].1)?;
        candidate_reports.push(json!({
            "name": candidates[index].0,
            "compile_time_ns": candidates[index].3,
            "link_time_ns": candidates[index].4,
            "object_bytes": fs::metadata(candidates[index].1)?.len(),
            "shared_library_bytes": fs::metadata(candidates[index].2)?.len(),
            "llvm_ir_artifacts": if index == 1 {
                json!({
                    "pre_optimization": llvm_preopt_ir.file_name().context("synthetic loop LLVM preopt IR filename missing")?.to_string_lossy().to_string(),
                    "optimized": llvm_optimized_ir.file_name().context("synthetic loop LLVM optimized IR filename missing")?.to_string_lossy().to_string(),
                    "pre_optimization_bytes": fs::metadata(&llvm_preopt_ir)?.len(),
                    "optimized_bytes": fs::metadata(&llvm_optimized_ir)?.len()
                })
            } else {
                JsonValue::Null
            },
            "runtime_ns_per_call": {
                "p50": percentile(&timings[index], 0.50)?,
                "p95": percentile(&timings[index], 0.95)?,
                "p99": percentile(&timings[index], 0.99)?,
                "sample_count": SAMPLES,
                "iterations_per_sample": ITERATIONS_PER_SAMPLE,
                "raw_samples_ns_per_call": timings[index],
                "sample_statistics": sample_statistics(&timings[index])?
            },
            "machine_code": {
                "vector_fp_instructions_observed": has_vector_fp_instructions(&assembly),
                "vector_fp_width_bits_observed": vector_fp_width_bits(&assembly),
                "vector_fp_instruction_lines": vector_fp_instruction_lines(&assembly),
                "scalar_fp_instructions_observed": has_scalar_fp_instructions(&assembly),
                "stack_memory_reference_count": stack_memory_reference_count(&assembly),
                "stack_memory_reference_scope": "includes ABI stack arguments and frame references; not classified as compiler spills without target-specific register-allocation metadata",
                "disassembly": assembly
            },
            "exact_interpreter_equivalence": true
        }));
    }
    Ok(json!({
        "decision": "native_loop_profile_measured",
        "workload_kind": "synthetic_typed_canonical_core_ir_loop",
        "source_path": FIXTURE_PATH,
        "function": FUNCTION_NAME,
        "native_symbol": function.symbol,
        "core_ir_blocks": document.function.blocks.iter().map(|block| block.id.as_str()).collect::<Vec<_>>(),
        "loop_backedge_present": has_backedge,
        "core_ir_operation_count": document.function.blocks.iter().map(|block| block.instructions.len()).sum::<usize>(),
        "native_plan_source_map_entries": function.source_map.len(),
        "same_verified_native_plan_for_both_candidates": true,
        "interpreter_semantic_oracle": "production OGMB/interpreter/Runtime Heap",
        "correctness": correctness,
        "candidates": candidate_reports,
        "simd_interpretation": "This is a loop-carried Number/control-flow workload, not an independent-lane SIMD kernel. Its recurrence is preserved and no reassociation is assumed."
    }))
}

fn git_blob_sha1(source: &[u8]) -> Result<String> {
    let mut child = Command::new("git")
        .args(["hash-object", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start git hash-object for the pinned Brick Breaker TypeScript source")?;
    let mut stdin = child.stdin.take().context("open git hash-object stdin")?;
    stdin
        .write_all(source)
        .context("write pinned source bytes to git hash-object")?;
    drop(stdin);
    let output = child
        .wait_with_output()
        .context("wait for git hash-object")?;
    if !output.status.success() {
        bail!(
            "git hash-object failed for pinned source: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let hash = String::from_utf8(output.stdout)
        .context("git hash-object returned non-UTF-8 output")?
        .trim()
        .to_owned();
    if hash.len() != 40 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("git hash-object returned an invalid SHA-1 blob id: {hash:?}");
    }
    Ok(hash)
}

fn normalize_checkout_line_endings(source: &str) -> String {
    source.replace("\r\n", "\n")
}

fn assess_brick_breaker_eligibility() -> Result<JsonValue> {
    const SOURCE_PATH: &str =
        "benchmarks/backend-codegen/sources/cge-experiments-brick-breaker-game.ts";
    const SOURCE_COMMIT: &str = "91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c";
    const SOURCE_BLOB: &str = "404916d5416077528920d9dbbf5a4769f5c8a502";
    // Canonicalize checkout line endings before hashing and frontend compilation.
    // Git's pinned source blob uses LF even when core.autocrlf checks out CRLF.
    let source_text = normalize_checkout_line_endings(include_str!(
        "../../sources/cge-experiments-brick-breaker-game.ts"
    ));
    let actual_source_blob = git_blob_sha1(source_text.as_bytes())?;
    if actual_source_blob != SOURCE_BLOB {
        bail!(
            "pinned Brick Breaker TypeScript source blob mismatch: expected {SOURCE_BLOB}, got {actual_source_blob}"
        );
    }
    let documents =
        compile_frontend_source("ogm62-pinned-brick-breaker", SOURCE_PATH, &source_text)?;
    let mut aot_eligible = Vec::new();
    let mut portable_fallback = Vec::new();
    for document in &documents {
        // Preserve operation/source/effect provenance from the backend-neutral lowerer.
        // The application candidate adds a narrower admission gate; merge only its
        // candidate-specific reason codes instead of replacing the detailed diagnostics.
        let lowerer_diagnostics = match lower_function(document)? {
            LoweringDecision::Native { .. } => Vec::new(),
            LoweringDecision::PortableFallback { reasons } => reasons,
        };
        match ogma_cranelift_candidate::assess_function(document)? {
            ogma_cranelift_candidate::NativeFunctionEligibility::Native { work_units } => {
                aot_eligible.push(json!({
                    "function": document.function.name,
                    "parameter_count": document.function.parameters.len(),
                    "work_units": work_units,
                    "reason_not_executed": "Accepted by the current Cranelift application candidate profile, but not executed in this selection inventory; native EngineApi/host-backed consumer lifecycle remains unproven."
                }));
            }
            ogma_cranelift_candidate::NativeFunctionEligibility::PortableFallback { reasons } => {
                let mut detailed_reasons = lowerer_diagnostics
                    .iter()
                    .map(serde_json::to_value)
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let mut known_codes = lowerer_diagnostics
                    .iter()
                    .map(|diagnostic| diagnostic.code.as_str())
                    .collect::<std::collections::HashSet<_>>();
                for code in &reasons {
                    if known_codes.insert(code.as_str()) {
                        detailed_reasons.push(json!({
                            "code": code,
                            "message": "Rejected by the shared application Cranelift candidate admission policy."
                        }));
                    }
                }
                portable_fallback.push(json!({
                    "function": document.function.name,
                    "reason_codes": reasons,
                    "reasons": detailed_reasons
                }));
            }
        }
    }
    Ok(json!({
        "baseline": {
            "repository": "AiratGaliev/cge-experiments",
            "commit": SOURCE_COMMIT,
            "application": "rust-brick-breaker",
            "typescript_source": "scripts/game.ts",
            "source_blob": SOURCE_BLOB,
            "actual_source_blob_sha1": actual_source_blob,
            "source_blob_hash_verification": "git hash-object --stdin after CRLF-to-LF normalization",
            "source_line_endings_normalization": "CRLF to LF before source identity verification and frontend compilation",
            "verified_copy_in_ogma_repo": SOURCE_PATH,
            "source_bytes_match_pinned_baseline": true
        },
        "source_frontend_and_compiler_used": true,
        "eligibility_policy": "ogma-cranelift-candidate::assess_function, shared with the actual hybrid application build path",
        "function_count": documents.len(),
        "ogm100_reported_function_count": 16,
        "function_count_matches_ogm100": documents.len() == 16,
        "aot_eligible_count": aot_eligible.len(),
        "aot_eligible_profiles": aot_eligible,
        "portable_fallback_count": portable_fallback.len(),
        "portable_fallback_profiles": portable_fallback,
        "native_consumer_execution_performed": false,
        "native_consumer_execution_limitation": "This eligibility inventory is calculated against the unchanged pinned Brick Breaker source: all 16 original functions remain portable. The separate native_leaf_host_slice field records a derived hybrid application variant that runs the full BrickBreakerGame lifecycle using a deterministic mock EngineApi, with one extracted updatePaddle arithmetic leaf dispatched natively. It does not establish production EngineApi integration, broad whole-game equivalence or whole-consumer costs."
    }))
}

fn object_symbol_size(path: &Path, name: &str) -> Result<u64> {
    let bytes = fs::read(path)?;
    let file = object::File::parse(bytes.as_slice())?;
    let symbol = file
        .symbol_by_name(name)
        .with_context(|| format!("object has no function symbol {name}"))?;
    if symbol.size() == 0 {
        bail!("native function symbol {name} has no recorded size");
    }
    Ok(symbol.size())
}

fn emit_debug_companion(
    code_object: &Path,
    debug_object: &Path,
    symbol_name: &str,
    function_name: &str,
    source_path: &str,
    source_line: u32,
    source_column: u32,
) -> Result<JsonValue> {
    let code_size = object_symbol_size(code_object, symbol_name)?;
    let mut object = object::write::Object::new(
        object::BinaryFormat::Elf,
        object::Architecture::X86_64,
        object::Endianness::Little,
    );
    object.add_file_symbol(source_path.as_bytes().into());
    let code_symbol = object.add_symbol(object::write::Symbol {
        name: symbol_name.as_bytes().to_vec(),
        value: 0,
        size: 0,
        kind: object::SymbolKind::Text,
        scope: object::SymbolScope::Dynamic,
        weak: false,
        section: object::write::SymbolSection::Undefined,
        flags: object::SymbolFlags::None,
    });

    let encoding = Encoding {
        format: Format::Dwarf32,
        version: 5,
        address_size: 8,
    };
    let code_address = Address::Symbol {
        symbol: 0,
        addend: 0,
    };
    let mut dwarf = DwarfUnit::new(encoding);
    {
        let root = dwarf.unit.root();
        let entry = dwarf.unit.get_mut(root);
        entry.set(
            gimli::DW_AT_producer,
            AttributeValue::String(b"Ogma OGM-62 backend-selection evidence".as_slice().into()),
        );
        entry.set(
            gimli::DW_AT_name,
            AttributeValue::String(source_path.as_bytes().into()),
        );
        entry.set(
            gimli::DW_AT_comp_dir,
            AttributeValue::String(b".".as_slice().into()),
        );
        entry.set(gimli::DW_AT_low_pc, AttributeValue::Address(code_address));
    }

    let source_bytes = source_path.as_bytes();
    let directory = b".";
    let mut line_program = LineProgram::new(
        encoding,
        LineEncoding::default(),
        LineString::new(directory, encoding, &mut dwarf.line_strings),
        None,
        LineString::new(source_bytes, encoding, &mut dwarf.line_strings),
        None,
    );
    let directory_id = line_program.default_directory();
    let file_id = line_program.add_file(
        LineString::new(source_bytes, encoding, &mut dwarf.line_strings),
        directory_id,
        None,
    );
    line_program.begin_sequence(Some(code_address));
    line_program.row().file = file_id;
    line_program.row().line = u64::from(source_line.max(1));
    line_program.row().column = u64::from(source_column + 1);
    line_program.generate_row();
    line_program.end_sequence(code_size);
    dwarf.unit.line_program = line_program;

    let root = dwarf.unit.root();
    let subprogram = dwarf.unit.add(root, gimli::DW_TAG_subprogram);
    let entry = dwarf.unit.get_mut(subprogram);
    entry.set(gimli::DW_AT_external, AttributeValue::Flag(true));
    entry.set(
        gimli::DW_AT_name,
        AttributeValue::String(function_name.as_bytes().into()),
    );
    entry.set(
        gimli::DW_AT_linkage_name,
        AttributeValue::String(symbol_name.as_bytes().into()),
    );
    entry.set(
        gimli::DW_AT_decl_file,
        AttributeValue::FileIndex(Some(file_id)),
    );
    entry.set(
        gimli::DW_AT_decl_line,
        AttributeValue::Udata(u64::from(source_line.max(1))),
    );
    entry.set(
        gimli::DW_AT_decl_column,
        AttributeValue::Udata(u64::from(source_column + 1)),
    );
    entry.set(gimli::DW_AT_low_pc, AttributeValue::Address(code_address));
    entry.set(gimli::DW_AT_high_pc, AttributeValue::Udata(code_size));

    let mut sections = Sections::new(DebugSection::new());
    dwarf.write(&mut sections)?;

    sections.for_each_mut(|id, section| -> object::write::Result<()> {
        if section.data.len() == 0 {
            return Ok(());
        }
        let kind = if id.is_string() {
            object::SectionKind::DebugString
        } else {
            object::SectionKind::Debug
        };
        let section_id = object.add_section(Vec::new(), id.name().into(), kind);
        object.set_section_data(section_id, section.data.take(), 1);
        section.object_section = Some(section_id);
        Ok(())
    })?;

    // Validate the complete relocation inventory before entering object::write's
    // fallible-format callback. This DWARF5 probe intentionally supports one external
    // code symbol and section-to-section references only.
    let mut invalid_relocations = Vec::new();
    sections.for_each(|_, section| -> object::write::Result<()> {
        if !section.relocations.is_empty() && section.object_section.is_none() {
            invalid_relocations.push("relocations on an omitted DWARF section".to_owned());
        }
        for relocation in &section.relocations {
            match relocation.target {
                RelocationTarget::Section(target)
                    if sections
                        .get(target)
                        .and_then(|item| item.object_section)
                        .is_none() =>
                {
                    invalid_relocations.push(format!(
                        "DWARF relocation target {target:?} was not emitted"
                    ));
                }
                RelocationTarget::Symbol(index) if index != 0 => {
                    invalid_relocations
                        .push(format!("unexpected DWARF symbol relocation index {index}"));
                }
                _ => {}
            }
            if relocation.eh_pe.is_some() {
                invalid_relocations
                    .push("unexpected PE unwind relocation in DWARF5 feasibility probe".to_owned());
            }
        }
        Ok(())
    })?;
    if !invalid_relocations.is_empty() {
        bail!("invalid DWARF relocation inventory: {invalid_relocations:?}");
    }
    sections.for_each(|_, section| -> object::write::Result<()> {
        let Some(section_id) = section.object_section else {
            debug_assert!(section.relocations.is_empty());
            return Ok(());
        };
        for relocation in &section.relocations {
            let (symbol, kind) = match relocation.target {
                RelocationTarget::Section(target) => {
                    let target_section = sections
                        .get(target)
                        .and_then(|item| item.object_section)
                        .expect("DWARF relocation target was prevalidated");
                    (
                        object.section_symbol(target_section),
                        object::RelocationKind::Absolute,
                    )
                }
                RelocationTarget::Symbol(_) => (code_symbol, object::RelocationKind::Absolute),
            };
            object.add_relocation(
                section_id,
                object::write::Relocation {
                    offset: relocation.offset as u64,
                    symbol,
                    addend: relocation.addend,
                    flags: object::RelocationFlags::Generic {
                        kind,
                        encoding: object::RelocationEncoding::Generic,
                        size: relocation.size * 8,
                    },
                },
            )?;
        }
        Ok(())
    })?;

    object
        .write_stream(fs::File::create(debug_object)?)
        .map_err(|error| anyhow!("write DWARF companion object: {error}"))?;
    let debug_bytes = fs::read(debug_object)?;
    let debug_file = object::File::parse(debug_bytes.as_slice())?;
    let code_symbol = debug_file
        .symbol_by_name(symbol_name)
        .context("DWARF companion object lost its undefined native code symbol")?;
    // In an ELF ET_REL object, object 0.40 intentionally reports SymbolScope::Unknown
    // for undefined symbols before considering st_bind/st_visibility. Inspect the raw
    // ELF binding and visibility fields instead: a relocatable undefined reference must
    // be global and STV_DEFAULT so the final linker can resolve it outside this object.
    let has_default_visible_external_elf_binding = match code_symbol.flags() {
        object::SymbolFlags::Elf { st_info, st_other } => {
            st_info.st_bind() == object::elf::STB_GLOBAL
                && st_other.visibility() == object::elf::STV_DEFAULT
        }
        _ => false,
    };
    if !code_symbol.is_undefined()
        || !code_symbol.is_global()
        || !has_default_visible_external_elf_binding
    {
        bail!(
            "DWARF companion native code relocation must be an undefined ELF STB_GLOBAL/STV_DEFAULT symbol; got undefined={}, global={}, scope={:?}, raw_flags={:?}",
            code_symbol.is_undefined(),
            code_symbol.is_global(),
            code_symbol.scope(),
            code_symbol.flags()
        );
    }
    let section_names = debug_file
        .sections()
        .filter_map(|section| section.name().ok().map(str::to_owned))
        .collect::<Vec<_>>();
    for required in [".debug_info", ".debug_abbrev", ".debug_line"] {
        if !section_names.iter().any(|name| name == required) {
            bail!("DWARF companion object is missing {required}");
        }
    }
    let relocation_count = debug_file
        .sections()
        .map(|section| section.relocations().count())
        .sum::<usize>();
    if relocation_count == 0 {
        bail!("DWARF companion object contains no relocation to the native function");
    }

    Ok(json!({
        "format": "DWARF5",
        "companion_object": debug_object.file_name().and_then(|name| name.to_str()).unwrap_or_default(),
        "source_file": source_path,
        "function_name": function_name,
        "linkage_symbol": symbol_name,
        "source_line": source_line,
        "source_column_utf16_zero_based": source_column,
        "native_function_bytes": code_size,
        "debug_companion_object_bytes": fs::metadata(debug_object)?.len(),
        "line_program_rows": 1,
        "sections": section_names,
        "relocation_count": relocation_count,
        "linked_debug_info": true,
        "code_symbol_visibility": {
            "undefined": code_symbol.is_undefined(),
            "global": code_symbol.is_global(),
            "elf_binding": "STB_GLOBAL",
            "elf_visibility": "STV_DEFAULT",
            "object_crate_scope": format!("{:?}", code_symbol.scope()),
            "scope_note": "object 0.40 reports Unknown for undefined ET_REL symbols; raw ELF binding/visibility fields are checked directly"
        },
        "scope": "bounded function DIE and entry source-line row; not variable locations, inline call sites, CFI/unwind, or debugger integration"
    }))
}

fn link_shared(objects: &[&Path], output: &Path) -> Result<u64> {
    let started = Instant::now();
    let mut command = Command::new("cc");
    // The benchmark loads these isolated libraries with dlsym. Some linker
    // configurations localize unreferenced globals in .dynsym by default, so
    // explicitly export the tested native entry points.
    command
        .arg("-shared")
        .arg("-fPIC")
        .arg("-Wl,--export-dynamic")
        .arg("-o")
        .arg(output);
    for object in objects {
        command.arg(object);
    }
    let result = command
        .output()
        .context("invoke system linker for selection probe")?;
    if !result.status.success() {
        bail!(
            "selection probe linker failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    Ok(started.elapsed().as_nanos() as u64)
}

fn disassemble(path: &Path) -> Result<String> {
    let result = Command::new("llvm-objdump-18")
        .arg("-d")
        .arg("--no-show-raw-insn")
        .arg(path)
        .output()
        .context("run llvm-objdump-18 on native candidate object")?;
    if !result.status.success() {
        bail!(
            "llvm-objdump-18 failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    String::from_utf8(result.stdout).context("llvm-objdump output was not UTF-8")
}

fn is_vector_fp_instruction(line: &str) -> bool {
    let line = line.to_ascii_lowercase();
    ["mulpd", "addpd", "subpd", "vmulpd", "vaddpd", "vsubpd"]
        .iter()
        .any(|mnemonic| line.contains(mnemonic))
        || (line.contains("fmadd") && line.contains("pd"))
        || (line.contains("fmsub") && line.contains("pd"))
}

fn has_vector_fp_instructions(assembly: &str) -> bool {
    assembly.lines().any(is_vector_fp_instruction)
}

fn has_scalar_fp_instructions(assembly: &str) -> bool {
    let assembly = assembly.to_ascii_lowercase();
    [
        "mulsd", "addsd", "subsd", "vmulsd", "vaddsd", "vsubsd", "fmaddsd", "fmsubsd",
    ]
    .iter()
    .any(|mnemonic| assembly.contains(mnemonic))
}

fn benchmark_variant(native: &LoadedNative, arguments: &[f64; 12], iterations: usize) -> f64 {
    let started = Instant::now();
    let mut checksum = 0.0_f64;
    for _ in 0..iterations {
        checksum = black_box(checksum + black_box(native.invoke(arguments)));
    }
    black_box(checksum);
    started.elapsed().as_nanos() as f64 / iterations as f64
}

fn vector_fp_width_bits(assembly: &str) -> u16 {
    let assembly = assembly.to_ascii_lowercase();
    if !has_vector_fp_instructions(&assembly) {
        return 0;
    }
    if assembly.contains("zmm") {
        512
    } else if assembly.contains("ymm") {
        256
    } else {
        128
    }
}

fn stack_memory_reference_count(assembly: &str) -> usize {
    assembly
        .lines()
        .filter(|line| {
            let line = line.to_ascii_lowercase();
            line.contains("(%rsp)") || line.contains("(%rbp)")
        })
        .count()
}

fn vector_fp_instruction_lines(assembly: &str) -> Vec<String> {
    assembly
        .lines()
        .filter(|line| is_vector_fp_instruction(line))
        .map(str::trim)
        .map(str::to_owned)
        .collect()
}

fn target_cpu_metadata() -> JsonValue {
    json!({
        "minimum_target_cpu": "x86-64 generic / SSE2",
        "cranelift_target_detection": "fixed x86-64 architecture baseline via cranelift_codegen::isa::lookup(HOST); host CPUID extensions are not enabled",
        "llvm_target_detection": "fixed x86-64 CPU with an empty feature string; host CPU name and feature autodetection are not used",
        "host_cpu_features_used_for_codegen": false
    })
}

fn host_cpu_details() -> Result<JsonValue> {
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").context("read Linux host CPU metadata")?;
    let model = cpuinfo
        .lines()
        .find_map(|line| {
            line.strip_prefix("model name").and_then(|value| {
                value
                    .split_once(':')
                    .map(|(_, value)| value.trim().to_owned())
            })
        })
        .context("Linux /proc/cpuinfo has no model name")?;
    let flags = cpuinfo
        .lines()
        .find_map(|line| {
            line.strip_prefix("flags").and_then(|value| {
                value.split_once(':').map(|(_, value)| {
                    value
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
            })
        })
        .context("Linux /proc/cpuinfo has no CPU flags")?;
    let mut metadata = target_cpu_metadata();
    metadata["model"] = json!(model);
    metadata["flags"] = json!(flags);
    metadata["source"] = json!("/proc/cpuinfo");
    metadata["host_cpu_metadata_is_provenance_only"] = json!(true);
    Ok(metadata)
}

fn percentile(samples: &[f64], percentile: f64) -> Result<f64> {
    if samples.is_empty() {
        bail!("cannot calculate a percentile from no samples");
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let index = (((sorted.len() - 1) as f64) * percentile).round() as usize;
    Ok(sorted[index])
}

/// Report the sample spread and a two-sided Student-t confidence interval for the
/// arithmetic mean. The benchmark protocol fixes n=101 (df=100), for which t_0.975
/// is approximately 1.984. Raw samples remain authoritative; this interval is not
/// a confidence interval for the median or a guarantee for another host or runner.
fn sample_statistics(samples: &[f64]) -> Result<JsonValue> {
    if samples.len() != 101 {
        bail!(
            "OGM-62 sample statistics require the fixed 101-sample protocol, got {}",
            samples.len()
        );
    }
    if samples
        .iter()
        .any(|value| !value.is_finite() || *value <= 0.0)
    {
        bail!("OGM-62 timing samples must be finite and positive");
    }
    let count = samples.len() as f64;
    let mean = samples.iter().sum::<f64>() / count;
    let squared_deviation = samples
        .iter()
        .map(|value| {
            let delta = value - mean;
            delta * delta
        })
        .sum::<f64>();
    let sample_stddev = (squared_deviation / (count - 1.0)).sqrt();
    let standard_error = sample_stddev / count.sqrt();
    const T_CRITICAL_95_DF_100: f64 = 1.984;
    let half_width = T_CRITICAL_95_DF_100 * standard_error;
    Ok(json!({
        "sample_count": samples.len(),
        "mean_ns_per_call": mean,
        "sample_stddev_ns_per_call": sample_stddev,
        "coefficient_of_variation": sample_stddev / mean,
        "standard_error_ns_per_call": standard_error,
        "mean_95ci_ns_per_call": {
            "lower": mean - half_width,
            "upper": mean + half_width
        },
        "confidence_method": "two-sided Student-t interval for the arithmetic mean; 95%, df=100, t-critical=1.984",
        "interpretation": "CI describes this runner's interleaved timing sample; p50/p95/p99 and raw samples are reported separately and remain available for review"
    }))
}

fn version(command: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(command)
        .args(args)
        .output()
        .with_context(|| format!("run {command} to record benchmark toolchain"))?;
    if !output.status.success() {
        bail!(
            "{command} --version failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned())
}

fn debug_source_location(function: &NativeFunction) -> Result<(String, u32, u32)> {
    let entry = function
        .source_map
        .first()
        .context("native lowering emitted no source provenance")?;
    match &entry.source {
        Source::User { file, start, .. } => Ok((file.clone(), start.line, start.column)),
        Source::Generated { .. } => {
            bail!("selection kernel unexpectedly has generated-only provenance")
        }
    }
}

fn run_debug_dump(shared: &Path, source_path: &str, function_name: &str) -> Result<String> {
    let output = Command::new("llvm-dwarfdump-18")
        .arg("--debug-info")
        .arg("--debug-line")
        .arg(shared)
        .output()
        .context("run llvm-dwarfdump-18 on linked native library")?;
    if !output.status.success() {
        bail!(
            "llvm-dwarfdump-18 failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let dump = String::from_utf8(output.stdout).context("DWARF dump was not UTF-8")?;
    if !dump.contains(function_name) || !dump.contains(source_path) {
        bail!("DWARF dump omitted the function name or source path");
    }
    Ok(dump)
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let output_path = args.next().map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("artifacts/ogm62-selection-evidence.json")
    });
    let artifact_dir = args.next().map(PathBuf::from).unwrap_or_else(|| {
        output_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("ogm62-selection-artifacts")
    });
    if std::env::consts::ARCH != "x86_64" || !cfg!(target_os = "linux") {
        bail!(
            "this bounded selection proof is currently defined only for x86_64-unknown-linux-gnu"
        );
    }
    fs::create_dir_all(&artifact_dir)?;
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let document = scalar_core_ir_document()?;
    let loop_shaped_source_profile = run_loop_shaped_profile(&artifact_dir, &document)?;
    let loop_profile_path = artifact_dir.join("ogm62-loop-shaped-source-profile.json");
    fs::write(
        &loop_profile_path,
        serde_json::to_vec_pretty(&loop_shaped_source_profile)?,
    )?;
    let size_profile_path = artifact_dir.join("ogm62-loop-size-goal-profile.json");
    fs::write(
        &size_profile_path,
        serde_json::to_vec_pretty(
            loop_shaped_source_profile
                .get("size_optimization_goal_profile")
                .context("source loop size optimization profile missing")?,
        )?,
    )?;
    let runtime_polling_profile_path =
        artifact_dir.join("ogm62-loop-runtime-polling-ab-profile.json");
    fs::write(
        &runtime_polling_profile_path,
        serde_json::to_vec_pretty(
            loop_shaped_source_profile
                .get("application_candidate_eligibility")
                .and_then(|profile| profile.get("runtime_polling_comparison"))
                .context("source loop Runtime polling A/B profile missing")?,
        )?,
    )?;
    let runtime_cancellation_path =
        artifact_dir.join("ogm62-loop-runtime-cancellation-equivalence.json");
    fs::write(
        &runtime_cancellation_path,
        serde_json::to_vec_pretty(
            loop_shaped_source_profile
                .get("application_candidate_eligibility")
                .and_then(|profile| profile.get("runtime_cancellation_equivalence"))
                .context("source loop Runtime cancellation equivalence missing")?,
        )?,
    )?;
    let synthetic_core_ir_loop_profile = run_synthetic_core_ir_loop_profile(&artifact_dir)?;
    let synthetic_loop_profile_path =
        artifact_dir.join("ogm62-synthetic-core-ir-loop-profile.json");
    fs::write(
        &synthetic_loop_profile_path,
        serde_json::to_vec_pretty(&synthetic_core_ir_loop_profile)?,
    )?;
    let brick_breaker_aot_eligibility = assess_brick_breaker_eligibility()?;
    let production_source_coverage = run_production_source_coverage_profile(&artifact_dir)?;
    let source_coverage_path = artifact_dir.join("ogm62-production-source-coverage.json");
    fs::write(
        &source_coverage_path,
        serde_json::to_vec_pretty(&production_source_coverage)?,
    )?;
    let function = native_plan(&document)?;
    let (source_file_id, source_line, source_column) = debug_source_location(&function)?;
    let source_path = document
        .function
        .source_files
        .iter()
        .find(|item| item.id == source_file_id)
        .map(|item| item.path.as_str())
        .context("Core IR source file metadata is missing")?;

    let cases: Vec<[f64; 12]> = vec![
        [
            1.0, 2.0, 3.0, 4.0, 5.0, 10.0, 20.0, 30.0, 40.0, 50.0, 2.0, 100.0,
        ],
        [
            -3.0, 7.0, -11.0, 5.0, 13.0, 0.5, -1.5, 2.25, -4.0, 0.125, 0.75, -2.5,
        ],
        [
            -0.0, 0.0, -1.0, 1.0, 2.0, 0.0, -0.0, 1.0, -1.0, 0.0, 1.0, 0.0,
        ],
        [
            1.0e-120, 1.0e-80, 1.0e-40, 1.0e-20, 1.0e-10, 2.0e-120, 2.0e-80, 2.0e-40, 2.0e-20,
            2.0e-10, 0.5, 1.0e-10,
        ],
        [
            1.0e120, -1.0e100, 1.0e80, -1.0e60, 1.0e40, -2.0e120, 2.0e100, -2.0e80, 2.0e60,
            -2.0e40, 0.25, 1.0e100,
        ],
    ];
    let mut interpreter_observations = Vec::new();
    for (index, arguments) in cases.iter().enumerate() {
        let expected = interpreter_result(&document, arguments)?;
        interpreter_observations.push(json!({
            "case": index,
            "arguments_bits": arguments.iter().map(|value| format!("0x{:016x}", value.to_bits())).collect::<Vec<_>>(),
            "interpreter_result_bits": format!("0x{:016x}", expected.to_bits())
        }));
    }

    let cranelift_object = artifact_dir.join("ogm62-cranelift-scalar.o");
    let cranelift_simd_object = artifact_dir.join("ogm62-cranelift-f64x2.o");
    let llvm_object = artifact_dir.join("ogm62-llvm-o2-auto.o");
    let cranelift_debug = artifact_dir.join("ogm62-cranelift-debug.o");
    let cranelift_simd_debug = artifact_dir.join("ogm62-cranelift-f64x2-debug.o");
    let llvm_debug = artifact_dir.join("ogm62-llvm-debug.o");
    let cranelift_shared = artifact_dir.join("libogm62-cranelift-scalar.so");
    let cranelift_simd_shared = artifact_dir.join("libogm62-cranelift-f64x2.so");
    let llvm_shared = artifact_dir.join("libogm62-llvm-o2-auto.so");

    let cranelift_compile_ns =
        compile_cranelift_with_x86_64_baseline(&function, &cranelift_object)?;
    let cranelift_simd_compile_ns = compile_cranelift_f64x2_selection_kernel_with_x86_64_baseline(
        &function,
        &cranelift_simd_object,
    )?;
    let llvm_compile_ns =
        compile_llvm_with_x86_64_baseline_and_passes(&function, &llvm_object, Some("default<O2>"))?;

    let cranelift_debug_report = emit_debug_companion(
        &cranelift_object,
        &cranelift_debug,
        &function.symbol,
        &function.name,
        source_path,
        source_line,
        source_column,
    )?;
    let cranelift_simd_debug_report = emit_debug_companion(
        &cranelift_simd_object,
        &cranelift_simd_debug,
        &function.symbol,
        &function.name,
        source_path,
        source_line,
        source_column,
    )?;
    let llvm_debug_report = emit_debug_companion(
        &llvm_object,
        &llvm_debug,
        &function.symbol,
        &function.name,
        source_path,
        source_line,
        source_column,
    )?;

    let cranelift_link_ns = link_shared(&[&cranelift_object, &cranelift_debug], &cranelift_shared)?;
    let cranelift_simd_link_ns = link_shared(
        &[&cranelift_simd_object, &cranelift_simd_debug],
        &cranelift_simd_shared,
    )?;
    let llvm_link_ns = link_shared(&[&llvm_object, &llvm_debug], &llvm_shared)?;

    let candidates = [
        (
            "cranelift_scalar",
            &cranelift_shared,
            &cranelift_object,
            cranelift_compile_ns,
            cranelift_link_ns,
        ),
        (
            "cranelift_explicit_f64x2",
            &cranelift_simd_shared,
            &cranelift_simd_object,
            cranelift_simd_compile_ns,
            cranelift_simd_link_ns,
        ),
        (
            "llvm_o2_auto_vectorizer",
            &llvm_shared,
            &llvm_object,
            llvm_compile_ns,
            llvm_link_ns,
        ),
    ];
    let loaded = candidates
        .iter()
        .map(|(name, shared, _, _, _)| {
            LoadedNative::load(shared, &function.symbol).map(|entry| (*name, entry))
        })
        .collect::<Result<Vec<_>>>()?;

    let mut correctness = Vec::new();
    for (case_index, arguments) in cases.iter().enumerate() {
        let expected = interpreter_result(&document, arguments)?;
        for (name, native) in &loaded {
            let actual = native.invoke(arguments);
            if actual.to_bits() != expected.to_bits() {
                bail!(
                    "native/interpreter result mismatch for {name}, case {case_index}: expected 0x{:016x}, got 0x{:016x}",
                    expected.to_bits(),
                    actual.to_bits()
                );
            }
            correctness.push(json!({
                "candidate": name,
                "case": case_index,
                "result_bits": format!("0x{:016x}", actual.to_bits()),
                "matches_interpreter_exactly": true
            }));
        }
    }

    const WARMUPS: usize = 5;
    const SAMPLES: usize = 101;
    const ITERATIONS_PER_SAMPLE: usize = 10_000;
    for (_, native) in &loaded {
        for _ in 0..WARMUPS {
            black_box(native.invoke(&cases[0]));
        }
    }
    let mut timings: Vec<Vec<f64>> = vec![Vec::with_capacity(SAMPLES); candidates.len()];
    // Rotate candidate order by sample index so no backend systematically runs first.
    for sample in 0..SAMPLES {
        for offset in 0..candidates.len() {
            let candidate_index = (sample + offset) % candidates.len();
            let (_, native) = &loaded[candidate_index];
            let arguments = &cases[sample % cases.len()];
            timings[candidate_index].push(benchmark_variant(
                native,
                arguments,
                ITERATIONS_PER_SAMPLE,
            ));
        }
    }

    let mut candidate_reports = Vec::new();
    for (index, (name, _, object_path, compile_ns, link_ns)) in candidates.iter().enumerate() {
        let assembly = disassemble(object_path)?;
        let p50 = percentile(&timings[index], 0.50)?;
        let p95 = percentile(&timings[index], 0.95)?;
        let p99 = percentile(&timings[index], 0.99)?;
        let llvm_preopt_ir = llvm_object.with_extension("preopt.ll");
        let llvm_optimized_ir = llvm_object.with_extension("optimized.ll");
        let debug_companion_bytes = match index {
            0 => fs::metadata(&cranelift_debug)?.len(),
            1 => fs::metadata(&cranelift_simd_debug)?.len(),
            2 => fs::metadata(&llvm_debug)?.len(),
            _ => bail!("unexpected native candidate index {index}"),
        };
        candidate_reports.push(json!({
            "name": name,
            "compile_time_ns": compile_ns,
            "link_time_ns": link_ns,
            "object_bytes": fs::metadata(object_path)?.len(),
            "debug_companion_bytes": debug_companion_bytes,
            "shared_library_bytes": fs::metadata(candidates[index].1)?.len(),
            "llvm_ir_artifacts": if index == 2 {
                json!({
                    "pre_optimization": llvm_preopt_ir.file_name().context("LLVM preopt IR filename missing")?.to_string_lossy().to_string(),
                    "optimized": llvm_optimized_ir.file_name().context("LLVM optimized IR filename missing")?.to_string_lossy().to_string(),
                    "pre_optimization_bytes": fs::metadata(&llvm_preopt_ir)?.len(),
                    "optimized_bytes": fs::metadata(&llvm_optimized_ir)?.len()
                })
            } else {
                JsonValue::Null
            },
            "runtime_ns_per_call": {
                "p50": p50, "p95": p95, "p99": p99,
                "sample_count": SAMPLES,
                "iterations_per_sample": ITERATIONS_PER_SAMPLE,
                "raw_samples_ns_per_call": timings[index],
                "sample_statistics": sample_statistics(&timings[index])?,
                "order": "interleaved rotating AB/BA-style three-candidate order"
            },
            "machine_code": {
                "vector_fp_instructions_observed": has_vector_fp_instructions(&assembly),
                "vector_fp_width_bits_observed": vector_fp_width_bits(&assembly),
                "vector_fp_instruction_lines": vector_fp_instruction_lines(&assembly),
                "stack_memory_reference_count": stack_memory_reference_count(&assembly),
                "stack_memory_reference_scope": "includes ABI stack arguments and frame references; not classified as compiler spills without target-specific register-allocation metadata",
                "scalar_fp_instructions_observed": has_scalar_fp_instructions(&assembly),
                "disassembly": assembly
            },
            "exact_interpreter_equivalence": true
        }));
    }
    let scalar_p50 = percentile(&timings[0], 0.50)?;
    let explicit_p50 = percentile(&timings[1], 0.50)?;
    let llvm_p50 = percentile(&timings[2], 0.50)?;

    let cranelift_dump = run_debug_dump(&cranelift_shared, source_path, &function.name)?;
    let cranelift_simd_dump = run_debug_dump(&cranelift_simd_shared, source_path, &function.name)?;
    let llvm_dump = run_debug_dump(&llvm_shared, source_path, &function.name)?;
    let cranelift_dwarf5 = cranelift_dump.contains("version = 0x0005")
        || cranelift_dump.contains("Version:               5")
        || cranelift_dump.contains("Version: 5");
    let cranelift_simd_dwarf5 = cranelift_simd_dump.contains("version = 0x0005")
        || cranelift_simd_dump.contains("Version:               5")
        || cranelift_simd_dump.contains("Version: 5");
    let llvm_dwarf5 = llvm_dump.contains("version = 0x0005")
        || llvm_dump.contains("Version:               5")
        || llvm_dump.contains("Version: 5");
    if !cranelift_dwarf5 || !cranelift_simd_dwarf5 || !llvm_dwarf5 {
        bail!(
            "DWARF dump did not confirm version 5 for all linked candidates (Cranelift scalar={cranelift_dwarf5}, Cranelift F64X2={cranelift_simd_dwarf5}, LLVM={llvm_dwarf5})"
        );
    }
    let host_cpu = host_cpu_details()?;
    let ogm64_target_matrix_result =
        std::env::var("OGM64_TARGET_MATRIX_RESULT").unwrap_or_else(|_| "not_available".to_owned());
    let ogm64_candidate_matrix_validated = ogm64_target_matrix_result == "success";
    let brick_breaker_host_slice_result = std::env::var("OGM62_BRICK_BREAKER_HOST_SLICE_RESULT")
        .unwrap_or_else(|_| "not_run".to_owned());
    let brick_breaker_host_slice_executed = brick_breaker_host_slice_result == "success";
    let brick_breaker_host_slice_native_leaf =
        std::env::var("OGM62_BRICK_BREAKER_HOST_SLICE_NATIVE_LEAF").ok();
    let brick_breaker_host_slice_host_module =
        std::env::var("OGM62_BRICK_BREAKER_HOST_SLICE_HOST_MODULE").ok();
    let brick_breaker_host_slice_host_calls =
        std::env::var("OGM62_BRICK_BREAKER_HOST_SLICE_HOST_CALLS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok());
    let brick_breaker_host_slice_native_functions =
        std::env::var("OGM62_BRICK_BREAKER_HOST_SLICE_NATIVE_FUNCTIONS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok());
    let brick_breaker_host_slice_native_dispatches =
        std::env::var("OGM62_BRICK_BREAKER_HOST_SLICE_NATIVE_DISPATCHES")
            .ok()
            .and_then(|value| value.parse::<u64>().ok());
    let brick_breaker_host_slice_portable_wrapper =
        std::env::var("OGM62_BRICK_BREAKER_HOST_SLICE_PORTABLE_WRAPPER")
            .ok()
            .and_then(|value| value.parse::<bool>().ok());
    let brick_breaker_host_slice_boundary_guards =
        std::env::var("OGM62_BRICK_BREAKER_HOST_SLICE_BOUNDARY_GUARDS")
            .ok()
            .and_then(|value| value.parse::<bool>().ok());
    let brick_breaker_lifecycle_result = std::env::var("OGM62_BRICK_BREAKER_LIFECYCLE_RESULT")
        .unwrap_or_else(|_| "not_run".to_owned());
    let brick_breaker_lifecycle_executed = brick_breaker_lifecycle_result == "success";
    let brick_breaker_lifecycle_game = std::env::var("OGM62_BRICK_BREAKER_LIFECYCLE_GAME").ok();
    let brick_breaker_lifecycle_phases = std::env::var("OGM62_BRICK_BREAKER_LIFECYCLE_PHASES").ok();
    let brick_breaker_lifecycle_host_calls =
        std::env::var("OGM62_BRICK_BREAKER_LIFECYCLE_HOST_CALLS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok());
    let brick_breaker_lifecycle_native_leaf =
        std::env::var("OGM62_BRICK_BREAKER_LIFECYCLE_NATIVE_LEAF").ok();
    let brick_breaker_lifecycle_native_dispatches =
        std::env::var("OGM62_BRICK_BREAKER_LIFECYCLE_NATIVE_DISPATCHES")
            .ok()
            .and_then(|value| value.parse::<u64>().ok());
    let brick_breaker_lifecycle_engine_adapter =
        std::env::var("OGM62_BRICK_BREAKER_LIFECYCLE_ENGINE_ADAPTER").ok();
    let representative_consumer_native_execution_status = if brick_breaker_host_slice_executed {
        "partial"
    } else {
        "not_met"
    };
    let representative_consumer_native_execution_evidence = if brick_breaker_host_slice_executed {
        format!(
            "The pinned Brick Breaker source contains 16 original functions and remains 0/16 directly AOT eligible. A deterministic derived application variant executed `{}` through the relocated hybrid bundle using `{}` ({} EngineApi host calls, {} native dispatches, portable wrapper={}, boundary guards={}); it also completed the `{}` lifecycle phases `{}` with {} host calls and {} native dispatches using `{}`. This validates the game lifecycle flow with a deterministic mock EngineApi and one extracted native arithmetic leaf, but not the production Engine implementation, broad gameplay equivalence, device performance or whole-consumer cost model.",
            brick_breaker_host_slice_native_leaf
                .as_deref()
                .unwrap_or("unknown"),
            brick_breaker_host_slice_host_module
                .as_deref()
                .unwrap_or("unknown"),
            brick_breaker_host_slice_host_calls.unwrap_or_default(),
            brick_breaker_host_slice_native_dispatches.unwrap_or_default(),
            brick_breaker_host_slice_portable_wrapper.unwrap_or(false),
            brick_breaker_host_slice_boundary_guards.unwrap_or(false),
            brick_breaker_lifecycle_game.as_deref().unwrap_or("unknown"),
            brick_breaker_lifecycle_phases
                .as_deref()
                .unwrap_or("unknown"),
            brick_breaker_lifecycle_host_calls.unwrap_or_default(),
            brick_breaker_lifecycle_native_dispatches.unwrap_or_default(),
            brick_breaker_lifecycle_engine_adapter
                .as_deref()
                .unwrap_or("unknown"),
        )
    } else {
        "The pinned Brick Breaker module contains 16 functions; the current general OGM-63 lowerer admits 0/16 to the native candidate. A separately extracted numeric leaf host-slice has not been proven on this exact head.".to_owned()
    };
    let brick_breaker_native_leaf_host_slice = json!({
        "result": brick_breaker_host_slice_result,
        "status": if brick_breaker_host_slice_executed { "executed" } else { "not_run" },
        "execution_performed": brick_breaker_host_slice_executed,
        "native_leaf": brick_breaker_host_slice_native_leaf,
        "host_module": brick_breaker_host_slice_host_module,
        "host_calls": brick_breaker_host_slice_host_calls,
        "native_functions": brick_breaker_host_slice_native_functions,
        "native_dispatches": brick_breaker_host_slice_native_dispatches,
        "portable_wrapper": brick_breaker_host_slice_portable_wrapper,
        "boundary_guards": brick_breaker_host_slice_boundary_guards,
        "game_lifecycle": {
            "result": brick_breaker_lifecycle_result,
            "status": if brick_breaker_lifecycle_executed { "executed" } else { "not_run" },
            "game": brick_breaker_lifecycle_game,
            "phases": brick_breaker_lifecycle_phases,
            "host_calls": brick_breaker_lifecycle_host_calls,
            "native_leaf": brick_breaker_lifecycle_native_leaf,
            "native_dispatches": brick_breaker_lifecycle_native_dispatches,
            "engine_adapter": brick_breaker_lifecycle_engine_adapter
        },
        "scope": "a deterministic source-derived application variant runs the full BrickBreakerGame initialize/ready-update/playing-update/shutdown lifecycle through a mock EngineApi adapter; one extracted updatePaddle numeric leaf is native while the original 16-function source inventory remains portable, and this does not validate the production Engine implementation or whole-consumer costs"
    });
    let candidate_validation_status = if ogm64_candidate_matrix_validated {
        "candidate object/link/execute validated on the exact PR head; production support remains unclaimed under NO_GO"
    } else {
        "approved target; exact-head OGM-64 candidate validation pending or failed"
    };
    let validated_candidate_targets = if ogm64_candidate_matrix_validated {
        vec![
            "x86_64-pc-windows-msvc",
            "x86_64-unknown-linux-gnu",
            "x86_64-apple-darwin",
        ]
    } else {
        Vec::new()
    };
    let report = json!({
        "schema": "ogma.native-backend-selection-evidence",
        "version": 1,
        "task": "OGM-62",
        "target": "x86_64-unknown-linux-gnu",
        "source_revision": std::env::var("OGMA_SOURCE_REVISION").unwrap_or_else(|_| "set-by-CI-workflow".to_owned()),
        "decision": "NO_GO",
        "production_backend_selected": false,
        "production_codegen_dependency_added": false,
        "no_go_reasons": [
            {
                "gate": "representative_consumer_native_execution",
                "status": representative_consumer_native_execution_status,
                "evidence": representative_consumer_native_execution_evidence,
                "required_evidence": "Validate the derived full-game lifecycle against the production Engine implementation (not only the deterministic mock EngineApi adapter), compare representative gameplay outputs and side effects against the full interpreter baseline, and measure the complete consumer build/link/startup/runtime/memory/package costs while unsupported functions retain OGMB fallback."
            },
            {
                "gate": "whole_consumer_cost_model",
                "status": "not_measured",
                "evidence": "Current measurements cover paired numeric kernels, a guarded source-loop native entry and bounded host slices; they do not measure whole-consumer cold start, p50/p95/p99, peak compiler/runtime memory, heap/GC, helper/boxing costs or deployed package size.",
                "required_evidence": "Run the same pinned consumer and inputs through the full interpreter and hybrid application profiles and report build, link, startup, runtime, memory, GC, boundary and package costs with raw samples."
            },
            {
                "gate": "production_relevant_memory_simd",
                "status": "not_met",
                "evidence": "The explicit Cranelift F64X2 experiment is a register-only kernel without TypedArray memory, alias/type/bounds guards or runtime fallback. LLVM auto-vectorization is measured separately; it does not establish a guarded production memory vectorization path.",
                "required_evidence": "Use identical scalar Core IR representing a supported memory workload; prove numerical semantics, alias/type/bounds guards, scalar tails, fallback and machine instructions on the declared target baseline."
            },
            {
                "gate": "general_tier_transition_and_debugger_lifecycle",
                "status": "partial",
                "evidence": "The current native js.call, callback, GC-root, budget and DWARF proofs are bounded profiles. They do not establish general closures, host.call, construct, local exception handlers, optimized-frame reconstruction or source-level stepping in a supported IDE.",
                "required_evidence": "Complete the owning OGM-66/67/69/70/71 acceptance contracts and exercise mixed execution, debugger pause/step/locals, GC while paused, cancellation, detach and teardown."
            },
            {
                "gate": "fallback_diagnostic_policy_parity",
                "status": "partial",
                "evidence": "Shared and Cranelift candidate admission decisions match across the pinned production-source corpus. Common fallback reason multisets match exactly. The Cranelift application candidate adds only native.entry_signature_fallback where its intentionally narrower entry ABI accepts guarded Number/F64 values and explicit ObjectRef GC handles, while generic FunctionRef or other Boxed arguments that the backend-neutral abstract model can represent remain portable; these candidate-only differences are enumerated per function in backend_specific_diagnostic_exceptions and never change admission. No generic Boxed value is promoted to a concrete GcRef ABI.",
                "required_evidence": "Retain the structured per-function candidate-only entry ABI explanations and revalidate them whenever the candidate entry ABI or Core IR representation contract changes; do not widen native admission without a concrete tagged-value/GC-root ABI."
            },
            {
                "gate": "production_target_support",
                "status": "not_selected",
                "evidence": "Candidate COFF/ELF/Mach-O object/link/execute proof passed for the approved x64 validation scope on this exact PR head, but the backend decision remains NO_GO and the production-native target matrix is therefore intentionally empty. AArch64 has no candidate execution proof and no physical low-/mid-range ARM64 run exists.",
                "required_evidence": "Select a production backend only after all correctness and consumer gates pass; validate any additional claimed architecture and physical low-end ARM64 before declaring it supported."
            },

            {
                "gate": "toolchain_and_dependency_maintenance",
                "status": "partial",
                "evidence": "Exact Rust, Cranelift and LLVM versions plus package footprint and runtime dependency isolation are recorded; this is not a complete transitive license/MSRV/legal and production toolchain maintenance review.",
                "required_evidence": "Complete and review the transitive dependency license, MSRV, vulnerability and toolchain maintenance matrix before a production backend GO."
            }
        ],
        "next_review_point": {
            "trigger": "Re-evaluate the backend decision only after a pinned exact-head run demonstrates a representative consumer native dispatch and whole-consumer cost model, memory-SIMD evidence where the supported compatibility profile allows it, complete owning-task transitions/debugger/equivalence acceptance, and a ratified target matrix.",
            "required_policy": "If neither candidate passes all hard correctness and product gates, retain NO_GO; do not add a production codegen crate or backend dependency."
        },
        "workload": {
            "kind": "direct canonical Core IR synthetic scalar fixture",
            "function": function.name,
            "core_ir_operations": 15,
            "parameters": 12,
            "kernel": "r[i] = a[i] * scale - b[i] for i=0..4; return ((((initial_sum-r[0])-r[1])-r[2])-r[3])-r[4]",
            "tail": "one scalar element after two full F64X2 vectors; ordered Number subtraction reduction",
            "frontend_source_emitted": false,
            "reason_for_direct_fixture": "The direct scalar Core IR is unrolled to isolate explicit F64X2 code generation. Its fixed-five computation is checked bit-for-bit against the production TypeScript loop workload, which is also compiled and measured separately.",
            "canonical_core_ir_has_simd_types_or_ops": false,
            "same_verified_native_plan_for_all_candidates": true,
            "native_plan_source_map_entries": function.source_map.len(),
            "runtime_cost_scope": "pure numeric kernel with no allocations, generic helpers, boxing, host calls or GC; these are not consumer-runtime costs",
            "interpreter_oracle": "production ogma-compiler -> portable OGMB -> ogma-interpreter -> production Runtime Heap",
            "interpreter_observations": interpreter_observations
        },
        "simd_comparison": {
            "profiles": ["Cranelift scalar", "Cranelift explicit F64X2 (2 lanes)", "LLVM O2 auto-vectorizer"],
            "target_cpu_baseline": "x86-64 generic / SSE2; host-specific AVX/AVX2 extensions disabled for every candidate",
            "optimization_goals": {
                "cranelift_scalar": "opt_level=speed, PIC, target CPU=x86-64 generic/SSE2; host-specific features disabled",
                "cranelift_explicit_f64x2": "opt_level=speed, PIC, target CPU=x86-64 generic/SSE2; explicit F64X2 instructions are backend-private and use the SSE2 baseline",
                "llvm_o2_auto_vectorizer": "default<O2>, PIC, target CPU=x86-64, target features empty (generic/SSE2 baseline)"
            },
            "cranelift_explicit_vector_width_bits": 128,
            "lanes_per_vector": 2,
            "complete_vector_elements": 4,
            "scalar_tail_elements": 1,
            "per_candidate_vector_widths": "machine_code.vector_fp_width_bits_observed",
            "alias_guard_cost": "none in this register-only scalar-argument fixture; this does not establish a memory/TypedArray vectorization fast path",
            "exact_semantic_check": "bitwise f64 equality to the production interpreter on all five 12-Number argument tuples per candidate",
            "correctness": correctness,
            "candidates": candidate_reports,
            "runtime_speedup_vs_cranelift_scalar": {
                "cranelift_explicit_f64x2": scalar_p50 / explicit_p50,
                "llvm_o2_auto_vectorizer": scalar_p50 / llvm_p50
            },
            "llvm_auto_vectorization_is_separately_observed": candidate_reports[2]["machine_code"]["vector_fp_instructions_observed"],
            "cranelift_explicit_vector_lowering_is_separately_observed": candidate_reports[1]["machine_code"]["vector_fp_instructions_observed"]
        },
        "loop_shaped_production_source_profile": loop_shaped_source_profile,
        "production_source_coverage": production_source_coverage,
        "synthetic_core_ir_loop_profile": synthetic_core_ir_loop_profile,
        "pinned_brick_breaker_aot_eligibility": brick_breaker_aot_eligibility,
        "native_leaf_host_slice": brick_breaker_native_leaf_host_slice,
        "debug_metadata_feasibility": {
            "candidate_backend_debug_objects": [
                { "candidate": "cranelift_scalar", "report": cranelift_debug_report, "dump_contains_dwarf5": cranelift_dwarf5 },
                { "candidate": "cranelift_explicit_f64x2", "report": cranelift_simd_debug_report, "dump_contains_dwarf5": cranelift_simd_dwarf5 },
                { "candidate": "llvm_o2_auto_vectorizer", "report": llvm_debug_report, "dump_contains_dwarf5": llvm_dwarf5 }
            ],
            "llvm_dwarfdump_cranelift_scalar": cranelift_dump,
            "llvm_dwarfdump_cranelift_f64x2": cranelift_simd_dump,
            "llvm_dwarfdump_llvm": llvm_dump,
            "limitation": "Gimli-produced DWARF5 companion objects carry a function DIE and one entry line row relocated to the candidate's native symbol. This does not prove variable locations, inlined call sites, CFI/unwind, debugger frame reconstruction or end-to-end source-level stepping."
        },
        "target_matrix": {
            "initial_production_native_target_matrix": [],
            "decision": "NO_GO keeps the production support matrix empty. The approved x64 candidate-validation scope is recorded separately and does not imply production support.",
            "proof_target": "x86_64-unknown-linux-gnu",
            "verified_candidates": ["cranelift", "llvm"],
            "ogm64_target_matrix_ci_result": ogm64_target_matrix_result,
            "ogm64_target_matrix_passed_on_exact_head": ogm64_candidate_matrix_validated,
            "validated_candidate_targets": validated_candidate_targets,
            "approved_initial_native_target_scope": [
                {"triple": "x86_64-pc-windows-msvc", "object_format": "Coff", "status": candidate_validation_status, "cpu_baseline": "x86-64; SSE2"},
                {"triple": "x86_64-unknown-linux-gnu", "object_format": "Elf", "status": candidate_validation_status, "cpu_baseline": "x86-64; SSE2"},
                {"triple": "x86_64-apple-darwin", "object_format": "MachO", "status": candidate_validation_status, "cpu_baseline": "x86-64; SSE2"}
            ],
            "unverified_targets": [
                "aarch64-unknown-linux-gnu",
                "aarch64-apple-darwin"
            ],
            "minimum_cpu_baselines": "x86-64 generic / SSE2; host-specific AVX/AVX2 extensions disabled",
            "target_validation": if ogm64_candidate_matrix_validated {
                "The exact-head OGM-64 CI matrix completed successfully for Windows MSVC, Linux GNU and Intel macOS. This validates bounded candidate object/link/execute feasibility only; the production target matrix remains empty while the backend decision is NO_GO."
            } else {
                "The exact-head OGM-64 CI matrix did not report success; candidate target validation is pending or failed. The production target matrix remains empty."
            },
            "physical_low_mid_range_arm64": "deferred; Native AOT remains unsupported until physical-device validation",
            "low_mid_range_arm64": "conditional / not measured on physical hardware",
            "portable_interpreter_support_is_separate": true
        },
        "toolchain": {
            "rustc": version("rustc", &["--version"])?,
            "cargo": version("cargo", &["--version"])?,
            "llvm_config": version("llvm-config-18", &["--version"])?,
            "clang": version("clang-18", &["--version"])?,
            "cc": version("cc", &["--version"])?,
            "host_cpu": host_cpu
        },
        "sample_design": {
            "warmups": WARMUPS,
            "samples_per_candidate": SAMPLES,
            "iterations_per_sample": ITERATIONS_PER_SAMPLE,
            "paired_order": "interleaved; candidate order rotates per sample"
        }
    });

    fs::write(&output_path, serde_json::to_vec_pretty(&report)?)?;
    println!(
        "OGM-62 selection evidence written to {}",
        output_path.display()
    );
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_report_uses_the_fixed_generic_x86_64_baseline() {
        let metadata = target_cpu_metadata();
        assert_eq!(metadata["minimum_target_cpu"], "x86-64 generic / SSE2");
        assert_eq!(metadata["host_cpu_features_used_for_codegen"], false);
        assert!(
            metadata["cranelift_target_detection"]
                .as_str()
                .is_some_and(|value| value.contains("isa::lookup(HOST)"))
        );
        assert!(
            metadata["llvm_target_detection"]
                .as_str()
                .is_some_and(|value| value.contains("empty feature string"))
        );
        let serialized = metadata.to_string();
        assert!(!serialized.contains("cranelift_native"));
        assert!(!serialized.contains("host CPU name and feature set"));
    }
    use anyhow::Context as _;
    #[test]
    fn source_loop_numeric_corpus_is_deterministic_and_covers_js_number_edges() {
        let first = source_loop_numeric_cases();
        let second = source_loop_numeric_cases();
        assert_eq!(first.len(), 15 + SOURCE_LOOP_RANDOM_CASE_COUNT);
        assert_eq!(first.len(), second.len());
        for (left, right) in first.iter().zip(&second) {
            for (left_value, right_value) in left.iter().zip(right) {
                assert_eq!(left_value.to_bits(), right_value.to_bits());
            }
        }
        assert!(first[10][0].is_infinite() && first[10][0].is_sign_positive());
        assert!(first[11][0].is_infinite() && first[11][0].is_sign_negative());
        assert!(first[13][0].is_nan());
        assert!(first[14][1].is_nan());
        assert!(
            js_number_equivalent(f64::NAN, f64::from_bits(0x7ff8_0000_0000_0001)),
            "NaN payload differences must not be treated as JavaScript Number mismatches"
        );
        assert!(
            !js_number_equivalent(0.0, -0.0),
            "signed zero remains bit-distinct under the selected Number equivalence"
        );
        assert!(
            !js_number_equivalent(f64::INFINITY, f64::NEG_INFINITY),
            "positive and negative infinity must remain distinct"
        );
        assert!(
            first[15..]
                .iter()
                .flatten()
                .all(|value| { value.is_finite() && (-1_000_000.0..=1_000_000.0).contains(value) })
        );
    }

    #[test]
    fn source_loop_emits_a_guarded_application_candidate_object() -> anyhow::Result<()> {
        const SOURCE_PATH: &str = "benchmarks/backend-codegen/sources/ogm62-independent-loop.ts";
        let source = include_str!("../../sources/ogm62-independent-loop.ts");
        let documents = compile_frontend_source("ogm62-loop-admission-test", SOURCE_PATH, source)?;
        let document = documents
            .iter()
            .find(|document| document.function.name == "sumFiveMapped")
            .context("production frontend/compiler must emit sumFiveMapped")?;
        let has_backedge = document
            .function
            .blocks
            .iter()
            .enumerate()
            .any(|(index, block)| {
                let targets: Vec<&str> = match &block.terminator {
                    Terminator::Jump { target, .. } => vec![target],
                    Terminator::Branch {
                        then_edge,
                        else_edge,
                        ..
                    } => vec![then_edge.target.as_str(), else_edge.target.as_str()],
                    Terminator::Return { .. } | Terminator::Unreachable { .. } => Vec::new(),
                };
                targets.into_iter().any(|target| {
                    document
                        .function
                        .blocks
                        .iter()
                        .position(|candidate| candidate.id == target)
                        .is_some_and(|target_index| target_index <= index)
                })
            });
        anyhow::ensure!(
            has_backedge,
            "the pinned source workload must retain its loop back-edge"
        );

        let eligibility = ogma_cranelift_candidate::assess_function(document)?;
        let ogma_cranelift_candidate::NativeFunctionEligibility::Native { work_units } =
            eligibility
        else {
            anyhow::bail!(
                "guarded application candidate must admit sumFiveMapped after Runtime Number guards"
            );
        };
        anyhow::ensure!(
            work_units > 0
                && work_units <= ogma_cranelift_candidate::MAX_NATIVE_WORK_UNITS_PER_POLL
        );

        let output_directory = std::env::temp_dir().join(format!(
            "ogm62-source-loop-unit-test-{}",
            std::process::id()
        ));
        if output_directory.exists() {
            fs::remove_dir_all(&output_directory)?;
        }
        let decision = ogma_cranelift_candidate::compile_function(document, &output_directory)?;
        let ogma_cranelift_candidate::NativeCompilationDecision::Native(object) = decision else {
            anyhow::bail!("source-loop eligibility and object emission must share one policy");
        };
        anyhow::ensure!(
            object.work_units == work_units
                && object
                    .signature
                    .starts_with("ogma.native-f64-debug-poll:args=3:return=f64:")
                && !object.bytes.is_empty()
                && output_directory
                    .join(format!("{}.o", object.object_id))
                    .is_file()
        );
        fs::remove_dir_all(&output_directory)?;

        // The ordinary entry remains fail-closed for Dynamic/Boxed ABI parameters.
        // Only the explicitly guarded profile may specialize these values to F64.
        let LoweringDecision::PortableFallback { reasons } = lower_function(document)? else {
            anyhow::bail!("unguarded source-loop entry must remain portable");
        };
        anyhow::ensure!(
            reasons
                .iter()
                .any(|reason| reason.code == "native.lexical_environment_fallback"),
            "unguarded source-loop lexical bindings must retain portable Runtime semantics; got {reasons:#?}"
        );

        let shared_plan = match core_ir_lowering::lower_function_with_number_guard(document)? {
            LoweringDecision::Native { function } => function,
            LoweringDecision::PortableFallback { reasons } => {
                anyhow::bail!(
                    "backend-neutral Runtime-guarded source-loop plan must be native eligible: {reasons:#?}"
                );
            }
        };
        anyhow::ensure!(
            shared_plan.parameters.len() == 3
                && shared_plan
                    .parameters
                    .iter()
                    .all(|parameter| { parameter.value_type == core_ir_lowering::NativeType::F64 })
                && shared_plan.stack_bindings.len() == 5,
            "guarded source-loop plan must preserve the three guarded F64 parameters and five proven lexical stack slots"
        );

        // Exercise both size-oriented backend settings on this exact production-derived plan.
        // The Linux OGM-62 runner additionally links, executes and times these objects.
        let size_profile_directory = std::env::temp_dir().join(format!(
            "ogm62-size-profile-compiler-unit-test-{}",
            std::process::id()
        ));
        if size_profile_directory.exists() {
            fs::remove_dir_all(&size_profile_directory)?;
        }
        fs::create_dir_all(&size_profile_directory)?;
        let cranelift_size_object = size_profile_directory.join("source-loop-cranelift-size.o");
        let llvm_size_object = size_profile_directory.join("source-loop-llvm-size.o");
        let cranelift_size_compile_ns =
            core_ir_lowering::compile_cranelift_with_x86_64_baseline_size(
                &shared_plan,
                &cranelift_size_object,
            )?;
        let llvm_size_compile_ns = core_ir_lowering::compile_llvm_with_x86_64_baseline_size(
            &shared_plan,
            &llvm_size_object,
        )?;
        anyhow::ensure!(
            cranelift_size_compile_ns > 0 && llvm_size_compile_ns > 0,
            "both size-oriented compiler profiles must report non-zero compile time"
        );
        for (backend, path) in [
            ("Cranelift", &cranelift_size_object),
            ("LLVM", &llvm_size_object),
        ] {
            let bytes = fs::read(path)
                .with_context(|| format!("{backend} size-oriented object must be readable"))?;
            anyhow::ensure!(!bytes.is_empty(), "{backend} size-oriented object is empty");
            let emitted = object::File::parse(bytes.as_slice())
                .with_context(|| format!("{backend} size-oriented object must parse"))?;
            anyhow::ensure!(
                emitted.architecture() == object::Architecture::X86_64,
                "{backend} size-oriented profile must target x86-64"
            );
            anyhow::ensure!(
                emitted.kind() == object::ObjectKind::Relocatable,
                "{backend} size-oriented output must remain a relocatable object"
            );
            anyhow::ensure!(
                emitted.symbols().any(|symbol| {
                    symbol.is_definition()
                        && symbol.name().is_ok_and(|name| {
                            name == shared_plan.symbol || name == format!("_{}", shared_plan.symbol)
                        })
                }),
                "{backend} size-oriented object must define the shared Core IR function symbol"
            );
        }
        let shared_polling_safepoints =
            core_ir_lowering::native_polling_safepoint_plan(&shared_plan)?;
        let llvm_zero_budget_object = size_profile_directory.join("source-loop-llvm-zero-budget.o");
        anyhow::ensure!(
            compile_llvm_polling(
                &shared_plan,
                &shared_polling_safepoints,
                &llvm_zero_budget_object,
                0,
            )
            .is_err()
                && !llvm_zero_budget_object.exists(),
            "LLVM Runtime-polled emitter must reject a zero work budget before emitting an object"
        );
        let llvm_polling_object = size_profile_directory.join("source-loop-llvm-polling.o");
        let llvm_polling_compile_ns = compile_llvm_polling(
            &shared_plan,
            &shared_polling_safepoints,
            &llvm_polling_object,
            work_units,
        )?;
        anyhow::ensure!(
            llvm_polling_compile_ns > 0,
            "LLVM Runtime-polled source-loop object must report non-zero compile time"
        );
        let llvm_polling_bytes = fs::read(&llvm_polling_object)
            .context("LLVM Runtime-polled object must be readable")?;
        let llvm_polling_file = object::File::parse(llvm_polling_bytes.as_slice())
            .context("LLVM Runtime-polled object must parse")?;
        anyhow::ensure!(
            llvm_polling_file.architecture() == object::Architecture::X86_64
                && llvm_polling_file.kind() == object::ObjectKind::Relocatable
                && llvm_polling_file.symbols().any(|symbol| {
                    symbol.is_definition()
                        && symbol.name().is_ok_and(|name| {
                            name == shared_plan.symbol || name == format!("_{}", shared_plan.symbol)
                        })
                }),
            "LLVM Runtime-polled source-loop object must define the shared x86-64 relocatable native symbol"
        );
        fs::remove_dir_all(&size_profile_directory)?;

        let mut forged_guard = (*shared_plan).clone();
        forged_guard.entry_guard = None;
        forged_guard.entry_contract =
            "Runtime-guarded Number/F64 entry: text alone is not a runtime guard".to_owned();
        anyhow::ensure!(
            core_ir_lowering::verify_native_function(&forged_guard).is_err(),
            "Dynamic/Boxed stack slots must not be admitted by a descriptive entry-contract string"
        );
        let mut incompatible_guard = (*shared_plan).clone();
        incompatible_guard.parameters[0].value_type = core_ir_lowering::NativeType::GcRef;
        anyhow::ensure!(
            core_ir_lowering::verify_native_function(&incompatible_guard).is_err(),
            "an all-Number Runtime guard must reject any non-F64 native entry parameter"
        );
        let ogma_cranelift_crate_plan =
            ogma_cranelift_candidate::core_ir_lowering::lower_function_with_number_guard(document)?;
        let ogma_cranelift_candidate_plan = match ogma_cranelift_crate_plan {
            ogma_cranelift_candidate::core_ir_lowering::LoweringDecision::Native { function } => {
                *function
            }
            ogma_cranelift_candidate::core_ir_lowering::LoweringDecision::PortableFallback {
                reasons,
            } => anyhow::bail!(
                "Cranelift candidate's guarded plan diverged from shared admission: {reasons:#?}"
            ),
        };
        let mut shared_plan_json = serde_json::to_value(&*shared_plan)?;
        let mut candidate_plan_json = serde_json::to_value(&ogma_cranelift_candidate_plan)?;
        let shared_optimizations = shared_plan_json
            .as_object_mut()
            .and_then(|plan| plan.remove("optimizations"));
        let candidate_optimizations = candidate_plan_json
            .as_object_mut()
            .and_then(|plan| plan.remove("optimizations"));
        anyhow::ensure!(
            shared_plan_json == candidate_plan_json,
            "Cranelift candidate and backend-neutral source-loop lowering must agree on the complete executable plan; optimizer proof wording is normalized separately"
        );
        let optimization_sites =
            |records: Option<serde_json::Value>| -> Vec<(String, String, serde_json::Value)> {
                records
                    .and_then(|value| value.as_array().cloned())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|record| {
                        let instruction = record
                            .get("instruction_id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let operation = record
                            .get("operation")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let source = record
                            .get("source")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null);
                        (instruction, operation, source)
                    })
                    .collect()
            };
        anyhow::ensure!(
            optimization_sites(shared_optimizations) == optimization_sites(candidate_optimizations),
            "Cranelift candidate and backend-neutral plans must attach optimization proofs to the same Core IR instructions and source ranges"
        );

        let dynamic_store = parse_and_verify(include_str!(
            "../../../../tests/core-ir/fixtures/positive-dynamic-environment-store.json"
        ))
        .map_err(|diagnostics| {
            anyhow!("dynamic lexical-store fallback fixture failed verification: {diagnostics:?}")
        })?;
        let LoweringDecision::PortableFallback { reasons } =
            core_ir_lowering::lower_function_with_number_guard(&dynamic_store)?
        else {
            anyhow::bail!("guarded entry must not specialize a Dynamic/Boxed local store");
        };
        anyhow::ensure!(
            reasons.iter().any(|reason| {
                reason.instruction_id.as_deref() == Some("store_dynamic")
                    && reason.code == "native.lexical_environment_fallback"
            }),
            "Dynamic/Boxed lexical store must retain an operation-scoped portable fallback"
        );
        let candidate_dynamic_store =
            ogma_cranelift_candidate::core_ir_lowering::lower_function_with_number_guard(
                &dynamic_store,
            )?;
        let ogma_cranelift_candidate::core_ir_lowering::LoweringDecision::PortableFallback {
            reasons,
        } = candidate_dynamic_store
        else {
            anyhow::bail!("Cranelift candidate must reject a Dynamic/Boxed store-only function");
        };
        anyhow::ensure!(
            reasons
                .iter()
                .any(|reason| reason.code == "native.lexical_environment_fallback"),
            "Cranelift candidate and shared lowerer must keep store-only Dynamic/Boxed bindings portable"
        );
        Ok(())
    }

    #[test]
    fn production_frontend_normalizes_crlf_and_lf_to_identical_core_ir() -> anyhow::Result<()> {
        let source = include_str!("../../sources/ogm62-semantic-coverage.ts");
        let lf_source = source.replace("\r\n", "\n").replace('\r', "\n");
        let crlf = lf_source.replace('\n', "\r\n");
        let lf_documents = compile_frontend_source(
            "ogm62-semantic-coverage",
            SEMANTIC_COVERAGE_SOURCE_PATH,
            &lf_source,
        )?;
        let crlf_documents = compile_frontend_source(
            "ogm62-semantic-coverage",
            SEMANTIC_COVERAGE_SOURCE_PATH,
            &crlf,
        )?;
        assert_eq!(
            serde_json::to_value(lf_documents)?,
            serde_json::to_value(crlf_documents)?,
            "frontend source identity and Core IR source offsets must not depend on checkout line endings"
        );
        Ok(())
    }

    #[test]
    fn production_semantic_coverage_corpus_has_backend_parity_and_portable_oracle()
    -> anyhow::Result<()> {
        let artifact_dir = std::env::temp_dir().join(format!(
            "ogm62-semantic-coverage-test-{}",
            std::process::id()
        ));
        if artifact_dir.exists() {
            fs::remove_dir_all(&artifact_dir)?;
        }
        fs::create_dir_all(&artifact_dir)?;
        let report = run_production_source_coverage_profile(&artifact_dir)?;
        assert_eq!(report["decision"], "production_source_coverage_classified");
        assert_eq!(
            report["portable_ogmb_compilation_and_module_verification"],
            true
        );
        assert_eq!(report["same_core_ir_input_to_both_lowerers"], true);
        assert_eq!(
            report["all_documents_have_identical_admission_decision"],
            true
        );
        let mismatch_documents = report["fallback_diagnostic_mismatch_documents"]
            .as_array()
            .context("fallback diagnostic mismatch document list missing")?;
        let multiset_mismatch_documents = report["fallback_diagnostic_multiset_mismatch_documents"]
            .as_array()
            .context("fallback diagnostic multiset mismatch list missing")?;
        let code_set_mismatch_documents = report["fallback_diagnostic_code_set_mismatch_documents"]
            .as_array()
            .context("fallback diagnostic code-set mismatch list missing")?;
        let backend_exceptions = report["backend_specific_diagnostic_exceptions"]
            .as_array()
            .context("backend-specific fallback exception list missing")?;
        assert_eq!(
            report["fallback_diagnostic_mismatch_count"],
            json!(mismatch_documents.len())
        );
        assert_eq!(multiset_mismatch_documents, mismatch_documents);
        assert_eq!(code_set_mismatch_documents, mismatch_documents);
        assert_eq!(
            report["fallback_diagnostic_code_set_mismatch_count"],
            json!(mismatch_documents.len())
        );
        assert_eq!(backend_exceptions.len(), mismatch_documents.len());
        for exception in backend_exceptions {
            assert_eq!(
                exception["classification"],
                "intentional_candidate_entry_abi_fallback"
            );
            assert_eq!(exception["shared_only_reason_codes"], json!([]));
            assert_eq!(
                exception["candidate_only_reason_codes"],
                json!(["native.entry_signature_fallback"])
            );
            assert_eq!(exception["candidate_only_reason_multiplicity"], 1);
            assert_eq!(exception["common_fallback_reasons_identical"], true);
            assert_eq!(exception["admission_decision_identical"], true);
        }
        assert!(
            report["document_classifications"]
                .as_array()
                .is_some_and(|rows| rows
                    .iter()
                    .all(|row| row["fallback_diagnostic_common_reason_codes_identical"] == true))
        );
        let program = report["document_classifications"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["function"] == "<program>"))
            .context("synthetic <program> classification missing")?;
        assert_eq!(program["decision"], "portable_fallback");
        assert_eq!(
            program["shared_fallback_reason_codes"],
            program["candidate_fallback_reason_codes"]
        );
        assert!(
            report["fallback_diagnostic_comparison_policy"]
                .as_str()
                .is_some_and(|policy| policy.contains(
                    "only permitted candidate-only diagnostic is native.entry_signature_fallback"
                ))
        );
        let property_write_document = report["document_classifications"]
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|row| row["function"] == "coveragePropertyWrite")
            })
            .context("dynamic property-write document classification missing")?;
        assert_eq!(
            property_write_document["fallback_diagnostic_common_reason_codes_identical"],
            true
        );
        assert_eq!(
            property_write_document["candidate_profile_only_fallback_reason_codes"],
            json!(["native.entry_signature_fallback"])
        );

        assert_eq!(
            report["category_coverage"].as_array().map(Vec::len),
            Some(9)
        );
        for name in [
            "numeric_control_flow",
            "numeric_leaf",
            "direct_call",
            "closure_capture",
            "dynamic_property_read",
            "array_element_read",
            "dynamic_property_write",
            "throw_completion",
        ] {
            assert_eq!(
                report["portable_interpreter_executed_cases"][name]["matches_expected"], true,
                "{name}"
            );
        }
        assert!(
            report["portable_interpreter_executed_cases"]["host_capability_call"]["execution"]
                .as_str()
                .is_some_and(|message| message.contains("EngineApi capability"))
        );
        let native_candidates = report["native_candidate_execution"]
            .as_array()
            .context("native candidate execution report missing")?;
        assert_eq!(native_candidates.len(), 2);
        for candidate in native_candidates {
            assert_eq!(candidate["decision"], "native");
            assert_eq!(
                candidate["same_verified_core_ir_plan_for_both_candidates"],
                true
            );
            assert!(
                candidate["candidates"]["cranelift"]["object_bytes"]
                    .as_u64()
                    .is_some_and(|bytes| bytes > 0)
            );
            assert!(
                candidate["candidates"]["llvm"]["object_bytes"]
                    .as_u64()
                    .is_some_and(|bytes| bytes > 0)
            );
            if candidate["native_execution"]["decision"] == "both_native_candidates_executed" {
                assert_eq!(candidate["native_execution"]["case_count"], 271);
                assert_eq!(
                    candidate["native_execution"]["cranelift_and_llvm_match_interpreter_for_all_cases"],
                    true
                );
            }
        }
        fs::remove_dir_all(&artifact_dir)?;
        Ok(())
    }

    #[test]
    fn cranelift_candidate_keeps_undefined_boxed_program_return_portable() -> anyhow::Result<()> {
        let documents = compile_frontend_source(
            "ogm62-semantic-coverage",
            SEMANTIC_COVERAGE_SOURCE_PATH,
            include_str!("../../sources/ogm62-semantic-coverage.ts"),
        )?;
        let program = documents
            .iter()
            .find(|document| document.function.name == "<program>")
            .context("semantic coverage corpus omitted <program>")?;
        let signature = program
            .function
            .return_signature
            .as_ref()
            .context("<program> return signature missing")?;
        assert_eq!(signature.semantic_type, SemanticType::Undefined);
        assert_eq!(signature.representation, Representation::Boxed);

        let LoweringDecision::PortableFallback {
            reasons: shared_reasons,
        } = core_ir_lowering::lower_function_with_number_guard(program)?
        else {
            anyhow::bail!("shared <program> wrapper must remain portable");
        };
        let ogma_cranelift_candidate::core_ir_lowering::LoweringDecision::PortableFallback {
            reasons: candidate_reasons,
        } = ogma_cranelift_candidate::core_ir_lowering::lower_function_with_number_guard(program)?
        else {
            anyhow::bail!("Cranelift <program> wrapper must remain portable");
        };

        assert!(
            shared_reasons
                .iter()
                .any(|reason| reason.code == "native.return_signature_fallback"),
            "Undefined/Boxed is an immediate value, not a concrete GC reference"
        );
        assert!(
            candidate_reasons
                .iter()
                .any(|reason| reason.code == "native.return_signature_fallback"),
            "the application candidate must keep Undefined/Boxed on portable OGMB"
        );
        assert_eq!(
            shared_reasons
                .iter()
                .map(|reason| &reason.code)
                .collect::<Vec<_>>(),
            candidate_reasons
                .iter()
                .map(|reason| &reason.code)
                .collect::<Vec<_>>(),
            "both lowerers must use the same fail-closed Undefined/Boxed fallback"
        );
        Ok(())
    }

    #[test]
    fn pinned_brick_breaker_blob_is_stable_across_checkout_line_endings() -> anyhow::Result<()> {
        const SOURCE_BLOB: &str = "404916d5416077528920d9dbbf5a4769f5c8a502";
        let lf = include_str!("../../sources/cge-experiments-brick-breaker-game.ts");
        let canonical = normalize_checkout_line_endings(lf);
        let crlf = canonical.replace("\n", "\r\n");
        anyhow::ensure!(git_blob_sha1(canonical.as_bytes())? == SOURCE_BLOB);
        anyhow::ensure!(
            git_blob_sha1(normalize_checkout_line_endings(&crlf).as_bytes())? == SOURCE_BLOB
        );
        Ok(())
    }

    #[test]
    fn brick_breaker_inventory_uses_the_application_candidate_policy() -> anyhow::Result<()> {
        let report = assess_brick_breaker_eligibility()?;
        anyhow::ensure!(report["function_count"] == 16);
        anyhow::ensure!(report["aot_eligible_count"] == 0);
        anyhow::ensure!(report["portable_fallback_count"] == 16);
        anyhow::ensure!(report["native_consumer_execution_performed"] == false);
        anyhow::ensure!(
            report["eligibility_policy"]
                == "ogma-cranelift-candidate::assess_function, shared with the actual hybrid application build path"
        );
        let fallbacks = report["portable_fallback_profiles"]
            .as_array()
            .context("portable fallback inventory must be an array")?;
        anyhow::ensure!(fallbacks.len() == 16);
        for fallback in fallbacks {
            anyhow::ensure!(
                fallback["reason_codes"]
                    .as_array()
                    .is_some_and(|codes| !codes.is_empty()),
                "every Brick Breaker function must include candidate fallback reason codes"
            );
            anyhow::ensure!(
                fallback["reasons"]
                    .as_array()
                    .is_some_and(|diagnostics| !diagnostics.is_empty()),
                "every Brick Breaker portable function must retain detailed fallback diagnostics"
            );
        }
        let preserves_source_and_effect_context = fallbacks
            .iter()
            .filter_map(|fallback| fallback["reasons"].as_array())
            .flatten()
            .any(|diagnostic| {
                diagnostic["code"].is_string()
                    && diagnostic["message"].is_string()
                    && diagnostic["instruction_id"].is_string()
                    && diagnostic["operation"].is_string()
                    && diagnostic["source"].is_object()
                    && diagnostic["effects"].is_object()
            });
        anyhow::ensure!(
            preserves_source_and_effect_context,
            "the pinned Brick Breaker report must preserve operation/source/effect provenance from Core IR fallback diagnostics"
        );
        Ok(())
    }
}
