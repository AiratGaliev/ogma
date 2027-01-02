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

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use cranelift_codegen::{
    ir::{
        AbiParam, Block, InstBuilder, MemFlagsData, SourceLoc, StackSlotData, StackSlotKind,
        UserFuncName, Value as ClifValue,
        condcodes::{FloatCC, IntCC},
        instructions::BlockArg,
        types,
    },
    settings::{self, Configurable},
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{Linkage, Module, default_libcall_names};
use cranelift_object::{ObjectBuilder, ObjectModule};
use ogma_core_ir::{
    BasicBlock, BindingKind, BlockParameter, Effects, ExceptionFlow, FunctionDocument,
    Representation, SemanticType, Source, Terminator, UnreachableReason, verify_document,
};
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
use native_gc_liveness::{NativeGcFramePlan, NativeGcSafepointKind, analyze_native_gc_liveness};

/// Physical type emitted by this deliberately narrow first native profile.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeType {
    /// IEEE-754 binary64 Number.
    F64,
    /// Boolean stored as a one-byte value in the Cranelift ABI.
    I1,
    /// Opaque GC-managed JavaScript reference carried as a non-dereferenced handle word.
    GcRef,
}

impl NativeType {
    fn from_declaration(semantic: SemanticType, representation: Representation) -> Option<Self> {
        // The application candidate's GC-reference ABI is intentionally narrower
        // than the backend-neutral opaque boxed-value ABI: only ObjectRef handles
        // are currently proven here. Undefined/Boxed and other boxed primitives
        // stay on portable OGMB rather than being reinterpreted as object handles.
        match (semantic, representation) {
            (SemanticType::Number, Representation::F64) => Some(Self::F64),
            (SemanticType::Boolean, Representation::I1) => Some(Self::I1),
            (SemanticType::Object, Representation::ObjectRef) => Some(Self::GcRef),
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
    /// Read an uncaptured mutable Number binding from its native stack slot.
    BindingLoad { binding: String },
    /// Write an uncaptured mutable Number binding to its native stack slot.
    BindingStore { binding: String, value: String },
    /// Managed object allocation delegated to the shared Runtime helper ABI.
    ObjectCreate,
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
    /// Lexical binding identity for function parameters, absent for CFG block parameters.
    pub binding: Option<String>,
    /// Physical representation.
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

/// Exact machine-code location of one emitted OGM-65 Runtime poll.
///
/// The offset is taken from Cranelift's compiled machine-code source locations,
/// not estimated from Core IR instruction counts or a DWARF line-table row.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NativeSafepointCodeRange {
    /// Stable function-local OGM-65 safepoint identity.
    pub safepoint_id: u32,
    /// Function-relative offset at the beginning of this poll's emitted code.
    pub native_offset: u32,
    /// Exclusive end of the first machine-code range, starting at the poll call.
    pub code_end: u32,
    /// Original Core IR source provenance associated with the poll edge.
    pub source: Source,
}

const NATIVE_SAFEPOINT_SOURCE_PREFIX: &str = "ogma-native-safepoint-poll:";
const NATIVE_DEBUG_ENTRY_ANCHOR_SOURCE_ID: &str = "ogma-native-debug-entry-anchor";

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

/// Verified scalar lexical binding materialized in a native stack slot.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NativeStackBinding {
    /// Stable Core IR binding identity.
    pub id: String,
    /// Original JavaScript binding kind.
    pub kind: BindingKind,
    /// Whether JavaScript assignment is permitted.
    pub mutable: bool,
    /// Original semantic type retained for diagnostics and verification.
    pub semantic_type: SemanticType,
    /// Original abstract representation.
    pub representation: Representation,
    /// Proven native physical representation.
    pub value_type: NativeType,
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
    /// Specialized native function parameters, including lexical binding identity.
    pub parameters: Vec<NativeParameter>,
    /// Original closure captures; stack-slot lowering requires this list to be empty.
    pub captures: Vec<String>,
    /// Lexical bindings independently validated as native F64 stack slots.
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

/// Exact OGM-65 safepoint identities consumed by the polling-aware F64 ABI.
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
/// The F64-only profile has no managed root slots, but it still uses the same stable
/// function-local map identities and publication protocol as managed native code.
pub fn native_polling_safepoint_plan(
    function: &NativeFunction,
) -> Result<NativePollingSafepointPlan> {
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
    let native_block_ids = function
        .blocks
        .iter()
        .map(|block| block.id.as_str())
        .collect::<HashSet<_>>();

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
        // OGM-65 liveness maps describe the verified source Core IR CFG. Native
        // lowering may constant-fold a branch into a Jump/Return, so validate all
        // source edge maps here, but only schedule polls for reachable native edges.
        let mut source_edge_targets = HashSet::new();
        for map in &edge_maps {
            let target = map
                .edge_target
                .as_deref()
                .context("OGM-65 control-flow map is missing its source edge target")?;
            ensure!(
                native_block_ids.contains(target),
                "OGM-65 source edge map {} targets unknown block {}",
                map.id,
                target
            );
            ensure!(
                source_edge_targets.insert(target),
                "OGM-65 source block {} has duplicate edge maps for target {}",
                block.id,
                target
            );
        }
        match &block.terminator {
            NativeTerminator::Jump { target, .. } => {
                let matching = edge_maps
                    .iter()
                    .filter(|map| map.edge_target.as_deref() == Some(target.as_str()))
                    .collect::<Vec<_>>();
                ensure!(
                    matching.len() == 1,
                    "native block {} must have exactly one verified OGM-65 edge map for its lowered jump to {}",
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
                // Source successors folded into this native Return were validated
                // above; their edge polls are not reachable in the optimized CFG.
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
                    "native return block {} must have exactly one OGM-65 return map",
                    block.id
                );
                let id = returns[0].id;
                safepoint_ids.push(id);
                return_safepoints.insert(block.id.clone(), id);
            }
            NativeTerminator::Unreachable { .. } => {
                // Source edge maps are retained as validated metadata, but no
                // normal successor exists in the emitted native CFG.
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
        "env.load" if instruction.operands.is_empty() => {
            let binding = instruction.attributes.get("binding")?.as_str()?;
            (binding_types.get(binding) == Some(&NativeType::F64)).then_some(ValueFact {
                value_type: NativeType::F64,
                constant: None,
            })
        }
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
        // Undefined is immediate; Boxed alone does not prove a managed GcRef ABI.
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

/// Whether a binding can be materialized as a scalar stack slot in a non-capturing function.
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
    if !function.captures.is_empty() {
        return HashSet::new();
    }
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

/// Derive physical SSA facts without rewriting the canonical Core IR document.
/// A guarded native entry may treat boxed/dynamic arguments as F64 because the
/// Runtime dispatcher converts every argument with Value::as_number before call;
/// a failed guard executes the original OGMB body instead.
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
/// Lower one verified function into the common native SSA form or return an
/// explicit portable fallback decision. Entry parameters are specialized:
/// only callers that have proven the declared Number/F64 signature may call
/// this native symbol; dynamic callers must retain the portable path.
pub fn lower_function(document: &FunctionDocument) -> Result<LoweringDecision> {
    lower_function_internal(document, false)
}

/// Lower a function for the Runtime's guarded Number/F64 native entry.
/// Dynamic/boxed parameters are specialized only because the host dispatcher
/// rejects non-Number arguments and returns them to portable OGMB execution.
pub fn lower_function_with_number_guard(document: &FunctionDocument) -> Result<LoweringDecision> {
    match lower_function_internal(document, true)? {
        native @ LoweringDecision::Native { .. } => Ok(native),
        guarded_fallback @ LoweringDecision::PortableFallback { .. } => {
            // Keep the Cranelift candidate diagnostics aligned with the shared
            // backend-neutral lowerer whenever both profiles reject the function.
            // If generic lowering admits a native plan but the Number-only entry
            // guard rejects it, keep the guard-specific portable decision.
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
    let stack_bindings = native_stack_binding_ids(document, &facts, &binding_types);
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
            "js.get_property" => Some((
                "native.object_shape_guard_fallback",
                "Named property reads require a verified object-shape/prototype guard and a generic Runtime miss path; retain the operation on portable OGMB.",
            )),
            "js.get_element" => Some((
                "native.element_shape_guard_fallback",
                "Computed element reads require a verified element-kind/bounds/prototype guard and a generic Runtime miss path; retain the operation on portable OGMB.",
            )),
            "js.set_property" => Some((
                "native.property_write_guard_fallback",
                "Only a static named write to a proven ObjectRef/ArrayRef/FunctionRef receiver with a boxed value can use the shared Runtime helper; unproven receivers and unsupported object semantics remain portable.",
            )),
            "js.set_element" => Some((
                "native.dynamic_property_write_fallback",
                "Computed element writes require a verified element-kind/bounds/prototype guard, mutation tracking and a generic Runtime miss path; retain the operation on portable OGMB.",
            )),
            "js.add" if !numeric_arithmetic_has_proven_f64_operands(instruction, &facts) => Some((
                "native.dynamic_add_fallback",
                "Generic JavaScript addition may concatenate strings or invoke ToPrimitive; only proven Number/F64 operands can use the native numeric path. Dynamic or boxed values must retain the portable Runtime semantics.",
            )),
            "js.call" | "js.construct" => Some((
                "native.call_boundary_fallback",
                "Calls and construction require the shared Runtime call convention, receiver/newTarget semantics, reentrancy and explicit completion propagation.",
            )),
            "host.call" => Some((
                "native.host_call_fallback",
                "Host calls require the versioned host ABI, capability validation, callback lifetime and reentrant completion path.",
            )),
            "closure.create" => Some((
                "native.closure_create_fallback",
                "Closure allocation requires the Runtime function table, captured environment materialization and GC root lifecycle.",
            )),
            "env.load" | "env.store"
                if instruction_binding(instruction)
                    .is_none_or(|binding| !stack_bindings.contains(binding)) =>
            {
                Some((
                    "native.lexical_environment_fallback",
                    "Only uncaptured mutable Parameter/Let bindings with F64-only stores and a dominating initialization store can use native stack slots; all other lexical operations retain Runtime TDZ/cell semantics.",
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
                binding: Some(parameter.binding.clone()),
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
                        .is_some_and(|binding| stack_bindings.contains(binding)) =>
                {
                    let binding = instruction_binding(instruction)
                        .expect("guarded stack binding load has a binding id");
                    operation = Some(NativeOperation::BindingLoad {
                        binding: binding.to_owned(),
                    });
                    proof = Some(format!(
                        "binding {binding} is an uncaptured mutable Parameter/Let Number slot; a dominating initialization store eliminates TDZ and Runtime cell access"
                    ));
                }
                "env.store"
                    if instruction_binding(instruction)
                        .is_some_and(|binding| stack_bindings.contains(binding)) =>
                {
                    let binding = instruction_binding(instruction)
                        .expect("guarded stack binding store has a binding id");
                    operation = Some(NativeOperation::BindingStore {
                        binding: binding.to_owned(),
                        value: instruction.operands[0].clone(),
                    });
                    proof = Some(format!(
                        "binding {binding} is an uncaptured mutable Parameter/Let Number slot; every store is proven F64 and therefore cannot invoke user code or throw"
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
                "js.object_create"
                    if operand_facts.is_empty() && result_fact.value_type == NativeType::GcRef =>
                {
                    operation = Some(NativeOperation::ObjectCreate);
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
            let elided_effects = if native_runtime_object_create {
                // RuntimeObjectCreate preserves allocation/GC effects through the helper ABI.
                Vec::new()
            } else if (matches!(
                instruction.op.as_str(),
                "js.add"
                    | "js.to_number"
                    | "js.to_boolean"
                    | "js.less_than"
                    | "js.greater_than"
                    | "js.subtract"
                    | "js.multiply"
                    | "env.load"
                    | "env.store"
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
    let native_stack_bindings = function
        .environment
        .bindings
        .iter()
        .filter(|binding| stack_bindings.contains(&binding.id))
        .map(|binding| NativeStackBinding {
            id: binding.id.clone(),
            kind: binding.kind,
            mutable: binding.mutable,
            semantic_type: binding.semantic_type,
            representation: binding.representation,
            value_type: *binding_types
                .get(&binding.id)
                .expect("accepted stack binding has a proven physical type"),
        })
        .collect::<Vec<_>>();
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
            .map(|capture| capture.id.clone())
            .collect(),
        stack_bindings: native_stack_bindings,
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
    if !function.captures.is_empty() && !function.stack_bindings.is_empty() {
        bail!("native verifier: captured environments cannot use scalar stack bindings");
    }
    let mut stack_binding_ids = HashSet::new();
    for binding in &function.stack_bindings {
        let declared_number = binding.semantic_type == SemanticType::Number
            && binding.representation == Representation::F64;
        let guarded_dynamic = guarded_number_entry
            && binding.semantic_type == SemanticType::Dynamic
            && binding.representation == Representation::Boxed;
        if binding.id.is_empty()
            || !stack_binding_ids.insert(binding.id.as_str())
            || !binding.mutable
            || !matches!(binding.kind, BindingKind::Parameter | BindingKind::Let)
            || !(declared_number || guarded_dynamic)
            || binding.value_type != NativeType::F64
            || (binding.kind == BindingKind::Parameter
                && !function.parameters.iter().any(|parameter| {
                    parameter.binding.as_deref() == Some(binding.id.as_str())
                        && parameter.value_type == NativeType::F64
                }))
        {
            bail!(
                "native verifier: stack binding {} is not a unique, mutable, uncaptured Number Parameter/Let",
                binding.id
            );
        }
    }
    for parameter in &function.parameters {
        if let Some(binding_id) = &parameter.binding
            && function
                .stack_bindings
                .iter()
                .any(|binding| binding.id == *binding_id)
            && parameter.value_type != NativeType::F64
        {
            bail!("native verifier: stack-bound function parameter {binding_id} is not F64");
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

    for binding in &function.stack_bindings {
        let accesses = function
            .blocks
            .iter()
            .flat_map(|block| {
                block
                    .instructions
                    .iter()
                    .enumerate()
                    .filter_map(move |(index, instruction)| {
                        let matches_binding = match &instruction.operation {
                            NativeOperation::BindingLoad { binding: used }
                            | NativeOperation::BindingStore { binding: used, .. } => {
                                used == &binding.id
                            }
                            _ => false,
                        };
                        matches_binding.then_some((
                            block.id.as_str(),
                            index,
                            &instruction.operation,
                        ))
                    })
            })
            .collect::<Vec<_>>();
        if accesses.is_empty() {
            bail!(
                "native verifier: stack binding {} is declared but never used",
                binding.id
            );
        }

        if binding.kind == BindingKind::Parameter {
            // Parameter slots are initialized from their guarded/native ABI values
            // in the entry prologue before the entry block's first instruction.
            if !function.parameters.iter().any(|parameter| {
                parameter.binding.as_deref() == Some(binding.id.as_str())
                    && parameter.value_type == NativeType::F64
            }) || accesses.iter().any(|(block, _, _)| {
                !dominators
                    .get(*block)
                    .is_some_and(|items| items.contains(&function.entry_block))
            }) {
                bail!(
                    "native verifier: parameter stack binding {} is not initialized by a dominating F64 entry argument",
                    binding.id
                );
            }
        } else {
            let has_dominating_initializer = accesses
                .iter()
                .filter(|(_, _, operation)| {
                    matches!(operation, NativeOperation::BindingStore { binding: used, .. } if used == &binding.id)
                })
                .any(|(initializer_block, initializer_index, _)| {
                    accesses.iter().all(|(access_block, access_index, _)| {
                        if initializer_block == access_block {
                            initializer_index <= access_index
                        } else {
                            dominators
                                .get(*access_block)
                                .is_some_and(|items| items.contains(*initializer_block))
                        }
                    })
                });
            if !has_dominating_initializer {
                bail!(
                    "native verifier: Let stack binding {} has no initialization store that dominates every load/store",
                    binding.id
                );
            }
            if binding.semantic_type == SemanticType::Dynamic
                && binding.representation == Representation::Boxed
                && !accesses.iter().any(|(_, _, operation)| {
                    matches!(
                        operation,
                        NativeOperation::BindingLoad { binding: used }
                            if used == &binding.id
                    )
                })
            {
                bail!(
                    "native verifier: Dynamic/Boxed Let binding {} requires at least one F64-proven read before it can use a guarded stack slot",
                    binding.id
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
                NativeOperation::BindingLoad { binding } => {
                    if instruction.core_ir_operation != "env.load"
                        || instruction
                            .attributes
                            .get("binding")
                            .and_then(JsonValue::as_str)
                            != Some(binding.as_str())
                        || !function.stack_bindings.iter().any(|slot| {
                            slot.id == *binding
                                && slot.mutable
                                && matches!(slot.kind, BindingKind::Parameter | BindingKind::Let)
                                && slot.value_type == NativeType::F64
                        })
                        || !instruction.operands.is_empty()
                        || instruction.result_type != NativeType::F64
                    {
                        bail!(
                            "native verifier: stack binding load {} has an invalid Core IR operation, binding, or representation",
                            instruction.id
                        );
                    }
                }
                NativeOperation::BindingStore { binding, value } => {
                    if instruction.core_ir_operation != "env.store"
                        || instruction
                            .attributes
                            .get("binding")
                            .and_then(JsonValue::as_str)
                            != Some(binding.as_str())
                        || !function.stack_bindings.iter().any(|slot| {
                            slot.id == *binding
                                && slot.mutable
                                && matches!(slot.kind, BindingKind::Parameter | BindingKind::Let)
                                && slot.value_type == NativeType::F64
                        })
                        || instruction.operands.as_slice() != [value.as_str()]
                        || definitions.get(value) != Some(&NativeType::F64)
                        || instruction.result_type != NativeType::F64
                    {
                        bail!(
                            "native verifier: stack binding store {} has an invalid Core IR operation, binding, operand, or representation",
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
            if runtime_effects_preserved
                && (!instruction.operands.is_empty()
                    || instruction.result_type != NativeType::GcRef
                    || !instruction.effects.may_allocate
                    || !instruction.effects.may_gc
                    || instruction.effect_in.is_none()
                    || instruction.effect_out.is_none()
                    || matches!(
                        instruction.exception.as_ref(),
                        Some(ExceptionFlow::Edge { .. })
                    ))
            {
                bail!(
                    "native verifier: Runtime object allocation {} lost its GC-capable helper contract",
                    instruction.id
                );
            }
            if has_observable_effect_metadata {
                let proof_allowed = runtime_effects_preserved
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
                            | ("env.load", NativeOperation::BindingLoad { .. })
                            | ("env.store", NativeOperation::BindingStore { .. })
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
    compile_cranelift_inner(function, path, false, None).map(|(elapsed, _, _)| elapsed)
}

/// Compile one scalar Core IR function with a callback-aware C ABI and bounded Runtime polls.
///
/// The generated entry receives opaque execution-context and poll-function pointers,
/// an output slot, then the original F64 parameters. It polls once at entry and once
/// after every basic block (including loop back-edges and normal returns). A non-zero
/// poll status is returned unchanged before any further Core IR work is executed.
pub fn compile_cranelift_polling(
    function: &NativeFunction,
    safepoints: &NativePollingSafepointPlan,
    path: &Path,
) -> Result<u64> {
    compile_cranelift_inner(function, path, false, Some(safepoints)).map(|(elapsed, _, _)| elapsed)
}

/// Compile a polling-aware object and retain the exact machine-code range of
/// every entry/edge/return Runtime poll for native debugger metadata.
///
/// Each poll is tagged with its own synthetic Cranelift SourceLoc. The backend
/// reports the final function-relative ranges only after machine-code layout;
/// the stable OGM-65 ID is then joined to that emitted range. No byte offsets
/// are inferred from IR instruction counts, source line numbers, or block order.
pub fn compile_cranelift_polling_with_source_locations(
    function: &NativeFunction,
    safepoints: &NativePollingSafepointPlan,
    path: &Path,
) -> Result<(
    u64,
    u32,
    Vec<NativeCodeRange>,
    Vec<NativeSafepointCodeRange>,
)> {
    let (elapsed, code_size, code_ranges) =
        compile_cranelift_inner(function, path, true, Some(safepoints))?;
    ensure!(
        code_ranges
            .windows(2)
            .all(|pair| pair[0].start <= pair[1].start),
        "Cranelift native source ranges are not ordered by machine-code offset"
    );
    let mut ranges_by_id = BTreeMap::<u32, (u32, u32, Source)>::new();
    for range in &code_ranges {
        let Some(raw_id) = range.source_id.strip_prefix(NATIVE_SAFEPOINT_SOURCE_PREFIX) else {
            continue;
        };
        let safepoint_id = raw_id
            .parse::<u32>()
            .context("Cranelift emitted an invalid synthetic safepoint source identity")?;
        ensure!(
            safepoints
                .safepoint_ids
                .binary_search(&safepoint_id)
                .is_ok(),
            "Cranelift emitted a source range for unknown OGM-65 safepoint {safepoint_id}"
        );
        // The SourceLoc is set immediately before call_indirect. Cranelift may
        // propagate that location through later status/resume blocks, producing
        // additional discontiguous ranges. The first range is the actual poll
        // call PC; never widen it to include those later control-flow fragments.
        let entry = ranges_by_id
            .entry(safepoint_id)
            .or_insert_with(|| (range.start, range.end, range.source.clone()));
        ensure!(
            entry.2 == range.source,
            "one native safepoint was attributed to conflicting source locations"
        );
    }

    let mut native_safepoints = Vec::with_capacity(safepoints.safepoint_ids.len());
    for safepoint_id in &safepoints.safepoint_ids {
        let (native_offset, code_end, source) = ranges_by_id
            .remove(safepoint_id)
            .with_context(|| {
                format!(
                    "Cranelift did not emit a machine-code source range for OGM-65 safepoint {safepoint_id}"
                )
            })?;
        ensure!(
            native_offset < code_end && code_end <= code_size,
            "Cranelift emitted an out-of-bounds native range for OGM-65 safepoint {safepoint_id}"
        );
        native_safepoints.push(NativeSafepointCodeRange {
            safepoint_id: *safepoint_id,
            native_offset,
            code_end,
            source,
        });
    }
    ensure!(
        ranges_by_id.is_empty(),
        "Cranelift emitted unexpected native safepoint source ranges"
    );
    let mut offsets = native_safepoints
        .iter()
        .map(|range| range.native_offset)
        .collect::<Vec<_>>();
    offsets.sort_unstable();
    ensure!(
        offsets.windows(2).all(|pair| pair[0] < pair[1]),
        "Cranelift assigned duplicate machine-code offsets to OGM-65 safepoints"
    );
    Ok((elapsed, code_size, code_ranges, native_safepoints))
}

/// Compile Cranelift code while retaining the backend's real machine-code source ranges.
pub fn compile_cranelift_with_source_locations(
    function: &NativeFunction,
    path: &Path,
) -> Result<(u64, u32, Vec<NativeCodeRange>)> {
    compile_cranelift_inner(function, path, true, None)
}

fn compile_cranelift_inner(
    function: &NativeFunction,
    path: &Path,
    collect_source_locations: bool,
    polling_safepoints: Option<&NativePollingSafepointPlan>,
) -> Result<(u64, u32, Vec<NativeCodeRange>)> {
    let polling_entry = polling_safepoints.is_some();
    verify_native_function(function)?;
    if function.gc_frame.root_slot_count != 0 {
        bail!("GC-bearing functions must be emitted through the native-root-aware object linker");
    }
    let started = Instant::now();
    let mut flag_builder = settings::builder();
    flag_builder.set("opt_level", "speed")?;
    flag_builder.set("is_pic", "true")?;
    let flags = settings::Flags::new(flag_builder);
    let isa = cranelift_native::builder()
        .map_err(|error| anyhow!(error))?
        .finish(flags)?;
    let pointer_type = isa.pointer_type();
    let mut module = ObjectModule::new(ObjectBuilder::new(
        isa,
        "ogma-aot",
        default_libcall_names(),
    )?);
    let mut signature = module.make_signature();
    if polling_entry {
        ensure!(
            function.return_type == NativeType::F64,
            "polling native ABI currently requires an F64 result"
        );
        // Opaque Runtime context, C poll callback, and a writable F64 result slot.
        signature.params.push(AbiParam::new(pointer_type));
        signature.params.push(AbiParam::new(pointer_type));
        signature.params.push(AbiParam::new(pointer_type));
    }
    for parameter in &function.parameters {
        signature
            .params
            .push(AbiParam::new(parameter.value_type.clif()));
    }
    if polling_entry {
        signature.returns.push(AbiParam::new(types::I32));
    } else {
        signature
            .returns
            .push(AbiParam::new(function.return_type.clif()));
    }
    let function_id = module.declare_function(&function.symbol, Linkage::Export, &signature)?;
    let entry_signature = signature.clone();
    let mut context = module.make_context();
    context.func.name = UserFuncName::user(0, function_id.as_u32());
    context.func.signature = entry_signature;
    let mut builder_context = FunctionBuilderContext::new();
    let mut source_loc_by_id = HashMap::<String, SourceLoc>::new();
    let mut source_by_loc = HashMap::<u32, SourceMapEntry>::new();
    let mut poll_source_loc_by_id = HashMap::<u32, SourceLoc>::new();
    let mut debug_entry_anchor_source_loc = None;
    if collect_source_locations {
        let source_loc_start = if polling_entry { 2 } else { 1 };
        for entry in &function.source_map {
            let next = u32::try_from(source_loc_by_id.len() + source_loc_start)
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
        if let Some(plan) = polling_safepoints {
            // Cranelift stores source locations relative to the first location
            // it sees in machine code. A debug-only generated anchor on the
            // forwarding trampoline ensures every later poll location is above
            // the base, including the function-entry poll before user code.
            let anchor_source_loc = SourceLoc::new(1);
            ensure!(
                source_loc_by_id
                    .insert(
                        NATIVE_DEBUG_ENTRY_ANCHOR_SOURCE_ID.to_owned(),
                        anchor_source_loc,
                    )
                    .is_none(),
                "duplicate Cranelift native-debug entry anchor"
            );
            ensure!(
                source_by_loc
                    .insert(
                        1,
                        SourceMapEntry {
                            id: NATIVE_DEBUG_ENTRY_ANCHOR_SOURCE_ID.to_owned(),
                            source: Source::Generated {
                                reason: "debug-only native entry trampoline before the first Runtime poll".to_owned(),
                                scope: None,
                                bindings: Vec::new(),
                                suspension: None,
                                inline_chain: Vec::new(),
                            },
                        },
                    )
                    .is_none(),
                "duplicate Cranelift native-debug entry source location"
            );
            debug_entry_anchor_source_loc = Some(anchor_source_loc);
            let entry_block = function
                .blocks
                .iter()
                .find(|block| block.id == function.entry_block)
                .context("Cranelift polling entry block is missing")?;
            let entry_source_id = entry_block
                .instructions
                .first()
                .map(|instruction| instruction.id.clone())
                .unwrap_or_else(|| format!("{}:terminator", entry_block.id));
            let mut source_id_by_safepoint = BTreeMap::<u32, String>::new();
            ensure!(
                source_id_by_safepoint
                    .insert(plan.entry_safepoint_id, entry_source_id)
                    .is_none(),
                "duplicate OGM-65 entry safepoint identity"
            );
            for (block_id, safepoint_ids) in &plan.edge_safepoints {
                let source_id = format!("{block_id}:terminator");
                for safepoint_id in safepoint_ids {
                    ensure!(
                        source_id_by_safepoint
                            .insert(*safepoint_id, source_id.clone())
                            .is_none(),
                        "duplicate OGM-65 edge safepoint identity {safepoint_id}"
                    );
                }
            }
            for (block_id, safepoint_id) in &plan.return_safepoints {
                ensure!(
                    source_id_by_safepoint
                        .insert(*safepoint_id, format!("{block_id}:terminator"))
                        .is_none(),
                    "duplicate OGM-65 return safepoint identity {safepoint_id}"
                );
            }
            ensure!(
                source_id_by_safepoint.len() == plan.safepoint_ids.len()
                    && plan
                        .safepoint_ids
                        .iter()
                        .all(|id| source_id_by_safepoint.contains_key(id)),
                "Cranelift source map does not cover every OGM-65 polling safepoint"
            );
            for safepoint_id in &plan.safepoint_ids {
                let source_id = source_id_by_safepoint
                    .get(safepoint_id)
                    .context("OGM-65 safepoint source identity is missing")?;
                let source_entry = function
                    .source_map
                    .iter()
                    .find(|entry| entry.id == *source_id)
                    .with_context(|| {
                        format!(
                            "Cranelift source map is missing OGM-65 safepoint source {source_id}"
                        )
                    })?;
                let next = u32::try_from(source_loc_by_id.len() + 1)
                    .context("Cranelift safepoint source-location index overflow")?;
                ensure!(
                    next < 0x7fff_ffff,
                    "Cranelift safepoint source-location index exhausted"
                );
                let source_loc = SourceLoc::new(next);
                let synthetic_id = format!("{NATIVE_SAFEPOINT_SOURCE_PREFIX}{safepoint_id}");
                ensure!(
                    source_loc_by_id
                        .insert(synthetic_id.clone(), source_loc)
                        .is_none(),
                    "duplicate synthetic OGM-65 source identity {synthetic_id}"
                );
                ensure!(
                    source_by_loc
                        .insert(
                            next,
                            SourceMapEntry {
                                id: synthetic_id,
                                source: source_entry.source.clone(),
                            },
                        )
                        .is_none(),
                    "duplicate Cranelift source-location index {next}"
                );
                poll_source_loc_by_id.insert(*safepoint_id, source_loc);
            }
        }
        ensure!(
            !source_loc_by_id.is_empty(),
            "native function has no Core IR source locations to emit"
        );
    }

    {
        let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
        let mut binding_ids = HashSet::<String>::new();
        for instruction in function.blocks.iter().flat_map(|block| &block.instructions) {
            match &instruction.operation {
                NativeOperation::BindingLoad { binding }
                | NativeOperation::BindingStore { binding, .. } => {
                    binding_ids.insert(binding.clone());
                }
                _ => {}
            }
        }
        let mut binding_slots = HashMap::new();
        for binding in binding_ids {
            let slot = builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                8,
                3,
            ));
            binding_slots.insert(binding, slot);
        }
        let poll_signature = if polling_entry {
            let mut signature = module.make_signature();
            signature.params.push(AbiParam::new(pointer_type));
            signature.params.push(AbiParam::new(types::I32));
            signature.params.push(AbiParam::new(types::I64));
            signature.params.push(AbiParam::new(types::I32));
            signature.returns.push(AbiParam::new(types::I32));
            Some(builder.import_signature(signature))
        } else {
            None
        };
        // A Cranelift function's first machine block is emitted as its prologue.
        // Source locations attached to the first indirect poll call in that block
        // are discarded by the backend. In debug builds only, put a parameter-
        // forwarding trampoline first and place the entry poll in a distinct block.
        let debug_entry_trampoline =
            (collect_source_locations && polling_entry).then(|| builder.create_block());
        let debug_entry_poll_block =
            (collect_source_locations && polling_entry).then(|| builder.create_block());
        let mut clif_blocks = HashMap::<String, Block>::new();
        for block in &function.blocks {
            clif_blocks.insert(block.id.clone(), builder.create_block());
        }
        let entry = *clif_blocks
            .get(&function.entry_block)
            .context("Cranelift entry block missing")?;
        if let (Some(trampoline), Some(poll_block)) =
            (debug_entry_trampoline, debug_entry_poll_block)
        {
            builder.append_block_params_for_function_params(trampoline);
            for _ in 0..3 {
                builder.append_block_param(poll_block, pointer_type);
            }
            for parameter in &function.parameters {
                builder.append_block_param(poll_block, parameter.value_type.clif());
                builder.append_block_param(entry, parameter.value_type.clif());
            }
        } else {
            builder.append_block_params_for_function_params(entry);
        }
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

        let body_entry_parameters = builder.block_params(entry).to_vec();
        let poll_entry_parameters = debug_entry_poll_block
            .map(|poll_block| builder.block_params(poll_block).to_vec())
            .unwrap_or_else(|| body_entry_parameters.clone());
        let (poll_user_data, poll_function, result_pointer) = if polling_entry {
            ensure!(poll_entry_parameters.len() == function.parameters.len() + 3);
            (
                Some(poll_entry_parameters[0]),
                Some(poll_entry_parameters[1]),
                Some(poll_entry_parameters[2]),
            )
        } else {
            (None, None, None)
        };
        let visible_parameters = if debug_entry_poll_block.is_some() {
            &body_entry_parameters[..]
        } else if polling_entry {
            &body_entry_parameters[3..]
        } else {
            &body_entry_parameters[..]
        };
        let mut values = HashMap::<String, ClifValue>::new();
        for (parameter, value) in function
            .parameters
            .iter()
            .zip(visible_parameters.iter().copied())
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

        macro_rules! emit_runtime_poll {
            ($safepoint_id:expr, $completed_work:expr, $will_continue:expr) => {{
                let safepoint_identity = $safepoint_id;
                let poll_signature = poll_signature.expect("poll signature for polling entry");
                let user_data = poll_user_data.expect("opaque Runtime context for polling entry");
                let poll_function = poll_function.expect("poll callback for polling entry");
                let safepoint_id = builder
                    .ins()
                    .iconst(types::I32, i64::from(safepoint_identity));
                let work = builder.ins().iconst(types::I64, i64::from($completed_work));
                let will_continue = builder.ins().iconst(types::I32, i64::from($will_continue));
                if collect_source_locations {
                    let source_loc = poll_source_loc_by_id
                        .get(&safepoint_identity)
                        .copied()
                        .context("Cranelift OGM-65 poll source location is missing")?;
                    // Attribute the actual indirect Runtime call, not the immediate
                    // constants used to prepare its ABI arguments, to this poll PC.
                    builder.set_srcloc(source_loc);
                }
                let call = builder.ins().call_indirect(
                    poll_signature,
                    poll_function,
                    &[user_data, safepoint_id, work, will_continue],
                );
                let status = builder.inst_results(call)[0];
                let zero = builder.ins().iconst(types::I32, 0);
                let succeeded = builder.ins().icmp(IntCC::Equal, status, zero);
                let resume = builder.create_block();
                let interrupted = builder.create_block();
                builder.append_block_param(interrupted, types::I32);
                let interrupted_arguments = [BlockArg::Value(status)];
                builder
                    .ins()
                    .brif(succeeded, resume, &[], interrupted, &interrupted_arguments);
                builder.switch_to_block(interrupted);
                let returned_status = builder.block_params(interrupted)[0];
                builder.ins().return_(&[returned_status]);
                builder.switch_to_block(resume);
            }};
        }

        if let (Some(trampoline), Some(poll_block)) =
            (debug_entry_trampoline, debug_entry_poll_block)
        {
            let trampoline_arguments = builder
                .block_params(trampoline)
                .iter()
                .copied()
                .map(BlockArg::Value)
                .collect::<Vec<_>>();
            builder.switch_to_block(trampoline);
            builder.set_srcloc(
                debug_entry_anchor_source_loc
                    .context("Cranelift native-debug entry source anchor is missing")?,
            );
            builder.ins().jump(poll_block, &trampoline_arguments);

            builder.switch_to_block(poll_block);
            let entry_safepoint_id = polling_safepoints
                .as_ref()
                .expect("safepoint plan for debug polling entry")
                .entry_safepoint_id;
            emit_runtime_poll!(entry_safepoint_id, 0_u32, 1_i64);
            let poll_parameters = builder.block_params(poll_block).to_vec();
            let body_arguments = poll_parameters[3..]
                .iter()
                .copied()
                .map(BlockArg::Value)
                .collect::<Vec<_>>();
            builder.ins().jump(entry, &body_arguments);
        }

        for block in &function.blocks {
            let target = *clif_blocks.get(&block.id).unwrap();
            builder.switch_to_block(target);
            if block.id == function.entry_block {
                // Materialize mutable Number parameters in their verified lexical stack
                // slots before the first Runtime poll or any Core IR instruction. A
                // BindingLoad of a Parameter must never observe uninitialized stack memory.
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
                                "Cranelift parameter stack binding {} has no function ABI argument",
                                binding.id
                            )
                        })?;
                    ensure!(
                        parameter.value_type == NativeType::F64
                            && binding.value_type == NativeType::F64,
                        "Cranelift parameter stack binding {} is not F64",
                        binding.id
                    );
                    let slot = *binding_slots.get(&binding.id).with_context(|| {
                        format!(
                            "Cranelift stack slot missing for parameter binding {}",
                            binding.id
                        )
                    })?;
                    let value = *values.get(&parameter.id).with_context(|| {
                        format!(
                            "Cranelift ABI value missing for parameter binding {}",
                            binding.id
                        )
                    })?;
                    builder.ins().stack_store(pointer_type, value, slot, 0);
                }
            }
            if polling_entry && block.id == function.entry_block && debug_entry_poll_block.is_none()
            {
                let entry_safepoint_id = polling_safepoints
                    .as_ref()
                    .expect("safepoint plan for polling entry")
                    .entry_safepoint_id;
                emit_runtime_poll!(entry_safepoint_id, 0_u32, 1_i64);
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
                    if polling_entry {
                        let plan = polling_safepoints
                            .as_ref()
                            .expect("safepoint plan for polling entry");
                        let edge_safepoint_id = *plan
                            .edge_safepoints
                            .get(&block.id)
                            .and_then(|ids| ids.first())
                            .context("Cranelift jump has no OGM-65 edge map")?;
                        let completed_work = u32::try_from(block.instructions.len())
                            .context("native block work count exceeds u32")?
                            .checked_add(1)
                            .context("native block work count overflow")?;
                        ensure!(
                            completed_work <= 64,
                            "native block requires {completed_work} work units between polls; maximum is 64"
                        );
                        emit_runtime_poll!(edge_safepoint_id, completed_work, 1_i64);
                    }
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
                    let then_native_block = function
                        .blocks
                        .iter()
                        .find(|candidate| candidate.id == *then_target)
                        .context("Cranelift then Native block missing")?;
                    let else_native_block = function
                        .blocks
                        .iter()
                        .find(|candidate| candidate.id == *else_target)
                        .context("Cranelift else Native block missing")?;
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

                    if polling_entry {
                        ensure!(
                            then_args.len() == then_native_block.parameters.len()
                                && else_args.len() == else_native_block.parameters.len(),
                            "native branch {} does not match its destination parameter arity",
                            block.id
                        );
                        let plan = polling_safepoints
                            .as_ref()
                            .expect("safepoint plan for polling entry");
                        let edge_ids = plan
                            .edge_safepoints
                            .get(&block.id)
                            .context("Cranelift branch has no OGM-65 edge maps")?;
                        ensure!(
                            edge_ids.len() == 2,
                            "Cranelift branch {} requires two OGM-65 edge maps",
                            block.id
                        );
                        let completed_work = u32::try_from(block.instructions.len())
                            .context("native block work count exceeds u32")?
                            .checked_add(1)
                            .context("native block work count overflow")?;
                        ensure!(
                            completed_work <= 64,
                            "native block requires {completed_work} work units between polls; maximum is 64"
                        );

                        // Each branch edge has a different exact OGM-65 map. Route both
                        // successors through tiny edge blocks so only the selected map is
                        // published before transferring its block parameters.
                        let then_edge = builder.create_block();
                        let else_edge = builder.create_block();
                        for parameter in &then_native_block.parameters {
                            builder.append_block_param(then_edge, parameter.value_type.clif());
                        }
                        for parameter in &else_native_block.parameters {
                            builder.append_block_param(else_edge, parameter.value_type.clif());
                        }
                        builder
                            .ins()
                            .brif(condition, then_edge, &then_args, else_edge, &else_args);

                        builder.switch_to_block(then_edge);
                        let then_values = builder.block_params(then_edge).to_vec();
                        emit_runtime_poll!(edge_ids[0], completed_work, 1_i64);
                        let then_block = *clif_blocks
                            .get(then_target)
                            .context("Cranelift then block missing")?;
                        let then_values = then_values
                            .into_iter()
                            .map(BlockArg::Value)
                            .collect::<Vec<_>>();
                        builder.ins().jump(then_block, &then_values);

                        builder.switch_to_block(else_edge);
                        let else_values = builder.block_params(else_edge).to_vec();
                        emit_runtime_poll!(edge_ids[1], completed_work, 1_i64);
                        let else_block = *clif_blocks
                            .get(else_target)
                            .context("Cranelift else block missing")?;
                        let else_values = else_values
                            .into_iter()
                            .map(BlockArg::Value)
                            .collect::<Vec<_>>();
                        builder.ins().jump(else_block, &else_values);
                    } else {
                        let then_block = *clif_blocks
                            .get(then_target)
                            .context("Cranelift then block missing")?;
                        let else_block = *clif_blocks
                            .get(else_target)
                            .context("Cranelift else block missing")?;
                        builder
                            .ins()
                            .brif(condition, then_block, &then_args, else_block, &else_args);
                    }
                }
                NativeTerminator::Return { value, .. } => {
                    let value = *values
                        .get(value)
                        .context("Cranelift return value missing")?;
                    if polling_entry {
                        let plan = polling_safepoints
                            .as_ref()
                            .expect("safepoint plan for polling entry");
                        let return_safepoint_id = *plan
                            .return_safepoints
                            .get(&block.id)
                            .context("Cranelift return has no OGM-65 function-return map")?;
                        let completed_work = u32::try_from(block.instructions.len())
                            .context("native return work count exceeds u32")?
                            .checked_add(1)
                            .context("native return work count overflow")?;
                        ensure!(
                            completed_work <= 64,
                            "native return block requires {completed_work} work units before return; maximum is 64"
                        );
                        emit_runtime_poll!(return_safepoint_id, completed_work, 0_i64);
                        let result_pointer = result_pointer.expect("result slot for polling entry");
                        builder
                            .ins()
                            .store(MemFlagsData::new(), value, result_pointer, 0);
                        let status = builder.ins().iconst(types::I32, 0);
                        builder.ins().return_(&[status]);
                    } else {
                        builder.ins().return_(&[value]);
                    }
                }
                NativeTerminator::Unreachable { .. } => {
                    ensure!(
                        !polling_entry,
                        "polling-aware native F64 entries cannot contain unreachable CFG blocks"
                    );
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

/// Compile one shared native plan into an LLVM PIC object.
pub fn compile_cranelift_f64x2_selection_kernel(
    function: &NativeFunction,
    path: &Path,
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
    let isa = cranelift_native::builder()
        .map_err(|error| anyhow!(error))?
        .finish(flags)?;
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
