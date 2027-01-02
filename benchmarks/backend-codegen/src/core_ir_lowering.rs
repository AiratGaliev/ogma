//! General Core IR to native lowering proof for OGM-63.
//!
//! The implementation lives in the isolated evidence crate while OGM-62
//! remains NO-GO for production backend selection. Both candidate backends
//! consume this same verified, backend-neutral lowering plan. Unsupported
//! operations are explicitly assigned to the portable interpreter.

// This shared proof module is compiled into focused OGM-63/64/65 binaries;
// each binary intentionally exercises a different subset of the lowering API.
#![allow(dead_code)]

/// Maximum logical native work units accepted in a single Runtime poll chunk.
/// Shared by code generation and the linked host-side metadata verifier.
pub const MAX_NATIVE_WORK_UNITS_PER_POLL: u32 = 1;

/// Maximum explicit arguments in the bounded native-to-interpreter call profile.
pub const MAX_NATIVE_JS_CALL_ARGUMENTS: usize = 6;

/// Maximum explicit arguments in the bounded static host-capability call profile.
pub const MAX_NATIVE_HOST_CALL_ARGUMENTS: usize = 8;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use cranelift_codegen::{
    ir::{
        AbiParam, Block, InstBuilder, SourceLoc, StackSlotData, StackSlotKind, UserFuncName,
        Value as ClifValue,
        condcodes::{FloatCC, IntCC},
        instructions::BlockArg,
        types,
    },
    settings::{self, Configurable},
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{Linkage, Module, default_libcall_names};
use cranelift_object::{ObjectBuilder, ObjectModule};
use inkwell::{
    FloatPredicate, IntPredicate, OptimizationLevel,
    context::Context,
    passes::PassBuilderOptions,
    targets::{CodeModel, FileType, InitializationConfig, RelocMode, Target, TargetMachine},
    types::BasicType,
    values::{BasicValueEnum, PhiValue},
};
use ogma_core_ir::{
    BasicBlock, BindingKind, BlockParameter, Effects, ExceptionFlow, FunctionDocument,
    NATIVE_HOST_CAPABILITY_CALL_ABI_V1, Representation, SemanticType, Source, Terminator,
    UnreachableReason, verify_document,
};
use ogma_embedding::{MAX_C_PROPERTY_KEY_BYTES, stable_host_capability_identity};

/// Shared upper bound for a static UTF-8 key embedded in native property-read objects.
pub const MAX_NATIVE_PROPERTY_KEY_BYTES: usize = MAX_C_PROPERTY_KEY_BYTES;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::Path,
    time::Instant,
};

#[path = "native_gc_liveness.rs"]
pub mod native_gc_liveness;
#[path = "ogm69_native_debug_info.rs"]
pub mod ogm69_native_debug_info;
use native_gc_liveness::{NativeGcFramePlan, NativeGcSafepointKind, analyze_native_gc_liveness};

/// Physical type emitted by this deliberately narrow first native profile.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeType {
    /// IEEE-754 binary64 Number.
    F64,
    /// Boolean stored as a one-byte value in the Cranelift ABI.
    I1,
    /// Opaque boxed/managed JavaScript value word; native code only passes it through and never dereferences a heap object.
    GcRef,
}

impl NativeType {
    fn from_declaration(semantic: SemanticType, representation: Representation) -> Option<Self> {
        match (semantic, representation) {
            (SemanticType::Number, Representation::F64) => Some(Self::F64),
            (SemanticType::Boolean, Representation::I1) => Some(Self::I1),
            (_, Representation::Boxed)
            | (SemanticType::String, Representation::StringRef)
            | (SemanticType::Symbol, Representation::SymbolRef)
            | (SemanticType::Bigint, Representation::BigintRef)
            | (
                SemanticType::Object | SemanticType::Array | SemanticType::Function,
                Representation::ObjectRef,
            )
            | (SemanticType::Array, Representation::ArrayRef)
            | (SemanticType::Function, Representation::FunctionRef)
            | (SemanticType::Exception, Representation::ExceptionRef) => Some(Self::GcRef),
            _ => None,
        }
    }

    fn from_block_value(value: &ogma_core_ir::ValueDefinition) -> Option<Self> {
        Self::from_declaration(value.semantic_type, value.representation)
    }

    fn clif(self) -> types::Type {
        match self {
            Self::F64 => types::F64,
            Self::I1 => types::I8,
            Self::GcRef => types::I64,
        }
    }

    fn llvm<'ctx>(self, context: &'ctx Context) -> inkwell::types::BasicTypeEnum<'ctx> {
        match self {
            Self::F64 => context.f64_type().into(),
            Self::I1 => context.bool_type().into(),
            Self::GcRef => context.ptr_type(inkwell::AddressSpace::default()).into(),
        }
    }
}

/// Constant represented without losing NaN, infinities or signed zero in JSON.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NativeConstant {
    /// IEEE-754 binary64 bits.
    F64 { bits: u64 },
    /// Boolean bit.
    I1 { value: bool },
}

impl NativeConstant {
    fn f64(value: f64) -> Self {
        Self::F64 {
            bits: value.to_bits(),
        }
    }

    fn as_f64(self) -> Option<f64> {
        match self {
            Self::F64 { bits } => Some(f64::from_bits(bits)),
            Self::I1 { .. } => None,
        }
    }

    fn as_bool(self) -> Option<bool> {
        match self {
            Self::I1 { value } => Some(value),
            Self::F64 { .. } => None,
        }
    }
}

/// Primitive comparison that has a proven numeric or Boolean operand type.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeComparison {
    /// Strict equality over two proven Number values.
    NumberEqual,
    /// Strict equality over two proven Boolean values.
    BooleanEqual,
    /// Abstract relational comparison with two proven Number values.
    NumberLessThan,
    /// Abstract relational comparison with two proven Number values.
    NumberGreaterThan,
}

/// Numeric arithmetic with proven Number/F64 inputs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeArithmetic {
    /// ECMAScript Number addition.
    Add,
    /// ECMAScript Number subtraction.
    Subtract,
    /// ECMAScript Number multiplication.
    Multiply,
}

/// Proven object-like receiver category for a static named-property read.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeObjectKind {
    /// Ordinary object reference.
    Object,
    /// Array reference, including its Runtime-defined named data properties.
    Array,
    /// Function object reference.
    Function,
}

/// One operation in the backend-neutral native SSA plan.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum NativeOperation {
    /// Materialize an ECMAScript primitive constant.
    Constant { constant: NativeConstant },
    /// Comparison after the operand representations have been proven.
    Compare {
        comparison: NativeComparison,
        left: String,
        right: String,
    },
    /// Number arithmetic after both operands have been proven Number/F64.
    Arithmetic {
        arithmetic: NativeArithmetic,
        left: String,
        right: String,
    },
    /// ECMAScript ToBoolean for an already proven primitive scalar.
    ToBoolean {
        /// SSA input value.
        value: String,
        /// Proven input representation.
        input_type: NativeType,
    },
    /// ECMAScript ToNumber for a proven Boolean/I1 primitive.
    ToNumberBoolean { value: String },
    /// Representation-preserving copy or proven ToNumber(Number) identity.
    Copy { value: String },
    /// Read a verifier-approved uncaptured mutable Number binding from a native stack slot.
    BindingLoad { binding: String },
    /// Write a verifier-approved uncaptured mutable Number binding to a native stack slot.
    BindingStore { binding: String, value: String },
    /// Managed object allocation delegated to the shared Runtime helper ABI.
    ObjectCreate,
    /// Static named-property read delegated to the shared Runtime property helper.
    GetProperty {
        /// Object-like receiver proven from the Core IR declaration/producer.
        object: String,
        /// Exact UTF-8 property key retained from the canonical Core IR attribute.
        key: String,
        /// Static object category used to establish that primitive boxing is unnecessary.
        receiver_kind: NativeObjectKind,
    },
    /// Static named-property write delegated to the shared Runtime property helper.
    SetProperty {
        /// Object-like receiver proven from the Core IR declaration/producer.
        object: String,
        /// Boxed value assigned to the property.
        value: String,
        /// Exact UTF-8 property key retained from the canonical Core IR attribute.
        key: String,
        /// Static object category proven for the receiver.
        receiver_kind: NativeObjectKind,
    },
    /// JavaScript call delegated to the shared Runtime call ABI with an explicit receiver.
    JsCall {
        /// Callee Function handle.
        callee: String,
        /// Explicit JavaScript thisArg handle.
        this_value: String,
        /// JavaScript arguments in source evaluation order.
        arguments: Vec<String>,
    },
    /// JavaScript construction delegated to the shared Runtime construct ABI.
    JsConstruct {
        /// Constructor Function handle (also the standard newTarget).
        constructor: String,
        /// Constructor arguments in source evaluation order.
        arguments: Vec<String>,
    },
    /// Static host capability invoked through the active Runtime registry.
    HostCall {
        /// Exact UTF-8 capability name declared by Core IR.
        capability: String,
        /// Stable FNV-1a identity resolved by the existing HostFunctionRegistry.
        capability_identity: u64,
        /// Boxed arguments in source evaluation order.
        arguments: Vec<String>,
    },
}

/// One native SSA instruction preserving the Core IR instruction identity.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NativeInstruction {
    /// Stable source instruction identity.
    pub id: String,
    /// SSA destination identity.
    pub result: String,
    /// Physical result representation.
    pub result_type: NativeType,
    /// Input SSA identities in evaluation order.
    pub operands: Vec<String>,
    /// Original operation-specific Core IR attributes.
    pub attributes: BTreeMap<String, JsonValue>,
    /// Lowered operation.
    pub operation: NativeOperation,
    /// Source provenance from the original Core IR instruction.
    pub source: Source,
    /// Original Core IR operation name.
    pub core_ir_operation: String,
    /// Conservative effect summary from the canonical Core IR instruction.
    pub effects: Effects,
    /// Original effect-token input/output identities.
    pub effect_in: Option<String>,
    pub effect_out: Option<String>,
    /// Original exceptional continuation. It is retained even when a proof removes it.
    pub exception: Option<ExceptionFlow>,
    /// Effect flags proven unreachable for this specialized operation.
    pub elided_effects: Vec<String>,
    /// Whether the original propagating exception flow was proven unreachable.
    pub exception_flow_elided: bool,
}

/// One physical native block parameter.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NativeParameter {
    /// Stable SSA identity.
    pub id: String,
    /// Lexical binding identity for a selected function parameter; absent for CFG parameters.
    pub binding: Option<String>,
    /// Physical representation.
    pub value_type: NativeType,
}

/// Lexical binding proven safe for a scalar native stack slot.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NativeStackBinding {
    pub id: String,
    pub kind: BindingKind,
    pub mutable: bool,
    pub semantic_type: SemanticType,
    pub representation: Representation,
    pub value_type: NativeType,
}

/// Native control-flow terminator.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NativeTerminator {
    /// Unconditional edge with value arguments only; effect tokens are erased
    /// only after all effectful instructions in the function have been proven safe.
    Jump {
        target: String,
        arguments: Vec<String>,
        /// Original effect-token arguments, retained as proof metadata.
        effect_arguments: Vec<String>,
        source: Source,
    },
    /// Conditional edge with value arguments only.
    Branch {
        condition: String,
        then_target: String,
        then_arguments: Vec<String>,
        /// Original then-edge effect-token arguments.
        then_effect_arguments: Vec<String>,
        else_target: String,
        else_arguments: Vec<String>,
        /// Original else-edge effect-token arguments.
        else_effect_arguments: Vec<String>,
        source: Source,
    },
    /// Function return.
    Return { value: String, source: Source },
    /// Proven-unreachable block.
    Unreachable { source: Source },
}

/// One native basic block.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NativeBlock {
    /// Stable Core IR block identity.
    pub id: String,
    /// Value parameters, excluding erased effect-token parameters.
    pub parameters: Vec<NativeParameter>,
    /// Original effect-token block parameters, retained as proof metadata.
    pub effect_parameters: Vec<String>,
    /// Native operations in source order.
    pub instructions: Vec<NativeInstruction>,
    /// Lowered terminator.
    pub terminator: NativeTerminator,
}

/// Original source provenance retained for a source instruction or terminator.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SourceMapEntry {
    /// Original instruction identity or block terminator identity.
    pub id: String,
    /// Original Core IR source record.
    pub source: Source,
}

/// Machine-code byte range that retains an exact Core IR source-map entry.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NativeCodeRange {
    /// Inclusive byte offset from the start of the native function.
    pub start: u32,
    /// Exclusive byte offset from the start of the native function.
    pub end: u32,
    /// Stable Core IR instruction or terminator identity.
    pub source_id: String,
    /// Exact source provenance retained by Core IR.
    pub source: Source,
}

/// A verified optimization and the proof that permits it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OptimizationRecord {
    /// Original instruction or terminator identity.
    pub instruction_id: String,
    /// Original Core IR operation name.
    pub operation: String,
    /// Reason the transformation preserves ECMAScript behaviour.
    pub proof: String,
    /// Original source provenance.
    pub source: Source,
}

/// A fail-closed reason for retaining a function on portable OGMB/interpreter.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FallbackDiagnostic {
    /// Stable diagnostic identifier.
    pub code: String,
    /// Human-readable explanation.
    pub message: String,
    /// Original instruction identity, when applicable.
    pub instruction_id: Option<String>,
    /// Original operation name, when applicable.
    pub operation: Option<String>,
    /// Original operation-specific Core IR attributes.
    pub attributes: Option<BTreeMap<String, JsonValue>>,
    /// Source provenance, when applicable.
    pub source: Option<Source>,
    /// Original conservative effect summary, when instruction-scoped.
    pub effects: Option<Effects>,
    /// Original effect-token input/output identities.
    pub effect_in: Option<String>,
    pub effect_out: Option<String>,
    /// Original exceptional continuation.
    pub exception: Option<ExceptionFlow>,
}

/// Runtime checks required before dispatching a specialized native entry.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeEntryGuard {
    /// Every public entry argument must pass Runtime Value::as_number.
    /// A failed guard dispatches the original function through portable OGMB.
    EveryArgumentIsNumber,
}

/// Verified native function plan shared by both code-generation candidates.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NativeFunction {
    /// Stable Core IR function identity.
    pub id: String,
    /// Source-level function name.
    pub name: String,
    /// Backend object symbol.
    pub symbol: String,
    /// Stable entry block identity from the canonical Core IR.
    pub entry_block: String,
    /// Original Core IR effect-token entry, if any.
    pub effect_entry: Option<String>,
    /// Specialized native function parameters.
    pub parameters: Vec<NativeParameter>,
    /// Original lexical binding IDs captured by this function.
    pub captures: Vec<String>,
    /// Lexical bindings independently validated as native scalar stack slots.
    pub stack_bindings: Vec<NativeStackBinding>,
    /// Specialized native return type.
    pub return_type: NativeType,
    /// Precise GC-root and safepoint plan derived from the verified source Core IR.
    pub gc_frame: NativeGcFramePlan,
    /// Complete lowered control-flow graph.
    pub blocks: Vec<NativeBlock>,
    /// Source/debug provenance retained from the complete input function.
    pub source_map: Vec<SourceMapEntry>,
    /// Applied optimization records.
    pub optimizations: Vec<OptimizationRecord>,
    /// Number of Core IR operations emitted as inline native instructions.
    pub inline_operation_count: usize,
    /// Number of conservative Core IR effects removed only after a proof.
    pub elided_effect_operation_count: usize,
    /// Machine-readable Runtime argument guard required before native dispatch.
    pub entry_guard: Option<NativeEntryGuard>,
    /// Human-readable call-site contract for the specialized native entry.
    pub entry_contract: String,
}

/// Exact OGM-65 safepoint identities consumed by the version-2 polling-aware F64 ABI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativePollingSafepointPlan {
    /// Stable function-entry map published before the first native operation.
    pub entry_safepoint_id: u32,
    /// Normal CFG edge maps in the same order as each Core IR block terminator's edges.
    pub edge_safepoints: BTreeMap<String, Vec<u32>>,
    /// Function-return maps keyed by their source block.
    pub return_safepoints: BTreeMap<String, u32>,
    /// Sorted unique entry, edge and return map IDs accepted by Runtime.
    pub safepoint_ids: Vec<u32>,
}

/// Derive the exact native polling sites from the verified OGM-65 GC frame plan.
///
/// F64-only native functions have no managed root slots, but their Runtime polls
/// still publish stable function-local safepoint IDs shared with OGM-69 metadata.
pub fn native_polling_safepoint_plan(
    function: &NativeFunction,
) -> Result<NativePollingSafepointPlan> {
    function.gc_frame.validate()?;
    let entry_maps = function
        .gc_frame
        .safepoints
        .iter()
        .filter(|map| {
            map.kind == NativeGcSafepointKind::FunctionEntry
                && map.block_id.as_deref() == Some(function.entry_block.as_str())
        })
        .collect::<Vec<_>>();
    ensure!(
        entry_maps.len() == 1,
        "native function {} must have exactly one function-entry GC map",
        function.id
    );
    let entry_safepoint_id = entry_maps[0].id;
    let mut edge_safepoints = BTreeMap::new();
    let mut return_safepoints = BTreeMap::new();
    let mut safepoint_ids = vec![entry_safepoint_id];

    for block in &function.blocks {
        let mut edge_maps = function
            .gc_frame
            .safepoints
            .iter()
            .filter(|map| {
                map.kind == NativeGcSafepointKind::ControlFlowEdge
                    && map.block_id.as_deref() == Some(block.id.as_str())
            })
            .collect::<Vec<_>>();
        edge_maps.sort_by_key(|map| map.id);
        match &block.terminator {
            NativeTerminator::Jump { target, .. } => {
                let matching = edge_maps
                    .iter()
                    .filter(|map| map.edge_target.as_deref() == Some(target.as_str()))
                    .collect::<Vec<_>>();
                ensure!(
                    matching.len() == 1 && edge_maps.len() == 1,
                    "native block {} must have exactly one verified OGM-65 edge map for jump to {}",
                    block.id,
                    target
                );
                let id = matching[0].id;
                edge_safepoints.insert(block.id.clone(), vec![id]);
                safepoint_ids.push(id);
            }
            NativeTerminator::Branch {
                then_target,
                else_target,
                ..
            } => {
                ensure!(
                    edge_maps.len() == 2,
                    "native branch {} must have exactly two OGM-65 edge maps",
                    block.id
                );
                let then_map = edge_maps
                    .iter()
                    .find(|map| map.edge_target.as_deref() == Some(then_target.as_str()))
                    .context("native branch is missing its OGM-65 then-edge map")?;
                let else_map = edge_maps
                    .iter()
                    .find(|map| map.edge_target.as_deref() == Some(else_target.as_str()))
                    .context("native branch is missing its OGM-65 else-edge map")?;
                let ids = vec![then_map.id, else_map.id];
                safepoint_ids.extend(ids.iter().copied());
                edge_safepoints.insert(block.id.clone(), ids);
            }
            NativeTerminator::Return { .. } => {
                ensure!(
                    edge_maps.is_empty(),
                    "native return block {} unexpectedly has normal CFG edge maps",
                    block.id
                );
                let returns = function
                    .gc_frame
                    .safepoints
                    .iter()
                    .filter(|map| {
                        map.kind == NativeGcSafepointKind::FunctionReturn
                            && map.block_id.as_deref() == Some(block.id.as_str())
                    })
                    .collect::<Vec<_>>();
                ensure!(
                    returns.len() == 1,
                    "native return block {} must have exactly one OGM-65 function-return map",
                    block.id
                );
                let id = returns[0].id;
                safepoint_ids.push(id);
                return_safepoints.insert(block.id.clone(), id);
            }
            NativeTerminator::Unreachable { .. } => {
                ensure!(
                    edge_maps.is_empty(),
                    "unreachable native block {} unexpectedly has normal CFG edge maps",
                    block.id
                );
            }
        }
    }

    safepoint_ids.sort_unstable();
    safepoint_ids.dedup();
    ensure!(
        safepoint_ids.len() <= ogma_runtime::MAX_NATIVE_SAFEPOINTS,
        "native function {} exceeds the Runtime safepoint-map limit",
        function.id
    );
    ensure!(
        safepoint_ids.len()
            == function
                .gc_frame
                .safepoints
                .iter()
                .filter(|map| {
                    matches!(
                        map.kind,
                        NativeGcSafepointKind::FunctionEntry
                            | NativeGcSafepointKind::ControlFlowEdge
                            | NativeGcSafepointKind::FunctionReturn
                    )
                })
                .count(),
        "native function {} has unconsumed OGM-65 polling maps",
        function.id
    );
    Ok(NativePollingSafepointPlan {
        entry_safepoint_id,
        edge_safepoints,
        return_safepoints,
        safepoint_ids,
    })
}

/// Outcome of the native lowering eligibility decision.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum LoweringDecision {
    /// Native lowering succeeded and passed the native-plan verifier.
    Native { function: Box<NativeFunction> },
    /// The function must remain on verified portable OGMB/interpreter.
    PortableFallback { reasons: Vec<FallbackDiagnostic> },
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ValueFact {
    value_type: NativeType,
    constant: Option<NativeConstant>,
}

fn fallback(
    code: impl Into<String>,
    message: impl Into<String>,
    instruction: Option<(&ogma_core_ir::Instruction, &str)>,
) -> FallbackDiagnostic {
    match instruction {
        Some((item, operation)) => FallbackDiagnostic {
            code: code.into(),
            message: message.into(),
            instruction_id: Some(item.id.clone()),
            operation: Some(operation.to_owned()),
            attributes: Some(item.attributes.clone()),
            source: Some(item.source.clone()),
            effects: Some(item.effects),
            effect_in: item.effect_in.clone(),
            effect_out: item.effect_out.clone(),
            exception: item.exception.clone(),
        },
        None => FallbackDiagnostic {
            code: code.into(),
            message: message.into(),
            instruction_id: None,
            operation: None,
            attributes: None,
            source: None,
            effects: None,
            effect_in: None,
            effect_out: None,
            exception: None,
        },
    }
}

fn native_constant_from_attributes(
    attributes: &BTreeMap<String, JsonValue>,
) -> Option<NativeConstant> {
    match attributes.get("literal")?.as_str()? {
        "number" => {
            let value = match attributes.get("value")? {
                JsonValue::Number(number) => number.as_f64()?,
                JsonValue::String(special) => match special.as_str() {
                    "NaN" => f64::NAN,
                    "Infinity" => f64::INFINITY,
                    "-Infinity" => f64::NEG_INFINITY,
                    "-0" => -0.0,
                    _ => return None,
                },
                _ => return None,
            };
            Some(NativeConstant::f64(value))
        }
        "boolean" => {
            let value = attributes.get("value")?.as_bool()?;
            Some(NativeConstant::I1 { value })
        }
        _ => None,
    }
}

fn constant_from_instruction(instruction: &ogma_core_ir::Instruction) -> Option<ValueFact> {
    if instruction.op != "js.constant" || !instruction.operands.is_empty() {
        return None;
    }
    let constant = native_constant_from_attributes(&instruction.attributes)?;
    let value_type = match constant {
        NativeConstant::F64 { .. } => NativeType::F64,
        NativeConstant::I1 { .. } => NativeType::I1,
    };
    Some(ValueFact {
        value_type,
        constant: Some(constant),
    })
}

fn folded_constant_for_operation(
    operation: &str,
    operands: &[String],
    definitions: &HashMap<String, NativeType>,
    constants: &HashMap<String, NativeConstant>,
) -> Option<NativeConstant> {
    match operation {
        "js.strict_equal" if operands.len() == 2 => {
            let left_type = definitions.get(&operands[0])?;
            let right_type = definitions.get(&operands[1])?;
            if left_type != right_type {
                return Some(NativeConstant::I1 { value: false });
            }
            match (constants.get(&operands[0])?, constants.get(&operands[1])?) {
                (NativeConstant::F64 { bits: left }, NativeConstant::F64 { bits: right })
                    if *left_type == NativeType::F64 =>
                {
                    Some(NativeConstant::I1 {
                        value: f64::from_bits(*left) == f64::from_bits(*right),
                    })
                }
                (NativeConstant::I1 { value: left }, NativeConstant::I1 { value: right })
                    if *left_type == NativeType::I1 =>
                {
                    Some(NativeConstant::I1 {
                        value: left == right,
                    })
                }
                _ => None,
            }
        }
        "js.less_than" | "js.greater_than" if operands.len() == 2 => {
            if definitions.get(&operands[0]) != Some(&NativeType::F64)
                || definitions.get(&operands[1]) != Some(&NativeType::F64)
            {
                return None;
            }
            let NativeConstant::F64 { bits: left } = constants.get(&operands[0])? else {
                return None;
            };
            let NativeConstant::F64 { bits: right } = constants.get(&operands[1])? else {
                return None;
            };
            let left = f64::from_bits(*left);
            let right = f64::from_bits(*right);
            Some(NativeConstant::I1 {
                value: if operation == "js.less_than" {
                    left < right
                } else {
                    left > right
                },
            })
        }
        "js.to_boolean" if operands.len() == 1 => match constants.get(&operands[0])? {
            NativeConstant::F64 { bits } => {
                let value = f64::from_bits(*bits);
                Some(NativeConstant::I1 {
                    value: !value.is_nan() && value != 0.0,
                })
            }
            NativeConstant::I1 { value } => Some(NativeConstant::I1 { value: *value }),
        },
        "js.to_number" if operands.len() == 1 => match constants.get(&operands[0])? {
            NativeConstant::F64 { bits } => Some(NativeConstant::F64 { bits: *bits }),
            NativeConstant::I1 { value } => Some(NativeConstant::f64(u8::from(*value) as f64)),
        },
        _ => None,
    }
}

fn analyse_native_constant_values(
    function: &NativeFunction,
    definitions: &HashMap<String, NativeType>,
) -> HashMap<String, NativeConstant> {
    let instruction_count = function
        .blocks
        .iter()
        .map(|block| block.instructions.len())
        .sum::<usize>();
    let mut constants = HashMap::<String, NativeConstant>::new();
    for _ in 0..instruction_count.saturating_add(1) {
        let mut changed = false;
        for block in &function.blocks {
            for instruction in &block.instructions {
                let constant = match instruction.core_ir_operation.as_str() {
                    "js.constant" if instruction.operands.is_empty() => {
                        native_constant_from_attributes(&instruction.attributes)
                    }
                    "js.copy" if instruction.operands.len() == 1 => {
                        constants.get(&instruction.operands[0]).copied()
                    }
                    operation => folded_constant_for_operation(
                        operation,
                        &instruction.operands,
                        definitions,
                        &constants,
                    ),
                };
                if let Some(constant) = constant
                    && constants.get(&instruction.result) != Some(&constant)
                {
                    constants.insert(instruction.result.clone(), constant);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    constants
}

fn operand_fact<'a>(
    instruction: &'a ogma_core_ir::Instruction,
    index: usize,
    facts: &'a HashMap<String, ValueFact>,
) -> Option<ValueFact> {
    facts.get(instruction.operands.get(index)?).copied()
}

fn result_fact(
    instruction: &ogma_core_ir::Instruction,
    facts: &HashMap<String, ValueFact>,
    binding_types: &HashMap<String, NativeType>,
) -> Option<ValueFact> {
    let result = instruction.result.as_ref()?;
    if let Some(constant) = constant_from_instruction(instruction) {
        return Some(constant);
    }
    match instruction.op.as_str() {
        // Lexical reads use a native stack slot only after binding analysis proves
        // the slot itself is F64; a transient operand fact is not sufficient.
        "env.load" if instruction.operands.is_empty() => {
            let binding = instruction.attributes.get("binding")?.as_str()?;
            (binding_types.get(binding) == Some(&NativeType::F64)).then_some(ValueFact {
                value_type: NativeType::F64,
                constant: None,
            })
        }
        // A numeric RHS cannot specialize a Dynamic/Boxed lexical cell. Preserve
        // its Runtime representation unless the binding already has an F64 proof.
        "env.store" if instruction.operands.len() == 1 => {
            let binding = instruction.attributes.get("binding")?.as_str()?;
            let input = operand_fact(instruction, 0, facts)?;
            (binding_types.get(binding) == Some(&NativeType::F64)
                && input.value_type == NativeType::F64)
                .then_some(input)
        }
        "js.strict_equal"
            if instruction.operands.len() == 2
                && NativeType::from_declaration(result.semantic_type, result.representation)
                    == Some(NativeType::I1) =>
        {
            let left = operand_fact(instruction, 0, facts)?;
            let right = operand_fact(instruction, 1, facts)?;
            if left.value_type == NativeType::GcRef || right.value_type == NativeType::GcRef {
                return None;
            }
            if left.value_type != right.value_type {
                return Some(ValueFact {
                    value_type: NativeType::I1,
                    constant: Some(NativeConstant::I1 { value: false }),
                });
            }
            let constant = match (left.constant, right.constant) {
                (Some(NativeConstant::F64 { bits: a }), Some(NativeConstant::F64 { bits: b })) => {
                    Some(NativeConstant::I1 {
                        value: f64::from_bits(a) == f64::from_bits(b),
                    })
                }
                (Some(NativeConstant::I1 { value: a }), Some(NativeConstant::I1 { value: b })) => {
                    Some(NativeConstant::I1 { value: a == b })
                }
                _ => None,
            };
            Some(ValueFact {
                value_type: NativeType::I1,
                constant,
            })
        }
        // Core IR v1 intentionally keeps generic js.add dynamic/boxed.
        // When both operands are proven Number/F64, ECMAScript addition must
        // produce a Number. Keep the canonical declaration untouched while
        // carrying that proven physical F64 representation through native SSA.
        "js.add"
            if instruction.operands.len() == 2
                && result.semantic_type == SemanticType::Dynamic
                && result.representation == Representation::Boxed =>
        {
            let left = operand_fact(instruction, 0, facts)?;
            let right = operand_fact(instruction, 1, facts)?;
            if left.value_type != NativeType::F64 || right.value_type != NativeType::F64 {
                return None;
            }
            Some(ValueFact {
                value_type: NativeType::F64,
                constant: None,
            })
        }
        "js.subtract" | "js.multiply"
            if instruction.operands.len() == 2
                && (NativeType::from_declaration(result.semantic_type, result.representation)
                    == Some(NativeType::F64)
                    || (result.semantic_type == SemanticType::Dynamic
                        && result.representation == Representation::Boxed)) =>
        {
            let left = operand_fact(instruction, 0, facts)?;
            let right = operand_fact(instruction, 1, facts)?;
            if left.value_type != NativeType::F64 || right.value_type != NativeType::F64 {
                return None;
            }
            Some(ValueFact {
                value_type: NativeType::F64,
                constant: None,
            })
        }
        "js.less_than" | "js.greater_than"
            if instruction.operands.len() == 2
                && (NativeType::from_declaration(result.semantic_type, result.representation)
                    == Some(NativeType::I1)
                    || (result.semantic_type == SemanticType::Dynamic
                        && result.representation == Representation::Boxed)) =>
        {
            let left = operand_fact(instruction, 0, facts)?;
            let right = operand_fact(instruction, 1, facts)?;
            if left.value_type != NativeType::F64 || right.value_type != NativeType::F64 {
                return None;
            }
            let constant = match (
                left.constant.and_then(NativeConstant::as_f64),
                right.constant.and_then(NativeConstant::as_f64),
            ) {
                (Some(a), Some(b)) => Some(NativeConstant::I1 {
                    value: if instruction.op == "js.less_than" {
                        a < b
                    } else {
                        a > b
                    },
                }),
                _ => None,
            };
            Some(ValueFact {
                value_type: NativeType::I1,
                constant,
            })
        }
        "js.to_boolean"
            if instruction.operands.len() == 1
                && NativeType::from_declaration(result.semantic_type, result.representation)
                    == Some(NativeType::I1) =>
        {
            let input = operand_fact(instruction, 0, facts)?;
            if input.value_type == NativeType::GcRef {
                return None;
            }
            let constant = match input.constant {
                Some(NativeConstant::F64 { bits }) => {
                    let value = f64::from_bits(bits);
                    Some(NativeConstant::I1 {
                        value: !value.is_nan() && value != 0.0,
                    })
                }
                Some(NativeConstant::I1 { value }) => Some(NativeConstant::I1 { value }),
                None => None,
            };
            Some(ValueFact {
                value_type: NativeType::I1,
                constant,
            })
        }
        "js.to_number"
            if instruction.operands.len() == 1
                && NativeType::from_declaration(result.semantic_type, result.representation)
                    == Some(NativeType::F64) =>
        {
            let input = operand_fact(instruction, 0, facts)?;
            match input.value_type {
                NativeType::F64 => Some(input),
                NativeType::I1 => Some(ValueFact {
                    value_type: NativeType::F64,
                    constant: match input.constant {
                        Some(NativeConstant::I1 { value }) => {
                            Some(NativeConstant::f64(u8::from(value) as f64))
                        }
                        Some(NativeConstant::F64 { .. }) | None => None,
                    },
                }),
                NativeType::GcRef => None,
            }
        }
        "js.get_property"
            if instruction.operands.len() == 1
                && result.semantic_type == SemanticType::Dynamic
                && result.representation == Representation::Boxed
                && operand_fact(instruction, 0, facts)
                    .is_some_and(|fact| fact.value_type == NativeType::GcRef) =>
        {
            Some(ValueFact {
                value_type: NativeType::GcRef,
                constant: None,
            })
        }
        "js.set_property"
            if instruction.operands.len() == 2
                && result.semantic_type == SemanticType::Dynamic
                && result.representation == Representation::Boxed
                && instruction.operands.iter().all(|operand| {
                    facts
                        .get(operand)
                        .is_some_and(|fact| fact.value_type == NativeType::GcRef)
                }) =>
        {
            Some(ValueFact {
                value_type: NativeType::GcRef,
                constant: None,
            })
        }
        "js.object_create"
            if instruction.operands.is_empty()
                && (NativeType::from_declaration(result.semantic_type, result.representation)
                    == Some(NativeType::GcRef)
                    || (result.semantic_type == SemanticType::Dynamic
                        && result.representation == Representation::Boxed)) =>
        {
            Some(ValueFact {
                value_type: NativeType::GcRef,
                constant: None,
            })
        }
        "js.call" | "js.construct"
            if instruction.operands.len() >= 2
                && result.semantic_type == SemanticType::Dynamic
                && result.representation == Representation::Boxed
                && instruction.operands.iter().all(|operand| {
                    facts
                        .get(operand)
                        .is_some_and(|fact| fact.value_type == NativeType::GcRef)
                }) =>
        {
            Some(ValueFact {
                value_type: NativeType::GcRef,
                constant: None,
            })
        }
        "host.call"
            if result.semantic_type == SemanticType::Dynamic
                && result.representation == Representation::Boxed
                && instruction.operands.iter().all(|operand| {
                    facts
                        .get(operand)
                        .is_some_and(|fact| fact.value_type == NativeType::GcRef)
                }) =>
        {
            Some(ValueFact {
                // Host capabilities return arbitrary tagged Runtime Values. Keep
                // the callback-scoped managed handle, never assume a raw F64.
                value_type: NativeType::GcRef,
                constant: None,
            })
        }
        "js.copy" if instruction.operands.len() == 1 => {
            let input = operand_fact(instruction, 0, facts)?;
            let preserves_declared_type =
                NativeType::from_declaration(result.semantic_type, result.representation)
                    == Some(input.value_type);
            let preserves_guarded_number = input.value_type == NativeType::F64
                && result.semantic_type == SemanticType::Dynamic
                && result.representation == Representation::Boxed;
            (preserves_declared_type || preserves_guarded_number).then_some(input)
        }
        _ => None,
    }
}

fn native_return_type(
    document: &FunctionDocument,
    facts: &HashMap<String, ValueFact>,
) -> Option<NativeType> {
    let function = &document.function;
    let signature = function.return_signature.as_ref()?;
    if signature.semantic_type == SemanticType::Undefined
        && signature.representation == Representation::Boxed
    {
        // Undefined is an immediate ECMAScript value, not a managed GC reference.
        // Representation::Boxed alone is only an abstract carrier classification;
        // it cannot establish the concrete native GcRef return ABI.
        return None;
    }
    if signature.semantic_type == SemanticType::Dynamic
        && signature.representation == Representation::Boxed
    {
        // The declared Dynamic/Boxed signature does not identify the physical
        // return ABI. Specialize only when every Core IR return carries one
        // proven native representation; bare and mixed returns stay portable.
        let mut inferred = None;
        let mut saw_return = false;
        for block in &function.blocks {
            if let Terminator::Return { value, .. } = &block.terminator {
                saw_return = true;
                let value = value.as_ref()?;
                let value_type = facts.get(value)?.value_type;
                if !matches!(value_type, NativeType::F64 | NativeType::GcRef)
                    || inferred.is_some_and(|previous| previous != value_type)
                {
                    return None;
                }
                inferred = Some(value_type);
            }
        }
        return if saw_return { inferred } else { None };
    }

    NativeType::from_declaration(signature.semantic_type, signature.representation)
}

fn numeric_arithmetic_has_proven_f64_operands(
    instruction: &ogma_core_ir::Instruction,
    facts: &HashMap<String, ValueFact>,
) -> bool {
    matches!(
        instruction.op.as_str(),
        "js.add" | "js.subtract" | "js.multiply"
    ) && instruction.operands.len() == 2
        && instruction.operands.iter().all(|operand| {
            facts
                .get(operand)
                .is_some_and(|fact| fact.value_type == NativeType::F64)
        })
        && instruction.result.as_ref().is_some_and(|result| {
            facts
                .get(&result.id)
                .is_some_and(|fact| fact.value_type == NativeType::F64)
        })
}

/// Derive physical SSA facts from verified value definitions and proven
/// primitive operations. The canonical Core IR document is never rewritten.
/// Whether an uncaptured local binding can be materialized as a scalar stack slot.
fn is_uncaptured_mutable_local(document: &FunctionDocument, binding_id: &str) -> bool {
    let mut matches = document
        .function
        .environment
        .bindings
        .iter()
        .filter(|binding| binding.id == binding_id);
    let Some(binding) = matches.next() else {
        return false;
    };
    matches.next().is_none()
        && binding.mutable
        && matches!(binding.kind, BindingKind::Parameter | BindingKind::Let)
        && !document
            .function
            .captures
            .iter()
            .any(|capture| capture.binding == binding_id)
        && (binding.kind != BindingKind::Parameter
            || document
                .function
                .parameters
                .iter()
                .any(|parameter| parameter.binding == binding_id))
}

fn instruction_binding(instruction: &ogma_core_ir::Instruction) -> Option<&str> {
    instruction.attributes.get("binding")?.as_str()
}

/// Prove that every lexical load is preceded by an initialization store on all paths.
/// Stores in the same block must precede the load; stores in another block must dominate it.
fn binding_initialization_dominates_all_accesses(
    function: &ogma_core_ir::Function,
    binding_id: &str,
) -> bool {
    let is_parameter = function
        .parameters
        .iter()
        .any(|parameter| parameter.binding == binding_id);
    let mut predecessors = function
        .blocks
        .iter()
        .map(|block| (block.id.clone(), Vec::<String>::new()))
        .collect::<HashMap<_, _>>();
    for block in &function.blocks {
        let targets: Vec<&str> = match &block.terminator {
            Terminator::Jump { target, .. } => vec![target],
            Terminator::Branch {
                then_edge,
                else_edge,
                ..
            } => vec![then_edge.target.as_str(), else_edge.target.as_str()],
            Terminator::Return { .. } | Terminator::Unreachable { .. } => Vec::new(),
        };
        for target in targets {
            let Some(items) = predecessors.get_mut(target) else {
                return false;
            };
            items.push(block.id.clone());
        }
    }

    let all_blocks = function
        .blocks
        .iter()
        .map(|block| block.id.clone())
        .collect::<HashSet<_>>();
    let mut dominators = function
        .blocks
        .iter()
        .map(|block| {
            (
                block.id.clone(),
                if block.id == function.entry_block {
                    HashSet::from([block.id.clone()])
                } else {
                    all_blocks.clone()
                },
            )
        })
        .collect::<HashMap<_, _>>();
    loop {
        let mut changed = false;
        for block in &function.blocks {
            if block.id == function.entry_block {
                continue;
            }
            let incoming = &predecessors[&block.id];
            let mut next = incoming
                .first()
                .map(|first| dominators[first].clone())
                .unwrap_or_default();
            for predecessor in incoming.iter().skip(1) {
                let previous = &dominators[predecessor];
                next.retain(|candidate| previous.contains(candidate));
            }
            next.insert(block.id.clone());
            if dominators[&block.id] != next {
                dominators.insert(block.id.clone(), next);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let accesses = function
        .blocks
        .iter()
        .flat_map(|block| {
            block
                .instructions
                .iter()
                .enumerate()
                .filter(move |(_, instruction)| {
                    matches!(instruction.op.as_str(), "env.load" | "env.store")
                        && instruction_binding(instruction) == Some(binding_id)
                })
                .map(move |(index, _)| (block.id.as_str(), index))
        })
        .collect::<Vec<_>>();
    if accesses.is_empty() {
        return false;
    }

    if is_parameter {
        // The function argument initializes the F64 stack slot in the entry
        // prologue, before the first Runtime poll and before every Core IR op.
        return accesses.iter().all(|(block, _)| {
            dominators
                .get(*block)
                .is_some_and(|items| items.contains(&function.entry_block))
        });
    }

    let stores = function
        .blocks
        .iter()
        .flat_map(|block| {
            block
                .instructions
                .iter()
                .enumerate()
                .filter(move |(_, instruction)| {
                    instruction.op == "env.store"
                        && instruction_binding(instruction) == Some(binding_id)
                })
                .map(move |(index, _)| (block.id.as_str(), index))
        })
        .collect::<Vec<_>>();
    if stores.is_empty() {
        return false;
    }

    // One initializer must dominate every subsequent read and write. This rejects
    // branch-local initialization, possible TDZ paths and loop-only initialization.
    stores.iter().any(|(initializer_block, initializer_index)| {
        accesses.iter().all(|(access_block, access_index)| {
            if initializer_block == access_block {
                initializer_index <= access_index
            } else {
                dominators
                    .get(*access_block)
                    .is_some_and(|items| items.contains(*initializer_block))
            }
        })
    })
}

fn dominating_let_initializer<'a>(
    function: &'a ogma_core_ir::Function,
    binding_id: &str,
) -> Option<&'a ogma_core_ir::Instruction> {
    if function
        .parameters
        .iter()
        .any(|parameter| parameter.binding == binding_id)
    {
        return None;
    }
    let mut predecessors = function
        .blocks
        .iter()
        .map(|block| (block.id.clone(), Vec::<String>::new()))
        .collect::<HashMap<_, _>>();
    for block in &function.blocks {
        let targets: Vec<&str> = match &block.terminator {
            Terminator::Jump { target, .. } => vec![target],
            Terminator::Branch {
                then_edge,
                else_edge,
                ..
            } => vec![then_edge.target.as_str(), else_edge.target.as_str()],
            Terminator::Return { .. } | Terminator::Unreachable { .. } => Vec::new(),
        };
        for target in targets {
            predecessors.get_mut(target)?.push(block.id.clone());
        }
    }

    let all_blocks = function
        .blocks
        .iter()
        .map(|block| block.id.clone())
        .collect::<HashSet<_>>();
    let mut dominators = function
        .blocks
        .iter()
        .map(|block| {
            (
                block.id.clone(),
                if block.id == function.entry_block {
                    HashSet::from([block.id.clone()])
                } else {
                    all_blocks.clone()
                },
            )
        })
        .collect::<HashMap<_, _>>();
    loop {
        let mut changed = false;
        for block in &function.blocks {
            if block.id == function.entry_block {
                continue;
            }
            let incoming = predecessors.get(&block.id)?;
            let mut next = incoming
                .first()
                .and_then(|first| dominators.get(first).cloned())
                .unwrap_or_default();
            for predecessor in incoming.iter().skip(1) {
                let previous = dominators.get(predecessor)?;
                next.retain(|candidate| previous.contains(candidate));
            }
            next.insert(block.id.clone());
            if dominators.get(&block.id) != Some(&next) {
                dominators.insert(block.id.clone(), next);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let accesses = function
        .blocks
        .iter()
        .flat_map(|block| {
            block
                .instructions
                .iter()
                .enumerate()
                .filter(move |(_, instruction)| {
                    matches!(instruction.op.as_str(), "env.load" | "env.store")
                        && instruction_binding(instruction) == Some(binding_id)
                })
                .map(move |(index, _)| (block.id.as_str(), index))
        })
        .collect::<Vec<_>>();
    if !accesses.iter().any(|(block, _)| {
        function
            .blocks
            .iter()
            .find(|candidate| candidate.id == *block)
            .is_some_and(|candidate| {
                candidate.instructions.iter().any(|instruction| {
                    instruction.op == "env.load"
                        && instruction_binding(instruction) == Some(binding_id)
                })
            })
    }) {
        return None;
    }

    function
        .blocks
        .iter()
        .flat_map(|block| {
            block
                .instructions
                .iter()
                .enumerate()
                .filter(move |(_, instruction)| {
                    instruction.op == "env.store"
                        && instruction_binding(instruction) == Some(binding_id)
                })
                .map(move |(index, instruction)| (block.id.as_str(), index, instruction))
        })
        .find(|(initializer_block, initializer_index, _)| {
            accesses.iter().all(|(access_block, access_index)| {
                if initializer_block == access_block {
                    initializer_index <= access_index
                } else {
                    dominators
                        .get(*access_block)
                        .is_some_and(|items| items.contains(*initializer_block))
                }
            })
        })
        .map(|(_, _, instruction)| instruction)
}

/// Select only mutable Parameter/Let bindings whose reads are dominated by an
/// initialization store and whose complete store set is proven Number/F64.
/// No captured binding, outer binding, TDZ path, or non-numeric mutation is admitted.
fn native_stack_binding_ids(
    document: &FunctionDocument,
    facts: &HashMap<String, ValueFact>,
    binding_types: &HashMap<String, NativeType>,
) -> HashSet<String> {
    let function = &document.function;
    let mut used = HashSet::new();
    for instruction in function.blocks.iter().flat_map(|block| &block.instructions) {
        if matches!(instruction.op.as_str(), "env.load" | "env.store") {
            let Some(binding) = instruction_binding(instruction) else {
                return HashSet::new();
            };
            used.insert(binding.to_owned());
        }
    }

    used.retain(|binding_id| {
        if !is_uncaptured_mutable_local(document, binding_id)
            || binding_types.get(binding_id) != Some(&NativeType::F64)
            || !binding_initialization_dominates_all_accesses(function, binding_id)
        {
            return false;
        }
        function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .filter(|instruction| {
                matches!(instruction.op.as_str(), "env.load" | "env.store")
                    && instruction_binding(instruction) == Some(binding_id.as_str())
            })
            .all(|instruction| {
                let no_non_throw_effects = !instruction.effects.may_allocate
                    && !instruction.effects.may_gc
                    && !instruction.effects.may_suspend
                    && !instruction.effects.may_call_host
                    && !instruction.effects.may_reenter
                    && !instruction.effects.may_mutate_shape;
                let supported_exception = instruction.exception.is_none()
                    || matches!(instruction.exception, Some(ExceptionFlow::Propagate));
                let valid_value = match instruction.op.as_str() {
                    "env.load" => {
                        instruction.operands.is_empty()
                            && instruction.result.as_ref().is_some_and(|result| {
                                facts
                                    .get(&result.id)
                                    .is_some_and(|fact| fact.value_type == NativeType::F64)
                            })
                    }
                    "env.store" => {
                        instruction.operands.len() == 1
                            && facts
                                .get(&instruction.operands[0])
                                .is_some_and(|fact| fact.value_type == NativeType::F64)
                            && instruction.result.as_ref().is_some_and(|result| {
                                facts
                                    .get(&result.id)
                                    .is_some_and(|fact| fact.value_type == NativeType::F64)
                            })
                    }
                    _ => false,
                };
                no_non_throw_effects && supported_exception && valid_value
            })
    });
    used
}

fn analyse_value_facts(
    document: &FunctionDocument,
    number_guarded_entry: bool,
) -> (HashMap<String, ValueFact>, HashMap<String, NativeType>) {
    let function = &document.function;
    let mut facts = HashMap::new();
    let mut binding_types = HashMap::new();
    for parameter in &function.parameters {
        let declared =
            NativeType::from_declaration(parameter.semantic_type, parameter.representation);
        let guarded_number = number_guarded_entry
            && parameter.semantic_type == SemanticType::Dynamic
            && parameter.representation == Representation::Boxed;
        let value_type = if guarded_number {
            Some(NativeType::F64)
        } else {
            declared
        };
        if let Some(value_type) = value_type {
            facts.insert(
                parameter.id.clone(),
                ValueFact {
                    value_type,
                    constant: None,
                },
            );
            if is_uncaptured_mutable_local(document, &parameter.binding)
                && value_type == NativeType::F64
            {
                binding_types.insert(parameter.binding.clone(), value_type);
            }
        }
    }
    for binding in &function.environment.bindings {
        if is_uncaptured_mutable_local(document, &binding.id)
            && NativeType::from_declaration(binding.semantic_type, binding.representation)
                == Some(NativeType::F64)
        {
            binding_types.insert(binding.id.clone(), NativeType::F64);
        }
    }
    for block in &function.blocks {
        for parameter in &block.parameters {
            if let BlockParameter::Value(value) = parameter
                && let Some(value_type) = NativeType::from_block_value(value)
            {
                facts.insert(
                    value.id.clone(),
                    ValueFact {
                        value_type,
                        constant: None,
                    },
                );
            }
        }
    }
    let instruction_count = function
        .blocks
        .iter()
        .map(|block| block.instructions.len())
        .sum::<usize>();
    for _ in 0..instruction_count.saturating_add(1).max(8) {
        let mut changed = false;
        if number_guarded_entry {
            for binding in &function.environment.bindings {
                if binding.kind == BindingKind::Let
                    && binding.semantic_type == SemanticType::Dynamic
                    && binding.representation == Representation::Boxed
                    && !binding_types.contains_key(&binding.id)
                    && is_uncaptured_mutable_local(document, &binding.id)
                    && let Some(initializer) = dominating_let_initializer(function, &binding.id)
                    && initializer.operands.len() == 1
                    && facts
                        .get(&initializer.operands[0])
                        .is_some_and(|fact| fact.value_type == NativeType::F64)
                {
                    binding_types.insert(binding.id.clone(), NativeType::F64);
                    changed = true;
                }
            }
        }
        for block in &function.blocks {
            for instruction in &block.instructions {
                if let Some(result) = instruction.result.as_ref()
                    && let Some(fact) = result_fact(instruction, &facts, &binding_types)
                    && facts.get(&result.id).copied() != Some(fact)
                {
                    facts.insert(result.id.clone(), fact);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    (facts, binding_types)
}

fn edge_values(
    target: &BasicBlock,
    arguments: &[String],
    facts: &HashMap<String, ValueFact>,
) -> Result<Vec<String>> {
    if target.parameters.len() != arguments.len() {
        bail!(
            "native lowering edge argument count does not match target block {}",
            target.id
        );
    }
    let mut values = Vec::new();
    for (parameter, argument) in target.parameters.iter().zip(arguments) {
        if let BlockParameter::Value(expected) = parameter {
            let actual = facts.get(argument).ok_or_else(|| {
                anyhow!("no proven native representation for edge value {argument}")
            })?;
            if let Some(declared) = NativeType::from_block_value(expected)
                && actual.value_type != declared
            {
                bail!(
                    "edge value {argument} violates native representation of block parameter {}",
                    expected.id
                );
            }
            values.push(argument.clone());
        }
    }
    Ok(values)
}

fn edge_effect_arguments(target: &BasicBlock, arguments: &[String]) -> Vec<String> {
    target
        .parameters
        .iter()
        .zip(arguments)
        .filter_map(|(parameter, argument)| match parameter {
            BlockParameter::Effect(_) => Some(argument.clone()),
            BlockParameter::Value(_) => None,
        })
        .collect()
}

fn block_successors(block: &BasicBlock) -> Vec<&str> {
    match &block.terminator {
        Terminator::Jump { target, .. } => vec![target.as_str()],
        Terminator::Branch {
            then_edge,
            else_edge,
            ..
        } => {
            vec![then_edge.target.as_str(), else_edge.target.as_str()]
        }
        Terminator::Return { .. } | Terminator::Unreachable { .. } => Vec::new(),
    }
}

fn reverse_postorder(function: &ogma_core_ir::Function) -> Result<Vec<&BasicBlock>> {
    fn visit(
        id: &str,
        blocks: &HashMap<&str, &BasicBlock>,
        visited: &mut HashSet<String>,
        postorder: &mut Vec<String>,
    ) -> Result<()> {
        if !visited.insert(id.to_owned()) {
            return Ok(());
        }
        let block = blocks
            .get(id)
            .with_context(|| format!("Core IR successor block {id} is missing"))?;
        for successor in block_successors(block) {
            visit(successor, blocks, visited, postorder)?;
        }
        postorder.push(id.to_owned());
        Ok(())
    }

    let blocks = function
        .blocks
        .iter()
        .map(|block| (block.id.as_str(), block))
        .collect::<HashMap<_, _>>();
    let mut visited = HashSet::new();
    let mut ordered = Vec::with_capacity(function.blocks.len());
    let mut entry_postorder = Vec::new();
    visit(
        &function.entry_block,
        &blocks,
        &mut visited,
        &mut entry_postorder,
    )?;
    entry_postorder.reverse();
    ordered.extend(entry_postorder);
    for block in &function.blocks {
        if visited.contains(&block.id) {
            continue;
        }
        let mut component_postorder = Vec::new();
        visit(&block.id, &blocks, &mut visited, &mut component_postorder)?;
        component_postorder.reverse();
        ordered.extend(component_postorder);
    }
    ordered
        .into_iter()
        .map(|id| {
            blocks
                .get(id.as_str())
                .copied()
                .with_context(|| format!("Core IR block {id} disappeared during RPO ordering"))
        })
        .collect()
}

fn elided_effect_names(effects: ogma_core_ir::Effects) -> Vec<String> {
    let mut result = Vec::new();
    if effects.may_allocate {
        result.push("may_allocate".to_owned());
    }
    if effects.may_gc {
        result.push("may_gc".to_owned());
    }
    if effects.may_throw {
        result.push("may_throw".to_owned());
    }
    if effects.may_suspend {
        result.push("may_suspend".to_owned());
    }
    if effects.may_call_host {
        result.push("may_call_host".to_owned());
    }
    if effects.may_reenter {
        result.push("may_reenter".to_owned());
    }
    if effects.may_mutate_shape {
        result.push("may_mutate_shape".to_owned());
    }
    result
}

/// Specialize a conservative Core IR GC-liveness plan to the physical values
/// proven by native lowering. A Core IR `dynamic/boxed` result may become a
/// primitive F64/I1 only when `analyse_value_facts` proves its exact semantics
/// (for example Number + Number). Such a native scalar must not occupy a GC
/// shadow-root slot. Unknown facts remain rooted conservatively.
fn specialize_gc_frame_for_native_facts(
    mut frame: NativeGcFramePlan,
    facts: &HashMap<String, ValueFact>,
    document: Option<&FunctionDocument>,
) -> Result<NativeGcFramePlan> {
    frame
        .validate()
        .context("validate conservative Core IR GC frame before specialization")?;
    // Core IR liveness emits InstructionAfter maps for managed results. When
    // native facts prove a boxed declaration is actually a primitive scalar,
    // that result no longer needs a GC slot and the conservative pass omits
    // its after-map. A budget poll still needs an exact map at the completed
    // operation. For a final instruction followed by exactly one CFG edge,
    // the outgoing edge's source live-set is the exact pre-transfer live-set
    // after that instruction. Materialize a distinct InstructionAfter map
    // with those live slots and without edge-transfer obligations.
    let mut cleanup = frame
        .safepoints
        .pop()
        .context("native GC frame is missing its cleanup map")?;
    ensure!(
        cleanup.kind == native_gc_liveness::NativeGcSafepointKind::FrameCleanup,
        "native GC frame must end with its cleanup map"
    );
    if let Some(document) = document {
        for block in &document.function.blocks {
            let Some(instruction) = block.instructions.last() else {
                continue;
            };
            let Some(result) = instruction.result.as_ref() else {
                continue;
            };
            if !facts
                .get(&result.id)
                .is_some_and(|fact| matches!(fact.value_type, NativeType::F64 | NativeType::I1))
            {
                continue;
            }
            if frame.safepoints.iter().any(|map| {
                map.kind == native_gc_liveness::NativeGcSafepointKind::InstructionAfter
                    && map.block_id.as_deref() == Some(block.id.as_str())
                    && map.instruction_id.as_deref() == Some(instruction.id.as_str())
            }) {
                continue;
            }
            let outgoing_edges = frame
                .safepoints
                .iter()
                .filter(|map| {
                    map.kind == native_gc_liveness::NativeGcSafepointKind::ControlFlowEdge
                        && map.block_id.as_deref() == Some(block.id.as_str())
                })
                .collect::<Vec<_>>();
            let [edge] = outgoing_edges.as_slice() else {
                // No unique pre-transfer map exists (e.g. a conditional branch).
                // Do not guess: a codegen profile needing this poll must provide
                // a more precise lowering-specific map or fall back.
                continue;
            };
            let after = native_gc_liveness::NativeGcSafepoint {
                id: cleanup.id,
                kind: native_gc_liveness::NativeGcSafepointKind::InstructionAfter,
                block_id: Some(block.id.clone()),
                instruction_id: Some(instruction.id.clone()),
                edge_target: None,
                exception_target: None,
                live_values: edge.live_values.clone(),
                live_slots: edge.live_slots.clone(),
                edge_transfers: Vec::new(),
                exception_transfers: Vec::new(),
                requires_exception_handoff: false,
                requires_continuation_transfer: false,
            };
            cleanup.id = cleanup
                .id
                .checked_add(1)
                .context("native GC cleanup safepoint ID overflow after poll-map synthesis")?;
            frame.safepoints.push(after);
        }
    }
    frame.safepoints.push(cleanup);

    let mut slot_remap = vec![None; frame.root_slot_count as usize];
    let mut roots = Vec::with_capacity(frame.roots.len());

    for root in frame.roots {
        if facts
            .get(&root.value_id)
            .is_some_and(|fact| matches!(fact.value_type, NativeType::F64 | NativeType::I1))
        {
            continue;
        }
        let old_slot = usize::try_from(root.slot)
            .context("native GC root slot does not fit the host address space")?;
        ensure!(
            old_slot < slot_remap.len(),
            "native GC root {} references missing old slot {}",
            root.value_id,
            root.slot
        );
        let new_slot = u32::try_from(roots.len())
            .context("specialized native GC root-slot count exceeds u32")?;
        slot_remap[old_slot] = Some(new_slot);
        roots.push(native_gc_liveness::NativeGcRootValue {
            value_id: root.value_id,
            slot: new_slot,
        });
    }

    for map in &mut frame.safepoints {
        let old_values = std::mem::take(&mut map.live_values);
        let old_slots = std::mem::take(&mut map.live_slots);
        ensure!(
            old_values.len() == old_slots.len(),
            "native GC safepoint {} has inconsistent value/slot vectors",
            map.id
        );
        for (value, old_slot) in old_values.into_iter().zip(old_slots) {
            let old_slot = usize::try_from(old_slot)
                .context("native GC live slot does not fit the host address space")?;
            if let Some(new_slot) = slot_remap.get(old_slot).copied().flatten() {
                map.live_values.push(value);
                map.live_slots.push(new_slot);
            }
        }

        let remap_transfer = |transfer: &mut native_gc_liveness::NativeGcRootTransfer| {
            let Some(source_slot) = slot_remap
                .get(transfer.source_slot as usize)
                .copied()
                .flatten()
            else {
                return false;
            };
            let Some(destination_slot) = slot_remap
                .get(transfer.destination_slot as usize)
                .copied()
                .flatten()
            else {
                return false;
            };
            transfer.source_slot = source_slot;
            transfer.destination_slot = destination_slot;
            true
        };
        map.edge_transfers.retain_mut(remap_transfer);
        map.exception_transfers.retain_mut(remap_transfer);
    }

    frame.root_slot_count =
        u32::try_from(roots.len()).context("specialized native GC root-slot count exceeds u32")?;
    frame.roots = roots;
    frame
        .validate()
        .context("validate GC frame specialized to native value representations")?;
    Ok(frame)
}
/// Return true only for the deliberately narrow Core IR call-boundary profile
/// that can be lowered through the shared Runtime ABI without synthesizing JS semantics.
fn declared_native_object_kind(
    semantic_type: SemanticType,
    representation: Representation,
) -> Option<NativeObjectKind> {
    match (semantic_type, representation) {
        (
            SemanticType::Object | SemanticType::Array | SemanticType::Function,
            Representation::ObjectRef,
        ) => Some(NativeObjectKind::Object),
        (SemanticType::Array, Representation::ArrayRef) => Some(NativeObjectKind::Array),
        (SemanticType::Function, Representation::FunctionRef) => Some(NativeObjectKind::Function),
        _ => None,
    }
}

fn native_object_kind_for_value(
    function: &ogma_core_ir::Function,
    value_id: &str,
    visiting: &mut HashSet<String>,
) -> Option<NativeObjectKind> {
    if !visiting.insert(value_id.to_owned()) {
        return None;
    }
    if let Some(parameter) = function
        .parameters
        .iter()
        .find(|parameter| parameter.id == value_id)
    {
        return declared_native_object_kind(parameter.semantic_type, parameter.representation);
    }
    for block in &function.blocks {
        if let Some(BlockParameter::Value(parameter)) = block.parameters.iter().find(
            |parameter| matches!(parameter, BlockParameter::Value(value) if value.id == value_id),
        ) && let Some(kind) =
            declared_native_object_kind(parameter.semantic_type, parameter.representation)
        {
            return Some(kind);
        }
        for instruction in &block.instructions {
            let Some(result) = instruction
                .result
                .as_ref()
                .filter(|result| result.id == value_id)
            else {
                continue;
            };
            if let Some(kind) =
                declared_native_object_kind(result.semantic_type, result.representation)
            {
                return Some(kind);
            }
            return match instruction.op.as_str() {
                "js.object_create" if instruction.operands.is_empty() => {
                    Some(NativeObjectKind::Object)
                }
                "js.array_create" if instruction.operands.is_empty() => {
                    Some(NativeObjectKind::Array)
                }
                "js.copy" if instruction.operands.len() == 1 => {
                    native_object_kind_for_value(function, &instruction.operands[0], visiting)
                }
                _ => None,
            };
        }
    }
    None
}

fn named_property_read_receiver_kind(
    function: &ogma_core_ir::Function,
    instruction: &ogma_core_ir::Instruction,
) -> Option<NativeObjectKind> {
    if instruction.op != "js.get_property"
        || instruction.operands.len() != 1
        || instruction.result.as_ref().is_none_or(|result| {
            result.semantic_type != SemanticType::Dynamic
                || result.representation != Representation::Boxed
        })
        || !instruction
            .attributes
            .get("key")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|key| key.len() <= MAX_C_PROPERTY_KEY_BYTES)
        || !instruction.effects.may_allocate
        || !instruction.effects.may_gc
        || !instruction.effects.may_throw
        || instruction.effects.may_suspend
        || !instruction.effects.may_call_host
        || !instruction.effects.may_reenter
        || !instruction.effects.may_mutate_shape
        || !matches!(instruction.exception, Some(ExceptionFlow::Propagate))
    {
        return None;
    }
    native_object_kind_for_value(function, &instruction.operands[0], &mut HashSet::new())
}

fn is_supported_named_property_read(
    function: &ogma_core_ir::Function,
    instruction: &ogma_core_ir::Instruction,
) -> bool {
    named_property_read_receiver_kind(function, instruction).is_some()
}

fn named_property_write_receiver_kind(
    function: &ogma_core_ir::Function,
    instruction: &ogma_core_ir::Instruction,
) -> Option<NativeObjectKind> {
    if instruction.op != "js.set_property"
        || instruction.operands.len() != 2
        || instruction.result.as_ref().is_none_or(|result| {
            result.semantic_type != SemanticType::Dynamic
                || result.representation != Representation::Boxed
        })
        || !instruction
            .attributes
            .get("key")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|key| key.len() <= MAX_C_PROPERTY_KEY_BYTES)
        || !instruction.effects.may_allocate
        || !instruction.effects.may_gc
        || !instruction.effects.may_throw
        || instruction.effects.may_suspend
        || !instruction.effects.may_call_host
        || !instruction.effects.may_reenter
        || !instruction.effects.may_mutate_shape
        || !matches!(instruction.exception, Some(ExceptionFlow::Propagate))
    {
        return None;
    }
    native_object_kind_for_value(function, &instruction.operands[0], &mut HashSet::new())
}

fn is_supported_named_property_write(
    function: &ogma_core_ir::Function,
    instruction: &ogma_core_ir::Instruction,
) -> bool {
    named_property_write_receiver_kind(function, instruction).is_some()
}

fn is_supported_reentrant_construct_profile(
    document: &FunctionDocument,
    instruction: &ogma_core_ir::Instruction,
) -> bool {
    let function = &document.function;
    if instruction.op != "js.construct"
        || !function.captures.is_empty()
        || function.blocks.len() != 1
        || function.parameters.is_empty()
        || function.parameters.len() > MAX_NATIVE_JS_CALL_ARGUMENTS + 1
        || function.parameters.iter().any(|parameter| {
            parameter.semantic_type != SemanticType::Dynamic
                || parameter.representation != Representation::Boxed
        })
        || function.return_signature.as_ref().is_none_or(|signature| {
            signature.semantic_type != SemanticType::Dynamic
                || signature.representation != Representation::Boxed
        })
        || instruction.operands.len() != function.parameters.len() + 1
        || instruction.operands.first() != instruction.operands.get(1)
        || instruction.operands.first()
            != function.parameters.first().map(|parameter| &parameter.id)
        || instruction.operands[2..]
            .iter()
            .zip(&function.parameters[1..])
            .any(|(operand, parameter)| operand != &parameter.id)
        || instruction.result.as_ref().is_none_or(|result| {
            result.semantic_type != SemanticType::Dynamic
                || result.representation != Representation::Boxed
        })
        || instruction.effects.may_suspend
        || !instruction.effects.may_allocate
        || !instruction.effects.may_gc
        || !instruction.effects.may_throw
        || !instruction.effects.may_call_host
        || !instruction.effects.may_reenter
        || !instruction.effects.may_mutate_shape
        || !matches!(instruction.exception, Some(ExceptionFlow::Propagate))
    {
        return false;
    }

    let block = &function.blocks[0];
    block.exception_parameter.is_none()
        && block.instructions.len() == 1
        && block.instructions[0].id == instruction.id
        && block
            .parameters
            .iter()
            .all(|parameter| matches!(parameter, BlockParameter::Effect(_)))
        && matches!(
            &block.terminator,
            Terminator::Return { value: Some(value), .. }
                if instruction.result.as_ref().is_some_and(|result| result.id == *value)
        )
}

fn is_supported_reentrant_call_profile(
    document: &FunctionDocument,
    instruction: &ogma_core_ir::Instruction,
) -> bool {
    let function = &document.function;
    if instruction.op != "js.call"
        || !function.captures.is_empty()
        || function.blocks.len() != 1
        || function.parameters.len() < 2
        || function.parameters.len() > MAX_NATIVE_JS_CALL_ARGUMENTS + 2
        || function.parameters[0].semantic_type != SemanticType::Function
        || function.parameters[0].representation != Representation::FunctionRef
        || function.parameters[1..].iter().any(|parameter| {
            parameter.semantic_type != SemanticType::Dynamic
                || parameter.representation != Representation::Boxed
        })
        || function.return_signature.as_ref().is_none_or(|signature| {
            signature.semantic_type != SemanticType::Dynamic
                || signature.representation != Representation::Boxed
        })
        || instruction.operands.len() != function.parameters.len()
        || instruction
            .operands
            .iter()
            .zip(&function.parameters)
            .any(|(operand, parameter)| operand != &parameter.id)
        || instruction.result.as_ref().is_none_or(|result| {
            result.semantic_type != SemanticType::Dynamic
                || result.representation != Representation::Boxed
        })
        || instruction.effects.may_suspend
        || !instruction.effects.may_allocate
        || !instruction.effects.may_gc
        || !instruction.effects.may_throw
        || !instruction.effects.may_call_host
        || !instruction.effects.may_reenter
        || !instruction.effects.may_mutate_shape
        || !matches!(instruction.exception, Some(ExceptionFlow::Propagate))
    {
        return false;
    }

    let block = &function.blocks[0];
    block.exception_parameter.is_none()
        && block.instructions.len() == 1
        && block.instructions[0].id == instruction.id
        && block
            .parameters
            .iter()
            .all(|parameter| matches!(parameter, BlockParameter::Effect(_)))
        && matches!(
            &block.terminator,
            Terminator::Return { value: Some(value), .. }
                if instruction.result.as_ref().is_some_and(|result| result.id == *value)
        )
}

fn is_supported_static_host_call_profile(
    document: &FunctionDocument,
    instruction: &ogma_core_ir::Instruction,
) -> bool {
    let function = &document.function;
    let Some(capability) = instruction
        .attributes
        .get("symbol")
        .and_then(JsonValue::as_str)
    else {
        return false;
    };
    // Generic host.call remains portable by default. Native dispatch requires
    // an explicit compiler/linker ABI binding carried in verified Core IR.
    if instruction
        .attributes
        .get("runtime_abi")
        .and_then(JsonValue::as_str)
        != Some(NATIVE_HOST_CAPABILITY_CALL_ABI_V1)
    {
        return false;
    }
    !capability.is_empty()
        && capability.len() <= 255
        && !capability.bytes().any(|byte| byte == 0)
        && instruction.op == "host.call"
        && function.captures.is_empty()
        && function.blocks.len() == 1
        && function.parameters.len() <= MAX_NATIVE_HOST_CALL_ARGUMENTS
        && function.parameters.iter().all(|parameter| {
            parameter.semantic_type == SemanticType::Dynamic
                && parameter.representation == Representation::Boxed
        })
        && function.return_signature.as_ref().is_some_and(|signature| {
            signature.semantic_type == SemanticType::Dynamic
                && signature.representation == Representation::Boxed
        })
        && instruction.operands.len() == function.parameters.len()
        && instruction
            .operands
            .iter()
            .zip(&function.parameters)
            .all(|(operand, parameter)| operand == &parameter.id)
        && instruction.result.as_ref().is_some_and(|result| {
            result.semantic_type == SemanticType::Dynamic
                && result.representation == Representation::Boxed
        })
        && instruction.effects.may_allocate
        && instruction.effects.may_gc
        && instruction.effects.may_throw
        && !instruction.effects.may_suspend
        && instruction.effects.may_call_host
        && instruction.effects.may_reenter
        && instruction.effects.may_mutate_shape
        && matches!(instruction.exception, Some(ExceptionFlow::Propagate))
        && function.blocks[0].exception_parameter.is_none()
        && function.blocks[0].instructions.len() == 1
        && function.blocks[0].instructions[0].id == instruction.id
        && function.blocks[0]
            .parameters
            .iter()
            .all(|parameter| matches!(parameter, BlockParameter::Effect(_)))
        && matches!(
            &function.blocks[0].terminator,
            Terminator::Return { value: Some(value), .. }
                if instruction.result.as_ref().is_some_and(|result| result.id == *value)
        )
}

/// Lower one verified function into the common native SSA form or return an
/// explicit portable fallback decision. Entry values are specialized to proven
/// scalar values or opaque callback-scoped Runtime handles; unsupported callers
/// retain the portable path.
pub fn lower_function(document: &FunctionDocument) -> Result<LoweringDecision> {
    lower_function_internal(document, false)
}

/// Lower a function for the Runtime's guarded Number/F64 native entry.
///
/// Dynamic/boxed entry parameters are specialized only for this plan: the VM
/// checks every argument with `Value::as_number` before native dispatch and
/// falls back to the original OGMB function on any guard miss.
pub fn lower_function_with_number_guard(document: &FunctionDocument) -> Result<LoweringDecision> {
    match lower_function_internal(document, true)? {
        native @ LoweringDecision::Native { .. } => Ok(native),
        guarded_fallback @ LoweringDecision::PortableFallback { .. } => {
            // When both the guarded application profile and the backend-neutral
            // profile reject a function, report the canonical backend-neutral
            // reasons. The Number guard changes admission only when it enables a
            // native plan; it must not duplicate or replace portable diagnostics.
            // If the generic profile would be native but the Number-only guard
            // rejects the entry, preserve the guarded fallback instead.
            match lower_function_internal(document, false)? {
                unguarded_fallback @ LoweringDecision::PortableFallback { .. } => {
                    Ok(unguarded_fallback)
                }
                LoweringDecision::Native { .. } => Ok(guarded_fallback),
            }
        }
    }
}

fn lower_function_internal(
    document: &FunctionDocument,
    number_guarded_entry: bool,
) -> Result<LoweringDecision> {
    let diagnostics = verify_document(document);
    if !diagnostics.is_empty() {
        let detail = diagnostics
            .iter()
            .map(|item| format!("{} at {}: {}", item.code, item.path, item.message))
            .collect::<Vec<_>>()
            .join("; ");
        bail!("Core IR verifier rejected function before native lowering: {detail}");
    }

    let function = &document.function;
    let gc_frame = analyze_native_gc_liveness(document)
        .map_err(|error| anyhow!("derive native GC frame plan: {error:#}"))?;
    let (facts, binding_types) = analyse_value_facts(document, number_guarded_entry);
    let stack_binding_ids = native_stack_binding_ids(document, &facts, &binding_types);
    let gc_frame = specialize_gc_frame_for_native_facts(gc_frame, &facts, Some(document))?;
    let mut reasons = Vec::new();

    if !function.captures.is_empty() {
        reasons.push(fallback(
            "native.closure_capture_fallback",
            "Captured lexical environments require the Runtime closure/cell lifecycle; retain this function on portable OGMB.",
            None,
        ));
    }
    if function.parameters.iter().any(|parameter| {
        !matches!(
            facts.get(&parameter.id).map(|fact| fact.value_type),
            Some(NativeType::F64 | NativeType::GcRef)
        )
    }) {
        reasons.push(fallback(
            "native.entry_signature_fallback",
            "The native entry ABI accepts proven Number/F64 or ObjectRef/GC-reference arguments. Unsupported dynamic and Boolean entry values remain on the portable dispatcher.",
            None,
        ));
    }
    if number_guarded_entry
        && function.parameters.iter().any(|parameter| {
            facts.get(&parameter.id).map(|fact| fact.value_type) != Some(NativeType::F64)
        })
    {
        reasons.push(fallback(
            "native.number_entry_guard_fallback",
            "The Runtime Number entry guard validates every argument with Value::as_number; functions with any non-F64 parameter must keep the original OGMB dispatcher.",
            None,
        ));
    }
    if !matches!(
        native_return_type(document, &facts),
        Some(NativeType::F64 | NativeType::GcRef)
    ) {
        reasons.push(fallback(
            "native.return_signature_fallback",
            "The native entry ABI returns Number/F64 or ObjectRef/GC-reference values only.",
            None,
        ));
    }
    if function
        .blocks
        .iter()
        .any(|block| block.exception_parameter.is_some())
    {
        reasons.push(fallback(
            "native.local_exception_handler_fallback",
            "Local exception handlers require Runtime completion routing and remain on the portable interpreter.",
            None,
        ));
    }
    for instruction in function.blocks.iter().flat_map(|block| &block.instructions) {
        if matches!(instruction.op.as_str(), "js.subtract" | "js.multiply")
            && !numeric_arithmetic_has_proven_f64_operands(instruction, &facts)
        {
            reasons.push(fallback(
                "native.numeric_arithmetic_guard_fallback",
                "Specialized subtraction/multiplication requires both operands and the result to be proven Number/F64. Dynamic or boxed values, including failed caller guards, must use the portable Runtime semantics.",
                Some((instruction, instruction.op.as_str())),
            ));
        }
        let unsupported = match instruction.op.as_str() {
            "js.get_property" if !is_supported_named_property_read(function, instruction) => {
                Some((
                    "native.object_shape_guard_fallback",
                    "Only static named-property reads from a proven ObjectRef/ArrayRef/FunctionRef receiver can use the Runtime helper; dynamic keys, primitive receivers and unsupported declarations remain portable.",
                ))
            }
            "js.get_property" => None,
            "js.get_element" => Some((
                "native.element_shape_guard_fallback",
                "Computed element reads require a verified element-kind/bounds/prototype guard and a generic Runtime miss path; retain the operation on portable OGMB.",
            )),
            "js.set_property" if !is_supported_named_property_write(function, instruction) => {
                Some((
                    "native.property_write_guard_fallback",
                    "Only static named writes to a proven ObjectRef/ArrayRef/FunctionRef receiver with a boxed assigned value can use the shared Runtime helper; dynamic keys, unproven receivers and unsupported object semantics remain portable.",
                ))
            }
            "js.set_property" => None,
            "js.set_element" => Some((
                "native.dynamic_property_write_fallback",
                "Computed element writes require a verified element-kind/bounds/prototype guard, mutation tracking and a generic Runtime miss path; retain the operation on portable OGMB.",
            )),
            "js.add" if !numeric_arithmetic_has_proven_f64_operands(instruction, &facts) => Some((
                "native.dynamic_add_fallback",
                "Generic JavaScript addition may concatenate strings or invoke ToPrimitive; only proven Number/F64 operands can use the native numeric path. Dynamic or boxed values must retain the portable Runtime semantics.",
            )),
            "js.call" if !is_supported_reentrant_call_profile(document, instruction) => Some((
                "native.call_boundary_fallback",
                "Only a single synchronous, explicit-receiver call with callback-scoped opaque handles can use this Runtime ABI profile; all other calls retain portable semantics.",
            )),
            "js.construct" if !is_supported_reentrant_construct_profile(document, instruction) => {
                Some((
                    "native.construct_boundary_fallback",
                    "Only standard synchronous construction with an identical constructor/newTarget, explicit rooted arguments and propagated completion is admitted; all other construct forms retain portable semantics.",
                ))
            }
            "js.construct" => None,
            "js.call" => None,
            "host.call" if !is_supported_static_host_call_profile(document, instruction) => Some((
                "native.host_call_fallback",
                "Only a single synchronous static capability call with boxed arguments/result, MAY_REENTER and propagated completion uses the versioned Host registry ABI; dynamic, suspending, captured or incomplete effect contracts remain portable.",
            )),
            "host.call" => None,
            "closure.create" => Some((
                "native.closure_create_fallback",
                "Closure allocation requires the Runtime function table, captured environment materialization and GC root lifecycle.",
            )),
            "env.load" | "env.store"
                if instruction_binding(instruction)
                    .is_none_or(|binding| !stack_binding_ids.contains(binding)) =>
            {
                Some((
                    "native.lexical_environment_fallback",
                    "Only uncaptured mutable Parameter/Let Number bindings with F64-only stores and dominating initialization can use native stack slots; all other lexical accesses preserve Runtime TDZ/cell/capture semantics.",
                ))
            }
            "env.load" | "env.store" => None,
            "js.throw" => Some((
                "native.throw_completion_fallback",
                "Throw requires an explicit native completion convention and handler/activation propagation; retain the operation on portable OGMB.",
            )),
            "js.promise_resolve" | "js.promise_reject" | "js.promise_then" => Some((
                "native.promise_fallback",
                "Promise operations require Runtime-owned Promise state and the host-driven PromiseJobs queue.",
            )),
            "async.await" => Some((
                "native.suspension_fallback",
                "Suspension requires a resumable continuation and cannot be represented by this synchronous native entry profile.",
            )),
            "js.to_boolean"
                if instruction.operands.iter().any(|value| {
                    !matches!(
                        facts.get(value).map(|fact| fact.value_type),
                        Some(NativeType::F64 | NativeType::I1)
                    )
                }) =>
            {
                Some((
                    "native.dynamic_truthiness_fallback",
                    "ToBoolean is specialized only for proven Number/F64 or Boolean/I1 inputs; dynamic values retain the portable Runtime path.",
                ))
            }
            "js.to_number"
                if instruction.operands.iter().any(|value| {
                    !matches!(
                        facts.get(value).map(|fact| fact.value_type),
                        Some(NativeType::F64 | NativeType::I1)
                    )
                }) =>
            {
                Some((
                    "native.dynamic_numeric_conversion_fallback",
                    "ToNumber is specialized only for proven Number/F64 identity inputs; other values require Runtime coercion semantics.",
                ))
            }
            "js.to_string" | "js.typeof" => Some((
                "native.dynamic_conversion_fallback",
                "This conversion has no proven native lowering for its current semantic representation.",
            )),
            "js.less_than" | "js.greater_than"
                if instruction.operands.iter().any(|value| {
                    facts.get(value).map(|fact| fact.value_type) != Some(NativeType::F64)
                }) =>
            {
                Some((
                    "native.dynamic_relational_fallback",
                    "Relational comparison is specialized only for proven Number/F64 operands; dynamic coercion remains on the portable Runtime path.",
                ))
            }
            "js.strict_equal" if result_fact(instruction, &facts, &binding_types).is_none() => {
                Some((
                    "native.dynamic_equality_fallback",
                    "Strict equality requires two matching proven scalar representations in this native profile.",
                ))
            }
            "js.constant" | "js.copy"
                if instruction
                    .result
                    .as_ref()
                    .is_some_and(|result| !facts.contains_key(&result.id)) =>
            {
                Some((
                    "native.unsupported_scalar_representation",
                    "This constant or copy uses a representation outside the initial native scalar profile.",
                ))
            }
            "js.add" | "js.subtract" | "js.multiply" => None, // Guarded arithmetic diagnostics are authoritative.
            "js.object_create" if result_fact(instruction, &facts, &binding_types).is_some() => {
                None
            }
            "js.constant" | "js.copy" | "js.strict_equal" | "js.less_than" | "js.greater_than"
            | "js.to_number" | "js.to_boolean" => None,
            _ => Some((
                "native.operation_requires_portable_runtime",
                "The operation has no verified native lowering or Runtime helper adapter in this candidate profile.",
            )),
        };
        if let Some((code, message)) = unsupported {
            reasons.push(fallback(
                code,
                message,
                Some((instruction, instruction.op.as_str())),
            ));
        }
    }
    if !reasons.is_empty() {
        return Ok(LoweringDecision::PortableFallback { reasons });
    }

    let stack_bindings = function
        .environment
        .bindings
        .iter()
        .filter(|binding| stack_binding_ids.contains(&binding.id))
        .map(|binding| NativeStackBinding {
            id: binding.id.clone(),
            kind: binding.kind,
            mutable: binding.mutable,
            semantic_type: binding.semantic_type,
            representation: binding.representation,
            value_type: NativeType::F64,
        })
        .collect::<Vec<_>>();
    let parameters = function
        .parameters
        .iter()
        .map(|parameter| {
            let value_type = facts
                .get(&parameter.id)
                .map(|fact| fact.value_type)
                .ok_or_else(|| {
                    anyhow!(
                        "native parameter {} has no supported representation",
                        parameter.id
                    )
                })?;
            Ok(NativeParameter {
                id: parameter.id.clone(),
                binding: stack_binding_ids
                    .contains(&parameter.binding)
                    .then(|| parameter.binding.clone()),
                value_type,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let return_type = native_return_type(document, &facts)
        .ok_or_else(|| anyhow!("native function return type has no supported representation"))?;
    let mut blocks = Vec::with_capacity(function.blocks.len());
    let mut source_map = Vec::new();
    let mut optimizations = Vec::new();
    let mut inline_operation_count = 0usize;
    let mut elided_effect_operation_count = 0usize;
    let ordered_blocks = reverse_postorder(function)?;
    for block in ordered_blocks {
        let mut native_parameters = Vec::new();
        if block.id == function.entry_block
            && block
                .parameters
                .iter()
                .any(|parameter| matches!(parameter, BlockParameter::Value(_)))
        {
            reasons.push(fallback(
                "native.entry_block_value_parameters",
                "The canonical entry block cannot add value parameters beyond the function ABI.",
                None,
            ));
        }
        let effect_parameters = block
            .parameters
            .iter()
            .filter_map(|parameter| match parameter {
                BlockParameter::Effect(effect) => Some(effect.id.clone()),
                BlockParameter::Value(_) => None,
            })
            .collect::<Vec<_>>();
        for parameter in &block.parameters {
            if let BlockParameter::Value(value) = parameter {
                match facts.get(&value.id) {
                    Some(fact) => native_parameters.push(NativeParameter {
                        id: value.id.clone(),
                        binding: None,
                        value_type: fact.value_type,
                    }),
                    None => reasons.push(fallback(
                        "native.block_parameter_representation",
                        format!(
                            "Block parameter {} has no proven scalar representation.",
                            value.id
                        ),
                        None,
                    )),
                }
            }
        }

        let mut instructions = Vec::with_capacity(block.instructions.len());
        for instruction in &block.instructions {
            source_map.push(SourceMapEntry {
                id: instruction.id.clone(),
                source: instruction.source.clone(),
            });
            let Some(result) = instruction.result.as_ref() else {
                reasons.push(fallback(
                    "native.instruction_without_value_result",
                    "Effect-only and terminating operations require the Runtime helper/completion path.",
                    Some((instruction, instruction.op.as_str())),
                ));
                continue;
            };
            if instruction.effects.may_suspend {
                reasons.push(fallback(
                    "native.suspension_fallback",
                    "Suspending operations cannot be lowered into this synchronous native profile.",
                    Some((instruction, instruction.op.as_str())),
                ));
                continue;
            }

            if matches!(
                instruction.op.as_str(),
                "js.add" | "js.subtract" | "js.multiply"
            ) && !numeric_arithmetic_has_proven_f64_operands(instruction, &facts)
            {
                let (code, message) = if instruction.op == "js.add" {
                    (
                        "native.dynamic_add_fallback",
                        "Generic JavaScript addition may concatenate strings or invoke ToPrimitive; dynamic or boxed values must retain the portable Runtime semantics.",
                    )
                } else {
                    (
                        "native.numeric_arithmetic_guard_fallback",
                        "Specialized subtraction/multiplication requires both operands and the result to be proven Number/F64. Dynamic or boxed values, including failed caller guards, must use the portable Runtime semantics.",
                    )
                };
                reasons.push(fallback(
                    code,
                    message,
                    Some((instruction, instruction.op.as_str())),
                ));
                continue;
            }

            let operand_facts = instruction
                .operands
                .iter()
                .map(|operand| facts.get(operand).copied())
                .collect::<Option<Vec<_>>>();
            let Some(operand_facts) = operand_facts else {
                reasons.push(fallback(
                    "native.operand_representation",
                    "At least one operand has no proven Number/F64 or Boolean/I1 representation.",
                    Some((instruction, instruction.op.as_str())),
                ));
                continue;
            };
            let result_fact = facts.get(&result.id).copied();
            let Some(result_fact) = result_fact else {
                reasons.push(fallback(
                    "native.result_representation",
                    "The operation result has no proven native representation.",
                    Some((instruction, instruction.op.as_str())),
                ));
                continue;
            };

            let mut operation = None;
            let mut proof = None;
            match instruction.op.as_str() {
                "env.load"
                    if instruction_binding(instruction)
                        .is_some_and(|binding| stack_binding_ids.contains(binding))
                        && instruction.operands.is_empty()
                        && result_fact.value_type == NativeType::F64 =>
                {
                    let binding =
                        instruction_binding(instruction).expect("verified binding load identity");
                    operation = Some(NativeOperation::BindingLoad {
                        binding: binding.to_owned(),
                    });
                    proof = Some(format!(
                        "binding {binding} is an uncaptured mutable Parameter/Let Number slot whose initialization dominates every access"
                    ));
                }
                "env.store"
                    if instruction_binding(instruction)
                        .is_some_and(|binding| stack_binding_ids.contains(binding))
                        && instruction.operands.len() == 1
                        && operand_facts[0].value_type == NativeType::F64
                        && result_fact.value_type == NativeType::F64 =>
                {
                    let binding =
                        instruction_binding(instruction).expect("verified binding store identity");
                    operation = Some(NativeOperation::BindingStore {
                        binding: binding.to_owned(),
                        value: instruction.operands[0].clone(),
                    });
                    proof = Some(format!(
                        "binding {binding} is an uncaptured mutable Parameter/Let Number slot; every write is proven F64"
                    ));
                }
                "js.constant" if instruction.operands.is_empty() => {
                    operation = constant_from_instruction(instruction)
                        .and_then(|fact| fact.constant)
                        .map(|constant| NativeOperation::Constant { constant });
                }
                "js.strict_equal"
                    if operand_facts.len() == 2 && result_fact.value_type == NativeType::I1 =>
                {
                    let constant = if operand_facts[0].value_type != operand_facts[1].value_type {
                        Some(NativeConstant::I1 { value: false })
                    } else {
                        match (operand_facts[0].constant, operand_facts[1].constant) {
                            (
                                Some(NativeConstant::F64 { bits: left }),
                                Some(NativeConstant::F64 { bits: right }),
                            ) => Some(NativeConstant::I1 {
                                value: f64::from_bits(left) == f64::from_bits(right),
                            }),
                            (
                                Some(NativeConstant::I1 { value: left }),
                                Some(NativeConstant::I1 { value: right }),
                            ) => Some(NativeConstant::I1 {
                                value: left == right,
                            }),
                            _ => None,
                        }
                    };
                    operation = Some(match constant {
                        Some(constant) => NativeOperation::Constant { constant },
                        None => {
                            let comparison = match operand_facts[0].value_type {
                                NativeType::F64 => NativeComparison::NumberEqual,
                                NativeType::I1 => NativeComparison::BooleanEqual,
                                NativeType::GcRef => {
                                    bail!(
                                        "GC-reference strict equality requires Runtime identity semantics"
                                    )
                                }
                            };
                            NativeOperation::Compare {
                                comparison,
                                left: instruction.operands[0].clone(),
                                right: instruction.operands[1].clone(),
                            }
                        }
                    });
                    if instruction.effects.is_effectful() || instruction.exception.is_some() {
                        reasons.push(fallback(
                            "native.strict_equal_effect",
                            "Strict equality is required to be effect-free by Core IR v1.",
                            Some((instruction, instruction.op.as_str())),
                        ));
                    }
                }
                "js.add" | "js.subtract" | "js.multiply"
                    if operand_facts.len() == 2
                        && operand_facts[0].value_type == NativeType::F64
                        && operand_facts[1].value_type == NativeType::F64
                        && result_fact.value_type == NativeType::F64 =>
                {
                    let arithmetic = match instruction.op.as_str() {
                        "js.add" => NativeArithmetic::Add,
                        "js.subtract" => NativeArithmetic::Subtract,
                        "js.multiply" => NativeArithmetic::Multiply,
                        _ => unreachable!("guarded arithmetic arm has a fixed operation set"),
                    };
                    operation = Some(NativeOperation::Arithmetic {
                        arithmetic,
                        left: instruction.operands[0].clone(),
                        right: instruction.operands[1].clone(),
                    });
                    if instruction.effects.is_effectful() || instruction.exception.is_some() {
                        proof = Some(format!(
                            "both operands are proven Number/F64; {} cannot invoke coercion or user code, allocate, or throw",
                            instruction.op
                        ));
                    }
                }
                "js.less_than" | "js.greater_than"
                    if operand_facts.len() == 2
                        && operand_facts[0].value_type == NativeType::F64
                        && operand_facts[1].value_type == NativeType::F64
                        && result_fact.value_type == NativeType::I1 =>
                {
                    let comparison = if instruction.op == "js.less_than" {
                        NativeComparison::NumberLessThan
                    } else {
                        NativeComparison::NumberGreaterThan
                    };
                    let constant = match (
                        operand_facts[0].constant.and_then(NativeConstant::as_f64),
                        operand_facts[1].constant.and_then(NativeConstant::as_f64),
                    ) {
                        (Some(left), Some(right)) => Some(NativeConstant::I1 {
                            value: if comparison == NativeComparison::NumberLessThan {
                                left < right
                            } else {
                                left > right
                            },
                        }),
                        _ => None,
                    };
                    operation = Some(match constant {
                        Some(constant) => NativeOperation::Constant { constant },
                        None => NativeOperation::Compare {
                            comparison,
                            left: instruction.operands[0].clone(),
                            right: instruction.operands[1].clone(),
                        },
                    });
                    if instruction.effects.is_effectful() || instruction.exception.is_some() {
                        proof = Some("both operands are proven Number/F64, so relational comparison does not invoke ToPrimitive or user code and cannot throw".to_owned());
                    }
                }
                "js.to_boolean"
                    if operand_facts.len() == 1
                        && matches!(
                            operand_facts[0].value_type,
                            NativeType::F64 | NativeType::I1
                        )
                        && result_fact.value_type == NativeType::I1 =>
                {
                    let input = operand_facts[0];
                    operation = Some(match input.constant {
                        Some(NativeConstant::I1 { value }) => NativeOperation::Constant {
                            constant: NativeConstant::I1 { value },
                        },
                        Some(NativeConstant::F64 { bits }) => {
                            let value = f64::from_bits(bits);
                            NativeOperation::Constant {
                                constant: NativeConstant::I1 {
                                    value: !value.is_nan() && value != 0.0,
                                },
                            }
                        }
                        None => NativeOperation::ToBoolean {
                            value: instruction.operands[0].clone(),
                            input_type: input.value_type,
                        },
                    });
                    if instruction.effects.is_effectful() || instruction.exception.is_some() {
                        proof = Some(
                            "ToBoolean on a proven Number/F64 or Boolean/I1 primitive is a pure scalar operation; it cannot allocate, call user/host code, re-enter or throw"
                                .to_owned(),
                        );
                    }
                }
                "js.to_number"
                    if operand_facts.len() == 1 && result_fact.value_type == NativeType::F64 =>
                {
                    let input = operand_facts[0];
                    operation = Some(match (input.value_type, input.constant) {
                        (NativeType::F64, _) => NativeOperation::Copy {
                            value: instruction.operands[0].clone(),
                        },
                        (NativeType::I1, Some(NativeConstant::I1 { value })) => {
                            NativeOperation::Constant {
                                constant: NativeConstant::f64(u8::from(value) as f64),
                            }
                        }
                        (NativeType::I1, None) => NativeOperation::ToNumberBoolean {
                            value: instruction.operands[0].clone(),
                        },
                        (NativeType::I1, Some(NativeConstant::F64 { .. })) => {
                            bail!("Boolean/I1 fact unexpectedly contains an F64 constant")
                        }
                        (NativeType::GcRef, _) => {
                            bail!("ToNumber cannot consume an opaque GC reference")
                        }
                    });
                    if instruction.effects.is_effectful() || instruction.exception.is_some() {
                        proof = Some(
                            "ToNumber of a proven Number/F64 is identity; ToNumber of a proven Boolean/I1 is exactly 0 or 1. Neither path can coerce an object, call user/host code, allocate or throw"
                                .to_owned(),
                        );
                    }
                }
                "js.get_property"
                    if operand_facts.len() == 1
                        && operand_facts[0].value_type == NativeType::GcRef
                        && result_fact.value_type == NativeType::GcRef =>
                {
                    let receiver_kind = named_property_read_receiver_kind(function, instruction)
                        .context("named property read passed the profile gate without a proven object-like receiver")?;
                    let key = instruction
                        .attributes
                        .get("key")
                        .and_then(JsonValue::as_str)
                        .context("verified js.get_property is missing its static UTF-8 key")?;
                    operation = Some(NativeOperation::GetProperty {
                        object: instruction.operands[0].clone(),
                        key: key.to_owned(),
                        receiver_kind,
                    });
                }
                "js.set_property"
                    if operand_facts.len() == 2
                        && operand_facts
                            .iter()
                            .all(|fact| fact.value_type == NativeType::GcRef)
                        && result_fact.value_type == NativeType::GcRef =>
                {
                    let receiver_kind = named_property_write_receiver_kind(function, instruction)
                        .context("named property write passed the profile gate without a proven object-like receiver")?;
                    let key = instruction
                        .attributes
                        .get("key")
                        .and_then(JsonValue::as_str)
                        .context("verified js.set_property is missing its static UTF-8 key")?;
                    operation = Some(NativeOperation::SetProperty {
                        object: instruction.operands[0].clone(),
                        value: instruction.operands[1].clone(),
                        key: key.to_owned(),
                        receiver_kind,
                    });
                }
                "js.object_create"
                    if operand_facts.is_empty() && result_fact.value_type == NativeType::GcRef =>
                {
                    operation = Some(NativeOperation::ObjectCreate);
                }
                "js.call"
                    if is_supported_reentrant_call_profile(document, instruction)
                        && operand_facts.len() >= 2
                        && operand_facts
                            .iter()
                            .all(|fact| fact.value_type == NativeType::GcRef)
                        && result_fact.value_type == NativeType::GcRef =>
                {
                    operation = Some(NativeOperation::JsCall {
                        callee: instruction.operands[0].clone(),
                        this_value: instruction.operands[1].clone(),
                        arguments: instruction.operands[2..].to_vec(),
                    });
                }
                "js.construct"
                    if is_supported_reentrant_construct_profile(document, instruction)
                        && operand_facts.len() >= 2
                        && operand_facts
                            .iter()
                            .all(|fact| fact.value_type == NativeType::GcRef)
                        && result_fact.value_type == NativeType::GcRef =>
                {
                    operation = Some(NativeOperation::JsConstruct {
                        constructor: instruction.operands[0].clone(),
                        arguments: instruction.operands[2..].to_vec(),
                    });
                }
                "host.call"
                    if is_supported_static_host_call_profile(document, instruction)
                        && operand_facts
                            .iter()
                            .all(|fact| fact.value_type == NativeType::GcRef)
                        && result_fact.value_type == NativeType::GcRef =>
                {
                    let capability = instruction.attributes["symbol"]
                        .as_str()
                        .expect("static host-call profile checked the capability symbol");
                    operation = Some(NativeOperation::HostCall {
                        capability: capability.to_owned(),
                        capability_identity: stable_host_capability_identity(capability),
                        arguments: instruction.operands.clone(),
                    });
                }
                "js.copy"
                    if operand_facts.len() == 1
                        && operand_facts[0].value_type == result_fact.value_type =>
                {
                    operation = Some(NativeOperation::Copy {
                        value: instruction.operands[0].clone(),
                    });
                }
                _ => {}
            }

            let Some(operation) = operation else {
                reasons.push(fallback(
                    "native.operation_requires_portable_runtime",
                    format!("Operation {} has no proven primitive lowering for its current operand representations; preserve its exact semantics through the portable interpreter.", instruction.op),
                    Some((instruction, instruction.op.as_str())),
                ));
                continue;
            };

            match &instruction.exception {
                Some(ExceptionFlow::Edge { .. }) => {
                    reasons.push(fallback(
                        "native.local_exception_edge",
                        "A local exception edge requires a Runtime completion/handler path and remains portable.",
                        Some((instruction, instruction.op.as_str())),
                    ));
                    continue;
                }
                Some(ExceptionFlow::Propagate)
                    if !matches!(
                        instruction.op.as_str(),
                        "js.add"
                            | "js.to_number"
                            | "js.to_boolean"
                            | "js.less_than"
                            | "js.greater_than"
                            | "js.subtract"
                            | "js.multiply"
                            | "js.object_create"
                            | "js.get_property"
                            | "js.set_property"
                            | "js.call"
                            | "js.construct"
                            | "host.call"
                            | "env.load"
                            | "env.store"
                    ) =>
                {
                    reasons.push(fallback(
                        "native.throwing_operation_requires_runtime",
                        "This operation may throw and has no verified native completion helper in this profile.",
                        Some((instruction, instruction.op.as_str())),
                    ));
                    continue;
                }
                _ => {}
            }

            let native_runtime_object_create = instruction.op == "js.object_create"
                && matches!(&operation, NativeOperation::ObjectCreate)
                && result_fact.value_type == NativeType::GcRef
                && operand_facts.is_empty();
            let native_runtime_property_read = instruction.op == "js.get_property"
                && matches!(&operation, NativeOperation::GetProperty { .. })
                && result_fact.value_type == NativeType::GcRef
                && operand_facts.len() == 1
                && operand_facts[0].value_type == NativeType::GcRef;
            let native_runtime_property_write = instruction.op == "js.set_property"
                && matches!(&operation, NativeOperation::SetProperty { .. })
                && result_fact.value_type == NativeType::GcRef
                && operand_facts.len() == 2
                && operand_facts
                    .iter()
                    .all(|fact| fact.value_type == NativeType::GcRef);
            let native_runtime_js_call = instruction.op == "js.call"
                && matches!(&operation, NativeOperation::JsCall { .. })
                && result_fact.value_type == NativeType::GcRef
                && operand_facts.len() >= 2
                && operand_facts
                    .iter()
                    .all(|fact| fact.value_type == NativeType::GcRef);
            let native_runtime_js_construct = instruction.op == "js.construct"
                && matches!(&operation, NativeOperation::JsConstruct { .. })
                && result_fact.value_type == NativeType::GcRef
                && operand_facts.len() >= 2
                && operand_facts
                    .iter()
                    .all(|fact| fact.value_type == NativeType::GcRef);
            let native_runtime_host_call = instruction.op == "host.call"
                && matches!(&operation, NativeOperation::HostCall { .. })
                && result_fact.value_type == NativeType::GcRef
                && operand_facts
                    .iter()
                    .all(|fact| fact.value_type == NativeType::GcRef);
            let native_gc_reference_copy = instruction.op == "js.copy"
                && instruction.effects.may_gc
                && !instruction.effects.may_allocate
                && !instruction.effects.may_throw
                && !instruction.effects.may_suspend
                && !instruction.effects.may_call_host
                && !instruction.effects.may_reenter
                && !instruction.effects.may_mutate_shape
                && result_fact.value_type == NativeType::GcRef
                && operand_facts.len() == 1
                && operand_facts[0].value_type == NativeType::GcRef;
            if native_gc_reference_copy && proof.is_none() {
                proof = Some(
                    "The reference copy is non-allocating and side-effect free; its declared may_gc obligation is materialized by the exact before/after native shadow-root safepoints"
                        .to_owned(),
                );
            }
            let elided_effects = if native_runtime_object_create
                || native_runtime_property_read
                || native_runtime_property_write
                || native_runtime_js_call
                || native_runtime_js_construct
                || native_runtime_host_call
            {
                // Runtime helpers preserve allocation, GC, callback and completion effects.
                Vec::new()
            } else if (matches!(instruction.op.as_str(), "env.load" | "env.store")
                && proof.is_some())
                || (matches!(
                    instruction.op.as_str(),
                    "js.add"
                        | "js.to_number"
                        | "js.to_boolean"
                        | "js.less_than"
                        | "js.greater_than"
                        | "js.subtract"
                        | "js.multiply"
                ) && proof.is_some())
                || native_gc_reference_copy
            {
                elided_effect_names(instruction.effects)
            } else {
                if instruction.effects.is_effectful() {
                    reasons.push(fallback(
                        "native.effect_requires_runtime_helper",
                        "An effectful operation without a semantics-preserving primitive proof requires the shared Runtime helper path.",
                        Some((instruction, instruction.op.as_str())),
                    ));
                    continue;
                }
                Vec::new()
            };

            let exception_flow_elided = matches!(
                instruction.exception.as_ref(),
                Some(ExceptionFlow::Propagate)
            ) && proof.is_some();

            if let Some(proof) = proof {
                optimizations.push(OptimizationRecord {
                    instruction_id: instruction.id.clone(),
                    operation: instruction.op.clone(),
                    proof,
                    source: instruction.source.clone(),
                });
            }
            if !elided_effects.is_empty() || exception_flow_elided {
                elided_effect_operation_count += 1;
            }
            instructions.push(NativeInstruction {
                id: instruction.id.clone(),
                result: result.id.clone(),
                result_type: result_fact.value_type,
                operands: instruction.operands.clone(),
                attributes: instruction.attributes.clone(),
                operation,
                source: instruction.source.clone(),
                core_ir_operation: instruction.op.clone(),
                effects: instruction.effects,
                effect_in: instruction.effect_in.clone(),
                effect_out: instruction.effect_out.clone(),
                exception: instruction.exception.clone(),
                elided_effects,
                exception_flow_elided,
            });
            inline_operation_count += 1;
        }

        let terminator_source = match &block.terminator {
            Terminator::Jump { source, .. }
            | Terminator::Branch { source, .. }
            | Terminator::Return { source, .. }
            | Terminator::Unreachable { source, .. } => source.clone(),
        };
        source_map.push(SourceMapEntry {
            id: format!("{}:terminator", block.id),
            source: terminator_source.clone(),
        });

        let terminator = match &block.terminator {
            Terminator::Jump {
                target,
                arguments,
                source,
            } => {
                let target_block = function
                    .blocks
                    .iter()
                    .find(|candidate| candidate.id == *target)
                    .ok_or_else(|| anyhow!("verified Core IR jump target {target} disappeared"))?;
                let effect_arguments = edge_effect_arguments(target_block, arguments);
                let arguments = match edge_values(target_block, arguments, &facts) {
                    Ok(arguments) => arguments,
                    Err(error) => {
                        reasons.push(fallback(
                            "native.edge_argument_representation",
                            error.to_string(),
                            None,
                        ));
                        Vec::new()
                    }
                };
                NativeTerminator::Jump {
                    target: target.clone(),
                    arguments,
                    effect_arguments,
                    source: source.clone(),
                }
            }
            Terminator::Branch {
                condition,
                then_edge,
                else_edge,
                source,
            } => {
                if facts.get(condition).map(|fact| fact.value_type) != Some(NativeType::I1) {
                    reasons.push(fallback(
                        "native.branch_condition_not_boolean",
                        "A native branch condition must be proven Boolean/I1.",
                        None,
                    ));
                }
                let then_block = function
                    .blocks
                    .iter()
                    .find(|candidate| candidate.id == then_edge.target)
                    .ok_or_else(|| anyhow!("verified Core IR then target disappeared"))?;
                let else_block = function
                    .blocks
                    .iter()
                    .find(|candidate| candidate.id == else_edge.target)
                    .ok_or_else(|| anyhow!("verified Core IR else target disappeared"))?;
                let then_effect_arguments = edge_effect_arguments(then_block, &then_edge.arguments);
                let else_effect_arguments = edge_effect_arguments(else_block, &else_edge.arguments);
                let then_arguments = match edge_values(then_block, &then_edge.arguments, &facts) {
                    Ok(arguments) => arguments,
                    Err(error) => {
                        reasons.push(fallback(
                            "native.then_edge_representation",
                            error.to_string(),
                            None,
                        ));
                        Vec::new()
                    }
                };
                let else_arguments = match edge_values(else_block, &else_edge.arguments, &facts) {
                    Ok(arguments) => arguments,
                    Err(error) => {
                        reasons.push(fallback(
                            "native.else_edge_representation",
                            error.to_string(),
                            None,
                        ));
                        Vec::new()
                    }
                };
                match facts
                    .get(condition)
                    .and_then(|fact| fact.constant)
                    .and_then(NativeConstant::as_bool)
                {
                    Some(true) => {
                        optimizations.push(OptimizationRecord {
                            instruction_id: format!("{}:terminator", block.id),
                            operation: "branch".to_owned(),
                            proof: "constant Boolean branch condition selects the true successor"
                                .to_owned(),
                            source: source.clone(),
                        });
                        NativeTerminator::Jump {
                            target: then_edge.target.clone(),
                            arguments: then_arguments,
                            effect_arguments: then_effect_arguments,
                            source: source.clone(),
                        }
                    }
                    Some(false) => {
                        optimizations.push(OptimizationRecord {
                            instruction_id: format!("{}:terminator", block.id),
                            operation: "branch".to_owned(),
                            proof: "constant Boolean branch condition selects the false successor"
                                .to_owned(),
                            source: source.clone(),
                        });
                        NativeTerminator::Jump {
                            target: else_edge.target.clone(),
                            arguments: else_arguments,
                            effect_arguments: else_effect_arguments,
                            source: source.clone(),
                        }
                    }
                    None => NativeTerminator::Branch {
                        condition: condition.clone(),
                        then_target: then_edge.target.clone(),
                        then_arguments,
                        then_effect_arguments,
                        else_target: else_edge.target.clone(),
                        else_arguments,
                        else_effect_arguments,
                        source: source.clone(),
                    },
                }
            }
            Terminator::Return {
                value: Some(value),
                source,
            } => {
                if facts.get(value).map(|fact| fact.value_type) != Some(return_type) {
                    reasons.push(fallback(
                        "native.return_representation",
                        "Return value does not match the specialized Number/F64 entry ABI.",
                        None,
                    ));
                }
                NativeTerminator::Return {
                    value: value.clone(),
                    source: source.clone(),
                }
            }
            Terminator::Return { value: None, .. } => {
                reasons.push(fallback(
                    "native.void_return",
                    "The current native profile requires an explicit Number/F64 return.",
                    None,
                ));
                NativeTerminator::Unreachable {
                    source: terminator_source,
                }
            }
            Terminator::Unreachable {
                reason: UnreachableReason::AfterThrow,
                source,
            } => {
                reasons.push(fallback(
                    "native.throw_terminator",
                    "A function with a throwing completion remains on the portable Runtime path.",
                    None,
                ));
                NativeTerminator::Unreachable {
                    source: source.clone(),
                }
            }
            Terminator::Unreachable {
                reason: UnreachableReason::ProvenUnreachable,
                source,
            } => NativeTerminator::Unreachable {
                source: source.clone(),
            },
        };
        blocks.push(NativeBlock {
            id: block.id.clone(),
            parameters: native_parameters,
            effect_parameters,
            instructions,
            terminator,
        });
    }

    if !reasons.is_empty() {
        return Ok(LoweringDecision::PortableFallback { reasons });
    }

    let symbol = format!(
        "ogma_ogm63_{}",
        function
            .id
            .chars()
            .map(|ch| if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            })
            .collect::<String>()
    );
    let native = NativeFunction {
        id: function.id.clone(),
        name: function.name.clone(),
        symbol,
        entry_block: function.entry_block.clone(),
        effect_entry: function.effect_entry.clone(),
        parameters,
        captures: function
            .captures
            .iter()
            .map(|capture| capture.binding.clone())
            .collect(),
        stack_bindings,
        return_type,
        gc_frame,
        blocks,
        source_map,
        optimizations,
        inline_operation_count,
        elided_effect_operation_count,
        entry_guard: number_guarded_entry.then_some(NativeEntryGuard::EveryArgumentIsNumber),
        entry_contract: if number_guarded_entry {
            "Runtime-guarded Number/F64 entry: Value::as_number checks every parameter before native dispatch; guard misses fall back to portable OGMB. Dynamic/Boxed Parameter slots are initialized from guarded F64 arguments; Dynamic/Boxed Let slots require a dominating F64 initializer, at least one read, and F64-only accesses."
                .to_owned()
        } else {
            "Specialized internal Number/F64 or opaque GC-reference ABI. GC-managed references require a native-root-aware caller that registers the attached frame plan; dynamic callers remain on portable OGMB/interpreter."
                .to_owned()
        },
    };
    verify_native_function(&native)?;
    Ok(LoweringDecision::Native {
        function: Box::new(native),
    })
}

fn native_operands(operation: &NativeOperation) -> Vec<&str> {
    match operation {
        NativeOperation::Constant { .. } => Vec::new(),
        NativeOperation::Compare { left, right, .. }
        | NativeOperation::Arithmetic { left, right, .. } => vec![left, right],
        NativeOperation::ToBoolean { value, .. }
        | NativeOperation::ToNumberBoolean { value }
        | NativeOperation::Copy { value }
        | NativeOperation::BindingStore { value, .. } => vec![value],
        NativeOperation::BindingLoad { .. } | NativeOperation::ObjectCreate => Vec::new(),
        NativeOperation::GetProperty { object, .. } => vec![object],
        NativeOperation::SetProperty { object, value, .. } => vec![object, value],
        NativeOperation::JsCall {
            callee,
            this_value,
            arguments,
        } => {
            let mut operands = Vec::with_capacity(arguments.len() + 2);
            operands.push(callee.as_str());
            operands.push(this_value.as_str());
            operands.extend(arguments.iter().map(String::as_str));
            operands
        }
        NativeOperation::JsConstruct {
            constructor,
            arguments,
        } => {
            let mut operands = Vec::with_capacity(arguments.len() + 2);
            operands.push(constructor.as_str());
            operands.push(constructor.as_str());
            operands.extend(arguments.iter().map(String::as_str));
            operands
        }
        NativeOperation::HostCall { arguments, .. } => {
            arguments.iter().map(String::as_str).collect()
        }
    }
}

fn native_effect_edges(terminator: &NativeTerminator) -> Vec<(&str, &[String])> {
    match terminator {
        NativeTerminator::Jump {
            target,
            effect_arguments,
            ..
        } => vec![(target, effect_arguments)],
        NativeTerminator::Branch {
            then_target,
            then_effect_arguments,
            else_target,
            else_effect_arguments,
            ..
        } => vec![
            (then_target, then_effect_arguments),
            (else_target, else_effect_arguments),
        ],
        NativeTerminator::Return { .. } | NativeTerminator::Unreachable { .. } => Vec::new(),
    }
}

fn verify_native_effect_edge(
    target: &NativeBlock,
    arguments: &[String],
    locations: &HashMap<String, (Option<String>, isize)>,
    dominators: &HashMap<String, HashSet<String>>,
    source_block: &str,
    use_index: isize,
) -> Result<()> {
    if target.effect_parameters.len() != arguments.len() {
        bail!(
            "native verifier: edge to {} carries {} effect tokens for {} effect parameters",
            target.id,
            arguments.len(),
            target.effect_parameters.len()
        );
    }
    for argument in arguments {
        if !value_dominates(argument, source_block, use_index, locations, dominators) {
            bail!(
                "native verifier: effect token {argument} does not dominate edge from {source_block} to {}",
                target.id
            );
        }
    }
    Ok(())
}

fn value_dominates(
    value: &str,
    use_block: &str,
    use_index: isize,
    locations: &HashMap<String, (Option<String>, isize)>,
    dominators: &HashMap<String, HashSet<String>>,
) -> bool {
    let Some((definition_block, definition_index)) = locations.get(value) else {
        return false;
    };
    let Some(definition_block) = definition_block else {
        return true;
    };
    if definition_block == use_block {
        return *definition_index < use_index;
    }
    dominators
        .get(use_block)
        .is_some_and(|set| set.contains(definition_block))
}

/// Verify native SSA definitions, dominance, operand types, CFG edges,
/// return values, source provenance and effect-elision proofs.
pub fn verify_native_function(function: &NativeFunction) -> Result<()> {
    if function.blocks.is_empty() {
        bail!("native verifier: function has no basic blocks");
    }
    if function
        .parameters
        .iter()
        .any(|parameter| !matches!(parameter.value_type, NativeType::F64 | NativeType::GcRef))
    {
        bail!(
            "native verifier: public entry parameters must use Number/F64 or opaque GC references"
        );
    }
    if !matches!(function.return_type, NativeType::F64 | NativeType::GcRef) {
        bail!("native verifier: entry return must use Number/F64 or an opaque GC reference");
    }
    let guarded_number_entry =
        function.entry_guard == Some(NativeEntryGuard::EveryArgumentIsNumber);
    if guarded_number_entry
        && function
            .parameters
            .iter()
            .any(|parameter| parameter.value_type != NativeType::F64)
    {
        bail!(
            "native verifier: an all-Number entry guard requires every native parameter to be F64"
        );
    }
    let mut stack_bindings_by_id = HashMap::<&str, &NativeStackBinding>::new();
    if function
        .stack_bindings
        .iter()
        .any(|binding| function.captures.contains(&binding.id))
    {
        bail!("native verifier: a captured lexical binding cannot use a scalar stack slot");
    }
    for binding in &function.stack_bindings {
        if stack_bindings_by_id.insert(&binding.id, binding).is_some() {
            bail!(
                "native verifier: duplicate lexical stack binding {}",
                binding.id
            );
        }
        let declared_number = binding.semantic_type == SemanticType::Number
            && binding.representation == Representation::F64;
        let guarded_dynamic = guarded_number_entry
            && binding.semantic_type == SemanticType::Dynamic
            && binding.representation == Representation::Boxed;
        if !binding.mutable
            || !matches!(binding.kind, BindingKind::Parameter | BindingKind::Let)
            || !(declared_number || guarded_dynamic)
            || binding.value_type != NativeType::F64
        {
            bail!(
                "native verifier: lexical stack binding {} is not a mutable Number/F64 Parameter or Let",
                binding.id
            );
        }
    }
    for parameter in &function.parameters {
        if let Some(binding_id) = &parameter.binding {
            let binding = stack_bindings_by_id.get(binding_id.as_str()).ok_or_else(|| anyhow!("native verifier: parameter {} references missing stack binding {binding_id}", parameter.id))?;
            if binding.kind != BindingKind::Parameter || parameter.value_type != NativeType::F64 {
                bail!(
                    "native verifier: parameter {} has invalid lexical binding",
                    parameter.id
                );
            }
            if function
                .parameters
                .iter()
                .filter(|candidate| candidate.binding.as_deref() == Some(binding_id.as_str()))
                .count()
                != 1
            {
                bail!(
                    "native verifier: parameter stack binding {binding_id} is not uniquely mapped"
                );
            }
        }
    }
    for binding in &function.stack_bindings {
        let count = function
            .parameters
            .iter()
            .filter(|parameter| parameter.binding.as_deref() == Some(binding.id.as_str()))
            .count();
        if (binding.kind == BindingKind::Parameter && count != 1)
            || (binding.kind == BindingKind::Let && count != 0)
        {
            bail!(
                "native verifier: stack binding {} has inconsistent ABI mapping",
                binding.id
            );
        }
    }
    function.gc_frame.validate()?;
    if function.gc_frame.root_slot_count > 4096 {
        bail!("native verifier: GC frame exceeds the supported shadow-root slot bound");
    }
    let exception_flow_elided = function
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .filter(|instruction| instruction.exception_flow_elided)
        .map(|instruction| instruction.id.as_str())
        .collect::<HashSet<_>>();
    if function.gc_frame.safepoints.iter().any(|map| {
        map.exception_target.is_some()
            || (map.requires_exception_handoff
                && !map
                    .instruction_id
                    .as_deref()
                    .is_some_and(|id| exception_flow_elided.contains(id)))
            || map.requires_continuation_transfer
    }) {
        bail!(
            "native verifier: exceptional control flow, completion handoff or suspension roots require a dedicated Runtime continuation adapter"
        );
    }
    if function.gc_frame.source_function_id != function.id {
        bail!("native verifier: GC frame plan belongs to a different Core IR function");
    }

    let mut block_by_id = HashMap::<String, &NativeBlock>::new();
    for block in &function.blocks {
        if block_by_id.insert(block.id.clone(), block).is_some() {
            bail!("native verifier: duplicate basic block {}", block.id);
        }
    }
    if !block_by_id.contains_key(&function.entry_block) {
        bail!(
            "native verifier: entry block {} does not exist",
            function.entry_block
        );
    }
    if !block_by_id[&function.entry_block].parameters.is_empty() {
        bail!("native verifier: entry block parameters cannot extend the native function ABI");
    }

    let mut effect_tokens = HashSet::<String>::new();
    let mut effect_locations = HashMap::<String, (Option<String>, isize)>::new();
    for block in &function.blocks {
        for token in &block.effect_parameters {
            if !effect_tokens.insert(token.clone()) {
                bail!("native verifier: duplicate effect-token definition {token}");
            }
            effect_locations.insert(token.clone(), (Some(block.id.clone()), -1));
        }
        for (index, instruction) in block.instructions.iter().enumerate() {
            if let Some(token) = &instruction.effect_out {
                if !effect_tokens.insert(token.clone()) {
                    bail!("native verifier: duplicate effect-token definition {token}");
                }
                effect_locations.insert(token.clone(), (Some(block.id.clone()), index as isize));
            }
        }
    }
    if let Some(effect_entry) = &function.effect_entry
        && !block_by_id[&function.entry_block]
            .effect_parameters
            .iter()
            .any(|token| token == effect_entry)
    {
        bail!("native verifier: function effect entry is not an entry-block effect parameter");
    }

    let mut definitions = HashMap::<String, NativeType>::new();
    let mut locations = HashMap::<String, (Option<String>, isize)>::new();
    for parameter in &function.parameters {
        if definitions
            .insert(parameter.id.clone(), parameter.value_type)
            .is_some()
        {
            bail!(
                "native verifier: duplicate function parameter {}",
                parameter.id
            );
        }
        locations.insert(parameter.id.clone(), (None, -1));
    }
    for block in &function.blocks {
        for parameter in &block.parameters {
            if definitions
                .insert(parameter.id.clone(), parameter.value_type)
                .is_some()
            {
                bail!(
                    "native verifier: duplicate block parameter {}",
                    parameter.id
                );
            }
            locations.insert(parameter.id.clone(), (Some(block.id.clone()), -1));
        }
        for (index, instruction) in block.instructions.iter().enumerate() {
            if definitions
                .insert(instruction.result.clone(), instruction.result_type)
                .is_some()
            {
                bail!(
                    "native verifier: duplicate SSA definition {}",
                    instruction.result
                );
            }
            locations.insert(
                instruction.result.clone(),
                (Some(block.id.clone()), index as isize),
            );
        }
    }

    let known_constants = analyse_native_constant_values(function, &definitions);

    let mut predecessors = function
        .blocks
        .iter()
        .map(|block| (block.id.clone(), Vec::<String>::new()))
        .collect::<HashMap<_, _>>();
    for block in &function.blocks {
        let (targets, _) = native_edges(&block.terminator);
        for target in targets {
            let entry = predecessors
                .get_mut(target)
                .ok_or_else(|| anyhow!("native verifier: unknown successor block {target}"))?;
            entry.push(block.id.clone());
        }
    }

    let all_blocks = block_by_id.keys().cloned().collect::<HashSet<_>>();
    let mut dominators = HashMap::<String, HashSet<String>>::new();
    for block in &function.blocks {
        dominators.insert(
            block.id.clone(),
            if block.id == function.entry_block {
                HashSet::from([block.id.clone()])
            } else {
                all_blocks.clone()
            },
        );
    }
    loop {
        let mut changed = false;
        for block in &function.blocks {
            if block.id == function.entry_block {
                continue;
            }
            let incoming = predecessors
                .get(&block.id)
                .context("predecessor set missing")?;
            let mut next = if let Some(first) = incoming.first() {
                dominators
                    .get(first)
                    .cloned()
                    .context("predecessor dominator set missing")?
            } else {
                HashSet::new()
            };
            for predecessor in incoming.iter().skip(1) {
                let pred_dominators = dominators
                    .get(predecessor)
                    .context("predecessor dominator set missing")?;
                next.retain(|candidate| pred_dominators.contains(candidate));
            }
            next.insert(block.id.clone());
            let current = dominators
                .get_mut(&block.id)
                .context("block dominator set missing")?;
            if *current != next {
                *current = next;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut binding_accesses = HashMap::<String, Vec<(String, usize, bool)>>::new();
    for block in &function.blocks {
        for (index, instruction) in block.instructions.iter().enumerate() {
            let (binding_id, is_store) = match &instruction.operation {
                NativeOperation::BindingLoad { binding } => (Some(binding.as_str()), false),
                NativeOperation::BindingStore { binding, .. } => (Some(binding.as_str()), true),
                _ => (None, false),
            };
            let Some(binding_id) = binding_id else {
                continue;
            };
            if !stack_bindings_by_id.contains_key(binding_id)
                || instruction
                    .attributes
                    .get("binding")
                    .and_then(JsonValue::as_str)
                    != Some(binding_id)
                || instruction.result_type != NativeType::F64
                || instruction.effects.may_allocate
                || instruction.effects.may_gc
                || instruction.effects.may_suspend
                || instruction.effects.may_call_host
                || instruction.effects.may_reenter
                || instruction.effects.may_mutate_shape
                || !matches!(instruction.exception, None | Some(ExceptionFlow::Propagate))
            {
                bail!(
                    "native verifier: lexical stack access {} violates its F64/effect contract",
                    instruction.id
                );
            }
            binding_accesses
                .entry(binding_id.to_owned())
                .or_default()
                .push((block.id.clone(), index, is_store));
        }
    }
    if binding_accesses.len() != stack_bindings_by_id.len() {
        bail!("native verifier: lexical stack descriptors and accesses differ");
    }
    for (binding_id, binding) in &stack_bindings_by_id {
        let accesses = binding_accesses.get(*binding_id).ok_or_else(|| {
            anyhow!("native verifier: stack binding {binding_id} has no accesses")
        })?;
        if binding.kind == BindingKind::Parameter {
            for (block_id, _, _) in accesses {
                if !dominators
                    .get(block_id)
                    .is_some_and(|items| items.contains(&function.entry_block))
                {
                    bail!(
                        "native verifier: parameter stack binding {binding_id} is accessed outside its initialized entry region"
                    );
                }
            }
        } else {
            let stores = accesses
                .iter()
                .filter(|(_, _, is_store)| *is_store)
                .collect::<Vec<_>>();
            if stores.is_empty() {
                bail!("native verifier: Let binding {binding_id} has no initialization store");
            }
            let initialized = stores.iter().any(|(store_block, store_index, _)| {
                accesses.iter().all(|(access_block, access_index, _)| {
                    if store_block == access_block {
                        store_index <= access_index
                    } else {
                        dominators
                            .get(access_block)
                            .is_some_and(|items| items.contains(store_block))
                    }
                })
            });
            if !initialized {
                bail!(
                    "native verifier: no initialization store for Let binding {binding_id} dominates every access"
                );
            }
            if binding.semantic_type == SemanticType::Dynamic
                && binding.representation == Representation::Boxed
                && !accesses.iter().any(|(_, _, is_store)| !is_store)
            {
                bail!(
                    "native verifier: Dynamic/Boxed Let binding {binding_id} requires at least one F64-proven read before it can use a guarded stack slot"
                );
            }
        }
    }

    let mut expected_source_ids = HashSet::<String>::new();
    for block in &function.blocks {
        let mut current_effect = match (
            function.effect_entry.as_deref(),
            block.effect_parameters.as_slice(),
        ) {
            (Some(_), [token]) => Some(token.as_str()),
            (Some(_), _) => {
                bail!(
                    "native verifier: effectful block {} must have exactly one effect parameter",
                    block.id
                );
            }
            (None, []) => None,
            (None, _) => {
                bail!(
                    "native verifier: pure function block {} cannot declare effect parameters",
                    block.id
                );
            }
        };
        if block.id == function.entry_block && current_effect != function.effect_entry.as_deref() {
            bail!(
                "native verifier: entry block effect parameter does not match the function effect entry"
            );
        }

        for (index, instruction) in block.instructions.iter().enumerate() {
            if !expected_source_ids.insert(instruction.id.clone()) {
                bail!(
                    "native verifier: duplicate source instruction identity {}",
                    instruction.id
                );
            }
            if !function
                .source_map
                .iter()
                .any(|item| item.id == instruction.id && item.source == instruction.source)
            {
                bail!(
                    "native verifier: source provenance missing or changed for instruction {}",
                    instruction.id
                );
            }
            let operation_operands = native_operands(&instruction.operation);
            let recorded_operands = instruction
                .operands
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            if !matches!(&instruction.operation, NativeOperation::Constant { .. })
                && operation_operands != recorded_operands
            {
                bail!(
                    "native verifier: operation and recorded operand lists differ for {}",
                    instruction.id
                );
            }
            for operand in recorded_operands {
                if !definitions.contains_key(operand) {
                    bail!(
                        "native verifier: instruction {} references undefined value {operand}",
                        instruction.id
                    );
                }
                if !value_dominates(operand, &block.id, index as isize, &locations, &dominators) {
                    bail!(
                        "native verifier: operand {operand} does not dominate instruction {}",
                        instruction.id
                    );
                }
            }
            match &instruction.operation {
                NativeOperation::Compare {
                    comparison,
                    left,
                    right,
                } => {
                    let expected_operation = match comparison {
                        NativeComparison::NumberEqual | NativeComparison::BooleanEqual => {
                            "js.strict_equal"
                        }
                        NativeComparison::NumberLessThan => "js.less_than",
                        NativeComparison::NumberGreaterThan => "js.greater_than",
                    };
                    let expected = match comparison {
                        NativeComparison::NumberEqual
                        | NativeComparison::NumberLessThan
                        | NativeComparison::NumberGreaterThan => NativeType::F64,
                        NativeComparison::BooleanEqual => NativeType::I1,
                    };
                    if instruction.core_ir_operation != expected_operation
                        || definitions.get(left) != Some(&expected)
                        || definitions.get(right) != Some(&expected)
                        || instruction.result_type != NativeType::I1
                    {
                        bail!(
                            "native verifier: comparison {} has an invalid Core IR operation or representation",
                            instruction.id
                        );
                    }
                }
                NativeOperation::Arithmetic {
                    arithmetic,
                    left,
                    right,
                } => {
                    let expected_operation = match arithmetic {
                        NativeArithmetic::Add => "js.add",
                        NativeArithmetic::Subtract => "js.subtract",
                        NativeArithmetic::Multiply => "js.multiply",
                    };
                    if instruction.core_ir_operation != expected_operation
                        || definitions.get(left) != Some(&NativeType::F64)
                        || definitions.get(right) != Some(&NativeType::F64)
                        || instruction.result_type != NativeType::F64
                    {
                        bail!(
                            "native verifier: arithmetic {} has an invalid operation or representation",
                            instruction.id
                        );
                    }
                }
                NativeOperation::ToBoolean { value, input_type } => {
                    if instruction.core_ir_operation != "js.to_boolean"
                        || definitions.get(value) != Some(input_type)
                        || !matches!(input_type, NativeType::F64 | NativeType::I1)
                        || instruction.result_type != NativeType::I1
                    {
                        bail!(
                            "native verifier: ToBoolean {} has an invalid operation or representation",
                            instruction.id
                        );
                    }
                }
                NativeOperation::ToNumberBoolean { value } => {
                    if instruction.core_ir_operation != "js.to_number"
                        || definitions.get(value) != Some(&NativeType::I1)
                        || instruction.result_type != NativeType::F64
                    {
                        bail!(
                            "native verifier: ToNumber(Boolean) {} has an invalid operation or representation",
                            instruction.id
                        );
                    }
                }
                NativeOperation::BindingLoad { binding } => {
                    if instruction.core_ir_operation != "env.load"
                        || !instruction.operands.is_empty()
                        || instruction.result_type != NativeType::F64
                        || !stack_bindings_by_id.contains_key(binding.as_str())
                        || instruction
                            .attributes
                            .get("binding")
                            .and_then(JsonValue::as_str)
                            != Some(binding.as_str())
                    {
                        bail!(
                            "native verifier: lexical stack load {} has invalid identity or representation",
                            instruction.id
                        );
                    }
                }
                NativeOperation::BindingStore { binding, value } => {
                    if instruction.core_ir_operation != "env.store"
                        || instruction.operands != [value.clone()]
                        || instruction.result_type != NativeType::F64
                        || definitions.get(value) != Some(&NativeType::F64)
                        || !stack_bindings_by_id.contains_key(binding.as_str())
                        || instruction
                            .attributes
                            .get("binding")
                            .and_then(JsonValue::as_str)
                            != Some(binding.as_str())
                    {
                        bail!(
                            "native verifier: lexical stack store {} has invalid identity or representation",
                            instruction.id
                        );
                    }
                }
                NativeOperation::Copy { value } => {
                    let valid_source_operation = match instruction.core_ir_operation.as_str() {
                        "js.copy" => true,
                        "js.to_number" => {
                            instruction.result_type == NativeType::F64
                                && definitions.get(value) == Some(&NativeType::F64)
                        }
                        _ => false,
                    };
                    if !valid_source_operation
                        || definitions.get(value) != Some(&instruction.result_type)
                    {
                        bail!(
                            "native verifier: copy {} has an invalid Core IR operation or changes representation",
                            instruction.id
                        );
                    }
                }
                NativeOperation::Constant { constant } => {
                    let expected = match constant {
                        NativeConstant::F64 { .. } => NativeType::F64,
                        NativeConstant::I1 { .. } => NativeType::I1,
                    };
                    let expected_constant = if instruction.core_ir_operation == "js.constant" {
                        if instruction.operands.is_empty() {
                            native_constant_from_attributes(&instruction.attributes)
                        } else {
                            None
                        }
                    } else {
                        folded_constant_for_operation(
                            &instruction.core_ir_operation,
                            &instruction.operands,
                            &definitions,
                            &known_constants,
                        )
                    };
                    if instruction.result_type != expected || expected_constant != Some(*constant) {
                        bail!(
                            "native verifier: constant {} has an invalid Core IR operation or representation",
                            instruction.id
                        );
                    }
                }
                NativeOperation::ObjectCreate => {
                    if instruction.core_ir_operation != "js.object_create"
                        || !instruction.operands.is_empty()
                        || instruction.result_type != NativeType::GcRef
                        || !instruction.effects.may_allocate
                        || !instruction.effects.may_gc
                    {
                        bail!(
                            "native verifier: Runtime object allocation {} has an invalid Core IR operation or representation",
                            instruction.id
                        );
                    }
                }
                NativeOperation::GetProperty {
                    object,
                    key,
                    receiver_kind,
                } => {
                    if instruction.core_ir_operation != "js.get_property"
                        || instruction.result_type != NativeType::GcRef
                        || instruction.operands != [object.clone()]
                        || definitions.get(object) != Some(&NativeType::GcRef)
                        || instruction
                            .attributes
                            .get("key")
                            .and_then(JsonValue::as_str)
                            != Some(key.as_str())
                        || key.len() > MAX_C_PROPERTY_KEY_BYTES
                        || !matches!(
                            receiver_kind,
                            NativeObjectKind::Object
                                | NativeObjectKind::Array
                                | NativeObjectKind::Function
                        )
                        || !instruction.effects.may_allocate
                        || !instruction.effects.may_gc
                        || !instruction.effects.may_throw
                        || instruction.effects.may_suspend
                        || !instruction.effects.may_call_host
                        || !instruction.effects.may_reenter
                        || !instruction.effects.may_mutate_shape
                    {
                        bail!(
                            "native verifier: Runtime named-property read {} has an invalid static key, receiver or effect contract",
                            instruction.id
                        );
                    }
                }
                NativeOperation::SetProperty {
                    object,
                    value,
                    key,
                    receiver_kind,
                } => {
                    if instruction.core_ir_operation != "js.set_property"
                        || instruction.result_type != NativeType::GcRef
                        || instruction.operands != [object.clone(), value.clone()]
                        || definitions.get(object) != Some(&NativeType::GcRef)
                        || definitions.get(value) != Some(&NativeType::GcRef)
                        || instruction
                            .attributes
                            .get("key")
                            .and_then(JsonValue::as_str)
                            != Some(key.as_str())
                        || key.len() > MAX_C_PROPERTY_KEY_BYTES
                        || !matches!(
                            receiver_kind,
                            NativeObjectKind::Object
                                | NativeObjectKind::Array
                                | NativeObjectKind::Function
                        )
                        || !instruction.effects.may_allocate
                        || !instruction.effects.may_gc
                        || !instruction.effects.may_throw
                        || instruction.effects.may_suspend
                        || !instruction.effects.may_call_host
                        || !instruction.effects.may_reenter
                        || !instruction.effects.may_mutate_shape
                    {
                        bail!(
                            "native verifier: Runtime named-property write {} has an invalid static key, receiver, assigned value or effect contract",
                            instruction.id
                        );
                    }
                }
                NativeOperation::JsCall {
                    callee,
                    this_value,
                    arguments,
                } => {
                    if instruction.core_ir_operation != "js.call"
                        || instruction.result_type != NativeType::GcRef
                        || instruction.operands.len() != arguments.len() + 2
                        || instruction.operands.first() != Some(callee)
                        || instruction.operands.get(1) != Some(this_value)
                        || instruction.operands[2..] != arguments[..]
                        || definitions.get(callee) != Some(&NativeType::GcRef)
                        || definitions.get(this_value) != Some(&NativeType::GcRef)
                        || arguments
                            .iter()
                            .any(|argument| definitions.get(argument) != Some(&NativeType::GcRef))
                        || !instruction.effects.may_allocate
                        || !instruction.effects.may_gc
                        || !instruction.effects.may_throw
                        || instruction.effects.may_suspend
                        || !instruction.effects.may_call_host
                        || !instruction.effects.may_reenter
                        || !instruction.effects.may_mutate_shape
                    {
                        bail!(
                            "native verifier: Runtime JS call {} has an invalid explicit-receiver ABI or effect contract",
                            instruction.id
                        );
                    }
                }
                NativeOperation::JsConstruct {
                    constructor,
                    arguments,
                } => {
                    if instruction.core_ir_operation != "js.construct"
                        || instruction.result_type != NativeType::GcRef
                        || instruction.operands.len() != arguments.len() + 2
                        || instruction.operands.first() != Some(constructor)
                        || instruction.operands.get(1) != Some(constructor)
                        || instruction.operands[2..] != arguments[..]
                        || definitions.get(constructor) != Some(&NativeType::GcRef)
                        || arguments
                            .iter()
                            .any(|argument| definitions.get(argument) != Some(&NativeType::GcRef))
                        || !instruction.effects.may_allocate
                        || !instruction.effects.may_gc
                        || !instruction.effects.may_throw
                        || instruction.effects.may_suspend
                        || !instruction.effects.may_call_host
                        || !instruction.effects.may_reenter
                        || !instruction.effects.may_mutate_shape
                    {
                        bail!(
                            "native verifier: Runtime JS construct {} has an invalid constructor/newTarget ABI or effect contract",
                            instruction.id
                        );
                    }
                }
                NativeOperation::HostCall {
                    capability,
                    capability_identity,
                    arguments,
                } => {
                    if instruction.core_ir_operation != "host.call"
                        || instruction.result_type != NativeType::GcRef
                        || instruction.operands != *arguments
                        || arguments.len() > MAX_NATIVE_HOST_CALL_ARGUMENTS
                        || arguments
                            .iter()
                            .any(|argument| definitions.get(argument) != Some(&NativeType::GcRef))
                        || instruction
                            .attributes
                            .get("symbol")
                            .and_then(JsonValue::as_str)
                            != Some(capability.as_str())
                        || instruction
                            .attributes
                            .get("runtime_abi")
                            .and_then(JsonValue::as_str)
                            != Some(NATIVE_HOST_CAPABILITY_CALL_ABI_V1)
                        || capability.is_empty()
                        || capability.len() > 255
                        || capability.bytes().any(|byte| byte == 0)
                        || *capability_identity != stable_host_capability_identity(capability)
                        || !instruction.effects.may_allocate
                        || !instruction.effects.may_gc
                        || !instruction.effects.may_throw
                        || instruction.effects.may_suspend
                        || !instruction.effects.may_call_host
                        || !instruction.effects.may_reenter
                        || !instruction.effects.may_mutate_shape
                    {
                        bail!(
                            "native verifier: Runtime host call {} has an invalid static capability, boxed arguments or effect contract",
                            instruction.id
                        );
                    }
                }
            }
            if instruction.effects.is_effectful() {
                let expected_effect = current_effect.ok_or_else(|| {
                    anyhow!(
                        "native verifier: effectful instruction {} has no current effect token",
                        instruction.id
                    )
                })?;
                if instruction.effect_in.as_deref() != Some(expected_effect) {
                    bail!(
                        "native verifier: instruction {} consumes {:?}, expected current effect token {}",
                        instruction.id,
                        instruction.effect_in,
                        expected_effect
                    );
                }
                current_effect = Some(instruction.effect_out.as_deref().ok_or_else(|| {
                    anyhow!(
                        "native verifier: effectful instruction {} has no effect output",
                        instruction.id
                    )
                })?);
            } else if instruction.effect_in.is_some() || instruction.effect_out.is_some() {
                bail!(
                    "native verifier: pure instruction {} cannot define or consume effect tokens",
                    instruction.id
                );
            }

            if let Some(effect_in) = &instruction.effect_in {
                if !effect_tokens.contains(effect_in) {
                    bail!(
                        "native verifier: instruction {} reads undefined effect token {effect_in}",
                        instruction.id
                    );
                }
                if !value_dominates(
                    effect_in,
                    &block.id,
                    index as isize,
                    &effect_locations,
                    &dominators,
                ) {
                    bail!(
                        "native verifier: effect token {effect_in} does not dominate instruction {}",
                        instruction.id
                    );
                }
            }
            if instruction.effects.is_effectful()
                && (instruction.effect_in.is_none() || instruction.effect_out.is_none())
            {
                bail!(
                    "native verifier: effectful instruction {} lost its effect-token chain",
                    instruction.id
                );
            }

            let runtime_effects_preserved = matches!(
                (
                    instruction.core_ir_operation.as_str(),
                    &instruction.operation,
                ),
                ("js.object_create", NativeOperation::ObjectCreate)
                    | ("js.get_property", NativeOperation::GetProperty { .. })
                    | ("js.set_property", NativeOperation::SetProperty { .. })
                    | ("js.call", NativeOperation::JsCall { .. })
                    | ("js.construct", NativeOperation::JsConstruct { .. })
                    | ("host.call", NativeOperation::HostCall { .. })
            );
            let expected_elided_effects = if runtime_effects_preserved {
                Vec::new()
            } else {
                elided_effect_names(instruction.effects)
            };
            if instruction.elided_effects != expected_elided_effects {
                bail!(
                    "native verifier: effect-elision summary for {} does not match its original Core IR effects",
                    instruction.id
                );
            }
            let exception_can_be_elided = !runtime_effects_preserved
                && matches!(
                    instruction.exception.as_ref(),
                    Some(ExceptionFlow::Propagate)
                );
            if instruction.exception_flow_elided != exception_can_be_elided {
                bail!(
                    "native verifier: exception-flow elision for {} does not match the original Core IR continuation",
                    instruction.id
                );
            }
            if matches!(
                instruction.exception.as_ref(),
                Some(ExceptionFlow::Edge { .. })
            ) {
                bail!(
                    "native verifier: local exception edge in {} cannot be erased from a native plan",
                    instruction.id
                );
            }

            let has_observable_effect_metadata =
                instruction.effects.is_effectful() || instruction.exception.is_some();
            if matches!(&instruction.operation, NativeOperation::ObjectCreate)
                && runtime_effects_preserved
                && (!instruction.operands.is_empty()
                    || instruction.result_type != NativeType::GcRef
                    || !instruction.effects.may_allocate
                    || !instruction.effects.may_gc
                    || instruction.effect_in.is_none()
                    || instruction.effect_out.is_none()
                    || !matches!(instruction.exception, Some(ExceptionFlow::Propagate)))
            {
                bail!(
                    "native verifier: Runtime object allocation {} lost its GC-capable helper contract",
                    instruction.id
                );
            }
            if matches!(&instruction.operation, NativeOperation::GetProperty { .. })
                && runtime_effects_preserved
                && (instruction.operands.len() != 1
                    || instruction.result_type != NativeType::GcRef
                    || !instruction.effects.may_allocate
                    || !instruction.effects.may_gc
                    || !instruction.effects.may_throw
                    || instruction.effects.may_suspend
                    || !instruction.effects.may_call_host
                    || !instruction.effects.may_reenter
                    || !instruction.effects.may_mutate_shape
                    || instruction.effect_in.is_none()
                    || instruction.effect_out.is_none()
                    || !matches!(instruction.exception, Some(ExceptionFlow::Propagate)))
            {
                bail!(
                    "native verifier: Runtime named-property read {} lost its Runtime/GC/exception contract",
                    instruction.id
                );
            }
            if matches!(&instruction.operation, NativeOperation::SetProperty { .. })
                && runtime_effects_preserved
                && (instruction.operands.len() != 2
                    || instruction.result_type != NativeType::GcRef
                    || !instruction.effects.may_allocate
                    || !instruction.effects.may_gc
                    || !instruction.effects.may_throw
                    || instruction.effects.may_suspend
                    || !instruction.effects.may_call_host
                    || !instruction.effects.may_reenter
                    || !instruction.effects.may_mutate_shape
                    || instruction.effect_in.is_none()
                    || instruction.effect_out.is_none()
                    || !matches!(instruction.exception, Some(ExceptionFlow::Propagate)))
            {
                bail!(
                    "native verifier: Runtime named-property write {} lost its Runtime/GC/exception contract",
                    instruction.id
                );
            }
            if matches!(&instruction.operation, NativeOperation::JsCall { .. })
                && runtime_effects_preserved
                && (instruction.operands.len() < 2
                    || instruction.result_type != NativeType::GcRef
                    || !instruction.effects.may_allocate
                    || !instruction.effects.may_gc
                    || !instruction.effects.may_throw
                    || instruction.effects.may_suspend
                    || !instruction.effects.may_call_host
                    || !instruction.effects.may_reenter
                    || !instruction.effects.may_mutate_shape
                    || instruction.effect_in.is_none()
                    || instruction.effect_out.is_none()
                    || !matches!(instruction.exception, Some(ExceptionFlow::Propagate)))
            {
                bail!(
                    "native verifier: Runtime JS call {} lost its explicit-receiver completion/GC helper contract",
                    instruction.id
                );
            }
            if matches!(&instruction.operation, NativeOperation::JsConstruct { .. })
                && runtime_effects_preserved
                && (instruction.operands.len() < 2
                    || instruction.operands[0] != instruction.operands[1]
                    || instruction.result_type != NativeType::GcRef
                    || !instruction.effects.may_allocate
                    || !instruction.effects.may_gc
                    || !instruction.effects.may_throw
                    || instruction.effects.may_suspend
                    || !instruction.effects.may_call_host
                    || !instruction.effects.may_reenter
                    || !instruction.effects.may_mutate_shape
                    || instruction.effect_in.is_none()
                    || instruction.effect_out.is_none()
                    || !matches!(instruction.exception, Some(ExceptionFlow::Propagate)))
            {
                bail!(
                    "native verifier: Runtime JS construct {} lost its standard newTarget completion/GC helper contract",
                    instruction.id
                );
            }
            if matches!(&instruction.operation, NativeOperation::HostCall { .. })
                && runtime_effects_preserved
                && (instruction.result_type != NativeType::GcRef
                    || instruction.operands.len() > MAX_NATIVE_HOST_CALL_ARGUMENTS
                    || instruction
                        .operands
                        .iter()
                        .any(|operand| definitions.get(operand) != Some(&NativeType::GcRef))
                    || !instruction.effects.may_allocate
                    || !instruction.effects.may_gc
                    || !instruction.effects.may_throw
                    || instruction.effects.may_suspend
                    || !instruction.effects.may_call_host
                    || !instruction.effects.may_reenter
                    || !instruction.effects.may_mutate_shape
                    || instruction.effect_in.is_none()
                    || instruction.effect_out.is_none()
                    || !matches!(instruction.exception, Some(ExceptionFlow::Propagate)))
            {
                bail!(
                    "native verifier: Runtime host call {} lost its capability, completion, GC-root or re-entry contract",
                    instruction.id
                );
            }

            if has_observable_effect_metadata {
                let proof_allowed = runtime_effects_preserved
                    || matches!(
                        (
                            instruction.core_ir_operation.as_str(),
                            &instruction.operation
                        ),
                        ("env.load", NativeOperation::BindingLoad { .. })
                            | ("env.store", NativeOperation::BindingStore { .. })
                    )
                    || matches!(
                        (
                            instruction.core_ir_operation.as_str(),
                            &instruction.operation,
                        ),
                        ("js.to_number", NativeOperation::Copy { .. })
                            | ("js.copy", NativeOperation::Copy { .. })
                            | ("js.to_number", NativeOperation::ToNumberBoolean { .. })
                            | (
                                "js.to_number",
                                NativeOperation::Constant {
                                    constant: NativeConstant::F64 { .. },
                                },
                            )
                            | ("js.to_boolean", NativeOperation::ToBoolean { .. })
                            | (
                                "js.to_boolean",
                                NativeOperation::Constant {
                                    constant: NativeConstant::I1 { .. },
                                },
                            )
                            | (
                                "js.less_than",
                                NativeOperation::Compare {
                                    comparison: NativeComparison::NumberLessThan,
                                    ..
                                } | NativeOperation::Constant {
                                    constant: NativeConstant::I1 { .. },
                                }
                            )
                            | (
                                "js.greater_than",
                                NativeOperation::Compare {
                                    comparison: NativeComparison::NumberGreaterThan,
                                    ..
                                } | NativeOperation::Constant {
                                    constant: NativeConstant::I1 { .. },
                                }
                            )
                            | (
                                "js.add",
                                NativeOperation::Arithmetic {
                                    arithmetic: NativeArithmetic::Add,
                                    ..
                                }
                            )
                            | (
                                "js.subtract",
                                NativeOperation::Arithmetic {
                                    arithmetic: NativeArithmetic::Subtract,
                                    ..
                                }
                            )
                            | (
                                "js.multiply",
                                NativeOperation::Arithmetic {
                                    arithmetic: NativeArithmetic::Multiply,
                                    ..
                                }
                            )
                    );
                if !proof_allowed {
                    bail!(
                        "native verifier: {} has effects/exception metadata without a proven primitive operation",
                        instruction.id
                    );
                }
                let has_proof = runtime_effects_preserved
                    || function.optimizations.iter().any(|optimization| {
                        optimization.instruction_id == instruction.id
                            && optimization.operation == instruction.core_ir_operation
                            && !optimization.proof.trim().is_empty()
                    });
                if !has_proof {
                    bail!(
                        "native verifier: effect/exception elision in {} has no matching optimization proof",
                        instruction.id
                    );
                }
            } else if instruction.exception_flow_elided || !instruction.elided_effects.is_empty() {
                bail!(
                    "native verifier: instruction {} claims elision without original effect metadata",
                    instruction.id
                );
            }
        }

        let terminator_index = block.instructions.len() as isize;
        let terminator_source = match &block.terminator {
            NativeTerminator::Jump { source, .. }
            | NativeTerminator::Branch { source, .. }
            | NativeTerminator::Return { source, .. }
            | NativeTerminator::Unreachable { source, .. } => source,
        };
        let terminator_id = format!("{}:terminator", block.id);
        if !expected_source_ids.insert(terminator_id) {
            bail!(
                "native verifier: duplicate source terminator identity for block {}",
                block.id
            );
        }
        if !function.source_map.iter().any(|item| {
            item.id == format!("{}:terminator", block.id) && item.source == *terminator_source
        }) {
            bail!(
                "native verifier: source provenance missing for terminator of {}",
                block.id
            );
        }

        for (target, effect_arguments) in native_effect_edges(&block.terminator) {
            match current_effect {
                Some(expected_effect)
                    if effect_arguments.len() == 1 && effect_arguments[0] == expected_effect => {}
                Some(expected_effect) => {
                    bail!(
                        "native verifier: edge from {} to {} must forward current effect token {}, got {:?}",
                        block.id,
                        target,
                        expected_effect,
                        effect_arguments
                    );
                }
                None if effect_arguments.is_empty() => {}
                None => {
                    bail!(
                        "native verifier: pure function edge from {} to {} cannot carry effect tokens",
                        block.id,
                        target
                    );
                }
            }

            let target_block = block_by_id
                .get(target)
                .ok_or_else(|| anyhow!("native verifier: unknown effect-edge target {target}"))?;
            if effect_arguments
                .iter()
                .any(|argument| !effect_tokens.contains(argument))
            {
                bail!(
                    "native verifier: edge from {} carries an undefined effect token",
                    block.id
                );
            }
            verify_native_effect_edge(
                target_block,
                effect_arguments,
                &effect_locations,
                &dominators,
                &block.id,
                terminator_index,
            )?;
        }

        match &block.terminator {
            NativeTerminator::Jump {
                target, arguments, ..
            } => {
                let target_block = block_by_id
                    .get(target)
                    .ok_or_else(|| anyhow!("native verifier: unknown jump target {target}"))?;
                verify_native_edge(
                    target_block,
                    arguments,
                    &definitions,
                    &locations,
                    &dominators,
                    &block.id,
                    terminator_index,
                )?;
            }
            NativeTerminator::Branch {
                condition,
                then_target,
                then_arguments,
                else_target,
                else_arguments,
                ..
            } => {
                if definitions.get(condition) != Some(&NativeType::I1)
                    || !value_dominates(
                        condition,
                        &block.id,
                        terminator_index,
                        &locations,
                        &dominators,
                    )
                {
                    bail!(
                        "native verifier: branch condition {condition} is not a dominating Boolean/I1 value"
                    );
                }
                let then_block = block_by_id
                    .get(then_target)
                    .ok_or_else(|| anyhow!("native verifier: unknown then target {then_target}"))?;
                let else_block = block_by_id
                    .get(else_target)
                    .ok_or_else(|| anyhow!("native verifier: unknown else target {else_target}"))?;
                verify_native_edge(
                    then_block,
                    then_arguments,
                    &definitions,
                    &locations,
                    &dominators,
                    &block.id,
                    terminator_index,
                )?;
                verify_native_edge(
                    else_block,
                    else_arguments,
                    &definitions,
                    &locations,
                    &dominators,
                    &block.id,
                    terminator_index,
                )?;
            }
            NativeTerminator::Return { value, .. } => {
                if definitions.get(value) != Some(&function.return_type)
                    || !value_dominates(value, &block.id, terminator_index, &locations, &dominators)
                {
                    bail!(
                        "native verifier: return value {value} is undefined, non-dominating or has an invalid representation"
                    );
                }
            }
            NativeTerminator::Unreachable { .. } => {}
        }
    }

    for item in &function.source_map {
        if !expected_source_ids.remove(&item.id) {
            bail!(
                "native verifier: unexpected or duplicate source-map entry {}",
                item.id
            );
        }
    }
    if !expected_source_ids.is_empty() {
        bail!("native verifier: source-map coverage is incomplete: {expected_source_ids:?}");
    }
    for optimization in &function.optimizations {
        if optimization.proof.trim().is_empty() {
            bail!(
                "native verifier: optimization {} has no proof",
                optimization.instruction_id
            );
        }
    }
    Ok(())
}

fn native_edges(terminator: &NativeTerminator) -> (Vec<&str>, Vec<&[String]>) {
    match terminator {
        NativeTerminator::Jump {
            target, arguments, ..
        } => (vec![target], vec![arguments]),
        NativeTerminator::Branch {
            then_target,
            then_arguments,
            else_target,
            else_arguments,
            ..
        } => (
            vec![then_target, else_target],
            vec![then_arguments, else_arguments],
        ),
        NativeTerminator::Return { .. } | NativeTerminator::Unreachable { .. } => {
            (Vec::new(), Vec::new())
        }
    }
}

fn verify_native_edge(
    target: &NativeBlock,
    arguments: &[String],
    definitions: &HashMap<String, NativeType>,
    locations: &HashMap<String, (Option<String>, isize)>,
    dominators: &HashMap<String, HashSet<String>>,
    source_block: &str,
    use_index: isize,
) -> Result<()> {
    if target.parameters.len() != arguments.len() {
        bail!(
            "native verifier: edge to {} has {} arguments for {} parameters",
            target.id,
            arguments.len(),
            target.parameters.len()
        );
    }
    for (parameter, argument) in target.parameters.iter().zip(arguments) {
        if definitions.get(argument) != Some(&parameter.value_type) {
            bail!(
                "native verifier: edge argument {argument} does not match parameter {}",
                parameter.id
            );
        }
        if !value_dominates(argument, source_block, use_index, locations, dominators) {
            bail!(
                "native verifier: edge argument {argument} does not dominate edge from {source_block} to {}",
                target.id
            );
        }
    }
    Ok(())
}

/// Compile one shared native plan into a Cranelift PIC object.
pub fn compile_cranelift(function: &NativeFunction, path: &Path) -> Result<u64> {
    compile_cranelift_inner(function, path, false, None, "speed").map(|(elapsed, _, _)| elapsed)
}

/// Compile a Cranelift PIC object for the generic x86-64 CPU baseline.
pub fn compile_cranelift_with_x86_64_baseline(
    function: &NativeFunction,
    path: &Path,
) -> Result<u64> {
    compile_cranelift_inner(function, path, false, Some("x86-64"), "speed")
        .map(|(elapsed, _, _)| elapsed)
}

/// Compile a Cranelift PIC object for the generic x86-64 baseline using its
/// size-oriented optimization profile (speed_and_size).
pub fn compile_cranelift_with_x86_64_baseline_size(
    function: &NativeFunction,
    path: &Path,
) -> Result<u64> {
    compile_cranelift_inner(function, path, false, Some("x86-64"), "speed_and_size")
        .map(|(elapsed, _, _)| elapsed)
}

/// Compile Cranelift code while retaining the backend's real machine-code source ranges.
pub fn compile_cranelift_with_source_locations(
    function: &NativeFunction,
    path: &Path,
) -> Result<(u64, u32, Vec<NativeCodeRange>)> {
    compile_cranelift_inner(function, path, true, None, "speed")
}

fn compile_cranelift_inner(
    function: &NativeFunction,
    path: &Path,
    collect_source_locations: bool,
    target_cpu: Option<&str>,
    optimization_level: &str,
) -> Result<(u64, u32, Vec<NativeCodeRange>)> {
    verify_native_function(function)?;
    if function.gc_frame.root_slot_count != 0 {
        bail!("GC-bearing functions must be emitted through the native-root-aware object linker");
    }
    let started = Instant::now();
    let mut flag_builder = settings::builder();
    flag_builder.set("opt_level", optimization_level)?;
    flag_builder.set("is_pic", "true")?;
    let flags = settings::Flags::new(flag_builder);
    let isa_builder = if target_cpu.is_some() {
        ensure!(
            target_lexicon::HOST.architecture == target_lexicon::Architecture::X86_64,
            "the x86-64 CPU baseline can only be emitted by an x86-64 host runner"
        );
        // The generic x64 ISA builder uses Cranelift's architectural baseline
        // defaults (x86-64/SSE2) and does not inherit host CPUID feature flags.
        cranelift_codegen::isa::lookup(target_lexicon::HOST.clone())
            .map_err(|error| anyhow!("look up Cranelift host ISA: {error}"))?
    } else {
        cranelift_native::builder().map_err(|error| anyhow!(error))?
    };
    let isa = isa_builder.finish(flags)?;
    let pointer_type = isa.pointer_type();
    let mut module =
        ObjectModule::new(ObjectBuilder::new(isa, "ogma-63", default_libcall_names())?);
    let mut signature = module.make_signature();
    for parameter in &function.parameters {
        signature
            .params
            .push(AbiParam::new(parameter.value_type.clif()));
    }
    signature
        .returns
        .push(AbiParam::new(function.return_type.clif()));
    let function_id = module.declare_function(&function.symbol, Linkage::Export, &signature)?;
    let entry_signature = signature.clone();
    let mut context = module.make_context();
    context.func.name = UserFuncName::user(0, function_id.as_u32());
    context.func.signature = entry_signature;
    let mut builder_context = FunctionBuilderContext::new();
    let mut source_loc_by_id = HashMap::<String, SourceLoc>::new();
    let mut source_by_loc = HashMap::<u32, SourceMapEntry>::new();
    if collect_source_locations {
        for entry in &function.source_map {
            let next = u32::try_from(source_loc_by_id.len() + 1)
                .context("Cranelift source-location index overflow")?;
            ensure!(
                next < 0x7fff_ffff,
                "Cranelift source-location index exhausted"
            );
            let source_loc = SourceLoc::new(next);
            ensure!(
                source_loc_by_id
                    .insert(entry.id.clone(), source_loc)
                    .is_none(),
                "duplicate Cranelift source-map identity {}",
                entry.id
            );
            source_by_loc.insert(next, entry.clone());
        }
        ensure!(
            !source_loc_by_id.is_empty(),
            "native function has no Core IR source locations to emit"
        );
    }

    {
        let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
        let mut binding_slots = HashMap::new();
        for binding in &function.stack_bindings {
            let slot = builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                8,
                3,
            ));
            binding_slots.insert(binding.id.clone(), slot);
        }
        let mut clif_blocks = HashMap::<String, Block>::new();
        for block in &function.blocks {
            clif_blocks.insert(block.id.clone(), builder.create_block());
        }
        let entry = *clif_blocks
            .get(&function.entry_block)
            .context("Cranelift entry block missing")?;
        builder.append_block_params_for_function_params(entry);
        for block in &function.blocks {
            if block.id == function.entry_block {
                continue;
            }
            let target = *clif_blocks
                .get(&block.id)
                .context("Cranelift block missing")?;
            for parameter in &block.parameters {
                builder.append_block_param(target, parameter.value_type.clif());
            }
        }
        let mut values = HashMap::<String, ClifValue>::new();
        for (parameter, value) in function
            .parameters
            .iter()
            .zip(builder.block_params(entry).to_vec())
        {
            values.insert(parameter.id.clone(), value);
        }
        for block in &function.blocks {
            let target = *clif_blocks.get(&block.id).unwrap();
            if block.id == function.entry_block {
                continue;
            }
            let params = builder.block_params(target).to_vec();
            for (parameter, value) in block.parameters.iter().zip(params) {
                values.insert(parameter.id.clone(), value);
            }
        }

        for block in &function.blocks {
            let target = *clif_blocks.get(&block.id).unwrap();
            builder.switch_to_block(target);
            if block.id == function.entry_block {
                for binding in function
                    .stack_bindings
                    .iter()
                    .filter(|binding| binding.kind == BindingKind::Parameter)
                {
                    let parameter = function
                        .parameters
                        .iter()
                        .find(|parameter| parameter.binding.as_deref() == Some(binding.id.as_str()))
                        .with_context(|| {
                            format!(
                                "Cranelift ABI parameter missing for stack binding {}",
                                binding.id
                            )
                        })?;
                    let slot = *binding_slots.get(&binding.id).with_context(|| {
                        format!(
                            "Cranelift slot missing for parameter binding {}",
                            binding.id
                        )
                    })?;
                    let value = *values.get(&parameter.id).with_context(|| {
                        format!(
                            "Cranelift value missing for parameter binding {}",
                            binding.id
                        )
                    })?;
                    builder.ins().stack_store(pointer_type, value, slot, 0);
                }
            }
            for instruction in &block.instructions {
                if collect_source_locations {
                    let source_loc = source_loc_by_id
                        .get(&instruction.id)
                        .copied()
                        .with_context(|| {
                            format!(
                                "Cranelift source map missing instruction {}",
                                instruction.id
                            )
                        })?;
                    builder.set_srcloc(source_loc);
                }
                let value = match &instruction.operation {
                    NativeOperation::Constant {
                        constant: NativeConstant::F64 { bits },
                    } => builder.ins().f64const(f64::from_bits(*bits)),
                    NativeOperation::Constant {
                        constant: NativeConstant::I1 { value },
                    } => builder.ins().iconst(types::I8, if *value { 1 } else { 0 }),
                    NativeOperation::Compare {
                        comparison,
                        left,
                        right,
                    } => {
                        let left_value = *values.get(left).with_context(|| {
                            format!("Cranelift comparison operand missing in {}", instruction.id)
                        })?;
                        let right_value = *values.get(right).with_context(|| {
                            format!("Cranelift comparison operand missing in {}", instruction.id)
                        })?;
                        let predicate = match comparison {
                            NativeComparison::NumberEqual => {
                                builder.ins().fcmp(FloatCC::Equal, left_value, right_value)
                            }
                            NativeComparison::NumberLessThan => {
                                builder
                                    .ins()
                                    .fcmp(FloatCC::LessThan, left_value, right_value)
                            }
                            NativeComparison::NumberGreaterThan => {
                                builder
                                    .ins()
                                    .fcmp(FloatCC::GreaterThan, left_value, right_value)
                            }
                            NativeComparison::BooleanEqual => {
                                builder.ins().icmp(IntCC::Equal, left_value, right_value)
                            }
                        };
                        let true_value = builder.ins().iconst(types::I8, 1);
                        let false_value = builder.ins().iconst(types::I8, 0);
                        builder.ins().select(predicate, true_value, false_value)
                    }
                    NativeOperation::Arithmetic {
                        arithmetic,
                        left,
                        right,
                    } => {
                        let left_value = *values.get(left).with_context(|| {
                            format!(
                                "Cranelift arithmetic left operand missing in {}",
                                instruction.id
                            )
                        })?;
                        let right_value = *values.get(right).with_context(|| {
                            format!(
                                "Cranelift arithmetic right operand missing in {}",
                                instruction.id
                            )
                        })?;
                        match arithmetic {
                            NativeArithmetic::Add => builder.ins().fadd(left_value, right_value),
                            NativeArithmetic::Subtract => {
                                builder.ins().fsub(left_value, right_value)
                            }
                            NativeArithmetic::Multiply => {
                                builder.ins().fmul(left_value, right_value)
                            }
                        }
                    }
                    NativeOperation::ToBoolean { value, input_type } => {
                        let input = *values.get(value).with_context(|| {
                            format!("Cranelift ToBoolean operand missing in {}", instruction.id)
                        })?;
                        match input_type {
                            NativeType::I1 => input,
                            NativeType::GcRef => {
                                bail!("ToBoolean cannot consume an opaque GC reference")
                            }
                            NativeType::F64 => {
                                let zero = builder.ins().f64const(0.0);
                                let non_zero = builder.ins().fcmp(FloatCC::NotEqual, input, zero);
                                // NaN != 0 is true in IEEE comparisons, but JS Number truthiness
                                // treats NaN as false. The self-equality guard excludes it.
                                let not_nan = builder.ins().fcmp(FloatCC::Equal, input, input);
                                let truthy = builder.ins().band(non_zero, not_nan);
                                let yes = builder.ins().iconst(types::I8, 1);
                                let no = builder.ins().iconst(types::I8, 0);
                                builder.ins().select(truthy, yes, no)
                            }
                        }
                    }
                    NativeOperation::ToNumberBoolean { value } => {
                        let input = *values.get(value).with_context(|| {
                            format!(
                                "Cranelift ToNumber(Boolean) operand missing in {}",
                                instruction.id
                            )
                        })?;
                        builder.ins().fcvt_from_uint(types::F64, input)
                    }
                    NativeOperation::Copy { value } => *values.get(value).with_context(|| {
                        format!("Cranelift copy operand missing in {}", instruction.id)
                    })?,
                    NativeOperation::BindingLoad { binding } => {
                        let slot = *binding_slots.get(binding).with_context(|| {
                            format!("Cranelift stack slot missing for binding {binding}")
                        })?;
                        builder.ins().stack_load(pointer_type, types::F64, slot, 0)
                    }
                    NativeOperation::BindingStore { binding, value } => {
                        let slot = *binding_slots.get(binding).with_context(|| {
                            format!("Cranelift stack slot missing for binding {binding}")
                        })?;
                        let input = *values.get(value).with_context(|| {
                            format!("Cranelift stack store value missing in {}", instruction.id)
                        })?;
                        builder.ins().stack_store(pointer_type, input, slot, 0);
                        input
                    }
                    NativeOperation::ObjectCreate => {
                        bail!(
                            "Runtime object allocation {} requires the native-root-aware object linker",
                            instruction.id
                        )
                    }
                    NativeOperation::GetProperty { .. } | NativeOperation::SetProperty { .. } => {
                        bail!(
                            "Runtime named-property read/write {} requires the native-root-aware property linker",
                            instruction.id
                        )
                    }
                    NativeOperation::JsCall { .. } => {
                        bail!(
                            "Runtime JavaScript call {} requires the native-root-aware call-boundary linker",
                            instruction.id
                        )
                    }
                    NativeOperation::JsConstruct { .. } => {
                        bail!(
                            "Runtime JavaScript construction {} requires the native-root-aware construct-boundary linker",
                            instruction.id
                        )
                    }
                    NativeOperation::HostCall { .. } => {
                        bail!(
                            "Runtime host call {} requires the native-root-aware host-capability linker",
                            instruction.id
                        )
                    }
                };
                values.insert(instruction.result.clone(), value);
            }

            if collect_source_locations {
                let terminator_id = format!("{}:terminator", block.id);
                let source_loc =
                    source_loc_by_id
                        .get(&terminator_id)
                        .copied()
                        .with_context(|| {
                            format!("Cranelift source map missing terminator {terminator_id}")
                        })?;
                builder.set_srcloc(source_loc);
            }
            match &block.terminator {
                NativeTerminator::Jump {
                    target, arguments, ..
                } => {
                    let target_block = *clif_blocks
                        .get(target)
                        .context("Cranelift jump target missing")?;
                    let args = arguments
                        .iter()
                        .map(|argument| {
                            values
                                .get(argument)
                                .copied()
                                .map(BlockArg::Value)
                                .ok_or_else(|| {
                                    anyhow!("Cranelift jump argument {argument} missing")
                                })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    builder.ins().jump(target_block, &args);
                }
                NativeTerminator::Branch {
                    condition,
                    then_target,
                    then_arguments,
                    else_target,
                    else_arguments,
                    ..
                } => {
                    let condition = *values
                        .get(condition)
                        .context("Cranelift branch condition missing")?;
                    let condition = builder.ins().icmp_imm_u(IntCC::NotEqual, condition, 0);
                    let then_block = *clif_blocks
                        .get(then_target)
                        .context("Cranelift then block missing")?;
                    let else_block = *clif_blocks
                        .get(else_target)
                        .context("Cranelift else block missing")?;
                    let then_args = then_arguments
                        .iter()
                        .map(|argument| {
                            values
                                .get(argument)
                                .copied()
                                .map(BlockArg::Value)
                                .ok_or_else(|| {
                                    anyhow!("Cranelift then argument {argument} missing")
                                })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    let else_args = else_arguments
                        .iter()
                        .map(|argument| {
                            values
                                .get(argument)
                                .copied()
                                .map(BlockArg::Value)
                                .ok_or_else(|| {
                                    anyhow!("Cranelift else argument {argument} missing")
                                })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    builder
                        .ins()
                        .brif(condition, then_block, &then_args, else_block, &else_args);
                }
                NativeTerminator::Return { value, .. } => {
                    let value = *values
                        .get(value)
                        .context("Cranelift return value missing")?;
                    builder.ins().return_(&[value]);
                }
                NativeTerminator::Unreachable { .. } => {
                    builder
                        .ins()
                        .trap(cranelift_codegen::ir::TrapCode::unwrap_user(1));
                }
            }
        }
        builder.seal_all_blocks();
        builder.finalize(module.target_config());
    }
    module.define_function(function_id, &mut context)?;
    let mut code_ranges = Vec::new();
    let code_size = if collect_source_locations {
        let compiled = context
            .compiled_code()
            .context("Cranelift did not retain its compiled machine-code buffer")?;
        let size = u32::try_from(compiled.code_buffer().len())
            .context("Cranelift machine-code function exceeds 32-bit debug range")?;
        let base = context.func.params.base_srcloc();
        for range in compiled.buffer.get_srclocs_sorted() {
            let location = if range.loc.is_abs() {
                range.loc.as_abs()
            } else {
                range.loc.relocate(base)
            };
            let generated_entry;
            let entry = if location.is_default() {
                generated_entry = SourceMapEntry {
                    id: format!("backend-generated:{}-{}", range.start, range.end),
                    source: Source::Generated {
                        reason: "backend-emitted machine code without a Core IR source location"
                            .to_owned(),
                        scope: None,
                        bindings: Vec::new(),
                        suspension: None,
                        inline_chain: Vec::new(),
                    },
                };
                &generated_entry
            } else {
                source_by_loc.get(&location.bits()).with_context(|| {
                    format!(
                        "Cranelift emitted unknown source-location id {}",
                        location.bits()
                    )
                })?
            };
            ensure!(
                range.start < range.end && range.end <= size,
                "Cranelift emitted an invalid source range {}..{} for {} bytes",
                range.start,
                range.end,
                size
            );
            code_ranges.push(NativeCodeRange {
                start: range.start,
                end: range.end,
                source_id: entry.id.clone(),
                source: entry.source.clone(),
            });
        }
        ensure!(
            !code_ranges.is_empty(),
            "Cranelift emitted no machine-code source ranges"
        );
        (size, code_ranges)
    } else {
        (0, Vec::new())
    };
    module.clear_context(&mut context);
    fs::write(path, module.finish().emit()?)?;
    Ok((
        started.elapsed().as_nanos() as u64,
        code_size.0,
        code_size.1,
    ))
}

/// Compile the explicit F64X2 selection kernel using host CPU features.
///
/// Kept for historical local experiments. OGM-62's product comparison must use
/// the reviewed generic x86-64/SSE2 baseline below.
pub fn compile_cranelift_f64x2_selection_kernel(
    function: &NativeFunction,
    path: &Path,
) -> Result<u64> {
    compile_cranelift_f64x2_selection_kernel_inner(function, path, false)
}

/// Compile the explicit F64X2 selection kernel for the generic x86-64/SSE2 baseline.
pub fn compile_cranelift_f64x2_selection_kernel_with_x86_64_baseline(
    function: &NativeFunction,
    path: &Path,
) -> Result<u64> {
    compile_cranelift_f64x2_selection_kernel_inner(function, path, true)
}

fn compile_cranelift_f64x2_selection_kernel_inner(
    function: &NativeFunction,
    path: &Path,
    x86_64_baseline: bool,
) -> Result<u64> {
    verify_native_function(function)?;
    if function.gc_frame.root_slot_count != 0 {
        bail!("SIMD selection kernel unexpectedly requires GC roots");
    }
    if function.parameters.len() != 12 || function.return_type != NativeType::F64 {
        bail!("SIMD selection kernel requires the canonical twelve-Number signature");
    }
    let expected_parameters = [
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
    if function
        .parameters
        .iter()
        .map(|item| item.id.as_str())
        .collect::<Vec<_>>()
        != expected_parameters
        || function.blocks.len() != 2
        || function.blocks[0].id != "entry"
        || function.blocks[1].id != "return_block"
        || function.blocks[0].instructions.len() != 15
        || !function.blocks[1].instructions.is_empty()
    {
        bail!("SIMD selection kernel received a different Core IR profile");
    }
    if !matches!(
        &function.blocks[0].terminator,
        NativeTerminator::Jump { target, arguments, .. }
            if target == "return_block" && arguments.len() == 1 && arguments[0] == "sum4"
    ) {
        bail!("SIMD selection kernel entry does not forward the canonical scalar reduction");
    }
    if function.blocks[1].parameters.len() != 1
        || function.blocks[1].parameters[0].id != "return_value"
        || function.blocks[1].parameters[0].value_type != NativeType::F64
        || !matches!(
            &function.blocks[1].terminator,
            NativeTerminator::Return { value, .. } if value == "return_value"
        )
    {
        bail!("SIMD selection kernel has an unexpected canonical return block");
    }
    for (index, item) in function.blocks[0].instructions.iter().enumerate() {
        let (
            expected_operation,
            expected_arithmetic,
            expected_left,
            expected_right,
            expected_result,
        ) = if index < 5 {
            (
                "js.multiply",
                NativeArithmetic::Multiply,
                format!("a{index}"),
                "scale".to_owned(),
                format!("m{index}"),
            )
        } else if index < 10 {
            let lane = index - 5;
            (
                "js.subtract",
                NativeArithmetic::Subtract,
                format!("m{lane}"),
                format!("b{lane}"),
                format!("r{lane}"),
            )
        } else {
            let lane = index - 10;
            let previous = if lane == 0 {
                "initial_sum".to_owned()
            } else {
                format!("sum{}", lane - 1)
            };
            (
                "js.subtract",
                NativeArithmetic::Subtract,
                previous,
                format!("r{lane}"),
                format!("sum{lane}"),
            )
        };
        if item.core_ir_operation != expected_operation
            || item.result != expected_result
            || !matches!(&item.operation, NativeOperation::Arithmetic { .. })
        {
            bail!(
                "SIMD selection kernel instruction {index} does not match the expected scalar operation and SSA result"
            );
        }
        match &item.operation {
            NativeOperation::Arithmetic {
                arithmetic,
                left,
                right,
            } if *arithmetic == expected_arithmetic
                && left == &expected_left
                && right == &expected_right => {}
            _ => bail!(
                "SIMD selection kernel operands differ from the verified scalar Core IR at {}",
                item.id
            ),
        }
    }
    if !function
        .source_map
        .iter()
        .any(|entry| entry.id == "reduce_4" && matches!(&entry.source, Source::User { .. }))
    {
        bail!("SIMD selection kernel source map does not retain the final scalar reduction");
    }

    let started = Instant::now();
    let mut flag_builder = settings::builder();
    flag_builder.set("opt_level", "speed")?;
    flag_builder.set("is_pic", "true")?;
    let flags = settings::Flags::new(flag_builder);
    let isa = if x86_64_baseline {
        ensure!(
            target_lexicon::HOST.architecture == target_lexicon::Architecture::X86_64,
            "the x86-64 SIMD selection kernel can only be emitted by an x86-64 host runner"
        );
        cranelift_codegen::isa::lookup(target_lexicon::HOST.clone())
            .map_err(|error| anyhow!("look up Cranelift x86-64 baseline ISA: {error}"))?
            .finish(flags)?
    } else {
        cranelift_native::builder()
            .map_err(|error| anyhow!(error))?
            .finish(flags)?
    };
    let mut module = ObjectModule::new(ObjectBuilder::new(
        isa,
        "ogma-62-simd-f64x2",
        default_libcall_names(),
    )?);
    let mut signature = module.make_signature();
    for _ in 0..12 {
        signature.params.push(AbiParam::new(types::F64));
    }
    signature.returns.push(AbiParam::new(types::F64));
    let function_id = module.declare_function(&function.symbol, Linkage::Export, &signature)?;
    let mut context = module.make_context();
    context.func.name = UserFuncName::user(0, function_id.as_u32());
    context.func.signature = signature;
    let mut builder_context = FunctionBuilderContext::new();
    {
        let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        let params = builder.block_params(entry).to_vec();
        let a = &params[0..5];
        let b = &params[5..10];
        let scale = params[10];
        let initial_sum = params[11];

        // Two complete F64X2 vectors cover lanes 0..3.
        let scale_vector = builder.ins().splat(types::F64X2, scale);
        let mut vector_results = Vec::with_capacity(4);
        for pair in 0..2 {
            let first = pair * 2;
            let a_vector = builder.ins().splat(types::F64X2, a[first]);
            let a_vector = builder.ins().insertlane(a_vector, a[first + 1], 1);
            let b_vector = builder.ins().splat(types::F64X2, b[first]);
            let b_vector = builder.ins().insertlane(b_vector, b[first + 1], 1);
            let products = builder.ins().fmul(a_vector, scale_vector);
            let transformed = builder.ins().fsub(products, b_vector);
            vector_results.push(builder.ins().extractlane(transformed, 0));
            vector_results.push(builder.ins().extractlane(transformed, 1));
        }

        // Explicit scalar tail for lane 4. The observable Number reduction is
        // identical to the verified scalar Core IR plan: ((((initial - r0) - r1)
        // - r2) - r3) - r4.
        let tail_product = builder.ins().fmul(a[4], scale);
        let tail = builder.ins().fsub(tail_product, b[4]);
        let sum0 = builder.ins().fsub(initial_sum, vector_results[0]);
        let sum1 = builder.ins().fsub(sum0, vector_results[1]);
        let sum2 = builder.ins().fsub(sum1, vector_results[2]);
        let sum3 = builder.ins().fsub(sum2, vector_results[3]);
        let sum = builder.ins().fsub(sum3, tail);
        builder.ins().return_(&[sum]);
        builder.seal_all_blocks();
        builder.finalize(module.target_config());
    }
    module.define_function(function_id, &mut context)?;
    module.clear_context(&mut context);
    fs::write(path, module.finish().emit()?)?;
    Ok(started.elapsed().as_nanos() as u64)
}

pub fn compile_llvm(function: &NativeFunction, path: &Path) -> Result<u64> {
    compile_llvm_with_passes(function, path, None)
}

/// Compile LLVM code with DWARF locations and parameter locations.
pub fn compile_llvm_with_debug(
    function: &NativeFunction,
    document: &FunctionDocument,
    repository_root: &Path,
    path: &Path,
) -> Result<u64> {
    compile_llvm_inner(
        function,
        path,
        None,
        Some((document, repository_root)),
        None,
        OptimizationLevel::Default,
        None,
    )
}

pub fn compile_llvm_with_passes(
    function: &NativeFunction,
    path: &Path,
    pass_pipeline: Option<&str>,
) -> Result<u64> {
    compile_llvm_inner(
        function,
        path,
        pass_pipeline,
        None,
        None,
        OptimizationLevel::Default,
        None,
    )
}

/// Compile an LLVM PIC object for the generic x86-64 CPU baseline.
pub fn compile_llvm_with_x86_64_baseline(function: &NativeFunction, path: &Path) -> Result<u64> {
    compile_llvm_inner(
        function,
        path,
        None,
        None,
        Some(("x86-64", "")),
        OptimizationLevel::Default,
        None,
    )
}

/// Compile an LLVM PIC object for the generic x86-64 baseline with the size
/// optimization level used by the OGM-30 comparison.
pub fn compile_llvm_with_x86_64_baseline_size(
    function: &NativeFunction,
    path: &Path,
) -> Result<u64> {
    compile_llvm_inner(
        function,
        path,
        None,
        None,
        Some(("x86-64", "")),
        OptimizationLevel::Less,
        None,
    )
}

/// Compile an LLVM PIC object with the generic x86-64/SSE2 baseline and a
/// caller-selected optimization pipeline (for example LLVM's default<O2>).
pub fn compile_llvm_with_x86_64_baseline_and_passes(
    function: &NativeFunction,
    path: &Path,
    pass_pipeline: Option<&str>,
) -> Result<u64> {
    compile_llvm_inner(
        function,
        path,
        pass_pipeline,
        None,
        Some(("x86-64", "")),
        OptimizationLevel::Default,
        None,
    )
}

/// Compile an LLVM Runtime-polled F64 entry using the same callback ABI and
/// poll boundaries as the experimental Cranelift application candidate.
pub fn compile_llvm_polling(
    function: &NativeFunction,
    safepoints: &NativePollingSafepointPlan,
    path: &Path,
    max_work_units_per_poll: u32,
) -> Result<u64> {
    ensure!(
        max_work_units_per_poll > 0,
        "LLVM polling entry requires a non-zero bounded-work limit"
    );
    ensure!(
        safepoints
            .safepoint_ids
            .contains(&safepoints.entry_safepoint_id),
        "LLVM polling entry map is absent from the OGM-65 safepoint set"
    );
    compile_llvm_inner(
        function,
        path,
        None,
        None,
        Some(("x86-64", "")),
        OptimizationLevel::Default,
        Some((safepoints, max_work_units_per_poll)),
    )
}

struct LlvmRuntimePoll<'ctx> {
    runtime_context: inkwell::values::PointerValue<'ctx>,
    poll_callback: inkwell::values::PointerValue<'ctx>,
    safepoint_id: u32,
    completed_work_units: u32,
    will_continue: bool,
    label: String,
}

fn emit_llvm_runtime_poll<'ctx>(
    builder: &inkwell::builder::Builder<'ctx>,
    context: &'ctx Context,
    poll: LlvmRuntimePoll<'ctx>,
) -> Result<()> {
    let pointer_type = context.ptr_type(inkwell::AddressSpace::default());
    let i32_type = context.i32_type();
    let callback_type = i32_type.fn_type(
        &[
            pointer_type.into(),
            i32_type.into(),
            context.i64_type().into(),
            i32_type.into(),
        ],
        false,
    );
    let call = builder.build_indirect_call(
        callback_type,
        poll.poll_callback,
        &[
            poll.runtime_context.into(),
            i32_type
                .const_int(u64::from(poll.safepoint_id), false)
                .into(),
            context
                .i64_type()
                .const_int(u64::from(poll.completed_work_units), false)
                .into(),
            i32_type
                .const_int(u64::from(poll.will_continue), false)
                .into(),
        ],
        &format!("{}_runtime_poll", poll.label),
    )?;
    let status = call
        .try_as_basic_value()
        .basic()
        .context("LLVM Runtime poll callback returned no status")?
        .into_int_value();
    let succeeded = builder.build_int_compare(
        IntPredicate::EQ,
        status,
        i32_type.const_zero(),
        &format!("{}_poll_succeeded", poll.label),
    )?;
    let parent = builder
        .get_insert_block()
        .and_then(|block| block.get_parent())
        .context("LLVM Runtime poll has no containing native function")?;
    let resume = context.append_basic_block(parent, &format!("{}_poll_resume", poll.label));
    let interrupted =
        context.append_basic_block(parent, &format!("{}_poll_interrupted", poll.label));
    builder.build_conditional_branch(succeeded, resume, interrupted)?;
    builder.position_at_end(interrupted);
    builder.build_return(Some(&status))?;
    builder.position_at_end(resume);
    Ok(())
}

fn compile_llvm_inner(
    function: &NativeFunction,
    path: &Path,
    pass_pipeline: Option<&str>,
    debug_document: Option<(&FunctionDocument, &Path)>,
    target_cpu_profile: Option<(&str, &str)>,
    optimization_level: OptimizationLevel,
    polling_safepoints: Option<(&NativePollingSafepointPlan, u32)>,
) -> Result<u64> {
    verify_native_function(function)?;
    if function.gc_frame.root_slot_count != 0 {
        bail!("GC-bearing functions must be emitted through the native-root-aware object linker");
    }
    let started = Instant::now();
    Target::initialize_all(&InitializationConfig::default());
    let triple = TargetMachine::get_default_triple();
    let target = Target::from_triple(&triple).map_err(|error| anyhow!(error.to_string()))?;
    let (cpu, features): (String, String) = if let Some((cpu, features)) = target_cpu_profile {
        ensure!(
            target_lexicon::HOST.architecture == target_lexicon::Architecture::X86_64,
            "the x86-64 CPU baseline can only be emitted by an x86-64 host runner"
        );
        (cpu.to_owned(), features.to_owned())
    } else {
        let cpu = TargetMachine::get_host_cpu_name();
        let features = TargetMachine::get_host_cpu_features();
        let cpu = cpu
            .to_str()
            .context("LLVM host CPU name is not UTF-8")?
            .to_owned();
        let features = features
            .to_str()
            .context("LLVM CPU features are not UTF-8")?
            .to_owned();
        (cpu, features)
    };
    let machine = target
        .create_target_machine(
            &triple,
            &cpu,
            &features,
            optimization_level,
            RelocMode::PIC,
            CodeModel::Default,
        )
        .context("create LLVM target machine")?;

    let context = Context::create();
    let module = context.create_module("ogma_ogm63");
    module.set_triple(&triple);
    module.set_data_layout(&machine.get_target_data().get_data_layout());
    let pointer_type = context.ptr_type(inkwell::AddressSpace::default());
    let polling_entry = polling_safepoints.is_some();
    if polling_entry {
        ensure!(
            function.return_type == NativeType::F64,
            "LLVM Runtime-polled ABI currently requires an F64 result"
        );
    }
    let mut parameter_types: Vec<inkwell::types::BasicMetadataTypeEnum> =
        Vec::with_capacity(function.parameters.len() + if polling_entry { 3 } else { 0 });
    if polling_entry {
        let poll_parameters: [inkwell::types::BasicMetadataTypeEnum; 3] = [
            pointer_type.into(),
            pointer_type.into(),
            pointer_type.into(),
        ];
        parameter_types.extend(poll_parameters);
    }
    parameter_types.extend(function.parameters.iter().map(|parameter| {
        inkwell::types::BasicMetadataTypeEnum::from(parameter.value_type.llvm(&context))
    }));
    let return_type: inkwell::types::BasicTypeEnum = if polling_entry {
        context.i32_type().into()
    } else {
        function.return_type.llvm(&context)
    };
    let function_type = return_type.fn_type(&parameter_types, false);
    let native_function = module.add_function(&function.symbol, function_type, None);
    let (runtime_context, poll_callback, result_pointer) = if polling_entry {
        (
            Some(
                native_function
                    .get_nth_param(0)
                    .context("LLVM Runtime context parameter missing")?
                    .into_pointer_value(),
            ),
            Some(
                native_function
                    .get_nth_param(1)
                    .context("LLVM Runtime poll callback parameter missing")?
                    .into_pointer_value(),
            ),
            Some(
                native_function
                    .get_nth_param(2)
                    .context("LLVM native result slot parameter missing")?
                    .into_pointer_value(),
            ),
        )
    } else {
        (None, None, None)
    };

    let mut llvm_blocks = HashMap::new();
    for block in &function.blocks {
        llvm_blocks.insert(
            block.id.clone(),
            context.append_basic_block(native_function, &block.id),
        );
    }
    let builder = context.create_builder();
    let emits_debug_metadata = debug_document.is_some();
    let mut debug_info = debug_document
        .map(|(document, repository_root)| {
            ogm69_native_debug_info::LlvmDebugInfo::attach(
                &context,
                &module,
                native_function,
                function,
                document,
                repository_root,
            )
        })
        .transpose()?;
    let mut values = HashMap::<String, BasicValueEnum>::new();
    for (index, parameter) in function.parameters.iter().enumerate() {
        let abi_index = index + if polling_entry { 3 } else { 0 };
        let value = native_function
            .get_nth_param(abi_index as u32)
            .context("LLVM native function parameter missing")?;
        values.insert(parameter.id.clone(), value);
    }

    let entry = *llvm_blocks
        .get(&function.entry_block)
        .context("LLVM entry block missing")?;
    builder.position_at_end(entry);
    let mut binding_slots = HashMap::new();
    for binding in &function.stack_bindings {
        let slot = builder
            .build_alloca(context.f64_type(), &binding.id)
            .with_context(|| format!("allocate LLVM stack slot for binding {}", binding.id))?;
        binding_slots.insert(binding.id.clone(), slot);
    }
    for binding in function
        .stack_bindings
        .iter()
        .filter(|binding| binding.kind == BindingKind::Parameter)
    {
        let parameter = function
            .parameters
            .iter()
            .find(|parameter| parameter.binding.as_deref() == Some(binding.id.as_str()))
            .with_context(|| {
                format!(
                    "LLVM ABI parameter missing for stack binding {}",
                    binding.id
                )
            })?;
        let slot = *binding_slots
            .get(&binding.id)
            .context("LLVM parameter stack slot missing")?;
        let value = values
            .get(&parameter.id)
            .copied()
            .with_context(|| format!("LLVM parameter value missing for binding {}", binding.id))?;
        builder
            .build_store(slot, value)
            .with_context(|| format!("initialize LLVM stack slot for parameter {}", binding.id))?;
    }
    if let (Some(debug_info), Some((document, _))) = (debug_info.as_mut(), debug_document) {
        debug_info.emit_local_variable_locations(entry, function, document, &binding_slots)?;
    }

    let mut phis = HashMap::<String, PhiValue>::new();
    for block in &function.blocks {
        if block.id == function.entry_block {
            continue;
        }
        let target = *llvm_blocks.get(&block.id).context("LLVM block missing")?;
        builder.position_at_end(target);
        for parameter in &block.parameters {
            let phi = builder.build_phi(parameter.value_type.llvm(&context), &parameter.id)?;
            values.insert(parameter.id.clone(), phi.as_basic_value());
            phis.insert(parameter.id.clone(), phi);
        }
    }

    for block in &function.blocks {
        let current = *llvm_blocks.get(&block.id).context("LLVM block missing")?;
        builder.position_at_end(current);
        if block.id == function.entry_block
            && let (Some(runtime_context), Some(poll_callback)) = (runtime_context, poll_callback)
        {
            let entry_safepoint_id = polling_safepoints
                .as_ref()
                .expect("safepoint plan for LLVM polling entry")
                .0
                .entry_safepoint_id;
            emit_llvm_runtime_poll(
                &builder,
                &context,
                LlvmRuntimePoll {
                    runtime_context,
                    poll_callback,
                    safepoint_id: entry_safepoint_id,
                    completed_work_units: 0,
                    will_continue: true,
                    label: "entry".to_owned(),
                },
            )?;
        }
        for instruction in &block.instructions {
            if let Some(debug_info) = debug_info.as_mut() {
                let source = function
                    .source_map
                    .iter()
                    .find(|entry| entry.id == instruction.id)
                    .with_context(|| {
                        format!("LLVM source map missing instruction {}", instruction.id)
                    })?;
                debug_info.set_location(&builder, &source.source)?;
            }
            let value: BasicValueEnum = match &instruction.operation {
                NativeOperation::Constant {
                    constant: NativeConstant::F64 { bits },
                } => context.f64_type().const_float(f64::from_bits(*bits)).into(),
                NativeOperation::Constant {
                    constant: NativeConstant::I1 { value },
                } => context
                    .bool_type()
                    .const_int(if *value { 1 } else { 0 }, false)
                    .into(),
                NativeOperation::Compare {
                    comparison,
                    left,
                    right,
                } => {
                    let left_value = values
                        .get(left)
                        .copied()
                        .context("LLVM comparison left operand missing")?;
                    let right_value = values
                        .get(right)
                        .copied()
                        .context("LLVM comparison right operand missing")?;
                    match comparison {
                        NativeComparison::NumberEqual => builder
                            .build_float_compare(
                                FloatPredicate::OEQ,
                                left_value.into_float_value(),
                                right_value.into_float_value(),
                                &instruction.result,
                            )?
                            .into(),
                        NativeComparison::NumberLessThan => builder
                            .build_float_compare(
                                FloatPredicate::OLT,
                                left_value.into_float_value(),
                                right_value.into_float_value(),
                                &instruction.result,
                            )?
                            .into(),
                        NativeComparison::NumberGreaterThan => builder
                            .build_float_compare(
                                FloatPredicate::OGT,
                                left_value.into_float_value(),
                                right_value.into_float_value(),
                                &instruction.result,
                            )?
                            .into(),
                        NativeComparison::BooleanEqual => builder
                            .build_int_compare(
                                IntPredicate::EQ,
                                left_value.into_int_value(),
                                right_value.into_int_value(),
                                &instruction.result,
                            )?
                            .into(),
                    }
                }
                NativeOperation::Arithmetic {
                    arithmetic,
                    left,
                    right,
                } => {
                    let left_value = values
                        .get(left)
                        .copied()
                        .with_context(|| format!("LLVM arithmetic left operand {left} missing"))?
                        .into_float_value();
                    let right_value = values
                        .get(right)
                        .copied()
                        .with_context(|| format!("LLVM arithmetic right operand {right} missing"))?
                        .into_float_value();
                    match arithmetic {
                        NativeArithmetic::Add => builder
                            .build_float_add(left_value, right_value, &instruction.result)?
                            .into(),
                        NativeArithmetic::Subtract => builder
                            .build_float_sub(left_value, right_value, &instruction.result)?
                            .into(),
                        NativeArithmetic::Multiply => builder
                            .build_float_mul(left_value, right_value, &instruction.result)?
                            .into(),
                    }
                }
                NativeOperation::ToBoolean { value, input_type } => {
                    let input = values
                        .get(value)
                        .copied()
                        .context("LLVM ToBoolean operand missing")?;
                    match input_type {
                        NativeType::I1 => input,
                        NativeType::GcRef => {
                            bail!("ToBoolean cannot consume an opaque GC reference")
                        }
                        NativeType::F64 => builder
                            .build_float_compare(
                                FloatPredicate::ONE,
                                input.into_float_value(),
                                context.f64_type().const_float(0.0),
                                &instruction.result,
                            )?
                            .into(),
                    }
                }
                NativeOperation::ToNumberBoolean { value } => {
                    let input = values
                        .get(value)
                        .copied()
                        .context("LLVM ToNumber(Boolean) operand missing")?;
                    builder
                        .build_unsigned_int_to_float(
                            input.into_int_value(),
                            context.f64_type(),
                            &instruction.result,
                        )?
                        .into()
                }
                NativeOperation::Copy { value } => values
                    .get(value)
                    .copied()
                    .with_context(|| format!("LLVM copy source {value} missing"))?,
                NativeOperation::BindingLoad { binding } => {
                    let slot = *binding_slots.get(binding).with_context(|| {
                        format!("LLVM stack slot missing for binding {binding}")
                    })?;
                    builder
                        .build_load(context.f64_type(), slot, &instruction.result)
                        .with_context(|| format!("load LLVM stack binding {binding}"))?
                }
                NativeOperation::BindingStore { binding, value } => {
                    let slot = *binding_slots.get(binding).with_context(|| {
                        format!("LLVM stack slot missing for binding {binding}")
                    })?;
                    let input = values
                        .get(value)
                        .copied()
                        .with_context(|| format!("LLVM stack store value {value} missing"))?;
                    builder
                        .build_store(slot, input)
                        .with_context(|| format!("store LLVM stack binding {binding}"))?;
                    input
                }
                NativeOperation::ObjectCreate => {
                    bail!(
                        "Runtime object allocation {} requires the native-root-aware object linker",
                        instruction.id
                    )
                }
                NativeOperation::GetProperty { .. } | NativeOperation::SetProperty { .. } => {
                    bail!(
                        "Runtime named-property read/write {} requires the native-root-aware property linker",
                        instruction.id
                    )
                }
                NativeOperation::JsCall { .. } => {
                    bail!(
                        "Runtime JavaScript call {} requires the native-root-aware call-boundary linker",
                        instruction.id
                    )
                }
                NativeOperation::JsConstruct { .. } => {
                    bail!(
                        "Runtime JavaScript construction {} requires the native-root-aware construct-boundary linker",
                        instruction.id
                    )
                }
                NativeOperation::HostCall { .. } => {
                    bail!(
                        "Runtime host call {} requires the native-root-aware host-capability linker",
                        instruction.id
                    )
                }
            };
            values.insert(instruction.result.clone(), value);
        }

        if let Some(debug_info) = debug_info.as_mut() {
            let terminator_id = format!("{}:terminator", block.id);
            let source = function
                .source_map
                .iter()
                .find(|entry| entry.id == terminator_id)
                .with_context(|| format!("LLVM source map missing terminator {terminator_id}"))?;
            debug_info.set_location(&builder, &source.source)?;
        }

        match &block.terminator {
            NativeTerminator::Jump {
                target, arguments, ..
            } => {
                let target_plan = function
                    .blocks
                    .iter()
                    .find(|candidate| candidate.id == *target)
                    .context("LLVM jump target plan missing")?;
                if let Some((polling_plan, max_work_units)) = polling_safepoints {
                    let safepoint_id = *polling_plan
                        .edge_safepoints
                        .get(&block.id)
                        .and_then(|ids| ids.first())
                        .context("LLVM jump has no OGM-65 edge map")?;
                    let completed_work = u32::try_from(block.instructions.len())
                        .context("LLVM native block work count exceeds u32")?
                        .checked_add(1)
                        .context("LLVM native block work count overflow")?;
                    ensure!(
                        completed_work <= max_work_units,
                        "LLVM native block requires {completed_work} work units between polls; maximum is {max_work_units}"
                    );
                    emit_llvm_runtime_poll(
                        &builder,
                        &context,
                        LlvmRuntimePoll {
                            runtime_context: runtime_context
                                .context("LLVM Runtime context missing for poll")?,
                            poll_callback: poll_callback
                                .context("LLVM Runtime callback missing for poll")?,
                            safepoint_id,
                            completed_work_units: completed_work,
                            will_continue: true,
                            label: format!("{}_edge", block.id),
                        },
                    )?;
                }
                let predecessor = builder
                    .get_insert_block()
                    .context("LLVM jump predecessor missing after Runtime poll")?;
                add_llvm_phi_inputs(target_plan, arguments, predecessor, &values, &phis)?;
                builder.build_unconditional_branch(
                    *llvm_blocks.get(target).context("LLVM jump block missing")?,
                )?;
            }
            NativeTerminator::Branch {
                condition,
                then_target,
                then_arguments,
                else_target,
                else_arguments,
                ..
            } => {
                let condition = values
                    .get(condition)
                    .copied()
                    .context("LLVM branch condition missing")?
                    .into_int_value();
                let then_plan = function
                    .blocks
                    .iter()
                    .find(|candidate| candidate.id == *then_target)
                    .context("LLVM then target plan missing")?;
                let else_plan = function
                    .blocks
                    .iter()
                    .find(|candidate| candidate.id == *else_target)
                    .context("LLVM else target plan missing")?;
                if let Some((polling_plan, max_work_units)) = polling_safepoints {
                    let edge_ids = polling_plan
                        .edge_safepoints
                        .get(&block.id)
                        .context("LLVM branch has no OGM-65 edge maps")?;
                    ensure!(
                        edge_ids.len() == 2,
                        "LLVM branch {} requires two OGM-65 edge maps",
                        block.id
                    );
                    let completed_work = u32::try_from(block.instructions.len())
                        .context("LLVM native block work count exceeds u32")?
                        .checked_add(1)
                        .context("LLVM native block work count overflow")?;
                    ensure!(
                        completed_work <= max_work_units,
                        "LLVM native branch requires {completed_work} work units between polls; maximum is {max_work_units}"
                    );
                    let parent = current
                        .get_parent()
                        .context("LLVM branch has no containing function")?;
                    let then_edge =
                        context.append_basic_block(parent, &format!("{}_then_poll_edge", block.id));
                    let else_edge =
                        context.append_basic_block(parent, &format!("{}_else_poll_edge", block.id));
                    builder.build_conditional_branch(condition, then_edge, else_edge)?;

                    builder.position_at_end(then_edge);
                    emit_llvm_runtime_poll(
                        &builder,
                        &context,
                        LlvmRuntimePoll {
                            runtime_context: runtime_context
                                .context("LLVM Runtime context missing for poll")?,
                            poll_callback: poll_callback
                                .context("LLVM Runtime callback missing for poll")?,
                            safepoint_id: edge_ids[0],
                            completed_work_units: completed_work,
                            will_continue: true,
                            label: format!("{}_then", block.id),
                        },
                    )?;
                    let then_predecessor = builder
                        .get_insert_block()
                        .context("LLVM then-edge predecessor missing after Runtime poll")?;
                    add_llvm_phi_inputs(
                        then_plan,
                        then_arguments,
                        then_predecessor,
                        &values,
                        &phis,
                    )?;
                    builder.build_unconditional_branch(
                        *llvm_blocks
                            .get(then_target)
                            .context("LLVM then block missing")?,
                    )?;

                    builder.position_at_end(else_edge);
                    emit_llvm_runtime_poll(
                        &builder,
                        &context,
                        LlvmRuntimePoll {
                            runtime_context: runtime_context
                                .context("LLVM Runtime context missing for poll")?,
                            poll_callback: poll_callback
                                .context("LLVM Runtime callback missing for poll")?,
                            safepoint_id: edge_ids[1],
                            completed_work_units: completed_work,
                            will_continue: true,
                            label: format!("{}_else", block.id),
                        },
                    )?;
                    let else_predecessor = builder
                        .get_insert_block()
                        .context("LLVM else-edge predecessor missing after Runtime poll")?;
                    add_llvm_phi_inputs(
                        else_plan,
                        else_arguments,
                        else_predecessor,
                        &values,
                        &phis,
                    )?;
                    builder.build_unconditional_branch(
                        *llvm_blocks
                            .get(else_target)
                            .context("LLVM else block missing")?,
                    )?;
                } else {
                    add_llvm_phi_inputs(then_plan, then_arguments, current, &values, &phis)?;
                    add_llvm_phi_inputs(else_plan, else_arguments, current, &values, &phis)?;
                    builder.build_conditional_branch(
                        condition,
                        *llvm_blocks
                            .get(then_target)
                            .context("LLVM then block missing")?,
                        *llvm_blocks
                            .get(else_target)
                            .context("LLVM else block missing")?,
                    )?;
                }
            }
            NativeTerminator::Return { value, .. } => {
                let value = values
                    .get(value)
                    .copied()
                    .context("LLVM return value missing")?;
                if let Some((polling_plan, max_work_units)) = polling_safepoints {
                    let safepoint_id = *polling_plan
                        .return_safepoints
                        .get(&block.id)
                        .context("LLVM return has no OGM-65 function-return map")?;
                    let completed_work = u32::try_from(block.instructions.len())
                        .context("LLVM return work count exceeds u32")?
                        .checked_add(1)
                        .context("LLVM return work count overflow")?;
                    ensure!(
                        completed_work <= max_work_units,
                        "LLVM native return requires {completed_work} work units before return; maximum is {max_work_units}"
                    );
                    emit_llvm_runtime_poll(
                        &builder,
                        &context,
                        LlvmRuntimePoll {
                            runtime_context: runtime_context
                                .context("LLVM Runtime context missing for poll")?,
                            poll_callback: poll_callback
                                .context("LLVM Runtime callback missing for poll")?,
                            safepoint_id,
                            completed_work_units: completed_work,
                            will_continue: false,
                            label: format!("{}_return", block.id),
                        },
                    )?;
                    let output = result_pointer.context("LLVM native result slot missing")?;
                    builder.build_store(output, value)?;
                    builder.build_return(Some(&context.i32_type().const_zero()))?;
                } else {
                    builder.build_return(Some(&value))?;
                }
            }
            NativeTerminator::Unreachable { .. } => {
                ensure!(
                    !polling_entry,
                    "LLVM polling-aware native F64 entries cannot contain unreachable CFG blocks"
                );
                builder.build_unreachable()?;
            }
        }
    }
    if let Some(debug_info) = debug_info.as_mut() {
        debug_info.finalize();
    }
    module
        .verify()
        .map_err(|error| anyhow!("LLVM verification failed: {error}"))?;
    if let Some(pipeline) = pass_pipeline {
        let options = PassBuilderOptions::create();
        options.set_verify_each(true);
        options.set_loop_vectorization(true);
        options.set_loop_slp_vectorization(true);
        options.set_loop_unrolling(true);
        let preopt_ir = path.with_extension("preopt.ll");
        module.print_to_file(&preopt_ir).map_err(|error| {
            anyhow!(
                "write pre-optimization LLVM IR {}: {error}",
                preopt_ir.display()
            )
        })?;
        module
            .run_passes(pipeline, &machine, options)
            .map_err(|error| anyhow!("LLVM pass pipeline {pipeline:?} failed: {error}"))?;
        module
            .verify()
            .map_err(|error| anyhow!("LLVM verification after {pipeline:?} failed: {error}"))?;
        let optimized_ir = path.with_extension("optimized.ll");
        module.print_to_file(&optimized_ir).map_err(|error| {
            anyhow!(
                "write optimized LLVM IR {}: {error}",
                optimized_ir.display()
            )
        })?;
    }
    machine
        .write_to_file(&module, FileType::Object, path)
        .map_err(|error| anyhow!("LLVM object emission failed: {error}"))?;
    if emits_debug_metadata {
        ogm69_native_debug_info::patch_llvm_debug_language(path)?;
    }
    Ok(started.elapsed().as_nanos() as u64)
}

fn add_llvm_phi_inputs(
    target: &NativeBlock,
    arguments: &[String],
    predecessor: inkwell::basic_block::BasicBlock,
    values: &HashMap<String, BasicValueEnum>,
    phis: &HashMap<String, PhiValue>,
) -> Result<()> {
    if arguments.len() != target.parameters.len() {
        bail!("LLVM PHI argument count mismatch for {}", target.id);
    }
    for (parameter, argument) in target.parameters.iter().zip(arguments) {
        let value = values
            .get(argument)
            .copied()
            .with_context(|| format!("LLVM PHI input {argument} missing"))?;
        let phi = phis.get(&parameter.id).context("LLVM PHI node missing")?;
        phi.add_incoming(&[(&value, predecessor)]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogma_core_ir::{EffectDefinition, Effects};

    #[test]
    fn compiler_construct_shape_uses_standard_same_constructor_new_target() {
        let allocator = oxc_allocator::Allocator::default();
        let source = ogma_frontend::SourceFile::new(
            "ogm66-construct-probe",
            "memory:///ogm66-construct-probe.js",
            None,
            "function construct(C, value) { return new C(value); }",
        )
        .expect("valid construct source");
        let parsed = ogma_frontend::parse(
            &allocator,
            &source,
            ogma_frontend::ParseRequestOptions::default(),
        )
        .expect("parse construct source");
        let compiled = ogma_compiler::compile(&parsed).expect("compile construct source");
        let construct = compiled
            .functions
            .iter()
            .flat_map(|function| &function.function.blocks)
            .flat_map(|block| &block.instructions)
            .find(|instruction| instruction.op == "js.construct")
            .expect("compiler emits canonical js.construct");
        assert_eq!(construct.operands.len(), 3);
        assert_eq!(construct.operands[0], construct.operands[1]);
        assert!(matches!(
            construct.exception,
            Some(ExceptionFlow::Propagate)
        ));
        let source_function = compiled
            .functions
            .iter()
            .find(|function| function.function.name == "construct")
            .expect("compiler retains the source-level constructor function");
        assert!(
            matches!(
                lower_function(source_function).expect("source function remains valid"),
                LoweringDecision::PortableFallback { .. }
            ),
            "source-level env.store/env.load operations must not be elided when admitting js.construct"
        );
    }

    #[test]
    fn standard_reentrant_construct_lowers_with_one_constructor_root_and_portable_new_target_miss()
    {
        let document =
            load_fixture("benchmarks/backend-codegen/fixtures/ogm66-native-js-construct.json");
        let LoweringDecision::Native { function } =
            lower_function(&document).expect("lower standard new profile")
        else {
            panic!("standard same-constructor new profile should use the Runtime construct ABI");
        };
        let function = *function;
        assert_eq!(function.parameters.len(), 3);
        assert_eq!(function.gc_frame.root_slot_count, 4);
        assert_eq!(function.return_type, NativeType::GcRef);
        assert_eq!(
            function.blocks[0].instructions[0].operation,
            NativeOperation::JsConstruct {
                constructor: "constructor".to_owned(),
                arguments: vec!["numeric".to_owned(), "extra".to_owned()],
            }
        );
        let entry = function
            .gc_frame
            .safepoints
            .iter()
            .find(|map| map.kind == native_gc_liveness::NativeGcSafepointKind::FunctionEntry)
            .expect("constructor entry map");
        assert_eq!(entry.live_values, vec!["constructor", "extra", "numeric"]);

        let mut custom_new_target = document.clone();
        let construct = &mut custom_new_target.function.blocks[0].instructions[0];
        construct.operands[1] = "numeric".to_owned();
        let decision = lower_function(&custom_new_target)
            .expect("unsupported custom newTarget remains a valid portable function");
        assert!(
            matches!(decision, LoweringDecision::PortableFallback { .. }),
            "different constructor/newTarget must retain portable Runtime semantics"
        );
    }

    fn load_fixture(path: &str) -> FunctionDocument {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let raw = fs::read_to_string(manifest.join("../../").join(path)).unwrap();
        ogma_core_ir::parse_and_verify(&raw).unwrap()
    }

    #[test]
    fn dynamic_boxed_lexical_store_does_not_infer_f64_from_store_operand() {
        let document =
            load_fixture("tests/core-ir/fixtures/positive-dynamic-environment-store.json");
        let (facts, binding_types) = analyse_value_facts(&document, false);

        assert_eq!(
            facts.get("number_value").map(|fact| fact.value_type),
            Some(NativeType::F64)
        );
        assert!(!binding_types.contains_key("binding_value"));
        assert!(
            !facts.contains_key("stored_value"),
            "a numeric store operand is not a proof that a Dynamic/Boxed lexical binding is F64"
        );
    }

    #[test]
    fn number_guarded_portable_fallback_reuses_backend_neutral_diagnostics() {
        let document =
            load_fixture("tests/core-ir/fixtures/positive-dynamic-environment-store.json");
        let generic = lower_function(&document).expect("generic lowering succeeds");
        let guarded =
            lower_function_with_number_guard(&document).expect("Number-guarded lowering succeeds");
        let codes = |decision: LoweringDecision| match decision {
            LoweringDecision::PortableFallback { reasons } => reasons
                .into_iter()
                .map(|reason| reason.code)
                .collect::<Vec<_>>(),
            LoweringDecision::Native { .. } => {
                panic!("dynamic lexical store must remain on portable OGMB")
            }
        };

        assert_eq!(
            codes(guarded),
            codes(generic),
            "a guarded profile must not add duplicate or profile-specific diagnostics when both lowerers reject the same function"
        );
    }
    fn folded_constant_document(operation: &str) -> FunctionDocument {
        assert!(matches!(
            operation,
            "js.strict_equal"
                | "js.less_than"
                | "js.greater_than"
                | "js.to_boolean"
                | "js.to_number"
        ));
        let mut document = load_fixture("tests/core-ir/fixtures/positive-ssa-branch.json");
        let mut entry = document.function.blocks[0].clone();
        let template = entry.instructions[0].clone();
        let source = template.source.clone();
        let operand_specs: Vec<(&str, &str, SemanticType, Representation, JsonValue)> =
            if operation == "js.to_number" {
                vec![(
                    "constant_boolean",
                    "constant_boolean_value",
                    SemanticType::Boolean,
                    Representation::I1,
                    JsonValue::Bool(true),
                )]
            } else if operation == "js.to_boolean" {
                vec![(
                    "constant_number",
                    "constant_number_value",
                    SemanticType::Number,
                    Representation::F64,
                    JsonValue::Number(0.into()),
                )]
            } else {
                vec![
                    (
                        "constant_left",
                        "constant_left_value",
                        SemanticType::Number,
                        Representation::F64,
                        JsonValue::Number(2.into()),
                    ),
                    (
                        "constant_right",
                        "constant_right_value",
                        SemanticType::Number,
                        Representation::F64,
                        JsonValue::Number(3.into()),
                    ),
                ]
            };
        let mut instructions = Vec::new();
        let mut operands = Vec::new();
        for (id, value_id, semantic_type, representation, value) in operand_specs {
            let literal = match semantic_type {
                SemanticType::Number => "number",
                SemanticType::Boolean => "boolean",
                _ => unreachable!(),
            };
            let mut constant = template.clone();
            constant.id = id.to_owned();
            constant.op = "js.constant".to_owned();
            constant.operands.clear();
            let result = constant.result.as_mut().unwrap();
            result.id = value_id.to_owned();
            result.semantic_type = semantic_type;
            result.representation = representation;
            constant.attributes = BTreeMap::from([
                ("literal".to_owned(), JsonValue::String(literal.to_owned())),
                ("value".to_owned(), value),
            ]);
            constant.effects = Effects::default();
            constant.effect_in = None;
            constant.effect_out = None;
            constant.exception = None;
            instructions.push(constant);
            operands.push(value_id.to_owned());
        }

        entry
            .parameters
            .push(BlockParameter::Effect(EffectDefinition {
                id: "effect_entry".to_owned(),
                kind: "effect".to_owned(),
            }));
        document.function.effect_entry = Some("effect_entry".to_owned());

        let mut folded = template.clone();
        folded.id = "folded_instruction".to_owned();
        folded.op = operation.to_owned();
        folded.operands = operands;
        folded.attributes.clear();
        let result = folded.result.as_mut().unwrap();
        result.id = "folded_result".to_owned();
        let primary_is_effectful = matches!(
            operation,
            "js.to_number" | "js.less_than" | "js.greater_than"
        );
        if operation == "js.to_number" {
            result.semantic_type = SemanticType::Number;
            result.representation = Representation::F64;
        } else {
            result.semantic_type = SemanticType::Boolean;
            result.representation = Representation::I1;
        }
        if primary_is_effectful {
            folded.effects = Effects {
                may_allocate: true,
                may_gc: true,
                may_throw: true,
                may_suspend: false,
                may_call_host: true,
                may_reenter: true,
                may_mutate_shape: true,
            };
            folded.effect_in = Some("effect_entry".to_owned());
            folded.effect_out = Some("effect_after_fold".to_owned());
            folded.exception = Some(ExceptionFlow::Propagate);
        }
        instructions.push(folded);

        let return_value = if operation == "js.to_number" {
            "folded_result"
        } else {
            let mut convert = template;
            convert.id = "numeric_result_conversion".to_owned();
            convert.op = "js.to_number".to_owned();
            convert.operands = vec!["folded_result".to_owned()];
            convert.attributes.clear();
            let result = convert.result.as_mut().unwrap();
            result.id = "return_value".to_owned();
            result.semantic_type = SemanticType::Number;
            result.representation = Representation::F64;
            convert.effects = Effects {
                may_allocate: true,
                may_gc: true,
                may_throw: true,
                may_suspend: false,
                may_call_host: true,
                may_reenter: true,
                may_mutate_shape: true,
            };
            convert.effect_in = Some(
                if primary_is_effectful {
                    "effect_after_fold"
                } else {
                    "effect_entry"
                }
                .to_owned(),
            );
            convert.effect_out = Some("effect_after_conversion".to_owned());
            convert.exception = Some(ExceptionFlow::Propagate);
            instructions.push(convert);
            "return_value"
        };

        entry.instructions = instructions;
        entry.terminator = Terminator::Return {
            value: Some(return_value.to_owned()),
            source,
        };
        document.function.blocks = vec![entry];
        let serialized = serde_json::to_string(&document).unwrap();
        ogma_core_ir::parse_and_verify(&serialized).unwrap()
    }

    #[test]
    fn representative_branch_document_lowers_to_native_ssa_and_preserves_attributes() {
        let mut document = load_fixture("tests/core-ir/fixtures/positive-ssa-branch.json");
        let mut constant = document.function.blocks[0].instructions[0].clone();
        constant.id = "source_attr_constant".to_owned();
        constant.op = "js.constant".to_owned();
        constant.operands.clear();
        constant.result = Some(ogma_core_ir::ValueDefinition {
            id: "source_attr_value".to_owned(),
            kind: "value".to_owned(),
            semantic_type: SemanticType::Number,
            representation: Representation::F64,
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
        let serialized = serde_json::to_string(&document).unwrap();
        let document = ogma_core_ir::parse_and_verify(&serialized).unwrap();
        let original_attributes = document.function.blocks[0].instructions[0]
            .attributes
            .clone();
        let LoweringDecision::Native { function } = lower_function(&document).unwrap() else {
            panic!("expected native lowering for branch fixture");
        };
        verify_native_function(&function).unwrap();
        let instruction = function.blocks[0]
            .instructions
            .iter()
            .find(|instruction| instruction.id == "cmp")
            .unwrap();
        assert_eq!(instruction.attributes, original_attributes);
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
        assert!(!function.source_map.is_empty());
        assert!(function.inline_operation_count > 0);
    }

    #[test]
    fn proven_number_and_boolean_to_boolean_lower_to_native_scalar_operations() {
        let mut number_document = load_fixture("tests/core-ir/fixtures/positive-ssa-branch.json");
        let number_instruction = &mut number_document.function.blocks[0].instructions[0];
        number_instruction.id = "number_truthiness".to_owned();
        number_instruction.op = "js.to_boolean".to_owned();
        number_instruction.operands = vec!["arg_left".to_owned()];
        number_instruction.attributes.clear();
        let serialized = serde_json::to_string(&number_document).unwrap();
        let number_document = ogma_core_ir::parse_and_verify(&serialized).unwrap();
        let LoweringDecision::Native {
            function: number_function,
        } = lower_function(&number_document).unwrap()
        else {
            panic!("proven Number/F64 ToBoolean must not fall back to portable execution");
        };
        verify_native_function(&number_function).unwrap();
        let number_operation = number_function.blocks[0]
            .instructions
            .iter()
            .find(|item| item.id == "number_truthiness")
            .unwrap();
        assert_eq!(
            number_operation.operation,
            NativeOperation::ToBoolean {
                value: "arg_left".to_owned(),
                input_type: NativeType::F64,
            }
        );

        let mut boolean_document = load_fixture("tests/core-ir/fixtures/positive-ssa-branch.json");
        let entry = &mut boolean_document.function.blocks[0];
        let mut boolean_instruction = entry.instructions[0].clone();
        boolean_instruction.id = "boolean_truthiness".to_owned();
        boolean_instruction.op = "js.to_boolean".to_owned();
        boolean_instruction.operands = vec!["same".to_owned()];
        boolean_instruction.result.as_mut().unwrap().id = "truthy".to_owned();
        boolean_instruction.attributes.clear();
        entry.instructions.push(boolean_instruction);
        match &mut entry.terminator {
            Terminator::Branch { condition, .. } => *condition = "truthy".to_owned(),
            _ => panic!("expected canonical branch terminator"),
        }
        let serialized = serde_json::to_string(&boolean_document).unwrap();
        let boolean_document = ogma_core_ir::parse_and_verify(&serialized).unwrap();
        let LoweringDecision::Native {
            function: boolean_function,
        } = lower_function(&boolean_document).unwrap()
        else {
            panic!("proven Boolean/I1 ToBoolean must not fall back to portable execution");
        };
        verify_native_function(&boolean_function).unwrap();
        let boolean_operation = boolean_function.blocks[0]
            .instructions
            .iter()
            .find(|item| item.id == "boolean_truthiness")
            .unwrap();
        assert_eq!(
            boolean_operation.operation,
            NativeOperation::ToBoolean {
                value: "same".to_owned(),
                input_type: NativeType::I1,
            }
        );
    }

    #[test]
    fn proven_boolean_to_number_and_mixed_primitive_strict_equality_lower_natively() {
        let mut document = load_fixture("tests/core-ir/fixtures/positive-ssa-branch.json");
        let mut entry = document.function.blocks[0].clone();
        let source = entry.instructions[0].source.clone();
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
        to_number.result.as_mut().unwrap().semantic_type = SemanticType::Number;
        to_number.result.as_mut().unwrap().representation = Representation::F64;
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

        entry.instructions = vec![to_boolean, to_number, strict_equal];
        entry.terminator = Terminator::Return {
            value: Some("boolean_number".to_owned()),
            source,
        };
        document.function.blocks = vec![entry];

        let serialized = serde_json::to_string(&document).unwrap();
        let document = ogma_core_ir::parse_and_verify(&serialized).unwrap();
        let LoweringDecision::Native { function } = lower_function(&document).unwrap() else {
            panic!(
                "proven Boolean ToNumber and mixed primitive strict equality must lower natively"
            );
        };
        verify_native_function(&function).unwrap();

        let entry = function
            .blocks
            .iter()
            .find(|block| block.id == "entry")
            .unwrap();
        let to_number = entry
            .instructions
            .iter()
            .find(|item| item.id == "to_number")
            .unwrap();
        assert_eq!(
            to_number.operation,
            NativeOperation::ToNumberBoolean {
                value: "truthy".to_owned(),
            }
        );
        let mixed_equal = entry
            .instructions
            .iter()
            .find(|item| item.id == "mixed_strict_equal")
            .unwrap();
        assert_eq!(
            mixed_equal.operation,
            NativeOperation::Constant {
                constant: NativeConstant::I1 { value: false },
            }
        );
        assert_eq!(to_number.effect_in.as_deref(), Some("e0"));
        assert_eq!(to_number.effect_out.as_deref(), Some("e1"));
        assert!(to_number.exception_flow_elided);
        assert_eq!(
            to_number
                .elided_effects
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec![
                "may_allocate",
                "may_gc",
                "may_throw",
                "may_call_host",
                "may_reenter",
                "may_mutate_shape",
            ]
        );
    }

    fn dynamic_property_access_document(operation: &str) -> FunctionDocument {
        assert!(matches!(operation, "js.get_property" | "js.get_element"));
        let mut document = load_fixture("tests/core-ir/fixtures/positive-dynamic-exception.json");
        let suffix = operation.strip_prefix("js.").unwrap_or(operation);
        document.function.id = format!("fn_{suffix}");
        document.function.name = format!("sample_{suffix}");
        let instruction = document.function.blocks[0]
            .instructions
            .first_mut()
            .unwrap();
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
        let serialized = serde_json::to_string(&document).unwrap();
        ogma_core_ir::parse_and_verify(&serialized).unwrap()
    }

    fn dynamic_numeric_arithmetic_document(operation: &str) -> FunctionDocument {
        assert!(matches!(
            operation,
            "js.add" | "js.subtract" | "js.multiply"
        ));
        let mut document = load_fixture("tests/core-ir/fixtures/positive-dynamic-exception.json");
        let suffix = operation.strip_prefix("js.").unwrap_or(operation);
        document.function.id = format!("fn_dynamic_{suffix}");
        document.function.name = format!("sample_dynamic_{suffix}");
        let return_signature = document.function.return_signature.as_mut().unwrap();
        return_signature.semantic_type = if operation == "js.add" {
            SemanticType::Dynamic
        } else {
            SemanticType::Number
        };
        return_signature.representation = Representation::Boxed;
        let instruction = document.function.blocks[0]
            .instructions
            .first_mut()
            .unwrap();
        instruction.op = operation.to_owned();
        instruction.operands = vec!["lhs".to_owned(), "rhs".to_owned()];
        instruction.result.as_mut().unwrap().semantic_type = if operation == "js.add" {
            SemanticType::Dynamic
        } else {
            SemanticType::Number
        };
        instruction.result.as_mut().unwrap().representation = Representation::Boxed;
        instruction.attributes.clear();
        let return_value = match &mut document.function.blocks[1].parameters[0] {
            BlockParameter::Value(value) => value,
            BlockParameter::Effect(_) => panic!("expected dynamic fixture return value parameter"),
        };
        return_value.semantic_type = if operation == "js.add" {
            SemanticType::Dynamic
        } else {
            SemanticType::Number
        };
        return_value.representation = Representation::Boxed;
        let serialized = serde_json::to_string(&document).unwrap();
        ogma_core_ir::parse_and_verify(&serialized).unwrap()
    }

    fn effectful_numeric_arithmetic_document() -> FunctionDocument {
        let mut document = load_fixture("tests/core-ir/fixtures/positive-ssa-branch.json");
        let function = &mut document.function;
        function.id = "fn_effectful_arithmetic".to_owned();
        function.name = "sample_effectful_subtract_multiply_add".to_owned();
        function.effect_entry = Some("e0".to_owned());

        let mut entry = function.blocks[0].clone();
        let source = entry.instructions[0].source.clone();
        entry
            .parameters
            .push(BlockParameter::Effect(EffectDefinition {
                id: "e0".to_owned(),
                kind: "effect".to_owned(),
            }));

        let mut subtract = entry.instructions[0].clone();
        subtract.id = "subtract".to_owned();
        subtract.op = "js.subtract".to_owned();
        subtract.operands = vec!["arg_left".to_owned(), "arg_right".to_owned()];
        let subtract_result = subtract.result.as_mut().unwrap();
        subtract_result.id = "difference".to_owned();
        subtract_result.semantic_type = SemanticType::Number;
        subtract_result.representation = Representation::F64;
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
        let multiply_result = multiply.result.as_mut().unwrap();
        multiply_result.id = "product".to_owned();
        multiply.effect_in = Some("e1".to_owned());
        multiply.effect_out = Some("e2".to_owned());

        let mut add = multiply.clone();
        add.id = "add".to_owned();
        add.op = "js.add".to_owned();
        add.operands = vec!["product".to_owned(), "arg_left".to_owned()];
        let add_result = add.result.as_mut().unwrap();
        add_result.id = "sum".to_owned();
        add_result.semantic_type = SemanticType::Dynamic;
        add_result.representation = Representation::Boxed;
        add.effect_in = Some("e2".to_owned());
        add.effect_out = Some("e3".to_owned());

        let mut convert_add = add.clone();
        convert_add.id = "convert_add".to_owned();
        convert_add.op = "js.to_number".to_owned();
        convert_add.operands = vec!["sum".to_owned()];
        let convert_result = convert_add.result.as_mut().unwrap();
        convert_result.id = "converted_sum".to_owned();
        convert_result.semantic_type = SemanticType::Number;
        convert_result.representation = Representation::F64;
        convert_add.effect_in = Some("e3".to_owned());
        convert_add.effect_out = Some("e4".to_owned());

        entry.instructions = vec![subtract, multiply, add, convert_add];
        entry.terminator = Terminator::Jump {
            target: "return_block".to_owned(),
            arguments: vec!["converted_sum".to_owned(), "e4".to_owned()],
            source: source.clone(),
        };

        let return_block = BasicBlock {
            id: "return_block".to_owned(),
            parameters: vec![
                BlockParameter::Value(ogma_core_ir::ValueDefinition {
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
                source,
            },
        };

        function.blocks = vec![entry, return_block];
        let serialized = serde_json::to_string(&document).unwrap();
        ogma_core_ir::parse_and_verify(&serialized).unwrap()
    }

    fn effectful_numeric_less_than_document() -> FunctionDocument {
        let mut document = load_fixture("tests/core-ir/fixtures/positive-ssa-branch.json");
        let function = &mut document.function;
        function.id = "fn_effectful_less_than".to_owned();
        function.name = "sample_effectful_less_than".to_owned();
        function.effect_entry = Some("e0".to_owned());

        let entry = function
            .blocks
            .iter_mut()
            .find(|block| block.id == "entry")
            .unwrap();
        entry
            .parameters
            .push(BlockParameter::Effect(EffectDefinition {
                id: "e0".to_owned(),
                kind: "effect".to_owned(),
            }));

        let comparison = entry.instructions.first_mut().unwrap();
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

        if let Terminator::Branch {
            then_edge,
            else_edge,
            ..
        } = &mut entry.terminator
        {
            then_edge.arguments.push("e1".to_owned());
            else_edge.arguments.push("e1".to_owned());
        } else {
            panic!("expected canonical branch terminator");
        }

        for (block_id, effect_id) in [("left_block", "e_left"), ("right_block", "e_right")] {
            let block = function
                .blocks
                .iter_mut()
                .find(|block| block.id == block_id)
                .unwrap();
            block
                .parameters
                .push(BlockParameter::Effect(EffectDefinition {
                    id: effect_id.to_owned(),
                    kind: "effect".to_owned(),
                }));
        }

        let serialized = serde_json::to_string(&document).unwrap();
        ogma_core_ir::parse_and_verify(&serialized).unwrap()
    }

    #[test]
    fn specialized_gc_frame_prunes_only_values_proven_to_be_native_scalars() {
        use native_gc_liveness::{
            NativeGcFramePlan, NativeGcRootTransfer, NativeGcRootValue, NativeGcSafepoint,
            NativeGcSafepointKind,
        };

        let frame = NativeGcFramePlan {
            function_id: 1,
            source_function_id: "fn_specialized_roots".to_owned(),
            root_slot_count: 4,
            roots: vec![
                NativeGcRootValue {
                    value_id: "a_number".to_owned(),
                    slot: 0,
                },
                NativeGcRootValue {
                    value_id: "b_object".to_owned(),
                    slot: 1,
                },
                NativeGcRootValue {
                    value_id: "c_next".to_owned(),
                    slot: 2,
                },
                NativeGcRootValue {
                    value_id: "d_unknown".to_owned(),
                    slot: 3,
                },
            ],
            safepoints: vec![
                NativeGcSafepoint {
                    id: 1,
                    kind: NativeGcSafepointKind::FunctionEntry,
                    block_id: Some("entry".to_owned()),
                    instruction_id: None,
                    edge_target: None,
                    exception_target: None,
                    live_values: vec![
                        "a_number".to_owned(),
                        "b_object".to_owned(),
                        "d_unknown".to_owned(),
                    ],
                    live_slots: vec![0, 1, 3],
                    edge_transfers: Vec::new(),
                    exception_transfers: Vec::new(),
                    requires_exception_handoff: false,
                    requires_continuation_transfer: false,
                },
                NativeGcSafepoint {
                    id: 2,
                    kind: NativeGcSafepointKind::ControlFlowEdge,
                    block_id: Some("entry".to_owned()),
                    instruction_id: None,
                    edge_target: Some("next".to_owned()),
                    exception_target: None,
                    live_values: vec![
                        "a_number".to_owned(),
                        "b_object".to_owned(),
                        "d_unknown".to_owned(),
                    ],
                    live_slots: vec![0, 1, 3],
                    edge_transfers: vec![NativeGcRootTransfer {
                        source_value_id: "b_object".to_owned(),
                        destination_value_id: "c_next".to_owned(),
                        source_slot: 1,
                        destination_slot: 2,
                    }],
                    exception_transfers: Vec::new(),
                    requires_exception_handoff: false,
                    requires_continuation_transfer: false,
                },
                NativeGcSafepoint {
                    id: 3,
                    kind: NativeGcSafepointKind::InstructionBefore,
                    block_id: Some("entry".to_owned()),
                    instruction_id: Some("call".to_owned()),
                    edge_target: None,
                    exception_target: Some("handler".to_owned()),
                    live_values: vec![
                        "a_number".to_owned(),
                        "b_object".to_owned(),
                        "d_unknown".to_owned(),
                    ],
                    live_slots: vec![0, 1, 3],
                    edge_transfers: Vec::new(),
                    exception_transfers: vec![NativeGcRootTransfer {
                        source_value_id: "b_object".to_owned(),
                        destination_value_id: "c_next".to_owned(),
                        source_slot: 1,
                        destination_slot: 2,
                    }],
                    requires_exception_handoff: true,
                    requires_continuation_transfer: false,
                },
                NativeGcSafepoint {
                    id: 4,
                    kind: NativeGcSafepointKind::FrameCleanup,
                    block_id: None,
                    instruction_id: None,
                    edge_target: None,
                    exception_target: None,
                    live_values: Vec::new(),
                    live_slots: Vec::new(),
                    edge_transfers: Vec::new(),
                    exception_transfers: Vec::new(),
                    requires_exception_handoff: false,
                    requires_continuation_transfer: false,
                },
            ],
        };
        frame.validate().expect("initial GC plan is valid");

        let facts = HashMap::from([
            (
                "a_number".to_owned(),
                ValueFact {
                    value_type: NativeType::F64,
                    constant: None,
                },
            ),
            (
                "b_object".to_owned(),
                ValueFact {
                    value_type: NativeType::GcRef,
                    constant: None,
                },
            ),
            (
                "c_next".to_owned(),
                ValueFact {
                    value_type: NativeType::GcRef,
                    constant: None,
                },
            ),
        ]);
        let specialized = specialize_gc_frame_for_native_facts(frame, &facts, None)
            .expect("specialized GC plan remains valid");

        assert_eq!(specialized.root_slot_count, 3);
        assert_eq!(
            specialized
                .roots
                .iter()
                .map(|root| (root.value_id.as_str(), root.slot))
                .collect::<Vec<_>>(),
            vec![("b_object", 0), ("c_next", 1), ("d_unknown", 2)]
        );
        assert_eq!(
            specialized.safepoints[0].live_values,
            vec!["b_object", "d_unknown"]
        );
        assert_eq!(specialized.safepoints[0].live_slots, vec![0, 2]);
        let transfer = &specialized.safepoints[1].edge_transfers[0];
        assert_eq!(transfer.source_slot, 0);
        assert_eq!(transfer.destination_slot, 1);
        assert_eq!(
            specialized.safepoints[1].live_values,
            vec!["b_object", "d_unknown"]
        );
        assert_eq!(specialized.safepoints[1].live_slots, vec![0, 2]);
        let exception_transfer = &specialized.safepoints[2].exception_transfers[0];
        assert_eq!(exception_transfer.source_slot, 0);
        assert_eq!(exception_transfer.destination_slot, 1);
        assert_eq!(specialized.safepoints[2].live_slots, vec![0, 2]);
        specialized
            .validate()
            .expect("specialized maps preserve all managed references");
    }
    #[test]
    fn dynamic_or_boxed_numeric_arithmetic_remains_on_portable_runtime() {
        for operation in ["js.add", "js.subtract", "js.multiply"] {
            let document = dynamic_numeric_arithmetic_document(operation);
            let LoweringDecision::PortableFallback { reasons } = lower_function(&document).unwrap()
            else {
                panic!("{operation} with dynamic/boxed values must remain portable");
            };
            let diagnostic = reasons
                .iter()
                .find(|item| {
                    item.operation.as_deref() == Some(operation)
                        && item.code
                            == if operation == "js.add" {
                                "native.dynamic_add_fallback"
                            } else {
                                "native.numeric_arithmetic_guard_fallback"
                            }
                })
                .expect("numeric arithmetic guard fallback diagnostic is missing");
            assert!(diagnostic.effects.is_some_and(Effects::is_effectful));
            assert_eq!(diagnostic.effect_in.as_deref(), Some("e0"));
            assert_eq!(diagnostic.effect_out.as_deref(), Some("e1"));
            assert!(matches!(
                diagnostic.exception,
                Some(ExceptionFlow::Edge { .. })
            ));
            assert!(diagnostic.source.is_some());
        }
    }

    #[test]
    fn proven_numeric_add_subtract_and_multiply_lower_with_effect_and_exception_proofs() {
        let document = effectful_numeric_arithmetic_document();
        let original = document.clone();
        let LoweringDecision::Native { function } = lower_function(&document).unwrap() else {
            panic!("proven Number/F64 add, subtract and multiply should lower natively");
        };

        assert_eq!(document, original);
        assert_eq!(function.elided_effect_operation_count, 4);
        assert_eq!(function.effect_entry.as_deref(), Some("e0"));
        let entry = function
            .blocks
            .iter()
            .find(|block| block.id == "entry")
            .unwrap();
        assert_eq!(entry.effect_parameters, vec!["e0".to_owned()]);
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
        let add = entry
            .instructions
            .iter()
            .find(|item| item.id == "add")
            .unwrap();
        let convert_add = entry
            .instructions
            .iter()
            .find(|item| item.id == "convert_add")
            .unwrap();
        let original_add = document.function.blocks[0]
            .instructions
            .iter()
            .find(|item| item.id == "add")
            .unwrap();
        assert_eq!(
            original_add.result.as_ref().unwrap().semantic_type,
            SemanticType::Dynamic
        );
        assert_eq!(
            original_add.result.as_ref().unwrap().representation,
            Representation::Boxed
        );

        assert_eq!(subtract.core_ir_operation, "js.subtract");
        assert_eq!(
            subtract.operation,
            NativeOperation::Arithmetic {
                arithmetic: NativeArithmetic::Subtract,
                left: "arg_left".to_owned(),
                right: "arg_right".to_owned(),
            }
        );
        assert_eq!(subtract.result_type, NativeType::F64);
        assert_eq!(subtract.effect_in.as_deref(), Some("e0"));
        assert_eq!(subtract.effect_out.as_deref(), Some("e1"));
        assert_eq!(subtract.exception, Some(ExceptionFlow::Propagate));
        assert!(subtract.exception_flow_elided);

        assert_eq!(multiply.core_ir_operation, "js.multiply");
        assert_eq!(
            multiply.operation,
            NativeOperation::Arithmetic {
                arithmetic: NativeArithmetic::Multiply,
                left: "difference".to_owned(),
                right: "arg_right".to_owned(),
            }
        );
        assert_eq!(multiply.result_type, NativeType::F64);
        assert_eq!(multiply.effect_in.as_deref(), Some("e1"));
        assert_eq!(multiply.effect_out.as_deref(), Some("e2"));
        assert_eq!(multiply.exception, Some(ExceptionFlow::Propagate));
        assert!(multiply.exception_flow_elided);

        assert_eq!(add.core_ir_operation, "js.add");
        assert_eq!(
            add.operation,
            NativeOperation::Arithmetic {
                arithmetic: NativeArithmetic::Add,
                left: "product".to_owned(),
                right: "arg_left".to_owned(),
            }
        );
        assert_eq!(add.result_type, NativeType::F64);
        assert_eq!(add.effect_in.as_deref(), Some("e2"));
        assert_eq!(add.effect_out.as_deref(), Some("e3"));
        assert_eq!(add.exception, Some(ExceptionFlow::Propagate));
        assert!(add.exception_flow_elided);

        assert_eq!(convert_add.core_ir_operation, "js.to_number");
        assert_eq!(
            convert_add.operation,
            NativeOperation::Copy {
                value: "sum".to_owned(),
            }
        );
        assert_eq!(convert_add.result_type, NativeType::F64);
        assert_eq!(convert_add.effect_in.as_deref(), Some("e3"));
        assert_eq!(convert_add.effect_out.as_deref(), Some("e4"));
        assert_eq!(convert_add.exception, Some(ExceptionFlow::Propagate));
        assert!(convert_add.exception_flow_elided);

        let NativeTerminator::Jump {
            effect_arguments, ..
        } = &entry.terminator
        else {
            panic!("numeric arithmetic result must forward its effect token to the return block");
        };
        assert_eq!(effect_arguments, &vec!["e4".to_owned()]);
        assert!(function.optimizations.iter().any(|item| {
            item.instruction_id == "add"
                && item.operation == "js.add"
                && item.proof.contains("Number/F64")
        }));
        assert!(function.optimizations.iter().any(|item| {
            item.instruction_id == "subtract"
                && item.operation == "js.subtract"
                && item.proof.contains("Number/F64")
        }));
        assert!(function.optimizations.iter().any(|item| {
            item.instruction_id == "multiply"
                && item.operation == "js.multiply"
                && item.proof.contains("Number/F64")
        }));
        verify_native_function(&function).unwrap();
    }

    #[test]
    fn native_verifier_rejects_arithmetic_effect_elision_without_operation_specific_proof() {
        let document = effectful_numeric_arithmetic_document();
        let LoweringDecision::Native { mut function } = lower_function(&document).unwrap() else {
            panic!("expected proven numeric arithmetic to lower natively");
        };
        function
            .optimizations
            .retain(|item| item.instruction_id != "multiply");
        assert!(verify_native_function(&function).is_err());
    }

    #[test]
    fn native_verifier_rejects_folded_constants_that_do_not_match_source_values() {
        let cases = [
            ("js.strict_equal", NativeConstant::I1 { value: true }),
            ("js.less_than", NativeConstant::I1 { value: false }),
            ("js.greater_than", NativeConstant::I1 { value: true }),
            ("js.to_boolean", NativeConstant::I1 { value: true }),
            ("js.to_number", NativeConstant::f64(0.0)),
        ];
        for (operation, forged_constant) in cases {
            let document = folded_constant_document(operation);
            let LoweringDecision::Native { mut function } = lower_function(&document).unwrap()
            else {
                panic!("{operation} over source constants should lower natively");
            };
            verify_native_function(&function).unwrap();
            let folded = function
                .blocks
                .iter_mut()
                .flat_map(|block| &mut block.instructions)
                .find(|instruction| instruction.id == "folded_instruction")
                .expect("folded instruction is missing");
            assert!(matches!(
                &folded.operation,
                NativeOperation::Constant { .. }
            ));
            folded.operation = NativeOperation::Constant {
                constant: forged_constant,
            };
            assert!(
                verify_native_function(&function).is_err(),
                "native verifier accepted a forged folded result for {operation}"
            );
        }
    }

    #[test]
    fn native_verifier_rejects_a_constant_that_disagrees_with_source_attributes() {
        let mut document = load_fixture("tests/core-ir/fixtures/positive-ssa-branch.json");
        let mut entry = document.function.blocks[0].clone();
        let mut constant = entry.instructions[0].clone();
        let source = constant.source.clone();
        constant.id = "source_constant".to_owned();
        constant.op = "js.constant".to_owned();
        constant.operands.clear();
        let result = constant.result.as_mut().unwrap();
        result.id = "source_constant_value".to_owned();
        result.semantic_type = SemanticType::Number;
        result.representation = Representation::F64;
        constant.attributes = BTreeMap::from([
            ("literal".to_owned(), JsonValue::String("number".to_owned())),
            ("value".to_owned(), JsonValue::Number(42.into())),
        ]);
        constant.effects = Effects::default();
        constant.effect_in = None;
        constant.effect_out = None;
        constant.exception = None;
        entry.instructions = vec![constant];
        entry.terminator = Terminator::Return {
            value: Some("source_constant_value".to_owned()),
            source,
        };
        document.function.blocks = vec![entry];
        document.function.environment.bindings.retain(|binding| {
            document
                .function
                .parameters
                .iter()
                .any(|parameter| parameter.binding == binding.id)
        });
        let serialized = serde_json::to_string(&document).unwrap();
        let document = ogma_core_ir::parse_and_verify(&serialized).unwrap();
        let LoweringDecision::Native { mut function } = lower_function(&document).unwrap() else {
            panic!("source numeric constant should lower natively");
        };
        verify_native_function(&function).unwrap();
        let native_constant = &mut function.blocks[0].instructions[0];
        native_constant
            .attributes
            .insert("value".to_owned(), JsonValue::Number(43.into()));
        assert!(verify_native_function(&function).is_err());
    }

    #[test]
    fn native_verifier_rejects_a_comparison_mapped_from_the_wrong_core_ir_operation() {
        let document = load_fixture("tests/core-ir/fixtures/positive-ssa-branch.json");
        let LoweringDecision::Native { mut function } = lower_function(&document).unwrap() else {
            panic!("expected the canonical branch fixture to lower natively");
        };
        let comparison = function
            .blocks
            .iter_mut()
            .flat_map(|block| &mut block.instructions)
            .find(|instruction| matches!(&instruction.operation, NativeOperation::Compare { .. }))
            .expect("native comparison is missing");
        comparison.core_ir_operation = "js.less_than".to_owned();
        assert!(verify_native_function(&function).is_err());
    }

    #[test]
    fn native_verifier_rejects_a_constant_mapped_from_an_unsupported_core_ir_operation() {
        let mut document = load_fixture("tests/core-ir/fixtures/positive-ssa-branch.json");
        let mut constant = document.function.blocks[0].instructions[0].clone();
        constant.id = "verifier_constant".to_owned();
        constant.op = "js.constant".to_owned();
        constant.operands.clear();
        let result = constant.result.as_mut().unwrap();
        result.id = "verifier_constant_value".to_owned();
        result.semantic_type = SemanticType::Number;
        result.representation = Representation::F64;
        constant.attributes = BTreeMap::from([
            ("literal".to_owned(), JsonValue::String("number".to_owned())),
            ("value".to_owned(), JsonValue::Number(42.into())),
        ]);
        constant.effects = Effects::default();
        constant.effect_in = None;
        constant.effect_out = None;
        constant.exception = None;
        document.function.blocks[0].instructions.push(constant);
        let serialized = serde_json::to_string(&document).unwrap();
        let document = ogma_core_ir::parse_and_verify(&serialized).unwrap();
        let LoweringDecision::Native { mut function } = lower_function(&document).unwrap() else {
            panic!("expected the verified numeric constant to lower natively");
        };
        let constant = function
            .blocks
            .iter_mut()
            .flat_map(|block| &mut block.instructions)
            .find(|instruction| instruction.id == "verifier_constant")
            .expect("native constant is missing");
        constant.core_ir_operation = "js.copy".to_owned();
        assert!(verify_native_function(&function).is_err());
    }

    #[test]
    fn native_verifier_rejects_a_copy_mapped_from_an_unrelated_core_ir_operation() {
        let document = load_fixture("tests/core-ir/fixtures/positive-loop-carried-values.json");
        let LoweringDecision::Native { mut function } = lower_function(&document).unwrap() else {
            panic!("expected the canonical Number/F64 loop fixture to lower natively");
        };
        let copy = function
            .blocks
            .iter_mut()
            .flat_map(|block| &mut block.instructions)
            .find(|instruction| matches!(&instruction.operation, NativeOperation::Copy { .. }))
            .expect("Number/F64 ToNumber identity copy is missing");
        copy.core_ir_operation = "js.to_boolean".to_owned();
        assert!(verify_native_function(&function).is_err());
    }

    #[test]
    fn proven_numeric_relational_operation_elides_only_unreachable_effects() {
        let document = effectful_numeric_less_than_document();
        let original = document.clone();
        let LoweringDecision::Native { function } = lower_function(&document).unwrap() else {
            panic!("proven Number/F64 relational operation should lower natively");
        };

        assert_eq!(document, original);
        assert_eq!(function.elided_effect_operation_count, 1);
        assert_eq!(function.effect_entry.as_deref(), Some("e0"));
        let entry = function
            .blocks
            .iter()
            .find(|block| block.id == "entry")
            .unwrap();
        assert_eq!(entry.effect_parameters, vec!["e0"]);
        let comparison = entry
            .instructions
            .iter()
            .find(|item| item.id == "cmp")
            .unwrap();
        assert_eq!(comparison.core_ir_operation, "js.less_than");
        assert_eq!(comparison.effect_in.as_deref(), Some("e0"));
        assert_eq!(comparison.effect_out.as_deref(), Some("e1"));
        assert_eq!(comparison.exception, Some(ExceptionFlow::Propagate));
        assert!(comparison.exception_flow_elided);
        assert_eq!(
            comparison.elided_effects,
            vec![
                "may_allocate",
                "may_gc",
                "may_throw",
                "may_call_host",
                "may_reenter",
                "may_mutate_shape",
            ]
        );
        let NativeTerminator::Branch {
            then_effect_arguments,
            else_effect_arguments,
            ..
        } = &entry.terminator
        else {
            panic!("effect-token comparison should preserve its branch");
        };
        assert_eq!(then_effect_arguments, &vec!["e1".to_owned()]);
        assert_eq!(else_effect_arguments, &vec!["e1".to_owned()]);
        let optimization = function
            .optimizations
            .iter()
            .find(|item| item.operation == "js.less_than")
            .expect("effect-elision optimization proof is missing");
        assert!(optimization.proof.contains("Number/F64"));
        assert!(!function.source_map.is_empty());
        assert!(function.source_map.iter().any(|item| item.id == "cmp"));
        verify_native_function(&function).unwrap();
    }

    #[test]
    fn native_verifier_rejects_non_dominating_effect_tokens() {
        let document = effectful_numeric_less_than_document();
        let LoweringDecision::Native { mut function } = lower_function(&document).unwrap() else {
            panic!("expected effect-proven numeric comparison to lower natively");
        };
        let instruction = function
            .blocks
            .iter_mut()
            .flat_map(|block| &mut block.instructions)
            .find(|item| item.id == "cmp")
            .unwrap();
        instruction.effect_in = Some("e_left".to_owned());
        assert!(verify_native_function(&function).is_err());
    }

    #[test]
    fn native_verifier_rejects_skipping_a_dominating_effect_token() {
        let document = effectful_numeric_arithmetic_document();
        let LoweringDecision::Native { mut function } = lower_function(&document).unwrap() else {
            panic!("expected proven numeric arithmetic to lower natively");
        };
        let multiply = function
            .blocks
            .iter_mut()
            .flat_map(|block| &mut block.instructions)
            .find(|item| item.id == "multiply")
            .unwrap();

        // e0 still dominates this operation, but the previous operation has
        // already advanced the chain to e1. Dominance alone is not sufficient.
        multiply.effect_in = Some("e0".to_owned());
        assert!(verify_native_function(&function).is_err());
    }

    #[test]
    fn native_verifier_rejects_branch_edges_that_skip_the_current_effect_token() {
        let document = effectful_numeric_less_than_document();
        let LoweringDecision::Native { mut function } = lower_function(&document).unwrap() else {
            panic!("expected effect-proven numeric comparison to lower natively");
        };
        let entry = function
            .blocks
            .iter_mut()
            .find(|block| block.id == "entry")
            .unwrap();
        let NativeTerminator::Branch {
            then_effect_arguments,
            ..
        } = &mut entry.terminator
        else {
            panic!("expected a conditional branch");
        };

        // The entry token e0 dominates the branch, but cmp has advanced the
        // chain to e1 and both successors must receive e1.
        *then_effect_arguments = vec!["e0".to_owned()];
        assert!(verify_native_function(&function).is_err());
    }

    #[test]
    fn native_verifier_rejects_effect_tokens_on_pure_instructions() {
        let document = load_fixture("tests/core-ir/fixtures/positive-ssa-branch.json");
        let LoweringDecision::Native { mut function } = lower_function(&document).unwrap() else {
            panic!("expected the pure branch fixture to lower natively");
        };
        let first = function.blocks[0].instructions.first_mut().unwrap();
        first.effect_in = Some("invented".to_owned());
        assert!(verify_native_function(&function).is_err());
    }

    #[test]
    fn native_verifier_rejects_effect_elision_without_exact_original_summary() {
        let document = effectful_numeric_less_than_document();
        let LoweringDecision::Native { mut function } = lower_function(&document).unwrap() else {
            panic!("expected effect-proven numeric comparison to lower natively");
        };
        let instruction = function
            .blocks
            .iter_mut()
            .flat_map(|block| &mut block.instructions)
            .find(|item| item.id == "cmp")
            .unwrap();
        instruction.elided_effects.pop();
        assert!(verify_native_function(&function).is_err());
    }

    #[test]
    fn dynamic_property_and_element_reads_fail_closed_with_original_metadata() {
        for operation in ["js.get_property", "js.get_element"] {
            let document = dynamic_property_access_document(operation);
            let LoweringDecision::PortableFallback { reasons } = lower_function(&document).unwrap()
            else {
                panic!("{operation} must remain on the portable Runtime path without shape guards");
            };
            let diagnostic = reasons
                .iter()
                .find(|item| item.operation.as_deref() == Some(operation))
                .expect("dynamic read fallback diagnostic is missing");
            if operation == "js.get_property" {
                assert_eq!(
                    diagnostic.attributes.as_ref().unwrap()["key"],
                    JsonValue::String("label".to_owned())
                );
            } else {
                assert!(diagnostic.attributes.as_ref().unwrap().is_empty());
            }
            assert!(diagnostic.effects.is_some_and(Effects::is_effectful));
            assert!(diagnostic.effect_in.is_some());
            assert!(diagnostic.effect_out.is_some());
            assert!(matches!(
                diagnostic.exception,
                Some(ExceptionFlow::Edge { .. })
            ));
        }
    }

    #[test]
    fn static_named_property_read_lowers_only_for_a_proven_object_reference() {
        let source = include_str!("../fixtures/ogm65-native-gc-property-read.json");
        let document = ogma_core_ir::parse_and_verify(source)
            .expect("static named-property Core IR fixture must verify");
        let decision = lower_function(&document).expect("lower static named-property read");
        let LoweringDecision::Native { function } = decision else {
            panic!("proven ObjectRef static property read should use the Runtime helper profile");
        };
        let read = &function.blocks[0].instructions[0];
        assert_eq!(read.core_ir_operation, "js.get_property");
        assert_eq!(
            read.operation,
            NativeOperation::GetProperty {
                object: "arg".to_owned(),
                key: "score".to_owned(),
                receiver_kind: NativeObjectKind::Object,
            }
        );
        assert!(read.effects.may_allocate && read.effects.may_gc && read.effects.may_throw);
        assert!(
            read.effects.may_call_host && read.effects.may_reenter && read.effects.may_mutate_shape
        );
        assert!(!read.effects.may_suspend);
        assert_eq!(read.effect_in.as_deref(), Some("e0"));
        assert_eq!(read.effect_out.as_deref(), Some("e1"));
        assert_eq!(read.exception, Some(ExceptionFlow::Propagate));
        assert!(read.elided_effects.is_empty());
        assert!(!read.exception_flow_elided);
        assert_eq!(function.gc_frame.root_slot_count, 2);
        assert_eq!(
            function
                .gc_frame
                .safepoints
                .iter()
                .map(|map| map.live_slots.clone())
                .collect::<Vec<_>>(),
            vec![vec![0], vec![0], vec![1], vec![1], vec![]]
        );
        verify_native_function(&function)
            .expect("verify named-property native Runtime-helper plan");
    }

    #[test]
    fn static_named_property_write_lowers_only_for_a_proven_object_and_boxed_value() {
        let source = include_str!("../fixtures/ogm65-native-gc-property-write.json");
        let document = ogma_core_ir::parse_and_verify(source)
            .expect("static named-property write fixture must verify");
        let decision = lower_function(&document).expect("lower static named-property write");
        let LoweringDecision::Native { function } = decision else {
            panic!("proven ObjectRef static property write should use the Runtime helper profile");
        };
        let write = &function.blocks[0].instructions[0];
        assert_eq!(write.core_ir_operation, "js.set_property");
        assert_eq!(
            write.operation,
            NativeOperation::SetProperty {
                object: "arg".to_owned(),
                value: "assigned".to_owned(),
                key: "score".to_owned(),
                receiver_kind: NativeObjectKind::Object,
            }
        );
        assert!(write.effects.may_allocate && write.effects.may_gc && write.effects.may_throw);
        assert!(
            write.effects.may_call_host
                && write.effects.may_reenter
                && write.effects.may_mutate_shape
        );
        assert!(!write.effects.may_suspend);
        assert_eq!(write.operands, vec!["arg", "assigned"]);
        assert_eq!(write.effect_in.as_deref(), Some("e0"));
        assert_eq!(write.effect_out.as_deref(), Some("e1"));
        assert_eq!(write.exception, Some(ExceptionFlow::Propagate));
        assert!(write.elided_effects.is_empty());
        assert!(!write.exception_flow_elided);
        assert_eq!(function.gc_frame.root_slot_count, 3);
        assert_eq!(
            function
                .gc_frame
                .safepoints
                .iter()
                .map(|map| map.live_slots.clone())
                .collect::<Vec<_>>(),
            vec![vec![0, 1], vec![0, 1], vec![2], vec![2], vec![]]
        );
        verify_native_function(&function).expect("verify named-property write Runtime-helper plan");
    }

    #[test]
    fn dynamic_or_unproven_named_property_write_receivers_remain_portable() {
        let source = include_str!("../fixtures/ogm65-native-gc-property-write.json");
        let mut document = ogma_core_ir::parse_and_verify(source)
            .expect("static property-write fixture must verify");
        document.function.parameters[0].semantic_type = SemanticType::Dynamic;
        document.function.parameters[0].representation = Representation::Boxed;
        let binding = document
            .function
            .environment
            .bindings
            .iter_mut()
            .find(|binding| binding.id == "bind_arg")
            .expect("receiver binding must exist");
        binding.semantic_type = SemanticType::Dynamic;
        binding.representation = Representation::Boxed;
        let serialized = serde_json::to_string(&document).unwrap();
        let document = ogma_core_ir::parse_and_verify(&serialized).unwrap();
        let LoweringDecision::PortableFallback { reasons } =
            lower_function(&document).expect("analyze dynamic property-write receiver")
        else {
            panic!("unproven boxed receiver must remain on the portable Runtime path");
        };
        assert!(reasons.iter().any(|reason| {
            reason.code == "native.property_write_guard_fallback"
                && reason.operation.as_deref() == Some("js.set_property")
                && reason.attributes.as_ref().is_some_and(|attributes| {
                    attributes.get("key").and_then(JsonValue::as_str) == Some("score")
                })
        }));
    }

    #[test]
    fn array_and_function_generic_object_refs_are_valid_property_receivers() {
        let source = include_str!("../fixtures/ogm65-native-gc-property-read.json");
        for semantic_type in [SemanticType::Array, SemanticType::Function] {
            let mut document = ogma_core_ir::parse_and_verify(source)
                .expect("static property-read fixture must verify");
            document.function.parameters[0].semantic_type = semantic_type;
            document.function.parameters[0].representation = Representation::ObjectRef;
            let parameter_binding_id = document.function.parameters[0].binding.clone();
            let parameter_binding = document
                .function
                .environment
                .bindings
                .iter_mut()
                .find(|binding| binding.id == parameter_binding_id)
                .expect("parameter lexical binding must exist");
            parameter_binding.semantic_type = semantic_type;
            parameter_binding.representation = Representation::ObjectRef;
            let serialized =
                serde_json::to_string(&document).expect("serialize generic ObjectRef variant");
            let document = ogma_core_ir::parse_and_verify(&serialized)
                .expect("generic Array/Function ObjectRef remains valid Core IR");

            let LoweringDecision::Native { function } =
                lower_function(&document).expect("lower generic ObjectRef property read")
            else {
                panic!("{semantic_type:?} ObjectRef must remain an eligible object receiver");
            };
            assert!(matches!(
                function.blocks[0].instructions[0].operation,
                NativeOperation::GetProperty {
                    receiver_kind: NativeObjectKind::Object,
                    ..
                }
            ));
        }
    }

    #[test]
    fn dynamic_or_unproven_named_property_receivers_remain_portable() {
        let document = dynamic_property_access_document("js.get_property");
        let LoweringDecision::PortableFallback { reasons } =
            lower_function(&document).expect("analyze dynamic named property read")
        else {
            panic!("dynamic boxed receiver must remain on the portable Runtime path");
        };
        assert!(reasons.iter().any(|reason| {
            reason.code == "native.object_shape_guard_fallback"
                && reason.operation.as_deref() == Some("js.get_property")
        }));
    }

    #[test]
    fn oversized_static_property_keys_remain_portable() {
        let mut document = ogma_core_ir::parse_and_verify(include_str!(
            "../fixtures/ogm65-native-gc-property-read.json"
        ))
        .expect("property-read fixture must verify");
        document.function.blocks[0].instructions[0]
            .attributes
            .insert(
                "key".to_owned(),
                JsonValue::String("x".repeat(MAX_C_PROPERTY_KEY_BYTES + 1)),
            );
        let serialized = serde_json::to_string(&document).unwrap();
        let document = ogma_core_ir::parse_and_verify(&serialized)
            .expect("Core IR allows the static key; native lowering enforces the ABI bound");
        let LoweringDecision::PortableFallback { reasons } =
            lower_function(&document).expect("analyze oversized static key")
        else {
            panic!("oversized property key must fail closed");
        };
        assert!(reasons.iter().any(|reason| {
            reason.code == "native.object_shape_guard_fallback"
                && reason.operation.as_deref() == Some("js.get_property")
        }));
    }

    #[test]
    fn portable_fallback_diagnostics_preserve_original_effects_and_exception_flow() {
        let document = dynamic_numeric_arithmetic_document("js.add");
        let LoweringDecision::PortableFallback { reasons } = lower_function(&document).unwrap()
        else {
            panic!("dynamic generic addition must remain on portable OGMB");
        };
        let addition = reasons
            .iter()
            .find(|item| item.operation.as_deref() == Some("js.add"))
            .expect("generic addition fallback diagnostic is missing");
        assert!(addition.effects.is_some_and(Effects::is_effectful));
        assert!(addition.effect_in.is_some());
        assert!(addition.effect_out.is_some());
        assert!(matches!(
            addition.exception.as_ref(),
            Some(ExceptionFlow::Edge { target, arguments })
                if target == "handler" && arguments == &vec!["e1".to_owned()]
        ));
    }

    #[test]
    fn verified_reentrant_js_call_lowers_only_through_the_shared_runtime_boundary() {
        let document =
            load_fixture("benchmarks/backend-codegen/fixtures/ogm66-native-js-call.json");
        let decision = lower_function(&document).expect("lower narrow Core IR js.call");
        let LoweringDecision::Native { function } = decision else {
            panic!("narrow Runtime-backed js.call should have an explicit native boundary plan");
        };
        let function = *function;
        assert_eq!(function.parameters.len(), 4);
        assert!(
            function
                .parameters
                .iter()
                .all(|parameter| parameter.value_type == NativeType::GcRef)
        );
        assert_eq!(function.return_type, NativeType::GcRef);
        assert_eq!(function.gc_frame.root_slot_count, 5);
        let instruction = &function.blocks[0].instructions[0];
        assert_eq!(instruction.core_ir_operation, "js.call");
        assert_eq!(
            instruction.operation,
            NativeOperation::JsCall {
                callee: "callee".to_owned(),
                this_value: "receiver".to_owned(),
                arguments: vec!["numeric".to_owned(), "extra".to_owned()],
            }
        );
        assert!(instruction.elided_effects.is_empty());
        assert!(!instruction.exception_flow_elided);
        let entry = function
            .gc_frame
            .safepoints
            .iter()
            .find(|map| map.kind == native_gc_liveness::NativeGcSafepointKind::FunctionEntry)
            .expect("entry root map");
        let before = function
            .gc_frame
            .safepoints
            .iter()
            .find(|map| {
                map.kind == native_gc_liveness::NativeGcSafepointKind::InstructionBefore
                    && map.instruction_id.as_deref() == Some("invoke_dynamic")
            })
            .expect("pre-call root map");
        let after = function
            .gc_frame
            .safepoints
            .iter()
            .find(|map| {
                map.kind == native_gc_liveness::NativeGcSafepointKind::InstructionAfter
                    && map.instruction_id.as_deref() == Some("invoke_dynamic")
            })
            .expect("post-call result root map");
        let returned = function
            .gc_frame
            .safepoints
            .iter()
            .find(|map| map.kind == native_gc_liveness::NativeGcSafepointKind::FunctionReturn)
            .expect("return root map");
        let cleanup = function
            .gc_frame
            .safepoints
            .iter()
            .find(|map| map.kind == native_gc_liveness::NativeGcSafepointKind::FrameCleanup)
            .expect("cleanup root map");
        assert_eq!(
            entry.live_values,
            vec!["callee", "extra", "numeric", "receiver"]
        );
        assert_eq!(before.live_values, entry.live_values);
        assert_eq!(after.live_values, vec!["call_result"]);
        assert_eq!(returned.live_values, vec!["call_result"]);
        assert!(cleanup.live_values.is_empty());
        verify_native_function(&function).expect("native call boundary plan passes verifier");
    }

    #[test]
    fn dynamic_calls_closures_host_and_exceptions_fail_closed_to_portable() {
        for path in [
            "tests/core-ir/fixtures/positive-dynamic-exception.json",
            "tests/core-ir/fixtures/positive-call-boundary.json",
            "tests/core-ir/fixtures/positive-host-call.json",
            "tests/core-ir/fixtures/positive-closure-source.json",
            "tests/core-ir/fixtures/positive-dynamic-environment-store.json",
            "tests/core-ir/fixtures/positive-promise-operations.json",
            "tests/core-ir/fixtures/positive-async-suspension.json",
        ] {
            let document = load_fixture(path);
            let decision = lower_function(&document).unwrap();
            assert!(
                matches!(decision, LoweringDecision::PortableFallback { .. }),
                "{path} must remain on portable OGMB"
            );
        }
    }

    #[test]
    fn static_reentrant_host_call_lowers_to_collision_checked_native_capability_plan() {
        let document =
            load_fixture("benchmarks/backend-codegen/fixtures/ogm66-native-host-call.json");
        let function = match lower_function(&document).unwrap() {
            LoweringDecision::Native { function } => *function,
            LoweringDecision::PortableFallback { reasons } => {
                panic!("bounded static host.call profile unexpectedly fell back: {reasons:?}")
            }
        };
        assert_eq!(function.blocks.len(), 1);
        assert_eq!(function.blocks[0].instructions.len(), 1);
        let instruction = &function.blocks[0].instructions[0];
        assert_eq!(instruction.core_ir_operation, "host.call");
        let NativeOperation::HostCall {
            capability,
            capability_identity,
            arguments,
        } = &instruction.operation
        else {
            panic!("static host.call did not lower to NativeOperation::HostCall")
        };
        assert_eq!(capability, "native.host.echo");
        assert_eq!(
            *capability_identity,
            ogma_embedding::stable_host_capability_identity("native.host.echo")
        );
        assert_eq!(arguments, &["arg".to_owned()]);
        assert_eq!(instruction.result_type, NativeType::GcRef);
        assert!(instruction.effects.may_call_host);
        assert!(instruction.effects.may_reenter);
        assert!(instruction.effects.may_allocate);
        assert!(instruction.effects.may_gc);
        assert!(instruction.effects.may_throw);
        assert!(!instruction.effects.may_suspend);
        assert!(matches!(
            instruction.exception,
            Some(ExceptionFlow::Propagate)
        ));
        verify_native_function(&function)
            .expect("host-call native plan passes structural verification");
    }

    #[test]
    fn fallback_preflight_reports_each_unsupported_operation_with_original_contract_metadata() {
        let cases: &[(&str, &[(&str, &str)])] = &[
            (
                "tests/core-ir/fixtures/positive-dynamic-exception.json",
                &[
                    ("js.add", "native.dynamic_add_fallback"),
                    ("js.throw", "native.throw_completion_fallback"),
                ],
            ),
            (
                "tests/core-ir/fixtures/positive-call-boundary.json",
                &[
                    ("js.add", "native.dynamic_add_fallback"),
                    ("js.call", "native.call_boundary_fallback"),
                ],
            ),
            (
                "tests/core-ir/fixtures/positive-host-call.json",
                &[("host.call", "native.host_call_fallback")],
            ),
            (
                "tests/core-ir/fixtures/positive-closure-source.json",
                &[
                    ("closure.create", "native.closure_create_fallback"),
                    ("env.load", "native.lexical_environment_fallback"),
                    ("env.store", "native.lexical_environment_fallback"),
                ],
            ),
            (
                "tests/core-ir/fixtures/positive-dynamic-environment-store.json",
                &[("env.store", "native.lexical_environment_fallback")],
            ),
            (
                "tests/core-ir/fixtures/positive-promise-operations.json",
                &[
                    ("js.promise_resolve", "native.promise_fallback"),
                    ("js.promise_reject", "native.promise_fallback"),
                    ("js.promise_then", "native.promise_fallback"),
                ],
            ),
            (
                "tests/core-ir/fixtures/positive-async-suspension.json",
                &[("async.await", "native.suspension_fallback")],
            ),
        ];

        for (path, expected_diagnostics) in cases {
            let document = load_fixture(path);
            let LoweringDecision::PortableFallback { reasons } = lower_function(&document).unwrap()
            else {
                panic!("{path} must remain on the portable interpreter");
            };

            for (operation, expected_code) in *expected_diagnostics {
                let instruction = document
                    .function
                    .blocks
                    .iter()
                    .flat_map(|block| &block.instructions)
                    .find(|instruction| instruction.op == *operation)
                    .unwrap_or_else(|| panic!("{path} is missing {operation}"));
                let diagnostic = reasons
                    .iter()
                    .find(|reason| {
                        reason.instruction_id.as_deref() == Some(instruction.id.as_str())
                    })
                    .unwrap_or_else(|| {
                        panic!("{path} has no operation-scoped {operation} diagnostic")
                    });

                assert_eq!(diagnostic.code, *expected_code, "{path}/{operation}");
                assert_eq!(diagnostic.operation.as_deref(), Some(*operation));
                assert_eq!(
                    diagnostic.attributes.as_ref(),
                    Some(&instruction.attributes)
                );
                assert_eq!(diagnostic.source.as_ref(), Some(&instruction.source));
                assert_eq!(diagnostic.effects, Some(instruction.effects));
                assert_eq!(diagnostic.effect_in, instruction.effect_in);
                assert_eq!(diagnostic.effect_out, instruction.effect_out);
                assert_eq!(diagnostic.exception, instruction.exception);
            }
        }
    }

    #[test]
    fn native_verifier_rejects_undefined_ssa_values() {
        let document = load_fixture("tests/core-ir/fixtures/positive-ssa-branch.json");
        let LoweringDecision::Native { mut function } = lower_function(&document).unwrap() else {
            panic!("expected native lowering");
        };
        if let Some(instruction) = function
            .blocks
            .iter_mut()
            .find_map(|block| block.instructions.first_mut())
        {
            instruction.operands.push("missing_value".to_owned());
        }
        assert!(verify_native_function(&function).is_err());
    }

    #[test]
    fn native_verifier_rejects_non_dominating_ssa_values() {
        let document = load_fixture("tests/core-ir/fixtures/positive-ssa-branch.json");
        let LoweringDecision::Native { mut function } = lower_function(&document).unwrap() else {
            panic!("expected native lowering");
        };
        let entry = function
            .blocks
            .iter_mut()
            .find(|block| block.id == "entry")
            .unwrap();
        let instruction = entry.instructions.first_mut().unwrap();
        instruction.operands[0] = "left_value".to_owned();
        if let NativeOperation::Compare { left, .. } = &mut instruction.operation {
            *left = "left_value".to_owned();
        } else {
            panic!("expected comparison operation");
        }
        assert!(verify_native_function(&function).is_err());
    }

    #[test]
    fn object_create_preserves_runtime_effects_and_publishes_exact_allocation_roots() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let source = fs::read_to_string(manifest.join("fixtures/ogm65-native-gc-allocation.json"))
            .expect("read OGM-65 object-allocation Core IR fixture");
        let document = ogma_core_ir::parse_and_verify(&source)
            .expect("OGM-65 object-allocation fixture must verify");
        let decision = lower_function(&document).expect("lower Runtime object allocation");
        let LoweringDecision::Native { function } = decision else {
            panic!("managed object allocation should use the Runtime-helper native profile");
        };

        assert_eq!(function.parameters.len(), 1);
        assert_eq!(function.parameters[0].id, "arg");
        assert_eq!(function.gc_frame.root_slot_count, 2);
        assert_eq!(
            function
                .gc_frame
                .roots
                .iter()
                .map(|root| (root.value_id.as_str(), root.slot))
                .collect::<Vec<_>>(),
            vec![("arg", 0), ("created", 1)]
        );
        let allocation = &function.blocks[0].instructions[0];
        assert_eq!(allocation.id, "allocate_object");
        assert_eq!(allocation.core_ir_operation, "js.object_create");
        assert_eq!(allocation.operation, NativeOperation::ObjectCreate);
        assert!(allocation.effects.may_allocate && allocation.effects.may_gc);
        assert!(allocation.effects.may_throw);
        assert!(allocation.effect_in.is_some() && allocation.effect_out.is_some());
        assert_eq!(allocation.exception, Some(ExceptionFlow::Propagate));
        assert!(
            !allocation.exception_flow_elided,
            "Runtime allocation failures must remain visible through the ABI status channel"
        );
        assert!(
            allocation.elided_effects.is_empty(),
            "Runtime allocation effects must remain observable through the helper ABI"
        );
        assert_eq!(function.return_type, NativeType::GcRef);

        assert_eq!(
            function
                .gc_frame
                .safepoints
                .iter()
                .map(|map| (
                    map.kind,
                    map.instruction_id.as_deref(),
                    map.live_slots.clone()
                ))
                .collect::<Vec<_>>(),
            vec![
                (
                    native_gc_liveness::NativeGcSafepointKind::FunctionEntry,
                    None,
                    vec![0]
                ),
                (
                    native_gc_liveness::NativeGcSafepointKind::InstructionBefore,
                    Some("allocate_object"),
                    vec![0]
                ),
                (
                    native_gc_liveness::NativeGcSafepointKind::InstructionAfter,
                    Some("allocate_object"),
                    vec![0, 1]
                ),
                (
                    native_gc_liveness::NativeGcSafepointKind::FunctionReturn,
                    None,
                    vec![1]
                ),
                (
                    native_gc_liveness::NativeGcSafepointKind::FrameCleanup,
                    None,
                    vec![]
                ),
            ]
        );
        verify_native_function(&function).expect("verify Runtime object-allocation native plan");
    }

    #[test]
    fn object_reference_copy_is_lowered_with_precise_native_gc_maps() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let source = fs::read_to_string(manifest.join("fixtures/ogm65-native-gc-copy.json"))
            .expect("read OGM-65 Core IR fixture");
        let document = ogma_core_ir::parse_and_verify(&source)
            .expect("OGM-65 object-reference copy fixture must verify");
        let decision = lower_function(&document).expect("lower object-reference copy");
        let LoweringDecision::Native { function } = decision else {
            panic!("object-reference copy should use the GC-root-aware native profile");
        };

        assert_eq!(function.parameters.len(), 1);
        assert_eq!(function.parameters[0].value_type, NativeType::GcRef);
        assert_eq!(function.return_type, NativeType::GcRef);
        assert_eq!(
            function.gc_frame.source_function_id,
            "fn_ogm65_native_gc_copy"
        );
        assert_eq!(function.gc_frame.root_slot_count, 2);
        assert_eq!(
            function
                .gc_frame
                .roots
                .iter()
                .map(|root| (root.value_id.as_str(), root.slot))
                .collect::<Vec<_>>(),
            vec![("arg", 0), ("copied", 1)]
        );
        assert_eq!(
            function
                .gc_frame
                .safepoints
                .iter()
                .map(|map| (map.kind, map.live_slots.clone()))
                .collect::<Vec<_>>(),
            vec![
                (
                    native_gc_liveness::NativeGcSafepointKind::FunctionEntry,
                    vec![0]
                ),
                (
                    native_gc_liveness::NativeGcSafepointKind::InstructionBefore,
                    vec![0]
                ),
                (
                    native_gc_liveness::NativeGcSafepointKind::InstructionAfter,
                    vec![1]
                ),
                (
                    native_gc_liveness::NativeGcSafepointKind::FunctionReturn,
                    vec![1]
                ),
                (
                    native_gc_liveness::NativeGcSafepointKind::FrameCleanup,
                    vec![]
                ),
            ]
        );
        verify_native_function(&function).expect("verify native object-reference copy");
    }
}
