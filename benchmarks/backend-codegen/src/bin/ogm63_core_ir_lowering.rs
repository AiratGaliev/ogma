//! Execute the OGM-63 Core IR lowering proof against both native candidates.
//!
//! This binary uses the production frontend/compiler, canonical Core IR verifier,
//! OGMB compiler and production interpreter as its semantic oracle. It emits
//! separate PIC object files from one shared native SSA plan and invokes the
//! linked native functions. Dynamic, object, closure, host and exception cases
//! are checked for explicit portable fallback rather than silently approximated.

#[path = "../core_ir_lowering.rs"]
mod core_ir_lowering;

use anyhow::{Context as _, Result, anyhow, bail};
use core_ir_lowering::{
    LoweringDecision, NativeFunction, compile_cranelift, compile_llvm, lower_function,
};
use libloading::Library;
use ogma_core_ir::{
    BlockParameter, EffectDefinition, Effects, ExceptionFlow, FunctionDocument, Terminator,
    parse_and_verify,
};
use ogma_frontend::{ParseRequestOptions, SourceFile, parse};
use ogma_interpreter::{ExecutableModule, ExecutionCompletion, ExecutionOptions};
use ogma_runtime::{Heap, HeapConfig, PropertyDescriptor, PropertyKey, Value, ValueType};
use oxc_allocator::Allocator;
use serde_json::{Value as JsonValue, json};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

type NativeFn0 = unsafe extern "C" fn() -> f64;
type NativeFn2 = unsafe extern "C" fn(f64, f64) -> f64;
type NativeFn3 = unsafe extern "C" fn(f64, f64, f64) -> f64;

#[derive(Clone, Copy)]
enum NativeEntry {
    Zero(NativeFn0),
    Two(NativeFn2),
    Three(NativeFn3),
}

#[derive(Clone, Copy)]
enum RuntimeHelperOperation {
    Add(Value, Value),
    GetProperty(Value, PropertyKey),
    GetElement(Value, Value),
}

struct LoadedNative {
    _library: Library,
    entry: NativeEntry,
}

impl LoadedNative {
    fn load(path: &Path, function: &NativeFunction) -> Result<Self> {
        let library = unsafe { Library::new(path) }
            .with_context(|| format!("load native library {}", path.display()))?;
        let mut symbol = function.symbol.as_bytes().to_vec();
        symbol.push(0);
        let entry = unsafe {
            match function.parameters.len() {
                0 => NativeEntry::Zero(
                    *library
                        .get::<NativeFn0>(symbol.as_slice())
                        .with_context(|| format!("resolve {}", function.symbol))?,
                ),
                2 => NativeEntry::Two(
                    *library
                        .get::<NativeFn2>(symbol.as_slice())
                        .with_context(|| format!("resolve {}", function.symbol))?,
                ),
                3 => NativeEntry::Three(
                    *library
                        .get::<NativeFn3>(symbol.as_slice())
                        .with_context(|| format!("resolve {}", function.symbol))?,
                ),
                count => bail!("test harness has no native invocation ABI for {count} parameters"),
            }
        };
        Ok(Self {
            _library: library,
            entry,
        })
    }

    fn invoke(&self, arguments: &[f64]) -> Result<f64> {
        let result = unsafe {
            match self.entry {
                NativeEntry::Zero(function) if arguments.is_empty() => function(),
                NativeEntry::Two(function) if arguments.len() == 2 => {
                    function(arguments[0], arguments[1])
                }
                NativeEntry::Three(function) if arguments.len() == 3 => {
                    function(arguments[0], arguments[1], arguments[2])
                }
                _ => bail!(
                    "native invocation arguments do not match the verified function signature"
                ),
            }
        };
        Ok(result)
    }
}

fn repo_root() -> Result<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .context("resolve repository root from the backend-codegen manifest directory")
}

fn load_fixture(root: &Path, relative: &str) -> Result<FunctionDocument> {
    let content = fs::read_to_string(root.join(relative))
        .with_context(|| format!("read Core IR fixture {relative}"))?;
    parse_and_verify(&content).map_err(|diagnostics| {
        anyhow!("Core IR fixture {relative} failed verification: {diagnostics:?}")
    })
}

fn compile_source_documents() -> Result<Vec<FunctionDocument>> {
    const SOURCE_PATH: &str = "benchmarks/backend-codegen/sources/ogm63-source-branch.js";
    let source_text = include_str!("../../sources/ogm63-source-branch.js");
    let allocator = Allocator::default();
    let source = SourceFile::new("ogm63-source-branch", SOURCE_PATH, None, source_text)
        .context("construct OGM-63 source workload")?;
    let parsed = parse(&allocator, &source, ParseRequestOptions::default())
        .map_err(|error| anyhow!("production frontend failed to parse OGM-63 source: {error:?}"))?;
    let compiled = ogma_compiler::compile(&parsed)
        .map_err(|error| anyhow!("production compiler failed to lower OGM-63 source: {error:?}"))?;
    Ok(compiled.functions)
}

fn native_branch_document(root: &Path) -> Result<FunctionDocument> {
    let mut document = load_fixture(root, "tests/core-ir/fixtures/positive-ssa-branch.json")?;
    let comparison = document
        .function
        .blocks
        .first_mut()
        .and_then(|block| block.instructions.first_mut())
        .context("native branch comparison fixture missing")?;
    let mut constant = comparison.clone();
    constant.id = "source_attr_constant".to_owned();
    constant.op = "js.constant".to_owned();
    constant.operands.clear();
    constant.result = Some(ogma_core_ir::ValueDefinition {
        id: "source_attr_value".to_owned(),
        kind: "value".to_owned(),
        semantic_type: ogma_core_ir::SemanticType::Number,
        representation: ogma_core_ir::Representation::F64,
    });
    constant.attributes = BTreeMap::from([
        ("literal".to_owned(), JsonValue::String("number".to_owned())),
        ("value".to_owned(), JsonValue::Number(42.into())),
    ]);
    constant.effects = Effects::default();
    constant.effect_in = None;
    constant.effect_out = None;
    constant.exception = None;
    document.function.blocks[0].instructions.push(constant);
    let serialized = serde_json::to_string(&document)?;
    parse_and_verify(&serialized).map_err(|diagnostics| {
        anyhow!("native branch fixture with source attributes is invalid: {diagnostics:?}")
    })
}

fn number_truthiness_document(root: &Path) -> Result<FunctionDocument> {
    let mut document = load_fixture(root, "tests/core-ir/fixtures/positive-ssa-branch.json")?;
    document.function.id = "fn_number_truthiness".to_owned();
    document.function.name = "sample_number_truthiness".to_owned();
    let entry = document
        .function
        .blocks
        .iter_mut()
        .find(|block| block.id == "entry")
        .context("number-truthiness entry block missing")?;
    let instruction = entry
        .instructions
        .first_mut()
        .context("number-truthiness comparison template missing")?;
    instruction.id = "number_truthiness".to_owned();
    instruction.op = "js.to_boolean".to_owned();
    instruction.operands = vec!["arg_left".to_owned()];
    instruction.attributes.clear();
    let serialized = serde_json::to_string(&document)?;
    parse_and_verify(&serialized).map_err(|diagnostics| {
        anyhow!("number-truthiness Core IR fixture is invalid: {diagnostics:?}")
    })
}

fn boolean_to_number_and_mixed_equality_document(root: &Path) -> Result<FunctionDocument> {
    let mut document = load_fixture(root, "tests/core-ir/fixtures/positive-ssa-branch.json")?;
    document.function.id = "fn_boolean_to_number".to_owned();
    document.function.name = "sample_boolean_to_number".to_owned();

    let mut entry = document
        .function
        .blocks
        .first()
        .cloned()
        .context("Boolean ToNumber entry block missing")?;
    let source = entry
        .instructions
        .first()
        .context("Boolean ToNumber source instruction missing")?
        .source
        .clone();
    document.function.effect_entry = Some("e0".to_owned());
    entry
        .parameters
        .push(BlockParameter::Effect(EffectDefinition {
            id: "e0".to_owned(),
            kind: "effect".to_owned(),
        }));

    let mut to_boolean = entry.instructions[0].clone();
    to_boolean.id = "to_boolean".to_owned();
    to_boolean.op = "js.to_boolean".to_owned();
    to_boolean.operands = vec!["arg_left".to_owned()];
    to_boolean.result.as_mut().unwrap().id = "truthy".to_owned();
    to_boolean.attributes.clear();

    let mut to_number = to_boolean.clone();
    to_number.id = "to_number".to_owned();
    to_number.op = "js.to_number".to_owned();
    to_number.operands = vec!["truthy".to_owned()];
    to_number.result.as_mut().unwrap().id = "boolean_number".to_owned();
    to_number.result.as_mut().unwrap().semantic_type = ogma_core_ir::SemanticType::Number;
    to_number.result.as_mut().unwrap().representation = ogma_core_ir::Representation::F64;
    to_number.effects = Effects {
        may_allocate: true,
        may_gc: true,
        may_throw: true,
        may_suspend: false,
        may_call_host: true,
        may_reenter: true,
        may_mutate_shape: true,
    };
    to_number.effect_in = Some("e0".to_owned());
    to_number.effect_out = Some("e1".to_owned());
    to_number.exception = Some(ExceptionFlow::Propagate);

    let mut strict_equal = to_boolean.clone();
    strict_equal.id = "mixed_strict_equal".to_owned();
    strict_equal.op = "js.strict_equal".to_owned();
    strict_equal.operands = vec!["truthy".to_owned(), "arg_right".to_owned()];
    strict_equal.result.as_mut().unwrap().id = "mixed_equal".to_owned();
    strict_equal.attributes.clear();

    entry.instructions = vec![to_boolean, to_number, strict_equal];
    entry.terminator = Terminator::Return {
        value: Some("boolean_number".to_owned()),
        source,
    };
    document.function.blocks = vec![entry];

    let serialized = serde_json::to_string(&document)?;
    parse_and_verify(&serialized).map_err(|diagnostics| {
        anyhow!("Boolean ToNumber/mixed strict-equality Core IR is invalid: {diagnostics:?}")
    })
}

fn boolean_truthiness_document(root: &Path) -> Result<FunctionDocument> {
    let mut document = load_fixture(root, "tests/core-ir/fixtures/positive-ssa-branch.json")?;
    document.function.id = "fn_boolean_truthiness".to_owned();
    document.function.name = "sample_boolean_truthiness".to_owned();
    let entry = document
        .function
        .blocks
        .iter_mut()
        .find(|block| block.id == "entry")
        .context("boolean-truthiness entry block missing")?;
    let mut instruction = entry
        .instructions
        .first()
        .cloned()
        .context("boolean-truthiness comparison template missing")?;
    instruction.id = "boolean_truthiness".to_owned();
    instruction.op = "js.to_boolean".to_owned();
    instruction.operands = vec!["same".to_owned()];
    instruction.result.as_mut().unwrap().id = "truthy".to_owned();
    instruction.attributes.clear();
    entry.instructions.push(instruction);
    match &mut entry.terminator {
        Terminator::Branch { condition, .. } => *condition = "truthy".to_owned(),
        _ => bail!("boolean-truthiness fixture must retain its branch terminator"),
    }
    let serialized = serde_json::to_string(&document)?;
    parse_and_verify(&serialized).map_err(|diagnostics| {
        anyhow!("boolean-truthiness Core IR fixture is invalid: {diagnostics:?}")
    })
}

fn effectful_numeric_less_than_document(root: &Path) -> Result<FunctionDocument> {
    let mut document = load_fixture(root, "tests/core-ir/fixtures/positive-ssa-branch.json")?;
    let function = &mut document.function;
    function.id = "fn_effectful_less_than".to_owned();
    function.name = "sample_effectful_less_than".to_owned();
    function.effect_entry = Some("e0".to_owned());

    let entry = function
        .blocks
        .iter_mut()
        .find(|block| block.id == "entry")
        .context("effectful numeric comparison entry block missing")?;
    entry
        .parameters
        .push(BlockParameter::Effect(EffectDefinition {
            id: "e0".to_owned(),
            kind: "effect".to_owned(),
        }));

    let comparison = entry
        .instructions
        .first_mut()
        .context("effectful numeric comparison instruction missing")?;
    comparison.op = "js.less_than".to_owned();
    comparison.effects = Effects {
        may_allocate: true,
        may_gc: true,
        may_throw: true,
        may_suspend: false,
        may_call_host: true,
        may_reenter: true,
        may_mutate_shape: true,
    };
    comparison.effect_in = Some("e0".to_owned());
    comparison.effect_out = Some("e1".to_owned());
    comparison.exception = Some(ExceptionFlow::Propagate);

    match &mut entry.terminator {
        Terminator::Branch {
            then_edge,
            else_edge,
            ..
        } => {
            then_edge.arguments.push("e1".to_owned());
            else_edge.arguments.push("e1".to_owned());
        }
        _ => bail!("effectful numeric comparison requires a branch terminator"),
    }

    for (block_id, effect_id) in [("left_block", "e_left"), ("right_block", "e_right")] {
        let block = function
            .blocks
            .iter_mut()
            .find(|block| block.id == block_id)
            .with_context(|| format!("effectful comparison successor {block_id} missing"))?;
        block
            .parameters
            .push(BlockParameter::Effect(EffectDefinition {
                id: effect_id.to_owned(),
                kind: "effect".to_owned(),
            }));
    }

    let serialized = serde_json::to_string(&document)?;
    parse_and_verify(&serialized).map_err(|diagnostics| {
        anyhow!("effectful Number/F64 less-than fixture is invalid: {diagnostics:?}")
    })
}

fn numeric_loop_document(root: &Path) -> Result<FunctionDocument> {
    let mut document = load_fixture(
        root,
        "tests/core-ir/fixtures/positive-loop-carried-values.json",
    )?;
    document.function.id = "fn_numeric_loop".to_owned();
    document.function.name = "sample_numeric_loop".to_owned();
    Ok(document)
}

fn effectful_numeric_arithmetic_document(root: &Path) -> Result<FunctionDocument> {
    let mut document = load_fixture(root, "tests/core-ir/fixtures/positive-ssa-branch.json")?;
    let function = &mut document.function;
    function.id = "fn_effectful_arithmetic".to_owned();
    function.name = "sample_effectful_subtract_multiply_add".to_owned();
    function.effect_entry = Some("e0".to_owned());

    let mut entry = function.blocks[0].clone();
    let source = entry
        .instructions
        .first()
        .context("numeric arithmetic source instruction missing")?
        .source
        .clone();
    entry
        .parameters
        .push(BlockParameter::Effect(EffectDefinition {
            id: "e0".to_owned(),
            kind: "effect".to_owned(),
        }));

    let mut subtract = entry
        .instructions
        .first()
        .context("numeric arithmetic subtraction template missing")?
        .clone();
    subtract.id = "subtract".to_owned();
    subtract.op = "js.subtract".to_owned();
    subtract.operands = vec!["arg_left".to_owned(), "arg_right".to_owned()];
    let subtract_result = subtract
        .result
        .as_mut()
        .context("numeric subtraction result missing")?;
    subtract_result.id = "difference".to_owned();
    subtract_result.semantic_type = ogma_core_ir::SemanticType::Number;
    subtract_result.representation = ogma_core_ir::Representation::F64;
    subtract.attributes.clear();
    subtract.effects = Effects {
        may_allocate: true,
        may_gc: true,
        may_throw: true,
        may_suspend: false,
        may_call_host: true,
        may_reenter: true,
        may_mutate_shape: true,
    };
    subtract.effect_in = Some("e0".to_owned());
    subtract.effect_out = Some("e1".to_owned());
    subtract.exception = Some(ExceptionFlow::Propagate);

    let mut multiply = subtract.clone();
    multiply.id = "multiply".to_owned();
    multiply.op = "js.multiply".to_owned();
    multiply.operands = vec!["difference".to_owned(), "arg_right".to_owned()];
    multiply
        .result
        .as_mut()
        .context("numeric multiplication result missing")?
        .id = "product".to_owned();
    multiply.effect_in = Some("e1".to_owned());
    multiply.effect_out = Some("e2".to_owned());

    let mut add = multiply.clone();
    add.id = "add".to_owned();
    add.op = "js.add".to_owned();
    add.operands = vec!["product".to_owned(), "arg_left".to_owned()];
    let add_result = add
        .result
        .as_mut()
        .context("numeric addition result missing")?;
    add_result.id = "sum".to_owned();
    add_result.semantic_type = ogma_core_ir::SemanticType::Dynamic;
    add_result.representation = ogma_core_ir::Representation::Boxed;
    add.effect_in = Some("e2".to_owned());
    add.effect_out = Some("e3".to_owned());

    let mut convert_add = add.clone();
    convert_add.id = "convert_add".to_owned();
    convert_add.op = "js.to_number".to_owned();
    convert_add.operands = vec!["sum".to_owned()];
    let convert_result = convert_add
        .result
        .as_mut()
        .context("numeric addition conversion result missing")?;
    convert_result.id = "converted_sum".to_owned();
    convert_result.semantic_type = ogma_core_ir::SemanticType::Number;
    convert_result.representation = ogma_core_ir::Representation::F64;
    convert_add.effect_in = Some("e3".to_owned());
    convert_add.effect_out = Some("e4".to_owned());

    entry.instructions = vec![subtract, multiply, add, convert_add];
    entry.terminator = Terminator::Jump {
        target: "return_block".to_owned(),
        arguments: vec!["converted_sum".to_owned(), "e4".to_owned()],
        source: source.clone(),
    };
    let return_block = ogma_core_ir::BasicBlock {
        id: "return_block".to_owned(),
        parameters: vec![
            BlockParameter::Value(ogma_core_ir::ValueDefinition {
                id: "return_value".to_owned(),
                kind: "value".to_owned(),
                semantic_type: ogma_core_ir::SemanticType::Number,
                representation: ogma_core_ir::Representation::F64,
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
            source,
        },
    };

    function.blocks = vec![entry, return_block];
    let serialized = serde_json::to_string(&document)?;
    parse_and_verify(&serialized).map_err(|diagnostics| {
        anyhow!("effectful Number/F64 arithmetic fixture is invalid: {diagnostics:?}")
    })
}

fn dynamic_numeric_arithmetic_document(root: &Path, operation: &str) -> Result<FunctionDocument> {
    if !matches!(operation, "js.add" | "js.subtract" | "js.multiply") {
        bail!("unsupported synthetic numeric arithmetic operation {operation}");
    }
    let mut document = load_fixture(
        root,
        "tests/core-ir/fixtures/positive-dynamic-exception.json",
    )?;
    let suffix = operation.strip_prefix("js.").unwrap_or(operation);
    document.function.id = format!("fn_dynamic_{suffix}");
    document.function.name = format!("sample_dynamic_{suffix}");
    let return_signature = document
        .function
        .return_signature
        .as_mut()
        .context("dynamic arithmetic return signature missing")?;
    return_signature.semantic_type = if operation == "js.add" {
        ogma_core_ir::SemanticType::Dynamic
    } else {
        ogma_core_ir::SemanticType::Number
    };
    return_signature.representation = ogma_core_ir::Representation::Boxed;
    let instruction = document
        .function
        .blocks
        .first_mut()
        .and_then(|block| block.instructions.first_mut())
        .context("dynamic arithmetic instruction missing")?;
    instruction.op = operation.to_owned();
    instruction.operands = vec!["lhs".to_owned(), "rhs".to_owned()];
    let result = instruction
        .result
        .as_mut()
        .context("dynamic arithmetic result missing")?;
    result.semantic_type = if operation == "js.add" {
        ogma_core_ir::SemanticType::Dynamic
    } else {
        ogma_core_ir::SemanticType::Number
    };
    result.representation = ogma_core_ir::Representation::Boxed;
    instruction.attributes.clear();
    let return_value = match &mut document
        .function
        .blocks
        .get_mut(1)
        .context("dynamic arithmetic return block missing")?
        .parameters[0]
    {
        BlockParameter::Value(value) => value,
        BlockParameter::Effect(_) => bail!("dynamic arithmetic return block starts with an effect"),
    };
    return_value.semantic_type = if operation == "js.add" {
        ogma_core_ir::SemanticType::Dynamic
    } else {
        ogma_core_ir::SemanticType::Number
    };
    return_value.representation = ogma_core_ir::Representation::Boxed;
    let serialized = serde_json::to_string(&document)?;
    parse_and_verify(&serialized).map_err(|diagnostics| {
        anyhow!("synthetic dynamic {operation} Core IR is invalid: {diagnostics:?}")
    })
}

fn dynamic_property_access_document(root: &Path, operation: &str) -> Result<FunctionDocument> {
    if !matches!(operation, "js.get_property" | "js.get_element") {
        bail!("unsupported synthetic dynamic property operation {operation}");
    }
    let mut document = load_fixture(
        root,
        "tests/core-ir/fixtures/positive-dynamic-exception.json",
    )?;
    let suffix = operation.strip_prefix("js.").unwrap_or(operation);
    document.function.id = format!("fn_{suffix}");
    document.function.name = format!("sample_{suffix}");
    let instruction = document
        .function
        .blocks
        .first_mut()
        .and_then(|block| block.instructions.first_mut())
        .context("dynamic property fixture instruction missing")?;
    instruction.op = operation.to_owned();
    instruction.operands = if operation == "js.get_property" {
        vec!["lhs".to_owned()]
    } else {
        vec!["lhs".to_owned(), "rhs".to_owned()]
    };
    instruction.attributes.clear();
    if operation == "js.get_property" {
        instruction
            .attributes
            .insert("key".to_owned(), JsonValue::String("label".to_owned()));
    }
    let serialized = serde_json::to_string(&document)?;
    parse_and_verify(&serialized)
        .map_err(|diagnostics| anyhow!("synthetic {operation} Core IR is invalid: {diagnostics:?}"))
}

fn compile_portable_module(documents: &[FunctionDocument]) -> Result<ExecutableModule> {
    let compiled = ogma_compiler::bytecode::compile_functions(documents)
        .map_err(|errors| anyhow!("Core IR to portable OGMB compilation failed: {errors:?}"))?;
    let artifacts = compiled
        .iter()
        .map(|function| function.artifact.bytes.as_slice())
        .collect::<Vec<_>>();
    ExecutableModule::load(artifacts)
        .map_err(|error| anyhow!("production interpreter rejected generated OGMB: {error:?}"))
}

fn interpreter_result(
    documents: &[FunctionDocument],
    function_name: &str,
    arguments: &[f64],
) -> Result<f64> {
    let module = compile_portable_module(documents)?;
    let function_id = module
        .functions()
        .into_iter()
        .find(|function| function.name == function_name)
        .map(|function| function.id)
        .with_context(|| format!("portable module has no function named {function_name}"))?;
    let mut heap = Heap::new(HeapConfig::default())
        .context("create production Runtime heap for interpreter oracle")?;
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
        .map_err(|error| anyhow!("production interpreter failed for {function_name}: {error:?}"))?;
    match report.completion {
        ExecutionCompletion::Return(value) => value.as_number().with_context(|| {
            format!("production interpreter returned a non-Number from {function_name}")
        }),
        ExecutionCompletion::Throw(value) => {
            bail!("production interpreter threw from {function_name}: {value:?}")
        }
        ExecutionCompletion::Interrupted(reason) => {
            bail!("production interpreter interrupted {function_name}: {reason:?}")
        }
    }
}

#[cfg(test)]
fn portable_document_without_local_handlers(
    mut document: FunctionDocument,
) -> Result<FunctionDocument> {
    let handler_ids = document
        .function
        .blocks
        .iter()
        .filter(|block| block.exception_parameter.is_some())
        .map(|block| block.id.clone())
        .collect::<std::collections::HashSet<_>>();
    for block in &mut document.function.blocks {
        for instruction in &mut block.instructions {
            if let Some(ExceptionFlow::Edge { target, .. }) = &instruction.exception
                && handler_ids.contains(target)
            {
                instruction.exception = Some(ExceptionFlow::Propagate);
            }
        }
    }
    document
        .function
        .blocks
        .retain(|block| !handler_ids.contains(&block.id));
    let serialized = serde_json::to_string(&document)?;
    parse_and_verify(&serialized)
        .map_err(|diagnostics| anyhow!("invalid portable fallback test document: {diagnostics:?}"))
}

#[cfg(test)]
fn execute_portable_values(
    document: &FunctionDocument,
    heap: &mut Heap,
    arguments: &[Value],
) -> Result<ExecutionCompletion> {
    let module = compile_portable_module(std::slice::from_ref(document))?;
    let function_id = module
        .functions()
        .into_iter()
        .find(|function| function.name == document.function.name)
        .map(|function| function.id)
        .with_context(|| {
            format!(
                "portable module has no function named {}",
                document.function.name
            )
        })?;
    let report = module
        .execute_without_host(heap, &function_id, arguments, ExecutionOptions::default())
        .map_err(|error| {
            anyhow!(
                "production interpreter failed for {}: {error:?}",
                document.function.name
            )
        })?;
    Ok(report.completion)
}

fn link_object(object: &Path, shared: &Path) -> Result<()> {
    let output = Command::new("cc")
        .arg("-shared")
        .arg("-o")
        .arg(shared)
        .arg(object)
        .output()
        .context("invoke the target C linker for native proof object")?;
    if !output.status.success() {
        bail!(
            "linking {} failed: {}",
            object.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

fn native_artifact(
    backend: &str,
    function: &NativeFunction,
    directory: &Path,
) -> Result<(LoadedNative, u64, u64, u64)> {
    let stem = format!("{backend}-{}", function.id);
    let object = directory.join(format!("{stem}.o"));
    let shared = directory.join(format!("{stem}.so"));
    let compile_ns = match backend {
        "cranelift" => compile_cranelift(function, &object)?,
        "llvm" => compile_llvm(function, &object)?,
        _ => bail!("unknown native candidate {backend}"),
    };
    let object_bytes = fs::metadata(&object)?.len();
    link_object(&object, &shared)?;
    let shared_bytes = fs::metadata(&shared)?.len();
    let loaded = LoadedNative::load(&shared, function)?;
    Ok((loaded, compile_ns, object_bytes, shared_bytes))
}

fn assert_same_number(expected: f64, actual: f64, context: &str) -> Result<()> {
    if expected.to_bits() != actual.to_bits() {
        bail!(
            "{context}: native/interpreter mismatch (expected bits 0x{:016x}, got 0x{:016x})",
            expected.to_bits(),
            actual.to_bits()
        );
    }
    Ok(())
}

fn update_checksum(checksum: u64, result_bits: u64, iteration: u64) -> u64 {
    checksum.rotate_left(9)
        ^ result_bits.wrapping_add(iteration.wrapping_mul(0x9e37_79b9_7f4a_7c15))
}

fn benchmark_native(
    entry: &LoadedNative,
    cases: &[Vec<f64>],
    iterations: u64,
) -> Result<(u128, u64)> {
    if cases.is_empty() {
        bail!("native benchmark requires at least one input case");
    }
    for index in 0..100_u64 {
        let arguments = &cases[(index % cases.len() as u64) as usize];
        std::hint::black_box(entry.invoke(std::hint::black_box(arguments))?);
    }
    let started = Instant::now();
    let mut checksum = 0_u64;
    for index in 0..iterations {
        let arguments = &cases[(index % cases.len() as u64) as usize];
        let result = std::hint::black_box(entry.invoke(std::hint::black_box(arguments))?);
        checksum = update_checksum(checksum, result.to_bits(), index);
    }
    Ok((started.elapsed().as_nanos(), checksum))
}

fn benchmark_interpreter(
    documents: &[FunctionDocument],
    function_name: &str,
    cases: &[Vec<f64>],
    iterations: u64,
) -> Result<(u128, u64, serde_json::Value)> {
    if cases.is_empty() {
        bail!("interpreter benchmark requires at least one input case");
    }
    let module = compile_portable_module(documents)?;
    let function_id = module
        .functions()
        .into_iter()
        .find(|function| function.name == function_name)
        .map(|function| function.id)
        .with_context(|| format!("portable module has no function named {function_name}"))?;
    let mut heap = Heap::new(HeapConfig::default())
        .context("create production Runtime heap for interpreter benchmark")?;
    let value_cases = cases
        .iter()
        .map(|arguments| {
            arguments
                .iter()
                .copied()
                .map(Value::number)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();

    for index in 0..100_u64 {
        let values = &value_cases[(index % value_cases.len() as u64) as usize];
        let warmup = module
            .execute_without_host(
                &mut heap,
                &function_id,
                std::hint::black_box(values),
                ExecutionOptions::default(),
            )
            .map_err(|error| anyhow!("production interpreter warmup failed: {error:?}"))?;
        if !matches!(warmup.completion, ExecutionCompletion::Return(_)) {
            bail!("production interpreter warmup did not return normally");
        }
    }

    let heap_before = heap.stats();
    let started = Instant::now();
    let mut checksum = 0_u64;
    for index in 0..iterations {
        let values = &value_cases[(index % value_cases.len() as u64) as usize];
        let report = module
            .execute_without_host(
                &mut heap,
                &function_id,
                std::hint::black_box(values),
                ExecutionOptions::default(),
            )
            .map_err(|error| anyhow!("production interpreter benchmark failed: {error:?}"))?;
        match report.completion {
            ExecutionCompletion::Return(value) => {
                let result_bits = value
                    .as_number()
                    .context("production interpreter benchmark returned a non-Number")?
                    .to_bits();
                checksum = update_checksum(checksum, result_bits, index);
            }
            ExecutionCompletion::Throw(value) => {
                bail!("production interpreter benchmark threw: {value:?}")
            }
            ExecutionCompletion::Interrupted(reason) => {
                bail!("production interpreter benchmark interrupted: {reason:?}")
            }
        }
    }
    let elapsed_ns = started.elapsed().as_nanos();
    let heap_after = heap.stats();
    let heap_metrics = json!({
        "source": "ogma_runtime::Heap::stats()",
        "scope": "Runtime-managed heap cells and charged heap bytes; excludes Rust allocator metadata, process RSS and host-owned allocations",
        "measurement_window": "timed interpreter iterations after 100 warm-up calls",
        "iterations": iterations,
        "managed_allocations": heap_after.allocations.saturating_sub(heap_before.allocations),
        "reclaimed_objects": heap_after.reclaimed_objects.saturating_sub(heap_before.reclaimed_objects),
        "collections": heap_after.collections.saturating_sub(heap_before.collections),
        "live_objects_before": heap_before.live_objects,
        "live_objects_after": heap_after.live_objects,
        "used_bytes_before": heap_before.used_bytes,
        "used_bytes_after": heap_after.used_bytes,
        "peak_used_bytes_before": heap_before.peak_used_bytes,
        "peak_used_bytes_after": heap_after.peak_used_bytes
    });
    Ok((elapsed_ns, checksum, heap_metrics))
}

fn runtime_helper_value_checksum(heap: &Heap, value: Value) -> Result<u64> {
    match value.value_type() {
        ValueType::Number => Ok(value
            .as_number()
            .context("Runtime helper returned an invalid Number value")?
            .to_bits()),
        ValueType::Boolean => Ok(u8::from(value.as_boolean().unwrap_or(false)) as u64),
        ValueType::Undefined => Ok(0x756e_6465_6669_6e65),
        ValueType::Null => Ok(0x6e75_6c6c),
        ValueType::String => {
            let units = heap.string_utf16(value)?;
            let mut hash = 0xcbf2_9ce4_8422_2325_u64;
            for unit in units {
                hash ^= u64::from(*unit);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            Ok(hash ^ units.len() as u64)
        }
        ValueType::Object | ValueType::Function => {
            bail!("Runtime helper benchmark returned an unsupported managed reference")
        }
    }
}

fn invoke_runtime_helper(heap: &mut Heap, operation: RuntimeHelperOperation) -> Result<Value> {
    match operation {
        RuntimeHelperOperation::Add(left, right) => Ok(heap.js_add(left, right)?),
        RuntimeHelperOperation::GetProperty(object, key) => Ok(heap.get_property(object, key)?),
        RuntimeHelperOperation::GetElement(object, key) => Ok(heap.get_element(object, key)?),
    }
}

fn validate_runtime_helper_case(heap: &Heap, name: &str, value: Value) -> Result<()> {
    match name {
        "js_add_number_number" if value.as_number() == Some(42.0) => Ok(()),
        "js_add_string_number"
            if heap.string_utf16(value)? == "value=42".encode_utf16().collect::<Vec<_>>() =>
        {
            Ok(())
        }
        "js_add_number_string"
            if heap.string_utf16(value)? == "42!".encode_utf16().collect::<Vec<_>>() =>
        {
            Ok(())
        }
        "js_add_boolean_string"
            if heap.string_utf16(value)? == "true!".encode_utf16().collect::<Vec<_>>() =>
        {
            Ok(())
        }
        "js_add_string_unicode"
            if heap.string_utf16(value)? == "value=右".encode_utf16().collect::<Vec<_>>() =>
        {
            Ok(())
        }
        "js_get_property_hit" if value.as_number() == Some(1337.0) => Ok(()),
        "js_get_property_miss" | "js_get_element_miss" if value.is_undefined() => Ok(()),
        "js_get_element_hit" if value.as_number() == Some(77.0) => Ok(()),
        _ => bail!("Runtime helper case {name} returned an unexpected value"),
    }
}

fn percentile_u64(values: &mut [u64], percentile: usize) -> u64 {
    values.sort_unstable();
    let index = ((values.len() * percentile).div_ceil(100)).saturating_sub(1);
    values[index]
}

/// Measure the shared Runtime implementations used by portable dynamic
/// operations. These are direct Rust API calls, not generated native FFI
/// dispatch; that separate boundary remains outside this evidence slice.
fn benchmark_runtime_helper_baselines(iterations: u64, sample_count: usize) -> Result<JsonValue> {
    if iterations == 0 || sample_count == 0 {
        bail!("Runtime helper benchmark requires non-zero iterations and samples");
    }

    let mut samples = Vec::with_capacity(sample_count);
    let mut case_names = Vec::new();
    for sample in 0..sample_count {
        let mut heap = Heap::new(HeapConfig::default())
            .context("create Runtime heap for generic-helper baseline")?;
        let frame = heap.enter_frame()?;

        let object = heap.allocate_object()?;
        heap.frame_root(frame, object)?;
        let answer_key = heap.intern_property_key("answer")?;
        let missing_key = heap.intern_property_key("missing")?;
        if !heap.define_own_property(
            object,
            answer_key,
            PropertyDescriptor::data(Value::number(1337.0), true, true, true),
        )? {
            bail!("could not install Runtime property-helper benchmark fixture");
        }

        let array = heap.allocate_array()?;
        heap.frame_root(frame, array)?;
        heap.write_array_element(array, 0, Value::number(77.0))?;

        let prefix = heap.allocate_string("value=")?;
        heap.frame_root(frame, prefix)?;
        let suffix = heap.allocate_string("!")?;
        heap.frame_root(frame, suffix)?;
        let unicode = heap.allocate_string("右")?;
        heap.frame_root(frame, unicode)?;

        let cases = [
            (
                "js_add_number_number",
                RuntimeHelperOperation::Add(Value::number(19.0), Value::number(23.0)),
            ),
            (
                "js_add_string_number",
                RuntimeHelperOperation::Add(prefix, Value::number(42.0)),
            ),
            (
                "js_add_number_string",
                RuntimeHelperOperation::Add(Value::number(42.0), suffix),
            ),
            (
                "js_add_boolean_string",
                RuntimeHelperOperation::Add(Value::boolean(true), suffix),
            ),
            (
                "js_add_string_unicode",
                RuntimeHelperOperation::Add(prefix, unicode),
            ),
            (
                "js_get_property_hit",
                RuntimeHelperOperation::GetProperty(object, answer_key),
            ),
            (
                "js_get_property_miss",
                RuntimeHelperOperation::GetProperty(object, missing_key),
            ),
            (
                "js_get_element_hit",
                RuntimeHelperOperation::GetElement(array, Value::number(0.0)),
            ),
            (
                "js_get_element_miss",
                RuntimeHelperOperation::GetElement(array, Value::number(9.0)),
            ),
        ];
        if sample == 0 {
            case_names = cases.iter().map(|(name, _)| *name).collect::<Vec<_>>();
        }

        for (name, operation) in cases {
            let value = invoke_runtime_helper(&mut heap, operation)?;
            validate_runtime_helper_case(&heap, name, value)?;
            std::hint::black_box(runtime_helper_value_checksum(&heap, value)?);
        }

        for index in 0..100_u64 {
            let (_, operation) = cases[(index % cases.len() as u64) as usize];
            let warmup = invoke_runtime_helper(&mut heap, operation)?;
            std::hint::black_box(runtime_helper_value_checksum(&heap, warmup)?);
        }

        let heap_before = heap.stats();
        let started = Instant::now();
        let mut checksum = 0_u64;
        let mut js_add_calls = 0_u64;
        let mut property_read_calls = 0_u64;
        let mut element_read_calls = 0_u64;
        for index in 0..iterations {
            let (_, operation) = cases[(index % cases.len() as u64) as usize];
            match operation {
                RuntimeHelperOperation::Add(_, _) => js_add_calls += 1,
                RuntimeHelperOperation::GetProperty(_, _) => property_read_calls += 1,
                RuntimeHelperOperation::GetElement(_, _) => element_read_calls += 1,
            }
            let value = std::hint::black_box(invoke_runtime_helper(
                &mut heap,
                std::hint::black_box(operation),
            )?);
            let result_hash = runtime_helper_value_checksum(&heap, value)?;
            checksum = update_checksum(checksum, result_hash, index);
        }
        let elapsed_ns = started.elapsed().as_nanos();
        let heap_after = heap.stats();
        heap.leave_frame(frame)?;

        samples.push(json!({
            "sample": sample,
            "iterations": iterations,
            "elapsed_ns": elapsed_ns,
            "nanoseconds_per_call": elapsed_ns as f64 / iterations as f64,
            "helper_calls": iterations,
            "helper_call_counts": {
                "Heap::js_add": js_add_calls,
                "Heap::get_property": property_read_calls,
                "Heap::get_element": element_read_calls
            },
            "managed_allocations": heap_after.allocations.saturating_sub(heap_before.allocations),
            "reclaimed_objects": heap_after.reclaimed_objects.saturating_sub(heap_before.reclaimed_objects),
            "collections": heap_after.collections.saturating_sub(heap_before.collections),
            "used_bytes_before": heap_before.used_bytes,
            "used_bytes_after": heap_after.used_bytes,
            "peak_used_bytes_before": heap_before.peak_used_bytes,
            "peak_used_bytes_after": heap_after.peak_used_bytes,
            "checksum": checksum
        }));
    }

    let mut elapsed = samples
        .iter()
        .map(|sample| sample["elapsed_ns"].as_u64().unwrap_or_default())
        .collect::<Vec<_>>();
    let mut allocations = samples
        .iter()
        .map(|sample| sample["managed_allocations"].as_u64().unwrap_or_default())
        .collect::<Vec<_>>();
    let mut collections = samples
        .iter()
        .map(|sample| sample["collections"].as_u64().unwrap_or_default())
        .collect::<Vec<_>>();
    let median_elapsed_ns = percentile_u64(&mut elapsed, 50);
    let p95_elapsed_ns = percentile_u64(&mut elapsed, 95);
    let median_managed_allocations = percentile_u64(&mut allocations, 50);
    let p95_managed_allocations = percentile_u64(&mut allocations, 95);
    let median_collections = percentile_u64(&mut collections, 50);
    let p95_collections = percentile_u64(&mut collections, 95);

    Ok(json!({
        "baseline": "generic_runtime_helper",
        "measurement_kind": "direct_runtime_method_invocation",
        "native_ffi_dispatch_measured": false,
        "semantic_oracle": "ogma_runtime::Heap",
        "input_schedule": "round_robin_verified_primitive_and_property_cases",
        "cases": case_names,
        "iterations_per_sample": iterations,
        "sample_count": sample_count,
        "elapsed_ns_median": median_elapsed_ns,
        "elapsed_ns_p95": p95_elapsed_ns,
        "nanoseconds_per_call_median": median_elapsed_ns as f64 / iterations as f64,
        "helper_calls_per_sample": iterations,
        "managed_allocations_per_sample_median": median_managed_allocations,
        "managed_allocations_per_sample_p95": p95_managed_allocations,
        "collections_per_sample_median": median_collections,
        "collections_per_sample_p95": p95_collections,
        "allocation_accounting": "ogma_runtime::Heap::stats() deltas after 100 warm-up calls; Runtime-managed cells only",
        "samples": samples,
        "limitations": [
            "This measures direct calls to shared Runtime APIs, not an emitted native-to-Runtime ABI trampoline.",
            "Object-to-primitive coercion remains unsupported by the current M1 Runtime object model.",
            "Property/element reads exercise the generic Runtime lookup paths; no native shape guard, inline cache or native miss stub is claimed."
        ]
    }))
}

fn native_plan(document: &FunctionDocument) -> Result<NativeFunction> {
    match lower_function(document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            bail!(
                "expected native eligibility for {} but got portable fallback: {reasons:?}",
                document.function.name
            )
        }
    }
}

fn fallback_summary(documents: &[FunctionDocument]) -> Result<Vec<serde_json::Value>> {
    let mut result = Vec::new();
    for document in documents {
        match lower_function(document)? {
            LoweringDecision::Native { function } => {
                result.push(json!({
                    "function": function.name,
                    "decision": "native",
                    "symbol": function.symbol,
                    "inline_operation_count": function.inline_operation_count
                }));
            }
            LoweringDecision::PortableFallback { reasons } => {
                result.push(json!({
                    "function": document.function.name,
                    "decision": "portable_ogmb_interpreter",
                    "reasons": reasons
                }));
            }
        }
    }
    Ok(result)
}

fn run_native_comparison(
    work_directory: &Path,
    documents: &[FunctionDocument],
    function_name: &str,
    cases: &[Vec<f64>],
) -> Result<serde_json::Value> {
    let document = documents
        .iter()
        .find(|item| item.function.name == function_name)
        .with_context(|| format!("Core IR function {function_name} is missing"))?;
    let function = native_plan(document)?;

    let mut results = Vec::new();
    for arguments in cases {
        let expected = interpreter_result(documents, function_name, arguments)?;
        results.push(json!({
            "arguments_bits": arguments.iter().map(|value| format!("0x{:016x}", value.to_bits())).collect::<Vec<_>>(),
            "interpreter_result_bits": format!("0x{:016x}", expected.to_bits())
        }));
    }

    let mut candidates = Vec::new();
    for backend in ["cranelift", "llvm"] {
        let (entry, compile_ns, object_bytes, shared_bytes) =
            native_artifact(backend, &function, work_directory)?;
        let mut checked_results = Vec::new();
        for (index, arguments) in cases.iter().enumerate() {
            let actual = entry.invoke(arguments)?;
            let expected = interpreter_result(documents, function_name, arguments)?;
            assert_same_number(
                expected,
                actual,
                &format!("{backend}/{function_name}/case-{index}"),
            )?;
            checked_results.push(json!({
                "case": index,
                "result_bits": format!("0x{:016x}", actual.to_bits()),
                "matches_interpreter": true
            }));
        }
        let iterations = 20_000_u64;
        let sample_count = 5_usize;
        let mut native_samples = Vec::with_capacity(sample_count);
        let mut interpreter_samples = Vec::with_capacity(sample_count);
        for sample in 0..sample_count {
            let (native_elapsed_ns, native_checksum) = benchmark_native(&entry, cases, iterations)?;
            let (interpreter_elapsed_ns, interpreter_checksum, interpreter_heap_metrics) =
                benchmark_interpreter(documents, function_name, cases, iterations)?;
            if native_checksum != interpreter_checksum {
                bail!(
                    "{backend}/{function_name} sample {sample} input schedule diverged from interpreter oracle: native checksum 0x{native_checksum:016x}, interpreter checksum 0x{interpreter_checksum:016x}"
                );
            }
            native_samples.push(json!({
                "sample": sample,
                "elapsed_ns": native_elapsed_ns,
                "nanoseconds_per_call": native_elapsed_ns as f64 / iterations as f64,
                "checksum": native_checksum
            }));
            interpreter_samples.push(json!({
                "sample": sample,
                "elapsed_ns": interpreter_elapsed_ns,
                "nanoseconds_per_call": interpreter_elapsed_ns as f64 / iterations as f64,
                "checksum": interpreter_checksum,
                "runtime_heap": interpreter_heap_metrics
            }));
        }
        let mut native_elapsed = native_samples
            .iter()
            .map(|sample| sample["elapsed_ns"].as_u64().unwrap_or_default())
            .collect::<Vec<_>>();
        let mut interpreter_elapsed = interpreter_samples
            .iter()
            .map(|sample| sample["elapsed_ns"].as_u64().unwrap_or_default())
            .collect::<Vec<_>>();
        native_elapsed.sort_unstable();
        interpreter_elapsed.sort_unstable();
        let native_median_ns = native_elapsed[native_elapsed.len() / 2];
        let interpreter_median_ns = interpreter_elapsed[interpreter_elapsed.len() / 2];
        let native_p95_ns =
            native_elapsed[((native_elapsed.len() * 95).div_ceil(100)).saturating_sub(1)];
        let interpreter_p95_ns =
            interpreter_elapsed[((interpreter_elapsed.len() * 95).div_ceil(100)).saturating_sub(1)];
        let native_checksum = native_samples[0]["checksum"].as_u64().unwrap_or_default();
        let interpreter_checksum = interpreter_samples[0]["checksum"]
            .as_u64()
            .unwrap_or_default();
        let mut managed_allocation_samples = interpreter_samples
            .iter()
            .map(|sample| {
                sample["runtime_heap"]["managed_allocations"]
                    .as_u64()
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>();
        managed_allocation_samples.sort_unstable();
        let managed_allocations_median =
            managed_allocation_samples[managed_allocation_samples.len() / 2];
        let managed_allocations_p95 = managed_allocation_samples
            [((managed_allocation_samples.len() * 95).div_ceil(100)).saturating_sub(1)];
        candidates.push(json!({
            "backend": backend,
            "optimization_profile": if backend == "cranelift" { "Cranelift speed; PIC" } else { "LLVM Default; PIC" },
            "compile_time_ns": compile_ns,
            "object_bytes": object_bytes,
            "linked_shared_library_bytes": shared_bytes,
            "verified_case_results": checked_results,
            "native_benchmark": {
                "iterations": iterations,
                "elapsed_ns": native_median_ns,
                "nanoseconds_per_call": native_median_ns as f64 / iterations as f64,
                "iterations_per_sample": iterations,
                "sample_count": sample_count,
                "input_case_count": cases.len(),
                "input_schedule": "round_robin_verified_cases",
                "checksum_mode": "rotate_xor_result_bits_and_iteration",
                "samples": native_samples,
                "median_elapsed_ns": native_median_ns,
                "p95_elapsed_ns": native_p95_ns,
                "median_nanoseconds_per_call": native_median_ns as f64 / iterations as f64,
                "helper_calls": 0,
                "runtime_managed_allocations": 0,
                "checksum": native_checksum
            },
            "interpreter_benchmark": {
                "iterations": iterations,
                "elapsed_ns": interpreter_median_ns,
                "nanoseconds_per_call": interpreter_median_ns as f64 / iterations as f64,
                "iterations_per_sample": iterations,
                "sample_count": sample_count,
                "input_case_count": cases.len(),
                "input_schedule": "round_robin_verified_cases",
                "checksum_mode": "rotate_xor_result_bits_and_iteration",
                "samples": interpreter_samples,
                "median_elapsed_ns": interpreter_median_ns,
                "p95_elapsed_ns": interpreter_p95_ns,
                "median_nanoseconds_per_call": interpreter_median_ns as f64 / iterations as f64,
                "runtime_heap_allocation_metrics": {
                    "source": "ogma_runtime::Heap::stats()",
                    "scope": "managed cells and charged heap bytes only",
                    "managed_allocations_samples": managed_allocation_samples,
                    "median_managed_allocations_per_sample": managed_allocations_median,
                    "p95_managed_allocations_per_sample": managed_allocations_p95,
                    "median_managed_allocations_per_call": managed_allocations_median as f64 / iterations as f64,
                    "per_sample": interpreter_samples.iter().map(|sample| sample["runtime_heap"].clone()).collect::<Vec<_>>()
                },
                "checksum": interpreter_checksum
            },
            "helper_calls_in_native_function": 0,
            "native_managed_allocation_operations": 0,
            "interpreter_allocation_accounting": "production Runtime Heap::stats deltas; excludes Rust allocator metadata, process RSS and host-owned allocations",
            "gc_effects": "elided only for the explicitly proven Number/F64 operations; GC-capable Runtime operations remain on portable fallback"
        }));
    }

    Ok(json!({
        "function": function.name,
        "function_id": function.id,
        "symbol": function.symbol,
        "entry_contract": function.entry_contract,
        "inline_operation_count": function.inline_operation_count,
        "elided_effect_operation_count": function.elided_effect_operation_count,
        "source_map_entries": function.source_map.len(),
        "optimizations": function.optimizations,
        "native_plan": &function,
        "same_backend_neutral_plan_used_by_both_candidates": true,
        "interpreter_observations": results,
        "candidates": candidates,
        "production_backend_selected": false
    }))
}

fn main() -> Result<()> {
    let root = repo_root()?;
    let output = env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("artifacts/ogm63-native-lowering-report.json"));
    let work_directory =
        env::temp_dir().join(format!("ogm63-native-lowering-{}", std::process::id()));
    fs::create_dir_all(&work_directory)?;

    let branch = native_branch_document(&root)?;
    let branch_results = run_native_comparison(
        &work_directory,
        std::slice::from_ref(&branch),
        "sample",
        &[
            vec![7.0, 7.0],
            vec![7.0, 8.0],
            vec![-0.0, 0.0],
            vec![f64::NAN, f64::NAN],
        ],
    )?;

    let number_truthiness = number_truthiness_document(&root)?;
    let number_truthiness_results = run_native_comparison(
        &work_directory,
        std::slice::from_ref(&number_truthiness),
        "sample_number_truthiness",
        &[
            vec![0.0, 11.0],
            vec![-0.0, 11.0],
            vec![f64::NAN, 11.0],
            vec![1.0, 11.0],
            vec![-1.0, 11.0],
            vec![f64::INFINITY, 11.0],
            vec![f64::NEG_INFINITY, 11.0],
        ],
    )?;

    let boolean_truthiness = boolean_truthiness_document(&root)?;
    let boolean_truthiness_results = run_native_comparison(
        &work_directory,
        std::slice::from_ref(&boolean_truthiness),
        "sample_boolean_truthiness",
        &[
            vec![7.0, 7.0],
            vec![7.0, 8.0],
            vec![-0.0, 0.0],
            vec![f64::NAN, f64::NAN],
        ],
    )?;

    let boolean_to_number = boolean_to_number_and_mixed_equality_document(&root)?;
    let boolean_to_number_results = run_native_comparison(
        &work_directory,
        std::slice::from_ref(&boolean_to_number),
        "sample_boolean_to_number",
        &[
            vec![0.0, 2.0],
            vec![-0.0, 2.0],
            vec![f64::NAN, 2.0],
            vec![1.0, 2.0],
            vec![-1.0, 2.0],
            vec![f64::INFINITY, 2.0],
            vec![f64::NEG_INFINITY, 2.0],
        ],
    )?;

    let effectful_less_than = effectful_numeric_less_than_document(&root)?;
    let effectful_less_than_results = run_native_comparison(
        &work_directory,
        std::slice::from_ref(&effectful_less_than),
        "sample_effectful_less_than",
        &[
            vec![7.0, 8.0],
            vec![8.0, 7.0],
            vec![-0.0, 0.0],
            vec![f64::NAN, 1.0],
        ],
    )?;

    let numeric_loop = numeric_loop_document(&root)?;
    let numeric_loop_results = run_native_comparison(
        &work_directory,
        std::slice::from_ref(&numeric_loop),
        "sample_numeric_loop",
        &[
            vec![0.0, 5.0, 1.0],
            vec![2.0, 8.0, 1.0],
            vec![-3.0, 2.0, 1.0],
            vec![6.0, 6.0, 1.0],
        ],
    )?;

    let numeric_arithmetic = effectful_numeric_arithmetic_document(&root)?;
    let numeric_arithmetic_results = run_native_comparison(
        &work_directory,
        std::slice::from_ref(&numeric_arithmetic),
        "sample_effectful_subtract_multiply_add",
        &[
            vec![7.0, 8.0],
            vec![8.0, 7.0],
            vec![-0.0, 0.0],
            vec![f64::INFINITY, 2.0],
            vec![1.0, f64::INFINITY],
            vec![f64::MAX, 2.0],
        ],
    )?;

    let source_documents = compile_source_documents()?;
    let source_fallbacks = fallback_summary(&source_documents)?;
    let source_branch_results = run_native_comparison(
        &work_directory,
        &source_documents,
        "ogm63_source_branch",
        &[Vec::new()],
    )?;
    if !source_fallbacks.iter().any(|item| {
        item["function"] == "ogm63_native_dispatch"
            && item["decision"] == "portable_ogmb_interpreter"
    }) {
        bail!("source-derived callback dispatcher was not kept on portable fallback");
    }

    let fallback_paths = [
        "tests/core-ir/fixtures/positive-dynamic-exception.json",
        "tests/core-ir/fixtures/positive-call-boundary.json",
        "tests/core-ir/fixtures/positive-host-call.json",
        "tests/core-ir/fixtures/positive-closure-source.json",
        "tests/core-ir/fixtures/positive-dynamic-environment-store.json",
        "tests/core-ir/fixtures/positive-promise-operations.json",
        "tests/core-ir/fixtures/positive-async-suspension.json",
    ];
    let mut portable_fallbacks = Vec::new();
    for path in fallback_paths {
        let document = load_fixture(&root, path)?;
        match lower_function(&document)? {
            LoweringDecision::PortableFallback { reasons } => portable_fallbacks.push(json!({
                "fixture": path,
                "function": document.function.name,
                "decision": "portable_ogmb_interpreter",
                "reasons": reasons
            })),
            LoweringDecision::Native { function } => bail!(
                "unsupported fixture {path} was incorrectly lowered as {}",
                function.name
            ),
        }
    }

    for operation in ["js.get_property", "js.get_element"] {
        let document = dynamic_property_access_document(&root, operation)?;
        match lower_function(&document)? {
            LoweringDecision::PortableFallback { reasons } => {
                portable_fallbacks.push(json!({
                    "fixture": format!("synthetic:{}", operation),
                    "function": document.function.name,
                    "decision": "portable_ogmb_interpreter",
                    "reasons": reasons
                }));
            }
            LoweringDecision::Native { function } => bail!(
                "shape-sensitive dynamic read {operation} was incorrectly lowered as {}",
                function.name
            ),
        }
    }

    for operation in ["js.add", "js.subtract", "js.multiply"] {
        let document = dynamic_numeric_arithmetic_document(&root, operation)?;
        match lower_function(&document)? {
            LoweringDecision::PortableFallback { reasons } => {
                portable_fallbacks.push(json!({
                    "fixture": format!("synthetic:dynamic:{}", operation),
                    "function": document.function.name,
                    "decision": "portable_ogmb_interpreter",
                    "reasons": reasons
                }));
            }
            LoweringDecision::Native { function } => bail!(
                "dynamic/boxed numeric operation {operation} was incorrectly lowered as {}",
                function.name
            ),
        }
    }

    let generic_runtime_helper_baselines = benchmark_runtime_helper_baselines(20_000, 5)?;

    let report = json!({
        "schema": "ogma.ogm63.native-lowering-evidence",
        "version": 1,
        "task": "OGM-63",
        "repository_revision": env::var("OGM63_SOURCE_SHA")
            .or_else(|_| env::var("GITHUB_SHA"))
            .unwrap_or_else(|_| "local-checkout".to_owned()),
        "target": {
            "architecture": env::consts::ARCH,
            "operating_system": env::consts::OS,
            "rust_host_triple": target_lexicon::HOST.to_string()
        },
        "decision": {
            "production_backend": null,
            "production_codegen_crate_added": false,
            "candidates_are_research_adapters": true,
            "portable_ogmb_interpreter_remains_semantic_oracle": true
        },
        "generic_runtime_helper_baselines": generic_runtime_helper_baselines,
        "native_functions": [
            branch_results,
            number_truthiness_results,
            boolean_truthiness_results,
            boolean_to_number_results,
            numeric_loop_results,
            effectful_less_than_results,
            numeric_arithmetic_results,
            source_branch_results
        ],
        "explicit_portable_fallbacks": portable_fallbacks,
        "source_compiler_fallbacks": source_fallbacks,
        "limitations": [
            "The current lowering profile covers primitive constants, mixed-representation primitive strict equality, Number/F64 and Boolean/I1 ToBoolean, ToNumber(Boolean), Number/F64 addition/subtraction/multiplication, numeric relational comparisons, explicit CFG branches, canonical loop-carried values, and returns. Generic Core IR js.add remains Dynamic/Boxed; a proven Number/F64 operand pair permits an internal F64 native result, while dynamic/boxed operands retain the portable Runtime fallback.",
            "Native entries are specialized internal functions. A dynamic caller must prove or guard Number/F64 arguments; otherwise the canonical function must use portable OGMB/interpreter.",
            "Dynamic/boxed addition without a Number/F64 proof, subtraction/multiplication without Number/F64 input proofs, property/element operations without a proven object-shape and prototype guard, calls, host calls, closures/environments, local exception handlers, Promise/async suspension and other unsupported forms remain on the portable interpreter.",
            "No production Runtime dispatch, native GC root maps/stack maps, safepoint/frame lifecycle, mixed native/interpreter call transitions or production linker/packaging integration is implemented here; those remain in their owning M3 tasks.",
            "The measured native scalar subset contains no Runtime helper calls or managed allocations. Interpreter Runtime-managed cell allocations, collections and charged heap-byte counters are sampled through Heap::stats() after warm-up; these counters do not represent Rust allocator metadata, host-owned allocations or process RSS. Throughput uses five samples over round-robin verified inputs and reports median and p95 latency.",
            "Generic helper baselines measure direct Runtime::Heap API calls for primitive js.add, property reads and element reads; they do not measure a native-to-Runtime FFI trampoline. Dynamic object-to-primitive coercion and native property/element shape guards or miss stubs remain unsupported and retain portable interpreter fallback."
        ]
    });

    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&output, serde_json::to_vec_pretty(&report)?)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    let _ = fs::remove_dir_all(work_directory);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn representative_branch_lowers_to_verified_native_ssa() {
        let root = repo_root().unwrap();
        let document = native_branch_document(&root).unwrap();
        let LoweringDecision::Native { function } = lower_function(&document).unwrap() else {
            panic!("expected native lowering");
        };
        core_ir_lowering::verify_native_function(&function).unwrap();
        let constant = function.blocks[0]
            .instructions
            .iter()
            .find(|instruction| instruction.id == "source_attr_constant")
            .unwrap();
        assert_eq!(
            constant.attributes["literal"],
            JsonValue::String("number".to_owned())
        );
        assert_eq!(constant.attributes["value"], JsonValue::Number(42.into()));
    }

    #[test]
    fn loop_carried_number_values_lower_to_a_verified_native_back_edge() {
        let root = repo_root().unwrap();
        let document = numeric_loop_document(&root).unwrap();
        let LoweringDecision::Native { function } = lower_function(&document).unwrap() else {
            panic!("proven Number/F64 loop-carried values must lower natively");
        };
        core_ir_lowering::verify_native_function(&function).unwrap();

        let source_body = document
            .function
            .blocks
            .iter()
            .find(|block| block.id == "body")
            .unwrap();
        let source_increment = source_body
            .instructions
            .iter()
            .find(|item| item.id == "increment")
            .unwrap();
        assert_eq!(
            source_increment.result.as_ref().unwrap().semantic_type,
            ogma_core_ir::SemanticType::Dynamic
        );
        assert_eq!(
            source_increment.result.as_ref().unwrap().representation,
            ogma_core_ir::Representation::Boxed
        );

        let loop_block = function
            .blocks
            .iter()
            .find(|block| block.id == "loop")
            .unwrap();
        assert!(matches!(
            &loop_block.terminator,
            core_ir_lowering::NativeTerminator::Branch { .. }
        ));
        let body = function
            .blocks
            .iter()
            .find(|block| block.id == "body")
            .unwrap();
        let increment = body
            .instructions
            .iter()
            .find(|item| item.id == "increment")
            .unwrap();
        assert_eq!(increment.core_ir_operation, "js.add");
        assert!(matches!(
            &increment.operation,
            core_ir_lowering::NativeOperation::Arithmetic {
                arithmetic: core_ir_lowering::NativeArithmetic::Add,
                ..
            }
        ));
        assert_eq!(increment.result_type, core_ir_lowering::NativeType::F64);
        assert_eq!(increment.effect_in.as_deref(), Some("e_body"));
        assert_eq!(increment.effect_out.as_deref(), Some("e_add"));
        assert!(increment.exception_flow_elided);

        let convert = body
            .instructions
            .iter()
            .find(|item| item.id == "convert_increment")
            .unwrap();
        assert_eq!(convert.core_ir_operation, "js.to_number");
        assert_eq!(
            convert.operation,
            core_ir_lowering::NativeOperation::Copy {
                value: "incremented".to_owned(),
            }
        );
        assert_eq!(convert.result_type, core_ir_lowering::NativeType::F64);
        assert_eq!(convert.effect_in.as_deref(), Some("e_add"));
        assert_eq!(convert.effect_out.as_deref(), Some("e_number"));
        assert_eq!(convert.exception, Some(ExceptionFlow::Propagate));
        assert!(convert.exception_flow_elided);

        assert!(matches!(
            &body.terminator,
            core_ir_lowering::NativeTerminator::Jump {
                target,
                arguments,
                effect_arguments,
                ..
            } if target == "loop"
                && arguments == &vec!["next_current".to_owned(), "body_limit".to_owned()]
                && effect_arguments == &vec!["e_number".to_owned()]
        ));
    }

    #[test]
    fn proven_numeric_subtract_and_multiply_have_one_verified_native_plan() {
        let root = repo_root().unwrap();
        let document = effectful_numeric_arithmetic_document(&root).unwrap();
        let LoweringDecision::Native { function } = lower_function(&document).unwrap() else {
            panic!("proven Number/F64 arithmetic must lower natively");
        };
        core_ir_lowering::verify_native_function(&function).unwrap();
        let entry = function
            .blocks
            .iter()
            .find(|block| block.id == "entry")
            .unwrap();
        let subtract = entry
            .instructions
            .iter()
            .find(|item| item.id == "subtract")
            .unwrap();
        let multiply = entry
            .instructions
            .iter()
            .find(|item| item.id == "multiply")
            .unwrap();
        assert!(matches!(
            subtract.operation,
            core_ir_lowering::NativeOperation::Arithmetic {
                arithmetic: core_ir_lowering::NativeArithmetic::Subtract,
                ..
            }
        ));
        assert!(matches!(
            multiply.operation,
            core_ir_lowering::NativeOperation::Arithmetic {
                arithmetic: core_ir_lowering::NativeArithmetic::Multiply,
                ..
            }
        ));
        assert_eq!(subtract.effect_in.as_deref(), Some("e0"));
        assert_eq!(subtract.effect_out.as_deref(), Some("e1"));
        assert_eq!(multiply.effect_in.as_deref(), Some("e1"));
        assert_eq!(multiply.effect_out.as_deref(), Some("e2"));
        assert!(subtract.exception_flow_elided);
        assert!(multiply.exception_flow_elided);
    }

    #[test]
    fn dynamic_or_boxed_numeric_arithmetic_stays_portable_without_f64_proofs() {
        let root = repo_root().unwrap();
        for operation in ["js.subtract", "js.multiply"] {
            let document = dynamic_numeric_arithmetic_document(&root, operation).unwrap();
            let LoweringDecision::PortableFallback { reasons } = lower_function(&document).unwrap()
            else {
                panic!("{operation} with dynamic/boxed inputs must remain portable");
            };
            let reason = reasons
                .iter()
                .find(|item| {
                    item.operation.as_deref() == Some(operation)
                        && item.code == "native.numeric_arithmetic_guard_fallback"
                })
                .expect("numeric arithmetic guard fallback diagnostic missing");
            assert!(reason.effects.is_some_and(Effects::is_effectful));
            assert!(reason.effect_in.is_some());
            assert!(reason.effect_out.is_some());
            assert!(reason.exception.is_some());
            assert!(reason.source.is_some());
        }
    }

    #[test]
    fn property_and_element_reads_without_shape_guards_stay_portable() {
        let root = repo_root().unwrap();
        for operation in ["js.get_property", "js.get_element"] {
            let document = dynamic_property_access_document(&root, operation).unwrap();
            let LoweringDecision::PortableFallback { reasons } = lower_function(&document).unwrap()
            else {
                panic!("{operation} must remain portable without shape/prototype guards");
            };
            let reason = reasons
                .iter()
                .find(|item| item.operation.as_deref() == Some(operation))
                .expect("dynamic property diagnostic missing");
            if operation == "js.get_property" {
                assert_eq!(
                    reason.attributes.as_ref().unwrap()["key"],
                    JsonValue::String("label".to_owned())
                );
            } else {
                assert!(reason.attributes.as_ref().unwrap().is_empty());
            }
            assert!(reason.effects.is_some_and(Effects::is_effectful));
            assert!(reason.effect_in.is_some());
            assert!(reason.effect_out.is_some());
            assert!(reason.exception.is_some());
            assert!(reason.source.is_some());
        }
    }

    #[test]
    fn dynamic_addition_uses_production_runtime_string_and_numeric_semantics_on_fallback() {
        let root = repo_root().unwrap();
        let source_document = dynamic_numeric_arithmetic_document(&root, "js.add").unwrap();
        assert!(matches!(
            lower_function(&source_document).unwrap(),
            LoweringDecision::PortableFallback { .. }
        ));
        let document = portable_document_without_local_handlers(source_document).unwrap();

        let mut heap = Heap::new(HeapConfig::default()).unwrap();
        let caller_frame = heap.enter_frame().unwrap();
        let prefix = heap.allocate_string("value=").unwrap();
        heap.frame_root(caller_frame, prefix).unwrap();
        let completion =
            execute_portable_values(&document, &mut heap, &[prefix, Value::number(42.0)]).unwrap();
        let ExecutionCompletion::Return(value) = completion else {
            panic!("dynamic String + Number must return normally through portable OGMB");
        };
        assert_eq!(
            heap.string_utf16(value).unwrap(),
            "value=42".encode_utf16().collect::<Vec<_>>()
        );

        let completion = execute_portable_values(
            &document,
            &mut heap,
            &[Value::number(19.0), Value::number(23.0)],
        )
        .unwrap();
        let ExecutionCompletion::Return(value) = completion else {
            panic!("dynamic Number + Number must return normally through portable OGMB");
        };
        assert_eq!(value.as_number(), Some(42.0));
        heap.leave_frame(caller_frame).unwrap();
    }

    #[test]
    fn dynamic_property_and_element_reads_execute_through_production_interpreter_fallback() {
        let root = repo_root().unwrap();
        let property_source = dynamic_property_access_document(&root, "js.get_property").unwrap();
        let element_source = dynamic_property_access_document(&root, "js.get_element").unwrap();
        assert!(matches!(
            lower_function(&property_source).unwrap(),
            LoweringDecision::PortableFallback { .. }
        ));
        assert!(matches!(
            lower_function(&element_source).unwrap(),
            LoweringDecision::PortableFallback { .. }
        ));
        let property_document = portable_document_without_local_handlers(property_source).unwrap();
        let element_document = portable_document_without_local_handlers(element_source).unwrap();

        let mut heap = Heap::new(HeapConfig::default()).unwrap();
        let caller_frame = heap.enter_frame().unwrap();

        let object = heap.allocate_object().unwrap();
        heap.frame_root(caller_frame, object).unwrap();
        let property_key = heap.intern_property_key("label").unwrap();
        let property_value = heap.allocate_string("from-property").unwrap();
        heap.frame_root(caller_frame, property_value).unwrap();
        assert!(
            heap.define_own_property(
                object,
                property_key,
                PropertyDescriptor::data(property_value, true, true, true)
            )
            .unwrap()
        );
        let completion =
            execute_portable_values(&property_document, &mut heap, &[object, Value::undefined()])
                .unwrap();
        let ExecutionCompletion::Return(value) = completion else {
            panic!("dynamic property read must return normally through portable OGMB");
        };
        assert_eq!(
            heap.string_utf16(value).unwrap(),
            "from-property".encode_utf16().collect::<Vec<_>>()
        );

        let array = heap.allocate_array().unwrap();
        heap.frame_root(caller_frame, array).unwrap();
        let element_value = heap.allocate_string("from-element").unwrap();
        heap.frame_root(caller_frame, element_value).unwrap();
        heap.write_array_element(array, 0, element_value).unwrap();
        let completion =
            execute_portable_values(&element_document, &mut heap, &[array, Value::number(0.0)])
                .unwrap();
        let ExecutionCompletion::Return(value) = completion else {
            panic!("dynamic element read must return normally through portable OGMB");
        };
        assert_eq!(
            heap.string_utf16(value).unwrap(),
            "from-element".encode_utf16().collect::<Vec<_>>()
        );

        let completion =
            execute_portable_values(&element_document, &mut heap, &[array, Value::number(9.0)])
                .unwrap();
        let ExecutionCompletion::Return(value) = completion else {
            panic!("missing Array element read must return undefined");
        };
        assert!(value.is_undefined());
        heap.leave_frame(caller_frame).unwrap();
    }

    #[test]
    fn dynamic_and_effectful_operations_retain_portable_fallback() {
        let root = repo_root().unwrap();
        for path in [
            "tests/core-ir/fixtures/positive-dynamic-exception.json",
            "tests/core-ir/fixtures/positive-call-boundary.json",
            "tests/core-ir/fixtures/positive-host-call.json",
            "tests/core-ir/fixtures/positive-closure-source.json",
            "tests/core-ir/fixtures/positive-dynamic-environment-store.json",
            "tests/core-ir/fixtures/positive-promise-operations.json",
            "tests/core-ir/fixtures/positive-async-suspension.json",
        ] {
            let document = load_fixture(&root, path).unwrap();
            assert!(
                matches!(
                    lower_function(&document).unwrap(),
                    LoweringDecision::PortableFallback { .. }
                ),
                "{path} must remain on portable OGMB"
            );
        }
    }
}
