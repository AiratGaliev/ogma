//! Backend-generated native GC proof driven by the verified OGM-63 Core IR lowering plan.
//!
//! The allocation proof accepts a one-block ObjectRef copy or a Runtime object
//! allocation with a managed input live across the allocation boundary. A separate
//! four-block CFG-join proof exercises two branch predecessors and their root-slot
//! transfers. Types, function identity, slot assignment and every safepoint
//! ID/live-set are derived from the NativeFunction produced by lower_function;
//! no root map is authored independently by this backend module.

use crate::core_ir_lowering::{
    MAX_NATIVE_HOST_CALL_ARGUMENTS, MAX_NATIVE_JS_CALL_ARGUMENTS, MAX_NATIVE_PROPERTY_KEY_BYTES,
    NativeComparison, NativeFunction, NativeObjectKind, NativeOperation, NativeTerminator,
    NativeType, verify_native_function,
};
use anyhow::{Context as _, Result, anyhow, ensure};
use cranelift_codegen::{
    ir::{AbiParam, InstBuilder, UserFuncName, condcodes::FloatCC, types},
    settings::{self, Configurable},
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, Linkage, Module, default_libcall_names};
use cranelift_object::{ObjectBuilder, ObjectModule};
use inkwell::{
    AddressSpace, FloatPredicate, IntPredicate, OptimizationLevel,
    context::Context,
    module::Linkage as LlvmLinkage,
    targets::{CodeModel, FileType, InitializationConfig, RelocMode, Target, TargetMachine},
    types::BasicMetadataTypeEnum,
    values::BasicMetadataValueEnum,
};
use ogma_embedding::{OgmaNativeRootSlotV1, OgmaStatus};
use std::{fs, path::Path};

pub const ENTRY_SYMBOL: &str = "ogma_ogm65_gc_probe";
pub const METADATA_SYMBOL: &str = "ogma_ogm65_native_gc_metadata";
pub const PROPERTY_ENTRY_SYMBOL: &str = "ogma_ogm65_property_probe";
pub const PROPERTY_METADATA_SYMBOL: &str = "ogma_ogm65_property_gc_metadata";
pub const PROPERTY_WRITE_ENTRY_SYMBOL: &str = "ogma_ogm65_property_write_probe";
pub const PROPERTY_WRITE_METADATA_SYMBOL: &str = "ogma_ogm65_property_write_gc_metadata";
pub const CFG_JOIN_ENTRY_SYMBOL: &str = "ogma_ogm65_cfg_join_probe";
pub const CFG_JOIN_METADATA_SYMBOL: &str = "ogma_ogm65_cfg_gc_metadata";
pub const COLLECT_FLAG: u32 = 1;

const METADATA_MAGIC: &[u8; 8] = b"OGMGC01\0";
const METADATA_HEADER_BYTES: u32 = 32;
const INLINE_MAP_BYTES: u32 = 24;
const ROOT_SLOT_BYTES: i64 = std::mem::size_of::<OgmaNativeRootSlotV1>() as i64;
const ROOT_VALUE_OFFSET: i64 = 8;

/// The small OGMGC01 map record embedded in both candidate objects.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeGcMetadataMap {
    pub id: u32,
    pub live_slots: Vec<u32>,
}

/// Managed operation covered by the linked native GC proof.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeGcOperationKind {
    /// Non-allocating reference copy with explicit before/after GC safepoints.
    Copy,
    /// Runtime-managed object allocation while the native caller frame remains rooted.
    ObjectCreate,
    /// Static named-property lookup delegated to the shared Runtime.
    GetProperty,
    /// Static named-property write delegated to the shared Runtime.
    SetProperty,
}

/// Validated codegen inputs derived from the real native lowering output.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeGcCodegenPlan {
    pub function_id: u64,
    pub root_slot_count: u32,
    pub operation_kind: NativeGcOperationKind,
    pub operation_id: String,
    /// Static UTF-8 key embedded in the property-read/write native object.
    pub property_key: Option<String>,
    /// Assigned-value SSA identity for the property-write profile.
    pub property_value: Option<String>,
    pub entry: NativeGcMetadataMap,
    pub before_operation: NativeGcMetadataMap,
    pub after_operation: NativeGcMetadataMap,
    pub function_return: NativeGcMetadataMap,
    pub cleanup: NativeGcMetadataMap,
}

/// Exact Core IR-derived ABI, root-slot and completion plan for a single `js.call`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeReentrantCallPlan {
    /// Stable Runtime native frame identity derived from the Core IR function ID.
    pub function_id: u64,
    /// Complete slot reservation, including the call result.
    pub root_slot_count: u32,
    /// Stable Core IR call/construct instruction identity.
    pub operation_id: String,
    /// True when this plan uses the standard Runtime construction ABI.
    pub is_construct: bool,
    /// True when this plan invokes one statically linked Host capability (ABI 1.8).
    pub is_host_call: bool,
    /// Stable capability name embedded in the native object.
    pub capability: Option<String>,
    /// Collision-checked identity resolved through the active HostFunctionRegistry.
    pub capability_identity: Option<u64>,
    /// Function SSA identity used as the callee.
    pub callee: String,
    /// Function SSA identity used as explicit `thisArg`.
    pub this_value: String,
    /// Explicit argument SSA identities, in evaluation order.
    pub arguments: Vec<String>,
    /// Native result SSA identity.
    pub result: String,
    /// Root slot receiving the Runtime completion value before return.
    pub result_slot: u32,
    /// Complete SSA-to-slot mapping used to materialize ABI input root records.
    pub root_slots: Vec<super::core_ir_lowering::native_gc_liveness::NativeGcRootValue>,
    /// Ordered entry live roots.
    pub entry: NativeGcMetadataMap,
    /// Exact live roots immediately before the call helper.
    pub before_call: NativeGcMetadataMap,
    /// Exact result root after call completion.
    pub after_call: NativeGcMetadataMap,
    /// Exact result root at function return.
    pub function_return: NativeGcMetadataMap,
    /// Empty map used immediately before frame teardown.
    pub cleanup: NativeGcMetadataMap,
    /// All five maps in the descriptor's stable order.
    pub ordered_safepoints: Vec<NativeGcMetadataMap>,
}

/// Return an arity that is guaranteed to differ from the valid native entry arity.
///
/// The Runtime host uses this to prove that each generated call/construct entry
/// rejects malformed invocation before registering a native frame. Zero-argument
/// profiles need one extra argument rather than saturating subtraction to zero.
///
/// This source module is included by both the object linker and the separate
/// Runtime host binary; only the host binary consumes this helper.
#[allow(dead_code)]
pub(super) fn invalid_probe_argument_count(argument_count: usize) -> u64 {
    if argument_count == 0 {
        1
    } else {
        (argument_count - 1) as u64
    }
}

fn map_by_kind(
    function: &NativeFunction,
    kind: &str,
    instruction: Option<&str>,
) -> Result<NativeGcMetadataMap> {
    let matches = function
        .gc_frame
        .safepoints
        .iter()
        .filter(|map| {
            format!("{:?}", map.kind) == kind && map.instruction_id.as_deref() == instruction
        })
        .collect::<Vec<_>>();
    ensure!(
        matches.len() == 1,
        "expected exactly one {kind} safepoint, found {}",
        matches.len()
    );
    let map = matches[0];
    Ok(NativeGcMetadataMap {
        id: map.id,
        live_slots: map.live_slots.clone(),
    })
}

fn live_values_for_map<'a>(
    function: &'a NativeFunction,
    map: &NativeGcMetadataMap,
) -> Result<&'a [String]> {
    let matches = function
        .gc_frame
        .safepoints
        .iter()
        .filter(|safepoint| safepoint.id == map.id)
        .collect::<Vec<_>>();
    ensure!(
        matches.len() == 1,
        "expected exactly one Core IR liveness map for safepoint {}, found {}",
        map.id,
        matches.len()
    );
    Ok(&matches[0].live_values)
}

/// Build the exact one-call ABI and shadow-root plan from a verified Core IR lowering result.
pub fn build_reentrant_call_codegen_plan(
    function: &NativeFunction,
) -> Result<NativeReentrantCallPlan> {
    verify_native_function(function).context("verify Core IR-derived reentrant call plan")?;
    ensure!(
        function.return_type == NativeType::GcRef,
        "OGM-66 call result must use an opaque managed handle"
    );
    ensure!(
        function.blocks.len() == 1,
        "OGM-66 call proof requires one block"
    );
    let block = &function.blocks[0];
    ensure!(
        block.instructions.len() == 1,
        "OGM-66 call proof requires exactly one Core IR operation"
    );
    let instruction = &block.instructions[0];
    let NativeOperation::JsCall {
        callee,
        this_value,
        arguments,
    } = &instruction.operation
    else {
        anyhow::bail!("OGM-66 proof requires the verified NativeOperation::JsCall");
    };
    ensure!(
        function.parameters.len() == arguments.len() + 2
            && arguments.len() <= MAX_NATIVE_JS_CALL_ARGUMENTS,
        "OGM-66 call proof requires callee, thisArg and at most six explicit arguments"
    );
    ensure!(
        instruction.core_ir_operation == "js.call" && instruction.result_type == NativeType::GcRef
    );
    ensure!(
        function
            .parameters
            .iter()
            .all(|parameter| parameter.value_type == NativeType::GcRef)
            && function.parameters[0].id == *callee
            && function.parameters[1].id == *this_value
            && function.parameters[2..]
                .iter()
                .zip(arguments)
                .all(|(parameter, argument)| parameter.id == *argument),
        "OGM-66 native parameter order must be [callee, thisArg, ...arguments]"
    );
    ensure!(
        matches!(&block.terminator, NativeTerminator::Return { value, .. } if value == &instruction.result),
        "OGM-66 call proof must return the call completion value directly"
    );

    let entry = map_by_kind(function, "FunctionEntry", None)?;
    let before_call = map_by_kind(function, "InstructionBefore", Some(&instruction.id))?;
    let after_call = map_by_kind(function, "InstructionAfter", Some(&instruction.id))?;
    let function_return = map_by_kind(function, "FunctionReturn", None)?;
    let cleanup = map_by_kind(function, "FrameCleanup", None)?;
    let mut expected_inputs = vec![callee.clone(), this_value.clone()];
    expected_inputs.extend(arguments.iter().cloned());
    expected_inputs.sort();
    ensure!(live_values_for_map(function, &entry)? == expected_inputs);
    ensure!(live_values_for_map(function, &before_call)? == expected_inputs);
    ensure!(
        entry.live_slots == before_call.live_slots
            && entry.live_slots.len() == expected_inputs.len()
            && function.gc_frame.root_slot_count == expected_inputs.len() as u32 + 1
    );
    let expected_result = std::slice::from_ref(&instruction.result);
    ensure!(
        live_values_for_map(function, &after_call)? == expected_result
            && after_call.live_slots.len() == 1
    );
    ensure!(live_values_for_map(function, &function_return)? == expected_result);
    ensure!(function_return.live_slots == after_call.live_slots);
    ensure!(live_values_for_map(function, &cleanup)?.is_empty() && cleanup.live_slots.is_empty());
    ensure!(
        function.gc_frame.root_slot_count == expected_inputs.len() as u32 + 1
            && function.gc_frame.safepoints.len() == 5
    );
    let result_slot = function
        .gc_frame
        .roots
        .iter()
        .find(|root| root.value_id == instruction.result)
        .map(|root| root.slot)
        .context("Core IR liveness omitted the returned call-result root slot")?;
    ensure!(after_call.live_slots == [result_slot]);

    let ordered_safepoints = vec![
        entry.clone(),
        before_call.clone(),
        after_call.clone(),
        function_return.clone(),
        cleanup.clone(),
    ];
    Ok(NativeReentrantCallPlan {
        function_id: function.gc_frame.function_id,
        root_slot_count: function.gc_frame.root_slot_count,
        operation_id: instruction.id.clone(),
        is_construct: false,
        is_host_call: false,
        capability: None,
        capability_identity: None,
        callee: callee.clone(),
        this_value: this_value.clone(),
        arguments: arguments.clone(),
        result: instruction.result.clone(),
        result_slot,
        root_slots: function.gc_frame.roots.clone(),
        entry,
        before_call,
        after_call,
        function_return,
        cleanup,
        ordered_safepoints,
    })
}

/// Build the Runtime construction ABI plan for standard new C(...args).
///
/// The canonical Core IR uses the same constructor value for constructor and
/// newTarget. Different newTarget values remain on portable OGMB.
pub fn build_reentrant_construct_codegen_plan(
    function: &NativeFunction,
) -> Result<NativeReentrantCallPlan> {
    verify_native_function(function).context("verify Core IR-derived reentrant construct plan")?;
    ensure!(
        function.return_type == NativeType::GcRef,
        "OGM-66 construct result must use an opaque managed handle"
    );
    ensure!(
        function.blocks.len() == 1,
        "OGM-66 construct proof requires one block"
    );
    let block = &function.blocks[0];
    ensure!(
        block.instructions.len() == 1,
        "OGM-66 construct proof requires exactly one Core IR operation"
    );
    let instruction = &block.instructions[0];
    let NativeOperation::JsConstruct {
        constructor,
        arguments,
    } = &instruction.operation
    else {
        anyhow::bail!("OGM-66 proof requires the verified NativeOperation::JsConstruct");
    };
    ensure!(
        function.parameters.len() == arguments.len() + 1
            && arguments.len() <= MAX_NATIVE_JS_CALL_ARGUMENTS,
        "OGM-66 construct proof requires a constructor and at most six explicit arguments"
    );
    ensure!(
        instruction.core_ir_operation == "js.construct"
            && instruction.result_type == NativeType::GcRef
            && instruction.operands.len() == arguments.len() + 2
            && instruction.operands[0] == *constructor
            && instruction.operands[1] == *constructor
            && instruction.operands[2..] == arguments[..],
        "OGM-66 construct proof requires the standard same-constructor newTarget ABI"
    );
    ensure!(
        function
            .parameters
            .iter()
            .all(|parameter| parameter.value_type == NativeType::GcRef)
            && function.parameters[0].id == *constructor
            && function.parameters[1..]
                .iter()
                .zip(arguments)
                .all(|(parameter, argument)| parameter.id == *argument),
        "OGM-66 native construct parameter order must be [constructor, ...arguments]"
    );
    ensure!(
        matches!(&block.terminator, NativeTerminator::Return { value, .. } if value == &instruction.result),
        "OGM-66 construct proof must return the construction completion value directly"
    );

    let entry = map_by_kind(function, "FunctionEntry", None)?;
    let before_call = map_by_kind(function, "InstructionBefore", Some(&instruction.id))?;
    let after_call = map_by_kind(function, "InstructionAfter", Some(&instruction.id))?;
    let function_return = map_by_kind(function, "FunctionReturn", None)?;
    let cleanup = map_by_kind(function, "FrameCleanup", None)?;
    let mut expected_inputs = vec![constructor.clone()];
    expected_inputs.extend(arguments.iter().cloned());
    expected_inputs.sort();
    ensure!(live_values_for_map(function, &entry)? == expected_inputs);
    ensure!(live_values_for_map(function, &before_call)? == expected_inputs);
    ensure!(
        entry.live_slots == before_call.live_slots
            && entry.live_slots.len() == expected_inputs.len()
            && function.gc_frame.root_slot_count == expected_inputs.len() as u32 + 1
    );
    let expected_result = std::slice::from_ref(&instruction.result);
    ensure!(
        live_values_for_map(function, &after_call)? == expected_result
            && after_call.live_slots.len() == 1
    );
    ensure!(live_values_for_map(function, &function_return)? == expected_result);
    ensure!(function_return.live_slots == after_call.live_slots);
    ensure!(live_values_for_map(function, &cleanup)?.is_empty() && cleanup.live_slots.is_empty());
    ensure!(
        function.gc_frame.root_slot_count == expected_inputs.len() as u32 + 1
            && function.gc_frame.safepoints.len() == 5
    );
    let result_slot = function
        .gc_frame
        .roots
        .iter()
        .find(|root| root.value_id == instruction.result)
        .map(|root| root.slot)
        .context("Core IR liveness omitted the returned construct-result root slot")?;
    ensure!(after_call.live_slots == [result_slot]);

    let ordered_safepoints = vec![
        entry.clone(),
        before_call.clone(),
        after_call.clone(),
        function_return.clone(),
        cleanup.clone(),
    ];
    Ok(NativeReentrantCallPlan {
        function_id: function.gc_frame.function_id,
        root_slot_count: function.gc_frame.root_slot_count,
        operation_id: instruction.id.clone(),
        is_construct: true,
        is_host_call: false,
        capability: None,
        capability_identity: None,
        callee: constructor.clone(),
        // Keep the call-shaped machine ABI; this register aliases the same
        // rooted constructor and never creates an additional live root slot.
        this_value: constructor.clone(),
        arguments: arguments.clone(),
        result: instruction.result.clone(),
        result_slot,
        root_slots: function.gc_frame.roots.clone(),
        entry,
        before_call,
        after_call,
        function_return,
        cleanup,
        ordered_safepoints,
    })
}

/// Build the bounded static host-capability call plan from verified Core IR.
pub fn build_reentrant_host_call_codegen_plan(
    function: &NativeFunction,
) -> Result<NativeReentrantCallPlan> {
    verify_native_function(function).context("verify Core IR-derived host call plan")?;
    ensure!(function.return_type == NativeType::GcRef);
    ensure!(function.blocks.len() == 1);
    let block = &function.blocks[0];
    ensure!(block.instructions.len() == 1);
    let instruction = &block.instructions[0];
    let NativeOperation::HostCall {
        capability,
        capability_identity,
        arguments,
    } = &instruction.operation
    else {
        anyhow::bail!("OGM-66 proof requires NativeOperation::HostCall");
    };
    ensure!(
        arguments.len() <= crate::core_ir_lowering::MAX_NATIVE_HOST_CALL_ARGUMENTS
            && function.parameters.len() == arguments.len()
            && function
                .parameters
                .iter()
                .all(|parameter| parameter.value_type == NativeType::GcRef)
            && function
                .parameters
                .iter()
                .zip(arguments)
                .all(|(parameter, argument)| parameter.id == *argument),
        "OGM-66 native host call parameters must exactly match the boxed static arguments"
    );
    ensure!(
        instruction.core_ir_operation == "host.call"
            && instruction.operands == *arguments
            && instruction.result_type == NativeType::GcRef
            && *capability_identity == ogma_embedding::stable_host_capability_identity(capability)
            && matches!(&block.terminator, NativeTerminator::Return { value, .. } if value == &instruction.result),
        "OGM-66 static host-call ABI or return contract is inconsistent"
    );
    let entry = map_by_kind(function, "FunctionEntry", None)?;
    let before_call = map_by_kind(function, "InstructionBefore", Some(&instruction.id))?;
    let after_call = map_by_kind(function, "InstructionAfter", Some(&instruction.id))?;
    let function_return = map_by_kind(function, "FunctionReturn", None)?;
    let cleanup = map_by_kind(function, "FrameCleanup", None)?;
    let mut expected_inputs = arguments.clone();
    expected_inputs.sort();
    ensure!(live_values_for_map(function, &entry)? == expected_inputs);
    ensure!(live_values_for_map(function, &before_call)? == expected_inputs);
    ensure!(
        entry.live_slots == before_call.live_slots
            && entry.live_slots.len() == expected_inputs.len()
            && function.gc_frame.root_slot_count == expected_inputs.len() as u32 + 1
    );
    let expected_result = std::slice::from_ref(&instruction.result);
    ensure!(
        live_values_for_map(function, &after_call)? == expected_result
            && after_call.live_slots.len() == 1
    );
    ensure!(live_values_for_map(function, &function_return)? == expected_result);
    ensure!(function_return.live_slots == after_call.live_slots);
    ensure!(live_values_for_map(function, &cleanup)?.is_empty() && cleanup.live_slots.is_empty());
    ensure!(function.gc_frame.safepoints.len() == 5);
    let result_slot = function
        .gc_frame
        .roots
        .iter()
        .find(|root| root.value_id == instruction.result)
        .map(|root| root.slot)
        .context("Core IR liveness omitted the returned host-call result root slot")?;
    ensure!(after_call.live_slots == [result_slot]);
    Ok(NativeReentrantCallPlan {
        function_id: function.gc_frame.function_id,
        root_slot_count: function.gc_frame.root_slot_count,
        operation_id: instruction.id.clone(),
        is_construct: false,
        is_host_call: true,
        capability: Some(capability.clone()),
        capability_identity: Some(*capability_identity),
        callee: String::new(),
        this_value: String::new(),
        arguments: arguments.clone(),
        result: instruction.result.clone(),
        result_slot,
        root_slots: function.gc_frame.roots.clone(),
        entry: entry.clone(),
        before_call: before_call.clone(),
        after_call: after_call.clone(),
        function_return: function_return.clone(),
        cleanup: cleanup.clone(),
        ordered_safepoints: vec![entry, before_call, after_call, function_return, cleanup],
    })
}

/// Validate one of the deliberately narrow native GC profiles implemented by
/// the real selected-backend object generator.
pub fn build_codegen_plan(function: &NativeFunction) -> Result<NativeGcCodegenPlan> {
    verify_native_function(function).context("verify Core IR-derived native function")?;
    ensure!(
        matches!(function.parameters.len(), 1 | 2),
        "GC proof supports one managed entry parameter or a receiver/value pair"
    );
    ensure!(
        function
            .parameters
            .iter()
            .all(|parameter| parameter.value_type == NativeType::GcRef)
            && function.return_type == NativeType::GcRef,
        "GC proof requires opaque GcRef inputs and return type"
    );
    ensure!(
        function.blocks.len() == 1,
        "GC proof currently supports one basic block"
    );
    let block = &function.blocks[0];
    let (
        operation_kind,
        operation_id,
        source_value,
        destination_value,
        property_key,
        property_value,
    ) = match block.instructions.as_slice() {
        [instruction] => match &instruction.operation {
            NativeOperation::Copy { value } => {
                ensure!(
                    instruction.core_ir_operation == "js.copy"
                        && instruction.operands.len() == 1
                        && instruction.operands[0] == *value
                        && instruction.result_type == function.return_type,
                    "lowered operation is not a representation-preserving GC reference copy"
                );
                ensure!(
                    matches!(&block.terminator, NativeTerminator::Return { value: returned, .. } if returned == &instruction.result),
                    "GC copy proof expects the copied reference to be returned"
                );
                (
                    NativeGcOperationKind::Copy,
                    instruction.id.clone(),
                    value.clone(),
                    instruction.result.clone(),
                    None,
                    None,
                )
            }
            NativeOperation::GetProperty {
                object,
                key,
                receiver_kind,
            } => {
                ensure!(
                    instruction.core_ir_operation == "js.get_property"
                        && instruction.operands == vec![object.clone()]
                        && instruction.result_type == function.return_type
                        && instruction
                            .attributes
                            .get("key")
                            .and_then(serde_json::Value::as_str)
                            == Some(key.as_str())
                        && key.len() <= MAX_NATIVE_PROPERTY_KEY_BYTES
                        && matches!(
                            receiver_kind,
                            NativeObjectKind::Object
                                | NativeObjectKind::Array
                                | NativeObjectKind::Function
                        )
                        && instruction.effects.may_allocate
                        && instruction.effects.may_gc
                        && instruction.effects.may_throw
                        && !instruction.effects.may_suspend
                        && instruction.effects.may_call_host
                        && instruction.effects.may_reenter
                        && instruction.effects.may_mutate_shape,
                    "property-read proof requires a GC-capable static-key Runtime helper"
                );
                ensure!(
                    matches!(&block.terminator, NativeTerminator::Return { value: returned, .. } if returned == &instruction.result),
                    "property-read proof expects the lookup result to be returned"
                );
                (
                    NativeGcOperationKind::GetProperty,
                    instruction.id.clone(),
                    object.clone(),
                    instruction.result.clone(),
                    Some(key.clone()),
                    None,
                )
            }
            NativeOperation::SetProperty {
                object,
                value,
                key,
                receiver_kind,
            } => {
                ensure!(
                    function.parameters.len() == 2
                        && function.parameters[0].id == *object
                        && function.parameters[1].id == *value
                        && instruction.core_ir_operation == "js.set_property"
                        && instruction.operands == vec![object.clone(), value.clone()]
                        && instruction.result_type == function.return_type
                        && instruction
                            .attributes
                            .get("key")
                            .and_then(serde_json::Value::as_str)
                            == Some(key.as_str())
                        && key.len() <= MAX_NATIVE_PROPERTY_KEY_BYTES
                        && matches!(
                            receiver_kind,
                            NativeObjectKind::Object
                                | NativeObjectKind::Array
                                | NativeObjectKind::Function
                        )
                        && instruction.effects.may_allocate
                        && instruction.effects.may_gc
                        && instruction.effects.may_throw
                        && !instruction.effects.may_suspend
                        && instruction.effects.may_call_host
                        && instruction.effects.may_reenter
                        && instruction.effects.may_mutate_shape,
                    "property-write proof requires a boxed receiver/value pair and a GC-capable static-key Runtime helper"
                );
                ensure!(
                    matches!(&block.terminator, NativeTerminator::Return { value: returned, .. } if returned == &instruction.result),
                    "property-write proof expects the assigned value to be returned"
                );
                (
                    NativeGcOperationKind::SetProperty,
                    instruction.id.clone(),
                    object.clone(),
                    instruction.result.clone(),
                    Some(key.clone()),
                    Some(value.clone()),
                )
            }
            _ => anyhow::bail!(
                "GC single-operation proof requires a copy or static property read/write"
            ),
        },
        [allocation, keep_input_live] => {
            ensure!(
                matches!(&allocation.operation, NativeOperation::ObjectCreate)
                    && allocation.core_ir_operation == "js.object_create"
                    && allocation.operands.is_empty()
                    && allocation.result_type == NativeType::GcRef
                    && allocation.effects.may_allocate
                    && allocation.effects.may_gc,
                "allocation proof requires a GC-capable Runtime object-create helper"
            );
            let NativeOperation::Copy { value } = &keep_input_live.operation else {
                anyhow::bail!("allocation proof requires a post-allocation input copy");
            };
            ensure!(
                keep_input_live.core_ir_operation == "js.copy"
                    && keep_input_live.operands == vec![function.parameters[0].id.clone()]
                    && value == &function.parameters[0].id
                    && keep_input_live.result_type == NativeType::GcRef
                    && !keep_input_live.effects.is_effectful(),
                "allocation proof must keep its managed argument live through the allocation"
            );
            ensure!(
                matches!(&block.terminator, NativeTerminator::Return { value: returned, .. } if returned == &allocation.result),
                "allocation proof must return the Runtime-created object"
            );
            (
                NativeGcOperationKind::ObjectCreate,
                allocation.id.clone(),
                function.parameters[0].id.clone(),
                allocation.result.clone(),
                None,
                None,
            )
        }
        _ => anyhow::bail!(
            "GC proof accepts a copy, static property read/write or allocation-plus-live-input profile"
        ),
    };

    let entry = map_by_kind(function, "FunctionEntry", None)?;
    let before_operation = map_by_kind(function, "InstructionBefore", Some(&operation_id))?;
    let after_operation = map_by_kind(function, "InstructionAfter", Some(&operation_id))?;
    let function_return = map_by_kind(function, "FunctionReturn", None)?;
    let cleanup = map_by_kind(function, "FrameCleanup", None)?;

    let source = function
        .gc_frame
        .roots
        .iter()
        .find(|root| root.value_id == source_value)
        .context("native GC liveness omitted the operation source")?;
    let destination = function
        .gc_frame
        .roots
        .iter()
        .find(|root| root.value_id == destination_value)
        .context("native GC liveness omitted the operation destination")?;
    let assigned_value = property_value
        .as_ref()
        .map(|value_id| {
            function
                .gc_frame
                .roots
                .iter()
                .find(|root| root.value_id == *value_id)
                .with_context(|| "native GC liveness omitted the assigned property value")
        })
        .transpose()?;
    if operation_kind == NativeGcOperationKind::SetProperty {
        let assigned_value =
            assigned_value.context("property-write plan omitted its assigned value")?;
        ensure!(
            function.gc_frame.root_slot_count == 3
                && source.slot == 0
                && assigned_value.slot == 1
                && destination.slot == 2,
            "property-write proof expects receiver/value/result slots [0, 1, 2]"
        );
        ensure!(
            entry.live_slots == vec![source.slot, assigned_value.slot],
            "entry map must keep receiver and assigned value live"
        );
        ensure!(
            before_operation.live_slots == vec![source.slot, assigned_value.slot],
            "pre-write map must keep receiver and assigned value live"
        );
    } else {
        ensure!(
            function.gc_frame.root_slot_count == 2 && source.slot == 0 && destination.slot == 1,
            "proof expects source/destination slots [0, 1]"
        );
        ensure!(
            entry.live_slots == vec![source.slot],
            "entry map does not keep the argument live"
        );
        ensure!(
            before_operation.live_slots == vec![source.slot],
            "pre-operation map does not keep the managed input live"
        );
    }
    let expected_after = match operation_kind {
        NativeGcOperationKind::Copy
        | NativeGcOperationKind::GetProperty
        | NativeGcOperationKind::SetProperty => vec![destination.slot],
        NativeGcOperationKind::ObjectCreate => vec![source.slot, destination.slot],
    };
    ensure!(
        after_operation.live_slots == expected_after,
        "post-operation map does not describe the exact live managed references"
    );
    ensure!(
        function_return.live_slots == vec![destination.slot],
        "return map does not keep the result live"
    );
    ensure!(
        cleanup.live_slots.is_empty(),
        "frame cleanup map must be empty"
    );
    ensure!(
        function.gc_frame.safepoints.len() == 5,
        "single-operation proof expects entry, before, after, return and cleanup maps"
    );

    Ok(NativeGcCodegenPlan {
        function_id: function.gc_frame.function_id,
        root_slot_count: function.gc_frame.root_slot_count,
        operation_kind,
        operation_id,
        property_key,
        property_value,
        entry,
        before_operation,
        after_operation,
        function_return,
        cleanup,
    })
}

/// Validated branch/join codegen inputs derived from the same Core IR liveness plan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeGcCfgJoinPlan {
    pub function_id: u64,
    pub root_slot_count: u32,
    pub argument_slot: u32,
    pub left_parameter_slot: u32,
    pub right_parameter_slot: u32,
    pub merged_parameter_slot: u32,
    pub entry: NativeGcMetadataMap,
    pub entry_to_left: NativeGcMetadataMap,
    pub entry_to_right: NativeGcMetadataMap,
    pub left_entry: NativeGcMetadataMap,
    pub left_to_join: NativeGcMetadataMap,
    pub right_entry: NativeGcMetadataMap,
    pub right_to_join: NativeGcMetadataMap,
    pub join_entry: NativeGcMetadataMap,
    pub function_return: NativeGcMetadataMap,
    pub cleanup: NativeGcMetadataMap,
    /// Maps in the exact function-local ID order embedded in OGMGC01 metadata.
    pub ordered_safepoints: Vec<NativeGcMetadataMap>,
}

fn map_by_location(
    function: &NativeFunction,
    kind: &str,
    block_id: Option<&str>,
    edge_target: Option<&str>,
) -> Result<NativeGcMetadataMap> {
    let matches = function
        .gc_frame
        .safepoints
        .iter()
        .filter(|map| {
            format!("{:?}", map.kind) == kind
                && map.block_id.as_deref() == block_id
                && map.edge_target.as_deref() == edge_target
        })
        .collect::<Vec<_>>();
    ensure!(
        matches.len() == 1,
        "expected one {kind} map at block={block_id:?} edge={edge_target:?}, found {}",
        matches.len()
    );
    let map = matches[0];
    Ok(NativeGcMetadataMap {
        id: map.id,
        live_slots: map.live_slots.clone(),
    })
}

/// Validate a real native-lowerable branch with two managed-reference predecessors
/// and one shared join block. Every edge/block map is sourced from Core IR liveness.
pub fn build_cfg_join_codegen_plan(function: &NativeFunction) -> Result<NativeGcCfgJoinPlan> {
    verify_native_function(function).context("verify CFG-join native function")?;
    ensure!(
        function.parameters.len() == 3,
        "CFG join expects ObjectRef + two Number/F64 parameters"
    );
    ensure!(
        function.parameters[0].id == "arg"
            && function.parameters[0].value_type == NativeType::GcRef
            && function.parameters[1].id == "left"
            && function.parameters[1].value_type == NativeType::F64
            && function.parameters[2].id == "right"
            && function.parameters[2].value_type == NativeType::F64,
        "CFG join entry parameters do not match its managed-reference/number ABI"
    );
    ensure!(function.return_type == NativeType::GcRef);
    ensure!(
        function.blocks.len() == 4,
        "CFG join expects entry/left/right/join blocks"
    );
    let blocks = function
        .blocks
        .iter()
        .map(|block| (block.id.as_str(), block))
        .collect::<std::collections::HashMap<_, _>>();
    let entry = *blocks.get("entry").context("missing entry block")?;
    let left = *blocks.get("left").context("missing left block")?;
    let right = *blocks.get("right").context("missing right block")?;
    let join = *blocks.get("join").context("missing join block")?;

    ensure!(
        entry.instructions.len() == 1,
        "CFG entry expects one native branch-condition instruction"
    );
    let condition = &entry.instructions[0];
    ensure!(
        condition.id == "branch_condition"
            && condition.result == "take_left"
            && condition.result_type == NativeType::I1
            && condition.operands == ["left", "right"]
            && matches!(
                &condition.operation,
                NativeOperation::Compare {
                    comparison: NativeComparison::NumberEqual,
                    left,
                    right
                } if left == "left" && right == "right"
            ),
        "CFG condition must be a native Number/F64 less-than comparison"
    );
    ensure!(
        matches!(
            &entry.terminator,
            NativeTerminator::Branch {
                condition,
                then_target,
                then_arguments,
                else_target,
                else_arguments,
                ..
            } if condition == "take_left"
                && then_target == "left"
                && then_arguments == &["arg"]
                && else_target == "right"
                && else_arguments == &["arg"]
        ),
        "entry must branch to left/right and transfer the managed argument"
    );
    ensure!(
        left.parameters.len() == 1
            && left.parameters[0].id == "left_ref"
            && left.parameters[0].value_type == NativeType::GcRef
            && matches!(
                &left.terminator,
                NativeTerminator::Jump { target, arguments, .. }
                    if target == "join" && arguments == &["left_ref"]
            ),
        "left predecessor must forward left_ref to the common join"
    );
    ensure!(
        right.parameters.len() == 1
            && right.parameters[0].id == "right_ref"
            && right.parameters[0].value_type == NativeType::GcRef
            && matches!(
                &right.terminator,
                NativeTerminator::Jump { target, arguments, .. }
                    if target == "join" && arguments == &["right_ref"]
            ),
        "right predecessor must forward right_ref to the common join"
    );
    ensure!(
        join.parameters.len() == 1
            && join.parameters[0].id == "merged_ref"
            && join.parameters[0].value_type == NativeType::GcRef
            && matches!(
                &join.terminator,
                NativeTerminator::Return { value, .. } if value == "merged_ref"
            ),
        "join must return its merged managed-reference block parameter"
    );
    ensure!(
        left.instructions.is_empty()
            && right.instructions.is_empty()
            && join.instructions.is_empty(),
        "CFG proof limits predecessor and join blocks to root transfers"
    );

    let root_slot = |value: &str| -> Result<u32> {
        function
            .gc_frame
            .roots
            .iter()
            .find(|root| root.value_id == value)
            .map(|root| root.slot)
            .with_context(|| format!("Core IR liveness omitted root slot for {value}"))
    };
    let argument_slot = root_slot("arg")?;
    let left_parameter_slot = root_slot("left_ref")?;
    let right_parameter_slot = root_slot("right_ref")?;
    let merged_parameter_slot = root_slot("merged_ref")?;
    ensure!(
        function.gc_frame.root_slot_count == 4
            && argument_slot == 0
            && left_parameter_slot == 1
            && merged_parameter_slot == 2
            && right_parameter_slot == 3,
        "CFG join proof expects four deterministic SSA root slots [arg,left_ref,merged_ref,right_ref]"
    );

    let entry_map = map_by_location(function, "FunctionEntry", Some("entry"), None)?;
    let entry_to_left = map_by_location(function, "ControlFlowEdge", Some("entry"), Some("left"))?;
    let entry_to_right =
        map_by_location(function, "ControlFlowEdge", Some("entry"), Some("right"))?;
    let left_entry = map_by_location(function, "BlockEntry", Some("left"), None)?;
    let left_to_join = map_by_location(function, "ControlFlowEdge", Some("left"), Some("join"))?;
    let right_entry = map_by_location(function, "BlockEntry", Some("right"), None)?;
    let right_to_join = map_by_location(function, "ControlFlowEdge", Some("right"), Some("join"))?;
    let join_entry = map_by_location(function, "BlockEntry", Some("join"), None)?;
    let function_return = map_by_location(function, "FunctionReturn", Some("join"), None)?;
    let cleanup = map_by_location(function, "FrameCleanup", None, None)?;

    for (map, slots, label) in [
        (&entry_map, vec![argument_slot], "entry"),
        (&entry_to_left, vec![argument_slot], "entry->left"),
        (&entry_to_right, vec![argument_slot], "entry->right"),
        (&left_entry, vec![left_parameter_slot], "left entry"),
        (&left_to_join, vec![left_parameter_slot], "left->join"),
        (&right_entry, vec![right_parameter_slot], "right entry"),
        (&right_to_join, vec![right_parameter_slot], "right->join"),
        (&join_entry, vec![merged_parameter_slot], "join entry"),
        (
            &function_return,
            vec![merged_parameter_slot],
            "function return",
        ),
        (&cleanup, vec![], "frame cleanup"),
    ] {
        ensure!(
            map.live_slots == slots,
            "{label} map does not match its exact Core IR live roots"
        );
    }
    let expect_transfer =
        |map: &NativeGcMetadataMap, source: &str, destination: &str| -> Result<()> {
            let original = function
                .gc_frame
                .safepoints
                .iter()
                .find(|candidate| candidate.id == map.id)
                .context("missing Core IR safepoint for edge transfer")?;
            ensure!(
                original.edge_transfers.len() == 1
                    && original.edge_transfers[0].source_value_id == source
                    && original.edge_transfers[0].destination_value_id == destination
                    && original.edge_transfers[0].source_slot
                        != original.edge_transfers[0].destination_slot,
                "CFG edge {} -> {} does not carry the expected distinct root-slot transfer",
                source,
                destination
            );
            Ok(())
        };
    expect_transfer(&entry_to_left, "arg", "left_ref")?;
    expect_transfer(&entry_to_right, "arg", "right_ref")?;
    expect_transfer(&left_to_join, "left_ref", "merged_ref")?;
    expect_transfer(&right_to_join, "right_ref", "merged_ref")?;

    let ordered_safepoints = function
        .gc_frame
        .safepoints
        .iter()
        .map(|map| NativeGcMetadataMap {
            id: map.id,
            live_slots: map.live_slots.clone(),
        })
        .collect::<Vec<_>>();
    ensure!(
        ordered_safepoints.len() == 10,
        "CFG join proof expects ten distinct root maps"
    );
    let unique = ordered_safepoints
        .iter()
        .map(|map| map.id)
        .collect::<std::collections::HashSet<_>>();
    ensure!(
        unique.len() == ordered_safepoints.len(),
        "CFG join safepoint IDs are not unique"
    );

    Ok(NativeGcCfgJoinPlan {
        function_id: function.gc_frame.function_id,
        root_slot_count: function.gc_frame.root_slot_count,
        argument_slot,
        left_parameter_slot,
        right_parameter_slot,
        merged_parameter_slot,
        entry: entry_map,
        entry_to_left,
        entry_to_right,
        left_entry,
        left_to_join,
        right_entry,
        right_to_join,
        join_entry,
        function_return,
        cleanup,
        ordered_safepoints,
    })
}

/// Encode exact safepoint maps for the generated CFG join object.
pub fn cfg_join_metadata_bytes(plan: &NativeGcCfgJoinPlan) -> Result<Vec<u8>> {
    ensure!(plan.function_id != 0 && plan.root_slot_count == 4);
    let maps = &plan.ordered_safepoints;
    for map in maps {
        ensure!(map.live_slots.len() <= plan.root_slot_count as usize);
        ensure!(map.live_slots.windows(2).all(|pair| pair[0] < pair[1]));
        ensure!(
            map.live_slots
                .iter()
                .all(|slot| *slot < plan.root_slot_count)
        );
    }
    let total_size = METADATA_HEADER_BYTES
        .checked_add(INLINE_MAP_BYTES * maps.len() as u32)
        .ok_or_else(|| anyhow!("CFG join native GC metadata size overflow"))?;
    let mut bytes = Vec::with_capacity(total_size as usize);
    bytes.extend_from_slice(METADATA_MAGIC);
    bytes.extend_from_slice(&total_size.to_le_bytes());
    bytes.extend_from_slice(&1_u32.to_le_bytes());
    bytes.extend_from_slice(&plan.function_id.to_le_bytes());
    bytes.extend_from_slice(&plan.root_slot_count.to_le_bytes());
    bytes.extend_from_slice(&(maps.len() as u32).to_le_bytes());
    for map in maps {
        ensure!(
            map.live_slots.len() <= 1,
            "CFG join proof expects at most one live root slot per map"
        );
        bytes.extend_from_slice(&INLINE_MAP_BYTES.to_le_bytes());
        bytes.extend_from_slice(&map.id.to_le_bytes());
        bytes.extend_from_slice(&(map.live_slots.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        bytes.extend_from_slice(
            &map.live_slots
                .first()
                .copied()
                .unwrap_or_default()
                .to_le_bytes(),
        );
        bytes.extend_from_slice(&0_u32.to_le_bytes());
    }
    ensure!(bytes.len() == total_size as usize);
    Ok(bytes)
}

/// Encode the root-map metadata copied from the Core IR liveness plan.
pub fn metadata_bytes(plan: &NativeGcCodegenPlan) -> Result<Vec<u8>> {
    let maps = [
        &plan.entry,
        &plan.before_operation,
        &plan.after_operation,
        &plan.function_return,
        &plan.cleanup,
    ];
    ensure!(
        plan.function_id != 0 && matches!(plan.root_slot_count, 2 | 3),
        "native GC proof metadata supports two-slot profiles and three-slot property writes"
    );
    for map in maps {
        ensure!(
            map.live_slots.len() <= 2,
            "OGMGC01 stores at most two live slot indexes per safepoint map"
        );
        ensure!(map.live_slots.windows(2).all(|pair| pair[0] < pair[1]));
        ensure!(
            map.live_slots
                .iter()
                .all(|slot| *slot < plan.root_slot_count)
        );
    }
    let total_size = METADATA_HEADER_BYTES
        .checked_add(INLINE_MAP_BYTES * maps.len() as u32)
        .ok_or_else(|| anyhow!("native GC metadata size overflow"))?;
    let mut bytes = Vec::with_capacity(total_size as usize);
    bytes.extend_from_slice(METADATA_MAGIC);
    bytes.extend_from_slice(&total_size.to_le_bytes());
    bytes.extend_from_slice(&1_u32.to_le_bytes());
    bytes.extend_from_slice(&plan.function_id.to_le_bytes());
    bytes.extend_from_slice(&plan.root_slot_count.to_le_bytes());
    bytes.extend_from_slice(&(maps.len() as u32).to_le_bytes());
    for map in maps {
        bytes.extend_from_slice(&INLINE_MAP_BYTES.to_le_bytes());
        bytes.extend_from_slice(&map.id.to_le_bytes());
        bytes.extend_from_slice(&(map.live_slots.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        bytes.extend_from_slice(
            &map.live_slots
                .first()
                .copied()
                .unwrap_or_default()
                .to_le_bytes(),
        );
        bytes.extend_from_slice(
            &map.live_slots
                .get(1)
                .copied()
                .unwrap_or_default()
                .to_le_bytes(),
        );
    }
    ensure!(bytes.len() == total_size as usize);
    Ok(bytes)
}

fn imported_signature(
    module: &mut ObjectModule,
    symbol: &str,
    parameter_types: &[types::Type],
) -> Result<cranelift_module::FuncId> {
    let mut signature = module.make_signature();
    for ty in parameter_types {
        signature.params.push(AbiParam::new(*ty));
    }
    signature.returns.push(AbiParam::new(types::I32));
    Ok(module.declare_function(symbol, Linkage::Import, &signature)?)
}

/// Emit a Cranelift object whose map metadata and safepoint IDs come from function.gc_frame.
pub fn emit_cranelift(function: &NativeFunction, path: &Path) -> Result<()> {
    let plan = build_codegen_plan(function)?;
    let metadata_bytes = metadata_bytes(&plan)?;
    let (entry_symbol, metadata_symbol) = match plan.operation_kind {
        NativeGcOperationKind::GetProperty => (PROPERTY_ENTRY_SYMBOL, PROPERTY_METADATA_SYMBOL),
        NativeGcOperationKind::SetProperty => {
            (PROPERTY_WRITE_ENTRY_SYMBOL, PROPERTY_WRITE_METADATA_SYMBOL)
        }
        NativeGcOperationKind::Copy | NativeGcOperationKind::ObjectCreate => {
            (ENTRY_SYMBOL, METADATA_SYMBOL)
        }
    };
    let property_key_data = if let Some(key) = plan.property_key.as_deref() {
        let mut bytes = key.as_bytes().to_vec();
        bytes.push(0);
        Some(bytes)
    } else {
        None
    };
    let mut flag_builder = settings::builder();
    flag_builder.set("opt_level", "speed")?;
    flag_builder.set("is_pic", "true")?;
    let flags = settings::Flags::new(flag_builder);
    let isa = cranelift_native::builder()
        .map_err(|error| anyhow!(error))?
        .finish(flags)?;
    let frontend_config = isa.frontend_config();
    let mut module = ObjectModule::new(ObjectBuilder::new(
        isa,
        "ogma-65-native-gc",
        default_libcall_names(),
    )?);

    let property_key_data = if let Some(bytes) = property_key_data {
        let data = module.declare_data("ogma_ogm65_property_key", Linkage::Local, true, false)?;
        let mut description = DataDescription::new();
        description.define(bytes.into_boxed_slice());
        description.set_align(1);
        module.define_data(data, &description)?;
        Some(data)
    } else {
        None
    };

    let mut signature = module.make_signature();
    for _ in 0..6 {
        signature.params.push(AbiParam::new(types::I64));
    }
    signature.returns.push(AbiParam::new(types::I32));
    let function_id = module.declare_function(entry_symbol, Linkage::Export, &signature)?;

    let enter = imported_signature(
        &mut module,
        "ogma_native_frame_enter",
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I32,
            types::I64,
            types::I64,
            types::I64,
        ],
    )?;
    let release = imported_signature(
        &mut module,
        "ogma_context_release_value",
        &[types::I64, types::I64, types::I64],
    )?;
    let retain = imported_signature(
        &mut module,
        "ogma_native_frame_retain_root",
        &[types::I64, types::I64, types::I64, types::I32, types::I64],
    )?;
    let safepoint = imported_signature(
        &mut module,
        "ogma_native_frame_safepoint",
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I32,
            types::I32,
            types::I64,
            types::I64,
        ],
    )?;
    let leave = imported_signature(
        &mut module,
        "ogma_native_frame_leave",
        &[types::I64, types::I64, types::I64],
    )?;

    let mut context = module.make_context();
    context.func.name = UserFuncName::user(0, function_id.as_u32());
    context.func.signature = signature;
    let mut builder_context = FunctionBuilderContext::new();
    {
        let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
        let entry_block = builder.create_block();
        builder.append_block_params_for_function_params(entry_block);
        builder.switch_to_block(entry_block);
        let params = builder.block_params(entry_block).to_vec();
        let runtime = params[0];
        let context_handle = params[1];
        let descriptor = params[2];
        let roots = params[3];
        let frame_out = params[4];
        let result_handle = params[5];

        let root0_handle = builder.ins().iadd_imm_u(roots, ROOT_VALUE_OFFSET);
        let root1_entry = builder.ins().iadd_imm_u(roots, ROOT_SLOT_BYTES);
        let root1_handle = builder.ins().iadd_imm_u(root1_entry, ROOT_VALUE_OFFSET);
        let root2_entry = builder.ins().iadd_imm_u(roots, ROOT_SLOT_BYTES * 2);
        let root2_handle = builder.ins().iadd_imm_u(root2_entry, ROOT_VALUE_OFFSET);
        let one_root = builder.ins().iconst(types::I64, 1);
        let two_roots = builder.ins().iconst(types::I64, 2);
        let entry_roots = if plan.operation_kind == NativeGcOperationKind::SetProperty {
            two_roots
        } else {
            one_root
        };
        let no_roots = builder.ins().iconst(types::I64, 0);
        let collect = builder.ins().iconst(types::I32, COLLECT_FLAG as i64);
        let entry_safepoint = builder.ins().iconst(types::I32, plan.entry.id as i64);
        let before_safepoint = builder
            .ins()
            .iconst(types::I32, plan.before_operation.id as i64);
        let after_safepoint = builder
            .ins()
            .iconst(types::I32, plan.after_operation.id as i64);
        let return_safepoint = builder
            .ins()
            .iconst(types::I32, plan.function_return.id as i64);
        let cleanup_safepoint = builder.ins().iconst(types::I32, plan.cleanup.id as i64);
        let slot_zero = builder.ins().iconst(types::I32, 0);
        let slot_one = builder.ins().iconst(types::I32, 1);
        let slot_two = builder.ins().iconst(types::I32, 2);
        let mut aggregate = builder.ins().iconst(types::I32, 0);

        // Diagnostic-only sequence tag for the bounded property-read proof.
        // The callback decodes this marker back to the original ABI status.
        let mut helper_stage = 0_i64;
        let mut call_helper =
            |builder: &mut FunctionBuilder<'_>,
             module: &mut ObjectModule,
             helper: cranelift_module::FuncId,
             arguments: &[cranelift_codegen::ir::Value],
             _aggregate: cranelift_codegen::ir::Value| {
                helper_stage += 1;
                let reference = module.declare_func_in_func(helper, builder.func);
                let call = builder.ins().call(reference, arguments);
                let status = builder.inst_results(call)[0];
                let succeeded = builder.ins().icmp_imm_u(
                    cranelift_codegen::ir::condcodes::IntCC::Equal,
                    status,
                    0,
                );
                let success_block = builder.create_block();
                let failure_block = builder.create_block();
                builder
                    .ins()
                    .brif(succeeded, success_block, &[], failure_block, &[]);
                builder.switch_to_block(failure_block);
                // Stop immediately: a later allocation or collection must never run
                // after a failed frame registration or safepoint publication. The
                // active callback guard unwinds any frame that remains registered.
                let failure_status = if matches!(
                    plan.operation_kind,
                    NativeGcOperationKind::GetProperty | NativeGcOperationKind::SetProperty
                ) {
                    builder
                        .ins()
                        .iadd_imm_u(status, 0x4f47_0000_i64 | (helper_stage << 8))
                } else {
                    status
                };
                builder.ins().return_(&[failure_status]);
                builder.switch_to_block(success_block);
                builder.ins().iconst(types::I32, 0)
            };

        aggregate = call_helper(
            &mut builder,
            &mut module,
            enter,
            &[
                runtime,
                context_handle,
                descriptor,
                entry_safepoint,
                roots,
                entry_roots,
                frame_out,
            ],
            aggregate,
        );

        match plan.operation_kind {
            NativeGcOperationKind::Copy => {
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    release,
                    &[runtime, context_handle, root0_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    retain,
                    &[runtime, context_handle, frame_out, slot_zero, root0_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    safepoint,
                    &[
                        runtime,
                        context_handle,
                        frame_out,
                        before_safepoint,
                        collect,
                        roots,
                        one_root,
                    ],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    release,
                    &[runtime, context_handle, root0_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    retain,
                    &[runtime, context_handle, frame_out, slot_zero, root1_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    safepoint,
                    &[
                        runtime,
                        context_handle,
                        frame_out,
                        after_safepoint,
                        collect,
                        root1_entry,
                        one_root,
                    ],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    release,
                    &[runtime, context_handle, root1_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    retain,
                    &[runtime, context_handle, frame_out, slot_one, root1_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    safepoint,
                    &[
                        runtime,
                        context_handle,
                        frame_out,
                        return_safepoint,
                        collect,
                        root1_entry,
                        one_root,
                    ],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    retain,
                    &[runtime, context_handle, frame_out, slot_one, result_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    release,
                    &[runtime, context_handle, root1_handle],
                    aggregate,
                );
            }
            NativeGcOperationKind::GetProperty => {
                let get_property = imported_signature(
                    &mut module,
                    "ogma_context_get_property",
                    &[
                        types::I64,
                        types::I64,
                        types::I64,
                        types::I64,
                        types::I64,
                        types::I64,
                    ],
                )?;
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    release,
                    &[runtime, context_handle, root0_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    retain,
                    &[runtime, context_handle, frame_out, slot_zero, root0_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    safepoint,
                    &[
                        runtime,
                        context_handle,
                        frame_out,
                        before_safepoint,
                        collect,
                        roots,
                        one_root,
                    ],
                    aggregate,
                );
                let key_data =
                    property_key_data.context("property-read plan omitted its embedded key")?;
                let key_global = module.declare_data_in_func(key_data, builder.func);
                let key_pointer = builder.ins().symbol_value(types::I64, key_global);
                let key_length = builder.ins().iconst(
                    types::I64,
                    plan.property_key
                        .as_ref()
                        .context("property-read key is missing")?
                        .len() as i64,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    get_property,
                    &[
                        runtime,
                        context_handle,
                        root0_handle,
                        key_pointer,
                        key_length,
                        root1_handle,
                    ],
                    aggregate,
                );
                // The receiver is dead after the Runtime read. Drop its callback
                // handle before publishing the result-only live map at the next safepoint.
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    release,
                    &[runtime, context_handle, root0_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    safepoint,
                    &[
                        runtime,
                        context_handle,
                        frame_out,
                        after_safepoint,
                        collect,
                        root1_entry,
                        one_root,
                    ],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    safepoint,
                    &[
                        runtime,
                        context_handle,
                        frame_out,
                        return_safepoint,
                        collect,
                        root1_entry,
                        one_root,
                    ],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    retain,
                    &[runtime, context_handle, frame_out, slot_one, result_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    release,
                    &[runtime, context_handle, root1_handle],
                    aggregate,
                );
            }
            NativeGcOperationKind::SetProperty => {
                let set_property = imported_signature(
                    &mut module,
                    "ogma_context_set_property",
                    &[
                        types::I64,
                        types::I64,
                        types::I64,
                        types::I64,
                        types::I64,
                        types::I64,
                    ],
                )?;
                // Reacquire both boxed inputs from the registered native frame. They
                // remain live across the setter because the Runtime may allocate/collect.
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    release,
                    &[runtime, context_handle, root0_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    release,
                    &[runtime, context_handle, root1_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    retain,
                    &[runtime, context_handle, frame_out, slot_zero, root0_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    retain,
                    &[runtime, context_handle, frame_out, slot_one, root1_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    safepoint,
                    &[
                        runtime,
                        context_handle,
                        frame_out,
                        before_safepoint,
                        collect,
                        roots,
                        two_roots,
                    ],
                    aggregate,
                );
                let key_data =
                    property_key_data.context("property-write plan omitted its embedded key")?;
                let key_global = module.declare_data_in_func(key_data, builder.func);
                let key_pointer = builder.ins().symbol_value(types::I64, key_global);
                let key_length = builder.ins().iconst(
                    types::I64,
                    plan.property_key
                        .as_ref()
                        .context("property-write key is missing")?
                        .len() as i64,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    set_property,
                    &[
                        runtime,
                        context_handle,
                        root0_handle,
                        root1_handle,
                        key_pointer,
                        key_length,
                    ],
                    aggregate,
                );
                // Assignment evaluates to the assigned value. Publish a distinct SSA
                // result slot using the Runtime-owned frame value.
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    retain,
                    &[runtime, context_handle, frame_out, slot_one, root2_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    release,
                    &[runtime, context_handle, root0_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    release,
                    &[runtime, context_handle, root1_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    safepoint,
                    &[
                        runtime,
                        context_handle,
                        frame_out,
                        after_safepoint,
                        collect,
                        root2_entry,
                        one_root,
                    ],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    safepoint,
                    &[
                        runtime,
                        context_handle,
                        frame_out,
                        return_safepoint,
                        collect,
                        root2_entry,
                        one_root,
                    ],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    retain,
                    &[runtime, context_handle, frame_out, slot_two, result_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    release,
                    &[runtime, context_handle, root2_handle],
                    aggregate,
                );
            }
            NativeGcOperationKind::ObjectCreate => {
                let create_object = imported_signature(
                    &mut module,
                    "ogma_context_create_object",
                    &[types::I64, types::I64, types::I64],
                )?;
                // The incoming object is installed in the native frame before any GC-capable call.
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    release,
                    &[runtime, context_handle, root0_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    retain,
                    &[runtime, context_handle, frame_out, slot_zero, root0_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    safepoint,
                    &[
                        runtime,
                        context_handle,
                        frame_out,
                        before_safepoint,
                        collect,
                        roots,
                        one_root,
                    ],
                    aggregate,
                );
                // Runtime allocation may itself collect. The caller's native frame still
                // publishes the pre-allocation map containing the live input reference.
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    create_object,
                    &[runtime, context_handle, root1_handle],
                    aggregate,
                );
                // The allocation result is now a callback-scoped handle. Publish both
                // the live input and result in the exact post-allocation map before GC.
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    safepoint,
                    &[
                        runtime,
                        context_handle,
                        frame_out,
                        after_safepoint,
                        collect,
                        roots,
                        two_roots,
                    ],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    release,
                    &[runtime, context_handle, root0_handle],
                    aggregate,
                );
                // The input copy is a no-op alias; its last use has passed. Keep only
                // the allocated object live while transferring the function result.
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    safepoint,
                    &[
                        runtime,
                        context_handle,
                        frame_out,
                        return_safepoint,
                        collect,
                        root1_entry,
                        one_root,
                    ],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    retain,
                    &[runtime, context_handle, frame_out, slot_one, result_handle],
                    aggregate,
                );
                aggregate = call_helper(
                    &mut builder,
                    &mut module,
                    release,
                    &[runtime, context_handle, root1_handle],
                    aggregate,
                );
            }
        }

        aggregate = call_helper(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                cleanup_safepoint,
                collect,
                roots,
                no_roots,
            ],
            aggregate,
        );
        aggregate = call_helper(
            &mut builder,
            &mut module,
            leave,
            &[runtime, context_handle, frame_out],
            aggregate,
        );
        builder.ins().return_(&[aggregate]);
        builder.seal_all_blocks();
        builder.finalize(frontend_config);
    }
    module.define_function(function_id, &mut context)?;
    module.clear_context(&mut context);

    let metadata = module.declare_data(metadata_symbol, Linkage::Export, true, false)?;
    let mut description = DataDescription::new();
    description.define(metadata_bytes.into_boxed_slice());
    description.set_align(8);
    module.define_data(metadata, &description)?;
    fs::write(path, module.finish().emit()?)
        .with_context(|| format!("write Cranelift OGM-65 object {}", path.display()))?;
    Ok(())
}

fn llvm_helper_type<'ctx>(
    context: &'ctx Context,
    parameter_types: &[inkwell::types::BasicTypeEnum<'ctx>],
) -> inkwell::types::FunctionType<'ctx> {
    context.i32_type().fn_type(
        &parameter_types
            .iter()
            .map(|ty| (*ty).into())
            .collect::<Vec<BasicMetadataTypeEnum>>(),
        false,
    )
}

fn call_llvm_helper<'ctx>(
    builder: &inkwell::builder::Builder<'ctx>,
    context: &'ctx Context,
    function: inkwell::values::FunctionValue<'ctx>,
    arguments: &[BasicMetadataValueEnum<'ctx>],
    aggregate: inkwell::values::IntValue<'ctx>,
    name: &str,
) -> Result<inkwell::values::IntValue<'ctx>> {
    let value = builder
        .build_call(function, arguments, name)?
        .try_as_basic_value()
        .basic()
        .ok_or_else(|| anyhow!("LLVM helper {name} has no status result"))?
        .into_int_value();
    let caller = builder
        .get_insert_block()
        .and_then(|block| block.get_parent())
        .ok_or_else(|| anyhow!("LLVM helper {name} has no containing function"))?;
    let success_block = context.append_basic_block(caller, &format!("{name}_success"));
    let failure_block = context.append_basic_block(caller, &format!("{name}_failure"));
    let succeeded = builder.build_int_compare(
        IntPredicate::EQ,
        value,
        value.get_type().const_zero(),
        &format!("{name}_succeeded"),
    )?;
    builder.build_conditional_branch(succeeded, success_block, failure_block)?;
    builder.position_at_end(failure_block);
    // Do not run any later helper after root publication/registration failed:
    // it could allocate or collect while the live native roots are not published.
    // ActiveCContextGuard unwinds any frame that remains registered.
    builder.build_return(Some(&value))?;
    builder.position_at_end(success_block);
    Ok(aggregate.get_type().const_zero())
}

/// Emit the LLVM candidate from the same verified Core IR root-map plan.
pub fn emit_llvm(function: &NativeFunction, path: &Path) -> Result<()> {
    let plan = build_codegen_plan(function)?;
    let metadata_bytes = metadata_bytes(&plan)?;
    let (entry_symbol, metadata_symbol) = match plan.operation_kind {
        NativeGcOperationKind::GetProperty => (PROPERTY_ENTRY_SYMBOL, PROPERTY_METADATA_SYMBOL),
        NativeGcOperationKind::SetProperty => {
            (PROPERTY_WRITE_ENTRY_SYMBOL, PROPERTY_WRITE_METADATA_SYMBOL)
        }
        NativeGcOperationKind::Copy | NativeGcOperationKind::ObjectCreate => {
            (ENTRY_SYMBOL, METADATA_SYMBOL)
        }
    };
    Target::initialize_all(&InitializationConfig::default());
    let triple = TargetMachine::get_default_triple();
    let target = Target::from_triple(&triple).map_err(|error| anyhow!(error.to_string()))?;
    let cpu = TargetMachine::get_host_cpu_name();
    let features = TargetMachine::get_host_cpu_features();
    let cpu = cpu.to_str().context("LLVM host CPU name is not UTF-8")?;
    let features = features
        .to_str()
        .context("LLVM CPU features are not UTF-8")?;
    let machine = target
        .create_target_machine(
            &triple,
            cpu,
            features,
            OptimizationLevel::Default,
            RelocMode::PIC,
            CodeModel::Default,
        )
        .context("create LLVM target machine")?;
    let context = Context::create();
    let module = context.create_module("ogma_ogm65_native_gc");
    module.set_triple(&triple);
    module.set_data_layout(&machine.get_target_data().get_data_layout());
    let pointer = context.ptr_type(AddressSpace::default());
    let pointer_type: inkwell::types::BasicTypeEnum<'_> = pointer.into();
    let i32_type = context.i32_type();
    let i64_type = context.i64_type();
    let native_type = i32_type.fn_type(
        &[
            pointer.into(),
            pointer.into(),
            pointer.into(),
            pointer.into(),
            pointer.into(),
            pointer.into(),
        ],
        false,
    );
    let native = module.add_function(entry_symbol, native_type, None);
    let enter = module.add_function(
        "ogma_native_frame_enter",
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                i32_type.into(),
                pointer_type,
                i64_type.into(),
                pointer_type,
            ],
        ),
        None,
    );
    let release = module.add_function(
        "ogma_context_release_value",
        llvm_helper_type(&context, &[pointer_type, pointer_type, pointer_type]),
        None,
    );
    let retain = module.add_function(
        "ogma_native_frame_retain_root",
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                i32_type.into(),
                pointer_type,
            ],
        ),
        None,
    );
    let safepoint = module.add_function(
        "ogma_native_frame_safepoint",
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                i32_type.into(),
                i32_type.into(),
                pointer_type,
                i64_type.into(),
            ],
        ),
        None,
    );
    let leave = module.add_function(
        "ogma_native_frame_leave",
        llvm_helper_type(&context, &[pointer_type, pointer_type, pointer_type]),
        None,
    );

    let builder = context.create_builder();
    let block = context.append_basic_block(native, "entry");
    builder.position_at_end(block);
    let args = (0..6)
        .map(|index| native.get_nth_param(index).expect("native parameter"))
        .collect::<Vec<_>>();
    let runtime = args[0].into_pointer_value();
    let context_handle = args[1].into_pointer_value();
    let descriptor = args[2].into_pointer_value();
    let roots = args[3].into_pointer_value();
    let frame_out = args[4].into_pointer_value();
    let result_handle = args[5].into_pointer_value();
    let root0_handle = unsafe {
        builder.build_gep(
            context.i8_type(),
            roots,
            &[i64_type.const_int(ROOT_VALUE_OFFSET as u64, false)],
            "root0_handle",
        )?
    };
    let root1_entry = unsafe {
        builder.build_gep(
            context.i8_type(),
            roots,
            &[i64_type.const_int(ROOT_SLOT_BYTES as u64, false)],
            "root1_entry",
        )?
    };
    let root1_handle = unsafe {
        builder.build_gep(
            context.i8_type(),
            root1_entry,
            &[i64_type.const_int(ROOT_VALUE_OFFSET as u64, false)],
            "root1_handle",
        )?
    };
    let root2_entry = unsafe {
        builder.build_gep(
            context.i8_type(),
            roots,
            &[i64_type.const_int((ROOT_SLOT_BYTES * 2) as u64, false)],
            "root2_entry",
        )?
    };
    let root2_handle = unsafe {
        builder.build_gep(
            context.i8_type(),
            root2_entry,
            &[i64_type.const_int(ROOT_VALUE_OFFSET as u64, false)],
            "root2_handle",
        )?
    };
    let one_root = i64_type.const_int(1, false);
    let two_roots = i64_type.const_int(2, false);
    let entry_roots = if plan.operation_kind == NativeGcOperationKind::SetProperty {
        two_roots
    } else {
        one_root
    };
    let property_key_global = if let Some(key) = plan.property_key.as_deref() {
        let mut bytes = key.as_bytes().to_vec();
        bytes.push(0);
        let constants = bytes
            .iter()
            .map(|byte| context.i8_type().const_int(u64::from(*byte), false))
            .collect::<Vec<_>>();
        let global = module.add_global(
            context.i8_type().array_type(bytes.len() as u32),
            None,
            "ogma_ogm65_property_key",
        );
        global.set_linkage(LlvmLinkage::Private);
        global.set_constant(true);
        global.set_initializer(&context.i8_type().const_array(&constants));
        Some(global)
    } else {
        None
    };
    let no_roots = i64_type.const_zero();
    let collect = i32_type.const_int(COLLECT_FLAG as u64, false);
    let mut aggregate = i32_type.const_zero();

    aggregate = call_llvm_helper(
        &builder,
        &context,
        enter,
        &[
            runtime.into(),
            context_handle.into(),
            descriptor.into(),
            i32_type.const_int(plan.entry.id as u64, false).into(),
            roots.into(),
            entry_roots.into(),
            frame_out.into(),
        ],
        aggregate,
        "native_frame_enter",
    )?;

    match plan.operation_kind {
        NativeGcOperationKind::Copy => {
            aggregate = call_llvm_helper(
                &builder,
                &context,
                release,
                &[runtime.into(), context_handle.into(), root0_handle.into()],
                aggregate,
                "release_initial_handle",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                retain,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type.const_zero().into(),
                    root0_handle.into(),
                ],
                aggregate,
                "reacquire_root0_handle",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                safepoint,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type
                        .const_int(plan.before_operation.id as u64, false)
                        .into(),
                    collect.into(),
                    roots.into(),
                    one_root.into(),
                ],
                aggregate,
                "gc_before_copy",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                release,
                &[runtime.into(), context_handle.into(), root0_handle.into()],
                aggregate,
                "release_root0_handle",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                retain,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type.const_zero().into(),
                    root1_handle.into(),
                ],
                aggregate,
                "copy_reference_to_root1",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                safepoint,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type
                        .const_int(plan.after_operation.id as u64, false)
                        .into(),
                    collect.into(),
                    root1_entry.into(),
                    one_root.into(),
                ],
                aggregate,
                "gc_after_copy",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                release,
                &[runtime.into(), context_handle.into(), root1_handle.into()],
                aggregate,
                "release_copy_handle",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                retain,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type.const_int(1, false).into(),
                    root1_handle.into(),
                ],
                aggregate,
                "retain_return_value",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                safepoint,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type
                        .const_int(plan.function_return.id as u64, false)
                        .into(),
                    collect.into(),
                    root1_entry.into(),
                    one_root.into(),
                ],
                aggregate,
                "gc_at_return",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                retain,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type.const_int(1, false).into(),
                    result_handle.into(),
                ],
                aggregate,
                "transfer_return_handle",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                release,
                &[runtime.into(), context_handle.into(), root1_handle.into()],
                aggregate,
                "release_native_return_root_handle",
            )?;
        }
        NativeGcOperationKind::GetProperty => {
            let get_property = module.add_function(
                "ogma_context_get_property",
                llvm_helper_type(
                    &context,
                    &[
                        pointer_type,
                        pointer_type,
                        pointer_type,
                        pointer_type,
                        i64_type.into(),
                        pointer_type,
                    ],
                ),
                None,
            );
            aggregate = call_llvm_helper(
                &builder,
                &context,
                release,
                &[runtime.into(), context_handle.into(), root0_handle.into()],
                aggregate,
                "release_initial_receiver_handle",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                retain,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type.const_zero().into(),
                    root0_handle.into(),
                ],
                aggregate,
                "reacquire_receiver_root",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                safepoint,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type
                        .const_int(plan.before_operation.id as u64, false)
                        .into(),
                    collect.into(),
                    roots.into(),
                    one_root.into(),
                ],
                aggregate,
                "gc_before_named_property_read",
            )?;
            let key_global =
                property_key_global.context("property-read plan omitted its embedded key")?;
            let key_pointer = key_global.as_pointer_value();
            let key_length = i64_type.const_int(
                plan.property_key
                    .as_ref()
                    .context("property-read key is missing")?
                    .len() as u64,
                false,
            );
            aggregate = call_llvm_helper(
                &builder,
                &context,
                get_property,
                &[
                    runtime.into(),
                    context_handle.into(),
                    root0_handle.into(),
                    key_pointer.into(),
                    key_length.into(),
                    root1_handle.into(),
                ],
                aggregate,
                "runtime_named_property_read",
            )?;
            // The receiver is dead after the Runtime read. Drop its callback
            // handle before publishing the result-only live map at the next safepoint.
            aggregate = call_llvm_helper(
                &builder,
                &context,
                release,
                &[runtime.into(), context_handle.into(), root0_handle.into()],
                aggregate,
                "release_dead_receiver_root_handle",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                safepoint,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type
                        .const_int(plan.after_operation.id as u64, false)
                        .into(),
                    collect.into(),
                    root1_entry.into(),
                    one_root.into(),
                ],
                aggregate,
                "gc_after_named_property_read",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                safepoint,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type
                        .const_int(plan.function_return.id as u64, false)
                        .into(),
                    collect.into(),
                    root1_entry.into(),
                    one_root.into(),
                ],
                aggregate,
                "gc_at_named_property_return",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                retain,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type.const_int(1, false).into(),
                    result_handle.into(),
                ],
                aggregate,
                "transfer_named_property_return",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                release,
                &[runtime.into(), context_handle.into(), root1_handle.into()],
                aggregate,
                "release_named_property_result_handle",
            )?;
        }
        NativeGcOperationKind::SetProperty => {
            let set_property = module.add_function(
                "ogma_context_set_property",
                llvm_helper_type(
                    &context,
                    &[
                        pointer_type,
                        pointer_type,
                        pointer_type,
                        pointer_type,
                        pointer_type,
                        i64_type.into(),
                    ],
                ),
                None,
            );
            // Reacquire both boxed inputs from the registered native frame.
            aggregate = call_llvm_helper(
                &builder,
                &context,
                release,
                &[runtime.into(), context_handle.into(), root0_handle.into()],
                aggregate,
                "release_initial_receiver_handle",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                release,
                &[runtime.into(), context_handle.into(), root1_handle.into()],
                aggregate,
                "release_initial_assigned_value_handle",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                retain,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type.const_zero().into(),
                    root0_handle.into(),
                ],
                aggregate,
                "reacquire_receiver_root",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                retain,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type.const_int(1, false).into(),
                    root1_handle.into(),
                ],
                aggregate,
                "reacquire_assigned_value_root",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                safepoint,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type
                        .const_int(plan.before_operation.id as u64, false)
                        .into(),
                    collect.into(),
                    roots.into(),
                    two_roots.into(),
                ],
                aggregate,
                "gc_before_named_property_write",
            )?;
            let key_global =
                property_key_global.context("property-write plan omitted its embedded key")?;
            let key_pointer = key_global.as_pointer_value();
            let key_length = i64_type.const_int(
                plan.property_key
                    .as_ref()
                    .context("property-write key is missing")?
                    .len() as u64,
                false,
            );
            aggregate = call_llvm_helper(
                &builder,
                &context,
                set_property,
                &[
                    runtime.into(),
                    context_handle.into(),
                    root0_handle.into(),
                    root1_handle.into(),
                    key_pointer.into(),
                    key_length.into(),
                ],
                aggregate,
                "runtime_named_property_write",
            )?;
            // Assignment evaluates to its assigned value. Publish a separate SSA
            // result slot from the Runtime-owned second input before dropping it.
            aggregate = call_llvm_helper(
                &builder,
                &context,
                retain,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type.const_int(1, false).into(),
                    root2_handle.into(),
                ],
                aggregate,
                "publish_assigned_value_result",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                release,
                &[runtime.into(), context_handle.into(), root0_handle.into()],
                aggregate,
                "release_dead_receiver_root",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                release,
                &[runtime.into(), context_handle.into(), root1_handle.into()],
                aggregate,
                "release_assigned_value_input_root",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                safepoint,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type
                        .const_int(plan.after_operation.id as u64, false)
                        .into(),
                    collect.into(),
                    root2_entry.into(),
                    one_root.into(),
                ],
                aggregate,
                "gc_after_named_property_write",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                safepoint,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type
                        .const_int(plan.function_return.id as u64, false)
                        .into(),
                    collect.into(),
                    root2_entry.into(),
                    one_root.into(),
                ],
                aggregate,
                "gc_at_named_property_write_return",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                retain,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type.const_int(2, false).into(),
                    result_handle.into(),
                ],
                aggregate,
                "transfer_named_property_write_return",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                release,
                &[runtime.into(), context_handle.into(), root2_handle.into()],
                aggregate,
                "release_named_property_write_result_handle",
            )?;
        }
        NativeGcOperationKind::ObjectCreate => {
            let create_object = module.add_function(
                "ogma_context_create_object",
                llvm_helper_type(&context, &[pointer_type, pointer_type, pointer_type]),
                None,
            );
            aggregate = call_llvm_helper(
                &builder,
                &context,
                release,
                &[runtime.into(), context_handle.into(), root0_handle.into()],
                aggregate,
                "release_initial_argument_handle",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                retain,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type.const_zero().into(),
                    root0_handle.into(),
                ],
                aggregate,
                "reacquire_argument_root",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                safepoint,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type
                        .const_int(plan.before_operation.id as u64, false)
                        .into(),
                    collect.into(),
                    roots.into(),
                    one_root.into(),
                ],
                aggregate,
                "gc_before_object_allocation",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                create_object,
                &[runtime.into(), context_handle.into(), root1_handle.into()],
                aggregate,
                "runtime_object_create",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                safepoint,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type
                        .const_int(plan.after_operation.id as u64, false)
                        .into(),
                    collect.into(),
                    roots.into(),
                    two_roots.into(),
                ],
                aggregate,
                "gc_after_object_allocation",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                release,
                &[runtime.into(), context_handle.into(), root0_handle.into()],
                aggregate,
                "release_last_input_root",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                safepoint,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type
                        .const_int(plan.function_return.id as u64, false)
                        .into(),
                    collect.into(),
                    root1_entry.into(),
                    one_root.into(),
                ],
                aggregate,
                "gc_before_object_return",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                retain,
                &[
                    runtime.into(),
                    context_handle.into(),
                    frame_out.into(),
                    i32_type.const_int(1, false).into(),
                    result_handle.into(),
                ],
                aggregate,
                "transfer_allocated_object_return",
            )?;
            aggregate = call_llvm_helper(
                &builder,
                &context,
                release,
                &[runtime.into(), context_handle.into(), root1_handle.into()],
                aggregate,
                "release_allocated_object_handle",
            )?;
        }
    }

    aggregate = call_llvm_helper(
        &builder,
        &context,
        safepoint,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type.const_int(plan.cleanup.id as u64, false).into(),
            collect.into(),
            roots.into(),
            no_roots.into(),
        ],
        aggregate,
        "gc_at_frame_cleanup",
    )?;
    aggregate = call_llvm_helper(
        &builder,
        &context,
        leave,
        &[runtime.into(), context_handle.into(), frame_out.into()],
        aggregate,
        "native_frame_leave",
    )?;
    builder.build_return(Some(&aggregate))?;
    module
        .verify()
        .map_err(|error| anyhow!("LLVM OGM-65 module verification failed: {error}"))?;

    let array_type = context.i8_type().array_type(metadata_bytes.len() as u32);
    let metadata = module.add_global(array_type, None, metadata_symbol);
    let constants = metadata_bytes
        .iter()
        .map(|byte| context.i8_type().const_int(u64::from(*byte), false))
        .collect::<Vec<_>>();
    metadata.set_initializer(&context.i8_type().const_array(&constants));
    metadata.set_constant(true);
    metadata.set_linkage(LlvmLinkage::External);
    metadata.set_alignment(8);
    machine
        .write_to_file(&module, FileType::Object, path)
        .map_err(|error| anyhow!("write LLVM OGM-65 object {}: {error}", path.display()))?;
    Ok(())
}

/// Stable generated entry symbol for the bounded OGM-66 native→interpreter proof.
pub const REENTRANT_CALL_ENTRY_SYMBOL: &str = "ogma_ogm66_native_call_probe";
/// Embedded, independently checked Core IR-derived OGM-66 call-boundary metadata.
pub const REENTRANT_CALL_METADATA_SYMBOL: &str = "ogma_ogm66_native_call_metadata";
pub const REENTRANT_CALL_PUBLISH_SYMBOL: &str = "ogma_ogm66_publish_completion_root";
/// Stable generated entry symbol for the bounded standard `new` construction profile.
pub const REENTRANT_CONSTRUCT_ENTRY_SYMBOL: &str = "ogma_ogm66_native_construct_probe";
/// Embedded, independently checked Core IR-derived construction metadata.
pub const REENTRANT_CONSTRUCT_METADATA_SYMBOL: &str = "ogma_ogm66_native_construct_metadata";
pub const REENTRANT_HOST_CALL_ENTRY_SYMBOL: &str = "ogma_ogm66_native_host_call_probe";
pub const REENTRANT_HOST_CALL_METADATA_SYMBOL: &str = "ogma_ogm66_native_host_call_metadata";

/// Serialize the exact ABI, function identity and ordered GC maps consumed by the host.
pub fn reentrant_call_metadata_bytes(plan: &NativeReentrantCallPlan) -> Result<Vec<u8>> {
    const MAP_BYTES: u32 = 40;
    const MAP_CAPACITY: usize = 8;
    ensure!(plan.ordered_safepoints.len() == 5);
    let base_size = 32_u32 + MAP_BYTES * plan.ordered_safepoints.len() as u32;
    let total_size = base_size + if plan.is_host_call { 8 } else { 0 };
    ensure!(plan.root_slot_count <= (MAX_NATIVE_HOST_CALL_ARGUMENTS + 1) as u32);
    let mut bytes = Vec::with_capacity(total_size as usize);
    bytes.extend_from_slice(if plan.is_host_call {
        b"OGM66H01"
    } else if plan.is_construct {
        b"OGM66C01"
    } else {
        b"OGM66R03"
    });
    bytes.extend_from_slice(&total_size.to_le_bytes());
    bytes.extend_from_slice(&1_u32.to_le_bytes());
    bytes.extend_from_slice(&plan.function_id.to_le_bytes());
    bytes.extend_from_slice(&plan.root_slot_count.to_le_bytes());
    bytes.extend_from_slice(&(plan.ordered_safepoints.len() as u32).to_le_bytes());
    for map in &plan.ordered_safepoints {
        ensure!(map.live_slots.len() <= MAP_CAPACITY);
        bytes.extend_from_slice(&map.id.to_le_bytes());
        bytes.extend_from_slice(&(map.live_slots.len() as u32).to_le_bytes());
        for index in 0..MAP_CAPACITY {
            let slot = map.live_slots.get(index).copied().unwrap_or(u32::MAX);
            bytes.extend_from_slice(&slot.to_le_bytes());
        }
    }
    if plan.is_host_call {
        bytes.extend_from_slice(
            &plan
                .capability_identity
                .context("native host-call plan is missing its capability identity")?
                .to_le_bytes(),
        );
    }
    ensure!(bytes.len() == total_size as usize);
    Ok(bytes)
}

/// Emit the bounded Core IR `js.call` plan using its exact native root frame and Runtime completion ABI.
pub fn emit_reentrant_call_cranelift(function: &NativeFunction, path: &Path) -> Result<()> {
    let plan = build_reentrant_call_codegen_plan(function)?;
    let metadata_bytes = reentrant_call_metadata_bytes(&plan)?;
    let mut flag_builder = settings::builder();
    flag_builder.set("opt_level", "speed")?;
    flag_builder.set("is_pic", "true")?;
    let isa = cranelift_native::builder()
        .map_err(|error| anyhow!(error))?
        .finish(settings::Flags::new(flag_builder))?;
    let frontend_config = isa.frontend_config();
    let mut module = ObjectModule::new(ObjectBuilder::new(
        isa,
        "ogma-66-native-interpreter-transition",
        default_libcall_names(),
    )?);

    let mut signature = module.make_signature();
    for _ in 0..11 {
        signature.params.push(AbiParam::new(types::I64));
    }
    signature.returns.push(AbiParam::new(types::I32));
    let function_id =
        module.declare_function(REENTRANT_CALL_ENTRY_SYMBOL, Linkage::Export, &signature)?;

    let enter = imported_signature(
        &mut module,
        "ogma_native_frame_enter",
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I32,
            types::I64,
            types::I64,
            types::I64,
        ],
    )?;
    let safepoint = imported_signature(
        &mut module,
        "ogma_native_frame_safepoint",
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I32,
            types::I32,
            types::I64,
            types::I64,
        ],
    )?;
    let context_call = imported_signature(
        &mut module,
        "ogma_ogm66_context_call_adapter",
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I64,
            types::I64,
            types::I64,
            types::I64,
        ],
    )?;
    let publish_completion = imported_signature(
        &mut module,
        REENTRANT_CALL_PUBLISH_SYMBOL,
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I64,
            types::I64,
            types::I32,
            types::I32,
            types::I32,
            types::I32,
        ],
    )?;
    let leave = imported_signature(
        &mut module,
        "ogma_native_frame_leave",
        &[types::I64, types::I64, types::I64],
    )?;

    let mut context = module.make_context();
    context.func.name = UserFuncName::user(0, function_id.as_u32());
    context.func.signature = signature;
    let mut builder_context = FunctionBuilderContext::new();
    {
        let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        let args = builder.block_params(entry).to_vec();
        let runtime = args[0];
        let context_handle = args[1];
        let descriptor = args[2];
        let roots = args[3];
        let frame_out = args[4];
        let callee = args[5];
        let this_value = args[6];
        let call_arguments = args[7];
        let arguments_len = args[8];
        let completion = args[9];
        let result_root = args[10];

        let argument_count_matches = builder.ins().icmp_imm_u(
            cranelift_codegen::ir::condcodes::IntCC::Equal,
            arguments_len,
            plan.arguments.len() as i64,
        );
        let valid_argument_count = builder.create_block();
        let invalid_argument_count = builder.create_block();
        builder.ins().brif(
            argument_count_matches,
            valid_argument_count,
            &[],
            invalid_argument_count,
            &[],
        );
        builder.switch_to_block(invalid_argument_count);
        let invalid_argument_status = builder
            .ins()
            .iconst(types::I32, i64::from(OgmaStatus::INVALID_ARGUMENT.0));
        builder.ins().return_(&[invalid_argument_status]);
        builder.switch_to_block(valid_argument_count);

        let entry_safepoint = builder.ins().iconst(types::I32, i64::from(plan.entry.id));
        let before_safepoint = builder
            .ins()
            .iconst(types::I32, i64::from(plan.before_call.id));
        let collect = builder.ins().iconst(types::I32, i64::from(COLLECT_FLAG));
        // The descriptor reserves every SSA slot, including the future result.
        // Entry and pre-call publication contain only the currently live inputs.
        let input_root_count = builder
            .ins()
            .iconst(types::I64, plan.entry.live_slots.len() as i64);
        let result_slot = builder
            .ins()
            .iconst(types::I32, i64::from(plan.result_slot));
        let after_safepoint = builder
            .ins()
            .iconst(types::I32, i64::from(plan.after_call.id));
        let return_safepoint = builder
            .ins()
            .iconst(types::I32, i64::from(plan.function_return.id));
        let cleanup_safepoint = builder.ins().iconst(types::I32, i64::from(plan.cleanup.id));

        let call_status = |builder: &mut FunctionBuilder<'_>,
                           module: &mut ObjectModule,
                           helper: cranelift_module::FuncId,
                           arguments: &[cranelift_codegen::ir::Value]| {
            let reference = module.declare_func_in_func(helper, builder.func);
            let call = builder.ins().call(reference, arguments);
            let status = builder.inst_results(call)[0];
            let succeeded =
                builder
                    .ins()
                    .icmp_imm_u(cranelift_codegen::ir::condcodes::IntCC::Equal, status, 0);
            let success = builder.create_block();
            let failure = builder.create_block();
            builder.ins().brif(succeeded, success, &[], failure, &[]);
            builder.switch_to_block(failure);
            builder.ins().return_(&[status]);
            builder.switch_to_block(success);
        };

        call_status(
            &mut builder,
            &mut module,
            enter,
            &[
                runtime,
                context_handle,
                descriptor,
                entry_safepoint,
                roots,
                input_root_count,
                frame_out,
            ],
        );
        call_status(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                before_safepoint,
                collect,
                roots,
                input_root_count,
            ],
        );
        call_status(
            &mut builder,
            &mut module,
            context_call,
            &[
                runtime,
                context_handle,
                callee,
                this_value,
                call_arguments,
                arguments_len,
                completion,
            ],
        );
        call_status(
            &mut builder,
            &mut module,
            publish_completion,
            &[
                runtime,
                context_handle,
                frame_out,
                completion,
                result_root,
                result_slot,
                after_safepoint,
                return_safepoint,
                cleanup_safepoint,
            ],
        );
        call_status(
            &mut builder,
            &mut module,
            leave,
            &[runtime, context_handle, frame_out],
        );
        let success_status = builder.ins().iconst(types::I32, 0);
        builder.ins().return_(&[success_status]);
        builder.seal_all_blocks();
        builder.finalize(frontend_config);
    }

    module.define_function(function_id, &mut context)?;
    module.clear_context(&mut context);
    let metadata =
        module.declare_data(REENTRANT_CALL_METADATA_SYMBOL, Linkage::Export, true, false)?;
    let mut description = DataDescription::new();
    description.define(metadata_bytes.into_boxed_slice());
    description.set_align(8);
    module.define_data(metadata, &description)?;
    fs::write(path, module.finish().emit()?).with_context(|| {
        format!(
            "write Cranelift OGM-66 transition object {}",
            path.display()
        )
    })?;
    Ok(())
}

/// Emit a static host-capability call using the ABI 1.8 Runtime registry entry.
pub fn emit_reentrant_host_call_cranelift(function: &NativeFunction, path: &Path) -> Result<()> {
    let plan = build_reentrant_host_call_codegen_plan(function)?;
    let metadata_bytes = reentrant_call_metadata_bytes(&plan)?;
    let mut flag_builder = settings::builder();
    flag_builder.set("opt_level", "speed")?;
    flag_builder.set("is_pic", "true")?;
    let isa = cranelift_native::builder()
        .map_err(|error| anyhow!(error))?
        .finish(settings::Flags::new(flag_builder))?;
    let frontend_config = isa.frontend_config();
    let mut module = ObjectModule::new(ObjectBuilder::new(
        isa,
        "ogma-66-native-host-capability-call",
        default_libcall_names(),
    )?);

    let mut signature = module.make_signature();
    for _ in 0..9 {
        signature.params.push(AbiParam::new(types::I64));
    }
    signature.returns.push(AbiParam::new(types::I32));
    let function_id = module.declare_function(
        REENTRANT_HOST_CALL_ENTRY_SYMBOL,
        Linkage::Export,
        &signature,
    )?;

    let enter = imported_signature(
        &mut module,
        "ogma_native_frame_enter",
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I32,
            types::I64,
            types::I64,
            types::I64,
        ],
    )?;
    let safepoint = imported_signature(
        &mut module,
        "ogma_native_frame_safepoint",
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I32,
            types::I32,
            types::I64,
            types::I64,
        ],
    )?;
    let context_call = imported_signature(
        &mut module,
        "ogma_ogm66_context_host_call_adapter",
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I64,
            types::I64,
            types::I64,
        ],
    )?;
    let publish_completion = imported_signature(
        &mut module,
        REENTRANT_CALL_PUBLISH_SYMBOL,
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I64,
            types::I64,
            types::I32,
            types::I32,
            types::I32,
            types::I32,
        ],
    )?;
    let leave = imported_signature(
        &mut module,
        "ogma_native_frame_leave",
        &[types::I64, types::I64, types::I64],
    )?;

    let mut context = module.make_context();
    context.func.name = UserFuncName::user(0, function_id.as_u32());
    context.func.signature = signature;
    let mut builder_context = FunctionBuilderContext::new();
    {
        let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        let args = builder.block_params(entry).to_vec();
        let runtime = args[0];
        let context_handle = args[1];
        let descriptor = args[2];
        let roots = args[3];
        let frame_out = args[4];
        let call_arguments = args[5];
        let arguments_len = args[6];
        let completion = args[7];
        let result_root = args[8];

        let argument_count_matches = builder.ins().icmp_imm_u(
            cranelift_codegen::ir::condcodes::IntCC::Equal,
            arguments_len,
            plan.arguments.len() as i64,
        );
        let valid_argument_count = builder.create_block();
        let invalid_argument_count = builder.create_block();
        builder.ins().brif(
            argument_count_matches,
            valid_argument_count,
            &[],
            invalid_argument_count,
            &[],
        );
        builder.switch_to_block(invalid_argument_count);
        let invalid_argument_status = builder
            .ins()
            .iconst(types::I32, i64::from(OgmaStatus::INVALID_ARGUMENT.0));
        builder.ins().return_(&[invalid_argument_status]);
        builder.switch_to_block(valid_argument_count);

        let entry_safepoint = builder.ins().iconst(types::I32, i64::from(plan.entry.id));
        let before_safepoint = builder
            .ins()
            .iconst(types::I32, i64::from(plan.before_call.id));
        let collect = builder.ins().iconst(types::I32, i64::from(COLLECT_FLAG));
        // The descriptor reserves every SSA slot, including the future result.
        // Entry and pre-call publication contain only the currently live inputs.
        let input_root_count = builder
            .ins()
            .iconst(types::I64, plan.entry.live_slots.len() as i64);
        let result_slot = builder
            .ins()
            .iconst(types::I32, i64::from(plan.result_slot));
        let after_safepoint = builder
            .ins()
            .iconst(types::I32, i64::from(plan.after_call.id));
        let return_safepoint = builder
            .ins()
            .iconst(types::I32, i64::from(plan.function_return.id));
        let cleanup_safepoint = builder.ins().iconst(types::I32, i64::from(plan.cleanup.id));

        let call_status = |builder: &mut FunctionBuilder<'_>,
                           module: &mut ObjectModule,
                           helper: cranelift_module::FuncId,
                           arguments: &[cranelift_codegen::ir::Value]| {
            let reference = module.declare_func_in_func(helper, builder.func);
            let call = builder.ins().call(reference, arguments);
            let status = builder.inst_results(call)[0];
            let succeeded =
                builder
                    .ins()
                    .icmp_imm_u(cranelift_codegen::ir::condcodes::IntCC::Equal, status, 0);
            let success = builder.create_block();
            let failure = builder.create_block();
            builder.ins().brif(succeeded, success, &[], failure, &[]);
            builder.switch_to_block(failure);
            builder.ins().return_(&[status]);
            builder.switch_to_block(success);
        };

        call_status(
            &mut builder,
            &mut module,
            enter,
            &[
                runtime,
                context_handle,
                descriptor,
                entry_safepoint,
                roots,
                input_root_count,
                frame_out,
            ],
        );
        call_status(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                before_safepoint,
                collect,
                roots,
                input_root_count,
            ],
        );
        let capability_identity = builder.ins().iconst(
            types::I64,
            plan.capability_identity
                .context("host-call capability identity missing")? as i64,
        );
        call_status(
            &mut builder,
            &mut module,
            context_call,
            &[
                runtime,
                context_handle,
                capability_identity,
                call_arguments,
                arguments_len,
                completion,
            ],
        );
        call_status(
            &mut builder,
            &mut module,
            publish_completion,
            &[
                runtime,
                context_handle,
                frame_out,
                completion,
                result_root,
                result_slot,
                after_safepoint,
                return_safepoint,
                cleanup_safepoint,
            ],
        );
        call_status(
            &mut builder,
            &mut module,
            leave,
            &[runtime, context_handle, frame_out],
        );
        let success_status = builder.ins().iconst(types::I32, 0);
        builder.ins().return_(&[success_status]);
        builder.seal_all_blocks();
        builder.finalize(frontend_config);
    }

    module.define_function(function_id, &mut context)?;
    module.clear_context(&mut context);
    let metadata = module.declare_data(
        REENTRANT_HOST_CALL_METADATA_SYMBOL,
        Linkage::Export,
        true,
        false,
    )?;
    let mut description = DataDescription::new();
    description.define(metadata_bytes.into_boxed_slice());
    description.set_align(8);
    module.define_data(metadata, &description)?;
    fs::write(path, module.finish().emit()?)
        .with_context(|| format!("write Cranelift OGM-66 host-call object {}", path.display()))?;
    Ok(())
}

/// Emit the bounded Core IR standard `js.construct` plan using the Runtime construction ABI.
pub fn emit_reentrant_construct_cranelift(function: &NativeFunction, path: &Path) -> Result<()> {
    let plan = build_reentrant_construct_codegen_plan(function)?;
    let metadata_bytes = reentrant_call_metadata_bytes(&plan)?;
    let mut flag_builder = settings::builder();
    flag_builder.set("opt_level", "speed")?;
    flag_builder.set("is_pic", "true")?;
    let isa = cranelift_native::builder()
        .map_err(|error| anyhow!(error))?
        .finish(settings::Flags::new(flag_builder))?;
    let frontend_config = isa.frontend_config();
    let mut module = ObjectModule::new(ObjectBuilder::new(
        isa,
        "ogma-66-native-interpreter-construct",
        default_libcall_names(),
    )?);

    let mut signature = module.make_signature();
    for _ in 0..11 {
        signature.params.push(AbiParam::new(types::I64));
    }
    signature.returns.push(AbiParam::new(types::I32));
    let function_id = module.declare_function(
        REENTRANT_CONSTRUCT_ENTRY_SYMBOL,
        Linkage::Export,
        &signature,
    )?;

    let enter = imported_signature(
        &mut module,
        "ogma_native_frame_enter",
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I32,
            types::I64,
            types::I64,
            types::I64,
        ],
    )?;
    let safepoint = imported_signature(
        &mut module,
        "ogma_native_frame_safepoint",
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I32,
            types::I32,
            types::I64,
            types::I64,
        ],
    )?;
    let context_call = imported_signature(
        &mut module,
        "ogma_ogm66_context_construct_adapter",
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I64,
            types::I64,
            types::I64,
            types::I64,
        ],
    )?;
    let publish_completion = imported_signature(
        &mut module,
        REENTRANT_CALL_PUBLISH_SYMBOL,
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I64,
            types::I64,
            types::I32,
            types::I32,
            types::I32,
            types::I32,
        ],
    )?;
    let leave = imported_signature(
        &mut module,
        "ogma_native_frame_leave",
        &[types::I64, types::I64, types::I64],
    )?;

    let mut context = module.make_context();
    context.func.name = UserFuncName::user(0, function_id.as_u32());
    context.func.signature = signature;
    let mut builder_context = FunctionBuilderContext::new();
    {
        let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        let args = builder.block_params(entry).to_vec();
        let runtime = args[0];
        let context_handle = args[1];
        let descriptor = args[2];
        let roots = args[3];
        let frame_out = args[4];
        let callee = args[5];
        let this_value = args[6];
        let call_arguments = args[7];
        let arguments_len = args[8];
        let completion = args[9];
        let result_root = args[10];

        let argument_count_matches = builder.ins().icmp_imm_u(
            cranelift_codegen::ir::condcodes::IntCC::Equal,
            arguments_len,
            plan.arguments.len() as i64,
        );
        let valid_argument_count = builder.create_block();
        let invalid_argument_count = builder.create_block();
        builder.ins().brif(
            argument_count_matches,
            valid_argument_count,
            &[],
            invalid_argument_count,
            &[],
        );
        builder.switch_to_block(invalid_argument_count);
        let invalid_argument_status = builder
            .ins()
            .iconst(types::I32, i64::from(OgmaStatus::INVALID_ARGUMENT.0));
        builder.ins().return_(&[invalid_argument_status]);
        builder.switch_to_block(valid_argument_count);

        let entry_safepoint = builder.ins().iconst(types::I32, i64::from(plan.entry.id));
        let before_safepoint = builder
            .ins()
            .iconst(types::I32, i64::from(plan.before_call.id));
        let collect = builder.ins().iconst(types::I32, i64::from(COLLECT_FLAG));
        // The descriptor reserves every SSA slot, including the future result.
        // Entry and pre-call publication contain only the currently live inputs.
        let input_root_count = builder
            .ins()
            .iconst(types::I64, plan.entry.live_slots.len() as i64);
        let result_slot = builder
            .ins()
            .iconst(types::I32, i64::from(plan.result_slot));
        let after_safepoint = builder
            .ins()
            .iconst(types::I32, i64::from(plan.after_call.id));
        let return_safepoint = builder
            .ins()
            .iconst(types::I32, i64::from(plan.function_return.id));
        let cleanup_safepoint = builder.ins().iconst(types::I32, i64::from(plan.cleanup.id));

        let call_status = |builder: &mut FunctionBuilder<'_>,
                           module: &mut ObjectModule,
                           helper: cranelift_module::FuncId,
                           arguments: &[cranelift_codegen::ir::Value]| {
            let reference = module.declare_func_in_func(helper, builder.func);
            let call = builder.ins().call(reference, arguments);
            let status = builder.inst_results(call)[0];
            let succeeded =
                builder
                    .ins()
                    .icmp_imm_u(cranelift_codegen::ir::condcodes::IntCC::Equal, status, 0);
            let success = builder.create_block();
            let failure = builder.create_block();
            builder.ins().brif(succeeded, success, &[], failure, &[]);
            builder.switch_to_block(failure);
            builder.ins().return_(&[status]);
            builder.switch_to_block(success);
        };

        call_status(
            &mut builder,
            &mut module,
            enter,
            &[
                runtime,
                context_handle,
                descriptor,
                entry_safepoint,
                roots,
                input_root_count,
                frame_out,
            ],
        );
        call_status(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                before_safepoint,
                collect,
                roots,
                input_root_count,
            ],
        );
        call_status(
            &mut builder,
            &mut module,
            context_call,
            &[
                runtime,
                context_handle,
                callee,
                this_value,
                call_arguments,
                arguments_len,
                completion,
            ],
        );
        call_status(
            &mut builder,
            &mut module,
            publish_completion,
            &[
                runtime,
                context_handle,
                frame_out,
                completion,
                result_root,
                result_slot,
                after_safepoint,
                return_safepoint,
                cleanup_safepoint,
            ],
        );
        call_status(
            &mut builder,
            &mut module,
            leave,
            &[runtime, context_handle, frame_out],
        );
        let success_status = builder.ins().iconst(types::I32, 0);
        builder.ins().return_(&[success_status]);
        builder.seal_all_blocks();
        builder.finalize(frontend_config);
    }

    module.define_function(function_id, &mut context)?;
    module.clear_context(&mut context);
    let metadata = module.declare_data(
        REENTRANT_CONSTRUCT_METADATA_SYMBOL,
        Linkage::Export,
        true,
        false,
    )?;
    let mut description = DataDescription::new();
    description.define(metadata_bytes.into_boxed_slice());
    description.set_align(8);
    module.define_data(metadata, &description)?;
    fs::write(path, module.finish().emit()?).with_context(|| {
        format!(
            "write Cranelift OGM-66 construction object {}",
            path.display()
        )
    })?;
    Ok(())
}

/// LLVM candidate for the same verified Core IR OGM-66 explicit-receiver call boundary.
pub fn emit_reentrant_call_llvm(function: &NativeFunction, path: &Path) -> Result<()> {
    let plan = build_reentrant_call_codegen_plan(function)?;
    let metadata_bytes = reentrant_call_metadata_bytes(&plan)?;
    Target::initialize_all(&InitializationConfig::default());
    let triple = TargetMachine::get_default_triple();
    let target = Target::from_triple(&triple).map_err(|error| anyhow!(error.to_string()))?;
    let cpu = TargetMachine::get_host_cpu_name();
    let features = TargetMachine::get_host_cpu_features();
    let machine = target
        .create_target_machine(
            &triple,
            cpu.to_str().context("LLVM CPU name is not UTF-8")?,
            features
                .to_str()
                .context("LLVM CPU features are not UTF-8")?,
            OptimizationLevel::Default,
            RelocMode::PIC,
            CodeModel::Default,
        )
        .context("create LLVM OGM-66 target machine")?;

    let context = Context::create();
    let module = context.create_module("ogma_66_native_interpreter_transition");
    module.set_triple(&triple);
    module.set_data_layout(&machine.get_target_data().get_data_layout());
    let pointer = context.ptr_type(AddressSpace::default());
    let pointer_type: inkwell::types::BasicTypeEnum<'_> = pointer.into();
    let i32_type = context.i32_type();
    let i64_type = context.i64_type();
    let mut parameters = vec![pointer.into(); 8];
    parameters.push(i64_type.into());
    parameters.push(pointer.into());
    parameters.push(pointer.into());
    let native = module.add_function(
        REENTRANT_CALL_ENTRY_SYMBOL,
        i32_type.fn_type(&parameters, false),
        None,
    );
    let enter = module.add_function(
        "ogma_native_frame_enter",
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                i32_type.into(),
                pointer_type,
                i64_type.into(),
                pointer_type,
            ],
        ),
        None,
    );
    let safepoint = module.add_function(
        "ogma_native_frame_safepoint",
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                i32_type.into(),
                i32_type.into(),
                pointer_type,
                i64_type.into(),
            ],
        ),
        None,
    );
    let context_call = module.add_function(
        "ogma_ogm66_context_call_adapter",
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                pointer_type,
                pointer_type,
                i64_type.into(),
                pointer_type,
            ],
        ),
        None,
    );
    let publish_completion = module.add_function(
        REENTRANT_CALL_PUBLISH_SYMBOL,
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                pointer_type,
                pointer_type,
                i32_type.into(),
                i32_type.into(),
                i32_type.into(),
                i32_type.into(),
            ],
        ),
        None,
    );
    let leave = module.add_function(
        "ogma_native_frame_leave",
        llvm_helper_type(&context, &[pointer_type, pointer_type, pointer_type]),
        None,
    );

    let builder = context.create_builder();
    let entry = context.append_basic_block(native, "entry");
    builder.position_at_end(entry);
    let args = (0..11)
        .map(|index| native.get_nth_param(index).expect("native call argument"))
        .collect::<Vec<_>>();
    let runtime: BasicMetadataValueEnum<'_> = args[0].into();
    let context_handle: BasicMetadataValueEnum<'_> = args[1].into();
    let descriptor: BasicMetadataValueEnum<'_> = args[2].into();
    let roots: BasicMetadataValueEnum<'_> = args[3].into();
    let frame_out: BasicMetadataValueEnum<'_> = args[4].into();
    let callee: BasicMetadataValueEnum<'_> = args[5].into();
    let this_value: BasicMetadataValueEnum<'_> = args[6].into();
    let call_arguments: BasicMetadataValueEnum<'_> = args[7].into();
    let arguments_len_value = args[8].into_int_value();
    let arguments_len: BasicMetadataValueEnum<'_> = arguments_len_value.into();
    let completion: BasicMetadataValueEnum<'_> = args[9].into();
    let result_root: BasicMetadataValueEnum<'_> = args[10].into();

    let expected_argument_count = i64_type.const_int(plan.arguments.len() as u64, false);
    let argument_count_matches = builder.build_int_compare(
        IntPredicate::EQ,
        arguments_len_value,
        expected_argument_count,
        "argument_count_matches",
    )?;
    let valid_argument_count = context.append_basic_block(native, "valid_argument_count");
    let invalid_argument_count = context.append_basic_block(native, "invalid_argument_count");
    builder.build_conditional_branch(
        argument_count_matches,
        valid_argument_count,
        invalid_argument_count,
    )?;
    builder.position_at_end(invalid_argument_count);
    let invalid_argument_status =
        i32_type.const_int(u64::from(OgmaStatus::INVALID_ARGUMENT.0), false);
    builder.build_return(Some(&invalid_argument_status))?;
    builder.position_at_end(valid_argument_count);

    // The frame has capacity for every SSA root, but entry publication submits
    // only the live call inputs, not the reserved result slot.
    let input_root_count = i64_type.const_int(plan.entry.live_slots.len() as u64, false);
    let entry_safepoint = i32_type.const_int(u64::from(plan.entry.id), false);
    let before_safepoint = i32_type.const_int(u64::from(plan.before_call.id), false);
    let after_safepoint = i32_type.const_int(u64::from(plan.after_call.id), false);
    let return_safepoint = i32_type.const_int(u64::from(plan.function_return.id), false);
    let cleanup_safepoint = i32_type.const_int(u64::from(plan.cleanup.id), false);
    let result_slot = i32_type.const_int(u64::from(plan.result_slot), false);
    let collect = i32_type.const_int(u64::from(COLLECT_FLAG), false);
    let mut aggregate = i32_type.const_zero();

    aggregate = call_llvm_helper(
        &builder,
        &context,
        enter,
        &[
            runtime,
            context_handle,
            descriptor,
            entry_safepoint.into(),
            roots,
            input_root_count.into(),
            frame_out,
        ],
        aggregate,
        "ogm66_native_frame_enter",
    )?;
    aggregate = call_llvm_helper(
        &builder,
        &context,
        safepoint,
        &[
            runtime,
            context_handle,
            frame_out,
            before_safepoint.into(),
            collect.into(),
            roots,
            input_root_count.into(),
        ],
        aggregate,
        "ogm66_native_frame_safepoint_before_call",
    )?;
    aggregate = call_llvm_helper(
        &builder,
        &context,
        context_call,
        &[
            runtime,
            context_handle,
            callee,
            this_value,
            call_arguments,
            arguments_len,
            completion,
        ],
        aggregate,
        "ogm66_context_call",
    )?;
    aggregate = call_llvm_helper(
        &builder,
        &context,
        publish_completion,
        &[
            runtime,
            context_handle,
            frame_out,
            completion,
            result_root,
            result_slot.into(),
            after_safepoint.into(),
            return_safepoint.into(),
            cleanup_safepoint.into(),
        ],
        aggregate,
        "ogm66_publish_completion_and_return_root",
    )?;
    aggregate = call_llvm_helper(
        &builder,
        &context,
        leave,
        &[runtime, context_handle, frame_out],
        aggregate,
        "ogm66_native_frame_leave",
    )?;
    builder.build_return(Some(&aggregate))?;
    module
        .verify()
        .map_err(|error| anyhow!("LLVM OGM-66 module verification failed: {error}"))?;

    let array_type = context.i8_type().array_type(metadata_bytes.len() as u32);
    let metadata = module.add_global(array_type, None, REENTRANT_CALL_METADATA_SYMBOL);
    let constants = metadata_bytes
        .iter()
        .map(|byte| context.i8_type().const_int(u64::from(*byte), false))
        .collect::<Vec<_>>();
    metadata.set_initializer(&context.i8_type().const_array(&constants));
    metadata.set_constant(true);
    metadata.set_linkage(LlvmLinkage::External);
    metadata.set_alignment(8);
    machine
        .write_to_file(&module, FileType::Object, path)
        .map_err(|error| {
            anyhow!(
                "write LLVM OGM-66 transition object {}: {error}",
                path.display()
            )
        })?;
    Ok(())
}

/// Emit an LLVM object for a static ABI 1.8 host capability call.
pub fn emit_reentrant_host_call_llvm(function: &NativeFunction, path: &Path) -> Result<()> {
    let plan = build_reentrant_host_call_codegen_plan(function)?;
    let metadata_bytes = reentrant_call_metadata_bytes(&plan)?;
    Target::initialize_all(&InitializationConfig::default());
    let triple = TargetMachine::get_default_triple();
    let target = Target::from_triple(&triple).map_err(|error| anyhow!(error.to_string()))?;
    let cpu = TargetMachine::get_host_cpu_name();
    let features = TargetMachine::get_host_cpu_features();
    let machine = target
        .create_target_machine(
            &triple,
            cpu.to_str().context("LLVM CPU name is not UTF-8")?,
            features
                .to_str()
                .context("LLVM CPU features are not UTF-8")?,
            OptimizationLevel::Default,
            RelocMode::PIC,
            CodeModel::Default,
        )
        .context("create LLVM OGM-66 target machine")?;

    let context = Context::create();
    let module = context.create_module("ogma_66_native_host_capability_call");
    module.set_triple(&triple);
    module.set_data_layout(&machine.get_target_data().get_data_layout());
    let pointer = context.ptr_type(AddressSpace::default());
    let pointer_type: inkwell::types::BasicTypeEnum<'_> = pointer.into();
    let i32_type = context.i32_type();
    let i64_type = context.i64_type();
    let mut parameters = vec![pointer.into(); 6];
    parameters.push(i64_type.into());
    parameters.push(pointer.into());
    parameters.push(pointer.into());
    let native = module.add_function(
        REENTRANT_HOST_CALL_ENTRY_SYMBOL,
        i32_type.fn_type(&parameters, false),
        None,
    );
    let enter = module.add_function(
        "ogma_native_frame_enter",
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                i32_type.into(),
                pointer_type,
                i64_type.into(),
                pointer_type,
            ],
        ),
        None,
    );
    let safepoint = module.add_function(
        "ogma_native_frame_safepoint",
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                i32_type.into(),
                i32_type.into(),
                pointer_type,
                i64_type.into(),
            ],
        ),
        None,
    );
    let context_call = module.add_function(
        "ogma_ogm66_context_host_call_adapter",
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                i64_type.into(),
                pointer_type,
                i64_type.into(),
                pointer_type,
            ],
        ),
        None,
    );
    let publish_completion = module.add_function(
        REENTRANT_CALL_PUBLISH_SYMBOL,
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                pointer_type,
                pointer_type,
                i32_type.into(),
                i32_type.into(),
                i32_type.into(),
                i32_type.into(),
            ],
        ),
        None,
    );
    let leave = module.add_function(
        "ogma_native_frame_leave",
        llvm_helper_type(&context, &[pointer_type, pointer_type, pointer_type]),
        None,
    );

    let builder = context.create_builder();
    let entry = context.append_basic_block(native, "entry");
    builder.position_at_end(entry);
    let args = (0..9)
        .map(|index| native.get_nth_param(index).expect("native call argument"))
        .collect::<Vec<_>>();
    let runtime: BasicMetadataValueEnum<'_> = args[0].into();
    let context_handle: BasicMetadataValueEnum<'_> = args[1].into();
    let descriptor: BasicMetadataValueEnum<'_> = args[2].into();
    let roots: BasicMetadataValueEnum<'_> = args[3].into();
    let frame_out: BasicMetadataValueEnum<'_> = args[4].into();
    let call_arguments: BasicMetadataValueEnum<'_> = args[5].into();
    let arguments_len_value = args[6].into_int_value();
    let arguments_len: BasicMetadataValueEnum<'_> = arguments_len_value.into();
    let completion: BasicMetadataValueEnum<'_> = args[7].into();
    let result_root: BasicMetadataValueEnum<'_> = args[8].into();

    let expected_argument_count = i64_type.const_int(plan.arguments.len() as u64, false);
    let argument_count_matches = builder.build_int_compare(
        IntPredicate::EQ,
        arguments_len_value,
        expected_argument_count,
        "argument_count_matches",
    )?;
    let valid_argument_count = context.append_basic_block(native, "valid_argument_count");
    let invalid_argument_count = context.append_basic_block(native, "invalid_argument_count");
    builder.build_conditional_branch(
        argument_count_matches,
        valid_argument_count,
        invalid_argument_count,
    )?;
    builder.position_at_end(invalid_argument_count);
    let invalid_argument_status =
        i32_type.const_int(u64::from(OgmaStatus::INVALID_ARGUMENT.0), false);
    builder.build_return(Some(&invalid_argument_status))?;
    builder.position_at_end(valid_argument_count);

    // The frame has capacity for every SSA root, but entry publication submits
    // only the live call inputs, not the reserved result slot.
    let input_root_count = i64_type.const_int(plan.entry.live_slots.len() as u64, false);
    let entry_safepoint = i32_type.const_int(u64::from(plan.entry.id), false);
    let before_safepoint = i32_type.const_int(u64::from(plan.before_call.id), false);
    let after_safepoint = i32_type.const_int(u64::from(plan.after_call.id), false);
    let return_safepoint = i32_type.const_int(u64::from(plan.function_return.id), false);
    let cleanup_safepoint = i32_type.const_int(u64::from(plan.cleanup.id), false);
    let result_slot = i32_type.const_int(u64::from(plan.result_slot), false);
    let collect = i32_type.const_int(u64::from(COLLECT_FLAG), false);
    let mut aggregate = i32_type.const_zero();

    aggregate = call_llvm_helper(
        &builder,
        &context,
        enter,
        &[
            runtime,
            context_handle,
            descriptor,
            entry_safepoint.into(),
            roots,
            input_root_count.into(),
            frame_out,
        ],
        aggregate,
        "ogm66_native_frame_enter",
    )?;
    aggregate = call_llvm_helper(
        &builder,
        &context,
        safepoint,
        &[
            runtime,
            context_handle,
            frame_out,
            before_safepoint.into(),
            collect.into(),
            roots,
            input_root_count.into(),
        ],
        aggregate,
        "ogm66_native_frame_safepoint_before_call",
    )?;
    let capability_identity = i64_type.const_int(
        plan.capability_identity
            .context("host-call capability identity missing")?,
        false,
    );
    aggregate = call_llvm_helper(
        &builder,
        &context,
        context_call,
        &[
            runtime,
            context_handle,
            capability_identity.into(),
            call_arguments,
            arguments_len,
            completion,
        ],
        aggregate,
        "ogm66_context_host_call",
    )?;
    aggregate = call_llvm_helper(
        &builder,
        &context,
        publish_completion,
        &[
            runtime,
            context_handle,
            frame_out,
            completion,
            result_root,
            result_slot.into(),
            after_safepoint.into(),
            return_safepoint.into(),
            cleanup_safepoint.into(),
        ],
        aggregate,
        "ogm66_publish_completion_and_return_root",
    )?;
    aggregate = call_llvm_helper(
        &builder,
        &context,
        leave,
        &[runtime, context_handle, frame_out],
        aggregate,
        "ogm66_native_frame_leave",
    )?;
    builder.build_return(Some(&aggregate))?;
    module
        .verify()
        .map_err(|error| anyhow!("LLVM OGM-66 module verification failed: {error}"))?;

    let array_type = context.i8_type().array_type(metadata_bytes.len() as u32);
    let metadata = module.add_global(array_type, None, REENTRANT_HOST_CALL_METADATA_SYMBOL);
    let constants = metadata_bytes
        .iter()
        .map(|byte| context.i8_type().const_int(u64::from(*byte), false))
        .collect::<Vec<_>>();
    metadata.set_initializer(&context.i8_type().const_array(&constants));
    metadata.set_constant(true);
    metadata.set_linkage(LlvmLinkage::External);
    metadata.set_alignment(8);
    machine
        .write_to_file(&module, FileType::Object, path)
        .map_err(|error| {
            anyhow!(
                "write LLVM OGM-66 host-call object {}: {error}",
                path.display()
            )
        })?;
    Ok(())
}

/// Emit a Cranelift object containing a real native branch and shared CFG join.
/// Both predecessor paths publish the exact Core IR edge/block maps and move
/// their managed reference into the same join parameter slot before converging.
pub fn emit_cfg_join_cranelift(function: &NativeFunction, path: &Path) -> Result<()> {
    let plan = build_cfg_join_codegen_plan(function)?;
    let metadata_bytes = cfg_join_metadata_bytes(&plan)?;
    let mut flag_builder = settings::builder();
    flag_builder.set("opt_level", "speed")?;
    flag_builder.set("is_pic", "true")?;
    let isa = cranelift_native::builder()
        .map_err(|error| anyhow!(error))?
        .finish(settings::Flags::new(flag_builder))?;
    let frontend_config = isa.frontend_config();
    let mut module = ObjectModule::new(ObjectBuilder::new(
        isa,
        "ogma-65-native-gc-cfg-join",
        default_libcall_names(),
    )?);

    let mut signature = module.make_signature();
    for _ in 0..6 {
        signature.params.push(AbiParam::new(types::I64));
    }
    signature.params.push(AbiParam::new(types::F64));
    signature.params.push(AbiParam::new(types::F64));
    signature.returns.push(AbiParam::new(types::I32));
    let function_id =
        module.declare_function(CFG_JOIN_ENTRY_SYMBOL, Linkage::Export, &signature)?;

    let enter = imported_signature(
        &mut module,
        "ogma_native_frame_enter",
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I32,
            types::I64,
            types::I64,
            types::I64,
        ],
    )?;
    let release = imported_signature(
        &mut module,
        "ogma_context_release_value",
        &[types::I64, types::I64, types::I64],
    )?;
    let retain = imported_signature(
        &mut module,
        "ogma_native_frame_retain_root",
        &[types::I64, types::I64, types::I64, types::I32, types::I64],
    )?;
    let safepoint = imported_signature(
        &mut module,
        "ogma_native_frame_safepoint",
        &[
            types::I64,
            types::I64,
            types::I64,
            types::I32,
            types::I32,
            types::I64,
            types::I64,
        ],
    )?;
    let leave = imported_signature(
        &mut module,
        "ogma_native_frame_leave",
        &[types::I64, types::I64, types::I64],
    )?;

    let mut context = module.make_context();
    context.func.name = UserFuncName::user(0, function_id.as_u32());
    context.func.signature = signature;
    let mut builder_context = FunctionBuilderContext::new();
    {
        let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
        let entry_block = builder.create_block();
        let left_block = builder.create_block();
        let right_block = builder.create_block();
        let join_block = builder.create_block();
        builder.append_block_params_for_function_params(entry_block);
        builder.switch_to_block(entry_block);
        let params = builder.block_params(entry_block).to_vec();
        let runtime = params[0];
        let context_handle = params[1];
        let descriptor = params[2];
        let roots = params[3];
        let frame_out = params[4];
        let result_handle = params[5];
        let left_number = params[6];
        let right_number = params[7];

        let slot_entries = (0..4)
            .map(|slot| {
                builder
                    .ins()
                    .iadd_imm_u(roots, i64::from(slot) * ROOT_SLOT_BYTES)
            })
            .collect::<Vec<_>>();
        let slot_handles = slot_entries
            .iter()
            .map(|entry| builder.ins().iadd_imm_u(*entry, ROOT_VALUE_OFFSET))
            .collect::<Vec<_>>();
        let one_root = builder.ins().iconst(types::I64, 1);
        let no_roots = builder.ins().iconst(types::I64, 0);
        let collect = builder.ins().iconst(types::I32, COLLECT_FLAG as i64);
        let entry_id = builder.ins().iconst(types::I32, plan.entry.id as i64);
        let entry_left_id = builder
            .ins()
            .iconst(types::I32, plan.entry_to_left.id as i64);
        let entry_right_id = builder
            .ins()
            .iconst(types::I32, plan.entry_to_right.id as i64);
        let left_entry_id = builder.ins().iconst(types::I32, plan.left_entry.id as i64);
        let left_join_id = builder
            .ins()
            .iconst(types::I32, plan.left_to_join.id as i64);
        let right_entry_id = builder.ins().iconst(types::I32, plan.right_entry.id as i64);
        let right_join_id = builder
            .ins()
            .iconst(types::I32, plan.right_to_join.id as i64);
        let join_entry_id = builder.ins().iconst(types::I32, plan.join_entry.id as i64);
        let return_id = builder
            .ins()
            .iconst(types::I32, plan.function_return.id as i64);
        let cleanup_id = builder.ins().iconst(types::I32, plan.cleanup.id as i64);
        let argument_slot = builder.ins().iconst(types::I32, plan.argument_slot as i64);
        let left_parameter_slot = builder
            .ins()
            .iconst(types::I32, plan.left_parameter_slot as i64);
        let right_parameter_slot = builder
            .ins()
            .iconst(types::I32, plan.right_parameter_slot as i64);
        let merged_parameter_slot = builder
            .ins()
            .iconst(types::I32, plan.merged_parameter_slot as i64);
        let success_status = builder.ins().iconst(types::I32, 0);

        let call_helper = |builder: &mut FunctionBuilder<'_>,
                           module: &mut ObjectModule,
                           helper: cranelift_module::FuncId,
                           arguments: &[cranelift_codegen::ir::Value]| {
            let reference = module.declare_func_in_func(helper, builder.func);
            let call = builder.ins().call(reference, arguments);
            let status = builder.inst_results(call)[0];
            let succeeded =
                builder
                    .ins()
                    .icmp_imm_u(cranelift_codegen::ir::condcodes::IntCC::Equal, status, 0);
            let success_block = builder.create_block();
            let failure_block = builder.create_block();
            builder
                .ins()
                .brif(succeeded, success_block, &[], failure_block, &[]);
            builder.switch_to_block(failure_block);
            // Never execute another allocation/GC helper after a failed root-map publication.
            // The active callback guard unwinds the native frame on this return path.
            builder.ins().return_(&[status]);
            builder.switch_to_block(success_block);
        };

        call_helper(
            &mut builder,
            &mut module,
            enter,
            &[
                runtime,
                context_handle,
                descriptor,
                entry_id,
                slot_entries[plan.argument_slot as usize],
                one_root,
                frame_out,
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                entry_id,
                collect,
                slot_entries[plan.argument_slot as usize],
                one_root,
            ],
        );

        let branch_condition = builder
            .ins()
            .fcmp(FloatCC::Equal, left_number, right_number);
        builder
            .ins()
            .brif(branch_condition, left_block, &[], right_block, &[]);

        // Left predecessor: arg -> left_ref -> merged_ref.
        builder.switch_to_block(left_block);
        call_helper(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                entry_left_id,
                collect,
                slot_entries[plan.argument_slot as usize],
                one_root,
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            release,
            &[
                runtime,
                context_handle,
                slot_handles[plan.argument_slot as usize],
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            retain,
            &[
                runtime,
                context_handle,
                frame_out,
                argument_slot,
                slot_handles[plan.left_parameter_slot as usize],
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                left_entry_id,
                collect,
                slot_entries[plan.left_parameter_slot as usize],
                one_root,
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            release,
            &[
                runtime,
                context_handle,
                slot_handles[plan.left_parameter_slot as usize],
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            retain,
            &[
                runtime,
                context_handle,
                frame_out,
                left_parameter_slot,
                slot_handles[plan.left_parameter_slot as usize],
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                left_join_id,
                collect,
                slot_entries[plan.left_parameter_slot as usize],
                one_root,
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            release,
            &[
                runtime,
                context_handle,
                slot_handles[plan.left_parameter_slot as usize],
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            retain,
            &[
                runtime,
                context_handle,
                frame_out,
                left_parameter_slot,
                slot_handles[plan.merged_parameter_slot as usize],
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                join_entry_id,
                collect,
                slot_entries[plan.merged_parameter_slot as usize],
                one_root,
            ],
        );
        builder.ins().jump(join_block, &[]);

        // Right predecessor: arg -> right_ref -> the same merged_ref join slot.
        builder.switch_to_block(right_block);
        call_helper(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                entry_right_id,
                collect,
                slot_entries[plan.argument_slot as usize],
                one_root,
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            release,
            &[
                runtime,
                context_handle,
                slot_handles[plan.argument_slot as usize],
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            retain,
            &[
                runtime,
                context_handle,
                frame_out,
                argument_slot,
                slot_handles[plan.right_parameter_slot as usize],
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                right_entry_id,
                collect,
                slot_entries[plan.right_parameter_slot as usize],
                one_root,
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            release,
            &[
                runtime,
                context_handle,
                slot_handles[plan.right_parameter_slot as usize],
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            retain,
            &[
                runtime,
                context_handle,
                frame_out,
                right_parameter_slot,
                slot_handles[plan.right_parameter_slot as usize],
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                right_join_id,
                collect,
                slot_entries[plan.right_parameter_slot as usize],
                one_root,
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            release,
            &[
                runtime,
                context_handle,
                slot_handles[plan.right_parameter_slot as usize],
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            retain,
            &[
                runtime,
                context_handle,
                frame_out,
                right_parameter_slot,
                slot_handles[plan.merged_parameter_slot as usize],
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                join_entry_id,
                collect,
                slot_entries[plan.merged_parameter_slot as usize],
                one_root,
            ],
        );
        builder.ins().jump(join_block, &[]);

        // Both CFG predecessors arrive with the same merged_ref slot active.
        builder.switch_to_block(join_block);
        call_helper(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                return_id,
                collect,
                slot_entries[plan.merged_parameter_slot as usize],
                one_root,
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            release,
            &[
                runtime,
                context_handle,
                slot_handles[plan.merged_parameter_slot as usize],
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            retain,
            &[
                runtime,
                context_handle,
                frame_out,
                merged_parameter_slot,
                result_handle,
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            safepoint,
            &[
                runtime,
                context_handle,
                frame_out,
                cleanup_id,
                collect,
                roots,
                no_roots,
            ],
        );
        call_helper(
            &mut builder,
            &mut module,
            leave,
            &[runtime, context_handle, frame_out],
        );
        builder.ins().return_(&[success_status]);
        builder.seal_all_blocks();
        builder.finalize(frontend_config);
    }
    module.define_function(function_id, &mut context)?;
    module.clear_context(&mut context);
    let metadata = module.declare_data(CFG_JOIN_METADATA_SYMBOL, Linkage::Export, true, false)?;
    let mut description = DataDescription::new();
    description.define(metadata_bytes.into_boxed_slice());
    description.set_align(8);
    module.define_data(metadata, &description)?;
    fs::write(path, module.finish().emit()?)
        .with_context(|| format!("write Cranelift OGM-65 CFG-join object {}", path.display()))?;
    Ok(())
}

/// Emit an LLVM object for the same real branch/join root-transfer contract.
pub fn emit_cfg_join_llvm(function: &NativeFunction, path: &Path) -> Result<()> {
    let plan = build_cfg_join_codegen_plan(function)?;
    let metadata_bytes = cfg_join_metadata_bytes(&plan)?;
    Target::initialize_all(&InitializationConfig::default());
    let triple = TargetMachine::get_default_triple();
    let target = Target::from_triple(&triple).map_err(|error| anyhow!(error.to_string()))?;
    let cpu = TargetMachine::get_host_cpu_name();
    let features = TargetMachine::get_host_cpu_features();
    let machine = target
        .create_target_machine(
            &triple,
            cpu.to_str().context("LLVM host CPU name is not UTF-8")?,
            features
                .to_str()
                .context("LLVM CPU features are not UTF-8")?,
            OptimizationLevel::Default,
            RelocMode::PIC,
            CodeModel::Default,
        )
        .context("create LLVM CFG-join target machine")?;
    let context = Context::create();
    let module = context.create_module("ogma_ogm65_native_gc_cfg_join");
    module.set_triple(&triple);
    module.set_data_layout(&machine.get_target_data().get_data_layout());
    let pointer = context.ptr_type(AddressSpace::default());
    let pointer_type: inkwell::types::BasicTypeEnum<'_> = pointer.into();
    let i32_type = context.i32_type();
    let i64_type = context.i64_type();
    let f64_type = context.f64_type();
    let parameters = vec![
        pointer.into(),
        pointer.into(),
        pointer.into(),
        pointer.into(),
        pointer.into(),
        pointer.into(),
        f64_type.into(),
        f64_type.into(),
    ];
    let native = module.add_function(
        CFG_JOIN_ENTRY_SYMBOL,
        i32_type.fn_type(&parameters, false),
        None,
    );
    let enter = module.add_function(
        "ogma_native_frame_enter",
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                i32_type.into(),
                pointer_type,
                i64_type.into(),
                pointer_type,
            ],
        ),
        None,
    );
    let release = module.add_function(
        "ogma_context_release_value",
        llvm_helper_type(&context, &[pointer_type, pointer_type, pointer_type]),
        None,
    );
    let retain = module.add_function(
        "ogma_native_frame_retain_root",
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                i32_type.into(),
                pointer_type,
            ],
        ),
        None,
    );
    let safepoint = module.add_function(
        "ogma_native_frame_safepoint",
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                i32_type.into(),
                i32_type.into(),
                pointer_type,
                i64_type.into(),
            ],
        ),
        None,
    );
    let leave = module.add_function(
        "ogma_native_frame_leave",
        llvm_helper_type(&context, &[pointer_type, pointer_type, pointer_type]),
        None,
    );

    let builder = context.create_builder();
    let entry_block = context.append_basic_block(native, "entry");
    let left_block = context.append_basic_block(native, "left");
    let right_block = context.append_basic_block(native, "right");
    let join_block = context.append_basic_block(native, "join");
    builder.position_at_end(entry_block);
    let args = (0..8)
        .map(|index| native.get_nth_param(index).expect("native CFG argument"))
        .collect::<Vec<_>>();
    let runtime = args[0].into_pointer_value();
    let context_handle = args[1].into_pointer_value();
    let descriptor = args[2].into_pointer_value();
    let roots = args[3].into_pointer_value();
    let frame_out = args[4].into_pointer_value();
    let result_handle = args[5].into_pointer_value();
    let left_number = args[6].into_float_value();
    let right_number = args[7].into_float_value();

    let mut slot_entries = Vec::new();
    let mut slot_handles = Vec::new();
    for slot in 0..4 {
        let entry = unsafe {
            builder.build_gep(
                context.i8_type(),
                roots,
                &[i64_type.const_int((slot as u64) * ROOT_SLOT_BYTES as u64, false)],
                &format!("root_slot_{slot}"),
            )?
        };
        let handle = unsafe {
            builder.build_gep(
                context.i8_type(),
                entry,
                &[i64_type.const_int(ROOT_VALUE_OFFSET as u64, false)],
                &format!("root_handle_{slot}"),
            )?
        };
        slot_entries.push(entry);
        slot_handles.push(handle);
    }
    let one_root = i64_type.const_int(1, false);
    let no_roots = i64_type.const_zero();
    let collect = i32_type.const_int(COLLECT_FLAG as u64, false);
    macro_rules! helper {
        ($function:expr, $arguments:expr, $name:expr) => {
            call_llvm_helper(
                &builder,
                &context,
                $function,
                $arguments,
                i32_type.const_zero(),
                $name,
            )
        };
    }

    helper!(
        enter,
        &[
            runtime.into(),
            context_handle.into(),
            descriptor.into(),
            i32_type.const_int(plan.entry.id as u64, false).into(),
            slot_entries[plan.argument_slot as usize].into(),
            one_root.into(),
            frame_out.into(),
        ],
        "cfg_enter"
    )?;
    helper!(
        safepoint,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type.const_int(plan.entry.id as u64, false).into(),
            collect.into(),
            slot_entries[plan.argument_slot as usize].into(),
            one_root.into(),
        ],
        "cfg_entry_collection"
    )?;
    let condition =
        builder.build_float_compare(FloatPredicate::OEQ, left_number, right_number, "take_left")?;
    builder.build_conditional_branch(condition, left_block, right_block)?;

    builder.position_at_end(left_block);
    helper!(
        safepoint,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type
                .const_int(plan.entry_to_left.id as u64, false)
                .into(),
            collect.into(),
            slot_entries[plan.argument_slot as usize].into(),
            one_root.into(),
        ],
        "cfg_entry_to_left"
    )?;
    helper!(
        release,
        &[
            runtime.into(),
            context_handle.into(),
            slot_handles[plan.argument_slot as usize].into()
        ],
        "cfg_release_arg_left"
    )?;
    helper!(
        retain,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type.const_int(plan.argument_slot as u64, false).into(),
            slot_handles[plan.left_parameter_slot as usize].into(),
        ],
        "cfg_retain_left_parameter"
    )?;
    helper!(
        safepoint,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type.const_int(plan.left_entry.id as u64, false).into(),
            collect.into(),
            slot_entries[plan.left_parameter_slot as usize].into(),
            one_root.into(),
        ],
        "cfg_left_block_entry"
    )?;
    helper!(
        release,
        &[
            runtime.into(),
            context_handle.into(),
            slot_handles[plan.left_parameter_slot as usize].into()
        ],
        "cfg_release_left_parameter"
    )?;
    helper!(
        retain,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type
                .const_int(plan.left_parameter_slot as u64, false)
                .into(),
            slot_handles[plan.left_parameter_slot as usize].into(),
        ],
        "cfg_retain_left_edge"
    )?;
    helper!(
        safepoint,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type
                .const_int(plan.left_to_join.id as u64, false)
                .into(),
            collect.into(),
            slot_entries[plan.left_parameter_slot as usize].into(),
            one_root.into(),
        ],
        "cfg_left_to_join"
    )?;
    helper!(
        release,
        &[
            runtime.into(),
            context_handle.into(),
            slot_handles[plan.left_parameter_slot as usize].into()
        ],
        "cfg_release_left_edge"
    )?;
    helper!(
        retain,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type
                .const_int(plan.left_parameter_slot as u64, false)
                .into(),
            slot_handles[plan.merged_parameter_slot as usize].into(),
        ],
        "cfg_retain_merged_left"
    )?;
    helper!(
        safepoint,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type.const_int(plan.join_entry.id as u64, false).into(),
            collect.into(),
            slot_entries[plan.merged_parameter_slot as usize].into(),
            one_root.into(),
        ],
        "cfg_join_entry_left"
    )?;
    builder.build_unconditional_branch(join_block)?;

    builder.position_at_end(right_block);
    helper!(
        safepoint,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type
                .const_int(plan.entry_to_right.id as u64, false)
                .into(),
            collect.into(),
            slot_entries[plan.argument_slot as usize].into(),
            one_root.into(),
        ],
        "cfg_entry_to_right"
    )?;
    helper!(
        release,
        &[
            runtime.into(),
            context_handle.into(),
            slot_handles[plan.argument_slot as usize].into()
        ],
        "cfg_release_arg_right"
    )?;
    helper!(
        retain,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type.const_int(plan.argument_slot as u64, false).into(),
            slot_handles[plan.right_parameter_slot as usize].into(),
        ],
        "cfg_retain_right_parameter"
    )?;
    helper!(
        safepoint,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type.const_int(plan.right_entry.id as u64, false).into(),
            collect.into(),
            slot_entries[plan.right_parameter_slot as usize].into(),
            one_root.into(),
        ],
        "cfg_right_block_entry"
    )?;
    helper!(
        release,
        &[
            runtime.into(),
            context_handle.into(),
            slot_handles[plan.right_parameter_slot as usize].into()
        ],
        "cfg_release_right_parameter"
    )?;
    helper!(
        retain,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type
                .const_int(plan.right_parameter_slot as u64, false)
                .into(),
            slot_handles[plan.right_parameter_slot as usize].into(),
        ],
        "cfg_retain_right_edge"
    )?;
    helper!(
        safepoint,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type
                .const_int(plan.right_to_join.id as u64, false)
                .into(),
            collect.into(),
            slot_entries[plan.right_parameter_slot as usize].into(),
            one_root.into(),
        ],
        "cfg_right_to_join"
    )?;
    helper!(
        release,
        &[
            runtime.into(),
            context_handle.into(),
            slot_handles[plan.right_parameter_slot as usize].into()
        ],
        "cfg_release_right_edge"
    )?;
    helper!(
        retain,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type
                .const_int(plan.right_parameter_slot as u64, false)
                .into(),
            slot_handles[plan.merged_parameter_slot as usize].into(),
        ],
        "cfg_retain_merged_right"
    )?;
    helper!(
        safepoint,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type.const_int(plan.join_entry.id as u64, false).into(),
            collect.into(),
            slot_entries[plan.merged_parameter_slot as usize].into(),
            one_root.into(),
        ],
        "cfg_join_entry_right"
    )?;
    builder.build_unconditional_branch(join_block)?;

    builder.position_at_end(join_block);
    helper!(
        safepoint,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type
                .const_int(plan.function_return.id as u64, false)
                .into(),
            collect.into(),
            slot_entries[plan.merged_parameter_slot as usize].into(),
            one_root.into(),
        ],
        "cfg_function_return"
    )?;
    helper!(
        release,
        &[
            runtime.into(),
            context_handle.into(),
            slot_handles[plan.merged_parameter_slot as usize].into(),
        ],
        "cfg_release_merged_return"
    )?;
    helper!(
        retain,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type
                .const_int(plan.merged_parameter_slot as u64, false)
                .into(),
            result_handle.into(),
        ],
        "cfg_transfer_return"
    )?;
    helper!(
        safepoint,
        &[
            runtime.into(),
            context_handle.into(),
            frame_out.into(),
            i32_type.const_int(plan.cleanup.id as u64, false).into(),
            collect.into(),
            roots.into(),
            no_roots.into(),
        ],
        "cfg_frame_cleanup"
    )?;
    helper!(
        leave,
        &[runtime.into(), context_handle.into(), frame_out.into()],
        "cfg_frame_leave"
    )?;
    builder.build_return(Some(&i32_type.const_zero()))?;
    module
        .verify()
        .map_err(|error| anyhow!("LLVM OGM-65 CFG-join verification failed: {error}"))?;

    let array_type = context.i8_type().array_type(metadata_bytes.len() as u32);
    let metadata = module.add_global(array_type, None, CFG_JOIN_METADATA_SYMBOL);
    let constants = metadata_bytes
        .iter()
        .map(|byte| context.i8_type().const_int(u64::from(*byte), false))
        .collect::<Vec<_>>();
    metadata.set_initializer(&context.i8_type().const_array(&constants));
    metadata.set_constant(true);
    metadata.set_linkage(LlvmLinkage::External);
    metadata.set_alignment(8);
    machine
        .write_to_file(&module, FileType::Object, path)
        .map_err(|error| {
            anyhow!(
                "write LLVM OGM-65 CFG-join object {}: {error}",
                path.display()
            )
        })?;
    Ok(())
}

/// LLVM candidate for the same verified Core IR OGM-66 standard construction boundary.
pub fn emit_reentrant_construct_llvm(function: &NativeFunction, path: &Path) -> Result<()> {
    let plan = build_reentrant_construct_codegen_plan(function)?;
    let metadata_bytes = reentrant_call_metadata_bytes(&plan)?;
    Target::initialize_all(&InitializationConfig::default());
    let triple = TargetMachine::get_default_triple();
    let target = Target::from_triple(&triple).map_err(|error| anyhow!(error.to_string()))?;
    let cpu = TargetMachine::get_host_cpu_name();
    let features = TargetMachine::get_host_cpu_features();
    let machine = target
        .create_target_machine(
            &triple,
            cpu.to_str().context("LLVM CPU name is not UTF-8")?,
            features
                .to_str()
                .context("LLVM CPU features are not UTF-8")?,
            OptimizationLevel::Default,
            RelocMode::PIC,
            CodeModel::Default,
        )
        .context("create LLVM OGM-66 target machine")?;

    let context = Context::create();
    let module = context.create_module("ogma_66_native_interpreter_construct");
    module.set_triple(&triple);
    module.set_data_layout(&machine.get_target_data().get_data_layout());
    let pointer = context.ptr_type(AddressSpace::default());
    let pointer_type: inkwell::types::BasicTypeEnum<'_> = pointer.into();
    let i32_type = context.i32_type();
    let i64_type = context.i64_type();
    let mut parameters = vec![pointer.into(); 8];
    parameters.push(i64_type.into());
    parameters.push(pointer.into());
    parameters.push(pointer.into());
    let native = module.add_function(
        REENTRANT_CONSTRUCT_ENTRY_SYMBOL,
        i32_type.fn_type(&parameters, false),
        None,
    );
    let enter = module.add_function(
        "ogma_native_frame_enter",
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                i32_type.into(),
                pointer_type,
                i64_type.into(),
                pointer_type,
            ],
        ),
        None,
    );
    let safepoint = module.add_function(
        "ogma_native_frame_safepoint",
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                i32_type.into(),
                i32_type.into(),
                pointer_type,
                i64_type.into(),
            ],
        ),
        None,
    );
    let context_call = module.add_function(
        "ogma_ogm66_context_construct_adapter",
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                pointer_type,
                pointer_type,
                i64_type.into(),
                pointer_type,
            ],
        ),
        None,
    );
    let publish_completion = module.add_function(
        REENTRANT_CALL_PUBLISH_SYMBOL,
        llvm_helper_type(
            &context,
            &[
                pointer_type,
                pointer_type,
                pointer_type,
                pointer_type,
                pointer_type,
                i32_type.into(),
                i32_type.into(),
                i32_type.into(),
                i32_type.into(),
            ],
        ),
        None,
    );
    let leave = module.add_function(
        "ogma_native_frame_leave",
        llvm_helper_type(&context, &[pointer_type, pointer_type, pointer_type]),
        None,
    );

    let builder = context.create_builder();
    let entry = context.append_basic_block(native, "entry");
    builder.position_at_end(entry);
    let args = (0..11)
        .map(|index| native.get_nth_param(index).expect("native call argument"))
        .collect::<Vec<_>>();
    let runtime: BasicMetadataValueEnum<'_> = args[0].into();
    let context_handle: BasicMetadataValueEnum<'_> = args[1].into();
    let descriptor: BasicMetadataValueEnum<'_> = args[2].into();
    let roots: BasicMetadataValueEnum<'_> = args[3].into();
    let frame_out: BasicMetadataValueEnum<'_> = args[4].into();
    let callee: BasicMetadataValueEnum<'_> = args[5].into();
    let this_value: BasicMetadataValueEnum<'_> = args[6].into();
    let call_arguments: BasicMetadataValueEnum<'_> = args[7].into();
    let arguments_len_value = args[8].into_int_value();
    let arguments_len: BasicMetadataValueEnum<'_> = arguments_len_value.into();
    let completion: BasicMetadataValueEnum<'_> = args[9].into();
    let result_root: BasicMetadataValueEnum<'_> = args[10].into();

    let expected_argument_count = i64_type.const_int(plan.arguments.len() as u64, false);
    let argument_count_matches = builder.build_int_compare(
        IntPredicate::EQ,
        arguments_len_value,
        expected_argument_count,
        "argument_count_matches",
    )?;
    let valid_argument_count = context.append_basic_block(native, "valid_argument_count");
    let invalid_argument_count = context.append_basic_block(native, "invalid_argument_count");
    builder.build_conditional_branch(
        argument_count_matches,
        valid_argument_count,
        invalid_argument_count,
    )?;
    builder.position_at_end(invalid_argument_count);
    let invalid_argument_status =
        i32_type.const_int(u64::from(OgmaStatus::INVALID_ARGUMENT.0), false);
    builder.build_return(Some(&invalid_argument_status))?;
    builder.position_at_end(valid_argument_count);

    // The frame has capacity for every SSA root, but entry publication submits
    // only the live call inputs, not the reserved result slot.
    let input_root_count = i64_type.const_int(plan.entry.live_slots.len() as u64, false);
    let entry_safepoint = i32_type.const_int(u64::from(plan.entry.id), false);
    let before_safepoint = i32_type.const_int(u64::from(plan.before_call.id), false);
    let after_safepoint = i32_type.const_int(u64::from(plan.after_call.id), false);
    let return_safepoint = i32_type.const_int(u64::from(plan.function_return.id), false);
    let cleanup_safepoint = i32_type.const_int(u64::from(plan.cleanup.id), false);
    let result_slot = i32_type.const_int(u64::from(plan.result_slot), false);
    let collect = i32_type.const_int(u64::from(COLLECT_FLAG), false);
    let mut aggregate = i32_type.const_zero();

    aggregate = call_llvm_helper(
        &builder,
        &context,
        enter,
        &[
            runtime,
            context_handle,
            descriptor,
            entry_safepoint.into(),
            roots,
            input_root_count.into(),
            frame_out,
        ],
        aggregate,
        "ogm66_native_frame_enter",
    )?;
    aggregate = call_llvm_helper(
        &builder,
        &context,
        safepoint,
        &[
            runtime,
            context_handle,
            frame_out,
            before_safepoint.into(),
            collect.into(),
            roots,
            input_root_count.into(),
        ],
        aggregate,
        "ogm66_native_frame_safepoint_before_call",
    )?;
    aggregate = call_llvm_helper(
        &builder,
        &context,
        context_call,
        &[
            runtime,
            context_handle,
            callee,
            this_value,
            call_arguments,
            arguments_len,
            completion,
        ],
        aggregate,
        "ogm66_context_call",
    )?;
    aggregate = call_llvm_helper(
        &builder,
        &context,
        publish_completion,
        &[
            runtime,
            context_handle,
            frame_out,
            completion,
            result_root,
            result_slot.into(),
            after_safepoint.into(),
            return_safepoint.into(),
            cleanup_safepoint.into(),
        ],
        aggregate,
        "ogm66_publish_completion_and_return_root",
    )?;
    aggregate = call_llvm_helper(
        &builder,
        &context,
        leave,
        &[runtime, context_handle, frame_out],
        aggregate,
        "ogm66_native_frame_leave",
    )?;
    builder.build_return(Some(&aggregate))?;
    module
        .verify()
        .map_err(|error| anyhow!("LLVM OGM-66 module verification failed: {error}"))?;

    let array_type = context.i8_type().array_type(metadata_bytes.len() as u32);
    let metadata = module.add_global(array_type, None, REENTRANT_CONSTRUCT_METADATA_SYMBOL);
    let constants = metadata_bytes
        .iter()
        .map(|byte| context.i8_type().const_int(u64::from(*byte), false))
        .collect::<Vec<_>>();
    metadata.set_initializer(&context.i8_type().const_array(&constants));
    metadata.set_constant(true);
    metadata.set_linkage(LlvmLinkage::External);
    metadata.set_alignment(8);
    machine
        .write_to_file(&module, FileType::Object, path)
        .map_err(|error| {
            anyhow!(
                "write LLVM OGM-66 construction object {}: {error}",
                path.display()
            )
        })?;
    Ok(())
}

// These tests exercise the native GC/codegen proof contracts and real object emitters.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_ir_lowering::{LoweringDecision, lower_function};
    use ogma_core_ir::parse_and_verify;
    use ogma_embedding::NATIVE_ROOT_PROTOCOL_VERSION;

    fn lower_fixture(source: &str) -> NativeFunction {
        let document = parse_and_verify(source).expect("native GC fixture must verify");
        match lower_function(&document).expect("native GC fixture must lower") {
            LoweringDecision::Native { function } => *function,
            LoweringDecision::PortableFallback { reasons } => {
                panic!("native GC fixture unexpectedly fell back: {reasons:?}")
            }
        }
    }

    fn read_u32(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    #[test]
    fn static_host_call_plan_serializes_abi_18_capability_identity_and_gc_maps() {
        let function = lower_fixture(include_str!("../fixtures/ogm66-native-host-call.json"));
        let plan = build_reentrant_host_call_codegen_plan(&function).unwrap();
        assert!(plan.is_host_call);
        assert!(!plan.is_construct);
        assert_eq!(plan.capability.as_deref(), Some("native.host.echo"));
        assert_eq!(
            plan.capability_identity,
            Some(ogma_embedding::stable_host_capability_identity(
                "native.host.echo"
            ))
        );
        assert_eq!(plan.arguments, vec!["arg"]);
        assert_eq!(plan.root_slot_count, 2);
        assert_eq!(plan.entry.live_slots.len(), 1);
        assert_eq!(plan.after_call.live_slots.len(), 1);
        assert_eq!(plan.cleanup.live_slots, Vec::<u32>::new());
        assert_eq!(plan.ordered_safepoints.len(), 5);

        let bytes = reentrant_call_metadata_bytes(&plan).unwrap();
        assert_eq!(bytes.len(), 240);
        assert_eq!(&bytes[..8], b"OGM66H01");
        assert_eq!(read_u32(&bytes, 8), 240);
        assert_eq!(read_u32(&bytes, 12), NATIVE_ROOT_PROTOCOL_VERSION);
        assert_eq!(
            u64::from_le_bytes(bytes[232..240].try_into().unwrap()),
            plan.capability_identity.unwrap()
        );
    }

    #[test]
    fn reentrant_call_metadata_serializes_the_verified_core_ir_maps_and_slots() {
        let function = lower_fixture(include_str!("../fixtures/ogm66-native-js-call.json"));
        let plan = build_reentrant_call_codegen_plan(&function).unwrap();
        let bytes = reentrant_call_metadata_bytes(&plan).unwrap();
        assert_eq!(bytes.len(), 232);
        assert_eq!(&bytes[..8], b"OGM66R03");
        assert_eq!(read_u32(&bytes, 8), 232);
        assert_eq!(read_u32(&bytes, 12), NATIVE_ROOT_PROTOCOL_VERSION);
        assert_eq!(
            u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            plan.function_id
        );
        assert_eq!(read_u32(&bytes, 24), plan.root_slot_count);
        assert_eq!(read_u32(&bytes, 28), 5);
        for (index, map) in plan.ordered_safepoints.iter().enumerate() {
            let offset = 32 + index * 40;
            assert_eq!(read_u32(&bytes, offset), map.id);
            assert_eq!(read_u32(&bytes, offset + 4) as usize, map.live_slots.len());
            for slot_index in 0..8 {
                let expected = map.live_slots.get(slot_index).copied().unwrap_or(u32::MAX);
                assert_eq!(read_u32(&bytes, offset + 8 + slot_index * 4), expected);
            }
        }
    }

    fn call_fixture_with_arguments(argument_count: usize) -> String {
        let mut value: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/ogm66-native-js-call.json")).unwrap();
        while value["function"]["parameters"].as_array().unwrap().len() > argument_count + 2 {
            let removed = value["function"]["parameters"]
                .as_array_mut()
                .unwrap()
                .pop()
                .unwrap();
            let binding_id = removed["binding"].as_str().unwrap().to_owned();
            value["function"]["environment"]["bindings"]
                .as_array_mut()
                .unwrap()
                .retain(|binding| binding["id"] != binding_id);
            value["function"]["blocks"][0]["instructions"][0]["operands"]
                .as_array_mut()
                .unwrap()
                .pop();
        }
        while value["function"]["parameters"].as_array().unwrap().len() < argument_count + 2 {
            let index = value["function"]["parameters"].as_array().unwrap().len() - 2;
            let id = format!("argument_{index}");
            let binding = format!("bind_argument_{index}");
            value["function"]["parameters"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "id": id, "kind": "value", "semantic_type": "dynamic",
                    "representation": "boxed", "name": id, "binding": binding
                }));
            value["function"]["environment"]["bindings"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "id": binding, "name": id, "kind": "parameter", "mutable": true,
                    "semantic_type": "dynamic", "representation": "boxed"
                }));
            value["function"]["blocks"][0]["instructions"][0]["operands"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::Value::String(id));
        }
        serde_json::to_string(&value).unwrap()
    }

    #[test]
    fn reentrant_construct_plan_roots_one_constructor_and_preserves_new_target_metadata() {
        let function = lower_fixture(include_str!("../fixtures/ogm66-native-js-construct.json"));
        let plan = build_reentrant_construct_codegen_plan(&function).unwrap();
        assert!(plan.is_construct);
        assert_eq!(plan.callee, "constructor");
        assert_eq!(plan.this_value, "constructor");
        assert_eq!(plan.arguments, vec!["numeric", "extra"]);
        assert_eq!(plan.root_slot_count, 4);
        assert_eq!(plan.entry.live_slots.len(), 3);
        assert_eq!(
            live_values_for_map(&function, &plan.entry).unwrap(),
            &["constructor", "extra", "numeric"]
        );
        let bytes = reentrant_call_metadata_bytes(&plan).unwrap();
        assert_eq!(bytes.len(), 232);
        assert_eq!(&bytes[..8], b"OGM66C01");
        assert_eq!(read_u32(&bytes, 8), 232);
        assert_eq!(read_u32(&bytes, 24), 4);
        assert_eq!(read_u32(&bytes, 28), 5);
    }

    fn construct_fixture_with_arguments(argument_count: usize) -> String {
        let mut value: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/ogm66-native-js-construct.json"))
                .unwrap();
        while value["function"]["parameters"].as_array().unwrap().len() > argument_count + 1 {
            let removed = value["function"]["parameters"]
                .as_array_mut()
                .unwrap()
                .pop()
                .unwrap();
            let binding_id = removed["binding"].as_str().unwrap().to_owned();
            value["function"]["environment"]["bindings"]
                .as_array_mut()
                .unwrap()
                .retain(|binding| binding["id"] != binding_id);
            value["function"]["blocks"][0]["instructions"][0]["operands"]
                .as_array_mut()
                .unwrap()
                .pop();
        }
        while value["function"]["parameters"].as_array().unwrap().len() < argument_count + 1 {
            let index = value["function"]["parameters"].as_array().unwrap().len() - 1;
            let id = format!("argument_{index}");
            let binding = format!("bind_argument_{index}");
            value["function"]["parameters"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "id": id,
                    "kind": "value",
                    "semantic_type": "dynamic",
                    "representation": "boxed",
                    "name": id,
                    "binding": binding
                }));
            value["function"]["environment"]["bindings"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "id": binding,
                    "name": id,
                    "kind": "parameter",
                    "mutable": true,
                    "semantic_type": "dynamic",
                    "representation": "boxed"
                }));
            value["function"]["blocks"][0]["instructions"][0]["operands"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::Value::String(id));
        }
        serde_json::to_string(&value).unwrap()
    }

    #[test]
    fn invalid_entry_arity_probe_differs_for_zero_through_six_argument_profiles() {
        for argument_count in 0..=MAX_NATIVE_JS_CALL_ARGUMENTS {
            let rejected = invalid_probe_argument_count(argument_count);
            assert!(rejected as usize != argument_count);
        }
    }

    #[test]
    fn reentrant_construct_plan_supports_zero_through_six_arguments_and_rejects_seven() {
        for argument_count in 0..=MAX_NATIVE_JS_CALL_ARGUMENTS {
            let source = construct_fixture_with_arguments(argument_count);
            let function = lower_fixture(&source);
            let plan = build_reentrant_construct_codegen_plan(&function).unwrap();
            assert_eq!(plan.arguments.len(), argument_count);
            assert_eq!(plan.root_slot_count as usize, argument_count + 2);
            assert_eq!(plan.entry.live_slots.len(), argument_count + 1);
            assert_eq!(
                live_values_for_map(&function, &plan.entry).unwrap().len(),
                argument_count + 1
            );
            let metadata = reentrant_call_metadata_bytes(&plan).unwrap();
            assert_eq!(metadata.len(), 232);
            assert_eq!(&metadata[..8], b"OGM66C01");
        }

        let source = construct_fixture_with_arguments(7);
        let document = parse_and_verify(&source).unwrap();
        match lower_function(&document).unwrap() {
            LoweringDecision::PortableFallback { reasons } => assert!(
                reasons
                    .iter()
                    .any(|reason| reason.code == "native.construct_boundary_fallback")
            ),
            LoweringDecision::Native { .. } => {
                panic!("seven-argument construction must fail closed to portable OGMB")
            }
        }
    }

    #[test]
    fn reentrant_construct_emitters_export_the_runtime_construct_adapter_deterministically() {
        use object::{Object as _, ObjectSection as _, ObjectSymbol as _};
        use std::collections::BTreeSet;

        let function = lower_fixture(include_str!("../fixtures/ogm66-native-js-construct.json"));
        let directory =
            std::env::temp_dir().join(format!("ogma-ogm66-construct-emit-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let cases = [
            (
                "cranelift",
                directory.join("construct-cranelift.o"),
                directory.join("construct-cranelift-repeat.o"),
                emit_reentrant_construct_cranelift as fn(&NativeFunction, &Path) -> Result<()>,
            ),
            (
                "llvm",
                directory.join("construct-llvm.o"),
                directory.join("construct-llvm-repeat.o"),
                emit_reentrant_construct_llvm as fn(&NativeFunction, &Path) -> Result<()>,
            ),
        ];
        let expected_imports = BTreeSet::from([
            "ogma_native_frame_enter".to_owned(),
            "ogma_native_frame_leave".to_owned(),
            "ogma_native_frame_safepoint".to_owned(),
            "ogma_ogm66_context_construct_adapter".to_owned(),
            REENTRANT_CALL_PUBLISH_SYMBOL.to_owned(),
        ]);
        for (backend, path, repeated, emit) in cases {
            emit(&function, &path)
                .unwrap_or_else(|error| panic!("{backend} construct emission: {error:#}"));
            emit(&function, &repeated)
                .unwrap_or_else(|error| panic!("{backend} repeated construct emission: {error:#}"));
            let bytes = std::fs::read(&path).unwrap();
            assert_eq!(
                bytes,
                std::fs::read(&repeated).unwrap(),
                "{backend} construct object must be deterministic"
            );
            let object = object::File::parse(bytes.as_slice()).unwrap();
            let expected_format = if cfg!(target_os = "windows") {
                object::BinaryFormat::Coff
            } else if cfg!(target_os = "macos") {
                object::BinaryFormat::MachO
            } else {
                object::BinaryFormat::Elf
            };
            assert_eq!(object.format(), expected_format);
            let undefined = object
                .symbols()
                .filter(|symbol| symbol.is_undefined())
                .filter_map(|symbol| symbol.name().ok())
                .filter(|name| !name.is_empty())
                .map(|name| {
                    if object.format() == object::BinaryFormat::MachO {
                        name.strip_prefix('_').unwrap_or(name).to_owned()
                    } else {
                        name.to_owned()
                    }
                })
                .collect::<BTreeSet<_>>();
            assert_eq!(
                undefined, expected_imports,
                "{backend} construct object ABI imports"
            );
            let defined = object
                .symbols()
                .filter(|symbol| !symbol.is_undefined())
                .filter_map(|symbol| symbol.name().ok())
                .map(|name| {
                    if object.format() == object::BinaryFormat::MachO {
                        name.strip_prefix('_').unwrap_or(name).to_owned()
                    } else {
                        name.to_owned()
                    }
                })
                .collect::<BTreeSet<_>>();
            assert!(defined.contains(REENTRANT_CONSTRUCT_ENTRY_SYMBOL));
            assert!(defined.contains(REENTRANT_CONSTRUCT_METADATA_SYMBOL));
            assert!(!object.sections().collect::<Vec<_>>().is_empty());
            assert!(
                object
                    .sections()
                    .map(|section| section.relocations().count())
                    .sum::<usize>()
                    >= expected_imports.len()
            );
        }
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn host_call_emitters_export_the_abi_18_registry_adapter_and_are_deterministic() {
        use object::{Object as _, ObjectSection as _, ObjectSymbol as _};
        use std::collections::BTreeSet;

        let function = lower_fixture(include_str!("../fixtures/ogm66-native-host-call.json"));
        let directory =
            std::env::temp_dir().join(format!("ogma-ogm66-host-call-emit-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let cases = [
            (
                "cranelift",
                directory.join("host-call-cranelift.o"),
                directory.join("host-call-cranelift-repeat.o"),
                emit_reentrant_host_call_cranelift as fn(&NativeFunction, &Path) -> Result<()>,
            ),
            (
                "llvm",
                directory.join("host-call-llvm.o"),
                directory.join("host-call-llvm-repeat.o"),
                emit_reentrant_host_call_llvm as fn(&NativeFunction, &Path) -> Result<()>,
            ),
        ];
        let expected_imports = BTreeSet::from([
            "ogma_native_frame_enter".to_owned(),
            "ogma_native_frame_leave".to_owned(),
            "ogma_native_frame_safepoint".to_owned(),
            "ogma_ogm66_context_host_call_adapter".to_owned(),
            REENTRANT_CALL_PUBLISH_SYMBOL.to_owned(),
        ]);
        for (backend, path, repeated, emit) in cases {
            emit(&function, &path)
                .unwrap_or_else(|error| panic!("{backend} host-call emission: {error:#}"));
            emit(&function, &repeated)
                .unwrap_or_else(|error| panic!("{backend} repeated host-call emission: {error:#}"));
            let bytes = std::fs::read(&path).unwrap();
            assert_eq!(
                bytes,
                std::fs::read(&repeated).unwrap(),
                "{backend} ABI 1.8 host-call object must be deterministic"
            );
            let object = object::File::parse(bytes.as_slice()).unwrap();
            let expected_format = if cfg!(target_os = "windows") {
                object::BinaryFormat::Coff
            } else if cfg!(target_os = "macos") {
                object::BinaryFormat::MachO
            } else {
                object::BinaryFormat::Elf
            };
            assert_eq!(object.format(), expected_format);
            let normalize = |name: &str| {
                if object.format() == object::BinaryFormat::MachO {
                    name.strip_prefix('_').unwrap_or(name).to_owned()
                } else {
                    name.to_owned()
                }
            };
            let undefined = object
                .symbols()
                .filter(|symbol| symbol.is_undefined())
                .filter_map(|symbol| symbol.name().ok())
                .filter(|name| !name.is_empty())
                .map(normalize)
                .collect::<BTreeSet<_>>();
            assert_eq!(
                undefined, expected_imports,
                "{backend} host-call ABI imports"
            );
            let defined = object
                .symbols()
                .filter(|symbol| !symbol.is_undefined())
                .filter_map(|symbol| symbol.name().ok())
                .map(normalize)
                .collect::<BTreeSet<_>>();
            assert!(defined.contains(REENTRANT_HOST_CALL_ENTRY_SYMBOL));
            assert!(defined.contains(REENTRANT_HOST_CALL_METADATA_SYMBOL));
            assert!(!object.sections().collect::<Vec<_>>().is_empty());
            assert!(
                object
                    .sections()
                    .map(|section| section.relocations().count())
                    .sum::<usize>()
                    >= expected_imports.len(),
                "{backend} host-call object must retain all Runtime adapter relocations"
            );
            let metadata = reentrant_call_metadata_bytes(
                &build_reentrant_host_call_codegen_plan(&function).unwrap(),
            )
            .unwrap();
            assert_eq!(metadata.len(), 240);
            assert_eq!(&metadata[..8], b"OGM66H01");
        }
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn reentrant_call_plan_supports_zero_through_six_arguments_and_rejects_seven() {
        for argument_count in 0..=MAX_NATIVE_JS_CALL_ARGUMENTS {
            let source = call_fixture_with_arguments(argument_count);
            let function = lower_fixture(&source);
            let plan = build_reentrant_call_codegen_plan(&function).unwrap();
            assert_eq!(plan.arguments.len(), argument_count);
            assert_eq!(plan.root_slot_count as usize, argument_count + 3);
            assert_eq!(plan.entry.live_slots.len(), argument_count + 2);
            let metadata = reentrant_call_metadata_bytes(&plan).unwrap();
            assert_eq!(metadata.len(), 232);
            assert_eq!(&metadata[..8], b"OGM66R03");
        }

        let source = call_fixture_with_arguments(7);
        let document = parse_and_verify(&source).unwrap();
        match lower_function(&document).unwrap() {
            LoweringDecision::PortableFallback { reasons } => assert!(
                reasons
                    .iter()
                    .any(|reason| reason.code == "native.call_boundary_fallback")
            ),
            LoweringDecision::Native { .. } => panic!("seven-argument call must fail closed"),
        }
    }

    #[test]
    fn allocation_codegen_plan_preserves_the_exact_runtime_safepoint_maps() {
        let function = lower_fixture(include_str!("../fixtures/ogm65-native-gc-allocation.json"));
        let plan = build_codegen_plan(&function).unwrap();
        assert_eq!(plan.operation_kind, NativeGcOperationKind::ObjectCreate);
        assert_eq!(plan.operation_id, "allocate_object");
        assert_eq!(plan.root_slot_count, 2);
        assert_eq!(plan.entry.live_slots, vec![0]);
        assert_eq!(plan.before_operation.live_slots, vec![0]);
        assert_eq!(plan.after_operation.live_slots, vec![0, 1]);
        assert_eq!(plan.function_return.live_slots, vec![1]);
        assert!(plan.cleanup.live_slots.is_empty());

        let bytes = metadata_bytes(&plan).unwrap();
        assert_eq!(bytes.len(), 152);
        assert_eq!(&bytes[..8], b"OGMGC01\0");
        assert_eq!(read_u32(&bytes, 8), 152);
        assert_eq!(read_u32(&bytes, 24), 2);
        assert_eq!(read_u32(&bytes, 28), 5);

        let expected = [
            (plan.entry.id, vec![0]),
            (plan.before_operation.id, vec![0]),
            (plan.after_operation.id, vec![0, 1]),
            (plan.function_return.id, vec![1]),
            (plan.cleanup.id, vec![]),
        ];
        for (index, (id, slots)) in expected.into_iter().enumerate() {
            let offset = 32 + index * 24;
            assert_eq!(read_u32(&bytes, offset), 24);
            assert_eq!(read_u32(&bytes, offset + 4), id);
            assert_eq!(read_u32(&bytes, offset + 8) as usize, slots.len());
            assert_eq!(
                read_u32(&bytes, offset + 16),
                slots.first().copied().unwrap_or_default()
            );
            assert_eq!(
                read_u32(&bytes, offset + 20),
                slots.get(1).copied().unwrap_or_default()
            );
        }
    }

    #[test]
    fn property_read_codegen_plan_preserves_static_key_and_exact_gc_maps() {
        let function = lower_fixture(include_str!(
            "../fixtures/ogm65-native-gc-property-read.json"
        ));
        let plan = build_codegen_plan(&function).expect("build named-property GC plan");
        assert_eq!(plan.operation_kind, NativeGcOperationKind::GetProperty);
        assert_eq!(plan.operation_id, "read_static_property");
        assert_eq!(plan.property_key.as_deref(), Some("score"));
        assert_eq!(plan.root_slot_count, 2);
        assert_eq!(plan.entry.live_slots, vec![0]);
        assert_eq!(plan.before_operation.live_slots, vec![0]);
        assert_eq!(plan.after_operation.live_slots, vec![1]);
        assert_eq!(plan.function_return.live_slots, vec![1]);
        assert!(plan.cleanup.live_slots.is_empty());

        let bytes = metadata_bytes(&plan).expect("serialize named-property native GC maps");
        assert_eq!(bytes.len(), 152);
        assert_eq!(&bytes[..8], b"OGMGC01\0");
        assert_eq!(read_u32(&bytes, 8), 152);
        assert_eq!(read_u32(&bytes, 24), 2);
        assert_eq!(read_u32(&bytes, 28), 5);
    }

    #[test]
    fn property_write_codegen_plan_roots_both_inputs_and_returns_the_assigned_value() {
        let function = lower_fixture(include_str!(
            "../fixtures/ogm65-native-gc-property-write.json"
        ));
        let plan = build_codegen_plan(&function).expect("build named-property write GC plan");
        assert_eq!(plan.operation_kind, NativeGcOperationKind::SetProperty);
        assert_eq!(plan.operation_id, "write_static_property");
        assert_eq!(plan.property_key.as_deref(), Some("score"));
        assert_eq!(plan.property_value.as_deref(), Some("assigned"));
        assert_eq!(plan.root_slot_count, 3);
        assert_eq!(plan.entry.live_slots, vec![0, 1]);
        assert_eq!(plan.before_operation.live_slots, vec![0, 1]);
        assert_eq!(plan.after_operation.live_slots, vec![2]);
        assert_eq!(plan.function_return.live_slots, vec![2]);
        assert!(plan.cleanup.live_slots.is_empty());

        let bytes = metadata_bytes(&plan).expect("serialize property-write native GC maps");
        assert_eq!(bytes.len(), 152);
        assert_eq!(&bytes[..8], b"OGMGC01\0");
        assert_eq!(read_u32(&bytes, 8), 152);
        assert_eq!(read_u32(&bytes, 24), 3);
        assert_eq!(read_u32(&bytes, 28), 5);
        assert_eq!(read_u32(&bytes, 32 + 2 * 24 + 8), 1);
        assert_eq!(read_u32(&bytes, 32 + 2 * 24 + 16), 2);
    }

    #[test]
    fn cfg_join_codegen_plan_preserves_each_predecessor_root_transfer() {
        let function = lower_fixture(include_str!("../fixtures/ogm65-native-gc-join-native.json"));
        let plan = build_cfg_join_codegen_plan(&function).unwrap();
        assert_eq!(plan.root_slot_count, 4);
        assert_eq!(plan.argument_slot, 0);
        assert_eq!(plan.left_parameter_slot, 1);
        assert_eq!(plan.merged_parameter_slot, 2);
        assert_eq!(plan.right_parameter_slot, 3);
        assert_eq!(plan.entry.live_slots, vec![0]);
        assert_eq!(plan.entry_to_left.live_slots, vec![0]);
        assert_eq!(plan.entry_to_right.live_slots, vec![0]);
        assert_eq!(plan.left_entry.live_slots, vec![1]);
        assert_eq!(plan.left_to_join.live_slots, vec![1]);
        assert_eq!(plan.right_entry.live_slots, vec![3]);
        assert_eq!(plan.right_to_join.live_slots, vec![3]);
        assert_eq!(plan.join_entry.live_slots, vec![2]);
        assert_eq!(plan.function_return.live_slots, vec![2]);
        assert!(plan.cleanup.live_slots.is_empty());

        let bytes = cfg_join_metadata_bytes(&plan).unwrap();
        assert_eq!(bytes.len(), 272);
        assert_eq!(&bytes[..8], b"OGMGC01\0");
        assert_eq!(read_u32(&bytes, 8), 272);
        assert_eq!(read_u32(&bytes, 24), 4);
        assert_eq!(read_u32(&bytes, 28), 10);
        for (index, map) in plan.ordered_safepoints.iter().enumerate() {
            let offset = 32 + index * 24;
            assert_eq!(read_u32(&bytes, offset), 24);
            assert_eq!(read_u32(&bytes, offset + 4), map.id);
            assert_eq!(read_u32(&bytes, offset + 8) as usize, map.live_slots.len());
            assert_eq!(
                read_u32(&bytes, offset + 16),
                map.live_slots.first().copied().unwrap_or_default()
            );
        }
    }

    #[test]
    fn reference_copy_codegen_profile_remains_supported() {
        let function = lower_fixture(include_str!("../fixtures/ogm65-native-gc-copy.json"));
        let plan = build_codegen_plan(&function).unwrap();
        assert_eq!(plan.operation_kind, NativeGcOperationKind::Copy);
        assert_eq!(plan.operation_id, "copy_gc_reference");
        assert_eq!(plan.before_operation.live_slots, vec![0]);
        assert_eq!(plan.after_operation.live_slots, vec![1]);
        assert_eq!(metadata_bytes(&plan).unwrap().len(), 152);
    }
}
